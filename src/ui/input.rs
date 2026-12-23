//! A small text field: the text, a cursor, and how both wrap on screen.

use unicode_width::UnicodeWidthChar;

#[derive(Debug, Default, Clone)]
pub struct Input {
    text: Vec<char>,
    cursor: usize,
}

impl Input {
    pub fn new(text: &str) -> Self {
        let text: Vec<char> = text.chars().collect();
        Self {
            cursor: text.len(),
            text,
        }
    }

    pub fn text(&self) -> String {
        self.text.iter().collect()
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn insert(&mut self, text: &str) {
        for c in text.chars().filter(|c| *c == '\n' || !c.is_control()) {
            self.text.insert(self.cursor, c);
            self.cursor += 1;
        }
    }

    pub fn backspace(&mut self) {
        if self.cursor > 0 {
            self.cursor -= 1;
            self.text.remove(self.cursor);
        }
    }

    pub fn delete(&mut self) {
        if self.cursor < self.text.len() {
            self.text.remove(self.cursor);
        }
    }

    pub fn left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn right(&mut self) {
        self.cursor = (self.cursor + 1).min(self.text.len());
    }

    pub fn home(&mut self) {
        self.cursor = 0;
    }

    pub fn end(&mut self) {
        self.cursor = self.text.len();
    }

    /// The text in rows of at most `width` columns, and the cursor's row and
    /// column. Breaks anywhere, so the cursor is always easy to place.
    pub fn rows(&self, width: usize) -> (Vec<String>, usize, usize) {
        let mut rows = vec![String::new()];
        let mut column = 0;
        let mut cursor = (0, 0);
        for (index, c) in self.text.iter().enumerate() {
            let c_width = c.width().unwrap_or(0);
            // Leaves one column free for the cursor after the last character.
            if *c != '\n' && column + c_width >= width.max(2) {
                rows.push(String::new());
                column = 0;
            }
            if index == self.cursor {
                cursor = (rows.len() - 1, column);
            }
            if *c == '\n' {
                rows.push(String::new());
                column = 0;
            } else {
                rows.last_mut().expect("there is always a row").push(*c);
                column += c_width;
            }
        }
        if self.cursor == self.text.len() {
            cursor = (rows.len() - 1, column);
        }
        (rows, cursor.0, cursor.1)
    }
}

#[cfg(test)]
mod tests {
    use super::Input;

    #[test]
    fn edits_happen_at_the_cursor() {
        let mut input = Input::new("héllo");
        input.home();
        input.right();
        input.delete();
        input.insert("e\u{1b}");
        assert_eq!(input.text(), "hello");
        input.end();
        input.backspace();
        input.right();
        assert_eq!(input.text(), "hell");
    }

    #[test]
    fn rows_follow_the_width_and_the_line_breaks() {
        let input = Input::new("abcdef\ng");
        assert_eq!(
            input.rows(5),
            (
                vec!["abcd".to_owned(), "ef".to_owned(), "g".to_owned()],
                2,
                1
            )
        );
        assert_eq!(Input::default().rows(5), (vec![String::new()], 0, 0));
        // Wide characters take two columns.
        assert_eq!(Input::new("日本語").rows(5).0, ["日本", "語"]);
    }
}
