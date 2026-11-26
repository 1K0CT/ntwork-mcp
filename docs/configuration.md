# Configuration

[English](configuration.md) | [简体中文](configuration.zh-CN.md)

This page contains the full configuration schema and field reference. `config.json` is ignored by git because it contains credentials.

Only host-level values are global. Everything that belongs to one VM is configured
on that VM's instance. Start from `config.example.json`; the example below shows
the same structure with abstract paths:

```json
{
  "Vm": {
    "VmrunPath": "C:\\path\\to\\vmrun.exe",
    "DefaultVm": "Win10-x64",
    "Instances": [
      {
        "Name": "Win10-x64",
        "VmxPath": "C:\\VMs\\Win10-x64\\Win10-x64.vmx",
        "VmPassword": "",
        "GuestUsername": "YourUser",
        "GuestPassword": "YourPass",
        "Headless": false,
        "RestoreTab": true,
        "Kdnet": { "Port": 50000, "Key": "..." },
        "Guest": {
          "AgentPort": 24447,
          "AgentBaseUrl": "",
          "PreferAgent": true,
          "TempDir": "C:\\Windows\\Temp"
        },
        "Snapshots": {
          "DeleteEnabled": false,
          "ProtectedSnapshots": ["known-good"],
          "PreventLastSnapshotDeletion": true,
          "DefaultSnapshotName": "known-good"
        },
        "Timeouts": {
          "VmStartSeconds": 90,
          "VmStopSeconds": 90,
          "VmSnapshotCreateSeconds": 180,
          "ToolsWaitSeconds": 60,
          "DesktopSettleSeconds": 15,
          "GuestCommandSeconds": 120,
          "GuestFileTransferSeconds": 300
        }
      }
    ]
  },
  "Timeouts": {
    "VmStartSeconds": 60,
    "VmStopSeconds": 60,
    "VmPauseResumeSeconds": 10,
    "VmSnapshotCreateSeconds": 120,
    "VmSnapshotRestoreSeconds": 60,
    "VmSnapshotDeleteSeconds": 60,
    "VmListSeconds": 10,
    "VmToolsCheckSeconds": 5,
    "VmScreenshotSeconds": 20,
    "BootGraceSeconds": 90,
    "ToolsWaitSeconds": 60,
    "DesktopSettleSeconds": 15,
    "GuestCommandSeconds": 120,
    "GuestFileTransferSeconds": 300
  },
  "UserModeDebug": {
    "X64dbgPath": "C:\\path\\to\\x64dbg",
    "GuestToolsPath": "C:\\Tools",
    "StartupTimeoutSeconds": 60,
    "AuthToken": "",
    "LaunchMode": "auto"
  },
  "KernelDebug": {
    "EnginePath": "C:\\path\\to\\Debuggers\\x64",
    "ExtensionPath": "",
    "SymbolPath": "srv*C:\\Symbols*https://msdl.microsoft.com/download/symbols",
    "Scripts": [],
    "StartupTimeoutSeconds": 30,
    "CommandTimeoutSeconds": 30,
    "Preflight": true,
    "PreflightGuestBcd": true
  }
}
```

Replace every `C:\path\to` placeholder with the local installation path, and
choose names/ports that match the host. The `C:\Tools` and `C:\Windows\Temp`
values in the example are the built-in guest defaults, not host paths. Add more
entries under `Instances` for additional VMs; each VM keeps its own credentials,
KDNET port/key, guest agent port, snapshot policy, and timeout overrides.

Key fields:

| Field | Meaning |
| --- | --- |
| `VmrunPath` | Host vmrun.exe path; `%VAR%` expansion is supported |
| `VmwareUiPath` | Optional explicit vmware.exe path (global); derived from VmrunPath by default |
| `DefaultVm` | VM selected at startup; empty means the first instance |
| `VmPassword` | VM encryption password (vmrun `-vp`), not the guest password |
| `GuestUsername` / `GuestPassword` | Guest credentials; used by VIX and optional agent auth hints |
| `Headless` | Default false (GUI). GUI preserves the Workstation tab |
| `RestoreTab` | Reopen this VM's Workstation tab after snapshot operations (`-t` for a powered-off VM, so it stays off). Default true |
| `Kdnet` | Per-VM KDNET port and key; kernel debugging is KDNET-only |
| `Guest.AgentPort` | in-guest HTTP agent port (default 24447) |
| `Guest.AgentBaseUrl` | Explicit agent URL; empty means resolve from the guest IP |
| `Guest.PreferAgent` | Allow the agent fast path. Default true |
| `Guest.TempDir` | Guest temp directory for command batches. Default `C:\Windows\Temp`; must not contain spaces |
| `Snapshots` | Per-VM snapshot policy; inherits global `Security`; protected names are unioned |
| `Timeouts` | Per-VM timeout overrides; inherits global `Timeouts` |
| `ToolsWaitSeconds` | Maximum wait for VMware Tools after start/restart |
| `DesktopSettleSeconds` | Extra wait after Tools before declaring the guest ready |
| `BootGraceSeconds` | Time before `get_system_state` flags a boot anomaly |
| `GuestCommandSeconds` | Default guest command timeout |
| `GuestFileTransferSeconds` | Default guest file-transfer timeout |
| `UserModeDebug.X64dbgPath` | Host x64dbg root containing `x64\x64dbg.exe`, `x32\x32dbg.exe`, and the x64dbg-MCP plugins. Host-global, not per VM |
| `UserModeDebug.GuestToolsPath` | Guest deployment/detection root. Default `C:\Tools` |
| `UserModeDebug.StartupTimeoutSeconds` | Max wait for the guest listener after launch. Default 60 |
| `UserModeDebug.AuthToken` | Optional bearer-token fallback when `mcp_config.json` cannot be read. Normally empty |
| `UserModeDebug.LaunchMode` | `auto` (interactive VIX, then detached SYSTEM via WMI), `interactive`, or `system` |
| `KernelDebug.EnginePath` | Debugger root containing `dbgeng.dll`, `winext\`, and `winxp\` |
| `KernelDebug.ExtensionPath` | Extension search path; empty uses `<EnginePath>\winext;<EnginePath>\winxp` |
| `KernelDebug.SymbolPath` | Symbol path; the default uses the system symbol cache (`%ProgramData%\Dbg\sym`) plus the Microsoft symbol server |
| `KernelDebug.Scripts` | Optional `.scriptload` JavaScript files loaded after attach |
| `KernelDebug.StartupTimeoutSeconds` | Maximum wait for the KDNET connection and initial break |
| `KernelDebug.CommandTimeoutSeconds` | Default `kd_execute` timeout |
| `KernelDebug.Preflight` | Enable UDP owner/exclusive-bind preflight |
| `KernelDebug.PreflightGuestBcd` | Compare guest BCD hostip/port/key fingerprint through the guest |

Per-VM blocks win over the global `Security`, `Guest`, and `Timeouts` sections.
`UserModeDebug` and `KernelDebug` are deliberately global host resources: they
describe one host debugger tree/symbol cache and host-wide launch policy, while
KDNET port/key and all guest credentials stay per VM.
