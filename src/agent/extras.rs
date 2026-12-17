//! Note and reminder operations. Only task IDs and the explicitly authorized
//! fields are exposed. Window geometry and editor state remain private.
use super::{Command, Guard, Reply, checked_text, digest, error, invalid, parse_id, revision};
use crate::model::{Model, Note, now, validate_note};
use litelist::reminders::local_time;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Notes {
    query: Option<String>,
    offset: Option<usize>,
    limit: Option<usize>,
}

fn note_info(note: &Note, session: &str) -> Result<Value, Value> {
    let rev = digest(&serde_json::to_vec(&(session, note.id, &note.title, &note.body)).unwrap())?;
    Ok(
        json!({"id":note.id.to_string(),"title":note.title,"length":note.body.chars().count(),"revision":rev}),
    )
}

fn page(offset: Option<usize>, limit: Option<usize>) -> Result<(usize, usize), Value> {
    let offset = offset.unwrap_or(0);
    let limit = limit.unwrap_or(20);
    if offset > 100_000 || !(1..=100).contains(&limit) {
        return Err(invalid("分页范围无效"));
    }
    Ok((offset, limit))
}
fn read(data: Value) -> Result<Reply, Value> {
    Ok(Reply::Now(json!({"success":true,"data":data})))
}

pub(super) fn notes(
    model: &Model,
    session: &str,
    args: &Notes,
    search: bool,
) -> Result<Reply, Value> {
    if search && args.query.is_none() {
        return Err(invalid("请提供搜索词"));
    }
    let (offset, limit) = page(args.offset, args.limit)?;
    let query = args
        .query
        .as_deref()
        .map(checked_text)
        .transpose()?
        .map(str::to_lowercase);
    let mut results = Vec::new();
    let mut next = None;
    for note in model
        .doc
        .notes
        .iter()
        .filter(|n| {
            query.as_ref().is_none_or(|q| {
                n.title.to_lowercase().contains(q) || n.body.to_lowercase().contains(q)
            })
        })
        .skip(offset)
    {
        if results.len() == limit {
            next = Some(offset + limit);
            break;
        }
        results.push(note_info(note, session)?);
    }
    read(json!({"notes":results,"next_offset":next}))
}

fn note_index(model: &Model, id: &str) -> Result<usize, Value> {
    let id = parse_id(id)?;
    model
        .doc
        .notes
        .iter()
        .position(|n| n.id == id)
        .ok_or_else(|| error("not_found", "找不到便签"))
}
pub(super) fn get_note(
    model: &Model,
    session: &str,
    id: &str,
    offset: Option<usize>,
    limit: Option<usize>,
) -> Result<Reply, Value> {
    let note = &model.doc.notes[note_index(model, id)?];
    let offset = offset.unwrap_or(0);
    let limit = limit.unwrap_or(50_000);
    if offset > 2_000_000 || !(1..=50_000).contains(&limit) {
        return Err(invalid("便签分页范围无效"));
    }
    let mut item = note_info(note, session)?;
    let mut chars = note.body.chars().skip(offset);
    item["body"] = json!(chars.by_ref().take(limit).collect::<String>());
    let next = chars.next().map(|_| offset + limit);
    read(json!({"note":item,"next_offset":next}))
}

fn title(text: &str) -> Result<&str, Value> {
    if text.chars().count() > 200 {
        return Err(invalid("便签标题不能超过 200 字"));
    }
    checked_text(text)
}
fn content(text: &str) -> Result<&str, Value> {
    if text.contains('\0') || text.chars().count() > 50_000 {
        return Err(invalid("便签内容单次写入上限 50000 字，不可包含 NUL"));
    }
    Ok(text)
}

