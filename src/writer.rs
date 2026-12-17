//! A single writer, with at most one owned snapshot off the UI thread.
//! While it is busy, changes accumulate in the live model. On completion
//! the UI snapshots the latest revision once, skipping intermediate clones.
use crate::{model::Document, storage};
use std::{
    path::PathBuf,
    sync::mpsc::{self, Receiver, Sender, TryRecvError},
    thread::{self, JoinHandle},
};

type Outcome = Result<(), String>;
const STOPPED: &str = "保存线程已中止，请先导出备份。";

pub struct Writer {
    tx: Option<Sender<Document>>,
    rx: Receiver<Outcome>,
    thread: Option<JoinHandle<()>>,
    busy: bool,
    changed: bool,
}

impl Writer {
    pub fn new(
        dir: PathBuf,
        mut baseline: storage::Baseline,
        events: crate::events::Feed,
        wake: impl Fn() + Send + 'static,
    ) -> Result<Self, String> {
        Self::start(
            move |doc| {
                baseline.save_snapshot(&dir, doc)?;
                events.publish(&doc.events);
                Ok(())
            },
            wake,
        )
    }

    pub(crate) fn start(
        mut write: impl FnMut(&mut Document) -> Outcome + Send + 'static,
        wake: impl Fn() + Send + 'static,
    ) -> Result<Self, String> {
        let (tx, snapshots) = mpsc::channel();
        let (done, rx) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("LiteList save".into())
            .spawn(move || {
                for mut doc in snapshots {
                    let result = write(&mut doc);
                    drop(doc);
                    if done.send(result).is_err() {
                        break;
                    }
                    wake();
                }
            })
            .map_err(|e| format!("无法启动保存线程：{e}"))?;
        Ok(Self {
            tx: Some(tx),
            rx,
            thread: Some(thread),
            busy: false,
            changed: false,
        })
    }

    pub fn submit(&mut self, doc: &Document) -> Outcome {
        if self.busy {
            self.changed = true;
            return Ok(());
        }
        self.tx
            .as_ref()
            .expect("live writer")
            .send(doc.clone())
            .map_err(|_| STOPPED)?;
        self.busy = true;
        self.changed = false;
        Ok(())
    }

    // Only the last revision can be reported as saved. A queued wake after
    // a synchronous drain is harmless (there is no corresponding result).
    pub fn poll(&mut self, doc: &Document) -> Option<Outcome> {
        if !self.busy {
            return None;
        }
        let result = match self.rx.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err(STOPPED.into()),
        };
        self.busy = false;
        if self.changed {
            return self.submit(doc).err().map(Err);
        }
        Some(result)
    }

    /// Exit and import are barriers. The caller has just read all native
    /// controls, even ones whose debounce timer has not fired yet.
    pub fn finish(&mut self, latest: &Document) -> Outcome {
        if self.busy {
            self.busy = false;
            // The in-flight snapshot may have failed for a reason already
            // corrected by the user (e.g. a note now fits again). Always try
            // the latest revision before reporting the outcome to the caller.
            let _previous = self.rx.recv().map_err(|_| STOPPED)?;
        }
        self.submit(latest)?;
        self.busy = false;
        self.rx.recv().map_err(|_| STOPPED)?
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        drop(self.tx.take());
        if let Some(worker) = self.thread.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn stalled_disk_does_not_block_edits_or_save_every_intermediate_version() {
        let (seen, records) = mpsc::channel();
        let (resume, paused) = mpsc::channel();
        let (wakeup, ready) = mpsc::channel();
        let timeout = Duration::from_secs(5);
        let mut writer = Writer::start(
            move |doc| {
                seen.send(doc.next_id).unwrap();
                if doc.next_id == 1 {
                    paused.recv_timeout(timeout).unwrap();
                }
                Ok(())
            },
            move || wakeup.send(()).unwrap(),
        )
        .unwrap();
        let mut doc = Document::default();
        writer.submit(&doc).unwrap();
        assert_eq!(records.recv_timeout(timeout).unwrap(), 1);
        for id in 2..=1000 {
            doc.next_id = id;
            writer.submit(&doc).unwrap();
        }
        assert!(writer.poll(&doc).is_none());
        resume.send(()).unwrap();
        ready.recv_timeout(timeout).unwrap();
        assert!(writer.poll(&doc).is_none());
        ready.recv_timeout(timeout).unwrap();
        assert_eq!(writer.poll(&doc), Some(Ok(())));
        assert_eq!(records.try_iter().collect::<Vec<_>>(), [1000]);
    }

    #[test]
    fn finishing_retries_after_a_superseded_failure() {
        let mut writer = Writer::start(
            |doc| {
                if doc.next_id == 1 {
                    Err("full".into())
                } else {
                    Ok(())
                }
            },
            || {},
        )
        .unwrap();
        let mut doc = Document::default();
        writer.submit(&doc).unwrap();
        doc.next_id = 2;
        writer.finish(&doc).unwrap();
        assert!(writer.poll(&doc).is_none());
    }

    #[test]
    fn exit_includes_unsent_edits_and_reports_write_failure() {
        let (seen, records) = mpsc::channel();
        let mut writer = Writer::start(
            move |doc| {
                seen.send(doc.next_id).unwrap();
                if doc.next_id == 3 {
                    Err("full".into())
                } else {
                    Ok(())
                }
            },
            || {},
        )
        .unwrap();
        let mut doc = Document::default();
        writer.submit(&doc).unwrap();
        doc.next_id = 2;
        writer.submit(&doc).unwrap();
        doc.next_id = 3;
        assert_eq!(writer.finish(&doc), Err("full".into()));
        assert!(writer.poll(&doc).is_none());
        doc.next_id = 4;
        writer.finish(&doc).unwrap();
        assert_eq!(records.try_iter().collect::<Vec<_>>(), [1, 3, 4]);
    }
}
