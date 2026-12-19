//! The job runner: the one process that starts queued commands and watches them.
//!
//! `tman job add` only writes a row. Whoever leaves a job waiting also makes
//! sure a runner is at work ([`ensure_running`]), and a runner that finds
//! another one already holding the database steps aside. That hold is an
//! `flock` on a file next to the database, which the kernel releases however
//! the holder ends: a runner that crashes leaves no stale authority behind.
//!
//! A runner owns its jobs' processes and nothing else about them. Each command
//! runs as `sh -c` in a process group of its own, so pause, resume and stop
//! reach the whole tree (anything that moves to a group of its own escapes
//! them). What the owner asks of a job is written to the database as its
//! status; the runner reads that several times a second and does it to the
//! process. The runner never decides a job's status on its own: it starts
//! processes, and records how they end.
//!
//! A job's process outlives its runner only by accident, the runner having
//! been killed. The shell is told to die with the runner, and whatever it left
//! running is killed by the next runner, which also marks those jobs
//! interrupted.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use crate::format as fmt;
use crate::jobs::store::Outcome;
use crate::jobs::{self, Job, JobStatus, Progress};
use crate::model::now;
use crate::store::Store;
use anyhow::{Context as _, Result};

/// Name recorded on what the runner does to a job.
pub const ACTOR: &str = "runner";

/// How often the runner looks at its processes and the database.
const TICK: Duration = Duration::from_millis(200);

/// How long a starter waits for the runner it started to show up at work.
const STARTUP_WAIT: Duration = Duration::from_millis(500);

/// Knobs of the loop, in time: how long each wait is.
#[derive(Debug, Clone)]
pub struct Options {
    /// A runner with nothing left to do exits after this long, so it does not
    /// sit on a machine that queues a job once a day.
    pub idle_exit: Duration,
    /// How long a cancelled command gets to exit on its own before it is killed.
    pub kill_grace: Duration,
    /// How long a starting runner keeps trying for the lock before deciding
    /// another one holds it.
    pub lock_wait: Duration,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            idle_exit: Duration::from_secs(3),
            kill_grace: Duration::from_secs(5),
            lock_wait: Duration::from_secs(1),
        }
    }
}

/// Runs the queue until nothing is left to do. `false` at once when another
/// runner already holds this database.
pub fn run(db_path: &Path, options: &Options) -> Result<bool> {
    let Some(_lock) = take_lock(db_path, options.lock_wait)? else {
        return Ok(false);
    };
    match Runner::open(db_path) {
        Ok(mut runner) => {
            let outcome = runner.turn(options);
            let summary = match &outcome {
                Ok(()) => "stopped: nothing left to do".to_string(),
                Err(error) => format!("stopped: {error:#}"),
            };
            runner.note(&summary);
            outcome
        }
        Err(error) => Err(error),
    }
    .map(|()| true)
}

/// Whether a runner is at work on this database.
pub fn is_running(db_path: &Path) -> bool {
    // No lock file yet: no runner has ever run here. Looking must not create it.
    jobs::lock_path(db_path).exists() && lock(db_path, true).is_ok_and(|held| held.is_none())
}

