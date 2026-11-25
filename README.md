# ntwork-mcp

[English](README.md) | [简体中文](docs/README.zh-CN.md)

Rust MCP server for VMware Workstation VM control, guest operations, user-mode
debugging, and KDNET kernel debugging. It replaces [windbg-mcp](https://github.com/memoryforensics1/windbg-mcp)'s
VM-control and guest-execution layers, forwards user-mode debugging to x64dbg +
x64dbg-mcp, and runs kernel sessions in an isolated DbgEng worker.

**Initial release (v0.1.0).** Scope: VM lifecycle, snapshots, guest command
execution, host/guest file transfer, user-mode debugging through x64dbg-mcp, and
kernel debugging over KDNET. Kernel debugging is KDNET-only; this project does
not implement a debugger itself. The server is written in Rust and runs as an MCP
stdio process.

## Overview

`ntwork-mcp` exposes VMware Workstation and guest operations as MCP tools so an
LLM client can drive a lab end to end:

- manage VM power and snapshots;
- run commands and transfer files inside the guest over an optional HTTP agent
  or native VIX;
- attach x64dbg + x64dbg-mcp for user-mode debugging;
- attach DbgEng over KDNET for kernel debugging, with authoritative break state
  and a guest-operation guard.

The MCP server never implements a debugger. User-mode debugging is proxied to
x64dbg-mcp inside the guest, and kernel debugging lives in an isolated
`ntwork-kd-worker.exe` process so a blocked DbgEng wait cannot stall VM or guest
management.

## Features

- VM lifecycle: start / stop / restart / pause / resume
- Snapshot create / list / restore / delete with safety guards
- Multi-VM configuration and runtime selection
- Boot health checks, desktop settle, and multi-monitor-aware screenshots
  (host capture first on a secondary monitor, guest capture with host fallback)
- Guest commands with stdout/stderr/exit-code capture, sync and async jobs
- Host <-> guest file transfer with atomic downloads
- Self-contained guest agent with commands, jobs, file transfer, fast
  agent-native screenshots, interactive desktop input, UI Automation, window
  management, and clipboard access
- Dual guest-execution channels:
  - self-contained ntwork guest agent fast path (usually SYSTEM)
  - native VMware VIX fallback (guest user; no in-guest installation required)
- User-mode debugging proxy for x64dbg + x64dbg-mcp:
  - automatic guest dependency probe, deployment, launch, token acquisition
  - x64/x86 listeners on guest ports 9094/9095, bound to the active VM
  - arbitrary x64dbg-mcp tools forwarded through `umd_call`
- Kernel debugging over KDNET with an isolated DbgEng worker:
  - UDP port preflight and guest BCD hostip/port/key-fingerprint verification
  - authoritative Break/Go state, guest-command guard while the kernel is stopped
  - breakpoint API, DbgEng event callbacks, extensions, JavaScript/DbgModel
  - timeouts never interrupt the kernel; disconnects resume the target
- Human-readable tool output, explicit backend/identity reporting, timeout-bounded
  operations, and no passwords or debugger tokens in logs

## Requirements

Host:

- Windows 10/11 x64.
- VMware Workstation with `vmrun.exe` and VIX.
- Rust 1.88+ with Cargo to build from source (edition 2024).

Optional, depending on the features used:

- Windows SDK Debugging Tools (`dbgeng.dll`, `winext\`, `winxp\`) for kernel
  debugging.
- A host x64dbg tree with the x64dbg-MCP plugins for user-mode debugging.
- A slavecomputer-compatible guest HTTP agent for the fast guest-execution path;
  native VIX works without it.
- An MCP client (Claude Code or another stdio MCP host).

Target guest:

- A running Windows VM with VMware Tools for guest operations.
- Guest credentials (for VIX/bootstrap) or a working in-guest agent.
- For KDNET: `bcdedit /debug on` and matching `net` hostip/port/key settings.

## Installation

### Build from source

Clone or copy this repository onto the Windows host, then build the server and
its helpers together:

```bash
cargo build --release
```

The deliverables are siblings:

```text
target/release/ntwork-mcp.exe
target/release/ntwork-kd-worker.exe
target/release/ntwork-guest-agent.exe
```

Keep them in the same directory. The server locates the worker next to its own
executable; deploying only one of the two breaks kernel debugging.

### Create the configuration

```powershell
Copy-Item config.example.json config.json
```

Edit `config.json` with the host VM paths, guest credentials, and optional
x64dbg/DbgEng paths. `config.json` contains secrets and is ignored by git.
Configuration search order: `--config`, `NTWORK_MCP_CONFIG`, `config.json` /
`appsettings.json` next to the executable, then the current directory.

### Register the MCP server

MCP client configuration (stdio):

```json
{
  "mcpServers": {
    "ntwork-mcp": {
      "command": "C:\\path\\to\\ntwork-mcp\\target\\release\\ntwork-mcp.exe",
      "args": ["--config", "C:\\path\\to\\ntwork-mcp\\config.json"]
    }
  }
}
```

CLI: `-c/--config <PATH>`, `-h/--help`, `-V/--version`. Logs go to stderr; set
`NTWORK_MCP_LOG=debug` for verbose output.

> Windows locks a running executable. If the MCP server is running,
> `cargo build --release` may fail with "access denied"; reconnect or stop the
> MCP server before replacing the release binary. Rebuilding recreates the
> debug cache under `target/debug`.

## Quick start

After the MCP server is registered, ask the client to:

1. Call `get_system_state` and `vm_list` to see the active VM and its resources.
2. Call `vm_select` for the target VM, then `vm_start` if it is powered off.
3. Use `guest_run_command` / `guest_transfer_to_vm` for guest work; every result
   reports its backend and execution identity.
4. For user-mode debugging, call `umd_status` and then `umd_ensure`; forward
   debugger calls with `umd_list_tools` / `umd_call`.
5. For kernel debugging, call `kd_connect`, inspect with `kd_execute`, manage
   breakpoints with `kd_breakpoint`, and finish with `kd_disconnect`.

Typical kernel-debugging sequence:

```text
get_system_state -> vm_select -> kd_status -> kd_connect
kd_execute "vertarget" -> kd_execute "!process 0 0"
kd_breakpoint set nt!NtQuerySystemInformation
kd_control continue -> kd_wait_for_event 15
kd_execute "k" -> kd_breakpoint delete 0
kd_control continue -> kd_disconnect
```

While `kd_status` reports `frozen=true`, guest commands are refused. Resume with
`kd_control action=continue` before doing guest work.

## Configuration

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
| `RestoreTab` | Reopen this VM's Workstation tab after snapshot operations when the VM is running. Default true |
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

## MCP tools (36)

| Tool | Purpose |
| --- | --- |
| `get_system_state` | Active VM, power, Tools, per-VM resources, guest backends, boot health |
| `vm_list` | All configured VMs and their power/resources; read-only |
| `vm_select` / `vm_set_target` | Select a configured VM / an arbitrary .vmx path |
| `vm_start` / `vm_stop` / `vm_restart` / `vm_pause` / `vm_resume` | Power control |
| `vm_snapshot_list` / `vm_snapshot_create` / `vm_snapshot_restore` / `vm_snapshot_delete` | Snapshots |
| `vm_screenshot` | Monitor-aware guest/host capture with automatic fallback; returns an image block |
| `guest_run_command` | Run cmd.exe in the guest; sync or async; backend auto/agent/vix |
| `guest_job` | Job status/output/wait/cancel/list |
| `guest_transfer_to_vm` / `guest_transfer_from_vm` | Host <-> guest file copy |
| `guest_agent` | Inspect, upgrade, or provision the self-contained ntwork guest agent |
| `guest_observe` | Fast agent-native screenshot with foreground/cursor metadata and inline preview |
| `guest_input` | Mouse/keyboard input on the active interactive guest desktop |
| `guest_act` | Ordered input batch with an optional final observation |
| `guest_uia` | Bounded UI Automation tree and element-level actions |
| `guest_window` | List and control existing top-level guest windows |
| `guest_clipboard` | Read, write, or clear clipboard text |
| `umd_status` | Read-only x64dbg/x64dbg-mcp dependency report for the active VM |
| `umd_ensure` | Probe, deploy, configure, launch, and verify the active VM's debugger |
| `umd_list_tools` | Forward `tools/list`; optionally return one tool's inputSchema |
| `umd_call` | Forward an arbitrary x64dbg-mcp `tools/call` to the active VM |
| `kd_status` | KDNET state, frozen flag, last event, extensions, preflight report |
| `kd_connect` / `kd_disconnect` | Attach KDNET / detach and resume the target |
| `kd_control` | break, continue, step_into, or step_over |
| `kd_execute` | Run a WinDbg command while halted and capture full output |
| `kd_wait_for_event` | Wait for a breakpoint/exception; timeout leaves the target running |
| `kd_breakpoint` | set/list/delete/enable/disable kernel breakpoints |

## Guest operations

### Dual channel and execution identity

Guest execution picks a backend per call:

- `backend=auto` (default): use the self-contained ntwork guest agent when
  healthy, otherwise native VIX.
- `backend=agent`: require the guest agent (the self-contained agent or an
  API-compatible external one). Commands usually run as `nt authority\system`
  because `guest_agent ensure` installs the local agent as a SYSTEM scheduled
  task. This is verified with `whoami` and reported as the job identity.
- `backend=vix`: force native VMware VIX. Commands run as `GuestUsername` and do
  not require any in-guest installation.

Every job/result prints `Backend` and `Identity`. Use `backend=vix` when user
profile paths, mapped drives, user-level permissions, or locale policies matter.
Use `backend=agent` for speed or when SYSTEM permissions are required. The agent
can run up to four jobs concurrently; VIX guest operations are serialized.

Agent resolution: explicit `Guest.AgentBaseUrl`, otherwise `getGuestIPAddress`
plus `Guest.AgentPort`. Health checks are cached; an unreachable agent falls back
to VIX in `auto` mode.

### Self-contained guest agent

`guest_agent action=ensure` deploys the sibling `ntwork-guest-agent.exe` into
`C:\ProgramData\ntwork-mcp`, installs a SYSTEM scheduled task, opens the
configured TCP port, and waits for `/health`. It requires a running VM, VMware
Tools, guest credentials, and administrator rights in the guest. The agent
implements the command/job/file API used by `backend=agent`; an external
slavecomputer-style agent is API-compatible but is no longer required. If an
external agent already owns the configured port, `ensure` reports the conflict
instead of stopping it. An older self-contained agent without the current
screenshot/desktop features is stopped, replaced, and restarted by `ensure`.

**Security: the agent HTTP API is intentionally unauthenticated.** It is designed
only for trusted, disposable lab/test VMs that may be compromised without
consequence (for example, malware or exploit analysis VMs), on a `LocalSubnet`
firewall rule. Never expose the agent port to production, shared, or untrusted
networks. The command, file, input, window, clipboard, and UIA surfaces grant
full interactive control of the guest.

`guest_observe` is the fast observation path for GUI automation. It captures the
active interactive desktop through the self-contained agent, saves a
full-resolution image (JPEG by default; PNG with `format=png`), and returns an
inline JPEG preview plus foreground window, process, cursor, session, and DPI
metadata. The agent-native path avoids `vmrun captureScreen` overhead and is
typically a few hundred milliseconds. `vm_screenshot` remains the recommended
boot/login and fallback path.

`guest_input` drives the active interactive desktop through the self-contained
agent. Actions are `move`, `click`, `double_click`, `triple_click`,
`right_click`, `middle_click`, `mouse_down`, `mouse_up`, `drag`, `wheel`,
`scroll`, `key`, `hold_key`, `text`, `wait`, and `cursor_position`; mouse
coordinates are guest primary-screen pixels. `drag` takes `to_x`/`to_y`,
`hold_key`/`wait` take `duration_ms`, `scroll` takes `direction`/`amount`, and
`key` can repeat. `guest_act` executes an ordered batch and can return a final
`guest_observe` image. Input and capture are performed by a helper launched into
the logged-in session, so the guest must be logged in and unlocked; lock screen,
UAC/secure desktop, and disconnected RDP sessions cannot be controlled. Input is
refused while the kernel is frozen.

`guest_uia` exposes a bounded Windows UI Automation control-view tree and
element-level actions: `invoke`, `set_value`, `focus`, `select`, `expand`,
`collapse`, `toggle`, and `scroll_into_view`. Node ids are positional paths such
as `foreground|root/0/2` (or `hwnd:<id>|root/...`) and are valid for the current
UI tree; re-observe after the UI changes. `guest_window` lists visible top-level
windows and can focus, move, resize, minimize, maximize, or restore them.
Application launch is intentionally omitted because `guest_run_command` already
covers it. `guest_clipboard` reads, writes, or clears Unicode clipboard text.
These operations also use the active-session helper and are refused while the
kernel is frozen.

### Commands and jobs

`guest_run_command` wraps the command in a guest batch file and executes it with
cmd.exe. This supports multi-line commands, quotes, and shell syntax. Output and
exit code are captured.

- `mode=sync` waits for completion and returns stdout/stderr plus the exit code.
- `mode=async` returns a job id immediately. Use `guest_job`:
  - `status` - metadata, backend, identity, exit code, reason
  - `output` - paged stdout/stderr with byte offsets (max 1 MiB per page)
  - `wait` - wait for a terminal state, then return the first 1 MiB of each stream
  - `cancel` - request cancellation; the agent kills its process tree, VIX is
    best-effort
  - `list` - recent jobs
- A process that returns a non-zero exit code is reported as `failed` with its exit
  code (both channels).
- Command output is retained on the host up to 64 MiB per stream; longer output is
  truncated. Jobs are kept in memory while the MCP server runs; output files remain
  under the host temp directory.
- Timeouts include agent queue time. On a VIX timeout, vmrun is terminated and
  cleanup is attempted; the guest process may still run briefly.

### File transfer

`guest_transfer_to_vm` and `guest_transfer_from_vm` use the selected backend:

- agent: HTTP streamed upload/download with SHA-256 validation on upload
- VIX: `copyFileFromHostToGuest` / `copyFileFromGuestToHost`

Downloads are written to a host temp file and committed atomically. Parent
directories are created when possible. `overwrite` defaults to true. Large files
are limited by VIX copy speed; the agent path is substantially faster.

### Prerequisites and empty passwords

Guest operations require power=running and VMware Tools=running. Empty guest
passwords work only when the guest policy allows blank-password logon:

1. `secpol.msc` -> Local Policies -> Security Options -> "Accounts: Limit local
   account use of blank passwords to console logon only" -> Disabled
2. Or, as administrator:
   ```powershell
   Set-ItemProperty -Path 'HKLM:\SYSTEM\CurrentControlSet\Control\Lsa' `
     -Name LimitBlankPasswordUse -Value 0 -Type DWord
   ```
3. Reboot the guest.
4. Always pass an explicit empty `-gp` value (the server does).

Newer VMware Tools builds may still refuse blank passwords and VMware exposes no
official switch. Alternatives: a dedicated local admin account with a non-empty
password for MCP, an in-guest HTTP agent (agent fast path), or a non-empty
password plus autologon.

If no agent is installed, the native VIX path works with no guest-side setup,
provided the guest credentials/policy allow login.

### Performance

On the reference lab (Win10 22H2, agent running as SYSTEM):

- agent sync command round trip: roughly 0.03-0.1 s
- agent file upload/download of a small file: ~0.4 s / <0.1 s
- native VIX command round trip: roughly 4-6 s (batch upload + run + output copy)
- VIX file copy of a small file: roughly 1-3 s

The agent is the preferred fast path; VIX remains the portable fallback.

## User-mode debugging (x64dbg + x64dbg-mcp)

This server does not implement a debugger. It manages the prerequisites for
x64dbg-mcp inside the guest and proxies MCP calls to it. User-mode debugging is
x64dbg-mcp only; Frida and dbgsrv are intentionally not integrated because their
measured throughput was lower and x64dbg is a functional superset.

Requirements:

- a host x64dbg tree with `x64dbg-MCP-Server.dp64` in `x64\plugins` and
  `x64dbg-MCP-Server.dp32` in `x32\plugins`, configured as
  `UserModeDebug.X64dbgPath`
- a running VM with VMware Tools and working guest credentials
- guest network reachability to the debugger's listener
- the in-guest HTTP agent for `LaunchMode=system`; interactive launch uses VIX

### Dependency chain

`umd_ensure` (and any `umd_call`/`umd_list_tools` with `auto_ensure=true`) runs:

1. **Reuse an existing listener.** Probe guest ports 9094 (x64dbg.exe) and 9095
   (x32dbg.exe). If one is open, find `mcp_config.json` next to the running
   executable, read its bearer token, verify it with JSON-RPC `ping`, and use it.
2. **Use a guest install.** If no listener is open, search `C:\Tools` for a
   standard x64dbg layout (preferring `C:\Tools\x64dbg\x64\x64dbg.exe` and
   `C:\Tools\x64dbg\x32\x32dbg.exe`). Ensure the MCP plugin and config exist,
   then launch it.
3. **Deploy from the host.** If no guest install exists, zip the host
   `X64dbgPath` tree, upload it, extract it to `C:\Tools\x64dbg`, create
   `C:\Tools\x64dbg.exe`, `C:\Tools\x32dbg.exe`, and `C:\Tools\x86dbg.exe`
   symlinks, write the per-architecture configs, then launch. The first run
   uploads roughly 100 MB.

The tool never silently kills a debugger. If an x64dbg process is already running
but its listener is closed (for example, the plugin was not loaded at startup),
close that instance and retry. A pending UAC consent prompt also blocks an
automatic launch; approve or dismiss it, or use `LaunchMode=system`.

### Configuration and authentication

x64dbg-mcp requires a bearer token on every request and has no option to disable
authentication. For each architecture the server merges and writes
`mcp_config.json` next to the debugger executable:

```json
{
  "IpAddress": "0.0.0.0",
  "Port": 9094,
  "AutoStart": true,
  "AuthToken": "<32 hex characters>"
}
```

`IpAddress` must remain `0.0.0.0`; binding to `127.0.0.1` makes the listener
unreachable from the host. Existing tokens are preserved; a token is generated
only when neither the file nor `UserModeDebug.AuthToken` provides one. Tokens are
never logged or returned by a tool. Windows Firewall inbound rules for TCP
9094/9095 are created or refreshed through the agent when possible.

### Launch modes

- `interactive` (VIX `runProgramInGuest -interactive -noWait`): prefers the guest
  user's interactive session and is the first choice of `auto`.
- `system` (WMI `Win32_Process.Create` invoked through the guest agent): starts a
  detached SYSTEM process. This is necessary because the agent's Windows job
  object terminates child processes when the job closes. The debugger survives
  the job and remains controllable through the proxy.
- `auto`: tries interactive VIX first, waits briefly for the listener or process,
  then falls back to the detached SYSTEM launch if no process or UAC prompt
  appeared.

`umd_ensure` accepts an optional `launch_mode` argument to override
`UserModeDebug.LaunchMode` for one call.

### Proxy behavior

x64dbg-mcp binds one debugger server per guest. This server is the multiplexer:

- `umd_list_tools` forwards `tools/list` and can return one tool's inputSchema.
- `umd_call` forwards `tools/call` with a JSON `arguments` object.
- Calls always target the **active VM**. After `vm_select`, the next debugger call
  binds to that VM's listener instead of the previous one.
- Tool names are the plugin's CamelCase names, for example `GetDebugState`,
  `LoadBinary` (`filePath`), `AttachProcess` (`pid`), `SetBreakpoint`,
  `ReadMemory`, `GetAllRegisters`, `ExecuteDebuggerCommand` (`command`), and
  `WaitForPause`. The tested plugin build exposes 80 tools.
- A timeout or transport failure is never retried because the debugger command
  may already have executed. An HTTP 401 is retried once after re-reading the
  token, because an auth-rejected request was not executed.
- `DumpMemory` sizes are normalized in the forwarding layer. Plain decimal values
  (48 or "48"), `0x` forms, and `h`/`n` suffix forms are all converted to an
  explicit `0x` size in the equivalent x64dbg `savedata` command. This corrects
  x64dbg-mcp's own decimal-into-hex size formatting: 48, "0x30", "30h", and "48n"
  all dump exactly 48 bytes. Explicit `0x` strings are preserved; `h`/`n` are
  normalized to `0x` because this x64dbg build evaluates those suffixes as 0.

Typical flow:

```text
vm_start -> umd_status -> umd_ensure -> umd_list_tools
umd_call(GetDebugState) -> umd_call(LoadBinary, {"filePath":"C:\\Windows\\System32\\notepad.exe"})
umd_call(GetAllRegisters) -> umd_call(StopDebug)
```

## Kernel debugging (KDNET + DbgEng)

Kernel debugging is KDNET-only. A separate `ntwork-kd-worker.exe` process owns
DbgEng, so a transport wait, symbol load, or engine fault cannot block the VM/guest
MCP server. The worker is started on `kd_connect` and killed on `kd_disconnect`;
the target VM is always the active VM.

`kd_connect` performs:

1. **UDP preflight.** Enumerate the UDP port owner with `GetExtendedUdpTable`
   (TCP checks are insufficient for KDNET), then hold an exclusive UDP bind probe.
   The probe is released before the worker attaches. An occupied port is refused
   with the owning process and PID.
2. **Guest BCD verification** (when the guest agent/VIX is reachable): `debugtype`,
   `hostip`, `port`, and a SHA-256 fingerprint of the key are read through a
   guest command. The key itself is never printed or returned. A port or
   fingerprint mismatch is refused with the correct next action.
3. **Engine attach.** The worker loads `dbgeng.dll` from `KernelDebug.EnginePath`,
   sets the configured symbol path and extension path, and connects with
   `net:port=<port>,key=<key>`. `DEBUG_ENGOPT_INITIAL_BREAK` stops the target at
   its first event; the worker consumes the synthetic break-in artifact so the
   first user `go` runs to a real breakpoint.
4. **Extensions.** `winext;winxp` extensions (`kdexts`, `ext`, `kext`, `uext`,
   DbgEngCoreDMExt, DbgModelApiXtn, JsProvider) and optional scripts are loaded;
   per-extension warnings are reported.

### Stable host address

KDNET stores the debugger host's IP in the target BCD, not in this server's
config. A Wi-Fi or DHCP address that changes makes the stored hostip invalid and
can break kernel debugging even though the VM and agent are healthy. Prefer a
stable host virtual-adapter address, for example the host-side address of a
VMware host-only network, and keep it fixed. A VMnet8 NAT host adapter may not
be reachable from a NAT guest; a host-only VMnet adapter or a dedicated
host-only NIC is the more reliable dependency. If the selected host address
changes, update the guest with `bcdedit /set {dbgsettings} hostip <address>` and
reboot. Preflight reports a guest hostip that is not assigned locally.

### State and guest guard

`kd_status` reports the engine's authoritative execution status: `Go`, `Break`,
`StepOver`, `StepInto`, or `NoDebuggee`, plus `frozen=true` when the kernel is
stopped. VMware's VM power state still says `running` while the kernel is frozen,
so use `kd_status`/`get_system_state`, not `vm_list`, before guest work.

While the kernel is frozen, `guest_run_command`, `guest_job` submissions, and
guest file transfers are refused with a message to call
`kd_control action=continue` first. `kd_wait_for_event` uses the event pump and
never calls `SetInterrupt` for a timeout: a timeout leaves the target running.
`kd_control action=break` is the explicit way to halt a running target.

`vm_select`, `vm_stop`, `vm_restart`, and `vm_snapshot_restore` disconnect kernel
debugging first. A lost DbgEng session means the debugger transport is gone; it
does not prove the VM is stopped. Verify the guest before concluding anything,
then reconnect.

### Symbols and breakpoints

Kernel symbols load lazily from `KernelDebug.SymbolPath`. The default is:

```text
srv*%ProgramData%\Dbg\sym*https://msdl.microsoft.com/download/symbols
```

`kd_breakpoint` uses the DbgEng breakpoint API, not command-text parsing. Set,
delete, enable, and disable require a halted target. An expression that does not
resolve is rejected and removed rather than left as a deferred breakpoint;
enabling an unresolved breakpoint on a live kernel can make the engine lose the
wait. If a non-exported symbol does not resolve, run:

```text
kd_execute command=".reload /f nt"
```

then set the breakpoint again. Exported symbols such as `nt!NtCreateFile` and
`nt!NtQuerySystemInformation` work without private symbols. A zero-byte file in
the symbol cache (for example an interrupted download) produces `dia error
0x8007000e` and export-only symbols; remove/move that cache entry and reload.

### Commands and extensions

`kd_execute` supports WinDbg commands such as `vertarget`, `k`, `r`, `lm`,
`!process 0 0`, `!handle`, `.reload /f nt`, and `dx @$curprocess`. Execution
control commands (`g`, `t`, `p`, `gu`, `q`, `.detach`, `.restart`, `.reboot`) are
blocked; use `kd_control` or `kd_disconnect`. JavaScript (`JsProvider.dll`) is
loaded, so `.scriptload` and `dx` work. WinDbgX gallery extensions that are
host-level `.settings` files are not loaded by bare DbgEng; pass a JS/extension
through `KernelDebug.Scripts` or load it explicitly with `kd_execute`.

## VM lifecycle behavior

### GUI default and Workstation tab preservation

`Headless` defaults to false and `vm_start` defaults to the GUI, so a VM started
by this server keeps its VMware Workstation tab. `headless=true` is strictly
opt-in for background automation.

Offline snapshot create/delete closes the VM's Workstation tab. The server
focuses or reopens the tab with `vmware.exe <vmx>` (no `-x`) only when the VM is
already running, Workstation is running, and the VM's `RestoreTab` is true.
For a powered-off VM the tab is deliberately left closed: Workstation 17 has
been observed powering an offline VM on while reopening its snapshot tab. Open
it manually with `vmware.exe <vmx>` when needed. Tab focus is idempotent and does
not duplicate an existing tab.

### Boot health, desktop settle, and screenshots

After start/restart/auto-start, the server waits up to `ToolsWaitSeconds` for
VMware Tools, then `DesktopSettleSeconds` for the guest desktop. Boot-watch state
is shown by `get_system_state`; a VM that never brings Tools up is flagged as a
suspected boot anomaly (Startup Repair, BSOD, stalled boot).

Warning results automatically include a screenshot. `vm_screenshot` chooses the
capture backend from the Workstation window's monitor:

- **Workstation on a non-primary monitor:** try the host-side `PrintWindow`
  capture of the Workstation window first (after focusing the VM tab), then fall
  back to guest `vmrun captureScreen`.
- **Workstation on the primary monitor, or no GUI window:** try guest
  `vmrun captureScreen` first, then fall back to the host window.

The host path sets the capture thread to per-monitor-v2 DPI awareness before
calling `GetWindowRect`/`PrintWindow`. Without that, Windows returns virtualized
logical coordinates while the compositor paints physical pixels, which produces
the zoomed/partially cropped image seen on secondary monitors with different DPI.
Host captures include the Workstation chrome; guest captures are the clean guest
framebuffer. Raw PNGs are saved to disk; a downscaled JPEG is returned inline.
The tool text states which backend was used and, for fallbacks, why.

### Running encrypted VMs and snapshots

VMware VIX cannot snapshot or revert a running encrypted VM. The server returns
the stop -> snapshot while off -> start workflow. Offline encrypted snapshots
work. An offline `deleteSnapshot` may report a spurious "cannot read the VM
configuration file" error after the snapshot was actually removed; the server
re-verifies the snapshot list before reporting failure.

### Snapshot safety

- deletion is opt-in per VM (`Snapshots.DeleteEnabled=false` by default)
- protected names are case-insensitive
- the last remaining snapshot is protected by default
- delete checks existence and suggests correct case when needed
- `vm_snapshot_list show_tree=true detect_current=true` restores the snapshot
  tree and, when the VM is running, compares the guest Windows build (`cmd /c
  ver`) with snapshot names such as `26100.9974`. This is a heuristic because
  `vmrun` does not expose a current-snapshot marker; non-version snapshot names
  (for example `last_good`) cannot be matched by build.

### Stability and security

- all vmrun invocations are serialized and timeout-bounded
- timeouts kill vmrun only, not VMware's VM processes
- state is cached briefly so status queries do not queue behind long operations
- vmrun output is decoded as UTF-8, the system ANSI code page, or UTF-16 BOM;
  guest batch files are encoded in the guest ANSI code page for VIX
- passwords never appear in logs, errors, or tool output
- VM encryption is re-detected from the .vmx on every access, so a stale
  `VmPassword` after decryption is ignored
- guest temp cleanup uses a batch file (VIX argument handling breaks direct
  `cmd /c del` with spaces) and agent-side deletion; verified no leftover files

## Development

Build and test:

```bash
cargo build --release
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

The smoke harness drives the MCP server over stdio and is the quickest
end-to-end check:

```bash
python -I scripts/mcp_smoke.py --config config.json readonly
python -I scripts/mcp_smoke.py --config config.json --vm <VM_NAME> guest-smoke
python -I scripts/mcp_smoke.py --config config.json --vm <VM_NAME> kd-smoke
python -I scripts/mcp_smoke.py --config config.json --vm <VM_NAME> agent-smoke
```

Modes: `readonly`, `screenshot`, `offline-snapshots`, `boot-screenshot`,
`boot-fallback`, `guest-smoke`, `lifecycle`, `umd-smoke`, `umd-attach`,
`kd-smoke`, `agent-smoke`, `agent-ui-smoke`. `umd-smoke` may deploy roughly 100 MB
on first use; `kd-smoke` needs a running KDNET-enabled VM and leaves it powered on
and running. `agent-smoke` also exercises `guest_observe` and `guest_act`;
`agent-ui-smoke` exercises window listing, clipboard round-trip, and a UIA tree.

Source layout:

```text
src/server.rs       MCP tools and server instructions
src/vm/             vmrun-backed lifecycle, snapshots, screenshots
src/guest/          jobs, VIX execution, guest-agent client/deployment
src/guest_agent/    self-contained agent HTTP API, screen/desktop helpers, UIA
src/umd/            x64dbg dependency chain and x64dbg-mcp proxy
src/kd/             KDNET preflight, DbgEng worker, manager
scripts/            smoke harness
docs/               language documentation
```

## Verification

- Unit tests and lint checks pass: 82 tests, `clippy -D warnings`, `fmt --check`.
- MCP stdio: 36 tools registered; state, list, select, and tool discovery verified.
- Self-contained agent: deployed over VIX, installed as a SYSTEM scheduled task,
  served commands/jobs/files, returned agent-native screenshots with foreground
  metadata, executed input batches, and injected mouse/keyboard/text/drag through
  the interactive-session helper into Notepad; verified with guest screenshots.
- Desktop layer: window list/focus, clipboard set/get/clear, UIA tree, UIA
  `set_value` on Notepad's edit control, and UIA `invoke` on its File menu were
  verified live; `agent-ui-smoke` covers the read-only checks.
- Guest operations: both backends, identity reporting, sync/async jobs,
  timeout/cancel, file upload/download, and cleanup verified on Windows 10/11
  test guests.
- VM lifecycle and snapshots: GUI start, Tools/desktop settle, pause/resume,
  restart/stop, offline encrypted snapshot create/list/restore/delete, and tab
  reopen verified.
- User-mode debugging: x64dbg deployment, token reuse, x64/x86 tool forwarding,
  and interactive/SYSTEM launch verified.
- Kernel debugging: KDNET preflight, initial break, breakpoint management,
  timeout semantics, guest-operation guard, symbol loading, extensions/JS,
  command execution, and real bugcheck analysis verified.
- Screenshots: guest capture, host Workstation capture, mixed-DPI secondary
  monitor handling, and backend fallback verified.
- Guest authentication, Chinese output encoding, and concurrent agent jobs
  verified on the lab guests.

## Roadmap

- Planned: guest process listing/kill, richer file/directory tools, TTD
  integration, and host-side boot recovery automation (screenshots exist; add
  targeted mouse/keyboard actions for Startup Repair, BSOD, and login screens).
- Kernel debugging follow-ups: native wrappers for selected DbgEng operations,
  additional WinDbgX extension parity, token/session prewarming, and dump-file
  targets.
- User-mode debugging follow-ups: expose a selected subset of x64dbg-mcp tools as
  native MCP tools, add an explicit debugger stop/restart helper, and improve
  token rotation and multi-VM session prewarming.
- Optional: auto-deploy a Rust guest helper for systems where the existing agent
  is not installed and VIX guest auth is unavailable.
- Consider `vmcli MKS captureScreenshot` as an additional capture backend after
  encrypted VMs are decrypted.

## License

MIT. See [LICENSE](LICENSE).
