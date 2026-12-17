//! Rendering of the viewer: toolbar, sidebar, task list, detail pane and status bar.

use std::ops::Range;

use gpui::{
    AnyElement, App, ClickEvent, Context, ElementId, FontWeight, Hsla, IntoElement, KeyBinding,
    Pixels, Render, Window, actions, div, prelude::*, px, relative, uniform_list,
};

use super::{Detail, Filter, Row, Scope, TaskApp, move_targets};
use crate::format as fmt;
use crate::gui::theme::Theme;
use crate::model::{self, Event, EventKind, ProjectSummary, Status, Task};

actions!(
    task_app,
    [
        SelectNext,
        SelectPrev,
        ToggleDone,
        Start,
        Block,
        MarkBreak,
        Reopen,
        Cancel,
        Refresh,
        FilterOpen,
        FilterBlocked,
        FilterDoing,
        FilterBreak,
        FilterAll,
        ClearSelection,
        Quit,
    ]
);

/// Key bindings, all scoped to the root view's "TaskApp" key context.
pub(crate) fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("down", SelectNext, Some("TaskApp")),
        KeyBinding::new("ctrl-n", SelectNext, Some("TaskApp")),
        KeyBinding::new("up", SelectPrev, Some("TaskApp")),
        KeyBinding::new("ctrl-p", SelectPrev, Some("TaskApp")),
        KeyBinding::new("space", ToggleDone, Some("TaskApp")),
        KeyBinding::new("s", Start, Some("TaskApp")),
        KeyBinding::new("b", Block, Some("TaskApp")),
        KeyBinding::new("i", MarkBreak, Some("TaskApp")),
        KeyBinding::new("u", Reopen, Some("TaskApp")),
        KeyBinding::new("x", Cancel, Some("TaskApp")),
        KeyBinding::new("r", Refresh, Some("TaskApp")),
        KeyBinding::new("1", FilterOpen, Some("TaskApp")),
        KeyBinding::new("2", FilterBlocked, Some("TaskApp")),
        KeyBinding::new("3", FilterDoing, Some("TaskApp")),
        KeyBinding::new("4", FilterBreak, Some("TaskApp")),
        KeyBinding::new("5", FilterAll, Some("TaskApp")),
        KeyBinding::new("escape", ClearSelection, Some("TaskApp")),
        KeyBinding::new("ctrl-q", Quit, Some("TaskApp")),
    ]);
}

// Column widths shared by the header and the rows.
const COL_ID: Pixels = px(44.);
const COL_MARK: Pixels = px(36.);
const COL_PRIORITY: Pixels = px(22.);
const COL_WHO: Pixels = px(96.);
const COL_DUE: Pixels = px(84.);
const COL_UPDATED: Pixels = px(78.);
const ROW_HEIGHT: Pixels = px(30.);

/// Horizontal indent per nesting level.
const INDENT: f32 = 16.;

const KEY_HINTS: &str = "↑↓ select   space done/undo   s start   b block   i break   u reopen   \
                         x cancel   1-5 filters   esc clear   r refresh   ctrl-q quit";

