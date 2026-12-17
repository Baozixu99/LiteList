# LiteList for Windows

[中文首页](../README.md) · [Download for Windows x64](https://github.com/Baozixu99/LiteList/releases/latest) · [Report an issue](https://github.com/Baozixu99/LiteList/issues)

LiteList is a native Windows desktop to-do list built with Rust and Win32. Keep a floating checklist, pin sticky notes and set reminders offline. You can also connect an AI agent through the built-in MCP server and review its results on your desktop. **The app interface is in Simplified Chinese.**

## Get started

1. On Windows 10 or 11 x64, download the file ending in `-windows-x64.zip` under **Assets**. The v1.0.0 binaries are unsigned. Compare `Get-FileHash .\LiteList-1.0.0-windows-x64.zip` in PowerShell with the matching `.sha256` file.
2. Extract the entire ZIP. Keep all three executables together and start `LiteList.exe`. No installer, administrator rights or account required.
3. Type in the bottom field and press Enter. Paste multiple lines to add several tasks. Double-click to edit, drag the handle to reorder, and tick a box to complete a task.

| Action | Shortcut or menu |
| --- | --- |
| Show the panel | `Ctrl + Alt + Space` or the system tray icon |
| Add a reminder | Right-click a task and choose **提醒设置…**. Keep the app running for timely alerts. |
| Create a sticky note | Right-click the tray icon and choose **新建桌面便签** |
| Export a backup | Choose **导出备份到文件夹** in the tray menu |
| Quit | Choose **退出 LiteList** in the tray menu |

Data lives in `%LOCALAPPDATA%\LiteList`. Create an empty `portable.flag` beside the executable before first launch to use a local `data` folder instead. Export a backup and quit before upgrading. Keep the flag and data folder together in portable mode. Versions 0.7.0 and 1.0.0 use schema 5. To return to 0.6.0 or earlier, restore a pre-upgrade backup in a separate directory.

## Try Codex in read-only mode

External interfaces are off by default. The MCP server uses local stdio. An agent can send data it reads to its model provider. Start with a sample list if your tasks are sensitive.

1. In the tray menu, choose **Agent 接口（本次运行） → MCP → 任务 → 只读**. Repeat this permission step after restarting LiteList.
2. With the Codex CLI installed, open PowerShell in the extracted directory and register the server once.

```powershell
$mcp = (Resolve-Path -LiteralPath .\LiteList-MCP.exe).Path
codex mcp add litelist -- $mcp --read-only
codex mcp get litelist
```

3. Open a new Codex conversation and ask it to “List my pending LiteList tasks grouped by tag. Keep the original wording.”

Read-only mode exposes 9 query tools. The full server exposes 27 tools, including task claims, progress updates and requests for review. A desktop user approves the result or sends it back. Desktop permissions still apply.

## Scripting

Enable **Agent 接口（本次运行） → CLI → 任务 → 只读** for the separate command-line client. Run `.\LiteList-CLI.exe task list --status pending` for JSON output.

The optional REST API listens on IPv4 loopback and requires a bearer token. Server-sent events support resuming a subscription. See the [Python client](../examples/automation.py), [PowerShell subscriber](../examples/events.ps1) and [API reference in Chinese](API.md).

[MIT license](../LICENSE)
