//! The window's keys, pressed for real: every one goes through the key map
//! and the dispatch tree of a window that was drawn, as it would from a
//! keyboard. The window needs no display to be drawn and driven.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gpui::{
    AnyWindowHandle, App, AppContext as _, AsyncApp, Bounds, Decorations, Keystroke, Modifiers,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, PlatformInput, Point,
    ResizeEdge, Tiling, WindowBounds, WindowOptions, point, px, size,
};

use super::{
    Filter, JobFilter, MENU_WIDTH, NOTICE_FOR, NoticeKind, Page, Scope, Start, Subject, TaskApp,
    frame, init, render,
};
use crate::gui::frame::{Ask, button_center};
use crate::jobs::{JobStatus, NewJob, Outcome};
use crate::model::{Priority, Status};
use crate::store::{NewTask, Store};

/// The ids a test database was seeded with.
struct Seeded {
    /// Tasks of project "p": `a` to do, `b` doing, `c` done.
    a: i64,
    b: i64,
    c: i64,
    /// Jobs of project "p": one queued, one running, one that ended.
    queued: i64,
    running: i64,
    ended: i64,
}

/// Tasks in every state the keys act on, and jobs going, waiting and done.
/// Nothing runs: the jobs are claimed by hand.
fn seed(db_path: &Path) -> Seeded {
    let mut store = Store::open(db_path).unwrap();
    let mut task = |title: &str, status: Status| {
        store
            .insert(NewTask {
                project: "p".into(),
                workdir: None,
                parent_id: None,
                title: title.into(),
                description: String::new(),
                status,
                priority: Priority::Normal,
                assignee: None,
                tags: vec![],
                due_at: None,
                actor: "tester".into(),
            })
            .unwrap()
            .id
    };
    let (a, b, c) = (
        task("a", Status::Todo),
        task("b", Status::Doing),
        task("c", Status::Done),
    );

    let job = |command: &str, priority: Priority| NewJob {
        project: "p".into(),
        title: command.into(),
        command: command.into(),
        cwd: None,
        priority,
        actor: "tester".into(),
    };
    let queued = store
        .job_insert(job("cargo test", Priority::Normal))
        .unwrap()
        .id;
    let running = store
        .job_insert(job("cargo build", Priority::Urgent))
        .unwrap()
        .id;
    assert_eq!(
        store.job_claim_next("runner", 10).unwrap().unwrap().id,
        running
    );
    store.job_set_pid(running, Some(4242)).unwrap();
    let ended = store.job_insert(job("echo hi", Priority::High)).unwrap().id;
    assert_eq!(
        store.job_claim_next("runner", 20).unwrap().unwrap().id,
        ended
    );
    store.job_set_pid(ended, Some(4243)).unwrap();
    store
        .job_finish(
            ended,
            Outcome {
                status: JobStatus::Succeeded,
                exit_code: Some(0),
                error: None,
                note: "exit code 0 after 0s".into(),
            },
            "runner",
        )
        .unwrap();
    Seeded {
        a,
        b,
        c,
        queued,
        running,
        ended,
    }
}

/// Presses the keys of `keys`, space separated, as a keyboard would; each must
/// reach a binding of the window.
fn press(
    cx: &mut AsyncApp,
    view: gpui::Entity<TaskApp>,
    window: AnyWindowHandle,
    keys: &'static str,
) {
    for key in keys.split(' ') {
        window
            .update(cx, |_, window, cx| {
                // A key is matched against the window as last drawn.
                window.draw(cx).clear(cx);
                let handled = window.dispatch_keystroke(Keystroke::parse(key).unwrap(), cx);
                let this = view.read(cx);
                assert!(
                    handled,
                    "{key} is bound to something (page {:?}, help {})",
                    this.page, this.help
                );
            })
            .unwrap();
    }
}

/// Presses the keys of `keys` where nothing is meant to answer: none may
/// reach a binding.
fn ignored(cx: &mut AsyncApp, window: AnyWindowHandle, keys: &'static str) {
    for key in keys.split(' ') {
        window
            .update(cx, |_, window, cx| {
                window.draw(cx).clear(cx);
                let handled = window.dispatch_keystroke(Keystroke::parse(key).unwrap(), cx);
                assert!(!handled, "{key} must not reach the page behind");
            })
            .unwrap();
    }
}

async fn settle(cx: &mut AsyncApp) {
    cx.background_executor()
        .timer(Duration::from_millis(200))
        .await;
}

