//! Leased task ownership. The desktop is the sole writer and reviewer.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Workflow {
    pub status: String,
    pub assignee: String,
    pub progress: u8,
    pub message: String,
    pub result: String,
    pub lease_seconds: u64,
    pub lease_until: u64,
    pub token_hash: String,
}

// These borrowed tokens are input only. Never put them in snapshots or logs.
#[derive(Clone, Copy)]
pub enum Action<'a> {
    Claim {
        assignee: &'a str,
        token: &'a str,
        lease_seconds: u64,
    },
    Progress {
        token: &'a str,
        progress: u8,
        message: &'a str,
    },
    Block {
        token: &'a str,
        message: &'a str,
    },
    Submit {
        token: &'a str,
        result: &'a str,
    },
    RequestReview {
        token: &'a str,
    },
    Release {
        token: &'a str,
    },
    Approve,
    Reject {
        comment: &'a str,
    },
    Revoke,
}

pub fn validate_token(token: &str) -> Result<(), String> {
    if !(32..=96).contains(&token.len())
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err("领取凭证应为 32 到 96 位字母、数字、短横线或下划线".into());
    }
    Ok(())
}

fn token_hash(token: &str) -> Result<String, String> {
    validate_token(token)?;
    crate::agent::digest(token.as_bytes()).map_err(|_| "无法校验领取凭证".into())
}

fn deadline(at: u64, seconds: u64) -> Result<u64, String> {
    if !(60..=86_400).contains(&seconds) {
        return Err("领取时长须为 60 到 86400 秒".into());
    }
    at.checked_add(seconds * 1000)
        .ok_or_else(|| "领取期限超出范围".into())
}

fn valid_text(s: &str, limit: usize) -> bool {
    !s.trim().is_empty() && !s.contains('\0') && s.chars().count() <= limit
}

impl Workflow {
    // Review is a handoff. Only the user may unlock it, even after the
    // assignee's last deadline has passed.
    pub fn expired(&self, at: u64) -> bool {
        !matches!(self.status.as_str(), "review" | "approved") && self.lease_until <= at
    }

    pub fn validate(&self, completed: bool) -> Result<(), String> {
        let status = self.status.as_str();
        if !matches!(
            status,
            "in_progress" | "blocked" | "submitted" | "review" | "changes_requested" | "approved"
        ) || (status == "approved") != completed
        {
            return Err("协作状态与任务状态不符".into());
        }
        if !(60..=86_400).contains(&self.lease_seconds)
            || self.lease_until == 0
            || self.token_hash.len() != 64
            || !self
                .token_hash
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Err("领取期限或凭证摘要无效".into());
        }
        if self.assignee.is_empty()
            || self.assignee.trim() != self.assignee
            || self.assignee.chars().count() > 64
            || self.assignee.contains(char::is_control)
        {
            return Err("领取人须为 1 到 64 个字符，不可有控制字符或首尾空白".into());
        }
        if self.progress > 100
            || matches!(status, "submitted" | "review" | "approved") && self.progress != 100
        {
            return Err("进度须为 0 到 100 的整数，提交后为 100".into());
        }
        if (!self.message.is_empty() || matches!(status, "blocked" | "changes_requested"))
            && !valid_text(&self.message, 1_000)
        {
            return Err("进度说明、阻塞原因或审核意见须为 1 到 1000 字且不含空字符".into());
        }
        if (!self.result.is_empty()
            || matches!(
                status,
                "submitted" | "review" | "changes_requested" | "approved"
            ))
            && !valid_text(&self.result, 16_000)
        {
            return Err("提交结果须为 1 到 16000 字且不含空字符".into());
        }
        Ok(())
    }

    fn authorize(&self, token: &str, at: u64) -> Result<(), String> {
        if self.expired(at) {
            return Err("领取已过期，请重新领取".into());
        }
        if self.token_hash != token_hash(token)? {
            return Err("领取凭证不匹配".into());
        }
        Ok(())
    }
}

