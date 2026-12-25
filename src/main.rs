mod agent;
mod chat;
mod check;
mod client;
mod config;
mod convo;
mod input;
mod isolate;
mod memory;
mod modules;
mod overlay;
mod permissions;
mod podman;
mod proxy;
mod remote;
mod report;
mod results;
mod sandbox;
mod session;
mod setup;
mod stats;
mod tui;
mod vm;

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};

use check::TaskVerdict;
use client::Delta;
use convo::Conversation;
use results::Recorder;

const USAGE: &str = "usage: gauntlet [--plain | --continue] [CONFIG]  (default CONFIG: ./gauntlet.lua, else ~/.gauntlet/gauntlet.lua)
         --continue, -c   resume the most recent chat session in this directory
       gauntlet report [--by model|session] [--all] [--md] [PATH...]";

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e}");
        std::process::exit(2);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    // ---- CLI ------------------------------------------------------------
    let args: Vec<String> = std::env::args().skip(1).collect();
    // The agent's bash commands re-enter here to be sandboxed (never returns).
    if args.first().is_some_and(|a| a == sandbox::HELPER) {
        sandbox::helper(&args[1..]);
    }
    // Inside the micro-VM: run the agent's commands.
    if args.first().is_some_and(|a| a == "__vm-agent") {
        vm::agent(&args[1..]);
    }
    if args.first().is_some_and(|a| a == "report") {
        return report::run(&args[1..]);
    }
    let mut plain = false;
    let mut resume = false;
    let mut config_path = None;
    for arg in args {
        match arg.as_str() {
            "--plain" => plain = true,
            "--continue" | "-c" => resume = true,
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            _ if arg.starts_with('-') => return Err(format!("unknown flag {arg}\n{USAGE}").into()),
            _ => config_path = Some(PathBuf::from(arg)),
        }
    }
    let config_path = match config_path {
        Some(path) => path,
        None => setup::default_config()?,
    };

    // The TUI also applies this directory's sandbox settings (/init-sandbox);
    // --plain runs tasks only, which never use the agent.
    let sandbox = (!plain)
        .then(|| std::env::current_dir().and_then(|d| d.canonicalize()).ok())
        .flatten()
        .and_then(|cwd| session::dir(&cwd))
        .map(|dir| session::sandbox_config(&dir));
    let config = match &sandbox {
        Some(file) => config::load_with(&config_path, &[file]),
        None => config::load(&config_path),
    }?;

    if plain {
        let all_ok = run_plain(&config_path, &config)?;
        if !all_ok {
            std::process::exit(1);
        }
        Ok(())
    } else {
        tui::run(config_path, config, resume)
    }
}

