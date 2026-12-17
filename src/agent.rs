//! All entry points dispatch here on the desktop thread. No client supplies
//! its own identity, permissions, file path or document.
use crate::model::{MAX_RECEIPTS, Model, Receipt, Task, now};
mod collaboration;
mod extras;
use litelist::{client, ipc};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{path::Path, sync::mpsc::Sender, time::Instant};
use windows_sys::Win32::Security::Cryptography::{BCRYPT_SHA256_ALG_HANDLE, BCryptHash};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Access {
    #[default]
    Off,
    Read,
    Create,
    Write,
}
impl Access {
    pub const LEVELS: [Self; 4] = [Self::Off, Self::Read, Self::Create, Self::Write];
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "关闭",
            Self::Read => "只读",
            Self::Create => "读取和新增",
            Self::Write => "读取、新增和修改",
        }
    }
}
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Permissions {
    pub tasks: Access,
    pub notes: Access,
    pub reminders: Access,
    pub workflow: Access,
    pub delete: bool,
    pub confirm: bool,
    pub no_edits: bool,
    pub no_status: bool,
}

impl Permissions {
    pub fn enabled(self) -> bool {
        self.tasks != Access::Off || self.notes != Access::Off
    }
    pub fn startup() -> Result<[Self; 3], String> {
        let mut levels = [Self::default(); 3];
        let mut args = std::env::args_os().skip(1);
        while let Some(flag) = args.next() {
            let Some(flag) = flag.to_str() else { continue };
            let (index, option) = if let Some(s) = flag.strip_prefix("--cli-") {
                (0, s)
            } else if let Some(s) = flag.strip_prefix("--mcp-") {
                (1, s)
            } else if let Some(s) = flag.strip_prefix("--http-") {
                if s == "port" || s == "events" {
                    continue;
                }
                (2, s)
            } else {
                continue;
            };
            let p = &mut levels[index];
            let field = match option {
                "access" => &mut p.tasks,
                "notes" => &mut p.notes,
                "reminders" => &mut p.reminders,
                "workflow" => &mut p.workflow,
                "allow-delete" => {
                    p.delete = true;
                    continue;
                }
                "confirm" => {
                    p.confirm = true;
                    continue;
                }
                "no-edits" => {
                    p.no_edits = true;
                    continue;
                }
                "no-status" => {
                    p.no_status = true;
                    continue;
                }
                _ => return Err(format!("未知权限参数 {flag}")),
            };
            *field = match args.next().as_deref().and_then(|s| s.to_str()) {
                Some("off") => Access::Off,
                Some("read") => Access::Read,
                Some("create") if matches!(option, "access" | "notes") => Access::Create,
                Some("write") => Access::Write,
                _ => return Err(format!("{flag} 权限参数无效")),
            };
        }
        Ok(levels)
    }
}
pub struct Guard<'a> {
    pub reviewing: Option<u64>,
    pub busy: bool,
    pub editing_notes: &'a [u64],
    pub confirm: &'a dyn Fn(&str) -> bool,
}
#[derive(Default)]
pub struct Gateway {
    server: Option<ipc::Server>,
    http: Option<crate::http::Server>,
    pub events: crate::events::Feed,
    levels: [Permissions; 2],
    session: String,
    pending: Vec<(Sender<Value>, Value)>,
}

