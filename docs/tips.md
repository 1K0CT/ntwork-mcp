# Tips and detailed behavior

[English](tips.md) | [简体中文](tips.zh-CN.md)

Operational details moved out of the main README. Return to the
[README](../README.md), or see [Configuration](configuration.md).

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

## User-mode debugging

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

## Kernel debugging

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

## VM lifecycle, snapshots, and screenshots

### GUI default and Workstation tab preservation

`Headless` defaults to false and `vm_start` defaults to the GUI, so a VM started
by this server keeps its VMware Workstation tab. `headless=true` is strictly
opt-in for background automation.

Offline snapshot create/delete closes the VM's Workstation tab. When Workstation
is running and the VM's `RestoreTab` is true, the server reopens it: running VMs
use `vmware.exe <vmx>` to focus the existing tab, while powered-off VMs use
`vmware.exe -t <vmx>` to restore a tab without powering on. Plain
`vmware.exe <vmx>` was observed powering an offline VM on in this situation;
`-t` avoids that auto-start. Tab focus is idempotent and does not duplicate an
existing tab.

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
