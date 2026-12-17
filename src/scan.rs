//! Interrupted-task detection.
//!
//! An agent that runs out of quota or loses its session leaves its task in
//! `doing` forever. What tells live work from a dead session is activity:
//! files changing in the task's working directory, or the task being touched
//! in tman. [`run`] looks at every doing task and, when neither happened for
//! `after` seconds, moves it to `break`. A break the scanner set is undone the
//! same way, once the directory changes again; breaks set by hand are not.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use serde::Serialize;

use crate::format;
use crate::model::{Status, Task, ser_iso};
use crate::store::{Query, Store};

/// Scanner changes are recorded as `scan:<who ran it>`, which is also what
/// marks a break as safe for the scanner to undo.
pub const SCAN_ACTOR_PREFIX: &str = "scan:";

/// Quiet time before a doing task counts as interrupted, in seconds.
pub const DEFAULT_AFTER: i64 = 60 * 60;

/// Directory names never descended into: version control, editor state and
/// generated trees change for reasons unrelated to the task, and walking the
/// big ones would dominate the scan.
pub const DEFAULT_IGNORE: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    ".idea",
    ".vscode",
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".tox",
    "target",
    "build",
    "dist",
];

/// Upper bound on the walk of one directory tree, so a pathological tree
/// cannot hold the scan (or the window) forever.
const WALK_BUDGET: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub struct ScanOptions {
    /// Quiet seconds before a doing task counts as interrupted.
    pub after: i64,
    /// Report what would change, but write nothing.
    pub dry_run: bool,
    /// Recorded as `scan:<actor>` on the changes the scan makes.
    pub actor: String,
    /// Directory names not descended into.
    pub ignore: HashSet<String>,
}

impl ScanOptions {
    pub fn new(after: i64, actor: impl Into<String>) -> ScanOptions {
        ScanOptions {
            after,
            dry_run: false,
            actor: actor.into(),
            ignore: default_ignore(),
        }
    }
}

/// Additional directory names to skip, on top of [`DEFAULT_IGNORE`].
pub fn default_ignore() -> HashSet<String> {
    DEFAULT_IGNORE.iter().map(|name| name.to_string()).collect()
}

/// What the scan did with one task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// Doing, and active recently enough.
    Active,
    /// Doing but quiet for longer than `after`: moved to break.
    Break,
    /// A scanner-set break whose directory changed again: moved back to doing.
    Resume,
    /// A scanner-set break whose directory is still quiet.
    StillBroken,
    /// A break set by hand: kept whatever the directory does.
    ManualBreak,
    /// The task has no working directory to look at.
    NoWorkdir,
    /// The working directory no longer exists or cannot be read.
    MissingWorkdir,
}

impl Verdict {
    /// Whether the scan changed the task.
    pub fn changes(self) -> bool {
        matches!(self, Verdict::Break | Verdict::Resume)
    }
}

#[derive(Debug, Serialize)]
pub struct Scanned {
    pub task: Task,
    /// The directories watched for the task; see [`watched_dirs`].
    pub workdirs: Vec<String>,
    /// Newest modification under any of them, unix seconds.
    pub last_change: Option<i64>,
    /// See [`idle_seconds`].
    pub idle_seconds: Option<i64>,
    pub action: Verdict,
}

#[derive(Debug, Serialize)]
pub struct ScanReport {
    #[serde(serialize_with = "ser_iso")]
    pub scanned_at: i64,
    pub after: i64,
    pub dry_run: bool,
    pub tasks: Vec<Scanned>,
}

impl ScanReport {
    pub fn changed(&self) -> Vec<i64> {
        self.tasks
            .iter()
            .filter(|scanned| scanned.action.changes())
            .map(|scanned| scanned.task.id)
            .collect()
    }
}

/// Where work on a task shows: the directory of the task itself, or else
/// every directory of its project.
pub fn watched_dirs<'a>(task: &'a Task, project_dirs: &'a [String]) -> Vec<&'a str> {
    match task.workdir.as_deref() {
        Some(dir) => vec![dir],
        None => project_dirs.iter().map(String::as_str).collect(),
    }
}

