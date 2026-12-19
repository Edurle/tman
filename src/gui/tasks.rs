//! The tasks page: the list of tasks, and the detail pane of the one selected.

use std::ops::Range;

use gpui::{
    AnyElement, ClickEvent, Context, ElementId, FontWeight, Hsla, InteractiveElement as _,
    MouseButton, MouseDownEvent, Pixels, Styled as _, div, prelude::*, px, relative, uniform_list,
};

use super::{Detail, ROW_HEIGHT, Row, Scope, Subject, TaskApp, move_targets};
use crate::format as fmt;
use crate::gui::render::{
    COL_ID, COL_MARK, COL_PRIORITY, button, cell, detail_width, meta_row, priority_chips,
    render_history, tag, title_heading,
};
use crate::gui::theme::Theme;
use crate::model::{self, HistoryEntry as _, Priority, Status, Task};
use crate::store::TaskPatch;

const COL_WHO: Pixels = px(96.);
const COL_DUE: Pixels = px(84.);
const COL_UPDATED: Pixels = px(78.);

/// Horizontal indent per nesting level.
const INDENT: f32 = 16.;

/// A change of status offered on a task: where it leads, the word on its
/// button, and the key that does the same.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TaskMove {
    pub target: Status,
    pub label: &'static str,
    pub key: &'static str,
    id: &'static str,
}

const START: TaskMove = TaskMove {
    target: Status::Doing,
    label: "Start",
    key: "s",
    id: "start",
};
const DONE: TaskMove = TaskMove {
    target: Status::Done,
    label: "Done",
    key: "space",
    id: "done",
};
const BLOCK: TaskMove = TaskMove {
    target: Status::Blocked,
    label: "Block",
    key: "b",
    id: "block",
};
const BREAK: TaskMove = TaskMove {
    target: Status::Break,
    label: "Break",
    key: "i",
    id: "break",
};
const CANCEL: TaskMove = TaskMove {
    target: Status::Cancelled,
    label: "Cancel",
    key: "x",
    id: "cancel",
};
const REOPEN: TaskMove = TaskMove {
    target: Status::Todo,
    label: "Reopen",
    key: "u",
    id: "reopen",
};

/// What can be done to a task from where it stands. An open one can start,
/// unless it has, be marked done, blocked or broken — unless it is — and
/// cancelled; a closed one can be reopened.
pub(crate) fn task_moves(status: Status) -> Vec<TaskMove> {
    let mut moves = Vec::new();
    if status.is_open() {
        if status != Status::Doing {
            moves.push(START);
        }
        moves.push(DONE);
        if status != Status::Blocked {
            moves.push(BLOCK);
        }
        if status != Status::Break {
            moves.push(BREAK);
        }
        moves.push(CANCEL);
    } else {
        moves.push(REOPEN);
    }
    moves
}

impl TaskMove {
    /// The color of its button: the status it leads to, save the grey of cancelling.
    pub(crate) fn color(self, theme: &Theme) -> Hsla {
        match self.target {
            Status::Cancelled => theme.muted,
            other => theme.status(other),
        }
    }

    /// Does it, and closes the menu it may have been picked from.
    pub(crate) fn act(self, this: &mut TaskApp, id: i64, cx: &mut Context<TaskApp>) {
        this.menu = None;
        this.set_status(id, self.target, cx);
    }
}

