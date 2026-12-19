//! The window around the two pages: the title bar with the page switch, the
//! filter chips and — where no compositor draws one — the window's buttons;
//! the project sidebar, the status bar, the list of keys and the menu of a
//! right-click. Tasks and jobs each draw their own list and detail pane.

use std::time::Duration;

use gpui::{
    AnyElement, AnyView, App, ClickEvent, Context, ElementId, FontWeight, Hsla,
    InteractiveElement as _, IntoElement, KeyBinding, MouseButton, MouseDownEvent, Pixels, Render,
    SharedString, Styled as _, Window, WindowControls, actions, black, div, prelude::*, px,
    relative, rgb,
};

use super::frame::{Ask, BUTTON_EDGE, Frame, HEADER, RADIUS, shadow, window_buttons};
use super::{
    Filter, JobFilter, Menu, Move, NoticeKind, Page, Scope, Subject, TaskApp, move_targets,
};
use crate::format as fmt;
use crate::gui::theme::Theme;
use crate::jobs::JobCounts;
use crate::model::{Entry, ProjectSummary, Status};

actions!(
    task_app,
    [
        SelectNext,
        SelectPrev,
        SelectFirst,
        SelectLast,
        SelectPageDown,
        SelectPageUp,
        /// What the space bar does: mark a task done, pause or resume a job.
        Primary,
        /// Get it going: start a task, resume a job.
        Start,
        Block,
        MarkBreak,
        Reopen,
        Cancel,
        RaisePriority,
        LowerPriority,
        Refresh,
        ClearSelection,
        Quit,
        ShowTasks,
        ShowJobs,
        NextPage,
        PrevPage,
        ToggleHelp,
    ]
);

/// The filter chip at this position, counting from the left. It carries a
/// number, so the keys `1` to `9` are one action with nine bindings.
#[derive(Clone, PartialEq, Eq, Debug, gpui::Action)]
#[action(namespace = task_app, no_json)]
pub(crate) struct FilterChip(pub usize);

/// Width of the detail pane, the same on both pages: a little narrower
/// where the list needs the room.
pub(super) fn detail_width(compact: bool) -> Pixels {
    px(if compact { 372. } else { 430. })
}

/// Below this width the lists drop a column or two to keep their titles.
const COMPACT_BELOW: Pixels = px(1200.);

/// Widths of the columns both lists start with.
pub(super) const COL_ID: Pixels = px(44.);
pub(super) const COL_MARK: Pixels = px(36.);
pub(super) const COL_PRIORITY: Pixels = px(22.);
/// The column of the project tag, which both lists have when they cover
/// every project.
pub(super) const COL_PROJECT: Pixels = px(110.);

/// The key context of the window, on the root view.
const KEYS: &str = "TaskApp";
/// The same window with its list of keys open over it: then only what closes
/// the list, or quits, is bound, so nothing acts on the page behind.
const KEYS_HELP: &str = "TaskAppHelp";
/// And with the menu of a right-click open: only what dismisses it.
const KEYS_MENU: &str = "TaskAppMenu";

/// Key bindings, all scoped to the root view's key context. The number keys
/// follow the filter chips, so they are listed in chip order.
pub(crate) fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("down", SelectNext, Some(KEYS)),
        KeyBinding::new("ctrl-n", SelectNext, Some(KEYS)),
        KeyBinding::new("up", SelectPrev, Some(KEYS)),
        KeyBinding::new("ctrl-p", SelectPrev, Some(KEYS)),
        KeyBinding::new("home", SelectFirst, Some(KEYS)),
        KeyBinding::new("end", SelectLast, Some(KEYS)),
        KeyBinding::new("pagedown", SelectPageDown, Some(KEYS)),
        KeyBinding::new("pageup", SelectPageUp, Some(KEYS)),
        KeyBinding::new("space", Primary, Some(KEYS)),
        KeyBinding::new("s", Start, Some(KEYS)),
        KeyBinding::new("b", Block, Some(KEYS)),
        KeyBinding::new("i", MarkBreak, Some(KEYS)),
        KeyBinding::new("u", Reopen, Some(KEYS)),
        KeyBinding::new("x", Cancel, Some(KEYS)),
        KeyBinding::new("]", RaisePriority, Some(KEYS)),
        KeyBinding::new("[", LowerPriority, Some(KEYS)),
        KeyBinding::new("r", Refresh, Some(KEYS)),
        KeyBinding::new("1", FilterChip(0), Some(KEYS)),
        KeyBinding::new("2", FilterChip(1), Some(KEYS)),
        KeyBinding::new("3", FilterChip(2), Some(KEYS)),
        KeyBinding::new("4", FilterChip(3), Some(KEYS)),
        KeyBinding::new("5", FilterChip(4), Some(KEYS)),
        KeyBinding::new("6", FilterChip(5), Some(KEYS)),
        KeyBinding::new("7", FilterChip(6), Some(KEYS)),
        KeyBinding::new("8", FilterChip(7), Some(KEYS)),
        KeyBinding::new("9", FilterChip(8), Some(KEYS)),
        KeyBinding::new("escape", ClearSelection, Some(KEYS)),
        KeyBinding::new("ctrl-q", Quit, Some(KEYS)),
        KeyBinding::new("ctrl-1", ShowTasks, Some(KEYS)),
        KeyBinding::new("ctrl-2", ShowJobs, Some(KEYS)),
        KeyBinding::new("tab", NextPage, Some(KEYS)),
        KeyBinding::new("shift-tab", PrevPage, Some(KEYS)),
        KeyBinding::new("?", ToggleHelp, Some(KEYS)),
        KeyBinding::new("escape", ClearSelection, Some(KEYS_HELP)),
        KeyBinding::new("?", ToggleHelp, Some(KEYS_HELP)),
        KeyBinding::new("ctrl-q", Quit, Some(KEYS_HELP)),
        KeyBinding::new("escape", ClearSelection, Some(KEYS_MENU)),
        KeyBinding::new("ctrl-q", Quit, Some(KEYS_MENU)),
    ]);
}

