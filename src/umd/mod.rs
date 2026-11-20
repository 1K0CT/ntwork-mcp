//! User-mode debugging dependency management.
//!
//! x64dbg-mcp is a plugin-backed HTTP MCP server that runs *inside* the guest.
//! Its bearer token cannot be disabled, it binds one guest at a time, and the
//! in-guest HTTP agent's Windows job object terminates child processes when a
//! job closes. This module therefore:
//!
//! 1. probes the active VM for an already-running x64dbg-mcp instance,
//! 2. reuses a debugger found under the configured guest tools directory,
//! 3. optionally deploys the host x64dbg tree into the guest,
//! 4. writes `mcp_config.json` with a 0.0.0.0 bind and a known token,
//! 5. launches x64dbg through VIX (interactive) or WMI (detached SYSTEM), and
//! 6. proxies JSON-RPC `tools/list` / `tools/call` requests to the selected VM.
//!
//! Tokens are only held in memory and are never logged or returned.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio::time::{Instant, sleep};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::config::UserModeDebugConfig;
use crate::error::VmError;
use crate::guest::{BackendChoice, GuestManager};
use crate::vm::{ActiveVm, VmController};

const X64_PORT: u16 = 9094;
const X86_PORT: u16 = 9095;
const PROXY_OUTPUT_LIMIT: usize = 128 * 1024;
const TOOL_DEFINITION_LIMIT: usize = 64 * 1024;
const DEFAULT_CALL_TIMEOUT_SECS: u64 = 60;
const MAX_CALL_TIMEOUT_SECS: u64 = 600;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const PROBE_SCRIPT: &str = "$p=@(__PATHS__); foreach($x in $p){ if(Test-Path -LiteralPath $x){ 'UMD_INSTALL ' + $x } }; Get-Process -ErrorAction SilentlyContinue | Where-Object { $_.ProcessName -eq 'x64dbg' -or $_.ProcessName -eq 'x32dbg' -or $_.ProcessName -eq 'consent' } | ForEach-Object { $path=''; try { $path=$_.Path } catch { }; 'UMD_PROC ' + $_.ProcessName + ' ' + $_.Id + ' ' + $path }";

const WMI_LAUNCH_SCRIPT: &str = r#"param([Parameter(Mandatory=$true)][string]$Exe)
$r = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{ CommandLine = ('"' + $Exe + '"'); CurrentDirectory = (Split-Path -Parent $Exe) }
if ($r.ReturnValue -eq 0) {
    Write-Output ('started pid ' + $r.ProcessId)
} else {
    Write-Error ('Win32_Process.Create failed: ' + $r.ReturnValue)
    exit 1
}
"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UmdArch {
    X64,
    X86,
}

impl UmdArch {
    pub fn parse(value: Option<&str>) -> Result<Self, VmError> {
        match value.unwrap_or("").trim().to_ascii_lowercase().as_str() {
            "" | "x64" | "64" => Ok(Self::X64),
            "x86" | "x32" | "32" | "x86dbg" | "x32dbg" => Ok(Self::X86),
            other => Err(VmError::Other(format!(
                "Unsupported debugger architecture '{other}'. Use arch=\"x64\" (x64dbg.exe, port \
                 {X64_PORT}) or arch=\"x86\" (x32dbg.exe, port {X86_PORT})."
            ))),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::X64 => "x64",
            Self::X86 => "x86",
        }
    }

    fn port(self) -> u16 {
        match self {
            Self::X64 => X64_PORT,
            Self::X86 => X86_PORT,
        }
    }

    fn host_dir(self) -> &'static str {
        match self {
            Self::X64 => "x64",
            Self::X86 => "x32",
        }
    }

    fn host_exe(self) -> &'static str {
        match self {
            Self::X64 => "x64dbg.exe",
            Self::X86 => "x32dbg.exe",
        }
    }

    fn deploy_rel(self) -> &'static str {
        match self {
            Self::X64 => r"x64\x64dbg.exe",
            Self::X86 => r"x32\x32dbg.exe",
        }
    }

    fn plugin_name(self) -> &'static str {
        match self {
            Self::X64 => "x64dbg-MCP-Server.dp64",
            Self::X86 => "x64dbg-MCP-Server.dp32",
        }
    }
}

#[derive(Clone)]
pub struct UmdSession {
    arch: UmdArch,
    vm_name: String,
    vmx_path: String,
    guest_ip: String,
    port: u16,
    token: String,
    exe_path: String,
    source: String,
}

impl UmdSession {
    pub fn summary(&self) -> String {
        format!(
            "User-mode debugger: {} x64dbg-mcp on the active VM '{}' at {}:{} (debugger '{}', \
             source: {}; bearer token configured but never displayed).",
            self.arch.label(),
            self.vm_name,
            self.guest_ip,
            self.port,
            if self.exe_path.is_empty() {
                "(path unknown)"
            } else {
                self.exe_path.as_str()
            },
            self.source
        )
    }
}

pub struct UmdManager {
    controller: Arc<VmController>,
    guest: Arc<GuestManager>,
    http: reqwest::Client,
    /// Serializes the expensive dependency chain so concurrent tool calls do
    /// not deploy or launch two debuggers at once.
    ensure_lock: Mutex<()>,
    sessions: Mutex<HashMap<String, UmdSession>>,
    next_id: AtomicU64,
}

