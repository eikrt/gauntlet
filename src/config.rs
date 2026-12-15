use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use mlua::{Function, Lua, LuaSerdeExt, Table, Value};
use serde_json::json;

use crate::agent::{AgentSettings, Mode};
use crate::sandbox::{Hardening, Limits};
use crate::check::{self, Expect, Source};
use crate::modules::{self, ModuleCommand};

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
    /// Extra body fields (a JSON object), e.g. llama.cpp's `grammar`;
    /// merged before the target's `params`, which still win.
    pub extra: Option<serde_json::Value>,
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
    /// API key variable and request overrides (`key`, `params`), for hosted APIs.
    pub access: crate::client::Access,
    /// Context window (`context`), for servers without llama.cpp's `/props`.
    pub context: Option<u64>,
    /// Parallel requests to this server (`parallel`); overrides `gauntlet.parallel`.
    pub parallel: Option<usize>,
    /// USD per million tokens (`price`), for the usage dashboard.
    pub price: Option<Price>,
    /// What prompts and the reasoning level should know about the model.
    pub traits: Traits,
}

impl Target {
    /// Whether tasks run the same on `other`: all but the traits, which only
    /// the chat and agents use, so changing them doesn't re-run tasks.
    pub fn same_for_tasks(&self, other: &Target) -> bool {
        Target { traits: other.traits.clone(), ..self.clone() } == *other
    }
}

/// How much guidance a model's prompts give it (`tier`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Tier {
    Small,
    Large,
}

impl Tier {
    pub fn as_str(self) -> &'static str {
        match self {
            Tier::Small => "small",
            Tier::Large => "large",
        }
    }
}

/// A model's `tier`, `thinks` and `reasoning`.
#[derive(Debug, Clone, PartialEq)]
pub struct Traits {
    pub tier: Tier,
    /// Whether it thinks when no reasoning level is set.
    pub thinks: bool,
    /// Levels configured by hand: the request fields to send, or `None` for
    /// an unsupported level. Others use `client::reasoning_extra`.
    pub reasoning: BTreeMap<String, Option<serde_json::Value>>,
    /// The server is llama.cpp's (`client::has_props`).
    pub local: bool,
    /// The agent's `write` takes the file from a code block in the reply instead of from
    /// its arguments (`write_blocks`, default false). See `agent::write_arguments`.
    pub write_blocks: bool,
}

impl Traits {
    fn new(own: &Endpoint, server: &str) -> Traits {
        let local = crate::client::has_props(server, &own.access);
        let tier = own.tier.unwrap_or(if local { Tier::Small } else { Tier::Large });
        Traits {
            tier,
            write_blocks: own.write_blocks.unwrap_or(false),
            thinks: own.thinks.unwrap_or(true),
            reasoning: own.reasoning.clone().unwrap_or_default(),
            local,
        }
    }

    /// The request fields for a reasoning level; `None` if the model doesn't
    /// support it.
    pub fn reasoning_fields(&self, level: &str) -> Option<serde_json::Value> {
        match self.reasoning.get(level) {
            Some(fields) => fields.clone(),
            None => Some(crate::client::reasoning_extra(level, self.local)),
        }
    }

    /// `level` if the model supports it, else `None` (its default).
    pub fn effective<'a>(&self, level: Option<&'a str>) -> Option<&'a str> {
        level.filter(|l| self.reasoning_fields(l).is_some())
    }

    /// Whether the model thinks before it replies at this level.
    pub fn thinking(&self, level: Option<&str>) -> bool {
        self.effective(level).map_or(self.thinks, |l| l != "off")
    }

    /// Why `level` can't be used on the model `name`, or `None` if it can.
    pub fn unsupported(&self, name: &str, level: &str) -> Option<String> {
        if self.reasoning_fields(level).is_some() {
            return None;
        }
        let levels: Vec<&str> = crate::client::REASONING.into_iter().filter(|l| self.reasoning_fields(l).is_some()).collect();
        let instead = if levels.is_empty() { "its level can't be set here".to_string() } else { format!("it supports {}", levels.join(", ")) };
        Some(format!("{name} doesn't support reasoning {level} ({instead})"))
    }

    /// The level after `level` in the cycle default → off → low → high (`None`:
    /// the server's default), skipping the ones the model doesn't support.
    pub fn next_level(&self, level: Option<&str>) -> Option<&'static str> {
        let levels = crate::client::REASONING;
        let start = level.and_then(|l| levels.iter().position(|x| *x == l)).map_or(0, |i| i + 1);
        levels[start..].iter().copied().find(|l| self.reasoning_fields(l).is_some())
    }

    /// The level as shown next to a model: `high`, or `high n/a`.
    pub fn level_label(&self, level: &str) -> String {
        if self.reasoning_fields(level).is_some() { level.to_string() } else { format!("{level} n/a") }
    }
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

/// `gauntlet.chat.max_tokens` when it's unset and the context size is unknown
/// (hosted targets, or a local server that hasn't answered `/props`).
pub const DEFAULT_MAX_TOKENS: u32 = 4096;

/// Settings for the interactive chat (`gauntlet.chat`).
#[derive(Debug, Clone)]
pub struct ChatSettings {
    pub system: Option<String>,
    /// Longest reply, thinking included. Unset: the server's context size
    /// (`n_ctx`) on local targets, else `DEFAULT_MAX_TOKENS` (`App::max_tokens`).
    pub max_tokens: Option<u32>,
    pub temperature: f64,
    /// `gauntlet.chat.tools`, same format as task tools.
    pub tools: Vec<Tool>,
    /// OpenAI `tools` array for `tools`; `None` without tools.
    pub tool_schemas: Option<serde_json::Value>,
    /// Requests per prompt while tools keep answering. Default: 50 with the
    /// agent (real work takes many reads, edits and builds), 8 otherwise.
    pub max_turns: u32,
    /// Compact the conversation automatically once it fills this fraction
    /// of the context window (default 0.8; `false` turns it off).
    pub auto_compact: Option<f64>,
    /// `gauntlet.chat.reasoning` (`client::REASONING`); `None`: the server's default.
    pub reasoning: Option<String>,
}

/// How the chat's system prompt is chosen per prompt (`gauntlet.prompts.router`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Router {
    /// `pick` rules only.
    Lua,
    /// A model chooses from the catalog every time.
    Llm,
    /// Rules first; the model decides when they return nil.
    Hybrid,
    /// Rules first; when they return nil, a decision model classifies the
    /// prompt: a short request answered with one catalog name or "none"
    /// (thinking off and a grammar on llama.cpp servers).
    Dmodel,
}

impl Router {
    pub fn as_str(self) -> &'static str {
        match self {
            Router::Lua => "lua",
            Router::Llm => "llm",
            Router::Hybrid => "hybrid",
            Router::Dmodel => "dmodel",
        }
    }
}

/// `gauntlet.prompts`: automatic system prompt selection for the chat.
#[derive(Debug, Clone)]
pub struct PromptSettings {
    /// `load(name) -> text`.
    pub load: Function,
    /// `pick(ctx) -> { names } | nil`; required unless `router = "llm"`.
    pub pick: Option<Function>,
    /// `adapt(ctx) -> { names } | nil`: prompts to add for the model, for
    /// the chat and background agents, on every request.
    pub adapt: Option<Function>,
    /// Used when nothing else gives a pick.
    pub default: Vec<String>,
    pub router: Router,
    /// A `gauntlet.models` name for the router's requests; `None`: the chat's.
    pub router_model: Option<String>,
    /// (name, when to use it) the router chooses from.
    pub catalog: Vec<(String, String)>,
}

