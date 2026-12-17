//! Desktop viewer built on GPUI: a read-mostly window over the same SQLite
//! file the CLI writes to. It never holds the database open between refreshes;
//! a background task re-reads it once a second, so agent activity shows up live.

mod render;
mod theme;

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use gpui::{
    App, AppContext as _, Bounds, Context, FocusHandle, ScrollStrategy, Task as GpuiTask,
    TaskExt as _, TitlebarOptions, UniformListScrollHandle, WindowBounds, WindowOptions, px, size,
};

use crate::model::{Event, ProjectSummary, Status, Task, now, tree_order};
use crate::scan::{self, ScanOptions};
use crate::store::{ParentFilter, Query, Store, TaskPatch};
use theme::Theme;

/// How often the window re-reads the database.
const POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Seconds between two looks for interrupted work.
const SCAN_INTERVAL: i64 = 5 * 60;

/// A task the last scan has not seen, because it started since, is looked at
/// this many seconds after the previous scan at the earliest.
const SCAN_RETRY: i64 = 10;

/// Whether a scan may start now. One that failed is only repeated on schedule,
/// so a broken database cannot put the window in a loop.
fn scan_due(attempted_at: Option<i64>, failed: bool, unseen: bool, now: i64) -> bool {
    match attempted_at {
        None => true,
        Some(at) if failed => now - at >= SCAN_INTERVAL,
        Some(at) => now - at >= if unseen { SCAN_RETRY } else { SCAN_INTERVAL },
    }
}

/// Which projects the list covers.
#[derive(Clone)]
pub enum Scope {
    All,
    Project(String),
}

impl Scope {
    fn project(&self) -> Option<String> {
        match self {
            Scope::All => None,
            Scope::Project(name) => Some(name.clone()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Filter {
    Open,
    Blocked,
    Break,
    Doing,
    Todo,
    Done,
    All,
}

impl Filter {
    pub(crate) const ALL: [Filter; 7] = [
        Filter::Open,
        Filter::Blocked,
        Filter::Break,
        Filter::Doing,
        Filter::Todo,
        Filter::Done,
        Filter::All,
    ];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Filter::Open => "Open",
            Filter::Blocked => "Blocked",
            Filter::Break => "Break",
            Filter::Doing => "Doing",
            Filter::Todo => "Todo",
            Filter::Done => "Done",
            Filter::All => "All",
        }
    }

    fn matches(self, status: Status) -> bool {
        match self {
            Filter::Open => status.is_open(),
            Filter::Blocked => status == Status::Blocked,
            Filter::Break => status == Status::Break,
            Filter::Doing => status == Status::Doing,
            Filter::Todo => status == Status::Todo,
            Filter::Done => status == Status::Done,
            Filter::All => true,
        }
    }
}

/// Everything shown about the selected task.
pub(crate) struct Detail {
    pub task: Task,
    pub children: Vec<Task>,
    /// Oldest first.
    pub events: Vec<Event>,
}

struct Snapshot {
    projects: Vec<ProjectSummary>,
    /// Every live task in scope, whatever its status, so filter chips can count
    /// and switching filters needs no database round trip.
    tasks: Vec<Task>,
    detail: Option<Detail>,
    at: i64,
}

/// What the last scan saw of a task's working directory.
#[derive(Clone)]
pub(crate) struct Activity {
    /// The directories that were looked at, so a task whose workdir, or whose
    /// project's directories, changed since is known to be stale.
    pub workdirs: Vec<String>,
    /// Newest modification under any of them, unix seconds; `None` when none
    /// could be read.
    pub last_change: Option<i64>,
}

/// A visible row: an index into `TaskApp::tasks` plus its nesting depth.
#[derive(Clone, Copy)]
pub(crate) struct Row {
    pub task: usize,
    pub depth: usize,
}

pub(crate) struct TaskApp {
    pub(crate) theme: Theme,
    pub(crate) scope: Scope,
    /// Project derived from the launching directory; marked in the sidebar.
    pub(crate) home_project: String,
    pub(crate) filter: Filter,
    pub(crate) projects: Vec<ProjectSummary>,
    pub(crate) tasks: Vec<Task>,
    pub(crate) rows: Vec<Row>,
    pub(crate) selected: Option<i64>,
    pub(crate) detail: Option<Detail>,
    pub(crate) refreshed_at: Option<i64>,
    pub(crate) error: Option<String>,
    /// Per task id, what the last scan saw; only doing and break tasks are in it.
    pub(crate) activity: HashMap<i64, Activity>,
    /// Quiet time after which a doing task counts as interrupted.
    pub(crate) after: i64,
    /// When the last scan finished.
    pub(crate) scanned_at: Option<i64>,
    /// When the last scan started, finished or not.
    scan_attempted_at: Option<i64>,
    /// The last scan failed; it is repeated on schedule only.
    scan_failed: bool,
    scanning: bool,
    /// A change is being written; further changes wait for it.
    pub(crate) busy: bool,
    /// The detail pane is asking which project the selected task should go to.
    pub(crate) moving: bool,
    pub(crate) focus_handle: FocusHandle,
    pub(crate) list_scroll: UniformListScrollHandle,
    db_path: PathBuf,
    /// Name recorded on changes made from the window.
    actor: String,
    /// A refresh is in flight; polling skips a beat rather than stacking reads.
    loading: bool,
    _poll: GpuiTask<()>,
}

/// Reads everything the window shows in one go. Runs on a background thread.
fn load(db_path: PathBuf, scope: Scope, selected: Option<i64>) -> Result<Snapshot> {
    let store = Store::open(&db_path)?;
    let projects = store.projects()?;
    let tasks = store.list(&Query {
        project: scope.project(),
        ..Query::default()
    })?;
    let detail = match selected {
        Some(id) => store.get(id)?.map(|task| {
            let children = store
                .list(&Query {
                    parent: ParentFilter::ChildrenOf(id),
                    ..Query::default()
                })
                .unwrap_or_default();
            let mut events = store.events(Some(id), None, 200).unwrap_or_default();
            events.reverse();
            Detail {
                task,
                children,
                events,
            }
        }),
        None => None,
    };
    Ok(Snapshot {
        projects,
        tasks,
        detail,
        at: crate::model::now(),
    })
}

/// The projects, by name, that `task` could be moved to: every one but its own.
fn move_targets<'a>(projects: &'a [ProjectSummary], task: &Task) -> Vec<&'a str> {
    projects
        .iter()
        .filter(|project| project.project != task.project)
        .map(|project| project.project.as_str())
        .collect()
}

