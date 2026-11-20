use thiserror::Error;

// Localized vmrun/VIX messages, kept as Unicode escapes so the source tree
// stays ASCII-only (only *.zh.md files may contain literal Chinese text).
const ZH_ENCRYPTED_VM_AUTH_FAILED: &str = "\u{52a0}\u{5bc6}\u{7684}\u{865a}\u{62df}\u{673a}\u{8eab}\u{4efd}\u{9a8c}\u{8bc1}\u{5931}\u{8d25}";
const ZH_PASSWORD_REQUIRED: &str =
    "\u{6b64}\u{64cd}\u{4f5c}\u{9700}\u{8981}\u{8f93}\u{5165}\u{5bc6}\u{7801}";
const ZH_EMPTY_PASSWORD: &str = "\u{7a7a}\u{5bc6}\u{7801}";
const ZH_ANONYMOUS_GUEST_OP: &str = "\u{533f}\u{540d}\u{5ba2}\u{6237}\u{673a}\u{64cd}\u{4f5c}";

/// Errors surfaced by VM operations. Every message is written for an LLM
/// caller: it says what failed *and* what to do next.
#[derive(Debug, Error)]
pub enum VmError {
    #[error("No active VM. {0}")]
    NoActiveVm(String),

    #[error("VM '{name}' is not configured. Available VMs: {available}. {hint}")]
    UnknownVm {
        name: String,
        available: String,
        hint: String,
    },

    #[error("Invalid .vmx path '{path}': {reason}")]
    InvalidVmxPath { path: String, reason: String },

    #[error("vmrun is not available: {0}")]
    VmrunUnavailable(String),

    #[error("{operation} timed out after {seconds}s. {hint}")]
    Timeout {
        operation: String,
        seconds: u64,
        hint: String,
    },

    #[error("{operation} failed: {detail}{hint}")]
    CommandFailed {
        operation: String,
        detail: String,
        hint: String,
    },

    #[error("Refused: {0}")]
    Refused(String),

    #[error("{0}")]
    Other(String),
}

impl VmError {
    /// Build a command failure with an actionable hint inferred from vmrun's
    /// output (encrypted VM, VM already running, missing snapshot, ...).
    pub fn command_failed(operation: impl Into<String>, detail: impl Into<String>) -> Self {
        let detail = detail.into();
        let hint = hint_for(&detail);
        Self::CommandFailed {
            operation: operation.into(),
            detail,
            hint,
        }
    }

    pub fn timeout(operation: impl Into<String>, seconds: u64, hint: impl Into<String>) -> Self {
        Self::Timeout {
            operation: operation.into(),
            seconds,
            hint: hint.into(),
        }
    }

    pub fn no_active_vm() -> Self {
        Self::NoActiveVm(
            "Configure Vm:Instances in the config file, or call vm_set_target with a .vmx path."
                .to_string(),
        )
    }
}

/// VMware VIX refuses snapshot operations on a *running* encrypted VM:
/// "Authentication for encrypted virtual machine failed. The operation is not
/// supported." Detect both the English and Chinese forms.
pub fn is_encrypted_vm_auth_failure(detail: &str) -> bool {
    let lower = detail.to_lowercase();
    detail.contains(ZH_ENCRYPTED_VM_AUTH_FAILED)
        || lower.contains("authentication for encrypted virtual machine failed")
        || (lower.contains("encrypted") && lower.contains("authentication failed"))
}

/// Map common vmrun errors to concrete next steps. vmrun prints localized
/// messages on non-English hosts, so both English and Chinese markers are
/// recognized.
fn hint_for(detail: &str) -> String {
    let lower = detail.to_lowercase();
    let has = |needle: &str| lower.contains(needle);

    if detail.contains(ZH_PASSWORD_REQUIRED)
        || has("requires a password")
        || has("password is required")
        || has("encrypted virtual machine")
        || (has("cannot open vm") && has("password"))
    {
        return "\nAction: this VM is encrypted. Set \"VmPassword\" for the instance in the config file (or pass vm_password to vm_set_target), then retry.".into();
    }

    if has("already in use") || has("is in use") || has("lock") {
        return "\nAction: another VMware operation or window is using this VM. Wait for it to finish; if a previous vmrun was killed, retry after a few seconds.".into();
    }

    if has("not powered on")
        || has("not running")
        || has("invalid power state")
        || has("vm is not running")
    {
        return "\nAction: the VM is not running. Call get_system_state, then vm_start if needed."
            .into();
    }

    if has("snapshot") && (has("not found") || has("does not exist") || has("invalid")) {
        return "\nAction: call vm_snapshot_list to see valid snapshot names (names are exact, including case).".into();
    }

    if has("already exists") || has("duplicate") {
        return "\nAction: choose a different snapshot name or restore/delete the existing one first.".into();
    }

    if has("empty password")
        || detail.contains(ZH_EMPTY_PASSWORD)
        || detail.contains(ZH_ANONYMOUS_GUEST_OP)
        || has("anonymous guest operation")
        || has("does not allow anonymous guest operations")
        || has("does not support empty passwords")
        || has("vix_e_empty_password_not_allowed_in_guest")
    {
        return "\nAction: VMware VIX rejected the empty/anonymous guest credentials. If this \
                happens immediately after boot, the guest may not have reached the desktop yet: \
                wait until VMware Tools is running and the desktop is fully up, then retry. If it \
                persists, in the guest disable \"Accounts: Limit local account use of blank \
                passwords to console logon only\" (secpol.msc, or registry \
                HKLM\\SYSTEM\\CurrentControlSet\\Control\\Lsa\\LimitBlankPasswordUse=0), reboot, \
                and always pass an explicit empty -gp value. Newer VMware Tools builds may still \
                refuse; if so, use a dedicated local admin account with a non-empty password for \
                GuestUsername/GuestPassword, or the in-guest HTTP agent (bypasses VIX)."
            .into();
    }

    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encrypted_vm_hint_is_actionable() {
        let err = VmError::command_failed(
            "vm_start",
            format!("Error: Cannot open VM: C:\\vm.vmx, {ZH_PASSWORD_REQUIRED}"),
        );
        let text = err.to_string();
        assert!(text.contains("VmPassword"), "{text}");
    }

    #[test]
    fn snapshot_hint_mentions_listing() {
        let err = VmError::command_failed("vm_snapshot_restore", "Error: snapshot not found");
        assert!(err.to_string().contains("vm_snapshot_list"));
    }

    #[test]
    fn detects_encrypted_vm_snapshot_auth_failure() {
        assert!(is_encrypted_vm_auth_failure(
            "Error: Authentication for encrypted virtual machine failed. The operation is not supported"
        ));
        assert!(is_encrypted_vm_auth_failure(&format!(
            "Error: {ZH_ENCRYPTED_VM_AUTH_FAILED}"
        )));
        assert!(!is_encrypted_vm_auth_failure("snapshot not found"));
    }

    #[test]
    fn anonymous_guest_operation_hint_covers_empty_password_policy() {
        let err =
            VmError::command_failed("vm_screenshot", format!("Error: {ZH_ANONYMOUS_GUEST_OP}"));
        let text = err.to_string();
        assert!(text.contains("LimitBlankPasswordUse"), "{text}");
        assert!(text.contains("desktop"), "{text}");
    }

    #[test]
    fn timeout_keeps_action() {
        let err = VmError::timeout("vm_stop", 30, "Retry with hard=true.");
        assert_eq!(
            err.to_string(),
            "vm_stop timed out after 30s. Retry with hard=true."
        );
    }
}
