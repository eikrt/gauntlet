//! Lua modules: `modules/*.lua` next to the config add slash commands to the
//! chat. A module (or the config itself) calls
//!
//! ```lua
//! gauntlet.command("name", { description = "...", usage = "/name <x>",
//!     run = function(arg, app) ... end })
//! ```
//!
//! and gets `gauntlet.exec(argv, { cwd = ... })` to run programs,
//! `gauntlet.wake/post` (usable from tool handlers too) and `gauntlet.json`.
//! `run` receives the app's state and actions in `app`. Every action goes
//! into one queue that the app applies after the Lua code returns (so Lua
//! never re-enters the app mid-update). Modules are trusted code like the
//! config: they run in the app process, not in the agent's sandbox.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;

use mlua::{Function, Lua, LuaSerdeExt, SerializeOptions, Table, Value};

use crate::agent::Mode;
use crate::check::Source;
use crate::config::{self, Tool};

/// A slash command registered by a module or the config.
#[derive(Debug, Clone)]
pub struct ModuleCommand {
    pub name: String,
    pub description: String,
    /// e.g. `/wtree <prompt>`; defaults to `/name`.
    pub usage: String,
    run: Function,
    /// What its module may do (`permissions::NEEDS`; everything for the config's).
    pub needs: Vec<String>,
}

/// What module code asked the app to do, in order.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// A line in the main chat's transcript.
    Info(String),
    /// Send a prompt as if typed.
    Send(String),
    /// Start a fresh conversation (and session).
    Clear,
    /// Point the agent at another root with extra bash-writable paths, or
    /// back at its default root (`None`).
    Root(Option<PathBuf>, Vec<PathBuf>),
    /// A label in the chat's status line, or none.
    Badge(Option<String>),
    /// Start a background agent.
    Spawn(Box<SpawnSpec>),
    /// Give an agent a message (it starts working if idle).
    Wake(String, String),
    /// Stop one background agent, or all (`None`).
    Stop(Option<String>),
    /// Resume one background agent (stopped or paused), or every stopped one (`None`).
    Resume(Option<String>),
    /// Stop and remove all background agents.
    Dismiss,
    /// Run one background agent (or all, `None`) on a model from
    /// `gauntlet.models` (by name), or on the chat's model again (`None`).
    Model(Option<String>, Option<String>),
    /// Show a board (columns of items, e.g. TODO / INPROGRESS / BLOCKED /
    /// DONE) in the Team view, or hide it (`None`).
    Board(Option<Vec<BoardColumn>>),
    /// Show a progress bar (e.g. story points done / total) at the bottom of
    /// the Team view's agent list, or hide it (`None`).
    Progress(Option<Progress>),
    /// Show a form of number fields; submitting it calls the module back.
    Form(Box<FormSpec>),
    /// Write an agent's conversation to a file, as JSON.
    SaveAgent(String, PathBuf),
    /// Run a command in the agent's sandbox and call back with its result.
    Bash(Box<BashSpec>),
    /// Call a function every few seconds until it returns false.
    Every(Box<TimerSpec>),
    /// You approved a module's needs (from its placeholder's form): (file, hash, needs).
    ApproveModule(PathBuf, String, Vec<String>),
}

/// A directory of its own for an agent or a command, instead of the chat's
/// root (`root`, `writable`, `env` and `reads` in `app.spawn` and `app.bash`).
#[derive(Debug, Clone, PartialEq)]
pub struct Place {
    pub root: PathBuf,
    /// More directories bash may write to.
    pub writable: Vec<PathBuf>,
    /// Environment variables for bash commands.
    pub env: Vec<(String, String)>,
    /// `reads = "project"` for this place, whatever the config says.
    pub confined: bool,
}

/// `app.bash(command, { root, ..., timeout?, done = function(result) end })`
#[derive(Debug, Clone)]
pub struct BashSpec {
    pub command: String,
    pub place: Place,
    /// Seconds.
    pub timeout: u64,
    done: Function,
    /// Keeps `done`'s Lua instance alive across config reloads.
    lua: Lua,
}

impl PartialEq for BashSpec {
    fn eq(&self, other: &Self) -> bool {
        (&self.command, &self.place, self.timeout) == (&other.command, &other.place, other.timeout)
    }
}

impl BashSpec {
    /// Give `done` the result ("exit code N" and the output).
    pub fn finish(&self, result: &str) -> Result<(), String> {
        let _alive = &self.lua;
        self.done.call::<()>(result).map_err(|e| lua_error(&e))
    }
}

/// `app.every(seconds, function(app) end)`
#[derive(Debug, Clone)]
pub struct TimerSpec {
    pub seconds: u64,
    run: Function,
    /// The permissions of the module that started it.
    needs: Vec<String>,
    lua: Lua,
}

impl PartialEq for TimerSpec {
    fn eq(&self, other: &Self) -> bool {
        (self.seconds, &self.needs) == (other.seconds, &other.needs)
    }
}

impl TimerSpec {
    /// Call it with a fresh `app`; false when it's done. What it queues is
    /// picked up by the event loop.
    pub fn tick(&self, ctx: &Context) -> Result<bool, String> {
        let app = context_table(&self.lua, ctx, &self.needs).map_err(|e| lua_error(&e))?;
        let more: Value = self.run.call(app).map_err(|e| lua_error(&e))?;
        Ok(more != Value::Boolean(false))
    }
}

/// The first line of a Lua error (the rest is a traceback).
fn lua_error(e: &mlua::Error) -> String {
    e.to_string().lines().next().unwrap_or("").trim_start_matches("runtime error: ").to_string()
}

/// A form a module shows with `app.form` (or a built-in command, `Submit`):
/// number, choice and text fields the user adjusts, and what gets
/// `{ name = value, ... }` on submit.
#[derive(Debug, Clone)]
pub struct FormSpec {
    pub title: String,
    pub fields: Vec<FormField>,
    pub submit: Submit,
}

/// Who handles a submitted form.
#[derive(Debug, Clone)]
pub enum Submit {
    /// A module's Lua function, in the Lua instance it lives in (a config
    /// reload replaces the app's).
    Lua { func: Function, lua: Lua },
    /// `/init-sandbox`, handled by the app.
    Sandbox,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FormField {
    pub name: String,
    pub label: String,
    /// The number, or for a choice field the index into `choices`.
    pub value: i64,
    pub min: i64,
    pub max: i64,
    /// A dim note after the value.
    pub hint: String,
    /// A choice field's options (empty for a number field).
    pub choices: Vec<String>,
    /// A text field's text (`None` for number and choice fields).
    pub text: Option<String>,
    /// Only shown (and submitted) while the named choice field has this option.
    pub when: Option<(String, String)>,
}

impl FormField {
    /// A number field.
    pub fn number(name: &str, label: &str, value: i64, min: i64, max: i64, hint: &str) -> FormField {
        let (name, label, hint) = (name.to_string(), label.to_string(), hint.to_string());
        FormField { name, label, value: value.clamp(min, max), min, max, hint, choices: Vec::new(), text: None, when: None }
    }

    /// A choice field, set to `value` (the first option if it isn't one).
    pub fn choice(name: &str, label: &str, choices: &[&str], value: &str, hint: &str) -> FormField {
        let value = choices.iter().position(|c| *c == value).unwrap_or(0) as i64;
        let choices: Vec<String> = choices.iter().map(|c| c.to_string()).collect();
        let max = choices.len() as i64 - 1;
        FormField { name: name.into(), label: label.into(), value, min: 0, max, hint: hint.into(), choices, text: None, when: None }
    }

    /// A text field.
    pub fn text(name: &str, label: &str, text: &str, hint: &str) -> FormField {
        let (name, label, hint) = (name.to_string(), label.to_string(), hint.to_string());
        FormField { name, label, value: 0, min: 0, max: 0, hint, choices: Vec::new(), text: Some(text.to_string()), when: None }
    }

    /// Only shown while choice field `field` has `option`.
    pub fn when(mut self, field: &str, option: &str) -> FormField {
        self.when = Some((field.to_string(), option.to_string()));
        self
    }

    /// The value as shown: the number, the chosen option, or the text.
    pub fn shown(&self) -> String {
        if let Some(text) = &self.text {
            return text.clone();
        }
        match self.choices.get(self.value as usize) {
            Some(choice) => choice.clone(),
            None => self.value.to_string(),
        }
    }
}

impl PartialEq for FormSpec {
    fn eq(&self, other: &Self) -> bool {
        (&self.title, &self.fields) == (&other.title, &other.fields)
    }
}

impl FormSpec {
    /// Whether field `i` applies, given the others' current values (`when`).
    /// A field whose controlling field is hidden is hidden too.
    pub fn visible(&self, i: usize) -> bool {
        self.visible_depth(i, 0)
    }

    fn visible_depth(&self, i: usize, depth: usize) -> bool {
        let Some((name, value)) = &self.fields[i].when else { return true };
        depth < self.fields.len()
            && self.fields.iter().enumerate().any(|(j, f)| f.name == *name && f.shown() == *value && self.visible_depth(j, depth + 1))
    }

    /// The value of a field that applies right now (as shown).
    pub fn get(&self, name: &str) -> Option<String> {
        self.fields.iter().enumerate().find(|(i, f)| f.name == name && self.visible(*i)).map(|(_, f)| f.shown())
    }

    /// Call the module's `submit` with the current values. Actions it queues
    /// are picked up by the event loop like a tool handler's. Built-in forms
    /// are submitted by the app instead (`Submit`).
    pub fn submit(&self) -> Result<(), String> {
        let Submit::Lua { func, lua } = &self.submit else { return Err("a built-in form".into()) };
        let values = lua.create_table().map_err(|e| e.to_string())?;
        for f in self.fields.iter().enumerate().filter(|(i, _)| self.visible(*i)).map(|(_, f)| f) {
            let set = if f.choices.is_empty() && f.text.is_none() { values.set(f.name.as_str(), f.value) } else { values.set(f.name.as_str(), f.shown()) };
            set.map_err(|e| e.to_string())?;
        }
        func.call::<()>(values).map_err(|e| e.to_string().lines().next().unwrap_or("").trim_start_matches("runtime error: ").to_string())
    }
}

/// `app.form { title, fields = { { name, label?, value?, min?, max?, hint? } |
/// { name, choices = { ... }, value? (a choice), label?, hint? } |
/// { name, text = "default", label?, hint? } }, submit = function(values) end }`.
/// `when = { <choice field> = <option> }` hides a field unless that option is chosen.
fn form_spec(lua: &Lua, spec: Table) -> mlua::Result<Action> {
    let err = |msg: &str| mlua::Error::runtime(format!("app.form: {msg}"));
    let submit: Function = spec.get("submit").map_err(|_| err("needs a `submit` function"))?;
    let mut fields = Vec::new();
    for f in spec.get::<Table>("fields").map_err(|_| err("needs `fields`"))?.sequence_values::<Table>() {
        let f = f?;
        let name: String = f.get("name").map_err(|_| err("every field needs a `name`"))?;
        let label = f.get::<Option<String>>("label")?.unwrap_or_else(|| name.clone());
        let hint = f.get::<Option<String>>("hint")?.unwrap_or_default();
        let choices = f.get::<Option<Vec<String>>>("choices")?.unwrap_or_default();
        let text = f.get::<Option<String>>("text")?;
        let when = f.get::<Option<Table>>("when")?.map(|w| w.pairs::<String, String>().next().unwrap_or_else(|| Err(err("`when` is { <field> = <option> }")))).transpose()?;
        if text.is_some() {
            fields.push(FormField { name, label, value: 0, min: 0, max: 0, hint, choices: Vec::new(), text, when });
            continue;
        }
        if !choices.is_empty() {
            // A choice: the value is the option's index (the first if not given or unknown).
            let value = f.get::<Option<String>>("value")?.and_then(|v| choices.iter().position(|c| *c == v)).unwrap_or(0) as i64;
            let max = choices.len() as i64 - 1;
            fields.push(FormField { name, label, value, min: 0, max, hint, choices, text, when });
            continue;
        }
        let min = f.get::<Option<i64>>("min")?.unwrap_or(0);
        let max = f.get::<Option<i64>>("max")?.unwrap_or(99).max(min);
        let value = f.get::<Option<i64>>("value")?.unwrap_or(min).clamp(min, max);
        fields.push(FormField { name, label, value, min, max, hint, choices, text, when });
    }
    if fields.is_empty() {
        return Err(err("needs at least one field"));
    }
    let title = spec.get::<Option<String>>("title")?.unwrap_or_default();
    Ok(Action::Form(Box::new(FormSpec { title, fields, submit: Submit::Lua { func: submit, lua: lua.clone() } })))
}

/// One column of a `gauntlet.board`.
#[derive(Debug, Clone, PartialEq)]
pub struct BoardColumn {
    pub title: String,
    pub items: Vec<String>,
}

/// A `gauntlet.progress` bar: `done` of `total` `unit`s.
#[derive(Debug, Clone, PartialEq)]
pub struct Progress {
    pub done: u32,
    pub total: u32,
    pub unit: String,
    /// When the work started and (once complete) finished, in Unix seconds
    /// (`os.time()`): shown as the elapsed time above the bar.
    pub started: Option<i64>,
    pub finished: Option<i64>,
}

/// A background agent to start (`app.spawn`).
#[derive(Debug, Clone)]
pub struct SpawnSpec {
    pub name: String,
    /// Its first message; empty leaves it idle until a wake.
    pub prompt: String,
    /// Added to its system prompt (after the agent instructions).
    pub system: String,
    /// Lua tools on top of the built-ins, with their handlers.
    pub tools: Vec<Tool>,
    pub schemas: Vec<serde_json::Value>,
    /// A `gauntlet.models` name to run on; `None` follows the chat's model.
    pub model: Option<String>,
    /// Its reasoning level (`client::REASONING`); `None` leaves the server's default.
    pub reasoning: Option<String>,
    /// `Auto` (no approvals) or `Plan` (read-only).
    pub mode: Mode,
    /// Requests per prompt; `None` uses `gauntlet.chat.max_turns`.
    pub max_turns: Option<u32>,
    /// Longest reply in tokens, thinking included; `None` uses
    /// `gauntlet.chat.max_tokens`.
    pub max_tokens: Option<u32>,
    /// Its own directory; `None`: the chat's root and sandbox.
    pub place: Option<Place>,
    /// The Lua instance its handlers live in, kept alive for them (a config
    /// reload replaces the app's).
    pub lua: Lua,
}

impl PartialEq for SpawnSpec {
    fn eq(&self, other: &Self) -> bool {
        (&self.name, &self.prompt, &self.system, &self.model, &self.reasoning, self.mode, self.max_turns, self.max_tokens, &self.place)
            == (&other.name, &other.prompt, &other.system, &other.model, &other.reasoning, other.mode, other.max_turns, other.max_tokens, &other.place)
    }
}

/// A background agent as module code sees it (`app.agents`).
#[derive(Default)]
pub struct AgentInfo {
    pub name: String,
    /// idle, working, stopped or failed.
    pub status: String,
    /// The model it runs on (a `gauntlet.models` name).
    pub model: String,
    pub usage: AgentUsage,
    /// Why its last request failed, if it did.
    pub error: Option<String>,
    /// Its last reply hit the token limit (so it may have been about to go on).
    pub cut: bool,
    /// Its last reply had neither text nor tool calls (only thinking, or nothing).
    pub silent: bool,
}

/// What an agent has used since it was spawned (`app.agents[i].usage`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AgentUsage {
    pub requests: u64,
    pub failed: u64,
    pub prompt: u64,
    pub completion: u64,
    /// USD, for requests on models with a `price`.
    pub cost: f64,
    /// Requests on models without one.
    pub unpriced: u64,
}

