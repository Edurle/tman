//! SQLite storage: schema, migrations, queries and the append-only event log.
//!
//! Every mutation runs in one IMMEDIATE transaction together with the events
//! it produces, so a concurrent reader (another agent, the GUI) never sees a
//! task change without its history entry. WAL mode lets those readers proceed
//! while a writer holds the lock.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context as _, Result, bail};
use rusqlite::{
    Connection, OptionalExtension, Row, Transaction, TransactionBehavior, types::Value as DbValue,
};

use crate::jobs::{JOB_EVENTS_TABLE, JOBS_INDEXES, JOBS_TABLE};
use crate::model::*;

const SCHEMA_VERSION: i32 = 5;

/// Column order of `tasks`, shared by the table definition, `TASK_COLS` and `row_to_task`.
const TASKS_TABLE: &str = r#"
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    project     TEXT NOT NULL,
    workdir     TEXT,
    parent_id   INTEGER REFERENCES tasks(id),
    title       TEXT NOT NULL CHECK (length(trim(title)) > 0),
    description TEXT NOT NULL DEFAULT '',
    status      TEXT NOT NULL DEFAULT 'todo'
                CHECK (status IN ('todo', 'doing', 'blocked', 'break', 'done', 'cancelled')),
    priority    INTEGER NOT NULL DEFAULT 1 CHECK (priority BETWEEN 0 AND 3),
    assignee    TEXT,
    tags        TEXT NOT NULL DEFAULT '[]',
    due_at      INTEGER,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL,
    created_by  TEXT NOT NULL,
    updated_by  TEXT NOT NULL,
    deleted_at  INTEGER
"#;

const TASKS_INDEXES: &str = "
CREATE INDEX tasks_project_status ON tasks(project, status) WHERE deleted_at IS NULL;
CREATE INDEX tasks_parent ON tasks(parent_id);
";

/// v3: a row per project. Tasks refer to it by name.
const PROJECTS_TABLE: &str = r#"
    name        TEXT PRIMARY KEY CHECK (length(trim(name)) > 0),
    description TEXT NOT NULL DEFAULT '',
    created_at  INTEGER NOT NULL,
    created_by  TEXT NOT NULL
"#;

/// v4: the directories of a project, in the order they were attached:
/// related repositories, resource directories, worktrees. A directory belongs
/// to one project at most, so the current directory means at most one project.
const PROJECT_DIRS_TABLE: &str = r#"
    project TEXT NOT NULL REFERENCES projects(name) ON UPDATE CASCADE ON DELETE CASCADE,
    dir     TEXT NOT NULL PRIMARY KEY
"#;

/// `projects` as v3 shipped it, with room for a single directory.
const PROJECTS_TABLE_AS_SHIPPED_IN_V3: &str = "
    name        TEXT PRIMARY KEY CHECK (length(trim(name)) > 0),
    description TEXT NOT NULL DEFAULT '',
    workdir     TEXT,
    created_at  INTEGER NOT NULL,
    created_by  TEXT NOT NULL";

const EVENTS_AND_META: &str = r#"
CREATE TABLE events (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id    INTEGER NOT NULL REFERENCES tasks(id),
    at         INTEGER NOT NULL,
    actor      TEXT NOT NULL,
    kind       TEXT NOT NULL
               CHECK (kind IN ('created', 'updated', 'note', 'deleted', 'restored')),
    field      TEXT,
    old_value  TEXT,
    new_value  TEXT,
    body       TEXT
);
CREATE INDEX events_task ON events(task_id, id);
CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
"#;

/// v2 → v3: projects become rows, one for every project a task refers to,
/// dated and signed like the earliest task that named it.
fn migrate_2_to_3() -> String {
    format!(
        "CREATE TABLE projects ({PROJECTS_TABLE_AS_SHIPPED_IN_V3});
         INSERT INTO projects (name, created_at, created_by)
             SELECT project, MIN(created_at), MIN(created_by) FROM tasks GROUP BY project;"
    )
}

/// v3 → v4: a project has any number of directories, kept in a table of their
/// own; the one directory v3 allowed becomes its first row.
fn migrate_3_to_4() -> String {
    format!(
        "CREATE TABLE project_dirs ({PROJECT_DIRS_TABLE});
         INSERT INTO project_dirs (project, dir)
             SELECT name, workdir FROM projects WHERE workdir IS NOT NULL;
         CREATE TABLE projects_v4 ({PROJECTS_TABLE});
         INSERT INTO projects_v4 (name, description, created_at, created_by)
             SELECT name, description, created_at, created_by FROM projects;
         DROP TABLE projects;
         ALTER TABLE projects_v4 RENAME TO projects;"
    )
}

/// v4 → v5: background jobs, with a history of their own. New tables only,
/// so nothing is rebuilt.
fn migrate_4_to_5() -> String {
    format!(
        "CREATE TABLE jobs ({JOBS_TABLE});\
         CREATE TABLE job_events ({JOB_EVENTS_TABLE});{JOBS_INDEXES}"
    )
}

/// v1 → v2: a `workdir` per task, the `break` status and a `meta` table. The
/// status list lives in a CHECK constraint, which SQLite cannot alter, so the
/// table is rebuilt and its rows copied over.
fn migrate_1_to_2() -> String {
    format!(
        "CREATE TABLE tasks_v2 ({TASKS_TABLE});
         INSERT INTO tasks_v2 ({TASK_COLS})
             SELECT id, project, NULL, parent_id, title, description, status, priority, assignee,
                    tags, due_at, created_at, updated_at, created_by, updated_by, deleted_at
             FROM tasks;
         DROP TABLE tasks;
         ALTER TABLE tasks_v2 RENAME TO tasks;
         {TASKS_INDEXES}
         CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);"
    )
}

const TASK_COLS: &str = "id, project, workdir, parent_id, title, description, status, priority, \
     assignee, tags, due_at, created_at, updated_at, created_by, updated_by, deleted_at";
const EVENT_COLS: &str =
    "e.id, e.task_id, e.at, e.actor, e.kind, e.field, e.old_value, e.new_value, e.body";

/// How long a writer waits for a competing writer's lock before failing.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

pub struct Store {
    pub(crate) conn: Connection,
}

/// Values for a new task. `project` is ignored (inherited from the parent) when `parent_id` is set.
#[derive(Debug, Clone)]
pub struct NewTask {
    pub project: String,
    /// Directory whose file activity stands for work on the task.
    pub workdir: Option<String>,
    pub parent_id: Option<i64>,
    pub title: String,
    pub description: String,
    pub status: Status,
    pub priority: Priority,
    pub assignee: Option<String>,
    pub tags: Vec<String>,
    pub due_at: Option<i64>,
    pub actor: String,
}

/// A partial edit. Plain `Option` fields replace the value when `Some`;
/// `Option<Option<_>>` fields distinguish "leave alone" from "clear".
#[derive(Debug, Clone, Default)]
pub struct TaskPatch {
    pub title: Option<String>,
    /// Empty string clears the description.
    pub description: Option<String>,
    pub status: Option<Status>,
    pub priority: Option<Priority>,
    /// `Some(None)` unassigns.
    pub assignee: Option<Option<String>>,
    /// `Some(None)` forgets the working directory.
    pub workdir: Option<Option<String>>,
    /// `Some(None)` makes the task top-level.
    pub parent_id: Option<Option<i64>>,
    /// `Some(None)` removes the due date.
    pub due_at: Option<Option<i64>>,
    pub tags: Option<TagEdit>,
    /// Progress note recorded in the same transaction as the changes.
    pub note: Option<String>,
    /// Moves the task, with its subtasks, to another project.
    pub project: Option<String>,
}

/// A partial edit of a project, with the same `Option` conventions as [`TaskPatch`].
#[derive(Debug, Clone, Default)]
pub struct ProjectPatch {
    /// Empty string clears the description.
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TagEdit {
    Replace(Vec<String>),
    Add(Vec<String>),
    Remove(Vec<String>),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ParentFilter {
    #[default]
    Any,
    TopLevel,
    ChildrenOf(i64),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DeletedFilter {
    #[default]
    Exclude,
    Only,
}

#[derive(Debug, Clone, Default)]
pub struct Query {
    pub project: Option<String>,
    /// `None` matches every status.
    pub statuses: Option<Vec<Status>>,
    pub assignee: Option<String>,
    pub tag: Option<String>,
    /// Case-insensitive (ASCII) substring match on title and description.
    pub text: Option<String>,
    pub parent: ParentFilter,
    pub deleted: DeletedFilter,
    pub limit: Option<usize>,
}

/// Trims, drops empties and removes duplicates while keeping order.
pub fn normalize_tags(tags: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for tag in tags {
        let tag = tag.trim();
        if !tag.is_empty() && !out.iter().any(|t| t == tag) {
            out.push(tag.to_string());
        }
    }
    out
}

struct Change {
    field: &'static str,
    old: String,
    new: String,
}

impl Store {
    /// Opens (creating if needed) the database at `path` and brings its schema up to date.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent()
            && !dir.as_os_str().is_empty()
        {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("create directory {}", dir.display()))?;
        }
        let conn =
            Connection::open(path).with_context(|| format!("open database {}", path.display()))?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        // execute_batch rather than pragma_update: some pragmas return a row, some don't.
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;",
        )
        .context("configure database")?;
        let mut store = Self { conn };
        store.migrate()?;
        Ok(store)
    }

    fn migrate(&mut self) -> Result<()> {
        let version: i32 = self
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version == SCHEMA_VERSION {
            return Ok(());
        }
        if version == 0 {
            let tx = self.conn.transaction()?;
            tx.execute_batch(&format!(
                "CREATE TABLE tasks ({TASKS_TABLE});{TASKS_INDEXES}{EVENTS_AND_META}\
                 CREATE TABLE projects ({PROJECTS_TABLE});\
                 CREATE TABLE project_dirs ({PROJECT_DIRS_TABLE});\
                 CREATE TABLE jobs ({JOBS_TABLE});\
                 CREATE TABLE job_events ({JOB_EVENTS_TABLE});{JOBS_INDEXES}"
            ))
            .context("create schema")?;
            set_schema_version(&tx, SCHEMA_VERSION)?;
            return tx.commit().map_err(Into::into);
        }
        if version > SCHEMA_VERSION {
            bail!(
                "database schema is version {version}, newer than this tman understands \
                 (version {SCHEMA_VERSION}); upgrade tman"
            );
        }
        self.migrate_from(version)
    }

