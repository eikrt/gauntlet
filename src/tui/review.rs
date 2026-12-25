//! The review workspace in the app (`gauntlet.agent.review`): keeping the
//! workspaces on the current session's overlay, `/diff`, `/apply`,
//! `/discard`, and the pending count in the status line.

use std::path::Path;

use super::*;
use crate::overlay::{Overlay, Pending};

impl App {
    /// The overlay the current session should use: (root, session file).
    fn wanted_overlay(&self) -> Option<(PathBuf, PathBuf)> {
        if !self.config.agent.as_ref().is_some_and(|a| a.review) {
            return None;
        }
        let root = self.workspace.as_ref().filter(|w| w.remote().is_none())?.root.clone();
        let file = self.session.as_ref()?.file().to_path_buf();
        Some((root, file))
    }

    /// Put the main workspace and every agent on the current session's
    /// overlay (cheap when nothing changed; called every loop).
    pub(super) fn sync_overlay(&mut self) {
        let wanted = self.wanted_overlay();
        let current = self.workspace.as_ref().and_then(|w| w.overlay.as_ref()).map(|o| (o.lower.clone(), o.upper.clone()));
        let same = match (&wanted, &current) {
            (None, None) => true,
            (Some((root, file)), Some((lower, upper))) => root == lower && *upper == file.with_extension("overlay").join("upper"),
            _ => false,
        };
        if same {
            return;
        }
        let overlay = match wanted.map(|(root, file)| Overlay::for_session(&root, &file)).transpose() {
            Ok(o) => o,
            Err(e) => return self.chat.info(format!("can't set up the review overlay: {e}")),
        };
        if let Some(w) = &mut self.workspace {
            w.set_overlay(overlay.clone());
        }
        for agent in self.agents.iter_mut().filter(|a| !a.placed) {
            agent.workspace.set_overlay(overlay.clone());
        }
        self.refresh_pending();
    }

    /// Recount pending changes for the status line.
    pub(super) fn refresh_pending(&mut self) {
        self.pending = self.overlay().map_or(0, |o| o.changes().len());
    }

    fn overlay(&self) -> Option<&Overlay> {
        self.workspace.as_ref().and_then(|w| w.overlay.as_ref())
    }

    /// Something is running that writes through the overlay.
    fn overlay_busy(&self) -> bool {
        self.chat_busy() || self.agents.iter().any(|a| a.status() == "working")
    }

    /// `/diff [path]`, `/apply [path]`, `/discard [path]`.
    pub(super) fn review_command(&mut self, name: &str, arg: &str) {
        let Some(overlay) = self.overlay().cloned() else {
            return self.chat.info("there's nothing to review: set gauntlet.agent.review = true (with isolate = true)");
        };
        let only = (!arg.is_empty()).then(|| Path::new(arg).to_path_buf());
        let changes: Vec<Pending> = overlay.changes().into_iter().filter(|c| only.as_ref().is_none_or(|o| c.path().starts_with(o))).collect();
        if changes.is_empty() {
            return self.chat.info(if only.is_some() { "no pending changes there" } else { "no pending changes" });
        }
        let list = |changes: &[Pending]| -> String {
            changes
                .iter()
                .map(|c| match c {
                    Pending::Added(p) => format!("  + {}", p.display()),
                    Pending::Modified(p) => format!("  ~ {}", p.display()),
                    Pending::Deleted(p) => format!("  - {}", p.display()),
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        match name {
            "diff" => {
                let mut text = format!("{} pending change(s) (/apply keeps them, /discard drops them):\n{}", changes.len(), list(&changes));
                for change in changes.iter().take(20) {
                    text.push_str(&format!("\n\n{}:\n{}", change.path().display(), overlay.diff(change)));
                }
                if changes.len() > 20 {
                    text.push_str("\n\n… (pass a path to see the rest)");
                }
                self.chat.info(text);
            }
            _ if self.overlay_busy() => self.chat.info(format!("/{name} waits until the chat and the agents are done (they write through the overlay)")),
            "apply" => match overlay.apply(only.as_deref()) {
                Ok(applied) => self.chat.info(format!("applied {} change(s) to {}:\n{}", applied.len(), overlay.lower.display(), list(&applied))),
                Err(e) => self.chat.info(format!("/apply stopped: {e} (what was copied before it stays; /diff shows the rest)")),
            },
            _ => match overlay.discard(only.as_deref()) {
                Ok(()) => self.chat.info(format!("discarded {} change(s):\n{}", changes.len(), list(&changes))),
                Err(e) => self.chat.info(format!("/discard failed: {e}")),
            },
        }
        self.refresh_pending();
    }
}
