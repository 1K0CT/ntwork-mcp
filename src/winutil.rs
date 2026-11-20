//! Small Windows helpers: process detection, console-code-page decoding, and
//! .vmx path normalization.

use std::path::Path;

/// Normalize a .vmx path for set membership checks (vmrun list vs config).
pub fn normalize_vmx_path(path: &str) -> String {
    path.trim()
        .replace('/', r"\")
        .trim_end_matches('\\')
        .to_ascii_lowercase()
}

/// True when a process with the given executable name (e.g. "vmware.exe") is
/// running. Used to preserve the Workstation tab on `vm_start`.
#[cfg(windows)]
pub fn is_process_running(exe_name: &str) -> bool {
    use std::mem::{size_of, zeroed};
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };

    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return false;
        }
        let mut entry: PROCESSENTRY32W = zeroed();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;

        let mut found = false;
        if Process32FirstW(snapshot, &mut entry) != 0 {
            loop {
                if wide_name_eq(&entry.szExeFile, exe_name) {
                    found = true;
                    break;
                }
                if Process32NextW(snapshot, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snapshot);
        found
    }
}

#[cfg(windows)]
fn wide_name_eq(buf: &[u16], ascii_name: &str) -> bool {
    let mut i = 0;
    for expected in ascii_name.encode_utf16() {
        if i >= buf.len() {
            return false;
        }
        if ascii_lower(buf[i]) != ascii_lower(expected) {
            return false;
        }
        i += 1;
    }
    i < buf.len() && buf[i] == 0
}

#[cfg(windows)]
fn ascii_lower(c: u16) -> u16 {
    if (b'A' as u16..=b'Z' as u16).contains(&c) {
        c + (b'a' - b'A') as u16
    } else {
        c
    }
}

#[cfg(not(windows))]
pub fn is_process_running(_exe_name: &str) -> bool {
    false
}

/// Encode guest batch text in the host/guest ANSI code page. cmd.exe reads
/// batch files with the console code page; UTF-8 Chinese otherwise becomes
/// mojibake before PowerShell/cmd ever sees the command.
pub fn encode_console_text(text: &str) -> Vec<u8> {
    if text.is_ascii() {
        return text.as_bytes().to_vec();
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Globalization::{GetACP, WideCharToMultiByte};
        let wide: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            let code_page = GetACP();
            let wide_len = match i32::try_from(wide.len()) {
                Ok(len) => len,
                Err(_) => return text.as_bytes().to_vec(),
            };
            let needed = WideCharToMultiByte(
                code_page,
                0,
                wide.as_ptr(),
                wide_len,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
                std::ptr::null_mut(),
            );
            if needed <= 0 {
                return text.as_bytes().to_vec();
            }
            let mut bytes = vec![0u8; needed as usize];
            let written = WideCharToMultiByte(
                code_page,
                0,
                wide.as_ptr(),
                wide_len,
                bytes.as_mut_ptr(),
                needed,
                std::ptr::null(),
                std::ptr::null_mut(),
            );
            if written <= 0 {
                return text.as_bytes().to_vec();
            }
            bytes.truncate(written as usize);
            bytes
        }
    }
    #[cfg(not(windows))]
    {
        text.as_bytes().to_vec()
    }
}

/// Decode vmrun output. Modern builds emit UTF-8, but localized messages may
/// be encoded in the system ANSI code page (e.g. GBK on Chinese Windows).
pub fn decode_console_output(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_be_bytes(*pair))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        return text.strip_prefix('\u{feff}').unwrap_or(text).to_string();
    }

    #[cfg(windows)]
    {
        use windows_sys::Win32::Globalization::{GetACP, MultiByteToWideChar};
        unsafe {
            let code_page = GetACP();
            let input_len = match i32::try_from(bytes.len()) {
                Ok(len) => len,
                Err(_) => return String::from_utf8_lossy(bytes).into_owned(),
            };
            let needed = MultiByteToWideChar(
                code_page,
                0,
                bytes.as_ptr(),
                input_len,
                std::ptr::null_mut(),
                0,
            );
            if needed <= 0 {
                return String::from_utf8_lossy(bytes).into_owned();
            }
            let mut wide = vec![0u16; needed as usize];
            let written = MultiByteToWideChar(
                code_page,
                0,
                bytes.as_ptr(),
                input_len,
                wide.as_mut_ptr(),
                needed,
            );
            if written <= 0 {
                return String::from_utf8_lossy(bytes).into_owned();
            }
            wide.truncate(written as usize);
            String::from_utf16_lossy(&wide)
        }
    }

    #[cfg(not(windows))]
    String::from_utf8_lossy(bytes).into_owned()
}

