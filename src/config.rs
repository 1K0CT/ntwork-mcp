use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

/// Root config. Keeps windbg-mcp's appsettings.json section names so existing
/// files load unchanged, while moving per-VM resources down to each instance:
///
///   - credentials, headless mode, KDNET, Frida        (as in windbg-mcp)
///   - guest agent ports / base URL                   (per VM; global = default)
///   - snapshot policy (delete flag, protected names,
///     last-snapshot guard, known-good snapshot)      (per VM; global = default)
///   - operation timeouts                             (per VM override; global = default)
///
/// Unknown sections (KernelDebug, Logging, ...) are ignored.
#[derive(Clone, Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase")]
pub struct AppConfig {
    #[serde(default)]
    pub vm: VmConfig,
    /// Global snapshot-policy defaults. Prefer each VM's `Snapshots` block.
    #[serde(default)]
    pub security: SecurityConfig,
    /// Global guest-agent defaults. Prefer each VM's `Guest` block.
    #[serde(default)]
    pub guest: GuestConfig,
    /// Global operation-timeout defaults. Prefer each VM's `Timeouts` block.
    #[serde(default)]
    pub timeouts: TimeoutConfig,
    /// Global user-mode debugging dependency (x64dbg + x64dbg-mcp plugin).
    /// This is a host-level resource, not a per-VM field.
    #[serde(default)]
    pub user_mode_debug: UserModeDebugConfig,
    /// Global kernel-debugging engine settings. The KDNET port/key stay on
    /// each VM instance under `Kdnet`.
    #[serde(default)]
    pub kernel_debug: KernelDebugConfig,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct KernelDebugConfig {
    /// Debugger root containing dbgeng.dll, DbgModel.dll, winext\, and winxp\.
    #[serde(default)]
    pub engine_path: String,
    /// Semicolon-separated extension directories. Empty derives
    /// `<EnginePath>\winext;<EnginePath>\winxp`.
    #[serde(default)]
    pub extension_path: String,
    /// Symbol path applied at session start.
    #[serde(default)]
    pub symbol_path: String,
    /// Optional JavaScript extension files loaded after JsProvider.
    #[serde(default)]
    pub scripts: Vec<String>,
    #[serde(default = "default_kd_startup_seconds")]
    pub startup_timeout_seconds: u64,
    #[serde(default = "default_kd_command_seconds")]
    pub command_timeout_seconds: u64,
    /// Run UDP/guest-BCD checks before AttachKernel.
    #[serde(default = "default_true")]
    pub preflight: bool,
    /// Query bcdedit /dbgsettings when guest operations are available.
    #[serde(default = "default_true")]
    pub preflight_guest_bcd: bool,
}

impl Default for KernelDebugConfig {
    fn default() -> Self {
        Self {
            engine_path: String::new(),
            extension_path: String::new(),
            symbol_path: default_kd_symbol_path(),
            scripts: Vec::new(),
            startup_timeout_seconds: default_kd_startup_seconds(),
            command_timeout_seconds: default_kd_command_seconds(),
            preflight: true,
            preflight_guest_bcd: true,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct UserModeDebugConfig {
    /// Host x64dbg root containing the MCP plugin:
    /// `<root>\x64\x64dbg.exe` and `<root>\x32\x32dbg.exe`.
    #[serde(default)]
    pub x64dbg_path: String,
    /// Guest directory used for the deployed debugger.
    #[serde(default = "default_guest_tools_path")]
    pub guest_tools_path: String,
    #[serde(default = "default_umd_startup_seconds")]
    pub startup_timeout_seconds: u64,
    /// Optional global bearer-token fallback when a running debugger's
    /// mcp_config.json cannot be read.
    #[serde(default)]
    pub auth_token: String,
    /// "auto" (interactive VIX, then SYSTEM via WMI), "interactive", or "system".
    #[serde(default = "default_umd_launch_mode")]
    pub launch_mode: String,
}

impl Default for UserModeDebugConfig {
    fn default() -> Self {
        Self {
            x64dbg_path: String::new(),
            guest_tools_path: default_guest_tools_path(),
            startup_timeout_seconds: default_umd_startup_seconds(),
            auth_token: String::new(),
            launch_mode: default_umd_launch_mode(),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct VmConfig {
    #[serde(default = "default_vmrun_path")]
    pub vmrun_path: String,
    /// Optional explicit path to Workstation's vmware.exe (used to reopen a
    /// tab after snapshot operations). Empty = derive from VmrunPath.
    #[serde(default)]
    pub vmware_ui_path: String,
    /// Name of the VM activated at startup. Empty = first configured instance.
    #[serde(default)]
    pub default_vm: String,
    #[serde(default)]
    pub instances: Vec<VmInstanceConfig>,
}

impl Default for VmConfig {
    fn default() -> Self {
        Self {
            vmrun_path: default_vmrun_path(),
            vmware_ui_path: String::new(),
            default_vm: String::new(),
            instances: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct VmInstanceConfig {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub vmx_path: String,
    /// VM encryption password (passed to vmrun as -vp).
    #[serde(default)]
    pub vm_password: String,
    #[serde(default)]
    pub guest_username: String,
    #[serde(default)]
    pub guest_password: String,
    /// Preferred startup mode. Defaults to `false` (GUI) so a VM started by
    /// this server keeps its VMware Workstation tab. Set `true` only for
    /// intentional background/headless automation.
    #[serde(default)]
    pub headless: bool,
    /// Reserved for kernel debugging (not implemented yet).
    #[serde(default)]
    pub kdnet: Option<KdnetConfig>,
    /// Reserved for Frida integration (not implemented yet).
    #[serde(default)]
    pub frida: Option<FridaConfig>,
    /// Reopen this VM's Workstation tab after snapshot create/delete/restore.
    /// Workstation closes the tab for powered-off VM snapshot operations; the
    /// server re-opens it with `vmware.exe <vmx>` without powering the VM on.
    /// Only effective while Workstation is running. Default: true.
    #[serde(default = "default_true")]
    pub restore_tab: bool,
    /// Per-VM guest-agent overrides (ports and base URL).
    #[serde(default)]
    pub guest: Option<GuestOverrides>,
    /// Per-VM snapshot policy.
    #[serde(default)]
    pub snapshots: Option<SnapshotOverrides>,
    /// Per-VM operation timeout overrides.
    #[serde(default)]
    pub timeouts: Option<TimeoutOverrides>,
}

#[derive(Clone, Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase")]
pub struct KdnetConfig {
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub key: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct FridaConfig {
    #[serde(default = "default_frida_port")]
    pub port: u16,
    #[serde(default = "default_frida_server_path")]
    pub server_path: String,
}

impl Default for FridaConfig {
    fn default() -> Self {
        Self {
            port: default_frida_port(),
            server_path: default_frida_server_path(),
        }
    }
}

/// Resolved guest-agent settings for one VM.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct GuestConfig {
    #[serde(default = "default_dbgsrv_port")]
    pub dbgsrv_port: u16,
    #[serde(default = "default_agent_port")]
    pub agent_port: u16,
    #[serde(default)]
    pub agent_base_url: String,
    #[serde(default = "default_true")]
    pub prefer_agent: bool,
    /// Guest directory for temporary command/transfer files.
    #[serde(default = "default_guest_temp_dir")]
    pub temp_dir: String,
}

impl Default for GuestConfig {
    fn default() -> Self {
        Self {
            dbgsrv_port: default_dbgsrv_port(),
            agent_port: default_agent_port(),
            agent_base_url: String::new(),
            prefer_agent: true,
            temp_dir: default_guest_temp_dir(),
        }
    }
}

/// Per-VM guest-agent overrides. Missing fields inherit the global `Guest`
/// section (which itself defaults to 5064 / 24447 / auto URL / prefer agent).
#[derive(Clone, Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase")]
pub struct GuestOverrides {
    #[serde(default)]
    pub dbgsrv_port: Option<u16>,
    #[serde(default)]
    pub agent_port: Option<u16>,
    #[serde(default)]
    pub agent_base_url: Option<String>,
    #[serde(default)]
    pub prefer_agent: Option<bool>,
    #[serde(default)]
    pub temp_dir: Option<String>,
}

/// Global snapshot-policy defaults (windbg-mcp `Security` section).
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct SecurityConfig {
    /// Snapshot deletion is opt-in.
    #[serde(default)]
    pub snapshot_delete_enabled: bool,
    /// Snapshots that can never be deleted or overwritten.
    #[serde(default)]
    pub protected_snapshots: Vec<String>,
    /// Refuse to delete the last remaining snapshot.
    #[serde(default = "default_true")]
    pub prevent_last_snapshot_deletion: bool,
    /// Known-good snapshot advertised in server instructions.
    #[serde(default)]
    pub default_snapshot_name: String,
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            snapshot_delete_enabled: false,
            protected_snapshots: Vec::new(),
            prevent_last_snapshot_deletion: true,
            default_snapshot_name: String::new(),
        }
    }
}

/// Per-VM snapshot policy overrides. Missing fields inherit the global
/// `Security` section. Protected names are unioned with the global list, so a
/// per-VM block can only add protection, never silently remove it.
#[derive(Clone, Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase")]
pub struct SnapshotOverrides {
    #[serde(default)]
    pub delete_enabled: Option<bool>,
    #[serde(default)]
    pub protected_snapshots: Option<Vec<String>>,
    #[serde(default)]
    pub prevent_last_snapshot_deletion: Option<bool>,
    #[serde(default)]
    pub default_snapshot_name: Option<String>,
}

/// Fully resolved snapshot policy for the active VM.
#[derive(Clone, Debug)]
pub struct SnapshotPolicy {
    pub delete_enabled: bool,
    pub protected_snapshots: Vec<String>,
    pub prevent_last_snapshot_deletion: bool,
    pub default_snapshot_name: String,
}

impl SnapshotPolicy {
    /// Policy for ad-hoc targets that do not match a configured instance.
    pub fn from_global(global: &SecurityConfig) -> Self {
        Self {
            delete_enabled: global.snapshot_delete_enabled,
            protected_snapshots: global.protected_snapshots.clone(),
            prevent_last_snapshot_deletion: global.prevent_last_snapshot_deletion,
            default_snapshot_name: global.default_snapshot_name.clone(),
        }
    }

    pub fn is_protected(&self, name: &str) -> bool {
        self.protected_snapshots
            .iter()
            .any(|snapshot| snapshot.eq_ignore_ascii_case(name))
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct TimeoutConfig {
    pub vm_start_seconds: u64,
    pub vm_stop_seconds: u64,
    pub vm_pause_resume_seconds: u64,
    pub vm_snapshot_create_seconds: u64,
    pub vm_snapshot_restore_seconds: u64,
    pub vm_snapshot_delete_seconds: u64,
    pub vm_list_seconds: u64,
    pub vm_tools_check_seconds: u64,
    pub vm_screenshot_seconds: u64,
    /// How long a freshly started/rebooted VM may take to bring VMware Tools
    /// up before get_system_state flags a suspected boot anomaly.
    pub boot_grace_seconds: u64,
    /// Max time vm_start/vm_restart spend waiting for VMware Tools before
    /// returning a boot warning. 0 disables the wait.
    pub tools_wait_seconds: u64,
    /// Extra wait after Tools reports "running" so the guest desktop is ready
    /// before guest operations (notably vm_screenshot) are attempted. Some
    /// guests reject guest auth for ~10s before the desktop appears.
    pub desktop_settle_seconds: u64,
    /// Default timeout for guest command execution.
    pub guest_command_seconds: u64,
    /// Timeout for guest file upload/download operations.
    pub guest_file_transfer_seconds: u64,
}

impl Default for TimeoutConfig {
    fn default() -> Self {
        Self {
            vm_start_seconds: 60,
            vm_stop_seconds: 60,
            vm_pause_resume_seconds: 10,
            vm_snapshot_create_seconds: 120,
            vm_snapshot_restore_seconds: 60,
            vm_snapshot_delete_seconds: 60,
            vm_list_seconds: 10,
            vm_tools_check_seconds: 5,
            vm_screenshot_seconds: 20,
            boot_grace_seconds: 90,
            tools_wait_seconds: 60,
            desktop_settle_seconds: 15,
            guest_command_seconds: 120,
            guest_file_transfer_seconds: 300,
        }
    }
}

/// Per-VM timeout overrides. Any field left out inherits the global value.
#[derive(Clone, Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub struct TimeoutOverrides {
    pub vm_start_seconds: Option<u64>,
    pub vm_stop_seconds: Option<u64>,
    pub vm_pause_resume_seconds: Option<u64>,
    pub vm_snapshot_create_seconds: Option<u64>,
    pub vm_snapshot_restore_seconds: Option<u64>,
    pub vm_snapshot_delete_seconds: Option<u64>,
    pub vm_list_seconds: Option<u64>,
    pub vm_tools_check_seconds: Option<u64>,
    pub vm_screenshot_seconds: Option<u64>,
    pub boot_grace_seconds: Option<u64>,
    pub tools_wait_seconds: Option<u64>,
    pub desktop_settle_seconds: Option<u64>,
    pub guest_command_seconds: Option<u64>,
    pub guest_file_transfer_seconds: Option<u64>,
}

impl VmInstanceConfig {
    pub fn guest_settings(&self, global: &GuestConfig) -> GuestConfig {
        let mut resolved = global.clone();
        if let Some(overrides) = &self.guest {
            if let Some(port) = overrides.dbgsrv_port {
                resolved.dbgsrv_port = port;
            }
            if let Some(port) = overrides.agent_port {
                resolved.agent_port = port;
            }
            if let Some(url) = &overrides.agent_base_url {
                resolved.agent_base_url = url.clone();
            }
            if let Some(prefer) = overrides.prefer_agent {
                resolved.prefer_agent = prefer;
            }
            if let Some(dir) = &overrides.temp_dir {
                resolved.temp_dir = dir.clone();
            }
        }
        resolved
    }

    pub fn snapshot_policy(&self, global: &SecurityConfig) -> SnapshotPolicy {
        let overrides = self.snapshots.as_ref();
        let mut protected = global.protected_snapshots.clone();
        if let Some(extra) = overrides.and_then(|s| s.protected_snapshots.as_ref()) {
            for name in extra {
                if !protected.iter().any(|p| p.eq_ignore_ascii_case(name)) {
                    protected.push(name.clone());
                }
            }
        }
        SnapshotPolicy {
            delete_enabled: overrides
                .and_then(|s| s.delete_enabled)
                .unwrap_or(global.snapshot_delete_enabled),
            protected_snapshots: protected,
            prevent_last_snapshot_deletion: overrides
                .and_then(|s| s.prevent_last_snapshot_deletion)
                .unwrap_or(global.prevent_last_snapshot_deletion),
            default_snapshot_name: overrides
                .and_then(|s| s.default_snapshot_name.clone())
                .unwrap_or_else(|| global.default_snapshot_name.clone()),
        }
    }

    pub fn timeouts(&self, global: &TimeoutConfig) -> TimeoutConfig {
        let mut resolved = global.clone();
        if let Some(overrides) = &self.timeouts {
            macro_rules! apply {
                ($($field:ident),+ $(,)?) => {
                    $(if let Some(value) = overrides.$field {
                        resolved.$field = value;
                    })+
                };
            }
            apply!(
                vm_start_seconds,
                vm_stop_seconds,
                vm_pause_resume_seconds,
                vm_snapshot_create_seconds,
                vm_snapshot_restore_seconds,
                vm_snapshot_delete_seconds,
                vm_list_seconds,
                vm_tools_check_seconds,
                vm_screenshot_seconds,
                boot_grace_seconds,
                tools_wait_seconds,
                desktop_settle_seconds,
                guest_command_seconds,
                guest_file_transfer_seconds,
            );
        }
        resolved
    }
}

impl VmConfig {
    /// Case-insensitive lookup of a configured instance.
    pub fn find_instance(&self, name: &str) -> Option<&VmInstanceConfig> {
        self.instances
            .iter()
            .find(|vm| vm.name.eq_ignore_ascii_case(name))
    }

    /// Instance activated at startup: DefaultVm, else the first configured VM.
    pub fn resolve_default(&self) -> Option<&VmInstanceConfig> {
        if !self.default_vm.trim().is_empty() {
            return self.find_instance(self.default_vm.trim());
        }
        self.instances.first()
    }

    pub fn names(&self) -> Vec<&str> {
        self.instances.iter().map(|vm| vm.name.as_str()).collect()
    }
}

/// Where the config was loaded from.
#[derive(Clone, Debug)]
pub struct ConfigSource {
    pub path: PathBuf,
    pub warnings: Vec<String>,
}

/// Resolve and parse the config file.
///
/// Search order:
///   1. `--config <path>` (handled by the caller)
///   2. `NTWORK_MCP_CONFIG` environment variable
///   3. `config.json` next to the executable
///   4. `appsettings.json` next to the executable (windbg-mcp drop-in)
///   5. `config.json` in the current directory
///   6. `appsettings.json` in the current directory
pub fn load_config(explicit: Option<&Path>) -> Result<(AppConfig, ConfigSource)> {
    let path = resolve_config_path(explicit)?;
    let raw = std::fs::read_to_string(&path)
        .with_context(|| format!("failed to read config file '{}'", path.display()))?;
    let mut config =
        parse_config(&raw).with_context(|| format!("invalid config file '{}'", path.display()))?;

    config.vm.vmrun_path = expand_env_vars(&config.vm.vmrun_path);

    if config.vm.vmrun_path.trim().is_empty() {
        bail!("Vm:VmrunPath is empty. Point it at vmrun.exe.");
    }
    if !Path::new(&config.vm.vmrun_path).is_file() {
        bail!(
            "vmrun not found at '{}'. Install VMware Workstation Pro and set Vm:VmrunPath \
             in the config file (for example \"C:\\\\Program Files (x86)\\\\VMware\\\\\
             VMware Workstation\\\\vmrun.exe\").",
            config.vm.vmrun_path
        );
    }

    for vm in &mut config.vm.instances {
        vm.vmx_path = expand_env_vars(&vm.vmx_path);
    }

    let mut warnings = Vec::new();
    if config.vm.instances.is_empty() {
        warnings.push(
            "No VMs configured under Vm:Instances. Use vm_set_target with a .vmx path, or add \
             instances to the config file."
                .to_string(),
        );
    }
    for vm in &config.vm.instances {
        if !Path::new(&vm.vmx_path).is_file() {
            warnings.push(format!(
                "VM '{}': .vmx file not found at '{}'. Power operations will fail until the path \
                 is corrected.",
                vm.name, vm.vmx_path
            ));
        }
    }

    Ok((config, ConfigSource { path, warnings }))
}

/// Parse and validate config text without touching the filesystem.
pub fn parse_config(raw: &str) -> Result<AppConfig> {
    let config: AppConfig =
        serde_json::from_str(raw).context("expected a JSON object (appsettings.json style)")?;
    validate_instances(&config.vm)?;
    Ok(config)
}

fn validate_instances(vm: &VmConfig) -> Result<()> {
    let mut seen = HashSet::new();
    for instance in &vm.instances {
        let name = instance.name.trim();
        if name.is_empty() {
            bail!("every entry under Vm:Instances needs a non-empty Name");
        }
        if !seen.insert(name.to_ascii_lowercase()) {
            bail!(
                "duplicate VM name '{name}' under Vm:Instances. Names must be unique \
                 (case-insensitive)."
            );
        }
        if instance.vmx_path.trim().is_empty() {
            bail!("VM '{name}' has an empty VmxPath. Set Vm:Instances[{name}]:VmxPath.");
        }
    }

    if !vm.default_vm.trim().is_empty() && vm.find_instance(vm.default_vm.trim()).is_none() {
        bail!(
            "DefaultVm '{}' is not one of the configured VMs. Available: {}.",
            vm.default_vm.trim(),
            if vm.instances.is_empty() {
                "(none)".to_string()
            } else {
                vm.names().join(", ")
            }
        );
    }

    Ok(())
}

fn resolve_config_path(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        if !path.is_file() {
            bail!("config file not found: '{}'", path.display());
        }
        return Ok(path.to_path_buf());
    }

    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(env_path) = std::env::var_os("NTWORK_MCP_CONFIG") {
        let path = PathBuf::from(env_path);
        if path.is_file() {
            return Ok(path);
        }
        candidates.push(path);
    }

    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .unwrap_or_default();
    for dir in [Some(exe_dir), std::env::current_dir().ok()] {
        let Some(dir) = dir else { continue };
        for name in ["config.json", "appsettings.json"] {
            let path = dir.join(name);
            if path.is_file() {
                return Ok(path);
            }
            candidates.push(path);
        }
    }

    bail!(
        "no config file found. Searched: {}. Create config.json next to the executable \
         (or run with --config <path>; see config.example.json).",
        candidates
            .iter()
            .map(|p| format!("'{}'", p.display()))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// Expand `%VAR%` references (Windows-style) in a path.
pub(crate) fn expand_env_vars(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(end_rel) = input[i + 1..].find('%')
        {
            let end = i + 1 + end_rel;
            let name = &input[i + 1..end];
            if !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '(' || c == ')')
                && let Ok(value) = std::env::var(name)
            {
                out.push_str(&value);
                i = end + 1;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn default_vmrun_path() -> String {
    r"C:\Program Files (x86)\VMware\VMware Workstation\vmrun.exe".to_string()
}

fn default_true() -> bool {
    true
}

fn default_frida_port() -> u16 {
    27042
}

fn default_frida_server_path() -> String {
    r"C:\Tools\frida-server.exe".to_string()
}

fn default_dbgsrv_port() -> u16 {
    5064
}

fn default_agent_port() -> u16 {
    24447
}

fn default_guest_temp_dir() -> String {
    r"C:\Windows\Temp".to_string()
}

fn default_guest_tools_path() -> String {
    r"C:\Tools".to_string()
}

fn default_umd_startup_seconds() -> u64 {
    60
}

fn default_umd_launch_mode() -> String {
    "auto".to_string()
}

fn default_kd_startup_seconds() -> u64 {
    30
}

fn default_kd_command_seconds() -> u64 {
    30
}

fn default_kd_symbol_path() -> String {
    r"srv*C:\ProgramData\Dbg\sym*https://msdl.microsoft.com/download/symbols".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> &'static str {
        r#"{
          "Vm": {
            "VmrunPath": "C:\\VMware\\vmrun.exe",
            "DefaultVm": "Win11",
            "Instances": [
              {
                "Name": "Win11",
                "VmxPath": "C:\\VMs\\Win11\\Win11.vmx",
                "VmPassword": "secret",
                "GuestUsername": "user",
                "GuestPassword": "",
                "Headless": true,
                "Kdnet": { "Port": 50002, "Key": "abc" },
                "Frida": { "Port": 27043 },
                "Guest": { "AgentPort": 25555, "PreferAgent": false },
                "Snapshots": {
                  "DeleteEnabled": true,
                  "ProtectedSnapshots": ["known-good"],
                  "DefaultSnapshotName": "clean"
                },
                "Timeouts": { "VmStartSeconds": 90 }
              },
              { "Name": "Win10", "VmxPath": "C:\\VMs\\Win10\\Win10.vmx" }
            ]
          },
          "Security": { "ProtectedSnapshots": ["global-known-good"] },
          "Guest": { "AgentPort": 24447, "DbgsrvPort": 5064 },
          "Timeouts": { "VmStartSeconds": 60, "VmStopSeconds": 45 },
          "KernelDebug": { "Transport": "kdnet" },
          "Logging": { "LogLevel": { "Default": "Information" } }
        }"#
    }

    #[test]
    fn parses_windbg_mcp_style_config_with_per_vm_resources() {
        let config = parse_config(sample()).unwrap();
        assert_eq!(config.vm.instances.len(), 2);
        assert_eq!(config.vm.default_vm, "Win11");
        assert_eq!(config.vm.resolve_default().unwrap().name, "Win11");
        assert_eq!(config.vm.instances[0].kdnet.as_ref().unwrap().port, 50002);
        assert_eq!(
            config.vm.instances[0].frida.as_ref().unwrap().server_path,
            r"C:\Tools\frida-server.exe"
        );
        assert!(!config.vm.instances[1].headless); // GUI default preserves the tab
        assert!(config.vm.instances[1].restore_tab); // default true
        assert_eq!(config.timeouts.vm_start_seconds, 60);
        assert_eq!(config.timeouts.vm_stop_seconds, 45);
        assert!(!config.security.snapshot_delete_enabled);
        assert!(config.security.prevent_last_snapshot_deletion);
    }

    #[test]
    fn per_vm_resources_override_global_defaults() {
        let config = parse_config(sample()).unwrap();
        let win11 = &config.vm.instances[0];

        let guest = win11.guest_settings(&config.guest);
        assert_eq!(guest.agent_port, 25555);
        assert!(!guest.prefer_agent);
        assert_eq!(guest.dbgsrv_port, 5064); // inherited

        let policy = win11.snapshot_policy(&config.security);
        assert!(policy.delete_enabled);
        assert!(policy.is_protected("KNOWN-GOOD"));
        assert!(policy.is_protected("global-known-good")); // union
        assert_eq!(policy.default_snapshot_name, "clean");

        let timeouts = win11.timeouts(&config.timeouts);
        assert_eq!(timeouts.vm_start_seconds, 90); // per-VM
        assert_eq!(timeouts.vm_stop_seconds, 45); // global
    }

    #[test]
    fn vm_without_blocks_inherits_global_policy() {
        let config = parse_config(sample()).unwrap();
        let win10 = &config.vm.instances[1];
        let policy = win10.snapshot_policy(&config.security);
        assert!(!policy.delete_enabled);
        assert!(policy.is_protected("global-known-good"));
        assert!(policy.prevent_last_snapshot_deletion);
        let guest = win10.guest_settings(&config.guest);
        assert_eq!(guest.agent_port, 24447);
        assert!(guest.prefer_agent);
        let timeouts = win10.timeouts(&config.timeouts);
        assert_eq!(timeouts.vm_start_seconds, 60);
    }

    #[test]
    fn default_vm_falls_back_to_first_instance() {
        let raw = r#"{"Vm":{"Instances":[{"Name":"A","VmxPath":"a.vmx"}]}}"#;
        let config = parse_config(raw).unwrap();
        assert_eq!(config.vm.resolve_default().unwrap().name, "A");
    }

    #[test]
    fn rejects_duplicate_names_case_insensitively() {
        let raw = r#"{"Vm":{"Instances":[
            {"Name":"VM","VmxPath":"a.vmx"},
            {"Name":"vm","VmxPath":"b.vmx"}
        ]}}"#;
        let err = parse_config(raw).unwrap_err().to_string();
        assert!(err.contains("duplicate"), "{err}");
    }

    #[test]
    fn rejects_unknown_default_vm() {
        let raw = r#"{"Vm":{"DefaultVm":"Missing","Instances":[
            {"Name":"A","VmxPath":"a.vmx"}
        ]}}"#;
        let err = parse_config(raw).unwrap_err().to_string();
        assert!(err.contains("DefaultVm"), "{err}");
    }

    #[test]
    fn rejects_empty_vmx_path() {
        let raw = r#"{"Vm":{"Instances":[{"Name":"A","VmxPath":""}]}}"#;
        let err = parse_config(raw).unwrap_err().to_string();
        assert!(err.contains("VmxPath"), "{err}");
    }

    #[test]
    fn expands_percent_env_vars() {
        // PATH is guaranteed to exist on Windows and Unix CI.
        let expanded = expand_env_vars("%PATH%/vmrun.exe");
        assert!(!expanded.starts_with('%'), "{expanded}");
        assert!(expanded.ends_with("/vmrun.exe"));
        assert_eq!(expand_env_vars("100%"), "100%");
        assert_eq!(
            expand_env_vars("%NOT_SET_VAR_12345%"),
            "%NOT_SET_VAR_12345%"
        );
    }
}
