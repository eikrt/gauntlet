//! A module's form (`app.form`) or a built-in one (`/init-sandbox`): a popup
//! of number, choice and text fields, e.g. how many developers `/team` starts
//! and which model each runs on. ↑/↓ pick a field, ←/→ (or -/+) change it,
//! digits type a number, letters search a choice field's options or edit a
//! text field (ctrl+u clears it; pastes go in); enter submits (calling the
//! module back, or the app), esc cancels.

use ratatui::widgets::Clear;

use super::*;

pub(super) struct Form {
    spec: modules::FormSpec,
    sel: usize,
    /// What was typed into the selected field (digits for a number, a search
    /// for a choice), until another key.
    typed: String,
    /// Why the last submit was refused (the form stays open).
    error: Option<String>,
}

impl App {
    pub(super) fn open_form(&mut self, spec: modules::FormSpec) {
        self.form = Some(Form { spec, sel: 0, typed: String::new(), error: None });
    }

    /// Keys while the form is open (it takes them all). Returns true to quit.
    pub(super) fn form_key(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(mut form) = self.form.take() else { return false };
        // The fields that apply right now (`when`), as rows for ↑/↓.
        let rows: Vec<usize> = (0..form.spec.fields.len()).filter(|i| form.spec.visible(*i)).collect();
        let row = rows.iter().position(|i| *i == form.sel).unwrap_or(0);
        let field = &mut form.spec.fields[form.sel];
        let mut typed = String::new();
        match key.code {
            // ctrl+c cancels like esc; it quits only from the chat.
            KeyCode::Esc | KeyCode::Char('c') if key.code == KeyCode::Esc || ctrl => {
                self.chat.info(format!("{} cancelled", form.spec.title));
                return false;
            }
            KeyCode::Enter if matches!(form.spec.submit, modules::Submit::Sandbox) => {
                let spec = form.spec.clone();
                if let Err(e) = self.submit_sandbox(&spec) {
                    form.error = Some(e);
                    self.form = Some(form);
                }
                return false;
            }
            KeyCode::Enter => {
                if let Err(e) = form.spec.submit() {
                    self.chat.info(format!("{}: {e}", form.spec.title));
                }
                return false;
            }
            // A text field: typing edits it.
            KeyCode::Backspace if field.text.is_some() => {
                field.text.as_mut().map(String::pop);
            }
            KeyCode::Char('u') if ctrl && field.text.is_some() => field.text = Some(String::new()),
            KeyCode::Char(c) if !ctrl && field.text.is_some() => field.text.as_mut().expect("checked").push(c),
            KeyCode::Left | KeyCode::Right if field.text.is_some() => {}
            KeyCode::Down | KeyCode::Tab => form.sel = rows[(row + 1) % rows.len()],
            KeyCode::Up | KeyCode::BackTab => form.sel = rows[(row + rows.len() - 1) % rows.len()],
            // Choices wrap around; numbers stop at their limits.
            KeyCode::Right | KeyCode::Char('+') if !field.choices.is_empty() => field.value = (field.value + 1) % (field.max + 1),
            KeyCode::Left | KeyCode::Char('-') if !field.choices.is_empty() => field.value = (field.value + field.max) % (field.max + 1),
            KeyCode::Right | KeyCode::Char('+') => field.value = (field.value + 1).min(field.max),
            KeyCode::Left | KeyCode::Char('-') => field.value = (field.value - 1).max(field.min),
            KeyCode::Backspace if !field.choices.is_empty() => typed = form.typed.chars().rev().skip(1).collect::<Vec<_>>().into_iter().rev().collect(),
            // A choice field: jump to the first option containing what was typed.
            KeyCode::Char(c) if !ctrl && !field.choices.is_empty() => {
                typed = format!("{}{c}", form.typed);
                let needle = typed.to_lowercase();
                match field.choices.iter().position(|o| o.to_lowercase().contains(&needle)) {
                    Some(i) => field.value = i as i64,
                    None => typed = form.typed.clone(),
                }
            }
            KeyCode::Char(c) if c.is_ascii_digit() => {
                typed = format!("{}{c}", form.typed);
                if let Ok(n) = typed.parse::<i64>() {
                    field.value = n.clamp(field.min, field.max);
                }
            }
            _ => {}
        }
        form.typed = typed;
        self.form = Some(form);
        false
    }

