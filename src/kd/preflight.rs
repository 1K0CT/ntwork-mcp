//! KDNET host/guest preflight checks run before AttachKernel.

use std::net::{Ipv4Addr, UdpSocket};
use std::sync::Arc;

use sha2::{Digest, Sha256};
use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetExtendedUdpTable, MIB_UDPTABLE_OWNER_PID, UDP_TABLE_OWNER_PID,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};

use crate::config::KernelDebugConfig;
use crate::error::VmError;
use crate::guest::{BackendChoice, GuestManager};

#[derive(Clone, Debug)]
pub struct PortOwner {
    pub pid: u32,
    pub process: String,
    pub address: String,
}

impl PortOwner {
    pub fn display(&self) -> String {
        format!("{} (PID {}, {})", self.process, self.pid, self.address)
    }
}

#[derive(Clone, Debug, Default)]
pub struct BcdInfo {
    pub debugtype: Option<String>,
    pub hostip: Option<String>,
    pub port: Option<u16>,
    pub key_hash: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct PreflightReport {
    pub steps: Vec<String>,
    pub warnings: Vec<String>,
    pub port_owner: Option<PortOwner>,
    pub bcd: Option<BcdInfo>,
}

/// Enumerate the owner of a UDP port. This catches specific-address binds
/// (for example ZeroTier on UDP 50008) that a wildcard bind probe may miss.
pub fn udp_port_owner(port: u16) -> Result<Option<PortOwner>, String> {
    unsafe {
        let mut size = 0u32;
        let _ = GetExtendedUdpTable(
            std::ptr::null_mut(),
            &mut size,
            0,
            2, // AF_INET
            UDP_TABLE_OWNER_PID,
            0,
        );
        if size == 0 {
            return Err("GetExtendedUdpTable returned an empty size".to_string());
        }
        // The table is an array of DWORD-aligned rows; a Vec<u8> buffer would
        // technically be under-aligned for the MIB structures below.
        let words = (size as usize).div_ceil(std::mem::size_of::<u32>());
        let mut buffer = vec![0u32; words];
        let result = GetExtendedUdpTable(
            buffer.as_mut_ptr() as *mut _,
            &mut size,
            0,
            2,
            UDP_TABLE_OWNER_PID,
            0,
        );
        if result != 0 {
            return Err(format!(
                "GetExtendedUdpTable failed with Windows error {result}"
            ));
        }
        let table = &*(buffer.as_ptr() as *const MIB_UDPTABLE_OWNER_PID);
        let rows = std::slice::from_raw_parts(table.table.as_ptr(), table.dwNumEntries as usize);
        for row in rows {
            // dwLocalPort is a DWORD stored in network byte order; the port is
            // in its low 16 bits.
            let local_port = u16::from_be((row.dwLocalPort & 0xffff) as u16);
            if local_port != port {
                continue;
            }
            let address = if row.dwLocalAddr == 0 {
                "0.0.0.0".to_string()
            } else {
                Ipv4Addr::from(u32::from_be(row.dwLocalAddr)).to_string()
            };
            let process =
                process_name(row.dwOwningPid).unwrap_or_else(|| format!("pid:{}", row.dwOwningPid));
            return Ok(Some(PortOwner {
                pid: row.dwOwningPid,
                process,
                address,
            }));
        }
        Ok(None)
    }
}

fn process_name(pid: u32) -> Option<String> {
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE || snapshot.is_null() {
            return None;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut ok = Process32FirstW(snapshot, &mut entry);
        let mut name = None;
        while ok != 0 {
            if entry.th32ProcessID == pid {
                let len = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                name = Some(String::from_utf16_lossy(&entry.szExeFile[..len]));
                break;
            }
            ok = Process32NextW(snapshot, &mut entry);
        }
        let _ = CloseHandle(snapshot);
        name.filter(|s| !s.is_empty())
    }
}

fn host_ip_is_local(ip: &str) -> bool {
    let Ok(address) = ip.parse::<Ipv4Addr>() else {
        return false;
    };
    UdpSocket::bind((address, 0)).is_ok()
}

fn hash_key(key: &str) -> String {
    let digest = Sha256::digest(key.as_bytes());
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push_str(&format!("{byte:02X}"));
    }
    out
}

