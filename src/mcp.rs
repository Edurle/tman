//! `tman mcp`: a [Model Context Protocol](https://modelcontextprotocol.io)
//! server over stdio, for agents that reach tman through an MCP client instead
//! of a shell. Each tool is one `tman` command: the server builds the command
//! line, runs this very executable as a child process, and returns what it
//! printed, so the two front doors cannot drift apart.
//!
//! An MCP client starts the server wherever it likes, so the tools that depend
//! on location take `cwd`, the directory the agent works in, and run the
//! command there; every write takes `actor`.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::io::{BufRead as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context as _, Result};
use serde_json::{Map, Value, json};

use crate::{cli, config};

/// The newest protocol version this server speaks. A client asking for another
/// one gets its own version back: everything used here predates all of them.
const PROTOCOL_VERSION: &str = "2025-06-18";

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

/// What the client is told at `initialize`.
const INSTRUCTIONS: &str = "tman is a task ledger for agents. Call `guide` first. The tools that \
depend on where you are take `cwd`, the directory you are working in; every \
write takes `actor`, your name. `json: true` switches a tool to JSON output.";

/// What the `guide` tool adds to the command-line guide.
const THROUGH_MCP: &str = "Through MCP  (`tman mcp`: the commands above, as tools)
  Tools: {names}.
  The tools that depend on where you are (add, list, log, scan, projects,
  job_add, job_list) take `cwd`, the directory you are working in, absolute. It
  decides the project as your shell would there.
  Every write takes `actor` (your name); without it you are $TM_ACTOR.
  ids, tags and ignore are arrays; `json: true` returns JSON; add returns its
  task as JSON.
  Projects' directories, move, delete and restore stay on the command line, as
  do `tman job slots` and `tman job clean`.";

/// Reads JSON-RPC messages from stdin until it closes, one per line, and
/// writes the answers to stdout. Nothing else may touch either stream.
pub fn serve() -> Result<()> {
    let exe =
        std::env::current_exe().context("cannot find the tman executable to run commands with")?;
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout().lock();
    for line in stdin.lock().lines() {
        let line = line?;
        if let Some(reply) = handle(&line, &exe) {
            serde_json::to_writer(&mut stdout, &reply).context("cannot write to stdout")?;
            stdout.write_all(b"\n")?;
            stdout.flush()?;
        }
    }
    Ok(())
}

/// Answers one incoming line. `None` for a notification, or for a line that
/// says nothing at all.
fn handle(line: &str, exe: &Path) -> Option<Value> {
    if line.trim().is_empty() {
        return None;
    }
    let message: Value = match serde_json::from_str(line) {
        Ok(message) => message,
        Err(_) => {
            return Some(reply(
                Value::Null,
                Err((PARSE_ERROR, "Parse error".to_string())),
            ));
        }
    };
    let Some(object) = message.as_object() else {
        return Some(reply(
            Value::Null,
            Err((INVALID_REQUEST, "Invalid Request".to_string())),
        ));
    };
    let id = object.get("id").filter(|id| !id.is_null()).cloned();
    let Some(method) = object.get("method").and_then(Value::as_str) else {
        return id.map(|id| {
            reply(
                id,
                Err((INVALID_REQUEST, "Invalid Request: no method".to_string())),
            )
        });
    };
    let params = object.get("params").cloned().unwrap_or(Value::Null);
    let result = match method {
        "initialize" => Ok(initialize(&params)),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": definitions() })),
        "tools/call" => call(&params, exe),
        other => Err((METHOD_NOT_FOUND, format!("Method not found: {other}"))),
    };
    id.map(|id| reply(id, result))
}

fn reply(id: Value, result: Result<Value, (i64, String)>) -> Value {
    match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err((code, message)) => {
            json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
        }
    }
}

fn initialize(params: &Value) -> Value {
    json!({
        "protocolVersion": params
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or(PROTOCOL_VERSION),
        "capabilities": { "tools": { "listChanged": false } },
        "serverInfo": { "name": "tman", "version": env!("CARGO_PKG_VERSION") },
        "instructions": INSTRUCTIONS,
    })
}

fn call(params: &Value, exe: &Path) -> Result<Value, (i64, String)> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or((INVALID_PARAMS, "tools/call needs `name`".to_string()))?;
    let tool = TOOLS.iter().find(|tool| tool.name == name).ok_or((
        INVALID_PARAMS,
        format!("unknown tool `{name}`; tools: {}", names()),
    ))?;
    let none = Map::new();
    let arguments = params
        .get("arguments")
        .and_then(Value::as_object)
        .unwrap_or(&none);
    let text = prepare(tool, arguments).and_then(|invocation| match tool.answer {
        Some(answer) => Ok(answer()),
        None => execute(exe, &invocation),
    });
    Ok(match text {
        Ok(text) => tool_result(&text, false),
        Err(text) => tool_result(&text, true),
    })
}

/// A tool's answer, in the only content type this server produces.
fn tool_result(text: &str, is_error: bool) -> Value {
    let mut result = json!({ "content": [{ "type": "text", "text": text }] });
    if is_error {
        result["isError"] = Value::Bool(true);
    }
    result
}

