#!/usr/bin/env python3
"""Portable MCP stdio smoke test for ntwork-mcp.

Examples:
    python -I scripts/mcp_smoke.py --config config.json readonly
    python -I scripts/mcp_smoke.py --config config.json --vm Win10 readonly
    python -I scripts/mcp_smoke.py --config config.json --vm Win10 offline-snapshots
    python -I scripts/mcp_smoke.py --config config.json --vm Win11 screenshot
    python -I scripts/mcp_smoke.py --config config.json --vm Win10 lifecycle

Modes:
    readonly           list tools, VM list, state, snapshots (no changes)
    screenshot         capture the active/selected VM display (VM must be on)
    offline-snapshots  create -> restore(auto_start=false) -> delete a test
                       snapshot; the VM must be OFF
    lifecycle          start -> wait Tools -> pause/resume -> restart -> stop;
                       this powers the VM on and off
    umd-smoke          ensure x64dbg + x64dbg-mcp in the running guest, then
                       list tools, Echo, LoadBinary, GetDebugState, StopDebug.
                       The first run may deploy ~100 MB from the host.
    umd-attach         discover an already-listening x64dbg-mcp without
                       deploying or launching anything (auto_ensure=false).
    kd-smoke           connect KDNET, run commands, set/hit/delete a breakpoint,
                       verify a wait timeout leaves the target running, exercise
                       an unresolved breakpoint rejection, then disconnect and
                       verify the guest still responds.
    agent-smoke        ensure the self-contained ntwork guest agent, run a
                       command, an async job, file upload/download, agent-native
                       screenshot, a cursor action batch, and a mouse move
                       through the interactive-session helper.
    agent-ui-smoke     exercise the stage-2 desktop layer: window listing,
                       clipboard get/set/clear, and a bounded UIA tree.
"""

import argparse
import json
import queue
import re
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

sys.stdout.reconfigure(encoding="utf-8", errors="replace")
sys.stderr.reconfigure(encoding="utf-8", errors="replace")


class McpClient:
    def __init__(self, cmd, show_stderr=False):
        self.proc = subprocess.Popen(
            cmd,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            bufsize=0,
        )
        self.out_q = queue.Queue()
        self.err_lines = []
        self.show_stderr = show_stderr
        self.next_id = 1
        threading.Thread(target=self._read_out, daemon=True).start()
        threading.Thread(target=self._read_err, daemon=True).start()

    def _read_out(self):
        for raw in self.proc.stdout:
            self.out_q.put(raw.decode("utf-8", "replace"))

    def _read_err(self):
        for raw in self.proc.stderr:
            line = raw.decode("utf-8", "replace").rstrip()
            self.err_lines.append(line)
            if self.show_stderr:
                print("[server stderr]", line, file=sys.stderr)

    def request(self, method, params=None, timeout=60):
        req_id = self.next_id
        self.next_id += 1
        msg = {"jsonrpc": "2.0", "id": req_id, "method": method}
        if params is not None:
            msg["params"] = params
        self.proc.stdin.write((json.dumps(msg) + "\n").encode())
        self.proc.stdin.flush()

        deadline = time.time() + timeout
        while time.time() < deadline:
            try:
                line = self.out_q.get(timeout=max(0.1, deadline - time.time()))
            except queue.Empty:
                break
            if not line.strip():
                continue
            try:
                obj = json.loads(line)
            except json.JSONDecodeError:
                print("[non-json stdout]", line.rstrip(), file=sys.stderr)
                continue
            if obj.get("id") == req_id:
                return obj
        raise TimeoutError(f"no response for {method} within {timeout}s")

    def notify(self, method, params=None):
        msg = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            msg["params"] = params
        self.proc.stdin.write((json.dumps(msg) + "\n").encode())
        self.proc.stdin.flush()

    def tool_raw(self, name, arguments=None, timeout=240):
        return self.request(
            "tools/call", {"name": name, "arguments": arguments or {}}, timeout=timeout
        )

    def tool(self, name, arguments=None, timeout=240):
        resp = self.tool_raw(name, arguments, timeout)
        if "error" in resp:
            return f"PROTOCOL ERROR: {json.dumps(resp['error'], ensure_ascii=False)}"
        result = resp.get("result", {})
        texts = [
            block.get("text", "")
            for block in result.get("content", [])
            if block.get("type") == "text"
        ]
        return "\n".join(texts) if texts else json.dumps(result, ensure_ascii=False)

    def close(self):
        try:
            self.proc.stdin.close()
        except OSError:
            pass
        try:
            self.proc.terminate()
            self.proc.wait(timeout=5)
        except Exception:
            self.proc.kill()