/// The app's state as a command sees it.
pub struct Context {
    /// Directory gauntlet was launched from.
    pub cwd: PathBuf,
    /// The agent's current root (`None` without an agent).
    pub root: Option<PathBuf>,
    /// A reply, tool call or summary is in progress.
    pub busy: bool,
    pub model: String,
    /// Agent mode: manual, auto or plan.
    pub mode: String,
    /// Per-directory data folder (sessions etc.), outside the project.
    pub data_dir: Option<PathBuf>,
    pub agents: Vec<AgentInfo>,
    /// The `gauntlet.models` names.
    pub models: Vec<String>,
}

thread_local! {
    /// Actions queued by Lua code on this (the app's) thread.
    static ACTIONS: RefCell<Vec<Action>> = const { RefCell::new(Vec::new()) };
}

fn push(action: Action) {
    ACTIONS.with(|a| a.borrow_mut().push(action));
}

/// Everything queued so far (the app drains this after running Lua code).
pub fn take_actions() -> Vec<Action> {
    ACTIONS.with(|a| a.take())
}

/// Built-in command names a module can't take.
const RESERVED: &[&str] = &[
    "help", "?", "chat", "clear", "new", "dir", "cd", "model", "models", "system", "prompt", "prompts", "tools", "mode", "undo", "resume", "sessions",
    "compact", "memory", "remember", "tasks", "usage", "config", "init-sandbox", "reload", "reasoning", "modules", "diff", "apply", "discard", "quit", "exit", "q",
];

/// Add `gauntlet.command`, `exec`, `wake`, `post` and `json`; commands land
/// in `commands`.
pub fn install(lua: &Lua, gauntlet: &Table, commands: Rc<RefCell<Vec<ModuleCommand>>>) -> mlua::Result<()> {
    let command = lua.create_function(move |_, (name, spec): (String, Table)| {
        let err = |msg: String| mlua::Error::runtime(format!("gauntlet.command(\"{name}\"): {msg}"));
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-') {
            return Err(err("names are lowercase letters, digits and -".into()));
        }
        if RESERVED.contains(&name.as_str()) {
            return Err(err(format!("/{name} is a built-in command")));
        }
        if commands.borrow().iter().any(|c| c.name == name) {
            return Err(err("defined twice".into()));
        }
        let run: Function = spec.get("run").map_err(|_| err("needs a `run` function".into()))?;
        let description: String = spec.get::<Option<String>>("description")?.unwrap_or_default();
        let usage = spec.get::<Option<String>>("usage")?.unwrap_or_else(|| format!("/{name}"));
        commands.borrow_mut().push(ModuleCommand { name, description, usage, run, needs: crate::permissions::current() });
        Ok(())
    })?;
    gauntlet.set("command", command)?;

    let exec = lua.create_function(|lua, (argv, opts): (Vec<String>, Option<Table>)| {
        let result = lua.create_table()?;
        let Some((program, args)) = argv.split_first() else {
            return Err(mlua::Error::runtime("gauntlet.exec: empty argv"));
        };
        let mut cmd = Command::new(program);
        cmd.args(args).stdin(std::process::Stdio::null());
        if let Some(cwd) = opts.as_ref().map(|o| o.get::<Option<String>>("cwd")).transpose()?.flatten() {
            cmd.current_dir(cwd);
        }
        match cmd.output() {
            Ok(out) => {
                result.set("ok", out.status.success())?;
                result.set("code", out.status.code())?;
                result.set("stdout", lua.create_string(&out.stdout)?)?;
                result.set("stderr", lua.create_string(&out.stderr)?)?;
            }
            Err(e) => {
                result.set("ok", false)?;
                result.set("stdout", "")?;
                result.set("stderr", format!("can't run {program}: {e}"))?;
            }
        }
        Ok(result)
    })?;
    gauntlet.set("exec", exec)?;

    // Usable anywhere, including tool handlers running inside agents.
    gauntlet.set(
        "wake",
        lua.create_function(|_, (name, text): (String, String)| {
            push(Action::Wake(name, text));
            Ok(())
        })?,
    )?;
    gauntlet.set(
        "post",
        lua.create_function(|_, text: String| {
            push(Action::Info(text));
            Ok(())
        })?,
    )?;
    // gauntlet.board({ { title = "TODO", items = { "#1 ..." } }, ... }) or nil.
    gauntlet.set(
        "board",
        lua.create_function(|_, columns: Option<Table>| {
            let board = match columns {
                None => None,
                Some(t) => Some(
                    t.sequence_values::<Table>()
                        .map(|c| {
                            let c = c?;
                            Ok(BoardColumn { title: c.get("title")?, items: c.get::<Option<Vec<String>>>("items")?.unwrap_or_default() })
                        })
                        .collect::<mlua::Result<Vec<_>>>()?,
                ),
            };
            push(Action::Board(board));
            Ok(())
        })?,
    )?;
    // gauntlet.progress(done, total, unit?, { started?, finished? }?) or gauntlet.progress(nil).
    gauntlet.set(
        "progress",
        lua.create_function(|_, (done, total, unit, times): (Option<u32>, Option<u32>, Option<String>, Option<Table>)| {
            let time = |key: &str| times.as_ref().map_or(Ok(None), |t| t.get::<Option<i64>>(key));
            let progress = match (done, total) {
                (Some(done), Some(total)) => {
                    Some(Progress { done: done.min(total), total, unit: unit.unwrap_or_default(), started: time("started")?, finished: time("finished")? })
                }
                (None, _) => None,
                _ => return Err(mlua::Error::runtime("progress(done, total, unit?, times?) or progress(nil)")),
            };
            push(Action::Progress(progress));
            Ok(())
        })?,
    )?;

    let json = lua.create_table()?;
    json.set(
        "encode",
        lua.create_function(|lua, value: Value| {
            let v: serde_json::Value = lua.from_value(value)?;
            Ok(v.to_string())
        })?,
    )?;
    json.set(
        "decode",
        lua.create_function(|lua, text: String| {
            let v: serde_json::Value =
                serde_json::from_str(&text).map_err(|e| mlua::Error::runtime(format!("gauntlet.json.decode: {e}")))?;
            lua.to_value_with(&v, SerializeOptions::new().serialize_none_to_null(false).serialize_unit_to_null(false))
        })?,
    )?;
    gauntlet.set("json", json)
}

/// The module files to load from `dir`: all `*.lua` (sorted), or the named
/// ones from `gauntlet.modules`, or none for `false`.
pub fn files(dir: &Path, selection: Value) -> Result<Vec<PathBuf>, String> {
    match selection {
        Value::Boolean(false) => Ok(Vec::new()),
        Value::Nil | Value::Boolean(true) => {
            let Ok(entries) = std::fs::read_dir(dir) else { return Ok(Vec::new()) };
            let mut found: Vec<PathBuf> = entries
                .filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|e| e == "lua"))
                .collect();
            found.sort();
            Ok(found)
        }
        Value::Table(names) => names
            .sequence_values::<String>()
            .map(|name| {
                let name = name.map_err(|e| e.to_string())?;
                let path = dir.join(format!("{name}.lua"));
                if path.is_file() { Ok(path) } else { Err(format!("gauntlet.modules: no module {}", path.display())) }
            })
            .collect(),
        _ => Err("gauntlet.modules must be false or a list of module names".into()),
    }
}

impl ModuleCommand {
    /// The stand-in for a command of a module whose needs you haven't
    /// approved: running it asks (a form), and approving reloads the config.
    pub fn placeholder(lua: &Lua, name: &str, file: &Path, hash: &str, needs: &[String]) -> mlua::Result<ModuleCommand> {
        let make: Function = lua
            .load(
                r#"
                local file, hash, needs, approve = ...
                return function(_, app)
                    app.form({
                        title = ("allow %s?"):format(file:match("[^/]*$")),
                        fields = { {
                            name = "decision", label = "permissions", choices = { "deny", "allow" }, value = "deny",
                            hint = ("it wants: %s (outside the sandbox)"):format(table.concat(needs, ", ")),
                        } },
                        submit = function(v) if v.decision == "allow" then approve() end end,
                    })
                end
                "#,
            )
            .set_name("=module approval")
            .into_function()?;
        let (file_owned, hash_owned, needs_owned) = (file.to_path_buf(), hash.to_string(), needs.to_vec());
        let approve = lua.create_function(move |_, ()| {
            push(Action::ApproveModule(file_owned.clone(), hash_owned.clone(), needs_owned.clone()));
            Ok(())
        })?;
        let run: Function = make.call((file.display().to_string(), hash, needs.to_vec(), approve))?;
        let description = format!("needs your approval first ({})", needs.join(", "));
        Ok(ModuleCommand { name: name.to_string(), description, usage: format!("/{name}"), run, needs: Vec::new() })
    }

    /// Call the command; the actions it queued (in order), or its error.
    pub fn run(&self, lua: &Lua, arg: &str, ctx: &Context) -> Result<Vec<Action>, String> {
        let before = ACTIONS.with(|a| a.borrow().len());
        let app = context_table(lua, ctx, &self.needs).map_err(|e| e.to_string())?;
        let result = self.run.call::<()>((arg, app));
        let actions = ACTIONS.with(|a| a.borrow_mut().split_off(before));
        result.map_err(|e| format!("/{}: {}", self.name, e.to_string().lines().next().unwrap_or("").trim_start_matches("runtime error: ")))?;
        Ok(actions)
    }
}