/// Runs the command and returns what it printed. A non-zero exit is an error
/// carrying both streams: a command that moved some tasks and then met an
/// unknown id prints the moves and the failure.
fn execute(exe: &Path, invocation: &Invocation) -> Result<String, String> {
    let mut command = Command::new(exe);
    command
        .args(&invocation.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = invocation.cwd.as_deref() {
        let path = Path::new(cwd);
        if !path.is_absolute() {
            return Err(format!("`cwd` must be an absolute path: {cwd}"));
        }
        if !path.is_dir() {
            return Err(format!("`cwd` is not a directory: {cwd}"));
        }
        command.current_dir(path);
    }
    let output = command
        .output()
        .map_err(|error| format!("cannot run tman: {error}"))?;
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).trim().to_string();
    let (out, err) = (text(&output.stdout), text(&output.stderr));
    // Both streams matter on success too: a note on stderr is how the command
    // says its interruption scan is stale.
    let text = match (out.is_empty(), err.is_empty()) {
        (false, false) => format!("{out}\n{err}"),
        (true, false) => err,
        _ => out,
    };
    if output.status.success() {
        Ok(text)
    } else {
        Err(text)
    }
}

/// `~` and `~/rest` stand for the home directory, as they would in a shell.
fn expand_home(path: &str) -> String {
    match path.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            let home = std::env::home_dir().unwrap_or_else(|| PathBuf::from(path));
            format!("{}{}", home.display(), rest)
        }
        _ => path.to_string(),
    }
}

/// Everything a client needs to know to call the tools.
fn definitions() -> Vec<Value> {
    TOOLS
        .iter()
        .map(|tool| {
            let properties: Map<String, Value> = tool
                .parameters
                .iter()
                .map(|parameter| (parameter.name.to_string(), parameter.schema()))
                .collect();
            let required: Vec<&str> = tool
                .parameters
                .iter()
                .filter(|parameter| parameter.required)
                .map(|parameter| parameter.name)
                .collect();
            json!({
                "name": tool.name,
                "description": tool.description,
                "inputSchema": {
                    "type": "object",
                    "properties": properties,
                    "required": required,
                    "additionalProperties": false,
                },
            })
        })
        .collect()
}

fn names() -> String {
    TOOLS
        .iter()
        .map(|tool| tool.name)
        .collect::<Vec<_>>()
        .join(", ")
}

/// What one call comes to: a `tman` command line, and where to run it.
#[derive(Debug, PartialEq, Eq)]
struct Invocation {
    args: Vec<String>,
    cwd: Option<String>,
}

/// Checks the arguments against the tool's parameters, then builds the
/// command. Problems are for the caller to read and fix, so they come back
/// as plain sentences.
fn prepare(tool: &Tool, arguments: &Map<String, Value>) -> Result<Invocation, String> {
    let known = |name: &str| {
        tool.parameters
            .iter()
            .any(|parameter| parameter.name == name)
    };
    if let Some(name) = arguments.keys().find(|name| !known(name.as_str())) {
        let expected = tool
            .parameters
            .iter()
            .map(|parameter| parameter.name)
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "unknown parameter `{name}`; `{}` takes: {expected}",
            tool.name
        ));
    }
    if let Some(parameter) = tool.parameters.iter().find(|parameter| {
        parameter.required && arguments.get(parameter.name).is_none_or(Value::is_null)
    }) {
        return Err(missing(parameter.name));
    }
    let params = Params::new(arguments);
    build(tool, &params)
}

fn missing(name: &str) -> String {
    format!("missing required parameter `{name}`")
}

/// The common parameters are read here, once, for every tool that has them.
fn build(tool: &Tool, params: &Params) -> Result<Invocation, String> {
    let mut args = (tool.command)(params)?;
    let takes = |name: &str| {
        tool.parameters
            .iter()
            .any(|parameter| parameter.name == name)
    };
    if takes("project") {
        args.option("--project", params.text("project")?);
    }
    if takes("actor") {
        args.option("--actor", Some(config::actor(params.text("actor")?)));
    }
    if takes("json") && params.flag("json")? {
        args.push("--json");
    }
    let cwd = if takes("cwd") {
        params.text("cwd")?.map(expand_home)
    } else {
        None
    };
    Ok(Invocation {
        args: args.command_line(),
        cwd,
    })
}

/// A call's `arguments`, read one parameter at a time with the JSON type
/// checked. Every read is remembered, which holds the schemas and the command
/// builders together: a test checks that each builder reads exactly the
/// parameters its tool declares.
struct Params<'a> {
    values: &'a Map<String, Value>,
    read: RefCell<BTreeSet<&'static str>>,
}

