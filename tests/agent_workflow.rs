//! Black-box test of the actual three Windows binaries in an isolated profile.
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpStream,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};

const DESKTOP: &str = env!("CARGO_BIN_EXE_litelist");
const CLI: &str = env!("CARGO_BIN_EXE_litelist-cli");
const MCP: &str = env!("CARGO_BIN_EXE_litelist-mcp");

struct Profile(PathBuf);
impl Profile {
    fn new() -> Self {
        let dir =
            std::env::temp_dir().join(format!("LiteList 接口 {}", litelist::client::request_id()));
        fs::create_dir(&dir).unwrap();
        let doc = json!({
            "version":2,"next_id":1,"tasks":[],
            "settings":{"collapsed":true,"topmost":false,"draft":"private draft"},
            "notes":[{"id":1,"visible":false,"body":"private note"}]
        });
        fs::write(dir.join("state.json"), doc.to_string()).unwrap();
        Self(dir)
    }
    fn read(&self) -> Value {
        serde_json::from_slice(&fs::read(self.0.join("state.json")).unwrap()).unwrap()
    }
    fn start(&self, flags: &[&str]) -> Desktop<'_> {
        self.with_token(flags, "")
    }
    fn with_token(&self, flags: &[&str], token: &str) -> Desktop<'_> {
        let ready = self.0.join("startup-diagnostics.txt");
        if ready.exists() {
            fs::remove_file(&ready).unwrap();
        }
        let child = Command::new(DESKTOP)
            .env("LITELIST_HTTP_TOKEN", token)
            .arg("--data-dir")
            .arg(&self.0)
            .arg("--test-window")
            .args(flags)
            .spawn()
            .unwrap();
        let mut app = Desktop {
            dir: &self.0,
            child,
        };
        let start = Instant::now();
        while !fs::read_to_string(&ready)
            .unwrap_or_default()
            .contains("http_port=")
        {
            assert!(
                app.child.try_wait().unwrap().is_none(),
                "desktop exited before startup"
            );
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "desktop startup timed out"
            );
            sleep(Duration::from_millis(30));
        }
        app
    }
    fn cli(&self, args: &[&str]) -> Value {
        self.command("task", args)
    }
    fn command(&self, group: &str, args: &[&str]) -> Value {
        let output = Command::new(CLI)
            .arg("--data-dir")
            .arg(&self.0)
            .args(["--json", group])
            .args(args)
            .output()
            .unwrap();
        let value: Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|err| panic!("{err}: {output:?}"));
        assert_eq!(output.status.success(), value["success"], "{value}");
        value
    }
    fn race(&self, group: &str, commands: [&[&str]; 2]) -> [Value; 2] {
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            commands
                .map(|args| {
                    scope.spawn(|| {
                        barrier.wait();
                        self.command(group, args)
                    })
                })
                .map(|worker| worker.join().unwrap())
        })
    }
    fn mcp(&self, flags: &[&str], requests: &[Value]) -> Vec<Value> {
        let mut child = Command::new(MCP)
            .arg("--data-dir")
            .arg(&self.0)
            .args(flags)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        writeln!(input,"{}",json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{
            "protocolVersion":"2025-11-25","clientInfo":{"name":"test","version":"1"},"capabilities":{}
        }})).unwrap();
        writeln!(
            input,
            "{}",
            json!({"jsonrpc":"2.0","method":"notifications/initialized"})
        )
        .unwrap();
        writeln!(
            input,
            "{}",
            json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})
        )
        .unwrap();
        for (i, params) in requests.iter().enumerate() {
            writeln!(
                input,
                "{}",
                json!({"jsonrpc":"2.0","id":i+2,"method":"tools/call","params":params})
            )
            .unwrap();
        }
        drop(input);
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(!stdout.contains("private note") && !stdout.contains("private draft"));
        let replies: Vec<Value> = stdout
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(replies.len(), requests.len() + 2, "{stdout}");
        for (i, reply) in replies.iter().enumerate() {
            assert_eq!(reply["id"], i, "{stdout}");
        }
        assert_eq!(replies[0]["result"]["protocolVersion"], "2025-11-25");
        replies
    }
}
impl Drop for Profile {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
struct Desktop<'a> {
    dir: &'a Path,
    child: Child,
}
impl Drop for Desktop<'_> {
    fn drop(&mut self) {
        let _ = Command::new(DESKTOP)
            .arg("--data-dir")
            .arg(self.dir)
            .arg("--quit")
            .status();
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            if let Ok(Some(result)) = self.child.try_wait() {
                if !std::thread::panicking() {
                    assert!(result.success());
                }
                return;
            }
            sleep(Duration::from_millis(40));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        assert!(std::thread::panicking(), "test desktop did not exit");
    }
}