impl Gateway {
    pub fn http_port(&self) -> Option<u16> {
        self.http.as_ref().map(|h| h.port)
    }
    pub fn disable_http(&mut self) {
        self.http = None;
        if self.server.is_none() {
            self.session.clear();
        }
    }
    pub fn start_http(
        &mut self,
        endpoint: crate::http::Endpoint,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<(), String> {
        self.http = Some(crate::http::Server::start(
            endpoint,
            self.events.clone(),
            wake,
        )?);
        if self.session.is_empty() {
            self.session = client::request_id();
        }
        Ok(())
    }
    pub fn enabled(&self) -> bool {
        self.http.is_some() || self.server.is_some()
    }
    pub fn levels(&self) -> [Permissions; 2] {
        self.levels
    }

    pub fn configure(
        &mut self,
        dir: &Path,
        levels: [Permissions; 2],
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<(), String> {
        if !levels.iter().any(|p| p.enabled()) {
            self.server = None;
            if self.http.is_none() {
                self.session.clear();
            }
        } else if self.server.is_none() {
            self.server = Some(ipc::Server::start(dir, wake)?);
            if self.session.is_empty() {
                self.session = client::request_id();
            }
        }
        self.levels = levels;
        Ok(())
    }

    /// Limit work per window message. Defer all successful write replies until
    /// the writer has drained, including changes coalesced into a later snapshot.
    pub fn process(&mut self, model: &mut Model, guard: Guard<'_>) -> Option<Vec<u64>> {
        let mut write = false;
        let mut changed = Vec::new();
        for i in 0..4 {
            let pipe = || self.server.as_ref()?.try_recv();
            let http = || self.http.as_ref()?.try_recv();
            let next = if i % 2 == 0 {
                pipe().or_else(http)
            } else {
                http().or_else(pipe)
            };
            let Some(incoming) = next else {
                break;
            };
            let level = match incoming.client {
                "cli" => self.levels[0],
                "mcp" => self.levels[1],
                "http" => self
                    .http
                    .as_ref()
                    .map(|s| s.permissions)
                    .unwrap_or_default(),
                _ => Permissions::default(),
            };
            let reply = if Instant::now() >= incoming.deadline {
                error("timeout", "请求已过期")
            } else {
                match dispatch(
                    model,
                    level,
                    incoming.client,
                    &self.session,
                    Guard {
                        reviewing: guard.reviewing,
                        busy: guard.busy || self.pending.len() >= 16,
                        editing_notes: guard.editing_notes,
                        confirm: &|message| {
                            (guard.confirm)(message) && Instant::now() < incoming.deadline
                        },
                    },
                    incoming.request,
                ) {
                    Ok(Reply::Saved(value)) => {
                        if value["replayed"] == false
                            && let Some(r) = model.doc.agent_receipts.back()
                            && r.tool.ends_with("_note")
                        {
                            changed.push(r.ids[0]);
                        }
                        write = true;
                        self.pending.push((incoming.reply, value));
                        continue;
                    }
                    Ok(Reply::Now(value)) | Err(value) => value,
                }
            };
            let _ = incoming.reply.send(reply);
        }
        write.then_some(changed)
    }

    pub fn saved(&mut self, success: bool) {
        for (reply, value) in self.pending.drain(..) {
            let _ = reply.send(if success {
                value
            } else {
                error(
                    "save_failed",
                    "更改仍在内存中，未确认保存。请检查桌面程序并用原 request_id 重试",
                )
            });
        }
    }
}

#[derive(Debug)]
enum Reply {
    Now(Value),
    Saved(Value),
}

fn error(code: &str, message: &str) -> Value {
    json!({"success":false,"error":{"code":code,"message":message}})
}
fn invalid(message: &str) -> Value {
    error("invalid_arguments", message)
}

#[derive(Deserialize)]
#[serde(
    tag = "tool",
    content = "arguments",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum Command {
    ListTasks(Page),
    SearchTasks(Page),
    GetTask {
        id: String,
    },
    CreateTask {
        text: String,
        priority: Option<String>,
        tags: Option<Vec<String>>,
        request_id: String,
    },
    CreateTasks {
        tasks: Vec<NewTask>,
        priority: Option<String>,
        tags: Option<Vec<String>>,
        request_id: String,
    },
    UpdateTask {
        id: String,
        text: Option<String>,
        priority: Option<String>,
        tags: Option<Vec<String>>,
        expected_revision: String,
        request_id: String,
    },
    CompleteTask(Change),
    ReopenTask(Change),
    DeleteTask(Change),
    RestoreTask(Change),
    ListNotes(extras::Notes),
    SearchNotes(extras::Notes),
    GetNote {
        id: String,
        offset: Option<usize>,
        limit: Option<usize>,
    },
    CreateNote {
        title: String,
        body: Option<String>,
        request_id: String,
    },
    UpdateNote {
        id: String,
        title: Option<String>,
        body: Option<String>,
        expected_revision: String,
        request_id: String,
    },
    AppendNote {
        id: String,
        text: String,
        expected_revision: String,
        request_id: String,
    },
    SetReminder {
        id: String,
        due_at: u64,
        early_at: Option<u64>,
        early_note: Option<String>,
        expected_revision: String,
        request_id: String,
    },
    CancelReminder(Change),
    ListReminders {
        limit: Option<usize>,
        offset: Option<usize>,
        before: Option<u64>,
    },
    GetTodaySummary {},
    ListAgentTasks(collaboration::Filter),
    ClaimTask {
        id: String,
        expected_revision: String,
        request_id: String,
        claim_token: String,
        assignee: String,
        lease_seconds: Option<u64>,
    },
    UpdateProgress {
        id: String,
        expected_revision: String,
        request_id: String,
        claim_token: String,
        progress: u8,
        message: Option<String>,
    },
    ReportBlocker {
        id: String,
        expected_revision: String,
        request_id: String,
        claim_token: String,
        message: String,
    },
    SubmitResult {
        id: String,
        expected_revision: String,
        request_id: String,
        claim_token: String,
        result: String,
    },
    RequestReview(collaboration::Claim),
    ReleaseTask(collaboration::Claim),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    id: String,
    expected_revision: String,
    request_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewTask {
    text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Page {
    query: Option<String>,
    tag: Option<String>,
    priority: Option<String>,
    status: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
}

pub(crate) fn digest(bytes: &[u8]) -> Result<String, Value> {
    let mut hash = [0u8; 32];
    // SAFETY: SHA-256 accepts a 32-byte result and an unkeyed input. Both
    // buffers stay live for this synchronous Windows 10+ call.
    let status = unsafe {
        BCryptHash(
            BCRYPT_SHA256_ALG_HANDLE,
            std::ptr::null(),
            0,
            bytes.as_ptr(),
            bytes.len() as u32,
            hash.as_mut_ptr(),
            32,
        )
    };
    if status != 0 {
        return Err(error("internal_error", "无法计算请求摘要"));
    }
    use std::fmt::Write;
    let mut result = String::with_capacity(64);
    for b in hash {
        write!(result, "{b:02x}").unwrap();
    }
    Ok(result)
}

// A content precondition scoped to one open document. A backup import or
// restart must invalidate old edits even if the new document reuses IDs.
fn revision(task: &Task, session: &str) -> Result<String, Value> {
    digest(
        &serde_json::to_vec(&(
            session,
            task.id,
            task.created_at,
            &task.text,
            task.completed_at,
            task.deleted_at,
            &task.tags,
            &task.priority,
            &task.reminder,
            &task.workflow,
        ))
        .unwrap(),
    )
}

fn describe(task: &Task, session: &str) -> Result<Value, Value> {
    Ok(json!({
        "id":task.id.to_string(), "text":task.text, "revision":revision(task,session)?,
        "status":if task.deleted_at.is_some() {"deleted"} else if task.completed_at.is_some() {"completed"} else {"pending"},
        "priority":task.priority,"tags":task.tags,"source":task.source,
        "created_at":task.created_at, "completed_at":task.completed_at,
    }))
}

fn parse_id(id: &str) -> Result<u64, Value> {
    id.parse::<u64>()
        .ok()
        .filter(|n| *n > 0 && id == n.to_string())
        .ok_or_else(|| invalid("id 应为正十进制整数字符串"))
}
fn find<'a>(model: &'a Model, id: &str, deleted: bool) -> Result<&'a Task, Value> {
    let id = parse_id(id)?;
    model
        .doc
        .tasks
        .iter()
        .find(|t| t.id == id && t.deleted_at.is_some() == deleted)
        .ok_or_else(|| error("not_found", "未找到该任务"))
}

fn checked_text(text: &str) -> Result<&str, Value> {
    if text.trim().is_empty() || text.contains(['\r', '\n', '\0']) || text.chars().count() > 10_000
    {
        Err(invalid("需要 1 到 10000 个字符的非空单行文本"))
    } else {
        Ok(text.trim())
    }
}

fn list(model: &Model, session: &str, page: &Page) -> Result<Reply, Value> {
    let status = page.status.as_deref().unwrap_or("pending");
    let limit = page.limit.unwrap_or(20);
    let offset = page.offset.unwrap_or(0);
    if !matches!(status, "pending" | "completed" | "all" | "deleted")
        || !(1..=100).contains(&limit)
        || offset > 100_000
    {
        return Err(invalid("status、limit 或 offset 不合法"));
    }
    crate::model::validate_meta(
        page.tag.as_slice(),
        page.priority.as_deref().unwrap_or("normal"),
    )
    .map_err(|e| invalid(&e))?;
    let query = page
        .query
        .as_deref()
        .map(checked_text)
        .transpose()?
        .map(str::to_lowercase);
    let mut tasks = Vec::new();
    let mut next = None;
    let mut size = 0;
    for task in model
        .doc
        .tasks
        .iter()
        .filter(|t| {
            t.deleted_at.is_some() == (status == "deleted")
                && (matches!(status, "all" | "deleted")
                    || (status == "completed") == t.completed_at.is_some())
                && crate::render::matches_filters(t, page.tag.as_deref(), page.priority.as_deref())
                && query
                    .as_ref()
                    .is_none_or(|q| t.text.to_lowercase().contains(q))
        })
        .skip(offset)
    {
        // Bound the JSON response even for large imported tasks and escaping.
        size += task.text.len();
        if tasks.len() == limit || size > 256 * 1024 {
            next = Some(offset + tasks.len());
            break;
        }
        tasks.push(describe(task, session)?);
    }
    Ok(Reply::Now(
        json!({"success":true, "data":{"tasks":tasks, "next_offset":next}}),
    ))
}

fn saved(receipt: &Receipt, replayed: bool) -> Reply {
    let ids: Vec<_> = receipt.ids.iter().map(u64::to_string).collect();
    Reply::Saved(json!({"success":true,"data":{"ids":ids},"state":"saved",
        "request_id":receipt.request_id,"replayed":replayed}))
}

pub fn action_label(tool: &str) -> &'static str {
    match tool {
        "create_task" | "create_tasks" => "新增任务",
        "update_task" => "修改任务",
        "complete_task" => "完成任务",
        "reopen_task" => "重新打开任务",
        "delete_task" => "软删除任务",
        "restore_task" => "恢复已删除任务",
        "set_reminder" => "设置提醒",
        "cancel_reminder" => "取消提醒",
        "create_note" => "创建便签",
        "update_note" => "修改便签",
        "append_note" => "追加便签",
        "claim_task" => "领取任务",
        "update_progress" => "更新进度",
        "report_blocker" => "报告阻塞",
        "submit_result" => "提交结果",
        "request_review" => "申请审核",
        "release_task" => "释放任务",
        _ => "写入",
    }
}

fn dispatch(
    model: &mut Model,
    permissions: Permissions,
    client: &str,
    session: &str,
    guard: Guard<'_>,
    request: Value,
) -> Result<Reply, Value> {
    let denied = || {
        error(
            "permission_denied",
            "请在 LiteList 的 Agent 接口菜单中检查该入口及功能权限",
        )
    };
    if !permissions.enabled() {
        return Err(denied());
    }
    let tool = request["tool"]
        .as_str()
        .ok_or_else(|| invalid("缺少工具名称"))?;
    request["arguments"]
        .as_object()
        .filter(|args| {
            args.values().all(|arg| !arg.is_null())
                && args.get("tasks").is_none_or(|tasks| {
                    tasks
                        .as_array()
                        .is_some_and(|batch| batch.iter().all(Value::is_object))
                })
        })
        .ok_or_else(|| invalid("arguments 应为对象，请省略未使用的参数"))?;
    let cmd: Command = serde_json::from_value(request.clone())
        .map_err(|_| invalid("未知操作、缺少必填参数或参数类型不合法"))?;
    let access = permissions.tasks;
    let notes = permissions.notes;
    let reminders = permissions.reminders;
    use Command::*;
    let allowed = match &cmd {
        ListAgentTasks(_) => access >= Access::Read && permissions.workflow >= Access::Read,
        ClaimTask { .. }
        | UpdateProgress { .. }
        | ReportBlocker { .. }
        | SubmitResult { .. }
        | RequestReview(_)
        | ReleaseTask(_) => access >= Access::Read && permissions.workflow >= Access::Write,
        ListNotes(_) | SearchNotes(_) | GetNote { .. } => notes >= Access::Read,
        CreateNote { .. } => notes >= Access::Create,
        UpdateNote { .. } | AppendNote { .. } => notes >= Access::Write,
        ListReminders { .. } | GetTodaySummary {} => {
            access >= Access::Read && reminders >= Access::Read
        }
        SetReminder { .. } | CancelReminder(_) => {
            access >= Access::Read && reminders >= Access::Write
        }
        ListTasks(page) | SearchTasks(page) => {
            access >= Access::Read
                && (page.status.as_deref() != Some("deleted") || permissions.delete)
        }
        GetTask { .. } => access >= Access::Read,
        CreateTask { .. } | CreateTasks { .. } => access >= Access::Create,
        UpdateTask { .. } => access >= Access::Write && !permissions.no_edits,
        CompleteTask(_) | ReopenTask(_) => access >= Access::Write && !permissions.no_status,
        DeleteTask(_) | RestoreTask(_) => access >= Access::Write && permissions.delete,
    };
    if !allowed {
        return Err(denied());
    }
    let key = match &cmd {
        ListAgentTasks(filter) => return collaboration::list(model, session, filter),
        ClaimTask { request_id, .. }
        | UpdateProgress { request_id, .. }
        | ReportBlocker { request_id, .. }
        | SubmitResult { request_id, .. } => request_id,
        RequestReview(c) | ReleaseTask(c) => &c.request_id,
        ListTasks(page) | SearchTasks(page) => {
            if matches!(cmd, SearchTasks(_)) && page.query.is_none() {
                return Err(invalid("搜索需要 query"));
            }
            return list(model, session, page);
        }
        GetTask { id } => {
            let t = find(model, id, false)?;
            let mut task = describe(t, session)?;
            if permissions.workflow >= Access::Read {
                task["workflow"] = collaboration::view(t, now());
            }
            if reminders >= Access::Read {
                task["reminder"] = json!(t.reminder);
            }
            return Ok(Reply::Now(json!({"success":true,"data":{"task":task}})));
        }
        ListNotes(page) | SearchNotes(page) => {
            return extras::notes(model, session, page, matches!(cmd, SearchNotes(_)));
        }
        GetNote { id, offset, limit } => {
            return extras::get_note(model, session, id, *offset, *limit);
        }
        ListReminders {
            limit,
            offset,
            before,
        } => return extras::reminders(model, session, *limit, *offset, *before),
        GetTodaySummary {} => return extras::today(model),
        CreateTask { request_id, .. }
        | CreateTasks { request_id, .. }
        | UpdateTask { request_id, .. }
        | CreateNote { request_id, .. }
        | UpdateNote { request_id, .. }
        | AppendNote { request_id, .. }
        | SetReminder { request_id, .. } => request_id,
        CompleteTask(c) | ReopenTask(c) | DeleteTask(c) | RestoreTask(c) | CancelReminder(c) => {
            &c.request_id
        }
    };
    if key.is_empty()
        || key.len() > 96
        || !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
    {
        return Err(invalid("request_id 应为 1 到 96 个英文字符、数字或 -_.:"));
    }
    let fingerprint = digest(&serde_json::to_vec(&request).unwrap())?;
    if let Some(receipt) = model
        .doc
        .agent_receipts
        .iter()
        .find(|r| r.request_id == *key)
    {
        return if receipt.fingerprint == fingerprint {
            Ok(saved(receipt, true))
        } else {
            Err(error(
                "request_conflict",
                "该 request_id 已用于不同的操作或参数",
            ))
        };
    }
    if guard.busy {
        return Err(error(
            "busy",
            "请结束任务编辑或拖动，关闭提醒设置并检查保存状态后重试",
        ));
    }
    let ids = match &cmd {
        ClaimTask { .. }
        | UpdateProgress { .. }
        | ReportBlocker { .. }
        | SubmitResult { .. }
        | RequestReview(_)
        | ReleaseTask(_) => vec![collaboration::apply(
            model,
            session,
            &cmd,
            &guard,
            permissions.confirm,
            client,
            tool,
        )?],
        CreateTask { priority, tags, .. } | CreateTasks { priority, tags, .. } => {
            let lines = match &cmd {
                CreateTask { text, .. } => vec![checked_text(text)?],
                CreateTasks { tasks, .. } if (1..=100).contains(&tasks.len()) => tasks
                    .iter()
                    .map(|t| checked_text(&t.text))
                    .collect::<Result<Vec<_>, _>>()?,
                _ => return Err(invalid("每批需要 1 到 100 条任务")),
            };
            let priority = priority.as_deref().unwrap_or("normal");
            let tags = tags.as_deref().unwrap_or(&[]);
            crate::model::validate_meta(tags, priority).map_err(|e| invalid(&e))?;
            let first = model.doc.next_id;
            model
                .add_with_meta(&lines.join("\n"), tags, priority, client)
                .map_err(|e| error("capacity", &e))?;
            (first..model.doc.next_id).collect()
        }
        CreateNote { .. } | UpdateNote { .. } | AppendNote { .. } => vec![extras::write_note(
            model,
            session,
            &cmd,
            &guard,
            permissions.confirm,
            client,
        )?],
        UpdateTask {
            id,
            expected_revision,
            ..
        }
        | SetReminder {
            id,
            expected_revision,
            ..
        }
        | CompleteTask(Change {
            id,
            expected_revision,
            ..
        })
        | ReopenTask(Change {
            id,
            expected_revision,
            ..
        })
        | DeleteTask(Change {
            id,
            expected_revision,
            ..
        })
        | RestoreTask(Change {
            id,
            expected_revision,
            ..
        })
        | CancelReminder(Change {
            id,
            expected_revision,
            ..
        }) => {
            let task = find(model, id, matches!(cmd, RestoreTask(_)))?;
            if task.workflow.is_some() && !matches!(cmd, SetReminder { .. } | CancelReminder(_)) {
                return Err(error(
                    "workflow_locked",
                    "协作任务请使用协作接口。验收和重新打开已验收任务仅限桌面端",
                ));
            }
            if expected_revision.is_empty() {
                return Err(invalid("需要 expected_revision"));
            }
            if revision(task, session)? != *expected_revision {
                return Err(error(
                    "revision_conflict",
                    "任务版本已变更，请重新读取并确认内容",
                ));
            }
            let id = task.id;
            if permissions.confirm {
                let message = format!(
                    "允许 {client} 执行 {}？\n任务 #{id}  {}",
                    action_label(tool),
                    task.text.chars().take(120).collect::<String>()
                );
                if !(guard.confirm)(&message) {
                    return Err(error("declined", "用户未确认或请求超时"));
                }
            }
            match &cmd {
                UpdateTask {
                    text,
                    tags,
                    priority,
                    ..
                } => {
                    if text.is_none() && tags.is_none() && priority.is_none() {
                        return Err(invalid("请提供文本、标签或优先级"));
                    }
                    model
                        .edit_meta(
                            id,
                            text.as_deref().map(checked_text).transpose()?,
                            tags.as_deref(),
                            priority.as_deref(),
                        )
                        .map_err(|e| invalid(&e))?;
                }
                DeleteTask(_) => model.delete(id),
                RestoreTask(_) => {
                    model.restore(id);
                }
                SetReminder {
                    due_at,
                    early_at,
                    early_note,
                    ..
                } => {
                    if task.completed_at.is_some() {
                        return Err(invalid("请先重新打开任务"));
                    }
                    let reminder = crate::reminders::configured_ms(
                        true,
                        *due_at,
                        *early_at,
                        early_note.as_deref().unwrap_or(""),
                        task.reminder.as_ref(),
                    )
                    .map_err(|e| invalid(&e))?;
                    model
                        .set_reminder(id, Some(reminder))
                        .map_err(|e| invalid(&e))?;
                }
                CancelReminder(_) => {
                    model.set_reminder(id, None).map_err(|e| invalid(&e))?;
                }
                _ => {
                    if task.completed_at.is_some() != matches!(cmd, CompleteTask(_)) {
                        model.toggle(id);
                    }
                }
            }
            vec![id]
        }
        _ => unreachable!("read operations already returned"),
    };
    let receipt = Receipt {
        request_id: key.clone(),
        fingerprint,
        ids,
        client: client.into(),
        tool: tool.into(),
        at: now(),
    };
    let reply = saved(&receipt, false);
    if model.doc.agent_receipts.len() >= MAX_RECEIPTS {
        model.doc.agent_receipts.pop_front();
    }
    model.doc.agent_receipts.push_back(receipt);
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Document, Note};

