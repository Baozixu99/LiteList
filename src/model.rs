//! Safe, platform-independent task model. Deleted items remain recoverable.
use crate::workflow::{self, Workflow};
use serde::{Deserialize, Serialize};
use std::collections::{HashSet, VecDeque};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_TASKS: usize = 100_000;
const MAX_TEXT_BYTES: usize = 100_000;
const MAX_NOTIFICATIONS: usize = 100_000;
const MAX_NOTES: usize = 200;
const MAX_HISTORY: usize = 30;
pub const MAX_RECEIPTS: usize = 128;
pub const SCHEMA_VERSION: u32 = 5;

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Task {
    pub id: u64,
    pub text: String,
    // Keep legacy lists near the file size limit compact on migration.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default = "normal_priority", skip_serializing_if = "is_normal")]
    pub priority: String,
    #[serde(default = "user_source", skip_serializing_if = "is_user")]
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<Workflow>,
    pub created_at: u64,
    pub completed_at: Option<u64>,
    pub deleted_at: Option<u64>,
    #[serde(default)]
    pub reminder: Option<crate::reminders::Reminder>,
    /// Old releases inferred reminders from text. Only explicit settings survive migration.
    #[serde(default)]
    pub reminder_configured: bool,
    #[serde(default)]
    pub schedule_checked: bool,
}