#[test]
fn cli_and_mcp_share_the_desktop_writer() {
    let p = Profile::new();
    let batch = [
        "add-many",
        "检查交付",
        "review README",
        "--request-id",
        "batch-001",
    ];
    let mcp_create =
        json!({"name":"create_task","arguments":{"text":"来自 MCP","request_id":"mcp-1"}});
    {
        let _app = p.start(&[]);
        assert_eq!(p.cli(&["list"])["error"]["code"], "unavailable");
    }
    {
        let _app = p.start(&["--cli-access", "write", "--mcp-access", "read"]);
        let receipt = p.cli(&batch);
        assert_eq!(receipt["state"], "saved", "{receipt}");
        assert_eq!(receipt["data"]["ids"], json!(["1", "2"]));
        assert_eq!(p.read()["tasks"][0]["text"], "检查交付");
        let replies = p.mcp(
            &[],
            &[
                json!({"name":"list_tasks","arguments":{}}),
                mcp_create.clone(),
            ],
        );
        assert_eq!(replies[1]["result"]["tools"].as_array().unwrap().len(), 27);
        let first = &replies[2]["result"]["structuredContent"]["data"]["tasks"][0];
        assert_eq!(first["text"], "检查交付", "{replies:?}");
        assert_eq!(
            replies[3]["result"]["structuredContent"]["error"]["code"],
            "permission_denied"
        );
        let revision = first["revision"].as_str().unwrap();
        let update = p.cli(&["update", "1", "完成交付", "--revision", revision]);
        assert_eq!(update["state"], "saved", "{update}");
        assert!(update["request_id"].is_string());
        assert_eq!(
            p.cli(&["complete", "1", "--revision", revision])["error"]["code"],
            "revision_conflict"
        );
        let task = p.cli(&["get", "1"]);
        let reply = p.cli(&[
            "complete",
            "1",
            "--revision",
            task["data"]["task"]["revision"].as_str().unwrap(),
        ]);
        assert_eq!(reply["state"], "saved", "{reply}");
        assert_eq!(
            p.cli(&["search", "交付", "--status", "completed"])["data"]["tasks"][0]["id"],
            "1"
        );
    }
    {
        let _app = p.start(&["--cli-access", "write", "--mcp-access", "write"]);
        assert_eq!(p.cli(&batch)["replayed"], true);
        assert_eq!(
            p.cli(&["add", "other", "--request-id", "batch-001"])["error"]["code"],
            "request_conflict"
        );
        let restricted = p.mcp(&["--read-only"], std::slice::from_ref(&mcp_create));
        assert_eq!(
            restricted[1]["result"]["tools"].as_array().unwrap().len(),
            9
        );
        assert!(restricted[2]["error"].is_object());
        let task = p.cli(&["get", "1"]);
        let replies = p.mcp(
            &[],
            &[
                mcp_create.clone(),
                mcp_create,
                json!({"name":"reopen_task","arguments":{"id":"1","request_id":"reopen-1",
                "expected_revision":task["data"]["task"]["revision"]}}),
            ],
        );
        assert_eq!(
            replies[2]["result"]["structuredContent"]["state"], "saved",
            "{replies:?}"
        );
        assert_eq!(replies[3]["result"]["structuredContent"]["replayed"], true);
        assert_eq!(replies[4]["result"]["isError"], false);
        assert_eq!(
            p.cli(&["list"])["data"]["tasks"].as_array().unwrap().len(),
            3
        );
    }
    let doc = p.read();
    assert_eq!(doc["tasks"][2]["text"], "来自 MCP");
    assert_eq!(doc["notes"][0]["body"], "private note");
    assert_eq!(doc["settings"]["draft"], "private draft");
    assert_eq!(doc["agent_receipts"].as_array().unwrap().len(), 5);
}