fn context_table(lua: &Lua, ctx: &Context, needs: &[String]) -> mlua::Result<Table> {
    let app = lua.create_table()?;
    app.set("cwd", ctx.cwd.display().to_string())?;
    app.set("root", ctx.root.as_ref().map(|r| r.display().to_string()))?;
    app.set("agent", ctx.root.is_some())?;
    app.set("busy", ctx.busy)?;
    app.set("model", ctx.model.as_str())?;
    app.set("mode", ctx.mode.as_str())?;
    app.set("data_dir", ctx.data_dir.as_ref().map(|d| d.display().to_string()))?;
    let agents = lua.create_table()?;
    for a in &ctx.agents {
        let t = lua.create_table()?;
        t.set("name", a.name.as_str())?;
        t.set("status", a.status.as_str())?;
        t.set("model", a.model.as_str())?;
        t.set("error", a.error.as_deref())?;
        t.set("cut", a.cut)?;
        t.set("silent", a.silent)?;
        let u = lua.create_table()?;
        u.set("requests", a.usage.requests)?;
        u.set("failed", a.usage.failed)?;
        u.set("prompt", a.usage.prompt)?;
        u.set("completion", a.usage.completion)?;
        u.set("cost", a.usage.cost)?;
        u.set("unpriced", a.usage.unpriced)?;
        t.set("usage", u)?;
        agents.push(t)?;
    }
    app.set("agents", agents)?;
    app.set("models", ctx.models.clone())?;

    let queue = |f: fn(&Lua, Value, Option<Table>) -> mlua::Result<Action>| {
        lua.create_function(move |lua, (value, opts): (Value, Option<Table>)| {
            push(f(lua, value, opts)?);
            Ok(())
        })
    };
    app.set("info", queue(|_, v, _| Ok(Action::Info(text_of(v, "info")?)))?)?;
    app.set("send", queue(|_, v, _| Ok(Action::Send(text_of(v, "send")?)))?)?;
    app.set("clear", queue(|_, _, _| Ok(Action::Clear))?)?;
    app.set("badge", queue(|_, v, _| Ok(Action::Badge(if v.is_nil() { None } else { Some(text_of(v, "badge")?) })))?)?;
    app.set(
        "set_root",
        queue(|_, v, opts| {
            let root = if v.is_nil() { None } else { Some(PathBuf::from(text_of(v, "set_root")?)) };
            let writable = match opts {
                Some(o) => o.get::<Option<Vec<String>>>("writable")?.unwrap_or_default().into_iter().map(PathBuf::from).collect(),
                None => Vec::new(),
            };
            Ok(Action::Root(root, writable))
        })?,
    )?;
    if !needs.iter().any(|n| n == "workspace") {
        app.set(
            "set_root",
            lua.create_function(|_, _: mlua::MultiValue| -> mlua::Result<()> {
                Err(mlua::Error::runtime("app.set_root needs `--! needs: workspace` (and your approval)"))
            })?,
        )?;
    }
    let workspace = needs.iter().any(|n| n == "workspace");
    app.set(
        "spawn",
        lua.create_function(move |lua, (name, opts): (Value, Option<Table>)| {
            push(spawn_spec(lua, text_of(name, "spawn")?, opts, workspace)?);
            Ok(())
        })?,
    )?;
    app.set(
        "bash",
        lua.create_function(move |lua, (command, opts): (String, Table)| {
            let err = |msg: &str| mlua::Error::runtime(format!("app.bash: {msg}"));
            let place = place(&opts, workspace, "app.bash")?.ok_or_else(|| err("needs `root`, the directory to run in"))?;
            let done: Function = opts.get("done").map_err(|_| err("needs `done`, a function(result)"))?;
            let timeout = opts.get::<Option<u64>>("timeout")?.unwrap_or(120).max(1);
            push(Action::Bash(Box::new(BashSpec { command, place, timeout, done, lua: lua.clone() })));
            Ok(())
        })?,
    )?;
    let files = needs.iter().any(|n| n == "files");
    app.set(
        "save_agent",
        lua.create_function(move |_, (name, path): (String, String)| {
            if !files {
                return Err(mlua::Error::runtime("app.save_agent needs `--! needs: files` (and your approval)"));
            }
            push(Action::SaveAgent(name, PathBuf::from(path)));
            Ok(())
        })?,
    )?;
    let timer_needs = needs.to_vec();
    app.set(
        "every",
        lua.create_function(move |lua, (seconds, run): (u64, Function)| {
            push(Action::Every(Box::new(TimerSpec { seconds: seconds.max(1), run, needs: timer_needs.clone(), lua: lua.clone() })));
            Ok(())
        })?,
    )?;
    app.set("stop", queue(|_, v, _| Ok(Action::Stop(if v.is_nil() { None } else { Some(text_of(v, "stop")?) })))?)?;
    app.set("resume", queue(|_, v, _| Ok(Action::Resume(if v.is_nil() { None } else { Some(text_of(v, "resume")?) })))?)?;
    app.set("dismiss", queue(|_, _, _| Ok(Action::Dismiss))?)?;
    app.set(
        "form",
        lua.create_function(|lua, spec: Table| {
            push(form_spec(lua, spec)?);
            Ok(())
        })?,
    )?;
    // app.set_model(name | nil, model | nil): nil name = every agent, nil model = the chat's.
    app.set(
        "set_model",
        lua.create_function(|_, (agent, model): (Option<String>, Option<String>)| {
            push(Action::Model(agent, model));
            Ok(())
        })?,
    )?;
    Ok(app)
}

/// `root`, `writable`, `env` and `reads` of `app.spawn` and `app.bash`: `None`
/// without `root`. `allowed`: the module has the `workspace` permission.
fn place(opts: &Table, allowed: bool, what: &str) -> mlua::Result<Option<Place>> {
    let err = |msg: String| mlua::Error::runtime(format!("{what}: {msg}"));
    let Some(root) = opts.get::<Option<String>>("root")? else {
        for key in ["writable", "env", "reads"] {
            if !opts.get::<Value>(key)?.is_nil() {
                return Err(err(format!("`{key}` needs `root`")));
            }
        }
        return Ok(None);
    };
    if !allowed {
        return Err(err("`root` needs `--! needs: workspace` (and your approval)".into()));
    }
    let writable = opts.get::<Option<Vec<String>>>("writable")?.unwrap_or_default().into_iter().map(PathBuf::from).collect();
    let mut env: Vec<(String, String)> = Vec::new();
    for pair in opts.get::<Option<Table>>("env")?.iter().flat_map(|t| t.pairs::<String, String>()) {
        let (name, value) = pair?;
        if name.is_empty() || name.starts_with(|c: char| c.is_ascii_digit()) || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Err(err(format!("bad variable name '{name}' in `env`")));
        }
        env.push((name, value));
    }
    env.sort();
    let confined = match opts.get::<Option<String>>("reads")?.as_deref() {
        None => false,
        Some("project") => true,
        Some(_) => return Err(err("`reads` can only be \"project\"".into())),
    };
    Ok(Some(Place { root: PathBuf::from(root), writable, env, confined }))
}

/// `app.spawn(name, { prompt?, system?, tools?, mode? ("auto" | "plan"), model?, reasoning?, max_turns?, max_tokens?, root?, writable?, env?, reads? })`
fn spawn_spec(lua: &Lua, name: String, opts: Option<Table>, workspace: bool) -> mlua::Result<Action> {
    let err = |msg: &str| mlua::Error::runtime(format!("app.spawn(\"{name}\"): {msg}"));
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err(err("names are letters, digits, - and _"));
    }
    let opts = opts.ok_or_else(|| err("needs an options table"))?;
    // No prompt: the agent waits, idle, for its first wake.
    let prompt: String = opts.get::<Option<String>>("prompt")?.unwrap_or_default();
    let system: String = opts.get::<Option<String>>("system")?.unwrap_or_default();
    let src = Source { name: "", text: "" };
    let (tools, schemas) = config::parse_tools(lua, opts.get("tools")?, &src, &format!("app.spawn(\"{name}\")"))?;
    let mode = match opts.get::<Option<String>>("mode")?.as_deref() {
        None | Some("auto") => Mode::Auto,
        Some("plan") => Mode::Plan,
        Some(_) => return Err(err("mode must be \"auto\" or \"plan\"")),
    };
    let max_turns = opts.get::<Option<u32>>("max_turns")?.map(|n| n.max(1));
    let max_tokens = opts.get::<Option<u32>>("max_tokens")?.map(|n| n.max(1));
    let model: Option<String> = opts.get("model")?;
    // "default" (or nil) leaves the server's own setting.
    let reasoning = match opts.get::<Option<String>>("reasoning")? {
        None => None,
        Some(r) => crate::client::reasoning_level(&r).map_err(|e| err(&e))?,
    };
    let place = place(&opts, workspace, &format!("app.spawn(\"{name}\")"))?;
    Ok(Action::Spawn(Box::new(SpawnSpec { name, prompt, system, tools, schemas, model, reasoning, mode, max_turns, max_tokens, place, lua: lua.clone() })))
}

