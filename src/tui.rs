use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use ratatui::crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::{execute, terminal};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Paragraph, Row, Table, TableState, Wrap};
use ratatui::{DefaultTerminal, Frame};

use crate::agent::{self, BashHandle, Mode, Prepared, Workspace};
use crate::chat::{self, Chat, ToolEntry, ToolStatus};
use crate::check::{self, CheckResult, TaskVerdict, Verdict};
use crate::client::{self, Delta, Outcome, ToolCall};
use crate::config::{self, Config, Request};
use crate::convo::{self, Conversation};
use crate::results::Recorder;
use crate::memory;
use crate::session::{self, Session};
use crate::stats;
use serde_json::Value;

const SPINNER: &[char] = &['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
/// How often the config file's mtime is checked, and how long it must stay
/// unchanged before reloading (editors often write in several steps).
const WATCH_INTERVAL: Duration = Duration::from_millis(250);

/// One run of a task (possibly several turns). Pending runs carry the id of
/// their current job, which the worker reports by.
enum Run {
    Queued { id: u64 },
    Running {
        id: u64,
        started: Instant,
        first_token: Option<Duration>,
        /// Streaming text of the current turn; earlier turns are in `convo`.
        content: String,
        reasoning: String,
        tool_text: String,
        convo: Conversation,
    },
    Done { outcome: Outcome, checks: Vec<CheckResult>, convo: Conversation },
    Failed { error: String, elapsed: Duration, convo: Option<Conversation> },
}

impl Run {
    fn id(&self) -> Option<u64> {
        match self {
            Run::Queued { id } | Run::Running { id, .. } => Some(*id),
            _ => None,
        }
    }

    /// `None` while pending; `Some(None)` if the request errored.
    fn verdict(&self) -> Option<Option<Verdict>> {
        match self {
            Run::Queued { .. } | Run::Running { .. } => None,
            Run::Done { checks, .. } => Some(Some(check::verdict(checks))),
            Run::Failed { .. } => Some(None),
        }
    }
}

/// The runs of one task on one model.
#[derive(Default)]
struct Cell {
    runs: Vec<Run>,
    selected_run: usize,
}

/// A cell's state rolled up over its runs.
enum Agg {
    Idle,
    Queued,
    Running,
    Finished(TaskVerdict),
}

impl Cell {
    fn pending(&self) -> bool {
        self.runs.iter().any(|r| r.id().is_some())
    }

    fn agg(&self, min_pass: f64) -> Agg {
        if self.runs.is_empty() {
            Agg::Idle
        } else if self.runs.iter().any(|r| matches!(r, Run::Running { .. })) {
            Agg::Running
        } else if self.pending() {
            Agg::Queued
        } else {
            let verdicts: Vec<_> = self.runs.iter().filter_map(Run::verdict).collect();
            Agg::Finished(check::task_verdict(&verdicts, min_pass))
        }
    }

    fn count(&self, f: impl Fn(&Option<Verdict>) -> bool) -> usize {
        self.runs.iter().filter_map(Run::verdict).filter(|v| f(v)).count()
    }

    fn run_ids(&self) -> impl Iterator<Item = u64> + '_ {
        self.runs.iter().filter_map(Run::id)
    }
}

/// UI-side state of one task; parallel to `config.tasks`.
struct TaskState {
    /// `Task::fingerprint` of the definition these runs were made with.
    fingerprint: String,
    /// One per `config.targets` entry; cells of models the task doesn't run
    /// on stay empty.
    cells: Vec<Cell>,
}

impl TaskState {
    fn new(fingerprint: String, targets: usize) -> Self {
        TaskState { fingerprint, cells: (0..targets).map(|_| Cell::default()).collect() }
    }
}

/// Requests to the worker thread.
struct Job {
    id: u64,
    server: String,
    model: String,
    request: Request,
    /// The task has tool handlers, so this turn may be followed by another.
    hold: bool,
}

/// FIFO of jobs, except that follow-up turns of a running conversation jump
/// the queue so a run's turns stay together. After a `hold` job the worker
/// waits until the main thread has handled its result (and pushed any
/// follow-up) and calls `release`.
#[derive(Default)]
struct JobQueue {
    state: Mutex<QueueState>,
    ready: Condvar,
}

#[derive(Default)]
struct QueueState {
    jobs: VecDeque<Job>,
    held: bool,
}

impl JobQueue {
    fn push(&self, job: Job, front: bool) {
        let mut state = self.state.lock().unwrap();
        if front {
            state.jobs.push_front(job);
        } else {
            state.jobs.push_back(job);
        }
        self.ready.notify_one();
    }

    fn pop(&self) -> Job {
        let mut state = self.state.lock().unwrap();
        loop {
            if !state.held {
                if let Some(job) = state.jobs.pop_front() {
                    state.held = job.hold;
                    return job;
                }
            }
            state = self.ready.wait(state).unwrap();
        }
    }

    fn release(&self) {
        self.state.lock().unwrap().held = false;
        self.ready.notify_one();
    }
}

/// Reports from the worker thread, keyed by job id.
enum Report {
    Started(u64),
    Delta(u64, Delta, String),
    Finished(u64, Result<Outcome, String>),
    /// Output chunk of a running agent bash command.
    ToolOutput(u64, String),
    /// An agent bash command finished: the result for the model.
    ToolDone(u64, String),
}

/// The tool calls of one chat turn, answered in order.
struct ToolBatch {
    calls: Vec<ToolCall>,
    /// One per answered call so far.
    results: Vec<String>,
    /// Transcript entry of the current call.
    entry: usize,
    state: BatchState,
    /// A Lua tool without a handler ends the reply after this batch.
    stop: bool,
}

enum BatchState {
    Idle,
    /// Waiting for y/a/n; the key is what `a` remembers.
    Approval(Prepared, Option<String>),
    Bash { id: u64, handle: BashHandle },
}

/// How an "always allow" key reads in the UI.
fn always_label(key: &str) -> String {
    match key.strip_prefix("bash:") {
        Some(word) => format!("`{word}` commands"),
        None => format!("{key}s"),
    }
}

/// Where a job's run lives: (task, target, run) indices.
type RunPos = (usize, usize, usize);

/// The chat is the main view; tasks are a secondary one (ctrl+t).
#[derive(PartialEq)]
enum View {
    Chat,
    Tasks,
}

struct App {
    view: View,
    chat: Chat,
    config_path: PathBuf,
    config: Config,
    tasks: Vec<TaskState>,
    table: TableState,
    /// Model shown in the detail pane (index into `config.targets`).
    target: usize,
    /// Detail scroll offset; `None` follows the stream while running and
    /// shows the top otherwise.
    scroll: Option<u16>,
    /// Offset and max offset actually used by the last draw.
    shown_offset: u16,
    max_offset: u16,
    show_reasoning: bool,
    tick: usize,
    next_id: u64,
    /// Job ids the worker should skip or abort.
    cancelled: Arc<Mutex<HashSet<u64>>>,
    jobs: Arc<JobQueue>,
    reports: Receiver<Report>,
    /// Agent workspace (`gauntlet.agent`); `None` for a plain chat.
    workspace: Option<Workspace>,
    mode: Mode,
    /// Approval keys allowed for the rest of the session (`a`).
    always: HashSet<String>,
    /// Tool calls of the current chat turn.
    batch: Option<ToolBatch>,
    /// For agent bash threads to report output.
    report_tx: Sender<Report>,
    recorder: Recorder,
    /// The working directory at launch (canonical): where the memory file is.
    cwd: PathBuf,
    /// Where this directory's sessions are saved (`None`: no home dir).
    sessions: Option<PathBuf>,
    /// The conversation being saved; replaced by `/clear` and `/resume`.
    session: Option<Session>,
    /// `chat.revision` at the last save.
    saved_revision: u64,
    /// Last reload or results-file message: (message, is_error).
    notice: Option<(String, bool)>,
    watch: Watch,
}

struct Watch {
    mtime: Option<SystemTime>,
    changed_at: Option<Instant>,
    last_poll: Instant,
}