/// What the status bar says of the keys, a short list for the page showing;
/// `?` has all of them.
fn key_hints(page: Page) -> &'static str {
    match page {
        Page::Tasks => {
            "↑↓ select   space done/undo   s start   b block   i break   u reopen   x cancel   \
             [ ] priority   1-7 filters   right-click menu   tab jobs   ? keys"
        }
        Page::Jobs => {
            "↑↓ select   space pause/resume   x cancel   [ ] priority   1-6 filters   right-click \
             menu   tab tasks   ? keys"
        }
    }
}

/// The keys of one page or of both, for the list `?` opens.
fn key_list(page: Page) -> Vec<Vec<(&'static str, &'static str)>> {
    let everywhere: Vec<(&'static str, &'static str)> = vec![
        ("↑ ↓   ctrl-p ctrl-n", "Select the row above or below"),
        ("home   end", "Select the first or the last row"),
        ("pgup   pgdn", "Move a page up or down"),
        ("tab   shift-tab", "Switch page: tasks ↔ jobs"),
        ("ctrl-1   ctrl-2", "Show tasks, show jobs"),
        ("r", "Refresh, and look for interrupted work now"),
        ("right-click", "On a row: a list of what can be done to it"),
        ("esc", "Close that list or this one; or select nothing"),
        ("?", "This list of keys"),
        ("ctrl-q", "Quit"),
    ];
    let page_keys: Vec<(&'static str, &'static str)> = match page {
        Page::Tasks => vec![
            ("space", "Mark done; on a closed task, undo"),
            ("s   b   i   u", "Start · block · break · reopen"),
            ("x", "Cancel"),
            ("]   [", "Raise · lower the priority"),
            (
                "1 – 7",
                "Open · blocked · break · doing · todo · done · all",
            ),
            ("double-click", "Mark done, or undo"),
        ],
        Page::Jobs => vec![
            ("space   s", "Pause a job; paused, resume it"),
            ("x", "Cancel a job"),
            ("]   [", "Raise · lower its place in the queue"),
            (
                "1 – 6",
                "Active · queued · running · paused · finished · all",
            ),
            ("double-click", "Pause, or resume"),
        ],
    };
    vec![everywhere, page_keys]
}

/// How many rows the menu of a right-click has in each of its parts, from
/// which its height is reckoned before it is drawn.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct MenuRows {
    /// The moves the row can make.
    pub moves: usize,
    /// Whether the priority is shown.
    pub priority: bool,
    /// The projects a task can move to, where it is a task; at most as many
    /// as are listed without scrolling.
    pub targets: Option<usize>,
}

impl MenuRows {
    pub(super) fn none() -> MenuRows {
        MenuRows::default()
    }
}

/// One row of the menu, and of its title.
const MENU_ROW: Pixels = px(28.);
/// How tall the caption over a part of the menu is.
const MENU_CAPTION: Pixels = px(20.);
/// Room inside the menu, around its rows.
const MENU_PAD: Pixels = px(8.);
/// The most the projects a task can move to take, before they scroll.
const MENU_TARGETS: Pixels = px(150.);

/// How tall the menu comes out with these rows: what the window must have
/// room for below where it opens.
pub(super) fn menu_extent(rows: MenuRows) -> Pixels {
    // Rows one under the other, each followed by the menu's own gap.
    let stacked = |count: usize| count as f32 * (MENU_ROW + px(2.));
    let mut height = 2. * MENU_PAD + MENU_ROW + px(2.) + px(1.) + px(2.) + stacked(rows.moves);
    if rows.priority {
        height += px(1.) + px(2.) + MENU_CAPTION + px(2.) + MENU_ROW + px(2.);
    }
    if let Some(targets) = rows.targets {
        // One line says so when there is nowhere to move to.
        let list = if targets == 0 {
            MENU_ROW + px(2.)
        } else {
            stacked(targets).min(MENU_TARGETS)
        };
        height += px(1.) + px(2.) + MENU_CAPTION + px(2.) + list;
    }
    height
}

