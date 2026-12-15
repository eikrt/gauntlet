use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::config::Request;

#[derive(Debug, Clone, Default)]
pub struct Usage {
    pub prompt: u64,
    pub completion: u64,
    pub total: u64,
}

/// A tool call requested by the model.
#[derive(Debug, Clone, Default)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// Raw JSON arguments as produced by the model (may be invalid JSON).
    pub arguments: String,
    /// What the Lua handler returned; filled in by `convo`, `None` if the
    /// tool has no handler.
    pub result: Option<String>,
}

/// Variables from the config's `.env` (`load_dotenv`). They're kept here
/// rather than put in the process environment, so the agent's bash commands
/// (which inherit that environment) never see the API keys.
static DOTENV: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

/// Load `<dir>/.env` for each of `dirs` (an earlier one wins for a variable
/// set in several), replacing what an earlier load read (a config reload
/// re-reads them). A missing file is fine. Returns how many variables it set.
pub fn load_dotenv(dirs: &[&Path]) -> Result<usize, String> {
    let vars = read_dotenv(dirs)?;
    let n = vars.len();
    *DOTENV.lock().unwrap() = Some(vars);
    Ok(n)
}

/// The merged `.env` files of `dirs`, the first one winning.
fn read_dotenv(dirs: &[&Path]) -> Result<HashMap<String, String>, String> {
    let mut vars = HashMap::new();
    for dir in dirs.iter().rev() {
        let path = dir.join(".env");
        match std::fs::read_to_string(&path) {
            Ok(text) => vars.extend(parse_dotenv(&text)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("{}: {e}", path.display())),
        }
    }
    Ok(vars)
}

/// `KEY=value` lines; blank lines and `#` comments are skipped, `export ` is
/// allowed, and a value may be wrapped in single or double quotes.
fn parse_dotenv(text: &str) -> HashMap<String, String> {
    let mut vars = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((key, value)) = line.split_once('=') else { continue };
        let key = key.trim();
        if key.is_empty() || key.starts_with('#') {
            continue;
        }
        let value = value.trim();
        let value = ['"', '\'']
            .iter()
            .find_map(|q| value.strip_prefix(*q).and_then(|v| v.strip_suffix(*q)))
            .unwrap_or(value);
        vars.insert(key.to_string(), value.to_string());
    }
    vars
}

/// A secret by variable name: the environment first, then `.env`.
fn secret(var: &str) -> Option<String> {
    secret_in(var, DOTENV.lock().unwrap().as_ref())
}

fn secret_in(var: &str, dotenv: Option<&HashMap<String, String>>) -> Option<String> {
    let found = std::env::var(var).ok().filter(|v| !v.trim().is_empty());
    found
        .or_else(|| dotenv.and_then(|vars| vars.get(var).cloned()))
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// What a hosted API needs beyond the server URL: the environment variable
/// holding its API key, and request fields to override (`false` removes one).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Access {
    pub key: Option<String>,
    pub params: Option<Value>,
}

impl Access {
    /// The `Authorization` header value, looked up now (the environment,
    /// then `.env`) so a key set after launch still works.
    fn bearer(&self) -> Result<Option<String>, String> {
        let Some(var) = &self.key else { return Ok(None) };
        match secret(var) {
            Some(key) => Ok(Some(format!("Bearer {key}"))),
            None => Err(format!("${var} is not set (the API key for this model; export it or put it in .env)")),
        }
    }

    /// Apply `params` to a request body: values replace fields, `false`
    /// removes them (e.g. `max_tokens` for OpenAI's reasoning models).
    fn apply(&self, body: &mut Value) {
        let (Some(Value::Object(params)), Some(body)) = (&self.params, body.as_object_mut()) else { return };
        for (k, v) in params {
            if *v == Value::Bool(false) {
                body.remove(k);
            } else {
                body.insert(k.clone(), v.clone());
            }
        }
    }
}

/// The chat completions URL: a server given with a path (a hosted API's base
/// URL, e.g. `https://api.openai.com/v1`) gets `/chat/completions`; a bare
/// host (llama.cpp) gets `/v1/chat/completions`.
pub fn completions_url(server: &str) -> String {
    let base = server.trim_end_matches('/');
    let has_path = base.split_once("://").map_or(base, |(_, rest)| rest).contains('/');
    if has_path {
        format!("{base}/chat/completions")
    } else {
        format!("{base}/v1/chat/completions")
    }
}

