//! Parent-side manager for the isolated DbgEng KDNET worker.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command as ProcessCommand};
use tokio::sync::Mutex;

use crate::error::VmError;
use crate::guest::GuestManager;
use crate::vm::VmController;

use super::preflight::{PreflightReport, run_preflight};
use super::protocol::{
    BreakpointInfo, Command, ConnectConfig, KdState, Request, Response, blocked_command,
};

struct KdWorker {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl KdWorker {
    async fn spawn() -> Result<Self, VmError> {
        let path = worker_path();
        if !path.is_file() {
            return Err(VmError::Other(format!(
                "KD worker '{}' is missing. Build both binaries with `cargo build --release`.",
                path.display()
            )));
        }
        let mut child = ProcessCommand::new(&path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|err| {
                VmError::Other(format!(
                    "Cannot start the KD worker '{}': {err}",
                    path.display()
                ))
            })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| VmError::Other("KD worker stdin is unavailable.".to_string()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| VmError::Other("KD worker stdout is unavailable.".to_string()))?;
        Ok(Self {
            child,
            stdin,
            stdout: BufReader::new(stdout),
            next_id: 1,
        })
    }

    async fn request(&mut self, command: Command, timeout: Duration) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        let request = Request { id, command };
        let line = serde_json::to_string(&request)
            .map_err(|err| format!("Cannot encode KD request: {err}"))?;
        self.stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|err| format!("KD worker stdin write failed: {err}"))?;
        self.stdin
            .write_all(b"\n")
            .await
            .map_err(|err| format!("KD worker stdin write failed: {err}"))?;
        self.stdin
            .flush()
            .await
            .map_err(|err| format!("KD worker stdin flush failed: {err}"))?;

        let read = async {
            loop {
                let mut line = String::new();
                let read = self
                    .stdout
                    .read_line(&mut line)
                    .await
                    .map_err(|err| format!("KD worker stdout read failed: {err}"))?;
                if read == 0 {
                    return Err("KD worker stdout closed (worker exited).".to_string());
                }
                if line.trim().is_empty() {
                    continue;
                }
                let response: Response = serde_json::from_str(line.trim())
                    .map_err(|err| format!("Invalid KD worker response: {err}"))?;
                if response.id != id {
                    continue;
                }
                if response.ok {
                    return Ok(response.result.unwrap_or(Value::Null));
                }
                return Err(response
                    .error
                    .unwrap_or_else(|| "KD worker reported an error.".to_string()));
            }
        };
        tokio::time::timeout(timeout, read)
            .await
            .map_err(|_| format!("KD request timed out after {}s.", timeout.as_secs()))?
    }

    async fn kill(mut self) {
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
    }
}

pub struct KernelDebugManager {
    controller: Arc<VmController>,
    guest: Arc<GuestManager>,
    worker: Mutex<Option<KdWorker>>,
    state: RwLock<KdState>,
    last_preflight: RwLock<Option<PreflightReport>>,
}

impl KernelDebugManager {
    pub fn new(controller: Arc<VmController>, guest: Arc<GuestManager>) -> Arc<Self> {
        Arc::new(Self {
            controller,
            guest,
            worker: Mutex::new(None),
            state: RwLock::new(KdState::disconnected()),
            last_preflight: RwLock::new(None),
        })
    }

    fn cached_state(&self) -> KdState {
        self.state
            .read()
            .map(|state| state.clone())
            .unwrap_or_else(|_| KdState::disconnected())
    }

    fn set_state(&self, state: KdState) {
        if let Ok(mut guard) = self.state.write() {
            *guard = state;
        }
    }

    fn config(&self) -> crate::config::KernelDebugConfig {
        self.controller.config().kernel_debug.clone()
    }