pub fn run(config_path: PathBuf, config: Config, resume: bool) -> Result<(), Box<dyn std::error::Error>> {
    let cancelled = Arc::new(Mutex::new(HashSet::new()));
    let jobs = Arc::new(JobQueue::default());
    let (report_tx, reports) = mpsc::channel();
    spawn_worker(jobs.clone(), cancelled.clone(), report_tx.clone());
    let recorder = Recorder::new(&config_path, &config);
    let notice = recorder.path().map(|p| (format!("results → {}", p.display()), false));
    let cwd = std::env::current_dir().and_then(|d| d.canonicalize()).unwrap_or_default();
    let sessions = session::dir(&cwd);
    let mut chat = Chat::default();
    let mut welcome = format!(
        "gauntlet · chatting with {}. enter sends, alt+enter adds a line, /help lists commands.",
        config.targets[0].name
    );
    if let Some(agent) = &config.agent {
        welcome += &format!("\nagent in {} · read, write, edit, bash · shift+tab: manual → auto → plan · /undo reverts the last change", agent.root.display());
        welcome += &format!("\n{}", agent.bash_policy().describe());
    }
    if !config.chat.tools.is_empty() {
        let names: Vec<&str> = config.chat.tools.iter().map(|t| t.name.as_str()).collect();
        welcome += &format!("\ntools: {}", names.join(", "));
    }
    welcome += "\nconversations are saved · /resume lists them, gauntlet --continue reopens the last one";
    if let Some(m) = memory::load(&cwd) {
        welcome += &format!("\nproject memory: {} ({} lines) · /memory shows it, /remember adds to it", m.name(), m.text.lines().count());
    }
    if !config.tasks.is_empty() {
        welcome += &format!("\n{} task(s) from {} are running — ctrl+t to see them.", config.tasks.len(), config_path.display());
    }
    chat.info(welcome);
    let mut app = App {
        view: View::Chat,
        chat,
        cwd: cwd.clone(),
        sessions: sessions.clone(),
        session: sessions.as_deref().map(Session::new),
        saved_revision: 0,
        workspace: config.agent.as_ref().map(|a| Workspace::new(a.root.clone(), a.bash_policy())),
        mode: config.agent.as_ref().map_or(Mode::Manual, |a| a.mode),
        always: HashSet::new(),
        batch: None,
        report_tx,
        tasks: config.tasks.iter().map(|t| TaskState::new(t.fingerprint(), config.targets.len())).collect(),
        table: TableState::default().with_selected((!config.tasks.is_empty()).then_some(0)),
        target: 0,
        watch: Watch { mtime: mtime(&config_path), changed_at: None, last_poll: Instant::now() },
        config_path,
        config,
        scroll: None,
        shown_offset: 0,
        max_offset: 0,
        show_reasoning: true,
        tick: 0,
        next_id: 0,
        cancelled,
        jobs,
        reports,
        recorder,
        notice,
    };
    app.enqueue_all();
    if resume {
        app.resume(None);
    }

    let terminal = ratatui::init();
    // Bracketed paste keeps pasted newlines from submitting; the keyboard
    // enhancement lets terminals that support it report shift+enter.
    let enhanced = terminal::supports_keyboard_enhancement().unwrap_or(false);
    let mut out = std::io::stdout();
    let _ = execute!(out, EnableBracketedPaste);
    if enhanced {
        let _ = execute!(out, PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES));
    }
    let result = app.event_loop(terminal);
    if enhanced {
        let _ = execute!(out, PopKeyboardEnhancementFlags);
    }
    let _ = execute!(out, DisableBracketedPaste);
    ratatui::restore();
    result
}

