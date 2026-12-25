//! The interactive chat: the TUI's main view. Holds the conversation, the
//! prompt input and its history, and renders transcript + input box. The
//! `App` in `tui.rs` owns the worker, so it sends requests and feeds replies
//! back in through `begin`/`delta`/`finish`.

use std::time::{Duration, Instant};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Paragraph, Wrap};
use ratatui::Frame;
use serde_json::{json, Value};

use crate::agent::DiffLine;
use crate::client::{Delta, Outcome, ToolCall};
use crate::convo;
use crate::config::{ChatSettings, Request};
use crate::input::Input;

/// Rows the input box grows to before it scrolls.
const MAX_INPUT_ROWS: usize = 8;
/// Lines of a tool result shown in the transcript.
const TOOL_RESULT_LINES: usize = 6;
/// Diff lines shown per write/edit.
const MAX_DIFF_LINES: usize = 30;

pub const COMMANDS: &[(&str, &str)] = &[
    ("/help", "show commands and keys"),
    ("/clear", "start a new conversation"),
    ("/model [name]", "pick the chat's model (or switch by name); / in the Team view picks an agent's"),
    ("/system [text]", "show, set, or (`/system -`) reset the system prompt"),
    ("/chat <text>", "send just the text: no system prompt, memory or tools"),
    ("/prompt [name|auto]", "show the chosen prompt (gauntlet.prompts), pin one (a+b joins), or go back to auto"),
    ("/tools", "list the chat's tools and the per-prompt request limit"),
    ("/mode [name]", "show or set the agent mode: manual, auto, plan"),
    ("/reasoning [level]", "show or set the chat's reasoning: off, low, high, default (the server's), or config"),
    ("/dir [path|host:/path|-]", "show or move the agent's working directory; host:/path works on an ssh host"),
    ("/undo", "revert the agent's last file change"),
    ("/resume [N|id]", "list saved sessions, or reopen one"),
    ("/compact [focus]", "summarize older messages to free context"),
    ("/memory", "show the project memory file (GAUNTLET.md)"),
    ("/remember <note>", "add a note to the project memory"),
    ("/tasks", "open the tasks view (ctrl+t cycles the views)"),
    ("/usage", "token usage per conversation, agent, task and model"),
    ("/config", "edit this session's config overrides in gauntlet.editor"),
    ("/init-sandbox", "set up the agent's sandbox for this directory (a form; reset removes it)"),
    ("/modules", "list modules, what they may do, and which wait for approval"),
    ("/reload", "reload the config"),
    ("/diff [path]", "the agent's pending changes (review = true)"),
    ("/apply [path]", "copy pending changes into the project"),
    ("/discard [path]", "drop pending changes"),
    ("/quit", "exit"),
];

pub enum Entry {
    User(String),
    Assistant {
        model: String,
        started: Instant,
        first_token: Option<Duration>,
        reasoning: String,
        content: String,
        /// Tool-call fragments while streaming (the calls then get their
        /// own `Tool` entries).
        tool_text: String,
        outcome: Option<Outcome>,
        error: Option<String>,
        /// Rebuilt from a saved session (no timing or stream state).
        restored: bool,
    },
    /// A tool call the model made and what came of it.
    Tool(ToolEntry),
    Info(String),
}

pub struct ToolEntry {
    /// Header, e.g. `bash cargo test`, `edit src/main.rs`, `get_weather({...})`.
    pub title: String,
    /// For write/edit: the change, shown for approval and afterwards.
    pub diff: Vec<DiffLine>,
    /// Result text shown under the header (bash output streams in here).
    pub output: String,
    pub status: ToolStatus,
}

pub enum ToolStatus {
    /// Waiting for y/a/n; the string names what `a` would always allow.
    Approval(Option<String>),
    /// `ask_user`: waiting for the user's answers in the dialog.
    Asking,
    Running(Instant),
    Done,
    Failed,
    Denied,
    /// Not run (no handler, max_turns, stopped by the user).
    Skipped(String),
}

impl ToolEntry {
    pub fn new(title: String, status: ToolStatus) -> Self {
        ToolEntry { title, diff: Vec::new(), output: String::new(), status }
    }
}

/// What a key press asks the app to do.
pub enum Action {
    None,
    Submit,
    Cancel,
    Quit,
    Tasks,
    Model(isize),
    /// Shift+Tab.
    Mode,
    Thinking,
}

/// Identical tool-call batches in a row before the model is told (`Chat::repeat_check`).
pub const REPEAT_NUDGE: u32 = 3;
/// ... and before the turn is ended.
pub const REPEAT_STOP: u32 = 6;

/// What `Chat::repeat_check` found.
#[derive(Debug, PartialEq)]
pub enum Repeat {
    No,
    /// A user message to add before the next request.
    Nudge(String),
    /// End the turn: the same batch came back this many times.
    Stop(u32),
}

#[derive(Default)]
pub struct Chat {
    /// Conversation sent to the model (user/assistant turns, no system).
    pub messages: Vec<Value>,
    /// `/system` override of `gauntlet.chat.system`.
    pub system_override: Option<Option<String>>,
    /// The prompt chosen for the current request (`gauntlet.prompts`).
    pub profile: Option<Profile>,
    /// `/prompt name+name`: a fixed choice instead of automatic selection.
    pub pinned: Option<Vec<String>>,
    pub entries: Vec<Entry>,
    /// Job id of the reply being generated.
    pub pending: Option<u64>,
    /// Bumped whenever `messages` changes, so the app knows to save.
    pub revision: u64,
    /// Tokens in the context as of the last reply (prompt + completion);
    /// `None` until a reply reports usage (e.g. right after a resume).
    pub context_tokens: Option<u64>,
    /// `messages.len()` when `context_tokens` was measured: what came after
    /// (tool results, a new prompt) isn't in that count yet.
    context_mark: usize,
    /// The last answered batch of tool calls (a hash of names, arguments and results)
    /// and how many times in a row it has come back the same (`repeat_check`).
    repeat: (u64, u32),
    /// Requests made for the current prompt (tool calls add more).
    pub turns: u32,
    /// Index in `messages` of the current prompt, to roll back to on failure.
    prompt_start: usize,
    pub input: Input,
    history: Vec<String>,
    history_pos: Option<usize>,
    draft: String,
    /// Transcript scroll offset; `None` follows the bottom.
    scroll: Option<u16>,
    shown_offset: u16,
    max_offset: u16,
}

