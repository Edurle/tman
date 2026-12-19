//! End-to-end tests for `tman mcp`: a real server process, spoken to over
//! stdio exactly as an MCP client would, on a temporary database.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};

use serde_json::{Value, json};

/// A running `tman mcp`, launched the way a client launches it.
struct Server {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<std::process::ChildStdout>,
    next_id: u64,
}

impl Server {
    fn start(cwd: &Path, db: &Path) -> Server {
        let mut child = Command::new(env!("CARGO_BIN_EXE_tman"))
            .args(["mcp"])
            .current_dir(cwd)
            .env("TM_DB_PATH", db)
            .env("TM_ACTOR", "zcode")
            .env_remove("TM_PROJECT")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Server {
            child,
            stdin,
            stdout,
            next_id: 0,
        }
    }

    fn send(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().expect("stdin is still open");
        writeln!(stdin, "{line}").unwrap();
        stdin.flush().unwrap();
    }

    /// Reads the next message; anything but a JSON-RPC message is a failure,
    /// which is also how the test checks that stdout carries nothing else.
    fn reply(&mut self) -> Value {
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        let reply: Value = serde_json::from_str(&line)
            .unwrap_or_else(|error| panic!("not a JSON-RPC message: {line:?} ({error})"));
        assert_eq!(reply["jsonrpc"], "2.0", "{reply}");
        reply
    }

    /// Sends a request and returns its reply.
    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        self.send(
            &json!({ "jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params })
                .to_string(),
        );
        let reply = self.reply();
        assert_eq!(reply["id"], self.next_id, "{reply}");
        reply
    }

    fn call(&mut self, name: &str, arguments: Value) -> Value {
        self.request(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        )
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The text of a successful tool result.
fn text(reply: &Value) -> String {
    assert!(reply.get("error").is_none(), "{reply}");
    let result = &reply["result"];
    assert_ne!(result["isError"], true, "{}", result["content"][0]["text"]);
    result["content"][0]["text"].as_str().unwrap().to_string()
}

/// The text of a failed tool result: a problem for the caller to fix.
fn failure(reply: &Value) -> String {
    assert!(reply.get("error").is_none(), "{reply}");
    let result = &reply["result"];
    assert_eq!(result["isError"], true, "{reply}");
    result["content"][0]["text"].as_str().unwrap().to_string()
}

fn repository(dir: &Path, name: &str) -> String {
    let repo = dir.join(name);
    std::fs::create_dir(&repo).unwrap();
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success()
    );
    repo.display().to_string()
}

#[test]
fn a_client_runs_the_whole_lifecycle_through_the_server() {
    let dir = tempfile::tempdir().unwrap();
    let shop = repository(dir.path(), "shop");
    let mut server = Server::start(dir.path(), &dir.path().join("tasks.sqlite"));

    let hello = server.request(
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "test-client", "version": "0" },
        }),
    );
    assert_eq!(hello["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(hello["result"]["serverInfo"]["name"], "tman");
    server.send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);

    let listed = server.request("tools/list", json!({}));
    let names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "guide",
            "add",
            "list",
            "show",
            "log",
            "start",
            "done",
            "block",
            "break",
            "reopen",
            "cancel",
            "note",
            "claim",
            "update",
            "scan",
            "projects",
            "job_add",
            "job_list",
            "job_show",
            "job_pause",
            "job_resume",
            "job_cancel",
            "job_update",
        ]
    );

    let guide = text(&server.call("guide", json!({})));
    assert!(
        guide.starts_with("tman — task ledger for agents"),
        "{guide}"
    );
    assert!(guide.contains("Through MCP"), "{guide}");

    // A title that starts with `-` is still a title.
    let added = server.call(
        "add",
        json!({
            "title": "-dash",
            "desc": "500 on /login",
            "priority": "high",
            "tags": ["bug"],
            "cwd": shop,
        }),
    );
    let task: Value = serde_json::from_str(&text(&added)).unwrap();
    assert_eq!(task["id"], 1);
    assert_eq!(task["project"], "shop");
    assert_eq!(task["workdir"], shop);
    assert_eq!(task["priority"], "high");
    // No actor in the call: the server's own TM_ACTOR, as configured for the client.
    assert_eq!(task["created_by"], "zcode");

    let started = server.call(
        "start",
        json!({ "ids": [1], "note": "on it", "actor": "zcode-frontend" }),
    );
    assert_eq!(text(&started), "#1 [>] -dash");
    let noted = server.call(
        "note",
        json!({ "id": 1, "text": "found it in auth.rs", "actor": "zcode-frontend" }),
    );
    assert_eq!(text(&noted), "#1 noted");

    // The table, followed by the note the command puts on stderr.
    let listed = text(&server.call("list", json!({ "cwd": shop })));
    assert!(listed.starts_with("#  MARK"), "{listed}");
    assert!(
        listed.contains("[>]") && listed.contains("-dash"),
        "{listed}"
    );
    assert!(
        listed.contains("interrupted-task scan is stale"),
        "{listed}"
    );

    let shown = text(&server.call("show", json!({ "id": 1 })));
    assert!(shown.contains("status    doing"), "{shown}");
    assert!(
        shown.contains("zcode-frontend") && shown.contains("note: on it"),
        "{shown}"
    );

    let logged = text(&server.call("log", json!({ "cwd": shop })));
    assert!(
        logged.contains("zcode-frontend") && logged.contains("auth.rs"),
        "{logged}"
    );

    let scanned = text(&server.call("scan", json!({ "cwd": shop, "dry_run": true })));
    assert!(scanned.contains("Dry run"), "{scanned}");

    let updated = server.call(
        "update",
        json!({ "id": 1, "title": "renamed", "add_tags": ["auth"], "actor": "me" }),
    );
    assert_eq!(text(&updated), "#1 [>] renamed");

    assert_eq!(
        text(&server.call("claim", json!({ "id": 1, "actor": "me" }))),
        "#1 [>] renamed"
    );
    let clash = server.call("claim", json!({ "id": 1, "actor": "someone-else" }));
    assert!(
        failure(&clash).contains("already assigned to me"),
        "{}",
        clash
    );

    assert_eq!(
        text(&server.call("block", json!({ "ids": [1], "note": "waiting for ops" }))),
        "#1 [!] renamed"
    );
    assert_eq!(
        text(&server.call("break", json!({ "ids": [1], "note": "quota" }))),
        "#1 [~] renamed"
    );
    assert_eq!(
        text(&server.call("reopen", json!({ "ids": [1] }))),
        "#1 [ ] renamed"
    );
    assert_eq!(
        text(&server.call("cancel", json!({ "ids": [1] }))),
        "#1 [-] renamed"
    );

    let projects = text(&server.call("projects", json!({ "cwd": shop })));
    assert!(projects.contains("shop"), "{projects}");

    let tasks: Vec<Value> = serde_json::from_str(&text(
        &server.call("list", json!({ "cwd": shop, "json": true, "all": true })),
    ))
    .unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0]["title"], "renamed");
    assert_eq!(tasks[0]["tags"], json!(["bug", "auth"]));

    // Some ids moved, one did not exist: the answer says both.
    let done = server.call("done", json!({ "ids": [1, 99], "actor": "zcode-frontend" }));
    let done = failure(&done);
    assert!(done.contains("#1 [x] renamed"), "{done}");
    assert!(done.contains("task #99 not found"), "{done}");
}