/// Non-interactive mode: run every task on every model (model by model, to
/// keep model swaps down), streaming replies to stdout. Returns false if any
/// task failed or errored on any model.
fn run_plain(config_path: &Path, config: &config::Config) -> Result<bool, Box<dyn std::error::Error>> {
    let mut recorder = Recorder::new(config_path, config);
    println!("[gauntlet] config : {}", config_path.display());
    for t in &config.targets {
        println!("[gauntlet] model  : {} ({} @ {})", t.name, t.model, t.server);
    }
    println!("[gauntlet] tasks  : {}", config.tasks.len());

    if config.tasks.is_empty() {
        eprintln!("[gauntlet] no tasks defined — nothing to do");
        return Ok(true);
    }

    let several = config.targets.len() > 1;
    let (mut passed, mut failed, mut errors, mut unchecked) = (0, 0, 0, 0);
    // cells[task][target], for the summary table.
    let mut cells: Vec<Vec<Option<report::Cell>>> =
        config.tasks.iter().map(|_| config.targets.iter().map(|_| None).collect()).collect();
    for (ti, target) in config.targets.iter().enumerate() {
        if several {
            println!("\n##### model '{}' #####", target.name);
        }
        for (k, task) in config.tasks.iter().enumerate().filter(|(_, t)| t.targets.contains(&ti)) {
            println!("\n=== task '{}' ===", task.name);
            for m in &task.request.messages {
                println!("{:<7}: {}", m["role"].as_str().unwrap_or("?"), m["content"].as_str().unwrap_or(""));
            }

            let mut verdicts = Vec::new();
            let mut outcomes = Vec::new();
            for run in 0..task.runs as usize {
                if task.runs > 1 {
                    println!("--- run {}/{} ---", run + 1, task.runs);
                }
                let (convo, result) = run_once(target, &config.lua, task);
                let (outcome, checks, error) = match result {
                    Ok(outcome) => {
                        let checks = check::evaluate(&config.lua, &task.expect, &outcome);
                        for r in &checks {
                            let mark = if r.ok { "✓" } else { "✗" };
                            match &r.detail {
                                Some(d) => println!("check  : {mark} {} — {d}", r.label),
                                None => println!("check  : {mark} {}", r.label),
                            }
                        }
                        verdicts.push(Some(check::verdict(&checks)));
                        (Some(outcome), checks, None)
                    }
                    Err(e) => {
                        println!("error  : {e}");
                        verdicts.push(None);
                        (None, Vec::new(), Some(e))
                    }
                };
                if let Err(e) = recorder.record(target, task, run, &convo, outcome.as_ref(), &checks, error.as_deref()) {
                    eprintln!("[gauntlet] {e}");
                }
                outcomes.extend(outcome);
            }

            let verdict = check::task_verdict(&verdicts, task.min_pass);
            if task.runs > 1 {
                let ok = verdicts.iter().filter(|v| **v == Some(check::Verdict::Pass)).count();
                let errs = verdicts.iter().filter(|v| v.is_none()).count();
                if !task.expect.is_empty() {
                    println!("runs   : {ok}/{} passed, {errs} errors (min_pass {:.0}%)", task.runs, task.min_pass * 100.0);
                }
                println!("spread : {} (min/med/max)", stats::summarize(outcomes.iter()).line());
            }
            println!("result : {}", format!("{verdict:?}").to_uppercase());
            match verdict {
                TaskVerdict::Pass => passed += 1,
                TaskVerdict::Fail => failed += 1,
                TaskVerdict::Error => errors += 1,
                TaskVerdict::Unchecked => unchecked += 1,
            }
            cells[k][ti] = Some(report::Cell::new(
                &verdicts,
                task.min_pass,
                outcomes.iter().map(|o| o.elapsed.as_secs_f64()).collect(),
                outcomes.iter().filter_map(|o| o.tokens_per_sec).collect(),
            ));
        }
    }

    if several {
        let table = report::Table {
            columns: config.targets.iter().map(|t| t.name.clone()).collect(),
            rows: config
                .tasks
                .iter()
                .zip(cells)
                .map(|(task, cells)| report::Row { task: task.name.clone(), cells, changed: false })
                .collect(),
        };
        println!("\n{}", table.render(report::Format::Text { color: std::io::stdout().is_terminal() }));
    }
    let what = if several { "task/model pairs" } else { "tasks" };
    println!("\n[gauntlet] {what}: {passed} passed, {failed} failed, {errors} errors, {unchecked} unchecked");
    if let Some(path) = recorder.path().filter(|p| p.exists()) {
        println!("[gauntlet] results: {}", path.display());
    }
    Ok(failed == 0 && errors == 0)
}

/// One run: as many turns as tool handlers keep it going, streamed to
/// stdout. Returns the transcript and the merged outcome.
fn run_once(target: &config::Target, lua: &mlua::Lua, task: &config::Task) -> (Conversation, Result<client::Outcome, String>) {
    let tty = std::io::stdout().is_terminal();
    let mut convo = Conversation::new(task);
    loop {
        print!("reply  : ");
        // Reasoning is shown dimmed on a terminal and omitted otherwise.
        let mut last = Delta::Content;
        let result = client::complete(&target.server, &target.model, &target.access, &convo.request(task), None, |kind, text| {
            if kind == Delta::Reasoning && !tty {
                return true;
            }
            if tty && kind != last {
                print!("{}", if kind == Delta::Reasoning { "\x1b[2m" } else { "\x1b[0m\n" });
                last = kind;
            }
            print!("{text}");
            let _ = std::io::stdout().flush();
            true
        });
        if tty && last == Delta::Reasoning {
            print!("\x1b[0m");
        }
        println!();

        let outcome = match result {
            Ok(o) => o,
            Err(e) => return (convo, Err(e)),
        };
        print_stats(&outcome);
        let more = convo.advance(lua, task, outcome);
        let turn = convo.turns.last().expect("just pushed");
        for (call, result) in turn.outcome.tool_calls.iter().zip(&turn.results) {
            println!("tool   : {}({}) → {}", call.name, call.arguments, result.as_deref().unwrap_or("(no handler)"));
        }
        if !more {
            if let Some(why) = convo.stopped {
                println!("stop   : {why}");
            }
            let outcome = convo.outcome();
            return (convo, Ok(outcome));
        }
    }
}

fn print_stats(outcome: &client::Outcome) {
    print!("finish : {}  time {:.2}s", outcome.finish, outcome.elapsed.as_secs_f32());
    if let Some(t) = outcome.ttft {
        print!("  ttft {:.2}s", t.as_secs_f32());
    }
    if let Some(tps) = outcome.tokens_per_sec {
        print!("  {tps:.1} tok/s");
    }
    if let Some(u) = &outcome.usage {
        print!("  tokens {}/{}/{}", u.prompt, u.completion, u.total);
    }
    println!();
}
