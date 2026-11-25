//! Interactive-session desktop input.
//!
//! The HTTP agent usually runs as a SYSTEM scheduled task in Session 0. A
//! short-lived helper is launched in the active user session with
//! `WTSQueryUserToken` + `CreateProcessAsUser`; the helper performs the actual
//! `SendInput` call. The agent and helper exchange one JSON line over a
//! loopback socket with a random token.

use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct InputRequest {
    pub action: String,
    #[serde(default)]
    pub x: Option<i32>,
    #[serde(default)]
    pub y: Option<i32>,
    #[serde(default)]
    pub button: Option<String>,
    #[serde(default)]
    pub delta: Option<i32>,
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub clicks: Option<u32>,
    #[serde(default)]
    pub to_x: Option<i32>,
    #[serde(default)]
    pub to_y: Option<i32>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub repeat: Option<u32>,
    #[serde(default)]
    pub direction: Option<String>,
    #[serde(default)]
    pub amount: Option<i32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InputResponse {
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

#[derive(Clone, Debug)]
pub struct InputOutcome {
    pub session: u32,
    pub message: String,
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub width: Option<i32>,
    pub height: Option<i32>,
}

fn input_budget_ms(request: &InputRequest) -> u64 {
    let duration = request.duration_ms.unwrap_or(0);
    let action = request.action.trim().to_ascii_lowercase();
    let budget = match action.as_str() {
        "key" => duration.saturating_mul(u64::from(request.repeat.unwrap_or(1))),
        "drag" | "hold_key" | "wait" => duration,
        _ => 0,
    };
    budget.min(300_000)
}

/// Run one input operation in the active interactive session.
pub async fn inject(request: InputRequest) -> Result<InputOutcome, String> {
    let action_seconds = input_budget_ms(&request) / 1000;
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .map_err(|err| format!("bind input helper socket: {err}"))?;
    let port = listener
        .local_addr()
        .map_err(|err| format!("input helper address: {err}"))?
        .port();
    let token = uuid::Uuid::new_v4().simple().to_string();
    let session = spawn_helper(port, &token)?;
    listener
        .set_nonblocking(true)
        .map_err(|err| format!("configure input helper socket: {err}"))?;

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                if std::time::Instant::now() >= deadline {
                    return Err("input helper did not connect within 10s".to_string());
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(err) => return Err(format!("accept input helper: {err}")),
        }
    };
    stream
        .set_nonblocking(false)
        .map_err(|err| format!("configure input helper socket: {err}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(15 + action_seconds.min(300))))
        .map_err(|err| format!("input helper timeout: {err}"))?;
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .map_err(|err| format!("input helper timeout: {err}"))?;

    let mut reader = BufReader::new(
        stream
            .try_clone()
            .map_err(|err| format!("clone input helper socket: {err}"))?,
    );
    let mut hello = String::new();
    reader
        .read_line(&mut hello)
        .map_err(|err| format!("read input helper token: {err}"))?;
    if hello.trim() != token {
        return Err("input helper token mismatch".to_string());
    }
    let line =
        serde_json::to_string(&request).map_err(|err| format!("encode input request: {err}"))?;
    stream
        .write_all(format!("{line}\n").as_bytes())
        .map_err(|err| format!("send input request: {err}"))?;
    let mut response = String::new();
    reader
        .read_line(&mut response)
        .map_err(|err| format!("read input response: {err}"))?;
    let response: InputResponse = serde_json::from_str(response.trim())
        .map_err(|err| format!("invalid input response: {err}"))?;
    if !response.ok {
        return Err(response
            .error
            .unwrap_or_else(|| "input helper failed".to_string()));
    }
    Ok(InputOutcome {
        session: response.session.max(session),
        message: response.message.unwrap_or_else(|| "input sent".to_string()),
        x: response.x,
        y: response.y,
        width: response.width,
        height: response.height,
    })
}

/// The helper entry point. It connects back to the agent, performs one
/// operation, and exits.
pub fn helper_main(port: u16, token: &str) -> Result<(), String> {
    if port == 0 || token.is_empty() {
        return Err("helper requires --port and --token".to_string());
    }
    enable_dpi_awareness();
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .map_err(|err| format!("connect to agent helper socket: {err}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .map_err(|err| format!("helper read timeout: {err}"))?;
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .map_err(|err| format!("helper write timeout: {err}"))?;
    stream
        .write_all(format!("{token}\n").as_bytes())
        .map_err(|err| format!("send helper token: {err}"))?;
    let mut reader = BufReader::new(
        stream
            .try_clone()
            .map_err(|err| format!("clone helper socket: {err}"))?,
    );
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|err| format!("read input request: {err}"))?;
    let request: InputRequest =
        serde_json::from_str(line.trim()).map_err(|err| format!("decode input request: {err}"))?;
    let session = current_session_id().unwrap_or(0);
    let result = perform(&request);
    let (x, y, width, height) = cursor_and_screen();
    let message = match request.action.trim().to_ascii_lowercase().as_str() {
        "cursor_position" => "cursor position".to_string(),
        "wait" => "waited".to_string(),
        _ => "input sent".to_string(),
    };
    let response = match result {
        Ok(()) => InputResponse {
            ok: true,
            session,
            message: Some(message),
            x,
            y,
            width,
            height,
            error: None,
        },
        Err(err) => InputResponse {
            ok: false,
            session,
            message: None,
            x,
            y,
            width,
            height,
            error: Some(err),
        },
    };
    let encoded =
        serde_json::to_string(&response).map_err(|err| format!("encode input response: {err}"))?;
    stream
        .write_all(format!("{encoded}\n").as_bytes())
        .map_err(|err| format!("send input response: {err}"))?;
    Ok(())
}

#[cfg(windows)]
fn spawn_helper(port: u16, token: &str) -> Result<u32, String> {
    spawn_helper_mode("--input-helper", port, token)
}

/// Start one helper in the active interactive session (or directly when the
/// agent itself is already running there).
pub(crate) fn spawn_helper_mode(helper_arg: &str, port: u16, token: &str) -> Result<u32, String> {
    use std::os::windows::process::CommandExt;
    let exe = std::env::current_exe().map_err(|err| format!("current exe: {err}"))?;
    let session = current_session_id().unwrap_or(0);
    if session != 0 {
        let mut command = std::process::Command::new(&exe);
        command.args([helper_arg, "--port", &port.to_string(), "--token", token]);
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        command
            .spawn()
            .map_err(|err| format!("start {helper_arg} helper: {err}"))?;
        return Ok(session);
    }
    launch_in_active_session(&exe, helper_arg, port, token)
}

#[cfg(not(windows))]
pub(crate) fn spawn_helper_mode(
    _helper_arg: &str,
    _port: u16,
    _token: &str,
) -> Result<u32, String> {
    Err("desktop helpers are only supported on Windows".to_string())
}

#[cfg(windows)]
pub(crate) fn current_session_id() -> Option<u32> {
    use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    let mut session = 0u32;
    unsafe {
        if ProcessIdToSessionId(std::process::id(), &mut session) != 0 {
            Some(session)
        } else {
            None
        }
    }
}

pub(crate) fn enable_dpi_awareness() {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::UI::HiDpi::{
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
        };
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

#[cfg(windows)]
fn launch_in_active_session(
    exe: &std::path::Path,
    helper_arg: &str,
    port: u16,
    token: &str,
) -> Result<u32, String> {
    use std::ffi::c_void;
    use std::mem::{size_of, zeroed};
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::Environment::{
        CreateEnvironmentBlock, DestroyEnvironmentBlock,
    };
    use windows_sys::Win32::System::RemoteDesktop::{
        WTS_SESSION_INFOW, WTSActive, WTSEnumerateSessionsW, WTSFreeMemory,
        WTSGetActiveConsoleSessionId, WTSQueryUserToken,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW, PROCESS_INFORMATION,
        STARTF_USESHOWWINDOW, STARTUPINFOW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

    let mut sessions: *mut WTS_SESSION_INFOW = null_mut();
    let mut count = 0u32;
    let enumerated = unsafe { WTSEnumerateSessionsW(null_mut(), 0, 1, &mut sessions, &mut count) };
    if enumerated == 0 {
        return Err("WTSEnumerateSessionsW failed".to_string());
    }
    let console = unsafe { WTSGetActiveConsoleSessionId() };
    let mut candidates = Vec::new();
    for index in 0..count as usize {
        let session = unsafe { &*sessions.add(index) };
        if session.State == WTSActive && session.SessionId != 0 {
            candidates.push(session.SessionId);
        }
    }
    unsafe {
        WTSFreeMemory(sessions as *mut c_void);
    }
    candidates.sort_by_key(|id| if *id == console { 0 } else { 1 });
    if candidates.is_empty() {
        return Err("no active interactive session; log in and unlock the guest".to_string());
    }

    let mut last_error = String::new();
    for session in candidates {
        let mut token_handle: HANDLE = null_mut();
        if unsafe { WTSQueryUserToken(session, &mut token_handle) } == 0 {
            last_error = format!("WTSQueryUserToken({session}) failed");
            continue;
        }
        let mut environment: *mut c_void = null_mut();
        let environment_ok =
            unsafe { CreateEnvironmentBlock(&mut environment, token_handle, 0) } != 0;
        let exe_wide = wide(exe.as_os_str());
        let command_text = format!(
            "\"{}\" {} --port {} --token {}",
            exe.display(),
            helper_arg,
            port,
            token
        );
        let mut command_line = wide(std::ffi::OsStr::new(&command_text));
        let mut desktop = wide(std::ffi::OsStr::new("winsta0\\default"));
        let mut startup: STARTUPINFOW = unsafe { zeroed() };
        startup.cb = size_of::<STARTUPINFOW>() as u32;
        startup.lpDesktop = desktop.as_mut_ptr();
        startup.dwFlags = STARTF_USESHOWWINDOW;
        startup.wShowWindow = SW_HIDE as u16;
        let mut process: PROCESS_INFORMATION = unsafe { zeroed() };
        let created = unsafe {
            CreateProcessAsUserW(
                token_handle,
                exe_wide.as_ptr(),
                command_line.as_mut_ptr(),
                null_mut(),
                null_mut(),
                0,
                CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW,
                if environment_ok {
                    environment
                } else {
                    null_mut()
                },
                null_mut(),
                &startup,
                &mut process,
            )
        };
        if environment_ok {
            unsafe {
                DestroyEnvironmentBlock(environment);
            }
        }
        unsafe {
            CloseHandle(token_handle);
        }
        if created != 0 {
            unsafe {
                CloseHandle(process.hThread);
                CloseHandle(process.hProcess);
            }
            return Ok(session);
        }
        last_error = format!("CreateProcessAsUserW({session}) failed");
    }
    Err(if last_error.is_empty() {
        "could not launch an input helper in the active session".to_string()
    } else {
        format!("{last_error}; log in and unlock the guest, or run the agent interactively")
    })
}

#[cfg(windows)]
fn wide(value: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    value.encode_wide().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
fn perform(request: &InputRequest) -> Result<(), String> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP,
        KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_MOVE,
        MOUSEEVENTF_WHEEL, MOUSEINPUT, VIRTUAL_KEY, VK_RETURN, VK_TAB,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

    let action = request.action.trim().to_ascii_lowercase();
    let width = unsafe { GetSystemMetrics(SM_CXSCREEN) }.max(1);
    let height = unsafe { GetSystemMetrics(SM_CYSCREEN) }.max(1);
    let point = || -> Result<(i32, i32), String> {
        let x = request.x.ok_or_else(|| "x is required".to_string())?;
        let y = request.y.ok_or_else(|| "y is required".to_string())?;
        Ok((x.clamp(0, width - 1), y.clamp(0, height - 1)))
    };
    let mouse = |dx: i32, dy: i32, flags: u32, data: u32| INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: windows_sys::Win32::UI::Input::KeyboardAndMouse::INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    let absolute = |x: i32, y: i32| -> (i32, i32) {
        (
            ((x as i64) * 65535 / (width as i64 - 1).max(1)) as i32,
            ((y as i64) * 65535 / (height as i64 - 1).max(1)) as i32,
        )
    };
    let key_input = |vk: VIRTUAL_KEY, flags: KEYBD_EVENT_FLAGS, scan: u16| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: windows_sys::Win32::UI::Input::KeyboardAndMouse::INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    let send = |inputs: &[INPUT]| send_inputs(inputs);

    match action.as_str() {
        "move" => {
            let (x, y) = point()?;
            let (dx, dy) = absolute(x, y);
            send(&[mouse(dx, dy, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE, 0)])
        }
        "click" | "double_click" | "triple_click" | "right_click" | "middle_click" => {
            let (x, y) = point()?;
            let (dx, dy) = absolute(x, y);
            let (down, up) = match action.as_str() {
                "right_click" => mouse_button_flags(Some("right"))?,
                "middle_click" => mouse_button_flags(Some("middle"))?,
                _ => mouse_button_flags(request.button.as_deref())?,
            };
            let clicks = match action.as_str() {
                "double_click" => 2,
                "triple_click" => 3,
                _ => request.clicks.unwrap_or(1).clamp(1, 3),
            };
            let mut inputs = vec![mouse(dx, dy, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE, 0)];
            for _ in 0..clicks {
                inputs.push(mouse(0, 0, down, 0));
                inputs.push(mouse(0, 0, up, 0));
            }
            send(&inputs)
        }
        "mouse_down" | "mouse_up" => {
            let (x, y) = point()?;
            let (dx, dy) = absolute(x, y);
            let (down, up) = mouse_button_flags(request.button.as_deref())?;
            let flag = if action == "mouse_down" { down } else { up };
            send(&[
                mouse(dx, dy, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE, 0),
                mouse(0, 0, flag, 0),
            ])
        }
        "drag" => {
            let (start_x, start_y) = point()?;
            let end_x = request
                .to_x
                .ok_or_else(|| "to_x is required for drag".to_string())?
                .clamp(0, width - 1);
            let end_y = request
                .to_y
                .ok_or_else(|| "to_y is required for drag".to_string())?
                .clamp(0, height - 1);
            let duration = request.duration_ms.unwrap_or(300).min(60_000);
            let steps = if duration == 0 { 1 } else { 20 };
            let delay = duration / steps;
            let (down, up) = mouse_button_flags(request.button.as_deref())?;
            let (dx, dy) = absolute(start_x, start_y);
            send(&[mouse(dx, dy, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE, 0)])?;
            send(&[mouse(0, 0, down, 0)])?;
            for step in 1..=steps {
                let x =
                    start_x as i64 + (end_x as i64 - start_x as i64) * step as i64 / steps as i64;
                let y =
                    start_y as i64 + (end_y as i64 - start_y as i64) * step as i64 / steps as i64;
                let (dx, dy) = absolute(x as i32, y as i32);
                send(&[mouse(dx, dy, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE, 0)])?;
                if delay > 0 && step < steps {
                    std::thread::sleep(Duration::from_millis(delay));
                }
            }
            send(&[mouse(0, 0, up, 0)])
        }
        "wheel" => {
            let mut inputs = Vec::new();
            if request.x.is_some() || request.y.is_some() {
                let (x, y) = point()?;
                let (dx, dy) = absolute(x, y);
                inputs.push(mouse(dx, dy, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE, 0));
            }
            let delta = request.delta.unwrap_or(120).clamp(-1200, 1200);
            inputs.push(mouse(0, 0, MOUSEEVENTF_WHEEL, delta as u32));
            send(&inputs)
        }
        "scroll" => {
            let direction = request
                .direction
                .as_deref()
                .unwrap_or("down")
                .trim()
                .to_ascii_lowercase();
            let amount = request.amount.unwrap_or(3).clamp(1, 100);
            let (flags, delta) = match direction.as_str() {
                "up" => (MOUSEEVENTF_WHEEL, amount * 120),
                "down" => (MOUSEEVENTF_WHEEL, -amount * 120),
                "left" => (MOUSEEVENTF_HWHEEL, -amount * 120),
                "right" => (MOUSEEVENTF_HWHEEL, amount * 120),
                other => {
                    return Err(format!(
                        "unsupported scroll direction '{other}' (use up, down, left, or right)"
                    ));
                }
            };
            let mut inputs = Vec::new();
            if request.x.is_some() || request.y.is_some() {
                let (x, y) = point()?;
                let (dx, dy) = absolute(x, y);
                inputs.push(mouse(dx, dy, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE, 0));
            }
            inputs.push(mouse(0, 0, flags, delta as u32));
            send(&inputs)
        }
        "key" => {
            let key = request
                .key
                .as_deref()
                .ok_or_else(|| "key is required".to_string())?;
            let repeat = request.repeat.unwrap_or(1).clamp(1, 100);
            let delay = request.duration_ms.unwrap_or(0).min(1000);
            for index in 0..repeat {
                send_key_combo(key)?;
                if index + 1 < repeat && delay > 0 {
                    std::thread::sleep(Duration::from_millis(delay));
                }
            }
            Ok(())
        }
        "hold_key" => {
            let key = request
                .key
                .as_deref()
                .ok_or_else(|| "key is required".to_string())?;
            let hold = request.duration_ms.unwrap_or(500).clamp(1, 300_000);
            send_key_combo_hold(key, hold)
        }
        "wait" => {
            let duration = request.duration_ms.unwrap_or(1000).clamp(1, 300_000);
            std::thread::sleep(Duration::from_millis(duration));
            Ok(())
        }
        "cursor_position" => Ok(()),
        "text" => {
            let text = request
                .text
                .as_deref()
                .ok_or_else(|| "text is required".to_string())?;
            let mut inputs = Vec::new();
            for ch in text.chars() {
                match ch {
                    '\n' | '\r' => {
                        inputs.push(key_input(VK_RETURN, 0, 0));
                        inputs.push(key_input(VK_RETURN, KEYEVENTF_KEYUP, 0));
                    }
                    '\t' => {
                        inputs.push(key_input(VK_TAB, 0, 0));
                        inputs.push(key_input(VK_TAB, KEYEVENTF_KEYUP, 0));
                    }
                    _ => {
                        let mut units = [0u16; 2];
                        for unit in ch.encode_utf16(&mut units) {
                            inputs.push(key_input(0, KEYEVENTF_UNICODE, *unit));
                            inputs.push(key_input(0, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP, *unit));
                        }
                    }
                }
            }
            send(&inputs)
        }
        other => Err(format!("unknown input action '{other}'")),
    }
}

#[cfg(windows)]
fn send_inputs(
    inputs: &[windows_sys::Win32::UI::Input::KeyboardAndMouse::INPUT],
) -> Result<(), String> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{INPUT, SendInput};
    if inputs.is_empty() {
        return Ok(());
    }
    let sent = unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            std::mem::size_of::<INPUT>() as i32,
        )
    };
    if sent == inputs.len() as u32 {
        Ok(())
    } else {
        Err("SendInput was rejected (desktop locked, secure desktop, or UIPI)".to_string())
    }
}

#[cfg(windows)]
fn mouse_button_flags(button: Option<&str>) -> Result<(u32, u32), String> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
        MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    };
    let button = button.unwrap_or("left").trim().to_ascii_lowercase();
    match button.as_str() {
        "" | "left" => Ok((MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP)),
        "right" => Ok((MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP)),
        "middle" => Ok((MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP)),
        other => Err(format!(
            "unsupported mouse button '{other}' (use left, right, or middle)"
        )),
    }
}

#[cfg(windows)]
fn cursor_and_screen() -> (Option<i32>, Option<i32>, Option<i32>, Option<i32>) {
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetCursorPos, GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN,
    };
    let width = unsafe { GetSystemMetrics(SM_CXSCREEN) }.max(1);
    let height = unsafe { GetSystemMetrics(SM_CYSCREEN) }.max(1);
    let mut point = POINT { x: 0, y: 0 };
    if unsafe { GetCursorPos(&mut point) } != 0 {
        (Some(point.x), Some(point.y), Some(width), Some(height))
    } else {
        (None, None, Some(width), Some(height))
    }
}

