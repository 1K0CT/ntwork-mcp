# ntwork-mcp

[English](../README.md) | [简体中文](README.zh-CN.md) | [配置](configuration.zh-CN.md) | [提示](tips.zh-CN.md)

基于 Rust 的 VMware Workstation MCP 服务器，覆盖 VM 控制、客机操作、用户态调试与
KDNET 内核调试。它替代 [windbg-mcp](https://github.com/memoryforensics1/windbg-mcp)
的 VM 控制与客机执行层，将用户态调试转发到 x64dbg + x64dbg-mcp，并在独立 worker 中
运行 DbgEng 内核会话。

**v0.1.0。** 覆盖 VM 生命周期与快照、客机命令/任务与文件互传、Agent 原生桌面自动化、
x64dbg-mcp 转发和 KDNET 内核调试。内核调试只使用 KDNET；本项目本身不实现调试器。
服务器以 MCP stdio 方式运行。

核心能力：

- VM 生命周期、快照、启动健康检查与多显示器感知截图
- 客机命令、任务、文件互传、快速截图、鼠标/键盘、UIA、窗口与剪贴板
- 自包含 ntwork Guest Agent，以及原生 VMware VIX 回退通道
- 通过 x64dbg + x64dbg-mcp 的用户态调试
- 通过 KDNET + 独立 DbgEng worker 的内核调试
- 多 VM 目标切换、backend/identity 报告、超时边界与凭据/token 脱敏

## 环境要求

宿主机：

- Windows 10/11 x64。
- 安装 VMware Workstation，提供 `vmrun.exe` 与 VIX。
- 从源码构建需要 Rust 1.88+ 与 Cargo（edition 2024）。

按功能可选：

- 内核调试：Windows SDK Debugging Tools（`dbgeng.dll`、`winext\`、`winxp\`）。
- 用户态调试：宿主机 x64dbg 树及 x64dbg-MCP 插件。
- Guest 快速执行：自包含 ntwork Guest Agent（通过 VIX 引导部署）；原生 VIX 无需 Guest 安装。
- MCP 客户端（Claude Code 或其他 stdio MCP Host）。

目标 Guest：

- 运行中的 Windows VM，Guest 操作需要 VMware Tools。
- Guest 凭据，或可用的自包含 ntwork Guest Agent。
- KDNET：`bcdedit /debug on`，以及匹配的 `net` hostip/port/key 配置。

## 安装

### 从源码构建

将仓库克隆或复制到 Windows 宿主机，同时构建服务器及其 helper：

```bash
cargo build --release
```

交付文件必须位于同一目录：

```text
target/release/ntwork-mcp.exe
target/release/ntwork-kd-worker.exe
target/release/ntwork-guest-agent.exe
```

服务器从自身可执行文件旁查找 worker 与 Guest Agent；三个二进制应一起部署，只部署其中一个会导致内核调试或 Agent 功能不可用。

### 配置

把 `config.example.json` 复制为 `config.json`，填入宿主机 VM 路径、Guest 凭据和可选调试器路径。
配置搜索顺序：`--config` → `NTWORK_MCP_CONFIG` → 可执行文件旁 `config.json` / `appsettings.json` → 当前目录。

完整字段和示例见 [配置文档](configuration.zh-CN.md)。

### 注册 MCP 服务器

MCP stdio 配置：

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

CLI：`-c/--config <PATH>`、`-h/--help`、`-V/--version`。日志输出到 stderr；
`NTWORK_MCP_LOG=debug` 开启调试日志。

> Windows 下运行中的 exe 会被锁定。若 MCP 服务器正在运行，`cargo build --release`
> 可能报“拒绝访问”；需先停止或重连 MCP 服务器。重新构建会在 `target/debug`
> 下重新生成 debug 缓存。

## 快速开始

注册服务器后，让 MCP 客户端依次执行：

1. `get_system_state` / `vm_list` 查看当前 VM 与资源；
2. `vm_select` 选择目标 VM，必要时 `vm_start`；
3. 使用 `guest_run_command` / `guest_transfer_to_vm` 做客机操作；结果会报告
   backend 与执行身份；
4. 用户态调试先 `umd_status`，再 `umd_ensure`，随后用 `umd_list_tools` /
   `umd_call` 转发调试器调用；
5. 内核调试调用 `kd_connect`，用 `kd_execute` 检查状态，用 `kd_breakpoint`
   管理断点，最后 `kd_disconnect`。

典型内核调试流程：

```text
get_system_state -> vm_select -> kd_status -> kd_connect
kd_execute "vertarget" -> kd_execute "!process 0 0"
kd_breakpoint set nt!NtQuerySystemInformation
kd_control continue -> kd_wait_for_event 15
kd_execute "k" -> kd_breakpoint delete 0
kd_control continue -> kd_disconnect
```

当 `kd_status` 显示 `frozen=true` 时，Guest 命令会被拒绝；先执行
`kd_control action=continue` 再继续客机操作。

## MCP 工具（36 个）

| 工具 | 说明 |
| --- | --- |
| `get_system_state` | 当前 VM、电源、Tools、逐 VM 资源、Guest 通道与启动健康 |
| `vm_list` | 所有已配置 VM 与状态/资源；只读 |
| `vm_select` / `vm_set_target` | 切换已配置 VM / 任意 .vmx 路径 |
| `vm_start` / `vm_stop` / `vm_restart` / `vm_pause` / `vm_resume` | 电源控制 |
| `vm_snapshot_list` / `vm_snapshot_create` / `vm_snapshot_restore` / `vm_snapshot_delete` | 快照管理 |
| `vm_screenshot` | 多显示器感知的 Guest/宿主机截图，自动回退 |
| `guest_run_command` | 在 Guest 中执行 cmd.exe；sync/async；backend=auto/agent/vix |
| `guest_job` | 任务 status/output/wait/cancel/list |
| `guest_transfer_to_vm` / `guest_transfer_from_vm` | 宿主机 ↔ 客机文件复制 |
| `guest_agent` | 检查、升级或部署自包含 ntwork Guest Agent |
| `guest_observe` | Agent 原生快速截图，返回前台窗口/光标元数据与内联预览 |
| `guest_input` | 在当前交互式 Guest 桌面注入鼠标/键盘输入 |
| `guest_act` | 顺序执行一批输入动作，可选返回最终观察 |
| `guest_uia` | 有界 UI Automation 树与元素级操作 |
| `guest_window` | 列出并控制现有顶层窗口 |
| `guest_clipboard` | 读取、写入或清空剪贴板文本 |
| `umd_status` | 只读检查当前 VM 的 x64dbg/x64dbg-mcp 依赖状态 |
| `umd_ensure` | 探测、部署、配置、启动并验证当前 VM 的调试器 |
| `umd_list_tools` | 转发 `tools/list`；可返回单个工具的 inputSchema |
| `umd_call` | 向当前 VM 转发任意 x64dbg-mcp `tools/call` |
| `kd_status` | KDNET 状态、frozen 标志、最后事件、扩展与预检报告 |
| `kd_connect` / `kd_disconnect` | 连接 KDNET / 断开并恢复目标运行 |
| `kd_control` | break、continue、step_into、step_over |
| `kd_execute` | 在内核断下时执行 WinDbg 命令并捕获完整输出 |
| `kd_wait_for_event` | 等待断点/异常事件；超时不会打断目标 |
| `kd_breakpoint` | 设置/列出/删除/启用/禁用内核断点 |

## 客机操作

客机执行使用两种通道：

- 自包含 ntwork Guest Agent（快速路径，通常以 `nt authority\system` 运行）
- 原生 VMware VIX（无需 Guest 安装，以 `GuestUsername` 运行）

命令、任务和文件互传都会报告 backend 与执行身份。`guest_agent action=ensure`
负责部署或升级自包含 Agent。`guest_observe`、`guest_input`、`guest_act` 提供快速桌面
观察与输入；`guest_uia`、`guest_window`、`guest_clipboard` 提供元素级 UI Automation、
窗口控制与剪贴板操作。

Agent HTTP API 有意不认证，只适用于 `LocalSubnet` 上可信、可丢弃的实验 VM；不要暴露到
生产或不可信网络。

双通道选择、任务语义、空密码策略、性能与安全细节见
[客机操作提示](tips.zh-CN.md#客机操作)。

## 用户态调试（x64dbg + x64dbg-mcp）

本项目不实现调试器，只负责 Guest 内 x64dbg-mcp 的前置依赖与 MCP 转发。用户态调试仅使用
x64dbg-mcp；Frida 与 dbgsrv 经测试吞吐量低于 x64dbg-mcp，且 x64dbg 是其功能超集，因此不纳入
后续开发。

前置条件：

- 宿主机 x64dbg 树包含 `x64\plugins\x64dbg-MCP-Server.dp64` 与
  `x32\plugins\x64dbg-MCP-Server.dp32`，并配置到
  `UserModeDebug.X64dbgPath`
- VM 已启动、Tools running、Guest 凭据可用
- 宿主机能访问 Guest 的监听端口
- `LaunchMode=system` 需要 Guest HTTP Agent；交互启动使用 VIX

`umd_ensure` 按“复用现有监听器 → Guest 内安装 → 宿主机部署”的顺序解决依赖，
`umd_call` 将 JSON-RPC 工具转发到当前 VM。token 不会返回。

依赖链、按架构认证、启动方式、代理重试规则与 `DumpMemory` 归一化见
[用户态调试提示](tips.zh-CN.md#用户态调试)。

## 内核调试（KDNET + DbgEng）

内核调试只使用 KDNET。独立的 `ntwork-kd-worker.exe` 持有 DbgEng，因此传输等待或引擎
故障不会阻塞 VM/Guest 管理通道。

`kd_connect` 会执行 UDP 端口预检、校验 Guest 的 debugtype/hostip/port 与 KDNET key
指纹，然后连接 worker。`kd_status` 是冻结状态的权威来源；内核冻结时拒绝 Guest 命令。
`kd_wait_for_event` 超时不会打断目标，也不会调用 `SetInterrupt`。

hostip 选择、状态/客机保护、符号与断点、命令与扩展等细节见
[内核调试提示](tips.zh-CN.md#内核调试)。

## 开发

构建与测试：

```bash
cargo build --release
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

MCP stdio 冒烟测试脚本：

```bash
python -I scripts/mcp_smoke.py --config config.json readonly
python -I scripts/mcp_smoke.py --config config.json --vm <VM_NAME> guest-smoke
python -I scripts/mcp_smoke.py --config config.json --vm <VM_NAME> kd-smoke
python -I scripts/mcp_smoke.py --config config.json --vm <VM_NAME> agent-smoke
```

模式：`readonly`、`screenshot`、`offline-snapshots`、`boot-screenshot`、
`boot-fallback`、`guest-smoke`、`lifecycle`、`umd-smoke`、`umd-attach`、
`kd-smoke`、`agent-smoke`、`agent-ui-smoke`。`umd-smoke` 首次运行可能部署约 100 MB；
`kd-smoke` 需要一台已启用 KDNET 且正在运行的 VM，测试结束后保持 VM 运行。`agent-smoke`
还会调用 `guest_observe` 和 `guest_act`；`agent-ui-smoke` 验证窗口列表、剪贴板往返与 UIA 树。

源码结构：

```text
src/server.rs       MCP 工具与服务器说明
src/vm/             vmrun 驱动的生命周期、快照、截图
src/guest/          任务、VIX 执行、Guest Agent 客户端与部署
src/guest_agent/    自包含 Agent HTTP API、屏幕/桌面 helper、UIA
src/umd/            x64dbg 依赖链与 x64dbg-mcp 代理
src/kd/             KDNET 预检、DbgEng worker、管理器
scripts/            冒烟测试脚本
docs/               多语言文档
```

## 已验证

- 单元测试与静态检查通过：82 个测试、`clippy -D warnings`、`fmt --check`。
- MCP stdio：36 个工具注册；状态、列表、选择与工具发现正常。
- 自包含 Agent：通过 VIX 部署、安装为 SYSTEM 计划任务，提供命令/任务/文件服务，返回带
  前台窗口元数据的 Agent 原生截图，执行批量输入，并通过交互式会话 helper 向 Notepad
  注入鼠标/键盘/文本/拖拽，已用 Guest 截图验证。
- 桌面层：窗口列表/聚焦、剪贴板写入/读取/清空、UIA 树、Notepad 编辑控件的 `set_value`
  以及“文件”菜单的 `invoke` 均已实测；`agent-ui-smoke` 覆盖只读检查。
- Guest 操作：双通道、执行身份、同步/异步任务、超时/取消、文件上传下载与清理已在
  Windows 10/11 测试客机验证。
- VM 生命周期与快照：GUI 启动、Tools/桌面就绪、暂停/恢复、重启/关机、离线加密快照
  创建/列出/恢复/删除以及标签页恢复验证。
- 用户态调试：x64dbg 部署、token 复用、x64/x86 工具转发、交互式/SYSTEM 启动验证。
- 内核调试：KDNET 预检、初始断点、断点管理、超时语义、客机操作保护、符号加载、
  扩展/JS、命令执行与真实 bugcheck 分析验证。
- 截图：Guest 截图、宿主机 Workstation 截图、混合 DPI 副屏与后端回退验证。
- 客机认证、中文输出编码与 Agent 并发任务已在实验客机验证。

## License

MIT，详见 [LICENSE](..\LICENSE)。
