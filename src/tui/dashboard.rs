//! The usage dashboard (ctrl+t cycles to it, or `/usage`): token usage since
//! launch, per conversation (main chat, compaction, each background agent,
//! each task) and per model. `Ledger` learns who owns a job when it's queued
//! (`App::track`) and adds up its `usage` when it finishes (`App::apply`).

use super::*;
use crate::config::Price;

/// Whose request it was.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum Source {
    Chat,
    Compaction,
    /// Choosing the system prompt (`gauntlet.prompts.router`).
    Router,
    Agent(String),
    Task(String),
}

/// Usage added up over a source's finished requests on one model.
#[derive(Debug, Clone, Default)]
pub(super) struct Tally {
    pub requests: u64,
    pub failed: u64,
    pub prompt: u64,
    pub completion: u64,
    pub total: u64,
    pub time: Duration,
    /// USD, from the model's `price`.
    pub cost: f64,
    /// Finished requests on models without a `price`.
    pub unpriced: u64,
}

impl Tally {
    fn add(&mut self, other: &Tally) {
        self.requests += other.requests;
        self.failed += other.failed;
        self.prompt += other.prompt;
        self.completion += other.completion;
        self.total += other.total;
        self.time += other.time;
        self.cost += other.cost;
        self.unpriced += other.unpriced;
    }
}

#[derive(Default)]
pub(super) struct Ledger {
    /// Queued or running jobs: id → ((source, model name), price).
    owners: HashMap<u64, ((Source, String), Option<Price>)>,
    /// (source, model name) → tally, in order of first use.
    rows: Vec<((Source, String), Tally)>,
}

impl Ledger {
    pub(super) fn track(&mut self, id: u64, source: Source, model: &str, price: Option<Price>) {
        self.owners.insert(id, ((source, model.to_string()), price));
    }

    /// A job finished (or failed): count it against its owner.
    pub(super) fn finished(&mut self, id: u64, result: &Result<Outcome, String>) {
        let Some((key, price)) = self.owners.remove(&id) else { return };
        let tally = match self.rows.iter_mut().find(|(k, _)| *k == key) {
            Some((_, t)) => t,
            None => {
                self.rows.push((key, Tally::default()));
                &mut self.rows.last_mut().unwrap().1
            }
        };
        match result {
            Ok(outcome) => {
                tally.requests += 1;
                tally.time += outcome.elapsed;
                if let Some(u) = &outcome.usage {
                    tally.prompt += u.prompt;
                    tally.completion += u.completion;
                    tally.total += u.total;
                    // Priced per request: a long-context tier depends on its prompt.
                    match &price {
                        Some(p) => tally.cost += p.cost(u),
                        None => tally.unpriced += 1,
                    }
                }
            }
            // A cancelled request isn't a failure, but it isn't billed in full either.
            Err(e) if e == client::CANCELLED => {}
            Err(_) => tally.failed += 1,
        }
    }

    /// An agent's usage since launch, over all its models (and any earlier
    /// agent of that name).
    pub(super) fn agent(&self, name: &str) -> modules::AgentUsage {
        let t = Ledger::sum(self.rows.iter().filter(|((s, _), _)| matches!(s, Source::Agent(n) if n == name)).map(|(_, t)| t));
        modules::AgentUsage { requests: t.requests, failed: t.failed, prompt: t.prompt, completion: t.completion, cost: t.cost, unpriced: t.unpriced }
    }

    fn sum<'a>(rows: impl Iterator<Item = &'a Tally>) -> Tally {
        let mut total = Tally::default();
        rows.for_each(|t| total.add(t));
        total
    }
}

/// One table row: label, model, tally, and the live context size if known.
struct Row {
    label: String,
    model: String,
    tally: Tally,
    context: Option<u64>,
    style: Style,
}

impl App {
    /// ctrl+t: chat → team (when there are agents) → tasks → usage → chat.
    pub(super) fn next_view(&mut self) {
        self.view = match self.view {
            View::Chat if !self.agents.is_empty() => View::Team,
            View::Chat | View::Team => View::Tasks,
            View::Tasks => View::Usage,
            View::Usage => View::Chat,
        };
    }

