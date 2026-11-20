# Phase 3.5 research: KDNET kernel debugging for phase 4

Status: implemented in phase 4 under `src/kd/`; this document remains the design
record and validation plan.
Date: 2026-11-20.
Scope: KDNET only. Serial/pipe transports are intentionally out of scope.

## 1. Executive summary

Phase 4 should keep KDNET as the only kernel transport and should not copy the
current windbg-mcp implementation as-is. The following design is recommended:

1. **Use a dedicated DbgEng worker process** for the KDNET session. A live kernel
   requires `WaitForEvent(INFINITE)`, and a wedged KDNET wait cannot be safely
   cancelled in-process. The MCP server can kill and restart the worker without
   taking down VMware/guest management.
2. **Run a UDP port preflight before AttachKernel.** Check the local UDP port
   owner with `GetExtendedUdpTable`, attempt an exclusive UDP bind, check
   Windows Firewall, and compare the guest's `bcdedit /dbgsettings` hostip/port
   and key fingerprint with the host configuration. Return specific errors
   instead of the current generic `E_FAIL`/timeout message.
3. **Make execution status authoritative.** Query
   `IDebugControl::GetExecutionStatus` and maintain state from event callbacks.
   Expose `kd_exec_status`, `kd_connected`, `kd_break_reason`,
   `guest_ops_available`, and the VM power state in one state response.
   Guest tools must refuse immediately when the kernel is stopped instead of
   timing out in vmrun.
4. **Do not use SetInterrupt for wait timeouts.** `SetInterrupt(ACTIVE)` breaks
   the target and can synthesize a first-chance exception. The current
   `kd_wait_for_event` mistakes that for a real debug event and leaves the VM
   frozen. Implement waits as an event-queue condition variable while the pump
   stays in `WaitForEvent(INFINITE)`.
5. **Use DbgEng breakpoint objects and output callbacks.** Replace command-text
   breakpoint strings and console scraping with `IDebugBreakpoint`,
   `IDebugEventCallbacks`, and `IDebugOutputCallbacks`.
6. **Load the real debugger engine and extensions.** `FindDebuggerDirectory`
   currently misses the installed Windows SDK debugger root; System32
   `dbgeng.dll` is loaded, which has no extension/JS ecosystem. Use an explicit
   engine path and
   `_NT_DEBUGGER_EXTENSION_PATH` containing `winext` and `winxp`. Native
   `kdexts.dll` restores `!handle`; `JsProvider.dll` plus `.scriptload` and `dx`
   work in a bare DbgEng session.
7. **Handle WinDbgX-specific extension gallery separately.** The XML Extension
   Gallery and `.settings` command are WinDbgX host features; bare DbgEng
   rejects `.settings`. For full gallery/JS parity, use WinDbgX as a debugging
   server and connect from Rust with `DebugConnect` plus DbgEng callbacks. For a
   headless, lowest-latency default, use direct DbgEng and explicitly load the
   required native/JS components.
8. **Never expose KDNET keys.** The current windbg-mcp prints keys in `vm_list`,
   in the server instructions, and in the AttachKernel log. Phase 4 must print
   only a key fingerprint or "configured", never the key.

## 2. Critical finding in the current lab configuration

The running windbg-mcp instance and the guest are not configured for the same
KDNET port. Separately, `FindDebuggerDirectory` does not search the installed
Windows SDK debugger root, so the default DLL lookup resolves to
`C:\Windows\System32\dbgeng.dll` unless an app-local engine copy exists.

- windbg-mcp `appsettings.json` (Win11_x64_LTSC): KDNET port `50002`.
- ntwork-mcp `config.json` (Win11_x64_LTSC): KDNET port `50010`.
- Guest `bcdedit /dbgsettings`: `debugtype NET`, `hostip 172.18.32.95`,
  `port 50010`.
- The SHA-256 fingerprints of the configured host key and the guest BCD key are
  identical (values intentionally not recorded in this document).
- The guest can ping `172.18.32.95`; the host owns that address on the WLAN
  adapter. The guest also has a "Microsoft Kernel Debug Network Adapter".
- A temporary windbg-mcp instance configured for port `50010` connected in about
  3 seconds. The currently configured `50002` does not match the target.

ntwork-mcp is already aligned with the guest at 50010. The stale side is the
reference windbg-mcp configuration (and its running instance), which still
reports 50002. Phase 4 should use ntwork-mcp's 50010 setting. The temporary
windbg-mcp instance used for validation was changed to 50010 and connected
successfully.

Action: keep ntwork-mcp and the guest at 50010, or update the reference
windbg-mcp `appsettings.json` if it is to be used for further comparisons. Do
not change either side blindly without checking both.

Immediate actions for the current windbg-mcp usage:

1. Align the reference windbg-mcp `Kdnet.Port` (currently 50002) with the guest
   and ntwork-mcp (50010), or stop using that reference instance for KDNET.
   Restart the MCP server after changing its config.
2. Do not rely on `vm_list` for kernel state. Use `get_system_state` until
   phase 4 adds KD state to every VM-state response.
3. Stop using `kd_wait_for_event` as a timeout primitive until its synthetic
   interrupt is fixed; it can leave the target frozen and report a false event.
4. Remove KDNET keys from `vm_list`, server instructions, and DbgEng logs.
5. Set an explicit SDK/WinDbgX engine path and extension path; System32
   `dbgeng.dll` has no extension/JS ecosystem.

## 3. windbg-mcp implementation review