fn mtime(path: &std::path::Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// One worker runs jobs sequentially: a local llama.cpp server typically
/// serves a single slot, so parallel requests would only queue up there.
fn spawn_worker(queue: Arc<JobQueue>, cancelled: Arc<Mutex<HashSet<u64>>>, report_tx: Sender<Report>) {
    let is_cancelled = move |id: u64| cancelled.lock().unwrap().contains(&id);
    thread::spawn(move || {
        loop {
            let job = queue.pop();
            if is_cancelled(job.id) {
                if job.hold {
                    queue.release();
                }
                continue;
            }
            if report_tx.send(Report::Started(job.id)).is_err() {
                break;
            }
            let result = client::complete(&job.server, &job.model, &job.request, |kind, text| {
                !is_cancelled(job.id)
                    && report_tx.send(Report::Delta(job.id, kind, text.to_string())).is_ok()
            });
            if report_tx.send(Report::Finished(job.id, result)).is_err() {
                break;
            }
        }
    });
}

impl App {
    fn event_loop(&mut self, mut terminal: DefaultTerminal) -> Result<(), Box<dyn std::error::Error>> {
        loop {
            while let Ok(report) = self.reports.try_recv() {
                self.apply(report);
            }
            self.poll_config();
            self.autosave();
            terminal.draw(|frame| self.draw(frame))?;
            self.tick = self.tick.wrapping_add(1);

            if !event::poll(Duration::from_millis(50))? {
                continue;
            }
            let key = match event::read()? {
                Event::Paste(text) if self.view == View::Chat => {
                    self.chat.paste(&text);
                    continue;
                }
                Event::Key(key) if key.kind == KeyEventKind::Press => key,
                _ => continue,
            };
            let quit = match self.view {
                View::Chat => self.chat_key(key),
                View::Tasks => self.tasks_key(key),
            };
            if quit {
                return Ok(());
            }
        }
    }

    /// Keys in the tasks view. Returns true to quit.
    fn tasks_key(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('c') if ctrl => return true,
            KeyCode::Char('q') => return true,
            KeyCode::Esc | KeyCode::Char('i') => self.view = View::Chat,
            KeyCode::Char('t') if ctrl => self.view = View::Chat,
            KeyCode::Char('j') | KeyCode::Down => self.select(1),
            KeyCode::Char('k') | KeyCode::Up => self.select(-1),
            KeyCode::Char('g') | KeyCode::Home => self.select(isize::MIN),
            KeyCode::Char('G') | KeyCode::End => self.select(isize::MAX),
            KeyCode::Char('h') | KeyCode::Left => self.select_run(-1),
            KeyCode::Char('l') | KeyCode::Right => self.select_run(1),
            KeyCode::Tab => self.select_target(1),
            KeyCode::BackTab => self.select_target(-1),
            KeyCode::Char('J') | KeyCode::PageDown => self.scroll_by(5),
            KeyCode::Char('K') | KeyCode::PageUp => self.scroll_by(-5),
            KeyCode::Char('t') => self.show_reasoning = !self.show_reasoning,
            KeyCode::Enter | KeyCode::Char('r') => {
                if let Some(i) = self.table.selected() {
                    self.enqueue(i);
                }
            }
            KeyCode::Char('a') => self.enqueue_all(),
            KeyCode::Char('x') => {
                if let Some(i) = self.table.selected() {
                    self.cancel(i);
                }
            }
            KeyCode::Char('R') => self.reload(),
            _ => {}
        }
        false
    }

    /// Keys in the chat view. Returns true to quit.
    fn chat_key(&mut self, key: KeyEvent) -> bool {
        // A tool call waiting for approval takes y / a / n (esc stops, as usual).
        if self.batch.as_ref().is_some_and(|b| matches!(b.state, BatchState::Approval(..)))
            && key.modifiers.difference(KeyModifiers::SHIFT).is_empty()
        {
            let handled = match key.code {
                KeyCode::Char('y') => Some(self.approve(false)),
                KeyCode::Char('a') => Some(self.approve(true)),
                KeyCode::Char('n') => Some(self.deny()),
                _ => None,
            };
            if handled.is_some() {
                return false;
            }
        }
        match self.chat.handle_key(key) {
            chat::Action::None => {}
            chat::Action::Quit => return true,
            chat::Action::Tasks => self.view = View::Tasks,
            chat::Action::Thinking => self.show_reasoning = !self.show_reasoning,
            chat::Action::Model(delta) => self.select_target(delta),
            chat::Action::Mode => self.cycle_mode(),
            chat::Action::Cancel => self.stop_chat(),
            chat::Action::Submit => {
                if self.chat_busy() {
                    self.notice = Some(("still answering — esc stops it".into(), true));
                    return false;
                }
                let text = self.chat.take_input();
                return self.submit(text.trim().to_string());
            }
        }
        false
    }

    /// A prompt or slash command from the chat input. Returns true to quit.
    fn submit(&mut self, text: String) -> bool {
        self.notice = None;
        if let Some(command) = text.strip_prefix('/') {
            return self.command(command);
        }
        let extras = self.extras();
        let request = self.chat.begin(text, &self.config.targets[self.target].name, &self.config.chat, extras);
        self.send_chat(request);
        false
    }

    /// System prompt and tools for the next chat request. The system prompt
    /// is the agent's instructions (a plain chat gets just the date/OS
    /// line), the project memory file (read fresh each time, so edits apply
    /// right away), then the user's system
    /// prompt. Tools: the agent's (filtered by mode) plus the configured Lua
    /// tools, which plan mode leaves out since their side effects are unknown.
    fn extras(&mut self) -> chat::Extras {
        let settings = &self.config.chat;
        let mut parts = Vec::new();
        match &self.workspace {
            Some(workspace) => parts.push(agent::system_prompt(self.mode, &workspace.root, &workspace.bash)),
            // A plain chat still gets the date and OS.
            None => parts.push(agent::environment()),
        }
        if let Some(memory) = memory::load(&self.cwd) {
            parts.push(memory.prompt(self.workspace.is_some()));
            // The model has the whole file now; let it edit without a read.
            if let (false, Some(workspace)) = (memory.truncated, &mut self.workspace) {
                workspace.mark_read(&memory.path);
            }
        }
        parts.extend(self.chat.system(settings).map(str::to_string));
        let system = (!parts.is_empty()).then(|| parts.join("\n\n"));
        if self.workspace.is_none() {
            return chat::Extras { system, tools: settings.tool_schemas.clone() };
        }
        let mut tools = agent::schemas(self.mode);
        if self.mode != Mode::Plan {
            if let Some(Value::Array(lua)) = &settings.tool_schemas {
                tools.extend(lua.iter().cloned());
            }
        }
        chat::Extras { system, tools: Some(Value::Array(tools)) }
    }

    /// Queue a chat turn ahead of queued task runs (it still waits for a run
    /// in progress). Not a `hold` job: a turn may wait on approvals, and
    /// tasks shouldn't stall meanwhile.
    fn send_chat(&mut self, request: Request) {
        let target = &self.config.targets[self.target];
        let id = self.next_id;
        self.next_id += 1;
        let job = Job { id, server: target.server.clone(), model: target.model.clone(), request, hold: false };
        self.chat.pending = Some(id);
        self.jobs.push(job, true);
    }

    /// A chat reply or its tool calls are in progress.
    fn chat_busy(&self) -> bool {
        self.chat.pending.is_some() || self.batch.is_some()
    }

    /// A chat turn ended: work through its tool calls (`advance_batch`).
    fn finish_chat(&mut self, result: Result<Outcome, String>) {
        let calls = self.chat.finish(result);
        if calls.is_empty() {
            return;
        }
        if self.chat.turns >= self.config.chat.max_turns {
            let results: Vec<String> = calls.iter().map(|_| "(not run: max_turns reached)".to_string()).collect();
            for call in &calls {
                let entry = ToolEntry::new(format!("{} {}", call.name, call.arguments), ToolStatus::Skipped("max_turns reached".into()));
                self.chat.push_tool(entry);
            }
            self.chat.tool_results(&calls, &results);
            return;
        }
        self.batch = Some(ToolBatch { calls, results: Vec::new(), entry: 0, state: BatchState::Idle, stop: false });
        self.advance_batch();
    }

    /// Handle the batch's calls in order until one needs approval or is a
    /// running bash command; when all are answered, send the next turn.
    fn advance_batch(&mut self) {
        loop {
            let Some(batch) = &self.batch else { return };
            if !matches!(batch.state, BatchState::Idle) {
                return;
            }
            let n = batch.results.len();
            if n == batch.calls.len() {
                let batch = self.batch.take().expect("checked");
                self.chat.tool_results(&batch.calls, &batch.results);
                if !batch.stop {
                    let extras = self.extras();
                    let request = self.chat.next(&self.config.targets[self.target].name, &self.config.chat, extras);
                    self.send_chat(request);
                }
                return;
            }
            let call = batch.calls[n].clone();

            // Configured Lua tools.
            if let Some(tool) = self.config.chat.tools.iter().find(|t| t.name == call.name) {
                let title = format!("{}({})", call.name, call.arguments);
                let (entry, result, stop) = match &tool.handler {
                    _ if self.mode == Mode::Plan => (
                        ToolEntry::new(title, ToolStatus::Skipped("plan mode is read-only".into())),
                        "error: plan mode is read-only; only `read` is available".to_string(),
                        false,
                    ),
                    Some(handler) => {
                        let result = convo::call_handler(&self.config.lua, handler, &call);
                        let mut entry = ToolEntry::new(title, ToolStatus::Done);
                        entry.output = result.clone();
                        (entry, result, false)
                    }
                    None => (
                        ToolEntry::new(title, ToolStatus::Skipped("no handler — the reply stops here".into())),
                        "(no handler)".to_string(),
                        true,
                    ),
                };
                self.chat.push_tool(entry);
                let batch = self.batch.as_mut().expect("checked");
                batch.stop |= stop;
                batch.results.push(result);
                continue;
            }

            let mode = self.mode;
            let prepared = self.workspace.as_mut().and_then(|w| w.prepare(&call.name, &call.arguments, mode));
            let prepared = match prepared {
                None => {
                    let mut entry = ToolEntry::new(format!("{} {}", call.name, call.arguments), ToolStatus::Failed);
                    entry.output = format!("unknown tool {}", call.name);
                    self.chat.push_tool(entry);
                    self.finish_call(format!("error: unknown tool `{}`", call.name));
                    continue;
                }
                Some(Prepared::Done { summary, result, ok }) => {
                    let mut entry = ToolEntry::new(summary, if ok { ToolStatus::Done } else { ToolStatus::Failed });
                    if !ok {
                        entry.output = result.clone();
                    }
                    self.chat.push_tool(entry);
                    self.finish_call(result);
                    continue;
                }
                Some(p) => p,
            };
            let mut entry = match &prepared {
                Prepared::Change(c) => {
                    let verb = if c.old.is_none() { "create" } else { c.tool };
                    let mut e = ToolEntry::new(format!("{verb} {}  {}", c.shown, c.stat()), ToolStatus::Done);
                    e.diff = c.diff.clone();
                    e
                }
                Prepared::Bash { command, .. } => ToolEntry::new(format!("bash  {command}"), ToolStatus::Done),
                Prepared::Done { .. } => unreachable!("handled above"),
            };
            let key = agent::approval_key(&prepared);
            let allowed = match &prepared {
                Prepared::Bash { command, .. } => {
                    self.config.agent.as_ref().is_some_and(|a| agent::allowed(command, &a.allow))
                }
                _ => false,
            };
            let ask = mode == Mode::Manual && !allowed && !key.as_ref().is_some_and(|k| self.always.contains(k));
            if ask {
                entry.status = ToolStatus::Approval(key.as_deref().map(always_label));
                let index = self.chat.push_tool(entry);
                let batch = self.batch.as_mut().expect("checked");
                batch.entry = index;
                batch.state = BatchState::Approval(prepared, key);
                return;
            }
            let index = self.chat.push_tool(entry);
            self.batch.as_mut().expect("checked").entry = index;
            self.execute(prepared);
        }
    }

    /// Run an approved (or auto) change or command for the current call.
    fn execute(&mut self, prepared: Prepared) {
        let Some(index) = self.batch.as_ref().map(|b| b.entry) else { return };
        match prepared {
            Prepared::Change(change) => {
                let result = self.workspace.as_mut().map_or(Err("no workspace".to_string()), |w| w.apply(&change));
                let (status, text) = match result {
                    Ok(text) => (ToolStatus::Done, text),
                    Err(e) => (ToolStatus::Failed, format!("error: {e}")),
                };
                if let Some(entry) = self.chat.tool_mut(index) {
                    entry.status = status;
                    entry.output = text.lines().next().unwrap_or("").to_string();
                }
                self.finish_call(text);
            }
            Prepared::Bash { command, timeout } => {
                let id = self.next_id;
                self.next_id += 1;
                let Some(workspace) = &self.workspace else { return };
                let (root, policy) = (workspace.root.clone(), workspace.bash.clone());
                let (out_tx, done_tx) = (self.report_tx.clone(), self.report_tx.clone());
                let spawned = agent::spawn_bash(
                    &command,
                    &policy,
                    &root,
                    timeout,
                    move |chunk| {
                        let _ = out_tx.send(Report::ToolOutput(id, chunk));
                    },
                    move |result| {
                        let _ = done_tx.send(Report::ToolDone(id, result));
                    },
                );
                match spawned {
                    Ok(handle) => {
                        if let Some(entry) = self.chat.tool_mut(index) {
                            entry.status = ToolStatus::Running(Instant::now());
                        }
                        if let Some(batch) = &mut self.batch {
                            batch.state = BatchState::Bash { id, handle };
                        }
                    }
                    Err(e) => {
                        if let Some(entry) = self.chat.tool_mut(index) {
                            entry.status = ToolStatus::Failed;
                            entry.output = e.clone();
                        }
                        self.finish_call(format!("error: {e}"));
                    }
                }
            }
            Prepared::Done { .. } => {}
        }
    }

    /// The current call is answered; on to the next.
    fn finish_call(&mut self, result: String) {
        if let Some(batch) = &mut self.batch {
            batch.results.push(result);
            batch.state = BatchState::Idle;
        }
    }

    /// y / a in manual mode (and switching to auto while asked).
    fn approve(&mut self, always: bool) {
        let Some(batch) = &mut self.batch else { return };
        let BatchState::Approval(..) = batch.state else { return };
        let BatchState::Approval(prepared, key) = std::mem::replace(&mut batch.state, BatchState::Idle) else { unreachable!() };
        if always {
            if let Some(key) = key {
                self.notice = Some((format!("always allowing {} this session", always_label(&key)), false));
                self.always.insert(key);
            }
        }
        let index = batch.entry;
        if let Some(entry) = self.chat.tool_mut(index) {
            entry.status = ToolStatus::Done;
        }
        self.execute(prepared);
        self.advance_batch();
    }

    /// n: the model hears no and carries on.
    fn deny(&mut self) {
        let Some(batch) = &mut self.batch else { return };
        let BatchState::Approval(..) = batch.state else { return };
        batch.state = BatchState::Idle;
        let index = batch.entry;
        if let Some(entry) = self.chat.tool_mut(index) {
            entry.status = ToolStatus::Denied;
        }
        self.finish_call("The user denied this tool call. Don't retry it as is; ask or try something else.".into());
        self.advance_batch();
    }

    /// Esc during tool calls: kill a running command, answer the rest as
    /// stopped, and end the reply.
    fn stop_batch(&mut self) {
        let Some(mut batch) = self.batch.take() else { return };
        let status = match std::mem::replace(&mut batch.state, BatchState::Idle) {
            BatchState::Bash { handle, .. } => {
                handle.kill();
                Some(ToolStatus::Skipped("stopped by the user (killed)".into()))
            }
            BatchState::Approval(..) => Some(ToolStatus::Denied),
            BatchState::Idle => None,
        };
        if let (Some(status), Some(entry)) = (status, self.chat.tool_mut(batch.entry)) {
            entry.status = status;
        }
        while batch.results.len() < batch.calls.len() {
            batch.results.push("(not run: the user stopped the reply)".into());
        }
        self.chat.tool_results(&batch.calls, &batch.results);
        self.chat.info("stopped");
    }

    fn cycle_mode(&mut self) {
        if self.workspace.is_none() {
            return;
        }
        self.mode = self.mode.next();
        // Switching to auto answers a pending question.
        if self.mode == Mode::Auto && self.batch.as_ref().is_some_and(|b| matches!(b.state, BatchState::Approval(..))) {
            self.approve(false);
        }
    }

    /// Bash output and results (sent from the command's thread).
    fn apply_tool_report(&mut self, report: Report) {
        let Some(batch) = &self.batch else { return };
        let BatchState::Bash { id: running, .. } = &batch.state else { return };
        let index = batch.entry;
        match report {
            Report::ToolOutput(id, chunk) if id == *running => {
                if let Some(entry) = self.chat.tool_mut(index) {
                    entry.output.push_str(&chunk);
                }
            }
            Report::ToolDone(id, result) if id == *running => {
                if let Some(entry) = self.chat.tool_mut(index) {
                    entry.status = if result.starts_with("exit code 0\n") { ToolStatus::Done } else { ToolStatus::Failed };
                    entry.output = result.clone();
                }
                self.finish_call(result);
                self.advance_batch();
            }
            _ => {}
        }
    }

    fn command(&mut self, command: &str) -> bool {
        let (name, arg) = command.split_once(char::is_whitespace).map_or((command, ""), |(n, a)| (n, a.trim()));
        match name {
            "quit" | "exit" | "q" => return true,
            "clear" | "new" => {
                self.stop_chat();
                self.chat.clear();
                self.saved_revision = self.chat.revision;
                self.session = self.sessions.as_deref().map(Session::new);
                self.chat.info(format!("new conversation with {}", self.config.targets[self.target].name));
            }
            "tasks" => self.view = View::Tasks,
            "model" | "models" if arg.is_empty() => {
                let list: Vec<String> = self
                    .config
                    .targets
                    .iter()
                    .enumerate()
                    .map(|(n, t)| {
                        let mark = if n == self.target { "▶" } else { " " };
                        format!("{mark} {}  ({} @ {})", t.name, t.model, t.server)
                    })
                    .collect();
                self.chat.info(format!("models (tab cycles, /model <name> picks):\n{}", list.join("\n")));
            }
            "model" | "models" => match self.config.targets.iter().position(|t| t.name == arg || t.model == arg) {
                Some(t) => {
                    self.target = t;
                    self.chat.info(format!("model → {}", self.config.targets[t].name));
                }
                None => self.chat.info(format!("no model named '{arg}' (see /model)")),
            },
            "system" if arg.is_empty() => {
                let current = self.chat.system(&self.config.chat).unwrap_or("(none)").to_string();
                self.chat.info(format!("system prompt: {current}"));
            }
            "system" => {
                self.chat.system_override = if arg == "-" { None } else { Some(Some(arg.to_string())) };
                let current = self.chat.system(&self.config.chat).unwrap_or("(none)").to_string();
                self.chat.info(format!("system prompt → {current}"));
            }
            "undo" => {
                let message = match &mut self.workspace {
                    None => "no agent (gauntlet.agent isn't set)".to_string(),
                    Some(w) => w.undo().unwrap_or_else(|| "nothing to undo".to_string()),
                };
                self.chat.info(message);
            }
            "mode" if arg.is_empty() => self.chat.info(format!("mode: {:?} (shift+tab cycles manual → auto → plan)", self.mode).to_lowercase()),
            "mode" => match agent::Mode::parse(arg) {
                Some(mode) if self.workspace.is_some() => {
                    self.mode = mode;
                    self.chat.info(format!("mode → {arg}"));
                }
                Some(_) => self.chat.info("no agent (gauntlet.agent isn't set)"),
                None => self.chat.info("modes: manual, auto, plan"),
            },
            "remember" if arg.is_empty() => self.chat.info("usage: /remember <note> — appends it to the project memory file"),
            "remember" => match memory::remember(&self.cwd, arg) {
                Ok(path) => self.chat.info(format!("remembered in {} (used from the next message on)", path.display())),
                Err(e) => self.chat.info(format!("can't remember: {e}")),
            },
            "memory" => match memory::load(&self.cwd) {
                Some(m) => {
                    let lines = m.text.lines().count();
                    let cut = if m.truncated { " (cut to 32 KB in the prompt)" } else { "" };
                    self.chat.info(format!("{} · {lines} lines{cut}, sent with every message:\n{}", m.path.display(), m.text));
                }
                None => self.chat.info(format!(
                    "no project memory yet ({} in {}); /remember <note> creates GAUNTLET.md",
                    memory::FILES.join(" or "),
                    self.cwd.display()
                )),
            },
            "resume" | "sessions" => {
                if self.chat_busy() {
                    self.chat.info("busy — esc first, then /resume");
                } else {
                    self.resume(Some(arg));
                }
            }
            "tools" => {
                let tools = &self.config.chat.tools;
                if tools.is_empty() {
                    self.chat.info("no chat tools — add them to gauntlet.chat.tools (same format as task tools)");
                } else {
                    let list: Vec<String> = tools
                        .iter()
                        .map(|t| format!("  {}{}", t.name, if t.handler.is_some() { "" } else { "  (no handler: the reply stops at the call)" }))
                        .collect();
                    self.chat.info(format!("tools (max_turns {}):\n{}", self.config.chat.max_turns, list.join("\n")));
                }
            }
            "help" | "?" => {
                let commands: Vec<String> = chat::COMMANDS.iter().map(|(c, d)| format!("  {c:<16} {d}")).collect();
                self.chat.info(format!(
                    "commands:\n{}\nkeys: enter send · alt+enter / shift+enter / ctrl+j newline · ↑↓ history · esc stop\n      tab model · shift+tab agent mode · y/a/n answer approvals · ctrl+o thinking · ctrl+t tasks · ctrl+u clear line · ctrl+w delete word · ctrl+c quit",
                    commands.join("\n")
                ));
            }
            _ => self.chat.info(format!("unknown command /{name} — /help lists them")),
        }
        false
    }

    /// Save the conversation if it changed since the last save.
    fn autosave(&mut self) {
        if self.chat.revision == self.saved_revision {
            return;
        }
        self.saved_revision = self.chat.revision;
        let (Some(session), Ok(cwd)) = (&self.session, std::env::current_dir()) else { return };
        let model = &self.config.targets[self.target].name;
        if let Err(e) = session.save(&cwd, model, &self.chat.messages) {
            self.notice = Some((e, true));
        }
    }

    /// `/resume` (list), `/resume N` / `/resume <id prefix>` (load), or
    /// `--continue` (`which = None`: the most recent).
    fn resume(&mut self, which: Option<&str>) {
        let Some(dir) = self.sessions.clone() else {
            return self.chat.info("sessions aren't saved: no home directory");
        };
        let saved = session::list(&dir);
        // The current conversation is in the list too once saved; offer the others.
        let current = self.session.as_ref().map(|s| s.id.clone());
        let others: Vec<&session::Summary> = saved.iter().filter(|s| Some(&s.id) != current.as_ref()).collect();
        let chosen = match which {
            None => others.first().copied(),
            Some("") => {
                if others.is_empty() {
                    return self.chat.info("no saved sessions for this directory yet");
                }
                let lines: Vec<String> = others
                    .iter()
                    .take(20)
                    .enumerate()
                    .map(|(n, s)| {
                        let when = session::local_time(s.updated, "%Y-%m-%d %H:%M");
                        format!("  {:>2}. {when} · {:>3} msgs · {}", n + 1, s.messages, s.title)
                    })
                    .collect();
                return self.chat.info(format!("saved sessions (/resume N to open):\n{}", lines.join("\n")));
            }
            Some(arg) => match arg.parse::<usize>() {
                Ok(n) if n >= 1 => others.get(n - 1).copied(),
                _ => others.iter().find(|s| s.id.starts_with(arg)).copied(),
            },
        };
        let Some(summary) = chosen else {
            return self.chat.info(match which {
                None => "no earlier session to continue in this directory".to_string(),
                Some(arg) => format!("no session '{arg}' (/resume lists them)"),
            });
        };
        match session::load(&summary.path) {
            Err(e) => self.chat.info(format!("can't resume: {e}")),
            Ok(loaded) => {
                if let Some(t) = loaded.model.as_ref().and_then(|m| self.config.targets.iter().position(|t| &t.name == m)) {
                    self.target = t;
                }
                let model = self.config.targets[self.target].name.clone();
                let count = loaded.messages.len();
                self.chat.restore(loaded.messages, &model);
                self.chat.info(format!(
                    "resumed \"{}\" ({count} messages, last active {}); new messages continue this session",
                    summary.title,
                    session::local_time(summary.updated, "%Y-%m-%d %H:%M")
                ));
                // Restoring isn't a change worth re-saving.
                self.saved_revision = self.chat.revision;
                self.session = Some(loaded.session);
            }
        }
    }

    /// Esc in the chat: abort the reply being generated.
    fn stop_chat(&mut self) {
        if self.batch.is_some() {
            self.stop_batch();
        } else if let Some(id) = self.chat.pending {
            self.cancel_ids(std::iter::once(id));
            self.chat.stopped();
        }
    }

    fn find(&self, id: u64) -> Option<RunPos> {
        self.tasks.iter().enumerate().find_map(|(i, state)| {
            state.cells.iter().enumerate().find_map(|(t, cell)| {
                cell.runs.iter().position(|r| r.id() == Some(id)).map(|r| (i, t, r))
            })
        })
    }

    fn run_mut(&mut self, (i, t, r): RunPos) -> &mut Run {
        &mut self.tasks[i].cells[t].runs[r]
    }

    /// Reports for unknown ids (cancelled, or dropped by a reload) are ignored.
    fn apply(&mut self, report: Report) {
        if matches!(report, Report::ToolOutput(..) | Report::ToolDone(..)) {
            return self.apply_tool_report(report);
        }
        if self.chat.pending.is_some() {
            match report {
                Report::Started(id) if Some(id) == self.chat.pending => return self.chat.started(),
                Report::Delta(id, kind, text) if Some(id) == self.chat.pending => return self.chat.delta(kind, &text),
                Report::Finished(id, result) if Some(id) == self.chat.pending => {
                    self.finish_chat(result);
                    // Chat jobs with tool handlers are `hold` jobs too.
                    self.jobs.release();
                    return;
                }
                _ => {}
            }
        }
        match report {
            Report::Started(id) => {
                let Some(pos) = self.find(id) else { return };
                let fresh = Conversation::new(&self.config.tasks[pos.0]);
                let run = self.run_mut(pos);
                if let Run::Running { content, reasoning, tool_text, .. } = run {
                    // Follow-up turn of a conversation already in progress.
                    content.clear();
                    reasoning.clear();
                    tool_text.clear();
                    return;
                }
                *run = Run::Running {
                    id,
                    started: Instant::now(),
                    first_token: None,
                    content: String::new(),
                    reasoning: String::new(),
                    tool_text: String::new(),
                    convo: fresh,
                };
                // Follow along to the next run unless the user is reading the
                // previous one.
                let (i, t, r) = pos;
                let viewing = self.table.selected() == Some(i) && self.target == t;
                let cell = &mut self.tasks[i].cells[t];
                if (!viewing || self.scroll.is_none()) && cell.selected_run + 1 == r {
                    cell.selected_run = r;
                }
            }
            Report::Delta(id, kind, text) => {
                let Some(pos) = self.find(id) else { return };
                if let Run::Running { started, first_token, content, reasoning, tool_text, .. } = self.run_mut(pos) {
                    first_token.get_or_insert_with(|| started.elapsed());
                    match kind {
                        Delta::Content => content.push_str(&text),
                        Delta::Reasoning => reasoning.push_str(&text),
                        Delta::ToolCall => tool_text.push_str(&text),
                    }
                }
            }
            Report::Finished(id, result) => {
                self.finish(id, result);
                // Every Finished report unblocks a worker waiting on a `hold` job.
                self.jobs.release();
            }
            Report::ToolOutput(..) | Report::ToolDone(..) => {}
        }
    }

    /// A job ended: continue the conversation if tool handlers answered,
    /// otherwise evaluate checks, record the run and mark it done.
    fn finish(&mut self, id: u64, result: Result<Outcome, String>) {
        let Some(pos) = self.find(id) else { return };
        let (i, t, _) = pos;
        let fresh = Conversation::new(&self.config.tasks[i]);
        let Run::Running { started, convo, .. } = self.run_mut(pos) else { return };
        let (elapsed, mut convo) = (started.elapsed(), std::mem::replace(convo, fresh));
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(error) => {
                self.record(pos, &convo, None, &[], Some(&error));
                *self.run_mut(pos) = Run::Failed { error, elapsed, convo: Some(convo) };
                return;
            }
        };
        if convo.advance(&self.config.lua, &self.config.tasks[i], outcome) {
            // Tool results are in; send the next turn right away.
            let job = self.job(i, t, convo.request(&self.config.tasks[i]));
            if let Run::Running { id, convo: slot, content, reasoning, tool_text, .. } = self.run_mut(pos) {
                *id = job.id;
                *slot = convo;
                // Earlier turns now render from `convo`.
                content.clear();
                reasoning.clear();
                tool_text.clear();
            }
            self.jobs.push(job, true);
            return;
        }
        let outcome = convo.outcome();
        let checks = check::evaluate(&self.config.lua, &self.config.tasks[i].expect, &outcome);
        self.record(pos, &convo, Some(&outcome), &checks, None);
        *self.run_mut(pos) = Run::Done { outcome, checks, convo };
    }

    fn record(&mut self, (i, t, r): RunPos, convo: &Conversation, outcome: Option<&Outcome>, checks: &[CheckResult], error: Option<&str>) {
        let (task, target) = (&self.config.tasks[i], &self.config.targets[t]);
        if let Err(e) = self.recorder.record(target, task, r, convo, outcome, checks, error) {
            self.notice = Some((e, true));
        }
    }

    /// A new job with a fresh id.
    fn job(&mut self, task: usize, target: usize, request: Request) -> Job {
        let id = self.next_id;
        self.next_id += 1;
        let hold = self.config.tasks[task].tools.iter().any(|t| t.handler.is_some());
        let target = &self.config.targets[target];
        Job { id, server: target.server.clone(), model: target.model.clone(), request, hold }
    }

    /// Queue `task.runs` fresh runs on one model, unless runs are pending there.
    fn enqueue_cell(&mut self, index: usize, target: usize) {
        if self.tasks[index].cells[target].pending() {
            return;
        }
        let task = &self.config.tasks[index];
        let (count, request) = (task.runs, task.request.clone());
        let mut runs = Vec::new();
        for _ in 0..count {
            let job = self.job(index, target, request.clone());
            runs.push(Run::Queued { id: job.id });
            self.jobs.push(job, false);
        }
        self.tasks[index].cells[target] = Cell { runs, selected_run: 0 };
        if self.table.selected() == Some(index) && self.target == target {
            self.scroll = None;
        }
    }

    /// Re-run a task on all of its models.
    fn enqueue(&mut self, index: usize) {
        for t in self.config.tasks[index].targets.clone() {
            self.enqueue_cell(index, t);
        }
    }

    /// Model by model, so a server that swaps models loads each only once.
    fn enqueue_all(&mut self) {
        self.enqueue_cells((0..self.config.targets.len()).flat_map(|t| (0..self.config.tasks.len()).map(move |i| (i, t))).collect());
    }

    /// Enqueue (task, target) pairs in model-major order, skipping pairs
    /// whose task doesn't run on that model.
    fn enqueue_cells(&mut self, mut cells: Vec<(usize, usize)>) {
        cells.sort_by_key(|&(i, t)| (t, i));
        for (i, t) in cells {
            if self.config.tasks[i].targets.contains(&t) {
                self.enqueue_cell(i, t);
            }
        }
    }

    /// Tell the worker to skip/abort these job ids.
    fn cancel_ids(&self, ids: impl Iterator<Item = u64>) {
        self.cancelled.lock().unwrap().extend(ids);
    }

    fn cancel(&mut self, index: usize) {
        for cell in &self.tasks[index].cells {
            self.cancel_ids(cell.run_ids());
        }
        for run in self.tasks[index].cells.iter_mut().flat_map(|c| c.runs.iter_mut()) {
            let (elapsed, convo) = match run {
                Run::Queued { .. } => (Duration::ZERO, None),
                Run::Running { started, convo, .. } => (started.elapsed(), Some(convo.clone())),
                _ => continue,
            };
            *run = Run::Failed { error: client::CANCELLED.into(), elapsed, convo };
        }
    }

    // ---- Config reload ----------------------------------------------------

    /// Reload once the config file's mtime has changed and then settled.
    fn poll_config(&mut self) {
        if self.watch.last_poll.elapsed() < WATCH_INTERVAL {
            return;
        }
        self.watch.last_poll = Instant::now();
        let mtime = mtime(&self.config_path);
        if mtime != self.watch.mtime {
            self.watch.mtime = mtime;
            self.watch.changed_at = Some(Instant::now());
        } else if self.watch.changed_at.is_some_and(|t| t.elapsed() >= WATCH_INTERVAL) {
            self.watch.changed_at = None;
            self.reload();
        }
    }

    /// Re-run the Lua config. Tasks are matched by name and models by
    /// (name, server, model): an unchanged task keeps its runs on unchanged
    /// models (even in-flight ones); everything else is re-run, and pending
    /// runs that no longer apply are cancelled. On error the old config stays.
    fn reload(&mut self) {
        let new = match config::load(&self.config_path) {
            Ok(c) => c,
            Err(e) => {
                let msg = e.to_string();
                self.notice = Some((format!("reload failed: {}", msg.lines().next().unwrap_or("")), true));
                return;
            }
        };
        let selected = self.table.selected().map(|i| self.config.tasks[i].name.clone());
        let selected_target = self.config.targets[self.target].name.clone();
        let old_targets = std::mem::take(&mut self.config.targets);

        let mut old: Vec<(String, TaskState)> =
            self.config.tasks.iter().map(|t| t.name.clone()).zip(self.tasks.drain(..)).collect();
        let (mut kept, mut changed, mut added) = (0, 0, 0);
        let mut rerun = Vec::new();
        for (i, task) in new.tasks.iter().enumerate() {
            let fingerprint = task.fingerprint();
            let mut previous = old.iter().position(|(name, _)| *name == task.name).map(|p| old.remove(p).1);
            match &previous {
                Some(state) if state.fingerprint == fingerprint => kept += 1,
                Some(_) => changed += 1,
                None => added += 1,
            }
            if previous.as_ref().is_some_and(|s| s.fingerprint != fingerprint) {
                for cell in &previous.take().expect("checked").cells {
                    self.cancel_ids(cell.run_ids());
                }
            }
            let mut state = TaskState::new(fingerprint, new.targets.len());
            for (t, target) in new.targets.iter().enumerate() {
                let carried = previous
                    .as_mut()
                    .and_then(|p| old_targets.iter().position(|o| o == target).map(|o| std::mem::take(&mut p.cells[o])))
                    .filter(|_| task.targets.contains(&t));
                match carried {
                    Some(cell) => state.cells[t] = cell,
                    None => rerun.push((i, t)),
                }
            }
            // Cells of models this task no longer runs on.
            for cell in previous.iter().flat_map(|p| &p.cells) {
                self.cancel_ids(cell.run_ids());
            }
            self.tasks.push(state);
        }
        for (_, state) in &old {
            for cell in &state.cells {
                self.cancel_ids(cell.run_ids());
            }
        }

        let models_changed = old_targets != new.targets;
        // The agent keeps its read/undo history unless its root moved.
        match (&new.agent, &mut self.workspace) {
            (None, _) => self.workspace = None,
            (Some(a), Some(w)) if a.root == w.root => w.bash = a.bash_policy(),
            (Some(a), _) => self.workspace = Some(Workspace::new(a.root.clone(), a.bash_policy())),
        }
        self.config = new;
        let index = selected.and_then(|name| self.config.tasks.iter().position(|t| t.name == name));
        self.table.select(index.or((!self.config.tasks.is_empty()).then_some(0)));
        self.target = self.config.targets.iter().position(|t| t.name == selected_target).unwrap_or(0);
        self.scroll = None;
        self.enqueue_cells(rerun);

        let mut msg = format!("reloaded: {changed} changed, {added} new, {} removed, {kept} kept", old.len());
        if models_changed {
            msg.push_str(" (models changed)");
        }
        self.notice = Some((msg, false));
    }

    // ---- Navigation -------------------------------------------------------

    fn select(&mut self, delta: isize) {
        let len = self.config.tasks.len();
        if len == 0 {
            return;
        }
        let current = self.table.selected().unwrap_or(0) as isize;
        let next = current.saturating_add(delta).clamp(0, len as isize - 1) as usize;
        if Some(next) != self.table.selected() {
            self.table.select(Some(next));
            self.scroll = None;
        }
    }

    fn select_target(&mut self, delta: isize) {
        let len = self.config.targets.len() as isize;
        self.target = (self.target as isize + delta).rem_euclid(len) as usize;
        self.scroll = None;
    }

    fn selected_cell(&self) -> Option<&Cell> {
        Some(&self.tasks[self.table.selected()?].cells[self.target])
    }

    fn select_run(&mut self, delta: isize) {
        let Some(i) = self.table.selected() else { return };
        let cell = &mut self.tasks[i].cells[self.target];
        if cell.runs.is_empty() {
            return;
        }
        let next = (cell.selected_run as isize + delta).clamp(0, cell.runs.len() as isize - 1) as usize;
        if next != cell.selected_run {
            cell.selected_run = next;
            self.scroll = None;
        }
    }

    fn scroll_by(&mut self, delta: i32) {
        let next = (self.shown_offset as i32 + delta).clamp(0, self.max_offset as i32) as u16;
        let running = self
            .selected_cell()
            .and_then(|c| c.runs.get(c.selected_run))
            .is_some_and(|r| matches!(r, Run::Running { .. }));
        // Scrolling back to the bottom of a live stream resumes following.
        self.scroll = if running && next >= self.max_offset { None } else { Some(next) };
    }

    // ---- Rendering --------------------------------------------------------

    fn draw(&mut self, frame: &mut Frame) {
        if self.view == View::Chat {
            let ctx = chat::Ctx {
                model: &self.config.targets[self.target].name,
                tools: self.config.chat.tools.len(),
                spinner: self.spinner(),
                show_reasoning: self.show_reasoning,
                busy: self.chat_busy(),
                mode: self.workspace.is_some().then(|| mode_label(self.mode)),
                status: self.chat_status(),
            };
            self.chat.draw(frame, frame.area(), &ctx);
            return;
        }
        let [header, body, footer] = Layout::vertical([
            Constraint::Length(4),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .areas(frame.area());
        let left = if self.config.targets.len() > 1 { 45 } else { 30 };
        let [tasks, detail] =
            Layout::horizontal([Constraint::Percentage(left), Constraint::Percentage(100 - left)]).areas(body);

        self.draw_header(frame, header);
        self.draw_tasks(frame, tasks);
        self.draw_detail(frame, detail);
        self.draw_footer(frame, footer);
    }

    /// (pass, fail, error, unchecked, pending) over all task × model cells.
    fn task_counts(&self) -> (usize, usize, usize, usize, usize) {
        let (mut pass, mut fail, mut error, mut unchecked, mut pending) = (0, 0, 0, 0, 0);
        for (task, state) in self.config.tasks.iter().zip(&self.tasks) {
            for &t in &task.targets {
                match state.cells[t].agg(task.min_pass) {
                    Agg::Idle => {}
                    Agg::Queued | Agg::Running => pending += 1,
                    Agg::Finished(TaskVerdict::Pass) => pass += 1,
                    Agg::Finished(TaskVerdict::Fail) => fail += 1,
                    Agg::Finished(TaskVerdict::Error) => error += 1,
                    Agg::Finished(TaskVerdict::Unchecked) => unchecked += 1,
                }
            }
        }
        (pass, fail, error, unchecked, pending)
    }

    /// Chat view's bottom line: model, background tasks, last notice.
    fn chat_status(&self) -> Line<'static> {
        let target = &self.config.targets[self.target];
        let mut spans = vec![
            format!(" {} ", target.name).black().on_cyan().bold(),
            format!(" {} ", target.server).dark_gray(),
        ];
        if !self.config.tasks.is_empty() {
            let (pass, fail, error, unchecked, pending) = self.task_counts();
            spans.push(" tasks ".dark_gray());
            spans.push(format!("{pass}✓").green());
            if fail > 0 {
                spans.push(format!(" {fail}✗").red());
            }
            if error > 0 {
                spans.push(format!(" {error}!").magenta());
            }
            if unchecked > 0 {
                spans.push(format!(" {unchecked}●").blue());
            }
            if pending > 0 {
                spans.push(format!(" {pending}…").yellow());
            }
            spans.push(" (ctrl+t)".dark_gray());
        }
        if let Some((msg, is_error)) = &self.notice {
            spans.push("  ".into());
            spans.push(if *is_error { msg.clone().red() } else { msg.clone().dark_gray() });
        }
        Line::from(spans)
    }

    fn draw_header(&self, frame: &mut Frame, area: Rect) {
        let (pass, fail, error, unchecked, pending) = self.task_counts();

        // Leave room for the reload notice after the path.
        let path = self.config_path.display().to_string();
        let room = (area.width as usize / 2).saturating_sub(10).max(20);
        let path = match path.char_indices().rev().nth(room) {
            Some((cut, _)) => format!("…{}", &path[cut..]),
            None => path,
        };
        let mut config = vec![Span::raw(" config ").dim(), Span::raw(path)];
        if let Some((msg, is_error)) = &self.notice {
            config.push(Span::raw("  "));
            config.push(Span::raw(msg.as_str()).style(if *is_error { Style::new().red() } else { Style::new().dim() }));
        }
        let mut line = match self.config.targets.as_slice() {
            [only] => vec![
                Span::raw(" server ").dim(),
                Span::raw(only.server.as_str()),
                Span::raw("  model ").dim(),
                Span::raw(only.model.as_str()).bold(),
            ],
            several => vec![Span::raw(" models ").dim(), Span::raw(several.len().to_string()).bold()],
        };
        line.extend([
            Span::raw("   "),
            Span::raw(format!("{pass} pass")).green(),
            Span::raw(" · "),
            Span::raw(format!("{fail} fail")).red(),
            Span::raw(" · "),
            Span::raw(format!("{error} error")).magenta(),
            Span::raw(" · "),
            Span::raw(format!("{unchecked} unchecked")).blue(),
            Span::raw(" · "),
            Span::raw(format!("{pending} pending")).yellow(),
        ]);
        let block = Block::bordered().title(" gauntlet ".bold());
        frame.render_widget(Paragraph::new(vec![Line::from(config), Line::from(line)]).block(block), area);
    }

    fn spinner(&self) -> char {
        SPINNER[self.tick / 2 % SPINNER.len()]
    }

    /// Task × model table: one status column per model.
    fn draw_tasks(&mut self, frame: &mut Frame, area: Rect) {
        let spinner = self.spinner();
        let several = self.config.targets.len() > 1;
        let rows: Vec<Row> = self
            .config
            .tasks
            .iter()
            .zip(&self.tasks)
            .map(|(task, state)| {
                let mut cells = vec![Line::raw(task.name.as_str())];
                for (t, cell) in state.cells.iter().enumerate() {
                    let line = if task.targets.contains(&t) { cell_line(task, cell, spinner) } else { Line::from("–".dark_gray()) };
                    cells.push(line);
                }
                Row::new(cells)
            })
            .collect();

        let mut widths = vec![Constraint::Fill(1)];
        widths.extend(self.config.targets.iter().map(|t| Constraint::Length(t.name.chars().count().clamp(9, 16) as u16)));
        let header = several.then(|| {
            let mut cells = vec![Line::from("task".dim())];
            for (t, target) in self.config.targets.iter().enumerate() {
                let name: String = target.name.chars().take(16).collect();
                cells.push(if t == self.target { Line::from(name.bold().underlined()) } else { Line::from(name.dim()) });
            }
            Row::new(cells)
        });
        let mut table = Table::new(rows, widths)
            .block(Block::bordered().title(format!(" tasks ({}) ", self.config.tasks.len())))
            .row_highlight_style(Style::new().bg(Color::DarkGray).add_modifier(Modifier::BOLD))
            .highlight_symbol("▶ ");
        if let Some(header) = header {
            table = table.header(header);
        }
        frame.render_stateful_widget(table, area, &mut self.table);
    }

    fn draw_detail(&mut self, frame: &mut Frame, area: Rect) {
        let Some(i) = self.table.selected() else {
            let hint = vec![
                Line::from("no tasks yet".bold()),
                Line::from(""),
                Line::from(format!("Add task(...) calls to {} and save;", self.config_path.display())),
                Line::from("they run as soon as the file reloads."),
                Line::from(""),
                Line::from("Examples of every option: tests/smoke.lua".dim()),
            ];
            let empty = Paragraph::new(hint).wrap(Wrap { trim: false }).block(Block::bordered());
            frame.render_widget(empty, area);
            return;
        };
        let spinner = self.spinner();
        let task = &self.config.tasks[i];
        let target = &self.config.targets[self.target];
        let state = &self.tasks[i].cells[self.target];
        let req = &task.request;

        let mut text = Text::default();
        if self.config.targets.len() > 1 {
            text.push_line(Line::from(vec!["model ".dim(), Span::raw(target.name.as_str()).bold(), format!("  {} @ {}", target.model, target.server).dim()]));
        }
        let mut meta = vec![
            "max_tokens ".dim(),
            Span::raw(req.max_tokens.to_string()),
            "  temperature ".dim(),
            Span::raw(req.temperature.to_string()),
            "  runs ".dim(),
            Span::raw(task.runs.to_string()),
        ];
        if task.runs > 1 || task.min_pass < 1.0 {
            meta.push("  min_pass ".dim());
            meta.push(Span::raw(format!("{:.0}%", task.min_pass * 100.0)));
        }
        meta.push("  checks ".dim());
        meta.push(Span::raw(task.expect.len().to_string()));
        text.push_line(Line::from(meta));
        if !task.tools.is_empty() {
            let names: Vec<String> = task
                .tools
                .iter()
                .map(|t| if t.handler.is_some() { t.name.clone() } else { format!("{}*", t.name) })
                .collect();
            let mut line = vec!["tools ".dim(), Span::raw(names.join(", ")), "  max_turns ".dim(), Span::raw(task.max_turns.to_string())];
            if task.tools.iter().any(|t| t.handler.is_none()) {
                line.push("  (* no handler: the run ends at the call)".dim());
            }
            text.push_line(Line::from(line));
        }
        // A plain prompt is shown as before; full `messages` by role.
        let users = req.messages.iter().filter(|m| m["role"] == "user").count();
        for m in &req.messages {
            let role = m["role"].as_str().unwrap_or("?");
            text.push_line("");
            text.push_line(heading(if role == "user" && users == 1 { "prompt" } else { role }));
            text.extend(Text::raw(m["content"].as_str().unwrap_or("")));
        }
        text.push_line("");

        if state.runs.len() > 1 {
            push_runs(&mut text, task, state, spinner);
            text.push_line("");
            text.push_line(heading(format!("run #{}", state.selected_run + 1)));
        }

        let run = state.runs.get(state.selected_run);
        match run {
            None if !task.targets.contains(&self.target) => text.push_line("not run on this model (see the task's `models`)".dim()),
            None => text.push_line("not run — press r".dim()),
            Some(Run::Queued { .. }) => text.push_line("queued…".yellow()),
            Some(Run::Running { started, first_token, content, reasoning, tool_text, convo, .. }) => {
                let mut line = vec![format!("running… {:.1}s", started.elapsed().as_secs_f32()).yellow()];
                match first_token {
                    Some(t) => line.push(format!("  ttft {:.2}s", t.as_secs_f32()).dim()),
                    None => line.push("  waiting for first token".dim()),
                }
                text.push_line(Line::from(line));
                push_turns(&mut text, self.show_reasoning, convo);
                if !convo.turns.is_empty() {
                    text.push_line("");
                    text.push_line(format!("── turn {} ──", convo.turns.len() + 1).dim());
                }
                push_body(&mut text, self.show_reasoning, reasoning, content);
                if !tool_text.is_empty() {
                    text.extend(Text::styled(tool_text.trim_start().to_string(), Style::new().yellow()));
                }
            }
            Some(Run::Failed { error, convo, .. }) => {
                text.push_line(heading("error"));
                text.extend(Text::styled(error.as_str(), Style::new().magenta()));
                if let Some(convo) = convo {
                    push_turns(&mut text, self.show_reasoning, convo);
                }
            }
            Some(Run::Done { outcome: o, checks, convo }) => {
                text.push_line(stats_line(o));
                if !checks.is_empty() {
                    let passed = checks.iter().filter(|c| c.ok).count();
                    text.push_line("");
                    text.push_line(heading(format!("checks {passed}/{}", checks.len())));
                    for c in checks {
                        let mut line = vec![if c.ok { "✓ ".green() } else { "✗ ".red() }, Span::raw(c.label.as_str())];
                        if let Some(d) = &c.detail {
                            line.push(" — ".dim());
                            line.push(Span::raw(d.as_str()).style(if c.ok { Style::new().dim() } else { Style::new().red() }));
                        }
                        text.push_line(Line::from(line));
                    }
                }
                push_turns(&mut text, self.show_reasoning, convo);
            }
        }

        let running = matches!(run, Some(Run::Running { .. }));
        let paragraph = Paragraph::new(text).wrap(Wrap { trim: false });
        let inner_height = area.height.saturating_sub(2);
        let lines = paragraph.line_count(area.width.saturating_sub(2));
        self.max_offset = u16::try_from(lines).unwrap_or(u16::MAX).saturating_sub(inner_height);
        let offset = match self.scroll {
            Some(s) => s.min(self.max_offset),
            None if running => self.max_offset,
            None => 0,
        };
        self.shown_offset = offset;

        let mut title = vec![format!(" {} ", task.name).bold()];
        if self.config.targets.len() > 1 {
            title.push(format!("· {} ", target.name).dim());
        }
        if self.max_offset > 0 {
            title.push(format!("{}/{} ", offset, self.max_offset).dim());
        }
        let detail = paragraph.scroll((offset, 0)).block(Block::bordered().title(Line::from(title)));
        frame.render_widget(detail, area);
    }

    fn draw_footer(&self, frame: &mut Frame, area: Rect) {
        let keys = [
            ("esc", "chat"),
            ("j/k", "task"),
            ("h/l", "run"),
            ("Tab", "model"),
            ("J/K", "scroll"),
            ("r", "run"),
            ("a", "all"),
            ("x", "cancel"),
            ("R", "reload"),
            ("t", "thinking"),
            ("q", "quit"),
        ];
        let spans: Vec<Span> = keys
            .iter()
            .flat_map(|(k, v)| [format!(" {k} ").black().on_cyan(), format!(" {v} ").into()])
            .collect();
        frame.render_widget(Line::from(spans), area);
    }
}