def initialize(client):
    resp = client.request(
        "initialize",
        {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "ntwork-smoke", "version": "0.1"},
        },
    )
    if "error" in resp:
        raise RuntimeError(f"initialize failed: {resp['error']}")
    client.notify("notifications/initialized", {})
    info = resp["result"]
    print("server:", info.get("serverInfo"))
    print("protocol:", info.get("protocolVersion"))


def show_tools(client):
    tools = client.request("tools/list", {}).get("result", {}).get("tools", [])
    print(f"tools ({len(tools)}):")
    for tool in tools:
        print(" -", tool.get("name"))
    return {tool.get("name") for tool in tools}


def report(step, output):
    print(f"\n---- {step} ----")
    print(output)


def wait_for_tools(client, timeout_s):
    deadline = time.time() + timeout_s
    last = ""
    while time.time() < deadline:
        last = client.tool("get_system_state")
        for line in last.splitlines():
            if line.strip().lower().startswith("vmware tools:"):
                value = line.split(":", 1)[1].strip().lower()
                if value.startswith("running"):
                    return True, last
                break
        time.sleep(5)
    return False, last


def select_if_requested(client, vm):
    if vm:
        report("vm_select", client.tool("vm_select", {"name": vm}))


def mode_readonly(client, args):
    show_tools(client)
    report("vm_list", client.tool("vm_list"))
    report("get_system_state", client.tool("get_system_state"))
    report("vm_snapshot_list", client.tool("vm_snapshot_list"))


def mode_screenshot(client, args):
    names = show_tools(client)
    if "vm_screenshot" not in names:
        raise AssertionError("vm_screenshot tool is missing")
    select_if_requested(client, args.vm)
    report("get_system_state", client.tool("get_system_state"))
    resp = client.tool_raw("vm_screenshot", {"max_width": 960}, timeout=120)
    if "error" in resp:
        raise AssertionError(f"screenshot protocol error: {resp['error']}")
    result = resp.get("result", {})
    text = "\n".join(
        block.get("text", "")
        for block in result.get("content", [])
        if block.get("type") == "text"
    )
    images = [b for b in result.get("content", []) if b.get("type") == "image"]
    report("vm_screenshot", text)
    if not images:
        raise AssertionError("no image block returned")
    print(
        "image block: mimeType=%s base64_chars=%d"
        % (images[0].get("mimeType"), len(images[0].get("data", "")))
    )


def mode_offline_snapshots(client, args):
    if not args.vm:
        raise SystemExit("--vm is required for offline-snapshots")
    select_if_requested(client, args.vm)
    report("state (must be off)", client.tool("get_system_state"))
    name = f"ntwork-smoke-{time.strftime('%Y%m%d-%H%M%S')}"
    for step, tool, payload, timeout in [
        ("snapshot create", "vm_snapshot_create", {"name": name}, 300),
        ("snapshot list", "vm_snapshot_list", {}, 60),
        ("snapshot restore (auto_start=false)", "vm_snapshot_restore",
         {"name": name, "auto_start": False}, 300),
        ("snapshot delete", "vm_snapshot_delete", {"name": name}, 120),
    ]:
        out = client.tool(tool, payload, timeout=timeout)
        report(step, out)
        if out.startswith("ERROR"):
            raise AssertionError(f"{step} failed")


def mode_boot_screenshot(client, args):
    if not args.vm:
        raise SystemExit("--vm is required for boot-screenshot")
    select_if_requested(client, args.vm)
    out = client.tool(
        "vm_start",
        {"headless": args.headless, "wait_for_tools_seconds": 60},
        timeout=300,
    )
    report("start (wait for Tools + desktop settle)", out)
    out = client.tool("vm_screenshot", {"max_width": 800}, timeout=120)
    report("screenshot immediately after start", out)
    if out.startswith("ERROR"):
        raise AssertionError("screenshot after start failed")
    report("stop hard", client.tool("vm_stop", {"hard": True}, timeout=180))


def mode_boot_fallback(client, args):
    if not args.vm:
        raise SystemExit("--vm is required for boot-fallback")
    select_if_requested(client, args.vm)
    stop_out = client.tool("vm_stop", {"hard": True}, timeout=180)
    report("stop before boot test (already-off is fine)", stop_out)
    time.sleep(2)
    out = client.tool(
        "vm_start",
        {"headless": args.headless, "wait_for_tools_seconds": 0},
        timeout=180,
    )
    report("start without waiting for Tools", out)
    time.sleep(args.boot_delay)
    out = client.tool("vm_screenshot", {"max_width": 800}, timeout=120)
    report("screenshot during boot", out)
    if out.startswith("ERROR"):
        raise AssertionError("boot-phase screenshot failed")
    if "host Workstation window" not in out:
        raise AssertionError("expected the host-side fallback source")
    print("VM left running (matching the pre-test state if it was running).")