    /// Remember who a queued job (sent to `target`) belongs to, for the dashboard.
    pub(super) fn track(&mut self, id: u64, source: Source, target: usize) {
        let t = &self.config.targets[target];
        let (model, price) = (t.name.clone(), t.price.clone());
        self.usage.track(id, source, &model, price);
    }

    pub(super) fn dashboard_key(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('q') => return true,
            // ctrl+c quits only from the chat (with an empty prompt).
            KeyCode::Esc | KeyCode::Char('i') => self.view = View::Chat,
            KeyCode::Char('c') if ctrl => self.view = View::Chat,
            KeyCode::Char('t') if ctrl => self.next_view(),
            KeyCode::Char('j') | KeyCode::Down => self.usage_scroll = self.usage_scroll.saturating_add(1),
            KeyCode::Char('k') | KeyCode::Up => self.usage_scroll = self.usage_scroll.saturating_sub(1),
            KeyCode::PageDown => self.usage_scroll = self.usage_scroll.saturating_add(10),
            KeyCode::PageUp => self.usage_scroll = self.usage_scroll.saturating_sub(10),
            KeyCode::Char('g') | KeyCode::Home => self.usage_scroll = 0,
            _ => {}
        }
        false
    }

    pub(super) fn draw_dashboard(&mut self, frame: &mut Frame) {
        let [body, footer] = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(frame.area());
        let rows = &self.usage.rows;
        let of = |pick: fn(&Source) -> bool| rows.iter().filter(move |((s, _), _)| pick(s));

        let mut lines = vec![header_line()];
        let section = |lines: &mut Vec<Line>, title: &str, items: Vec<Row>, total_label: Option<&str>| {
            lines.push(Line::default());
            lines.push(Line::from(title.to_string()).bold().cyan());
            if items.is_empty() {
                lines.push(Line::from("  nothing yet").dark_gray());
                return;
            }
            let total = Ledger::sum(items.iter().map(|r| &r.tally));
            for row in &items {
                lines.push(row_line(row));
            }
            if let Some(label) = total_label.filter(|_| items.len() > 1) {
                lines.push(row_line(&Row { label: label.into(), model: String::new(), tally: total, context: None, style: Style::new().bold() }));
            }
        };

        // Main chat: its replies and compactions, per model.
        let main: Vec<Row> = of(|s| matches!(s, Source::Chat | Source::Compaction | Source::Router))
            .map(|((s, m), t)| Row {
                label: match s { Source::Chat => "chat".into(), Source::Router => "prompt router".into(), _ => "compaction".into() },
                model: m.clone(),
                tally: t.clone(),
                context: (*s == Source::Chat && *m == self.config.targets[self.target].name).then_some(self.chat.context_tokens).flatten(),
                style: Style::new(),
            })
            .collect();
        section(&mut lines, "Main chat", main, Some("  chat total"));

        // Background agents (a /team), with their live status and context.
        let mut team: Vec<Row> = of(|s| matches!(s, Source::Agent(_)))
            .map(|((s, m), t)| {
                let Source::Agent(name) = s else { unreachable!() };
                let live = self.agents.iter().find(|a| a.name == *name);
                let status = live.map_or("gone", |a| a.status());
                let style = match status {
                    "working" => Style::new().yellow(),
                    "idle" => Style::new().green(),
                    _ => Style::new().dark_gray(),
                };
                Row { label: format!("{name} ({status})"), model: m.clone(), tally: t.clone(), context: live.and_then(|a| a.chat.context_tokens), style }
            })
            .collect();
        // Agents that haven't finished a request yet still get a row.
        for a in &self.agents {
            if !team.iter().any(|r| r.label.starts_with(&format!("{} (", a.name))) {
                team.push(Row { label: format!("{} ({})", a.name, a.status()), model: String::new(), tally: Tally::default(), context: None, style: Style::new().dark_gray() });
            }
        }
        section(&mut lines, "Team (background agents)", team, Some("  team total"));

        let tasks: Vec<Row> = of(|s| matches!(s, Source::Task(_)))
            .map(|((s, m), t)| {
                let Source::Task(name) = s else { unreachable!() };
                Row { label: name.clone(), model: m.clone(), tally: t.clone(), context: None, style: Style::new() }
            })
            .collect();
        section(&mut lines, "Tasks", tasks, Some("  tasks total"));

        // Per model, across everything.
        let mut models: Vec<Row> = Vec::new();
        for ((_, m), t) in rows {
            match models.iter_mut().find(|r| r.model == *m) {
                Some(r) => r.tally.add(t),
                None => models.push(Row { label: m.clone(), model: m.clone(), tally: t.clone(), context: None, style: Style::new() }),
            }
        }
        models.iter_mut().for_each(|r| r.model.clear());
        section(&mut lines, "By model", models, Some("  all"));

        let total = Ledger::sum(rows.iter().map(|(_, t)| t));
        let title = Line::from(vec![
            " usage since launch ".bold(),
            format!("{} tokens · {} requests ", short_count(total.total), total.requests).dark_gray(),
            format!("{} ", money(&total)).green().bold(),
        ]);
        let max = (lines.len() as u16).saturating_sub(body.height.saturating_sub(2));
        self.usage_scroll = self.usage_scroll.min(max);
        frame.render_widget(Paragraph::new(lines).block(Block::bordered().title(title)).scroll((self.usage_scroll, 0)), body);

        let keys = [("esc", "chat"), ("j/k", "scroll"), ("ctrl+t", "chat"), ("q", "quit")];
        let spans: Vec<Span> = keys.iter().flat_map(|(k, v)| [format!(" {k} ").black().on_cyan(), format!(" {v} ").into()]).collect();
        frame.render_widget(Line::from(spans), footer);
    }
}

