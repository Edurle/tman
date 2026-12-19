//! Command-line interface: argument definitions and command handlers.

use std::collections::HashMap;
use std::io::Read as _;
use std::path::PathBuf;

use anyhow::{Result, bail};
use clap::{Args, Parser, Subcommand};
use serde::Serialize;

use crate::config::{self, Context};
use crate::format::{self as fmt, Cell};
use crate::gui;
use crate::jobs;
use crate::mcp;
use crate::model::*;
use crate::scan::{self, ScanOptions, Verdict};
use crate::store::{
    self, DeletedFilter, NewTask, ParentFilter, ProjectPatch, Query, Store, TagEdit, TaskPatch,
};

#[derive(Parser)]
#[command(
    name = "tman",
    version,
    about = "Task ledger for agents and humans: record, query and watch task state",
    after_help = "Run `tman guide` for the short protocol reference."
)]
pub struct Cli {
    #[command(flatten)]
    pub global: GlobalArgs,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Args, Clone)]
pub struct GlobalArgs {
    /// Database file [env: TM_DB_PATH=]
    #[arg(long, global = true, value_name = "PATH")]
    pub db: Option<std::path::PathBuf>,
    /// Project to work on [env: TM_PROJECT=]
    #[arg(long, global = true, value_name = "NAME")]
    pub project: Option<String>,
    /// Name recorded on every change [env: TM_ACTOR=]
    #[arg(long, global = true, value_name = "NAME")]
    pub actor: Option<String>,
    /// Print JSON instead of human-readable text
    #[arg(long, global = true)]
    pub json: bool,
}

#[derive(Subcommand)]
pub enum Command {
    /// Create a task and print its id
    Add {
        title: String,
        /// Longer description
        #[arg(short, long)]
        desc: Option<String>,
        #[arg(short, long)]
        priority: Option<Priority>,
        /// Tag (repeatable, commas allowed)
        #[arg(long = "tag", value_name = "TAG", value_delimiter = ',')]
        tags: Vec<String>,
        /// Make it a subtask of this task
        #[arg(long)]
        parent: Option<i64>,
        /// Due date: 2026-12-31, "2026-12-31 18:00", 90m/3h/2d/1w
        #[arg(long)]
        due: Option<String>,
        /// Who is responsible
        #[arg(short, long)]
        assignee: Option<String>,
        /// Initial status (default: todo)
        #[arg(short, long)]
        status: Option<Status>,
        /// Directory watched for interruption (default: the enclosing git repository)
        #[arg(long)]
        workdir: Option<PathBuf>,
    },
    /// List tasks (open ones by default, subtasks indented)
    #[command(alias = "ls")]
    List(ListArgs),
    /// Show one task with its subtasks and history
    Show {
        id: i64,
        /// How many history entries to show
        #[arg(short = 'n', long)]
        limit: Option<usize>,
    },
    /// Change fields of a task
    Update {
        id: i64,
        #[command(flatten)]
        args: UpdateArgs,
    },
    /// Move tasks to doing
    Start {
        #[arg(required = true, value_name = "ID")]
        ids: Vec<i64>,
        #[arg(short, long)]
        note: Option<String>,
        /// Set the directory watched for interruption
        #[arg(long)]
        workdir: Option<PathBuf>,
    },
    /// Move tasks to done
    Done {
        #[arg(required = true, value_name = "ID")]
        ids: Vec<i64>,
        #[arg(short, long)]
        note: Option<String>,
    },
    /// Move tasks to blocked
    Block {
        #[arg(required = true, value_name = "ID")]
        ids: Vec<i64>,
        #[arg(short, long)]
        note: Option<String>,
    },
    /// Move tasks to break: interrupted, expected to resume
    Break {
        #[arg(required = true, value_name = "ID")]
        ids: Vec<i64>,
        #[arg(short, long)]
        note: Option<String>,
    },
    /// Detect interrupted tasks from working-directory activity
    Scan(ScanArgs),
    /// Move tasks back to todo
    Reopen {
        #[arg(required = true, value_name = "ID")]
        ids: Vec<i64>,
        #[arg(short, long)]
        note: Option<String>,
    },
    /// Move tasks to cancelled
    Cancel {
        #[arg(required = true, value_name = "ID")]
        ids: Vec<i64>,
        #[arg(short, long)]
        note: Option<String>,
    },
    /// Move tasks to an explicit status: tman status <STATUS> <ID>...
    Status {
        status: Status,
        #[arg(required = true, value_name = "ID")]
        ids: Vec<i64>,
        #[arg(short, long)]
        note: Option<String>,
    },
    /// Assign a task to yourself and start it
    Claim {
        id: i64,
        /// Take it over from the current assignee
        #[arg(long)]
        force: bool,
    },
    /// Add a progress note (text "-" reads stdin)
    Note {
        id: i64,
        #[arg(value_name = "TEXT")]
        text: Option<String>,
    },
    /// One task's history (oldest first), or recent activity (newest first)
    Log {
        id: Option<i64>,
        #[arg(short = 'n', long)]
        limit: Option<usize>,
        /// Cover every project, not just the current one
        #[arg(long)]
        all_projects: bool,
    },
    /// Soft-delete tasks and their subtasks
    Delete {
        #[arg(required = true, value_name = "ID")]
        ids: Vec<i64>,
    },
    /// Undo delete
    Restore {
        #[arg(required = true, value_name = "ID")]
        ids: Vec<i64>,
    },
    /// Move tasks to another project, subtasks included: tman move <PROJECT> <ID>...
    Move {
        project: String,
        #[arg(required = true, value_name = "ID")]
        ids: Vec<i64>,
        #[arg(short, long)]
        note: Option<String>,
    },
    /// Add, inspect and organise projects, which tasks belong to
    Project {
        #[command(subcommand)]
        command: ProjectCommand,
    },
    /// Per-project task counts
    Projects,
    /// Run shell commands in the background: queue them, watch them, pause and stop them
    Job {
        #[command(subcommand)]
        command: jobs::cli::JobCommand,
    },
    /// Open the desktop viewer
    Gui {
        /// Cover every project instead of the current one
        #[arg(long)]
        all_projects: bool,
        /// Start with this task selected
        #[arg(long, conflicts_with = "job")]
        select: Option<i64>,
        /// Start on the jobs page with this job selected
        #[arg(long)]
        job: Option<i64>,
    },
    /// Print the database path and current project
    Path,
    /// Short protocol reference for agents
    Guide,
    /// Serve tman's commands as MCP tools over stdio, for editors and agents
    Mcp,
}