impl Render for TaskApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme.clone();
        let frame = Frame::new(window.window_decorations(), self.decorations);
        self.title_window(window);
        // The compositor places the window by its content: the shadow lies outside it.
        window.set_client_inset(frame.inset());
        let compact = f32::from(window.viewport_size().width - frame.left() - frame.right())
            < f32::from(COMPACT_BELOW);
        let (list, detail) = match self.page {
            Page::Tasks => (
                self.render_task_list(compact, cx),
                self.render_task_detail(compact, cx),
            ),
            Page::Jobs => (
                self.render_job_list(compact, cx),
                self.render_job_detail(compact, cx),
            ),
        };
        let (controls, maximized) = (window.window_controls(), window.is_maximized());
        // A list over the page takes the keyboard: nothing acts on what is behind it.
        let keys = match (self.help, self.menu.is_some()) {
            (true, _) => KEYS_HELP,
            (_, true) => KEYS_MENU,
            (false, false) => KEYS,
        };
        let content = div()
            .relative()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .child(self.render_header(&frame, controls, maximized, cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_row()
                    .child(self.render_sidebar(cx))
                    .child(list)
                    .child(detail),
            )
            .child(self.render_statusbar(&frame))
            .when(self.help, |this| this.child(self.render_help(cx)))
            .when_some(self.menu, |this, menu| {
                this.child(self.render_menu(&menu, cx))
            })
            .children(self.render_notice())
            // Without the keyboard focus the window is a little dimmer, as its own.
            .when(!self.active, |this| {
                this.child(div().absolute().inset_0().bg(black().opacity(0.15)))
            });
        div()
            .key_context(keys)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.move_selection(1, cx)))
            .on_action(cx.listener(|this, _: &SelectPrev, _, cx| this.move_selection(-1, cx)))
            .on_action(
                cx.listener(|this, _: &SelectFirst, _, cx| this.move_selection_by(Move::First, cx)),
            )
            .on_action(
                cx.listener(|this, _: &SelectLast, _, cx| this.move_selection_by(Move::Last, cx)),
            )
            .on_action(cx.listener(|this, _: &SelectPageDown, _, cx| {
                this.move_selection_by(Move::Page(1), cx)
            }))
            .on_action(cx.listener(|this, _: &SelectPageUp, _, cx| {
                this.move_selection_by(Move::Page(-1), cx)
            }))
            .on_action(cx.listener(|this, _: &Primary, _, cx| this.primary_action(cx)))
            .on_action(cx.listener(|this, _: &Start, _, cx| this.start_selected(cx)))
            .on_action(cx.listener(|this, _: &Block, _, cx| {
                if this.page == Page::Tasks {
                    this.with_selected(cx, |this, id, cx| this.set_status(id, Status::Blocked, cx));
                }
            }))
            .on_action(cx.listener(|this, _: &MarkBreak, _, cx| {
                if this.page == Page::Tasks {
                    this.with_selected(cx, |this, id, cx| this.set_status(id, Status::Break, cx));
                }
            }))
            .on_action(cx.listener(|this, _: &Reopen, _, cx| {
                if this.page == Page::Tasks {
                    this.with_selected(cx, |this, id, cx| this.set_status(id, Status::Todo, cx));
                }
            }))
            .on_action(cx.listener(|this, _: &Cancel, _, cx| this.cancel_selected(cx)))
            .on_action(cx.listener(|this, _: &RaisePriority, _, cx| this.nudge_priority(1, cx)))
            .on_action(cx.listener(|this, _: &LowerPriority, _, cx| this.nudge_priority(-1, cx)))
            .on_action(cx.listener(|this, _: &Refresh, _, cx| {
                this.refresh(cx);
                this.scan_for_breaks(cx);
            }))
            .on_action(
                cx.listener(|this, filter: &FilterChip, _, cx| this.set_filter_index(filter.0, cx)),
            )
            .on_action(cx.listener(|this, _: &ClearSelection, _, cx| this.clear_selection(cx)))
            .on_action(cx.listener(|_, _: &Quit, _, cx| cx.quit()))
            .on_action(cx.listener(|this, _: &ShowTasks, _, cx| this.show_page(Page::Tasks, cx)))
            .on_action(cx.listener(|this, _: &ShowJobs, _, cx| this.show_page(Page::Jobs, cx)))
            .on_action(
                cx.listener(|this, _: &NextPage, _, cx| this.show_page(this.page.other(), cx)),
            )
            .on_action(
                cx.listener(|this, _: &PrevPage, _, cx| this.show_page(this.page.other(), cx)),
            )
            .on_action(cx.listener(|this, _: &ToggleHelp, _, cx| this.toggle_help(cx)))
            .relative()
            .size_full()
            .flex()
            .text_sm()
            .text_color(theme.text)
            .child(
                // The margin the shadow falls in, on each edge that is free.
                div()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .flex()
                    .pl(frame.left())
                    .pr(frame.right())
                    .pt(frame.top())
                    .pb(frame.bottom())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .bg(theme.bg)
                            .border_color(theme.border)
                            .when(frame.free_top(), |this| this.border_t_1())
                            .when(frame.free_bottom(), |this| this.border_b_1())
                            .when(frame.free_left(), |this| this.border_l_1())
                            .when(frame.free_right(), |this| this.border_r_1())
                            .when(frame.floating(), |this| this.shadow(shadow()))
                            .child(content),
                    ),
            )
            // Last, so that the corners' squares lie over the frame they reach into.
            .children(frame.strips(cx))
    }
}

impl Page {
    /// The page that is not this one.
    pub(crate) fn other(self) -> Page {
        match self {
            Page::Tasks => Page::Jobs,
            Page::Jobs => Page::Tasks,
        }
    }
}

