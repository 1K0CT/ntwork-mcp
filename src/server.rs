use std::path::{Path, PathBuf};
use std::sync::Arc;

use rmcp::{
    ServerHandler,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig},
    tool, tool_handler, tool_router,
};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::config::AppConfig;
use crate::error::VmError;
use crate::guest::agent::{AgentDesktopRequest, AgentInputRequest};
use crate::guest::{BackendChoice, CommandReport, GuestManager, GuestScreen};
use crate::kd::KernelDebugManager;
use crate::umd::UmdManager;
use crate::vm::{RestartMode, Screenshot, VmController};

#[derive(Clone)]
pub struct NtworkServer {
    controller: Arc<VmController>,
    guest: Arc<GuestManager>,
    umd: Arc<UmdManager>,
    kernel: Arc<KernelDebugManager>,
    #[allow(dead_code)] // read by the code generated from #[tool_handler]
    tool_router: ToolRouter<Self>,
}

impl NtworkServer {
    pub fn new(
        controller: Arc<VmController>,
        guest: Arc<GuestManager>,
        umd: Arc<UmdManager>,
        kernel: Arc<KernelDebugManager>,
    ) -> Self {
        Self {
            controller,
            guest,
            umd,
            kernel,
            tool_router: Self::tool_router(),
        }
    }
}

fn render(result: Result<String, VmError>) -> String {
    match result {
        Ok(message) => message,
        Err(err) => format!("ERROR: {err}"),
    }
}

fn screenshot_summary(shot: &Screenshot) -> String {
    let mut summary = format!(
        "Screenshot saved to {} ({} bytes, {}x{}). Source: {}.",
        shot.saved_path.display(),
        shot.source_bytes,
        if shot.width > 0 {
            shot.width.to_string()
        } else {
            "?".to_string()
        },
        if shot.height > 0 {
            shot.height.to_string()
        } else {
            "?".to_string()
        },
        shot.source,
    );
    if let Some(reason) = &shot.fallback_reason {
        summary.push_str(&format!(
            " Guest captureScreen was unavailable ({reason}); this image is the host-side \
             Workstation window fallback."
        ));
    }
    summary
}

fn image_block(shot: &Screenshot) -> ContentBlock {
    use base64::Engine as _;
    let encoded = base64::engine::general_purpose::STANDARD.encode(&shot.image);
    ContentBlock::image(encoded, shot.mime_type)
}

fn image_content(image: &[u8], mime_type: &str) -> ContentBlock {
    use base64::Engine as _;
    let encoded = base64::engine::general_purpose::STANDARD.encode(image);
    ContentBlock::image(encoded, mime_type)
}

fn input_request(args: GuestInputArgs) -> AgentInputRequest {
    AgentInputRequest {
        action: args.action.trim().to_ascii_lowercase(),
        x: args.x,
        y: args.y,
        button: args.button,
        delta: args.delta,
        key: args.key,
        text: args.text,
        clicks: args.clicks,
        to_x: args.to_x,
        to_y: args.to_y,
        duration_ms: args.duration_ms,
        repeat: args.repeat,
        direction: args.direction,
        amount: args.amount,
    }
}

fn guest_observe_path(
    vm_name: &str,
    requested: Option<&str>,
    image_format: &str,
) -> Result<PathBuf, String> {
    let image_format = if image_format.eq_ignore_ascii_case("png") {
        "png"
    } else {
        "jpeg"
    };
    if let Some(requested) = requested.map(str::trim).filter(|path| !path.is_empty()) {
        let path = PathBuf::from(requested);
        let extension = path
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let valid = if image_format == "png" {
            extension == "png"
        } else {
            extension == "jpg" || extension == "jpeg"
        };
        if !valid {
            return Err(format!(
                "Screenshot output path '{}' must end in {} for format={image_format}.",
                path.display(),
                if image_format == "png" {
                    ".png"
                } else {
                    ".jpg or .jpeg"
                }
            ));
        }
        return Ok(path);
    }
    let safe_name: String = vm_name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '-' || character == '_' {
                character
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    Ok(std::env::temp_dir()
        .join("ntwork-mcp")
        .join("screenshots")
        .join(format!(
            "{safe_name}-observe-{stamp}.{}",
            if image_format == "png" { "png" } else { "jpg" }
        )))
}

fn guest_screen_summary(screen: &GuestScreen, path: &Path) -> String {
    let meta = &screen.meta;
    let foreground = if meta.window_title.trim().is_empty() {
        "(no foreground window)".to_string()
    } else {
        format!(
            "{} [{}] (pid {}, {})",
            meta.window_title,
            if meta.window_class.is_empty() {
                "window"
            } else {
                &meta.window_class
            },
            meta.process_id,
            if meta.process_name.is_empty() {
                "unknown process"
            } else {
                &meta.process_name
            }
        )
    };
    let mut summary = format!(
        "Guest screenshot saved to {} ({} bytes, {}x{}, dpi {}, format {}, capture {} ms). \
         Source: ntwork guest agent, interactive session {}. Foreground: {}. Cursor: ({}, {}).",
        path.display(),
        meta.bytes,
        meta.width,
        meta.height,
        meta.dpi,
        meta.format,
        meta.capture_ms,
        meta.session,
        foreground,
        meta.cursor_x,
        meta.cursor_y
    );
    if meta.blank {
        summary.push_str(
            " WARNING: the captured frame is entirely black; the guest may be locked, on a \
             secure desktop, or between display modes.",
        );
    }
    summary
}

fn encode_guest_preview(
    image: Vec<u8>,
    max_width: u32,
    fallback_mime: &'static str,
) -> (Vec<u8>, &'static str, u32, u32) {
    let processed = (|| {
        let image = image::load_from_memory(&image).ok()?;
        let image = if image.width() > max_width {
            image.resize(max_width, u32::MAX, image::imageops::FilterType::Lanczos3)
        } else {
            image
        };
        let rgb = image.to_rgb8();
        let (width, height) = rgb.dimensions();
        let mut jpeg = Vec::new();
        let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 82);
        encoder.encode_image(&rgb).ok()?;
        Some((jpeg, "image/jpeg", width, height))
    })();
    processed.unwrap_or((image, fallback_mime, 0, 0))
}

async fn guest_observe_content(
    screen: GuestScreen,
    output_path: Option<&str>,
    max_width: Option<u32>,
) -> Result<Vec<ContentBlock>, String> {
    let path = guest_observe_path(&screen.vm_name, output_path, &screen.meta.format)?;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|err| format!("create screenshot directory '{}': {err}", parent.display()))?;
    }
    tokio::fs::write(&path, &screen.image)
        .await
        .map_err(|err| format!("write screenshot '{}': {err}", path.display()))?;
    let mut summary = guest_screen_summary(&screen, &path);
    let width_limit = max_width.unwrap_or(1280).clamp(320, 4096);
    let fallback_mime = if screen.meta.format.eq_ignore_ascii_case("png") {
        "image/png"
    } else {
        "image/jpeg"
    };
    let image = screen.image;
    let (preview, mime_type, width, height) = tokio::task::spawn_blocking(move || {
        encode_guest_preview(image, width_limit, fallback_mime)
    })
    .await
    .map_err(|err| format!("screenshot encoding task failed: {err}"))?;
    summary.push_str(&format!(
        " Inline preview: {}x{} {}.",
        width, height, mime_type
    ));
    let mut blocks = vec![ContentBlock::text(summary)];
    if mime_type == "image/jpeg" {
        blocks.push(ContentBlock::text(
            "The inline image is a downscaled JPEG preview.",
        ));
    }
    blocks.push(image_content(&preview, mime_type));
    Ok(blocks)
}

/// A boot warning deserves an automatic screenshot: the LLM should see
/// Startup Repair/BSOD instead of guessing.
fn warrants_auto_screenshot(message: &str) -> bool {
    message.contains("WARNING: VMware Tools is not running")
        || message.contains("WARNING: could not determine VMware Tools state")
        || message.contains("SUSPECTED BOOT ANOMALY")
}

