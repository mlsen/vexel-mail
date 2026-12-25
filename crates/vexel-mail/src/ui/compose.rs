use vexel_mail_core::i18n::{t, tf};
use vexel_mail_core::{
    Account, AccountConfig, Contact, MailtoIntent, Message, OutgoingDraft, ProtocolKind,
};
use vexel_protocol::Theme;
use vexel_ui::{
    ui_layout_scale, Canvas, Color, TextAlign, TextEngine, TextInput, TextStyle, UiRect,
};

use super::{
    account_color, draw_subtle_button, wrap_line_with_probes, CachedText, ComposeFormat,
    FocusTarget, MailRenderInput, MailRenderer, RenderCtx, UiHit,
};

/// Lightweight multi-line editor for the Compose message body with full selection,
/// word navigation (`Ctrl+Arrows`), word deletion (`Ctrl+BackSpace/Delete`), clipboard
/// (`Ctrl+A/C/X/V`), undo (`Ctrl+Z`, `Ctrl+Shift+Z`/`Ctrl+Y`), click-to-caret, and Markdown
/// rich formatting (`Ctrl+B/I/E`, lists, quotes).
pub struct MultiLineBody {
    pub lines: Vec<String>,
    pub row: usize,
    pub col: usize,
    pub anchor: Option<(usize, usize)>,
    /// Text and caret before each edit made with keys or the format buttons, oldest first.
    undo: Vec<BodySnapshot>,
    redo: Vec<BodySnapshot>,
    /// Where the caret was left by typing inside a word: a character typed right there
    /// joins that undo step.
    typing_at: Option<(usize, usize)>,
    /// An edit is being recorded (format shortcuts run inside `handle_key`).
    recording: bool,
}

struct BodySnapshot {
    lines: Vec<String>,
    row: usize,
    col: usize,
}

/// Memory the undo history of one mail may take.
const UNDO_BYTES: usize = 8 * 1024 * 1024;

impl MultiLineBody {
    pub fn new() -> Self {
        Self {
            lines: vec![String::new()],
            row: 0,
            col: 0,
            anchor: None,
            undo: Vec::new(),
            redo: Vec::new(),
            typing_at: None,
            recording: false,
        }
    }

    pub fn clear(&mut self) {
        self.lines.clear();
        self.lines.push(String::new());
        self.row = 0;
        self.col = 0;
        self.anchor = None;
        self.undo.clear();
        self.redo.clear();
        self.typing_at = None;
    }

    fn snapshot(&self) -> BodySnapshot {
        BodySnapshot {
            lines: self.lines.clone(),
            row: self.row,
            col: self.col,
        }
    }

    fn restore(&mut self, snap: BodySnapshot) {
        self.lines = snap.lines;
        (self.row, self.col) = self.clamp_pos((snap.row, snap.col));
        self.anchor = None;
        self.typing_at = None;
    }

    /// Runs an edit and, if it changed the text, makes it one undo step. Characters typed
    /// one after the other (`typing`) share a step until a word ends.
    fn record<R>(&mut self, typing: bool, edit: impl FnOnce(&mut Self) -> R) -> R {
        if self.recording {
            return edit(self);
        }
        self.recording = true;
        let before = self.snapshot();
        let out = edit(self);
        self.recording = false;
        if self.lines == before.lines {
            return out;
        }
        if !(typing && self.typing_at == Some((before.row, before.col))) {
            let size: usize = before.lines.iter().map(|l| l.len() + 24).sum();
            let keep = (UNDO_BYTES / size.max(1)).clamp(8, 200);
            if self.undo.len() >= keep {
                let drop = self.undo.len() + 1 - keep;
                self.undo.drain(..drop);
            }
            self.undo.push(before);
        }
        self.redo.clear();
        self.typing_at = typing.then_some((self.row, self.col));
        out
    }

    /// Takes back the last edit; `false` when there is none.
    pub fn undo(&mut self) -> bool {
        let Some(snap) = self.undo.pop() else {
            return false;
        };
        self.redo.push(self.snapshot());
        self.restore(snap);
        true
    }

    /// Brings back the edit taken back last.
    pub fn redo(&mut self) -> bool {
        let Some(snap) = self.redo.pop() else {
            return false;
        };
        self.undo.push(self.snapshot());
        self.restore(snap);
        true
    }

    pub fn is_empty(&self) -> bool {
        self.lines.len() == 1 && self.lines[0].is_empty()
    }

    pub fn text(&self) -> String {
        self.lines.join("\n")
    }

    /// Clamps a (row, col) position to the current text (row in range, col on a char
    /// boundary): edits that bypass `delete_selection` can leave a stale anchor behind, which
    /// must never be used to slice the lines.
    fn clamp_pos(&self, (row, col): (usize, usize)) -> (usize, usize) {
        let row = row.min(self.lines.len().saturating_sub(1));
        (row, clamp_char_boundary(&self.lines[row], col))
    }

    pub fn selection_range(&self) -> Option<((usize, usize), (usize, usize))> {
        let anc = self.clamp_pos(self.anchor?);
        let cur = self.clamp_pos((self.row, self.col));
        if anc == cur {
            None
        } else if anc < cur {
            Some((anc, cur))
        } else {
            Some((cur, anc))
        }
    }

    pub fn selected_text(&self) -> Option<String> {
        let ((r0, c0), (r1, c1)) = self.selection_range()?;
        if r0 == r1 {
            return Some(self.lines[r0][c0..c1].to_string());
        }
        let mut out = String::new();
        out.push_str(&self.lines[r0][c0..]);
        for line in &self.lines[r0 + 1..r1] {
            out.push('\n');
            out.push_str(line);
        }
        out.push('\n');
        out.push_str(&self.lines[r1][..c1]);
        Some(out)
    }

    pub fn delete_selection(&mut self) -> bool {
        let Some(((r0, c0), (r1, c1))) = self.selection_range() else {
            // An empty selection (anchor == cursor) must not survive the following edit.
            self.anchor = None;
            return false;
        };
        if r0 == r1 {
            self.lines[r0].drain(c0..c1);
        } else {
            let tail = self.lines[r1][c1..].to_string();
            self.lines[r0].truncate(c0);
            self.lines[r0].push_str(&tail);
            self.lines.drain(r0 + 1..=r1);
        }
        self.row = r0;
        self.col = c0;
        self.anchor = None;
        true
    }

    pub fn select_all(&mut self) {
        self.anchor = Some((0, 0));
        self.row = self.lines.len().saturating_sub(1);
        self.col = self.lines[self.row].len();
    }

    fn update_anchor(&mut self, select: bool) {
        if select {
            if self.anchor.is_none() {
                self.anchor = Some((self.row, self.col));
            }
        } else {
            self.anchor = None;
        }
    }

    /// Inserts at the caret, replacing the selection. Not an undo step of its own: this
    /// is also how a new mail is prefilled (quote, signature).
    pub fn insert_str(&mut self, s: &str) {
        self.delete_selection();
        // The rest of the line is set aside once instead of being moved for every
        // character (pasting a long text into the middle of a line was quadratic).
        let tail = self.lines[self.row].split_off(self.col);
        for ch in s.chars() {
            match ch {
                '\r' => {}
                '\n' => {
                    self.row += 1;
                    self.lines.insert(self.row, String::new());
                }
                // Pasted code and tables keep their indentation.
                '\t' => self.lines[self.row].push_str("    "),
                _ if ch.is_control() => {}
                _ => self.lines[self.row].push(ch),
            }
        }
        self.col = self.lines[self.row].len();
        self.lines[self.row].push_str(&tail);
    }

    /// Puts the signature `new` in the place of `old`, as one undo step. A signature that was
    /// changed or deleted in the text is left alone; without an `old` one, `new` goes where it
    /// would be in a mail just opened: below the text, above the quoted mail.
    fn swap_signature(&mut self, old: Option<&str>, new: Option<&str>) {
        let block = |sig: Option<&str>| -> Vec<String> {
            let Some(sig) = sig.map(str::trim).filter(|s| !s.is_empty()) else {
                return Vec::new();
            };
            let mut b = Self::new();
            b.insert_str(&format!("-- \n{}", sig.replace("\\n", "\n")));
            b.lines
        };
        let (old, mut new) = (block(old), block(new));
        if old == new {
            return;
        }
        let (at, len) = if old.is_empty() {
            let checkable = crate::spell::checkable_lines(&self.lines);
            let mut at = checkable.iter().position(|own| !own);
            if at.is_some_and(|i| self.lines[i] == "-- ") {
                return;
            }
            // The line above a quote ("Am … schrieb …:") belongs to it.
            if let Some(i) = at.as_mut().filter(|i| **i > 0) {
                if self.lines[*i].starts_with('>') && !self.lines[*i - 1].is_empty() {
                    *i -= 1;
                }
            }
            let own_text = &self.lines[..at.unwrap_or(self.lines.len())];
            if own_text.len() < 2 || own_text.last().is_some_and(|l| !l.is_empty()) {
                new.insert(0, String::new());
            }
            if at.is_some() {
                new.push(String::new());
            }
            (at.unwrap_or(self.lines.len()), 0)
        } else {
            let Some(at) = self.lines.windows(old.len()).position(|w| w == old) else {
                return;
            };
            if new.is_empty() {
                // The blank lines set above it go too.
                let max = if at + old.len() < self.lines.len() {
                    1
                } else {
                    2
                };
                let above = &self.lines[..at];
                let blank = above.iter().rev().take_while(|l| l.is_empty()).count();
                let blank = blank.min(max).min(at.saturating_sub(1));
                (at - blank, old.len() + blank)
            } else {
                (at, old.len())
            }
        };
        self.record(false, |b| {
            let added = new.len();
            b.lines.splice(at..at + len, new);
            if b.lines.is_empty() {
                b.lines.push(String::new());
            }
            if b.row >= at + len {
                b.row = b.row + added - len;
            }
            b.anchor = None;
            (b.row, b.col) = b.clamp_pos((b.row, b.col));
        });
    }

    pub fn apply_format(&mut self, fmt: ComposeFormat) {
        self.record(false, |b| match fmt {
            ComposeFormat::Bold => b.wrap_selection("**", "**"),
            ComposeFormat::Italic => b.wrap_selection("*", "*"),
            ComposeFormat::Code => b.wrap_selection("`", "`"),
            ComposeFormat::List => b.toggle_line_prefix("- "),
            ComposeFormat::Quote => b.toggle_line_prefix("> "),
        })
    }

