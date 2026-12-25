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

use crate::sandbox::{BashPolicy, Hardening};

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
    /// Network, resource limits and environment for sandboxed commands
    /// (`network`, `limits`, `keep_env`).
    pub hardening: Hardening,
    /// Agent changes go to a per-session overlay until `/apply` (`review`).
    pub review: bool,
    /// `sandbox = "podman"`: run bash in a container made from these.
    pub podman: Option<crate::podman::Settings>,
    /// `sandbox = "vm"`: run bash in a micro-VM made from these.
    pub vm: Option<crate::vm::Settings>,
}

/// Devices bash may write to under the sandbox. With the pty devices a
/// command can open terminals (tmux, script); it could also write to (print
/// on) the user's other terminals, but not type into them: the helper's
/// seccomp filter blocks the TIOCSTI and TIOCLINUX ioctls.
const DEVICES: [&str; 3] = ["/dev/null", "/dev/ptmx", "/dev/pts"];

impl AgentSettings {
    /// The bash policy these settings ask for. Writable by default: the
    /// working directory, `/tmp` and `$TMPDIR`, `/dev/null`, and the pty
    /// devices (`/dev/ptmx`, `/dev/pts`) so tmux and other programs that need
    /// a terminal can run.
    pub fn bash_policy(&self) -> BashPolicy {
        self.bash_policy_in(&self.root, &[])
    }

    /// The same policy for another root (a `/wtree` worktree), plus `extra`
    /// writable paths (the repository's `.git`, which worktree commits need).
    pub fn bash_policy_in(&self, root: &Path, extra: &[PathBuf]) -> BashPolicy {
        if !self.sandbox {
            return BashPolicy::Unconfined;
        }
        if let Some(settings) = &self.podman {
            return self.podman_policy(settings, root, extra);
        }
        if let Some(settings) = &self.vm {
            if let Err(why) = crate::vm::available(settings) {
                return BashPolicy::Unavailable(format!("{why}, so bash is disabled"));
            }
            let net = match (&self.hardening.hosts, self.hardening.connect.as_deref()) {
                (Some(hosts), _) => match crate::proxy::start(hosts) {
                    Ok(socket) => crate::vm::Net::Proxy(socket),
                    Err(e) => return BashPolicy::Unavailable(e),
                },
                (None, Some([])) => crate::vm::Net::None,
                _ => crate::vm::Net::All,
            };
            let exe = match std::env::current_exe() {
                Ok(exe) => exe,
                Err(e) => return BashPolicy::Unavailable(format!("can't find gauntlet's executable for the VM: {e}")),
            };
            let spec = crate::vm::Spec { settings: settings.clone(), root: root.to_path_buf(), hide: self.hardening.hide.clone(), net, exe, hosts: self.hardening.hosts.clone().unwrap_or_default() };
            return BashPolicy::Vm(std::sync::Arc::new(crate::vm::Vm::new(spec)));
        }
        let mut writable = vec![root.to_path_buf()];
        writable.extend(extra.iter().cloned());
        for dir in DEVICES.iter().map(PathBuf::from).chain([PathBuf::from("/tmp"), std::env::temp_dir()]) {
            if let Ok(dir) = dir.canonicalize() {
                writable.push(dir);
            }
        }
        writable.extend(self.writable.iter().cloned());
        let mut seen = std::collections::HashSet::new();
        writable.retain(|p| seen.insert(p.clone()));
        let mut hardening = self.hardening.clone();
        // reads = "project": the root (the project, or a /wtree worktree), system
        // dirs and toolchains, then the user's `readable` (writable paths are
        // readable anyway).
        if let Some(extra) = &self.hardening.readable {
            let home = std::env::var_os("HOME").map(PathBuf::from);
            let mut readable = vec![root.to_path_buf()];
            readable.extend(crate::sandbox::default_readable(home.as_deref()));
            readable.extend(extra.iter().cloned());
            let mut seen = std::collections::HashSet::new();
            readable.retain(|p| seen.insert(p.clone()));
            hardening.readable = Some(readable);
        }
        let isolation = match self.isolation(root, &writable) {
            Ok(plan) => plan,
            Err(why) => return BashPolicy::Unavailable(why),
        };
        BashPolicy::landlock(writable, hardening, isolation)
    }

    /// The policy for a module's own directory (`app.spawn { root }`):
    /// the config's, with reads confined to it if asked.
    pub fn bash_policy_at(&self, root: &Path, writable: &[PathBuf], confined: bool) -> BashPolicy {
        let mut settings = self.clone();
        if confined {
            settings.hardening.readable.get_or_insert_with(Vec::new);
        }
        settings.bash_policy_in(root, writable)
    }

    /// `sandbox = "podman"`: a container with the project (and writable dirs)
    /// mounted, `hide` files masked, limits as `--ulimit`/`--memory`.
    fn podman_policy(&self, settings: &crate::podman::Settings, root: &Path, extra: &[PathBuf]) -> BashPolicy {
        if let Err(why) = crate::podman::available() {
            return BashPolicy::Unavailable(format!("{why}, so bash is disabled"));
        }
        let l = &self.hardening.limits;
        let mut limits = Vec::new();
        for (name, value) in [("cpu", l.cpu), ("fsize", l.file_size), ("nproc", l.processes)] {
            if let Some(v) = value {
                limits.push(format!("--ulimit={name}={v}:{v}"));
            }
        }
        if let Some(m) = l.memory {
            limits.push(format!("--memory={m}"));
        }
        let mut mounts: Vec<PathBuf> = extra.to_vec();
        mounts.extend(self.writable.iter().cloned());
        mounts.retain(|m| m.as_path() != root);
        let spec = crate::podman::Spec {
            settings: settings.clone(),
            root: root.to_path_buf(),
            mounts,
            hide: self.hardening.hide.clone(),
            no_network: self.hardening.connect.as_deref() == Some(&[]),
            limits,
        };
        BashPolicy::Podman(std::sync::Arc::new(crate::podman::Container::new(spec)))
    }

    /// `isolate = true`: what stays visible in the emptied home and the
    /// private /tmp (the project, writable dirs except the temp ones, which
    /// become private, toolchains, `readable` extras), what to hide, and the
    /// network: none, or the allowlisting proxy (started here).
    fn isolation(&self, root: &Path, writable: &[PathBuf]) -> Result<Option<crate::isolate::Plan>, String> {
        use crate::isolate::{Net, Plan};
        if !self.hardening.isolate {
            return Ok(None);
        }
        let home = std::env::var_os("HOME").map(PathBuf::from).and_then(|h| h.canonicalize().ok());
        let temp: Vec<PathBuf> = [PathBuf::from("/tmp"), std::env::temp_dir()].iter().filter_map(|p| p.canonicalize().ok()).collect();
        let mut keep = vec![root.to_path_buf()];
        keep.extend(writable.iter().filter(|p| !temp.contains(p) && !DEVICES.iter().any(|d| p.as_path() == Path::new(d))).cloned());
        keep.extend(crate::sandbox::default_readable(home.as_deref()).into_iter().filter(|p| home.as_ref().is_some_and(|h| p.starts_with(h))));
        keep.extend(self.hardening.readable.iter().flatten().cloned());
        let mut seen = std::collections::HashSet::new();
        keep.retain(|p| seen.insert(p.clone()));
        let net = match (&self.hardening.hosts, self.hardening.connect.as_deref()) {
            (Some(hosts), _) => Net::Proxy(crate::proxy::start(hosts)?),
            (None, Some([])) => Net::Empty,
            _ => Net::Shared,
        };
        Ok(Some(Plan { project: root.to_path_buf(), home, keep, hide: self.hardening.hide.clone(), net, overlay: None }))
    }
}

