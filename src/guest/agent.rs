//! Optional fast path: Rust client for the existing slavecomputer-compatible
//! in-guest HTTP agent. The native VIX implementation remains the fallback for
//! VMs where the agent is not installed or not reachable.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio_util::io::ReaderStream;

use crate::vm::{ActiveVm, VmController};

const HEALTH_TIMEOUT: Duration = Duration::from_secs(2);
const POSITIVE_CACHE: Duration = Duration::from_secs(2);
const NEGATIVE_CACHE: Duration = Duration::from_secs(5);
const OUTPUT_CHUNK: u64 = 1024 * 1024;

#[derive(Clone)]
pub struct AgentClient {
    controller: Arc<VmController>,
    http: Client,
    cached_url: Arc<tokio::sync::Mutex<Option<(String, String)>>>,
    unavailable: Arc<tokio::sync::Mutex<Option<(String, Instant)>>>,
    last_ok: Arc<tokio::sync::Mutex<Option<(String, Instant)>>>,
    identities: Arc<tokio::sync::Mutex<Option<(String, String)>>>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct AgentJob {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub finished_at: Option<String>,
}

impl AgentJob {
    pub fn is_terminal(&self) -> bool {
        matches!(
            self.status.as_str(),
            "succeeded" | "failed" | "cancelled" | "interrupted"
        )
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct AgentCommandResponse {
    pub job: AgentJob,
    #[serde(default)]
    pub stdout: String,
    #[serde(default)]
    pub stderr: String,
    #[serde(default)]
    pub stdout_truncated: bool,
    #[serde(default)]
    pub stderr_truncated: bool,
}

#[derive(Clone, Debug, Deserialize)]
pub struct AgentSubmitResponse {
    #[serde(default)]
    pub job_id: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct AgentInputRequest {
    pub action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub x: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub y: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub button: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delta: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clicks: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_x: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_y: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repeat: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub direction: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<i32>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct AgentInputResponse {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub session: u32,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub x: Option<i32>,
    #[serde(default)]
    pub y: Option<i32>,
    #[serde(default)]
    pub width: Option<i32>,
    #[serde(default)]
    pub height: Option<i32>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, Default)]
pub struct ScreenMeta {
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    #[serde(default)]
    pub origin_x: i32,
    #[serde(default)]
    pub origin_y: i32,
    #[serde(default)]
    pub session: u32,
    #[serde(default)]
    pub dpi: u32,
    #[serde(default)]
    pub format: String,
    #[serde(default)]
    pub bytes: u64,
    #[serde(default)]
    pub blank: bool,
    #[serde(default)]
    pub capture_ms: u64,
    #[serde(default)]
    pub window_title: String,
    #[serde(default)]
    pub window_class: String,
    #[serde(default)]
    pub process_id: u32,
    #[serde(default)]
    pub process_name: String,
    #[serde(default)]
    pub cursor_x: i32,
    #[serde(default)]
    pub cursor_y: i32,
}

#[derive(Clone, Debug)]
pub struct AgentScreen {
    pub image: Vec<u8>,
    pub meta: ScreenMeta,
}

#[derive(Clone, Debug, Serialize, Default)]
pub struct AgentDesktopRequest {
    pub action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hwnd: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_depth: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_nodes: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub element: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub element_action: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub x: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub y: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<i32>,
}

#[derive(Clone, Debug, Deserialize, Serialize, Default)]
pub struct AgentRectInfo {
    #[serde(default)]
    pub left: i32,
    #[serde(default)]
    pub top: i32,
    #[serde(default)]
    pub right: i32,
    #[serde(default)]
    pub bottom: i32,
}

#[derive(Clone, Debug, Deserialize, Default)]
pub struct AgentWindowInfo {
    #[serde(default)]
    pub hwnd: u64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub class_name: String,
    #[serde(default)]
    pub process_id: u32,
    #[serde(default)]
    pub process_name: String,
    #[serde(default)]
    pub rect: AgentRectInfo,
    #[serde(default)]
    pub minimized: bool,
    #[serde(default)]
    pub maximized: bool,
    #[serde(default)]
    pub foreground: bool,
    #[serde(default)]
    pub visible: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, Default)]
pub struct AgentUiaNode {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub control_type: String,
    #[serde(default)]
    pub control_type_id: i32,
    #[serde(default)]
    pub class_name: String,
    #[serde(default)]
    pub automation_id: String,
    #[serde(default)]
    pub rect: AgentRectInfo,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub offscreen: bool,
    #[serde(default)]
    pub focused: bool,
    #[serde(default)]
    pub keyboard_focusable: bool,
    #[serde(default)]
    pub password: bool,
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default)]
    pub children: Vec<AgentUiaNode>,
}

#[derive(Clone, Debug, Deserialize, Default)]
pub struct AgentDesktopResponse {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub windows: Vec<AgentWindowInfo>,
    #[serde(default)]
    pub tree: Option<AgentUiaNode>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub nodes: usize,
}

#[derive(Clone, Debug, Deserialize)]
pub struct AgentOutput {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub next_offset: u64,
    #[serde(default)]
    pub has_more: bool,
}

#[derive(Debug, Deserialize)]
struct UploadResponse {
    #[serde(default)]
    size_bytes: u64,
}

#[derive(Serialize)]
struct CommandRequest<'a> {
    mode: &'a str,
    executable: &'a str,
    args: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cwd: Option<&'a str>,
    timeout_sec: u64,
}

