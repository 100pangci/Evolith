// SPDX-License-Identifier: MPL-2.0
use unicode_width::UnicodeWidthStr;

const MAX_INPUT: usize = 256 * 1024;

#[derive(Default)]
pub struct Editor {
    pub text: String,
    pub cursor: usize,
    undo: Vec<(String, usize)>,
    redo: Vec<(String, usize)>,
}

impl Editor {
    pub fn replace(&mut self, text: String) {
        self.text = text;
        self.cursor = self.text.len();
    }

    fn snapshot(&mut self) {
        if self.undo.len() == 32 {
            self.undo.remove(0);
        }
        self.undo.push((self.text.clone(), self.cursor));
        self.redo.clear();
    }

    pub fn add(&mut self, text: &str) {
        if self.text.len().saturating_add(text.len()) > MAX_INPUT {
            return;
        }
        self.snapshot();
        self.text.insert_str(self.cursor, text);
        self.cursor += text.len();
    }

    pub fn backspace(&mut self) {
        if self.cursor > 0 {
            self.snapshot();
            let end = self.cursor;
            self.left();
            self.text.drain(self.cursor..end);
        }
    }

    pub fn delete(&mut self) {
        if self.cursor < self.text.len() {
            self.snapshot();
            let start = self.cursor;
            self.right();
            self.text.drain(start..self.cursor);
            self.cursor = start;
        }
    }

    pub fn undo(&mut self) {
        if let Some((text, index)) = self.undo.pop() {
            self.redo
                .push((std::mem::replace(&mut self.text, text), self.cursor));
            self.cursor = index;
        }
    }

    pub fn redo(&mut self) {
        if let Some((text, index)) = self.redo.pop() {
            self.undo
                .push((std::mem::replace(&mut self.text, text), self.cursor));
            self.cursor = index;
        }
    }

    pub fn left(&mut self) {
        self.cursor = self.text[..self.cursor]
            .char_indices()
            .next_back()
            .map(|(index, _)| index)
            .unwrap_or(0);
    }

    pub fn right(&mut self) {
        if let Some(c) = self.text[self.cursor..].chars().next() {
            self.cursor += c.len_utf8();
        }
    }

    pub fn start(&mut self) {
        self.cursor = self.text[..self.cursor]
            .rfind('\n')
            .map_or(0, |index| index + 1);
    }

    pub fn end(&mut self) {
        self.cursor += self.text[self.cursor..]
            .find('\n')
            .unwrap_or(self.text.len() - self.cursor);
    }

    pub fn vertical(&mut self, down: bool) {
        let index = self.cursor;
        self.start();
        let column = self.text[self.cursor..index].chars().count();
        let destination = if down {
            self.end();
            if self.cursor == self.text.len() {
                self.cursor = index;
                return;
            }
            self.cursor + 1
        } else {
            if self.cursor == 0 {
                self.cursor = index;
                return;
            }
            self.text[..self.cursor - 1]
                .rfind('\n')
                .map_or(0, |index| index + 1)
        };
        self.cursor = destination;
        for _ in 0..column {
            if self.text[self.cursor..].starts_with('\n') {
                break;
            }
            self.right();
        }
    }

    pub fn position(&self) -> (usize, usize) {
        let before = &self.text[..self.cursor];
        (
            before.bytes().filter(|byte| *byte == b'\n').count(),
            before.rsplit('\n').next().unwrap_or("").width(),
        )
    }
}

// Treat every provider and tool byte as display data. OSC/DCS/string payloads
// are removed wholesale, including their common 8-bit introducers.
pub fn clean(text: &str) -> String {
    #[derive(Copy, Clone)]
    enum Control {
        Ground,
        Esc,
        EscIntermediate,
        Csi,
        Sequence,
        SequenceEsc,
    }
    use Control::*;
    let mut state = Ground;
    let mut output = String::with_capacity(text.len());
    for c in text.chars() {
        state = match state {
            Ground => match c {
                '\x1b' => Esc,
                '\u{9b}' => Csi,
                '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}' => Sequence,
                '\n' => {
                    output.push(c);
                    Ground
                }
                '\t' => {
                    output.push_str("    ");
                    Ground
                }
                _ if c.is_control()
                    || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') =>
                {
                    Ground
                }
                _ => {
                    output.push(c);
                    Ground
                }
            },
            Esc => match c {
                '[' => Csi,
                ']' | 'P' | '^' | '_' | 'X' => Sequence,
                ' '..='/' => EscIntermediate,
                '\x1b' => Esc,
                _ => Ground,
            },
            EscIntermediate => {
                if (' '..='/').contains(&c) {
                    EscIntermediate
                } else {
                    Ground
                }
            }
            Csi => {
                if c == '\x1b' {
                    Esc
                } else if ('@'..='~').contains(&c) {
                    Ground
                } else {
                    Csi
                }
            }
            Sequence => match c {
                '\x07' | '\u{9c}' => Ground,
                '\x1b' => SequenceEsc,
                _ => Sequence,
            },
            SequenceEsc => {
                if c == '\\' {
                    Ground
                } else {
                    Sequence
                }
            }
        };
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unicode_cursor_and_undo() {
        let mut editor = Editor::default();
        editor.add("中文🦀");
        assert_eq!(editor.position(), (0, 6));
        editor.backspace();
        assert_eq!(editor.text, "中文");
        editor.undo();
        assert_eq!(editor.text, "中文🦀");
    }
    #[test]
    fn strips_control_strings_and_preserves_cjk() {
        assert_eq!(
            clean("你\x1b[31m好\x1b]52;c;evil\x07\u{9d}evil\u{9c}\x1bPevil\x1b\\\n!"),
            "你好\n!"
        );
    }
}