    /// Brings a database of schema `version` up to date, one step at a time.
    fn migrate_from(&mut self, version: i32) -> Result<()> {
        // A step rebuilds `tasks`, a table others reference. SQLite forbids
        // dropping it with foreign keys on, and that pragma is a no-op inside
        // a transaction, so it is toggled around the whole migration.
        self.conn.execute_batch("PRAGMA foreign_keys = OFF")?;
        let migrated = (|| -> Result<()> {
            let tx = self.conn.transaction()?;
            if version < 2 {
                tx.execute_batch(&migrate_1_to_2())
                    .context("migrate schema to version 2")?;
            }
            if version < 3 {
                tx.execute_batch(&migrate_2_to_3())
                    .context("migrate schema to version 3")?;
            }
            if version < 4 {
                tx.execute_batch(&migrate_3_to_4())
                    .context("migrate schema to version 4")?;
            }
            if version < 5 {
                tx.execute_batch(&migrate_4_to_5())
                    .context("migrate schema to version 5")?;
            }
            set_schema_version(&tx, SCHEMA_VERSION)?;
            tx.commit()?;
            Ok(())
        })();
        self.conn.execute_batch("PRAGMA foreign_keys = ON")?;
        migrated?;
        let broken: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
                    row.get(0)
                })?;
        if broken > 0 {
            bail!("migration left {broken} broken references between events and tasks");
        }
        Ok(())
    }

    pub(crate) fn immediate(&mut self) -> Result<Transaction<'_>> {
        Ok(self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?)
    }

    /// Fetches a task by id, deleted or not. Unknown ids give `None`.
    pub fn get(&self, id: i64) -> Result<Option<Task>> {
        get(&self.conn, id)
    }

    pub fn list(&self, query: &Query) -> Result<Vec<Task>> {
        let mut sql = format!("SELECT {TASK_COLS} FROM tasks WHERE 1 = 1");
        let mut binds: Vec<DbValue> = Vec::new();

        match query.deleted {
            DeletedFilter::Exclude => sql.push_str(" AND deleted_at IS NULL"),
            DeletedFilter::Only => sql.push_str(" AND deleted_at IS NOT NULL"),
        }
        if let Some(project) = &query.project {
            sql.push_str(" AND project = ?");
            binds.push(DbValue::Text(project.clone()));
        }
        if let Some(statuses) = &query.statuses {
            sql.push_str(" AND status IN (");
            sql.push_str(&vec!["?"; statuses.len()].join(","));
            sql.push(')');
            binds.extend(
                statuses
                    .iter()
                    .map(|s| DbValue::Text(s.as_str().to_string())),
            );
        }
        if let Some(assignee) = &query.assignee {
            sql.push_str(" AND assignee = ?");
            binds.push(DbValue::Text(assignee.clone()));
        }
        if let Some(tag) = &query.tag {
            sql.push_str(" AND EXISTS (SELECT 1 FROM json_each(tags) WHERE json_each.value = ?)");
            binds.push(DbValue::Text(tag.clone()));
        }
        if let Some(text) = &query.text {
            let pattern = format!("%{}%", escape_like(text));
            sql.push_str(" AND (title LIKE ? ESCAPE '\\' OR description LIKE ? ESCAPE '\\')");
            binds.push(pattern.clone().into());
            binds.push(pattern.into());
        }
        match query.parent {
            ParentFilter::Any => {}
            ParentFilter::TopLevel => sql.push_str(" AND parent_id IS NULL"),
            ParentFilter::ChildrenOf(id) => {
                sql.push_str(" AND parent_id = ?");
                binds.push(id.into());
            }
        }
        sql.push_str(
            " ORDER BY CASE status WHEN 'blocked' THEN 0 WHEN 'break' THEN 1 WHEN 'doing' THEN 2 \
             WHEN 'todo' THEN 3 WHEN 'done' THEN 4 ELSE 5 END, priority DESC, id",
        );
        if let Some(limit) = query.limit {
            sql.push_str(" LIMIT ?");
            binds.push((limit as i64).into());
        }

        let mut stmt = self.conn.prepare(&sql)?;
        let tasks = stmt
            .query_map(rusqlite::params_from_iter(binds), row_to_task)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        attach_child_stats(&self.conn, tasks)
    }

    pub fn insert(&mut self, input: NewTask) -> Result<Task> {
        let title = input.title.trim();
        if title.is_empty() {
            bail!("task title must not be empty");
        }
        let tx = self.immediate()?;
        let (project, parent_id) = match input.parent_id {
            Some(parent_id) => {
                check_parent(&tx, None, parent_id)?;
                (
                    get(&tx, parent_id)?
                        .map(|p| p.project)
                        .unwrap_or(input.project),
                    Some(parent_id),
                )
            }
            None => (input.project, None),
        };
        ensure_project(&tx, &project, &input.actor)?;
        let now = now();
        let tags = normalize_tags(input.tags);
        tx.execute(
            "INSERT INTO tasks (project, workdir, parent_id, title, description, status, priority,
                                 assignee, tags, due_at, created_at, updated_at, created_by, updated_by)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11, ?12, ?12)",
            rusqlite::params![
                project,
                input.workdir.and_then(blank_to_none),
                parent_id,
                title,
                input.description.trim(),
                input.status.as_str(),
                input.priority.level(),
                input.assignee.and_then(blank_to_none),
                serde_json::to_string(&tags)?,
                input.due_at,
                now,
                input.actor,
            ],
        )?;
        let id = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO events (task_id, at, actor, kind, body) VALUES (?1, ?2, ?3, 'created', ?4)",
            rusqlite::params![id, now, input.actor, title],
        )?;
        let task =
            get(&tx, id)?.ok_or_else(|| anyhow::anyhow!("task #{id} vanished after insert"))?;
        tx.commit()?;
        Ok(task)
    }

    /// Applies `patch`, recording one event per field that actually changes.
    /// A patch that changes nothing is a no-op and leaves `updated_at` alone.
    pub fn update(&mut self, id: i64, patch: &TaskPatch, actor: &str) -> Result<Task> {
        let tx = self.immediate()?;
        let task = require_live(&tx, id)?;
        let task = apply_patch(&tx, &task, patch, actor)?;
        tx.commit()?;
        Ok(task)
    }

    /// Assigns the task to `actor` and moves it from todo/blocked to doing.
    /// Refuses to take a task someone else holds unless `force` is set.
    pub fn claim(&mut self, id: i64, actor: &str, force: bool) -> Result<Task> {
        let tx = self.immediate()?;
        let task = require_live(&tx, id)?;
        if let (Some(owner), false) = (task.assignee.as_deref(), force)
            && owner != actor
        {
            bail!("task #{id} is already assigned to {owner} (use --force to take it over)");
        }
        let mut patch = TaskPatch {
            assignee: Some(Some(actor.to_string())),
            ..TaskPatch::default()
        };
        if matches!(task.status, Status::Todo | Status::Blocked) {
            patch.status = Some(Status::Doing);
        }
        let task = apply_patch(&tx, &task, &patch, actor)?;
        tx.commit()?;
        Ok(task)
    }

    /// A status change made by the interruption scanner, with a note saying
    /// why. Unlike [`Store::update`] it leaves `updated_at` and `updated_by`
    /// alone: the scanner only reports on the task, which is not activity, and
    /// quiet time is measured from the last update.
    pub fn scan_status(
        &mut self,
        id: i64,
        status: Status,
        note: &str,
        actor: &str,
    ) -> Result<Task> {
        let tx = self.immediate()?;
        let task = require_live(&tx, id)?;
        let task = apply_scan(&tx, &task, status, note, actor)?;
        tx.commit()?;
        Ok(task)
    }

    /// Appends a progress note and refreshes `updated_at` so the task surfaces as recently active.
    pub fn add_note(&mut self, id: i64, actor: &str, body: &str) -> Result<Event> {
        let body = body.trim();
        if body.is_empty() {
            bail!("note must not be empty");
        }
        let tx = self.immediate()?;
        require_live(&tx, id)?;
        let event = insert_note(&tx, id, actor, body, now())?;
        tx.execute(
            "UPDATE tasks SET updated_at = ?1, updated_by = ?2 WHERE id = ?3",
            rusqlite::params![event.at, actor, id],
        )?;
        tx.commit()?;
        Ok(event)
    }

    /// Soft-deletes the task and its not-yet-deleted descendants. Returns what was deleted.
    pub fn delete(&mut self, id: i64, actor: &str) -> Result<Vec<Task>> {
        let tx = self.immediate()?;
        let task = require(&tx, id)?;
        if task.deleted_at.is_some() {
            bail!("task #{id} is already deleted");
        }
        let now = now();
        let mut deleted = Vec::new();
        for task_id in subtree(&tx, id)? {
            let changed = tx.execute(
                "UPDATE tasks SET deleted_at = ?1, updated_at = ?1, updated_by = ?2
                 WHERE id = ?3 AND deleted_at IS NULL",
                rusqlite::params![now, actor, task_id],
            )?;
            if changed > 0 {
                tx.execute(
                    "INSERT INTO events (task_id, at, actor, kind) VALUES (?1, ?2, ?3, 'deleted')",
                    rusqlite::params![task_id, now, actor],
                )?;
                deleted.push(get(&tx, task_id)?.unwrap());
            }
        }
        tx.commit()?;
        Ok(deleted)
    }

    /// Restores the task and the descendants deleted along with it. If the task's own
    /// parent is still deleted, the task is detached so it is visible again.
    pub fn restore(&mut self, id: i64, actor: &str) -> Result<Vec<Task>> {
        let tx = self.immediate()?;
        let task = require(&tx, id)?;
        if task.deleted_at.is_none() {
            bail!("task #{id} is not deleted");
        }
        let now = now();
        let mut restored = Vec::new();
        for task_id in subtree(&tx, id)? {
            let changed = tx.execute(
                "UPDATE tasks SET deleted_at = NULL, updated_at = ?1, updated_by = ?2
                 WHERE id = ?3 AND deleted_at IS NOT NULL",
                rusqlite::params![now, actor, task_id],
            )?;
            if changed > 0 {
                tx.execute(
                    "INSERT INTO events (task_id, at, actor, kind) VALUES (?1, ?2, ?3, 'restored')",
                    rusqlite::params![task_id, now, actor],
                )?;
                restored.push(get(&tx, task_id)?.unwrap());
            }
        }
        let orphaned = match task.parent_id {
            Some(parent_id) => get(&tx, parent_id)?.is_some_and(|p| p.deleted_at.is_some()),
            None => false,
        };
        if orphaned {
            tx.execute(
                "UPDATE tasks SET parent_id = NULL WHERE id = ?1",
                rusqlite::params![id],
            )?;
            tx.execute(
                "INSERT INTO events (task_id, at, actor, kind, field, old_value)
                 VALUES (?1, ?2, ?3, 'updated', 'parent_id', ?4)",
                rusqlite::params![id, now, actor, task.parent_id.unwrap().to_string()],
            )?;
            restored[0] = get(&tx, id)?.unwrap();
        }
        tx.commit()?;
        Ok(restored)
    }

    /// History, newest first. Filter by task, by project (of the task), or neither.
    pub fn events(
        &self,
        task_id: Option<i64>,
        project: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Event>> {
        let mut sql = format!(
            "SELECT {EVENT_COLS} FROM events e JOIN tasks t ON t.id = e.task_id WHERE 1 = 1"
        );
        let mut binds: Vec<DbValue> = Vec::new();
        if let Some(task_id) = task_id {
            sql.push_str(" AND e.task_id = ?");
            binds.push(task_id.into());
        }
        if let Some(project) = project {
            sql.push_str(" AND t.project = ?");
            binds.push(DbValue::Text(project.to_string()));
        }
        sql.push_str(" ORDER BY e.id DESC LIMIT ?");
        binds.push((limit as i64).into());
        let mut stmt = self.conn.prepare(&sql)?;
        let events = stmt
            .query_map(rusqlite::params_from_iter(binds), row_to_event)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(events)
    }

    /// Moves a task's `updated_at`, so tests can simulate the passage of time.
    #[cfg(test)]
    pub(crate) fn set_updated_at(&mut self, id: i64, at: i64) {
        self.conn
            .execute(
                "UPDATE tasks SET updated_at = ?1 WHERE id = ?2",
                rusqlite::params![at, id],
            )
            .unwrap();
    }

    /// Bookkeeping value, e.g. when the scanner last ran.
    pub fn meta_get(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| {
                row.get(0)
            })
            .optional()?)
    }

    pub fn meta_set(&mut self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            rusqlite::params![key, value],
        )?;
        Ok(())
    }

    /// The most recent status change of a task, if its status was ever changed.
    pub fn last_status_event(&self, task_id: i64) -> Result<Option<Event>> {
        Ok(self
            .conn
            .query_row(
                &format!(
                    "SELECT {EVENT_COLS} FROM events e
                     WHERE e.task_id = ?1 AND e.field = 'status' ORDER BY e.id DESC LIMIT 1"
                ),
                [task_id],
                row_to_event,
            )
            .optional()?)
    }

    /// The projects with the counts of their live tasks, busiest first. A
    /// project exists from the moment it is added or a task names it, with or
    /// without tasks.
    pub fn projects(&self) -> Result<Vec<ProjectSummary>> {
        project_summaries(&self.conn, None)
    }

    /// Creates a project. Tasks name their project, so the name is the key,
    /// and a task put into an unknown project creates it on the spot; `add`
    /// is for doing that ahead of time, with a description and directories.
    /// A directory already belonging to another project is refused.
    pub fn project_add(
        &mut self,
        name: &str,
        description: &str,
        dirs: &[String],
        actor: &str,
    ) -> Result<ProjectSummary> {
        let name = project_name(name)?;
        let tx = self.immediate()?;
        if find_project(&tx, &name)? {
            bail!("project '{name}' already exists; `tman project set` changes it");
        }
        tx.execute(
            "INSERT INTO projects (name, description, created_at, created_by)
             VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![name, description.trim(), now(), actor],
        )?;
        attach_dirs(&tx, &name, dirs)?;
        let project = one(project_summaries(&tx, Some(&name))?, &name)?;
        tx.commit()?;
        Ok(project)
    }

    /// Changes a project's description.
    pub fn project_set(&mut self, name: &str, patch: &ProjectPatch) -> Result<ProjectSummary> {
        let name = project_name(name)?;
        let tx = self.immediate()?;
        require_project(&tx, &name)?;
        if let Some(description) = &patch.description {
            tx.execute(
                "UPDATE projects SET description = ?1 WHERE name = ?2",
                rusqlite::params![description.trim(), name],
            )?;
        }
        let project = one(project_summaries(&tx, Some(&name))?, &name)?;
        tx.commit()?;
        Ok(project)
    }

    /// Attaches directories to an project. One already attached to this
    /// project is left as it is; one attached to another is refused.
    pub fn project_dirs_add(&mut self, name: &str, dirs: &[String]) -> Result<ProjectSummary> {
        let name = project_name(name)?;
        let tx = self.immediate()?;
        require_project(&tx, &name)?;
        attach_dirs(&tx, &name, dirs)?;
        let project = one(project_summaries(&tx, Some(&name))?, &name)?;
        tx.commit()?;
        Ok(project)
    }

    /// Detaches directories from a project. A directory that is not attached
    /// to it is an error, so a mistyped path does not pass for success.
    pub fn project_dirs_remove(&mut self, name: &str, dirs: &[String]) -> Result<ProjectSummary> {
        let name = project_name(name)?;
        let tx = self.immediate()?;
        require_project(&tx, &name)?;
        let mut missing = Vec::new();
        for dir in normalize_dirs(dirs) {
            let removed = tx.execute(
                "DELETE FROM project_dirs WHERE project = ?1 AND dir = ?2",
                rusqlite::params![name, dir],
            )?;
            if removed == 0 {
                missing.push(dir);
            }
        }
        if !missing.is_empty() {
            bail!("not attached to project {name}: {}", missing.join(", "));
        }
        let project = one(project_summaries(&tx, Some(&name))?, &name)?;
        tx.commit()?;
        Ok(project)
    }

    /// Renames a project; its tasks follow.
    pub fn project_rename(
        &mut self,
        name: &str,
        new_name: &str,
        actor: &str,
    ) -> Result<ProjectSummary> {
        let (name, new_name) = (project_name(name)?, project_name(new_name)?);
        let tx = self.immediate()?;
        require_project(&tx, &name)?;
        if find_project(&tx, &new_name)? && new_name != name {
            bail!("project '{new_name}' already exists");
        }
        if new_name != name {
            tx.execute(
                "UPDATE projects SET name = ?1 WHERE name = ?2",
                rusqlite::params![new_name, name],
            )?;
            refile(&tx, &name, &new_name, actor)?;
        }
        let project = one(project_summaries(&tx, Some(&new_name))?, &new_name)?;
        tx.commit()?;
        Ok(project)
    }

    /// Removes a project. Its tasks are never left without one: a project
    /// that still has any refuses to go until they are given `move_to`.
    /// Returns how many tasks were moved.
    pub fn project_remove(
        &mut self,
        name: &str,
        move_to: Option<&str>,
        actor: &str,
    ) -> Result<usize> {
        let name = project_name(name)?;
        let tx = self.immediate()?;
        require_project(&tx, &name)?;
        let tasks: i64 = tx.query_row(
            "SELECT COUNT(*) FROM tasks WHERE project = ?1",
            [&name],
            |row| row.get(0),
        )?;
        if tasks > 0 {
            match move_to {
                None => bail!(
                    "project '{name}' still has {tasks} task(s); pass --to NAME to move them \
                     there, or --force to send them to _default"
                ),
                Some(to) if to.trim() == name => bail!("--to must name another project"),
                Some(to) => {
                    refile(&tx, &name, &project_name(to)?, actor)?;
                }
            }
        }
        tx.execute("DELETE FROM projects WHERE name = ?1", [&name])?;
        tx.commit()?;
        Ok(tasks.max(0) as usize)
    }

    /// `(directory, project)` for every directory attached to a project.
    pub fn project_dirs(&self) -> Result<Vec<(PathBuf, String)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT dir, project FROM project_dirs ORDER BY rowid")?;
        let dirs = stmt
            .query_map([], |row| {
                Ok((PathBuf::from(row.get::<_, String>(0)?), row.get(1)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(dirs)
    }
}

fn one(projects: Vec<ProjectSummary>, name: &str) -> Result<ProjectSummary> {
    projects
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("project '{name}' vanished"))
}

fn set_schema_version(tx: &Transaction, version: i32) -> Result<()> {
    tx.execute_batch(&format!("PRAGMA user_version = {version}"))?;
    Ok(())
}

fn blank_to_none(value: String) -> Option<String> {
    match value.trim() {
        "" => None,
        v => Some(v.to_string()),
    }
}

fn escape_like(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

fn get(conn: &Connection, id: i64) -> Result<Option<Task>> {
    let task = conn
        .query_row(
            &format!("SELECT {TASK_COLS} FROM tasks WHERE id = ?1"),
            [id],
            row_to_task,
        )
        .optional()?;
    Ok(task.map(|mut t| {
        t.children = child_stats(conn, t.id).ok().flatten();
        t
    }))
}

fn require(conn: &Connection, id: i64) -> Result<Task> {
    get(conn, id)?.ok_or_else(|| anyhow::anyhow!("task #{id} not found"))
}

fn require_live(conn: &Connection, id: i64) -> Result<Task> {
    let task = require(conn, id)?;
    if task.deleted_at.is_some() {
        bail!("task #{id} is deleted (use `restore {id}` to bring it back)");
    }
    Ok(task)
}

/// `subject` is the task being re-parented, or `None` for a task not created yet.
fn check_parent(conn: &Connection, subject: Option<i64>, parent_id: i64) -> Result<()> {
    if subject == Some(parent_id) {
        bail!("task #{parent_id} cannot be its own parent");
    }
    let parent =
        require_live(conn, parent_id).map_err(|e| anyhow::anyhow!("invalid parent: {e}"))?;
    // Walk up from the new parent; meeting the subject means we'd close a cycle.
    if let Some(subject) = subject {
        let mut cursor = parent.id;
        while let Some(next) = get(conn, cursor)?.and_then(|t| t.parent_id) {
            if next == subject {
                bail!("task #{subject} cannot go under its own descendant #{parent_id}");
            }
            cursor = next;
        }
    }
    Ok(())
}

/// Collects the column assignments and history records of one edit.
#[derive(Default)]
struct PatchBuilder {
    sets: Vec<&'static str>,
    binds: Vec<DbValue>,
    changes: Vec<Change>,
}

impl PatchBuilder {
    fn push(&mut self, column: &'static str, old: String, new: String, value: DbValue) {
        self.sets.push(column);
        self.binds.push(value);
        self.changes.push(Change {
            field: column,
            old,
            new,
        });
    }

    fn is_empty(&self) -> bool {
        self.sets.is_empty()
    }
}

/// Applies `patch` to `task` within `conn`'s transaction: one column assignment
/// and one history event per field that actually changes, plus an optional note.
fn apply_patch(conn: &Connection, task: &Task, patch: &TaskPatch, actor: &str) -> Result<Task> {
    let mut edit = PatchBuilder::default();
    let text = |value: &str| DbValue::Text(value.to_string());

    if let Some(title) = patch.title.as_deref().map(str::trim) {
        if title.is_empty() {
            bail!("task title must not be empty");
        }
        if title != task.title {
            edit.push("title", task.title.clone(), title.to_string(), text(title));
        }
    }
    if let Some(description) = patch.description.as_deref().map(str::trim)
        && description != task.description
    {
        edit.push(
            "description",
            task.description.clone(),
            description.to_string(),
            text(description),
        );
    }
    if let Some(status) = patch.status
        && status != task.status
    {
        edit.push(
            "status",
            task.status.as_str().into(),
            status.as_str().into(),
            text(status.as_str()),
        );
    }
    if let Some(priority) = patch.priority
        && priority != task.priority
    {
        edit.push(
            "priority",
            task.priority.as_str().into(),
            priority.as_str().into(),
            priority.level().into(),
        );
    }
    if let Some(assignee) = patch.assignee.clone() {
        let assignee = assignee.and_then(blank_to_none);
        if assignee != task.assignee {
            let shown = |value: &Option<String>| value.clone().unwrap_or_default();
            edit.push(
                "assignee",
                shown(&task.assignee),
                shown(&assignee),
                assignee.map_or(DbValue::Null, DbValue::Text),
            );
        }
    }
    if let Some(workdir) = patch.workdir.clone() {
        let workdir = workdir.and_then(blank_to_none);
        if workdir != task.workdir {
            edit.push(
                "workdir",
                task.workdir.clone().unwrap_or_default(),
                workdir.clone().unwrap_or_default(),
                workdir.map_or(DbValue::Null, DbValue::Text),
            );
        }
    }
    if let Some(parent_id) = patch.parent_id
        && parent_id != task.parent_id
    {
        if let Some(parent_id) = parent_id {
            check_parent(conn, Some(task.id), parent_id)?;
        }
        let shown = |value: Option<i64>| value.map_or_default(|id| id.to_string());
        edit.push(
            "parent_id",
            shown(task.parent_id),
            shown(parent_id),
            parent_id.map_or(DbValue::Null, DbValue::Integer),
        );
    }
    // A task and its subtasks live in one project. An explicit `project` wins;
    // a task put under a new parent joins that parent's project.
    let adopted = match patch.parent_id {
        Some(Some(parent_id)) if Some(parent_id) != task.parent_id => {
            get(conn, parent_id)?.map(|parent| parent.project)
        }
        _ => None,
    };
    let project = match patch.project.as_deref() {
        Some(project) => Some(project_name(project)?),
        None => adopted,
    };
    if let Some(project) = &project
        && *project != task.project
    {
        ensure_project(conn, project, actor)?;
        edit.push(
            "project",
            task.project.clone(),
            project.clone(),
            text(project),
        );
    }
    if let Some(due_at) = patch.due_at
        && due_at != task.due_at
    {
        let shown = |value: Option<i64>| value.map_or_default(|secs| secs.to_string());
        edit.push(
            "due_at",
            shown(task.due_at),
            shown(due_at),
            due_at.map_or(DbValue::Null, DbValue::Integer),
        );
    }
    if let Some(tag_edit) = &patch.tags {
        let tags = match tag_edit {
            TagEdit::Replace(tags) => normalize_tags(tags.clone()),
            TagEdit::Add(tags) => {
                normalize_tags(task.tags.iter().cloned().chain(tags.iter().cloned()))
            }
            TagEdit::Remove(tags) => task
                .tags
                .iter()
                .filter(|tag| !tags.contains(tag))
                .cloned()
                .collect(),
        };
        if tags != task.tags {
            let json = serde_json::to_string(&tags)?;
            edit.push(
                "tags",
                tags_json(&task.tags),
                json.clone(),
                DbValue::Text(json),
            );
        }
    }
    let note = match patch.note.as_deref().map(str::trim) {
        Some("") => bail!("note must not be empty"),
        other => other,
    };
    if edit.is_empty() && note.is_none() {
        return Ok(task.clone());
    }

    let PatchBuilder {
        sets,
        mut binds,
        changes,
    } = edit;
    let now = now();
    let set_clause = sets
        .iter()
        .map(|column| format!("{column} = ?"))
        .collect::<Vec<_>>()
        .join(", ");
    binds.extend([now.into(), DbValue::Text(actor.to_string()), task.id.into()]);
    conn.execute(
        &format!("UPDATE tasks SET {set_clause}, updated_at = ?, updated_by = ? WHERE id = ?"),
        rusqlite::params_from_iter(binds),
    )?;
    for change in &changes {
        conn.execute(
            "INSERT INTO events (task_id, at, actor, kind, field, old_value, new_value)
             VALUES (?1, ?2, ?3, 'updated', ?4, NULLIF(?5, ''), NULLIF(?6, ''))",
            rusqlite::params![task.id, now, actor, change.field, change.old, change.new],
        )?;
    }
    if let Some(note) = note {
        insert_note(conn, task.id, actor, note, now)?;
    }
    if let Some(project) = &project {
        carry_subtree(conn, task.id, project, actor)?;
    }
    Ok(get(conn, task.id)?.unwrap())
}

/// Brings the subtasks of `root` into its project. Each leaves a line in its
/// history, but its `updated_at` stays: being carried along is not work on it.
fn carry_subtree(conn: &Connection, root: i64, project: &str, actor: &str) -> Result<()> {
    let now = now();
    for id in subtree(conn, root)? {
        let Some(task) = get(conn, id)? else {
            continue;
        };
        if task.id == root || task.project == project {
            continue;
        }
        conn.execute(
            "UPDATE tasks SET project = ?1 WHERE id = ?2",
            rusqlite::params![project, id],
        )?;
        record_refile(conn, id, &task.project, project, actor, now)?;
    }
    Ok(())
}

/// Moves every task of project `from` to `to`, each with a history entry and
/// without a fresh `updated_at`: being refiled is not work on a task.
fn refile(conn: &Connection, from: &str, to: &str, actor: &str) -> Result<usize> {
    ensure_project(conn, to, actor)?;
    let now = now();
    let mut stmt = conn.prepare("SELECT id FROM tasks WHERE project = ?1")?;
    let ids = stmt
        .query_map([from], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<i64>>>()?;
    drop(stmt);
    for id in &ids {
        conn.execute(
            "UPDATE tasks SET project = ?1 WHERE id = ?2",
            rusqlite::params![to, id],
        )?;
        record_refile(conn, *id, from, to, actor, now)?;
    }
    Ok(ids.len())
}

fn record_refile(
    conn: &Connection,
    id: i64,
    from: &str,
    to: &str,
    actor: &str,
    at: i64,
) -> Result<()> {
    conn.execute(
        "INSERT INTO events (task_id, at, actor, kind, field, old_value, new_value)
         VALUES (?1, ?2, ?3, 'updated', 'project', ?4, ?5)",
        rusqlite::params![id, at, actor, from, to],
    )?;
    Ok(())
}

/// Makes sure a project a task refers to has its row.
pub(crate) fn ensure_project(conn: &Connection, name: &str, actor: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO projects (name, created_at, created_by) VALUES (?1, ?2, ?3)
         ON CONFLICT(name) DO NOTHING",
        rusqlite::params![name, now(), actor],
    )?;
    Ok(())
}

fn project_name(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty() {
        bail!("project name must not be empty");
    }
    Ok(name.to_string())
}

fn find_project(conn: &Connection, name: &str) -> Result<bool> {
    Ok(conn
        .query_row("SELECT 1 FROM projects WHERE name = ?1", [name], |_| Ok(()))
        .optional()?
        .is_some())
}

fn require_project(conn: &Connection, name: &str) -> Result<()> {
    if !find_project(conn, name)? {
        bail!("project '{name}' not found");
    }
    Ok(())
}

/// Attaches each directory to the project, refusing one that belongs to another.
fn attach_dirs(conn: &Connection, project: &str, dirs: &[String]) -> Result<()> {
    for dir in normalize_dirs(dirs) {
        if let Some(owner) = dir_owner(conn, &dir)?
            && owner != project
        {
            bail!("directory {dir} already belongs to project {owner}; detach it there first");
        }
        conn.execute(
            "INSERT INTO project_dirs (project, dir) VALUES (?1, ?2)
             ON CONFLICT(dir) DO NOTHING",
            rusqlite::params![project, dir],
        )?;
    }
    Ok(())
}

fn dir_owner(conn: &Connection, dir: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT project FROM project_dirs WHERE dir = ?1",
            [dir],
            |row| row.get(0),
        )
        .optional()?)
}