fn normal_priority() -> String {
    "normal".into()
}
fn is_normal(priority: &str) -> bool {
    priority == "normal"
}
fn user_source() -> String {
    "user".into()
}
fn is_user(source: &str) -> bool {
    source == "user"
}
fn validate_source(source: &str) -> Result<(), String> {
    match source {
        "user" | "cli" | "mcp" | "http" => Ok(()),
        _ => Err("任务来源无效".into()),
    }
}
pub fn validate_meta(tags: &[String], priority: &str) -> Result<(), String> {
    if !matches!(priority, "high" | "normal" | "low") {
        return Err("优先级应为 high、normal 或 low".into());
    }
    if tags.len() > 12 {
        return Err("每条任务最多可设置 12 个标签".into());
    }
    let mut seen = HashSet::with_capacity(tags.len());
    for tag in tags {
        if tag.is_empty()
            || tag.trim() != tag
            || tag.chars().count() > 32
            || tag.contains([',', '，'])
            || tag.contains(char::is_control)
        {
            return Err("标签须为 1 到 32 个字符，不能包含逗号、控制字符或首尾空白".into());
        }
        if !seen.insert(tag.to_lowercase()) {
            return Err("标签不能重复（不区分大小写）".into());
        }
    }
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Note {
    pub id: u64,
    pub title: String,
    pub body: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub visible: bool,
    pub topmost: bool,
}
impl Default for Note {
    fn default() -> Self {
        Self {
            id: 0,
            title: "桌面便签".into(),
            body: String::new(),
            x: 120,
            y: 120,
            width: 360,
            height: 360,
            visible: true,
            topmost: false,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub collapsed: bool,
    pub topmost: bool,
    pub opacity: u8,
    pub light: bool,
    pub draft: String,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            x: -32000,
            y: -32000,
            width: 340,
            height: 440,
            collapsed: false,
            topmost: true,
            opacity: 220,
            light: false,
            draft: String::new(),
        }
    }
}

/// Saved in the same snapshot as each change so a retry after restart is safe.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Receipt {
    pub request_id: String,
    pub fingerprint: String,
    pub ids: Vec<u64>,
    pub client: String,
    pub tool: String,
    pub at: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Document {
    pub version: u32,
    pub next_id: u64,
    #[serde(default = "first_note_id")]
    pub next_note_id: u64,
    pub tasks: Vec<Task>,
    #[serde(default)]
    pub settings: Settings,
    #[serde(default)]
    pub notes: Vec<Note>,
    #[serde(default)]
    pub notifications: Vec<crate::reminders::Notification>,
    #[serde(default, skip_serializing_if = "VecDeque::is_empty")]
    pub agent_receipts: VecDeque<Receipt>,
    #[serde(default, skip_serializing_if = "crate::events::Journal::disabled")]
    pub events: crate::events::Journal,
}
fn first_note_id() -> u64 {
    1
}
impl Default for Document {
    fn default() -> Self {
        Self {
            version: SCHEMA_VERSION,
            next_id: 1,
            next_note_id: first_note_id(),
            tasks: vec![],
            settings: Settings::default(),
            notes: vec![],
            notifications: vec![],
            agent_receipts: VecDeque::new(),
            events: Default::default(),
        }
    }
}
impl Document {
    pub fn validate_for_save(&self) -> Result<(), String> {
        if self.version != SCHEMA_VERSION {
            return Err("只能保存当前版本的数据".into());
        }
        self.validate_contents()
    }
    fn validate_contents(&self) -> Result<(), String> {
        self.events.validate()?;
        if !(1..=SCHEMA_VERSION).contains(&self.version) {
            return Err(format!(
                "不支持的数据版本 {}，请使用对应版本的 LiteList",
                self.version
            ));
        }
        if self.tasks.len() > MAX_TASKS {
            return Err("任务数量超过安全读取上限".into());
        }
        if self.agent_receipts.len() > MAX_RECEIPTS
            || self.agent_receipts.iter().any(|r| {
                r.request_id.len() > 96
                    || r.fingerprint.len() != 64
                    || r.ids.len() > 100
                    || r.tool.len() > 32
                    || r.client.len() > 8
            })
        {
            return Err("接口写入记录无效".into());
        }
        if self.notes.len() > MAX_NOTES || self.notifications.len() > MAX_NOTIFICATIONS {
            return Err("便签或通知数量超出上限".into());
        }
        let mut ids = HashSet::with_capacity(self.tasks.len());
        for t in &self.tasks {
            if t.text.len() > MAX_TEXT_BYTES
                || t.text.contains('\0')
                || !ids.insert(t.id)
                || t.id == u64::MAX
            {
                return Err("任务数据包含无效内容或重复 ID".into());
            }
            validate_meta(&t.tags, &t.priority)?;
            validate_source(&t.source)?;
            if let Some(work) = &t.workflow {
                if self.version < 4 || t.deleted_at.is_some() && t.completed_at.is_none() {
                    return Err("该数据版本或任务状态不支持协作记录".into());
                }
                work.validate(t.completed_at.is_some())?;
            }
            if let Some(r) = &t.reminder {
                r.validate()?;
            }
        }
        let mut note_ids = HashSet::with_capacity(self.notes.len());
        for n in &self.notes {
            if !note_ids.insert(n.id) || n.id == u64::MAX {
                return Err("便签 ID 无效或重复".into());
            }
            validate_note(&n.title, &n.body)?;
        }
        for n in &self.notifications {
            if n.task_id == u64::MAX || n.title.contains('\0') || n.text.contains('\0') {
                return Err("通知数据无效".into());
            }
        }
        if self.settings.draft.contains('\0') || self.settings.draft.len() > MAX_TEXT_BYTES {
            return Err("草稿数据无效或过长".into());
        }
        Ok(())
    }
    pub fn validate(&mut self) -> Result<(), String> {
        self.validate_contents()?;
        self.version = SCHEMA_VERSION;
        self.next_note_id = self.available_note_id();
        for n in &mut self.notes {
            n.width = n.width.clamp(260, 1600);
            n.height = n.height.clamp(220, 1400);
        }
        // An undone task can still have delivered notifications. Do not reuse its id.
        let last = self
            .tasks
            .iter()
            .map(|t| t.id)
            .chain(self.notifications.iter().map(|n| n.task_id))
            .max()
            .unwrap_or(0);
        self.next_id = self.next_id.max(last + 1);
        self.settings.width = self.settings.width.clamp(260, 1000);
        self.settings.height = self.settings.height.clamp(240, 1200);
        self.settings.opacity = self.settings.opacity.max(51);
        Ok(())
    }
    fn available_note_id(&self) -> u64 {
        let last = self.notes.iter().map(|n| n.id).max().unwrap_or(0);
        self.next_note_id.max(last.saturating_add(1))
    }
    pub fn allocate_note_id(&mut self) -> Result<u64, String> {
        if self.notes.len() >= MAX_NOTES {
            return Err("便签已达到 200 张上限".into());
        }
        let id = self.available_note_id();
        self.next_note_id = id.checked_add(1).ok_or("便签 ID 已耗尽")?;
        Ok(id)
    }
    #[cfg(test)]
    pub fn pending(&self) -> usize {
        self.tasks
            .iter()
            .filter(|t| t.deleted_at.is_none() && t.completed_at.is_none())
            .count()
    }
    #[cfg(test)]
    pub fn visible(&self, archive: bool) -> Vec<&Task> {
        self.tasks
            .iter()
            .filter(|t| t.deleted_at.is_none() && t.completed_at.is_some() == archive)
            .collect()
    }
}

pub fn validate_note(title: &str, body: &str) -> Result<(), String> {
    if title.len() > 1000 || title.contains('\0') {
        return Err("便签标题不能包含空字符或超过 1000 字节".into());
    }
    // Exclude the extra CRs added by the Win32 EDIT control to imported LF text.
    const LIMIT: usize = 1_000_000;
    if body.len() > LIMIT * 2
        || body.contains('\0')
        || (body.len() > LIMIT && body.len() - body.matches("\r\n").count() > LIMIT)
    {
        return Err("便签正文不能包含空字符或超过 1000000 字节（换行按 1 字节计）".into());
    }
    Ok(())
}

// Record only changed fields. Delivery is independent of edits and undo.
// Indices are stable during undo because all structural edits are reversed LIFO.
enum Undo {
    Added {
        old_len: usize,
        first_id: u64,
        count: usize,
    },
    Edited {
        id: u64,
        index: usize,
        text: Option<String>,
        tags: Option<Vec<String>>,
        priority: Option<String>,
    },
    Reminder {
        index: usize,
        id: u64,
        original: Option<crate::reminders::Reminder>,
        configured: bool,
    },
    Completed {
        id: u64,
        index: usize,
        original: Option<u64>,
        approved: Option<Box<Workflow>>,
    },
    Deleted {
        id: u64,
        index: usize,
        original: Option<u64>,
    },
    Reordered {
        from: usize,
        to: usize,
    },
}

pub fn matches_filters(task: &Task, tag: Option<&str>, priority: Option<&str>) -> bool {
    priority.is_none_or(|p| task.priority == p)
        && tag.is_none_or(|name| {
            task.tags.iter().any(|t| {
                t.eq_ignore_ascii_case(name)
                    || (!t.is_ascii() || !name.is_ascii())
                        && t.to_lowercase() == name.to_lowercase()
            })
        })
}

// Keep a single view outside Document so writes and exports never copy it.
// The 100,000-task cap keeps document positions safely within u32.
#[derive(Default)]
struct TaskIndex {
    archive: Option<bool>,
    tag: Option<String>,
    priority: Option<String>,
    rows: Vec<u32>,
}

pub struct Model {
    pub doc: Document,
    history: VecDeque<Undo>,
    last_deletion: u64,
    index: TaskIndex,
}
impl Model {
    pub fn new(mut doc: Document) -> Self {
        let mut last_deletion = 0;
        for t in &mut doc.tasks {
            if !t.reminder_configured {
                t.reminder = None;
            }
            t.schedule_checked = true;
            last_deletion = last_deletion.max(t.deleted_at.unwrap_or(0));
        }
        Self {
            doc,
            history: VecDeque::new(),
            last_deletion,
            index: TaskIndex::default(),
        }
    }

    /// Return the backing document and positions of the current display rows.
    /// Layout and expiry are always recalculated from live tasks on each draw.
    pub fn task_view(
        &mut self,
        archive: bool,
        tag: Option<&str>,
        priority: Option<&str>,
    ) -> (&Document, &[u32]) {
        let index = &mut self.index;
        if index.archive != Some(archive)
            || index.tag.as_deref() != tag
            || index.priority.as_deref() != priority
        {
            index.rows.clear();
            for (i, task) in self.doc.tasks.iter().enumerate() {
                if task.deleted_at.is_none()
                    && task.completed_at.is_some() == archive
                    && matches_filters(task, tag, priority)
                {
                    index.rows.push(i as u32);
                }
            }
            index.archive = Some(archive);
            index.tag = tag.map(str::to_owned);
            index.priority = priority.map(str::to_owned);
        }
        (&self.doc, &index.rows)
    }

    // Return the scheduled instant even if it is already overdue. This lets a
    // sleeping or newly started app catch up on its very next timer tick.
    pub fn next_reminder(&self) -> Option<u64> {
        if self.doc.notifications.len() >= MAX_NOTIFICATIONS
            && !self.doc.notifications.iter().any(|n| n.acknowledged)
        {
            return None;
        }
        self.doc
            .tasks
            .iter()
            .filter(|t| t.completed_at.is_none() && t.deleted_at.is_none())
            .filter_map(|t| t.reminder.as_ref())
            .filter(|r| r.enabled && !r.due_sent)
            .map(|r| r.early_at.filter(|_| !r.early_sent).unwrap_or(r.due_at))
            .min()
    }

    pub fn collect_reminders(&mut self, at: u64) -> bool {
        let mut changed = false;
        let notifications = &mut self.doc.notifications;
        for task in &mut self.doc.tasks {
            if task.completed_at.is_some() || task.deleted_at.is_some() {
                continue;
            }
            let Some(r) = task.reminder.as_mut() else {
                continue;
            };
            if !r.enabled {
                continue;
            }
            // When waking after the deadline, one due alert supersedes the stale early alert.
            let due = at >= r.due_at;
            let (title, label, scheduled_at) = if due && !r.due_sent {
                ("待办到点提醒", "时间", r.due_at)
            } else if !due
                && !r.due_sent
                && !r.early_sent
                && let Some(early) = r.early_at.filter(|e| at >= *e)
            {
                ("待办提前提醒", "正式时间", early)
            } else {
                continue;
            };
            if notifications.len() >= MAX_NOTIFICATIONS {
                notifications.retain(|n| !n.acknowledged);
                // Retry on the next tick if the inbox has no room. Never mark an
                // alert delivered without actually putting it in the inbox.
                if notifications.len() >= MAX_NOTIFICATIONS {
                    break;
                }
            }
            let mut text = format!(
                "{}\r\n{label}：{}",
                task.text,
                crate::reminders::format_local(r.due_at)
            );
            if !r.early_note.is_empty() {
                text.push_str("\r\n");
                text.push_str(&r.early_note);
            }
            notifications.push(crate::reminders::Notification {
                task_id: task.id,
                title: title.into(),
                text,
                scheduled_at,
                acknowledged: false,
            });
            r.due_sent = due;
            r.early_sent = true;
            // An alert can fire between several edits, including reorders.
            // Undoing any of them must not re-arm the same delivered instant.
            for change in &mut self.history {
                if let Undo::Reminder {
                    id,
                    original: Some(previous),
                    ..
                } = change
                    && *id == task.id
                {
                    previous.due_sent |= r.due_sent && previous.due_at == r.due_at;
                    previous.early_sent |= previous.early_at == r.early_at;
                }
            }
            changed = true;
        }
        changed
    }
    fn remember(&mut self, change: Undo) {
        // All undoable membership, order and filter changes pass through here.
        self.index.archive = None;
        if self.history.len() >= MAX_HISTORY {
            self.history.pop_front();
        }
        self.history.push_back(change);
    }
    pub fn add(&mut self, text: &str) -> usize {
        self.add_with_meta(text, &[], "normal", "user")
            .unwrap_or_default()
    }
    pub fn add_with_meta(
        &mut self,
        text: &str,
        tags: &[String],
        priority: &str,
        source: &str,
    ) -> Result<usize, String> {
        validate_meta(tags, priority)?;
        validate_source(source)?;
        if text.contains('\0') {
            return Err("任务不能包含空字符".into());
        }
        let old_len = self.doc.tasks.len();
        let remaining = MAX_TASKS.saturating_sub(old_len);
        let lines: Vec<_> = text
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .take(remaining + 1)
            .collect();
        let count = lines.len();
        // Reject the whole paste before touching the document or undo history.
        if count == 0
            || count > remaining
            || lines.iter().any(|s| s.len() > MAX_TEXT_BYTES)
            || self.doc.next_id.checked_add(count as u64).is_none()
        {
            return Err("任务为空、过长或超出任务数量或 ID 上限".into());
        }
        self.remember(Undo::Added {
            old_len,
            first_id: self.doc.next_id,
            count,
        });
        self.doc.tasks.reserve(count);
        let created_at = now();
        for text in lines {
            let id = self.doc.next_id;
            self.doc.next_id += 1;
            self.doc.tasks.push(Task {
                id,
                text: text.to_owned(),
                tags: tags.to_vec(),
                priority: priority.into(),
                source: source.into(),
                workflow: None,
                created_at,
                completed_at: None,
                deleted_at: None,
                reminder: None,
                reminder_configured: false,
                schedule_checked: true,
            });
        }
        Ok(count)
    }
    pub fn edit(&mut self, id: u64, text: &str) {
        let _ = self.edit_meta(id, Some(text), None, None);
    }
    pub fn edit_meta(
        &mut self,
        id: u64,
        text: Option<&str>,
        tags: Option<&[String]>,
        priority: Option<&str>,
    ) -> Result<bool, String> {
        let (index, t) = self
            .doc
            .tasks
            .iter_mut()
            .enumerate()
            .find(|(_, t)| t.id == id && t.deleted_at.is_none())
            .ok_or("未找到该任务")?;
        if t.workflow.is_some() {
            return Err("请先收回协作任务或重新打开已通过的任务".into());
        }
        let text = text.map(str::trim);
        if text.is_some_and(|s| s.is_empty() || s.len() > MAX_TEXT_BYTES || s.contains('\0')) {
            return Err("任务文本为空、过长或包含空字符".into());
        }
        validate_meta(tags.unwrap_or(&t.tags), priority.unwrap_or(&t.priority))?;
        let text = text.filter(|s| *s != t.text);
        let tags = tags.filter(|v| *v != t.tags);
        let priority = priority.filter(|s| *s != t.priority);
        if text.is_none() && tags.is_none() && priority.is_none() {
            return Ok(false);
        }
        let change = Undo::Edited {
            id,
            index,
            text: text.map(|v| std::mem::replace(&mut t.text, v.into())),
            tags: tags.map(|v| std::mem::replace(&mut t.tags, v.to_vec())),
            priority: priority.map(|v| std::mem::replace(&mut t.priority, v.into())),
        };
        self.remember(change);
        Ok(true)
    }
    pub fn workflow_action(
        &mut self,
        id: u64,
        action: workflow::Action<'_>,
        at: u64,
    ) -> Result<(), String> {
        let t = self
            .doc
            .tasks
            .iter_mut()
            .find(|t| t.id == id && t.deleted_at.is_none())
            .ok_or("未找到该任务")?;
        if t.completed_at.is_some() {
            return Err("任务已完成".into());
        }
        let next = workflow::transition(t.workflow.as_ref(), action, at)?;
        if next.as_ref().is_some_and(|w| w.status == "approved") {
            t.completed_at = Some(at);
            self.index.archive = None;
        }
        t.workflow = next;
        // A stale desktop undo must never erase a claim or rewind an approval,
        // even after release. Leave reminders, ordering and other tasks alone.
        self.history.retain(|change| match change {
            Undo::Added {
                first_id, count, ..
            } => !(*first_id..*first_id + *count as u64).contains(&id),
            Undo::Edited { id: task, .. }
            | Undo::Completed { id: task, .. }
            | Undo::Deleted { id: task, .. } => *task != id,
            Undo::Reminder { .. } | Undo::Reordered { .. } => true,
        });
        Ok(())
    }
    pub fn set_reminder(
        &mut self,
        id: u64,
        mut reminder: Option<crate::reminders::Reminder>,
    ) -> Result<bool, String> {
        let (index, t) = self
            .doc
            .tasks
            .iter_mut()
            .enumerate()
            .find(|(_, t)| t.id == id && t.deleted_at.is_none())
            .ok_or("未找到该任务")?;
        if let Some(r) = &mut reminder {
            r.validate()?;
            r.inherit_delivery(t.reminder.as_ref());
        }
        if t.reminder == reminder {
            return Ok(false);
        }
        let change = Undo::Reminder {
            index,
            id,
            configured: t.reminder_configured,
            original: std::mem::replace(&mut t.reminder, reminder),
        };
        t.reminder_configured = t.reminder.is_some();
        t.schedule_checked = true;
        self.remember(change);
        Ok(true)
    }
    pub fn toggle(&mut self, id: u64) {
        if let Some((index, t)) = self.doc.tasks.iter_mut().enumerate().find(|(_, t)| {
            t.id == id
                && t.deleted_at.is_none()
                && (t.workflow.is_none() || t.completed_at.is_some())
        }) {
            let original = t.completed_at;
            let approved = t.workflow.take().map(Box::new);
            t.completed_at = original.is_none().then(now);
            self.remember(Undo::Completed {
                id,
                index,
                original,
                approved,
            });
        }
    }
    pub fn delete(&mut self, id: u64) {
        if let Some((index, t)) = self.doc.tasks.iter_mut().enumerate().find(|(_, t)| {
            t.id == id
                && t.deleted_at.is_none()
                && (t.workflow.is_none() || t.completed_at.is_some())
        }) {
            // Multiple deletes within one system-clock tick still have an order.
            self.last_deletion = now().max(self.last_deletion.saturating_add(1));
            t.deleted_at = Some(self.last_deletion);
            self.remember(Undo::Deleted {
                id,
                index,
                original: None,
            });
        }
    }
    pub fn restore_deleted(&mut self) -> bool {
        let Some(t) = self
            .doc
            .tasks
            .iter()
            .filter(|t| t.deleted_at.is_some())
            .max_by_key(|t| t.deleted_at)
        else {
            return false;
        };
        self.restore(t.id)
    }
    pub fn restore(&mut self, id: u64) -> bool {
        let Some((index, t)) = self
            .doc
            .tasks
            .iter_mut()
            .enumerate()
            .find(|(_, t)| t.id == id && t.deleted_at.is_some())
        else {
            return false;
        };
        let original = t.deleted_at.take();
        self.remember(Undo::Deleted {
            id,
            index,
            original,
        });
        true
    }
    pub fn undo(&mut self) -> bool {
        let Some(change) = self.history.pop_back() else {
            return false;
        };
        self.index.archive = None;
        let tasks = &mut self.doc.tasks;
        match change {
            // Newer additions can now be protected by a claim. Only remove
            // the original batch; later protected tasks must stay in place.
            Undo::Added { old_len, count, .. } => {
                tasks.drain(old_len..old_len + count);
            }
            Undo::Edited {
                index,
                text,
                tags,
                priority,
                ..
            } => {
                let t = &mut tasks[index];
                if let Some(text) = text {
                    t.text = text;
                }
                if let Some(tags) = tags {
                    t.tags = tags;
                }
                if let Some(priority) = priority {
                    t.priority = priority;
                }
            }
            Undo::Reminder {
                index,
                original,
                configured,
                ..
            } => {
                tasks[index].reminder = original;
                tasks[index].reminder_configured = configured;
            }
            Undo::Completed {
                index,
                original,
                approved,
                ..
            } => {
                tasks[index].completed_at = original;
                tasks[index].workflow = approved.map(|w| *w);
            }
            Undo::Deleted {
                index, original, ..
            } => tasks[index].deleted_at = original,
            Undo::Reordered { from, to } => {
                let task = tasks.remove(to);
                tasks.insert(from, task);
            }
        }
        true
    }
    pub fn reorder(&mut self, from: u64, to: u64) {
        if from == to {
            return;
        }
        let a = self.doc.tasks.iter().position(|t| t.id == from);
        let b = self.doc.tasks.iter().position(|t| t.id == to);
        if let (Some(a), Some(b)) = (a, b) {
            self.remember(Undo::Reordered { from: a, to: b });
            let t = self.doc.tasks.remove(a);
            self.doc.tasks.insert(b, t);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reminders::configured_ms;

    fn view_ids(
        m: &mut Model,
        archive: bool,
        tag: Option<&str>,
        priority: Option<&str>,
    ) -> Vec<u64> {
        let (doc, rows) = m.task_view(archive, tag, priority);
        rows.iter().map(|&i| doc.tasks[i as usize].id).collect()
    }

    #[test]
    fn task_view_tracks_filter_order_and_history_changes() {
        let mut m = Model::new(Document::default());
        let pending = |m: &mut Model| view_ids(m, false, None, None);
        let filtered = |m: &mut Model| view_ids(m, false, Some("测试"), Some("high"));
        assert!(pending(&mut m).is_empty());
        m.add("甲\n乙\n丙");
        assert_eq!(pending(&mut m), [1, 2, 3]);
        m.reorder(3, 1);
        assert_eq!(pending(&mut m), [3, 1, 2]);
        m.undo();
        assert_eq!(pending(&mut m), [1, 2, 3]);
        m.toggle(1);
        assert_eq!(pending(&mut m), [2, 3]);
        assert_eq!(view_ids(&mut m, true, None, None), [1]);
        m.toggle(1);
        assert!(view_ids(&mut m, true, None, None).is_empty());
        assert!(filtered(&mut m).is_empty());
        m.edit_meta(2, None, Some(&["测试".into()]), Some("high"))
            .unwrap();
        assert_eq!(filtered(&mut m), [2]);
        assert!(view_ids(&mut m, false, Some("测试"), Some("low")).is_empty());
        assert!(view_ids(&mut m, false, Some("其他"), Some("high")).is_empty());
        assert_eq!(filtered(&mut m), [2]);
        m.delete(2);
        assert!(filtered(&mut m).is_empty());
        m.restore(2);
        assert_eq!(filtered(&mut m), [2]);
        m.edit_meta(2, None, Some(&[]), None).unwrap();
        assert!(filtered(&mut m).is_empty());
        m.undo();
        assert_eq!(filtered(&mut m), [2]);
        m.add_with_meta("丁\n戊", &["测试".into()], "high", "cli")
            .unwrap();
        assert_eq!(filtered(&mut m), [2, 4, 5]);
        m.undo();
        assert_eq!(filtered(&mut m), [2]);
    }

    #[test]
    fn task_view_tracks_human_approval_and_reopening() {
        use workflow::Action::*;
        let mut m = Model::new(Document::default());
        m.add("提交结果");
        let token = "12345678901234567890123456789012";
        for action in [
            Claim {
                token,
                assignee: "测试",
                lease_seconds: 60,
            },
            Submit {
                token,
                result: "完成",
            },
            RequestReview { token },
            Reject {
                comment: "再检查"
            },
            Submit {
                token,
                result: "已检查",
            },
            RequestReview { token },
        ] {
            m.workflow_action(1, action, now()).unwrap();
            assert_eq!(view_ids(&mut m, false, None, None), [1]);
        }
        m.workflow_action(1, Approve, now()).unwrap();
        assert!(view_ids(&mut m, false, None, None).is_empty());
        assert_eq!(view_ids(&mut m, true, None, None), [1]);
        m.toggle(1);
        assert!(view_ids(&mut m, true, None, None).is_empty());
        m.undo();
        assert_eq!(view_ids(&mut m, true, None, None), [1]);
    }

    #[test]
    #[ignore = "compare repeated 100k-task view selection without native drawing"]
    fn task_view_microbenchmark() {
        use std::{hint::black_box, time::Instant};
        let mut m = Model::new(Document::default());
        m.add_with_meta(&"任务\n".repeat(50_000), &["发布".into()], "high", "user")
            .unwrap();
        m.add(&"其他\n".repeat(50_000));
        for tag in [None, Some("发布")] {
            let mut previous = Vec::new();
            let mut cold = Vec::new();
            let mut warm = Vec::new();
            for _ in 0..11 {
                let start = Instant::now();
                let mut tasks = m.doc.visible(false);
                if tag.is_some() {
                    tasks.retain(|t| matches_filters(t, tag, None));
                }
                let count = black_box(tasks).len();
                previous.push(start.elapsed().as_micros());

                m.index.archive = None;
                let start = Instant::now();
                assert_eq!(m.task_view(false, tag, None).1.len(), count);
                cold.push(start.elapsed().as_micros());
                let start = Instant::now();
                for _ in 0..1000 {
                    black_box(m.task_view(false, black_box(tag), None));
                }
                warm.push(start.elapsed().as_micros());
            }
            previous.sort_unstable();
            cold.sort_unstable();
            warm.sort_unstable();
            eprintln!(
                "100k-task view (tag {tag:?}, median of 11): prior {} µs, rebuild {} µs, 1000 cached {} µs",
                previous[5], cold[5], warm[5]
            );
        }
    }

    #[test]
    fn task_batch_and_atomic_edit_keep_their_source_through_undo_and_restart() {
        let mut m = Model::new(Document::default());
        let tags = ["工作".into(), "A".into()];
        assert_eq!(m.add_with_meta("甲\n乙", &tags, "high", "mcp").unwrap(), 2);
        assert!(
            m.doc
                .tasks
                .iter()
                .all(|t| t.tags == tags && t.priority == "high" && t.source == "mcp")
        );
        let before = m.doc.clone();
        assert!(
            m.edit_meta(1, Some(" edited "), Some(&[]), Some("low"))
                .unwrap()
        );
        assert!(!m.edit_meta(1, Some("edited"), Some(&[]), None).unwrap());
        let mut d: Document = serde_json::from_slice(&serde_json::to_vec(&m.doc).unwrap()).unwrap();
        d.validate().unwrap();
        let t = &d.tasks[0];
        assert_eq!(t.text, "edited");
        assert!(t.tags.is_empty());
        assert_eq!(t.priority, "low");
        assert_eq!(t.source, "mcp");
        assert!(m.undo());
        assert_eq!(m.doc, before);
        assert!(m.undo());
        assert!(m.doc.tasks.is_empty());
        assert_eq!(m.doc.next_id, 3);
        assert!(!m.undo());
    }

    #[test]
    fn invalid_task_metadata_does_not_change_the_document_or_history() {
        let mut m = Model::new(Document::default());
        m.add("甲");
        let before = m.doc.clone();
        assert!(validate_meta(&["测".repeat(32)], "high").is_ok());
        for invalid in [
            vec!["测".repeat(33)],
            vec!["".into()],
            vec![" 空白".into()],
            vec!["a,b".into()],
            vec!["a，b".into()],
            vec!["a\nb".into()],
            vec!["Tag".into(), "tag".into()],
            (0..13).map(|i| i.to_string()).collect(),
        ] {
            assert!(m.add_with_meta("两\n条", &invalid, "high", "cli").is_err());
            assert!(
                m.edit_meta(1, Some("changed"), Some(&invalid), Some("low"))
                    .is_err()
            );
        }
        assert!(m.add_with_meta("甲", &[], "normal", "unknown").is_err());
        assert!(
            m.edit_meta(1, Some("changed"), None, Some("unknown"))
                .is_err()
        );
        assert!(m.edit_meta(1, Some("   "), None, Some("high")).is_err());
        assert_eq!(m.doc, before);
        assert!(m.undo());
        assert!(m.doc.tasks.is_empty());
        let mut invalid = before;
        invalid.tasks[0].source = "unknown".into();
        assert!(invalid.validate().is_err());
        invalid.tasks[0].source = "user".into();
        invalid.tasks[0].tags = vec!["bad\0tag".into()];
        assert!(invalid.validate_for_save().is_err());
    }

    #[test]
    fn restore_by_id_targets_an_older_deleted_task_and_preserves_completion() {
        let mut m = Model::new(Document::default());
        m.add("甲\n乙");
        m.toggle(1);
        m.delete(1);
        m.delete(2);
        let before = m.doc.clone();
        assert!(!m.restore(99));
        assert!(m.restore(1));
        assert!(!m.restore(1));
        assert_eq!(m.doc.visible(true)[0].id, 1);
        assert_eq!(m.doc.pending(), 0);
        assert!(m.undo());
        assert_eq!(m.doc, before);
        assert!(m.restore_deleted());
        assert_eq!(m.doc.visible(false)[0].id, 2);
    }

    #[test]
    fn reminder_undo_keeps_delivered_instants_through_reorder_edit_and_cancel() {
        let mut m = Model::new(Document::default());
        m.add("甲\n乙");
        let first = configured_ms(true, 1000, Some(500), "first", None).unwrap();
        let next = configured_ms(true, 2000, Some(1500), "next", None).unwrap();
        let mut changed = first.clone();
        changed.early_note = "changed".into();
        assert!(m.set_reminder(1, Some(first.clone())).unwrap());
        assert!(m.set_reminder(1, Some(next)).unwrap());
        m.reorder(1, 2);
        assert!(m.set_reminder(1, Some(changed)).unwrap());
        assert!(m.collect_reminders(500));
        assert!(m.collect_reminders(1000));
        assert!(m.set_reminder(1, None).unwrap());
        assert!(!m.set_reminder(1, None).unwrap());
        assert!(!m.doc.tasks[1].reminder_configured);
        assert!(m.undo()); // cancel
        assert!(!m.collect_reminders(1000));
        assert!(m.undo()); // changed
        assert!(m.undo()); // reorder
        assert!(m.undo()); // next
        let r = m.doc.tasks[0].reminder.as_ref().unwrap();
        assert_eq!(r.early_note, "first");
        assert!(r.due_sent && r.early_sent);
        assert!(!m.set_reminder(1, Some(first)).unwrap());
        assert_eq!(m.next_reminder(), None);
        assert!(!m.collect_reminders(1000));
        assert_eq!(m.doc.notifications.len(), 2);
        assert!(m.undo());
        assert!(!m.doc.tasks[0].reminder_configured);
        assert!(m.doc.tasks[0].reminder.is_none());
    }

    #[test]
    fn note_ids_never_reuse_deleted_ids_and_are_bounded() {
        let mut d = Document::default();
        assert_eq!(d.allocate_note_id().unwrap(), 1);
        d.notes.push(Note {
            id: 90,
            ..Default::default()
        });
        d.validate().unwrap();
        assert_eq!(d.allocate_note_id().unwrap(), 91);
        d.notes.clear();
        let mut restored: Document =
            serde_json::from_slice(&serde_json::to_vec(&d).unwrap()).unwrap();
        restored.validate().unwrap();
        assert_eq!(restored.allocate_note_id().unwrap(), 92);
        restored.next_note_id = u64::MAX;
        assert!(restored.allocate_note_id().is_err());
        assert_eq!(restored.next_note_id, u64::MAX);
        restored.notes.push(Note {
            id: u64::MAX,
            ..Default::default()
        });
        assert!(restored.validate().is_err());
        d.notes = (1..=MAX_NOTES as u64)
            .map(|id| Note {
                id,
                ..Default::default()
            })
            .collect();
        assert!(d.allocate_note_id().is_err());
    }

    #[test]
    fn note_validation_bounds_utf8_bytes_and_normalized_line_endings() {
        assert!(validate_note("a\0b", "ok").is_err());
        assert!(validate_note("ok", "a\0b").is_err());
        assert!(validate_note(&"测".repeat(334), "ok").is_err());
        assert!(validate_note(&"x".repeat(1000), &"\r\n".repeat(1_000_000)).is_ok());
        assert!(validate_note("ok", &"测".repeat(333_334)).is_err());
    }

    #[test]
    #[ignore = "opt-in release benchmark comparing 30 edits on a 10,000-task list"]
    fn local_model_undo_microbenchmark() {
        use std::{hint::black_box, time::Instant};
        let mut m = Model::new(Document::default());
        assert_eq!(m.add(&"示例待办等下 19:00 处理\n".repeat(10_000)), 10_000);
        let mut baseline = m.doc.clone();
        let mut original = Vec::new();
        let mut current = Vec::new();
        for _ in 0..11 {
            // Reproduce the previous implementation in memory. No UI,
            // rendering, filesystem activity or teardown is timed.
            let mut history = Vec::new();
            let start = Instant::now();
            for _ in 0..30 {
                let id = black_box(10_000);
                if baseline.tasks.iter().any(|t| t.id == id) {
                    history.push(baseline.tasks.clone());
                    let t = baseline.tasks.iter_mut().find(|t| t.id == id).unwrap();
                    t.completed_at = t.completed_at.is_none().then(now);
                }
            }
            original.push(start.elapsed().as_micros());
            black_box(&history);
            let start = Instant::now();
            for _ in 0..30 {
                m.toggle(black_box(10_000));
            }
            current.push(start.elapsed().as_micros());
            black_box(&m.history);
            assert_eq!(m.doc, baseline);
        }
        original.sort_unstable();
        current.sort_unstable();
        eprintln!(
            "30 toggles (median, 11 runs): full list {} µs, delta {} µs",
            original[5], current[5]
        );
    }
    #[test]
    fn chinese_paste_complete_undo() {
        let mut m = Model::new(Document::default());
        assert_eq!(m.add("买咖啡\r\n\r\n整理方案 📝\n"), 2);
        m.toggle(1);
        assert_eq!(m.doc.pending(), 1);
        assert_eq!(m.doc.visible(true)[0].text, "买咖啡");
        m.undo();
        assert_eq!(m.doc.pending(), 2);
    }
    #[test]
    fn delete_survives_restart_and_restore() {
        let mut m = Model::new(Document::default());
        m.add("重要任务");
        m.delete(1);
        let json = serde_json::to_string(&m.doc).unwrap();
        let mut m = Model::new(serde_json::from_str(&json).unwrap());
        assert_eq!(m.doc.pending(), 0);
        assert!(m.restore_deleted());
        assert_eq!(m.doc.pending(), 1);
    }
    #[test]
    fn reorder_ignores_archived_without_losing_it() {
        let mut m = Model::new(Document::default());
        m.add("A\nB\nC");
        m.toggle(2);
        m.reorder(1, 3);
        assert_eq!(
            m.doc
                .visible(false)
                .iter()
                .map(|t| t.text.as_str())
                .collect::<Vec<_>>(),
            vec!["C", "A"]
        );
        assert_eq!(m.doc.visible(true).len(), 1);
    }
    #[test]
    fn undo_never_reuses_ids() {
        let mut m = Model::new(Document::default());
        m.add("A");
        m.undo();
        m.add("B");
        assert_eq!(m.doc.tasks[0].id, 2);
    }
    #[test]
    fn reject_future_and_duplicate_ids() {
        let mut d = Document {
            version: 99,
            ..Default::default()
        };
        assert!(d.validate().is_err());
        let mut m = Model::new(Document::default());
        m.add("A\nB");
        m.doc.tasks[1].id = 1;
        assert!(m.doc.validate().is_err());
    }
    #[test]
    fn early_due_restart_and_disabled() {
        let mut m = Model::new(Document::default());
        m.add("示例");
        m.doc.tasks[0].reminder = Some(crate::reminders::Reminder {
            enabled: true,
            due_at: 1000,
            early_at: Some(500),
            early_note: "打印简历".into(),
            due_sent: false,
            early_sent: false,
        });
        m.doc.tasks[0].reminder_configured = true;
        assert!(!m.collect_reminders(499));
        assert!(m.collect_reminders(500));
        assert!(!m.collect_reminders(501));
        let d = serde_json::from_str(&serde_json::to_string(&m.doc).unwrap()).unwrap();
        let mut m = Model::new(d);
        assert!(!m.collect_reminders(600));
        assert!(m.collect_reminders(1000));
        assert!(!m.collect_reminders(1001));
        assert_eq!(m.doc.notifications.len(), 2);
        m.doc.tasks[0].reminder.as_mut().unwrap().due_sent = false;
        m.doc.tasks[0].reminder.as_mut().unwrap().enabled = false;
        assert!(!m.collect_reminders(2000));
    }
    #[test]
    fn overdue_coalesces_and_completed_suppresses() {
        let mut m = Model::new(Document::default());
        m.add("A");
        m.doc.tasks[0].reminder = Some(crate::reminders::Reminder {
            enabled: true,
            due_at: 1000,
            early_at: Some(500),
            early_note: String::new(),
            due_sent: false,
            early_sent: false,
        });
        m.doc.tasks[0].reminder_configured = true;
        assert!(m.collect_reminders(2000));
        assert_eq!(m.doc.notifications.len(), 1);
        m.toggle(1);
        m.doc.tasks[0].reminder.as_mut().unwrap().due_sent = false;
        assert!(!m.collect_reminders(2001));
    }
    #[test]
    fn new_tasks_and_inferred_legacy_reminders_start_disabled() {
        let mut m = Model::new(Document::default());
        m.add("9月9日 19:00 vivo 宣讲会");
        assert!(m.doc.tasks[0].reminder.is_none());
        let mut d = m.doc.clone();
        d.tasks[0].reminder = Some(crate::reminders::Reminder {
            enabled: true,
            due_at: 1000,
            early_at: None,
            early_note: String::new(),
            due_sent: false,
            early_sent: false,
        });
        d.tasks[0].reminder_configured = false;
        assert!(Model::new(d).doc.tasks[0].reminder.is_none());
    }

    #[test]
    fn mixed_undo_restores_only_changed_fields() {
        let mut m = Model::new(Document::default());
        m.add("A\nB\nC");
        let original = m.doc.tasks.clone();
        m.edit(2, "edited");
        m.add("D\nE");
        m.toggle(1);
        m.reorder(3, 1);
        m.delete(2);
        m.restore_deleted();
        for _ in 0..6 {
            assert!(m.undo());
        }
        assert_eq!(m.doc.tasks, original);
        assert!(m.undo());
        assert!(m.doc.tasks.is_empty());
        assert!(!m.undo());
    }

    #[test]
    fn no_op_edit_does_not_consume_undo() {
        let mut m = Model::new(Document::default());
        m.add("original");
        m.edit(1, "new");
        m.edit(1, "  new  ");
        assert!(m.undo());
        assert_eq!(m.doc.tasks[0].text, "original");
    }

    #[test]
    fn undo_preserves_new_reminders_and_delivery_state() {
        let mut m = Model::new(Document::default());
        m.add("A");
        m.edit(1, "B");
        m.doc.tasks[0].reminder_configured = true;
        m.doc.tasks[0].reminder = Some(crate::reminders::Reminder {
            enabled: true,
            due_at: 1000,
            early_at: Some(500),
            early_note: "打印简历".into(),
            due_sent: false,
            early_sent: false,
        });
        assert!(m.collect_reminders(1000));
        assert!(m.doc.notifications[0].text.contains("打印简历"));
        assert!(m.undo());
        assert_eq!(m.doc.tasks[0].text, "A");
        assert!(m.doc.tasks[0].reminder.as_ref().unwrap().due_sent);
        assert!(!m.collect_reminders(1001));
        assert_eq!(m.doc.notifications.len(), 1);
    }

    #[test]
    fn most_recent_delete_survives_clock_steps_and_restart() {
        let mut m = Model::new(Document::default());
        m.add("first\nsecond");
        m.last_deletion = now() + 10_000;
        m.delete(2);
        m.delete(1);
        let mut m = Model::new(m.doc);
        assert!(m.restore_deleted());
        assert_eq!(m.doc.visible(false)[0].id, 1);
    }

    #[test]
    fn invalid_paste_or_id_overflow_leaves_document_untouched() {
        let mut m = Model::new(Document {
            next_id: u64::MAX - 1,
            ..Default::default()
        });
        assert_eq!(m.add("A\nB"), 0);
        assert_eq!(m.add("A\0"), 0);
        assert_eq!(m.add(&"a".repeat(MAX_TEXT_BYTES + 1)), 0);
        assert!(m.doc.tasks.is_empty());
        assert!(!m.undo());
        assert_eq!(m.add("A"), 1);
        assert_eq!(m.add("B"), 0);
        assert_eq!(m.doc.next_id, u64::MAX);
        m.doc.validate().unwrap();
    }

    #[test]
    fn task_limit_and_bounded_undo_work_on_a_full_list() {
        let mut m = Model::new(Document::default());
        assert_eq!(m.add(&"x\n".repeat(MAX_TASKS - 1)), MAX_TASKS - 1);
        assert_eq!(m.add("A\nB"), 0);
        assert_eq!(m.add("A"), 1);
        assert_eq!(m.add("B"), 0);
        for i in 0..MAX_HISTORY + 2 {
            m.edit(1, &i.to_string());
        }
        for _ in 0..MAX_HISTORY {
            assert!(m.undo());
        }
        assert!(!m.undo());
        assert_eq!(m.doc.tasks[0].text, "1");
        assert_eq!(m.doc.tasks.len(), MAX_TASKS);
    }

    #[test]
    fn imported_long_drafts_are_preserved_and_nul_is_rejected() {
        let mut doc = Document::default();
        let draft = "📝".repeat(10_001);
        doc.settings.draft = draft.clone();
        doc.validate().unwrap();
        assert_eq!(doc.settings.draft, draft);
        doc.settings.draft.push('\0');
        assert!(doc.validate().is_err());
        doc.settings.draft.clear();
        doc.notifications.push(crate::reminders::Notification {
            task_id: 42,
            title: "title".into(),
            text: "A\0B".into(),
            scheduled_at: 123,
            acknowledged: false,
        });
        assert!(doc.validate().is_err());
        doc.notifications[0].text.clear();
        doc.validate().unwrap();
        assert_eq!(doc.next_id, 43);
    }

    #[test]
    fn full_inbox_never_discards_an_unread_notification() {
        let mut m = Model::new(Document::default());
        m.add("A");
        m.doc.tasks[0].reminder = Some(crate::reminders::Reminder {
            enabled: true,
            due_at: 1000,
            early_at: None,
            early_note: String::new(),
            due_sent: false,
            early_sent: false,
        });
        m.doc.notifications = vec![
            crate::reminders::Notification {
                task_id: 2,
                title: String::new(),
                text: String::new(),
                scheduled_at: 123,
                acknowledged: false
            };
            MAX_NOTIFICATIONS
        ];
        assert_eq!(m.next_reminder(), None);
        assert!(!m.collect_reminders(1000));
        assert!(!m.doc.tasks[0].reminder.as_ref().unwrap().due_sent);
        m.doc.notifications[0].acknowledged = true;
        assert_eq!(m.next_reminder(), Some(1000));
        assert!(m.collect_reminders(1001));
        assert_eq!(m.next_reminder(), None);
        assert_eq!(m.doc.notifications.len(), MAX_NOTIFICATIONS);
        assert_eq!(m.doc.notifications.last().unwrap().task_id, 1);
        assert!(m.doc.notifications.iter().all(|n| !n.acknowledged));
    }

    #[test]
    fn timer_tracks_earliest_pending_instant_after_edits_and_overdue_wakeup() {
        let mut m = Model::new(Document::default());
        m.add("A\nB\nC");
        assert_eq!(m.next_reminder(), None);
        for (task, due_at) in m.doc.tasks.iter_mut().zip([1000, 2000, 3000]) {
            task.reminder_configured = true;
            task.reminder = Some(crate::reminders::Reminder {
                enabled: true,
                due_at,
                early_at: Some(due_at / 2),
                early_note: String::new(),
                due_sent: false,
                early_sent: false,
            });
        }
        m.doc.tasks[0].reminder.as_mut().unwrap().enabled = false;
        m.toggle(2);
        m.delete(3);
        assert_eq!(m.next_reminder(), None);
        m.restore_deleted();
        assert_eq!(m.next_reminder(), Some(1500));
        m.toggle(2);
        assert_eq!(m.next_reminder(), Some(1000));
        assert!(m.collect_reminders(1000));
        assert_eq!(m.next_reminder(), Some(1500));
        assert!(m.collect_reminders(2100));
        assert_eq!(m.next_reminder(), Some(3000));
        assert!(m.collect_reminders(4000));
        assert_eq!(m.next_reminder(), None);
    }
}