impl<'a> Params<'a> {
    fn new(values: &'a Map<String, Value>) -> Params<'a> {
        Params {
            values,
            read: RefCell::new(BTreeSet::new()),
        }
    }

    fn value(&self, name: &'static str) -> Result<Option<&'a Value>, String> {
        self.read.borrow_mut().insert(name);
        Ok(self.values.get(name).filter(|value| !value.is_null()))
    }

    fn text(&self, name: &'static str) -> Result<Option<&'a str>, String> {
        match self.value(name)? {
            None => Ok(None),
            Some(Value::String(text)) => Ok(Some(text)),
            Some(_) => Err(format!("parameter `{name}` must be a string")),
        }
    }

    fn required_text(&self, name: &'static str) -> Result<&'a str, String> {
        self.text(name)?.ok_or_else(|| missing(name))
    }

    fn integer(&self, name: &'static str) -> Result<Option<i64>, String> {
        match self.value(name)? {
            None => Ok(None),
            Some(value) => number(value)
                .map(Some)
                .ok_or_else(|| format!("parameter `{name}` must be an integer")),
        }
    }

    fn required_integer(&self, name: &'static str) -> Result<i64, String> {
        self.integer(name)?.ok_or_else(|| missing(name))
    }

    fn integers(&self, name: &'static str) -> Result<Vec<i64>, String> {
        let Some(values) = self.value(name)? else {
            return Ok(Vec::new());
        };
        let Some(values) = values.as_array() else {
            return Err(format!("parameter `{name}` must be an array of integers"));
        };
        values
            .iter()
            .map(|value| {
                number(value)
                    .ok_or_else(|| format!("parameter `{name}` must be an array of integers"))
            })
            .collect()
    }

    fn required_integers(&self, name: &'static str) -> Result<Vec<i64>, String> {
        let values = self.integers(name)?;
        if values.is_empty() {
            return Err(format!("parameter `{name}` needs at least one id"));
        }
        Ok(values)
    }

    fn flag(&self, name: &'static str) -> Result<bool, String> {
        match self.value(name)? {
            None => Ok(false),
            Some(Value::Bool(flag)) => Ok(*flag),
            Some(_) => Err(format!("parameter `{name}` must be true or false")),
        }
    }

    fn texts(&self, name: &'static str) -> Result<Vec<String>, String> {
        Ok(self.texts_or_absent(name)?.unwrap_or_default())
    }

    fn texts_or_absent(&self, name: &'static str) -> Result<Option<Vec<String>>, String> {
        let Some(values) = self.value(name)? else {
            return Ok(None);
        };
        let Some(values) = values.as_array() else {
            return Err(format!("parameter `{name}` must be an array of strings"));
        };
        let texts = values
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_string)
                    .ok_or_else(|| format!("parameter `{name}` must be an array of strings"))
            })
            .collect::<Result<Vec<String>, String>>()?;
        Ok(Some(texts))
    }
}

/// Integers only, though a client that types every number as a float may
/// write `3.0`.
fn number(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| {
        value
            .as_f64()
            .filter(|n| n.fract() == 0.0)
            .map(|n| n as i64)
    })
}

/// A `tman` command line under construction. The command comes first and the
/// options after it; positionals are kept apart so that `--` can go before
/// them and a title may start with `-`.
#[derive(Debug, Default, PartialEq, Eq)]
struct Args {
    options: Vec<String>,
    positionals: Vec<String>,
}

impl Args {
    fn new(command: &str) -> Args {
        Args {
            options: vec![command.to_string()],
            positionals: Vec::new(),
        }
    }

    fn push(&mut self, value: impl Into<String>) {
        self.options.push(value.into());
    }

    fn positional(&mut self, value: impl std::fmt::Display) {
        self.positionals.push(value.to_string());
    }

    fn option(&mut self, flag: &str, value: Option<impl std::fmt::Display>) {
        if let Some(value) = value {
            self.push(flag);
            self.push(value.to_string());
        }
    }

    fn repeat(&mut self, flag: &str, values: impl IntoIterator<Item = impl std::fmt::Display>) {
        for value in values {
            self.push(flag);
            self.push(value.to_string());
        }
    }

    fn flag(&mut self, flag: &str, on: bool) {
        if on {
            self.push(flag);
        }
    }

    fn command_line(self) -> Vec<String> {
        let mut line = self.options;
        if !self.positionals.is_empty() {
            line.push("--".to_string());
            line.extend(self.positionals);
        }
        line
    }
}

/// A parameter of a tool: its name in the `arguments` object, whether a call
/// must supply it, and its JSON schema.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Parameter {
    name: &'static str,
    required: bool,
    kind: Kind,
    description: &'static str,
}

impl Parameter {
    const fn new(name: &'static str, kind: Kind, description: &'static str) -> Parameter {
        Parameter {
            name,
            required: false,
            kind,
            description,
        }
    }

    const fn required(name: &'static str, kind: Kind, description: &'static str) -> Parameter {
        Parameter {
            name,
            required: true,
            kind,
            description,
        }
    }

    fn schema(&self) -> Value {
        let mut schema = self.kind.schema();
        schema["description"] = json!(self.description);
        schema
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Text,
    Integer,
    Flag,
    Texts,
    Integers,
    /// One of a few spellings.
    Choice(&'static [&'static str]),
}

impl Kind {
    fn schema(self) -> Value {
        match self {
            Kind::Text => json!({ "type": "string" }),
            Kind::Integer => json!({ "type": "integer" }),
            Kind::Flag => json!({ "type": "boolean" }),
            Kind::Texts => json!({ "type": "array", "items": { "type": "string" } }),
            Kind::Integers => json!({ "type": "array", "items": { "type": "integer" } }),
            Kind::Choice(options) => json!({ "type": "string", "enum": options }),
        }
    }
}

const CWD: Parameter = Parameter::new(
    "cwd",
    Kind::Text,
    "Absolute path of the directory you are working in. It decides the project as a shell would there: the project this directory is attached to, else the name of its git repository (a worktree counts as its main repository). Pass it whenever you work inside a project.",
);
const PROJECT: Parameter = Parameter::new(
    "project",
    Kind::Text,
    "Project by name, instead of deciding it from `cwd`.",
);
const ACTOR: Parameter = Parameter::new(
    "actor",
    Kind::Text,
    "Your name, recorded in the task's history, e.g. \"zcode-frontend\". Default: $TM_ACTOR, else user@host.",
);
const JSON: Parameter = Parameter::new(
    "json",
    Kind::Flag,
    "Return JSON instead of the human-readable text.",
);

/// A tool: what the client sees, and how a call becomes a command line.
struct Tool {
    name: &'static str,
    description: &'static str,
    parameters: &'static [Parameter],
    /// Answers in-process, without a command; `None` for the commands.
    answer: Option<fn() -> String>,
    command: fn(&Params) -> Result<Args, String>,
}

/// The command builder of a job command that takes ids: `tman job pause 3 4`.
macro_rules! job_ids_command {
    ($command:literal) => {
        |p: &Params| {
            let mut args = Args::new("job");
            args.push($command);
            for id in p.required_integers("ids")? {
                args.positional(id);
            }
            Ok(args)
        }
    };
}