impl Render for TaskApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme.clone();
        div()
            .key_context("TaskApp")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.move_selection(1, cx)))
            .on_action(cx.listener(|this, _: &SelectPrev, _, cx| this.move_selection(-1, cx)))
            .on_action(cx.listener(|this, _: &ToggleDone, _, cx| {
                this.with_selected(cx, TaskApp::toggle_done)
            }))
            .on_action(cx.listener(|this, _: &Start, _, cx| {
                this.with_selected(cx, |this, id, cx| this.set_status(id, Status::Doing, cx))
            }))
            .on_action(cx.listener(|this, _: &Block, _, cx| {
                this.with_selected(cx, |this, id, cx| this.set_status(id, Status::Blocked, cx))
            }))
            .on_action(cx.listener(|this, _: &MarkBreak, _, cx| {
                this.with_selected(cx, |this, id, cx| this.set_status(id, Status::Break, cx))
            }))
            .on_action(cx.listener(|this, _: &Reopen, _, cx| {
                this.with_selected(cx, |this, id, cx| this.set_status(id, Status::Todo, cx))
            }))
            .on_action(cx.listener(|this, _: &Cancel, _, cx| {
                this.with_selected(cx, |this, id, cx| {
                    this.set_status(id, Status::Cancelled, cx)
                })
            }))
            .on_action(cx.listener(|this, _: &Refresh, _, cx| {
                this.refresh(cx);
                this.scan_for_breaks(cx);
            }))
            .on_action(cx.listener(|this, _: &FilterOpen, _, cx| this.set_filter(Filter::Open, cx)))
            .on_action(
                cx.listener(|this, _: &FilterBlocked, _, cx| this.set_filter(Filter::Blocked, cx)),
            )
            .on_action(
                cx.listener(|this, _: &FilterDoing, _, cx| this.set_filter(Filter::Doing, cx)),
            )
            .on_action(
                cx.listener(|this, _: &FilterBreak, _, cx| this.set_filter(Filter::Break, cx)),
            )
            .on_action(cx.listener(|this, _: &FilterAll, _, cx| this.set_filter(Filter::All, cx)))
            .on_action(cx.listener(|this, _: &ClearSelection, _, cx| {
                this.selected = None;
                this.detail = None;
                this.moving = false;
                cx.notify();
            }))
            .on_action(cx.listener(|_, _: &Quit, _, cx| cx.quit()))
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.bg)
            .text_sm()
            .text_color(theme.text)
            .child(self.render_toolbar(cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_row()
                    .child(self.render_sidebar(cx))
                    .child(self.render_list(cx))
                    .child(self.render_detail(cx)),
            )
            .child(self.render_statusbar())
    }
}

impl TaskApp {
    fn render_toolbar(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let status = self.status_label();
        div()
            .h(px(44.))
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .px_3()
            .bg(theme.panel)
            .border_b_1()
            .border_color(theme.border)
            .child(div().mr_2().font_weight(FontWeight::BOLD).child("tman"))
            .children(
                Filter::ALL
                    .into_iter()
                    .map(|filter| self.render_chip(filter, cx)),
            )
            .child(div().flex_1())
            .child(div().text_xs().text_color(theme.faint).child(status))
            .into_any_element()
    }

    /// The "updated 3s ago" label at the right of the toolbar, and when the
    /// last look for interrupted work was.
    fn status_label(&self) -> String {
        if self.busy {
            return "saving…".to_string();
        }
        let updated = match self.refreshed_at {
            Some(at) => format!("updated {}", fmt::relative_time(at, model::now())),
            None => "loading…".to_string(),
        };
        if self.scanning {
            return format!("{updated} · scanning…");
        }
        match self.scanned_at {
            Some(at) => format!(
                "{updated} · scanned {}",
                fmt::relative_time(at, model::now())
            ),
            None => updated,
        }
    }

