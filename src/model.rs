//! Domain types shared by the CLI and the GUI, plus their JSON shape.

use chrono::{DateTime, SecondsFormat};
use serde::{Deserialize, Serialize, Serializer};

/// Current time as unix seconds (UTC). All timestamps in the store use this unit.
pub fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Unix seconds -> ISO 8601 (UTC), the shape every timestamp takes in JSON output.
pub fn iso(secs: i64) -> String {
    DateTime::from_timestamp(secs, 0)
        .map(|dt| dt.to_rfc3339_opts(SecondsFormat::Secs, true))
        .unwrap_or_else(|| secs.to_string())
}

pub(crate) fn ser_iso<S: Serializer>(secs: &i64, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&iso(*secs))
}

pub(crate) fn ser_iso_opt<S: Serializer>(secs: &Option<i64>, s: S) -> Result<S::Ok, S::Error> {
    match secs {
        Some(secs) => s.serialize_str(&iso(*secs)),
        None => s.serialize_none(),
    }
}

/// Lifecycle of a task. `is_open()` covers the statuses that still need work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Todo,
    Doing,
    Blocked,
    /// Work stopped without finishing — quota ran out, the session died — and
    /// is expected to resume. `tman scan` sets it from file activity.
    Break,
    Done,
    Cancelled,
}

impl Status {
    pub const ALL: [Status; 6] = [
        Status::Todo,
        Status::Doing,
        Status::Blocked,
        Status::Break,
        Status::Done,
        Status::Cancelled,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Status::Todo => "todo",
            Status::Doing => "doing",
            Status::Blocked => "blocked",
            Status::Break => "break",
            Status::Done => "done",
            Status::Cancelled => "cancelled",
        }
    }

    /// Accepts the canonical name plus the common synonyms agents and humans type.
    pub fn parse(input: &str) -> Option<Status> {
        let key = input.trim().to_ascii_lowercase().replace(['-', ' '], "_");
        Some(match key.as_str() {
            "todo" | "pending" | "new" | "backlog" | "to_do" | "not_started" => Status::Todo,
            "doing" | "in_progress" | "progress" | "active" | "running" | "started" | "wip" => {
                Status::Doing
            }
            "blocked" | "block" | "waiting" | "stuck" => Status::Blocked,
            "break" | "broke" | "interrupted" | "interrupt" | "paused" | "pause" | "halted"
            | "suspended" => Status::Break,
            "done" | "completed" | "complete" | "finished" | "closed" | "resolved" => Status::Done,
            "cancelled" | "canceled" | "cancel" | "dropped" | "wontfix" => Status::Cancelled,
            _ => return None,
        })
    }

    pub fn is_open(self) -> bool {
        matches!(
            self,
            Status::Todo | Status::Doing | Status::Blocked | Status::Break
        )
    }

    /// The statuses that still need work.
    pub fn open() -> Vec<Status> {
        vec![Status::Todo, Status::Doing, Status::Blocked, Status::Break]
    }

    /// ASCII mark in the checkbox convention, e.g. `[>]` for doing.
    /// Plain ASCII keeps columns aligned in every terminal and locale.
    pub fn symbol(self) -> &'static str {
        match self {
            Status::Todo => "[ ]",
            Status::Doing => "[>]",
            Status::Blocked => "[!]",
            Status::Break => "[~]",
            Status::Done => "[x]",
            Status::Cancelled => "[-]",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    Low,
    Normal,
    High,
    Urgent,
}

impl std::str::FromStr for Status {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Status::parse(s).ok_or_else(|| {
            format!("unknown status '{s}' (todo, doing, blocked, break, done, cancelled)")
        })
    }
}

impl Priority {
    pub const DEFAULT: Priority = Priority::Normal;