/// Makes sure a runner is at work, starting one if not. Returns it when one
/// was started: it is not waited for, since a runner outlives whoever starts
/// it. A caller that goes on living should keep the child and reap it; one
/// that exits now can leave that to init.
pub fn ensure_running(db_path: &Path) -> Result<Option<Child>> {
    if is_running(db_path) {
        return Ok(None);
    }
    let exe = std::env::current_exe()
        .context("cannot find the tman executable to start the job runner with")?;
    let mut command = Command::new(exe);
    // Its own process group, with nothing connected to a terminal.
    command
        .args(["job", "run"])
        .arg("--db")
        .arg(db_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    let child = command.spawn().context("cannot start the job runner")?;
    // A runner takes a few milliseconds to take the lock. Until it has, the
    // next look would start another one, so wait that out here.
    let deadline = Instant::now() + STARTUP_WAIT;
    while !is_running(db_path) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(Some(child))
}

/// Whether jobs are waiting on a runner and none is at work. What is waiting
/// is in the database, so any command that notices can do something about it.
pub fn is_needed(store: &mut Store, db_path: &Path) -> Result<bool> {
    Ok(store.jobs_awaiting_runner()? > 0 && !is_running(db_path))
}

/// Starts a runner when [`is_needed`] says so.
pub fn ensure_for(store: &mut Store, db_path: &Path) -> Result<Option<Child>> {
    if is_needed(store, db_path)? {
        ensure_running(db_path)
    } else {
        Ok(None)
    }
}

/// The runner's hold on a database: an exclusive lock, let go when dropped.
struct RunnerLock {
    _file: File,
}

/// Locks for the runner, giving a passing look a moment to let go: a look
/// takes a shared lock for an instant, and mistaking one for another runner
/// would leave the queue unworked.
fn take_lock(db_path: &Path, wait: Duration) -> Result<Option<RunnerLock>> {
    let deadline = Instant::now() + wait;
    loop {
        match lock(db_path, false)? {
            Some(lock) => return Ok(Some(lock)),
            None if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            None => return Ok(None),
        }
    }
}

/// `None` when someone else holds the lock. A shared lock is what a look at
/// "is a runner at work" takes; it does not disturb the runner's own.
fn lock(db_path: &Path, shared: bool) -> Result<Option<RunnerLock>> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(jobs::lock_path(db_path))
        .with_context(|| format!("open the job runner lock for {}", db_path.display()))?;
    let operation = libc::LOCK_NB | if shared { libc::LOCK_SH } else { libc::LOCK_EX };
    // SAFETY: flock takes the descriptor of a file that is kept open for as
    // long as the lock is to last.
    if unsafe { libc::flock(file.as_raw_fd(), operation) } == 0 {
        Ok(Some(RunnerLock { _file: file }))
    } else {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::WouldBlock {
            Ok(None)
        } else {
            Err(error).with_context(|| format!("lock {}", jobs::lock_path(db_path).display()))
        }
    }
}

/// What has been done to a job's process group so far.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Signalled {
    Running,
    Stopped,
    /// Asked to end at this time; killed if it has not by the grace period.
    Terminating(Instant),
}

struct Tracked {
    child: Child,
    signalled: Signalled,
    /// What the progress file last said, and when it was last read.
    progress: Progress,
    reported_at: Option<SystemTime>,
}

struct Runner {
    store: Store,
    db_path: PathBuf,
    /// The jobs whose commands are running, by id.
    children: HashMap<i64, Tracked>,
    /// Since when there has been nothing to do.
    idle_since: Option<Instant>,
}

impl Runner {
    fn open(db_path: &Path) -> Result<Runner> {
        std::fs::create_dir_all(jobs::log_dir(db_path))
            .with_context(|| format!("create {}", jobs::log_dir(db_path).display()))?;
        let mut store = Store::open(db_path)?;
        // The lock makes this the only runner, so every process still on
        // record belongs to one that is gone.
        for job in store.jobs_interrupted(ACTOR, now())? {
            // The shell was told to die with its runner; what it started is
            // still in its process group, which nothing else can have taken.
            if let Some(pid) = job.pid.filter(|pid| *pid > 1) {
                signal(pid as i32, libc::SIGKILL);
            }
        }
        Ok(Runner {
            store,
            db_path: db_path.to_path_buf(),
            children: HashMap::new(),
            idle_since: None,
        })
    }

    fn turn(&mut self, options: &Options) -> Result<()> {
        loop {
            self.reap()?;
            self.dispatch()?;
            // After dispatching, so a command started for a job that was
            // paused or cancelled meanwhile does not run on unheeded.
            self.reconcile(options.kill_grace)?;
            self.poll_progress()?;

            let busy = !self.children.is_empty() || self.store.jobs_awaiting_runner()? > 0;
            match (busy, self.idle_since) {
                (true, _) => self.idle_since = None,
                (false, None) => self.idle_since = Some(Instant::now()),
                (false, Some(since)) if since.elapsed() >= options.idle_exit => return Ok(()),
                (false, Some(_)) => {}
            }
            std::thread::sleep(TICK);
        }
    }

