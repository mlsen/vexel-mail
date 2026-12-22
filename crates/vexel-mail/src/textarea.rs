//! Small multi-line text field (signatures): typing, line breaks, caret movement. No
//! selection and no soft wrap; lines wider than the box are cut off with "…".

use vexel_ui::{Canvas, Color, TextEngine, TextStyle, UiRect};

use crate::ui::CachedText;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AreaKey {
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    Backspace,
    Delete,
    Enter,
}

#[derive(Debug, Clone)]
pub struct TextArea {
    lines: Vec<String>,
    /// Caret: line and byte offset in it.
    row: usize,
    col: usize,
    /// First line shown.
    top: usize,
    pub focused: bool,
}

impl Default for TextArea {
    fn default() -> Self {
        Self {
            lines: vec![String::new()],
            row: 0,
            col: 0,
            top: 0,
            focused: false,
        }
    }
}

impl TextArea {
    pub fn set_text(&mut self, text: &str) {
        self.lines = text.split('\n').map(str::to_string).collect();
        self.row = self.lines.len() - 1;
        self.col = self.lines[self.row].len();
        self.top = 0;
    }

    pub fn text(&self) -> String {
        self.lines.join("\n")
    }

    /// Puts the caret at the end (a click into the field).
    pub fn caret_to_end(&mut self) {
        self.row = self.lines.len() - 1;
        self.col = self.lines[self.row].len();
    }

    pub fn insert_str(&mut self, s: &str) {
        let mut parts = s.split('\n');
        if let Some(first) = parts.next() {
            let first = first.replace('\r', "");
            self.lines[self.row].insert_str(self.col, &first);
            self.col += first.len();
        }
        for part in parts {
            let part = part.replace('\r', "");
            let rest = self.lines[self.row].split_off(self.col);
            self.row += 1;
            self.lines.insert(self.row, format!("{part}{rest}"));
            self.col = part.len();
        }
    }

    /// Returns whether the text changed.
    pub fn key(&mut self, key: AreaKey) -> bool {
        let line_len = |a: &Self, r: usize| a.lines[r].len();
        match key {
            AreaKey::Left => {
                if self.col > 0 {
                    self.col = prev_boundary(&self.lines[self.row], self.col);
                } else if self.row > 0 {
                    self.row -= 1;
                    self.col = line_len(self, self.row);
                }
                false
            }
            AreaKey::Right => {
                if self.col < line_len(self, self.row) {
                    self.col = next_boundary(&self.lines[self.row], self.col);
                } else if self.row + 1 < self.lines.len() {
                    self.row += 1;
                    self.col = 0;
                }
                false
            }
            AreaKey::Up | AreaKey::Down => {
                let target = if key == AreaKey::Up {
                    self.row.checked_sub(1)
                } else {
                    (self.row + 1 < self.lines.len()).then_some(self.row + 1)
                };
                if let Some(r) = target {
                    // Keep the character column (not the byte offset).
                    let chars = self.lines[self.row][..self.col].chars().count();
                    self.row = r;
                    self.col = self.lines[r]
                        .char_indices()
                        .nth(chars)
                        .map(|(i, _)| i)
                        .unwrap_or(self.lines[r].len());
                }
                false
            }
            AreaKey::Home => {
                self.col = 0;
                false
            }
            AreaKey::End => {
                self.col = line_len(self, self.row);
                false
            }
            AreaKey::Backspace => {
                if self.col > 0 {
                    let start = prev_boundary(&self.lines[self.row], self.col);
                    self.lines[self.row].replace_range(start..self.col, "");
                    self.col = start;
                    true
                } else if self.row > 0 {
                    let line = self.lines.remove(self.row);
                    self.row -= 1;
                    self.col = self.lines[self.row].len();
                    self.lines[self.row].push_str(&line);
                    true
                } else {
                    false
                }
            }
            AreaKey::Delete => {
                if self.col < line_len(self, self.row) {
                    let end = next_boundary(&self.lines[self.row], self.col);
                    self.lines[self.row].replace_range(self.col..end, "");
                    true
                } else if self.row + 1 < self.lines.len() {
                    let next = self.lines.remove(self.row + 1);
                    self.lines[self.row].push_str(&next);
                    true
                } else {
                    false
                }
            }
            AreaKey::Enter => {
                self.insert_str("\n");
                true
            }
        }
    }