def mode_guest_smoke(client, args):
    if not args.vm:
        raise SystemExit("--vm is required for guest-smoke")
    select_if_requested(client, args.vm)

    out = client.tool("guest_run_command", {"command": "echo guest-sync-ok"})
    report("guest sync echo", out)
    if "guest-sync-ok" not in out or "exit code: 0" not in out.lower():
        raise AssertionError("sync echo failed")

    vix = client.tool(
        "guest_run_command", {"command": "whoami", "backend": "vix"}
    )
    report("guest forced VIX identity", vix)
    if "Backend: vix" not in vix:
        raise AssertionError("backend=vix was not honored")
    if "f8fq" not in vix.lower():
        raise AssertionError("VIX identity does not look like the guest user")

    cn_text = "\u4e2d\u6587\u8f93\u51fa\u6d4b\u8bd5\uff1a\u4f60\u597d\uff0c\u4e16\u754c"
    cn_cmd = 'powershell -NoProfile -Command "Write-Output \'' + cn_text + '\'"'
    agent_cn = client.tool(
        "guest_run_command", {"command": cn_cmd, "backend": "agent"}
    )
    report("guest agent PowerShell Chinese", agent_cn)
    if cn_text not in agent_cn:
        raise AssertionError("agent PowerShell Chinese output is garbled")
    vix_cn = client.tool(
        "guest_run_command", {"command": cn_cmd, "backend": "vix"}, timeout=120
    )
    report("guest VIX PowerShell Chinese", vix_cn)
    if cn_text not in vix_cn:
        raise AssertionError("VIX PowerShell Chinese output is garbled")

    out = client.tool(
        "guest_run_command",
        {"command": "echo line-one\r\necho line-two 1>&2"},
    )
    report("guest multi-line stdout/stderr", out)
    if "line-one" not in out or "line-two" not in out:
        raise AssertionError("multi-line output failed")

    out = client.tool("guest_run_command", {"command": "exit /b 3"})
    report("guest non-zero exit", out)
    if "exit code: 3" not in out.lower():
        raise AssertionError("non-zero exit code was not preserved")

    out = client.tool(
        "guest_run_command",
        {"command": "cd", "cwd": r"C:\Windows"},
    )
    report("guest cwd", out)
    if "C:\\Windows" not in out and "c:\\\\windows" not in out.lower():
        raise AssertionError("cwd was not applied")

    out = client.tool(
        "guest_run_command",
        {"command": "cd", "cwd": r"Z:\definitely-missing"},
    )
    report("guest invalid cwd", out)
    if (
        "9001" not in out
        and "working directory not found" not in out
        and "failed" not in out.lower()
    ):
        raise AssertionError("invalid cwd was not reported")

    submit = client.tool(
        "guest_run_command",
        {"command": "ping -n 5 127.0.0.1", "mode": "async", "timeout_seconds": 30},
        timeout=60,
    )
    report("guest async submit", submit)
    match = re.search(r"job ([0-9a-f]+)", submit)
    if not match:
        raise AssertionError("async job id missing")
    job_id = match.group(1)
    report("guest async status", client.tool("guest_job", {"action": "status", "job_id": job_id}))
    waited = client.tool(
        "guest_job",
        {"action": "wait", "job_id": job_id, "timeout_seconds": 30},
        timeout=60,
    )
    report("guest async wait", waited)
    if "Status: succeeded" not in waited:
        raise AssertionError("async job did not succeed")
    output = client.tool(
        "guest_job",
        {"action": "output", "job_id": job_id, "stream": "stdout", "limit": 4096},
    )
    report("guest async output", output)

    cancel_submit = client.tool(
        "guest_run_command",
        {"command": "ping -n 30 127.0.0.1", "mode": "async", "timeout_seconds": 60},
        timeout=60,
    )
    report("guest cancel submit", cancel_submit)
    cancel_match = re.search(r"job ([0-9a-f]+)", cancel_submit)
    if not cancel_match:
        raise AssertionError("cancel job id missing")
    cancel_id = cancel_match.group(1)
    time.sleep(1.5)
    report(
        "guest cancel request",
        client.tool("guest_job", {"action": "cancel", "job_id": cancel_id}),
    )
    cancelled = client.tool(
        "guest_job",
        {"action": "wait", "job_id": cancel_id, "timeout_seconds": 15},
        timeout=30,
    )
    report("guest cancel wait", cancelled)
    if "cancelled" not in cancelled.lower() and "failed" not in cancelled.lower():
        raise AssertionError("cancel did not reach a terminal state")

    started = client.tool(
        "guest_run_command",
        {"command": "ping -n 10 127.0.0.1", "timeout_seconds": 2},
        timeout=120,
    )
    report("guest timeout", started)
    if "timeout" not in started.lower():
        raise AssertionError("timeout was not reported")

    upload = Path(tempfile.gettempdir()) / "ntwork-guest-upload.txt"
    download = Path(tempfile.gettempdir()) / "ntwork-guest-download.txt"
    upload.write_text("upload-payload-123\n", encoding="ascii")
    guest_upload = r"C:\Windows\Temp\ntwork-guest-upload.txt"
    guest_download = r"C:\Windows\Temp\ntwork-guest-download.txt"
    report(
        "guest upload",
        client.tool(
            "guest_transfer_to_vm",
            {"host_path": str(upload), "guest_path": guest_upload, "overwrite": True},
            timeout=180,
        ),
    )
    out = client.tool(
        "guest_run_command",
        {"command": f'type "{guest_upload}"'},
    )
    report("guest uploaded file content", out)
    if "upload-payload-123" not in out:
        raise AssertionError("uploaded content does not match")

    out = client.tool(
        "guest_run_command",
        {"command": f'echo download-payload-456> "{guest_download}"'},
    )
    report("guest create download file", out)
    report(
        "guest download",
        client.tool(
            "guest_transfer_from_vm",
            {"guest_path": guest_download, "host_path": str(download), "overwrite": True},
            timeout=180,
        ),
    )
    if not download.exists() or "download-payload-456" not in download.read_text(
        encoding="utf-8", errors="replace"
    ):
        raise AssertionError("downloaded content does not match")

    refused = client.tool(
        "guest_transfer_to_vm",
        {"host_path": str(upload), "guest_path": guest_upload, "overwrite": False},
        timeout=60,
    )
    report("guest upload overwrite=false", refused)
    if not refused.startswith("ERROR"):
        raise AssertionError("overwrite=false did not refuse an existing guest file")

    vix_host = Path(tempfile.gettempdir()) / "ntwork-guest-vix.txt"
    vix_download = Path(tempfile.gettempdir()) / "ntwork-guest-vix-download.txt"
    vix_host.write_text("vix-payload-789\n", encoding="ascii")
    guest_vix = r"C:\Windows\Temp\ntwork-guest-vix.txt"
    out = client.tool(
        "guest_transfer_to_vm",
        {
            "host_path": str(vix_host),
            "guest_path": guest_vix,
            "overwrite": True,
            "backend": "vix",
        },
        timeout=180,
    )
    report("guest VIX upload", out)
    if "via VIX" not in out or "f8fq" not in out.lower():
        raise AssertionError("VIX upload did not report the guest-user identity")
    out = client.tool(
        "guest_transfer_from_vm",
        {
            "guest_path": guest_vix,
            "host_path": str(vix_download),
            "overwrite": True,
            "backend": "vix",
        },
        timeout=180,
    )
    report("guest VIX download", out)
    if "via VIX" not in out:
        raise AssertionError("VIX download did not use VIX")
    if not vix_download.exists() or "vix-payload-789" not in vix_download.read_text(
        encoding="utf-8", errors="replace"
    ):
        raise AssertionError("VIX download content mismatch")

    report(
        "guest jobs list",
        client.tool("guest_job", {"action": "list"}),
    )
    client.tool(
        "guest_run_command",
        {
            "command": f'del /q "{guest_upload}" "{guest_download}" "{guest_vix}" 2>nul',
            "timeout_seconds": 30,
        },
    )


