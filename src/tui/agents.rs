//! Background agents (`app.spawn` from modules, e.g. `/team`): each has its
//! own conversation (a `Chat`, so the Team view can show its transcript),
//! its own `Workspace` on the main agent's root and sandbox, and module
//! tools whose handlers stay in the Lua instance that spawned it. They never
//! ask for approval (mode `Auto`), or only read (mode `Plan`). Their requests
//! queue behind the main chat's; their tool calls run one at a time, bash on
//! its own thread. Mail (`gauntlet.wake`) arriving mid-turn waits for the
//! next turn boundary.

use super::*;
use crate::chat::context_exceeded;

/// How many replies in a row may hit the token limit without a tool call and
/// still get `CUT_NUDGE` before the agent goes idle.
const CUT_NUDGES: u32 = 2;

/// Sent after a reply that hit the token limit with no tool call left in it.
const CUT_NUDGE: &str = "Your last reply hit the token limit and was cut off, so any tool call in it \
was lost and nothing was run. If you were writing a large file, write it in smaller pieces: \
a first part with `write`, then add the rest with `edit`. Watch for repeating yourself. \
Continue with your work.";

/// How much of the Team view's right side a module's board takes; b cycles
/// compact → full → hidden.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BoardSize {
    /// Above the transcript, at most 2/5 of the height.
    Compact,
    /// The whole right side, instead of the transcript.
    Full,
    Hidden,
}

impl BoardSize {
    fn next(self) -> Self {
        match self {
            BoardSize::Compact => BoardSize::Full,
            BoardSize::Full => BoardSize::Hidden,
            BoardSize::Hidden => BoardSize::Compact,
        }
    }

    /// The footer's label for what b does next.
    fn key_label(self) -> &'static str {
        match self.next() {
            BoardSize::Compact => "board",
            BoardSize::Full => "full board",
            BoardSize::Hidden => "hide board",
        }
    }
}

/// Where the agent's request in flight stands, and since when: the Team view shows a long
/// wait, so that a queued request, a long prompt and a stalled reply look different.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Pulse {
    phase: Phase,
    /// When the phase began, or (`Writing`) when output last arrived.
    since: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Phase {
    /// Waiting for a free slot on its server.
    Queued,
    /// Sent; the server is reading the prompt (no output yet).
    Prompt,
    /// Output (text, thinking or a tool call) has been arriving.
    Writing,
}

/// After this long without output, a reply counts as stalled.
const QUIET: Duration = Duration::from_secs(15);
/// ... and after this long the warning turns red.
const STALLED: Duration = Duration::from_secs(120);

impl Pulse {
    /// What to show instead of plain "working" at `now`, if anything.
    fn label(self, now: Instant) -> Option<(String, Style)> {
        let waited = now.saturating_duration_since(self.since);
        let secs = duration(waited.as_secs() as i64);
        let warn = |d: Duration| if d >= STALLED { Style::new().red() } else { Style::new().yellow() };
        match self.phase {
            Phase::Queued => Some((format!("queued {secs}"), Style::new().dark_gray())),
            Phase::Prompt => Some((format!("reading prompt {secs}"), if waited >= STALLED { warn(waited) } else { Style::new().dark_gray() })),
            Phase::Writing if waited >= QUIET => Some((format!("no output for {secs}"), warn(waited))),
            Phase::Writing => None,
        }
    }
}

pub(super) struct BackgroundAgent {
    pub(super) name: String,
    pub(super) chat: Chat,
    pub(super) workspace: Workspace,
    tools: Vec<config::Tool>,
    schemas: Vec<Value>,
    /// The spawner's addition to the system prompt.
    system: String,
    mode: Mode,
    /// A `gauntlet.models` name it runs on; `None` follows the chat's model.
    pub(super) model: Option<String>,
    /// Its reasoning level (`client::REASONING`); `None`: the server's default.
    pub(super) reasoning: Option<String>,
    /// Keeps the handlers' Lua instance alive across config reloads.
    lua: mlua::Lua,
    max_turns: u32,
    /// Messages that arrived while it was busy.
    inbox: Vec<String>,
    state: AgentState,
    /// A "context exceeded" error already led to a compaction; another one
    /// stops the agent instead of compacting in a loop.
    compact_retry: bool,
    /// Its request in flight, if any (see [`Pulse`]).
    pulse: Option<Pulse>,
    /// Replies in a row that hit the token limit without a usable tool call
    /// and got a "cut off" nudge (`CUT_NUDGES` at most).
    cut_nudges: u32,
    /// `app.spawn { max_tokens }`: its replies' limit instead of the chat's.
    max_tokens: Option<u32>,
    /// It works in a directory of its own (`app.spawn { root }`), not the
    /// chat's, so the review overlay isn't for it.
    pub(super) placed: bool,
    /// Set for its bash commands.
    env: Vec<(String, String)>,
    /// Usage of earlier agents with its name, to subtract.
    usage_before: modules::AgentUsage,
    /// Its file changes and successful commands, for its module tools.
    work: convo::Work,
}

enum AgentState {
    Idle,
    /// Waiting for the reply to this job.
    Thinking(u64),
    /// Working through a reply's tool calls.
    Tools(AgentBatch),
    /// Summarizing its earlier history (the context is nearly or over full).
    Compacting(AgentCompaction),
    Stopped,
}

struct AgentCompaction {
    job: u64,
    /// Its transcript entry.
    entry: usize,
    cut: usize,
    then: AgentAfter,
}

/// What an agent does once its history is compacted.
enum AgentAfter {
    /// Start a turn with this message.
    Send(String),
    /// Send the next request of the turn in progress.
    Continue,
}

struct AgentBatch {
    calls: Vec<ToolCall>,
    results: Vec<String>,
    /// Transcript entry of the running bash command.
    entry: usize,
    bash: Option<(u64, BashHandle)>,
}

impl BackgroundAgent {
    /// idle, working or stopped.
    /// The status to show at `now`: a long wait for its request (see [`Pulse`]), else
    /// [`BackgroundAgent::status`].
    fn status_label(&self, now: Instant) -> (String, Style) {
        let waiting = matches!(self.state, AgentState::Thinking(_) | AgentState::Compacting(_));
        match self.pulse.filter(|_| waiting).and_then(|p| p.label(now)) {
            Some(label) => label,
            None => (self.status().to_string(), Style::new().dark_gray()),
        }
    }