pub const TOOLS: &[&str] = &["read", "write", "edit", "bash", ASK];

/// The multiple-choice question tool (`Prepared::Ask`): the user answers in
/// a dialog. Offered in every mode, but only to the main chat (nobody is
/// there to answer a background agent).
pub const ASK: &str = "ask_user";
const MAX_QUESTIONS: usize = 4;
const MAX_OPTIONS: usize = 4;
const MAX_HEADER: usize = 12;

/// One `ask_user` question.
#[derive(Clone, Debug, PartialEq)]
pub struct Question {
    pub question: String,
    pub header: String,
    /// (label, description)
    pub options: Vec<(String, String)>,
    pub multi: bool,
}

/// Validate `ask_user`'s arguments, with errors the model can act on.
pub fn parse_questions(args: &Value) -> Result<Vec<Question>, String> {
    let list = args.get("questions").and_then(Value::as_array).ok_or("missing `questions` (an array)")?;
    if list.is_empty() || list.len() > MAX_QUESTIONS {
        return Err(format!("ask 1 to {MAX_QUESTIONS} questions, not {}", list.len()));
    }
    let text = |v: &Value, key: &str| v.get(key).and_then(Value::as_str).map(str::trim).unwrap_or("").to_string();
    let mut out = Vec::new();
    for (n, q) in list.iter().enumerate() {
        let question = text(q, "question");
        if question.is_empty() {
            return Err(format!("question {} has no `question` text", n + 1));
        }
        let mut header = text(q, "header");
        if header.is_empty() {
            header = format!("Q{}", n + 1);
        }
        // Too long a tag is a nit, not worth a retry: shorten it.
        if header.chars().count() > MAX_HEADER {
            header = header.chars().take(MAX_HEADER - 1).collect::<String>() + "…";
        }
        let options = q.get("options").and_then(Value::as_array).ok_or(format!("question {} has no `options` array", n + 1))?;
        if options.len() < 2 || options.len() > MAX_OPTIONS {
            return Err(format!("question {} needs 2 to {MAX_OPTIONS} options, not {} (\"Other\" is added for you)", n + 1, options.len()));
        }
        let mut parsed = Vec::new();
        for o in options {
            // Some models send plain strings: accept them.
            let (label, description) = match o.as_str() {
                Some(s) => (s.trim().to_string(), String::new()),
                None => (text(o, "label"), text(o, "description")),
            };
            if label.is_empty() {
                return Err(format!("question {} has an option without a `label`", n + 1));
            }
            parsed.push((label, description));
        }
        let multi = q.get("multi_select").or_else(|| q.get("multiSelect")).and_then(Value::as_bool).unwrap_or(false);
        out.push(Question { question, header, options: parsed, multi });
    }
    Ok(out)
}

/// How a model with `Traits::write_blocks` writes files (added to the system prompt).
const WRITE_BLOCKS: &str = "\nTo create or replace a file, first write its complete contents in your reply as a fenced code block, \
then call write with only `path`: the block becomes the file. write has no content parameter. Like this:\n\
```\nfn main() {}\n```\n\
followed by the call write(path = \"src/main.rs\"). Several files in one reply: one block per write call, in the same order. \
If the file itself contains a line of ```, fence it with ```` instead.";

/// The fenced code blocks of a reply, in order: what is between a line that starts with
/// three or more backticks (anything after them, such as a language, is ignored) and the
/// next line of only backticks, at least as many. A block that is never closed (the
/// reply was cut off) isn't one. Each block ends with a line break unless it is empty.
pub fn code_blocks(reply: &str) -> Vec<String> {
    let fence = |line: &str| {
        let line = line.trim_start_matches(' ');
        let ticks = line.len() - line.trim_start_matches('`').len();
        (ticks >= 3).then(|| (ticks, line[ticks..].trim().is_empty()))
    };
    let (mut blocks, mut open): (Vec<String>, Option<(usize, String)>) = (Vec::new(), None);
    for line in reply.lines() {
        match (&mut open, fence(line)) {
            (Some((ticks, _)), Some((n, true))) if n >= *ticks => blocks.push(open.take().expect("open").1),
            (Some((_, text)), _) => {
                text.push_str(line);
                text.push('\n');
            }
            (None, Some((ticks, _))) => open = Some((ticks, String::new())),
            (None, None) => {}
        }
    }
    blocks
}

/// A `write` call without `content` (and with arguments that parse).
fn bare_write(call: &crate::client::ToolCall) -> bool {
    call.name == "write" && serde_json::from_str::<Value>(&call.arguments).is_ok_and(|args| args.is_object() && args.get("content").is_none())
}

/// A call's `path` argument.
fn path_of(call: &crate::client::ToolCall) -> Option<String> {
    let args: Value = serde_json::from_str(&call.arguments).ok()?;
    Some(args.get("path")?.as_str()?.to_string())
}

/// The arguments to run `calls[index]` with when the model writes files as code blocks
/// (`Traits::write_blocks`): for a `write` without `content`, its arguments with the
/// content taken from `reply`, the text of the same reply. `Ok(None)` for any other call
/// (its own arguments stand). `Err` is the answer for the model when there is no block
/// for it.
///
/// One such `write` takes the reply's last block; several take the blocks in order, one
/// each, and then the numbers have to match.
pub fn write_arguments(calls: &[crate::client::ToolCall], index: usize, reply: &str) -> Result<Option<String>, String> {
    let bare = bare_write;
    let Some(call) = calls.get(index).filter(|c| bare(c)) else { return Ok(None) };
    let writes = calls.iter().filter(|c| bare(c)).count();
    let nth = calls[..index].iter().filter(|c| bare(c)).count();
    let mut blocks = code_blocks(reply);
    let content = match (writes, blocks.len()) {
        (_, 0) => {
            let args: Value = serde_json::from_str(&call.arguments).expect("checked by `bare`");
            let path = args.get("path").and_then(Value::as_str).unwrap_or("the file");
            return Err(format!(
                "nothing was written: your reply had no code block, and write has no content parameter. \
                 Reply again, and this time start with the contents, like this:\n\
                 ```\n(the complete contents of {path})\n```\n\
                 and after that block, in the same reply, call write for {path}."
            ));
        }
        (1, _) => blocks.pop().expect("not empty"),
        (w, b) if w == b => blocks.swap_remove(nth),
        (w, b) => {
            return Err(format!(
                "your reply has {w} write calls but {b} code blocks, so it isn't clear which block is which file. \
                 Write one code block per write call, in the same order, or one file per reply."
            ))
        }
    };
    let mut args: Value = serde_json::from_str(&call.arguments).expect("checked by `bare`");
    args["content"] = content.into();
    Ok(Some(args.to_string()))
}