    pub async fn connect(&self) -> Result<String, VmError> {
        let mut guard = self.worker.lock().await;
        if guard.is_some() {
            return Err(VmError::Refused(
                "Kernel debugger is already connected. Call kd_disconnect first.".to_string(),
            ));
        }
        let vm = self.controller.guest_ready().await?;
        let (port, key) = vm
            .kdnet
            .as_ref()
            .map(|kd| (kd.port, kd.key.clone()))
            .unwrap_or((0, String::new()));
        if port == 0 || key.trim().is_empty() {
            return Err(VmError::Refused(format!(
                "Active VM '{}' has no complete Kdnet configuration (Port and Key are required).",
                vm.name
            )));
        }
        let cfg = self.config();
        let engine = PathBuf::from(cfg.engine_path.trim());
        if cfg.engine_path.trim().is_empty() || !engine.join("dbgeng.dll").is_file() {
            return Err(VmError::Refused(format!(
                "KernelDebug:EnginePath '{}' does not contain dbgeng.dll. Set it to the debugger \
                 root (for example F:\\Windows Kits\\10\\Debuggers\\x64).",
                cfg.engine_path
            )));
        }

        let preflight = run_preflight(&self.guest, &cfg, port, &key).await?;
        if let Ok(mut guard) = self.last_preflight.write() {
            *guard = Some(preflight.clone());
        }
        let connect_cfg = ConnectConfig {
            engine_path: cfg.engine_path.clone(),
            extension_path: cfg.extension_path.clone(),
            symbol_path: cfg.symbol_path.clone(),
            scripts: cfg.scripts.clone(),
            port,
            key,
            startup_timeout_seconds: cfg.startup_timeout_seconds,
            command_timeout_seconds: cfg.command_timeout_seconds,
        };
        let startup = Duration::from_secs(cfg.startup_timeout_seconds.clamp(5, 300));
        let worker = KdWorker::spawn().await?;
        let mut worker = worker;
        let result = worker.request(Command::Connect(connect_cfg), startup).await;
        match result {
            Ok(value) => {
                let state: KdState = serde_json::from_value(value).map_err(|err| {
                    VmError::Other(format!(
                        "KD worker returned an invalid connect state: {err}"
                    ))
                })?;
                self.set_state(state.clone());
                *guard = Some(worker);
                Ok(format_connect(&preflight, &state))
            }
            Err(err) => {
                worker.kill().await;
                self.set_state(KdState::disconnected());
                Err(VmError::Other(format!(
                    "KDNET connect failed: {err}\n\n{}",
                    format_preflight(&preflight)
                )))
            }
        }
    }

    pub async fn disconnect(&self) -> Result<String, VmError> {
        let mut guard = self.worker.lock().await;
        let Some(mut worker) = guard.take() else {
            self.set_state(KdState::disconnected());
            return Ok("Kernel debugger is not connected.".to_string());
        };
        let result = worker
            .request(Command::Disconnect, Duration::from_secs(15))
            .await;
        worker.kill().await;
        self.set_state(KdState::disconnected());
        match result {
            Ok(_) => Ok("Kernel debugger disconnected; target resumed.".to_string()),
            Err(err) => Ok(format!(
                "Kernel debugger disconnected with a worker warning: {err}. The worker was \
                 terminated; verify VM state with get_system_state."
            )),
        }
    }

    pub async fn disconnect_quiet(&self) {
        let _ = self.disconnect().await;
    }

    pub async fn state(&self) -> KdState {
        let mut guard = self.worker.lock().await;
        let Some(worker) = guard.as_mut() else {
            let state = KdState::disconnected();
            self.set_state(state.clone());
            return state;
        };
        match worker.request(Command::State, Duration::from_secs(5)).await {
            Ok(value) => {
                if let Ok(state) = serde_json::from_value::<KdState>(value) {
                    self.set_state(state.clone());
                    return state;
                }
            }
            Err(err) => {
                if err.contains("timed out") || err.contains("closed") || err.contains("exited") {
                    if let Some(worker) = guard.take() {
                        worker.kill().await;
                    }
                    let state = KdState::disconnected();
                    self.set_state(state.clone());
                    return state;
                }
            }
        }
        self.cached_state()
    }

    pub async fn frozen_reason(&self) -> Option<String> {
        let state = self.state().await;
        if !state.connected || !state.frozen {
            return None;
        }
        let event = state
            .break_reason
            .as_deref()
            .or(state.last_event.as_deref())
            .unwrap_or("no event description");
        Some(format!(
            "Kernel debugger has stopped the guest ({}). Guest commands cannot make progress. \
             Call kd_control action=continue and wait 2-3 seconds, then retry. Last event: {}",
            state.exec_status_text, event
        ))
    }

    pub async fn status_text(&self) -> String {
        let state = self.state().await;
        let cfg = self.config();
        let mut out = String::new();
        out.push_str("Kernel debugging (KDNET only):\n");
        out.push_str(&format!(
            "  connected: {} | exec status: {} | frozen: {}\n",
            state.connected, state.exec_status_text, state.frozen
        ));
        out.push_str(&format!(
            "  engine: {} | symbol path: {}\n",
            if cfg.engine_path.trim().is_empty() {
                "(not configured)"
            } else {
                cfg.engine_path.trim()
            },
            if cfg.symbol_path.trim().is_empty() {
                "(default)"
            } else {
                cfg.symbol_path.trim()
            }
        ));
        if state.session_lost {
            out.push_str(
                "  session: lost (debugger transport stopped; the VM may still be running; \
                 verify the guest before reconnecting)\n",
            );
        }
        if let Some(event) = state
            .break_reason
            .as_deref()
            .or(state.last_event.as_deref())
        {
            out.push_str(&format!("  last event: {}\n", one_line(event)));
        }
        if !state.extensions.is_empty() {
            out.push_str(&format!("  extensions: {}\n", state.extensions.join(", ")));
        }
        for warning in &state.warnings {
            out.push_str(&format!("  warning: {warning}\n"));
        }
        if let Ok(preflight) = self.last_preflight.read()
            && let Some(preflight) = preflight.as_ref()
        {
            out.push_str(&format_preflight(preflight));
        }
        out.trim_end().to_string()
    }

