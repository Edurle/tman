//! The window drawn to images, for eyes that have no display to put it on.
//!
//! ```text
//! TM_SNAPSHOTS=/tmp/tman-shots cargo test --features snapshots --bin tman snapshots -- --ignored --nocapture
//! ```
//!
//! What lands in that directory is the real window — the real text system
//! and renderer, the real key map and mouse handlers — only never shown.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use gpui::{
    AnyWindowHandle, AppContext as _, Decorations, Entity, HeadlessAppContext, Keystroke,
    Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels,
    PlatformHeadlessRenderer, PlatformInput, PlatformTextSystem, Point, Tiling, point, px, size,
};

use super::frame::{Frame, MARGIN, button_center};
use super::{Menu, NoticeKind, Scope, Start, TaskApp, render};
use crate::jobs::{self, JobStatus, NewJob, Outcome};
use crate::model::{Priority, Status, now};
use crate::store::{NewTask, Store};

/// A window over a database, drawn offscreen, that takes keys and clicks.
struct Shot {
    cx: HeadlessAppContext,
    view: Entity<TaskApp>,
    window: AnyWindowHandle,
    dir: PathBuf,
}

impl Shot {
    fn open(
        dir: &Path,
        db_path: &Path,
        scope: Scope,
        start: Start,
        width: f32,
        height: f32,
        decorations: Option<Decorations>,
    ) -> Result<Shot> {
        // The fallback family is the one the Linux platform itself uses.
        let text_system: Arc<dyn PlatformTextSystem> =
            Arc::new(gpui_renderer_wgpu::CosmicTextSystem::new("IBM Plex Sans"));
        let mut cx = HeadlessAppContext::with_platform(text_system, Arc::new(()), || {
            gpui_renderer_wgpu::WgpuHeadlessRenderer::new()
                .map(|renderer| Some(Box::new(renderer) as Box<dyn PlatformHeadlessRenderer>))
        });
        // The database really is read, on background threads.
        cx.allow_parking();
        cx.update(render::init);
        let home = "task_manager".to_string();
        let view = cx.update(|app| {
            app.new(|cx| {
                let mut this =
                    TaskApp::new_with(db_path.to_path_buf(), scope.clone(), home, start, false, cx);
                // What the compositor would say of the title bar, when a
                // display-less window has none to ask.
                this.decorations = decorations;
                this
            })
        });
        let focus = cx.update(|app| view.read(app).focus_handle.clone());
        let window = cx.open_window(size(px(width), px(height)), {
            let view = view.clone();
            move |window, cx| {
                window.focus(&focus, cx);
                view.clone()
            }
        })?;
        let mut shot = Shot {
            cx,
            view,
            window: window.into(),
            dir: dir.to_path_buf(),
        };
        shot.settle();
        Ok(shot)
    }

    /// Lets what was started finish: reads, writes, the refresh after them.
    fn settle(&mut self) {
        for _ in 0..4 {
            self.cx.run_until_parked();
        }
    }

    fn draw(&mut self) -> Result<()> {
        self.cx.update_window(self.window, |_, window, cx| {
            window.draw(cx).clear(cx);
        })
    }

    /// Draws the window as it is and writes it to `name`.png.
    fn snap(&mut self, name: &str) -> Result<()> {
        self.settle();
        self.draw()?;
        let image = self.cx.capture_screenshot(self.window)?;
        let path = self.dir.join(format!("{name}.png"));
        image
            .save(&path)
            .with_context(|| format!("saving {}", path.display()))?;
        println!("wrote {}", path.display());
        Ok(())
    }

    fn keys(&mut self, keys: &'static str) {
        for key in keys.split(' ') {
            self.cx
                .update_window(self.window, |_, window, cx| {
                    window.draw(cx).clear(cx);
                    let handled = window.dispatch_keystroke(Keystroke::parse(key).unwrap(), cx);
                    assert!(handled, "{key} is bound to something");
                })
                .unwrap();
        }
        self.settle();
    }

    /// A click of the left button at `x`, `y`, in window points.
    fn click(&mut self, x: f32, y: f32) {
        let position = point(px(x), px(y));
        self.cx
            .update_window(self.window, |_, window, cx| {
                window.dispatch_event(hover(position), cx);
                window.dispatch_event(press(position, MouseButton::Left), cx);
                window.dispatch_event(release(position, MouseButton::Left), cx);
            })
            .unwrap();
        self.settle();
    }