impl TaskApp {
    /// The top bar: the name, the page switch, and the filters of the page
    /// showing with the keys that pick them. Where the window draws its own
    /// frame, it is also the title bar: the window moves by it, and the
    /// buttons that minimize, maximize and close it sit at its end.
    fn render_header(
        &self,
        frame: &Frame,
        controls: WindowControls,
        maximized: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        div()
            .h(HEADER)
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .gap_3()
            .px_3()
            .bg(theme.panel)
            .border_b_1()
            .border_color(theme.border)
            .when(frame.corner_tl(), |this| this.rounded_tl(RADIUS))
            .when(frame.corner_tr(), |this| this.rounded_tr(RADIUS))
            .child(div().font_weight(FontWeight::BOLD).child("tman"))
            .child(self.render_page_tabs(cx))
            .child(div().w_px().h(px(18.)).bg(theme.border))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .children(match self.page {
                        Page::Tasks => Filter::ALL
                            .into_iter()
                            .enumerate()
                            .map(|(index, filter)| {
                                let count = self
                                    .tasks
                                    .iter()
                                    .filter(|task| filter.matches(task.status))
                                    .count();
                                chip(
                                    ElementId::Name(format!("filter-{}", filter.label()).into()),
                                    index,
                                    filter.label(),
                                    count,
                                    self.filter == filter,
                                    &theme,
                                    cx.listener(move |this, _: &ClickEvent, _, cx| {
                                        this.set_filter(filter, cx)
                                    }),
                                )
                            })
                            .collect::<Vec<_>>(),
                        Page::Jobs => JobFilter::ALL
                            .into_iter()
                            .enumerate()
                            .map(|(index, filter)| {
                                let count = self
                                    .jobs
                                    .iter()
                                    .filter(|job| filter.matches(job.status))
                                    .count();
                                chip(
                                    ElementId::Name(
                                        format!("job-filter-{}", filter.label()).into(),
                                    ),
                                    index,
                                    filter.label(),
                                    count,
                                    self.job_filter == filter,
                                    &theme,
                                    cx.listener(move |this, _: &ClickEvent, _, cx| {
                                        this.set_job_filter(filter, cx)
                                    }),
                                )
                            })
                            .collect::<Vec<_>>(),
                    }),
            )
            .children((self.page == Page::Jobs).then(|| self.render_runner_label()))
            // The bar is the window's: a press on it moves the window, a
            // double one maximizes it, and a right one opens the compositor's
            // menu of the window. What sits in the bar keeps its presses.
            .when(frame.own, |this| {
                let zoomable = controls.maximize;
                this.pr(BUTTON_EDGE)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &MouseDownEvent, window, _| {
                            this.ask(
                                if zoomable && event.click_count >= 2 {
                                    Ask::Zoom
                                } else {
                                    Ask::Drag
                                },
                                window,
                            )
                        }),
                    )
                    .when(controls.window_menu, |this| {
                        this.on_mouse_down(
                            MouseButton::Right,
                            cx.listener(|this, event: &MouseDownEvent, window, _| {
                                this.ask(Ask::Menu(event.position), window)
                            }),
                        )
                    })
                    .child(window_buttons(controls, maximized, &theme, cx))
            })
            .into_any_element()
    }

    /// Tasks and Jobs as a switch, each with how many need attention.
    fn render_page_tabs(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let open = self
            .tasks
            .iter()
            .filter(|task| task.status.is_open())
            .count();
        let active = self
            .jobs
            .iter()
            .filter(|job| job.status.is_active())
            .count();
        div()
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .p_0p5()
            .gap_0p5()
            .rounded_md()
            .bg(theme.chip)
            // A press on the switch is not a press on the title bar around it.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .children(
                [
                    (Page::Tasks, "Tasks", "ctrl-1", open),
                    (Page::Jobs, "Jobs", "ctrl-2", active),
                ]
                .into_iter()
                .map(|(page, label, key, count)| {
                    let (active, hover) = (self.page == page, theme.hover);
                    div()
                        .id(ElementId::Name(format!("page-{label}").into()))
                        .px_2p5()
                        .py_0p5()
                        .rounded_sm()
                        .cursor_pointer()
                        .bg(if active { theme.selected } else { theme.chip })
                        .text_color(if active { theme.text } else { theme.muted })
                        .hover(move |style| style.bg(hover))
                        .tooltip(tip(&format!("{key}, or tab")))
                        .on_click(
                            cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.show_page(page, cx)
                            }),
                        )
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .child(label.to_string())
                        .child(
                            div()
                                .text_xs()
                                .text_color(if count > 0 { theme.faint } else { theme.chip })
                                .child(count.to_string()),
                        )
                }),
            )
            .into_any_element()
    }

    /// Whether the runner is at work, and how full its slots are.
    fn render_runner_label(&self) -> AnyElement {
        let theme = self.theme.clone();
        let running = self
            .jobs
            .iter()
            .filter(|job| job.status == crate::jobs::JobStatus::Running)
            .count();
        let text = format!(
            "{} · {running} running · {} slots",
            if self.runner_at_work {
                "runner on"
            } else {
                "runner off"
            },
            self.slots
        );
        div()
            .id("runner-label")
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .gap_1p5()
            .text_xs()
            .text_color(theme.muted)
            .tooltip(tip(
                "Commands start from `tman job add`; slots: `tman job slots N`",
            ))
            .child(
                div()
                    .size(px(7.))
                    .rounded_full()
                    .bg(if self.runner_at_work {
                        theme.green
                    } else {
                        theme.faint
                    }),
            )
            .child(text)
            .into_any_element()
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let total = |of: fn(&ProjectSummary) -> i64| self.projects.iter().map(of).sum::<i64>();
        let every = JobCounts {
            running: self.job_counts.values().map(|counts| counts.running).sum(),
            paused: self.job_counts.values().map(|counts| counts.paused).sum(),
        };
        let no_jobs = JobCounts {
            running: 0,
            paused: 0,
        };
        div()
            .w(px(240.))
            .flex_shrink_0()
            .h_full()
            .flex()
            .flex_col()
            .py_2()
            .px_2()
            .gap_0p5()
            .bg(theme.bg)
            .border_r_1()
            .border_color(theme.border)
            .child(
                div()
                    .px_2()
                    .pb_1()
                    .text_xs()
                    .text_color(theme.faint)
                    .child("PROJECTS"),
            )
            .child(self.render_scope_row(
                None,
                "All projects",
                total(|project| project.open),
                total(|project| project.blocked),
                total(|project| project.broken),
                &every,
                cx,
            ))
            .children(self.projects.iter().map(|project| {
                self.render_scope_row(
                    Some(project.project.clone()),
                    &project.project,
                    project.open,
                    project.blocked,
                    project.broken,
                    self.job_counts.get(&project.project).unwrap_or(&no_jobs),
                    cx,
                )
            }))
            .into_any_element()
    }

    /// A sidebar entry: the all-projects row (`project == None`) or one project.
    #[allow(clippy::too_many_arguments)]
    fn render_scope_row(
        &self,
        project: Option<String>,
        label: &str,
        open: i64,
        blocked: i64,
        broken: i64,
        jobs: &JobCounts,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let active = match (&self.scope, &project) {
            (Scope::All, None) => true,
            (Scope::Project(current), Some(project)) => current == project,
            _ => false,
        };
        let scope = project.clone().map_or(Scope::All, Scope::Project);
        let is_home = project.as_deref() == Some(self.home_project.as_str());
        let (name, hover) = (if active { theme.text } else { theme.muted }, theme.hover);
        let row_bg = if active { theme.selected } else { theme.bg };
        div()
            .id(ElementId::Name(
                format!("project-{}", project.as_deref().unwrap_or("*")).into(),
            ))
            .h(super::ROW_HEIGHT)
            .w_full()
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .px_2()
            .rounded_md()
            .cursor_pointer()
            .bg(row_bg)
            .hover(move |style| style.bg(hover))
            .on_click(
                cx.listener(move |this, _: &ClickEvent, _, cx| this.set_scope(scope.clone(), cx)),
            )
            .child(div().w(px(6.)).h(px(6.)).rounded_full().bg(if is_home {
                theme.accent
            } else {
                theme.bg
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(name)
                    .child(label.to_string()),
            )
            .when(jobs.running > 0, |this| {
                this.child(badge(format!("▶{}", jobs.running), theme.cyan))
            })
            .when(jobs.paused > 0, |this| {
                this.child(badge(format!("‖{}", jobs.paused), theme.yellow))
            })
            .when(blocked > 0, |this| {
                this.child(badge(format!("!{blocked}"), theme.yellow))
            })
            .when(broken > 0, |this| {
                this.child(badge(format!("~{broken}"), theme.orange))
            })
            .child(
                div()
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(theme.faint)
                    .child(open.to_string()),
            )
            .into_any_element()
    }

    fn render_statusbar(&self, frame: &Frame) -> AnyElement {
        let theme = self.theme.clone();
        div()
            .h(px(28.))
            .flex_shrink_0()
            .px_3()
            .flex()
            .flex_row()
            .items_center()
            .gap_3()
            .bg(theme.panel)
            .border_t_1()
            .border_color(theme.border)
            .text_xs()
            .text_color(theme.faint)
            .when(frame.corner_bl(), |this| this.rounded_bl(RADIUS))
            .when(frame.corner_br(), |this| this.rounded_br(RADIUS))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(key_hints(self.page)),
            )
            // What keeps the window from reading the database stays up as long.
            .children(self.error.as_ref().map(|error| {
                div()
                    .flex_shrink_0()
                    .max_w(px(460.))
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .bg(theme.error.opacity(0.15))
                    .truncate()
                    .text_color(theme.error)
                    .child(error.clone())
            }))
            .child(
                div()
                    .flex_shrink_0()
                    .text_color(theme.muted)
                    .child(self.status_label()),
            )
            .into_any_element()
    }

    /// The notice up, by the lower corner of the window, until it goes away.
    fn render_notice(&self) -> Option<AnyElement> {
        let notice = self.notice.as_ref()?;
        let theme = self.theme.clone();
        let (color, mark) = match notice.kind {
            NoticeKind::Error => (theme.error, "!"),
            NoticeKind::Info => (theme.accent, "i"),
        };
        let border = color.opacity(0.5);
        Some(
            div()
                .absolute()
                .right(px(12.))
                .bottom(px(40.))
                .max_w(px(560.))
                .pl_2()
                .pr_3()
                .py_1p5()
                .rounded_lg()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .bg(rgb(0x1f2630))
                .border_1()
                .border_color(border)
                .shadow_lg()
                .child(
                    div()
                        .flex_shrink_0()
                        .size(px(16.))
                        .rounded_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(color.opacity(0.2))
                        .text_xs()
                        .text_color(color)
                        .child(mark.to_string()),
                )
                .child(
                    div()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(theme.text)
                        .child(notice.text.clone()),
                )
                .into_any_element(),
        )
    }

    /// The list of what can be done to the row that was right-clicked. A
    /// press anywhere else closes it; so does `esc`.
    fn render_menu(&self, menu: &Menu, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let dismiss = cx.listener(|this, _: &MouseDownEvent, _, cx| this.close_menu(cx));
        div()
            .absolute()
            .inset_0()
            .on_mouse_down(MouseButton::Left, dismiss)
            .child(
                div()
                    .absolute()
                    .left(menu.at.x)
                    .top(menu.at.y)
                    .w(super::MENU_WIDTH)
                    .p(MENU_PAD)
                    .rounded_lg()
                    .bg(theme.panel)
                    .border_1()
                    .border_color(theme.border)
                    .shadow_lg()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    // A press on the list itself is not a press elsewhere.
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .children(self.menu_entries(menu.subject, cx)),
            )
            .into_any_element()
    }

    /// The rows of the menu: what the row can do, its priority and — for a
    /// task — where it can move. The same things the detail pane offers.
    fn menu_entries(&self, subject: Subject, cx: &mut Context<Self>) -> Vec<AnyElement> {
        use super::tasks::task_moves;
        let theme = self.theme.clone();
        match subject {
            Subject::Task(id) => {
                let Some(task) = self.tasks.iter().find(|task| task.id == id) else {
                    return vec![menu_hint("The task is gone.", &theme)];
                };
                let mut entries = vec![
                    menu_title(&format!("#{}  {}", task.id, task.title), &theme),
                    rule(&theme),
                ];
                for a_move in task_moves(task.status) {
                    entries.push(menu_item(
                        ElementId::Name(format!("menu-{}", a_move.target.as_str()).into()),
                        a_move.label,
                        a_move.color(&theme),
                        a_move.key,
                        &theme,
                        cx.listener(move |this, _: &ClickEvent, _, cx| a_move.act(this, id, cx)),
                    ));
                }
                entries.push(rule(&theme));
                entries.push(menu_caption("PRIORITY", &theme));
                entries.push(menu_row(priority_chips(
                    id,
                    task.priority,
                    true,
                    false,
                    &theme,
                    cx,
                    |this, id, priority, cx| this.pick_task_priority(id, priority, cx),
                )));
                entries.push(rule(&theme));
                entries.push(menu_caption("MOVE TO", &theme));
                let targets: Vec<String> = move_targets(&self.projects, task)
                    .into_iter()
                    .map(str::to_string)
                    .collect();
                if targets.is_empty() {
                    entries.push(menu_hint(
                        "No other project yet: tman project add NAME",
                        &theme,
                    ));
                } else {
                    entries.push(
                        div()
                            .id("menu-targets")
                            .max_h(MENU_TARGETS)
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .children(targets.into_iter().map(|project| {
                                let target = project.clone();
                                let text = theme.text;
                                menu_item(
                                    ElementId::Name(format!("menu-to-{project}").into()),
                                    &project,
                                    text,
                                    "",
                                    &theme,
                                    cx.listener(move |this, _: &ClickEvent, _, cx| {
                                        this.menu = None;
                                        this.move_task(id, &target, cx)
                                    }),
                                )
                            }))
                            .into_any_element(),
                    );
                }
                entries
            }
            Subject::Job(id) => {
                let Some(job) = self.jobs.iter().find(|job| job.id == id) else {
                    return vec![menu_hint("The job is gone.", &theme)];
                };
                let mut entries = vec![menu_title(&job.title, &theme), rule(&theme)];
                for a_move in super::jobs::job_moves(job.status) {
                    entries.push(menu_item(
                        ElementId::Name(format!("menu-job-{}", a_move.label()).into()),
                        a_move.label(),
                        a_move.color(&theme),
                        a_move.key(),
                        &theme,
                        cx.listener(move |this, _: &ClickEvent, _, cx| a_move.act(this, id, cx)),
                    ));
                }
                entries.push(rule(&theme));
                entries.push(menu_caption("PRIORITY", &theme));
                entries.push(menu_row(priority_chips(
                    id,
                    job.priority,
                    super::jobs::priority_editable(job.status),
                    false,
                    &theme,
                    cx,
                    |this, id, priority, cx| this.pick_job_priority(id, priority, cx),
                )));
                entries
            }
        }
    }

    /// The "updated 3s ago" label, and when the last look for interrupted work was.
    fn status_label(&self) -> String {
        if self.busy {
            return "saving…".to_string();
        }
        let updated = match self.refreshed_at {
            Some(at) => format!("updated {}", fmt::relative_time(at, crate::model::now())),
            None => "loading…".to_string(),
        };
        if self.scanning {
            return format!("{updated} · scanning…");
        }
        match self.scanned_at {
            Some(at) => format!(
                "{updated} · scanned {}",
                fmt::relative_time(at, crate::model::now())
            ),
            None => updated,
        }
    }

    /// Every key of the page showing, over a veil; a click or `esc` closes it.
    fn render_help(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let dismiss = cx.listener(|this, _: &gpui::MouseDownEvent, _, cx| {
            this.help = false;
            cx.notify();
        });
        div()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(theme.veil())
            .on_mouse_down(MouseButton::Left, dismiss)
            .child(
                div()
                    .w(px(780.))
                    .max_h(px(640.))
                    .p_5()
                    .rounded_lg()
                    .bg(theme.panel)
                    .border_1()
                    .border_color(theme.border)
                    .shadow_lg()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_baseline()
                            .gap_3()
                            .child(
                                div()
                                    .text_base()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("Keys"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.faint)
                                    .child("press ? or esc to close"),
                            ),
                    )
                    .child(
                        div().flex().flex_row().items_start().gap_8().children(
                            key_list(self.page)
                                .into_iter()
                                .enumerate()
                                .map(|(column, rows)| {
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .gap_2()
                                        .child(
                                            div().pb_1().text_xs().text_color(theme.faint).child(
                                                if column == 0 {
                                                    "EVERYWHERE"
                                                } else {
                                                    match self.page {
                                                        Page::Tasks => "TASKS",
                                                        Page::Jobs => "JOBS",
                                                    }
                                                },
                                            ),
                                        )
                                        .children(rows.into_iter().map(|(keys, what)| {
                                            div()
                                                .flex()
                                                .flex_row()
                                                .items_start()
                                                .gap_3()
                                                .child(
                                                    div()
                                                        .w(px(132.))
                                                        .flex_shrink_0()
                                                        .flex()
                                                        .flex_row()
                                                        .flex_wrap()
                                                        .gap_1()
                                                        .child(keycap(keys, &theme)),
                                                )
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .text_color(theme.text)
                                                        .whitespace_normal()
                                                        .child(what),
                                                )
                                        }))
                                }),
                        ),
                    ),
            )
            .into_any_element()
    }
}

