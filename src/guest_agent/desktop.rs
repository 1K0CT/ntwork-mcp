//! Interactive-session desktop inspection and control.
//!
//! UI Automation, top-level window management, and clipboard access all need
//! the user's desktop. The Session 0 agent launches a short-lived helper in the
//! active session and exchanges one JSON request/response over a token-gated
//! loopback socket.

use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

use crate::input::spawn_helper_mode;
use crate::screen::process_name;

#[derive(Clone, Debug, Deserialize, Serialize, Default)]
pub struct DesktopRequest {
    pub action: String,
    #[serde(default)]
    pub hwnd: Option<u64>,
    #[serde(default)]
    pub root: Option<String>,
    #[serde(default)]
    pub max_depth: Option<u32>,
    #[serde(default)]
    pub max_nodes: Option<u32>,
    #[serde(default)]
    pub element: Option<String>,
    #[serde(default)]
    pub element_action: Option<String>,
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub x: Option<i32>,
    #[serde(default)]
    pub y: Option<i32>,
    #[serde(default)]
    pub width: Option<i32>,
    #[serde(default)]
    pub height: Option<i32>,
}

#[derive(Clone, Debug, Deserialize, Serialize, Default)]
pub struct RectInfo {
    #[serde(default)]
    pub left: i32,
    #[serde(default)]
    pub top: i32,
    #[serde(default)]
    pub right: i32,
    #[serde(default)]
    pub bottom: i32,
}

