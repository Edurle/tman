//! Jobs in the database: their tables, the ways a job may move, and what the
//! runner writes. What the owner of a job asks of it — pause, resume, cancel —
//! is a row here; the runner reads the row and does it to the process.

use std::collections::HashMap;

use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension, Row, types::Value as DbValue};
use serde::Serialize;

use super::{Job, JobEvent, JobStatus, Progress};
use crate::model::{EventKind, Priority, now};
use crate::store::Store;

/// Column order of `jobs`, shared by the table definition, `JOB_COLS` and `row_to_job`.
pub(crate) const JOBS_TABLE: &str = r#"
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    project       TEXT NOT NULL,
    title         TEXT NOT NULL CHECK (length(trim(title)) > 0),
    command       TEXT NOT NULL CHECK (length(trim(command)) > 0),
    cwd           TEXT,
    status        TEXT NOT NULL DEFAULT 'queued'
                  CHECK (status IN ('queued', 'running', 'paused', 'succeeded', 'failed', 'cancelled')),
    priority      INTEGER NOT NULL DEFAULT 1 CHECK (priority BETWEEN 0 AND 3),
    pid           INTEGER,
    exit_code     INTEGER,
    error         TEXT,
    progress      INTEGER CHECK (progress BETWEEN 0 AND 100),
    progress_text TEXT,
    created_at    INTEGER NOT NULL,
    created_by    TEXT NOT NULL,
    updated_at    INTEGER NOT NULL,
    updated_by    TEXT NOT NULL,
    started_at    INTEGER,
    finished_at   INTEGER
"#;

pub(crate) const JOBS_INDEXES: &str = "
CREATE INDEX jobs_status ON jobs(status, priority DESC, id);
CREATE INDEX jobs_project ON jobs(project, status);
CREATE INDEX job_events_job ON job_events(job_id, id);
";

/// v5: one record per change of a job, as `events` is for tasks. It goes when
/// its job goes.
pub(crate) const JOB_EVENTS_TABLE: &str = r#"
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    job_id     INTEGER NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    at         INTEGER NOT NULL,
    actor      TEXT NOT NULL,
    kind       TEXT NOT NULL CHECK (kind IN ('created', 'updated', 'note')),
    field      TEXT,
    old_value  TEXT,
    new_value  TEXT,
    body       TEXT
"#;

/// How many jobs run at once until `tman job slots` says otherwise.
pub const DEFAULT_SLOTS: usize = 2;

/// `meta` key holding how many jobs run at once.
const SLOTS_KEY: &str = "job_slots";

/// Values for a new job. A blank `title` stands for the command.
#[derive(Debug, Clone)]
pub struct NewJob {
    pub project: String,
    pub title: String,
    pub command: String,
    /// Absolute directory the command runs in.
    pub cwd: Option<String>,
    pub priority: Priority,
    pub actor: String,
}

/// A job as just queued: the job, and where it stands in the queue.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct QueuedJob {
    /// How many queued jobs will start before this one, as things stand:
    /// those of a higher priority, and the older ones of its own priority.
    pub ahead: usize,
    #[serde(flatten)]
    pub job: Job,
}

/// A partial edit of a job's fields. Its status changes through pause, resume
/// and cancel instead.
#[derive(Debug, Clone, Default)]
pub struct JobPatch {
    pub title: Option<String>,
    pub priority: Option<Priority>,
}

#[derive(Debug, Clone, Default)]
pub struct JobQuery {
    pub project: Option<String>,
    /// `None`: the active jobs, plus those finished since `finished_since`.
    pub statuses: Option<Vec<JobStatus>>,
    pub finished_since: Option<i64>,
    pub limit: Option<usize>,
}

/// How a command ended, as far as the runner could tell.
#[derive(Debug, Clone)]
pub struct Outcome {
    /// `succeeded` or `failed`: what the job comes to unless it was cancelled meanwhile.
    pub status: JobStatus,
    /// The exit code, or 128 + the number of the signal that ended it.
    pub exit_code: Option<i64>,
    /// Why it failed, when the exit code alone does not say.
    pub error: Option<String>,
    /// A line for the history, e.g. `exit code 1 after 2m13s`.
    pub note: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JobCounts {
    pub running: i64,
    pub paused: i64,
}

/// Whether a job may go from `from` to `to` when its owner asks. The runner's
/// own moves — on to running when it starts the command, on to succeeded or
/// failed when the command ends — are made with the process in hand and are
/// not checked here.
pub fn transition(from: JobStatus, to: JobStatus) -> Result<()> {
    let allowed = from == to
        || matches!(
            (from, to),
            (JobStatus::Queued | JobStatus::Running, JobStatus::Paused)
                | (JobStatus::Paused, JobStatus::Queued | JobStatus::Running)
                | (
                    JobStatus::Queued | JobStatus::Running | JobStatus::Paused,
                    JobStatus::Cancelled
                )
        );
    if allowed {
        Ok(())
    } else {
        bail!("a job that is {} cannot be {}", from.as_str(), to.as_str())
    }
}

impl Store {
    /// Queues a job, and tells how many are ahead of it in the queue as it
    /// then stands.
    pub fn job_queue(&mut self, input: NewJob) -> Result<QueuedJob> {
        let command = input.command.trim();
        if command.is_empty() {
            bail!("job command must not be empty");
        }
        let title = input.title.trim();
        let title = if title.is_empty() { command } else { title };
        let tx = self.immediate()?;
        crate::store::ensure_project(&tx, &input.project, &input.actor)?;
        let now = now();
        tx.execute(
            "INSERT INTO jobs (project, title, command, cwd, status, priority,
                               created_at, created_by, updated_at, updated_by)
             VALUES (?1, ?2, ?3, ?4, 'queued', ?5, ?6, ?7, ?6, ?7)",
            rusqlite::params![
                input.project,
                title,
                command,
                input.cwd,
                input.priority.level(),
                now,
                input.actor,
            ],
        )?;
        let id = tx.last_insert_rowid();
        record(
            &tx,
            id,
            now,
            &input.actor,
            EventKind::Created,
            None,
            None,
            None,
            Some(command),
        )?;
        let job =
            get_job(&tx, id)?.ok_or_else(|| anyhow::anyhow!("job #{id} vanished after insert"))?;
        // The same order the runner claims by: the count is taken in the
        // transaction that queued the job, so nothing slipped in between.
        let ahead = tx.query_row(
            "SELECT COUNT(*) FROM jobs
             WHERE status = 'queued'
               AND (priority > ?1 OR (priority = ?1 AND id < ?2))",
            rusqlite::params![job.priority.level(), job.id],
            |row| row.get::<_, i64>(0),
        )?;
        tx.commit()?;
        Ok(QueuedJob {
            ahead: usize::try_from(ahead)?,
            job,
        })
    }