Relevant source areas:

- `src/WinDbgMCP.Server/KernelDebug/DbgEngManager.cs`
- `src/WinDbgMCP.Server/KernelDebug/DbgEngThread.cs`
- `src/WinDbgMCP.Server/KernelDebug/OutputCapture.cs`
- `src/WinDbgMCP.Server/KernelDebug/DebugEventCallbacks.cs`
- `src/WinDbgMCP.Server/State/StateCoordinator.cs`
- `src/WinDbgMCP.Server/State/SystemState.cs`
- `src/WinDbgMCP.Server/Tools/VmTools.cs`
- `src/WinDbgMCP.Server/Program.cs`

### 3.1 Positive parts to keep

- DbgEng COM is used instead of scraping a debugger console.
- All DbgEng operations are marshalled to a dedicated MTA thread.
- Output and event callbacks are implemented.
- Guest tool preconditions already contain a "kernel debugger froze the VM"
  check.
- The current Debug build tested on 2026-11-20 showed the right behavior at a
  breakpoint: `get_system_state` reported `Execution Status: Break`,
  `Guest Ops Available: False`, and a guest command was refused immediately
  with the correct `kd_continue` hint.

### 3.2 Defects and gaps

#### A. No KDNET port preflight

`ConnectKernelAsync` builds `net:port=<port>,key=<key>` and calls
`AttachKernel` directly. It does not check local UDP ownership, firewall rules,
or the guest's BCD settings. The generic failure message lists several possible
causes, including "another debugger", which does not identify a local port
conflict.

Live reproduction: while a Python UDP socket held port 50010,
`kd_connect` returned `AttachKernel failed: E_FAIL` in 0.1 s. The message was
the generic `KdConnectFailed` text and did not name the owning process or port.
This is exactly the misleading diagnostic described in the phase 3.5 goal.

#### B. Wrong DEBUG_STATUS mapping

`State/SystemState.cs` declares:

```
NoDebuggee=0, Go=1, StepInto=2, StepOver=3, StepBranch=4,
Break=6, GoHandled=7, GoNotHandled=8
```

The real dbgeng values are:

| Constant | Value |
| --- | --- |
| `DEBUG_STATUS_NO_DEBUGGEE` | 7 |
| `DEBUG_STATUS_GO` | 1 |
| `DEBUG_STATUS_GO_HANDLED` | 2 |
| `DEBUG_STATUS_GO_NOT_HANDLED` | 3 |
| `DEBUG_STATUS_STEP_OVER` | 4 |
| `DEBUG_STATUS_STEP_INTO` | 5 |
| `DEBUG_STATUS_BREAK` | 6 |
| `DEBUG_STATUS_STEP_BRANCH` | 8 |

Break and Go happen to match. NoDebuggee, StepInto/StepOver, StepBranch, and
GoHandled/GoNotHandled are misreported. Connection loss and stepping can leave
the state machine wrong. Phase 4 must use the dbgeng constants exactly.

#### C. Execution status is cached, not queried

`DbgEngManager.GetExecutionStatus` returns
`_eventCallbacks.LastExecutionStatus`, which is updated only by
`ChangeEngineState`. The authoritative value is available from
`IDebugControl::GetExecutionStatus` and should be queried on the engine thread
when not blocked, or maintained from callbacks with an explicit freshness
time. Do not treat a cached callback value as the only source of truth.

#### D. SetKdConnected unconditionally sets Break

`StateCoordinator.SetKdConnected` sets `KdExecStatus = Break` regardless of the
connect result. `ConnectKernelAsync` can return "Target is running freely" on a
wait timeout, so the state can claim Break when the target is Go. Set the state
from the actual status returned by the engine.

#### E. kd_wait_for_event timeout breaks the target and reports a false event

`WaitForEventAsync` sets `PumpEnabled = false`, arms a timer that calls
`SetInterrupt(DEBUG_INTERRUPT_ACTIVE)`, and calls `WaitForEvent(INFINITE)`.
When the timer fires, the engine requests a break; the method then reads
`.lastevent`, treats the result as a real event, and returns:
`Debug event received! Target is now halted.`

Live reproduction: after `kd_continue` and a 4 s
`kd_wait_for_event`, the result was:

```
Debug event received! Target is now halted.
Last event: Break instruction exception - code 80000003 (first chance)
```

The target was actually running and the break was caused by the timeout
interrupt. `get_system_state` then showed `Execution Status: Break` and guest
operations were blocked. This is a direct cause of "the model waits for an
event, the VM ends up frozen, then guest commands fail".

Microsoft documents that `DEBUG_INTERRUPT_ACTIVE` requests a break and can
generate a synthetic exception if the interrupt times out. The fix is to avoid
interrupting for a normal wait timeout: the event pump stays in
`WaitForEvent(INFINITE)` and the waiting tool waits on a condition variable with
its own timeout.

#### F. Periodic 5 s pump interrupts

`PumpEvents` arms a timer that calls `SetInterrupt(ACTIVE)` every 5 s so that
the engine thread can service queued tool calls. If no breaking event is
present, it resumes with `GO`. This introduces a periodic micro-freeze of the
kernel and can race with guest operations. The pump cannot distinguish a real
break from its own interrupt everywhere; `WaitForEventAsync` already
demonstrates the failure mode.

A better event loop:

- When the target is running, the engine thread is in
  `WaitForEvent(INFINITE)`.
- Real events are delivered through `IDebugEventCallbacks` and put on a queue.
- A waiting tool uses a condition variable; a timeout returns without touching
  the target.