/// A press and a release of `button` at `x`, `y`, in points of the window.
fn click(cx: &mut AsyncApp, window: AnyWindowHandle, x: f32, y: f32, button: MouseButton) {
    let position = point(px(x), px(y));
    window
        .update(cx, |_, window, cx| {
            // A press lands on the window as last drawn.
            window.draw(cx).clear(cx);
            window.dispatch_event(hover(position), cx);
            window.dispatch_event(press_at(position, button), cx);
            window.dispatch_event(release(position, button), cx);
        })
        .unwrap();
}

fn hover(position: Point<Pixels>) -> PlatformInput {
    PlatformInput::MouseMove(MouseMoveEvent {
        position,
        modifiers: Modifiers::none(),
        pressed_button: None,
    })
}

fn press_at(position: Point<Pixels>, button: MouseButton) -> PlatformInput {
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

/// Opens the window over a fresh database and presses the keys the help lists,
/// asserting what each led to as it goes.
#[test]
fn keys_do_what_the_help_says() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("tasks.sqlite");
    let ids = seed(&db_path);
    let (report, reported) = std::sync::mpsc::channel::<()>();

    gpui_platform::headless().run(move |cx: &mut App| {
        render::init(cx);
        let view = cx.new(|cx| {
            TaskApp::new_with(
                db_path.clone(),
                Scope::Project("p".into()),
                "p".into(),
                Start::Tasks { selected: None },
                false,
                cx,
            )
        });
        let focus = view.read(cx).focus_handle.clone();
        let bounds = Bounds {
            origin: point(px(0.), px(0.)),
            size: size(px(1320.), px(840.)),
        };
        cx.spawn(async move |cx: &mut AsyncApp| {
            // Never let a stuck refresh hang the test.
            let watchdog = cx.background_executor().timer(Duration::from_secs(30));
            let window: AnyWindowHandle = cx
                .open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(bounds)),
                        ..Default::default()
                    },
                    {
                        let view = view.clone();
                        move |window, cx| {
                            window.focus(&focus, cx);
                            view.clone()
                        }
                    },
                )
                .await
                .expect("a window opens with no display")
                .into();

            let selected = |cx: &mut AsyncApp| view.read_with(cx, |this, _| this.selected);
            let rows = |cx: &mut AsyncApp| {
                view.read_with(cx, |this, _| {
                    this.rows
                        .iter()
                        .map(|row| this.tasks[row.task].id)
                        .collect::<Vec<_>>()
                })
            };
            let filter = |cx: &mut AsyncApp| view.read_with(cx, |this, _| this.filter);
            let help = |cx: &mut AsyncApp| view.read_with(cx, |this, _| this.help);
            let page = |cx: &mut AsyncApp| view.read_with(cx, |this, _| this.page);
            let job_rows = |cx: &mut AsyncApp| {
                view.read_with(cx, |this, _| {
                    this.job_rows
                        .iter()
                        .map(|&i| this.jobs[i].id)
                        .collect::<Vec<_>>()
                })
            };
            let job_selected = |cx: &mut AsyncApp| view.read_with(cx, |this, _| this.job_selected);
            let job_filter = |cx: &mut AsyncApp| view.read_with(cx, |this, _| this.job_filter);
            let stored = |id| Store::open(&db_path).unwrap().get(id).unwrap().unwrap();
            let stored_job = |id| Store::open(&db_path).unwrap().job_get(id).unwrap().unwrap();
            let error = |cx: &mut AsyncApp| view.read_with(cx, |this, _| this.error.clone());

            settle(cx).await;
            assert_eq!(page(cx), Page::Tasks, "tasks come first");

            // Arrows, ends and pages move the selection; the ends hold it.
            press(cx, view.clone(), window, "down");
            settle(cx).await;
            assert_eq!(selected(cx), Some(ids.b), "down picks the first row");
            press(cx, view.clone(), window, "down down");
            settle(cx).await;
            assert_eq!(selected(cx), Some(ids.a), "the end holds the selection");
            press(cx, view.clone(), window, "up");
            settle(cx).await;
            assert_eq!(selected(cx), Some(ids.b));
            press(cx, view.clone(), window, "end");
            settle(cx).await;
            assert_eq!(selected(cx), Some(ids.a), "end");
            press(cx, view.clone(), window, "home");
            settle(cx).await;
            assert_eq!(selected(cx), Some(ids.b), "home");
            // Two rows never fill a page: a page down reaches the last row.
            press(cx, view.clone(), window, "pagedown");
            settle(cx).await;
            assert_eq!(selected(cx), Some(ids.a), "pagedown");
            press(cx, view.clone(), window, "pageup");
            settle(cx).await;
            assert_eq!(selected(cx), Some(ids.b), "pageup");

            // Space closes a task, and on a closed one undoes it.
            press(cx, view.clone(), window, "space");
            settle(cx).await;
            settle(cx).await;
            assert_eq!(stored(ids.b).status, Status::Done);
            assert_eq!(rows(cx), [ids.a], "a closed task leaves the open filter");
            assert_eq!(selected(cx), Some(ids.b), "but stays in the pane");
            press(cx, view.clone(), window, "space");
            settle(cx).await;
            settle(cx).await;
            assert_eq!(stored(ids.b).status, Status::Todo, "space undoes");

            // The letters set a status.
            for (key, status) in [
                ("b", Status::Blocked),
                ("i", Status::Break),
                ("u", Status::Todo),
                ("s", Status::Doing),
            ] {
                press(cx, view.clone(), window, key);
                settle(cx).await;
                settle(cx).await;
                assert_eq!(stored(ids.b).status, status, "{key}");
            }

            // The brackets walk the priority scale, and stop at its ends.
            press(cx, view.clone(), window, "]");
            settle(cx).await;
            settle(cx).await;
            assert_eq!(stored(ids.b).priority, Priority::High);
            press(cx, view.clone(), window, "[ [ [");
            settle(cx).await;
            settle(cx).await;
            assert_eq!(stored(ids.b).priority, Priority::Low);

            // The number keys follow the chips.
            press(cx, view.clone(), window, "7");
            assert_eq!(
                (filter(cx), rows(cx)),
                (Filter::All, vec![ids.b, ids.a, ids.c])
            );
            press(cx, view.clone(), window, "4");
            assert_eq!(rows(cx), [ids.b], "chip 4 is Doing");
            press(cx, view.clone(), window, "1");
            assert_eq!(filter(cx), Filter::Open);

            // x cancels; u reopens.
            press(cx, view.clone(), window, "x");
            settle(cx).await;
            settle(cx).await;
            assert_eq!(stored(ids.b).status, Status::Cancelled);
            press(cx, view.clone(), window, "u");
            settle(cx).await;
            settle(cx).await;
            assert_eq!(stored(ids.b).status, Status::Todo);

            // Tab and the function keys change the page; what was selected stays.
            press(cx, view.clone(), window, "tab");
            assert_eq!(page(cx), Page::Jobs);
            assert_eq!(job_rows(cx), [ids.running, ids.queued], "the active jobs");
            assert_eq!(job_selected(cx), None);
            press(cx, view.clone(), window, "ctrl-1");
            assert_eq!(page(cx), Page::Tasks);
            assert_eq!(selected(cx), Some(ids.b), "the task is still selected");
            press(cx, view.clone(), window, "ctrl-2");
            assert_eq!(page(cx), Page::Jobs);

            // On jobs: the numbers and the brackets work the same, space pauses
            // and resumes, x cancels.
            press(cx, view.clone(), window, "2 down");
            settle(cx).await;
            assert_eq!(
                (job_filter(cx), job_rows(cx)),
                (JobFilter::Queued, vec![ids.queued])
            );
            assert_eq!(job_selected(cx), Some(ids.queued));
            press(cx, view.clone(), window, "]");
            settle(cx).await;
            settle(cx).await;
            assert_eq!(stored_job(ids.queued).priority, Priority::High);
            press(cx, view.clone(), window, "space");
            settle(cx).await;
            settle(cx).await;
            assert_eq!(stored_job(ids.queued).status, JobStatus::Paused);
            assert!(job_rows(cx).is_empty(), "it left the Queued filter");
            assert_eq!(job_selected(cx), Some(ids.queued), "but stays in the pane");
            press(cx, view.clone(), window, "4");
            assert_eq!(job_rows(cx), vec![ids.queued], "under Paused");
            press(cx, view.clone(), window, "space");
            settle(cx).await;
            settle(cx).await;
            assert_eq!(
                stored_job(ids.queued).status,
                JobStatus::Queued,
                "space resumes"
            );
            press(cx, view.clone(), window, "5");
            assert_eq!(
                job_rows(cx),
                vec![ids.ended],
                "what ended is under Finished"
            );
            press(cx, view.clone(), window, "1 down down x");
            settle(cx).await;
            settle(cx).await;
            assert_eq!(
                stored_job(ids.queued).status,
                JobStatus::Cancelled,
                "x cancels the job under the selection"
            );

            // The list of keys is modal: only what closes it gets through.
            press(cx, view.clone(), window, "?");
            assert!(help(cx));
            let before = job_selected(cx);
            ignored(cx, window, "down space x ]");
            assert_eq!(job_selected(cx), before, "nothing acts behind the list");
            assert_eq!(
                stored_job(ids.running).status,
                JobStatus::Running,
                "and nothing reaches the job"
            );
            press(cx, view.clone(), window, "escape");
            assert!(!help(cx), "esc closes it");
            press(cx, view.clone(), window, "? ?");
            assert!(!help(cx), "and ? toggles it");

            // esc without the list clears the selection of the page showing.
            press(cx, view.clone(), window, "escape");
            assert_eq!(job_selected(cx), None);
            press(cx, view.clone(), window, "shift-tab");
            assert_eq!(page(cx), Page::Tasks);
            assert_eq!(selected(cx), Some(ids.b), "the task again");

            assert_eq!(error(cx), None, "nothing went wrong on the way");
            report.send(()).unwrap();
            cx.update(|cx| cx.quit());
            watchdog.await;
        })
        .detach();
    });
    reported
        .recv_timeout(Duration::from_secs(60))
        .expect("the keys did not get through the script");
}