/// The first row of the menu: which row it is about.
fn menu_title(text: &str, theme: &Theme) -> AnyElement {
    div()
        .h(MENU_ROW)
        .w_full()
        .flex_shrink_0()
        .px_2()
        .flex()
        .items_center()
        .truncate()
        .text_color(theme.text)
        .child(text.to_string())
        .into_any_element()
}

/// A line between the parts of the menu.
fn rule(theme: &Theme) -> AnyElement {
    div()
        .h(px(1.))
        .w_full()
        .flex_shrink_0()
        .bg(theme.border)
        .into_any_element()
}

/// One thing to pick from the menu; `key` is the key that does the same,
/// shown when there is one.
fn menu_item(
    id: ElementId,
    label: &str,
    color: Hsla,
    key: &'static str,
    theme: &Theme,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    let hover = theme.hover;
    div()
        .id(id)
        .h(MENU_ROW)
        .w_full()
        .flex_shrink_0()
        .px_2()
        .rounded_md()
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .on_click(on_click)
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_color(color)
                .child(label.to_string()),
        )
        .when(!key.is_empty(), |this| {
            this.child(div().text_xs().text_color(theme.faint).child(key))
        })
        .into_any_element()
}

/// A row of the menu around something that is not a thing to pick: the
/// priorities, which are four chips of their own.
fn menu_row(content: AnyElement) -> AnyElement {
    div()
        .h(MENU_ROW)
        .w_full()
        .flex_shrink_0()
        .px_2()
        .flex()
        .items_center()
        .child(content)
        .into_any_element()
}

