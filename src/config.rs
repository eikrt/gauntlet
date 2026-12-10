use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use mlua::{Function, Lua, LuaSerdeExt, Table, Value};
use serde_json::json;

use crate::agent::{AgentSettings, Mode};
use crate::check::{self, Expect, Source};

/// What gets sent to the model. Plain data, so it can cross to worker threads.
#[derive(Debug, Clone)]
pub struct Request {
    /// OpenAI-format messages; starts as the task's (system +) prompt or
    /// `messages`, and grows as a conversation continues.
    pub messages: Vec<serde_json::Value>,
    /// OpenAI `tools` array (schemas only; handlers stay in `Task`).
    pub tools: Option<serde_json::Value>,
    pub max_tokens: u32,
    pub temperature: f64,
}

/// A tool the model may call. With a handler, its result is sent back and
/// the conversation continues; without one, the run ends at the call.
#[derive(Debug, Clone)]
pub struct Tool {
    pub name: String,
    pub handler: Option<Function>,
    /// Identity for `Task::fingerprint`.
    key: String,
}

/// A model to test: `gauntlet.models` entries, or the single
/// `gauntlet.server`/`gauntlet.model` pair.
#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    /// Display/column name (defaults to the model id).
    pub name: String,
    pub server: String,
    /// Model id sent in requests.
    pub model: String,
}

/// A task registered by the Lua config via `task(name, opts)`.
#[derive(Debug, Clone)]
pub struct Task {
    pub name: String,
    pub request: Request,
    pub expect: Vec<Expect>,
    pub tools: Vec<Tool>,
    /// Upper bound on requests per run when tool handlers keep it going.
    pub max_turns: u32,
    /// How many times to send the request (sampling is nondeterministic).
    pub runs: u32,
    /// Fraction of runs that must pass for the task to pass.
    pub min_pass: f64,
    /// Indices into `Config::targets` this task runs on (default: all).
    pub targets: Vec<usize>,
}

impl Task {
    /// Everything that affects what a run produces or how it is judged.
    /// `min_pass` is left out (changing it only re-aggregates results), and so
    /// are `targets`: adding a model must not invalidate the others.
    pub fn fingerprint(&self) -> String {
        let expect: Vec<String> = self.expect.iter().map(Expect::key).collect();
        let tools: Vec<&str> = self.tools.iter().map(|t| t.key.as_str()).collect();
        format!(
            "{:?}\0runs={}\0turns={}\0{}\0{}",
            self.request,
            self.runs,
            self.max_turns,
            expect.join("\0"),
            tools.join("\0")
        )
    }
}

/// Settings for the interactive chat (`gauntlet.chat`).
#[derive(Debug, Clone)]
pub struct ChatSettings {
    pub system: Option<String>,
    pub max_tokens: u32,
    pub temperature: f64,
    /// `gauntlet.chat.tools`, same format as task tools.
    pub tools: Vec<Tool>,
    /// OpenAI `tools` array for `tools`; `None` without tools.
    pub tool_schemas: Option<serde_json::Value>,
    /// Requests per prompt while tool handlers keep answering.
    pub max_turns: u32,
}

/// Parse a `tools` list (`{ name, description?, parameters?, handler? }`
/// entries) into tools and their OpenAI schemas. `what` prefixes errors.
fn parse_tools(
    lua: &Lua,
    list: Option<Table>,
    src: &Source,
    what: &str,
) -> mlua::Result<(Vec<Tool>, Vec<serde_json::Value>)> {
    let err = |msg: &str| mlua::Error::runtime(format!("{what}: {msg}"));
    let mut tools = Vec::new();
    let mut schemas = Vec::new();
    for t in list.iter().flat_map(|l| l.sequence_values::<Table>()) {
        let t = t.map_err(|_| err("tools must be a list of tables"))?;
        let tool_name: String = t.get("name").map_err(|_| err("tool is missing 'name'"))?;
        let parameters = match t.get::<Value>("parameters")? {
            Value::Nil => json!({ "type": "object", "properties": {} }),
            v => lua.from_value::<serde_json::Value>(v)?,
        };
        let mut function = json!({ "name": tool_name, "parameters": parameters });
        if let Some(desc) = t.get::<Option<String>>("description")? {
            function["description"] = desc.into();
        }
        schemas.push(json!({ "type": "function", "function": function }));
        let handler: Option<Function> = t.get("handler")?;
        let key = format!("tool:{tool_name}:{}", handler.as_ref().map_or("-".into(), |f| check::func_key(f, src)));
        tools.push(Tool { name: tool_name, handler, key });
    }
    Ok((tools, schemas))
}

