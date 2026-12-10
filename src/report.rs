//! Task × column summary tables, rendered as aligned text or Markdown.
//! `gauntlet report` builds them from results JSONL files; `--plain` builds
//! one from the session it just ran when testing several models.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::check::{self, TaskVerdict, Verdict};
use crate::stats::Spread;

/// One task on one model (or session): its runs rolled up.
pub struct Cell {
    pub verdict: TaskVerdict,
    pub passed: usize,
    pub total: usize,
    pub elapsed: Option<f64>,
    pub tokens_per_sec: Option<f64>,
}

impl Cell {
    /// `verdicts`: one per run, `None` for errored runs. Medians are taken
    /// over the given samples.
    pub fn new(verdicts: &[Option<Verdict>], min_pass: f64, elapsed: Vec<f64>, tps: Vec<f64>) -> Cell {
        Cell {
            verdict: check::task_verdict(verdicts, min_pass),
            passed: verdicts.iter().filter(|v| **v == Some(Verdict::Pass)).count(),
            total: verdicts.len(),
            elapsed: Spread::of(elapsed).map(|s| s.median),
            tokens_per_sec: Spread::of(tps).map(|s| s.median),
        }
    }

    fn summary(&self) -> String {
        match self.verdict {
            TaskVerdict::Unchecked => format!("{} run{}", self.total, if self.total == 1 { "" } else { "s" }),
            _ => format!("{}/{}", self.passed, self.total),
        }
    }

    fn stats(&self) -> String {
        let mut parts = Vec::new();
        if let Some(e) = self.elapsed {
            parts.push(format!("{e:.1}s"));
        }
        if let Some(t) = self.tokens_per_sec {
            parts.push(format!("{t:.0}t/s"));
        }
        parts.join(" ")
    }
}

pub struct Row {
    pub task: String,
    pub cells: Vec<Option<Cell>>,
    /// The task's definition differs between columns (fingerprints).
    pub changed: bool,
}

pub struct Table {
    pub columns: Vec<String>,
    pub rows: Vec<Row>,
}

#[derive(Clone, Copy)]
pub enum Format {
    Text { color: bool },
    Markdown,
}

fn icon(v: TaskVerdict) -> (&'static str, &'static str) {
    match v {
        TaskVerdict::Pass => ("✓", "32"),
        TaskVerdict::Fail => ("✗", "31"),
        TaskVerdict::Error => ("!", "35"),
        TaskVerdict::Unchecked => ("●", "34"),
    }
}