/// Trims, drops empties and duplicates while keeping order.
fn normalize_dirs(dirs: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for dir in dirs {
        let dir = dir.trim();
        if !dir.is_empty() && !out.iter().any(|seen| seen == dir) {
            out.push(dir.to_string());
        }
    }
    out
}

/// A project's live task counts, as SQL expressions over the alias `t`.
const LIVE_COUNTS: &str = "COUNT(t.id),
    COALESCE(SUM(CASE WHEN t.status IN ('todo', 'doing', 'blocked', 'break') THEN 1 ELSE 0 END), 0),
    COALESCE(SUM(CASE WHEN t.status = 'blocked' THEN 1 ELSE 0 END), 0),
    COALESCE(SUM(CASE WHEN t.status = 'break' THEN 1 ELSE 0 END), 0),
    COALESCE(SUM(CASE WHEN t.status = 'done' THEN 1 ELSE 0 END), 0)";

/// The projects with their live task counts, busiest first; only `name`'s row
/// when a name is given.
fn project_summaries(conn: &Connection, name: Option<&str>) -> Result<Vec<ProjectSummary>> {
    let mut sql = format!(
        "SELECT p.name, p.description, {LIVE_COUNTS}, MAX(t.updated_at),
                p.created_at, p.created_by
         FROM projects p
         LEFT JOIN tasks t ON t.project = p.name AND t.deleted_at IS NULL"
    );
    let mut binds: Vec<DbValue> = Vec::new();
    if let Some(name) = name {
        sql.push_str(" WHERE p.name = ?");
        binds.push(DbValue::Text(name.to_string()));
    }
    sql.push_str(" GROUP BY p.name ORDER BY 4 DESC, 3 DESC, p.name");
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt
        .query_map(rusqlite::params_from_iter(binds), |row| {
            Ok(ProjectSummary {
                project: row.get(0)?,
                description: row.get(1)?,
                dirs: Vec::new(),
                total: row.get(2)?,
                open: row.get(3)?,
                blocked: row.get(4)?,
                broken: row.get(5)?,
                done: row.get(6)?,
                last_activity: row.get(7)?,
                created_at: row.get(8)?,
                created_by: row.get(9)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);
    let dirs = dirs_by_project(conn)?;
    for project in &mut rows {
        project.dirs = dirs.get(&project.project).cloned().unwrap_or_default();
    }
    Ok(rows)
}

/// Every project's directories, in the order they were attached.
fn dirs_by_project(conn: &Connection) -> Result<HashMap<String, Vec<String>>> {
    let mut stmt = conn.prepare("SELECT project, dir FROM project_dirs ORDER BY rowid")?;
    let rows = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get(1)?)))?;
    let mut dirs: HashMap<String, Vec<String>> = HashMap::new();
    for row in rows {
        let (project, dir): (String, String) = row?;
        dirs.entry(project).or_default().push(dir);
    }
    Ok(dirs)
}

