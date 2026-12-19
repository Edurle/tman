//! Background jobs: shell commands tman runs for whoever queues them, apart
//! from the task ledger. `tman job add` writes a row and returns at once; the
//! job runner ([`runner`]) starts queued commands in priority order, a few at
//! a time, and keeps their status, progress and output up to date while they
//! run. They outlive the window and the terminal they were started from.
//!
//! A job is not a task: a task is work someone does and reports on, a job is
//! a command a machine runs. What they share is the project they belong to,
//! the priority scale, and a history that says who did what to them.

pub(crate) mod cli;
pub mod runner;
mod store;

use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::format as fmt;
use crate::model::{EventKind, Priority, ser_iso, ser_iso_opt};

pub use store::{DEFAULT_SLOTS, JobCounts, JobPatch, JobQuery, NewJob};

/// How a job ended, for tests that end one by hand.
#[cfg(test)]
pub(crate) use store::Outcome;
pub(crate) use store::{JOB_EVENTS_TABLE, JOBS_INDEXES, JOBS_TABLE};

/// Where a job stands. The first three still need the runner; a `paused` job
/// has a live process behind it (`pid`) or is held back in the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Queued,
    Running,
    Paused,
    Succeeded,
    Failed,
    Cancelled,
}

impl JobStatus {
    pub const ALL: [JobStatus; 6] = [
        JobStatus::Queued,
        JobStatus::Running,
        JobStatus::Paused,
        JobStatus::Succeeded,
        JobStatus::Failed,
        JobStatus::Cancelled,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            JobStatus::Queued => "queued",
            JobStatus::Running => "running",
            JobStatus::Paused => "paused",
            JobStatus::Succeeded => "succeeded",
            JobStatus::Failed => "failed",
            JobStatus::Cancelled => "cancelled",
        }
    }

    /// Accepts the canonical name plus the common synonyms people type.
    pub fn parse(input: &str) -> Option<JobStatus> {
        let key = input.trim().to_ascii_lowercase().replace(['-', ' '], "_");
        Some(match key.as_str() {
            "queued" | "queue" | "pending" | "waiting" => JobStatus::Queued,
            "running" | "run" | "active" | "started" | "in_progress" => JobStatus::Running,
            "paused" | "pause" | "suspended" | "held" => JobStatus::Paused,
            "succeeded" | "success" | "ok" | "done" | "complete" | "completed" | "finished"
            | "passed" => JobStatus::Succeeded,
            "failed" | "fail" | "error" | "errored" | "crashed" => JobStatus::Failed,
            "cancelled" | "canceled" | "cancel" | "killed" | "aborted" | "dropped" => {
                JobStatus::Cancelled
            }
            _ => return None,
        })
    }

    /// Whether the job still needs the runner.
    pub fn is_active(self) -> bool {
        matches!(
            self,
            JobStatus::Queued | JobStatus::Running | JobStatus::Paused
        )
    }

    pub fn is_finished(self) -> bool {
        !self.is_active()
    }

    /// ASCII mark in the checkbox convention of tasks, e.g. `[>]` for running.
    pub fn symbol(self) -> &'static str {
        match self {
            JobStatus::Queued => "[Q]",
            JobStatus::Running => "[>]",
            JobStatus::Paused => "[|]",
            JobStatus::Succeeded => "[x]",
            JobStatus::Failed => "[!]",
            JobStatus::Cancelled => "[-]",
        }
    }
}