/// The small heading over a part of the menu.
fn menu_caption(text: &str, theme: &Theme) -> AnyElement {
    div()
        .h(MENU_CAPTION)
        .w_full()
        .flex_shrink_0()
        .px_2()
        .flex()
        .items_center()
        .text_xs()
        .text_color(theme.faint)
        .child(text.to_string())
        .into_any_element()
}

/// A line of the menu that says why there is nothing to pick there.
fn menu_hint(text: &str, theme: &Theme) -> AnyElement {
    div()
        .h(MENU_ROW)
        .w_full()
        .flex_shrink_0()
        .px_2()
        .truncate()
        .text_color(theme.faint)
        .child(text.to_string())
        .into_any_element()
}

/// Where the middle of the `index`-th move of the menu is: its rows come
/// under its title, each on a line of its own.
#[cfg(test)]
pub(super) fn menu_row_center(menu: &Menu, index: usize) -> gpui::Point<Pixels> {
    gpui::point(
        menu.at.x + MENU_PAD + px(48.),
        menu.at.y
            + MENU_PAD
            + MENU_ROW
            + 2. * (px(2.) + px(1.))
            + index as f32 * (MENU_ROW + px(2.))
            + MENU_ROW / 2.,
    )
}

/// A small count at the right of a sidebar row, in the color of what it counts.
fn badge(text: String, color: Hsla) -> AnyElement {
    div()
        .flex_shrink_0()
        .text_xs()
        .text_color(color)
        .child(text)
        .into_any_element()
}

