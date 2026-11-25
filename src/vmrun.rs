use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::Semaphore;
use tracing::{debug, warn};

use crate::error::VmError;
use crate::winutil::decode_console_output;

/// Result of one vmrun invocation.
#[derive(Clone, Debug)]
pub struct VmrunOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl VmrunOutput {
    /// vmrun occasionally exits 0 while printing `Error: ...`; treat that as
    /// a failure too.
    pub fn success(&self) -> bool {
        self.exit_code == 0 && !self.stdout.trim_start().starts_with("Error:")
    }

    /// Best available error text (stderr, else stdout).
    pub fn detail(&self) -> String {
        let stderr = self.stderr.trim();
        if !stderr.is_empty() {
            return stderr.to_string();
        }
        self.stdout.trim().to_string()
    }
}

/// Serialized vmrun executor.
///
/// VMware does not tolerate concurrent vmrun calls against the same VM, so a
/// single-permit semaphore serializes every invocation. Each call has a hard
/// timeout; the VM password never appears in logs.
pub struct VmrunClient {
    path: PathBuf,
    gate: Semaphore,
}

impl VmrunClient {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            gate: Semaphore::new(1),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// True while a vmrun process is running. State refreshes use this to
    /// avoid queuing behind long operations.
    pub fn is_busy(&self) -> bool {
        self.gate.available_permits() == 0
    }

    /// Run vmrun with the given arguments. `password` is the VM encryption
    /// password (passed as `-vp`); it is never logged.
    pub async fn run(
        &self,
        password: Option<&str>,
        args: &[String],
        timeout: Duration,
        operation: &str,
    ) -> Result<VmrunOutput, VmError> {
        let gate_timeout = timeout + Duration::from_secs(10);
        let permit = match tokio::time::timeout(gate_timeout, self.gate.acquire()).await {
            Ok(Ok(permit)) => permit,
            Ok(Err(_)) => {
                return Err(VmError::Other(
                    "internal vmrun scheduler closed unexpectedly".to_string(),
                ));
            }
            Err(_) => {
                return Err(VmError::timeout(
                    format!("{operation} (waiting for the in-flight vmrun command)"),
                    gate_timeout.as_secs(),
                    "Another vmrun operation is stuck. Check VMware Workstation; if the VM is \
                     locked, wait and retry, or restore a snapshot with vm_snapshot_restore."
                        .to_string(),
                ));
            }
        };

        let result = self.run_inner(password, args, timeout, operation).await;
        drop(permit);
        result
    }

    async fn run_inner(
        &self,
        password: Option<&str>,
        args: &[String],
        timeout: Duration,
        operation: &str,
    ) -> Result<VmrunOutput, VmError> {
        let mut command = Command::new(&self.path);
        if let Some(password) = password.filter(|p| !p.is_empty()) {
            command.arg("-vp").arg(password);
        }
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // If the MCP request is cancelled, do not leave an orphaned vmrun
            // holding VMware's per-VM lock.
            .kill_on_drop(true);

        #[cfg(windows)]
        {
            // CREATE_NO_WINDOW: no console flicker in an MCP server.
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }

        debug!(
            vmrun = %self.path.display(),
            args = %redacted_args(args),
            timeout_secs = timeout.as_secs(),
            "running vmrun"
        );

        let mut child = command.spawn().map_err(|err| {
            VmError::VmrunUnavailable(format!(
                "failed to start '{}': {err}. Check Vm:VmrunPath in the config file.",
                self.path.display()
            ))
        })?;

        let mut stdout_pipe = child
            .stdout
            .take()
            .expect("stdout is piped by construction");
        let mut stderr_pipe = child
            .stderr
            .take()
            .expect("stderr is piped by construction");

        let stdout_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            let _ = stdout_pipe.read_to_end(&mut buf).await;
            buf
        });
        let stderr_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            let _ = stderr_pipe.read_to_end(&mut buf).await;
            buf
        });

        let wait_result = tokio::time::timeout(timeout, child.wait()).await;
        let status = match wait_result {
            Ok(Ok(status)) => status,
            Ok(Err(err)) => {
                stdout_task.abort();
                stderr_task.abort();
                return Err(VmError::Other(format!(
                    "{operation} failed while waiting for vmrun: {err}"
                )));
            }
            Err(_) => {
                // Kill only vmrun itself, not VMware's VM processes: a slow
                // start may still complete inside Workstation.
                let _ = child.kill().await;
                let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
                stdout_task.abort();
                stderr_task.abort();
                warn!(operation, "vmrun timed out and was killed");
                return Err(VmError::timeout(
                    operation,
                    timeout.as_secs(),
                    "vmrun was terminated, but the operation may still be completing inside \
                     VMware. Call get_system_state to check the real power state before retrying."
                        .to_string(),
                ));
            }
        };

        // Drain pipes with a short bound: a grandchild could inherit the
        // handles and keep them open after vmrun exits.
        let stdout_bytes = drain(stdout_task).await;
        let stderr_bytes = drain(stderr_task).await;

        let stdout = decode_console_output(&stdout_bytes);
        let mut stderr = decode_console_output(&stderr_bytes);

        // vmrun writes most failures to stdout as "Error: ..." and leaves
        // stderr empty. Surface that through stderr for uniform handling.
        if !status.success() && stderr.trim().is_empty() && !stdout.trim().is_empty() {
            stderr = stdout.clone();
        }

        let output = VmrunOutput {
            exit_code: status.code().unwrap_or(-1),
            stdout,
            stderr,
        };

        if !output.success() {
            debug!(
                operation,
                exit = output.exit_code,
                stdout = %truncate(&output.stdout, 500),
                stderr = %truncate(&output.stderr, 500),
                "vmrun failed"
            );
        }

        Ok(output)
    }
}