/// The window's own frame and the menu of a right-click, driven by the mouse:
/// what each press asks of the window, what reaches the page behind, and
/// that the close button ends the program.
#[test]
fn the_title_bar_and_the_menu_work_by_mouse() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("tasks.sqlite");
    let ids = seed(&db_path);
    let (report, reported) = std::sync::mpsc::channel::<()>();
    // Whether it was the watchdog that ended the program, and not the button.
    let by_watchdog = Arc::new(AtomicBool::new(false));

    let floating = Decorations::Client {
        tiling: Tiling::default(),
    };
    let fired = Arc::clone(&by_watchdog);
    gpui_platform::headless().run(move |cx: &mut App| {
        init(cx);
        let view = cx.new(|cx| {
            TaskApp::new_with(
                db_path.clone(),
                Scope::Project("p".into()),
                "p".into(),
                Start::Tasks { selected: None },
                false,
                cx,
            )
        });
        // A display-less window has no compositor to say who draws its title
        // bar: the window is told to draw its own.
        view.update(cx, |this, _| this.decorations = Some(floating));
        let focus = view.read(cx).focus_handle.clone();
        let by_watchdog = fired;
        let bounds = Bounds {
            origin: point(px(0.), px(0.)),
            size: size(px(1320.), px(840.)),
        };
        cx.spawn(async move |cx: &mut AsyncApp| {
            // Never let a stuck refresh hang the test.
            let watchdog = cx.background_executor().timer(Duration::from_secs(30));
            let window: AnyWindowHandle = cx
                .open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(bounds)),
                        ..Default::default()
                    },
                    {
                        let view = view.clone();
                        move |window, cx| {
                            window.focus(&focus, cx);
                            view.clone()
                        }
                    },
                )
                .await
                .expect("a window opens with no display")
                .into();

            settle(cx).await;
            let frame = frame::Frame::new(Decorations::Server, Some(floating));
            // The margin, then the border: where the content starts.
            let edge = f32::from(frame.left() + px(1.));
            let bar = edge + 23.;
            let asked = |cx: &mut AsyncApp| view.read_with(cx, |this, _| this.asked.clone());
            let menu = |cx: &mut AsyncApp| view.read_with(cx, |this, _| this.menu);
            let selected = |cx: &mut AsyncApp| view.read_with(cx, |this, _| this.selected);
            let page = |cx: &mut AsyncApp| view.read_with(cx, |this, _| this.page);
            let stored = |id| Store::open(&db_path).unwrap().get(id).unwrap().unwrap();
            let stored_job = |id| Store::open(&db_path).unwrap().job_get(id).unwrap().unwrap();
            // The rows start under the title bar and the column heads, and are 30 apart.
            let row = |index: usize| edge + 46. + 28. + 30. * index as f32 + 15.;
            // A press, in points of the window, on a point of the content.
            let on_content = |at: Point<Pixels>| (edge + f32::from(at.x), edge + f32::from(at.y));

            // A press on the bar, past the chips, moves the window; the right
            // button asks for the compositor's menu of it.
            click(cx, window, 1000., bar, MouseButton::Left);
            assert_eq!(asked(cx), [Ask::Drag]);
            click(cx, window, 1000., bar, MouseButton::Right);
            assert_eq!(asked(cx)[1..], [Ask::Menu(point(px(1000.), px(38.)))]);

            // A press on a chip is the chip's, not the bar's.
            click(cx, window, 161., bar, MouseButton::Left);
            assert_eq!(page(cx), Page::Jobs, "the page switch was pressed");
            assert_eq!(asked(cx).len(), 2, "and the bar did not take the press");

            // Its buttons do what they say, and are not presses on the bar.
            let center = |from_right: usize| {
                let at = button_center(&frame, px(1320.), from_right);
                (f32::from(at.x), f32::from(at.y))
            };
            let (close, zoom, minimize) = (center(0), center(1), center(2));
            click(cx, window, zoom.0, zoom.1, MouseButton::Left);
            click(cx, window, minimize.0, minimize.1, MouseButton::Left);
            assert_eq!(
                asked(cx)[2..],
                [Ask::Zoom, Ask::Minimize],
                "a press on a button is not a press on the bar"
            );

            // So do its edges and corners.
            click(cx, window, 700., 5., MouseButton::Left);
            click(cx, window, 5., 400., MouseButton::Left);
            click(cx, window, 1315., 835., MouseButton::Left);
            assert_eq!(
                asked(cx)[4..],
                [
                    Ask::Resize(ResizeEdge::Top),
                    Ask::Resize(ResizeEdge::Left),
                    Ask::Resize(ResizeEdge::BottomRight),
                ]
            );
            assert_eq!(
                asked(cx).len(),
                7,
                "and nothing else was asked of the window"
            );
            // A right-click on a row picks it and opens the list of what can
            // be done to it, as far from the edges of the window as it needs.
            press(cx, view.clone(), window, "ctrl-1");
            click(cx, window, 500., row(0), MouseButton::Right);
            let open = menu(cx).expect("a right-click opens the menu");
            assert_eq!(open.subject, Subject::Task(ids.b), "for the row pressed");
            assert_eq!(selected(cx), Some(ids.b), "which is picked");
            assert!(open.at.x + MENU_WIDTH < px(1320.) && open.at.y > px(0.));

            // It takes the keyboard: nothing acts on the page behind it.
            ignored(cx, window, "down space x ]");
            press(cx, view.clone(), window, "escape");
            assert!(menu(cx).is_none(), "esc closes it");
            assert_eq!(selected(cx), Some(ids.b), "and picks nothing else");

            // A press anywhere else closes it too.
            click(cx, window, 500., row(0), MouseButton::Right);
            assert!(menu(cx).is_some());
            click(cx, window, 100., 500., MouseButton::Left);
            assert!(menu(cx).is_none(), "a press elsewhere closes it");

            // A move picked from it is made, and the list closes. The task is
            // doing: done comes first.
            click(cx, window, 500., row(0), MouseButton::Right);
            let (x, y) = on_content(render::menu_row_center(&menu(cx).unwrap(), 0));
            click(cx, window, x, y, MouseButton::Left);
            settle(cx).await;
            settle(cx).await;
            assert_eq!(stored(ids.b).status, Status::Done, "Done was picked");
            assert!(menu(cx).is_none(), "and the list closed");

            // The same for a job: the one running is first among the active,
            // and pause is the first thing to do to it.
            press(cx, view.clone(), window, "ctrl-2");
            click(cx, window, 500., row(0), MouseButton::Right);
            assert_eq!(
                menu(cx).unwrap().subject,
                Subject::Job(ids.running),
                "the first job is the running one"
            );
            let (x, y) = on_content(render::menu_row_center(&menu(cx).unwrap(), 0));
            click(cx, window, x, y, MouseButton::Left);
            settle(cx).await;
            settle(cx).await;
            assert_eq!(stored_job(ids.running).status, JobStatus::Paused);
            assert!(menu(cx).is_none());

            // What goes wrong with a change is noticed for a while, and then
            // goes by itself: it is no lasting fault of the database.
            view.update(cx, |this, cx| this.set_status(9_999, Status::Done, cx));
            settle(cx).await;
            settle(cx).await;
            let (notice, error) =
                view.read_with(cx, |this, _| (this.notice.clone(), this.error.clone()));
            let notice = notice.expect("the change that could not be made is noticed");
            assert_eq!(notice.kind, NoticeKind::Error);
            assert_eq!(error, None);
            cx.background_executor()
                .timer(NOTICE_FOR + Duration::from_millis(300))
                .await;
            settle(cx).await;
            assert!(
                view.read_with(cx, |this, _| this.notice.is_none()),
                "the notice goes away"
            );

            // The close button ends the program, as ctrl-q does.
            report.send(()).unwrap();
            click(cx, window, close.0, close.1, MouseButton::Left);
            // If the button did not end it, the watchdog does, and says so.
            watchdog.await;
            by_watchdog.store(true, Ordering::SeqCst);
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
    reported
        .recv_timeout(Duration::from_secs(60))
        .expect("the mouse did not get through the script");
    assert!(
        !by_watchdog.load(Ordering::SeqCst),
        "the close button ended the program"
    );
}
