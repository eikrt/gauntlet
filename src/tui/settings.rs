//! `/config`: a per-session config file, opened in `gauntlet.editor`. It's
//! Lua that runs right after the config script (`config::load_with`), so what
//! it sets in `gauntlet` overrides the config for this session only. It sits
//! next to the saved session (`<id>.lua`, outside the project, so the
//! sandboxed agent can't change it); `/resume` brings it back and `/clear`
//! starts without it.

use std::path::Path;

use super::*;

impl App {
    /// This session's config file (it may not exist yet).
    pub(super) fn session_config(&self) -> Option<PathBuf> {
        self.session.as_ref().map(Session::config_path)
    }

    /// Switch sessions, reloading the config when either one has a session
    /// config (so its overrides come and go with it).
    pub(super) fn set_session(&mut self, session: Option<Session>) {
        let had = self.session_config().is_some_and(|p| p.exists());
        self.session = session;
        let has = self.session_config().is_some_and(|p| p.exists());
        if had || has {
            match self.reload() {
                Ok(()) if has => self.chat.info("session config applied (/config edits it)"),
                Ok(()) => {}
                Err(e) => self.chat.info(format!("session config not applied: {e}")),
            }
        }
    }

    /// `/config`: write the template if there's no file yet, then ask the
    /// event loop to open it in the editor.
    pub(super) fn open_config(&mut self) {
        let Some(path) = self.session_config() else {
            return self.chat.info("no session folder (set $HOME or $XDG_DATA_HOME), so there's no session config");
        };
        if !path.exists() {
            let written = path.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|_| std::fs::write(&path, self.config_template()));
            if let Err(e) = written {
                return self.chat.info(format!("can't write {}: {e}", path.display()));
            }
        }
        self.edit = Some(path);
    }

    /// Run the editor on `path` with the TUI suspended, then apply the file
    /// if it changed.
    pub(super) fn run_editor(&mut self, terminal: &mut DefaultTerminal, path: &Path) -> Result<(), Box<dyn std::error::Error>> {
        let before = mtime(path);
        terminal_extras(false, self.enhanced);
        ratatui::restore();
        let (program, args) = self.config.editor.split_first().expect("gauntlet.editor isn't empty");
        let status = std::process::Command::new(program).args(args).arg(path).status();
        *terminal = ratatui::init();
        terminal_extras(true, self.enhanced);
        terminal.clear()?;
        match status {
            Err(e) => self.chat.info(format!("can't run {program}: {e} (set gauntlet.editor)")),
            Ok(_) if mtime(path) == before => self.chat.info("session config unchanged"),
            Ok(_) => match self.reload() {
                Ok(()) => self.chat.info("session config applied"),
                Err(e) => self.chat.info(format!("session config not applied, the old settings stay:\n{e}\n/config to fix it")),
            },
        }
        Ok(())
    }

    /// The first version of a session config: how it works, and the current
    /// values of the common settings, commented out.
    fn config_template(&self) -> String {
        let chat = &self.config.chat;
        let lua_str = |s: &str| format!("{s:?}"); // a Rust debug string is a valid Lua string here
        let system = chat.system.as_deref().map_or("nil".to_string(), lua_str);
        let auto_compact = chat.auto_compact.map_or("false".to_string(), |f| f.to_string());
        let reasoning = lua_str(chat.reasoning.as_deref().unwrap_or("default"));
        let parallel = self.config.parallel.map_or("nil".to_string(), |n| n.to_string());
        let team_models = self.config.lua.load("return gauntlet.team_models and gauntlet.json.encode(gauntlet.team_models)").eval::<Option<String>>().ok().flatten();
        let team_models = match team_models.as_deref() {
            Some(json) => lua_table(json),
            None => "{ architect = \"opus-5\", developer = \"sonnet-5\" }".into(),
        };
        let session = self.session.as_ref().map_or(String::new(), |s| format!(" {}", s.id));
        format!(
            "-- Session config{session}: Lua that runs after {config} for this session only, so\n\
             -- what it sets in `gauntlet` overrides the config (any gauntlet.* setting works).\n\
             -- Save and quit to apply; /config opens it again. Remove a line, or the whole\n\
             -- file, to go back to the config's value. Uncomment what you want to change.\n\
             \n\
             gauntlet.chat = gauntlet.chat or {{}}\n\
             \n\
             -- gauntlet.chat.system = {system}\n\
             -- gauntlet.chat.temperature = {temperature}\n\
             -- gauntlet.chat.max_tokens = {max_tokens}\n\
             -- gauntlet.chat.max_turns = {max_turns}\n\
             -- gauntlet.chat.auto_compact = {auto_compact}\n\
             -- gauntlet.chat.reasoning = {reasoning}   -- off, low, high or default (the server's)\n\
             -- gauntlet.parallel = {parallel}\n\
             -- gauntlet.team_models = {team_models}\n\
             -- gauntlet.editor = {editor}\n",
            config = self.config_path.file_name().map_or("the config".into(), |n| n.to_string_lossy().into_owned()),
            temperature = chat.temperature,
            max_tokens = chat.max_tokens.map_or("nil  -- unset: the server's context size (local), else 4096".into(), |n| n.to_string()),
            max_turns = chat.max_turns,
            editor = lua_str(&self.config.editor.join(" ")),
        )
    }
}

/// `{"a":"x","b":"y"}` → `{ a = "x", b = "y" }` for a flat table of strings.
fn lua_table(json: &str) -> String {
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(json) else { return "{}".into() };
    let fields: Vec<String> = map.iter().map(|(k, v)| format!("{k} = {}", v)).collect();
    format!("{{ {} }}", fields.join(", "))
}

/// Bracketed paste and (when the terminal supports it) the keyboard
/// enhancement for shift+enter: on with the TUI, off while it's suspended.
pub(super) fn terminal_extras(on: bool, enhanced: bool) {
    let mut out = std::io::stdout();
    if on {
        let _ = execute!(out, EnableBracketedPaste);
        if enhanced {
            let _ = execute!(out, PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES));
        }
    } else {
        if enhanced {
            let _ = execute!(out, PopKeyboardEnhancementFlags);
        }
        let _ = execute!(out, DisableBracketedPaste);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn team_models_render_as_a_lua_table() {
        assert_eq!(lua_table(r#"{"architect":"opus-5","tester":"haiku-4.5"}"#), r#"{ architect = "opus-5", tester = "haiku-4.5" }"#);
        assert_eq!(lua_table("not json"), "{}");
    }
}