/// How long the task has been quiet at `at`: since the newest of `last_change`
/// (the newest file modification under the directories watched) and the task's own last
/// update, because an agent that only reports in tman is still working. The
/// scanner's own writes never move `updated_at`, so a break does not reset it.
pub fn idle_seconds(task: &Task, last_change: Option<i64>, at: i64) -> Option<i64> {
    let last = last_change?.max(task.updated_at);
    Some((at - last.min(at)).max(0))
}

/// Checks every doing and break task in `project` (every project when `None`)
/// against its working directory. `at` is "now" in unix seconds.
pub fn run(
    store: &mut Store,
    project: Option<&str>,
    options: &ScanOptions,
    at: i64,
) -> Result<ScanReport> {
    let query = Query {
        project: project.map(str::to_string),
        statuses: Some(vec![Status::Doing, Status::Break]),
        ..Query::default()
    };
    let project_dirs: HashMap<String, Vec<String>> = store
        .projects()?
        .into_iter()
        .map(|project| (project.project, project.dirs))
        .collect();
    let no_dirs: Vec<String> = Vec::new();
    let watched = |task: &Task| -> Vec<String> {
        watched_dirs(task, project_dirs.get(&task.project).unwrap_or(&no_dirs))
            .into_iter()
            .map(str::to_string)
            .collect()
    };

    // Walk first: it is by far the slow part, and every task is then judged on
    // a row read afterwards, so a change made during the walk is not trampled.
    // Tasks of one project usually share directories; walk each one once.
    let mut newest_by_dir: HashMap<String, Option<i64>> = HashMap::new();
    for task in store.list(&query)? {
        for dir in watched(&task) {
            newest_by_dir
                .entry(dir.clone())
                .or_insert_with(|| newest_mtime(Path::new(&dir), &options.ignore));
        }
    }

    let mut tasks = Vec::new();
    for task in store.list(&query)? {
        let mut action = Verdict::Active;
        let dirs = watched(&task);
        if dirs.is_empty() {
            action = Verdict::NoWorkdir;
        }
        // The newest change in any directory watched counts. One that cannot be
        // read is looked past as long as another can.
        let changes: Vec<Option<i64>> = dirs
            .iter()
            .map(|dir| {
                *newest_by_dir
                    .entry(dir.clone())
                    .or_insert_with(|| newest_mtime(Path::new(dir), &options.ignore))
            })
            .collect();
        let last_change = changes.into_iter().flatten().max();
        if !dirs.is_empty() && last_change.is_none() {
            action = Verdict::MissingWorkdir;
        }
        let idle = idle_seconds(&task, last_change, at);

        let mut change = None;
        if let (Some(last_change), Some(idle)) = (last_change, idle) {
            let dirs = dirs.join(", ");
            match task.status {
                Status::Doing if idle >= options.after => {
                    action = Verdict::Break;
                    change = Some((
                        Status::Break,
                        format!(
                            "auto-break: no changes in {dirs} for {}",
                            format::elapsed(idle)
                        ),
                    ));
                }
                Status::Break => {
                    // Resumed only if the directories changed after the break and are
                    // still lively; otherwise the interruption simply continues.
                    match scan_break_at(store, task.id)? {
                        None => action = Verdict::ManualBreak,
                        Some(broke_at)
                            if last_change > broke_at && at - last_change < options.after =>
                        {
                            action = Verdict::Resume;
                            change = Some((
                                Status::Doing,
                                format!(
                                    "auto-resume: {dirs} changed again {} ago",
                                    format::elapsed(at - last_change)
                                ),
                            ));
                        }
                        Some(_) => action = Verdict::StillBroken,
                    }
                }
                _ => {}
            }
        }

        let mut task = task;
        if let Some((status, note)) = change
            && !options.dry_run
        {
            task = store.scan_status(
                task.id,
                status,
                &note,
                &format!("{SCAN_ACTOR_PREFIX}{}", options.actor),
            )?;
        }
        tasks.push(Scanned {
            task,
            workdirs: dirs,
            last_change,
            idle_seconds: idle,
            action,
        });
    }

    if !options.dry_run {
        store.meta_set(LAST_SCAN_KEY, &at.to_string())?;
    }
    Ok(ScanReport {
        scanned_at: at,
        after: options.after,
        dry_run: options.dry_run,
        tasks,
    })
}

