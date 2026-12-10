//! Project memory: a Markdown file in the working directory whose contents
//! go into the chat's system prompt on every request, so notes about the
//! project (conventions, commands, preferences) carry across sessions.
//! `GAUNTLET.md` is preferred; an existing `AGENTS.md` is used otherwise.

use std::io::Write;
use std::path::{Path, PathBuf};

/// Candidate file names, in order of preference.
pub const FILES: &[&str] = &["GAUNTLET.md", "AGENTS.md"];

/// Cap on what goes into the prompt; a local model's context is precious.
const MAX_BYTES: usize = 32 * 1024;

pub struct Memory {
    pub path: PathBuf,
    pub text: String,
    /// The file was longer than `MAX_BYTES` and got cut.
    pub truncated: bool,
}

/// The memory file in `dir`, if there is one.
pub fn find(dir: &Path) -> Option<PathBuf> {
    FILES.iter().map(|name| dir.join(name)).find(|p| p.is_file())
}

/// Read the memory file in `dir`; `None` if there's none or it's empty.
pub fn load(dir: &Path) -> Option<Memory> {
    let path = find(dir)?;
    let bytes = std::fs::read(&path).ok()?;
    let truncated = bytes.len() > MAX_BYTES;
    let text = String::from_utf8_lossy(&bytes[..bytes.len().min(MAX_BYTES)]).trim().to_string();
    (!text.is_empty()).then_some(Memory { path, text, truncated })
}

impl Memory {
    pub fn name(&self) -> String {
        self.path.file_name().map_or_else(String::new, |n| n.to_string_lossy().to_string())
    }

    /// The system prompt section. `agent` says whether the model can edit
    /// the file itself (it's inside the agent's working directory).
    pub fn prompt(&self, agent: bool) -> String {
        let name = self.name();
        let mut section = format!(
            "Project memory ({name}, maintained by the user; follow it):\n<memory>\n{}\n</memory>",
            self.text
        );
        if self.truncated {
            section.push_str(&format!("\n(The file is longer than {} KB; only the start is shown.)", MAX_BYTES / 1024));
        }
        if agent {
            section.push_str(&format!(
                "\nWhen the user asks you to remember something about this project, add it to {name} with edit (you already have its contents above, no need to read it; keep notes short)."
            ));
        }
        section
    }
}

/// Append `note` as a bullet to the memory file in `dir`, creating
/// `GAUNTLET.md` if there's none. Returns the file's path.
pub fn remember(dir: &Path, note: &str) -> Result<PathBuf, String> {
    let note = note.trim();
    if note.is_empty() {
        return Err("nothing to remember".into());
    }
    let path = find(dir).unwrap_or_else(|| dir.join(FILES[0]));
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let mut add = String::new();
    if existing.is_empty() {
        add.push_str("# Project memory\n\n");
    } else if !existing.ends_with('\n') {
        add.push('\n');
    }
    // Multi-line notes stay one bullet.
    add.push_str(&format!("- {}\n", note.lines().collect::<Vec<_>>().join("\n  ")));
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    file.write_all(add.as_bytes()).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("gauntlet-memory-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn remember_creates_and_appends() {
        let d = dir("remember");
        assert!(load(&d).is_none());
        let path = remember(&d, "use cargo nextest").unwrap();
        assert_eq!(path, d.join("GAUNTLET.md"));
        remember(&d, "two\nlines").unwrap();
        let m = load(&d).unwrap();
        assert_eq!(m.text, "# Project memory\n\n- use cargo nextest\n- two\n  lines");
        assert!(m.prompt(true).contains("add it to GAUNTLET.md"));
        assert!(!m.prompt(false).contains("add it to"));
    }

    #[test]
    fn prefers_gauntlet_md_then_agents_md() {
        let d = dir("prefer");
        std::fs::write(d.join("AGENTS.md"), "agents notes").unwrap();
        assert_eq!(load(&d).unwrap().name(), "AGENTS.md");
        remember(&d, "x").unwrap();
        assert_eq!(std::fs::read_to_string(d.join("AGENTS.md")).unwrap(), "agents notes\n- x\n");
        std::fs::write(d.join("GAUNTLET.md"), "gauntlet notes").unwrap();
        assert_eq!(load(&d).unwrap().text, "gauntlet notes");
    }

    #[test]
    fn large_files_are_cut() {
        let d = dir("large");
        std::fs::write(d.join("GAUNTLET.md"), "x".repeat(MAX_BYTES + 10)).unwrap();
        let m = load(&d).unwrap();
        assert!(m.truncated && m.text.len() == MAX_BYTES);
        assert!(m.prompt(false).contains("only the start"));
    }
}