#[cfg(windows)]
fn send_key_combo(combo: &str) -> Result<(), String> {
    let (down, up) = key_combo_events(combo)?;
    let mut inputs = down;
    inputs.extend(up);
    send_inputs(&inputs)
}

#[cfg(windows)]
fn send_key_combo_hold(combo: &str, hold_ms: u64) -> Result<(), String> {
    let (down, up) = key_combo_events(combo)?;
    send_inputs(&down)?;
    std::thread::sleep(Duration::from_millis(hold_ms));
    send_inputs(&up)
}

#[cfg(windows)]
fn key_combo_events(
    combo: &str,
) -> Result<
    (
        Vec<windows_sys::Win32::UI::Input::KeyboardAndMouse::INPUT>,
        Vec<windows_sys::Win32::UI::Input::KeyboardAndMouse::INPUT>,
    ),
    String,
> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        KEYEVENTF_KEYUP, VK_CONTROL, VK_LWIN, VK_MENU, VK_SHIFT,
    };
    let mut parts: Vec<&str> = combo
        .split('+')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    if parts.is_empty() {
        return Err("empty key combination".to_string());
    }
    let key_name = parts.pop().unwrap();
    let mut modifiers = Vec::new();
    for modifier in parts {
        modifiers.push(match modifier.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => VK_CONTROL,
            "shift" => VK_SHIFT,
            "alt" => VK_MENU,
            "win" | "windows" => VK_LWIN,
            other => return Err(format!("unknown modifier '{other}'")),
        });
    }
    let key = key_vk(key_name)?;
    let mut down = Vec::new();
    let mut up = Vec::new();
    for modifier in &modifiers {
        down.push(key_event(*modifier, 0));
    }
    down.push(key_event(key, 0));
    up.push(key_event(key, KEYEVENTF_KEYUP));
    for modifier in modifiers.iter().rev() {
        up.push(key_event(*modifier, KEYEVENTF_KEYUP));
    }
    Ok((down, up))
}