impl PromptSettings {
    /// The prompts' texts joined with blank lines, or the first failure.
    pub fn text(&self, names: &[String]) -> Result<String, String> {
        let mut parts = Vec::new();
        for name in names {
            let text: String = self.load.call(name.as_str()).map_err(|e| format!("prompt '{name}': {}", first_line(&e.to_string())))?;
            parts.push(text.trim().to_string());
        }
        Ok(parts.join("\n\n"))
    }

    /// The names `adapt` adds for a model at a reasoning level, without those
    /// in `used`. `mode` is `None` in a plain chat.
    pub fn adaptations(&self, lua: &Lua, target: &Target, level: Option<&str>, mode: Option<&str>, background: bool, used: &[String]) -> Result<Vec<String>, String> {
        let Some(adapt) = &self.adapt else { return Ok(Vec::new()) };
        let call = || -> mlua::Result<Option<Vec<String>>> {
            let ctx = lua.create_table()?;
            model_ctx(&ctx, target, level)?;
            ctx.set("mode", mode)?;
            ctx.set("background", background)?;
            adapt.call(ctx)
        };
        let mut names = call().map_err(|e| format!("adapt failed: {}", first_line(&e.to_string())))?.unwrap_or_default();
        names.retain(|n| !used.contains(n));
        Ok(names)
    }
}

/// What `pick` and `adapt` are told about the model. `reasoning` is the level
/// in effect (nil: the model's default, also for an unsupported level).
pub fn model_ctx(ctx: &Table, target: &Target, level: Option<&str>) -> mlua::Result<()> {
    ctx.set("model", target.name.as_str())?;
    ctx.set("tier", target.traits.tier.as_str())?;
    ctx.set("thinking", target.traits.thinking(level))?;
    ctx.set("reasoning", target.traits.effective(level))
}

/// The first line of a Lua error (the rest is a traceback).
fn first_line(s: &str) -> &str {
    s.lines().next().unwrap_or(s)
}

/// Parse `gauntlet.prompts` (`nil`: no automatic selection).
fn prompt_settings(value: Value, targets: &[Target]) -> Result<Option<PromptSettings>, Box<dyn std::error::Error>> {
    let t = match value {
        Value::Nil => return Ok(None),
        Value::Table(t) => t,
        other => return Err(format!("gauntlet.prompts must be a table, got {}", other.type_name()).into()),
    };
    let err = |msg: String| -> Box<dyn std::error::Error> { format!("gauntlet.prompts: {msg}").into() };
    let load: Function = t.get("load").map_err(|_| err("needs `load`, a function from a prompt name to its text (prompts.load)".into()))?;
    let pick: Option<Function> = t.get("pick").map_err(|_| err("`pick` must be a function(ctx)".into()))?;
    let adapt: Option<Function> = t.get("adapt").map_err(|_| err("`adapt` must be a function(ctx)".into()))?;
    let router = match t.get::<Option<String>>("router")?.as_deref() {
        None | Some("lua") => Router::Lua,
        Some("llm") => Router::Llm,
        Some("hybrid") => Router::Hybrid,
        Some("dmodel") => Router::Dmodel,
        Some(other) => return Err(err(format!("router must be \"lua\", \"llm\", \"hybrid\" or \"dmodel\", got \"{other}\""))),
    };
    if pick.is_none() && router != Router::Llm {
        return Err(err(format!("router = \"{}\" needs `pick` (e.g. dofile(\"prompts/select.lua\"))", router.as_str())));
    }
    let default: Vec<String> = match t.get::<Value>("default")? {
        Value::Nil => Vec::new(),
        Value::String(s) => vec![s.to_str()?.to_string()],
        Value::Table(list) => list.sequence_values::<String>().collect::<mlua::Result<_>>()?,
        other => return Err(err(format!("default must be a name or a list of names, got {}", other.type_name()))),
    };
    let router_model: Option<String> = t.get("router_model")?;
    if let Some(m) = &router_model {
        if !targets.iter().any(|t| t.name == *m) {
            return Err(err(format!("router_model '{m}' isn't in gauntlet.models")));
        }
    }
    let mut catalog = Vec::new();
    if let Some(list) = t.get::<Option<Table>>("catalog")? {
        for entry in list.sequence_values::<Table>() {
            let entry = entry.map_err(|_| err("catalog entries are { name, when } (prompts.catalog())".into()))?;
            catalog.push((entry.get::<String>("name")?, entry.get::<Option<String>>("when")?.unwrap_or_default()));
        }
    }
    // Names go into a grammar and the decision prompt as they are.
    if let Some((bad, _)) = catalog.iter().find(|(n, _)| n.is_empty() || n == "none" || !n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')) {
        return Err(err(format!("catalog name '{bad}': use letters, digits, - and _ (and not \"none\")")));
    }
    if router != Router::Lua && catalog.is_empty() {
        return Err(err(format!("router = \"{}\" needs a `catalog` to choose from (prompts.catalog())", router.as_str())));
    }
    let settings = PromptSettings { load, pick, adapt, default, router, router_model, catalog };
    // Fail now rather than on the first prompt.
    settings.text(&settings.default).map_err(err)?;
    let names: Vec<String> = settings.catalog.iter().map(|(n, _)| n.clone()).collect();
    settings.text(&names).map_err(err)?;
    Ok(Some(settings))
}

/// Parse a `tools` list (`{ name, description?, parameters?, handler? }`
/// entries) into tools and their OpenAI schemas. `what` prefixes errors.
pub(crate) fn parse_tools(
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
    /// Slash commands from `modules/*.lua` and the config.
    pub commands: Vec<ModuleCommand>,
    /// Parallel requests per server (`gauntlet.parallel`); `None`: the
    /// server's slot count.
    pub parallel: Option<usize>,
    /// Pin conversations to llama.cpp slots (`id_slot`); `gauntlet.slot_pinning`.
    pub slot_pinning: bool,
    /// The modules found, with their needs and whether they run (`/modules`).
    pub modules: Vec<ModuleStatus>,
    /// The command `/config` opens the session config with (`gauntlet.editor`,
    /// split on whitespace; the file path is appended).
    pub editor: Vec<String>,
    /// `gauntlet.prompts`; `None`: the chat uses `chat.system` as is.
    pub prompts: Option<PromptSettings>,
    pub tasks: Vec<Task>,
}

/// Execute a Lua config file and collect its settings and tasks.
pub fn load(path: &Path) -> Result<Config, Box<dyn std::error::Error>> {
    load_with(path, &[])
}

