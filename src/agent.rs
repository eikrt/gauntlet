//! Built-in agent tools for the chat: `read`, `write`, `edit` and `bash`,
//! confined to a workspace root, plus the approval modes. Tool calls are
//! first `prepare`d (validated, and for edits/writes diffed) on the main
//! thread; the app then asks for approval if the mode requires it, and
//! applies the change or runs the command (`spawn_bash`, on its own thread).

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::sandbox::BashPolicy;

/// Cap on lines returned by one `read` (per range when no limit is given).
const READ_LIMIT: usize = 2000;
const LINE_CHARS: usize = 2000;
/// Bash output kept for the model: head and tail lines beyond this.
const BASH_KEEP_LINES: usize = 150;
const BASH_DEFAULT_TIMEOUT: u64 = 120;
const BASH_MAX_TIMEOUT: u64 = 600;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Ask before every write, edit and bash command.
    Manual,
    /// Run everything without asking.
    Auto,
    /// Read-only: only `read` is offered, and the model is told to plan.
    Plan,
}

impl Mode {
    /// Shift+Tab order.
    pub fn next(self) -> Mode {
        match self {
            Mode::Manual => Mode::Auto,
            Mode::Auto => Mode::Plan,
            Mode::Plan => Mode::Manual,
        }
    }

    pub fn parse(s: &str) -> Option<Mode> {
        match s {
            "manual" => Some(Mode::Manual),
            "auto" => Some(Mode::Auto),
            "plan" => Some(Mode::Plan),
            _ => None,
        }
    }
}

/// `gauntlet.agent`.
#[derive(Debug, Clone)]
pub struct AgentSettings {
    /// Canonical working directory gauntlet was launched from; the file
    /// tools can't reach outside it.
    pub root: PathBuf,
    /// Mode at startup.
    pub mode: Mode,
    /// Bash command prefixes that run without asking in manual mode.
    pub allow: Vec<String>,
    /// Run bash under Landlock (default); `false` runs it unconfined.
    pub sandbox: bool,
    /// Extra directories bash may write to, besides the working directory
    /// and the temp dirs (canonical).
    pub writable: Vec<PathBuf>,
}

impl AgentSettings {
    /// The bash policy these settings ask for. Writable by default: the
    /// working directory, `/tmp` and `$TMPDIR`, and `/dev/null`.
    pub fn bash_policy(&self) -> BashPolicy {
        if !self.sandbox {
            return BashPolicy::Unconfined;
        }
        let mut writable = vec![self.root.clone()];
        for dir in [PathBuf::from("/tmp"), std::env::temp_dir(), PathBuf::from("/dev/null")] {
            if let Ok(dir) = dir.canonicalize() {
                writable.push(dir);
            }
        }
        writable.extend(self.writable.iter().cloned());
        let mut seen = std::collections::HashSet::new();
        writable.retain(|p| seen.insert(p.clone()));
        BashPolicy::landlock(writable)
    }
}

pub const TOOLS: &[&str] = &["read", "write", "edit", "bash"];

/// OpenAI tool schemas for the built-ins available in `mode`.
pub fn schemas(mode: Mode) -> Vec<Value> {
    let function = |name: &str, description: &str, parameters: Value| {
        json!({ "type": "function", "function": { "name": name, "description": description, "parameters": parameters } })
    };
    let mut tools = vec![function(
        "read",
        "Read a text file (returned with line numbers) or list a directory. For large files pass offset/limit, or several ranges.",
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Path relative to the working directory" },
                "offset": { "type": "integer", "description": "1-based line to start at" },
                "limit": { "type": "integer", "description": "Number of lines to read" },
                "ranges": {
                    "type": "array",
                    "description": "Several segments to read, instead of offset/limit",
                    "items": { "type": "object", "properties": { "offset": { "type": "integer" }, "limit": { "type": "integer" } }, "required": ["offset"] }
                }
            },
            "required": ["path"]
        }),
    )];
    if mode == Mode::Plan {
        return tools;
    }
    tools.push(function(
        "edit",
        "Replace an exact snippet of a file. old_string must match exactly once (copy it from read output without the line-number prefix), unless replace_all is true. Read the file first.",
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "old_string": { "type": "string" },
                "new_string": { "type": "string" },
                "replace_all": { "type": "boolean" }
            },
            "required": ["path", "old_string", "new_string"]
        }),
    ));
    tools.push(function(
        "write",
        "Create a file, or replace a whole file (read it first). Prefer edit for changes to existing files.",
        json!({
            "type": "object",
            "properties": { "path": { "type": "string" }, "content": { "type": "string" } },
            "required": ["path", "content"]
        }),
    ));
    tools.push(function(
        "bash",
        "Run a shell command in the working directory in a fresh bash (no state carries over; nothing interactive). Returns exit code and combined stdout/stderr.",
        json!({
            "type": "object",
            "properties": {
                "command": { "type": "string" },
                "timeout": { "type": "integer", "description": "Seconds, default 120, max 600" }
            },
            "required": ["command"]
        }),
    ));
    tools
}