/// Build and validate the complete replacement before mutating the live task.
pub fn transition(
    current: Option<&Workflow>,
    action: Action<'_>,
    at: u64,
) -> Result<Option<Workflow>, String> {
    use Action::*;
    if let Claim {
        assignee,
        token,
        lease_seconds,
    } = action
    {
        if current.is_some_and(|work| !work.expired(at)) {
            return Err("该任务已被领取或正在审核".into());
        }
        let work = Workflow {
            status: "in_progress".into(),
            assignee: assignee.into(),
            progress: 0,
            message: String::new(),
            result: String::new(),
            lease_seconds,
            lease_until: deadline(at, lease_seconds)?,
            token_hash: token_hash(token)?,
        };
        work.validate(false)?;
        return Ok(Some(work));
    }

    let current = current.ok_or("该任务尚未领取")?;
    if current.status == "approved" {
        return Err("任务已审核通过".into());
    }
    let reviewing = current.status == "review";
    match action {
        Revoke => return Ok(None),
        Approve | Reject { .. } if !reviewing => return Err("仅可审核待审核的任务".into()),
        Approve | Reject { .. } => {}
        _ if reviewing => return Err("任务正在等待用户审核".into()),
        Release { token } => {
            current.authorize(token, at)?;
            return Ok(None);
        }
        RequestReview { token } => {
            current.authorize(token, at)?;
            if current.status != "submitted" {
                return Err("请先提交结果再申请审核".into());
            }
        }
        Progress { token, .. } | Block { token, .. } | Submit { token, .. } => {
            current.authorize(token, at)?;
            if current.status == "submitted" {
                return Err("已提交结果，请申请审核或释放任务".into());
            }
        }
        Claim { .. } => unreachable!(),
    }
    let mut work = current.clone();
    let status = match action {
        Progress {
            progress, message, ..
        } => {
            work.progress = progress;
            work.message = message.into();
            "in_progress"
        }
        Block { message, .. } => {
            work.message = message.into();
            "blocked"
        }
        Submit { result, .. } => {
            work.progress = 100;
            work.message.clear();
            work.result = result.into();
            "submitted"
        }
        RequestReview { .. } => "review",
        Reject { comment } => {
            work.message = comment.into();
            "changes_requested"
        }
        Approve => "approved",
        Claim { .. } | Release { .. } | Revoke => unreachable!(),
    };
    work.status = status.into();
    if status != "approved" {
        work.lease_until = deadline(at, work.lease_seconds)?;
    }
    work.validate(status == "approved")?;
    Ok(Some(work))
}

#[cfg(test)]
mod tests {
    use super::{Action::*, *};
    use crate::model::{Document, Model};