impl AgentClient {
    pub fn new(controller: Arc<VmController>) -> Self {
        let http = Client::builder()
            .no_proxy()
            .connect_timeout(HEALTH_TIMEOUT)
            .build()
            .expect("failed to build the guest-agent HTTP client");
        Self {
            controller,
            http,
            cached_url: Arc::new(tokio::sync::Mutex::new(None)),
            unavailable: Arc::new(tokio::sync::Mutex::new(None)),
            last_ok: Arc::new(tokio::sync::Mutex::new(None)),
            identities: Arc::new(tokio::sync::Mutex::new(None)),
        }
    }

    /// Identity of the agent process (`whoami` through the agent), cached per
    /// VM. Agents installed as a SYSTEM scheduled task normally report
    /// `nt authority\system`.
    pub async fn identity(&self, vm: &ActiveVm) -> String {
        let path = vm.vmx_path.to_ascii_lowercase();
        if let Some((cached, identity)) = self.identities.lock().await.as_ref()
            && cached == &path
        {
            return identity.clone();
        }
        let identity = match self.run_sync(vm, "whoami", None, 10).await {
            Ok(response) => {
                let value = response.stdout.trim();
                if value.is_empty() {
                    "agent service identity (unknown)".to_string()
                } else {
                    value.to_string()
                }
            }
            Err(_) => "agent service identity (unknown)".to_string(),
        };
        *self.identities.lock().await = Some((path, identity.clone()));
        identity
    }

    pub async fn refresh(&self, vm: &ActiveVm) {
        let _ = vm;
        *self.cached_url.lock().await = None;
        *self.unavailable.lock().await = None;
        *self.last_ok.lock().await = None;
        *self.identities.lock().await = None;
    }

    /// Distinguish the self-contained ntwork agent from the older external
    /// slavecomputer agent. Both speak the same command/file API.
    pub async fn is_local_agent(&self, vm: &ActiveVm) -> bool {
        let Some(base) = self.base_url(vm).await else {
            return false;
        };
        let Ok(response) = self
            .http
            .get(format!("{base}/health"))
            .timeout(HEALTH_TIMEOUT)
            .send()
            .await
        else {
            return false;
        };
        if !response.status().is_success() {
            return false;
        }
        let body = response.text().await.unwrap_or_default();
        body.contains("\"agent\":\"ntwork\"") || body.contains("\"agent\": \"ntwork\"")
    }

