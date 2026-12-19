//! `tman job …`: the queue from the command line. Every command that leaves a
//! job waiting on a runner also makes sure one is at work, so the queue never
//! sits still because the one that was running had gone home.

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use clap::{Args, Subcommand};
use serde::Serialize;

use super::{Job, JobStatus, runner, store::JobQuery};
use crate::cli::{self, combine_errors, print_json};
use crate::config::{self, Context};
use crate::format::{self as fmt, Cell};
use crate::jobs::{JobPatch, NewJob};
use crate::model::{Priority, now};
use crate::store::Store;

/// How far back the job list reaches by default: the jobs that are active,
/// and the ones that just ended.
const JUST_FINISHED: i64 = 3600;

/// How much of a job's output is read from near the end, in bytes: what
/// `job show` shows at most, and what `job log` picks its lines from.
const SHOWN_OUTPUT: u64 = 64 * 1024;
const LOG_WINDOW: u64 = 1024 * 1024;

#[derive(Subcommand)]
pub enum JobCommand {
    /// Queue a shell command and print its id
    Add {
        /// The command line, run with `sh -c`
        #[arg(value_name = "COMMAND")]
        command: String,
        /// What to call the job, instead of the command
        #[arg(short, long)]
        title: Option<String>,
        #[arg(short, long)]
        priority: Option<Priority>,
        /// Directory to run it in (default: the current one)
        #[arg(long)]
        cwd: Option<PathBuf>,
    },
    /// List jobs: the active ones and those finished in the last hour
    #[command(alias = "ls")]
    List(ListArgs),
    /// One job: how it stands, the end of its output, its history
    Show {
        id: i64,
        /// How many lines of output to show
        #[arg(short = 'n', long)]
        lines: Option<usize>,
    },
    /// Print the end of a job's output
    Log {
        id: i64,
        /// How many lines (50)
        #[arg(short = 'n', long)]
        lines: Option<usize>,
    },
    /// Suspend a running command, or hold a queued job back
    Pause {
        #[arg(required = true, value_name = "ID")]
        ids: Vec<i64>,
    },
    /// Continue a suspended command, or release a held job
    Resume {
        #[arg(required = true, value_name = "ID")]
        ids: Vec<i64>,
    },
    /// Stop jobs
    Cancel {
        #[arg(required = true, value_name = "ID")]
        ids: Vec<i64>,
    },
    /// Change a job's title or priority
    Update {
        id: i64,
        #[command(flatten)]
        args: UpdateArgs,
    },
    /// Show or set how many jobs run at once
    Slots {
        /// Run this many at once, from 1 to 64
        count: Option<usize>,
    },
    /// Remove finished jobs and their output
    Clean {
        /// Finished before this long ago (7d)
        #[arg(long, value_name = "DURATION")]
        before: Option<String>,
    },
    /// Run the queue until it is empty; the other commands start one as needed
    #[command(hide = true)]
    Run,
}

#[derive(Args)]
pub struct ListArgs {
    /// Only these statuses, or "active" for queued, running and paused
    #[arg(short, long = "status", value_name = "STATUS", value_delimiter = ',')]
    statuses: Vec<JobStatusFilter>,
    /// Finished jobs too, however long ago
    #[arg(long)]
    all: bool,
    /// Every project, not just the current one
    #[arg(long)]
    all_projects: bool,
    #[arg(short = 'n', long)]
    limit: Option<usize>,
}

#[derive(Args)]
pub struct UpdateArgs {
    /// Rename the job (blank is refused)
    #[arg(short, long)]
    title: Option<String>,
    /// Reorder it in the queue
    #[arg(short, long)]
    priority: Option<Priority>,
}

/// `--status` value: one status or the `active` shorthand.
#[derive(Debug, Clone)]
enum JobStatusFilter {
    Active,
    One(JobStatus),
}

impl std::str::FromStr for JobStatusFilter {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.trim().eq_ignore_ascii_case("active") {
            Ok(JobStatusFilter::Active)
        } else {
            JobStatus::from_str(s).map(JobStatusFilter::One)
        }
    }
}