impl NtworkServer {
    /// Convert a power-operation result into MCP content, attaching an
    /// automatic guest screenshot when the boot health check warned.
    async fn power_result(&self, result: Result<String, VmError>) -> CallToolResult {
        match result {
            Ok(message) => {
                let mut blocks = vec![ContentBlock::text(message.clone())];
                if warrants_auto_screenshot(&message) {
                    match self.controller.capture_screenshot(None, Some(1280)).await {
                        Ok(shot) => {
                            blocks.push(ContentBlock::text(format!(
                                "Automatic screenshot after the boot warning: {}",
                                screenshot_summary(&shot)
                            )));
                            if shot.mime_type == "image/jpeg" {
                                blocks.push(ContentBlock::text(
                                    "The inline image is a downscaled JPEG preview.",
                                ));
                            }
                            blocks.push(image_block(&shot));
                        }
                        Err(err) => blocks.push(ContentBlock::text(format!(
                            "Automatic screenshot failed: {err}. Check GuestUsername/VmPassword, \
                             then call vm_screenshot manually."
                        ))),
                    }
                }
                CallToolResult::success(blocks)
            }
            Err(err) => CallToolResult::error(vec![ContentBlock::text(format!("ERROR: {err}"))]),
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SelectVmArgs {
    #[schemars(description = "Name of a VM configured under Vm:Instances (case-insensitive).")]
    pub name: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SetTargetArgs {
    #[schemars(
        description = "Absolute path to the target .vmx file. The file must exist. %VAR% \
                       environment references are expanded."
    )]
    pub vmx_path: String,
    #[schemars(
        description = "Optional display name. Defaults to the configured name or file stem."
    )]
    pub name: Option<String>,
    #[schemars(
        description = "VM encryption password (vmrun -vp). Omit for unencrypted VMs or to inherit \
                       a configured instance's value."
    )]
    pub vm_password: Option<String>,
    #[schemars(description = "Guest OS username. Omit to inherit from a configured instance.")]
    pub guest_username: Option<String>,
    #[schemars(description = "Guest OS password. Omit to inherit from a configured instance.")]
    pub guest_password: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct VmStartArgs {
    #[schemars(
        description = "Force headless (nogui) when true, or the Workstation GUI when false. Omit \
                       to auto-select: GUI by default so the VM keeps its VMware Workstation tab. \
                       Use headless=true only for intentional background automation."
    )]
    pub headless: Option<bool>,
    #[schemars(
        description = "Seconds to wait for VMware Tools to report 'running' after boot (default: \
                       the VM's ToolsWaitSeconds, normally 60; 0 disables). If Tools is still not \
                       running, the result warns about Startup Repair/BSOD/stalled boot and tells \
                       you to call vm_screenshot."
    )]
    pub wait_for_tools_seconds: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct VmStopArgs {
    #[schemars(
        description = "true = immediate power off; false/omitted = graceful guest shutdown."
    )]
    pub hard: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct VmRestartArgs {
    #[schemars(
        description = "\"soft\" (default) asks the guest OS to reboot; \"hard\" resets the VM \
                       immediately (may lose unsaved guest data)."
    )]
    pub mode: Option<String>,
    #[schemars(
        description = "Seconds to wait for VMware Tools to come back after the reboot (0 \
                       disables). A warning after the wait indicates a failed boot."
    )]
    pub wait_for_tools_seconds: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SnapshotListArgs {
    #[schemars(description = "Include VMware's showTree output (snapshot hierarchy).")]
    pub show_tree: Option<bool>,
    #[schemars(
        description = "When true and the VM is running, query the guest Windows build and match \
                       it against snapshot names (for example 26100.9974). This is a heuristic: \
                       vmrun does not expose a current-snapshot marker."
    )]
    pub detect_current: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SnapshotCreateArgs {
    #[schemars(description = "Snapshot name (trimmed; must be unique on the VM).")]
    pub name: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SnapshotRestoreArgs {
    #[schemars(description = "Exact snapshot name.")]
    pub name: String,
    #[schemars(
        description = "When true (default), start the VM if the restored snapshot is powered off. \
                       When false, leave it off."
    )]
    pub auto_start: Option<bool>,
    #[schemars(
        description = "Seconds to wait for VMware Tools after restoring/auto-starting (0 \
                       disables)."
    )]
    pub wait_for_tools_seconds: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GuestRunCommandArgs {
    #[schemars(
        description = "Command text executed by cmd.exe in the guest. Multi-line commands and \
                       cmd syntax are supported."
    )]
    pub command: String,
    #[schemars(description = "Optional absolute guest working directory (for example C:\\work).")]
    pub cwd: Option<String>,
    #[schemars(
        description = "Command timeout in seconds (default: the VM's GuestCommandSeconds, \
                       normally 120; maximum 86400)."
    )]
    pub timeout_seconds: Option<u64>,
    #[schemars(
        description = "\"sync\" (default) waits for completion and returns stdout/stderr and the \
                       exit code. \"async\" returns a job id immediately; poll it with guest_job. \
                       Agent jobs may run concurrently (up to 4); VIX jobs execute one at a time \
                       and queue."
    )]
    pub mode: Option<String>,
    #[schemars(
        description = "Execution channel: \"auto\" (default) uses the in-guest HTTP agent when \
                       reachable and falls back to VIX; \"agent\" requires the agent (commands \
                       usually run as SYSTEM/service identity); \"vix\" forces native VIX \
                       (commands run as GuestUsername). The selected identity is shown in the \
                       result."
    )]
    pub backend: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GuestJobArgs {
    #[schemars(description = "One of: status, output, wait, cancel, list.")]
    pub action: String,
    #[schemars(description = "Job id returned by guest_run_command mode=async or sync.")]
    pub job_id: Option<String>,
    #[schemars(description = "Output stream for action=output: stdout (default) or stderr.")]
    pub stream: Option<String>,
    #[schemars(description = "Byte offset for action=output (default 0).")]
    pub offset: Option<u64>,
    #[schemars(
        description = "Maximum bytes to return for action=output (default 65536, max 1 MiB)."
    )]
    pub limit: Option<u64>,
    #[schemars(description = "Seconds to wait for action=wait (default 120).")]
    pub timeout_seconds: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GuestTransferArgs {
    #[schemars(description = "Host file path (absolute or %VAR%-expanded).")]
    pub host_path: String,
    #[schemars(description = "Guest absolute Windows path (for example C:\\Tools\\agent.exe).")]
    pub guest_path: String,
    #[schemars(description = "Replace an existing target. Default true.")]
    pub overwrite: Option<bool>,
    #[schemars(description = "Transfer timeout in seconds (default: GuestFileTransferSeconds).")]
    pub timeout_seconds: Option<u64>,
    #[schemars(
        description = "Transfer channel: auto (default), agent (service/SYSTEM identity), or vix \
                       (GuestUsername identity). The selected identity is reported."
    )]
    pub backend: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GuestAgentArgs {
    #[schemars(
        description = "Agent action: status (inspect the configured agent) or ensure (deploy and \
                       start the self-contained ntwork guest agent over VIX; requires administrator \
                       rights in the guest)."
    )]
    pub action: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GuestInputArgs {
    #[schemars(
        description = "Input action: move, click, double_click, triple_click, right_click, \
                       middle_click, mouse_down, mouse_up, drag, wheel, scroll, key, hold_key, \
                       text, wait, or cursor_position."
    )]
    pub action: String,
    #[schemars(description = "Guest primary-screen X coordinate in pixels for mouse actions.")]
    pub x: Option<i32>,
    #[schemars(description = "Guest primary-screen Y coordinate in pixels for mouse actions.")]
    pub y: Option<i32>,
    #[schemars(
        description = "Mouse button for click, mouse_down/up, or drag: left (default), right, or \
                       middle."
    )]
    pub button: Option<String>,
    #[schemars(description = "Wheel delta for action=wheel (default 120; positive is up).")]
    pub delta: Option<i32>,
    #[schemars(
        description = "Key or chord for action=key or hold_key, for example enter, tab, f4, \
                       ctrl+a."
    )]
    pub key: Option<String>,
    #[schemars(description = "Unicode text for action=text.")]
    pub text: Option<String>,
    #[schemars(description = "Click count for click (1-3, default 1).")]
    pub clicks: Option<u32>,
    #[schemars(description = "Drag end X coordinate for action=drag.")]
    pub to_x: Option<i32>,
    #[schemars(description = "Drag end Y coordinate for action=drag.")]
    pub to_y: Option<i32>,
    #[schemars(
        description = "Duration in milliseconds: drag (default 300), hold_key (default 500), \
                       wait (default 1000), or delay between key repeats."
    )]
    pub duration_ms: Option<u64>,
    #[schemars(description = "Key repeat count for action=key (1-100, default 1).")]
    pub repeat: Option<u32>,
    #[schemars(description = "Scroll direction for action=scroll: up, down, left, or right.")]
    pub direction: Option<String>,
    #[schemars(description = "Scroll amount for action=scroll (wheel notches, default 3).")]
    pub amount: Option<i32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GuestObserveArgs {
    #[schemars(
        description = "Optional host path for the full-resolution image. The extension must match \
                       the format (default .jpg, or .png when format=png). Defaults to \
                       %TEMP%\\ntwork-mcp\\screenshots\\<vm>-observe-<timestamp>.<ext>."
    )]
    pub output_path: Option<String>,
    #[schemars(
        description = "Capture format: jpeg (default; much faster for GUI loops) or png \
                       (lossless, larger and slower)."
    )]
    pub format: Option<String>,
    #[schemars(
        description = "Maximum inline JPEG preview width (320-4096, default 1280). The saved \
                       image keeps full resolution."
    )]
    pub max_width: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GuestActArgs {
    #[schemars(description = "Ordered input actions to execute; stops at the first failure.")]
    pub actions: Vec<GuestInputArgs>,
    #[schemars(
        description = "Capture a final screenshot and return it inline (default true). Set false \
                       for a text-only action confirmation."
    )]
    pub observe: Option<bool>,
    #[schemars(description = "Capture format for the final observation: jpeg (default) or png.")]
    pub format: Option<String>,
    #[schemars(description = "Optional host path for the final image (extension must match).")]
    pub output_path: Option<String>,
    #[schemars(description = "Maximum inline JPEG preview width (320-4096, default 1280).")]
    pub max_width: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GuestUiaArgs {
    #[schemars(
        description = "UIA action: tree, invoke, set_value, focus, select, expand, collapse, \
                       toggle, or scroll_into_view."
    )]
    pub action: String,
    #[schemars(
        description = "UIA tree root for action=tree (or when element has no root prefix): \
                       foreground (default), desktop, or hwnd."
    )]
    pub root: Option<String>,
    #[schemars(description = "Optional top-level window handle for the UIA tree root.")]
    pub hwnd: Option<u64>,
    #[schemars(description = "Maximum UIA tree depth (0-24, default 10).")]
    pub max_depth: Option<u32>,
    #[schemars(description = "Maximum UIA tree nodes (1-400, default 150).")]
    pub max_nodes: Option<u32>,
    #[schemars(description = "Element id returned by action=tree, for example \
                       foreground|root/0/2. Re-observe if the UI changed.")]
    pub element: Option<String>,
    #[schemars(description = "Value for action=set_value.")]
    pub value: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GuestWindowArgs {
    #[schemars(
        description = "Window action: list, focus, move, resize, minimize, maximize, or restore."
    )]
    pub action: String,
    #[schemars(description = "Window handle (hwnd) from action=list.")]
    pub hwnd: Option<u64>,
    #[schemars(description = "X coordinate for action=move.")]
    pub x: Option<i32>,
    #[schemars(description = "Y coordinate for action=move.")]
    pub y: Option<i32>,
    #[schemars(description = "Client width in pixels for action=resize.")]
    pub width: Option<i32>,
    #[schemars(description = "Client height in pixels for action=resize.")]
    pub height: Option<i32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GuestClipboardArgs {
    #[schemars(description = "Clipboard action: get, set, or clear.")]
    pub action: String,
    #[schemars(description = "Unicode text for action=set.")]
    pub text: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ScreenshotArgs {
    #[schemars(
        description = "Optional host path for the raw PNG (must end in .png). Defaults to \
                       %TEMP%\\ntwork-mcp\\screenshots\\<vm>-<timestamp>.png."
    )]
    pub output_path: Option<String>,
    #[schemars(
        description = "Downscale width for the image returned to the model (320-4096, default \
                       1280). The full-resolution PNG is always saved to disk."
    )]
    pub max_width: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct UmdStatusArgs {
    #[schemars(
        description = "Architecture to inspect: \"x64\" (x64dbg.exe, port 9094, default), \
                       \"x86\" (x32dbg.exe, port 9095), or \"all\"."
    )]
    pub arch: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct UmdEnsureArgs {
    #[schemars(
        description = "Architecture to prepare: \"x64\" (default) or \"x86\". The debugger is \
                       installed/launched only in the active VM."
    )]
    pub arch: Option<String>,
    #[schemars(
        description = "Optional launch-mode override for this call: \"auto\" (interactive VIX, \
                       then detached SYSTEM through WMI), \"interactive\", or \"system\". Omit to \
                       use UserModeDebug:LaunchMode."
    )]
    pub launch_mode: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct UmdListToolsArgs {
    #[schemars(description = "Debugger architecture: \"x64\" (default) or \"x86\".")]
    pub arch: Option<String>,
    #[schemars(
        description = "Optional tool name. When set, return that tool's full inputSchema instead \
                       of the list."
    )]
    pub tool: Option<String>,
    #[schemars(
        description = "Run the dependency chain automatically when no verified session exists. \
                       Default true."
    )]
    pub auto_ensure: Option<bool>,
    #[schemars(description = "HTTP request timeout in seconds (default 60, clamped 5-600).")]
    pub timeout_seconds: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct UmdCallArgs {
    #[schemars(
        description = "Exact x64dbg-mcp tool name (CamelCase), for example GetDebugState, \
                       LoadBinary, AttachProcess, SetBreakpoint, ReadMemory, or \
                       ExecuteDebuggerCommand. Use umd_list_tools to discover names."
    )]
    pub tool: String,
    #[schemars(
        description = "Tool arguments as a JSON object matching the tool's inputSchema. Omit for \
                       tools that take no arguments."
    )]
    #[serde(default)]
    pub arguments: serde_json::Value,
    #[schemars(description = "Debugger architecture: \"x64\" (default) or \"x86\".")]
    pub arch: Option<String>,
    #[schemars(
        description = "Run the dependency chain automatically when no verified session exists. \
                       Default true."
    )]
    pub auto_ensure: Option<bool>,
    #[schemars(
        description = "HTTP request timeout in seconds (default 60, clamped 5-600). Use a larger \
                       value for WaitForPause/WaitForEvent and long traces."
    )]
    pub timeout_seconds: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct KdControlArgs {
    #[schemars(
        description = "Execution control: \"break\" (halt a running target), \"continue\" (resume \
                       a halted target), \"step_into\", or \"step_over\"."
    )]
    pub action: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct KdExecuteArgs {
    #[schemars(
        description = "WinDbg command to execute while the target is halted, for example \
                       \"vertarget\", \"k\", \"r\", \"lm\", \"!process 0 0\", \"!handle\", \
                       \".reload /f\", or \"dx @$curprocess\". Execution-control commands (g, t, \
                       p, gu, q, .detach, .restart) are blocked; use kd_control/kd_disconnect."
    )]
    pub command: String,
    #[schemars(description = "Command timeout in seconds (default from KernelDebug config).")]
    pub timeout_seconds: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct KdWaitEventArgs {
    #[schemars(
        description = "Seconds to wait for a real debugger event. A timeout does NOT interrupt \
                       the kernel; the target keeps running. Default 10, max 600."
    )]
    pub timeout_seconds: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct KdBreakpointArgs {
    #[schemars(
        description = "Breakpoint action: \"set\", \"list\", \"delete\", \"enable\", or \
                       \"disable\"."
    )]
    pub action: String,
    #[schemars(
        description = "Breakpoint target for action=set: an x64dbg/WinDbg symbol or address \
                       expression, for example \"nt!NtCreateFile\" or \"0xfffff80012345678\"."
    )]
    pub target: Option<String>,
    #[schemars(description = "Optional WinDbg command to run when the breakpoint is hit.")]
    pub command: Option<String>,
    #[schemars(description = "Delete the breakpoint after its first hit.")]
    pub one_shot: Option<bool>,
    #[schemars(description = "Breakpoint id for delete/enable/disable.")]
    pub id: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SnapshotDeleteArgs {
    #[schemars(description = "Exact snapshot name.")]
    pub name: String,
    #[schemars(
        description = "Also delete child snapshots (vmrun andDeleteChildren). Default false."
    )]
    pub delete_children: Option<bool>,
}