async fn drain(task: tokio::task::JoinHandle<Vec<u8>>) -> Vec<u8> {
    match tokio::time::timeout(Duration::from_secs(2), task).await {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(_)) | Err(_) => Vec::new(),
    }
}

fn redacted_args(args: &[String]) -> String {
    let mut out = Vec::with_capacity(args.len());
    let mut redact_next = false;
    for arg in args {
        if redact_next {
            out.push("<redacted>".to_string());
            redact_next = false;
            continue;
        }
        if arg == "-gp" || arg.eq_ignore_ascii_case("-guestpassword") {
            out.push(arg.clone());
            redact_next = true;
            continue;
        }
        if arg.chars().any(char::is_whitespace) {
            out.push(format!("\"{arg}\""));
        } else {
            out.push(arg.clone());
        }
    }
    out.join(" ")
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let truncated: String = text.chars().take(max).collect();
    format!("{truncated}...")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn success_requires_zero_exit_and_no_error_prefix() {
        let ok = VmrunOutput {
            exit_code: 0,
            stdout: "Total snapshots: 1\n".into(),
            stderr: String::new(),
        };
        assert!(ok.success());

        let printed_error = VmrunOutput {
            exit_code: 0,
            stdout: "Error: VM not found\n".into(),
            stderr: String::new(),
        };
        assert!(!printed_error.success());

        let failed = VmrunOutput {
            exit_code: 1,
            stdout: String::new(),
            stderr: "boom".into(),
        };
        assert!(!failed.success());
        assert_eq!(failed.detail(), "boom");
    }

    #[test]
    fn detail_falls_back_to_stdout() {
        let output = VmrunOutput {
            exit_code: 1,
            stdout: "Error: Cannot open VM\n".into(),
            stderr: String::new(),
        };
        assert_eq!(output.detail(), "Error: Cannot open VM");
    }

    #[test]
    fn redacts_nothing_but_quotes_spaces() {
        let args = vec!["-T".to_string(), "ws".to_string(), "start".to_string()];
        assert_eq!(redacted_args(&args), "-T ws start");
        let args = vec!["C:\\Virtual Machines\\a.vmx".to_string()];
        assert_eq!(redacted_args(&args), "\"C:\\Virtual Machines\\a.vmx\"");
    }

    #[test]
    fn redacts_guest_password_arguments() {
        let args = vec![
            "-gu".to_string(),
            "user".to_string(),
            "-gp".to_string(),
            "secret".to_string(),
            "runProgramInGuest".to_string(),
        ];
        let text = redacted_args(&args);
        assert!(!text.contains("secret"));
        assert!(text.contains("-gp <redacted>"));
    }
}