/// True when the .vmx file exists (used for early, actionable validation).
pub fn vmx_exists(path: &str) -> bool {
    Path::new(path).is_file()
}

/// Find the visible VMware Workstation top-level window.
#[cfg(windows)]
fn find_workstation_window() -> Result<windows_sys::Win32::Foundation::HWND, String> {
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowTextLengthW, GetWindowTextW, IsWindowVisible,
    };

    struct Search {
        found: HWND,
        best_len: usize,
    }

    unsafe extern "system" fn callback(hwnd: HWND, lparam: LPARAM) -> i32 {
        unsafe {
            if IsWindowVisible(hwnd) == 0 {
                return 1;
            }
            let len = GetWindowTextLengthW(hwnd);
            if len <= 0 {
                return 1;
            }
            let mut buf = vec![0u16; len as usize + 1];
            let written = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
            if written <= 0 {
                return 1;
            }
            buf.truncate(written as usize);
            let title = String::from_utf16_lossy(&buf);
            if title.contains("VMware Workstation") {
                let search = &mut *(lparam as *mut Search);
                if title.len() > search.best_len {
                    search.found = hwnd;
                    search.best_len = title.len();
                }
            }
            1
        }
    }

    let mut search = Search {
        found: null_mut(),
        best_len: 0,
    };
    unsafe {
        EnumWindows(Some(callback), &mut search as *mut Search as LPARAM);
    }
    if search.found.is_null() {
        Err("no visible VMware Workstation window found (is the GUI tab open?)".to_string())
    } else {
        Ok(search.found)
    }
}

/// Whether the Workstation window is on a non-primary monitor. A missing
/// window is reported as an error so the caller can keep guest capture first.
#[cfg(windows)]
pub fn workstation_window_on_primary_monitor() -> Result<bool, String> {
    use std::mem::{size_of, zeroed};
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;

    let hwnd = find_workstation_window()?;
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if monitor.is_null() {
            return Err("MonitorFromWindow failed for the Workstation window".to_string());
        }
        let mut info: MONITORINFO = zeroed();
        info.cbSize = size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(monitor, &mut info) == 0 {
            return Err("GetMonitorInfoW failed for the Workstation window".to_string());
        }
        Ok(info.dwFlags & MONITORINFOF_PRIMARY != 0)
    }
}

#[cfg(not(windows))]
pub fn workstation_window_on_primary_monitor() -> Result<bool, String> {
    Err("host window detection is only supported on Windows".to_string())
}

/// Temporarily make the current thread per-monitor-v2 DPI aware. Without this,
/// GetWindowRect returns virtualized logical coordinates while PrintWindow
/// paints physical pixels, which crops captures on a secondary monitor.
#[cfg(windows)]
struct DpiAwarenessGuard {
    previous: windows_sys::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT,
}

#[cfg(windows)]
impl DpiAwarenessGuard {
    fn enter() -> Self {
        use windows_sys::Win32::UI::HiDpi::{
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
        };
        let previous =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        Self { previous }
    }
}

#[cfg(windows)]
impl Drop for DpiAwarenessGuard {
    fn drop(&mut self) {
        use windows_sys::Win32::UI::HiDpi::SetThreadDpiAwarenessContext;
        if !self.previous.is_null() {
            unsafe {
                SetThreadDpiAwarenessContext(self.previous);
            }
        }
    }
}