/// Hosted APIs (https, or a key) have no llama.cpp `/props`.
/// Reasoning levels a background agent can run at (`app.spawn { reasoning }`).
/// No "medium": Qwen's templates only take xhigh, high, low and off (and
/// medium is what gpt-oss and OpenAI do by default anyway).
pub const REASONING: [&str; 3] = ["off", "low", "high"];

/// A reasoning level by name: "default" is `None` (the server's own).
pub fn reasoning_level(name: &str) -> Result<Option<String>, String> {
    match name {
        "default" => Ok(None),
        _ if REASONING.contains(&name) => Ok(Some(name.to_string())),
        _ => Err(format!("reasoning must be \"default\" or one of {}", REASONING.join(", "))),
    }
}

/// Request fields for a reasoning level. llama.cpp (`local`) gets one chat
/// template variable: off is `enable_thinking = false`, the others are
/// `reasoning_effort` (Qwen's templates reject both together, unless the effort
/// is "off"; templates without efforts just think as usual).
/// A hosted API gets OpenAI's `reasoning_effort` (off is "none").
pub fn reasoning_extra(level: &str, local: bool) -> serde_json::Value {
    let off = level == "off";
    if local && off {
        serde_json::json!({ "chat_template_kwargs": { "enable_thinking": false } })
    } else if local {
        serde_json::json!({ "chat_template_kwargs": { "reasoning_effort": level } })
    } else {
        serde_json::json!({ "reasoning_effort": if off { "none" } else { level } })
    }
}

pub fn has_props(server: &str, access: &Access) -> bool {
    access.key.is_none() && !server.starts_with("https://")
}

/// Result of one chat completion (or, from `Conversation::outcome`, of a
/// whole multi-turn run).
#[derive(Debug, Clone, Default)]
pub struct Outcome {
    pub content: String,
    /// Thinking text (`reasoning_content`), for models/servers that split it out.
    pub reasoning: String,
    pub tool_calls: Vec<ToolCall>,
    pub finish: String,
    pub usage: Option<Usage>,
    pub elapsed: Duration,
    /// Time to first streamed token (content, reasoning or tool call).
    pub ttft: Option<Duration>,
    /// Generation speed: the server's own figure when it reports one.
    pub tokens_per_sec: Option<f64>,
    /// Requests made (1 unless tool handlers continued the conversation).
    pub turns: u32,
}

/// A streamed fragment of the reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delta {
    Content,
    Reasoning,
    /// Tool name (prefixed with a newline and `→ `) or argument fragment.
    ToolCall,
}

/// Error message of a run aborted through `on_delta`.
pub const CANCELLED: &str = "cancelled";