/// A system prompt chosen from `gauntlet.prompts` for one user prompt
/// (kept through its tool turns).
#[derive(Debug, Clone, PartialEq)]
pub struct Profile {
    pub names: Vec<String>,
    pub text: String,
    /// How it was chosen: "rule", "router", "default" or "pinned".
    pub source: &'static str,
    /// The user prompt it was chosen for (re-picked on a mode change).
    pub prompt: String,
}

/// What the app passes in for drawing.
pub struct Ctx<'a> {
    pub model: &'a str,
    /// Number of chat tools (shown in the input box title).
    pub tools: usize,
    pub spinner: char,
    pub show_reasoning: bool,
    /// A reply or its tool calls are in progress.
    pub busy: bool,
    /// Agent mode label for the input box (`None` for a plain chat).
    pub mode: Option<Line<'a>>,
    /// Bottom status line (model, tasks summary, notices).
    pub status: Line<'a>,
    /// Module commands (usage, description), for the / hints.
    pub commands: Vec<(String, String)>,
}

/// Extra request parts the app supplies: the full system prompt and tools.
pub struct Extras {
    pub system: Option<String>,
    pub tools: Option<Value>,
}

impl Chat {
    pub fn system<'a>(&'a self, settings: &'a ChatSettings) -> Option<&'a str> {
        match &self.system_override {
            Some(s) => s.as_deref(),
            None => settings.system.as_deref(),
        }
    }

    pub fn info(&mut self, text: impl Into<String>) {
        self.entries.push(Entry::Info(text.into()));
        self.scroll = None;
    }

    pub fn clear(&mut self) {
        self.messages.clear();
        self.profile = None;
        self.pinned = None;
        self.context_tokens = None;
        self.repeat = (0, 0);
        self.revision += 1;
        self.entries.clear();
        self.scroll = None;
    }

    /// Replace the conversation with a saved one and rebuild the transcript
    /// from it: prompts, replies (no thinking or stats, which aren't saved),
    /// and tool calls with their results.
    pub fn restore(&mut self, messages: Vec<Value>, model: &str) {
        self.entries.clear();
        self.profile = None;
        self.pinned = None;
        let mut calls: Vec<(String, usize)> = Vec::new();
        for m in &messages {
            let content = m["content"].as_str().unwrap_or("").to_string();
            match m["role"].as_str() {
                Some("user") => {
                    self.entries.push(Entry::User(content.clone()));
                    // Earlier prompts come back with ↑.
                    if self.history.last() != Some(&content) {
                        self.history.push(content);
                    }
                }
                Some("assistant") => {
                    self.entries.push(Entry::Assistant {
                        model: model.to_string(),
                        started: Instant::now(),
                        first_token: None,
                        reasoning: String::new(),
                        content,
                        tool_text: String::new(),
                        outcome: None,
                        error: None,
                        restored: true,
                    });
                    for call in m["tool_calls"].as_array().into_iter().flatten() {
                        let name = call.pointer("/function/name").and_then(Value::as_str).unwrap_or("?");
                        let args = call.pointer("/function/arguments").and_then(Value::as_str).unwrap_or("");
                        let index = self.push_tool(ToolEntry::new(format!("{name} {args}"), ToolStatus::Done));
                        calls.push((call["id"].as_str().unwrap_or("").to_string(), index));
                    }
                }
                Some("tool") => {
                    let id = m["tool_call_id"].as_str().unwrap_or("");
                    if let Some((_, index)) = calls.iter().find(|(c, _)| c == id) {
                        if let Some(tool) = self.tool_mut(*index) {
                            tool.output = content;
                        }
                    }
                }
                _ => {}
            }
        }
        self.messages = messages;
        self.prompt_start = self.messages.len();
        self.context_tokens = None;
        self.turns = 0;
        self.pending = None;
        self.scroll = None;
    }

    /// Estimated tokens of the next request, plus `extra` characters about
    /// to be added (a new prompt): the last measured `context_tokens` plus
    /// what was added since, or, with no measurement (after a resume or a
    /// compaction), the whole history. Characters / 3 errs on the high side
    /// for code and JSON. The system prompt and tool schemas are only in a
    /// measured count.
    pub fn projected_tokens(&self, extra: usize) -> u64 {
        let (base, since) = match self.context_tokens {
            Some(n) => (n, self.messages.get(self.context_mark..).unwrap_or(&[])),
            None => (0, &self.messages[..]),
        };
        base + ((message_chars(since) + extra) / 3) as u64
    }

    /// The text of the prompt being answered (what a failed reply rolls back).
    pub fn current_prompt(&self) -> Option<&str> {
        let m = self.messages.get(self.prompt_start)?;
        (m["role"] == "user").then(|| m["content"].as_str()).flatten()
    }

    /// The input's text, recorded in history and cleared.
    /// A user message added between turns (e.g. mail for a background
    /// agent arriving while it works); sent with the next request.
    pub fn note(&mut self, text: String) {
        self.messages.push(json!({ "role": "user", "content": text }));
        self.revision += 1;
        self.entries.push(Entry::User(text));
        self.scroll = None;
    }

    /// Seed ↑ history with prompts from earlier sessions (oldest first).
    pub fn set_history(&mut self, prompts: Vec<String>) {
        self.history = prompts;
        self.history_pos = None;
    }

    pub fn take_input(&mut self) -> String {
        let text = self.input.take();
        if self.history.last() != Some(&text) {
            self.history.push(text.clone());
        }
        self.history_pos = None;
        text
    }

    /// Start a reply to `prompt`; returns the request to send.
    pub fn begin(&mut self, prompt: String, model: &str, settings: &ChatSettings, max_tokens: u32, extras: Extras) -> Request {
        self.prompt_start = self.messages.len();
        self.repeat = (0, 0);
        self.messages.push(json!({ "role": "user", "content": prompt }));
        self.revision += 1;
        self.entries.push(Entry::User(prompt));
        self.turns = 0;
        self.next(model, settings, max_tokens, extras)
    }

    /// A new assistant entry and the request for it (the first turn, or a
    /// follow-up after tool results).
    pub fn next(&mut self, model: &str, settings: &ChatSettings, max_tokens: u32, extras: Extras) -> Request {
        self.turns += 1;
        self.entries.push(Entry::Assistant {
            model: model.to_string(),
            started: Instant::now(),
            first_token: None,
            reasoning: String::new(),
            content: String::new(),
            tool_text: String::new(),
            outcome: None,
            error: None,
            restored: false,
        });
        self.scroll = None;
        let mut messages = Vec::new();
        if let Some(system) = extras.system {
            messages.push(json!({ "role": "system", "content": system }));
        }
        messages.extend(self.messages.iter().cloned());
        Request { messages, tools: extras.tools, max_tokens, temperature: settings.temperature, extra: None }
    }