/// Date and OS, for the start of the system prompt: models otherwise guess
/// both (often wrongly). Recomputed per request, so it changes at midnight.
pub fn environment() -> String {
    let today = crate::session::local_time(
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs(),
        "%Y-%m-%d (%A)",
    );
    // e.g. "NixOS 27.05 (Axolotl)" from /etc/os-release, else just "linux".
    let os = std::fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|s| s.lines().find_map(|l| l.strip_prefix("PRETTY_NAME=").map(|v| v.trim_matches('"').to_string())))
        .unwrap_or_else(|| std::env::consts::OS.to_string());
    format!("Today is {today}. OS: {os}, {}.", std::env::consts::ARCH)
}

/// System prompt for the agent (the project memory and the user's
/// `gauntlet.chat.system` / `/system` text are appended by the caller).
pub fn system_prompt(mode: Mode, root: &Path, bash: &BashPolicy) -> String {
    let mut prompt = format!(
        "You are a coding agent in the terminal app gauntlet, working in {} (the working directory; file tools can't reach outside it). {}\n\
         Tools: read (files with line numbers, or directory listings), edit (exact snippet replacement), \
         write (create or replace a file), bash (one-off shell commands in the working directory).\n\
         Paths are relative to the working directory. Read a file before editing or overwriting it, unless its full \
         contents are already in this prompt; prefer small edits, check your work (build, tests) when it makes sense, \
         and keep replies short.",
        root.display(),
        environment()
    );
    if let BashPolicy::Landlock { writable, .. } = bash {
        prompt.push_str(&format!(
            "\nbash runs in a Landlock sandbox: it can read anything but write only in {}. \
             \"Permission denied\" when writing elsewhere is the sandbox; work within those directories.",
            writable_summary(root, writable)
        ));
    }
    match mode {
        Mode::Plan => prompt.push_str(
            "\n\nPLAN MODE: you must not change anything; only `read` is available. Investigate as needed, \
             then reply with a concise, numbered plan. The user will switch modes to let you carry it out.",
        ),
        Mode::Manual => prompt.push_str("\n\nThe user approves each edit, write and command; a denied call means: do something else or ask."),
        Mode::Auto => {}
    }
    prompt
}

/// The sandbox's writable paths as the model needs them: the working
/// directory and temp dirs by role (their concrete paths are noise, e.g. a
/// Nix shell's TMPDIR), then any extra `writable` dirs by path.
fn writable_summary(root: &Path, writable: &[PathBuf]) -> String {
    let temp: Vec<PathBuf> = [PathBuf::from("/tmp"), std::env::temp_dir()].iter().filter_map(|p| p.canonicalize().ok()).collect();
    let extra: Vec<String> = writable
        .iter()
        .filter(|p| p.as_path() != root && p.as_path() != Path::new("/dev/null") && !temp.contains(p))
        .map(|p| p.display().to_string())
        .collect();
    let mut summary = "the working directory, /tmp and $TMPDIR".to_string();
    if !extra.is_empty() {
        summary.push_str(&format!(", plus {}", extra.join(", ")));
    }
    summary
}

/// A line of a diff shown for approval (numbers: old for context/removed,
/// new for added).
#[derive(Debug, Clone)]
pub enum DiffLine {
    Context(usize, String),
    Removed(usize, String),
    Added(usize, String),
}

/// A validated `write` or `edit`, not yet applied.
#[derive(Debug, Clone)]
pub struct Change {
    pub tool: &'static str,
    pub path: PathBuf,
    /// Path as shown (relative to the root).
    pub shown: String,
    pub old: Option<String>,
    pub new: String,
    pub diff: Vec<DiffLine>,
}

