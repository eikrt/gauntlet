//! Chat session persistence: each conversation is a JSON file under
//! `$XDG_DATA_HOME/gauntlet/sessions/<working dir>/<id>.json` (default
//! `~/.local/share/...`), rewritten atomically whenever the conversation
//! changes. Sessions live outside the project, so the (sandboxed) agent
//! can't edit its own history, and they don't end up in the repo.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

pub struct Session {
    pub id: String,
    started: u64,
    path: PathBuf,
}

/// A saved session, for listing.
pub struct Summary {
    pub id: String,
    pub path: PathBuf,
    pub title: String,
    pub messages: usize,
    pub updated: u64,
}

/// A loaded session.
pub struct Loaded {
    pub session: Session,
    pub messages: Vec<Value>,
    /// Model (target name) the session last used.
    pub model: Option<String>,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

/// The sessions directory for `cwd`, or `None` without a home directory.
pub fn dir(cwd: &Path) -> Option<PathBuf> {
    let base = match std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        Some(data) => PathBuf::from(data),
        None => PathBuf::from(std::env::var_os("HOME").filter(|v| !v.is_empty())?).join(".local/share"),
    };
    // One folder per working directory: /home/me/repo → -home-me-repo
    let key: String = cwd.display().to_string().chars().map(|c| if c.is_alphanumeric() || c == '.' || c == '_' { c } else { '-' }).collect();
    Some(base.join("gauntlet/sessions").join(key))
}

/// The directory's sandbox settings (`/init-sandbox`), applied after the
/// config for every session in it. Outside the project, like the sessions,
/// so the sandboxed agent can't loosen its own sandbox.
pub fn sandbox_config(dir: &Path) -> PathBuf {
    dir.join("sandbox.lua")
}

impl Session {
    /// A new session in `dir` (the file appears on the first save).
    pub fn new(dir: &Path) -> Session {
        let started = now();
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().subsec_nanos();
        let id = format!("{}-{:04x}", local_time(started, "%Y%m%d-%H%M%S"), (nanos ^ std::process::id()) & 0xffff);
        let path = dir.join(format!("{id}.json"));
        Session { id, started, path }
    }

    /// The saved session's file (the overlay of `review` sits next to it).
    pub fn file(&self) -> &Path {
        &self.path
    }

    /// The session config (`/config`) next to the saved session.
    pub fn config_path(&self) -> PathBuf {
        self.path.with_extension("lua")
    }

    /// Write the conversation (temp file + rename, so a crash never leaves
    /// a half-written session). Nothing is written for an empty one.
    pub fn save(&self, cwd: &Path, model: &str, messages: &[Value]) -> Result<(), String> {
        if messages.is_empty() {
            return Ok(());
        }
        let title = messages
            .iter()
            .find(|m| m["role"] == "user")
            .and_then(|m| m["content"].as_str())
            .map(title)
            .unwrap_or_default();
        let doc = json!({
            "version": 1,
            "id": self.id,
            "cwd": cwd.display().to_string(),
            "started": self.started,
            "updated": now(),
            "model": model,
            "title": title,
            "messages": messages,
        });
        let dir = self.path.parent().ok_or("bad session path")?;
        std::fs::create_dir_all(dir).map_err(|e| format!("can't save session: {e}"))?;
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, doc.to_string()).map_err(|e| format!("can't save session: {e}"))?;
        std::fs::rename(&tmp, &self.path).map_err(|e| format!("can't save session: {e}"))
    }
}

/// First line of the first prompt, shortened.
fn title(prompt: &str) -> String {
    let line = prompt.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    if line.chars().count() > 70 {
        format!("{}…", line.chars().take(69).collect::<String>())
    } else {
        line.to_string()
    }
}

/// Saved sessions in `dir`, most recently updated first.
pub fn list(dir: &Path) -> Vec<Summary> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut sessions: Vec<Summary> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .filter_map(|path| {
            let doc: Value = serde_json::from_str(&std::fs::read_to_string(&path).ok()?).ok()?;
            Some(Summary {
                id: doc["id"].as_str()?.to_string(),
                title: doc["title"].as_str().unwrap_or("").to_string(),
                messages: doc["messages"].as_array().map_or(0, Vec::len),
                updated: doc["updated"].as_u64().unwrap_or(0),
                path,
            })
        })
        .collect();
    sessions.sort_by(|a, b| b.updated.cmp(&a.updated).then_with(|| b.id.cmp(&a.id)));
    sessions
}