#[test]
fn problems_with_a_call_come_back_as_text_the_caller_can_act_on() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = Server::start(dir.path(), &dir.path().join("tasks.sqlite"));

    server.request("initialize", json!({ "protocolVersion": "2024-11-05" }));

    let missing = server.call("add", json!({ "cwd": dir.path() }));
    assert_eq!(failure(&missing), "missing required parameter `title`");

    let unknown = server.call("done", json!({ "id": 3 }));
    assert_eq!(
        failure(&unknown),
        "unknown parameter `id`; `done` takes: ids, note, actor, json"
    );

    let typed = server.call("note", json!({ "id": "one", "text": "hi" }));
    assert_eq!(failure(&typed), "parameter `id` must be an integer");

    let nowhere = dir.path().join("nowhere");
    let cwd = server.call("add", json!({ "title": "x", "cwd": nowhere }));
    assert_eq!(
        failure(&cwd),
        format!("`cwd` is not a directory: {}", nowhere.display())
    );

    let no_such_task = server.call("start", json!({ "ids": [42] }));
    assert_eq!(failure(&no_such_task), "error: task #42 not found");
}

/// Whether a runner holds this database: the same look tman itself takes.
fn runner_at_work(db: &Path) -> bool {
    use std::os::fd::AsRawFd as _;
    let lock = db.with_file_name("tasks.sqlite.lock");
    let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(lock)
    else {
        return false;
    };
    // SAFETY: flock only takes a shared look at a lock file and lets go.
    let free = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } == 0;
    !free
}