impl std::str::FromStr for JobStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        JobStatus::parse(s).ok_or_else(|| {
            format!(
                "unknown job status '{s}' \
                 (queued, running, paused, succeeded, failed, cancelled)"
            )
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Job {
    pub id: i64,
    pub project: String,
    /// What the job is called in lists; the command unless given another name.
    pub title: String,
    /// The shell command line, as `sh -c` receives it.
    pub command: String,
    /// Absolute directory the command runs in.
    pub cwd: Option<String>,
    pub status: JobStatus,
    pub priority: Priority,
    /// The command's process group while it runs; `None` once it has ended.
    pub pid: Option<i64>,
    /// 128 + the signal, when a signal ended it.
    pub exit_code: Option<i64>,
    /// Why it failed, when the exit code does not say.
    pub error: Option<String>,
    /// 0 to 100, as the command last reported it.
    pub progress: Option<i64>,
    pub progress_text: Option<String>,
    #[serde(serialize_with = "ser_iso")]
    pub created_at: i64,
    pub created_by: String,
    #[serde(serialize_with = "ser_iso")]
    pub updated_at: i64,
    pub updated_by: String,
    #[serde(serialize_with = "ser_iso_opt")]
    pub started_at: Option<i64>,
    #[serde(serialize_with = "ser_iso_opt")]
    pub finished_at: Option<i64>,
}

impl Job {
    /// How long the command has run or did run, when it has started.
    pub fn duration(&self, now: i64) -> Option<i64> {
        let started = self.started_at?;
        Some((self.finished_at.unwrap_or(now) - started).max(0))
    }

    /// `45%`, `3/10` or a line of text: the last thing the command reported.
    pub fn progress_label(&self) -> String {
        if let Some(text) = &self.progress_text {
            return text.clone();
        }
        self.progress
            .map_or_else(String::new, |percent| format!("{percent}%"))
    }
}

/// One history record of a job, in the shape of a task's ([`crate::model::Event`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JobEvent {
    pub id: i64,
    pub job_id: i64,
    #[serde(serialize_with = "ser_iso")]
    pub at: i64,
    pub actor: String,
    pub kind: EventKind,
    pub field: Option<String>,
    pub old_value: Option<String>,
    pub new_value: Option<String>,
    pub body: Option<String>,
}

impl crate::model::HistoryEntry for JobEvent {
    fn entry(&self) -> crate::model::Entry<'_> {
        crate::model::Entry {
            at: self.at,
            actor: &self.actor,
            kind: self.kind,
            field: self.field.as_deref(),
            old_value: self.old_value.as_deref(),
            new_value: self.new_value.as_deref(),
            body: self.body.as_deref(),
        }
    }
}

/// What a command last wrote to its progress file.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Progress {
    pub percent: Option<i64>,
    pub text: Option<String>,
}

/// Reads the progress file: `42` or `42%` is a percentage, `3/10` a step out
/// of so many, anything else a line of text. An empty file reports nothing.
pub fn parse_progress(text: &str) -> Progress {
    let line = text.lines().next().unwrap_or("").trim();
    let bare = line.strip_suffix('%').unwrap_or(line);
    let digits = !bare.is_empty() && bare.bytes().all(|byte| byte.is_ascii_digit());
    if let Ok(percent) = bare.parse::<i64>()
        && digits
        && bare.len() <= 3
    {
        return Progress {
            percent: Some(percent.clamp(0, 100)),
            text: None,
        };
    }
    if let Some((steps, total)) = line.split_once('/')
        && let (Ok(steps), Ok(total)) = (steps.trim().parse::<i64>(), total.trim().parse::<i64>())
        && total > 0
        && steps >= 0
    {
        return Progress {
            percent: Some((steps * 100 / total).clamp(0, 100)),
            text: Some(format!("{steps}/{total}")),
        };
    }
    if line.is_empty() {
        Progress::default()
    } else {
        Progress {
            percent: None,
            text: Some(fmt::truncate(line, 120)),
        }
    }
}

/// The directory a database keeps its jobs' output in, named after it and
/// next to it: `tasks.db.jobs`.
pub fn log_dir(db_path: &Path) -> PathBuf {
    let mut name = db_path.file_name().unwrap_or_default().to_os_string();
    name.push(".jobs");
    db_path.with_file_name(name)
}

/// A job's combined output, everything it printed on either stream.
pub fn log_path(db_path: &Path, id: i64) -> PathBuf {
    log_dir(db_path).join(format!("{id}.log"))
}

/// The file a command reports its progress to, handed to it as `$TM_JOB_PROGRESS`.
pub fn progress_path(db_path: &Path, id: i64) -> PathBuf {
    log_dir(db_path).join(format!("{id}.progress"))
}

/// What the runner notes down about itself, next to the output it keeps.
pub fn runner_log_path(db_path: &Path) -> PathBuf {
    log_dir(db_path).join("runner.log")
}

/// The file the runner holds a lock on for as long as it runs, next to the
/// database like SQLite's own.
pub fn lock_path(db_path: &Path) -> PathBuf {
    let mut name = db_path.file_name().unwrap_or_default().to_os_string();
    name.push(".lock");
    db_path.with_file_name(name)
}

