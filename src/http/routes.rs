//! Translate REST resources into the same commands as CLI/MCP. Authorization,
//! revision checks, idempotency and all mutations remain in the desktop.
use serde::de::{self, Deserialize, Deserializer, MapAccess, Visitor};
use serde_json::{Map, Value, json};
use std::fmt;

type Error = (u16, &'static str);
type Fields = Map<String, Value>;
const NOT_FOUND: Error = (404, "未找到此接口");
const BAD_QUERY: Error = (400, "查询参数无效，请检查参数名、重复参数和 UTF-8 编码");

pub(super) fn route(method: &str, target: &str, body: &[u8]) -> Result<Value, Error> {
    if target.contains('#') || target.chars().any(|c| c.is_control() || c == ' ') {
        return Err((400, "请求目标无效"));
    }
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (target, None),
    };
    // The fixed ASCII path grammar needs no decoding or normalization. In
    // particular, an escaped separator must never change the target resource.
    let parts = path
        .strip_prefix("/api/v1/")
        .ok_or(NOT_FOUND)?
        .split('/')
        .collect::<Vec<_>>();
    let (id, methods): (Option<&str>, &[(&str, &str)]) = match parts.as_slice() {
        ["tasks"] => (None, &[("GET", "list_tasks"), ("POST", "create_task")]),
        ["tasks", "batch"] => (None, &[("POST", "create_tasks")]),
        ["tasks", id] => (
            Some(id),
            &[
                ("GET", "get_task"),
                ("PATCH", "update_task"),
                ("DELETE", "delete_task"),
            ],
        ),
        ["tasks", id, "complete"] => (Some(id), &[("POST", "complete_task")]),
        ["tasks", id, "reopen"] => (Some(id), &[("POST", "reopen_task")]),
        ["tasks", id, "restore"] => (Some(id), &[("POST", "restore_task")]),
        ["notes"] => (None, &[("GET", "list_notes"), ("POST", "create_note")]),
        ["notes", id] => (Some(id), &[("GET", "get_note"), ("PATCH", "update_note")]),
        ["notes", id, "append"] => (Some(id), &[("POST", "append_note")]),
        ["reminders"] => (None, &[("GET", "list_reminders")]),
        ["tasks", id, "reminder"] => (
            Some(id),
            &[("PUT", "set_reminder"), ("DELETE", "cancel_reminder")],
        ),
        ["today"] => (None, &[("GET", "get_today_summary")]),
        ["agent", "tasks"] => (None, &[("GET", "list_agent_tasks")]),
        ["tasks", id, "claim"] => (Some(id), &[("POST", "claim_task")]),
        ["tasks", id, "progress"] => (Some(id), &[("POST", "update_progress")]),
        ["tasks", id, "blocker"] => (Some(id), &[("POST", "report_blocker")]),
        ["tasks", id, "submit"] => (Some(id), &[("POST", "submit_result")]),
        ["tasks", id, "review"] => (Some(id), &[("POST", "request_review")]),
        ["tasks", id, "release"] => (Some(id), &[("POST", "release_task")]),
        _ => return Err(NOT_FOUND),
    };
    if let Some(id) = id
        && (id.starts_with('0')
            || !id.bytes().all(|b| b.is_ascii_digit())
            || id.parse::<u64>().is_err())
    {
        return Err((400, "路径中的 ID 须为正十进制整数"));
    }
    let (_, tool) = methods
        .iter()
        .find(|(verb, _)| *verb == method)
        .ok_or((405, "此接口不支持该 HTTP 方法"))?;
    let mut args = if method == "GET" {
        if !body.is_empty() {
            return Err((400, "GET 请求不可携带正文"));
        }
        query_fields(tool, query)?
    } else {
        if query.is_some() {
            return Err((400, "请只在 JSON 正文中提交写入参数"));
        }
        write_fields(tool, body, id.is_some())?
    };
    if let Some(id) = id {
        args.insert("id".into(), Value::from(id));
    }
    let tool = match (*tool, args.contains_key("query")) {
        ("list_tasks", true) => "search_tasks",
        ("list_notes", true) => "search_notes",
        (name, _) => name,
    };
    Ok(json!({"tool":tool,"arguments":args}))
}