/// Everything the Lua config produced. Keeps the (non-`Send`) Lua VM alive
/// because `expect` functions and tool handlers are called after replies
/// arrive, so `Config` must stay on the main thread; only `Request`s go to
/// workers.
pub struct Config {
    pub lua: Lua,
    /// Never empty.
    pub targets: Vec<Target>,
    /// Directory for JSONL results; `None` if `gauntlet.results = false`.
    pub results: Option<PathBuf>,
    pub chat: ChatSettings,
    /// `gauntlet.agent`: built-in tools for the chat; `None` for a plain chat.
    pub agent: Option<AgentSettings>,
    pub tasks: Vec<Task>,
}

/// Execute a Lua config file and collect its settings and tasks.
pub fn load(path: &Path) -> Result<Config, Box<dyn std::error::Error>> {
    let source = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read config {}: {e}", path.display()))?;

    let chunk_name = format!("@{}", path.display()); // `@` = file name in Lua tracebacks
    let source: Rc<str> = source.into();
    let lua = Lua::new();

    // `gauntlet` global table with defaults the config may override.
    let gauntlet = lua.create_table()?;
    gauntlet.set("server", "http://127.0.0.1:8081")?;
    gauntlet.set("model", "qwen4-35b-a3b")?;
    gauntlet.set("runs", 1)?;
    gauntlet.set("results", "results")?;
    lua.globals().set("gauntlet", gauntlet)?;

    // `task(name, opts)` registers a task. `runs` and `models` stay
    // unresolved until the script finishes, so `gauntlet.runs` and
    // `gauntlet.models` may be set anywhere.
    let tasks: Rc<RefCell<Vec<(Task, Option<u32>, Option<Vec<String>>)>>> = Rc::new(RefCell::new(Vec::new()));
    {
        let tasks = tasks.clone();
        let (chunk_name, source) = (chunk_name.clone(), source.clone());
        let register = lua.create_function(move |lua, (name, opts): (String, Table)| {
            let err = |msg: &str| mlua::Error::runtime(format!("task '{name}': {msg}"));
            let src = Source { name: &chunk_name, text: &source };

            let system: Option<String> = opts.get("system")?;
            let mut messages = Vec::new();
            if let Some(system) = system {
                messages.push(json!({ "role": "system", "content": system }));
            }
            match (opts.get::<Option<String>>("prompt")?, opts.get::<Option<Table>>("messages")?) {
                (Some(prompt), None) => messages.push(json!({ "role": "user", "content": prompt })),
                (None, Some(list)) => {
                    for m in list.sequence_values::<Table>() {
                        let m = m.map_err(|_| err("messages must be a list of { role, content }"))?;
                        let role: String = m.get("role")?;
                        let content: String = m.get("content")?;
                        if !["system", "user", "assistant"].contains(&role.as_str()) {
                            return Err(err(&format!("unknown message role '{role}'")));
                        }
                        messages.push(json!({ "role": role, "content": content }));
                    }
                    if messages.last().is_none_or(|m| m["role"] == "system") {
                        return Err(err("messages has no user/assistant message"));
                    }
                }
                (Some(_), Some(_)) => return Err(err("give either 'prompt' or 'messages', not both")),
                (None, None) => return Err(err("missing required field 'prompt' (or 'messages')")),
            }

            let (tools, schemas) = parse_tools(lua, opts.get("tools")?, &src, &format!("task '{name}'"))?;

            let expect = check::parse(&name, opts.get::<Value>("expect")?, &src)?;
            let max_tokens: Option<u32> = opts.get("max_tokens")?;
            let temperature: Option<f64> = opts.get("temperature")?;
            let max_turns: u32 = opts.get::<Option<u32>>("max_turns")?.unwrap_or(8);
            let runs: Option<u32> = opts.get("runs")?;
            let models: Option<Vec<String>> = opts.get("models")?;
            if runs == Some(0) || max_turns == 0 {
                return Err(err("runs and max_turns must be >= 1"));
            }
            let min_pass: f64 = opts.get::<Option<f64>>("min_pass")?.unwrap_or(1.0);
            if !(0.0..=1.0).contains(&min_pass) {
                return Err(err("min_pass must be in 0..1"));
            }
            let task = Task {
                name: name.clone(),
                request: Request {
                    messages,
                    tools: (!schemas.is_empty()).then(|| schemas.into()),
                    max_tokens: max_tokens.unwrap_or(256),
                    temperature: temperature.unwrap_or(0.7),
                },
                expect,
                tools,
                max_turns,
                runs: 1,
                min_pass,
                targets: Vec::new(),
            };
            tasks.borrow_mut().push((task, runs, models));
            Ok(())
        })?;
        lua.globals().set("task", register)?;
    }

    lua.load(&*source).set_name(chunk_name.clone()).exec()?;

    let gauntlet = lua.globals().get::<Table>("gauntlet")?;
    let default_runs: u32 = gauntlet.get("runs")?;
    if default_runs == 0 {
        return Err("gauntlet.runs must be >= 1".into());
    }
    // Relative results paths are resolved against the config's directory.
    let results = match gauntlet.get::<Value>("results")? {
        Value::Nil | Value::Boolean(false) => None,
        Value::String(s) => Some(path.parent().unwrap_or(Path::new("")).join(&*s.to_str()?)),
        other => return Err(format!("gauntlet.results must be a path or false, got {}", other.type_name()).into()),
    };
    let targets = targets(&gauntlet)?;
    let mut resolved = Vec::new();
    for (task, runs, models) in tasks.borrow().iter() {
        let indices = match models {
            None => (0..targets.len()).collect(),
            Some(names) => names
                .iter()
                .map(|n| {
                    targets.iter().position(|t| t.name == *n).ok_or_else(|| format!("task '{}': unknown model '{n}'", task.name))
                })
                .collect::<Result<Vec<_>, _>>()?,
        };
        resolved.push(Task { runs: runs.unwrap_or(default_runs), targets: indices, ..task.clone() });
    }
    let agent = agent_settings(gauntlet.get("agent")?)?;
    let chat_table = gauntlet.get::<Option<Table>>("chat")?;
    let get = |key: &str| -> mlua::Result<Value> { chat_table.as_ref().map_or(Ok(Value::Nil), |t| t.get(key)) };
    let src = Source { name: &chunk_name, text: &source };
    let (tools, schemas) = parse_tools(&lua, lua.unpack(get("tools")?)?, &src, "gauntlet.chat")?;
    let chat = ChatSettings {
        system: lua.unpack(get("system")?)?,
        max_tokens: lua.unpack::<Option<u32>>(get("max_tokens")?)?.unwrap_or(4096),
        temperature: lua.unpack::<Option<f64>>(get("temperature")?)?.unwrap_or(0.7),
        max_turns: lua.unpack::<Option<u32>>(get("max_turns")?)?.unwrap_or(8).max(1),
        tool_schemas: (!schemas.is_empty()).then(|| schemas.into()),
        tools,
    };
    Ok(Config {
        targets,
        results,
        chat,
        agent,
        tasks: resolved,
        lua,
    })
}