def mode_umd_smoke(client, args):
    select_if_requested(client, args.vm)
    report("umd_status before ensure", client.tool("umd_status", {}, timeout=180))
    arches = ["x64", "x86"] if args.umd_arch == "both" else [args.umd_arch]
    for arch in arches:
        ensure_args = {"arch": arch}
        if args.umd_launch_mode:
            ensure_args["launch_mode"] = args.umd_launch_mode
        ensure = client.tool("umd_ensure", ensure_args, timeout=1200)
        report(f"umd_ensure {arch}", ensure)
        if ensure.startswith("ERROR"):
            raise AssertionError(f"umd_ensure {arch} failed")

        listing = client.tool(
            "umd_list_tools", {"arch": arch, "auto_ensure": False}, timeout=180
        )
        lines = listing.splitlines()
        report(
            f"umd_list_tools {arch}",
            "\n".join(lines[:12]) + f"\n... ({len(lines)} lines total)",
        )
        if "GetDebugState" not in listing or "LoadBinary" not in listing:
            raise AssertionError("expected x64dbg tools were not forwarded")

        schema = client.tool(
            "umd_list_tools",
            {"arch": arch, "tool": "LoadBinary", "auto_ensure": False},
            timeout=120,
        )
        report("LoadBinary inputSchema", schema)
        if "filePath" not in schema:
            raise AssertionError("LoadBinary schema did not include filePath")

        state = client.tool(
            "umd_call",
            {"arch": arch, "tool": "GetDebugState", "auto_ensure": False},
            timeout=180,
        )
        report(f"GetDebugState {arch}", state)
        if state.startswith("ERROR"):
            raise AssertionError("GetDebugState was not forwarded")

        echo = client.tool(
            "umd_call",
            {
                "arch": arch,
                "tool": "Echo",
                "arguments": {"message": "umd-smoke-echo"},
                "auto_ensure": False,
            },
            timeout=120,
        )
        report(f"Echo {arch}", echo)
        if "umd-smoke-echo" not in echo:
            raise AssertionError("Echo did not round-trip")

        loaded = client.tool(
            "umd_call",
            {
                "arch": arch,
                "tool": "LoadBinary",
                "arguments": {"filePath": args.umd_binary},
                "auto_ensure": False,
                "timeout_seconds": 120,
            },
            timeout=240,
        )
        report(f"LoadBinary {arch}", loaded)
        if loaded.startswith("ERROR"):
            raise AssertionError("LoadBinary failed")

        paused = client.tool(
            "umd_call",
            {
                "arch": arch,
                "tool": "GetDebugState",
                "auto_ensure": False,
                "timeout_seconds": 60,
            },
            timeout=120,
        )
        report(f"GetDebugState after LoadBinary {arch}", paused)
        if "isDebugging: true" not in paused:
            raise AssertionError("debug session was not active after LoadBinary")

        stopped = client.tool(
            "umd_call",
            {
                "arch": arch,
                "tool": "StopDebug",
                "auto_ensure": False,
                "timeout_seconds": 60,
            },
            timeout=120,
        )
        report(f"StopDebug {arch}", stopped)

    report("umd_status after smoke", client.tool("umd_status", {}, timeout=180))


