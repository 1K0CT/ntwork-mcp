use std::collections::HashSet;
use std::fmt;

use crate::winutil::normalize_vmx_path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VmPowerState {
    Off,
    Running,
    Paused,
    Suspended,
    Unknown,
}

impl fmt::Display for VmPowerState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::Off => "off",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Suspended => "suspended",
            Self::Unknown => "unknown",
        };
        f.write_str(label)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolsState {
    Running,
    NotRunning,
    Unknown,
}

impl fmt::Display for ToolsState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::Running => "running",
            Self::NotRunning => "not running / not responding",
            Self::Unknown => "unknown",
        };
        f.write_str(label)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestartMode {
    Soft,
    Hard,
}

impl RestartMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "soft" | "graceful" | "reboot" => Some(Self::Soft),
            "hard" | "reset" | "force" => Some(Self::Hard),
            _ => None,
        }
    }

    pub fn as_vmrun(self) -> &'static str {
        match self {
            Self::Soft => "soft",
            Self::Hard => "hard",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Soft => "soft reset (guest OS restart)",
            Self::Hard => "hard reset (immediate)",
        }
    }
}

#[derive(Clone, Debug)]
pub struct SnapshotList {
    pub names: Vec<String>,
    /// Raw `showTree` output, when requested.
    pub tree: Option<String>,
}

/// Parse `vmrun list` output into normalized VMX paths.
pub fn parse_running_vmx_paths(stdout: &str) -> HashSet<String> {
    stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .filter(|line| !line.to_ascii_lowercase().starts_with("total running vms:"))
        .map(normalize_vmx_path)
        .collect()
}

/// Parse `vmrun listSnapshots` output. Snapshot names are returned exactly as
/// printed (trimmed); the header line is skipped.
pub fn parse_snapshot_names(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .filter(|line| !line.to_ascii_lowercase().starts_with("total snapshots:"))
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_running_vm_paths() {
        let stdout =
            "Total running VMs: 2\r\nF:\\VMs\\Win11\\Win11.vmx\r\nf:/vms/win10/Win10.vmx\r\n";
        let running = parse_running_vmx_paths(stdout);
        assert_eq!(running.len(), 2);
        assert!(running.contains(&normalize_vmx_path(r"F:\VMs\Win11\Win11.vmx")));
        assert!(running.contains(&normalize_vmx_path(r"F:\VMs\Win10\Win10.vmx")));
    }

    #[test]
    fn parses_snapshot_names_without_header() {
        let stdout = "Total snapshots: 3\r\nclean\r\nbefore driver\r\nmid-point\r\n";
        assert_eq!(
            parse_snapshot_names(stdout),
            vec!["clean", "before driver", "mid-point"]
        );
    }

    #[test]
    fn parses_empty_snapshot_list() {
        assert!(parse_snapshot_names("Total snapshots: 0\r\n").is_empty());
        assert!(parse_snapshot_names("").is_empty());
    }

    #[test]
    fn restart_mode_accepts_aliases() {
        assert_eq!(RestartMode::parse("soft"), Some(RestartMode::Soft));
        assert_eq!(RestartMode::parse("GRACEFUL"), Some(RestartMode::Soft));
        assert_eq!(RestartMode::parse("hard"), Some(RestartMode::Hard));
        assert_eq!(RestartMode::parse("force"), Some(RestartMode::Hard));
        assert_eq!(RestartMode::parse("nonsense"), None);
    }
}
