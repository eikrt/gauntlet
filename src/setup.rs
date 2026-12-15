//! First run: finding the default config, and offering to create
//! `~/.gauntlet` (the shipped `gauntlet.lua`, `benchmark/`, `modules/` and
//! `prompts/`,
//! embedded in the binary) when there's none.

use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

/// The files written to a new `~/.gauntlet`, relative to it.
const DEFAULTS: &[(&str, &str)] = &[
    ("gauntlet.lua", include_str!("../gauntlet.lua")),
    (".env.example", include_str!("../.env.example")),
    ("benchmark/pacman.lua", include_str!("../benchmark/pacman.lua")),
    ("benchmark/pacman.sh", include_str!("../benchmark/pacman.sh")),
    ("modules/benchmark.lua", include_str!("../modules/benchmark.lua")),
    ("modules/explore.lua", include_str!("../modules/explore.lua")),
    ("modules/team.lua", include_str!("../modules/team.lua")),
    ("modules/wtree.lua", include_str!("../modules/wtree.lua")),
    ("prompts/README.md", include_str!("../prompts/README.md")),
    ("prompts/init.lua", include_str!("../prompts/init.lua")),
    ("prompts/select.lua", include_str!("../prompts/select.lua")),
    ("prompts/chat/agent-default.md", include_str!("../prompts/chat/agent-default.md")),
    ("prompts/chat/agent-small-model.md", include_str!("../prompts/chat/agent-small-model.md")),
    ("prompts/chat/codebase-guide.md", include_str!("../prompts/chat/codebase-guide.md")),
    ("prompts/chat/commit-message.md", include_str!("../prompts/chat/commit-message.md")),
    ("prompts/chat/concise.md", include_str!("../prompts/chat/concise.md")),
    ("prompts/chat/debugger.md", include_str!("../prompts/chat/debugger.md")),
    ("prompts/chat/explorer.md", include_str!("../prompts/chat/explorer.md")),
    ("prompts/chat/no-thinking.md", include_str!("../prompts/chat/no-thinking.md")),
    ("prompts/chat/pair-programmer.md", include_str!("../prompts/chat/pair-programmer.md")),
    ("prompts/chat/planner.md", include_str!("../prompts/chat/planner.md")),
    ("prompts/chat/reviewer.md", include_str!("../prompts/chat/reviewer.md")),
    ("prompts/chat/rubber-duck.md", include_str!("../prompts/chat/rubber-duck.md")),
    ("prompts/chat/tdd.md", include_str!("../prompts/chat/tdd.md")),
    ("prompts/tasks/classifier.md", include_str!("../prompts/tasks/classifier.md")),
    ("prompts/tasks/extractor.md", include_str!("../prompts/tasks/extractor.md")),
    ("prompts/tasks/json-only.md", include_str!("../prompts/tasks/json-only.md")),
    ("prompts/tasks/judge.md", include_str!("../prompts/tasks/judge.md")),
    ("prompts/tasks/summarizer.md", include_str!("../prompts/tasks/summarizer.md")),
    ("prompts/tasks/tool-caller.md", include_str!("../prompts/tasks/tool-caller.md")),
    ("prompts/team/background-agent.md", include_str!("../prompts/team/background-agent.md")),
    ("prompts/team/research-checker.md", include_str!("../prompts/team/research-checker.md")),
    ("prompts/team/research-lead.md", include_str!("../prompts/team/research-lead.md")),
    ("prompts/team/researcher.md", include_str!("../prompts/team/researcher.md")),
    ("prompts/team/developer.md", include_str!("../prompts/team/developer.md")),
    ("prompts/team/tester.md", include_str!("../prompts/team/tester.md")),
];

/// The config used when none is given: `./gauntlet.lua`, else
/// `~/.gauntlet/gauntlet.lua`, so gauntlet can be started in any directory.
/// If neither exists and stdin is a terminal, offers to create `~/.gauntlet`.
pub fn default_config() -> Result<PathBuf, String> {
    let local = PathBuf::from("gauntlet.lua");
    if local.exists() {
        return Ok(local);
    }
    let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) else {
        return Err("no config: ./gauntlet.lua doesn't exist and $HOME isn't set (or pass CONFIG)".into());
    };
    let dir = PathBuf::from(home).join(".gauntlet");
    let path = dir.join("gauntlet.lua");
    if path.exists() {
        return Ok(path);
    }
    let missing = || format!("no config: neither ./gauntlet.lua nor {} exists (or pass CONFIG)", path.display());
    if !std::io::stdin().is_terminal() {
        return Err(missing());
    }
    eprint!("No gauntlet.lua here or in {}.\nCreate {} with the default config? [Y/n] ", dir.display(), dir.display());
    std::io::stderr().flush().ok();
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer).map_err(|e| e.to_string())?;
    if !matches!(answer.trim().to_lowercase().as_str(), "" | "y" | "yes") {
        return Err(missing());
    }
    let written = create(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    eprintln!("Wrote {written} files to {}. Edit gauntlet.lua there to set your server and models.", dir.display());
    Ok(path)
}

/// Writes the default files into `dir`, keeping any that already exist.
/// Returns how many were written.
pub(crate) fn create(dir: &Path) -> std::io::Result<usize> {
    let mut written = 0;
    for (name, contents) in DEFAULTS {
        let path = dir.join(name);
        if path.exists() {
            continue;
        }
        std::fs::create_dir_all(path.parent().unwrap_or(dir))?;
        std::fs::write(&path, contents)?;
        written += 1;
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every prompt in the repo is shipped, so the embedded list can't fall behind.
    #[test]
    fn ships_every_prompt() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        for sub in ["chat", "tasks", "team"] {
            for entry in std::fs::read_dir(root.join("prompts").join(sub)).unwrap() {
                let name = format!("prompts/{sub}/{}", entry.unwrap().file_name().to_string_lossy());
                assert!(DEFAULTS.iter().any(|(n, _)| *n == name), "{name} isn't in setup::DEFAULTS");
            }
        }
        for dir in ["modules", "benchmark"] {
            for entry in std::fs::read_dir(root.join(dir)).unwrap() {
                let name = format!("{dir}/{}", entry.unwrap().file_name().to_string_lossy());
                assert!(DEFAULTS.iter().any(|(n, _)| *n == name), "{name} isn't in setup::DEFAULTS");
            }
        }
    }

    /// A created directory loads, finds its prompts from elsewhere, and
    /// existing files are kept.
    #[test]
    fn created_config_loads() {
        let dir = std::env::temp_dir().join(format!("gauntlet-setup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("modules")).unwrap();
        std::fs::write(dir.join("modules/team.lua"), "-- mine").unwrap();
        assert_eq!(create(&dir).unwrap(), DEFAULTS.len() - 1);
        assert_eq!(std::fs::read_to_string(dir.join("modules/team.lua")).unwrap(), "-- mine");
        std::fs::write(dir.join("modules/team.lua"), include_str!("../modules/team.lua")).unwrap();
        crate::permissions::trust_all_for_tests();
        let config = crate::config::load(&dir.join("gauntlet.lua")).unwrap();
        assert!(config.prompts.is_some(), "prompts/ beside the config is found");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