def mode_kd_smoke(client, args):
    if not args.vm:
        raise SystemExit("--vm is required for kd-smoke")
    select_if_requested(client, args.vm)
    report("state before KD", client.tool("get_system_state"))
    report("kd_status before connect", client.tool("kd_status"))
    connected = client.tool("kd_connect", {}, timeout=300)
    report("kd_connect", connected)
    if connected.startswith("ERROR"):
        raise AssertionError("kd_connect failed")
    try:
        duplicate = client.tool("kd_connect", {}, timeout=30)
        report("duplicate kd_connect", duplicate)
        if not duplicate.startswith("ERROR"):
            raise AssertionError("a duplicate kd_connect was not refused")
        report("kd_status connected", client.tool("kd_status"))
        target = client.tool("kd_execute", {"command": "vertarget"})
        report("vertarget", target)
        if target.startswith("ERROR"):
            raise AssertionError("vertarget failed")

        bad = client.tool(
            "kd_breakpoint", {"action": "set", "target": "nt!NoSuchSymbol_kd_smoke"}
        )
        report("unresolved breakpoint rejection", bad)
        if not bad.startswith("ERROR"):
            raise AssertionError("unresolved breakpoint was not rejected")

        set_out = client.tool(
            "kd_breakpoint", {"action": "set", "target": args.kd_target}, timeout=60
        )
        report("kd_breakpoint set", set_out)
        if set_out.startswith("ERROR"):
            raise AssertionError("breakpoint set failed")
        match = re.search(r"Breakpoint (\d+)", set_out)
        if not match:
            raise AssertionError("breakpoint id missing")
        bp_id = int(match.group(1))

        report(
            "kd_breakpoint list",
            client.tool("kd_breakpoint", {"action": "list"}, timeout=60),
        )
        frozen_guest = client.tool(
            "guest_run_command", {"command": "echo must-not-run"}, timeout=30
        )
        report("guest command refused while frozen", frozen_guest)
        if "stopped the guest" not in frozen_guest:
            raise AssertionError("guest command was not refused while the kernel was halted")

        report("kd_control continue", client.tool("kd_control", {"action": "continue"}))
        waited = client.tool(
            "kd_wait_for_event", {"timeout_seconds": 15}, timeout=30
        )
        report("kd_wait_for_event (breakpoint)", waited)
        if "Breakpoint" not in waited:
            raise AssertionError("breakpoint was not hit")
        report(
            "stack at breakpoint",
            client.tool("kd_execute", {"command": "k"}),
        )
        report(
            "kd_breakpoint delete",
            client.tool("kd_breakpoint", {"action": "delete", "id": bp_id}),
        )
        report("kd_control continue (after hit)", client.tool("kd_control", {"action": "continue"}))
        timed = client.tool("kd_wait_for_event", {"timeout_seconds": 3}, timeout=20)
        report("kd_wait_for_event (must time out, target running)", timed)
        if "remains running" not in timed:
            raise AssertionError("wait timeout did not leave the target running")
        report("kd_status while running", client.tool("kd_status"))
        rejected = client.tool("kd_execute", {"command": "r"})
        report("kd_execute refused while running", rejected)
        if "Target is running" not in rejected:
            raise AssertionError("kd_execute was not refused while the target was running")
        rejected_list = client.tool("kd_breakpoint", {"action": "list"}, timeout=30)
        report("kd_breakpoint list refused while running", rejected_list)
        if "Target is running" not in rejected_list:
            raise AssertionError("breakpoint list was not refused while the target was running")
        report("kd_control break", client.tool("kd_control", {"action": "break"}, timeout=30))
        report("kd_status while broken", client.tool("kd_status"))
        report(
            "kd_control continue before disconnect",
            client.tool("kd_control", {"action": "continue"}),
        )
        report("kd_disconnect while running", client.tool("kd_disconnect", timeout=30))
    finally:
        try:
            status = client.tool("kd_status")
            if "connected: true" in status:
                client.tool("kd_control", {"action": "break"}, timeout=30)
                client.tool("kd_disconnect", timeout=30)
        except Exception:
            pass
    time.sleep(1)
    alive = client.tool("guest_run_command", {"command": "echo kd-smoke-alive"})
    report("guest after disconnect", alive)
    if "kd-smoke-alive" not in alive:
        raise AssertionError("guest did not respond after disconnect")