/// The visible rows for `tasks` under `filter`: the filter applied, then
/// subtasks nested under their parents. `tasks` must already be in list order.
pub(crate) fn compute_rows(tasks: &[Task], filter: Filter) -> Vec<Row> {
    let index: HashMap<i64, usize> = tasks
        .iter()
        .enumerate()
        .map(|(i, task)| (task.id, i))
        .collect();
    let items: Vec<usize> = (0..tasks.len())
        .filter(|&i| filter.matches(tasks[i].status))
        .collect();
    tree_order(&items, |i| {
        tasks[i]
            .parent_id
            .and_then(|parent| index.get(&parent).copied())
    })
    .into_iter()
    .map(|(task, depth)| Row { task, depth })
    .collect()
}

/// The task a selection move lands on: the current row plus `step`, clamped to
/// the ends. Without a selection, forward moves pick the first row and backward
/// moves the last. `None` when nothing is visible.
pub(crate) fn stepped_selection(
    tasks: &[Task],
    rows: &[Row],
    selected: Option<i64>,
    step: i32,
) -> Option<i64> {
    let last = rows.len().checked_sub(1)?;
    let ids: Vec<i64> = rows.iter().map(|row| tasks[row.task].id).collect();
    let next = match selected.and_then(|id| ids.iter().position(|x| *x == id)) {
        Some(position) => (position as i32 + step).clamp(0, last as i32),
        None if step > 0 => 0,
        None => last as i32,
    };
    Some(ids[next as usize])
}