#[tool_router]
impl NtworkServer {
    #[tool(
        name = "get_system_state",
        annotations(read_only_hint = true),
        description = "Full state overview: active VM, power state, VMware Tools, per-VM \
                       resources (KDNET/guest port/snapshot policy/timeouts), configured VMs, and \
                       guest-agent state. Always safe to call. Use it whenever the current state is \
                       unclear."
    )]
    async fn get_system_state(&self) -> String {
        let mut text = self.controller.system_state_text().await;
        let active_jobs = self.guest.active_job_count().await;
        let guest_user = self
            .controller
            .active_vm()
            .await
            .map(|vm| vm.guest_username)
            .filter(|user| !user.is_empty())
            .unwrap_or_else(|| "(not configured)".to_string());
        text.push_str(&format!(
            "\nGuest execution: backend=auto. The self-contained ntwork guest agent is preferred \
             when reachable (usually nt authority\\system; commands/files/screenshots/desktop input); an \
             external slavecomputer-style agent is API-compatible. Native VIX is the fallback and \
             runs as the guest user {guest_user}. Active guest jobs: {active_jobs}. Use \
             guest_agent action=status|ensure to inspect or provision the self-contained agent; \
             guest_observe captures the interactive desktop quickly, guest_input drives it, and \
             guest_act batches actions with an optional final observation. guest_uia inspects or \
             acts on UI Automation elements, guest_window manages existing top-level windows, and \
             guest_clipboard reads/writes clipboard text."
        ));
        text.push_str(
            "\nUser-mode debugging: optional x64dbg + x64dbg-mcp forwarding. Call umd_status to \
             inspect the active VM's 9094/9095 listeners and deployed debuggers; umd_ensure \
             satisfies the dependency chain; umd_list_tools/umd_call forward to the selected VM.",
        );
        text.push_str(&format!("\n\n{}", self.kernel.status_text().await));
        text
    }

    #[tool(
        name = "guest_run_command",
        description = "Execute a command in the active guest through the selected backend \
                       (in-guest HTTP agent or native VIX). Captures stdout, stderr, and the exit \
                       code. mode=sync (default) waits for completion; mode=async returns a job id \
                       for guest_job polling. Agent jobs can run concurrently (up to 4); VIX \
                       jobs execute one at a time and queue. Requires a running VM, VMware Tools \
                       running, and guest credentials; empty guest passwords work only when the \
                       guest policy allows them. Long output is retained on the host and can be \
                       paged with guest_job action=output."
    )]
    async fn guest_run_command(&self, Parameters(args): Parameters<GuestRunCommandArgs>) -> String {
        if let Some(reason) = self.kernel.frozen_reason().await {
            return format!("ERROR: {reason}");
        }
        let mode = args.mode.as_deref().unwrap_or("sync").to_ascii_lowercase();
        let backend = match parse_backend(args.backend.as_deref()) {
            Ok(backend) => backend,
            Err(err) => return err,
        };
        match mode.as_str() {
            "async" => match self
                .guest
                .run_async(
                    &args.command,
                    args.cwd.as_deref(),
                    args.timeout_seconds,
                    backend,
                )
                .await
            {
                Ok(job) => format!(
                    "Guest command submitted: job {} (status: {}).\nUse guest_job \
                     action=status|wait|output|cancel with job_id=\"{}\". Agent jobs may run \
                     concurrently (up to 4); VIX jobs execute one at a time and may queue.",
                    job.id,
                    job.status.as_str(),
                    job.id
                ),
                Err(err) => format!("ERROR: {err}"),
            },
            "sync" => match self
                .guest
                .run_sync(
                    &args.command,
                    args.cwd.as_deref(),
                    args.timeout_seconds,
                    backend,
                )
                .await
            {
                Ok(report) => format_guest_command_report(&report),
                Err(err) => format!("ERROR: {err}"),
            },
            other => format!(
                "ERROR: invalid mode '{other}'. Use mode=\"sync\" (wait for completion) or \
                 mode=\"async\" (return a job id)."
            ),
        }
    }

    #[tool(
        name = "guest_job",
        description = "Manage guest command jobs. action=status returns metadata; action=output \
                       pages stdout/stderr by byte offset; action=wait waits for a terminal state \
                       and returns the first 1 MiB of each stream; action=cancel requests \
                       cancellation (best effort: the guest process may need extra time to stop); \
                       action=list shows recent jobs. Jobs are kept while the MCP server runs."
    )]
    async fn guest_job(&self, Parameters(args): Parameters<GuestJobArgs>) -> String {
        let action = args.action.trim().to_ascii_lowercase();
        if action == "list" {
            let jobs = self.guest.job_list(50).await;
            if jobs.is_empty() {
                return "No guest jobs.".to_string();
            }
            let mut out = format!("Guest jobs ({}):\n", jobs.len());
            for job in jobs {
                out.push_str(&format!(
                    "  {}  [{}]  exit={}  vm={}  {}\n",
                    job.id,
                    job.status.as_str(),
                    job.exit_code
                        .map(|code| code.to_string())
                        .unwrap_or_else(|| "-".to_string()),
                    job.vm,
                    truncate_one_line(&job.command, 120)
                ));
            }
            return out.trim_end().to_string();
        }
        let Some(job_id) = args.job_id.as_deref().filter(|id| !id.trim().is_empty()) else {
            return format!("ERROR: job_id is required for action={action}.");
        };
        match action.as_str() {
            "status" => match self.guest.job_status(job_id).await {
                Ok(job) => job.status_text(),
                Err(err) => format!("ERROR: {err}"),
            },
            "output" => {
                let stream = args.stream.as_deref().unwrap_or("stdout");
                let offset = args.offset.unwrap_or(0);
                let limit = args.limit.unwrap_or(65536);
                match self.guest.job_output(job_id, stream, offset, limit).await {
                    Ok(output) => {
                        let mut text = format!(
                            "Job {job_id} {} (offset={}, next_offset={}, has_more={}):\n",
                            output.stream, output.offset, output.next_offset, output.has_more
                        );
                        if output.text.is_empty() {
                            text.push_str("(no output)");
                        } else {
                            text.push_str(&output.text);
                        }
                        if output.has_more {
                            text.push_str(&format!(
                                "\n\nUse offset={} to read more.",
                                output.next_offset
                            ));
                        }
                        text.trim_end().to_string()
                    }
                    Err(err) => format!("ERROR: {err}"),
                }
            }
            "wait" => {
                let timeout = args.timeout_seconds.unwrap_or(120).clamp(1, 86400);
                match self.guest.job_wait(job_id, timeout).await {
                    Ok(report) => format_guest_command_report(&report),
                    Err(err) => format!("ERROR: {err}"),
                }
            }
            "cancel" => match self.guest.job_cancel(job_id).await {
                Ok(job) => format!(
                    "{}\n\nCancellation requested. Check guest_job action=status for the terminal \
                     state; the guest process tree is killed best-effort.",
                    job.status_text()
                ),
                Err(err) => format!("ERROR: {err}"),
            },
            other => format!(
                "ERROR: unknown action '{other}'. Use status, output, wait, cancel, or list."
            ),
        }
    }

    #[tool(
        name = "guest_transfer_to_vm",
        description = "Copy a host file into the active guest via VMware VIX copyFile. The guest \
                       parent directory is created when possible. overwrite defaults to true. \
                       Requires a running VM, VMware Tools running, and guest credentials; large \
                       files are limited by the VIX copy speed (the call is timeout-bounded)."
    )]
    async fn guest_transfer_to_vm(
        &self,
        Parameters(args): Parameters<GuestTransferArgs>,
    ) -> String {
        if let Some(reason) = self.kernel.frozen_reason().await {
            return format!("ERROR: {reason}");
        }
        let backend = match parse_backend(args.backend.as_deref()) {
            Ok(backend) => backend,
            Err(err) => return err,
        };
        match self
            .guest
            .transfer_to_guest(
                &args.host_path,
                &args.guest_path,
                args.overwrite.unwrap_or(true),
                args.timeout_seconds,
                backend,
            )
            .await
        {
            Ok(message) => message,
            Err(err) => format!("ERROR: {err}"),
        }
    }

    #[tool(
        name = "guest_transfer_from_vm",
        description = "Copy a guest file to the host via VMware VIX. The host parent directory is \
                       created; the download is written to a temporary file and committed only on \
                       success. overwrite defaults to true. Requires a running VM, VMware Tools \
                       running, and guest credentials."
    )]
    async fn guest_transfer_from_vm(
        &self,
        Parameters(args): Parameters<GuestTransferArgs>,
    ) -> String {
        if let Some(reason) = self.kernel.frozen_reason().await {
            return format!("ERROR: {reason}");
        }
        let backend = match parse_backend(args.backend.as_deref()) {
            Ok(backend) => backend,
            Err(err) => return err,
        };
        match self
            .guest
            .transfer_from_guest(
                &args.guest_path,
                &args.host_path,
                args.overwrite.unwrap_or(true),
                args.timeout_seconds,
                backend,
            )
            .await
        {
            Ok(message) => message,
            Err(err) => format!("ERROR: {err}"),
        }
    }

    #[tool(
        name = "vm_list",
        annotations(read_only_hint = true),
        description = "List every VM configured under Vm:Instances with its power state, active \
                       marker, guest account, agent port, KDNET port, headless default, and snapshot \
                       policy. Read-only. Use vm_select to switch target."
    )]
    async fn vm_list(&self) -> String {
        let mut out = self.controller.vm_list_text().await;
        out.push_str(&format!(
            "\nKernel debug: {}\n",
            self.kernel.status_line().await
        ));
        out.trim_end().to_string()
    }

    #[tool(
        name = "vm_select",
        description = "Select a configured VM by name as the active target. All subsequent VM and \
                       snapshot operations target it. Cached state is reset and the new VM's power \
                       state is queried."
    )]
    async fn vm_select(&self, Parameters(args): Parameters<SelectVmArgs>) -> String {
        self.kernel.disconnect_quiet().await;
        render(self.controller.select_vm(&args.name).await)
    }

    #[tool(
        name = "vm_set_target",
        description = "Switch to an arbitrary .vmx path that may not be in Vm:Instances. Validates \
                       that the file exists. Per-VM settings (credentials, guest agent settings, \
                       snapshot policy, timeouts) are inherited from a configured instance with the \
                       same \
                       path when available; explicit arguments override them. Prefer vm_select for \
                       configured VMs."
    )]
    async fn vm_set_target(&self, Parameters(args): Parameters<SetTargetArgs>) -> String {
        self.kernel.disconnect_quiet().await;
        render(
            self.controller
                .set_target(
                    &args.vmx_path,
                    args.name,
                    args.vm_password,
                    args.guest_username,
                    args.guest_password,
                )
                .await,
        )
    }

    #[tool(
        name = "vm_start",
        description = "Power on a VM that is off or suspended. Fails if it is already running or \
                       paused. By default, starts with the Workstation GUI when Workstation is \
                       running (preserves the VM tab); pass headless=true to force nogui. After \
                       starting, poll get_system_state until VMware Tools reports 'running'."
    )]
    async fn vm_start(&self, Parameters(args): Parameters<VmStartArgs>) -> CallToolResult {
        let result = self
            .controller
            .start(args.headless, args.wait_for_tools_seconds)
            .await;
        self.power_result(result).await
    }

    #[tool(
        name = "vm_stop",
        description = "Stop a running VM. hard=false/omitted requests a graceful guest shutdown; \
                       hard=true powers it off immediately. A soft shutdown that exceeds the VM's \
                       VmStopSeconds timeout returns an error — check get_system_state before \
                       retrying, then use hard=true if needed."
    )]
    async fn vm_stop(&self, Parameters(args): Parameters<VmStopArgs>) -> String {
        self.kernel.disconnect_quiet().await;
        render(self.controller.stop(args.hard.unwrap_or(false)).await)
    }

    #[tool(
        name = "vm_restart",
        description = "Restart a running VM using VMware reset. mode=\"soft\" (default) asks the \
                       guest OS to reboot; mode=\"hard\" resets immediately. The VM stays powered \
                       on. Not valid for off or suspended VMs (use vm_start); a paused VM requires \
                       mode=\"hard\" or vm_resume first."
    )]
    async fn vm_restart(&self, Parameters(args): Parameters<VmRestartArgs>) -> CallToolResult {
        let mode_text = args.mode.as_deref().unwrap_or("soft");
        let Some(mode) = RestartMode::parse(mode_text) else {
            return CallToolResult::error(vec![ContentBlock::text(format!(
                "ERROR: invalid restart mode '{mode_text}'. Use mode=\"soft\" (guest OS reboot) or \
                 mode=\"hard\" (immediate reset)."
            ))]);
        };
        self.kernel.disconnect_quiet().await;
        let result = self
            .controller
            .restart(mode, args.wait_for_tools_seconds)
            .await;
        self.power_result(result).await
    }

    #[tool(
        name = "vm_pause",
        description = "Pause (freeze) the entire VM: guest, VMware Tools, devices, and any debug \
                       session. Different from a kernel-debugger break. Use vm_resume to continue."
    )]
    async fn vm_pause(&self) -> String {
        render(self.controller.pause().await)
    }

    #[tool(
        name = "vm_resume",
        description = "Resume a paused VM. Fails when the VM is off or suspended (use vm_start for \
                       suspended VMs)."
    )]
    async fn vm_resume(&self) -> String {
        render(self.controller.resume().await)
    }

    #[tool(
        name = "vm_snapshot_list",
        annotations(read_only_hint = true),
        description = "List snapshots on the active VM. Set show_tree=true to include VMware's \
                       snapshot hierarchy output. Snapshot names are required exactly by restore \
                       and delete."
    )]
    async fn vm_snapshot_list(&self, Parameters(args): Parameters<SnapshotListArgs>) -> String {
        let show_tree = args.show_tree.unwrap_or(false);
        let active = self.controller.active_vm().await;
        let vm_name = active
            .as_ref()
            .map(|vm| vm.name.as_str())
            .unwrap_or("(no active VM)");
        match self.controller.list_snapshots(show_tree).await {
            Err(err) => format!("ERROR: {err}"),
            Ok(list) if list.names.is_empty() => {
                format!("No snapshots found on VM '{vm_name}'.")
            }
            Ok(list) => {
                let names = list.names.clone();
                let mut out = if show_tree {
                    format!(
                        "Snapshots ({}) on VM '{}' (tree):\n{}",
                        list.names.len(),
                        vm_name,
                        list.tree.unwrap_or_default()
                    )
                } else {
                    let mut out = format!("Snapshots ({}) on VM '{vm_name}':\n", list.names.len());
                    for snapshot in &list.names {
                        out.push_str(&format!("  - {snapshot}\n"));
                    }
                    if let Some(active) = &active
                        && !active.snapshot_policy.default_snapshot_name.is_empty()
                    {
                        out.push_str(&format!(
                            "\nKnown-good snapshot for this VM: \"{}\". Restore it with \
                             vm_snapshot_restore when the VM must return to a clean state.",
                            active.snapshot_policy.default_snapshot_name
                        ));
                    }
                    out.trim_end().to_string()
                };
                if args.detect_current.unwrap_or(false) {
                    out.push_str("\n\n");
                    match self
                        .guest
                        .run_sync("cmd /c ver", None, Some(30), BackendChoice::Auto)
                        .await
                    {
                        Ok(report) => {
                            if let Some(version) = extract_guest_version(&report.stdout) {
                                out.push_str(&format!(
                                    "Current guest Windows version: {version}.\n"
                                ));
                                if let Some(name) = matching_snapshot(&names, &version) {
                                    out.push_str(&format!(
                                        "Matching snapshot by version/name (heuristic): \"{name}\".\n"
                                    ));
                                } else {
                                    out.push_str(
                                        "No snapshot name matches the current guest build; the VM \
                                         may be on a newer/unsaved state or snapshots use \
                                         non-version names.\n",
                                    );
                                }
                                out.push_str(
                                    "vmrun does not expose a current-snapshot marker; this match \
                                     is inferred from the guest build and snapshot names.",
                                );
                            } else {
                                out.push_str(
                                    "Could not parse the guest Windows version from `cmd /c ver`.",
                                );
                            }
                        }
                        Err(err) => out.push_str(&format!(
                            "Current snapshot detection unavailable (VM must be running and Tools \
                             ready): {err}"
                        )),
                    }
                }
                out
            }
        }
    }

    #[tool(
        name = "vm_snapshot_create",
        description = "Create a named snapshot of the active VM. The VM may be running or off; a \
                       running snapshot includes the memory state. Creating a snapshot briefly \
                       pauses a running VM. Fails if the name already exists."
    )]
    async fn vm_snapshot_create(&self, Parameters(args): Parameters<SnapshotCreateArgs>) -> String {
        render(self.controller.create_snapshot(&args.name).await)
    }

    #[tool(
        name = "vm_snapshot_restore",
        description = "Restore a named snapshot. This rewinds disk and memory state and destroys \
                       all debug sessions. By default (auto_start=true) the VM is started when the \
                       restored snapshot is powered off; pass auto_start=false to leave it off."
    )]
    async fn vm_snapshot_restore(
        &self,
        Parameters(args): Parameters<SnapshotRestoreArgs>,
    ) -> CallToolResult {
        let auto_start = args.auto_start.unwrap_or(true);
        self.kernel.disconnect_quiet().await;
        let result = self
            .controller
            .restore_snapshot(&args.name, auto_start, args.wait_for_tools_seconds)
            .await;
        self.power_result(result).await
    }

    #[tool(
        name = "guest_agent",
        description = "Inspect or provision the self-contained ntwork guest agent. action=status                        reports whether the configured port serves the local agent, the external                        slavecomputer-style agent, or nothing. action=ensure uploads the local                        ntwork-guest-agent.exe over VIX, installs it as a SYSTEM scheduled task,                        opens the TCP port, and waits for /health. The guest user must be able to                        create a highest-privilege task. Stop any external agent on the same port                        before ensuring."
    )]
    async fn guest_agent(&self, Parameters(args): Parameters<GuestAgentArgs>) -> String {
        let action = args.action.trim().to_ascii_lowercase();
        match action.as_str() {
            "status" => render(self.guest.agent_status().await),
            "ensure" => {
                if let Some(reason) = self.kernel.frozen_reason().await {
                    return format!("ERROR: {reason}");
                }
                render(self.guest.ensure_local_agent().await)
            }
            other => format!("ERROR: unknown guest_agent action '{other}'. Use status or ensure."),
        }
    }

    #[tool(
        name = "guest_input",
        description = "Inject mouse or keyboard input into the active interactive guest desktop \
                       through the self-contained ntwork guest agent. Actions: move, click, \
                       double_click, triple_click, right_click, middle_click, mouse_down, \
                       mouse_up, drag, wheel, scroll, key, hold_key, text, wait, or \
                       cursor_position. Mouse x/y are guest primary-screen pixels (use \
                       guest_observe or vm_screenshot for coordinates). key accepts names/chords \
                       such as enter, tab, f4, ctrl+a; text types Unicode. drag needs to_x/to_y; \
                       hold_key/wait use duration_ms; scroll uses direction/amount. The agent \
                       launches a helper in the active console session; the guest must be logged \
                       in and unlocked, and UAC/secure-desktop prompts cannot be controlled. Run \
                       guest_agent action=ensure first."
    )]
    async fn guest_input(&self, Parameters(args): Parameters<GuestInputArgs>) -> String {
        if let Some(reason) = self.kernel.frozen_reason().await {
            return format!("ERROR: {reason}");
        }
        if args.action.trim().is_empty() {
            return "ERROR: guest_input action is required.".to_string();
        }
        let request = input_request(args);
        render(self.guest.input_device(request).await)
    }

    #[tool(
        name = "guest_observe",
        annotations(read_only_hint = true),
        description = "Capture the active interactive guest desktop through the self-contained \
                       ntwork guest agent (fast path). Returns foreground window/process, cursor \
                       position, display metadata, a saved full-resolution image (JPEG by default), \
                       and an inline JPEG preview. This is the observation tool for GUI automation \
                       loops; use vm_screenshot for boot/login or when the agent is unavailable. \
                       The guest must be logged in and unlocked."
    )]
    async fn guest_observe(
        &self,
        Parameters(args): Parameters<GuestObserveArgs>,
    ) -> CallToolResult {
        let capture_format = args.format.as_deref().unwrap_or("jpeg");
        match self.guest.capture_screen(capture_format).await {
            Ok(screen) => {
                match guest_observe_content(screen, args.output_path.as_deref(), args.max_width)
                    .await
                {
                    Ok(blocks) => CallToolResult::success(blocks),
                    Err(err) => {
                        CallToolResult::error(vec![ContentBlock::text(format!("ERROR: {err}"))])
                    }
                }
            }
            Err(err) => CallToolResult::error(vec![ContentBlock::text(format!("ERROR: {err}"))]),
        }
    }

    #[tool(
        name = "guest_act",
        description = "Execute an ordered batch of mouse/keyboard actions through the self-contained \
                       ntwork guest agent, then optionally return a final guest_observe result. \
                       This reduces model/tool round trips compared with one guest_input call per \
                       action. Actions stop at the first failure; earlier actions are not rolled \
                       back. Maximum 32 actions. Requires a logged-in, unlocked guest; input is \
                       refused while the kernel is frozen."
    )]
    async fn guest_act(&self, Parameters(args): Parameters<GuestActArgs>) -> CallToolResult {
        if let Some(reason) = self.kernel.frozen_reason().await {
            return CallToolResult::error(vec![ContentBlock::text(format!("ERROR: {reason}"))]);
        }
        if args.actions.is_empty() {
            return CallToolResult::error(vec![ContentBlock::text(
                "ERROR: guest_act requires at least one action.".to_string(),
            )]);
        }
        if args.actions.len() > 32 {
            return CallToolResult::error(vec![ContentBlock::text(
                "ERROR: guest_act accepts at most 32 actions per call.".to_string(),
            )]);
        }
        let requests = args.actions.into_iter().map(input_request).collect();
        match self.guest.input_sequence(requests).await {
            Ok(results) => {
                let mut text = format!(
                    "Executed {} guest action(s):\n{}",
                    results.len(),
                    results
                        .iter()
                        .enumerate()
                        .map(|(index, line)| format!("{}. {line}", index + 1))
                        .collect::<Vec<_>>()
                        .join("\n")
                );
                let should_observe = args.observe.unwrap_or(true);
                if !should_observe {
                    return CallToolResult::success(vec![ContentBlock::text(text)]);
                }
                let capture_format = args.format.as_deref().unwrap_or("jpeg");
                match self.guest.capture_screen(capture_format).await {
                    Ok(screen) => {
                        match guest_observe_content(
                            screen,
                            args.output_path.as_deref(),
                            args.max_width,
                        )
                        .await
                        {
                            Ok(mut blocks) => {
                                text.push_str("\n\nFinal observation:");
                                blocks.insert(0, ContentBlock::text(text));
                                CallToolResult::success(blocks)
                            }
                            Err(err) => CallToolResult::success(vec![ContentBlock::text(format!(
                                "{text}\n\nFinal observation failed: {err}"
                            ))]),
                        }
                    }
                    Err(err) => CallToolResult::success(vec![ContentBlock::text(format!(
                        "{text}\n\nFinal observation failed: {err}"
                    ))]),
                }
            }
            Err(err) => CallToolResult::error(vec![ContentBlock::text(format!("ERROR: {err}"))]),
        }
    }

    #[tool(
        name = "guest_uia",
        description = "Inspect or act on the Windows UI Automation tree through the self-contained \
                       ntwork guest agent. action=tree returns a bounded element tree rooted at \
                       the foreground window, desktop, or a specific hwnd; element ids are paths \
                       such as foreground|root/0/2 and are valid for the current UI state. Action \
                       modes invoke, set_value, focus, select, expand, collapse, toggle, and \
                       scroll_into_view operate on an element id. Re-observe after UI changes. \
                       Use guest_run_command to launch applications; this tool manages existing \
                       UI. The guest must be logged in and unlocked."
    )]
    async fn guest_uia(&self, Parameters(args): Parameters<GuestUiaArgs>) -> String {
        if let Some(reason) = self.kernel.frozen_reason().await {
            return format!("ERROR: {reason}");
        }
        let action = args.action.trim().to_ascii_lowercase();
        if action.is_empty() {
            return "ERROR: guest_uia action is required.".to_string();
        }
        let request = if action == "tree" {
            AgentDesktopRequest {
                action: "uia_tree".to_string(),
                root: Some(args.root.unwrap_or_else(|| "foreground".to_string())),
                hwnd: args.hwnd,
                max_depth: Some(args.max_depth.unwrap_or(10).min(24)),
                max_nodes: Some(args.max_nodes.unwrap_or(150).clamp(1, 400)),
                ..AgentDesktopRequest::default()
            }
        } else {
            const ACTIONS: &[&str] = &[
                "invoke",
                "set_value",
                "focus",
                "select",
                "expand",
                "collapse",
                "toggle",
                "scroll_into_view",
            ];
            if !ACTIONS.contains(&action.as_str()) {
                return format!(
                    "ERROR: unsupported guest_uia action '{action}'. Use tree, invoke, set_value, \
                     focus, select, expand, collapse, toggle, or scroll_into_view."
                );
            }
            let Some(element) = args.element else {
                return format!("ERROR: element is required for guest_uia action={action}.");
            };
            AgentDesktopRequest {
                action: "uia_action".to_string(),
                root: args.root,
                hwnd: args.hwnd,
                element: Some(element),
                element_action: Some(action),
                value: args.value,
                ..AgentDesktopRequest::default()
            }
        };
        match self.guest.desktop_request(request).await {
            Ok(response) => {
                if let Some(tree) = response.tree {
                    match serde_json::to_string(&tree) {
                        Ok(json) => format!(
                            "{} (nodes={}, truncated={})\n{}",
                            response.message, response.nodes, response.truncated, json
                        ),
                        Err(err) => format!("ERROR: encode UIA tree: {err}"),
                    }
                } else {
                    response.message
                }
            }
            Err(err) => format!("ERROR: {err}"),
        }
    }

    #[tool(
        name = "guest_window",
        description = "List or control existing top-level guest windows through the self-contained \
                       ntwork guest agent. action=list returns hwnd, title, class, process, \
                       rectangle, and state; focus/move/resize/minimize/maximize/restore use an \
                       hwnd from the list. Application launch is intentionally not part of this \
                       tool: use guest_run_command to start applications. The guest must be logged \
                       in and unlocked."
    )]
    async fn guest_window(&self, Parameters(args): Parameters<GuestWindowArgs>) -> String {
        if let Some(reason) = self.kernel.frozen_reason().await {
            return format!("ERROR: {reason}");
        }
        let action = args.action.trim().to_ascii_lowercase();
        if action.is_empty() {
            return "ERROR: guest_window action is required.".to_string();
        }
        let request_action = match action.as_str() {
            "list" => "windows",
            "focus" => "window_focus",
            "move" => "window_move",
            "resize" => "window_resize",
            "minimize" => "window_minimize",
            "maximize" => "window_maximize",
            "restore" => "window_restore",
            other => {
                return format!(
                    "ERROR: unsupported guest_window action '{other}'. Use list, focus, move, \
                     resize, minimize, maximize, or restore."
                );
            }
        };
        if action != "list" && args.hwnd.is_none() {
            return format!("ERROR: hwnd is required for guest_window action={action}.");
        }
        let request = AgentDesktopRequest {
            action: request_action.to_string(),
            hwnd: args.hwnd,
            x: args.x,
            y: args.y,
            width: args.width,
            height: args.height,
            ..AgentDesktopRequest::default()
        };
        match self.guest.desktop_request(request).await {
            Ok(response) if action == "list" => {
                let mut windows = response.windows;
                windows.sort_by_key(|window| !window.foreground);
                let total = windows.len();
                let mut text = format!("Visible guest windows ({total}):\n");
                for (index, window) in windows.iter().take(100).enumerate() {
                    let title = if window.title.is_empty() {
                        "(no title)"
                    } else {
                        &window.title
                    };
                    text.push_str(&format!(
                        "{}. hwnd={} pid={} {} {}{}{}{} | {} [{}] | {}x{} at ({}, {})\n",
                        index + 1,
                        window.hwnd,
                        window.process_id,
                        if window.foreground {
                            "foreground"
                        } else {
                            "background"
                        },
                        if window.minimized { " minimized" } else { "" },
                        if window.maximized { " maximized" } else { "" },
                        if window.visible { "" } else { " hidden" },
                        if window.process_name.is_empty() {
                            "?"
                        } else {
                            &window.process_name
                        },
                        truncate_one_line(title, 120),
                        truncate_one_line(&window.class_name, 64),
                        window.rect.right - window.rect.left,
                        window.rect.bottom - window.rect.top,
                        window.rect.left,
                        window.rect.top
                    ));
                }
                if total > 100 {
                    text.push_str(&format!("... and {} more window(s).\n", total - 100));
                }
                text
            }
            Ok(response) => response.message,
            Err(err) => format!("ERROR: {err}"),
        }
    }

    #[tool(
        name = "guest_clipboard",
        description = "Read, write, or clear the interactive guest clipboard through the \
                       self-contained ntwork guest agent. action=get returns UTF-16 clipboard \
                       text (truncated in the tool output for very large content), action=set \
                       replaces it with Unicode text, and action=clear empties it. The clipboard \
                       may contain sensitive data; this server is intended only for trusted, \
                       disposable lab VMs."
    )]
    async fn guest_clipboard(&self, Parameters(args): Parameters<GuestClipboardArgs>) -> String {
        if let Some(reason) = self.kernel.frozen_reason().await {
            return format!("ERROR: {reason}");
        }
        let action = args.action.trim().to_ascii_lowercase();
        if action.is_empty() {
            return "ERROR: guest_clipboard action is required.".to_string();
        }
        let request = match action.as_str() {
            "get" => AgentDesktopRequest {
                action: "clipboard_get".to_string(),
                ..AgentDesktopRequest::default()
            },
            "set" => AgentDesktopRequest {
                action: "clipboard_set".to_string(),
                text: args.text,
                ..AgentDesktopRequest::default()
            },
            "clear" => AgentDesktopRequest {
                action: "clipboard_clear".to_string(),
                ..AgentDesktopRequest::default()
            },
            other => {
                return format!(
                    "ERROR: unsupported guest_clipboard action '{other}'. Use get, set, or clear."
                );
            }
        };
        match self.guest.desktop_request(request).await {
            Ok(response) if action == "get" => {
                let text = response.text.unwrap_or_default();
                let bytes = text.len();
                let limit = 16 * 1024;
                let shown: String = text.chars().take(limit).collect();
                if text.chars().count() > limit {
                    format!(
                        "Clipboard text ({bytes} bytes, showing first {limit} characters):\n{shown}"
                    )
                } else {
                    format!("Clipboard text ({bytes} bytes):\n{shown}")
                }
            }
            Ok(response) => response.message,
            Err(err) => format!("ERROR: {err}"),
        }
    }

    #[tool(
        name = "vm_screenshot",
        annotations(read_only_hint = true),
        description = "Capture the active VM's display as an image for visual inspection. Use \
                       this to diagnose Startup Repair, a BSOD, a login prompt, or any unexpected \
                       guest state after vm_start/vm_restart. Works for encrypted VMs when the VM \
                       password is configured. Backend selection is monitor-aware: with the \
                       Workstation window on a non-primary monitor, host window capture is tried \
                       first and guest capture is the fallback; otherwise guest capture is first \
                       with host fallback. Host capture is per-monitor DPI aware and includes the \
                       Workstation chrome. The raw PNG is saved to disk; a downscaled JPEG is \
                       returned inline."
    )]
    async fn vm_screenshot(&self, Parameters(args): Parameters<ScreenshotArgs>) -> CallToolResult {
        match self
            .controller
            .capture_screenshot(args.output_path.as_deref(), args.max_width)
            .await
        {
            Ok(shot) => {
                let mut blocks = vec![ContentBlock::text(screenshot_summary(&shot))];
                if shot.mime_type == "image/jpeg" {
                    blocks.push(ContentBlock::text(
                        "The inline image is a downscaled JPEG preview.",
                    ));
                }
                blocks.push(image_block(&shot));
                CallToolResult::success(blocks)
            }
            Err(err) => CallToolResult::error(vec![ContentBlock::text(format!("ERROR: {err}"))]),
        }
    }

    #[tool(
        name = "vm_snapshot_delete",
        description = "Delete a snapshot. Guarded: deletion must be enabled for this VM \
                       (Snapshots.DeleteEnabled), protected snapshots are refused, and the last \
                       remaining snapshot is protected by default. Use delete_children=true for \
                       andDeleteChildren."
    )]
    async fn vm_snapshot_delete(&self, Parameters(args): Parameters<SnapshotDeleteArgs>) -> String {
        render(
            self.controller
                .delete_snapshot(&args.name, args.delete_children.unwrap_or(false))
                .await,
        )
    }

    #[tool(
        name = "umd_status",
        annotations(read_only_hint = true),
        description = "Inspect user-mode debugging dependencies for the active VM: whether guest \
                       ports 9094 (x64dbg) / 9095 (x32dbg) are listening, whether an x64dbg-mcp \
                       session is cached, guest x64dbg installations under C:\\Tools, running \
                       debugger processes, pending UAC prompts, and whether the host x64dbg path \
                       has the MCP plugin. Read-only; it never deploys or launches anything. Tokens \
                       are never returned."
    )]
    async fn umd_status(&self, Parameters(args): Parameters<UmdStatusArgs>) -> String {
        self.umd.status_text(args.arch.as_deref()).await
    }

    #[tool(
        name = "umd_ensure",
        description = "Satisfy the user-mode debugging dependency chain for the ACTIVE VM and \
                       return a verified x64dbg-mcp session. Order: (1) reuse an x64dbg-mcp already \
                       listening on guest port 9094/9095; (2) launch an x64dbg/x32dbg found under \
                       C:\\Tools; (3) if UserModeDebug:X64dbgPath is configured on the host, copy \
                       that x64dbg tree into C:\\Tools\\x64dbg, create C:\\Tools symlinks, write a \
                       0.0.0.0-bound mcp_config.json with a token, and launch the debugger. Tokens \
                       are acquired from mcp_config.json (or AuthToken) but are never returned. \
                       LaunchMode auto tries interactive VIX first and falls back to a detached \
                       SYSTEM process through WMI (which survives the agent job object). Pass \
                       launch_mode to override the configured launch mode for this call. This may \
                       upload ~100 MB on first use for a VM."
    )]
    async fn umd_ensure(&self, Parameters(args): Parameters<UmdEnsureArgs>) -> String {
        self.umd
            .ensure_report(args.arch.as_deref(), args.launch_mode.as_deref())
            .await
    }

    #[tool(
        name = "umd_list_tools",
        description = "List the x64dbg-mcp tools available to the active VM's debugger, forwarded \
                       through this server. x64dbg-mcp is bound per VM; after vm_select this tool \
                       targets the newly selected VM (the dependency chain runs automatically by \
                       default). Pass tool=\"<name>\" to fetch one tool's full inputSchema. Common \
                       tools: GetDebugState, LoadBinary, AttachProcess, SetBreakpoint, ReadMemory, \
                       Disassemble, GetAllRegisters, ExecuteDebuggerCommand, WaitForPause."
    )]
    async fn umd_list_tools(&self, Parameters(args): Parameters<UmdListToolsArgs>) -> String {
        render(
            self.umd
                .list_tools_report(
                    args.arch.as_deref(),
                    args.tool.as_deref(),
                    args.auto_ensure.unwrap_or(true),
                    args.timeout_seconds,
                )
                .await,
        )
    }

    #[tool(
        name = "umd_call",
        description = "Forward a tools/call request to the x64dbg-mcp instance belonging to the \
                       ACTIVE VM (x64dbg is bound to one guest, so this proxy rebinds whenever \
                       vm_select changes). tool is the exact CamelCase x64dbg-mcp tool name and \
                       arguments is a JSON object (use umd_list_tools tool=\"<name>\" for the \
                       inputSchema). Automatically runs umd_ensure when no verified session exists. \
                       Only auth-rejected requests are retried after refreshing the token; a \
                       timeout is never retried because the debugger command may still have \
                       executed. DumpMemory sizes are normalized by the proxy: plain decimal or \
                       h/n suffix forms become an explicit 0x size, so 48, \"0x30\", \"30h\", and \
                       \"48n\" all dump 48 bytes. Also supports x86 (x32dbg, port 9095)."
    )]
    async fn umd_call(&self, Parameters(args): Parameters<UmdCallArgs>) -> String {
        render(
            self.umd
                .call_report(
                    args.arch.as_deref(),
                    &args.tool,
                    args.arguments,
                    args.auto_ensure.unwrap_or(true),
                    args.timeout_seconds,
                )
                .await,
        )
    }

    #[tool(
        name = "kd_status",
        annotations(read_only_hint = true),
        description = "Report KDNET kernel-debugging state: connected, execution status (Go/Break/\
                       Step/NoDebuggee), whether the guest is frozen for guest operations, break \
                       reason/last event, loaded extensions, engine/symbol configuration, and the \
                       last preflight report. Use this instead of relying on VMware's VM power \
                       state, which still says Running while the kernel is stopped."
    )]
    async fn kd_status(&self) -> String {
        self.kernel.status_text().await
    }

    #[tool(
        name = "kd_connect",
        description = "Attach the KDNET kernel debugger to the active VM. KDNET is the only \
                       supported transport. Performs a UDP port-owner/exclusive-bind preflight and, \
                       when guest operations are available, compares the guest bcdedit /dbgsettings \
                       hostip/port and key fingerprint. An occupied port, BCD mismatch, or missing \
                       engine produces a specific error before AttachKernel. On success the target \
                       is stopped at its initial breakpoint and extension/symbol loading warnings \
                       are reported. Use kd_status for state and kd_control to resume."
    )]
    async fn kd_connect(&self) -> String {
        render(self.kernel.connect().await)
    }

    #[tool(
        name = "kd_disconnect",
        description = "Disconnect the KDNET kernel debugger and resume the target. The isolated \
                       DbgEng worker is terminated. Use this before vm_stop/vm_restart/snapshot \
                       restore if the target is broken."
    )]
    async fn kd_disconnect(&self) -> String {
        render(self.kernel.disconnect().await)
    }

    #[tool(
        name = "kd_control",
        description = "Control kernel execution: break (halt a running target), continue (resume a \
                       halted target), step_into, or step_over. Guest commands are refused while \
                       the target is halted; call kd_control action=continue before guest work."
    )]
    async fn kd_control(&self, Parameters(args): Parameters<KdControlArgs>) -> String {
        let action = args.action.trim().to_ascii_lowercase();
        match action.as_str() {
            "break" => render(self.kernel.break_execution().await),
            "continue" => render(self.kernel.continue_execution().await),
            "step_into" | "into" => render(self.kernel.step("into").await),
            "step_over" | "over" => render(self.kernel.step("over").await),
            other => format!(
                "ERROR: unknown kd_control action '{other}'. Use break, continue, step_into, or \
                 step_over."
            ),
        }
    }

    #[tool(
        name = "kd_execute",
        description = "Execute a WinDbg command while the kernel target is halted and return its \
                       complete output captured through DbgEng output callbacks. Examples: \
                       vertarget, k, r, lm, !process 0 0, !handle, .reload /f, dx. Execution-control \
                       commands (g/t/p/gu/q/.detach/.restart) are rejected; use kd_control or \
                       kd_disconnect. Requires kd_connect and a Break state."
    )]
    async fn kd_execute(&self, Parameters(args): Parameters<KdExecuteArgs>) -> String {
        render(
            self.kernel
                .execute(&args.command, args.timeout_seconds)
                .await,
        )
    }

    #[tool(
        name = "kd_wait_for_event",
        description = "Wait for a real debugger event (breakpoint, exception, system error) with a \
                       timeout. A timeout returns without interrupting the kernel; the target keeps \
                       running. This differs from interrupt-based waits that can synthesize a \
                       first-chance break. Use after kd_control action=continue and breakpoints."
    )]
    async fn kd_wait_for_event(&self, Parameters(args): Parameters<KdWaitEventArgs>) -> String {
        render(self.kernel.wait_event(args.timeout_seconds).await)
    }

    #[tool(
        name = "kd_breakpoint",
        description = "Manage kernel breakpoints through the DbgEng breakpoint API (not command-text \
                       parsing): action=set with target (symbol/address), optional command and \
                       one_shot; action=list; action=delete/enable/disable with id. The target must \
                       be halted for set/delete/enable/disable. Breakpoint hits are reported by \
                       kd_wait_for_event with ids/state."
    )]
    async fn kd_breakpoint(&self, Parameters(args): Parameters<KdBreakpointArgs>) -> String {
        let action = args.action.trim().to_ascii_lowercase();
        match action.as_str() {
            "set" => {
                let Some(target) = args
                    .target
                    .as_deref()
                    .filter(|value| !value.trim().is_empty())
                else {
                    return "ERROR: kd_breakpoint action=set requires target (symbol or address)."
                        .to_string();
                };
                render(
                    self.kernel
                        .set_breakpoint(target, args.command, args.one_shot)
                        .await,
                )
            }
            "list" => render(self.kernel.list_breakpoints().await),
            "delete" => match args.id {
                Some(id) => render(self.kernel.delete_breakpoint(id).await),
                None => "ERROR: kd_breakpoint action=delete requires id.".to_string(),
            },
            "enable" | "disable" => match args.id {
                Some(id) => {
                    let enabled = action == "enable";
                    render(self.kernel.set_breakpoint_enabled(id, enabled).await)
                }
                None => format!("ERROR: kd_breakpoint action={action} requires id."),
            },
            other => format!(
                "ERROR: unknown kd_breakpoint action '{other}'. Use set, list, delete, enable, or \
                 disable."
            ),
        }
    }
}