impl UmdManager {
    pub fn new(controller: Arc<VmController>, guest: Arc<GuestManager>) -> Arc<Self> {
        let http = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(5))
            .pool_idle_timeout(Duration::from_secs(30))
            .build()
            .unwrap_or_else(|err| {
                warn!(%err, "could not build the UMD HTTP client");
                reqwest::Client::new()
            });
        Arc::new(Self {
            controller,
            guest,
            http,
            ensure_lock: Mutex::new(()),
            sessions: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
        })
    }

    /// Read-only dependency report for the active VM.
    pub async fn status_text(&self, arch_value: Option<&str>) -> String {
        let archs = match parse_arch_filter(arch_value) {
            Ok(archs) => archs,
            Err(err) => return format!("ERROR: {err}"),
        };
        let cfg = self.controller.config().user_mode_debug.clone();
        let mut out = String::from("# User-mode debugging status\n\n");
        out.push_str(&format!(
            "Active VM: {}\n",
            self.controller
                .active_vm()
                .await
                .map(|vm| vm.name)
                .unwrap_or_else(|| "(none)".to_string())
        ));
        out.push_str(&format!(
            "Host x64dbg root: {}\n",
            if cfg.x64dbg_path.trim().is_empty() {
                "(not configured; set UserModeDebug:X64dbgPath)".to_string()
            } else {
                cfg.x64dbg_path.trim().to_string()
            }
        ));
        for arch in &archs {
            let host = match host_debugger(&cfg, *arch, true) {
                Ok(host) => format!("{} (exe and MCP plugin present)", host.root.display()),
                Err(err) => format!("unavailable: {}", one_line(&err.to_string())),
            };
            out.push_str(&format!("Host {}: {host}\n", arch.label()));
        }
        out.push_str(&format!(
            "Guest tools path: {}\nLaunch mode: {}; startup timeout: {}s\n\n",
            cfg.guest_tools_path.trim(),
            launch_mode_display(&cfg.launch_mode),
            cfg.startup_timeout_seconds
        ));

        let vm = match self.controller.guest_ready().await {
            Ok(vm) => {
                out.push_str(&format!(
                    "Guest: ready (VM '{}', Tools running, guest user '{}').\n",
                    vm.name, vm.guest_username
                ));
                Some(vm)
            }
            Err(err) => {
                out.push_str(&format!(
                    "Guest: not ready: {}\n\nMachine-level checks are unavailable until the VM is \
                     running with VMware Tools.\n",
                    one_line(&err.to_string())
                ));
                None
            }
        };

        let Some(vm) = vm else {
            return out.trim_end().to_string();
        };

        let ip = match self.controller.guest_ip(&vm).await {
            Ok(ip) => {
                out.push_str(&format!("Guest IP: {ip}\n"));
                ip
            }
            Err(err) => {
                out.push_str(&format!(
                    "Guest IP: unavailable ({}).\n",
                    one_line(&err.to_string())
                ));
                String::new()
            }
        };

        let probe = match self.detect().await {
            Ok(probe) => {
                out.push_str(&format!(
                    "Guest x64dbg installs found: {}\n",
                    if probe.installs.is_empty() {
                        "none".to_string()
                    } else {
                        probe.installs.join(", ")
                    }
                ));
                Some(probe)
            }
            Err(err) => {
                out.push_str(&format!(
                    "Guest x64dbg probe failed: {}\n",
                    one_line(&err.to_string())
                ));
                None
            }
        };
        if let Some(consent) = probe.as_ref().and_then(GuestProbe::consent) {
            out.push_str(&format!(
                "WARNING: a UAC consent prompt is pending in the guest (consent.exe pid {}). \
                 Approve or dismiss it before launching an elevated debugger.\n",
                consent.pid
            ));
        }

        let sessions = self.sessions.lock().await.clone();
        for arch in &archs {
            let key = session_key(&vm, *arch);
            out.push_str(&format!(
                "\n## {} (port {})\n",
                arch.label().to_ascii_uppercase(),
                arch.port()
            ));
            if ip.is_empty() {
                out.push_str("- Listener: unknown (guest IP unavailable)\n");
            } else if self.port_open(&ip, arch.port()).await {
                out.push_str(&format!("- Listener: LISTENING on {ip}:{}\n", arch.port()));
            } else {
                out.push_str("- Listener: not listening\n");
            }
            out.push_str(&format!(
                "- Cached session: {}\n",
                sessions
                    .get(&key)
                    .map(UmdSession::summary)
                    .unwrap_or_else(|| "none".to_string())
            ));
            if let Some(probe) = &probe {
                if let Some(process) = probe.process_for(*arch) {
                    out.push_str(&format!(
                        "- Process: {} pid {} at {}\n",
                        process.name,
                        process.pid,
                        if process.path.is_empty() {
                            "(path unavailable)"
                        } else {
                            process.path.as_str()
                        }
                    ));
                } else {
                    out.push_str("- Process: not running\n");
                }
                if let Some(install) = probe.install_for(*arch) {
                    out.push_str(&format!("- Install: {install}\n"));
                } else {
                    out.push_str(&format!(
                        "- Install: not found under {} (deployment from the host is available when \
                         X64dbgPath is configured)\n",
                        cfg.guest_tools_path.trim()
                    ));
                }
            }
        }
        out.push_str(
            "\nUse umd_ensure to satisfy the dependency chain, umd_list_tools to inspect the \
             debugger's MCP tools, and umd_call to invoke one. Tokens are never returned.\n",
        );
        out.trim_end().to_string()
    }

    /// Satisfy the dependency chain and return a verified session plus the
    /// actions taken.
    pub async fn ensure(
        &self,
        arch: UmdArch,
        launch_mode: Option<&str>,
    ) -> Result<(UmdSession, Vec<String>), VmError> {
        let _guard = self.ensure_lock.lock().await;
        let mut steps = Vec::new();
        match self.ensure_inner(arch, launch_mode, &mut steps).await {
            Ok(session) => Ok((session, steps)),
            Err(err) => Err(VmError::Other(format!(
                "{err}\n\nUser-mode debugging steps attempted:\n- {}",
                if steps.is_empty() {
                    "(none)".to_string()
                } else {
                    steps.join("\n- ")
                }
            ))),
        }
    }

    pub async fn ensure_report(
        &self,
        arch_value: Option<&str>,
        launch_mode: Option<&str>,
    ) -> String {
        let arch = match UmdArch::parse(arch_value) {
            Ok(arch) => arch,
            Err(err) => return format!("ERROR: {err}"),
        };
        match self.ensure(arch, launch_mode).await {
            Ok((session, steps)) => {
                let mut out = format!("User-mode debugging is ready.\n{}\n", session.summary());
                out.push_str("\nDependency steps:\n");
                for step in steps {
                    out.push_str(&format!("- {step}\n"));
                }
                out.push_str(
                    "\nUse umd_list_tools to discover the forwarded x64dbg tools and umd_call to \
                     invoke one against the active VM.",
                );
                out
            }
            Err(err) => format!("ERROR: {err}"),
        }
    }

    pub async fn list_tools_report(
        &self,
        arch_value: Option<&str>,
        tool_name: Option<&str>,
        auto_ensure: bool,
        timeout_seconds: Option<u64>,
    ) -> Result<String, VmError> {
        let arch = UmdArch::parse(arch_value)?;
        let session = self.session_for(arch, auto_ensure).await?;
        let timeout = call_timeout(timeout_seconds);
        let result = self.rpc(&session, "tools/list", json!({}), timeout).await?;
        let tools = result
            .get("tools")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                VmError::Other(
                    "x64dbg-mcp returned a tools/list result without a tools array.".to_string(),
                )
            })?;

        if let Some(requested) = tool_name.map(str::trim).filter(|name| !name.is_empty()) {
            let found = tools.iter().find(|tool| {
                tool.get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|name| name.eq_ignore_ascii_case(requested))
            });
            return match found {
                Some(tool) => Ok(format!(
                    "x64dbg tool definition '{}' [{}]:\n{}",
                    requested,
                    arch.label(),
                    truncate_output(
                        serde_json::to_string_pretty(tool).unwrap_or_else(|_| tool.to_string()),
                        TOOL_DEFINITION_LIMIT
                    )
                )),
                None => Err(VmError::Refused(format!(
                    "x64dbg-mcp has no tool named '{requested}'. Call umd_list_tools without the \
                     tool argument to list all {} tools.",
                    tools.len()
                ))),
            };
        }

        let mut out = format!(
            "x64dbg-mcp exposes {} tools on the active VM '{}' [{}] via {}:{}:\n",
            tools.len(),
            session.vm_name,
            arch.label(),
            session.guest_ip,
            session.port
        );
        for tool in tools {
            let name = tool
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("(unnamed)");
            let description = tool
                .get("description")
                .and_then(Value::as_str)
                .map(one_line)
                .map(|text| truncate_chars(&text, 180))
                .unwrap_or_default();
            if description.is_empty() {
                out.push_str(&format!("- {name}\n"));
            } else {
                out.push_str(&format!("- {name}: {description}\n"));
            }
        }
        out.push_str(
            "\nCall one with umd_call (arguments must be a JSON object). Pass tool=\"<name>\" to \
             this tool to fetch a specific inputSchema. Tool names are x64dbg-mcp's CamelCase \
             names, for example GetDebugState, LoadBinary, or AttachProcess.",
        );
        Ok(out)
    }

    pub async fn call_report(
        &self,
        arch_value: Option<&str>,
        tool: &str,
        arguments: Value,
        auto_ensure: bool,
        timeout_seconds: Option<u64>,
    ) -> Result<String, VmError> {
        let arch = UmdArch::parse(arch_value)?;
        let tool = tool.trim();
        if tool.is_empty() {
            return Err(VmError::Refused(
                "x64dbg tool name must not be empty. Use umd_list_tools to see available tools."
                    .to_string(),
            ));
        }
        let arguments = match arguments {
            Value::Null => json!({}),
            Value::Object(map) => Value::Object(map),
            _ => {
                return Err(VmError::Refused(
                    "arguments must be a JSON object, for example {\"address\":\"0x401000\"}."
                        .to_string(),
                ));
            }
        };
        let prepared = prepare_forwarded_call(tool, arguments)?;
        let timeout = call_timeout(timeout_seconds);
        let session = self.session_for(arch, auto_ensure).await?;
        let params = json!({ "name": prepared.request_tool, "arguments": prepared.arguments });
        let result = match self
            .rpc(&session, "tools/call", params.clone(), timeout)
            .await
        {
            Ok(result) => result,
            Err(err) if is_auth_error(&err) => {
                // A rejected bearer token means the request was not executed,
                // so one token refresh is safe. Timeouts and connect failures
                // are never retried: the tool may have run.
                let refreshed = self.refresh_session_token(&session).await;
                match refreshed {
                    Some(session) => self.rpc(&session, "tools/call", params, timeout).await?,
                    None => return Err(err),
                }
            }
            Err(err) => return Err(err),
        };
        let mut out = format_tool_result(&session, tool, result);
        if let Some(note) = prepared.note {
            out.push_str(&format!("\n{note}\n"));
        }
        Ok(out)
    }

    async fn ensure_inner(
        &self,
        arch: UmdArch,
        launch_mode: Option<&str>,
        steps: &mut Vec<String>,
    ) -> Result<UmdSession, VmError> {
        let vm = self.controller.guest_ready().await?;
        let key = session_key(&vm, arch);
        if let Some(session) = self.sessions.lock().await.get(&key).cloned() {
            if self.verify_session(&session).await.is_ok() {
                steps.push(format!(
                    "Reused the verified {} x64dbg-mcp session at {}:{}.",
                    arch.label(),
                    session.guest_ip,
                    session.port
                ));
                return Ok(session);
            }
            self.sessions.lock().await.remove(&key);
        }

        let cfg = self.controller.config().user_mode_debug.clone();
        let mode = LaunchMode::parse(launch_mode.unwrap_or(&cfg.launch_mode))?;
        let ip = self.controller.guest_ip(&vm).await.map_err(|err| {
            VmError::Other(format!(
                "Cannot determine the active VM's guest IP: {err}. x64dbg-mcp listens inside the \
                 guest and is proxied over the network, so VMware Tools and guest networking must \
                 be working."
            ))
        })?;
        steps.push(format!(
            "Active VM '{}'; guest IP {ip}; target {} port {}.",
            vm.name,
            arch.label(),
            arch.port()
        ));

        if let Some(session) = self.connect_existing_for(&vm, arch, &ip, steps).await? {
            return Ok(session);
        }
        steps.push(format!("Guest port {} is not listening.", arch.port()));

        let probe = self.detect().await?;
        if let Some(process) = probe.process_for(arch) {
            steps.push(format!(
                "{} is already running (pid {}, path {}), but its MCP listener is closed.",
                process.name,
                process.pid,
                if process.path.is_empty() {
                    "(unavailable)"
                } else {
                    process.path.as_str()
                }
            ));
            if self
                .wait_for_port_until(&ip, arch.port(), Instant::now() + Duration::from_secs(10))
                .await
            {
                steps.push(
                    "The existing debugger's listener became available while waiting.".to_string(),
                );
                let session = self
                    .discover_running(&vm, arch, &ip, &probe, &cfg, steps)
                    .await?;
                self.remember(session.clone()).await;
                return Ok(session);
            }
            return Err(VmError::Refused(format!(
                "{} is already running (pid {}) but x64dbg-mcp is not listening on guest port {} \
                 after 10 seconds. The plugin binds when the debugger process starts; finish or \
                 close that instance manually, then retry. This tool does not kill a running \
                 debugger automatically.",
                process.name,
                process.pid,
                arch.port()
            )));
        }
        if let Some(consent) = probe.consent() {
            return Err(VmError::Refused(format!(
                "A Windows UAC consent prompt is pending in the guest (consent.exe pid {}). \
                 Approve or dismiss it in the guest, then retry. Launching now could create a \
                 duplicate debugger instance.",
                consent.pid
            )));
        }

        let (exe, source) = if let Some(exe) = probe.install_for(arch).cloned() {
            steps.push(format!("Found a guest debugger at {exe}."));
            let dir = guest_parent(&exe).ok_or_else(|| {
                VmError::Other(format!(
                    "Cannot determine the directory of guest debugger '{exe}'."
                ))
            })?;
            self.ensure_plugin(&vm, arch, &dir, &cfg, steps).await?;
            (exe, "existing guest install".to_string())
        } else {
            let exe = self.deploy(&vm, arch, &cfg, steps).await?;
            (exe, "deployed from host".to_string())
        };

        let token = self.ensure_config(&vm, arch, &exe, &cfg, steps).await?;
        self.ensure_firewall(arch, steps).await;
        let session = UmdSession {
            arch,
            vm_name: vm.name.clone(),
            vmx_path: vm.vmx_path.clone(),
            guest_ip: ip,
            port: arch.port(),
            token,
            exe_path: exe,
            source,
        };
        let session = self
            .launch_and_wait(&vm, arch, &cfg, mode, session, steps)
            .await?;
        self.remember(session.clone()).await;
        Ok(session)
    }

    /// Connect to an already-listening debugger without deploying or
    /// launching anything. Returns None when the port is closed.
    async fn connect_existing_for(
        &self,
        vm: &ActiveVm,
        arch: UmdArch,
        ip: &str,
        steps: &mut Vec<String>,
    ) -> Result<Option<UmdSession>, VmError> {
        if !self.port_open(ip, arch.port()).await {
            return Ok(None);
        }
        steps.push(format!(
            "Guest port {} is already listening; checking for an existing x64dbg-mcp instance.",
            arch.port()
        ));
        let probe = self.detect().await.unwrap_or_default();
        let cfg = self.controller.config().user_mode_debug.clone();
        let session = self
            .discover_running(vm, arch, ip, &probe, &cfg, steps)
            .await?;
        self.remember(session.clone()).await;
        Ok(Some(session))
    }

    async fn discover_running(
        &self,
        vm: &ActiveVm,
        arch: UmdArch,
        ip: &str,
        probe: &GuestProbe,
        cfg: &UserModeDebugConfig,
        steps: &mut Vec<String>,
    ) -> Result<UmdSession, VmError> {
        let key = session_key(vm, arch);
        let cached = self.sessions.lock().await.get(&key).cloned();
        let mut exe_candidates = Vec::new();
        if let Some(process) = probe.process_for(arch)
            && !process.path.is_empty()
        {
            exe_candidates.push(process.path.clone());
        }
        if let Some(install) = probe.install_for(arch) {
            exe_candidates.push(install.clone());
        }
        let tools = normalized_guest_tools(&cfg.guest_tools_path)
            .unwrap_or_else(|_| r"C:\Tools".to_string());
        exe_candidates.push(format!(r"{tools}\x64dbg\{}", arch.deploy_rel()));
        let exe_path = exe_candidates.first().cloned().unwrap_or_default();

        let mut config_paths = Vec::new();
        for exe in &exe_candidates {
            if let Some(config_path) = guest_config_path(exe) {
                config_paths.push(config_path);
            }
        }
        let mut seen_paths = HashSet::new();
        let mut tokens: Vec<(String, String)> = Vec::new();
        if let Some(cached) = cached {
            tokens.push((cached.token, "the cached session".to_string()));
        }
        for config_path in config_paths {
            if !seen_paths.insert(config_path.to_ascii_lowercase()) {
                continue;
            }
            if let Some(token) = self.read_config_token(vm, &config_path).await {
                tokens.push((token, config_path.to_string()));
            }
        }
        if !cfg.auth_token.trim().is_empty() {
            tokens.push((
                cfg.auth_token.trim().to_string(),
                "UserModeDebug:AuthToken".to_string(),
            ));
        }

        let mut seen_tokens = HashSet::new();
        let mut last_error = None;
        for (token, source) in tokens {
            if !seen_tokens.insert(token.clone()) {
                continue;
            }
            let session = UmdSession {
                arch,
                vm_name: vm.name.clone(),
                vmx_path: vm.vmx_path.clone(),
                guest_ip: ip.to_string(),
                port: arch.port(),
                token,
                exe_path: exe_path.clone(),
                source: "already running".to_string(),
            };
            match self.verify_session(&session).await {
                Ok(()) => {
                    steps.push(format!(
                        "Authenticated to the existing {} listener using a token from {source}.",
                        arch.label()
                    ));
                    return Ok(session);
                }
                Err(err) => {
                    debug!(error = %err, source, "x64dbg-mcp token candidate was rejected");
                    last_error = Some(err);
                }
            }
        }

        Err(VmError::Refused(format!(
            "Guest port {} is listening, but no usable bearer token was found. Read \
             mcp_config.json next to the running debugger, or set UserModeDebug:AuthToken. Last \
             error: {}",
            arch.port(),
            last_error
                .map(|err| one_line(&err.to_string()))
                .unwrap_or_else(|| "no token candidates".to_string())
        )))
    }

    async fn ensure_plugin(
        &self,
        vm: &ActiveVm,
        arch: UmdArch,
        exe_dir: &str,
        cfg: &UserModeDebugConfig,
        steps: &mut Vec<String>,
    ) -> Result<(), VmError> {
        let plugin_path = format!(r"{exe_dir}\plugins\{}", arch.plugin_name());
        if self.guest.guest_file_exists(vm, &plugin_path).await? {
            return Ok(());
        }
        steps.push(format!(
            "The x64dbg-MCP plugin is missing at {plugin_path}; copying it from the host."
        ));
        let host = host_debugger(cfg, arch, true)?;
        let plugins_dir = format!(r"{exe_dir}\plugins");
        self.guest_ensure_dir(&plugins_dir).await;
        let host_plugin = host.plugin.to_string_lossy().to_string();
        self.guest
            .transfer_to_guest(
                &host_plugin,
                &plugin_path,
                true,
                Some(120),
                BackendChoice::Auto,
            )
            .await
            .map_err(|err| {
                VmError::Other(format!(
                    "Could not copy the MCP plugin to '{plugin_path}': {err}"
                ))
            })?;
        if !self.guest.guest_file_exists(vm, &plugin_path).await? {
            return Err(VmError::Other(format!(
                "The MCP plugin was copied but '{plugin_path}' is still missing in the guest."
            )));
        }
        steps.push("Copied the x64dbg-MCP plugin into the guest.".to_string());
        Ok(())
    }

    async fn deploy(
        &self,
        vm: &ActiveVm,
        arch: UmdArch,
        cfg: &UserModeDebugConfig,
        steps: &mut Vec<String>,
    ) -> Result<String, VmError> {
        let host = host_debugger(cfg, arch, true)?;
        let tools = normalized_guest_tools(&cfg.guest_tools_path)?;
        let tools = tools.trim_end_matches('\\');
        let deploy_root = format!(r"{tools}\x64dbg");
        let exe = format!(r"{deploy_root}\{}", arch.deploy_rel());

        if self.guest.guest_file_exists(vm, &exe).await? {
            steps.push(format!(
                "A deployed debugger already exists at {exe}; reusing it."
            ));
            let dir = guest_parent(&exe)
                .ok_or_else(|| VmError::Other(format!("Invalid guest path '{exe}'.")))?;
            self.ensure_plugin(vm, arch, &dir, cfg, steps).await?;
            return Ok(exe);
        }

        steps.push(format!(
            "Deploying the host x64dbg tree from '{}' to '{deploy_root}'.",
            host.root.display()
        ));
        let zip = temp_path("x64dbg", "zip");
        self.create_host_zip(&host.root, &zip).await?;
        let guest_temp = umd_temp_dir(vm);
        let guest_zip = format!(r"{guest_temp}\ntwork-umd-{}.zip", Uuid::new_v4().simple());
        let host_zip = zip.to_string_lossy().to_string();
        let upload = self
            .guest
            .transfer_to_guest(&host_zip, &guest_zip, true, Some(900), BackendChoice::Auto)
            .await;
        let _ = tokio::fs::remove_file(&zip).await;
        upload.map_err(|err| {
            VmError::Other(format!(
                "Could not upload the x64dbg archive to '{guest_zip}': {err}. The host tree was \
                 not deployed."
            ))
        })?;
        steps.push(format!("Uploaded the x64dbg archive to {guest_zip}."));

        let extract = format!(
            r#"if not exist "{tools}" mkdir "{tools}"
if not exist "{deploy_root}" mkdir "{deploy_root}"
if exist "%SystemRoot%\System32\tar.exe" (
  "%SystemRoot%\System32\tar.exe" -xf "{guest_zip}" -C "{deploy_root}"
) else (
  powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command "Expand-Archive -LiteralPath '{guest_zip}' -DestinationPath '{deploy_root}' -Force"
)
del /q "{guest_zip}" >nul 2>&1
"#
        );
        let report = self
            .guest
            .run_sync(&extract, None, Some(600), BackendChoice::Auto)
            .await?;
        if !self.guest.guest_file_exists(vm, &exe).await? {
            let detail = command_detail(&report);
            return Err(VmError::Other(format!(
                "The x64dbg archive was uploaded, but '{exe}' was not created. Extraction output: \
                 {detail}. Check free space under {deploy_root} and retry umd_ensure."
            )));
        }
        steps.push(format!(
            "Extracted x64dbg into {deploy_root} and removed the guest archive."
        ));
        self.create_symlinks(vm, tools, &deploy_root, steps).await;
        Ok(exe)
    }

    async fn create_host_zip(&self, root: &Path, zip: &Path) -> Result<(), VmError> {
        let system_root = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let tar = system_root.join("System32").join("tar.exe");
        if tar.is_file() {
            let mut command = host_command(tar.as_os_str());
            command
                .arg("-a")
                .arg("-c")
                .arg("-f")
                .arg(zip)
                .arg("-C")
                .arg(root)
                .arg(".");
            let output = command.output().await.map_err(|err| {
                VmError::Other(format!("Could not run '{}': {err}", tar.display()))
            })?;
            if output.status.success() {
                return Ok(());
            }
            debug!(
                stderr = %String::from_utf8_lossy(&output.stderr),
                "bsdtar could not create the x64dbg archive; trying Compress-Archive"
            );
        }

        let root_glob = format!(r"{}\*", root.display());
        let script = format!(
            "Compress-Archive -Path {} -DestinationPath {} -Force",
            ps_quote(&root_glob),
            ps_quote(&zip.to_string_lossy())
        );
        let mut command = host_command(OsStr::new("powershell.exe"));
        command.args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &script,
        ]);
        let output = command.output().await.map_err(|err| {
            VmError::Other(format!("Could not run Compress-Archive on the host: {err}"))
        })?;
        if !output.status.success() {
            return Err(VmError::Other(format!(
                "Could not archive the host x64dbg tree '{}': {}",
                root.display(),
                one_line(&String::from_utf8_lossy(&output.stderr))
            )));
        }
        Ok(())
    }

    async fn create_symlinks(
        &self,
        vm: &ActiveVm,
        tools: &str,
        deploy_root: &str,
        steps: &mut Vec<String>,
    ) {
        let links = [
            (
                format!(r"{tools}\x64dbg.exe"),
                format!(r"{deploy_root}\x64\x64dbg.exe"),
            ),
            (
                format!(r"{tools}\x32dbg.exe"),
                format!(r"{deploy_root}\x32\x32dbg.exe"),
            ),
            (
                format!(r"{tools}\x86dbg.exe"),
                format!(r"{deploy_root}\x32\x32dbg.exe"),
            ),
        ];
        let mut command = String::new();
        for (link, target) in &links {
            command.push_str(&format!(
                "if not exist \"{link}\" cmd /c mklink \"{link}\" \"{target}\" >nul 2>&1\r\n"
            ));
        }
        let result = self
            .guest
            .run_sync(&command, None, Some(60), BackendChoice::Auto)
            .await;
        if let Err(err) = result {
            steps.push(format!(
                "Could not run the symlink command ({err}); launching the real deployed path \
                 instead."
            ));
            return;
        }
        let mut created = 0;
        for (link, _) in &links {
            if self
                .guest
                .guest_file_exists(vm, link)
                .await
                .unwrap_or(false)
            {
                created += 1;
            }
        }
        if created > 0 {
            steps.push(format!(
                "Created or verified {created} convenience symlink(s) under {tools}."
            ));
        } else {
            steps.push(format!(
                "Could not create debugger symlinks under {tools} (normally requires elevation); \
                 launching the real deployed path instead."
            ));
        }
    }

    async fn ensure_config(
        &self,
        vm: &ActiveVm,
        arch: UmdArch,
        exe: &str,
        cfg: &UserModeDebugConfig,
        steps: &mut Vec<String>,
    ) -> Result<String, VmError> {
        let config_path = guest_config_path(exe).ok_or_else(|| {
            VmError::Other(format!(
                "Cannot locate mcp_config.json for guest debugger '{exe}'."
            ))
        })?;
        let existing = self.read_guest_json(vm, &config_path).await;
        let existed = existing.is_some();
        let (value, token, generated) = merge_mcp_config(existing, arch, &cfg.auth_token);
        let bytes = serde_json::to_vec_pretty(&value)
            .map_err(|err| VmError::Other(format!("Cannot serialize mcp_config.json: {err}")))?;
        self.write_guest_bytes(&bytes, &config_path).await?;
        steps.push(format!(
            "Wrote {config_path} with IpAddress=0.0.0.0, Port={}, AutoStart=true ({}, {} token).",
            arch.port(),
            if existed {
                "existing file merged"
            } else {
                "new file"
            },
            if generated { "generated" } else { "preserved" }
        ));
        Ok(token)
    }

    async fn ensure_firewall(&self, arch: UmdArch, steps: &mut Vec<String>) {
        let port = arch.port();
        let rule = format!("ntwork-mcp-x64dbg-{port}");
        let command = format!(
            "netsh advfirewall firewall delete rule name=\"{rule}\" >nul 2>&1\r\n\
             netsh advfirewall firewall add rule name=\"{rule}\" dir=in action=allow protocol=TCP \
             localport={port} profile=any >nul\r\n"
        );
        let first = self
            .guest
            .run_sync(&command, None, Some(30), BackendChoice::Agent)
            .await;
        let report = match first {
            Ok(report) => report,
            Err(agent_err) => {
                debug!(error = %agent_err, "firewall rule via agent failed; trying VIX");
                match self
                    .guest
                    .run_sync(&command, None, Some(30), BackendChoice::Vix)
                    .await
                {
                    Ok(report) => report,
                    Err(err) => {
                        steps.push(format!(
                            "Could not add the Windows Firewall rule for TCP {port} ({err}); if \
                             the host cannot reach the listener, add it manually."
                        ));
                        return;
                    }
                }
            }
        };
        if report.job.exit_code == Some(0) {
            steps.push(format!(
                "Ensured the Windows Firewall inbound rule for TCP {port}."
            ));
        } else {
            steps.push(format!(
                "The Windows Firewall rule for TCP {port} may not have been added (exit {:?}); \
                 the listener may still be reachable if the guest firewall is disabled.",
                report.job.exit_code
            ));
        }
    }

    async fn launch_and_wait(
        &self,
        vm: &ActiveVm,
        arch: UmdArch,
        cfg: &UserModeDebugConfig,
        mode: LaunchMode,
        session: UmdSession,
        steps: &mut Vec<String>,
    ) -> Result<UmdSession, VmError> {
        let timeout_secs = cfg.startup_timeout_seconds.clamp(10, 300);
        let deadline = Instant::now() + Duration::from_secs(timeout_secs);
        let mut launch_note: String;

        match mode {
            LaunchMode::Interactive => {
                self.launch_interactive(vm, arch, &session.exe_path).await?;
                launch_note = "interactive VIX launch".to_string();
                steps.push(format!(
                    "Launched {} through VIX runProgramInGuest -interactive -noWait.",
                    arch.label()
                ));
            }
            LaunchMode::System => {
                self.launch_system(vm, &session.exe_path).await?;
                launch_note = "detached SYSTEM launch via WMI".to_string();
                steps.push(
                    "Launched the debugger as SYSTEM through WMI Win32_Process.Create (detached \
                     from the guest agent job)."
                        .to_string(),
                );
            }
            LaunchMode::Auto => match self.launch_interactive(vm, arch, &session.exe_path).await {
                Ok(()) => {
                    launch_note = "interactive VIX launch".to_string();
                    steps.push(
                        "Launched the debugger through VIX runProgramInGuest -interactive \
                             -noWait; waiting for the MCP listener."
                            .to_string(),
                    );
                    let short_deadline = (Instant::now() + Duration::from_secs(15)).min(deadline);
                    if self
                        .wait_for_port_until(&session.guest_ip, session.port, short_deadline)
                        .await
                    {
                        return self.finish_connected(vm, session, steps).await;
                    }
                    let probe = self.detect().await.unwrap_or_default();
                    if probe.process_for(arch).is_some() {
                        steps.push(
                            "The debugger process is running; waiting for its plugin listener \
                                 (a pending UAC prompt may need approval in the guest)."
                                .to_string(),
                        );
                    } else if probe.consent().is_some() {
                        steps.push(
                            "A UAC consent prompt is pending; waiting for approval before \
                                 falling back to a SYSTEM launch."
                                .to_string(),
                        );
                    } else {
                        steps.push(
                            "The interactive launch produced no debugger process after 15s; \
                                 falling back to a detached SYSTEM launch via WMI."
                                .to_string(),
                        );
                        self.launch_system(vm, &session.exe_path).await?;
                        launch_note = "detached SYSTEM launch via WMI".to_string();
                    }
                }
                Err(err) => {
                    let probe = self.detect().await.unwrap_or_default();
                    if probe.process_for(arch).is_some() || probe.consent().is_some() {
                        steps.push(format!(
                            "Interactive VIX reported an error ({}), but a debugger process or \
                             UAC prompt now exists; waiting instead of launching a duplicate.",
                            one_line(&err.to_string())
                        ));
                        launch_note = "interactive VIX launch (reported an error)".to_string();
                    } else {
                        steps.push(format!(
                            "Interactive VIX launch failed ({}); falling back to a detached SYSTEM \
                             launch via WMI.",
                            one_line(&err.to_string())
                        ));
                        self.launch_system(vm, &session.exe_path).await?;
                        launch_note = "detached SYSTEM launch via WMI".to_string();
                    }
                }
            },
        }

        if self
            .wait_for_port_until(&session.guest_ip, session.port, deadline)
            .await
        {
            return self.finish_connected(vm, session, steps).await;
        }

        let probe = self.detect().await.unwrap_or_default();
        let process_note = probe
            .process_for(arch)
            .map(|process| format!("{} is running as pid {}", process.name, process.pid))
            .unwrap_or_else(|| "no debugger process was observed".to_string());
        let consent_note = probe
            .consent()
            .map(|consent| {
                format!(
                    " A UAC consent prompt (pid {}) is still pending in the guest.",
                    consent.pid
                )
            })
            .unwrap_or_default();
        Err(VmError::Refused(format!(
            "x64dbg-mcp did not start listening on guest {} after {}s ({launch_note}). {};{} \
             The most common causes are a missing x64dbg-MCP plugin, a stale mcp_config.json, a \
             UAC prompt, or a guest firewall. Check the guest desktop with vm_screenshot, verify \
             '{}', and retry umd_ensure.",
            session.port, timeout_secs, process_note, consent_note, session.exe_path
        )))
    }

    async fn finish_connected(
        &self,
        vm: &ActiveVm,
        mut session: UmdSession,
        steps: &mut Vec<String>,
    ) -> Result<UmdSession, VmError> {
        steps.push(format!(
            "x64dbg-mcp is listening on {}:{}.",
            session.guest_ip, session.port
        ));
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut config_reloaded = false;
        let last_error = loop {
            match self.verify_session(&session).await {
                Ok(()) => {
                    steps.push("Bearer authentication to x64dbg-mcp succeeded.".to_string());
                    return Ok(session);
                }
                Err(err) => {
                    if !config_reloaded {
                        config_reloaded = true;
                        if let Some(config_path) = guest_config_path(&session.exe_path)
                            && let Some(token) = self.read_config_token(vm, &config_path).await
                        {
                            session.token = token;
                            continue;
                        }
                    }
                    if Instant::now() >= deadline {
                        break err;
                    }
                }
            }
            sleep(Duration::from_secs(1)).await;
        };
        Err(VmError::Refused(format!(
            "x64dbg-mcp is listening on {}:{} but bearer authentication failed. The plugin may \
             have regenerated its token. Last error: {}. Set UserModeDebug:AuthToken or inspect \
             mcp_config.json next to the guest debugger.",
            session.guest_ip,
            session.port,
            one_line(&last_error.to_string())
        )))
    }

    async fn launch_interactive(
        &self,
        vm: &ActiveVm,
        arch: UmdArch,
        exe: &str,
    ) -> Result<(), VmError> {
        let args = vec![
            "-T".to_string(),
            "ws".to_string(),
            "-gu".to_string(),
            vm.guest_username.clone(),
            "-gp".to_string(),
            vm.guest_password.clone(),
            "runProgramInGuest".to_string(),
            vm.vmx_path.clone(),
            "-interactive".to_string(),
            "-noWait".to_string(),
            exe.to_string(),
        ];
        let output = self
            .controller
            .run_guest_vmrun(vm, &args, Duration::from_secs(30), "umd_launch_interactive")
            .await?;
        if !output.success() {
            return Err(VmError::command_failed(
                "umd_launch_interactive",
                output.detail(),
            ));
        }
        info!(
            arch = arch.label(),
            "launched x64dbg interactively through VIX"
        );
        Ok(())
    }

    async fn launch_system(&self, vm: &ActiveVm, exe: &str) -> Result<(), VmError> {
        let guest_temp = umd_temp_dir(vm);
        let script_path = format!(r"{guest_temp}\ntwork-umd-wmi-launch.ps1");
        self.write_guest_bytes(WMI_LAUNCH_SCRIPT.as_bytes(), &script_path)
            .await?;
        let command = format!(
            "powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File \
             \"{script_path}\" -Exe \"{exe}\""
        );
        let launch = self
            .guest
            .run_sync(&command, None, Some(45), BackendChoice::Agent)
            .await;
        let cleanup_command = format!("del /q \"{script_path}\" >nul 2>&1");
        if let Err(err) = self
            .guest
            .run_sync(&cleanup_command, None, Some(20), BackendChoice::Agent)
            .await
        {
            debug!(error = %err, "could not remove the UMD WMI launch script");
        }
        let report = launch.map_err(|err| {
            VmError::Other(format!(
                "The detached SYSTEM launch requires the in-guest HTTP agent (it must run as \
                 SYSTEM): {err}. Use LaunchMode=\"interactive\" if the agent is unavailable."
            ))
        })?;
        if !report.finished || report.job.exit_code != Some(0) {
            return Err(VmError::Other(format!(
                "The detached SYSTEM launch failed: {}. Use vm_screenshot to inspect the guest, or \
                 switch UserModeDebug:LaunchMode to \"interactive\".",
                command_detail(&report)
            )));
        }
        info!(
            identity = %report.job.identity,
            "launched x64dbg as a detached SYSTEM process through WMI"
        );
        Ok(())
    }

    async fn detect(&self) -> Result<GuestProbe, VmError> {
        let cfg = self.controller.config().user_mode_debug.clone();
        let tools = normalized_guest_tools(&cfg.guest_tools_path)
            .unwrap_or_else(|_| r"C:\Tools".to_string());
        let quoted = install_candidates(&tools)
            .iter()
            .map(|path| format!("'{}'", path.replace('\'', "''")))
            .collect::<Vec<_>>()
            .join(",");
        let command = format!(
            "powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command \"{}\"",
            PROBE_SCRIPT.replace("__PATHS__", &quoted)
        );
        let report = match self
            .guest
            .run_sync(&command, None, Some(30), BackendChoice::Auto)
            .await
        {
            Ok(report) => report,
            Err(first) => {
                debug!(error = %first, "UMD probe via auto backend failed; retrying read-only probe through VIX");
                self.guest
                    .run_sync(&command, None, Some(30), BackendChoice::Vix)
                    .await
                    .map_err(|err| {
                        VmError::Other(format!(
                            "Cannot inspect the guest for x64dbg (agent: {}; VIX: {err}).",
                            one_line(&first.to_string())
                        ))
                    })?
            }
        };
        if !report.finished {
            return Err(VmError::Other(
                "The guest x64dbg probe did not finish within 30s. The command may still be \
                 running; call get_system_state before retrying."
                    .to_string(),
            ));
        }
        let mut probe = GuestProbe::default();
        for line in report.stdout.lines() {
            if let Some(rest) = line.strip_prefix("UMD_INSTALL ") {
                let path = rest.trim();
                if !path.is_empty() {
                    probe.installs.push(path.to_string());
                }
            } else if let Some(rest) = line.strip_prefix("UMD_PROC ") {
                let mut parts = rest.splitn(3, ' ');
                let name = parts.next().unwrap_or("").trim();
                let pid = parts
                    .next()
                    .and_then(|value| value.trim().parse::<u32>().ok());
                let path = parts.next().unwrap_or("").trim().to_string();
                if let Some(pid) = pid
                    && !name.is_empty()
                {
                    probe.processes.push(GuestProcess {
                        name: normalize_process_name(name),
                        pid,
                        path,
                    });
                }
            }
        }
        if probe.installs.is_empty()
            && probe.processes.is_empty()
            && report.job.exit_code.is_some_and(|code| code != 0)
        {
            return Err(VmError::Other(format!(
                "The guest x64dbg probe failed: {}",
                command_detail(&report)
            )));
        }
        Ok(probe)
    }

    async fn read_config_token(&self, vm: &ActiveVm, config_path: &str) -> Option<String> {
        let value = self.read_guest_json(vm, config_path).await?;
        value
            .get("AuthToken")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .map(str::to_string)
    }

    async fn read_guest_json(&self, vm: &ActiveVm, guest_path: &str) -> Option<Value> {
        match self.guest.guest_file_exists(vm, guest_path).await {
            Ok(true) => {}
            Ok(false) => return None,
            Err(err) => {
                debug!(path = guest_path, error = %err, "could not check guest JSON file");
                return None;
            }
        }
        let host = temp_path("umd-read", "json");
        let host_path = host.to_string_lossy().to_string();
        let transfer = self
            .guest
            .transfer_from_guest(guest_path, &host_path, true, Some(60), BackendChoice::Auto)
            .await;
        if let Err(err) = transfer {
            debug!(path = guest_path, error = %err, "could not download guest JSON file");
            let _ = tokio::fs::remove_file(&host).await;
            return None;
        }
        let bytes = tokio::fs::read(&host).await.ok();
        let _ = tokio::fs::remove_file(&host).await;
        let bytes = bytes?;
        let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
        serde_json::from_slice(bytes).ok()
    }

    async fn write_guest_bytes(&self, bytes: &[u8], guest_path: &str) -> Result<(), VmError> {
        let host = temp_path("umd-write", "tmp");
        tokio::fs::write(&host, bytes)
            .await
            .map_err(|err| VmError::Other(format!("Cannot stage a guest upload: {err}")))?;
        let host_path = host.to_string_lossy().to_string();
        let result = self
            .guest
            .transfer_to_guest(&host_path, guest_path, true, Some(120), BackendChoice::Auto)
            .await;
        let _ = tokio::fs::remove_file(&host).await;
        result.map(|_| ()).map_err(|err| {
            VmError::Other(format!("Could not write guest file '{guest_path}': {err}"))
        })
    }

    async fn guest_ensure_dir(&self, dir: &str) {
        let command = format!("if not exist \"{dir}\" mkdir \"{dir}\"");
        if let Err(err) = self
            .guest
            .run_sync(&command, None, Some(30), BackendChoice::Auto)
            .await
        {
            debug!(dir, error = %err, "could not create guest directory");
        }
    }

    async fn session_for(&self, arch: UmdArch, auto_ensure: bool) -> Result<UmdSession, VmError> {
        if let Some(session) = self.cached_reachable(arch).await? {
            return Ok(session);
        }
        if !auto_ensure {
            let vm = self.controller.guest_ready().await?;
            let ip = self.controller.guest_ip(&vm).await?;
            let mut steps = Vec::new();
            if let Some(session) = self
                .connect_existing_for(&vm, arch, &ip, &mut steps)
                .await?
            {
                return Ok(session);
            }
            return Err(VmError::Refused(format!(
                "No verified {} x64dbg-mcp session for the active VM, and guest port {} is not \
                 listening. Call umd_ensure (or pass auto_ensure=true) to satisfy the debugger \
                 dependency chain.",
                arch.label(),
                arch.port()
            )));
        }
        Ok(self.ensure(arch, None).await?.0)
    }

    async fn cached_reachable(&self, arch: UmdArch) -> Result<Option<UmdSession>, VmError> {
        let Some(vm) = self.controller.active_vm().await else {
            return Ok(None);
        };
        let key = session_key(&vm, arch);
        let Some(mut session) = self.sessions.lock().await.get(&key).cloned() else {
            return Ok(None);
        };
        if self.verify_session(&session).await.is_ok() {
            return Ok(Some(session));
        }
        if let Ok(ip) = self.controller.guest_ip(&vm).await
            && ip != session.guest_ip
        {
            session.guest_ip = ip;
            if self.verify_session(&session).await.is_ok() {
                self.remember(session.clone()).await;
                return Ok(Some(session));
            }
        }
        self.sessions.lock().await.remove(&key);
        Ok(None)
    }

    async fn refresh_session_token(&self, session: &UmdSession) -> Option<UmdSession> {
        let vm = self.controller.active_vm().await?;
        if !vm.vmx_path.eq_ignore_ascii_case(&session.vmx_path) {
            return None;
        }
        let config_path = guest_config_path(&session.exe_path)?;
        let token = self.read_config_token(&vm, &config_path).await?;
        let mut refreshed = session.clone();
        refreshed.token = token;
        if self.verify_session(&refreshed).await.is_ok() {
            self.remember(refreshed.clone()).await;
            Some(refreshed)
        } else {
            None
        }
    }

    async fn remember(&self, session: UmdSession) {
        let key = format!(
            "{}|{}",
            session.vmx_path.to_ascii_lowercase(),
            session.arch.label()
        );
        self.sessions.lock().await.insert(key, session);
    }

    async fn verify_session(&self, session: &UmdSession) -> Result<(), VmError> {
        match self
            .rpc(session, "ping", json!({}), Duration::from_secs(5))
            .await
        {
            Ok(_) => Ok(()),
            Err(err) if is_method_not_found(&err) => Ok(()),
            Err(err) => Err(err),
        }
    }

    async fn port_open(&self, ip: &str, port: u16) -> bool {
        if ip.is_empty() {
            return false;
        }
        let target = format!("{ip}:{port}");
        matches!(
            tokio::time::timeout(Duration::from_secs(2), TcpStream::connect(&target)).await,
            Ok(Ok(_))
        )
    }

    async fn wait_for_port_until(&self, ip: &str, port: u16, deadline: Instant) -> bool {
        loop {
            if Instant::now() >= deadline {
                return false;
            }
            if self.port_open(ip, port).await {
                return true;
            }
            sleep(Duration::from_secs(1)).await;
        }
    }

    async fn rpc(
        &self,
        session: &UmdSession,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, VmError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let body = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let url = format!("http://{}:{}/", session.guest_ip, session.port);
        let response = self
            .http
            .post(&url)
            .header("Authorization", format!("Bearer {}", session.token))
            .header("Accept", "application/json, text/event-stream")
            .json(&body)
            .timeout(timeout)
            .send()
            .await
            .map_err(|err| {
                VmError::Other(format!(
                    "x64dbg-mcp request to {url} failed: {err}. If the host cannot reach the guest \
                     port, check the guest firewall and that the guest IP is still correct."
                ))
            })?;
        let status = response.status();
        let body = response
            .text()
            .await
            .map_err(|err| VmError::Other(format!("Cannot read the x64dbg-mcp response: {err}")))?;
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(VmError::Refused(format!(
                "x64dbg-mcp rejected the bearer token (HTTP 401) at {url}. The token in the \
                 guest's mcp_config.json may have rotated. Call umd_ensure to re-read it, or set \
                 UserModeDebug:AuthToken."
            )));
        }
        if !status.is_success() {
            return Err(VmError::Other(format!(
                "x64dbg-mcp returned HTTP {status} for {method}: {}",
                truncate_chars(&one_line(&body), 500)
            )));
        }
        let value = parse_rpc_payload(&body).map_err(|err| {
            VmError::Other(format!(
                "x64dbg-mcp returned invalid JSON for {method}: {err}; body: {}",
                truncate_chars(&one_line(&body), 500)
            ))
        })?;
        if let Some(error) = value.get("error") {
            return Err(VmError::Other(format!(
                "x64dbg-mcp JSON-RPC error for {method}: {}",
                truncate_chars(&one_line(&error.to_string()), 1000)
            )));
        }
        value.get("result").cloned().ok_or_else(|| {
            VmError::Other(format!(
                "x64dbg-mcp response for {method} had neither result nor error: {}",
                truncate_chars(&one_line(&body), 500)
            ))
        })
    }
}