/// The command builder of a status command: the ids, and an optional note.
macro_rules! status_command {
    ($command:literal) => {
        |p: &Params| {
            let mut args = Args::new($command);
            args.option("--note", p.text("note")?);
            for id in p.required_integers("ids")? {
                args.positional(id);
            }
            Ok(args)
        }
    };
}

static TOOLS: &[Tool] = &[
    Tool {
        name: "guide",
        description: "tman's short protocol: statuses, commands and conventions. Read it before using tman for the first time, or when unsure which tool to use.",
        parameters: &[],
        answer: Some(guide),
        command: |_| Ok(Args::default()),
    },
    Tool {
        name: "add",
        description: "Create a task and return it as JSON. Its project is decided from `cwd` (or `project`); the git repository around `cwd` becomes the directory watched for interruptions.",
        parameters: &[
            Parameter::required("title", Kind::Text, "Short title."),
            Parameter::new("desc", Kind::Text, "Longer description."),
            Parameter::new(
                "priority",
                Kind::Choice(&["low", "normal", "high", "urgent"]),
                "Default: normal.",
            ),
            Parameter::new("tags", Kind::Texts, "Tags."),
            Parameter::new("parent", Kind::Integer, "Make it a subtask of this task."),
            Parameter::new(
                "due",
                Kind::Text,
                "Due date: 2026-12-31, \"2026-12-31 18:00\", RFC 3339, or relative 90m / 3h / 2d / 1w.",
            ),
            Parameter::new("assignee", Kind::Text, "Who is responsible."),
            Parameter::new(
                "status",
                Kind::Text,
                "Initial status, default todo: a status name or an alias such as in_progress.",
            ),
            Parameter::new(
                "workdir",
                Kind::Text,
                "Directory watched for interruptions, instead of the git repository around `cwd`.",
            ),
            CWD,
            PROJECT,
            ACTOR,
        ],
        answer: None,
        command: |p| {
            let mut args = Args::new("add");
            args.option("--desc", p.text("desc")?);
            args.option("-p", p.text("priority")?);
            args.repeat("--tag", p.texts("tags")?);
            args.option("--parent", p.integer("parent")?);
            args.option("--due", p.text("due")?);
            args.option("-a", p.text("assignee")?);
            args.option("-s", p.text("status")?);
            args.option("--workdir", p.text("workdir")?);
            // The command line prints only the id; a tool caller wants the task.
            args.push("--json");
            args.positional(p.required_text("title")?);
            Ok(args)
        },
    },
    Tool {
        name: "list",
        description: "List tasks: the open ones by default, subtasks indented under their parent. They are the project `cwd` means, unless `project` or `all_projects` says otherwise.",
        parameters: &[
            Parameter::new(
                "status",
                Kind::Text,
                "Only these statuses, comma separated: todo, doing, blocked, break, done, cancelled, or open for the first four.",
            ),
            Parameter::new("all", Kind::Flag, "Include done and cancelled tasks."),
            Parameter::new("tag", Kind::Text, "Only tasks with this tag."),
            Parameter::new("assignee", Kind::Text, "Only tasks assigned to this name."),
            Parameter::new("search", Kind::Text, "Search titles and descriptions."),
            Parameter::new("top", Kind::Flag, "Only tasks without a parent."),
            Parameter::new(
                "parent",
                Kind::Integer,
                "Only direct subtasks of this task.",
            ),
            Parameter::new(
                "all_projects",
                Kind::Flag,
                "Every project, not just the one `cwd` means.",
            ),
            Parameter::new("limit", Kind::Integer, "At most this many tasks."),
            CWD,
            PROJECT,
            JSON,
        ],
        answer: None,
        command: |p| {
            let mut args = Args::new("list");
            args.option("--status", p.text("status")?);
            args.flag("--all", p.flag("all")?);
            args.option("--tag", p.text("tag")?);
            args.option("-a", p.text("assignee")?);
            args.option("-q", p.text("search")?);
            args.flag("--top", p.flag("top")?);
            args.option("--parent", p.integer("parent")?);
            args.flag("--all-projects", p.flag("all_projects")?);
            args.option("-n", p.integer("limit")?);
            Ok(args)
        },
    },
    Tool {
        name: "show",
        description: "One task with its subtasks and history, oldest first.",
        parameters: &[
            Parameter::required("id", Kind::Integer, "The task's id."),
            Parameter::new(
                "limit",
                Kind::Integer,
                "How many history entries to include.",
            ),
            JSON,
        ],
        answer: None,
        command: |p| {
            let mut args = Args::new("show");
            args.option("-n", p.integer("limit")?);
            args.positional(p.required_integer("id")?);
            Ok(args)
        },
    },
    Tool {
        name: "log",
        description: "Recent activity of the project `cwd` means, newest first. With `id`, that task's whole history, oldest first.",
        parameters: &[
            Parameter::new(
                "id",
                Kind::Integer,
                "One task's history instead of the activity stream.",
            ),
            Parameter::new(
                "limit",
                Kind::Integer,
                "At most this many entries; 30 by default.",
            ),
            Parameter::new("all_projects", Kind::Flag, "Every project's activity."),
            CWD,
            PROJECT,
            JSON,
        ],
        answer: None,
        command: |p| {
            let mut args = Args::new("log");
            args.option("-n", p.integer("limit")?);
            args.flag("--all-projects", p.flag("all_projects")?);
            if let Some(id) = p.integer("id")? {
                args.positional(id);
            }
            Ok(args)
        },
    },
    Tool {
        name: "start",
        description: "Move tasks to doing: beginning work, unblocking, or resuming after a break.",
        parameters: &[
            Parameter::required("ids", Kind::Integers, "The tasks' ids."),
            Parameter::new(
                "note",
                Kind::Text,
                "Why, recorded in each task's history; say what was unblocked or resumed.",
            ),
            Parameter::new(
                "workdir",
                Kind::Text,
                "Set the directory watched for interruptions.",
            ),
            ACTOR,
            JSON,
        ],
        answer: None,
        command: |p| {
            let mut args = Args::new("start");
            args.option("--note", p.text("note")?);
            args.option("--workdir", p.text("workdir")?);
            for id in p.required_integers("ids")? {
                args.positional(id);
            }
            Ok(args)
        },
    },
    Tool {
        name: "done",
        description: "Move tasks to done.",
        parameters: &[
            Parameter::required("ids", Kind::Integers, "The tasks' ids."),
            Parameter::new(
                "note",
                Kind::Text,
                "What was done, recorded in each task's history.",
            ),
            ACTOR,
            JSON,
        ],
        answer: None,
        command: status_command!("done"),
    },
    Tool {
        name: "block",
        description: "Move tasks to blocked: waiting on something outside the task.",
        parameters: &[
            Parameter::required("ids", Kind::Integers, "The tasks' ids."),
            Parameter::new("note", Kind::Text, "What it waits for."),
            ACTOR,
            JSON,
        ],
        answer: None,
        command: status_command!("block"),
    },
    Tool {
        name: "break",
        description: "Move tasks to break: interrupted (quota ran out, session lost) and expected to resume. Set it yourself when you know you are stopping; it is more reliable than waiting for `scan`.",
        parameters: &[
            Parameter::required("ids", Kind::Integers, "The tasks' ids."),
            Parameter::new("note", Kind::Text, "Why you stopped."),
            ACTOR,
            JSON,
        ],
        answer: None,
        command: status_command!("break"),
    },
    Tool {
        name: "reopen",
        description: "Move tasks back to todo.",
        parameters: &[
            Parameter::required("ids", Kind::Integers, "The tasks' ids."),
            Parameter::new("note", Kind::Text, "Why."),
            ACTOR,
            JSON,
        ],
        answer: None,
        command: status_command!("reopen"),
    },
    Tool {
        name: "cancel",
        description: "Move tasks to cancelled: not going to be done.",
        parameters: &[
            Parameter::required("ids", Kind::Integers, "The tasks' ids."),
            Parameter::new("note", Kind::Text, "Why."),
            ACTOR,
            JSON,
        ],
        answer: None,
        command: status_command!("cancel"),
    },
    Tool {
        name: "note",
        description: "Add a progress note to a task: what was done, found or decided.",
        parameters: &[
            Parameter::required("id", Kind::Integer, "The task's id."),
            Parameter::required("text", Kind::Text, "The note."),
            ACTOR,
            JSON,
        ],
        answer: None,
        command: |p| {
            let mut args = Args::new("note");
            args.positional(p.required_integer("id")?);
            args.positional(p.required_text("text")?);
            Ok(args)
        },
    },
    Tool {
        name: "claim",
        description: "Assign a task to `actor` and start it. Refuses while someone else holds it, unless `force`.",
        parameters: &[
            Parameter::required("id", Kind::Integer, "The task's id."),
            Parameter::new("force", Kind::Flag, "Take it over from its assignee."),
            ACTOR,
            JSON,
        ],
        answer: None,
        command: |p| {
            let mut args = Args::new("claim");
            args.flag("--force", p.flag("force")?);
            args.positional(p.required_integer("id")?);
            Ok(args)
        },
    },
    Tool {
        name: "update",
        description: "Change fields of a task.",
        parameters: &[
            Parameter::required("id", Kind::Integer, "The task's id."),
            Parameter::new("title", Kind::Text, "New title."),
            Parameter::new(
                "desc",
                Kind::Text,
                "Replace the description; empty clears it.",
            ),
            Parameter::new(
                "priority",
                Kind::Choice(&["low", "normal", "high", "urgent"]),
                "New priority.",
            ),
            Parameter::new("add_tags", Kind::Texts, "Tags to add."),
            Parameter::new("remove_tags", Kind::Texts, "Tags to remove."),
            Parameter::new(
                "tags",
                Kind::Texts,
                "Replace all tags; an empty list clears them.",
            ),
            Parameter::new(
                "due",
                Kind::Text,
                "Due date: 2026-12-31, \"2026-12-31 18:00\", RFC 3339, relative 90m / 3h / 2d / 1w, or none.",
            ),
            Parameter::new(
                "assignee",
                Kind::Text,
                "Assign to this name; empty unassigns.",
            ),
            Parameter::new("parent", Kind::Integer, "Re-parent under this task."),
            Parameter::new("unparent", Kind::Flag, "Make it a top-level task."),
            Parameter::new(
                "workdir",
                Kind::Text,
                "Directory watched for interruptions; empty forgets it.",
            ),
            ACTOR,
            JSON,
        ],
        answer: None,
        command: |p| {
            let mut args = Args::new("update");
            args.option("--title", p.text("title")?);
            args.option("--desc", p.text("desc")?);
            args.option("-p", p.text("priority")?);
            args.repeat("--tag", p.texts("add_tags")?);
            args.repeat("--untag", p.texts("remove_tags")?);
            args.option(
                "--tags",
                p.texts_or_absent("tags")?.map(|tags| tags.join(",")),
            );
            args.option("--due", p.text("due")?);
            args.option("-a", p.text("assignee")?);
            args.option("--parent", p.integer("parent")?);
            args.flag("--unparent", p.flag("unparent")?);
            args.option("--workdir", p.text("workdir")?);
            args.positional(p.required_integer("id")?);
            Ok(args)
        },
    },
    Tool {
        name: "scan",
        description: "Detect interrupted tasks from working-directory activity: a doing task whose directories have been quiet for `after` moves to break, and a break the scanner set moves back once they change again. Run it when wrapping up.",
        parameters: &[
            Parameter::new(
                "after",
                Kind::Text,
                "Quiet time before a doing task counts as interrupted, e.g. 45m, 3h, 2d. Default 1h, or $TM_BREAK_AFTER.",
            ),
            Parameter::new(
                "dry_run",
                Kind::Flag,
                "Report what would change, without writing.",
            ),
            Parameter::new(
                "all_projects",
                Kind::Flag,
                "Every project, not just the one `cwd` means.",
            ),
            Parameter::new("ignore", Kind::Texts, "Extra directory names to skip."),
            CWD,
            PROJECT,
            JSON,
        ],
        answer: None,
        command: |p| {
            let mut args = Args::new("scan");
            args.option("--after", p.text("after")?);
            args.flag("--dry-run", p.flag("dry_run")?);
            args.flag("--all-projects", p.flag("all_projects")?);
            args.repeat("--ignore", p.texts("ignore")?);
            Ok(args)
        },
    },
    Tool {
        name: "projects",
        description: "Every project with its task counts; `*` marks the project `cwd` means.",
        parameters: &[CWD, PROJECT, JSON],
        answer: None,
        command: |_| Ok(Args::new("projects")),
    },
    Tool {
        name: "job_add",
        description: "Queue a shell command to run in the background and return the job as JSON, with `ahead`: how many queued jobs will start before it. It runs with `sh -c` in `cwd` once a slot is free, higher priorities first, and goes on after the call returns: use it for anything long, such as a test suite, a build or an export. Follow it with `job_show`, which gives its status, progress and the end of its output.",
        parameters: &[
            Parameter::required(
                "command",
                Kind::Text,
                "The command line, as typed into a shell.",
            ),
            Parameter::new(
                "title",
                Kind::Text,
                "A short name for the job; default: the command.",
            ),
            Parameter::new(
                "priority",
                Kind::Choice(&["low", "normal", "high", "urgent"]),
                "Default: normal. Higher goes first.",
            ),
            CWD,
            PROJECT,
            ACTOR,
        ],
        answer: None,
        command: |p| {
            let mut args = Args::new("job");
            args.push("add");
            args.option("--title", p.text("title")?);
            args.option("-p", p.text("priority")?);
            // The command line prints only the id; a tool caller wants the job.
            args.push("--json");
            args.positional(p.required_text("command")?);
            Ok(args)
        },
    },
    Tool {
        name: "job_list",
        description: "Background jobs: the active ones and those finished in the last hour, of the project `cwd` means unless told otherwise.",
        parameters: &[
            Parameter::new(
                "status",
                Kind::Text,
                "Only these statuses, comma separated: queued, running, paused, succeeded, failed, cancelled, or active for the first three.",
            ),
            Parameter::new("all", Kind::Flag, "Finished jobs too, however long ago."),
            Parameter::new(
                "all_projects",
                Kind::Flag,
                "Every project, not just the one `cwd` means.",
            ),
            Parameter::new("limit", Kind::Integer, "At most this many jobs."),
            CWD,
            PROJECT,
            JSON,
        ],
        answer: None,
        command: |p| {
            let mut args = Args::new("job");
            args.push("list");
            args.option("--status", p.text("status")?);
            args.flag("--all", p.flag("all")?);
            args.flag("--all-projects", p.flag("all_projects")?);
            args.option("-n", p.integer("limit")?);
            Ok(args)
        },
    },
    Tool {
        name: "job_show",
        description: "One job: its status, progress, the end of its output and its history, oldest first. Poll it to follow a running job until it ends.",
        parameters: &[
            Parameter::required("id", Kind::Integer, "The job's id."),
            Parameter::new(
                "lines",
                Kind::Integer,
                "How many lines of output to include; 20 by default.",
            ),
            JSON,
        ],
        answer: None,
        command: |p| {
            let mut args = Args::new("job");
            args.push("show");
            args.option("-n", p.integer("lines")?);
            args.positional(p.required_integer("id")?);
            Ok(args)
        },
    },
    Tool {
        name: "job_pause",
        description: "Suspend a running command, or hold a queued job back. A paused job gives up its slot, so the queue moves on without it.",
        parameters: &[
            Parameter::required("ids", Kind::Integers, "The jobs' ids."),
            ACTOR,
            JSON,
        ],
        answer: None,
        command: job_ids_command!("pause"),
    },
    Tool {
        name: "job_resume",
        description: "Continue a suspended command, or release a held job back into the queue.",
        parameters: &[
            Parameter::required("ids", Kind::Integers, "The jobs' ids."),
            ACTOR,
            JSON,
        ],
        answer: None,
        command: job_ids_command!("resume"),
    },
    Tool {
        name: "job_cancel",
        description: "Stop jobs: a running command is asked to end, and killed if it does not.",
        parameters: &[
            Parameter::required("ids", Kind::Integers, "The jobs' ids."),
            ACTOR,
            JSON,
        ],
        answer: None,
        command: job_ids_command!("cancel"),
    },
    Tool {
        name: "job_update",
        description: "Change a job's title, or its priority, which is its place in the queue.",
        parameters: &[
            Parameter::required("id", Kind::Integer, "The job's id."),
            Parameter::new("title", Kind::Text, "New name."),
            Parameter::new(
                "priority",
                Kind::Choice(&["low", "normal", "high", "urgent"]),
                "New priority.",
            ),
            ACTOR,
            JSON,
        ],
        answer: None,
        command: |p| {
            let mut args = Args::new("job");
            args.push("update");
            args.option("--title", p.text("title")?);
            args.option("-p", p.text("priority")?);
            args.positional(p.required_integer("id")?);
            Ok(args)
        },
    },
];