    pub async fn input(
        &self,
        vm: &ActiveVm,
        request: &AgentInputRequest,
    ) -> Result<AgentInputResponse, String> {
        let base = self
            .base_url(vm)
            .await
            .ok_or_else(|| "guest agent URL unavailable".to_string())?;
        let extra_seconds = input_budget_ms(request) / 1000;
        let response = self
            .http
            .post(format!("{base}/input"))
            .json(request)
            .timeout(Duration::from_secs(30 + extra_seconds.min(300)))
            .send()
            .await
            .map_err(|err| format!("guest agent input request failed: {err}"))?;
        let response = ensure_success(response).await?;
        response
            .json::<AgentInputResponse>()
            .await
            .map_err(|err| format!("invalid guest agent input response: {err}"))
    }

    pub async fn screenshot(&self, vm: &ActiveVm, format: &str) -> Result<AgentScreen, String> {
        let base = self
            .base_url(vm)
            .await
            .ok_or_else(|| "guest agent URL unavailable".to_string())?;
        let format = if format.eq_ignore_ascii_case("png") {
            "png"
        } else {
            "jpeg"
        };
        let response = self
            .http
            .get(format!("{base}/screenshot?format={format}&quality=85"))
            .timeout(Duration::from_secs(45))
            .send()
            .await
            .map_err(|err| format!("guest agent screenshot request failed: {err}"))?;
        let response = ensure_success(response).await?;
        let headers = response.headers().clone();
        let mut meta = ScreenMeta {
            width: header_u32(&headers, "x-ntwork-width"),
            height: header_u32(&headers, "x-ntwork-height"),
            origin_x: header_i32(&headers, "x-ntwork-origin-x"),
            origin_y: header_i32(&headers, "x-ntwork-origin-y"),
            session: header_u32(&headers, "x-ntwork-session"),
            dpi: header_u32(&headers, "x-ntwork-dpi"),
            format: header_string(&headers, "x-ntwork-format").unwrap_or_else(|| "png".to_string()),
            blank: header_string(&headers, "x-ntwork-blank").as_deref() == Some("true"),
            ..ScreenMeta::default()
        };
        let image = response
            .bytes()
            .await
            .map_err(|err| format!("read guest agent screenshot: {err}"))?
            .to_vec();
        if image.is_empty() {
            return Err("guest agent returned an empty screenshot".to_string());
        }
        meta.bytes = image.len() as u64;
        if let Ok(full) = self.screen_meta(vm).await
            && full.width == meta.width
            && full.height == meta.height
        {
            meta = full;
        }
        Ok(AgentScreen { image, meta })
    }

    pub async fn desktop(
        &self,
        vm: &ActiveVm,
        request: &AgentDesktopRequest,
    ) -> Result<AgentDesktopResponse, String> {
        let base = self
            .base_url(vm)
            .await
            .ok_or_else(|| "guest agent URL unavailable".to_string())?;
        let response = self
            .http
            .post(format!("{base}/desktop"))
            .json(request)
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .map_err(|err| format!("guest agent desktop request failed: {err}"))?;
        let response = ensure_success(response).await?;
        response
            .json::<AgentDesktopResponse>()
            .await
            .map_err(|err| format!("invalid guest agent desktop response: {err}"))
    }

    pub async fn supports_desktop(&self, vm: &ActiveVm) -> bool {
        let Some(base) = self.base_url(vm).await else {
            return false;
        };
        let Ok(response) = self
            .http
            .get(format!("{base}/health"))
            .timeout(HEALTH_TIMEOUT)
            .send()
            .await
        else {
            return false;
        };
        if !response.status().is_success() {
            return false;
        }
        let body = response.text().await.unwrap_or_default();
        body.contains("\"desktop\":true")
            || body.contains("\"desktop\": true")
            || body.contains("\"uia\":true")
            || body.contains("\"uia\": true")
    }

    pub async fn screen_meta(&self, vm: &ActiveVm) -> Result<ScreenMeta, String> {
        let base = self
            .base_url(vm)
            .await
            .ok_or_else(|| "guest agent URL unavailable".to_string())?;
        let response = self
            .http
            .get(format!("{base}/screen"))
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .map_err(|err| format!("guest agent screen metadata request failed: {err}"))?;
        let response = ensure_success(response).await?;
        response
            .json::<ScreenMeta>()
            .await
            .map_err(|err| format!("invalid guest agent screen metadata: {err}"))
    }

