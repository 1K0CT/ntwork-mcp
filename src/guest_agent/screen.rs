//! Interactive-session screen capture for the self-contained guest agent.
//!
//! A SYSTEM agent in Session 0 cannot capture the user's desktop. The agent
//! launches a short-lived helper in the active session, which captures the
//! primary display with GDI, encodes it, and returns one JSON header followed
//! by the image bytes.

use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

use crate::input::{current_session_id, enable_dpi_awareness, spawn_helper_mode};

const MAX_CAPTURE_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize, Default)]
pub struct ScreenRequest {
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub quality: Option<u8>,
}

#[derive(Clone, Debug, Deserialize, Serialize, Default)]
pub struct ScreenMeta {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub error: Option<String>,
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

/// Capture the primary guest display through a helper in the active session.
pub async fn capture(request: ScreenRequest) -> Result<(Vec<u8>, ScreenMeta), String> {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .map_err(|err| format!("bind screen helper socket: {err}"))?;
    let port = listener
        .local_addr()
        .map_err(|err| format!("screen helper address: {err}"))?
        .port();
    let token = uuid::Uuid::new_v4().simple().to_string();
    let session = spawn_helper_mode("--capture-helper", port, &token)?;
    listener
        .set_nonblocking(true)
        .map_err(|err| format!("configure screen helper socket: {err}"))?;

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return Err("screen helper did not connect within 10s".to_string());
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(err) => return Err(format!("accept screen helper: {err}")),
        }
    };
    stream
        .set_nonblocking(false)
        .map_err(|err| format!("configure screen helper socket: {err}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .map_err(|err| format!("screen helper timeout: {err}"))?;
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .map_err(|err| format!("screen helper timeout: {err}"))?;

    let mut reader = BufReader::new(
        stream
            .try_clone()
            .map_err(|err| format!("clone screen helper socket: {err}"))?,
    );
    let mut hello = String::new();
    reader
        .read_line(&mut hello)
        .map_err(|err| format!("read screen helper token: {err}"))?;
    if hello.trim() != token {
        return Err("screen helper token mismatch".to_string());
    }
    let line =
        serde_json::to_string(&request).map_err(|err| format!("encode screen request: {err}"))?;
    stream
        .write_all(format!("{line}\n").as_bytes())
        .map_err(|err| format!("send screen request: {err}"))?;

    let mut header = String::new();
    reader
        .read_line(&mut header)
        .map_err(|err| format!("read screen header: {err}"))?;
    let mut meta: ScreenMeta = serde_json::from_str(header.trim())
        .map_err(|err| format!("invalid screen header: {err}"))?;
    if !meta.ok {
        return Err(meta
            .error
            .unwrap_or_else(|| "screen helper failed".to_string()));
    }
    if meta.bytes > MAX_CAPTURE_BYTES {
        return Err(format!(
            "screen helper returned {} bytes (limit {} bytes)",
            meta.bytes, MAX_CAPTURE_BYTES
        ));
    }
    let mut image = vec![0u8; meta.bytes as usize];
    reader
        .read_exact(&mut image)
        .map_err(|err| format!("read screen image: {err}"))?;
    meta.session = meta.session.max(session);
    Ok((image, meta))
}

/// The capture-helper entry point. It connects back to the agent, captures one
/// frame, and exits.
pub fn helper_main(port: u16, token: &str) -> Result<(), String> {
    if port == 0 || token.is_empty() {
        return Err("helper requires --port and --token".to_string());
    }
    enable_dpi_awareness();
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .map_err(|err| format!("connect to screen helper socket: {err}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .map_err(|err| format!("screen helper read timeout: {err}"))?;
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .map_err(|err| format!("screen helper write timeout: {err}"))?;
    stream
        .write_all(format!("{token}\n").as_bytes())
        .map_err(|err| format!("send screen helper token: {err}"))?;
    let mut reader = BufReader::new(
        stream
            .try_clone()
            .map_err(|err| format!("clone screen helper socket: {err}"))?,
    );
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|err| format!("read screen request: {err}"))?;
    let request: ScreenRequest =
        serde_json::from_str(line.trim()).map_err(|err| format!("decode screen request: {err}"))?;

    let result = capture_once(&request);
    let (header, image) = match result {
        Ok((image, meta)) => (
            serde_json::to_string(&meta).map_err(|err| format!("encode screen header: {err}"))?,
            image,
        ),
        Err(err) => {
            let meta = ScreenMeta {
                ok: false,
                error: Some(err),
                session: current_session_id().unwrap_or(0),
                ..ScreenMeta::default()
            };
            (
                serde_json::to_string(&meta)
                    .map_err(|encode_err| format!("encode screen error: {encode_err}"))?,
                Vec::new(),
            )
        }
    };
    stream
        .write_all(format!("{header}\n").as_bytes())
        .map_err(|err| format!("send screen header: {err}"))?;
    if !image.is_empty() {
        stream
            .write_all(&image)
            .map_err(|err| format!("send screen image: {err}"))?;
    }
    stream
        .flush()
        .map_err(|err| format!("flush screen response: {err}"))?;
    Ok(())
}

#[cfg(windows)]
fn capture_once(request: &ScreenRequest) -> Result<(Vec<u8>, ScreenMeta), String> {
    let started = Instant::now();
    let (width, height, bgra) = capture_primary_bgra()?;
    let blank = bgra
        .as_chunks::<4>()
        .0
        .iter()
        .all(|pixel| pixel[0] == 0 && pixel[1] == 0 && pixel[2] == 0);
    let mut rgb = Vec::with_capacity(width as usize * height as usize * 3);
    for pixel in bgra.as_chunks::<4>().0 {
        rgb.push(pixel[2]);
        rgb.push(pixel[1]);
        rgb.push(pixel[0]);
    }
    let image = image::RgbImage::from_raw(width as u32, height as u32, rgb)
        .ok_or_else(|| "cannot build the screen image buffer".to_string())?;

    let requested = request
        .format
        .as_deref()
        .unwrap_or("png")
        .trim()
        .to_ascii_lowercase();
    let format = if requested == "jpeg" || requested == "jpg" {
        "jpeg"
    } else {
        "png"
    };
    let mut bytes = Vec::new();
    if format == "jpeg" {
        let quality = request.quality.unwrap_or(85).clamp(40, 95);
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, quality)
            .encode_image(&image)
            .map_err(|err| format!("encode JPEG screenshot: {err}"))?;
    } else {
        image
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .map_err(|err| format!("encode PNG screenshot: {err}"))?;
    }

    let (window_title, window_class, process_id, process_name) = foreground_info();
    let (cursor_x, cursor_y) = cursor_position();
    let session = current_session_id().unwrap_or(0);
    let dpi = unsafe { windows_sys::Win32::UI::HiDpi::GetDpiForSystem() };
    let byte_len = bytes.len() as u64;
    Ok((
        bytes,
        ScreenMeta {
            ok: true,
            error: None,
            width: width as u32,
            height: height as u32,
            origin_x: 0,
            origin_y: 0,
            session,
            dpi: if dpi == 0 { 96 } else { dpi },
            format: format.to_string(),
            bytes: byte_len,
            blank,
            capture_ms: started.elapsed().as_millis() as u64,
            window_title,
            window_class,
            process_id,
            process_name,
            cursor_x,
            cursor_y,
        },
    ))
}

#[cfg(windows)]
fn capture_primary_bgra() -> Result<(i32, i32, Vec<u8>), String> {
    use std::ffi::c_void;
    use std::mem::{size_of, zeroed};
    use std::ptr::null_mut;
    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleBitmap,
        CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, ReleaseDC,
        SRCCOPY, SelectObject,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

    unsafe {
        let width = GetSystemMetrics(SM_CXSCREEN);
        let height = GetSystemMetrics(SM_CYSCREEN);
        if width <= 0 || height <= 0 {
            return Err("the guest has no usable primary display".to_string());
        }
        let screen_dc = GetDC(null_mut());
        if screen_dc.is_null() {
            return Err("GetDC(NULL) failed (no interactive desktop?)".to_string());
        }
        let memory_dc = CreateCompatibleDC(screen_dc);
        if memory_dc.is_null() {
            ReleaseDC(null_mut(), screen_dc);
            return Err("CreateCompatibleDC failed".to_string());
        }
        let bitmap = CreateCompatibleBitmap(screen_dc, width, height);
        if bitmap.is_null() {
            DeleteDC(memory_dc);
            ReleaseDC(null_mut(), screen_dc);
            return Err("CreateCompatibleBitmap failed".to_string());
        }
        let previous = SelectObject(memory_dc, bitmap);
        let copied = BitBlt(
            memory_dc,
            0,
            0,
            width,
            height,
            screen_dc,
            0,
            0,
            SRCCOPY | CAPTUREBLT,
        );
        let result = if copied == 0 {
            Err("BitBlt failed (desktop locked or secure desktop?)".to_string())
        } else {
            let mut info: BITMAPINFO = zeroed();
            info.bmiHeader = BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..zeroed()
            };
            let mut pixels = vec![0u8; width as usize * height as usize * 4];
            let lines = GetDIBits(
                memory_dc,
                bitmap,
                0,
                height as u32,
                pixels.as_mut_ptr() as *mut c_void,
                &mut info,
                DIB_RGB_COLORS,
            );
            if lines != height {
                Err(format!("GetDIBits returned {lines} of {height} scan lines"))
            } else {
                Ok((width, height, pixels))
            }
        };
        SelectObject(memory_dc, previous);
        DeleteObject(bitmap);
        DeleteDC(memory_dc);
        ReleaseDC(null_mut(), screen_dc);
        result
    }
}