fn parse_bcd_output(stdout: &str) -> BcdInfo {
    let mut info = BcdInfo::default();
    for line in stdout.lines() {
        let line = line.trim();
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "debugtype" => info.debugtype = Some(value.to_string()),
            "hostip" => info.hostip = Some(value.to_string()),
            "port" => info.port = value.parse().ok(),
            "keyhash" => info.key_hash = Some(value.to_string()),
            _ => {}
        }
    }
    info
}

fn bcd_query_command() -> &'static str {
    // Print only non-secret BCD fields plus a SHA-256 fingerprint of the key.
    // The key itself must never enter a guest job/result.
    r#"powershell -NoProfile -NonInteractive -Command "$o=bcdedit /dbgsettings; $d=@{}; foreach($l in $o){ if($l -match '^\s*(debugtype|hostip|port|key)\s+(.+)$'){ $d[$matches[1]]=$matches[2].Trim() } }; $h=[BitConverter]::ToString([Security.Cryptography.SHA256]::Create().ComputeHash([Text.Encoding]::ASCII.GetBytes($d['key']))).Replace('-',''); 'debugtype='+$d['debugtype']; 'hostip='+$d['hostip']; 'port='+$d['port']; 'keyhash='+$h""#
}

pub async fn run_preflight(
    guest: &Arc<GuestManager>,
    cfg: &KernelDebugConfig,
    port: u16,
    key: &str,
) -> Result<PreflightReport, VmError> {
    let mut report = PreflightReport::default();
    if !cfg.preflight {
        report
            .warnings
            .push("KernelDebug:Preflight is disabled; UDP/BCD checks were skipped.".to_string());
        return Ok(report);
    }
    if key.trim().is_empty() {
        return Err(VmError::Refused(
            "No KDNET key is configured for the active VM (Vm:Instances[].Kdnet:Key).".to_string(),
        ));
    }

    if let Some(owner) = udp_port_owner(port)
        .map_err(|err| VmError::Other(format!("UDP port enumeration failed: {err}")))?
    {
        report.port_owner = Some(owner.clone());
        return Err(VmError::Refused(format!(
            "KDNET UDP port {port} is already owned by {}. Choose another per-VM KDNET port or \
             stop that process. TCP checks do not detect KDNET conflicts.",
            owner.display()
        )));
    }
    report.steps.push(format!(
        "UDP port {port}: no local owner (GetExtendedUdpTable)."
    ));

    // Hold an exclusive UDP bind for the check; release it before the worker
    // attaches. The preflight/attach race is small and is retried once by the
    // caller only after re-checking ownership.
    match UdpSocket::bind(("0.0.0.0", port)) {
        Ok(socket) => {
            report
                .steps
                .push(format!("UDP port {port}: exclusive bind probe succeeded."));
            drop(socket);
        }
        Err(err) => {
            let owner = udp_port_owner(port).ok().flatten();
            return Err(VmError::Refused(format!(
                "KDNET UDP port {port} cannot be bound: {err}{}. Choose another port.",
                owner
                    .map(|o| format!(" (owner: {})", o.display()))
                    .unwrap_or_default()
            )));
        }
    }

    if !cfg.preflight_guest_bcd {
        report
            .warnings
            .push("Guest BCD verification is disabled (PreflightGuestBcd=false).".to_string());
        return Ok(report);
    }

    let command = bcd_query_command();
    let guest_result = guest
        .run_sync(command, None, Some(30), BackendChoice::Auto)
        .await;
    match guest_result {
        Ok(report_result) if report_result.job.exit_code == Some(0) => {
            let bcd = parse_bcd_output(&report_result.stdout);
            if bcd
                .debugtype
                .as_deref()
                .is_none_or(|v| !v.eq_ignore_ascii_case("NET"))
            {
                report.warnings.push(format!(
                    "Guest BCD debugtype is '{}' (expected NET); the target may not be configured \
                     for KDNET.",
                    bcd.debugtype.as_deref().unwrap_or("(missing)")
                ));
            }
            if let Some(bcd_port) = bcd.port {
                if bcd_port != port {
                    return Err(VmError::Refused(format!(
                        "Guest BCD KDNET port {bcd_port} does not match the host listener port \
                         {port}. Update bcdedit /dbgsettings or the active VM's Kdnet.Port."
                    )));
                }
                report
                    .steps
                    .push(format!("Guest BCD port: {bcd_port} (matches host)."));
            } else {
                report
                    .warnings
                    .push("Guest BCD did not report a KDNET port.".to_string());
            }
            if let Some(hostip) = bcd.hostip.as_deref().filter(|ip| !ip.is_empty()) {
                if host_ip_is_local(hostip) {
                    report
                        .steps
                        .push(format!("Guest BCD hostip {hostip}: assigned to this host."));
                } else {
                    return Err(VmError::Refused(format!(
                        "Guest BCD hostip {hostip} is not assigned to a local host interface. \
                         Update bcdedit /dbgsettings hostip to the host address reachable from \
                         the guest."
                    )));
                }
            } else {
                report
                    .warnings
                    .push("Guest BCD did not report a hostip.".to_string());
            }
            if let Some(guest_hash) = bcd.key_hash.as_deref().filter(|h| !h.is_empty()) {
                if guest_hash.eq_ignore_ascii_case(&hash_key(key.trim())) {
                    report
                        .steps
                        .push("Guest BCD KDNET key fingerprint matches the host.".to_string());
                } else {
                    return Err(VmError::Refused(
                        "Guest BCD KDNET key fingerprint does not match the host configuration. \
                         Reapply the same key on both sides (values are not shown)."
                            .to_string(),
                    ));
                }
            } else {
                report
                    .warnings
                    .push("Guest BCD did not expose a key fingerprint.".to_string());
            }
            report.bcd = Some(bcd);
        }
        Ok(report_result) => {
            report.warnings.push(format!(
                "Guest BCD verification failed (exit {:?}); guest settings remain unverified.",
                report_result.job.exit_code
            ));
        }
        Err(err) => {
            report.warnings.push(format!(
                "Guest BCD verification unavailable ({err}); guest settings remain unverified."
            ));
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_safe_bcd_output() {
        let info =
            parse_bcd_output("debugtype=NET\nhostip=192.168.1.5\nport=50010\nkeyhash=AABB\n");
        assert_eq!(info.debugtype.as_deref(), Some("NET"));
        assert_eq!(info.hostip.as_deref(), Some("192.168.1.5"));
        assert_eq!(info.port, Some(50010));
        assert_eq!(info.key_hash.as_deref(), Some("AABB"));
    }

    #[test]
    fn key_hash_is_uppercase_sha256() {
        let hash = hash_key("abc");
        assert_eq!(
            hash,
            "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD"
        );
    }

    #[test]
    fn bcd_command_does_not_print_the_key() {
        let command = bcd_query_command();
        assert!(command.contains("keyhash"));
        assert!(!command.contains("'key='+"));
        assert!(!command.contains(" $d['key']"));
    }

    #[test]
    fn enumerates_a_bound_udp_port() {
        let socket = UdpSocket::bind(("127.0.0.1", 0)).expect("bind a loopback UDP socket");
        let port = socket.local_addr().expect("local address").port();
        let owner = udp_port_owner(port)
            .expect("UDP table enumeration")
            .expect("the test process owns the bound port");
        assert_eq!(owner.pid, std::process::id());
        assert_eq!(owner.address, "127.0.0.1");
    }
}