#[derive(Clone, Debug, Default)]
struct GuestProbe {
    installs: Vec<String>,
    processes: Vec<GuestProcess>,
}

impl GuestProbe {
    fn install_for(&self, arch: UmdArch) -> Option<&String> {
        self.installs
            .iter()
            .find(|path| arch_of_exe(path) == Some(arch))
    }

    fn process_for(&self, arch: UmdArch) -> Option<&GuestProcess> {
        self.processes
            .iter()
            .find(|process| arch_of_process(&process.name) == Some(arch))
    }

    fn consent(&self) -> Option<&GuestProcess> {
        self.processes
            .iter()
            .find(|process| process.name.eq_ignore_ascii_case("consent.exe"))
    }
}

#[derive(Clone, Debug)]
struct GuestProcess {
    name: String,
    pid: u32,
    path: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LaunchMode {
    Auto,
    Interactive,
    System,
}

impl LaunchMode {
    fn parse(value: &str) -> Result<Self, VmError> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Ok(Self::Auto),
            "interactive" | "vix" => Ok(Self::Interactive),
            "system" | "wmi" => Ok(Self::System),
            other => Err(VmError::Other(format!(
                "Unsupported UserModeDebug:LaunchMode '{other}'. Use \"auto\" (interactive first, \
                 then detached SYSTEM through WMI), \"interactive\", or \"system\"."
            ))),
        }
    }
}