/// Executes a `job` command. A job's output is kept next to the database,
/// and the runner is started on it.
pub fn run(
    store: &mut Store,
    ctx: &Context,
    command: &JobCommand,
    json: bool,
    color: bool,
) -> Result<()> {
    let db_path = ctx.db_path.as_path();
    let actor = ctx.actor.as_str();
    match command {
        JobCommand::Add {
            command,
            title,
            priority,
            cwd,
        } => {
            let cwd = match cwd {
                Some(dir) => {
                    if !dir.is_dir() {
                        bail!("--cwd {} is not a directory", dir.display());
                    }
                    cli::workdir_value(Some(dir.clone()))
                }
                None => std::env::current_dir()
                    .ok()
                    .map(|dir| dir.to_string_lossy().into_owned()),
            };
            let queued = store.job_queue(NewJob {
                project: ctx.project.clone(),
                title: title.clone().unwrap_or_default(),
                command: command.clone(),
                cwd,
                priority: priority.unwrap_or(Priority::DEFAULT),
                actor: actor.to_string(),
            })?;
            runner::ensure_for(store, db_path)?;
            if json {
                // The job, and how many are ahead of it in the queue.
                print_json(&queued)?;
            } else {
                // Bare id, so `id=$(tman job add ...)` works.
                println!("{}", queued.job.id);
            }
        }
        JobCommand::List(args) => list(store, ctx, args, json, color)?,
        JobCommand::Show { id, lines } => {
            let shown = show(store, db_path, *id, lines.unwrap_or(20))?;
            runner::ensure_for(store, db_path)?;
            if json {
                print_json(&shown)?;
            } else {
                print_shown(&shown, color);
            }
        }
        JobCommand::Log { id, lines } => {
            require(store, *id)?;
            print!("{}", tail(db_path, *id, lines.unwrap_or(50)));
        }
        JobCommand::Pause { ids } => {
            let (changed, errors) = each(store, ids, actor, Store::job_pause);
            report(json, color, &changed)?;
            combine_errors(errors)?;
        }
        JobCommand::Resume { ids } => {
            let (changed, errors) = each(store, ids, actor, Store::job_resume);
            report(json, color, &changed)?;
            runner::ensure_for(store, db_path)?;
            combine_errors(errors)?;
        }
        JobCommand::Cancel { ids } => {
            let (changed, errors) = each(store, ids, actor, Store::job_cancel);
            report(json, color, &changed)?;
            combine_errors(errors)?;
        }
        JobCommand::Update { id, args } => {
            let job = store.job_update(
                *id,
                &JobPatch {
                    title: args.title.clone(),
                    priority: args.priority,
                },
                actor,
            )?;
            if json {
                print_json(&job)?;
            } else {
                println!("{}", fmt::job_line(color, &job));
            }
        }
        JobCommand::Slots { count } => {
            let slots = match count {
                Some(count) => {
                    store.set_job_slots(*count)?;
                    *count
                }
                None => store.job_slots(),
            };
            if json {
                print_json(&serde_json::json!({ "slots": slots }))?;
            } else {
                println!("{slots}");
            }
        }
        JobCommand::Clean { before } => {
            let span = match before {
                Some(text) => config::parse_span(text).ok_or_else(|| {
                    anyhow::anyhow!("cannot parse duration '{text}' (use 90s, 45m, 3h, 2d or 1w)")
                })?,
                None => 7 * 86_400,
            };
            let removed = store.job_delete_finished(now() - span)?;
            for id in &removed {
                let _ = std::fs::remove_file(super::log_path(db_path, *id));
            }
            if json {
                print_json(&serde_json::json!({ "removed": removed.len() }))?;
            } else if removed.is_empty() {
                println!("Nothing to remove.");
            } else {
                println!("removed {} job(s) and their output", removed.len());
            }
        }
        JobCommand::Run => unreachable!("the runner is started before any store is opened"),
    }
    Ok(())
}