/// OpenAI tool schemas for the built-ins available in `mode`. With `blocks`
/// (`Traits::write_blocks`), `write` takes its content from a code block in the reply
/// (see `write_arguments`), so only `path` is required.
pub fn schemas(mode: Mode, blocks: bool) -> Vec<Value> {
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
    tools.push(function(
        ASK,
        "Ask the user 1-4 multiple-choice questions and wait for the answers. Use it when a decision is genuinely \
         the user's (which of several approaches, scope, preferences) instead of asking in prose; don't use it for \
         things you can find out yourself, and never to ask whether a plan is OK. Each question has 2-4 options; \
         the user can always pick \"Other\" and type an answer, so don't add one. Put a recommended option first \
         and end its label with \"(Recommended)\".",
        json!({
            "type": "object",
            "properties": {
                "questions": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": MAX_QUESTIONS,
                    "items": {
                        "type": "object",
                        "properties": {
                            "question": { "type": "string", "description": "The full question, ending with a question mark" },
                            "header": { "type": "string", "description": "A very short tag for it (at most 12 characters), e.g. \"Library\"" },
                            "options": {
                                "type": "array",
                                "minItems": 2,
                                "maxItems": MAX_OPTIONS,
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "label": { "type": "string", "description": "1-5 words" },
                                        "description": { "type": "string", "description": "What choosing it means" }
                                    },
                                    "required": ["label"]
                                }
                            },
                            "multi_select": { "type": "boolean", "description": "Let the user pick several options" }
                        },
                        "required": ["question", "header", "options"]
                    }
                }
            },
            "required": ["questions"]
        }),
    ));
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
    if blocks {
        tools.push(function(
            "write",
            "Create a file, or replace a whole file (read it first), from the fenced code block you wrote just before this call: \
             the block's contents become the file. It takes only `path`. Prefer edit for changes to existing files.",
            json!({
                "type": "object",
                // No `content`: a model that sees the parameter fills it in.
                "properties": { "path": { "type": "string" } },
                "required": ["path"]
            }),
        ));
    } else {
        tools.push(function(
            "write",
            "Create a file, or replace a whole file (read it first). Prefer edit for changes to existing files.",
            json!({
                "type": "object",
                "properties": { "path": { "type": "string" }, "content": { "type": "string" } },
                "required": ["path", "content"]
            }),
        ));
    }
    tools.push(function(
        "bash",
        &bash_description(),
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

/// ripgrep is on PATH (checked once). Then agents are told to search with
/// it: left alone, models reach for grep -r and find, which are slower and
/// wade through .gitignored build output.
pub fn has_rg() -> bool {
    static RG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *RG.get_or_init(|| std::env::var_os("PATH").is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join("rg").is_file())))
}