fn text_of(v: Value, what: &str) -> mlua::Result<String> {
    v.as_str().map(|s| s.to_string()).ok_or_else(|| mlua::Error::runtime(format!("app.{what} expects a string")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config;

    /// A temp dir with `gauntlet.lua` (agent on) and the given modules.
    fn setup(name: &str, config_extra: &str, modules: &[(&str, &str)]) -> PathBuf {
        // Module tests are about the modules, not about approving them.
        crate::permissions::trust_all_for_tests();
        let dir = std::env::temp_dir().join(format!("gauntlet-modules-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("modules")).unwrap();
        std::fs::write(dir.join("gauntlet.lua"), format!("gauntlet.results = false\n{config_extra}")).unwrap();
        for (file, code) in modules {
            std::fs::write(dir.join("modules").join(file), code).unwrap();
        }
        dir.canonicalize().unwrap()
    }

    fn ctx(root: &Path) -> Context {
        Context {
            cwd: root.to_path_buf(),
            root: Some(root.to_path_buf()),
            busy: false,
            model: "m".into(),
            mode: "manual".into(),
            data_dir: Some(root.join("data")),
            agents: Vec::new(),
            models: vec!["local".into(), "opus-5".into(), "sonnet-5".into()],
        }
    }

    fn run(cfg: &config::Config, name: &str, arg: &str, ctx: &Context) -> Vec<Action> {
        cfg.commands.iter().find(|c| c.name == name).expect("command").run(&cfg.lua, arg, ctx).unwrap()
    }

    #[test]
    fn commands_queue_actions_and_exec_runs_programs() {
        let dir = setup(
            "api",
            "",
            &[("hello.lua", r#"
                --! needs: exec
                gauntlet.command("hello", { description = "greets", run = function(arg, app)
                    local r = gauntlet.exec({ "echo", arg })
                    app.info(r.stdout:gsub("\n$", "") .. " from " .. app.model)
                    app.badge("hi")
                    app.send("go")
                end })"#)],
        );
        let cfg = config::load(&dir.join("gauntlet.lua")).unwrap();
        assert_eq!(cfg.commands[0].description, "greets");
        assert_eq!(cfg.commands[0].usage, "/hello");
        let actions = run(&cfg, "hello", "world", &ctx(&dir));
        assert_eq!(actions, [Action::Info("world from m".into()), Action::Badge(Some("hi".into())), Action::Send("go".into())]);
    }

    #[test]
    fn bad_modules_fail_to_load() {
        for (code, expect) in [
            (r#"gauntlet.command("help", { run = function() end })"#, "built-in"),
            (r#"gauntlet.command("x", {})"#, "needs a `run`"),
            (r#"gauntlet.command("Bad Name", { run = function() end })"#, "lowercase"),
        ] {
            let dir = setup("bad", "", &[("m.lua", code)]);
            let err = config::load(&dir.join("gauntlet.lua")).err().expect("should fail").to_string();
            assert!(err.contains(expect), "{err}");
        }
        // gauntlet.modules = false skips them.
        let dir = setup("off", "gauntlet.modules = false", &[("m.lua", "error('loaded')")]);
        assert!(config::load(&dir.join("gauntlet.lua")).unwrap().commands.is_empty());
    }

    /// The shipped `modules/explore.lua` sends a tour prompt (select.lua picks `explorer` for it).
    #[test]
    fn explore_module_sends_a_tour_prompt() {
        let dir = setup("explore", "gauntlet.agent = true", &[("explore.lua", include_str!("../modules/explore.lua"))]);
        let cfg = config::load(&dir.join("gauntlet.lua")).unwrap();
        assert_eq!(run(&cfg, "explore", "", &ctx(&dir)), [Action::Send("Give me a tour of this codebase.".into())]);
        assert_eq!(
            run(&cfg, "explore", "  src/tui ", &ctx(&dir)),
            [Action::Send("Give me a tour of this codebase, focused on src/tui.".into())]
        );
    }

    /// The shipped `modules/wtree.lua` against a throwaway repository.
    #[test]
    fn wtree_module_creates_and_merges_a_worktree() {
        let dir = setup("wtree", "gauntlet.agent = true", &[("wtree.lua", include_str!("../modules/wtree.lua"))]);
        let git = |args: &[&str]| {
            let out = Command::new("git").arg("-C").arg(&dir).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["config", "user.name", "t"]);
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "init"]);
        let cfg = config::load(&dir.join("gauntlet.lua")).unwrap();

        // /wtree <prompt>: worktree, root moved there (with .git writable), fresh chat, prompt sent.
        let actions = run(&cfg, "wtree", "Change a to two", &ctx(&dir));
        let Action::Root(Some(wt), writable) = &actions[0] else { panic!("{actions:?}") };
        assert!(wt.display().to_string().starts_with(&dir.join(".gauntlet/worktrees/change-a-to-two-").display().to_string()), "{}", wt.display());
        assert_eq!(writable, &[dir.join(".git")]);
        assert_eq!(actions[1], Action::Clear);
        assert!(matches!(&actions[2], Action::Badge(Some(b)) if b.starts_with("⎇ change-a-to-two-")));
        assert_eq!(actions.last(), Some(&Action::Send("Change a to two".into())));
        assert_eq!(git(&["status", "--porcelain"]), "", "the worktree folder is excluded");

        // The agent's work, left uncommitted; /wtree merge from inside commits and merges it.
        std::fs::write(wt.join("a.txt"), "two\n").unwrap();
        let actions = run(&cfg, "wtree", "merge", &ctx(wt));
        assert_eq!(actions[..2], [Action::Root(None, vec![]), Action::Badge(None)]);
        assert!(matches!(&actions[2], Action::Info(m) if m.starts_with("merged gauntlet/change-a-to-two-")), "{actions:?}");
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "two\n");
        assert!(git(&["log", "-1", "--format=%s"]).starts_with("Merge gauntlet worktree change-a-to-two-"));
        assert!(git(&["log", "-1", "--format=%s", "HEAD^2"]).starts_with("gauntlet: Change a to two"));
        assert_eq!(git(&["branch", "--list", "gauntlet/*"]), "");
        assert!(!wt.exists());
    }

    /// `/team <arg>` through its forms, like pressing enter on each: set
    /// `counts` in the first, pick `models` (member → model, or
    /// `member:reasoning` → level) in the second,
    /// and return what the last submit queued.
    fn start_team(cfg: &config::Config, arg: &str, ctx: &Context, counts: &[(&str, i64)]) -> Vec<Action> {
        start_team_with(cfg, arg, ctx, counts, &[])
    }

    fn start_team_with(cfg: &config::Config, arg: &str, ctx: &Context, counts: &[(&str, i64)], models: &[(&str, &str)]) -> Vec<Action> {
        take_actions();
        let actions = run(cfg, "team", arg, ctx);
        let [Action::Form(form)] = &actions[..] else { panic!("expected the team form: {actions:?}") };
        let mut form = (**form).clone();
        for (name, n) in counts {
            form.fields.iter_mut().find(|f| f.name == *name).expect("field").value = *n;
        }
        form.submit().unwrap();
        let actions = take_actions();
        // The models and reasoning form.
        // (Anything queued before it, such as a missing prompt file's notice, is kept.)
        let Some(i) = actions.iter().position(|a| matches!(a, Action::Form(_))) else { return actions };
        let Action::Form(form) = &actions[i] else { unreachable!() };
        let mut form = (**form).clone();
        let mut before = actions[..i].to_vec();
        for (name, model) in models {
            let field = form.fields.iter_mut().find(|f| f.name == *name).expect("member");
            field.value = field.choices.iter().position(|c| c == model).expect("model") as i64;
        }
        form.submit().unwrap();
        before.extend(take_actions());
        before
    }

    /// Call one of a spawned agent's module tools like the app would.
    fn call_tool(spec: &SpawnSpec, tool: &str, args: &str) -> String {
        let t = spec.tools.iter().find(|t| t.name == tool).expect("tool");
        let call = crate::client::ToolCall { id: "1".into(), name: tool.into(), arguments: args.into(), result: None };
        crate::convo::call_handler(&spec.lua, t.handler.as_ref().unwrap(), &call)
    }

    #[test]
    fn team_module_spawns_one_agent_per_step_and_delivers_mail() {
        let dir = setup("team", "gauntlet.agent = true", &[("team.lua", include_str!("../modules/team.lua"))]);
        let cfg = config::load(&dir.join("gauntlet.lua")).unwrap();
        let plan = "1. Write the parser\n2) tests: Write tests for it\n- Update the README";
        let actions = run(&cfg, "team", plan, &ctx(&dir));
        let specs: Vec<&SpawnSpec> = actions.iter().filter_map(|a| if let Action::Spawn(s) = a { Some(&**s) } else { None }).collect();
        let names: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["step1", "tests", "step3"]);
        assert_eq!(specs[1].prompt, "Begin your part (step 2): Write tests for it");
        assert!(specs[1].system.contains("2. [tests] Write tests for it") && specs[1].system.contains("Teammates: step1, step3."));
        assert_eq!(specs[0].mode, Mode::Auto);
        // No max_turns of their own: they follow gauntlet.chat.max_turns.
        assert!(specs.iter().all(|s| s.max_turns.is_none()));
        assert!(matches!(actions.last(), Some(Action::Info(m)) if m.starts_with("team of 3")));

        // step1 emails tests: stored in the mailbox, and tests is woken with it.
        let reply = call_tool(specs[0], "send_message", r#"{"to":"tests","subject":"parser done","body":"see src/parse.rs"}"#);
        assert_eq!(reply, "sent to tests");
        let queued = take_actions();
        assert!(matches!(&queued[..], [Action::Wake(to, text)] if to == "tests" && text.contains("Subject: parser done") && text.contains("see src/parse.rs")), "{queued:?}");
        assert!(call_tool(specs[1], "read_inbox", "{}").contains("step1 → tests: parser done"));
        assert_eq!(call_tool(specs[2], "read_inbox", "{}"), "no mail yet");

        // Mail to "user" shows up in the chat; "all" wakes everyone else.
        call_tool(specs[1], "send_message", r#"{"to":"user","subject":"tests pass","body":"12 tests"}"#);
        assert!(matches!(&take_actions()[..], [Action::Info(m)] if m.contains("tests → you: tests pass")));
        assert_eq!(call_tool(specs[2], "send_message", r#"{"to":"all","subject":"hi","body":"x"}"#), "sent to 2 teammates");
        assert_eq!(take_actions().len(), 2);
        assert!(call_tool(specs[0], "send_message", r#"{"to":"bob","subject":"s","body":"b"}"#).contains("unknown recipient 'bob'"));

        // The lead can talk to them, and read the mailbox.
        let mut c = ctx(&dir);
        c.agents = names.iter().map(|n| AgentInfo { name: n.to_string(), status: "idle".into(), model: "local".into(), ..Default::default() }).collect();
        let actions = run(&cfg, "team", "say step3 please hurry", &c);
        assert!(matches!(&actions[..], [Action::Wake(to, _), Action::Info(m)] if to == "step3" && m == "sent to step3"), "{actions:?}");
        let actions = run(&cfg, "team", "mail tests", &c);
        assert!(matches!(&actions[..], [Action::Info(m)] if m.contains("parser done") && m.contains("tests pass")), "{actions:?}");
        // A running team must be cleared before a new one.
        assert!(matches!(&run(&cfg, "team", "a\nb", &c)[..], [Action::Info(m)] if m.contains("/team clear first")));
    }

    #[test]
    fn team_default_layout_spawns_the_five_roles_with_the_goal() {
        let dir = setup("team-default", "gauntlet.agent = true", &[("team.lua", include_str!("../modules/team.lua"))]);
        let cfg = config::load(&dir.join("gauntlet.lua")).unwrap();
        let actions = start_team(&cfg, "default Add a --version flag\nthat prints the crate version", &ctx(&dir), &[]);
        let specs: Vec<&SpawnSpec> = actions.iter().filter_map(|a| if let Action::Spawn(s) = a { Some(&**s) } else { None }).collect();
        let names: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["architect", "scrummaster", "developer", "tester", "e2e"]);
        assert!(specs[4].system.contains("Goal: Add a --version flag\nthat prints the crate version\n1. [architect]"), "{}", specs[4].system);
        assert!(specs[4].system.contains("Your part is step 5: Do your end-to-end tasks from the board"));
        // Only architect starts; the others stay idle until a teammate's mail wakes them.
        assert!(specs[0].prompt.starts_with("Begin your part (step 1)"));
        assert!(specs[1..].iter().all(|s| s.prompt.is_empty()));
        // scrummaster starts on the design; the others on scrummaster's task emails.
        assert!(specs[1].system.contains("You begin when architect emails you"));
        assert!(specs[2..].iter().all(|s| s.system.contains("You begin when scrummaster emails you")));
        assert!(!specs[0].system.contains("You begin when"));
        // Everyone but the scrummaster is told to report state changes to it.
        assert!(specs[2].system.contains("only scrummaster changes it"));
        assert!(!specs[1].system.contains("only scrummaster changes it"));
        // With no team, a bare /team starts the default layout, and architect asks for the goal.
        let actions = start_team(&cfg, "", &ctx(&dir), &[]);
        let specs: Vec<&SpawnSpec> = actions.iter().filter_map(|a| if let Action::Spawn(s) = a { Some(&**s) } else { None }).collect();
        assert_eq!(specs.len(), 5);
        assert!(specs[0].system.contains("Goal: not given yet: architect asks \"user\" what to build"), "{}", specs[0].system);
        assert!(matches!(actions.last(), Some(Action::Info(m)) if m.contains("/team say architect <goal>")));
    }

    #[test]
    fn team_pair_layout_is_a_senior_who_plans_and_a_junior_who_codes() {
        let dir = setup("team-pair", "gauntlet.agent = true", &[("team.lua", include_str!("../modules/team.lua"))]);
        let cfg = config::load(&dir.join("gauntlet.lua")).unwrap();
        let specs = |actions: &[Action]| -> Vec<SpawnSpec> {
            actions.iter().filter_map(|a| if let Action::Spawn(s) = a { Some((**s).clone()) } else { None }).collect()
        };

        // The same form, with the layout picked; only the pair's fields apply.
        take_actions();
        let actions = run(&cfg, "team", "pair Add a flag", &ctx(&dir));
        let [Action::Form(form)] = &actions[..] else { panic!("{actions:?}") };
        let shown: Vec<&str> = form.fields.iter().enumerate().filter(|(i, _)| form.visible(*i)).map(|(_, f)| f.name.as_str()).collect();
        assert_eq!((form.fields[0].shown().as_str(), shown), ("pair", vec!["layout", "senior", "junior"]));

        let actions = start_team(&cfg, "pair Add a flag", &ctx(&dir), &[]);
        let team = specs(&actions);
        let [senior, junior] = &team[..] else { panic!("{actions:?}") };
        assert_eq!((senior.name.as_str(), junior.name.as_str()), ("senior", "junior"));
        // Senior thinks, junior doesn't; only senior starts.
        assert_eq!((senior.reasoning.as_deref(), junior.reasoning.as_deref()), (Some("high"), Some("off")));
        assert!(senior.prompt.starts_with("Begin your part (step 1): Own the design") && junior.prompt.is_empty());
        assert!(junior.system.contains("You begin when senior emails you"), "{}", junior.system);
        // Each gets the pair's way of working and only its own rules; nothing of the scrum team.
        for s in &team {
            assert!(s.system.contains("Goal: Add a flag\n1. [senior]") && s.system.contains("You work as a pair, in a loop"), "{}", s.system);
            assert!(!s.system.contains("Work only on your part") && !s.system.contains("board"), "{}", s.system);
            assert!(s.tools.iter().all(|t| t.name != "read_board"));
        }
        assert!(senior.system.contains("How to work as senior") && !senior.system.contains("How to work as junior"));
        assert!(junior.system.contains("How to work as junior") && !junior.system.contains("How to work as senior"));
        assert!(actions.contains(&Action::Board(None)));

        // Cycling the form's layout starts the other team, whatever was typed; without a goal its first role asks.
        let names = |actions: &[Action]| specs(actions).iter().map(|s| s.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(&start_team(&cfg, "scrum x", &ctx(&dir), &[("layout", 1), ("junior", 2)])), ["senior", "junior-1", "junior-2"]);
        assert_eq!(names(&start_team(&cfg, "pair x", &ctx(&dir), &[("layout", 0)])).len(), 5);
        let actions = start_team(&cfg, "", &ctx(&dir), &[("layout", 1)]);
        assert!(matches!(actions.last(), Some(Action::Info(m)) if m.contains("/team say senior <goal>")), "{actions:?}");

        // gauntlet.team_layout is what a bare /team starts at; team_reasoning beats the layout's levels.
        let config = "gauntlet.agent = true\ngauntlet.team_layout = \"pair\"\ngauntlet.team_reasoning = { senior = \"default\", junior = \"low\" }";
        let dir = setup("team-pair-default", config, &[("team.lua", include_str!("../modules/team.lua"))]);
        let cfg = config::load(&dir.join("gauntlet.lua")).unwrap();
        let levels: Vec<_> = specs(&start_team(&cfg, "", &ctx(&dir), &[])).iter().map(|s| (s.name.clone(), s.reasoning.clone())).collect();
        assert_eq!(levels, [("senior".to_string(), None), ("junior".to_string(), Some("low".to_string()))]);
    }

    #[test]
    fn team_research_layout_works_in_files_and_installs_web_sh() {
        let dir = setup("team-research", "gauntlet.agent = true", &[("team.lua", include_str!("../modules/team.lua"))]);
        std::fs::create_dir_all(dir.join("prompts/team")).unwrap();
        for (name, text) in [
            ("research-lead", include_str!("../prompts/team/research-lead.md")),
            ("researcher", include_str!("../prompts/team/researcher.md")),
            ("research-checker", include_str!("../prompts/team/research-checker.md")),
        ] {
            std::fs::write(dir.join(format!("prompts/team/{name}.md")), text).unwrap();
        }
        let cfg = config::load(&dir.join("gauntlet.lua")).unwrap();
        let specs = |actions: &[Action]| -> Vec<SpawnSpec> {
            actions.iter().filter_map(|a| if let Action::Spawn(s) = a { Some((**s).clone()) } else { None }).collect()
        };

        // The form shows the research roles.
        take_actions();
        let actions = run(&cfg, "team", "research Which TLS crates do post-quantum?", &ctx(&dir));
        let [Action::Form(form)] = &actions[..] else { panic!("{actions:?}") };
        let shown: Vec<&str> = form.fields.iter().enumerate().filter(|(i, _)| form.visible(*i)).map(|(_, f)| f.name.as_str()).collect();
        assert_eq!((form.fields[0].shown().as_str(), shown), ("research", vec!["layout", "lead", "researcher", "checker"]));

        let actions = start_team(&cfg, "research Which TLS crates do post-quantum?", &ctx(&dir), &[("researcher", 2)]);
        let team = specs(&actions);
        let names: Vec<&str> = team.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["lead", "researcher-1", "researcher-2", "checker"]);
        // Lead thinks and starts; researchers wait for lead, the checker for a researcher.
        assert_eq!(team[0].reasoning.as_deref(), Some("high"));
        assert!(team[0].prompt.starts_with("Begin your part (step 1): Own the question") && team[1..].iter().all(|s| s.prompt.is_empty()));
        assert!(team[1].system.contains("You begin when lead emails you") && team[3].system.contains("You begin when researcher emails you"));
        for s in &team {
            assert!(s.system.contains("Goal: Which TLS crates do post-quantum?\n1. [lead]"), "{}", s.system);
            assert!(s.system.contains("The research lives in files under research/") && s.system.contains("research/web.sh search <query>"));
            assert!(!s.system.contains("Work only on your part") && !s.system.contains("board"), "{}", s.system);
        }
        assert!(team[1].system.contains("How to work as researcher") && team[1].system.contains("## Sources") && !team[1].system.contains("How to work as lead"));
        assert!(team[1].system.contains("\"researcher\" = researcher-1, researcher-2"));
        assert!(team[0].system.contains("How to work as lead") && team[3].system.contains("How to work as checker"));
        // The prompt files are read when a team starts: an edit applies to the next one, a missing file is reported.
        std::fs::write(dir.join("prompts/team/research-checker.md"), "Check twice.").unwrap();
        std::fs::remove_file(dir.join("prompts/team/research-lead.md")).unwrap();
        let again = start_team(&cfg, "research q", &ctx(&dir), &[]);
        let edited = specs(&again);
        assert!(edited[2].system.ends_with("Check twice."), "{}", edited[2].system);
        assert!(!edited[0].system.contains("How to work as lead"));
        assert!(again.iter().any(|a| matches!(a, Action::Info(m) if m.contains("research-lead.md, so research-lead starts without"))), "{again:?}");
        std::fs::write(dir.join("prompts/team/research-lead.md"), include_str!("../prompts/team/research-lead.md")).unwrap();

        // web.sh and the folders are there before anyone starts; `text` turns HTML into lines.
        let web = dir.join("research/web.sh");
        assert!(["notes", "sources", "checks"].iter().all(|d| dir.join("research").join(d).is_dir()));
        let mut child = Command::new(&web)
            .arg("text")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("web.sh is executable");
        let html = "<html><head><title>t</title><style>p{}</style></head><body><script>var x = 1;</script>\n<h1>Title</h1><p>One &amp; <a href=\"https://example.com/a\">two</a></p><p>  three  </p></body></html>";
        std::io::Write::write_all(&mut child.stdin.take().unwrap(), html.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "Title\nOne & two <https://example.com/a>\nthree\n");
        let usage = Command::new(&web).output().unwrap();
        assert!(String::from_utf8_lossy(&usage.stdout).contains("web.sh search <query...>"));

        // Without a question, lead asks for one.
        let actions = start_team(&cfg, "research", &ctx(&dir), &[]);
        assert!(specs(&actions)[0].system.contains("Goal: not given yet: lead asks \"user\" what to research"));
        assert!(matches!(actions.last(), Some(Action::Info(m)) if m.contains("/team say lead <goal>")), "{actions:?}");
    }

    #[test]
    fn team_agents_can_have_their_own_models() {
        let config = "gauntlet.agent = true\ngauntlet.team_models = { architect = \"opus-5\", tester = \"sonnet-5\" }";
        let dir = setup("team-models", config, &[("team.lua", include_str!("../modules/team.lua"))]);
        let cfg = config::load(&dir.join("gauntlet.lua")).unwrap();
        let spawned = |actions: &[Action]| -> Vec<(String, Option<String>)> {
            actions.iter().filter_map(|a| if let Action::Spawn(s) = a { Some((s.name.clone(), s.model.clone())) } else { None }).collect()
        };

        // name@model in a plan; steps without one follow the chat's model.
        let actions = run(&cfg, "team", "parser@sonnet-5: Write the parser\nreview@opus-5: Review it\nWrite docs", &ctx(&dir));
        assert_eq!(
            spawned(&actions),
            [("parser".into(), Some("sonnet-5".into())), ("review".into(), Some("opus-5".into())), ("step3".into(), None)]
        );
        assert!(matches!(actions.last(), Some(Action::Info(m)) if m.contains("parser (sonnet-5), review (opus-5), step3")), "{actions:?}");

        // An unknown model stops the whole team before anyone is spawned.
        let actions = run(&cfg, "team", "a@gpt-9: x\nb: y", &ctx(&dir));
        assert!(matches!(&actions[..], [Action::Info(m)] if m.contains("no model called gpt-9") && m.contains("opus-5")), "{actions:?}");

        // gauntlet.team_models sets the default layout's models.
        let actions = start_team(&cfg, "default Add a flag", &ctx(&dir), &[]);
        assert_eq!(
            spawned(&actions),
            [
                ("architect".into(), Some("opus-5".into())),
                ("scrummaster".into(), None),
                ("developer".into(), None),
                ("tester".into(), Some("sonnet-5".into())),
                ("e2e".into(), None)
            ]
        );

        // /team model switches a running agent, everyone, or back to the chat's model.
        let mut c = ctx(&dir);
        c.agents = vec![AgentInfo { name: "tester".into(), status: "idle".into(), model: "sonnet-5".into(), ..Default::default() }];
        assert_eq!(run(&cfg, "team", "model tester opus-5", &c), [Action::Model(Some("tester".into()), Some("opus-5".into()))]);
        assert_eq!(run(&cfg, "team", "model all chat", &c), [Action::Model(None, None)]);
        assert_eq!(run(&cfg, "team", "resume tester", &c), [Action::Resume(Some("tester".into()))]);
        assert_eq!(run(&cfg, "team", "resume", &c), [Action::Resume(None)]);
        assert!(matches!(&run(&cfg, "team", "model all gpt-9", &c)[..], [Action::Info(m)] if m.contains("no model called gpt-9")));
        assert!(matches!(&run(&cfg, "team", "", &c)[..], [Action::Info(m)] if m.contains("tester       idle     sonnet-5")));
    }

    #[test]
    fn team_scrummaster_owns_the_board() {
        let dir = setup("team-board", "gauntlet.agent = true", &[("team.lua", include_str!("../modules/team.lua"))]);
        let cfg = config::load(&dir.join("gauntlet.lua")).unwrap();
        let actions = start_team(&cfg, "default Add a flag", &ctx(&dir), &[]);
        let specs: Vec<&SpawnSpec> = actions.iter().filter_map(|a| if let Action::Spawn(s) = a { Some(&**s) } else { None }).collect();
        let [architect, scrum, developer, ..] = specs[..] else { panic!("{actions:?}") };
        // The Team view gets the (empty) board as soon as the team starts.
        let titles = |b: &[BoardColumn]| b.iter().map(|c| (c.title.clone(), c.items.len())).collect::<Vec<_>>();
        let Some(Action::Board(Some(board))) = actions.iter().find(|a| matches!(a, Action::Board(_))) else { panic!("{actions:?}") };
        assert_eq!(titles(board), [("TODO".into(), 0), ("INPROGRESS".into(), 0), ("BLOCKED".into(), 0), ("DONE".into(), 0)]);
        let tools = |s: &SpawnSpec| s.tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>();

        // Only the scrummaster can change the board; everyone can read it, and the
        // others' board_move just emails the scrummaster (checked below).
        assert_eq!(tools(scrum), ["send_message", "read_inbox", "read_board", "board_add", "board_move"]);
        assert_eq!(tools(developer), ["send_message", "read_inbox", "read_board", "board_move"]);
        assert_eq!(call_tool(architect, "read_board", "{}"), "the board is empty (mode: follow)");

        assert_eq!(call_tool(scrum, "board_add", r#"{"title":"Parse the flag","owner":"developer","points":3}"#), "added #1 [developer] Parse the flag (3 pts)");
        assert!(call_tool(scrum, "board_add", r#"{"title":"x","owner":"tester"}"#).starts_with("error: points must be"));
        assert!(call_tool(scrum, "board_add", r#"{"title":"x","owner":"tester","points":0}"#).starts_with("error: points must be"));
        assert_eq!(call_tool(scrum, "board_add", r#"{"title":"Test it","owner":"tester","points":2,"details":"tests/flag.rs"}"#), "added #2 [tester] Test it (2 pts)");
        take_actions();
        assert_eq!(
            call_tool(developer, "board_move", r##"{"id":"#1","state":"in progress","note":"on it"}"##),
            "reported #1 → INPROGRESS to scrummaster, who updates the board; now do #1 with your tools (write/edit the files, build or test with bash), and report DONE only after that"
        );
        let mailed = take_actions();
        assert!(matches!(&mailed[..], [Action::Wake(to, text)] if to == "scrummaster" && text.contains("from developer") && text.contains("#1 → INPROGRESS: on it")), "{mailed:?}");
        assert_eq!(call_tool(developer, "board_move", r#"{"id":2,"state":"TODO"}"#), "#2 is already TODO on the board");
        assert!(call_tool(developer, "board_move", r#"{"id":9,"state":"DONE"}"#).starts_with("error: unknown task #9"));
        assert!(call_tool(developer, "board_move", r#"{"id":1,"state":"SHIPPED"}"#).starts_with("error: state must be one of TODO"));
        assert!(take_actions().is_empty());
        assert_eq!(call_tool(scrum, "board_move", r#"{"id":1,"state":"in progress"}"#), "#1 TODO → INPROGRESS (0/5 points done)");
        assert_eq!(call_tool(scrum, "board_move", r##"{"id":"#2","state":"BLOCKED","note":"waiting for #1"}"##), "#2 TODO → BLOCKED (0/5 points done)");
        assert_eq!(call_tool(scrum, "board_move", r#"{"id":1,"state":"DONE","note":"src/flag.rs","points":5}"#), "#1 INPROGRESS → DONE (5/7 points done)");
        // Every change re-sends the board; the last one has #2 blocked and #1 done.
        let shown = take_actions();
        let Some(Action::Board(Some(board))) = shown.iter().rev().find(|a| matches!(a, Action::Board(_))) else { panic!("{shown:?}") };
        assert_eq!(titles(board), [("TODO".into(), 0), ("INPROGRESS".into(), 0), ("BLOCKED".into(), 1), ("DONE".into(), 1)]);
        assert_eq!(board[2].items, ["#2 Test it\ntester · 2 pts — waiting for #1"]);
        // ... and the story points done so far as the progress bar, timed from the team's start.
        let Some(Action::Progress(Some(p))) = shown.last() else { panic!("{shown:?}") };
        assert_eq!((p.done, p.total, p.unit.as_str(), p.finished), (5, 7, "story points", None));
        let started = p.started.expect("the team's start time");
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
        assert!((started - now).abs() < 60, "{started}");
        assert_eq!(shown.iter().filter(|a| matches!(a, Action::Board(_))).count(), 3);
        // The timer shows from the start, before there are any tasks.
        assert!(actions.iter().any(|a| matches!(a, Action::Progress(Some(p)) if p.total == 0 && p.started == Some(started))), "{actions:?}");
        // All points done stops the clock; new work starts it again.
        call_tool(scrum, "board_move", r#"{"id":2,"state":"DONE"}"#);
        let done = take_actions();
        let Some(Action::Progress(Some(p))) = done.last() else { panic!("{done:?}") };
        assert_eq!((p.done, p.total, p.started), (7, 7, Some(started)));
        assert!(p.finished.is_some_and(|f| f >= started));
        call_tool(scrum, "board_move", r#"{"id":2,"state":"BLOCKED","note":"waiting for #1"}"#);
        let reopened = take_actions();
        assert!(matches!(reopened.last(), Some(Action::Progress(Some(p))) if p.finished.is_none() && p.started == Some(started)), "{reopened:?}");

        // Bad input comes back as an error, not a change.
        assert!(call_tool(scrum, "board_move", r#"{"id":9,"state":"DONE"}"#).starts_with("error: unknown task #9"));
        assert!(call_tool(scrum, "board_move", r#"{"id":1,"state":"SHIPPED"}"#).starts_with("error: state must be one of TODO"));
        assert!(call_tool(scrum, "board_add", r#"{"title":"x","owner":"bob"}"#).starts_with("error: owner must be a teammate"));
        assert!(call_tool(scrum, "board_add", r#"{"title":"x","owner":"scrummaster"}"#).starts_with("error: owner must be a teammate"));

        // Another agent reads the persisted board.
        let board = call_tool(developer, "read_board", "{}");
        assert!(board.contains("BLOCKED (1)\n  #2 [tester] Test it (2 pts) — waiting for #1"), "{board}");
        assert!(board.contains("DONE (1)\n  #1 [developer] Parse the flag (5 pts) — src/flag.rs"), "{board}");
        assert!(board.contains("story points: 5/7 done"), "{board}");
        assert!(board.contains("TODO (0)\nINPROGRESS (0)"), "{board}");

        // The user sees it too, with counts in /team; /team clear archives it.
        let mut c = ctx(&dir);
        c.agents = vec![AgentInfo { name: "scrummaster".into(), status: "idle".into(), model: "local".into(), ..Default::default() }];
        assert!(matches!(&run(&cfg, "team", "board", &c)[..], [Action::Info(m)] if m.contains("#2 [tester] Test it")));
        assert!(matches!(&run(&cfg, "team", "", &c)[..], [Action::Info(m)] if m.contains("board: 0 todo · 0 inprogress · 1 blocked · 1 done · 5/7 points")));
        let cleared = run(&cfg, "team", "clear", &c);
        assert!(cleared.contains(&Action::Board(None)) && cleared.contains(&Action::Progress(None)), "{cleared:?}");
        assert!(!dir.join("data/team/board.json").exists());
        assert!(std::fs::read_dir(dir.join("data/team")).unwrap().any(|e| e.unwrap().file_name().to_string_lossy().starts_with("board-")));
        assert_eq!(call_tool(developer, "read_board", "{}"), "the board is empty");
    }

    #[test]
    fn team_members_cannot_report_work_they_did_not_do() {
        let dir = setup("team-claims", "gauntlet.agent = true", &[("team.lua", include_str!("../modules/team.lua"))]);
        let cfg = config::load(&dir.join("gauntlet.lua")).unwrap();
        let actions = start_team(&cfg, "default Add a flag", &ctx(&dir), &[]);
        let specs: Vec<&SpawnSpec> = actions.iter().filter_map(|a| if let Action::Spawn(s) = a { Some(&**s) } else { None }).collect();
        let [_, scrum, developer, tester, _] = specs[..] else { panic!("{actions:?}") };
        for (title, owner) in [("Maze", "developer"), ("Ghosts", "developer"), ("Food", "developer"), ("Tests", "tester")] {
            call_tool(scrum, "board_add", &format!(r#"{{"title":"{title}","owner":"{owner}","points":1}}"#));
        }
        take_actions();
        let done = |id: u32, changes, commands| {
            let t = developer.tools.iter().find(|t| t.name == "board_move").unwrap();
            let call = crate::client::ToolCall { id: "1".into(), name: "board_move".into(), arguments: format!(r#"{{"id":{id},"state":"DONE"}}"#), result: None };
            crate::convo::call_handler_with(&developer.lua, t.handler.as_ref().unwrap(), &call, Some(crate::convo::Work { changes, commands }))
        };
        let mail = |spec: &SpawnSpec, subject: &str, body: &str| {
            call_tool(spec, "send_message", &serde_json::json!({ "to": "scrummaster", "subject": subject, "body": body }).to_string())
        };

        // Nothing done: neither board_move nor an email gets through.
        assert!(done(1, 0, 0).starts_with("error: #1 isn't done"));
        for body in ["I've completed task #1: the maze is now implemented.\n\nNext, I'll start task #2.", "✅ Task #1: maze set up", "All 3 tasks are now complete!", "Task 2 is finished"] {
            let reply = mail(developer, "Status", body);
            assert!(reply.starts_with("error: not sent"), "{body}: {reply}");
        }
        let queued = take_actions();
        assert!(matches!(&queued[..], [Action::Info(m)] if m.contains("developer keeps reporting tasks as done")), "{queued:?}");

        // Ordinary mail does.
        for body in ["Starting #1 now", "I'll tell you when #1 is done", "#1 isn't done yet", "Is #4 done?", "Which crate should I use for src/maze.rs?"] {
            assert_eq!(mail(developer, "Question", body), "sent to scrummaster", "{body}");
        }
        assert_eq!(mail(tester, "Go?", "Is #1 complete?"), "sent to scrummaster");
        take_actions();

        // Real work earns one DONE, with the counts for the scrummaster.
        let reply = done(1, 2, 1);
        assert!(reply.starts_with("reported #1 → DONE") && reply.contains("your next task is #2 Ghosts"), "{reply}");
        assert!(matches!(&take_actions()[..], [Action::Wake(to, text)] if to == "scrummaster" && text.contains("2 file changes, 1 successful commands")));
        assert!(done(1, 2, 1).starts_with("you already reported #1 as DONE"));
        assert!(done(2, 2, 1).starts_with("error: #2 isn't done"));
        assert!(done(4, 3, 1).starts_with("error: #4 is tester's task"));
        assert_eq!(mail(developer, "Maze", "#1 is done, see src/maze.rs"), "sent to scrummaster");
        assert!(done(2, 2, 2).starts_with("reported #2 → DONE"));

        // Reopened by the scrummaster: it has to be earned again.
        call_tool(scrum, "board_move", r#"{"id":1,"state":"DONE"}"#);
        assert!(done(1, 2, 2).starts_with("#1 is already DONE"));
        call_tool(scrum, "board_move", r#"{"id":1,"state":"TODO"}"#);
        assert!(done(1, 2, 2).starts_with("error: #1 isn't done"));
        assert!(done(1, 3, 2).contains("your next task is #3 Food"));
        // Plan mode counts nothing (call_tool passes no work), so it isn't checked.
        assert!(call_tool(developer, "board_move", r#"{"id":3,"state":"DONE"}"#).ends_with("that was your last task"));
        take_actions();
    }

    #[test]
    fn team_form_sets_how_many_of_each_role() {
        let config = "gauntlet.agent = true\ngauntlet.team_counts = { tester = 2 }";
        let dir = setup("team-counts", config, &[("team.lua", include_str!("../modules/team.lua"))]);
        let cfg = config::load(&dir.join("gauntlet.lua")).unwrap();

        // The form: the layout, and one field per role with the config's defaults and limits.
        let actions = run(&cfg, "team", "default Add a flag", &ctx(&dir));
        let [Action::Form(form)] = &actions[..] else { panic!("{actions:?}") };
        let fields: Vec<_> = form.fields.iter().enumerate().filter(|(i, _)| form.visible(*i)).map(|(_, f)| (f.name.as_str(), f.value, f.min, f.max)).collect();
        assert_eq!(
            fields,
            [("layout", 0, 0, 2), ("architect", 1, 1, 1), ("scrummaster", 1, 0, 1), ("developer", 1, 0, 8), ("tester", 2, 0, 8), ("e2e", 1, 0, 8), ("board", 0, 0, 2)] // board: follow
        );

        // 4 developers, no scrummaster, no e2e (and a architect count past its max is clamped).
        let actions = start_team(&cfg, "default Add a flag", &ctx(&dir), &[("architect", 5), ("scrummaster", 0), ("developer", 4), ("tester", 1), ("e2e", 0)]);
        let specs: Vec<&SpawnSpec> = actions.iter().filter_map(|a| if let Action::Spawn(s) = a { Some(&**s) } else { None }).collect();
        let names: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["architect", "developer-1", "developer-2", "developer-3", "developer-4", "tester"]);
        // Without a scrummaster, whoever waited for it waits for the architect; there's no board.
        assert!(specs[1..].iter().all(|s| s.system.contains("You begin when architect emails you")), "{}", specs[1].system);
        assert!(actions.contains(&Action::Board(None)));
        assert!(specs.iter().all(|s| s.tools.iter().all(|t| t.name != "read_board")));
        // One plan line per role, listing its members; groups explained.
        let system = &specs[2].system;
        assert!(system.contains("2. [developer-1, developer-2, developer-3, developer-4] Implement"), "{system}");
        assert!(system.contains("3. [tester] Do your tasks"), "{system}");
        assert!(system.contains("Groups: \"developer\" = developer-1, developer-2, developer-3, developer-4"), "{system}");
        assert!(system.contains("You're one of 4 developers"), "{system}");
        assert!(!specs[0].system.contains("You're one of"));

        // Mail to the role reaches every member (not the sender).
        take_actions();
        assert_eq!(call_tool(specs[0], "send_message", r#"{"to":"developer","subject":"design","body":"see DESIGN"}"#), "sent to 4 teammates");
        let woken: Vec<String> = take_actions().into_iter().filter_map(|a| if let Action::Wake(n, _) = a { Some(n) } else { None }).collect();
        assert_eq!(woken, ["developer-1", "developer-2", "developer-3", "developer-4"]);
        assert!(call_tool(specs[3], "read_inbox", "{}").contains("architect → developer: design"));
        assert_eq!(call_tool(specs[5], "read_inbox", "{}"), "no mail yet");
        assert_eq!(call_tool(specs[1], "send_message", r#"{"to":"developer","subject":"split","body":"I take src/a"}"#), "sent to 3 teammates");
        assert!(call_tool(specs[0], "send_message", r#"{"to":"coder","subject":"s","body":"b"}"#).contains("developer-4, tester, developer"));
    }

    #[test]
    fn team_form_picks_a_model_for_each_member() {
        let config = "gauntlet.agent = true\ngauntlet.team_models = { architect = \"opus-5\" }\ngauntlet.team_reasoning = { tester = \"high\" }";
        let dir = setup("team-member-models", config, &[("team.lua", include_str!("../modules/team.lua"))]);
        let cfg = config::load(&dir.join("gauntlet.lua")).unwrap();

        // After the counts, a form with every member: the chat's model or one of gauntlet.models.
        take_actions();
        let actions = run(&cfg, "team", "default x", &ctx(&dir));
        let [Action::Form(counts)] = &actions[..] else { panic!("{actions:?}") };
        let mut counts = (**counts).clone();
        counts.fields.iter_mut().find(|f| f.name == "developer").unwrap().value = 3;
        counts.submit().unwrap();
        let queued = take_actions();
        let [Action::Form(models)] = &queued[..] else { panic!("{queued:?}") };
        let rows: Vec<_> = models.fields.iter().filter(|f| !f.name.ends_with(":reasoning")).map(|f| (f.name.as_str(), f.shown())).collect();
        assert_eq!(
            rows,
            [
                ("architect", "opus-5".to_string()), // gauntlet.team_models
                ("scrummaster", "chat's model".into()),
                ("developer-1", "chat's model".into()),
                ("developer-2", "chat's model".into()),
                ("developer-3", "chat's model".into()),
                ("tester", "chat's model".into()),
                ("e2e", "chat's model".into()),
            ]
        );
        assert_eq!(models.fields[0].choices, ["chat's model", "local", "opus-5", "sonnet-5"]);
        // Each member's model is followed by its reasoning level (gauntlet.team_reasoning, else default).
        assert_eq!(models.fields.len(), 14);
        assert_eq!((models.fields[1].name.as_str(), models.fields[1].label.as_str()), ("architect:reasoning", "  reasoning"));
        assert_eq!(models.fields[1].choices, ["default", "off", "low", "high"]);
        assert_eq!(models.fields[1].shown(), "default");
        assert_eq!(models.fields.iter().find(|f| f.name == "tester:reasoning").unwrap().shown(), "high");

        // Each member gets its own pick; "chat's model" means none of its own.
        let picks = [("architect", "chat's model"), ("developer-1", "opus-5"), ("developer-3", "sonnet-5"), ("developer-1:reasoning", "off")];
        let actions = start_team_with(&cfg, "default x", &ctx(&dir), &[("developer", 3)], &picks);
        let reasoning: Vec<(String, Option<String>)> =
            actions.iter().filter_map(|a| if let Action::Spawn(s) = a { Some((s.name.clone(), s.reasoning.clone())) } else { None }).collect();
        let level = |n: &str| reasoning.iter().find(|(name, _)| name == n).unwrap().1.clone();
        assert_eq!(level("developer-1").as_deref(), Some("off"));
        assert_eq!(level("tester").as_deref(), Some("high"));
        assert_eq!(level("architect"), None);
        let spawned: Vec<(String, Option<String>)> =
            actions.iter().filter_map(|a| if let Action::Spawn(s) = a { Some((s.name.clone(), s.model.clone())) } else { None }).collect();
        let model = |n: &str| spawned.iter().find(|(name, _)| name == n).unwrap().1.clone();
        assert_eq!(model("architect"), None);
        assert_eq!(model("developer-1").as_deref(), Some("opus-5"));
        assert_eq!(model("developer-2"), None);
        assert_eq!(model("developer-3").as_deref(), Some("sonnet-5"));
        assert!(matches!(actions.last(), Some(Action::Info(m)) if m.contains("developer-1 (opus-5), developer-2, developer-3 (sonnet-5)")), "{actions:?}");

        // With a single model only the reasoning levels are asked.
        let mut one = ctx(&dir);
        one.models = vec!["local".into()];
        // (A configured model that isn't there stops the team, as it should.)
        let actions = start_team(&cfg, "default x", &one, &[]);
        assert!(matches!(&actions[..], [Action::Info(m)] if m.contains("no model called opus-5")), "{actions:?}");
        let plain = setup("team-one-model", "gauntlet.agent = true", &[("team.lua", include_str!("../modules/team.lua"))]);
        let plain_cfg = config::load(&plain.join("gauntlet.lua")).unwrap();
        let mut one = ctx(&plain);
        one.models = vec!["local".into()];
        take_actions();
        let actions = run(&plain_cfg, "team", "default x", &one);
        let [Action::Form(counts)] = &actions[..] else { panic!("{actions:?}") };
        counts.submit().unwrap();
        let queued = take_actions();
        let [Action::Form(levels)] = &queued[..] else { panic!("{queued:?}") };
        assert!(levels.fields.iter().all(|f| f.name.ends_with(":reasoning")), "{:?}", levels.fields);
        assert_eq!(levels.fields[0].label, "architect");
        let actions = start_team_with(&plain_cfg, "default x", &one, &[], &[("e2e:reasoning", "low")]);
        assert!(actions.iter().any(|a| matches!(a, Action::Spawn(s) if s.name == "e2e" && s.reasoning.as_deref() == Some("low") && s.model.is_none())), "{actions:?}");
    }

    /// `root` and what goes with it need the `workspace` permission.
    #[test]
    fn places_need_permission_and_are_checked() {
        let module = |needs: &str, body: &str| {
            let dir = setup("place", "gauntlet.agent = true", &[("m.lua", &format!("{needs}\ngauntlet.command(\"m\", {{ run = function(_, app) {body} end }})"))]);
            let cfg = config::load(&dir.join("gauntlet.lua")).unwrap();
            cfg.commands[0].run(&cfg.lua, "", &ctx(&dir))
        };
        let spawn = r#"app.spawn("a", { root = "/tmp", writable = { "/w" }, env = { B = "2", A = "it's" }, reads = "project" })"#;
        let place = Place { root: "/tmp".into(), writable: vec!["/w".into()], env: vec![("A".into(), "it's".into()), ("B".into(), "2".into())], confined: true };
        let actions = module("--! needs: workspace", spawn).unwrap();
        assert!(matches!(&actions[..], [Action::Spawn(s)] if s.place.as_ref() == Some(&place)), "{actions:?}");
        assert!(module("", spawn).unwrap_err().contains("needs: workspace"));
        assert!(module("", r#"app.bash("ls", { root = "/tmp", done = print })"#).unwrap_err().contains("needs: workspace"));
        for (opts, why) in [(r#"reads = "project""#, "needs `root`"), (r#"root = "/tmp", env = { ["A=B;x"] = "1" }"#, "bad variable name"), (r#"root = "/tmp", reads = "all""#, "can only be")] {
            let e = module("--! needs: workspace", &format!(r#"app.spawn("a", {{ {opts} }})"#)).unwrap_err();
            assert!(e.contains(why), "{e}");
        }
        // Values reach bash as they are.
        let script = crate::agent::with_env("printf %s \"$A$B\"", &place.env);
        assert_eq!(Command::new("bash").args(["-c", &script]).output().unwrap().stdout, b"it's2");
    }

    /// The shipped `modules/benchmark.lua`, driven like the event loop would:
    /// a run's agent works, goes idle, the result is checked and recorded.
    #[test]
    fn benchmark_module_runs_checks_and_reports() {
        let def = r#"return { description = "a toy", prompt = "build it", check = "toy.sh", minutes = 1, cost = 2,
            checks = { { key = "build", points = 30 }, { key = "plays", points = 10 } },
            variants = { { name = "solo", model = "local" }, { name = "team", model = "local", team = { models = { architect = "opus-5" } } }, { name = "gone", model = "nope" },
                { name = "pair", model = "local", team = { layout = "pair", models = { architect = "nope" } } } } }"#;
        let dir = setup(
            "benchmark",
            "gauntlet.agent = true\ngauntlet.benchmark_dir = gauntlet.config_dir .. '/out'\ngauntlet.models = { 'local', { model = 'opus-5', price = { input = 1, output = 1 } } }",
            &[("benchmark.lua", include_str!("../modules/benchmark.lua")), ("team.lua", include_str!("../modules/team.lua"))],
        );
        std::fs::create_dir_all(dir.join("benchmark")).unwrap();
        std::fs::write(dir.join("benchmark/toy.lua"), def).unwrap();
        std::fs::write(dir.join("benchmark/toy.sh"), "echo @build=1").unwrap();
        std::fs::write(dir.join("benchmark/evil.lua"), "os.remove('x') return {}").unwrap();
        let cfg = config::load(&dir.join("gauntlet.lua")).unwrap();
        take_actions();

        // The form: local variants on, paid ones off, unknown models left out.
        let actions = run(&cfg, "benchmark", "toy", &ctx(&dir));
        let [Action::Info(missing), Action::Form(form)] = &actions[..] else { panic!("{actions:?}") };
        assert!(missing.ends_with("gone"), "{missing}");
        let shown: Vec<_> = form.fields.iter().map(|f| (f.name.as_str(), f.shown())).collect();
        // (The pair has no architect, so that model being unknown doesn't matter.)
        assert_eq!(shown[..3], [("solo", "run".to_string()), ("team", "skip".to_string()), ("pair", "run".to_string())]);
        // Definitions are data: they can't call anything.
        let e = cfg.commands.iter().find(|c| c.name == "benchmark").unwrap().run(&cfg.lua, "evil", &ctx(&dir)).unwrap_err();
        assert!(e.contains("os"), "{e}");
        take_actions();

        let actions = run(&cfg, "benchmark", "toy solo team", &ctx(&dir));
        let Some(Action::Every(timer)) = actions.first() else { panic!("{actions:?}") };
        let mut app = ctx(&dir);
        let tick = |app: &Context| (timer.tick(app).unwrap(), take_actions());
        let agent = |status: &str, cost: f64| AgentInfo { name: "solo".into(), status: status.into(), model: "local".into(), usage: AgentUsage { requests: 3, prompt: 1000, completion: 500, cost, ..Default::default() }, ..Default::default() };

        let (_, actions) = tick(&app);
        let Some(Action::Spawn(spec)) = actions.first() else { panic!("{actions:?}") };
        let place = spec.place.clone().unwrap();
        assert!(place.confined && place.root.starts_with(dir.join("out/runs/toy")) && place.root.join(".git").is_dir());
        assert_eq!((spec.prompt.as_str(), spec.model.as_deref()), ("build it", Some("local")));
        std::fs::create_dir_all(place.root.join("target")).unwrap();

        assert!(spec.max_tokens.is_some());

        // A reply cut off at the token limit isn't the end: it's told to go on.
        app.agents = vec![AgentInfo { silent: true, ..agent("idle", 0.0) }];
        assert!(matches!(&tick(&app).1[..], [Action::Wake(_, m)] if m.contains("was empty")));
        app.agents = vec![AgentInfo { cut: true, ..agent("idle", 0.0) }];
        assert!(matches!(&tick(&app).1[..], [Action::Wake(n, _)] if n == "solo"));

        // It ends only after several idle looks in a row.
        app.agents = vec![agent("working", 0.0)];
        assert!(tick(&app).1.is_empty());
        app.agents = vec![agent("idle", 0.0)];
        for _ in 0..3 {
            assert!(tick(&app).1.is_empty());
        }
        let (_, actions) = tick(&app);
        let Some(Action::Bash(check)) = actions.iter().find(|a| matches!(a, Action::Bash(_))) else { panic!("{actions:?}") };
        assert!(matches!(&actions[0], Action::SaveAgent(n, p) if n == "solo" && p.starts_with(dir.join("out/runs/toy"))), "{actions:?}");
        assert!(actions.contains(&Action::Dismiss) && check.command.ends_with("echo @build=1") && check.place.root == place.root);
        app.agents.clear();
        assert!(tick(&app).1.is_empty(), "waits for the check");
        check.finish("exit code 0\n@build=1\n@lines=12").unwrap();
        let (_, actions) = tick(&app);
        assert!(matches!(&actions[..], [Action::Info(m)] if m.contains("solo: score 75")), "{actions:?}");
        assert!(!place.root.join("target").exists());

        // The team: every role spawned in one place; the cost limit ends it.
        let (_, actions) = tick(&app);
        let team: Vec<&SpawnSpec> = actions.iter().filter_map(|a| if let Action::Spawn(s) = a { Some(&**s) } else { None }).collect();
        assert_eq!(team.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["architect", "scrummaster", "developer", "tester", "e2e"]);
        assert_eq!((team[0].model.as_deref(), team[2].model.as_deref()), (Some("opus-5"), Some("local")));
        assert!(team.iter().all(|s| s.max_tokens.is_some() && s.place.is_some() && s.place == team[0].place) && team[0].system.contains("Goal: build it"));
        app.agents = vec![agent("working", 2.5)];
        let (_, actions) = tick(&app);
        let Some(Action::Bash(check)) = actions.iter().find(|a| matches!(a, Action::Bash(_))) else { panic!("{actions:?}") };
        check.finish("exit code 1").unwrap();
        app.agents.clear();
        tick(&app);
        let (more, actions) = tick(&app);
        assert!(!more);
        let Some(Action::Info(report)) = actions.last() else { panic!("{actions:?}") };
        let rows: Vec<&str> = report.lines().collect();
        assert!(rows[0].contains("toy finished") && rows[3].starts_with("solo") && rows[3].ends_with("done; missed: plays"), "{report}");
        assert!(rows[4].starts_with("team") && rows[4].contains("$2.50") && rows[4].contains("cost limit; missed: build, plays"), "{report}");
        assert!(matches!(&run(&cfg, "benchmark", "status", &app)[..], [Action::Info(m)] if m == "no benchmark is running"));

        // A perfect run (no failed_checks), and runs the server broke.
        let file = dir.join("out/runs/toy/results.jsonl");
        let line = |variant: &str, score: u32, rest: &str| format!(r#"{{"variant":"{variant}","outcome":"done","score":{score},"seconds":5,"tokens":1,"cost":0,"unpriced":0,"lines":1{rest}}}"#);
        let lines = [line("a", 100, ""), line("a", 0, r#","invalid":true"#), line("b", 0, r#","invalid":true"#)];
        std::fs::write(&file, lines.join("\n")).unwrap();
        let actions = run(&cfg, "benchmark", "report toy", &app);
        let Some(Action::Info(report)) = actions.last() else { panic!("{actions:?}") };
        let rows: Vec<&str> = report.lines().collect();
        assert!(rows[2].starts_with('a') && rows[2].contains(" 100 ") && rows[2].ends_with("done (+1 invalid)"), "{report}");
        assert!(rows[3].starts_with('b') && rows[3].ends_with("invalid: done"), "{report}");

        // A variant picks the team's layout.
        let actions = run(&cfg, "benchmark", "toy pair", &ctx(&dir));
        let Some(Action::Every(timer)) = actions.first() else { panic!("{actions:?}") };
        timer.tick(&app).unwrap();
        let specs: Vec<_> = take_actions().into_iter().filter_map(|a| if let Action::Spawn(s) = a { Some(s) } else { None }).collect();
        // Stopping cleans up: no temp directory is left behind.
        let tmp = specs[0].place.as_ref().unwrap().env.iter().find(|(k, _)| k == "TMPDIR").unwrap().1.clone();
        assert!(Path::new(&tmp).is_dir());
        run(&cfg, "benchmark", "stop", &app);
        assert!(!timer.tick(&app).unwrap() && !Path::new(&tmp).exists());
        take_actions();
        let levels: Vec<_> = specs.into_iter().map(|s| (s.name, s.reasoning)).collect();
        assert_eq!(levels, [("senior".to_string(), Some("high".to_string())), ("junior".to_string(), Some("off".to_string()))]);
    }

    /// The shipped benchmarks load, and their checks and variants make sense.
    #[test]
    fn shipped_benchmarks_are_valid() {
        let lua = Lua::new();
        let def: Table = lua.load(format!("local _ENV = {{}}; {}", include_str!("../benchmark/pacman.lua"))).eval().unwrap();
        let script = include_str!("../benchmark/pacman.sh");
        let mut total = 0;
        for c in def.get::<Table>("checks").unwrap().sequence_values::<Table>() {
            let c = c.unwrap();
            total += c.get::<i64>("points").unwrap();
            let key: String = c.get("key").unwrap();
            assert!(script.contains(&format!("say {key} 1")), "pacman.sh never reports {key}");
        }
        assert_eq!(total, 100);
        let names: Vec<String> = def.get::<Table>("variants").unwrap().sequence_values::<Table>().map(|v| v.unwrap().get("name").unwrap()).collect();
        assert!(names.iter().enumerate().all(|(i, n)| !names[..i].contains(n)), "{names:?}");
        for v in def.get::<Table>("variants").unwrap().sequence_values::<Table>().filter_map(|v| v.unwrap().get::<Option<Table>>("team").unwrap()) {
            let layout: Option<String> = v.get("layout").unwrap();
            let roles: &[&str] = match layout.as_deref() {
                None | Some("scrum") => &["architect", "scrummaster", "developer", "tester", "e2e"],
                Some("pair") => &["senior", "junior"],
                Some(other) => panic!("no layout {other}"),
            };
            for role in v.get::<Option<std::collections::HashMap<String, String>>>("models").unwrap().unwrap_or_default().keys() {
                assert!(roles.contains(&role.as_str()), "{role}");
            }
        }
    }

    #[test]
    fn spawn_takes_a_reasoning_level() {
        let lua = Lua::new();
        let spawn = |opts: &str| {
            let opts: Table = lua.load(opts).eval().unwrap();
            spawn_spec(&lua, "a".into(), Some(opts), false)
        };
        let level = |opts: &str| match spawn(opts).unwrap() {
            Action::Spawn(s) => s.reasoning,
            other => panic!("{other:?}"),
        };
        assert_eq!(level("{}"), None);
        assert_eq!(level("{ reasoning = 'default' }"), None);
        assert_eq!(level("{ reasoning = 'high' }").as_deref(), Some("high"));
        assert!(spawn("{ reasoning = 'max' }").unwrap_err().to_string().contains("reasoning must be"));

        use crate::client::reasoning_extra;
        // Never both on llama.cpp: Qwen's templates raise on enable_thinking=false with an effort.
        assert_eq!(reasoning_extra("off", true), serde_json::json!({ "chat_template_kwargs": { "enable_thinking": false } }));
        assert_eq!(reasoning_extra("high", true), serde_json::json!({ "chat_template_kwargs": { "reasoning_effort": "high" } }));
        assert_eq!(reasoning_extra("low", false), serde_json::json!({ "reasoning_effort": "low" }));
        assert!(spawn("{ reasoning = 'medium' }").is_err());
        assert_eq!(reasoning_extra("off", false)["reasoning_effort"], "none");
    }

    #[test]
    fn team_board_mode_is_chosen_in_the_form() {
        let config = "gauntlet.agent = true\ngauntlet.team_board = \"strict\"";
        let dir = setup("team-board-mode", config, &[("team.lua", include_str!("../modules/team.lua"))]);
        let cfg = config::load(&dir.join("gauntlet.lua")).unwrap();
        let specs = |actions: &[Action]| -> Vec<SpawnSpec> {
            actions.iter().filter_map(|a| if let Action::Spawn(s) = a { Some((**s).clone()) } else { None }).collect()
        };

        // The form's last field: follow / strict / ignore, defaulting to gauntlet.team_board.
        take_actions();
        let actions = run(&cfg, "team", "default x", &ctx(&dir));
        let [Action::Form(form)] = &actions[..] else { panic!("{actions:?}") };
        let board = form.fields.last().unwrap();
        assert_eq!((board.name.as_str(), board.choices.clone(), board.shown()), ("board", vec!["follow".into(), "strict".into(), "ignore".into()], "strict".into()));

        // strict: members get the strict rule, the scrummaster its side of it, the architect nothing.
        let actions = start_team(&cfg, "default x", &ctx(&dir), &[("developer", 2)]);
        let team = specs(&actions);
        let by = |n: &str| team.iter().find(|s| s.name == n).unwrap().system.clone();
        for member in ["developer-1", "developer-2", "tester", "e2e"] {
            assert!(by(member).contains("Board mode: strict. Work only on tasks assigned to you"), "{member}");
        }
        assert!(by("scrummaster").contains("Board mode: strict. Members do nothing but their board tasks"));
        // Strict drops the general "discuss details directly" advice, which would contradict it.
        assert!(!by("tester").contains("directly with the teammate concerned"));
        assert!(!by("architect").contains("Board mode"));
        assert!(matches!(actions.last(), Some(Action::Info(m)) if m.contains("· board: strict")), "{actions:?}");
        assert_eq!(call_tool(&team[0], "read_board", "{}"), "the board is empty (mode: strict)");

        // ignore (the third choice).
        let team = specs(&start_team(&cfg, "default x", &ctx(&dir), &[("board", 2)]));
        assert!(team.iter().find(|s| s.name == "developer").unwrap().system.contains("Board mode: ignore"));

        // No scrummaster, no board, no mode; hand-written plans have none either.
        let team = specs(&start_team(&cfg, "default x", &ctx(&dir), &[("scrummaster", 0)]));
        assert!(team.iter().all(|s| !s.system.contains("Board mode")));
        let team = specs(&run(&cfg, "team", "scrummaster: run it\ndev: build it", &ctx(&dir)));
        assert!(team.iter().all(|s| !s.system.contains("Board mode")));
    }

    #[test]
    fn unapproved_modules_ask_first_and_then_run_restricted() {
        let code = "--! needs: files\ngauntlet.command(\"peek\", { run = function(_, app) app.info(type(io) .. \" \" .. tostring(pcall(function() return gauntlet.exec end))) end })";
        let dir = setup("approve", "", &[("peek.lua", code)]);
        let approvals = dir.join("approvals.json");
        crate::permissions::approvals_file_for_tests(approvals.clone());
        let cfg = config::load(&dir.join("gauntlet.lua")).unwrap();
        assert!(!cfg.modules[0].approved);
        assert!(cfg.commands[0].description.contains("needs your approval first (files)"));
        // The placeholder asks; choosing allow emits the approval.
        take_actions();
        let actions = run(&cfg, "peek", "", &ctx(&dir));
        let [Action::Form(form)] = &actions[..] else { panic!("{actions:?}") };
        assert!(form.fields[0].hint.contains("files"));
        let mut form = (**form).clone();
        form.fields[0].value = 1; // allow
        form.submit().unwrap();
        let [Action::ApproveModule(file, hash, needs)] = &take_actions()[..] else { panic!() };
        assert_eq!(needs, &["files"]);
        crate::permissions::approve(file, hash, needs).unwrap();
        // Approved: it runs, with io (asked for) but not gauntlet.exec (not asked for).
        let cfg = config::load(&dir.join("gauntlet.lua")).unwrap();
        assert!(cfg.modules[0].approved);
        let actions = run(&cfg, "peek", "", &ctx(&dir));
        assert!(matches!(&actions[..], [Action::Info(m)] if m == "table false"), "{actions:?}");
        // Changing the module asks again.
        std::fs::write(dir.join("modules/peek.lua"), format!("{code}\n-- changed")).unwrap();
        assert!(!config::load(&dir.join("gauntlet.lua")).unwrap().modules[0].approved);
    }

    #[test]
    fn restricted_modules_cant_reach_files_or_programs() {
        let code = "gauntlet.command(\"try\", { run = function(_, app) app.info(type(io) .. type(os.execute) .. type(require)) ; gauntlet.exec({ \"true\" }) end })";
        let dir = setup("restricted", "", &[("try.lua", code)]);
        let cfg = config::load(&dir.join("gauntlet.lua")).unwrap();
        let err = cfg.commands[0].run(&cfg.lua, "", &ctx(&dir)).unwrap_err();
        assert!(err.contains("gauntlet.exec needs"), "{err}");
        // set_root needs `workspace`.
        let code = "gauntlet.command(\"move\", { run = function(_, app) app.set_root(\"/\") end })";
        let dir = setup("restricted-root", "", &[("move.lua", code)]);
        let cfg = config::load(&dir.join("gauntlet.lua")).unwrap();
        assert!(cfg.commands[0].run(&cfg.lua, "", &ctx(&dir)).unwrap_err().contains("needs `--! needs: workspace`"));
    }

    #[test]
    fn team_agents_are_read_only_in_plan_mode() {
        let dir = setup("team-plan", "gauntlet.agent = true", &[("team.lua", include_str!("../modules/team.lua"))]);
        let cfg = config::load(&dir.join("gauntlet.lua")).unwrap();
        let mut c = ctx(&dir);
        c.mode = "plan".into();
        let actions = run(&cfg, "team", "look around\nwrite it up", &c);
        assert!(actions.iter().all(|a| !matches!(a, Action::Spawn(s) if s.mode != Mode::Plan)));
    }

    #[test]
    fn wtree_module_aborts_conflicting_merges() {
        let dir = setup("wtree-conflict", "gauntlet.agent = true", &[("wtree.lua", include_str!("../modules/wtree.lua"))]);
        let git = |args: &[&str]| {
            let out = Command::new("git").arg("-C").arg(&dir).args(args).output().unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["config", "user.name", "t"]);
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "init"]);
        let cfg = config::load(&dir.join("gauntlet.lua")).unwrap();
        let actions = run(&cfg, "wtree", "edit a", &ctx(&dir));
        let Action::Root(Some(wt), _) = &actions[0] else { panic!() };
        std::fs::write(wt.join("a.txt"), "theirs\n").unwrap();
        std::fs::write(dir.join("a.txt"), "ours\n").unwrap();
        git(&["commit", "-qam", "ours"]);
        let actions = run(&cfg, "wtree", "merge", &ctx(wt));
        assert!(matches!(&actions[..], [Action::Info(m)] if m.contains("aborted")), "{actions:?}");
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "ours\n");
        assert_eq!(git(&["status", "--porcelain"]), "");
        assert!(wt.exists(), "the worktree is kept");
    }
}