    /// Records the commands that have exited since the last look.
    fn reap(&mut self) -> Result<()> {
        let mut ended = Vec::new();
        for (id, tracked) in &mut self.children {
            if let Some(status) = tracked.child.try_wait()? {
                ended.push((*id, status));
            }
        }
        for (id, status) in ended {
            self.children.remove(&id);
            let job = self
                .store
                .job_get(id)?
                .context("job vanished while running")?;
            let ran = job.duration(now()).unwrap_or(0);
            let outcome = match status.signal() {
                None => Outcome {
                    status: if status.success() {
                        JobStatus::Succeeded
                    } else {
                        JobStatus::Failed
                    },
                    exit_code: status.code().map(i64::from),
                    error: None,
                    note: format!(
                        "exit code {} after {}",
                        status.code().unwrap_or(0),
                        fmt::elapsed(ran)
                    ),
                },
                Some(signal) => Outcome {
                    status: JobStatus::Failed,
                    // The convention shells set: 128 + the signal.
                    exit_code: Some(128 + i64::from(signal)),
                    error: Some(format!("terminated by {}", signal_name(signal))),
                    note: format!("{} after {}", signal_name(signal), fmt::elapsed(ran)),
                },
            };
            self.store.job_finish(id, outcome, ACTOR)?;
            // A job keeps its id, but a later one must not read this file as its own.
            let _ = std::fs::remove_file(jobs::progress_path(&self.db_path, id));
        }
        Ok(())
    }

    /// Starts commands until every slot is taken. A suspended job does not
    /// hold a slot: pausing is how a job lets the queue past it.
    fn dispatch(&mut self) -> Result<()> {
        let running = self
            .children
            .values()
            .filter(|tracked| tracked.signalled != Signalled::Stopped)
            .count();
        let free = self.store.job_slots().saturating_sub(running);
        for _ in 0..free {
            let Some(job) = self.store.job_claim_next(ACTOR, now())? else {
                break;
            };
            match self.spawn(&job) {
                Ok(child) => {
                    self.store
                        .job_set_pid(job.id, Some(i64::from(child.id())))?;
                    self.children.insert(
                        job.id,
                        Tracked {
                            child,
                            signalled: Signalled::Running,
                            progress: Progress::default(),
                            reported_at: None,
                        },
                    );
                }
                Err(error) => {
                    let in_dir = job
                        .cwd
                        .as_deref()
                        .map_or(String::new(), |cwd| format!(" in {cwd}"));
                    self.store.job_finish(
                        job.id,
                        Outcome {
                            status: JobStatus::Failed,
                            exit_code: None,
                            error: Some(format!("cannot start{in_dir}: {error:#}")),
                            note: format!("cannot start{in_dir}: {error:#}"),
                        },
                        ACTOR,
                    )?;
                }
            }
        }
        Ok(())
    }

    /// Starts a job's command: `sh -c` in its own process group, output on a
    /// file, told where to report progress and to die with the runner.
    fn spawn(&mut self, job: &Job) -> Result<Child> {
        let log = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(jobs::log_path(&self.db_path, job.id))?;
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(&job.command)
            .env("TM_JOB_ID", job.id.to_string())
            .env(
                "TM_JOB_PROGRESS",
                jobs::progress_path(&self.db_path, job.id),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::from(log.try_clone()?))
            .stderr(Stdio::from(log))
            .process_group(0);
        if let Some(cwd) = &job.cwd {
            command.current_dir(cwd);
        }
        die_with_parent(&mut command);
        Ok(command.spawn()?)
    }

    /// Does what each running job's status says to its process.
    fn reconcile(&mut self, kill_grace: Duration) -> Result<()> {
        if self.children.is_empty() {
            return Ok(());
        }
        for (id, status) in self.store.jobs_with_processes()? {
            let Some(tracked) = self.children.get_mut(&id) else {
                continue;
            };
            let pid = tracked.child.id() as i32;
            let signalled = tracked.signalled;
            let next = match (status, signalled) {
                (JobStatus::Paused, Signalled::Running) => {
                    signal(pid, libc::SIGSTOP);
                    Some(Signalled::Stopped)
                }
                (JobStatus::Running, Signalled::Stopped) => {
                    signal(pid, libc::SIGCONT);
                    Some(Signalled::Running)
                }
                (JobStatus::Cancelled, Signalled::Running | Signalled::Stopped) => {
                    // A suspended process has to run to take the request.
                    signal(pid, libc::SIGCONT);
                    signal(pid, libc::SIGTERM);
                    Some(Signalled::Terminating(Instant::now()))
                }
                (JobStatus::Cancelled, Signalled::Terminating(since))
                    if since.elapsed() >= kill_grace =>
                {
                    signal(pid, libc::SIGKILL);
                    None
                }
                _ => None,
            };
            if let Some(next) = next {
                tracked.signalled = next;
            }
        }
        Ok(())
    }

