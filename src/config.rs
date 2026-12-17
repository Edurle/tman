//! Where the data lives and who is acting: database path, project detection,
//! actor name, and the knobs of interrupted-task detection.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::scan;

/// Project used when the working directory is neither in a git repository nor
/// under a directory registered as a project.
pub const DEFAULT_PROJECT: &str = "_default";

/// Resolved context for one invocation.
#[derive(Debug, Clone)]
pub struct Context {
    pub db_path: PathBuf,
    /// The project named by `--project` or `$TM_PROJECT`; `None` leaves the
    /// choice to the current directory.
    explicit_project: Option<String>,
    /// Set by [`Context::locate`], which needs the database open.
    pub project: String,
    pub actor: String,
}

impl Context {
    pub fn new(
        db_flag: Option<&Path>,
        project_flag: Option<&str>,
        actor_flag: Option<&str>,
    ) -> Context {
        Context {
            db_path: db_path(db_flag),
            explicit_project: project_flag
                .map(str::trim)
                .filter(|project| !project.is_empty())
                .map(String::from)
                .or_else(|| non_empty_env("TM_PROJECT")),
            project: String::new(),
            actor: actor(actor_flag),
        }
    }

    /// Sets `project`: the one named explicitly, or else the one the current
    /// directory belongs to. `registered` maps the directories of projects to
    /// their names.
    pub fn locate(&mut self, registered: &[(PathBuf, String)]) {
        self.project = self.explicit_project.clone().unwrap_or_else(|| {
            std::env::current_dir()
                .ok()
                .and_then(|cwd| detect_project(&cwd, registered))
                .unwrap_or_else(|| DEFAULT_PROJECT.to_string())
        });
    }
}

/// `--db` > `$TM_DB_PATH` > `$XDG_DATA_HOME/tman/tasks.db`.
pub fn db_path(flag: Option<&Path>) -> PathBuf {
    if let Some(path) = flag {
        return path.to_path_buf();
    }
    if let Some(path) = non_empty_env("TM_DB_PATH") {
        return PathBuf::from(path);
    }
    data_dir().join("tman").join("tasks.db")
}

fn data_dir() -> PathBuf {
    if let Some(dir) = non_empty_env("XDG_DATA_HOME") {
        return PathBuf::from(dir);
    }
    std::env::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".local")
        .join("share")
}

/// The git repository around a directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repository {
    /// Where its files are: the repository's root, or a linked worktree's own root.
    pub root: PathBuf,
    /// Where its commits live: `root`, or for a linked worktree the main
    /// repository's root.
    pub main: PathBuf,
}

/// The project `cwd` belongs to. The innermost directory that means something
/// decides (see [`anchor`]): a project registered there, or else the enclosing
/// repository, which a linked worktree shares with its main repository. `None`
/// when `cwd` is in neither.
pub fn detect_project(cwd: &Path, registered: &[(PathBuf, String)]) -> Option<String> {
    let repo = repository(cwd);
    let dir = anchor(cwd, registered, repo.as_ref())?;
    if let Some(project) = registered_at(&dir, registered) {
        return Some(project);
    }
    // Reached only for a repository's own root: the project registered at the
    // repository (or its main repository), or else that repository's name.
    let Repository { root, main } = repo?;
    (dir == root).then(|| registered_at(&main, registered).unwrap_or_else(|| dir_name(&main)))
}

/// Working directory for new tasks: the directory that decides their project,
/// the repository around the current one (a worktree's own root) or a
/// project's directory.
pub fn current_workdir(registered: &[(PathBuf, String)]) -> Option<String> {
    let cwd = std::env::current_dir().ok()?;
    workdir_for(&cwd, registered)
}

/// See [`current_workdir`], for a given directory.
pub fn workdir_for(cwd: &Path, registered: &[(PathBuf, String)]) -> Option<String> {
    anchor(cwd, registered, repository(cwd).as_ref()).map(|dir| dir.to_string_lossy().into_owned())
}

/// The innermost directory that means something at `cwd`: the enclosing git
/// repository or a directory attached to a project, whichever lies deeper.
/// A repository nested in a project's directory stays its own project, and a
/// directory attached inside a repository covers just that part of it.
fn anchor(
    cwd: &Path,
    registered: &[(PathBuf, String)],
    repo: Option<&Repository>,
) -> Option<PathBuf> {
    let project_dir = cwd
        .ancestors()
        .find(|dir| registered_at(dir, registered).is_some())
        .map(Path::to_path_buf);
    match (repo, project_dir) {
        (Some(repo), Some(dir)) => Some(if repo.root.starts_with(&dir) {
            repo.root.clone()
        } else {
            dir
        }),
        (Some(repo), None) => Some(repo.root.clone()),
        (None, dir) => dir,
    }
}

