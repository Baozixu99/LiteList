# LiteList 轻单

**Windows 桌面待办清单、便签和提醒。** 把今天要做的事放在桌面边缘，按 `Ctrl + Alt + Space` 随时唤出。也可以让 Codex 领取任务、汇报进度，再由你在桌面上验收。

LiteList is a lightweight, local-first Windows to-do list with sticky notes, reminders and a built-in MCP server for AI agents. Built with Rust and Win32.

**[下载 Windows x64 版](https://github.com/Baozixu99/LiteList/releases/latest)** · [English quick start](docs/EN.md) · [接入 Codex](#连接-mcp-客户端) · [使用手册](docs/DESKTOP.md) · [反馈问题](https://github.com/Baozixu99/LiteList/issues)

<p align="center">
  <img src="docs/desktop.png" width="43%" alt="浅色桌面清单，按优先级和标签安排工作、生活与练习">
  &nbsp;
  <img src="docs/agent.png" width="43%" alt="深色清单中 Codex 正在处理一条任务，另一条已提交并等待人工审核">
</p>

## 下载和第一次使用

支持 **Windows 10 / 11 x64**。解压即可运行，无需管理员权限、Rust 或账号。桌面功能可离线使用，界面为简体中文。

1. 在 [Releases](https://github.com/Baozixu99/LiteList/releases/latest) 的 **Assets** 中下载文件名以 `-windows-x64.zip` 结尾的压缩包。`Source code` 只包含源码。
2. 解压到能长期保留的文件夹，双击 **`LiteList.exe`**。请把三个 EXE 放在同一目录。
3. 点击面板底部，输入“整理周五的产品演示”并按回车。右键这条任务，选择 **提醒设置…**。做完后点击左侧复选框。

[直接下载 v1.0.0](https://github.com/Baozixu99/LiteList/releases/download/v1.0.0/LiteList-1.0.0-windows-x64.zip) · [SHA-256 校验文件](https://github.com/Baozixu99/LiteList/releases/download/v1.0.0/LiteList-1.0.0-windows-x64.zip.sha256) · [从旧版升级](docs/DESKTOP.md#升级与回退)

v1.0.0 的程序未签名。可在 PowerShell 运行 `Get-FileHash .\LiteList-1.0.0-windows-x64.zip`，与校验文件中的哈希值比对。

## 桌面常用操作

| 想做什么 | 如何操作 |
| --- | --- |
| 快速记下多条任务 | 在底部粘贴多行文字，按回车批量添加 |
| 编辑、排序、撤销 | 双击文字编辑，拖动右侧手柄排序。在输入框外按 `Ctrl + Z` 撤销任务操作 |
| 只看重要任务 | 右键任务设置标签和优先级，再右键面板选择 **筛选任务** |
| 贴一张便签 | 右键托盘图标，选择 **新建桌面便签**。隐藏后可用 **显示全部便签** 找回 |
| 收起或找回面板 | 点击右上角箭头收起。按 `Ctrl + Alt + Space` 唤出，也可以从系统托盘打开 |
| 备份或换电脑 | 右键选择 **导出备份到文件夹**。在新电脑导入前，先备份目标清单，导入会替换清单 |

提醒需要程序保持运行。默认数据保存在 `%LOCALAPPDATA%\LiteList`，可从托盘菜单打开。[便携模式](docs/DESKTOP.md#便携模式)可把数据放在程序旁。

## 连接 MCP 客户端

LiteList 内置 [Model Context Protocol（MCP）服务](docs/AUTOMATION.md#连接-mcp-客户端)。只使用桌面功能时可以跳过本节。CLI、MCP 和 HTTP 均默认关闭。授权给 Agent 的内容可能发送到它使用的模型服务。

以已安装 Codex CLI 的电脑为例，先用只读方式体验。

1. 启动 LiteList，右键面板，选择 **Agent 接口（本次运行） → MCP → 任务 → 只读**。
2. 在解压目录打开 PowerShell，首次注册时执行以下命令。若已配置过 `litelist`，先用 `codex mcp get litelist` 核对路径。

```powershell
$mcp = (Resolve-Path -LiteralPath .\LiteList-MCP.exe).Path
codex mcp add litelist -- $mcp --read-only
codex mcp get litelist
```

3. 新建 Codex 会话，试试下面的请求。

> 用 LiteList 列出我的未完成任务，按标签分组。没有标签的单独列出，保留任务原文。

`--read-only` 公开 9 个查询工具，实际可读范围取决于桌面授权。退出 LiteList 后授权失效。若能看到工具却读不到任务，请检查桌面程序是否运行、MCP 任务权限是否开启，以及两个程序是否使用同一目录和同一份数据。

## Agent 领取任务和人工验收

完整的 MCP 服务提供 27 个工具。要让 Agent 处理已有任务，请移除注册参数 `--read-only` 并重启 MCP 服务。在桌面为 MCP 开启 **任务 → 只读** 和 **协作进度与结果 → 读取、新增和修改**。

例如，先在桌面添加“校对新版使用说明”，再让 Codex 领取它、汇报进度、提交结果并申请审核。你可以右键任务打开 **协作进度与审核**，选择通过或退回。进度达到 100% 后仍需人工验收。

[协作流程与命令](docs/AUTOMATION.md#agent-领取任务和人工验收) · [在临时清单试用](docs/AUTOMATION.md#使用独立数据目录试运行)

## CLI 和 MCP 接口

启用 **Agent 接口（本次运行） → CLI → 任务 → 只读** 后，在解压目录运行 `.\LiteList-CLI.exe task list --status pending`。命令返回 JSON。CLI 和 MCP 分别授权，都无需监听网络端口。

[命令示例和工具对照表](docs/AUTOMATION.md) · [权限说明](docs/AUTOMATION.md#按功能授权) · [查询和重试](docs/AUTOMATION.md#查询保存与重试)

## 本机 REST API 和事件订阅

需要从 Python、PowerShell 或本机 n8n 调用时，可单独启用 REST API。服务仅监听 `127.0.0.1`，使用 Bearer 令牌认证。SSE 支持从上次处理的事件继续订阅。

[隔离试用](docs/AUTOMATION.md#本机-rest-api-和事件订阅) · [API v1 参考](docs/API.md) · [Python 示例](examples/automation.py) · [PowerShell 订阅](examples/events.ps1)

## 开发与反馈

[从源码构建和测试](docs/DEVELOPMENT.md) · [发布和验收](docs/RELEASE.md) · [MIT 许可证](LICENSE)

遇到问题时，请在 [Issues](https://github.com/Baozixu99/LiteList/issues) 附上 LiteList 版本、Windows 版本、复现步骤和预期结果。请隐去私人任务、便签、访问令牌和领取凭证。