const LABEL: usize = 28;
const MODEL: usize = 18;

fn header_line() -> Line<'static> {
    Line::from(format!(
        "  {:<LABEL$} {:<MODEL$} {:>5} {:>8} {:>8} {:>8} {:>9} {:>8} {:>7}",
        "", "model", "reqs", "prompt", "output", "total", "cost", "context", "time"
    ))
    .dark_gray()
}

fn row_line(row: &Row) -> Line<'static> {
    let t = &row.tally;
    let reqs = if t.failed > 0 { format!("{}+{}✗", t.requests, t.failed) } else { t.requests.to_string() };
    let label = truncate(&row.label, LABEL);
    let model = truncate(&row.model, MODEL);
    let context = row.context.map_or("–".to_string(), short_count);
    let time = if t.time.is_zero() { "–".to_string() } else { short_duration(t.time) };
    Line::from(vec![
        Span::styled(format!("  {label:<LABEL$}"), row.style),
        format!(" {model:<MODEL$}").dark_gray(),
        format!(" {reqs:>5} {:>8} {:>8}", short_count(t.prompt), short_count(t.completion)).into(),
        format!(" {:>8}", short_count(t.total)).bold(),
        format!(" {:>9}", money(t)).green(),
        format!(" {context:>8} {time:>7}").dark_gray(),
    ])
}

/// The cost so far: "–" when none of the requests had a price, and a
/// trailing "+" when only some did (the rest aren't counted).
fn money(t: &Tally) -> String {
    let priced = t.requests.saturating_sub(t.unpriced);
    if priced == 0 {
        return "–".into();
    }
    let amount = match t.cost {
        c if c < 0.01 => format!("${c:.4}"),
        c if c < 1000.0 => format!("${c:.2}"),
        c => format!("${c:.0}"),
    };
    if t.unpriced > 0 { format!("{amount}+") } else { amount }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max - 1).collect();
    out.push('…');
    out
}