    pub async fn supports_screenshot(&self, vm: &ActiveVm) -> bool {
        let Some(base) = self.base_url(vm).await else {
            return false;
        };
        let Ok(response) = self
            .http
            .get(format!("{base}/health"))
            .timeout(HEALTH_TIMEOUT)
            .send()
            .await
        else {
            return false;
        };
        if !response.status().is_success() {
            return false;
        }
        let body = response.text().await.unwrap_or_default();
        body.contains("\"screenshot\":true") || body.contains("\"screenshot\": true")
    }

    pub async fn is_available(&self, vm: &ActiveVm) -> bool {
        if !vm.guest.prefer_agent {
            return false;
        }
        let path = vm.vmx_path.to_ascii_lowercase();
        if let Some((cached, until)) = self.unavailable.lock().await.as_ref()
            && cached == &path
            && Instant::now() < *until
        {
            return false;
        }
        if let Some((cached, at)) = self.last_ok.lock().await.as_ref()
            && cached == &path
            && at.elapsed() < POSITIVE_CACHE
        {
            return true;
        }
        let Some(base) = self.base_url(vm).await else {
            self.mark_unavailable(&path).await;
            return false;
        };
        let result = self
            .http
            .get(format!("{base}/health"))
            .timeout(HEALTH_TIMEOUT)
            .send()
            .await;
        match result {
            Ok(response) if response.status().is_success() => {
                let body = response.text().await.unwrap_or_default();
                if body.contains("\"ok\"") {
                    *self.last_ok.lock().await = Some((path, Instant::now()));
                    return true;
                }
                self.mark_unavailable(&path).await;
                false
            }
            _ => {
                self.mark_unavailable(&path).await;
                false
            }
        }
    }

    pub async fn base_url(&self, vm: &ActiveVm) -> Option<String> {
        let configured = vm.guest.agent_base_url.trim();
        if !configured.is_empty() {
            return Some(configured.trim_end_matches('/').to_string());
        }
        let path = vm.vmx_path.to_ascii_lowercase();
        if let Some((cached_path, cached_url)) = self.cached_url.lock().await.as_ref()
            && cached_path == &path
        {
            return Some(cached_url.clone());
        }
        let ip = match self.controller.guest_ip(vm).await {
            Ok(ip) => ip,
            Err(err) => {
                tracing::debug!(%err, "guest agent URL unavailable: no guest IP");
                return None;
            }
        };
        let url = format!("http://{ip}:{}", vm.guest.agent_port);
        *self.cached_url.lock().await = Some((path, url.clone()));
        Some(url)
    }

    async fn mark_unavailable(&self, path: &str) {
        *self.unavailable.lock().await = Some((path.to_string(), Instant::now() + NEGATIVE_CACHE));
        *self.cached_url.lock().await = None;
        *self.last_ok.lock().await = None;
    }

    pub async fn run_sync(
        &self,
        vm: &ActiveVm,
        command: &str,
        cwd: Option<&str>,
        timeout_secs: u64,
    ) -> Result<AgentCommandResponse, String> {
        self.run_sync_program(
            vm,
            "cmd.exe",
            vec!["/c".to_string(), command.to_string()],
            cwd,
            timeout_secs,
        )
        .await
    }

    pub async fn run_sync_program(
        &self,
        vm: &ActiveVm,
        executable: &str,
        args: Vec<String>,
        cwd: Option<&str>,
        timeout_secs: u64,
    ) -> Result<AgentCommandResponse, String> {
        let base = self
            .base_url(vm)
            .await
            .ok_or_else(|| "guest agent URL unavailable".to_string())?;
        let request = CommandRequest {
            mode: "sync",
            executable,
            args,
            cwd,
            timeout_sec: timeout_secs,
        };
        let response = self
            .http
            .post(format!("{base}/commands"))
            .json(&request)
            .timeout(Duration::from_secs(timeout_secs + 30))
            .send()
            .await
            .map_err(|err| format!("guest agent command request failed: {err}"))?;
        let response = ensure_success(response).await?;
        response
            .json::<AgentCommandResponse>()
            .await
            .map_err(|err| format!("invalid guest agent command response: {err}"))
    }