fn heading(s: impl Into<String>) -> Line<'static> {
    Line::from(Span::raw(s.into()).bold().cyan())
}

fn verdict_icon(v: TaskVerdict) -> (char, Style) {
    match v {
        TaskVerdict::Pass => ('✓', Style::new().green()),
        TaskVerdict::Fail => ('✗', Style::new().red()),
        TaskVerdict::Error => ('!', Style::new().magenta().bold()),
        TaskVerdict::Unchecked => ('●', Style::new().blue()),
    }
}

/// Multi-run summary: pass rate, timing spread and one row per run.
fn push_runs(text: &mut Text, task: &config::Task, state: &Cell, spinner: char) {
    let total = state.runs.len();
    let done = state.count(|_| true);
    let errors = state.count(Option::is_none);
    let mut line = vec![Span::raw("runs").bold().cyan(), Span::raw("  ")];
    if !task.expect.is_empty() {
        let passed = state.count(|v| *v == Some(Verdict::Pass));
        line.push(Span::raw(format!("{passed}/{total} passed")));
        line.push(format!(" · min_pass {:.0}%", task.min_pass * 100.0).dim());
    } else {
        line.push(Span::raw(format!("{done}/{total} done")));
    }
    if errors > 0 {
        line.push(Span::raw(format!(" · {errors} errors")).magenta());
    }
    if done == total {
        let verdicts: Vec<_> = state.runs.iter().filter_map(Run::verdict).collect();
        let verdict = check::task_verdict(&verdicts, task.min_pass);
        line.push(" → ".dim());
        line.push(Span::styled(format!("{verdict:?}").to_uppercase(), verdict_icon(verdict).1.bold()));
    }
    text.push_line(Line::from(line));

    let outcomes = state.runs.iter().filter_map(|r| match r {
        Run::Done { outcome, .. } => Some(outcome),
        _ => None,
    });
    let summary = stats::summarize(outcomes).line();
    if !summary.is_empty() {
        text.push_line(Line::from(vec![Span::raw(summary), "  (min/med/max)".dim()]));
    }

    for (r, run) in state.runs.iter().enumerate() {
        let marker = if r == state.selected_run { "▶" } else { " " };
        let mut row = vec![Span::raw(format!("{marker}#{:<3}", r + 1))];
        match run {
            Run::Queued { .. } => row.push("… queued".yellow()),
            Run::Running { started, .. } => {
                row.push(format!("{spinner} running {:.1}s", started.elapsed().as_secs_f32()).yellow())
            }
            Run::Failed { error, .. } => {
                let first = error.lines().next().unwrap_or("");
                row.push(format!("! {}", first.chars().take(70).collect::<String>()).magenta())
            }
            Run::Done { outcome: o, checks, .. } => {
                let (icon, style) = match check::verdict(checks) {
                    Verdict::Pass => ('✓', Style::new().green()),
                    Verdict::Fail => ('✗', Style::new().red()),
                    Verdict::Unchecked => ('●', Style::new().blue()),
                };
                row.push(Span::styled(icon.to_string(), style));
                row.push(Span::raw(format!(" {:>6.2}s", o.elapsed.as_secs_f32())));
                if let Some(tps) = o.tokens_per_sec {
                    row.push(format!("  {tps:>5.1} tok/s").dim());
                }
                if let Some(u) = &o.usage {
                    row.push(format!("  {:>5} tok", u.completion).dim());
                }
                if o.turns > 1 {
                    row.push(format!("  {} turns", o.turns).dim());
                }
                if o.finish != "stop" {
                    row.push(format!("  {}", o.finish).yellow());
                }
                let failed: Vec<&str> = checks.iter().filter(|c| !c.ok).map(|c| c.label.as_str()).collect();
                if !failed.is_empty() {
                    row.push(Span::raw(format!("  {}", failed.join(", "))).red());
                }
            }
        }
        text.push_line(Line::from(row));
    }
}

