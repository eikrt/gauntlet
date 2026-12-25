use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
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
use agents::BackgroundAgent;

mod agents;
mod ask;
mod dashboard;
mod form;
mod profile;
mod picker;
mod review;
mod sandbox;
mod settings;

use settings::terminal_extras;

use dashboard::{Ledger, Source};
use profile::Routing;
use crate::check::{self, CheckResult, TaskVerdict, Verdict};
use crate::client::{self, Delta, Outcome, ToolCall};
use crate::config::{self, Config, Request};
use crate::convo::{self, Conversation};
use crate::results::Recorder;
use crate::sandbox::BashPolicy;
use crate::memory;
use crate::modules;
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
    /// API key and request overrides for hosted APIs.
    access: client::Access,
    request: Request,
    /// A benchmark task's turn: tasks run one at a time among themselves, so
    /// their timings stay comparable.
    task: bool,
    /// The task has tool handlers, so this turn may be followed by another:
    /// its slot stays taken until the app calls `release` (after queueing the
    /// follow-up at the front), so the run's turns stay together.
    hold: bool,
    /// Which conversation this belongs to ("chat", "agent:<name>", …): it
    /// goes back to the server slot it used last, whose prompt cache still
    /// holds the conversation so far.
    affinity: String,
    /// The llama.cpp slot (`id_slot`) the queue picked; `None` without pinning.
    slot: Option<usize>,
}

/// Jobs in priority order (follow-up turns and chat requests go to the
/// front). Several workers take jobs as long as the job's server has a free
/// slot (`limits`, from the server's slot count) and, for tasks, no other
/// task is running. With slot pinning, each job also gets a free server
/// slot, its conversation's previous one when that's free.
#[derive(Default)]
struct JobQueue {
    state: Mutex<QueueState>,
    ready: Condvar,
}

#[derive(Default)]
struct QueueState {
    jobs: VecDeque<Job>,
    /// Requests in flight (or held) per server.
    running: HashMap<String, usize>,
    /// Parallel requests allowed per server; 1 until known.
    limits: HashMap<String, usize>,
    /// A task job is in flight or held.
    task_busy: bool,
    /// Finished `hold` jobs still occupying their slot: id → (server, task, slot).
    held: HashMap<u64, (String, bool, Option<usize>)>,
    /// Pinning: which server slots are in use (one flag per slot); servers
    /// without an entry aren't pinned.
    slots: HashMap<String, Vec<bool>>,
    /// Pinning: the slot each (server, affinity) used last.
    homes: HashMap<(String, String), usize>,
}

impl QueueState {
    /// Take the first job that may run now, marking its slot taken.
    fn take(&mut self) -> Option<Job> {
        let i = self.jobs.iter().position(|job| {
            let running = self.running.get(&job.server).copied().unwrap_or(0);
            let limit = self.limits.get(&job.server).copied().unwrap_or(1);
            running < limit && !(job.task && self.task_busy)
        })?;
        let mut job = self.jobs.remove(i)?;
        *self.running.entry(job.server.clone()).or_default() += 1;
        self.task_busy |= job.task;
        if let Some(busy) = self.slots.get_mut(&job.server) {
            let key = (job.server.clone(), job.affinity.clone());
            let home = self.homes.get(&key).copied().filter(|&s| s < busy.len() && !busy[s]);
            // Home slot if free, else any free one (which becomes home);
            // none free (a limit above the slot count): let the server pick.
            if let Some(slot) = home.or_else(|| busy.iter().position(|b| !b)) {
                busy[slot] = true;
                self.homes.insert(key, slot);
                job.slot = Some(slot);
            }
        }
        Some(job)
    }

    fn free(&mut self, server: &str, task: bool, slot: Option<usize>) {
        if let Some(n) = self.running.get_mut(server) {
            *n = n.saturating_sub(1);
        }
        if task {
            self.task_busy = false;
        }
        if let (Some(slot), Some(busy)) = (slot, self.slots.get_mut(server)) {
            if let Some(b) = busy.get_mut(slot) {
                *b = false;
            }
        }
    }
}

impl JobQueue {
    fn push(&self, job: Job, front: bool) {
        let mut state = self.state.lock().unwrap();
        if front {
            state.jobs.push_front(job);
        } else {
            state.jobs.push_back(job);
        }
        self.ready.notify_all();
    }

    /// The first job that may run now (blocks until there is one).
    fn pop(&self) -> Job {
        let mut state = self.state.lock().unwrap();
        loop {
            if let Some(job) = state.take() {
                return job;
            }
            state = self.ready.wait(state).unwrap();
        }
    }

    /// A worker is done with `job` (called before its result is reported,
    /// so a `release` for it always finds it).
    fn done(&self, job: &Job, reported: bool) {
        let mut state = self.state.lock().unwrap();
        if job.hold && reported {
            state.held.insert(job.id, (job.server.clone(), job.task, job.slot));
        } else {
            state.free(&job.server, job.task, job.slot);
            self.ready.notify_all();
        }
    }

    /// The app has handled a finished `hold` job; free its slot.
    fn release(&self, id: u64) {
        let mut state = self.state.lock().unwrap();
        if let Some((server, task, slot)) = state.held.remove(&id) {
            state.free(&server, task, slot);
            self.ready.notify_all();
        }
    }

    /// Parallel requests for `server`, and its slot count when requests
    /// should be pinned to slots (`None`: no pinning).
    fn set_limit(&self, server: &str, limit: usize, pin_slots: Option<usize>) {
        let mut state = self.state.lock().unwrap();
        state.limits.insert(server.to_string(), limit.max(1));
        match pin_slots {
            // Keep the in-use flags if the count didn't change (a reload).
            Some(n) if state.slots.get(server).is_some_and(|b| b.len() == n) => {}
            Some(n) => {
                state.slots.insert(server.to_string(), vec![false; n]);
            }
            None => {
                state.slots.remove(server);
            }
        }
        self.ready.notify_all();
    }

