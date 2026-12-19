//! The jobs page: what is queued, running, paused and lately ended, and what
//! can be done to a job from the window — pause it, resume it, cancel it, and
//! change its priority, which is its place in the queue.

use std::ops::Range;

use gpui::{
    AnyElement, ClickEvent, ClipboardItem, Context, Div, ElementId, FontWeight, Hsla,
    InteractiveElement as _, MouseButton, MouseDownEvent, Pixels, ScrollStrategy, Styled as _, div,
    point, prelude::*, px, relative, uniform_list,
};

use super::{Move, NoticeKind, ROW_HEIGHT, Scope, Subject, TaskApp, stepped_in};
use crate::format as fmt;
use crate::gui::render::{
    COL_ID, COL_MARK, COL_PRIORITY, button, cell, detail_width, meta_row, priority_chips,
    render_history, section_label, tag, title_heading,
};
use crate::gui::tasks::empty_pane;
use crate::gui::theme::Theme;
use crate::jobs::{Job, JobEvent, JobPatch, JobStatus};
use crate::model::{HistoryEntry as _, Priority};
use crate::store::Store;

const COL_PROGRESS: Pixels = px(150.);
/// The same narrow, where the titles need the room.
const COL_PROGRESS_NARROW: Pixels = px(116.);

fn progress_width(compact: bool) -> Pixels {
    if compact {
        COL_PROGRESS_NARROW
    } else {
        COL_PROGRESS
    }
}
const COL_TIME: Pixels = px(84.);
/// How tall the box showing a job's output is.
const OUTPUT_HEIGHT: Pixels = px(260.);

/// What can be done to a job from where it stands: pause it, resume it or
/// cancel it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JobMove {
    Pause,
    Resume,
    Cancel,
}

impl JobMove {
    pub(crate) fn label(self) -> &'static str {
        match self {
            JobMove::Pause => "Pause",
            JobMove::Resume => "Resume",
            JobMove::Cancel => "Cancel",
        }
    }

    /// The key that does the same.
    pub(crate) fn key(self) -> &'static str {
        match self {
            JobMove::Pause | JobMove::Resume => "space",
            JobMove::Cancel => "x",
        }
    }

    pub(crate) fn color(self, theme: &Theme) -> Hsla {
        match self {
            JobMove::Pause => theme.yellow,
            JobMove::Resume => theme.cyan,
            JobMove::Cancel => theme.muted,
        }
    }

    /// Does it, and closes the menu it may have been picked from.
    pub(crate) fn act(self, this: &mut TaskApp, id: i64, cx: &mut Context<TaskApp>) {
        this.menu = None;
        match self {
            JobMove::Pause => this.pause_job(id, cx),
            JobMove::Resume => this.resume_job(id, cx),
            JobMove::Cancel => this.cancel_job(id, cx),
        }
    }
}

/// What the buttons of the pane, and the menu, offer: a paused job resumes, a
/// queued or running one pauses, and either can be cancelled. A job that
/// ended has nothing left to do.
pub(crate) fn job_moves(status: JobStatus) -> Vec<JobMove> {
    match status {
        JobStatus::Paused => vec![JobMove::Resume, JobMove::Cancel],
        JobStatus::Queued | JobStatus::Running => vec![JobMove::Pause, JobMove::Cancel],
        JobStatus::Succeeded | JobStatus::Failed | JobStatus::Cancelled => Vec::new(),
    }
}

/// Whether a job's priority can be changed: only what waits for a slot, in
/// the queue or paused, has a place in the queue to move in.
pub(crate) fn priority_editable(status: JobStatus) -> bool {
    matches!(status, JobStatus::Queued | JobStatus::Paused)
}

/// Which jobs the list shows. In the order of the chips, and so of the number keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JobFilter {
    Active,
    Queued,
    Running,
    Paused,
    Finished,
    All,
}