/// The command-line guide, plus what changes when it is reached as a tool.
fn guide() -> String {
    format!(
        "{}\n{}",
        cli::GUIDE,
        THROUGH_MCP.replace("{names}", &names())
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str) -> &'static Tool {
        TOOLS
            .iter()
            .find(|tool| tool.name == name)
            .unwrap_or_else(|| panic!("no tool `{name}`"))
    }

    fn arguments(values: Value) -> Map<String, Value> {
        values.as_object().expect("an object").clone()
    }

    /// A value of a kind, for tests that fill in every parameter.
    fn sample(kind: Kind) -> Value {
        match kind {
            Kind::Text | Kind::Choice(_) => json!("sample"),
            Kind::Integer => json!(1),
            Kind::Flag => json!(true),
            Kind::Texts => json!(["sample"]),
            Kind::Integers => json!([1]),
        }
    }

    /// `arguments` with every parameter of `tool` set to a value of its kind.
    fn every_parameter(tool: &Tool) -> Map<String, Value> {
        tool.parameters
            .iter()
            .map(|parameter| (parameter.name.to_string(), sample(parameter.kind)))
            .collect()
    }

    /// `tools/call` as a client sends it; `7` is the request id.
    fn call(name: &str, arguments: Value) -> Value {
        let request = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments },
        });
        handle(&request.to_string(), Path::new("no-such-tman")).expect("a request gets a reply")
    }

    #[test]
    fn every_tool_reads_exactly_the_parameters_it_declares() {
        for tool in TOOLS {
            let values = every_parameter(tool);
            let params = Params::new(&values);
            let built = build(tool, &params);
            assert!(built.is_ok(), "{}: {:?}", tool.name, built);
            let declared: BTreeSet<&str> = tool
                .parameters
                .iter()
                .map(|parameter| parameter.name)
                .collect();
            assert_eq!(*params.read.borrow(), declared, "{}", tool.name);
        }
    }

    #[test]
    fn only_the_tools_that_depend_on_place_take_cwd_and_only_writes_take_an_actor() {
        let with = |parameter: &Parameter| -> Vec<&str> {
            TOOLS
                .iter()
                .filter(|tool| tool.parameters.contains(parameter))
                .map(|tool| tool.name)
                .collect()
        };
        assert_eq!(
            with(&CWD),
            [
                "add", "list", "log", "scan", "projects", "job_add", "job_list"
            ]
        );
        assert_eq!(
            with(&ACTOR),
            [
                "add",
                "start",
                "done",
                "block",
                "break",
                "reopen",
                "cancel",
                "note",
                "claim",
                "update",
                "job_add",
                "job_pause",
                "job_resume",
                "job_cancel",
                "job_update",
            ]
        );
    }

    #[test]
    fn arguments_become_command_lines() {
        let invocation = prepare(
            tool("add"),
            &arguments(json!({
                "title": "Fix login", "desc": "500 on /login", "priority": "high",
                "tags": ["bug", "auth"], "parent": 1, "due": "2d",
                "cwd": "~/code/shop", "project": "shop", "actor": "zcode",
            })),
        )
        .unwrap();
        assert_eq!(
            invocation.args,
            [
                "add",
                "--desc",
                "500 on /login",
                "-p",
                "high",
                "--tag",
                "bug",
                "--tag",
                "auth",
                "--parent",
                "1",
                "--due",
                "2d",
                "--json",
                "--project",
                "shop",
                "--actor",
                "zcode",
                "--",
                "Fix login",
            ]
        );
        let home = std::env::home_dir().expect("a home directory");
        assert_eq!(
            invocation.cwd,
            Some(format!("{}/code/shop", home.display()))
        );

        let invocation = prepare(
            tool("done"),
            &arguments(json!({ "ids": [3, 3.0], "note": "why", "json": true, "actor": "me" })),
        )
        .unwrap();
        assert_eq!(
            invocation.args,
            [
                "done", "--note", "why", "--actor", "me", "--json", "--", "3", "3"
            ]
        );
        assert_eq!(invocation.cwd, None);

        let invocation = prepare(
            tool("update"),
            &arguments(json!({
                "id": 5, "tags": [], "add_tags": ["a"], "unparent": true, "actor": "me",
            })),
        )
        .unwrap();
        assert_eq!(
            invocation.args,
            [
                "update",
                "--tag",
                "a",
                "--tags",
                "",
                "--unparent",
                "--actor",
                "me",
                "--",
                "5",
            ]
        );

        let invocation = prepare(tool("projects"), &arguments(json!({ "cwd": "/tmp" }))).unwrap();
        assert_eq!(invocation.args, ["projects"]);
        assert_eq!(invocation.cwd, Some("/tmp".to_string()));
    }

    #[test]
    fn a_write_without_an_actor_is_still_recorded_as_someone() {
        let invocation = prepare(
            tool("note"),
            &arguments(json!({ "id": 1, "text": "found it" })),
        )
        .unwrap();
        let position = invocation
            .args
            .iter()
            .position(|argument| argument == "--actor")
            .expect("--actor is always passed");
        assert!(!invocation.args[position + 1].is_empty());
        assert_eq!(invocation.args.last().unwrap(), "found it");
    }

    #[test]
    fn bad_arguments_say_what_is_wrong() {
        let unknown = prepare(tool("start"), &arguments(json!({ "id": 3 }))).unwrap_err();
        assert!(
            unknown.starts_with("unknown parameter `id`; `start` takes: "),
            "{unknown}"
        );
        assert!(unknown.contains("ids, note"), "{unknown}");

        let missing = prepare(tool("add"), &arguments(json!({}))).unwrap_err();
        assert_eq!(missing, "missing required parameter `title`");

        let typed = prepare(tool("done"), &arguments(json!({ "ids": "3" }))).unwrap_err();
        assert_eq!(typed, "parameter `ids` must be an array of integers");

        let typed = prepare(tool("show"), &arguments(json!({ "id": "three" }))).unwrap_err();
        assert_eq!(typed, "parameter `id` must be an integer");

        let typed = prepare(tool("list"), &arguments(json!({ "all": "yes" }))).unwrap_err();
        assert_eq!(typed, "parameter `all` must be true or false");

        let empty = prepare(tool("done"), &arguments(json!({ "ids": [] }))).unwrap_err();
        assert_eq!(empty, "parameter `ids` needs at least one id");
    }

    #[test]
    fn initialize_answers_in_the_clients_protocol_version() {
        let exe = Path::new("tman");
        let reply = handle(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}"#,
            exe,
        )
        .unwrap();
        assert_eq!(reply["id"], 1);
        assert_eq!(reply["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(reply["result"]["serverInfo"]["name"], "tman");
        assert_eq!(
            reply["result"]["capabilities"]["tools"]["listChanged"],
            false
        );

        let reply = handle(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
            exe,
        )
        .unwrap();
        assert_eq!(reply["result"]["protocolVersion"], PROTOCOL_VERSION);
    }

    #[test]
    fn notifications_are_left_alone_and_unknown_methods_are_refused() {
        let exe = Path::new("tman");
        assert_eq!(
            handle(
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
                exe
            ),
            None
        );
        assert_eq!(
            handle(
                r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":3}}"#,
                exe
            ),
            None
        );
        assert_eq!(handle("   ", exe), None);

        let reply = handle(
            r#"{"jsonrpc":"2.0","id":"a","method":"resources/list"}"#,
            exe,
        )
        .unwrap();
        assert_eq!(reply["id"], "a");
        assert_eq!(reply["error"]["code"], METHOD_NOT_FOUND);
    }

    #[test]
    fn lines_that_are_not_messages_are_rejected() {
        let exe = Path::new("tman");
        let reply = handle("not json", exe).unwrap();
        assert_eq!(reply["error"]["code"], PARSE_ERROR);
        assert!(reply["id"].is_null());

        let reply = handle("[1, 2]", exe).unwrap();
        assert_eq!(reply["error"]["code"], INVALID_REQUEST);

        let reply = handle(r#"{"jsonrpc":"2.0","id":5}"#, exe).unwrap();
        assert_eq!(reply["error"]["code"], INVALID_REQUEST);
        assert_eq!(reply["id"], 5);
    }

    #[test]
    fn tools_are_listed_with_schemas_and_unknown_tools_are_refused() {
        let reply = handle(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
            Path::new("tman"),
        )
        .unwrap();
        let tools = reply["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), TOOLS.len());
        for tool in tools {
            let schema = &tool["inputSchema"];
            assert_eq!(schema["type"], "object", "{}", tool["name"]);
            assert_eq!(schema["additionalProperties"], false, "{}", tool["name"]);
            assert!(!tool["description"].as_str().unwrap().is_empty());
        }
        let start = tools.iter().find(|tool| tool["name"] == "start").unwrap();
        assert_eq!(start["inputSchema"]["required"], json!(["ids"]));
        assert_eq!(
            start["inputSchema"]["properties"]["ids"]["items"]["type"],
            "integer"
        );

        let reply = call("nope", json!({}));
        assert_eq!(reply["id"], 7);
        assert_eq!(reply["error"]["code"], INVALID_PARAMS);
        assert!(
            reply["error"]["message"]
                .as_str()
                .unwrap()
                .contains("unknown tool `nope`")
        );
    }

    #[test]
    fn guide_is_answered_without_running_anything() {
        let reply = call("guide", json!({}));
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.starts_with("tman — task ledger for agents"));
        assert!(text.contains(&format!("Tools: {}.", names())), "{text}");
        assert_eq!(reply["result"].get("isError"), None);

        let reply = call("guide", json!({ "json": true }));
        assert_eq!(reply["result"]["isError"], true);
    }

    #[test]
    fn a_tool_error_is_a_result_not_a_protocol_error() {
        // A cwd that does not exist fails inside the tool: the model sees why
        // and can fix the call, instead of the client seeing a protocol error.
        let nowhere = tempfile::tempdir().unwrap().path().join("nope");
        let reply = call("add", json!({ "title": "x", "cwd": nowhere }));
        let result = &reply["result"];
        assert_eq!(result["isError"], true);
        let text = result["content"][0]["text"].as_str().unwrap();
        assert_eq!(
            text,
            format!("`cwd` is not a directory: {}", nowhere.display())
        );

        let reply = call("add", json!({ "title": "x", "cwd": "relative/path" }));
        assert!(
            reply["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with("`cwd` must be an absolute path")
        );
    }

    #[test]
    fn home_is_expanded_only_at_the_start() {
        let home = std::env::home_dir().expect("a home directory");
        assert_eq!(expand_home("~/code"), format!("{}/code", home.display()));
        assert_eq!(expand_home("~"), home.display().to_string());
        assert_eq!(expand_home("/home/~x"), "/home/~x");
        assert_eq!(expand_home("a~"), "a~");
    }
}