/// The scanner's half of [`apply_patch`]: a status change and a note, recorded
/// in the history like any other, without counting as the task being touched.
fn apply_scan(
    conn: &Connection,
    task: &Task,
    status: Status,
    note: &str,
    actor: &str,
) -> Result<Task> {
    let now = now();
    if status != task.status {
        conn.execute(
            "UPDATE tasks SET status = ?1 WHERE id = ?2",
            rusqlite::params![status.as_str(), task.id],
        )?;
        conn.execute(
            "INSERT INTO events (task_id, at, actor, kind, field, old_value, new_value)
             VALUES (?1, ?2, ?3, 'updated', 'status', ?4, ?5)",
            rusqlite::params![task.id, now, actor, task.status.as_str(), status.as_str()],
        )?;
    }
    insert_note(conn, task.id, actor, note, now)?;
    Ok(get(conn, task.id)?.unwrap())
}

fn insert_note(conn: &Connection, task_id: i64, actor: &str, body: &str, at: i64) -> Result<Event> {
    conn.execute(
        "INSERT INTO events (task_id, at, actor, kind, body) VALUES (?1, ?2, ?3, 'note', ?4)",
        rusqlite::params![task_id, at, actor, body],
    )?;
    let event_id = conn.last_insert_rowid();
    event_by_id(conn, event_id)?.ok_or_else(|| anyhow::anyhow!("event {event_id} vanished"))
}