fn launch_mode_display(value: &str) -> String {
    match LaunchMode::parse(value) {
        Ok(LaunchMode::Auto) => "auto".to_string(),
        Ok(LaunchMode::Interactive) => "interactive".to_string(),
        Ok(LaunchMode::System) => "system".to_string(),
        Err(_) => format!("invalid ({value})"),
    }
}

struct HostDebugger {
    root: PathBuf,
    plugin: PathBuf,
}

fn host_debugger(
    cfg: &UserModeDebugConfig,
    arch: UmdArch,
    require_plugin: bool,
) -> Result<HostDebugger, VmError> {
    let raw = crate::config::expand_env_vars(cfg.x64dbg_path.trim());
    if raw.trim().is_empty() {
        return Err(VmError::Other(
            "UserModeDebug:X64dbgPath is not configured. Set it to the host x64dbg root that \
             contains x64\\x64dbg.exe, x32\\x32dbg.exe, and the x64dbg-MCP-Server plugins."
                .to_string(),
        ));
    }
    let root = std::path::absolute(&raw).unwrap_or_else(|_| PathBuf::from(&raw));
    let exe = root.join(arch.host_dir()).join(arch.host_exe());
    if !exe.is_file() {
        return Err(VmError::Other(format!(
            "Host x64dbg executable '{}' does not exist. UserModeDebug:X64dbgPath must point to \
             the x64dbg root, not to an individual executable.",
            exe.display()
        )));
    }
    let plugin = root
        .join(arch.host_dir())
        .join("plugins")
        .join(arch.plugin_name());
    if require_plugin && !plugin.is_file() {
        return Err(VmError::Other(format!(
            "The x64dbg-MCP plugin is missing at '{}'. Install '{}' into that plugins directory \
             on the host before using user-mode debugging.",
            plugin.display(),
            arch.plugin_name()
        )));
    }
    Ok(HostDebugger { root, plugin })
}