/// A job by id, or the error that says there is none.
fn require(store: &Store, id: i64) -> Result<Job> {
    store
        .job_get(id)?
        .ok_or_else(|| anyhow::anyhow!("job #{id} not found"))
}

/// Runs `edit` on every id. What succeeded and what failed are both
/// returned, as with tasks: the successes count, and the rest is reported at
/// the end.
fn each(
    store: &mut Store,
    ids: &[i64],
    actor: &str,
    edit: fn(&mut Store, i64, &str) -> Result<Job>,
) -> (Vec<Job>, Vec<String>) {
    let (mut changed, mut errors) = (Vec::new(), Vec::new());
    for id in ids {
        match edit(store, *id, actor) {
            Ok(job) => changed.push(job),
            Err(error) => errors.push(error.to_string()),
        }
    }
    (changed, errors)
}

fn report(json: bool, color: bool, jobs: &[Job]) -> Result<()> {
    if json {
        print_json(jobs)
    } else {
        for job in jobs {
            println!("{}", fmt::job_line(color, job));
        }
        Ok(())
    }
}

/// Distinct statuses in canonical order; `None` when no filter was given.
fn resolve(filters: &[JobStatusFilter]) -> Option<Vec<JobStatus>> {
    if filters.is_empty() {
        return None;
    }
    Some(
        JobStatus::ALL
            .into_iter()
            .filter(|status| {
                filters.iter().any(|filter| match filter {
                    JobStatusFilter::Active => status.is_active(),
                    JobStatusFilter::One(one) => one == status,
                })
            })
            .collect(),
    )
}

fn list(store: &mut Store, ctx: &Context, args: &ListArgs, json: bool, color: bool) -> Result<()> {
    // The default view ends with what just finished, so the end of a job is seen without asking.
    let query = JobQuery {
        project: (!args.all_projects).then(|| ctx.project.clone()),
        statuses: resolve(&args.statuses),
        finished_since: Some(if args.all {
            i64::MIN
        } else {
            now() - JUST_FINISHED
        }),
        limit: args.limit,
    };
    let jobs = store.job_list(&query)?;
    runner::ensure_for(store, &ctx.db_path)?;
    if json {
        return print_json(&jobs);
    }
    if jobs.is_empty() {
        if args.statuses.is_empty() && !args.all {
            let mut wider = query.clone();
            wider.finished_since = Some(i64::MIN);
            wider.limit = None;
            let ended = store.job_list(&wider)?.len();
            if ended > 0 {
                println!("No active jobs. {ended} finished earlier (add --all to show).");
                return Ok(());
            }
        }
        println!("No jobs. Queue one with: tman job add \"cargo test\"");
        return Ok(());
    }
    let at = now();
    let rows: Vec<Vec<Cell>> = jobs
        .iter()
        .map(|job| {
            vec![
                Cell::plain(job.id.to_string()),
                Cell::colored(job.status.symbol(), fmt::job_color(job.status)),
                Cell {
                    text: fmt::priority_letter(job.priority).to_string(),
                    color: fmt::priority_tint(job.priority),
                },
                Cell {
                    text: job.title.clone(),
                    color: job.status.is_finished().then_some(fmt::DIM),
                },
                Cell::plain(job.progress_label()),
                Cell::plain(job.duration(at).map(fmt::elapsed).unwrap_or_default()),
                Cell::plain(job.created_by.clone()),
                Cell::plain(fmt::relative_time(job.updated_at, at)),
            ]
        })
        .collect();
    print!(
        "{}",
        fmt::render_table(
            color,
            &[
                "#", "MARK", "P", "COMMAND", "PROGRESS", "TIME", "BY", "UPDATED"
            ],
            &rows
        )
    );
    Ok(())
}

/// What `job show` says about one job.
#[derive(Serialize)]
struct Shown {
    job: Job,
    /// The end of the output.
    output: String,
    /// Whether there is more output than `output` shows.
    more_output: bool,
    /// Oldest first.
    events: Vec<super::JobEvent>,
}