def mode_umd_attach(client, args):
    show_tools(client)
    select_if_requested(client, args.vm)
    arches = ["x64", "x86"] if args.umd_arch == "both" else [args.umd_arch]
    for arch in arches:
        listing = client.tool(
            "umd_list_tools", {"arch": arch, "auto_ensure": False}, timeout=180
        )
        report(f"umd_list_tools {arch} (no ensure)", "\n".join(listing.splitlines()[:8]))
        if "GetDebugState" not in listing:
            raise AssertionError(f"existing {arch} listener was not discovered")
        state = client.tool(
            "umd_call",
            {"arch": arch, "tool": "GetDebugState", "auto_ensure": False},
            timeout=120,
        )
        report(f"GetDebugState {arch} (no ensure)", state)
        if state.startswith("ERROR"):
            raise AssertionError(f"existing {arch} listener rejected the proxied call")


def mode_agent_smoke(client, args):
    if not args.vm:
        raise SystemExit("--vm is required for agent-smoke")
    select_if_requested(client, args.vm)
    status = client.tool("guest_agent", {"action": "status"}, timeout=60)
    report("guest_agent status before", status)
    if "ntwork guest agent" not in status or "screenshot: false" in status.lower():
        ensured = client.tool("guest_agent", {"action": "ensure"}, timeout=600)
        report("guest_agent ensure", ensured)
        if ensured.startswith("ERROR"):
            raise AssertionError("self-contained agent deployment failed")
    status = client.tool("guest_agent", {"action": "status"}, timeout=60)
    report("guest_agent status after", status)
    if "ntwork guest agent" not in status:
        raise AssertionError("self-contained agent is not active")
    if "screenshot: true" not in status.lower():
        raise AssertionError("self-contained agent lacks screenshot support")

    whoami = client.tool("guest_run_command", {"command": "whoami", "backend": "agent"})
    report("agent identity", whoami)
    if "nt authority\system" not in whoami.lower():
        raise AssertionError("agent identity is not SYSTEM")

    observe = client.tool_raw("guest_observe", {"max_width": 640}, timeout=120)
    observe_result = observe.get("result", {})
    observe_blocks = observe_result.get("content", [])
    observe_text = "\n".join(
        block.get("text", "")
        for block in observe_blocks
        if block.get("type") == "text"
    )
    report("agent observe", observe_text or json.dumps(observe_result, ensure_ascii=False))
    if not any(block.get("type") == "image" for block in observe_blocks):
        raise AssertionError("guest_observe did not return an image")
    if "Source: ntwork guest agent" not in observe_text:
        raise AssertionError("guest_observe metadata is missing")

    act = client.tool_raw(
        "guest_act",
        {
            "actions": [
                {"action": "cursor_position"},
                {"action": "wait", "duration_ms": 100},
            ],
            "observe": True,
            "max_width": 640,
        },
        timeout=120,
    )
    act_result = act.get("result", {})
    act_blocks = act_result.get("content", [])
    act_text = "\n".join(
        block.get("text", "")
        for block in act_blocks
        if block.get("type") == "text"
    )
    report("agent action batch", act_text or json.dumps(act_result, ensure_ascii=False))
    if "Executed 2 guest action(s)" not in act_text:
        raise AssertionError("guest_act did not execute both actions")
    if not any(block.get("type") == "image" for block in act_blocks):
        raise AssertionError("guest_act did not return the final observation")

    submitted = client.tool(
        "guest_run_command",
        {"command": "echo agent-async-ok", "mode": "async", "backend": "agent"},
        timeout=60,
    )
    report("agent async submit", submitted)
    match = re.search(r"job ([0-9a-f]+)", submitted)
    if not match:
        raise AssertionError("agent async job id missing")
    waited = client.tool(
        "guest_job", {"action": "wait", "job_id": match.group(1)}, timeout=60
    )
    report("agent async wait", waited)
    if "Status: succeeded" not in waited:
        raise AssertionError("agent async command failed")

    upload = Path(tempfile.gettempdir()) / "ntwork-local-agent-upload.txt"
    download = Path(tempfile.gettempdir()) / "ntwork-local-agent-download.txt"
    upload.write_text("local-agent-payload\n", encoding="ascii")
    guest = r"C:\Windows\Temp\ntwork-local-agent-smoke.txt"
    report(
        "agent upload",
        client.tool(
            "guest_transfer_to_vm",
            {"host_path": str(upload), "guest_path": guest, "overwrite": True, "backend": "agent"},
            timeout=120,
        ),
    )
    report(
        "agent download",
        client.tool(
            "guest_transfer_from_vm",
            {"guest_path": guest, "host_path": str(download), "overwrite": True, "backend": "agent"},
            timeout=120,
        ),
    )
    if not download.exists() or "local-agent-payload" not in download.read_text(
        encoding="utf-8", errors="replace"
    ):
        raise AssertionError("agent download content mismatch")
    report(
        "agent input move",
        client.tool("guest_input", {"action": "move", "x": 100, "y": 100}, timeout=60),
    )
    client.tool(
        "guest_run_command",
        {"command": f'del /q "{guest}"', "backend": "agent"},
        timeout=60,
    )
    for path in (upload, download):
        try:
            path.unlink()
        except OSError:
            pass