#[tool_handler]
impl ServerHandler for NtworkServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(
                Implementation::new(env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"))
                    .with_title("ntwork-mcp — VMware Workstation VM control"),
            )
            .with_instructions(build_instructions(self.controller.config()))
    }
}

fn build_instructions(config: &AppConfig) -> String {
    let mut out = String::new();
    out.push_str("# ntwork-mcp — VMware Workstation VM control\n\n");
    out.push_str(
        "This server manages VM lifecycle, snapshots, guest command execution, host/guest file \
         transfer, user-mode debugging through x64dbg + x64dbg-mcp, and kernel debugging over \
         KDNET using an isolated DbgEng worker. Kernel debugging is KDNET-only. Guest execution \
         has two channels: the self-contained ntwork guest agent (usually SYSTEM identity; \
         commands, files, and desktop input) and a native VMware VIX fallback (guest user identity, \
         no in-guest install required).\n\n",
    );

    out.push_str("## Configured VMs\n");
    if config.vm.instances.is_empty() {
        out.push_str(
            "- None configured. Use `vm_set_target` with an absolute .vmx path (and vm_password if \
             the VM is encrypted).\n",
        );
    } else {
        if let Some(default) = config.vm.resolve_default() {
            out.push_str(&format!("- Active at startup: {}\n", default.name));
        }
        for vm in &config.vm.instances {
            let guest = vm.guest_settings(&config.guest);
            let policy = vm.snapshot_policy(&config.security);
            let kdnet = vm
                .kdnet
                .as_ref()
                .map(|kd| {
                    if kd.port > 0 {
                        format!("KDNET port {}", kd.port)
                    } else {
                        "KDNET not set".to_string()
                    }
                })
                .unwrap_or_else(|| "KDNET not configured".to_string());
            let snapshot = if policy.default_snapshot_name.is_empty() {
                "no known-good snapshot".to_string()
            } else {
                format!("known-good snapshot \"{}\"", policy.default_snapshot_name)
            };
            out.push_str(&format!(
                "- {}: {} | guest {} | agent port {} | {} | {}\n",
                vm.name,
                vm.vmx_path,
                if vm.guest_username.is_empty() {
                    "(user not set)"
                } else {
                    vm.guest_username.as_str()
                },
                guest.agent_port,
                kdnet,
                snapshot
            ));
        }
    }
    out.push('\n');

    out.push_str("## Tools\n");
    out.push_str(
        "- `get_system_state` — full state overview; always allowed. Call when unsure.\n\
         - `vm_list` — configured VMs, power state, per-VM resources. Read-only.\n\
         - `vm_select` / `vm_set_target` — switch the active VM.\n\
         - `vm_start` / `vm_stop` / `vm_restart` / `vm_pause` / `vm_resume` — power control.\n\
         - `vm_snapshot_list` / `vm_snapshot_create` / `vm_snapshot_restore` / \
         `vm_snapshot_delete` — snapshot management.\n\
         - `vm_screenshot` — capture the guest display (PNG saved; JPEG returned inline). Use it to \
         diagnose Startup Repair, BSODs, login screens, or any unexpected boot result. Works for \
         encrypted VMs too. Backend selection is monitor-aware: with Workstation on a secondary \
         monitor, host window capture is tried first and guest capture is the fallback; otherwise \
         guest capture is first with host fallback. Host capture is DPI aware and includes the \
         Workstation chrome.\n\
         - `guest_run_command` — run cmd.exe in the guest with stdout/stderr/exit-code capture; \
         mode=sync or async; backend=auto|agent|vix. Requires a running VM, VMware Tools running, \
         and guest credentials.\n\
         - `guest_job` — status/output/wait/cancel/list for guest command jobs. Output is paged by \
         byte offset; long output is retained on the host.\n\
         - `guest_transfer_to_vm` / `guest_transfer_from_vm` — copy files between host and guest; \
         backend auto/agent/vix. Downloads commit atomically.\n\
         - `guest_agent` — inspect or provision the self-contained ntwork guest agent. \
         action=ensure uploads and installs the sibling ntwork-guest-agent.exe as a SYSTEM \
         scheduled task over VIX; stop any external agent occupying the configured port first.\n\
         - `guest_observe` — fast agent-native screenshot of the interactive desktop with \
         foreground window, process, cursor, DPI, and session metadata. Use it for GUI automation \
         loops; vm_screenshot remains the boot/login and fallback path.\n\
         - `guest_input` — inject mouse or keyboard input into the active interactive guest \
         desktop. Includes click variants, drag, mouse down/up, scroll, key/hold_key, text, wait, \
         and cursor_position. Requires guest_agent action=ensure and a logged-in, unlocked guest; \
         coordinates are guest primary-screen pixels. UAC/secure-desktop prompts cannot be \
         controlled.\n\
         - `guest_act` — execute an ordered batch of guest_input actions and optionally return a \
         final guest_observe image. Earlier actions are not rolled back if a later action fails.\n\
         - `guest_uia` — bounded Windows UI Automation tree and element actions (invoke, \
         set_value, focus, select, expand, collapse, toggle, scroll_into_view). Element ids are \
         paths valid for the current UI state; re-observe after changes.\n\
         - `guest_window` — list/control existing top-level windows (focus, move, resize, \
         minimize, maximize, restore). Use guest_run_command to launch applications.\n\
         - `guest_clipboard` — get/set/clear interactive guest clipboard text.\n\
         - `umd_status` — read-only user-mode debugging dependency report for the active VM \
         (ports 9094/9095, cached session, C:\\Tools installs, processes, UAC, host plugin).\n\
         - `umd_ensure` — satisfy the x64dbg/x64dbg-mcp dependency chain and return a verified \
         session (may deploy ~100 MB from the host on first use).\n\
         - `umd_list_tools` / `umd_call` — forward tools/list and tools/call to the active VM's \
         x64dbg-mcp instance; tool=\"<name>\" returns one inputSchema.\n\
         - `kd_status` — kernel-debugging state (connected/exec status/frozen, last event, \
         extensions, engine/symbol path, preflight report). Read-only.\n\
         - `kd_connect` / `kd_disconnect` — attach the KDNET kernel debugger to the active VM / \
         detach and resume the target.\n\
         - `kd_control` — break, continue, step_into, or step_over a halted/running kernel.\n\
         - `kd_execute` — run a WinDbg command while the target is halted and return its output \
         (for example vertarget, k, r, lm, !process 0 0, !handle, dx).\n\
         - `kd_wait_for_event` — wait for a breakpoint/exception with a timeout; a timeout leaves \
         the target running.\n\
         - `kd_breakpoint` — set/list/delete/enable/disable kernel breakpoints through DbgEng.\n\n",
    );

    out.push_str("## Guest agent and desktop input\n");
    out.push_str(
        "- The server ships ntwork-guest-agent.exe next to the MCP binary. `guest_agent action=ensure` \
         uploads it to C:\\\\ProgramData\\\\ntwork-mcp, installs a SYSTEM scheduled task, creates the \
         TCP firewall rule, and starts it. This requires a running VM, VMware Tools, guest \
         credentials, and administrator rights in the guest. The self-contained agent is preferred; \
         an external slavecomputer-style agent is API-compatible but is not required.\n\
         - The agent provides synchronous/async commands, jobs/output, file upload/download, \
         desktop input, and screen capture. `guest_input` actions are move, click, double_click, \
         triple_click, right_click, middle_click, mouse_down, mouse_up, drag, wheel, scroll, key, \
         hold_key, text, wait, and cursor_position. `guest_observe` returns a full JPEG (or PNG \
         with format=png) plus a downscaled JPEG and foreground/cursor metadata; `guest_act` runs \
         a batch and can finish with an observation.\n\
         - Desktop input and capture use a helper in the active interactive session. The guest \
         must be logged in and unlocked; lock screen, UAC/secure desktop, and a disconnected RDP \
         session are not controllable. Input is refused while the kernel is frozen.\n\
         - UI Automation, window management, and clipboard access also run in the interactive \
         session. `guest_uia action=tree` returns bounded control-view nodes with path ids; use \
         `guest_uia` actions for element-level control when coordinates are fragile. \
         `guest_window action=list` returns hwnds; `guest_clipboard` handles Unicode text. \
         Application launch is intentionally omitted: use `guest_run_command` to start apps.\n\
         - Do not stop or replace a running external agent automatically. `guest_agent action=ensure` \
         reports a port conflict and asks the caller to stop it first. An older self-contained \
         agent is stopped, replaced, and restarted by `ensure`.\n\
         - SECURITY: the guest agent HTTP API is intentionally unauthenticated. It is intended \
         only for trusted, disposable/compromised-harmless lab VMs on a LocalSubnet. Never expose \
         it to production, shared, or untrusted networks.\n\n",
    );

    out.push_str("## Kernel debugging (KDNET + DbgEng worker)\n");
    out.push_str(&format!(
        "- Transport is KDNET only (UDP). Per-VM port/key come from Vm:Instances[].Kdnet. Engine \
         root: {}. Symbol path: {}.\n\
         - kd_connect requires the active VM to be running with VMware Tools ready. Preflight \
         lists the UDP owner, takes an exclusive bind probe, and (when the guest is reachable) \
         compares the guest BCD debugtype/hostip/port and a SHA-256 fingerprint of the KDNET key. \
         The key itself is never logged or returned.\n\
         - A successful attach stops the target at its initial break. kd_status reports the \
         authoritative Break/Go/Step state; VMware's power state cannot show a stopped kernel. \
         While frozen=true, guest commands and file transfers are refused until kd_control \
         action=continue.\n\
         - kd_wait_for_event uses the engine's event pump and never sends SetInterrupt for a \
         timeout. A timeout is not a break; the target keeps running.\n\
         - Kernel symbols load lazily from the configured symbol server. Breakpoints on \
         non-exported symbols require the nt PDB; an unresolved expression is rejected instead of \
         being left as a deferred breakpoint, which can take down the debug session. Use \
         kd_execute \".reload /f nt\" if a symbol does not resolve.\n\
         - The worker is bound to the active VM. vm_select, vm_stop, vm_restart, and \
         vm_snapshot_restore disconnect kernel debugging first; call kd_connect again afterward.\n",
        if config.kernel_debug.engine_path.trim().is_empty() {
            "(not configured)"
        } else {
            config.kernel_debug.engine_path.trim()
        },
        if config.kernel_debug.symbol_path.trim().is_empty() {
            "(default Microsoft symbol server path)"
        } else {
            config.kernel_debug.symbol_path.trim()
        }
    ));

    out.push_str("## User-mode debugging (x64dbg-mcp proxy)\n");
    out.push_str(&format!(
        "- Global host resource: UserModeDebug:X64dbgPath = {} (host-global, not per VM). Guest \
         tools path: {}.\n\
         - x64dbg-mcp runs inside the guest and binds one debugger per guest. This MCP server is \
         the proxy: debugger calls always target the ACTIVE VM. After vm_select, the next \
         umd_call/umd_list_tools rebinds to that VM's 9094 (x64dbg) or 9095 (x32dbg) listener.\n\
         - Dependency order used by umd_ensure: (1) reuse a listener already on guest port \
         9094/9095; (2) launch an x64dbg/x32dbg found under C:\\Tools; (3) deploy the host \
         x64dbg tree to C:\\Tools\\x64dbg, create C:\\Tools\\x64dbg.exe, C:\\Tools\\x32dbg.exe, \
         and C:\\Tools\\x86dbg.exe symlinks, then launch.\n\
         - mcp_config.json is written next to each debugger executable with IpAddress=0.0.0.0, \
         Port=9094/9095, AutoStart=true, and an AuthToken. The token is mandatory (the plugin has \
         no auth-disable option) but is never returned or logged. Existing tokens are preserved.\n\
         - UserModeDebug:LaunchMode is auto (default), interactive, or system. auto first uses VIX \
         runProgramInGuest -interactive -noWait, then falls back to a detached SYSTEM process via \
         WMI. WMI is used because the in-guest HTTP agent's job object kills its children when the \
         job closes; the WMI-created process survives and can still be controlled through the \
         proxy. If a UAC prompt is pending, approve it in the guest (vm_screenshot) or use system \
         mode when the agent is available.\n\
         - x64dbg tool names are CamelCase (GetDebugState, LoadBinary, AttachProcess, \
         ExecuteDebuggerCommand, WaitForPause, ...). Use umd_list_tools then umd_call; arguments \
         must be a JSON object.\n\
         - umd_call retries only after an HTTP 401 token refresh. It never retries a timeout or \
         transport failure, because a debugger command may already have executed.\n",
        if config.user_mode_debug.x64dbg_path.trim().is_empty() {
            "(not configured)"
        } else {
            config.user_mode_debug.x64dbg_path.trim()
        },
        config.user_mode_debug.guest_tools_path.trim()
    ));

    out.push_str("## Rules\n");
    out.push_str(
        "1. Call get_system_state first when the current VM state is unclear.\n\
         2. vm_start requires off or suspended. vm_restart requires running. vm_stop hard=true is \
         immediate; soft is a graceful guest shutdown.\n\
         3. Startup defaults to the Workstation GUI (per-VM Headless defaults to false) so the VM \
         keeps its tab in VMware Workstation. Pass headless=true only for intentional background \
         automation; a nogui start makes the Workstation tab disappear.\n\
         4. vm_start/vm_restart wait for VMware Tools (default 60s) and return a WARNING if Tools \
         never becomes 'running'. That usually means Windows Startup Repair, a BSOD, a login issue, \
         or a stalled boot. The warning result automatically includes a guest screenshot when \
         capture is possible; inspect it (or call vm_screenshot) before retrying.\n\
         5. Snapshot deletion is opt-in per VM and refused for protected or last-remaining \
         snapshots. Never work around these guards.\n\
         6. VMware VIX cannot snapshot or revert a RUNNING encrypted VM. Stop it first \
         (vm_stop), do the snapshot operation while powered off, then vm_start.\n\
         7. All operations are timeout-bounded. On a timeout, call get_system_state before \
         retrying; the operation may still have completed in VMware.\n\
         8. Credentials are never returned by tools. Do not ask for them; read error messages for \
         the next action.\n\
         9. Guest command/file operations require power=running and VMware Tools=running. Empty \
         guest passwords work only when the guest policy allows blank-password logon; see the \
         empty/anonymous guest error hints.\n\
         10. Execution identity matters. backend=agent uses the in-guest HTTP agent when reachable \
         and usually runs as nt authority\\system; backend=vix forces native VIX and runs as \
         GuestUsername. The selected backend and identity are printed in every result. Use \
         backend=vix when user-profile paths, mapped drives, or user permissions are required.\n\
         11. Guest commands are wrapped in a batch file so cmd syntax and multi-line commands \
         work. VIX commands are serialized; agent jobs can run concurrently (agent limit: 4). \
         Long command output is retained on the host and paged with guest_job action=output.\n\
         12. User-mode debugging is optional and prerequisite-driven. Call umd_status first when a \
         debugger operation fails; umd_ensure (or auto_ensure=true on umd_call) resolves the chain. \
         Never ask for or try to print the x64dbg-mcp bearer token.\n\
         13. x64dbg-mcp binds 0.0.0.0; do not change IpAddress back to 127.0.0.1. A running \
         debugger loads its token/config at process start, so a config change applies only to a \
         newly launched instance. If x64dbg is already running without a listener, close it \
         manually; this server does not kill debuggers automatically.\n\
         14. The detached SYSTEM launch path requires the in-guest HTTP agent (backend=agent). If \
         the agent is unavailable, use LaunchMode=interactive or fix the agent first; do not \
         silently fall back to agent-job execution, which would terminate x64dbg.\n\
         15. Kernel debugging is KDNET only. Never ask for, print, or log the KDNET key; preflight \
         reports only its fingerprint.\n\
         16. Call kd_status before guest work whenever kernel debugging might be active. If \
         frozen=true, the guest cannot run; call kd_control action=continue and wait 2-3 seconds \
         before retrying guest commands.\n\
         17. A kd_wait_for_event timeout does NOT stop the kernel. Do not follow it with \
         kd_execute; use kd_control action=break first if commands are needed.\n\
         18. Set/delete/enable/disable breakpoints only while halted. Unresolved symbols are \
         rejected; load symbols (.reload /f nt) or use an exported symbol/address.\n\
         19. If kd_status reports a lost debugger session, the VM may still be running. Verify with \
         guest_run_command or a screenshot before concluding the guest is frozen; then reconnect \
         with kd_connect.\n\
         20. kd_disconnect resumes the target. Use it before stopping/restarting the VM or \
         restoring a snapshot when you control the sequence.\n\
         21. The guest agent is intentionally unauthenticated and lab-only. Use it only on \
         trusted, disposable/compromised-harmless VMs; do not expose its port outside the lab \
         LocalSubnet. UIA element ids are paths valid only for the current UI state; re-observe \
         after actions that change the UI. Use guest_run_command to launch applications.\n\n",
    );

    out.push_str("## Common workflows\n");
    out.push_str(
        "- Fresh run: vm_start (waits for Tools) -> work -> vm_snapshot_create -> vm_stop \
         hard=true. For encrypted VMs, create/restore snapshots only while powered off.\n\
         - Diagnose a bad boot: vm_start returns a Tools warning -> vm_screenshot -> if the guest is \
         stuck at Startup Repair/BSOD, vm_snapshot_restore a known-good snapshot.\n\
         - Recover clean state: vm_snapshot_list -> vm_snapshot_restore(name) -> \
         get_system_state.\n\
         - Reboot guest: vm_restart mode=soft; if it hangs, vm_restart mode=hard.\n\
         - Deploy and run: guest_transfer_to_vm(host file) -> guest_run_command -> \
         guest_job action=wait/output for async jobs.\n\
         - Desktop automation: guest_agent action=ensure -> guest_observe -> guest_act with a \
         short action batch (click/type/key) and observe=true -> use the returned image to decide \
         the next batch. Fall back to vm_screenshot + guest_input when the agent is unavailable.\n\
         - UI Automation workflow: guest_window action=list -> focus the target -> guest_uia \
         action=tree (root=foreground or hwnd) -> choose a node id -> guest_uia action=invoke or \
         set_value -> guest_observe to verify. Re-run tree if the UI changed or a path no longer \
         exists. Use guest_clipboard for copy/paste and guest_run_command to launch apps.\n\
         - Check identity before permission-sensitive work: guest_run_command \
         (command=\"whoami\", backend=\"agent\"|\"vix\").\n\
         - Switch VMs: vm_list -> vm_select(name) -> get_system_state.\n\
         - Start user-mode debugging: vm_start -> umd_status -> umd_ensure -> umd_list_tools -> \
         umd_call(GetDebugState) -> umd_call(LoadBinary, {\"filePath\":\"C:\\\\path\\\\target.exe\"}).\n\
         - Diagnose a debugger that will not start: umd_status -> vm_screenshot (UAC or plugin \
         dialog) -> check the host X64dbgPath/plugins -> umd_ensure again.\n\
         - Kernel debugging: vm_start (Tools ready) -> kd_status -> kd_connect -> kd_execute \
         (vertarget, !process 0 0) -> kd_breakpoint set -> kd_control continue -> \
         kd_wait_for_event -> kd_execute (k, r) -> kd_breakpoint delete -> kd_control continue -> \
         kd_disconnect. Never run guest commands while kd_status says frozen=true.",
    );

    out
}