impl Change {
    /// `+3 -1`
    pub fn stat(&self) -> String {
        let added = self.diff.iter().filter(|d| matches!(d, DiffLine::Added(..))).count();
        let removed = self.diff.iter().filter(|d| matches!(d, DiffLine::Removed(..))).count();
        format!("+{added} -{removed}")
    }
}

/// What a tool call turned into after validation.
pub enum Prepared {
    /// Finished already (`read`, or an error): what to show and what the
    /// model gets.
    Done { summary: String, result: String, ok: bool },
    Change(Change),
    Bash { command: String, timeout: Duration },
}

impl Prepared {
    fn error(summary: String, message: impl Into<String>) -> Prepared {
        Prepared::Done { summary, result: format!("error: {}", message.into()), ok: false }
    }
}

/// Files the agent has read (content hashes, to refuse blind or stale
/// overwrites) and its undo stack.
pub struct Workspace {
    pub root: PathBuf,
    /// How `bash` runs (Landlock helper, unconfined, or refused).
    pub bash: BashPolicy,
    seen: HashMap<PathBuf, u64>,
    undo: Vec<(PathBuf, String, Option<Vec<u8>>)>,
}

fn hash(bytes: &[u8]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}

impl Workspace {
    pub fn new(root: PathBuf, bash: BashPolicy) -> Self {
        Workspace { root, bash, seen: HashMap::new(), undo: Vec::new() }
    }

    /// Resolve a model-supplied path inside the root (symlinks included).
    fn resolve(&self, path: &str) -> Result<PathBuf, String> {
        if path.trim().is_empty() {
            return Err("empty path".into());
        }
        let joined = self.root.join(path);
        // Canonicalize the longest existing ancestor, then re-append the rest.
        let mut existing = joined.as_path();
        let mut rest = Vec::new();
        while !existing.exists() {
            let name = existing.file_name().ok_or_else(|| format!("invalid path {path}"))?;
            rest.push(name.to_owned());
            existing = existing.parent().ok_or_else(|| format!("invalid path {path}"))?;
        }
        let mut real = existing.canonicalize().map_err(|e| format!("{path}: {e}"))?;
        for name in rest.iter().rev() {
            real.push(name);
        }
        if real.components().any(|c| c == Component::ParentDir) || !real.starts_with(&self.root) {
            return Err(format!("{path} is outside the working directory {}", self.root.display()));
        }
        Ok(real)
    }

    fn shown(&self, path: &Path) -> String {
        path.strip_prefix(&self.root).map_or_else(|_| path.display().to_string(), |p| p.display().to_string())
    }

    /// Validate a built-in tool call; `None` if `name` isn't a built-in.
    pub fn prepare(&mut self, name: &str, arguments: &str, mode: Mode) -> Option<Prepared> {
        if !TOOLS.contains(&name) {
            return None;
        }
        let args: Value = match serde_json::from_str(arguments) {
            Ok(v) => v,
            Err(e) => return Some(Prepared::error(format!("{name} (bad arguments)"), format!("arguments are not valid JSON ({e}); send a JSON object"))),
        };
        let s = |k: &str| args.get(k).and_then(Value::as_str);
        let path = s("path").unwrap_or("");
        if mode == Mode::Plan && name != "read" {
            return Some(Prepared::error(format!("{name} {path}"), "plan mode is read-only; only `read` is available. Reply with your plan."));
        }
        Some(match name {
            "read" => self.read(path, &args),
            "bash" => match s("command").map(str::trim).filter(|c| !c.is_empty()) {
                None => Prepared::error("bash".into(), "missing `command`"),
                Some(command) if matches!(self.bash, BashPolicy::Unavailable(_)) => {
                    Prepared::error(format!("bash  {command}"), self.bash.describe())
                }
                Some(command) => {
                    let secs = args.get("timeout").and_then(Value::as_u64).unwrap_or(BASH_DEFAULT_TIMEOUT).clamp(1, BASH_MAX_TIMEOUT);
                    Prepared::Bash { command: command.to_string(), timeout: Duration::from_secs(secs) }
                }
            },
            "write" => match s("content") {
                None => Prepared::error(format!("write {path}"), "missing `content`"),
                Some(content) => self.change("write", path, |_| Ok(content.to_string())),
            },
            _ => match (s("old_string"), s("new_string")) {
                (Some(old), Some(new)) => {
                    let all = args.get("replace_all").and_then(Value::as_bool).unwrap_or(false);
                    self.change("edit", path, |current| {
                        let current = current.ok_or("the file doesn't exist; use write to create it")?;
                        if old.is_empty() {
                            return Err("old_string is empty".into());
                        }
                        match current.matches(old).count() {
                            0 => Err("old_string not found. Read the file again and copy the exact text (whitespace included, no line-number prefixes).".into()),
                            1 => Ok(current.replacen(old, new, 1)),
                            _ if all => Ok(current.replace(old, new)),
                            n => Err(format!("old_string matches {n} times; include more surrounding lines to make it unique, or set replace_all")),
                        }
                    })
                }
                _ => Prepared::error(format!("edit {path}"), "missing `old_string` or `new_string`"),
            },
        })
    }