    /// Rests the pointer on a point until what it has to say comes up.
    fn hover(&mut self, x: f32, y: f32) {
        let position = point(px(x), px(y));
        self.cx
            .update_window(self.window, |_, window, cx| {
                window.draw(cx).clear(cx);
                window.dispatch_event(hover(position), cx);
            })
            .unwrap();
        self.cx.advance_clock(Duration::from_millis(1200));
        self.settle();
    }

    /// A press and a release of the right button at `x`, `y`, in window points.
    fn right_click(&mut self, x: f32, y: f32) {
        let position = point(px(x), px(y));
        self.cx
            .update_window(self.window, |_, window, cx| {
                window.draw(cx).clear(cx);
                window.dispatch_event(hover(position), cx);
                window.dispatch_event(press(position, MouseButton::Right), cx);
                window.dispatch_event(release(position, MouseButton::Right), cx);
            })
            .unwrap();
        self.settle();
    }

    /// Changes the view as the window itself would not: for a picture of what
    /// only time or the compositor brings about.
    fn poke(&mut self, change: impl FnOnce(&mut TaskApp, &mut gpui::Context<TaskApp>)) {
        self.cx.update(|app| self.view.update(app, change));
        self.settle();
    }

    /// Where the view stands: its page and selection.
    fn standing(&self) -> (super::Page, Option<i64>) {
        let app = self.cx.app.borrow();
        let this = self.view.read(&app);
        (this.page, this.job_selected.or(this.selected))
    }

    /// The menu open over the window, if any.
    fn menu(&self) -> Option<Menu> {
        let app = self.cx.app.borrow();
        self.view.read(&app).menu
    }
}

fn hover(position: Point<Pixels>) -> PlatformInput {
    PlatformInput::MouseMove(MouseMoveEvent {
        position,
        modifiers: Modifiers::none(),
        pressed_button: None,
    })
}

fn press(position: Point<Pixels>, button: MouseButton) -> PlatformInput {
    PlatformInput::MouseDown(MouseDownEvent {
        position,
        modifiers: Modifiers::none(),
        button,
        click_count: 1,
        first_mouse: false,
    })
}

fn release(position: Point<Pixels>, button: MouseButton) -> PlatformInput {
    PlatformInput::MouseUp(MouseUpEvent {
        position,
        modifiers: Modifiers::none(),
        button,
        click_count: 1,
    })
}

/// The ids of the jobs the gallery holds that the snapshots pick out.
struct Gallery {
    failed: i64,
    building: i64,
    /// The task third in the list of open work.
    third_in_list: i64,
}

fn task(store: &mut Store, project: &str, title: &str, status: Status, priority: Priority) -> i64 {
    store
        .insert(NewTask {
            project: project.into(),
            workdir: None,
            parent_id: None,
            title: title.into(),
            description: String::new(),
            status,
            priority,
            assignee: None,
            tags: vec![],
            due_at: None,
            actor: "dzj".into(),
        })
        .unwrap()
        .id
}

/// Queues a job and claims it at once, so it is running, started `at`.
fn started(
    store: &mut Store,
    project: &str,
    command: &str,
    priority: Priority,
    at: i64,
) -> Result<i64> {
    let job = store.job_insert(NewJob {
        project: project.into(),
        title: command.into(),
        command: command.into(),
        cwd: Some("/home/dzj/file/code/task_manager".into()),
        priority,
        actor: "zcode".into(),
    })?;
    assert_eq!(store.job_claim_next("runner", at)?.unwrap().id, job.id);
    Ok(job.id)
}

fn ended(store: &mut Store, id: i64, outcome: Outcome) -> Result<()> {
    store.job_set_pid(id, Some(418_000 + id))?;
    store.job_finish(id, outcome, "runner")?;
    Ok(())
}