/// Reasoning (when shown) followed by the reply.
fn push_body(text: &mut Text, show_reasoning: bool, reasoning: &str, content: &str) {
    if !reasoning.is_empty() {
        text.push_line("");
        if show_reasoning {
            text.push_line(Line::from("thinking".bold().dark_gray()));
            text.extend(Text::styled(reasoning.trim().to_string(), Style::new().dark_gray()));
        } else {
            text.push_line(format!("thinking hidden ({} chars) — press t", reasoning.len()).dark_gray());
        }
    }
    if !content.is_empty() {
        text.push_line("");
        text.push_line(heading("reply"));
        text.extend(Text::raw(content.to_string()));
    }
}

fn stats_line(o: &Outcome) -> Line<'static> {
    let mut meta = vec![
        "finish ".dim(),
        Span::raw(o.finish.clone()).style(if o.finish == "stop" { Style::new() } else { Style::new().yellow() }),
        "  time ".dim(),
        Span::raw(format!("{:.2}s", o.elapsed.as_secs_f32())),
    ];
    if let Some(t) = o.ttft {
        meta.push("  ttft ".dim());
        meta.push(Span::raw(format!("{:.2}s", t.as_secs_f32())));
    }
    if let Some(tps) = o.tokens_per_sec {
        meta.push("  ".into());
        meta.push(Span::raw(format!("{tps:.1} tok/s")));
    }
    if let Some(u) = &o.usage {
        meta.push("  tokens ".dim());
        meta.push(Span::raw(format!("{}/{}/{}", u.prompt, u.completion, u.total)));
    }
    Line::from(meta)
}

