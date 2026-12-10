use std::io::{BufRead, BufReader};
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
    request: &Request,
    mut on_delta: impl FnMut(Delta, &str) -> bool,
) -> Result<Outcome, String> {
    let mut body = serde_json::json!({
        "model": model,
        "messages": request.messages,
        "max_tokens": request.max_tokens,
        "temperature": request.temperature,
        "stream": true,
        "stream_options": { "include_usage": true },
    });
    if let Some(tools) = &request.tools {
        body["tools"] = tools.clone();
    }

    // No overall timeout: a long generation is fine as long as tokens keep
    // arriving. The read timeout also covers prompt processing before the
    // first token.
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(600))
        .build();
    let url = format!("{}/v1/chat/completions", server.trim_end_matches('/'));
    let started = Instant::now();
    let response = agent.post(&url).send_json(&body).map_err(|e| match e {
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