fn tags_json(tags: &[String]) -> String {
    serde_json::to_string(tags).unwrap_or_else(|_| "[]".into())
}

fn child_stats(conn: &Connection, id: i64) -> Result<Option<ChildStats>> {
    Ok(conn
        .query_row(
            "SELECT COUNT(*), SUM(CASE WHEN status IN ('done', 'cancelled') THEN 1 ELSE 0 END)
             FROM tasks WHERE parent_id = ?1 AND deleted_at IS NULL",
            [id],
            |row| {
                Ok(ChildStats {
                    total: row.get(0)?,
                    done: row.get::<_, Option<i64>>(1)?.unwrap_or(0),
                })
            },
        )
        .optional()?
        .filter(|stats| stats.total > 0))
}

/// Fills `children` on every task that has live subtasks.
fn attach_child_stats(conn: &Connection, mut tasks: Vec<Task>) -> Result<Vec<Task>> {
    if tasks.is_empty() {
        return Ok(tasks);
    }
    let mut stmt = conn.prepare(
        "SELECT parent_id, COUNT(*), SUM(CASE WHEN status IN ('done', 'cancelled') THEN 1 ELSE 0 END)
         FROM tasks WHERE deleted_at IS NULL AND parent_id IS NOT NULL GROUP BY parent_id",
    )?;
    let stats: HashMap<i64, (i64, i64)> = stmt
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                (row.get(1)?, row.get::<_, Option<i64>>(2)?.unwrap_or(0)),
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    for task in &mut tasks {
        task.children = stats
            .get(&task.id)
            .map(|&(total, done)| ChildStats { total, done });
    }
    Ok(tasks)
}

/// `id` and all of its descendants.
fn subtree(conn: &Connection, id: i64) -> Result<Vec<i64>> {
    let mut stmt = conn.prepare(
        "WITH RECURSIVE subtree(id) AS (
             SELECT id FROM tasks WHERE id = ?1
             UNION ALL
             SELECT t.id FROM tasks t JOIN subtree s ON t.parent_id = s.id
         ) SELECT id FROM subtree",
    )?;
    let ids = stmt
        .query_map([id], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(ids)
}

fn event_by_id(conn: &Connection, id: i64) -> Result<Option<Event>> {
    Ok(conn
        .query_row(
            &format!("SELECT {EVENT_COLS} FROM events e WHERE e.id = ?1"),
            [id],
            row_to_event,
        )
        .optional()?)
}

fn row_to_task(row: &Row) -> rusqlite::Result<Task> {
    let status: String = row.get(6)?;
    let priority: i64 = row.get(7)?;
    let tags: String = row.get(9)?;
    Ok(Task {
        id: row.get(0)?,
        project: row.get(1)?,
        workdir: row.get(2)?,
        parent_id: row.get(3)?,
        title: row.get(4)?,
        description: row.get(5)?,
        status: Status::parse(&status).unwrap_or(Status::Todo),
        priority: Priority::from_level(priority),
        assignee: row.get(8)?,
        tags: serde_json::from_str(&tags).unwrap_or_default(),
        due_at: row.get(10)?,
        created_at: row.get(11)?,
        updated_at: row.get(12)?,
        created_by: row.get(13)?,
        updated_by: row.get(14)?,
        deleted_at: row.get(15)?,
        children: None,
    })
}