    fn render_chip(&self, filter: Filter, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let active = self.filter == filter;
        let count = self
            .tasks
            .iter()
            .filter(|task| filter.matches(task.status))
            .count();
        div()
            .id(ElementId::Name(format!("filter-{}", filter.label()).into()))
            .px_2()
            .py_0p5()
            .rounded_md()
            .cursor_pointer()
            .bg(if active {
                theme.chip_active
            } else {
                theme.chip
            })
            .text_color(if active { theme.accent } else { theme.muted })
            .hover(move |style| style.bg(theme.hover))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.set_filter(filter, cx)))
            .child(format!("{} {count}", filter.label()))
            .into_any_element()
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let total = |of: fn(&ProjectSummary) -> i64| self.projects.iter().map(of).sum::<i64>();
        div()
            .w(px(250.))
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
                cx,
            ))
            .children(self.projects.iter().map(|project| {
                self.render_scope_row(
                    Some(project.project.clone()),
                    &project.project,
                    project.open,
                    project.blocked,
                    project.broken,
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
            .h(ROW_HEIGHT)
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
            .when(blocked > 0, |this| {
                this.child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(theme.yellow)
                        .child(format!("!{blocked}")),
                )
            })
            .when(broken > 0, |this| {
                this.child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(theme.orange)
                        .child(format!("~{broken}")),
                )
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

    fn render_list(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let count = self.rows.len();
        let body = if count == 0 {
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_color(theme.faint)
                .child("No tasks here. Create one with: tman add \"...\"")
                .into_any_element()
        } else {
            div()
                .flex_1()
                .min_h_0()
                .child(
                    uniform_list(
                        "task-list",
                        count,
                        cx.processor(|this, range: Range<usize>, _window, cx| {
                            this.render_rows(range, cx)
                        }),
                    )
                    .size_full()
                    .track_scroll(&self.list_scroll),
                )
                .into_any_element()
        };
        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .bg(theme.bg)
            .child(self.render_list_header())
            .child(body)
            .into_any_element()
    }

    fn render_list_header(&self) -> AnyElement {
        let theme = self.theme.clone();
        div()
            .h(px(28.))
            .flex_shrink_0()
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .pr_2()
            .bg(theme.panel)
            .border_b_1()
            .border_color(theme.border)
            .text_xs()
            .text_color(theme.faint)
            .child(cell("#", COL_ID, theme.faint))
            .child(cell("", COL_MARK, theme.faint))
            .child(cell("P", COL_PRIORITY, theme.faint))
            .child(div().flex_1().min_w_0().px_1().truncate().child("TITLE"))
            .child(cell("WHO", COL_WHO, theme.faint))
            .child(cell("DUE", COL_DUE, theme.faint))
            .child(cell("UPDATED", COL_UPDATED, theme.faint))
            .into_any_element()
    }

    fn render_rows(&self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        range
            .filter_map(|i| self.rows.get(i))
            .map(|row| self.render_row(*row, cx))
            .collect()
    }

    fn render_row(&self, row: Row, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let task = &self.tasks[row.task];
        let id = task.id;
        let selected = self.selected == Some(id);
        let closed = !task.status.is_open();
        let now = model::now();
        let (due_text, due_color) = match task.due_at {
            Some(due) => (
                fmt::due_phrase(due, now),
                if due < now { theme.error } else { theme.muted },
            ),
            None => (String::new(), theme.muted),
        };
        let (text_color, mark_color) = (theme.text, theme.status(task.status));
        let priority_color = theme.priority(task.priority).unwrap_or(theme.faint);
        let (selected_bg, hover_bg, border_color) = (
            if selected { theme.selected } else { theme.bg },
            if selected {
                theme.selected
            } else {
                theme.hover
            },
            if selected { theme.accent } else { theme.bg },
        );
        let title_color = if closed { theme.muted } else { text_color };
        // How long the work has been quiet, once a scan has looked at the task.
        let idle = match (task.status, self.idle(task)) {
            (Status::Break, Some(secs)) => Some((secs, theme.orange)),
            (Status::Doing, Some(secs)) => Some((
                secs,
                if secs >= self.after {
                    theme.yellow
                } else {
                    theme.faint
                },
            )),
            _ => None,
        };
        div()
            .id(ElementId::NamedInteger("task".into(), id as u64))
            .h(ROW_HEIGHT)
            .w_full()
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .pl(px(row.depth as f32 * INDENT))
            .pr_2()
            // The left border is always there so selecting a row does not shift its content.
            .border_l_2()
            .border_color(border_color)
            .bg(selected_bg)
            .hover(move |style| style.bg(hover_bg))
            .cursor_pointer()
            .on_click(cx.listener(move |this, event: &ClickEvent, _window, cx| {
                this.select(id, cx);
                if event.click_count() >= 2 {
                    this.toggle_done(id, cx);
                }
            }))
            .child(cell(id.to_string(), COL_ID, theme.faint))
            .child(cell(task.status.symbol(), COL_MARK, mark_color))
            .child(cell(
                fmt::priority_label(task),
                COL_PRIORITY,
                priority_color,
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(title_color)
                            .when(closed, |this| this.line_through())
                            .child(task.title.clone()),
                    )
                    .children(fmt::progress_label(&task.children).map(|progress| {
                        div()
                            .text_xs()
                            .flex_shrink_0()
                            .text_color(theme.faint)
                            .child(format!("[{progress}]"))
                    }))
                    .children(idle.map(|(secs, color)| {
                        div()
                            .text_xs()
                            .flex_shrink_0()
                            .text_color(color)
                            .child(format!("idle {}", fmt::elapsed(secs)))
                    })),
            )
            .child(cell(
                task.assignee.clone().unwrap_or_default(),
                COL_WHO,
                theme.muted,
            ))
            .child(cell(due_text, COL_DUE, due_color))
            .child(cell(
                fmt::relative_time(task.updated_at, now),
                COL_UPDATED,
                theme.muted,
            ))
            .into_any_element()
    }

    fn render_detail(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let Some(detail) = self.detail.as_ref() else {
            return div()
                .w(px(440.))
                .flex_shrink_0()
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .text_color(theme.faint)
                .bg(theme.panel)
                .border_l_1()
                .border_color(theme.border)
                .child("Select a task")
                .into_any_element();
        };
        let task = &detail.task;
        let now = model::now();

        let mut meta = Vec::new();
        let priority = if task.priority == model::Priority::Normal {
            String::new()
        } else {
            format!(" · {}", task.priority.as_str())
        };
        meta.push(meta_row(
            "status",
            format!("{}{}", task.status.as_str(), priority),
            theme.status(task.status),
            &theme,
        ));
        let about = self
            .projects
            .iter()
            .find(|project| project.project == task.project)
            .map(|project| project.description.trim())
            .filter(|description| !description.is_empty());
        meta.push(meta_row(
            "project",
            match about {
                Some(about) => format!("{} · {about}", task.project),
                None => task.project.clone(),
            },
            theme.text,
            &theme,
        ));
        if let Some(parent) = task.parent_id {
            meta.push(meta_row("parent", format!("#{parent}"), theme.text, &theme));
        }
        match (task.workdir.clone(), self.watched_dirs(task)) {
            (Some(dir), _) => meta.push(meta_row("workdir", dir, theme.muted, &theme)),
            (None, watched) if !watched.is_empty() => meta.push(meta_row(
                "workdir",
                format!("{} (the project's)", watched.join(", ")),
                theme.muted,
                &theme,
            )),
            (None, _) if task.status == Status::Doing => meta.push(meta_row(
                "workdir",
                format!(
                    "not set, so an interruption cannot be detected: \
                     tman update #{} --workdir PATH, or tman project add-dir {} DIR",
                    task.id, task.project
                ),
                theme.faint,
                &theme,
            )),
            (None, _) => {}
        }
        if matches!(task.status, Status::Doing | Status::Break)
            && let Some(secs) = self.idle(task)
        {
            let color = match task.status {
                Status::Break => theme.orange,
                _ if secs >= self.after => theme.yellow,
                _ => theme.text,
            };
            meta.push(meta_row(
                "idle",
                format!("{} since anything last changed", fmt::elapsed(secs)),
                color,
                &theme,
            ));
        }
        meta.push(meta_row(
            "assignee",
            task.assignee.clone().unwrap_or_else(|| "—".to_string()),
            theme.text,
            &theme,
        ));
        if !task.tags.is_empty() {
            meta.push(meta_row("tags", task.tags.join(", "), theme.purple, &theme));
        }
        if let Some(due) = task.due_at {
            let color = if due < now { theme.error } else { theme.text };
            meta.push(meta_row(
                "due",
                format!("{} ({})", fmt::local_time(due), fmt::due_phrase(due, now)),
                color,
                &theme,
            ));
        }
        meta.push(meta_row(
            "created",
            format!(
                "{} by {}",
                fmt::local_time(task.created_at),
                task.created_by
            ),
            theme.muted,
            &theme,
        ));
        meta.push(meta_row(
            "updated",
            format!(
                "{} by {}",
                fmt::local_time(task.updated_at),
                task.updated_by
            ),
            theme.muted,
            &theme,
        ));

        div()
            .w(px(440.))
            .flex_shrink_0()
            .h_full()
            .flex()
            .flex_col()
            .bg(theme.panel)
            .border_l_1()
            .border_color(theme.border)
            .child(self.render_detail_header(detail, cx))
            .child(
                div()
                    .id("detail-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_4()
                    .py_3()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .children(meta)
                    .when(!task.description.trim().is_empty(), |this| {
                        this.child(
                            div()
                                .p_3()
                                .rounded_md()
                                .bg(theme.bg)
                                .border_1()
                                .border_color(theme.border)
                                .line_height(relative(1.5))
                                .whitespace_normal()
                                .child(task.description.trim().to_string()),
                        )
                    })
                    .when(!detail.children.is_empty(), |this| {
                        this.child(render_children(detail, &theme, cx))
                    })
                    .when(!detail.events.is_empty(), |this| {
                        this.child(render_history(&detail.events, &theme))
                    }),
            )
            .into_any_element()
    }

    fn render_detail_header(&self, detail: &Detail, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let task = &detail.task;
        let id = task.id;
        let status = task.status;

        let set = |status: Status| {
            cx.listener(move |this, _: &ClickEvent, _, cx| this.set_status(id, status, cx))
        };
        let mut buttons = Vec::new();
        if status.is_open() {
            if status != Status::Doing {
                buttons.push(button(
                    "start",
                    "Start",
                    theme.cyan,
                    &theme,
                    set(Status::Doing),
                ));
            }
            buttons.push(button(
                "done",
                "Done",
                theme.green,
                &theme,
                set(Status::Done),
            ));
            if status != Status::Blocked {
                buttons.push(button(
                    "block",
                    "Block",
                    theme.yellow,
                    &theme,
                    set(Status::Blocked),
                ));
            }
            if status != Status::Break {
                buttons.push(button(
                    "break",
                    "Break",
                    theme.orange,
                    &theme,
                    set(Status::Break),
                ));
            }
            buttons.push(button(
                "cancel",
                "Cancel",
                theme.muted,
                &theme,
                set(Status::Cancelled),
            ));
        } else {
            buttons.push(button(
                "reopen",
                "Reopen",
                theme.cyan,
                &theme,
                set(Status::Todo),
            ));
        }

        div()
            .flex_shrink_0()
            .p_4()
            .pb_3()
            .flex()
            .flex_col()
            .gap_3()
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_start()
                    .gap_2()
                    .child(div().text_color(theme.faint).child(format!("#{}", task.id)))
                    .child(
                        div()
                            .text_color(theme.status(status))
                            .child(status.symbol()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_base()
                            .font_weight(FontWeight::SEMIBOLD)
                            .line_height(relative(1.35))
                            .whitespace_normal()
                            .child(task.title.clone()),
                    ),
            )
            .child(if self.moving {
                self.render_move_row(task, cx)
            } else {
                let start_moving = cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.moving = true;
                    cx.notify();
                });
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap_2()
                    .children(buttons)
                    .child(button(
                        "move",
                        "Move to…",
                        theme.muted,
                        &theme,
                        start_moving,
                    ))
                    .into_any_element()
            })
            .into_any_element()
    }

    /// Shown in place of the buttons while choosing the project a task belongs to.
    fn render_move_row(&self, task: &Task, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let targets = move_targets(&self.projects, task);
        let none = targets.is_empty();
        let id = task.id;
        let cancel = cx.listener(|this, _: &ClickEvent, _, cx| {
            this.moving = false;
            cx.notify();
        });
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(div().text_xs().text_color(theme.faint).child("Move to"))
            .children(targets.into_iter().map(|project| {
                let (target, hover) = (project.to_string(), theme.hover);
                div()
                    .id(ElementId::Name(format!("move-to-{project}").into()))
                    .px_2()
                    .py_0p5()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.border)
                    .cursor_pointer()
                    .text_color(theme.text)
                    .hover(move |style| style.bg(hover))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.move_task(id, &target, cx)
                    }))
                    .child(project.to_string())
            }))
            .when(none, |this| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(theme.faint)
                        .child("No other project yet: tman project add NAME"),
                )
            })
            .child(button("cancel-move", "Cancel", theme.muted, &theme, cancel))
            .into_any_element()
    }

    fn render_statusbar(&self) -> AnyElement {
        let theme = self.theme.clone();
        div()
            .h(px(26.))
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
            .child(KEY_HINTS)
            .children(self.error.as_ref().map(|error| {
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(theme.error)
                    .child(error.clone())
            }))
            .into_any_element()
    }
}