    pub async fn status_line(&self) -> String {
        let state = self.state().await;
        if !state.connected {
            return if state.session_lost {
                "KD: debugger session lost (VM may still be running)".to_string()
            } else {
                "KD: not connected".to_string()
            };
        }
        if state.frozen {
            format!("KD: {} (guest frozen)", state.exec_status_text)
        } else {
            format!("KD: {}", state.exec_status_text)
        }
    }

    pub async fn execute(
        &self,
        command: &str,
        timeout_seconds: Option<u64>,
    ) -> Result<String, VmError> {
        if let Some(blocked) = blocked_command(command) {
            return Err(VmError::Refused(format!(
                "Command '{blocked}' changes execution state. Use kd_control action=break|continue|step."
            )));
        }
        let timeout = Duration::from_secs(
            timeout_seconds
                .unwrap_or(self.config().command_timeout_seconds)
                .clamp(1, 600),
        );
        let value = self
            .worker_request(
                Command::Execute {
                    command: command.to_string(),
                    timeout_seconds: timeout.as_secs(),
                },
                timeout,
            )
            .await?;
        Ok(value.as_str().unwrap_or_default().to_string())
    }

    pub async fn break_execution(&self) -> Result<String, VmError> {
        let value = self
            .worker_request(
                Command::Break {
                    timeout_seconds: 15,
                },
                Duration::from_secs(20),
            )
            .await?;
        let state: KdState = serde_json::from_value(value)
            .map_err(|err| VmError::Other(format!("Invalid break state: {err}")))?;
        self.set_state(state.clone());
        Ok(format_state("Break", &state))
    }

    pub async fn continue_execution(&self) -> Result<String, VmError> {
        let value = self
            .worker_request(Command::Continue, Duration::from_secs(10))
            .await?;
        let state: KdState = serde_json::from_value(value)
            .map_err(|err| VmError::Other(format!("Invalid continue state: {err}")))?;
        self.set_state(state.clone());
        Ok(format_state("Continue", &state))
    }

    pub async fn step(&self, mode: &str) -> Result<String, VmError> {
        let mode = mode.trim().to_ascii_lowercase();
        if !matches!(mode.as_str(), "into" | "over") {
            return Err(VmError::Refused(
                "Step mode must be 'into' or 'over'.".to_string(),
            ));
        }
        let value = self
            .worker_request(
                Command::Step {
                    mode: mode.clone(),
                    timeout_seconds: 20,
                },
                Duration::from_secs(25),
            )
            .await?;
        let state: KdState = serde_json::from_value(value)
            .map_err(|err| VmError::Other(format!("Invalid step state: {err}")))?;
        self.set_state(state.clone());
        Ok(format_state(&format!("Step {mode}"), &state))
    }

    pub async fn wait_event(&self, timeout_seconds: Option<u64>) -> Result<String, VmError> {
        let seconds = timeout_seconds.unwrap_or(10).clamp(1, 600);
        let value = self
            .worker_request(
                Command::WaitEvent {
                    timeout_seconds: seconds,
                },
                Duration::from_secs(seconds + 10),
            )
            .await?;
        let state_value = value.get("state").cloned().unwrap_or_else(|| value.clone());
        let state: KdState = serde_json::from_value(state_value)
            .map_err(|err| VmError::Other(format!("Invalid wait state: {err}")))?;
        let timed_out = value
            .get("timed_out")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        self.set_state(state.clone());
        if timed_out {
            Ok(format!(
                "No debug event within {}s. The target remains running; the kernel was NOT \
                 interrupted. State: {}.",
                seconds, state.exec_status_text
            ))
        } else {
            Ok(format_state("Debug event", &state))
        }
    }

    pub async fn set_breakpoint(
        &self,
        target: &str,
        command: Option<String>,
        one_shot: Option<bool>,
    ) -> Result<String, VmError> {
        let value = self
            .worker_request(
                Command::SetBreakpoint {
                    target: target.to_string(),
                    command,
                    condition: None,
                    one_shot,
                },
                Duration::from_secs(15),
            )
            .await?;
        let bp: BreakpointInfo = serde_json::from_value(value)
            .map_err(|err| VmError::Other(format!("Invalid breakpoint result: {err}")))?;
        Ok(format_breakpoint(&bp))
    }