/// One key of the list `?` opens, drawn as a keycap.
fn keycap(keys: &'static str, theme: &Theme) -> AnyElement {
    div()
        .px_1p5()
        .py_0p5()
        .rounded_sm()
        .border_1()
        .border_color(theme.border)
        .bg(theme.chip)
        .text_xs()
        .text_color(theme.text)
        .child(keys)
        .into_any_element()
}

/// A filter chip: the key that picks it, what it shows and how many.
#[allow(clippy::too_many_arguments)]
fn chip(
    id: ElementId,
    index: usize,
    label: &'static str,
    count: usize,
    active: bool,
    theme: &Theme,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    let hover = theme.hover;
    div()
        .id(id)
        .flex_shrink_0()
        .pl_1p5()
        .pr_2()
        .py_0p5()
        .rounded_md()
        .cursor_pointer()
        .bg(if active {
            theme.chip_active
        } else {
            theme.chip
        })
        .hover(move |style| style.bg(hover))
        // Under the title bar, a press on the chip is not a press on the bar.
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(on_click)
        .flex()
        .flex_row()
        .items_center()
        .gap_1p5()
        .children((index < 9).then(|| {
            div()
                .text_xs()
                .text_color(if active { theme.accent } else { theme.faint })
                .child((index + 1).to_string())
        }))
        .child(
            div()
                .text_color(if active { theme.accent } else { theme.muted })
                .child(label),
        )
        .child(
            div()
                .text_xs()
                .text_color(theme.faint)
                .child(count.to_string()),
        )
        .into_any_element()
}

/// A fixed-width single-line table cell.
pub(super) fn cell(text: impl Into<String>, width: Pixels, color: Hsla) -> AnyElement {
    div()
        .w(width)
        .flex_shrink_0()
        .px_1()
        .truncate()
        .text_color(color)
        .child(text.into())
        .into_any_element()
}

/// A button; `hint` is the key that does the same, shown when the pointer rests on it.
pub(super) fn button(
    id: &'static str,
    label: &str,
    color: Hsla,
    theme: &Theme,
    hint: &str,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    let (hover, pressed) = (theme.hover, theme.selected);
    let mut button = div()
        .id(id)
        .px_3()
        .py_1()
        .rounded_md()
        .border_1()
        .border_color(theme.border)
        .cursor_pointer()
        .text_color(color)
        .hover(move |style| style.bg(hover))
        .active(move |style| style.bg(pressed))
        .on_click(on_click)
        .child(label.to_string());
    if !hint.is_empty() {
        button = button
            .tooltip(tip(&format!("{label}   {hint}")))
            .tooltip_show_delay(Duration::from_millis(400));
    }
    button.into_any_element()
}

/// A project name as a small tag in front of a title.
pub(super) fn tag(project: &str, theme: &Theme) -> AnyElement {
    div()
        .w(COL_PROJECT)
        .flex_shrink_0()
        .px_1p5()
        .rounded_sm()
        .bg(theme.chip)
        .text_xs()
        .text_color(theme.muted)
        .truncate()
        .child(project.to_string())
        .into_any_element()
}

/// The heading over the project tags and the titles: both when every
/// project is listed, the title alone otherwise.
pub(super) fn title_heading(show_project: bool, color: Hsla) -> AnyElement {
    div()
        .flex_1()
        .min_w_0()
        .pl(px(4.))
        .flex()
        .flex_row()
        .children(show_project.then(|| cell("PROJECT", COL_PROJECT, color)))
        .child(
            div()
                .min_w_0()
                .px_1()
                .truncate()
                .text_color(color)
                .child("TITLE"),
        )
        .into_any_element()
}

/// A row of the detail panes: a label and what it says.
pub(super) fn meta_row(label: &str, value: String, color: Hsla, theme: &Theme) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .items_start()
        .gap_2()
        .child(
            div()
                .w(px(72.))
                .flex_shrink_0()
                .text_xs()
                .line_height(relative(1.6))
                .text_color(theme.faint)
                .child(label.to_string()),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_color(color)
                .whitespace_normal()
                .child(value),
        )
        .into_any_element()
}