/// `gauntlet.models` entries are model ids, or `{ model, name?, server? }`
/// tables; missing servers default to `gauntlet.server`. Without
/// `gauntlet.models`, the single target is `gauntlet.model`.
fn targets(gauntlet: &Table) -> Result<Vec<Target>, Box<dyn std::error::Error>> {
    let server: String = gauntlet.get("server")?;
    let Some(models) = gauntlet.get::<Option<Table>>("models")? else {
        let model: String = gauntlet.get("model")?;
        return Ok(vec![Target { name: model.clone(), server, model }]);
    };
    let mut targets: Vec<Target> = Vec::new();
    for entry in models.sequence_values::<Value>() {
        let target = match entry? {
            Value::String(s) => {
                let model = s.to_str()?.to_string();
                Target { name: model.clone(), server: server.clone(), model }
            }
            Value::Table(t) => {
                let model: String = t.get("model").map_err(|_| "gauntlet.models: entry is missing 'model'")?;
                Target {
                    name: t.get::<Option<String>>("name")?.unwrap_or_else(|| model.clone()),
                    server: t.get::<Option<String>>("server")?.unwrap_or_else(|| server.clone()),
                    model,
                }
            }
            other => return Err(format!("gauntlet.models: expected string or table, got {}", other.type_name()).into()),
        };
        if targets.iter().any(|t| t.name == target.name) {
            return Err(format!("gauntlet.models: duplicate name '{}'", target.name).into());
        }
        targets.push(target);
    }
    if targets.is_empty() {
        return Err("gauntlet.models is empty".into());
    }
    Ok(targets)
}

