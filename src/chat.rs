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
    ("/model [name]", "list models, or switch to one"),
    ("/system [text]", "show, set, or (`/system -`) reset the system prompt"),
    ("/tools", "list the chat's tools (gauntlet.chat.tools)"),
    ("/mode [name]", "show or set the agent mode: manual, auto, plan"),
    ("/undo", "revert the agent's last file change"),
    ("/resume [N|id]", "list saved sessions, or reopen one"),
    ("/memory", "show the project memory file (GAUNTLET.md)"),
    ("/remember <note>", "add a note to the project memory"),
    ("/tasks", "open the tasks view (also ctrl+t)"),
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

#[derive(Default)]
pub struct Chat {
    /// Conversation sent to the model (user/assistant turns, no system).
    pub messages: Vec<Value>,
    /// `/system` override of `gauntlet.chat.system`.
    pub system_override: Option<Option<String>>,
    pub entries: Vec<Entry>,
    /// Job id of the reply being generated.
    pub pending: Option<u64>,
    /// Bumped whenever `messages` changes, so the app knows to save.
    pub revision: u64,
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
        self.revision += 1;
        self.entries.clear();
        self.scroll = None;
    }

    /// Replace the conversation with a saved one and rebuild the transcript
    /// from it: prompts, replies (no thinking or stats, which aren't saved),
    /// and tool calls with their results.
    pub fn restore(&mut self, messages: Vec<Value>, model: &str) {
        self.entries.clear();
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
        self.turns = 0;
        self.pending = None;
        self.scroll = None;
    }

    /// The input's text, recorded in history and cleared.
    pub fn take_input(&mut self) -> String {
        let text = self.input.take();
        if self.history.last() != Some(&text) {
            self.history.push(text.clone());
        }
        self.history_pos = None;
        text
    }

    /// Start a reply to `prompt`; returns the request to send.
    pub fn begin(&mut self, prompt: String, model: &str, settings: &ChatSettings, extras: Extras) -> Request {
        self.prompt_start = self.messages.len();
        self.messages.push(json!({ "role": "user", "content": prompt }));
        self.revision += 1;
        self.entries.push(Entry::User(prompt));
        self.turns = 0;
        self.next(model, settings, extras)
    }

    /// A new assistant entry and the request for it (the first turn, or a
    /// follow-up after tool results).
    pub fn next(&mut self, model: &str, settings: &ChatSettings, extras: Extras) -> Request {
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
        Request { messages, tools: extras.tools, max_tokens: settings.max_tokens, temperature: settings.temperature }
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
        let Some(Entry::Assistant { outcome: slot, error, content, .. }) = self.current() else { return Vec::new() };
        match result {
            Ok(outcome) => {
                *content = outcome.content.clone();
                let calls = outcome.tool_calls.clone();
                let message = convo::assistant_message(&outcome);
                *slot = Some(outcome);
                self.messages.push(message);
                self.revision += 1;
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

    /// A tool call is waiting for y/a/n.
    pub fn awaiting_approval(&self) -> bool {
        self.entries.iter().any(|e| matches!(e, Entry::Tool(ToolEntry { status: ToolStatus::Approval(_), .. })))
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

    fn scroll_by(&mut self, delta: i32) {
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
            let matches: Vec<Span> = COMMANDS
                .iter()
                .filter(|(c, _)| c.starts_with(word) || word.starts_with(c.split(' ').next().unwrap_or(c)))
                .flat_map(|(c, d)| [Span::raw(format!(" {c}")).cyan(), format!(" {d} ").dark_gray()])
                .collect();
            Line::from(matches)
        } else if self.awaiting_approval() {
            Line::from(vec![" y".yellow().bold(), " allow once · ".dark_gray(), "a".yellow().bold(), " always · ".dark_gray(), "n".yellow().bold(), " deny · ".dark_gray(), "esc".yellow().bold(), " stop · shift+tab mode".dark_gray()])
        } else if busy {
            Line::from(" esc stop · pgup/pgdn scroll".dark_gray())
        } else {
            Line::from(" tab model · shift+tab mode · ctrl+o thinking · ctrl+t tasks · pgup/pgdn · ctrl+c quit".dark_gray())
        };
        frame.render_widget(hint, hints);
        frame.render_widget(ctx.status.clone(), status);
    }

    fn draw_transcript(&mut self, frame: &mut Frame, area: Rect, ctx: &Ctx) {
        let mut text = Text::default();
        for entry in &self.entries {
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

        let paragraph = Paragraph::new(text).wrap(Wrap { trim: false }).block(Block::new().padding(ratatui::widgets::Padding::horizontal(1)));
        let lines = paragraph.line_count(area.width.saturating_sub(2));
        self.max_offset = u16::try_from(lines).unwrap_or(u16::MAX).saturating_sub(area.height);
        let offset = self.scroll.map_or(self.max_offset, |s| s.min(self.max_offset));
        self.shown_offset = offset;
        frame.render_widget(paragraph.scroll((offset, 0)), area);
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
        ToolStatus::Approval(_) => ("?".to_string(), Style::new().yellow().bold()),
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
        ToolStatus::Denied => text.push_line(Line::from("  ⎿ denied".dark_gray().italic())),
        ToolStatus::Skipped(why) => text.push_line(Line::from(format!("  ⎿ {why}").dark_gray().italic())),
        _ => {}
    }
}