#[test]
fn granular_permissions_notes_reminders_and_restore() {
    let p = Profile::new();
    {
        let _app = p.start(&["--cli-access", "write", "--cli-no-status", "--cli-no-edits"]);
        let created = p.cli(&["add", "检查追踪", "--tag", "Windows", "--priority", "high"]);
        assert_eq!(created["state"], "saved", "{created}");
        let task = p.cli(&["get", "1"]);
        let rev = task["data"]["task"]["revision"].as_str().unwrap();
        assert!(task["data"]["task"].get("reminder").is_none());
        for denied in [
            p.cli(&["delete", "1", "--revision", rev]),
            p.cli(&["complete", "1", "--revision", rev]),
            p.cli(&["update", "1", "覆盖", "--revision", rev]),
            p.cli(&["list", "--status", "deleted"]),
            p.command("note", &["list"]),
            p.command("today", &[]),
            p.command("reminder", &["list"]),
        ] {
            assert_eq!(denied["error"]["code"], "permission_denied", "{denied}");
        }
    }
    {
        let _app = p.start(&[
            "--cli-access",
            "write",
            "--cli-allow-delete",
            "--cli-reminders",
            "write",
            "--cli-notes",
            "write",
            "--mcp-notes",
            "write",
        ]);
        let page = p.cli(&["list", "--tag", "windows", "--priority", "high"]);
        let task = &page["data"]["tasks"][0];
        assert_eq!(task["source"], "cli", "{page}");
        let rev = task["revision"].as_str().unwrap();
        let set = p.command(
            "reminder",
            &[
                "set",
                "1",
                "--due-at",
                "2035-12-24T18:30",
                "--revision",
                rev,
            ],
        );
        assert_eq!(set["state"], "saved", "{set}");
        assert_eq!(p.command("today", &[])["data"]["pending"], 1);
        assert_eq!(
            p.command("reminder", &["list"])["data"]["reminders"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            p.cli(&["delete", "1", "--revision", rev])["error"]["code"],
            "revision_conflict"
        );
        for action in ["cancel", "delete", "restore"] {
            let item = if action == "restore" {
                p.cli(&["list", "--status", "deleted"])["data"]["tasks"][0].clone()
            } else {
                p.cli(&["get", "1"])["data"]["task"].clone()
            };
            let reply = p.command(
                if action == "cancel" {
                    "reminder"
                } else {
                    "task"
                },
                &[
                    action,
                    "1",
                    "--revision",
                    item["revision"].as_str().unwrap(),
                ],
            );
            assert_eq!(reply["state"], "saved", "{reply}");
        }
        let note = p.command("note", &["add", "实验", "--body", "第一行"]);
        assert_eq!(note["data"]["ids"], json!(["2"]), "{note}");
        let item = p.command("note", &["get", "2"]);
        let rev = item["data"]["note"]["revision"].as_str().unwrap();
        let replies=p.mcp(&[],&[json!({"name":"append_note","arguments":{"id":"2","expected_revision":rev,"text":"\n第二行","request_id":"append-test"}}),json!({"name":"list_tasks","arguments":{}})]);
        assert_eq!(
            replies[2]["result"]["structuredContent"]["state"], "saved",
            "{replies:?}"
        );
        assert_eq!(
            replies[3]["result"]["structuredContent"]["error"]["code"],
            "permission_denied"
        );
        assert_eq!(
            p.command(
                "note",
                &["update", "2", "--title", "旧标题", "--revision", rev]
            )["error"]["code"],
            "revision_conflict"
        );
    }
    {
        let _app = p.start(&[
            "--cli-notes",
            "read",
            "--cli-access",
            "read",
            "--cli-reminders",
            "read",
        ]);
        assert_eq!(
            p.command("note", &["search", "第二行"])["data"]["notes"][0]["id"],
            "2"
        );
        assert_eq!(
            p.command("note", &["get", "2"])["data"]["note"]["body"],
            "第一行\n第二行"
        );
        assert_eq!(
            p.cli(&["get", "1"])["data"]["task"]["tags"],
            json!(["Windows"])
        );
        assert_eq!(
            p.command("reminder", &["list"])["data"]["reminders"],
            json!([])
        );
    }
    assert!(p.0.join("state.pre-v5.json").exists());
    assert_eq!(p.read()["agent_receipts"].as_array().unwrap().len(), 7);
}
#[test]
fn parallel_retries_and_competing_edits() {
    let profile = Profile::new();
    let _app = profile.start(&["--cli-access", "write"]);
    let retries = profile.race("task", [&["add", "并发重试", "--request-id", "same"]; 2]);
    assert!(retries.iter().all(|r| r["state"] == "saved"), "{retries:?}");
    assert_eq!(retries.iter().filter(|r| r["replayed"] == true).count(), 1);
    let task = profile.cli(&["get", "1"]);
    let revision = task["data"]["task"]["revision"].as_str().unwrap();
    let edits = profile.race(
        "task",
        [
            &["update", "1", "第一次写入", "--revision", revision],
            &["update", "1", "第二次写入", "--revision", revision],
        ],
    );
    assert_eq!(
        edits.iter().filter(|r| r["state"] == "saved").count(),
        1,
        "{edits:?}"
    );
    assert_eq!(
        edits
            .iter()
            .filter(|r| r["error"]["code"] == "revision_conflict")
            .count(),
        1
    );
    let doc = profile.read();
    assert_eq!(doc["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(doc["agent_receipts"].as_array().unwrap().len(), 2);
}

#[test]
fn cli_and_mcp_handoff_survives_restart_without_exposing_credentials() {
    let p = Profile::new();
    let secret = litelist::client::request_id();
    let checked = |reply: Value| {
        let text = reply.to_string();
        assert!(!text.contains(&secret));
        assert!(!text.contains("claim_token") && !text.contains("token_hash"));
        reply
    };
    let agent = |args: &[&str]| checked(p.command("agent", args));
    let task = || checked(p.cli(&["get", "1"]))["data"]["task"].clone();
    let call = |requests: &[Value]| {
        p.mcp(&[], requests)
            .into_iter()
            // The tool catalog itself documents the claim_token input.
            .skip(2)
            .map(|reply| checked(reply)["result"]["structuredContent"].clone())
            .collect::<Vec<_>>()
    };
    let result = "已复核\n第二行 📌";
    {
        let _app = p.start(&[
            "--cli-access",
            "write",
            "--cli-workflow",
            "write",
            "--mcp-access",
            "read",
            "--mcp-workflow",
            "write",
        ]);
        assert_eq!(p.cli(&["add", "核对清单"])["state"], "saved");
        let page = agent(&["list", "--status=available"]);
        let first = &page["data"]["tasks"][0];
        assert_eq!(first["workflow"]["status"], "available", "{page}");
        let claim = [
            "claim",
            "1",
            "--assignee=worker",
            "--lease-seconds=600",
            "--revision",
            first["revision"].as_str().unwrap(),
            "--claim-token",
            &secret,
            "--request-id=claim-1",
        ];
        assert_eq!(agent(&claim)["state"], "saved");
        assert_eq!(agent(&claim)["replayed"], true);
        let claimed = task();
        assert_eq!(claimed["workflow"]["status"], "in_progress");
        assert_eq!(claimed["workflow"]["expired"], false);
        assert!(claimed["workflow"]["lease_until"].is_u64());
        let disk = p.read();
        let hash = disk["tasks"][0]["workflow"]["token_hash"].as_str().unwrap();
        assert_eq!(hash.len(), 64);
        assert!(!disk.to_string().contains(&secret));
        assert!(!claimed.to_string().contains(hash));
        let revision = claimed["revision"].as_str().unwrap();
        assert_eq!(
            p.cli(&["complete", "1", "--revision", revision])["error"]["code"],
            "workflow_locked"
        );
        let updates = call(&[
            json!({"name":"update_progress","arguments":{"id":"1","expected_revision":revision,
                "claim_token":secret,"progress":45,"message":"正在复核","request_id":"progress-1"}}),
            json!({"name":"get_task","arguments":{"id":"1"}}),
        ]);
        assert_eq!(updates[0]["state"], "saved", "{updates:?}");
        let updated = &updates[1]["data"]["task"];
        assert_eq!(updated["workflow"]["progress"], 45);
        assert_eq!(updated["workflow"]["message"], "正在复核");
        assert!(!updated.to_string().contains(hash));
        let blocker = agent(&[
            "blocker",
            "1",
            "等待核对",
            "--claim-token",
            &secret,
            "--revision",
            updated["revision"].as_str().unwrap(),
        ]);
        assert_eq!(blocker["state"], "saved", "{blocker}");
        let blocked = agent(&["list", "--status=blocked", "--assignee=worker"]);
        let item = &blocked["data"]["tasks"][0];
        assert_eq!(item["workflow"]["message"], "等待核对", "{blocked}");
        let submitted = agent(&[
            "submit",
            "1",
            result,
            "--claim-token",
            &secret,
            "--revision",
            item["revision"].as_str().unwrap(),
        ]);
        assert_eq!(submitted["state"], "saved", "{submitted}");
        let item = task();
        assert_eq!(item["workflow"]["status"], "submitted");
        let review = call(&[json!({"name":"request_review","arguments":{
            "id":"1","expected_revision":item["revision"],"claim_token":secret,"request_id":"review-1"
        }})]);
        assert_eq!(review[0]["state"], "saved", "{review:?}");
    }
    {
        let _app = p.start(&[
            "--cli-access",
            "read",
            "--cli-workflow",
            "read",
            "--mcp-access",
            "read",
        ]);
        let item = task();
        let workflow = &item["workflow"];
        assert_eq!(workflow["status"], "review");
        assert_eq!(workflow["assignee"], "worker");
        assert_eq!(workflow["progress"], 100);
        assert_eq!(workflow["result"], result);
        let release = agent(&[
            "release",
            "1",
            "--claim-token",
            &secret,
            "--revision",
            item["revision"].as_str().unwrap(),
        ]);
        assert_eq!(release["error"]["code"], "permission_denied");
        let denied = call(&[
            json!({"name":"list_agent_tasks","arguments":{}}),
            json!({"name":"get_task","arguments":{"id":"1"}}),
        ]);
        assert_eq!(denied[0]["error"]["code"], "permission_denied");
        let public = &denied[1]["data"]["task"];
        assert_eq!(public["id"], "1");
        assert!(public.get("workflow").is_none());
        assert!(!public.to_string().contains("已复核"));
    }
    // Include the rotating backup and startup diagnostics in the disclosure check.
    for entry in fs::read_dir(&p.0).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            let bytes = fs::read(&path).unwrap();
            assert!(
                !String::from_utf8_lossy(&bytes).contains(&secret),
                "{path:?}"
            );
        }
    }
}

#[test]
fn competing_claims_require_the_winners_token_to_release() {
    let p = Profile::new();
    let _app = p.start(&["--cli-access", "write", "--cli-workflow", "write"]);
    assert_eq!(p.cli(&["add", "竞争领取"])["state"], "saved");
    let initial = p.cli(&["get", "1"]);
    let revision = initial["data"]["task"]["revision"].as_str().unwrap();
    let tokens = [
        litelist::client::request_id(),
        litelist::client::request_id(),
    ];
    let claims = p.race(
        "agent",
        [
            &[
                "claim",
                "1",
                "--assignee=A",
                "--revision",
                revision,
                "--claim-token",
                &tokens[0],
            ],
            &[
                "claim",
                "1",
                "--assignee=B",
                "--revision",
                revision,
                "--claim-token",
                &tokens[1],
            ],
        ],
    );
    let winner = claims.iter().position(|v| v["state"] == "saved").unwrap();
    let loser = 1 - winner;
    assert_eq!(
        claims[loser]["error"]["code"], "revision_conflict",
        "{claims:?}"
    );
    let claimed = p.cli(&["get", "1"]);
    let task = &claimed["data"]["task"];
    assert_eq!(task["workflow"]["assignee"], ["A", "B"][winner]);
    let release = |token: &str| {
        p.command(
            "agent",
            &[
                "release",
                "1",
                "--revision",
                task["revision"].as_str().unwrap(),
                "--claim-token",
                token,
            ],
        )
    };
    assert_eq!(
        release(&tokens[loser])["error"]["code"],
        "workflow_conflict"
    );
    assert_eq!(release(&tokens[winner])["state"], "saved");
    let page = p.command("agent", &["list", "--status=available"]);
    assert_eq!(page["data"]["tasks"][0]["id"], "1");
}

struct Api {
    port: u16,
    token: String,
}
impl Api {
    fn new(p: &Profile, token: &str) -> Self {
        let info = fs::read_to_string(p.0.join("startup-diagnostics.txt")).unwrap();
        Self {
            port: info
                .split("http_port=")
                .nth(1)
                .unwrap()
                .trim()
                .parse()
                .unwrap(),
            token: token.into(),
        }
    }
    fn open(&self, method: &str, resource: &str, body: &str, extra: &str) -> TcpStream {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(6)))
            .unwrap();
        let framing = if method == "GET" {
            String::new()
        } else {
            format!(
                "Content-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\n",
                body.len()
            )
        };
        write!(stream,"{method} /api/v1/{resource} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\n{framing}{extra}\r\n{body}",self.port,self.token).unwrap();
        stream
    }
    fn request(&self, method: &str, resource: &str, args: Value, code: u16) -> Value {
        let mut s = self.open(
            method,
            resource,
            &if args.is_null() {
                String::new()
            } else {
                args.to_string()
            },
            "",
        );
        let mut raw = String::new();
        s.read_to_string(&mut raw).unwrap();
        assert!(raw.starts_with(&format!("HTTP/1.1 {code} ")), "{raw}");
        assert!(!raw.contains(&self.token));
        serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap()
    }
    fn events(&self, after: Option<&str>) -> BufReader<TcpStream> {
        let extra = after
            .map(|s| format!("Last-Event-ID: {s}\r\n"))
            .unwrap_or_default();
        let mut input = BufReader::new(self.open("GET", "events", "", &extra));
        let header = frame(&mut input);
        assert!(
            header.starts_with("HTTP/1.1 200") && header.contains("text/event-stream"),
            "{header}"
        );
        input
    }
}
fn frame(reader: &mut BufReader<TcpStream>) -> String {
    let mut out = String::new();
    loop {
        let mut s = String::new();
        assert!(
            reader.read_line(&mut s).unwrap() > 0,
            "early disconnect: {out}"
        );
        if s.trim().is_empty() {
            return out;
        }
        out.push_str(&s);
    }
}
fn cursor(frame: &str) -> &str {
    frame
        .lines()
        .find_map(|line| line.strip_prefix("id: "))
        .unwrap()
}