    pub fn as_str(self) -> &'static str {
        match self {
            Priority::Low => "low",
            Priority::Normal => "normal",
            Priority::High => "high",
            Priority::Urgent => "urgent",
        }
    }

    pub fn parse(input: &str) -> Option<Priority> {
        Some(match input.trim().to_ascii_lowercase().as_str() {
            "low" | "l" | "0" => Priority::Low,
            "normal" | "n" | "med" | "medium" | "1" => Priority::Normal,
            "high" | "h" | "2" => Priority::High,
            "urgent" | "u" | "critical" | "3" => Priority::Urgent,
            _ => return None,
        })
    }

    pub fn level(self) -> i64 {
        match self {
            Priority::Low => 0,
            Priority::Normal => 1,
            Priority::High => 2,
            Priority::Urgent => 3,
        }
    }

    pub fn from_level(level: i64) -> Priority {
        match level {
            0 => Priority::Low,
            2 => Priority::High,
            3.. => Priority::Urgent,
            _ => Priority::Normal,
        }
    }
}

impl std::str::FromStr for Priority {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Priority::parse(s)
            .ok_or_else(|| format!("unknown priority '{s}' (low, normal, high, urgent)"))
    }
}

/// Progress of a task's direct subtasks (`done` counts cancelled ones too).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ChildStats {
    pub total: i64,
    pub done: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Task {
    pub id: i64,
    pub project: String,
    /// Directory whose file activity stands for work on this task; see `tman scan`.
    pub workdir: Option<String>,
    pub parent_id: Option<i64>,
    pub title: String,
    pub description: String,
    pub status: Status,
    pub priority: Priority,
    pub assignee: Option<String>,
    pub tags: Vec<String>,
    #[serde(serialize_with = "ser_iso_opt")]
    pub due_at: Option<i64>,
    #[serde(serialize_with = "ser_iso")]
    pub created_at: i64,
    #[serde(serialize_with = "ser_iso")]
    pub updated_at: i64,
    pub created_by: String,
    pub updated_by: String,
    #[serde(serialize_with = "ser_iso_opt")]
    pub deleted_at: Option<i64>,
    /// Filled in by the store on read; not a column.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub children: Option<ChildStats>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    Created,
    Updated,
    Note,
    Deleted,
    Restored,
}

impl EventKind {
    pub fn as_str(self) -> &'static str {
        match self {
            EventKind::Created => "created",
            EventKind::Updated => "updated",
            EventKind::Note => "note",
            EventKind::Deleted => "deleted",
            EventKind::Restored => "restored",
        }
    }

    pub fn parse(input: &str) -> Option<EventKind> {
        Some(match input {
            "created" => EventKind::Created,
            "updated" => EventKind::Updated,
            "note" => EventKind::Note,
            "deleted" => EventKind::Deleted,
            "restored" => EventKind::Restored,
            _ => return None,
        })
    }
}

/// One append-only history record: a field change, a note, or a lifecycle event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Event {
    pub id: i64,
    pub task_id: i64,
    #[serde(serialize_with = "ser_iso")]
    pub at: i64,
    pub actor: String,
    pub kind: EventKind,
    pub field: Option<String>,
    pub old_value: Option<String>,
    pub new_value: Option<String>,
    pub body: Option<String>,
}

/// One history record, read the same whether it is a task's or a job's: the
/// two keep their history in different tables, and both are shown as a story
/// of who changed what, when.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry<'a> {
    pub at: i64,
    pub actor: &'a str,
    pub kind: EventKind,
    pub field: Option<&'a str>,
    pub old_value: Option<&'a str>,
    pub new_value: Option<&'a str>,
    pub body: Option<&'a str>,
}

pub trait HistoryEntry {
    fn entry(&self) -> Entry<'_>;
}