#[derive(Subcommand)]
pub enum ProjectCommand {
    /// Create a project, ahead of its first task
    Add {
        name: String,
        /// What the project is
        #[arg(short, long)]
        desc: Option<String>,
        /// A directory of the project: a repository, a worktree, resources (repeatable, commas allowed)
        #[arg(long, value_name = "DIR", value_delimiter = ',')]
        workdir: Vec<PathBuf>,
    },
    /// List projects with their task counts
    #[command(alias = "ls")]
    List,
    /// One project: what it is, its directories, what is open
    Show { name: String },
    /// Change a project's description
    Set {
        name: String,
        /// Replace the description (empty clears it)
        #[arg(short, long)]
        desc: Option<String>,
    },
    /// Attach directories to a project
    AddDir {
        name: String,
        #[arg(required = true, value_name = "DIR")]
        dirs: Vec<PathBuf>,
    },
    /// Detach directories from a project
    RemoveDir {
        name: String,
        #[arg(required = true, value_name = "DIR")]
        dirs: Vec<String>,
    },
    /// Rename a project; its tasks follow
    Rename { name: String, new_name: String },
    /// Remove a project; its tasks are moved to another one first
    Remove {
        name: String,
        /// Move its tasks to this project
        #[arg(long)]
        to: Option<String>,
        /// Move its tasks to _default
        #[arg(long)]
        force: bool,
    },
}

#[derive(Args)]
pub struct ListArgs {
    /// Only these statuses; "open" means todo+doing+blocked+break
    #[arg(short, long = "status", value_name = "STATUS", value_delimiter = ',')]
    statuses: Vec<StatusFilter>,
    /// Include done and cancelled tasks
    #[arg(long)]
    all: bool,
    /// Show deleted tasks instead of live ones
    #[arg(long)]
    deleted: bool,
    #[arg(short = 'a', long)]
    assignee: Option<String>,
    #[arg(long)]
    tag: Option<String>,
    /// Search title and description
    #[arg(short = 'q', long)]
    search: Option<String>,
    /// Only tasks without a parent
    #[arg(long)]
    top: bool,
    /// Only direct subtasks of this task
    #[arg(long)]
    parent: Option<i64>,
    /// Every project, not just the current one
    #[arg(long)]
    all_projects: bool,
    #[arg(short = 'n', long)]
    limit: Option<usize>,
    /// No indentation for subtasks
    #[arg(long)]
    flat: bool,
}

#[derive(Args)]
pub struct ScanArgs {
    /// Quiet time before a doing task counts as interrupted (90s, 45m, 3h, 2d) [env: TM_BREAK_AFTER=]
    #[arg(long, value_name = "DURATION")]
    after: Option<String>,
    /// Report what would change, without writing
    #[arg(long)]
    dry_run: bool,
    /// Every project, not just the current one
    #[arg(long)]
    all_projects: bool,
    /// Extra directory name to skip (repeatable, commas allowed)
    #[arg(long, value_name = "NAME", value_delimiter = ',')]
    ignore: Vec<String>,
}

#[derive(Args)]
pub struct UpdateArgs {
    #[arg(short, long)]
    title: Option<String>,
    /// Replace the description (empty clears it)
    #[arg(short, long)]
    desc: Option<String>,
    #[arg(short, long)]
    priority: Option<Priority>,
    /// Add tags (repeatable, commas allowed)
    #[arg(long = "tag", value_name = "TAG", value_delimiter = ',')]
    add_tags: Vec<String>,
    /// Remove tags
    #[arg(long = "untag", value_name = "TAG", value_delimiter = ',')]
    remove_tags: Vec<String>,
    /// Replace all tags (empty clears them)
    #[arg(long, value_name = "TAG", value_delimiter = ',')]
    tags: Option<Vec<String>>,
    /// Re-parent under this task
    #[arg(long)]
    parent: Option<i64>,
    /// Make it a top-level task
    #[arg(long)]
    unparent: bool,
    /// Set the directory watched for interruption (empty forgets it)
    #[arg(long)]
    workdir: Option<String>,
    /// Due date: 2026-12-31, "2026-12-31 18:00", 90m/3h/2d/1w, none
    #[arg(long)]
    due: Option<String>,
    /// Assign to someone (empty unassigns)
    #[arg(short, long)]
    assignee: Option<String>,
    #[arg(short, long)]
    status: Option<Status>,
}

/// `--status` value: one status or the `open` shorthand.
#[derive(Debug, Clone)]
enum StatusFilter {
    Open,
    One(Status),
}

impl std::str::FromStr for StatusFilter {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.trim().eq_ignore_ascii_case("open") {
            Ok(StatusFilter::Open)
        } else {
            Status::from_str(s).map(StatusFilter::One)
        }
    }
}

impl StatusFilter {
    /// Distinct statuses in canonical order; `None` when no filter was given.
    fn resolve(filters: &[StatusFilter]) -> Option<Vec<Status>> {
        if filters.is_empty() {
            return None;
        }
        let selected: Vec<Status> = Status::ALL
            .into_iter()
            .filter(|status| {
                filters.iter().any(|f| match f {
                    StatusFilter::Open => status.is_open(),
                    StatusFilter::One(one) => one == status,
                })
            })
            .collect();
        Some(selected)
    }
}

/// Parses a due date. `Ok(None)` means "remove the due date".
fn parse_due(input: &str) -> Result<Option<i64>> {
    let input = input.trim();
    if matches!(input, "" | "-" | "none" | "clear" | "null") {
        return Ok(None);
    }
    if let Ok(secs) = input.parse::<i64>() {
        if secs < 100_000_000 {
            bail!("due date '{input}' is not a valid unix timestamp");
        }
        return Ok(Some(secs));
    }
    // Relative: `90m`, `3h`, `2d`, `1w`.
    if let Some(secs) = config::parse_span(input) {
        return Ok(Some(now() + secs));
    }
    let normalized = input.replace('T', " ");
    for pattern in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%d %H:%M"] {
        if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(&normalized, pattern) {
            return Ok(Some(local_timestamp(dt)));
        }
    }
    if let Ok(date) = chrono::NaiveDate::parse_from_str(input, "%Y-%m-%d") {
        // A bare date is due at the end of that local day.
        let end_of_day = date
            .and_hms_opt(23, 59, 0)
            .ok_or_else(|| anyhow::anyhow!("invalid date '{input}'"))?;
        return Ok(Some(local_timestamp(end_of_day)));
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(input) {
        return Ok(Some(dt.timestamp()));
    }
    bail!(
        "cannot parse due date '{input}' (use YYYY-MM-DD, 'YYYY-MM-DD HH:MM', RFC 3339, or 90m/3h/2d/1w)"
    )
}