#[derive(Clone, Debug, Deserialize, Serialize, Default)]
pub struct WindowInfo {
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
    pub rect: RectInfo,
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
pub struct UiaNode {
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
    pub rect: RectInfo,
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
    pub children: Vec<UiaNode>,
}

#[derive(Clone, Debug, Deserialize, Serialize, Default)]
pub struct DesktopResponse {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub action: String,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub windows: Vec<WindowInfo>,
    #[serde(default)]
    pub tree: Option<UiaNode>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub nodes: usize,
}

/// Run one desktop operation through a helper in the active session.
pub async fn request(request: DesktopRequest) -> Result<DesktopResponse, String> {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .map_err(|err| format!("bind desktop helper socket: {err}"))?;
    let port = listener
        .local_addr()
        .map_err(|err| format!("desktop helper address: {err}"))?
        .port();
    let token = uuid::Uuid::new_v4().simple().to_string();
    spawn_helper_mode("--desktop-helper", port, &token)?;
    listener
        .set_nonblocking(true)
        .map_err(|err| format!("configure desktop helper socket: {err}"))?;

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return Err("desktop helper did not connect within 10s".to_string());
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(err) => return Err(format!("accept desktop helper: {err}")),
        }
    };
    stream
        .set_nonblocking(false)
        .map_err(|err| format!("configure desktop helper socket: {err}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(60)))
        .map_err(|err| format!("desktop helper timeout: {err}"))?;
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .map_err(|err| format!("desktop helper timeout: {err}"))?;

    let mut reader = BufReader::new(
        stream
            .try_clone()
            .map_err(|err| format!("clone desktop helper socket: {err}"))?,
    );
    let mut hello = String::new();
    reader
        .read_line(&mut hello)
        .map_err(|err| format!("read desktop helper token: {err}"))?;
    if hello.trim() != token {
        return Err("desktop helper token mismatch".to_string());
    }
    let line =
        serde_json::to_string(&request).map_err(|err| format!("encode desktop request: {err}"))?;
    stream
        .write_all(format!("{line}\n").as_bytes())
        .map_err(|err| format!("send desktop request: {err}"))?;
    let mut response = String::new();
    reader
        .read_line(&mut response)
        .map_err(|err| format!("read desktop response: {err}"))?;
    serde_json::from_str(response.trim()).map_err(|err| format!("invalid desktop response: {err}"))
}

/// The desktop-helper entry point.
pub fn helper_main(port: u16, token: &str) -> Result<(), String> {
    if port == 0 || token.is_empty() {
        return Err("helper requires --port and --token".to_string());
    }
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .map_err(|err| format!("connect to desktop helper socket: {err}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .map_err(|err| format!("desktop helper read timeout: {err}"))?;
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .map_err(|err| format!("desktop helper write timeout: {err}"))?;
    stream
        .write_all(format!("{token}\n").as_bytes())
        .map_err(|err| format!("send desktop helper token: {err}"))?;
    let mut reader = BufReader::new(
        stream
            .try_clone()
            .map_err(|err| format!("clone desktop helper socket: {err}"))?,
    );
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|err| format!("read desktop request: {err}"))?;
    let request: DesktopRequest = serde_json::from_str(line.trim())
        .map_err(|err| format!("decode desktop request: {err}"))?;
    let response = match execute(&request) {
        Ok(response) => response,
        Err(err) => DesktopResponse {
            ok: false,
            error: Some(err),
            action: request.action.clone(),
            ..DesktopResponse::default()
        },
    };
    let encoded = serde_json::to_string(&response)
        .map_err(|err| format!("encode desktop response: {err}"))?;
    stream
        .write_all(format!("{encoded}\n").as_bytes())
        .map_err(|err| format!("send desktop response: {err}"))?;
    stream
        .flush()
        .map_err(|err| format!("flush desktop response: {err}"))?;
    Ok(())
}

#[cfg(windows)]
fn execute(request: &DesktopRequest) -> Result<DesktopResponse, String> {
    let action = request.action.trim().to_ascii_lowercase();
    match action.as_str() {
        "windows" => windows_list(),
        "window_focus" | "window_move" | "window_resize" | "window_minimize"
        | "window_maximize" | "window_restore" => window_control(request, &action),
        "clipboard_get" => clipboard_get(),
        "clipboard_set" => clipboard_set(request),
        "clipboard_clear" => clipboard_clear(),
        "uia_tree" => uia_tree(request),
        "uia_action" => uia_action(request),
        other => Err(format!(
            "unknown desktop action '{other}' (expected windows, window_*, clipboard_*, uia_tree, \
             or uia_action)"
        )),
    }
}

#[cfg(not(windows))]
fn execute(request: &DesktopRequest) -> Result<DesktopResponse, String> {
    Err(format!(
        "desktop action '{}' is only supported on Windows",
        request.action
    ))
}

#[cfg(windows)]
fn windows_list() -> Result<DesktopResponse, String> {
    use windows_sys::Win32::Foundation::{HWND, LPARAM, RECT};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClassNameW, GetForegroundWindow, GetWindowRect, GetWindowTextLengthW,
        GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible, IsZoomed,
    };

    #[allow(unsafe_op_in_unsafe_fn)]
    unsafe extern "system" fn callback(hwnd: HWND, lparam: LPARAM) -> i32 {
        let windows = &mut *(lparam as *mut Vec<WindowInfo>);
        if IsWindowVisible(hwnd) == 0 {
            return 1;
        }
        let mut rect: RECT = std::mem::zeroed();
        if GetWindowRect(hwnd, &mut rect) == 0 {
            return 1;
        }
        if rect.right <= rect.left || rect.bottom <= rect.top {
            return 1;
        }
        let length = GetWindowTextLengthW(hwnd);
        let mut title = vec![0u16; length.max(0) as usize + 1];
        let written = GetWindowTextW(hwnd, title.as_mut_ptr(), title.len() as i32);
        let title = String::from_utf16_lossy(&title[..written.max(0) as usize]);
        let mut class = vec![0u16; 256];
        let class_len = GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32);
        let class = String::from_utf16_lossy(&class[..class_len.max(0) as usize]);
        let mut process_id = 0u32;
        GetWindowThreadProcessId(hwnd, &mut process_id);
        let foreground = GetForegroundWindow() == hwnd;
        windows.push(WindowInfo {
            hwnd: hwnd as usize as u64,
            title,
            class_name: class,
            process_id,
            process_name: process_name(process_id),
            rect: RectInfo {
                left: rect.left,
                top: rect.top,
                right: rect.right,
                bottom: rect.bottom,
            },
            minimized: IsIconic(hwnd) != 0,
            maximized: IsZoomed(hwnd) != 0,
            foreground,
            visible: true,
        });
        1
    }

    let mut windows = Vec::new();
    unsafe {
        EnumWindows(
            Some(callback),
            &mut windows as *mut Vec<WindowInfo> as LPARAM,
        );
    }
    let nodes = windows.len();
    Ok(DesktopResponse {
        ok: true,
        action: "windows".to_string(),
        message: format!("{nodes} visible top-level window(s)."),
        windows,
        ..DesktopResponse::default()
    })
}