    fn current(&mut self) -> Option<&mut Entry> {
        self.entries.iter_mut().rev().find(|e| matches!(e, Entry::Assistant { .. }))
    }

    /// The request was picked up by the worker (it may have waited behind a
    /// task run); time from here.
    pub fn started(&mut self) {
        if let Some(Entry::Assistant { started, .. }) = self.current() {
            *started = Instant::now();
        }
    }

    pub fn delta(&mut self, kind: Delta, text: &str) {
        if let Some(Entry::Assistant { started, first_token, reasoning, content, tool_text, .. }) = self.current() {
            first_token.get_or_insert_with(|| started.elapsed());
            match kind {
                Delta::Content => content.push_str(text),
                Delta::Reasoning => reasoning.push_str(text),
                Delta::ToolCall => tool_text.push_str(text),
            }
        }
    }

    /// A turn ended. Returns the tool calls the app must answer (then
    /// `tool_results`) before the reply can continue; empty when done.
    pub fn finish(&mut self, result: Result<Outcome, String>) -> Vec<ToolCall> {
        self.pending = None;
        // Prompt + completion of the latest request: what fills the context now.
        if let Some(u) = result.as_ref().ok().and_then(|o| o.usage.as_ref()) {
            self.context_tokens = Some(u.total);
            // Usage comes with a reply, whose message is pushed below.
            self.context_mark = self.messages.len() + 1;
        }
        let Some(Entry::Assistant { outcome: slot, error, content, .. }) = self.current() else { return Vec::new() };
        match result {
            Ok(outcome) => {
                *content = outcome.content.clone();
                let cut = outcome.finish == "length";
                let calls = outcome.tool_calls.clone();
                let message = convo::assistant_message(&outcome);
                *slot = Some(outcome);
                self.messages.push(message);
                self.revision += 1;
                if cut {
                    self.info("the reply hit max_tokens and was cut off; raise gauntlet.chat.max_tokens if this keeps happening");
                }
                calls
            }
            Err(e) => {
                *error = Some(e);
                // Forget the failed exchange so the next prompt isn't sent
                // after an unanswered one.
                self.messages.truncate(self.prompt_start);
                self.revision += 1;
                Vec::new()
            }
        }
    }

    /// A background agent's request failed: show the error, but unlike
    /// `finish` keep the history (its tool work), so it can be retried.
    pub fn failed(&mut self, e: String) {
        self.pending = None;
        if let Some(Entry::Assistant { error, .. }) = self.current() {
            *error = Some(e);
        }
    }

    /// The latest request's error, if it failed.
    pub fn last_error(&self) -> Option<&str> {
        self.entries.iter().rev().find_map(|e| match e {
            Entry::Assistant { error, .. } => Some(error.as_deref()),
            _ => None,
        })?
    }

    fn last_outcome(&self) -> Option<&Outcome> {
        let last = self.entries.iter().rev().find_map(|e| match e {
            Entry::Assistant { outcome, .. } => Some(outcome.as_ref()),
            _ => None,
        });
        last.flatten()
    }

    /// The text of the latest reply ("" before the first, or while one is being written).
    pub fn last_reply(&self) -> &str {
        self.last_outcome().map_or("", |o| o.content.as_str())
    }

    /// Whether the latest reply was cut off at the token limit.
    pub fn last_cut(&self) -> bool {
        self.last_outcome().is_some_and(|o| o.finish == "length")
    }

    /// Whether the latest reply had neither text nor tool calls.
    pub fn last_silent(&self) -> bool {
        self.last_outcome().is_some_and(|o| o.content.trim().is_empty() && o.tool_calls.is_empty())
    }

    /// A tool call is waiting for y/a/n.
    pub fn awaiting_approval(&self) -> bool {
        self.entries.iter().any(|e| matches!(e, Entry::Tool(ToolEntry { status: ToolStatus::Approval(_), .. })))
    }

    /// Where to cut the history for compaction: everything before the cut is
    /// summarized, the rest kept verbatim. Between prompts that's the latest
    /// user prompt (keeping the last exchange); during an agent run
    /// (`mid_turn`) it's the latest assistant message (keeping only the tool
    /// turn in progress). `None` if there's too little before it to be worth it.
    pub fn compact_cut(&self, mid_turn: bool) -> Option<usize> {
        let role = |i: &usize| self.messages[*i]["role"].as_str() == Some(if mid_turn { "assistant" } else { "user" });
        let mut cut = (0..self.messages.len()).rev().find(role)?;
        if !mid_turn && cut == 0 {
            // A single long exchange: keep just its latest tool turn.
            cut = (0..self.messages.len()).rev().find(|i| self.messages[*i]["role"] == "assistant")?;
        }
        (cut >= 2).then_some(cut)
    }

    /// The summarization request for `messages[..cut]`, as a plain-text
    /// transcript (tool output shortened) so it fits and needs no tools.
    pub fn compaction_request(&self, cut: usize, max_tokens: u32, focus: &str, max_chars: usize) -> Request {
        let transcript = transcript(&self.messages[..cut], max_chars);
        let mut instructions = String::from(
            "Summarize the conversation below so that it can continue without it. Keep: what the user wants \
             (goals, requests, preferences), decisions made, files read or changed and how, commands run and \
             results that matter, errors and how they were solved, and open problems. If it stops in the middle \
             of a task, state the task and the exact next step. Be concise: bullet points, no preamble. \
             Reply with the summary only.",
        );
        if !focus.is_empty() {
            instructions.push_str(&format!("\nThe user asks you to focus on: {focus}"));
        }
        let messages = vec![
            json!({ "role": "system", "content": "You write compact, faithful summaries of conversations between a user and an AI coding assistant." }),
            json!({ "role": "user", "content": format!("{instructions}\n\n<conversation>\n{transcript}\n</conversation>") }),
        ];
        Request { messages, tools: None, max_tokens: max_tokens.max(2048), temperature: 0.2, extra: None }
    }