/// A fixed-width single-line table cell.
fn cell(text: impl Into<String>, width: Pixels, color: Hsla) -> AnyElement {
    div()
        .w(width)
        .flex_shrink_0()
        .px_1()
        .truncate()
        .text_color(color)
        .child(text.into())
        .into_any_element()
}

fn button(
    id: &'static str,
    label: &str,
    color: Hsla,
    theme: &Theme,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    let (hover, pressed) = (theme.hover, theme.selected);
    div()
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
        .child(label.to_string())
        .into_any_element()
}

fn meta_row(label: &str, value: String, color: Hsla, theme: &Theme) -> AnyElement {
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

fn render_children(detail: &Detail, theme: &Theme, cx: &mut Context<TaskApp>) -> AnyElement {
    let done = detail
        .children
        .iter()
        .filter(|child| !child.status.is_open())
        .count();
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .text_xs()
                .text_color(theme.faint)
                .child(format!("SUBTASKS {done}/{} done", detail.children.len())),
        )
        .children(detail.children.iter().map(|child| {
            let id = child.id;
            let color = theme.status(child.status);
            let hover = theme.hover;
            let text_color = if child.status.is_open() {
                theme.text
            } else {
                theme.muted
            };
            let closed = !child.status.is_open();
            div()
                .id(ElementId::NamedInteger("child".into(), id as u64))
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .px_2()
                .py_0p5()
                .rounded_md()
                .cursor_pointer()
                .hover(move |style| style.bg(hover))
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.select(id, cx)))
                .child(
                    div()
                        .w(px(28.))
                        .flex_shrink_0()
                        .text_color(color)
                        .child(child.status.symbol()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(text_color)
                        .when(closed, |this| this.line_through())
                        .child(child.title.clone()),
                )
                .into_any_element()
        }))
        .into_any_element()
}

fn render_history(events: &[Event], theme: &Theme) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(div().text_xs().text_color(theme.faint).child("HISTORY"))
        .children(events.iter().map(|event| {
            let (color, body) = match event.kind {
                EventKind::Note => (theme.accent, event.body.clone()),
                EventKind::Created => (theme.green, None),
                EventKind::Deleted | EventKind::Restored => (theme.yellow, None),
                EventKind::Updated => (theme.muted, None),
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
                        .child(fmt::local_time(event.at)),
                )
                .child(
                    div()
                        .w(px(84.))
                        .flex_shrink_0()
                        .truncate()
                        .text_xs()
                        .text_color(theme.accent)
                        .child(event.actor.clone()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(color)
                        .whitespace_normal()
                        .child(fmt::describe_event(event))
                        .when_some(body, |this, body| {
                            this.child(
                                div()
                                    .mt_1()
                                    .pl_2()
                                    .border_l_1()
                                    .border_color(border_color)
                                    .text_color(theme.text)
                                    .whitespace_normal()
                                    .child(body),
                            )
                        }),
                )
                .into_any_element()
        }))
        .into_any_element()
}