fn short_duration(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..=59 => format!("{:.1}s", d.as_secs_f64()),
        60..=3599 => format!("{}m{:02}s", s / 60, s % 60),
        _ => format!("{}h{:02}m", s / 3600, s % 3600 / 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::Usage;

    fn reply(prompt: u64, completion: u64) -> Result<Outcome, String> {
        Ok(Outcome { usage: Some(Usage { prompt, completion, total: prompt + completion }), elapsed: Duration::from_secs(2), ..Outcome::default() })
    }

    #[test]
    fn ledger_adds_up_per_source_and_model() {
        let mut ledger = Ledger::default();
        ledger.track(1, Source::Chat, "qwen", None);
        ledger.track(2, Source::Agent("tester".into()), "qwen", None);
        ledger.track(3, Source::Chat, "qwen", None);
        ledger.track(4, Source::Chat, "sonnet-5", Some(Price { input: 2.0, output: 10.0, long: None }));
        ledger.track(5, Source::Agent("tester".into()), "qwen", None);
        ledger.track(6, Source::Agent("tester".into()), "qwen", None);
        ledger.finished(1, &reply(100, 10));
        ledger.finished(2, &reply(50, 5));
        ledger.finished(3, &reply(200, 20));
        ledger.finished(4, &reply(7, 3));
        ledger.finished(5, &Err("HTTP 500".into()));
        ledger.finished(6, &Err(client::CANCELLED.into()));
        // Unknown ids (e.g. finished twice) are ignored.
        ledger.finished(1, &reply(999, 999));

        let get = |s: Source, m: &str| ledger.rows.iter().find(|(k, _)| *k == (s.clone(), m.to_string())).map(|(_, t)| t.clone()).unwrap();
        let chat = get(Source::Chat, "qwen");
        assert_eq!((chat.requests, chat.prompt, chat.completion, chat.total), (2, 300, 30, 330));
        assert_eq!(chat.time, Duration::from_secs(4));
        assert_eq!(get(Source::Chat, "sonnet-5").total, 10);
        // 7 prompt × $2/M + 3 output × $10/M; unpriced models count as unpriced.
        assert!((get(Source::Chat, "sonnet-5").cost - 0.000044).abs() < 1e-12);
        assert_eq!((chat.cost, chat.unpriced), (0.0, 2));
        assert_eq!(money(&get(Source::Chat, "sonnet-5")), "$0.0000");
        assert_eq!(money(&chat), "–");
        // A failure counts as failed; a cancel counts as nothing.
        let tester = get(Source::Agent("tester".into()), "qwen");
        assert_eq!((tester.requests, tester.failed, tester.total), (1, 1, 55));
        // Rows keep the order of first use.
        let order: Vec<_> = ledger.rows.iter().map(|((s, m), _)| (s.clone(), m.as_str())).collect();
        assert_eq!(order, [(Source::Chat, "qwen"), (Source::Agent("tester".into()), "qwen"), (Source::Chat, "sonnet-5")]);
        assert_eq!(Ledger::sum(ledger.rows.iter().map(|(_, t)| t)).total, 395);
        assert!(ledger.owners.is_empty());
    }

    #[test]
    fn long_context_tier_and_money() {
        let p = Price { input: 2.0, output: 10.0, long: Some((272_000, 4.0, 15.0)) };
        let short = Usage { prompt: 100_000, completion: 10_000, total: 110_000 };
        let long = Usage { prompt: 300_000, completion: 10_000, total: 310_000 };
        assert!((p.cost(&short) - 0.3).abs() < 1e-9); // 0.2 + 0.1
        assert!((p.cost(&long) - 1.35).abs() < 1e-9); // 1.2 + 0.15
        let some = Tally { requests: 3, unpriced: 1, cost: 1.5, ..Tally::default() };
        assert_eq!(money(&some), "$1.50+");
        assert_eq!(money(&Tally { requests: 1, cost: 1234.4, ..Tally::default() }), "$1234");
    }

    #[test]
    fn durations_and_labels_are_short() {
        assert_eq!(short_duration(Duration::from_millis(2500)), "2.5s");
        assert_eq!(short_duration(Duration::from_secs(125)), "2m05s");
        assert_eq!(short_duration(Duration::from_secs(7322)), "2h02m");
        assert_eq!(truncate("abcdef", 4), "abc…");
        assert_eq!(truncate("abc", 4), "abc");
    }
}