    pub(super) fn status(&self) -> &'static str {
        match self.state {
            AgentState::Idle => "idle",
            AgentState::Thinking(_) | AgentState::Tools(_) | AgentState::Compacting(_) => "working",
            AgentState::Stopped => "stopped",
        }
    }

    /// `adaptation`: the prompts `gauntlet.prompts.adapt` adds for its model; `blocks`:
    /// its model writes files as code blocks (`Traits::write_blocks`).
    fn extras(&self, adaptation: Option<String>, blocks: bool) -> chat::Extras {
        let mut system = agent::system_prompt(self.mode, &self.workspace.root, &self.workspace.bash, false, blocks);
        if !self.system.is_empty() {
            system = format!("{system}\n\n{}", self.system);
        }
        if let Some(text) = adaptation {
            system = format!("{system}\n\n{text}");
        }
        // Nobody is there to answer a background agent's questions.
        let mut tools: Vec<Value> = agent::schemas(self.mode, blocks).into_iter().filter(|s| s["function"]["name"] != agent::ASK).collect();
        tools.extend(self.schemas.iter().cloned());
        chat::Extras { system: Some(system), tools: Some(Value::Array(tools)) }
    }
}

impl App {
    pub(super) fn agent_infos(&self) -> Vec<modules::AgentInfo> {
        self.agents
            .iter()
            .map(|a| {
                let (now, before) = (self.usage.agent(&a.name), &a.usage_before);
                modules::AgentInfo {
                    name: a.name.clone(),
                    status: a.status().into(),
                    model: self.config.targets[self.agent_target(a)].name.clone(),
                    usage: modules::AgentUsage {
                        requests: now.requests - before.requests,
                        failed: now.failed - before.failed,
                        prompt: now.prompt - before.prompt,
                        completion: now.completion - before.completion,
                        cost: (now.cost - before.cost).max(0.0),
                        unpriced: now.unpriced - before.unpriced,
                    },
                    error: a.chat.last_error().map(str::to_string),
                    cut: a.chat.last_cut(),
                    silent: a.chat.last_silent(),
                }
            })
            .collect()
    }

    /// The target an agent's next request goes to: its own model, or the
    /// chat's (also when its model was removed from the config).
    pub(super) fn agent_target(&self, agent: &BackgroundAgent) -> usize {
        agent.model.as_ref().and_then(|m| self.config.targets.iter().position(|t| t.name == *m)).unwrap_or(self.target)
    }

    /// `app.set_model`: put one agent (or all) on a model, or back on the chat's.
    pub(super) fn set_agent_model(&mut self, name: Option<&str>, model: Option<String>) {
        if let Some(m) = &model {
            if !self.config.targets.iter().any(|t| t.name == *m) {
                return self.chat.info(format!("no model called {m} (see /models)"));
            }
        }
        let mut changed = Vec::new();
        let label = model.as_deref().unwrap_or("the chat's model").to_string();
        for a in self.agents.iter_mut().filter(|a| name.is_none_or(|n| n == a.name)) {
            a.model = model.clone();
            a.chat.info(format!("model → {label}"));
            changed.push(a.name.clone());
        }
        for i in 0..self.agents.len() {
            if changed.contains(&self.agents[i].name) {
                self.note_reasoning(i);
            }
        }
        match (changed.is_empty(), name) {
            (true, Some(n)) => self.chat.info(format!("no agent called {n}")),
            (true, None) => self.chat.info("no agents"),
            _ => self.chat.info(format!("{} → {} (from the next request)", changed.join(", "), model.as_deref().unwrap_or("the chat's model"))),
        }
    }

    /// Put an agent on the next reasoning level its model supports. Applies from
    /// its next request; the Team view shows the level, so only a model without
    /// any levels gets a note.
    fn cycle_agent_reasoning(&mut self, i: usize) {
        let t = &self.config.targets[self.agent_target(&self.agents[i])];
        let a = &mut self.agents[i];
        let next = t.traits.next_level(a.reasoning.as_deref()).map(str::to_string);
        if next.is_none() && a.reasoning.is_none() {
            return a.chat.info(format!("{}'s reasoning level can't be set", t.name));
        }
        a.reasoning = next;
    }

    /// Say in an agent's transcript when its model lacks its reasoning level.
    fn note_reasoning(&mut self, i: usize) {
        let t = &self.config.targets[self.agent_target(&self.agents[i])];
        let a = &mut self.agents[i];
        if let Some(why) = a.reasoning.as_ref().and_then(|level| t.traits.unsupported(&t.name, level)) {
            a.chat.info(format!("{why}; using its default"));
        }
    }

    /// The prompts `gauntlet.prompts.adapt` adds for an agent's model.
    fn agent_adaptation(&mut self, i: usize) -> Option<String> {
        let a = &self.agents[i];
        let (target, level, mode) = (self.agent_target(a), a.reasoning.clone(), format!("{:?}", a.mode).to_lowercase());
        self.adaptation(target, level.as_deref(), Some(&mode), true, &[])
    }

    fn agent_index(&self, name: &str) -> Option<usize> {
        self.agents.iter().position(|a| a.name == name)
    }

    pub(super) fn spawn_agent(&mut self, spec: modules::SpawnSpec) {
        let Some(main) = &self.workspace else {
            return self.chat.info("can't spawn agents without the agent (gauntlet.agent in the config)");
        };
        if self.agent_index(&spec.name).is_some() {
            return self.chat.info(format!("there's already an agent called {}", spec.name));
        }
        if let Some(m) = spec.model.as_ref().filter(|m| !self.config.targets.iter().any(|t| t.name == **m)) {
            return self.chat.info(format!("can't spawn {}: no model called {m} (see /models)", spec.name));
        }
        let workspace = match &spec.place {
            None => {
                let mut workspace = Workspace::new(main.root.clone(), main.bash.clone());
                workspace.set_overlay(main.overlay.clone());
                workspace
            }
            Some(place) => match self.place_workspace(place) {
                Ok(workspace) => workspace,
                Err(e) => return self.chat.info(format!("can't spawn {}: {e}", spec.name)),
            },
        };
        let mut chat = Chat::default();
        let mode = if spec.mode == Mode::Plan { "plan (read-only)" } else { "auto (no approvals)" };
        let on = spec.model.as_deref().unwrap_or("the chat's model");
        let reasoning = spec.reasoning.as_deref().map(|r| format!(" · reasoning {r}")).unwrap_or_default();
        chat.info(format!("agent {} · {mode} · {on}{reasoning} · in {}", spec.name, workspace.root.display()));
        let usage_before = self.usage.agent(&spec.name);
        let placed = spec.place.is_some();
        self.agents.push(BackgroundAgent {
            placed,
            max_tokens: spec.max_tokens,
            env: spec.place.map(|p| p.env).unwrap_or_default(),
            usage_before,
            work: convo::Work::default(),
            name: spec.name,
            model: spec.model,
            reasoning: spec.reasoning,
            chat,
            workspace,
            tools: spec.tools,
            schemas: spec.schemas,
            system: spec.system,
            mode: spec.mode,
            lua: spec.lua,
            max_turns: spec.max_turns.unwrap_or(self.config.chat.max_turns),
            inbox: Vec::new(),
            state: AgentState::Idle,
            compact_retry: false,
            cut_nudges: 0,
            pulse: None,
        });
        let i = self.agents.len() - 1;
        self.note_reasoning(i);
        if !spec.prompt.is_empty() {
            self.agent_send(i, spec.prompt);
        }
    }