impl JobFilter {
    pub(crate) const ALL: [JobFilter; 6] = [
        JobFilter::Active,
        JobFilter::Queued,
        JobFilter::Running,
        JobFilter::Paused,
        JobFilter::Finished,
        JobFilter::All,
    ];

    pub(crate) fn label(self) -> &'static str {
        match self {
            JobFilter::Active => "Active",
            JobFilter::Queued => "Queued",
            JobFilter::Running => "Running",
            JobFilter::Paused => "Paused",
            JobFilter::Finished => "Finished",
            JobFilter::All => "All",
        }
    }

    pub(super) fn matches(self, status: JobStatus) -> bool {
        match self {
            JobFilter::Active => status.is_active(),
            JobFilter::Queued => status == JobStatus::Queued,
            JobFilter::Running => status == JobStatus::Running,
            JobFilter::Paused => status == JobStatus::Paused,
            JobFilter::Finished => status.is_finished(),
            JobFilter::All => true,
        }
    }
}

/// Everything shown about the selected job.
pub(crate) struct JobDetail {
    pub job: Job,
    /// Oldest first.
    pub events: Vec<JobEvent>,
    /// The end of what the command printed, both streams together.
    pub output: String,
}

impl TaskApp {
    pub(super) fn rebuild_job_rows(&mut self) {
        self.job_rows = (0..self.jobs.len())
            .filter(|&i| self.job_filter.matches(self.jobs[i].status))
            .collect();
    }

    pub(crate) fn set_job_filter(&mut self, filter: JobFilter, cx: &mut Context<Self>) {
        if self.job_filter != filter {
            self.job_filter = filter;
            self.rebuild_job_rows();
            cx.notify();
        }
    }

    pub(crate) fn select_job(&mut self, id: i64, cx: &mut Context<Self>) {
        self.job_selected = Some(id);
        // Scroll only when the row is out of view, so stepping through the list does not jump.
        if let Some(ix) = self.job_rows.iter().position(|&i| self.jobs[i].id == id) {
            self.job_scroll.scroll_to_item(ix, ScrollStrategy::Nearest);
        }
        self.refresh(cx);
    }

    pub(crate) fn with_job_selected(
        &mut self,
        cx: &mut Context<Self>,
        action: impl FnOnce(&mut Self, i64, &mut Context<Self>),
    ) {
        if let Some(id) = self.job_selected {
            action(self, id, cx);
        }
    }

    pub(crate) fn move_job_selection_by(&mut self, movement: Move, cx: &mut Context<Self>) {
        let ids: Vec<i64> = self.job_rows.iter().map(|&i| self.jobs[i].id).collect();
        let target = match movement {
            Move::Step(step) => stepped_in(&ids, self.job_selected, step),
            Move::First => ids.first().copied(),
            Move::Last => ids.last().copied(),
            Move::Page(direction) => stepped_in(
                &ids,
                self.job_selected,
                direction * super::rows_per_page(&self.job_scroll),
            ),
        };
        if let Some(id) = target {
            self.select_job(id, cx);
        }
    }

    /// The job with this id as the window last read it.
    pub(crate) fn job(&self, id: i64) -> Option<&Job> {
        self.jobs
            .iter()
            .find(|job| job.id == id)
            .or_else(|| self.job_detail.as_ref().map(|detail| &detail.job))
            .filter(|job| job.id == id)
    }

    /// Pause and resume are one key: whichever of the two the job is not doing.
    pub(crate) fn toggle_pause(&mut self, cx: &mut Context<Self>) {
        match self
            .job_selected
            .and_then(|id| self.job(id))
            .map(|job| job.status)
        {
            Some(JobStatus::Paused) => self.with_job_selected(cx, Self::resume_job),
            Some(status) if status.is_active() => self.with_job_selected(cx, Self::pause_job),
            _ => {}
        }
    }

    pub(crate) fn pause_job(&mut self, id: i64, cx: &mut Context<Self>) {
        self.change_job(id, cx, Store::job_pause);
    }