fn decode(input: &str) -> Result<String, Error> {
    let mut chars = input.bytes();
    let mut bytes = Vec::with_capacity(input.len());
    let hex = |b: u8| (b as char).to_digit(16).map(|n| n as u8).ok_or(BAD_QUERY);
    while let Some(byte) = chars.next() {
        bytes.push(match byte {
            b'+' => b' ',
            b'%' => {
                hex(chars.next().ok_or(BAD_QUERY)?)? * 16 + hex(chars.next().ok_or(BAD_QUERY)?)?
            }
            _ => byte,
        });
    }
    let text = String::from_utf8(bytes).map_err(|_| BAD_QUERY)?;
    if text.is_empty() || text.chars().any(char::is_control) {
        return Err(BAD_QUERY);
    }
    Ok(text)
}

fn query_fields(tool: &str, query: Option<&str>) -> Result<Fields, Error> {
    let mut fields = Fields::new();
    let Some(query) = query else {
        return Ok(fields);
    };
    let allowed: &[&str] = match tool {
        "list_tasks" => &["query", "status", "priority", "tag", "limit", "offset"],
        "list_notes" => &["query", "limit", "offset"],
        "get_note" => &["limit", "offset"],
        "list_reminders" => &["before", "limit", "offset"],
        "list_agent_tasks" => &["assignee", "status", "limit", "offset"],
        _ => &[],
    };
    for pair in query.split('&') {
        let (name, value) = pair.split_once('=').ok_or(BAD_QUERY)?;
        let name = decode(name)?;
        if !allowed.contains(&name.as_str()) || fields.contains_key(&name) {
            return Err(BAD_QUERY);
        }
        let value = decode(value)?;
        let value = match name.as_str() {
            "limit" | "offset" | "before" => {
                if !value.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(BAD_QUERY);
                }
                Value::from(value.parse::<u64>().map_err(|_| BAD_QUERY)?)
            }
            _ => Value::String(value),
        };
        fields.insert(name, value);
    }
    Ok(fields)
}

// Deserializing directly to Value would silently accept two different
// request IDs, revisions or texts. Check keys before collecting each object,
// including individual tasks in the only supported nested structure.
struct Object<const BATCH_ITEM: bool>(Fields);
impl<'de, const BATCH_ITEM: bool> Deserialize<'de> for Object<BATCH_ITEM> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Reader<const ITEM: bool>;
        impl<'de, const ITEM: bool> Visitor<'de> for Reader<ITEM> {
            type Value = Object<ITEM>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object without duplicate keys")
            }
            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut fields = Fields::new();
                while let Some(name) = map.next_key::<String>()? {
                    if fields.contains_key(&name) {
                        return Err(de::Error::custom("duplicate field"));
                    }
                    let value = if ITEM {
                        if name != "text" {
                            return Err(de::Error::custom("batch item accepts text only"));
                        }
                        Value::String(map.next_value()?)
                    } else if name == "tasks" {
                        let tasks = map.next_value::<Vec<Object<true>>>()?;
                        Value::Array(
                            tasks
                                .into_iter()
                                .map(|task| Value::Object(task.0))
                                .collect(),
                        )
                    } else {
                        map.next_value::<Value>()?
                    };
                    fields.insert(name, value);
                }
                Ok(Object(fields))
            }
        }
        deserializer.deserialize_map(Reader::<BATCH_ITEM>)
    }
}

fn write_fields(tool: &str, body: &[u8], edit: bool) -> Result<Fields, Error> {
    let Object::<false>(fields) =
        serde_json::from_slice(body).map_err(|_| (400, "请提供有效的 JSON 对象，字段不可重复"))?;
    let allowed: &[&str] = match tool {
        "create_task" | "update_task" => &["text", "tags", "priority"],
        "create_tasks" => &["tasks", "tags", "priority"],
        "create_note" | "update_note" => &["title", "body"],
        "append_note" => &["text"],
        "set_reminder" => &["due_at", "early_at", "early_note"],
        "claim_task" => &["claim_token", "assignee", "lease_seconds"],
        "update_progress" => &["claim_token", "progress", "message"],
        "report_blocker" => &["claim_token", "message"],
        "submit_result" => &["claim_token", "result"],
        "request_review" | "release_task" => &["claim_token"],
        _ => &[],
    };
    for (name, value) in &fields {
        if value.is_null()
            || !(name == "request_id"
                || (edit && name == "expected_revision")
                || allowed.contains(&name.as_str()))
        {
            return Err((400, "请省略空值、路径 ID 和此接口不支持的字段"));
        }
    }
    let missing = |key: &str| {
        fields
            .get(key)
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
    };
    if missing("request_id") || (edit && missing("expected_revision")) {
        return Err((
            400,
            "写入须提供 request_id，修改已有对象还须提供 expected_revision",
        ));
    }
    Ok(fields)
}