#[cfg(windows)]
fn window_control(request: &DesktopRequest, action: &str) -> Result<DesktopResponse, String> {
    use windows_sys::Win32::Foundation::{HWND, RECT};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, GetWindowRect, IsIconic, IsWindow, SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE,
        SWP_NOACTIVATE, SWP_NOZORDER, SetForegroundWindow, SetWindowPos, ShowWindow,
    };

    let hwnd = request
        .hwnd
        .ok_or_else(|| "hwnd is required for window actions".to_string())? as HWND;
    if unsafe { IsWindow(hwnd) } == 0 {
        return Err(format!(
            "window handle {} is not valid; call guest_window action=list again",
            request.hwnd.unwrap_or(0)
        ));
    }
    let mut rect: RECT = unsafe { std::mem::zeroed() };
    unsafe {
        GetWindowRect(hwnd, &mut rect);
    }
    let message = match action {
        "window_focus" => {
            if unsafe { IsIconic(hwnd) } != 0 {
                unsafe {
                    ShowWindow(hwnd, SW_RESTORE);
                }
            }
            let shown = unsafe { SetForegroundWindow(hwnd) };
            unsafe {
                BringWindowToTop(hwnd);
            }
            format!(
                "Focus request for window {} (SetForegroundWindow={shown}).",
                request.hwnd.unwrap_or(0)
            )
        }
        "window_minimize" => {
            unsafe {
                ShowWindow(hwnd, SW_MINIMIZE);
            }
            "Window minimized.".to_string()
        }
        "window_maximize" => {
            unsafe {
                ShowWindow(hwnd, SW_MAXIMIZE);
            }
            "Window maximized.".to_string()
        }
        "window_restore" => {
            unsafe {
                ShowWindow(hwnd, SW_RESTORE);
            }
            "Window restored.".to_string()
        }
        "window_move" => {
            let x = request
                .x
                .ok_or_else(|| "x is required for window_move".to_string())?;
            let y = request
                .y
                .ok_or_else(|| "y is required for window_move".to_string())?;
            let width = (rect.right - rect.left).max(1);
            let height = (rect.bottom - rect.top).max(1);
            let ok = unsafe {
                SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    x,
                    y,
                    width,
                    height,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                )
            };
            format!("Window move to ({x}, {y}): {ok}.")
        }
        "window_resize" => {
            let width = request
                .width
                .ok_or_else(|| "width is required for window_resize".to_string())?
                .max(1);
            let height = request
                .height
                .ok_or_else(|| "height is required for window_resize".to_string())?
                .max(1);
            let ok = unsafe {
                SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    rect.left,
                    rect.top,
                    width,
                    height,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                )
            };
            format!("Window resize to {width}x{height}: {ok}.")
        }
        other => return Err(format!("unsupported window action '{other}'")),
    };
    Ok(DesktopResponse {
        ok: true,
        action: action.to_string(),
        message,
        ..DesktopResponse::default()
    })
}

#[cfg(windows)]
fn clipboard_get() -> Result<DesktopResponse, String> {
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::DataExchange::{CloseClipboard, GetClipboardData};
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
    use windows_sys::Win32::System::Ole::CF_UNICODETEXT;

    open_clipboard()?;
    let result = (|| {
        let handle: HANDLE = unsafe { GetClipboardData(CF_UNICODETEXT as u32) };
        if handle.is_null() {
            return Ok(String::new());
        }
        let pointer = unsafe { GlobalLock(handle) };
        if pointer.is_null() {
            return Err("GlobalLock on clipboard data failed".to_string());
        }
        let units = unsafe { GlobalSize(handle) } / 2;
        let slice = unsafe { std::slice::from_raw_parts(pointer as *const u16, units) };
        let end = slice
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(slice.len());
        let text = String::from_utf16_lossy(&slice[..end]);
        unsafe {
            GlobalUnlock(handle);
        }
        Ok(text)
    })();
    unsafe {
        CloseClipboard();
    }
    let text = result?;
    Ok(DesktopResponse {
        ok: true,
        action: "clipboard_get".to_string(),
        message: format!("Clipboard text is {} bytes.", text.len()),
        text: Some(text),
        ..DesktopResponse::default()
    })
}