/// `gauntlet.agent = true | { mode?, allow? }`. The agent's root is always
/// the directory gauntlet was launched from; it isn't configurable, so a
/// config can't point the agent elsewhere.
fn agent_settings(value: Value) -> Result<Option<AgentSettings>, Box<dyn std::error::Error>> {
    let table = match value {
        Value::Nil | Value::Boolean(false) => return Ok(None),
        Value::Boolean(true) => None,
        Value::Table(t) => Some(t),
        other => return Err(format!("gauntlet.agent must be true, false or a table, got {}", other.type_name()).into()),
    };
    let get = |key: &str| -> mlua::Result<Value> { table.as_ref().map_or(Ok(Value::Nil), |t| t.get(key)) };
    if !get("root")?.is_nil() {
        return Err("gauntlet.agent.root isn't supported: the agent works in the directory gauntlet is launched from".into());
    }
    let root = std::env::current_dir()
        .and_then(|d| d.canonicalize())
        .map_err(|e| format!("can't resolve the working directory: {e}"))?;
    let mode = match get("mode")? {
        Value::Nil => Mode::Manual,
        Value::String(s) => Mode::parse(&s.to_str()?).ok_or("gauntlet.agent.mode must be manual, auto or plan")?,
        _ => return Err("gauntlet.agent.mode must be a string".into()),
    };
    let allow = match get("allow")? {
        Value::Nil => Vec::new(),
        Value::Table(t) => t.sequence_values::<String>().collect::<mlua::Result<_>>()?,
        _ => return Err("gauntlet.agent.allow must be a list of command prefixes".into()),
    };
    let sandbox = match get("sandbox")? {
        Value::Nil | Value::Boolean(true) => true,
        Value::Boolean(false) => false,
        Value::String(s) if &*s.to_str()? == "landlock" => true,
        _ => return Err("gauntlet.agent.sandbox must be true (Landlock) or false".into()),
    };
    // Extra writable dirs: `~/` expands to $HOME; relative paths are against
    // the working directory. They must exist (Landlock rules need a file).
    let mut writable = Vec::new();
    match get("writable")? {
        Value::Nil => {}
        Value::Table(t) => {
            for path in t.sequence_values::<String>() {
                let path = path?;
                let expanded = match path.strip_prefix("~/") {
                    Some(rest) => PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(rest),
                    None => PathBuf::from(&path),
                };
                let real = root.join(expanded).canonicalize().map_err(|e| format!("gauntlet.agent.writable: {path}: {e}"))?;
                writable.push(real);
            }
        }
        _ => return Err("gauntlet.agent.writable must be a list of directories".into()),
    }
    Ok(Some(AgentSettings { root, mode, allow, sandbox, writable }))
}