impl TaskApp {
    fn new(
        db_path: PathBuf,
        scope: Scope,
        home_project: String,
        selected: Option<i64>,
        cx: &mut Context<Self>,
    ) -> TaskApp {
        let poll = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(POLL_INTERVAL).await;
                // The entity is gone once the window closed; stop polling then.
                if this
                    .update(cx, |this, cx| {
                        this.refresh(cx);
                        this.scan_tick(cx);
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        let mut app = TaskApp {
            theme: Theme::dark(),
            actor: format!("gui:{}", crate::config::user_name()),
            home_project,
            scope,
            filter: Filter::Open,
            projects: Vec::new(),
            tasks: Vec::new(),
            rows: Vec::new(),
            selected,
            detail: None,
            refreshed_at: None,
            error: None,
            activity: HashMap::new(),
            after: crate::scan::DEFAULT_AFTER,
            scanned_at: None,
            scan_attempted_at: None,
            scan_failed: false,
            scanning: false,
            loading: false,
            busy: false,
            moving: false,
            focus_handle: cx.focus_handle(),
            list_scroll: UniformListScrollHandle::new(),
            db_path,
            _poll: poll,
        };
        app.refresh(cx);
        app.scan_for_breaks(cx);
        app
    }

    /// Re-reads the database on a background thread and swaps in the result.
    pub(crate) fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        self.loading = true;
        let db_path = self.db_path.clone();
        let scope = self.scope.clone();
        let selected = self.selected;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { load(db_path, scope, selected) })
                .await;
            this.update(cx, |this, cx| {
                this.loading = false;
                match result {
                    Ok(snapshot) => {
                        this.error = None;
                        this.apply(snapshot);
                    }
                    Err(error) => this.error = Some(format!("{error:#}")),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Looks for interrupted work: every doing and break task, in every
    /// project, against the files under its working directory. A task the scan
    /// moves is written to the database like any other change, signed
    /// `scan:gui:<user>`.
    fn scan_for_breaks(&mut self, cx: &mut Context<Self>) {
        if self.scanning {
            return;
        }
        self.scanning = true;
        self.scan_attempted_at = Some(now());
        let db_path = self.db_path.clone();
        let actor = self.actor.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let mut store = Store::open(&db_path)?;
                    let options = ScanOptions::new(crate::config::break_after(None)?, actor);
                    scan::run(&mut store, None, &options, now())
                })
                .await;
            this.update(cx, |this, cx| {
                this.scanning = false;
                match result {
                    Ok(report) => {
                        this.scan_failed = false;
                        this.after = report.after;
                        this.scanned_at = Some(report.scanned_at);
                        for scanned in &report.tasks {
                            this.activity.insert(
                                scanned.task.id,
                                Activity {
                                    workdirs: scanned.workdirs.clone(),
                                    last_change: scanned.last_change,
                                },
                            );
                        }
                        if !report.changed().is_empty() {
                            this.refresh(cx);
                        }
                    }
                    Err(error) => {
                        this.scan_failed = true;
                        this.error = Some(format!("{error:#}"));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Called with every poll: scans on schedule, or sooner when a doing or
    /// break task is around that the last scan has not seen, so its idle time
    /// shows without waiting for the next round.
    fn scan_tick(&mut self, cx: &mut Context<Self>) {
        let unseen = self
            .tasks
            .iter()
            .any(|task| matches!(task.status, Status::Doing | Status::Break) && !self.seen(task));
        if scan_due(self.scan_attempted_at, self.scan_failed, unseen, now()) {
            self.scan_for_breaks(cx);
        }
    }

    /// Where work on the task shows: the directory of its own, or else all of
    /// its project's.
    pub(crate) fn watched_dirs(&self, task: &Task) -> Vec<String> {
        let no_dirs: Vec<String> = Vec::new();
        let project_dirs = self
            .projects
            .iter()
            .find(|project| project.project == task.project)
            .map(|project| &project.dirs)
            .unwrap_or(&no_dirs);
        scan::watched_dirs(task, project_dirs)
            .into_iter()
            .map(str::to_string)
            .collect()
    }

    /// Whether the last scan looked at the directories now watched for the task.
    fn seen(&self, task: &Task) -> bool {
        let watched = self.watched_dirs(task);
        self.activity
            .get(&task.id)
            .is_some_and(|activity| activity.workdirs == watched)
    }

    /// How long the task's work has been quiet, as far as the last scan could
    /// tell; its clock keeps running from what it saw.
    pub(crate) fn idle(&self, task: &Task) -> Option<i64> {
        let activity = self.activity.get(&task.id)?;
        let watched = self.watched_dirs(task);
        (activity.workdirs == watched)
            .then(|| scan::idle_seconds(task, activity.last_change, now()))
            .flatten()
    }

    fn apply(&mut self, snapshot: Snapshot) {
        let shown = self.detail.as_ref().map(|detail| detail.task.id);
        self.projects = snapshot.projects;
        self.tasks = snapshot.tasks;
        self.detail = snapshot.detail;
        // A task that no longer exists (deleted from the CLI) drops out of the pane.
        if self.detail.is_none() {
            self.selected = None;
        }
        // The move chips belong to the task they were opened for.
        if self.detail.as_ref().map(|detail| detail.task.id) != shown {
            self.moving = false;
        }
        self.refreshed_at = Some(snapshot.at);
        self.rebuild_rows();
    }

    /// Recomputes the visible rows.
    fn rebuild_rows(&mut self) {
        self.rows = compute_rows(&self.tasks, self.filter);
    }

    pub(crate) fn set_filter(&mut self, filter: Filter, cx: &mut Context<Self>) {
        if self.filter != filter {
            self.filter = filter;
            self.rebuild_rows();
            cx.notify();
        }
    }

    pub(crate) fn set_scope(&mut self, scope: Scope, cx: &mut Context<Self>) {
        self.scope = scope;
        self.selected = None;
        self.detail = None;
        self.refresh(cx);
    }

    pub(crate) fn select(&mut self, id: i64, cx: &mut Context<Self>) {
        self.selected = Some(id);
        self.moving = false;
        // Scroll only when the row is out of view, so stepping through the list does not jump.
        if let Some(ix) = self
            .rows
            .iter()
            .position(|row| self.tasks[row.task].id == id)
        {
            self.list_scroll.scroll_to_item(ix, ScrollStrategy::Nearest);
        }
        self.refresh(cx);
    }

    /// Runs `action` with the selected task's id, if any.
    pub(crate) fn with_selected(
        &mut self,
        cx: &mut Context<Self>,
        action: impl FnOnce(&mut Self, i64, &mut Context<Self>),
    ) {
        if let Some(id) = self.selected {
            action(self, id, cx);
        }
    }

    /// Moves the selection through the visible rows; `step` may overshoot the ends.
    pub(crate) fn move_selection(&mut self, step: i32, cx: &mut Context<Self>) {
        if let Some(id) = stepped_selection(&self.tasks, &self.rows, self.selected, step) {
            self.select(id, cx);
        }
    }

    /// Done toggles back to todo; any other open status goes to done.
    pub(crate) fn toggle_done(&mut self, id: i64, cx: &mut Context<Self>) {
        let next = match self.detail.as_ref().map(|detail| detail.task.status) {
            Some(Status::Done | Status::Cancelled) => Status::Todo,
            Some(_) => Status::Done,
            None => return,
        };
        self.set_status(id, next, cx);
    }

    pub(crate) fn set_status(&mut self, id: i64, status: Status, cx: &mut Context<Self>) {
        self.patch_task(
            id,
            TaskPatch {
                status: Some(status),
                ..TaskPatch::default()
            },
            cx,
        );
    }

    /// Moves the task, subtasks included, to another project.
    pub(crate) fn move_task(&mut self, id: i64, project: &str, cx: &mut Context<Self>) {
        self.moving = false;
        self.patch_task(
            id,
            TaskPatch {
                project: Some(project.to_string()),
                ..TaskPatch::default()
            },
            cx,
        );
    }

    /// Writes a change on a background thread, then refreshes.
    fn patch_task(&mut self, id: i64, patch: TaskPatch, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        let db_path = self.db_path.clone();
        let actor = self.actor.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let mut store = Store::open(&db_path)?;
                    store.update(id, &patch, &actor)?;
                    Ok::<(), anyhow::Error>(())
                })
                .await;
            this.update(cx, |this, cx| {
                this.busy = false;
                this.error = result.err().map(|error| format!("{error:#}"));
                this.refresh(cx);
            })
            .ok();
        })
        .detach();
    }
}

/// Opens the viewer window. Returns when the window is closed.
pub fn run(
    db_path: PathBuf,
    scope: Scope,
    home_project: String,
    selected: Option<i64>,
) -> Result<()> {
    gpui_platform::application().run(move |cx: &mut App| {
        render::init(cx);
        let bounds = Bounds::centered(None, size(px(1280.), px(800.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(960.), px(600.))),
                titlebar: Some(TitlebarOptions {
                    title: Some("tman".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            move |window, cx| {
                let view = cx.new(|cx| TaskApp::new(db_path, scope, home_project, selected, cx));
                let focus_handle = view.read(cx).focus_handle.clone();
                window.focus(&focus_handle, cx);
                view
            },
        )
        .detach_and_log_err(cx);
        cx.activate(true);
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Priority;

    fn task(id: i64, parent_id: Option<i64>, status: Status) -> Task {
        Task {
            id,
            parent_id,
            project: "p".into(),
            workdir: None,
            title: format!("t{id}"),
            description: String::new(),
            status,
            priority: Priority::Normal,
            assignee: None,
            tags: vec![],
            due_at: None,
            created_at: 0,
            updated_at: 0,
            created_by: String::new(),
            updated_by: String::new(),
            deleted_at: None,
            children: None,
        }
    }

    #[test]
    fn rows_filter_then_nest() {
        // List order as the store returns it: blocked, break, doing, todo.
        let tasks = [
            task(1, None, Status::Blocked),
            task(6, None, Status::Break),
            task(2, Some(1), Status::Doing),
            task(3, Some(2), Status::Todo),
            task(4, None, Status::Done),
            task(5, Some(4), Status::Todo),
        ];
        let shape = |filter: Filter| {
            compute_rows(&tasks, filter)
                .iter()
                .map(|row| (tasks[row.task].id, row.depth))
                .collect::<Vec<_>>()
        };
        // A parent outside the filter drops out and its child becomes top-level.
        assert_eq!(
            shape(Filter::Open),
            vec![(1, 0), (2, 1), (3, 2), (6, 0), (5, 0)]
        );
        assert_eq!(
            shape(Filter::All),
            vec![(1, 0), (2, 1), (3, 2), (6, 0), (4, 0), (5, 1)]
        );
        assert_eq!(shape(Filter::Blocked), vec![(1, 0)]);
        assert_eq!(shape(Filter::Break), vec![(6, 0)]);
        assert_eq!(shape(Filter::Done), vec![(4, 0)]);
    }

    /// Drives the real view inside a display-less gpui app: the first snapshot
    /// loads, filters and selection move, and status changes land in the database.
    #[test]
    fn headless_view_follows_actions_and_writes_to_the_database() {
        use crate::store::NewTask;
        use gpui::{App, AppContext as _, AsyncApp};
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("tasks.sqlite");
        let mut store = Store::open(&db_path).unwrap();
        let mut seed = |title: &str, project: &str, status: Status| {
            store
                .insert(NewTask {
                    project: project.into(),
                    workdir: None,
                    parent_id: None,
                    title: title.into(),
                    description: String::new(),
                    status,
                    priority: Priority::Normal,
                    assignee: None,
                    tags: vec![],
                    due_at: None,
                    actor: "test".into(),
                })
                .unwrap()
                .id
        };
        let (a, b) = (seed("a", "p", Status::Todo), seed("b", "p", Status::Doing));
        let c = seed("c", "p", Status::Done);
        seed("d", "q", Status::Todo);
        drop(store);

        let (report, reported) = std::sync::mpsc::channel::<()>();
        async fn settle(cx: &mut AsyncApp) {
            cx.background_executor()
                .timer(Duration::from_millis(200))
                .await;
        }
        gpui_platform::headless().run(move |cx: &mut App| {
            let view = cx.new(|cx| {
                TaskApp::new(
                    db_path.clone(),
                    Scope::Project("p".into()),
                    "p".into(),
                    Some(a),
                    cx,
                )
            });
            cx.spawn(async move |cx: &mut AsyncApp| {
                // Never let a stuck refresh hang the test.
                let watchdog = cx.background_executor().timer(Duration::from_secs(20));
                let selected = |cx: &mut AsyncApp| view.read_with(cx, |this, _| this.selected);
                let rows = |cx: &mut AsyncApp| {
                    view.read_with(cx, |this, _| {
                        this.rows
                            .iter()
                            .map(|row| this.tasks[row.task].id)
                            .collect::<Vec<_>>()
                    })
                };
                let detail_status = |cx: &mut AsyncApp| {
                    view.read_with(cx, |this, _| {
                        this.detail.as_ref().map(|detail| detail.task.status)
                    })
                };
                let stored = |id| Store::open(&db_path).unwrap().get(id).unwrap().unwrap();
                let stored_status = |id| stored(id).status;
                let stored_project = |id| stored(id).project;

                settle(cx).await;
                assert_eq!(
                    (selected(cx), rows(cx)),
                    (Some(a), vec![b, a]),
                    "first snapshot: doing before todo, selection kept"
                );

                view.update(cx, |this, cx| this.set_filter(Filter::All, cx));
                assert_eq!(rows(cx), vec![b, a, c], "all filter");
                view.update(cx, |this, cx| this.set_filter(Filter::Open, cx));

                view.update(cx, |this, cx| this.move_selection(-1, cx));
                settle(cx).await;
                assert_eq!(selected(cx), Some(b), "move up from the last row");

                view.update(cx, |this, cx| this.toggle_done(b, cx));
                settle(cx).await;
                settle(cx).await;
                assert_eq!(stored_status(b), Status::Done, "the change reaches the db");
                assert_eq!(rows(cx), vec![a], "a closed task leaves the open filter");
                assert_eq!(
                    detail_status(cx),
                    Some(Status::Done),
                    "the selection sticks while the pane shows the result"
                );
                assert!(view.read_with(cx, |this, _| this.error.clone()).is_none());

                view.update(cx, |this, cx| this.toggle_done(b, cx));
                settle(cx).await;
                settle(cx).await;
                assert_eq!(stored_status(b), Status::Todo, "undo reopens it");
                assert_eq!(rows(cx), vec![a, b], "back to id order among todo");

                // A task is moved to another project from the pane, and leaves this one's list.
                view.update(cx, |this, cx| this.move_task(b, "q", cx));
                settle(cx).await;
                settle(cx).await;
                assert_eq!(stored_project(b), "q", "the move reaches the db");
                assert_eq!(rows(cx), vec![a], "it left this project's list");
                assert!(
                    !view.read_with(cx, |this, _| this.moving),
                    "the chips close"
                );

                view.update(cx, |this, cx| this.set_scope(Scope::All, cx));
                settle(cx).await;
                assert_eq!(
                    view.read_with(cx, |this, _| this.tasks.len()),
                    4,
                    "all projects"
                );
                assert_eq!(selected(cx), None, "switching scope clears the selection");

                report.send(()).unwrap();
                cx.update(|cx| cx.quit());
                watchdog.await;
            })
            .detach();
        });
        reported
            .recv_timeout(Duration::from_secs(30))
            .expect("the scripted flow did not finish");
    }

    #[test]
    fn scans_run_on_schedule_and_sooner_for_new_work() {
        // Never scanned: right away, unseen work or not.
        assert!(scan_due(None, false, false, 1_000));
        assert!(!scan_due(
            Some(1_000),
            false,
            false,
            1_000 + SCAN_INTERVAL - 1
        ));
        assert!(scan_due(Some(1_000), false, false, 1_000 + SCAN_INTERVAL));
        // A task started since the last scan is picked up quickly.
        assert!(!scan_due(Some(1_000), false, true, 1_000 + SCAN_RETRY - 1));
        assert!(scan_due(Some(1_000), false, true, 1_000 + SCAN_RETRY));
        // A failed scan is not retried in a loop, however much is unseen.
        assert!(!scan_due(Some(1_000), true, true, 1_000 + SCAN_RETRY));
        assert!(scan_due(Some(1_000), true, true, 1_000 + SCAN_INTERVAL));
    }

    /// The scan a window runs at startup moves quiet work to break, and the
    /// window can tell how long it has been quiet.
    #[test]
    fn headless_scan_breaks_quiet_work() {
        use crate::store::NewTask;
        use gpui::{App, AppContext as _, AsyncApp};
        use std::time::UNIX_EPOCH;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("tasks.sqlite");
        let workdir = dir.path().join("repo");
        let file = workdir.join("src").join("main.rs");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "x").unwrap();
        // Two quiet hours: nothing written since, in the tree or in tman.
        let quiet = now() - 2 * 3600;
        let quiet_time = UNIX_EPOCH + Duration::from_secs(quiet as u64);
        for path in [&file, file.parent().unwrap(), &workdir] {
            std::fs::File::open(path)
                .unwrap()
                .set_modified(quiet_time)
                .unwrap();
        }
        let mut store = Store::open(&db_path).unwrap();
        let id = store
            .insert(NewTask {
                project: "p".into(),
                workdir: Some(workdir.to_string_lossy().into_owned()),
                parent_id: None,
                title: "quiet".into(),
                description: String::new(),
                status: Status::Doing,
                priority: Priority::Normal,
                assignee: None,
                tags: vec![],
                due_at: None,
                actor: "test".into(),
            })
            .unwrap()
            .id;
        store.set_updated_at(id, quiet);
        drop(store);

        let (report, reported) = std::sync::mpsc::channel::<()>();
        /// Polls until `done` holds; false when it never did.
        async fn until(cx: &mut AsyncApp, mut done: impl FnMut(&mut AsyncApp) -> bool) -> bool {
            for _ in 0..100 {
                if done(cx) {
                    return true;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(50))
                    .await;
            }
            false
        }
        let user = crate::config::user_name();
        gpui_platform::headless().run(move |cx: &mut App| {
            let view = cx.new(|cx| {
                TaskApp::new(
                    db_path.clone(),
                    Scope::Project("p".into()),
                    "p".into(),
                    Some(id),
                    cx,
                )
            });
            cx.spawn(async move |cx: &mut AsyncApp| {
                // Never let a stuck scan hang the test.
                let watchdog = cx.background_executor().timer(Duration::from_secs(20));
                assert!(
                    until(cx, |cx| view
                        .read_with(cx, |this, _| this.scanned_at.is_some()))
                    .await,
                    "the startup scan finishes"
                );
                let store = Store::open(&db_path).unwrap();
                assert_eq!(store.get(id).unwrap().unwrap().status, Status::Break);
                assert_eq!(
                    store.last_status_event(id).unwrap().unwrap().actor,
                    format!("scan:gui:{user}")
                );

                view.update(cx, |this, cx| this.set_filter(Filter::Break, cx));
                assert!(
                    until(cx, |cx| view.read_with(cx, |this, _| this.rows.len()) == 1).await,
                    "listed under the break filter"
                );
                let (shown, idle, after) = view.read_with(cx, |this, _| {
                    let task = &this.tasks[this.rows[0].task];
                    (task.id, this.idle(task), this.after)
                });
                assert_eq!(shown, id);
                assert_eq!(after, 3600);
                assert!((7200..7300).contains(&idle.unwrap()), "{idle:?}");

                report.send(()).unwrap();
                cx.update(|cx| cx.quit());
                watchdog.await;
            })
            .detach();
        });
        reported
            .recv_timeout(Duration::from_secs(30))
            .expect("the scripted flow did not finish");
    }

    #[test]
    fn move_targets_leave_out_the_tasks_own_project() {
        let summary = |project: &str| ProjectSummary {
            project: project.into(),
            description: String::new(),
            dirs: Vec::new(),
            total: 0,
            open: 0,
            blocked: 0,
            broken: 0,
            done: 0,
            last_activity: None,
            created_at: 0,
            created_by: String::new(),
        };
        let projects = [summary("a"), summary("b"), summary("c")];
        let in_a = Task {
            project: "a".into(),
            ..task(1, None, Status::Todo)
        };
        assert_eq!(move_targets(&projects, &in_a), ["b", "c"]);
        assert!(move_targets(&[], &in_a).is_empty());
    }

    #[test]
    fn selection_steps_clamp_and_recover() {
        let tasks = [
            task(10, None, Status::Todo),
            task(11, None, Status::Todo),
            task(12, None, Status::Done),
        ];
        let rows = compute_rows(&tasks, Filter::Open);
        assert_eq!(stepped_selection(&tasks, &rows, None, 1), Some(10));
        assert_eq!(stepped_selection(&tasks, &rows, None, -1), Some(11));
        assert_eq!(stepped_selection(&tasks, &rows, Some(10), 1), Some(11));
        assert_eq!(stepped_selection(&tasks, &rows, Some(10), -1), Some(10));
        assert_eq!(stepped_selection(&tasks, &rows, Some(11), 1), Some(11));
        // A selection that fell out of the filter behaves like no selection.
        assert_eq!(stepped_selection(&tasks, &rows, Some(12), 1), Some(10));
        assert_eq!(stepped_selection(&tasks, &rows, Some(12), -1), Some(11));
        let none = compute_rows(&tasks, Filter::Doing);
        assert_eq!(stepped_selection(&tasks, &none, Some(10), 1), None);
    }
}