    const KEY: &str = "owner_one_-0123456789ABCDEFGHIJKLMN";
    const OTHER: &str = "owner_two_-0123456789ABCDEFGHIJKLMN";
    fn claim(token: &str) -> Action<'_> {
        Claim {
            assignee: "执行者",
            token,
            lease_seconds: 60,
        }
    }
    fn claimed() -> Model {
        let mut m = Model::new(Document::default());
        m.add("核对报告");
        m.workflow_action(1, claim(KEY), 500).unwrap();
        m
    }
    fn work(m: &Model) -> &Workflow {
        m.doc.tasks[0].workflow.as_ref().unwrap()
    }
    fn denied(m: &mut Model, action: Action<'_>, at: u64) {
        let before = m.doc.clone();
        assert!(m.workflow_action(1, action, at).is_err());
        assert_eq!(before, m.doc);
    }
    fn submit(m: &mut Model, at: u64) {
        m.workflow_action(
            1,
            Submit {
                token: KEY,
                result: "报告\n已核对",
            },
            at,
        )
        .unwrap();
        m.workflow_action(1, RequestReview { token: KEY }, at + 1)
            .unwrap();
    }

    #[test]
    fn validates_claim_inputs_and_only_persists_the_digest() {
        let mut m = Model::new(Document::default());
        m.add("核对报告");
        for bad in [
            "x".repeat(31),
            "x".repeat(97),
            "💡".repeat(32),
            format!("{KEY}."),
        ] {
            denied(&mut m, claim(&bad), 1);
        }
        for assignee in ["", "  ", "bad\nname", " name", &"中".repeat(65)] {
            denied(
                &mut m,
                Claim {
                    assignee,
                    token: KEY,
                    lease_seconds: 3600,
                },
                1,
            );
        }
        for lease_seconds in [0, 59, 86_401, u64::MAX] {
            denied(
                &mut m,
                Claim {
                    assignee: "ok",
                    token: KEY,
                    lease_seconds,
                },
                1,
            );
        }
        denied(&mut m, claim(KEY), u64::MAX);
        assert!(m.undo());
        let m = claimed();
        let json = serde_json::to_string(&m.doc).unwrap();
        assert!(!json.contains(KEY));
        assert_eq!(
            work(&m).token_hash,
            crate::agent::digest(KEY.as_bytes()).unwrap()
        );
        let mut restored: Document = serde_json::from_str(&json).unwrap();
        restored.validate().unwrap();
        let mut m = Model::new(restored);
        denied(&mut m, Release { token: OTHER }, 501);
        m.workflow_action(1, Release { token: KEY }, 501).unwrap();
        assert!(m.doc.tasks[0].workflow.is_none());
    }

    #[test]
    fn renewal_expiry_and_takeover_are_atomic_at_the_deadline() {
        let mut m = claimed();
        assert_eq!(work(&m).lease_until, 60_500);
        denied(&mut m, claim(OTHER), 60_499);
        denied(
            &mut m,
            Block {
                token: OTHER,
                message: "越权",
            },
            60_499,
        );
        m.workflow_action(
            1,
            Progress {
                token: KEY,
                progress: 70,
                message: "",
            },
            60_499,
        )
        .unwrap();
        assert_eq!(work(&m).lease_until, 120_499);
        m.workflow_action(
            1,
            Block {
                token: KEY,
                message: "暂缺附件",
            },
            60_500,
        )
        .unwrap();
        assert_eq!(work(&m).status, "blocked");
        assert_eq!(work(&m).progress, 70);
        denied(&mut m, Release { token: KEY }, 120_500);
        denied(
            &mut m,
            Submit {
                token: KEY,
                result: "过期",
            },
            120_500,
        );
        m.workflow_action(1, claim(OTHER), 120_500).unwrap();
        assert_eq!(work(&m).progress, 0);
        assert!(work(&m).message.is_empty());
        denied(&mut m, Release { token: KEY }, 120_501);
        m.workflow_action(1, Revoke, 120_502).unwrap();
        assert!(m.doc.tasks[0].workflow.is_none());
    }

    #[test]
    fn review_has_no_timeout_and_rejection_grants_time_to_resubmit() {
        let mut m = claimed();
        denied(&mut m, Approve, 501);
        denied(&mut m, RequestReview { token: KEY }, 501);
        m.workflow_action(
            1,
            Submit {
                token: KEY,
                result: "初稿",
            },
            502,
        )
        .unwrap();
        denied(&mut m, Approve, 503);
        denied(
            &mut m,
            Reject {
                comment: "未申请审核",
            },
            503,
        );
        denied(
            &mut m,
            Progress {
                token: KEY,
                progress: 0,
                message: "",
            },
            503,
        );
        denied(&mut m, RequestReview { token: OTHER }, 503);
        m.workflow_action(1, RequestReview { token: KEY }, 503)
            .unwrap();
        denied(&mut m, Release { token: KEY }, 504);
        denied(&mut m, Reject { comment: " " }, 504);
        denied(&mut m, claim(OTHER), 100_000);
        denied(
            &mut m,
            Submit {
                token: KEY,
                result: "改写",
            },
            100_000,
        );
        assert!(!work(&m).expired(100_000));
        m.workflow_action(
            1,
            Reject {
                comment: "请补充证据",
            },
            100_000,
        )
        .unwrap();
        assert_eq!(work(&m).status, "changes_requested");
        assert_eq!(work(&m).lease_until, 160_000);
        assert_eq!(work(&m).message, "请补充证据");
        assert_eq!(work(&m).result, "初稿");
        denied(&mut m, RequestReview { token: KEY }, 100_001);
        submit(&mut m, 100_002);
        m.workflow_action(1, Approve, 200_000).unwrap();
        assert_eq!(m.doc.tasks[0].completed_at, Some(200_000));
        assert_eq!(work(&m).status, "approved");
        assert_eq!(work(&m).result, "报告\n已核对");
        assert_eq!(work(&m).progress, 100);
        assert!(!m.undo());
        denied(&mut m, Revoke, 200_001);
        m.delete(1);
        m.doc.validate().unwrap();
        assert!(m.restore(1));
        m.toggle(1);
        assert!(m.doc.tasks[0].workflow.is_none());
        assert!(m.undo());
        assert_eq!(work(&m).status, "approved");
        m.toggle(1);
        m.workflow_action(1, claim(OTHER), 200_002).unwrap();
        assert!(!m.undo());
        assert_eq!(work(&m).status, "in_progress");
    }

    #[test]
    fn claims_invalidate_only_affected_history_even_after_reordering() {
        let mut m = Model::new(Document::default());
        m.add("其他任务");
        m.add("协作任务\n同批任务");
        m.edit(2, "已修改");
        m.toggle(2);
        m.toggle(2);
        m.delete(2);
        m.restore(2);
        m.reorder(2, 1);
        m.workflow_action(2, claim(KEY), 500).unwrap();
        let before = m.doc.clone();
        m.edit(2, "越权修改");
        m.delete(2);
        m.toggle(2);
        assert_eq!(before, m.doc);
        assert!(m.undo()); // unrelated ordering
        assert!(m.undo()); // older independent addition
        assert!(!m.undo());
        assert_eq!(m.doc.tasks.len(), 2);
        assert_eq!(m.doc.tasks[0].id, 2);
        assert_eq!(m.doc.tasks[0].text, "已修改");
        assert_eq!(work(&m).status, "in_progress");
        m.workflow_action(2, Revoke, 501).unwrap();
        assert!(!m.undo());
        m.doc.validate().unwrap();
    }

    #[test]
    fn invalid_work_and_inconsistent_snapshots_are_rejected() {
        let mut m = claimed();
        denied(
            &mut m,
            Progress {
                token: KEY,
                progress: 101,
                message: "",
            },
            501,
        );
        denied(
            &mut m,
            Progress {
                token: KEY,
                progress: 20,
                message: "x\0y",
            },
            501,
        );
        denied(
            &mut m,
            Block {
                token: KEY,
                message: &"中".repeat(1_001),
            },
            501,
        );
        denied(
            &mut m,
            Submit {
                token: KEY,
                result: &"中".repeat(16_001),
            },
            501,
        );
        denied(
            &mut m,
            Submit {
                token: KEY,
                result: " ",
            },
            501,
        );
        for (key, value) in [
            ("progress", serde_json::json!(101)),
            ("token_hash", serde_json::json!(KEY)),
            ("lease_seconds", serde_json::json!(0)),
            ("status", serde_json::json!("unknown")),
            ("status", serde_json::json!("review")),
            ("assignee", serde_json::json!("")),
        ] {
            let mut raw = serde_json::to_value(&m.doc).unwrap();
            raw["tasks"][0]["workflow"][key] = value;
            let mut bad: Document = serde_json::from_value(raw).unwrap();
            assert!(bad.validate().is_err());
        }
        m.doc.tasks[0].deleted_at = Some(505);
        assert!(m.doc.validate().is_err());
        m.doc.tasks[0].completed_at = Some(503);
        assert!(m.doc.validate().is_err());
    }
}
