//! Human-readable rendering for the CLI: colors, width-aware columns, time phrases.

use chrono::{DateTime, Datelike as _, Local};
use unicode_width::UnicodeWidthStr;

use crate::jobs::{Job, JobStatus};
use crate::model::{ChildStats, Entry, EventKind, HistoryEntry, Priority, Status, Task};

pub const RED: &str = "31";
pub const GREEN: &str = "32";
pub const YELLOW: &str = "33";
pub const CYAN: &str = "36";
pub const MAGENTA: &str = "35";
pub const DIM: &str = "2";
pub const BOLD: &str = "1";

/// Colors only when stdout is a terminal and `NO_COLOR` is unset.
pub fn color_enabled() -> bool {
    use std::io::IsTerminal as _;
    std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none()
}

pub fn paint(color: bool, code: &str, text: &str) -> String {
    if color && !text.is_empty() {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_string()
    }
}

pub fn status_color(status: Status) -> &'static str {
    match status {
        Status::Todo => DIM,
        Status::Doing => CYAN,
        Status::Blocked => YELLOW,
        Status::Break => MAGENTA,
        Status::Done => GREEN,
        Status::Cancelled => DIM,
    }
}

/// `L` `-` `H` `!`, one column wide.
pub fn priority_letter(priority: Priority) -> &'static str {
    match priority {
        Priority::Low => "L",
        Priority::Normal => "-",
        Priority::High => "H",
        Priority::Urgent => "!",
    }
}

/// `None` for normal and low, which get no highlight.
pub fn priority_tint(priority: Priority) -> Option<&'static str> {
    match priority {
        Priority::High => Some(YELLOW),
        Priority::Urgent => Some(RED),
        Priority::Low | Priority::Normal => None,
    }
}

pub fn priority_label(task: &Task) -> &'static str {
    priority_letter(task.priority)
}

pub fn priority_color(task: &Task) -> Option<&'static str> {
    priority_tint(task.priority)
}

pub fn job_color(status: JobStatus) -> &'static str {
    match status {
        JobStatus::Queued => DIM,
        JobStatus::Running => CYAN,
        JobStatus::Paused => YELLOW,
        JobStatus::Succeeded => GREEN,
        JobStatus::Failed => RED,
        JobStatus::Cancelled => DIM,
    }
}

/// One-line `#id [mark] title`, for jobs.
pub fn job_line(color: bool, job: &Job) -> String {
    let title = if job.status.is_finished() {
        paint(color, DIM, &job.title)
    } else {
        job.title.clone()
    };
    format!(
        "#{} {} {}",
        paint(color, DIM, &job.id.to_string()),
        paint(color, job_color(job.status), job.status.symbol()),
        title
    )
}

/// A table cell: plain text plus an optional color applied when printed.
#[derive(Debug, Clone)]
pub struct Cell {
    pub text: String,
    pub color: Option<&'static str>,
}

impl Cell {
    pub fn plain(text: impl Into<String>) -> Cell {
        Cell {
            text: text.into(),
            color: None,
        }
    }

    pub fn colored(text: impl Into<String>, color: &'static str) -> Cell {
        Cell {
            text: text.into(),
            color: Some(color),
        }
    }
}