pub(super) fn write_note(
    model: &mut Model,
    session: &str,
    cmd: &Command,
    guard: &Guard<'_>,
    confirm: bool,
    client: &str,
) -> Result<u64, Value> {
    use Command::*;
    let (id, expected) = match cmd {
        CreateNote { title: t, body, .. } => {
            let title = title(t)?;
            let body = content(body.as_deref().unwrap_or(""))?;
            validate_note(title, body).map_err(|e| invalid(&e))?;
            let id = model
                .doc
                .allocate_note_id()
                .map_err(|e| error("capacity", &e))?;
            let delta = (id % 6) as i32 * 24;
            model.doc.notes.push(Note {
                id,
                title: title.into(),
                body: body.into(),
                x: 120 + delta,
                y: 120 + delta,
                ..Default::default()
            });
            return Ok(id);
        }
        UpdateNote {
            id,
            expected_revision,
            ..
        }
        | AppendNote {
            id,
            expected_revision,
            ..
        } => (id, expected_revision),
        _ => unreachable!(),
    };
    let index = note_index(model, id)?;
    let n = &model.doc.notes[index];
    if guard.editing_notes.contains(&n.id) {
        return Err(error("busy", "便签正在编辑，请等待用户结束编辑"));
    }
    if expected.is_empty() || note_info(n, session)?["revision"] != *expected {
        return Err(error("revision_conflict", "便签内容已更改，请重新读取"));
    }
    let mut updated = n.clone();
    match cmd {
        UpdateNote { title: t, body, .. } => {
            if t.is_none() && body.is_none() {
                return Err(invalid("请提供标题或正文"));
            }
            if let Some(t) = t {
                updated.title = title(t)?.into();
            }
            if let Some(body) = body {
                updated.body = content(body)?.into();
            }
        }
        AppendNote { text, .. } => {
            if text.is_empty() {
                return Err(invalid("追加内容不能为空"));
            }
            updated.body.push_str(content(text)?);
        }
        _ => unreachable!(),
    }
    validate_note(&updated.title, &updated.body).map_err(|e| invalid(&e))?;
    let action = if matches!(cmd, AppendNote { .. }) {
        "追加"
    } else {
        "修改"
    };
    if confirm && !(guard.confirm)(&format!("允许 {client} {action}便签 #{id}？\n{}", n.title))
    {
        return Err(error("declined", "用户未确认或请求超时"));
    }
    let id = n.id;
    model.doc.notes[index] = updated;
    Ok(id)
}

pub(super) fn reminders(
    model: &Model,
    session: &str,
    limit: Option<usize>,
    offset: Option<usize>,
    before: Option<u64>,
) -> Result<Reply, Value> {
    let (offset, limit) = page(offset, limit)?;
    let cutoff = before.unwrap_or(253402300799999);
    if cutoff > 253402300799999 {
        return Err(invalid("截止时间超出范围"));
    }
    let mut active: Vec<_> = model
        .doc
        .tasks
        .iter()
        .filter_map(|t| {
            let r = t.reminder.as_ref()?;
            (t.deleted_at.is_none() && t.completed_at.is_none() && r.enabled && r.due_at <= cutoff)
                .then_some((t, r))
        })
        .collect();
    active.sort_unstable_by_key(|(t, r)| (r.due_at, t.id));
    let mut items = Vec::new();
    let mut next = None;
    let mut bytes = 0;
    for (t, r) in active.into_iter().skip(offset) {
        bytes += t.text.len() + r.early_note.len();
        if items.len() == limit || bytes > 256 * 1024 {
            next = Some(offset + items.len());
            break;
        }
        items.push(json!({"id":t.id.to_string(),"text":t.text,"revision":revision(t,session)?,
            "due_at":r.due_at,"early_at":r.early_at,"early_note":r.early_note,"due_sent":r.due_sent,"early_sent":r.early_sent}));
    }
    read(json!({"reminders":items,"next_offset":next}))
}

pub(super) fn today(model: &Model) -> Result<Reply, Value> {
    let at = now();
    let date = |ms| local_time(ms).map(|d| (d.wYear, d.wMonth, d.wDay));
    let day = date(at).ok_or_else(|| error("time_error", "无法读取本地时间"))?;
    let mut pending = 0;
    let mut completed = 0;
    let mut overdue = 0;
    let mut due = 0;
    for t in model.doc.tasks.iter().filter(|t| t.deleted_at.is_none()) {
        if let Some(done) = t.completed_at {
            if at.abs_diff(done) <= 172_800_000 && date(done) == Some(day) {
                completed += 1;
            }
        } else {
            pending += 1;
            if let Some(r) = t.reminder.as_ref().filter(|r| r.enabled) {
                if r.due_at < at {
                    overdue += 1;
                }
                if at.abs_diff(r.due_at) <= 172_800_000 && date(r.due_at) == Some(day) {
                    due += 1;
                }
            }
        }
    }
    read(
        json!({"date":format!("{:04}-{:02}-{:02}",day.0,day.1,day.2),
        "pending":pending,"completed_today":completed,"due_today":due,"overdue":overdue}),
    )
}
