//! The `ask_user` dialog: the model's multiple-choice questions in a panel
//! over the chat's prompt box (the transcript stays visible above). One tab
//! per question plus, with several, a Submit tab. ↑/↓ move, enter picks (or,
//! for a multi-select question, moves on), space toggles, 1-9 pick by number,
//! ←/→ or tab switch questions, typing on the "Other" row writes a free
//! answer; esc dismisses the questions without answering.

use std::collections::BTreeSet;

use ratatui::layout::Position;
use ratatui::widgets::Clear;

use super::*;
use crate::agent::Question;
use crate::input::Input;

pub(super) struct AskDialog {
    questions: Vec<Question>,
    /// The tab shown: a question, or `questions.len()` for Submit.
    tab: usize,
    /// Per question, the highlighted row (`options.len()` is "Other").
    cursor: Vec<usize>,
    /// Per question, the chosen rows ("Other" included).
    picked: Vec<BTreeSet<usize>>,
    /// Per question, the "Other" answer.
    other: Vec<Input>,
}

/// What a key did to the dialog.
#[derive(Debug, PartialEq)]
pub(super) enum AskOutcome {
    Open,
    /// All answered: the text for the model.
    Answered(String),
    Dismissed,
}

impl AskDialog {
    pub(super) fn new(questions: Vec<Question>) -> Self {
        let n = questions.len();
        AskDialog { questions, tab: 0, cursor: vec![0; n], picked: vec![BTreeSet::new(); n], other: (0..n).map(|_| Input::default()).collect() }
    }

    /// The transcript title for the call.
    pub(super) fn title(questions: &[Question]) -> String {
        match questions {
            [q] => format!("ask  {}", q.question),
            qs => format!("ask  {} questions: {}", qs.len(), qs.iter().map(|q| q.header.as_str()).collect::<Vec<_>>().join(", ")),
        }
    }

    fn on_submit_tab(&self) -> bool {
        self.tab == self.questions.len()
    }

    fn other_row(&self, q: usize) -> usize {
        self.questions[q].options.len()
    }

    fn answered(&self, q: usize) -> bool {
        !self.chosen(q).is_empty()
    }

    /// The chosen answers of question `q`, as text (an empty "Other" doesn't count).
    fn chosen(&self, q: usize) -> Vec<String> {
        let question = &self.questions[q];
        self.picked[q]
            .iter()
            .filter_map(|&i| match question.options.get(i) {
                Some((label, _)) => Some(label.clone()),
                None => {
                    let text = self.other[q].text().trim();
                    (!text.is_empty()).then(|| format!("Other: \"{text}\""))
                }
            })
            .collect()
    }

    /// The tool result: each question with its answers.
    pub(super) fn answers(&self) -> String {
        let mut out = vec!["The user answered:".to_string()];
        for (q, question) in self.questions.iter().enumerate() {
            out.push(format!("- {} → {}", question.question, self.chosen(q).join(", ")));
        }
        out.join("\n")
    }

    /// Move on after question `q` is answered: to the next unanswered
    /// question, else submit (one question) or the Submit tab.
    fn advance(&mut self) -> AskOutcome {
        let n = self.questions.len();
        if let Some(next) = (1..n).map(|d| (self.tab + d) % n).find(|&q| !self.answered(q)) {
            self.tab = next;
            return AskOutcome::Open;
        }
        if n == 1 {
            return AskOutcome::Answered(self.answers());
        }
        self.tab = n;
        AskOutcome::Open
    }

