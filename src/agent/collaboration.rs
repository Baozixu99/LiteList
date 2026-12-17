//! Wire representation is deliberately separate from persisted ownership.
use super::{Command, Guard, Reply, describe, error, find, invalid, revision};
use crate::{
    model::{Model, Task, now},
    workflow::{self, Action},
};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Filter {
    status: Option<String>,
    assignee: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Claim {
    id: String,
    expected_revision: String,
    pub request_id: String,
    claim_token: String,
}

pub(super) fn view(t: &Task, at: u64) -> Value {
    match t.workflow.as_ref() {
        None if t.completed_at.is_some() => Value::Null,
        None => json!({"status":"available","expired":false}),
        Some(w) => json!({
            "status":w.status,"assignee":w.assignee,"progress":w.progress,
            "message":w.message,"result":w.result,"expired":w.expired(at),
            "lease_until":w.lease_until,"lease_seconds":w.lease_seconds,
        }),
    }
}
pub(super) fn list(model: &Model, session: &str, filter: &Filter) -> Result<Reply, Value> {
    let limit = filter.limit.unwrap_or(20);
    let offset = filter.offset.unwrap_or(0);
    if !(1..=100).contains(&limit) || offset > 100_000 {
        return Err(invalid("分页范围无效"));
    }
    if let Some(s) = filter.status.as_deref()
        && !matches!(
            s,
            "available"
                | "in_progress"
                | "blocked"
                | "submitted"
                | "review"
                | "changes_requested"
                | "approved"
        )
    {
        return Err(invalid("协作状态无效"));
    }
    if filter.assignee.as_deref().is_some_and(|a| {
        a.trim().is_empty() || a.chars().count() > 64 || a.contains(char::is_control)
    }) {
        return Err(invalid("领取人无效"));
    }
    let at = now();
    let mut tasks = Vec::new();
    let mut next = None;
    let mut bytes = 0;
    for t in model
        .doc
        .tasks
        .iter()
        .filter(|t| {
            if t.deleted_at.is_some() || t.completed_at.is_some() && t.workflow.is_none() {
                return false;
            }
            let w = t.workflow.as_ref();
            if let Some(who) = &filter.assignee
                && !w.is_some_and(|w| w.assignee == *who)
            {
                return false;
            }
            match filter.status.as_deref() {
                None => true,
                Some("available") => w.is_none_or(|w| w.expired(at)),
                Some(s) => w.is_some_and(|w| w.status == s && !w.expired(at)),
            }
        })
        .skip(offset)
    {
        if tasks.len() == limit {
            next = Some(offset + tasks.len());
            break;
        }
        let mut item = describe(t, session)?;
        item["workflow"] = view(t, at);
        bytes += serde_json::to_vec(&item).unwrap().len();
        if !tasks.is_empty() && bytes > 512 * 1024 {
            next = Some(offset + tasks.len());
            break;
        }
        tasks.push(item);
    }
    Ok(Reply::Now(
        json!({"success":true,"data":{"tasks":tasks,"next_offset":next}}),
    ))
}
pub(super) fn apply(
    model: &mut Model,
    session: &str,
    cmd: &Command,
    guard: &Guard<'_>,
    confirm: bool,
    client: &str,
    tool: &str,
) -> Result<u64, Value> {
    use Command::*;
    let (id, expected, key, token, action) = match cmd {
        ClaimTask {
            id,
            expected_revision,
            request_id,
            claim_token,
            assignee,
            lease_seconds,
        } => (
            id,
            expected_revision,
            request_id,
            claim_token,
            Action::Claim {
                assignee,
                token: claim_token,
                lease_seconds: lease_seconds.unwrap_or(3600),
            },
        ),
        UpdateProgress {
            id,
            expected_revision,
            request_id,
            claim_token,
            progress,
            message,
        } => (
            id,
            expected_revision,
            request_id,
            claim_token,
            Action::Progress {
                token: claim_token,
                progress: *progress,
                message: message.as_deref().unwrap_or(""),
            },
        ),
        ReportBlocker {
            id,
            expected_revision,
            request_id,
            claim_token,
            message,
        } => (
            id,
            expected_revision,
            request_id,
            claim_token,
            Action::Block {
                token: claim_token,
                message,
            },
        ),
        SubmitResult {
            id,
            expected_revision,
            request_id,
            claim_token,
            result,
        } => (
            id,
            expected_revision,
            request_id,
            claim_token,
            Action::Submit {
                token: claim_token,
                result,
            },
        ),
        RequestReview(c) => (
            &c.id,
            &c.expected_revision,
            &c.request_id,
            &c.claim_token,
            Action::RequestReview {
                token: &c.claim_token,
            },
        ),
        ReleaseTask(c) => (
            &c.id,
            &c.expected_revision,
            &c.request_id,
            &c.claim_token,
            Action::Release {
                token: &c.claim_token,
            },
        ),
        _ => unreachable!(),
    };
    workflow::validate_token(token).map_err(|e| invalid(&e))?;
    if key.contains(token) {
        return Err(invalid("请为请求和领取凭证生成不同的值"));
    }
    if let Action::Progress { message, .. }
    | Action::Block { message, .. }
    | Action::Submit {
        result: message, ..
    } = action
        && message.contains(token)
    {
        return Err(invalid("请勿在说明或结果中包含领取凭证"));
    }
    if let UpdateProgress {
        message: Some(s), ..
    } = cmd
        && s.trim().is_empty()
    {
        return Err(invalid("进度说明不可为空，请省略未填写的说明"));
    }
    if let Action::Claim {
        lease_seconds,
        assignee,
        ..
    } = action
        && (!(60..=86400).contains(&lease_seconds) || assignee.contains(token))
    {
        return Err(invalid("无效的领取时长或领取人"));
    }
    let task = find(model, id, false)?;
    if guard.reviewing == Some(task.id) {
        return Err(error("busy", "用户正在查看该任务的协作进度"));
    }
    if expected.is_empty() {
        return Err(invalid("需要 expected_revision"));
    }
    if revision(task, session)? != *expected {
        return Err(error("revision_conflict", "请重新读取任务后再操作"));
    }
    let id = task.id;
    if confirm {
        let message = format!(
            "允许 {client} 执行 {}？\n任务 #{id}  {}",
            super::action_label(tool),
            task.text.chars().take(120).collect::<String>()
        );
        if !(guard.confirm)(&message) {
            return Err(error("declined", "用户未确认或请求超时"));
        }
    }
    model
        .workflow_action(id, action, now())
        .map_err(|e| error("workflow_conflict", &e))?;
    Ok(id)
}