- `kd_break` is the only operation that calls `SetInterrupt(ACTIVE)`.
- Commands that require a halted target are only accepted in Break state; the
  pump is not in `WaitForEvent` then, so the engine thread can execute them.

#### G. Worker-thread timeouts do not cancel DbgEng calls

`DbgEngThread.ExecuteAsync` cancels the TaskCompletionSource on timeout but the
work item may still be blocked inside DbgEng. A wedged `WaitForEvent` can block
the dedicated thread forever, making every later tool call fail. Because a live
kernel `WaitForEvent` must be INFINITE, this is not a rare edge case.

Phase 4 should isolate the debugger session in a child worker process. The MCP
server can kill the worker on timeout/disconnect/VM reset and create a new one.
This also isolates DbgEng/extension crashes. glslang/windbg-mcp reached the same
conclusion for KDNET waits.

#### H. System32 dbgeng and missing extensions

`FindDebuggerDirectory` checks only C:\ paths, `C:\Debuggers`, and the
WinDbg Preview alias directory. It does not check the installed Windows SDK
debugger root, which is where the research bench's SDK debugger lives.
`where dbgeng.dll` resolves to `C:\Windows\System32\dbgeng.dll`. System32's
engine does not ship the debugger extension/JS ecosystem.

In a temporary instance with the SDK `dbgeng.dll`, `dbghelp.dll`, and
`DbgModel.dll` placed next to the executable and with
`_NT_DEBUGGER_EXTENSION_PATH=<DebuggerRoot>\winext;<DebuggerRoot>\winxp`:

- `.extpath` included both directories.
- `.load <DebuggerRoot>\winxp\kdexts.dll` succeeded.
- `!handle` was then recognized as an extension command. It failed later with
  `Unable to find _EPROCESS type`, which is a symbol-loading issue, not a
  missing-extension issue.
- `.load ...\winext\JsProvider.dll` succeeded.
- `.scriptproviders` changed from only NatVis to NatVis plus JavaScript.
- `.scriptload <test.js>` succeeded and
  `dx @$scriptContents.ping()` returned `pong-from-js`.
- Loading `DbgEngCoreDMExt.dll` and `DbgModelApiXtn.dll` exposed
  `Debugger.Utility` and `@$cursession.OS`.

Note: `.load "<path with spaces>\ext.dll"` failed with a mangled path
(backslashes were stripped). Unquoted paths or forward slashes work. Prefer
`_NT_DEBUGGER_EXTENSION_PATH` for directory setup rather than quoting full
paths in `.load`.

#### I. Extension Gallery is a WinDbgX host feature, not free in bare DbgEng

The WinDbgX package contains `OptionalExtensions\*_GalleryManifest.xml`.
`kdexts_GalleryManifest.xml` declares:

- `EngineCommand Name="handle"` with syntax
  `!handle <addr> <flags> <process> <TypeName>`.
- `ObjectExtensionList` mapping `Debugger.Models.Process.Io` to the `Io`
  property.
- A `BinaryComponent` pointing at `winxp\kdexts.dll`.

`DbgEngCoreDMExt`, `DbgModelApiXtn`, `JsProvider`, `KdExtsScript`, and other
manifests define additional data model namespaces, JS script aliases, and views.

In a bare DbgEng session, `.settings` produced:
`Command failed (0x80040205): Syntax error in '.settings'`.
The Extension Gallery manifests/config are therefore a WinDbgX host-level
mechanism. Native and JS components can still be loaded manually, but automatic
gallery aliases/object extensions are not available without a custom manifest
loader or WinDbgX itself.

`!handle` is a native extension command and works with `kdexts.dll`. The
`Io.Handles` data model is a WinDbg/WinDbgX data-model feature; after loading
kdexts, `dx @$curprocess.Io` existed but `Handles` was not bound at the initial
kernel break. This needs further work with a real process context, symbols, or
the WinDbgX gallery.

#### J. Key leakage

- `vm_list` prints `kdnet: port=..., key=...` in clear text.
- `Program.cs` embeds the default VM's KDNET key in the MCP server
  instructions.
- `DbgEngManager.ConnectKernelAsync` logs the full connection string, including
  the key, at information level.

This violates the project rule that keys must never be returned or logged.
Phase 4 must remove the key from all tool outputs, instructions, and logs; use
a hash/fingerprint only for comparison.

#### K. vm_list does not show kernel state

`vm_list` shows VMware power and KDNET settings only. `get_system_state` in the
current source shows KD state, but a model that calls `vm_list` (or an older
`vm_state` tool) sees `[running]` and may forget that the kernel is stopped.
The current windbg-mcp source has no tool literally named `vm_state`; its VM
state surfaces are `vm_list` and `get_system_state`. If a client exposes a
`vm_state` tool, it is from an older or wrapper build; the same fix applies.
Phase 4 should expose one unified state in every VM-state response, including
`kd_exec_status` and `guest_ops_available`, or mark the VM as
"running / kernel stopped".

## 4. KDNET transport and port preflight

### 4.1 Transport facts

- KDNET uses UDP. TCP port checks do not detect KDNET conflicts.
- Microsoft recommends a debug port in 49152-65535 (commonly 50000-50039).
  Each target needs a unique port per host.
- The host debugger opens the port with exclusive access. A local owner with a
  specific-address bind (for example ZeroTier on UDP 50008 in this lab) can
  still conflict even if a wildcard bind probe succeeds.