    fn wrap_selection(&mut self, open: &str, close: &str) {
        if let Some(sel) = self.selected_text() {
            let unwrapped = sel
                .strip_prefix(open)
                .and_then(|s| s.strip_suffix(close))
                .map(String::from);
            let replacement = unwrapped.unwrap_or_else(|| format!("{open}{sel}{close}"));
            let Some(((r0, c0), _)) = self.selection_range() else {
                return;
            };
            self.delete_selection();
            self.insert_str(&replacement);
            // Keep wrapped text selected so toggling is instant
            self.anchor = Some((r0, c0));
        } else {
            let start_row = self.row;
            let start_col = self.col;
            self.insert_str(&format!("{open}{close}"));
            self.row = start_row;
            self.col = start_col + open.len();
            self.anchor = None;
        }
    }

    fn toggle_line_prefix(&mut self, prefix: &str) {
        let (r0, r1) = match self.selection_range() {
            Some(((a, _), (b, _))) => (a, b),
            None => (self.row, self.row),
        };
        let all_prefixed = (r0..=r1).all(|r| self.lines[r].starts_with(prefix));
        for r in r0..=r1 {
            if all_prefixed {
                if self.lines[r].starts_with(prefix) {
                    self.lines[r].drain(..prefix.len());
                    if r == self.row {
                        self.col = self.col.saturating_sub(prefix.len());
                    }
                }
            } else {
                self.lines[r].insert_str(0, prefix);
                if r == self.row {
                    self.col += prefix.len();
                }
            }
        }
        self.anchor = None;
    }

    fn prev_word_col(line: &str, col: usize) -> usize {
        let prefix = &line[..col.min(line.len())];
        let chars: Vec<(usize, char)> = prefix.char_indices().collect();
        if chars.is_empty() {
            return 0;
        }
        let mut i = chars.len();
        while i > 0 && chars[i - 1].1.is_whitespace() {
            i -= 1;
        }
        if i == 0 {
            return 0;
        }
        let is_word = is_word_char(chars[i - 1].1);
        while i > 0 && !chars[i - 1].1.is_whitespace() && is_word_char(chars[i - 1].1) == is_word {
            i -= 1;
        }
        chars[i].0
    }

    fn next_word_col(line: &str, col: usize) -> usize {
        let suffix = &line[col.min(line.len())..];
        let chars: Vec<(usize, char)> = suffix.char_indices().collect();
        if chars.is_empty() {
            return line.len();
        }
        let mut i = 0;
        let is_word = is_word_char(chars[0].1);
        if chars[0].1.is_whitespace() {
            while i < chars.len() && chars[i].1.is_whitespace() {
                i += 1;
            }
        } else {
            while i < chars.len()
                && !chars[i].1.is_whitespace()
                && is_word_char(chars[i].1) == is_word
            {
                i += 1;
            }
            while i < chars.len() && chars[i].1.is_whitespace() {
                i += 1;
            }
        }
        if i >= chars.len() {
            line.len()
        } else {
            col + chars[i].0
        }
    }

    pub fn move_left(&mut self, ctrl: bool, select: bool) {
        if !select && self.selection_range().is_some() {
            if let Some(((r0, c0), _)) = self.selection_range() {
                self.row = r0;
                self.col = c0;
                self.anchor = None;
                return;
            }
        }
        self.update_anchor(select);
        if self.col > 0 {
            if ctrl {
                self.col = Self::prev_word_col(&self.lines[self.row], self.col);
            } else {
                self.col = self.lines[self.row][..self.col]
                    .char_indices()
                    .next_back()
                    .map(|(i, _)| i)
                    .unwrap_or(0);
            }
        } else if self.row > 0 {
            self.row -= 1;
            self.col = self.lines[self.row].len();
        }
    }

    pub fn move_right(&mut self, ctrl: bool, select: bool) {
        if !select && self.selection_range().is_some() {
            if let Some((_, (r1, c1))) = self.selection_range() {
                self.row = r1;
                self.col = c1;
                self.anchor = None;
                return;
            }
        }
        self.update_anchor(select);
        if self.col < self.lines[self.row].len() {
            if ctrl {
                self.col = Self::next_word_col(&self.lines[self.row], self.col);
            } else if let Some(c) = self.lines[self.row][self.col..].chars().next() {
                self.col += c.len_utf8();
            }
        } else if self.row + 1 < self.lines.len() {
            self.row += 1;
            self.col = 0;
        }
    }

    /// Moves the caret to `(row, col)` (clamped to the text), extending the selection when
    /// `select` is set.
    pub fn move_to(&mut self, row: usize, col: usize, select: bool) {
        self.update_anchor(select);
        let (row, col) = self.clamp_pos((row, col));
        self.row = row;
        self.col = col;
    }

    /// Selects the word (or the run of other characters) at the caret: a double click.
    pub fn select_word(&mut self) {
        let line = &self.lines[self.row];
        let kind = |c: char| (is_word_char(c), c.is_whitespace());
        let (before, after) = line.split_at(clamp_char_boundary(line, self.col));
        let Some(at) = after
            .chars()
            .next()
            .or(before.chars().next_back())
            .map(kind)
        else {
            return;
        };
        let start = before.trim_end_matches(|c| kind(c) == at).len();
        let end = line.len() - after.trim_start_matches(|c| kind(c) == at).len();
        self.anchor = Some((self.row, start));
        self.col = end;
    }

    /// Selects the line at the caret: a triple click.
    pub fn select_line(&mut self) {
        self.anchor = Some((self.row, 0));
        self.col = self.lines[self.row].len();
    }

    pub fn move_up(&mut self, select: bool) {
        self.update_anchor(select);
        if self.row > 0 {
            self.row -= 1;
            self.col = clamp_char_boundary(&self.lines[self.row], self.col);
        } else {
            self.col = 0;
        }
    }

    pub fn move_down(&mut self, select: bool) {
        self.update_anchor(select);
        if self.row + 1 < self.lines.len() {
            self.row += 1;
            self.col = clamp_char_boundary(&self.lines[self.row], self.col);
        } else {
            self.col = self.lines[self.row].len();
        }
    }

    pub fn handle_key(
        &mut self,
        key: vexel_ui::InputKey,
        utf8: Option<&str>,
        ctrl: bool,
        shift: bool,
        alt: bool,
    ) -> bool {
        use vexel_ui::InputKey;
        if ctrl && !alt {
            if let InputKey::Char(ch) = key {
                match ch.to_ascii_lowercase() {
                    'z' if !shift => return self.undo(),
                    'z' | 'y' => return self.redo(),
                    _ => {}
                }
            }
        }
        if matches!(
            key,
            InputKey::Left | InputKey::Right | InputKey::Home | InputKey::End
        ) {
            self.typing_at = None;
            return self.apply_key(key, utf8, ctrl, shift, alt);
        }
        // A typed character that ends a word (space, punctuation) closes the undo step.
        let typed = match (utf8, key) {
            _ if ctrl || alt => None,
            (Some(txt), _) => txt.chars().next_back(),
            (None, InputKey::Char(ch)) => Some(ch),
            _ => None,
        }
        .filter(|ch| !ch.is_control());
        let changed = self.record(typed.is_some(), |b| {
            b.apply_key(key, utf8, ctrl, shift, alt)
        });
        if typed.is_some_and(|ch| !is_word_char(ch)) {
            self.typing_at = None;
        }
        changed
    }