    /// Reads what each running command has reported since the last look.
    fn poll_progress(&mut self) -> Result<()> {
        let mut reported = Vec::new();
        for (id, tracked) in &mut self.children {
            if tracked.signalled != Signalled::Running {
                continue;
            }
            let path = jobs::progress_path(&self.db_path, *id);
            let modified = std::fs::metadata(&path)
                .and_then(|meta| meta.modified())
                .ok();
            if modified == tracked.reported_at {
                continue;
            }
            tracked.reported_at = modified;
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            let mut progress = jobs::parse_progress(&text);
            // A line of text does not undo a percentage the command gave before.
            if progress.percent.is_none() {
                progress.percent = tracked.progress.percent;
            }
            if progress != tracked.progress {
                tracked.progress = progress.clone();
                reported.push((*id, progress));
            }
        }
        for (id, progress) in reported {
            self.store.job_set_progress(id, &progress)?;
        }
        Ok(())
    }

    /// Adds a line to the runner's own log, next to the output it keeps. It
    /// is the only trace of what went wrong inside a process nobody watches.
    fn note(&self, line: &str) {
        let Ok(mut log) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(jobs::runner_log_path(&self.db_path))
        else {
            return;
        };
        let _ = writeln!(
            log,
            "{} pid {} {line}",
            fmt::local_time(now()),
            std::process::id()
        );
    }
}

/// Tells a command to end with the thread that starts it. Should that thread
/// end in the moment between the fork and this, the command would be left
/// running for no one, so it checks and leaves instead. Only Linux has it;
/// elsewhere a runner that dies leaves its commands running until the next
/// runner kills them.
#[cfg(target_os = "linux")]
fn die_with_parent(command: &mut Command) {
    let runner = std::process::id();
    // SAFETY: between fork and exec a process may call only what is
    // async-signal-safe. prctl, getppid and _exit are.
    unsafe {
        command.pre_exec(move || {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM, 0, 0, 0);
            if libc::getppid() != runner as libc::pid_t {
                libc::_exit(1);
            }
            Ok(())
        });
    }
}

#[cfg(not(target_os = "linux"))]
fn die_with_parent(_command: &mut Command) {}

/// Signals a job's whole process group. A group that is already gone is no
/// error: the job has simply ended, and that is recorded when it is reaped.
fn signal(pgid: i32, signal: i32) {
    // SAFETY: kill does nothing but send a signal, to a group this runner made.
    unsafe {
        libc::kill(-pgid, signal);
    }
}

