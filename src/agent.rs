//! Both entry points dispatch here on the desktop thread. No client supplies
//! its own identity, permissions, file path or document.
use crate::model::{MAX_RECEIPTS, Model, Receipt, Task, now};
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
    pub fn startup() -> Result<[Self; 2], String> {
        let mut levels = [Self::Off; 2];
        let mut args = std::env::args_os().skip(1);
        while let Some(flag) = args.next() {
            let index = match flag.to_str() {
                Some("--cli-access") => 0,
                Some("--mcp-access") => 1,
                _ => continue,
            };
            levels[index] = match args.next().as_deref().and_then(|s| s.to_str()) {
                Some("off") => Self::Off,
                Some("read") => Self::Read,
                Some("create") => Self::Create,
                Some("write") => Self::Write,
                _ => {
                    return Err(format!(
                        "{} 参数应为 off、read、create 或 write",
                        flag.to_string_lossy()
                    ));
                }
            };
        }
        Ok(levels)
    }
}

#[derive(Default)]
pub struct Gateway {
    server: Option<ipc::Server>,
    levels: [Access; 2],
    session: String,
    pending: Vec<(Sender<Value>, Value)>,
}

impl Gateway {
    pub fn levels(&self) -> [Access; 2] {
        self.levels
    }

    pub fn configure(
        &mut self,
        dir: &Path,
        levels: [Access; 2],
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<(), String> {
        if levels == [Access::Off; 2] {
            self.server = None;
        } else if self.server.is_none() {
            self.server = Some(ipc::Server::start(dir, wake)?);
            self.session = client::request_id();
        }
        self.levels = levels;
        Ok(())
    }

    /// Limit work per window message. Defer all successful write replies until
    /// the writer has drained, including changes coalesced into a later snapshot.
    pub fn process(&mut self, model: &mut Model, busy: bool) -> bool {
        let Some(server) = &self.server else {
            return false;
        };
        let mut changed = false;
        for _ in 0..4 {
            let Some(incoming) = server.try_recv() else {
                break;
            };
            let level = match incoming.client {
                "cli" => self.levels[0],
                "mcp" => self.levels[1],
                _ => Access::Off,
            };
            let reply = if Instant::now() >= incoming.deadline {
                error("timeout", "请求已过期")
            } else {
                match dispatch(
                    model,
                    level,
                    incoming.client,
                    &self.session,
                    busy || self.pending.len() >= 16,
                    incoming.request,
                ) {
                    Ok(Reply::Saved(value)) => {
                        self.pending.push((incoming.reply, value));
                        changed = true;
                        continue;
                    }
                    Ok(Reply::Now(value)) | Err(value) => value,
                }
            };
            let _ = incoming.reply.send(reply);
        }
        changed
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
        request_id: String,
    },
    CreateTasks {
        tasks: Vec<NewTask>,
        request_id: String,
    },
    UpdateTask {
        id: String,
        text: String,
        expected_revision: String,
        request_id: String,
    },
    CompleteTask(Change),
    ReopenTask(Change),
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
    status: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
}

fn digest(bytes: &[u8]) -> Result<String, Value> {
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
        ))
        .unwrap(),
    )
}

fn describe(task: &Task, session: &str) -> Result<Value, Value> {
    Ok(json!({
        "id":task.id.to_string(), "text":task.text, "revision":revision(task,session)?,
        "status":if task.completed_at.is_some() {"completed"} else {"pending"},
        "created_at":task.created_at, "completed_at":task.completed_at,
    }))
}

fn find<'a>(model: &'a Model, id: &str) -> Result<&'a Task, Value> {
    let id = id
        .parse::<u64>()
        .ok()
        .filter(|n| *n > 0 && id == n.to_string())
        .ok_or_else(|| invalid("id 应为正十进制整数字符串"))?;
    model
        .doc
        .tasks
        .iter()
        .find(|t| t.id == id && t.deleted_at.is_none())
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
    if !matches!(status, "pending" | "completed" | "all")
        || !(1..=100).contains(&limit)
        || offset > 100_000
    {
        return Err(invalid("status、limit 或 offset 不合法"));
    }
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
            t.deleted_at.is_none()
                && (status == "all" || (status == "completed") == t.completed_at.is_some())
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