/// Stream `request` from the OpenAI-compatible `/v1/chat/completions`
/// endpoint, calling `on_delta` for each fragment; returning `false` from it
/// aborts the request (dropping the connection stops llama.cpp generating).
/// Blocking; errors are flattened to strings so they can cross threads.
pub fn complete(
    server: &str,
    model: &str,
    access: &Access,
    request: &Request,
    slot: Option<usize>,
    mut on_delta: impl FnMut(Delta, &str) -> bool,
) -> Result<Outcome, String> {
    let mut body = serde_json::json!({
        "model": model,
        "messages": repair_tool_arguments(&request.messages),
        "max_tokens": request.max_tokens,
        "temperature": request.temperature,
        "stream": true,
        "stream_options": { "include_usage": true },
    });
    if let Some(tools) = &request.tools {
        body["tools"] = tools.clone();
    }
    // llama.cpp: run on this slot, whose cache still holds this
    // conversation's earlier prompt, so only the new part is processed.
    if let Some(slot) = slot {
        body["id_slot"] = slot.into();
        body["cache_prompt"] = true.into();
    }
    if let Some(serde_json::Value::Object(extra)) = &request.extra {
        for (key, value) in extra {
            body[key] = value.clone();
        }
    }
    access.apply(&mut body);

    // No overall timeout: a long generation is fine as long as tokens keep
    // arriving. The read timeout also covers prompt processing before the
    // first token.
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(600))
        .build();
    let mut post = agent.post(&completions_url(server));
    if let Some(bearer) = access.bearer()? {
        post = post.set("Authorization", &bearer);
    }
    let started = Instant::now();
    let response = post.send_json(&body).map_err(|e| match e {
        ureq::Error::Status(code, resp) => {
            format!("HTTP {code}: {}", resp.into_string().unwrap_or_default().trim())
        }
        other => other.to_string(),
    })?;

    let mut out = Outcome { finish: "?".into(), turns: 1, ..Outcome::default() };

    if response.content_type() == "application/json" {
        // Server ignored `stream`; treat it as a single chunk.
        let chunk: Value = response.into_json().map_err(|e| e.to_string())?;
        out.ttft = Some(started.elapsed());
        absorb(&mut out, &chunk, "message", &mut on_delta);
    } else {
        let mut saw_done = false;
        for line in BufReader::new(response.into_reader()).lines() {
            let line = line.map_err(|e| e.to_string())?;
            let Some(data) = line.strip_prefix("data:").map(str::trim) else { continue };
            if data == "[DONE]" {
                saw_done = true;
                break;
            }
            let chunk: Value =
                serde_json::from_str(data).map_err(|e| format!("bad stream chunk: {e}: {data}"))?;
            if let Some(err) = chunk.get("error") {
                return Err(format!("server error: {err}"));
            }
            if out.ttft.is_none() && has_output(&chunk) {
                out.ttft = Some(started.elapsed());
            }
            if !absorb(&mut out, &chunk, "delta", &mut on_delta) {
                return Err(CANCELLED.into());
            }
        }
        // A dropped connection just ends the body, so require some sign
        // that the server actually finished.
        if !saw_done && out.finish == "?" {
            return Err("stream ended before the reply finished".into());
        }
    }

    out.elapsed = started.elapsed();
    out.content = out.content.trim().to_string();
    drop_cut_calls(&mut out);
    if out.tokens_per_sec.is_none() {
        if let (Some(u), Some(ttft)) = (&out.usage, out.ttft) {
            let gen = (out.elapsed - ttft).as_secs_f64();
            if gen > 0.0 && u.completion > 1 {
                out.tokens_per_sec = Some((u.completion - 1) as f64 / gen);
            }
        }
    }
    Ok(out)
}

/// A reply cut off by the token limit can end in a call whose arguments were still being
/// written (servers stream them as they go). It can't be made, so it is dropped: the
/// reply then ends without it, as cut off, which callers report (agents get told).
/// Empty arguments are kept (llama.cpp sends them for calls without parameters).
fn drop_cut_calls(out: &mut Outcome) {
    if out.finish == "length" {
        out.tool_calls.retain(|c| c.arguments.trim().is_empty() || serde_json::from_str::<Value>(&c.arguments).is_ok());
    }
}

/// The messages with every tool call's `arguments` made valid JSON. A reply
/// cut off by `max_tokens` (or a model slip) can leave a call like
/// `{"path": "src/main.rs"`; the tool already answered it with an error, but
/// strict APIs reject the whole request while the history holds it, so it's
/// sent as `{}`. Empty arguments (llama.cpp, for calls without parameters)
/// become `{}` too.
fn repair_tool_arguments(messages: &[Value]) -> Vec<Value> {
    let mut messages = messages.to_vec();
    for message in &mut messages {
        for call in message.get_mut("tool_calls").and_then(Value::as_array_mut).into_iter().flatten() {
            if let Some(args) = call.pointer_mut("/function/arguments") {
                if !args.as_str().is_some_and(|s| serde_json::from_str::<Value>(s).is_ok()) {
                    *args = "{}".into();
                }
            }
        }
    }
    messages
}

fn has_output(chunk: &Value) -> bool {
    let Some(delta) = chunk.pointer("/choices/0/delta") else { return false };
    let text = |k: &str| delta.get(k).and_then(Value::as_str).is_some_and(|s| !s.is_empty());
    text("content") || text("reasoning_content") || delta.get("tool_calls").is_some_and(|t| !t.is_null())
}