    fn apply_key(
        &mut self,
        key: vexel_ui::InputKey,
        utf8: Option<&str>,
        ctrl: bool,
        shift: bool,
        alt: bool,
    ) -> bool {
        use vexel_ui::{read_clipboard_text, write_clipboard_text, InputKey};
        match key {
            InputKey::Return => {
                self.insert_str("\n");
                true
            }
            InputKey::BackSpace => {
                if self.delete_selection() {
                    return true;
                }
                if self.col > 0 {
                    let prev = if ctrl {
                        Self::prev_word_col(&self.lines[self.row], self.col)
                    } else {
                        self.lines[self.row][..self.col]
                            .char_indices()
                            .next_back()
                            .map(|(i, _)| i)
                            .unwrap_or(0)
                    };
                    self.lines[self.row].drain(prev..self.col);
                    self.col = prev;
                    true
                } else if self.row > 0 {
                    let cur = self.lines.remove(self.row);
                    self.row -= 1;
                    self.col = self.lines[self.row].len();
                    self.lines[self.row].push_str(&cur);
                    true
                } else {
                    false
                }
            }
            InputKey::Delete => {
                if self.delete_selection() {
                    return true;
                }
                if self.col < self.lines[self.row].len() {
                    let next = if ctrl {
                        Self::next_word_col(&self.lines[self.row], self.col)
                    } else {
                        self.lines[self.row][self.col..]
                            .chars()
                            .next()
                            .map(|c| self.col + c.len_utf8())
                            .unwrap_or(self.col)
                    };
                    self.lines[self.row].drain(self.col..next);
                    true
                } else if self.row + 1 < self.lines.len() {
                    let next_line = self.lines.remove(self.row + 1);
                    self.lines[self.row].push_str(&next_line);
                    true
                } else {
                    false
                }
            }
            InputKey::Left => {
                self.move_left(ctrl, shift);
                true
            }
            InputKey::Right => {
                self.move_right(ctrl, shift);
                true
            }
            InputKey::Home => {
                self.update_anchor(shift);
                if ctrl {
                    self.row = 0;
                }
                self.col = 0;
                true
            }
            InputKey::End => {
                self.update_anchor(shift);
                if ctrl {
                    self.row = self.lines.len().saturating_sub(1);
                }
                self.col = self.lines[self.row].len();
                true
            }
            InputKey::Char(ch) if ctrl && !alt => match ch.to_ascii_lowercase() {
                'a' => {
                    self.select_all();
                    true
                }
                'c' => {
                    if let Some(sel) = self.selected_text() {
                        let _ = write_clipboard_text(&sel);
                    }
                    true
                }
                'x' => {
                    if let Some(sel) = self.selected_text() {
                        let _ = write_clipboard_text(&sel);
                        self.delete_selection();
                    }
                    true
                }
                'v' => {
                    if let Some(clip) = read_clipboard_text() {
                        self.insert_str(&clip);
                        return true;
                    }
                    false
                }
                'b' => {
                    self.apply_format(ComposeFormat::Bold);
                    true
                }
                'i' => {
                    self.apply_format(ComposeFormat::Italic);
                    true
                }
                'e' => {
                    self.apply_format(ComposeFormat::Code);
                    true
                }
                'w' => {
                    if !self.delete_selection() && self.col > 0 {
                        let prev = Self::prev_word_col(&self.lines[self.row], self.col);
                        self.lines[self.row].drain(prev..self.col);
                        self.col = prev;
                    }
                    true
                }
                'u' => {
                    self.anchor = None;
                    self.lines[self.row].drain(..self.col);
                    self.col = 0;
                    true
                }
                _ => false,
            },
            _ if !ctrl && !alt => {
                if let Some(txt) = utf8 {
                    self.insert_str(txt);
                    true
                } else if let InputKey::Char(ch) = key {
                    let mut buf = [0u8; 4];
                    self.insert_str(ch.encode_utf8(&mut buf));
                    true
                } else {
                    false
                }
            }
            _ => false,
        }
    }
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn clamp_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

pub struct ComposeState {
    pub open: bool,
    pub account_id: String,
    pub account_email: String,
    pub account_protocol: ProtocolKind,
    pub to: TextInput,
    pub cc: TextInput,
    pub bcc: TextInput,
    pub subject: TextInput,
    pub body: MultiLineBody,
    pub attachments: Vec<String>,
    pub attach_path_open: bool,
    pub attach_path_input: TextInput,
    pub schedule_open: bool,
    pub schedule_input: TextInput,
    pub in_reply_to: Option<String>,
    /// The saved draft being continued (replaced on save, deleted on send).
    pub draft_id: Option<String>,
    /// Sender settings carried by a draft, until another sender is chosen.
    reply_to: Option<String>,
    html_signature: Option<String>,
    /// Sign / encrypt when sending (only offered if the account has OpenPGP/S/MIME).
    pub sign: bool,
    pub encrypt: bool,
    /// Recipient suggestion picked with ↑/↓ (Enter/Tab takes it).
    pub ac_index: Option<usize>,
    /// Esc hid the suggestions; they come back with the next keystroke.
    pub ac_dismissed: bool,
    /// Content as prefilled when opened (new mail, reply, forward, saved draft): closing it
    /// unchanged doesn't save a draft. `None` for content that exists nowhere else (a send
    /// that failed, crash recovery): that is always kept.
    pub pristine: Option<u64>,
}

/// Commas and semicolons inside a quoted display name belong to the
/// recipient. Keep even an unfinished last address for editing and autosave.
pub(crate) fn recipient_parts(raw: &str) -> impl Iterator<Item = &str> {
    let mut quoted = false;
    let mut escaped = false;
    raw.split(move |c| {
        if escaped {
            escaped = false;
        } else if quoted && c == '\\' {
            escaped = true;
        } else if c == '"' {
            quoted = !quoted;
        } else if !quoted && matches!(c, ',' | ';') {
            return true;
        }
        false
    })
}

/// Contacts suggested for the recipient being typed: the text after the last `,`/`;`.
/// Addresses already in the field are left out; names or addresses where a word starts with
/// the typed text come first ("ann" → Anna before Hartmann).
pub fn autocomplete_matches<'a>(contacts: &'a [Contact], raw_text: &str) -> Vec<&'a Contact> {
    let mut parts: Vec<_> = recipient_parts(raw_text).collect();
    let token = parts.pop().unwrap_or("").trim().to_lowercase();
    if token.chars().count() < 2 {
        return Vec::new();
    }
    let taken: std::collections::HashSet<String> = parts
        .into_iter()
        .map(|p| {
            let addr = p.trim();
            addr.strip_suffix('>')
                .and_then(|v| v.rsplit_once('<'))
                .map_or(addr, |(_, addr)| addr.trim())
                .to_lowercase()
        })
        .collect();
    let word_starts = |hay: &str| {
        hay.split(|c: char| !c.is_alphanumeric())
            .any(|w| w.starts_with(&token))
    };
    // At most four rows are visible. Keep the two ranks in contact order
    // without collecting and sorting an entire address book on every frame.
    let mut preferred = Vec::with_capacity(4);
    let mut later = Vec::with_capacity(4);
    for c in contacts {
        let email = c.email.to_lowercase();
        if email.is_empty() || email == token {
            continue;
        }
        let name = c.display_name.to_lowercase();
        if (!name.contains(&token) && !email.contains(&token)) || taken.contains(&email) {
            continue;
        }
        if word_starts(&name) || word_starts(&email) {
            preferred.push(c);
            if preferred.len() == 4 {
                return preferred;
            }
        } else if later.len() < 4 {
            later.push(c);
        }
    }
    preferred.extend(later.into_iter().take(4 - preferred.len()));
    preferred
}

impl ComposeState {
    /// Tab follows the visible fields top to bottom, including the optional
    /// attachment path above the body and the send time below it.
    pub fn tab_target(&self, current: FocusTarget, backwards: bool) -> FocusTarget {
        use FocusTarget::*;
        let mut order = vec![ComposeTo, ComposeCc, ComposeBcc, ComposeSubject];
        if self.attach_path_open {
            order.push(ComposeAttachPath);
        }
        order.push(ComposeBody);
        if self.schedule_open {
            order.push(ComposeSchedule);
        }
        match order.iter().position(|&field| field == current) {
            Some(i) if backwards => order[(i + order.len() - 1) % order.len()],
            Some(i) => order[(i + 1) % order.len()],
            Option::None => ComposeTo,
        }
    }

    pub fn new() -> Self {
        let mut to = TextInput::new();
        to.focused = false;
        let mut cc = TextInput::new();
        cc.focused = false;
        let mut bcc = TextInput::new();
        bcc.focused = false;
        let mut subject = TextInput::new();
        subject.focused = false;
        let mut attach_path_input = TextInput::new();
        attach_path_input.focused = false;
        Self {
            open: false,
            // Set from an account when compose opens.
            account_id: String::new(),
            account_email: String::new(),
            account_protocol: ProtocolKind::Exchange365,
            to,
            cc,
            bcc,
            subject,
            body: MultiLineBody::new(),
            attachments: Vec::new(),
            attach_path_open: false,
            attach_path_input,
            schedule_open: false,
            schedule_input: TextInput::new(),
            in_reply_to: None,
            sign: false,
            encrypt: false,
            draft_id: None,
            reply_to: None,
            html_signature: None,
            ac_index: None,
            ac_dismissed: false,
            pristine: None,
        }
    }