/// The innermost git repository containing `cwd`, a linked worktree included.
pub fn repository(cwd: &Path) -> Option<Repository> {
    let mut dir = Some(cwd);
    while let Some(current) = dir {
        if current.join(".git").exists() {
            return Some(Repository {
                root: current.to_path_buf(),
                main: main_repository(current),
            });
        }
        dir = current.parent();
    }
    None
}

/// Where a repository's commits live. A linked worktree has no `.git`
/// directory of its own but a file naming its place in the main repository,
/// `<main>/.git/worktrees/<name>`. Anything else that answers to a `.git`
/// file (a submodule does) is a repository of its own.
fn main_repository(root: &Path) -> PathBuf {
    let marker = root.join(".git");
    if marker.is_file()
        && let Some(main) = std::fs::read_to_string(&marker)
            .ok()
            .and_then(|text| worktree_main(&text, root))
    {
        return main;
    }
    root.to_path_buf()
}

/// The main repository named by a worktree's `.git` file, which reads
/// `gitdir: <path>`, absolute or relative to the worktree.
fn worktree_main(text: &str, root: &Path) -> Option<PathBuf> {
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    let path = Path::new(line.strip_prefix("gitdir:")?.trim());
    let gitdir = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    };
    let mut parts: Vec<_> = gitdir.components().collect();
    let len = parts.len();
    let is_worktree = len >= 3
        && parts[len - 3].as_os_str() == ".git"
        && parts[len - 2].as_os_str() == "worktrees";
    is_worktree.then(|| {
        parts.truncate(len - 3);
        parts.iter().map(|part| part.as_os_str()).collect()
    })
}

/// The project registered with exactly this directory.
fn registered_at(dir: &Path, registered: &[(PathBuf, String)]) -> Option<String> {
    registered
        .iter()
        .find(|(root, _)| root == dir)
        .map(|(_, project)| project.clone())
}

fn dir_name(dir: &Path) -> String {
    dir.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Parses a plain duration into seconds: `90s`, `45m`, `3h`, `2d`, `1w`.
pub fn parse_span(input: &str) -> Option<i64> {
    let (number, unit) = input.split_at(input.find(|c: char| c.is_ascii_alphabetic())?);
    let amount: i64 = number.trim().parse().ok()?;
    let unit_secs = match unit.trim().to_ascii_lowercase().as_str() {
        "s" | "sec" | "secs" | "second" | "seconds" => 1,
        "m" | "min" | "mins" | "minute" | "minutes" => 60,
        "h" | "hr" | "hrs" | "hour" | "hours" => 3600,
        "d" | "day" | "days" => 86_400,
        "w" | "week" | "weeks" => 604_800,
        _ => return None,
    };
    (amount > 0).then_some(amount * unit_secs)
}

/// Quiet time before a doing task counts as interrupted:
/// `--after` > `$TM_BREAK_AFTER` > one hour.
pub fn break_after(flag: Option<&str>) -> anyhow::Result<i64> {
    let source = flag
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(String::from)
        .or_else(|| non_empty_env("TM_BREAK_AFTER"));
    match source {
        None => Ok(scan::DEFAULT_AFTER),
        Some(value) => parse_span(&value).ok_or_else(|| {
            anyhow::anyhow!(
                "cannot parse break-after duration '{value}' (use 90s, 45m, 3h, 2d or 1w)"
            )
        }),
    }
}

/// Directory names the scanner skips: the built-in list, `$TM_SCAN_IGNORE`
/// (comma separated) and any explicit extras.
pub fn scan_ignore(extra: &[String]) -> HashSet<String> {
    let mut names = scan::default_ignore();
    for name in non_empty_env("TM_SCAN_IGNORE")
        .into_iter()
        .chain(extra.iter().cloned())
    {
        names.extend(
            name.split(',')
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .map(String::from),
        );
    }
    names
}

/// Login name of the current user.
pub fn user_name() -> String {
    non_empty_env("USER").unwrap_or_else(|| "user".to_string())
}

/// `--actor` > `$TM_ACTOR` > `user@host`.
pub fn actor(flag: Option<&str>) -> String {
    if let Some(actor) = flag.map(str::trim).filter(|a| !a.is_empty()) {
        return actor.to_string();
    }
    if let Some(actor) = non_empty_env("TM_ACTOR") {
        return actor;
    }
    let user = user_name();
    format!("{user}@{}", hostname())
}

#[cfg(target_os = "linux")]
fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|h| h.trim().to_string())
        .filter(|h| !h.is_empty())
        .or_else(|| non_empty_env("HOSTNAME"))
        .unwrap_or_else(|| "localhost".to_string())
}

#[cfg(not(target_os = "linux"))]
fn hostname() -> String {
    non_empty_env("HOSTNAME").unwrap_or_else(|| "localhost".to_string())
}