#[cfg(windows)]
fn clipboard_set(request: &DesktopRequest) -> Result<DesktopResponse, String> {
    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{
        GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock,
    };
    use windows_sys::Win32::System::Ole::CF_UNICODETEXT;

    let text = request
        .text
        .as_deref()
        .ok_or_else(|| "text is required for clipboard_set".to_string())?;
    if text.len() > 4 * 1024 * 1024 {
        return Err("clipboard text is limited to 4 MiB".to_string());
    }
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = wide.len() * 2;
    open_clipboard()?;
    let result = (|| {
        if unsafe { EmptyClipboard() } == 0 {
            return Err("EmptyClipboard failed".to_string());
        }
        let handle = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes) };
        if handle.is_null() {
            return Err("GlobalAlloc for clipboard text failed".to_string());
        }
        let pointer = unsafe { GlobalLock(handle) };
        if pointer.is_null() {
            unsafe {
                GlobalFree(handle);
            }
            return Err("GlobalLock for clipboard text failed".to_string());
        }
        unsafe {
            std::ptr::copy_nonoverlapping(wide.as_ptr(), pointer as *mut u16, wide.len());
            GlobalUnlock(handle);
        }
        if unsafe { SetClipboardData(CF_UNICODETEXT as u32, handle) }.is_null() {
            unsafe {
                GlobalFree(handle);
            }
            return Err("SetClipboardData failed".to_string());
        }
        Ok(())
    })();
    unsafe {
        CloseClipboard();
    }
    result?;
    Ok(DesktopResponse {
        ok: true,
        action: "clipboard_set".to_string(),
        message: format!("Clipboard text set ({} bytes).", text.len()),
        ..DesktopResponse::default()
    })
}

#[cfg(windows)]
fn clipboard_clear() -> Result<DesktopResponse, String> {
    use windows_sys::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard};
    open_clipboard()?;
    let result = if unsafe { EmptyClipboard() } == 0 {
        Err("EmptyClipboard failed".to_string())
    } else {
        Ok(())
    };
    unsafe {
        CloseClipboard();
    }
    result?;
    Ok(DesktopResponse {
        ok: true,
        action: "clipboard_clear".to_string(),
        message: "Clipboard cleared.".to_string(),
        ..DesktopResponse::default()
    })
}

#[cfg(windows)]
fn open_clipboard() -> Result<(), String> {
    use std::ptr::null_mut;
    use windows_sys::Win32::System::DataExchange::OpenClipboard;
    for _ in 0..10 {
        if unsafe { OpenClipboard(null_mut()) } != 0 {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err("OpenClipboard failed; another process may be holding the clipboard".to_string())
}

#[cfg(windows)]
fn uia_tree(request: &DesktopRequest) -> Result<DesktopResponse, String> {
    let _com = ComGuard::new()?;
    let automation = create_uia()?;
    let (label, root) = root_element(&automation, request)?;
    let walker = unsafe { automation.ControlViewWalker() }
        .map_err(|err| format!("get UIA control-view walker: {err}"))?;
    let max_nodes = request.max_nodes.unwrap_or(300).clamp(1, 400) as usize;
    let max_depth = request.max_depth.unwrap_or(10).min(24);
    let mut budget = UiaBudget {
        nodes: 0,
        max_nodes,
        truncated: false,
    };
    let node = unsafe { build_uia_node(&root, &label, "root", 0, max_depth, &walker, &mut budget) };
    Ok(DesktopResponse {
        ok: true,
        action: "uia_tree".to_string(),
        message: format!(
            "UIA tree root={}{}: {} node(s){}.",
            label,
            if request.max_depth.is_some() {
                format!(" depth<={max_depth}")
            } else {
                String::new()
            },
            budget.nodes,
            if budget.truncated {
                " (truncated by max_nodes)"
            } else {
                ""
            }
        ),
        tree: Some(node),
        nodes: budget.nodes,
        truncated: budget.truncated,
        ..DesktopResponse::default()
    })
}

#[cfg(windows)]
fn uia_action(request: &DesktopRequest) -> Result<DesktopResponse, String> {
    let _com = ComGuard::new()?;
    let automation = create_uia()?;
    let element_id = request
        .element
        .as_deref()
        .ok_or_else(|| "element is required for uia_action".to_string())?;
    let (label, path) = parse_element_id(element_id, request);
    let (root_label, root) = root_element_for_label(&automation, &label)?;
    let walker = unsafe { automation.ControlViewWalker() }
        .map_err(|err| format!("get UIA control-view walker: {err}"))?;
    let target = unsafe { find_uia_element(&root, &path, &walker) }?;
    let action = request
        .element_action
        .as_deref()
        .unwrap_or("invoke")
        .trim()
        .to_ascii_lowercase();
    unsafe {
        apply_uia_action(&target, &action, request.value.as_deref())?;
    }
    Ok(DesktopResponse {
        ok: true,
        action: "uia_action".to_string(),
        message: format!("UIA action '{action}' succeeded on {element_id} (root={root_label})."),
        ..DesktopResponse::default()
    })
}

#[cfg(windows)]
struct ComGuard {
    initialized: bool,
}

#[cfg(windows)]
impl ComGuard {
    fn new() -> Result<Self, String> {
        use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
        let result = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if result.is_err() {
            return Err(format!("CoInitializeEx failed: {result:?}"));
        }
        Ok(Self { initialized: true })
    }
}

#[cfg(windows)]
impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.initialized {
            unsafe {
                windows::Win32::System::Com::CoUninitialize();
            }
        }
    }
}