/// Merge one response chunk into `out`. `field` is `delta` for stream
/// chunks and `message` for a whole non-streamed response; tool calls are
/// accumulated by `index` the same way in both. Returns false if `on_delta`
/// asked to stop.
fn absorb(out: &mut Outcome, chunk: &Value, field: &str, on_delta: &mut impl FnMut(Delta, &str) -> bool) -> bool {
    let mut keep_going = true;
    let choice = chunk.pointer("/choices/0");
    if let Some(msg) = choice.and_then(|c| c.get(field)) {
        for (key, kind, buf) in [
            ("reasoning_content", Delta::Reasoning, &mut out.reasoning),
            ("content", Delta::Content, &mut out.content),
        ] {
            if let Some(text) = msg.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()) {
                buf.push_str(text);
                keep_going &= on_delta(kind, text);
            }
        }
        for (n, call) in msg.get("tool_calls").and_then(Value::as_array).into_iter().flatten().enumerate() {
            let index = call.get("index").and_then(Value::as_u64).map_or(n, |i| i as usize);
            if out.tool_calls.len() <= index {
                out.tool_calls.resize_with(index + 1, ToolCall::default);
            }
            let slot = &mut out.tool_calls[index];
            if let Some(id) = call.get("id").and_then(Value::as_str) {
                slot.id = id.to_string();
            }
            if let Some(name) = call.pointer("/function/name").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                slot.name.push_str(name);
                keep_going &= on_delta(Delta::ToolCall, &format!("\n→ {name} "));
            }
            if let Some(args) = call.pointer("/function/arguments").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                slot.arguments.push_str(args);
                keep_going &= on_delta(Delta::ToolCall, args);
            }
        }
    }
    if let Some(finish) = choice.and_then(|c| c.get("finish_reason")).and_then(Value::as_str) {
        out.finish = finish.to_string();
    }
    if let Some(u) = chunk.get("usage").filter(|u| u.is_object()) {
        out.usage = Some(Usage {
            prompt: u["prompt_tokens"].as_u64().unwrap_or(0),
            completion: u["completion_tokens"].as_u64().unwrap_or(0),
            total: u["total_tokens"].as_u64().unwrap_or(0),
        });
    }
    // llama.cpp reports its own decode speed, which excludes network/queueing.
    if let Some(tps) = chunk.pointer("/timings/predicted_per_second").and_then(Value::as_f64) {
        out.tokens_per_sec = Some(tps);
    }
    keep_going
}

/// What a llama.cpp server says about itself (`/props`).
#[derive(Debug, Clone, Copy, Default)]
pub struct ServerProps {
    /// Context window per request (`default_generation_settings.n_ctx`).
    pub n_ctx: Option<u64>,
    /// Requests it can process at once (`total_slots`, llama-server's `-np`).
    pub slots: Option<usize>,
}

