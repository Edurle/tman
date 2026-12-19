//! End-to-end tests for background jobs: the real `tman` binary, the runner it
//! starts for itself, and real processes under real signals.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

/// Polls until `done` holds; the last value otherwise.
fn wait_for(mut done: impl FnMut() -> bool) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !done() {
        if std::time::Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(30));
    }
    true
}

fn text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// The state letter of a process in `/proc`, or `None` when it is gone.
fn state(pid: i64) -> Option<char> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(')')?.1.trim_start().chars().next()
}

fn field(pid: i64, name: &str) -> Option<i64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    status
        .lines()
        .find_map(|line| line.strip_prefix(name)?.trim().parse().ok())
}

/// The children of a process, in the order the kernel lists them.
fn children(pid: i64) -> Vec<i64> {
    std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"))
        .ok()
        .map(|text| {
            text.split_whitespace()
                .filter_map(|pid| pid.parse().ok())
                .collect()
        })
        .unwrap_or_default()
}

struct Fixture {
    dir: tempfile::TempDir,
    db: PathBuf,
}

impl Fixture {
    fn new() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db").join("tasks.sqlite");
        Fixture { dir, db }
    }

    fn command(&self, cwd: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tman"));
        command
            .current_dir(cwd)
            .env("TM_DB_PATH", &self.db)
            .env("TM_ACTOR", "tester")
            .env_remove("TM_PROJECT")
            .env_remove("NO_COLOR");
        command.args(args);
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(self.dir.path(), args).output().unwrap()
    }

    /// Runs a command that must succeed and returns its stdout, trimmed.
    fn ok(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert!(
            output.status.success(),
            "`tman {args:?}` failed: {}{}",
            text(&output),
            String::from_utf8_lossy(&output.stderr)
        );
        text(&output).trim().to_string()
    }

    /// What the database says of a job, read without going through tman, so
    /// that no runner is started by the looking.
    fn stored(&self, id: i64) -> (String, Option<i64>) {
        let conn = rusqlite::Connection::open(&self.db).unwrap();
        conn.query_row("SELECT status, pid FROM jobs WHERE id = ?1", [id], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let mut json_args = vec!["--json"];
        json_args.extend_from_slice(args);
        serde_json::from_str(&self.ok(&json_args)).unwrap()
    }

    /// Queues a command and returns its id.
    fn add(&self, command: &str) -> i64 {
        self.ok(&["job", "add", command]).trim().parse().unwrap()
    }

    fn job(&self, id: i64) -> Value {
        self.json(&["job", "show", &id.to_string()])["job"].clone()
    }

    /// The job, once `ready` holds of it; panics with what it was instead.
    fn settled(&self, id: i64, ready: impl Fn(&Value) -> bool + Copy) -> Value {
        assert!(
            wait_for(|| ready(&self.job(id))),
            "#{} is {:?}",
            id,
            self.job(id)
        );
        self.job(id)
    }

    /// Waits until the job is running and returns the id of its process, which
    /// for a simple command is the shell's own: `sh -c` execs it.
    fn running(&self, id: i64) -> i64 {
        let job = self.settled(id, |job| {
            job["status"] == "running" && !job["pid"].is_null()
        });
        job["pid"].as_i64().unwrap()
    }

    /// Whether a runner holds the database: the same look tman itself takes.
    fn runner_at_work(&self) -> bool {
        use std::os::fd::AsRawFd as _;
        let lock = self.db.with_file_name("tasks.sqlite.lock");
        if !lock.exists() {
            return false;
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(lock)
            .unwrap();
        // SAFETY: flock only takes a shared look at a lock file and lets go.
        let taken = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } == 0;
        !taken
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // Leave nothing running behind a test: stop every job, wait for the
        // runner to record it and go home, so its directory can go too.
        let _ = self.ok(&["job", "list"]);
        let jobs = self.json(&["job", "list", "--all-projects", "--all"]);
        let ids: Vec<String> = jobs
            .as_array()
            .unwrap()
            .iter()
            .filter(|job| {
                matches!(
                    job["status"].as_str(),
                    Some("queued" | "running" | "paused")
                )
            })
            .map(|job| job["id"].to_string())
            .collect();
        if !ids.is_empty() {
            let mut args = vec!["job", "cancel"];
            args.extend(ids.iter().map(String::as_str));
            let _ = self.run(&args);
        }
        if !wait_for(|| {
            self.json(&["job", "list", "--all-projects", "--all"])
                .as_array()
                .unwrap()
                .iter()
                .all(|job| job["pid"].is_null())
                && !self.runner_at_work()
        }) {
            eprintln!("the runner on {} is still at work", self.db.display());
        }
    }
}