    /// The workspace of a module's own directory.
    fn place_workspace(&self, place: &modules::Place) -> Result<Workspace, String> {
        let agent = self.config.agent.as_ref().ok_or("there's no agent (gauntlet.agent)")?;
        let real = |p: &PathBuf| p.canonicalize().map_err(|e| format!("{}: {e}", p.display()));
        let root = real(&place.root)?;
        let writable = place.writable.iter().map(real).collect::<Result<Vec<_>, _>>()?;
        let bash = agent.bash_policy_at(&root, &writable, place.confined);
        Ok(Workspace::new(root, bash))
    }

    /// `app.bash`: run it on its own thread; `module_report` gets the result.
    pub(super) fn start_module_bash(&mut self, spec: modules::BashSpec) {
        let id = self.next_id;
        self.next_id += 1;
        let done_tx = self.report_tx.clone();
        let spawned = self.place_workspace(&spec.place).and_then(|w| {
            let command = agent::with_env(&spec.command, &spec.place.env);
            agent::spawn_bash(&command, &w.bash, &w.root, Duration::from_secs(spec.timeout), |_| {}, move |result| {
                let _ = done_tx.send(Report::ToolDone(id, result));
            })
        });
        match spawned {
            Ok(handle) => {
                self.module_bash.insert(id, (handle, spec));
            }
            Err(e) => self.finish_module_bash(&spec, &format!("error: {e}")),
        }
    }

    /// Take a report about a module's command; any other comes back.
    pub(super) fn module_report(&mut self, report: Report) -> Option<Report> {
        match report {
            Report::ToolOutput(id, _) if self.module_bash.contains_key(&id) => None,
            Report::ToolDone(id, result) if self.module_bash.contains_key(&id) => {
                let (_, spec) = self.module_bash.remove(&id)?;
                self.finish_module_bash(&spec, &result);
                None
            }
            other => Some(other),
        }
    }

    fn finish_module_bash(&mut self, spec: &modules::BashSpec, result: &str) {
        if let Err(e) = spec.finish(result) {
            self.chat.info(format!("app.bash: {e}"));
        }
    }

    /// `app.every`: call the timers that are due.
    pub(super) fn run_timers(&mut self) {
        let now = Instant::now();
        if self.timers.iter().all(|(due, _)| *due > now) {
            return;
        }
        let ctx = self.module_context();
        for (due, timer) in std::mem::take(&mut self.timers) {
            if due > now {
                self.timers.push((due, timer));
                continue;
            }
            match timer.tick(&ctx) {
                Ok(true) => self.timers.push((Instant::now() + Duration::from_secs(timer.seconds), timer)),
                Ok(false) => {}
                Err(e) => self.chat.info(format!("a module's timer failed and was stopped: {e}")),
            }
        }
    }

    /// Mail (or any message) for an agent: starts it if idle, otherwise it
    /// waits for the next turn. Stopped agents keep it for later.
    pub(super) fn wake_agent(&mut self, name: &str, text: String) {
        let Some(i) = self.agent_index(name) else {
            return self.chat.info(format!("message for unknown agent {name}"));
        };
        match self.agents[i].state {
            AgentState::Idle => self.agent_send(i, text),
            _ => self.agents[i].inbox.push(text),
        }
    }

    pub(super) fn stop_agents(&mut self, name: Option<&str>) {
        for i in 0..self.agents.len() {
            if name.is_some_and(|n| n != self.agents[i].name) {
                continue;
            }
            let a = &mut self.agents[i];
            match std::mem::replace(&mut a.state, AgentState::Stopped) {
                AgentState::Thinking(id) => {
                    a.chat.interrupted();
                    self.cancelled.lock().unwrap().insert(id);
                }
                AgentState::Tools(batch) => {
                    if let Some((_, handle)) = batch.bash {
                        handle.kill();
                    }
                    // Keep the history valid.
                    let mut results = batch.results;
                    results.resize(batch.calls.len(), "(not run: the agent was stopped)".into());
                    a.chat.tool_results(&batch.calls, &results);
                }
                AgentState::Compacting(c) => {
                    self.cancelled.lock().unwrap().insert(c.job);
                    if let Some(e) = a.chat.tool_mut(c.entry) {
                        e.status = ToolStatus::Skipped("stopped".into());
                    }
                }
                AgentState::Idle | AgentState::Stopped => {}
            }
            a.chat.info("stopped");
        }
    }

    /// `app.resume`: one agent (stopped, or idle after max_turns), or with
    /// `None` every stopped one (idle ones aren't nudged).
    pub(super) fn resume_agents(&mut self, name: Option<&str>) {
        if let Some(n) = name {
            if self.agent_index(n).is_none() {
                return self.chat.info(format!("no agent called {n}"));
            }
        }
        let picked: Vec<usize> = (0..self.agents.len())
            .filter(|&i| match name {
                Some(n) => self.agents[i].name == n,
                None => matches!(self.agents[i].state, AgentState::Stopped),
            })
            .collect();
        let mut resumed = Vec::new();
        for i in picked {
            if matches!(self.agents[i].state, AgentState::Stopped | AgentState::Idle) {
                resumed.push(self.agents[i].name.clone());
                self.resume_agent(i);
            }
        }
        self.chat.info(if resumed.is_empty() { "nothing to resume (still working, or none stopped)".to_string() } else { format!("resumed {}", resumed.join(", ")) });
    }