    /// Replace `messages[..cut]` with the summary. The kept part may start
    /// with a user message, so the summary gets an assistant acknowledgement
    /// to keep the roles alternating.
    pub fn apply_compaction(&mut self, cut: usize, summary: &str) {
        let mut head = vec![json!({
            "role": "user",
            "content": format!("[Earlier conversation, compacted into a summary]\n{}", summary.trim()),
        })];
        if self.messages.get(cut).is_some_and(|m| m["role"] == "user") {
            head.push(json!({ "role": "assistant", "content": "Understood. I'll continue from that summary." }));
        }
        let n = head.len();
        let kept = self.messages.split_off(cut);
        self.messages = head;
        self.messages.extend(kept);
        // A summarized prompt can't be rolled back to; keep the summary.
        self.prompt_start = if self.prompt_start >= cut { self.prompt_start - cut + n } else { n };
        self.context_tokens = None;
        self.revision += 1;
    }

    /// Add a tool entry; returns its index for `tool_mut`.
    pub fn push_tool(&mut self, entry: ToolEntry) -> usize {
        self.entries.push(Entry::Tool(entry));
        self.scroll = None;
        self.entries.len() - 1
    }

    pub fn tool_mut(&mut self, index: usize) -> Option<&mut ToolEntry> {
        match self.entries.get_mut(index) {
            Some(Entry::Tool(t)) => Some(t),
            _ => None,
        }
    }

    /// Answer a turn's tool calls in the history (every call needs a tool
    /// message for the history to stay valid).
    pub fn tool_results(&mut self, calls: &[ToolCall], results: &[String]) {
        for (call, result) in calls.iter().zip(results) {
            self.messages.push(convo::tool_message(call, result));
            self.revision += 1;
        }
    }

    /// Guard against a model that keeps making the same tool calls: call it with each
    /// fully answered batch. The same calls with the same results `REPEAT_NUDGE` times
    /// in a row give `Repeat::Nudge` (a user message to add: a tool result alone doesn't
    /// stop a small model), and `REPEAT_STOP` times give `Repeat::Stop` (end the turn;
    /// the count starts over, so "continue" or mail gets a fresh chance). A new prompt
    /// (`begin`) or any different batch resets it.
    pub fn repeat_check(&mut self, calls: &[ToolCall], results: &[String]) -> Repeat {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        for (call, result) in calls.iter().zip(results) {
            (&call.name, &call.arguments, result).hash(&mut h);
        }
        let key = h.finish();
        self.repeat = if calls.is_empty() || self.repeat.0 != key { (key, 1) } else { (key, self.repeat.1 + 1) };
        let n = self.repeat.1;
        if n >= REPEAT_STOP {
            self.repeat = (0, 0);
            Repeat::Stop(n)
        } else if n == REPEAT_NUDGE {
            let what = if calls.len() == 1 { format!("the same `{}` call", calls[0].name) } else { "the same tool calls".to_string() };
            Repeat::Nudge(format!(
                "You have now made {what} {n} times in a row, with the same arguments, and got the same result each time. \
                 Repeating it will not change anything. Read the result again and do something different, \
                 or say in plain text what is stopping you."
            ))
        } else {
            Repeat::No
        }
    }

    /// A background agent stopped mid-request: keep what streamed so far, but
    /// unlike `stopped` never drop the turn, so the agent can be resumed.
    pub fn interrupted(&mut self) {
        self.pending = None;
        let Some(Entry::Assistant { error, content, .. }) = self.current() else { return };
        *error = Some("stopped".into());
        let partial = content.trim().to_string();
        if !partial.is_empty() {
            self.messages.push(json!({ "role": "assistant", "content": partial }));
            self.revision += 1;
        }
    }

    /// The role of the last message, if any.
    pub fn last_role(&self) -> Option<&str> {
        self.messages.last().and_then(|m| m["role"].as_str())
    }

    /// Esc while generating: keep what streamed so far as the reply.
    pub fn stopped(&mut self) {
        self.pending = None;
        let prompt_start = self.prompt_start;
        let Some(Entry::Assistant { error, content, .. }) = self.current() else { return };
        *error = Some("stopped".into());
        let partial = content.trim().to_string();
        if partial.is_empty() {
            self.messages.truncate(prompt_start);
            self.revision += 1;
        } else {
            self.messages.push(json!({ "role": "assistant", "content": partial }));
            self.revision += 1;
        }
    }