#[cfg(windows)]
fn create_uia() -> Result<windows::Win32::UI::Accessibility::IUIAutomation, String> {
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
    use windows::Win32::UI::Accessibility::CUIAutomation;
    unsafe {
        CoCreateInstance(
            &CUIAutomation,
            None::<&windows::core::IUnknown>,
            CLSCTX_INPROC_SERVER,
        )
        .map_err(|err| format!("create CUIAutomation: {err}"))
    }
}

#[cfg(windows)]
fn root_element(
    automation: &windows::Win32::UI::Accessibility::IUIAutomation,
    request: &DesktopRequest,
) -> Result<
    (
        String,
        windows::Win32::UI::Accessibility::IUIAutomationElement,
    ),
    String,
> {
    let root = request
        .root
        .as_deref()
        .unwrap_or("foreground")
        .trim()
        .to_ascii_lowercase();
    if let Some(hwnd) = request.hwnd {
        return root_element_for_label(automation, &format!("hwnd:{hwnd}"));
    }
    match root.as_str() {
        "desktop" => root_element_for_label(automation, "desktop"),
        "foreground" | "" => root_element_for_label(automation, "foreground"),
        other if other.starts_with("hwnd:") => root_element_for_label(automation, other),
        other => Err(format!(
            "unsupported UIA root '{other}' (use foreground, desktop, or hwnd)"
        )),
    }
}

#[cfg(windows)]
fn root_element_for_label(
    automation: &windows::Win32::UI::Accessibility::IUIAutomation,
    label: &str,
) -> Result<
    (
        String,
        windows::Win32::UI::Accessibility::IUIAutomationElement,
    ),
    String,
> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
    unsafe {
        if label == "desktop" {
            let root = automation
                .GetRootElement()
                .map_err(|err| format!("UIA GetRootElement: {err}"))?;
            return Ok(("desktop".to_string(), root));
        }
        if label == "foreground" {
            let hwnd = GetForegroundWindow();
            if hwnd.0.is_null() {
                return Err("there is no foreground window for UIA".to_string());
            }
            let root = automation
                .ElementFromHandle(hwnd)
                .map_err(|err| format!("UIA ElementFromHandle(foreground): {err}"))?;
            return Ok(("foreground".to_string(), root));
        }
        if let Some(value) = label.strip_prefix("hwnd:") {
            let hwnd: u64 = value
                .parse()
                .map_err(|_| format!("invalid hwnd in UIA root '{label}'"))?;
            let root = automation
                .ElementFromHandle(HWND(hwnd as *mut std::ffi::c_void))
                .map_err(|err| format!("UIA ElementFromHandle({hwnd}): {err}"))?;
            return Ok((label.to_string(), root));
        }
    }
    Err(format!("unsupported UIA root '{label}'"))
}