    pub(crate) fn resume_job(&mut self, id: i64, cx: &mut Context<Self>) {
        self.change_job(id, cx, Store::job_resume);
    }

    pub(crate) fn cancel_job(&mut self, id: i64, cx: &mut Context<Self>) {
        self.change_job(id, cx, Store::job_cancel);
    }

    pub(crate) fn set_job_priority(&mut self, id: i64, priority: Priority, cx: &mut Context<Self>) {
        let patch = JobPatch {
            priority: Some(priority),
            ..JobPatch::default()
        };
        let actor = self.actor.clone();
        self.write(cx, move |store| {
            store.job_update(id, &patch, &actor)?;
            Ok(())
        });
    }

    /// The same, picked from the menu: that closes.
    pub(crate) fn pick_job_priority(
        &mut self,
        id: i64,
        priority: Priority,
        cx: &mut Context<Self>,
    ) {
        self.menu = None;
        self.set_job_priority(id, priority, cx);
    }

    /// One step up or down the priority scale: up the queue, or down it. The
    /// step is taken from what the database holds as the change is written.
    pub(crate) fn nudge_job_priority(&mut self, id: i64, direction: i64, cx: &mut Context<Self>) {
        let actor = self.actor.clone();
        self.write(cx, move |store| {
            let job = store
                .job_get(id)?
                .ok_or_else(|| anyhow::anyhow!("job #{id} is gone"))?;
            // What is already running has no place in the queue to change.
            if job.status.is_finished() || job.status == JobStatus::Running {
                return Ok(());
            }
            let next = Priority::from_level((job.priority.level() + direction).clamp(0, 3));
            if next != job.priority {
                store.job_update(
                    id,
                    &JobPatch {
                        priority: Some(next),
                        ..JobPatch::default()
                    },
                    &actor,
                )?;
            }
            Ok(())
        });
    }

    fn change_job(
        &mut self,
        id: i64,
        cx: &mut Context<Self>,
        change: fn(&mut Store, i64, &str) -> anyhow::Result<Job>,
    ) {
        let actor = self.actor.clone();
        self.write(cx, move |store| {
            change(store, id, &actor)?;
            Ok(())
        });
    }

    /// Scrolls the output of the selected job to its end, where it grows.
    pub(super) fn follow_output(&self) {
        self.output_scroll.set_offset(point(px(0.), px(f32::MAX)));
    }