    /// Queues a job and gives it back, for tests that set the queue up by
    /// hand and have no use for where it stands in it.
    #[cfg(test)]
    pub(crate) fn job_insert(&mut self, input: NewJob) -> Result<Job> {
        self.job_queue(input).map(|queued| queued.job)
    }

    /// Fetches a job by id. Unknown ids give `None`.
    pub fn job_get(&self, id: i64) -> Result<Option<Job>> {
        get_job(&self.conn, id)
    }

    /// Jobs in list order: running, paused and queued by priority, then the
    /// finished ones, the latest to end first.
    pub fn job_list(&self, query: &JobQuery) -> Result<Vec<Job>> {
        let mut sql = format!("SELECT {JOB_COLS} FROM jobs WHERE 1 = 1");
        let mut binds: Vec<DbValue> = Vec::new();
        if let Some(project) = &query.project {
            sql.push_str(" AND project = ?");
            binds.push(DbValue::Text(project.clone()));
        }
        match &query.statuses {
            Some(statuses) if !statuses.is_empty() => {
                sql.push_str(" AND status IN (");
                sql.push_str(&vec!["?"; statuses.len()].join(","));
                sql.push(')');
                binds.extend(
                    statuses
                        .iter()
                        .map(|status| DbValue::Text(status.as_str().to_string())),
                );
            }
            // Asked for statuses, none named: nothing matches.
            Some(_) => sql.push_str(" AND 0"),
            None => {
                sql.push_str(" AND (status IN ('queued', 'running', 'paused')");
                if let Some(since) = query.finished_since {
                    sql.push_str(" OR (finished_at IS NOT NULL AND finished_at >= ?");
                    binds.push(since.into());
                    sql.push(')');
                }
                sql.push(')');
            }
        }
        sql.push_str(
            " ORDER BY CASE status WHEN 'running' THEN 0 WHEN 'paused' THEN 1 WHEN 'queued' THEN 2
                       ELSE 3 END,
                     CASE WHEN status IN ('succeeded', 'failed', 'cancelled') THEN finished_at
                          ELSE priority END DESC,
                     CASE WHEN status IN ('succeeded', 'failed', 'cancelled') THEN -id ELSE id END",
        );
        if let Some(limit) = query.limit {
            sql.push_str(" LIMIT ?");
            binds.push((limit as i64).into());
        }
        let mut stmt = self.conn.prepare(&sql)?;
        let jobs = stmt
            .query_map(rusqlite::params_from_iter(binds), row_to_job)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(jobs)
    }

    /// Suspends the command of a running job, or holds a queued one back. A
    /// paused job gives up its slot: the queue moves on without it.
    pub fn job_pause(&mut self, id: i64, actor: &str) -> Result<Job> {
        let tx = self.immediate()?;
        let job = require_active(&tx, id)?;
        transition(job.status, JobStatus::Paused)?;
        let job = set_status(&tx, &job, JobStatus::Paused, actor, now())?;
        tx.commit()?;
        Ok(job)
    }

    /// Continues a suspended command, or puts a held job back in the queue.
    pub fn job_resume(&mut self, id: i64, actor: &str) -> Result<Job> {
        let tx = self.immediate()?;
        let job = require_active(&tx, id)?;
        if job.status != JobStatus::Paused {
            // Nothing to continue: a job that is going goes on.
            tx.commit()?;
            return Ok(job);
        }
        let to = if job.pid.is_some() {
            JobStatus::Running
        } else {
            JobStatus::Queued
        };
        let job = set_status(&tx, &job, to, actor, now())?;
        tx.commit()?;
        Ok(job)
    }

    /// Stops a job. One with no process behind it ends here; one that is
    /// running is ended by the runner, which records how the command exited.
    pub fn job_cancel(&mut self, id: i64, actor: &str) -> Result<Job> {
        let tx = self.immediate()?;
        let job = require_active(&tx, id)?;
        transition(job.status, JobStatus::Cancelled)?;
        let job = set_status(&tx, &job, JobStatus::Cancelled, actor, now())?;
        tx.commit()?;
        Ok(job)
    }

    /// Changes the title or the priority of a job that is not finished.
    pub fn job_update(&mut self, id: i64, patch: &JobPatch, actor: &str) -> Result<Job> {
        let tx = self.immediate()?;
        let job = get_job(&tx, id)?.ok_or_else(|| anyhow::anyhow!("job #{id} not found"))?;
        if let Some(priority) = patch.priority
            && priority != job.priority
        {
            if job.status.is_finished() {
                bail!(
                    "job #{id} is already finished ({}), so its priority no longer matters",
                    job.status.as_str()
                );
            }
            let now = now();
            tx.execute(
                "UPDATE jobs SET priority = ?1, updated_at = ?2, updated_by = ?3 WHERE id = ?4",
                rusqlite::params![priority.level(), now, actor, id],
            )?;
            record(
                &tx,
                id,
                now,
                actor,
                EventKind::Updated,
                Some("priority"),
                Some(job.priority.as_str()),
                Some(priority.as_str()),
                None,
            )?;
        }
        if let Some(title) = patch.title.as_deref().map(str::trim) {
            if title.is_empty() {
                bail!("job title must not be empty");
            }
            if title != job.title {
                let now = now();
                tx.execute(
                    "UPDATE jobs SET title = ?1, updated_at = ?2, updated_by = ?3 WHERE id = ?4",
                    rusqlite::params![title, now, actor, id],
                )?;
                record(
                    &tx,
                    id,
                    now,
                    actor,
                    EventKind::Updated,
                    Some("title"),
                    Some(&job.title),
                    Some(title),
                    None,
                )?;
            }
        }
        let job = get_job(&tx, id)?.ok_or_else(|| anyhow::anyhow!("job #{id} vanished"))?;
        tx.commit()?;
        Ok(job)
    }

