# ntwork-mcp

[English](README.md) | [简体中文](docs/README.zh-CN.md) | [Configuration](docs/configuration.md) | [Tips](docs/tips.md)

Rust MCP server for VMware Workstation VM control, guest operations, user-mode
debugging, and KDNET kernel debugging. It replaces
[windbg-mcp](https://github.com/memoryforensics1/windbg-mcp)'s VM-control and
guest-execution layers, forwards user-mode debugging to x64dbg + x64dbg-mcp, and
runs kernel sessions in an isolated DbgEng worker.

**v0.1.0.** Scope covers VM lifecycle and snapshots, guest commands/jobs and file
transfer, agent-native desktop automation, x64dbg-mcp forwarding, and KDNET
kernel debugging. Kernel debugging is KDNET-only; this project does not implement
a debugger itself. The server is written in Rust and runs as an MCP stdio process.

Core capabilities:

- VM lifecycle, snapshots, boot health, and monitor-aware screenshots
- Guest commands, jobs, file transfer, fast screenshots, mouse/keyboard, UIA,
  windows, and clipboard
- Self-contained ntwork guest agent plus native VMware VIX fallback
- User-mode debugging through x64dbg + x64dbg-mcp
- Kernel debugging over KDNET with an isolated DbgEng worker
- Multi-VM targeting, backend/identity reporting, bounded operations, and
  credential/token redaction

## Requirements

Host:

- Windows 10/11 x64.
- VMware Workstation with `vmrun.exe` and VIX.
- Rust 1.88+ with Cargo to build from source (edition 2024).

Optional, depending on the features used:

- Windows SDK Debugging Tools (`dbgeng.dll`, `winext\`, `winxp\`) for kernel
  debugging.
- A host x64dbg tree with the x64dbg-MCP plugins for user-mode debugging.
- The self-contained ntwork guest agent for the fast guest-execution and desktop
  paths; native VIX works without it.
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

Keep them in the same directory. The server locates the worker and guest agent
next to its own executable; deploy all three together.

### Configure

Copy `config.example.json` to `config.json`, then fill in host VM paths, guest
credentials, and optional debugger paths.
Configuration search order: `--config`, `NTWORK_MCP_CONFIG`,
`config.json` / `appsettings.json` next to the executable, then the current
directory.

See the [Configuration guide](docs/configuration.md) for the complete schema and
field reference.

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

Guest execution uses one of two channels:

- the self-contained ntwork guest agent (fast; normally `nt authority\system`)
- native VMware VIX (no guest installation; runs as `GuestUsername`)

Commands, jobs, and file transfers report their backend and identity.
`guest_agent action=ensure` deploys or upgrades the self-contained agent.
`guest_observe`, `guest_input`, and `guest_act` provide fast desktop observation
and input; `guest_uia`, `guest_window`, and `guest_clipboard` provide
element-level UI Automation, window control, and clipboard access.

The agent HTTP API is intentionally unauthenticated and only for trusted,
disposable lab VMs on a `LocalSubnet`; never expose it to production or untrusted
networks.

Backend selection, job semantics, empty-password setup, performance, and security
details: [Guest operations tips](docs/tips.md#guest-operations).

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

`umd_ensure` resolves the dependency chain (existing listener -> guest install ->
host deployment), and `umd_call` proxies JSON-RPC tools to the active VM. Tokens
are never returned.

Dependency-chain details, per-architecture authentication, launch modes, proxy
retry rules, and `DumpMemory` normalization:
[User-mode debugging tips](docs/tips.md#user-mode-debugging).

## Kernel debugging (KDNET + DbgEng)

Kernel debugging is KDNET-only. A separate `ntwork-kd-worker.exe` process owns
DbgEng, so a transport wait or engine fault cannot block VM/guest management.

`kd_connect` runs UDP owner/bind preflight, verifies the guest debugtype/hostip/
port and a SHA-256 fingerprint of the key, then attaches the worker. `kd_status`
is authoritative for the frozen state; guest commands are refused while frozen.
A `kd_wait_for_event` timeout leaves the target running and never calls
`SetInterrupt`.

Stable hostip selection, state/guest-guard behavior, symbol and breakpoint
handling, and supported commands/extensions:
[Kernel debugging tips](docs/tips.md#kernel-debugging).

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

## License

MIT. See [LICENSE](LICENSE).