/// `load`, plus override files: Lua that runs right after the config script,
/// in order, so whatever they set in `gauntlet` overrides the config. The TUI
/// passes the directory's sandbox settings (`/init-sandbox`) and then the
/// session config (`/config`). They can't register tasks. Missing files are
/// skipped.
pub fn load_with(path: &Path, overrides: &[&Path]) -> Result<Config, Box<dyn std::error::Error>> {
    let source = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read config {}: {e}", path.display()))?;
    // API keys (`key = "VAR"`) may come from a `.env` next to the config, or
    // else from `~/.gauntlet/.env`, so a project's own config can share them.
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(|h| PathBuf::from(h).join(".gauntlet"));
    let mut dotenv_dirs = vec![path.parent().unwrap_or(Path::new(""))];
    dotenv_dirs.extend(home.as_deref());
    crate::client::load_dotenv(&dotenv_dirs)?;

    let chunk_name = format!("@{}", path.display()); // `@` = file name in Lua tracebacks
    let source: Rc<str> = source.into();
    let lua = Lua::new();

    // `gauntlet` global table with defaults the config may override.
    let gauntlet = lua.create_table()?;
    gauntlet.set("server", "http://127.0.0.1:8081")?;
    gauntlet.set("model", "qwen4-35b-a3b")?;
    gauntlet.set("runs", 1)?;
    gauntlet.set("results", "results")?;
    gauntlet.set("editor", "vim")?;
    // The config's directory, so it can load files beside itself (prompts/).
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    gauntlet.set("config_dir", dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf()).to_string_lossy().as_ref())?;
    // `gauntlet.command` and `gauntlet.exec`, for the config and modules.
    let commands: Rc<RefCell<Vec<ModuleCommand>>> = Rc::default();
    modules::install(&lua, &gauntlet, commands.clone())?;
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
            let max_turns: u32 = opts.get::<Option<u32>>("max_turns")?.unwrap_or(4096);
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
                    extra: None,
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
    for file in overrides.iter().filter(|p| p.exists()) {
        let code = std::fs::read_to_string(file).map_err(|e| format!("cannot read {}: {e}", file.display()))?;
        // Tasks belong in the config (their fingerprints point at its lines).
        let globals = lua.globals();
        let task = globals.get::<Value>("task")?;
        let refuse = lua.create_function(|_, _: mlua::MultiValue| -> mlua::Result<()> {
            Err(mlua::Error::runtime("task() belongs in the config file, not the session config or sandbox.lua"))
        })?;
        globals.set("task", refuse)?;
        let result = lua.load(code).set_name(format!("@{}", file.display())).exec();
        globals.set("task", task)?;
        result?;
    }

    // Modules load after the config, so it can choose them (`gauntlet.modules`).
    let module_dir = path.parent().unwrap_or(Path::new("")).join("modules");
    let selection = lua.globals().get::<Table>("gauntlet")?.get::<Value>("modules")?;
    // Each runs in a restricted environment with what its `--! needs:` line
    // asks for, and only once you've approved that for its exact content
    // (`permissions.rs`); until then its commands are placeholders that ask.
    let mut module_status = Vec::new();
    for file in modules::files(&module_dir, selection)? {
        let code = std::fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))?;
        let needs = crate::permissions::parse_needs(&code).map_err(|e| format!("{}: {e}", file.display()))?;
        let hash = crate::permissions::hash(&code);
        let file = file.canonicalize().unwrap_or(file);
        let approved = crate::permissions::approved(&file, &hash, &needs);
        if approved {
            let env = crate::permissions::environment(&lua, &needs)?;
            let chunk = lua.load(code.as_str()).set_name(format!("@{}", file.display())).set_environment(env);
            crate::permissions::with_needs(&needs, || chunk.exec())?;
        } else {
            for name in crate::permissions::command_names(&code) {
                if !commands.borrow().iter().any(|c| c.name == name) {
                    let placeholder = modules::ModuleCommand::placeholder(&lua, &name, &file, &hash, &needs)?;
                    commands.borrow_mut().push(placeholder);
                }
            }
        }
        module_status.push(ModuleStatus { file, needs, approved });
    }

    let gauntlet = lua.globals().get::<Table>("gauntlet")?;
    let default_runs: u32 = gauntlet.get("runs")?;
    let parallel = match gauntlet.get::<Value>("parallel")? {
        Value::Nil => None,
        Value::Integer(n) if n >= 1 => Some(n as usize),
        _ => return Err("gauntlet.parallel must be a number of requests >= 1".into()),
    };
    let slot_pinning = match gauntlet.get::<Value>("slot_pinning")? {
        Value::Nil | Value::Boolean(true) => true,
        Value::Boolean(false) => false,
        _ => return Err("gauntlet.slot_pinning must be true or false".into()),
    };
    if default_runs == 0 {
        return Err("gauntlet.runs must be >= 1".into());
    }
    // Relative results paths are resolved against the config's directory.
    let results = match gauntlet.get::<Value>("results")? {
        Value::Nil | Value::Boolean(false) => None,
        Value::String(s) => Some(path.parent().unwrap_or(Path::new("")).join(&*s.to_str()?)),
        other => return Err(format!("gauntlet.results must be a path or false, got {}", other.type_name()).into()),
    };
    let targets = targets(&lua, &gauntlet)?;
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
    let editor: Vec<String> = match gauntlet.get::<Value>("editor")? {
        Value::String(s) => s.to_str()?.split_whitespace().map(str::to_string).collect(),
        other => return Err(format!("gauntlet.editor must be a command like \"vim\" or \"code --wait\", got {}", other.type_name()).into()),
    };
    if editor.is_empty() {
        return Err("gauntlet.editor is empty".into());
    }
    let agent = agent_settings(gauntlet.get("agent")?)?;
    let prompts = prompt_settings(gauntlet.get("prompts")?, &targets)?;
    let chat_table = gauntlet.get::<Option<Table>>("chat")?;
    let get = |key: &str| -> mlua::Result<Value> { chat_table.as_ref().map_or(Ok(Value::Nil), |t| t.get(key)) };
    let src = Source { name: &chunk_name, text: &source };
    let (tools, schemas) = parse_tools(&lua, lua.unpack(get("tools")?)?, &src, "gauntlet.chat")?;
    let chat = ChatSettings {
        system: lua.unpack(get("system")?)?,
        max_tokens: lua.unpack::<Option<u32>>(get("max_tokens")?)?.map(|n| n.max(1)),
        temperature: lua.unpack::<Option<f64>>(get("temperature")?)?.unwrap_or(0.7),
        max_turns: lua.unpack::<Option<u32>>(get("max_turns")?)?.unwrap_or(if agent.is_some() { 50 } else { 8 }).max(1),
        auto_compact: match get("auto_compact")? {
            Value::Nil => Some(0.8),
            Value::Boolean(false) => None,
            Value::Number(n) if n > 0.0 && n <= 1.0 => Some(n),
            Value::Integer(1) => Some(1.0),
            _ => return Err("gauntlet.chat.auto_compact must be false or a fraction like 0.8".into()),
        },
        reasoning: match lua.unpack::<Option<String>>(get("reasoning")?)? {
            None => None,
            Some(level) => crate::client::reasoning_level(&level).map_err(|e| format!("gauntlet.chat.reasoning: {e}"))?,
        },
        tool_schemas: (!schemas.is_empty()).then(|| schemas.into()),
        tools,
    };
    Ok(Config {
        targets,
        results,
        chat,
        agent,
        commands: commands.take(),
        parallel,
        slot_pinning,
        editor,
        prompts,
        modules: module_status,
        tasks: resolved,
        lua,
    })
}