impl HistoryEntry for Event {
    fn entry(&self) -> Entry<'_> {
        Entry {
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

/// A project and how its live tasks stand. Every project a task refers to has
/// a row, whether added ahead of time or created by the first task named after it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProjectSummary {
    pub project: String,
    pub description: String,
    /// The project's directories, in the order they were attached: its
    /// repositories, worktrees, resource directories. Running tman under one
    /// means this project, and a task without a directory of its own is watched
    /// for interruptions in all of them.
    pub dirs: Vec<String>,
    pub total: i64,
    pub open: i64,
    pub blocked: i64,
    pub broken: i64,
    pub done: i64,
    #[serde(serialize_with = "ser_iso_opt")]
    pub last_activity: Option<i64>,
    #[serde(serialize_with = "ser_iso")]
    pub created_at: i64,
    pub created_by: String,
}

/// Orders `items` (indices into an already sorted task list, in list order)
/// parent-first and returns `(item, depth)` pairs. `parent_of` maps an item to
/// its parent's index. Depth is relative to the items present, so a child whose
/// parent is filtered out becomes a top-level row.
pub fn tree_order(
    items: &[usize],
    parent_of: impl Fn(usize) -> Option<usize>,
) -> Vec<(usize, usize)> {
    use std::collections::{HashMap, HashSet};
    let present: HashSet<usize> = items.iter().copied().collect();
    let mut children: HashMap<Option<usize>, Vec<usize>> = HashMap::new();
    for &item in items {
        let parent = parent_of(item).filter(|p| present.contains(p));
        children.entry(parent).or_default().push(item);
    }
    let mut out = Vec::with_capacity(items.len());
    fn walk(
        node: Option<usize>,
        depth: usize,
        children: &HashMap<Option<usize>, Vec<usize>>,
        out: &mut Vec<(usize, usize)>,
    ) {
        let Some(child_items) = children.get(&node) else {
            return;
        };
        for &item in child_items {
            out.push((item, depth));
            walk(Some(item), depth + 1, children, out);
        }
    }
    walk(None, 0, &children, &mut out);
    out
}

/// `tree_order` over a whole task list: returns `(index into tasks, depth)`.
pub fn tree_order_tasks(tasks: &[Task]) -> Vec<(usize, usize)> {
    let index: std::collections::HashMap<i64, usize> =
        tasks.iter().enumerate().map(|(i, t)| (t.id, i)).collect();
    let items: Vec<usize> = (0..tasks.len()).collect();
    tree_order(&items, |i| {
        tasks[i].parent_id.and_then(|p| index.get(&p).copied())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(id: i64, parent_id: Option<i64>) -> Task {
        Task {
            id,
            parent_id,
            project: "p".into(),
            workdir: None,
            title: format!("t{id}"),
            description: String::new(),
            status: Status::Todo,
            priority: Priority::Normal,
            assignee: None,
            tags: vec![],
            due_at: None,
            created_at: 0,
            updated_at: 0,
            created_by: String::new(),
            updated_by: String::new(),
            deleted_at: None,
            children: None,
        }
    }

    #[test]
    fn status_parse_accepts_synonyms() {
        assert_eq!(Status::parse("In Progress"), Some(Status::Doing));
        assert_eq!(Status::parse("canceled"), Some(Status::Cancelled));
        assert_eq!(Status::parse("nope"), None);
        assert_eq!(Status::parse("interrupted"), Some(Status::Break));
        assert_eq!(Status::parse("paused"), Some(Status::Break));
        assert!(Status::Doing.is_open() && Status::Break.is_open() && !Status::Done.is_open());
    }

    #[test]
    fn iso_is_utc_rfc3339() {
        assert_eq!(iso(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso(1_767_225_600), "2026-01-01T00:00:00Z");
    }

    #[test]
    fn json_uses_snake_case_and_iso_times() {
        let mut t = task(7, None);
        t.status = Status::Doing;
        t.created_at = 0;
        let v: serde_json::Value = serde_json::to_value(&t).unwrap();
        assert_eq!(v["status"], "doing");
        assert_eq!(v["priority"], "normal");
        assert_eq!(v["created_at"], "1970-01-01T00:00:00Z");
        assert_eq!(v["due_at"], serde_json::Value::Null);
        assert!(v.get("children").is_none());
    }

    #[test]
    fn tree_order_nests_under_visible_parent_only() {
        // 1 is absent, so 2 is top-level; 3 and 4 hang under 2, 5 under 3.
        let tasks = [
            task(2, Some(1)),
            task(3, Some(2)),
            task(4, Some(2)),
            task(5, Some(3)),
        ];
        assert_eq!(
            tree_order_tasks(&tasks),
            vec![(0, 0), (1, 1), (3, 2), (2, 1)]
        );
    }
}