/// Capture the visible VMware Workstation window (including the focused VM
/// tab) to a PNG. This is the fallback when `vmrun captureScreen` cannot use
/// guest authentication, e.g. during Windows Startup Repair or a BSOD.
#[cfg(windows)]
pub fn capture_workstation_window_to_png(output: &Path) -> Result<(u32, u32), String> {
    use std::mem::{size_of, zeroed};
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection,
        DIB_RGB_COLORS, DeleteDC, DeleteObject, GetWindowDC, ReleaseDC, SRCCOPY, SelectObject,
    };
    use windows_sys::Win32::Storage::Xps::PrintWindow;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowRect, IsIconic, PW_RENDERFULLCONTENT, SW_RESTORE, ShowWindow,
    };

    let _dpi = DpiAwarenessGuard::enter();
    let hwnd = find_workstation_window()?;

    unsafe {
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
        }
        let mut rect: RECT = zeroed();
        if GetWindowRect(hwnd, &mut rect) == 0 {
            return Err("GetWindowRect failed".to_string());
        }
        let width = rect.right - rect.left;
        let height = rect.bottom - rect.top;
        if width <= 0 || height <= 0 {
            return Err(format!("invalid Workstation window size {width}x{height}"));
        }

        let window_dc = GetWindowDC(hwnd);
        if window_dc.is_null() {
            return Err("GetWindowDC failed".to_string());
        }
        let mem_dc = CreateCompatibleDC(window_dc);
        if mem_dc.is_null() {
            ReleaseDC(hwnd, window_dc);
            return Err("CreateCompatibleDC failed".to_string());
        }
        let mut bmi: BITMAPINFO = zeroed();
        bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = width;
        bmi.bmiHeader.biHeight = -height; // top-down
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB;

        let mut bits: *mut core::ffi::c_void = null_mut();
        let bitmap = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if bitmap.is_null() || bits.is_null() {
            DeleteDC(mem_dc);
            ReleaseDC(hwnd, window_dc);
            return Err("CreateDIBSection failed".to_string());
        }
        let old = SelectObject(mem_dc, bitmap);
        let printed = PrintWindow(hwnd, mem_dc, PW_RENDERFULLCONTENT);
        if printed == 0 {
            // PrintWindow can fail on some compositor states; capture the
            // visible window surface as a best effort.
            BitBlt(mem_dc, 0, 0, width, height, window_dc, 0, 0, SRCCOPY);
        }

        let pixel_bytes = (width as usize) * (height as usize) * 4;
        let src = std::slice::from_raw_parts(bits as *const u8, pixel_bytes);
        let mut rgba = Vec::with_capacity(pixel_bytes);
        let mut has_content = false;
        for pixel in src.as_chunks::<4>().0 {
            let (b, g, r) = (pixel[0], pixel[1], pixel[2]);
            if r | g | b != 0 {
                has_content = true;
            }
            rgba.extend_from_slice(&[r, g, b, 255]);
        }

        SelectObject(mem_dc, old);
        DeleteObject(bitmap);
        DeleteDC(mem_dc);
        ReleaseDC(hwnd, window_dc);

        if !has_content {
            return Err(
                "Workstation window capture is blank (minimized, locked, or fully black)"
                    .to_string(),
            );
        }
        let image = image::RgbaImage::from_raw(width as u32, height as u32, rgba)
            .ok_or_else(|| "failed to build the screenshot buffer".to_string())?;
        image
            .save(output)
            .map_err(|err| format!("failed to save host screenshot: {err}"))?;
        Ok((width as u32, height as u32))
    }
}

#[cfg(not(windows))]
pub fn capture_workstation_window_to_png(_output: &Path) -> Result<(u32, u32), String> {
    Err("host window capture is only supported on Windows".to_string())
}

