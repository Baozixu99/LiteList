//! Scriptable LiteList commands. Only the desktop process may open the database.
use litelist::{client, reminders};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    env,
    ffi::OsString,
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
};
use windows_sys::Win32::Foundation::SYSTEMTIME;

const HELP: &str = "\
LiteList CLI — 使用正在运行的 LiteList 桌面程序。请先在「Agent 接口」中开启 CLI 权限。

litelist-cli [--data-dir PATH] [--json] COMMAND
  today
  task list [--query TEXT] [--status STATUS] [--priority LEVEL] [--tag TAG]
  task search TEXT [--status STATUS] [--priority LEVEL] [--tag TAG]
  task get ID
  task add TEXT [--priority LEVEL] [--tag TAG ...]
  task add-many TEXT [TEXT ...] [--priority LEVEL] [--tag TAG ...]
  task update ID [TEXT] [--priority LEVEL] [--tag TAG ... | --clear-tags] --revision TOKEN
  task complete|reopen|delete|restore ID --revision TOKEN
  note list [--query TEXT]
  note search TEXT
  note get ID [--limit N] [--offset N]
  note add TITLE [--body TEXT]
  note update ID [--title TITLE] [--body TEXT] --revision TOKEN
  note append ID TEXT --revision TOKEN
  reminder list [--before TIME]
  reminder set ID --due-at TIME [--early-at TIME] [--early-note TEXT] --revision TOKEN
  reminder cancel ID --revision TOKEN
  agent list [--status STAGE] [--assignee NAME]
  agent claim ID --assignee NAME [--lease-seconds N] --revision TOKEN
  agent progress ID N [--message TEXT] --revision TOKEN
  agent blocker ID TEXT --revision TOKEN
  agent submit ID TEXT --revision TOKEN
  agent review ID --revision TOKEN
  agent release ID --revision TOKEN

list 和 search 支持 --limit N（默认 20，最多 100）和 --offset N。用 next_offset 继续翻页。
STATUS 为 pending（默认）、completed、all（不含回收站）或 deleted（回收站）。
LEVEL 为 high、normal 或 low。写入时可重复 --tag 指定最多 12 个标签，更新时替换全部标签。
便签正文支持多行，note get 按字符分页，默认每页 50000 字。用 --body= 清空正文。
TIME 为本地时间 YYYY-MM-DDTHH:MM 或 Unix 毫秒时间戳。--before 包含指定时间。
ID 和 revision 取自查询结果。提醒使用任务的 ID 和 revision。
STAGE 为 available、in_progress、blocked、submitted、review、changes_requested 或 approved。
agent 写入需通过环境变量 LITELIST_CLAIM_TOKEN 或 --claim-token SECRET 提供领取密钥。
每次领取前请生成并保管 32 到 96 位随机密钥（英文字母、数字、- 或 _），后续操作沿用。
领取有效期为 60 到 86400 秒，默认 3600 秒。progress 接受 0 到 100 的整数。
每次写入可指定 --request-id KEY，默认自动生成。重试时沿用相同的 KEY 和参数。
每个 TEXT 是一个单独的参数。带空格请加引号，开头为 - 时请放在 -- 之后。
选项值以 - 开头时可写成 --query=--help 等形式。
例如 litelist-cli task add-many --request-id plan-1 \"学习 WinDbg\" \"复查性能\"

结果和错误在标准输出中各占一行 JSON。退出码 0 成功，1 请求失败，2 参数错误。
--help / -h 显示帮助，--version / -V 显示版本。";

#[derive(Default)]
struct Options {
    dir: Option<PathBuf>,
    flags: BTreeMap<String, String>,
    tags: Vec<String>,
    help: bool,
    version: bool,
    json: bool,
    words: Vec<String>,
}

fn utf8(value: OsString) -> Result<String, String> {
    value
        .into_string()
        .map_err(|_| "参数包含无效 Unicode".into())
}

fn single_line(value: &str, max: usize) -> Result<&str, String> {
    if value.trim().is_empty() || value.contains(['\r', '\n', '\0']) || value.chars().count() > max
    {
        return Err(format!("需要 1 到 {max} 个字符的非空单行文本"));
    }
    Ok(value)
}

fn multiline(value: &str, max: usize) -> Result<&str, String> {
    if value.contains('\0') || value.chars().count() > max {
        return Err(format!("文本包含无效字符或超过 {max} 字"));
    }
    Ok(value)
}

fn checked_id(id: &str) -> Result<&str, String> {
    if !id
        .parse::<u64>()
        .is_ok_and(|n| n != 0 && n.to_string() == id)
    {
        return Err("ID 应为正十进制整数".into());
    }
    Ok(id)
}

