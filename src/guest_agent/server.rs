//! HTTP API for the self-contained guest agent.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, Request, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{SecondsFormat, Utc};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::process::Stdio;
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tokio_util::io::ReaderStream;
use uuid::Uuid;

use crate::desktop::{self, DesktopRequest};
use crate::input::{InputRequest, inject};
use crate::screen::{self, ScreenMeta, ScreenRequest};

const MAX_OUTPUT_BYTES: u64 = 64 * 1024 * 1024;
const SYNC_OUTPUT_LIMIT: u64 = 1024 * 1024;
const OUTPUT_DEFAULT_LIMIT: u64 = 64 * 1024;
const OUTPUT_MAX_LIMIT: u64 = 1024 * 1024;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone)]
struct AppState {
    jobs: Arc<Mutex<HashMap<String, Arc<Mutex<Job>>>>>,
    data_dir: PathBuf,
    started: Instant,
    last_screen: Arc<Mutex<Option<ScreenMeta>>>,
}

#[derive(Clone, Debug, Serialize)]
struct Job {
    id: String,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    finished_at: Option<String>,
    #[serde(skip)]
    stdout: Vec<u8>,
    #[serde(skip)]
    stderr: Vec<u8>,
    #[serde(skip)]
    pid: Option<u32>,
    #[serde(skip)]
    cancelled: bool,
}

#[derive(Clone, Debug, Deserialize)]
struct CommandRequest {
    #[serde(default)]
    mode: Option<String>,
    executable: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    timeout_sec: Option<u64>,
    #[serde(default)]
    env: Option<HashMap<String, String>>,
}

#[derive(Clone, Debug, Deserialize)]
struct FileQuery {
    path: String,
    #[serde(default)]
    overwrite: Option<bool>,
    #[serde(default)]
    mkdir: Option<bool>,
}

#[derive(Clone, Debug, Deserialize)]
struct OutputQuery {
    #[serde(default)]
    stream: Option<String>,
    #[serde(default)]
    offset: Option<u64>,
    #[serde(default)]
    limit: Option<u64>,
}

#[derive(Clone, Debug, Deserialize)]
struct ScreenQuery {
    #[serde(default)]
    format: Option<String>,
    #[serde(default)]
    quality: Option<u8>,
}

pub fn run(listen: &str, data_dir: PathBuf) -> Result<(), String> {
    std::fs::create_dir_all(&data_dir)
        .map_err(|err| format!("create data dir '{}': {err}", data_dir.display()))?;
    let state = AppState {
        jobs: Arc::new(Mutex::new(HashMap::new())),
        data_dir,
        started: Instant::now(),
        last_screen: Arc::new(Mutex::new(None)),
    };
    let app = Router::new()
        .route("/health", get(health))
        .route("/status", get(status))
        .route("/commands", post(commands))
        .route("/jobs/{id}", get(job_get))
        .route("/jobs/{id}/output", get(job_output))
        .route("/jobs/{id}/cancel", post(job_cancel))
        .route("/files/info", get(file_info))
        .route("/files/content", get(file_download).put(file_upload))
        .route("/input", post(input))
        .route("/screenshot", get(screenshot))
        .route("/screen", get(screen_meta))
        .route("/desktop", post(desktop))
        .with_state(state);

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|err| format!("build tokio runtime: {err}"))?;
    runtime.block_on(async move {
        let listener = tokio::net::TcpListener::bind(listen)
            .await
            .map_err(|err| format!("listen on {listen}: {err}"))?;
        eprintln!("ntwork-guest-agent listening on {listen}");
        axum::serve(listener, app)
            .await
            .map_err(|err| format!("HTTP server: {err}"))
    })
}

async fn health(State(state): State<AppState>) -> Json<Value> {
    Json(json!({
        "status": "ok",
        "agent": "ntwork",
        "version": env!("CARGO_PKG_VERSION"),
        "auth": "none",
        "intended_use": "trusted-disposable-lab-vm",
        "input": true,
        "screenshot": true,
        "screen_meta": true,
        "desktop": true,
        "windows": true,
        "uia": true,
        "clipboard": true,
        "uptime_seconds": state.started.elapsed().as_secs(),
    }))
}

async fn status(State(state): State<AppState>) -> Json<Value> {
    let hostname = std::env::var("COMPUTERNAME").unwrap_or_default();
    Json(json!({
        "hostname": hostname,
        "os": "windows",
        "auth": "none",
        "intended_use": "trusted-disposable-lab-vm",
        "agent_started": state.started.elapsed().as_secs(),
        "data_dir": state.data_dir,
        "input": true,
        "screenshot": true,
        "screen_meta": true,
        "desktop": true,
        "windows": true,
        "uia": true,
        "clipboard": true,
    }))
}