/// Detect whether a .vmx is encrypted. Encrypted configs contain
/// `vmx.encryptionType` / `encryption.keySafe` / `encryptedVM.guid`; a binary
/// (non-UTF-8) config is also treated as encrypted. This lets the server stop
/// passing `-vp` immediately after a VM is decrypted, even if the config file
/// still carries the old `VmPassword`.
pub fn vmx_is_encrypted(path: &str) -> Option<bool> {
    match std::fs::read(path) {
        Ok(bytes) => Some(match std::str::from_utf8(&bytes) {
            Ok(text) => {
                let lower = text.to_ascii_lowercase();
                lower.contains("vmx.encryptiontype")
                    || lower.contains("encryption.keysafe")
                    || lower.contains("encryptedvm.guid")
            }
            Err(_) => true,
        }),
        Err(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_slashes_case_and_trailing_separator() {
        assert_eq!(
            normalize_vmx_path(r"F:\VMs\Win11\Win11.vmx"),
            normalize_vmx_path("f:/vms/win11/Win11.vmx")
        );
        assert_eq!(normalize_vmx_path(r"C:\VM\a.vmx\"), r"c:\vm\a.vmx");
        assert_eq!(normalize_vmx_path("  C:/VM/a.vmx  "), r"c:\vm\a.vmx");
    }

    #[test]
    fn encodes_ascii_batches_unchanged() {
        assert_eq!(encode_console_text("@echo off\r\n"), b"@echo off\r\n");
    }

    #[cfg(windows)]
    #[test]
    fn acp_encoding_roundtrips_localized_text_when_supported() {
        use windows_sys::Win32::Globalization::GetACP;
        if unsafe { GetACP() } == 936 {
            let text = "\u{4e2d}\u{6587}\u{8f93}\u{51fa}";
            let bytes = encode_console_text(text);
            assert_eq!(decode_console_output(&bytes), text);
            assert!(!bytes.eq_ignore_ascii_case(text.as_bytes()));
        }
    }

    #[test]
    fn decodes_utf16_bom() {
        let text = "\u{4e2d}\u{6587} UTF-16";
        let mut bytes = vec![0xFF, 0xFE];
        for unit in text.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        assert_eq!(decode_console_output(&bytes), text);
    }

    #[test]
    fn decodes_utf8() {
        let localized = "\u{603b}\u{5feb}\u{7167}\u{6570}: 2";
        assert_eq!(decode_console_output(localized.as_bytes()), localized);
        assert_eq!(
            decode_console_output("\u{feff}Total snapshots: 0".as_bytes()),
            "Total snapshots: 0"
        );
    }

    #[cfg(windows)]
    #[test]
    fn decodes_acp_bytes() {
        // UTF-16 -> ACP is not constant across hosts, so only assert that a
        // non-UTF-8 byte sequence decodes without panicking/replacement spam.
        let decoded = decode_console_output(&[0xC4, 0xE3, 0xBA, 0xC3]);
        assert!(!decoded.is_empty());
    }

    #[test]
    fn process_check_handles_unknown_name() {
        assert!(!is_process_running(
            "definitely-not-a-real-process-12345.exe"
        ));
    }

    #[test]
    fn detects_encrypted_vmx_markers() {
        let dir = std::env::temp_dir().join(format!(
            "ntwork-mcp-vmx-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let plain = dir.join("plain.vmx");
        std::fs::write(&plain, "config.version = \"8\"\r\ndisplayName = \"x\"\r\n").unwrap();
        assert_eq!(vmx_is_encrypted(plain.to_str().unwrap()), Some(false));

        let encrypted = dir.join("enc.vmx");
        std::fs::write(
            &encrypted,
            "config.version = \"8\"\r\nvmx.encryptionType = \"partial\"\r\n",
        )
        .unwrap();
        assert_eq!(vmx_is_encrypted(encrypted.to_str().unwrap()), Some(true));

        let binary = dir.join("binary.vmx");
        std::fs::write(&binary, [0xff, 0xfe, 0x00, 0x01]).unwrap();
        assert_eq!(vmx_is_encrypted(binary.to_str().unwrap()), Some(true));
        assert_eq!(
            vmx_is_encrypted(dir.join("missing.vmx").to_str().unwrap()),
            None
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