def mode_agent_ui_smoke(client, args):
    if not args.vm:
        raise SystemExit("--vm is required for agent-ui-smoke")
    select_if_requested(client, args.vm)
    status = client.tool("guest_agent", {"action": "status"}, timeout=60)
    report("guest_agent status", status)
    if "ntwork guest agent" not in status:
        ensured = client.tool("guest_agent", {"action": "ensure"}, timeout=600)
        report("guest_agent ensure", ensured)
        if ensured.startswith("ERROR"):
            raise AssertionError("self-contained agent deployment failed")
    if "desktop: true" not in status.lower():
        ensured = client.tool("guest_agent", {"action": "ensure"}, timeout=600)
        report("guest_agent ensure (desktop)", ensured)
        if ensured.startswith("ERROR"):
            raise AssertionError("agent desktop feature upgrade failed")
        status = client.tool("guest_agent", {"action": "status"}, timeout=60)
    if "desktop: true" not in status.lower():
        raise AssertionError("self-contained agent lacks desktop features")

    windows = client.tool("guest_window", {"action": "list"}, timeout=120)
    report("guest_window list", "\n".join(windows.splitlines()[:8]))
    if "Visible guest windows" not in windows or "hwnd=" not in windows:
        raise AssertionError("guest_window list did not return windows")

    sentinel = "ntwork-clipboard-smoke-20261125"
    report(
        "guest_clipboard set",
        client.tool("guest_clipboard", {"action": "set", "text": sentinel}, timeout=60),
    )
    got = client.tool("guest_clipboard", {"action": "get"}, timeout=60)
    report("guest_clipboard get", got)
    if sentinel not in got:
        raise AssertionError("guest_clipboard did not round-trip text")
    report(
        "guest_clipboard clear",
        client.tool("guest_clipboard", {"action": "clear"}, timeout=60),
    )

    tree = client.tool(
        "guest_uia",
        {"action": "tree", "root": "desktop", "max_nodes": 80, "max_depth": 5},
        timeout=120,
    )
    report("guest_uia tree", tree[:1200] + ("..." if len(tree) > 1200 else ""))
    if "desktop|root" not in tree:
        raise AssertionError("guest_uia tree did not return the desktop root")
    if '"children"' not in tree:
        raise AssertionError("guest_uia tree JSON is missing children")