    pub async fn submit_program(
        &self,
        vm: &ActiveVm,
        executable: &str,
        args: Vec<String>,
        cwd: Option<&str>,
        timeout_secs: u64,
    ) -> Result<AgentSubmitResponse, String> {
        let base = self
            .base_url(vm)
            .await
            .ok_or_else(|| "guest agent URL unavailable".to_string())?;
        let request = CommandRequest {
            mode: "async",
            executable,
            args,
            cwd,
            timeout_sec: timeout_secs,
        };
        let response = self
            .http
            .post(format!("{base}/commands"))
            .json(&request)
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|err| format!("guest agent submit failed: {err}"))?;
        let response = ensure_success(response).await?;
        let submit = response
            .json::<AgentSubmitResponse>()
            .await
            .map_err(|err| format!("invalid guest agent submit response: {err}"))?;
        if submit.job_id.is_empty() {
            return Err("guest agent returned an empty job id".to_string());
        }
        Ok(submit)
    }

    pub async fn job(&self, base: &str, id: &str) -> Result<AgentJob, String> {
        let response = self
            .http
            .get(format!("{base}/jobs/{id}"))
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .map_err(|err| format!("guest agent job request failed: {err}"))?;
        let response = ensure_success(response).await?;
        response
            .json::<AgentJob>()
            .await
            .map_err(|err| format!("invalid guest agent job response: {err}"))
    }

    pub async fn job_output(
        &self,
        base: &str,
        id: &str,
        stream: &str,
        offset: u64,
        limit: u64,
    ) -> Result<AgentOutput, String> {
        let mut url = Url::parse(&format!("{base}/jobs/{id}/output"))
            .map_err(|err| format!("invalid guest agent URL: {err}"))?;
        url.query_pairs_mut()
            .append_pair("stream", stream)
            .append_pair("offset", &offset.to_string())
            .append_pair("limit", &limit.to_string());
        let response = self
            .http
            .get(url)
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .map_err(|err| format!("guest agent output request failed: {err}"))?;
        let response = ensure_success(response).await?;
        response
            .json::<AgentOutput>()
            .await
            .map_err(|err| format!("invalid guest agent output response: {err}"))
    }

    pub async fn cancel(&self, base: &str, id: &str) -> Result<(), String> {
        let response = self
            .http
            .post(format!("{base}/jobs/{id}/cancel"))
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .map_err(|err| format!("guest agent cancel failed: {err}"))?;
        ensure_success(response).await?;
        Ok(())
    }

    pub async fn fetch_all_output(
        &self,
        base: &str,
        id: &str,
        stream: &str,
        cap: u64,
    ) -> Result<(Vec<u8>, bool), String> {
        let mut output = Vec::new();
        let mut offset = 0u64;
        while (output.len() as u64) < cap {
            let chunk = self
                .job_output(base, id, stream, offset, OUTPUT_CHUNK)
                .await?;
            if chunk.text.is_empty() && !chunk.has_more {
                break;
            }
            output.extend_from_slice(chunk.text.as_bytes());
            if !chunk.has_more || chunk.next_offset <= offset {
                break;
            }
            offset = chunk.next_offset;
        }
        let truncated = output.len() as u64 > cap;
        if truncated {
            output.truncate(cap as usize);
        }
        Ok((output, truncated))
    }

    pub async fn upload(
        &self,
        vm: &ActiveVm,
        host: &Path,
        guest: &str,
        overwrite: bool,
        timeout: Duration,
    ) -> Result<u64, String> {
        let base = self
            .base_url(vm)
            .await
            .ok_or_else(|| "guest agent URL unavailable".to_string())?;
        let mut url = Url::parse(&format!("{base}/files/content"))
            .map_err(|err| format!("invalid guest agent URL: {err}"))?;
        url.query_pairs_mut()
            .append_pair("path", guest)
            .append_pair("overwrite", if overwrite { "true" } else { "false" })
            .append_pair("mkdir", "true");
        let file = tokio::fs::File::open(host)
            .await
            .map_err(|err| format!("cannot open host file '{}': {err}", host.display()))?;
        let size = file
            .metadata()
            .await
            .map(|m| m.len())
            .map_err(|err| format!("cannot stat host file '{}': {err}", host.display()))?;
        let body = reqwest::Body::wrap_stream(ReaderStream::new(file));
        let response = self
            .http
            .put(url)
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            .body(body)
            .timeout(timeout)
            .send()
            .await
            .map_err(|err| format!("guest agent upload failed: {err}"))?;
        let response = ensure_success(response).await?;
        let result = response
            .json::<UploadResponse>()
            .await
            .map_err(|err| format!("invalid guest agent upload response: {err}"))?;
        if result.size_bytes != 0 && result.size_bytes != size {
            return Err(format!(
                "guest agent upload size mismatch: host {size}, agent {}",
                result.size_bytes
            ));
        }
        Ok(size)
    }

    pub async fn file_exists(&self, vm: &ActiveVm, guest: &str) -> Result<bool, String> {
        let base = self
            .base_url(vm)
            .await
            .ok_or_else(|| "guest agent URL unavailable".to_string())?;
        let mut url = Url::parse(&format!("{base}/files/info"))
            .map_err(|err| format!("invalid guest agent URL: {err}"))?;
        url.query_pairs_mut().append_pair("path", guest);
        let response = self
            .http
            .get(url)
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(|err| format!("guest agent file info failed: {err}"))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(false);
        }
        if response.status().is_success() {
            Ok(true)
        } else {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            Err(format!(
                "guest agent HTTP {status}: {}",
                extract_error(&body)
            ))
        }
    }

    pub async fn download(
        &self,
        vm: &ActiveVm,
        guest: &str,
        host: &Path,
        timeout: Duration,
    ) -> Result<u64, String> {
        let base = self
            .base_url(vm)
            .await
            .ok_or_else(|| "guest agent URL unavailable".to_string())?;
        let mut url = Url::parse(&format!("{base}/files/content"))
            .map_err(|err| format!("invalid guest agent URL: {err}"))?;
        url.query_pairs_mut().append_pair("path", guest);
        let mut response = self
            .http
            .get(url)
            .timeout(timeout)
            .send()
            .await
            .map_err(|err| format!("guest agent download failed: {err}"))?;
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            return Err(format!(
                "guest agent HTTP {status}: {}",
                extract_error(&body)
            ));
        }
        let mut file = tokio::fs::File::create(host)
            .await
            .map_err(|err| format!("cannot create host file '{}': {err}", host.display()))?;
        let mut written = 0u64;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|err| format!("guest agent download stream failed: {err}"))?
        {
            file.write_all(&chunk)
                .await
                .map_err(|err| format!("host download write failed: {err}"))?;
            written += chunk.len() as u64;
        }
        file.flush()
            .await
            .map_err(|err| format!("host download flush failed: {err}"))?;
        Ok(written)
    }
}