fn parse_arch_filter(value: Option<&str>) -> Result<Vec<UmdArch>, VmError> {
    match value.map(str::trim).filter(|value| !value.is_empty()) {
        Some("all") | Some("both") => Ok(vec![UmdArch::X64, UmdArch::X86]),
        Some(value) => Ok(vec![UmdArch::parse(Some(value))?]),
        None => Ok(vec![UmdArch::X64, UmdArch::X86]),
    }
}

fn session_key(vm: &ActiveVm, arch: UmdArch) -> String {
    format!("{}|{}", vm.vmx_path.to_ascii_lowercase(), arch.label())
}

fn call_timeout(value: Option<u64>) -> Duration {
    Duration::from_secs(
        value
            .unwrap_or(DEFAULT_CALL_TIMEOUT_SECS)
            .clamp(5, MAX_CALL_TIMEOUT_SECS),
    )
}

fn normalized_guest_tools(value: &str) -> Result<String, VmError> {
    let mut path = value.trim().trim_end_matches(['\\', '/']).to_string();
    if path.is_empty() {
        return Err(VmError::Other(
            "UserModeDebug:GuestToolsPath must not be empty; the default is C:\\Tools.".to_string(),
        ));
    }
    if path.len() == 2 && path.as_bytes()[1] == b':' {
        path.push('\\');
    }
    let unsafe_chars = ['"', '\'', '%', '!', '&', '|', '<', '>', '^', '(', ')', ';'];
    if path
        .chars()
        .any(|ch| ch.is_control() || unsafe_chars.contains(&ch))
    {
        return Err(VmError::Other(format!(
            "UserModeDebug:GuestToolsPath '{path}' contains characters that are unsafe for the \
             guest command/batch wrapper. Use a simple absolute path such as C:\\Tools."
        )));
    }
    let bytes = path.as_bytes();
    let drive_absolute = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/');
    if !drive_absolute && !path.starts_with(r"\\") {
        return Err(VmError::Other(format!(
            "UserModeDebug:GuestToolsPath '{path}' must be an absolute Windows path such as \
             C:\\Tools."
        )));
    }
    Ok(path)
}