fn dispatch(
    model: &mut Model,
    access: Access,
    client: &str,
    session: &str,
    busy: bool,
    request: Value,
) -> Result<Reply, Value> {
    let denied = || {
        error(
            "permission_denied",
            "请在 LiteList 的 Agent 接口菜单中检查该入口的权限",
        )
    };
    if access == Access::Off {
        return Err(denied());
    }
    let tool = request["tool"]
        .as_str()
        .ok_or_else(|| invalid("缺少工具名称"))?;
    if !request["arguments"].as_object().is_some_and(|args| {
        args.values().all(|arg| !arg.is_null())
            && args.get("tasks").is_none_or(|tasks| {
                tasks
                    .as_array()
                    .is_some_and(|batch| batch.iter().all(Value::is_object))
            })
    }) {
        return Err(invalid("arguments 应为对象，请省略未使用的参数"));
    }
    let cmd: Command = serde_json::from_value(request.clone())
        .map_err(|_| invalid("未知操作、缺少必填参数或参数类型不合法"))?;
    let (key, required) = match &cmd {
        Command::ListTasks(page) | Command::SearchTasks(page) => {
            if matches!(cmd, Command::SearchTasks(_)) && page.query.is_none() {
                return Err(invalid("搜索需要 query"));
            }
            return list(model, session, page);
        }
        Command::GetTask { id } => {
            let task = describe(find(model, id)?, session)?;
            return Ok(Reply::Now(json!({"success":true,"data":{"task":task}})));
        }
        Command::CreateTask { request_id, .. } | Command::CreateTasks { request_id, .. } => {
            (request_id, Access::Create)
        }
        Command::UpdateTask { request_id, .. }
        | Command::CompleteTask(Change { request_id, .. })
        | Command::ReopenTask(Change { request_id, .. }) => (request_id, Access::Write),
    };
    if access < required {
        return Err(denied());
    }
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
    if busy {
        return Err(error(
            "busy",
            "请结束任务编辑或拖动，关闭提醒设置并检查保存状态后重试",
        ));
    }
    let ids = match &cmd {
        Command::CreateTask { .. } | Command::CreateTasks { .. } => {
            let lines = match &cmd {
                Command::CreateTask { text, .. } => vec![checked_text(text)?],
                Command::CreateTasks { tasks, .. } if (1..=100).contains(&tasks.len()) => tasks
                    .iter()
                    .map(|t| checked_text(&t.text))
                    .collect::<Result<Vec<_>, _>>()?,
                _ => return Err(invalid("每批需要 1 到 100 条任务")),
            };
            let first = model.doc.next_id;
            if model.add(&lines.join("\n")) == 0 {
                return Err(error("capacity", "超出任务数量或 ID 上限"));
            }
            (first..model.doc.next_id).collect()
        }
        Command::UpdateTask {
            id,
            expected_revision,
            ..
        }
        | Command::CompleteTask(Change {
            id,
            expected_revision,
            ..
        })
        | Command::ReopenTask(Change {
            id,
            expected_revision,
            ..
        }) => {
            let task = find(model, id)?;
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
            if let Command::UpdateTask { text, .. } = &cmd {
                model.edit(id, checked_text(text)?);
            } else if task.completed_at.is_some() != matches!(cmd, Command::CompleteTask(_)) {
                model.toggle(id);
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

    fn run(model: &mut Model, access: Access, tool: &str, args: Value) -> Result<Reply, Value> {
        dispatch(
            model,
            access,
            "cli",
            "session",
            false,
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
                Access::Write,
                "mcp",
                "session",
                true,
                request.clone()
            )
            .unwrap_err()["error"]["code"],
            "busy"
        );
        assert_eq!(
            dispatch(&mut model, Access::Write, "mcp", "restart", false, request).unwrap_err()["error"]
                ["code"],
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
