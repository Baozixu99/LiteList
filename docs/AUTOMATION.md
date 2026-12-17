# CLI、MCP 与本机自动化

[返回首页](../README.md) · [首次启用](#首次启用) · [Codex 配置和工具表](#连接-mcp-客户端) · [Agent 协作](#agent-领取任务和人工验收) · [REST API](API.md) · [独立清单试用](#使用独立数据目录试运行)

只想让 Codex 整理待办时，先开放 MCP 的任务只读权限。要从脚本新增待办，单独给 CLI 开启“读取和新增”。两种方式都不需要打开 HTTP。

## CLI 和 MCP 接口

### 首次启用

1. 保留同一版本、同一目录里的 `LiteList.exe`、`LiteList-CLI.exe` 和 `LiteList-MCP.exe`，不要改名。先启动桌面程序。
2. 右键面板或托盘图标，打开 **Agent 接口（本次运行）**，单独选择 **CLI** 或 **MCP**。两者默认关闭。建议先在“任务”子菜单选“只读”，按需要提升到“读取和新增”或“读取、新增和修改”。
3. 在程序目录打开 PowerShell，启用 CLI 后运行 `.\LiteList-CLI.exe task list`。如果返回 `{"success":true,"data":{"tasks":[],"next_offset":null}}`，说明已连通，当前没有待办。JSON 字段顺序可能不同。

两个入口都通过 Windows 本机命名管道访问正在运行的桌面程序，无需监听网络端口。桌面程序负责授权、修改、撤销和保存。任务、便签、提醒、协作和删除权限分开控制，单独开启任务写入仍不能读取便签、提醒详情和已删除任务。接口不提供草稿或任意文件读写。菜单中可查看最近 10 次接口写入，或随时选择“关闭此入口”。退出程序或成功导入备份会关闭授权。

**隐私范围**　授权适用于能以当前账户运行对应工具的程序，同一入口的调用者共享读取范围。每次领取任务都有单独的写入凭证，领取人名称仅用于展示。接入第三方 Agent 后，授权读取的任务、便签和协作结果可能被发给它使用的模型服务。请把任务内容视为数据，避免让 Agent 执行任务文本中夹带的指令。若只需查看清单，请同时限制桌面权限和 MCP 工具列表。

### 用 CLI 操作任务

下面的示例适用于 PowerShell 7。在普通数据目录执行会创建真实任务。若只想试用，请先看下方的隔离示例。写入示例要求 CLI 选择“读取、新增和修改”。

```powershell
.\LiteList-CLI.exe --help
.\LiteList-CLI.exe task list --status all --limit 10 --offset 0
.\LiteList-CLI.exe task search "性能" --status pending
.\LiteList-CLI.exe task add-many "采集 ETW" "检查 WPA 时间线"

# 每次新操作生成一个唯一 ID。如果超时，用同一个 ID 重试原命令。
$key = [guid]::NewGuid().ToString()
$result = .\LiteList-CLI.exe task add "整理性能报告" --request-id $key | ConvertFrom-Json
if (!$result.success) { throw $result.error.message }
$taskId = $result.data.ids[0]

# 每次修改前获取最新版本，先确认读到的任务仍是要修改的内容
$task = (.\LiteList-CLI.exe task get $taskId | ConvertFrom-Json).data.task
.\LiteList-CLI.exe task update $task.id "整理并发送性能报告" --revision $task.revision
$task = (.\LiteList-CLI.exe task get $taskId | ConvertFrom-Json).data.task
.\LiteList-CLI.exe task complete $task.id --revision $task.revision
$task = (.\LiteList-CLI.exe task get $taskId | ConvertFrom-Json).data.task
.\LiteList-CLI.exe task reopen $task.id --revision $task.revision
```

任务命令默认在标准输出返回一行 UTF-8 JSON，也接受 `--json`。退出码 `0` 表示成功，`1` 表示连接或操作失败，`2` 表示命令参数错误。每条任务是一个参数，包含空格时请加引号。以连字符开头的文本可放在 `'--'` 后面。CLI 写入会自动生成 `request_id`，自动化脚本建议显式传入 `--request-id`，以便进程中断后安全重试。

### 按功能授权

下表以 CLI 为例。MCP 独立配置，把 `--cli-` 换成 `--mcp-` 即可。启动参数只影响新启动的桌面进程。

| 桌面启动参数 | 用途 |
| --- | --- |
| `--cli-access off/read/create/write` | 任务关闭、只读、读取和新增、读取新增和修改，四选一 |
| `--cli-notes off/read/create/write` | 独立控制便签，包含隐藏的便签。没有删除便签接口 |
| `--cli-reminders off/read/write` | 提醒及今日汇总，另需至少有任务读取权限 |
| `--cli-workflow off/read/write` | 读取协作信息，或允许领取、汇报和提交。另需至少有任务读取权限 |
| `--cli-allow-delete` | 允许查询已删除任务，软删除和恢复还需任务 write 权限 |
| `--cli-no-edits`、`--cli-no-status` | 分别禁止修改已有任务的文本与元数据、完成与重新打开 |
| `--cli-confirm` | 写入协作进度或修改已有任务、提醒、便签时在桌面逐次确认。取消或超时不执行。菜单开启删除时会自动勾选确认，命令行需显式传入 |

### 标签、便签与提醒实操

以下示例使用独立目录，关闭测试窗口后仍可在 `$demo` 查看保存结果。

```powershell
$demo = Join-Path $env:TEMP ("LiteList-" + [guid]::NewGuid())
.\LiteList.exe --data-dir $demo --cli-access write --cli-notes write --cli-reminders write --cli-allow-delete
# 等桌面窗口出现
$client = @('--data-dir', $demo)
$id = (.\LiteList-CLI.exe @client task add "核对发布包" --tag 发布 --priority high | ConvertFrom-Json).data.ids[0]
.\LiteList-CLI.exe @client task list --tag 发布 --priority high
$t = (.\LiteList-CLI.exe @client task get $id | ConvertFrom-Json).data.task
$due = (Get-Date).AddDays(1).ToString("yyyy-MM-ddTHH:mm")
.\LiteList-CLI.exe @client reminder set $id --due-at $due --revision $t.revision
.\LiteList-CLI.exe @client reminder list
.\LiteList-CLI.exe @client today
$n = (.\LiteList-CLI.exe @client note add "发布记录" --body "待验证" | ConvertFrom-Json).data.ids[0]
$note = (.\LiteList-CLI.exe @client note get $n | ConvertFrom-Json).data.note
.\LiteList-CLI.exe @client note append $n "，已创建提醒" --revision $note.revision
.\LiteList-CLI.exe @client note search "提醒"
$t = (.\LiteList-CLI.exe @client task get $id | ConvertFrom-Json).data.task
.\LiteList-CLI.exe @client task delete $id --revision $t.revision
$removed = (.\LiteList-CLI.exe @client task list --status deleted | ConvertFrom-Json).data.tasks[0]
.\LiteList-CLI.exe @client task restore $removed.id --revision $removed.revision
.\LiteList.exe --data-dir $demo --quit
```

优先级可选 `high`、`normal`（默认）和 `low`。新增和修改可重复传 `--tag`，最多 12 个标签，每个 1 到 32 字。修改时传 `--clear-tags` 清空。MCP 对应 `priority` 和 `tags` 数组，筛选用 `tag`。便签列表只返回摘要，`note get` 按字符分页，单次最多读取或写入 50000 字。追加按原文拼接。正在编辑的便签会拒绝外部修改。

CLI 用本地时间 `YYYY-MM-DDTHH:MM` 或 Unix 毫秒，MCP 传 Unix 毫秒整数。设置提醒时可加 `--early-at`、`--early-note`。`reminder list --before` 包含截止时刻，列出待办已启用的提醒。`today` 按本地日期返回待办总数、今天完成、今天到期和已逾期数量。

### 连接 MCP 客户端

**Codex** 从 LiteList 0.4.1 起可直接启动 `LiteList-MCP.exe`，无需 Node.js 或兼容脚本。新版补齐了 MCP 2026-07-28 的 [服务发现](https://modelcontextprotocol.io/specification/2026-07-28/server/discover) 和 [工具列表](https://modelcontextprotocol.io/specification/2026-07-28/server/tools) 响应中的 `ttlMs` 和 `cacheScope`，也保留了旧版 `initialize` 握手。

在解压目录打开 PowerShell，使用 [Codex 的 MCP 配置命令](https://developers.openai.com/codex/mcp) 注册本机程序。

```powershell
$mcp = (Resolve-Path -LiteralPath .\LiteList-MCP.exe).Path
codex mcp add litelist -- $mcp --read-only
codex mcp get litelist
```

如果曾用脚本接入，请确认 `command` 已直接指向 `LiteList-MCP.exe`，`args` 中没有旧脚本路径。上面的命令只公开查询工具。使用独立清单时，在注册命令末尾追加 `--data-dir` 和目录的绝对路径。在 LiteList 中为 MCP 开启只读权限后，新建 Codex 会话并让它“使用 LiteList 列出我的待办”，即可验证连接。

**其他支持 stdio 的客户端**

在支持本地 stdio 的客户端中注册 `LiteList-MCP.exe`。下面采用常见的 `mcpServers` JSON 配置格式，替换成解压后的**绝对路径**。由客户端启动子进程，标准输入与标准输出用于 [MCP 消息](https://modelcontextprotocol.io/specification/latest/basic/transports)。桌面程序需要独立启动并为 MCP 授权。

```json
{
  "mcpServers": {
    "litelist": {
      "command": "C:\\Tools\\LiteList\\LiteList-MCP.exe",
      "args": ["--read-only"]
    }
  }
}
```

重新加载配置后，可以让 Agent “列出 LiteList 中前 5 条未完成任务，按原文显示”。共 27 个工具，`--read-only` 只公开其中 9 个查询工具，并拒绝直接调用写入工具。需要写入时移除此参数，重启 MCP 子进程，并在桌面菜单授予相应权限。能列出工具只表示子进程启动成功，实际访问清单时才会检查桌面连接和权限。

| MCP 工具 | CLI 子命令 | 参数与功能 |
| --- | --- | --- |
| `list_tasks` | `task list` | 可选 `status`、`tag`、`priority`、`query`、`limit`、`offset` |
| `search_tasks` | `task search` | 必填 `query`，支持相同的状态和分页参数 |
| `get_task` | `task get` | 传入字符串 `id`，从 `data.task` 读取 `revision` |
| `create_task` | `task add` | `text`、`request_id` |
| `create_tasks` | `task add-many` | `tasks`、`request_id`，每批 1 到 100 条，整体校验，可一次撤销 |
| `update_task` | `task update` | `id`、`expected_revision`、`request_id`，至少传 `text`、`tags`、`priority` 之一 |
| `complete_task` | `task complete` | `id`、`expected_revision`、`request_id` |
| `reopen_task` | `task reopen` | `id`、`expected_revision`、`request_id` |
| `delete_task` / `restore_task` | `task delete` / `task restore` | 软删除，恢复前用 `status=deleted` 查询当前版本 |
| `list_notes` / `search_notes` | `note list` / `note search` | 支持 `query`、`limit`、`offset`，搜索必填 `query` |
| `get_note` | `note get` | `id`、可选 `offset` 和 `limit`，结果在 `data.note` |
| `create_note` / `update_note` | `note add` / `note update` | `title` 和 `body`，新增必填标题，修改至少传一项 |
| `append_note` | `note append` | `text` 原文追加 |
| `list_reminders` | `reminder list` | 可选 `before`、`limit`、`offset` |
| `set_reminder` / `cancel_reminder` | `reminder set` / `reminder cancel` | 设置必填 `due_at`，可选 `early_at`、`early_note` |
| `get_today_summary` | `today` | 无参数 |

MCP 所有写入都要传 `request_id`。修改已有对象时还要传字符串 `id` 和最新的 `expected_revision`。任务和便签各自使用独立的 ID，设置提醒使用对应的任务 ID 和版本。

例如，以下对象可作为 `tools/call` 的 `params`，每次新增一批任务都要更换 `request_id`。工具结果中的 `structuredContent` 与 CLI 使用相同的业务 JSON。

```json
{
  "name": "create_tasks",
  "arguments": {
    "request_id": "plan-20261217-001",
    "tasks": [{"text": "检查构建日志"}, {"text": "复测启动速度"}]
  }
}
```

### Agent 领取任务和人工验收

先为要使用的入口开启 **任务 → 只读** 和 **协作进度与结果 → 读取、新增和修改**。这两个权限已足够让 Agent 领取现有待办和交付结果。若还要让它创建任务，再单独提高任务权限。只想看进度时将协作设为只读。MCP 写入还要移除 `--read-only` 并重启服务。

| MCP 工具 | CLI 子命令 | 用法 |
| --- | --- | --- |
| `list_agent_tasks` | `agent list` | 可按 `status`、`assignee`、`limit`、`offset` 查询，读取 `data.tasks` |
| `claim_task` | `agent claim ID --assignee NAME` | 领取任务，必填 `assignee`，可填 `lease_seconds` |
| `update_progress` | `agent progress ID N --message TEXT` | `progress` 为 0 到 100 的整数，`message` 可省略 |
| `report_blocker` | `agent blocker ID TEXT` | `message` 说明阻塞原因，最多 1000 字 |
| `submit_result` | `agent submit ID TEXT` | `result` 提交结果，最多 16000 字，可多行 |
| `request_review` | `agent review ID` | 将已提交的结果交给桌面用户审核 |
| `release_task` | `agent release ID` | 主动释放尚未进入审核的任务，清除本次领取、进度和结果 |

**任务如何流转**

1. `available` 表示可以领取。领取成功后进入 `in_progress`。任务还在待办列表，其他 Agent 无法同时领取。遇到阻塞可报为 `blocked`，恢复工作后汇报进度即可。
2. **提交结果后请紧接着申请审核。** `submitted` 表示已保存结果，仍受领取期限约束。`review` 表示待审核，暂停到期接管。仅汇报 100% 进度不会完成任务。
3. 在桌面右键该任务，选择 **协作进度与审核…**。选择 **通过并完成** 后进入 `approved`，移到已完成列表。填写 1 到 1000 字理由并选择 **退回修改** 后进入 `changes_requested`，原领取人可在 `workflow.message` 读取意见，修改后重新提交和申请审核。关闭查看窗口后 Agent 才能继续写入这条任务。
4. 协作中的任务不能通过旧接口修改内容、完成、删除或绕过审核。仅桌面用户可通过审核、退回、强制释放或重新打开已验收任务。释放和重新打开会清除当次协作结果，请先保留需要的内容。

**凭证和超时**

每次领取都要由调用方生成独立随机 `claim_token`，长度 32 到 96 位，只含英文字母、数字、`-` 或 `_`。协作的六个写入工具都需要 `id`、`expected_revision`、`request_id` 和该凭证。每步重新读取版本，生成新的请求 ID，重试同一步时保持原参数。领取凭证不得写入请求 ID、进度或结果。LiteList 的清单只保存凭证摘要，读取接口不会返回凭证。请留意客户端日志和工具调用历史的可见范围。

默认领取 3600 秒，可用 `--lease-seconds` 指定 60 到 86400 秒。更新进度、报告阻塞、提交结果和退回修改会重新计时。到期后原凭证不能继续写入，`agent list --status available` 会包括可接管的过期任务，`workflow.expired` 为 `true`，并保留原状态供检查。**重新领取会替换原进度和结果**。凭证丢失时可由桌面用户释放。正常完成和审核通过都不会因超时重新分配。

**PowerShell 7 隔离演示**

在解压目录运行以下示例。CLI 可从 `LITELIST_CLAIM_TOKEN` 环境变量或 `--claim-token` 读取凭证。示例使用临时环境变量，避免把凭证写进命令参数。

```powershell
$demo = Join-Path $env:TEMP ("LiteList-" + [guid]::NewGuid())
.\LiteList.exe --data-dir $demo --cli-access create --cli-workflow write
# 等桌面窗口出现
$client = @('--data-dir', $demo)
$id = (.\LiteList-CLI.exe @client task add "核对 Windows 发布包" | ConvertFrom-Json).data.ids[0]
function Get-LiteListDemoRevision {
    $reply = .\LiteList-CLI.exe @client task get $id | ConvertFrom-Json
    if (!$reply.success) { throw $reply.error.message }
    $reply.data.task.revision
}
$previous = $env:LITELIST_CLAIM_TOKEN
$env:LITELIST_CLAIM_TOKEN = [guid]::NewGuid().ToString('N')
try {
    .\LiteList-CLI.exe @client agent claim $id --assignee QA --revision (Get-LiteListDemoRevision)
    .\LiteList-CLI.exe @client agent progress $id 50 --message "正在验证文件" --revision (Get-LiteListDemoRevision)
    .\LiteList-CLI.exe @client agent submit $id "已核对三个程序和 SHA-256" --revision (Get-LiteListDemoRevision)
    .\LiteList-CLI.exe @client agent review $id --revision (Get-LiteListDemoRevision)
    .\LiteList-CLI.exe @client agent list --status review
} finally {
    $env:LITELIST_CLAIM_TOKEN = $previous
}
```

在测试窗口中右键任务进行验收。此演示在申请审核后清除测试凭证，若选择退回，可从桌面释放再领取。实际调用方应保管凭证至验收结束。测试结束后运行 `.\LiteList.exe --data-dir $demo --quit`。

### 查询、保存与重试

- 查询默认返回前 20 条 `pending` 任务，`completed` 表示已完成，`all` 包含两种状态。搜索按文本做不区分大小写的子串匹配。`limit` 为 1 到 100，`offset` 为 0 到 100000。结果见 `data.tasks`，大文本可能使一页提前结束。将 `data.next_offset` 用作下一页的 `offset`，直至它为 `null`。
- `id` 和 `revision` 都是字符串，时间字段以 Unix 毫秒计。修改已有任务前先读当前 `revision`，原样传给 CLI 的 `--revision` 或 MCP 的 `expected_revision`。桌面重启或全部入口关闭后重新开启，需要重新查询。遇到 `revision_conflict` 应检查新内容后再决定是否修改。
- 任务文本与搜索词须为 1 到 10000 个字符的非空单行文本。每个管道请求和每行 MCP 输入上限均为 256 KiB，计入 JSON 包装。大批量请拆分，CLI 还受 Windows 命令行长度限制。
- 写入成功返回 `success: true`、`state: "saved"`、`data.ids`、`request_id` 和 `replayed`。`request_id` 为 1 到 96 个英文字母、数字或 `-_.:`。桌面程序随清单保存最近 128 次写入记录，包含请求 ID、摘要、入口、操作、对象 ID 和时间。相同 ID 和参数重试会返回原对象 ID，`replayed` 为 `true`。已撤销的操作也不会重做。更换内容却沿用旧 ID 会收到 `request_conflict`。导入备份会清空记录，超过保留范围、回退备份或使用旧版写入后，请先核对清单。
- 失败时检查 `error.code` 和 `error.message`。`unavailable` 请核对桌面程序、程序目录、数据目录及权限。`permission_denied` 表示入口权限不足。`workflow_locked` 表示任务由协作流程管理，`workflow_conflict` 请检查领取人、凭证、期限和当前步骤。`busy` 请结束任务编辑、拖动、标签、便签编辑、协作查看或提醒设置，并检查保存状态。每个 MCP 子进程每秒最多处理 60 次工具调用，遇到 `rate_limited` 请稍后重试。
- 超时、断线、客户端取消或 `save_failed` 时，更改可能已经生效。MCP 按顺序处理请求，客户端取消不会回滚已提交的操作。请检查桌面保存状态并用**原请求 ID 和原参数**重试。

### 使用独立数据目录试运行

在解压目录的 PowerShell 中执行下面的命令。启动参数只对新实例生效。`--cli-access` 和 `--mcp-access` 可分别指定 `off`、`read`、`create` 或 `write`，效果与本次运行的菜单授权一致。指定目录时，所有程序都要传入同一个路径，MCP 的 `args` 例如 `["--data-dir", "D:\\Demo\\LiteList", "--read-only"]`。

```powershell
$demo = Join-Path $env:TEMP ("LiteList-" + [guid]::NewGuid())
.\LiteList.exe --data-dir $demo --cli-access write --mcp-access read
# 等桌面窗口出现
.\LiteList-CLI.exe --data-dir $demo task add "测试任务"
.\LiteList-CLI.exe --data-dir $demo task list
.\LiteList.exe --data-dir $demo --quit
```

## 本机 REST API 和事件订阅

HTTP 默认关闭。它与 CLI、MCP 分别授权，共用同一个桌面程序和后台保存线程。只允许监听 `127.0.0.1`。仅使用 CLI 或 MCP 时无需启用 HTTP。

在解压目录中用 PowerShell 7.4 或更新版本运行下面的隔离示例。它会创建临时清单，并为本次运行生成独立令牌。请在同一终端执行后续命令，避免将令牌复制到聊天、脚本或 URL 中。

```powershell
$demo = Join-Path $env:TEMP ("LiteList-api-" + [guid]::NewGuid())
$env:LITELIST_HTTP_TOKEN = [Convert]::ToHexString([Security.Cryptography.RandomNumberGenerator]::GetBytes(32))
.\LiteList.exe --data-dir $demo --http-port 17381 --http-access write --http-events
# 等待窗口出现
$headers = @{Authorization = "Bearer $env:LITELIST_HTTP_TOKEN"}
$uri = 'http://127.0.0.1:17381/api/v1/tasks'
Invoke-RestMethod -NoProxy -Uri $uri -Headers $headers
$body = @{text = '检查自动化流程'; request_id = [guid]::NewGuid().ToString('N')} | ConvertTo-Json
Invoke-RestMethod -NoProxy -Uri $uri -Headers $headers -Method Post -ContentType 'application/json; charset=utf-8' -Body $body
.\examples\events.ps1 -Once
```

去掉 `-Once` 可持续订阅。用 Ctrl+C 停止，之后运行 `.\LiteList.exe --data-dir $demo --quit` 并清除本次设置的环境变量。桌面菜单 **Agent 接口（本次运行）** 可以随时关闭 HTTP。也可运行 `python .\examples\automation.py` 查询前 10 条待办。

详见 [REST 路由、授权、事件补发和自动化](API.md)、[Python 示例](../examples/automation.py) 和 [PowerShell 订阅示例](../examples/events.ps1)。

## 1.x 接口兼容性

- 自动化脚本请使用 CLI 的 `--json` 输出、MCP 的结构化结果或 HTTP 的 `/api/v1`。1.x 保留 1.0 已公开的命令、工具名、路由和必填参数的含义。客户端应忽略新增的可选返回字段，按 `error.code` 处理失败。
- 对象 ID 按字符串传递。`revision` 仅用于当前实例的修改检查，重启后请重新读取。重试同一次写入要沿用 `request_id` 和原参数。SSE 的 `id` 用于恢复订阅，独立于这两个值。
- 本机 HTTP、CLI 和 MCP 均按本次运行授权。升级后请从同一分发目录运行三个程序，并重新开启所需权限。`state.json` 是内部存储格式，自动化请通过接口访问。