fn extract_guest_version(stdout: &str) -> Option<String> {
    let start = stdout.find("10.0.")?;
    let version: String = stdout[start..]
        .chars()
        .take_while(|character| {
            character.is_ascii_digit() || *character == '.' || *character == '_'
        })
        .collect();
    let version = version.trim_end_matches('.').replace('_', ".");
    version.starts_with("10.0.").then_some(version)
}

fn matching_snapshot<'a>(names: &'a [String], version: &str) -> Option<&'a str> {
    let suffix = version.strip_prefix("10.0.").unwrap_or(version);
    names
        .iter()
        .rev()
        .find(|name| name.as_str() == suffix)
        .or_else(|| names.iter().rev().find(|name| name.contains(suffix)))
        .map(String::as_str)
}

fn parse_backend(value: Option<&str>) -> Result<BackendChoice, String> {
    BackendChoice::parse(value.unwrap_or("auto")).ok_or_else(|| {
        format!(
            "ERROR: invalid backend '{}'. Use \"auto\" (agent when reachable, else VIX), \
             \"agent\" (in-guest HTTP agent; typically SYSTEM), or \"vix\" (native VIX as the \
             guest user).",
            value.unwrap_or("")
        )
    })
}

fn format_guest_command_report(report: &CommandReport) -> String {
    let mut out = report.job.status_text();
    if report.finished {
        out.push_str("\n\n--- stdout ---\n");
        if report.stdout.is_empty() {
            out.push_str("(empty)");
        } else {
            out.push_str(&report.stdout);
            if !report.stdout.ends_with('\n') {
                out.push('\n');
            }
        }
        if report.stdout_truncated {
            out.push_str(&format!(
                "\n(stdout truncated in this view; use guest_job action=output job_id=\"{}\" \
                 offset=1048576 to read more)\n",
                report.job.id
            ));
        }
        out.push_str("\n--- stderr ---\n");
        if report.stderr.is_empty() {
            out.push_str("(empty)");
        } else {
            out.push_str(&report.stderr);
            if !report.stderr.ends_with('\n') {
                out.push('\n');
            }
        }
        if report.stderr_truncated {
            out.push_str(&format!(
                "\n(stderr truncated in this view; use guest_job action=output stream=stderr \
                 job_id=\"{}\" offset=1048576 to read more)\n",
                report.job.id
            ));
        }
    } else {
        out.push_str(&format!(
            "\n\nStill running. Use guest_job action=wait/status/output with job_id=\"{}\".",
            report.job.id
        ));
    }
    out.trim_end().to_string()
}