    fn read(&mut self, path: &str, args: &Value) -> Prepared {
        let summary = format!("read {path}");
        let real = match self.resolve(path) {
            Ok(p) => p,
            Err(e) => return Prepared::error(summary, e),
        };
        if real.is_dir() {
            let mut entries: Vec<String> = match std::fs::read_dir(&real) {
                Ok(dir) => dir
                    .filter_map(Result::ok)
                    .map(|e| {
                        let name = e.file_name().to_string_lossy().to_string();
                        if e.path().is_dir() { format!("{name}/") } else { name }
                    })
                    .collect(),
                Err(e) => return Prepared::error(summary, e.to_string()),
            };
            entries.sort();
            let total = entries.len();
            entries.truncate(500);
            let summary = format!("list {} ({total} entries)", self.shown(&real));
            return Prepared::Done { summary, result: entries.join("\n"), ok: true };
        }
        let bytes = match std::fs::read(&real) {
            Ok(b) => b,
            Err(e) => return Prepared::error(summary, e.to_string()),
        };
        self.seen.insert(real.clone(), hash(&bytes));
        if bytes.iter().take(8192).any(|b| *b == 0) {
            return Prepared::Done { summary, result: format!("binary file, {} bytes", bytes.len()), ok: true };
        }
        let text = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = text.lines().collect();
        let n = lines.len();
        let ranges: Vec<(usize, usize)> = match args.get("ranges").and_then(Value::as_array) {
            Some(list) if !list.is_empty() => list
                .iter()
                .map(|r| {
                    let offset = r.get("offset").and_then(Value::as_u64).unwrap_or(1).max(1) as usize;
                    (offset, r.get("limit").and_then(Value::as_u64).map_or(READ_LIMIT, |l| l as usize))
                })
                .collect(),
            _ => {
                let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(1).max(1) as usize;
                vec![(offset, args.get("limit").and_then(Value::as_u64).map_or(READ_LIMIT, |l| l as usize))]
            }
        };
        let mut out = Vec::new();
        let mut shown = Vec::new();
        for (offset, limit) in ranges {
            let end = (offset - 1 + limit.min(READ_LIMIT)).min(n);
            if offset > n {
                out.push(format!("[line {offset} is past the end: the file has {n} lines]"));
                continue;
            }
            if !out.is_empty() {
                out.push("…".into());
            }
            for (i, line) in lines[offset - 1..end].iter().enumerate() {
                let line: String = line.chars().take(LINE_CHARS).collect();
                out.push(format!("{:>6}│{line}", offset + i));
            }
            shown.push(format!("{offset}–{end}"));
        }
        let whole = shown.len() == 1 && shown[0] == format!("1–{n}");
        let label = if whole { format!("{n} lines") } else { format!("lines {} of {n}", shown.join(", ")) };
        if !whole {
            out.insert(0, format!("[{label}]"));
        }
        if n == 0 {
            out.push("(empty file)".into());
        }
        Prepared::Done { summary: format!("read {} ({label})", self.shown(&real)), result: out.join("\n"), ok: true }
    }