fn umd_temp_dir(vm: &ActiveVm) -> String {
    let dir = vm.guest.temp_dir.trim_end_matches(['\\', '/']);
    let unsafe_chars = [
        '"', '\'', '%', '!', '&', '|', '<', '>', '^', '(', ')', ';', ' ',
    ];
    if dir.is_empty()
        || dir
            .chars()
            .any(|ch| ch.is_control() || unsafe_chars.contains(&ch))
    {
        r"C:\Windows\Temp".to_string()
    } else {
        dir.to_string()
    }
}

fn install_candidates(tools: &str) -> Vec<String> {
    let tools = tools.trim_end_matches(['\\', '/']);
    vec![
        format!(r"{tools}\x64dbg\x64\x64dbg.exe"),
        format!(r"{tools}\x64dbg\release\x64\x64dbg.exe"),
        format!(r"{tools}\x64dbg\x64dbg.exe"),
        format!(r"{tools}\x64\x64dbg.exe"),
        format!(r"{tools}\x64dbg.exe"),
        format!(r"{tools}\x64dbg\x32\x32dbg.exe"),
        format!(r"{tools}\x32dbg\x32\x32dbg.exe"),
        format!(r"{tools}\x32dbg\release\x32\x32dbg.exe"),
        format!(r"{tools}\x32dbg\x32dbg.exe"),
        format!(r"{tools}\x32\x32dbg.exe"),
        format!(r"{tools}\x32dbg.exe"),
        format!(r"{tools}\x86dbg\x32dbg.exe"),
        format!(r"{tools}\x86dbg.exe"),
    ]
}

fn arch_of_exe(path: &str) -> Option<UmdArch> {
    let name = path.rsplit(['\\', '/']).next().unwrap_or(path);
    if name.eq_ignore_ascii_case("x64dbg.exe") {
        Some(UmdArch::X64)
    } else if name.eq_ignore_ascii_case("x32dbg.exe") || name.eq_ignore_ascii_case("x86dbg.exe") {
        Some(UmdArch::X86)
    } else {
        None
    }
}

fn arch_of_process(name: &str) -> Option<UmdArch> {
    let base = name.trim_end_matches(".exe").to_ascii_lowercase();
    match base.as_str() {
        "x64dbg" => Some(UmdArch::X64),
        "x32dbg" | "x86dbg" => Some(UmdArch::X86),
        _ => None,
    }
}