fn truncate_one_line(text: &str, max_chars: usize) -> String {
    let one_line = text.replace("\r\n", " | ").replace(['\r', '\n'], " | ");
    if one_line.chars().count() <= max_chars {
        return one_line;
    }
    let truncated: String = one_line.chars().take(max_chars).collect();
    format!("{truncated}...")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_warnings_trigger_auto_screenshot() {
        assert!(warrants_auto_screenshot(
            "VM started. WARNING: VMware Tools is not running after 60s. The guest may be stuck."
        ));
        assert!(warrants_auto_screenshot(
            "WARNING: could not determine VMware Tools state after 60s."
        ));
        assert!(warrants_auto_screenshot(
            "vmware tools: NOT RUNNING — SUSPECTED BOOT ANOMALY"
        ));
        assert!(!warrants_auto_screenshot(
            "VMware Tools is running; the guest is healthy."
        ));
        assert!(!warrants_auto_screenshot("Snapshot 'clean' restored."));
    }

    #[test]
    fn guest_input_args_map_to_agent_request() {
        let request = input_request(GuestInputArgs {
            action: "Triple_Click".to_string(),
            x: Some(10),
            y: Some(20),
            button: Some("right".to_string()),
            delta: None,
            key: None,
            text: None,
            clicks: Some(2),
            to_x: Some(30),
            to_y: Some(40),
            duration_ms: Some(250),
            repeat: Some(2),
            direction: Some("down".to_string()),
            amount: Some(3),
        });
        assert_eq!(request.action, "triple_click");
        assert_eq!(request.x, Some(10));
        assert_eq!(request.to_y, Some(40));
        assert_eq!(request.duration_ms, Some(250));
        assert_eq!(request.direction.as_deref(), Some("down"));
    }

    #[test]
    fn detects_snapshot_version_from_guest_output() {
        let names = vec![
            "26100.9711".to_string(),
            "26100.9974".to_string(),
            "last_good".to_string(),
        ];
        let version =
            extract_guest_version("Microsoft Windows [Version 10.0.26100.9974]\r\n").unwrap();
        assert_eq!(version, "10.0.26100.9974");
        assert_eq!(matching_snapshot(&names, &version), Some("26100.9974"));
        assert_eq!(matching_snapshot(&names, "10.0.19045.6456"), None);
    }

    #[test]
    fn guest_observe_path_tracks_image_format() {
        assert!(guest_observe_path("Test VM", Some("shot.jpg"), "jpeg").is_ok());
        assert!(guest_observe_path("Test VM", Some("shot.png"), "jpeg").is_err());
        assert!(guest_observe_path("Test VM", Some("shot.jpg"), "png").is_err());
        let png = guest_observe_path("Test VM", None, "png").unwrap();
        assert_eq!(png.extension().and_then(|ext| ext.to_str()), Some("png"));
        let jpeg = guest_observe_path("Test VM", None, "jpeg").unwrap();
        assert!(jpeg.to_string_lossy().contains("observe"));
        assert_eq!(jpeg.extension().and_then(|ext| ext.to_str()), Some("jpg"));
    }
}