#[cfg(windows)]
struct UiaBudget {
    nodes: usize,
    max_nodes: usize,
    truncated: bool,
}

#[cfg(windows)]
#[allow(unsafe_op_in_unsafe_fn)]
unsafe fn build_uia_node(
    element: &windows::Win32::UI::Accessibility::IUIAutomationElement,
    root_label: &str,
    path: &str,
    depth: u32,
    max_depth: u32,
    walker: &windows::Win32::UI::Accessibility::IUIAutomationTreeWalker,
    budget: &mut UiaBudget,
) -> UiaNode {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::Accessibility::{IUIAutomationValuePattern, UIA_ValuePatternId};

    budget.nodes += 1;
    let id = format!("{root_label}|{path}");
    let control_type_id = element
        .CurrentControlType()
        .map(|value| value.0)
        .unwrap_or(0);
    let control_type = element
        .CurrentLocalizedControlType()
        .map(|value| value.to_string())
        .unwrap_or_default();
    let password = element
        .CurrentIsPassword()
        .map(|value| value.as_bool())
        .unwrap_or(false);
    let value = if password {
        None
    } else {
        element
            .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
            .ok()
            .and_then(|pattern| pattern.CurrentValue().ok())
            .map(|value| value.to_string())
    };
    let rect: RECT = element.CurrentBoundingRectangle().unwrap_or(RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    });
    let mut node = UiaNode {
        id,
        name: element
            .CurrentName()
            .map(|value| value.to_string())
            .unwrap_or_default(),
        control_type,
        control_type_id,
        class_name: element
            .CurrentClassName()
            .map(|value| value.to_string())
            .unwrap_or_default(),
        automation_id: element
            .CurrentAutomationId()
            .map(|value| value.to_string())
            .unwrap_or_default(),
        rect: RectInfo {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: rect.bottom,
        },
        enabled: element
            .CurrentIsEnabled()
            .map(|value| value.as_bool())
            .unwrap_or(false),
        offscreen: element
            .CurrentIsOffscreen()
            .map(|value| value.as_bool())
            .unwrap_or(false),
        focused: element
            .CurrentHasKeyboardFocus()
            .map(|value| value.as_bool())
            .unwrap_or(false),
        keyboard_focusable: element
            .CurrentIsKeyboardFocusable()
            .map(|value| value.as_bool())
            .unwrap_or(false),
        password,
        value,
        children: Vec::new(),
    };
    if depth < max_depth && budget.nodes < budget.max_nodes {
        let mut child = walker.GetFirstChildElement(element).ok();
        let mut index = 0usize;
        while let Some(child_element) = child {
            if budget.nodes >= budget.max_nodes {
                budget.truncated = true;
                break;
            }
            let child_path = format!("{path}/{index}");
            node.children.push(build_uia_node(
                &child_element,
                root_label,
                &child_path,
                depth + 1,
                max_depth,
                walker,
                budget,
            ));
            index += 1;
            child = walker.GetNextSiblingElement(&child_element).ok();
        }
    } else if depth < max_depth {
        budget.truncated = true;
    }
    node
}

#[cfg(windows)]
fn parse_element_id(value: &str, request: &DesktopRequest) -> (String, String) {
    if let Some((root, path)) = value.split_once('|') {
        return (root.to_string(), path.to_string());
    }
    (
        request
            .root
            .clone()
            .unwrap_or_else(|| "foreground".to_string()),
        value.to_string(),
    )
}

#[cfg(windows)]
#[allow(unsafe_op_in_unsafe_fn)]
unsafe fn find_uia_element(
    root: &windows::Win32::UI::Accessibility::IUIAutomationElement,
    path: &str,
    walker: &windows::Win32::UI::Accessibility::IUIAutomationTreeWalker,
) -> Result<windows::Win32::UI::Accessibility::IUIAutomationElement, String> {
    let path = path.trim();
    if path.is_empty() || path == "root" {
        return Ok(root.clone());
    }
    let mut current = root.clone();
    for segment in path.trim_start_matches("root/").split('/') {
        let index: usize = segment
            .parse()
            .map_err(|_| format!("invalid UIA element path segment '{segment}'"))?;
        let mut child = walker
            .GetFirstChildElement(&current)
            .map_err(|_| format!("UIA element path '{path}' no longer exists; re-observe"))?;
        for _ in 0..index {
            child = walker
                .GetNextSiblingElement(&child)
                .map_err(|_| format!("UIA element path '{path}' no longer exists; re-observe"))?;
        }
        current = child;
    }
    Ok(current)
}