fn timestamp(value: &str) -> Result<u64, String> {
    const INVALID: &str = "时间应为本地时间 YYYY-MM-DDTHH:MM 或 Unix 毫秒时间戳";
    if value.bytes().all(|b| b.is_ascii_digit()) {
        return value
            .parse::<u64>()
            .ok()
            .filter(|n| *n <= 253_402_300_799_999)
            .ok_or_else(|| INVALID.into());
    }
    // Validate the entire ASCII shape before slicing, then let the desktop
    // calendar conversion check leap days and local daylight-saving gaps.
    let pattern = b"0000-00-00T00:00";
    if value.len() != pattern.len()
        || !value.bytes().zip(pattern).all(|(byte, &expected)| {
            if expected == b'0' {
                byte.is_ascii_digit()
            } else {
                byte == expected
            }
        })
    {
        return Err(INVALID.into());
    }
    let local = SYSTEMTIME {
        wYear: value[..4].parse().unwrap(),
        wMonth: value[5..7].parse().unwrap(),
        wDay: value[8..10].parse().unwrap(),
        wHour: value[11..13].parse().unwrap(),
        wMinute: value[14..].parse().unwrap(),
        ..Default::default()
    };
    Ok(reminders::configured_time(true, local, None, "", None)?.due_at)
}

fn number(flag: &str, value: &str, min: usize, max: usize) -> Result<usize, String> {
    value
        .parse()
        .ok()
        .filter(|n| (min..=max).contains(n) && value.bytes().all(|b| b.is_ascii_digit()))
        .ok_or_else(|| format!("{flag} 需要 {min} 到 {max} 之间的整数"))
}

enum Operation {
    Read,
    Create,
    Edit,
    AgentEdit,
}

const AGENT_STAGES: [&str; 7] = [
    "available",
    "in_progress",
    "blocked",
    "submitted",
    "review",
    "changes_requested",
    "approved",
];

fn agent_text(value: &str, max: usize) -> Result<&str, String> {
    if value.trim().is_empty() {
        return Err("消息或结果不能为空".into());
    }
    multiline(value, max)
}

fn agent_options(
    tool: &str,
    data: &mut Value,
    flags: &mut BTreeMap<String, String>,
    env_token: impl FnOnce() -> Option<String>,
) -> Result<(), String> {
    if matches!(tool, "list_agent_tasks" | "claim_task") {
        if let Some(name) = flags.remove("--assignee") {
            if name.contains(char::is_control) {
                return Err("--assignee 不能包含控制字符".into());
            }
            data["assignee"] = json!(single_line(name.trim(), 64)?);
        } else if tool == "claim_task" {
            return Err("领取时请用 --assignee 指定负责人".into());
        }
    }
    match tool {
        "list_agent_tasks" => {
            if let Some(status) = flags.remove("--status") {
                if !AGENT_STAGES.contains(&status.as_str()) {
                    return Err(format!(
                        "agent list --status 应为 {}",
                        AGENT_STAGES.join("、")
                    ));
                }
                data["status"] = json!(status);
            }
            return Ok(());
        }
        "claim_task" => {
            if let Some(lease) = flags.remove("--lease-seconds") {
                data["lease_seconds"] = json!(number("--lease-seconds", &lease, 60, 86_400)?);
            }
        }
        "update_progress" => {
            if let Some(message) = flags.remove("--message") {
                data["message"] = json!(agent_text(&message, 1000)?);
            }
        }
        _ => {}
    }
    let token = flags
        .remove("--claim-token")
        .or_else(env_token)
        .ok_or("请用环境变量 LITELIST_CLAIM_TOKEN 或 --claim-token 指定领取密钥")?;
    if !(32..=96).contains(&token.len())
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    {
        return Err("领取密钥应为 32 到 96 位英文字母、数字、- 或 _".into());
    }
    data["claim_token"] = Value::String(token);
    Ok(())
}