/// Ask a server for its `/props`; empty if it doesn't say (e.g. not
/// llama.cpp) or isn't reachable.
pub fn server_props(server: &str) -> ServerProps {
    let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(3)).build();
    let url = format!("{}/props", server.trim_end_matches('/'));
    let Some(props) = agent.get(&url).call().ok().and_then(|r| r.into_json::<Value>().ok()) else {
        return ServerProps::default();
    };
    ServerProps {
        n_ctx: props.pointer("/default_generation_settings/n_ctx").and_then(Value::as_u64).filter(|n| *n > 0),
        slots: props.get("total_slots").and_then(Value::as_u64).filter(|n| *n > 0).map(|n| n as usize),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completions_url_keeps_a_base_path() {
        assert_eq!(completions_url("http://127.0.0.1:8081"), "http://127.0.0.1:8081/v1/chat/completions");
        assert_eq!(completions_url("http://127.0.0.1:8081/"), "http://127.0.0.1:8081/v1/chat/completions");
        assert_eq!(completions_url("https://api.openai.com/v1"), "https://api.openai.com/v1/chat/completions");
        assert_eq!(
            completions_url("https://generativelanguage.googleapis.com/v1beta/openai/"),
            "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions"
        );
    }

    #[test]
    fn params_replace_and_remove_fields() {
        let access = Access {
            key: None,
            params: Some(serde_json::json!({ "max_tokens": false, "max_completion_tokens": 100, "temperature": 1 })),
        };
        let mut body = serde_json::json!({ "model": "m", "max_tokens": 50, "temperature": 0.7 });
        access.apply(&mut body);
        assert_eq!(body, serde_json::json!({ "model": "m", "max_completion_tokens": 100, "temperature": 1 }));
    }

    #[test]
    fn bearer_reads_the_named_variable() {
        assert_eq!(Access::default().bearer(), Ok(None));
        let missing = Access { key: Some("GAUNTLET_TEST_NO_SUCH_KEY".into()), params: None };
        assert_eq!(missing.bearer(), Err("$GAUNTLET_TEST_NO_SUCH_KEY is not set (the API key for this model; export it or put it in .env)".into()));
        std::env::set_var("GAUNTLET_TEST_KEY", "sk-1");
        let set = Access { key: Some("GAUNTLET_TEST_KEY".into()), params: None };
        assert_eq!(set.bearer(), Ok(Some("Bearer sk-1".into())));
        assert!(!has_props("http://x", &set) && !has_props("https://x", &Access::default()) && has_props("http://x", &Access::default()));
    }

    #[test]
    fn calls_cut_off_by_the_token_limit_are_dropped() {
        let call = |args: &str| ToolCall { name: "write".into(), arguments: args.into(), ..ToolCall::default() };
        let outcome = |finish: &str| Outcome {
            finish: finish.into(),
            tool_calls: vec![call("{\"path\":\"a\"}"), call(""), call("{\"path\":\"b\",\"content\":\"loop loop")],
            ..Outcome::default()
        };
        let mut cut = outcome("length");
        drop_cut_calls(&mut cut);
        assert_eq!(cut.tool_calls.iter().map(|c| c.arguments.as_str()).collect::<Vec<_>>(), ["{\"path\":\"a\"}", ""]);
        // Otherwise a broken call stays, and its tool answers with an error.
        let mut stopped = outcome("tool_calls");
        drop_cut_calls(&mut stopped);
        assert_eq!(stopped.tool_calls.len(), 3);
    }

    #[test]
    fn broken_tool_arguments_are_sent_as_an_empty_object() {
        let call = |args: &str| serde_json::json!({ "id": "c", "type": "function", "function": { "name": "read", "arguments": args } });
        let messages = vec![
            serde_json::json!({ "role": "user", "content": "hi" }),
            serde_json::json!({ "role": "assistant", "content": "", "tool_calls": [call("{\"path\": \"src/main.rs\""), call(""), call("{\"path\":\"a\"}")] }),
        ];
        let fixed = repair_tool_arguments(&messages);
        let args: Vec<_> = fixed[1]["tool_calls"].as_array().unwrap().iter().map(|c| c["function"]["arguments"].as_str().unwrap()).collect();
        assert_eq!(args, ["{}", "{}", "{\"path\":\"a\"}"]);
        assert_eq!(fixed[0], messages[0]);
    }

    #[test]
    fn dotenv_is_parsed_and_backs_the_environment() {
        let vars = parse_dotenv("# keys\nexport A_KEY=\"sk-a\"\nB_KEY = 'sk b'\n\nC_KEY=plain # not a comment\nnot a line\n#D_KEY=x\n");
        assert_eq!(vars.get("A_KEY").map(String::as_str), Some("sk-a"));
        assert_eq!(vars.get("B_KEY").map(String::as_str), Some("sk b"));
        assert_eq!(vars.get("C_KEY").map(String::as_str), Some("plain # not a comment"));
        assert_eq!(vars.len(), 3);

        let dir = std::env::temp_dir().join(format!("gauntlet-dotenv-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".env"), "GAUNTLET_DOTENV_ONLY=sk-file\nGAUNTLET_DOTENV_BOTH=sk-file\n").unwrap();
        assert_eq!(load_dotenv(&[&dir]), Ok(2));
        // (Other tests load configs in parallel, which replaces the shared map,
        // so the lookup is checked against the parsed file directly.)
        let vars = parse_dotenv(&std::fs::read_to_string(dir.join(".env")).unwrap());
        std::env::set_var("GAUNTLET_DOTENV_BOTH", "sk-env");
        assert_eq!(secret_in("GAUNTLET_DOTENV_ONLY", Some(&vars)).as_deref(), Some("sk-file"));
        // The real environment wins, and .env never reaches it (bash children inherit it).
        assert_eq!(secret_in("GAUNTLET_DOTENV_BOTH", Some(&vars)).as_deref(), Some("sk-env"));
        assert!(std::env::var("GAUNTLET_DOTENV_ONLY").is_err());

        // A second directory (~/.gauntlet) fills in; the config's own .env wins.
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join(".env"), "GAUNTLET_DOTENV_BOTH=sk-home\nGAUNTLET_DOTENV_HOME=sk-home\n").unwrap();
        let vars = read_dotenv(&[&dir, &home, &dir.join("missing")]).unwrap();
        assert_eq!(vars.get("GAUNTLET_DOTENV_BOTH").map(String::as_str), Some("sk-file"));
        assert_eq!(vars.get("GAUNTLET_DOTENV_HOME").map(String::as_str), Some("sk-home"));
        assert_eq!(vars.len(), 3);
    }
}