    /// (requests in flight, limit) for a server.
    fn load(&self, server: &str) -> (usize, usize) {
        let state = self.state.lock().unwrap();
        (state.running.get(server).copied().unwrap_or(0), state.limits.get(server).copied().unwrap_or(1))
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
    /// A server's context window (`None`: it didn't say).
    ServerProps(String, client::ServerProps),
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
    /// `ask_user`: the dialog is open.
    Ask(ask::AskDialog),
}

/// A summarization of older messages (`/compact`, or automatic when the
/// context fills).
struct Compaction {
    id: u64,
    /// `chat.messages[..cut]` are being summarized.
    cut: usize,
    /// Its transcript entry.
    entry: usize,
    then: AfterCompact,
}

/// What to do once a compaction is done.
enum AfterCompact {
    /// `/compact`: nothing more.
    Nothing,
    /// Auto, before sending this prompt.
    Prompt(String),
    /// Auto, in the middle of an agent run: send its next turn.
    Continue,
}

/// A module pointed the agent at another root (`app.set_root`), e.g. a
/// `/wtree` worktree, with extra bash-writable paths.
#[derive(Clone)]
struct RootOverride {
    root: PathBuf,
    writable: Vec<PathBuf>,
    /// `/dir host:/path`: the root is on this ssh host.
    remote: Option<crate::remote::Remote>,
    /// The user's `/dir` (not a module's): the memory file is this directory's.
    chosen: bool,
}

impl RootOverride {
    fn policy(&self, agent: &agent::AgentSettings) -> BashPolicy {
        match &self.remote {
            Some(remote) => BashPolicy::Remote(remote.clone()),
            None => agent.bash_policy_in(&self.root, &self.writable),
        }
    }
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
    /// Background agents (ctrl+t from the chat when there are any).
    Team,
    /// Token usage per conversation and model (`/usage`).
    Usage,
}

struct App {
    view: View,
    /// The board a module shows in the Team view (`gauntlet.board`), and
    /// how much of the Team view it takes (b cycles).
    board: Option<Vec<modules::BoardColumn>>,
    board_size: agents::BoardSize,
    /// A module's progress bar (`gauntlet.progress`) under the Team view's agent list.
    progress: Option<modules::Progress>,
    /// Pending changes in the review overlay (`/diff`), for the status line.
    pending: usize,
    last_pending_check: Instant,
    /// A module's form popup (`app.form`), when open (it takes every key).
    form: Option<form::Form>,
    /// The model picker popup, when open (it takes every key).
    picker: Option<picker::ModelPicker>,
    /// Token usage since launch, for the dashboard.
    usage: Ledger,
    usage_scroll: u16,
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
    /// `/reasoning` for this run (`Some(None)`: the server's default);
    /// `None` follows `gauntlet.chat.reasoning`.
    reasoning: Option<Option<String>>,
    /// Modules' timers (`app.every`) and when they're due next.
    timers: Vec<(Instant, modules::TimerSpec)>,
    /// Modules' running commands (`app.bash`), by id.
    module_bash: HashMap<u64, (BashHandle, modules::BashSpec)>,
    /// The last `gauntlet.prompts.adapt` failure, shown once.
    adapt_error: Option<String>,
    /// Approval keys allowed for the rest of the session (`a`).
    always: HashSet<String>,
    /// A module's `app.set_root` (the agent works there instead).
    root_override: Option<RootOverride>,
    /// A module's `app.badge`, shown in the chat's status line.
    badge: Option<String>,
    /// Background agents (`app.spawn`, e.g. `/team`), shown in the Team view.
    agents: Vec<BackgroundAgent>,
    agent_sel: usize,
    /// A summarization in progress (`/compact` or automatic).
    compaction: Option<Compaction>,
    /// A request failed for lack of context and was compacted and retried;
    /// cleared by the next successful reply, so a second failure isn't retried.
    compact_retry: bool,
    /// The router choosing the system prompt for a waiting prompt (`gauntlet.prompts`).
    routing: Option<Routing>,
    /// Tool calls of the current chat turn.
    batch: Option<ToolBatch>,
    /// For agent bash threads to report output.
    report_tx: Sender<Report>,
    recorder: Recorder,
    /// Context window per server URL, as reported by the server (fetched in
    /// the background; a missing key means not asked yet).
    context_sizes: HashMap<String, Option<u64>>,
    /// Slot count per server URL (`/props` `total_slots`), for parallel requests.
    server_slots: HashMap<String, Option<usize>>,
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
    /// A file to open in `gauntlet.editor` (`/config`); the event loop
    /// suspends the TUI for it.
    edit: Option<PathBuf>,
    /// An ssh login to do with the TUI suspended (`/dir host:/path`): (host, the argument).
    login: Option<(String, String)>,
    /// The terminal reports shift+enter (keyboard enhancement is on).
    enhanced: bool,
}

struct Watch {
    mtime: Option<SystemTime>,
    /// The session config's (`/config`).
    session_mtime: Option<SystemTime>,
    changed_at: Option<Instant>,
    last_poll: Instant,
}

pub fn run(config_path: PathBuf, config: Config, resume: bool) -> Result<(), Box<dyn std::error::Error>> {
    let cancelled = Arc::new(Mutex::new(HashSet::new()));
    let jobs = Arc::new(JobQueue::default());
    let (report_tx, reports) = mpsc::channel();
    spawn_workers(jobs.clone(), cancelled.clone(), report_tx.clone());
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
        welcome += &format!("\nagent in {} · read, write, edit, bash, ask_user · shift+tab: manual → auto → plan · /undo reverts the last change", agent.root.display());
        welcome += &format!("\n{}", agent.bash_policy().describe());
        if sessions.as_deref().is_some_and(|d| session::sandbox_config(d).exists()) {
            welcome += " (this directory's /init-sandbox settings applied)";
        }
    }
    let waiting: Vec<String> = config.modules.iter().filter(|m| !m.approved).filter_map(|m| m.file.file_name().map(|n| n.to_string_lossy().into_owned())).collect();
    if !waiting.is_empty() {
        welcome += &format!("\nmodules waiting for your approval: {} (run their command, or /modules)", waiting.join(", "));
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
    if let Some(dir) = &sessions {
        chat.set_history(session::load_history(dir));
    }
    let mut app = App {
        view: View::Chat,
        picker: None,
        form: None,
        pending: 0,
        last_pending_check: Instant::now(),
        board: None,
        board_size: agents::BoardSize::Compact,
        progress: None,
        usage: Ledger::default(),
        usage_scroll: 0,
        chat,
        cwd: cwd.clone(),
        context_sizes: HashMap::new(),
        server_slots: HashMap::new(),
        sessions: sessions.clone(),
        session: sessions.as_deref().map(Session::new),
        saved_revision: 0,
        workspace: config.agent.as_ref().map(|a| Workspace::new(a.root.clone(), a.bash_policy())),
        mode: config.agent.as_ref().map_or(Mode::Manual, |a| a.mode),
        reasoning: None,
        adapt_error: None,
        timers: Vec::new(),
        module_bash: HashMap::new(),
        always: HashSet::new(),
        batch: None,
        compaction: None,
        compact_retry: false,
        routing: None,
        root_override: None,
        badge: None,
        agents: Vec::new(),
        agent_sel: 0,
        report_tx,
        tasks: config.tasks.iter().map(|t| TaskState::new(t.fingerprint(), config.targets.len())).collect(),
        table: TableState::default().with_selected((!config.tasks.is_empty()).then_some(0)),
        target: 0,
        watch: Watch { mtime: mtime(&config_path), session_mtime: None, changed_at: None, last_poll: Instant::now() },
        edit: None,
        login: None,
        enhanced: false,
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
    app.fetch_context_sizes();
    for server in app.config.targets.iter().map(|t| t.server.clone()).collect::<Vec<_>>() {
        app.apply_parallel(&server);
    }
    if resume {
        app.resume(None);
    }

    let terminal = ratatui::init();
    // Bracketed paste keeps pasted newlines from submitting; the keyboard
    // enhancement lets terminals that support it report shift+enter.
    app.enhanced = terminal::supports_keyboard_enhancement().unwrap_or(false);
    terminal_extras(true, app.enhanced);
    let result = app.event_loop(terminal);
    for (handle, _) in app.module_bash.values() {
        handle.kill();
    }
    terminal_extras(false, app.enhanced);
    ratatui::restore();
    crate::remote::logout();
    result
}

fn mtime(path: &std::path::Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Workers taking jobs from the queue. The queue decides how many run at
/// once (per server: its slot count), so there are simply enough threads.
const WORKERS: usize = 16;

fn spawn_workers(queue: Arc<JobQueue>, cancelled: Arc<Mutex<HashSet<u64>>>, report_tx: Sender<Report>) {
    for _ in 0..WORKERS {
        let (queue, cancelled, report_tx) = (queue.clone(), cancelled.clone(), report_tx.clone());
        let is_cancelled = move |id: u64| cancelled.lock().unwrap().contains(&id);
        thread::spawn(move || loop {
            let job = queue.pop();
            if is_cancelled(job.id) {
                queue.done(&job, false);
                continue;
            }
            if report_tx.send(Report::Started(job.id)).is_err() {
                break;
            }
            let result = client::complete(&job.server, &job.model, &job.access, &job.request, job.slot, |kind, text| {
                !is_cancelled(job.id) && report_tx.send(Report::Delta(job.id, kind, text.to_string())).is_ok()
            });
            queue.done(&job, true);
            if report_tx.send(Report::Finished(job.id, result)).is_err() {
                break;
            }
        });
    }
}

impl App {
    fn event_loop(&mut self, mut terminal: DefaultTerminal) -> Result<(), Box<dyn std::error::Error>> {
        loop {
            while let Ok(report) = self.reports.try_recv() {
                self.apply(report);
            }
            self.poll_config();
            self.run_timers();
            // Actions from module code that ran outside a command (tool
            // handlers, timers, callbacks).
            for action in modules::take_actions() {
                self.apply_action(action);
            }
            self.autosave();
            self.sync_overlay();
            if self.last_pending_check.elapsed() >= WATCH_INTERVAL {
                self.last_pending_check = Instant::now();
                self.refresh_pending();
            }
            terminal.draw(|frame| self.draw(frame))?;
            self.tick = self.tick.wrapping_add(1);

            if !event::poll(Duration::from_millis(50))? {
                continue;
            }
            let key = match event::read()? {
                Event::Paste(text) if self.form.is_some() => {
                    self.form_paste(&text);
                    continue;
                }
                Event::Paste(text) if self.view == View::Chat && self.asking() => {
                    if let Some(dialog) = self.ask_dialog() {
                        dialog.paste(&text);
                    }
                    continue;
                }
                Event::Paste(text) if self.view == View::Chat => {
                    self.chat.paste(&text);
                    continue;
                }
                Event::Key(key) if key.kind == KeyEventKind::Press => key,
                _ => continue,
            };
            let quit = match self.view {
                _ if self.form.is_some() => self.form_key(key),
                _ if self.picker.is_some() => self.picker_key(key),
                View::Chat if self.asking() => self.ask_key(key),
                View::Chat => self.chat_key(key),
                View::Tasks => self.tasks_key(key),
                View::Team => self.team_key(key),
                View::Usage => self.dashboard_key(key),
            };
            if quit {
                return Ok(());
            }
            if let Some(path) = self.edit.take() {
                self.run_editor(&mut terminal, &path)?;
            }
            if let Some((host, arg)) = self.login.take() {
                self.run_login(&mut terminal, &host, &arg)?;
            }
        }
    }

    /// Keys in the tasks view. Returns true to quit.
    fn tasks_key(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('q') => return true,
            // ctrl+c quits only from the chat (with an empty prompt).
            KeyCode::Esc | KeyCode::Char('i') => self.view = View::Chat,
            KeyCode::Char('c') if ctrl => self.view = View::Chat,
            KeyCode::Char('t') if ctrl => self.next_view(),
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
            KeyCode::Char('R') => {
                let _ = self.reload();
            }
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
            chat::Action::Tasks => self.next_view(),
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
                // Kept per directory, so ↑ finds it in later sessions too.
                if let Some(dir) = &self.sessions {
                    if let Err(e) = session::append_history(dir, &text) {
                        self.notice = Some((e, true));
                    }
                }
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
        match self.chat.compact_cut(false).filter(|_| self.context_nearly_full(text.len())) {
            Some(cut) => self.start_compaction(cut, "", AfterCompact::Prompt(text)),
            None => self.send_prompt(text),
        }
        false
    }

    /// Send a prompt whose system prompt is chosen (`chat.profile`).
    fn send_chosen(&mut self, text: String) {
        let extras = self.extras();
        let max_tokens = self.max_tokens(self.target);
        let request = self.chat.begin(text, &self.config.targets[self.target].name, &self.config.chat, max_tokens, extras);
        self.send_chat(request);
    }

    /// `/chat <text>`: the text alone, with no system prompt (agent
    /// instructions, memory, automatic prompt) and no tools. The earlier
    /// history is still sent, so the conversation carries on.
    fn send_raw(&mut self, text: String) {
        self.chat.profile = None;
        let max_tokens = self.max_tokens(self.target);
        let extras = chat::Extras { system: None, tools: None };
        let request = self.chat.begin(text, &self.config.targets[self.target].name, &self.config.chat, max_tokens, extras);
        self.send_chat(request);
    }

    /// System prompt and tools for the next chat request. The system prompt
    /// is the agent's instructions (a plain chat gets just the date/OS
    /// line), the project memory file (read fresh each time, so edits apply
    /// right away), then the user's system
    /// prompt. Tools: the agent's (filtered by mode) plus the configured Lua
    /// tools, which plan mode leaves out since their side effects are unknown.
    /// Whether the chat's model writes files as code blocks (`Traits::write_blocks`).
    fn write_blocks(&self) -> bool {
        self.config.targets[self.target].traits.write_blocks
    }

    fn extras(&mut self) -> chat::Extras {
        let settings = &self.config.chat;
        let mut parts = Vec::new();
        match &self.workspace {
            Some(workspace) => parts.push(agent::system_prompt(self.mode, &workspace.root, &workspace.bash, true, self.write_blocks())),
            // A plain chat still gets the date and OS.
            None => parts.push(agent::environment()),
        }
        if let Some(memory) = memory::load(&self.memory_dir()) {
            parts.push(memory.prompt(self.workspace.is_some()));
            // The model has the whole file now; let it edit without a read.
            if let (false, Some(workspace)) = (memory.truncated, &mut self.workspace) {
                workspace.mark_read(&memory.path);
            }
        }
        parts.extend(profile::user_system(&self.chat, settings));
        parts.extend(self.chat_adaptation());
        let settings = &self.config.chat;
        let system = (!parts.is_empty()).then(|| parts.join("\n\n"));
        if self.workspace.is_none() {
            return chat::Extras { system, tools: settings.tool_schemas.clone() };
        }
        let mut tools = agent::schemas(self.mode, self.write_blocks());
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
    fn send_chat(&mut self, mut request: Request) {
        let target = &self.config.targets[self.target];
        request.extra = self.chat_reasoning().and_then(|level| target.traits.reasoning_fields(level));
        let id = self.next_id;
        self.next_id += 1;
        let job = Job { id, server: target.server.clone(), model: target.model.clone(), access: target.access.clone(), request, task: false, hold: false, affinity: "chat".into(), slot: None };
        self.chat.pending = Some(id);
        self.track(id, Source::Chat, self.target);
        self.jobs.push(job, true);
    }

    /// The chat's reasoning level: `/reasoning`, else `gauntlet.chat.reasoning`.
    fn chat_reasoning(&self) -> Option<&str> {
        self.reasoning.as_ref().unwrap_or(&self.config.chat.reasoning).as_deref()
    }

    /// Put the chat on a model: its prompt is chosen again for it, and a
    /// reasoning level it lacks is pointed out.
    fn set_target(&mut self, target: usize) {
        if target == self.target {
            return;
        }
        self.target = target;
        self.model_changed();
        let t = &self.config.targets[target];
        if let Some(why) = self.chat_reasoning().and_then(|level| t.traits.unsupported(&t.name, level)) {
            self.chat.info(format!("{why}; using its default"));
        }
    }

    /// A chat reply or its tool calls are in progress.
    fn chat_busy(&self) -> bool {
        self.chat.pending.is_some() || self.batch.is_some() || self.compaction.is_some() || self.routing.is_some()
    }

    /// A chat turn ended: work through its tool calls (`advance_batch`).
    fn finish_chat(&mut self, result: Result<Outcome, String>) {
        match &result {
            Ok(_) => self.compact_retry = false,
            Err(e) if chat::context_exceeded(e) => return self.context_full(e.clone()),
            Err(_) => {}
        }
        let mut result = result;
        if let (Ok(outcome), Some(workspace)) = (&mut result, &mut self.workspace) {
            workspace.adopt_block(outcome);
        }
        let calls = self.chat.finish(result);
        if calls.is_empty() {
            return;
        }
        let max_turns = self.config.chat.max_turns;
        if self.chat.turns >= max_turns {
            // The history stays valid, so "continue" picks up from here.
            let results: Vec<String> = calls
                .iter()
                .map(|_| format!("(not run: the {max_turns}-request limit for this prompt was reached; the user may say continue)"))
                .collect();
            for call in &calls {
                let entry = ToolEntry::new(format!("{} {}", call.name, call.arguments), ToolStatus::Skipped("not run: request limit reached".into()));
                self.chat.push_tool(entry);
            }
            self.chat.tool_results(&calls, &results);
            self.chat.info(format!(
                "Paused after {max_turns} requests for this prompt (gauntlet.chat.max_turns). \
                 Type \"continue\" to keep going, or raise the limit in the config."
            ));
            return;
        }
        self.batch = Some(ToolBatch { calls, results: Vec::new(), entry: 0, state: BatchState::Idle, stop: false });
        self.advance_batch();
    }

    /// The server refused a request as too long for its context (the
    /// estimate in `context_nearly_full` fell short): compact, then retry,
    /// once. Mid-run the tool work so far is kept and the run continues
    /// from the summary; a fresh prompt is rolled back and sent again (or put
    /// back into the input box when there's nothing to compact).
    fn context_full(&mut self, error: String) {
        let retry = !std::mem::replace(&mut self.compact_retry, true);
        let give_up = if retry { "there's too little history to compact" } else { "it still doesn't fit after compacting" };
        if self.chat.turns > 1 {
            // Unlike `finish`, keep the tool turns: "continue" can pick up.
            self.chat.failed(error);
            match self.chat.compact_cut(true).filter(|_| retry) {
                Some(cut) => {
                    self.chat.info("the request didn't fit the model's context; compacting, then continuing");
                    self.start_compaction(cut, "", AfterCompact::Continue);
                }
                None => self.chat.info(format!("the request didn't fit the model's context and {give_up}; try /compact, or /clear")),
            }
            return;
        }
        let prompt = self.chat.current_prompt().map(str::to_string);
        self.chat.finish(Err(error));
        match (prompt, self.chat.compact_cut(false).filter(|_| retry)) {
            (Some(prompt), Some(cut)) => {
                self.chat.info("the prompt didn't fit the model's context; compacting, then sending it again");
                self.start_compaction(cut, "", AfterCompact::Prompt(prompt));
            }
            (prompt, _) => {
                if let Some(prompt) = prompt.filter(|_| self.chat.input.text().is_empty()) {
                    self.chat.input.set(prompt);
                }
                self.chat.info(format!("the prompt didn't fit the model's context and {give_up}; try /compact, or /clear"));
            }
        }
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
                if let Some(note) = self.workspace.as_ref().and_then(|w| w.awaiting_note()) {
                    self.chat.note(note);
                }
                match self.chat.repeat_check(&batch.calls, &batch.results) {
                    chat::Repeat::No => {}
                    chat::Repeat::Nudge(note) => self.chat.note(note),
                    chat::Repeat::Stop(n) => {
                        self.chat.info(format!("Stopped: the model made the same tool call {n} times in a row with the same result. Type \"continue\" to let it go on, or tell it what to do."));
                        return;
                    }
                }
                if !batch.stop {
                    self.continue_turn();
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
            let reply = self.write_blocks().then(|| self.chat.last_reply());
            let calls = &self.batch.as_ref().expect("checked").calls;
            let prepared = self.workspace.as_mut().and_then(|w| w.prepare_call(calls, n, reply, mode));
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
                Some(Prepared::Ask(questions)) => {
                    // A question, not a permission: asked in every mode.
                    let index = self.chat.push_tool(ToolEntry::new(ask::AskDialog::title(&questions), ToolStatus::Asking));
                    let batch = self.batch.as_mut().expect("checked");
                    batch.entry = index;
                    batch.state = BatchState::Ask(ask::AskDialog::new(questions));
                    return;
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
                Prepared::Done { .. } | Prepared::Ask(_) => unreachable!("handled above"),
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
            Prepared::Done { .. } | Prepared::Ask(_) => {}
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
            BatchState::Ask(_) => Some(ToolStatus::Skipped("stopped by the user".into())),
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
        self.repick_profile();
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
                self.set_session(self.sessions.as_deref().map(Session::new));
                self.chat.info(format!("new conversation with {}", self.config.targets[self.target].name));
            }
            "tasks" => self.view = View::Tasks,
            "usage" => self.view = View::Usage,
            "config" => self.open_config(),
            "init-sandbox" => self.init_sandbox(arg),
            "diff" | "apply" | "discard" => self.review_command(name, arg),
            "reload" => match self.reload() {
                Ok(()) => self.chat.info("config reloaded"),
                Err(e) => self.chat.info(format!("reload failed, the old config stays:\n{e}")),
            },
            "modules" => {
                let lines: Vec<String> = self
                    .config
                    .modules
                    .iter()
                    .map(|m| {
                        let name = m.file.file_name().map_or(String::new(), |n| n.to_string_lossy().into_owned());
                        let needs = if m.needs.is_empty() { "nothing".to_string() } else { m.needs.join(", ") };
                        let state = if m.approved { "runs" } else { "waiting for approval (run its command)" };
                        format!("  {name:<16} needs {needs:<24} {state}")
                    })
                    .collect();
                let text = if lines.is_empty() { "no modules".to_string() } else { format!("modules (restricted Lua; `--! needs:` asks for more):\n{}", lines.join("\n")) };
                self.chat.info(text);
            }
            "model" | "models" if arg.is_empty() => self.open_model_picker(None),
            "model" | "models" => match self.config.targets.iter().position(|t| t.name == arg || t.model == arg) {
                Some(t) => {
                    self.chat.info(format!("model → {}", self.config.targets[t].name));
                    self.set_target(t);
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
            "prompt" | "prompts" => self.prompt_command(arg),
            "dir" | "cd" => self.dir_command(arg, true),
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
                    self.repick_profile();
                    self.chat.info(format!("mode → {arg}"));
                }
                Some(_) => self.chat.info("no agent (gauntlet.agent isn't set)"),
                None => self.chat.info("modes: manual, auto, plan"),
            },
            "reasoning" if arg.is_empty() => {
                let level = self.chat_reasoning().unwrap_or("default (the server's)");
                let from = if self.reasoning.is_some() { "/reasoning" } else { "gauntlet.chat.reasoning" };
                let t = &self.config.targets[self.target];
                let note = self.chat_reasoning().and_then(|l| t.traits.unsupported(&t.name, l)).map(|why| format!("\n{why}; using its default")).unwrap_or_default();
                self.chat.info(format!("reasoning: {level} (from {from}; /reasoning off|low|high|default|config){note}"));
            }
            "reasoning" if arg == "config" => {
                self.reasoning = None;
                self.model_changed();
                self.chat.info(format!("reasoning → {} (gauntlet.chat.reasoning)", self.chat_reasoning().unwrap_or("default")));
            }
            "reasoning" => match client::reasoning_level(arg) {
                Ok(level) => {
                    let t = &self.config.targets[self.target];
                    if let Some(why) = level.as_ref().and_then(|l| t.traits.unsupported(&t.name, l)) {
                        self.chat.info(format!("{why}; nothing changed"));
                        return false;
                    }
                    self.reasoning = Some(level);
                    self.model_changed();
                    self.chat.info(format!("reasoning → {arg} (from the next request)"));
                }
                Err(e) => self.chat.info(e),
            },
            "chat" if arg.is_empty() => self.chat.info("usage: /chat <text> — sends just the text: no system prompt, memory or tools"),
            "chat" => self.send_raw(arg.to_string()),
            "remember" if arg.is_empty() => self.chat.info("usage: /remember <note> — appends it to the project memory file"),
            "remember" => match memory::remember(&self.memory_dir(), arg) {
                Ok(path) => self.chat.info(format!("remembered in {} (used from the next message on)", path.display())),
                Err(e) => self.chat.info(format!("can't remember: {e}")),
            },
            "memory" => match memory::load(&self.memory_dir()) {
                Some(m) => {
                    let lines = m.text.lines().count();
                    let cut = if m.truncated { " (cut to 32 KB in the prompt)" } else { "" };
                    self.chat.info(format!("{} · {lines} lines{cut}, sent with every message:\n{}", m.path.display(), m.text));
                }
                None => self.chat.info(format!(
                    "no project memory yet ({} in {}); /remember <note> creates GAUNTLET.md",
                    memory::FILES.join(" or "),
                    self.memory_dir().display()
                )),
            },
            "compact" => {
                if self.chat_busy() {
                    self.chat.info("busy — esc first, then /compact");
                } else {
                    match self.chat.compact_cut(false) {
                        Some(cut) => self.start_compaction(cut, arg, AfterCompact::Nothing),
                        None => self.chat.info("nothing to compact yet: the conversation is still short"),
                    }
                }
            }
            "resume" | "sessions" => {
                if self.chat_busy() {
                    self.chat.info("busy — esc first, then /resume");
                } else {
                    self.resume(Some(arg));
                }
            }
            "tools" => {
                let mut list: Vec<String> = Vec::new();
                if self.workspace.is_some() {
                    list.push(format!("  {}  (agent built-ins)", agent::TOOLS.join(", ")));
                }
                for t in &self.config.chat.tools {
                    let note = if t.handler.is_some() { "" } else { "  (no handler: the reply stops at the call)" };
                    list.push(format!("  {}{note}", t.name));
                }
                if list.is_empty() {
                    self.chat.info("no chat tools — add them to gauntlet.chat.tools (same format as task tools)");
                } else {
                    let max_turns = self.config.chat.max_turns;
                    self.chat.info(format!("tools (up to {max_turns} requests per prompt, gauntlet.chat.max_turns):\n{}", list.join("\n")));
                }
            }
            "help" | "?" => {
                let mut commands: Vec<String> = chat::COMMANDS.iter().map(|(c, d)| format!("  {c:<16} {d}")).collect();
                for c in &self.config.commands {
                    commands.push(format!("  {:<16} {}  (module)", c.usage, c.description));
                }
                self.chat.info(format!(
                    "commands:\n{}\nkeys: enter send · alt+enter / shift+enter / ctrl+j newline · ↑↓ history · esc stop\n      tab model · shift+tab agent mode · y/a/n answer approvals · ctrl+o thinking · ctrl+t views (team, tasks, usage) · ctrl+u clear line · ctrl+w delete word · ctrl+c clear prompt, then quit",
                    commands.join("\n")
                ));
            }
            // Commands from modules/*.lua (and the config).
            _ => return self.module_command(name, arg),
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
                self.set_session(Some(loaded.session));
            }
        }
    }

    /// Send the next turn of an agent run, compacting first if the context
    /// is nearly full (long runs on big projects fill it mid-task).
    fn continue_turn(&mut self) {
        if let Some(cut) = self.chat.compact_cut(true).filter(|_| self.context_nearly_full(0)) {
            return self.start_compaction(cut, "", AfterCompact::Continue);
        }
        self.send_next_turn();
    }

    fn send_next_turn(&mut self) {
        let extras = self.extras();
        let max_tokens = self.max_tokens(self.target);
        let request = self.chat.next(&self.config.targets[self.target].name, &self.config.chat, max_tokens, extras);
        self.send_chat(request);
    }

    /// The next request (`Chat::projected_tokens`: the last measured usage
    /// plus what was added since, e.g. tool results, plus `extra` characters
    /// of a new prompt) would fill at least `gauntlet.chat.auto_compact` of the
    /// server's context window (which must be known).
    fn context_nearly_full(&self, extra: usize) -> bool {
        let Some(fraction) = self.config.chat.auto_compact else { return false };
        let Some(size) = self.context_size(self.target) else { return false };
        self.chat.projected_tokens(extra) as f64 >= fraction * size as f64
    }

    /// Ask the model to summarize `chat.messages[..cut]`; `then` says what
    /// happens once the summary is in.
    fn start_compaction(&mut self, cut: usize, focus: &str, then: AfterCompact) {
        let target = &self.config.targets[self.target];
        // Roughly half the window at ~4 characters per token, leaving room
        // for the summary; generous when the window size is unknown.
        let max_chars = self.context_size(self.target).map_or(200_000, |n| n as usize * 2);
        let request = self.chat.compaction_request(cut, self.max_tokens(self.target), focus, max_chars);
        let title = match then {
            AfterCompact::Nothing => format!("compact {cut} earlier messages"),
            _ => format!("context nearly full: compacting {cut} earlier messages"),
        };
        let entry = self.chat.push_tool(ToolEntry::new(title, ToolStatus::Running(Instant::now())));
        let id = self.next_id;
        self.next_id += 1;
        let job = Job { id, server: target.server.clone(), model: target.model.clone(), access: target.access.clone(), request, task: false, hold: false, affinity: "compact".into(), slot: None };
        self.jobs.push(job, true);
        self.track(id, Source::Compaction, self.target);
        self.compaction = Some(Compaction { id, cut, entry, then });
    }

    fn finish_compaction(&mut self, result: Result<Outcome, String>) {
        let Some(c) = self.compaction.take() else { return };
        let summary = match result {
            Ok(o) if !o.content.trim().is_empty() => Ok(o.content),
            Ok(_) => Err("the model returned an empty summary".to_string()),
            Err(e) => Err(e),
        };
        let (status, output) = match summary {
            Ok(summary) => {
                self.chat.apply_compaction(c.cut, &summary);
                (ToolStatus::Done, summary)
            }
            // The conversation is left as it was.
            Err(e) => (ToolStatus::Failed, format!("compaction failed: {e}")),
        };
        if let Some(entry) = self.chat.tool_mut(c.entry) {
            entry.status = status;
            entry.output = output;
        }
        match c.then {
            AfterCompact::Nothing => {}
            AfterCompact::Prompt(text) => self.send_prompt(text),
            AfterCompact::Continue => self.send_next_turn(),
        }
    }

    /// Esc while summarizing: keep the conversation as it was; a prompt that
    /// was waiting goes back into the input box.
    fn cancel_compaction(&mut self) {
        let Some(c) = self.compaction.take() else { return };
        self.cancel_ids(std::iter::once(c.id));
        if let Some(entry) = self.chat.tool_mut(c.entry) {
            entry.status = ToolStatus::Skipped("compaction cancelled".into());
        }
        if let AfterCompact::Prompt(text) = c.then {
            self.chat.input.set(text);
        }
    }

    /// Run a module's slash command and apply what it asked for.
    fn module_command(&mut self, name: &str, arg: &str) -> bool {
        let Some(command) = self.config.commands.iter().find(|c| c.name == name).cloned() else {
            self.chat.info(format!("unknown command /{name} — /help lists them"));
            return false;
        };
        let ctx = self.module_context();
        match command.run(&self.config.lua, arg, &ctx) {
            Err(e) => self.chat.info(e),
            Ok(actions) => {
                for action in actions {
                    self.apply_action(action);
                }
            }
        }
        false
    }

    /// The app as module code sees it now.
    fn module_context(&self) -> modules::Context {
        modules::Context {
            cwd: self.cwd.clone(),
            root: self.workspace.as_ref().map(|w| w.root.clone()),
            busy: self.chat_busy(),
            model: self.config.targets[self.target].name.clone(),
            mode: format!("{:?}", self.mode).to_lowercase(),
            data_dir: self.sessions.clone(),
            agents: self.agent_infos(),
            models: self.config.targets.iter().map(|t| t.name.clone()).collect(),
        }
    }

    fn apply_action(&mut self, action: modules::Action) {
        match action {
            modules::Action::Info(text) => self.chat.info(text),
            modules::Action::Badge(badge) => self.badge = badge,
            modules::Action::Board(board) => self.board = board,
            modules::Action::Progress(progress) => self.progress = progress,
            modules::Action::Form(spec) => self.open_form(*spec),
            modules::Action::ApproveModule(file, hash, needs) => match crate::permissions::approve(&file, &hash, &needs) {
                Err(e) => self.chat.info(format!("couldn't save the approval: {e}")),
                Ok(()) => match self.reload() {
                    Ok(()) => self.chat.info(format!("approved {} ({}); run its command again", file.display(), needs.join(", "))),
                    Err(e) => self.chat.info(format!("approved, but the config didn't reload: {e}")),
                },
            },
            modules::Action::Clear => {
                self.stop_chat();
                self.chat.clear();
                self.saved_revision = self.chat.revision;
                self.set_session(self.sessions.as_deref().map(Session::new));
            }
            modules::Action::Send(prompt) => {
                if self.chat_busy() {
                    self.chat.info("busy — the module's prompt wasn't sent");
                } else {
                    self.send_prompt(prompt);
                }
            }
            modules::Action::Spawn(spec) => self.spawn_agent(*spec),
            modules::Action::Bash(spec) => self.start_module_bash(*spec),
            modules::Action::SaveAgent(name, path) => {
                let Some(agent) = self.agents.iter().find(|a| a.name == name) else {
                    return self.chat.info(format!("no agent called {name} to save"));
                };
                let json = serde_json::to_string_pretty(&agent.chat.messages).unwrap_or_default();
                if let Err(e) = std::fs::write(&path, json) {
                    self.chat.info(format!("can't save {name}'s conversation to {}: {e}", path.display()));
                }
            }
            modules::Action::Every(timer) => self.timers.push((Instant::now(), *timer)),
            modules::Action::Wake(name, text) => self.wake_agent(&name, text),
            modules::Action::Stop(name) => self.stop_agents(name.as_deref()),
            modules::Action::Resume(name) => self.resume_agents(name.as_deref()),
            modules::Action::Dismiss => self.dismiss_agents(),
            modules::Action::Model(agent, model) => self.set_agent_model(agent.as_deref(), model),
            modules::Action::Root(root, writable) => {
                let Some(agent) = &self.config.agent else {
                    return self.chat.info("a module tried to move the agent, but there's no agent (gauntlet.agent)");
                };
                match root.map(|r| r.canonicalize().map_err(|e| format!("{}: {e}", r.display()))).transpose() {
                    Err(e) => self.chat.info(format!("can't move the agent: {e}")),
                    Ok(None) => {
                        self.root_override = None;
                        self.workspace = Some(Workspace::new(agent.root.clone(), agent.bash_policy()));
                    }
                    Ok(Some(root)) => {
                        self.workspace = Some(Workspace::new(root.clone(), agent.bash_policy_in(&root, &writable)));
                        self.root_override = Some(RootOverride { root, writable, remote: None, chosen: false });
                    }
                }
            }
        }
    }

    /// `/dir host:/path` found that ssh has to ask for a password (or a
    /// passphrase, a code, a host key): hand it the terminal for that, then
    /// try the move again over the connection it leaves open.
    fn run_login(&mut self, terminal: &mut DefaultTerminal, host: &str, arg: &str) -> Result<(), Box<dyn std::error::Error>> {
        terminal_extras(false, self.enhanced);
        ratatui::restore();
        println!("gauntlet: logging in to {host} (ssh asks here; ctrl+c gives up)");
        let result = crate::remote::login(host);
        *terminal = ratatui::init();
        terminal_extras(true, self.enhanced);
        terminal.clear()?;
        match result {
            Ok(()) => self.dir_command(arg, false),
            Err(e) => self.chat.info(format!("can't work in {arg}: {e}")),
        }
        Ok(())
    }

    /// `/dir`: show the agent's working directory, move it to another local
    /// directory or to one on an ssh host (`[user@]host:/path`), or (`-`) go
    /// back to where gauntlet was launched.
    fn dir_command(&mut self, arg: &str, login: bool) {
        let Some(agent) = self.config.agent.clone() else {
            return self.chat.info("no agent (gauntlet.agent isn't set), so there's no working directory to change");
        };
        if arg.is_empty() {
            let here = match &self.workspace {
                Some(w) => w.remote().map_or_else(|| w.root.display().to_string(), |r| r.label()),
                None => self.cwd.display().to_string(),
            };
            return self.chat.info(format!(
                "working directory: {here}\n/dir <path> moves the agent · /dir [user@]host:/path works on an ssh host · /dir - goes back to {}",
                self.cwd.display()
            ));
        }
        if self.chat_busy() {
            return self.chat.info("busy — esc first, then /dir");
        }
        let moved = if arg == "-" {
            None
        } else if let Some((host, path)) = crate::remote::parse(arg) {
            use crate::remote::ConnectError;
            match crate::remote::Remote::connect(&host, &path) {
                Ok(remote) => Some(RootOverride { root: remote.root.clone(), writable: Vec::new(), remote: Some(remote), chosen: true }),
                // ssh has to ask for something (a password, say): the event loop
                // lets it, with the TUI out of the way, and comes back here.
                Err(ConnectError::Login(_)) if login => {
                    self.login = Some((host, arg.to_string()));
                    return;
                }
                Err(ConnectError::Login(e) | ConnectError::Other(e)) => return self.chat.info(format!("can't work in {arg}: {e}")),
            }
        } else {
            // Relative paths start at the current local directory.
            let base = match &self.root_override {
                Some(o) if o.remote.is_none() => o.root.clone(),
                _ => self.cwd.clone(),
            };
            let home = std::env::var_os("HOME").map(PathBuf::from);
            let path = match (arg, arg.strip_prefix("~/"), home) {
                ("~", _, Some(home)) => home,
                (_, Some(rest), Some(home)) => home.join(rest),
                _ => base.join(arg),
            };
            match path.canonicalize() {
                Ok(root) if root.is_dir() => (root != self.cwd).then(|| RootOverride { root, writable: Vec::new(), remote: None, chosen: true }),
                Ok(root) => return self.chat.info(format!("{} isn't a directory", root.display())),
                Err(e) => return self.chat.info(format!("can't work in {}: {e}", path.display())),
            }
        };
        let (root, bash) = match &moved {
            Some(o) => (o.root.clone(), o.policy(&agent)),
            None => (agent.root.clone(), agent.bash_policy()),
        };
        let note = bash.describe();
        let workspace = Workspace::new(root, bash);
        let here = workspace.remote().map_or_else(|| workspace.root.display().to_string(), |r| r.label());
        self.workspace = Some(workspace);
        self.root_override = moved;
        // Approvals given for one place don't carry over to another.
        self.always.clear();
        self.badge = None;
        self.chat.info(format!("working directory → {here}\n{note}\n(the conversation, its saved session and running background agents stay as they are; /undo history is cleared)"));
    }

    /// Where the project memory file is read from: a module's root override
    /// (e.g. a worktree) when it has one, else the launch directory.
    fn memory_dir(&self) -> PathBuf {
        match &self.root_override {
            // A remote root has no local memory file.
            Some(o) if o.remote.is_some() => self.cwd.clone(),
            Some(o) if o.chosen || memory::find(&o.root).is_some() => o.root.clone(),
            _ => self.cwd.clone(),
        }
    }

    /// Esc in the chat: abort the reply being generated.
    fn stop_chat(&mut self) {
        if self.compaction.is_some() {
            self.cancel_compaction();
        } else if self.routing.is_some() {
            self.cancel_routing();
        } else if self.batch.is_some() {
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
        if let Report::Finished(id, result) = &report {
            self.usage.finished(*id, result);
        }
        let Some(report) = self.module_report(report) else { return };
        // Background agents' requests and commands first.
        let Some(report) = self.agent_report(report) else { return };
        if let Some(id) = self.compaction.as_ref().map(|c| c.id) {
            match report {
                Report::Started(r) | Report::Delta(r, ..) if r == id => return,
                Report::Finished(r, result) if r == id => {
                    self.finish_compaction(result);
                    return;
                }
                _ => {}
            }
        }
        if let Some(id) = self.routing.as_ref().map(|r| r.id) {
            match report {
                Report::Started(r) | Report::Delta(r, ..) if r == id => return,
                Report::Finished(r, result) if r == id => {
                    self.finish_routing(result);
                    return;
                }
                _ => {}
            }
        }
        if let Report::ServerProps(server, props) = report {
            self.context_sizes.insert(server.clone(), props.n_ctx);
            self.server_slots.insert(server.clone(), props.slots);
            self.apply_parallel(&server);
            return;
        }
        if matches!(report, Report::ToolOutput(..) | Report::ToolDone(..)) {
            return self.apply_tool_report(report);
        }
        if self.chat.pending.is_some() {
            match report {
                Report::Started(id) if Some(id) == self.chat.pending => return self.chat.started(),
                Report::Delta(id, kind, text) if Some(id) == self.chat.pending => return self.chat.delta(kind, &text),
                Report::Finished(id, result) if Some(id) == self.chat.pending => {
                    self.finish_chat(result);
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
                // A finished `hold` task turn kept its slot until now (its
                // follow-up, if any, is already at the front of the queue).
                self.jobs.release(id);
            }
            Report::ToolOutput(..) | Report::ToolDone(..) | Report::ServerProps(..) => {}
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
        self.track(id, Source::Task(self.config.tasks[task].name.clone()), target);
        let t = &self.config.targets[target];
        Job { id, server: t.server.clone(), model: t.model.clone(), access: t.access.clone(), request, task: true, hold, affinity: "task".into(), slot: None }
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

    /// Whether the agent (its file tools, or bash under its sandbox) could
    /// have written `path`.
    fn agent_can_write(&self, path: &std::path::Path) -> bool {
        let Some(w) = &self.workspace else { return false };
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        path.starts_with(&w.root)
            || match &w.bash {
                crate::sandbox::BashPolicy::Landlock { writable, .. } => writable.iter().any(|d| path.starts_with(d)),
                crate::sandbox::BashPolicy::Podman(c) => path.starts_with(&c.spec.root) || c.spec.mounts.iter().any(|d| path.starts_with(d)),
                crate::sandbox::BashPolicy::Vm(v) => path.starts_with(&v.spec.root),
                crate::sandbox::BashPolicy::Remote(_) => false,
                crate::sandbox::BashPolicy::Unconfined => true,
                crate::sandbox::BashPolicy::Unavailable(_) => false,
            }
    }

    /// Reload once the config file's mtime has changed and then settled.
    fn poll_config(&mut self) {
        if self.watch.last_poll.elapsed() < WATCH_INTERVAL {
            return;
        }
        self.watch.last_poll = Instant::now();
        // The session config too, when it's edited outside /config.
        let session = self.session_config().as_deref().and_then(mtime);
        if session != self.watch.session_mtime {
            self.watch.session_mtime = session;
            self.watch.changed_at = Some(Instant::now());
        }
        let mtime = mtime(&self.config_path);
        if mtime != self.watch.mtime {
            self.watch.mtime = mtime;
            self.watch.changed_at = Some(Instant::now());
        } else if self.watch.changed_at.is_some_and(|t| t.elapsed() >= WATCH_INTERVAL) {
            self.watch.changed_at = None;
            // The config runs unsandboxed: if the agent could have written it,
            // don't run the change behind your back.
            let modules = self.config_path.parent().map(|d| d.join("modules"));
            if self.agent_can_write(&self.config_path) || modules.as_deref().is_some_and(|m| self.agent_can_write(m)) {
                let msg = format!(
                    "{} changed. The agent can write there, so it isn't reloaded automatically: check the change, then /reload.",
                    self.config_path.display()
                );
                self.notice = Some((msg.clone(), true));
                self.chat.info(msg);
            } else {
                let _ = self.reload();
            }
        }
    }

    /// Re-run the Lua config. Tasks are matched by name and models by
    /// (name, server, model): an unchanged task keeps its runs on unchanged
    /// models (even in-flight ones); everything else is re-run, and pending
    /// runs that no longer apply are cancelled. On error the old config stays.
    fn reload(&mut self) -> Result<(), String> {
        let session = self.session_config();
        self.watch.session_mtime = session.as_deref().and_then(mtime);
        let sandbox = self.sandbox_config();
        let overrides: Vec<&Path> = sandbox.iter().chain(session.iter()).map(PathBuf::as_path).collect();
        let new = match config::load_with(&self.config_path, &overrides) {
            Ok(c) => c,
            Err(e) => {
                let msg = e.to_string();
                self.notice = Some((format!("reload failed: {}", msg.lines().next().unwrap_or("")), true));
                return Err(msg);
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
                    .and_then(|p| old_targets.iter().position(|o| o.same_for_tasks(target)).map(|o| std::mem::take(&mut p.cells[o])))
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
        // The agent keeps its read/undo history unless its root moved; under a
        // module's root override (e.g. a worktree) it stays there with the
        // reloaded settings.
        match (&new.agent, &mut self.workspace, &self.root_override) {
            (None, _, _) => {
                self.workspace = None;
                self.root_override = None;
            }
            (Some(a), Some(w), Some(o)) => w.bash = o.policy(a),
            (Some(a), Some(w), None) if a.root == w.root => w.bash = a.bash_policy(),
            (Some(a), _, _) => self.workspace = Some(Workspace::new(a.root.clone(), a.bash_policy())),
        }
        self.config = new;
        // New servers in the reloaded config get their context size asked.
        self.fetch_context_sizes();
        // `gauntlet.parallel` may have changed.
        for server in self.config.targets.iter().map(|t| t.server.clone()).collect::<Vec<_>>() {
            self.apply_parallel(&server);
        }
        let index = selected.and_then(|name| self.config.tasks.iter().position(|t| t.name == name));
        self.table.select(index.or((!self.config.tasks.is_empty()).then_some(0)));
        self.target = self.config.targets.iter().position(|t| t.name == selected_target).unwrap_or(0);
        self.adapt_error = None;
        // The model's tier or reasoning levels may have changed, or the rules.
        self.model_changed();
        self.scroll = None;
        self.enqueue_cells(rerun);

        let mut msg = format!("reloaded: {changed} changed, {added} new, {} removed, {kept} kept", old.len());
        if models_changed {
            msg.push_str(" (models changed)");
        }
        self.notice = Some((msg, false));
        Ok(())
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
        self.set_target((self.target as isize + delta).rem_euclid(len) as usize);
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
        self.draw_view(frame);
        self.draw_ask(frame);
        self.draw_picker(frame);
        self.draw_form(frame);
    }

    fn draw_view(&mut self, frame: &mut Frame) {
        if self.view == View::Team {
            return self.draw_team(frame);
        }
        if self.view == View::Usage {
            return self.draw_dashboard(frame);
        }
        if self.view == View::Chat {
            let ctx = chat::Ctx {
                model: &self.config.targets[self.target].name,
                tools: self.config.chat.tools.len(),
                spinner: self.spinner(),
                show_reasoning: self.show_reasoning,
                busy: self.chat_busy(),
                mode: self.workspace.is_some().then(|| mode_label(self.mode)),
                status: self.chat_status(),
                commands: self.config.commands.iter().map(|c| (c.usage.clone(), c.description.clone())).collect(),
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

    /// A target's context window: its `context` setting, else what its
    /// server reported.
    fn context_size(&self, target: usize) -> Option<u64> {
        let target = &self.config.targets[target];
        target.context.or_else(|| self.context_sizes.get(&target.server).copied().flatten())
    }

    /// The `max_tokens` of a chat or agent request on `target`: `gauntlet.chat.max_tokens`,
    /// else on a local server its context size, since a thinking model's reasoning
    /// counts against the limit and llama.cpp stops anyway once the context is full;
    /// else `config::DEFAULT_MAX_TOKENS`.
    pub(crate) fn max_tokens(&self, target: usize) -> u32 {
        if let Some(n) = self.config.chat.max_tokens {
            return n;
        }
        let t = &self.config.targets[target];
        let local = if client::has_props(&t.server, &t.access) { self.context_size(target) } else { None };
        local.map_or(config::DEFAULT_MAX_TOKENS, |n| n.clamp(1, u32::MAX as u64) as u32)
    }

    /// Ask each server we haven't asked yet for its context window, on
    /// background threads (a slow or missing server never blocks the UI).
    /// Hosted APIs have no `/props`; their targets set `context` instead.
    fn fetch_context_sizes(&mut self) {
        for target in &self.config.targets {
            if self.context_sizes.contains_key(&target.server) || !client::has_props(&target.server, &target.access) {
                continue;
            }
            // Mark as asked so a reload doesn't ask again while this runs.
            self.context_sizes.insert(target.server.clone(), None);
            let (server, tx) = (target.server.clone(), self.report_tx.clone());
            thread::spawn(move || {
                let props = client::server_props(&server);
                let _ = tx.send(Report::ServerProps(server, props));
            });
        }
    }

    /// Parallel requests for `server`: a target's `parallel` for it, else
    /// `gauntlet.parallel`, else the server's slot count (1 until known).
    /// Requests are pinned to slots (`id_slot`) once the server has
    /// reported how many it has, unless `gauntlet.slot_pinning = false`.
    fn apply_parallel(&self, server: &str) {
        let slots = self.server_slots.get(server).copied().flatten();
        let pin = slots.filter(|_| self.config.slot_pinning);
        let own = self.config.targets.iter().filter(|t| t.server == server).find_map(|t| t.parallel);
        self.jobs.set_limit(server, own.or(self.config.parallel).or(slots).unwrap_or(1), pin);
    }

    /// `ctx 12.3k/131k 9%` for the chat's status line, colored by how full.
    fn context_gauge(&self) -> Vec<Span<'static>> {
        let size = self.context_size(self.target);
        let used = self.chat.context_tokens;
        let text = match (used, size) {
            (None, None) => return Vec::new(),
            (Some(u), None) => format!(" ctx {}", short_count(u)),
            (None, Some(s)) => format!(" ctx –/{}", short_count(s)),
            (Some(u), Some(s)) => format!(" ctx {}/{} {}%", short_count(u), short_count(s), u * 100 / s.max(1)),
        };
        let percent = match (used, size) {
            (Some(u), Some(s)) => u * 100 / s.max(1),
            _ => 0,
        };
        let style = match percent {
            p if p >= 85 => Style::new().red().bold(),
            p if p >= 60 => Style::new().yellow(),
            _ => Style::new().dark_gray(),
        };
        let mut spans = vec![Span::styled(text, style)];
        if percent >= 85 {
            spans.push(" (nearly full: /compact summarizes, /clear starts fresh)".red());
        }
        spans
    }

    /// Chat view's bottom line: model, background tasks, last notice.
    fn chat_status(&self) -> Line<'static> {
        let target = &self.config.targets[self.target];
        let mut spans = vec![
            format!(" {} ", target.name).black().on_cyan().bold(),
            format!(
                " {} ",
                match &self.root_override {
                    Some(RootOverride { remote: Some(r), root, .. }) => format!("{}:{}", r.host, short_dir(root)),
                    Some(o) => short_dir(&o.root),
                    None => short_dir(&self.cwd),
                }
            )
            .blue(),
            format!(" {} ", target.server).dark_gray(),
        ];
        if self.pending > 0 {
            spans.push(format!(" Δ{} pending (/diff) ", self.pending).black().on_yellow());
        }
        if !self.agents.is_empty() {
            let working = self.agents.iter().filter(|a| a.status() == "working").count();
            let idle = self.agents.iter().filter(|a| a.status() == "idle").count();
            spans.push(" team ".dark_gray());
            if working > 0 {
                spans.push(format!("{working}⚙ ").yellow());
            }
            spans.push(format!("{idle}●").green());
            spans.push(" (ctrl+t)".dark_gray());
        }
        if let Some(badge) = &self.badge {
            spans.push(format!(" {badge} ").black().on_yellow());
        }
        if let Some(profile) = self.profile_badge() {
            spans.push(format!(" {profile}").magenta());
        }
        if let Some(level) = self.chat_reasoning() {
            spans.push(format!(" ∴{}", target.traits.level_label(level)).dark_gray());
        }
        // Requests in flight on this server, when it runs several at once.
        let (running, limit) = self.jobs.load(&target.server);
        if limit > 1 {
            let style = if running > 0 { Style::new().yellow() } else { Style::new().dark_gray() };
            spans.push(Span::styled(format!(" {running}/{limit} slots"), style));
        }
        spans.extend(self.context_gauge());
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
            ("ctrl+t", "usage"),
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

/// 950 → "950", 12345 → "12.3k", 131072 → "131k".
fn short_count(n: u64) -> String {
    match n {
        0..=999 => n.to_string(),
        1_000..=99_999 => format!("{:.1}k", n as f64 / 1000.0),
        _ => format!("{}k", n / 1000),
    }
}

#[cfg(test)]
mod tests {
    use super::*;


    fn job(id: u64, server: &str, task: bool, hold: bool) -> Job {
        affine(id, server, task, hold, "chat")
    }

    fn affine(id: u64, server: &str, task: bool, hold: bool, affinity: &str) -> Job {
        let request = Request { messages: Vec::new(), tools: None, max_tokens: 1, temperature: 0.0, extra: None };
        Job { id, server: server.into(), model: "m".into(), access: Default::default(), request, task, hold, affinity: affinity.into(), slot: None }
    }

    fn ids(state: &mut QueueState) -> Vec<u64> {
        std::iter::from_fn(|| state.take()).map(|j| j.id).collect()
    }

    #[test]
    fn queue_runs_up_to_the_slot_limit_in_order() {
        let q = JobQueue::default();
        for id in 1..=5 {
            q.push(job(id, "a", false, false), false);
        }
        q.push(job(9, "a", false, false), true); // chat request: front
        q.set_limit("a", 4, None);
        let mut state = q.state.lock().unwrap();
        assert_eq!(ids(&mut state), [9, 1, 2, 3], "four at once, priority first");
        state.free("a", false, None);
        assert_eq!(ids(&mut state), [4]);
    }

    #[test]
    fn tasks_run_one_at_a_time_beside_agents() {
        let q = JobQueue::default();
        q.set_limit("a", 4, None);
        q.push(job(1, "a", true, false), false);
        q.push(job(2, "a", true, false), false);
        q.push(job(3, "a", false, false), false);
        let mut state = q.state.lock().unwrap();
        assert_eq!(ids(&mut state), [1, 3], "the second task waits; the agent job doesn't");
        state.free("a", true, None);
        assert_eq!(ids(&mut state), [2]);
    }

    #[test]
    fn held_jobs_keep_their_slot_until_released() {
        let q = JobQueue::default();
        q.push(job(1, "a", true, true), false);
        q.push(job(2, "a", true, false), false);
        let first = q.pop();
        q.done(&first, true);
        assert!(q.state.lock().unwrap().take().is_none(), "slot held for the follow-up");
        q.release(1);
        assert_eq!(q.pop().id, 2);
        // A cancelled (unreported) hold job frees its slot right away.
        let q = JobQueue::default();
        q.push(job(3, "a", true, true), false);
        q.push(job(4, "a", true, false), false);
        let j = q.pop();
        q.done(&j, false);
        assert_eq!(q.pop().id, 4);
    }

    #[test]
    fn conversations_return_to_their_slot() {
        let q = JobQueue::default();
        q.set_limit("a", 4, Some(4));
        let run = |id, who: &str| {
            q.push(affine(id, "a", false, false, who), false);
            q.pop()
        };
        // Three conversations at once get three different slots.
        let (x, y, z) = (run(1, "agent:x"), run(2, "agent:y"), run(3, "chat"));
        let slots = [x.slot.unwrap(), y.slot.unwrap(), z.slot.unwrap()];
        assert!(slots[0] != slots[1] && slots[1] != slots[2] && slots[0] != slots[2], "{slots:?}");
        for j in [&x, &y, &z] {
            q.done(j, true);
        }
        // Their next turns come back to the same slots, in any order.
        assert_eq!(run(4, "chat").slot, z.slot);
        assert_eq!(run(5, "agent:x").slot, x.slot);
        // Home busy (agent:x is running): agent:x's second request takes another free slot.
        let other = run(6, "agent:x");
        assert!(other.slot.is_some() && other.slot != x.slot);
    }

    #[test]
    fn no_pinning_without_a_slot_count() {
        let q = JobQueue::default();
        q.set_limit("a", 4, None);
        q.push(job(1, "a", false, false), false);
        assert_eq!(q.pop().slot, None);
    }
    #[test]
    fn short_counts() {
        assert_eq!(short_count(950), "950");
        assert_eq!(short_count(12_345), "12.3k");
        assert_eq!(short_count(131_072), "131k");
    }
}

/// A directory for the status line: `~` for $HOME, and only the last three
/// components of a deep path.
fn short_dir(dir: &Path) -> String {
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from);
    let (prefix, rest) = match home.as_deref().and_then(|h| dir.strip_prefix(h).ok()) {
        Some(rest) => ("~", rest),
        None => ("", dir.strip_prefix("/").unwrap_or(dir)),
    };
    let parts: Vec<_> = rest.iter().map(|p| p.to_string_lossy()).collect();
    match parts.len() {
        0 if prefix.is_empty() => "/".into(),
        0 => prefix.into(),
        n if n > 3 => format!("…/{}", parts[n - 3..].join("/")),
        _ => format!("{prefix}/{}", parts.join("/")),
    }
}
