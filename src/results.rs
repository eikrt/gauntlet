//! Append-only JSONL log of every finished run, one file per session:
//! `<results dir>/<config stem>-<UTC timestamp>.jsonl`. The first line is a
//! `"type": "session"` header; each run is a self-contained `"type": "run"`
//! record (model, request, transcript, outcome, checks, verdict).

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::check::{self, CheckResult};
use crate::client::Outcome;
use crate::config::{Config, Target, Task};
use crate::convo::Conversation;

pub struct Recorder {
    config_path: PathBuf,
    started: String,
    /// Target file; `None` when results are disabled.
    path: Option<PathBuf>,
    /// Opened lazily on the first record.
    file: Option<File>,
}

impl Recorder {
    pub fn new(config_path: &Path, config: &Config) -> Self {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        let stem = config_path.file_stem().map_or("gauntlet".into(), |s| s.to_string_lossy());
        let compact = utc(now).replace(['-', ':'], "").replace('T', "-").trim_end_matches('Z').to_string();
        Recorder {
            config_path: config_path.to_path_buf(),
            started: utc(now),
            path: config.results.as_ref().map(|dir| dir.join(format!("{stem}-{compact}.jsonl"))),
            file: None,
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Append one run. `run` is 0-based; `error` is set for failed requests.
    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &mut self,
        target: &Target,
        task: &Task,
        run: usize,
        convo: &Conversation,
        outcome: Option<&Outcome>,
        checks: &[CheckResult],
        error: Option<&str>,
    ) -> Result<(), String> {
        let Some(path) = &self.path else { return Ok(()) };
        if self.file.is_none() {
            let open = || -> std::io::Result<File> {
                if let Some(dir) = path.parent() {
                    fs::create_dir_all(dir)?;
                }
                let mut file = File::options().create(true).append(true).open(path)?;
                let header = json!({
                    "type": "session",
                    "started": self.started,
                    "config": self.config_path.display().to_string(),
                    "gauntlet": env!("CARGO_PKG_VERSION"),
                });
                writeln!(file, "{header}")?;
                Ok(file)
            };
            self.file = Some(open().map_err(|e| format!("cannot write {}: {e}", path.display()))?);
        }

        let verdict = match error {
            Some(_) => "error".to_string(),
            None => format!("{:?}", check::verdict(checks)).to_lowercase(),
        };
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        let mut record = json!({
            "type": "run",
            "ts": utc(now),
            "session": self.started,
            "task": task.name,
            "fingerprint": format!("{:016x}", fnv1a(task.fingerprint().as_bytes())),
            "run": run + 1,
            "runs": task.runs,
            "min_pass": task.min_pass,
            "target": target.name,
            "server": target.server,
            "model": target.model,
            "max_tokens": task.request.max_tokens,
            "temperature": task.request.temperature,
            "tools": task.tools.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
            "messages": convo.messages,
            "error": error,
            "checks": checks.iter().map(|c| json!({ "label": c.label, "ok": c.ok, "detail": c.detail })).collect::<Vec<_>>(),
            "verdict": verdict,
        });
        if let Some(o) = outcome {
            let fields = json!({
                "reply": o.content,
                "reasoning": o.reasoning,
                "tool_calls": o.tool_calls.iter().map(|c| json!({ "name": c.name, "arguments": c.arguments, "result": c.result })).collect::<Vec<_>>(),
                "finish": o.finish,
                "turns": o.turns,
                "usage": o.usage.as_ref().map(|u| json!({ "prompt": u.prompt, "completion": u.completion, "total": u.total })),
                "elapsed": o.elapsed.as_secs_f64(),
                "ttft": o.ttft.map(|d| d.as_secs_f64()),
                "tokens_per_sec": o.tokens_per_sec,
            });
            if let (Value::Object(r), Value::Object(f)) = (&mut record, fields) {
                r.extend(f);
            }
        }
        let file = self.file.as_mut().expect("opened above");
        writeln!(file, "{record}").map_err(|e| format!("cannot write {}: {e}", path.display()))
    }
}

/// Stable 64-bit hash (std's hasher is not stable across Rust versions).
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325, |h, b| (h ^ *b as u64).wrapping_mul(0x100000001b3))
}

/// `YYYY-MM-DDTHH:MM:SSZ` for a UNIX timestamp (civil-from-days algorithm).
fn utc(secs: u64) -> String {
    let (days, rem) = ((secs / 86400) as i64, secs % 86400);
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}