fn bash_description() -> String {
    let mut d = "Run a shell command in the working directory in a fresh bash (no state carries over; nothing interactive). Returns exit code and combined stdout/stderr.".to_string();
    if has_rg() {
        d.push_str(" Search with rg (ripgrep), not grep or find.");
    }
    d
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
/// `blocks`: the model writes files as code blocks (see `schemas`).
pub fn system_prompt(mode: Mode, root: &Path, bash: &BashPolicy, ask: bool, blocks: bool) -> String {
    let mut prompt = format!(
        "You are a coding agent in the terminal app gauntlet, working in {} (the working directory; file tools can't reach outside it). {}\n\
         Tools: read (files with line numbers, or directory listings), edit (exact snippet replacement), \
         write (create or replace a file), bash (one-off shell commands in the working directory){}.\n\
         Paths are relative to the working directory. Read a file before editing or overwriting it, unless its full \
         contents are already in this prompt; prefer small edits, check your work (build, tests) when it makes sense, \
         and keep replies short.",
        root.display(),
        environment(),
        if ask {
            ", ask_user (multiple-choice questions; when the user has to choose between options, call it instead of asking in prose)"
        } else {
            ""
        }
    );
    if mode != Mode::Plan && blocks {
        prompt.push_str(WRITE_BLOCKS);
    }
    if let BashPolicy::Remote(r) = bash {
        prompt.push_str(&format!(
            "\nThe working directory is on the remote host {} and you work there over ssh: the file tools and bash both run on that host, \
             not on the user's machine (the OS named above is the user's machine; check the remote one with `uname -a` if it matters). \
             Each call is a new ssh command, so they are a little slower; commands there are not sandboxed, so be careful.",
            r.host
        ));
    }
    if mode != Mode::Plan && has_rg() && !matches!(bash, BashPolicy::Remote(_)) {
        prompt.push_str(
            "\nSearch with rg (ripgrep), not grep or find: `rg -n 'pattern'`, `rg -n -t rust 'fn name' src/`, \
             `rg --files | rg 'name'` to find files, `rg -l 'pattern'` for just the file names. \
             It skips .gitignored files (build output, dependencies) and is much faster; add `--hidden` or `-uu` only when you need those.",
        );
    }
    if let BashPolicy::Landlock { writable, hardening, isolation, .. } = bash {
        prompt.push_str(&format!(
            "\nbash runs in a Landlock sandbox: it can read anything but write only in {}. \
             \"Permission denied\" when writing elsewhere is the sandbox; work within those directories.",
            writable_summary(root, writable)
        ));
        if let Some(plan) = isolation {
            prompt.push_str(
                " Each command runs isolated: your home directory is empty apart from the project and toolchains, \
                 /tmp is private and starts empty for every command (keep files you need later in the project), \
                 other processes aren't visible, and secret files like .env read as empty (the file tools refuse them).",
            );
            match &plan.net {
                crate::isolate::Net::Proxy(_) => prompt.push_str(&format!(
                    " Network access goes through a proxy that only allows {} (HTTPS_PROXY is set, so curl, git, cargo, npm and pip use it); \
                     other hosts get 403 and other protocols (ssh, raw TCP, DNS) don't work.",
                    hardening.hosts.as_deref().unwrap_or_default().join(", ")
                )),
                crate::isolate::Net::Empty => prompt.push_str(" There is no network at all."),
                crate::isolate::Net::Shared => {}
            }
        }
        if hardening.readable.is_some() {
            prompt.push_str(
                " It can only read the working directory, the writable paths, system directories and toolchains; \
                 \"Permission denied\" when reading elsewhere (e.g. the home directory) is the sandbox too, so don't retry.",
            );
        }
        match hardening.connect.as_deref() {
            None => {}
            Some([]) => prompt.push_str(" It has no network access (no TCP connections); don't retry commands that need it."),
            Some(ports) => {
                let ports: Vec<String> = ports.iter().map(u16::to_string).collect();
                prompt.push_str(&format!(
                    " Outgoing TCP connections are only allowed to ports {} (on any host, localhost included); others fail, so don't retry them.",
                    ports.join(", ")
                ));
            }
        }
    }
    if let BashPolicy::Vm(v) = bash {
        prompt.push_str(&format!(
            "\nbash runs in a micro-VM with its own kernel: only the working directory is shared with your machine (plus its \
             read-only Nix store, so the usual tools are there); /tmp and the rest are the VM's own. Files like .env read as empty there.{}",
            match &v.spec.net {
                crate::vm::Net::None => " There is no network.".to_string(),
                crate::vm::Net::All => String::new(),
                crate::vm::Net::Proxy(_) => format!(
                    " Network access goes only through a proxy that allows {} (HTTPS_PROXY is set); everything else is blocked.",
                    v.spec.hosts.join(", ")
                ),
            }
        ));
    }
    if let BashPolicy::Podman(c) = bash {
        prompt.push_str(&format!(
            "\nbash runs in a Podman container ({}): only the working directory{} is shared with your machine; \
             everything else is the container's own (it lasts until gauntlet exits), so tools you need may have to be \
             installed with the image's package manager. Files like .env read as empty there.{}",
            c.spec.settings.image,
            if c.spec.mounts.is_empty() { "" } else { " and the writable dirs" },
            if c.spec.no_network { " There is no network." } else { "" }
        ));
    }
    match mode {
        Mode::Plan => prompt.push_str(
            if ask {
                "\n\nPLAN MODE: you must not change anything; only `read` and `ask_user` are available. Investigate as needed, \
                 ask about choices that are the user's to make, then reply with a concise, numbered plan. The user will switch modes to let you carry it out."
            } else {
                "\n\nPLAN MODE: you must not change anything; only `read` is available. Investigate as needed, \
                 then reply with a concise, numbered plan. The user will switch modes to let you carry it out."
            },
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
        .filter(|p| p.as_path() != root && !DEVICES.iter().any(|d| Path::new(d).canonicalize().is_ok_and(|d| d == **p)) && !temp.contains(p))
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
    /// A `write` whose content came from a code block (`write_arguments`): its result
    /// reminds the model how the next file is written.
    pub from_block: bool,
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
    /// `ask_user`: questions for the user to answer in a dialog.
    Ask(Vec<Question>),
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
    /// The review workspace (`gauntlet.agent.review`): the file tools read
    /// and write through this session's overlay instead of the project.
    pub overlay: Option<crate::overlay::Overlay>,
    seen: HashMap<PathBuf, u64>,
    undo: Vec<(PathBuf, String, Option<Vec<u8>>)>,
    /// The path of a `write` that came without its code block (`prepare_call`): the
    /// model was asked to send the contents, and `adopt_block` takes them from the
    /// very next reply.
    awaiting: Option<String>,
}

fn hash(bytes: &[u8]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}

impl Workspace {
    pub fn new(root: PathBuf, bash: BashPolicy) -> Self {
        Workspace { root, bash, overlay: None, seen: HashMap::new(), undo: Vec::new(), awaiting: None }
    }

    /// Resolve a model-supplied path inside the root (symlinks included).
    fn resolve(&self, path: &str) -> Result<PathBuf, String> {
        if path.trim().is_empty() {
            return Err("empty path".into());
        }
        if self.remote().is_some() {
            // No canonicalizing over ssh: `..` can't leave the root, symlinks there aren't checked.
            return crate::remote::normalize(&self.root, path).ok_or_else(|| format!("{path} is outside the working directory {}", self.root.display()));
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
        // Files the isolated sandbox hides (gauntlet.agent.hide): the file tools
        // mustn't be a way around it.
        if self.bash.hides(&real) {
            return Err(format!("{path} is hidden from the agent (gauntlet.agent.hide)"));
        }
        Ok(real)
    }

    /// The ssh host and directory this workspace is on (`/dir host:/path`).
    pub fn remote(&self) -> Option<&crate::remote::Remote> {
        match &self.bash {
            BashPolicy::Remote(r) => Some(r),
            _ => None,
        }
    }

    fn shown(&self, path: &Path) -> String {
        path.strip_prefix(&self.root).map_or_else(|_| path.display().to_string(), |p| p.display().to_string())
    }

    /// `prepare` for `calls[index]` of a reply. With `reply` (the reply's text, given when
    /// the model writes files as code blocks: `Traits::write_blocks`), a `write` without
    /// `content` gets it from its code block there (`write_arguments`), or an error for
    /// the model when there is none.
    pub fn prepare_call(&mut self, calls: &[crate::client::ToolCall], index: usize, reply: Option<&str>, mode: Mode) -> Option<Prepared> {
        let call = &calls[index];
        let reply = reply.filter(|_| mode != Mode::Plan);
        // The call came first, without a block (small models insist on it): ask for the
        // contents; `adopt_block` makes the next reply's block this write.
        if let Some(path) = reply.filter(|r| bare_write(call) && code_blocks(r).is_empty()).and_then(|_| path_of(call)) {
            let summary = format!("write {path} (waiting for its contents)");
            if calls.iter().position(bare_write) != Some(index) {
                return Some(Prepared::error(summary, "one file at a time: this write wasn't started. Call write for it again after the first file is written."));
            }
            let result = format!("ready for {path}; nothing is written yet: its contents come next.");
            self.awaiting = Some(path);
            return Some(Prepared::Done { summary, result, ok: true });
        }
        let filled = match reply {
            Some(reply) => match write_arguments(calls, index, reply) {
                Ok(filled) => filled,
                Err(e) => {
                    let path = serde_json::from_str::<Value>(&call.arguments).ok();
                    let path = path.as_ref().and_then(|a| a.get("path")).and_then(Value::as_str).unwrap_or("");
                    return Some(Prepared::error(format!("write {path}"), e));
                }
            },
            None => None,
        };
        let mut prepared = self.prepare(&call.name, filled.as_deref().unwrap_or(&call.arguments), mode);
        if let (Some(_), Some(Prepared::Change(change))) = (&filled, &mut prepared) {
            change.from_block = true;
        }
        prepared
    }

    /// What to tell the model, as a user message after the tool results, when a `write`
    /// is waiting for its contents (`prepare_call`). A tool result alone doesn't move a
    /// small model: it repeats the call.
    pub fn awaiting_note(&self) -> Option<String> {
        self.awaiting.as_ref().map(|path| {
            format!(
                "Now send the complete contents of {path}. Reply with one fenced code block and nothing else, like this:\n\
                 ```\n(the contents of {path})\n```\n\
                 Do not call a tool in this reply; the block is saved as {path}."
            )
        })
    }

    /// A reply has arrived. If the reply before it called `write` without a code block
    /// and was asked for the contents (`prepare_call`), and this one is a code block
    /// without tool calls, it gets the `write` call it stands for, so that the usual
    /// path (approval, diff, result, next turn) takes over. Only the very next reply
    /// counts: after anything else the request is forgotten.
    pub fn adopt_block(&mut self, outcome: &mut crate::client::Outcome) {
        let Some(path) = self.awaiting.take() else { return };
        if !outcome.tool_calls.is_empty() || outcome.finish == "length" || code_blocks(&outcome.content).is_empty() {
            return;
        }
        // Unique within the conversation, also after a restart.
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        outcome.tool_calls.push(crate::client::ToolCall {
            id: format!("write_block_{stamp:x}"),
            name: "write".into(),
            arguments: json!({ "path": path }).to_string(),
            result: None,
        });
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
        if mode == Mode::Plan && name != "read" && name != ASK {
            return Some(Prepared::error(format!("{name} {path}"), "plan mode is read-only; only `read` and `ask_user` are available. Reply with your plan."));
        }
        Some(match name {
            "read" => self.read(path, &args),
            ASK => match parse_questions(&args) {
                Ok(questions) => Prepared::Ask(questions),
                Err(e) => Prepared::error(format!("{ASK} (bad arguments)"), e),
            },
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
        if self.fs_is_dir(&real) {
            let mut entries: Vec<String> = match self.fs_list(&real) {
                Ok(list) => list.into_iter().map(|(name, dir)| if dir { format!("{name}/") } else { name }).collect(),
                Err(e) => return Prepared::error(summary, e.to_string()),
            };
            entries.sort();
            let total = entries.len();
            entries.truncate(500);
            let summary = format!("list {} ({total} entries)", self.shown(&real));
            return Prepared::Done { summary, result: entries.join("\n"), ok: true };
        }
        let bytes = match self.fs_read(&real) {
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
        if self.fs_is_dir(&real) {
            return Prepared::error(summary, "that's a directory");
        }
        let old = match self.fs_read(&real) {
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
                Prepared::Change(Change { tool, shown: self.shown(&real), path: real, old, new, diff, from_block: false })
            }
        }
    }

    /// Write an approved change (keeping the old content for `/undo`).
    pub fn apply(&mut self, change: &Change) -> Result<String, String> {
        let before = self.fs_read(&change.path).ok();
        self.fs_write(&change.path, change.new.as_bytes()).map_err(|e| format!("{}: {e}", change.shown))?;
        self.seen.insert(change.path.clone(), hash(change.new.as_bytes()));
        self.undo.push((change.path.clone(), change.shown.clone(), before));
        let lines = change.new.lines().count();
        // Small models fall back to a bare call for the next file; say it each time.
        let next = if change.from_block { " (from your code block; for another file, again write a code block and then call write)" } else { "" };
        Ok(match (change.tool, &change.old) {
            ("write", None) => format!("created {} ({lines} lines){next}", change.shown),
            ("write", Some(_)) => format!("wrote {} ({lines} lines, {}){next}", change.shown, change.stat()),
            _ => format!("edited {} ({})\n{}", change.shown, change.stat(), snippet(&change.diff, &change.new)),
        })
    }

    /// Count `path` as read at its current content (the model got it some
    /// other way, e.g. the project memory in the system prompt), so it can
    /// be edited without a `read` first. Paths outside the root are ignored.
    pub fn mark_read(&mut self, path: &Path) {
        if self.remote().is_some() {
            return;
        }
        if let (Ok(real), Ok(bytes)) = (path.canonicalize(), self.fs_read(path)) {
            if real.starts_with(&self.root) {
                self.seen.insert(real, hash(&bytes));
            }
        }
    }

    fn fs_read(&self, path: &Path) -> std::io::Result<Vec<u8>> {
        if let Some(r) = self.remote() {
            return r.read(path);
        }
        match &self.overlay {
            Some(o) => o.read(path),
            None => std::fs::read(path),
        }
    }

    fn fs_write(&self, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
        if let Some(r) = self.remote() {
            return r.write(path, bytes);
        }
        match &self.overlay {
            Some(o) => o.write(path, bytes),
            None => {
                if let Some(dir) = path.parent() {
                    std::fs::create_dir_all(dir)?;
                }
                std::fs::write(path, bytes)
            }
        }
    }

    /// Undo a file the agent created: gone from the project, or from the overlay.
    fn fs_remove(&self, path: &Path) -> std::io::Result<()> {
        if let Some(r) = self.remote() {
            return r.remove(path);
        }
        match &self.overlay {
            Some(o) => o.forget(path),
            None => std::fs::remove_file(path),
        }
    }

    fn fs_is_dir(&self, path: &Path) -> bool {
        if let Some(r) = self.remote() {
            return r.is_dir(path);
        }
        self.overlay.as_ref().map_or_else(|| path.is_dir(), |o| o.is_dir(path))
    }

    fn fs_list(&self, dir: &Path) -> std::io::Result<Vec<(String, bool)>> {
        if let Some(r) = self.remote() {
            return r.list(dir);
        }
        match &self.overlay {
            Some(o) => o.list(dir),
            None => Ok(std::fs::read_dir(dir)?.filter_map(Result::ok).map(|e| (e.file_name().to_string_lossy().into_owned(), e.path().is_dir())).collect()),
        }
    }

    /// Use a session's overlay (or none): the file tools go through it, and
    /// so does isolated bash (it mounts the same upper dir).
    pub fn set_overlay(&mut self, overlay: Option<crate::overlay::Overlay>) {
        // The review overlay is a local mount; a remote directory has none.
        let overlay = overlay.filter(|_| self.remote().is_none());
        if let BashPolicy::Landlock { isolation: Some(plan), .. } = &mut self.bash {
            plan.overlay = overlay.as_ref().map(|o| (o.upper.clone(), o.work.clone()));
            if let Some(base) = overlay.as_ref().and_then(|o| o.upper.parent()) {
                if !plan.keep.iter().any(|k| k == base) {
                    plan.keep.push(base.to_path_buf());
                }
            }
        }
        self.overlay = overlay;
    }

    /// Revert the last applied change; a description of what happened.
    pub fn undo(&mut self) -> Option<String> {
        let (path, shown, before) = self.undo.pop()?;
        self.seen.remove(&path);
        Some(match before {
            Some(bytes) => match self.fs_write(&path, &bytes) {
                Ok(()) => format!("restored {shown}"),
                Err(e) => format!("couldn't restore {shown}: {e}"),
            },
            None => match self.fs_remove(&path) {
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
    /// The local process group (none for a command in the VM).
    pgid: Option<u32>,
    killed: Arc<AtomicBool>,
    /// For a container: the command that kills it where it really runs.
    kill_inside: Option<Vec<String>>,
    /// For the VM: asks its agent to kill the command.
    stop: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl BashHandle {
    pub fn kill(&self) {
        self.killed.store(true, Ordering::SeqCst);
        if let Some(stop) = &self.stop {
            stop();
        }
        kill_inside(self.kill_inside.as_deref());
        if let Some(pgid) = self.pgid {
            let _ = Command::new("kill").args(["-KILL", "--", &format!("-{pgid}")]).stderr(Stdio::null()).status();
        }
    }
}

/// Long output, cut in the middle (the model needs the start and the end).
fn trimmed(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() > 2 * BASH_KEEP_LINES {
        format!(
            "{}\n… {} lines cut …\n{}",
            lines[..BASH_KEEP_LINES].join("\n"),
            lines.len() - 2 * BASH_KEEP_LINES,
            lines[lines.len() - BASH_KEEP_LINES..].join("\n")
        )
    } else {
        text.trim_end().to_string()
    }
}

/// A command in the micro-VM: sent to its agent (booting the VM first if
/// needed, which shows in the output), with output streamed back. Kill and
/// timeout ask the agent to kill it.
fn spawn_vm_bash(
    command: &str,
    vm: Arc<crate::vm::Vm>,
    cwd: &Path,
    timeout: Duration,
    mut on_output: impl FnMut(String) + Send + 'static,
    on_done: impl FnOnce(String) + Send + 'static,
) -> Result<BashHandle, String> {
    let killed = Arc::new(AtomicBool::new(false));
    let current: Arc<std::sync::Mutex<Option<u64>>> = Arc::default();
    let stop: Arc<dyn Fn() + Send + Sync> = {
        let (vm, current) = (vm.clone(), current.clone());
        Arc::new(move || {
            if let Some(id) = *current.lock().unwrap() {
                vm.kill(id);
            }
        })
    };
    let handle = BashHandle { pgid: None, killed: killed.clone(), kill_inside: None, stop: Some(stop.clone()) };
    let (script, cwd) = (format!("exec 2>&1\n{command}"), cwd.to_path_buf());
    std::thread::spawn(move || {
        let env = crate::vm::command_env(&vm.spec);
        let (id, rx) = match vm.run(&script, &cwd, &env, &mut |s| on_output(s)) {
            Ok(x) => x,
            Err(e) => return on_done(format!("can't run it in the VM: {e}")),
        };
        *current.lock().unwrap() = Some(id);
        if killed.load(Ordering::SeqCst) {
            stop();
        }
        let started = Instant::now();
        let (mut output, mut code, mut timed_out) = (String::new(), None, false);
        loop {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(crate::vm::Msg::Out(s)) => {
                    output.push_str(&s);
                    on_output(s);
                }
                Ok(crate::vm::Msg::Exit(c)) => {
                    code = Some(c);
                    break;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if !timed_out && started.elapsed() >= timeout {
                        timed_out = true;
                        stop();
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        let head = if timed_out {
            format!("timed out after {}s (killed)", timeout.as_secs())
        } else if killed.load(Ordering::SeqCst) {
            "cancelled by the user (killed)".to_string()
        } else {
            code.map_or("the VM stopped".to_string(), |c| format!("exit code {c}"))
        };
        let body = trimmed(&output);
        on_done(if body.is_empty() { format!("{head}\n(no output)") } else { format!("{head}\n{body}") });
    });
    Ok(handle)
}

/// Run a container's kill command (see `BashPolicy::spawn_parts`), if any.
fn kill_inside(argv: Option<&[String]>) {
    if let Some([program, args @ ..]) = argv {
        let _ = Command::new(program).args(args).stdout(Stdio::null()).stderr(Stdio::null()).status();
    }
}

/// `command` with environment variables set first, so they reach it whatever
/// the sandbox (names are checked when they're parsed).
pub fn with_env(command: &str, env: &[(String, String)]) -> String {
    let exports: String = env.iter().map(|(k, v)| format!("export {k}='{}'\n", v.replace('\'', "'\\''"))).collect();
    exports + command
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
    on_output: impl FnMut(String) + Send + 'static,
    on_done: impl FnOnce(String) + Send + 'static,
) -> Result<BashHandle, String> {
    if let BashPolicy::Vm(vm) = policy {
        return spawn_vm_bash(command, vm.clone(), cwd, timeout, on_output, on_done);
    }
    if let BashPolicy::Podman(container) = policy {
        return spawn_podman_bash(command, policy, container.clone(), cwd, timeout, on_output, on_done);
    }
    // A remote root isn't a local directory: ssh itself starts anywhere.
    let cwd = if matches!(policy, BashPolicy::Remote(_)) { Path::new("/") } else { cwd };
    // Merge stderr into stdout so the output stays in order.
    let (command, inside) = policy.spawn_parts(&format!("exec 2>&1\n{command}"))?;
    // A failure to start has already gone to on_done; nothing to kill then.
    Ok(run_parts(command, inside, cwd, timeout, on_output, on_done)
        .unwrap_or_else(|| BashHandle { pgid: None, killed: Arc::default(), kill_inside: None, stop: None }))
}

/// A command in the podman container. Starting the container (the first
/// command, which may pull the image: minutes for a big one) happens on the
/// command's own thread, so the TUI keeps running; the handle kills the
/// command once it has started, or right as it starts.
fn spawn_podman_bash(
    command: &str,
    policy: &BashPolicy,
    container: Arc<crate::podman::Container>,
    cwd: &Path,
    timeout: Duration,
    mut on_output: impl FnMut(String) + Send + 'static,
    on_done: impl FnOnce(String) + Send + 'static,
) -> Result<BashHandle, String> {
    let killed = Arc::new(AtomicBool::new(false));
    let inner: Arc<std::sync::Mutex<Option<BashHandle>>> = Arc::default();
    let stop: Arc<dyn Fn() + Send + Sync> = {
        let inner = inner.clone();
        Arc::new(move || {
            if let Some(h) = &*inner.lock().unwrap() {
                h.kill();
            }
        })
    };
    let handle = BashHandle { pgid: None, killed: killed.clone(), kill_inside: None, stop: Some(stop) };
    let (policy, script, cwd) = (policy.clone(), format!("exec 2>&1\n{command}"), cwd.to_path_buf());
    std::thread::spawn(move || {
        if !container.is_started() {
            on_output(format!("(starting the podman container; the first time pulls {}, which can take a while)\n", container.image()));
        }
        let (command, inside) = match policy.spawn_parts(&script) {
            Ok(parts) => parts,
            Err(e) => return on_done(format!("error: {e}")),
        };
        if killed.load(Ordering::SeqCst) {
            return on_done("cancelled by the user (killed)\n(no output)".to_string());
        }
        if let Some(h) = run_parts(command, inside, &cwd, timeout, on_output, on_done) {
            *inner.lock().unwrap() = Some(h);
            // A kill that came in while it was starting.
            if killed.load(Ordering::SeqCst) {
                if let Some(h) = &*inner.lock().unwrap() {
                    h.kill();
                }
            }
        }
    });
    Ok(handle)
}

/// Start `command` (from `BashPolicy::spawn_parts`) and stream it on a new
/// thread; a failure to start goes to `on_done` (and gives no handle).
fn run_parts(
    mut command: Command,
    inside: Option<Vec<String>>,
    cwd: &Path,
    timeout: Duration,
    mut on_output: impl FnMut(String) + Send + 'static,
    on_done: impl FnOnce(String) + Send + 'static,
) -> Option<BashHandle> {
    // One pipe for stdout and stderr, so messages from the wrappers (the
    // sandbox helper, podman) land in the output too, not on the terminal.
    let pipe = std::io::pipe().and_then(|(r, w)| Ok((r, w.try_clone()?, w)));
    let (mut stdout, writer_err, writer) = match pipe {
        Ok(p) => p,
        Err(e) => {
            on_done(format!("error: can't create a pipe: {e}"));
            return None;
        }
    };
    let child = command
        .current_dir(cwd)
        .env("PAGER", "cat")
        .env("GIT_PAGER", "cat")
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(writer)
        .stderr(writer_err)
        .process_group(0)
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            on_done(format!("error: can't start bash: {e}"));
            return None;
        }
    };
    // Our copies of the write end must go, or reading would never see EOF.
    drop(command);
    let pgid = child.id();
    let killed = Arc::new(AtomicBool::new(false));
    let handle = BashHandle { pgid: Some(pgid), killed: killed.clone(), kill_inside: inside.clone(), stop: None };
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
                        kill_inside(inside.as_deref());
                        let _ = Command::new("kill").args(["-KILL", "--", &format!("-{pgid}")]).stderr(Stdio::null()).status();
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
        let body = trimmed(&text);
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
    Some(handle)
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
            _ => panic!("expected Change"),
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
    fn file_tools_refuse_files_the_isolated_sandbox_hides() {
        let mut w = workspace(&[(".env", "API_KEY=secret"), (".env.example", "API_KEY="), ("app/.env.local", "x")]);
        let plan = crate::isolate::Plan { project: w.root.clone(), hide: vec![".env".into(), ".env.*".into()], ..Default::default() };
        w.bash = BashPolicy::Landlock { exe: "g".into(), writable: vec![], abi: 7, hardening: Hardening::default(), isolation: Some(plan) };
        for path in [".env", "app/.env.local"] {
            let (result, _) = done(run(&mut w, "read", json!({ "path": path }), Mode::Manual));
            assert!(result.contains("hidden from the agent"), "{path}: {result}");
            let (result, _) = done(run(&mut w, "write", json!({ "path": path, "content": "x" }), Mode::Auto));
            assert!(result.contains("hidden from the agent"), "{path}: {result}");
        }
        let (result, _) = done(run(&mut w, "read", json!({ "path": ".env.example" }), Mode::Manual));
        assert!(result.contains("API_KEY="), "{result}");
        // Without isolation nothing is hidden.
        w.bash = BashPolicy::Unconfined;
        let (result, _) = done(run(&mut w, "read", json!({ "path": ".env" }), Mode::Manual));
        assert!(result.contains("API_KEY=secret"), "{result}");
    }

    #[test]
    fn isolation_plan_keeps_the_project_and_toolchains_not_temp_dirs() {
        let root = std::env::temp_dir().canonicalize().unwrap().join("gauntlet-plan-root");
        std::fs::create_dir_all(&root).unwrap();
        let mut hardening = Hardening { isolate: true, connect: Some(vec![]), ..Hardening::default() };
        let settings = |hardening: Hardening| AgentSettings { root: root.clone(), mode: Mode::Auto, allow: Vec::new(), sandbox: true, writable: Vec::new(), hardening, review: false, podman: None, vm: None };
        let plan = settings(hardening.clone()).isolation(&root, &[root.clone(), PathBuf::from("/tmp").canonicalize().unwrap()]).unwrap().unwrap();
        assert_eq!(plan.project, root);
        assert!(plan.keep.contains(&root));
        assert!(!plan.keep.iter().any(|p| p == Path::new("/tmp") || *p == std::env::temp_dir().canonicalize().unwrap()), "{:?}", plan.keep);
        assert_eq!(plan.hide, [".env", ".env.*"]);
        assert_eq!(plan.net, crate::isolate::Net::Empty, "network = none: an empty network namespace");
        hardening.connect = None;
        assert_eq!(settings(hardening.clone()).isolation(&root, &[]).unwrap().unwrap().net, crate::isolate::Net::Shared);
        hardening.hosts = Some(vec!["crates.io".into()]);
        assert!(matches!(settings(hardening.clone()).isolation(&root, &[]).unwrap().unwrap().net, crate::isolate::Net::Proxy(_)));
        hardening.isolate = false;
        assert!(settings(hardening).isolation(&root, &[]).unwrap().is_none());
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
    fn code_blocks_are_found_in_a_reply() {
        let reply = "Here it is:\n\n```rust\nfn main() {}\n```\n\nAnd a note with `ticks` and ``` in a line.\n\n````md\n# Doc\n```sh\nls\n```\n````\ntail";
        assert_eq!(code_blocks(reply), ["fn main() {}\n", "# Doc\n```sh\nls\n```\n"]);
        // An info string doesn't close a block, an empty block is empty, and a block that
        // never closes (a reply cut off) isn't one.
        assert_eq!(code_blocks("```\na\n```rust\nb\n```\n```\n```\n```\nloop loop"), ["a\n```rust\nb\n", ""]);
        assert!(code_blocks("no blocks, just ``inline`` text").is_empty());
    }

    #[test]
    fn write_takes_its_content_from_the_replys_code_block() {
        let call = |name: &str, args: Value| crate::client::ToolCall { name: name.into(), arguments: args.to_string(), ..Default::default() };
        let filled = |calls: &[crate::client::ToolCall], i: usize, reply: &str| {
            write_arguments(calls, i, reply).map(|a| a.map(|a| serde_json::from_str::<Value>(&a).unwrap()))
        };
        let two = "```\nls\n```\nNow the file:\n```toml\n[package]\n```";
        // One write: the last block. Other calls, and a write with content, are left alone.
        let calls = [call("read", json!({ "path": "a" })), call("write", json!({ "path": "Cargo.toml" })), call("write", json!({ "path": "b", "content": "x" }))];
        assert_eq!(filled(&calls, 0, two), Ok(None));
        assert_eq!(filled(&calls, 1, two), Ok(Some(json!({ "path": "Cargo.toml", "content": "[package]\n" }))));
        assert_eq!(filled(&calls, 2, two), Ok(None));
        // Several: in order, one block each.
        let calls = [call("write", json!({ "path": "a" })), call("bash", json!({ "command": "ls" })), call("write", json!({ "path": "b" }))];
        assert_eq!(filled(&calls, 0, two).unwrap().unwrap()["content"], "ls\n");
        assert_eq!(filled(&calls, 2, two).unwrap().unwrap()["content"], "[package]\n");
        assert!(filled(&calls, 0, "```\nonly one\n```").unwrap_err().contains("2 write calls but 1 code blocks"));
        assert!(filled(&calls, 0, "no block").unwrap_err().contains("(the complete contents of a)"));
        // Arguments that aren't JSON are left for `prepare` to report.
        let broken = [crate::client::ToolCall { name: "write".into(), arguments: "{\"path\":".into(), ..Default::default() }];
        assert_eq!(filled(&broken, 0, two), Ok(None));

        // Through the workspace: the block becomes the file's content; without a reply
        // (a model that sends `content`) a bare write is refused as before.
        let mut w = workspace(&[]);
        let calls = [call("write", json!({ "path": "Cargo.toml" }))];
        let c = change(w.prepare_call(&calls, 0, Some(two), Mode::Auto).unwrap());
        assert_eq!((c.shown.as_str(), c.new.as_str()), ("Cargo.toml", "[package]\n"));
        assert!(w.apply(&c).unwrap().starts_with("created Cargo.toml (1 lines) (from your code block;"));
        // The call alone, without a block: the model is asked for the contents, and the
        // next reply, if it is a code block and nothing else, becomes that write.
        let mut w = workspace(&[]);
        let calls = [call("write", json!({ "path": "src/a.rs" })), call("write", json!({ "path": "src/b.rs" }))];
        let (result, ok) = done(w.prepare_call(&calls, 0, Some("Writing it."), Mode::Auto).unwrap());
        assert!(ok && result.starts_with("ready for src/a.rs; nothing is written yet"), "{result}");
        assert!(w.awaiting_note().unwrap().starts_with("Now send the complete contents of src/a.rs."));
        assert!(done(w.prepare_call(&calls, 1, Some("Writing it."), Mode::Auto).unwrap()).0.contains("one file at a time"));
        let reply = |content: &str, finish: &str| crate::client::Outcome { content: content.into(), finish: finish.into(), ..Default::default() };
        let mut next = reply("```rust\nfn a() {}\n```", "stop");
        w.adopt_block(&mut next);
        assert_eq!(next.tool_calls.len(), 1);
        assert_eq!((next.tool_calls[0].name.as_str(), next.tool_calls[0].arguments.as_str()), ("write", r#"{"path":"src/a.rs"}"#));
        let c = change(w.prepare_call(&next.tool_calls, 0, Some(&next.content), Mode::Auto).unwrap());
        assert_eq!((c.shown.as_str(), c.new.as_str()), ("src/a.rs", "fn a() {}\n"));
        assert_eq!(w.awaiting_note(), None);
        // Only the very next reply counts, and only a block without calls.
        let mut later = reply("```\nx\n```", "stop");
        w.adopt_block(&mut later);
        assert!(later.tool_calls.is_empty());
        for (content, finish) in [("no block here", "stop"), ("```\ncut off", "length")] {
            done(w.prepare_call(&calls, 0, Some(""), Mode::Auto).unwrap());
            let mut other = reply(content, finish);
            w.adopt_block(&mut other);
            assert!(other.tool_calls.is_empty(), "{content}");
        }
        let mut w = workspace(&[]);
        let calls = [call("write", json!({ "path": "Cargo.toml" }))];
        assert_eq!(done(w.prepare_call(&calls, 0, None, Mode::Auto).unwrap()), ("error: missing `content`".to_string(), false));
        // Plan mode stays read-only, whatever the reply holds.
        assert!(done(w.prepare_call(&calls, 0, Some(two), Mode::Plan).unwrap()).0.contains("plan mode is read-only"));
    }

    #[test]
    fn models_that_write_code_blocks_get_a_write_without_content() {
        let write = |blocks| schemas(Mode::Auto, blocks).into_iter().find(|s| s["function"]["name"] == "write").unwrap();
        assert_eq!(write(false)["function"]["parameters"]["required"], json!(["path", "content"]));
        assert_eq!(write(true)["function"]["parameters"]["required"], json!(["path"]));
        let root = PathBuf::from("/work");
        let prompt = |mode, blocks| system_prompt(mode, &root, &BashPolicy::Unconfined, false, blocks);
        assert!(prompt(Mode::Auto, true).contains("then call write with only `path`"));
        assert!(!prompt(Mode::Auto, false).contains("fenced code block"));
        assert!(!prompt(Mode::Plan, true).contains("fenced code block"));
    }

    #[test]
    fn plan_mode_only_reads() {
        let mut w = workspace(&[("f.txt", "x")]);
        let names = |mode| schemas(mode, false).iter().map(|s| s["function"]["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        assert_eq!(names(Mode::Plan), ["read", ASK]);
        assert!(names(Mode::Auto).iter().any(|n| n == ASK));
        let ask = json!({ "questions": [{ "question": "Which?", "header": "Pick", "options": [{ "label": "a" }, { "label": "b" }] }] });
        assert!(matches!(run(&mut w, ASK, ask, Mode::Plan), Prepared::Ask(_)));
        let (result, ok) = done(run(&mut w, "bash", json!({ "command": "ls" }), Mode::Plan));
        assert!(!ok && result.contains("plan mode"), "{result}");
    }

    #[test]
    fn ask_user_arguments_are_checked() {
        let q = |options: Value| json!({ "question": "Which one?", "header": "A rather long header", "options": options });
        let two = json!([{ "label": "game", "description": "ratatui" }, "todo app"]);
        let parsed = parse_questions(&json!({ "questions": [q(two.clone())] })).unwrap();
        assert_eq!(parsed[0].header, "A rather lo…");
        assert_eq!(parsed[0].options, [("game".to_string(), "ratatui".to_string()), ("todo app".to_string(), String::new())]);
        assert!(!parsed[0].multi);
        let multi = json!({ "questions": [{ "question": "Q?", "header": "h", "options": two, "multi_select": true }] });
        assert!(parse_questions(&multi).unwrap()[0].multi);
        for (bad, why) in [
            (json!({}), "missing"),
            (json!({ "questions": [] }), "1 to 4"),
            (json!({ "questions": [q(two.clone()), q(two.clone()), q(two.clone()), q(two.clone()), q(two.clone())] }), "1 to 4"),
            (json!({ "questions": [q(json!(["only"]))] }), "2 to 4"),
            (json!({ "questions": [q(json!([{ "label": "" }, "b"]))] }), "label"),
            (json!({ "questions": [{ "header": "h", "options": two }] }), "question"),
        ] {
            let e = parse_questions(&bad).unwrap_err();
            assert!(e.contains(why), "{bad}: {e}");
        }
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
            hardening: Hardening::default(),
            isolation: None,
        };
        let prompt = system_prompt(Mode::Manual, &root, &policy, true, false);
        assert!(prompt.contains("write only in the working directory, /tmp and $TMPDIR, plus /home/me/.cargo."), "{prompt}");
        assert!(!prompt.contains(&format!("{},", tmp.display())), "temp dir path leaked: {prompt}");
        assert!(prompt.contains("Today is ") && prompt.contains(std::env::consts::ARCH));
        assert!(prompt.contains("unless its full contents are already in this prompt"));
    }

    #[test]
    fn sandbox_allows_ptys_but_the_prompt_doesnt_list_them() {
        let root = std::env::temp_dir().canonicalize().unwrap();
        let settings = AgentSettings { root: root.clone(), mode: Mode::Manual, allow: Vec::new(), sandbox: true, writable: Vec::new(), hardening: Hardening::default(), review: false, podman: None, vm: None };
        match settings.bash_policy() {
            BashPolicy::Landlock { ref writable, .. } => {
                for dev in ["/dev/null", "/dev/ptmx", "/dev/pts"] {
                    let dev = PathBuf::from(dev).canonicalize().unwrap();
                    assert!(writable.contains(&dev), "{dev:?} missing from {writable:?}");
                }
                let prompt = system_prompt(Mode::Manual, &root, &settings.bash_policy(), true, false);
                assert!(!prompt.contains("/dev/"), "{prompt}");
            }
            // A kernel without Landlock: nothing to check.
            BashPolicy::Unavailable(_) => {}
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn agents_are_told_to_search_with_rg_when_it_exists() {
        let root = PathBuf::from("/work");
        let manual = system_prompt(Mode::Manual, &root, &BashPolicy::Unconfined, true, false);
        let plan = system_prompt(Mode::Plan, &root, &BashPolicy::Unconfined, true, false);
        let bash = schemas(Mode::Auto, false).into_iter().find(|s| s["function"]["name"] == "bash").unwrap();
        let description = bash["function"]["description"].as_str().unwrap().to_string();
        // Plan mode has no bash, so no search advice there.
        assert!(!plan.contains("Search with rg"));
        assert_eq!(manual.contains("Search with rg (ripgrep), not grep or find"), has_rg(), "{manual}");
        assert_eq!(description.ends_with("Search with rg (ripgrep), not grep or find."), has_rg(), "{description}");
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