impl Table {
    pub fn render(&self, format: Format) -> String {
        let color = matches!(format, Format::Text { color: true });
        let paint = |s: String, code: &str| if color { format!("\x1b[{code}m{s}\x1b[0m") } else { s };
        // (plain text for width, rendered text)
        let cell_text = |cell: &Option<Cell>| -> (String, String) {
            let Some(c) = cell else { return ("–".into(), paint("–".into(), "2")) };
            let (mark, code) = icon(c.verdict);
            let head = format!("{mark} {}", c.summary());
            let stats = c.stats();
            let plain = if stats.is_empty() { head.clone() } else { format!("{head}  {stats}") };
            let shown = if stats.is_empty() { paint(head, code) } else { format!("{}  {}", paint(head, code), paint(stats, "2")) };
            (plain, shown)
        };

        let mut header = vec!["task".to_string()];
        header.extend(self.columns.iter().cloned());
        let mut body: Vec<Vec<(String, String)>> = self
            .rows
            .iter()
            .map(|row| {
                let name = if row.changed { format!("{}*", row.task) } else { row.task.clone() };
                std::iter::once((name.clone(), name)).chain(row.cells.iter().map(cell_text)).collect()
            })
            .collect();
        let mut footer = vec![("passed".to_string(), "passed".to_string())];
        for c in 0..self.columns.len() {
            let cells: Vec<&Cell> = self.rows.iter().filter_map(|r| r.cells[c].as_ref()).collect();
            let pass = cells.iter().filter(|c| c.verdict == TaskVerdict::Pass).count();
            let checked = cells.iter().filter(|c| c.verdict != TaskVerdict::Unchecked).count();
            let text = format!("{pass}/{checked}");
            footer.push((text.clone(), paint(text, "1")));
        }
        body.push(footer);

        let mut out = String::new();
        match format {
            Format::Markdown => {
                out += &format!("| {} |\n", header.join(" | "));
                out += &format!("|{}\n", "---|".repeat(header.len()));
                for row in &body {
                    let cells: Vec<String> = row.iter().map(|(plain, _)| plain.replace('|', "\\|")).collect();
                    out += &format!("| {} |\n", cells.join(" | "));
                }
            }
            Format::Text { .. } => {
                let width = |s: &str| s.chars().count();
                let mut widths: Vec<usize> = header.iter().map(|h| width(h)).collect();
                for row in &body {
                    for (w, (plain, _)) in widths.iter_mut().zip(row) {
                        *w = (*w).max(width(plain));
                    }
                }
                let line = |cells: Vec<(String, String)>| -> String {
                    let parts: Vec<String> = cells
                        .iter()
                        .zip(&widths)
                        .map(|((plain, shown), w)| format!("{shown}{}", " ".repeat(w - width(plain))))
                        .collect();
                    parts.join("   ").trim_end().to_string() + "\n"
                };
                out += &line(header.iter().map(|h| (h.clone(), paint(h.clone(), "1"))).collect());
                let footer = body.pop().expect("footer pushed above");
                for row in body {
                    out += &line(row);
                }
                out += &paint("─".repeat(widths.iter().sum::<usize>() + 3 * (widths.len() - 1)), "2");
                out += "\n";
                out += &line(footer);
            }
        }
        if self.rows.iter().any(|r| r.changed) {
            out += "\n* task definition differs between columns\n";
        }
        out
    }
}

// ---- gauntlet report ------------------------------------------------------

pub const USAGE: &str = "usage: gauntlet report [--by model|session] [--all] [--md] [PATH...]
  PATH      results .jsonl files or directories of them (default: results)
  --by      columns are models (default) or sessions
  --all     with --by model: pool every session instead of the latest per model
  --md      Markdown table";

/// One `"type": "run"` record, reduced to what the report needs.
struct Record {
    task: String,
    session: String,
    target: String,
    fingerprint: String,
    verdict: Option<Verdict>,
    min_pass: f64,
    elapsed: Option<f64>,
    tokens_per_sec: Option<f64>,
}

