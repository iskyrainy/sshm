//! Single-line text input used by the connection form.
//!
//! Editing is Unicode-scalar based; rendering uses terminal column widths via
//! `unicode-width` and horizontally scrolls so the cursor always stays inside
//! the field. Control characters are never stored.

use unicode_width::UnicodeWidthChar;

const MASK: char = '•';

/// A text field with a cursor expressed as a character index.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InputField {
    chars: Vec<char>,
    cursor: usize,
}

/// Renderable window into a field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibleField {
    /// Text that fits in the requested cell width.
    pub text: String,
    /// Column (relative to the start of the rendered text) where the cursor
    /// should be placed. The caller is responsible for leaving one spare cell
    /// at the right edge for the terminal cursor.
    pub cursor_col: u16,
}

impl InputField {
    /// Create a field from an existing value, filtering control characters.
    pub fn new(value: &str) -> Self {
        let mut field = Self::default();
        field.insert_text(value);
        field
    }

    /// Current value.
    pub fn value(&self) -> String {
        self.chars.iter().collect()
    }

    /// Whether the field contains no characters.
    pub fn is_empty(&self) -> bool {
        self.chars.is_empty()
    }

    /// Cursor position as a character index.
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Insert one character at the cursor. Control characters are ignored.
    pub fn insert_char(&mut self, character: char) {
        if character.is_control() {
            return;
        }
        self.chars.insert(self.cursor, character);
        self.cursor += 1;
    }

    /// Insert text at the cursor, removing all control characters.
    pub fn insert_text(&mut self, text: &str) {
        for character in text.chars() {
            self.insert_char(character);
        }
    }

    /// Delete the character before the cursor.
    pub fn backspace(&mut self) {
        if self.cursor > 0 {
            self.cursor -= 1;
            self.chars.remove(self.cursor);
        }
    }

    /// Delete the character under the cursor.
    pub fn delete(&mut self) {
        if self.cursor < self.chars.len() {
            self.chars.remove(self.cursor);
        }
    }

    /// Move the cursor one character left.
    pub fn move_left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    /// Move the cursor one character right.
    pub fn move_right(&mut self) {
        if self.cursor < self.chars.len() {
            self.cursor += 1;
        }
    }

    /// Move the cursor to the start.
    pub fn move_home(&mut self) {
        self.cursor = 0;
    }

    /// Move the cursor to the end.
    pub fn move_end(&mut self) {
        self.cursor = self.chars.len();
    }

    /// Produce the visible window for `max_width` terminal cells.
    ///
    /// When the cursor would fall outside the window, the window scrolls left
    /// so the cursor is visible and as much left context as possible is kept.
    /// The caller should reserve at least one additional cell for the cursor
    /// when placing it on screen.
    pub fn visible(&self, max_width: usize, mask: bool) -> VisibleField {
        let widths: Vec<usize> = self
            .chars
            .iter()
            .map(|character| {
                let shown = if mask { MASK } else { *character };
                shown.width().unwrap_or(0)
            })
            .collect();

        let cursor_width: usize = widths.iter().take(self.cursor).sum();
        let mut start = 0;
        if cursor_width > max_width {
            let mut used = 0;
            start = self.cursor;
            while start > 0 {
                let width = widths[start - 1];
                if used + width > max_width {
                    break;
                }
                used += width;
                start -= 1;
            }
        }

        let mut text = String::new();
        let mut used = 0;
        for (index, character) in self.chars.iter().enumerate().skip(start) {
            let width = widths[index];
            if used + width > max_width {
                break;
            }
            text.push(if mask { MASK } else { *character });
            used += width;
        }

        let cursor_col: usize = widths
            .iter()
            .skip(start)
            .take(self.cursor.saturating_sub(start))
            .sum();
        VisibleField {
            text,
            cursor_col: cursor_col.min(u16::MAX as usize) as u16,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_around_the_cursor() {
        let mut field = InputField::new("abc");
        field.move_end();
        field.move_left();
        field.insert_char('X');
        assert_eq!(field.value(), "abXc");
        assert_eq!(field.cursor(), 3);
        field.backspace();
        assert_eq!(field.value(), "abc");
        field.delete();
        assert_eq!(field.value(), "ab");
        field.move_home();
        field.insert_text("你好");
        assert_eq!(field.value(), "你好ab");
        field.move_end();
        field.move_right();
        assert_eq!(field.cursor(), 4);
        field.move_home();
        field.move_left();
        assert_eq!(field.cursor(), 0);
    }

    #[test]
    fn filters_control_characters_from_paste() {
        let mut field = InputField::default();
        field.insert_text("one\ntwo\tthree\x1b");
        assert_eq!(field.value(), "onetwothree");
        assert!(
            field
                .value()
                .chars()
                .all(|character| !character.is_control())
        );
        let field = InputField::new("a\r\nb");
        assert_eq!(field.value(), "ab");
    }

    #[test]
    fn visible_window_keeps_cursor_and_scrolls() {
        let field = InputField::new("abcdefghij");
        let visible = field.visible(4, false);
        assert_eq!(visible.text, "ghij");
        assert_eq!(visible.cursor_col, 4);

        let mut field = InputField::new("abcdefghij");
        field.move_left();
        field.move_left();
        let visible = field.visible(4, false);
        // Cursor is after "abcdefgh"; keep it inside the 4-cell window.
        assert_eq!(visible.text, "efgh");
        assert!(visible.cursor_col <= 4);
        assert!(visible.text.ends_with('h'));
    }

    #[test]
    fn wide_characters_use_two_cells() {
        let mut field = InputField::new("a中b");
        let visible = field.visible(4, false);
        assert_eq!(visible.text, "a中b");
        assert_eq!(visible.cursor_col, 4);
        field.move_left();
        let visible = field.visible(4, false);
        assert_eq!(visible.cursor_col, 3);
        let visible = field.visible(2, false);
        assert_eq!(visible.text, "中");
        assert_eq!(visible.cursor_col, 2);
    }

    #[test]
    fn masking_hides_each_character_with_one_cell() {
        let mut field = InputField::new("secret");
        field.move_left();
        let visible = field.visible(10, true);
        assert_eq!(visible.text, "••••••");
        assert_eq!(visible.cursor_col, 5);

        let field = InputField::new("密码abc");
        let visible = field.visible(10, true);
        assert_eq!(visible.text, "•••••");
        assert_eq!(visible.cursor_col, 5);
    }
}