    /// The list: a header row, then the jobs of the filter in queue order.
    pub(super) fn render_job_list(&self, compact: bool, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let count = self.job_rows.len();
        let body = if count == 0 {
            div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_1()
                .text_color(theme.faint)
                .child("No jobs here.")
                .child(
                    div()
                        .text_xs()
                        .child("Queue one with:  tman job add \"cargo test\""),
                )
                .into_any_element()
        } else {
            div()
                .flex_1()
                .min_h_0()
                .child(
                    uniform_list(
                        "job-list",
                        count,
                        cx.processor(move |this, range: Range<usize>, _window, cx| {
                            this.render_job_rows(range, compact, cx)
                        }),
                    )
                    .size_full()
                    .track_scroll(&self.job_scroll),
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
            .child(self.render_job_list_header(compact))
            .child(body)
            .into_any_element()
    }

    fn render_job_list_header(&self, compact: bool) -> AnyElement {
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
            .child(cell("PROGRESS", progress_width(compact), theme.faint))
            .when(!compact, |this| {
                this.child(cell("TIME", COL_TIME, theme.faint))
            })
            .into_any_element()
    }

    fn render_job_rows(
        &self,
        range: Range<usize>,
        compact: bool,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let show_project = self.scope == Scope::All;
        range
            .filter_map(|i| self.job_rows.get(i))
            .map(|&i| self.render_job_row(i, show_project, compact, cx))
            .collect()
    }

    fn render_job_row(
        &self,
        ix: usize,
        show_project: bool,
        compact: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let job = &self.jobs[ix];
        let id = job.id;
        let selected = self.job_selected == Some(id);
        let now = crate::model::now();
        let mark_color = theme.job(job.status);
        let priority_color = theme.priority(job.priority).unwrap_or(theme.faint);
        let (selected_bg, hover_bg, border_color) = (
            if selected { theme.selected } else { theme.bg },
            if selected {
                theme.selected
            } else {
                theme.hover
            },
            if selected { theme.accent } else { theme.bg },
        );
        let title_color = match job.status {
            JobStatus::Cancelled | JobStatus::Succeeded => theme.muted,
            _ => theme.text,
        };
        let time = match job.status {
            JobStatus::Queued => String::new(),
            JobStatus::Paused if job.pid.is_none() => "held".to_string(),
            _ => job.duration(now).map(fmt::elapsed).unwrap_or_default(),
        };
        let (_, label, label_color) = progress_parts(job, &theme);
        div()
            .id(ElementId::NamedInteger("job".into(), id as u64))
            .h(ROW_HEIGHT)
            .w_full()
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .pr_2()
            // The left border is always there so selecting a row does not shift its content.
            .border_l_2()
            .border_color(border_color)
            .bg(selected_bg)
            .hover(move |style| style.bg(hover_bg))
            .cursor_pointer()
            .on_click(cx.listener(move |this, event: &ClickEvent, _window, cx| {
                this.select_job(id, cx);
                if event.click_count() >= 2 {
                    this.toggle_pause(cx);
                }
            }))
            // A right-click picks the job and opens the list of what can be done to it.
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    this.select_job(id, cx);
                    this.open_menu(Subject::Job(id), event.position, window, cx);
                }),
            )
            .child(cell(id.to_string(), COL_ID, theme.faint))
            .child(cell(job.status.symbol(), COL_MARK, mark_color))
            .child(cell(
                fmt::priority_letter(job.priority),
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
                    // Which project a job is in only matters when several are listed.
                    .when(show_project, |this| this.child(tag(&job.project, &theme)))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(title_color)
                            .child(job.title.clone()),
                    ),
            )
            .child(
                div()
                    .w(progress_width(compact))
                    .flex_shrink_0()
                    .px_1()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .children(
                        job.progress
                            .map(|percent| progress_bar(percent, Some(px(40.)), &theme)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(label_color)
                            .child(label),
                    ),
            )
            .when(!compact, |this| {
                this.child(cell(time, COL_TIME, theme.muted))
            })
            .into_any_element()
    }