fn normalize_process_name(name: &str) -> String {
    if name.to_ascii_lowercase().ends_with(".exe") {
        name.to_string()
    } else {
        format!("{name}.exe")
    }
}

fn guest_parent(path: &str) -> Option<String> {
    let index = path.rfind(['\\', '/'])?;
    let parent = &path[..index];
    if parent.is_empty() {
        return None;
    }
    if parent.len() == 2 && parent.as_bytes()[1] == b':' {
        return Some(format!("{parent}\\"));
    }
    Some(parent.to_string())
}

fn guest_config_path(exe: &str) -> Option<String> {
    let dir = guest_parent(exe)?;
    Some(format!(r"{dir}\mcp_config.json"))
}

fn merge_mcp_config(
    existing: Option<Value>,
    arch: UmdArch,
    fallback_token: &str,
) -> (Value, String, bool) {
    let mut value = existing
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    let object = value
        .as_object_mut()
        .expect("merge_mcp_config always starts from an object");
    let existing_token = object
        .get("AuthToken")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(str::to_string);
    let fallback = fallback_token.trim();
    let (token, generated) = if let Some(token) = existing_token {
        (token, false)
    } else if !fallback.is_empty() {
        (fallback.to_string(), false)
    } else {
        (Uuid::new_v4().simple().to_string(), true)
    };
    object.insert("IpAddress".to_string(), json!("0.0.0.0"));
    object.insert("Port".to_string(), json!(arch.port()));
    object.insert("AutoStart".to_string(), json!(true));
    object.insert("AuthToken".to_string(), json!(token));
    (value, token, generated)
}

fn parse_rpc_payload(body: &str) -> Result<Value, serde_json::Error> {
    let trimmed = body.trim_start();
    if trimmed.starts_with("event:") || trimmed.starts_with("data:") {
        let mut last = None;
        for line in body.lines() {
            if let Some(data) = line.strip_prefix("data:") {
                let data = data.trim();
                if !data.is_empty()
                    && data != "[DONE]"
                    && let Ok(value) = serde_json::from_str(data)
                {
                    last = Some(value);
                }
            }
        }
        if let Some(value) = last {
            return Ok(value);
        }
    }
    serde_json::from_str(body)
}

struct PreparedCall {
    request_tool: String,
    arguments: Value,
    note: Option<String>,
}

/// Normalize arguments that x64dbg-mcp formats into x64dbg command expressions.
///
/// `DumpMemory` formats its `size` as a decimal integer inside a `savedata`
/// command. x64dbg evaluates bare command numbers as hexadecimal, so a JSON
/// size of 48 becomes `savedata ..., 48` and dumps 0x48 bytes. The forwarding
/// layer converts plain decimal sizes to an explicit `0x...` expression,
/// preserves explicit `0x...` forms, and normalizes `...h`/`...n` suffixes to
/// `0x...` because x64dbg's expression evaluator returns 0 for them. It
/// executes the equivalent `savedata` command directly (through x64dbg-mcp's
/// `ExecuteDebuggerCommand`) so every size is represented correctly, including
/// hex values containing a-f.
fn prepare_forwarded_call(tool: &str, arguments: Value) -> Result<PreparedCall, VmError> {
    if tool.eq_ignore_ascii_case("DumpMemory") {
        return rewrite_dump_memory_call(arguments);
    }
    Ok(PreparedCall {
        request_tool: tool.to_string(),
        arguments,
        note: None,
    })
}

fn rewrite_dump_memory_call(arguments: Value) -> Result<PreparedCall, VmError> {
    let object = arguments.as_object().ok_or_else(|| {
        VmError::Refused(
            "DumpMemory arguments must be a JSON object with address, size, and filePath."
                .to_string(),
        )
    })?;
    let address = normalize_dump_address(object.get("address"))?;
    let size = normalize_dump_size(object.get("size"))?;
    let file_path = normalize_dump_file_path(object.get("filePath"))?;
    let command = format!("savedata \"{file_path}\", {address}, {size}");
    Ok(PreparedCall {
        request_tool: "ExecuteDebuggerCommand".to_string(),
        arguments: json!({ "command": command }),
        note: Some(format!(
            "ntwork-mcp forwarding note: DumpMemory was executed as savedata with size \
             expression `{size}` (plain decimal and h/n forms are normalized to hexadecimal; \
             explicit 0x forms are preserved)."
        )),
    })
}

fn normalize_dump_address(value: Option<&Value>) -> Result<String, VmError> {
    let address = match value {
        Some(Value::String(value)) => value.trim().to_string(),
        Some(Value::Number(value)) => value
            .as_u64()
            .map(|value| format!("0x{value:X}"))
            .ok_or_else(|| {
                VmError::Refused(
                    "DumpMemory address must be a non-negative integer or an expression string."
                        .to_string(),
                )
            })?,
        Some(_) | None => {
            return Err(VmError::Refused(
                "DumpMemory address is required (hex address or x64dbg expression).".to_string(),
            ));
        }
    };
    if address.is_empty() {
        return Err(VmError::Refused(
            "DumpMemory address must not be empty.".to_string(),
        ));
    }
    if address.contains('"') || address.chars().any(char::is_control) {
        return Err(VmError::Refused(
            "DumpMemory address must not contain quotes or control characters.".to_string(),
        ));
    }
    Ok(address)
}

fn normalize_dump_size(value: Option<&Value>) -> Result<String, VmError> {
    let value = value
        .ok_or_else(|| VmError::Refused("DumpMemory size is required (bytes).".to_string()))?;
    match value {
        Value::Number(number) => {
            let bytes = number.as_u64().ok_or_else(|| {
                VmError::Refused(
                    "DumpMemory size must be a positive integer number of bytes.".to_string(),
                )
            })?;
            if bytes == 0 {
                return Err(VmError::Refused(
                    "DumpMemory size must be greater than zero.".to_string(),
                ));
            }
            Ok(format!("0x{bytes:X}"))
        }
        Value::String(text) => {
            let text = text.trim();
            if text.is_empty() {
                return Err(VmError::Refused(
                    "DumpMemory size must not be empty.".to_string(),
                ));
            }
            if let Some(digits) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
                parse_dump_size_number(digits, 16, text)?;
                return Ok(text.to_string());
            }
            if let Some(digits) = text.strip_suffix('h').or_else(|| text.strip_suffix('H')) {
                parse_dump_size_number(digits, 16, text)?;
                // x64dbg's expression evaluator returns 0 for an h suffix; use the
                // equivalent explicit 0x form so the requested byte count is kept.
                return Ok(format!("0x{digits}"));
            }
            if let Some(digits) = text.strip_suffix('n').or_else(|| text.strip_suffix('N')) {
                let value = parse_dump_size_number(digits, 10, text)?;
                return Ok(format!("0x{value:X}"));
            }
            if text.chars().all(|ch| ch.is_ascii_digit()) {
                let bytes = text.parse::<u64>().map_err(|_| {
                    VmError::Refused(format!(
                        "DumpMemory size '{text}' is not a valid byte count."
                    ))
                })?;
                if bytes == 0 {
                    return Err(VmError::Refused(
                        "DumpMemory size must be greater than zero.".to_string(),
                    ));
                }
                return Ok(format!("0x{bytes:X}"));
            }
            Err(VmError::Refused(format!(
                "DumpMemory size '{text}' is neither decimal nor an explicit 0x/h/n form."
            )))
        }
        _ => Err(VmError::Refused(
            "DumpMemory size must be an integer number or a string such as \"0x30\", \"30h\", \
             or \"48n\"."
                .to_string(),
        )),
    }
}

fn parse_dump_size_number(digits: &str, radix: u32, original: &str) -> Result<u64, VmError> {
    let valid = !digits.is_empty()
        && digits.chars().all(|ch| match radix {
            16 => ch.is_ascii_hexdigit(),
            _ => ch.is_ascii_digit(),
        });
    if !valid {
        return Err(VmError::Refused(format!(
            "DumpMemory size '{original}' has an invalid {} number.",
            if radix == 16 {
                "hexadecimal"
            } else {
                "decimal"
            }
        )));
    }
    let value = u64::from_str_radix(digits, radix)
        .map_err(|_| VmError::Refused(format!("DumpMemory size '{original}' is too large.")))?;
    if value == 0 {
        return Err(VmError::Refused(
            "DumpMemory size must be greater than zero.".to_string(),
        ));
    }
    Ok(value)
}

fn normalize_dump_file_path(value: Option<&Value>) -> Result<String, VmError> {
    let path = match value {
        Some(Value::String(value)) => value.trim(),
        _ => {
            return Err(VmError::Refused(
                "DumpMemory filePath is required and must be a string.".to_string(),
            ));
        }
    };
    if path.is_empty() {
        return Err(VmError::Refused(
            "DumpMemory filePath must not be empty.".to_string(),
        ));
    }
    if path.contains('"') || path.chars().any(char::is_control) {
        return Err(VmError::Refused(
            "DumpMemory filePath must not contain quotes or control characters.".to_string(),
        ));
    }
    Ok(path.to_string())
}

fn format_tool_result(session: &UmdSession, tool: &str, result: Value) -> String {
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut out = format!(
        "x64dbg tool '{tool}' [{}] on VM '{}' via {}:{} -> {}\n",
        session.arch.label(),
        session.vm_name,
        session.guest_ip,
        session.port,
        if is_error { "ERROR" } else { "OK" }
    );
    let mut emitted = false;
    if let Some(content) = result.get("content").and_then(Value::as_array) {
        for block in content {
            emitted = true;
            match block.get("type").and_then(Value::as_str) {
                Some("text") => {
                    out.push_str(block.get("text").and_then(Value::as_str).unwrap_or(""));
                    if !out.ends_with('\n') {
                        out.push('\n');
                    }
                }
                Some(kind) => {
                    out.push_str(&format!(
                        "[{kind} content] {}\n",
                        truncate_chars(&one_line(&block.to_string()), 4096)
                    ));
                }
                None => {
                    out.push_str(&format!(
                        "[content] {}\n",
                        truncate_chars(&one_line(&block.to_string()), 4096)
                    ));
                }
            }
        }
    }
    if !emitted {
        out.push_str(&truncate_output(
            serde_json::to_string_pretty(&result).unwrap_or_else(|_| result.to_string()),
            PROXY_OUTPUT_LIMIT,
        ));
        out.push('\n');
    }
    if let Some(meta) = result.get("_meta") {
        out.push_str(&format!(
            "_meta: {}\n",
            truncate_chars(&one_line(&meta.to_string()), 4096)
        ));
    }
    truncate_output(out, PROXY_OUTPUT_LIMIT)
}