// Resolve positional arguments first. Each command then consumes only the
// options it supports, so stray options can never be silently ignored.
fn command(words: &[&str]) -> Result<(&'static str, Value, Operation), String> {
    use Operation::*;
    let text = |value| single_line(value, 10_000);
    Ok(match words {
        ["today"] => ("get_today_summary", json!({}), Read),
        ["task", "list"] => ("list_tasks", json!({}), Read),
        ["task", "search", query] => ("search_tasks", json!({"query":text(query)?}), Read),
        ["task", "get", id] => ("get_task", json!({"id":checked_id(id)?}), Read),
        ["task", "add", item] => ("create_task", json!({"text":text(item)?}), Create),
        ["task", "add-many", items @ ..] => {
            if !(1..=100).contains(&items.len()) {
                return Err("add-many 每次需要 1 到 100 条任务".into());
            }
            let tasks = items
                .iter()
                .map(|s| text(s).map(|t| json!({"text":t})))
                .collect::<Result<Vec<_>, _>>()?;
            ("create_tasks", json!({"tasks":tasks}), Create)
        }
        ["task", "update", id, item] => (
            "update_task",
            json!({"id":checked_id(id)?, "text":text(item)?}),
            Edit,
        ),
        ["task", "update", id] => ("update_task", json!({"id":checked_id(id)?}), Edit),
        ["task", "complete", id] => ("complete_task", json!({"id":checked_id(id)?}), Edit),
        ["task", "reopen", id] => ("reopen_task", json!({"id":checked_id(id)?}), Edit),
        ["task", "delete", id] => ("delete_task", json!({"id":checked_id(id)?}), Edit),
        ["task", "restore", id] => ("restore_task", json!({"id":checked_id(id)?}), Edit),
        ["note", "list"] => ("list_notes", json!({}), Read),
        ["note", "search", query] => ("search_notes", json!({"query":text(query)?}), Read),
        ["note", "get", id] => ("get_note", json!({"id":checked_id(id)?}), Read),
        ["note", "add", title] => (
            "create_note",
            json!({"title":single_line(title, 200)?}),
            Create,
        ),
        ["note", "update", id] => ("update_note", json!({"id":checked_id(id)?}), Edit),
        ["note", "append", id, content] => {
            if content.is_empty() {
                return Err("请指定要追加的内容".into());
            }
            (
                "append_note",
                json!({"id":checked_id(id)?, "text":multiline(content, 50_000)?}),
                Edit,
            )
        }
        ["reminder", "list"] => ("list_reminders", json!({}), Read),
        ["reminder", "set", id] => ("set_reminder", json!({"id":checked_id(id)?}), Edit),
        ["reminder", "cancel", id] => ("cancel_reminder", json!({"id":checked_id(id)?}), Edit),
        ["agent", "list"] => ("list_agent_tasks", json!({}), Read),
        ["agent", "claim", id] => ("claim_task", json!({"id":checked_id(id)?}), AgentEdit),
        ["agent", "progress", id, value] => (
            "update_progress",
            json!({"id":checked_id(id)?, "progress":number("progress", value, 0, 100)?}),
            AgentEdit,
        ),
        ["agent", "blocker", id, message] => (
            "report_blocker",
            json!({"id":checked_id(id)?, "message":agent_text(message, 1000)?}),
            AgentEdit,
        ),
        ["agent", "submit", id, result] => (
            "submit_result",
            json!({"id":checked_id(id)?, "result":agent_text(result, 16_000)?}),
            AgentEdit,
        ),
        ["agent", "review", id] => ("request_review", json!({"id":checked_id(id)?}), AgentEdit),
        ["agent", "release", id] => ("release_task", json!({"id":checked_id(id)?}), AgentEdit),
        _ => return Err("未知命令或参数数量不正确，请查看 --help".into()),
    })
}

impl Options {
    fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Self, String> {
        let mut result = Self::default();
        let mut args = args.into_iter();
        while let Some(raw) = args.next() {
            let word = utf8(raw)?;
            let (flag, inline) = match word.split_once('=') {
                Some((name, value)) if name.starts_with("--") => (name, Some(value)),
                _ => (word.as_str(), None),
            };
            match flag {
                "--" if inline.is_none() => {
                    for word in args {
                        result.words.push(utf8(word)?);
                    }
                    break;
                }
                "--help" | "-h" if inline.is_none() => result.help = true,
                "--version" | "-V" if inline.is_none() => result.version = true,
                "--json" if inline.is_none() => result.json = true,
                "--clear-tags" if inline.is_none() => {
                    if result.flags.insert(flag.into(), String::new()).is_some() {
                        return Err(format!("{flag} 不能重复指定"));
                    }
                }
                "--data-dir" | "--query" | "--limit" | "--offset" | "--status" | "--revision"
                | "--request-id" | "--priority" | "--tag" | "--title" | "--body" | "--due-at"
                | "--early-at" | "--early-note" | "--before" | "--claim-token" | "--assignee"
                | "--lease-seconds" | "--message" => {
                    let raw = match inline {
                        Some(value) => Some(OsString::from(value)),
                        None => args
                            .next()
                            .filter(|v| !v.to_string_lossy().starts_with('-')),
                    }
                    .filter(|v| !v.is_empty() || flag == "--body" || flag == "--early-note")
                    .ok_or_else(|| format!("{flag} 缺少参数值"))?;
                    let duplicate = match flag {
                        "--data-dir" => result.dir.replace(raw.into()).is_some(),
                        "--tag" => {
                            let value = utf8(raw)?;
                            let tag = single_line(value.trim(), 32)?;
                            if tag.contains([',', '，']) || tag.contains(char::is_control) {
                                return Err("标签不能包含逗号或控制字符".into());
                            }
                            let folded = tag.to_lowercase();
                            if result.tags.len() == 12
                                || result.tags.iter().any(|t| t.to_lowercase() == folded)
                            {
                                return Err("最多指定 12 个不重复的标签（不区分大小写）".into());
                            }
                            result.tags.push(tag.to_owned());
                            false
                        }
                        _ => result.flags.insert(flag.into(), utf8(raw)?).is_some(),
                    };
                    if duplicate {
                        return Err(format!("{flag} 不能重复指定"));
                    }
                }
                _ if word.starts_with('-') => {
                    return Err(format!("未知选项 {word}。若是文本，请在其前放置 --"));
                }
                _ => result.words.push(word),
            }
        }
        Ok(result)
    }

