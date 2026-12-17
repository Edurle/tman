//! End-to-end tests that drive the real `tman` binary against a temporary database.

use std::path::Path;
use std::process::{Command, Output, Stdio};

struct Fixture {
    dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Fixture {
        Fixture {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn command(&self, cwd: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tman"));
        command
            .current_dir(cwd)
            .env(
                "TM_DB_PATH",
                self.dir.path().join("db").join("tasks.sqlite"),
            )
            .env("TM_ACTOR", "tester")
            .env_remove("TM_PROJECT")
            .env_remove("NO_COLOR");
        command.args(args);
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(self.dir.path(), args).output().unwrap()
    }

    fn stdin(&self, args: &[&str], input: &str) -> Output {
        use std::io::Write as _;
        let mut child = self
            .command(self.dir.path(), args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    /// Runs a command that must succeed and returns its stdout.
    fn ok(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert!(
            output.status.success(),
            "`tman {args:?}` failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn json(&self, args: &[&str]) -> serde_json::Value {
        let mut json_args = vec!["--json"];
        json_args.extend_from_slice(args);
        serde_json::from_str(&self.ok(&json_args)).unwrap()
    }

    fn add(&self, title: &str) -> i64 {
        self.ok(&["add", title]).trim().parse().unwrap()
    }

    /// Like `ok`, but run inside `cwd`.
    fn ok_in(&self, cwd: &Path, args: &[&str]) -> String {
        let output = self.command(cwd, args).output().unwrap();
        assert!(
            output.status.success(),
            "`tman {args:?}` in {} failed: {}{}",
            cwd.display(),
            stdout(&output),
            stderr(&output)
        );
        stdout(&output)
    }

    fn json_in(&self, cwd: &Path, args: &[&str]) -> serde_json::Value {
        let mut json_args = vec!["--json"];
        json_args.extend_from_slice(args);
        serde_json::from_str(&self.ok_in(cwd, &json_args)).unwrap()
    }

    /// Rewinds a task's last tman activity, standing in for time passing.
    fn age_task(&self, id: i64, secs: i64) {
        let conn =
            rusqlite::Connection::open(self.dir.path().join("db").join("tasks.sqlite")).unwrap();
        let then = chrono::Utc::now().timestamp() - secs;
        conn.execute(
            "UPDATE tasks SET updated_at = ?1 WHERE id = ?2",
            rusqlite::params![then, id],
        )
        .unwrap();
    }
}

/// Rewinds a file's or directory's modification time, standing in for time passing.
fn age(path: &Path, secs: i64) {
    let mtime = std::time::SystemTime::now() - std::time::Duration::from_secs(secs as u64);
    std::fs::File::open(path)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
}

/// Dates a file slightly in the future, so it is unmistakably newer than
/// anything written earlier in the same second.
fn touch_in_the_future(path: &Path) {
    let mtime = std::time::SystemTime::now() + std::time::Duration::from_secs(2);
    std::fs::File::open(path)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn add_prints_bare_id_and_list_json_agrees() {
    let f = Fixture::new();
    let first = f.add("first task");
    let second = f.add("second task");
    assert_eq!((first, second), (1, 2));

    let listed = f.json(&["list"]);
    let items = listed.as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["id"], 1);
    assert_eq!(items[0]["title"], "first task");
    assert_eq!(items[0]["status"], "todo");
    assert_eq!(items[0]["priority"], "normal");
    assert_eq!(items[0]["project"], "_default");
    assert_eq!(items[0]["created_by"], "tester");
    assert!(items[0]["created_at"].as_str().unwrap().ends_with('Z'));
    assert!(items[0]["due_at"].is_null());

    let created = f.json(&[
        "add",
        "with meta",
        "-p",
        "urgent",
        "--tag",
        "a,b",
        "--due",
        "3h",
        "--desc",
        "d",
    ]);
    assert_eq!(created["id"], 3);
    assert_eq!(created["priority"], "urgent");
    assert_eq!(created["tags"], serde_json::json!(["a", "b"]));
    assert_eq!(created["description"], "d");
    assert!(created["due_at"].is_string());
}

#[test]
fn status_shortcuts_and_notes_reach_the_history() {
    let f = Fixture::new();
    let a = f.add("a");
    f.add("b");
    f.add("c");

    assert_eq!(f.ok(&["start", &a.to_string()]).trim(), "#1 [>] a");
    f.ok(&["done", "1", "2", "--note", "shipped"]);
    f.ok(&["cancel", "3"]);
    f.ok(&["note", "1", "found the cause"]);

    let shown = f.ok(&["show", "1"]);
    assert!(shown.contains("#1 [x] a"), "{shown}");
    assert!(shown.contains("status    done"), "{shown}");
    assert!(shown.contains("status: doing → done"), "{shown}");
    assert!(shown.contains("note: shipped"), "{shown}");
    assert!(shown.contains("note: found the cause"), "{shown}");

    // Open tasks only by default; the empty result points at the closed matches.
    assert_eq!(
        f.ok(&["list"]).trim(),
        "No open tasks. Matching closed tasks: 3 (add --all to show)."
    );
    let all = f.ok(&["list", "--all"]);
    assert_eq!(all.lines().count(), 4, "{all}");
    assert!(all.contains("3  [-]   -  c"), "{all}");

    let events = f.json(&["show", "1", "--json"])["events"]
        .as_array()
        .unwrap()
        .clone();
    let kinds: Vec<&str> = events.iter().map(|e| e["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, vec!["created", "updated", "updated", "note", "note"]);
}

#[test]
fn batch_changes_report_partial_failure() {
    let f = Fixture::new();
    f.add("a");
    f.add("b");
    let output = f.run(&["done", "1", "999", "2"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stdout(&output).lines().count(), 2);
    assert!(stdout(&output).contains("#2 [x] b"));
    assert!(
        stderr(&output).contains("task #999 not found"),
        "{}",
        stderr(&output)
    );

    let deleted = f.run(&["delete", "999"]);
    assert_eq!(deleted.status.code(), Some(1));
    assert!(stderr(&deleted).contains("#999 not found"));
}

#[test]
fn exit_codes_distinguish_usage_from_missing() {
    let f = Fixture::new();
    assert_eq!(f.run(&["show", "42"]).status.code(), Some(1));
    assert_eq!(f.run(&["done"]).status.code(), Some(2));
    assert_eq!(f.run(&["add", "x", "-s", "nope"]).status.code(), Some(2));
    assert_eq!(
        f.run(&["add", "x", "--due", "banana"]).status.code(),
        Some(1)
    );
    assert_eq!(
        f.run(&["update", "1", "--tags", "a", "--tag", "b"])
            .status
            .code(),
        Some(1)
    );
}

#[test]
fn output_is_plain_when_piped() {
    let f = Fixture::new();
    f.add("plain");
    f.ok(&["done", "1"]);
    for args in [
        &["list", "--all"][..],
        &["show", "1"],
        &["projects"],
        &["log"],
    ] {
        let out = f.ok(args);
        assert!(
            !out.contains('\x1b'),
            "{args:?} emitted ANSI escapes: {out:?}"
        );
    }
}

#[test]
fn subtasks_are_indented_and_counted() {
    let f = Fixture::new();
    let parent = f.add("parent");
    let parent = parent.to_string();
    let mut child_args = vec!["add", "child", "--parent", parent.as_str()];
    f.ok(&child_args);
    child_args[1] = "second child";
    let second = f.ok(&child_args).trim().parse::<i64>().unwrap();
    f.ok(&["done", &second.to_string()]);

    let list = f.ok(&["list"]);
    assert!(list.contains("parent [1/2]"), "{list}");
    assert!(list.contains("2  [ ]   -    > child"), "{list}");
    assert!(!f.ok(&["list", "--top"]).contains("child"));
    assert_eq!(
        f.json(&["list", "--parent", "1"]).as_array().unwrap().len(),
        1
    );
    assert_eq!(
        f.json(&["list", "--all", "--parent", "1"])
            .as_array()
            .unwrap()
            .len(),
        2
    );

    let shown = f.ok(&["show", "1"]);
    assert!(shown.contains("Subtasks 1/2 done"), "{shown}");
    let child = f.ok(&["show", "2"]);
    assert!(
        child.contains("parent    #1 parent"),
        "child should link back: {child}"
    );
}

#[test]
fn note_reads_stdin_and_update_edits_fields() {
    let f = Fixture::new();
    let id = f.add("old title");
    f.stdin(&["note", &id.to_string(), "-"], "line one\nline two\n");
    f.ok(&[
        "update",
        &id.to_string(),
        "--title",
        "new title",
        "--tag",
        "x",
        "--tag",
        "y",
        "-p",
        "high",
        "--assignee",
        "zed",
        "--due",
        "2026-12-31",
    ]);
    f.ok(&[
        "update",
        &id.to_string(),
        "--untag",
        "x",
        "--desc",
        "details",
        "--due",
        "none",
    ]);

    let task = f.json(&["show", &id.to_string()])["task"].clone();
    assert_eq!(task["title"], "new title");
    assert_eq!(task["description"], "details");
    assert_eq!(task["tags"], serde_json::json!(["y"]));
    assert_eq!(task["priority"], "high");
    assert_eq!(task["assignee"], "zed");
    assert!(task["due_at"].is_null());

    let log = f.ok(&["log", &id.to_string()]);
    assert!(log.contains("note: line one"), "{log}");
    assert!(log.contains("due_at: 12-31 23:59 → (none)"), "{log}");
}

#[test]
fn claim_is_exclusive_unless_forced() {
    let f = Fixture::new();
    let id = f.add("contended");
    let output = f.run(&["claim", &id.to_string(), "--actor", "alice"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        f.run(&["claim", &id.to_string(), "--actor", "bob"])
            .status
            .code(),
        Some(1)
    );
    let forced = f.run(&["claim", &id.to_string(), "--actor", "bob", "--force"]);
    assert!(forced.status.success());
    assert_eq!(
        f.json(&["show", &id.to_string()])["task"]["assignee"],
        "bob"
    );
    assert_eq!(
        f.json(&["show", &id.to_string()])["task"]["status"],
        "doing"
    );
}

#[test]
fn delete_restore_round_trip() {
    let f = Fixture::new();
    let parent = f.add("parent");
    f.ok(&["add", "kid", "--parent", &parent.to_string()]);
    assert_eq!(
        f.ok(&["delete", "1"]).trim(),
        "#1 [ ] parent deleted (and 1 subtask)"
    );
    assert_eq!(f.ok(&["list"]).trim(), "No tasks.");
    assert_eq!(f.ok(&["list", "--deleted"]).lines().count(), 3);
    assert_eq!(f.run(&["done", "1"]).status.code(), Some(1));
    f.ok(&["restore", "1"]);
    assert_eq!(f.ok(&["list"]).lines().count(), 3);
    // `log <id>` reads oldest first, so the restore is the last entry.
    let log = f.json(&["log", "1", "--json"]);
    let events = log.as_array().unwrap();
    assert_eq!(events.last().unwrap()["kind"], "restored");
}

#[test]
fn project_comes_from_cwd_unless_overridden() {
    let f = Fixture::new();
    let repo = f.dir.path().join("repo");
    let nested = repo.join("a");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::create_dir_all(repo.join(".git")).unwrap();

    let output = f.command(&nested, &["path"]).output().unwrap();
    assert!(
        stdout(&output).contains("project repo"),
        "{}",
        stdout(&output)
    );
    f.command(&nested, &["add", "in repo"]).output().unwrap();
    f.ok(&["add", "outside", "--project", "elsewhere"]);

    // From an unscoped directory the list explains where the tasks are.
    let elsewhere = f.ok(&["list"]);
    assert!(
        elsewhere.contains("in another project: elsewhere (1 open)"),
        "{elsewhere}"
    );
    assert!(f.ok(&["list", "--project", "repo"]).contains("in repo"));
    assert_eq!(
        f.json(&["list", "--all-projects"])
            .as_array()
            .unwrap()
            .len(),
        2
    );

    let projects = f.json(&["projects"]);
    let names: Vec<&str> = projects
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["project"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["elsewhere", "repo"]);
}

#[test]
fn db_flag_wins_over_env() {
    let f = Fixture::new();
    let custom = f.dir.path().join("custom").join("other.sqlite");
    f.ok(&["--db", custom.to_str().unwrap(), "add", "custom db"]);
    assert!(custom.exists());
    assert_eq!(f.ok(&["list"]).trim(), "No tasks.");
    let path = f.ok(&["--db", custom.to_str().unwrap(), "path"]);
    assert!(path.contains("other.sqlite"));
}

#[test]
fn guide_and_help_name_the_core_commands() {
    let f = Fixture::new();
    let guide = f.ok(&["guide"]);
    for needle in [
        "tman add",
        "tman done",
        "tman break",
        "tman scan",
        "tman project add",
        "tman project add-dir",
        "tman move",
        "tman list",
        "tman show",
        "tman note",
        "--json",
        "TM_ACTOR",
    ] {
        assert!(guide.contains(needle), "guide lacks {needle:?}");
    }
    let list_help = f.ok(&["list", "--help"]);
    assert!(list_help.contains("--status <STATUS>"));
    assert!(list_help.contains("-n, --limit"));
}

fn repository(f: &Fixture) -> std::path::PathBuf {
    let repo = f.dir.path().join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    repo
}

#[test]
fn scan_breaks_quiet_work_and_takes_it_back_when_files_move() {
    let f = Fixture::new();
    let repo = repository(&f);
    let id = f
        .ok_in(&repo, &["add", "quiet work"])
        .trim()
        .parse::<i64>()
        .unwrap();
    f.ok_in(&repo, &["start", &id.to_string()]);

    // The only file in the repository and the task itself went quiet two days ago.
    let file = repo.join("notes.txt");
    std::fs::write(&file, "draft").unwrap();
    age(&file, 2 * 86_400);
    age(&repo, 2 * 86_400);
    f.age_task(id, 2 * 86_400);

    // Until a scan has run, `list` says so.
    let output = f.command(&repo, &["list"]).output().unwrap();
    assert!(
        stderr(&output).contains("interrupted-task scan is stale (never run)"),
        "{}",
        stderr(&output)
    );

    let dry = f.json_in(&repo, &["scan", "--dry-run"]);
    assert_eq!(dry["tasks"][0]["action"], "break");
    assert!(dry["tasks"][0]["idle_seconds"].as_i64().unwrap() > 86_400);
    assert_eq!(dry["dry_run"], true);
    assert_eq!(
        f.json_in(&repo, &["show", &id.to_string()])["task"]["status"],
        "doing"
    );

    let out = f.ok_in(&repo, &["scan"]);
    assert!(out.contains("Moved to break: #1. Resumed: none."), "{out}");
    let task = f.json_in(&repo, &["show", &id.to_string()])["task"].clone();
    assert_eq!(task["status"], "break");
    // The scanner only reports: the task keeps its last real update, and the
    // change in its history is signed with the scanner's prefix.
    assert_eq!(task["updated_by"], "tester");
    let log = f.ok_in(&repo, &["log", &id.to_string()]);
    assert!(log.contains("scan:tester"), "{log}");
    assert!(
        f.ok_in(&repo, &["list"]).contains("2d ago"),
        "the updated column keeps showing how long it has been quiet"
    );
    assert!(task["workdir"].as_str().unwrap().ends_with("/repo"));
    let shown = f.ok_in(&repo, &["show", &id.to_string()]);
    assert!(shown.contains("auto-break: no changes in"), "{shown}");
    assert!(
        f.ok_in(&repo, &["list"]).contains("[~]"),
        "break mark in the list"
    );

    // The note is gone once a scan has run.
    let output = f.command(&repo, &["list"]).output().unwrap();
    assert!(
        !stderr(&output).contains("scan is stale"),
        "{}",
        stderr(&output)
    );

    // Work returns: the scanner takes its own break back.
    std::fs::write(&file, "more").unwrap();
    touch_in_the_future(&file);
    let out = f.ok_in(&repo, &["scan"]);
    assert!(out.contains("Moved to break: none. Resumed: #1."), "{out}");
    assert_eq!(
        f.json_in(&repo, &["show", &id.to_string()])["task"]["status"],
        "doing"
    );
    let log = f.ok_in(&repo, &["log", &id.to_string()]);
    assert!(log.contains("auto-resume:"), "{log}");

    // A break set by hand is never undone by the scanner, however lively the directory.
    f.ok_in(
        &repo,
        &["break", &id.to_string(), "--note", "quota ran out"],
    );
    std::fs::write(&file, "someone else").unwrap();
    touch_in_the_future(&file);
    let out = f.ok_in(&repo, &["scan"]);
    assert!(
        out.contains("Moved to break: none. Resumed: none."),
        "{out}"
    );
    assert_eq!(
        f.json_in(&repo, &["show", &id.to_string()])["task"]["status"],
        "break"
    );
    assert!(out.contains("set by hand"), "{out}");
}

#[test]
fn scan_scope_threshold_and_skipped_directories() {
    let f = Fixture::new();
    let repo = repository(&f);
    let id = f
        .ok_in(&repo, &["add", "stuck"])
        .trim()
        .parse::<i64>()
        .unwrap();
    f.ok_in(&repo, &["start", &id.to_string()]);
    f.age_task(id, 3 * 3600);
    let file = repo.join("log.txt");
    std::fs::write(&file, "noise").unwrap();

    // Activity in a directory other than the ignored ones keeps the task doing.
    assert!(f.ok_in(&repo, &["scan"]).contains("Moved to break: none."));
    // But noise from an ignored directory does not count as work, and neither
    // does having created that directory.
    age(&file, 3 * 3600);
    age(&repo, 3 * 3600);
    let noise = repo.join("target");
    std::fs::create_dir_all(&noise).unwrap();
    age(&repo, 3 * 3600);
    std::fs::write(noise.join("bin"), "built").unwrap();
    assert!(f.ok_in(&repo, &["scan"]).contains("Moved to break: #1."));

    // The break the scan wrote is not activity of its own: the task stays as
    // quiet as it was.
    let out = f.ok_in(&repo, &["scan"]);
    assert!(out.contains("stays break"), "{out}");
    let row = out.lines().find(|line| line.contains("stuck")).unwrap();
    assert!(row.contains("3h00m"), "{row}");

    // Only the current project unless asked otherwise.
    let elsewhere = f
        .ok(&["add", "elsewhere", "--project", "other"])
        .trim()
        .parse::<i64>()
        .unwrap();
    f.ok(&["start", &elsewhere.to_string()]);
    f.age_task(elsewhere, 3 * 3600);
    let out = f.ok(&["scan", "--project", "other"]);
    assert!(out.contains("no workdir"), "{out}");

    // The threshold is a plain duration, and a bad one is an error.
    let out = f.ok_in(&repo, &["scan", "--after", "2d"]);
    assert!(out.contains("break after 2d0h"), "{out}");
    let bad = f
        .command(&repo, &["scan", "--after", "soon"])
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(1));
    assert!(
        stderr(&bad).contains("cannot parse break-after duration 'soon'"),
        "{}",
        stderr(&bad)
    );
}

#[test]
fn workdir_is_recorded_from_the_repository_and_can_be_overridden() {
    let f = Fixture::new();
    let repo = repository(&f);

    // Inside a repository the task remembers it.
    let inside = f
        .ok_in(&repo, &["add", "inside"])
        .trim()
        .parse::<i64>()
        .unwrap();
    let workdir = f.json_in(&repo, &["show", &inside.to_string()])["task"]["workdir"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(workdir.ends_with("/repo"), "{workdir}");
    assert!(f.ok_in(&repo, &["path"]).contains("workdir "));

    // Outside one there is no guess, so nothing is recorded.
    let outside = f.add("outside");
    assert!(f.json(&["show", &outside.to_string()])["task"]["workdir"].is_null());
    assert!(!f.ok(&["path"]).contains("workdir "));

    // `start --workdir` sets it; a relative path is taken from the current directory.
    let nested = repo.join("a");
    std::fs::create_dir_all(&nested).unwrap();
    f.ok_in(&nested, &["start", &outside.to_string(), "--workdir", "."]);
    let task = f.json(&["show", &outside.to_string()])["task"].clone();
    assert!(
        task["workdir"].as_str().unwrap().ends_with("/repo/a"),
        "{task}"
    );
    assert!(
        f.ok(&["show", &outside.to_string()]).contains("workdir   "),
        "shown by `show`"
    );

    // `update` changes or clears it.
    let repo_text = repo.to_str().unwrap().to_string();
    f.ok(&["update", &outside.to_string(), "--workdir", &repo_text]);
    assert!(
        f.json(&["show", &outside.to_string()])["task"]["workdir"]
            .as_str()
            .unwrap()
            .ends_with("/repo")
    );
    f.ok(&["update", &outside.to_string(), "--workdir", ""]);
    assert!(f.json(&["show", &outside.to_string()])["task"]["workdir"].is_null());
}

#[test]
fn break_is_a_status_like_the_others() {
    let f = Fixture::new();
    let a = f.add("a");
    let b = f.add("b");
    f.ok(&["break", &a.to_string(), &b.to_string(), "--note", "quota"]);
    assert!(f.ok(&["show", &a.to_string()]).contains("status    break"));
    assert!(f.ok(&["show", &a.to_string()]).contains("note: quota"));
    assert_eq!(
        f.json(&["list", "--status", "break"])
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        f.json(&["list", "--status", "interrupted"])
            .as_array()
            .unwrap()
            .len(),
        2
    );
    // Break is open: it still needs work.
    assert_eq!(f.json(&["list"]).as_array().unwrap().len(), 2);
    f.ok(&["start", &a.to_string()]);
    assert_eq!(f.json(&["show", &a.to_string()])["task"]["status"], "doing");
    let synonyms = f.run(&["status", "paused", &b.to_string()]);
    assert!(synonyms.status.success(), "{}", stderr(&synonyms));
}

#[test]
fn projects_are_added_on_their_own_and_tasks_belong_to_them() {
    let f = Fixture::new();
    // Added ahead of any task: listed although empty, with what it is and where.
    let added = f.json(&[
        "project",
        "add",
        "api",
        "--desc",
        "the API",
        "--workdir",
        "api-dir",
    ]);
    assert_eq!(
        (added["project"].as_str(), added["description"].as_str()),
        (Some("api"), Some("the API"))
    );
    let dirs = added["dirs"].as_array().unwrap().clone();
    assert_eq!(dirs.len(), 1);
    assert!(dirs[0].as_str().unwrap().ends_with("/api-dir"));
    assert_eq!(
        (added["open"].as_i64(), added["total"].as_i64()),
        (Some(0), Some(0))
    );
    let list = f.ok(&["project", "list"]);
    assert!(
        list.contains("api") && list.contains("the API") && list.contains("api-dir"),
        "{list}"
    );
    assert!(
        f.ok(&["projects"]).contains("BREAK"),
        "the shortcut lists too"
    );
    let again = f.run(&["project", "add", "api"]);
    assert_eq!(again.status.code(), Some(1));
    assert!(
        stderr(&again).contains("already exists"),
        "{}",
        stderr(&again)
    );

    // Tasks belong to a project: by name, or by being moved there, subtasks included.
    let one = f
        .ok(&["add", "one", "--project", "api"])
        .trim()
        .parse()
        .unwrap();
    let two = f.add("two");
    let sub = f
        .ok(&["add", "sub", "--parent", &two.to_string()])
        .trim()
        .parse::<i64>()
        .unwrap();
    let moved = f.ok(&["move", "api", &two.to_string()]);
    assert!(moved.contains("#2"), "{moved}");
    for id in [one, two, sub] {
        assert_eq!(f.json(&["show", &id.to_string()])["task"]["project"], "api");
    }
    let log = f.ok(&["log", &sub.to_string()]);
    assert!(log.contains("project: _default → api"), "{log}");
    let show = f.ok(&["project", "show", "api"]);
    assert!(
        show.contains("the API") && show.contains("two") && show.contains("sub"),
        "{show}"
    );

    // A project spans several directories, attached and detached later; a
    // directory is one project's at a time.
    f.ok(&[
        "project",
        "add-dir",
        "api",
        "web-dir",
        "assets-dir",
        "web-dir",
    ]);
    let dirs_of = |project: &str| -> Vec<String> {
        f.json(&["projects"])
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["project"] == project)
            .unwrap()["dirs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|dir| {
                dir.as_str()
                    .unwrap()
                    .rsplit('/')
                    .next()
                    .unwrap()
                    .to_string()
            })
            .collect()
    };
    assert_eq!(
        dirs_of("api"),
        ["api-dir", "web-dir", "assets-dir"],
        "in the order attached, each once"
    );
    let taken = f.run(&["project", "add-dir", "_default", "web-dir"]);
    assert_eq!(taken.status.code(), Some(1));
    assert!(
        stderr(&taken).contains("belongs to project api"),
        "{}",
        stderr(&taken)
    );
    f.ok(&["project", "remove-dir", "api", "assets-dir"]);
    assert_eq!(dirs_of("api"), ["api-dir", "web-dir"]);
    let miss = f.run(&["project", "remove-dir", "api", "nowhere"]);
    assert_eq!(miss.status.code(), Some(1));
    assert!(stderr(&miss).contains("not attached"), "{}", stderr(&miss));
    let shown = f.ok(&["project", "show", "api"]);
    assert!(
        shown.contains("web-dir") && shown.contains("dirs"),
        "{shown}"
    );

    // The description can be cleared.
    f.ok(&["project", "set", "api", "--desc", ""]);
    let api = f
        .json(&["projects"])
        .as_array()
        .unwrap()
        .iter()
        .find(|project| project["project"] == "api")
        .unwrap()
        .clone();
    assert_eq!(api["description"], "");
    assert_eq!(
        (api["open"].as_i64(), api["total"].as_i64()),
        (Some(3), Some(3))
    );

    // A rename carries the tasks.
    let out = f.ok(&["project", "rename", "api", "core"]);
    assert!(out.contains("3 task(s) follow"), "{out}");
    assert_eq!(
        f.json(&["list", "--project", "core"])
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        f.json(&["list"]).as_array().unwrap().len(),
        0,
        "nothing left in _default"
    );

    // A project with tasks does not just disappear, and neither do they.
    let refused = f.run(&["project", "remove", "core"]);
    assert_eq!(refused.status.code(), Some(1));
    assert!(
        stderr(&refused).contains("still has 3 task(s)"),
        "{}",
        stderr(&refused)
    );
    let out = f.ok(&["project", "remove", "core", "--to", "_default"]);
    assert!(out.contains("3 task(s) moved to _default"), "{out}");
    assert_eq!(
        f.json(&["show", &one.to_string()])["task"]["project"],
        "_default"
    );
    assert!(!f.ok(&["projects"]).contains("core"));

    // Moving into a name nobody added yet creates that project.
    f.ok(&["move", "brand-new", &one.to_string()]);
    assert!(
        f.json(&["projects"])
            .as_array()
            .unwrap()
            .iter()
            .any(|project| project["project"] == "brand-new")
    );

    let missing = f.run(&["project", "show", "nope"]);
    assert_eq!(missing.status.code(), Some(1));
    assert!(
        stderr(&missing).contains("not found"),
        "{}",
        stderr(&missing)
    );
}

#[test]
fn a_registered_directory_decides_the_project() {
    let f = Fixture::new();
    // Two repositories with the same name: only their directories tell them apart.
    let one = f.dir.path().join("one").join("srv");
    let two = f.dir.path().join("two").join("srv");
    for repo in [&one, &two] {
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("src")).unwrap();
    }
    let first = f
        .ok_in(&one, &["add", "in one"])
        .trim()
        .parse::<i64>()
        .unwrap();
    assert_eq!(
        f.json(&["show", &first.to_string()])["task"]["project"],
        "srv"
    );

    f.ok(&[
        "project",
        "add",
        "second",
        "--workdir",
        two.to_str().unwrap(),
    ]);
    assert!(
        f.ok_in(&two.join("src"), &["path"])
            .contains("project second")
    );
    let second = f
        .ok_in(&two.join("src"), &["add", "in two"])
        .trim()
        .parse::<i64>()
        .unwrap();
    assert_eq!(
        f.json(&["show", &second.to_string()])["task"]["project"],
        "second"
    );
    assert_eq!(
        f.json(&["show", &first.to_string()])["task"]["project"],
        "srv",
        "the other one is untouched"
    );
    // The explicit flag still wins over the directory.
    assert!(
        f.ok_in(&two, &["--project", "elsewhere", "path"])
            .contains("project elsewhere")
    );

    // Outside any repository, the project's directory above decides. A project
    // may have several, and none need be a repository.
    let notes = f.dir.path().join("notes");
    let assets = f.dir.path().join("assets");
    std::fs::create_dir_all(notes.join("2026")).unwrap();
    std::fs::create_dir_all(&assets).unwrap();
    f.ok(&[
        "project",
        "add",
        "notes",
        "--workdir",
        notes.to_str().unwrap(),
        "--workdir",
        assets.to_str().unwrap(),
    ]);
    assert!(f.ok_in(&assets, &["path"]).contains("project notes"));
    let idea = f
        .ok_in(&notes.join("2026"), &["add", "idea"])
        .trim()
        .parse::<i64>()
        .unwrap();
    assert_eq!(
        f.json(&["show", &idea.to_string()])["task"]["project"],
        "notes"
    );

    // A worktree is its main repository's project, wherever it was checked out.
    let main = f.dir.path().join("main").join("shop");
    std::fs::create_dir_all(main.join(".git")).unwrap();
    let tree = f.dir.path().join("wt").join("shop-login");
    std::fs::create_dir_all(tree.join("src")).unwrap();
    std::fs::write(
        tree.join(".git"),
        format!("gitdir: {}/.git/worktrees/login\n", main.display()),
    )
    .unwrap();
    f.ok(&[
        "project",
        "add",
        "shop",
        "--workdir",
        main.to_str().unwrap(),
    ]);
    assert!(
        f.ok_in(&tree.join("src"), &["path"])
            .contains("project shop")
    );
    let in_tree = f
        .ok_in(&tree.join("src"), &["add", "in the worktree"])
        .trim()
        .parse::<i64>()
        .unwrap();
    let task = f.json(&["show", &in_tree.to_string()])["task"].clone();
    assert_eq!(
        task["project"], "shop",
        "not a project of the worktree's own"
    );
    assert!(
        task["workdir"]
            .as_str()
            .unwrap()
            .starts_with(tree.to_str().unwrap()),
        "watched where its files are: {}",
        task["workdir"]
    );

    // A repository nested under a registered directory keeps to itself.
    f.ok(&[
        "project",
        "add",
        "everything",
        "--workdir",
        f.dir.path().to_str().unwrap(),
    ]);
    let nested = f
        .ok_in(&one, &["add", "still srv"])
        .trim()
        .parse::<i64>()
        .unwrap();
    assert_eq!(
        f.json(&["show", &nested.to_string()])["task"]["project"],
        "srv"
    );
}
