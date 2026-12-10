use mlua::{Function, Lua, LuaSerdeExt, MultiValue, SerializeOptions, Table, Value};
use regex::Regex;

use crate::client::Outcome;

/// One expectation declared in a task's `expect` field.
#[derive(Debug, Clone)]
pub enum Expect {
    Contains(String),
    NotContains(String),
    Matches(Regex),
    Json,
    Finish(String),
    /// The model called this tool at least once.
    Called(String),
    /// `function(reply, info) return ok, reason end`
    Func { label: String, key: String, func: Function },
}

impl Expect {
    /// Identity used to decide whether a task changed across config reloads.
    /// Functions are identified by their source text, so edits to helpers
    /// they call (or upvalues they capture) are not noticed.
    pub fn key(&self) -> String {
        match self {
            Expect::Contains(s) => format!("contains:{s}"),
            Expect::NotContains(s) => format!("not_contains:{s}"),
            Expect::Matches(re) => format!("matches:{}", re.as_str()),
            Expect::Json => "json".into(),
            Expect::Finish(s) => format!("finish:{s}"),
            Expect::Called(s) => format!("called:{s}"),
            Expect::Func { key, .. } => key.clone(),
        }
    }
}

/// The config chunk being executed, for fingerprinting check functions.
pub struct Source<'a> {
    /// Chunk name as given to `Lua::load` (`@path`).
    pub name: &'a str,
    pub text: &'a str,
}

#[derive(Debug, Clone)]
pub struct CheckResult {
    pub label: String,
    pub ok: bool,
    pub detail: Option<String>,
}

/// Built-in keys, in the order they are evaluated and displayed.
const BUILTINS: &[&str] = &["finish", "called", "json", "contains", "not_contains", "matches"];

/// Parse a task's `expect` value: nil, a function, or a table of built-ins
/// (`contains`, `not_contains`, `matches`, `called`: string or list of
/// strings; `json = true`; `finish = "stop"`) whose array part may hold functions.
pub fn parse(task: &str, value: Value, src: &Source) -> mlua::Result<Vec<Expect>> {
    let err = |msg: String| mlua::Error::runtime(format!("task '{task}': expect: {msg}"));
    let table = match value {
        Value::Nil => return Ok(Vec::new()),
        Value::Function(func) => return Ok(vec![func_expect(func, src)]),
        Value::Table(t) => t,
        other => return Err(err(format!("expected function or table, got {}", other.type_name()))),
    };

    for pair in table.pairs::<Value, Value>() {
        let (key, _) = pair?;
        match &key {
            Value::Integer(_) => {}
            Value::String(s) if BUILTINS.contains(&&*s.to_str()?) => {}
            other => return Err(err(format!("unknown key {}", other.to_string()?))),
        }
    }

    let mut out = Vec::new();
    for &key in BUILTINS {
        let value: Value = table.get(key)?;
        if value.is_nil() {
            continue;
        }
        match key {
            "finish" => out.push(Expect::Finish(string(&value).ok_or_else(|| err("finish must be a string".into()))?)),
            "json" => {
                if value.as_boolean() != Some(true) {
                    return Err(err("json must be `true`".into()));
                }
                out.push(Expect::Json);
            }
            _ => {
                for s in strings(&value).ok_or_else(|| err(format!("{key} must be a string or list of strings")))? {
                    out.push(match key {
                        "contains" => Expect::Contains(s),
                        "not_contains" => Expect::NotContains(s),
                        "called" => Expect::Called(s),
                        _ => Expect::Matches(Regex::new(&s).map_err(|e| err(e.to_string()))?),
                    });
                }
            }
        }
    }
    for value in table.sequence_values::<Value>() {
        match value? {
            Value::Function(func) => out.push(func_expect(func, src)),
            other => return Err(err(format!("list entries must be functions, got {}", other.type_name()))),
        }
    }
    Ok(out)
}

fn func_expect(func: Function, src: &Source) -> Expect {
    let info = func.info();
    let label = match (&info.short_src, info.line_defined) {
        (Some(src), Some(line)) => format!("fn {}:{line}", src.rsplit('/').next().unwrap_or(src)),
        _ => "fn".to_string(),
    };
    let key = func_key(&func, src);
    Expect::Func { label, key, func }
}

/// Identify a Lua function by its source text (when defined in the config
/// chunk itself), so reloads can tell whether it changed.
pub fn func_key(func: &Function, src: &Source) -> String {
    let info = func.info();
    match (info.source.as_deref(), info.line_defined, info.last_line_defined) {
        (Some(name), Some(first), Some(last)) if name == src.name && first >= 1 => {
            let body: Vec<&str> = src.text.lines().skip(first - 1).take(last + 1 - first).collect();
            format!("fn:{}", body.join("\n"))
        }
        _ => format!("fn:{:?}:{:?}", info.source, info.line_defined),
    }
}

fn string(value: &Value) -> Option<String> {
    value.as_str().map(|s| s.to_string())
}

fn strings(value: &Value) -> Option<Vec<String>> {
    match value {
        Value::String(_) => string(value).map(|s| vec![s]),
        Value::Table(t) => t.clone().sequence_values::<Value>().map(|v| v.ok().as_ref().and_then(string)).collect(),
        _ => None,
    }
}

/// Run every expectation against a finished reply. Must be called on the
/// thread that owns `lua`.
pub fn evaluate(lua: &Lua, expect: &[Expect], outcome: &Outcome) -> Vec<CheckResult> {
    expect.iter().map(|e| evaluate_one(lua, e, outcome)).collect()
}