- A port collision produces an opaque `AttachKernel` failure, typically
  `E_FAIL` / 0x80004005, with no port or owner information. In a controlled
  test, a Python socket bound to `0.0.0.0:50010` was detected by
  `Get-NetUDPEndpoint -LocalPort 50010` as PID/process `python`; this validates
  owner enumeration before AttachKernel. The same test with windbg-mcp produced
  `AttachKernel failed: E_FAIL` without the owner.
- For a live kernel target, `WaitForEvent` must use `INFINITE`; finite timeouts
  return immediately and do not pump the KD link.
- `SetInterrupt` can be called from any thread. `DEBUG_INTERRUPT_ACTIVE`
  requests a break and may generate a synthetic exception on timeout.
  `DEBUG_INTERRUPT_EXIT` has been observed not to unwind a KDNET
  `WaitForEvent(INFINITE)` (glslang report); do not rely on it as a connect
  timeout.

### 4.2 Preflight algorithm

```text
connect(connectionString or active VM):
  parse net:port=<port>,key=<key>[,target=...]
  require transport == net: (KDNET only)
  warn if port outside 49152..65535 / recommended 50000..50039

  # local port ownership
  udp = GetExtendedUdpTable(UDP_TABLE_OWNER_PID)
  if udp has any endpoint with LocalPort == port:
      return PortInUse(port, address, pid, processName, processPath)
  if port is in a Windows excluded UDP range:
      return PortReserved(port, range)

  # exclusive bind probe (keep socket until attach)
  socket = UdpSocket::bind("0.0.0.0:port", exclusive=true)
  if bind fails:
      return PortInUse(port, last_os_error)

  # firewall
  if no inbound UDP allow rule for this engine/port:
      return FirewallMissing(port) or add rule if elevated

  # guest settings, when guest ops are available
  bcd = guest("bcdedit /dbgsettings")
  require debugtype == NET
  require bcd.port == port
  require bcd.hostip is assigned to a local host interface
  compare SHA256(bcd.key) with SHA256(config.key)
  if mismatch: return GuestSettingsMismatch(expected_port, actual_port,
                                           expected_hostip, actual_hostip,
                                           key_fingerprint_match=false)
  if guest not available: mark guest_settings_verified=false

  drop(socket)
  AttachKernel(...)
  # race window: another process can steal the port between drop and attach.
  # On AttachKernel failure, re-run preflight once; do not loop forever.
```

Implementation notes:

- `GetExtendedUdpTable` is available through IP Helper. It returns all owners,
  including specific-address binds, which a wildcard bind may not detect.
- An exclusive UDP bind probe is still useful, but it must be released just
  before AttachKernel. DbgEng cannot accept a pre-bound socket.
- Query the guest BCD through the existing guest agent/VIX path. The guest
  must be running with Tools. If the kernel is currently stopped, guest
  operations are unavailable; defer verification or report it as unverified.
- Compare keys by hash only. Never put the key in a tool result.
- Check that the BCD `hostip` is assigned to a host interface and reachable
  from the guest. In the lab, `172.18.32.95` is the host WLAN address; the
  guest can ping it. A VMware NAT hostip such as the VMnet8 address may be a
  better default on other setups.
- Add or verify the Windows Firewall inbound UDP rule. WinDbgX exposes
  `-setupFirewallRules`; a Rust implementation can create the equivalent rule
  or report that the user must add it.

### 4.3 Error taxonomy

| Condition | Tool result |
| --- | --- |
| UDP port owned locally | `KDNET port <p> is already owned by <process> (PID <pid>, <addr>). Choose another port or stop the owner.` |
| Port excluded/reserved | `UDP port <p> is in a Windows excluded range ...` |
| Firewall rule missing | `No inbound UDP rule for port <p>; target packets may be dropped.` |
| Guest BCD port mismatch | `Guest BCD port <g> != host listener port <h>. Update bcdedit /dbgsettings or the VM's Kdnet.Port.` |
| Guest BCD hostip mismatch/unreachable | `Guest hostip <ip> is not assigned/reachable; update bcdedit /dbgsettings hostip.` |
| Key fingerprint mismatch | `Host and guest KDNET key fingerprints differ (keys not shown). Reapply the same key on both sides.` |
| Guest settings unverified | `Connected or attempting; guest BCD could not be read because guest ops are unavailable.` |
| Attach E_FAIL after clean preflight | `AttachKernel failed (E_FAIL) even though port/firewall/BCD passed; another debugger or an engine-level conflict may be present.` |
| Target no packets / connect timeout | `KDNET listener started but no target packets arrived within <n>s. Check hostip/port/key, firewall, and whether another host is configured for this target.` |

Do not say "another debugger is likely" unless the evidence supports it. A
local port owner or a BCD mismatch is a much more concrete explanation.

## 5. Kernel state and guest-operation guard

### 5.1 Authoritative state

Use `IDebugControl::GetExecutionStatus` on the engine thread and keep a state
snapshot from `IDebugEventCallbacks`:

- `kd_connected`
- `kd_transport` (always KDNET in phase 4)
- `kd_exec_status` (GO, GO_HANDLED, GO_NOT_HANDLED, STEP_OVER, STEP_INTO,
  BREAK, NO_DEBUGGEE, STEP_BRANCH)
- `kd_target_frozen` (true for BREAK; maybe true for BSOD/special states)
- `kd_break_reason` (breakpoint ID/address, exception, system error, manual
  break)