#[test]
fn a_job_runs_by_itself_and_reports_how_it_went() {
    let f = Fixture::new();
    let id = f.add(
        "echo hello; echo err >&2; echo 60 > \"$TM_JOB_PROGRESS\"; echo 3/10 > \"$TM_JOB_PROGRESS\"; sleep 0.4",
    );
    assert_eq!(id, 1, "a fresh database numbers its first job 1");
    assert!(
        wait_for(|| f.runner_at_work()),
        "adding a job starts a runner for it"
    );

    let job = f.settled(id, |job| job["status"] == "succeeded");
    assert_eq!(
        (job["exit_code"].as_i64(), job["pid"].as_i64()),
        (Some(0), None)
    );
    assert!(job["pid"].is_null());
    assert!(job["finished_at"].as_str().unwrap().ends_with('Z'));
    assert_eq!(job["cwd"], f.dir.path().to_str().unwrap());
    assert_eq!(job["created_by"], "tester");
    assert_eq!(job["updated_by"], "runner");
    assert_eq!(
        (job["progress"].as_i64(), job["progress_text"].as_str()),
        (Some(30), Some("3/10"))
    );
    let shown = f.json(&["job", "show", "1"]);
    assert!(
        shown["output"].as_str().unwrap().contains("hello\nerr"),
        "{}",
        shown["output"]
    );
    let kinds: Vec<&str> = shown["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["created", "updated", "updated", "note"]);
    assert!(
        shown["events"][3]["body"]
            .as_str()
            .unwrap()
            .starts_with("exit code 0 after"),
        "{}",
        shown["events"][3]
    );

    // Still listed, since it only just ended; its output is kept next to the database.
    let list = f.ok(&["job", "list"]);
    assert!(list.contains("1  [x]   -  echo hello"), "{list}");
    let log = f.db.with_file_name("tasks.sqlite.jobs").join("1.log");
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "hello\nerr\n");
    assert_eq!(f.ok(&["job", "log", "1", "-n", "1"]), "err");

    let failed = f.add("echo no; exit 3");
    let failed = f.settled(failed, |job| job["status"] == "failed");
    assert_eq!(failed["exit_code"], 3);
    let shown = f.ok(&["job", "show", "2"]);
    assert!(
        shown.contains("status    failed") && shown.contains("exit code 3"),
        "{shown}"
    );
    assert!(shown.contains("status: running → failed"), "{shown}");
}