fn row_to_event(row: &Row) -> rusqlite::Result<Event> {
    let kind: String = row.get(4)?;
    Ok(Event {
        id: row.get(0)?,
        task_id: row.get(1)?,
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
    use std::path::PathBuf;

    const SCHEMA_AS_SHIPPED_IN_V1: &str = r#"
CREATE TABLE tasks (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    project     TEXT NOT NULL,
    parent_id   INTEGER REFERENCES tasks(id),
    title       TEXT NOT NULL CHECK (length(trim(title)) > 0),
    description TEXT NOT NULL DEFAULT '',
    status      TEXT NOT NULL DEFAULT 'todo'
                CHECK (status IN ('todo', 'doing', 'blocked', 'done', 'cancelled')),
    priority    INTEGER NOT NULL DEFAULT 1 CHECK (priority BETWEEN 0 AND 3),
    assignee    TEXT,
    tags        TEXT NOT NULL DEFAULT '[]',
    due_at      INTEGER,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL,
    created_by  TEXT NOT NULL,
    updated_by  TEXT NOT NULL,
    deleted_at  INTEGER
);
CREATE INDEX tasks_project_status ON tasks(project, status) WHERE deleted_at IS NULL;
CREATE INDEX tasks_parent ON tasks(parent_id);
CREATE TABLE events (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id    INTEGER NOT NULL REFERENCES tasks(id),
    at         INTEGER NOT NULL,
    actor      TEXT NOT NULL,
    kind       TEXT NOT NULL
               CHECK (kind IN ('created', 'updated', 'note', 'deleted', 'restored')),
    field      TEXT,
    old_value  TEXT,
    new_value  TEXT,
    body       TEXT
);
CREATE INDEX events_task ON events(task_id, id);
"#;

    fn tmp_db() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        // A nested path checks that open creates missing directories.
        let path = dir.path().join("nested").join("tasks.db");
        (dir, path)
    }

    fn new_task(title: &str) -> NewTask {
        NewTask {
            project: "p".into(),
            workdir: None,
            parent_id: None,
            title: title.into(),
            description: String::new(),
            status: Status::Todo,
            priority: Priority::Normal,
            assignee: None,
            tags: vec![],
            due_at: None,
            actor: "tester".into(),
        }
    }

    fn titles(store: &Store, query: &Query) -> Vec<String> {
        store
            .list(query)
            .unwrap()
            .into_iter()
            .map(|t| t.title)
            .collect()
    }

    fn events_of(store: &Store, id: i64) -> Vec<Event> {
        let mut events = store.events(Some(id), None, 100).unwrap();
        events.reverse();
        events
    }

    fn names(projects: &[ProjectSummary]) -> Vec<&str> {
        projects.iter().map(|p| p.project.as_str()).collect()
    }

    fn project_of(store: &Store, id: i64) -> String {
        store.get(id).unwrap().unwrap().project
    }

    #[test]
    fn open_creates_schema_and_reopens() {
        let (_dir, path) = tmp_db();
        let store = Store::open(&path).unwrap();
        let version: i32 = store
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        let mode: String = store
            .conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode.to_lowercase(), "wal");
        drop(Store::open(&path).unwrap());
    }

    #[test]
    fn a_version_1_database_migrates_in_place() {
        let (_dir, path) = tmp_db();
        // A database exactly as the first release left it: no `workdir`, no
        // `break`, no `meta` table.
        {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(SCHEMA_AS_SHIPPED_IN_V1).unwrap();
            conn.execute_batch(
                "INSERT INTO tasks (id, project, title, status, priority, tags, created_at, updated_at, created_by, updated_by)
                 VALUES (1, 'p', 'parent', 'doing', 2, '[\"a\"]', 10, 20, 'x', 'y');
                 INSERT INTO tasks (id, project, parent_id, title, status, created_at, updated_at, created_by, updated_by)
                 VALUES (2, 'p', 1, 'child', 'todo', 11, 21, 'x', 'y');
                 INSERT INTO events (task_id, at, actor, kind, body) VALUES (1, 10, 'x', 'created', 'parent');
                 PRAGMA user_version = 1;",
            )
            .unwrap();
        }

        let mut store = Store::open(&path).unwrap();
        let parent = store.get(1).unwrap().unwrap();
        assert_eq!(
            (
                parent.title.as_str(),
                parent.status,
                parent.priority.level()
            ),
            ("parent", Status::Doing, 2)
        );
        assert_eq!(parent.tags, vec!["a"]);
        assert_eq!(
            (
                parent.created_at,
                parent.updated_at,
                parent.created_by.as_str()
            ),
            (10, 20, "x")
        );
        assert_eq!(parent.workdir, None, "old rows get no directory");
        assert_eq!(store.get(2).unwrap().unwrap().parent_id, Some(1));
        assert_eq!(store.events(Some(1), None, 10).unwrap().len(), 1);

        // Everything the new schema adds now works on the migrated rows.
        let updated = store
            .update(
                1,
                &TaskPatch {
                    status: Some(Status::Break),
                    workdir: Some(Some("/tmp/x".into())),
                    ..Default::default()
                },
                "scan:t",
            )
            .unwrap();
        assert_eq!(
            (updated.status, updated.workdir.as_deref()),
            (Status::Break, Some("/tmp/x"))
        );
        assert_eq!(
            store.insert(new_task("next")).unwrap().id,
            3,
            "ids continue where they left off"
        );
        store.meta_set("k", "v").unwrap();
        assert_eq!(store.meta_get("k").unwrap().as_deref(), Some("v"));
        let version: i32 = store
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        assert_eq!(
            store
                .conn
                .query_row("PRAGMA foreign_keys", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            1,
            "foreign keys are enforced again after the migration"
        );
        drop(Store::open(&path).unwrap());

        // A database from a newer tman is refused rather than damaged.
        store
            .conn
            .execute_batch("PRAGMA user_version = 99;")
            .unwrap();
        let error = Store::open(&path).err().unwrap().to_string();
        assert!(error.contains("newer"), "{error}");
    }

    #[test]
    fn insert_normalizes_and_logs_creation() {
        let (_dir, path) = tmp_db();
        let mut store = Store::open(&path).unwrap();
        let mut input = new_task("  Ship it  ");
        input.tags = vec![" bug ".into(), "bug".into(), "".into(), "auth".into()];
        input.assignee = Some("   ".into());
        let task = store.insert(input).unwrap();
        assert_eq!(task.title, "Ship it");
        assert_eq!(task.tags, vec!["bug", "auth"]);
        assert_eq!(task.assignee, None);
        assert_eq!(task.status, Status::Todo);
        assert_eq!(task.created_by, "tester");
        assert_eq!(store.get(task.id).unwrap(), Some(task.clone()));

        let events = events_of(&store, task.id);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, EventKind::Created);
        assert_eq!(events[0].body.as_deref(), Some("Ship it"));

        let blank = store.insert(new_task("   "));
        assert!(blank.is_err());
    }

    #[test]
    fn child_inherits_project_and_counts_toward_progress() {
        let (_dir, path) = tmp_db();
        let mut store = Store::open(&path).unwrap();
        let parent = store.insert(new_task("parent")).unwrap();
        let mut child_input = new_task("child");
        child_input.project = "elsewhere".into();
        child_input.parent_id = Some(parent.id);
        let child = store.insert(child_input).unwrap();
        assert_eq!(child.project, "p");
        let done = store
            .update(
                child.id,
                &TaskPatch {
                    status: Some(Status::Done),
                    ..Default::default()
                },
                "t",
            )
            .unwrap();
        assert_eq!(done.status, Status::Done);

        let parent = store.get(parent.id).unwrap().unwrap();
        assert_eq!(parent.children, Some(ChildStats { total: 1, done: 1 }));
        let listed = store.list(&Query::default()).unwrap();
        assert_eq!(listed[1].children, None);
    }

    #[test]
    fn update_records_only_real_changes() {
        let (_dir, path) = tmp_db();
        let mut store = Store::open(&path).unwrap();
        let task = store.insert(new_task("t")).unwrap();

        let same = store
            .update(
                task.id,
                &TaskPatch {
                    status: Some(Status::Todo),
                    priority: Some(Priority::Normal),
                    ..Default::default()
                },
                "t",
            )
            .unwrap();
        assert_eq!(same, task);
        assert!(events_of(&store, task.id).len() == 1);

        let patch = TaskPatch {
            title: Some("renamed".into()),
            assignee: Some(Some(String::new())), // blank clears
            tags: Some(TagEdit::Add(vec!["x".into()])),
            ..Default::default()
        };
        let before = now();
        let updated = store.update(task.id, &patch, "someone").unwrap();
        assert_eq!(updated.title, "renamed");
        assert_eq!(updated.tags, vec!["x"]);
        assert_eq!(updated.updated_by, "someone");
        assert!(updated.updated_at >= before);
        assert_eq!(updated.created_by, "tester");

        let changes: Vec<String> = events_of(&store, task.id)
            .iter()
            .filter(|e| e.kind == EventKind::Updated)
            .map(|e| e.field.clone().unwrap())
            .collect();
        assert_eq!(changes, vec!["title", "tags"]);
    }

    #[test]
    fn update_rejects_invalid_parents() {
        let (_dir, path) = tmp_db();
        let mut store = Store::open(&path).unwrap();
        let a = store.insert(new_task("a")).unwrap();
        let b = store.insert(new_task("b")).unwrap();
        let c = store.insert(new_task("c")).unwrap();

        let under = |parent| TaskPatch {
            parent_id: Some(Some(parent)),
            ..Default::default()
        };
        assert!(store.update(a.id, &under(a.id), "t").is_err());
        assert!(store.update(a.id, &under(999), "t").is_err());
        store.update(b.id, &under(a.id), "t").unwrap();
        store.update(c.id, &under(b.id), "t").unwrap();
        // a -> b -> c, so putting a under c would close a cycle.
        let error = store.update(a.id, &under(c.id), "t").unwrap_err();
        assert!(error.to_string().contains("descendant"), "{error}");
        let detached = store
            .update(
                c.id,
                &TaskPatch {
                    parent_id: Some(None),
                    ..Default::default()
                },
                "t",
            )
            .unwrap();
        assert_eq!(detached.parent_id, None);
    }

    #[test]
    fn list_filters_and_orders() {
        let (_dir, path) = tmp_db();
        let mut store = Store::open(&path).unwrap();
        let mut with =
            |title: &str, project: &str, status: Status, priority: Priority, tags: Vec<&str>| {
                let mut input = new_task(title);
                input.project = project.into();
                input.status = status;
                input.priority = priority;
                input.tags = tags.into_iter().map(String::from).collect();
                store.insert(input).unwrap()
            };
        with("todo-low", "p", Status::Todo, Priority::Low, vec![]);
        with(
            "todo-urgent",
            "p",
            Status::Todo,
            Priority::Urgent,
            vec!["hot"],
        );
        with("doing", "p", Status::Doing, Priority::Low, vec![]);
        with("blocked", "p", Status::Blocked, Priority::Low, vec![]);
        with("done", "p", Status::Done, Priority::Normal, vec!["hot"]);
        with("other", "q", Status::Todo, Priority::Normal, vec![]);
        let pct = with("100% done", "p", Status::Todo, Priority::Normal, vec![]);
        store
            .insert(NewTask {
                parent_id: Some(pct.id),
                ..new_task("kid")
            })
            .unwrap();

        let all = |query: Query| titles(&store, &query);
        // Attention order first, then priority, and each project stays to itself.
        assert_eq!(
            all(Query {
                project: Some("p".into()),
                statuses: Some(Status::open()),
                ..Default::default()
            }),
            vec![
                "blocked",
                "doing",
                "todo-urgent",
                "100% done",
                "kid",
                "todo-low"
            ]
        );
        assert_eq!(
            all(Query {
                project: Some("q".into()),
                ..Default::default()
            }),
            vec!["other"]
        );
        assert_eq!(
            all(Query {
                project: Some("p".into()),
                tag: Some("hot".into()),
                ..Default::default()
            }),
            vec!["todo-urgent", "done"]
        );
        // `%` is matched literally, not as a wildcard.
        assert_eq!(
            all(Query {
                project: Some("p".into()),
                text: Some("%".into()),
                ..Default::default()
            }),
            vec!["100% done"]
        );
        assert_eq!(
            all(Query {
                project: Some("p".into()),
                text: Some("TODO-LOW".into()),
                ..Default::default()
            }),
            vec!["todo-low"]
        );
        assert_eq!(
            all(Query {
                project: Some("p".into()),
                statuses: Some(vec![Status::Done]),
                ..Default::default()
            }),
            vec!["done"]
        );
        assert_eq!(
            all(Query {
                project: Some("p".into()),
                parent: ParentFilter::ChildrenOf(pct.id),
                ..Default::default()
            }),
            vec!["kid"]
        );
        assert!(
            !all(Query {
                project: Some("p".into()),
                parent: ParentFilter::TopLevel,
                ..Default::default()
            })
            .contains(&"kid".to_string())
        );
        // No project filter: every project is in play, still in attention order.
        assert_eq!(
            all(Query {
                limit: Some(2),
                ..Default::default()
            }),
            vec!["blocked", "doing"]
        );
    }

    #[test]
    fn claim_assigns_starts_and_respects_the_owner() {
        let (_dir, path) = tmp_db();
        let mut store = Store::open(&path).unwrap();
        let task = store.insert(new_task("t")).unwrap();
        store
            .update(
                task.id,
                &TaskPatch {
                    status: Some(Status::Blocked),
                    ..Default::default()
                },
                "t",
            )
            .unwrap();

        let claimed = store.claim(task.id, "alice", false).unwrap();
        assert_eq!(claimed.assignee.as_deref(), Some("alice"));
        assert_eq!(claimed.status, Status::Doing);
        store.claim(task.id, "alice", false).unwrap();

        let error = store.claim(task.id, "bob", false).unwrap_err();
        assert!(
            error.to_string().contains("already assigned to alice"),
            "{error}"
        );

        let stolen = store.claim(task.id, "bob", true).unwrap();
        assert_eq!(stolen.assignee.as_deref(), Some("bob"));
        let back = store.claim(task.id, "alice", true).unwrap();
        assert_eq!(back.assignee.as_deref(), Some("alice"));

        // Claiming a closed task reassigns it without reopening it.
        store
            .update(
                task.id,
                &TaskPatch {
                    status: Some(Status::Done),
                    ..Default::default()
                },
                "t",
            )
            .unwrap();
        let closed = store.claim(task.id, "carol", true).unwrap();
        assert_eq!(closed.status, Status::Done);
        assert_eq!(closed.assignee.as_deref(), Some("carol"));
    }

    #[test]
    fn delete_cascades_and_restore_detaches_orphans() {
        let (_dir, path) = tmp_db();
        let mut store = Store::open(&path).unwrap();
        let root = store.insert(new_task("root")).unwrap();
        let kid = store
            .insert(NewTask {
                parent_id: Some(root.id),
                ..new_task("kid")
            })
            .unwrap();
        let grandkid = store
            .insert(NewTask {
                parent_id: Some(kid.id),
                ..new_task("grandkid")
            })
            .unwrap();
        let lone = store.insert(new_task("lone")).unwrap();

        let deleted = store.delete(root.id, "t").unwrap();
        assert_eq!(
            deleted.iter().map(|t| t.title.as_str()).collect::<Vec<_>>(),
            vec!["root", "kid", "grandkid"]
        );
        assert_eq!(titles(&store, &Query::default()), vec!["lone"]);
        assert_eq!(
            titles(
                &store,
                &Query {
                    deleted: DeletedFilter::Only,
                    ..Default::default()
                }
            ),
            vec!["root", "kid", "grandkid"]
        );
        assert!(store.delete(root.id, "t").is_err());
        assert!(
            store
                .update(
                    grandkid.id,
                    &TaskPatch {
                        title: Some("x".into()),
                        ..Default::default()
                    },
                    "t"
                )
                .is_err()
        );
        assert!(store.restore(lone.id, "t").is_err());

        // Restoring the leaf alone leaves its parent deleted, so it becomes top-level.
        let restored = store.restore(grandkid.id, "t").unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].parent_id, None);
        let events = events_of(&store, grandkid.id);
        assert_eq!(events.last().unwrap().kind, EventKind::Updated);
        assert_eq!(events.last().unwrap().field.as_deref(), Some("parent_id"));

        // Restoring the root brings back the rest of the subtree.
        let restored = store.restore(root.id, "t").unwrap();
        assert_eq!(
            restored
                .iter()
                .map(|t| t.title.as_str())
                .collect::<Vec<_>>(),
            vec!["root", "kid"]
        );
        assert_eq!(store.get(root.id).unwrap().unwrap().parent_id, None);
        assert_eq!(store.get(kid.id).unwrap().unwrap().parent_id, Some(root.id));
    }

    #[test]
    fn notes_bump_activity_and_feed_the_log() {
        let (_dir, path) = tmp_db();
        let mut store = Store::open(&path).unwrap();
        let task = store.insert(new_task("t")).unwrap();
        assert!(store.add_note(task.id, "t", "  ").is_err());
        store.add_note(task.id, "alice", "  first  ").unwrap();
        let later = store.get(task.id).unwrap().unwrap();
        assert!(later.updated_at >= task.updated_at);
        assert_eq!(later.updated_by, "alice");

        store
            .insert(NewTask {
                project: "q".into(),
                ..new_task("elsewhere")
            })
            .unwrap();
        let feed = store.events(None, Some("p"), 10).unwrap();
        assert_eq!(feed.len(), 2);
        assert_eq!(feed[0].kind, EventKind::Note); // newest first
        assert_eq!(feed[0].body.as_deref(), Some("first"));
        assert_eq!(store.events(None, Some("q"), 10).unwrap().len(), 1);
        assert_eq!(store.events(Some(task.id), None, 1).unwrap().len(), 1);
    }

    #[test]
    fn projects_summary_counts_live_tasks() {
        let (_dir, path) = tmp_db();
        let mut store = Store::open(&path).unwrap();
        let mut input = new_task("a");
        input.project = "busy".into();
        input.status = Status::Blocked;
        let blocked = store.insert(input).unwrap();
        let mut input = new_task("b");
        input.project = "busy".into();
        input.status = Status::Done;
        store.insert(input).unwrap();
        let mut input = new_task("c");
        input.project = "quiet".into();
        let deleted = store.insert(input).unwrap();
        store.delete(deleted.id, "t").unwrap();

        let projects = store.projects().unwrap();
        assert_eq!(names(&projects), ["busy", "quiet"]);
        let busy = &projects[0];
        assert_eq!(busy.project, "busy");
        assert_eq!(
            (busy.total, busy.open, busy.blocked, busy.broken, busy.done),
            (2, 1, 1, 0, 1)
        );
        assert!(busy.last_activity.is_some_and(|t| t >= blocked.updated_at));
        // With nothing live left a project still exists; it just counts zero.
        let quiet = &projects[1];
        assert_eq!((quiet.total, quiet.open, quiet.last_activity), (0, 0, None));
    }

    #[test]
    fn a_version_2_database_migrates_in_place() {
        let (_dir, path) = tmp_db();
        {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let conn = Connection::open(&path).unwrap();
            // Exactly what the second release left: tasks with a `workdir`, and
            // no `projects` table.
            conn.execute_batch(&format!(
                "CREATE TABLE tasks ({TASKS_TABLE});{TASKS_INDEXES}{EVENTS_AND_META}"
            ))
            .unwrap();
            conn.execute_batch(
                "INSERT INTO tasks (project, title, status, created_at, updated_at, created_by, updated_by)
                 VALUES ('a', 'one', 'todo', 10, 10, 'x', 'x'),
                        ('a', 'two', 'doing', 12, 12, 'y', 'y'),
                        ('b', 'three', 'done', 11, 11, 'x', 'x');
                 PRAGMA user_version = 2;",
            )
            .unwrap();
        }

        let mut store = Store::open(&path).unwrap();
        let projects = store.projects().unwrap();
        assert_eq!(names(&projects), ["a", "b"], "busiest first");
        let a = &projects[0];
        assert_eq!(
            (
                a.total,
                a.open,
                a.created_at,
                a.created_by.as_str(),
                a.description.as_str(),
                a.dirs.clone()
            ),
            (2, 2, 10, "x", "", Vec::<String>::new()),
            "dated and signed like the earliest task that named it"
        );
        assert_eq!(projects[1].done, 1);

        // From here on they are ordinary projects.
        store.project_rename("b", "c", "t").unwrap();
        assert_eq!(project_of(&store, 3), "c");
    }

    fn dirs(items: &[&str]) -> Vec<String> {
        items.iter().map(|dir| dir.to_string()).collect()
    }

    fn project_named(store: &Store, name: &str) -> ProjectSummary {
        store
            .projects()
            .unwrap()
            .into_iter()
            .find(|project| project.project == name)
            .unwrap()
    }

    #[test]
    fn projects_exist_on_their_own_and_tasks_follow_them() {
        let (_dir, path) = tmp_db();
        let mut store = Store::open(&path).unwrap();

        // Added ahead of time: listed with nothing in it.
        let api = store
            .project_add(" api ", " the API ", &dirs(&[" /tmp/api "]), "alice")
            .unwrap();
        assert_eq!(
            (api.project.as_str(), api.description.as_str()),
            ("api", "the API")
        );
        assert_eq!(api.dirs, ["/tmp/api"], "trimmed");
        assert_eq!((api.total, api.open), (0, 0));
        assert_eq!(
            store.project_dirs().unwrap(),
            vec![(PathBuf::from("/tmp/api"), "api".to_string())]
        );
        let taken = store.project_add("api", "", &[], "alice").err().unwrap();
        assert!(taken.to_string().contains("already exists"), "{taken:#}");
        assert!(store.project_add("  ", "", &[], "alice").is_err());

        // A task in a project nobody added creates it.
        let mut input = new_task("t");
        input.project = "web".into();
        let task = store.insert(input).unwrap();
        assert_eq!(names(&store.projects().unwrap()), ["web", "api"]);

        // A project spans any number of directories, kept in the order attached.
        store
            .project_dirs_add("api", &dirs(&["/srv/web", "/srv/assets", "/srv/web"]))
            .unwrap();
        assert_eq!(
            project_named(&store, "api").dirs,
            ["/tmp/api", "/srv/web", "/srv/assets"],
            "a directory is attached once"
        );
        assert!(store.project_dirs_add("nope", &dirs(&["/x"])).is_err());

        // A directory is one project's at a time.
        let taken = store
            .project_dirs_add("web", &dirs(&["/srv/web"]))
            .err()
            .unwrap();
        assert!(
            taken.to_string().contains("belongs to project api"),
            "{taken:#}"
        );
        assert_eq!(
            project_named(&store, "web").dirs,
            Vec::<String>::new(),
            "nothing was attached on the way to the error"
        );
        store
            .project_dirs_add("web", &dirs(&["/srv/docs"]))
            .unwrap();

        // The description can be set, and cleared.
        store
            .project_set(
                "api",
                &ProjectPatch {
                    description: Some(String::new()),
                },
            )
            .unwrap();
        assert_eq!(project_named(&store, "api").description, "");
        assert!(store.project_set("nope", &ProjectPatch::default()).is_err());

        // Renaming: the tasks follow, their history says so, and it is not activity.
        store.set_updated_at(task.id, 5);
        store.project_rename(" web", "site ", "bob").unwrap();
        let moved = store.get(task.id).unwrap().unwrap();
        assert_eq!((moved.project.as_str(), moved.updated_at), ("site", 5));
        let event = events_of(&store, task.id).pop().unwrap();
        assert_eq!(
            (
                event.field.as_deref(),
                event.old_value.as_deref(),
                event.new_value.as_deref(),
                event.actor.as_str()
            ),
            (Some("project"), Some("web"), Some("site"), "bob")
        );
        assert!(
            store
                .project_dirs()
                .unwrap()
                .contains(&(PathBuf::from("/srv/docs"), "site".to_string())),
            "the directories follow a rename"
        );
        assert!(
            store.project_rename("site", "api", "bob").is_err(),
            "name taken"
        );
        assert!(store.project_rename("ghost", "x", "bob").is_err());
        assert!(store.project_rename("api", " ", "bob").is_err());

        // Detaching: what was attached goes, and a miss is an error rather than a no-op.
        store
            .project_dirs_remove("site", &dirs(&["/srv/docs"]))
            .unwrap();
        assert!(project_named(&store, "site").dirs.is_empty());
        let miss = store
            .project_dirs_remove("site", &dirs(&["/elsewhere"]))
            .err()
            .unwrap();
        assert!(miss.to_string().contains("not attached"), "{miss:#}");

        // Removing: refused while tasks remain, fine once they have somewhere to go.
        let refused = store.project_remove("site", None, "bob").err().unwrap();
        assert!(
            refused.to_string().contains("still has 1 task"),
            "{refused:#}"
        );
        assert!(store.project_remove("site", Some("site"), "bob").is_err());
        assert_eq!(store.project_remove("site", Some("api"), "bob").unwrap(), 1);
        assert_eq!(project_of(&store, task.id), "api");
        assert_eq!(
            store
                .project_remove("api", Some("_default"), "bob")
                .unwrap(),
            1
        );
        assert_eq!(
            names(&store.projects().unwrap()),
            ["_default"],
            "the tasks' new home exists because they refer to it"
        );
        assert_eq!(project_of(&store, task.id), "_default");
        assert!(
            store.project_dirs().unwrap().is_empty(),
            "a project's directories go with it"
        );
    }

    #[test]
    fn a_version_3_database_migrates_in_place() {
        let (_dir, path) = tmp_db();
        {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let conn = Connection::open(&path).unwrap();
            // Exactly what the third release left: projects with one directory
            // built into their row.
            conn.execute_batch(&format!(
                "CREATE TABLE tasks ({TASKS_TABLE});{TASKS_INDEXES}{EVENTS_AND_META}\
                 CREATE TABLE projects ({PROJECTS_TABLE_AS_SHIPPED_IN_V3});"
            ))
            .unwrap();
            conn.execute_batch(
                "INSERT INTO projects (name, description, workdir, created_at, created_by)
                 VALUES ('api', 'the API', '/srv/api', 7, 'alice'),
                        ('bare', '', NULL, 8, 'bob');
                 INSERT INTO tasks (project, title, status, created_at, updated_at, created_by, updated_by)
                 VALUES ('api', 'one', 'todo', 10, 10, 'x', 'x');
                 PRAGMA user_version = 3;",
            )
            .unwrap();
        }

        let mut store = Store::open(&path).unwrap();
        let api = project_named(&store, "api");
        assert_eq!(
            (
                api.description.as_str(),
                api.dirs.clone(),
                api.created_at,
                api.created_by.as_str()
            ),
            ("the API", vec!["/srv/api".to_string()], 7, "alice")
        );
        assert!(project_named(&store, "bare").dirs.is_empty());
        assert_eq!(
            store.project_dirs().unwrap(),
            vec![(PathBuf::from("/srv/api"), "api".to_string())]
        );
        let leftover: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('projects') WHERE name = 'workdir'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(leftover, 0, "the built-in directory column is gone");

        // Directories are ordinary rows from here on.
        store
            .project_dirs_add("bare", &dirs(&["/srv/bare", "/srv/other"]))
            .unwrap();
        store.project_remove("bare", None, "t").unwrap();
        assert_eq!(store.project_dirs().unwrap().len(), 1);
    }

    #[test]
    fn a_version_4_database_migrates_in_place() {
        use crate::jobs::{JobQuery, JobStatus, NewJob};
        let (_dir, path) = tmp_db();
        {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let conn = Connection::open(&path).unwrap();
            // Exactly what the fourth release left: tasks and projects, no jobs.
            conn.execute_batch(&format!(
                "CREATE TABLE tasks ({TASKS_TABLE});{TASKS_INDEXES}{EVENTS_AND_META}\
                 CREATE TABLE projects ({PROJECTS_TABLE});\
                 CREATE TABLE project_dirs ({PROJECT_DIRS_TABLE});"
            ))
            .unwrap();
            conn.execute_batch(
                "INSERT INTO tasks (project, title, status, created_at, updated_at, created_by, updated_by)
                 VALUES ('a', 'one', 'todo', 10, 10, 'x', 'x');
                 PRAGMA user_version = 4;",
            )
            .unwrap();
        }

        let mut store = Store::open(&path).unwrap();
        assert_eq!(titles(&store, &Query::default()), vec!["one"]);
        // Jobs are ordinary rows from here on, and a job's history goes with it.
        let job = store
            .job_insert(NewJob {
                project: "a".into(),
                title: String::new(),
                command: "echo hi".into(),
                cwd: None,
                priority: crate::model::Priority::Normal,
                actor: "x".into(),
            })
            .unwrap();
        assert_eq!(job.status, JobStatus::Queued);
        assert_eq!(store.job_events(job.id, 10).unwrap().len(), 1);
        assert_eq!(
            store.job_claim_next("runner", 20).unwrap().unwrap().status,
            JobStatus::Running
        );
        // Stopped before any process was recorded: ended on the spot.
        store.job_cancel(job.id, "x").unwrap();
        assert_eq!(store.job_delete_finished(i64::MAX).unwrap(), [job.id]);
        assert!(store.job_list(&JobQuery::default()).unwrap().is_empty());
        assert_eq!(titles(&store, &Query::default()), vec!["one"], "untouched");
    }

    #[test]
    fn moving_a_task_takes_its_subtasks_along() {
        let (_dir, path) = tmp_db();
        let mut store = Store::open(&path).unwrap();
        let root = store.insert(new_task("root")).unwrap();
        let mut child_input = new_task("child");
        child_input.parent_id = Some(root.id);
        let child = store.insert(child_input).unwrap();
        let mut leaf_input = new_task("leaf");
        leaf_input.parent_id = Some(child.id);
        let leaf = store.insert(leaf_input).unwrap();
        store.set_updated_at(child.id, 1);
        store.set_updated_at(leaf.id, 2);

        // An explicit move carries the whole subtree. Only the task asked about
        // counts as updated; the rest is carried along, each with a history entry.
        let moved = store
            .update(
                root.id,
                &TaskPatch {
                    project: Some("q".into()),
                    ..Default::default()
                },
                "alice",
            )
            .unwrap();
        assert_eq!(moved.project, "q");
        assert_eq!(
            (project_of(&store, child.id), project_of(&store, leaf.id)),
            ("q".to_string(), "q".to_string())
        );
        assert_eq!(store.get(child.id).unwrap().unwrap().updated_at, 1);
        let event = events_of(&store, leaf.id).pop().unwrap();
        assert_eq!(
            (event.field.as_deref(), event.actor.as_str()),
            (Some("project"), "alice")
        );

        // A task put under a parent in another project joins that parent's project.
        let other = store.insert(new_task("other")).unwrap();
        store
            .update(
                other.id,
                &TaskPatch {
                    parent_id: Some(Some(root.id)),
                    ..Default::default()
                },
                "alice",
            )
            .unwrap();
        assert_eq!(project_of(&store, other.id), "q");

        // An explicit project beats the parent's.
        let stray = store.insert(new_task("stray")).unwrap();
        store
            .update(
                stray.id,
                &TaskPatch {
                    parent_id: Some(Some(root.id)),
                    project: Some("solo".into()),
                    ..Default::default()
                },
                "alice",
            )
            .unwrap();
        assert_eq!(project_of(&store, stray.id), "solo");

        // A blank project is refused; a new one is created by the move.
        assert!(
            store
                .update(
                    root.id,
                    &TaskPatch {
                        project: Some(" ".into()),
                        ..Default::default()
                    },
                    "alice",
                )
                .is_err()
        );
        assert_eq!(names(&store.projects().unwrap()), ["q", "solo", "p"]);
    }

    #[test]
    fn concurrent_writers_serialize_instead_of_failing() {
        let (_dir, path) = tmp_db();
        let mut first = Store::open(&path).unwrap();
        let mut second = Store::open(&path).unwrap();
        let holder = first.immediate().unwrap(); // holds the write lock
        let writer = std::thread::spawn(move || {
            let started = std::time::Instant::now();
            let result = second.insert(new_task("from second"));
            (result.map(|t| t.title), started.elapsed())
        });
        std::thread::sleep(std::time::Duration::from_millis(400));
        holder.commit().unwrap();
        let (result, waited) = writer.join().unwrap();
        assert_eq!(result.unwrap(), "from second");
        assert!(
            waited >= std::time::Duration::from_millis(300),
            "waited {waited:?}"
        );
        assert_eq!(titles(&first, &Query::default()), vec!["from second"]);
    }
}
