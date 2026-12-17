//! Scriptable task commands. Only the desktop process may open the database.
use litelist::client;
use serde_json::{Value, json};
use std::{
    env,
    ffi::OsString,
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
};

const HELP: &str = "\
LiteList CLI — 使用正在运行的 LiteList 桌面程序。请先在「Agent 接口」中开启 CLI 权限。

litelist-cli [--data-dir PATH] [--json] task COMMAND
  list [--status pending|completed|all] [--query TEXT] [--limit N] [--offset N]
  search TEXT [--status pending|completed|all] [--limit N] [--offset N]
  get ID
  add TEXT
  add-many TEXT [TEXT ...]
  update ID TEXT --revision TOKEN
  complete ID --revision TOKEN
  reopen ID --revision TOKEN

查询默认返回前 20 条待办。用 next_offset 继续翻页。ID 和 revision 取自查询结果。
每次写入可指定 --request-id KEY，默认自动生成。重试时沿用相同的 KEY 和参数。
每个 TEXT 是一个单独的参数。带空格请加引号，开头为 - 时请放在 -- 之后。
选项值以 - 开头时可写成 --query=--help 等形式。
例如 litelist-cli task add-many --request-id plan-1 \"学习 WinDbg\" \"复查性能\"

任务结果和错误在标准输出中各占一行 JSON。退出码 0 成功，1 请求失败，2 参数错误。
--help / -h 显示帮助，--version / -V 显示版本。";

#[derive(Default)]
struct Options {
    dir: Option<PathBuf>,
    status: Option<String>,
    query: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
    revision: Option<String>,
    request_id: Option<String>,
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

fn text(value: &str) -> Result<&str, String> {
    if value.trim().is_empty()
        || value.contains(['\r', '\n', '\0'])
        || value.chars().count() > 10_000
    {
        return Err("需要 1 到 10000 个字符的非空单行文本".into());
    }
    Ok(value)
}

fn task_id(id: &str) -> Result<&str, String> {
    if !id
        .parse::<u64>()
        .is_ok_and(|n| n != 0 && n.to_string() == id)
    {
        return Err("ID 应为正十进制整数".into());
    }
    Ok(id)
}

fn number(flag: &str, value: &str, min: usize, max: usize) -> Result<usize, String> {
    value
        .parse()
        .ok()
        .filter(|n| (min..=max).contains(n) && value.bytes().all(|b| b.is_ascii_digit()))
        .ok_or_else(|| format!("{flag} 需要 {min} 到 {max} 之间的整数"))
}

impl Options {
    fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Self, String> {
        let mut result = Self::default();
        let mut args = args.into_iter();
        let mut seen = std::collections::HashSet::new();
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
                "--data-dir" | "--query" | "--limit" | "--offset" | "--status" | "--revision"
                | "--request-id" => {
                    if !seen.insert(flag.to_owned()) {
                        return Err(format!("{flag} 不能重复指定"));
                    }
                    let raw = match inline {
                        Some(value) => Some(OsString::from(value)),
                        None => args
                            .next()
                            .filter(|v| !v.to_string_lossy().starts_with('-')),
                    }
                    .filter(|v| !v.is_empty())
                    .ok_or_else(|| format!("{flag} 缺少参数值"))?;
                    if flag == "--data-dir" {
                        result.dir = Some(raw.into());
                        continue;
                    }
                    let value = utf8(raw)?;
                    match flag {
                        "--limit" => result.limit = Some(number(flag, &value, 1, 100)?),
                        "--offset" => result.offset = Some(number(flag, &value, 0, 100_000)?),
                        "--status" if matches!(value.as_str(), "pending" | "completed" | "all") => {
                            result.status = Some(value)
                        }
                        "--status" => return Err("--status 应为 pending、completed 或 all".into()),
                        "--query" => result.query = Some(value),
                        "--revision" => result.revision = Some(value),
                        "--request-id"
                            if value.len() <= 96
                                && value
                                    .bytes()
                                    .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b)) =>
                        {
                            result.request_id = Some(value)
                        }
                        "--request-id" => {
                            return Err("--request-id 应为 1 到 96 个英文字母、数字或 -_.:".into());
                        }
                        _ => unreachable!(),
                    }
                }
                _ if word.starts_with('-') => {
                    return Err(format!("未知选项 {word}。若是任务文本，请在其前放置 --"));
                }
                _ => result.words.push(word),
            }
        }
        Ok(result)
    }

    fn request(&self) -> Result<(&'static str, Value), String> {
        let [group, command, args @ ..] = self.words.as_slice() else {
            return Err("缺少命令，请查看 --help".into());
        };
        if group != "task" {
            return Err("仅支持 task 命令，请查看 --help".into());
        }
        if matches!(command.as_str(), "list" | "search" | "get") && self.request_id.is_some() {
            return Err("--request-id 仅用于写入".into());
        }
        let edits_task = matches!(command.as_str(), "update" | "complete" | "reopen");
        if !edits_task && self.revision.is_some() {
            return Err("--revision 仅用于修改已有任务".into());
        }
        if matches!(command.as_str(), "list" | "search") {
            let (tool, query) = match (command.as_str(), args, &self.query) {
                ("list", [], query) => ("list_tasks", query.as_ref()),
                ("search", [query], None) => ("search_tasks", Some(query)),
                _ => return Err("请使用 task list [--query TEXT] 或 task search TEXT".into()),
            };
            let mut data = json!({});
            if let Some(query) = query {
                data["query"] = json!(text(query)?);
            }
            if let Some(status) = &self.status {
                data["status"] = json!(status);
            }
            if let Some(limit) = self.limit {
                data["limit"] = json!(limit);
            }
            if let Some(offset) = self.offset {
                data["offset"] = json!(offset);
            }
            return Ok((tool, data));
        }
        if self.status.is_some()
            || self.query.is_some()
            || self.limit.is_some()
            || self.offset.is_some()
        {
            return Err("筛选和分页选项仅用于 list 或 search".into());
        }

        let (tool, mut data) = match (command.as_str(), args) {
            ("get", [id]) => return Ok(("get_task", json!({"id":task_id(id)?}))),
            ("add", [item]) => ("create_task", json!({"text":text(item)?})),
            ("add-many", items) => {
                if !(1..=100).contains(&items.len()) {
                    return Err("add-many 每次需要 1 到 100 条任务".into());
                }
                let tasks = items
                    .iter()
                    .map(|s| text(s).map(|t| json!({"text":t})))
                    .collect::<Result<Vec<_>, _>>()?;
                ("create_tasks", json!({"tasks":tasks}))
            }
            ("update", [id, item]) => (
                "update_task",
                json!({"id":task_id(id)?, "text":text(item)?}),
            ),
            ("complete", [id]) => ("complete_task", json!({"id":task_id(id)?})),
            ("reopen", [id]) => ("reopen_task", json!({"id":task_id(id)?})),
            _ => return Err("未知任务命令或参数数量不正确，请查看 --help".into()),
        };
        if edits_task {
            let token = self
                .revision
                .as_deref()
                .filter(|v| !v.trim().is_empty())
                .ok_or("请先查询任务，并用 --revision 指定查询结果中的 revision")?;
            data["expected_revision"] = json!(token);
        }
        data["request_id"] = json!(self.request_id.clone().unwrap_or_else(client::request_id));
        Ok((tool, data))
    }
}

fn run(args: impl IntoIterator<Item = OsString>) -> Result<(ExitCode, String), String> {
    let options = Options::parse(args)?;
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
    let (tool, params) = options.request()?;
    let response = match client::data_dir(options.dir) {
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
        for action in ["update", "complete", "reopen"] {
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