/// A database with a little of everything the window can show. Nothing runs:
/// the jobs are claimed and ended by hand.
fn gallery(db_path: &Path) -> Result<Gallery> {
    let mut store = Store::open(db_path)?;
    store.project_add(
        "task_manager",
        "Task ledger for agents, with a desktop viewer",
        &[],
        "dzj",
    )?;
    store.project_add("website", "The landing page and its build", &[], "dzj")?;

    // The list orders open work: blocked, break, doing, todo.
    task(
        &mut store,
        "task_manager",
        "Pause and cancel reach the whole process group",
        Status::Blocked,
        Priority::High,
    );
    let quiet = task(
        &mut store,
        "task_manager",
        "Window: the list of keys is modal",
        Status::Break,
        Priority::Normal,
    );
    store.set_updated_at(quiet, now() - 3 * 3600);
    let doing = task(
        &mut store,
        "task_manager",
        "Jobs page: a progress column and a bar",
        Status::Doing,
        Priority::Normal,
    );
    store.claim(doing, "zcode", false)?;
    store.add_note(
        doing,
        "zcode",
        "The bar reads the progress file the command writes.",
    )?;
    store.update(
        doing,
        &crate::store::TaskPatch {
            tags: Some(crate::store::TagEdit::Replace(vec!["gui".to_string()])),
            ..crate::store::TaskPatch::default()
        },
        "dzj",
    )?;
    store.insert(NewTask {
        project: "task_manager".into(),
        workdir: None,
        parent_id: Some(doing),
        title: "Draw the progress bar in the list too".into(),
        description: String::new(),
        status: Status::Todo,
        priority: Priority::Normal,
        assignee: None,
        tags: vec![],
        due_at: None,
        actor: "dzj".into(),
    })?;
    task(
        &mut store,
        "task_manager",
        "README: the jobs section and the new keys",
        Status::Todo,
        Priority::High,
    );
    task(
        &mut store,
        "task_manager",
        "Look into fractional scaling under Wayland, where the window comes out blurred",
        Status::Todo,
        Priority::Low,
    );
    task(
        &mut store,
        "task_manager",
        "Update the text of the MCP guide",
        Status::Done,
        Priority::Normal,
    );
    task(
        &mut store,
        "website",
        "Hero image breaks on narrow screens",
        Status::Blocked,
        Priority::Urgent,
    );
    task(
        &mut store,
        "website",
        "Ship the dark theme",
        Status::Doing,
        Priority::Normal,
    );
    task(
        &mut store,
        "website",
        "Write the changelog for 2.4",
        Status::Todo,
        Priority::Normal,
    );

    let running = started(
        &mut store,
        "task_manager",
        "cargo test --all-features",
        Priority::Urgent,
        now() - 133,
    )?;
    store.job_set_progress(running, &jobs::parse_progress("42%"))?;
    let failed = started(
        &mut store,
        "task_manager",
        "cargo clippy --all-targets",
        Priority::Normal,
        now() - 95,
    )?;
    ended(
        &mut store,
        failed,
        Outcome {
            status: JobStatus::Failed,
            exit_code: Some(101),
            error: None,
            note: "exit code 101 after 1m35s".into(),
        },
    )?;
    let building = started(
        &mut store,
        "task_manager",
        "cargo build --release",
        Priority::Normal,
        now() - 37,
    )?;
    store.job_set_progress(building, &jobs::parse_progress("Compiling tman v0.1.0"))?;
    let held = started(
        &mut store,
        "task_manager",
        "rsync -a --delete site/ server:/var/www/",
        Priority::Low,
        now() - 200,
    )?;
    store.job_pause(held, "dzj")?;
    let stopped = started(
        &mut store,
        "task_manager",
        "sleep 600",
        Priority::Low,
        now() - 300,
    )?;
    store.job_cancel(stopped, "dzj")?;
    ended(
        &mut store,
        stopped,
        Outcome {
            status: JobStatus::Cancelled,
            exit_code: Some(143),
            error: Some("terminated by SIGTERM".into()),
            note: "ended by SIGTERM after 4m12s".into(),
        },
    )?;
    let checked = started(
        &mut store,
        "task_manager",
        "cargo fmt --check",
        Priority::Normal,
        now() - 60,
    )?;
    ended(
        &mut store,
        checked,
        Outcome {
            status: JobStatus::Succeeded,
            exit_code: Some(0),
            error: None,
            note: "exit code 0 after 2s".into(),
        },
    )?;
    for (command, priority) in [
        ("npm run build", Priority::High),
        ("python3 scripts/sync_docs.py", Priority::Normal),
        ("pg_dump tman | gzip > backup.gz", Priority::Low),
    ] {
        store.job_insert(NewJob {
            project: "website".into(),
            title: command.into(),
            command: command.into(),
            cwd: None,
            priority,
            actor: "zcode".into(),
        })?;
    }
    store.set_job_slots(3)?;

    // What the commands printed, as the runner would have kept it.
    std::fs::create_dir_all(jobs::log_dir(db_path))?;
    let log = |id: i64, text: &str| std::fs::write(jobs::log_path(db_path, id), text);
    log(
        running,
        "running 76 tests\ntest jobs::runner::a_stopped_command_is_continued_where_it_stood ... ok\ntest \
         jobs::store::queue_order_follows_priority_then_age ... ok\ntest gui::keys::keys_do_what_the_help_says ... \
         ok\ntest cli::guide_lists_every_command ... ok\ntest mcp::tools_answer_without_running_anything ... ok\n\
         test jobs::runner::a_runner_killed_on_the_job_is_replaced ... ok\ntest store::a_version_4_database_\
         migrates_in_place ... ok\n",
    )?;
    log(
        failed,
        "warning: unused variable: `seen`\n  --> src/gui/mod.rs:618:13\nwarning: method `task` is never used\n  \
         --> src/gui/tasks.rs:586:19\nerror: could not compile `tman` (bin \"tman\") due to 2 previous errors\n",
    )?;
    log(
        building,
        "Compiling tman v0.1.0 (/home/dzj/file/code/task_manager)\nCompiling rusqlite v0.44.0\n",
    )?;
    log(held, "sending incremental file list\n")?;
    Ok(Gallery {
        failed,
        building,
        third_in_list: quiet,
    })
}