#[test]
fn pause_resume_and_cancel_reach_the_process() {
    let f = Fixture::new();
    assert_eq!(f.ok(&["job", "slots", "1"]), "1");
    let slow = f.add("sleep 30");
    let quick = f.add("echo quick");
    let pid = f.running(slow);
    assert_eq!(f.job(quick)["status"], "queued", "one slot, taken");
    assert!(
        field(pid, "PPid:").is_some_and(|ppid| ppid > 1),
        "under a runner"
    );

    // Paused: the process is suspended, and its slot goes to the next job.
    assert_eq!(f.ok(&["job", "pause", "1"]), "#1 [|] sleep 30");
    f.settled(quick, |job| job["status"] == "succeeded");
    let paused = f.job(slow);
    assert_eq!(paused["status"], "paused");
    assert_eq!(paused["pid"].as_i64(), Some(pid), "still its process");
    assert!(
        wait_for(|| state(pid) == Some('T')),
        "suspended: {:?}",
        state(pid)
    );
    assert_eq!(
        f.ok(&["job", "pause", "1"]),
        "#1 [|] sleep 30",
        "again: no complaint"
    );

    // Resumed: it runs on, with a new name and a new place in the queue.
    assert_eq!(f.ok(&["job", "resume", "1"]), "#1 [>] sleep 30");
    assert_eq!(
        f.ok(&[
            "job",
            "update",
            "1",
            "-p",
            "urgent",
            "--title",
            "the long nap"
        ]),
        "#1 [>] the long nap"
    );
    assert!(
        wait_for(|| state(pid) == Some('S')),
        "running again: {:?}",
        state(pid)
    );
    let shown = f.ok(&["job", "show", "1"]);
    assert!(shown.contains("#1 [>] the long nap (urgent)"), "{shown}");
    assert!(
        shown.contains("sleep 30"),
        "the command is still told: {shown}"
    );

    // Cancelled: asked to end, and the request recorded.
    assert_eq!(f.ok(&["job", "cancel", "1"]), "#1 [-] the long nap");
    let cancelled = f.settled(slow, |job| job["pid"].is_null());
    assert_eq!(cancelled["status"], "cancelled");
    assert_eq!(cancelled["exit_code"], 143);
    assert_eq!(cancelled["error"], "terminated by SIGTERM");
    assert!(wait_for(|| state(pid).is_none()), "the process is gone");

    let done = f.run(&["job", "pause", "1"]);
    assert_eq!(done.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&done.stderr).contains("already finished (cancelled)"));
    let mixed = f.run(&["job", "cancel", "1", "99"]);
    assert_eq!(mixed.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&mixed.stderr).contains("job #99 not found"));
}

#[test]
fn queueing_says_how_many_jobs_are_ahead() {
    let f = Fixture::new();
    assert_eq!(f.ok(&["job", "slots", "1"]), "1");
    // The first holds the only slot, so every job after it waits in the queue.
    let holder = f.add("sleep 30");
    f.running(holder);
    let first = f.json(&["job", "add", "sleep 0.1"]);
    assert_eq!(
        (
            first["id"].as_i64(),
            first["status"].as_str(),
            first["ahead"].as_u64(),
        ),
        (Some(2), Some("queued"), Some(0)),
        "{first}"
    );
    assert_eq!(f.json(&["job", "add", "sleep 0.1"])["ahead"], 1);
    // A higher priority goes before what is already waiting.
    assert_eq!(
        f.json(&["job", "add", "sleep 0.1", "-p", "urgent"])["ahead"],
        0
    );
    assert_eq!(
        f.json(&["job", "add", "sleep 0.1"])["ahead"],
        3,
        "the urgent one, and the two older of its own priority"
    );
    // Without --json the command still prints only the id.
    assert_eq!(f.ok(&["job", "add", "sleep 0.1"]), "6");
}

#[test]
fn priorities_decide_who_goes_first() {
    let f = Fixture::new();
    assert_eq!(f.ok(&["job", "slots", "1"]), "1");
    // All three wait while the first holds the only slot.
    let first = f.add("sleep 0.6");
    let low = f.add("sleep 0.1");
    let normal = f.add("sleep 0.1");
    f.running(first);
    // Promoted while it waits: it goes before the older one.
    f.ok(&["job", "update", &normal.to_string(), "-p", "urgent"]);
    let order = || -> Vec<i64> {
        [first, normal, low]
            .iter()
            .filter(|id| !f.job(**id)["started_at"].is_null())
            .copied()
            .collect()
    };
    assert!(
        wait_for(|| order().len() == 3),
        "all started: {:?}",
        order()
    );
    let events_of = |id: i64| f.json(&["job", "show", &id.to_string()])["events"].clone();
    // The order is in the ids of the history: the runner writes as it starts.
    let event_id = |id: i64| {
        events_of(id)
            .as_array()
            .unwrap()
            .iter()
            .find(|event| event["new_value"] == "running")
            .unwrap()["id"]
            .as_i64()
            .unwrap()
    };
    assert!(event_id(first) < event_id(normal) && event_id(normal) < event_id(low));
    for id in [first, normal, low] {
        f.settled(id, |job| job["status"] == "succeeded");
    }
    let list = f.json(&["job", "list", "--all"]);
    assert_eq!(list.as_array().unwrap().len(), 3);
    // What ended is newest first; with three jobs inside two seconds, all
    // that tells for sure is that the first to end comes last.
    let listed: Vec<i64> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|job| job["id"].as_i64().unwrap())
        .collect();
    assert_eq!(listed.last(), Some(&first), "{listed:?}");
    assert_eq!(
        f.json(&["job", "list", "-s", "succeeded"])
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert!(
        f.json(&["job", "list", "-s", "active"])
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        f.json(&["job", "list", "-s", "queued"])
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        f.json(&["job", "list", "-s", "done"])
            .as_array()
            .unwrap()
            .len(),
        3,
        "synonyms count"
    );
}