/// The small faint heading of a section of the detail pane.
pub(super) fn section_label(text: &str, theme: &Theme) -> AnyElement {
    div()
        .text_xs()
        .text_color(theme.faint)
        .child(text.to_string())
        .into_any_element()
}

/// The priorities as four chips: the one set is lit. Clickable when there is
/// something to change. `labelled` puts the word "priority" in front of them.
#[allow(clippy::too_many_arguments)]
pub(super) fn priority_chips(
    subject: i64,
    priority: crate::model::Priority,
    editable: bool,
    labelled: bool,
    theme: &Theme,
    cx: &mut Context<TaskApp>,
    set: fn(&mut TaskApp, i64, crate::model::Priority, &mut Context<TaskApp>),
) -> AnyElement {
    use crate::model::Priority;
    let chips: Vec<AnyElement> = [
        Priority::Low,
        Priority::Normal,
        Priority::High,
        Priority::Urgent,
    ]
    .into_iter()
    .map(|level| {
        let current = level == priority;
        let hover = theme.hover;
        // The one set is lit in its own color; the others wait in the background.
        let (edge, ink, background) = if current {
            (
                theme.priority(level).unwrap_or(theme.muted),
                theme.text,
                theme.selected,
            )
        } else {
            (theme.border, theme.muted, theme.chip)
        };
        let mut chip = div()
            .id(ElementId::Name(
                format!("priority-{subject}-{}", level.as_str()).into(),
            ))
            .px_2()
            .py_0p5()
            .rounded_md()
            .border_1()
            .border_color(edge)
            .bg(background)
            .text_xs()
            .text_color(ink)
            .flex()
            .flex_row()
            .items_center()
            .child(level.as_str().to_string());
        if editable {
            chip = chip
                .cursor_pointer()
                .hover(move |style| style.bg(hover))
                .on_click(
                    cx.listener(move |this, _: &ClickEvent, _, cx| set(this, subject, level, cx)),
                );
        } else {
            chip = chip.opacity(0.6);
        }
        chip.into_any_element()
    })
    .collect();
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .children(labelled.then(|| {
            div()
                .w(px(72.))
                .flex_shrink_0()
                .text_xs()
                .text_color(theme.faint)
                .child("priority")
        }))
        .children(chips)
        .into_any_element()
}

/// A history, oldest first: when, who, and what changed.
pub(super) fn render_history<'a>(
    entries: impl ExactSizeIterator<Item = Entry<'a>>,
    theme: &Theme,
) -> AnyElement {
    let entries: Vec<Entry<'a>> = entries.collect();
    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(section_label("HISTORY", theme))
        .children(entries.iter().map(|entry| {
            let (color, body): (Hsla, Option<&str>) = match entry.kind {
                crate::model::EventKind::Note => (theme.accent, entry.body),
                crate::model::EventKind::Created => (theme.green, None),
                crate::model::EventKind::Deleted | crate::model::EventKind::Restored => {
                    (theme.yellow, None)
                }
                crate::model::EventKind::Updated => (theme.muted, None),
            };
            let border_color = theme.border;
            div()
                .flex()
                .flex_row()
                .items_start()
                .gap_2()
                .child(
                    div()
                        .w(px(84.))
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(theme.faint)
                        .child(fmt::local_time(entry.at)),
                )
                .child(
                    div()
                        .w(px(84.))
                        .flex_shrink_0()
                        .truncate()
                        .text_xs()
                        .text_color(theme.accent)
                        .child(entry.actor.to_string()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(color)
                        .whitespace_normal()
                        .child(fmt::describe_entry(entry))
                        .when_some(body, |this, body| {
                            this.child(
                                div()
                                    .mt_1()
                                    .pl_2()
                                    .border_l_1()
                                    .border_color(border_color)
                                    .text_color(theme.text)
                                    .whitespace_normal()
                                    .child(body.to_string()),
                            )
                        }),
                )
        }))
        .into_any_element()
}

/// A tooltip: a line of text, in the window's colors.
struct Tip(SharedString);

impl Render for Tip {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_2()
            .py_1()
            .rounded_md()
            .bg(rgb(0x1f2630))
            .border_1()
            .border_color(rgb(0x30363d))
            .text_xs()
            .text_color(rgb(0xe6edf3))
            .child(self.0.clone())
    }
}

/// What a `tooltip` takes: the view to show once the pointer rests.
pub(super) fn tip(text: &str) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let text: SharedString = text.to_string().into();
    move |_, cx| cx.new(|_| Tip(text.clone())).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_extent_of_a_menu_is_what_its_rows_take() {
        // The padding, a title, a line, the moves, a line, a caption and the
        // priority: each with the menu's gap after it.
        let job = menu_extent(MenuRows {
            moves: 2,
            priority: true,
            targets: None,
        });
        assert_eq!(
            job,
            px(16. + 28. + 2. + 1. + 2. + 60. + 1. + 2. + 20. + 2. + 28. + 2.)
        );
        // A task's adds a line, a caption and one line to say there is
        // nowhere to move it to; five moves take three rows more than two.
        let task = menu_extent(MenuRows {
            moves: 5,
            priority: true,
            targets: Some(0),
        });
        assert_eq!(task, job + px(30. * 3.) + px(1. + 2. + 20. + 2. + 28. + 2.));
        // Many projects to move to never take more than the list scrolls in.
        let many = menu_extent(MenuRows {
            moves: 5,
            priority: true,
            targets: Some(30),
        });
        assert_eq!(many, job + px(30. * 3.) + px(1. + 2. + 20. + 2. + 150.));
        // And it fits in the least window there is, with room to open under a row.
        assert!(
            many < px(620.) - 2. * super::super::frame::MARGIN,
            "{many:?}"
        );
    }
}