    /// Restart a stopped (or paused) agent. If its history ends with an
    /// unanswered user or tool message, that turn is retried (with queued mail
    /// after tool results); otherwise its mail, or a nudge, starts a new turn.
    fn resume_agent(&mut self, i: usize) {
        let a = &mut self.agents[i];
        if !matches!(a.state, AgentState::Stopped | AgentState::Idle) {
            return;
        }
        a.state = AgentState::Idle;
        a.chat.info("resumed");
        a.cut_nudges = 0;
        let mail = (!a.inbox.is_empty()).then(|| a.inbox.drain(..).collect::<Vec<_>>().join("\n\n"));
        match a.chat.last_role() {
            Some("user") | Some("tool") => {
                // After a user message the mail waits (roles must alternate).
                match mail {
                    Some(mail) if a.chat.last_role() == Some("tool") => a.chat.note(mail),
                    Some(mail) => a.inbox.push(mail),
                    None => {}
                }
                a.chat.turns = 0;
                a.compact_retry = false;
                self.agent_next(i);
            }
            _ => self.agent_send(i, mail.unwrap_or_else(|| "Continue where you left off.".into())),
        }
    }

    pub(super) fn dismiss_agents(&mut self) {
        self.stop_agents(None);
        self.agents.clear();
        self.agent_sel = 0;
        if self.view == View::Team {
            self.view = View::Chat;
        }
    }

    /// Start a turn with a new user message, compacting the history first
    /// when the last reply filled `gauntlet.chat.auto_compact` of the window.
    fn agent_send(&mut self, i: usize, text: String) {
        if self.agent_context_full(i, text.len()) && self.agent_compact(i, false, AgentAfter::Send(text.clone()), "context nearly full") {
            return;
        }
        self.agent_send_now(i, text);
    }

    fn agent_send_now(&mut self, i: usize, text: String) {
        let target = self.agent_target(&self.agents[i]);
        let (model, max_tokens) = (self.config.targets[target].name.clone(), self.max_tokens(target));
        let adaptation = self.agent_adaptation(i);
        let blocks = self.config.targets[target].traits.write_blocks;
        let a = &mut self.agents[i];
        let extras = a.extras(adaptation, blocks);
        let request = a.chat.begin(text, &model, &self.config.chat, a.max_tokens.unwrap_or(max_tokens), extras);
        let id = self.queue_agent_job(i, request);
        self.agents[i].state = AgentState::Thinking(id);
    }

    /// Send the next request of the turn in progress (after tool results),
    /// compacting first like `agent_send`.
    fn agent_next(&mut self, i: usize) {
        if self.agent_context_full(i, 0) && self.agent_compact(i, true, AgentAfter::Continue, "context nearly full") {
            return;
        }
        self.agent_next_now(i);
    }

    fn agent_next_now(&mut self, i: usize) {
        let target = self.agent_target(&self.agents[i]);
        let (model, max_tokens) = (self.config.targets[target].name.clone(), self.max_tokens(target));
        let adaptation = self.agent_adaptation(i);
        let blocks = self.config.targets[target].traits.write_blocks;
        let a = &mut self.agents[i];
        let extras = a.extras(adaptation, blocks);
        let request = a.chat.next(&model, &self.config.chat, a.max_tokens.unwrap_or(max_tokens), extras);
        let id = self.queue_agent_job(i, request);
        self.agents[i].state = AgentState::Thinking(id);
    }

    /// The agent's next request (`Chat::projected_tokens`, with `extra`
    /// characters of new prompt) would fill at least `gauntlet.chat.auto_compact`
    /// of its model's context window (which must be known), like the chat's.
    fn agent_context_full(&self, i: usize, extra: usize) -> bool {
        let a = &self.agents[i];
        let Some(fraction) = self.config.chat.auto_compact else { return false };
        let Some(size) = self.context_size(self.agent_target(a)) else { return false };
        a.chat.projected_tokens(extra) as f64 >= fraction * size as f64
    }

    /// Summarize the agent's history before the cut (`Chat::compact_cut`) on
    /// its own model, then do `then`. False if there's too little to cut.
    fn agent_compact(&mut self, i: usize, mid_turn: bool, then: AgentAfter, why: &str) -> bool {
        let Some(cut) = self.agents[i].chat.compact_cut(mid_turn) else { return false };
        // Roughly half the window at ~4 characters per token, as for the chat.
        let target = self.agent_target(&self.agents[i]);
        let max_chars = self.context_size(target).map_or(200_000, |n| n as usize * 2);
        let max_tokens = self.agents[i].max_tokens.unwrap_or(self.max_tokens(target));
        let a = &mut self.agents[i];
        let request = a.chat.compaction_request(cut, max_tokens, "", max_chars);
        let entry = a.chat.push_tool(ToolEntry::new(format!("{why}: compacting {cut} earlier messages"), ToolStatus::Running(Instant::now())));
        let job = self.queue_agent_job(i, request);
        self.agents[i].state = AgentState::Compacting(AgentCompaction { job, entry, cut, then });
        true
    }

    fn agent_compacted(&mut self, i: usize, result: Result<Outcome, String>) {
        let a = &mut self.agents[i];
        let AgentState::Compacting(c) = std::mem::replace(&mut a.state, AgentState::Idle) else { return };
        let summary = match result {
            Ok(o) if !o.content.trim().is_empty() => Ok(o.content),
            Ok(_) => Err("the model returned an empty summary".to_string()),
            Err(e) => Err(e),
        };
        let (status, output) = match summary {
            Ok(summary) => {
                a.chat.apply_compaction(c.cut, &summary);
                (ToolStatus::Done, summary)
            }
            // The history stays as it was; the request below may still fit.
            Err(e) => (ToolStatus::Failed, format!("compaction failed: {e}")),
        };
        if let Some(e) = a.chat.tool_mut(c.entry) {
            e.status = status;
            e.output = output;
        }
        match c.then {
            AgentAfter::Send(text) => self.agent_send_now(i, text),
            AgentAfter::Continue => self.agent_next_now(i),
        }
    }

    fn queue_agent_job(&mut self, i: usize, mut request: Request) -> u64 {
        let (name, index) = (self.agents[i].name.clone(), self.agent_target(&self.agents[i]));
        let target = &self.config.targets[index];
        request.extra = self.agents[i].reasoning.as_ref().and_then(|level| target.traits.reasoning_fields(level));
        let affinity = format!("agent:{name}");
        let id = self.next_id;
        self.next_id += 1;
        // Behind the main chat's requests (those jump the queue).
        self.jobs.push(Job { id, server: target.server.clone(), model: target.model.clone(), access: target.access.clone(), request, task: false, hold: false, affinity, slot: None }, false);
        self.track(id, Source::Agent(name), index);
        self.agents[i].pulse = Some(Pulse { phase: Phase::Queued, since: Instant::now() });
        id
    }