/// The last `max_bytes` of a file, as text. The output of a long job is far
/// more than a list or a pane shows, so both read from the end. The first
/// line is dropped when it was cut, which it is unless the whole file fits.
pub fn read_tail(path: &Path, max_bytes: u64) -> String {
    let Ok(mut file) = File::open(path) else {
        return String::new();
    };
    let size = file.metadata().map_or(0, |meta| meta.len());
    let start = size.saturating_sub(max_bytes);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return String::new();
    }
    let mut bytes = Vec::new();
    if file.take(max_bytes).read_to_end(&mut bytes).is_err() {
        return String::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    match (start > 0, text.find('\n')) {
        (true, Some(newline)) => text[newline + 1..].to_string(),
        _ => text.into_owned(),
    }
}

/// The last `lines` lines of `text`.
pub fn last_lines(text: &str, lines: usize) -> String {
    let kept: Vec<&str> = text.lines().rev().take(lines).collect();
    let mut out = kept.into_iter().rev().collect::<Vec<_>>().join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_file_takes_percent_steps_or_text() {
        let progress = |text: &str| parse_progress(text).percent;
        assert_eq!(progress("42"), Some(42));
        assert_eq!(progress(" 42%\n"), Some(42));
        assert_eq!(progress("250"), Some(100), "clamped, not refused");
        assert_eq!(progress("12345"), None, "too long to be a percentage: text");
        assert_eq!(progress("-5"), None);
        assert_eq!(progress("3/10"), Some(30));
        assert_eq!(progress("12 / 4"), Some(100));
        assert_eq!(progress("3/0"), None, "no steps to take: text");
        assert_eq!(parse_progress("3 / 10").text.as_deref(), Some("3/10"));
        assert_eq!(parse_progress("").percent, None);
        assert_eq!(parse_progress("  \n").text, None);
        let text = parse_progress("downloading index.html\nignored");
        assert_eq!(text.percent, None);
        assert_eq!(text.text.as_deref(), Some("downloading index.html"));
        assert_eq!(
            parse_progress(&"x".repeat(300))
                .text
                .as_deref()
                .map(|text| text.chars().count()),
            Some(120)
        );
    }

    #[test]
    fn status_names_and_marks() {
        assert_eq!(JobStatus::parse("Waiting"), Some(JobStatus::Queued));
        assert_eq!(JobStatus::parse("ok"), Some(JobStatus::Succeeded));
        assert_eq!(JobStatus::parse("nope"), None);
        assert!(JobStatus::Paused.is_active() && JobStatus::Running.is_active());
        assert!(JobStatus::Cancelled.is_finished());
        for status in JobStatus::ALL {
            assert_eq!(status.symbol().len(), 3, "{}", status.as_str());
            assert_eq!(JobStatus::parse(status.as_str()), Some(status));
        }
    }

    #[test]
    fn tail_starts_at_a_whole_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.log");
        assert_eq!(read_tail(&path, 100), "");
        std::fs::write(&path, "first\nsecond\nthird\n").unwrap();
        assert_eq!(read_tail(&path, 100), "first\nsecond\nthird\n");
        // Nine bytes reach into the second line, which is dropped with the first.
        assert_eq!(read_tail(&path, 9), "third\n");
        assert_eq!(last_lines("a\nb\nc\n", 2), "b\nc\n");
        assert_eq!(last_lines("a\nb\nc\n", 10), "a\nb\nc\n");
        assert_eq!(last_lines("", 10), "");
    }

    #[test]
    fn a_job_measures_its_time_and_progress() {
        let mut job = Job {
            id: 1,
            project: "p".into(),
            title: "t".into(),
            command: "t".into(),
            cwd: None,
            status: JobStatus::Running,
            priority: Priority::Normal,
            pid: Some(9),
            exit_code: None,
            error: None,
            progress: None,
            progress_text: None,
            created_at: 0,
            created_by: String::new(),
            updated_at: 0,
            updated_by: String::new(),
            started_at: None,
            finished_at: None,
        };
        assert_eq!(job.duration(30), None, "never started");
        job.started_at = Some(10);
        assert_eq!(job.duration(30), Some(20));
        job.finished_at = Some(25);
        assert_eq!(job.duration(30), Some(15), "stopped counting when it ended");
        job.progress = Some(45);
        assert_eq!(job.progress_label(), "45%");
        job.progress_text = Some("3/10".into());
        assert_eq!(job.progress_label(), "3/10");
    }
}
