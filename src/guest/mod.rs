//! Native guest operations built on VMware VIX (`vmrun`).
//!
//! This replaces the manual in-guest HTTP agent for the core workflows:
//! run a command with stdout/stderr/exit-code capture, and copy files between
//! host and guest. Commands are wrapped in a batch file so arbitrary cmd.exe
//! syntax, multiple lines, and stream redirection work.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use chrono::{SecondsFormat, Utc};
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::{Mutex, Notify, Semaphore};
use tracing::{debug, warn};
use uuid::Uuid;

use crate::error::VmError;
use crate::vm::{ActiveVm, VmController};
use crate::winutil::{decode_console_output, encode_console_text};

pub mod agent;

use agent::{
    AgentClient, AgentCommandResponse, AgentDesktopRequest, AgentDesktopResponse,
    AgentInputRequest, AgentScreen,
};

const MAX_OUTPUT_BYTES: u64 = 64 * 1024 * 1024;
const SYNC_OUTPUT_LIMIT: usize = 1024 * 1024;
const OUTPUT_READ_LIMIT: u64 = 1024 * 1024;
const CMD_EXE: &str = r"C:\Windows\System32\cmd.exe";

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

impl JobStatus {
    pub fn is_terminal(&self) -> bool {
        !matches!(self, Self::Queued | Self::Running)
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendChoice {
    /// Use the in-guest agent when healthy, otherwise native VIX.
    Auto,
    /// Require the in-guest agent (typically SYSTEM identity).
    Agent,
    /// Force native VIX (guest user identity).
    Vix,
}

impl BackendChoice {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Some(Self::Auto),
            "agent" => Some(Self::Agent),
            "vix" => Some(Self::Vix),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct JobView {
    pub id: String,
    pub vm: String,
    pub command: String,
    pub cwd: Option<String>,
    pub status: JobStatus,
    pub created_at: String,
    pub finished_at: Option<String>,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
    pub reason: Option<String>,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    /// "agent" (in-guest HTTP agent fast path) or "vix" (native fallback).
    pub backend: String,
    /// Effective execution identity: the VIX guest user, or the agent service
    /// identity (typically `nt authority\system`).
    pub identity: String,
}

#[derive(Clone, Debug)]
pub struct GuestScreen {
    pub vm_name: String,
    pub image: Vec<u8>,
    pub meta: agent::ScreenMeta,
}

impl JobView {
    pub fn status_text(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("Job: {}\n", self.id));
        out.push_str(&format!("VM: {}\n", self.vm));
        out.push_str(&format!("Status: {}\n", self.status.as_str()));
        out.push_str(&format!("Backend: {}\n", self.backend));
        out.push_str(&format!("Identity: {}\n", self.identity));
        out.push_str(&format!("Command: {}\n", self.command));
        if let Some(cwd) = &self.cwd {
            out.push_str(&format!("Working directory: {cwd}\n"));
        }
        out.push_str(&format!("Created: {}\n", self.created_at));
        if let Some(finished) = &self.finished_at {
            out.push_str(&format!("Finished: {finished}\n"));
        }
        if let Some(code) = self.exit_code {
            out.push_str(&format!("Exit code: {code}\n"));
        }
        if let Some(reason) = &self.reason {
            out.push_str(&format!("Reason: {reason}\n"));
        }
        if let Some(error) = &self.error {
            out.push_str(&format!("Error: {error}\n"));
        }
        out.push_str(&format!(
            "Output: stdout {} bytes{}, stderr {} bytes{}\n",
            self.stdout_bytes,
            if self.stdout_truncated {
                " (truncated at 64 MiB)"
            } else {
                ""
            },
            self.stderr_bytes,
            if self.stderr_truncated {
                " (truncated at 64 MiB)"
            } else {
                ""
            }
        ));
        out.trim_end().to_string()
    }
}

#[derive(Clone, Debug)]
pub struct JobOutput {
    pub stream: String,
    pub text: String,
    pub offset: u64,
    pub next_offset: u64,
    pub has_more: bool,
}

#[derive(Clone, Debug)]
pub struct CommandReport {
    pub job: JobView,
    pub stdout: String,
    pub stderr: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub finished: bool,
}

struct JobState {
    view: JobView,
    stdout_path: PathBuf,
    stderr_path: PathBuf,
    token: String,
    /// Present while an async job is executed by the in-guest HTTP agent.
    agent_ref: Option<AgentJobRef>,
}

#[derive(Clone)]
struct AgentJobRef {
    base_url: String,
    job_id: String,
    /// Guest batch file used for this agent job; deleted on completion.
    cleanup_path: Option<String>,
}

struct Job {
    state: Mutex<JobState>,
    cancel: Arc<CancelFlag>,
}

#[derive(Default)]
struct CancelFlag {
    cancelled: AtomicBool,
    notify: Notify,
}

impl CancelFlag {
    fn request(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.notify.notify_one();
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

struct ExecOutcome {
    exit_code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    error: Option<String>,
    reason: Option<String>,
}

/// Guest command/file manager. Jobs are in-memory; output files live under the
/// host temp directory for the lifetime of the server process.
pub struct GuestManager {
    controller: Arc<VmController>,
    jobs: Mutex<HashMap<String, Arc<Job>>>,
    gate: Arc<Semaphore>,
    job_dir: PathBuf,
    tmp_dir: PathBuf,
    ensured_dirs: Mutex<HashSet<String>>,
    agent: AgentClient,
}

impl GuestManager {
    pub fn new(controller: Arc<VmController>) -> Arc<Self> {
        let base = std::env::temp_dir().join("ntwork-mcp");
        let job_dir = base.join("guest-jobs");
        let tmp_dir = base.join("guest-tmp");
        for dir in [&job_dir, &tmp_dir] {
            if let Err(err) = std::fs::create_dir_all(dir) {
                warn!(path = %dir.display(), %err, "could not create guest temp directory");
            }
        }
        let agent = AgentClient::new(controller.clone());
        Arc::new(Self {
            controller,
            jobs: Mutex::new(HashMap::new()),
            gate: Arc::new(Semaphore::new(1)),
            job_dir,
            tmp_dir,
            ensured_dirs: Mutex::new(HashSet::new()),
            agent,
        })
    }

    /// Run a command and block until it finishes (or the wait budget expires).
    pub async fn run_sync(
        self: &Arc<Self>,
        command: &str,
        cwd: Option<&str>,
        timeout_seconds: Option<u64>,
        backend: BackendChoice,
    ) -> Result<CommandReport, VmError> {
        let (vm, cwd, timeout_secs) = self.prepare(command, cwd, timeout_seconds).await?;
        if self.should_use_agent(&vm, backend).await? {
            match self
                .run_agent_batch_sync(&vm, command, cwd.as_deref(), timeout_secs)
                .await
            {
                Ok(response) => return self.record_agent_sync(vm, command, cwd, response).await,
                Err(err) => {
                    return Err(VmError::Other(format!(
                        "Guest agent command failed: {err}. The command may have already executed; \
                         it is not retried through VIX."
                    )));
                }
            }
        }
        let job = self.submit_prepared(vm, command, cwd, timeout_secs).await?;
        let command_timeout = Duration::from_secs(timeout_secs);
        let wait = command_timeout + Duration::from_secs(90);
        let finished = self.wait_internal(&job, wait).await?;
        let view = job_view(&job).await;
        let stdout_limit = SYNC_OUTPUT_LIMIT as u64;
        let stdout = read_output_slice(&job.state.lock().await.stdout_path, 0, stdout_limit).await;
        let stderr = read_output_slice(&job.state.lock().await.stderr_path, 0, stdout_limit).await;
        Ok(CommandReport {
            job: view,
            stdout: decode_output(&stdout.bytes),
            stderr: decode_output(&stderr.bytes),
            stdout_truncated: stdout.has_more,
            stderr_truncated: stderr.has_more,
            finished,
        })
    }

    /// Submit a command and return the job immediately.
    pub async fn run_async(
        self: &Arc<Self>,
        command: &str,
        cwd: Option<&str>,
        timeout_seconds: Option<u64>,
        backend: BackendChoice,
    ) -> Result<JobView, VmError> {
        let (vm, cwd, timeout_secs) = self.prepare(command, cwd, timeout_seconds).await?;
        if self.should_use_agent(&vm, backend).await?
            && let Some(base) = self.agent.base_url(&vm).await
        {
            let token = Uuid::new_v4().simple().to_string();
            let (host_bat, guest_bat) = self.agent_batch_paths(&vm, &token)?;
            let batch = build_agent_batch(command, cwd.as_deref());
            tokio::fs::write(&host_bat, batch.as_bytes())
                .await
                .map_err(|err| VmError::Other(format!("Cannot write guest batch file: {err}")))?;
            let upload = self
                .agent
                .upload(&vm, &host_bat, &guest_bat, true, Duration::from_secs(60))
                .await;
            let _ = tokio::fs::remove_file(&host_bat).await;
            upload.map_err(|err| {
                VmError::Other(format!(
                    "Guest agent batch upload failed: {err}. The command was not executed."
                ))
            })?;
            match self
                .agent
                .submit_program(
                    &vm,
                    "cmd.exe",
                    vec!["/c".to_string(), guest_bat.clone()],
                    None,
                    timeout_secs,
                )
                .await
            {
                Ok(submit) => {
                    let job = self
                        .insert_agent_job(
                            &vm,
                            command,
                            cwd,
                            &submit.job_id,
                            &base,
                            Some(guest_bat.clone()),
                        )
                        .await;
                    let manager = self.clone();
                    let poll_vm = vm.clone();
                    let poll_job = job.clone();
                    let poll_base = base.clone();
                    let poll_id = submit.job_id.clone();
                    tokio::spawn(async move {
                        manager
                            .poll_agent_job(poll_job, poll_vm, poll_base, poll_id, timeout_secs)
                            .await;
                    });
                    return Ok(job_view(&job).await);
                }
                Err(err) => {
                    let manager = self.clone();
                    let cleanup_vm = vm.clone();
                    let cleanup_bat = guest_bat.clone();
                    tokio::spawn(async move {
                        manager.cleanup_agent_batch(&cleanup_vm, &cleanup_bat).await;
                    });
                    return Err(VmError::Other(format!(
                        "Guest agent submit failed: {err}. The command was not retried through \
                         VIX."
                    )));
                }
            }
        }
        let job = self.submit_prepared(vm, command, cwd, timeout_secs).await?;
        Ok(job_view(&job).await)
    }

    async fn should_use_agent(
        &self,
        vm: &ActiveVm,
        backend: BackendChoice,
    ) -> Result<bool, VmError> {
        match backend {
            BackendChoice::Vix => Ok(false),
            BackendChoice::Auto => Ok(self.agent.is_available(vm).await),
            BackendChoice::Agent => {
                if self.agent.is_available(vm).await {
                    Ok(true)
                } else {
                    Err(VmError::Other(format!(
                        "Guest agent backend was requested for VM '{}', but the agent is not \
                         reachable at port {} (or is disabled by Guest.PreferAgent). Use \
                         backend=auto to allow the native VIX fallback, or backend=vix to run as \
                         the guest user.",
                        vm.name, vm.guest.agent_port
                    )))
                }
            }
        }
    }

    async fn prepare(
        &self,
        command: &str,
        cwd: Option<&str>,
        timeout_seconds: Option<u64>,
    ) -> Result<(ActiveVm, Option<String>, u64), VmError> {
        validate_command(command)?;
        let cwd = cwd.map(validate_guest_path).transpose()?;
        let vm = self.controller.guest_ready().await?;
        let timeout_secs = timeout_seconds
            .unwrap_or(vm.timeouts.guest_command_seconds)
            .clamp(1, 86400);
        Ok((vm, cwd, timeout_secs))
    }

    pub async fn job_status(&self, job_id: &str) -> Result<JobView, VmError> {
        let job = self.get_job(job_id).await?;
        Ok(job_view(&job).await)
    }

    pub async fn job_output(
        &self,
        job_id: &str,
        stream: &str,
        offset: u64,
        limit: u64,
    ) -> Result<JobOutput, VmError> {
        let job = self.get_job(job_id).await?;
        let stream = if stream.eq_ignore_ascii_case("stderr") {
            "stderr"
        } else {
            "stdout"
        };
        let (path, agent_ref) = {
            let state = job.state.lock().await;
            (
                if stream == "stderr" {
                    state.stderr_path.clone()
                } else {
                    state.stdout_path.clone()
                },
                state.agent_ref.clone(),
            )
        };
        let limit = limit.clamp(1, OUTPUT_READ_LIMIT);
        if let Some(agent) = agent_ref {
            let output = self
                .agent
                .job_output(&agent.base_url, &agent.job_id, stream, offset, limit)
                .await
                .map_err(|err| VmError::Other(format!("Guest agent output failed: {err}")))?;
            return Ok(JobOutput {
                stream: stream.to_string(),
                text: output.text,
                offset,
                next_offset: output.next_offset,
                has_more: output.has_more,
            });
        }
        let slice = read_output_slice(&path, offset, limit).await;
        Ok(JobOutput {
            stream: stream.to_string(),
            text: decode_output(&slice.bytes),
            offset,
            next_offset: offset + slice.bytes.len() as u64,
            has_more: slice.has_more,
        })
    }

    pub async fn job_wait(
        &self,
        job_id: &str,
        timeout_seconds: u64,
    ) -> Result<CommandReport, VmError> {
        let job = self.get_job(job_id).await?;
        let timeout = Duration::from_secs(timeout_seconds.clamp(1, 86400));
        let finished = self.wait_internal(&job, timeout).await?;
        let view = job_view(&job).await;
        let stdout = self
            .job_output(job_id, "stdout", 0, SYNC_OUTPUT_LIMIT as u64)
            .await?;
        let stderr = self
            .job_output(job_id, "stderr", 0, SYNC_OUTPUT_LIMIT as u64)
            .await?;
        Ok(CommandReport {
            job: view,
            stdout: stdout.text,
            stderr: stderr.text,
            stdout_truncated: stdout.has_more,
            stderr_truncated: stderr.has_more,
            finished,
        })
    }

    pub async fn job_cancel(&self, job_id: &str) -> Result<JobView, VmError> {
        debug!(job = %job_id, "cancel: looking up job");
        let job = self.get_job(job_id).await?;
        debug!(job = %job_id, "cancel: got job, requesting");
        job.cancel.request();
        let current = job_view(&job).await;
        debug!(job = %job_id, status = current.status.as_str(), "cancel: current status");
        if current.status.is_terminal() {
            return Ok(current);
        }
        let agent_ref = {
            let state = job.state.lock().await;
            state.agent_ref.clone()
        };
        if let Some(agent) = agent_ref {
            debug!(job = %job_id, "cancel: sending agent cancel");
            self.agent
                .cancel(&agent.base_url, &agent.job_id)
                .await
                .map_err(|err| VmError::Other(format!("Guest agent cancel failed: {err}")))?;
            debug!(job = %job_id, "cancel: agent cancel returned");
            return Ok(job_view(&job).await);
        }
        self.update_job(&job, |view| {
            view.status = JobStatus::Cancelled;
            view.reason = Some("cancelled".to_string());
            view.finished_at = Some(now());
        })
        .await;
        Ok(job_view(&job).await)
    }

    pub async fn job_list(&self, limit: usize) -> Vec<JobView> {
        let jobs = self.jobs.lock().await;
        let mut views = Vec::with_capacity(jobs.len());
        for job in jobs.values() {
            views.push(job_view(job).await);
        }
        views.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        views.truncate(limit);
        views
    }

    pub async fn active_job_count(&self) -> usize {
        let jobs = self.jobs.lock().await;
        let mut active = 0;
        for job in jobs.values() {
            if !job_view(job).await.status.is_terminal() {
                active += 1;
            }
        }
        active
    }

    // ═══════════════════════════════════════════════════════════════
    //  SELF-CONTAINED GUEST AGENT
    // ═══════════════════════════════════════════════════════════════

    pub async fn agent_status(&self) -> Result<String, VmError> {
        let vm = self.controller.guest_ready().await?;
        let base = self.agent.base_url(&vm).await;
        let local = self.agent.is_local_agent(&vm).await;
        let available = self.agent.is_available(&vm).await;
        let identity = if available {
            self.agent.identity(&vm).await
        } else {
            "unavailable".to_string()
        };
        let kind = if local {
            "ntwork guest agent"
        } else if available {
            "external agent (not self-contained)"
        } else {
            "not reachable"
        };
        let screenshot = if local {
            self.agent.supports_screenshot(&vm).await
        } else {
            false
        };
        let desktop = if local {
            self.agent.supports_desktop(&vm).await
        } else {
            false
        };
        Ok(format!(
            "Guest agent: {kind}\nVM: {}\nURL: {}\nAvailable: {available}\nIdentity: {identity}\n\
             Screenshot: {screenshot}\nDesktop: {desktop}\nSecurity: unauthenticated by design; \
             trusted disposable lab VMs only\nSelf-contained path: {}\nData: {}",
            vm.name,
            base.as_deref().unwrap_or("(no guest IP)"),
            local_agent_path()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|err| format!("(missing: {err})")),
            guest_agent_data_dir()
        ))
    }

    pub async fn ensure_local_agent(&self) -> Result<String, VmError> {
        let vm = self.controller.guest_ready().await?;
        // A reboot can leave the agent task starting before the guest IP or
        // HTTP listener is ready. Give an already-installed local agent time to
        // come up before deciding to redeploy over a running executable. An
        // older local agent is stopped before the new binary is uploaded.
        let mut outdated_local = false;
        for _ in 0..20 {
            if self.agent.is_local_agent(&vm).await {
                if self.agent.supports_screenshot(&vm).await
                    && self.agent.supports_desktop(&vm).await
                {
                    let identity = self.agent.identity(&vm).await;
                    return Ok(format!(
                        "Self-contained guest agent is already running on {} as {identity}.",
                        vm.name
                    ));
                }
                outdated_local = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        if !outdated_local && self.agent.is_available(&vm).await {
            return Err(VmError::Refused(format!(
                "The configured agent port {} is serving an external slavecomputer-style agent, \
                 not the self-contained ntwork agent. Stop/uninstall the external agent, then \
                 retry guest_agent action=ensure.",
                vm.guest.agent_port
            )));
        }
        if outdated_local {
            // Best effort: the upload retry below reports a locked executable
            // with an actionable message if the task could not be stopped.
            let _ = self.stop_local_agent(&vm).await;
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        let host_agent = local_agent_path()?;
        if !host_agent.is_file() {
            return Err(VmError::Other(format!(
                "Self-contained agent binary '{}' is missing. Build the ntwork-guest-agent \
                 binary alongside ntwork-mcp.",
                host_agent.display()
            )));
        }
        let install_dir = guest_agent_install_dir();
        self.ensure_guest_dir(&vm, install_dir).await?;
        let guest_exe = format!(r"{install_dir}\ntwork-guest-agent.exe");
        let mut upload_error = None;
        let mut uploaded = false;
        for attempt in 0..3 {
            match self
                .copy_to_guest(&vm, &host_agent, &guest_exe, Duration::from_secs(120))
                .await
            {
                Ok(()) => {
                    uploaded = true;
                    break;
                }
                Err(err) => {
                    upload_error = Some(err.to_string());
                    if attempt < 2 {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                }
            }
        }
        if !uploaded {
            return Err(VmError::Other(format!(
                "Could not upload the guest agent to '{guest_exe}'. The previous agent may still \
                 be running; stop the ntwork-mcp-agent task and retry. Last error: {}",
                upload_error.unwrap_or_else(|| "(unknown)".to_string())
            )));
        }
        let listen = format!("0.0.0.0:{}", vm.guest.agent_port);
        let data = guest_agent_data_dir();
        let args = vec![
            "-T".to_string(),
            "ws".to_string(),
            "-gu".to_string(),
            vm.guest_username.clone(),
            "-gp".to_string(),
            vm.guest_password.clone(),
            "runProgramInGuest".to_string(),
            vm.vmx_path.clone(),
            guest_exe.clone(),
            "--install".to_string(),
            "--listen".to_string(),
            listen,
            "--data".to_string(),
            data.to_string(),
        ];
        let output = self
            .controller
            .run_guest_vmrun(&vm, &args, Duration::from_secs(120), "guest_agent_install")
            .await?;
        if !output.success() {
            return Err(VmError::command_failed(
                "guest_agent_install",
                output.detail(),
            ));
        }
        self.agent.refresh(&vm).await;
        for _ in 0..60 {
            if self.agent.is_local_agent(&vm).await {
                let identity = self.agent.identity(&vm).await;
                return Ok(format!(
                    "Self-contained guest agent installed at {guest_exe} and started on {}; \
                     identity: {identity}.",
                    vm.name
                ));
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        Err(VmError::Other(format!(
            "Guest agent was installed but did not become reachable on port {} within 30s. \
             Check the guest task status and firewall.",
            vm.guest.agent_port
        )))
    }

    async fn stop_local_agent(&self, vm: &ActiveVm) -> Result<(), VmError> {
        let args = vec![
            "-T".to_string(),
            "ws".to_string(),
            "-gu".to_string(),
            vm.guest_username.clone(),
            "-gp".to_string(),
            vm.guest_password.clone(),
            "runProgramInGuest".to_string(),
            vm.vmx_path.clone(),
            r"C:\Windows\System32\schtasks.exe".to_string(),
            "/End".to_string(),
            "/TN".to_string(),
            "ntwork-mcp-agent".to_string(),
        ];
        let output = self
            .controller
            .run_guest_vmrun(vm, &args, Duration::from_secs(30), "guest_agent_stop")
            .await?;
        if !output.success() {
            return Err(VmError::command_failed("guest_agent_stop", output.detail()));
        }
        Ok(())
    }

    pub async fn input_device(&self, request: AgentInputRequest) -> Result<String, VmError> {
        let mut results = self.input_sequence(vec![request]).await?;
        Ok(results.remove(0))
    }

    /// Execute a sequence through one agent session. Actions already sent are
    /// not rolled back if a later action fails.
    pub async fn input_sequence(
        &self,
        requests: Vec<AgentInputRequest>,
    ) -> Result<Vec<String>, VmError> {
        if requests.is_empty() {
            return Err(VmError::Other("no input actions supplied".to_string()));
        }
        let vm = self.controller.guest_ready().await?;
        if !self.agent.is_local_agent(&vm).await {
            return Err(VmError::Refused(
                "Desktop input requires the self-contained ntwork guest agent. Run \
                 guest_agent action=ensure first."
                    .to_string(),
            ));
        }
        let mut results = Vec::with_capacity(requests.len());
        for (index, request) in requests.into_iter().enumerate() {
            let response = self.agent.input(&vm, &request).await.map_err(|err| {
                VmError::Other(format!(
                    "Action {} ('{}') failed after {} completed: {err}",
                    index + 1,
                    request.action,
                    results.len()
                ))
            })?;
            if !response.ok {
                return Err(VmError::Other(format!(
                    "Action {} ('{}') failed after {} completed: {}",
                    index + 1,
                    request.action,
                    results.len(),
                    response
                        .error
                        .unwrap_or_else(|| "guest input failed".to_string())
                )));
            }
            let mut line = format!(
                "'{}': {} in interactive session {}",
                request.action,
                response.message.as_deref().unwrap_or("input sent"),
                response.session
            );
            if let (Some(x), Some(y), Some(width), Some(height)) =
                (response.x, response.y, response.width, response.height)
            {
                line.push_str(&format!("; cursor ({x}, {y}) on {width}x{height}"));
            }
            results.push(line);
        }
        Ok(results)
    }

    pub async fn desktop_request(
        &self,
        request: AgentDesktopRequest,
    ) -> Result<AgentDesktopResponse, VmError> {
        let vm = self.controller.guest_ready().await?;
        if !self.agent.is_local_agent(&vm).await {
            return Err(VmError::Refused(
                "Desktop inspection requires the self-contained ntwork guest agent. Run \
                 guest_agent action=ensure first."
                    .to_string(),
            ));
        }
        if !self.agent.supports_desktop(&vm).await {
            return Err(VmError::Refused(
                "The running ntwork guest agent does not support UI Automation/window/clipboard \
                 actions. Run guest_agent action=ensure to upgrade it to the current build."
                    .to_string(),
            ));
        }
        let response = self
            .agent
            .desktop(&vm, &request)
            .await
            .map_err(|err| VmError::Other(format!("Guest desktop action failed: {err}")))?;
        if !response.ok {
            return Err(VmError::Other(
                response
                    .error
                    .unwrap_or_else(|| "guest desktop action failed".to_string()),
            ));
        }
        Ok(response)
    }

    pub async fn capture_screen(&self, format: &str) -> Result<GuestScreen, VmError> {
        let vm = self.controller.guest_ready().await?;
        if !self.agent.is_local_agent(&vm).await {
            return Err(VmError::Refused(
                "Fast guest screenshots require the self-contained ntwork guest agent. Run \
                 guest_agent action=ensure first, or use vm_screenshot for the boot/login path."
                    .to_string(),
            ));
        }
        if !self.agent.supports_screenshot(&vm).await {
            return Err(VmError::Refused(
                "The running ntwork guest agent does not support screenshots. Run \
                 guest_agent action=ensure to upgrade it to the current build."
                    .to_string(),
            ));
        }
        let screen: AgentScreen = self.agent.screenshot(&vm, format).await.map_err(|err| {
            VmError::Other(format!(
                "Fast guest screenshot failed: {err}. Ensure the guest is logged in and \
                     unlocked, or use vm_screenshot as a fallback."
            ))
        })?;
        Ok(GuestScreen {
            vm_name: vm.name,
            image: screen.image,
            meta: screen.meta,
        })
    }

    // ═══════════════════════════════════════════════════════════════
    //  FILE TRANSFER
    // ═══════════════════════════════════════════════════════════════

    pub async fn transfer_to_guest(
        &self,
        host_path: &str,
        guest_path: &str,
        overwrite: bool,
        timeout_seconds: Option<u64>,
        backend: BackendChoice,
    ) -> Result<String, VmError> {
        let started = Instant::now();
        let vm = self.controller.guest_ready().await?;
        let host = resolve_host_file(host_path).await?;
        let guest = validate_guest_path(guest_path)?;
        let size = tokio::fs::metadata(&host)
            .await
            .map_err(|err| {
                VmError::Other(format!("Cannot read host file '{}': {err}", host.display()))
            })?
            .len();
        let timeout = self.file_timeout(&vm, timeout_seconds);

        if self.should_use_agent(&vm, backend).await? {
            match self
                .agent
                .upload(&vm, &host, &guest, overwrite, timeout)
                .await
            {
                Ok(_) => {
                    let identity = self.agent.identity(&vm).await;
                    return Ok(format!(
                        "Copied host '{}' -> guest '{}' ({} bytes) in {:.1}s [via guest agent; \
                         identity: {identity}].",
                        host.display(),
                        guest,
                        size,
                        started.elapsed().as_secs_f64()
                    ));
                }
                Err(err) if backend == BackendChoice::Agent => {
                    return Err(VmError::Other(format!("Guest agent upload failed: {err}")));
                }
                Err(err) if agent_reports_exists(&err) => {
                    return Err(VmError::Refused(format!(
                        "Guest file '{guest}' already exists. Pass overwrite=true to replace it."
                    )));
                }
                Err(err) => {
                    debug!(%err, "guest agent upload failed; falling back to VIX");
                }
            }
        }

        if !overwrite && self.guest_file_exists(&vm, &guest).await? {
            return Err(VmError::Refused(format!(
                "Guest file '{guest}' already exists. Pass overwrite=true to replace it."
            )));
        }
        if let Some(parent) = guest_parent(&guest) {
            self.ensure_guest_dir(&vm, &parent).await?;
        }
        self.copy_to_guest(&vm, &host, &guest, timeout).await?;
        Ok(format!(
            "Copied host '{}' -> guest '{}' ({} bytes) in {:.1}s [via VIX; identity: {}].",
            host.display(),
            guest,
            size,
            started.elapsed().as_secs_f64(),
            vm.guest_username
        ))
    }

    pub async fn transfer_from_guest(
        &self,
        guest_path: &str,
        host_path: &str,
        overwrite: bool,
        timeout_seconds: Option<u64>,
        backend: BackendChoice,
    ) -> Result<String, VmError> {
        let started = Instant::now();
        let vm = self.controller.guest_ready().await?;
        let guest = validate_guest_path(guest_path)?;
        let host = resolve_host_target(host_path).await?;
        if !overwrite && tokio::fs::try_exists(&host).await.unwrap_or(false) {
            return Err(VmError::Refused(format!(
                "Host file '{}' already exists. Pass overwrite=true to replace it.",
                host.display()
            )));
        }
        if let Some(parent) = host.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|err| {
                VmError::Other(format!(
                    "Cannot create host directory '{}': {err}",
                    parent.display()
                ))
            })?;
        }
        let timeout = self.file_timeout(&vm, timeout_seconds);
        let temp = PathBuf::from(format!("{}.ntwork-part", host.display()));
        let _ = tokio::fs::remove_file(&temp).await;

        if self.should_use_agent(&vm, backend).await? {
            match self.agent.download(&vm, &guest, &temp, timeout).await {
                Ok(_) => {
                    commit_host_temp(&temp, &host).await?;
                    let size = tokio::fs::metadata(&host)
                        .await
                        .map(|m| m.len())
                        .unwrap_or(0);
                    let identity = self.agent.identity(&vm).await;
                    return Ok(format!(
                        "Copied guest '{}' -> host '{}' ({} bytes) in {:.1}s [via guest agent; \
                         identity: {identity}].",
                        guest,
                        host.display(),
                        size,
                        started.elapsed().as_secs_f64()
                    ));
                }
                Err(err) if backend == BackendChoice::Agent => {
                    let _ = tokio::fs::remove_file(&temp).await;
                    return Err(VmError::Other(format!(
                        "Guest agent download failed: {err}"
                    )));
                }
                Err(err) => {
                    let _ = tokio::fs::remove_file(&temp).await;
                    debug!(%err, "guest agent download failed; falling back to VIX");
                }
            }
        }

        if !self.guest_file_exists(&vm, &guest).await? {
            return Err(VmError::Other(format!(
                "Guest file '{guest}' does not exist or is not accessible."
            )));
        }
        let copy = self.copy_from_guest(&vm, &guest, &temp, timeout).await;
        if let Err(err) = copy {
            let _ = tokio::fs::remove_file(&temp).await;
            return Err(err);
        }
        commit_host_temp(&temp, &host).await?;
        let size = tokio::fs::metadata(&host)
            .await
            .map(|m| m.len())
            .unwrap_or(0);
        Ok(format!(
            "Copied guest '{}' -> host '{}' ({} bytes) in {:.1}s [via VIX; identity: {}].",
            guest,
            host.display(),
            size,
            started.elapsed().as_secs_f64(),
            vm.guest_username
        ))
    }

    // ═══════════════════════════════════════════════════════════════
    //  INTERNAL: JOB LIFECYCLE
    // ═══════════════════════════════════════════════════════════════

    fn agent_batch_paths(&self, vm: &ActiveVm, token: &str) -> Result<(PathBuf, String), VmError> {
        let dir = validate_guest_temp_dir(&vm.guest.temp_dir)?;
        let dir = dir.trim_end_matches('\\');
        let guest = format!(r"{dir}\ntwork-mcp-a-{token}.bat");
        if guest.contains(' ') {
            return Err(VmError::Other(format!(
                "Guest temp directory '{dir}' contains spaces; the agent fast path needs a \
                 space-free Guest.TempDir (for example C:\\Windows\\Temp)."
            )));
        }
        let host = self.tmp_dir.join(format!("agent-{token}.bat"));
        Ok((host, guest))
    }

    async fn run_agent_batch_sync(
        &self,
        vm: &ActiveVm,
        command: &str,
        cwd: Option<&str>,
        timeout_secs: u64,
    ) -> Result<AgentCommandResponse, String> {
        let token = Uuid::new_v4().simple().to_string();
        let (host_bat, guest_bat) = self
            .agent_batch_paths(vm, &token)
            .map_err(|err| err.to_string())?;
        let batch = build_agent_batch(command, cwd);
        tokio::fs::write(&host_bat, batch.as_bytes())
            .await
            .map_err(|err| format!("cannot write guest batch file: {err}"))?;
        let upload = self
            .agent
            .upload(vm, &host_bat, &guest_bat, true, Duration::from_secs(60))
            .await;
        let _ = tokio::fs::remove_file(&host_bat).await;
        upload.map_err(|err| format!("guest agent batch upload failed: {err}"))?;
        let result = self
            .agent
            .run_sync_program(
                vm,
                "cmd.exe",
                vec!["/c".to_string(), guest_bat.clone()],
                None,
                timeout_secs,
            )
            .await;
        self.cleanup_agent_batch(vm, &guest_bat).await;
        result
    }

    async fn cleanup_agent_batch(&self, vm: &ActiveVm, guest_bat: &str) {
        for _ in 0..3 {
            let _ = self
                .agent
                .run_sync_program(
                    vm,
                    "cmd.exe",
                    vec!["/c".to_string(), format!("del /q {guest_bat}")],
                    None,
                    10,
                )
                .await;
            match self.agent.file_exists(vm, guest_bat).await {
                Ok(false) => return,
                Ok(true) => {}
                Err(_) => return,
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    async fn record_agent_sync(
        &self,
        vm: ActiveVm,
        command: &str,
        cwd: Option<String>,
        response: AgentCommandResponse,
    ) -> Result<CommandReport, VmError> {
        let agent_job = response.job;
        let id = if agent_job.id.is_empty() {
            Uuid::new_v4().simple().to_string()
        } else {
            agent_job.id.clone()
        };
        let stdout_path = self.job_dir.join(format!("{id}.stdout"));
        let stderr_path = self.job_dir.join(format!("{id}.stderr"));
        let mut stdout = response.stdout.into_bytes();
        let mut stderr = response.stderr.into_bytes();
        let mut stdout_truncated = response.stdout_truncated;
        let mut stderr_truncated = response.stderr_truncated;
        if (stdout_truncated || stderr_truncated)
            && let Some(base) = self.agent.base_url(&vm).await
        {
            if stdout_truncated
                && let Ok((full, truncated)) = self
                    .agent
                    .fetch_all_output(&base, &id, "stdout", MAX_OUTPUT_BYTES)
                    .await
            {
                stdout = full;
                stdout_truncated = truncated;
            }
            if stderr_truncated
                && let Ok((full, truncated)) = self
                    .agent
                    .fetch_all_output(&base, &id, "stderr", MAX_OUTPUT_BYTES)
                    .await
            {
                stderr = full;
                stderr_truncated = truncated;
            }
        }
        let (stdout_bytes, local_stdout_truncated) = store_output(&stdout_path, &stdout).await;
        let (stderr_bytes, local_stderr_truncated) = store_output(&stderr_path, &stderr).await;
        let identity = self.agent.identity(&vm).await;
        let status = map_agent_status(&agent_job.status);
        let reason = if agent_job.status == "interrupted" && agent_job.reason.is_none() {
            Some("agent_restarted".to_string())
        } else {
            agent_job.reason.clone()
        };
        let view = JobView {
            id: id.clone(),
            vm: vm.name.clone(),
            command: command.to_string(),
            cwd: cwd.clone(),
            status,
            created_at: agent_job.created_at.clone().unwrap_or_else(now),
            finished_at: agent_job.finished_at.clone().or_else(|| Some(now())),
            exit_code: agent_job.exit_code,
            error: agent_job.error.clone(),
            reason,
            stdout_bytes,
            stderr_bytes,
            stdout_truncated: stdout_truncated || local_stdout_truncated,
            stderr_truncated: stderr_truncated || local_stderr_truncated,
            backend: "agent".to_string(),
            identity,
        };
        let token: String = id.chars().take(12).collect();
        let job = Arc::new(Job {
            state: Mutex::new(JobState {
                view: view.clone(),
                stdout_path,
                stderr_path,
                token,
                agent_ref: None,
            }),
            cancel: Arc::new(CancelFlag::default()),
        });
        self.jobs.lock().await.insert(id, job);
        let report_stdout = decode_output(&stdout[..stdout.len().min(SYNC_OUTPUT_LIMIT)]);
        let report_stderr = decode_output(&stderr[..stderr.len().min(SYNC_OUTPUT_LIMIT)]);
        Ok(CommandReport {
            job: view,
            stdout: report_stdout,
            stderr: report_stderr,
            stdout_truncated,
            stderr_truncated,
            finished: true,
        })
    }

    async fn insert_agent_job(
        &self,
        vm: &ActiveVm,
        command: &str,
        cwd: Option<String>,
        agent_id: &str,
        base_url: &str,
        cleanup_path: Option<String>,
    ) -> Arc<Job> {
        let stdout_path = self.job_dir.join(format!("{agent_id}.stdout"));
        let stderr_path = self.job_dir.join(format!("{agent_id}.stderr"));
        let identity = self.agent.identity(vm).await;
        let view = JobView {
            id: agent_id.to_string(),
            vm: vm.name.clone(),
            command: command.to_string(),
            cwd: cwd.clone(),
            status: JobStatus::Queued,
            created_at: now(),
            finished_at: None,
            exit_code: None,
            error: None,
            reason: None,
            stdout_bytes: 0,
            stderr_bytes: 0,
            stdout_truncated: false,
            stderr_truncated: false,
            backend: "agent".to_string(),
            identity,
        };
        let token: String = agent_id.chars().take(12).collect();
        let job = Arc::new(Job {
            state: Mutex::new(JobState {
                view,
                stdout_path,
                stderr_path,
                token,
                agent_ref: Some(AgentJobRef {
                    base_url: base_url.to_string(),
                    job_id: agent_id.to_string(),
                    cleanup_path,
                }),
            }),
            cancel: Arc::new(CancelFlag::default()),
        });
        self.jobs
            .lock()
            .await
            .insert(agent_id.to_string(), job.clone());
        job
    }

    async fn poll_agent_job(
        self: Arc<Self>,
        job: Arc<Job>,
        vm: ActiveVm,
        base_url: String,
        agent_id: String,
        timeout_secs: u64,
    ) {
        let deadline = Instant::now() + Duration::from_secs(timeout_secs + 300);
        let mut cancel_sent = false;
        loop {
            if job.cancel.is_cancelled() && !cancel_sent {
                if let Err(err) = self.agent.cancel(&base_url, &agent_id).await {
                    debug!(job = %agent_id, %err, "guest agent cancel request failed");
                }
                cancel_sent = true;
            }
            match self.agent.job(&base_url, &agent_id).await {
                Ok(agent_job) => {
                    if agent_job.is_terminal() {
                        let (stdout, mut stdout_truncated) = self
                            .agent
                            .fetch_all_output(&base_url, &agent_id, "stdout", MAX_OUTPUT_BYTES)
                            .await
                            .unwrap_or_else(|err| {
                                debug!(job = %agent_id, %err, "could not fetch agent stdout");
                                (Vec::new(), true)
                            });
                        let (stderr, mut stderr_truncated) = self
                            .agent
                            .fetch_all_output(&base_url, &agent_id, "stderr", MAX_OUTPUT_BYTES)
                            .await
                            .unwrap_or_else(|err| {
                                debug!(job = %agent_id, %err, "could not fetch agent stderr");
                                (Vec::new(), true)
                            });
                        stdout_truncated |= stdout.len() as u64 >= MAX_OUTPUT_BYTES;
                        stderr_truncated |= stderr.len() as u64 >= MAX_OUTPUT_BYTES;
                        let (stdout_bytes, local_out_truncated) =
                            store_output(&job.state.lock().await.stdout_path, &stdout).await;
                        let (stderr_bytes, local_err_truncated) =
                            store_output(&job.state.lock().await.stderr_path, &stderr).await;
                        let reason =
                            if agent_job.status == "interrupted" && agent_job.reason.is_none() {
                                Some("agent_restarted".to_string())
                            } else {
                                agent_job.reason.clone()
                            };
                        // Clean up the guest batch before exposing the terminal
                        // state, so a completed wait never leaves temp files
                        // behind just because the MCP client exits immediately.
                        let cleanup_path = job
                            .state
                            .lock()
                            .await
                            .agent_ref
                            .as_ref()
                            .and_then(|agent| agent.cleanup_path.clone());
                        if let Some(path) = cleanup_path {
                            self.cleanup_agent_batch(&vm, &path).await;
                        }
                        self.update_job(&job, |view| {
                            view.status = map_agent_status(&agent_job.status);
                            view.finished_at =
                                agent_job.finished_at.clone().or_else(|| Some(now()));
                            view.exit_code = agent_job.exit_code;
                            view.error = agent_job.error.clone();
                            view.reason = reason;
                            view.stdout_bytes = stdout_bytes;
                            view.stderr_bytes = stderr_bytes;
                            view.stdout_truncated = stdout_truncated || local_out_truncated;
                            view.stderr_truncated = stderr_truncated || local_err_truncated;
                        })
                        .await;
                        job.state.lock().await.agent_ref = None;
                        return;
                    }
                    self.update_job(&job, |view| {
                        view.status = map_agent_status(&agent_job.status);
                        view.exit_code = agent_job.exit_code;
                        view.error = agent_job.error.clone();
                        view.reason = agent_job.reason.clone();
                    })
                    .await;
                }
                Err(err) => {
                    debug!(job = %agent_id, %err, "guest agent job poll failed");
                }
            }
            if Instant::now() >= deadline {
                self.finish_timeout(&job, "guest agent job did not finish in time")
                    .await;
                return;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    async fn submit_prepared(
        self: &Arc<Self>,
        vm: ActiveVm,
        command: &str,
        cwd: Option<String>,
        timeout_secs: u64,
    ) -> Result<Arc<Job>, VmError> {
        let id = Uuid::new_v4().simple().to_string();
        let stdout_path = self.job_dir.join(format!("{id}.stdout"));
        let stderr_path = self.job_dir.join(format!("{id}.stderr"));
        let view = JobView {
            id: id.clone(),
            vm: vm.name.clone(),
            command: command.to_string(),
            cwd: cwd.clone(),
            status: JobStatus::Queued,
            created_at: now(),
            finished_at: None,
            exit_code: None,
            error: None,
            reason: None,
            stdout_bytes: 0,
            stderr_bytes: 0,
            stdout_truncated: false,
            stderr_truncated: false,
            backend: "vix".to_string(),
            identity: format!("{} (VIX guest user)", vm.guest_username),
        };
        let token: String = id.chars().take(12).collect();
        let job = Arc::new(Job {
            state: Mutex::new(JobState {
                view,
                stdout_path,
                stderr_path,
                token,
                agent_ref: None,
            }),
            cancel: Arc::new(CancelFlag::default()),
        });
        self.jobs.lock().await.insert(id.clone(), job.clone());
        let manager = self.clone();
        let job_for_return = job.clone();
        let command = command.to_string();
        let timeout = Duration::from_secs(timeout_secs);
        tokio::spawn(async move {
            manager.run_job(job, vm, command, cwd, timeout).await;
        });
        debug!(job = %id, "guest command queued");
        Ok(job_for_return)
    }

    async fn run_job(
        self: Arc<Self>,
        job: Arc<Job>,
        vm: ActiveVm,
        command: String,
        cwd: Option<String>,
        timeout: Duration,
    ) {
        let token = {
            let state = job.state.lock().await;
            state.token.clone()
        };
        let paths = command_paths(&vm, &token);
        if job.cancel.is_cancelled() {
            self.finish_cancelled(&job).await;
            return;
        }

        // Commands are serialized: VIX guest operations are not safe to run
        // concurrently against the same VM. The queue wait counts toward the
        // job's budget.
        let acquire = tokio::time::timeout(
            timeout + Duration::from_secs(30),
            self.gate.clone().acquire_owned(),
        );
        let permit = tokio::select! {
            result = acquire => match result {
                Ok(Ok(permit)) => permit,
                Ok(Err(_)) => {
                    self.finish_error(&job, "guest execution queue closed").await;
                    return;
                }
                Err(_) => {
                    self.finish_timeout(&job, "timed out while queued behind another guest command")
                        .await;
                    return;
                }
            },
            _ = job.cancel.notify.notified() => {
                self.finish_cancelled(&job).await;
                return;
            }
        };
        if job.cancel.is_cancelled() {
            self.finish_cancelled(&job).await;
            drop(permit);
            return;
        }

        self.update_job(&job, |view| {
            view.status = JobStatus::Running;
        })
        .await;
        let running_id = job_view(&job).await.id;
        debug!(job = %running_id, "guest command running");

        let exec = self.execute_command(&vm, &token, &command, cwd.as_deref(), timeout);
        tokio::pin!(exec);
        let outcome = tokio::select! {
            result = &mut exec => result,
            _ = job.cancel.notify.notified() => {
                self.finish_cancelled(&job).await;
                let manager = self.clone();
                let vm = vm.clone();
                let cleanup_paths = paths.clone();
                let cleanup_token = token.clone();
                tokio::spawn(async move {
                    manager
                        .cleanup_guest(&vm, &cleanup_token, &cleanup_paths, true)
                        .await;
                });
                drop(permit);
                return;
            }
        };

        let (stdout_bytes, stdout_truncated) =
            store_output(&job.state.lock().await.stdout_path, &outcome.stdout).await;
        let (stderr_bytes, stderr_truncated) =
            store_output(&job.state.lock().await.stderr_path, &outcome.stderr).await;

        let kill = outcome.reason.as_deref() == Some("timeout") || outcome.error.is_some();
        let exit_code = outcome.exit_code;
        let error = outcome.error;
        let reason = outcome.reason;
        let status = if error.is_some() || exit_code.is_some_and(|code| code != 0) {
            JobStatus::Failed
        } else {
            JobStatus::Succeeded
        };
        self.update_job(&job, |view| {
            view.status = status;
            view.finished_at = Some(now());
            view.exit_code = exit_code;
            view.error = error;
            view.reason = reason;
            view.stdout_bytes = stdout_bytes;
            view.stderr_bytes = stderr_bytes;
            view.stdout_truncated = stdout_truncated;
            view.stderr_truncated = stderr_truncated;
        })
        .await;
        drop(permit);

        // Guest-side cleanup (and process-tree kill on timeout/failure) runs
        // after the job is recorded so it does not add latency to the tool call.
        let manager = self.clone();
        let cleanup_vm = vm.clone();
        let cleanup_paths = paths.clone();
        let cleanup_token = token.clone();
        tokio::spawn(async move {
            manager
                .cleanup_guest(&cleanup_vm, &cleanup_token, &cleanup_paths, kill)
                .await;
        });
    }

    async fn finish_cancelled(&self, job: &Arc<Job>) {
        self.update_job(job, |view| {
            if !view.status.is_terminal() {
                view.status = JobStatus::Cancelled;
                view.reason = Some("cancelled".to_string());
                view.finished_at = Some(now());
            }
        })
        .await;
    }

    async fn finish_error(&self, job: &Arc<Job>, error: &str) {
        self.update_job(job, |view| {
            view.status = JobStatus::Failed;
            view.error = Some(error.to_string());
            view.finished_at = Some(now());
        })
        .await;
    }

    async fn finish_timeout(&self, job: &Arc<Job>, error: &str) {
        self.update_job(job, |view| {
            view.status = JobStatus::Failed;
            view.error = Some(error.to_string());
            view.reason = Some("timeout".to_string());
            view.finished_at = Some(now());
        })
        .await;
    }

    async fn get_job(&self, job_id: &str) -> Result<Arc<Job>, VmError> {
        self.jobs.lock().await.get(job_id).cloned().ok_or_else(|| {
            VmError::Other(format!(
                "Guest job '{job_id}' not found. Jobs are kept while the MCP server is running; \
                     use guest_run_command to submit a new one."
            ))
        })
    }

    async fn update_job(&self, job: &Arc<Job>, update: impl FnOnce(&mut JobView)) {
        let mut state = job.state.lock().await;
        update(&mut state.view);
    }

    async fn wait_internal(&self, job: &Arc<Job>, timeout: Duration) -> Result<bool, VmError> {
        let deadline = Instant::now() + timeout;
        loop {
            let terminal = {
                let state = job.state.lock().await;
                state.view.status.is_terminal()
            };
            if terminal {
                return Ok(true);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    // ═══════════════════════════════════════════════════════════════
    //  INTERNAL: COMMAND EXECUTION
    // ═══════════════════════════════════════════════════════════════

    async fn execute_command(
        &self,
        vm: &ActiveVm,
        token: &str,
        command: &str,
        cwd: Option<&str>,
        timeout: Duration,
    ) -> ExecOutcome {
        let temp_dir = match validate_guest_temp_dir(&vm.guest.temp_dir) {
            Ok(dir) => dir,
            Err(err) => return exec_failure(err.to_string(), None),
        };
        let paths = command_paths(vm, token);
        let bat_content = build_batch(token, command, cwd, &paths.guest_out, &paths.guest_err);
        let host_bat = self.tmp_dir.join(format!("{token}.bat"));
        let bat_bytes = encode_console_text(&bat_content);
        if let Err(err) = tokio::fs::write(&host_bat, bat_bytes).await {
            return exec_failure(
                format!(
                    "Could not write host batch file '{}': {err}",
                    host_bat.display()
                ),
                None,
            );
        }
        if let Err(err) = self.ensure_guest_dir(vm, &temp_dir).await {
            let _ = tokio::fs::remove_file(&host_bat).await;
            return exec_failure(
                format!("Could not create the guest temp directory: {err}"),
                None,
            );
        }

        let upload_timeout = Duration::from_secs(60);
        if let Err(err) = self
            .copy_to_guest(vm, &host_bat, &paths.guest_bat, upload_timeout)
            .await
        {
            let _ = tokio::fs::remove_file(&host_bat).await;
            return exec_failure(format!("Could not upload command batch: {err}"), None);
        }

        let args = vec![
            "-T".to_string(),
            "ws".to_string(),
            "-gu".to_string(),
            vm.guest_username.clone(),
            "-gp".to_string(),
            vm.guest_password.clone(),
            "runProgramInGuest".to_string(),
            vm.vmx_path.clone(),
            CMD_EXE.to_string(),
            "/c".to_string(),
            paths.guest_bat.clone(),
        ];
        let run = self
            .controller
            .run_guest_vmrun(vm, &args, timeout, "guest_run_command")
            .await;

        let host_out = self.tmp_dir.join(format!("{token}.out"));
        let host_err = self.tmp_dir.join(format!("{token}.err"));
        let file_timeout = self.file_timeout(vm, None);
        let stdout = self
            .download_output(vm, &paths.guest_out, &host_out, file_timeout)
            .await;
        let stderr = self
            .download_output(vm, &paths.guest_err, &host_err, file_timeout)
            .await;
        let _ = tokio::fs::remove_file(&host_bat).await;

        let mut outcome = ExecOutcome {
            exit_code: None,
            stdout,
            stderr,
            error: None,
            reason: None,
        };
        match run {
            Ok(output) => {
                if let Some(error) = transport_error(&output) {
                    outcome.error = Some(error);
                } else {
                    outcome.exit_code = Some(output.exit_code);
                }
            }
            Err(err) => {
                outcome.error = Some(err.to_string());
                if matches!(err, VmError::Timeout { .. }) {
                    outcome.reason = Some("timeout".to_string());
                }
            }
        }
        let _ = tokio::fs::remove_file(&host_out).await;
        let _ = tokio::fs::remove_file(&host_err).await;
        outcome
    }

    async fn download_output(
        &self,
        vm: &ActiveVm,
        guest: &str,
        host: &Path,
        timeout: Duration,
    ) -> Vec<u8> {
        let _ = tokio::fs::remove_file(host).await;
        match self.copy_from_guest(vm, guest, host, timeout).await {
            Ok(()) => {}
            Err(err) => {
                let text = err.to_string();
                if !is_not_found(&text) {
                    debug!(%err, path = guest, "could not retrieve guest output file");
                }
                return Vec::new();
            }
        }
        read_capped_file(host, MAX_OUTPUT_BYTES)
            .await
            .map(|(bytes, _, _)| bytes)
            .unwrap_or_default()
    }

    async fn cleanup_guest(&self, vm: &ActiveVm, token: &str, paths: &CommandPaths, kill: bool) {
        if kill {
            self.kill_guest_token(vm, token).await;
        }
        // VIX's runProgramInGuest mangles cmd.exe arguments containing spaces,
        // so run a tiny cleanup batch instead of `cmd /c del ...`.
        let dir = paths
            .guest_bat
            .rfind('\\')
            .map(|index| &paths.guest_bat[..index])
            .unwrap_or(r"C:\Windows\Temp");
        let guest_cleanup = format!("{dir}\\ntwork-mcp-cleanup-{token}.bat");
        let host_cleanup = self.tmp_dir.join(format!("cleanup-{token}.bat"));
        let cleanup = format!(
            "@echo off\r\ndel /q \"{0}\" \"{1}\" \"{2}\" 2>nul\r\ndel /q \"%~f0\" 2>nul\r\n",
            paths.guest_bat, paths.guest_out, paths.guest_err
        );
        let cleanup_bytes = encode_console_text(&cleanup);
        if tokio::fs::write(&host_cleanup, cleanup_bytes)
            .await
            .is_err()
        {
            return;
        }
        let copied = self
            .copy_to_guest(vm, &host_cleanup, &guest_cleanup, Duration::from_secs(20))
            .await;
        let _ = tokio::fs::remove_file(&host_cleanup).await;
        if copied.is_err() {
            return;
        }
        let args = vec![
            "-T".to_string(),
            "ws".to_string(),
            "-gu".to_string(),
            vm.guest_username.clone(),
            "-gp".to_string(),
            vm.guest_password.clone(),
            "runProgramInGuest".to_string(),
            vm.vmx_path.clone(),
            CMD_EXE.to_string(),
            "/c".to_string(),
            guest_cleanup,
        ];
        let _ = self
            .controller
            .run_guest_vmrun(vm, &args, Duration::from_secs(15), "guest_cleanup")
            .await;
    }

    async fn kill_guest_token(&self, vm: &ActiveVm, token: &str) {
        let script = format!(
            "Get-CimInstance Win32_Process | Where-Object {{ $_.ProcessId -ne $PID -and \
             $_.CommandLine -like '*ntwork-mcp-{token}*' }} | ForEach-Object {{ \
             taskkill.exe /F /T /PID $_.ProcessId 2>$null | Out-Null }}"
        );
        let args = vec![
            "-T".to_string(),
            "ws".to_string(),
            "-gu".to_string(),
            vm.guest_username.clone(),
            "-gp".to_string(),
            vm.guest_password.clone(),
            "runProgramInGuest".to_string(),
            vm.vmx_path.clone(),
            r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe".to_string(),
            "-NoProfile".to_string(),
            "-NonInteractive".to_string(),
            "-Command".to_string(),
            script,
        ];
        let _ = self
            .controller
            .run_guest_vmrun(vm, &args, Duration::from_secs(20), "guest_kill")
            .await;
    }

    // ═══════════════════════════════════════════════════════════════
    //  INTERNAL: VMrun copy helpers
    // ═══════════════════════════════════════════════════════════════

    async fn copy_to_guest(
        &self,
        vm: &ActiveVm,
        host: &Path,
        guest: &str,
        timeout: Duration,
    ) -> Result<(), VmError> {
        let args = vec![
            "-T".to_string(),
            "ws".to_string(),
            "-gu".to_string(),
            vm.guest_username.clone(),
            "-gp".to_string(),
            vm.guest_password.clone(),
            "copyFileFromHostToGuest".to_string(),
            vm.vmx_path.clone(),
            host.to_string_lossy().to_string(),
            guest.to_string(),
        ];
        let output = self
            .controller
            .run_guest_vmrun(vm, &args, timeout, "guest_transfer_to_vm")
            .await?;
        if !output.success() {
            return Err(VmError::command_failed(
                "guest_transfer_to_vm",
                output.detail(),
            ));
        }
        Ok(())
    }

    async fn copy_from_guest(
        &self,
        vm: &ActiveVm,
        guest: &str,
        host: &Path,
        timeout: Duration,
    ) -> Result<(), VmError> {
        let args = vec![
            "-T".to_string(),
            "ws".to_string(),
            "-gu".to_string(),
            vm.guest_username.clone(),
            "-gp".to_string(),
            vm.guest_password.clone(),
            "copyFileFromGuestToHost".to_string(),
            vm.vmx_path.clone(),
            guest.to_string(),
            host.to_string_lossy().to_string(),
        ];
        let output = self
            .controller
            .run_guest_vmrun(vm, &args, timeout, "guest_transfer_from_vm")
            .await?;
        if !output.success() {
            return Err(VmError::command_failed(
                "guest_transfer_from_vm",
                output.detail(),
            ));
        }
        Ok(())
    }

    pub(crate) async fn guest_file_exists(
        &self,
        vm: &ActiveVm,
        guest: &str,
    ) -> Result<bool, VmError> {
        let args = vec![
            "-T".to_string(),
            "ws".to_string(),
            "-gu".to_string(),
            vm.guest_username.clone(),
            "-gp".to_string(),
            vm.guest_password.clone(),
            "fileExistsInGuest".to_string(),
            vm.vmx_path.clone(),
            guest.to_string(),
        ];
        let output = self
            .controller
            .run_guest_vmrun(vm, &args, Duration::from_secs(20), "guest_file_exists")
            .await?;
        if output.success() {
            return Ok(true);
        }
        let detail = output.detail();
        if is_not_found(&detail) {
            Ok(false)
        } else {
            Err(VmError::command_failed("guest_file_exists", detail))
        }
    }

    async fn ensure_guest_dir(&self, vm: &ActiveVm, dir: &str) -> Result<(), VmError> {
        if dir.eq_ignore_ascii_case(r"C:\Windows\Temp") {
            return Ok(());
        }
        let key = format!(
            "{}|{}",
            vm.vmx_path.to_ascii_lowercase(),
            dir.to_ascii_lowercase()
        );
        if self.ensured_dirs.lock().await.contains(&key) {
            return Ok(());
        }
        let mut last_detail = String::new();
        for attempt in 0..2 {
            let args = vec![
                "-T".to_string(),
                "ws".to_string(),
                "-gu".to_string(),
                vm.guest_username.clone(),
                "-gp".to_string(),
                vm.guest_password.clone(),
                "createDirectoryInGuest".to_string(),
                vm.vmx_path.clone(),
                dir.to_string(),
            ];
            match self
                .controller
                .run_guest_vmrun(vm, &args, Duration::from_secs(20), "guest_mkdir")
                .await
            {
                Ok(output)
                    if output.success()
                        || output
                            .detail()
                            .to_ascii_lowercase()
                            .contains("already exists")
                        || output.detail().contains("\u{5df2}\u{5b58}\u{5728}") =>
                {
                    self.ensured_dirs.lock().await.insert(key);
                    return Ok(());
                }
                Ok(output) => last_detail = output.detail(),
                Err(err) => last_detail = err.to_string(),
            }
            if attempt == 0 {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }

        // VIX's createDirectoryInGuest has been observed to fail transiently on
        // a freshly restored snapshot. Fall back to cmd.exe for space-free
        // paths; for paths with spaces, return an actionable error instead of
        // attempting a command line that cmd would split incorrectly.
        if dir.chars().any(char::is_whitespace) {
            return Err(VmError::Other(format!(
                "Could not create guest directory '{dir}': {last_detail}. The path contains \
                 whitespace, so the cmd.exe fallback is disabled; create it manually and retry."
            )));
        }
        let args = vec![
            "-T".to_string(),
            "ws".to_string(),
            "-gu".to_string(),
            vm.guest_username.clone(),
            "-gp".to_string(),
            vm.guest_password.clone(),
            "runProgramInGuest".to_string(),
            vm.vmx_path.clone(),
            r"C:\Windows\System32\cmd.exe".to_string(),
            "/c".to_string(),
            "mkdir".to_string(),
            dir.to_string(),
        ];
        match self
            .controller
            .run_guest_vmrun(vm, &args, Duration::from_secs(20), "guest_mkdir_fallback")
            .await
        {
            Ok(output)
                if output.success()
                    || output
                        .detail()
                        .to_ascii_lowercase()
                        .contains("already exists")
                    || output.detail().contains("\u{5df2}\u{5b58}\u{5728}") =>
            {
                self.ensured_dirs.lock().await.insert(key);
                Ok(())
            }
            Ok(output) => Err(VmError::Other(format!(
                "Could not create guest directory '{dir}': {last_detail}; cmd.exe fallback: {}",
                output.detail()
            ))),
            Err(err) => Err(VmError::Other(format!(
                "Could not create guest directory '{dir}': {last_detail}; cmd.exe fallback: {err}"
            ))),
        }
    }

    fn file_timeout(&self, vm: &ActiveVm, requested: Option<u64>) -> Duration {
        Duration::from_secs(
            requested
                .unwrap_or(vm.timeouts.guest_file_transfer_seconds)
                .clamp(1, 86400),
        )
    }
}

#[derive(Clone)]
struct CommandPaths {
    guest_bat: String,
    guest_out: String,
    guest_err: String,
}

fn command_paths(vm: &ActiveVm, token: &str) -> CommandPaths {
    let dir = validate_guest_temp_dir(&vm.guest.temp_dir)
        .unwrap_or_else(|_| r"C:\Windows\Temp".to_string());
    let dir = dir.trim_end_matches('\\');
    let base = format!("{dir}\\ntwork-mcp-{token}");
    CommandPaths {
        guest_bat: format!("{base}.bat"),
        guest_out: format!("{base}.out"),
        guest_err: format!("{base}.err"),
    }
}

fn build_batch(
    token: &str,
    command: &str,
    cwd: Option<&str>,
    guest_out: &str,
    guest_err: &str,
) -> String {
    let label = format!("ntwork_mcp_{token}");
    let mut batch = String::new();
    batch.push_str("@echo off\r\nsetlocal EnableExtensions\r\n");
    batch.push_str(&format!(
        "call :{label} > \"{}\" 2> \"{}\"\r\nexit /b %ERRORLEVEL%\r\n:{label}\r\n",
        batch_escape(guest_out),
        batch_escape(guest_err)
    ));
    if let Some(cwd) = cwd {
        batch.push_str(&format!(
            "cd /d \"{}\" 2>nul\r\nif errorlevel 1 (\r\n  echo ntwork-mcp: working directory not found 1>&2\r\n  exit /b 9001\r\n)\r\n",
            batch_escape(cwd)
        ));
    }
    let normalized = command.replace("\r\n", "\n").replace('\r', "\n");
    for line in normalized.split('\n') {
        batch.push_str(line);
        batch.push_str("\r\n");
    }
    batch.push_str("exit /b %ERRORLEVEL%\r\n");
    batch
}

fn build_agent_batch(command: &str, cwd: Option<&str>) -> String {
    let mut batch = String::from("@echo off\r\nsetlocal EnableExtensions\r\n");
    if let Some(cwd) = cwd {
        batch.push_str(&format!(
            "cd /d \"{}\" 2>nul\r\nif errorlevel 1 (\r\n  echo ntwork-mcp: working directory \
             not found 1>&2\r\n  exit /b 9001\r\n)\r\n",
            batch_escape(cwd)
        ));
    }
    let normalized = command.replace("\r\n", "\n").replace('\r', "\n");
    for line in normalized.split('\n') {
        batch.push_str(line);
        batch.push_str("\r\n");
    }
    batch.push_str("exit /b %ERRORLEVEL%\r\n");
    batch
}

fn batch_escape(value: &str) -> String {
    value.replace('%', "%%")
}

fn validate_command(command: &str) -> Result<(), VmError> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return Err(VmError::Other("Command must not be empty.".to_string()));
    }
    if command.len() > 64 * 1024 {
        return Err(VmError::Other(
            "Command is too long (maximum 64 KiB). Write it to a guest script instead.".to_string(),
        ));
    }
    if command.contains('\0') {
        return Err(VmError::Other(
            "Command must not contain NUL bytes.".to_string(),
        ));
    }
    Ok(())
}

fn validate_guest_path(path: &str) -> Result<String, VmError> {
    let path = path.trim();
    if path.is_empty() {
        return Err(VmError::Other("Guest path must not be empty.".to_string()));
    }
    if path.contains('\0') || path.contains('"') || path.chars().any(|c| c.is_control()) {
        return Err(VmError::Other(format!(
            "Invalid guest path '{path}': quotes, control characters, and NUL are not allowed."
        )));
    }
    let bytes = path.as_bytes();
    let drive_absolute = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/');
    let unc = path.starts_with(r"\\");
    if !drive_absolute && !unc {
        return Err(VmError::Other(format!(
            "Guest path '{path}' must be an absolute Windows path (for example C:\\Temp\\file.txt)."
        )));
    }
    Ok(path.replace('/', r"\"))
}

fn validate_guest_temp_dir(dir: &str) -> Result<String, VmError> {
    let dir = validate_guest_path(dir)?;
    if dir.contains(['&', '|', '<', '>', '^', '%', ' ']) {
        return Err(VmError::Other(format!(
            "Guest temp directory '{dir}' contains characters unsafe for the command batch \
             wrapper (spaces are not supported; use a path such as C:\\Windows\\Temp)."
        )));
    }
    Ok(dir.trim_end_matches('\\').to_string())
}

fn guest_parent(path: &str) -> Option<String> {
    let idx = path.rfind('\\')?;
    if idx == 0 {
        return None;
    }
    let parent = &path[..idx];
    if parent.len() == 2 && parent.as_bytes()[1] == b':' {
        return None;
    }
    Some(parent.to_string())
}

fn guest_agent_install_dir() -> &'static str {
    r"C:\ProgramData\ntwork-mcp"
}

fn guest_agent_data_dir() -> &'static str {
    r"C:\ProgramData\ntwork-mcp\data"
}

fn local_agent_path() -> Result<PathBuf, VmError> {
    let dir = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    Ok(dir.join(if cfg!(windows) {
        "ntwork-guest-agent.exe"
    } else {
        "ntwork-guest-agent"
    }))
}

async fn commit_host_temp(temp: &Path, host: &Path) -> Result<(), VmError> {
    if tokio::fs::try_exists(host).await.unwrap_or(false) {
        let _ = tokio::fs::remove_file(host).await;
    }
    tokio::fs::rename(temp, host).await.map_err(|err| {
        let _ = std::fs::remove_file(temp);
        VmError::Other(format!(
            "Copied from guest but could not move '{}' to '{}': {err}",
            temp.display(),
            host.display()
        ))
    })
}

async fn resolve_host_file(path: &str) -> Result<PathBuf, VmError> {
    let path = crate::config::expand_env_vars(path.trim());
    if path.is_empty() {
        return Err(VmError::Other("Host path must not be empty.".to_string()));
    }
    let absolute = std::path::absolute(&path)
        .map_err(|err| VmError::Other(format!("Invalid host path '{path}': {err}")))?;
    let metadata = tokio::fs::metadata(&absolute)
        .await
        .map_err(|err| VmError::Other(format!("Host file '{}': {err}", absolute.display())))?;
    if !metadata.is_file() {
        return Err(VmError::Other(format!(
            "Host path '{}' is not a regular file.",
            absolute.display()
        )));
    }
    Ok(absolute)
}

async fn resolve_host_target(path: &str) -> Result<PathBuf, VmError> {
    let path = crate::config::expand_env_vars(path.trim());
    if path.is_empty() {
        return Err(VmError::Other("Host path must not be empty.".to_string()));
    }
    std::path::absolute(&path)
        .map_err(|err| VmError::Other(format!("Invalid host path '{path}': {err}")))
}

fn agent_reports_exists(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("http 409") || lower.contains("file exists") || lower.contains("already exists")
}

fn map_agent_status(status: &str) -> JobStatus {
    match status {
        "succeeded" => JobStatus::Succeeded,
        "failed" | "interrupted" => JobStatus::Failed,
        "cancelled" => JobStatus::Cancelled,
        "queued" => JobStatus::Queued,
        _ => JobStatus::Running,
    }
}

fn is_not_found(detail: &str) -> bool {
    let lower = detail.to_lowercase();
    lower.contains("not found")
        || lower.contains("does not exist")
        || lower.contains("cannot find")
        || lower.contains("no such file")
        || detail.contains("\u{672a}\u{627e}\u{5230}\u{6587}\u{4ef6}")
        || detail.contains("\u{4e0d}\u{5b58}\u{5728}")
}

fn transport_error(output: &crate::vmrun::VmrunOutput) -> Option<String> {
    if output.exit_code == 0 {
        return None;
    }
    // vmrun prints this marker when the guest program ran and returned a
    // non-zero code. That is a command result, not a transport failure.
    if output
        .stdout
        .contains("Guest program exited with non-zero exit code")
    {
        return None;
    }
    let detail = output.detail();
    if detail
        .trim_start()
        .to_ascii_lowercase()
        .starts_with("error:")
        || output.exit_code < 0
    {
        return Some(detail);
    }
    None
}

fn exec_failure(error: String, reason: Option<String>) -> ExecOutcome {
    ExecOutcome {
        exit_code: None,
        stdout: Vec::new(),
        stderr: Vec::new(),
        error: Some(error),
        reason,
    }
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

async fn job_view(job: &Arc<Job>) -> JobView {
    job.state.lock().await.view.clone()
}

async fn store_output(path: &Path, bytes: &[u8]) -> (u64, bool) {
    let total = bytes.len() as u64;
    let truncated = total > MAX_OUTPUT_BYTES;
    let end = bytes.len().min(MAX_OUTPUT_BYTES as usize);
    if let Err(err) = tokio::fs::write(path, &bytes[..end]).await {
        warn!(path = %path.display(), %err, "could not store guest output");
    }
    (total, truncated)
}

struct OutputSlice {
    bytes: Vec<u8>,
    has_more: bool,
}

async fn read_output_slice(path: &Path, offset: u64, limit: u64) -> OutputSlice {
    let mut file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(_) => {
            return OutputSlice {
                bytes: Vec::new(),
                has_more: false,
            };
        }
    };
    let total = file.metadata().await.map(|m| m.len()).unwrap_or(0);
    if offset >= total {
        return OutputSlice {
            bytes: Vec::new(),
            has_more: false,
        };
    }
    if file.seek(std::io::SeekFrom::Start(offset)).await.is_err() {
        return OutputSlice {
            bytes: Vec::new(),
            has_more: false,
        };
    }
    let mut buf = Vec::with_capacity(limit.min(1 << 20) as usize);
    if file.take(limit).read_to_end(&mut buf).await.is_err() {
        return OutputSlice {
            bytes: Vec::new(),
            has_more: false,
        };
    }
    OutputSlice {
        has_more: offset + (buf.len() as u64) < total,
        bytes: buf,
    }
}

async fn read_capped_file(path: &Path, cap: u64) -> std::io::Result<(Vec<u8>, u64, bool)> {
    let file = tokio::fs::File::open(path).await?;
    let total = file.metadata().await?.len();
    let mut buf = Vec::new();
    file.take(cap).read_to_end(&mut buf).await?;
    Ok((buf, total, total > cap))
}

fn decode_output(bytes: &[u8]) -> String {
    decode_console_output(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_path_validation() {
        assert_eq!(
            validate_guest_path(r"C:\Windows\Temp\a.txt").unwrap(),
            r"C:\Windows\Temp\a.txt"
        );
        assert_eq!(
            validate_guest_path("C:/Windows/Temp/a.txt").unwrap(),
            r"C:\Windows\Temp\a.txt"
        );
        assert!(validate_guest_path("relative\\a.txt").is_err());
        assert!(validate_guest_path(r#"C:\bad"quote.txt"#).is_err());
        assert!(validate_guest_path(r#"C:\bad"char.txt"#).is_err());
        assert!(validate_guest_temp_dir(r"C:\Windows\Temp").is_ok());
        assert!(validate_guest_temp_dir(r"C:\Temp&Bad").is_err());
    }

    #[test]
    fn batch_contains_cwd_and_multiline_command() {
        let batch = build_batch(
            "abc123",
            "echo one\r\necho two 1>&2",
            Some(r"C:\Windows"),
            r"C:\Windows\Temp\x.out",
            r"C:\Windows\Temp\x.err",
        );
        assert!(batch.contains(
            r#"call :ntwork_mcp_abc123 > "C:\Windows\Temp\x.out" 2> "C:\Windows\Temp\x.err""#
        ));
        assert!(batch.contains(r#"cd /d "C:\Windows" 2>nul"#));
        assert!(batch.contains("echo one\r\necho two 1>&2\r\n"));
        assert!(batch.ends_with("exit /b %ERRORLEVEL%\r\n"));
    }

    #[test]
    fn command_validation_limits() {
        assert!(validate_command("echo hi").is_ok());
        assert!(validate_command("  ").is_err());
        assert!(validate_command(&"x".repeat(64 * 1024 + 1)).is_err());
    }

    #[test]
    fn agent_batch_contains_cwd_and_command() {
        let batch = build_agent_batch("echo hello\r\nexit /b 2", Some(r"C:\Windows"));
        assert!(batch.starts_with("@echo off\r\n"));
        assert!(batch.contains(r#"cd /d "C:\Windows" 2>nul"#));
        assert!(batch.contains("echo hello\r\nexit /b 2\r\n"));
        assert!(batch.ends_with("exit /b %ERRORLEVEL%\r\n"));
    }

    #[test]
    fn agent_status_mapping_is_terminal_aware() {
        assert_eq!(map_agent_status("succeeded"), JobStatus::Succeeded);
        assert_eq!(map_agent_status("failed"), JobStatus::Failed);
        assert_eq!(map_agent_status("cancelled"), JobStatus::Cancelled);
        assert_eq!(map_agent_status("running"), JobStatus::Running);
        assert!(JobStatus::Succeeded.is_terminal());
        assert!(!JobStatus::Running.is_terminal());
    }

    #[test]
    fn guest_parent_handles_drive_root() {
        assert_eq!(
            guest_parent(r"C:\Windows\Temp\a.txt"),
            Some(r"C:\Windows\Temp".to_string())
        );
        assert_eq!(guest_parent(r"C:\a.txt"), None);
    }

    #[test]
    fn transport_error_distinguishes_command_exit_code() {
        use crate::vmrun::VmrunOutput;
        let command_failed = VmrunOutput {
            exit_code: 7,
            stdout: "Guest program exited with non-zero exit code: 7".to_string(),
            stderr: String::new(),
        };
        assert!(transport_error(&command_failed).is_none());
        let auth_failed = VmrunOutput {
            exit_code: -1,
            stdout: "Error: The guest does not support empty passwords".to_string(),
            stderr: String::new(),
        };
        assert!(transport_error(&auth_failed).is_some());
    }
}
