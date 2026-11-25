# ntwork-mcp

[English](../README.md) | [简体中文](README.zh-CN.md)

基于 Rust 的 VMware Workstation MCP 服务器，作为 [windbg-mcp](https://github.com/memoryforensics1/windbg-mcp)
虚拟机控制与客机执行层的优化替代。它将 VM 生命周期、客机操作、用户态调试和
KDNET 内核调试统一暴露为 MCP 工具，供 Claude Code 等 MCP 客户端驱动实验环境。

**初始版本（v0.1.0）。** 覆盖生命周期、快照、客机命令执行、宿主机/客机文件互传、
通过 x64dbg + x64dbg-mcp 转发的用户态调试，以及基于 KDNET 的内核调试。
内核调试只使用 KDNET；本项目本身不实现调试器，用户态调试由 Guest 内的
x64dbg-mcp 承担，内核会话由独立 `ntwork-kd-worker.exe` 持有 DbgEng。

## 简介

`ntwork-mcp` 通过 MCP stdio 暴露 VMware Workstation 与 Guest 操作：

- 管理 VM 电源与快照；
- 通过可选 HTTP Agent 或原生 VIX 在 Guest 中执行命令、传输文件；
- 接入 x64dbg + x64dbg-mcp 进行用户态调试；
- 通过 KDNET 接入 DbgEng 进行内核调试，提供权威断下状态与客机操作保护。

内核调试使用独立 worker 进程，因此 DbgEng 等待、符号加载或引擎故障不会阻塞
VM/Guest 管理通道。

## 功能

- VM 生命周期：启动 / 关机 / 重启 / 暂停 / 恢复
- 快照创建 / 列表 / 恢复 / 删除（带安全保护）
- 多 VM 配置与运行时切换
- 启动健康检查、桌面稳定等待、多显示器感知截图（副屏优先宿主机窗口截图，Guest 截图回退）
- 客机命令执行：捕获 stdout/stderr/退出码，支持同步与异步任务
- 宿主机 ↔ 客机文件互传（下载原子提交）
- 自包含 Guest Agent：命令、任务、文件传输、Agent 原生截图、交互式桌面鼠标/键盘输入、
  UI Automation、窗口管理与剪贴板
- 双通道客机执行：
  - Guest 内 HTTP Agent 快速路径（兼容 slavecomputer；通常以 SYSTEM 运行）
  - 原生 VMware VIX 回退（以 Guest 用户运行，无需在 VM 内安装任何程序）
- 用户态调试跳板（x64dbg + x64dbg-mcp）：
  - 自动探测、部署、启动目标 VM 内的调试器并获取认证 token
  - x64/x86 监听 Guest 9094/9095 端口，始终绑定当前选中的 VM
  - 通过 `umd_call` 转发任意 x64dbg-mcp 工具
- 基于 KDNET 与独立 DbgEng worker 的内核调试：
  - UDP 端口预检，并通过客机 BCD 校验 hostip/port 与 key 指纹
  - 权威的 Break/Go 状态；内核断下时拒绝客机命令
  - 断点 API、事件回调、扩展以及 JavaScript/DbgModel
  - 等待超时绝不打断内核；断开连接会恢复目标运行
- 工具输出面向 LLM、显式报告 backend/identity、所有操作有超时边界，日志中不出现
  密码或调试器 token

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
- Guest 凭据，或可用的 Guest HTTP Agent。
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

服务器从自身可执行文件旁查找 worker；只部署其中一个会导致内核调试不可用。

### 创建配置

```powershell
Copy-Item config.example.json config.json
```

编辑 `config.json`，填入宿主机 VM 路径、Guest 凭据以及可选的 x64dbg/DbgEng 路径。
`config.json` 含密码，已在 `.gitignore` 中排除。配置搜索顺序：`--config` →
`NTWORK_MCP_CONFIG` → 可执行文件旁 `config.json` / `appsettings.json` → 当前目录。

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

## 配置

全局只保留宿主级配置，属于某台 VM 的资源全部放在该实例下。建议从
`config.example.json` 开始；下面的示例使用抽象路径：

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

请将示例中的所有 `C:\path\to` 替换为本机安装路径，并按实际 VM 修改名称与端口；`C:\Tools` 与
`C:\Windows\Temp` 是 Guest 内置默认值，不是宿主机路径。更多 VM 直接追加到 `Instances`，
每台 VM 各自保留凭据、KDNET 端口/key、Guest Agent 端口、快照策略与超时覆盖。

关键字段：

| 字段 | 说明 |
| --- | --- |
| `VmrunPath` | 宿主 vmrun.exe 路径；支持 `%VAR%` 展开 |
| `VmwareUiPath` | 可选，显式 vmware.exe 路径；默认由 VmrunPath 推导 |
| `DefaultVm` | 启动时选中的 VM；为空取第一个实例 |
| `VmPassword` | VM 加密密码（vmrun `-vp`），不是 Guest 密码 |
| `GuestUsername` / `GuestPassword` | Guest 凭据；VIX 使用，Agent 路径忽略密码 |
| `Headless` | 默认 false（GUI），保留 Workstation 标签页 |
| `RestoreTab` | 快照操作后恢复标签页（关机 VM 使用 `-t`，保持关机），默认 true |
| `Kdnet` | 每 VM 的 KDNET 端口与 key；内核调试只使用 KDNET |
| `Guest.AgentPort` | Guest HTTP Agent 端口（默认 24447） |
| `Guest.AgentBaseUrl` | 显式 Agent URL；为空时通过 Guest IP 自动解析 |
| `Guest.PreferAgent` | 是否允许 Agent 快速路径，默认 true |
| `Guest.TempDir` | 命令批处理使用的 Guest 临时目录，默认 `C:\Windows\Temp`；不能含空格 |
| `Snapshots` | 每 VM 快照策略，缺省继承全局 `Security`；保护名单取并集 |
| `Timeouts` | 每 VM 超时覆盖，缺省继承全局 `Timeouts` |
| `ToolsWaitSeconds` | 启动/重启后等待 Tools 的上限 |
| `DesktopSettleSeconds` | Tools running 后额外等待桌面就绪 |
| `GuestCommandSeconds` | 客机命令默认超时 |
| `GuestFileTransferSeconds` | 客机文件传输默认超时 |
| `UserModeDebug.X64dbgPath` | 宿主机 x64dbg 根目录（含 `x64\x64dbg.exe`、`x32\x32dbg.exe` 与 x64dbg-MCP 插件）。**全局字段，非每 VM** |
| `UserModeDebug.GuestToolsPath` | Guest 内探测/部署根目录，默认 `C:\Tools` |
| `UserModeDebug.StartupTimeoutSeconds` | 启动后等待监听端口的上限，默认 60 |
| `UserModeDebug.AuthToken` | 可选备用 token；通常留空，从 `mcp_config.json` 读取 |
| `UserModeDebug.LaunchMode` | `auto`（先 VIX 交互，再 WMI SYSTEM）、`interactive`、`system` |
| `KernelDebug.EnginePath` | 包含 `dbgeng.dll`、`winext\`、`winxp\` 的调试器根目录 |
| `KernelDebug.ExtensionPath` | 扩展搜索路径；为空时使用 `<EnginePath>\winext;<EnginePath>\winxp` |
| `KernelDebug.SymbolPath` | 符号路径；默认使用系统符号缓存（`%ProgramData%\Dbg\sym`）与微软符号服务器 |
| `KernelDebug.Scripts` | 附加后自动 `.scriptload` 的 JavaScript 文件 |
| `KernelDebug.StartupTimeoutSeconds` | 等待 KDNET 连接与初始断下的上限 |
| `KernelDebug.CommandTimeoutSeconds` | `kd_execute` 默认超时 |
| `KernelDebug.Preflight` | 是否启用 UDP 端口预检 |
| `KernelDebug.PreflightGuestBcd` | 是否通过客机校验 BCD hostip/port/key 指纹 |

每 VM 配置优先于全局 `Security` / `Guest` / `Timeouts`。`UserModeDebug` 与 `KernelDebug` 刻意保持全局：它们描述一份宿主机调试器树、符号缓存和与 VM 无关的启动策略；KDNET 端口/key 与客机凭据仍按 VM 划分。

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

### 双通道与执行身份

每次调用可选择：

- `backend=auto`（默认）：自包含 ntwork Guest Agent 健康时走 Agent，否则回退 VIX。
- `backend=agent`：强制 Guest Agent（自包含 Agent 或兼容的外部 Agent）；命令通常以 `nt authority\system` 运行（`guest_agent ensure` 会把本地 Agent 安装为 SYSTEM 计划任务）。工具会通过 `whoami` 验证并显示真实身份。
- `backend=vix`：强制原生 VIX；以 `GuestUsername` 身份运行，无需 Guest 内安装。

每个任务/结果都会显示 `Backend` 与 `Identity`。需要用户配置目录、映射盘、用户权限或区域设置时使用 `backend=vix`；需要 SYSTEM 权限或更高速度时使用 `backend=agent`。Agent 最多并发 4 个任务；VIX 客机操作串行。

Agent URL：优先 `Guest.AgentBaseUrl`，否则通过 `getGuestIPAddress` + `Guest.AgentPort` 自动解析；健康检查有缓存，`auto` 模式下不可达时自动回退 VIX。

### 自包含 Guest Agent

`guest_agent action=ensure` 会把同目录的 `ntwork-guest-agent.exe` 上传到
`C:\ProgramData\ntwork-mcp`，安装为 SYSTEM 计划任务、开放配置的 TCP 端口并等待
`/health`。该操作要求 VM 运行、VMware Tools 可用、Guest 凭据有效，并具有 Guest 管理员
权限。Agent 实现 `backend=agent` 所需的命令/任务/文件 API；外部 slavecomputer 风格 Agent
仍兼容，但不再是必需依赖。若外部 Agent 已占用配置端口，`ensure` 会报告冲突，不会自动停止它。缺少当前截图/桌面能力的旧版自包含 Agent 会被 `ensure` 停止、替换并重新启动。

**安全声明：Agent HTTP API 有意不实现连接认证。** 它只适用于可信、可丢弃且可被入侵而无损害的
实验/测试 VM（例如恶意样本或漏洞分析环境），防火墙规则仅限 `LocalSubnet`。严禁把 Agent 端口
暴露到生产、共享或不可信网络；命令、文件、输入、窗口、剪贴板和 UIA 接口都等价于完整的交互式
Guest 控制权限。

`guest_observe` 是 GUI 自动化的快速观察路径：通过自包含 Agent 捕获当前交互式桌面，
默认保存全分辨率 JPEG（可用 `format=png` 获取 PNG），并返回内联 JPEG 预览、前台窗口/
进程、光标、会话和 DPI 元数据。Agent 原生路径避免 `vmrun captureScreen` 的开销，通常
只需数百毫秒。启动/登录阶段或 Agent 不可用时仍使用 `vm_screenshot`。

`guest_input` 通过自包含 Agent 操作当前交互式桌面，动作包括 `move`、`click`、
`double_click`、`triple_click`、`right_click`、`middle_click`、`mouse_down`、
`mouse_up`、`drag`、`wheel`、`scroll`、`key`、`hold_key`、`text`、`wait` 和
`cursor_position`；鼠标坐标为 Guest 主屏像素。`drag` 使用 `to_x`/`to_y`，
`hold_key`/`wait` 使用 `duration_ms`，`scroll` 使用 `direction`/`amount`，`key` 可重复。
`guest_act` 顺序执行一批动作，并可返回最终 `guest_observe` 图像。输入与捕获由启动到
已登录会话中的 helper 执行，因此 Guest 必须已登录且未锁屏；锁屏、UAC 安全桌面和断开的
RDP 会话无法控制。内核冻结时输入会被拒绝。

`guest_uia` 暴露有界的 Windows UI Automation 控制视图树和元素级操作：`invoke`、
`set_value`、`focus`、`select`、`expand`、`collapse`、`toggle`、`scroll_into_view`。
节点 id 是位置路径（例如 `foreground|root/0/2` 或 `hwnd:<id>|root/...`），只对当前 UI
树有效；界面变化后应重新观察。`guest_window` 列出可见顶层窗口，并可聚焦、移动、调整大小、
最小化、最大化或恢复；应用启动有意不单独实现，使用 `guest_run_command` 即可。`guest_clipboard`
读取、写入或清空 Unicode 剪贴板文本。这些操作同样在活动会话 helper 中执行，内核冻结时会被拒绝。

### 命令与任务

`guest_run_command` 将命令包装为 Guest 批处理文件后执行，支持多行命令、引号和 cmd 语法，并捕获 stdout/stderr/退出码。

- `mode=sync`：等待完成并返回输出与退出码。
- `mode=async`：立即返回任务 id，用 `guest_job` 查询：
  - `status`：状态、backend、身份、退出码、原因
  - `output`：按字节偏移分页读取 stdout/stderr（每页最多 1 MiB）
  - `wait`：等待终态并返回每路前 1 MiB
  - `cancel`：请求取消；Agent 会杀进程树，VIX 为尽力而为
  - `list`：最近任务列表
- 非零退出码在两条通道上都标记为 `failed` 并保留退出码。
- 每路输出最多保留 64 MiB；任务保存在 MCP 进程内存中，输出文件保存在宿主临时目录。
- 超时包含 Agent 排队时间；VIX 超时后 vmrun 会被终止并尝试清理，Guest 进程可能短暂残留。

### 文件互传

- Agent：HTTP 流式上传/下载，上传携带 SHA-256 校验。
- VIX：`copyFileFromHostToGuest` / `copyFileFromGuestToHost`。
- 下载先写宿主机临时文件，成功后原子提交；尽量自动创建父目录；`overwrite` 默认 true。
- 大文件速度受 VIX 复制速度限制；Agent 路径明显更快。

### 前置条件与空密码

客机操作要求 power=running 且 VMware Tools=running。空密码仅在 Guest 策略允许空密码登录时可用：

1. `secpol.msc` → 本地策略 → 安全选项 → “账户: 限制本地账户使用空密码进行控制台登录” → 已禁用；
2. 或管理员执行：

   ```powershell
   Set-ItemProperty -Path 'HKLM:\SYSTEM\CurrentControlSet\Control\Lsa' `
     -Name LimitBlankPasswordUse -Value 0 -Type DWord
   ```

3. 重启 Guest；
4. 始终显式传空 `-gp ""`（服务器已这样构造参数）。

较新的 VMware Tools 可能仍拒绝空密码，VMware 无公开开关。替代方案：为 MCP 使用专用非空密码管理员账号、使用 Guest HTTP Agent 快速路径、或非空密码 + 自动登录。

未安装 Agent 时，原生 VIX 路径无需 Guest 内任何程序，只要凭据/策略允许登录即可。

### 性能（参考实验环境）

- Agent 同步命令往返：约 0.03–0.1 秒
- Agent 小文件上传/下载：约 0.4 秒 / <0.1 秒
- 原生 VIX 命令往返：约 4–6 秒（批处理上传 + 执行 + 输出复制）
- VIX 小文件复制：约 1–3 秒

Agent 是首选快速路径，VIX 是可移植的回退方案。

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

### 依赖链

`umd_ensure`（以及 `auto_ensure=true` 的 `umd_call`/`umd_list_tools`）按顺序执行：

1. **复用现有监听**：探测 Guest 9094（x64dbg.exe）/9095（x32dbg.exe）。端口已开时，在运行中调试器旁读取 `mcp_config.json` 的 token，用 JSON-RPC `ping` 验证后直接使用。
2. **使用 Guest 安装**：端口未开时，在 `C:\Tools` 下查找标准布局（优先 `C:\Tools\x64dbg\x64\x64dbg.exe` 与 `C:\Tools\x64dbg\x32\x32dbg.exe`），补齐插件/配置后启动。
3. **从宿主机部署**：Guest 内不存在时，将宿主机 `X64dbgPath` 整树压缩上传，解压到 `C:\Tools\x64dbg`，创建 `C:\Tools\x64dbg.exe`、`x32dbg.exe`、`x86dbg.exe` 符号链接，写入各架构配置后启动。首次约上传 100 MB。

工具不会静默杀掉调试器。若 x64dbg 进程已在运行但端口未开（例如启动时未加载插件），需手动关闭后重试；若 Guest 内存在待处理的 UAC 提示，也需先批准/取消，或改用 `LaunchMode=system`。

### 配置与认证

x64dbg-mcp 强制 Bearer token，且没有关闭认证的配置项。服务器会在调试器 exe 旁合并/写入各架构的 `mcp_config.json`：

```json
{
  "IpAddress": "0.0.0.0",
  "Port": 9094,
  "AutoStart": true,
  "AuthToken": "<32 位十六进制>"
}
```

`IpAddress` 必须保持 `0.0.0.0`；绑定 `127.0.0.1` 会导致宿主机无法访问。已有 token 会保留；仅当文件和 `UserModeDebug.AuthToken` 都没有 token 时才生成。token 不会出现在日志或工具输出中。服务器会尽量通过 Agent 创建/刷新 TCP 9094/9095 的 Windows 防火墙入站规则。

### 启动方式

- `interactive`：VIX `runProgramInGuest -interactive -noWait`，优先进入 Guest 用户交互会话，也是 `auto` 的首选。
- `system`：通过 Agent 调用 WMI `Win32_Process.Create`，以 SYSTEM 启动独立进程。Agent 的 Windows Job Object 在 job 关闭时会杀掉子进程，因此必须用 WMI 脱离 job；该调试器仍可被本 MCP 代理控制。
- `auto`：先尝试交互 VIX，短暂等待监听或进程；若既无进程也无 UAC 提示，再回退到 WMI SYSTEM 启动。

`umd_ensure` 支持可选参数 `launch_mode`，仅对本次调用覆盖 `UserModeDebug.LaunchMode`。

### 转发行为

x64dbg-mcp 每个 Guest 只绑定一个调试器服务，本服务器负责按当前 VM 分流：

- `umd_list_tools` 转发 `tools/list`，可查询单个工具的 inputSchema。
- `umd_call` 转发 `tools/call`，`arguments` 必须是 JSON 对象。
- 调用始终指向**当前选中的 VM**；`vm_select` 后下一次调试调用会绑定到新 VM 的监听。
- 工具名沿用插件的 CamelCase 名称，例如 `GetDebugState`、`LoadBinary`（参数 `filePath`）、`AttachProcess`（参数 `pid`）、`SetBreakpoint`、`ReadMemory`、`GetAllRegisters`、`ExecuteDebuggerCommand`（参数 `command`）、`WaitForPause`。实测插件版本提供 80 个工具。
- 超时/传输失败绝不重试，因为调试命令可能已经执行；HTTP 401 会重新读取 token 后重试一次，因为认证失败的命令未被执行。
- `DumpMemory` 的 size 在转发层归一化：普通十进制（48 或 "48"）、`0x` 形式、`h`/`n` 后缀都转换为等价的显式 `0x` size，并通过 `savedata` 命令执行。这样修正了 x64dbg-mcp 将十进制 size 直接拼进 x64dbg 十六进制表达式的问题：48、"0x30"、"30h"、"48n" 都会精确 dump 48 字节。显式 `0x` 字符串保持原样；`h`/`n` 会转为 `0x`，因为当前 x64dbg 版本会把这两个后缀求值为 0。

典型流程：

```text
vm_start -> umd_status -> umd_ensure -> umd_list_tools
umd_call(GetDebugState) -> umd_call(LoadBinary, {"filePath":"C:\\Windows\\System32\\notepad.exe"})
umd_call(GetAllRegisters) -> umd_call(StopDebug)
```

## 内核调试（KDNET + DbgEng）

内核调试只使用 KDNET。独立的 `ntwork-kd-worker.exe` 进程持有 DbgEng，因此传输等待、符号加载或引擎故障不会阻塞 VM/客机 MCP 服务器。worker 在 `kd_connect` 时启动，在 `kd_disconnect` 时结束；目标始终是当前选中的 VM。

`kd_connect` 依次执行：

1. **UDP 预检**：用 `GetExtendedUdpTable` 枚举端口占用（TCP 检查对 KDNET 无效），再持有独占 UDP 绑定探针；探针在 worker 连接前释放。端口被占用时报告进程名与 PID。
2. **客机 BCD 校验**（Agent/VIX 可用时）：通过客机命令读取 `debugtype`、`hostip`、`port` 与 key 的 SHA-256 指纹。key 本身不会输出或返回。端口或指纹不一致会直接拒绝。
3. **引擎连接**：worker 从 `KernelDebug.EnginePath` 加载 `dbgeng.dll`，设置符号/扩展路径，使用 `net:port=<port>,key=<key>` 连接。`DEBUG_ENGOPT_INITIAL_BREAK` 让目标停在第一个事件；worker 会吸收合成的初始断下，确保第一次 `go` 落在真实断点上。
4. **扩展**：加载 `winext;winxp` 下的 `kdexts`、`ext`、`kext`、`uext`、`DbgEngCoreDMExt`、`DbgModelApiXtn`、`JsProvider`，以及可选脚本；逐个报告警告。

### 稳定的宿主机地址

KDNET 把调试器宿主机 IP 存储在目标客机的 BCD 中，而不是本服务器的配置里。Wi-Fi 或 DHCP
地址变化会使已写入的 hostip 失效，即使 VM 与 Agent 都正常，内核调试也会中断。应优先使用
稳定的宿主机虚拟网卡地址，例如 VMware host-only 网络在宿主机一侧的地址，并保持固定。
VMnet8 NAT 的宿主机侧地址可能无法从 NAT 客机直接访问；host-only 的 VMnet 网卡或专用
host-only 网卡更可靠。如果宿主机地址变化，需在客机执行
`bcdedit /set {dbgsettings} hostip <address>` 并重启。预检会报告不属于本机的 Guest hostip。

### 状态与客机保护

`kd_status` 显示引擎的权威执行状态：`Go`、`Break`、`StepOver`、`StepInto` 或 `NoDebuggee`，并在内核停下时置 `frozen=true`。VMware 的电源状态在内核断下时仍显示 running，因此做客机操作前要看 `kd_status` / `get_system_state`，不要只看 `vm_list`。

内核冻结时，`guest_run_command`、`guest_job` 提交与客机文件传输会立即被拒绝，并提示先执行 `kd_control action=continue`。`kd_wait_for_event` 使用事件泵，超时不会调用 `SetInterrupt`，目标继续运行。需要主动断下时使用 `kd_control action=break`。

`vm_select`、`vm_stop`、`vm_restart`、`vm_snapshot_restore` 会先断开内核调试。调试会话丢失只代表 DbgEng 传输结束，不代表 VM 已停止；应先通过客机命令或截图确认，再重新连接。

### 符号与断点

内核符号从 `KernelDebug.SymbolPath` 按需加载，默认值为：

```text
srv*%ProgramData%\Dbg\sym*https://msdl.microsoft.com/download/symbols
```

`kd_breakpoint` 直接使用 DbgEng 断点 API，不解析命令文本。设置/删除/启停断点要求目标已断下。无法解析的表达式会被拒绝并删除，不会留下 deferred 断点；在活动内核上启用未解析断点可能导致引擎丢失等待。非导出符号无法解析时先执行：

```text
kd_execute command=".reload /f nt"
```

然后重设断点。导出符号（如 `nt!NtCreateFile`、`nt!NtQuerySystemInformation`）无需私有符号即可使用。若符号缓存里存在 0 字节文件（下载中断），DbgHelp 会报 `dia error 0x8007000e` 并退回导出符号；移走该缓存文件后重新加载即可。

### 命令与扩展

`kd_execute` 支持 `vertarget`、`k`、`r`、`lm`、`!process 0 0`、`!handle`、`.reload /f nt`、`dx @$curprocess` 等 WinDbg 命令。执行控制命令（`g`、`t`、`p`、`gu`、`q`、`.detach`、`.restart`、`.reboot`）会被拒绝，请使用 `kd_control` 或 `kd_disconnect`。`JsProvider.dll` 已加载，`.scriptload` 与 `dx` 可用；WinDbgX Gallery 的 `.settings` 属于宿主级配置，裸 DbgEng 不加载，可通过 `KernelDebug.Scripts` 或 `kd_execute` 显式加载 JS/扩展。

## 虚拟机生命周期行为

### GUI 默认与标签页

`Headless` 默认 false，`vm_start` 默认 GUI，保留 Workstation 标签页；`headless=true` 仅用于后台自动化。

关机状态下 `vm_snapshot_create` / `vm_snapshot_delete` 会关闭 Workstation 标签页。当 Workstation 正在运行且该 VM `RestoreTab=true` 时，服务器会恢复标签页：运行中的 VM 用 `vmware.exe <vmx>` 聚焦已有标签页；关机 VM 用 `vmware.exe -t <vmx>` 在现有 Workstation 窗口中恢复标签页，且不会启动 VM。此前已观察到普通 `vmware.exe <vmx>` 会意外启动关机 VM，`-t` 路径可避免该问题。标签页聚焦是幂等的，不会产生重复标签。

### 启动健康、桌面稳定等待与截图

启动/重启/自动启动后，最多等待 `ToolsWaitSeconds` 让 Tools running，再等待 `DesktopSettleSeconds` 使桌面就绪。`get_system_state` 会显示 booting / suspected boot anomaly（启动修复、BSOD、启动卡死等）。

启动警告结果会自动附带截图。`vm_screenshot` 根据 Workstation 窗口所在显示器选择后端：

- **Workstation 位于非主显示器**：优先聚焦目标 VM 标签页并截取宿主机 Workstation 窗口
  （`PrintWindow`），失败时回退到 Guest `vmrun captureScreen`；
- **Workstation 位于主显示器或没有 GUI 窗口**：优先 Guest `vmrun captureScreen`，
  失败时回退到宿主机窗口截图。

宿主机截图线程会先切换到 per-monitor-v2 DPI 感知，再调用 `GetWindowRect` / `PrintWindow`。
否则 Windows 返回虚拟化的逻辑坐标，而合成器按物理像素绘制，副屏且 DPI 不同时就会出现
放大/右侧或底部被裁掉的截图。宿主机截图包含 Workstation 窗口边框与标签栏，Guest 截图是
干净的 Guest 帧缓冲。PNG 落盘，返回缩放 JPEG；工具文本会注明实际来源及回退原因。

### 运行中的加密 VM 与快照

VMware VIX 不支持运行中加密 VM 的快照/恢复；服务器会返回“先关机 → 关机快照 → 再开机”的工作流。关机状态下加密快照正常。离线删除加密快照时 vmrun 可能返回假错误“无法读取虚拟机的配置文件”，服务器会复查列表确认实际结果。

### 快照安全

- 删除默认关闭（`Snapshots.DeleteEnabled=false`）
- 保护名单大小写不敏感
- 默认保护最后一个快照
- 删除前校验存在性并给出大小写纠正建议
- `vm_snapshot_list show_tree=true detect_current=true` 会返回快照树；VM 运行时还会通过
  Guest 的 `cmd /c ver` 读取 Windows 版本，并与 `26100.9974` 这类快照名匹配。由于
  `vmrun` 不提供“当前快照”标记，这只是启发式判断；`last_good` 等非版本命名无法按构建号匹配。

### 稳定性与安全

- 所有 vmrun 调用串行化并有硬超时
- 超时只杀 vmrun，不影响 VMware 的 VM 进程
- 状态短期缓存，避免长操作阻塞状态查询
- vmrun 输出按 UTF-8 / 系统 ANSI 代码页 / UTF-16 BOM 解码；VIX 批处理按 Guest ANSI 代码页编码
- 密码不出现在日志、错误或工具输出中
- 每次访问 VM 时重新检测 .vmx 加密标记，解密后旧的 `VmPassword` 会被忽略
- VIX 清理使用批处理文件（直接 `cmd /c del` 在带空格参数下会失败）；Agent 侧删除；已验证无残留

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

## 路线图

- 计划：Guest 进程列表/终止、更丰富的文件/目录工具、TTD 集成，以及启动故障的宿主机自动恢复（已有截图；增加针对自动修复、BSOD、登录界面的定向鼠标/键盘操作）。
- 内核调试后续：为部分 DbgEng 操作提供原生包装、补充 WinDbgX 扩展兼容、token/会话预热，以及 dump 文件目标。
- 用户态调试后续：将部分 x64dbg-mcp 工具暴露为原生 MCP 工具、增加显式停止/重启调试器的工具、改进 token 轮换与多 VM 会话预热。
- 可选：在既无 Agent 又无法使用 VIX 认证的环境自动部署 Rust Guest Helper。
- 解密 VM 后可考虑 `vmcli MKS captureScreenshot` 作为额外截图后端。

## License

MIT，详见 [LICENSE](..\LICENSE)。