pub fn run(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let (mut by_session, mut all, mut md, mut paths) = (false, false, false, Vec::new());
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--all" => all = true,
            "--md" => md = true,
            "--by" => match args.next().map(String::as_str) {
                Some("model") => by_session = false,
                Some("session") => by_session = true,
                _ => return Err(format!("--by takes model or session\n{USAGE}").into()),
            },
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            a if a.starts_with('-') => return Err(format!("unknown flag {a}\n{USAGE}").into()),
            a => paths.push(PathBuf::from(a)),
        }
    }
    if paths.is_empty() {
        paths.push(PathBuf::from("results"));
    }

    let files = expand(&paths)?;
    let records = load(&files)?;
    if records.is_empty() {
        return Err(format!("no run records in {} file(s)", files.len()).into());
    }

    // Column per model, or per session (plus model when there are several).
    let several_targets = records.iter().any(|r| r.target != records[0].target);
    let column = |r: &Record| match (by_session, several_targets) {
        (false, _) => r.target.clone(),
        (true, false) => r.session.clone(),
        (true, true) => format!("{} {}", r.session, r.target),
    };

    // By model, only each (task, model)'s latest session counts unless --all.
    let mut latest: HashMap<(String, String), String> = HashMap::new();
    if !by_session && !all {
        for r in &records {
            let entry = latest.entry((r.task.clone(), column(r))).or_default();
            if r.session > *entry {
                *entry = r.session.clone();
            }
        }
    }
    let kept: Vec<&Record> = records
        .iter()
        .filter(|r| latest.get(&(r.task.clone(), column(r))).is_none_or(|s| *s == r.session))
        .collect();

    // Order by first appearance over all records (stable across --all and
    // latest-only), keeping only columns/tasks that have kept runs.
    let mut columns: Vec<String> = Vec::new();
    let mut tasks: Vec<String> = Vec::new();
    for r in &records {
        let c = column(r);
        if !columns.contains(&c) {
            columns.push(c);
        }
        if !tasks.contains(&r.task) {
            tasks.push(r.task.clone());
        }
    }
    if by_session {
        columns.sort();
    }

    let rows = tasks
        .iter()
        .map(|task| {
            let mine: Vec<&&Record> = kept.iter().filter(|r| r.task == *task).collect();
            let mut prints: Vec<&str> = mine.iter().map(|r| r.fingerprint.as_str()).collect();
            prints.sort();
            prints.dedup();
            let cells = columns
                .iter()
                .map(|c| {
                    let runs: Vec<&&&Record> = mine.iter().filter(|r| column(r) == *c).collect();
                    let last = runs.last()?;
                    Some(Cell::new(
                        &runs.iter().map(|r| r.verdict).collect::<Vec<_>>(),
                        last.min_pass,
                        runs.iter().filter_map(|r| r.elapsed).collect(),
                        runs.iter().filter_map(|r| r.tokens_per_sec).collect(),
                    ))
                })
                .collect();
            Row { task: task.clone(), cells, changed: prints.len() > 1 }
        })
        .collect();

    let scope = match (by_session, all) {
        (true, _) => "by session",
        (false, true) => "all sessions pooled",
        (false, false) => "latest session per task and model",
    };
    if !md {
        println!("{} runs from {} file(s), {scope}\n", kept.len(), files.len());
    }
    let format = if md {
        Format::Markdown
    } else {
        use std::io::IsTerminal;
        Format::Text { color: std::io::stdout().is_terminal() }
    };
    print!("{}", Table { columns, rows }.render(format));
    Ok(())
}

/// Files as given, directories expanded to their `*.jsonl` (sorted, which is
/// chronological for gauntlet's file names).
fn expand(paths: &[PathBuf]) -> Result<Vec<PathBuf>, Box<dyn std::error::Error>> {
    let mut files = Vec::new();
    for path in paths {
        if path.is_dir() {
            let mut found: Vec<PathBuf> = std::fs::read_dir(path)?
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
                .collect();
            found.sort();
            files.extend(found);
        } else if path.exists() {
            files.push(path.clone());
        } else {
            return Err(format!("{}: no such file or directory", path.display()).into());
        }
    }
    Ok(files)
}

fn load(files: &[PathBuf]) -> Result<Vec<Record>, Box<dyn std::error::Error>> {
    let mut records = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(file).map_err(|e| format!("{}: {e}", file.display()))?;
        for (n, line) in text.lines().enumerate().filter(|(_, l)| !l.trim().is_empty()) {
            let v: Value = serde_json::from_str(line).map_err(|e| format!("{}:{}: {e}", file.display(), n + 1))?;
            if v["type"] == "run" {
                records.push(record(&v, file));
            }
        }
    }
    Ok(records)
}

fn record(v: &Value, file: &Path) -> Record {
    let s = |k: &str| v[k].as_str().unwrap_or("").to_string();
    Record {
        task: s("task"),
        session: v["session"].as_str().map_or_else(|| file.display().to_string(), str::to_string),
        // Older records have no target name.
        target: v["target"].as_str().or(v["model"].as_str()).unwrap_or("?").to_string(),
        fingerprint: s("fingerprint"),
        verdict: match v["verdict"].as_str() {
            Some("pass") => Some(Verdict::Pass),
            Some("fail") => Some(Verdict::Fail),
            Some("unchecked") => Some(Verdict::Unchecked),
            _ => None,
        },
        min_pass: v["min_pass"].as_f64().unwrap_or(1.0),
        elapsed: v["elapsed"].as_f64(),
        tokens_per_sec: v["tokens_per_sec"].as_f64(),
    }
}