async fn commands(State(state): State<AppState>, Json(request): Json<CommandRequest>) -> Response {
    let mode = request
        .mode
        .as_deref()
        .unwrap_or("async")
        .trim()
        .to_ascii_lowercase();
    if request.executable.trim().is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "executable is required");
    }
    if mode != "sync" && mode != "async" {
        return json_error(StatusCode::BAD_REQUEST, "mode must be sync or async");
    }
    let timeout = request.timeout_sec.unwrap_or(300).clamp(1, 86_400);
    let mut request = request;
    request.timeout_sec = Some(timeout);
    let (id, job) = match start_job(state.clone(), request).await {
        Ok(value) => value,
        Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, &err),
    };
    if mode == "async" {
        return (
            StatusCode::ACCEPTED,
            Json(json!({"job_id": id, "status": "queued"})),
        )
            .into_response();
    }

    let deadline = Instant::now() + Duration::from_secs(timeout + 10);
    loop {
        if job.lock().await.is_terminal() || Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let snapshot = job.lock().await.clone();
    let stdout =
        decode_output(&snapshot.stdout[..snapshot.stdout.len().min(SYNC_OUTPUT_LIMIT as usize)]);
    let stderr =
        decode_output(&snapshot.stderr[..snapshot.stderr.len().min(SYNC_OUTPUT_LIMIT as usize)]);
    (
        StatusCode::OK,
        Json(json!({
            "job": snapshot,
            "stdout": stdout,
            "stderr": stderr,
            "stdout_truncated": snapshot.stdout.len() as u64 > SYNC_OUTPUT_LIMIT,
            "stderr_truncated": snapshot.stderr.len() as u64 > SYNC_OUTPUT_LIMIT,
        })),
    )
        .into_response()
}

impl Job {
    fn is_terminal(&self) -> bool {
        matches!(
            self.status.as_str(),
            "succeeded" | "failed" | "cancelled" | "interrupted"
        )
    }
}

async fn start_job(
    state: AppState,
    request: CommandRequest,
) -> Result<(String, Arc<Mutex<Job>>), String> {
    let id = Uuid::new_v4().simple().to_string();
    let job = Arc::new(Mutex::new(Job {
        id: id.clone(),
        status: "queued".to_string(),
        exit_code: None,
        error: None,
        reason: None,
        created_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        finished_at: None,
        stdout: Vec::new(),
        stderr: Vec::new(),
        pid: None,
        cancelled: false,
    }));
    state.jobs.lock().await.insert(id.clone(), job.clone());
    let task_job = job.clone();
    tokio::spawn(async move {
        run_job(state, request, task_job).await;
    });
    Ok((id, job))
}

async fn run_job(_state: AppState, request: CommandRequest, job: Arc<Mutex<Job>>) {
    let mut command = Command::new(&request.executable);
    command
        .args(&request.args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW);
    if let Some(cwd) = request.cwd.as_deref().filter(|cwd| !cwd.trim().is_empty()) {
        command.current_dir(cwd);
    }
    if let Some(env) = &request.env {
        command.envs(env);
    }
    let mut child: Child = match command.spawn() {
        Ok(child) => child,
        Err(err) => {
            let mut job = job.lock().await;
            job.status = "failed".to_string();
            job.error = Some(format!("spawn '{}': {err}", request.executable));
            job.finished_at = Some(Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true));
            return;
        }
    };
    let pid = child.id();
    {
        let mut job = job.lock().await;
        job.status = "running".to_string();
        job.pid = pid;
    }
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stdout_task = stdout.map(|stdout| spawn_reader(stdout, job.clone(), true));
    let stderr_task = stderr.map(|stderr| spawn_reader(stderr, job.clone(), false));
    let timeout = Duration::from_secs(request.timeout_sec.unwrap_or(300));
    let wait = tokio::time::timeout(timeout, child.wait()).await;
    let (exit_code, timed_out) = match wait {
        Ok(Ok(status)) => (status.code(), false),
        Ok(Err(err)) => {
            let mut job = job.lock().await;
            job.status = "failed".to_string();
            job.error = Some(format!("wait for process: {err}"));
            job.finished_at = Some(Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true));
            if let Some(task) = stdout_task {
                let _ = task.await;
            }
            if let Some(task) = stderr_task {
                let _ = task.await;
            }
            return;
        }
        Err(_) => {
            kill_process(pid).await;
            let _ = child.wait().await;
            (None, true)
        }
    };
    if let Some(task) = stdout_task {
        let _ = task.await;
    }
    if let Some(task) = stderr_task {
        let _ = task.await;
    }
    let mut job = job.lock().await;
    if job.cancelled {
        job.status = "cancelled".to_string();
    } else if timed_out {
        job.status = "failed".to_string();
        job.reason = Some("timeout".to_string());
    } else if exit_code == Some(0) {
        job.status = "succeeded".to_string();
    } else {
        job.status = "failed".to_string();
    }
    job.exit_code = exit_code;
    job.finished_at = Some(Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true));
}