    fn request(self) -> Result<(&'static str, Value), String> {
        let Self {
            words,
            mut flags,
            tags,
            ..
        } = self;
        let words: Vec<_> = words.iter().map(String::as_str).collect();
        let (tool, mut data, operation) = command(&words)?;
        if matches!(tool, "list_tasks" | "list_notes")
            && let Some(query) = flags.remove("--query")
        {
            data["query"] = json!(single_line(&query, 10_000)?);
        }
        if matches!(
            tool,
            "list_tasks"
                | "search_tasks"
                | "list_notes"
                | "search_notes"
                | "list_reminders"
                | "list_agent_tasks"
                | "get_note"
        ) {
            let (size, max_offset) = if tool == "get_note" {
                (50_000, 2_000_000)
            } else {
                (100, 100_000)
            };
            if let Some(limit) = flags.remove("--limit") {
                data["limit"] = json!(number("--limit", &limit, 1, size)?);
            }
            if let Some(offset) = flags.remove("--offset") {
                data["offset"] = json!(number("--offset", &offset, 0, max_offset)?);
            }
        }
        let filter_tasks = matches!(tool, "list_tasks" | "search_tasks");
        let edit_tasks = matches!(tool, "create_task" | "create_tasks" | "update_task");
        if (filter_tasks || edit_tasks)
            && let Some(priority) = flags.remove("--priority")
        {
            if !matches!(priority.as_str(), "high" | "normal" | "low") {
                return Err("--priority 应为 high、normal 或 low".into());
            }
            data["priority"] = json!(priority);
        }
        if filter_tasks && let Some(status) = flags.remove("--status") {
            if !matches!(status.as_str(), "pending" | "completed" | "all" | "deleted") {
                return Err("--status 应为 pending、completed、all 或 deleted".into());
            }
            data["status"] = json!(status);
        }
        if tool == "update_task" && flags.remove("--clear-tags").is_some() {
            if !tags.is_empty() {
                return Err("--clear-tags 不能和 --tag 一起使用".into());
            }
            data["tags"] = json!([]);
        } else if !tags.is_empty() {
            if edit_tasks {
                data["tags"] = json!(tags);
            } else if filter_tasks && tags.len() == 1 {
                data["tag"] = json!(tags[0]);
            } else {
                return Err("--tag 仅用于任务筛选或写入，筛选时只能指定一个标签".into());
            }
        }
        if tool == "update_note"
            && let Some(title) = flags.remove("--title")
        {
            data["title"] = json!(single_line(&title, 200)?);
        }
        if matches!(tool, "create_note" | "update_note")
            && let Some(body) = flags.remove("--body")
        {
            data["body"] = json!(multiline(&body, 50_000)?);
        }
        if matches!(tool, "update_task" | "update_note") && data.as_object().unwrap().len() == 1 {
            return Err("update 需要指定至少一项修改".into());
        }
        if tool == "list_reminders"
            && let Some(before) = flags.remove("--before")
        {
            data["before"] = json!(timestamp(&before)?);
        }
        if tool == "set_reminder" {
            let due = timestamp(
                &flags
                    .remove("--due-at")
                    .ok_or("请用 --due-at 指定提醒时间")?,
            )?;
            data["due_at"] = json!(due);
            if let Some(value) = flags.remove("--early-at") {
                let early = timestamp(&value)?;
                if early >= due {
                    return Err("提前提醒时间必须早于到点时间".into());
                }
                data["early_at"] = json!(early);
            }
            if let Some(note) = flags.remove("--early-note") {
                data["early_note"] = json!(multiline(&note, 1000)?);
            }
        }
        if tool == "list_agent_tasks" || matches!(operation, Operation::AgentEdit) {
            agent_options(tool, &mut data, &mut flags, || {
                env::var("LITELIST_CLAIM_TOKEN").ok()
            })?;
        }
        if matches!(operation, Operation::Edit | Operation::AgentEdit) {
            let token = flags
                .remove("--revision")
                .filter(|v| !v.trim().is_empty())
                .ok_or("请先查询，并用 --revision 指定查询结果中的 revision")?;
            data["expected_revision"] = json!(token);
        }
        if !matches!(operation, Operation::Read) {
            let key = flags
                .remove("--request-id")
                .unwrap_or_else(client::request_id);
            if key.len() > 96
                || !key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
            {
                return Err("--request-id 应为 1 到 96 个英文字母、数字或 -_.:".into());
            }
            if data["claim_token"]
                .as_str()
                .is_some_and(|token| key.contains(token))
            {
                return Err("请为请求和领取凭证生成不同的值".into());
            }
            data["request_id"] = json!(key);
        }
        if let Some((flag, _)) = flags.first_key_value() {
            return Err(format!("当前命令不支持 {flag}"));
        }
        Ok((tool, data))
    }
}

