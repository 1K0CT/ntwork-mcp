# ntwork-mcp — Rust MCP server for VMware Workstation VM + guest control

## What this is

A Rust replacement for windbg-mcp's VM-control and guest-execution layers. Phase 4
(current) covers the full VM lifecycle, snapshots, boot health/screenshots, guest
command execution with jobs, host/guest file transfer, user-mode debugging
forwarded to x64dbg + x64dbg-mcp, and KDNET kernel debugging through an isolated
DbgEng worker. Kernel debugging is KDNET-only, and this project never implements a
debugger itself.

Reference implementation: `..\windbg-mcp` (C#/.NET 8). Guest agent reference:
`..\slavecomputer` (Go HTTP agent). User-mode debugger: `..\x64dbg` with the MCP
plugin; plugin source: `..\x64dbg-mcp-server` (Zig). Kernel DbgEng reference:
`dbgscope` (https://github.com/glslang/dbgscope; Rust DbgEng wrapper and KDNET
attach notes).

## Build / test

```bash
cargo build --release
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

Binaries: `target/release/ntwork-mcp.exe` (MCP stdio server) and its sibling
`target/release/ntwork-kd-worker.exe` (KDNET/DbgEng worker). The parent finds the
worker next to its own executable, so build/deploy both together. Run the server
as MCP stdio; logs go to stderr. `NTWORK_MCP_LOG=debug` for verbosity.
Portable smoke harness: `scripts/mcp_smoke.py` (modes: readonly, screenshot,
offline-snapshots, boot-screenshot, boot-fallback, guest-smoke, lifecycle,
umd-smoke, umd-attach, kd-smoke). `umd-smoke` deploys on first use; `umd-attach`
only discovers an already-listening debugger. `kd-smoke` connects KDNET, verifies
the frozen guest guard, hits/deletes a breakpoint, proves a wait timeout leaves
the target running, rejects an unresolved symbol, disconnects, and checks the
guest still responds.
A running release binary is locked on Windows; restart the MCP server before
rebuilding it. Reconnecting the MCP server with the client's `/mcp` command
starts a new server process from `target/release/ntwork-mcp.exe`, so it applies
a freshly built binary. Reconnect resets in-memory state: the active target
returns to `DefaultVm`, the guest job map is lost (agent-side jobs remain but
local job ids are gone), and the state cache is cleared. Call `get_system_state`
and `vm_select` after reconnecting.

## Stack

- `rmcp` 3.11 — `#[tool_router]` + `#[tool]` + `#[tool_handler]`
- tokio (process/time/fs/net/sync), tokio-util (stream adapters)
- serde/serde_json + schemars; thiserror; tracing
- reqwest (HTTP guest agent fast path and x64dbg-mcp JSON-RPC proxy; no proxy)
- image + base64 (screenshot JPEG preview)
- uuid + chrono (guest job ids, UMD tokens/temp names, timestamps)
- windows-sys (process enumeration, ACP decoding, PrintWindow capture, UDP owner table)
- windows 0.62 + windows-core (DbgEng COM interfaces and `#[implement]` callbacks)
- libloading (load the configured dbgeng.dll instead of the System32 copy)
- sha2 (KDNET key fingerprint; the key value is never printed)

## Source layout

```
src/
├── main.rs        # CLI, tracing, MCP stdio serve, managers wiring
├── server.rs      # NtworkServer, 29 tools, server instructions
├── config.rs      # JSON config, per-VM resources, global UserModeDebug/KernelDebug
├── vmrun.rs       # serialized vmrun executor (timeouts, -vp, redaction)
├── vm/
│   ├── mod.rs     # VmController: target, power, snapshots, screenshot, status
│   └── types.rs   # power/tools enums, vmrun output parsers
├── guest/
│   ├── mod.rs     # GuestManager: jobs, VIX execution, backend selection
│   └── agent.rs   # Rust client for the optional slavecomputer-style HTTP agent
├── umd/
│   └── mod.rs     # x64dbg dependency chain, deploy/launch/token, MCP proxy
├── kd/
│   ├── mod.rs     # KernelDebugManager export
│   ├── protocol.rs# parent/worker JSON-lines protocol, state, command guard
│   ├── manager.rs # active-VM binding, preflight, worker lifecycle, formatting
│   ├── preflight.rs# UDP owner/bind checks + safe guest BCD query
│   ├── engine.rs  # worker-only DbgEng engine, callbacks, event pump
│   └── worker_main.rs # ntwork-kd-worker JSON-lines entry point
├── error.rs       # LLM-actionable VmError + vmrun hint mapping
└── winutil.rs     # process check, ACP decoding, path normalization, window capture
```

## Config rules (important)

- Host-global: `Vm.VmrunPath`, `Vm.VmwareUiPath`, `Vm.DefaultVm`, global
  `Timeouts`, `UserModeDebug` (X64dbgPath, GuestToolsPath, timeout, fallback
  token, launch mode), and `KernelDebug` (EnginePath, ExtensionPath, SymbolPath,
  Scripts, timeouts, preflight flags).
- **Per-VM resources must stay per-VM**: credentials, Headless, RestoreTab,
  Kdnet port/key, Frida, Guest ports/agent URL/TempDir, snapshot policy, timeout
  overrides.
- `UserModeDebug` and `KernelDebug` are intentionally global: each is one host
  debugger tree/symbol cache plus a VM-independent launch policy. Do not move
  them into VM instances. KDNET port/key remain per VM.
- Global `Security` / `Guest` / `Timeouts` are compatibility defaults only; a
  VM's own blocks win. Protected snapshot names are unioned, never replaced.
- `Headless` defaults to **false** (GUI). `nogui` is opt-in via `headless=true`;
  headless starts lose the Workstation tab.
- `RestoreTab` defaults to **true**. Offline snapshot create/delete closes the
  Workstation tab; the controller reopens it with `vmware.exe <vmx>` (no `-x`).
- `GuestCommandSeconds` / `GuestFileTransferSeconds` are per-VM timeout overrides.
- `Guest.TempDir` defaults to `C:\Windows\Temp` and must be space-free for the
  batch wrapper.

## Absolute rules

1. This is Rust. No C#/Go/Python in the server.
2. All VMware operations go through `VmrunClient::run` (serialized, timeout-bounded,
   password-redacted, decoded).
3. Never log or return `VmPassword` / `GuestPassword` / KDNET keys.
4. Never default to headless. GUI preserves the Workstation tab.
5. Keep snapshot deletion opt-in, honor protected names, and honor the
   last-snapshot guard. Never bypass them silently.
6. After a failed `deleteSnapshot`, re-list snapshots before reporting failure:
   offline encrypted VMs can return a spurious "cannot read the VM configuration
   file" error while the snapshot is actually gone.
7. Running encrypted VMs cannot snapshot/revert through VIX. Surface the
   power-off workaround; do not attempt a silent destructive power cycle.
8. vm_start/vm_restart/auto-start must arm the boot watch and wait for Tools
   (`ToolsWaitSeconds`), then `DesktopSettleSeconds`, reporting a boot anomaly
   instead of a false success. The power-result helper auto-captures a screenshot
   on a Tools warning.
9. `vm_screenshot` supports encrypted VMs with `-vp` plus `-gu/-gp` (guest path).
   Backend order is monitor-aware: when the Workstation window is on a
   non-primary monitor, try `winutil::capture_workstation_window_to_png` first
   after focusing/reopening the VM tab, then guest capture; on the primary
   monitor or with no GUI window, try guest capture first, then host. The host
   capture must set the thread to per-monitor-v2 DPI awareness before
   `GetWindowRect`/`PrintWindow`; otherwise secondary-monitor captures are
   cropped/zoomed. Host captures include Workstation chrome; guest captures are
   the clean framebuffer.
10. Tools return human-readable text for LLM callers (screenshot returns
    `CallToolResult` with a text block + JPEG image block).
11. Guest commands run through an uploaded batch file on both channels. VIX's
    direct `cmd /c` argument handling is unreliable for commands with
    spaces/quotes; do not replace the batch wrapper. VIX batches must be encoded
    in the guest ANSI code page (`winutil::encode_console_text`) so cmd reads
    Chinese commands correctly; agent batches use UTF-8.
12. Never retry through VIX after an agent request may have executed a
    side-effecting command. File uploads are idempotent and may fall back safely;
    sync/async command submissions must report the agent error.
13. Every guest job/result must expose `backend` and `identity`. The agent fast
    path usually runs as `nt authority\system` (verified via whoami); the VIX
    fallback runs as `GuestUsername`. Callers choose with backend=auto|agent|vix.
14. VIX guest cleanup uses a cleanup batch file (direct `cmd /c del` with spaces
    fails); agent batch cleanup deletes `ntwork-mcp-a-*`. Verify no guest temp
    leftovers after changing cleanup.
15. Do not add literal Chinese text to source/docs; only `*.zh.md` may contain
    Chinese. Localized vmrun matches use `\u{...}` escapes (see error.rs).
16. Guest jobs are in-memory; output is capped at 64 MiB per stream and paged by
    byte offsets. Agent jobs can proxy partial output while running; VIX jobs
    expose output after the blocking run returns.
17. x64dbg-mcp authentication is mandatory (the plugin has no auth-disable
    option). Never log or return the `AuthToken`; only report that a token was
    generated/preserved/read and never its value. Write `IpAddress=0.0.0.0` and
    preserve an existing token.
18. Launch x64dbg through VIX `runProgramInGuest -interactive -noWait` or a
    detached WMI `Win32_Process.Create` invoked through the agent. Never launch it
    as a direct agent job child: the agent's job object has KILL_ON_JOB_CLOSE and
    closes/terminates the job, which would kill x64dbg.
19. Never kill a running debugger automatically. If x64dbg is running but its
    listener is closed, report the instance/pid and ask the caller to close it.
    Do not bypass UAC prompts either; report them.
20. UMD sessions are bound to the active VM (keyed by vmx path + architecture) and
    x64dbg-mcp supports one guest per listener. `vm_select` must rebind subsequent
    calls. Never retry a timed-out or transport-failed `tools/call` (the debugger
    command may have executed); only retry after an HTTP 401 token refresh.
    Dependency order must remain: existing listener -> C:\Tools install ->
    host deployment.
21. Kernel debugging is KDNET-only. Never add a serial/pipe transport. DbgEng
    stays in the isolated `ntwork-kd-worker` process; the MCP server only speaks
    JSON-lines to it. Do not call DbgEng from the server process or engine
    commands from callback threads (SetInterrupt is the one cross-thread call).
22. Never log or return the KDNET key. Preflight may report only a SHA-256
    fingerprint. The worker receives the key over stdin and must not echo it.
23. A wait timeout must never call SetInterrupt. `kd_wait_for_event` waits on the
    event pump; timeout means the target is still running.
24. Guest commands must be refused while the kernel is frozen. `frozen_reason`
    must be checked before guest execution/file transfer; the message must tell
    the caller to run `kd_control action=continue` first.
25. Do not enable an unresolved/deferred breakpoint on a live kernel. Reject it
    with an actionable symbol message; a deferred breakpoint can make DbgEng
    fail WaitForEvent (E_INVALID_HANDLE) and drop the debugger session while the
    VM keeps running. Absorb the INITIAL_BREAK artifact during connect.
26. A lost debugger session does not mean the VM is stopped. Report it as a
    DbgEng transport loss and ask the caller to verify guest liveness; never
    hard-stop the VM or claim the guest is frozen solely from that error.

## Guest execution model

`GuestManager` owns host-side job records, output files, and a one-permit VIX
execution gate. `AgentClient` is a Rust HTTP client for the optional
slavecomputer-compatible agent (health, commands, jobs, files). Each job records
the backend and verified identity. Agent async jobs are mirrored by a poll task
that updates local status/output; agent outputs can be proxied while running. VIX
jobs run an uploaded batch through `runProgramInGuest`, copy stdout/stderr, and
clean up asynchronously. Agent batch execution uses the same batch approach to
avoid Windows quoting pitfalls; it usually runs as SYSTEM.

## User-mode debugging model

`UmdManager` owns an `ensure_lock` (serializes deploy/launch), a session map keyed
by `<vmx>|<arch>`, and a no-proxy reqwest client for x64dbg-mcp. A session stores
the guest IP, port, token, debugger exe path, and source. Tokens stay in memory
only.

`umd_ensure` order: reuse a listener on guest 9094/9095 (read the token from
`mcp_config.json` next to the running exe) -> find a debugger under
`GuestToolsPath` (default `C:\Tools`, standard `C:\Tools\x64dbg\x64\x64dbg.exe`
layout preferred) -> archive the host `X64dbgPath` tree with bsdtar, upload,
extract to `C:\Tools\x64dbg`, create `x64dbg.exe`/`x32dbg.exe`/`x86dbg.exe`
symlinks, write per-arch config, launch. Firewall rules for 9094/9095 are
idempotently refreshed through the agent.

`mcp_config.json` is next to each debugger exe (`<exe_dir>\mcp_config.json`):
`IpAddress=0.0.0.0`, `Port=9094`/`9095`, `AutoStart=true`, and a 32-hex
`AuthToken`. Existing config keys/tokens are preserved.

Launch modes: interactive (VIX), system (WMI through agent), auto (interactive,
then WMI if no process/UAC prompt after 15 s). The WMI path is required because
the agent job object kills children; the SYSTEM debugger survives the job.

Proxy: plain HTTP POST JSON-RPC to `http://<guest_ip>:<port>/` with
`Authorization: Bearer <token>`. `umd_list_tools` forwards tools/list;
`umd_call` forwards tools/call with `{name, arguments}`. x64dbg-mcp is stateless
for these calls. Tool names are CamelCase (`GetDebugState`, `LoadBinary` with
`filePath`, `AttachProcess` with `pid`). Tested plugin build exposes 80 tools.

## Kernel debugging model

`KernelDebugManager` owns the active worker (`tokio::sync::Mutex<Option<KdWorker>>`),
a cached `KdState`, and the last preflight report. `KdWorker` spawns the sibling
`ntwork-kd-worker.exe`, writes one JSON request per line, and matches responses by
id with a timeout. Connect disconnects the worker on failure. All tools are bound
to the active VM; `vm_select`, `vm_stop`, `vm_restart`, and `vm_snapshot_restore`
call `disconnect_quiet` first.

`kd_connect` requires the VM to be running with Tools ready and per-VM Kdnet
Port/Key. Preflight runs before the worker attaches: `GetExtendedUdpTable` owner
enumeration, an exclusive UDP bind probe, then a guest PowerShell command that
prints only `debugtype`, `hostip`, `port`, and a SHA-256 key fingerprint. Hostip
must be assigned locally; port/fingerprint mismatches are refused. A guest
command failure downgrades the BCD check to a warning.

The worker loads `EnginePath\dbgeng.dll` via libloading (with
`SetDllDirectoryW`), calls `DebugCreate`, installs output/event callbacks, sets
`DEBUG_ENGOPT_INITIAL_BREAK`, the symbol path, and
`_NT_DEBUGGER_EXTENSION_PATH`, then `AttachKernel("net:port=...,key=...")` and
`WaitForEvent(INFINITE)`. Extension DLLs load from `winext`/`winxp`. After the
initial break it clears INITIAL_BREAK, resumes once, and waits for the synthetic
break-in artifact so the first user `go` reaches a real breakpoint. Session state
comes from `GetExecutionStatus` plus `ChangeEngineState`; breakpoint/second-chance
exception/system-error callbacks record the reason and return `DEBUG_STATUS_BREAK`
through an HRESULT. First-chance exceptions return NO_CHANGE.

The engine thread is the only caller of DbgEng except `SetInterrupt`. While the
target is running it blocks in `WaitForEvent`; while frozen it services queued
commands. `State`, `Break`, and `WaitEvent` use shared state/condvar. Break waits
for the new event so the reported reason is not stale. No periodic SetInterrupt
is used. `SetExecutionStatus(GO)` resumes; step uses STEP_OVER/STEP_INTO and then
waits for the stop. `EndSession(DEBUG_END_ACTIVE_DETACH)` resumes on disconnect.

Breakpoints use `AddBreakpoint(CODE, DEBUG_ANY_ID)`, `SetOffsetExpression`,
`SetFlags(ENABLED|ONE_SHOT?)`, and optional `SetCommand`. After creation the
worker checks `DEBUG_BREAKPOINT_DEFERRED`; unresolved expressions are removed and
reported, never enabled. `Delete`/`enable`/`disable` require a frozen target.
`kd_execute` blocks g/gc/gh/gn/gu/t/ta/tc/tt/th/pt/pa/pc/ph/wt/q/qq/.detach/
.restart/.reboot, including thread-qualified and semicolon-compound forms.

## Known KDNET / DbgEng quirks

- KDNET is UDP. TCP port checks miss conflicts; use the UDP owner table and an
  exclusive bind probe. The probe must be released before AttachKernel.
- A live kernel requires `WaitForEvent(INFINITE)`. Finite timeouts are not
  supported by the KDNET transport. Do not use a finite timeout as a break.
- `DEBUG_ENGOPT_INITIAL_BREAK` leaves a pending synthetic break-in. Consume it
  during connect, or the first user resume stops at nt!DbgBreakPointWithStatus
  and can surface a WaitForEvent error.
- The event callback returns DEBUG_STATUS values as HRESULTs. The windows crate
  maps `Ok(())` to S_OK (NO_CHANGE), so nonzero statuses must travel as
  `Err(Error::from_hresult(HRESULT(status)))`.
- Private kernel symbols (nt PDB) are needed for non-exported symbols. A
  zero-byte PDB in the symbol cache yields `dia error 0x8007000e` and
  export-only symbols; move that cache entry and reload. Enabling a deferred
  breakpoint that cannot resolve can make WaitForEvent return
  HRESULT_FROM_WIN32(ERROR_INVALID_HANDLE) (0x80070016), after which DbgEng
  reports NoDebuggee; the VM is usually still running.
- `!handle` needs a process/thread context; at the idle break it can report
  "Unable to read handle information". Use `!process 0 0`/`.process` first.
- Extension DLLs are found from `<EnginePath>\winext` and `winxp` via
  `_NT_DEBUGGER_EXTENSION_PATH`. WinDbgX Gallery `.settings` are host-level and
  are not understood by bare DbgEng; load JS with `.scriptload`/`KernelDebug.Scripts`.
- RDP/console output may be localized; DbgEng error text may use the system code
  page. Tool output is passed through as captured.

## Known x64dbg / x64dbg-mcp quirks

- The plugin requires a bearer token; there is no auth-disable option. Empty
  tokens make every request 401. The token auto-generates on first run and is
  stored in `mcp_config.json`.
- The config is per architecture and sits next to the debugger executable, not at
  the x64dbg root. x64: `<root>\x64\mcp_config.json`; x86:
  `<root>\x32\mcp_config.json`.
- Default `IpAddress` is `127.0.0.1`, which the host cannot reach. Always write
  `0.0.0.0`.
- A running debugger loads its config/token at process start. Writing the file
  does not reconfigure a live instance.
- The agent's job object kills child processes when the job closes, so direct
  agent-launched x64dbg dies. WMI `Win32_Process.Create` creates a detached SYSTEM
  process; verified owner `NT AUTHORITY\SYSTEM` and survives the job.
- Interactive VIX launch worked on Win10_x64_22h2_sep (empty guest password), and
  both architectures bound successfully. A pending consent.exe indicates UAC; do
  not launch a duplicate.
- x64dbg loads plugins from `<exe_dir>\plugins`. The deployed symlinks under
  `C:\Tools` are convenience only; launch the real exe path.
- First deployment uploads roughly 100 MB. Extract with System32 bsdtar (or
  Expand-Archive) and remove the guest archive; no guest temp leftovers.
- Host archive creation must use `%SystemRoot%\System32\tar.exe`; Git Bash's GNU
  tar treats `F:` as a remote host for zip output.
- x64dbg-mcp `DumpMemory` formats its `size` with `{d}` inside `savedata`; x64dbg
  evaluates bare command numbers as hex, so 48 dumps 0x48 bytes. The UMD
  forwarding layer rewrites `DumpMemory` to an equivalent `ExecuteDebuggerCommand`
  (`savedata "path", address, 0x...`) with an explicit hex size. Plain decimal
  numbers/strings and `h`/`n` suffixes are normalized to `0x`; explicit `0x`
  strings are preserved. This x64dbg build evaluates `h`/`n` suffixes as 0, so
  they must not be passed through unchanged. `ReadMemory` etc. are untouched.

## Known VMware quirks

- `vmrun list` cannot distinguish paused from running. The controller caches the
  Paused state until a power operation changes it.
- Suspended detection uses `<vmx dir>/<stem>.vmss`.
- vmrun writes many errors to stdout with exit code 1; treat stdout `Error:` with
  exit 0 as failure.
- Localized vmrun output may be UTF-8, the system ANSI code page, or UTF-16 BOM;
  use `winutil::decode_console_output`. VIX batch files are ACP-encoded; agent
  batch files are UTF-8. PowerShell Chinese output is verified on both channels.
- `ActiveVm::encrypted` is re-detected from the `.vmx` on every access; a stale
  `VmPassword` after decryption is ignored.
- Empty `-gp` must be explicit; VIX empty-password policy:
  `HKLM\SYSTEM\CurrentControlSet\Control\Lsa\LimitBlankPasswordUse=0` + reboot.
  Newer Tools may still refuse; fallbacks: non-empty dedicated account or agent.
- Encrypted running VM snapshots: VIX "Authentication for encrypted virtual
  machine failed"; stop, snapshot offline, start.
- Offline snapshot/delete closes the Workstation tab; `vmware.exe <vmx>` reopens
  it asynchronously (a few seconds) without powering on.
- `vmrun captureScreen` needs guest auth; host PrintWindow fallback works during
  boot/login and is verified. On a secondary monitor with a different DPI, a
  non-DPI-aware caller gets a virtualized `GetWindowRect` (for example 1721x975)
  while PrintWindow renders physical pixels (2582x1462), producing a cropped
  "zoomed" image. Set `SetThreadDpiAwarenessContext(PER_MONITOR_AWARE_V2)` around
  the capture. `PrintWindow` on the VMware `MKSEmbedded` child returns false;
  top-level `PrintWindow(PW_RENDERFULLCONTENT)` works after the DPI fix.
  See `docs/screenshot-multimonitor.md`.
- Agent HTTP health is fast with a persistent, no-proxy reqwest client; first
  connection can be slow. Agent URL = AgentBaseUrl or guest IP + AgentPort;
  health/URL caches are short-lived and fall back to VIX in auto mode.
- Agent commands usually run as SYSTEM (different profile/locale/permissions than
  the VIX guest user); output may differ. Agent timeout kills the process tree;
  VIX timeout is best-effort.
- VIX cleanup must use a cleanup batch; agent cleanup uses a direct `del` without
  spaces. Both are verified to leave no temp files.

## State model

`VmController` holds the active target snapshot (`ActiveVm`, all per-VM resources
resolved) and a `StateCache` (power, tools, boot_started_at). `vm_select` /
`vm_set_target` replace the target and clear the cache. Operations capture the
target first and only commit cached power for that path.

`GuestManager` holds a `jobs` map, host output files, the VIX execution gate, and
an `AgentClient`. Jobs are keyed by UUID (VIX) or agent job id (agent); agent jobs
carry an optional cleanup path and agent URL for proxying/cancel.

`UmdManager` holds the ensure lock, per-VM/per-arch session cache, and HTTP
client. Its sessions are invalidated by failed ping/token checks; guest IP changes
trigger one IP refresh, and `vm_select` naturally isolates sessions by vmx path.

`KernelDebugManager` holds the worker mutex, cached `KdState`, and last preflight.
The worker owns one DbgEng session and a shared state/condvar; worker death or a
lost engine thread leaves the VM untouched but ends the debugger session. State
is authoritative for freeze decisions; guest tools check it before every guest
command/transfer.

## Verification snapshot

72 unit tests (67 server + 5 worker) + clippy/fmt clean. Live tests: GUI
lifecycle loop; offline
encrypted snapshot create/list/restore/delete; tab reopen; 6-second boot-phase
host fallback screenshot; desktop screenshot after Tools+settle; empty-password
policy on Win10_x64_22h2_sep (guest captureScreen + runProgramInGuest);
dual-channel guest smoke on the same VM: agent identity nt authority\system,
sync/multi-line/quoted/cwd/non-zero exit, async ping, cancel, timeout with
partial output, upload/download, overwrite=false, job list; forced VIX identity
f8fq with sync commands and file transfers; no leftover guest temp files.
Parallel test: four async agent PowerShell jobs (6 s sleep) all ran concurrently
and completed ~6.8 s after the first submission. Chinese test: agent PowerShell/
cmd output correct; VIX PowerShell correct after ACP batch encoding.

User-mode debugging live test on Win10_x64_22h2_sep (plugin exposes 80 tools):
first-run host deployment to C:\Tools\x64dbg, 3 symlinks, 0.0.0.0 configs with
32-hex tokens, firewall rules, interactive VIX launch; x64 and x86 both forwarded
list/GetDebugState/Echo/LoadBinary/StopDebug; fresh-process reuse of the running
listener via mcp_config.json; LaunchMode=system via WMI verified as
NT AUTHORITY\SYSTEM and surviving the agent job; no guest temp leftovers.

Kernel debugging live test on Win11_x64_LTSC (KDNET 50010, DbgEng 10.0.26100):
MCP `kd-smoke` verified preflight (UDP owner/bind, guest BCD port/hostip/key
fingerprint), attach to initial break, vertarget, !process 0 0, dx, breakpoint
set/list/hit/delete, k, r, step, break/continue, wait timeout leaving the target
running, guest-command refusal while frozen, unresolved-breakpoint rejection
without session loss, disconnect, and guest liveness. A broken zero-byte nt PDB
cache entry caused export-only symbols; moving it made DbgEng load the private
PDB.

Screenshot live test with Workstation maximized on a 150% DPI secondary monitor:
guest capture produced the full 2558x1272 framebuffer; host PrintWindow without
a DPI context produced a cropped 1721x975 image; after per-monitor-v2 awareness
the host capture was the complete 2582x1462 window. The debug MCP `screenshot`
smoke selected `host Workstation window (secondary monitor)` and saved the full
PNG. Guest fallback remains for host-capture failures. See
`docs/screenshot-multimonitor.md`.

## Tool catalog (29)

`get_system_state`, `vm_list`, `vm_select`, `vm_set_target`, `vm_start`,
`vm_stop`, `vm_restart`, `vm_pause`, `vm_resume`, `vm_snapshot_list`,
`vm_snapshot_create`, `vm_snapshot_restore`, `vm_snapshot_delete`,
`vm_screenshot`, `guest_run_command`, `guest_job`, `guest_transfer_to_vm`,
`guest_transfer_from_vm`, `umd_status`, `umd_ensure`, `umd_list_tools`,
`umd_call`, `kd_status`, `kd_connect`, `kd_disconnect`, `kd_control`,
`kd_execute`, `kd_wait_for_event`, `kd_breakpoint`.

## Phase 5 notes

Guest process list/kill, richer directory/file operations, Frida/dbgsrv/TTD
integration, and host-side boot recovery automation (screenshots exist; add
targeted mouse/keyboard actions for Startup Repair, BSOD, and login screens).
For kernel debugging, consider native wrappers for selected DbgEng operations,
more WinDbgX extension parity, token/session prewarming, and dump-file targets.
For UMD, consider native wrappers for a selected subset of x64dbg tools, an
explicit debugger stop/restart helper, token rotation and session prewarming.
Keep per-VM resources per VM, and preserve backend/identity reporting for guest
operations.

Phase 3.5 research is in `docs/phase4-kdnet-research.md`: KDNET-only transport,
UDP/BCD port preflight, authoritative kernel break state and guest-op guard,
DbgEng worker/event-pump design, breakpoints/output callbacks, and WinDbgX
Extension Gallery/JS integration options.