/// Lays out rows by display width (CJK characters count as two columns).
pub fn render_table(color: bool, header: &[&str], rows: &[Vec<Cell>]) -> String {
    let columns = header.len();
    let mut widths: Vec<usize> = header.iter().map(|h| h.width()).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate().take(columns) {
            widths[i] = widths[i].max(cell.text.width());
        }
    }
    let mut out = String::new();
    out.push_str(
        &header
            .iter()
            .zip(&widths)
            .map(|(h, w)| paint(color, DIM, &pad_right(h, *w)))
            .collect::<Vec<_>>()
            .join("  "),
    );
    out.push('\n');
    for row in rows {
        let empty = Cell::plain("");
        let cells = row
            .iter()
            .take(columns)
            .map(Some)
            .chain(std::iter::repeat(None));
        let mut line = String::new();
        for (i, (width, cell)) in widths.iter().zip(cells).enumerate() {
            let cell = cell.unwrap_or(&empty);
            if i > 0 {
                line.push_str("  ");
            }
            let padded = pad_right(&cell.text, *width);
            line.push_str(&match cell.color {
                Some(code) => paint(color, code, &padded),
                None => padded,
            });
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

pub fn pad_right(text: &str, width: usize) -> String {
    let mut out = String::from(text);
    for _ in text.width()..width {
        out.push(' ');
    }
    out
}

pub fn pad_left(text: &str, width: usize) -> String {
    let mut out = String::new();
    for _ in text.width()..width {
        out.push(' ');
    }
    out.push_str(text);
    out
}

const MINUTE: i64 = 60;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;

fn span(secs: i64) -> String {
    let secs = secs.max(0);
    if secs < HOUR {
        format!("{}m", secs / MINUTE)
    } else if secs < DAY {
        format!("{}h", secs / HOUR)
    } else if secs < 7 * DAY {
        format!("{}d", secs / DAY)
    } else if secs < 30 * DAY {
        format!("{}w", secs / (7 * DAY))
    } else if secs < 365 * DAY {
        format!("{}mo", secs / (30 * DAY))
    } else {
        format!("{}y", secs / (365 * DAY))
    }
}

/// A duration at two granularities: `45s`, `20m`, `2h13m`, `3d4h`, `2w`.
pub fn elapsed(secs: i64) -> String {
    let secs = secs.max(0);
    if secs < MINUTE {
        format!("{secs}s")
    } else if secs < HOUR {
        format!("{}m", secs / MINUTE)
    } else if secs < DAY {
        format!("{}h{:02}m", secs / HOUR, (secs % HOUR) / MINUTE)
    } else if secs < 7 * DAY {
        format!("{}d{}h", secs / DAY, (secs % DAY) / HOUR)
    } else {
        format!("{}w", secs / (7 * DAY))
    }
}

/// `just now`, `5m ago`, `in 3h`.
pub fn relative_time(secs: i64, now: i64) -> String {
    let diff = now - secs;
    if diff < 0 {
        format!("in {}", span(-diff))
    } else if diff < MINUTE {
        "just now".to_string()
    } else {
        format!("{} ago", span(diff))
    }
}

/// Short local timestamp: `MM-DD HH:MM`, prefixed with the year when it is not the current one.
pub fn local_time(secs: i64) -> String {
    let Some(dt) = DateTime::from_timestamp(secs, 0) else {
        return secs.to_string();
    };
    let local = dt.with_timezone(&Local);
    let pattern = if local.year() == Local::now().year() {
        "%m-%d %H:%M"
    } else {
        "%Y-%m-%d %H:%M"
    };
    local.format(pattern).to_string()
}

/// `overdue 2h`, `due soon`, `in 3d`.
pub fn due_phrase(due: i64, now: i64) -> String {
    let diff = due - now;
    if diff < 0 {
        format!("overdue {}", span(-diff))
    } else if diff < 6 * HOUR {
        "due soon".to_string()
    } else {
        format!("in {}", span(diff))
    }
}

/// `2/5` when the task has subtasks.
pub fn progress_label(children: &Option<ChildStats>) -> Option<String> {
    children.as_ref().map(|c| format!("{}/{}", c.done, c.total))
}

/// One-line `#id [mark] title`, the confirmation every mutation prints.
pub fn task_line(color: bool, task: &Task) -> String {
    let title = if task.status == Status::Done || task.status == Status::Cancelled {
        paint(color, DIM, &task.title)
    } else {
        task.title.clone()
    };
    format!(
        "#{} {} {}",
        paint(color, DIM, &task.id.to_string()),
        paint(color, status_color(task.status), task.status.symbol()),
        title
    )
}

/// Human description of a history record, e.g. `status: todo → doing`.
pub fn describe_event(event: &impl HistoryEntry) -> String {
    let entry = event.entry();
    describe_entry(&entry)
}

/// See [`describe_event`], for a record already taken apart.
pub fn describe_entry(entry: &Entry) -> String {
    match entry.kind {
        EventKind::Created => "created".to_string(),
        EventKind::Updated => {
            let field = entry.field.unwrap_or("field");
            format!(
                "{field}: {} → {}",
                short(field, entry.old_value),
                short(field, entry.new_value)
            )
        }
        EventKind::Note => {
            let body = entry.body.unwrap_or("").trim();
            let first = body.lines().next().unwrap_or("");
            format!("note: {}", truncate(first, 100))
        }
        EventKind::Deleted => "deleted".to_string(),
        EventKind::Restored => "restored".to_string(),
    }
}

/// Renders a stored value for humans: timestamps and tag lists in their readable form.
fn short(field: &str, value: Option<&str>) -> String {
    let Some(value) = value.map(str::trim).filter(|v| !v.is_empty()) else {
        return "(none)".to_string();
    };
    match field {
        "due_at" => value
            .parse::<i64>()
            .map(local_time)
            .unwrap_or_else(|_| value.to_string()),
        "tags" => serde_json::from_str::<Vec<String>>(value)
            .map(|tags| tags.join(", "))
            .unwrap_or_else(|_| value.to_string()),
        _ => truncate(&value.replace('\n', " "), 60),
    }
}

pub(crate) fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Event;

    #[test]
    fn span_and_relative_time() {
        let now = 1_000_000;
        assert_eq!(relative_time(now - 30, now), "just now");
        assert_eq!(relative_time(now - 5 * MINUTE, now), "5m ago");
        assert_eq!(relative_time(now - 3 * DAY, now), "3d ago");
        assert_eq!(relative_time(now + 2 * HOUR, now), "in 2h");
    }

    #[test]
    fn table_aligns_wide_characters() {
        let rows = vec![
            vec![Cell::plain("修复登录"), Cell::plain("x")],
            vec![Cell::plain("ab"), Cell::plain("y")],
        ];
        let text = render_table(false, &["标题", "c"], &rows);
        let lines: Vec<&str> = text.lines().collect();
        // "修复登录" and the padded header both occupy 8 columns, plus 2 of gap.
        assert_eq!(lines[0], "标题      c");
        assert_eq!(lines[1], "修复登录  x");
        assert_eq!(lines[2], "ab        y");
    }

    #[test]
    fn describe_event_handles_missing_sides() {
        let event = Event {
            id: 1,
            task_id: 1,
            at: 0,
            actor: "a".into(),
            kind: EventKind::Updated,
            field: Some("assignee".into()),
            old_value: None,
            new_value: Some("zcode".into()),
            body: None,
        };
        assert_eq!(describe_event(&event), "assignee: (none) → zcode");
    }
}