fn signal_name(signal: i32) -> String {
    let name = match signal {
        libc::SIGHUP => "SIGHUP",
        libc::SIGINT => "SIGINT",
        libc::SIGQUIT => "SIGQUIT",
        libc::SIGABRT => "SIGABRT",
        libc::SIGKILL => "SIGKILL",
        libc::SIGPIPE => "SIGPIPE",
        libc::SIGTERM => "SIGTERM",
        libc::SIGSEGV => "SIGSEGV",
        _ => return format!("signal {signal}"),
    };
    name.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::{JobQuery, NewJob};
    use crate::model::Priority;

    /// Polls until `done` holds; false when it never did.
    fn wait_until(mut done: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !done() {
            if Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    }

    /// The state letter of a process in `/proc`: `R` running, `S` sleeping,
    /// `T` stopped. `None` when there is no such process any more.
    fn process_state(pid: i64) -> Option<char> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let after_name = stat.rsplit_once(')')?.1;
        after_name.trim_start().chars().next()
    }

    struct Bench {
        dir: tempfile::TempDir,
        db_path: PathBuf,
        runner: Option<std::thread::JoinHandle<()>>,
    }

    impl Bench {
        /// A fresh database that runs `slots` jobs at once, no runner yet.
        fn new(slots: usize) -> Bench {
            let dir = tempfile::tempdir().unwrap();
            let db_path = dir.path().join("jobs.sqlite");
            Store::open(&db_path).unwrap().set_job_slots(slots).unwrap();
            Bench {
                dir,
                db_path,
                runner: None,
            }
        }

        /// Starts a runner on its own thread, quick to give up on everything.
        fn start(&mut self) {
            let options = Options {
                idle_exit: Duration::from_millis(400),
                kill_grace: Duration::from_millis(600),
                lock_wait: Duration::from_millis(200),
            };
            let path = self.db_path.clone();
            self.runner = Some(std::thread::spawn(move || {
                let _ = run(&path, &options);
            }));
            assert!(
                wait_until(|| is_running(&self.db_path)),
                "the runner takes the lock"
            );
        }

        fn store(&self) -> Store {
            Store::open(&self.db_path).unwrap()
        }

        fn add(&self, command: &str, priority: Priority) -> i64 {
            self.store()
                .job_insert(NewJob {
                    project: "p".into(),
                    title: String::new(),
                    command: command.into(),
                    cwd: Some(self.dir.path().to_string_lossy().into_owned()),
                    priority,
                    actor: "tester".into(),
                })
                .unwrap()
                .id
        }

        fn job(&self, id: i64) -> Job {
            self.store().job_get(id).unwrap().unwrap()
        }

        fn status(&self, id: i64) -> JobStatus {
            self.job(id).status
        }

        /// Waits until the job has the status and is at rest in it: a job that
        /// is ending still has its process for a moment. Says what it had instead.
        fn settled(&self, id: i64, status: JobStatus) -> Job {
            let at_rest = || {
                let job = self.job(id);
                job.status == status && (status.is_active() || job.pid.is_none())
            };
            assert!(
                wait_until(at_rest),
                "#{id} is {}, not {status:?}",
                self.status(id).as_str()
            );
            self.job(id)
        }

        /// Waits until the job is running and returns its process id.
        fn running(&self, id: i64) -> i64 {
            self.settled(id, JobStatus::Running)
                .pid
                .unwrap_or_else(|| panic!("#{id} runs without a process"))
        }

        /// The job's history, oldest first, with how long a command took left
        /// out: that is the one thing that differs from run to run.
        fn history(&self, id: i64) -> Vec<String> {
            self.store()
                .job_events(id, 100)
                .unwrap()
                .into_iter()
                .rev()
                .map(|event| fmt::describe_event(&event))
                .map(|line| match line.split_once(" after") {
                    Some((head, _)) => format!("{head} after"),
                    None => line,
                })
                .collect()
        }
    }

    impl Drop for Bench {
        fn drop(&mut self) {
            // Leave nothing running: stop every job, then let the runner run
            // dry. What it started are children of its thread, which ends with it.
            if let Some(runner) = self.runner.take() {
                let mut store = Store::open(&self.db_path).unwrap();
                for job in store.job_list(&JobQuery::default()).unwrap() {
                    if job.status.is_active() {
                        let _ = store.job_cancel(job.id, "test");
                    }
                }
                drop(store);
                if !wait_until(|| !is_running(&self.db_path)) {
                    eprintln!(
                        "the runner on {} did not come to a stop",
                        self.db_path.display()
                    );
                    return;
                }
                let _ = runner.join();
            }
        }
    }

    /// The jobs in the order the runner started them, by history.
    fn start_order(bench: &Bench) -> Vec<i64> {
        let store = bench.store();
        let mut started: Vec<(i64, i64)> = Vec::new();
        let every = JobQuery {
            finished_since: Some(i64::MIN),
            ..JobQuery::default()
        };
        for job in store.job_list(&every).unwrap() {
            for event in store.job_events(job.id, 100).unwrap() {
                if event.field.as_deref() == Some("status")
                    && event.new_value.as_deref() == Some("running")
                {
                    started.push((event.id, job.id));
                }
            }
        }
        started.sort_unstable();
        started.into_iter().map(|(_, id)| id).collect()
    }

    #[test]
    fn a_runner_is_alone_on_a_database() {
        let mut bench = Bench::new(2);
        bench.start();
        let outsider = Options {
            lock_wait: Duration::from_millis(100),
            ..Options::default()
        };
        assert!(!run(&bench.db_path, &outsider).unwrap(), "steps aside");
        assert!(
            is_running(&bench.db_path),
            "and the first one keeps the lock"
        );
        assert!(!is_running(&bench.dir.path().join("never.sqlite")));
    }

    #[test]
    fn a_runner_is_needed_by_what_only_a_runner_can_move() {
        let bench = Bench::new(2);
        let mut store = bench.store();
        assert!(
            !is_needed(&mut store, &bench.db_path).unwrap(),
            "nothing to do"
        );
        let job = bench.add("sleep 30", Priority::Normal);
        assert!(is_needed(&mut store, &bench.db_path).unwrap(), "queued");
        store.job_pause(job, "tester").unwrap();
        assert!(
            !is_needed(&mut store, &bench.db_path).unwrap(),
            "held back, it waits for its owner"
        );
        store.job_resume(job, "tester").unwrap();
        assert!(
            is_needed(&mut store, &bench.db_path).unwrap(),
            "back in the queue"
        );
        // A process on record with no runner at work: the next one marks it interrupted.
        store
            .job_update(job, &crate::jobs::JobPatch::default(), "tester")
            .unwrap();
        store.job_set_pid(job, Some(1)).unwrap();
        assert!(is_needed(&mut store, &bench.db_path).unwrap());
    }

    #[test]
    fn commands_start_by_priority_and_take_turns_within_the_slots() {
        let mut bench = Bench::new(1);
        let low = bench.add("sleep 0.4", Priority::Low);
        let normal = bench.add("sleep 0.4", Priority::Normal);
        let urgent = bench.add("sleep 0.4", Priority::Urgent);
        bench.start();
        let urgent_pid = bench.running(urgent);
        assert_eq!(bench.job(urgent).pid, Some(urgent_pid));
        assert_eq!(
            bench.status(normal),
            JobStatus::Queued,
            "one slot, the urgent one in it"
        );
        assert_eq!(bench.status(low), JobStatus::Queued);
        // Slots are read as the runner goes, so more can start without restarting it.
        bench.store().set_job_slots(2).unwrap();
        assert!(wait_until(|| bench.status(normal) == JobStatus::Running));
        assert_eq!(bench.status(low), JobStatus::Queued, "both slots taken");
        for id in [low, normal, urgent] {
            bench.settled(id, JobStatus::Succeeded);
        }
        assert_eq!(
            start_order(&bench),
            [urgent, normal, low],
            "priority, then age"
        );
        assert_eq!(
            bench.history(low),
            [
                "created",
                "status: queued → running",
                "status: running → succeeded",
                "note: exit code 0 after"
            ]
        );
    }

    #[test]
    fn pause_suspends_a_command_and_lets_the_queue_past_it() {
        let mut bench = Bench::new(1);
        let slow = bench.add("sleep 30", Priority::Normal);
        bench.start();
        let pid = bench.running(slow);
        let quick = bench.add("echo quick", Priority::Normal);
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(bench.status(quick), JobStatus::Queued, "the slot is taken");

        // Paused: the command is suspended, not gone, and its slot is free.
        bench.store().job_pause(slow, "tester").unwrap();
        bench.settled(quick, JobStatus::Succeeded);
        let paused = bench.settled(slow, JobStatus::Paused);
        assert!(paused.finished_at.is_none(), "suspending is not finishing");
        assert_eq!(paused.pid, Some(pid), "still its process");
        assert!(
            wait_until(|| process_state(pid) == Some('T')),
            "suspended: {:?}",
            process_state(pid)
        );

        // Resumed: it goes on where it was, whatever the slots say.
        bench.store().job_resume(slow, "tester").unwrap();
        assert_eq!(bench.settled(slow, JobStatus::Running).pid, Some(pid));
        assert!(
            wait_until(|| process_state(pid) == Some('S')),
            "running again: {:?}",
            process_state(pid)
        );

        // Cancelled: asked to end, and recorded as ended by a signal.
        bench.store().job_cancel(slow, "tester").unwrap();
        let cancelled = bench.settled(slow, JobStatus::Cancelled);
        assert_eq!(cancelled.pid, None, "the process is gone");
        assert_eq!(cancelled.exit_code, Some(143));
        assert_eq!(cancelled.error.as_deref(), Some("terminated by SIGTERM"));
        assert!(wait_until(|| process_state(pid).is_none()));
        assert_eq!(
            bench.history(slow),
            [
                "created",
                "status: queued → running",
                "status: running → paused",
                "status: paused → running",
                "status: running → cancelled",
                "note: SIGTERM after",
            ]
        );
    }

    #[test]
    fn a_command_that_ignores_the_request_is_killed() {
        let mut bench = Bench::new(2);
        let stubborn = bench.add("trap '' TERM; while :; do sleep 1; done", Priority::Normal);
        bench.start();
        bench.running(stubborn);
        bench.store().job_cancel(stubborn, "tester").unwrap();
        let cancelled = bench.settled(stubborn, JobStatus::Cancelled);
        assert_eq!(cancelled.exit_code, Some(137), "SIGKILL in the end");
        assert_eq!(cancelled.error.as_deref(), Some("terminated by SIGKILL"));
    }

    #[test]
    fn how_a_command_ends_is_recorded_with_its_output() {
        let mut bench = Bench::new(2);
        let fine = bench.add("echo out; echo err >&2", Priority::Normal);
        let broken = bench.add("echo starting; exit 3", Priority::Normal);
        bench.start();
        let fine = bench.settled(fine, JobStatus::Succeeded);
        assert_eq!((fine.exit_code, fine.error), (Some(0), None));
        assert!(fine.finished_at >= fine.started_at);
        assert_eq!(
            std::fs::read_to_string(jobs::log_path(&bench.db_path, fine.id)).unwrap(),
            "out\nerr\n",
            "both streams, in order"
        );
        assert_eq!(
            bench.history(broken),
            [
                "created",
                "status: queued → running",
                "status: running → failed",
                "note: exit code 3 after",
            ]
        );
        assert_eq!(bench.job(broken).error, None, "the exit code says it all");
    }

    #[test]
    fn progress_is_what_the_command_reports() {
        let mut bench = Bench::new(2);
        let job = bench.add(
            "echo 40 > \"$TM_JOB_PROGRESS\"; sleep 0.6; echo 3/10 > \"$TM_JOB_PROGRESS\"; \
             sleep 0.6; echo downloading > \"$TM_JOB_PROGRESS\"; sleep 0.6",
            Priority::Normal,
        );
        bench.start();
        // Each report is left in place long enough to be seen before the next.
        bench.settled(job, JobStatus::Running);
        assert!(
            wait_until(|| bench.job(job).progress == Some(40)),
            "a percentage"
        );
        assert!(
            wait_until(|| bench.job(job).progress == Some(30)),
            "steps out of so many"
        );
        assert!(
            wait_until(|| bench.job(job).progress_text.as_deref() == Some("downloading")),
            "the last report wins"
        );
        let job = bench.settled(job, JobStatus::Succeeded);
        assert_eq!(
            (job.progress, job.progress_label()),
            (Some(30), "downloading".to_string())
        );
        assert!(
            !jobs::progress_path(&bench.db_path, job.id).exists(),
            "cleaned up"
        );
    }

    #[test]
    fn a_command_that_cannot_start_fails_right_away() {
        let mut bench = Bench::new(2);
        let job = bench
            .store()
            .job_insert(NewJob {
                project: "p".into(),
                title: String::new(),
                command: "echo hi".into(),
                cwd: Some(bench.dir.path().join("gone").to_string_lossy().into_owned()),
                priority: Priority::Normal,
                actor: "tester".into(),
            })
            .unwrap()
            .id;
        bench.start();
        assert!(wait_until(|| bench.status(job) == JobStatus::Failed));
        let error = bench.job(job).error.unwrap();
        assert!(
            error.starts_with("cannot start in ") && error.contains("gone"),
            "{error}"
        );
    }

    #[test]
    fn a_runner_with_nothing_to_do_lets_go() {
        let mut bench = Bench::new(2);
        let job = bench.add("sleep 0.3", Priority::Normal);
        bench.start();
        bench.settled(job, JobStatus::Succeeded);
        assert!(
            wait_until(|| !is_running(&bench.db_path)),
            "idle, it exits and the lock goes with it"
        );
        // Something waiting again: a runner is needed.
        let job = bench.add("sleep 0.3", Priority::Normal);
        assert!(is_needed(&mut bench.store(), &bench.db_path).unwrap());
        bench.start();
        bench.settled(job, JobStatus::Succeeded);
    }
}