fn show(store: &mut Store, db_path: &Path, id: i64, lines: usize) -> Result<Shown> {
    let job = require(store, id)?;
    let mut events = store.job_events(id, 200)?;
    events.reverse(); // oldest first, the reading order of a story
    let path = super::log_path(db_path, id);
    let tail = super::read_tail(&path, SHOWN_OUTPUT);
    let longer = std::fs::metadata(&path).is_ok_and(|meta| meta.len() > SHOWN_OUTPUT);
    Ok(Shown {
        job,
        more_output: longer || tail.lines().count() > lines,
        output: super::last_lines(&tail, lines),
        events,
    })
}

/// The last `lines` lines of a job's output, read from near the end however
/// long the output has grown.
fn tail(db_path: &Path, id: i64, lines: usize) -> String {
    super::last_lines(
        &super::read_tail(&super::log_path(db_path, id), LOG_WINDOW),
        lines,
    )
}

fn print_shown(shown: &Shown, color: bool) {
    let job = &shown.job;
    let at = now();
    let mut title = format!("#{} {} {}", job.id, job.status.symbol(), job.title);
    if job.priority != Priority::Normal {
        title.push_str(&format!(" ({})", job.priority.as_str()));
    }
    println!("{}", fmt::paint(color, fmt::BOLD, &title));
    let field = |label: &str, value: String| {
        if !value.is_empty() {
            println!("{} {}", fmt::pad_right(label, 9), value);
        }
    };
    field("status", job.status.as_str().to_string());
    field("progress", job.progress_label());
    field("project", job.project.clone());
    field("cwd", job.cwd.clone().unwrap_or_default());
    field("pid", job.pid.map_or_default(|pid| pid.to_string()));
    if let Some(started) = job.started_at {
        field("started", fmt::local_time(started));
        let ran = job.duration(at).unwrap_or(0);
        let label = match job.status {
            status if status.is_finished() => "ran",
            JobStatus::Paused => "suspended",
            _ => "running",
        };
        field(label, fmt::elapsed(ran));
    }
    match (&job.error, job.exit_code) {
        (Some(error), _) => field(
            "exit",
            format!(
                "{}: {error}",
                job.exit_code
                    .map_or("—".to_string(), |code| code.to_string())
            ),
        ),
        (None, Some(code)) if code != 0 => field("exit code", code.to_string()),
        (None, _) => {}
    }
    field(
        "finished",
        job.finished_at.map(fmt::local_time).unwrap_or_default(),
    );
    field(
        "created",
        format!("{} by {}", fmt::local_time(job.created_at), job.created_by),
    );
    field(
        "updated",
        format!("{} by {}", fmt::local_time(job.updated_at), job.updated_by),
    );
    if job.title != job.command {
        println!("\n{}", job.command);
    }
    if shown.output.is_empty() {
        if job.status != JobStatus::Queued {
            println!("\nNo output yet.");
        }
    } else {
        let more = if shown.more_output {
            format!(", more with `tman job log {}`", job.id)
        } else {
            String::new()
        };
        println!(
            "\nOutput (last {} line(s){more})",
            shown.output.lines().count()
        );
        for line in shown.output.lines() {
            println!("  {line}");
        }
    }
    if !shown.events.is_empty() {
        println!("\nHistory");
        for event in &shown.events {
            println!(
                "  {}  {}  {}",
                fmt::paint(color, fmt::DIM, &fmt::local_time(event.at)),
                fmt::pad_left(&event.actor, 12),
                fmt::describe_event(event),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_filter_resolves_in_canonical_order() {
        use std::str::FromStr as _;
        let filters = ["failed", "active", "done"]
            .map(JobStatusFilter::from_str)
            .map(Result::unwrap);
        assert_eq!(
            resolve(&filters),
            Some(vec![
                JobStatus::Queued,
                JobStatus::Running,
                JobStatus::Paused,
                JobStatus::Succeeded,
                JobStatus::Failed
            ])
        );
        assert_eq!(resolve(&[]), None);
        assert!(JobStatusFilter::from_str("nope").is_err());
    }
}
