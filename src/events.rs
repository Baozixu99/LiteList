//! Durable, bounded event history. Compute changes on the writer thread and
//! publish only after atomic replacement. Never put task text or secrets in SSE.
use crate::{
    agent::{Access, Permissions},
    model::{Document, Task, now},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Condvar, Mutex},
    time::Duration,
};

const HISTORY: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    TaskCreated,
    TaskUpdated,
    TaskCompleted,
    TaskReopened,
    TaskDeleted,
    TaskRestored,
    NoteCreated,
    NoteUpdated,
    NoteDeleted,
    ReminderChanged,
    WorkflowChanged,
}
impl Kind {
    fn allowed(self, p: Permissions) -> bool {
        match self {
            Self::NoteCreated | Self::NoteUpdated | Self::NoteDeleted => p.notes >= Access::Read,
            Self::ReminderChanged => p.tasks >= Access::Read && p.reminders >= Access::Read,
            Self::WorkflowChanged => p.tasks >= Access::Read && p.workflow >= Access::Read,
            _ => p.tasks >= Access::Read,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Event {
    kind: Kind,
    id: u64,
    at: u64,
}

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Journal {
    epoch: String,
    sequence: u64,
    records: VecDeque<Event>,
}
impl Journal {
    pub fn fresh() -> Self {
        Self {
            epoch: litelist::client::request_id(),
            ..Default::default()
        }
    }
    pub fn disabled(&self) -> bool {
        self.epoch.is_empty()
    }
    pub fn validate(&self) -> Result<(), String> {
        if self.disabled() && self.sequence == 0 && self.records.is_empty() {
            return Ok(());
        }
        if self.epoch.len() != 32
            || !self.epoch.bytes().all(|b| b.is_ascii_hexdigit())
            || self.records.len() > HISTORY
            || self.sequence < self.records.len() as u64
            || self.sequence > u64::MAX - 1_000_000
        {
            return Err("事件历史无效".into());
        }
        Ok(())
    }
    fn push(&mut self, kind: Kind, id: u64, at: u64) {
        if self.records.len() == HISTORY {
            self.records.pop_front();
        }
        self.sequence += 1;
        self.records.push_back(Event { kind, id, at });
    }
    // The writer's previous committed snapshot is authoritative. The UI copy
    // can lag the writer, so always continue from the last committed cursor.
    pub fn prepare(next: &mut Document, prior: Option<&Document>) {
        if next.events.disabled() {
            return;
        }
        let Some(old) = prior.filter(|old| old.events.epoch == next.events.epoch) else {
            return;
        };
        let journal = &mut next.events;
        journal.clone_from(&old.events);
        let at = now();
        // Ordinary edits and appends preserve order. Only build a lookup
        // table for the unmatched suffix after a move or a physical removal.
        let mut shared = 0;
        for (before, task) in old.tasks.iter().zip(&next.tasks) {
            if before.id != task.id {
                break;
            }
            journal.task_delta(before, task, at);
            shared += 1;
        }
        let mut tasks: HashMap<_, _> = old.tasks[shared..].iter().map(|t| (t.id, t)).collect();
        for task in &next.tasks[shared..] {
            let Some(before) = tasks.remove(&task.id) else {
                if task.deleted_at.is_none() {
                    journal.push(Kind::TaskCreated, task.id, at);
                }
                continue;
            };
            journal.task_delta(before, task, at);
        }
        for task in tasks.into_values().filter(|t| t.deleted_at.is_none()) {
            journal.push(Kind::TaskDeleted, task.id, at);
        }
        let mut notes: HashMap<_, _> = old.notes.iter().map(|n| (n.id, n)).collect();
        for note in &next.notes {
            match notes.remove(&note.id) {
                None => journal.push(Kind::NoteCreated, note.id, at),
                Some(before) if before.title != note.title || before.body != note.body => {
                    journal.push(Kind::NoteUpdated, note.id, at)
                }
                _ => {}
            }
        }
        for id in notes.keys() {
            journal.push(Kind::NoteDeleted, *id, at);
        }
    }
    fn task_delta(&mut self, a: &Task, b: &Task, at: u64) {
        use Kind::*;
        let id = b.id;
        if a.deleted_at != b.deleted_at {
            self.push(
                if b.deleted_at.is_some() {
                    TaskDeleted
                } else {
                    TaskRestored
                },
                id,
                at,
            );
        }
        if b.deleted_at.is_some() {
            return;
        }
        if a.completed_at != b.completed_at {
            self.push(
                if b.completed_at.is_some() {
                    TaskCompleted
                } else {
                    TaskReopened
                },
                id,
                at,
            );
        }
        if a.text != b.text || a.tags != b.tags || a.priority != b.priority {
            self.push(TaskUpdated, id, at);
        }
        if a.reminder != b.reminder {
            self.push(ReminderChanged, id, at);
        }
        if a.workflow != b.workflow {
            self.push(WorkflowChanged, id, at);
        }
    }
    fn cursor(&self, seq: u64) -> String {
        format!("{}-{seq}", self.epoch)
    }
    fn batch(&self, since: Option<&str>, p: Permissions) -> (String, String) {
        let current = self.cursor(self.sequence);
        let base = self.sequence - self.records.len() as u64;
        let Some(last) = since else {
            return (
                format!("id: {current}\nevent: ready\ndata: {{}}\n\n"),
                current,
            );
        };
        let number = last
            .split_once('-')
            .filter(|(epoch, _)| *epoch == self.epoch)
            .and_then(|(_, n)| n.parse::<u64>().ok());
        let Some(pos) = number.filter(|n| (base..=self.sequence).contains(n)) else {
            return (
                format!("id: {current}\nevent: reset\ndata: {{\"resync\":true}}\n\n"),
                current,
            );
        };
        let mut data = String::new();
        for (index, event) in self.records.iter().enumerate().skip((pos - base) as usize) {
            if !event.kind.allowed(p) {
                continue;
            }
            let id = self.cursor(base + index as u64 + 1);
            let payload = json!({"type":event.kind,"id":event.id.to_string(),"at":event.at});
            data.push_str(&format!("id: {id}\nevent: change\ndata: {payload}\n\n"));
        }
        (data, current)
    }
}

#[derive(Default, Clone)]
pub struct Feed(Arc<(Mutex<Journal>, Condvar)>);
impl Feed {
    pub fn publish(&self, history: &Journal) {
        let (lock, signal) = &*self.0;
        let mut current = lock.lock().unwrap();
        if current.epoch != history.epoch || current.sequence != history.sequence {
            current.clone_from(history);
            signal.notify_all();
        }
    }
    pub fn next(
        &self,
        last: Option<&str>,
        permissions: Permissions,
        wait: Duration,
    ) -> Option<(String, String)> {
        let (lock, signal) = &*self.0;
        let current = lock.lock().unwrap();
        let (journal, timeout) = signal
            .wait_timeout_while(current, wait, |j| {
                !j.disabled() && last == Some(&j.cursor(j.sequence))
            })
            .unwrap();
        if journal.disabled() {
            return None;
        }
        if timeout.timed_out()
            && let Some(last) = last
            && last == journal.cursor(journal.sequence)
        {
            return Some((String::new(), last.to_owned()));
        }
        let snapshot = journal.clone();
        drop(journal);
        Some(snapshot.batch(last, permissions))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Model;
    #[test]
    fn reorder_followed_by_an_edit_and_removal_preserves_event_identity() {
        let mut model = Model::new(Document {
            events: Journal::fresh(),
            ..Default::default()
        });
        model.add("甲\n乙\n丙\n丁");
        let old = model.doc.clone();
        model.reorder(4, 2);
        model.edit(4, "新内容");
        model.doc.tasks.retain(|t| t.id != 2);
        Journal::prepare(&mut model.doc, Some(&old));
        let changes: Vec<_> = model
            .doc
            .events
            .records
            .iter()
            .map(|e| (e.kind, e.id))
            .collect();
        assert_eq!(changes, [(Kind::TaskUpdated, 4), (Kind::TaskDeleted, 2)]);
    }
    #[test]
    #[ignore = "measure a single task change in 100k records, without disk I/O"]
    fn event_delta_microbenchmark() {
        use std::{hint::black_box, time::Instant};
        let mut m = Model::new(Document {
            events: Journal::fresh(),
            ..Default::default()
        });
        m.add(&"测试任务\n".repeat(100_000));
        let old = m.doc.clone();
        m.toggle(50_000);
        let mut baseline = Vec::new();
        let mut current = Vec::new();
        for _ in 0..11 {
            let mut previous = old.events.clone();
            let start = Instant::now();
            let mut map: HashMap<_, _> = old.tasks.iter().map(|t| (t.id, t)).collect();
            for task in &m.doc.tasks {
                previous.task_delta(map.remove(&task.id).unwrap(), task, 0);
            }
            drop(map);
            black_box(&previous);
            baseline.push(start.elapsed().as_micros());
            let start = Instant::now();
            Journal::prepare(&mut m.doc, Some(&old));
            current.push(start.elapsed().as_micros());
            assert_eq!(m.doc.events.records.len(), 1);
            assert_eq!(m.doc.events.records[0].kind, previous.records[0].kind);
            assert_eq!(m.doc.events.records[0].id, 50_000);
        }
        baseline.sort_unstable();
        current.sort_unstable();
        eprintln!(
            "100k tasks, one edit, event delta (median of 11): prior {} us, now {} us",
            baseline[5], current[5]
        );
    }
    #[test]
    fn cursor_replays_only_allowed_metadata_and_detects_gaps() {
        let p = Permissions {
            tasks: Access::Read,
            ..Default::default()
        };
        let mut j = Journal::fresh();
        let (first, start) = j.batch(None, p);
        assert!(first.contains("event: ready"));
        j.push(Kind::TaskCompleted, 2, 5);
        j.push(Kind::NoteUpdated, 10, 6);
        j.push(Kind::WorkflowChanged, 3, 7);
        let (records, cursor) = j.batch(Some(&start), p);
        assert!(records.contains("task_completed"));
        assert_eq!(records.matches("event: change").count(), 1);
        assert!(j.batch(Some(&cursor), p).0.is_empty());
        for id in 0..HISTORY {
            j.push(Kind::TaskCreated, id as u64, 8);
        }
        assert_eq!(j.records.len(), HISTORY);
        assert!(j.batch(Some(&start), p).0.contains("event: reset"));
        assert!(j.batch(Some("unknown-42"), p).0.contains("event: reset"));
        assert_eq!(
            j.batch(Some(&cursor), p).0.matches("event: change").count(),
            HISTORY
        );
    }
    #[test]
    fn diff_ignores_desktop_geometry_and_identifies_task_lifecycle() {
        let mut m = Model::new(Document {
            events: Journal::fresh(),
            ..Default::default()
        });
        let mut old = m.doc.clone();
        m.add("private");
        for kind in [
            Kind::TaskCreated,
            Kind::TaskCompleted,
            Kind::TaskDeleted,
            Kind::TaskRestored,
        ] {
            match kind {
                Kind::TaskCompleted => m.toggle(1),
                Kind::TaskDeleted => m.delete(1),
                Kind::TaskRestored => {
                    m.restore(1);
                }
                _ => {}
            }
            Journal::prepare(&mut m.doc, Some(&old));
            assert_eq!(m.doc.events.records.back().unwrap().kind, kind);
            old = m.doc.clone();
        }
        m.doc.settings.x += 1;
        Journal::prepare(&mut m.doc, Some(&old));
        assert_eq!(m.doc.events.sequence, 4);
        assert!(
            !serde_json::to_string(&m.doc.events)
                .unwrap()
                .contains("private")
        );
    }
}