fn local_timestamp(dt: chrono::NaiveDateTime) -> i64 {
    use chrono::TimeZone as _;
    chrono::Local
        .from_local_datetime(&dt)
        .earliest()
        .map(|dt| dt.timestamp())
        .unwrap_or_else(now)
}

/// Executes the parsed command line. Errors are returned for `main` to report.
pub fn run(cli: Cli) -> Result<()> {
    let global = &cli.global;
    let mut ctx = Context::new(
        global.db.as_deref(),
        global.project.as_deref(),
        global.actor.as_deref(),
    );
    if matches!(cli.command, Command::Guide) {
        print!("{}", GUIDE);
        return Ok(());
    }
    // The server runs each command as a child process; it opens no database here.
    if matches!(cli.command, Command::Mcp) {
        return mcp::serve();
    }
    // Which project the current directory means can depend on the database, so
    // that opens first; `path` reports the answer and opens it too.
    let mut store = Store::open(&ctx.db_path)?;
    let registered = store.project_dirs()?;
    ctx.locate(&registered);
    if matches!(cli.command, Command::Path) {
        let workdir = config::current_workdir(&registered);
        if global.json {
            print_json(&serde_json::json!({
                "db": ctx.db_path,
                "project": ctx.project,
                "workdir": workdir,
            }))?;
        } else {
            println!("db      {}", ctx.db_path.display());
            println!("project {}", ctx.project);
            if let Some(workdir) = workdir {
                println!("workdir {workdir}");
            }
        }
        return Ok(());
    }
    let json = global.json;
    let color = fmt::color_enabled();
    let actor = ctx.actor.as_str();

    match cli.command {
        Command::Add {
            title,
            desc,
            priority,
            tags,
            parent,
            due,
            assignee,
            status,
            workdir,
        } => {
            let task = store.insert(NewTask {
                project: ctx.project.clone(),
                workdir: workdir_value(workdir).or_else(|| config::current_workdir(&registered)),
                parent_id: parent,
                title,
                description: desc.unwrap_or_default(),
                status: status.unwrap_or(Status::Todo),
                priority: priority.unwrap_or(Priority::DEFAULT),
                assignee,
                tags: store::normalize_tags(tags),
                due_at: due.as_deref().map(parse_due).transpose()?.flatten(),
                actor: actor.to_string(),
            })?;
            if json {
                print_json(&task)?;
            } else {
                // Bare id, so `id=$(tman add ...)` works.
                println!("{}", task.id);
            }
        }
        Command::List(args) => list(&mut store, &ctx, &args, json, color)?,
        Command::Show { id, limit } => show(&mut store, id, limit, json, color)?,
        Command::Update { id, args } => {
            let patch = args.patch()?;
            let task = store.update(id, &patch, actor)?;
            print_result(json, &task, color)?;
        }
        Command::Start { ids, note, workdir } => set_status(
            &mut store,
            &ids,
            Status::Doing,
            note,
            actor,
            json,
            color,
            workdir_value(workdir),
        )?,
        Command::Done { ids, note } => set_status(
            &mut store,
            &ids,
            Status::Done,
            note,
            actor,
            json,
            color,
            None,
        )?,
        Command::Block { ids, note } => set_status(
            &mut store,
            &ids,
            Status::Blocked,
            note,
            actor,
            json,
            color,
            None,
        )?,
        Command::Break { ids, note } => set_status(
            &mut store,
            &ids,
            Status::Break,
            note,
            actor,
            json,
            color,
            None,
        )?,
        Command::Scan(args) => scan(&mut store, &ctx, &args, actor, json, color)?,
        Command::Reopen { ids, note } => set_status(
            &mut store,
            &ids,
            Status::Todo,
            note,
            actor,
            json,
            color,
            None,
        )?,
        Command::Cancel { ids, note } => set_status(
            &mut store,
            &ids,
            Status::Cancelled,
            note,
            actor,
            json,
            color,
            None,
        )?,
        Command::Status { ids, status, note } => {
            set_status(&mut store, &ids, status, note, actor, json, color, None)?
        }
        Command::Claim { id, force } => {
            let task = store.claim(id, actor, force)?;
            print_result(json, &task, color)?;
        }
        Command::Note { id, text } => {
            let text = match text {
                Some(text) if text != "-" => text,
                _ => {
                    let mut buffer = String::new();
                    std::io::stdin().read_to_string(&mut buffer)?;
                    buffer
                }
            };
            let event = store.add_note(id, actor, &text)?;
            if json {
                print_json(&event)?;
            } else {
                println!("{} noted", paint_id(id, color));
            }
        }
        Command::Log {
            id,
            limit,
            all_projects,
        } => log(&store, &ctx, id, limit, all_projects, json, color)?,
        Command::Delete { ids } => delete(&mut store, &ids, actor, json, color, true)?,
        Command::Restore { ids } => delete(&mut store, &ids, actor, json, color, false)?,
        Command::Move { project, ids, note } => {
            let (updated, errors) = edit_each(&mut store, &ids, actor, || TaskPatch {
                project: Some(project.clone()),
                note: note.clone(),
                ..TaskPatch::default()
            });
            print_tasks(json, color, &updated)?;
            combine_errors(errors)?;
        }
        Command::Project { command } => project(&mut store, &ctx, &command, actor, json, color)?,
        Command::Projects => projects(&store, &ctx, false, json, color)?,
        Command::Job { command } => match command {
            // The runner keeps the database to itself; it is started apart.
            jobs::cli::JobCommand::Run => {
                if !jobs::runner::run(&ctx.db_path, &jobs::runner::Options::default())? {
                    println!("another job runner is already at work on this database");
                }
            }
            command => jobs::cli::run(&mut store, &ctx, &command, json, color)?,
        },
        Command::Gui {
            all_projects,
            select,
            job,
        } => {
            let scope = if all_projects {
                gui::Scope::All
            } else {
                gui::Scope::Project(ctx.project.clone())
            };
            let start = match job {
                Some(id) => gui::Start::Jobs { selected: Some(id) },
                None => gui::Start::Tasks { selected: select },
            };
            gui::run(ctx.db_path.clone(), scope, ctx.project.clone(), start)?
        }
        Command::Mcp | Command::Path | Command::Guide => unreachable!("handled above"),
    }
    Ok(())
}

