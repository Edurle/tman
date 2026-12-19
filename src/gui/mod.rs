//! Desktop viewer built on GPUI: a read-mostly window over the same SQLite
//! file the CLI writes to, with two pages, tasks and jobs. It never holds the
//! database open between refreshes; a background task re-reads it once a
//! second, so agent activity and running commands show up live.

mod frame;
mod jobs;
#[cfg(test)]
mod keys;
mod render;
#[cfg(all(test, feature = "snapshots"))]
mod snapshots;
mod tasks;
mod theme;

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use gpui::{
    App, AppContext as _, Bounds, Context, Decorations, FocusHandle, Pixels, Point, ScrollHandle,
    ScrollStrategy, Subscription, Task as GpuiTask, TaskExt as _, TitlebarOptions,
    UniformListScrollHandle, Window, WindowBounds, WindowOptions, point, px, size,
};

use crate::jobs::{Job, JobCounts, JobQuery};
use crate::model::{Event, ProjectSummary, Status, Task, now, tree_order};
use crate::scan::{self, ScanOptions};
use crate::store::{ParentFilter, Query, Store, TaskPatch};
pub(crate) use jobs::{JobDetail, JobFilter};
use theme::Theme;

/// How often the window re-reads the database.
const POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Height of one row, in either list.
pub(crate) const ROW_HEIGHT: Pixels = px(30.);

/// How much of a job's output the window keeps and shows, read from the end.
pub(crate) const OUTPUT_SHOWN: u64 = 16 * 1024;

/// Jobs that ended within this many seconds are still listed: a week.
const JOBS_REMEMBERED: i64 = 7 * 86_400;

/// The most jobs read at a time: what is going on, then the latest to end.
const JOBS_SHOWN: usize = 300;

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
#[derive(Clone, PartialEq)]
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

/// The two things the window is about. `tab` and `ctrl-1`/`ctrl-2` switch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Page {
    Tasks,
    Jobs,
}

/// How a selection move is meant: a step, an end of the list, or a page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Move {
    Step(i32),
    First,
    Last,
    /// A page up (negative) or down (positive).
    Page(i32),
}

/// What the window opens on: the tasks page, or the jobs page with a job
/// picked out. `tman gui --select` and `tman gui --job`.
#[derive(Clone, Copy, Debug)]
pub enum Start {
    Tasks { selected: Option<i64> },
    Jobs { selected: Option<i64> },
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
    /// What is going on and lately ended, for the same reason.
    jobs: Vec<Job>,
    job_detail: Option<JobDetail>,
    /// Running and paused jobs by project, for the sidebar.
    job_counts: HashMap<String, JobCounts>,
    slots: usize,
    runner_at_work: bool,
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

/// Width of the list a right-click opens.
const MENU_WIDTH: Pixels = px(264.);

/// Room left between that list and the edges of the window.
const MENU_EDGE: Pixels = px(8.);

/// How long a notice stays up by itself. A test has not that long.
const NOTICE_FOR: Duration = if cfg!(test) {
    Duration::from_millis(600)
} else {
    Duration::from_secs(8)
};

/// A row the list of a right-click was opened on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Subject {
    Task(i64),
    Job(i64),
}

/// That list: what can be done to a row, open over the window with its corner
/// at `at` — counted in points of the content, from its top-left — until
/// something is chosen or it is dismissed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Menu {
    pub subject: Subject,
    pub at: Point<Pixels>,
}

/// What a notice is about: something went wrong, or something was done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NoticeKind {
    Error,
    Info,
}

/// The notice up by the corner of the window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Notice {
    pub kind: NoticeKind,
    pub text: String,
    /// Which notice this is, so the one that ends an older showing leaves a newer one up.
    id: u64,
}