    /// The detail pane of the selected job: what it is, what can be done to
    /// it, how far it has got, what it printed and what happened to it.
    pub(super) fn render_job_detail(&self, compact: bool, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let Some(detail) = self.job_detail.as_ref() else {
            return empty_pane("Select a job", detail_width(false), &theme);
        };
        let job = &detail.job;
        let id = job.id;
        let now = crate::model::now();

        let actions: Vec<AnyElement> = job_moves(job.status)
            .into_iter()
            .map(|a_move| {
                button(
                    match a_move {
                        JobMove::Pause => "job-pause",
                        JobMove::Resume => "job-resume",
                        JobMove::Cancel => "job-cancel",
                    },
                    a_move.label(),
                    a_move.color(&theme),
                    &theme,
                    a_move.key(),
                    cx.listener(move |this, _: &ClickEvent, _, cx| a_move.act(this, id, cx)),
                )
            })
            .collect();
        let editable = priority_editable(job.status);

        let (percent, label, _) = progress_parts(job, &theme);
        let mut meta = Vec::new();
        meta.push(meta_row(
            "status",
            status_phrase(job, now),
            theme.job(job.status),
            &theme,
        ));
        if !label.is_empty() {
            meta.push(meta_row("progress", label.clone(), theme.text, &theme));
        }
        meta.push(meta_row("project", job.project.clone(), theme.text, &theme));
        if let Some(cwd) = &job.cwd {
            meta.push(meta_row("cwd", cwd.clone(), theme.muted, &theme));
        }
        if let Some(pid) = job.pid {
            meta.push(meta_row(
                "process",
                format!("{pid}, in a process group of its own"),
                theme.muted,
                &theme,
            ));
        }
        if let Some(started) = job.started_at {
            meta.push(meta_row(
                "started",
                fmt::local_time(started),
                theme.muted,
                &theme,
            ));
        }
        if let Some(finished) = job.finished_at {
            meta.push(meta_row(
                "finished",
                fmt::local_time(finished),
                theme.muted,
                &theme,
            ));
        }
        match (&job.error, job.exit_code) {
            (Some(error), code) => meta.push(meta_row(
                "exit",
                format!(
                    "{}: {error}",
                    code.map_or("—".to_string(), |code| code.to_string())
                ),
                theme.error,
                &theme,
            )),
            (None, Some(code)) if code != 0 => {
                meta.push(meta_row("exit code", code.to_string(), theme.error, &theme));
            }
            (None, _) => {}
        }
        meta.push(meta_row(
            "created",
            format!("{} by {}", fmt::local_time(job.created_at), job.created_by),
            theme.muted,
            &theme,
        ));
        meta.push(meta_row(
            "updated",
            format!("{} by {}", fmt::local_time(job.updated_at), job.updated_by),
            theme.muted,
            &theme,
        ));

        let lines: Vec<&str> = detail.output.lines().collect();
        let copied = job.command.clone();
        let copy = cx.listener(move |this, _: &ClickEvent, _, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(copied.clone()));
            this.flash(NoticeKind::Info, "The command is on the clipboard", cx);
        });
        let command = job.command.clone();

        div()
            .w(detail_width(compact))
            .flex_shrink_0()
            .h_full()
            .flex()
            .flex_col()
            .bg(theme.panel)
            .border_l_1()
            .border_color(theme.border)
            .child(self.render_job_header(job, actions, editable, percent, label, cx))
            .child(
                div()
                    .id("job-detail-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_4()
                    .py_3()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .children(meta)
                    // What it runs, as it was given.
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_start()
                            .gap_2()
                            .child(
                                mono(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .p_2()
                                        .rounded_md()
                                        .bg(theme.bg)
                                        .border_1()
                                        .border_color(theme.border)
                                        .text_xs()
                                        .line_height(relative(1.5))
                                        .whitespace_normal(),
                                    &theme,
                                )
                                .child(command.clone()),
                            )
                            .child(button(
                                "copy-command",
                                "Copy",
                                theme.muted,
                                &theme,
                                "",
                                copy,
                            )),
                    )
                    .when(job.status != JobStatus::Queued, |this| {
                        this.child(render_output(&lines, &self.output_scroll, &theme))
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

    /// The top of the detail pane: which job, what can be done to it, where
    /// it stands in the queue, and how far it has got.
    #[allow(clippy::too_many_arguments)]
    fn render_job_header(
        &self,
        job: &Job,
        actions: Vec<AnyElement>,
        editable: bool,
        percent: Option<i64>,
        label: String,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        // A finished job has nothing left to do.
        let nothing_to_do = actions.is_empty() && job.status.is_finished();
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
                    .child(div().text_color(theme.faint).child(format!("#{}", job.id)))
                    .child(
                        div()
                            .text_color(theme.job(job.status))
                            .child(job.status.symbol()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_base()
                            .font_weight(FontWeight::SEMIBOLD)
                            .line_height(relative(1.35))
                            .whitespace_normal()
                            .child(job.title.clone()),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap_2()
                    .children(actions)
                    .when(nothing_to_do, |this| {
                        this.child(
                            div()
                                .text_xs()
                                .line_height(relative(2.2))
                                .text_color(theme.faint)
                                .child("Nothing left to do: it is finished."),
                        )
                    }),
            )
            .child(priority_chips(
                job.id,
                job.priority,
                editable,
                true,
                &theme,
                cx,
                |this, id, priority, cx| this.set_job_priority(id, priority, cx),
            ))
            .when(percent.is_some(), |this| {
                this.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_3()
                        .child(
                            div()
                                .flex_1()
                                .child(progress_bar(percent.unwrap(), None, &theme)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .flex_shrink_0()
                                .text_color(theme.muted)
                                .child(label),
                        ),
                )
            })
            .into_any_element()
    }
}

/// `running for 2m13s`, `paused, held back in the queue`, `succeeded in 4s`.
fn status_phrase(job: &Job, now: i64) -> String {
    let ran = |phrasing: &str| {
        job.duration(now)
            .map(|secs| format!(" {phrasing}{}", fmt::elapsed(secs)))
            .unwrap_or_default()
    };
    match job.status {
        JobStatus::Queued => "queued, waiting for a slot".to_string(),
        JobStatus::Running => format!("running{}", ran("for ")),
        JobStatus::Paused if job.pid.is_some() => format!("paused, suspended{}", ran("after ")),
        JobStatus::Paused => "paused, held back in the queue".to_string(),
        JobStatus::Succeeded => format!("succeeded{}", ran("in ")),
        JobStatus::Failed => format!("failed{}", ran("after ")),
        JobStatus::Cancelled => format!("cancelled{}", ran("after ")),
    }
}

/// What the job's progress comes to: the percentage if the command gave one,
/// the words to put by it, and the color those words take.
fn progress_parts(job: &Job, theme: &Theme) -> (Option<i64>, String, gpui::Hsla) {
    let label = job.progress_label();
    let color = match job.status {
        JobStatus::Running => theme.text,
        JobStatus::Paused => theme.muted,
        status if status.is_finished() => theme.faint,
        _ => theme.muted,
    };
    (job.progress, label, color)
}

/// A track with as much filled as `percent` says; full width when `width`
/// is `None`.
fn progress_bar(percent: i64, width: Option<Pixels>, theme: &Theme) -> AnyElement {
    div()
        .flex_shrink_0()
        .when_some(width, |this, width| this.w(width).flex_shrink_0())
        .when(width.is_none(), |this| this.flex_1())
        .h(px(4.))
        .rounded_full()
        .bg(theme.chip)
        .overflow_hidden()
        .child(
            div()
                .h_full()
                .w(relative(percent.clamp(0, 100) as f32 / 100.))
                .rounded_full()
                .bg(theme.accent),
        )
        .into_any_element()
}

/// The end of a job's output, in a box of its own that follows it down.
fn render_output(lines: &[&str], scroll: &gpui::ScrollHandle, theme: &Theme) -> AnyElement {
    let count = lines.len();
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(section_label("OUTPUT", theme))
        .child(
            div()
                .id("job-output")
                .h(OUTPUT_HEIGHT)
                .flex_shrink_0()
                .overflow_y_scroll()
                .track_scroll(scroll)
                .p_2()
                .rounded_md()
                .bg(theme.bg)
                .border_1()
                .border_color(theme.border)
                .when(count == 0, |this| {
                    this.child(
                        div()
                            .text_xs()
                            .text_color(theme.faint)
                            .child("Nothing printed yet."),
                    )
                })
                .child(
                    mono(
                        div().flex().flex_col().text_xs().line_height(relative(1.5)),
                        theme,
                    )
                    .children(lines.iter().map(|line| {
                        div()
                            .w_full()
                            .min_w_0()
                            .truncate()
                            .text_color(theme.muted)
                            .child(if line.is_empty() {
                                " ".to_string()
                            } else {
                                (*line).to_string()
                            })
                    })),
                ),
        )
        .into_any_element()
}

/// Commands and their output in a monospace family, when the machine has one.
fn mono(el: Div, theme: &Theme) -> Div {
    match &theme.mono {
        Some(family) => el.font_family(family.clone()),
        None => el,
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Page, Start};
    use super::*;
    use crate::jobs::{NewJob, Outcome};
    use crate::store::NewTask;
    use gpui::{App, AsyncApp};
    use std::time::Duration;

    /// Drives the real view inside a display-less gpui app: the jobs page
    /// lists, selects, filters and steers jobs, and writes reach the database.
    #[test]
    fn headless_jobs_page_selects_steers_and_filters() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("tasks.sqlite");
        let cwd = dir.path().to_string_lossy().into_owned();
        let mut store = Store::open(&db_path).unwrap();
        let job = |command: &str, project: &str| NewJob {
            project: project.into(),
            title: String::new(),
            command: command.into(),
            cwd: Some(cwd.clone()),
            priority: Priority::Normal,
            actor: "tester".into(),
        };
        store
            .insert(NewTask {
                project: "p".into(),
                workdir: None,
                parent_id: None,
                title: "a task".into(),
                description: String::new(),
                status: crate::model::Status::Todo,
                priority: Priority::Normal,
                assignee: None,
                tags: vec![],
                due_at: None,
                actor: "tester".into(),
            })
            .unwrap();
        let queued = store.job_insert(job("cargo test", "p")).unwrap().id;
        // Urgent work goes ahead of what was queued before it.
        let running = store
            .job_insert(NewJob {
                priority: Priority::Urgent,
                ..job("cargo build", "p")
            })
            .unwrap()
            .id;
        let claimed = store.job_claim_next("runner", 10).unwrap().unwrap();
        assert_eq!(claimed.id, running);
        store.job_set_pid(running, Some(4242)).unwrap();
        let ended = store
            .job_insert(NewJob {
                priority: Priority::High,
                ..job("echo hi", "p")
            })
            .unwrap()
            .id;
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
        let other = store
            .job_insert(NewJob {
                priority: Priority::Urgent,
                ..job("npm run build", "q")
            })
            .unwrap()
            .id;
        assert_eq!(
            store.job_claim_next("runner", 30).unwrap().unwrap().id,
            other
        );
        store.job_set_pid(other, Some(4244)).unwrap();
        drop(store);
        std::fs::create_dir_all(crate::jobs::log_dir(&db_path)).unwrap();
        std::fs::write(
            crate::jobs::log_path(&db_path, ended),
            "line one\nline two\n",
        )
        .unwrap();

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
                    Start::Tasks { selected: None },
                    false,
                    cx,
                )
            });
            cx.spawn(async move |cx: &mut AsyncApp| {
                // Never let a stuck refresh hang the test.
                let watchdog = cx.background_executor().timer(Duration::from_secs(20));
                let page = |cx: &mut AsyncApp| view.read_with(cx, |this, _| this.page);
                let listed = |cx: &mut AsyncApp| {
                    view.read_with(cx, |this, _| {
                        this.job_rows
                            .iter()
                            .map(|&i| this.jobs[i].id)
                            .collect::<Vec<_>>()
                    })
                };
                let selected = |cx: &mut AsyncApp| view.read_with(cx, |this, _| this.job_selected);
                let shown = |cx: &mut AsyncApp| {
                    view.read_with(cx, |this, _| {
                        this.job_detail
                            .as_ref()
                            .map(|detail| (detail.job.id, detail.output.clone()))
                    })
                };
                let stored = |id| Store::open(&db_path).unwrap().job_get(id).unwrap().unwrap();

                settle(cx).await;
                assert_eq!(page(cx), Page::Tasks, "tasks come first");

                view.update(cx, |this, cx| this.show_page(Page::Jobs, cx));
                assert_eq!(
                    listed(cx),
                    [running, queued],
                    "what is active: running, then the queue"
                );
                // The number keys follow the chips of whichever page is showing.
                view.update(cx, |this, cx| this.set_filter_index(1, cx));
                assert_eq!(listed(cx), [queued], "chip 2 is Queued");
                view.update(cx, |this, cx| this.move_selection_by(Move::First, cx));
                settle(cx).await;
                settle(cx).await;
                assert_eq!(selected(cx), Some(queued));

                // space pauses, the brackets move it in the queue, space resumes, x cancels.
                view.update(cx, |this, cx| this.primary_action(cx));
                settle(cx).await;
                settle(cx).await;
                assert_eq!(stored(queued).status, JobStatus::Paused);
                view.update(cx, |this, cx| this.nudge_priority(1, cx));
                settle(cx).await;
                settle(cx).await;
                assert_eq!(stored(queued).priority, Priority::High);
                view.update(cx, |this, cx| this.nudge_priority(-1, cx));
                settle(cx).await;
                settle(cx).await;
                assert_eq!(stored(queued).priority, Priority::Normal);
                assert_eq!(
                    view.read_with(cx, |this, _| this.error.clone()),
                    None,
                    "nothing went wrong on the way"
                );
                // Paused, it is under the Paused filter; space puts it back in the
                // queue, where it leaves that filter but stays in the pane.
                view.update(cx, |this, cx| this.set_filter_index(3, cx));
                assert_eq!(listed(cx), [queued], "under Paused");
                view.update(cx, |this, cx| this.primary_action(cx));
                settle(cx).await;
                settle(cx).await;
                assert_eq!(stored(queued).status, JobStatus::Queued);
                assert!(listed(cx).is_empty(), "it is queued, not paused");
                assert_eq!(
                    selected(cx),
                    Some(queued),
                    "the selection sticks in the pane"
                );
                assert_eq!(
                    shown(cx).map(|(id, _)| id),
                    Some(queued),
                    "and so does its pane"
                );
                view.update(cx, |this, cx| this.cancel_selected(cx));
                settle(cx).await;
                settle(cx).await;
                assert_eq!(stored(queued).status, JobStatus::Cancelled);

                // The other page is as it was left, and the output of an ended job is shown with it.
                view.update(cx, |this, cx| this.show_page(Page::Tasks, cx));
                assert_eq!(
                    view.read_with(cx, |this, _| this.rows.len()),
                    1,
                    "the task is still there"
                );
                view.update(cx, |this, cx| this.show_page(Page::Jobs, cx));
                view.update(cx, |this, cx| this.set_filter_index(5, cx));
                assert_eq!(
                    listed(cx),
                    [running, queued, ended],
                    "All: running, then what ended, latest first"
                );
                view.update(cx, |this, cx| this.select_job(ended, cx));
                settle(cx).await;
                settle(cx).await;
                assert_eq!(shown(cx), Some((ended, "line one\nline two\n".to_string())));

                // Every project: the other project's job shows, and is counted in the sidebar.
                view.update(cx, |this, cx| this.set_scope(Scope::All, cx));
                settle(cx).await;
                settle(cx).await;
                assert_eq!(page(cx), Page::Jobs, "changing scope stays on the page");
                assert_eq!(
                    listed(cx),
                    [running, other, queued, ended],
                    "running across projects, then the queue, then what ended, latest first"
                );
                let counts = view.read_with(cx, |this, _| this.job_counts.clone());
                assert_eq!(counts.get("q").map(|counts| counts.running), Some(1));
                assert_eq!(counts.get("p").map(|counts| counts.running), Some(1));
                assert_eq!(counts.get("p").map(|counts| counts.paused), Some(0));
                assert_eq!(
                    view.read_with(cx, |this, _| this.job_filter),
                    JobFilter::All
                );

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
    fn job_filters_match_what_they_name() {
        for status in JobStatus::ALL {
            assert!(JobFilter::All.matches(status));
            assert_eq!(
                JobFilter::Active.matches(status),
                status.is_active(),
                "{status:?}"
            );
            assert_eq!(
                JobFilter::Finished.matches(status),
                status.is_finished(),
                "{status:?}"
            );
        }
        assert!(JobFilter::Queued.matches(JobStatus::Queued));
        assert!(!JobFilter::Queued.matches(JobStatus::Running));
        assert_eq!(
            JobFilter::ALL.map(JobFilter::label),
            ["Active", "Queued", "Running", "Paused", "Finished", "All"]
        );
    }
}