fn input_budget_ms(request: &AgentInputRequest) -> u64 {
    let duration = request.duration_ms.unwrap_or(0);
    let action = request.action.trim().to_ascii_lowercase();
    let budget = match action.as_str() {
        "key" => duration.saturating_mul(u64::from(request.repeat.unwrap_or(1))),
        "drag" | "hold_key" | "wait" => duration,
        _ => 0,
    };
    budget.min(300_000)
}

fn header_string(headers: &reqwest::header::HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

fn header_u32(headers: &reqwest::header::HeaderMap, name: &str) -> u32 {
    header_string(headers, name)
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
}

fn header_i32(headers: &reqwest::header::HeaderMap, name: &str) -> i32 {
    header_string(headers, name)
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
}

async fn ensure_success(response: reqwest::Response) -> Result<reqwest::Response, String> {
    if response.status().is_success() {
        return Ok(response);
    }
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    Err(format!(
        "guest agent HTTP {status}: {}",
        extract_error(&body)
    ))
}

fn extract_error(body: &str) -> String {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(body)
        && let Some(error) = value.get("error").and_then(|value| value.as_str())
    {
        return error.to_string();
    }
    let compact: String = body.chars().take(400).collect();
    if compact.is_empty() {
        "(empty response)".to_string()
    } else {
        compact
    }
}