    /// Route a worker or bash report to the agent it belongs to; the report
    /// back if it isn't an agent's.
    pub(super) fn agent_report(&mut self, report: Report) -> Option<Report> {
        let owner = |agents: &[BackgroundAgent], id: u64| {
            agents.iter().position(|a| match &a.state {
                AgentState::Thinking(job) => *job == id,
                AgentState::Compacting(c) => c.job == id,
                AgentState::Tools(b) => b.bash.as_ref().is_some_and(|(bash, _)| *bash == id),
                _ => false,
            })
        };
        let id = match &report {
            Report::Started(id) | Report::Delta(id, ..) | Report::Finished(id, _) | Report::ToolOutput(id, _) | Report::ToolDone(id, _) => *id,
            Report::ServerProps(..) => return Some(report),
        };
        let Some(i) = owner(&self.agents, id) else { return Some(report) };
        let compacting = matches!(self.agents[i].state, AgentState::Compacting(_));
        let pulse = &mut self.agents[i].pulse;
        match &report {
            Report::Started(_) => *pulse = Some(Pulse { phase: Phase::Prompt, since: Instant::now() }),
            Report::Delta(..) => *pulse = Some(Pulse { phase: Phase::Writing, since: Instant::now() }),
            // Before routing: what it finishes may queue the next request.
            Report::Finished(..) => *pulse = None,
            _ => {}
        }
        match report {
            // A summary isn't streamed into the transcript.
            Report::Started(_) | Report::Delta(..) if compacting => {}
            Report::Started(_) => self.agents[i].chat.started(),
            Report::Delta(_, kind, text) => self.agents[i].chat.delta(kind, &text),
            Report::Finished(_, result) if compacting => self.agent_compacted(i, result),
            Report::Finished(_, result) => {
                self.agent_finished(i, result);
            }
            Report::ToolOutput(_, chunk) => {
                if let AgentState::Tools(b) = &self.agents[i].state {
                    let entry = b.entry;
                    if let Some(e) = self.agents[i].chat.tool_mut(entry) {
                        e.output.push_str(&chunk);
                    }
                }
            }
            Report::ToolDone(_, result) => {
                if result.starts_with("exit code 0\n") {
                    self.agents[i].work.commands += 1;
                }
                if let AgentState::Tools(b) = &mut self.agents[i].state {
                    let entry = b.entry;
                    b.bash = None;
                    b.results.push(result.clone());
                    if let Some(e) = self.agents[i].chat.tool_mut(entry) {
                        e.status = if result.starts_with("exit code 0\n") { ToolStatus::Done } else { ToolStatus::Failed };
                        e.output = result;
                    }
                }
                self.agent_advance(i);
            }
            Report::ServerProps(..) => unreachable!("returned above"),
        }
        None
    }

    fn agent_finished(&mut self, i: usize, result: Result<Outcome, String>) {
        let a = &mut self.agents[i];
        let result = match result {
            Ok(outcome) => outcome,
            Err(e) => {
                // Keep the history (unlike the chat), so the turn can go on.
                a.chat.failed(e.clone());
                a.state = AgentState::Stopped;
                if context_exceeded(&e) && !std::mem::replace(&mut a.compact_retry, true) {
                    if self.agent_compact(i, true, AgentAfter::Continue, "context full") {
                        return;
                    }
                }
                let a = &mut self.agents[i];
                let why = if context_exceeded(&e) { "the context is full even after compacting" } else { "the request failed" };
                a.chat.info(format!("stopped: {why}; r in the Team view (or /team resume {}) retries", a.name));
                return;
            }
        };
        a.compact_retry = false;
        let mut result = result;
        a.workspace.adopt_block(&mut result);
        let cut = result.finish == "length";
        let calls = a.chat.finish(Ok(result));
        if calls.is_empty() {
            a.state = AgentState::Idle;
            let mail = (!a.inbox.is_empty()).then(|| a.inbox.drain(..).collect::<Vec<_>>().join("\n\n"));
            // A reply cut off at the token limit usually lost a tool call (a small model
            // looping inside a `write`), and idling would leave a team waiting on it for
            // good: tell it what happened and let it go on, a few times in a row at most.
            if cut && a.cut_nudges < CUT_NUDGES {
                a.cut_nudges += 1;
                let nudge = CUT_NUDGE.to_string();
                self.agent_send(i, mail.map_or(nudge.clone(), |m| format!("{nudge}\n\n{m}")));
                return;
            }
            if cut && mail.is_none() {
                a.chat.info(format!(
                    "idle: {CUT_NUDGES} replies in a row were cut off; r in the Team view (or /team resume {}) retries",
                    a.name
                ));
            } else if !cut {
                a.cut_nudges = 0;
            }
            // Mail that came in meanwhile starts the next turn.
            if let Some(mail) = mail {
                self.agent_send(i, mail);
            }
            return;
        }
        if !cut {
            a.cut_nudges = 0;
        }
        a.state = AgentState::Tools(AgentBatch { calls, results: Vec::new(), entry: 0, bash: None });
        self.agent_advance(i);
    }