/// `gauntlet.models` entries are model ids, or `{ model, name?, server?,
/// key?, params?, context?, parallel?, price?, tier?, thinks?, reasoning? }`
/// tables. An entry without its own `server` uses `gauntlet.server` and the
/// top-level `key`, `params`, `context` and (unless it has its own) `price`,
/// `tier`, `thinks` and `reasoning`. Without `gauntlet.models`,
/// the single target is `gauntlet.model`.
fn targets(lua: &Lua, gauntlet: &Table) -> Result<Vec<Target>, Box<dyn std::error::Error>> {
    let server: String = gauntlet.get("server")?;
    let top = endpoint(lua, gauntlet, "gauntlet")?;
    let default = |model: String| Target {
        name: model.clone(),
        server: server.clone(),
        model,
        access: top.access.clone(),
        context: top.context,
        parallel: None,
        price: top.price.clone(),
        traits: Traits::new(&top, &server),
    };
    let Some(models) = gauntlet.get::<Option<Table>>("models")? else {
        return Ok(vec![default(gauntlet.get("model")?)]);
    };
    let mut targets: Vec<Target> = Vec::new();
    for entry in models.sequence_values::<Value>() {
        let target = match entry? {
            Value::String(s) => default(s.to_str()?.to_string()),
            Value::Table(t) => {
                let model: String = t.get("model").map_err(|_| "gauntlet.models: entry is missing 'model'")?;
                let name = t.get::<Option<String>>("name")?.unwrap_or_else(|| model.clone());
                let mut own = endpoint(lua, &t, &format!("gauntlet.models '{name}'"))?;
                match t.get::<Option<String>>("server")? {
                    Some(server) => {
                        let traits = Traits::new(&own, &server);
                        Target { name, server, model, access: own.access, context: own.context, parallel: own.parallel, price: own.price, traits }
                    }
                    None => {
                        own.access = top.access.clone();
                        own.tier = own.tier.or(top.tier);
                        own.thinks = own.thinks.or(top.thinks);
                        own.write_blocks = own.write_blocks.or(top.write_blocks);
                        own.reasoning = own.reasoning.or_else(|| top.reasoning.clone());
                        let traits = Traits::new(&own, &server);
                        Target { name, parallel: own.parallel, price: own.price.or_else(|| top.price.clone()), traits, ..default(model) }
                    }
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

/// A target's (or the top level's) `key`, `params`, `context`, `parallel`,
/// `price`, `tier`, `thinks` and `reasoning`.
struct Endpoint {
    access: crate::client::Access,
    context: Option<u64>,
    parallel: Option<usize>,
    price: Option<Price>,
    tier: Option<Tier>,
    thinks: Option<bool>,
    write_blocks: Option<bool>,
    reasoning: Option<BTreeMap<String, Option<serde_json::Value>>>,
}

/// `reasoning`: false (no level can be set), or per level false
/// (unsupported) or a table of request fields.
fn reasoning_levels(lua: &Lua, value: Value, what: &str) -> Result<Option<BTreeMap<String, Option<serde_json::Value>>>, Box<dyn std::error::Error>> {
    let all = crate::client::REASONING;
    let t = match value {
        Value::Nil => return Ok(None),
        Value::Boolean(false) => return Ok(Some(all.into_iter().map(|l| (l.to_string(), None)).collect())),
        Value::Table(t) => t,
        _ => return Err(format!("{what}: `reasoning` must be false or a table like {{ off = false }} (the level itself is gauntlet.chat.reasoning)").into()),
    };
    let mut levels = BTreeMap::new();
    for pair in t.pairs::<Value, Value>() {
        let (key, value) = pair?;
        let level = key.as_string().map(|s| s.to_string_lossy().to_string()).filter(|l| all.contains(&l.as_str()));
        let Some(level) = level else { return Err(format!("{what}: `reasoning` keys are levels: {}", all.join(", ")).into()) };
        let fields = match value {
            Value::Boolean(false) => None,
            v @ Value::Table(_) => match lua.from_value::<serde_json::Value>(v)? {
                fields @ serde_json::Value::Object(_) => Some(fields),
                _ => return Err(format!("{what}: `reasoning.{level}` must be a table of request fields, not a list").into()),
            },
            _ => return Err(format!("{what}: `reasoning.{level}` must be false or a table of request fields").into()),
        };
        levels.insert(level, fields);
    }
    Ok(Some(levels))
}

fn endpoint(lua: &Lua, t: &Table, what: &str) -> Result<Endpoint, Box<dyn std::error::Error>> {
    let key: Option<String> = t.get("key")?;
    // A variable name, never the key itself, so configs are safe to share.
    if let Some(key) = &key {
        let name_ok = key.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !name_ok {
            return Err(format!("{what}: `key` names the environment variable holding the API key (e.g. \"OPENAI_API_KEY\"), not the key itself").into());
        }
    }
    let params = match t.get::<Value>("params")? {
        Value::Nil => None,
        v @ Value::Table(_) => Some(lua.from_value::<serde_json::Value>(v)?),
        other => return Err(format!("{what}: `params` must be a table, got {}", other.type_name()).into()),
    };
    let context: Option<u64> = t.get("context")?;
    let parallel: Option<usize> = t.get("parallel")?;
    let price = match t.get::<Value>("price")? {
        Value::Nil => None,
        Value::Table(p) => Some(Price::parse(&p, what)?),
        other => return Err(format!("{what}: `price` must be a table, got {}", other.type_name()).into()),
    };
    let tier = match t.get::<Value>("tier")? {
        Value::Nil => None,
        Value::String(s) if s == "small" => Some(Tier::Small),
        Value::String(s) if s == "large" => Some(Tier::Large),
        _ => return Err(format!("{what}: `tier` must be \"small\" or \"large\"").into()),
    };
    let thinks = match t.get::<Value>("thinks")? {
        Value::Nil => None,
        Value::Boolean(b) => Some(b),
        _ => return Err(format!("{what}: `thinks` must be true or false").into()),
    };
    let write_blocks = match t.get::<Value>("write_blocks")? {
        Value::Nil => None,
        Value::Boolean(b) => Some(b),
        _ => return Err(format!("{what}: `write_blocks` must be true or false").into()),
    };
    let reasoning = reasoning_levels(lua, t.get("reasoning")?, what)?;
    Ok(Endpoint { access: crate::client::Access { key, params }, context: context.filter(|n| *n > 0), parallel, price, tier, thinks, write_blocks, reasoning })
}

/// USD per million tokens (`price = { input, output, long? }`), for the
/// usage dashboard's cost column. `long = { above, input, output }` is a
/// higher rate for requests whose prompt exceeds `above` tokens (OpenAI's
/// long-context pricing).
#[derive(Debug, Clone, PartialEq)]
pub struct Price {
    pub input: f64,
    pub output: f64,
    pub long: Option<(u64, f64, f64)>,
}

impl Price {
    fn parse(t: &Table, what: &str) -> Result<Price, Box<dyn std::error::Error>> {
        let rate = |t: &Table, key: &str, ctx: &str| -> Result<f64, Box<dyn std::error::Error>> {
            match t.get::<Option<f64>>(key) {
                Ok(Some(v)) if v >= 0.0 => Ok(v),
                _ => Err(format!("{what}: `{ctx}{key}` must be a number ≥ 0 (USD per million tokens)").into()),
            }
        };
        let long = match t.get::<Option<Table>>("long")? {
            None => None,
            Some(l) => {
                let above: u64 = l.get::<Option<u64>>("above")?.ok_or_else(|| format!("{what}: `price.long.above` (prompt tokens) is required"))?;
                Some((above, rate(&l, "input", "price.long.")?, rate(&l, "output", "price.long.")?))
            }
        };
        Ok(Price { input: rate(t, "input", "price.")?, output: rate(t, "output", "price.")?, long })
    }

    /// The cost of one request, in USD.
    pub fn cost(&self, usage: &crate::client::Usage) -> f64 {
        let (input, output) = match self.long {
            Some((above, input, output)) if usage.prompt > above => (input, output),
            _ => (self.input, self.output),
        };
        (usage.prompt as f64 * input + usage.completion as f64 * output) / 1_000_000.0
    }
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
    // sandbox = true / "landlock" (the default), "podman", or false.
    let (sandbox, use_podman, use_vm) = match get("sandbox")? {
        Value::Nil | Value::Boolean(true) => (true, false, false),
        Value::Boolean(false) => (false, false, false),
        Value::String(s) if &*s.to_str()? == "landlock" => (true, false, false),
        Value::String(s) if &*s.to_str()? == "podman" => (true, true, false),
        Value::String(s) if &*s.to_str()? == "vm" => (true, false, true),
        _ => return Err("gauntlet.agent.sandbox must be true (Landlock), \"podman\", \"vm\" or false".into()),
    };
    let writable = paths(&root, get("writable")?, "writable")?;
    // reads = "project": commands read only the project, the writable dirs,
    // system dirs and toolchains (`sandbox::default_readable`, added when
    // the policy is built), and these.
    let readable = paths(&root, get("readable")?, "readable")?;
    let restrict_reads = match get("reads")? {
        Value::Nil => false,
        Value::String(s) if &*s.to_str()? == "all" => false,
        Value::String(s) if &*s.to_str()? == "project" => true,
        _ => return Err("gauntlet.agent.reads must be \"all\" (the default) or \"project\"".into()),
    };
    if !restrict_reads && !readable.is_empty() {
        return Err("gauntlet.agent.readable only applies with reads = \"project\" (everything is readable otherwise)".into());
    }
    // isolate = true: namespaces (empty home, private /tmp and PIDs, `hide`    // files, and the network forms that need them).
    let isolate = match get("isolate")? {
        Value::Nil | Value::Boolean(false) => false,
        Value::Boolean(true) => true,
        _ => return Err("gauntlet.agent.isolate must be true or false".into()),
    };
    let hide = match get("hide")? {
        Value::Nil => crate::isolate::DEFAULT_HIDE.iter().map(|s| s.to_string()).collect(),
        _ if !isolate && !use_podman && !use_vm => return Err("gauntlet.agent.hide only applies with isolate = true or sandbox = \"podman\" or \"vm\"".into()),
        Value::Table(t) => t.sequence_values::<String>().collect::<mlua::Result<_>>()?,
        _ => return Err("gauntlet.agent.hide must be a list of file name patterns like \".env.*\"".into()),
    };
    let net = get("network")?;
    let hosts = match &net {
        Value::Table(t) => t.get::<Option<Vec<String>>>("hosts")?,
        _ => None,
    };
    if hosts.is_some() && !isolate && !use_vm {
        return Err("gauntlet.agent.network = { hosts = ... } needs isolate = true (only a network namespace can force traffic through the proxy)".into());
    }
    let hardening = Hardening {
        connect: if hosts.is_some() { None } else { network(net)? },
        limits: limits(get("limits")?)?,
        keep_env: keep_env(get("keep_env")?)?,
        readable: restrict_reads.then_some(readable),
        isolate,
        hide,
        hosts,
    };
    let review = match get("review")? {
        Value::Nil | Value::Boolean(false) => false,
        Value::Boolean(true) if hardening.isolate => true,
        Value::Boolean(true) => return Err("gauntlet.agent.review = true needs isolate = true (bash writes go to the overlay inside its namespace)".into()),
        _ => return Err("gauntlet.agent.review must be true or false".into()),
    };
    let podman = if use_podman { Some(podman_settings(get("podman")?, &hardening, review)?) } else { None };
    let vm = if use_vm { Some(vm_settings(get("vm")?, &hardening, review)?) } else { None };
    Ok(Some(AgentSettings { root, mode, allow, sandbox, writable, hardening, review, podman, vm }))
}

/// A module, what it asks for, and whether that's approved (it runs) or not
/// (its commands are placeholders that ask).
#[derive(Debug, Clone)]
pub struct ModuleStatus {
    pub file: PathBuf,
    pub needs: Vec<String>,
    pub approved: bool,
}

/// A list of paths for `gauntlet.agent.<key>`: `~/` expands to $HOME and
/// relative paths are against the working directory. They must exist
/// (Landlock rules need a file), and come back canonical.
fn paths(root: &Path, value: Value, key: &str) -> Result<Vec<PathBuf>, Box<dyn std::error::Error>> {
    let table = match value {
        Value::Nil => return Ok(Vec::new()),
        Value::Table(t) => t,
        _ => return Err(format!("gauntlet.agent.{key} must be a list of paths").into()),
    };
    let mut out = Vec::new();
    for path in table.sequence_values::<String>() {
        let path = path?;
        let expanded = match path.strip_prefix("~/") {
            Some(rest) => PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(rest),
            None => PathBuf::from(&path),
        };
        out.push(root.join(expanded).canonicalize().map_err(|e| format!("gauntlet.agent.{key}: {path}: {e}"))?);
    }
    Ok(out)
}

/// `sandbox = "podman"` with `podman = { image, args }`, and the settings
/// that only mean something for the Landlock sandbox ruled out.
fn podman_settings(value: Value, hardening: &Hardening, review: bool) -> Result<crate::podman::Settings, Box<dyn std::error::Error>> {
    let landlock_only = [
        (hardening.isolate, "isolate (a container is isolated already)"),
        (review, "review (not available with podman yet)"),
        (hardening.readable.is_some(), "reads/readable (the container only sees the project)"),
        (hardening.hosts.is_some(), "network = { hosts } (podman can't force traffic through the proxy; use isolate or sandbox = \"vm\")"),
        (hardening.connect.as_ref().is_some_and(|p| !p.is_empty()), "a network port list (podman offers \"all\" or \"none\")"),
    ];
    if let Some((_, what)) = landlock_only.iter().find(|(set, _)| *set) {
        return Err(format!("gauntlet.agent: {what} doesn't go with sandbox = \"podman\"").into());
    }
    let mut settings = crate::podman::Settings::default();
    match value {
        Value::Nil => {}
        Value::Table(t) => {
            if let Some(image) = t.get::<Option<String>>("image")? {
                settings.image = image;
            }
            settings.args = t.get::<Option<Vec<String>>>("args")?.unwrap_or_default();
        }
        _ => return Err("gauntlet.agent.podman must be a table like { image = \"docker.io/library/rust:latest\" }".into()),
    }
    Ok(settings)
}

/// `sandbox = "vm"` with `vm = { memory, cpus, kernel, initrd }`, and the
/// settings that don't apply to a VM ruled out.
fn vm_settings(value: Value, hardening: &Hardening, review: bool) -> Result<crate::vm::Settings, Box<dyn std::error::Error>> {
    let not_for_vm = [
        (hardening.isolate, "isolate (the VM is isolated already)"),
        (review, "review (not available with the VM yet)"),
        (hardening.readable.is_some(), "reads/readable (the VM only sees the project and the Nix store)"),
        (hardening.connect.as_ref().is_some_and(|p| !p.is_empty()), "a network port list (the VM offers \"all\", \"none\" or { hosts })"),
    ];
    if let Some((_, what)) = not_for_vm.iter().find(|(set, _)| *set) {
        return Err(format!("gauntlet.agent: {what} doesn't go with sandbox = \"vm\"").into());
    }
    let mut settings = crate::vm::Settings::default();
    match value {
        Value::Nil => {}
        Value::Table(t) => {
            if let Some(m) = t.get::<Option<String>>("memory")? {
                settings.memory = m;
            }
            if let Some(c) = t.get::<Option<u32>>("cpus")? {
                settings.cpus = c.max(1);
            }
            settings.kernel = t.get::<Option<String>>("kernel")?.map(PathBuf::from);
            settings.initrd = t.get::<Option<String>>("initrd")?.map(PathBuf::from);
            if settings.kernel.is_some() != settings.initrd.is_some() {
                return Err("gauntlet.agent.vm: set both kernel and initrd, or neither (then nix/vm.nix is built)".into());
            }
        }
        _ => return Err("gauntlet.agent.vm must be a table like { memory = \"4G\", cpus = 4 }".into()),
    }
    Ok(settings)
}

/// `gauntlet.agent.network`: outgoing TCP for sandboxed commands. "all" (the
/// default), "web" (ports 80 and 443), "none", or a list of ports.
fn network(value: Value) -> Result<Option<Vec<u16>>, Box<dyn std::error::Error>> {
    const USAGE: &str = "gauntlet.agent.network must be \"all\", \"web\", \"none\", a list of ports, or { hosts = { ... } }";
    Ok(match value {
        Value::Nil => None,
        Value::String(s) => match &*s.to_str()? {
            "all" => None,
            "web" => Some(vec![80, 443]),
            "none" => Some(Vec::new()),
            _ => return Err(USAGE.into()),
        },
        Value::Table(t) => {
            let mut ports = Vec::new();
            for port in t.sequence_values::<Value>() {
                match port? {
                    Value::Integer(n) if (1..=65535).contains(&n) => ports.push(n as u16),
                    other => return Err(format!("{USAGE}; bad port {other:?}").into()),
                }
            }
            Some(ports)
        }
        _ => return Err(USAGE.into()),
    })
}

/// `gauntlet.agent.limits = { cpu = 3600, file_size = "16G", processes = 4096,
/// memory = "8G" }`: each a number (sizes in bytes, or with K/M/G/T), or false
/// to turn off a default. Unset ones keep the defaults (`Limits::default`).
fn limits(value: Value) -> Result<Limits, Box<dyn std::error::Error>> {
    let mut limits = Limits::default();
    let table = match value {
        Value::Nil => return Ok(limits),
        Value::Table(t) => t,
        _ => return Err("gauntlet.agent.limits must be a table like { cpu = 3600, file_size = \"16G\" }".into()),
    };
    for pair in table.pairs::<String, Value>() {
        let (key, value) = pair?;
        let slot = match key.as_str() {
            "cpu" => &mut limits.cpu,
            "file_size" => &mut limits.file_size,
            "processes" => &mut limits.processes,
            "memory" => &mut limits.memory,
            other => return Err(format!("gauntlet.agent.limits: unknown limit {other} (cpu, file_size, processes, memory)").into()),
        };
        *slot = match value {
            Value::Boolean(false) => None,
            Value::Integer(n) if n > 0 => Some(n as u64),
            Value::Number(n) if n > 0.0 => Some(n as u64),
            Value::String(s) => Some(size(&s.to_str()?).ok_or_else(|| format!("gauntlet.agent.limits.{key}: bad size {:?}", s.to_string_lossy()))?),
            _ => return Err(format!("gauntlet.agent.limits.{key} must be a positive number, a size like \"16G\", or false").into()),
        };
    }
    Ok(limits)
}

/// "512", "64K", "16G" → bytes (powers of 1024).
fn size(text: &str) -> Option<u64> {
    let text = text.trim();
    let (digits, shift) = match text.char_indices().last()? {
        (i, 'K' | 'k') => (&text[..i], 10),
        (i, 'M' | 'm') => (&text[..i], 20),
        (i, 'G' | 'g') => (&text[..i], 30),
        (i, 'T' | 't') => (&text[..i], 40),
        _ => (text, 0),
    };
    digits.trim().parse::<u64>().ok().filter(|n| *n > 0)?.checked_mul(1 << shift)
}

/// `gauntlet.agent.keep_env`: secret-looking variables to pass to commands anyway.
fn keep_env(value: Value) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    match value {
        Value::Nil => Ok(Vec::new()),
        Value::Table(t) => Ok(t.sequence_values::<String>().collect::<mlua::Result<_>>()?),
        _ => Err("gauntlet.agent.keep_env must be a list of variable names".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load_str(name: &str, lua: &str) -> Result<Config, String> {
        let dir = std::env::temp_dir().join(format!("gauntlet-config-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("gauntlet.lua"), format!("gauntlet.results = false\ngauntlet.modules = false\n{lua}")).unwrap();
        load(&dir.join("gauntlet.lua")).map_err(|e| e.to_string())
    }

    #[test]
    fn chat_reasoning_is_validated_at_load() {
        assert_eq!(load_str("reasoning-none", "").unwrap().chat.reasoning, None);
        assert_eq!(load_str("reasoning-default", "gauntlet.chat = { reasoning = \"default\" }").unwrap().chat.reasoning, None);
        assert_eq!(load_str("reasoning-low", "gauntlet.chat = { reasoning = \"low\" }").unwrap().chat.reasoning.as_deref(), Some("low"));
        let e = load_str("reasoning-bad", "gauntlet.chat = { reasoning = \"medium\" }").err().unwrap();
        assert!(e.contains("gauntlet.chat.reasoning: reasoning must be"), "{e}");
    }

    #[test]
    fn model_traits_parse_inherit_and_resolve() {
        let cfg = load_str(
            "traits",
            r#"
            gauntlet.thinks = false
            gauntlet.models = {
                "local",
                { name = "big", model = "local-big", tier = "large", thinks = true },
                { name = "claude", model = "c", server = "https://c/v1", reasoning = false },
                { name = "gemini", model = "g", server = "https://g/v1", tier = "small",
                  reasoning = { off = false, high = { thinking = { budget = 9 } } } },
                { name = "plain", model = "local-plain", write_blocks = false },
                { name = "haiku", model = "h", server = "https://c/v1", write_blocks = true },
            }
            "#,
        )
        .unwrap();
        let [local, big, claude, gemini] = [0, 1, 2, 3].map(|i| cfg.targets[i].traits.clone());
        // Defaults: local small, hosted large; only entries without a server inherit.
        assert_eq!([&local, &big, &claude, &gemini].map(|t| t.tier), [Tier::Small, Tier::Large, Tier::Large, Tier::Small]);
        assert_eq!([&local, &big, &claude, &gemini].map(|t| t.thinks), [false, true, true, true]);
        // Files from code blocks: only where an entry (or the top level) asks for it.
        assert_eq!([&local, &big, &claude, &gemini].map(|t| t.write_blocks), [false; 4]);
        assert_eq!([4, 5].map(|i| cfg.targets[i].traits.write_blocks), [false, true]);
        let top = load_str("blocks-top", "gauntlet.write_blocks = true\ngauntlet.models = { 'a', { name = 'h', model = 'h', server = 'https://c/v1' } }").unwrap();
        assert_eq!([0, 1].map(|i| top.targets[i].traits.write_blocks), [true, false]);

        assert_eq!(local.reasoning_fields("off"), Some(crate::client::reasoning_extra("off", true)));
        assert_eq!(gemini.reasoning_fields("low"), Some(serde_json::json!({ "reasoning_effort": "low" })));
        assert_eq!(gemini.reasoning_fields("high"), Some(serde_json::json!({ "thinking": { "budget": 9 } })));
        assert_eq!((gemini.reasoning_fields("off"), claude.reasoning_fields("high")), (None, None));

        // An unsupported level leaves the model at its default.
        assert!(local.thinking(Some("high")) && !local.thinking(None) && !big.thinking(Some("off")));
        assert!(gemini.thinking(Some("off")) && claude.thinking(Some("off")));
        assert_eq!((gemini.effective(Some("off")), gemini.effective(Some("low"))), (None, Some("low")));
        assert_eq!(gemini.unsupported("gemini", "low"), None);
        assert!(gemini.unsupported("gemini", "off").unwrap().contains("it supports low, high"));
        // e in the Team view cycles the supported levels only.
        assert_eq!([None, Some("low"), Some("high"), Some("off")].map(|l| gemini.next_level(l)), [Some("low"), Some("high"), None, Some("low")]);
        assert_eq!((claude.level_label("high"), local.level_label("high")), ("high n/a".to_string(), "high".to_string()));

        // Traits alone don't make tasks run again.
        let mut other = cfg.targets[0].clone();
        other.traits.tier = Tier::Large;
        assert!(other != cfg.targets[0] && other.same_for_tasks(&cfg.targets[0]));
        assert!(!cfg.targets[1].same_for_tasks(&cfg.targets[0]));

        for (i, (body, wanted)) in [
            ("gauntlet.tier = 'huge'", "`tier` must be"),
            ("gauntlet.thinks = 'no'", "`thinks` must be"),
            ("gauntlet.write_blocks = 1", "`write_blocks` must be"),
            ("gauntlet.reasoning = 'low'", "gauntlet.chat.reasoning"),
            ("gauntlet.reasoning = { medium = {} }", "keys are levels"),
            ("gauntlet.reasoning = { low = true }", "`reasoning.low` must be"),
            ("gauntlet.reasoning = { low = { 1 } }", "not a list"),
        ]
        .into_iter()
        .enumerate()
        {
            let e = load_str(&format!("traits-bad-{i}"), body).err().unwrap_or_default();
            assert!(e.contains(wanted), "{body}: {e}");
        }
    }

    #[test]
    fn prompts_settings_are_validated_at_load() {
        let load_fn = r#"local texts = { a = "A text", b = "B text" }
            local function load(n) return assert(texts[n], "no prompt " .. n) end"#;
        let cfg = load_str(
            "prompts-ok",
            &format!(r#"{load_fn}
            gauntlet.models = {{ "m1", "small" }}
            gauntlet.prompts = {{ load = load, pick = function() return nil end, default = "a",
                router = "hybrid", router_model = "small", catalog = {{ {{ name = "b", when = "for b" }} }} }}"#),
        )
        .unwrap();
        let p = cfg.prompts.unwrap();
        assert_eq!((p.router, p.router_model.as_deref(), p.default.clone()), (Router::Hybrid, Some("small"), vec!["a".to_string()]));
        assert_eq!(p.text(&["a".into(), "b".into()]).unwrap(), "A text\n\nB text");

        let fails = |name: &str, body: &str, wanted: &str| {
            let e = load_str(name, &format!("{load_fn}\n{body}")).err().unwrap_or_default();
            assert!(e.contains(wanted), "{name}: {e}");
        };
        fails("prompts-default", r#"gauntlet.prompts = { load = load, pick = print, default = "nope" }"#, "no prompt nope");
        fails("prompts-model", r#"gauntlet.prompts = { load = load, pick = print, router = "llm", router_model = "gone", catalog = { { name = "a" } } }"#, "router_model 'gone'");
        fails("prompts-router", r#"gauntlet.prompts = { load = load, pick = print, router = "magic" }"#, "\"llm\", \"hybrid\" or \"dmodel\""); // the full list is in the message
        fails("prompts-catalog", r#"gauntlet.prompts = { load = load, pick = print, router = "hybrid" }"#, "needs a `catalog`");
        fails("prompts-pick", r#"gauntlet.prompts = { load = load }"#, "needs `pick`");
    }

    #[test]
    fn hosted_targets_take_key_params_context_and_parallel() {
        let cfg = load_str(
            "hosted",
            r#"
            gauntlet.key = "LOCAL_KEY"
            gauntlet.context = 32768
            gauntlet.models = {
                "local-model",
                { name = "gpt", model = "gpt-5", server = "https://api.openai.com/v1", key = "OPENAI_API_KEY",
                  params = { max_tokens = false, max_completion_tokens = 8192 }, context = 400000, parallel = 4 },
                { name = "other", model = "m2", parallel = 2 },
            }
            "#,
        )
        .unwrap();
        let [local, gpt, other] = &cfg.targets[..] else { panic!("{:?}", cfg.targets) };
        // Entries without their own server inherit the top-level key and context.
        assert_eq!((local.access.key.as_deref(), local.context, local.parallel), (Some("LOCAL_KEY"), Some(32768), None));
        assert_eq!((other.access.key.as_deref(), other.context, other.parallel), (Some("LOCAL_KEY"), Some(32768), Some(2)));
        assert_eq!(gpt.server, "https://api.openai.com/v1");
        assert_eq!(gpt.access.key.as_deref(), Some("OPENAI_API_KEY"));
        assert_eq!(gpt.access.params, Some(serde_json::json!({ "max_tokens": false, "max_completion_tokens": 8192 })));
        assert_eq!((gpt.context, gpt.parallel), (Some(400000), Some(4)));
    }

    #[test]
    fn key_must_name_a_variable() {
        let err = load_str("rawkey", r#"gauntlet.models = { { model = "m", server = "https://x/v1", key = "sk-abc123" } }"#).err().unwrap();
        assert!(err.contains("not the key itself"), "{err}");
        let err = load_str("badparams", r#"gauntlet.params = "x""#).err().unwrap();
        assert!(err.contains("`params` must be a table"), "{err}");
    }

    #[test]
    fn agent_hardening_settings_parse() {
        let hardening = |name: &str, agent: &str| load_str(name, &format!("gauntlet.agent = {agent}")).map(|c| c.agent.unwrap().hardening);
        // Defaults: any network, 1 h CPU and 16 GiB files per process, nothing kept.
        let d = hardening("h-default", "true").unwrap();
        assert_eq!(d, Hardening::default());
        assert_eq!((d.connect, d.limits.cpu, d.limits.file_size, d.limits.processes), (None, Some(3600), Some(16 << 30), None));

        let h = hardening("h-set", r#"{ network = "web", limits = { cpu = 60, file_size = "1G", memory = "512M", processes = 2048 }, keep_env = { "NPM_TOKEN" } }"#).unwrap();
        assert_eq!(h.connect, Some(vec![80, 443]));
        assert_eq!(h.limits, Limits { cpu: Some(60), file_size: Some(1 << 30), processes: Some(2048), memory: Some(512 << 20) });
        assert_eq!(h.keep_env, ["NPM_TOKEN"]);
        assert_eq!(hardening("h-none", r#"{ network = "none" }"#).unwrap().connect, Some(vec![]));
        assert_eq!(hardening("h-ports", r#"{ network = { 443, 5432 } }"#).unwrap().connect, Some(vec![443, 5432]));
        assert_eq!(hardening("h-off", r#"{ limits = { cpu = false } }"#).unwrap().limits.cpu, None);
        // reads = "project" keeps just the extras here; the policy adds the project and system dirs.
        assert_eq!(hardening("h-reads", r#"{ reads = "all" }"#).unwrap().readable, None);
        let i = hardening("h-isolate", r#"{ isolate = true, hide = { "*.pem" }, network = { hosts = { "crates.io", "*.github.com" } } }"#).unwrap();
        assert_eq!((i.isolate, i.hide.clone(), i.hosts.clone(), i.connect.clone()), (true, vec!["*.pem".to_string()], Some(vec!["crates.io".to_string(), "*.github.com".to_string()]), None));
        assert_eq!(hardening("h-isolate-default", "{ isolate = true }").unwrap().hide, [".env", ".env.*"]);
        let tmp = std::env::temp_dir().canonicalize().unwrap();
        let h = hardening("h-project", &format!(r#"{{ reads = "project", readable = {{ "{}" }} }}"#, tmp.display())).unwrap();
        assert_eq!(h.readable, Some(vec![tmp]));

        for (name, agent, expect) in [
            ("e-net", r#"{ network = "lan" }"#, "network must be"),
            ("e-port", r#"{ network = { 70000 } }"#, "bad port"),
            ("e-limit", r#"{ limits = { disk = 1 } }"#, "unknown limit disk"),
            ("e-size", r#"{ limits = { memory = "lots" } }"#, "bad size"),
            ("e-keep", r#"{ keep_env = "X" }"#, "keep_env must be"),
            ("e-reads", r#"{ reads = "home" }"#, "reads must be"),
            ("e-hide", r#"{ hide = { "*.pem" } }"#, "hide only applies with isolate"),
            ("e-hosts", r#"{ network = { hosts = { "crates.io" } } }"#, "needs isolate = true"),
            ("e-isolate", r#"{ isolate = "yes" }"#, "isolate must be true or false"),
            ("e-readable", r#"{ readable = { "/tmp" } }"#, "only applies with reads"),
            ("e-missing", r#"{ reads = "project", readable = { "/no/such/dir" } }"#, "readable: /no/such/dir"),
        ] {
            let err = hardening(name, agent).err().expect(name);
            assert!(err.contains(expect), "{name}: {err}");
        }
    }

    #[test]
    fn backends_and_review_parse_with_their_rules() {
        let agent = |name: &str, a: &str| load_str(name, &format!("gauntlet.agent = {a}")).map(|c| c.agent.unwrap());
        let p = agent("b-podman", r#"{ sandbox = "podman", network = "none", podman = { image = "docker.io/library/rust:latest", args = { "--cpus=2" } } }"#).unwrap();
        assert_eq!(p.podman, Some(crate::podman::Settings { image: "docker.io/library/rust:latest".into(), args: vec!["--cpus=2".into()] }));
        assert_eq!(agent("b-podman-default", r#"{ sandbox = "podman" }"#).unwrap().podman.unwrap().image, crate::podman::DEFAULT_IMAGE);
        let v = agent("b-vm", r#"{ sandbox = "vm", vm = { memory = "4G", cpus = 4 }, network = { hosts = { "crates.io" } } }"#).unwrap();
        assert_eq!(v.vm.as_ref().map(|s| (s.memory.as_str(), s.cpus)), Some(("4G", 4)));
        assert_eq!(v.hardening.hosts, Some(vec!["crates.io".to_string()]), "the VM takes a host allowlist without isolate");
        assert!(agent("b-review", "{ isolate = true, review = true }").unwrap().review);
        for (name, a, expect) in [
            ("e-review", "{ review = true }", "review = true needs isolate = true"),
            ("e-podman-isolate", r#"{ sandbox = "podman", isolate = true }"#, "isolate (a container is isolated already) doesn't go with sandbox = \"podman\""),
            ("e-podman-hosts", r#"{ sandbox = "podman", network = { hosts = { "x" } } }"#, "needs isolate = true"),
            ("e-podman-ports", r#"{ sandbox = "podman", network = "web" }"#, "port list"),
            ("e-vm-review", r#"{ sandbox = "vm", isolate = true, review = true }"#, "isolate (the VM is isolated already)"),
            ("e-vm-kernel", r#"{ sandbox = "vm", vm = { kernel = "/k" } }"#, "set both kernel and initrd"),
            ("e-sandbox", r#"{ sandbox = "docker" }"#, "\"podman\", \"vm\" or false"),
        ] {
            let err = agent(name, a).err().expect(name);
            assert!(err.contains(expect), "{name}: {err}");
        }
    }

    #[test]
    fn prices_parse_with_an_optional_long_tier() {
        let cfg = load_str(
            "price",
            r#"
            gauntlet.price = { input = 1, output = 2 }
            gauntlet.models = {
                "local",
                { model = "gpt", server = "https://x/v1", price = { input = 2, output = 10, long = { above = 272000, input = 4, output = 15 } } },
                { model = "free", server = "https://y/v1" },
            }
            "#,
        )
        .unwrap();
        assert_eq!(cfg.targets[0].price, Some(Price { input: 1.0, output: 2.0, long: None }));
        assert_eq!(cfg.targets[1].price, Some(Price { input: 2.0, output: 10.0, long: Some((272000, 4.0, 15.0)) }));
        // The top-level price is for gauntlet.server's models, not for ones with their own server.
        assert_eq!(cfg.targets[2].price, None);
        let err = load_str("badprice", r#"gauntlet.price = { input = -1, output = 2 }"#).err().unwrap();
        assert!(err.contains("`price.input` must be a number"), "{err}");
        let err = load_str("nolong", r#"gauntlet.price = { input = 1, output = 2, long = { input = 3, output = 4 } }"#).err().unwrap();
        assert!(err.contains("`price.long.above`"), "{err}");
    }
}

#[cfg(test)]
mod session_config_tests {
    use super::*;

    fn dir(name: &str, config: &str, session: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("gauntlet-session-config-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("gauntlet.lua"), format!("gauntlet.results = false\ngauntlet.modules = false\n{config}")).unwrap();
        std::fs::write(dir.join("session.lua"), session).unwrap();
        dir
    }

    #[test]
    fn session_config_overrides_the_config() {
        let d = dir(
            "override",
            "gauntlet.chat = { temperature = 0.7, system = \"base\" }\ngauntlet.team_models = { architect = \"a\" }",
            "gauntlet.chat.temperature = 0.1\ngauntlet.team_models.architect = \"b\"\ngauntlet.editor = \"code --wait\"",
        );
        let base = load(&d.join("gauntlet.lua")).unwrap();
        assert_eq!((base.chat.temperature, base.editor.clone()), (0.7, vec!["vim".to_string()]));
        let cfg = load_with(&d.join("gauntlet.lua"), &[&d.join("session.lua")]).unwrap();
        assert_eq!(cfg.chat.temperature, 0.1);
        // Values it doesn't touch stay.
        assert_eq!(cfg.chat.system.as_deref(), Some("base"));
        assert_eq!(cfg.editor, ["code", "--wait"]);
        let architect: String = cfg.lua.load("return gauntlet.team_models.architect").eval().unwrap();
        assert_eq!(architect, "b");
        // A missing session config is fine.
        assert!(load_with(&d.join("gauntlet.lua"), &[&d.join("nope.lua")]).is_ok());
    }

    #[test]
    fn session_config_errors_name_it_and_tasks_are_refused() {
        let d = dir("errors", "task(\"t\", { prompt = \"hi\" })", "gauntlet.chat = gauntlet.chat or {}\ngauntlet.chat.temperature = = 1");
        let err = load_with(&d.join("gauntlet.lua"), &[&d.join("session.lua")]).err().unwrap().to_string();
        assert!(err.contains("session.lua:2"), "{err}");

        std::fs::write(d.join("session.lua"), "task(\"x\", { prompt = \"hi\" })").unwrap();
        let err = load_with(&d.join("gauntlet.lua"), &[&d.join("session.lua")]).err().unwrap().to_string();
        assert!(err.contains("task() belongs in the config file"), "{err}");
        // The config's own task() still works afterwards (it's restored).
        assert_eq!(load(&d.join("gauntlet.lua")).unwrap().tasks.len(), 1);

        std::fs::write(d.join("session.lua"), "gauntlet.editor = \"  \"").unwrap();
        let err = load_with(&d.join("gauntlet.lua"), &[&d.join("session.lua")]).err().unwrap().to_string();
        assert!(err.contains("gauntlet.editor is empty"), "{err}");
    }
}

#[cfg(test)]
mod shipped_config_tests {
    /// The default gauntlet.lua: the chat (and the team agents that follow it)
    /// run up to 4096 requests per prompt.
    #[test]
    fn default_config_allows_4096_turns() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("gauntlet.lua");
        let cfg = super::load(&path).unwrap();
        assert_eq!(cfg.chat.max_turns, 4096);
    }

    #[test]
    fn tasks_default_to_4096_turns() {
        let dir = std::env::temp_dir().join(format!("gauntlet-task-turns-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = "gauntlet.results = false\ngauntlet.modules = false\ntask(\"a\", { prompt = \"hi\" })\ntask(\"b\", { prompt = \"hi\", max_turns = 3 })";
        std::fs::write(dir.join("gauntlet.lua"), config).unwrap();
        let cfg = super::load(&dir.join("gauntlet.lua")).unwrap();
        let turns: Vec<u32> = cfg.tasks.iter().map(|t| t.max_turns).collect();
        assert_eq!(turns, [4096, 3]);
    }
}