    pub async fn list_breakpoints(&self) -> Result<String, VmError> {
        let value = self
            .worker_request(Command::ListBreakpoints, Duration::from_secs(10))
            .await?;
        let list: Vec<BreakpointInfo> = serde_json::from_value(value)
            .map_err(|err| VmError::Other(format!("Invalid breakpoint list: {err}")))?;
        if list.is_empty() {
            return Ok("No breakpoints.".to_string());
        }
        let mut out = format!("Breakpoints ({}):\n", list.len());
        for bp in list {
            out.push_str(&format_breakpoint(&bp));
            out.push('\n');
        }
        Ok(out.trim_end().to_string())
    }

    pub async fn delete_breakpoint(&self, id: u32) -> Result<String, VmError> {
        self.worker_request(
            Command::DeleteBreakpoint { bp_id: id },
            Duration::from_secs(10),
        )
        .await?;
        Ok(format!("Breakpoint {id} deleted."))
    }

    pub async fn set_breakpoint_enabled(&self, id: u32, enabled: bool) -> Result<String, VmError> {
        self.worker_request(
            Command::SetBreakpointEnabled { bp_id: id, enabled },
            Duration::from_secs(10),
        )
        .await?;
        Ok(format!(
            "Breakpoint {id} {}.",
            if enabled { "enabled" } else { "disabled" }
        ))
    }

    async fn worker_request(&self, command: Command, timeout: Duration) -> Result<Value, VmError> {
        let mut guard = self.worker.lock().await;
        let Some(worker) = guard.as_mut() else {
            return Err(VmError::Refused(
                "Kernel debugger is not connected. Call kd_connect first.".to_string(),
            ));
        };
        match worker.request(command, timeout).await {
            Ok(value) => Ok(value),
            Err(err) => {
                if err.contains("timed out") || err.contains("closed") || err.contains("exited") {
                    if let Some(worker) = guard.take() {
                        worker.kill().await;
                    }
                    self.set_state(KdState::disconnected());
                }
                Err(VmError::Other(format!("KD worker: {err}")))
            }
        }
    }
}

fn worker_path() -> PathBuf {
    let dir = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    dir.join(if cfg!(windows) {
        "ntwork-kd-worker.exe"
    } else {
        "ntwork-kd-worker"
    })
}

fn format_preflight(report: &PreflightReport) -> String {
    let mut out = String::from("KDNET preflight:\n");
    for step in &report.steps {
        out.push_str(&format!("  step: {step}\n"));
    }
    for warning in &report.warnings {
        out.push_str(&format!("  warning: {warning}\n"));
    }
    out
}

fn format_connect(report: &PreflightReport, state: &KdState) -> String {
    let mut out = format_preflight(report);
    out.push_str("\nKernel debugger connected via KDNET.\n");
    out.push_str(&format_state("Connected", state));
    if !state.extensions.is_empty() {
        out.push_str(&format!(
            "\nLoaded extensions: {}",
            state.extensions.join(", ")
        ));
    }
    for warning in &state.warnings {
        out.push_str(&format!("\nWarning: {warning}"));
    }
    out
}

fn format_state(action: &str, state: &KdState) -> String {
    let mut out = format!(
        "{action}: connected={} status={} frozen={} breakpoints={}",
        state.connected, state.exec_status_text, state.frozen, state.breakpoints
    );
    if let Some(event) = state
        .break_reason
        .as_deref()
        .or(state.last_event.as_deref())
    {
        out.push_str(&format!("\nLast event: {}", one_line(event)));
    }
    if state.session_lost {
        out.push_str(
            "\nDebugger session lost (transport/engine error). The VM may still be running; \
             verify with guest_run_command or a screenshot, then call kd_connect again.",
        );
    }
    out
}

fn format_breakpoint(bp: &BreakpointInfo) -> String {
    let expression = bp
        .expression
        .as_deref()
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("0x{:X}", bp.offset));
    let mut out = format!(
        "Breakpoint {}: {} | {} | {}-shot{}",
        bp.id,
        expression,
        if bp.enabled { "enabled" } else { "disabled" },
        if bp.one_shot { "one" } else { "multi" },
        bp.command
            .as_deref()
            .map(|command| format!(" | command: {command}"))
            .unwrap_or_default()
    );
    if bp.offset != 0 {
        out.push_str(&format!(" | offset=0x{:X}", bp.offset));
    }
    out
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}
