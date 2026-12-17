# LiteList 本机 API v1

[返回 README](../README.md#本机-rest-api-和事件订阅) · [Python](../examples/automation.py) · [PowerShell](../examples/events.ps1)

## 连接和授权

从新桌面实例启动。例如在已设置 `LITELIST_HTTP_TOKEN` 的进程环境中运行 `.\LiteList.exe --http-port 17381 --http-access read --http-events`。如果同一数据目录已在运行，请先正常退出旧实例。指定 `--http-port 0` 可让系统分配端口，在托盘的 Agent 接口菜单中查看。

- 基址为 `http://127.0.0.1:17381/api/v1`。只接受本机进程通过 IPv4 回环访问。使用精确的 `Host: 127.0.0.1:17381`，端口根据配置替换。
- 在启动前生成 32 至 96 位独立随机令牌，只用字母、数字、短横线或下划线。每个请求都要发送 `Authorization: Bearer <token>`。应用不把该令牌写入清单。更换令牌需退出并用新环境启动。
- 不支持浏览器跨站请求、代理转发或 URL 中的令牌。请勿把本机接口暴露到局域网或公网。持有同一令牌的客户端共享本次运行的 HTTP 权限。
- 使用 HTTP/1.1，写入时指定 `Content-Type: application/json`、`Content-Length` 和 UTF-8 JSON 对象。每个连接处理一次请求，拒绝分块请求。请求上限 256 KiB，包含转换后的内部请求。每秒最多 60 个已认证请求，最多同时处理 8 个连接，其中事件流最多 4 条。

| 新实例参数 | 允许的范围 |
| --- | --- |
| `--http-access off/read/create/write` | 任务关闭、读取、读取和新增、读取新增和修改 |
| `--http-notes off/read/create/write` | 便签独立授权，至少开启任务或便签中的一项 |
| `--http-reminders off/read/write` | 提醒和今日汇总，另需任务读取权限 |
| `--http-workflow off/read/write` | 协作信息和领取操作，另需任务读取权限 |
| `--http-events` | 允许订阅，按上述权限过滤各类事件 |
| `--http-allow-delete` | 查询回收站，软删除和恢复还需任务修改权限 |
| `--http-no-edits`、`--http-no-status` | 禁止编辑已有任务文本和元数据、禁止完成与重新打开 |
| `--http-confirm` | 修改已有数据或协作写入前要求桌面用户确认 |

## 路由

表中省略 `/api/v1` 前缀。GET 参数使用 UTF-8 URL 编码。除路径中的 `id` 外，字段与 [MCP 工具](AUTOMATION.md#连接-mcp-客户端) 共用定义。ID 和版本均用字符串。新建、修改、删除和动作类请求一律带 `request_id`，对已有对象写入时还需先查询并传回 `expected_revision`。不要在正文中重复路径 ID。

| 方法与路径 | 参数或用途 |
| --- | --- |
| GET `/tasks` | `status`、`query`、`priority`、`tag`、`limit`、`offset`。传 `query` 时搜索 |
| GET `/tasks/{id}` | `data.task` 包含最新 `revision` |
| POST `/tasks` | `text`，可选 `tags`、`priority` |
| POST `/tasks/batch` | `tasks` 为 1 至 100 个 `{"text":"…"}` 对象，整批可选 `tags`、`priority` |
| PATCH `/tasks/{id}` | `text`、`tags`、`priority` 至少一项 |
| POST `/tasks/{id}/complete`、`/tasks/{id}/reopen` | 完成、重新打开普通任务 |
| DELETE `/tasks/{id}`、POST `/tasks/{id}/restore` | 软删除。用 `GET /tasks?status=deleted` 取得恢复所需版本 |
| GET `/notes`、GET `/notes/{id}` | 列表可用 `query` 搜索，详情可用 `offset` 和 `limit` 分页读取正文 |
| POST `/notes`、PATCH `/notes/{id}` | `title` 和 `body`，新增必填标题，修改至少传一项 |
| POST `/notes/{id}/append` | `text` 原样追加 |
| GET `/reminders`、GET `/today` | 有效提醒列表可选 `before`，今日汇总按本地日期 |
| PUT 或 DELETE `/tasks/{id}/reminder` | 设置时传 `due_at`，可选 `early_at` 和 `early_note`。时间为 Unix 毫秒整数 |
| GET `/agent/tasks` | 可按 `assignee`、`status`、`offset` 和 `limit` 过滤 |
| POST `/tasks/{id}/claim` | `assignee`，可选 `lease_seconds`，默认 3600 秒 |
| POST `/tasks/{id}/progress`、`/tasks/{id}/blocker` | 前者传 `progress` 和可选 `message`，后者必填 `message` |
| POST `/tasks/{id}/submit` | 提交 `result` |
| POST `/tasks/{id}/review`、`/tasks/{id}/release` | 请求人工验收或主动释放 |
| GET `/events` | SSE 订阅，见下文 |

六个协作写入操作还要传客户端单独生成的 `claim_token`。每次领取使用一枚独立随机凭证，避免与 HTTP 令牌、请求 ID 共用。提交结果后及时申请审核。仅桌面用户可以通过或退回，详见[协作流程](AUTOMATION.md#agent-领取任务和人工验收)。

## 写入、重试和自动化

成功返回 HTTP 200 及 `{"success":true,"data":…}`。写入成功还会返回 `state: "saved"`、`request_id`、`replayed` 和 `data.ids`。例如对 `PATCH /tasks/1` 发送以下正文，版本从 `GET /tasks/1` 获取。

```json
{"request_id":"qa-edit-20261217-01","expected_revision":"替换为当前版本","priority":"high","tags":["验收"]}
```

失败响应中读取 `error.code`、`error.message`。400 检查字段，401 检查令牌，403 检查授权或人工确认，404 检查资源，409 检查版本、协作所有权、编辑状态或重复请求，429 请稍后再试。保存失败或连接超时时，先检查桌面状态。最近 128 次写入可用原请求 ID 和完全相同的参数重试，避免重复新增。成功后下一次修改使用新请求 ID 和新版本。

本机运行的 n8n 可用 HTTP Request 节点，目标主机使用 `127.0.0.1`，凭据选择 Bearer Auth。用触发事件的唯一 ID 生成稳定的请求 ID。发送 JSON 正文后检查 `success`、`state` 和 `data.ids`。容器或云端实例的回环地址属于其自身，请使用与 LiteList 同机的本地进程。

## SSE 与断线恢复

- 第一次连接 `GET /events` 收到 `ready` 和当前游标，再全量读取需要的列表。保留连接，按事件提示刷新。游标是字符串，独立于任务版本和请求 ID。
- `change` 只提供类型、对象 ID 和 Unix 毫秒时间。应用在保存成功后发布，相邻编辑可能合并。任务状态变化包括 `task_created`、`task_updated`、`task_completed`、`task_reopened`、`task_deleted` 和 `task_restored`。便签有 `note_created`、`note_updated` 和 `note_deleted`。提醒及协作变化分别为 `reminder_changed` 和 `workflow_changed`。
- 每次成功处理后记录 SSE 的 `id`。重连时带 `Last-Event-ID` 获取后续变更。按事件 ID 去重，忽略以冒号开头的心跳。历史保留最近 256 条，游标失效会收到 `reset`，请重新同步列表。没有新事件时保持长连接。
- 首次启用订阅会在数据文件中创建事件记录。之后即使 HTTP 未启动，保存时也会继续维护有限历史，方便下次恢复。导入备份关闭全部授权并重置事件历史。订阅权限变化后请重新全量同步。

```text
id: 1234567890abcdef1234567890abcdef-42
event: change
data: {"type":"task_completed","id":"1","at":1797516000000}
```

运行 `.\examples\events.ps1` 观察事件，断开后用 `.\examples\events.ps1 -LastEventId '上次成功处理的游标'` 续传。
