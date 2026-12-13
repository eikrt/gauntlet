//! The model picker: a popup listing `gauntlet.models` for the chat
//! (`/model`) or for a background agent (`/` or `m` in the Team view, where
//! the first entry puts it back on the chat's model). Typing filters the list;
//! ↑/↓ move, enter picks, esc closes.

use ratatui::widgets::{Clear, List, ListItem, ListState};

use super::*;

pub(super) struct ModelPicker {
    /// The agent whose model this sets; `None`: the chat's.
    agent: Option<String>,
    filter: String,
    /// Index into the filtered entries.
    sel: usize,
}

/// One choice: the model name to set (`None`: follow the chat's), its label
/// and a dim detail.
struct Entry {
    model: Option<String>,
    label: String,
    detail: String,
}

impl App {
    /// Open the picker for an agent (by name) or, with `None`, the chat.
    pub(super) fn open_model_picker(&mut self, agent: Option<String>) {
        let current = match &agent {
            None => Some(self.config.targets[self.target].name.clone()),
            Some(name) => match self.agents.iter().find(|a| a.name == *name) {
                Some(a) => a.model.clone(),
                None => return,
            },
        };
        let mut picker = ModelPicker { agent, filter: String::new(), sel: 0 };
        picker.sel = self.picker_entries(&picker).iter().position(|e| e.model == current).unwrap_or(0);
        self.picker = Some(picker);
    }

    fn picker_entries(&self, picker: &ModelPicker) -> Vec<Entry> {
        let mut entries = Vec::new();
        if picker.agent.is_some() {
            let chat = &self.config.targets[self.target].name;
            entries.push(Entry { model: None, label: "follow the chat's model".into(), detail: format!("now {chat}") });
        }
        for t in &self.config.targets {
            let host = t.server.split_once("://").map_or(t.server.as_str(), |(_, rest)| rest);
            let host = host.split('/').next().unwrap_or(host);
            let price = t.price.as_ref().map_or(String::new(), |p| format!("  ${}/${}", p.input, p.output));
            entries.push(Entry { model: Some(t.name.clone()), label: t.name.clone(), detail: format!("{} @ {host}{price}", t.model) });
        }
        let filter = picker.filter.to_lowercase();
        entries.retain(|e| filter.is_empty() || e.label.to_lowercase().contains(&filter) || e.detail.to_lowercase().contains(&filter));
        entries
    }

    /// Keys while the picker is open (it takes them all). Returns true to quit.
    pub(super) fn picker_key(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(mut picker) = self.picker.take() else { return false };
        let count = self.picker_entries(&picker).len();
        match key.code {
            KeyCode::Esc => return false,
            KeyCode::Char('c') if ctrl => return false, // like esc; it quits only from the chat
            KeyCode::Enter => {
                if let Some(entry) = self.picker_entries(&picker).into_iter().nth(picker.sel) {
                    self.pick_model(picker.agent, entry.model);
                }
                return false;
            }
            KeyCode::Down | KeyCode::Tab => picker.sel = (picker.sel + 1).min(count.saturating_sub(1)),
            KeyCode::Char('n') if ctrl => picker.sel = (picker.sel + 1).min(count.saturating_sub(1)),
            KeyCode::Up | KeyCode::BackTab => picker.sel = picker.sel.saturating_sub(1),
            KeyCode::Char('p') if ctrl => picker.sel = picker.sel.saturating_sub(1),
            KeyCode::PageDown => picker.sel = (picker.sel + 10).min(count.saturating_sub(1)),
            KeyCode::PageUp => picker.sel = picker.sel.saturating_sub(10),
            KeyCode::Backspace => {
                picker.filter.pop();
                picker.sel = 0;
            }
            KeyCode::Char(c) if !ctrl => {
                picker.filter.push(c);
                picker.sel = 0;
            }
            _ => {}
        }
        self.picker = Some(picker);
        false
    }

    fn pick_model(&mut self, agent: Option<String>, model: Option<String>) {
        match agent {
            Some(name) => self.set_agent_model(Some(&name), model),
            None => {
                if let Some(t) = model.and_then(|m| self.config.targets.iter().position(|t| t.name == m)) {
                    self.chat.info(format!("model → {}", self.config.targets[t].name));
                    self.set_target(t);
                }
            }
        }
    }

    pub(super) fn draw_picker(&mut self, frame: &mut Frame) {
        let Some(picker) = &self.picker else { return };
        let entries = self.picker_entries(picker);
        let area = frame.area();
        let width = area.width.saturating_sub(4).min(76);
        let height = (entries.len() as u16 + 3).clamp(5, area.height.saturating_sub(2).max(5));
        let popup = Rect { x: area.x + (area.width - width) / 2, y: area.y + (area.height.saturating_sub(height)) / 2, width, height };

        let whose = match &picker.agent {
            Some(name) => format!(" model for {name} "),
            None => " model for the chat ".to_string(),
        };
        let filter = if picker.filter.is_empty() { "type to filter".dark_gray() } else { format!("filter: {}", picker.filter).yellow() };
        let block = Block::bordered()
            .title(Line::from(whose).bold())
            .title_bottom(Line::from(vec![" ".into(), filter, "  ↑↓ move · enter pick · esc close ".dark_gray()]));
        let label_width = entries.iter().map(|e| e.label.chars().count()).max().unwrap_or(0);
        let items: Vec<ListItem> = entries
            .iter()
            .map(|e| ListItem::new(Line::from(vec![format!(" {:<label_width$}  ", e.label).into(), e.detail.clone().dark_gray()])))
            .collect();
        let empty = items.is_empty();
        let list = List::new(items).block(block).highlight_style(Style::new().black().on_cyan()).highlight_symbol("▶");
        let mut state = ListState::default().with_selected((!empty).then_some(picker.sel));
        frame.render_widget(Clear, popup);
        frame.render_stateful_widget(list, popup, &mut state);
        if empty {
            let inner = Rect { x: popup.x + 2, y: popup.y + 1, width: popup.width.saturating_sub(4), height: 1 };
            frame.render_widget(Paragraph::new("no model matches").dark_gray(), inner);
        }
    }
}