    fn guard(busy: bool) -> Guard<'static> {
        Guard {
            reviewing: None,
            busy,
            editing_notes: &[],
            confirm: &|_| false,
        }
    }
    fn tasks(access: Access) -> Permissions {
        Permissions {
            tasks: access,
            ..Default::default()
        }
    }
    fn run(model: &mut Model, access: Access, tool: &str, args: Value) -> Result<Reply, Value> {
        dispatch(
            model,
            tasks(access),
            "cli",
            "session",
            guard(false),
            json!({"tool":tool,"arguments":args}),
        )
    }
    fn read(model: &mut Model, tool: &str, args: Value) -> Value {
        let Reply::Now(value) = run(model, Access::Read, tool, args).unwrap() else {
            panic!("read requested a save")
        };
        value["data"].clone()
    }

    #[test]
    fn workflow_is_opt_in_and_the_desktop_alone_can_approve() {
        use crate::workflow::Action;
        let mut model = Model::new(Document::default());
        model.add("检查发行版");
        let token = "abcdefghijklmnopqrstuv0123456789";
        let auth = Permissions {
            workflow: Access::Write,
            delete: true,
            ..tasks(Access::Write)
        };
        let rev = revision(&model.doc.tasks[0], "session").unwrap();
        let claim = json!({"tool":"claim_task","arguments":{"id":"1","claim_token":token,"assignee":"qa","expected_revision":rev,"request_id":"claim"}});
        assert_eq!(
            dispatch(
                &mut model,
                tasks(Access::Write),
                "mcp",
                "session",
                guard(false),
                claim.clone()
            )
            .unwrap_err()["error"]["code"],
            "permission_denied"
        );
        dispatch(&mut model, auth, "mcp", "session", guard(false), claim).unwrap();
        assert!(
            read(&mut model, "get_task", json!({"id":"1"}))["task"]
                .get("workflow")
                .is_none()
        );
        let rev = revision(&model.doc.tasks[0], "session").unwrap();
        let submit = json!({"tool":"submit_result","arguments":{"id":"1","claim_token":token,"result":"测试通过","expected_revision":rev,"request_id":"submit"}});
        let view = Guard {
            reviewing: Some(1),
            ..guard(false)
        };
        assert_eq!(
            dispatch(&mut model, auth, "mcp", "session", view, submit.clone()).unwrap_err()["error"]
                ["code"],
            "busy"
        );
        let mut accidental = submit.clone();
        accidental["arguments"]["result"] = json!(format!("log {token}"));
        assert_eq!(
            dispatch(&mut model, auth, "mcp", "session", guard(false), accidental).unwrap_err()["error"]
                ["code"],
            "invalid_arguments"
        );
        dispatch(&mut model, auth, "mcp", "session", guard(false), submit).unwrap();
        model
            .workflow_action(1, Action::RequestReview { token }, now())
            .unwrap();
        for tool in [
            "complete_task",
            "delete_task",
            "reopen_task",
            "approve_task",
            "reject_task",
        ] {
            let op = json!({"tool":tool,"arguments":{"id":"1","expected_revision":revision(&model.doc.tasks[0],"session").unwrap(),"request_id":tool}});
            assert!(dispatch(&mut model, auth, "mcp", "session", guard(false), op).is_err());
            assert_eq!(model.doc.pending(), 1);
        }
        model.workflow_action(1, Action::Approve, now()).unwrap();
        let op = json!({"tool":"reopen_task","arguments":{"id":"1","expected_revision":revision(&model.doc.tasks[0],"session").unwrap(),"request_id":"undo-approval"}});
        assert_eq!(
            dispatch(&mut model, auth, "mcp", "session", guard(false), op).unwrap_err()["error"]["code"],
            "workflow_locked"
        );
        assert_eq!(model.doc.pending(), 0);
    }

    #[test]
    fn editing_or_declining_keeps_the_note_and_receipts_intact() {
        let mut model = Model::new(Document::default());
        model.doc.notes.push(Note {
            id: 1,
            body: "原文".into(),
            ..Default::default()
        });
        let permissions = Permissions {
            notes: Access::Write,
            confirm: true,
            ..Default::default()
        };
        let Reply::Now(v) = extras::get_note(&model, "session", "1", None, None).unwrap() else {
            panic!()
        };
        let args = json!({"tool":"append_note","arguments":{"id":"1","expected_revision":v["data"]["note"]["revision"],"text":"追加","request_id":"note-change"}});
        for (editing, code) in [(&[1u64][..], "busy"), (&[][..], "declined")] {
            let err = dispatch(
                &mut model,
                permissions,
                "mcp",
                "session",
                Guard {
                    editing_notes: editing,
                    ..guard(false)
                },
                args.clone(),
            )
            .unwrap_err();
            assert_eq!(err["error"]["code"], code);
            assert!(model.doc.agent_receipts.is_empty());
            assert_eq!(model.doc.notes[0].body, "原文");
        }
        dispatch(
            &mut model,
            permissions,
            "mcp",
            "session",
            Guard {
                confirm: &|_| true,
                ..guard(false)
            },
            args,
        )
        .unwrap();
        assert_eq!(model.doc.notes[0].body, "原文追加");
        assert_eq!(model.doc.agent_receipts.len(), 1);
    }
    #[test]
    fn access_is_checked_before_replay_and_only_tasks_are_visible() {
        let mut model = Model::new(Document::default());
        model.doc.settings.draft = "secret".into();
        model.doc.notes.push(Note {
            body: "secret".into(),
            ..Default::default()
        });
        model.add("secret\n任务 Alpha\n任务 Beta\n已完成");
        model.delete(1);
        model.toggle(4);
        assert_eq!(
            run(&mut model, Access::Off, "list_tasks", json!({})).unwrap_err()["error"]["code"],
            "permission_denied"
        );
        let page = read(&mut model, "list_tasks", json!({"limit":1}));
        assert_eq!(page["tasks"][0]["id"], "2");
        assert_eq!(page["next_offset"], 1);
        let page = read(&mut model, "list_tasks", json!({"offset":1}));
        assert_eq!(page["tasks"][0]["id"], "3");
        assert!(page["next_offset"].is_null());
        let page = read(&mut model, "search_tasks", json!({"query":"BETA"}));
        assert_eq!(page["tasks"][0]["id"], "3");
        let all = read(&mut model, "list_tasks", json!({"status":"all"}));
        assert_eq!(all["tasks"].as_array().unwrap().len(), 3);
        assert!(!all.to_string().contains("secret"));
        assert_eq!(
            run(&mut model, Access::Read, "get_task", json!({"id":"1"})).unwrap_err()["error"]["code"],
            "not_found"
        );
        let args = json!({"text":"添加","request_id":"op1"});
        run(&mut model, Access::Create, "create_task", args.clone()).unwrap();
        assert_eq!(
            run(&mut model, Access::Read, "create_task", args).unwrap_err()["error"]["code"],
            "permission_denied"
        );
        assert_eq!(
            run(
                &mut model,
                Access::Create,
                "complete_task",
                json!({"id":"2","expected_revision":"unused","request_id":"x"})
            )
            .unwrap_err()["error"]["code"],
            "permission_denied"
        );
    }

    #[test]
    fn reject_invalid_batches_and_undo_as_one_without_replaying_writes() {
        let mut model = Model::new(Document::default());
        for args in [
            json!({"request_id":"ok","tasks":[]}),
            json!({"request_id":"bad key","tasks":[{"text":"abc"}]}),
            json!({"request_id":"ok","tasks":[{"text":"one"},{"text":"  "}]}),
            json!({"request_id":"ok","tasks":[{"text":"one\ntwo"}]}),
            json!({"request_id":"ok","tasks":[{"text":"x","id":"3"}]}),
            json!({"request_id":"ok","tasks":vec![json!({"text":"x"});101]}),
        ] {
            assert!(run(&mut model, Access::Write, "create_tasks", args).is_err());
            assert_eq!(model.doc, Document::default());
            assert!(!model.undo());
        }
        let args = json!({"request_id":"batch","tasks":[{"text":"甲"},{"text":"乙"}]});
        let Reply::Saved(first) =
            run(&mut model, Access::Write, "create_tasks", args.clone()).unwrap()
        else {
            panic!()
        };
        assert_eq!(first["data"]["ids"], json!(["1", "2"]));
        assert_eq!(first["replayed"], false);
        assert!(model.undo());
        let Reply::Saved(second) = run(&mut model, Access::Write, "create_tasks", args).unwrap()
        else {
            panic!()
        };
        assert_eq!(second["replayed"], true);
        assert!(model.doc.tasks.is_empty());
        assert_eq!(
            run(
                &mut model,
                Access::Write,
                "create_task",
                json!({"request_id":"batch","text":"new"})
            )
            .unwrap_err()["error"]["code"],
            "request_conflict"
        );
    }

    #[test]
    fn revision_prevents_overwrite_and_dispatch_is_strict() {
        let mut model = Model::new(Document::default());
        model.add("初版");
        let task = read(&mut model, "get_task", json!({"id":"1"}))["task"].clone();
        let args = json!({"request_id":"edit","id":"1","expected_revision":task["revision"],"text":"修改"});
        let request = json!({"tool":"update_task","arguments":args});
        assert_eq!(
            dispatch(
                &mut model,
                tasks(Access::Write),
                "mcp",
                "session",
                guard(true),
                request.clone()
            )
            .unwrap_err()["error"]["code"],
            "busy"
        );
        assert_eq!(
            dispatch(
                &mut model,
                tasks(Access::Write),
                "mcp",
                "restart",
                guard(false),
                request
            )
            .unwrap_err()["error"]["code"],
            "revision_conflict"
        );
        model.edit(1, "用户修改");
        assert_eq!(
            run(&mut model, Access::Write, "update_task", args).unwrap_err()["error"]["code"],
            "revision_conflict"
        );
        assert_eq!(model.doc.tasks[0].text, "用户修改");
        assert!(model.doc.agent_receipts.is_empty());
        for (tool, args) in [
            ("get_task", json!({"id":"1","include_notes":true})),
            ("list_tasks", json!({"limit":0})),
            ("list_tasks", json!({"offset":null})),
            (
                "create_tasks",
                json!({"request_id":"op1","tasks":[["text"]]}),
            ),
            ("list_tasks", json!({"status":"deleted"})),
            ("search_tasks", json!({})),
            (
                "create_task",
                json!({"request_id":"x","text":"abc","permission":"write"}),
            ),
            ("delete_task", json!({"id":"1"})),
        ] {
            assert!(run(&mut model, Access::Write, tool, args).is_err());
        }
    }

    #[test]
    fn failed_save_never_reports_persistence() {
        let mut gateway = Gateway::default();
        let (tx, rx) = std::sync::mpsc::channel();
        gateway
            .pending
            .push((tx, json!({"success":true,"state":"saved"})));
        assert!(rx.try_recv().is_err());
        gateway.saved(false);
        assert_eq!(rx.recv().unwrap()["error"]["code"], "save_failed");
        assert!(gateway.pending.is_empty());
    }

    #[test]
    fn bounded_history_survives_reload_but_does_not_duplicate_text() {
        let mut model = Model::new(Document::default());
        for i in 0..=MAX_RECEIPTS {
            run(
                &mut model,
                Access::Create,
                "create_task",
                json!({"text":"正文只存一份","request_id":format!("operation-{i}")}),
            )
            .unwrap();
        }
        let mut doc: Document =
            serde_json::from_value(serde_json::to_value(model.doc).unwrap()).unwrap();
        doc.validate().unwrap();
        assert_eq!(doc.agent_receipts.len(), MAX_RECEIPTS);
        assert_eq!(doc.agent_receipts[0].request_id, "operation-1");
        assert!(
            !serde_json::to_string(&doc.agent_receipts)
                .unwrap()
                .contains("正文")
        );
        let mut restored = Model::new(doc);
        let Reply::Saved(reply) = run(
            &mut restored,
            Access::Create,
            "create_task",
            json!({"text":"正文只存一份","request_id":"operation-1"}),
        )
        .unwrap() else {
            panic!()
        };
        assert_eq!(reply["replayed"], true);
        assert_eq!(reply["data"]["ids"], json!(["2"]));
    }
}
