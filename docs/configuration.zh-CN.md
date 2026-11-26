# 配置

本页包含完整配置结构与字段说明。`config.json` 含凭据，已被 git 忽略。
[English](configuration.md) | [简体中文](configuration.zh-CN.md)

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