- `kd_last_event`
- `guest_ops_available` = VM running + Tools running + not BREAK/step + not
  BSOD
- `vm_power` (separate; VMware reports Running while the kernel is stopped)

Every state-producing tool (`get_system_state`, `vm_list`, a new `vm_state`)
should include the kernel fields. A model should never see only
`VM Power: Running` without seeing `KD Exec Status: Break` and
`Guest Ops Available: false`.

### 5.2 Guest guard

Before any guest command or file transfer:

```text
if not kd_connected: allow
if kd_exec_status == BREAK or STEP_*:
    return error:
      "Kernel debugger has stopped the guest. Call kd_continue, wait for VMware
       Tools to recover, then retry. Guest ops cannot work while the kernel is
       frozen."
if BSOD: return BSOD-specific error
otherwise: allow
```

The current source already has this guard for Break in the current build and
the live test confirmed an immediate refusal. Keep it, and make it independent
of stale cached status. For a timed-out guest command, the tool should first
check KD status and report the freeze cause instead of a generic vmrun timeout.

### 5.3 Event pump design

Recommended worker loop:

```text
engine thread:
  while session:
    if target is running:
        WaitForEvent(INFINITE)
        # callbacks update state/event queue
    else:
        wait on command queue
    process commands

wait_for_event(timeout):
    wait on condition variable/event queue with timeout
    if an event arrives: return it
    if timeout: return "timeout; target still running"
    # no SetInterrupt, no synthetic break, no state change

break:
    SetInterrupt(DEBUG_INTERRUPT_ACTIVE)   # safe from any thread
    wait for BREAK state/event

continue:
    SetExecutionStatus(GO)
    pump resumes WaitForEvent(INFINITE)

step:
    SetExecutionStatus(STEP_INTO/STEP_OVER)
    pump waits for the step event
```

This eliminates periodic 5 s interrupts, false events on wait timeout, and the
"model waits, target freezes, guest ops fail" loop. On session loss or a
requested disconnect, resume the target and end the session; if the engine is
wedged, kill the worker process.

## 6. Breakpoints and output

### 6.1 Breakpoints

Use DbgEng objects rather than parsing `bp` command output:

- `IDebugControl::AddBreakpoint(DEBUG_BREAKPOINT_CODE, DEBUG_ANY_ID)`
- `IDebugBreakpoint::SetOffset`, `SetFlags`, `SetCommand`,
  `SetCondition`, `GetId`
- `IDebugControl::GetNumberBreakpoints`, `GetBreakpointByIndex`,
  `GetBreakpointById`, `RemoveBreakpoint`
- `IDebugEventCallbacks::Breakpoint` returns BREAK and records the breakpoint ID
- Expose `kd_breakpoint_set/list/delete/enable/disable` tools; include IDs,
  addresses, flags, hit counts, and conditions.

This gives proactive breakpoint delivery and lets the model resume/wait with
known IDs. It avoids the current command-text-only approach and the kdbridge
"breakpoint cannot be actively delivered" problem.

### 6.2 Output capture

- Register `IDebugOutputCallbacksWide` (or `IDebugOutputCallbacks2`) on a
  per-command client created with `IDebugClient5::CreateClient` on the engine
  thread.
- Execute with `DEBUG_OUTCTL_THIS_CLIENT` and `DEBUG_EXECUTE_DEFAULT`.
- Call `FlushCallbacks` before reading the buffer.
- Capture all masks (`NORMAL`, `ERROR`, `WARNING`, `SYMBOLS`, `EXTENSION`,
  `DEBUGGEE`, `PROMPT`, `STATUS`); DML output may require DML-aware handling.
- For a remote WinDbgX server, callbacks are RPC calls; handle callback errors
  and client disablement.

This is the replacement for kdbridge's `.echo` marker scraping.

## 7. WinDbgX JS and extension integration

### 7.1 Native/JS loading in bare DbgEng

A headless Rust DbgEng session can recover most of the extension ecosystem:

1. Load the intended engine explicitly (`dbgeng.dll`, `dbghelp.dll`,
   `DbgModel.dll`) from the SDK debugger or WinDbgX package. Do not fall back
   to System32.
2. Set `_NT_DEBUGGER_EXTENSION_PATH` to:
   `<engine>\winext;<engine>\winxp;<optional extra extension dirs>`
   The extension path resets at the start of each debug session; set the
   environment variable before creating the session.
3. Load the native extensions as needed:
   - `winxp\kdexts.dll` for `!handle`, process/session extensions, and the
     `Io` data model namespace.
   - `winext\ext.dll`, `kext.dll`, `uext.dll` for general commands.
   - `winext\DbgEngCoreDMExt.dll` for core data model objects.
   - `winext\DbgModelApiXtn.dll` for `Debugger.Utility` and code/file system
     APIs.
4. Load `winext\JsProvider.dll`, then `.scriptload <script>` for JS
   extensions (`CodeFlow.js`, `SynTypes.js`, `KdExtsScript.js`,
   `ImageInfo.js`, custom scripts). Use script paths without spaces or copy
   them to a space-free directory; quoted `.load` paths with spaces are
   unreliable.
5. Validate with `.extpath`, `.chain`, `.scriptproviders`, `.scriptlist`, and
   `dx` commands. Capture the output through DbgEng callbacks.
6. Symbols matter: `!handle` needs `nt!_EPROCESS`. Set a symbol path, run
   `.reload /f`, and expose symbol-load status and errors. A missing type is a
   symbol problem, not a missing extension.