fn run(args: impl IntoIterator<Item = OsString>) -> Result<(ExitCode, String), String> {
    let mut options = Options::parse(args)?;
    if options.help || options.version {
        let version = env!("CARGO_PKG_VERSION");
        let result = match (options.help, options.json) {
            (true, false) => HELP.into(),
            (false, false) => format!("litelist-cli {version}"),
            (true, true) => json!({"success":true,"data":{"help":HELP}}).to_string(),
            (false, true) => json!({"success":true,"data":{"version":version}}).to_string(),
        };
        return Ok((ExitCode::SUCCESS, result));
    }
    let dir = options.dir.take();
    let (tool, params) = options.request()?;
    let response = match client::data_dir(dir) {
        Ok(dir) => client::call(&dir, tool, params),
        Err(message) => {
            let mut error =
                json!({"success":false,"error":{"code":"unavailable","message":message}});
            if let Some(key) = params.get("request_id") {
                error["request_id"] = key.clone();
            }
            error
        }
    };
    let status = if response["success"] == true {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    };
    Ok((status, response.to_string()))
}

fn main() -> ExitCode {
    let (status, line) = run(env::args_os().skip(1)).unwrap_or_else(|message| {
        let value = json!({"success":false,"error":{"code":"invalid_arguments","message":message}});
        (ExitCode::from(2), value.to_string())
    });
    if writeln!(io::stdout().lock(), "{line}").is_err() {
        return ExitCode::FAILURE;
    }
    status
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(args: &[&str]) -> Result<(&'static str, Value), String> {
        Options::parse(args.iter().map(OsString::from))?.request()
    }

    const SECRET: &str = "ABCDEF0123456789-abcdef_0123456789";

    #[test]
    fn agent_listing_accepts_workflow_filters_without_credentials() {
        assert_eq!(
            request(&["agent", "list"]).unwrap(),
            ("list_agent_tasks", json!({}))
        );
        for status in AGENT_STAGES {
            assert_eq!(
                request(&[
                    "agent",
                    "list",
                    "--status",
                    status,
                    "--assignee=小组",
                    "--limit=100",
                    "--offset=50"
                ])
                .unwrap(),
                (
                    "list_agent_tasks",
                    json!({"status":status, "assignee":"小组", "limit":100, "offset":50})
                )
            );
        }
        for args in [
            &["agent", "list", "--status=pending"][..],
            &["agent", "list", "--claim-token", SECRET],
            &["agent", "list", "--message=hello"],
            &["task", "list", "--status=approved"],
            &["task", "list", "--assignee=Alice"],
            &[
                "task",
                "complete",
                "1",
                "--revision=r",
                "--claim-token",
                SECRET,
            ],
        ] {
            assert!(request(args).is_err());
        }
    }

    fn agent_write(args: &[&str]) -> Result<(&'static str, Value), String> {
        let mut words = vec![
            "agent",
            "--revision=r",
            "--request-id=k",
            "--claim-token",
            SECRET,
        ];
        words.extend_from_slice(args);
        request(&words)
    }

    #[test]
    fn agent_edits_share_claim_and_revision_preconditions() {
        for (args, tool, mut expected) in [
            (
                &["claim", "1", "--assignee=worker", "--lease-seconds=86400"][..],
                "claim_task",
                json!({"assignee":"worker", "lease_seconds":86400}),
            ),
            (
                &["progress", "1", "0"],
                "update_progress",
                json!({"progress":0}),
            ),
            (
                &["progress", "1", "100", "--message=处理完成"],
                "update_progress",
                json!({"progress":100,"message":"处理完成"}),
            ),
            (
                &["blocker", "1", "等待反馈"],
                "report_blocker",
                json!({"message":"等待反馈"}),
            ),
            (
                &["submit", "1", "结果\n文件路径"],
                "submit_result",
                json!({"result":"结果\n文件路径"}),
            ),
            (&["review", "1"], "request_review", json!({})),
            (&["release", "1"], "release_task", json!({})),
        ] {
            expected["id"] = json!("1");
            expected["expected_revision"] = json!("r");
            expected["request_id"] = json!("k");
            expected["claim_token"] = json!(SECRET);
            assert_eq!(agent_write(args).unwrap(), (tool, expected));
            let mut no_revision = vec!["agent", "--claim-token", SECRET];
            no_revision.extend_from_slice(args);
            assert!(request(&no_revision).is_err());
        }
    }

    #[test]
    fn claim_secret_is_validated_without_disclosure_or_global_environment_changes() {
        let mut args = json!({});
        let mut flags = BTreeMap::new();
        assert!(agent_options("release_task", &mut args, &mut flags, || None).is_err());
        agent_options("release_task", &mut args, &mut flags, || {
            Some(SECRET.into())
        })
        .unwrap();
        assert_eq!(args["claim_token"], SECRET);
        flags.insert("--claim-token".into(), "X".repeat(96));
        agent_options("release_task", &mut args, &mut flags, || {
            panic!("flag overrides environment")
        })
        .unwrap();
        assert_eq!(args["claim_token"], "X".repeat(96));
        for invalid in [
            "X".repeat(31),
            "X".repeat(97),
            "X.".repeat(16),
            "字".repeat(32),
        ] {
            let error = request(&[
                "agent",
                "review",
                "1",
                "--claim-token",
                &invalid,
                "--revision=r",
            ])
            .unwrap_err();
            assert!(!error.contains(&invalid));
        }
    }

    #[test]
    fn agent_input_bounds_are_enforced_before_ipc() {
        for args in [
            &["claim", "1"][..],
            &["claim", "1", "--assignee= "],
            &["claim", "1", "--assignee=a\tb"],
            &["claim", "1", "--assignee=worker", "--lease-seconds=59"],
            &["claim", "1", "--assignee=worker", "--lease-seconds=86401"],
            &["progress", "1", "101"],
            &["progress", "1", "1.5"],
            &["progress", "1", "5", "--message= "],
            &["blocker", "1", " "],
            &["submit", "1", "\n"],
            &["review", "1", "--lease-seconds=60"],
            &["release", "1", "--message=hello"],
        ] {
            assert!(agent_write(args).is_err(), "{args:?}");
        }
        assert!(
            agent_write(&[
                "claim",
                "1",
                "--assignee",
                &"字".repeat(64),
                "--lease-seconds=60"
            ])
            .is_ok()
        );
        assert!(agent_write(&["claim", "1", "--assignee", &"字".repeat(65)]).is_err());
        assert!(agent_write(&["blocker", "1", &"字".repeat(1000)]).is_ok());
        assert!(agent_write(&["blocker", "1", &"字".repeat(1001)]).is_err());
        assert!(agent_write(&["submit", "1", &"📌".repeat(16_000)]).is_ok());
        assert!(agent_write(&["submit", "1", &"📌".repeat(16_001)]).is_err());
    }

    #[test]
    fn help_and_version_work_without_a_desktop_instance() {
        for (flag, key) in [("--help", "help"), ("-V", "version")] {
            let (code, output) = run([flag, "--json"].map(OsString::from)).unwrap();
            assert_eq!(code, ExitCode::SUCCESS);
            let reply: Value = serde_json::from_str(&output).unwrap();
            assert_eq!(reply["success"], true);
            assert!(reply["data"][key].is_string());
        }
    }

    #[test]
    fn queries_keep_ids_as_strings_and_numbers_as_numbers() {
        assert_eq!(
            request(&["task", "list"]).unwrap(),
            ("list_tasks", json!({}))
        );
        assert_eq!(
            request(&["task", "list", "--query", "跟进", "--json"]).unwrap(),
            ("list_tasks", json!({"query":"跟进"}))
        );
        assert_eq!(
            request(&[
                "--data-dir",
                r"C:\新建 文件夹",
                "task",
                "search",
                "待办 📌",
                "--status",
                "all",
                "--limit",
                "100",
                "--offset",
                "53"
            ])
            .unwrap(),
            (
                "search_tasks",
                json!({"query":"待办 📌","status":"all","limit":100,"offset":53})
            )
        );
        assert_eq!(
            request(&["task", "get", "9007199254740993"]).unwrap(),
            ("get_task", json!({"id":"9007199254740993"}))
        );
    }

    #[test]
    fn batch_preserves_boundaries_and_option_like_text() {
        let args = [
            "task",
            "add-many",
            "--request-id",
            "run.1_A:2-b",
            "--",
            "核实 值",
            "--help",
            "--",
            "-V",
            "\"&|📌\"",
        ];
        assert_eq!(
            request(&args).unwrap(),
            (
                "create_tasks",
                json!({
                    "request_id":"run.1_A:2-b",
                    "tasks":[{"text":"核实 值"},{"text":"--help"},{"text":"--"},{"text":"-V"},{"text":"\"&|📌\""}]
                })
            )
        );
        let (_, first) = request(&["task", "add", "文档"]).unwrap();
        let (_, second) = request(&["task", "add", "文档"]).unwrap();
        assert_eq!(first["request_id"].as_str().unwrap().len(), 32);
        assert_ne!(first["request_id"], second["request_id"]);
    }

    #[test]
    fn option_values_and_tasks_with_equals_are_unambiguous() {
        let args = ["task", "add", "a=b", "--request-id=--safe"];
        assert_eq!(
            request(&args).unwrap(),
            ("create_task", json!({"request_id":"--safe","text":"a=b"}))
        );
        assert_eq!(
            request(&["task", "list", "--query=--help", "--limit=2"]).unwrap(),
            ("list_tasks", json!({"query":"--help","limit":2}))
        );
        for bad in ["--json=yes", "--help=no", "--limit=", "--query="] {
            assert!(request(&["task", "list", bad]).is_err());
        }
        assert!(request(&["task", "list", "--limit", "1", "--limit=1"]).is_err());
    }

    #[test]
    fn edits_and_status_changes_require_revision() {
        for action in ["update", "complete", "reopen", "delete", "restore"] {
            let mut args = vec!["task", action, "4", "--request-id", "key"];
            let mut expected = json!({"id":"4","request_id":"key","expected_revision":"rev"});
            if action == "update" {
                args.push("修订后的任务");
                expected["text"] = json!("修订后的任务");
            }
            assert!(request(&args).is_err());
            args.extend(["--revision", "rev"]);
            let (tool, data) = request(&args).unwrap();
            assert_eq!(tool, format!("{action}_task"));
            assert_eq!(data, expected);
        }
    }

    #[test]
    fn priority_and_tags_distinguish_batch_defaults_filters_and_edits() {
        assert_eq!(
            request(&[
                "task",
                "add-many",
                "a",
                "b",
                "--priority=high",
                "--tag",
                " A ",
                "--tag=测试",
                "--request-id=k"
            ])
            .unwrap(),
            (
                "create_tasks",
                json!({"tasks":[{"text":"a"},{"text":"b"}],"priority":"high","tags":["A","测试"],"request_id":"k"})
            )
        );
        assert_eq!(
            request(&[
                "task",
                "search",
                "事项",
                "--status=deleted",
                "--tag=A",
                "--priority=low"
            ])
            .unwrap(),
            (
                "search_tasks",
                json!({"query":"事项","status":"deleted","priority":"low","tag":"A"})
            )
        );
        assert_eq!(
            request(&[
                "task",
                "update",
                "1",
                "--clear-tags",
                "--revision=r",
                "--request-id=k"
            ])
            .unwrap(),
            (
                "update_task",
                json!({"id":"1","tags":[],"expected_revision":"r","request_id":"k"})
            )
        );
        let (_, update) =
            request(&["task", "update", "2", "--priority=normal", "--revision=r"]).unwrap();
        assert_eq!(update["priority"], "normal");
        assert!(update.get("tags").is_none() && update.get("text").is_none());
        let labels: Vec<_> = (1..=13).map(|i| format!("--tag={i}")).collect();
        let mut args = vec!["task", "add", "a"];
        args.extend(labels.iter().map(String::as_str));
        assert!(request(&args).is_err());
        args.pop();
        assert_eq!(
            request(&args).unwrap().1["tags"].as_array().unwrap().len(),
            12
        );
    }

    #[test]
    fn notes_preserve_multiline_content_and_support_character_pages() {
        assert_eq!(
            request(&["note", "list", "--query=工作", "--limit=10"]).unwrap(),
            ("list_notes", json!({"query":"工作","limit":10}))
        );
        assert_eq!(
            request(&["note", "search", "工作", "--offset=1"]).unwrap(),
            ("search_notes", json!({"query":"工作","offset":1}))
        );
        assert_eq!(
            request(&[
                "note",
                "get",
                "9007199254740993",
                "--offset=2000000",
                "--limit=50000"
            ])
            .unwrap(),
            (
                "get_note",
                json!({"id":"9007199254740993","offset":2000000,"limit":50000})
            )
        );
        assert_eq!(
            request(&[
                "note",
                "add",
                "工作",
                "--body",
                "内容\r\n📌\n",
                "--request-id=k"
            ])
            .unwrap(),
            (
                "create_note",
                json!({"title":"工作","body":"内容\r\n📌\n","request_id":"k"})
            )
        );
        assert_eq!(
            request(&[
                "note",
                "update",
                "2",
                "--title=新标题",
                "--body=",
                "--revision=r",
                "--request-id=k"
            ])
            .unwrap(),
            (
                "update_note",
                json!({"id":"2","title":"新标题","body":"","expected_revision":"r","request_id":"k"})
            )
        );
        assert_eq!(
            request(&[
                "note",
                "append",
                "2",
                "--revision=r",
                "--request-id=k",
                "--",
                "--help\n "
            ])
            .unwrap(),
            (
                "append_note",
                json!({"id":"2","text":"--help\n ","expected_revision":"r","request_id":"k"})
            )
        );
        assert!(
            request(&[
                "note",
                "add",
                &"中".repeat(200),
                "--body",
                &"📌".repeat(50_000)
            ])
            .is_ok()
        );
        assert!(request(&["note", "add", &"中".repeat(201)]).is_err());
        assert!(request(&["note", "add", "a", "--body", &"x".repeat(50_001)]).is_err());
    }

    #[test]
    fn reminder_times_use_milliseconds_and_the_desktop_calendar() {
        let due = timestamp("2028-02-29T15:00").unwrap();
        assert_eq!(reminders::format_local(due), "2028-02-29 15:00");
        assert_eq!(
            request(&[
                "reminder",
                "list",
                "--before=2028-02-29T15:00",
                "--limit=10",
                "--offset=2"
            ])
            .unwrap(),
            (
                "list_reminders",
                json!({"before":due,"limit":10,"offset":2})
            )
        );
        assert_eq!(
            request(&[
                "reminder",
                "set",
                "4",
                "--due-at=2028-02-29T15:00",
                "--early-at",
                &(due - 1).to_string(),
                "--early-note=材料",
                "--revision=r",
                "--request-id=k"
            ])
            .unwrap(),
            (
                "set_reminder",
                json!({"id":"4","due_at":due,"early_at":due-1,"early_note":"材料","expected_revision":"r","request_id":"k"})
            )
        );
        assert_eq!(
            request(&["reminder", "cancel", "4", "--revision=r", "--request-id=k"]).unwrap(),
            (
                "cancel_reminder",
                json!({"id":"4","expected_revision":"r","request_id":"k"})
            )
        );
        assert_eq!(
            request(&["today"]).unwrap(),
            ("get_today_summary", json!({}))
        );
        for invalid in [
            "",
            "-1",
            "+10",
            "253402300800000",
            "2027-02-29T15:00",
            "2028-02-29T24:00",
            "2028-02-29T15:00Z",
            "2028-0中29T15:00",
            "2028-02-29T15:60",
        ] {
            assert!(timestamp(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn unsupported_flags_and_missing_edit_fields_never_reach_ipc() {
        for args in [
            &["today", "--request-id=k"][..],
            &["today", "--limit=1"],
            &["task", "list", "--priority=none"],
            &["task", "list", "--tag=A", "--tag=B"],
            &["task", "add", "a", "--clear-tags"],
            &["task", "add", "a", "--tag= "],
            &["task", "add", "a", "--tag=a,b"],
            &["task", "add", "a", "--tag=工作，重复"],
            &["task", "add", "a", "--tag=a\tb"],
            &["task", "add", "a", "--tag=A", "--tag= a "],
            &[
                "task",
                "update",
                "1",
                "--clear-tags",
                "--tag=A",
                "--revision=r",
            ],
            &["task", "update", "1", "--revision=r"],
            &["note", "list", "--status=all"],
            &["note", "get", "1", "--limit=50001"],
            &["note", "get", "1", "--offset=2000001"],
            &["note", "get", "1", "--query=text"],
            &["note", "add", "two\nlines"],
            &["note", "update", "1", "--body=x"],
            &["note", "update", "1", "--revision=r"],
            &["note", "append", "1", "", "--revision=r"],
            &["note", "append", "1", "content"],
            &["reminder", "set", "1", "--revision=r"],
            &[
                "reminder",
                "set",
                "1",
                "--due-at=2",
                "--early-at=2",
                "--revision=r",
            ],
            &["reminder", "cancel", "1", "--due-at=2", "--revision=r"],
            &["reminder", "cancel", "1"],
        ] {
            assert!(request(args).is_err(), "{args:?}");
        }
        assert!(request(&["task", "add", "a", "--tag", &"测".repeat(33)]).is_err());
    }

    #[test]
    fn rejects_invalid_commands_before_calling_ipc() {
        for args in [
            &[][..],
            &["task", "add", "wrong", "arity"],
            &["task", "add", " "],
            &["task", "add", "A\nB"],
            &["task", "add", "A", "--request-id", "bad key"],
            &["task", "add", "A", "--limit", "2"],
            &["task", "add", "A", "--revision", "old"],
            &["task", "add-many"],
            &["task", "get", "01"],
            &["task", "get", "0"],
            &["task", "get", "18446744073709551616"],
            &["task", "search", "a", "--query", "b"],
            &["task", "list", "--unknown"],
            &["task", "list", "--status", "archived"],
            &["task", "list", "--limit", "0"],
            &["task", "list", "--limit", "101"],
            &["task", "list", "--offset", "100001"],
            &["task", "list", "--offset", "-1"],
            &["task", "list", "--limit", "1", "--limit", "2"],
            &["task", "list", "--data-dir", "--json"],
            &["task", "list", "--request-id", "key"],
            &["task", "list", "--data-dir", "first", "--data-dir", "other"],
            &["task", "list", "--query"],
        ] {
            assert!(request(args).is_err(), "{args:?}");
        }
        let mut batch = vec!["task", "add-many"];
        batch.extend(["x"; 100]);
        assert!(request(&batch).is_ok());
        batch.push("x");
        assert!(request(&batch).is_err());
        assert!(request(&["task", "add", &"📌".repeat(10000)]).is_ok());
        assert!(request(&["task", "add", &"字".repeat(10001)]).is_err());
    }
}