    /// Choose row `row` of the current question: single-select replaces the
    /// choice and moves on, multi-select toggles it.
    fn choose(&mut self, row: usize) -> AskOutcome {
        let q = self.tab;
        self.cursor[q] = row;
        let other = row == self.other_row(q);
        if other && self.other[q].text().trim().is_empty() {
            // Nothing typed yet: just put the cursor there.
            return AskOutcome::Open;
        }
        if self.questions[q].multi {
            if !self.picked[q].remove(&row) {
                self.picked[q].insert(row);
            }
            return AskOutcome::Open;
        }
        self.picked[q] = BTreeSet::from([row]);
        self.advance()
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> AskOutcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let tabs = self.questions.len() + usize::from(self.questions.len() > 1);
        if key.code == KeyCode::Esc {
            return AskOutcome::Dismissed;
        }
        match key.code {
            KeyCode::Tab | KeyCode::Right => self.tab = (self.tab + 1) % tabs,
            KeyCode::BackTab | KeyCode::Left => self.tab = (self.tab + tabs - 1) % tabs,
            _ if self.on_submit_tab() => {
                if key.code == KeyCode::Enter {
                    return match (0..self.questions.len()).find(|&q| !self.answered(q)) {
                        Some(q) => {
                            self.tab = q;
                            AskOutcome::Open
                        }
                        None => AskOutcome::Answered(self.answers()),
                    };
                }
            }
            KeyCode::Up => self.cursor[self.tab] = self.cursor[self.tab].saturating_sub(1),
            KeyCode::Down => self.cursor[self.tab] = (self.cursor[self.tab] + 1).min(self.other_row(self.tab)),
            KeyCode::Enter => {
                let q = self.tab;
                if !self.questions[q].multi {
                    return self.choose(self.cursor[q]);
                }
                // Multi-select: enter confirms; with nothing chosen it takes the highlighted row.
                let row = self.cursor[q];
                if row == self.other_row(q) && !self.other[q].text().trim().is_empty() {
                    self.picked[q].insert(row);
                } else if self.picked[q].is_empty() && row < self.other_row(q) {
                    self.picked[q].insert(row);
                }
                if self.answered(q) {
                    return self.advance();
                }
            }
            // The "Other" row takes typing.
            _ if self.cursor[self.tab] == self.other_row(self.tab) => {
                let q = self.tab;
                let row = self.other_row(q);
                match key.code {
                    KeyCode::Backspace => self.other[q].backspace(),
                    KeyCode::Char('w') if ctrl => self.other[q].delete_word(),
                    KeyCode::Char('u') if ctrl => drop(self.other[q].take()),
                    KeyCode::Char(c) if !ctrl => self.other[q].insert(c),
                    _ => return AskOutcome::Open,
                }
                // Typing chooses "Other" (alone, for single-select); clearing it unchooses it.
                if self.other[q].text().trim().is_empty() {
                    self.picked[q].remove(&row);
                } else if self.questions[q].multi {
                    self.picked[q].insert(row);
                } else {
                    self.picked[q] = BTreeSet::from([row]);
                }
            }
            KeyCode::Char(' ') if self.questions[self.tab].multi => return self.choose(self.cursor[self.tab]),
            KeyCode::Char(c @ '1'..='9') => {
                let row = c as usize - '1' as usize;
                if row <= self.other_row(self.tab) {
                    return self.choose(row);
                }
            }
            _ => {}
        }
        AskOutcome::Open
    }

    pub(super) fn paste(&mut self, text: &str) {
        let q = self.tab;
        if q < self.questions.len() {
            self.cursor[q] = self.other_row(q);
            self.other[q].insert_str(&text.replace('\n', " "));
            let row = self.other_row(q);
            if self.questions[q].multi {
                self.picked[q].insert(row);
            } else {
                self.picked[q] = BTreeSet::from([row]);
            }
        }
    }

    /// The panel's lines, and the line and column for the terminal cursor.
    fn lines(&self) -> (Vec<Line<'static>>, Option<(usize, usize)>) {
        let mut lines = Vec::new();
        let n = self.questions.len();
        if n > 1 {
            let mut tabs = vec![Span::raw(" ")];
            for (q, question) in self.questions.iter().enumerate() {
                let mark = if self.answered(q) { "☒" } else { "☐" };
                let label = format!(" {mark} {} ", question.header);
                tabs.push(if q == self.tab { label.black().on_cyan() } else { label.into() });
                tabs.push(Span::raw(" "));
            }
            let submit = " ✔ Submit ".to_string();
            tabs.push(if self.on_submit_tab() { submit.black().on_green() } else { submit.green() });
            lines.push(Line::from(tabs));
            lines.push(Line::default());
        }
        if self.on_submit_tab() {
            lines.push(Line::from(" Review your answers".bold()));
            lines.push(Line::default());
            for (q, question) in self.questions.iter().enumerate() {
                let answer = self.chosen(q).join(", ");
                let answer = if answer.is_empty() { "(not answered)".yellow() } else { answer.cyan() };
                lines.push(Line::from(vec![format!(" {}  ", question.question).into(), answer]));
            }
            return (lines, None);
        }
        let q = self.tab;
        let question = &self.questions[q];
        let mut title = vec![format!(" {}", question.question).bold()];
        if question.multi {
            title.push("  (choose any)".dark_gray());
        }
        lines.push(Line::from(title));
        lines.push(Line::default());
        let mut cursor = None;
        let rows = question.options.iter().map(|(l, d)| (l.as_str(), d.as_str())).chain([("Other", "")]);
        for (row, (label, description)) in rows.enumerate() {
            let here = self.cursor[q] == row;
            let picked = self.picked[q].contains(&row);
            let mark = match (question.multi, picked) {
                (true, true) => "[x]",
                (true, false) => "[ ]",
                (false, true) => "(•)",
                (false, false) => "( )",
            };
            let pointer = if here { "›".cyan().bold() } else { Span::raw(" ") };
            let head = format!(" {}. {mark} ", row + 1);
            let label_style = if here { Style::new().cyan().bold() } else if picked { Style::new().cyan() } else { Style::new() };
            let mut spans = vec![Span::raw(" "), pointer, Span::styled(head.clone(), label_style), Span::styled(label.to_string(), label_style)];
            if row == question.options.len() {
                let text = self.other[q].text().to_string();
                spans.push(Span::raw(": "));
                if text.is_empty() && !here {
                    spans.push("type your own answer".dark_gray());
                } else {
                    spans.push(Span::raw(text.clone()));
                }
                if here {
                    let col = 2 + head.chars().count() + label.chars().count() + 2 + text.chars().count();
                    cursor = Some((lines.len(), col));
                }
            }
            lines.push(Line::from(spans));
            if !description.is_empty() {
                let indent = " ".repeat(2 + head.chars().count());
                lines.push(Line::from(format!("{indent}{description}").dark_gray()));
            }
        }
        (lines, cursor)
    }