fn spawn_reader<R>(
    mut reader: R,
    job: Arc<Mutex<Job>>,
    is_stdout: bool,
) -> tokio::task::JoinHandle<()>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            match tokio::io::AsyncReadExt::read(&mut reader, &mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(count) => {
                    let mut job = job.lock().await;
                    let output = if is_stdout {
                        &mut job.stdout
                    } else {
                        &mut job.stderr
                    };
                    let remaining = MAX_OUTPUT_BYTES.saturating_sub(output.len() as u64);
                    let take = (count as u64).min(remaining) as usize;
                    output.extend_from_slice(&buffer[..take]);
                }
            }
        }
    })
}

async fn kill_process(pid: Option<u32>) {
    let Some(pid) = pid else { return };
    let _ = Command::new("taskkill.exe")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .await;
}

async fn job_get(State(state): State<AppState>, AxumPath(id): AxumPath<String>) -> Response {
    match state.jobs.lock().await.get(&id) {
        Some(job) => Json(job.lock().await.clone()).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "job not found"),
    }
}

async fn job_output(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<OutputQuery>,
) -> Response {
    let Some(job) = state.jobs.lock().await.get(&id).cloned() else {
        return json_error(StatusCode::NOT_FOUND, "job not found");
    };
    let job = job.lock().await;
    let stream = query.stream.as_deref().unwrap_or("stdout");
    if stream != "stdout" && stream != "stderr" {
        return json_error(StatusCode::BAD_REQUEST, "stream must be stdout or stderr");
    }
    let bytes = if stream == "stdout" {
        &job.stdout
    } else {
        &job.stderr
    };
    let offset = query.offset.unwrap_or(0).min(bytes.len() as u64);
    let limit = query
        .limit
        .unwrap_or(OUTPUT_DEFAULT_LIMIT)
        .clamp(1, OUTPUT_MAX_LIMIT);
    let end = (offset + limit).min(bytes.len() as u64);
    let slice = &bytes[offset as usize..end as usize];
    Json(json!({
        "text": decode_output(slice),
        "next_offset": end,
        "has_more": end < bytes.len() as u64,
    }))
    .into_response()
}

async fn job_cancel(State(state): State<AppState>, AxumPath(id): AxumPath<String>) -> Response {
    let Some(job) = state.jobs.lock().await.get(&id).cloned() else {
        return json_error(StatusCode::NOT_FOUND, "job not found");
    };
    let pid = {
        let mut job = job.lock().await;
        if job.is_terminal() {
            return StatusCode::ACCEPTED.into_response();
        }
        job.cancelled = true;
        job.pid
    };
    kill_process(pid).await;
    StatusCode::ACCEPTED.into_response()
}

async fn file_info(Query(query): Query<FileQuery>) -> Response {
    let path = PathBuf::from(&query.path);
    match tokio::fs::metadata(&path).await {
        Ok(metadata) => Json(json!({
            "path": path,
            "is_directory": metadata.is_dir(),
            "size_bytes": metadata.len(),
            "modified_at": metadata.modified().ok().map(|t| chrono::DateTime::<Utc>::from(t).to_rfc3339()),
            "mode": if metadata.is_dir() { "directory" } else { "file" },
        }))
        .into_response(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            json_error(StatusCode::NOT_FOUND, "path not found")
        }
        Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}

async fn file_download(Query(query): Query<FileQuery>) -> Response {
    let path = PathBuf::from(&query.path);
    match tokio::fs::File::open(&path).await {
        Ok(file) => {
            let body = Body::from_stream(ReaderStream::new(file));
            match Response::builder()
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .body(body)
            {
                Ok(response) => response,
                Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            json_error(StatusCode::NOT_FOUND, "file not found")
        }
        Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}

async fn file_upload(
    State(state): State<AppState>,
    Query(query): Query<FileQuery>,
    request: Request,
) -> Response {
    let path = PathBuf::from(&query.path);
    if path.is_dir() {
        return json_error(StatusCode::BAD_REQUEST, "target is a directory");
    }
    let overwrite = query.overwrite.unwrap_or(false);
    if !overwrite && tokio::fs::try_exists(&path).await.unwrap_or(false) {
        return json_error(StatusCode::CONFLICT, "target already exists");
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    if query.mkdir.unwrap_or(false) {
        if let Err(err) = tokio::fs::create_dir_all(parent).await {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("create parent directory: {err}"),
            );
        }
    } else if !parent.as_os_str().is_empty()
        && !tokio::fs::try_exists(parent).await.unwrap_or(false)
    {
        return json_error(StatusCode::BAD_REQUEST, "parent directory does not exist");
    }
    let temp = state
        .data_dir
        .join(format!(".upload-{}", Uuid::new_v4().simple()));
    let result = async {
        let mut file = tokio::fs::File::create(&temp).await?;
        let mut hasher = Sha256::new();
        let mut size = 0u64;
        let mut stream = request.into_body().into_data_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|err| std::io::Error::other(err.to_string()))?;
            hasher.update(&chunk);
            file.write_all(&chunk).await?;
            size += chunk.len() as u64;
        }
        file.flush().await?;
        drop(file);
        if overwrite {
            let _ = tokio::fs::remove_file(&path).await;
        }
        tokio::fs::rename(&temp, &path).await?;
        let hash = hasher.finalize();
        let mut sha = String::with_capacity(hash.len() * 2);
        for byte in hash {
            sha.push_str(&format!("{byte:02x}"));
        }
        Ok::<(u64, String), std::io::Error>((size, sha))
    }
    .await;
    match result {
        Ok((size, sha256)) => (
            StatusCode::CREATED,
            Json(json!({"path": path, "size_bytes": size, "sha256": sha256})),
        )
            .into_response(),
        Err(err) => {
            let _ = tokio::fs::remove_file(&temp).await;
            json_error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string())
        }
    }
}