impl TaskApp {
    /// The list: a header row, then the tasks of the filter, subtasks nested.
    pub(super) fn render_task_list(&self, compact: bool, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let count = self.rows.len();
        let body = if count == 0 {
            div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_1()
                .text_color(theme.faint)
                .child("No tasks here.")
                .child(div().text_xs().child("Create one with:  tman add \"...\""))
                .into_any_element()
        } else {
            div()
                .flex_1()
                .min_h_0()
                .child(
                    uniform_list(
                        "task-list",
                        count,
                        cx.processor(move |this, range: Range<usize>, _window, cx| {
                            this.render_task_rows(range, compact, cx)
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
            .child(self.render_task_list_header(compact))
            .child(body)
            .into_any_element()
    }

    fn render_task_list_header(&self, compact: bool) -> AnyElement {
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
            .child(title_heading(self.scope == Scope::All, theme.faint))
            .when(!compact, |this| {
                this.child(cell("WHO", COL_WHO, theme.faint))
            })
            .when(!compact, |this| {
                this.child(cell("DUE", COL_DUE, theme.faint))
            })
            .child(cell("UPDATED", COL_UPDATED, theme.faint))
            .into_any_element()
    }

    fn render_task_rows(
        &self,
        range: Range<usize>,
        compact: bool,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let show_project = self.scope == Scope::All;
        range
            .filter_map(|i| self.rows.get(i))
            .map(|row| self.render_task_row(*row, show_project, compact, cx))
            .collect()
    }

    fn render_task_row(
        &self,
        row: Row,
        show_project: bool,
        compact: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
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
            // A right-click picks the row and opens the list of what can be done to it.
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    this.select(id, cx);
                    this.open_menu(Subject::Task(id), event.position, window, cx);
                }),
            )
            .child(cell(id.to_string(), COL_ID, theme.faint))
            .child(cell(task.status.symbol(), COL_MARK, mark_color))
            .child(cell(
                fmt::priority_letter(task.priority),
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
                    // Which project a task is in only matters when several are listed.
                    .when(show_project, |this| this.child(tag(&task.project, &theme)))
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
            .when(!compact, |this| {
                this.child(cell(
                    task.assignee.clone().unwrap_or_default(),
                    COL_WHO,
                    theme.muted,
                ))
            })
            .when(!compact, |this| {
                this.child(cell(due_text, COL_DUE, due_color))
            })
            .child(cell(
                fmt::relative_time(task.updated_at, now),
                COL_UPDATED,
                theme.muted,
            ))
            .into_any_element()
    }

    /// The detail pane of the selected task; a word to pick one without.
    pub(super) fn render_task_detail(&self, compact: bool, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let Some(detail) = self.detail.as_ref() else {
            return empty_pane("Select a task", detail_width(compact), &theme);
        };
        let task = &detail.task;
        let now = model::now();

        let mut meta = Vec::new();
        meta.push(meta_row(
            "status",
            task.status.as_str().to_string(),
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
            .w(detail_width(compact))
            .flex_shrink_0()
            .h_full()
            .flex()
            .flex_col()
            .bg(theme.panel)
            .border_l_1()
            .border_color(theme.border)
            .child(self.render_task_header(detail, cx))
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
                        this.child(render_history(
                            detail.events.iter().map(|event| event.entry()),
                            &theme,
                        ))
                    }),
            )
            .into_any_element()
    }

    /// The top of the detail pane: which task, what can be done to it, and
    /// its priority.
    fn render_task_header(&self, detail: &Detail, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let task = &detail.task;
        let id = task.id;
        let status = task.status;

        let buttons = task_moves(status)
            .into_iter()
            .map(|a_move| {
                button(
                    a_move.id,
                    a_move.label,
                    a_move.color(&theme),
                    &theme,
                    a_move.key,
                    cx.listener(move |this, _: &ClickEvent, _, cx| a_move.act(this, id, cx)),
                )
            })
            .collect::<Vec<_>>();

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
            .child(priority_chips(
                task.id,
                task.priority,
                true,
                true,
                &theme,
                cx,
                |this, id, priority, cx| this.set_task_priority(id, priority, cx),
            ))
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
                        "",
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
            .child(button(
                "cancel-move",
                "Cancel",
                theme.muted,
                &theme,
                "",
                cancel,
            ))
            .into_any_element()
    }

    pub(crate) fn set_task_priority(
        &mut self,
        id: i64,
        priority: Priority,
        cx: &mut Context<Self>,
    ) {
        self.patch_task(
            id,
            TaskPatch {
                priority: Some(priority),
                ..TaskPatch::default()
            },
            cx,
        );
    }

    /// The same, picked from the menu: that closes.
    pub(crate) fn pick_task_priority(
        &mut self,
        id: i64,
        priority: Priority,
        cx: &mut Context<Self>,
    ) {
        self.menu = None;
        self.set_task_priority(id, priority, cx);
    }

    /// One step up or down the priority scale, as far as it goes. The step
    /// is taken from what the database holds as the change is written, so
    /// presses in quick succession each add one.
    pub(crate) fn nudge_task_priority(&mut self, id: i64, direction: i64, cx: &mut Context<Self>) {
        let actor = self.actor.clone();
        self.write(cx, move |store| {
            let task = store
                .get(id)?
                .ok_or_else(|| anyhow::anyhow!("task #{id} is gone"))?;
            let next = Priority::from_level((task.priority.level() + direction).clamp(0, 3));
            if next != task.priority {
                store.update(
                    id,
                    &TaskPatch {
                        priority: Some(next),
                        ..TaskPatch::default()
                    },
                    &actor,
                )?;
            }
            Ok(())
        });
    }
}

/// A pane with nothing selected: `text` says how to change that.
pub(super) fn empty_pane(text: &str, width: Pixels, theme: &Theme) -> AnyElement {
    div()
        .w(width)
        .flex_shrink_0()
        .h_full()
        .flex()
        .items_center()
        .justify_center()
        .text_color(theme.faint)
        .bg(theme.panel)
        .border_l_1()
        .border_color(theme.border)
        .child(text.to_string())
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