impl UpdateArgs {
    fn patch(&self) -> Result<TaskPatch> {
        if self.tags.is_some() && (!self.add_tags.is_empty() || !self.remove_tags.is_empty()) {
            bail!("--tags replaces every tag, so it cannot be combined with --tag or --untag");
        }
        if self.parent.is_some() && self.unparent {
            bail!("--parent and --unparent are mutually exclusive");
        }
        Ok(TaskPatch {
            title: self.title.clone(),
            description: self.desc.clone(),
            status: self.status,
            priority: self.priority,
            assignee: self.assignee.clone().map(Some),
            workdir: self.workdir.clone().map(Some),
            parent_id: if self.unparent {
                Some(None)
            } else {
                self.parent.map(Some)
            },
            due_at: self.due.as_deref().map(parse_due).transpose()?,
            tags: if let Some(tags) = &self.tags {
                Some(TagEdit::Replace(store::normalize_tags(
                    tags.iter().cloned(),
                )))
            } else if !self.add_tags.is_empty() {
                Some(TagEdit::Add(self.add_tags.clone()))
            } else if !self.remove_tags.is_empty() {
                Some(TagEdit::Remove(self.remove_tags.clone()))
            } else {
                None
            },
            note: None,
            project: None,
        })
    }
}

pub(crate) fn paint_id(id: i64, color: bool) -> String {
    fmt::paint(color, fmt::DIM, &format!("#{id}"))
}