/// `meta` key holding when the scanner last ran, as unix seconds.
pub const LAST_SCAN_KEY: &str = "last_scan_at";

/// When the scanner set the task's current break, if it did. A break set by
/// hand is never undone automatically.
fn scan_break_at(store: &Store, task_id: i64) -> Result<Option<i64>> {
    Ok(store.last_status_event(task_id)?.and_then(|event| {
        (event.new_value.as_deref() == Some(Status::Break.as_str())
            && event.actor.starts_with(SCAN_ACTOR_PREFIX))
        .then_some(event.at)
    }))
}

/// Newest modification time (unix seconds) of `root` and anything under it,
/// without following symlinks or entering `ignore`d names. A directory counts
/// through its own time, which moves when entries are added or removed in it.
/// `None` when `root` cannot be read.
pub fn newest_mtime(root: &Path, ignore: &HashSet<String>) -> Option<i64> {
    let deadline = Instant::now() + WALK_BUDGET;
    // An unreadable root is reported as unknown rather than as an empty tree.
    let mut newest: Option<i64> = std::fs::symlink_metadata(root)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .map(unix_seconds);
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if Instant::now() > deadline {
                return newest;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() {
                continue;
            }
            if kind.is_dir() {
                if ignore.contains(entry.file_name().to_string_lossy().as_ref()) {
                    continue;
                }
                stack.push(entry.path());
            }
            // `DirEntry::metadata` does not follow symlinks, so this is the entry's own time.
            if let Ok(modified) = entry.metadata().and_then(|meta| meta.modified()) {
                let secs = unix_seconds(modified);
                newest = Some(newest.map_or(secs, |seen| seen.max(secs)));
            }
        }
    }
    newest
}