def mode_lifecycle(client, args):
    if not args.vm:
        raise SystemExit("--vm is required for lifecycle")
    select_if_requested(client, args.vm)
    report("start", client.tool("vm_start", {"headless": args.headless}, timeout=300))
    ok, state = wait_for_tools(client, 240)
    report("wait for Tools", "OK" if ok else "TIMEOUT\n" + state)
    if not ok:
        report("screenshot after boot problem", client.tool("vm_screenshot", {}, timeout=120))
        raise AssertionError("VMware Tools did not start")
    report("pause", client.tool("vm_pause"))
    report("state while paused", client.tool("get_system_state"))
    report("resume", client.tool("vm_resume"))
    report("restart hard", client.tool("vm_restart", {"mode": "hard"}, timeout=300))
    ok, state = wait_for_tools(client, 240)
    report("wait for Tools after restart", "OK" if ok else "TIMEOUT\n" + state)
    if not ok:
        raise AssertionError("VMware Tools did not return after restart")
    report("stop hard", client.tool("vm_stop", {"hard": True}, timeout=180))
    report("final state", client.tool("get_system_state"))


def default_exe():
    root = Path(__file__).resolve().parent.parent
    for candidate in (
        root / "target" / "release" / "ntwork-mcp.exe",
        root / "target" / "debug" / "ntwork-mcp.exe",
    ):
        if candidate.is_file():
            return str(candidate)
    raise SystemExit("built binary not found; run `cargo build` first")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument(
        "mode",
        choices=[
            "readonly",
            "screenshot",
            "offline-snapshots",
            "boot-screenshot",
            "boot-fallback",
            "guest-smoke",
            "lifecycle",
            "umd-smoke",
            "umd-attach",
            "kd-smoke",
            "agent-smoke",
            "agent-ui-smoke",
        ],
    )
    parser.add_argument("--config", required=True, help="config.json path")
    parser.add_argument("--exe", default=None, help="ntwork-mcp executable")
    parser.add_argument("--vm", default=None, help="VM name to select before testing")
    parser.add_argument("--headless", action="store_true", help="force nogui in lifecycle mode")
    parser.add_argument(
        "--boot-delay",
        type=float,
        default=6.0,
        help="seconds after vm_start before the boot-fallback screenshot",
    )
    parser.add_argument(
        "--umd-arch",
        choices=["x64", "x86", "both"],
        default="x64",
        help="architecture exercised by umd-smoke (default x64)",
    )
    parser.add_argument(
        "--umd-binary",
        default=r"C:\Windows\System32\notepad.exe",
        help="guest executable LoadBinary opens during umd-smoke",
    )
    parser.add_argument(
        "--umd-launch-mode",
        choices=["auto", "interactive", "system"],
        default=None,
        help="override UserModeDebug:LaunchMode for umd-smoke",
    )
    parser.add_argument(
        "--kd-target",
        default="nt!NtQuerySystemInformation",
        help="kernel symbol used by kd-smoke (must resolve and be hit by background activity)",
    )
    parser.add_argument("--show-stderr", action="store_true")
    args = parser.parse_args()

    client = McpClient(
        [args.exe or default_exe(), "--config", args.config],
        show_stderr=args.show_stderr,
    )
    try:
        initialize(client)
        {
            "readonly": mode_readonly,
            "screenshot": mode_screenshot,
            "offline-snapshots": mode_offline_snapshots,
            "boot-screenshot": mode_boot_screenshot,
            "boot-fallback": mode_boot_fallback,
            "guest-smoke": mode_guest_smoke,
            "lifecycle": mode_lifecycle,
            "umd-smoke": mode_umd_smoke,
            "umd-attach": mode_umd_attach,
            "kd-smoke": mode_kd_smoke,
            "agent-smoke": mode_agent_smoke,
            "agent-ui-smoke": mode_agent_ui_smoke,
        }[args.mode](client, args)
        print("\nSMOKE TEST PASSED:", args.mode)
    finally:
        client.close()


if __name__ == "__main__":
    main()