    /// A paste goes into the selected text field (lines joined with ", ").
    pub(super) fn form_paste(&mut self, text: &str) {
        let Some(form) = self.form.as_mut() else { return };
        if let Some(field) = form.spec.fields[form.sel].text.as_mut() {
            let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
            field.push_str(&lines.join(", "));
        }
    }

    pub(super) fn draw_form(&self, frame: &mut Frame) {
        let Some(form) = &self.form else { return };
        let fields = &form.spec.fields;
        let area = frame.area();
        let label_width = fields.iter().map(|f| f.label.chars().count()).max().unwrap_or(0);
        let value_width = fields.iter().flat_map(|f| f.choices.iter().map(|c| c.chars().count()).chain([2])).max().unwrap_or(2);
        // marker, label, "◀ value ▶", hint, borders and padding.
        let hint_width = fields.iter().map(|f| f.hint.chars().count()).max().unwrap_or(0);
        let row = 2 + label_width + 2 + value_width + 4 + 2 + hint_width + 4;
        let width = area.width.saturating_sub(4).min(row.max(72) as u16);
        // Sized for all fields, so it doesn't jump when a choice hides some.
        let inner = area.width.saturating_sub(4).min(row.max(72) as u16).saturating_sub(4).max(1) as usize;
        let error_rows = form.error.as_ref().map_or(0, |e| 1 + e.chars().count().div_ceil(inner) as u16);
        let height = (fields.len() as u16 + 4 + error_rows).min(area.height);
        let popup = Rect { x: area.x + (area.width - width) / 2, y: area.y + area.height.saturating_sub(height) / 2, width, height };

        // More fields than fit: scroll so the selected one stays visible.
        let visible = (height as usize).saturating_sub(4 + error_rows as usize).max(1);
        // Room for a text field's text: what's left of the row after the label.
        let room = (width as usize).saturating_sub(2 + 2 + 2 + label_width + 2).max(8);
        let shown: Vec<_> = fields.iter().enumerate().filter(|(n, _)| form.spec.visible(*n)).collect();
        let row = shown.iter().position(|(n, _)| *n == form.sel).unwrap_or(0);
        let first = row.saturating_sub(visible - 1);
        let mut lines = vec![Line::default()];
        for &(n, f) in shown.iter().skip(first).take(visible) {
            let selected = n == form.sel;
            let marker = if selected { "▶ " } else { "  " };
            let value = match &f.text {
                // Text: left-aligned, the end kept in view, a cursor while selected.
                Some(text) => {
                    let text = if selected { format!("{text}▏") } else { text.clone() };
                    let count = text.chars().count();
                    let text = if count > room { format!("…{}", text.chars().skip(count - room + 1).collect::<String>()) } else { text };
                    format!("{text:<w$}", w = value_width + 4)
                }
                None => format!("◀ {:^value_width$} ▶", f.shown()),
            };
            let value = if selected { value.black().on_cyan() } else { value.into() };
            let mut spans = vec![Span::raw(marker), format!("{:<label_width$}  ", f.label).bold(), value];
            if selected && !form.typed.is_empty() && !f.choices.is_empty() {
                spans.push(format!("  search: {}", form.typed).yellow());
            } else if !f.hint.is_empty() {
                spans.push(format!("  {}", f.hint).dark_gray());
            }
            lines.push(Line::from(spans));
        }
        let mut title = format!(" {} ", form.spec.title);
        if visible < shown.len() {
            title.push_str(&format!("({}/{}) ", row + 1, shown.len()));
        }
        let block = Block::bordered()
            .title(Line::from(title).bold())
            .title_bottom(" ↑↓ field · ←→ change · type to search / set · enter ok · esc cancel ".dark_gray());
        frame.render_widget(Clear, popup);
        frame.render_widget(Paragraph::new(lines).block(block), popup);
        if let Some(error) = &form.error {
            let rows = error_rows.saturating_sub(1);
            let y = popup.y + popup.height.saturating_sub(1 + rows);
            let rect = Rect { x: popup.x + 2, y, width: popup.width.saturating_sub(4), height: rows }.intersection(popup);
            frame.render_widget(Paragraph::new(error.as_str().red()).wrap(ratatui::widgets::Wrap { trim: true }), rect);
        }
    }
}