#[cfg(windows)]
fn key_event(
    vk: windows_sys::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY,
    flags: u32,
) -> windows_sys::Win32::UI::Input::KeyboardAndMouse::INPUT {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{INPUT, INPUT_KEYBOARD, KEYBDINPUT};
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: windows_sys::Win32::UI::Input::KeyboardAndMouse::INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

#[cfg(windows)]
fn key_vk(
    name: &str,
) -> Result<windows_sys::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY, String> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
    let lower = name.to_ascii_lowercase();
    let vk = match lower.as_str() {
        "enter" | "return" => VK_RETURN,
        "tab" => VK_TAB,
        "esc" | "escape" => VK_ESCAPE,
        "space" => VK_SPACE,
        "backspace" | "back" => VK_BACK,
        "delete" | "del" => VK_DELETE,
        "home" => VK_HOME,
        "end" => VK_END,
        "pageup" | "prior" => VK_PRIOR,
        "pagedown" | "next" => VK_NEXT,
        "left" => VK_LEFT,
        "right" => VK_RIGHT,
        "up" => VK_UP,
        "down" => VK_DOWN,
        "ctrl" | "control" => VK_CONTROL,
        "shift" => VK_SHIFT,
        "alt" => VK_MENU,
        "win" | "windows" => VK_LWIN,
        _ if lower.len() == 1 => {
            let ch = lower.as_bytes()[0];
            match ch {
                b'a'..=b'z' => ch as u16 - b'a' as u16 + VK_A,
                b'0'..=b'9' => ch as u16 - b'0' as u16 + VK_0,
                _ => return Err(format!("unsupported key '{name}'")),
            }
        }
        _ if lower.starts_with('f') && lower[1..].parse::<u8>().is_ok() => {
            let number = lower[1..].parse::<u16>().unwrap_or(0);
            if (1..=24).contains(&number) {
                VK_F1 + number - 1
            } else {
                return Err(format!("unsupported function key '{name}'"));
            }
        }
        _ => return Err(format!("unsupported key '{name}'")),
    };
    Ok(vk)
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
        MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    };

    #[test]
    fn mouse_button_flags_cover_all_buttons() {
        assert_eq!(
            mouse_button_flags(None).unwrap(),
            (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP)
        );
        assert_eq!(
            mouse_button_flags(Some("right")).unwrap(),
            (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP)
        );
        assert_eq!(
            mouse_button_flags(Some("middle")).unwrap(),
            (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP)
        );
    }

    #[test]
    fn mouse_button_flags_reject_unknown_button() {
        assert!(mouse_button_flags(Some("fourth")).is_err());
    }

    #[test]
    fn key_names_include_modifiers_and_letters() {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_A, VK_CONTROL, VK_F4};
        assert_eq!(key_vk("ctrl").unwrap(), VK_CONTROL);
        assert_eq!(key_vk("a").unwrap(), VK_A);
        assert_eq!(key_vk("f4").unwrap(), VK_F4);
        assert!(key_vk("not-a-key").is_err());
    }
}
