//! Safe, platform-independent task model. Deleted items remain recoverable.
use serde::{Deserialize, Serialize};
use std::collections::{HashSet, VecDeque};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_TASKS: usize = 100_000;
const MAX_TEXT_BYTES: usize = 100_000;
const MAX_NOTIFICATIONS: usize = 100_000;
const MAX_HISTORY: usize = 30;
pub const MAX_RECEIPTS: usize = 128;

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
    pub tasks: Vec<Task>,
    #[serde(default)]
    pub settings: Settings,
    #[serde(default)]
    pub notes: Vec<Note>,
    #[serde(default)]
    pub notifications: Vec<crate::reminders::Notification>,
    #[serde(default, skip_serializing_if = "VecDeque::is_empty")]
    pub agent_receipts: VecDeque<Receipt>,
}
impl Default for Document {
    fn default() -> Self {
        Self {
            version: 2,
            next_id: 1,
            tasks: vec![],
            settings: Settings::default(),
            notes: vec![],
            notifications: vec![],
            agent_receipts: VecDeque::new(),
        }
    }
}
impl Document {
    pub fn validate_for_save(&self) -> Result<(), String> {
        if ![1, 2].contains(&self.version) {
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
        if self.notes.len() > 200 || self.notifications.len() > MAX_NOTIFICATIONS {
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
            if let Some(r) = &t.reminder {
                r.validate()?;
            }
        }
        let mut note_ids = HashSet::with_capacity(self.notes.len());
        for n in &self.notes {
            if !note_ids.insert(n.id)
                || n.title.len() > 1000
                || n.title.contains('\0')
                || !fits_note_editor(&n.body)
            {
                return Err("便签数据无效、过长或 ID 重复".into());
            }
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
        self.validate_for_save()?;
        self.version = 2;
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
    pub fn pending(&self) -> usize {
        self.tasks
            .iter()
            .filter(|t| t.deleted_at.is_none() && t.completed_at.is_none())
            .count()
    }
    pub fn visible(&self, archive: bool) -> Vec<&Task> {
        self.tasks
            .iter()
            .filter(|t| t.deleted_at.is_none() && t.completed_at.is_some() == archive)
            .collect()
    }
}

/// Exclude the extra CRs added by the Win32 EDIT control to imported LF text.
fn fits_note_editor(body: &str) -> bool {
    const LIMIT: usize = 1_000_000;
    body.len() <= LIMIT * 2
        && !body.contains('\0')
        && (body.len() <= LIMIT || body.len() - body.matches("\r\n").count() <= LIMIT)
}

// The UI edits reminder settings in place, independently of task undo.
// Record only deltas so neither those edits nor delivery flags get rolled back.
// Indices are stable during undo because all structural edits are reversed LIFO.
enum Undo {
    Added { old_len: usize },
    Edited { index: usize, original: String },
    Completed { index: usize, original: Option<u64> },
    Deleted { index: usize, original: Option<u64> },
    Reordered { from: usize, to: usize },
}

pub struct Model {
    pub doc: Document,
    history: VecDeque<Undo>,
    last_deletion: u64,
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
        }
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
            changed = true;
        }
        changed
    }
    fn remember(&mut self, change: Undo) {
        if self.history.len() >= MAX_HISTORY {
            self.history.pop_front();
        }
        self.history.push_back(change);
    }
    pub fn add(&mut self, text: &str) -> usize {
        if text.contains('\0') {
            return 0;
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
            return 0;
        }
        self.remember(Undo::Added { old_len });
        self.doc.tasks.reserve(count);
        let created_at = now();
        for text in lines {
            let id = self.doc.next_id;
            self.doc.next_id += 1;
            self.doc.tasks.push(Task {
                id,
                text: text.to_owned(),
                created_at,
                completed_at: None,
                deleted_at: None,
                reminder: None,
                reminder_configured: false,
                schedule_checked: true,
            });
        }
        count
    }
    pub fn edit(&mut self, id: u64, text: &str) {
        let text = text.trim();
        if text.is_empty() || text.len() > MAX_TEXT_BYTES || text.contains('\0') {
            return;
        }
        if let Some((index, t)) = self
            .doc
            .tasks
            .iter_mut()
            .enumerate()
            .find(|(_, t)| t.id == id)
            && text != t.text
        {
            let original = std::mem::replace(&mut t.text, text.to_owned());
            self.remember(Undo::Edited { index, original });
        }
    }
    pub fn toggle(&mut self, id: u64) {
        if let Some((index, t)) = self
            .doc
            .tasks
            .iter_mut()
            .enumerate()
            .find(|(_, t)| t.id == id)
        {
            let original = t.completed_at;
            t.completed_at = original.is_none().then(now);
            self.remember(Undo::Completed { index, original });
        }
    }
    pub fn delete(&mut self, id: u64) {
        if let Some((index, t)) = self
            .doc
            .tasks
            .iter_mut()
            .enumerate()
            .find(|(_, t)| t.id == id && t.deleted_at.is_none())
        {
            // Multiple deletes within one system-clock tick still have an order.
            self.last_deletion = now().max(self.last_deletion.saturating_add(1));
            t.deleted_at = Some(self.last_deletion);
            self.remember(Undo::Deleted {
                index,
                original: None,
            });
        }
    }
    pub fn restore_deleted(&mut self) -> bool {
        let Some((index, t)) = self
            .doc
            .tasks
            .iter_mut()
            .enumerate()
            .filter(|(_, t)| t.deleted_at.is_some())
            .max_by_key(|(_, t)| t.deleted_at)
        else {
            return false;
        };
        let original = t.deleted_at.take();
        self.remember(Undo::Deleted { index, original });
        true
    }
    pub fn undo(&mut self) -> bool {
        let Some(change) = self.history.pop_back() else {
            return false;
        };
        let tasks = &mut self.doc.tasks;
        match change {
            Undo::Added { old_len } => tasks.truncate(old_len),
            Undo::Edited { index, original } => tasks[index].text = original,
            Undo::Completed { index, original } => tasks[index].completed_at = original,
            Undo::Deleted { index, original } => tasks[index].deleted_at = original,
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