pub(super) fn status(reply: &Value) -> u16 {
    if reply["success"] == true {
        return 200;
    }
    match reply["error"]["code"].as_str() {
        Some("invalid_arguments") => 400,
        Some("permission_denied" | "declined") => 403,
        Some("not_found") => 404,
        Some(
            "request_conflict" | "revision_conflict" | "workflow_locked" | "workflow_conflict"
            | "busy" | "capacity",
        ) => 409,
        Some("rate_limited") => 429,
        Some("unavailable") => 503,
        Some("timeout") => 504,
        _ => 500,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_every_read_and_decodes_parameters_once() {
        for (target, tool, args) in [
            (
                "tasks?priority=high&tag=%E5%8F%91%E5%B8%83&status=pending&limit=20&offset=3",
                "list_tasks",
                json!({"priority":"high","tag":"发布","status":"pending","limit":20,"offset":3}),
            ),
            (
                "tasks?query=C%2B%2B+%26+Rust%3D%2520",
                "search_tasks",
                json!({"query":"C++ & Rust=%20"}),
            ),
            (
                "tasks/9007199254740993",
                "get_task",
                json!({"id":"9007199254740993"}),
            ),
            ("notes", "list_notes", json!({})),
            (
                "notes?query=%F0%9F%93%8C",
                "search_notes",
                json!({"query":"📌"}),
            ),
            (
                "notes/43?limit=50000&offset=4",
                "get_note",
                json!({"id":"43","limit":50000,"offset":4}),
            ),
            (
                "reminders?before=1970000000123",
                "list_reminders",
                json!({"before":1970000000123_u64}),
            ),
            ("today", "get_today_summary", json!({})),
            (
                "agent/tasks?assignee=QA+Bot&status=review",
                "list_agent_tasks",
                json!({"assignee":"QA Bot","status":"review"}),
            ),
        ] {
            let actual = route("GET", &format!("/api/v1/{target}"), b"").unwrap();
            assert_eq!(actual, json!({"tool":tool,"arguments":args}));
        }
    }

    #[test]
    fn routes_all_writes_and_injects_only_the_path_id() {
        for (method, target, tool, mut args) in [
            (
                "POST",
                "tasks",
                "create_task",
                json!({"text":"回归","priority":"normal","tags":["测试"]}),
            ),
            (
                "POST",
                "tasks/batch",
                "create_tasks",
                json!({"tasks":[{"text":"test"}]}),
            ),
            ("PATCH", "tasks/7", "update_task", json!({"tags":[]})),
            ("DELETE", "tasks/7", "delete_task", json!({})),
            ("POST", "tasks/7/complete", "complete_task", json!({})),
            ("POST", "tasks/7/reopen", "reopen_task", json!({})),
            ("POST", "tasks/7/restore", "restore_task", json!({})),
            (
                "POST",
                "notes",
                "create_note",
                json!({"title":"测试","body":"正文"}),
            ),
            ("PATCH", "notes/7", "update_note", json!({"body":""})),
            (
                "POST",
                "notes/7/append",
                "append_note",
                json!({"text":"\n记录"}),
            ),
            (
                "PUT",
                "tasks/7/reminder",
                "set_reminder",
                json!({"due_at":30,"early_at":10,"early_note":"提示"}),
            ),
            ("DELETE", "tasks/7/reminder", "cancel_reminder", json!({})),
            (
                "POST",
                "tasks/7/claim",
                "claim_task",
                json!({"assignee":"QA","lease_seconds":600}),
            ),
            (
                "POST",
                "tasks/7/progress",
                "update_progress",
                json!({"progress":10,"message":"启动"}),
            ),
            (
                "POST",
                "tasks/7/blocker",
                "report_blocker",
                json!({"message":"等待"}),
            ),
            (
                "POST",
                "tasks/7/submit",
                "submit_result",
                json!({"result":"通过"}),
            ),
            ("POST", "tasks/7/review", "request_review", json!({})),
            ("POST", "tasks/7/release", "release_task", json!({})),
        ] {
            args["request_id"] = json!("r1");
            let edit = target.contains("/7");
            if edit {
                args["expected_revision"] = json!("revision");
            }
            if matches!(
                tool,
                "claim_task"
                    | "update_progress"
                    | "report_blocker"
                    | "submit_result"
                    | "request_review"
                    | "release_task"
            ) {
                args["claim_token"] = json!("x".repeat(32));
            }
            let actual = route(
                method,
                &format!("/api/v1/{target}"),
                &serde_json::to_vec(&args).unwrap(),
            )
            .unwrap();
            if edit {
                args["id"] = json!("7");
            }
            assert_eq!(actual, json!({"tool":tool,"arguments":args}));
        }
    }

    #[test]
    fn rejects_noncanonical_paths_verbs_and_query_smuggling() {
        for target in [
            "tasks/0",
            "tasks/01",
            "tasks/+2",
            "tasks/18446744073709551616",
            "tasks/%2f7",
            "tasks/../notes",
            "tasks/..",
            "tasks/%2e%2e/notes",
            "tasks//7",
            "tasks/7#fragment",
            "tasks/7?foo=bar",
            "notes/7?id=7",
            "tasks?query=",
            "tasks?query=a&query=b",
            "tasks?limit=1&%6Cimit=3",
            "notes?query=%ff",
            "notes?query=%",
            "tasks?query=%2",
            "tasks?query=%xy",
            "tasks?query=%0D%0A",
            "tasks?query=%00",
            "tasks?limit=-1",
            "notes?offset=+1",
            "today?limit=1",
            "agent/tasks?claim_token=secret",
            "tasks?token=secret",
            "reminders?before=1&",
            "notes?tags=test",
            "tasks?status",
            "tasks?limit=18446744073709551616",
        ] {
            assert!(
                route("GET", &format!("/api/v1/{target}"), b"").is_err(),
                "{target}"
            );
        }
        assert_eq!(
            route("POST", "/api/v1/tasks/1/approve", b"{}")
                .unwrap_err()
                .0,
            404
        );
        assert_eq!(
            route("DELETE", "/api/v1/notes/1", b"{}").unwrap_err().0,
            405
        );
        assert_eq!(route("GET", "/api/v1/tasks", b"{}").unwrap_err().0, 400);
        assert!(
            route(
                "POST",
                "/api/v1/tasks?token=secret",
                br#"{"request_id":"req","text":"x"}"#
            )
            .is_err()
        );
    }

    #[test]
    fn rejects_ambiguous_bodies_before_dispatch() {
        for body in [
            "",
            "[]",
            "true",
            "{",
            "{}",
            r#"{"request_id":"r"}"#,
            r#"{"request_id":"r","expected_revision":"v","id":"1"}"#,
            r#"{"request_id":"r","expected_revision":"v","id":"2"}"#,
            r#"{"request_id":"r","expected_revision":"v","text":null}"#,
            r#"{"request_id":"r","expected_revision":"v","assignee":"QA"}"#,
            r#"{"request_id":"r","expected_revision":"v","text":"hi","te\u0078t":"bye"}"#,
            r#"{"request_id":"r","request_id":"r2","expected_revision":"v","text":"x"}"#,
            r#"{"request_id":"r","expected_revision":"v","text":"x"}{}"#,
        ] {
            assert_eq!(
                route("PATCH", "/api/v1/tasks/1", body.as_bytes())
                    .unwrap_err()
                    .0,
                400
            );
        }
        for body in [
            r#"{"request_id":"r","tasks":[{"text":"x","text":"y"}]}"#,
            r#"{"request_id":"r","tasks":[["x"]]}"#,
            r#"{"request_id":"r","tasks":[{"text":"x","id":"1"}]}"#,
        ] {
            assert!(route("POST", "/api/v1/tasks/batch", body.as_bytes()).is_err());
        }
    }

    #[test]
    fn maps_business_errors_and_fails_closed_on_unrecognized_replies() {
        assert_eq!(status(&json!({"success":true,"replayed":true})), 200);
        assert_eq!(status(&Value::Null), 500);
        for (code, expected) in [
            ("invalid_arguments", 400),
            ("permission_denied", 403),
            ("declined", 403),
            ("not_found", 404),
            ("revision_conflict", 409),
            ("workflow_locked", 409),
            ("request_conflict", 409),
            ("workflow_conflict", 409),
            ("busy", 409),
            ("rate_limited", 429),
            ("save_failed", 500),
            ("unavailable", 503),
            ("timeout", 504),
        ] {
            assert_eq!(
                status(&json!({"success":false,"error":{"code":code}})),
                expected
            );
        }
    }
}