fn non_empty_env(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checkout(path: PathBuf) -> PathBuf {
        std::fs::create_dir_all(path.join(".git")).unwrap();
        std::fs::create_dir_all(path.join("src")).unwrap();
        path
    }

    /// A linked worktree of `main` at `at`: no `.git` directory, just the file
    /// git writes there. `gitdir` is relative when the two are named relative.
    fn worktree(at: PathBuf, gitdir: String) -> PathBuf {
        std::fs::create_dir_all(at.join("src")).unwrap();
        std::fs::write(at.join(".git"), format!("gitdir: {gitdir}\n")).unwrap();
        at
    }

    #[test]
    fn detect_project_walks_up_to_git_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = checkout(dir.path().join("repo"));
        assert_eq!(
            detect_project(&root.join("src"), &[]).as_deref(),
            Some("repo")
        );
        assert_eq!(detect_project(dir.path(), &[]), None);
        assert_eq!(
            workdir_for(&root.join("src"), &[]).as_deref(),
            root.to_str()
        );
    }

    #[test]
    fn a_worktree_belongs_to_its_main_repository() {
        let dir = tempfile::tempdir().unwrap();
        let main = checkout(dir.path().join("shop"));
        let elsewhere = dir.path().join("elsewhere").join("shop-login");
        let tree = worktree(
            elsewhere.clone(),
            format!("{}/.git/worktrees/login", main.display()),
        );
        // A worktree next to its repository, with a relative pointer into it.
        let near = dir.path().join("wt").join("near");
        worktree(near.clone(), "../../shop/.git/worktrees/near".to_string());

        // It is the main repository's project, not one named after the worktree.
        assert_eq!(
            detect_project(&tree.join("src"), &[]).as_deref(),
            Some("shop")
        );
        assert_eq!(
            detect_project(&near.join("src"), &[]).as_deref(),
            Some("shop")
        );
        // Its files are where the work happens, so that is what gets watched.
        assert_eq!(
            workdir_for(&tree.join("src"), &[]).as_deref(),
            elsewhere.to_str()
        );
        // A project attached to the main repository covers every worktree of it.
        let registered = vec![(main.clone(), "shopfront".to_string())];
        assert_eq!(
            detect_project(&tree.join("src"), &registered).as_deref(),
            Some("shopfront")
        );
        // A directory attached to the worktree itself still comes first.
        let registered = vec![
            (main.clone(), "shopfront".to_string()),
            (tree.clone(), "spike".to_string()),
        ];
        assert_eq!(
            detect_project(&tree.join("src"), &registered).as_deref(),
            Some("spike")
        );

        // A submodule's `.git` file points at `.git/modules`, not a worktree:
        // it is a repository of its own, named after its directory.
        let sub = dir.path().join("outer").join("lib");
        std::fs::create_dir_all(sub.join("src")).unwrap();
        std::fs::write(sub.join(".git"), "gitdir: ../../.git/modules/lib\n").unwrap();
        assert_eq!(
            detect_project(&sub.join("src"), &[]).as_deref(),
            Some("lib")
        );
    }

    /// The directory that decides is the innermost one that means something.
    #[test]
    fn the_deepest_of_repository_and_registered_directory_decides() {
        let dir = tempfile::tempdir().unwrap();
        // Two repositories with the same name: only their directories tell them apart.
        let one = checkout(dir.path().join("one").join("srv"));
        let two = checkout(dir.path().join("two").join("srv"));
        let notes = dir.path().join("notes");
        std::fs::create_dir_all(notes.join("2026")).unwrap();
        // A directory of the first repository, and a parent of everything.
        let part = one.join("part");
        std::fs::create_dir_all(&part).unwrap();
        let registered = vec![
            (dir.path().to_path_buf(), "everything".to_string()),
            (two.to_path_buf(), "second".to_string()),
            (notes.clone(), "notes".to_string()),
            (part.clone(), "part-of-one".to_string()),
        ];

        let project = |cwd: &Path| detect_project(cwd, &registered);
        let deeper_than_the_registered_parent = project(&one.join("src"));
        assert_eq!(
            deeper_than_the_registered_parent.as_deref(),
            Some("srv"),
            "the repository is deeper than the registered parent"
        );
        assert_eq!(
            project(&part.join("deep")).as_deref(),
            Some("part-of-one"),
            "a project registered inside a repository covers that part"
        );
        assert_eq!(
            project(&two.join("src")).as_deref(),
            Some("second"),
            "the registered repository beats its name"
        );
        assert_eq!(
            project(&notes.join("2026")).as_deref(),
            Some("notes"),
            "outside any repository"
        );
        assert_eq!(project(dir.path()).as_deref(), Some("everything"));
        let workdir = |cwd: &Path| workdir_for(cwd, &registered);
        assert_eq!(workdir(&part.join("deep")).as_deref(), part.to_str());
        assert_eq!(workdir(&one.join("src")).as_deref(), one.to_str());
    }
}