/// Completed turns of a conversation: thinking, reply, tool calls and their
/// results. Turn separators only appear once there is more than one turn.
fn push_turns(text: &mut Text, show_reasoning: bool, convo: &Conversation) {
    let multi = convo.turns.len() > 1;
    for (k, turn) in convo.turns.iter().enumerate() {
        if multi {
            text.push_line("");
            text.push_line(format!("── turn {} ──", k + 1).dim());
        }
        push_body(text, show_reasoning, &turn.outcome.reasoning, &turn.outcome.content);
        if !turn.outcome.tool_calls.is_empty() {
            text.push_line("");
        }
        for (call, result) in turn.outcome.tool_calls.iter().zip(&turn.results) {
            text.extend(Text::styled(format!("→ {}({})", call.name, call.arguments), Style::new().yellow()));
            let result = result.as_deref().map_or("← (no handler)".to_string(), |r| format!("← {r}"));
            text.extend(Text::styled(result, Style::new().dark_gray()));
        }
    }
    if let Some(why) = convo.stopped {
        text.push_line(format!("stopped: {why}").yellow());
    }
}

/// Status of one task on one model, for the task table: icon, pass count
/// (several runs) or time (single run).
fn cell_line(task: &config::Task, cell: &Cell, spinner: char) -> Line<'static> {
    let (icon, style) = match cell.agg(task.min_pass) {
        Agg::Idle => ('·', Style::new().dark_gray()),
        Agg::Queued => ('…', Style::new().yellow()),
        Agg::Running => (spinner, Style::new().yellow()),
        Agg::Finished(v) => verdict_icon(v),
    };
    let mut spans = vec![Span::styled(icon.to_string(), style)];
    let total = cell.runs.len();
    let done = cell.count(|_| true);
    let passed = cell.count(|v| *v == Some(Verdict::Pass));
    if total > 1 && done < total {
        spans.push(Span::raw(format!(" {done}/{total}")).dim());
    } else if total > 1 && !task.expect.is_empty() {
        let color = match passed {
            p if p == total => Color::Green,
            0 => Color::Red,
            _ => Color::Yellow,
        };
        spans.push(Span::styled(format!(" {passed}/{total}"), Style::new().fg(color)));
    }
    let time = match cell.runs.as_slice() {
        [Run::Running { started, .. }] => Some(started.elapsed()),
        [Run::Done { outcome, .. }] => Some(outcome.elapsed),
        [Run::Failed { elapsed, .. }] => Some(*elapsed),
        _ => None,
    };
    if let Some(t) = time {
        spans.push(Span::raw(format!(" {:.1}s", t.as_secs_f32())).dim());
    }
    Line::from(spans)
}

/// The agent mode, for the input box's bottom-left corner.
fn mode_label(mode: Mode) -> Line<'static> {
    match mode {
        Mode::Manual => Line::from(vec![" manual ".bold(), "· asks before edits & commands (shift+tab) ".dark_gray()]),
        Mode::Auto => Line::from(vec![" ⏵⏵ auto ".yellow().bold(), "· edits & commands run without asking (shift+tab) ".dark_gray()]),
        Mode::Plan => Line::from(vec![" ⏸ plan ".cyan().bold(), "· read-only, drafts a plan (shift+tab) ".dark_gray()]),
    }
}