    /// Draws the field; returns its rect.
    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        canvas: &mut Canvas,
        text: &mut TextEngine,
        rect: UiRect,
        s: f32,
        style: TextStyle<'_>,
        bg: Color,
        border: Color,
        focus_border: Color,
        placeholder: &str,
        placeholder_color: Color,
    ) -> UiRect {
        canvas.fill_rounded_rect(rect.x, rect.y, rect.w, rect.h, 6.0 * s, bg);
        canvas.stroke_rounded_rect(
            rect.x,
            rect.y,
            rect.w,
            rect.h,
            6.0 * s,
            if self.focused { 1.5 * s } else { 1.0 },
            if self.focused { focus_border } else { border },
        );
        let pad = 9.0 * s;
        let line_h = (style.size * 1.45).round();
        let visible = (((rect.h - pad * 2.0) / line_h).floor() as usize).max(1);
        if self.row < self.top {
            self.top = self.row;
        } else if self.row >= self.top + visible {
            self.top = self.row + 1 - visible;
        }
        let inner_w = rect.w - pad * 2.0;
        if self.lines.len() == 1 && self.lines[0].is_empty() && !self.focused {
            text.draw_text(
                canvas,
                placeholder,
                (rect.x + pad) as i32,
                (rect.y + pad) as i32,
                inner_w as i32,
                line_h as i32,
                TextStyle {
                    color: placeholder_color,
                    ..style
                },
            );
        }
        for (i, line) in self.lines.iter().enumerate().skip(self.top).take(visible) {
            let ly = rect.y + pad + (i - self.top) as f32 * line_h;
            text.draw_ellipsized(
                canvas,
                line,
                (rect.x + pad) as i32,
                ly as i32,
                inner_w as i32,
                line_h as i32,
                style,
            );
            if self.focused && i == self.row {
                let cx = (rect.x + pad + text.measure_line(&line[..self.col], style))
                    .min(rect.x + rect.w - pad);
                canvas.fill_rect(cx, ly + line_h * 0.15, 1.5 * s, line_h * 0.7, focus_border);
            }
        }
        rect
    }
}

fn prev_boundary(s: &str, i: usize) -> usize {
    s[..i]
        .char_indices()
        .next_back()
        .map(|(p, _)| p)
        .unwrap_or(0)
}

fn next_boundary(s: &str, i: usize) -> usize {
    s[i..].chars().next().map(|c| i + c.len_utf8()).unwrap_or(i)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typing_breaking_and_joining_lines() {
        let mut a = TextArea::default();
        a.insert_str("Grüße");
        a.key(AreaKey::Enter);
        a.insert_str("Max");
        assert_eq!(a.text(), "Grüße\nMax");
        // Backspace at the start of a line joins it with the previous one.
        a.key(AreaKey::Home);
        a.key(AreaKey::Backspace);
        assert_eq!(a.text(), "GrüßeMax");
        // Multi-byte characters are removed whole.
        a.key(AreaKey::Backspace);
        assert_eq!(a.text(), "GrüßMax");
        a.key(AreaKey::Enter);
        a.key(AreaKey::Up);
        a.key(AreaKey::End);
        a.key(AreaKey::Delete);
        assert_eq!(a.text(), "GrüßMax");
    }

    #[test]
    fn up_down_keep_the_column_and_paste_splits_lines() {
        let mut a = TextArea::default();
        a.set_text("Viele Grüße\nFirma GmbH & Co");
        a.key(AreaKey::Home);
        for _ in 0..10 {
            a.key(AreaKey::Right);
        }
        // Ten characters in on the line above too: 12 bytes, after the two-byte "ü" and "ß".
        a.key(AreaKey::Up);
        assert_eq!((a.row, a.col), (0, 12));
        a.key(AreaKey::Down);
        assert_eq!((a.row, a.col), (1, 10));
        a.insert_str(" KG\r\nTel. 123");
        assert_eq!(a.text(), "Viele Grüße\nFirma GmbH KG\nTel. 123 & Co");
    }
}