#[cfg(windows)]
fn foreground_info() -> (String, String, u32, String) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetClassNameW, GetForegroundWindow, GetWindowTextLengthW, GetWindowTextW,
        GetWindowThreadProcessId,
    };
    unsafe {
        let window = GetForegroundWindow();
        if window.is_null() {
            return (String::new(), String::new(), 0, String::new());
        }
        let length = GetWindowTextLengthW(window);
        let mut title = vec![0u16; length.max(0) as usize + 1];
        let written = GetWindowTextW(window, title.as_mut_ptr(), title.len() as i32);
        let title = String::from_utf16_lossy(&title[..written.max(0) as usize]);
        let mut class = vec![0u16; 256];
        let class_len = GetClassNameW(window, class.as_mut_ptr(), class.len() as i32);
        let class = String::from_utf16_lossy(&class[..class_len.max(0) as usize]);
        let mut process_id = 0u32;
        GetWindowThreadProcessId(window, &mut process_id);
        (title, class, process_id, process_name(process_id))
    }
}

#[cfg(windows)]
pub(crate) fn process_name(process_id: u32) -> String {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    if process_id == 0 {
        return String::new();
    }
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, process_id);
        if handle.is_null() {
            return String::new();
        }
        let mut path = vec![0u16; 1024];
        let mut size = path.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, 0, path.as_mut_ptr(), &mut size);
        CloseHandle(handle);
        if ok == 0 || size == 0 {
            return String::new();
        }
        let path = OsString::from_wide(&path[..size as usize]);
        std::path::Path::new(&path)
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default()
    }
}

#[cfg(windows)]
fn cursor_position() -> (i32, i32) {
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;
    let mut point = POINT { x: 0, y: 0 };
    if unsafe { GetCursorPos(&mut point) } != 0 {
        (point.x, point.y)
    } else {
        (0, 0)
    }
}

#[cfg(not(windows))]
fn capture_once(_request: &ScreenRequest) -> Result<(Vec<u8>, ScreenMeta), String> {
    Err("screen capture is only supported on Windows".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_meta_round_trips() {
        let meta = ScreenMeta {
            ok: true,
            width: 1024,
            height: 768,
            session: 1,
            format: "png".to_string(),
            bytes: 42,
            window_title: "Notepad".to_string(),
            ..ScreenMeta::default()
        };
        let encoded = serde_json::to_string(&meta).unwrap();
        let decoded: ScreenMeta = serde_json::from_str(&encoded).unwrap();
        assert!(decoded.ok);
        assert_eq!(decoded.width, 1024);
        assert_eq!(decoded.window_title, "Notepad");
    }
}