fn unix_seconds(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Priority, now};
    use crate::store::{NewTask, TaskPatch};

    /// Creates `path` with a modification time `quiet_for` seconds before `at`.
    /// Creating a file also dates its directory, so that is aged the same way.
    fn touch(path: &Path, at: i64, quiet_for: i64) {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(path, "x").unwrap();
        age(path, at - quiet_for);
        if let Some(dir) = path.parent() {
            age(dir, at - quiet_for);
        }
    }

    fn age(path: &Path, mtime: i64) {
        std::fs::File::open(path)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(mtime as u64))
            .unwrap();
    }

    /// A doing task in `workdir`, whose last tman update was `quiet_for` seconds ago.
    fn doing(store: &mut Store, workdir: &Path, at: i64, quiet_for: i64) -> Task {
        let task = store
            .insert(NewTask {
                project: "p".into(),
                workdir: Some(workdir.to_string_lossy().into_owned()),
                parent_id: None,
                title: workdir.file_name().unwrap().to_string_lossy().into_owned(),
                description: String::new(),
                status: Status::Doing,
                priority: Priority::Normal,
                assignee: None,
                tags: vec![],
                due_at: None,
                actor: "tester".into(),
            })
            .unwrap();
        touch(&workdir.join("src.rs"), at, quiet_for);
        store.set_updated_at(task.id, at - quiet_for);
        task
    }

    #[test]
    fn newest_mtime_skips_ignored_names_and_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let at = now();
        touch(&root.join("src").join("main.rs"), at, 600);
        touch(&root.join("target").join("debug").join("bin"), at, 10);
        touch(&root.join("node_modules").join("dep"), at, 10);
        touch(&root.join(".git").join("index"), at, 5);
        std::os::unix::fs::symlink(
            root.join("target").join("debug").join("bin"),
            root.join("link"),
        )
        .unwrap();
        // Creating all of that dated the root itself.
        age(root, at - 600);

        let ignore = default_ignore();
        assert_eq!(newest_mtime(root, &ignore), Some(at - 600));
        assert_eq!(newest_mtime(&root.join("nowhere"), &ignore), None);
    }

    #[test]
    fn quiet_doing_task_breaks_and_resumes_when_work_returns() {
        let dir = tempfile::tempdir().unwrap();
        let workdir = dir.path().join("repo");
        let mut store = Store::open(&dir.path().join("db.sqlite")).unwrap();
        // Scans run at invented instants; the file and task times come from the
        // real clock just before `at`.
        let (at, later, much_later) = (now(), now() + 120, now() + 4200);
        let live = doing(&mut store, &workdir, at, 3600);
        let options = ScanOptions::new(3600, "tester");

        // An hour of silence: a dry run only reports.
        let report = run(
            &mut store,
            None,
            &ScanOptions {
                dry_run: true,
                ..options.clone()
            },
            at,
        )
        .unwrap();
        assert_eq!(report.tasks[0].action, Verdict::Break);
        assert_eq!(store.get(live.id).unwrap().unwrap().status, Status::Doing);
        assert!(
            store.meta_get(LAST_SCAN_KEY).unwrap().is_none(),
            "a dry run leaves no trace"
        );

        let report = run(&mut store, None, &options, at).unwrap();
        assert_eq!(report.changed(), vec![live.id]);
        let broken = store.get(live.id).unwrap().unwrap();
        assert_eq!(broken.status, Status::Break);
        assert_eq!(
            (broken.updated_at, broken.updated_by.as_str()),
            (at - 3600, "tester"),
            "the scanner reports on the task; it does not touch it"
        );
        let event = store.last_status_event(live.id).unwrap().unwrap();
        assert_eq!(event.new_value.as_deref(), Some("break"));
        assert_eq!(event.actor, "scan:tester");
        assert_eq!(
            store.meta_get(LAST_SCAN_KEY).unwrap().as_deref(),
            Some(at.to_string().as_str())
        );
        // The break the scanner wrote is not a sign of life: the clock keeps running.
        assert_eq!(report.tasks[0].idle_seconds, Some(3600));

        // Still quiet: stays broken rather than flapping.
        let report = run(&mut store, None, &options, later).unwrap();
        assert_eq!(report.tasks[0].action, Verdict::StillBroken);
        assert!(report.changed().is_empty());
        assert_eq!(report.tasks[0].idle_seconds, Some(later - (at - 3600)));

        // Work returns a minute before the next scan: back to doing.
        touch(&workdir.join("src.rs"), later, 60);
        let report = run(&mut store, None, &options, later).unwrap();
        assert_eq!(report.tasks[0].action, Verdict::Resume);
        assert_eq!(store.get(live.id).unwrap().unwrap().status, Status::Doing);

        // Silence again, for longer than the threshold: broken once more, and it stays so.
        let report = run(&mut store, None, &options, much_later).unwrap();
        assert_eq!(report.tasks[0].action, Verdict::Break);
        let report = run(&mut store, None, &options, much_later).unwrap();
        assert_eq!(report.tasks[0].action, Verdict::StillBroken);
        assert_eq!(store.get(live.id).unwrap().unwrap().status, Status::Break);
    }

    #[test]
    fn a_task_without_a_directory_is_watched_where_its_project_lives() {
        let dir = tempfile::tempdir().unwrap();
        let at = now();
        let mut store = Store::open(&dir.path().join("db.sqlite")).unwrap();
        let text = |path: &Path| path.to_string_lossy().into_owned();
        // A project may span several directories: a repository, a worktree, resources.
        let backend = dir.path().join("backend");
        let worktree = dir.path().join("worktree");
        let resources = dir.path().join("resources");
        store
            .project_add(
                "shop",
                "",
                &[text(&backend), text(&worktree), text(&resources)],
                "tester",
            )
            .unwrap();
        let task = store
            .insert(NewTask {
                project: "shop".into(),
                workdir: None,
                parent_id: None,
                title: "by name".into(),
                description: String::new(),
                status: Status::Doing,
                priority: Priority::Normal,
                assignee: None,
                tags: vec![],
                due_at: None,
                actor: "tester".into(),
            })
            .unwrap();
        for home in [&backend, &worktree, &resources] {
            touch(&home.join("src.rs"), at, 2 * 3600);
        }
        store.set_updated_at(task.id, at - 2 * 3600);
        let options = ScanOptions::new(3600, "tester");
        let every = || [text(&backend), text(&worktree), text(&resources)];

        // Work in any one of them is work on the project.
        touch(&resources.join("notes.md"), at, 300);
        let report = run(&mut store, None, &options, at).unwrap();
        assert_eq!(
            report.tasks[0].action,
            Verdict::Active,
            "five minutes since the last change"
        );
        assert_eq!(report.tasks[0].workdirs, every());

        // Two quiet hours everywhere: broken.
        age(&resources.join("notes.md"), at - 2 * 3600);
        age(&resources, at - 2 * 3600);
        let report = run(&mut store, None, &options, at).unwrap();
        assert_eq!(report.tasks[0].action, Verdict::Break);
        assert_eq!(report.tasks[0].last_change, Some(at - 2 * 3600));

        // A directory of the task's own comes first.
        let own = dir.path().join("own");
        touch(&own.join("f"), at, 10);
        let task = store
            .update(
                task.id,
                &TaskPatch {
                    status: Some(Status::Doing),
                    workdir: Some(Some(text(&own))),
                    ..Default::default()
                },
                "tester",
            )
            .unwrap();
        store.set_updated_at(task.id, at - 2 * 3600);
        let report = run(&mut store, None, &options, at).unwrap();
        assert_eq!(report.tasks[0].action, Verdict::Active);
        assert_eq!(report.tasks[0].workdirs, [text(&own)]);
    }

    #[test]
    fn active_hand_set_and_unlocated_tasks_are_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let at = now();
        let mut store = Store::open(&dir.path().join("db.sqlite")).unwrap();
        let options = ScanOptions::new(3600, "tester");
        let ids: Vec<i64> = Vec::new();
        let _ = ids;

        // Files keep changing: active.
        let busy = doing(&mut store, &dir.path().join("busy"), at, 10 * 3600);
        touch(&dir.path().join("busy").join("f"), at, 300);

        // The directory is quiet, but the task itself was touched in tman a minute ago.
        let touched = doing(&mut store, &dir.path().join("touched"), at, 60);

        // Broken by hand: never resumed by the scanner, even when files move.
        let hand_dir = dir.path().join("hand");
        let hand = store
            .insert(NewTask {
                project: "p".into(),
                workdir: Some(hand_dir.to_string_lossy().into_owned()),
                parent_id: None,
                title: "hand".into(),
                description: String::new(),
                status: Status::Todo,
                priority: Priority::Normal,
                assignee: None,
                tags: vec![],
                due_at: None,
                actor: "tester".into(),
            })
            .unwrap();
        store
            .update(
                hand.id,
                &TaskPatch {
                    status: Some(Status::Break),
                    ..Default::default()
                },
                "zcode",
            )
            .unwrap();
        touch(&hand_dir.join("f"), at, 30);

        // The directory is gone, or was never recorded.
        let nowhere = doing(&mut store, &dir.path().join("gone"), at, 9 * 3600);
        std::fs::remove_dir_all(dir.path().join("gone")).unwrap();
        let mut unlocated = NewTask {
            project: "p".into(),
            workdir: None,
            parent_id: None,
            title: "unlocated".into(),
            description: String::new(),
            status: Status::Doing,
            priority: Priority::Normal,
            assignee: None,
            tags: vec![],
            due_at: None,
            actor: "tester".into(),
        };
        unlocated.workdir = None;
        unlocated.title = "unlocated".into();
        let unlocated = store.insert(unlocated).unwrap();

        let report = run(&mut store, None, &options, at).unwrap();
        let verdict = |id| {
            report
                .tasks
                .iter()
                .find(|scanned| scanned.task.id == id)
                .unwrap()
                .action
        };
        assert_eq!(verdict(busy.id), Verdict::Active);
        assert_eq!(verdict(touched.id), Verdict::Active);
        assert_eq!(verdict(hand.id), Verdict::ManualBreak);
        assert_eq!(verdict(nowhere.id), Verdict::MissingWorkdir);
        assert_eq!(verdict(unlocated.id), Verdict::NoWorkdir);
        assert!(report.changed().is_empty());
        assert_eq!(store.get(hand.id).unwrap().unwrap().updated_by, "zcode");
    }
}