    fn fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.account_id.hash(&mut h);
        self.to.text().hash(&mut h);
        self.cc.text().hash(&mut h);
        self.bcc.text().hash(&mut h);
        self.subject.text().hash(&mut h);
        self.body.text().hash(&mut h);
        self.attachments.hash(&mut h);
        self.schedule_open
            .then(|| self.schedule_input.text())
            .hash(&mut h);
        (self.sign, self.encrypt).hash(&mut h);
        h.finish()
    }

    /// Remembers the current content as "nothing typed yet".
    pub fn mark_pristine(&mut self) {
        self.pristine = Some(self.fingerprint());
    }

    /// Opened with prefilled content and not changed since.
    pub fn is_unchanged(&self) -> bool {
        self.pristine == Some(self.fingerprint())
    }

    /// Whether `draft`, the current content, holds anything the user wrote that would be lost.
    pub fn has_unsaved(&self, draft: &OutgoingDraft) -> bool {
        draft.has_content() && !self.is_unchanged()
    }

    pub fn set_account(&mut self, acc: &Account) {
        if self.account_id != acc.id {
            self.reply_to = None;
            self.html_signature = None;
        }
        self.account_id = acc.id.clone();
        self.account_email = acc.email.clone();
        self.account_protocol = acc.protocol;
    }

    /// Sends from another account: its signature takes the place of the old account's. A mail
    /// in which nothing was typed yet still counts as untouched.
    pub fn switch_account(
        &mut self,
        acc: &Account,
        old_signature: Option<&str>,
        new_signature: Option<&str>,
    ) {
        let untouched = self.draft_id.is_none() && self.is_unchanged();
        self.set_account(acc);
        self.body.swap_signature(old_signature, new_signature);
        if untouched {
            self.mark_pristine();
        }
    }

    pub fn open_new(&mut self, account: Option<&Account>, signature: Option<&str>) {
        if let Some(acc) = account {
            self.set_account(acc);
        }
        self.to.clear();
        self.cc.clear();
        self.bcc.clear();
        self.subject.clear();
        self.body.clear();
        self.attachments.clear();
        self.attach_path_open = false;
        self.attach_path_input.clear();
        self.schedule_open = false;
        self.schedule_input.clear();
        self.in_reply_to = None;
        self.draft_id = None;
        self.reply_to = None;
        self.html_signature = None;
        self.sign = false;
        self.encrypt = false;
        self.ac_index = None;
        self.ac_dismissed = false;
        self.pristine = None;
        if let Some(sig) = signature.map(str::trim).filter(|s| !s.is_empty()) {
            let expanded = sig.replace("\\n", "\n");
            self.body.insert_str(&format!("\n\n-- \n{expanded}"));
            self.body.row = 0;
            self.body.col = 0;
            self.body.anchor = None;
        }
        self.open = true;
    }

    /// Reopens compose with a draft whose sending failed, so nothing typed is lost.
    pub fn restore_draft(&mut self, draft: &OutgoingDraft, account: Option<&Account>) {
        self.open_new(account, None);
        if account.is_none() {
            self.account_id = draft.account_id.clone();
        }
        self.to.set_text(draft.to.join(", "));
        self.cc.set_text(draft.cc.join(", "));
        self.bcc.set_text(draft.bcc.join(", "));
        self.subject.set_text(draft.subject.clone());
        self.body.insert_str(&draft.body_text);
        self.body.row = 0;
        self.body.col = 0;
        self.attachments = draft.attachments.clone();
        self.in_reply_to = draft.in_reply_to.clone();
        self.draft_id = draft.draft_id.clone();
        self.reply_to = draft.reply_to.clone();
        self.html_signature = draft.html_signature.clone();
        if let Some(raw) = &draft.schedule_input {
            self.schedule_open = true;
            self.schedule_input.set_text(raw);
        }
        self.sign = draft.sign;
        self.encrypt = draft.encrypt;
    }

    pub fn to_draft(&self, account: Option<&AccountConfig>) -> OutgoingDraft {
        let split = |raw: &str| -> Vec<String> {
            recipient_parts(raw)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect()
        };
        OutgoingDraft {
            account_id: self.account_id.clone(),
            to: split(self.to.text()),
            cc: split(self.cc.text()),
            bcc: split(self.bcc.text()),
            subject: self.subject.text().to_string(),
            body_text: self.body.text(),
            in_reply_to: self.in_reply_to.clone(),
            attachments: self.attachments.clone(),
            draft_id: self.draft_id.clone(),
            reply_to: self.reply_to.clone().or_else(|| account?.reply_to.clone()),
            html_signature: self
                .html_signature
                .clone()
                .or_else(|| account?.signature_html_file.clone()),
            sign: self.sign,
            encrypt: self.encrypt,
            schedule_input: self
                .schedule_open
                .then(|| self.schedule_input.text().to_owned()),
        }
    }

    pub fn open_reply(
        &mut self,
        msg: &Message,
        account: Option<&Account>,
        signature: Option<&str>,
    ) {
        self.open_new(account, None);
        // Reply-To wins over From (mailing lists, ticket systems, no-reply senders).
        self.to.set_text(msg.reply_addresses().join(", "));
        self.subject
            .set_text(vexel_mail_core::model::reply_subject(&msg.subject));
        self.in_reply_to = Some(msg.id.clone());
        self.prefill_reply_quote(msg, signature);
    }

    pub fn open_reply_all(
        &mut self,
        msg: &Message,
        account: Option<&Account>,
        signature: Option<&str>,
    ) {
        self.open_reply(msg, account, signature);
        let self_email = self.account_email.to_ascii_lowercase();
        let already_to: Vec<String> = msg
            .reply_addresses()
            .iter()
            .chain(std::iter::once(&msg.sender_email))
            .map(|a| a.to_ascii_lowercase())
            .collect();
        let mut seen = std::collections::HashSet::new();
        let cc_list: Vec<String> = msg
            .recipients
            .iter()
            .map(|r| r.trim())
            .filter(|r| {
                let low = r.to_ascii_lowercase();
                !low.is_empty()
                    && low != self_email
                    && !already_to.contains(&low)
                    && seen.insert(low)
            })
            .map(str::to_string)
            .collect();
        if !cc_list.is_empty() {
            self.cc.set_text(cc_list.join(", "));
        }
    }

    pub fn open_forward(
        &mut self,
        msg: &Message,
        account: Option<&Account>,
        signature: Option<&str>,
    ) {
        self.open_new(account, None);
        self.subject
            .set_text(vexel_mail_core::model::forward_subject(&msg.subject));
        let mut text = String::new();
        if let Some(sig) = signature.map(str::trim).filter(|s| !s.is_empty()) {
            text.push_str("\n\n-- \n");
            text.push_str(&sig.replace("\\n", "\n"));
        }
        // The whole body: forwarding a silently truncated mail (old cap: 1600 chars) is worse
        // than a long compose buffer.
        let header = tf(
            "mail.ui.compose.forward_header",
            &[
                ("from", &msg.sender_display()),
                ("date", &msg.formatted_datetime()),
                ("to", &msg.recipients.join(", ")),
                ("subject", &msg.subject),
            ],
        );
        text.push_str(&format!("\n\n{header}\n\n{}", msg.body_text.trim_end()));
        self.body.insert_str(&text);
        // Forward the attachments that are available locally.
        self.attachments = msg
            .attachments
            .iter()
            .filter_map(|a| a.local_path.clone())
            .filter(|p| std::path::Path::new(p).is_file())
            .collect();
        self.body.row = 0;
        self.body.col = 0;
        self.body.anchor = None;
    }

    pub fn open_mailto(
        &mut self,
        intent: &MailtoIntent,
        account: Option<&Account>,
        signature: Option<&str>,
    ) {
        self.open_new(account, None);
        if !intent.to.is_empty() {
            self.to.set_text(intent.to.join(", "));
        }
        if !intent.cc.is_empty() {
            self.cc.set_text(intent.cc.join(", "));
        }
        if !intent.subject.is_empty() {
            self.subject.set_text(&intent.subject);
        }
        let mut body = intent.body.clone();
        if let Some(sig) = signature.map(str::trim).filter(|s| !s.is_empty()) {
            if !body.is_empty() {
                body.push_str("\n\n");
            }
            body.push_str("-- \n");
            body.push_str(&sig.replace("\\n", "\n"));
        }
        if !body.is_empty() {
            self.body.insert_str(&body);
            self.body.row = 0;
            self.body.col = 0;
            self.body.anchor = None;
        }
    }

    fn prefill_reply_quote(&mut self, msg: &Message, signature: Option<&str>) {
        let mut tail = String::new();
        if let Some(sig) = signature.map(str::trim).filter(|s| !s.is_empty()) {
            tail.push_str("\n\n-- \n");
            tail.push_str(&sig.replace("\\n", "\n"));
        }
        // Quote the whole mail (bounded, for multi-thousand-line newsletters). The old version
        // quoted 14 lines and produced "Am Gestern schrieb …".
        const MAX_QUOTED_LINES: usize = 500;
        let total_lines = msg.body_text.trim_end().lines().count();
        let mut excerpt: String = msg
            .body_text
            .trim_end()
            .lines()
            .take(MAX_QUOTED_LINES)
            .map(|l| {
                let l = l.trim_end();
                if l.starts_with('>') {
                    format!(">{l}")
                } else if l.is_empty() {
                    ">".to_string()
                } else {
                    format!("> {l}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        if total_lines > MAX_QUOTED_LINES {
            excerpt.push_str("\n> […]");
        }
        if !excerpt
            .trim_matches(|c: char| c == '>' || c.is_whitespace())
            .is_empty()
        {
            let intro = tf(
                "mail.ui.compose.quote_header",
                &[
                    ("date", &msg.formatted_datetime()),
                    ("name", &msg.sender_display()),
                ],
            );
            tail.push_str(&format!("\n\n{intro}\n{excerpt}"));
        }
        if !tail.is_empty() {
            self.body.insert_str(&tail);
            self.body.row = 0;
            self.body.col = 0;
            self.body.anchor = None;
        }
    }
}

impl MailRenderer {
    /// Maps a click inside the Compose body textarea to `(row, byte_col)`.
    pub fn compose_click_to_caret(
        &self,
        px: f32,
        py: f32,
        body: &MultiLineBody,
        text: &mut TextEngine,
        theme: &Theme,
        buf_scale: f32,
    ) -> Option<(usize, usize)> {
        if !self.compose_body_rect.contains(px, py) || body.lines.is_empty() {
            return None;
        }
        let rel_y = (py - (self.compose_body_rect.y + self.compose_pad)).max(0.0);
        let vis_row = (rel_y / self.compose_line_h.max(1.0)).floor() as usize;
        let row = self.compose_first_line + vis_row;
        Some(self.compose_caret_in_row(px, row, body, text, theme, buf_scale))
    }

    /// Where the caret goes while the mouse selects text: like a click, but the pointer may
    /// leave the box. Above or below it, that is one row beyond the visible ones, so the text
    /// scrolls along.
    pub fn compose_drag_to_caret(
        &self,
        px: f32,
        py: f32,
        body: &MultiLineBody,
        text: &mut TextEngine,
        theme: &Theme,
        buf_scale: f32,
    ) -> (usize, usize) {
        let rows = (py - (self.compose_body_rect.y + self.compose_pad)) / self.compose_line_h;
        let row = if rows < 0.0 {
            self.compose_first_line.saturating_sub(1)
        } else {
            self.compose_first_line + (rows as usize).min(self.compose_vis_lines)
        };
        self.compose_caret_in_row(px, row, body, text, theme, buf_scale)
    }

    pub fn over_compose_body(&self, px: f32, py: f32) -> bool {
        self.compose_body_rect.contains(px, py)
    }

    /// Mouse wheel at `(px, py)`: scrolls the text under it. Returns whether it moved.
    pub fn scroll_compose_body(&mut self, px: f32, py: f32, delta: f32) -> bool {
        if !self.over_compose_body(px, py) {
            return false;
        }
        let line_h = self.compose_line_h.max(1.0);
        let turned = self.compose_scroll_rest + delta;
        let rows = (turned / line_h).trunc();
        self.compose_scroll_rest = turned - rows * line_h;
        let max = self
            .compose_vrows
            .len()
            .saturating_sub(self.compose_vis_lines);
        let wanted = self
            .compose_first_line
            .checked_add_signed(rows as isize)
            .filter(|first| *first <= max);
        let first = wanted.unwrap_or(if rows < 0.0 { 0 } else { max });
        if wanted.is_none() {
            // At the end: turning back works at once.
            self.compose_scroll_rest = 0.0;
        }
        std::mem::replace(&mut self.compose_first_line, first) != first
    }

    /// Rows that Page Up / Page Down move by.
    pub fn compose_page_rows(&self) -> isize {
        self.compose_vis_lines.saturating_sub(1).max(1) as isize
    }

    /// `(row, byte_col)` in the text for the horizontal position `px` in a visual row (the
    /// last one if there are fewer).
    fn compose_caret_in_row(
        &self,
        px: f32,
        vis_row: usize,
        body: &MultiLineBody,
        text: &mut TextEngine,
        theme: &Theme,
        buf_scale: f32,
    ) -> (usize, usize) {
        let s = ui_layout_scale(buf_scale);
        let rel_x = (px - (self.compose_body_rect.x + self.compose_pad)).max(0.0);
        let style = TextStyle {
            font_family: Some(theme.typography.ui_font.as_str()),
            size: 12.2 * s,
            ..TextStyle::default()
        };
        let Some(&(row, a, b)) = self
            .compose_vrows
            .get(vis_row)
            .or(self.compose_vrows.last())
        else {
            let row = vis_row.min(body.lines.len().saturating_sub(1));
            let line = body.lines.get(row).map_or("", String::as_str);
            return (row, text.byte_offset_for_x(line, rel_x, style));
        };
        let Some(line) = body.lines.get(row) else {
            return (body.lines.len().saturating_sub(1), 0);
        };
        let (a, b) = (a.min(line.len()), b.min(line.len()));
        if !line.is_char_boundary(a) || !line.is_char_boundary(b) {
            return (row, 0);
        }
        let mut col = a + text.byte_offset_for_x(&line[a..b], rel_x, style);
        // Clicking right of a wrapped segment that ends in a space puts the caret before the
        // space, not at the start of the next visual row.
        if col == b && b < line.len() && line[..b].ends_with(' ') {
            col = b - 1;
        }
        (row, col)
    }

    /// Caret target `rows` *visual* (soft-wrapped) rows below the caret (above, if negative),
    /// so Up/Down walk through a wrapped paragraph instead of jumping over it. `goal_x` keeps the horizontal
    /// position stable over repeated presses. Returns the new `(row, col)` and the x used;
    /// `None` when the caret is already on the first/last visual row or the wrap layout is
    /// stale (the caller then falls back to logical-line movement).
    #[allow(clippy::too_many_arguments)]
    pub fn compose_vertical_target(
        &self,
        body: &MultiLineBody,
        rows: isize,
        goal_x: Option<f32>,
        text: &mut TextEngine,
        theme: &Theme,
        buf_scale: f32,
    ) -> Option<((usize, usize), f32)> {
        let key = self.compose_wrap_key?;
        let hash = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            body.lines.hash(&mut h);
            h.finish()
        };
        if key.0 != hash {
            return None;
        }
        let s = ui_layout_scale(buf_scale);
        let style = TextStyle {
            font_family: Some(theme.typography.ui_font.as_str()),
            size: 12.2 * s,
            ..TextStyle::default()
        };
        let segment = |idx: usize| -> Option<(usize, usize, usize, &str)> {
            let &(row, a, b) = self.compose_vrows.get(idx)?;
            let line = body.lines.get(row)?;
            (a <= b && b <= line.len() && line.is_char_boundary(a) && line.is_char_boundary(b))
                .then_some((row, a, b, line.as_str()))
        };
        let (row, col) = (body.row, body.col);
        let cur = self
            .compose_vrows
            .iter()
            .rposition(|&(r, a, _)| r == row && a <= col)?;
        let (_, ca, cb, cline) = segment(cur)?;
        let x = match goal_x {
            Some(x) => x,
            None => text.measure_width(&cline[ca..col.clamp(ca, cb)], style),
        };
        let last = self.compose_vrows.len().saturating_sub(1);
        let target = cur.saturating_add_signed(rows).min(last);
        if target == cur {
            return None;
        }
        let (trow, ta, tb, tline) = segment(target)?;
        let mut tcol = ta + text.byte_offset_for_x(&tline[ta..tb], x, style);
        // The end of a wrapped (non-final) segment is drawn at the start of the next visual
        // row; stay on the target row by stopping before its last character.
        if tcol >= tb && tb < tline.len() {
            tcol = tline[ta..tb]
                .char_indices()
                .last()
                .map_or(ta, |(i, _)| ta + i);
        }
        Some(((trow, tcol.min(tb)), x))
    }

    pub(super) fn render_compose_modal(
        &mut self,
        canvas: &mut Canvas,
        text: &mut TextEngine,
        input: &MailRenderInput<'_>,
        compose: &mut ComposeState,
        ctx: &RenderCtx<'_>,
    ) {
        let RenderCtx {
            theme,
            w,
            h,
            s,
            toolbar_h,
            status_h,
            mx,
            my,
            c_bg,
            c_surface,
            c_titlebar,
            c_border_soft,
            c_hover,
            c_accent,
            c_accent_soft,
            c_accent_border,
            c_accent_text,
            c_text,
            c_text_sec,
            c_text_muted,
            c_err,
            c_info,
            acc_palette,
            ui_font,
            mono_font,
            ..
        } = *ctx;

        if !compose.open && self.compose_wrap_key.is_some() {
            self.compose_wrap_key = None;
            self.compose_wrap_probes.clear();
            self.compose_line_wraps.clear();
            self.compose_followed = None;
        }
        if compose.open {
            self.hits
                .push((UiRect::new(0.0, 0.0, w, h), UiHit::ModalBackdrop));
            let mw = (576.0 * s).min(w - 32.0 * s);
            let mh = (412.0 * s).min(h - 52.0 * s);
            let mx0 = (w - mw - 18.0 * s).max(16.0 * s);
            let my0 = (h - status_h - mh - 12.0 * s).max(toolbar_h + 8.0 * s);

            // Subtle backdrop scrim
            canvas.fill_rect(0.0, 0.0, w, h, Color::rgba(10, 12, 20, 110));

            canvas.fill_rounded_rect(mx0, my0, mw, mh, 8.0 * s, c_titlebar);
            canvas.stroke_rounded_rect(mx0, my0, mw, mh, 8.0 * s, 1.0, c_accent_border);

            let head_h = 34.0 * s;
            canvas.fill_rounded_rect_corners(
                mx0 + 1.0,
                my0 + 1.0,
                mw - 2.0,
                head_h,
                7.0 * s,
                7.0 * s,
                0.0,
                0.0,
                c_surface,
            );
            canvas.fill_rect(mx0, my0 + head_h, mw, 1.0, c_border_soft);

            text.draw_text(
                canvas,
                &t("mail.ui.compose.title"),
                (mx0 + 12.0 * s) as i32,
                my0 as i32,
                (mw - 50.0 * s) as i32,
                head_h as i32,
                TextStyle {
                    font_family: ui_font,
                    size: 12.2 * s,
                    bold: true,
                    color: c_text,
                    ..TextStyle::default()
                },
            );

            let close_r = UiRect::new(mx0 + mw - 30.0 * s, my0 + 5.0 * s, 24.0 * s, 24.0 * s);
            if close_r.contains(mx, my) {
                canvas.fill_rounded_rect(
                    close_r.x,
                    close_r.y,
                    close_r.w,
                    close_r.h,
                    4.0 * s,
                    c_hover,
                );
            }
            text.draw_text(
                canvas,
                "✕",
                close_r.x as i32,
                close_r.y as i32,
                close_r.w as i32,
                close_r.h as i32,
                TextStyle {
                    font_family: ui_font,
                    size: 12.0 * s,
                    color: c_text_sec,
                    align: TextAlign::Center,
                    ..TextStyle::default()
                },
            );
            self.hits.push((close_r, UiHit::ComposeClose));

            let mut fy = my0 + head_h + 10.0 * s;
            let lbl_w = 58.0 * s;
            let field_x = mx0 + 12.0 * s + lbl_w;
            let field_w = mw - 24.0 * s - lbl_w;
            let field_h = 26.0 * s;

            // Von row (read-only account display)
            text.draw_text(
                canvas,
                &t("mail.ui.compose.from"),
                (mx0 + 12.0 * s) as i32,
                fy as i32,
                lbl_w as i32,
                (20.0 * s) as i32,
                TextStyle {
                    font_family: ui_font,
                    size: 11.5 * s,
                    color: c_text_muted,
                    ..TextStyle::default()
                },
            );
            // Von row (clickable sender account switcher!)
            let from_r = UiRect::new(field_x, fy - 2.0 * s, field_w, 24.0 * s);
            if from_r.contains(mx, my) && input.accounts.len() > 1 {
                canvas.fill_rounded_rect(from_r.x, from_r.y, from_r.w, from_r.h, 4.0 * s, c_hover);
            }
            let switch_hint = if input.accounts.len() > 1 {
                format!("{}  ▾", compose.account_email)
            } else {
                compose.account_email.clone()
            };
            text.draw_ellipsized(
                canvas,
                &switch_hint,
                (field_x + 4.0 * s) as i32,
                fy as i32,
                (field_w - 48.0 * s) as i32,
                (20.0 * s) as i32,
                TextStyle {
                    font_family: ui_font,
                    size: 11.4 * s,
                    color: c_text,
                    ..TextStyle::default()
                },
            );
            let dot = 7.0 * s;
            canvas.fill_rounded_rect(
                mx0 + mw - 24.0 * s,
                fy + (20.0 * s - dot) * 0.5,
                dot,
                dot,
                dot * 0.5,
                account_color(
                    input.accounts,
                    input.account_colors,
                    &compose.account_id,
                    &acc_palette,
                ),
            );
            if input.accounts.len() > 1 {
                self.hits.push((from_r, UiHit::ComposeCycleAccount));
            }
            fy += 26.0 * s;

            // An field
            text.draw_text(
                canvas,
                &t("mail.ui.compose.to"),
                (mx0 + 12.0 * s) as i32,
                fy as i32,
                lbl_w as i32,
                field_h as i32,
                TextStyle {
                    font_family: ui_font,
                    size: 11.5 * s,
                    color: c_text_muted,
                    ..TextStyle::default()
                },
            );
            compose.to.focused = input.focus == FocusTarget::ComposeTo;
            let to_res = compose.to.render(
                canvas,
                text,
                field_x,
                fy,
                field_w,
                field_h,
                s,
                theme,
                &t("mail.ui.compose.to_placeholder"),
                12.0 * s,
                None,
            );
            self.hits.push((to_res.box_rect, UiHit::ComposeFieldTo));
            if let Some(act) = to_res.action_rect {
                self.hits
                    .push((act, UiHit::ComposeClearField(FocusTarget::ComposeTo)));
            }
            let to_bottom_y = fy + field_h;
            fy += field_h + 6.0 * s;

            // CC field
            text.draw_text(
                canvas,
                "CC",
                (mx0 + 12.0 * s) as i32,
                fy as i32,
                lbl_w as i32,
                field_h as i32,
                TextStyle {
                    font_family: ui_font,
                    size: 11.5 * s,
                    color: c_text_muted,
                    ..TextStyle::default()
                },
            );
            compose.cc.focused = input.focus == FocusTarget::ComposeCc;
            let cc_res = compose.cc.render(
                canvas,
                text,
                field_x,
                fy,
                field_w,
                field_h,
                s,
                theme,
                &t("mail.ui.compose.cc_placeholder"),
                11.8 * s,
                None,
            );
            self.hits.push((cc_res.box_rect, UiHit::ComposeFieldCc));
            if let Some(act) = cc_res.action_rect {
                self.hits
                    .push((act, UiHit::ComposeClearField(FocusTarget::ComposeCc)));
            }
            let cc_bottom_y = fy + field_h;
            fy += field_h + 6.0 * s;

            // BCC field
            text.draw_text(
                canvas,
                "BCC",
                (mx0 + 12.0 * s) as i32,
                fy as i32,
                lbl_w as i32,
                field_h as i32,
                TextStyle {
                    font_family: ui_font,
                    size: 11.5 * s,
                    color: c_text_muted,
                    ..TextStyle::default()
                },
            );
            compose.bcc.focused = input.focus == FocusTarget::ComposeBcc;
            let bcc_res = compose.bcc.render(
                canvas,
                text,
                field_x,
                fy,
                field_w,
                field_h,
                s,
                theme,
                &t("mail.ui.compose.bcc_placeholder"),
                11.8 * s,
                None,
            );
            self.hits.push((bcc_res.box_rect, UiHit::ComposeFieldBcc));
            if let Some(act) = bcc_res.action_rect {
                self.hits
                    .push((act, UiHit::ComposeClearField(FocusTarget::ComposeBcc)));
            }
            let bcc_bottom_y = fy + field_h;
            fy += field_h + 6.0 * s;

            // Betreff field
            text.draw_text(
                canvas,
                &t("mail.ui.compose.subject"),
                (mx0 + 12.0 * s) as i32,
                fy as i32,
                lbl_w as i32,
                field_h as i32,
                TextStyle {
                    font_family: ui_font,
                    size: 11.5 * s,
                    color: c_text_muted,
                    ..TextStyle::default()
                },
            );
            compose.subject.focused = input.focus == FocusTarget::ComposeSubject;
            let subj_res = compose.subject.render(
                canvas,
                text,
                field_x,
                fy,
                field_w,
                field_h,
                s,
                theme,
                &t("mail.ui.compose.subject_placeholder"),
                12.0 * s,
                None,
            );
            self.hits
                .push((subj_res.box_rect, UiHit::ComposeFieldSubject));
            if let Some(act) = subj_res.action_rect {
                self.hits
                    .push((act, UiHit::ComposeClearField(FocusTarget::ComposeSubject)));
            }
            fy += field_h + 6.0 * s;

            // Rich formatting bar + `+ Anhang` button
            let fmt_h = 22.0 * s;
            let mut fbx = mx0 + 12.0 * s;
            for (lbl, fmt, fw, bold) in [
                ("B".to_string(), ComposeFormat::Bold, 24.0 * s, true),
                ("I".to_string(), ComposeFormat::Italic, 24.0 * s, false),
                ("</>".to_string(), ComposeFormat::Code, 34.0 * s, false),
                (
                    t("mail.ui.compose.list"),
                    ComposeFormat::List,
                    52.0 * s,
                    false,
                ),
                (
                    t("mail.ui.compose.quote"),
                    ComposeFormat::Quote,
                    52.0 * s,
                    false,
                ),
            ] {
                let r = UiRect::new(fbx, fy, fw, fmt_h);
                let hov = r.contains(mx, my);
                canvas.fill_rounded_rect(
                    r.x,
                    r.y,
                    r.w,
                    r.h,
                    4.0 * s,
                    if hov { c_accent_soft } else { c_surface },
                );
                canvas.stroke_rounded_rect(r.x, r.y, r.w, r.h, 4.0 * s, 1.0, c_border_soft);
                text.draw_text(
                    canvas,
                    &lbl,
                    r.x as i32,
                    r.y as i32,
                    r.w as i32,
                    r.h as i32,
                    TextStyle {
                        font_family: if fmt == ComposeFormat::Code {
                            mono_font
                        } else {
                            ui_font
                        },
                        monospace: fmt == ComposeFormat::Code,
                        size: 10.8 * s,
                        bold,
                        color: if hov { c_accent } else { c_text_sec },
                        align: TextAlign::Center,
                    },
                );
                self.hits.push((r, UiHit::ComposeFormatBtn(fmt)));
                fbx += fw + 4.0 * s;
            }

            let att_btn_r = UiRect::new(fbx + 4.0 * s, fy, 74.0 * s, fmt_h);
            draw_subtle_button(
                canvas,
                text,
                att_btn_r,
                &t("mail.ui.compose.attach"),
                att_btn_r.contains(mx, my),
                c_surface,
                c_accent_soft,
                c_border_soft,
                c_text_sec,
                ui_font,
                10.6 * s,
                s,
            );
            self.hits.push((att_btn_r, UiHit::ComposeAddAttachment));
            fbx = att_btn_r.x + att_btn_r.w + 4.0 * s;
            let img_btn_r = UiRect::new(fbx, fy, 62.0 * s, fmt_h);
            draw_subtle_button(
                canvas,
                text,
                img_btn_r,
                &t("mail.ui.compose.image"),
                img_btn_r.contains(mx, my),
                c_surface,
                c_accent_soft,
                c_border_soft,
                c_text_sec,
                ui_font,
                10.6 * s,
                s,
            );
            self.hits.push((img_btn_r, UiHit::ComposeInsertImage));
            fbx = img_btn_r.x + img_btn_r.w + 4.0 * s;
            let spell_btn_w = (text.measure_width(
                input.spell_label,
                TextStyle {
                    font_family: ui_font,
                    size: 10.6 * s,
                    ..TextStyle::default()
                },
            ) + 16.0 * s)
                .clamp(44.0 * s, 110.0 * s);
            let spell_btn_r = UiRect::new(fbx, fy, spell_btn_w, fmt_h);
            draw_subtle_button(
                canvas,
                text,
                spell_btn_r,
                input.spell_label,
                spell_btn_r.contains(mx, my),
                c_surface,
                c_accent_soft,
                c_border_soft,
                if input.spell.is_some() {
                    c_accent
                } else {
                    c_text_muted
                },
                ui_font,
                10.6 * s,
                s,
            );
            self.hits.push((spell_btn_r, UiHit::SpellToggle));
            fbx = spell_btn_r.x + spell_btn_r.w + 6.0 * s;

            // Misspelled word at the caret: its suggestions replace the format hint.
            let caret_word = input.spell.and_then(|cache| {
                let (row, col) = (compose.body.row, compose.body.col);
                let checkable = crate::spell::checkable_lines(&compose.body.lines);
                if !checkable.get(row).copied().unwrap_or(false) {
                    return None;
                }
                let line = compose.body.lines.get(row)?;
                let (a, b) = crate::spell::spell_tokens(line)
                    .into_iter()
                    .find(|&(a, b)| a <= col && col <= b)?;
                let sugg = cache.get(&line[a..b])?.as_ref()?;
                Some((line[a..b].to_string(), sugg.clone()))
            });
            if let Some((word, sugg)) = caret_word {
                let chip_style = TextStyle {
                    font_family: ui_font,
                    size: 10.6 * s,
                    ..TextStyle::default()
                };
                let right = mx0 + mw - 12.0 * s;
                let mut cx = fbx + 4.0 * s;
                let mut chips: Vec<(String, UiHit, Color)> = sugg
                    .iter()
                    .take(4)
                    .map(|w| (w.clone(), UiHit::SpellReplace(w.clone()), c_accent))
                    .collect();
                if chips.is_empty() {
                    chips.push((
                        t("mail.ui.compose.no_suggestions"),
                        UiHit::ComposeFieldBody,
                        c_text_muted,
                    ));
                }
                // Priority when room is short: best suggestion, then "learn", then the rest;
                // shown in reading order (suggestions first).
                chips.push((
                    tf("mail.ui.compose.learn_word", &[("word", &word)]),
                    UiHit::SpellAddWord,
                    c_text_sec,
                ));
                let learn_idx = chips.len() - 1;
                let mut priority: Vec<usize> = (0..chips.len()).collect();
                if learn_idx > 1 {
                    priority.retain(|&i| i != learn_idx);
                    priority.insert(1, learn_idx);
                }
                let mut used = 0.0;
                let mut keep = vec![false; chips.len()];
                for i in priority {
                    let w = text.measure_width(&chips[i].0, chip_style) + 18.0 * s;
                    if cx + used + w > right {
                        break;
                    }
                    used += w;
                    keep[i] = true;
                }
                let fitted: Vec<_> = chips
                    .into_iter()
                    .zip(keep)
                    .filter_map(|(chip, k)| k.then_some(chip))
                    .collect();
                for (label, hit, fg) in fitted {
                    let w = text.measure_width(&label, chip_style) + 14.0 * s;
                    if cx + w > right {
                        break;
                    }
                    let r = UiRect::new(cx, fy, w, fmt_h);
                    draw_subtle_button(
                        canvas,
                        text,
                        r,
                        &label,
                        r.contains(mx, my),
                        c_surface,
                        c_accent_soft,
                        c_border_soft,
                        fg,
                        ui_font,
                        10.6 * s,
                        s,
                    );
                    self.hits.push((r, hit));
                    cx += w + 4.0 * s;
                }
            } else {
                // Right-aligned hint, shortened (or left out) when the buttons leave too little room.
                let hint_style = TextStyle {
                    font_family: mono_font,
                    monospace: true,
                    size: 9.6 * s,
                    color: c_text_muted,
                    align: TextAlign::Right,
                    ..TextStyle::default()
                };
                let room = mx0 + mw - 12.0 * s - fbx;
                // "Strg" / "Ctrl" as the language names the key.
                let keys = format!("{}+B/I/E · Markdown", t("mail.settings.keys.ctrl"));
                let hint = [keys.as_str(), "Markdown"]
                    .into_iter()
                    .find(|h| text.measure_width(h, hint_style) <= room);
                if let Some(hint) = hint {
                    text.draw_text(
                        canvas,
                        hint,
                        fbx as i32,
                        fy as i32,
                        room as i32,
                        fmt_h as i32,
                        hint_style,
                    );
                }
            }
            fy += fmt_h + 6.0 * s;

            // Optional inline attachment file-path bar (works everywhere, even without zenity/kdialog)
            if compose.attach_path_open {
                let add_w = 80.0 * s;
                compose.attach_path_input.focused = input.focus == FocusTarget::ComposeAttachPath;
                let pr = compose.attach_path_input.render(
                    canvas,
                    text,
                    mx0 + 12.0 * s,
                    fy,
                    mw - 32.0 * s - add_w,
                    24.0 * s,
                    s,
                    theme,
                    &t("mail.ui.compose.attach_path_placeholder"),
                    11.0 * s,
                    None,
                );
                self.hits.push((pr.box_rect, UiHit::ComposeAttachPathField));
                let ok_r = UiRect::new(mx0 + mw - 12.0 * s - add_w, fy, add_w, 24.0 * s);
                draw_subtle_button(
                    canvas,
                    text,
                    ok_r,
                    &t("mail.ui.compose.attach_confirm"),
                    ok_r.contains(mx, my),
                    c_surface,
                    c_accent_soft,
                    c_accent_border,
                    c_accent,
                    ui_font,
                    10.8 * s,
                    s,
                );
                self.hits.push((ok_r, UiHit::ComposeAttachPathConfirm));
                fy += 30.0 * s;
            }

            // Attached files: chips in up to three rows. What does not fit is counted in a
            // "+n" at the end (only the first row was drawn before, the rest was invisible).
            if !compose.attachments.is_empty() {
                const MAX_ROWS: usize = 3;
                let (left, right) = (mx0 + 12.0 * s, mx0 + mw - 12.0 * s);
                let ch = 20.0 * s;
                let chip_style = TextStyle {
                    font_family: ui_font,
                    size: 10.4 * s,
                    ..TextStyle::default()
                };
                // (label, x, row, width)
                let mut chips: Vec<(String, f32, usize, f32)> = Vec::new();
                let (mut cx, mut row) = (left, 0usize);
                for path in &compose.attachments {
                    let fname = std::path::Path::new(path)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or(path);
                    let lbl = super::clip_label(&format!("📎 {fname}  ✕")).into_owned();
                    let cw = (text.measure_width(&lbl, chip_style) + 14.0 * s).min(right - left);
                    if cx > left && cx + cw > right {
                        cx = left;
                        row += 1;
                    }
                    chips.push((lbl, cx, row, cw));
                    cx += cw + 5.0 * s;
                }
                let total = chips.len();
                chips.retain(|c| c.2 < MAX_ROWS);
                let mut more = None;
                while chips.len() < total {
                    let lbl = format!("+{}", total - chips.len());
                    let w = text.measure_width(&lbl, chip_style) + 14.0 * s;
                    let end = chips.last().map_or(left, |c| c.1 + c.3 + 5.0 * s);
                    if end + w <= right || chips.len() <= 1 {
                        more = Some((lbl, end.min(right - w), w));
                        break;
                    }
                    chips.pop();
                }
                let rows = chips.last().map_or(1, |c| c.2 + 1);
                for (idx, (lbl, x, row, cw)) in chips.iter().enumerate() {
                    let r = UiRect::new(*x, fy + *row as f32 * (ch + 4.0 * s), *cw, ch);
                    draw_subtle_button(
                        canvas,
                        text,
                        r,
                        lbl,
                        r.contains(mx, my),
                        c_surface,
                        c_err.with_alpha(36),
                        c_border_soft,
                        if r.contains(mx, my) { c_err } else { c_info },
                        ui_font,
                        10.4 * s,
                        s,
                    );
                    self.hits.push((r, UiHit::ComposeRemoveAttachment(idx)));
                }
                if let Some((lbl, x, w)) = more {
                    text.draw_text(
                        canvas,
                        &lbl,
                        x as i32,
                        (fy + (rows - 1) as f32 * (ch + 4.0 * s)) as i32,
                        w as i32,
                        ch as i32,
                        TextStyle {
                            color: c_text_muted,
                            align: TextAlign::Center,
                            ..chip_style
                        },
                    );
                }
                fy += rows as f32 * (ch + 4.0 * s) + 2.0 * s;
            }

            // Multi-line top-aligned Nachricht textarea with selection highlight & click-to-caret
            let foot_h = 40.0 * s;
            let sched_h = if compose.schedule_open {
                (32.0 * s).round()
            } else {
                0.0
            };
            let body_box_h = (my0 + mh - foot_h - sched_h - fy - 8.0 * s).max(60.0 * s);
            let body_rect = UiRect::new(mx0 + 12.0 * s, fy, mw - 24.0 * s, body_box_h);
            let body_focused = input.focus == FocusTarget::ComposeBody;
            canvas.fill_rounded_rect(
                body_rect.x,
                body_rect.y,
                body_rect.w,
                body_rect.h,
                6.0 * s,
                c_bg,
            );
            canvas.stroke_rounded_rect(
                body_rect.x,
                body_rect.y,
                body_rect.w,
                body_rect.h,
                6.0 * s,
                if body_focused { 1.5 } else { 1.0 },
                if body_focused {
                    c_accent
                } else {
                    c_border_soft
                },
            );

            let pad_in = 10.0 * s;
            let line_h = 18.0 * s;
            let max_vis_lines = ((body_rect.h - pad_in * 2.0) / line_h).floor().max(1.0) as usize;
            let text_style = TextStyle {
                font_family: ui_font,
                size: 12.2 * s,
                color: c_text,
                ..TextStyle::default()
            };
            let inner_w = (body_rect.w - pad_in * 2.0).max(20.0);

            // Soft wrap: long lines (e.g. quoted paragraphs) used to be cut off with "…" and the
            // caret ran out of the box. Rows are re-wrapped only when text or width change, and
            // then only the lines that are new: wrapping means shaping, and re-shaping a
            // 500-line quote on every keystroke took about a second.
            let wrap_key = {
                use std::hash::{Hash, Hasher};
                let mut h = std::collections::hash_map::DefaultHasher::new();
                compose.body.lines.hash(&mut h);
                let mut layout = std::collections::hash_map::DefaultHasher::new();
                (inner_w.to_bits(), s.to_bits(), ui_font).hash(&mut layout);
                (h.finish(), layout.finish())
            };
            if self.compose_wrap_key != Some(wrap_key) {
                let mut known = std::mem::take(&mut self.compose_line_wraps);
                if self.compose_wrap_key.map(|k| k.1) != Some(wrap_key.1) {
                    known.clear();
                    self.compose_wrap_probes.clear();
                }
                self.compose_vrows.clear();
                for (row, line) in compose.body.lines.iter().enumerate() {
                    let segs = match self.compose_line_wraps.get(line.as_str()) {
                        Some(segs) => segs.clone(),
                        None => {
                            let segs = known.remove(line.as_str()).unwrap_or_else(|| {
                                wrap_line_with_probes(
                                    text,
                                    line,
                                    inner_w,
                                    text_style,
                                    Some(&mut self.compose_wrap_probes),
                                )
                                .into()
                            });
                            self.compose_line_wraps.insert(line.clone(), segs.clone());
                            segs
                        }
                    };
                    self.compose_vrows
                        .extend(segs.iter().map(|&(a, b)| (row, a, b)));
                }
                self.compose_wrap_key = Some(wrap_key);
            }
            let (caret_row, caret_col) = (compose.body.row, compose.body.col);
            let caret_vis = self
                .compose_vrows
                .iter()
                .rposition(|&(r, a, _)| r == caret_row && a <= caret_col)
                .unwrap_or(0);
            // Scroll only as far as needed to keep the caret in view (it used to be pinned to
            // the bottom row, so every Up key moved the whole text).
            let mut first_line = self
                .compose_first_line
                .min(self.compose_vrows.len().saturating_sub(max_vis_lines));
            let follow = Some((caret_row, caret_col, wrap_key, max_vis_lines));
            if self.compose_followed != follow {
                self.compose_followed = follow;
                self.compose_scroll_rest = 0.0;
                if caret_vis < first_line {
                    first_line = caret_vis;
                } else if caret_vis >= first_line + max_vis_lines {
                    first_line = caret_vis + 1 - max_vis_lines;
                }
            }

            self.compose_body_rect = body_rect;
            self.compose_vis_lines = max_vis_lines;
            self.compose_first_line = first_line;
            self.compose_line_h = line_h;
            self.compose_pad = pad_in;

            if compose.body.is_empty() {
                text.draw_ellipsized(
                    canvas,
                    &t("mail.ui.compose.body_placeholder"),
                    (body_rect.x + pad_in) as i32,
                    (body_rect.y + pad_in) as i32,
                    (body_rect.w - pad_in * 2.0) as i32,
                    line_h as i32,
                    TextStyle {
                        font_family: ui_font,
                        size: 12.0 * s,
                        color: c_text_muted,
                        ..TextStyle::default()
                    },
                );
                if body_focused {
                    canvas.fill_rect(
                        body_rect.x + pad_in,
                        body_rect.y + pad_in + 2.0 * s,
                        1.5 * s,
                        14.0 * s,
                        c_accent,
                    );
                }
            } else {
                let sel_range = compose.body.selection_range();
                let sel_color = c_accent.with_alpha(82);
                let visible_end = (first_line + max_vis_lines).min(self.compose_vrows.len());
                let spell_lines = input
                    .spell
                    .map(|_| crate::spell::checkable_lines(&compose.body.lines));

                for vis_idx in first_line..visible_end {
                    let (line_idx, a, b) = self.compose_vrows[vis_idx];
                    let ly = body_rect.y + pad_in + ((vis_idx - first_line) as f32) * line_h;
                    let line_str = &compose.body.lines[line_idx];
                    let seg = &line_str[a..b];

                    // Selection highlight on this visual row
                    if let Some(((r0, c0), (r1, c1))) = sel_range {
                        if line_idx >= r0 && line_idx <= r1 {
                            let s0 = if line_idx == r0 { c0 } else { 0 };
                            let s1 = if line_idx == r1 { c1 } else { line_str.len() };
                            let (h0, h1) = (s0.clamp(a, b), s1.clamp(a, b));
                            let x0 = text.measure_width(&line_str[a..h0], text_style);
                            let mut x1 = text.measure_width(&line_str[a..h1], text_style);
                            // Selection continues onto the next logical line: show the newline.
                            if line_idx < r1 && b == line_str.len() {
                                x1 += 6.0 * s;
                            }
                            let x1 = x1.min(inner_w);
                            if x1 > x0 {
                                canvas.fill_rounded_rect(
                                    body_rect.x + pad_in + x0,
                                    ly + 1.0 * s,
                                    (x1 - x0).max(2.0),
                                    line_h - 2.0 * s,
                                    3.0 * s,
                                    sel_color,
                                );
                            }
                        }
                    }

                    if !seg.is_empty() {
                        text.draw_ellipsized(
                            canvas,
                            seg,
                            (body_rect.x + pad_in) as i32,
                            ly as i32,
                            (inner_w + 2.0 * s) as i32,
                            line_h as i32,
                            text_style,
                        );
                    }
                    if let (Some(cache), Some(ok)) = (input.spell, spell_lines.as_ref()) {
                        if ok.get(line_idx).copied().unwrap_or(false) {
                            for (ta, tb) in crate::spell::spell_tokens(line_str) {
                                // Not the word being typed right now.
                                let typing =
                                    body_focused && line_idx == caret_row && tb == caret_col;
                                if ta < a
                                    || tb > b
                                    || typing
                                    || !matches!(cache.get(&line_str[ta..tb]), Some(Some(_)))
                                {
                                    continue;
                                }
                                let x0 = body_rect.x
                                    + pad_in
                                    + text.measure_width(&line_str[a..ta], text_style);
                                let x1 = (body_rect.x
                                    + pad_in
                                    + text.measure_width(&line_str[a..tb], text_style))
                                .min(body_rect.x + body_rect.w - pad_in);
                                let base = ly + line_h - 3.0 * s;
                                let step = 2.0 * s;
                                let mut x = x0;
                                let mut up = false;
                                while x < x1 {
                                    let w = step.min(x1 - x);
                                    canvas.fill_rect(
                                        x,
                                        if up { base - 1.0 * s } else { base },
                                        w,
                                        1.2 * s,
                                        c_err,
                                    );
                                    up = !up;
                                    x += step;
                                }
                            }
                        }
                    }
                    if body_focused && vis_idx == caret_vis {
                        let c = caret_col.clamp(a, line_str.len());
                        let c = if line_str.is_char_boundary(c) { c } else { a };
                        let caret_dx = text.measure_width(&line_str[a..c], text_style);
                        let caret_x = (body_rect.x + pad_in + caret_dx)
                            .min(body_rect.x + body_rect.w - pad_in);
                        canvas.fill_rect(caret_x, ly + 2.0 * s, 1.5 * s, 14.0 * s, c_accent);
                    }
                }
            }
            self.hits.push((body_rect, UiHit::ComposeFieldBody));

            // Footer
            let foot_y = my0 + mh - foot_h;
            if compose.schedule_open {
                let sch_h = (32.0 * s).round();
                let sch_y = foot_y - sch_h;
                canvas.fill_rect(mx0 + 1.0, sch_y, mw - 2.0, sch_h, c_titlebar);
                canvas.fill_rect(mx0, sch_y, mw, 1.0, c_border_soft);
                compose.schedule_input.focused = input.focus == FocusTarget::ComposeSchedule;
                let res = compose.schedule_input.render(
                    canvas,
                    text,
                    mx0 + 12.0 * s,
                    sch_y + 4.0 * s,
                    mw - 24.0 * s,
                    24.0 * s,
                    s,
                    theme,
                    &t("mail.ui.compose.schedule_placeholder"),
                    11.2 * s,
                    None,
                );
                self.hits.push((res.box_rect, UiHit::ComposeScheduleField));
            }
            canvas.fill_rounded_rect_corners(
                mx0 + 1.0,
                foot_y,
                mw - 2.0,
                foot_h - 1.0,
                0.0,
                0.0,
                7.0 * s,
                7.0 * s,
                c_surface,
            );
            canvas.fill_rect(mx0, foot_y, mw, 1.0, c_border_soft);

            let send_w = 88.0 * s;
            let disc_w = 82.0 * s;
            let save_w = 84.0 * s;
            let sched_w = 30.0 * s;
            let b_y = foot_y + (foot_h - 26.0 * s) * 0.5;
            let send_r = UiRect::new(mx0 + mw - 12.0 * s - send_w, b_y, send_w, 26.0 * s);
            let save_r = UiRect::new(send_r.x - 8.0 * s - save_w, b_y, save_w, 26.0 * s);
            let disc_r = UiRect::new(save_r.x - 8.0 * s - disc_w, b_y, disc_w, 26.0 * s);
            let sched_r = UiRect::new(disc_r.x - 6.0 * s - sched_w, b_y, sched_w, 26.0 * s);
            draw_subtle_button(
                canvas,
                text,
                sched_r,
                &t("mail.ui.compose.schedule_btn"),
                sched_r.contains(mx, my) || compose.schedule_open,
                if compose.schedule_open {
                    c_accent_soft
                } else {
                    c_bg
                },
                c_hover,
                if compose.schedule_open {
                    c_accent
                } else {
                    c_border_soft
                },
                if compose.schedule_open {
                    c_accent
                } else {
                    c_text_sec
                },
                ui_font,
                11.8 * s,
                s,
            );
            self.hits.push((sched_r, UiHit::ComposeToggleSchedule));
            draw_subtle_button(
                canvas,
                text,
                save_r,
                &t("mail.ui.compose.save"),
                save_r.contains(mx, my),
                c_bg,
                c_hover,
                c_border_soft,
                c_text,
                ui_font,
                11.8 * s,
                s,
            );
            self.hits.push((save_r, UiHit::ComposeSaveDraft));
            let discard_armed = input.armed_delete == Some(&UiHit::ComposeDiscard);

            draw_subtle_button(
                canvas,
                text,
                disc_r,
                &if discard_armed {
                    t("mail.ui.compose.discard_confirm")
                } else {
                    t("mail.ui.compose.discard")
                },
                disc_r.contains(mx, my) || discard_armed,
                c_bg,
                c_err.with_alpha(36),
                c_border_soft,
                if discard_armed { c_err } else { c_text_sec },
                ui_font,
                11.8 * s,
                s,
            );
            canvas.fill_rounded_rect(send_r.x, send_r.y, send_r.w, send_r.h, 5.0 * s, c_accent);
            text.draw_text(
                canvas,
                &if compose.schedule_open {
                    t("mail.ui.compose.schedule_send")
                } else {
                    t("mail.ui.compose.send")
                },
                send_r.x as i32,
                send_r.y as i32,
                send_r.w as i32,
                send_r.h as i32,
                TextStyle {
                    font_family: ui_font,
                    size: 12.0 * s,
                    bold: true,
                    color: c_accent_text,
                    align: TextAlign::Center,
                    ..TextStyle::default()
                },
            );
            self.hits.push((disc_r, UiHit::ComposeDiscard));
            self.hits.push((send_r, UiHit::ComposeSend));
            // Shown as well while on for an account that has none: it has to be switched off.
            if input.compose_crypto.is_some() || compose.sign || compose.encrypt {
                let mut tx = mx0 + 12.0 * s;
                for (label, on, hit) in [
                    (
                        t("mail.ui.compose.sign"),
                        compose.sign,
                        UiHit::ComposeToggleSign,
                    ),
                    (
                        t("mail.ui.compose.encrypt"),
                        compose.encrypt,
                        UiHit::ComposeToggleEncrypt,
                    ),
                ] {
                    let w = 96.0 * s;
                    if tx + w > sched_r.x - 6.0 * s {
                        break;
                    }
                    let r = UiRect::new(tx, b_y, w, 26.0 * s);
                    draw_subtle_button(
                        canvas,
                        text,
                        r,
                        &label,
                        r.contains(mx, my),
                        if on { c_accent_soft } else { c_bg },
                        c_hover,
                        if on { c_accent } else { c_border_soft },
                        if on { c_accent } else { c_text_sec },
                        ui_font,
                        11.0 * s,
                        s,
                    );
                    self.hits.push((r, hit));
                    tx += w + 6.0 * s;
                }
                if let Some(kind) = input
                    .compose_crypto
                    .filter(|_| compose.sign || compose.encrypt)
                {
                    text.draw_ellipsized(
                        canvas,
                        kind,
                        tx as i32,
                        b_y as i32,
                        (disc_r.x - 8.0 * s - tx).max(0.0) as i32,
                        (26.0 * s) as i32,
                        TextStyle {
                            font_family: ui_font,
                            size: 10.4 * s,
                            color: c_text_muted,
                            ..TextStyle::default()
                        },
                    );
                }
            }

            // Contact Autocomplete Popover (drawn LAST inside Compose so it floats over fields!)
            let ac_target = match input.focus {
                FocusTarget::ComposeTo => {
                    Some((FocusTarget::ComposeTo, compose.to.text(), to_bottom_y))
                }
                FocusTarget::ComposeCc => {
                    Some((FocusTarget::ComposeCc, compose.cc.text(), cc_bottom_y))
                }
                FocusTarget::ComposeBcc => {
                    Some((FocusTarget::ComposeBcc, compose.bcc.text(), bcc_bottom_y))
                }
                _ => None,
            };
            if let Some((ft, raw_text, pop_y)) = ac_target.filter(|_| !compose.ac_dismissed) {
                {
                    let matches = autocomplete_matches(input.contacts, raw_text);
                    if !matches.is_empty() {
                        let row_h = 24.0 * s;
                        let pop_h = (matches.len() as f32) * row_h + 6.0 * s;
                        canvas.fill_rounded_rect(
                            field_x,
                            pop_y + 2.0 * s,
                            field_w,
                            pop_h,
                            5.0 * s,
                            c_titlebar,
                        );
                        canvas.stroke_rounded_rect(
                            field_x,
                            pop_y + 2.0 * s,
                            field_w,
                            pop_h,
                            5.0 * s,
                            1.0,
                            c_accent_border,
                        );
                        for (idx, ct) in matches.into_iter().enumerate() {
                            let r = UiRect::new(
                                field_x + 3.0 * s,
                                pop_y + 5.0 * s + (idx as f32) * row_h,
                                field_w - 6.0 * s,
                                row_h,
                            );
                            let lit = r.contains(mx, my) || compose.ac_index == Some(idx);
                            if lit {
                                canvas.fill_rounded_rect(
                                    r.x,
                                    r.y,
                                    r.w,
                                    r.h,
                                    4.0 * s,
                                    c_accent_soft,
                                );
                            }
                            let display = format!("{}  <{}>", ct.display_name, ct.email);
                            text.draw_ellipsized(
                                canvas,
                                &display,
                                (r.x + 8.0 * s) as i32,
                                r.y as i32,
                                (r.w - 16.0 * s) as i32,
                                r.h as i32,
                                TextStyle {
                                    font_family: ui_font,
                                    size: 11.2 * s,
                                    color: if lit { c_accent } else { c_text },
                                    ..TextStyle::default()
                                },
                            );
                            self.hits
                                .push((r, UiHit::ComposePickAutocomplete(ft, ct.email.clone())));
                        }
                    }
                }
            }
        }
    }
}