fn is_auth_error(error: &VmError) -> bool {
    let text = error.to_string().to_ascii_lowercase();
    text.contains("http 401") || text.contains("bearer token") || text.contains("unauthorized")
}

fn is_method_not_found(error: &VmError) -> bool {
    let text = error.to_string().to_ascii_lowercase();
    text.contains("-32601") || text.contains("method not found")
}

fn command_detail(report: &crate::guest::CommandReport) -> String {
    let stdout = one_line(&report.stdout);
    let stderr = one_line(&report.stderr);
    let mut detail = format!(
        "exit {:?}; stdout: {}; stderr: {}",
        report.job.exit_code,
        truncate_chars(&stdout, 800),
        truncate_chars(&stderr, 800)
    );
    if !report.finished {
        detail.push_str("; the command did not finish within the wait budget");
    }
    detail
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push_str("...");
    out
}

fn truncate_output(mut text: String, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push_str("\n... [output truncated by ntwork-mcp]");
    text
}

fn temp_path(prefix: &str, extension: &str) -> PathBuf {
    let dir = std::env::temp_dir().join("ntwork-mcp").join("umd");
    let _ = std::fs::create_dir_all(&dir);
    dir.join(format!("{prefix}-{}.{extension}", Uuid::new_v4().simple()))
}

fn ps_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn host_command(program: impl AsRef<OsStr>) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(program);
    #[cfg(windows)]
    {
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_architecture_names() {
        assert_eq!(UmdArch::parse(None).unwrap(), UmdArch::X64);
        assert_eq!(UmdArch::parse(Some("x64")).unwrap(), UmdArch::X64);
        assert_eq!(UmdArch::parse(Some("x86")).unwrap(), UmdArch::X86);
        assert_eq!(UmdArch::parse(Some("x32dbg")).unwrap(), UmdArch::X86);
        assert!(UmdArch::parse(Some("arm64")).is_err());
    }

    #[test]
    fn maps_process_and_exe_names_to_architectures() {
        assert_eq!(
            arch_of_exe(r"C:\Tools\x64dbg\x64\x64dbg.exe"),
            Some(UmdArch::X64)
        );
        assert_eq!(arch_of_exe(r"C:\Tools\x86dbg.exe"), Some(UmdArch::X86));
        assert_eq!(arch_of_process("x64dbg.exe"), Some(UmdArch::X64));
        assert_eq!(arch_of_process("x32dbg"), Some(UmdArch::X86));
        assert_eq!(arch_of_process("consent.exe"), None);
    }

    #[test]
    fn resolves_config_next_to_debugger() {
        assert_eq!(
            guest_config_path(r"C:\Tools\x64dbg\x64\x64dbg.exe").unwrap(),
            r"C:\Tools\x64dbg\x64\mcp_config.json"
        );
        assert_eq!(
            guest_parent(r"C:\Tools\x64dbg\x64\x64dbg.exe").unwrap(),
            r"C:\Tools\x64dbg\x64"
        );
        assert!(guest_config_path("x64dbg.exe").is_none());
    }

    #[test]
    fn merge_config_preserves_token_and_forces_network_bind() {
        let existing = json!({
            "IpAddress": "127.0.0.1",
            "Port": 1,
            "AutoStart": false,
            "AuthToken": "keep-me",
            "Extra": "value"
        });
        let (value, token, generated) = merge_mcp_config(Some(existing), UmdArch::X64, "");
        assert_eq!(token, "keep-me");
        assert!(!generated);
        assert_eq!(value["IpAddress"], "0.0.0.0");
        assert_eq!(value["Port"], json!(X64_PORT));
        assert_eq!(value["AutoStart"], true);
        assert_eq!(value["AuthToken"], "keep-me");
        assert_eq!(value["Extra"], "value");
    }

    #[test]
    fn merge_config_uses_fallback_then_generates() {
        let (value, token, generated) = merge_mcp_config(None, UmdArch::X86, "fallback-token");
        assert_eq!(token, "fallback-token");
        assert!(!generated);
        assert_eq!(value["Port"], json!(X86_PORT));
        assert_eq!(value["AuthToken"], "fallback-token");

        let (_, generated_token, generated) = merge_mcp_config(None, UmdArch::X64, "");
        assert!(generated);
        assert_eq!(generated_token.len(), 32);
    }

    #[test]
    fn guest_tools_path_validation_rejects_batch_metacharacters() {
        assert_eq!(normalized_guest_tools(r"C:\Tools").unwrap(), r"C:\Tools");
        assert_eq!(normalized_guest_tools(r"C:\Tools\").unwrap(), r"C:\Tools");
        assert!(normalized_guest_tools(r"C:\Tools & More").is_err());
        assert!(normalized_guest_tools("Tools").is_err());
        assert!(normalized_guest_tools("").is_err());
    }

    #[test]
    fn candidates_include_standard_and_flat_layouts() {
        let candidates = install_candidates(r"C:\Tools");
        assert!(candidates.contains(&r"C:\Tools\x64dbg\x64\x64dbg.exe".to_string()));
        assert!(candidates.contains(&r"C:\Tools\x64dbg\x32\x32dbg.exe".to_string()));
        assert!(candidates.contains(&r"C:\Tools\x64dbg.exe".to_string()));
        assert!(candidates.contains(&r"C:\Tools\x86dbg.exe".to_string()));
    }

    #[test]
    fn parses_plain_and_sse_rpc_payloads() {
        let plain = r#"{"jsonrpc":"2.0","id":1,"result":{"ok":true}}"#;
        assert_eq!(parse_rpc_payload(plain).unwrap()["result"]["ok"], true);
        let sse = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{}}\n\n";
        assert_eq!(parse_rpc_payload(sse).unwrap()["id"], 2);
    }

    #[test]
    fn launch_modes_parse() {
        assert_eq!(LaunchMode::parse("").unwrap(), LaunchMode::Auto);
        assert_eq!(
            LaunchMode::parse("interactive").unwrap(),
            LaunchMode::Interactive
        );
        assert_eq!(LaunchMode::parse("WMI").unwrap(), LaunchMode::System);
        assert!(LaunchMode::parse("manual").is_err());
    }

    #[test]
    fn output_truncation_is_utf8_safe() {
        let text = "x".repeat(10) + "\u{4e2d}\u{6587}";
        let truncated = truncate_output(text, 11);
        assert!(truncated.contains("truncated by ntwork-mcp"));
    }

    #[test]
    fn dump_memory_normalizes_plain_decimal_size_to_hex_savedata() {
        let call = prepare_forwarded_call(
            "DumpMemory",
            json!({
                "address": "0x140000000",
                "size": 48,
                "filePath": r"C:\Tools\dump.bin"
            }),
        )
        .unwrap();
        assert_eq!(call.request_tool, "ExecuteDebuggerCommand");
        assert_eq!(
            call.arguments["command"],
            r#"savedata "C:\Tools\dump.bin", 0x140000000, 0x30"#
        );
        assert!(call.note.unwrap().contains("0x30"));
    }

    #[test]
    fn dump_memory_preserves_0x_and_normalizes_suffixes() {
        for (size, expected) in [("0x1A", "0x1A"), ("30h", "0x30"), ("48n", "0x30")] {
            let call = prepare_forwarded_call(
                "DumpMemory",
                json!({
                    "address": "0x140000000",
                    "size": size,
                    "filePath": r"C:\Tools\dump.bin"
                }),
            )
            .unwrap();
            assert_eq!(
                call.arguments["command"],
                format!(r#"savedata "C:\Tools\dump.bin", 0x140000000, {expected}"#)
            );
        }
    }

    #[test]
    fn dump_memory_normalizes_decimal_string_and_integer_address() {
        let call = prepare_forwarded_call(
            "dumpmemory",
            json!({
                "address": 0x140001000u64,
                "size": "48",
                "filePath": r"C:\Tools\dump.bin"
            }),
        )
        .unwrap();
        assert_eq!(
            call.arguments["command"],
            r#"savedata "C:\Tools\dump.bin", 0x140001000, 0x30"#
        );
    }

    #[test]
    fn dump_memory_rejects_invalid_size_and_unsafe_paths() {
        let bad_size = prepare_forwarded_call(
            "DumpMemory",
            json!({"address": "0x1", "size": "xyz", "filePath": r"C:\dump.bin"}),
        );
        assert!(bad_size.is_err());

        let zero_size = prepare_forwarded_call(
            "DumpMemory",
            json!({"address": "0x1", "size": 0, "filePath": r"C:\dump.bin"}),
        );
        assert!(zero_size.is_err());

        let unsafe_path = prepare_forwarded_call(
            "DumpMemory",
            json!({"address": "0x1", "size": 48, "filePath": "C:\\bad\"path.bin"}),
        );
        assert!(unsafe_path.is_err());
    }

    #[test]
    fn non_dump_tools_are_forwarded_unchanged() {
        let call =
            prepare_forwarded_call("ReadMemory", json!({"address": "0x140000000", "size": 48}))
                .unwrap();
        assert_eq!(call.request_tool, "ReadMemory");
        assert_eq!(call.arguments["size"], 48);
        assert!(call.note.is_none());
    }

    #[test]
    fn token_never_appears_in_session_summary() {
        let session = UmdSession {
            arch: UmdArch::X64,
            vm_name: "vm".to_string(),
            vmx_path: r"C:\VMs\vm.vmx".to_string(),
            guest_ip: "192.0.2.10".to_string(),
            port: X64_PORT,
            token: "super-secret-token".to_string(),
            exe_path: r"C:\Tools\x64dbg\x64\x64dbg.exe".to_string(),
            source: "test".to_string(),
        };
        assert!(!session.summary().contains("super-secret-token"));
    }
}