#[test]
fn a_runner_killed_on_the_job_is_replaced_and_its_jobs_cleaned_up() {
    let f = Fixture::new();
    let simple = f.add("sleep 30");
    let compound = f.add("sleep 30; echo never");
    let simple_pid = f.running(simple);
    let compound_pid = f.running(compound);
    // What a job records is its shell, the runner's own child; the command
    // runs under that shell, in the job's process group.
    assert!(
        wait_for(|| children(compound_pid).len() == 1),
        "the shell started its command"
    );
    let orphans = [children(simple_pid)[0], children(compound_pid)[0]];
    for (shell, command) in [(simple_pid, orphans[0]), (compound_pid, orphans[1])] {
        assert_eq!(field(command, "PPid:"), Some(shell));
    }
    let runner = field(simple_pid, "PPid:").unwrap();
    assert_eq!(
        field(compound_pid, "PPid:"),
        Some(runner),
        "one runner for both"
    );

    // SAFETY: the runner is a process this test started, through tman.
    unsafe { libc::kill(runner as i32, libc::SIGKILL) };
    assert!(wait_for(|| state(runner).is_none()), "the runner is gone");
    // The shells were told to die with their runner; what they had started
    // goes on without them, and nobody is left who knows.
    assert!(wait_for(
        || state(simple_pid).is_none() && state(compound_pid).is_none()
    ));
    let diagnose = || {
        let conn = rusqlite::Connection::open(&f.db).unwrap();
        let rows: Vec<(i64, String, Option<i64>)> = conn
            .prepare("SELECT id, status, pid FROM jobs ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let history: Vec<String> = conn
            .prepare(
                "SELECT job_id, actor, kind, field, new_value, body FROM job_events ORDER BY id",
            )
            .unwrap()
            .query_map([], |row| {
                Ok(format!(
                    "#{} {} {} {:?} {:?} {:?}",
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?
                ))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        format!(
            "rows {rows:?}\nhistory {history:?}\nrunner {} {:?}, shells {:?}, orphans {:?}\nrunner.log: {}",
            runner,
            state(runner),
            [
                (simple_pid, state(simple_pid), field(simple_pid, "PPid:")),
                (
                    compound_pid,
                    state(compound_pid),
                    field(compound_pid, "PPid:")
                )
            ],
            orphans
                .iter()
                .map(|pid| (*pid, state(*pid), field(*pid, "PPid:"), children(*pid)))
                .collect::<Vec<_>>(),
            std::fs::read_to_string(f.db.with_file_name("tasks.sqlite.jobs").join("runner.log"))
                .unwrap_or_default()
        )
    };
    assert!(
        orphans.iter().all(|pid| state(*pid).is_some()),
        "still running: {}",
        diagnose()
    );
    assert_eq!(
        f.stored(simple),
        ("running".to_string(), Some(simple_pid)),
        "nobody is left to record what happened: {}",
        diagnose()
    );

    // The next command that looks marks them interrupted, and ends what is left.
    let simple = f.settled(simple, |job| job["status"] == "failed");
    assert!(
        simple["error"]
            .as_str()
            .unwrap()
            .starts_with("interrupted: the job runner stopped"),
        "{}",
        simple["error"]
    );
    assert!(simple["pid"].is_null());
    assert!(
        f.ok(&["job", "show", "1"])
            .contains("interrupted: the job runner stopped")
    );
    f.settled(compound, |job| {
        job["status"] == "failed" && job["pid"].is_null()
    });
    assert!(
        wait_for(|| orphans.iter().all(|pid| state(*pid).is_none())),
        "killed by the next runner, group by group"
    );
}

#[test]
fn jobs_belong_to_the_project_they_were_started_in() {
    let f = Fixture::new();
    let repo = f.dir.path().join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    let id = f
        .command(&repo, &["job", "add", "echo hi", "--json"])
        .output()
        .unwrap();
    let added: Value = serde_json::from_str(&text(&id)).unwrap();
    assert_eq!(added["project"], "repo");
    f.settled(added["id"].as_i64().unwrap(), |job| {
        job["status"] == "succeeded"
    });
    assert!(
        f.ok(&["job", "list"]).contains("No jobs."),
        "another project's job is not this one's"
    );
    assert!(
        f.ok(&["job", "list", "--project", "repo"])
            .contains("1  [x]"),
        "it only just ended"
    );
    assert!(
        f.ok(&["job", "list", "--project", "repo", "--all"])
            .contains("echo hi")
    );
    assert!(f.ok(&["job", "list", "--all-projects"]).contains("echo hi"));
    assert!(
        f.ok(&["job", "list", "--project", "elsewhere"])
            .contains("No jobs.")
    );

    // Output is kept where the command ran it, and cleaned up on request.
    f.ok(&["job", "slots", "4"]);
    assert_eq!(f.ok(&["job", "slots"]), "4");
    let before = chrono::Utc::now().timestamp() - 8 * 86_400;
    let conn = rusqlite::Connection::open(&f.db).unwrap();
    conn.execute("UPDATE jobs SET finished_at = ?1", [before])
        .unwrap();
    drop(conn);
    assert_eq!(f.ok(&["job", "clean"]), "removed 1 job(s) and their output");
    assert!(
        !f.db
            .with_file_name("tasks.sqlite.jobs")
            .join("1.log")
            .exists()
    );
    assert_eq!(f.ok(&["job", "clean"]), "Nothing to remove.");
    assert_eq!(
        f.json(&["job", "list", "--all"]).as_array().unwrap().len(),
        0
    );
}

#[test]
fn jobs_refuse_what_makes_no_sense() {
    let f = Fixture::new();
    let bad = f.run(&["job", "add", "   "]);
    assert_eq!(bad.status.code(), Some(1));
    let nowhere = f.run(&["job", "add", "ls", "--cwd", "/nowhere-at-all"]);
    assert_eq!(nowhere.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&nowhere.stderr).contains("is not a directory"));
    let slots = f.run(&["job", "slots", "0"]);
    assert_eq!(slots.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&slots.stderr).contains("between 1 and 64"));
    assert_eq!(f.run(&["job", "show", "9"]).status.code(), Some(1));
    assert_eq!(
        f.ok(&["job", "list"]),
        "No jobs. Queue one with: tman job add \"cargo test\""
    );
    assert_eq!(f.ok(&["job", "slots"]), "2", "the default");
    assert!(!f.runner_at_work(), "nothing to do: no runner started");
    for needle in [
        "tman job add",
        "tman job pause",
        "tman job slots",
        "TM_JOB_PROGRESS",
    ] {
        assert!(f.ok(&["guide"]).contains(needle), "guide lacks {needle:?}");
    }
    let output = f.ok(&["job", "--help"]);
    assert!(
        output.contains("pause") && output.contains("cancel"),
        "{output}"
    );
    assert!(
        !output.contains("Run the queue"),
        "the runner is not a command for users: {output}"
    );
}