    /// Answer the current tool calls in order until a bash command runs;
    /// then send the next turn.
    fn agent_advance(&mut self, i: usize) {
        loop {
            let blocks = self.config.targets[self.agent_target(&self.agents[i])].traits.write_blocks;
            let a = &mut self.agents[i];
            let AgentState::Tools(batch) = &mut a.state else { return };
            if batch.bash.is_some() {
                return;
            }
            let n = batch.results.len();
            if n == batch.calls.len() {
                let AgentState::Tools(batch) = std::mem::replace(&mut a.state, AgentState::Idle) else { unreachable!() };
                a.chat.tool_results(&batch.calls, &batch.results);
                if let Some(note) = a.workspace.awaiting_note() {
                    a.chat.note(note);
                }
                let repeat = a.chat.repeat_check(&batch.calls, &batch.results);
                if let chat::Repeat::Nudge(note) = &repeat {
                    a.chat.note(note.clone());
                }
                let mail = !a.inbox.is_empty();
                if mail {
                    a.chat.note(a.inbox.drain(..).collect::<Vec<_>>().join("\n\n"));
                }
                // Mail is something new to act on; without it, the loop ends here.
                if let (chat::Repeat::Stop(n), false) = (&repeat, mail) {
                    a.chat.info(format!("paused: the same tool call {n} times in a row with the same result; a message (or r) wakes it again"));
                    return;
                }
                if a.chat.turns >= a.max_turns {
                    a.chat.info(format!("paused after {} requests (max_turns); a message wakes it again", a.max_turns));
                    return;
                }
                self.agent_next(i);
                return;
            }
            let call = batch.calls[n].clone();

            // Module tools (e.g. send_message) run right away.
            if let Some(tool) = a.tools.iter().find(|t| t.name == call.name) {
                let result = match &tool.handler {
                    // In plan mode it can't change or run anything, so there's nothing to count.
                    Some(h) => convo::call_handler_with(&a.lua, h, &call, (a.mode != Mode::Plan).then_some(a.work)),
                    None => "(this tool has no handler)".to_string(),
                };
                let mut entry = ToolEntry::new(format!("{}({})", call.name, call.arguments), ToolStatus::Done);
                entry.output = result.clone();
                a.chat.push_tool(entry);
                if let AgentState::Tools(b) = &mut a.state {
                    b.results.push(result);
                }
                continue;
            }

            let reply = blocks.then(|| a.chat.last_reply());
            let AgentState::Tools(batch) = &a.state else { unreachable!("checked above") };
            let prepared = a.workspace.prepare_call(&batch.calls, n, reply, a.mode);
            let result = match prepared {
                None => {
                    let mut e = ToolEntry::new(format!("{} {}", call.name, call.arguments), ToolStatus::Failed);
                    e.output = format!("unknown tool {}", call.name);
                    a.chat.push_tool(e);
                    format!("error: unknown tool `{}`", call.name)
                }
                Some(Prepared::Done { summary, result, ok }) => {
                    let mut e = ToolEntry::new(summary, if ok { ToolStatus::Done } else { ToolStatus::Failed });
                    if !ok {
                        e.output = result.clone();
                    }
                    a.chat.push_tool(e);
                    result
                }
                Some(Prepared::Ask(_)) => {
                    let mut e = ToolEntry::new(format!("{} (refused)", agent::ASK), ToolStatus::Failed);
                    e.output = "no user is watching background agents".into();
                    a.chat.push_tool(e);
                    "error: no user is available to answer questions here; decide yourself (say what you assumed) or message your team.".to_string()
                }
                Some(Prepared::Change(change)) => {
                    let verb = if change.old.is_none() { "create" } else { change.tool };
                    let mut e = ToolEntry::new(format!("{verb} {}  {}", change.shown, change.stat()), ToolStatus::Done);
                    e.diff = change.diff.clone();
                    let text = match a.workspace.apply(&change) {
                        Ok(text) => {
                            a.work.changes += 1;
                            text
                        }
                        Err(err) => {
                            e.status = ToolStatus::Failed;
                            format!("error: {err}")
                        }
                    };
                    e.output = text.lines().next().unwrap_or("").to_string();
                    a.chat.push_tool(e);
                    text
                }
                Some(Prepared::Bash { command, timeout }) => {
                    let entry = a.chat.push_tool(ToolEntry::new(format!("bash  {command}"), ToolStatus::Running(Instant::now())));
                    let id = self.next_id;
                    self.next_id += 1;
                    let a = &mut self.agents[i];
                    let (out_tx, done_tx) = (self.report_tx.clone(), self.report_tx.clone());
                    let spawned = agent::spawn_bash(
                        &agent::with_env(&command, &a.env),
                        &a.workspace.bash,
                        &a.workspace.root,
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
                            if let AgentState::Tools(b) = &mut a.state {
                                b.entry = entry;
                                b.bash = Some((id, handle));
                            }
                            return;
                        }
                        Err(err) => {
                            if let Some(e) = a.chat.tool_mut(entry) {
                                e.status = ToolStatus::Failed;
                                e.output = err.clone();
                            }
                            format!("error: {err}")
                        }
                    }
                }
            };
            if let AgentState::Tools(b) = &mut self.agents[i].state {
                b.results.push(result);
            }
        }
    }

    // ---- Team view ---------------------------------------------------------

    pub(super) fn team_key(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let count = self.agents.len();
        match key.code {
            KeyCode::Char('q') => return true,
            // ctrl+c quits only from the chat (with an empty prompt).
            KeyCode::Esc | KeyCode::Char('i') => self.view = View::Chat,
            KeyCode::Char('c') if ctrl => self.view = View::Chat,
            KeyCode::Char('t') if ctrl => self.next_view(),
            KeyCode::Char('j') | KeyCode::Down if count > 0 => self.agent_sel = (self.agent_sel + 1).min(count - 1),
            KeyCode::Char('k') | KeyCode::Up => self.agent_sel = self.agent_sel.saturating_sub(1),
            KeyCode::PageUp | KeyCode::Char('K') => {
                if let Some(a) = self.agents.get_mut(self.agent_sel) {
                    a.chat.scroll_by(-10);
                }
            }
            KeyCode::PageDown | KeyCode::Char('J') => {
                if let Some(a) = self.agents.get_mut(self.agent_sel) {
                    a.chat.scroll_by(10);
                }
            }
            KeyCode::Char('x') => {
                if let Some(name) = self.agents.get(self.agent_sel).map(|a| a.name.clone()) {
                    self.stop_agents(Some(&name));
                }
            }
            KeyCode::Char('r') if self.agent_sel < count => self.resume_agent(self.agent_sel),
            KeyCode::Char('b') => self.board_size = self.board_size.next(),
            KeyCode::Char('e') if !ctrl && self.agent_sel < count => self.cycle_agent_reasoning(self.agent_sel),
            // `/` (as in /model) or m: pick the selected agent's model.
            KeyCode::Char('/') | KeyCode::Char('m') => {
                if let Some(name) = self.agents.get(self.agent_sel).map(|a| a.name.clone()) {
                    self.open_model_picker(Some(name));
                }
            }
            _ => {}
        }
        false
    }

    pub(super) fn draw_team(&mut self, frame: &mut Frame) {
        let [body, footer] = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(frame.area());
        let [list, detail] = Layout::horizontal([Constraint::Length(36), Constraint::Min(0)]).areas(body);
        // A module's board (/team's TODO / INPROGRESS / BLOCKED / DONE) above the
        // transcript, or instead of it at full size (`None`: no transcript).
        let detail = match self.board.as_ref().filter(|_| self.board_size != BoardSize::Hidden) {
            Some(board) if self.board_size == BoardSize::Full => {
                draw_board(frame, detail, board);
                None
            }
            Some(board) => {
                let width = (detail.width / board.len().max(1) as u16).saturating_sub(2) as usize;
                let tallest = board.iter().map(|c| board_lines(c, width).len()).max().unwrap_or(0) as u16;
                let height = (tallest + 2).max(4).min(detail.height * 2 / 5);
                let [top, rest] = Layout::vertical([Constraint::Length(height), Constraint::Min(0)]).areas(detail);
                draw_board(frame, top, board);
                Some(rest)
            }
            None => Some(detail),
        };
        let spinner = self.spinner();
        let now = Instant::now();
        self.agent_sel = self.agent_sel.min(self.agents.len().saturating_sub(1));

        let rows: Vec<Line> = self
            .agents
            .iter()
            .enumerate()
            .map(|(n, a)| {
                let (icon, style) = match a.status() {
                    "working" => (spinner.to_string(), Style::new().yellow()),
                    "idle" => ("●".to_string(), Style::new().green()),
                    _ => ("⊘".to_string(), Style::new().dark_gray()),
                };
                let marker = if n == self.agent_sel { "▶ " } else { "  " };
                let mut spans = vec![Span::raw(marker), Span::styled(format!("{icon} "), style), Span::raw(a.name.clone()).bold()];
                let (status, status_style) = a.status_label(now);
                spans.push(Span::styled(format!("  {status}"), status_style));
                let target = &self.config.targets[self.agent_target(a)];
                spans.push(format!(" · {}", target.name).dark_gray());
                if let Some(level) = &a.reasoning {
                    spans.push(format!(" · {}", target.traits.level_label(level)).dark_gray());
                }
                if !a.inbox.is_empty() {
                    spans.push(format!(" ✉{}", a.inbox.len()).yellow());
                }
                Line::from(spans)
            })
            .collect();
        let block = Block::bordered().title(format!(" team ({}) ", self.agents.len()));
        let inner = block.inner(list);
        frame.render_widget(block, list);
        // A module's progress (/team's story points) in the list's bottom lines.
        let inner = match &self.progress {
            Some(p) if inner.height > 3 => {
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
                let lines = progress_lines(p, inner.width as usize, now);
                let [rows, bar] = Layout::vertical([Constraint::Min(0), Constraint::Length(lines.len() as u16)]).areas(inner);
                frame.render_widget(Paragraph::new(lines), bar);
                rows
            }
            _ => inner,
        };
        frame.render_widget(Paragraph::new(rows), inner);

        let model = self.agents.get(self.agent_sel).map_or(self.target, |a| self.agent_target(a));
        let target = &self.config.targets[model];
        let level = self.agents.get(self.agent_sel).and_then(|a| a.reasoning.as_deref()).map_or("default".to_string(), |l| target.traits.level_label(l));
        let model = target.name.clone();
        let show_reasoning = self.show_reasoning;
        match (detail, self.agents.get_mut(self.agent_sel)) {
            (None, _) => {}
            (Some(detail), None) => frame.render_widget(
                Paragraph::new("no agents — /team <one step per line> spawns a team").dark_gray().block(Block::bordered()),
                detail,
            ),
            (Some(detail), Some(a)) => {
                let block = Block::bordered().title(Line::from(vec![format!(" {} ", a.name).bold(), {
                    let (status, style) = a.status_label(Instant::now());
                    Span::styled(format!("{status} "), style)
                }, format!("· {model} · reasoning {level} ").dark_gray()]));
                let inner = block.inner(detail);
                frame.render_widget(block, detail);
                let ctx = chat::Ctx {
                    model: &model,
                    tools: 0,
                    spinner,
                    show_reasoning,
                    busy: false,
                    mode: None,
                    status: Line::default(),
                    commands: Vec::new(),
                };
                a.chat.draw_transcript(frame, inner, &ctx);
            }
        }
        let mut keys = vec![("esc", "chat"), ("j/k", "agent"), ("/", "model"), ("e", "effort"), ("pgup/pgdn", "scroll"), ("x", "stop"), ("r", "resume"), ("ctrl+t", "tasks"), ("q", "quit")];
        if self.board.is_some() {
            keys.insert(4, ("b", self.board_size.key_label()));
        }
        let spans: Vec<Span> = keys.iter().flat_map(|(k, v)| [format!(" {k} ").black().on_cyan(), format!(" {v} ").into()]).collect();
        frame.render_widget(Line::from(spans), footer);
    }
}