    /// Validate a write/edit: compute the new content and its diff.
    fn change(&mut self, tool: &'static str, path: &str, make: impl FnOnce(Option<&str>) -> Result<String, String>) -> Prepared {
        let summary = format!("{tool} {path}");
        let real = match self.resolve(path) {
            Ok(p) => p,
            Err(e) => return Prepared::error(summary, e),
        };
        if real.is_dir() {
            return Prepared::error(summary, "that's a directory");
        }
        let old = match std::fs::read(&real) {
            Ok(bytes) => {
                match self.seen.get(&real) {
                    None => return Prepared::error(summary, format!("read {path} before changing it")),
                    Some(h) if *h != hash(&bytes) => {
                        return Prepared::error(summary, format!("{path} changed since you read it; read it again"))
                    }
                    _ => {}
                }
                Some(String::from_utf8_lossy(&bytes).to_string())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Prepared::error(summary, e.to_string()),
        };
        match make(old.as_deref()) {
            Err(e) => Prepared::error(summary, e),
            Ok(new) if Some(&new) == old.as_ref() => Prepared::error(summary, "that change leaves the file as it is"),
            Ok(new) => {
                let diff = diff(old.as_deref().unwrap_or(""), &new);
                Prepared::Change(Change { tool, shown: self.shown(&real), path: real, old, new, diff })
            }
        }
    }

    /// Write an approved change (keeping the old content for `/undo`).
    pub fn apply(&mut self, change: &Change) -> Result<String, String> {
        if let Some(dir) = change.path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let before = std::fs::read(&change.path).ok();
        std::fs::write(&change.path, &change.new).map_err(|e| format!("{}: {e}", change.shown))?;
        self.seen.insert(change.path.clone(), hash(change.new.as_bytes()));
        self.undo.push((change.path.clone(), change.shown.clone(), before));
        let lines = change.new.lines().count();
        Ok(match (change.tool, &change.old) {
            ("write", None) => format!("created {} ({lines} lines)", change.shown),
            ("write", Some(_)) => format!("wrote {} ({lines} lines, {})", change.shown, change.stat()),
            _ => format!("edited {} ({})\n{}", change.shown, change.stat(), snippet(&change.diff, &change.new)),
        })
    }

    /// Count `path` as read at its current content (the model got it some
    /// other way, e.g. the project memory in the system prompt), so it can
    /// be edited without a `read` first. Paths outside the root are ignored.
    pub fn mark_read(&mut self, path: &Path) {
        if let (Ok(real), Ok(bytes)) = (path.canonicalize(), std::fs::read(path)) {
            if real.starts_with(&self.root) {
                self.seen.insert(real, hash(&bytes));
            }
        }
    }

    /// Revert the last applied change; a description of what happened.
    pub fn undo(&mut self) -> Option<String> {
        let (path, shown, before) = self.undo.pop()?;
        self.seen.remove(&path);
        Some(match before {
            Some(bytes) => match std::fs::write(&path, bytes) {
                Ok(()) => format!("restored {shown}"),
                Err(e) => format!("couldn't restore {shown}: {e}"),
            },
            None => match std::fs::remove_file(&path) {
                Ok(()) => format!("removed {shown} (it was created by the agent)"),
                Err(e) => format!("couldn't remove {shown}: {e}"),
            },
        })
    }
}

/// New lines around an edit, numbered, so the model sees the result.
fn snippet(diff: &[DiffLine], new: &str) -> String {
    let lines: Vec<&str> = new.lines().collect();
    let added: Vec<usize> = diff.iter().filter_map(|d| if let DiffLine::Added(n, _) = d { Some(*n) } else { None }).collect();
    let (first, last) = match (added.first(), added.last()) {
        (Some(f), Some(l)) => (*f, *l),
        _ => return String::new(),
    };
    let from = first.saturating_sub(3).max(1);
    let to = (last + 3).min(lines.len());
    (from..=to).filter_map(|n| lines.get(n - 1).map(|l| format!("{n:>6}│{l}"))).collect::<Vec<_>>().join("\n")
}

/// Line diff by trimming the common prefix and suffix: good enough for a
/// single edit, with two lines of context.
pub fn diff(old: &str, new: &str) -> Vec<DiffLine> {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    let pre = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let max_suf = a.len().min(b.len()) - pre;
    let suf = a.iter().rev().zip(b.iter().rev()).take(max_suf).take_while(|(x, y)| x == y).count();
    let mut out = Vec::new();
    for i in pre.saturating_sub(2)..pre {
        out.push(DiffLine::Context(i + 1, a[i].to_string()));
    }
    for (i, line) in a.iter().enumerate().take(a.len() - suf).skip(pre) {
        out.push(DiffLine::Removed(i + 1, line.to_string()));
    }
    for (i, line) in b.iter().enumerate().take(b.len() - suf).skip(pre) {
        out.push(DiffLine::Added(i + 1, line.to_string()));
    }
    for i in (a.len() - suf)..(a.len() - suf + 2).min(a.len()) {
        out.push(DiffLine::Context(i + 1, a[i].to_string()));
    }
    out
}

/// Key under which "always allow" is remembered, if this call may be
/// auto-approved at all. Bash commands only qualify without shell operators,
/// so an allowed prefix can't smuggle in a second command.
pub fn approval_key(prepared: &Prepared) -> Option<String> {
    match prepared {
        Prepared::Change(c) => Some(c.tool.to_string()),
        Prepared::Bash { command, .. } if !has_shell_operators(command) => {
            command.split_whitespace().next().map(|w| format!("bash:{w}"))
        }
        _ => None,
    }
}

pub fn has_shell_operators(command: &str) -> bool {
    command.contains(|c| matches!(c, ';' | '&' | '|' | '`' | '$' | '<' | '>' | '\n' | '(' | ')'))
}

/// Is `command` covered by a configured allow prefix?
pub fn allowed(command: &str, allow: &[String]) -> bool {
    !has_shell_operators(command)
        && allow.iter().any(|p| {
            command == p || command.strip_prefix(p.as_str()).is_some_and(|rest| rest.starts_with(' '))
        })
}

/// A running bash command: its process group, to kill it.
pub struct BashHandle {
    pgid: u32,
    killed: Arc<AtomicBool>,
}

impl BashHandle {
    pub fn kill(&self) {
        self.killed.store(true, Ordering::SeqCst);
        let _ = Command::new("kill").args(["-KILL", "--", &format!("-{}", self.pgid)]).status();
    }
}

/// Run `command` with `bash -c` at `cwd` (under `policy`) on a new thread,
/// in its own process group. `on_output` gets chunks as they arrive; `on_done` gets
/// the result for the model (exit code + output, long output cut in the
/// middle).
pub fn spawn_bash(
    command: &str,
    policy: &BashPolicy,
    cwd: &Path,
    timeout: Duration,
    mut on_output: impl FnMut(String) + Send + 'static,
    on_done: impl FnOnce(String) + Send + 'static,
) -> Result<BashHandle, String> {
    // Merge stderr into stdout so the output stays in order.
    let mut child = policy
        .command(&format!("exec 2>&1\n{command}"))?
        .current_dir(cwd)
        .env("PAGER", "cat")
        .env("GIT_PAGER", "cat")
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|e| format!("can't start bash: {e}"))?;
    let pgid = child.id();
    let killed = Arc::new(AtomicBool::new(false));
    let handle = BashHandle { pgid, killed: killed.clone() };
    let mut stdout = child.stdout.take().expect("piped");
    std::thread::spawn(move || {
        let started = Instant::now();
        let done = Arc::new(AtomicBool::new(false));
        let timed_out = Arc::new(AtomicBool::new(false));
        {
            let (done, timed_out) = (done.clone(), timed_out.clone());
            std::thread::spawn(move || {
                while !done.load(Ordering::SeqCst) {
                    if started.elapsed() >= timeout {
                        timed_out.store(true, Ordering::SeqCst);
                        let _ = Command::new("kill").args(["-KILL", "--", &format!("-{pgid}")]).status();
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            });
        }
        let mut output = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match stdout.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    output.extend_from_slice(&buf[..n]);
                    on_output(String::from_utf8_lossy(&buf[..n]).to_string());
                }
            }
        }
        let status = child.wait();
        done.store(true, Ordering::SeqCst);
        let text = String::from_utf8_lossy(&output).to_string();
        let lines: Vec<&str> = text.lines().collect();
        let body = if lines.len() > 2 * BASH_KEEP_LINES {
            format!(
                "{}\n… {} lines cut …\n{}",
                lines[..BASH_KEEP_LINES].join("\n"),
                lines.len() - 2 * BASH_KEEP_LINES,
                lines[lines.len() - BASH_KEEP_LINES..].join("\n")
            )
        } else {
            text.trim_end().to_string()
        };
        let head = if timed_out.load(Ordering::SeqCst) {
            format!("timed out after {}s (killed)", timeout.as_secs())
        } else if killed.load(Ordering::SeqCst) {
            "cancelled by the user (killed)".to_string()
        } else {
            match status.ok().and_then(|s| s.code()) {
                Some(code) => format!("exit code {code}"),
                None => "killed by a signal".to_string(),
            }
        };
        on_done(if body.is_empty() { format!("{head}\n(no output)") } else { format!("{head}\n{body}") });
    });
    Ok(handle)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh workspace in a temp dir with `files`.
    fn workspace(files: &[(&str, &str)]) -> Workspace {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "gauntlet-agent-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (path, content) in files {
            let p = dir.join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, content).unwrap();
        }
        Workspace::new(dir.canonicalize().unwrap(), BashPolicy::Unconfined)
    }

    fn run(w: &mut Workspace, tool: &str, args: Value, mode: Mode) -> Prepared {
        w.prepare(tool, &args.to_string(), mode).expect("built-in")
    }

    fn done(p: Prepared) -> (String, bool) {
        match p {
            Prepared::Done { result, ok, .. } => (result, ok),
            _ => panic!("expected Done"),
        }
    }

    fn change(p: Prepared) -> Change {
        match p {
            Prepared::Change(c) => c,
            Prepared::Done { result, .. } => panic!("expected Change, got {result}"),
            Prepared::Bash { .. } => panic!("expected Change, got Bash"),
        }
    }

    #[test]
    fn paths_stay_inside_the_root() {
        let mut w = workspace(&[("a.txt", "a")]);
        for path in ["../x", "/etc/passwd", "sub/../../x", ""] {
            let (result, ok) = done(run(&mut w, "read", json!({ "path": path }), Mode::Manual));
            assert!(!ok, "{path} should be refused: {result}");
        }
        std::os::unix::fs::symlink("/etc", w.root.join("link")).unwrap();
        let (result, ok) = done(run(&mut w, "read", json!({ "path": "link/hostname" }), Mode::Manual));
        assert!(!ok && result.contains("outside"), "{result}");
        let (_, ok) = done(run(&mut w, "read", json!({ "path": "a.txt" }), Mode::Manual));
        assert!(ok);
    }

    #[test]
    fn read_numbers_lines_and_reads_ranges() {
        let text: String = (1..=10).map(|n| format!("line {n}\n")).collect();
        let mut w = workspace(&[("f.txt", &text)]);
        let (result, _) = done(run(&mut w, "read", json!({ "path": "f.txt" }), Mode::Manual));
        assert!(result.starts_with("     1│line 1\n"), "{result}");
        let (result, _) = done(run(
            &mut w,
            "read",
            json!({ "path": "f.txt", "ranges": [{ "offset": 2, "limit": 2 }, { "offset": 9 }] }),
            Mode::Manual,
        ));
        assert_eq!(result, "[lines 2–3, 9–10 of 10]\n     2│line 2\n     3│line 3\n…\n     9│line 9\n    10│line 10");
    }

    #[test]
    fn edit_requires_read_and_a_unique_match() {
        let mut w = workspace(&[("f.rs", "a\nb\na\n")]);
        let (result, ok) = done(run(&mut w, "edit", json!({ "path": "f.rs", "old_string": "b", "new_string": "B" }), Mode::Manual));
        assert!(!ok && result.contains("read f.rs before"), "{result}");
        run(&mut w, "read", json!({ "path": "f.rs" }), Mode::Manual);
        let (result, ok) = done(run(&mut w, "edit", json!({ "path": "f.rs", "old_string": "a", "new_string": "A" }), Mode::Manual));
        assert!(!ok && result.contains("2 times"), "{result}");
        let c = change(run(&mut w, "edit", json!({ "path": "f.rs", "old_string": "b", "new_string": "B" }), Mode::Manual));
        assert_eq!(c.new, "a\nB\na\n");
        assert_eq!(c.stat(), "+1 -1");
        w.apply(&c).unwrap();
        assert_eq!(std::fs::read_to_string(w.root.join("f.rs")).unwrap(), "a\nB\na\n");
        assert_eq!(w.undo().unwrap(), "restored f.rs");
        assert_eq!(std::fs::read_to_string(w.root.join("f.rs")).unwrap(), "a\nb\na\n");
    }

    #[test]
    fn write_refuses_stale_files_and_undo_removes_created_ones() {
        let mut w = workspace(&[("f.txt", "old")]);
        run(&mut w, "read", json!({ "path": "f.txt" }), Mode::Manual);
        std::fs::write(w.root.join("f.txt"), "changed elsewhere").unwrap();
        let (result, ok) = done(run(&mut w, "write", json!({ "path": "f.txt", "content": "new" }), Mode::Manual));
        assert!(!ok && result.contains("changed since"), "{result}");
        let c = change(run(&mut w, "write", json!({ "path": "dir/new.txt", "content": "x\n" }), Mode::Manual));
        assert!(w.apply(&c).unwrap().starts_with("created dir/new.txt"));
        assert!(w.root.join("dir/new.txt").exists());
        w.undo();
        assert!(!w.root.join("dir/new.txt").exists());
    }

    #[test]
    fn plan_mode_only_reads() {
        let mut w = workspace(&[("f.txt", "x")]);
        assert_eq!(schemas(Mode::Plan).len(), 1);
        let (result, ok) = done(run(&mut w, "bash", json!({ "command": "ls" }), Mode::Plan));
        assert!(!ok && result.contains("plan mode"), "{result}");
    }

    #[test]
    fn allowlist_ignores_chained_commands() {
        let allow = vec!["cargo test".to_string()];
        assert!(allowed("cargo test", &allow));
        assert!(allowed("cargo test --lib", &allow));
        assert!(!allowed("cargo testx", &allow));
        assert!(!allowed("cargo test && rm -rf ~", &allow));
        assert!(!allowed("cargo test; ls", &allow));
        assert_eq!(approval_key(&Prepared::Bash { command: "ls -la".into(), timeout: Duration::ZERO }).as_deref(), Some("bash:ls"));
        assert_eq!(approval_key(&Prepared::Bash { command: "ls | wc".into(), timeout: Duration::ZERO }), None);
    }

    #[test]
    fn bash_is_refused_without_a_sandbox() {
        let mut w = workspace(&[]);
        w.bash = BashPolicy::Unavailable("no landlock".into());
        let (result, ok) = done(run(&mut w, "bash", json!({ "command": "ls" }), Mode::Auto));
        assert!(!ok && result.contains("no landlock"), "{result}");
    }

    #[test]
    fn system_prompt_names_dirs_by_role() {
        let root = PathBuf::from("/work");
        let tmp = std::env::temp_dir().canonicalize().unwrap();
        let extra = PathBuf::from("/home/me/.cargo");
        let policy = BashPolicy::Landlock {
            exe: PathBuf::from("gauntlet"),
            writable: vec![root.clone(), tmp.clone(), PathBuf::from("/dev/null"), extra],
            abi: 5,
        };
        let prompt = system_prompt(Mode::Manual, &root, &policy);
        assert!(prompt.contains("write only in the working directory, /tmp and $TMPDIR, plus /home/me/.cargo."), "{prompt}");
        assert!(!prompt.contains(&format!("{},", tmp.display())), "temp dir path leaked: {prompt}");
        assert!(prompt.contains("Today is ") && prompt.contains(std::env::consts::ARCH));
        assert!(prompt.contains("unless its full contents are already in this prompt"));
    }

    #[test]
    fn bash_runs_and_times_out() {
        let w = workspace(&[]);
        let (tx, rx) = std::sync::mpsc::channel();
        let tx2 = tx.clone();
        spawn_bash("echo out; echo err >&2; exit 3", &BashPolicy::Unconfined, &w.root, Duration::from_secs(5), |_| {}, move |r| tx.send(r).unwrap()).unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), "exit code 3\nout\nerr");
        spawn_bash("sleep 5", &BashPolicy::Unconfined, &w.root, Duration::from_secs(1), |_| {}, move |r| tx2.send(r).unwrap()).unwrap();
        assert!(rx.recv_timeout(Duration::from_secs(4)).unwrap().starts_with("timed out after 1s"));
    }
}