Limitations:

- `.settings` / the Extension Gallery manifest loader is a WinDbgX host
  feature; bare DbgEng rejects `.settings`. Automatic `EngineCommand` aliases,
  `ObjectExtensionList` namespaces, and Views from the WinDbgX
  `OptionalExtensions` manifests are not loaded by DbgEng itself.
- Manual `.scriptload` can load the JS files and their model parents, but
  manifest-level aliases and lazy gallery loading must be implemented by our
  own manifest loader if exact parity is required.
- `Io.Handles` is a data-model feature tied to WinDbg/WinDbgX; after loading
  kdexts, `Io` existed but `Handles` was not bound at the initial break. Test
  further with a valid process context and symbols. `!handle` is the native
  alternative.

### 7.2 WinDbgX server + DbgEng client

For full WinDbgX gallery/JS behavior without manual manifest replication:

1. Start WinDbgX automatically (no manual `.server`):
   `WinDbgX.exe -server npipe:pipe=<random> -k net:port=<port>,key=<key>
    -c "<bootstrap commands>"`
   Relevant documented options: `-server`, `-remote`, `-k`,
   `-c`, `-kqm`, `-setupFirewallRules`.
2. Connect from Rust with `DebugConnectWide("npipe:pipe=<random>")` and a
   dbgeng client version that matches the server's engine. Use
   `IDebugClient5`, `IDebugControl`, `IDebugBreakpoint`, and callbacks.
3. Register output/event callbacks; use `WaitForEvent(INFINITE)` in an event
   pump; use `SetInterrupt(ACTIVE)` for break.
4. The WinDbgX host loads its Extension Gallery, JsProvider, data model
   extensions, and optional extension packages. Commands such as `!handle`,
   gallery aliases, and JS-backed object extensions should behave as in the
   WinDbgX UI.
5. Manage the WinDbgX process/window: `-server` does not make it headless. If
   the window is closed, the server ends. Keep the process alive and minimize
   it if desired. The key is on the command line; avoid logging it and use a
   short-lived process/ACL/secure configuration.
6. Do not use `kd.exe -remote` as the integration client: its console output
   and prompt are unstructured. Use DbgEng callbacks instead.

This mode is the best way to preserve the full WinDbgX extension ecosystem, at
the cost of a GUI host process and a version-matched client.

Validation status: direct DbgEng, native extension loading, JsProvider, and
manual `.scriptload`/`dx` were live-tested in this session. The WinDbgX server
plus `DebugConnect` client path is documented here but was not live-tested;
validate it against the installed WinDbgX version before adopting it.

Options matrix:

| Option | KDNET throughput | State/breakpoint control | Extensions/JS | Headless | Recommendation |
| --- | --- | --- | --- | --- | --- |
| Direct DbgEng worker + manual extension/JS bootstrap | Best (no RPC hop) | Full via COM/events/breakpoint API | Native `kdexts/ext/kext/uext`, DbgEngCoreDMExt, DbgModelApiXtn, manual JsProvider scripts; no automatic WinDbgX gallery | Yes | Default phase 4 path |
| WinDbgX server + Rust DbgEng `DebugConnect` client | Good (one server hop) | Full via DbgEng client | Full WinDbgX gallery/JS/data model | No (GUI host) | Optional compatibility mode |
| kdbridge (`kd.exe -remote` + stdout markers) | Extra console layer | Weak: no event/breakpoint objects, marker scraping | WinDbgX GUI gallery, but unreliable capture | Manual GUI | Replace |

## 8. kdbridge review

`<workspace>\tools\kdbridge` is a Python TCP bridge that spawns
`kd.exe -remote npipe:...` against a user-started WinDbg with
`.server npipe:pipe=kdnet`. Requests are one-line `RUN`, `WAIT`, `BREAK`,
`SPAWN`, `PING`; output is collected from the child's stdout and terminated by
an `.echo` marker.

Defects:

- Requires the user to start WinDbg GUI and type `.server npipe:...` manually.
- Captures console text, not DbgEng output callbacks. Output can be partial,
  prompt-glued, mixed with asynchronous events, and lost for commands that
  resume the target. `.echo` markers are a heuristic.
- `is_go_command` returns after a 1.5 s settle window; it cannot know when the
  target actually starts running or whether a breakpoint was hit.
- Breakpoints are only sent as command text. There is no breakpoint ID/event
  subscription, so the bridge cannot proactively deliver a breakpoint hit or
  its details.
- `WAIT` queues an `.echo` and waits for a prompt; it cannot distinguish a
  running target from a hung target and cannot recover a wedged KDNET wait.
- Single `kd.exe` child, serialized commands, hard-coded `kd.exe` path,
  `SPAWN` kills/respawns, no state model, no port/BCD preflight, no guest
  guard, no key security.
- The user's WinDbg session owns the KDNET target; a second client/pipe can
  conflict or freeze the host.

Replacement:

- Direct DbgEng worker (headless) for KDNET performance, state, breakpoints,
  output callbacks; or
- WinDbgX server + DbgEng `DebugConnect` client for full gallery/JS parity,
  with structured callbacks and breakpoint APIs.

## 9. Proposed phase 4 architecture

### 9.1 Components

- `VmController` / `GuestManager` from phase 1-3 remain the VM/guest owners.
- New `KernelDebugManager` in the MCP server:
  - resolves active VM KDNET port/key and global engine/extension config,
  - performs preflight (port, firewall, BCD comparison),
  - starts/stops/restarts the KD worker,
  - exposes state and proxies KD tools.