/// A change to write to the database, on a thread of its own.
type Change = Box<dyn FnOnce(&mut Store) -> Result<()> + Send>;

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
    /// Changes still to be written, oldest first.
    waiting: VecDeque<Change>,
    /// The detail pane is asking which project the selected task should go to.
    pub(crate) moving: bool,
    pub(crate) page: Page,
    /// The list of keys is open over whatever else the window shows.
    pub(crate) help: bool,
    pub(crate) focus_handle: FocusHandle,
    pub(crate) list_scroll: UniformListScrollHandle,
    db_path: PathBuf,
    /// Name recorded on changes made from the window.
    actor: String,
    /// A refresh is in flight; polling skips a beat rather than stacking reads.
    loading: bool,
    /// Whether a job left waiting may be given a runner from this window. Off
    /// in tests, whose executable is a test harness and not tman.
    spawn_runners: bool,
    pub(crate) jobs: Vec<Job>,
    /// Indices into `jobs`, in order, that pass the job filter.
    pub(crate) job_rows: Vec<usize>,
    pub(crate) job_filter: JobFilter,
    pub(crate) job_selected: Option<i64>,
    pub(crate) job_detail: Option<JobDetail>,
    pub(crate) job_counts: HashMap<String, JobCounts>,
    /// How many jobs the runner lets run at once.
    pub(crate) slots: usize,
    pub(crate) runner_at_work: bool,
    pub(crate) job_scroll: UniformListScrollHandle,
    pub(crate) output_scroll: ScrollHandle,
    /// The output shown last time, to tell new lines from the same ones again.
    output_seen: Option<(Option<i64>, String)>,
    /// The frame the window is to draw, where a test or a snapshot cannot ask
    /// a compositor for one.
    pub(crate) decorations: Option<Decorations>,
    /// Whether the window has the keyboard focus; without it, it is dimmed a little.
    pub(crate) active: bool,
    /// The list opened by a right-click on a row.
    pub(crate) menu: Option<Menu>,
    /// The notice up, if any, and how many have been shown.
    pub(crate) notice: Option<Notice>,
    notices: u64,
    /// The window's title as last set on the platform.
    title: String,
    /// What presses on the window's own frame asked for, in order. A test has
    /// no compositor to answer them.
    #[cfg(test)]
    pub(crate) asked: Vec<frame::Ask>,
    _poll: GpuiTask<()>,
    _subscriptions: Vec<Subscription>,
}