/// A board as columns side by side, each titled with its item count. An
/// item's first line is its title, the rest (e.g. a note) dim; items that
/// don't fit show as "+N more".
fn draw_board(frame: &mut Frame, area: Rect, board: &[modules::BoardColumn]) {
    if board.is_empty() {
        return;
    }
    let columns = Layout::horizontal(board.iter().map(|_| Constraint::Ratio(1, board.len() as u32))).split(area);
    for (column, area) in board.iter().zip(columns.iter()) {
        let color = match column.title.to_uppercase().as_str() {
            "INPROGRESS" | "IN PROGRESS" | "DOING" => Color::Yellow,
            "BLOCKED" => Color::Red,
            "DONE" => Color::Green,
            _ => Color::Cyan,
        };
        let block = Block::bordered()
            .border_style(Style::new().fg(color).add_modifier(Modifier::DIM))
            .title(Line::from(vec![format!(" {} ", column.title).fg(color).bold(), format!("{} ", column.items.len()).dark_gray()]));
        let inner = block.inner(*area);
        let mut lines: Vec<Line> = Vec::new();
        for (n, item) in column.items.iter().enumerate() {
            let item_lines = item_lines(item, inner.width as usize);
            // Keep a line for "+N more" when not everything fits.
            let left = column.items.len() - n;
            if lines.len() + item_lines.len() > (inner.height as usize).saturating_sub(usize::from(left > 1 && inner.height > 1)) {
                lines.push(format!("+{left} more").dark_gray().into());
                break;
            }
            lines.extend(item_lines);
        }
        frame.render_widget(block, *area);
        frame.render_widget(Paragraph::new(lines), inner);
    }
}