/// Draws both pages, with and without a selection, with the list of keys
/// open, narrow, and at a high-DPI scale.
#[test]
#[ignore = "draws images on request: TM_SNAPSHOTS=DIR cargo test --features snapshots --bin tman snapshots -- --ignored"]
fn snapshots_of_the_window() -> Result<()> {
    let Some(dir) = std::env::var_os("TM_SNAPSHOTS") else {
        bail!("TM_SNAPSHOTS names the directory to write the images to");
    };
    let dir = PathBuf::from(dir);
    std::fs::create_dir_all(&dir)?;
    let scratch = tempfile::tempdir()?;
    let db_path = scratch.path().join("tasks.sqlite");
    let jobs = gallery(&db_path)?;

    // Where the middle of a list row is: the rows start under the header (46
    // points) and the column heads (28), and are 30 apart.
    let row = |index: usize| 74. + 30. * index as f32 + 15.;
    let mut shot = Shot::open(
        &dir,
        &db_path,
        Scope::All,
        Start::Tasks { selected: None },
        1320.,
        840.,
        None,
    )?;
    shot.snap("tasks-nothing-selected")?;
    shot.click(520., row(2));
    assert_eq!(
        shot.standing().1,
        Some(jobs.third_in_list),
        "the third row is the task picked"
    );
    shot.snap("tasks")?;
    shot.keys("7");
    shot.snap("tasks-all")?;
    // The Start button of the pane.
    shot.hover(940., 151.);
    shot.snap("tasks-tooltip")?;
    shot.keys("?");
    shot.snap("tasks-keys")?;
    shot.keys("escape");

    shot.click(146., 23.);
    assert_eq!(
        shot.standing().0,
        super::Page::Jobs,
        "the Jobs tab changes the page"
    );
    shot.snap("jobs-nothing-selected")?;
    shot.click(520., row(0));
    assert!(shot.standing().1.is_some(), "the first job is picked");
    shot.snap("job-running")?;
    shot.keys("6");
    shot.snap("jobs-all")?;
    shot.keys("?");
    shot.snap("jobs-keys")?;
    shot.keys("escape");

    // Opened on a job that ended: every job is listed, and it is the one picked.
    let mut ended = Shot::open(
        &dir,
        &db_path,
        Scope::All,
        Start::Jobs {
            selected: Some(jobs.failed),
        },
        1320.,
        840.,
        None,
    )?;
    assert_eq!(ended.standing().1, Some(jobs.failed));
    ended.snap("job-failed")?;

    let mut narrow = Shot::open(
        &dir,
        &db_path,
        Scope::Project("task_manager".into()),
        Start::Jobs {
            selected: Some(jobs.building),
        },
        1040.,
        620.,
        None,
    )?;
    narrow.snap("jobs-narrow")?;

    let mut dense = Shot::open(
        &dir,
        &db_path,
        Scope::Project("task_manager".into()),
        Start::Tasks {
            selected: Some(jobs.third_in_list),
        },
        1320.,
        840.,
        None,
    )?;
    dense
        .cx
        .simulate_window_scale_factor_change(dense.window, 1.5);
    dense.snap("tasks-hidpi")?;

    // The window drawing its own title bar, as it has to under a compositor
    // that draws none. What it shows comes from the same clicks and keys.
    let floating = Decorations::Client {
        tiling: Tiling::default(),
    };
    // The margin and the border: between the window's edge and its content.
    let inset = f32::from(MARGIN) + 1.;
    let framed = Frame::new(Decorations::Server, Some(floating));
    let mut shot = Shot::open(
        &dir,
        &db_path,
        Scope::All,
        Start::Tasks { selected: None },
        1320.,
        840.,
        Some(floating),
    )?;
    shot.snap("frame-tasks")?;
    shot.click(520. + inset, row(2) + inset);
    assert_eq!(
        shot.standing().1,
        Some(jobs.third_in_list),
        "the third row is the task picked, margin and all"
    );
    // The close button, under the pointer.
    let center = |from_right: usize| {
        let at = button_center(&framed, px(1320.), from_right);
        (f32::from(at.x), f32::from(at.y))
    };
    let (close, zoom) = (center(0), center(1));
    shot.hover(zoom.0, zoom.1);
    shot.snap("frame-hover-maximize")?;
    shot.hover(close.0, close.1);
    shot.snap("frame-hover-close")?;

    // The menu of a right-click, on the break task.
    shot.right_click(520. + inset, row(1) + inset);
    assert!(shot.menu().is_some(), "the right-click opens the menu");
    shot.snap("frame-menu")?;
    shot.keys("escape");
    assert!(shot.menu().is_none(), "esc closes it");

    // A notice up by the corner, and the window without the focus.
    shot.poke(|this, cx| {
        this.flash(
            NoticeKind::Error,
            "task #418 not found: it was deleted while the window was open",
            cx,
        )
    });
    shot.snap("frame-notice")?;
    shot.poke(|this, cx| {
        this.notice = None;
        this.active = false;
        cx.notify();
    });
    shot.snap("frame-inactive")?;

    let mut jobs_shot = Shot::open(
        &dir,
        &db_path,
        Scope::All,
        Start::Jobs {
            selected: Some(jobs.building),
        },
        1320.,
        840.,
        Some(floating),
    )?;
    jobs_shot.snap("frame-job")?;
    jobs_shot.keys("6");
    jobs_shot.snap("frame-jobs-all")?;

    // Snapped to the left of the screen, and maximized: those edges are flush.
    let mut snapped = Shot::open(
        &dir,
        &db_path,
        Scope::Project("task_manager".into()),
        Start::Tasks {
            selected: Some(jobs.third_in_list),
        },
        1320.,
        840.,
        Some(Decorations::Client {
            tiling: Tiling {
                left: true,
                ..Tiling::default()
            },
        }),
    )?;
    snapped.snap("frame-snapped")?;
    let mut maximized = Shot::open(
        &dir,
        &db_path,
        Scope::Project("task_manager".into()),
        Start::Jobs {
            selected: Some(jobs.failed),
        },
        1320.,
        840.,
        Some(Decorations::Client {
            tiling: Tiling::tiled(),
        }),
    )?;
    maximized.snap("frame-maximized")?;

    let mut narrow = Shot::open(
        &dir,
        &db_path,
        Scope::Project("task_manager".into()),
        Start::Tasks {
            selected: Some(jobs.third_in_list),
        },
        1040.,
        620.,
        Some(floating),
    )?;
    narrow.snap("frame-narrow")?;
    Ok(())
}