/// Reads everything the window shows in one go. Runs on a background thread.
fn load(
    db_path: PathBuf,
    scope: Scope,
    selected: Option<i64>,
    job_selected: Option<i64>,
    spawn_runners: bool,
) -> Result<Snapshot> {
    let mut store = Store::open(&db_path)?;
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
    let at = crate::model::now();
    let jobs = store.job_list(&JobQuery {
        project: scope.project(),
        finished_since: Some(at - JOBS_REMEMBERED),
        limit: Some(JOBS_SHOWN),
        ..JobQuery::default()
    })?;
    let job_detail = job_selected
        .and_then(|id| store.job_get(id).ok().flatten())
        .map(|job| {
            let output =
                crate::jobs::read_tail(&crate::jobs::log_path(&db_path, job.id), OUTPUT_SHOWN);
            let mut events = store.job_events(job.id, 200).unwrap_or_default();
            events.reverse();
            JobDetail {
                job,
                events,
                output,
            }
        });
    let job_counts = store.job_counts()?;
    let slots = store.job_slots();
    // A job waiting with no runner at work is given one, here on the
    // background thread, where waiting for it to start costs the window nothing.
    if spawn_runners && let Some(mut child) = crate::jobs::runner::ensure_for(&mut store, &db_path)?
    {
        // Reaped apart, so the window never sits on a finished runner.
        std::thread::spawn(move || drop(child.wait()));
    }
    let runner_at_work = crate::jobs::runner::is_running(&db_path);
    Ok(Snapshot {
        projects,
        tasks,
        detail,
        jobs,
        job_detail,
        job_counts,
        slots,
        runner_at_work,
        at,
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

/// The row a selection move lands on in a list of visible ids: the current one
/// plus `step`, clamped to the ends. Without a selection, forward moves pick
/// the first row and backward moves the last. `None` when nothing is visible.
pub(crate) fn stepped_in(ids: &[i64], selected: Option<i64>, step: i32) -> Option<i64> {
    let last = ids.len().checked_sub(1)?;
    let next = match selected.and_then(|id| ids.iter().position(|x| *x == id)) {
        Some(position) => (position as i32 + step).clamp(0, last as i32),
        None if step > 0 => 0,
        None => last as i32,
    };
    Some(ids[next as usize])
}

/// How many rows a list shows at once, less one so that a page move leaves a
/// line in view to tell direction by. At least one.
pub(super) fn rows_per_page(handle: &UniformListScrollHandle) -> i32 {
    let height = handle.0.borrow().base_handle.bounds().size.height;
    ((f32::from(height) / f32::from(ROW_HEIGHT)).floor() as i32)
        .max(1)
        .saturating_sub(1)
}

impl TaskApp {
    fn new(
        db_path: PathBuf,
        scope: Scope,
        home_project: String,
        start: Start,
        cx: &mut Context<Self>,
    ) -> TaskApp {
        TaskApp::new_with(db_path, scope, home_project, start, true, cx)
    }

    /// `spawn_runners` off keeps the window from starting a job runner, for
    /// tests that are not the tman executable.
    fn new_with(
        db_path: PathBuf,
        scope: Scope,
        home_project: String,
        start: Start,
        spawn_runners: bool,
        cx: &mut Context<Self>,
    ) -> TaskApp {
        let (page, selected, job_selected) = match start {
            Start::Tasks { selected } => (Page::Tasks, selected, None),
            Start::Jobs { selected } => (Page::Jobs, None, selected),
        };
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
            theme: Theme::dark(cx),
            actor: format!("gui:{}", crate::config::user_name()),
            home_project,
            scope,
            page,
            help: false,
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
            waiting: VecDeque::new(),
            moving: false,
            focus_handle: cx.focus_handle(),
            list_scroll: UniformListScrollHandle::new(),
            db_path,
            spawn_runners,
            jobs: Vec::new(),
            job_rows: Vec::new(),
            job_filter: JobFilter::Active,
            job_selected,
            job_detail: None,
            job_counts: HashMap::new(),
            slots: crate::jobs::DEFAULT_SLOTS,
            runner_at_work: false,
            job_scroll: UniformListScrollHandle::new(),
            output_scroll: ScrollHandle::new(),
            output_seen: None,
            decorations: None,
            // Until the window says otherwise.
            active: true,
            menu: None,
            notice: None,
            notices: 0,
            title: String::new(),
            #[cfg(test)]
            asked: Vec::new(),
            _poll: poll,
            _subscriptions: Vec::new(),
        };
        app.refresh(cx);
        app.scan_for_breaks(cx);
        app
    }

    /// Keeps up with the window around the view: whether it has the keyboard
    /// focus, and — since the frame is drawn from what the compositor reports
    /// on every frame — when that changes.
    fn watch_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.active = window.is_window_active();
        self._subscriptions = vec![
            cx.observe_window_activation(window, |this, window, cx| {
                this.active = window.is_window_active();
                cx.notify();
            }),
            cx.observe_window_appearance(window, |_, window, _| window.refresh()),
        ];
    }

    /// Does what a press on the window's own frame asks for.
    pub(crate) fn ask(&mut self, ask: frame::Ask, window: &mut Window) {
        #[cfg(test)]
        self.asked.push(ask);
        match ask {
            frame::Ask::Minimize => window.minimize_window(),
            frame::Ask::Zoom => window.zoom_window(),
            frame::Ask::Close => window.remove_window(),
            frame::Ask::Drag => window.start_window_move(),
            frame::Ask::Resize(edge) => window.start_window_resize(edge),
            frame::Ask::Menu(at) => window.show_window_menu(at),
        }
    }

    /// What the window is called where the platform lists windows.
    pub(super) fn window_title(&self) -> String {
        match &self.scope {
            Scope::All => "tman — All projects".to_string(),
            Scope::Project(project) => format!("tman — {project}"),
        }
    }

    /// Sets the window's title when it is not what was last set.
    pub(super) fn title_window(&mut self, window: &mut Window) {
        let title = self.window_title();
        if title != self.title {
            self.title = title.clone();
            window.set_window_title(&title);
        }
    }

    /// Shows `text` by the corner of the window for a while: what went wrong
    /// with a change, or what one did. It goes away by itself.
    pub(crate) fn flash(
        &mut self,
        kind: NoticeKind,
        text: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        self.notices += 1;
        self.notice = Some(Notice {
            kind,
            text: text.into(),
            id: self.notices,
        });
        cx.notify();
        let id = self.notices;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(NOTICE_FOR).await;
            _ = this.update(cx, |this, cx| {
                if this.notice.as_ref().is_some_and(|notice| notice.id == id) {
                    this.notice = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Opens the list of what can be done to `subject`, with its corner by
    /// the point pressed and, where that would run off the window, inside it.
    pub(crate) fn open_menu(
        &mut self,
        subject: Subject,
        pressed: Point<Pixels>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.help {
            return;
        }
        let frame = frame::Frame::new(window.window_decorations(), self.decorations);
        let room = window.viewport_size()
            - gpui::size(frame.left() + frame.right(), frame.top() + frame.bottom());
        let pressed = pressed - frame.origin();
        let keep_inside = |at: Pixels, extent: Pixels, room: Pixels| {
            let most = room - extent - 2. * MENU_EDGE;
            if most < MENU_EDGE {
                MENU_EDGE
            } else {
                at.clamp(MENU_EDGE, most)
            }
        };
        self.menu = Some(Menu {
            subject,
            at: point(
                keep_inside(pressed.x, MENU_WIDTH, room.width),
                keep_inside(
                    pressed.y,
                    render::menu_extent(self.menu_rows(subject)),
                    room.height,
                ),
            ),
        });
        cx.notify();
    }

    pub(crate) fn close_menu(&mut self, cx: &mut Context<Self>) {
        if self.menu.take().is_some() {
            cx.notify();
        }
    }

    /// How many rows the menu for `subject` has in each of its parts.
    fn menu_rows(&self, subject: Subject) -> render::MenuRows {
        match subject {
            Subject::Task(id) => match self.tasks.iter().find(|task| task.id == id) {
                Some(task) => render::MenuRows {
                    moves: tasks::task_moves(task.status).len(),
                    priority: true,
                    targets: Some(move_targets(&self.projects, task).len()),
                },
                None => render::MenuRows::none(),
            },
            Subject::Job(id) => match self.jobs.iter().find(|job| job.id == id) {
                Some(job) => render::MenuRows {
                    moves: jobs::job_moves(job.status).len(),
                    priority: true,
                    targets: None,
                },
                None => render::MenuRows::none(),
            },
        }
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
        let job_selected = self.job_selected;
        let spawn_runners = self.spawn_runners;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    load(db_path, scope, selected, job_selected, spawn_runners)
                })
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
        let first = self.refreshed_at.is_none();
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

        self.jobs = snapshot.jobs;
        self.job_counts = snapshot.job_counts;
        self.slots = snapshot.slots;
        self.runner_at_work = snapshot.runner_at_work;
        self.job_detail = snapshot.job_detail;
        if self.job_detail.is_none() {
            self.job_selected = None;
        }
        // Output follows its end as it grows, but only when it changed: left
        // alone otherwise, so scrolling up through it is not undone every second.
        let seen = self
            .job_detail
            .as_ref()
            .map(|detail| (Some(detail.job.id), detail.output.clone()));
        if seen != self.output_seen {
            self.output_seen = seen;
            self.follow_output();
        }
        self.rebuild_job_rows();
        self.refreshed_at = Some(snapshot.at);
        self.rebuild_rows();
        // Opened on something the filter keeps out (a job that ended, a closed
        // task): show every row this once, so the one asked for is among them.
        if first {
            let job_hidden = self
                .job_selected
                .is_some_and(|id| !self.job_rows.iter().any(|&i| self.jobs[i].id == id));
            let task_hidden = self
                .selected
                .is_some_and(|id| !self.rows.iter().any(|row| self.tasks[row.task].id == id));
            if job_hidden {
                self.job_filter = JobFilter::All;
                self.rebuild_job_rows();
            }
            if task_hidden {
                self.filter = Filter::All;
                self.rebuild_rows();
            }
        }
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

    /// Moves to another page. What was selected on each stays selected there.
    pub(crate) fn show_page(&mut self, page: Page, cx: &mut Context<Self>) {
        if self.page != page {
            self.page = page;
            self.moving = false;
            self.help = false;
            self.menu = None;
            cx.notify();
        }
    }

    /// Opens or closes the list of keys.
    pub(crate) fn toggle_help(&mut self, cx: &mut Context<Self>) {
        self.menu = None;
        self.help = !self.help;
        cx.notify();
    }

    /// The filter numbered `index`, counting the chips from the left; the
    /// number keys follow the chips on whichever page is showing.
    pub(crate) fn set_filter_index(&mut self, index: usize, cx: &mut Context<Self>) {
        match self.page {
            Page::Tasks => {
                if let Some(filter) = Filter::ALL.get(index) {
                    self.set_filter(*filter, cx);
                }
            }
            Page::Jobs => {
                if let Some(filter) = JobFilter::ALL.get(index) {
                    self.set_job_filter(*filter, cx);
                }
            }
        }
    }

    pub(crate) fn set_scope(&mut self, scope: Scope, cx: &mut Context<Self>) {
        self.scope = scope;
        self.selected = None;
        self.detail = None;
        self.job_selected = None;
        self.job_detail = None;
        self.menu = None;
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
        self.move_selection_by(Move::Step(step), cx);
    }

    /// Moves the selection on the page showing: by steps, to an end, or by pages.
    pub(crate) fn move_selection_by(&mut self, movement: Move, cx: &mut Context<Self>) {
        match self.page {
            Page::Tasks => {
                let ids: Vec<i64> = self
                    .rows
                    .iter()
                    .map(|row| self.tasks[row.task].id)
                    .collect();
                let target = match movement {
                    Move::Step(step) => stepped_in(&ids, self.selected, step),
                    Move::First => ids.first().copied(),
                    Move::Last => ids.last().copied(),
                    Move::Page(direction) => stepped_in(
                        &ids,
                        self.selected,
                        direction * rows_per_page(&self.list_scroll),
                    ),
                };
                if let Some(id) = target {
                    self.select(id, cx);
                }
            }
            Page::Jobs => self.move_job_selection_by(movement, cx),
        }
    }

    /// What the space bar does on the page showing: a task is marked done, a
    /// job paused or resumed.
    pub(crate) fn primary_action(&mut self, cx: &mut Context<Self>) {
        match self.page {
            Page::Tasks => self.with_selected(cx, Self::toggle_done),
            Page::Jobs => self.toggle_pause(cx),
        }
    }

    /// `s`, get it going: a task starts, a paused job resumes.
    pub(crate) fn start_selected(&mut self, cx: &mut Context<Self>) {
        match self.page {
            Page::Tasks => {
                self.with_selected(cx, |this, id, cx| this.set_status(id, Status::Doing, cx))
            }
            Page::Jobs => self.with_job_selected(cx, Self::resume_job),
        }
    }

    pub(crate) fn cancel_selected(&mut self, cx: &mut Context<Self>) {
        match self.page {
            Page::Tasks => self.with_selected(cx, |this, id, cx| {
                this.set_status(id, Status::Cancelled, cx)
            }),
            Page::Jobs => self.with_job_selected(cx, Self::cancel_job),
        }
    }

    /// A step up (`1`) or down (`-1`) the priority scale.
    pub(crate) fn nudge_priority(&mut self, direction: i64, cx: &mut Context<Self>) {
        match self.page {
            Page::Tasks => self.with_selected(cx, |this, id, cx| {
                this.nudge_task_priority(id, direction, cx)
            }),
            Page::Jobs => self.with_job_selected(cx, |this, id, cx| {
                this.nudge_job_priority(id, direction, cx)
            }),
        }
    }

    /// `esc`: closes the list of keys or the menu, and with neither up,
    /// selects nothing on the page showing.
    pub(crate) fn clear_selection(&mut self, cx: &mut Context<Self>) {
        if self.help {
            self.help = false;
        } else if self.menu.is_some() {
            self.menu = None;
        } else {
            match self.page {
                Page::Tasks => {
                    self.selected = None;
                    self.detail = None;
                    self.moving = false;
                }
                Page::Jobs => {
                    self.job_selected = None;
                    self.job_detail = None;
                }
            }
        }
        cx.notify();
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

    /// Writes a change on a background thread, then refreshes. One change is
    /// written at a time; one made while another is being written waits its
    /// turn, so keys pressed quickly in a row all take effect.
    fn write(
        &mut self,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Store) -> Result<()> + Send + 'static,
    ) {
        // A key held down asks for more than anyone means to.
        const PATIENCE: usize = 32;
        if self.busy {
            if self.waiting.len() < PATIENCE {
                self.waiting.push_back(Box::new(change));
            }
            return;
        }
        self.busy = true;
        let db_path = self.db_path.clone();
        cx.spawn(async move |this, cx| {
            let mut change: Change = Box::new(change);
            loop {
                let db_path = db_path.clone();
                let result = cx
                    .background_spawn(async move {
                        let mut store = Store::open(&db_path)?;
                        change(&mut store)
                    })
                    .await;
                let next = this.update(cx, |this, cx| {
                    // What went wrong with the change is noticed for a while; it
                    // is not the lasting fault of a database that cannot be read.
                    if let Err(error) = result {
                        this.flash(NoticeKind::Error, format!("{error:#}"), cx);
                    }
                    match this.waiting.pop_front() {
                        Some(next) => Some(next),
                        None => {
                            this.busy = false;
                            this.refresh(cx);
                            None
                        }
                    }
                });
                match next {
                    Ok(Some(next)) => change = next,
                    _ => break,
                }
            }
        })
        .detach();
    }

    fn patch_task(&mut self, id: i64, patch: TaskPatch, cx: &mut Context<Self>) {
        let actor = self.actor.clone();
        self.write(cx, move |store| {
            store.update(id, &patch, &actor)?;
            Ok(())
        });
    }
}

/// What every window of the viewer needs: its keys, and an end when its last
/// window closes.
pub(crate) fn init(cx: &mut App) {
    render::init(cx);
    // However a window closes — its own close button, the compositor's, or
    // ctrl-q — the program ends with the last of them.
    cx.on_window_closed(|cx, _| {
        if cx.windows().is_empty() {
            cx.quit();
        }
    })
    .detach();
}

/// Opens the viewer window. Returns when the window is closed.
pub fn run(db_path: PathBuf, scope: Scope, home_project: String, start: Start) -> Result<()> {
    gpui_platform::application().run(move |cx: &mut App| {
        init(cx);
        let bounds = Bounds::centered(None, size(px(1320.), px(840.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(1040.), px(620.))),
                // What the desktop knows the window by.
                app_id: Some("tman".into()),
                titlebar: Some(TitlebarOptions {
                    title: Some("tman".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            move |window, cx| {
                let view = cx.new(|cx| TaskApp::new(db_path, scope, home_project, start, cx));
                view.update(cx, |this, cx| this.watch_window(window, cx));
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
                TaskApp::new_with(
                    db_path.clone(),
                    Scope::Project("p".into()),
                    "p".into(),
                    Start::Tasks { selected: Some(a) },
                    false,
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

    /// Opened on a task the default filter keeps out, or on a job that ended:
    /// every row is listed, so the one asked for is among them.
    #[test]
    fn opened_on_something_hidden_lists_every_row() {
        use crate::jobs::{JobStatus, NewJob, Outcome};
        use crate::store::NewTask;
        use gpui::{App, AppContext as _, AsyncApp};
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("tasks.sqlite");
        let mut store = Store::open(&db_path).unwrap();
        let new_task = |status: Status| NewTask {
            project: "p".into(),
            workdir: None,
            parent_id: None,
            title: "t".into(),
            description: String::new(),
            status,
            priority: Priority::Normal,
            assignee: None,
            tags: vec![],
            due_at: None,
            actor: "test".into(),
        };
        store.insert(new_task(Status::Todo)).unwrap();
        let closed = store.insert(new_task(Status::Done)).unwrap().id;
        let job = store
            .job_insert(NewJob {
                project: "p".into(),
                title: "echo hi".into(),
                command: "echo hi".into(),
                cwd: None,
                priority: Priority::Normal,
                actor: "test".into(),
            })
            .unwrap()
            .id;
        store.job_claim_next("runner", 1).unwrap().unwrap();
        store
            .job_finish(
                job,
                Outcome {
                    status: JobStatus::Succeeded,
                    exit_code: Some(0),
                    error: None,
                    note: "exit code 0 after 0s".into(),
                },
                "runner",
            )
            .unwrap();
        drop(store);

        let (report, reported) = std::sync::mpsc::channel::<()>();
        gpui_platform::headless().run(move |cx: &mut App| {
            let scope = || Scope::Project("p".into());
            let tasks = cx.new(|cx| {
                TaskApp::new_with(
                    db_path.clone(),
                    scope(),
                    "p".into(),
                    Start::Tasks {
                        selected: Some(closed),
                    },
                    false,
                    cx,
                )
            });
            let jobs = cx.new(|cx| {
                TaskApp::new_with(
                    db_path.clone(),
                    scope(),
                    "p".into(),
                    Start::Jobs {
                        selected: Some(job),
                    },
                    false,
                    cx,
                )
            });
            cx.spawn(async move |cx: &mut AsyncApp| {
                let watchdog = cx.background_executor().timer(Duration::from_secs(20));
                cx.background_executor()
                    .timer(Duration::from_millis(400))
                    .await;
                let (filter, rows, selected) =
                    tasks.read_with(cx, |this, _| (this.filter, this.rows.len(), this.selected));
                assert_eq!((filter, rows, selected), (Filter::All, 2, Some(closed)));
                let (filter, rows, selected) = jobs.read_with(cx, |this, _| {
                    (this.job_filter, this.job_rows.len(), this.job_selected)
                });
                assert_eq!((filter, rows, selected), (JobFilter::All, 1, Some(job)));
                assert_eq!(jobs.read_with(cx, |this, _| this.page), Page::Jobs);
                report.send(()).unwrap();
                cx.update(|cx| cx.quit());
                watchdog.await;
            })
            .detach();
        });
        reported
            .recv_timeout(Duration::from_secs(30))
            .expect("the window did not load");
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
                TaskApp::new_with(
                    db_path.clone(),
                    Scope::Project("p".into()),
                    "p".into(),
                    Start::Tasks { selected: Some(id) },
                    false,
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
        let visible = |filter| {
            compute_rows(&tasks, filter)
                .into_iter()
                .map(|row| tasks[row.task].id)
                .collect::<Vec<_>>()
        };
        let open = visible(Filter::Open);
        let step = |selected, by| stepped_in(&open, selected, by);
        assert_eq!(step(None, 1), Some(10));
        assert_eq!(step(None, -1), Some(11));
        assert_eq!(step(Some(10), 1), Some(11));
        assert_eq!(step(Some(10), -1), Some(10));
        assert_eq!(step(Some(11), 1), Some(11));
        // A selection that fell out of the filter behaves like no selection.
        assert_eq!(step(Some(12), 1), Some(10));
        assert_eq!(step(Some(12), -1), Some(11));
        // Pages move further, and still stop at the ends.
        assert_eq!(step(Some(10), 5), Some(11));
        let none = visible(Filter::Doing);
        assert_eq!(stepped_in(&none, Some(10), 1), None);
    }
}
