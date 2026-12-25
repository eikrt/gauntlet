//! Multi-turn runs: after each reply, tool calls with Lua handlers are
//! answered and the conversation is sent again. Runs on the thread that owns
//! the Lua VM; only the resulting `Request`s go to workers.

use mlua::{Function, Lua, LuaSerdeExt, Value};
use serde_json::json;

use crate::check;
use crate::client::{Outcome, ToolCall, Usage};
use crate::config::{Request, Task, Tool};

/// One request/reply of a run, with the handler result for each tool call
/// (`None` = no handler).
#[derive(Debug, Clone)]
pub struct Turn {
    pub outcome: Outcome,
    pub results: Vec<Option<String>>,
}

#[derive(Debug, Clone)]
pub struct Conversation {
    /// Everything sent so far plus the assistant/tool replies.
    pub messages: Vec<serde_json::Value>,
    pub turns: Vec<Turn>,
    /// Why the run ended while the model still wanted to call tools.
    pub stopped: Option<&'static str>,
}

impl Conversation {
    pub fn new(task: &Task) -> Self {
        Conversation { messages: task.request.messages.clone(), turns: Vec::new(), stopped: None }
    }

    /// The request for the next turn.
    pub fn request(&self, task: &Task) -> Request {
        Request { messages: self.messages.clone(), ..task.request.clone() }
    }

    /// Record a finished turn and answer its tool calls. Returns true if the
    /// conversation should continue with another request.
    pub fn advance(&mut self, lua: &Lua, task: &Task, outcome: Outcome) -> bool {
        let calls = &outcome.tool_calls;
        self.messages.push(assistant_message(&outcome));

        let mut results = vec![None; calls.len()];
        let more = match handlers(&task.tools, calls) {
            _ if calls.is_empty() => false,
            None => {
                self.stopped = Some("tool without handler");
                false
            }
            Some(_) if self.turns.len() + 1 >= task.max_turns as usize => {
                self.stopped = Some("max_turns");
                false
            }
            Some(handlers) => {
                for ((call, handler), result) in calls.iter().zip(handlers).zip(&mut results) {
                    let text = call_handler(lua, handler, call);
                    self.messages.push(tool_message(call, &text));
                    *result = Some(text);
                }
                true
            }
        };
        self.turns.push(Turn { outcome, results });
        more
    }

    /// The whole run as one `Outcome`, which is what checks see: the final
    /// reply, all tool calls (with results) and summed usage.
    pub fn outcome(&self) -> Outcome {
        let Some(last) = self.turns.last() else { return Outcome::default() };
        let mut out = Outcome {
            content: last.outcome.content.clone(),
            finish: match self.stopped {
                Some("max_turns") => "max_turns".into(),
                _ => last.outcome.finish.clone(),
            },
            ttft: self.turns[0].outcome.ttft,
            turns: self.turns.len() as u32,
            ..Outcome::default()
        };
        let reasoning: Vec<&str> = self.turns.iter().map(|t| t.outcome.reasoning.as_str()).filter(|s| !s.is_empty()).collect();
        out.reasoning = reasoning.join("\n\n");
        let mut usage: Option<Usage> = None;
        let mut tps = Vec::new();
        for turn in &self.turns {
            out.elapsed += turn.outcome.elapsed;
            for (call, result) in turn.outcome.tool_calls.iter().zip(&turn.results) {
                out.tool_calls.push(ToolCall { result: result.clone(), ..call.clone() });
            }
            if let Some(u) = &turn.outcome.usage {
                let sum = usage.get_or_insert_with(Usage::default);
                sum.prompt += u.prompt;
                sum.completion += u.completion;
                sum.total += u.total;
            }
            tps.extend(turn.outcome.tokens_per_sec);
        }
        out.usage = usage;
        out.tokens_per_sec = (!tps.is_empty()).then(|| tps.iter().sum::<f64>() / tps.len() as f64);
        out
    }
}

/// The assistant message for a reply, including its tool calls.
pub fn assistant_message(outcome: &Outcome) -> serde_json::Value {
    let mut message = json!({ "role": "assistant", "content": outcome.content });
    if !outcome.tool_calls.is_empty() {
        message["tool_calls"] = outcome
            .tool_calls
            .iter()
            .map(|c| json!({ "id": c.id, "type": "function", "function": { "name": c.name, "arguments": c.arguments } }))
            .collect();
    }
    message
}

pub fn tool_message(call: &ToolCall, content: &str) -> serde_json::Value {
    json!({ "role": "tool", "tool_call_id": call.id, "content": content })
}

/// The handler for every call, or `None` if any call has none (unknown tool
/// or a tool declared without `handler`).
pub fn handlers<'a>(tools: &'a [Tool], calls: &[ToolCall]) -> Option<Vec<&'a Function>> {
    calls.iter().map(|c| tools.iter().find(|t| t.name == c.name)?.handler.as_ref()).collect()
}

/// `handler(args, raw_arguments)`; `args` is the decoded JSON (nil if the
/// model produced invalid JSON). A non-string result is JSON-encoded; a Lua
/// error is reported back to the model as the tool result.
pub fn call_handler(lua: &Lua, handler: &Function, call: &ToolCall) -> String {
    call_handler_with(lua, handler, call, None)
}

/// What a background agent really did with the built-in tools so far, as
/// opposed to what it says it did.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Work {
    /// Files written or edited.
    pub changes: u32,
    /// Bash commands that exited with 0.
    pub commands: u32,
}

/// `call_handler` with the calling agent's work as the handler's third
/// argument: `{ changes, commands }`, or nil when it isn't counted.
pub fn call_handler_with(lua: &Lua, handler: &Function, call: &ToolCall, work: Option<Work>) -> String {
    let args = check::json_to_lua(lua, &call.arguments).unwrap_or(Value::Nil);
    let work = work.and_then(|w| lua.create_table_from([("changes", w.changes), ("commands", w.commands)]).ok());
    match handler.call::<Value>((args, call.arguments.as_str(), work)) {
        Ok(Value::String(s)) => s.to_string_lossy(),
        Ok(Value::Nil) => String::new(),
        Ok(v) => lua.from_value::<serde_json::Value>(v).map_or_else(|e| format!("error: {e}"), |j| j.to_string()),
        Err(e) => {
            let msg = e.to_string();
            format!("error: {}", msg.lines().next().unwrap_or("").trim_start_matches("runtime error: "))
        }
    }
}