- New `ntwork-kd-worker` Rust child process:
  - owns the DbgEng client and KDNET session,
  - event pump in `WaitForEvent(INFINITE)`,
  - output/event callbacks, breakpoint objects, JS/extension loading,
  - JSON-line IPC over an inherited pipe/stdio,
  - can be killed on hang or VM reset.
- Global config `KernelDebug`:
  - `EnginePath` (directory containing dbgeng.dll/DbgModel.dll/dbghelp.dll),
  - `ExtensionPath` (winext;winxp; optional extra),
  - `JsProviderPath`, `Scripts` (optional),
  - `Preflight` (enabled, guest BCD verification, firewall check),
  - `WorkerMode` ("direct" or "windbgx-server"),
  - `WinDbgXPath`, `ServerPipe`, `ServerStartupTimeoutSeconds`,
  - symbol path and symbol load policy.
- Per-VM `Kdnet` port/key remains per-VM, as in phase 2/3 config. Never print
  the key.

### 9.2 Tool catalog

Keep names aligned with the project conventions:

- `vm_state` / integrate into `get_system_state`: VM power, Tools, KD transport,
  KD connected, exec status, break reason, guest ops available.
- `kd_connect`: preflight report + connect; KDNET only.
- `kd_disconnect`, `kd_break`, `kd_continue`, `kd_step`.
- `kd_wait_for_event`: event-queue wait with timeout; no synthetic break.
- `kd_execute`: command execution with per-command output capture; block
  execution-control commands as today.
- `kd_breakpoint_set`, `kd_breakpoint_list`, `kd_breakpoint_delete`,
  `kd_breakpoint_enable`, `kd_breakpoint_disable`.
- `kd_script_load`, `kd_script_run`, `kd_dx`, `kd_extension_load` (or a
  generic `kd_execute` with a whitelist).
- Optional `kd_handles`: native `!handle` or data-model query, with a clear
  "symbols required" result.
- Guest tools: add the KD break guard (phase 4 state) and return a short,
  actionable error, never a vmrun timeout.

### 9.3 Implementation notes for Rust

- Use the `windows` crate 0.62 with
  `Win32_System_Diagnostics_Debug_Extensions`; it exposes `DebugCreate`,
  `DebugCreateEx`, `DebugConnect`, `IDebugClient5`, `IDebugControl`,
  `IDebugBreakpoint`, `IDebugOutputCallbacks`, `IDebugEventCallbacks`, and the
  constant table. `dbgeng` 0.5.1 is a useful helper for output capture and
  register/memory access but is not a complete session manager; direct COM
  interfaces are needed for kernel attach/events/breakpoints.
- Load the engine from the configured path (`LoadLibraryEx` with
  `LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR` or `SetDllDirectory`); do not rely on
  System32. Use `GetProcAddress` for `DebugCreate`/`DebugConnect` if a
  specific engine version must be selected.
- DbgEng COM objects are thread-affine: create and use them on the worker's
  engine thread. `SetInterrupt` is documented as callable from any thread.
  `WaitForEvent` is only callable from the session-start thread and is not
  re-entrant.
- Output callbacks are delivered on the client's creating thread; call
  `DispatchCallbacks` when the thread is idle or use `WaitForEvent` in the
  pump. `FlushCallbacks` before reading command output.
- Use a dedicated per-command client for output isolation; the main client may
  also receive event output.
- Worker IPC: version handshake, connect with preflight report, state/event
  stream, command request/response, cancel, shutdown. Cap output and stream
  pages, analogous to guest jobs.
- On VM restart/snapshot/stop, kill the worker and clear KD state. The worker
  cannot survive target reboots; reconnect is explicit.

### 9.4 Test plan

1. Port preflight:
   - free port, occupied UDP port (owner report), excluded range, firewall
     missing, guest BCD port/hostip/key mismatch.
   - Verify no AttachKernel call occurs on preflight failure.
2. Connect:
   - correct port/key connects and reports Break;
   - wrong port/key reports the specific mismatch;
   - target not sending packets times out with a clear no-packets message;
   - worker timeout can be killed/restarted.
3. State:
   - connect -> Break -> guest command refused immediately;
   - continue -> Go -> guest command succeeds;
   - break -> Break -> guest command refused;
   - step states; NoDebuggee after VM reboot; BSOD detection.
   - `kd_wait_for_event` timeout leaves target running and returns timeout
     (no false break).
4. Breakpoints:
   - set/list/delete by ID; hit event reported; continue/resume; conditional
     breakpoint; kernel symbol.
5. Output:
   - `.reload`, `!process 0 0`, `dx`, JS script output, extension output;
     no truncation unless capped, per-command isolation.
6. Extensions/JS:
   - `!handle` with `kdexts` and symbols;
   - JsProvider `.scriptproviders`, `.scriptload`, `dx`;
   - native `kdexts/ext/kext/uext`, DbgEngCoreDMExt, DbgModelApiXtn;
   - optional WinDbgX server mode with `DebugConnect` and gallery command.
7. Security:
   - scan all tool outputs/logs/instructions for KDNET/VmPassword/GuestPassword
     leaks; only fingerprints allowed.

## 10. Open questions and risks

- DbgEng's `SetInterrupt(EXIT)` does not reliably unwind a KDNET
  `WaitForEvent(INFINITE)`; keep the worker process as the cancellation
  boundary, not in-process timeouts.
