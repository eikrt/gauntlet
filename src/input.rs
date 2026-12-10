//! Multi-line text input for the chat prompt: a string plus a byte cursor,
//! with soft wrapping done here so the terminal cursor can be placed.

#[derive(Default)]
pub struct Input {
    text: String,
    /// Byte offset into `text`, always on a char boundary.
    cursor: usize,
}

impl Input {
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn set(&mut self, text: String) {
        self.cursor = text.len();
        self.text = text;
    }

    pub fn take(&mut self) -> String {
        self.cursor = 0;
        std::mem::take(&mut self.text)
    }

    pub fn insert(&mut self, c: char) {
        self.text.insert(self.cursor, c);
        self.cursor += c.len_utf8();
    }

    /// Insert pasted text (CRLF/CR normalized to LF, tabs to spaces).
    pub fn insert_str(&mut self, s: &str) {
        let s = s.replace("\r\n", "\n").replace('\r', "\n").replace('\t', "    ");
        self.text.insert_str(self.cursor, &s);
        self.cursor += s.len();
    }

    fn prev(&self) -> Option<usize> {
        self.text[..self.cursor].chars().next_back().map(|c| self.cursor - c.len_utf8())
    }

    fn next(&self) -> Option<usize> {
        self.text[self.cursor..].chars().next().map(|c| self.cursor + c.len_utf8())
    }

    pub fn backspace(&mut self) {
        if let Some(prev) = self.prev() {
            self.text.replace_range(prev..self.cursor, "");
            self.cursor = prev;
        }
    }

    pub fn delete(&mut self) {
        if let Some(next) = self.next() {
            self.text.replace_range(self.cursor..next, "");
        }
    }

    /// Ctrl+W: delete back over whitespace, then over one word.
    pub fn delete_word(&mut self) {
        let before = &self.text[..self.cursor];
        let trimmed = before.trim_end();
        let start = trimmed.rfind(char::is_whitespace).map_or(0, |i| i + 1);
        self.text.replace_range(start..self.cursor, "");
        self.cursor = start;
    }

    pub fn left(&mut self) {
        if let Some(prev) = self.prev() {
            self.cursor = prev;
        }
    }

    pub fn right(&mut self) {
        if let Some(next) = self.next() {
            self.cursor = next;
        }
    }

    fn line_start(&self, at: usize) -> usize {
        self.text[..at].rfind('\n').map_or(0, |i| i + 1)
    }

    fn line_end(&self, at: usize) -> usize {
        self.text[at..].find('\n').map_or(self.text.len(), |i| at + i)
    }

    pub fn home(&mut self) {
        self.cursor = self.line_start(self.cursor);
    }

    pub fn end(&mut self) {
        self.cursor = self.line_end(self.cursor);
    }

    /// Byte offset `col` chars into the line starting at `start` (clamped to
    /// the line's end).
    fn at_column(&self, start: usize, col: usize) -> usize {
        let end = self.line_end(start);
        self.text[start..end].char_indices().nth(col).map_or(end, |(i, _)| start + i)
    }

    /// Move to the previous logical line, keeping the column. False if the
    /// cursor is already on the first line (the caller may recall history).
    pub fn up(&mut self) -> bool {
        let start = self.line_start(self.cursor);
        if start == 0 {
            return false;
        }
        let col = self.text[start..self.cursor].chars().count();
        self.cursor = self.at_column(self.line_start(start - 1), col);
        true
    }

    /// Move to the next logical line, keeping the column. False on the last line.
    pub fn down(&mut self) -> bool {
        let end = self.line_end(self.cursor);
        if end == self.text.len() {
            return false;
        }
        let col = self.text[self.line_start(self.cursor)..self.cursor].chars().count();
        self.cursor = self.at_column(end + 1, col);
        true
    }

    /// Lines as displayed at `width` columns (hard-wrapped by char), and the
    /// cursor's (row, column) among them.
    pub fn layout(&self, width: usize) -> (Vec<String>, (usize, usize)) {
        let width = width.max(1);
        let mut rows = Vec::new();
        let mut cursor = (0, 0);
        let mut offset = 0;
        for line in self.text.split('\n') {
            let chars: Vec<char> = line.chars().collect();
            let first_row = rows.len();
            for chunk in chars.chunks(width) {
                rows.push(chunk.iter().collect());
            }
            if chars.is_empty() {
                rows.push(String::new());
            }
            let line_end = offset + line.len();
            if (offset..=line_end).contains(&self.cursor) {
                let col = self.text[offset..self.cursor].chars().count();
                // A cursor just past a full row sits at the start of a new one.
                if col > 0 && col % width == 0 && col == chars.len() {
                    rows.insert(first_row + col / width, String::new());
                }
                cursor = (first_row + col / width, col % width);
            }
            offset = line_end + 1;
        }
        (rows, cursor)
    }
}