fn evaluate_one(lua: &Lua, expect: &Expect, outcome: &Outcome) -> CheckResult {
    let reply = outcome.content.as_str();
    let (label, ok, detail) = match expect {
        Expect::Contains(s) => (format!("contains {s:?}"), reply.contains(s.as_str()), None),
        Expect::NotContains(s) => (format!("not_contains {s:?}"), !reply.contains(s.as_str()), None),
        Expect::Matches(re) => (format!("matches /{re}/"), re.is_match(reply), None),
        Expect::Finish(want) => {
            let ok = outcome.finish == *want;
            (format!("finish = {want}"), ok, (!ok).then(|| format!("got {}", outcome.finish)))
        }
        Expect::Called(name) => {
            let ok = outcome.tool_calls.iter().any(|c| c.name == *name);
            let called: Vec<&str> = outcome.tool_calls.iter().map(|c| c.name.as_str()).collect();
            let detail = (!ok).then(|| match called.as_slice() {
                [] => "no tool calls".to_string(),
                names => format!("called {}", names.join(", ")),
            });
            (format!("called {name}"), ok, detail)
        }
        Expect::Json => match serde_json::from_str::<serde_json::Value>(strip_fence(reply)) {
            Ok(_) => ("json".into(), true, None),
            Err(e) => ("json".into(), false, Some(e.to_string())),
        },
        Expect::Func { label, func, .. } => {
            let (ok, detail) = call(lua, func, outcome);
            (label.clone(), ok, detail)
        }
    };
    CheckResult { label, ok, detail }
}

fn call(lua: &Lua, func: &Function, outcome: &Outcome) -> (bool, Option<String>) {
    let result = info_table(lua, outcome).and_then(|info| func.call::<MultiValue>((outcome.content.as_str(), info)));
    match result {
        Err(e) => {
            let msg = e.to_string();
            let msg = msg.lines().next().unwrap_or("");
            (false, Some(format!("error: {}", msg.trim_start_matches("runtime error: "))))
        }
        Ok(values) => {
            let mut values = values.into_iter();
            let ok = !matches!(values.next(), None | Some(Value::Nil) | Some(Value::Boolean(false)));
            let detail = values.next().and_then(|v| v.to_string().ok()).filter(|s| s != "nil");
            let detail = detail.or_else(|| (!ok).then(|| "returned false".to_string()));
            (ok, detail)
        }
    }
}

/// Second argument to check functions.
fn info_table(lua: &Lua, outcome: &Outcome) -> mlua::Result<Table> {
    let info = lua.create_table()?;
    info.set("finish", outcome.finish.as_str())?;
    info.set("reasoning", outcome.reasoning.as_str())?;
    info.set("elapsed", outcome.elapsed.as_secs_f64())?;
    info.set("ttft", outcome.ttft.map(|d| d.as_secs_f64()))?;
    info.set("turns", outcome.turns)?;
    if let Some(u) = &outcome.usage {
        info.set("prompt_tokens", u.prompt)?;
        info.set("completion_tokens", u.completion)?;
    }
    let calls = lua.create_table()?;
    for c in &outcome.tool_calls {
        let call = lua.create_table()?;
        call.set("name", c.name.as_str())?;
        call.set("raw_arguments", c.arguments.as_str())?;
        call.set("arguments", json_to_lua(lua, &c.arguments)?)?;
        call.set("result", c.result.as_deref())?;
        calls.push(call)?;
    }
    info.set("tool_calls", calls)?;
    Ok(info)
}

/// Decode a JSON string into a Lua value (`nil` if it is not valid JSON;
/// JSON null becomes `nil` too).
pub fn json_to_lua(lua: &Lua, json: &str) -> mlua::Result<Value> {
    match serde_json::from_str::<serde_json::Value>(json) {
        Ok(v) => lua.to_value_with(&v, SerializeOptions::new().serialize_none_to_null(false).serialize_unit_to_null(false)),
        Err(_) => Ok(Value::Nil),
    }
}

/// Models often wrap JSON in a ```json fence; accept that.
fn strip_fence(s: &str) -> &str {
    let s = s.trim();
    let Some(rest) = s.strip_prefix("```") else { return s };
    let rest = rest.split_once('\n').map_or("", |(_, body)| body);
    rest.trim_end().strip_suffix("```").unwrap_or(rest).trim()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    Fail,
    /// The task declared no `expect`.
    Unchecked,
}

pub fn verdict(results: &[CheckResult]) -> Verdict {
    match results {
        [] => Verdict::Unchecked,
        r if r.iter().all(|c| c.ok) => Verdict::Pass,
        _ => Verdict::Fail,
    }
}

/// Overall result of a task across all its runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskVerdict {
    Pass,
    Fail,
    /// Every run failed to get a reply, or a task without `expect` had errors.
    Error,
    Unchecked,
}

/// Combine per-run verdicts (`None` = the request errored). A task with
/// `expect` passes when the fraction of passing runs reaches `min_pass`;
/// errored runs count as failures.
pub fn task_verdict(runs: &[Option<Verdict>], min_pass: f64) -> TaskVerdict {
    let errors = runs.iter().filter(|r| r.is_none()).count();
    if runs.is_empty() || errors == runs.len() {
        return TaskVerdict::Error;
    }
    if runs.contains(&Some(Verdict::Unchecked)) {
        return if errors > 0 { TaskVerdict::Error } else { TaskVerdict::Unchecked };
    }
    let passed = runs.iter().filter(|r| **r == Some(Verdict::Pass)).count();
    if passed as f64 / runs.len() as f64 >= min_pass - 1e-9 {
        TaskVerdict::Pass
    } else {
        TaskVerdict::Fail
    }
}