pub fn load(path: &Path) -> Result<Loaded, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let doc: Value = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    let id = doc["id"].as_str().ok_or("session file has no id")?.to_string();
    let messages = doc["messages"].as_array().cloned().ok_or("session file has no messages")?;
    Ok(Loaded {
        session: Session { id, started: doc["started"].as_u64().unwrap_or_else(now), path: path.to_path_buf() },
        messages,
        model: doc["model"].as_str().map(str::to_string),
    })
}

/// Prompts kept for ↑ across sessions (most recent last).
const HISTORY_KEEP: usize = 1000;
const HISTORY_FILE: &str = "prompt-history.jsonl";

/// Earlier prompts typed in this directory, oldest first, from every
/// session (one JSON string per line, so multi-line prompts survive).
pub fn load_history(dir: &Path) -> Vec<String> {
    let path = dir.join(HISTORY_FILE);
    let Ok(text) = std::fs::read_to_string(&path) else { return Vec::new() };
    let mut prompts: Vec<String> = text.lines().filter_map(|l| serde_json::from_str::<String>(l).ok()).collect();
    prompts.dedup();
    if prompts.len() > HISTORY_KEEP {
        prompts.drain(..prompts.len() - HISTORY_KEEP);
        // Trim the file too, so it doesn't grow forever.
        let lines: Vec<String> = prompts.iter().map(|p| Value::from(p.as_str()).to_string()).collect();
        let _ = std::fs::write(&path, lines.join("\n") + "\n");
    }
    prompts
}

/// Append a prompt to this directory's history.
pub fn append_history(dir: &Path, prompt: &str) -> Result<(), String> {
    use std::io::Write;
    std::fs::create_dir_all(dir).map_err(|e| format!("can't save prompt history: {e}"))?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(HISTORY_FILE))
        .map_err(|e| format!("can't save prompt history: {e}"))?;
    writeln!(file, "{}", Value::from(prompt)).map_err(|e| format!("can't save prompt history: {e}"))
}

/// Format a UNIX time in local time with a strftime pattern.
pub fn local_time(secs: u64, pattern: &str) -> String {
    let t = secs as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let mut buf = [0u8; 64];
    let pattern = std::ffi::CString::new(pattern).unwrap_or_default();
    // SAFETY: valid pointers; strftime writes at most buf.len() bytes.
    let n = unsafe {
        if libc::localtime_r(&t, &mut tm).is_null() {
            return secs.to_string();
        }
        libc::strftime(buf.as_mut_ptr().cast(), buf.len(), pattern.as_ptr(), &tm)
    };
    String::from_utf8_lossy(&buf[..n]).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_list_and_load_round_trip() {
        let dir = std::env::temp_dir().join(format!("gauntlet-sessions-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let session = Session::new(&dir);
        let cwd = Path::new("/work");
        session.save(cwd, "m", &[]).unwrap();
        assert!(list(&dir).is_empty(), "empty sessions aren't written");
        let messages = vec![
            json!({ "role": "user", "content": "Fix the build\nplease" }),
            json!({ "role": "assistant", "content": "done" }),
        ];
        session.save(cwd, "qwen", &messages).unwrap();
        let found = list(&dir);
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].title.as_str(), found[0].messages), ("Fix the build", 2));
        let loaded = load(&found[0].path).unwrap();
        assert_eq!(loaded.session.id, session.id);
        assert_eq!(loaded.messages, messages);
        assert_eq!(loaded.model.as_deref(), Some("qwen"));
        assert_eq!(dir_key(), "-work");
    }

    #[test]
    fn prompt_history_survives_and_keeps_multiline_prompts() {
        let dir = std::env::temp_dir().join(format!("gauntlet-history-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(load_history(&dir).is_empty());
        for p in ["first", "two\nlines", "two\nlines", "last"] {
            append_history(&dir, p).unwrap();
        }
        assert_eq!(load_history(&dir), ["first", "two\nlines", "last"]);
    }

    fn dir_key() -> String {
        dir(Path::new("/work")).unwrap().file_name().unwrap().to_string_lossy().to_string()
    }
}