    /// How many jobs run at once; `tman job slots` sets it.
    pub fn job_slots(&self) -> usize {
        self.meta_get(SLOTS_KEY)
            .ok()
            .flatten()
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|slots| (1..=64).contains(slots))
            .unwrap_or(DEFAULT_SLOTS)
    }

    pub fn set_job_slots(&mut self, slots: usize) -> Result<()> {
        if !(1..=64).contains(&slots) {
            bail!("slots must be between 1 and 64, not {slots}");
        }
        self.meta_set(SLOTS_KEY, &slots.to_string())
    }

    /// History, newest first.
    pub fn job_events(&self, id: i64, limit: usize) -> Result<Vec<JobEvent>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, job_id, at, actor, kind, field, old_value, new_value, body
             FROM job_events WHERE job_id = ?1 ORDER BY id DESC LIMIT ?2",
        )?;
        let events = stmt
            .query_map([id, limit as i64], row_to_job_event)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(events)
    }

    /// How many jobs are running and paused in each project; projects with
    /// neither are left out.
    pub fn job_counts(&self) -> Result<HashMap<String, JobCounts>> {
        let mut stmt = self.conn.prepare(
            "SELECT project, SUM(status = 'running'), SUM(status = 'paused')
             FROM jobs WHERE status IN ('running', 'paused') GROUP BY project",
        )?;
        let counts = stmt
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    JobCounts {
                        running: row.get(1)?,
                        paused: row.get(2)?,
                    },
                ))
            })?
            .collect::<rusqlite::Result<HashMap<_, _>>>()?;
        Ok(counts)
    }

    /// Jobs that need a runner: the ones still to start, and every one with a
    /// process on record (running, suspended, or being stopped). With no
    /// runner at work such a process belongs to none, and the next runner
    /// marks the job interrupted, which is why those count too. A job held
    /// back in the queue waits for its owner and does not.
    pub fn jobs_awaiting_runner(&self) -> Result<i64> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM jobs WHERE status IN ('queued', 'running') OR pid IS NOT NULL",
            [],
            |row| row.get(0),
        )?)
    }

    // What follows is the runner's half.

    /// Starts the next queued job: the one with the highest priority, the
    /// oldest among equals. The move is one conditional statement, so two
    /// runners could never start the same job, lock or no lock.
    pub fn job_claim_next(&mut self, actor: &str, at: i64) -> Result<Option<Job>> {
        let tx = self.immediate()?;
        let Some(id) = tx
            .query_row(
                "SELECT id FROM jobs WHERE status = 'queued' ORDER BY priority DESC, id LIMIT 1",
                [],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
        else {
            return Ok(None);
        };
        let changed = tx.execute(
            "UPDATE jobs SET status = 'running', started_at = ?1, updated_at = ?1, updated_by = ?2
             WHERE id = ?3 AND status = 'queued'",
            rusqlite::params![at, actor, id],
        )?;
        if changed == 0 {
            // Paused or cancelled between the look and this.
            return Ok(None);
        }
        record(
            &tx,
            id,
            at,
            actor,
            EventKind::Updated,
            Some("status"),
            Some(JobStatus::Queued.as_str()),
            Some(JobStatus::Running.as_str()),
            None,
        )?;
        let job = get_job(&tx, id)?.ok_or_else(|| anyhow::anyhow!("job #{id} vanished"))?;
        tx.commit()?;
        Ok(Some(job))
    }

    /// Notes which process group a job's command runs in.
    pub fn job_set_pid(&mut self, id: i64, pid: Option<i64>) -> Result<()> {
        self.conn.execute(
            "UPDATE jobs SET pid = ?1 WHERE id = ?2",
            rusqlite::params![pid, id],
        )?;
        Ok(())
    }

    /// Ends a job whose command has exited. A job cancelled while it ran comes
    /// out cancelled however its command exited.
    pub fn job_finish(&mut self, id: i64, outcome: Outcome, actor: &str) -> Result<Job> {
        let tx = self.immediate()?;
        let job = get_job(&tx, id)?.ok_or_else(|| anyhow::anyhow!("job #{id} not found"))?;
        let status = if job.status == JobStatus::Cancelled {
            JobStatus::Cancelled
        } else {
            outcome.status
        };
        let at = now();
        tx.execute(
            "UPDATE jobs SET status = ?1, pid = NULL, exit_code = ?2, error = NULLIF(?3, ''),
                               finished_at = COALESCE(finished_at, ?4),
                               updated_at = ?4, updated_by = ?5
             WHERE id = ?6",
            rusqlite::params![
                status.as_str(),
                outcome.exit_code,
                outcome.error,
                at,
                actor,
                id,
            ],
        )?;
        if status != job.status {
            record(
                &tx,
                id,
                at,
                actor,
                EventKind::Updated,
                Some("status"),
                Some(job.status.as_str()),
                Some(status.as_str()),
                None,
            )?;
        }
        record(
            &tx,
            id,
            at,
            actor,
            EventKind::Note,
            None,
            None,
            None,
            Some(outcome.note.trim()),
        )?;
        let job = get_job(&tx, id)?.ok_or_else(|| anyhow::anyhow!("job #{id} vanished"))?;
        tx.commit()?;
        Ok(job)
    }

    /// Records what the command last reported. Progress is the command
    /// talking, not someone touching the job, so it is not history and does
    /// not count as an update.
    pub fn job_set_progress(&mut self, id: i64, progress: &Progress) -> Result<()> {
        self.conn.execute(
            "UPDATE jobs SET progress = ?1, progress_text = NULLIF(?2, '') WHERE id = ?3",
            rusqlite::params![progress.percent, progress.text, id],
        )?;
        Ok(())
    }

    /// Fails every job still marked as running, suspended or being cancelled.
    /// The runner that owned their processes is gone, so the processes are
    /// gone or about to be killed. Returns the jobs as they were, process ids
    /// included, for whoever is to end those processes.
    pub fn jobs_interrupted(&mut self, actor: &str, at: i64) -> Result<Vec<Job>> {
        let tx = self.immediate()?;
        let jobs = {
            let mut stmt = tx.prepare(&format!(
                "SELECT {JOB_COLS} FROM jobs
                 WHERE pid IS NOT NULL AND status IN ('running', 'paused', 'cancelled')
                 ORDER BY id"
            ))?;
            stmt.query_map([], row_to_job)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for job in &jobs {
            let (status, error) = if job.status == JobStatus::Cancelled {
                (JobStatus::Cancelled, job.error.clone())
            } else {
                (JobStatus::Failed, Some(INTERRUPTED.to_string()))
            };
            tx.execute(
                "UPDATE jobs SET status = ?1, error = ?2, pid = NULL, finished_at = ?3,
                                   updated_at = ?3, updated_by = ?4
                 WHERE id = ?5",
                rusqlite::params![status.as_str(), error, at, actor, job.id],
            )?;
            if status != job.status {
                record(
                    &tx,
                    job.id,
                    at,
                    actor,
                    EventKind::Updated,
                    Some("status"),
                    Some(job.status.as_str()),
                    Some(status.as_str()),
                    None,
                )?;
            }
            record(
                &tx,
                job.id,
                at,
                actor,
                EventKind::Note,
                None,
                None,
                None,
                Some(INTERRUPTED),
            )?;
        }
        tx.commit()?;
        Ok(jobs)
    }

    /// Every job with a process behind it: its id and what its owner wants of it.
    pub fn jobs_with_processes(&self) -> Result<Vec<(i64, JobStatus)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, status FROM jobs WHERE pid IS NOT NULL ORDER BY id")?;
        let jobs: Vec<(i64, String)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(jobs
            .into_iter()
            .map(|(id, status)| (id, JobStatus::parse(&status).unwrap_or(JobStatus::Running)))
            .collect())
    }

    /// Removes finished jobs that ended before `at`, their history with them,
    /// and returns their ids: their output files are next.
    pub fn job_delete_finished(&mut self, at: i64) -> Result<Vec<i64>> {
        let tx = self.immediate()?;
        let ids = {
            let mut stmt = tx.prepare(
                "DELETE FROM jobs
                 WHERE status IN ('succeeded', 'failed', 'cancelled') AND pid IS NULL
                   AND COALESCE(finished_at, created_at) < ?1
                 RETURNING id",
            )?;
            stmt.query_map([at], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        tx.commit()?;
        Ok(ids)
    }
}

/// What a job that lost its runner says.
pub(crate) const INTERRUPTED: &str = "interrupted: the job runner stopped before the command ended";

const JOB_COLS: &str = "id, project, title, command, cwd, status, priority, pid, exit_code, error, \
     progress, progress_text, created_at, created_by, updated_at, updated_by, started_at, finished_at";

fn get_job(conn: &Connection, id: i64) -> Result<Option<Job>> {
    Ok(conn
        .query_row(
            &format!("SELECT {JOB_COLS} FROM jobs WHERE id = ?1"),
            [id],
            row_to_job,
        )
        .optional()?)
}

/// The job, if it can still be paused, resumed or cancelled.
fn require_active(conn: &Connection, id: i64) -> Result<Job> {
    let job = get_job(conn, id)?.ok_or_else(|| anyhow::anyhow!("job #{id} not found"))?;
    if job.status.is_finished() {
        bail!("job #{id} is already finished ({})", job.status.as_str());
    }
    Ok(job)
}

/// Moves a job to a status its owner asked for, with the history entry that
/// says who asked.
fn set_status(conn: &Connection, job: &Job, to: JobStatus, actor: &str, at: i64) -> Result<Job> {
    if to == job.status {
        return Ok(job.clone());
    }
    // A job with no process behind it ends the moment it is cancelled; one
    // with a process ends when the runner sees the command exit.
    let finished = (to.is_finished() && job.pid.is_none()).then_some(at);
    conn.execute(
        "UPDATE jobs SET status = ?1, finished_at = COALESCE(finished_at, ?2),
                           updated_at = ?3, updated_by = ?4
         WHERE id = ?5",
        rusqlite::params![to.as_str(), finished, at, actor, job.id],
    )?;
    record(
        conn,
        job.id,
        at,
        actor,
        EventKind::Updated,
        Some("status"),
        Some(job.status.as_str()),
        Some(to.as_str()),
        None,
    )?;
    get_job(conn, job.id)?.ok_or_else(|| anyhow::anyhow!("job #{} vanished", job.id))
}

/// One line of a job's history; it takes the columns of the row it writes.
#[allow(clippy::too_many_arguments)]
fn record(
    conn: &Connection,
    job_id: i64,
    at: i64,
    actor: &str,
    kind: EventKind,
    field: Option<&str>,
    old: Option<&str>,
    new: Option<&str>,
    body: Option<&str>,
) -> Result<()> {
    conn.execute(
        "INSERT INTO job_events (job_id, at, actor, kind, field, old_value, new_value, body)
         VALUES (?1, ?2, ?3, ?4, NULLIF(?5, ''), NULLIF(?6, ''), NULLIF(?7, ''), ?8)",
        rusqlite::params![job_id, at, actor, kind.as_str(), field, old, new, body],
    )?;
    Ok(())
}

fn row_to_job(row: &Row) -> rusqlite::Result<Job> {
    let status: String = row.get(5)?;
    Ok(Job {
        id: row.get(0)?,
        project: row.get(1)?,
        title: row.get(2)?,
        command: row.get(3)?,
        cwd: row.get(4)?,
        status: JobStatus::parse(&status).unwrap_or(JobStatus::Queued),
        priority: Priority::from_level(row.get(6)?),
        pid: row.get(7)?,
        exit_code: row.get(8)?,
        error: row.get(9)?,
        progress: row.get(10)?,
        progress_text: row.get(11)?,
        created_at: row.get(12)?,
        created_by: row.get(13)?,
        updated_at: row.get(14)?,
        updated_by: row.get(15)?,
        started_at: row.get(16)?,
        finished_at: row.get(17)?,
    })
}

fn row_to_job_event(row: &Row) -> rusqlite::Result<JobEvent> {
    let kind: String = row.get(4)?;
    Ok(JobEvent {
        id: row.get(0)?,
        job_id: row.get(1)?,
        at: row.get(2)?,
        actor: row.get(3)?,
        kind: EventKind::parse(&kind).unwrap_or(EventKind::Updated),
        field: row.get(5)?,
        old_value: row.get(6)?,
        new_value: row.get(7)?,
        body: row.get(8)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("jobs.sqlite")).unwrap();
        (dir, store)
    }

    fn new_job(command: &str, priority: Priority) -> NewJob {
        NewJob {
            project: "p".into(),
            title: String::new(),
            command: command.into(),
            cwd: Some("/tmp".into()),
            priority,
            actor: "tester".into(),
        }
    }

    fn add(store: &mut Store, command: &str, priority: Priority) -> Job {
        store.job_insert(new_job(command, priority)).unwrap()
    }

    /// Claims the next job and gives it a process.
    fn start_next(store: &mut Store, pid: i64) -> Job {
        let job = store.job_claim_next("runner", now()).unwrap().unwrap();
        store.job_set_pid(job.id, Some(pid)).unwrap();
        store.job_get(job.id).unwrap().unwrap()
    }

    fn outcome(status: JobStatus, exit_code: i64, note: &str) -> Outcome {
        Outcome {
            status,
            exit_code: Some(exit_code),
            error: None,
            note: note.to_string(),
        }
    }

    /// The job's history, oldest first.
    fn history(store: &Store, id: i64) -> Vec<String> {
        let mut lines: Vec<(i64, String)> = store
            .job_events(id, 100)
            .unwrap()
            .into_iter()
            .map(|event| (event.id, crate::format::describe_event(&event)))
            .collect();
        lines.sort_by_key(|(id, _)| *id);
        lines.into_iter().map(|(_, line)| line).collect()
    }

    fn ids(jobs: &[Job]) -> Vec<i64> {
        jobs.iter().map(|job| job.id).collect()
    }

    #[test]
    fn a_job_is_queued_with_a_history() {
        let (_dir, mut store) = open();
        let job = store
            .job_insert(new_job("  cargo test  ", Priority::High))
            .unwrap();
        assert_eq!(job.status, JobStatus::Queued);
        assert_eq!(
            (job.title.as_str(), job.command.as_str()),
            ("cargo test", "cargo test"),
            "called what it does, unless called otherwise"
        );
        assert_eq!(
            (job.cwd.as_deref(), job.priority),
            (Some("/tmp"), Priority::High)
        );
        assert_eq!(
            (job.created_by.as_str(), job.pid, job.started_at),
            ("tester", None, None)
        );
        assert_eq!(history(&store, job.id), ["created"]);
        assert_eq!(store.job_get(job.id).unwrap(), Some(job.clone()));
        assert_eq!(store.job_get(99).unwrap(), None);

        let named = store
            .job_insert(NewJob {
                title: "  the tests  ".into(),
                ..new_job("cargo test", Priority::Normal)
            })
            .unwrap();
        assert_eq!(
            (named.title.as_str(), named.command.as_str()),
            ("the tests", "cargo test")
        );
        assert!(store.job_insert(new_job("   ", Priority::Normal)).is_err());
        // The project exists from the job on, as it would from a task.
        assert_eq!(store.projects().unwrap()[0].project, "p");
    }

    #[test]
    fn jobs_are_listed_by_what_they_are_doing() {
        let (_dir, mut store) = open();
        let low = add(&mut store, "low", Priority::Low);
        let normal = add(&mut store, "normal", Priority::Normal);
        let urgent = add(&mut store, "urgent", Priority::Urgent);
        // The runner takes the urgent one, whose owner then suspends it.
        assert_eq!(start_next(&mut store, 4242).id, urgent.id);
        store.job_pause(urgent.id, "t").unwrap();
        // Another is held back before it ever starts.
        store.job_pause(low.id, "t").unwrap();
        let mut other = new_job("other", Priority::Normal);
        other.project = "q".into();
        let other = store.job_insert(other).unwrap();

        let every = JobQuery {
            finished_since: Some(i64::MIN),
            ..JobQuery::default()
        };
        assert_eq!(
            ids(&store.job_list(&every).unwrap()),
            [urgent.id, low.id, normal.id, other.id],
            "suspended, held, then queued by priority and age"
        );
        let of = |project: &str| JobQuery {
            project: Some(project.to_string()),
            ..every.clone()
        };
        assert_eq!(ids(&store.job_list(&of("q")).unwrap()), [other.id]);
        assert_eq!(
            ids(&store
                .job_list(&JobQuery {
                    statuses: Some(vec![JobStatus::Paused]),
                    ..every.clone()
                })
                .unwrap()),
            [urgent.id, low.id]
        );
        assert!(
            store
                .job_list(&JobQuery {
                    statuses: Some(Vec::new()),
                    ..every.clone()
                })
                .unwrap()
                .is_empty(),
            "asked for no statuses, got no jobs"
        );
        assert_eq!(
            store
                .job_list(&JobQuery {
                    limit: Some(2),
                    ..every.clone()
                })
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            store.job_counts().unwrap(),
            HashMap::from([(
                "p".to_string(),
                JobCounts {
                    running: 0,
                    paused: 2
                }
            ),])
        );

        // What ended comes last, newest first, and only when asked far enough back.
        store
            .job_finish(
                other.id,
                outcome(JobStatus::Succeeded, 0, "exit code 0"),
                "runner",
            )
            .unwrap();
        store
            .job_finish(
                normal.id,
                outcome(JobStatus::Failed, 1, "exit code 1"),
                "runner",
            )
            .unwrap();
        let hour = JobQuery {
            finished_since: Some(now() - 3600),
            ..JobQuery::default()
        };
        assert_eq!(
            ids(&store.job_list(&hour).unwrap()),
            [urgent.id, low.id, other.id, normal.id],
            "what ended comes last, newest first"
        );
        let none = JobQuery::default();
        assert_eq!(ids(&store.job_list(&none).unwrap()), [urgent.id, low.id]);
        let long_ago = JobQuery {
            finished_since: Some(now() + 1),
            ..JobQuery::default()
        };
        assert_eq!(
            ids(&store.job_list(&long_ago).unwrap()),
            [urgent.id, low.id]
        );
    }

    #[test]
    fn pause_resume_and_cancel_take_the_only_paths_a_job_may_take() {
        let (_dir, mut store) = open();
        let held = add(&mut store, "held", Priority::Normal);
        assert_eq!(
            store.job_pause(held.id, "alice").unwrap().status,
            JobStatus::Paused
        );
        assert_eq!(
            history(&store, held.id),
            ["created", "status: queued → paused"]
        );
        // Held: continuing puts it back in the queue, where it was.
        let released = store.job_resume(held.id, "bob").unwrap();
        assert_eq!((released.status, released.pid), (JobStatus::Queued, None));
        assert_eq!(history(&store, held.id).len(), 3, "each move is one line");
        store.job_pause(held.id, "bob").unwrap();

        // Running: pausing suspends the command, which stays the job's own.
        add(&mut store, "running", Priority::Normal);
        let running = start_next(&mut store, 7);
        assert_ne!(running.id, held.id, "the held one is still held");
        assert_eq!(
            store.job_resume(running.id, "bob").unwrap().status,
            JobStatus::Running,
            "nothing to continue"
        );
        let suspended = store.job_pause(running.id, "bob").unwrap();
        assert_eq!(
            (suspended.status, suspended.pid, suspended.finished_at),
            (JobStatus::Paused, Some(7), None)
        );
        let continued = store.job_resume(running.id, "bob").unwrap();
        assert_eq!(
            (continued.status, continued.pid),
            (JobStatus::Running, Some(7))
        );
        assert_eq!(
            store.job_resume(running.id, "bob").unwrap().updated_at,
            continued.updated_at,
            "continuing twice changes nothing"
        );

        // Cancelling a job with no command behind it ends it then and there.
        let cancelled = store.job_cancel(held.id, "bob").unwrap();
        assert_eq!(cancelled.status, JobStatus::Cancelled);
        assert!(cancelled.finished_at.is_some());
        // Cancelling a running one is a request: the runner ends it.
        let asked = store.job_cancel(running.id, "bob").unwrap();
        assert_eq!((asked.status, asked.pid), (JobStatus::Cancelled, Some(7)));
        assert!(asked.finished_at.is_none(), "not ended yet");
        // A finished job is left alone, and told why.
        for edit in [Store::job_pause, Store::job_resume, Store::job_cancel] {
            let error = edit(&mut store, held.id, "bob").unwrap_err().to_string();
            assert!(error.contains("already finished (cancelled)"), "{error}");
        }
        assert_eq!(
            store.job_cancel(99, "bob").unwrap_err().to_string(),
            "job #99 not found"
        );

        // The runner records how the command ended; the job stays cancelled.
        let ended = store
            .job_finish(
                running.id,
                Outcome {
                    status: JobStatus::Succeeded,
                    exit_code: Some(143),
                    error: Some("terminated by SIGTERM".into()),
                    note: "SIGTERM after 0s".into(),
                },
                "runner",
            )
            .unwrap();
        assert_eq!(
            (
                ended.status,
                ended.exit_code,
                ended.pid,
                ended.error.as_deref()
            ),
            (
                JobStatus::Cancelled,
                Some(143),
                None,
                Some("terminated by SIGTERM")
            )
        );
        assert_eq!(
            history(&store, running.id),
            [
                "created",
                "status: queued → running",
                "status: running → paused",
                "status: paused → running",
                "status: running → cancelled",
                "note: SIGTERM after 0s",
            ]
        );

        // The rule itself: starting and failing a job is the runner's to do.
        assert!(transition(JobStatus::Queued, JobStatus::Running).is_err());
        assert!(transition(JobStatus::Succeeded, JobStatus::Running).is_err());
        assert!(transition(JobStatus::Running, JobStatus::Failed).is_err());
        assert!(transition(JobStatus::Paused, JobStatus::Cancelled).is_ok());
        assert!(transition(JobStatus::Queued, JobStatus::Queued).is_ok());
    }

    #[test]
    fn titles_and_priorities_change_with_a_record() {
        let (_dir, mut store) = open();
        let job = add(&mut store, "sleep 1", Priority::Normal);
        store.job_pause(job.id, "t").unwrap();
        let changed = store
            .job_update(
                job.id,
                &JobPatch {
                    title: Some(" a nap ".into()),
                    priority: Some(Priority::Urgent),
                },
                "alice",
            )
            .unwrap();
        assert_eq!(
            (
                changed.title.as_str(),
                changed.priority,
                changed.updated_by.as_str()
            ),
            ("a nap", Priority::Urgent, "alice")
        );
        assert_eq!(
            history(&store, job.id),
            [
                "created",
                "status: queued → paused",
                "priority: normal → urgent",
                "title: sleep 1 → a nap",
            ]
        );
        store
            .job_update(
                job.id,
                &JobPatch {
                    title: Some("a nap".into()),
                    priority: Some(Priority::Urgent),
                },
                "alice",
            )
            .unwrap();
        assert_eq!(
            history(&store, job.id).len(),
            4,
            "the same values are no change"
        );
        assert!(
            store
                .job_update(
                    job.id,
                    &JobPatch {
                        title: Some("  ".into()),
                        ..JobPatch::default()
                    },
                    "alice"
                )
                .is_err()
        );
        assert_eq!(
            store
                .job_update(99, &JobPatch::default(), "alice")
                .unwrap_err()
                .to_string(),
            "job #99 not found"
        );
        // Once finished, its place in a queue no longer matters; its name still does.
        store.job_cancel(job.id, "t").unwrap();
        let error = store
            .job_update(
                job.id,
                &JobPatch {
                    priority: Some(Priority::Low),
                    ..JobPatch::default()
                },
                "alice",
            )
            .unwrap_err();
        assert!(error.to_string().contains("already finished"), "{error:#}");
        assert_eq!(
            store
                .job_update(
                    job.id,
                    &JobPatch {
                        title: Some("renamed".into()),
                        ..JobPatch::default()
                    },
                    "alice"
                )
                .unwrap()
                .title,
            "renamed"
        );
    }

    #[test]
    fn queueing_tells_how_many_jobs_are_ahead() {
        let (_dir, mut store) = open();
        let queue = |store: &mut Store, command: &str, priority: Priority| {
            store.job_queue(new_job(command, priority)).unwrap().ahead
        };
        // The older ones of the same priority are ahead.
        assert_eq!(queue(&mut store, "a", Priority::Normal), 0);
        assert_eq!(queue(&mut store, "b", Priority::Normal), 1);
        // A higher priority goes before them.
        assert_eq!(queue(&mut store, "c", Priority::Urgent), 0);
        assert_eq!(
            queue(&mut store, "d", Priority::Normal),
            3,
            "the urgent one, and the two older of its own priority"
        );

        // What is running holds a slot; it is not ahead of anything.
        let (first, second) = (start_next(&mut store, 100), start_next(&mut store, 101));
        assert_eq!((first.title.as_str(), second.title.as_str()), ("c", "a"));
        assert_eq!(
            queue(&mut store, "e", Priority::Normal),
            2,
            "b and d are left"
        );
        assert_eq!(queue(&mut store, "f", Priority::Low), 3, "b, d and e");
        // Held back while it waits: it is not ahead of what comes after it.
        let held = store
            .job_queue(new_job("held", Priority::Normal))
            .unwrap()
            .job;
        store.job_pause(held.id, "t").unwrap();
        assert_eq!(queue(&mut store, "g", Priority::Low), 4, "b, d, e and f");

        // The job comes back as it would from job_insert.
        let queued = store.job_queue(new_job("h", Priority::High)).unwrap();
        assert_eq!(queued.ahead, 0);
        assert_eq!(queued.job, store.job_get(queued.job.id).unwrap().unwrap());
    }

    #[test]
    fn the_runner_claims_by_priority_and_records_how_commands_end() {
        let (_dir, mut store) = open();
        let low = add(&mut store, "low", Priority::Low);
        let normal = add(&mut store, "normal", Priority::Normal);
        let first = store.job_claim_next("runner", 100).unwrap().unwrap();
        assert_eq!(first.id, normal.id);
        assert_eq!(
            (first.status, first.started_at, first.updated_by.as_str()),
            (JobStatus::Running, Some(100), "runner")
        );
        assert_eq!(
            store.job_claim_next("runner", 101).unwrap().unwrap().id,
            low.id
        );
        assert_eq!(
            store.job_claim_next("runner", 102).unwrap(),
            None,
            "nothing left to start"
        );
        // Held while it waited: a claim does not take it.
        let later = add(&mut store, "later", Priority::Normal);
        store.job_pause(later.id, "t").unwrap();
        assert_eq!(store.job_claim_next("runner", 103).unwrap(), None);

        let ok = store
            .job_finish(
                normal.id,
                outcome(JobStatus::Succeeded, 0, "exit code 0 after 1s"),
                "runner",
            )
            .unwrap();
        assert_eq!(
            (ok.status, ok.exit_code, ok.pid),
            (JobStatus::Succeeded, Some(0), None)
        );
        assert!(ok.finished_at.is_some());
        let broken = store
            .job_finish(
                low.id,
                Outcome {
                    status: JobStatus::Failed,
                    exit_code: Some(137),
                    error: Some("terminated by SIGKILL".into()),
                    note: "SIGKILL after 0s".into(),
                },
                "runner",
            )
            .unwrap();
        assert_eq!(
            (broken.status, broken.exit_code, broken.error.as_deref()),
            (JobStatus::Failed, Some(137), Some("terminated by SIGKILL"))
        );
        assert_eq!(
            history(&store, low.id),
            [
                "created",
                "status: queued → running",
                "status: running → failed",
                "note: SIGKILL after 0s",
            ]
        );

        // Progress is the command talking, not someone touching the job.
        store.job_resume(later.id, "t").unwrap();
        let before = store.job_get(later.id).unwrap().unwrap();
        store
            .job_set_progress(
                later.id,
                &Progress {
                    percent: Some(45),
                    text: None,
                },
            )
            .unwrap();
        let after = store.job_get(later.id).unwrap().unwrap();
        assert_eq!(
            (after.progress, after.progress_label()),
            (Some(45), "45%".to_string())
        );
        assert_eq!(
            (after.updated_at, after.updated_by.as_str(), after.status),
            (before.updated_at, "t", JobStatus::Queued)
        );
        assert_eq!(history(&store, later.id).len(), 3);
        store
            .job_set_progress(
                later.id,
                &Progress {
                    percent: None,
                    text: Some("3/10".into()),
                },
            )
            .unwrap();
        assert_eq!(
            store.job_get(later.id).unwrap().unwrap().progress_label(),
            "3/10"
        );
    }

    #[test]
    fn jobs_a_dead_runner_left_are_interrupted() {
        let (_dir, mut store) = open();
        add(&mut store, "a", Priority::Normal);
        let running = start_next(&mut store, 11);
        add(&mut store, "b", Priority::Normal);
        let suspended = start_next(&mut store, 12);
        store.job_pause(suspended.id, "t").unwrap();
        add(&mut store, "c", Priority::Normal);
        let stopping = start_next(&mut store, 13);
        store.job_cancel(stopping.id, "t").unwrap();
        let held = add(&mut store, "held", Priority::Normal);
        store.job_pause(held.id, "t").unwrap();
        let queued = add(&mut store, "queued", Priority::Normal);
        assert_eq!(
            store.jobs_awaiting_runner().unwrap(),
            4,
            "all but the held one: the one being stopped still has a process"
        );
        assert_eq!(
            store.jobs_with_processes().unwrap(),
            [
                (running.id, JobStatus::Running),
                (suspended.id, JobStatus::Paused),
                (stopping.id, JobStatus::Cancelled)
            ]
        );

        let lost = store.jobs_interrupted("runner", 500).unwrap();
        assert_eq!(
            lost.iter().map(|job| (job.id, job.pid)).collect::<Vec<_>>(),
            [
                (running.id, Some(11)),
                (suspended.id, Some(12)),
                (stopping.id, Some(13))
            ],
            "handed back with their processes, to be ended"
        );
        let failed = store.job_get(running.id).unwrap().unwrap();
        assert_eq!(
            (
                failed.status,
                failed.pid,
                failed.finished_at,
                failed.updated_by.as_str()
            ),
            (JobStatus::Failed, None, Some(500), "runner")
        );
        assert_eq!(failed.error.as_deref(), Some(INTERRUPTED));
        assert_eq!(
            history(&store, running.id).pop().unwrap(),
            format!("note: {INTERRUPTED}")
        );
        assert_eq!(
            store.job_get(suspended.id).unwrap().unwrap().status,
            JobStatus::Failed
        );
        let cancelled = store.job_get(stopping.id).unwrap().unwrap();
        assert_eq!(
            (cancelled.status, cancelled.pid, cancelled.finished_at),
            (JobStatus::Cancelled, None, Some(500)),
            "cancelled on request is how it ended, whatever happened since"
        );
        let held = store.job_get(held.id).unwrap().unwrap();
        assert_eq!(
            (held.status, held.finished_at),
            (JobStatus::Paused, None),
            "never started"
        );
        assert_eq!(
            store.job_get(queued.id).unwrap().unwrap().status,
            JobStatus::Queued,
            "still waiting its turn"
        );
        assert_eq!(store.jobs_awaiting_runner().unwrap(), 1);
        assert!(store.jobs_interrupted("runner", 501).unwrap().is_empty());
    }

    #[test]
    fn slots_cleaning_up_and_counts() {
        let (_dir, mut store) = open();
        assert_eq!(store.job_slots(), DEFAULT_SLOTS);
        store.set_job_slots(5).unwrap();
        assert_eq!(store.job_slots(), 5, "kept, so every runner agrees");
        store.meta_set("job_slots", "0").unwrap();
        assert_eq!(store.job_slots(), DEFAULT_SLOTS, "nonsense falls back");
        assert!(store.set_job_slots(0).is_err());
        assert!(store.set_job_slots(65).is_err());

        add(&mut store, "first", Priority::Normal);
        let running = start_next(&mut store, 21);
        let paused = add(&mut store, "paused", Priority::Normal);
        store.job_pause(paused.id, "t").unwrap();
        let mut elsewhere = new_job("elsewhere", Priority::Normal);
        elsewhere.project = "q".into();
        let elsewhere_id = store.job_insert(elsewhere).unwrap().id;
        assert_eq!(start_next(&mut store, 22).id, elsewhere_id);
        assert_eq!(
            store.job_counts().unwrap(),
            HashMap::from([
                (
                    "p".to_string(),
                    JobCounts {
                        running: 1,
                        paused: 1,
                    }
                ),
                (
                    "q".to_string(),
                    JobCounts {
                        running: 1,
                        paused: 0,
                    }
                ),
            ])
        );

        store
            .job_finish(
                running.id,
                outcome(JobStatus::Succeeded, 0, "exit code 0"),
                "runner",
            )
            .unwrap();
        store
            .job_finish(
                elsewhere_id,
                outcome(JobStatus::Failed, 2, "exit code 2"),
                "runner",
            )
            .unwrap();
        assert_eq!(
            store.job_delete_finished(1000).unwrap(),
            Vec::<i64>::new(),
            "ended just now: kept"
        );
        store
            .conn
            .execute(
                "UPDATE jobs SET finished_at = 10 WHERE id = ?1",
                [running.id],
            )
            .unwrap();
        assert_eq!(store.job_delete_finished(5).unwrap(), Vec::<i64>::new());
        assert_eq!(store.job_delete_finished(100).unwrap(), [running.id]);
        assert_eq!(store.job_get(running.id).unwrap(), None);
        assert!(
            store.job_events(running.id, 10).unwrap().is_empty(),
            "the history goes with the job"
        );
        assert_eq!(
            store.job_get(paused.id).unwrap().unwrap().status,
            JobStatus::Paused
        );
        assert_eq!(
            store.job_get(elsewhere_id).unwrap().unwrap().status,
            JobStatus::Failed
        );
        assert_eq!(
            store.job_events(elsewhere_id, 10).unwrap().len(),
            4,
            "created, started, ended, and the note saying how"
        );
    }
}