    pub fn paste(&mut self, text: &str) {
        self.input.insert_str(text);
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Action {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        match key.code {
            KeyCode::Enter if alt || shift => self.input.insert('\n'),
            KeyCode::Char('j') if ctrl => self.input.insert('\n'),
            KeyCode::Enter => return if self.input.text().trim().is_empty() { Action::None } else { Action::Submit },
            KeyCode::Char('c') if ctrl => {
                if self.input.is_empty() {
                    return Action::Quit;
                }
                self.input.take();
            }
            KeyCode::Char('d') if ctrl && self.input.is_empty() => return Action::Quit,
            KeyCode::Char('u') if ctrl => {
                self.input.take();
            }
            KeyCode::Char('w') if ctrl => self.input.delete_word(),
            KeyCode::Char('a') if ctrl => self.input.home(),
            KeyCode::Char('e') if ctrl => self.input.end(),
            KeyCode::Char('o') if ctrl => return Action::Thinking,
            KeyCode::Char('t') if ctrl => return Action::Tasks,
            KeyCode::Char(c) if !ctrl && !alt => self.input.insert(c),
            KeyCode::Backspace => self.input.backspace(),
            KeyCode::Delete => self.input.delete(),
            KeyCode::Left => self.input.left(),
            KeyCode::Right => self.input.right(),
            KeyCode::Home => self.input.home(),
            KeyCode::End => self.input.end(),
            KeyCode::Up => {
                if !self.input.up() {
                    self.history_prev();
                }
            }
            KeyCode::Down => {
                if !self.input.down() {
                    self.history_next();
                }
            }
            KeyCode::PageUp => self.scroll_by(-10),
            KeyCode::PageDown => self.scroll_by(10),
            KeyCode::Tab => return Action::Model(1),
            KeyCode::BackTab => return Action::Mode,
            KeyCode::Esc => return Action::Cancel,
            _ => {}
        }
        Action::None
    }

    fn history_prev(&mut self) {
        let pos = match self.history_pos {
            _ if self.history.is_empty() => return,
            None => {
                self.draft = self.input.text().to_string();
                self.history.len() - 1
            }
            Some(p) => p.saturating_sub(1),
        };
        self.history_pos = Some(pos);
        self.input.set(self.history[pos].clone());
    }

    fn history_next(&mut self) {
        let Some(p) = self.history_pos else { return };
        if p + 1 < self.history.len() {
            self.history_pos = Some(p + 1);
            self.input.set(self.history[p + 1].clone());
        } else {
            self.history_pos = None;
            self.input.set(std::mem::take(&mut self.draft));
        }
    }

    pub fn scroll_by(&mut self, delta: i32) {
        let next = (self.shown_offset as i32 + delta).clamp(0, self.max_offset as i32) as u16;
        self.scroll = if next >= self.max_offset { None } else { Some(next) };
    }

    // ---- Rendering --------------------------------------------------------

    pub fn draw(&mut self, frame: &mut Frame, area: Rect, ctx: &Ctx) {
        // Input rows: "› " prompt plus wrapped text inside the border.
        let text_width = area.width.saturating_sub(2 + 2) as usize;
        let (rows, (cur_row, cur_col)) = self.input.layout(text_width);
        let visible = rows.len().min(MAX_INPUT_ROWS);
        let [transcript, input, hints, status] = Layout::vertical([
            Constraint::Min(1),
            Constraint::Length(visible as u16 + 2),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(area);

        self.draw_transcript(frame, transcript, ctx);

        // Input box.
        let skip = (cur_row + 1).saturating_sub(MAX_INPUT_ROWS);
        let lines: Vec<Line> = if self.input.is_empty() {
            vec![Line::from(vec!["› ".cyan().bold(), "Ask anything…  (/help for commands)".dark_gray()])]
        } else {
            rows.iter()
                .enumerate()
                .skip(skip)
                .take(visible)
                .map(|(n, row)| {
                    let prefix = if n == 0 { "› ".cyan().bold() } else { Span::raw("  ") };
                    Line::from(vec![prefix, Span::raw(row.clone())])
                })
                .collect()
        };
        let busy = ctx.busy;
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(if busy { Style::new().dark_gray() } else { Style::new().cyan() })
            .title(Line::from(match ctx.tools {
                0 => vec![format!(" {} ", ctx.model).bold()],
                n => vec![format!(" {} ", ctx.model).bold(), format!("· {n} tool{} ", if n == 1 { "" } else { "s" }).dark_gray()],
            }))
            .title_bottom(Line::from(" enter send · alt+enter newline ".dark_gray()).right_aligned());
        let block = match &ctx.mode {
            Some(mode) => block.title_bottom(mode.clone()),
            None => block,
        };
        frame.render_widget(Paragraph::new(lines).block(block), input);
        frame.set_cursor_position(Position::new(
            input.x + 1 + 2 + cur_col as u16,
            input.y + 1 + (cur_row - skip) as u16,
        ));

        // Command hints while typing a slash command, key hints otherwise.
        let typed = self.input.text();
        let hint = if typed.starts_with('/') && !typed.contains('\n') {
            let word = typed.split_whitespace().next().unwrap_or("/");
            let all = COMMANDS.iter().map(|(c, d)| (c.to_string(), d.to_string())).chain(ctx.commands.iter().cloned());
            let matches: Vec<Span> = all
                .filter(|(c, _)| c.starts_with(word) || word.starts_with(c.split(' ').next().unwrap_or(c)))
                .flat_map(|(c, d)| [Span::raw(format!(" {c}")).cyan(), format!(" {d} ").dark_gray()])
                .collect();
            Line::from(matches)
        } else if self.awaiting_approval() {
            Line::from(vec![" y".yellow().bold(), " allow once · ".dark_gray(), "a".yellow().bold(), " always · ".dark_gray(), "n".yellow().bold(), " deny · ".dark_gray(), "esc".yellow().bold(), " stop · shift+tab mode".dark_gray()])
        } else if busy {
            Line::from(" esc stop · pgup/pgdn scroll".dark_gray())
        } else {
            Line::from(" tab model · shift+tab mode · ctrl+o thinking · ctrl+t views · pgup/pgdn · ctrl+c quit".dark_gray())
        };
        frame.render_widget(hint, hints);
        frame.render_widget(ctx.status.clone(), status);
    }

    pub fn draw_transcript(&mut self, frame: &mut Frame, area: Rect, ctx: &Ctx) {
        let mut text = Text::default();
        let totals = prompt_totals(&self.entries, Instant::now());
        for (i, entry) in self.entries.iter().enumerate() {
            if let Some((_, total)) = totals.iter().find(|(at, _)| *at == i) {
                text.push_line("");
                text.push_line(Line::from(total.clone().dark_gray().bold()));
            }
            text.push_line("");
            match entry {
                Entry::Info(info) => {
                    for line in info.lines() {
                        text.push_line(Line::from(line.to_string().dark_gray()));
                    }
                }
                Entry::User(prompt) => {
                    for (n, line) in prompt.lines().enumerate() {
                        let prefix = if n == 0 { "› ".cyan().bold() } else { Span::raw("  ") };
                        text.push_line(Line::from(vec![prefix, Span::raw(line.to_string()).bold()]));
                    }
                }
                Entry::Tool(tool) => push_tool(&mut text, tool, ctx.spinner),
                Entry::Assistant { model, started, first_token, reasoning, content, tool_text, outcome, error, restored } => {
                    if !reasoning.is_empty() {
                        if ctx.show_reasoning {
                            for line in reasoning.trim().lines() {
                                text.push_line(Line::from(line.to_string().dark_gray().italic()));
                            }
                            text.push_line("");
                        } else {
                            text.push_line(format!("∴ thinking ({} chars, ctrl+o to show)", reasoning.len()).dark_gray());
                        }
                    }
                    push_markdown(&mut text, content);
                    if outcome.is_none() && error.is_none() && !tool_text.is_empty() {
                        text.push_line(Line::from(format!("⚙ {}", tool_text.trim_start_matches('\n').replace("\n→ ", "\n⚙ ").replace("→ ", "")).yellow()));
                    }
                    if let Some(e) = error {
                        text.push_line(Line::from(format!("✗ {e}").red()));
                    }
                    let mut meta = vec![model.clone()];
                    match (outcome, error) {
                        (Some(o), _) => {
                            meta.push(format!("{:.1}s", o.elapsed.as_secs_f32()));
                            if let Some(t) = o.ttft {
                                meta.push(format!("ttft {:.2}s", t.as_secs_f32()));
                            }
                            if let Some(tps) = o.tokens_per_sec {
                                meta.push(format!("{tps:.1} tok/s"));
                            }
                            if let Some(u) = &o.usage {
                                meta.push(format!("{} tokens", u.completion));
                            }
                            if o.finish != "stop" && o.finish != "tool_calls" {
                                meta.push(format!("finish: {}", o.finish));
                            }
                        }
                        (None, None) if *restored => {}
                        (None, None) => {
                            let waiting = if first_token.is_none() { "waiting" } else { "generating" };
                            meta.push(format!("{} {waiting}… {:.1}s", ctx.spinner, started.elapsed().as_secs_f32()));
                        }
                        (None, Some(_)) => {}
                    }
                    // A restored tool-call-only turn has nothing worth a stats line.
                    if !(*restored && content.is_empty()) {
                        text.push_line(Line::from(meta.join(" · ").dark_gray()));
                    }
                }
            }
        }

        if let Some((_, total)) = totals.iter().find(|(at, _)| *at == self.entries.len()) {
            text.push_line("");
            text.push_line(Line::from(total.clone().dark_gray().bold()));
        }

        let paragraph = Paragraph::new(text).wrap(Wrap { trim: false }).block(Block::new().padding(ratatui::widgets::Padding::horizontal(1)));
        let lines = paragraph.line_count(area.width.saturating_sub(2));
        self.max_offset = u16::try_from(lines).unwrap_or(u16::MAX).saturating_sub(area.height);
        let offset = self.scroll.map_or(self.max_offset, |s| s.min(self.max_offset));
        self.shown_offset = offset;
        frame.render_widget(paragraph.scroll((offset, 0)), area);
    }
}

/// Totals per prompt that took more than one request (tool turns): where to
/// show them (the index of the entry they go before, i.e. the next prompt's,
/// or `entries.len()` for the last prompt) and the line, e.g.
/// `Σ 4 requests · 1.2k tokens · 38.5 tok/s · 1m 12s`. The time runs from the
/// first request to the end of the last one (tool runs and approvals
/// included), and keeps counting (with `…`) while the prompt is in progress.
fn prompt_totals(entries: &[Entry], now: Instant) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let starts: Vec<usize> = entries.iter().enumerate().filter(|(_, e)| matches!(e, Entry::User(_))).map(|(i, _)| i).collect();
    for (n, &start) in starts.iter().enumerate() {
        let end = starts.get(n + 1).copied().unwrap_or(entries.len());
        let group = &entries[start..end];
        let (mut requests, mut tokens, mut gen_secs, mut first, mut last, mut running) = (0, 0u64, 0.0, None, None, false);
        for entry in group {
            match entry {
                Entry::Assistant { restored: true, .. } => {}
                Entry::Assistant { started, outcome, error, .. } => {
                    requests += 1;
                    first = first.or(Some(*started));
                    match (outcome, error) {
                        (Some(o), _) => {
                            last = Some(*started + o.elapsed);
                            let completion = o.usage.as_ref().map_or(0, |u| u.completion);
                            tokens += completion;
                            // The server's speed when it gave one, else time after the first token.
                            gen_secs += match o.tokens_per_sec {
                                Some(tps) if tps > 0.0 => completion as f64 / tps,
                                _ => (o.elapsed - o.ttft.unwrap_or_default()).as_secs_f64(),
                            };
                        }
                        (None, Some(_)) => last = Some(*started),
                        (None, None) => running = true,
                    }
                }
                Entry::Tool(t) if matches!(t.status, ToolStatus::Running(_) | ToolStatus::Approval(_) | ToolStatus::Asking) => running = true,
                _ => {}
            }
        }
        // A one-request prompt's own stats line already says it all.
        let Some(first) = first.filter(|_| requests > 1) else { continue };
        let running = running && end == entries.len();
        let until = if running { now } else { last.unwrap_or(first) };
        let mut parts = vec![format!("Σ {requests} requests"), format!("{} tokens", count(tokens))];
        if gen_secs > 0.0 {
            parts.push(format!("{:.1} tok/s", tokens as f64 / gen_secs));
        }
        parts.push(format!("{}{}", elapsed(until.saturating_duration_since(first)), if running { "…" } else { "" }));
        out.push((end, parts.join(" · ")));
    }
    out
}

/// `950`, `12.3k`, `123k`.
fn count(n: u64) -> String {
    match n {
        0..=999 => n.to_string(),
        1_000..=99_999 => format!("{:.1}k", n as f64 / 1000.0),
        _ => format!("{}k", n / 1000),
    }
}

/// `8.4s`, `1m 12s`, `1h 02m`.
fn elapsed(d: Duration) -> String {
    let secs = d.as_secs();
    match (secs / 3600, secs / 60 % 60, secs % 60) {
        (0, 0, _) => format!("{:.1}s", d.as_secs_f32()),
        (0, m, s) => format!("{m}m {s:02}s"),
        (h, m, _) => format!("{h}h {m:02}m"),
    }
}

/// Just enough Markdown to read replies: fenced code in color, headings
/// bold, the rest as-is.
fn push_markdown(text: &mut Text, content: &str) {
    let mut in_code = false;
    for line in content.trim_end().lines() {
        if line.trim_start().starts_with("```") {
            in_code = !in_code;
            text.push_line(Line::from(line.to_string().dark_gray()));
        } else if in_code {
            text.push_line(Line::from(line.to_string().yellow()));
        } else if line.starts_with('#') {
            text.push_line(Line::from(line.to_string().bold()));
        } else {
            text.push_line(Line::raw(line.to_string()));
        }
    }
}

/// A tool call: status icon and title, the diff for write/edit, output
/// (the tail while bash runs), and the approval prompt while waiting.
fn push_tool(text: &mut Text, tool: &ToolEntry, spinner: char) {
    let (icon, style) = match &tool.status {
        ToolStatus::Approval(_) | ToolStatus::Asking => ("?".to_string(), Style::new().yellow().bold()),
        ToolStatus::Running(_) => (spinner.to_string(), Style::new().yellow()),
        ToolStatus::Done => ("✓".to_string(), Style::new().green()),
        ToolStatus::Failed => ("✗".to_string(), Style::new().red()),
        ToolStatus::Denied | ToolStatus::Skipped(_) => ("⊘".to_string(), Style::new().dark_gray()),
    };
    let mut header = vec![Span::styled(format!("{icon} "), style), Span::raw(tool.title.clone()).bold()];
    if let ToolStatus::Running(started) = &tool.status {
        header.push(format!("  {:.0}s", started.elapsed().as_secs_f32()).dark_gray());
    }
    text.push_line(Line::from(header));

    let shown = tool.diff.len().min(MAX_DIFF_LINES);
    for line in &tool.diff[..shown] {
        text.push_line(match line {
            DiffLine::Context(n, l) => Line::from(format!("  {n:>5}   {l}").dark_gray()),
            DiffLine::Removed(n, l) => Line::from(format!("  {n:>5} - {l}").red()),
            DiffLine::Added(n, l) => Line::from(format!("  {n:>5} + {l}").green()),
        });
    }
    if tool.diff.len() > shown {
        text.push_line(Line::from(format!("        … {} more diff lines", tool.diff.len() - shown).dark_gray()));
    }

    let lines: Vec<&str> = tool.output.lines().collect();
    let running = matches!(tool.status, ToolStatus::Running(_));
    // Running: the newest lines; finished: the first ones.
    let (skip, take) = if running {
        (lines.len().saturating_sub(TOOL_RESULT_LINES), TOOL_RESULT_LINES)
    } else {
        (0, TOOL_RESULT_LINES)
    };
    if running && skip > 0 {
        text.push_line(Line::from(format!("    … {skip} earlier lines").dark_gray()));
    }
    for (n, line) in lines.iter().skip(skip).take(take).enumerate() {
        let prefix = if n == 0 && skip == 0 { "  ⎿ " } else { "    " };
        text.push_line(Line::from(format!("{prefix}{line}").dark_gray()));
    }
    if !running && lines.len() > TOOL_RESULT_LINES {
        text.push_line(Line::from(format!("    … {} more lines", lines.len() - TOOL_RESULT_LINES).dark_gray()));
    }
    match &tool.status {
        ToolStatus::Approval(always) => {
            let mut prompt = vec!["  allow?  ".yellow().bold(), "y".bold(), " once  ".into()];
            if let Some(what) = always {
                prompt.extend(["a".bold(), format!(" always for {what}  ").into()]);
            }
            prompt.extend(["n".bold(), " deny  ".into(), "esc".bold(), " stop".into()]);
            text.push_line(Line::from(prompt));
        }
        ToolStatus::Asking => text.push_line(Line::from("  waiting for your answer below".yellow())),
        ToolStatus::Denied => text.push_line(Line::from("  ⎿ denied".dark_gray().italic())),
        ToolStatus::Skipped(why) => text.push_line(Line::from(format!("  ⎿ {why}").dark_gray().italic())),
        _ => {}
    }
}

/// Messages as a readable transcript for summarizing. Tool results and very
/// long messages are shortened; if it's still over `max_chars`, it's cut
/// harder, then the middle goes.
/// Characters of text in `messages`: contents and tool-call arguments.
fn message_chars(messages: &[Value]) -> usize {
    let text = |v: &Value| v.as_str().map_or(0, str::len);
    messages
        .iter()
        .map(|m| {
            let calls = m["tool_calls"].as_array().into_iter().flatten();
            text(&m["content"]) + calls.map(|c| text(&c["function"]["arguments"]) + 20).sum::<usize>()
        })
        .sum()
}

/// A server error that says the request didn't fit the context window
/// (llama.cpp: "Context size has been exceeded", `exceed_context_size_error`).
pub fn context_exceeded(error: &str) -> bool {
    let e = error.to_lowercase();
    ["context size", "exceed_context", "context length", "maximum context", "context window"].iter().any(|s| e.contains(s))
}

fn transcript(messages: &[Value], max_chars: usize) -> String {
    let render = |tool_cap: usize, message_cap: usize| -> String {
        let cap = |s: &str, n: usize| -> String {
            if s.chars().count() <= n {
                s.to_string()
            } else {
                format!("{}… [{} more characters]", s.chars().take(n).collect::<String>(), s.chars().count() - n)
            }
        };
        let mut out = Vec::new();
        for m in messages {
            let content = m["content"].as_str().unwrap_or("");
            match m["role"].as_str() {
                Some("user") => out.push(format!("USER: {}", cap(content, message_cap))),
                Some("assistant") => {
                    if !content.trim().is_empty() {
                        out.push(format!("ASSISTANT: {}", cap(content, message_cap)));
                    }
                    for call in m["tool_calls"].as_array().into_iter().flatten() {
                        let name = call.pointer("/function/name").and_then(Value::as_str).unwrap_or("?");
                        let args = call.pointer("/function/arguments").and_then(Value::as_str).unwrap_or("");
                        out.push(format!("ASSISTANT CALLED {name}({})", cap(args, 500)));
                    }
                }
                Some("tool") => out.push(format!("TOOL RESULT: {}", cap(content, tool_cap))),
                _ => {}
            }
        }
        out.join("\n\n")
    };
    let mut text = render(1500, 6000);
    if text.len() > max_chars {
        text = render(300, 2000);
    }
    if text.len() > max_chars {
        // Keep the start (the original goals) and the recent end.
        let chars: Vec<char> = text.chars().collect();
        let head = max_chars / 4;
        let tail = max_chars - head;
        if chars.len() > head + tail {
            text = format!(
                "{}\n\n[… middle of the conversation omitted …]\n\n{}",
                chars[..head].iter().collect::<String>(),
                chars[chars.len() - tail..].iter().collect::<String>()
            );
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompts_with_tool_turns_get_totals() {
        let t0 = Instant::now();
        let reply = |at: u64, secs: u64, tokens: u64, tps: Option<f64>| Entry::Assistant {
            model: "m".into(),
            started: t0 + Duration::from_secs(at),
            first_token: None,
            reasoning: String::new(),
            content: String::new(),
            tool_text: String::new(),
            outcome: Some(Outcome {
                elapsed: Duration::from_secs(secs),
                ttft: Some(Duration::from_secs(1)),
                tokens_per_sec: tps,
                usage: Some(crate::client::Usage { prompt: 0, completion: tokens, total: tokens }),
                ..Default::default()
            }),
            error: None,
            restored: false,
        };
        let tool = |status| Entry::Tool(ToolEntry { title: "bash ls".into(), diff: Vec::new(), output: String::new(), status });
        let entries = vec![
            Entry::User("one request".into()),
            reply(0, 2, 10, Some(5.0)),
            Entry::User("with tools".into()),
            reply(10, 3, 400, Some(40.0)),
            tool(ToolStatus::Done),
            reply(70, 5, 800, None), // 800 tokens in 5 - 1 s after the first token
            Entry::Info("note".into()),
        ];
        let totals = prompt_totals(&entries, t0 + Duration::from_secs(1000));
        // Only the second prompt (two requests); shown after its last entry.
        // 1200 tokens over 10 + 4 s of generation; 10 s → 75 s is 1m 05s.
        assert_eq!(totals, [(7, "Σ 2 requests · 1.2k tokens · 85.7 tok/s · 1m 05s".to_string())]);

        // Still running (a tool is running): the clock counts up to now.
        let running = vec![
            Entry::User("one request".into()),
            reply(0, 2, 10, Some(5.0)),
            Entry::User("with tools".into()),
            reply(10, 3, 400, Some(40.0)),
            tool(ToolStatus::Done),
            reply(20, 2, 100, Some(50.0)),
            tool(ToolStatus::Running(t0)),
        ];
        let totals = prompt_totals(&running, t0 + Duration::from_secs(100));
        assert_eq!(totals, [(7, "Σ 2 requests · 500 tokens · 41.7 tok/s · 1m 30s…".to_string())]);
    }

    fn msg(role: &str, content: &str) -> Value {
        json!({ "role": role, "content": content })
    }

    fn tool_turn(id: &str) -> Vec<Value> {
        vec![
            json!({ "role": "assistant", "content": "", "tool_calls": [{ "id": id, "type": "function", "function": { "name": "read", "arguments": "{}" } }] }),
            json!({ "role": "tool", "tool_call_id": id, "content": "file" }),
        ]
    }

    #[test]
    fn compaction_keeps_the_last_exchange_and_valid_roles() {
        let mut chat = Chat::default();
        chat.messages = vec![msg("user", "one"), msg("assistant", "a1"), msg("user", "two"), msg("assistant", "a2")];
        assert_eq!(chat.compact_cut(false), Some(2));
        chat.apply_compaction(2, "- did one");
        let roles: Vec<&str> = chat.messages.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(roles, ["user", "assistant", "user", "assistant"], "summary + ack, then the kept exchange");
        assert!(chat.messages[0]["content"].as_str().unwrap().contains("- did one"));
        assert_eq!(chat.messages[2]["content"], "two");
        assert_eq!(chat.context_tokens, None);
    }

    #[test]
    fn projection_counts_what_was_added_since_the_last_reply() {
        let mut chat = Chat::default();
        // Nothing measured: the whole history, ~3 characters a token.
        chat.messages = vec![msg("user", &"x".repeat(300))];
        assert_eq!(chat.projected_tokens(0), 100);
        assert_eq!(chat.projected_tokens(30), 110, "plus the prompt about to be sent");

        chat.messages.push(msg("user", "read it"));
        chat.entries.push(Entry::Assistant {
            model: "m".into(),
            started: Instant::now(),
            first_token: None,
            reasoning: String::new(),
            content: String::new(),
            tool_text: String::new(),
            outcome: None,
            error: None,
            restored: false,
        });
        let reply = Outcome {
            usage: Some(crate::client::Usage { prompt: 900, completion: 100, total: 1000 }),
            tool_calls: vec![ToolCall { id: "c1".into(), name: "read".into(), arguments: "{}".into(), ..Default::default() }],
            ..Default::default()
        };
        let calls = chat.finish(Ok(reply));
        assert_eq!(chat.messages.len(), 3);
        assert_eq!(chat.projected_tokens(0), 1000, "the reply itself is in the measured count");
        chat.tool_results(&calls, &["y".repeat(3000)]);
        assert_eq!(chat.projected_tokens(0), 2000, "a big tool result counts before it is sent");

        // The same call with the same result, over and over: a nudge, then a stop.
        let same = ["x".to_string()];
        let seen: Vec<Repeat> = (0..REPEAT_STOP).map(|_| chat.repeat_check(&calls, &same)).collect();
        assert!(seen.iter().enumerate().all(|(i, r)| match i as u32 + 1 {
            REPEAT_NUDGE => matches!(r, Repeat::Nudge(text) if text.contains("the same `read` call 3 times")),
            REPEAT_STOP => *r == Repeat::Stop(REPEAT_STOP),
            _ => *r == Repeat::No,
        }), "{seen:?}");
        // After a stop the count starts over; a different result or call resets it too.
        assert_eq!([0; 2].map(|_| chat.repeat_check(&calls, &same)), [Repeat::No, Repeat::No]);
        assert_eq!(chat.repeat_check(&calls, &["other".to_string()]), Repeat::No);
        assert_eq!(chat.repeat_check(&calls, &same), Repeat::No);
        assert_eq!(chat.repeat_check(&calls, &same), Repeat::No);

        // A rolled-back prompt can leave the mark past the end.
        chat.messages.truncate(1);
        assert_eq!(chat.projected_tokens(0), 1000);
        chat.restore(vec![msg("user", &"z".repeat(600))], "m");
        assert_eq!(chat.projected_tokens(0), 200);
    }

    #[test]
    fn a_failed_tool_turn_keeps_its_history_for_compaction() {
        let mut chat = Chat::default();
        chat.messages = vec![msg("user", "old"), msg("assistant", "done"), msg("user", "fix the build")];
        chat.prompt_start = 2;
        assert_eq!(chat.current_prompt(), Some("fix the build"));
        chat.messages.extend(tool_turn("c1"));
        chat.failed("HTTP 400: exceed_context_size_error".into());
        assert_eq!(chat.messages.len(), 5, "failed() keeps the tool turn");
        assert_eq!(chat.compact_cut(true), Some(3));
        assert!(context_exceeded("HTTP 400: {\"error\":{\"type\":\"exceed_context_size_error\"}}"));
    }

    #[test]
    fn mid_run_compaction_keeps_the_current_tool_turn() {
        let mut chat = Chat::default();
        chat.messages = vec![msg("user", "fix the build")];
        chat.messages.extend(tool_turn("a"));
        chat.messages.extend(tool_turn("b"));
        // Between prompts, one long exchange: cut before its latest tool turn.
        assert_eq!(chat.compact_cut(false), Some(3));
        assert_eq!(chat.compact_cut(true), Some(3));
        chat.apply_compaction(3, "- goal: fix the build");
        let roles: Vec<&str> = chat.messages.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(roles, ["user", "assistant", "tool"], "no ack needed before an assistant message");
        assert_eq!(chat.messages[2]["tool_call_id"], "b");
    }

    #[test]
    fn short_conversations_are_not_compacted() {
        let mut chat = Chat::default();
        chat.messages = vec![msg("user", "hi"), msg("assistant", "hello")];
        assert_eq!(chat.compact_cut(false), None);
    }

    #[test]
    fn transcript_shortens_tool_output_to_fit() {
        let messages = vec![msg("user", "goal"), json!({ "role": "tool", "tool_call_id": "x", "content": "y".repeat(10_000) })];
        let full = transcript(&messages, 1_000_000);
        assert!(full.starts_with("USER: goal") && full.contains("[8500 more characters]"), "{}", &full[..80]);
        assert!(transcript(&messages, 600).len() < 1_000);
    }
}