async fn screenshot(State(state): State<AppState>, Query(query): Query<ScreenQuery>) -> Response {
    let request = ScreenRequest {
        format: query.format,
        quality: query.quality,
    };
    match screen::capture(request).await {
        Ok((image, meta)) => {
            let mime = if meta.format == "jpeg" {
                "image/jpeg"
            } else {
                "image/png"
            };
            *state.last_screen.lock().await = Some(meta.clone());
            let response = Response::builder()
                .header(header::CONTENT_TYPE, mime)
                .header("x-ntwork-width", meta.width.to_string())
                .header("x-ntwork-height", meta.height.to_string())
                .header("x-ntwork-origin-x", meta.origin_x.to_string())
                .header("x-ntwork-origin-y", meta.origin_y.to_string())
                .header("x-ntwork-session", meta.session.to_string())
                .header("x-ntwork-dpi", meta.dpi.to_string())
                .header("x-ntwork-format", meta.format.clone())
                .header("x-ntwork-blank", meta.blank.to_string())
                .body(Body::from(image));
            match response {
                Ok(response) => response,
                Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
            }
        }
        Err(err) => json_error(StatusCode::CONFLICT, &err),
    }
}

async fn screen_meta(State(state): State<AppState>) -> Response {
    match state.last_screen.lock().await.clone() {
        Some(meta) => Json(meta).into_response(),
        None => json_error(
            StatusCode::NOT_FOUND,
            "no screen metadata yet; call GET /screenshot first",
        ),
    }
}

async fn desktop(Json(request): Json<DesktopRequest>) -> Response {
    if request.action.trim().is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "action is required");
    }
    match desktop::request(request).await {
        Ok(response) => Json(response).into_response(),
        Err(err) => json_error(StatusCode::CONFLICT, &err),
    }
}

async fn input(Json(request): Json<InputRequest>) -> Response {
    if request.action.trim().is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "action is required");
    }
    match inject(request).await {
        Ok(outcome) => Json(json!({
            "ok": true,
            "session": outcome.session,
            "message": outcome.message,
            "x": outcome.x,
            "y": outcome.y,
            "width": outcome.width,
            "height": outcome.height,
        }))
        .into_response(),
        Err(err) => json_error(StatusCode::CONFLICT, &err),
    }
}

fn decode_output(bytes: &[u8]) -> String {
    if let Ok(text) = std::str::from_utf8(bytes) {
        return text.to_string();
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Globalization::{CP_ACP, MultiByteToWideChar};
        let size = unsafe {
            MultiByteToWideChar(
                CP_ACP,
                0,
                bytes.as_ptr(),
                bytes.len() as i32,
                std::ptr::null_mut(),
                0,
            )
        };
        if size > 0 {
            let mut wide = vec![0u16; size as usize];
            let written = unsafe {
                MultiByteToWideChar(
                    CP_ACP,
                    0,
                    bytes.as_ptr(),
                    bytes.len() as i32,
                    wide.as_mut_ptr(),
                    size,
                )
            };
            if written > 0 {
                return String::from_utf16_lossy(&wide[..written as usize]);
            }
        }
    }
    String::from_utf8_lossy(bytes).to_string()
}

fn json_error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error": message}))).into_response()
}

// Keep unused imports part of the API surface honest during Windows-only builds.
#[allow(dead_code)]
fn _path_type_check(_: &Path) {}