#[test]
fn http_runs_only_when_requested_and_permissions_are_independent() {
    let p = Profile::new();
    let token = litelist::client::request_id();
    {
        let _app = p.with_token(&["--cli-access", "write"], &token);
        assert_eq!(Api::new(&p, &token).port, 0);
    }
    let _app = p.with_token(
        &[
            "--http-port",
            "0",
            "--http-access",
            "read",
            "--cli-access",
            "write",
        ],
        &token,
    );
    let api = Api::new(&p, &token);
    let other = Api::new(&p, &litelist::client::request_id());
    api.request(
        "POST",
        "tasks",
        json!({"text":"拒绝令牌复用","request_id":token}),
        400,
    );
    other.request("GET", "tasks", Value::Null, 401);
    api.request(
        "POST",
        "tasks",
        json!({"text":"private","request_id":"no"}),
        403,
    );
    api.request("GET", "notes", Value::Null, 403);
    api.request("GET", "events", Value::Null, 403);
    api.request("GET", "tasks?token=not-allowed", Value::Null, 400);
    let mut cross = String::new();
    api.open("GET", "tasks", "", "Origin: https://example.com\r\n")
        .read_to_string(&mut cross)
        .unwrap();
    assert!(cross.starts_with("HTTP/1.1 403"), "{cross}");
    assert_eq!(p.cli(&["add", "有效任务"])["state"], "saved");
    let r = api.request("GET", "tasks", Value::Null, 200);
    assert_eq!(r["data"]["tasks"][0]["text"], "有效任务");
    assert!(!r.to_string().contains("private"));
}
#[test]
fn rest_and_sse_share_saved_revisions_and_resume_after_restart() {
    let p = Profile::new();
    let token = litelist::client::request_id();
    let flags = [
        "--http-port",
        "0",
        "--http-access",
        "write",
        "--http-events",
        "--http-notes",
        "write",
        "--cli-access",
        "write",
    ];
    let entry = json!({"text":"第一条","request_id":"http-one","tags":["A"]});
    let last;
    {
        let _app = p.with_token(&flags, &token);
        let api = Api::new(&p, &token);
        let mut stream = api.events(None);
        let ready = frame(&mut stream);
        assert!(ready.contains("event: ready"));
        let added = api.request("POST", "tasks", entry.clone(), 200);
        assert_eq!(added["state"], "saved");
        assert_eq!(p.read()["tasks"][0]["source"], "http");
        let created = frame(&mut stream);
        assert!(created.contains("task_created") && !created.contains("第一条"));
        assert_eq!(
            api.request("POST", "tasks", entry.clone(), 200)["replayed"],
            true
        );
        let task = p.cli(&["get", "1"]);
        let rev = &task["data"]["task"]["revision"];
        let change = json!({"text":"已核对","request_id":"http-change","expected_revision":rev});
        api.request("PATCH", "tasks/1", change, 200);
        assert_eq!(
            p.cli(&["complete", "1", "--revision", rev.as_str().unwrap()])["error"]["code"],
            "revision_conflict"
        );
        let updated = frame(&mut stream);
        assert!(updated.contains("task_updated"));
        last = cursor(&updated).to_string();
        let item = api.request("GET", "tasks/1", Value::Null, 200);
        assert_eq!(
            p.cli(&[
                "complete",
                "1",
                "--revision",
                item["data"]["task"]["revision"].as_str().unwrap()
            ])["state"],
            "saved"
        );
        assert!(frame(&mut stream).contains("task_completed"));
        api.request(
            "POST",
            "notes",
            json!({"title":"便签","body":"正文","request_id":"http-note"}),
            200,
        );
        assert!(frame(&mut stream).contains("note_created"));
        let state = p.read().to_string();
        assert!(!state.contains(&token));
        assert!(!p.read()["events"].to_string().contains("正文"));
    }
    {
        let _app = p.with_token(&flags, &token);
        let api = Api::new(&p, &token);
        let mut replay = api.events(Some(&last));
        assert!(frame(&mut replay).contains("task_completed"));
        assert!(frame(&mut replay).contains("note_created"));
        assert_eq!(api.request("POST", "tasks", entry, 200)["replayed"], true);
        let mut gap = api.events(Some("ffffffffffffffffffffffffffffffff-1"));
        assert!(frame(&mut gap).contains("event: reset"));
        assert_eq!(
            api.request("GET", "notes/2", Value::Null, 200)["data"]["note"]["body"],
            "正文"
        );
    }
}