#[test]
fn jobs_are_queued_followed_and_steered_through_the_server() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("tasks.sqlite");
    let mut server = Server::start(dir.path(), &db);
    server.request("initialize", json!({ "protocolVersion": "2025-06-18" }));

    // Queued where the agent works, and running as soon as the call returns.
    let added = server.call(
        "job_add",
        json!({ "command": "echo done", "cwd": dir.path(), "actor": "zcode" }),
    );
    let job: Value = serde_json::from_str(&text(&added)).unwrap();
    assert_eq!(job["id"], 1);
    assert_eq!(job["created_by"], "zcode");

    // Followed until it ends: the end of its output comes with it.
    let shown = loop {
        let shown: Value = serde_json::from_str(&text(
            &server.call("job_show", json!({ "id": 1, "json": true })),
        ))
        .unwrap();
        if shown["job"]["status"] == "succeeded" {
            break shown;
        }
        assert!(runner_at_work(&db), "a runner is at work on it");
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert_eq!(shown["output"], "done\n");
    assert_eq!(shown["job"]["exit_code"], 0);
    assert_eq!(shown["events"][0]["kind"], "created");
    assert!(
        shown["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["new_value"] == "succeeded")
    );

    let listed = text(&server.call("job_list", json!({ "cwd": dir.path() })));
    assert!(
        listed.contains("[x]") && listed.contains("echo done"),
        "{listed}"
    );

    // A long one, steered by hand.
    let slow: Value = serde_json::from_str(&text(&server.call(
        "job_add",
        json!({ "command": "sleep 30", "title": "a nap", "priority": "low" }),
    )))
    .unwrap();
    assert_eq!(
        (
            slow["id"].as_i64(),
            slow["title"].as_str(),
            slow["priority"].as_str()
        ),
        (Some(2), Some("a nap"), Some("low"))
    );
    loop {
        let shown: Value = serde_json::from_str(&text(
            &server.call("job_show", json!({ "id": 2, "json": true })),
        ))
        .unwrap();
        if !shown["job"]["pid"].is_null() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert_eq!(
        text(&server.call("job_pause", json!({ "ids": [2] }))),
        "#2 [|] a nap"
    );
    assert_eq!(
        text(&server.call("job_update", json!({ "id": 2, "priority": "urgent" }))),
        "#2 [|] a nap"
    );
    assert_eq!(
        text(&server.call("job_resume", json!({ "ids": [2] }))),
        "#2 [>] a nap"
    );
    assert_eq!(
        text(&server.call("job_cancel", json!({ "ids": [2] }))),
        "#2 [-] a nap"
    );

    let missing = server.call("job_pause", json!({ "ids": [99] }));
    assert_eq!(failure(&missing), "error: job #99 not found");
    let unknown = server.call("job_cancel", json!({ "id": 2 }));
    assert!(
        failure(&unknown)
            .starts_with("unknown parameter `id`; `job_cancel` takes: ids, actor, json"),
        "{}",
        unknown
    );
    let typed = server.call("job_show", json!({ "id": "two" }));
    assert_eq!(failure(&typed), "parameter `id` must be an integer");
    let empty = server.call("job_resume", json!({ "ids": [] }));
    assert_eq!(failure(&empty), "parameter `ids` needs at least one id");
    let bad = server.call("job_update", json!({ "id": 2, "priority": "whenever" }));
    assert!(failure(&bad).contains("invalid value 'whenever'"), "{bad}");

    // Nothing is left for a runner to do: it goes home, and the test's directory with it.
    assert!(
        dir.path().join("tasks.sqlite.lock").exists(),
        "the runner left its lock file behind, as it should"
    );
    while runner_at_work(&db) {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

#[test]
fn broken_input_gets_protocol_errors_and_closing_stdin_ends_the_server() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = Server::start(dir.path(), &dir.path().join("tasks.sqlite"));

    server.send("not json");
    let reply = server.reply();
    assert_eq!(reply["error"]["code"], -32700);
    assert!(reply["id"].is_null());

    server.send("[1, 2]");
    assert_eq!(server.reply()["error"]["code"], -32600);

    let reply = server.request("ping", json!({}));
    assert_eq!(reply["result"], json!({}));

    let reply = server.request("resources/list", json!({}));
    assert_eq!(reply["error"]["code"], -32601);

    let reply = server.request("tools/call", json!({ "name": "no-such-tool" }));
    assert_eq!(reply["error"]["code"], -32602);
    assert!(
        reply["error"]["message"]
            .as_str()
            .unwrap()
            .contains("unknown tool `no-such-tool`")
    );

    // A notification is not answered, and blank lines are not messages: the
    // next reply belongs to the request after them.
    server.send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    server.send("");
    let reply = server.request("tools/list", json!({}));
    assert_eq!(reply["result"]["tools"].as_array().unwrap().len(), 23);

    // Closing stdin is how a client says goodbye.
    server.stdin = None;
    let status = server.child.wait().unwrap();
    assert!(status.success(), "{status}");
}