    fn hints(&self) -> &'static str {
        match () {
            _ if self.on_submit_tab() => " enter submit · ←→ questions · esc dismiss ",
            _ if self.questions[self.tab].multi => " ↑↓ move · space toggle · enter next · ←→ questions · esc dismiss ",
            _ if self.questions.len() > 1 => " ↑↓ move · enter pick · 1-9 · ←→ questions · esc dismiss ",
            _ => " ↑↓ move · enter pick · 1-9 · esc dismiss ",
        }
    }
}

impl App {
    pub(super) fn asking(&self) -> bool {
        matches!(&self.batch, Some(ToolBatch { state: BatchState::Ask(_), .. }))
    }

    /// The open `ask_user` dialog of the chat's current tool call.
    pub(super) fn ask_dialog(&mut self) -> Option<&mut AskDialog> {
        match &mut self.batch {
            Some(ToolBatch { state: BatchState::Ask(dialog), .. }) => Some(dialog),
            _ => None,
        }
    }

    /// Keys while the dialog is open in the chat (it takes them all but
    /// ctrl+c, which stops the reply, ctrl+t and page up/down).
    pub(super) fn ask_key(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('c') if ctrl => {
                self.stop_chat();
                return false;
            }
            KeyCode::Char('t') if ctrl => {
                self.next_view();
                return false;
            }
            KeyCode::PageUp | KeyCode::PageDown => {
                self.chat.scroll_by(if key.code == KeyCode::PageUp { -10 } else { 10 });
                return false;
            }
            _ => {}
        }
        let Some(dialog) = self.ask_dialog() else { return false };
        let (status, result) = match dialog.key(key) {
            AskOutcome::Open => return false,
            AskOutcome::Answered(text) => (ToolStatus::Done, text),
            AskOutcome::Dismissed => (
                ToolStatus::Skipped("dismissed".into()),
                "The user dismissed the questions without answering. Ask in prose, or go on with your best judgement and say what you assumed.".into(),
            ),
        };
        let index = self.batch.as_ref().map_or(0, |b| b.entry);
        if let Some(entry) = self.chat.tool_mut(index) {
            if matches!(status, ToolStatus::Done) {
                entry.output = result.lines().skip(1).map(|l| l.trim_start_matches("- ")).collect::<Vec<_>>().join("\n");
            }
            entry.status = status;
        }
        self.finish_call(result);
        self.advance_batch();
        false
    }

    /// The dialog, over the bottom of the chat (above its status line).
    pub(super) fn draw_ask(&mut self, frame: &mut Frame) {
        if self.view != View::Chat {
            return;
        }
        let Some(dialog) = self.ask_dialog() else { return };
        let (lines, cursor) = dialog.lines();
        let hints = dialog.hints();
        let area = frame.area();
        let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
        let inner_width = area.width.saturating_sub(2);
        let wanted = paragraph.line_count(inner_width) as u16 + 2;
        // Leave the status line and at least a third of the transcript.
        let height = wanted.min(area.height.saturating_sub(1).saturating_mul(2) / 3).max(3.min(area.height));
        let popup = Rect { x: area.x, y: area.y + area.height.saturating_sub(height + 1), width: area.width, height };
        let block = Block::bordered()
            .border_type(ratatui::widgets::BorderType::Rounded)
            .border_style(Style::new().yellow())
            .title(Line::from(" The agent asks ".bold()))
            .title_bottom(Line::from(hints.dark_gray()));
        frame.render_widget(Clear, popup);
        frame.render_widget(paragraph.block(block), popup);
        // The cursor goes to the "Other" text while typing there (long
        // answers that wrap leave it at the line's start); else it's hidden
        // in the border corner, away from the covered prompt box.
        let position = match cursor {
            Some((line, col)) if (col as u16) < inner_width && (line as u16) + 1 < height - 1 => {
                Position::new(popup.x + 1 + col as u16, popup.y + 1 + line as u16)
            }
            _ => Position::new(popup.x + popup.width.saturating_sub(1), popup.y),
        };
        frame.set_cursor_position(position);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(question: &str, multi: bool) -> Question {
        Question {
            question: question.into(),
            header: question.split_whitespace().next().unwrap().into(),
            options: vec![("game".into(), "ratatui".into()), ("todo".into(), String::new()), ("cli".into(), String::new())],
            multi,
        }
    }

    fn press(d: &mut AskDialog, keys: &[KeyCode]) -> AskOutcome {
        let mut last = AskOutcome::Open;
        for k in keys {
            last = d.key(KeyEvent::new(*k, KeyModifiers::NONE));
        }
        last
    }

    fn typed(s: &str) -> Vec<KeyCode> {
        s.chars().map(KeyCode::Char).collect()
    }

    #[test]
    fn one_single_select_question_answers_on_enter() {
        let mut d = AskDialog::new(vec![q("Which one?", false)]);
        assert_eq!(press(&mut d, &[KeyCode::Down, KeyCode::Enter]), AskOutcome::Answered("The user answered:\n- Which one? → todo".into()));
        let mut d = AskDialog::new(vec![q("Which one?", false)]);
        assert_eq!(press(&mut d, &[KeyCode::Char('3')]), AskOutcome::Answered("The user answered:\n- Which one? → cli".into()));
        assert_eq!(press(&mut AskDialog::new(vec![q("Which one?", false)]), &[KeyCode::Down, KeyCode::Esc]), AskOutcome::Dismissed);
    }

    #[test]
    fn other_takes_typing_and_needs_text() {
        let mut d = AskDialog::new(vec![q("Which one?", false)]);
        // 4 = Other: with nothing typed it only moves there, and enter does nothing.
        assert_eq!(press(&mut d, &[KeyCode::Char('4'), KeyCode::Enter]), AskOutcome::Open);
        // Digits on the Other row are text, not shortcuts.
        let mut keys = typed("a 2d game");
        keys.push(KeyCode::Enter);
        assert_eq!(press(&mut d, &keys), AskOutcome::Answered("The user answered:\n- Which one? → Other: \"a 2d game\"".into()));
    }

    #[test]
    fn several_questions_go_through_the_submit_tab() {
        let mut d = AskDialog::new(vec![q("Which one?", false), q("Features?", true)]);
        // First question: pick 1, which moves on to the second.
        assert_eq!(press(&mut d, &[KeyCode::Enter]), AskOutcome::Open);
        assert_eq!(d.tab, 1);
        // Multi-select: space toggles; type an Other too; enter moves to Submit.
        let mut keys = vec![KeyCode::Char(' '), KeyCode::Down, KeyCode::Down, KeyCode::Char(' '), KeyCode::Down];
        keys.extend(typed("sound"));
        keys.push(KeyCode::Enter);
        assert_eq!(press(&mut d, &keys), AskOutcome::Open);
        assert!(d.on_submit_tab());
        assert_eq!(
            press(&mut d, &[KeyCode::Enter]),
            AskOutcome::Answered("The user answered:\n- Which one? → game\n- Features? → game, cli, Other: \"sound\"".into())
        );
    }

    #[test]
    fn submit_sends_you_back_to_an_unanswered_question() {
        let mut d = AskDialog::new(vec![q("Which one?", false), q("Features?", true)]);
        assert_eq!(press(&mut d, &[KeyCode::BackTab, KeyCode::Enter]), AskOutcome::Open);
        assert_eq!(d.tab, 0);
        // Multi-select enter with nothing chosen takes the highlighted row.
        assert_eq!(press(&mut d, &[KeyCode::Char('2'), KeyCode::Enter, KeyCode::Enter]), AskOutcome::Answered("The user answered:\n- Which one? → todo\n- Features? → game".into()));
    }
}