- Exact WinDbgX server/client protocol compatibility: the client dbgeng version
  should match the server. Use the WinDbgX package engine or a matching SDK
  engine; verify `DebugConnect` before relying on gallery commands.
- WinDbgX is a GUI process; no documented headless flag. If headless is
  mandatory, direct DbgEng with a custom extension bootstrap is the path.
- Extension Gallery replication in bare DbgEng is not supported by
  `.settings`; a custom XML manifest loader would be needed for exact
  `EngineCommand`/`ObjectExtensionList`/Views behavior.
- `Io.Handles` may require a valid process context, symbols, or the WinDbgX
  gallery; test with a real target process.
- KDNET hostip/firewall behavior varies with VMware networking (NAT, bridged,
  VPN/ZeroTier). Preflight must inspect the actual guest BCD and host
  interfaces, not assume VMnet8.
- Symbol loading can be slow/network-dependent; `!handle` and many extensions
  depend on `_EPROCESS`/type information. Surface symbol state and allow a
  local symbol cache.
- KDNET keys must never be returned or logged; this includes config dumps,
  server instructions, error messages, and connection strings.

## 11. Sources

- Microsoft Learn: JavaScript Debugger Scripting
  https://learn.microsoft.com/en-us/windows-hardware/drivers/debugger/javascript-debugger-scripting
- Microsoft Learn: Using Callback Objects
  https://learn.microsoft.com/en-us/windows-hardware/drivers/debugger/using-callback-objects
- Microsoft Learn: IDebugControl::WaitForEvent
  https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/dbgeng/nf-dbgeng-idebugcontrol-waitforevent
- Microsoft Learn: IDebugControl::SetInterrupt
  https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/dbgeng/nf-dbgeng-idebugcontrol-setinterrupt
- Microsoft Learn: DebugConnect
  https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/dbgeng/nf-dbgeng-debugconnect
- Microsoft Learn: WinDbg command-line startup options
  https://learn.microsoft.com/en-us/windows-hardware/drivers/debuggercmds/windbg-command-line-preview
- Microsoft Learn: Loading Debugger Extension DLLs
  https://learn.microsoft.com/en-us/windows-hardware/drivers/debuggercmds/loading-debugger-extension-dlls
- Microsoft Learn: .extpath
  https://learn.microsoft.com/en-us/windows-hardware/drivers/debuggercmds/-extpath--set-extension-path-
- Microsoft Learn: Set up KDNET network kernel debugging
  https://learn.microsoft.com/en-us/windows-hardware/drivers/debugger/setting-up-a-network-debugging-connection
- Microsoft WinDbg-Samples: Extension Gallery manifest README
  https://github.com/microsoft/WinDbg-Samples/blob/master/Manifest/README.MD
- Microsoft WinDbg blog: New Insider SDK and JavaScript Extensibility
  (data model `Io.Handles`)
  https://learn.microsoft.com/en-us/archive/blogs/windbg/new-insider-sdk-and-javascript-extensibility
- Microsoft Learn: !handle
  https://learn.microsoft.com/en-us/windows-hardware/drivers/debuggercmds/-handle
- glslang/windbg-mcp: KDNET UDP port collision (TCP vs UDP probe)
  https://github.com/glslang/windbg-mcp/commit/736f68bf1374c080b31bde299a679af725185272
- glslang/windbg-mcp: accepted EXIT interrupts do not unwind KDNET WaitForEvent
  https://github.com/glslang/windbg-mcp/blob/61beb97830ef761494e62a1f3160f237d0d64c73/docs/dbgeng-exit-report.md
- Local evidence:
  - `windbg-mcp` source checkout and live Debug build.
  - `kdbridge` (`kdbridge.py`, `kdcmd.py`) under the workspace tools tree.
  - WinDbgX package install root under `WindowsApps` (`OptionalExtensions`,
    `winext`, `winxp`).
  - Live test logs from 2026-11-20 (port preflight, state, wait-event,
    extension/JS loading).

## Implementation notes (phase 4)

The shipped implementation follows the worker/event-pump design:

- `src/kd/worker_main.rs` and `src/kd/engine.rs` own DbgEng; the MCP server only
  exchanges JSON lines with the worker.
- Preflight, guest BCD fingerprint comparison, active-VM binding, guest-command
  guard, and tool formatting live in `src/kd/manager.rs` and `preflight.rs`.
- `DEBUG_ENGOPT_INITIAL_BREAK` leaves a synthetic break-in artifact. The worker
  consumes it during connect; without that, the first user resume stops at
  `nt!DbgBreakPointWithStatus` and can surface a spurious WaitForEvent error.
- Breakpoints that do not resolve are rejected and removed. Enabling a deferred
  breakpoint on a live kernel can make `WaitForEvent` return
  `HRESULT_FROM_WIN32(ERROR_INVALID_HANDLE)` (0x80070016), after which DbgEng
  reports `NoDebuggee` even though the VM is still running.
- `WaitForEvent(INFINITE)` is mandatory on live KDNET. Timeouts are handled by
  the shared event pump, not by `SetInterrupt`.
- Kernel private symbols load from the configured server/cache. A zero-byte PDB
  in the cache produces `dia error 0x8007000e`; remove that cache entry and
  reload. Exported symbols work without private symbols.
- `scripts/mcp_smoke.py kd-smoke` is the end-to-end regression: preflight,
  attach, commands, unresolved/valid breakpoints, hit, wait timeout, frozen
  guest guard, break/continue, disconnect, and guest liveness.