pub(crate) fn print_json<T: Serialize + ?Sized>(value: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn print_result(json: bool, task: &Task, color: bool) -> Result<()> {
    if json {
        print_json(task)
    } else {
        println!("{}", fmt::task_line(color, task));
        Ok(())
    }
}

fn list(store: &mut Store, ctx: &Context, args: &ListArgs, json: bool, color: bool) -> Result<()> {
    let statuses = match StatusFilter::resolve(&args.statuses) {
        Some(statuses) => Some(statuses),
        // Closed tasks are the point of --all/--deleted, so they are not filtered out there.
        None if args.all || args.deleted => None,
        None => Some(Status::open()),
    };
    let query = Query {
        project: (!args.all_projects).then(|| ctx.project.clone()),
        statuses,
        assignee: args.assignee.clone(),
        tag: args.tag.clone(),
        text: args.search.clone(),
        parent: if args.top {
            ParentFilter::TopLevel
        } else if let Some(parent) = args.parent {
            ParentFilter::ChildrenOf(parent)
        } else {
            ParentFilter::Any
        },
        deleted: if args.deleted {
            DeletedFilter::Only
        } else {
            DeletedFilter::Exclude
        },
        limit: None,
    };
    let tasks = store.list(&query)?;
    let order = tree_order_tasks(&tasks);
    let order = match args.limit {
        Some(limit) => &order[..order.len().min(limit)],
        None => &order[..],
    };
    if json {
        let shown: Vec<&Task> = order.iter().map(|&(i, _)| &tasks[i]).collect();
        return print_json(&shown);
    }
    if order.is_empty() {
        // An implicit open-only filter hides closed matches; say so instead of looking empty.
        let hidden = if args.statuses.is_empty() && !args.all && !args.deleted {
            let mut wider = query.clone();
            wider.statuses = None;
            store.list(&wider)?.len()
        } else {
            0
        };
        if hidden > 0 {
            println!("No open tasks. Matching closed tasks: {hidden} (add --all to show).");
        } else if let Some(hint) = other_projects(store, &query)? {
            println!("No tasks. {hint}");
        } else {
            println!("No tasks.");
        }
        return Ok(());
    }
    print_task_table(color, &tasks, order, args.flat);

    let now = now();
    // Interruptions are only detected by `tman scan` (or the GUI); nudge when
    // neither has run for a while and something could have gone quiet.
    let project_dirs: HashMap<String, Vec<String>> = store
        .projects()?
        .into_iter()
        .map(|project| (project.project, project.dirs))
        .collect();
    let no_dirs: Vec<String> = Vec::new();
    if tasks.iter().any(|task| {
        task.status == Status::Doing
            && !scan::watched_dirs(task, project_dirs.get(&task.project).unwrap_or(&no_dirs))
                .is_empty()
    }) {
        let last = store
            .meta_get(scan::LAST_SCAN_KEY)?
            .and_then(|value| value.parse::<i64>().ok());
        if last.is_none_or(|at| now - at > 15 * 60) {
            let when = last.map_or_else(
                || "never run".to_string(),
                |at| format!("last run {} ago", fmt::elapsed(now - at)),
            );
            eprintln!("note: the interrupted-task scan is stale ({when}); run `tman scan`.");
        }
    }
    Ok(())
}

/// The list table: `tasks` nested as `order` says, as `(index, depth)` pairs.
fn print_task_table(color: bool, tasks: &[Task], order: &[(usize, usize)], flat: bool) {
    let now = now();
    let header = [
        "#", "MARK", "P", "TITLE", "ASSIGNEE", "TAGS", "DUE", "UPDATED",
    ];
    let rows: Vec<Vec<Cell>> = order
        .iter()
        .map(|&(i, depth)| {
            let task = &tasks[i];
            let closed = !task.status.is_open();
            let mut title = if flat || depth == 0 {
                String::new()
            } else {
                format!("{}> ", "  ".repeat(depth))
            };
            title.push_str(&task.title);
            if let Some(progress) = fmt::progress_label(&task.children) {
                title.push_str(&format!(" [{progress}]"));
            }
            vec![
                Cell::plain(task.id.to_string()),
                Cell::colored(task.status.symbol(), fmt::status_color(task.status)),
                Cell {
                    text: fmt::priority_label(task).to_string(),
                    color: fmt::priority_color(task),
                },
                Cell {
                    text: title,
                    color: closed.then_some(fmt::DIM),
                },
                Cell::plain(task.assignee.as_deref().unwrap_or("")),
                Cell::plain(task.tags.join(",")),
                task.due_at
                    .map(|due| Cell {
                        text: fmt::due_phrase(due, now),
                        color: (due < now).then_some(fmt::RED),
                    })
                    .unwrap_or_else(|| Cell::plain("")),
                Cell::plain(fmt::relative_time(task.updated_at, now)),
            ]
        })
        .collect();
    print!("{}", fmt::render_table(color, &header, &rows));
}

/// Resolves every directory flag: absolute, canonical when it exists. Blank
/// ones are dropped.
fn dirs_value(flags: &[PathBuf]) -> Vec<String> {
    flags
        .iter()
        .filter_map(|flag| workdir_value(Some(flag.clone())))
        .collect()
}

/// Resolves `--workdir`: absolute, canonical when it exists. Blank clears it.
pub(crate) fn workdir_value(flag: Option<PathBuf>) -> Option<String> {
    let path = flag?;
    if path.as_os_str().is_empty() {
        return None;
    }
    let absolute = match (path.is_absolute(), std::env::current_dir()) {
        (true, _) | (false, Err(_)) => path,
        (false, Ok(cwd)) => cwd.join(path),
    };
    let resolved = std::fs::canonicalize(&absolute).unwrap_or(absolute);
    Some(resolved.to_string_lossy().into_owned())
}

/// `tman scan`: moves quiet doing tasks to break and resumes the ones whose work returned.
fn scan(
    store: &mut Store,
    ctx: &Context,
    args: &ScanArgs,
    actor: &str,
    json: bool,
    color: bool,
) -> Result<()> {
    let options = ScanOptions {
        after: config::break_after(args.after.as_deref())?,
        dry_run: args.dry_run,
        actor: actor.to_string(),
        ignore: config::scan_ignore(&args.ignore),
    };
    let previous = store
        .meta_get(scan::LAST_SCAN_KEY)?
        .and_then(|value| value.parse::<i64>().ok());
    let report = scan::run(
        store,
        (!args.all_projects).then_some(ctx.project.as_str()),
        &options,
        now(),
    )?;
    if json {
        return print_json(&report);
    }

    let last = previous.map_or_else(
        || "never".to_string(),
        |at| format!("{} ago", fmt::elapsed(now() - at)),
    );
    println!(
        "Checked {} doing/break task(s); break after {} (last scan {last}).",
        report.tasks.len(),
        fmt::elapsed(options.after)
    );
    if report.tasks.is_empty() {
        println!("Nothing to check.");
        return Ok(());
    }
    let rows: Vec<Vec<Cell>> = report
        .tasks
        .iter()
        .map(|scanned| {
            let task = &scanned.task;
            let (result, result_color) = describe_verdict(scanned.action);
            let idle_color = match scanned.idle_seconds {
                Some(idle) if idle >= options.after => fmt::YELLOW,
                _ => fmt::DIM,
            };
            vec![
                Cell::plain(task.id.to_string()),
                Cell::colored(task.status.symbol(), fmt::status_color(task.status)),
                Cell::plain(task.title.clone()),
                Cell::colored(
                    scanned
                        .idle_seconds
                        .map_or_else(|| "-".to_string(), fmt::elapsed),
                    idle_color,
                ),
                Cell {
                    text: result,
                    color: result_color,
                },
            ]
        })
        .collect();
    print!(
        "{}",
        fmt::render_table(color, &["#", "MARK", "TITLE", "IDLE", "RESULT"], &rows)
    );

    let with = |verdict: Verdict| -> String {
        let ids: Vec<String> = report
            .tasks
            .iter()
            .filter(|scanned| scanned.action == verdict)
            .map(|scanned| format!("#{}", scanned.task.id))
            .collect();
        if ids.is_empty() {
            "none".to_string()
        } else {
            ids.join(", ")
        }
    };
    if options.dry_run {
        println!(
            "Dry run, nothing written. Would break: {}. Would resume: {}.",
            with(Verdict::Break),
            with(Verdict::Resume)
        );
    } else {
        println!(
            "Moved to break: {}. Resumed: {}.",
            with(Verdict::Break),
            with(Verdict::Resume)
        );
    }
    Ok(())
}

fn describe_verdict(verdict: Verdict) -> (String, Option<&'static str>) {
    match verdict {
        Verdict::Active => ("active".to_string(), None),
        Verdict::Break => ("-> break".to_string(), Some(fmt::MAGENTA)),
        Verdict::Resume => ("-> doing again".to_string(), Some(fmt::CYAN)),
        Verdict::StillBroken => ("stays break".to_string(), Some(fmt::DIM)),
        Verdict::ManualBreak => ("set by hand".to_string(), Some(fmt::DIM)),
        Verdict::NoWorkdir => (
            "no workdir (task or project: --workdir DIR)".to_string(),
            Some(fmt::DIM),
        ),
        Verdict::MissingWorkdir => ("workdir missing".to_string(), Some(fmt::DIM)),
    }
}

/// When a project-scoped query comes back empty, names the projects that do have tasks.
fn other_projects(store: &Store, query: &Query) -> Result<Option<String>> {
    let Some(project) = query.project.as_deref() else {
        return Ok(None);
    };
    let others: Vec<String> = store
        .projects()?
        .iter()
        .filter(|p| p.project != project && p.open > 0)
        .map(|p| format!("{} ({} open)", p.project, p.open))
        .collect();
    Ok((!others.is_empty()).then(|| {
        format!(
            "Tasks are waiting in another project: {}. Try --project NAME or --all-projects.",
            others.join(", ")
        )
    }))
}

fn show(store: &mut Store, id: i64, limit: Option<usize>, json: bool, color: bool) -> Result<()> {
    let task = store
        .get(id)?
        .ok_or_else(|| anyhow::anyhow!("task #{id} not found"))?;
    let children = store.list(&Query {
        parent: ParentFilter::ChildrenOf(id),
        ..Query::default()
    })?;
    let mut events = store.events(Some(id), None, limit.unwrap_or(50))?;
    events.reverse(); // oldest first, the reading order of a story
    if json {
        return print_json(
            &serde_json::json!({ "task": task, "children": children, "events": events }),
        );
    }

    let now = now();
    let mut title = format!("#{} {} {}", task.id, task.status.symbol(), task.title);
    if task.priority != Priority::Normal {
        title.push_str(&format!(" ({})", task.priority.as_str()));
    }
    println!("{}", fmt::paint(color, fmt::BOLD, &title));
    println!("status    {}", task.status.as_str());

    let field = |label: &str, value: String| {
        if !value.is_empty() {
            println!("{} {}", fmt::pad_right(label, 9), value);
        }
    };
    field("project", task.project.clone());
    field("workdir", task.workdir.clone().unwrap_or_default());
    if let Some(parent_id) = task.parent_id {
        let parent = store.get(parent_id)?;
        field(
            "parent",
            match parent {
                Some(parent) => format!("#{parent_id} {}", parent.title),
                None => format!("#{parent_id}"),
            },
        );
    }
    field("assignee", task.assignee.clone().unwrap_or_default());
    field("tags", task.tags.join(", "));
    if let Some(due) = task.due_at {
        let phrase = fmt::due_phrase(due, now);
        let line = format!("{} ({phrase})", fmt::local_time(due));
        field(
            "due",
            if due < now {
                fmt::paint(color, fmt::RED, &line)
            } else {
                line
            },
        );
    }
    field(
        "created",
        format!(
            "{} by {}",
            fmt::local_time(task.created_at),
            task.created_by
        ),
    );
    field(
        "updated",
        format!(
            "{} by {}",
            fmt::local_time(task.updated_at),
            task.updated_by
        ),
    );
    if let Some(deleted_at) = task.deleted_at {
        field("deleted", fmt::local_time(deleted_at));
    }
    if !task.description.trim().is_empty() {
        println!("\n{}", task.description.trim());
    }
    if !children.is_empty() {
        let done = children.iter().filter(|c| !c.status.is_open()).count();
        println!("\nSubtasks {done}/{} done", children.len());
        for child in &children {
            println!("  {}", fmt::task_line(color, child));
        }
    }
    if !events.is_empty() {
        println!("\nHistory");
        for event in &events {
            println!(
                "  {}  {}  {}",
                fmt::paint(color, fmt::DIM, &fmt::local_time(event.at)),
                fmt::pad_left(&event.actor, 12),
                fmt::describe_event(event),
            );
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn set_status(
    store: &mut Store,
    ids: &[i64],
    status: Status,
    note: Option<String>,
    actor: &str,
    json: bool,
    color: bool,
    workdir: Option<String>,
) -> Result<()> {
    let (updated, errors) = edit_each(store, ids, actor, || TaskPatch {
        status: Some(status),
        note: note.clone(),
        workdir: workdir.clone().map(Some),
        ..TaskPatch::default()
    });
    print_tasks(json, color, &updated)?;
    combine_errors(errors)
}

/// Applies a patch built per task. What succeeded and what failed are both
/// returned: the successes count, and the caller reports the rest at the end.
fn edit_each(
    store: &mut Store,
    ids: &[i64],
    actor: &str,
    mut patch: impl FnMut() -> TaskPatch,
) -> (Vec<Task>, Vec<String>) {
    let (mut updated, mut errors) = (Vec::new(), Vec::new());
    for id in ids {
        match store.update(*id, &patch(), actor) {
            Ok(task) => updated.push(task),
            Err(error) => errors.push(error.to_string()),
        }
    }
    (updated, errors)
}

fn print_tasks(json: bool, color: bool, tasks: &[Task]) -> Result<()> {
    if json {
        print_json(tasks)
    } else {
        for task in tasks {
            println!("{}", fmt::task_line(color, task));
        }
        Ok(())
    }
}

fn delete(
    store: &mut Store,
    ids: &[i64],
    actor: &str,
    json: bool,
    color: bool,
    deleting: bool,
) -> Result<()> {
    let mut affected = Vec::new();
    let mut errors = Vec::new();
    for id in ids {
        let result = if deleting {
            store.delete(*id, actor)
        } else {
            store.restore(*id, actor)
        };
        match result {
            Ok(tasks) if tasks.is_empty() => errors.push(format!("task #{id} not found")),
            Ok(tasks) => affected.push(tasks),
            Err(error) => errors.push(error.to_string()),
        }
    }
    let flat: Vec<&Task> = affected.iter().flatten().collect();
    if json {
        print_json(&flat)?;
    } else {
        for tasks in &affected {
            let verb = if deleting { "deleted" } else { "restored" };
            let extra = tasks.len().saturating_sub(1);
            let subtasks = if extra > 0 {
                format!(
                    " (and {extra} subtask{})",
                    if extra == 1 { "" } else { "s" }
                )
            } else {
                String::new()
            };
            let line = fmt::task_line(color, &tasks[0]);
            println!("{line} {verb}{subtasks}");
        }
    }
    combine_errors(errors)
}

pub(crate) fn combine_errors(errors: Vec<String>) -> Result<()> {
    if errors.is_empty() {
        Ok(())
    } else {
        bail!("{}", errors.join("\n"))
    }
}

fn log(
    store: &Store,
    ctx: &Context,
    id: Option<i64>,
    limit: Option<usize>,
    all_projects: bool,
    json: bool,
    color: bool,
) -> Result<()> {
    // One task's story is shown whole, whatever project the task is in.
    let project = (id.is_none() && !all_projects).then_some(ctx.project.as_str());
    let mut events = store.events(id, project, limit.unwrap_or(30))?;
    if id.is_some() {
        events.reverse(); // one task's story reads oldest first
    }
    if json {
        return print_json(&events);
    }
    if events.is_empty() {
        println!("No activity.");
        return Ok(());
    }
    let rows: Vec<Vec<Cell>> = events
        .iter()
        .map(|event| {
            vec![
                Cell::colored(fmt::local_time(event.at), fmt::DIM),
                Cell::plain(event.actor.clone()),
                Cell::colored(format!("#{}", event.task_id), fmt::DIM),
                Cell::plain(fmt::describe_event(event)),
            ]
        })
        .collect();
    print!(
        "{}",
        fmt::render_table(color, &["TIME", "ACTOR", "TASK", "CHANGE"], &rows)
    );
    Ok(())
}

/// The projects table. `details` adds what each project is and where it lives.
fn projects(store: &Store, ctx: &Context, details: bool, json: bool, color: bool) -> Result<()> {
    let summaries = store.projects()?;
    if json {
        return print_json(&summaries);
    }
    if summaries.is_empty() {
        println!("No projects. Add one with: tman project add NAME");
        return Ok(());
    }
    let now = now();
    let rows: Vec<Vec<Cell>> = summaries
        .iter()
        .map(|p| {
            let current = p.project == ctx.project;
            let mut row = vec![
                Cell::plain(if current { "*" } else { "" }),
                Cell {
                    text: p.project.clone(),
                    color: current.then_some(fmt::BOLD),
                },
                Cell::plain(p.open.to_string()),
                Cell {
                    text: p.blocked.to_string(),
                    color: (p.blocked > 0).then_some(fmt::YELLOW),
                },
                Cell {
                    text: p.broken.to_string(),
                    color: (p.broken > 0).then_some(fmt::MAGENTA),
                },
                Cell::plain(p.done.to_string()),
                Cell::plain(p.total.to_string()),
                Cell::plain(
                    p.last_activity
                        .map(|t| fmt::relative_time(t, now))
                        .unwrap_or_default(),
                ),
            ];
            if details {
                row.push(Cell::plain(p.description.clone()));
                row.push(Cell::plain(p.dirs.join(", ")));
            }
            row
        })
        .collect();
    let mut header = vec![
        "", "PROJECT", "OPEN", "BLOCKED", "BREAK", "DONE", "TOTAL", "ACTIVITY",
    ];
    if details {
        header.extend(["DESCRIPTION", "DIRECTORIES"]);
    }
    print!("{}", fmt::render_table(color, &header, &rows));
    Ok(())
}

/// `tman project …`: projects as things of their own, which tasks belong to.
fn project(
    store: &mut Store,
    ctx: &Context,
    command: &ProjectCommand,
    actor: &str,
    json: bool,
    color: bool,
) -> Result<()> {
    match command {
        ProjectCommand::Add {
            name,
            desc,
            workdir,
        } => {
            let project = store.project_add(
                name,
                &desc.clone().unwrap_or_default(),
                &dirs_value(workdir),
                actor,
            )?;
            report_project(json, &project, color, "added")
        }
        ProjectCommand::Set { name, desc } => {
            let project = store.project_set(
                name,
                &ProjectPatch {
                    description: desc.clone(),
                },
            )?;
            report_project(json, &project, color, "updated")
        }
        ProjectCommand::AddDir { name, dirs } => {
            let project = store.project_dirs_add(name, &dirs_value(dirs))?;
            report_project(json, &project, color, "updated")
        }
        ProjectCommand::RemoveDir { name, dirs } => {
            let dirs: Vec<PathBuf> = dirs.iter().map(PathBuf::from).collect();
            let project = store.project_dirs_remove(name, &dirs_value(&dirs))?;
            report_project(json, &project, color, "updated")
        }
        ProjectCommand::Rename { name, new_name } => {
            let before = store
                .projects()?
                .into_iter()
                .find(|project| project.project == name.trim())
                .ok_or_else(|| anyhow::anyhow!("project '{name}' not found"))?;
            let project = store.project_rename(name, new_name, actor)?;
            if json {
                return print_json(&project);
            }
            println!(
                "renamed project {} → {}; {} task(s) follow",
                before.project, project.project, before.total
            );
            Ok(())
        }
        ProjectCommand::Remove { name, to, force } => {
            let name = name.trim();
            let target = to.as_deref().or(force.then_some("_default"));
            let moved = store.project_remove(name, target, actor)?;
            if json {
                return print_json(
                    &serde_json::json!({ "removed": name, "moved": moved, "to": target }),
                );
            }
            let moved = if moved > 0 {
                match target {
                    Some(to) => format!("; {moved} task(s) moved to {to}"),
                    None => format!("; {moved} task(s) moved"),
                }
            } else {
                String::new()
            };
            println!("removed project {name}{moved}");
            Ok(())
        }
        ProjectCommand::List => projects(store, ctx, true, json, color),
        ProjectCommand::Show { name } => project_show(store, name, json, color),
    }
}

fn report_project(json: bool, project: &ProjectSummary, color: bool, verb: &str) -> Result<()> {
    if json {
        return print_json(project);
    }
    let mut line = format!("{verb} project {}", project.project);
    if !project.dirs.is_empty() {
        line.push_str(&format!(": {}", project.dirs.join(", ")));
    }
    println!("{}", fmt::paint(color, fmt::DIM, &line));
    Ok(())
}

fn project_show(store: &mut Store, name: &str, json: bool, color: bool) -> Result<()> {
    let project = store
        .projects()?
        .into_iter()
        .find(|project| project.project == name.trim())
        .ok_or_else(|| anyhow::anyhow!("project '{name}' not found"))?;
    let tasks = store.list(&Query {
        project: Some(project.project.clone()),
        ..Query::default()
    })?;
    if json {
        return print_json(&serde_json::json!({ "project": project, "tasks": tasks }));
    }
    let now = now();
    println!(
        "{}",
        fmt::paint(
            color,
            fmt::BOLD,
            &format!(
                "{}  ({} open: {} blocked, {} break; {} done; {} total)",
                project.project,
                project.open,
                project.blocked,
                project.broken,
                project.done,
                project.total
            )
        )
    );
    let field = |label: &str, value: String| {
        if !value.is_empty() {
            println!("{} {}", fmt::pad_right(label, 9), value);
        }
    };
    field("desc", project.description.clone());
    for (n, dir) in project.dirs.iter().enumerate() {
        let label = if n == 0 {
            fmt::pad_right("dirs", 9)
        } else {
            " ".repeat(9)
        };
        println!("{label}{dir}");
    }
    field(
        "created",
        format!(
            "{} by {}",
            fmt::local_time(project.created_at),
            project.created_by
        ),
    );
    field(
        "activity",
        project
            .last_activity
            .map(|at| format!("{} ago", fmt::elapsed(now - at)))
            .unwrap_or_default(),
    );
    if tasks.is_empty() {
        println!("\nNo open tasks.");
        return Ok(());
    }
    println!("\nOpen tasks");
    let order = tree_order_tasks(&tasks);
    print_task_table(color, &tasks, &order, false);
    Ok(())
}

pub(crate) const GUIDE: &str = r#"tman — task ledger for agents

Setup
  export TM_ACTOR=<your name>      # recorded on every change you make
  export TM_PROJECT=<name>         # default: see Projects below; "_default" when nowhere
  DB: ~/.local/share/tman/tasks.db # override with --db PATH or TM_DB_PATH
  MCP: tman mcp                    # the same commands as tools: each takes `cwd`, writes take `actor`

Lifecycle   (ids are global integers; `tman add` prints the new id)
  tman add "TITLE" [--desc TEXT] [-p low|normal|high|urgent] [--tag T]... [--parent ID]
                [--due WHEN] [-a WHO] [-s STATUS] [--workdir DIR]
  tman start ID...   -> doing          tman done ID...    -> done
  tman block ID...   -> blocked        tman reopen ID...  -> todo
  tman cancel ID...  -> cancelled      tman status STATUS ID...
  tman break ID...   -> break: interrupted (quota ran out, session lost), expected to resume
        (each takes several ids and --note "why")
  tman claim ID [--force]              # assign to $TM_ACTOR and start
  tman note ID "progress..."           # `tman note ID -` reads stdin
  tman update ID [--title T] [--desc TEXT] [-p P] [--tag T] [--untag T] [--tags a,b]
                [--due WHEN] [-a WHO] [--parent ID] [--unparent]
  tman delete ID... / tman restore ID...   # soft delete, cascades to subtasks

Projects   (every task belongs to one)
  A task's project is the enclosing git repo, by name; $TM_PROJECT / --project NAME overrides.
  A git worktree counts as its main repository.
  tman project add NAME [-d "what it is"] [--workdir DIR]...
      Creates a project ahead of its first task. A project may span any number of
      directories: related repositories, resource directories, worktrees; none need be
      a git repository. Under a project's directory tman means that project (two repos
      may share a name), and its tasks without a directory of their own are watched for
      interruptions in all of them.
  tman project add-dir | remove-dir NAME DIR...   # attach / detach later; a directory
                                                  # belongs to one project at a time
  tman project list | show NAME      # counts; what it is, its directories, what is open
  tman project set NAME [-d TEXT]
  tman project rename NAME NEW       # its tasks follow
  tman project remove NAME [--to NAME | --force]   # tasks move first, never vanish
  tman move PROJECT ID... [--note WHY]             # move tasks, subtasks included

Interrupted work
  A task remembers the git repo it was created or started in (--workdir DIR sets another);
  without one, its project's directories are watched.
  tman scan [--after 1h] [--dry-run] [--all-projects] [--ignore NAME]
      A doing task with no file changes in that directory, and no tman activity,
      for `after` (default 1h, $TM_BREAK_AFTER) is moved to break, as "scan:<you>".
      A scan-set break returns to doing once its directory changes again.
      The desktop viewer runs the same scan every 5 minutes.
      Two agents in one directory look alike: if you know you are stopping, run
      `tman break ID --note "quota"` yourself.

Jobs    (commands run in the background; not tasks)
  tman job add "COMMAND" [--title T] [-p low|normal|high|urgent] [--cwd DIR]
      Queues it with `sh -c`, in the directory you are in, prints the id and returns
      at once. It goes on with the window closed. Commands start by priority, two at
      once (tman job slots N). Record the id: that is how you find it again.
      With --json it prints the job, and `ahead`: how many queued jobs start first.
  tman job show ID [-n N]          # status, progress, the end of its output, history
  tman job list [--all] [-s active|queued|running|paused|succeeded|failed|cancelled]
      Listed: what is active, and what ended in the last hour (--all: everything).
  tman job log ID [-n N]           # the end of its output, 50 lines by default
  tman job pause ID...             # suspend a running command; a queued job is held back
  tman job resume ID... / tman job cancel ID...
  tman job update ID [-p P] [--title T]   # reorder it in the queue, rename it
  tman job slots [N]               # how many run at once (default 2)
  tman job clean [--before 7d]     # remove finished jobs and their output
      A job is its own thing: link it to a task with a note on the task
      (`tman note TASK "job 17"`). Poll `job show` for a long command instead of
      running it in the foreground. A command reports progress by writing to
      $TM_JOB_PROGRESS: `42` or `42%`, `3/10`, or a line of text.
      The desktop viewer has a Jobs page (tman gui --job ID) with the same
      actions. Its runner starts by itself when a job is waiting: never run
      `tman job run` yourself.

Queries
  tman list [--status todo,doing|open|done] [--all] [--deleted] [--tag T] [-a WHO] [-q TEXT]
           [--top | --parent ID] [--all-projects] [-n N] [--flat]
  tman show ID                         # task + subtasks + history
  tman log                             # recent activity, newest first
  tman log ID                          # one task's history, oldest first
  tman projects                        # per-project counts (* = current)
  tman job list                        # background jobs
  tman gui [--all-projects] [--select ID | --job ID]   # desktop viewer
  tman path                            # db location and current project

Machine output
  Every command accepts --json. `list`, `log`, `job list` and multi-id commands print
  an array, the others an object. Timestamps are RFC 3339 UTC strings.
  `tman job show ID --json` -> {"job":…, "output":"…", "events":[oldest first]}
  WHEN: 2026-12-31 | "2026-12-31 18:00" | 90m | 3h | 2d | 1w | none
  exit codes: 0 ok - 1 not found / invalid - 2 usage
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory as _;

    #[test]
    fn command_tree_is_well_formed() {
        // Catches duplicate short flags and positional-order mistakes in every subcommand.
        Cli::command().debug_assert();
    }

    #[test]
    fn due_relative_and_clear() {
        let before = now();
        let due = parse_due("2h").unwrap().unwrap();
        assert!((before + 7200..=before + 7202).contains(&due), "due {due}");
        assert_eq!(parse_due(" none ").unwrap(), None);
        assert_eq!(parse_due("-").unwrap(), None);
        assert!(parse_due("0d").is_err());
        assert!(parse_due("2026-13-40").is_err());
    }

    #[test]
    fn due_absolute_is_local_time() {
        use chrono::TimeZone as _;
        let expected = chrono::Local
            .with_ymd_and_hms(2026, 12, 31, 18, 0, 0)
            .earliest()
            .unwrap()
            .timestamp();
        assert_eq!(parse_due("2026-12-31 18:00").unwrap(), Some(expected));
        let end_of_day = chrono::Local
            .with_ymd_and_hms(2026, 12, 31, 23, 59, 0)
            .earliest()
            .unwrap()
            .timestamp();
        assert_eq!(parse_due("2026-12-31").unwrap(), Some(end_of_day));
    }

    #[test]
    fn status_filter_resolves_in_canonical_order() {
        use std::str::FromStr as _;
        let filters = ["done", "doing", "open", "in_progress"]
            .map(StatusFilter::from_str)
            .map(Result::unwrap);
        assert_eq!(
            StatusFilter::resolve(&filters),
            Some(vec![
                Status::Todo,
                Status::Doing,
                Status::Blocked,
                Status::Break,
                Status::Done
            ])
        );
        assert_eq!(StatusFilter::resolve(&[]), None);
    }
}