/// A progress bar's two lines: "8/13 story points · 61%" over a bar, or, once
/// everything is done, a green "✔ all 13 story points done" over a full bar.
/// The progress lines: the elapsed time (with `started`; stopped at
/// `finished`), then the count and the bar. `now` is in Unix seconds.
fn progress_lines(p: &modules::Progress, width: usize, now: i64) -> Vec<Line<'static>> {
    let unit = if p.unit.is_empty() { String::new() } else { format!(" {}", p.unit) };
    let complete = p.total > 0 && p.done >= p.total;
    let mut lines = Vec::new();
    if let Some(started) = p.started {
        let elapsed = duration(p.finished.unwrap_or(now) - started);
        lines.push(match p.finished {
            Some(_) if complete => format!("⏱ took {elapsed}").green().into(),
            _ => Line::from(vec!["⏱ ".dark_gray(), elapsed.into()]),
        });
    }
    if complete {
        lines.push(format!("✔ all {}{unit} done", p.total).green().bold().into());
        lines.push("█".repeat(width).green().into());
        return lines;
    }
    if p.total == 0 {
        lines.push(format!("no{unit} yet").dark_gray().into());
        lines.push("░".repeat(width).dark_gray().into());
        return lines;
    }
    let filled = width * p.done as usize / p.total as usize;
    let pct = p.done * 100 / p.total;
    lines.push(Line::from(vec![format!("{}/{}{unit}", p.done, p.total).bold(), format!(" · {pct}%").dark_gray()]));
    lines.push(Line::from(vec!["█".repeat(filled).cyan(), "░".repeat(width - filled).dark_gray()]));
    lines
}

/// `42s`, `12m 05s`, `1h 02m`.
fn duration(secs: i64) -> String {
    let secs = secs.max(0);
    match (secs / 3600, secs / 60 % 60, secs % 60) {
        (0, 0, s) => format!("{s}s"),
        (0, m, s) => format!("{m}m {s:02}s"),
        (h, m, _) => format!("{h}h {m:02}m"),
    }
}

/// An item's lines, word-wrapped to `width`: its first line as is, the rest
/// (owner, notes) indented and dim.
fn item_lines(item: &str, width: usize) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    for (k, line) in item.lines().enumerate() {
        let indent = if k == 0 { "" } else { "  " };
        for chunk in wrap(line, width.saturating_sub(indent.len()).max(4)) {
            let text = format!("{indent}{chunk}");
            out.push(if k == 0 { Line::from(text) } else { Line::from(text).dark_gray() });
        }
    }
    out
}

/// All of a column's item lines at `width` (for sizing the board).
fn board_lines(column: &modules::BoardColumn, width: usize) -> Vec<Line<'static>> {
    column.items.iter().flat_map(|i| item_lines(i, width)).collect()
}

/// Greedy word wrap; words longer than `width` are split.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = vec![String::new()];
    for word in text.split_whitespace() {
        let mut word: Vec<char> = word.chars().collect();
        loop {
            let line = lines.last_mut().unwrap();
            let used = line.chars().count();
            let space = usize::from(used > 0);
            if used + space + word.len() <= width {
                if space == 1 {
                    line.push(' ');
                }
                line.extend(word.iter());
                break;
            }
            if used > 0 {
                lines.push(String::new());
                continue;
            }
            // A word longer than the whole line: split it.
            let rest = word.split_off(width);
            line.extend(word.iter());
            word = rest;
            lines.push(String::new());
        }
    }
    if lines.last().is_some_and(|l| l.is_empty()) && lines.len() > 1 {
        lines.pop();
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::{context_exceeded, duration, progress_lines, wrap, Phase, Pulse};
    use std::time::{Duration, Instant};

    #[test]
    fn a_long_wait_is_named_by_what_it_waits_for() {
        let start = Instant::now();
        let label = |phase, secs| Pulse { phase, since: start }.label(start + Duration::from_secs(secs)).map(|(text, _)| text);
        assert_eq!(label(Phase::Queued, 4).as_deref(), Some("queued 4s"));
        assert_eq!(label(Phase::Prompt, 75).as_deref(), Some("reading prompt 1m 15s"));
        // Output arriving is plain "working"; a pause of 15s or more is called out.
        assert_eq!(label(Phase::Writing, 3), None);
        assert_eq!(label(Phase::Writing, 40).as_deref(), Some("no output for 40s"));
        let style = |phase, secs| Pulse { phase, since: start }.label(start + Duration::from_secs(secs)).unwrap().1;
        assert_eq!(style(Phase::Writing, 40), ratatui::style::Style::new().yellow());
        assert_eq!(style(Phase::Writing, 300), ratatui::style::Style::new().red());
    }

    #[test]
    fn context_errors_are_recognized() {
        assert!(context_exceeded(r#"server error: {"code":500,"message":"Context size has been exceeded.","type":"server_error"}"#));
        assert!(context_exceeded(r#"HTTP 400: {"error":{"type":"exceed_context_size_error"}}"#));
        assert!(context_exceeded("This model's maximum context length is 8192 tokens"));
        assert!(!context_exceeded("HTTP 500: connection refused"));
    }
    use crate::modules::Progress;

    #[test]
    fn wrap_breaks_on_words_and_splits_long_ones() {
        assert_eq!(wrap("#1 Parse the --version flag", 12), ["#1 Parse the", "--version", "flag"]);
        assert_eq!(wrap("abcdefghij", 4), ["abcd", "efgh", "ij"]);
        assert_eq!(wrap("", 10), [""]);
    }

    #[test]
    fn progress_shows_points_and_completion() {
        let text = |done, total| {
            progress_lines(&Progress { done, total, unit: "story points".into(), started: None, finished: None }, 10, 0)
                .iter()
                .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
                .collect::<Vec<_>>()
        };
        assert_eq!(text(4, 8), ["4/8 story points · 50%", "█████░░░░░"]);
        assert_eq!(text(0, 0), ["no story points yet", "░░░░░░░░░░"]);
        assert_eq!(text(8, 8), ["✔ all 8 story points done", "██████████"]);
    }

    #[test]
    fn progress_shows_the_elapsed_time_above_the_points() {
        let text = |done, finished| {
            let p = Progress { done, total: 8, unit: "story points".into(), started: Some(1000), finished };
            progress_lines(&p, 4, 1000 + 754).iter().map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>()).collect::<Vec<_>>()
        };
        // Running: counts up to now.
        assert_eq!(text(4, None), ["⏱ 12m 34s", "4/8 story points · 50%", "██░░"]);
        // Complete: frozen at the finish.
        assert_eq!(text(8, Some(1000 + 3725)), ["⏱ took 1h 02m", "✔ all 8 story points done", "████"]);
        assert_eq!((duration(42), duration(60), duration(-5)), ("42s".into(), "1m 00s".into(), "0s".into()));
    }
}