#[cfg(windows)]
#[allow(unsafe_op_in_unsafe_fn)]
unsafe fn apply_uia_action(
    element: &windows::Win32::UI::Accessibility::IUIAutomationElement,
    action: &str,
    value: Option<&str>,
) -> Result<(), String> {
    use windows::Win32::UI::Accessibility::{
        IUIAutomationExpandCollapsePattern, IUIAutomationInvokePattern,
        IUIAutomationScrollItemPattern, IUIAutomationSelectionItemPattern,
        IUIAutomationTogglePattern, IUIAutomationValuePattern, UIA_ExpandCollapsePatternId,
        UIA_InvokePatternId, UIA_ScrollItemPatternId, UIA_SelectionItemPatternId,
        UIA_TogglePatternId, UIA_ValuePatternId,
    };
    use windows::core::BSTR;
    match action {
        "focus" => element
            .SetFocus()
            .map_err(|err| format!("UIA SetFocus: {err}")),
        "invoke" => element
            .GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
            .map_err(|err| format!("element does not support InvokePattern: {err}"))?
            .Invoke()
            .map_err(|err| format!("UIA InvokePattern.Invoke: {err}")),
        "set_value" => {
            let value = value.ok_or_else(|| "value is required for set_value".to_string())?;
            element
                .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                .map_err(|err| format!("element does not support ValuePattern: {err}"))?
                .SetValue(&BSTR::from(value))
                .map_err(|err| format!("UIA ValuePattern.SetValue: {err}"))
        }
        "select" => element
            .GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
            .map_err(|err| format!("element does not support SelectionItemPattern: {err}"))?
            .Select()
            .map_err(|err| format!("UIA SelectionItemPattern.Select: {err}")),
        "expand" => element
            .GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId)
            .map_err(|err| format!("element does not support ExpandCollapsePattern: {err}"))?
            .Expand()
            .map_err(|err| format!("UIA ExpandCollapsePattern.Expand: {err}")),
        "collapse" => element
            .GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId)
            .map_err(|err| format!("element does not support ExpandCollapsePattern: {err}"))?
            .Collapse()
            .map_err(|err| format!("UIA ExpandCollapsePattern.Collapse: {err}")),
        "toggle" => element
            .GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
            .map_err(|err| format!("element does not support TogglePattern: {err}"))?
            .Toggle()
            .map_err(|err| format!("UIA TogglePattern.Toggle: {err}")),
        "scroll_into_view" => element
            .GetCurrentPatternAs::<IUIAutomationScrollItemPattern>(UIA_ScrollItemPatternId)
            .map_err(|err| format!("element does not support ScrollItemPattern: {err}"))?
            .ScrollIntoView()
            .map_err(|err| format!("UIA ScrollItemPattern.ScrollIntoView: {err}")),
        other => Err(format!(
            "unsupported UIA element action '{other}' (use invoke, set_value, focus, select, \
             expand, collapse, toggle, or scroll_into_view)"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_response_round_trips() {
        let response = DesktopResponse {
            ok: true,
            message: "one window".to_string(),
            windows: vec![WindowInfo {
                hwnd: 42,
                title: "Notepad".to_string(),
                process_id: 7,
                ..WindowInfo::default()
            }],
            nodes: 1,
            ..DesktopResponse::default()
        };
        let encoded = serde_json::to_string(&response).unwrap();
        let decoded: DesktopResponse = serde_json::from_str(&encoded).unwrap();
        assert!(decoded.ok);
        assert_eq!(decoded.windows[0].hwnd, 42);
        assert_eq!(decoded.nodes, 1);
    }

    #[cfg(windows)]
    #[test]
    fn element_ids_carry_their_root() {
        let request = DesktopRequest::default();
        let (root, path) = parse_element_id("desktop|root/2/1", &request);
        assert_eq!(root, "desktop");
        assert_eq!(path, "root/2/1");
        let (root, path) = parse_element_id("root/0", &request);
        assert_eq!(root, "foreground");
        assert_eq!(path, "root/0");
    }
}
