use std::collections::{HashMap, HashSet};

use vexel_mail_core::{
    count_external_images, parse_message_blocks, Account, AutoReplyStatus, CalendarEvent, Contact,
    EventResponseStatus, Folder, FolderRole, FolderSelection, ListFilter, MailboxCounts,
    MailtoIntent, Message, OutboxItem, OutgoingDraft, ProtocolKind, RichBlock,
};
use vexel_protocol::Theme;
use vexel_ui::{
    ui_layout_scale, Canvas, Color, ScrollbarMetrics, TextAlign, TextEngine, TextInput, TextStyle,
    UiRect,
};

use crate::settings::{render_settings, SettingsChange, SettingsPage, SettingsState, SettingsView};
use crate::views::{
    render_account_manage_tab, render_auto_reply_modal, render_calendar_view, render_contacts_view,
    render_folder_modal, render_move_folder_modal, render_new_contact_modal,
    render_new_event_modal, render_outbox_modal, AppMode, AutoReplyModalState, ContactFilter,
    FolderModalState, MoveFolderModalState, NewContactModalState, NewEventModalState, ViewPalette,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusTarget {
    None,
    Search,
    FolderName,
    AutoReplyStart,
    AutoReplyEnd,
    AutoReplyInternal,
    AutoReplyExternal,
    QuickReply,
    ComposeTo,
    ComposeCc,
    ComposeBcc,
    ComposeSubject,
    ComposeAttachPath,
    ComposeBody,
    AccountName,
    AccountEmail,
    AccountImapHost,
    AccountSmtpHost,
    AccountPassword,
    AccountM365ClientId,
    AccountM365TenantId,
    AccountManageName,
    AccountManageSignature,
    AccountManageReplyTo,
    AccountManageCrypto,
    AccountManageSigHtml,
    AccountManageCalDav,
    AccountManageCardDav,
    EventTitle,
    EventDate,
    EventStart,
    EventEnd,
    EventLocation,
    EventAttendees,
    EventNotes,
    ContactName,
    ContactEmail,
    ContactPhone,
    ContactCompany,
    ContactJobTitle,
    ContactNotes,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountModalTab {
    Imap,
    Exchange365,
    Manage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposeFormat {
    Bold,
    Italic,
    Code,
    List,
    Quote,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiHit {
    /// Settings window: open (on a page), close, switch page, change a value.
    SettingsOpen(SettingsPage),
    SettingsClose,
    SettingsPage(SettingsPage),
    SettingsSet(SettingsChange),
    /// Settings › Konten: open the account dialog.
    SettingsManageAccounts,
    /// Compose: sign / encrypt this mail (OpenPGP or S/MIME of the account).
    ComposeToggleSign,
    ComposeToggleEncrypt,
    /// Reader: decrypt / unpack the open mail.
    OpenEncrypted,
    /// Spell checking in compose on/off.
    SpellToggle,
    /// Replace the misspelled word at the caret with this suggestion.
    SpellReplace(String),
    /// Accept the word at the caret (personal dictionary).
    SpellAddWord,
    /// "Drucken / PDF" for the open mail.
    PrintBtn,
    /// Report the selected mail(s) as spam, or – in the spam folder – as not spam.
    SpamBtn,
    SetMode(AppMode),
    ComposeBtn,
    NewEventBtn,
    NewContactBtn,
    SyncBtn,
    AddAccountBtn,
    SearchBox,
    SelectFolder(FolderSelection),
    SetFilter(ListFilter),
    SelectMessage(String),
    /// "Ältere Nachrichten laden" at the end of the mail list.
    LoadOlder,
    /// "Auf dem Server suchen" at the end of a search result list (also Enter in the search box).
    SearchServer,
    ReplyBtn,
    ReplyAllBtn,
    ForwardBtn,
    FlagBtn,
    ToggleUnreadBtn,
    ArchiveBtn,
    /// Toast button: bring back the last deleted/archived/moved mails.
    Undo,
    /// Leave the multi-selection.
    ClearSelection,
    /// Click target that intentionally does nothing (e.g. the undo toast's body).
    ToastBody,
    MoveBtn,
    MoveModalClose,
    MoveToFolder(String),
    DeleteBtn,
    OpenHtmlInBrowser,
    OpenUrl(String),
    OpenAttachment(String),
    /// "Speichern unter" for the open mail's attachment at this index.
    SaveAttachment(usize),
    /// Save all locally available attachments of the open mail into a folder.
    SaveAllAttachments,
    QuickReplyBox,
    QuickReplySend,
    ComposeClose,
    ComposeCycleAccount,
    ComposeFieldTo,
    ComposeFieldCc,
    ComposeFieldBcc,
    ComposeFieldSubject,
    ComposeFieldBody,
    ComposeClearField(FocusTarget),
    ComposeFormatBtn(ComposeFormat),
    ComposeAddAttachment,
    ComposeRemoveAttachment(usize),
    ComposeAttachPathField,
    ComposeAttachPathConfirm,
    ComposePickAutocomplete(FocusTarget, String),
    ComposeSend,
    ComposeDiscard,
    /// Footer "Speichern": keep the mail as a draft and close the window.
    ComposeSaveDraft,
    /// "Bearbeiten" on a mail in a Drafts folder.
    EditDraft,
    AccountClose,
    AccountTabSelect(AccountModalTab),
    AccountFieldName,
    AccountFieldEmail,
    AccountFieldImap,
    AccountFieldSmtp,
    AccountFieldPassword,
    AccountFieldM365ClientId,
    AccountFieldM365TenantId,
    AccountTogglePasswordReveal,
    AccountClearField(FocusTarget),
    AccountM365PkceLogin,
    AccountM365DeviceCodeLogin,
    AccountM365CopyCode,
    AccountM365OpenUrl,
    AccountManageSelect(String),
    AccountManageFieldName,
    AccountManageFieldSignature,
    AccountManageFieldReplyTo,
    AccountManageFieldCrypto,
    /// Pick an image and put it into the text (`![name](path)`, embedded when sent).
    ComposeInsertImage,
    AccountManageFieldSigHtml,
    AccountManageFieldCalDav,
    AccountManageFieldCardDav,
    AccountManageSave,
    AccountRemove(String),
    AccountSave,
    AccountCancel,
    CalendarPrevMonth,
    CalendarNextMonth,
    /// A day in the mini month grid: scroll the agenda there.
    CalendarDay(chrono::NaiveDate),
    SelectEvent(String),
    RespondEvent(String, EventResponseStatus),
    NewEventClose,
    NewEventCycleAccount,
    NewEventSave,
    EventFieldTitle,
    EventFieldDate,
    EventFieldStart,
    EventFieldEnd,
    EventFieldLocation,
    EventFieldAttendees,
    EventFieldNotes,
    SetContactFilter(ContactFilter),
    SelectContact(String),
    ComposeToContact(String),
    DeleteContact(String),
    NewContactClose,
    NewContactSave,
    ContactFieldName,
    ContactFieldEmail,
    ContactFieldPhone,
    ContactFieldCompany,
    ContactFieldJobTitle,
    ContactFieldNotes,
    /// Full-window catcher pushed under every modal so clicks on the scrim never reach the
    /// (dimmed) UI underneath, e.g. "Löschen" in the reader while composing.
    ModalBackdrop,
    /// Sidebar "Verwalten" next to ORDNER: opens the folder dialog.
    ManageFolders,
    FolderModalClose,
    FolderModalCycleAccount,
    FolderFieldName,
    FolderSubmit,
    FolderRenameStart(String),
    FolderDelete(String),
    OpenOutbox,
    AutoReplyOpen,
    AutoReplyClose,
    AutoReplySetStatus(AutoReplyStatus),
    AutoReplyCycleAudience,
    AutoReplyField(FocusTarget),
    AutoReplySave,
    /// Open another mail of the conversation shown under the current one.
    OpenConversationMessage(String),
    OutboxClose,
    OutboxSendNow,
    OutboxEdit(String),
    OutboxDelete(String),
}

#[derive(Debug, Clone)]
pub struct M365AuthUiPrompt {
    pub title: String,
    pub url: String,
    pub code: Option<String>,
}

pub struct AccountModalState {
    pub open: bool,
    pub tab: AccountModalTab,
    pub name: TextInput,
    pub email: TextInput,
    pub imap_host: TextInput,
    pub smtp_host: TextInput,
    pub password: TextInput,
    pub m365_client_id: TextInput,
    pub m365_tenant_id: TextInput,
    pub m365_prompt: Option<M365AuthUiPrompt>,
    pub manage_selected_id: Option<String>,
    pub manage_name: TextInput,
    pub manage_signature: TextInput,
    pub manage_reply_to: TextInput,
    pub manage_caldav: TextInput,
    pub manage_sig_html: TextInput,
    pub manage_crypto: TextInput,
    pub manage_carddav: TextInput,
    /// Out-of-office sub-dialog of the selected Microsoft 365 account.
    pub auto_reply: AutoReplyModalState,
    pub error_msg: Option<String>,
}

impl AccountModalState {
    pub fn new() -> Self {
        let mut name = TextInput::new();
        name.focused = false;
        let mut email = TextInput::new();
        email.focused = false;
        let mut imap_host = TextInput::new();
        imap_host.focused = false;
        let mut smtp_host = TextInput::new();
        smtp_host.focused = false;
        let mut password = TextInput::new_password();
        password.focused = false;
        let mut m365_client_id = TextInput::new();
        m365_client_id.focused = false;
        let mut m365_tenant_id = TextInput::new();
        m365_tenant_id.focused = false;
        let mut manage_name = TextInput::new();
        manage_name.focused = false;
        let mut manage_signature = TextInput::new();
        manage_signature.focused = false;
        let mut manage_reply_to = TextInput::new();
        manage_reply_to.focused = false;
        let mut manage_caldav = TextInput::new();
        manage_caldav.focused = false;
        let mut manage_sig_html = TextInput::new();
        manage_sig_html.focused = false;
        let mut manage_crypto = TextInput::new();
        manage_crypto.focused = false;
        let mut manage_carddav = TextInput::new();
        manage_carddav.focused = false;
        Self {
            open: false,
            tab: AccountModalTab::Imap,
            name,
            email,
            imap_host,
            smtp_host,
            password,
            m365_client_id,
            m365_tenant_id,
            m365_prompt: None,
            manage_selected_id: None,
            manage_name,
            manage_signature,
            manage_reply_to,
            manage_caldav,
            manage_carddav,
            manage_sig_html,
            manage_crypto,
            auto_reply: AutoReplyModalState::new(),
            error_msg: None,
        }
    }

    pub fn open_fresh(&mut self) {
        self.name.clear();
        self.email.clear();
        self.imap_host.clear();
        self.smtp_host.clear();
        self.password.clear();
        self.m365_prompt = None;
        self.error_msg = None;
        self.open = true;
    }
}

/// Lightweight multi-line editor for the Compose message body with full selection,
/// word navigation (`Ctrl+Arrows`), word deletion (`Ctrl+BackSpace/Delete`), clipboard
/// (`Ctrl+A/C/X/V`), click-to-caret, and Markdown rich formatting (`Ctrl+B/I/E`, lists, quotes).
pub struct MultiLineBody {
    pub lines: Vec<String>,
    pub row: usize,
    pub col: usize,
    pub anchor: Option<(usize, usize)>,
}

impl MultiLineBody {
    pub fn new() -> Self {
        Self {
            lines: vec![String::new()],
            row: 0,
            col: 0,
            anchor: None,
        }
    }

    pub fn clear(&mut self) {
        self.lines.clear();
        self.lines.push(String::new());
        self.row = 0;
        self.col = 0;
        self.anchor = None;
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

    pub fn insert_str(&mut self, s: &str) {
        self.delete_selection();
        for ch in s.chars() {
            if ch == '\r' {
                continue;
            }
            if ch == '\n' {
                let tail = self.lines[self.row].split_off(self.col);
                self.row += 1;
                self.lines.insert(self.row, tail);
                self.col = 0;
            } else if !ch.is_control() {
                self.lines[self.row].insert(self.col, ch);
                self.col += ch.len_utf8();
            }
        }
    }

    pub fn apply_format(&mut self, fmt: ComposeFormat) {
        match fmt {
            ComposeFormat::Bold => self.wrap_selection("**", "**"),
            ComposeFormat::Italic => self.wrap_selection("*", "*"),
            ComposeFormat::Code => self.wrap_selection("`", "`"),
            ComposeFormat::List => self.toggle_line_prefix("- "),
            ComposeFormat::Quote => self.toggle_line_prefix("> "),
        }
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
    pub in_reply_to: Option<String>,
    /// The saved draft being continued (replaced on save, deleted on send).
    pub draft_id: Option<String>,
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

/// Contacts suggested for the recipient being typed: the text after the last `,`/`;`.
/// Addresses already in the field are left out; names or addresses where a word starts with
/// the typed text come first ("ann" → Anna before Hartmann).
pub fn autocomplete_matches<'a>(contacts: &'a [Contact], raw_text: &str) -> Vec<&'a Contact> {
    let mut parts = raw_text.rsplit([',', ';']);
    let token = parts.next().unwrap_or("").trim().to_lowercase();
    if token.chars().count() < 2 {
        return Vec::new();
    }
    let taken: Vec<String> = parts.map(|p| p.trim().to_lowercase()).collect();
    let word_starts = |hay: &str| {
        hay.split(|c: char| !c.is_alphanumeric())
            .any(|w| w.starts_with(&token))
    };
    let mut found: Vec<(bool, &Contact)> = contacts
        .iter()
        .filter_map(|c| {
            let email = c.email.to_lowercase();
            let name = c.display_name.to_lowercase();
            let hit = !email.is_empty()
                && email != token
                && (name.contains(&token) || email.contains(&token))
                && !taken.iter().any(|t| t.contains(&email));
            hit.then(|| (!(word_starts(&name) || word_starts(&email)), c))
        })
        .collect();
    found.sort_by_key(|(later, _)| *later);
    found.into_iter().take(4).map(|(_, c)| c).collect()
}

impl ComposeState {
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
            // Set from a real account when compose opens; never a made-up demo sender.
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
            in_reply_to: None,
            sign: false,
            encrypt: false,
            draft_id: None,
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

    pub fn set_account(&mut self, acc: &Account) {
        self.account_id = acc.id.clone();
        self.account_email = acc.email.clone();
        self.account_protocol = acc.protocol;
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
        self.in_reply_to = None;
        self.draft_id = None;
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
        self.sign = draft.sign;
        self.encrypt = draft.encrypt;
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
        text.push_str(&format!(
            "\n\n-------- Weitergeleitete Nachricht --------\nVon: {}\nDatum: {}\nAn: {}\nBetreff: {}\n\n{}",
            msg.sender_display(),
            msg.formatted_datetime(),
            msg.recipients.join(", "),
            msg.subject,
            msg.body_text.trim_end()
        ));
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
            tail.push_str(&format!(
                "\n\nAm {} schrieb {}:\n{}",
                msg.formatted_datetime(),
                msg.sender_display(),
                excerpt
            ));
        }
        if !tail.is_empty() {
            self.body.insert_str(&tail);
            self.body.row = 0;
            self.body.col = 0;
            self.body.anchor = None;
        }
    }
}

pub struct MailRenderInput<'a> {
    pub mode: AppMode,
    pub theme: &'a Theme,
    pub accounts: &'a [Account],
    pub account_unread: &'a HashMap<String, usize>,
    pub folders: &'a [Folder],
    pub counts: &'a MailboxCounts,
    pub selection: &'a FolderSelection,
    /// Offer "Ältere Nachrichten laden" below the list.
    pub can_load_older: bool,
    pub filter: ListFilter,
    pub messages: &'a [(Message, usize)],
    pub selected_id: Option<&'a str>,
    pub selected_message: Option<&'a Message>,
    /// Ctrl/Shift multi-selection; when it holds 2+ mails the reader shows bulk actions.
    pub multi_selected: &'a HashSet<String>,
    /// Text of the undo toast while a move can still be undone.
    pub undo_label: Option<&'a str>,
    /// Mails waiting to be sent (no connection); the dialog lists them when `outbox_open`.
    pub outbox: &'a [OutboxItem],
    pub outbox_open: bool,
    /// "OpenPGP" / "S/MIME" when the compose account can sign/encrypt.
    pub compose_crypto: Option<&'a str>,
    /// Spell check results for the compose body (`None`: checking off).
    pub spell: Option<&'a crate::spell::SpellCache>,
    /// Label of the compose "ABC" toggle (language or state).
    pub spell_label: &'a str,
    /// Other mails of the open mail's conversation (oldest first).
    pub conversation: &'a [Message],
    pub events: &'a [CalendarEvent],
    pub selected_event_id: Option<&'a str>,
    pub cal_year: i32,
    pub cal_month: u32,
    pub cal_scroll: f32,
    pub contacts: &'a [Contact],
    pub contact_filter: ContactFilter,
    pub selected_contact_id: Option<&'a str>,
    /// Hit of a destructive button that was clicked once and now waits for confirmation.
    pub armed_delete: Option<&'a UiHit>,
    pub contacts_scroll: f32,
    pub compact: bool,
    pub syncing: bool,
    /// Time of the last finished sync ("10:14"), shown on the sync button.
    pub last_sync: Option<&'a str>,
    pub status_msg: &'a str,
    pub hovered_url: Option<&'a str>,
    pub list_scroll: f32,
    pub reader_scroll: f32,
    pub focus: FocusTarget,
    pub pointer_pos: (f32, f32),
}

struct CachedReaderBlock {
    y_off: f32,
    height: f32,
    join_top: bool,
    join_bottom: bool,
    block: RichBlock,
}

struct ReaderLayoutCache {
    message_id: String,
    /// Cheap content fingerprint: a sync that fills in the body/invite/attachments of the open
    /// mail must invalidate the layout, not only a different message id.
    content_key: (usize, usize, bool, usize),
    external_images: usize,
    has_html: bool,
    body_max_w: i32,
    scale_tenths: u32,
    blocks: Vec<CachedReaderBlock>,
    attachments_y: f32,
    total_h: f32,
}

pub struct MailRenderer {
    hits: Vec<(UiRect, UiHit)>,
    pub list_viewport: UiRect,
    pub reader_viewport: UiRect,
    pub list_max_scroll: f32,
    pub reader_max_scroll: f32,
    reader_cache: Option<ReaderLayoutCache>,
    compose_body_rect: UiRect,
    /// First visible *visual* (wrapped) row of the compose body.
    compose_first_line: usize,
    compose_line_h: f32,
    compose_pad: f32,
    /// Soft-wrapped visual rows of the compose body: `(logical row, byte start, byte end)`.
    compose_vrows: Vec<(usize, usize, usize)>,
    compose_wrap_key: Option<(u64, i32)>,
}

impl MailRenderer {
    pub fn new() -> Self {
        Self {
            hits: Vec::with_capacity(96),
            list_viewport: UiRect::default(),
            reader_viewport: UiRect::default(),
            list_max_scroll: 0.0,
            reader_max_scroll: 0.0,
            reader_cache: None,
            compose_body_rect: UiRect::default(),
            compose_first_line: 0,
            compose_line_h: 18.0,
            compose_pad: 10.0,
            compose_vrows: Vec::new(),
            compose_wrap_key: None,
        }
    }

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
        let s = ui_layout_scale(buf_scale);
        let rel_y = (py - (self.compose_body_rect.y + self.compose_pad)).max(0.0);
        let vis_row = (rel_y / self.compose_line_h.max(1.0)).floor() as usize;
        let rel_x = (px - (self.compose_body_rect.x + self.compose_pad)).max(0.0);
        let style = TextStyle {
            font_family: Some(theme.typography.ui_font.as_str()),
            size: 12.2 * s,
            ..TextStyle::default()
        };
        let Some(&(row, a, b)) = self
            .compose_vrows
            .get(self.compose_first_line + vis_row)
            .or(self.compose_vrows.last())
        else {
            let row = (self.compose_first_line + vis_row).min(body.lines.len() - 1);
            return Some((row, text.byte_offset_for_x(&body.lines[row], rel_x, style)));
        };
        let Some(line) = body.lines.get(row) else {
            return Some((body.lines.len() - 1, 0));
        };
        let (a, b) = (a.min(line.len()), b.min(line.len()));
        if !line.is_char_boundary(a) || !line.is_char_boundary(b) {
            return Some((row, 0));
        }
        let mut col = a + text.byte_offset_for_x(&line[a..b], rel_x, style);
        // Clicking right of a wrapped segment that ends in a space puts the caret before the
        // space, not at the start of the next visual row.
        if col == b && b < line.len() && line[..b].ends_with(' ') {
            col = b - 1;
        }
        Some((row, col))
    }

    /// Caret target one *visual* (soft-wrapped) row above or below the caret, so Up/Down walk
    /// through a wrapped paragraph instead of jumping over it. `goal_x` keeps the horizontal
    /// position stable over repeated presses. Returns the new `(row, col)` and the x used;
    /// `None` when the caret is already on the first/last visual row or the wrap layout is
    /// stale (the caller then falls back to logical-line movement).
    #[allow(clippy::too_many_arguments)]
    pub fn compose_vertical_target(
        &self,
        body: &MultiLineBody,
        down: bool,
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
        let target = if down { cur + 1 } else { cur.checked_sub(1)? };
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

    pub fn hit_test(&self, px: f32, py: f32) -> Option<UiHit> {
        for (rect, hit) in self.hits.iter().rev() {
            if rect.contains(px, py) {
                return Some(hit.clone());
            }
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        canvas: &mut Canvas,
        text: &mut TextEngine,
        input: &MailRenderInput<'_>,
        search_input: &mut TextInput,
        quick_reply_input: &mut TextInput,
        compose: &mut ComposeState,
        account_modal: &mut AccountModalState,
        move_modal: &MoveFolderModalState,
        folder_modal: &mut FolderModalState,
        event_modal: &mut NewEventModalState,
        contact_modal: &mut NewContactModalState,
        settings: &mut SettingsState,
        settings_view: &SettingsView<'_>,
        buf_scale: f32,
    ) {
        self.hits.clear();

        let w = canvas.width() as f32;
        let h = canvas.height() as f32;
        let s = ui_layout_scale(buf_scale);
        let theme = input.theme;

        let c_bg = Color::from_hex_or(&theme.colors.bg, Color::rgba(48, 52, 70, 255));
        let c_surface = Color::from_hex_or(&theme.colors.surface, Color::rgba(56, 60, 78, 255));
        let c_titlebar = Color::from_hex_or(&theme.colors.titlebar, Color::rgba(41, 44, 60, 255));
        let c_crust = Color::from_hex_or(
            &theme.colors.titlebar_inactive,
            Color::rgba(35, 38, 52, 255),
        );
        let c_border = Color::from_hex_or(&theme.colors.border, Color::rgba(81, 87, 109, 255));
        let c_accent = Color::from_hex_or(&theme.colors.accent, Color::rgba(202, 158, 230, 255));
        let c_accent_text =
            Color::from_hex_or(&theme.colors.accent_text, Color::rgba(35, 38, 52, 255));
        let c_text =
            Color::from_hex_or(&theme.colors.text_primary, Color::rgba(198, 208, 245, 255));
        let c_text_sec = Color::from_hex_or(
            &theme.colors.text_secondary,
            Color::rgba(181, 189, 227, 255),
        );
        let c_text_muted =
            Color::from_hex_or(&theme.colors.text_muted, Color::rgba(140, 148, 181, 255));
        let c_ok = Color::from_hex_or(&theme.colors.ok, Color::rgba(166, 209, 137, 255));
        let c_warn = Color::from_hex_or(&theme.colors.warn, Color::rgba(229, 200, 144, 255));
        let c_err = Color::from_hex_or(&theme.colors.err, Color::rgba(242, 143, 145, 255));
        let c_info = Color::from_hex_or(&theme.colors.info, Color::rgba(133, 193, 220, 255));

        let acc_palette = [c_accent, c_info, c_warn, c_ok, c_err];
        let c_border_soft = c_border.with_alpha(120);
        let c_hover = c_text.with_alpha(18);
        let c_accent_soft = c_accent.with_alpha(38);
        let c_accent_border = c_accent.with_alpha(115);

        let ui_font = Some(theme.typography.ui_font.as_str());
        let mono_font = Some(theme.typography.mono_font.as_str());

        let (mx, my) = input.pointer_pos;

        canvas.clear(c_bg);

        // Layout metrics
        let toolbar_h = (40.0 * s).round();
        let status_h = (25.0 * s).round();
        let body_y = toolbar_h;
        let body_h = (h - toolbar_h - status_h).max(1.0);

        let sidebar_w = (212.0 * s).min(w * 0.24).max(150.0 * s).round();
        let list_w = (324.0 * s)
            .min((w - sidebar_w) * 0.44)
            .max(220.0 * s)
            .round();
        let reader_x = sidebar_w + list_w;
        let reader_w = (w - reader_x).max(1.0);

        let pal = ViewPalette {
            theme,
            ui_font,
            mono_font,
            bg: c_bg,
            surface: c_surface,
            titlebar: c_titlebar,
            hover: c_hover,
            border_soft: c_border_soft,
            accent: c_accent,
            accent_soft: c_accent_soft,
            accent_border: c_accent_border,
            accent_text: c_accent_text,
            text: c_text,
            text_sec: c_text_sec,
            text_muted: c_text_muted,
            ok: c_ok,
            warn: c_warn,
            err: c_err,
            info: c_info,
        };

        if input.mode == AppMode::Calendar {
            let (lv, ms) = render_calendar_view(
                canvas,
                text,
                &pal,
                input.events,
                input.selected_event_id,
                input.cal_year,
                input.cal_month,
                input.cal_scroll,
                input.pointer_pos,
                body_y,
                w,
                body_h,
                s,
                &mut self.hits,
            );
            self.list_viewport = lv;
            self.list_max_scroll = ms;
            self.reader_viewport = UiRect::default();
            self.reader_max_scroll = 0.0;
        } else if input.mode == AppMode::Contacts {
            let (lv, ms) = render_contacts_view(
                canvas,
                text,
                &pal,
                input.contacts,
                input.contact_filter,
                input.selected_contact_id,
                input.armed_delete,
                input.contacts_scroll,
                input.pointer_pos,
                body_y,
                w,
                body_h,
                s,
                &mut self.hits,
            );
            self.list_viewport = lv;
            self.list_max_scroll = ms;
            self.reader_viewport = UiRect::default();
            self.reader_max_scroll = 0.0;
        } else {
            // ===================================================================
            // 1. LEFT SIDEBAR (Accounts & Folders)
            // ===================================================================
            canvas.fill_rect(0.0, body_y, sidebar_w, body_h, c_titlebar);
            canvas.fill_rect(sidebar_w - 1.0, body_y, 1.0, body_h, c_border_soft);

            let mut sy = body_y + 10.0 * s;
            let sx = 8.0 * s;
            let sw = sidebar_w - 16.0 * s;
            let row_h = if input.compact { 25.0 * s } else { 28.0 * s };

            sy = draw_section_label(
                canvas,
                text,
                "POSTFÄCHER",
                sx,
                sy,
                sw,
                c_text_muted,
                ui_font,
                s,
            );

            let unified_items: &[(&str, FolderSelection, Option<usize>, bool)] = &[
                (
                    "Alle Posteingänge",
                    FolderSelection::UnifiedInbox,
                    (input.counts.unread_inbox > 0).then_some(input.counts.unread_inbox),
                    true,
                ),
                (
                    "Markiert",
                    FolderSelection::UnifiedFlagged,
                    (input.counts.flagged_total > 0).then_some(input.counts.flagged_total),
                    false,
                ),
                (
                    "Gesendet",
                    FolderSelection::UnifiedSent,
                    (input.counts.sent_total > 0).then_some(input.counts.sent_total),
                    false,
                ),
                (
                    "Entwürfe",
                    FolderSelection::UnifiedDrafts,
                    (input.counts.drafts_total > 0).then_some(input.counts.drafts_total),
                    false,
                ),
                ("Archiv", FolderSelection::UnifiedArchive, None, false),
                ("Papierkorb", FolderSelection::UnifiedTrash, None, false),
            ];

            for (label, sel, badge, accent_badge) in unified_items {
                let rect = UiRect::new(sx, sy, sw, row_h);
                let active = input.selection == sel;
                let hovered = rect.contains(mx, my);
                if active {
                    canvas.fill_rounded_rect(
                        rect.x,
                        rect.y,
                        rect.w,
                        rect.h,
                        6.0 * s,
                        c_accent_soft,
                    );
                } else if hovered {
                    canvas.fill_rounded_rect(rect.x, rect.y, rect.w, rect.h, 6.0 * s, c_hover);
                }
                let badge_w = badge.map_or(0.0, |n| {
                    badge_width(&badge_label(n as u64), 22.0, s) + 4.0 * s
                });
                text.draw_text_ellipsized(
                    canvas,
                    label,
                    (rect.x + 8.0 * s) as i32,
                    rect.y as i32,
                    (rect.w - 14.0 * s - badge_w) as i32,
                    rect.h as i32,
                    TextStyle {
                        font_family: ui_font,
                        size: 12.0 * s,
                        bold: active,
                        color: if active { c_accent } else { c_text_sec },
                        ..TextStyle::default()
                    },
                );
                if let Some(count) = badge {
                    let bh = 16.0 * s;
                    let label = badge_label(*count as u64);
                    let bw = badge_width(&label, 22.0, s);
                    let bx = rect.x + rect.w - bw - 6.0 * s;
                    let by = rect.y + (rect.h - bh) * 0.5;
                    canvas.fill_rounded_rect(
                        bx,
                        by,
                        bw,
                        bh,
                        bh * 0.5,
                        if *accent_badge {
                            c_accent_soft
                        } else {
                            c_surface
                        },
                    );
                    text.draw_text(
                        canvas,
                        &label,
                        bx as i32,
                        by as i32,
                        bw as i32,
                        bh as i32,
                        TextStyle {
                            font_family: mono_font,
                            monospace: true,
                            size: 10.0 * s,
                            bold: true,
                            color: if *accent_badge { c_accent } else { c_text_sec },
                            align: TextAlign::Center,
                        },
                    );
                }
                self.hits.push((rect, UiHit::SelectFolder(sel.clone())));
                sy += row_h + 2.0 * s;
            }

            // Outbox: only while mails are waiting for a connection.
            if !input.outbox.is_empty() {
                let rect = UiRect::new(sx, sy, sw, row_h);
                if rect.contains(mx, my) {
                    canvas.fill_rounded_rect(rect.x, rect.y, rect.w, rect.h, 6.0 * s, c_hover);
                }
                let label = badge_label(input.outbox.len() as u64);
                let bw = badge_width(&label, 22.0, s);
                text.draw_text_ellipsized(
                    canvas,
                    "Postausgang",
                    (rect.x + 8.0 * s) as i32,
                    rect.y as i32,
                    (rect.w - 18.0 * s - bw) as i32,
                    rect.h as i32,
                    TextStyle {
                        font_family: ui_font,
                        size: 12.0 * s,
                        bold: true,
                        color: c_warn,
                        ..TextStyle::default()
                    },
                );
                let bh = 16.0 * s;
                let bx = rect.x + rect.w - bw - 6.0 * s;
                let by = rect.y + (rect.h - bh) * 0.5;
                canvas.fill_rounded_rect(bx, by, bw, bh, bh * 0.5, c_warn.with_alpha(40));
                text.draw_text(
                    canvas,
                    &label,
                    bx as i32,
                    by as i32,
                    bw as i32,
                    bh as i32,
                    TextStyle {
                        font_family: mono_font,
                        monospace: true,
                        size: 10.0 * s,
                        bold: true,
                        color: c_warn,
                        align: TextAlign::Center,
                    },
                );
                self.hits.push((rect, UiHit::OpenOutbox));
                sy += row_h + 2.0 * s;
            }

            sy += 10.0 * s;
            sy = draw_section_label(canvas, text, "KONTEN", sx, sy, sw, c_text_muted, ui_font, s);

            for acc in input.accounts {
                let sel = FolderSelection::AccountInbox(acc.id.clone());
                let rect = UiRect::new(sx, sy, sw, row_h);
                let active = input.selection == &sel;
                let hovered = rect.contains(mx, my);
                if active {
                    canvas.fill_rounded_rect(
                        rect.x,
                        rect.y,
                        rect.w,
                        rect.h,
                        6.0 * s,
                        c_accent_soft,
                    );
                } else if hovered {
                    canvas.fill_rounded_rect(rect.x, rect.y, rect.w, rect.h, 6.0 * s, c_hover);
                }

                let dot_col = account_color(input.accounts, &acc.id, &acc_palette);
                let dot_sz = 7.0 * s;
                canvas.fill_rounded_rect(
                    rect.x + 8.0 * s,
                    rect.y + (rect.h - dot_sz) * 0.5,
                    dot_sz,
                    dot_sz,
                    dot_sz * 0.5,
                    dot_col,
                );

                let acc_unread = input.account_unread.get(&acc.id).copied().unwrap_or(0);
                let acc_label = badge_label(acc_unread as u64);
                let acc_badge_w = badge_width(&acc_label, 20.0, s);
                let unread_w = if acc_unread > 0 {
                    acc_badge_w + 2.0 * s
                } else {
                    0.0
                };
                text.draw_text_ellipsized(
                    canvas,
                    acc.display_name(),
                    (rect.x + 21.0 * s) as i32,
                    rect.y as i32,
                    (rect.w - 30.0 * s - unread_w) as i32,
                    rect.h as i32,
                    TextStyle {
                        font_family: ui_font,
                        size: 11.8 * s,
                        bold: active || acc_unread > 0,
                        color: if active {
                            c_accent
                        } else if acc_unread > 0 {
                            c_text
                        } else {
                            c_text_sec
                        },
                        ..TextStyle::default()
                    },
                );

                if acc_unread > 0 {
                    let bx = rect.x + rect.w - acc_badge_w - 6.0 * s;
                    let by = rect.y + (rect.h - 15.0 * s) * 0.5;
                    canvas.fill_rounded_rect(bx, by, acc_badge_w, 15.0 * s, 7.5 * s, c_accent_soft);
                    text.draw_text(
                        canvas,
                        &acc_label,
                        bx as i32,
                        by as i32,
                        acc_badge_w as i32,
                        (15.0 * s) as i32,
                        TextStyle {
                            font_family: mono_font,
                            monospace: true,
                            size: 9.4 * s,
                            bold: true,
                            color: c_accent,
                            align: TextAlign::Center,
                        },
                    );
                }

                self.hits.push((rect, UiHit::SelectFolder(sel)));
                sy += row_h + 2.0 * s;
            }

            // Custom Folders
            let custom_folders: Vec<&Folder> = input
                .folders
                .iter()
                // Junk is listed too: it is synced, and false positives must be findable.
                .filter(|f| matches!(f.role, FolderRole::Custom | FolderRole::Spam))
                .collect();
            let any_remote = input
                .accounts
                .iter()
                .any(|a| matches!(a.protocol, ProtocolKind::Imap | ProtocolKind::Exchange365));
            if (!custom_folders.is_empty() || any_remote) && sy + 40.0 * s < body_y + body_h {
                sy += 10.0 * s;
                let label_y = sy;
                sy = draw_section_label(
                    canvas,
                    text,
                    "ORDNER",
                    sx,
                    sy,
                    sw,
                    c_text_muted,
                    ui_font,
                    s,
                );
                if any_remote {
                    let manage_w = 64.0 * s;
                    let mr = UiRect::new(sx + sw - manage_w, label_y, manage_w, 18.0 * s);
                    let hov = mr.contains(mx, my);
                    text.draw_text(
                        canvas,
                        "Verwalten",
                        mr.x as i32,
                        mr.y as i32,
                        (mr.w - 6.0 * s) as i32,
                        mr.h as i32,
                        TextStyle {
                            font_family: ui_font,
                            size: 10.0 * s,
                            bold: hov,
                            color: if hov { c_accent } else { c_text_muted },
                            align: TextAlign::Right,
                            ..TextStyle::default()
                        },
                    );
                    self.hits.push((mr, UiHit::ManageFolders));
                }
                for folder in custom_folders {
                    if sy + row_h > body_y + body_h - 6.0 * s {
                        break;
                    }
                    let sel = FolderSelection::CustomFolder {
                        account_id: folder.account_id.clone(),
                        folder_id: folder.id.clone(),
                    };
                    let rect = UiRect::new(sx, sy, sw, row_h);
                    let active = input.selection == &sel;
                    if active {
                        canvas.fill_rounded_rect(
                            rect.x,
                            rect.y,
                            rect.w,
                            rect.h,
                            6.0 * s,
                            c_accent_soft,
                        );
                    } else if rect.contains(mx, my) {
                        canvas.fill_rounded_rect(rect.x, rect.y, rect.w, rect.h, 6.0 * s, c_hover);
                    }
                    let f_label = badge_label(folder.unread_count as u64);
                    let f_badge_inner = badge_width(&f_label, 20.0, s);
                    let f_badge_w = if folder.unread_count > 0 {
                        f_badge_inner + 4.0 * s
                    } else {
                        0.0
                    };
                    text.draw_text_ellipsized(
                        canvas,
                        &folder.name,
                        (rect.x + 10.0 * s) as i32,
                        rect.y as i32,
                        (rect.w - 18.0 * s - f_badge_w) as i32,
                        rect.h as i32,
                        TextStyle {
                            font_family: ui_font,
                            size: 11.8 * s,
                            bold: active || folder.unread_count > 0,
                            color: if active {
                                c_accent
                            } else if folder.unread_count > 0 {
                                c_text
                            } else {
                                c_text_sec
                            },
                            ..TextStyle::default()
                        },
                    );
                    if folder.unread_count > 0 {
                        let bx = rect.x + rect.w - f_badge_inner - 6.0 * s;
                        let by = rect.y + (rect.h - 15.0 * s) * 0.5;
                        canvas.fill_rounded_rect(
                            bx,
                            by,
                            f_badge_inner,
                            15.0 * s,
                            7.5 * s,
                            c_surface,
                        );
                        text.draw_text(
                            canvas,
                            &f_label,
                            bx as i32,
                            by as i32,
                            f_badge_inner as i32,
                            (15.0 * s) as i32,
                            TextStyle {
                                font_family: mono_font,
                                monospace: true,
                                size: 9.4 * s,
                                bold: true,
                                color: c_text_sec,
                                align: TextAlign::Center,
                            },
                        );
                    }
                    self.hits.push((rect, UiHit::SelectFolder(sel)));
                    sy += row_h + 2.0 * s;
                }
            }

            // ===================================================================
            // 3. MIDDLE COLUMN: MAIL LIST
            // ===================================================================
            let list_x = sidebar_w;
            canvas.fill_rect(list_x + list_w - 1.0, body_y, 1.0, body_h, c_border_soft);

            let filter_h = (32.0 * s).round();

            // Mail list cards area (drawn BEFORE opaque filter bar & toolbar so scrolled cards clip cleanly underneath!)
            let list_hits_start = self.hits.len();
            let cards_y = body_y + filter_h;
            let cards_h = (body_h - filter_h).max(1.0);
            self.list_viewport = UiRect::new(list_x, cards_y, list_w - 1.0, cards_h);

            let card_h = if input.compact { 68.0 * s } else { 82.0 * s };
            let card_gap = 4.0 * s;
            // Footer button below the last card: fetch older mail from the server, or run the
            // current search on the server (mails that were never synced).
            let searching = !search_input.text().trim().is_empty();
            let footer = if searching {
                Some(("Auf dem Server suchen  ↵", UiHit::SearchServer))
            } else if *input.selection != FolderSelection::UnifiedFlagged && input.can_load_older {
                Some(("Ältere Nachrichten laden", UiHit::LoadOlder))
            } else {
                None
            };
            let footer_h = if footer.is_some() { 40.0 * s } else { 0.0 };
            let empty_h = if input.messages.is_empty() {
                64.0 * s
            } else {
                0.0
            };
            let content_h =
                (input.messages.len() as f32) * (card_h + card_gap) + 12.0 * s + footer_h + empty_h;
            self.list_max_scroll = (content_h - cards_h).max(0.0);
            let scroll = input.list_scroll.clamp(0.0, self.list_max_scroll);

            if input.messages.is_empty() {
                let empty_lbl = if searching {
                    "Keine Treffer"
                } else {
                    match input.filter {
                        ListFilter::Unread => "Keine ungelesenen Nachrichten",
                        ListFilter::Flagged => "Keine markierten Nachrichten",
                        ListFilter::All => "Keine Nachrichten in diesem Ordner",
                    }
                };
                text.draw_text(
                    canvas,
                    empty_lbl,
                    list_x as i32,
                    (cards_y + 32.0 * s) as i32,
                    list_w as i32,
                    (24.0 * s) as i32,
                    TextStyle {
                        font_family: ui_font,
                        size: 12.5 * s,
                        color: c_text_muted,
                        align: TextAlign::Center,
                        ..TextStyle::default()
                    },
                );
            } else {
                let mut cy = cards_y + 6.0 * s - scroll;
                let cx = list_x + 6.0 * s;
                let cw = list_w - 18.0 * s;

                for (msg, att_count) in input.messages {
                    if cy + card_h >= cards_y && cy <= cards_y + cards_h {
                        let card_rect = UiRect::new(cx, cy, cw, card_h);
                        let selected = if input.multi_selected.is_empty() {
                            input.selected_id == Some(msg.id.as_str())
                        } else {
                            input.multi_selected.contains(&msg.id)
                        };
                        let hovered =
                            card_rect.contains(mx, my) && self.list_viewport.contains(mx, my);

                        if selected {
                            canvas.fill_rounded_rect(cx, cy, cw, card_h, 6.0 * s, c_accent_soft);
                            canvas.stroke_rounded_rect(
                                cx,
                                cy,
                                cw,
                                card_h,
                                6.0 * s,
                                1.0,
                                c_accent_border,
                            );
                        } else if hovered {
                            canvas.fill_rounded_rect(cx, cy, cw, card_h, 6.0 * s, c_hover);
                        }

                        // Line 1: dot + sender + timestamp
                        let pad = 9.0 * s;
                        let line1_y = cy + (if input.compact { 6.0 } else { 8.0 }) * s;
                        let line_h = 16.0 * s;

                        let dot_col = if msg.unread {
                            c_accent
                        } else {
                            account_color(input.accounts, &msg.account_id, &acc_palette)
                        };
                        let dot_sz = 6.5 * s;
                        canvas.fill_rounded_rect(
                            cx + pad,
                            line1_y + (line_h - dot_sz) * 0.5,
                            dot_sz,
                            dot_sz,
                            dot_sz * 0.5,
                            dot_col,
                        );

                        let time_s = msg.formatted_time();
                        let time_w = 56.0 * s;
                        text.draw_text_ellipsized(
                            canvas,
                            &msg.list_party(),
                            (cx + pad + 11.0 * s) as i32,
                            line1_y as i32,
                            (cw - pad * 2.0 - 14.0 * s - time_w) as i32,
                            line_h as i32,
                            TextStyle {
                                font_family: ui_font,
                                size: 12.0 * s,
                                bold: msg.unread,
                                color: if msg.unread { c_text } else { c_text_sec },
                                ..TextStyle::default()
                            },
                        );
                        text.draw_text(
                            canvas,
                            &time_s,
                            (cx + cw - pad - time_w) as i32,
                            line1_y as i32,
                            time_w as i32,
                            line_h as i32,
                            TextStyle {
                                font_family: ui_font,
                                size: 10.5 * s,
                                color: c_text_muted,
                                align: TextAlign::Right,
                                ..TextStyle::default()
                            },
                        );

                        // Line 2: subject. Compact mode has no chip row: star and paperclip
                        // sit at the end of the subject instead of disappearing.
                        let line2_y = line1_y + line_h + 1.0 * s;
                        let mark_w = 16.0 * s;
                        let marks: Vec<(&str, Color)> = if input.compact {
                            [
                                (*att_count > 0).then_some(("📎", c_text_muted)),
                                msg.flagged.then_some(("★", c_warn)),
                            ]
                            .into_iter()
                            .flatten()
                            .collect()
                        } else {
                            Vec::new()
                        };
                        let marks_w = marks.len() as f32 * mark_w;
                        for (i, (mark, color)) in marks.iter().enumerate() {
                            text.draw_text(
                                canvas,
                                mark,
                                (cx + cw - pad - marks_w + i as f32 * mark_w) as i32,
                                line2_y as i32,
                                mark_w as i32,
                                line_h as i32,
                                TextStyle {
                                    font_family: ui_font,
                                    size: 11.0 * s,
                                    color: *color,
                                    align: TextAlign::Right,
                                    ..TextStyle::default()
                                },
                            );
                        }
                        text.draw_text_ellipsized(
                            canvas,
                            &msg.subject,
                            (cx + pad) as i32,
                            line2_y as i32,
                            (cw - pad * 2.0 - marks_w) as i32,
                            line_h as i32,
                            TextStyle {
                                font_family: ui_font,
                                size: 12.0 * s,
                                bold: msg.unread,
                                color: c_text,
                                ..TextStyle::default()
                            },
                        );

                        // Line 3: snippet
                        let line3_y = line2_y + line_h + 1.0 * s;
                        text.draw_text_ellipsized(
                            canvas,
                            &msg.snippet,
                            (cx + pad) as i32,
                            line3_y as i32,
                            (cw - pad * 2.0) as i32,
                            (15.0 * s) as i32,
                            TextStyle {
                                font_family: ui_font,
                                size: 11.0 * s,
                                color: c_text_muted,
                                ..TextStyle::default()
                            },
                        );

                        // Line 4 (comfortable mode): account (colour dot + name) + attachment + star
                        if !input.compact {
                            let line4_y = line3_y + 16.0 * s;
                            let mut bx = cx + pad;
                            if input.accounts.len() > 1 {
                                let dot = 6.0 * s;
                                canvas.fill_rounded_rect(
                                    bx,
                                    line4_y + (14.0 * s - dot) * 0.5,
                                    dot,
                                    dot,
                                    dot * 0.5,
                                    account_color(input.accounts, &msg.account_id, &acc_palette),
                                );
                                let acc_name = input
                                    .accounts
                                    .iter()
                                    .find(|a| a.id == msg.account_id)
                                    .map(|a| a.display_name())
                                    .unwrap_or_default();
                                let name_style = TextStyle {
                                    font_family: ui_font,
                                    size: 10.4 * s,
                                    color: c_text_muted,
                                    ..TextStyle::default()
                                };
                                let name_w =
                                    text.measure_width(acc_name, name_style).min(cw * 0.45);
                                text.draw_text_ellipsized(
                                    canvas,
                                    acc_name,
                                    (bx + dot + 5.0 * s) as i32,
                                    line4_y as i32,
                                    (name_w + 2.0 * s) as i32,
                                    (14.0 * s) as i32,
                                    name_style,
                                );
                                bx += dot + 5.0 * s + name_w + 10.0 * s;
                            }
                            if *att_count > 0 {
                                let att_lbl = format!("{att_count} Anh.");
                                let aw = 46.0 * s;
                                canvas.fill_rounded_rect(
                                    bx,
                                    line4_y,
                                    aw,
                                    14.0 * s,
                                    4.0 * s,
                                    c_surface,
                                );
                                text.draw_text(
                                    canvas,
                                    &att_lbl,
                                    bx as i32,
                                    line4_y as i32,
                                    aw as i32,
                                    (14.0 * s) as i32,
                                    TextStyle {
                                        font_family: ui_font,
                                        size: 9.8 * s,
                                        color: c_text_sec,
                                        align: TextAlign::Center,
                                        ..TextStyle::default()
                                    },
                                );
                                bx += aw + 6.0 * s;
                            }
                            if msg.flagged {
                                text.draw_text(
                                    canvas,
                                    "★",
                                    bx as i32,
                                    (line4_y - 1.0 * s) as i32,
                                    (16.0 * s) as i32,
                                    (15.0 * s) as i32,
                                    TextStyle {
                                        font_family: ui_font,
                                        size: 11.5 * s,
                                        color: c_warn,
                                        ..TextStyle::default()
                                    },
                                );
                            }
                        }

                        // Clip hit rect to visible viewport
                        let vis_y0 = cy.max(cards_y);
                        let vis_y1 = (cy + card_h).min(cards_y + cards_h);
                        if vis_y1 > vis_y0 {
                            self.hits.push((
                                UiRect::new(cx, vis_y0, cw, vis_y1 - vis_y0),
                                UiHit::SelectMessage(msg.id.clone()),
                            ));
                        }
                    }
                    cy += card_h + card_gap;
                }
            }

            if let Some((label, hit)) = footer {
                let fy = cards_y + 6.0 * s - scroll
                    + (input.messages.len() as f32) * (card_h + card_gap)
                    + empty_h;
                let r = UiRect::new(list_x + 14.0 * s, fy + 4.0 * s, list_w - 34.0 * s, 28.0 * s);
                if r.y + r.h > cards_y && r.y < cards_y + cards_h {
                    draw_subtle_button(
                        canvas,
                        text,
                        r,
                        label,
                        r.contains(mx, my),
                        c_surface,
                        c_hover,
                        c_border_soft,
                        if searching { c_info } else { c_text_sec },
                        ui_font,
                        11.2 * s,
                        s,
                    );
                    self.hits.push((r, hit));
                }
            }

            // List scrollbar
            if let Some(sb) = ScrollbarMetrics::compute(
                list_x + list_w - 8.0 * s,
                cards_y + 4.0 * s,
                5.0 * s,
                cards_h - 8.0 * s,
                content_h as usize,
                cards_h as usize,
                scroll as usize,
                24.0 * s,
            ) {
                sb.render(canvas, false, false, theme);
            }

            // Half-scrolled cards are painted over by the filter bar; their hit rects must not
            // reach under it either.
            clip_hits_to(&mut self.hits, list_hits_start, self.list_viewport);

            // Opaque Filter Bar drawn AFTER scrolled mail cards (clips top overflow cleanly!)
            canvas.fill_rect(list_x, body_y, list_w - 1.0, filter_h, c_surface);
            canvas.fill_rect(
                list_x,
                body_y + filter_h - 1.0,
                list_w - 1.0,
                1.0,
                c_border_soft,
            );

            let mut fx = list_x + 8.0 * s;
            let fy = body_y + (filter_h - 21.0 * s) * 0.5;
            for (lbl, flt, pw) in [
                ("Alle", ListFilter::All, 40.0 * s),
                ("Ungelesen", ListFilter::Unread, 72.0 * s),
                ("Markiert", ListFilter::Flagged, 60.0 * s),
            ] {
                let rect = UiRect::new(fx, fy, pw, 21.0 * s);
                let active = input.filter == flt;
                if active {
                    canvas.fill_rounded_rect(
                        rect.x,
                        rect.y,
                        rect.w,
                        rect.h,
                        5.0 * s,
                        c_accent_soft,
                    );
                } else if rect.contains(mx, my) {
                    canvas.fill_rounded_rect(rect.x, rect.y, rect.w, rect.h, 5.0 * s, c_hover);
                }
                text.draw_text(
                    canvas,
                    lbl,
                    rect.x as i32,
                    rect.y as i32,
                    rect.w as i32,
                    rect.h as i32,
                    TextStyle {
                        font_family: ui_font,
                        size: 11.0 * s,
                        bold: active,
                        color: if active { c_accent } else { c_text_sec },
                        align: TextAlign::Center,
                        ..TextStyle::default()
                    },
                );
                self.hits.push((rect, UiHit::SetFilter(flt)));
                fx += pw + 4.0 * s;
            }

            let count_lbl = match input.messages.len() {
                1 => "1 Mail".to_string(),
                n => format!("{n} Mails"),
            };
            let count_style = TextStyle {
                font_family: ui_font,
                size: 10.5 * s,
                color: c_text_muted,
                align: TextAlign::Right,
                ..TextStyle::default()
            };
            // Only when it doesn't collide with the filter pills (narrow list column).
            let count_right = list_x + list_w - 8.0 * s;
            if count_right - text.measure_width(&count_lbl, count_style) > fx + 4.0 * s {
                text.draw_text(
                    canvas,
                    &count_lbl,
                    (count_right - 70.0 * s) as i32,
                    body_y as i32,
                    (70.0 * s) as i32,
                    filter_h as i32,
                    count_style,
                );
            }

            // ===================================================================
            // 4. RIGHT COLUMN: READER PANE
            // ===================================================================
            let selected_msg = input.selected_message;

            // No quick reply under a draft: it's continued with "Bearbeiten".
            let quick_h = if selected_msg.is_some_and(|m| m.folder_role == FolderRole::Drafts) {
                0.0
            } else {
                (44.0 * s).round()
            };
            let reader_top_h = (body_h - quick_h).max(1.0);
            self.reader_viewport = UiRect::new(reader_x, body_y, reader_w, reader_top_h);

            if input.multi_selected.len() >= 2 {
                self.reader_max_scroll = 0.0;
                let n = input.multi_selected.len();
                let unread_any = input
                    .messages
                    .iter()
                    .any(|(m, _)| m.unread && input.multi_selected.contains(&m.id));
                let flagged_all = input
                    .messages
                    .iter()
                    .filter(|(m, _)| input.multi_selected.contains(&m.id))
                    .all(|(m, _)| m.flagged);
                let spam_all = input
                    .messages
                    .iter()
                    .filter(|(m, _)| input.multi_selected.contains(&m.id))
                    .all(|(m, _)| m.folder_role == FolderRole::Spam);
                let cy = body_y + (body_h * 0.32).max(40.0 * s);
                text.draw_text(
                    canvas,
                    &format!("{n} Nachrichten ausgewählt"),
                    reader_x as i32,
                    cy as i32,
                    reader_w as i32,
                    (28.0 * s) as i32,
                    TextStyle {
                        font_family: ui_font,
                        size: 16.0 * s,
                        bold: true,
                        color: c_text,
                        align: TextAlign::Center,
                        ..TextStyle::default()
                    },
                );
                text.draw_text(
                    canvas,
                    "Strg-Klick: einzeln  ·  Umschalt-Klick / Umschalt+↑↓: Bereich  ·  Strg+A: alle  ·  Esc: aufheben",
                    reader_x as i32,
                    (cy + 28.0 * s) as i32,
                    reader_w as i32,
                    (20.0 * s) as i32,
                    TextStyle {
                        font_family: ui_font,
                        size: 10.8 * s,
                        color: c_text_muted,
                        align: TextAlign::Center,
                        ..TextStyle::default()
                    },
                );
                let actions: [(&str, UiHit, Color); 7] = [
                    ("Archivieren  e", UiHit::ArchiveBtn, c_text),
                    ("Löschen  d", UiHit::DeleteBtn, c_err),
                    ("Verschieben…  m", UiHit::MoveBtn, c_text),
                    (
                        if unread_any {
                            "Als gelesen  u"
                        } else {
                            "Als ungelesen  u"
                        },
                        UiHit::ToggleUnreadBtn,
                        c_text,
                    ),
                    (
                        if flagged_all {
                            "Stern entfernen  s"
                        } else {
                            "Stern setzen  s"
                        },
                        UiHit::FlagBtn,
                        c_text,
                    ),
                    (
                        if spam_all { "Kein Spam  !" } else { "Spam  !" },
                        UiHit::SpamBtn,
                        c_text,
                    ),
                    ("Auswahl aufheben", UiHit::ClearSelection, c_text_sec),
                ];
                let bw = 150.0 * s;
                let bh = 28.0 * s;
                let gap = 8.0 * s;
                let cols =
                    (((reader_w - 32.0 * s + gap) / (bw + gap)).floor() as usize).clamp(1, 3);
                let grid_w = cols as f32 * bw + (cols as f32 - 1.0) * gap;
                let gx = reader_x + (reader_w - grid_w) * 0.5;
                let gy = cy + 62.0 * s;
                for (i, (label, hit, fg)) in actions.into_iter().enumerate() {
                    let r = UiRect::new(
                        gx + (i % cols) as f32 * (bw + gap),
                        gy + (i / cols) as f32 * (bh + gap),
                        bw,
                        bh,
                    );
                    draw_subtle_button(
                        canvas,
                        text,
                        r,
                        label,
                        r.contains(mx, my),
                        c_bg,
                        c_hover,
                        c_border_soft,
                        fg,
                        ui_font,
                        11.6 * s,
                        s,
                    );
                    self.hits.push((r, hit));
                }
            } else if let Some(msg) = selected_msg {
                let pad = (18.0 * s).round();
                let header_h = (114.0 * s).round();

                // Reader scrollable body FIRST (opaque Reader Header & Quick Reply drawn AFTER so scrolled blocks clip cleanly!)
                let reader_hits_start = self.hits.len();
                let content_y0 = body_y + header_h;
                let content_h_avail = (reader_top_h - header_h).max(1.0);
                let body_max_w = (reader_w - pad * 2.0 - 10.0 * s).max(120.0 * s) as i32;
                let scale_tenths = (s * 10.0).round() as u32;
                let has_html = msg.body_html.is_some();

                let content_key = (
                    msg.body_text.len(),
                    msg.body_html.as_deref().map_or(0, str::len),
                    msg.invite.is_some(),
                    msg.attachments.len(),
                );
                let cache_hit = self.reader_cache.as_ref().is_some_and(|c| {
                    c.message_id == msg.id
                        && c.content_key == content_key
                        && c.has_html == has_html
                        && c.body_max_w == body_max_w
                        && c.scale_tenths == scale_tenths
                });

                if !cache_hit {
                    let parsed_blocks =
                        parse_message_blocks(msg.body_html.as_deref(), &msg.body_text);
                    let mut blocks = Vec::with_capacity(parsed_blocks.len());
                    let mut cur_y = 14.0 * s;
                    if msg.invite.is_some() {
                        cur_y += 76.0 * s + 12.0 * s;
                    }
                    // Counting scans up to 1 MiB of HTML: do it once per layout, not per frame.
                    let external_images = msg
                        .body_html
                        .as_deref()
                        .map(count_external_images)
                        .unwrap_or(0);
                    if external_images > 0 {
                        cur_y += 30.0 * s + 10.0 * s;
                    }
                    if msg.crypto.is_some() {
                        cur_y += 30.0 * s + 10.0 * s;
                    }
                    let block_count = parsed_blocks.len();
                    let mut quote_depths: Vec<Option<u8>> = Vec::with_capacity(block_count);
                    for b in &parsed_blocks {
                        quote_depths.push(match b {
                            RichBlock::Quote { depth, .. } => Some(*depth),
                            _ => None,
                        });
                    }
                    for (idx, block) in parsed_blocks.into_iter().enumerate() {
                        let cur_qd = quote_depths[idx];
                        let join_top =
                            cur_qd.is_some() && idx > 0 && quote_depths[idx - 1] == cur_qd;
                        let join_bottom = cur_qd.is_some()
                            && idx + 1 < block_count
                            && quote_depths[idx + 1] == cur_qd;
                        let (mut block_h, mut gap_after) = measure_rich_block(
                            text, &block, body_max_w, ui_font, mono_font, c_text, c_text_sec, s,
                        );
                        if join_top {
                            block_h = (block_h - 3.0 * s).max(16.0 * s);
                        }
                        if join_bottom {
                            block_h = (block_h - 3.0 * s).max(16.0 * s);
                            gap_after = 0.0;
                        }
                        blocks.push(CachedReaderBlock {
                            y_off: cur_y,
                            height: block_h,
                            join_top,
                            join_bottom,
                            block,
                        });
                        cur_y += block_h + gap_after;
                    }
                    let attachments_y = cur_y;
                    if !msg.attachments.is_empty() {
                        // One 30 px row per line of chips: a fixed 48 px made every row after
                        // the first unreachable (outside the scroll range).
                        let rows = attachment_chip_rows(
                            text,
                            &msg.attachments,
                            body_max_w as f32,
                            ui_font,
                            s,
                        );
                        cur_y += 18.0 * s + rows as f32 * 30.0 * s;
                    }
                    self.reader_cache = Some(ReaderLayoutCache {
                        message_id: msg.id.clone(),
                        content_key,
                        external_images,
                        has_html,
                        body_max_w,
                        scale_tenths,
                        blocks,
                        attachments_y,
                        total_h: cur_y + 12.0 * s,
                    });
                }

                let layout = self.reader_cache.as_ref().expect("reader_cache populated");
                let conv_row_h = 38.0 * s;
                let conv_y = layout.total_h;
                let conv_h = if input.conversation.is_empty() {
                    0.0
                } else {
                    34.0 * s + input.conversation.len() as f32 * conv_row_h + 10.0 * s
                };
                let total_h = layout.total_h + conv_h;
                self.reader_max_scroll = (total_h - content_h_avail).max(0.0);
                let r_scroll = input.reader_scroll.clamp(0.0, self.reader_max_scroll);

                let rx = reader_x + pad;
                let clip_bottom = content_y0 + content_h_avail;

                let mut banner_y = content_y0 + 14.0 * s - r_scroll;

                // Optional Meeting Invite Card (with RSVP + Meeting Join)
                if let Some(inv) = &msg.invite {
                    let card_h = 76.0 * s;
                    if banner_y + card_h > content_y0 && banner_y < clip_bottom {
                        canvas.fill_rounded_rect(
                            rx,
                            banner_y,
                            body_max_w as f32,
                            card_h,
                            6.0 * s,
                            c_surface,
                        );
                        canvas.fill_rounded_rect(rx, banner_y, 3.5 * s, card_h, 2.0 * s, c_accent);
                        canvas.stroke_rounded_rect(
                            rx,
                            banner_y,
                            body_max_w as f32,
                            card_h,
                            6.0 * s,
                            1.0,
                            c_accent_border,
                        );
                        text.draw_text_ellipsized(
                            canvas,
                            &format!("Termin: {}", inv.title),
                            (rx + 12.0 * s) as i32,
                            (banner_y + 7.0 * s) as i32,
                            (body_max_w as f32 - 24.0 * s) as i32,
                            (18.0 * s) as i32,
                            TextStyle {
                                font_family: ui_font,
                                size: 12.2 * s,
                                bold: true,
                                color: c_text,
                                ..TextStyle::default()
                            },
                        );
                        text.draw_text_ellipsized(
                            canvas,
                            &format!("{}  ·  {}", inv.when_label, inv.location),
                            (rx + 12.0 * s) as i32,
                            (banner_y + 26.0 * s) as i32,
                            (body_max_w as f32 - 24.0 * s) as i32,
                            (16.0 * s) as i32,
                            TextStyle {
                                font_family: ui_font,
                                size: 11.0 * s,
                                color: c_text_sec,
                                ..TextStyle::default()
                            },
                        );
                        let mut bx = rx + 12.0 * s;
                        let by = banner_y + 46.0 * s;
                        let bh = 22.0 * s;
                        // Narrow reader: icon-only RSVP buttons (and join) so the row stays
                        // inside the card instead of running past its edge.
                        let avail = body_max_w as f32 - 24.0 * s;
                        let full_need = if inv.event_id.is_some() {
                            3.0 * 84.0
                        } else {
                            0.0
                        } + if inv.meeting_url.is_some() { 94.0 } else { 0.0 };
                        let compact = full_need * s > avail;
                        let join_w = if compact && (3.0 * 38.0 + 94.0) * s > avail {
                            32.0 * s
                        } else {
                            94.0 * s
                        };
                        if let Some(ref ev_id) = inv.event_id {
                            for (lbl, short, st, col) in [
                                ("✓ Zusagen", "✓", EventResponseStatus::Accepted, c_ok),
                                ("? Vorbehalt", "?", EventResponseStatus::Tentative, c_warn),
                                ("✕ Ablehnen", "✕", EventResponseStatus::Declined, c_err),
                            ] {
                                let lbl = if compact { short } else { lbl };
                                let bw = if compact { 32.0 * s } else { 78.0 * s };
                                let r = UiRect::new(bx, by, bw, bh);
                                let active = inv.status == st;
                                draw_subtle_button(
                                    canvas,
                                    text,
                                    r,
                                    lbl,
                                    r.contains(mx, my) || active,
                                    if active { col.with_alpha(36) } else { c_bg },
                                    col.with_alpha(48),
                                    if active { col } else { c_border_soft },
                                    if active { col } else { c_text_sec },
                                    ui_font,
                                    10.4 * s,
                                    s,
                                );
                                self.hits.push((r, UiHit::RespondEvent(ev_id.clone(), st)));
                                bx += bw + 6.0 * s;
                            }
                        }
                        if let Some(ref url) = inv.meeting_url {
                            let jr = UiRect::new(bx, by, join_w, bh);
                            canvas.fill_rounded_rect(jr.x, jr.y, jr.w, jr.h, 4.0 * s, c_accent);
                            text.draw_text(
                                canvas,
                                if join_w < 90.0 * s {
                                    "↗"
                                } else {
                                    "Beitreten ↗"
                                },
                                jr.x as i32,
                                jr.y as i32,
                                jr.w as i32,
                                jr.h as i32,
                                TextStyle {
                                    font_family: ui_font,
                                    size: 10.6 * s,
                                    bold: true,
                                    color: c_accent_text,
                                    align: TextAlign::Center,
                                    ..TextStyle::default()
                                },
                            );
                            self.hits.push((jr, UiHit::OpenUrl(url.clone())));
                        }
                    }
                    banner_y += card_h + 12.0 * s;
                }

                // OpenPGP / S/MIME status (and "Entschlüsseln" for wrapped content)
                if let Some(crypto) = &msg.crypto {
                    let bh = 30.0 * s;
                    if banner_y + bh > content_y0 && banner_y < clip_bottom {
                        let col = if crypto.is_warning() {
                            c_err
                        } else if crypto.signature.as_ref().is_some_and(|sig| {
                            sig.status == vexel_mail_core::model::SignatureStatus::Valid
                        }) || crypto.encrypted && !crypto.wrapped
                        {
                            c_ok
                        } else {
                            c_info
                        };
                        canvas.fill_rounded_rect(
                            rx,
                            banner_y,
                            body_max_w as f32,
                            bh,
                            5.0 * s,
                            col.with_alpha(22),
                        );
                        canvas.stroke_rounded_rect(
                            rx,
                            banner_y,
                            body_max_w as f32,
                            bh,
                            5.0 * s,
                            1.0,
                            col.with_alpha(70),
                        );
                        let btn_w = if crypto.wrapped { 112.0 * s } else { 0.0 };
                        let label = if crypto.wrapped {
                            if crypto.encrypted {
                                format!("🔒 Verschlüsselte Nachricht ({})", crypto.kind.label())
                            } else {
                                format!(
                                    "Signierte Nachricht ({}), Inhalt eingepackt",
                                    crypto.kind.label()
                                )
                            }
                        } else {
                            crypto.summary_de(&msg.sender_email)
                        };
                        text.draw_text_ellipsized(
                            canvas,
                            &label,
                            (rx + 10.0 * s) as i32,
                            banner_y as i32,
                            (body_max_w as f32 - btn_w - 20.0 * s).max(60.0) as i32,
                            bh as i32,
                            TextStyle {
                                font_family: ui_font,
                                size: 11.0 * s,
                                color: col,
                                ..TextStyle::default()
                            },
                        );
                        if crypto.wrapped {
                            let br = UiRect::new(
                                rx + body_max_w as f32 - btn_w - 6.0 * s,
                                banner_y + 4.0 * s,
                                btn_w,
                                22.0 * s,
                            );
                            draw_subtle_button(
                                canvas,
                                text,
                                br,
                                if crypto.encrypted {
                                    "Entschlüsseln"
                                } else {
                                    "Inhalt öffnen"
                                },
                                br.contains(mx, my),
                                c_bg,
                                col.with_alpha(36),
                                c_border_soft,
                                col,
                                ui_font,
                                10.4 * s,
                                s,
                            );
                            self.hits.push((br, UiHit::OpenEncrypted));
                        }
                    }
                    banner_y += bh + 10.0 * s;
                }

                // Blocked External Images Privacy Banner
                let blocked_imgs = self.reader_cache.as_ref().map_or(0, |c| c.external_images);
                if blocked_imgs > 0 {
                    let bh = 30.0 * s;
                    if banner_y + bh > content_y0 && banner_y < clip_bottom {
                        canvas.fill_rounded_rect(
                            rx,
                            banner_y,
                            body_max_w as f32,
                            bh,
                            5.0 * s,
                            c_info.with_alpha(22),
                        );
                        canvas.stroke_rounded_rect(
                            rx,
                            banner_y,
                            body_max_w as f32,
                            bh,
                            5.0 * s,
                            1.0,
                            c_info.with_alpha(70),
                        );
                        let open_w = 124.0 * s;
                        let label = if blocked_imgs == 1 {
                            "🛡 1 externes Bild zum Datenschutz blockiert".to_string()
                        } else {
                            format!("🛡 {blocked_imgs} externe Bilder zum Datenschutz blockiert")
                        };
                        text.draw_text_ellipsized(
                            canvas,
                            &label,
                            (rx + 10.0 * s) as i32,
                            banner_y as i32,
                            (body_max_w as f32 - open_w - 20.0 * s).max(60.0) as i32,
                            bh as i32,
                            TextStyle {
                                font_family: ui_font,
                                size: 11.0 * s,
                                color: c_info,
                                ..TextStyle::default()
                            },
                        );
                        let br = UiRect::new(
                            rx + body_max_w as f32 - open_w - 6.0 * s,
                            banner_y + 4.0 * s,
                            open_w,
                            22.0 * s,
                        );
                        draw_subtle_button(
                            canvas,
                            text,
                            br,
                            "Im Browser laden ↗",
                            br.contains(mx, my),
                            c_bg,
                            c_info.with_alpha(36),
                            c_border_soft,
                            c_info,
                            ui_font,
                            10.4 * s,
                            s,
                        );
                        self.hits.push((br, UiHit::OpenHtmlInBrowser));
                    }
                }

                // Draw ONLY visible rich blocks
                for entry in &layout.blocks {
                    let ry = content_y0 + entry.y_off - r_scroll;
                    if ry + entry.height <= content_y0 {
                        continue;
                    }
                    if ry >= clip_bottom {
                        break;
                    }
                    if let Some((hit_rect, url)) = draw_rich_block(
                        canvas,
                        text,
                        &entry.block,
                        rx,
                        ry,
                        body_max_w as f32,
                        entry.height,
                        entry.join_top,
                        entry.join_bottom,
                        content_y0,
                        clip_bottom,
                        (mx, my),
                        ui_font,
                        mono_font,
                        c_surface,
                        c_crust,
                        c_border_soft,
                        c_accent,
                        c_info,
                        c_warn,
                        c_text,
                        c_text_sec,
                        s,
                    ) {
                        self.hits.push((hit_rect, UiHit::OpenUrl(url)));
                    }
                }

                let mut ry = content_y0 + layout.attachments_y - r_scroll;

                // Attachments chips
                if !msg.attachments.is_empty() && ry < clip_bottom {
                    canvas.fill_rect(rx, ry, body_max_w as f32, 1.0, c_border_soft);
                    ry += 10.0 * s;
                    let mut ax = rx;
                    let chip_style = TextStyle {
                        font_family: ui_font,
                        size: 11.2 * s,
                        ..TextStyle::default()
                    };
                    let save_w = 26.0 * s;
                    let local_count = msg
                        .attachments
                        .iter()
                        .filter(|a| a.local_path.is_some())
                        .count();
                    let mut chips: Vec<(String, Option<usize>)> = msg
                        .attachments
                        .iter()
                        .enumerate()
                        .map(|(i, att)| {
                            (
                                format!("📎 {} ({})", att.filename, att.formatted_size()),
                                Some(i),
                            )
                        })
                        .collect();
                    if local_count >= 2 {
                        chips.push(("↓ Alle speichern".to_string(), None));
                    }
                    for (lbl, idx) in chips {
                        let local = idx
                            .and_then(|i| msg.attachments.get(i))
                            .and_then(|a| a.local_path.as_ref());
                        let extra = if local.is_some() { save_w } else { 0.0 };
                        let aw = (text.measure_width(&lbl, chip_style) + 20.0 * s + extra)
                            .min(body_max_w as f32);
                        if ax + aw > rx + body_max_w as f32 {
                            ax = rx;
                            ry += 30.0 * s;
                        }
                        if ry + 25.0 * s > content_y0 && ry < clip_bottom {
                            let chip_r = UiRect::new(ax, ry, aw, 25.0 * s);
                            let hovered = chip_r.contains(mx, my);
                            canvas.fill_rounded_rect(
                                ax,
                                ry,
                                aw,
                                25.0 * s,
                                6.0 * s,
                                if hovered { c_hover } else { c_surface },
                            );
                            canvas.stroke_rounded_rect(
                                ax,
                                ry,
                                aw,
                                25.0 * s,
                                6.0 * s,
                                1.0,
                                if hovered { c_accent } else { c_border_soft },
                            );
                            text.draw_text_ellipsized(
                                canvas,
                                &lbl,
                                (ax + 9.0 * s) as i32,
                                ry as i32,
                                (aw - 18.0 * s - extra) as i32,
                                (25.0 * s) as i32,
                                TextStyle {
                                    color: if idx.is_none() { c_accent } else { c_text },
                                    ..chip_style
                                },
                            );
                            match (idx, local) {
                                (Some(i), Some(lp)) => {
                                    // Chip body opens, the ↓ at its end saves ("Speichern
                                    // unter").
                                    let save_r =
                                        UiRect::new(ax + aw - save_w, ry, save_w, 25.0 * s);
                                    canvas.fill_rect(
                                        save_r.x,
                                        ry + 5.0 * s,
                                        1.0,
                                        15.0 * s,
                                        c_border_soft,
                                    );
                                    if save_r.contains(mx, my) {
                                        canvas.fill_rounded_rect(
                                            save_r.x + 2.0 * s,
                                            ry + 3.0 * s,
                                            save_r.w - 5.0 * s,
                                            19.0 * s,
                                            4.0 * s,
                                            c_accent_soft,
                                        );
                                    }
                                    text.draw_text(
                                        canvas,
                                        "↓",
                                        save_r.x as i32,
                                        ry as i32,
                                        save_r.w as i32,
                                        (25.0 * s) as i32,
                                        TextStyle {
                                            font_family: ui_font,
                                            size: 12.0 * s,
                                            bold: true,
                                            color: c_accent,
                                            align: TextAlign::Center,
                                            ..TextStyle::default()
                                        },
                                    );
                                    self.hits.push((
                                        UiRect::new(ax, ry, aw - save_w, 25.0 * s),
                                        UiHit::OpenAttachment(lp.clone()),
                                    ));
                                    self.hits.push((save_r, UiHit::SaveAttachment(i)));
                                }
                                (None, _) => {
                                    self.hits.push((chip_r, UiHit::SaveAllAttachments));
                                }
                                _ => {}
                            }
                        }
                        ax += aw + 8.0 * s;
                    }
                }

                // Conversation: the other mails of this thread, oldest first.
                if !input.conversation.is_empty() {
                    let mut cy = content_y0 + conv_y - r_scroll;
                    canvas.fill_rect(rx, cy, body_max_w as f32, 1.0, c_border_soft);
                    cy += 8.0 * s;
                    if cy + 22.0 * s > content_y0 && cy < clip_bottom {
                        text.draw_text(
                            canvas,
                            &format!("KONVERSATION · {} weitere", input.conversation.len()),
                            rx as i32,
                            cy as i32,
                            body_max_w,
                            (20.0 * s) as i32,
                            TextStyle {
                                font_family: ui_font,
                                size: 10.0 * s,
                                bold: true,
                                color: c_text_muted,
                                ..TextStyle::default()
                            },
                        );
                    }
                    cy += 26.0 * s;
                    for other in input.conversation {
                        if cy > clip_bottom {
                            break;
                        }
                        let r = UiRect::new(rx, cy, body_max_w as f32, conv_row_h - 4.0 * s);
                        if r.y + r.h > content_y0 {
                            let hov = r.contains(mx, my);
                            canvas.fill_rounded_rect(
                                r.x,
                                r.y,
                                r.w,
                                r.h,
                                5.0 * s,
                                if hov { c_hover } else { c_surface },
                            );
                            let own = other.folder_role == FolderRole::Sent;
                            let who = if own {
                                format!("Du → {}", other.recipients.join(", "))
                            } else {
                                other.sender_name.clone()
                            };
                            let when = other.formatted_time();
                            let when_w = 70.0 * s;
                            text.draw_text_ellipsized(
                                canvas,
                                &who,
                                (r.x + 10.0 * s) as i32,
                                (r.y + 2.0 * s) as i32,
                                (r.w * 0.45) as i32,
                                (16.0 * s) as i32,
                                TextStyle {
                                    font_family: ui_font,
                                    size: 11.4 * s,
                                    bold: other.unread,
                                    color: if own { c_accent } else { c_text },
                                    ..TextStyle::default()
                                },
                            );
                            text.draw_text(
                                canvas,
                                &when,
                                (r.x + r.w - when_w - 8.0 * s) as i32,
                                (r.y + 2.0 * s) as i32,
                                when_w as i32,
                                (16.0 * s) as i32,
                                TextStyle {
                                    font_family: ui_font,
                                    size: 10.4 * s,
                                    color: c_text_muted,
                                    align: TextAlign::Right,
                                    ..TextStyle::default()
                                },
                            );
                            text.draw_text_ellipsized(
                                canvas,
                                &other.snippet,
                                (r.x + 10.0 * s) as i32,
                                (r.y + 17.0 * s) as i32,
                                (r.w - 20.0 * s) as i32,
                                (16.0 * s) as i32,
                                TextStyle {
                                    font_family: ui_font,
                                    size: 10.6 * s,
                                    color: c_text_sec,
                                    ..TextStyle::default()
                                },
                            );
                            self.hits
                                .push((r, UiHit::OpenConversationMessage(other.id.clone())));
                        }
                        cy += conv_row_h;
                    }
                }

                // Reader scrollbar
                if let Some(sb) = ScrollbarMetrics::compute(
                    reader_x + reader_w - 8.0 * s,
                    content_y0 + 4.0 * s,
                    5.0 * s,
                    content_h_avail - 8.0 * s,
                    total_h as usize,
                    content_h_avail as usize,
                    r_scroll as usize,
                    24.0 * s,
                ) {
                    sb.render(canvas, false, false, theme);
                }

                // Links/RSVP buttons scrolled under the header or the quick-reply bar must not be
                // clickable through them.
                clip_hits_to(
                    &mut self.hits,
                    reader_hits_start,
                    UiRect::new(reader_x, content_y0, reader_w, content_h_avail),
                );

                // Opaque Reader Header drawn AFTER scrolled body (clips top scroll overflow cleanly!)
                canvas.fill_rect(reader_x, body_y, reader_w, header_h, c_bg);
                canvas.fill_rect(
                    reader_x,
                    body_y + header_h - 1.0,
                    reader_w,
                    1.0,
                    c_border_soft,
                );

                // Row 1: Full-width Subject
                let subj_max_w = (reader_w - pad * 2.0).max(80.0 * s);
                text.draw_text_ellipsized(
                    canvas,
                    &msg.subject,
                    (reader_x + pad) as i32,
                    (body_y + 10.0 * s) as i32,
                    subj_max_w as i32,
                    (26.0 * s) as i32,
                    TextStyle {
                        font_family: ui_font,
                        size: 15.0 * s,
                        bold: true,
                        color: c_text,
                        ..TextStyle::default()
                    },
                );

                // Row 2: Action buttons bar (Antworten, Allen antworten, Weiterleiten, Stern,
                // Ungelesen, Archivieren, Verschieben, Löschen). In a narrow reader the buttons that don't fit are left out by
                // priority (all stay reachable via shortcuts) instead of running off the edge.
                let act_h = (23.0 * s).round();
                let act_y = body_y + 40.0 * s;
                let gap = 4.0 * s;
                // (label, width, priority: lower = kept longer, hit, label color, font size)
                let actions: [(&str, f32, u8, UiHit, Color, f32); 10] = [
                    if msg.folder_role == FolderRole::Drafts {
                        ("Bearbeiten", 72.0, 0, UiHit::EditDraft, c_accent, 10.8)
                    } else {
                        ("Antworten", 68.0, 0, UiHit::ReplyBtn, c_text, 10.8)
                    },
                    ("Allen antworten", 96.0, 6, UiHit::ReplyAllBtn, c_text, 10.8),
                    ("Weiterleiten", 78.0, 4, UiHit::ForwardBtn, c_text, 10.8),
                    (
                        if msg.flagged { "★" } else { "☆" },
                        24.0,
                        3,
                        UiHit::FlagBtn,
                        if msg.flagged { c_warn } else { c_text_sec },
                        12.2,
                    ),
                    (
                        if msg.unread { "Gelesen" } else { "Ungelesen" },
                        64.0,
                        7,
                        UiHit::ToggleUnreadBtn,
                        c_text_sec,
                        10.5,
                    ),
                    ("Archivieren", 72.0, 1, UiHit::ArchiveBtn, c_text_sec, 10.5),
                    ("Verschieben ▾", 88.0, 5, UiHit::MoveBtn, c_text_sec, 10.5),
                    ("Löschen", 52.0, 2, UiHit::DeleteBtn, c_text_sec, 10.5),
                    if msg.folder_role == FolderRole::Spam {
                        ("Kein Spam", 66.0, 3, UiHit::SpamBtn, c_text_sec, 10.5)
                    } else {
                        ("Spam", 44.0, 8, UiHit::SpamBtn, c_text_sec, 10.5)
                    },
                    ("Drucken", 58.0, 9, UiHit::PrintBtn, c_text_sec, 10.5),
                ];
                // Not offered: answering/reading state/spam for a draft, spam for sent mail.
                let offered = |hit: &UiHit| match msg.folder_role {
                    FolderRole::Drafts => !matches!(
                        hit,
                        UiHit::ReplyAllBtn | UiHit::ToggleUnreadBtn | UiHit::SpamBtn
                    ),
                    FolderRole::Sent => !matches!(hit, UiHit::SpamBtn),
                    _ => true,
                };
                let avail_w = reader_w - pad * 2.0;
                let mut by_priority: Vec<usize> = (0..actions.len())
                    .filter(|&i| offered(&actions[i].3))
                    .collect();
                by_priority.sort_by_key(|&i| actions[i].2);
                let mut shown = [false; 10];
                let mut used_w = 0.0;
                for i in by_priority {
                    let w = (actions[i].1 * s).round() + gap;
                    if used_w + w - gap <= avail_w {
                        used_w += w;
                        shown[i] = true;
                    }
                }
                let mut ax = reader_x + pad;
                for (i, (label, w, _, hit, fg, size)) in actions.iter().enumerate() {
                    if !shown[i] {
                        continue;
                    }
                    let r = UiRect::new(ax, act_y, (w * s).round(), act_h);
                    ax += r.w + gap;
                    let hovered = r.contains(mx, my);
                    let is_delete = matches!(hit, UiHit::DeleteBtn);
                    draw_subtle_button(
                        canvas,
                        text,
                        r,
                        label,
                        hovered,
                        c_surface,
                        if is_delete {
                            c_err.with_alpha(36)
                        } else {
                            c_hover
                        },
                        c_border_soft,
                        if is_delete && hovered { c_err } else { *fg },
                        ui_font,
                        size * s,
                        s,
                    );
                    self.hits.push((r, hit.clone()));
                }
                let actions_end_x = ax - gap;

                if msg.body_html.is_some() {
                    let html_w = (72.0 * s).round();
                    let html_r =
                        UiRect::new(reader_x + reader_w - pad - html_w, act_y, html_w, act_h);
                    if html_r.x > actions_end_x + 6.0 * s {
                        draw_subtle_button(
                            canvas,
                            text,
                            html_r,
                            "Browser ↗",
                            html_r.contains(mx, my),
                            c_surface,
                            c_info.with_alpha(36),
                            c_border_soft,
                            c_info,
                            ui_font,
                            10.6 * s,
                            s,
                        );
                        self.hits.push((html_r, UiHit::OpenHtmlInBrowser));
                    }
                }

                // Row 3: Sender avatar + metadata row
                let meta_y = body_y + 72.0 * s;
                let av_sz = 30.0 * s;
                let proto_col = account_color(input.accounts, &msg.account_id, &acc_palette);
                canvas.fill_rounded_rect(
                    reader_x + pad,
                    meta_y,
                    av_sz,
                    av_sz,
                    7.0 * s,
                    proto_col.with_alpha(40),
                );
                text.draw_text(
                    canvas,
                    &msg.sender_initials(),
                    (reader_x + pad) as i32,
                    meta_y as i32,
                    av_sz as i32,
                    av_sz as i32,
                    TextStyle {
                        font_family: ui_font,
                        size: 11.2 * s,
                        bold: true,
                        color: proto_col,
                        align: TextAlign::Center,
                        ..TextStyle::default()
                    },
                );

                let sender_x = reader_x + pad + av_sz + 10.0 * s;
                let sender_w = (reader_w - pad * 2.0 - av_sz - 100.0 * s).max(80.0 * s);
                text.draw_text_ellipsized(
                    canvas,
                    &msg.sender_name,
                    sender_x as i32,
                    meta_y as i32,
                    sender_w as i32,
                    (15.0 * s) as i32,
                    TextStyle {
                        font_family: ui_font,
                        size: 12.2 * s,
                        bold: true,
                        color: c_text,
                        ..TextStyle::default()
                    },
                );
                // Long recipient lists (mailing lists, all-hands) were joined and shaped in full
                // every frame; show the first few and a count.
                let to_str = if msg.recipients.len() > 3 {
                    format!(
                        "{} +{} weitere",
                        msg.recipients[..3].join(", "),
                        msg.recipients.len() - 3
                    )
                } else {
                    msg.recipients.join(", ")
                };
                let addr_line = format!("{}  →  {}", msg.sender_email, to_str);
                text.draw_text_ellipsized(
                    canvas,
                    &addr_line,
                    sender_x as i32,
                    (meta_y + 15.0 * s) as i32,
                    (reader_w - pad * 2.0 - av_sz - 124.0 * s).max(80.0 * s) as i32,
                    (15.0 * s) as i32,
                    TextStyle {
                        font_family: ui_font,
                        size: 10.8 * s,
                        color: c_text_muted,
                        ..TextStyle::default()
                    },
                );

                let ts = msg.formatted_reader_time();
                // Which account the mail came in on (only worth saying with several).
                if let Some(acc) = input
                    .accounts
                    .iter()
                    .find(|a| a.id == msg.account_id)
                    .filter(|_| input.accounts.len() > 1)
                {
                    let acc_style = TextStyle {
                        font_family: ui_font,
                        size: 10.8 * s,
                        color: c_text_muted,
                        align: TextAlign::Right,
                        ..TextStyle::default()
                    };
                    let name_w = text
                        .measure_width(acc.display_name(), acc_style)
                        .min(104.0 * s);
                    let right = reader_x + reader_w - pad;
                    text.draw_text_ellipsized(
                        canvas,
                        acc.display_name(),
                        (right - name_w - 1.0 * s) as i32,
                        meta_y as i32,
                        (name_w + 1.0 * s) as i32,
                        (15.0 * s) as i32,
                        acc_style,
                    );
                    let dot = 6.0 * s;
                    canvas.fill_rounded_rect(
                        right - name_w - dot - 6.0 * s,
                        meta_y + (15.0 * s - dot) * 0.5,
                        dot,
                        dot,
                        dot * 0.5,
                        account_color(input.accounts, &acc.id, &acc_palette),
                    );
                }
                text.draw_text(
                    canvas,
                    &ts,
                    (reader_x + reader_w - pad - 110.0 * s) as i32,
                    (meta_y + 16.0 * s) as i32,
                    (110.0 * s) as i32,
                    (15.0 * s) as i32,
                    TextStyle {
                        font_family: ui_font,
                        size: 10.8 * s,
                        color: c_text_muted,
                        align: TextAlign::Right,
                        ..TextStyle::default()
                    },
                );

                // Quick Reply Bar docked at bottom of Reader
                if quick_h > 0.0 {
                    let qr_y = body_y + reader_top_h;
                    canvas.fill_rect(reader_x, qr_y, reader_w, quick_h, c_surface);
                    canvas.fill_rect(reader_x, qr_y, reader_w, 1.0, c_border_soft);

                    let send_w = (76.0 * s).round();
                    let input_h = (28.0 * s).round();
                    let input_y = qr_y + (quick_h - input_h) * 0.5;
                    let input_w = (reader_w - pad * 2.0 - send_w - 8.0 * s).max(80.0 * s);

                    quick_reply_input.focused = input.focus == FocusTarget::QuickReply;
                    let qr_placeholder = if msg.is_own_mail() {
                        format!(
                            "Schnellantwort {}...",
                            msg.list_party().replacen("An:", "an", 1)
                        )
                    } else {
                        format!("Schnellantwort an {}...", msg.sender_name)
                    };
                    let qr_res = quick_reply_input.render(
                        canvas,
                        text,
                        reader_x + pad,
                        input_y,
                        input_w,
                        input_h,
                        s,
                        theme,
                        &qr_placeholder,
                        12.0 * s,
                        None,
                    );
                    self.hits.push((qr_res.box_rect, UiHit::QuickReplyBox));

                    let send_r =
                        UiRect::new(reader_x + pad + input_w + 8.0 * s, input_y, send_w, input_h);
                    canvas.fill_rounded_rect(
                        send_r.x,
                        send_r.y,
                        send_r.w,
                        send_r.h,
                        5.0 * s,
                        c_accent,
                    );
                    text.draw_text(
                        canvas,
                        "Senden",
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
                    self.hits.push((send_r, UiHit::QuickReplySend));
                }
            } else {
                self.reader_max_scroll = 0.0;
                text.draw_text(
                    canvas,
                    "Keine Nachricht ausgewählt",
                    reader_x as i32,
                    (body_y + body_h * 0.45) as i32,
                    reader_w as i32,
                    (26.0 * s) as i32,
                    TextStyle {
                        font_family: ui_font,
                        size: 13.0 * s,
                        color: c_text_muted,
                        align: TextAlign::Center,
                        ..TextStyle::default()
                    },
                );
            }
        } // end AppMode::Mail

        // ===================================================================
        // 5. TOP TOOLBAR (drawn AFTER columns so scrolled content clips underneath!)
        // ===================================================================
        canvas.fill_rect(0.0, 0.0, w, toolbar_h, c_surface);
        canvas.fill_rect(0.0, toolbar_h - 1.0, w, 1.0, c_border_soft);

        let btn_h = (26.0 * s).round();
        let btn_y = ((toolbar_h - btn_h) * 0.5).round();
        let pad_x = (10.0 * s).round();
        let mut cursor_x = pad_x;

        let (primary_lbl, primary_hit) = match input.mode {
            AppMode::Mail => ("+ Verfassen", UiHit::ComposeBtn),
            AppMode::Calendar => ("+ Termin", UiHit::NewEventBtn),
            AppMode::Contacts => ("+ Kontakt", UiHit::NewContactBtn),
        };
        let compose_w = (92.0 * s).round();
        let compose_rect = UiRect::new(cursor_x, btn_y, compose_w, btn_h);
        canvas.fill_rounded_rect(
            compose_rect.x,
            compose_rect.y,
            compose_rect.w,
            compose_rect.h,
            5.0 * s,
            c_accent,
        );
        text.draw_text(
            canvas,
            primary_lbl,
            compose_rect.x as i32,
            compose_rect.y as i32,
            compose_rect.w as i32,
            compose_rect.h as i32,
            TextStyle {
                font_family: ui_font,
                size: 11.8 * s,
                bold: true,
                color: c_accent_text,
                align: TextAlign::Center,
                ..TextStyle::default()
            },
        );
        self.hits.push((compose_rect, primary_hit));
        cursor_x += compose_w + 8.0 * s;

        // Mode Switcher Segmented Pill (Mail | Kalender | Kontakte)
        let mode_items = [
            ("Mail", AppMode::Mail, 46.0 * s),
            ("Kalender", AppMode::Calendar, 68.0 * s),
            ("Kontakte", AppMode::Contacts, 68.0 * s),
        ];
        let seg_total_w: f32 = mode_items.iter().map(|(_, _, mw)| *mw).sum::<f32>() + 4.0 * s;
        canvas.fill_rounded_rect(cursor_x, btn_y, seg_total_w, btn_h, 5.0 * s, c_bg);
        canvas.stroke_rounded_rect(
            cursor_x,
            btn_y,
            seg_total_w,
            btn_h,
            5.0 * s,
            1.0,
            c_border_soft,
        );
        let mut mx_tab = cursor_x + 2.0 * s;
        for (lbl, mode_val, mw) in mode_items {
            let r = UiRect::new(mx_tab, btn_y + 2.0 * s, mw, btn_h - 4.0 * s);
            let active = input.mode == mode_val;
            if active {
                canvas.fill_rounded_rect(r.x, r.y, r.w, r.h, 4.0 * s, c_accent_soft);
            } else if r.contains(mx, my) {
                canvas.fill_rounded_rect(r.x, r.y, r.w, r.h, 4.0 * s, c_hover);
            }
            text.draw_text(
                canvas,
                lbl,
                r.x as i32,
                r.y as i32,
                r.w as i32,
                r.h as i32,
                TextStyle {
                    font_family: ui_font,
                    size: 11.2 * s,
                    bold: active,
                    color: if active { c_accent } else { c_text_sec },
                    align: TextAlign::Center,
                    ..TextStyle::default()
                },
            );
            self.hits.push((r, UiHit::SetMode(mode_val)));
            mx_tab += mw;
        }
        cursor_x += seg_total_w + 8.0 * s;

        // Right-hand group: sync state, then the accounts / settings entry. Theme and density
        // are no longer toolbar buttons: they are set once (and follow VEXEL DE by default).
        let set_w = btn_h;
        let set_rect = UiRect::new(w - pad_x - set_w, btn_y, set_w, btn_h);
        if set_rect.contains(mx, my) {
            canvas.fill_rounded_rect(
                set_rect.x,
                set_rect.y,
                set_rect.w,
                set_rect.h,
                5.0 * s,
                c_hover,
            );
        }
        draw_gear_icon(
            canvas,
            set_rect.x + set_w * 0.5,
            set_rect.y + btn_h * 0.5,
            7.5 * s,
            c_text_sec,
        );
        self.hits
            .push((set_rect, UiHit::SettingsOpen(SettingsPage::General)));

        let sync_lbl = if input.syncing {
            "Synchronisiere …".to_string()
        } else if let Some(t) = input.last_sync {
            format!("Aktualisiert {t}")
        } else {
            "Abrufen".to_string()
        };
        let sync_style = TextStyle {
            font_family: ui_font,
            size: 11.2 * s,
            color: if input.syncing { c_accent } else { c_text_sec },
            ..TextStyle::default()
        };
        let icon_only = cursor_x + 320.0 * s > set_rect.x;
        let sync_w = if icon_only {
            btn_h
        } else {
            (text.measure_width(&sync_lbl, sync_style) + 32.0 * s).round()
        };
        let sync_rect = UiRect::new(set_rect.x - 6.0 * s - sync_w, btn_y, sync_w, btn_h);
        if sync_rect.contains(mx, my) {
            canvas.fill_rounded_rect(
                sync_rect.x,
                sync_rect.y,
                sync_rect.w,
                sync_rect.h,
                5.0 * s,
                c_hover,
            );
        }
        let icon_cx = sync_rect.x + if icon_only { btn_h * 0.5 } else { 14.0 * s };
        draw_sync_icon(
            canvas,
            icon_cx,
            sync_rect.y + btn_h * 0.5,
            5.2 * s,
            if input.syncing { c_accent } else { c_ok },
            s,
        );
        if !icon_only {
            text.draw_text(
                canvas,
                &sync_lbl,
                (sync_rect.x + 25.0 * s) as i32,
                sync_rect.y as i32,
                (sync_rect.w - 27.0 * s) as i32,
                sync_rect.h as i32,
                sync_style,
            );
        }
        self.hits.push((sync_rect, UiHit::SyncBtn));

        // Search fills the gap between the mode switcher and the right-hand group, centred,
        // at most 420 px wide.
        let gap_l = cursor_x;
        let gap_r = sync_rect.x - 10.0 * s;
        let search_w = (gap_r - gap_l).min(420.0 * s).max(60.0 * s).round();
        let search_x = (gap_l + ((gap_r - gap_l) - search_w).max(0.0) * 0.5).round();

        search_input.focused = input.focus == FocusTarget::Search;
        let search_placeholder = match input.mode {
            AppMode::Mail => "Mails durchsuchen",
            AppMode::Calendar => "Termine filtern",
            AppMode::Contacts => "Kontakte suchen",
        };
        let search_res = search_input.render(
            canvas,
            text,
            search_x,
            btn_y,
            search_w,
            btn_h,
            s,
            theme,
            search_placeholder,
            11.8 * s,
            None,
        );
        self.hits.push((search_res.box_rect, UiHit::SearchBox));
        if !search_input.focused && search_input.is_empty() && search_w > 160.0 * s {
            // Key cap for the "/" shortcut instead of "[/]" in the placeholder text.
            let kc = 16.0 * s;
            let kx = search_res.box_rect.x + search_res.box_rect.w - kc - 6.0 * s;
            let ky = search_res.box_rect.y + (search_res.box_rect.h - kc) * 0.5;
            canvas.stroke_rounded_rect(kx, ky, kc, kc, 3.0 * s, 1.0, c_border);
            text.draw_text(
                canvas,
                "/",
                kx as i32,
                ky as i32,
                kc as i32,
                kc as i32,
                TextStyle {
                    font_family: ui_font,
                    size: 10.0 * s,
                    color: c_text_muted,
                    align: TextAlign::Center,
                    ..TextStyle::default()
                },
            );
        }

        // ===================================================================
        // 6. BOTTOM STATUSBAR
        // ===================================================================
        let st_y = h - status_h;
        canvas.fill_rect(0.0, st_y, w, status_h, c_titlebar);
        canvas.fill_rect(0.0, st_y, w, 1.0, c_border_soft);

        let status_owned;
        let left_status = if let Some(url) = input.hovered_url {
            status_owned = format!("Link öffnen: {url}");
            status_owned.as_str()
        } else if input.status_msg.is_empty() {
            // Idle: what the current view holds, not which libraries are loaded.
            status_owned = idle_status_text(input);
            status_owned.as_str()
        } else {
            input.status_msg
        };
        if !left_status.is_empty() {
            let dot_sz = 6.0 * s;
            canvas.fill_rounded_rect(
                10.0 * s,
                st_y + (status_h - dot_sz) * 0.5,
                dot_sz,
                dot_sz,
                dot_sz * 0.5,
                if input.syncing { c_accent } else { c_ok },
            );
        }
        // Shortcuts of the current view; the left status text gets whatever room they leave
        // (both used to claim >50 % of the width and overlapped on long status messages).
        // The full list lives in Einstellungen › Tastenkürzel.
        let right_hints = "Tastenkürzel: ?";
        let hints_style = TextStyle {
            font_family: ui_font,
            size: 10.4 * s,
            color: c_text_muted,
            align: TextAlign::Right,
            ..TextStyle::default()
        };
        let hints_w = text.measure_width(right_hints, hints_style);
        let show_hints = hints_w < w * 0.55;
        let left_w = if show_hints {
            w - hints_w - 60.0 * s
        } else {
            w - 32.0 * s
        };
        text.draw_text_ellipsized(
            canvas,
            left_status,
            (22.0 * s) as i32,
            st_y as i32,
            left_w.max(40.0 * s) as i32,
            status_h as i32,
            TextStyle {
                font_family: if input.hovered_url.is_some() {
                    mono_font
                } else {
                    ui_font
                },
                monospace: input.hovered_url.is_some(),
                size: 10.6 * s,
                color: if input.hovered_url.is_some() {
                    c_info
                } else {
                    c_text_muted
                },
                ..TextStyle::default()
            },
        );

        if show_hints {
            text.draw_text(
                canvas,
                right_hints,
                (w * 0.40) as i32,
                st_y as i32,
                (w * 0.60 - 10.0 * s) as i32,
                status_h as i32,
                hints_style,
            );
        }

        // Undo toast: floats above the status bar while a delete/archive/move is undoable.
        if let Some(label) = input.undo_label.filter(|_| input.mode == AppMode::Mail) {
            let label_style = TextStyle {
                font_family: ui_font,
                size: 12.0 * s,
                color: c_text,
                ..TextStyle::default()
            };
            let btn_lbl = "Rückgängig  Strg+Z";
            let btn_style = TextStyle {
                font_family: ui_font,
                size: 12.0 * s,
                bold: true,
                color: c_accent,
                align: TextAlign::Center,
                ..TextStyle::default()
            };
            let lw = text.measure_width(label, label_style);
            let bw = text.measure_width(btn_lbl, btn_style) + 20.0 * s;
            let th = 36.0 * s;
            let tw = (lw + bw + 44.0 * s).min(w - 24.0 * s);
            let tx = ((w - tw) * 0.5).round();
            let ty = st_y - th - 12.0 * s;
            canvas.fill_rounded_rect(tx, ty, tw, th, 8.0 * s, c_titlebar);
            canvas.stroke_rounded_rect(tx, ty, tw, th, 8.0 * s, 1.0, c_accent_border);
            text.draw_text_ellipsized(
                canvas,
                label,
                (tx + 16.0 * s) as i32,
                ty as i32,
                (tw - bw - 32.0 * s).max(20.0 * s) as i32,
                th as i32,
                label_style,
            );
            let br = UiRect::new(tx + tw - bw - 8.0 * s, ty + 5.0 * s, bw, th - 10.0 * s);
            if br.contains(mx, my) {
                canvas.fill_rounded_rect(br.x, br.y, br.w, br.h, 5.0 * s, c_accent_soft);
            }
            text.draw_text(
                canvas,
                btn_lbl,
                br.x as i32,
                br.y as i32,
                br.w as i32,
                br.h as i32,
                btn_style,
            );
            // The whole toast swallows clicks, so a near miss doesn't select the mail below.
            self.hits
                .push((UiRect::new(tx, ty, tw, th), UiHit::ToastBody));
            self.hits.push((br, UiHit::Undo));
        }

        // ===================================================================
        // 6. COMPOSE MODAL OVERLAY
        // ===================================================================
        if compose.open {
            self.hits
                .push((UiRect::new(0.0, 0.0, w, h), UiHit::ModalBackdrop));
            let mw = (540.0 * s).min(w - 32.0 * s);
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
                "Neue Nachricht",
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
                "Von",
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
            text.draw_text_ellipsized(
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
                account_color(input.accounts, &compose.account_id, &acc_palette),
            );
            if input.accounts.len() > 1 {
                self.hits.push((from_r, UiHit::ComposeCycleAccount));
            }
            fy += 26.0 * s;

            // An field
            text.draw_text(
                canvas,
                "An",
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
                "empfaenger@domain.de",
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
                "optional: kopie@domain.de",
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
                "optional: blindkopie@domain.de",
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
                "Betreff",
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
                "Betreff...",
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
                ("B", ComposeFormat::Bold, 24.0 * s, true),
                ("I", ComposeFormat::Italic, 24.0 * s, false),
                ("</>", ComposeFormat::Code, 34.0 * s, false),
                ("• Liste", ComposeFormat::List, 52.0 * s, false),
                ("> Zitat", ComposeFormat::Quote, 52.0 * s, false),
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
                    lbl,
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
                "📎 Anhang",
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
                "🖼 Bild",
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
                        "keine Vorschläge".into(),
                        UiHit::ComposeFieldBody,
                        c_text_muted,
                    ));
                }
                // Priority when room is short: best suggestion, then "learn", then the rest;
                // shown in reading order (suggestions first).
                chips.push((format!("„{word}“ lernen"), UiHit::SpellAddWord, c_text_sec));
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
                let hint = ["Ctrl+B/I/E · Markdown", "Markdown"]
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
                    "Dateipfad (z. B. ~/Dokumente/rechnung.pdf) + Enter",
                    11.0 * s,
                    None,
                );
                self.hits.push((pr.box_rect, UiHit::ComposeAttachPathField));
                let ok_r = UiRect::new(mx0 + mw - 12.0 * s - add_w, fy, add_w, 24.0 * s);
                draw_subtle_button(
                    canvas,
                    text,
                    ok_r,
                    "Anhängen",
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

            // Attached files chips row
            if !compose.attachments.is_empty() {
                let mut cx = mx0 + 12.0 * s;
                let ch = 20.0 * s;
                for (idx, path) in compose.attachments.iter().enumerate() {
                    let fname = std::path::Path::new(path)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or(path);
                    let lbl = format!("📎 {fname}  ✕");
                    let cw = (text.measure_width(
                        &lbl,
                        TextStyle {
                            font_family: ui_font,
                            size: 10.4 * s,
                            ..TextStyle::default()
                        },
                    ) + 14.0 * s)
                        .min(mw - 24.0 * s);
                    if cx + cw > mx0 + mw - 12.0 * s {
                        break;
                    }
                    let r = UiRect::new(cx, fy, cw, ch);
                    draw_subtle_button(
                        canvas,
                        text,
                        r,
                        &lbl,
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
                    cx += cw + 5.0 * s;
                }
                fy += ch + 6.0 * s;
            }

            // Multi-line top-aligned Nachricht textarea with selection highlight & click-to-caret
            let foot_h = 40.0 * s;
            let body_box_h = (my0 + mh - foot_h - fy - 8.0 * s).max(80.0 * s);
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
            // caret ran out of the box. Rows are re-wrapped only when text or width change.
            let wrap_key = {
                use std::hash::{Hash, Hasher};
                let mut h = std::collections::hash_map::DefaultHasher::new();
                compose.body.lines.hash(&mut h);
                (h.finish(), inner_w as i32)
            };
            if self.compose_wrap_key != Some(wrap_key) {
                self.compose_vrows.clear();
                for (row, line) in compose.body.lines.iter().enumerate() {
                    for (a, b) in wrap_line_segments(text, line, inner_w, text_style) {
                        self.compose_vrows.push((row, a, b));
                    }
                }
                self.compose_wrap_key = Some(wrap_key);
            }
            let (caret_row, caret_col) = (compose.body.row, compose.body.col);
            let caret_vis = self
                .compose_vrows
                .iter()
                .rposition(|&(r, a, _)| r == caret_row && a <= caret_col)
                .unwrap_or(0);
            let first_line = caret_vis.saturating_sub(max_vis_lines.saturating_sub(1));

            self.compose_body_rect = body_rect;
            self.compose_first_line = first_line;
            self.compose_line_h = line_h;
            self.compose_pad = pad_in;

            if compose.body.is_empty() {
                text.draw_text_ellipsized(
                    canvas,
                    "Nachricht schreiben... (Enter = neue Zeile, Ctrl+Enter = Senden)",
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
                        text.draw_text_ellipsized(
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
            let b_y = foot_y + (foot_h - 26.0 * s) * 0.5;
            let send_r = UiRect::new(mx0 + mw - 12.0 * s - send_w, b_y, send_w, 26.0 * s);
            let save_r = UiRect::new(send_r.x - 8.0 * s - save_w, b_y, save_w, 26.0 * s);
            let disc_r = UiRect::new(save_r.x - 8.0 * s - disc_w, b_y, disc_w, 26.0 * s);
            draw_subtle_button(
                canvas,
                text,
                save_r,
                "Speichern",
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
                if discard_armed {
                    "Wirklich?"
                } else {
                    "Verwerfen"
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
                "Senden",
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
            if let Some(kind) = input.compose_crypto {
                let mut tx = mx0 + 12.0 * s;
                for (label, on, hit) in [
                    ("🔏 Signieren", compose.sign, UiHit::ComposeToggleSign),
                    (
                        "🔒 Verschlüsseln",
                        compose.encrypt,
                        UiHit::ComposeToggleEncrypt,
                    ),
                ] {
                    let w = 104.0 * s;
                    if tx + w > disc_r.x - 8.0 * s {
                        break;
                    }
                    let r = UiRect::new(tx, b_y, w, 26.0 * s);
                    draw_subtle_button(
                        canvas,
                        text,
                        r,
                        label,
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
                if compose.sign || compose.encrypt {
                    text.draw_text_ellipsized(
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
                            text.draw_text_ellipsized(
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

        // ===================================================================
        // 7. ADD ACCOUNT MODAL OVERLAY (IMAP / SMTP + EXCHANGE 365)
        // ===================================================================
        if account_modal.open {
            self.hits
                .push((UiRect::new(0.0, 0.0, w, h), UiHit::ModalBackdrop));
            let err_h = if let Some(ref err) = account_modal.error_msg {
                let measured = text.measure_wrapped_height(
                    err,
                    (440.0 * s) as i32,
                    1.35,
                    TextStyle {
                        font_family: ui_font,
                        size: 11.2 * s,
                        color: c_err,
                        ..TextStyle::default()
                    },
                ) as f32;
                (measured + 18.0 * s).clamp(34.0 * s, 96.0 * s)
            } else {
                0.0
            };
            let prompt_h = if account_modal.tab == AccountModalTab::Exchange365
                && account_modal.m365_prompt.is_some()
            {
                94.0 * s
            } else {
                0.0
            };
            let base_h = match account_modal.tab {
                AccountModalTab::Imap => 362.0 * s,
                AccountModalTab::Exchange365 => 278.0 * s + prompt_h,
                // Grows with the account list (it used to show only the first four accounts).
                AccountModalTab::Manage => {
                    let selected = account_modal.manage_selected_id.as_deref();
                    let extra = match input
                        .accounts
                        .iter()
                        .find(|a| Some(a.id.as_str()) == selected)
                        .map(|a| a.protocol)
                    {
                        // CalDAV + CardDAV rows / the "Abwesenheitsnotiz…" button.
                        Some(ProtocolKind::Imap) => 66.0,
                        Some(ProtocolKind::Exchange365) => 33.0,
                        _ => 0.0,
                    };
                    // 447 fits four account rows; fewer accounts shrink the dialog.
                    let rows = match input.accounts.len().min(MAX_MANAGED_ACCOUNTS_SHOWN) {
                        0 => 4,
                        n => n,
                    };
                    (447.0 + extra) * s + (rows as f32 - 4.0) * 34.0 * s
                }
            };
            let mw = (510.0 * s).min(w - 32.0 * s);
            let mh = (base_h + if err_h > 0.0 { err_h + 10.0 * s } else { 0.0 }).min(h - 32.0 * s);
            let mx0 = ((w - mw) * 0.5).max(16.0 * s);
            let my0 = ((h - mh) * 0.5).max(16.0 * s);

            canvas.fill_rect(0.0, 0.0, w, h, Color::rgba(10, 12, 20, 130));
            canvas.fill_rounded_rect(mx0, my0, mw, mh, 8.0 * s, c_titlebar);
            canvas.stroke_rounded_rect(mx0, my0, mw, mh, 8.0 * s, 1.0, c_accent_border);

            let head_h = 36.0 * s;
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
                if account_modal.tab == AccountModalTab::Manage {
                    "Konten verwalten"
                } else {
                    "E-Mail-Konto hinzufügen"
                },
                (mx0 + 14.0 * s) as i32,
                my0 as i32,
                (mw - 54.0 * s) as i32,
                head_h as i32,
                TextStyle {
                    font_family: ui_font,
                    size: 12.5 * s,
                    bold: true,
                    color: c_text,
                    ..TextStyle::default()
                },
            );

            let close_r = UiRect::new(mx0 + mw - 30.0 * s, my0 + 6.0 * s, 24.0 * s, 24.0 * s);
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
            self.hits.push((close_r, UiHit::AccountClose));

            // Protocol tab switcher (IMAP / SMTP · Exchange 365 · Verwalten)
            let mut fy = my0 + head_h + 12.0 * s;
            let tab_h = 26.0 * s;
            let tab_w = (mw - 40.0 * s) / 3.0;
            for (idx, (lbl, tab)) in [
                ("IMAP / SMTP", AccountModalTab::Imap),
                ("Exchange 365", AccountModalTab::Exchange365),
                ("Verwalten", AccountModalTab::Manage),
            ]
            .into_iter()
            .enumerate()
            {
                let tr = UiRect::new(
                    mx0 + 14.0 * s + (idx as f32) * (tab_w + 6.0 * s),
                    fy,
                    tab_w,
                    tab_h,
                );
                let active = account_modal.tab == tab;
                canvas.fill_rounded_rect(
                    tr.x,
                    tr.y,
                    tr.w,
                    tr.h,
                    5.0 * s,
                    if active {
                        c_accent_soft
                    } else if tr.contains(mx, my) {
                        c_hover
                    } else {
                        c_bg
                    },
                );
                canvas.stroke_rounded_rect(
                    tr.x,
                    tr.y,
                    tr.w,
                    tr.h,
                    5.0 * s,
                    1.0,
                    if active {
                        c_accent_border
                    } else {
                        c_border_soft
                    },
                );
                text.draw_text(
                    canvas,
                    lbl,
                    tr.x as i32,
                    tr.y as i32,
                    tr.w as i32,
                    tr.h as i32,
                    TextStyle {
                        font_family: ui_font,
                        size: 11.6 * s,
                        bold: active,
                        color: if active { c_accent } else { c_text_sec },
                        align: TextAlign::Center,
                        ..TextStyle::default()
                    },
                );
                self.hits.push((tr, UiHit::AccountTabSelect(tab)));
            }
            fy += tab_h + 12.0 * s;

            let lbl_w = 88.0 * s;
            let fx = mx0 + 14.0 * s + lbl_w;
            let fw = mw - 28.0 * s - lbl_w;
            let fh = 28.0 * s;
            let gap = 10.0 * s;

            let draw_field = |canvas: &mut Canvas,
                              text: &mut TextEngine,
                              label: &str,
                              field: &mut TextInput,
                              focused: bool,
                              placeholder: &str,
                              y: f32| {
                text.draw_text(
                    canvas,
                    label,
                    (mx0 + 14.0 * s) as i32,
                    y as i32,
                    lbl_w as i32,
                    fh as i32,
                    TextStyle {
                        font_family: ui_font,
                        size: 11.8 * s,
                        color: c_text_muted,
                        ..TextStyle::default()
                    },
                );
                field.focused = focused;
                field.render(
                    canvas,
                    text,
                    fx,
                    y,
                    fw,
                    fh,
                    s,
                    theme,
                    placeholder,
                    12.0 * s,
                    None,
                )
            };

            match account_modal.tab {
                AccountModalTab::Imap => {
                    let r_email = draw_field(
                        canvas,
                        text,
                        "E-Mail",
                        &mut account_modal.email,
                        input.focus == FocusTarget::AccountEmail,
                        "name@mailbox.org",
                        fy,
                    );
                    self.hits.push((r_email.box_rect, UiHit::AccountFieldEmail));
                    if let Some(act) = r_email.action_rect {
                        self.hits
                            .push((act, UiHit::AccountClearField(FocusTarget::AccountEmail)));
                    }
                    fy += fh + gap;

                    let r_name = draw_field(
                        canvas,
                        text,
                        "Name",
                        &mut account_modal.name,
                        input.focus == FocusTarget::AccountName,
                        "Anzeigename (optional)",
                        fy,
                    );
                    self.hits.push((r_name.box_rect, UiHit::AccountFieldName));
                    if let Some(act) = r_name.action_rect {
                        self.hits
                            .push((act, UiHit::AccountClearField(FocusTarget::AccountName)));
                    }
                    fy += fh + gap;

                    let r_imap = draw_field(
                        canvas,
                        text,
                        "IMAP-Host",
                        &mut account_modal.imap_host,
                        input.focus == FocusTarget::AccountImapHost,
                        "Auto (z.B. imap.mailbox.org:993)",
                        fy,
                    );
                    self.hits.push((r_imap.box_rect, UiHit::AccountFieldImap));
                    if let Some(act) = r_imap.action_rect {
                        self.hits
                            .push((act, UiHit::AccountClearField(FocusTarget::AccountImapHost)));
                    }
                    fy += fh + gap;

                    let r_smtp = draw_field(
                        canvas,
                        text,
                        "SMTP-Host",
                        &mut account_modal.smtp_host,
                        input.focus == FocusTarget::AccountSmtpHost,
                        "Auto (z.B. smtp.mailbox.org:587)",
                        fy,
                    );
                    self.hits.push((r_smtp.box_rect, UiHit::AccountFieldSmtp));
                    if let Some(act) = r_smtp.action_rect {
                        self.hits
                            .push((act, UiHit::AccountClearField(FocusTarget::AccountSmtpHost)));
                    }
                    fy += fh + gap;

                    let pw_res = {
                        text.draw_text(
                            canvas,
                            "Passwort",
                            (mx0 + 14.0 * s) as i32,
                            fy as i32,
                            lbl_w as i32,
                            fh as i32,
                            TextStyle {
                                font_family: ui_font,
                                size: 11.8 * s,
                                color: c_text_muted,
                                ..TextStyle::default()
                            },
                        );
                        account_modal.password.focused =
                            input.focus == FocusTarget::AccountPassword;
                        account_modal.password.render(
                            canvas,
                            text,
                            fx,
                            fy,
                            fw,
                            fh,
                            s,
                            theme,
                            "App-Passwort / IMAP-Passwort",
                            12.0 * s,
                            None,
                        )
                    };
                    self.hits
                        .push((pw_res.box_rect, UiHit::AccountFieldPassword));
                    if let Some(eye_r) = pw_res.action_rect {
                        self.hits.push((eye_r, UiHit::AccountTogglePasswordReveal));
                    }
                    fy += fh + gap;
                }
                AccountModalTab::Exchange365 => {
                    let r_client = draw_field(
                        canvas,
                        text,
                        "Client-ID",
                        &mut account_modal.m365_client_id,
                        input.focus == FocusTarget::AccountM365ClientId,
                        "Entra ID Application (Client) ID",
                        fy,
                    );
                    self.hits
                        .push((r_client.box_rect, UiHit::AccountFieldM365ClientId));
                    if let Some(act) = r_client.action_rect {
                        self.hits.push((
                            act,
                            UiHit::AccountClearField(FocusTarget::AccountM365ClientId),
                        ));
                    }
                    fy += fh + gap;

                    let r_tenant = draw_field(
                        canvas,
                        text,
                        "Tenant-ID",
                        &mut account_modal.m365_tenant_id,
                        input.focus == FocusTarget::AccountM365TenantId,
                        "common (oder deine Entra Tenant-ID)",
                        fy,
                    );
                    self.hits
                        .push((r_tenant.box_rect, UiHit::AccountFieldM365TenantId));
                    if let Some(act) = r_tenant.action_rect {
                        self.hits.push((
                            act,
                            UiHit::AccountClearField(FocusTarget::AccountM365TenantId),
                        ));
                    }
                    fy += fh + 8.0 * s;

                    text.draw_text_wrapped(
                        canvas,
                        "Entra ID App: Mobile/Desktop (Redirect http://localhost) + Scopes Mail.ReadWrite, Mail.Send, User.Read, offline_access. Tipp für VM: „Device-Code“ erlaubt Login im Host-Browser!",
                        (mx0 + 14.0 * s) as i32,
                        fy as i32,
                        (mw - 28.0 * s) as i32,
                        (44.0 * s) as i32,
                        1.35,
                        TextStyle {
                            font_family: ui_font,
                            size: 10.8 * s,
                            color: c_text_muted,
                            ..TextStyle::default()
                        },
                    );
                    fy += 46.0 * s;

                    if let Some(ref prompt) = account_modal.m365_prompt {
                        let px0 = mx0 + 14.0 * s;
                        let pw = mw - 28.0 * s;
                        let ph = 86.0 * s;
                        canvas.fill_rounded_rect(px0, fy, pw, ph, 6.0 * s, c_surface);
                        canvas.stroke_rounded_rect(px0, fy, pw, ph, 6.0 * s, 1.0, c_accent_border);

                        text.draw_text_ellipsized(
                            canvas,
                            &prompt.title,
                            (px0 + 10.0 * s) as i32,
                            (fy + 7.0 * s) as i32,
                            (pw - 20.0 * s) as i32,
                            (16.0 * s) as i32,
                            TextStyle {
                                font_family: ui_font,
                                size: 11.2 * s,
                                bold: true,
                                color: c_text,
                                ..TextStyle::default()
                            },
                        );

                        if let Some(ref code) = prompt.code {
                            text.draw_text(
                                canvas,
                                code,
                                (px0 + 10.0 * s) as i32,
                                (fy + 27.0 * s) as i32,
                                (165.0 * s) as i32,
                                (24.0 * s) as i32,
                                TextStyle {
                                    font_family: mono_font,
                                    monospace: true,
                                    size: 16.0 * s,
                                    bold: true,
                                    color: c_accent,
                                    ..TextStyle::default()
                                },
                            );
                            let copy_r =
                                UiRect::new(px0 + pw - 96.0 * s, fy + 26.0 * s, 86.0 * s, 24.0 * s);
                            draw_subtle_button(
                                canvas,
                                text,
                                copy_r,
                                "Kopieren",
                                copy_r.contains(mx, my),
                                c_bg,
                                c_accent_soft,
                                c_border_soft,
                                c_accent,
                                ui_font,
                                11.0 * s,
                                s,
                            );
                            self.hits.push((copy_r, UiHit::AccountM365CopyCode));
                        }

                        let open_r =
                            UiRect::new(px0 + pw - 102.0 * s, fy + 56.0 * s, 92.0 * s, 22.0 * s);
                        text.draw_text_ellipsized(
                            canvas,
                            &prompt.url,
                            (px0 + 10.0 * s) as i32,
                            (fy + 56.0 * s) as i32,
                            (pw - 120.0 * s) as i32,
                            (22.0 * s) as i32,
                            TextStyle {
                                font_family: mono_font,
                                monospace: true,
                                size: 10.4 * s,
                                color: c_info,
                                ..TextStyle::default()
                            },
                        );
                        draw_subtle_button(
                            canvas,
                            text,
                            open_r,
                            "Öffnen ↗",
                            open_r.contains(mx, my),
                            c_bg,
                            c_info.with_alpha(36),
                            c_border_soft,
                            c_info,
                            ui_font,
                            10.6 * s,
                            s,
                        );
                        self.hits.push((open_r, UiHit::AccountM365OpenUrl));
                        fy += ph + 8.0 * s;
                    }
                }
                AccountModalTab::Manage => {
                    fy = render_account_manage_tab(
                        canvas,
                        text,
                        &pal,
                        input.accounts,
                        account_modal.manage_selected_id.as_deref(),
                        input.armed_delete,
                        &mut account_modal.manage_name,
                        &mut account_modal.manage_signature,
                        &mut account_modal.manage_sig_html,
                        &mut account_modal.manage_reply_to,
                        &mut account_modal.manage_crypto,
                        &mut account_modal.manage_caldav,
                        &mut account_modal.manage_carddav,
                        input.focus,
                        input.pointer_pos,
                        mx0,
                        mw,
                        fy,
                        s,
                        &mut self.hits,
                    );
                }
            }

            if let Some(ref err) = account_modal.error_msg {
                if err_h > 0.0 {
                    let ex = mx0 + 14.0 * s;
                    let ew = mw - 28.0 * s;
                    canvas.fill_rounded_rect(ex, fy, ew, err_h, 6.0 * s, c_err.with_alpha(32));
                    canvas.stroke_rounded_rect(
                        ex,
                        fy,
                        ew,
                        err_h,
                        6.0 * s,
                        1.0,
                        c_err.with_alpha(120),
                    );
                    text.draw_text_wrapped(
                        canvas,
                        err,
                        (ex + 10.0 * s) as i32,
                        (fy + 8.0 * s) as i32,
                        (ew - 20.0 * s) as i32,
                        (err_h - 14.0 * s) as i32,
                        1.35,
                        TextStyle {
                            font_family: ui_font,
                            size: 11.2 * s,
                            color: c_err,
                            ..TextStyle::default()
                        },
                    );
                }
            }

            let foot_h = 44.0 * s;
            let foot_y = my0 + mh - foot_h;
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

            let by = foot_y + (foot_h - 26.0 * s) * 0.5;
            match account_modal.tab {
                AccountModalTab::Imap => {
                    text.draw_text(
                        canvas,
                        "Tab wechselt Felder · Verbindung wird getestet",
                        (mx0 + 14.0 * s) as i32,
                        foot_y as i32,
                        (mw - 210.0 * s) as i32,
                        foot_h as i32,
                        TextStyle {
                            font_family: ui_font,
                            size: 10.5 * s,
                            color: c_text_muted,
                            ..TextStyle::default()
                        },
                    );
                    let save_w = 104.0 * s;
                    let cancel_w = 82.0 * s;
                    let save_r = UiRect::new(mx0 + mw - 14.0 * s - save_w, by, save_w, 26.0 * s);
                    let cancel_r =
                        UiRect::new(save_r.x - 8.0 * s - cancel_w, by, cancel_w, 26.0 * s);

                    draw_subtle_button(
                        canvas,
                        text,
                        cancel_r,
                        "Abbrechen",
                        cancel_r.contains(mx, my),
                        c_bg,
                        c_hover,
                        c_border_soft,
                        c_text_sec,
                        ui_font,
                        11.8 * s,
                        s,
                    );
                    canvas.fill_rounded_rect(
                        save_r.x,
                        save_r.y,
                        save_r.w,
                        save_r.h,
                        5.0 * s,
                        c_accent,
                    );
                    text.draw_text(
                        canvas,
                        "Verbinden",
                        save_r.x as i32,
                        save_r.y as i32,
                        save_r.w as i32,
                        save_r.h as i32,
                        TextStyle {
                            font_family: ui_font,
                            size: 12.0 * s,
                            bold: true,
                            color: c_accent_text,
                            align: TextAlign::Center,
                            ..TextStyle::default()
                        },
                    );
                    self.hits.push((cancel_r, UiHit::AccountCancel));
                    self.hits.push((save_r, UiHit::AccountSave));
                }
                AccountModalTab::Exchange365 => {
                    let dev_w = 108.0 * s;
                    let pkce_w = 116.0 * s;
                    let cancel_w = 82.0 * s;
                    let dev_r = UiRect::new(mx0 + mw - 14.0 * s - dev_w, by, dev_w, 26.0 * s);
                    let pkce_r = UiRect::new(dev_r.x - 8.0 * s - pkce_w, by, pkce_w, 26.0 * s);
                    let cancel_r = UiRect::new(mx0 + 14.0 * s, by, cancel_w, 26.0 * s);

                    draw_subtle_button(
                        canvas,
                        text,
                        cancel_r,
                        "Abbrechen",
                        cancel_r.contains(mx, my),
                        c_bg,
                        c_hover,
                        c_border_soft,
                        c_text_sec,
                        ui_font,
                        11.8 * s,
                        s,
                    );
                    draw_subtle_button(
                        canvas,
                        text,
                        pkce_r,
                        "Browser (PKCE)",
                        pkce_r.contains(mx, my),
                        c_bg,
                        c_hover,
                        c_border_soft,
                        c_text,
                        ui_font,
                        11.5 * s,
                        s,
                    );
                    canvas.fill_rounded_rect(dev_r.x, dev_r.y, dev_r.w, dev_r.h, 5.0 * s, c_accent);
                    text.draw_text(
                        canvas,
                        "Device-Code",
                        dev_r.x as i32,
                        dev_r.y as i32,
                        dev_r.w as i32,
                        dev_r.h as i32,
                        TextStyle {
                            font_family: ui_font,
                            size: 11.8 * s,
                            bold: true,
                            color: c_accent_text,
                            align: TextAlign::Center,
                            ..TextStyle::default()
                        },
                    );
                    self.hits.push((cancel_r, UiHit::AccountCancel));
                    self.hits.push((pkce_r, UiHit::AccountM365PkceLogin));
                    self.hits.push((dev_r, UiHit::AccountM365DeviceCodeLogin));
                }
                AccountModalTab::Manage => {
                    let save_w = 112.0 * s;
                    let cancel_w = 82.0 * s;
                    let save_r = UiRect::new(mx0 + mw - 14.0 * s - save_w, by, save_w, 26.0 * s);
                    let cancel_r =
                        UiRect::new(save_r.x - 8.0 * s - cancel_w, by, cancel_w, 26.0 * s);
                    draw_subtle_button(
                        canvas,
                        text,
                        cancel_r,
                        "Schließen",
                        cancel_r.contains(mx, my),
                        c_bg,
                        c_hover,
                        c_border_soft,
                        c_text_sec,
                        ui_font,
                        11.6 * s,
                        s,
                    );
                    canvas.fill_rounded_rect(
                        save_r.x,
                        save_r.y,
                        save_r.w,
                        save_r.h,
                        5.0 * s,
                        c_accent,
                    );
                    text.draw_text(
                        canvas,
                        "Speichern",
                        save_r.x as i32,
                        save_r.y as i32,
                        save_r.w as i32,
                        save_r.h as i32,
                        TextStyle {
                            font_family: ui_font,
                            size: 11.8 * s,
                            bold: true,
                            color: c_accent_text,
                            align: TextAlign::Center,
                            ..TextStyle::default()
                        },
                    );
                    self.hits.push((cancel_r, UiHit::AccountClose));
                    self.hits.push((save_r, UiHit::AccountManageSave));
                }
            }
        }

        // ===================================================================
        // 8. MOVE-TO-FOLDER, NEW EVENT & NEW CONTACT MODALS
        // ===================================================================
        if move_modal.open
            || folder_modal.open
            || input.outbox_open
            || event_modal.open
            || contact_modal.open
        {
            self.hits
                .push((UiRect::new(0.0, 0.0, w, h), UiHit::ModalBackdrop));
        }
        if account_modal.open && account_modal.auto_reply.open {
            self.hits
                .push((UiRect::new(0.0, 0.0, w, h), UiHit::ModalBackdrop));
            let name = input
                .accounts
                .iter()
                .find(|a| a.id == account_modal.auto_reply.account_id)
                .map(|a| a.name.clone())
                .unwrap_or_default();
            render_auto_reply_modal(
                canvas,
                text,
                &pal,
                &mut account_modal.auto_reply,
                &name,
                input.focus,
                input.pointer_pos,
                w,
                h,
                s,
                &mut self.hits,
            );
        }
        if input.outbox_open {
            render_outbox_modal(
                canvas,
                text,
                &pal,
                input.outbox,
                input.armed_delete,
                input.pointer_pos,
                w,
                h,
                s,
                &mut self.hits,
            );
        }
        if folder_modal.open {
            render_folder_modal(
                canvas,
                text,
                &pal,
                folder_modal,
                input.accounts,
                input.folders,
                input.armed_delete,
                input.focus,
                input.pointer_pos,
                w,
                h,
                s,
                &mut self.hits,
            );
        }
        if move_modal.open {
            render_move_folder_modal(
                canvas,
                text,
                &pal,
                move_modal,
                input.folders,
                input.pointer_pos,
                w,
                h,
                s,
                &mut self.hits,
            );
        }
        if event_modal.open {
            render_new_event_modal(
                canvas,
                text,
                &pal,
                event_modal,
                input.accounts,
                input.focus,
                input.pointer_pos,
                w,
                h,
                s,
                &mut self.hits,
            );
        }
        if contact_modal.open {
            render_new_contact_modal(
                canvas,
                text,
                &pal,
                contact_modal,
                input.focus,
                input.pointer_pos,
                w,
                h,
                s,
                &mut self.hits,
            );
        }
        if settings.open {
            render_settings(
                canvas,
                text,
                &pal,
                settings,
                settings_view,
                input.pointer_pos,
                w,
                h,
                s,
                &mut self.hits,
            );
        }
    }
}

/// Intersects every hit rect pushed since `start` with `viewport`, dropping the invisible ones.
pub(crate) const MAX_MANAGED_ACCOUNTS_SHOWN: usize = 10;

/// Number of chip rows the reader's attachment list needs (same wrapping as when drawing).
fn attachment_chip_rows(
    text: &mut TextEngine,
    attachments: &[vexel_mail_core::model::Attachment],
    max_w: f32,
    ui_font: Option<&str>,
    s: f32,
) -> usize {
    let mut rows = 1;
    let mut ax = 0.0;
    for att in attachments {
        let lbl = format!("📎 {} ({})", att.filename, att.formatted_size());
        let aw = (text.measure_width(
            &lbl,
            TextStyle {
                font_family: ui_font,
                size: 11.2 * s,
                ..TextStyle::default()
            },
        ) + 20.0 * s)
            .min(max_w);
        if ax > 0.0 && ax + aw > max_w {
            rows += 1;
            ax = 0.0;
        }
        ax += aw + 8.0 * s;
    }
    rows
}

/// Splits `line` into byte ranges that each fit `max_w`, breaking after the last space where
/// possible (else mid-word). An empty line yields one empty range.
pub(crate) fn wrap_line_segments(
    text: &mut TextEngine,
    line: &str,
    max_w: f32,
    style: TextStyle<'_>,
) -> Vec<(usize, usize)> {
    if line.is_empty() {
        return vec![(0, 0)];
    }
    let mut out = Vec::new();
    let mut start = 0;
    while start < line.len() {
        let rest = &line[start..];
        let mut fit = text.byte_offset_for_x(rest, max_w, style).min(rest.len());
        while fit > 0 && !rest.is_char_boundary(fit) {
            fit -= 1;
        }
        if fit >= rest.len() {
            out.push((start, line.len()));
            break;
        }
        let cut = if fit == 0 {
            rest.chars().next().map_or(rest.len(), char::len_utf8)
        } else {
            match rest[..fit].rfind(' ') {
                Some(sp) if sp > 0 => sp + 1,
                _ => fit,
            }
        };
        out.push((start, start + cut));
        start += cut;
    }
    out
}

/// Unread badge text; four digits don't fit a sidebar pill.
pub(crate) fn badge_label(n: u64) -> String {
    if n > 999 {
        "999+".into()
    } else {
        n.to_string()
    }
}

/// Pill width for a badge label (monospace digits), never narrower than `min` (unscaled px).
pub(crate) fn badge_width(label: &str, min: f32, s: f32) -> f32 {
    ((label.chars().count() as f32 * 7.0 + 8.0).max(min) * s).round()
}

pub(crate) fn clip_hits_to(hits: &mut Vec<(UiRect, UiHit)>, start: usize, viewport: UiRect) {
    let tail = hits.split_off(start.min(hits.len()));
    hits.extend(tail.into_iter().filter_map(|(r, hit)| {
        let x0 = r.x.max(viewport.x);
        let y0 = r.y.max(viewport.y);
        let x1 = (r.x + r.w).min(viewport.x + viewport.w);
        let y1 = (r.y + r.h).min(viewport.y + viewport.h);
        (x1 > x0 && y1 > y0).then(|| (UiRect::new(x0, y0, x1 - x0, y1 - y0), hit))
    }));
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_subtle_button(
    canvas: &mut Canvas,
    text: &mut TextEngine,
    rect: UiRect,
    label: &str,
    hovered: bool,
    bg: Color,
    hover_bg: Color,
    border: Color,
    fg: Color,
    font: Option<&str>,
    size: f32,
    scale: f32,
) {
    canvas.fill_rounded_rect(
        rect.x,
        rect.y,
        rect.w,
        rect.h,
        5.0 * scale,
        if hovered { hover_bg } else { bg },
    );
    canvas.stroke_rounded_rect(rect.x, rect.y, rect.w, rect.h, 5.0 * scale, 1.0, border);
    text.draw_text(
        canvas,
        label,
        rect.x as i32,
        rect.y as i32,
        rect.w as i32,
        rect.h as i32,
        TextStyle {
            font_family: font,
            size,
            color: fg,
            align: TextAlign::Center,
            ..TextStyle::default()
        },
    );
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_section_label(
    canvas: &mut Canvas,
    text: &mut TextEngine,
    label: &str,
    x: f32,
    y: f32,
    w: f32,
    color: Color,
    font: Option<&str>,
    s: f32,
) -> f32 {
    let h = 18.0 * s;
    text.draw_text(
        canvas,
        label,
        (x + 8.0 * s) as i32,
        y as i32,
        (w - 12.0 * s) as i32,
        h as i32,
        TextStyle {
            font_family: font,
            size: 10.0 * s,
            bold: true,
            color,
            ..TextStyle::default()
        },
    );
    y + h + 2.0 * s
}

/// Colour of an account: by its position in the account list, so two accounts of the same
/// kind are still told apart (the protocol used to decide, and was printed on every mail).
pub(crate) fn account_color(accounts: &[Account], account_id: &str, palette: &[Color; 5]) -> Color {
    let idx = accounts
        .iter()
        .position(|a| a.id == account_id)
        .unwrap_or(0);
    palette[idx % palette.len()]
}

/// Status bar text while nothing else is reported: the size of the current view.
fn idle_status_text(input: &MailRenderInput<'_>) -> String {
    match input.mode {
        AppMode::Mail => {
            // The list header already counts the mails.
            match input.messages.iter().filter(|(m, _)| m.unread).count() {
                0 if input.messages.is_empty() => String::new(),
                0 => "Alles gelesen".to_string(),
                n => format!("{n} ungelesen"),
            }
        }
        // Agenda and contact list carry their own counts.
        AppMode::Calendar | AppMode::Contacts => String::new(),
    }
}

/// Cog wheel for the settings button: ring with eight teeth.
fn draw_gear_icon(canvas: &mut Canvas, cx: f32, cy: f32, r: f32, col: Color) {
    use std::f32::consts::PI;
    canvas.fill_annular_sector(cx, cy, r * 0.3, r * 0.74, 0.0, 2.0 * PI, col);
    for i in 0..8 {
        let a = i as f32 * PI / 4.0 - PI / 14.0;
        canvas.fill_annular_sector(cx, cy, r * 0.6, r, a, PI / 7.0, col);
    }
}

/// Circular-arrows "refresh" mark for the sync button.
fn draw_sync_icon(canvas: &mut Canvas, cx: f32, cy: f32, r: f32, col: Color, s: f32) {
    use std::f32::consts::PI;
    let sw = 1.5 * s;
    canvas.draw_arc(cx, cy, r, -PI * 0.15, PI * 0.8, sw, col);
    canvas.draw_arc(cx, cy, r, PI * 0.85, PI * 0.8, sw, col);
    // Arrow heads at the end of both arcs.
    for end in [PI * 0.65, PI * 1.65] {
        let (ex, ey) = (cx + r * end.cos(), cy + r * end.sin());
        let tangent = end + PI * 0.5;
        for side in [-0.6f32, 0.6] {
            let a = tangent + PI + side;
            canvas.draw_line_aa(
                ex,
                ey,
                ex + 2.6 * s * a.cos(),
                ey + 2.6 * s * a.sin(),
                sw,
                col,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_proto_chip(
    canvas: &mut Canvas,
    text: &mut TextEngine,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    proto: ProtocolKind,
    c_info: Color,
    c_accent: Color,
    c_warn: Color,
    mono_font: Option<&str>,
    s: f32,
) {
    let fg = protocol_color(proto, c_info, c_accent, c_warn);
    canvas.fill_rounded_rect(x, y, w, h, 4.0 * s, fg.with_alpha(38));
    text.draw_text(
        canvas,
        proto.badge_label(),
        x as i32,
        y as i32,
        w as i32,
        h as i32,
        TextStyle {
            font_family: mono_font,
            monospace: true,
            size: 9.2 * s,
            bold: true,
            color: fg,
            align: TextAlign::Center,
        },
    );
}

fn protocol_color(proto: ProtocolKind, c_info: Color, c_accent: Color, c_warn: Color) -> Color {
    match proto {
        ProtocolKind::Imap => c_info,
        ProtocolKind::Exchange365 => c_accent,
        ProtocolKind::ExchangeOnPrem => c_warn,
    }
}

#[allow(clippy::too_many_arguments)]
fn measure_rich_block(
    text: &mut TextEngine,
    block: &RichBlock,
    body_max_w: i32,
    ui_font: Option<&str>,
    mono_font: Option<&str>,
    c_text: Color,
    c_text_sec: Color,
    s: f32,
) -> (f32, f32) {
    match block {
        RichBlock::Heading { level, text: t } => {
            let size = match level {
                1 => 16.0 * s,
                2 => 14.4 * s,
                _ => 13.0 * s,
            };
            let h = text.measure_wrapped_height(
                t,
                body_max_w,
                1.32,
                TextStyle {
                    font_family: ui_font,
                    size,
                    bold: true,
                    color: c_text,
                    ..TextStyle::default()
                },
            ) as f32;
            (h + 4.0 * s, 9.0 * s)
        }
        RichBlock::Paragraph { text: t, bold } => {
            let h = text.measure_wrapped_height(
                t,
                body_max_w,
                1.46,
                TextStyle {
                    font_family: ui_font,
                    size: 12.8 * s,
                    bold: *bold,
                    color: c_text,
                    ..TextStyle::default()
                },
            ) as f32;
            (h, 11.0 * s)
        }
        RichBlock::Quote { depth, text: t } => {
            let indent = ((*depth).saturating_sub(1) as f32) * 10.0 * s;
            let inner_w = (body_max_w as f32 - indent - 22.0 * s).max(80.0) as i32;
            let h = text.measure_wrapped_height(
                t,
                inner_w,
                1.42,
                TextStyle {
                    font_family: ui_font,
                    size: 12.1 * s,
                    color: c_text_sec,
                    ..TextStyle::default()
                },
            ) as f32;
            (h + 14.0 * s, 10.0 * s)
        }
        RichBlock::ListItem { text: t } => {
            let inner_w = (body_max_w as f32 - 18.0 * s).max(80.0) as i32;
            let h = text.measure_wrapped_height(
                t,
                inner_w,
                1.42,
                TextStyle {
                    font_family: ui_font,
                    size: 12.5 * s,
                    color: c_text,
                    ..TextStyle::default()
                },
            ) as f32;
            (h, 6.0 * s)
        }
        RichBlock::Code { text: t } => {
            let inner_w = (body_max_w - (20.0 * s) as i32).max(80);
            let h = text.measure_wrapped_height(
                t,
                inner_w,
                1.45,
                TextStyle {
                    font_family: mono_font,
                    monospace: true,
                    size: 11.4 * s,
                    color: c_text_sec,
                    ..TextStyle::default()
                },
            ) as f32;
            (h + 18.0 * s, 11.0 * s)
        }
        RichBlock::Link { .. } => (25.0 * s, 7.0 * s),
        RichBlock::TableRow { .. } => (28.0 * s, 4.0 * s),
        RichBlock::Divider => (12.0 * s, 8.0 * s),
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_rich_block(
    canvas: &mut Canvas,
    text: &mut TextEngine,
    block: &RichBlock,
    rx: f32,
    ry: f32,
    max_w: f32,
    block_h: f32,
    join_top: bool,
    join_bottom: bool,
    clip_top: f32,
    clip_bottom: f32,
    pointer: (f32, f32),
    ui_font: Option<&str>,
    mono_font: Option<&str>,
    c_surface: Color,
    c_crust: Color,
    c_border_soft: Color,
    c_accent: Color,
    c_info: Color,
    c_warn: Color,
    c_text: Color,
    c_text_sec: Color,
    s: f32,
) -> Option<(UiRect, String)> {
    let (mx, my) = pointer;
    match block {
        RichBlock::Heading { level, text: t } => {
            let avail_h = (clip_bottom - ry).max(0.0) as i32;
            if avail_h <= 4 {
                return None;
            }
            let (size, color) = match level {
                1 => (16.0 * s, c_text),
                2 => (14.4 * s, c_text),
                _ => (13.0 * s, c_accent),
            };
            text.draw_text_wrapped(
                canvas,
                t,
                rx as i32,
                ry as i32,
                max_w as i32,
                avail_h,
                1.32,
                TextStyle {
                    font_family: ui_font,
                    size,
                    bold: true,
                    color,
                    ..TextStyle::default()
                },
            );
            None
        }
        RichBlock::Paragraph { text: t, bold } => {
            let avail_h = (clip_bottom - ry).max(0.0) as i32;
            if avail_h <= 4 {
                return None;
            }
            text.draw_text_wrapped(
                canvas,
                t,
                rx as i32,
                ry as i32,
                max_w as i32,
                avail_h,
                1.46,
                TextStyle {
                    font_family: ui_font,
                    size: 12.8 * s,
                    bold: *bold,
                    color: c_text,
                    ..TextStyle::default()
                },
            );
            None
        }
        RichBlock::Quote { depth, text: t } => {
            let indent = ((*depth).saturating_sub(1) as f32) * 10.0 * s;
            let qx = rx + indent;
            let qw = (max_w - indent).max(80.0);
            let bar_col = match depth {
                1 => c_accent,
                2 => c_info,
                _ => c_warn,
            };
            let vis_y0 = ry.max(clip_top);
            let vis_y1 = (ry + block_h).min(clip_bottom);
            if vis_y1 > vis_y0 {
                let r_top = if join_top { 0.0 } else { 5.0 * s };
                let r_bot = if join_bottom { 0.0 } else { 5.0 * s };
                canvas.fill_rounded_rect_corners(
                    qx,
                    vis_y0,
                    qw,
                    vis_y1 - vis_y0,
                    r_top,
                    r_top,
                    r_bot,
                    r_bot,
                    c_surface.with_alpha(140),
                );
                canvas.fill_rounded_rect_corners(
                    qx,
                    vis_y0,
                    3.0 * s,
                    vis_y1 - vis_y0,
                    if join_top { 0.0 } else { 1.5 * s },
                    0.0,
                    0.0,
                    if join_bottom { 0.0 } else { 1.5 * s },
                    bar_col,
                );
            }
            let pad_top = if join_top { 4.0 * s } else { 7.0 * s };
            let avail_h = (clip_bottom - (ry + pad_top)).max(0.0) as i32;
            if avail_h > 4 {
                text.draw_text_wrapped(
                    canvas,
                    t,
                    (qx + 12.0 * s) as i32,
                    (ry + pad_top) as i32,
                    // Same width as measure_rich_block, or wrapping (and thus height) differs.
                    (max_w - indent - 22.0 * s).max(80.0) as i32,
                    avail_h,
                    1.42,
                    TextStyle {
                        font_family: ui_font,
                        size: 12.1 * s,
                        color: c_text_sec,
                        ..TextStyle::default()
                    },
                );
            }
            None
        }
        RichBlock::ListItem { text: t } => {
            let avail_h = (clip_bottom - ry).max(0.0) as i32;
            if avail_h <= 4 {
                return None;
            }
            let dot_sz = 4.5 * s;
            canvas.fill_rounded_rect(
                rx + 4.0 * s,
                ry + 6.5 * s,
                dot_sz,
                dot_sz,
                dot_sz * 0.5,
                c_accent,
            );
            text.draw_text_wrapped(
                canvas,
                t,
                (rx + 16.0 * s) as i32,
                ry as i32,
                (max_w - 18.0 * s).max(60.0) as i32,
                avail_h,
                1.42,
                TextStyle {
                    font_family: ui_font,
                    size: 12.5 * s,
                    color: c_text,
                    ..TextStyle::default()
                },
            );
            None
        }
        RichBlock::Code { text: t } => {
            let vis_y0 = ry.max(clip_top);
            let vis_y1 = (ry + block_h).min(clip_bottom);
            if vis_y1 > vis_y0 {
                canvas.fill_rounded_rect(rx, vis_y0, max_w, vis_y1 - vis_y0, 6.0 * s, c_crust);
                canvas.stroke_rounded_rect(
                    rx,
                    vis_y0,
                    max_w,
                    vis_y1 - vis_y0,
                    6.0 * s,
                    1.0,
                    c_border_soft,
                );
            }
            let avail_h = (clip_bottom - (ry + 9.0 * s)).max(0.0) as i32;
            if avail_h > 4 {
                text.draw_text_wrapped(
                    canvas,
                    t,
                    (rx + 10.0 * s) as i32,
                    (ry + 9.0 * s) as i32,
                    (max_w - 20.0 * s).max(60.0) as i32,
                    avail_h,
                    1.45,
                    TextStyle {
                        font_family: mono_font,
                        monospace: true,
                        size: 11.4 * s,
                        color: c_text_sec,
                        ..TextStyle::default()
                    },
                );
            }
            None
        }
        RichBlock::Link { label, url } => {
            if ry < clip_top || ry + block_h > clip_bottom {
                return None;
            }
            // Deceptive label ("www.bank.de" linking elsewhere): show the real target, in warn
            // colours.
            let mismatch = vexel_mail_core::link_label_mismatch(label, url);
            let display = match &mismatch {
                Some(real) => format!("⚠  {label}  →  {real}"),
                None => format!("↗  {label}"),
            };
            let link_col = if mismatch.is_some() { c_warn } else { c_info };
            let measured = text.measure_width(
                &display,
                TextStyle {
                    font_family: ui_font,
                    size: 11.8 * s,
                    ..TextStyle::default()
                },
            );
            let pill_w = (measured + 20.0 * s).min(max_w);
            let rect = UiRect::new(rx, ry, pill_w, block_h);
            let hovered = rect.contains(mx, my);
            canvas.fill_rounded_rect(
                rect.x,
                rect.y,
                rect.w,
                rect.h,
                5.0 * s,
                link_col.with_alpha(if hovered { 48 } else { 24 }),
            );
            canvas.stroke_rounded_rect(
                rect.x,
                rect.y,
                rect.w,
                rect.h,
                5.0 * s,
                1.0,
                link_col.with_alpha(if hovered { 150 } else { 65 }),
            );
            text.draw_text_ellipsized(
                canvas,
                &display,
                (rect.x + 9.0 * s) as i32,
                rect.y as i32,
                (rect.w - 18.0 * s) as i32,
                rect.h as i32,
                TextStyle {
                    font_family: ui_font,
                    size: 11.8 * s,
                    bold: hovered,
                    color: link_col,
                    ..TextStyle::default()
                },
            );
            Some((rect, url.clone()))
        }
        RichBlock::TableRow { cells } => {
            if ry < clip_top || ry + block_h > clip_bottom || cells.is_empty() {
                return None;
            }
            canvas.fill_rounded_rect(rx, ry, max_w, block_h, 5.0 * s, c_surface.with_alpha(150));
            canvas.stroke_rounded_rect(rx, ry, max_w, block_h, 5.0 * s, 1.0, c_border_soft);
            let cols = cells.len() as f32;
            let col_w = max_w / cols;
            for (idx, cell) in cells.iter().enumerate() {
                let cx = rx + (idx as f32) * col_w;
                if idx > 0 {
                    canvas.fill_rect(cx, ry + 5.0 * s, 1.0, block_h - 10.0 * s, c_border_soft);
                }
                text.draw_text_ellipsized(
                    canvas,
                    cell,
                    (cx + 8.0 * s) as i32,
                    ry as i32,
                    (col_w - 16.0 * s).max(20.0) as i32,
                    block_h as i32,
                    TextStyle {
                        font_family: ui_font,
                        size: 11.5 * s,
                        bold: idx == 0,
                        color: if idx == 0 { c_text } else { c_text_sec },
                        ..TextStyle::default()
                    },
                );
            }
            None
        }
        RichBlock::Divider => {
            let ly = ry + block_h * 0.5;
            if ly >= clip_top && ly <= clip_bottom {
                canvas.fill_rect(rx, ly, max_w, 1.0, c_border_soft);
            }
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contact(name: &str, email: &str) -> Contact {
        Contact {
            id: email.into(),
            account_id: String::new(),
            remote_id: String::new(),
            display_name: name.into(),
            email: email.into(),
            phone: String::new(),
            company: String::new(),
            job_title: String::new(),
            notes: String::new(),
            source: vexel_mail_core::model::ContactSource::Local,
        }
    }

    #[test]
    fn autocomplete_prefers_word_starts_and_skips_taken_addresses() {
        let contacts = vec![
            contact("Lukas Hartmann", "lukas@mailbox.org"),
            contact("Anna Weber", "a.weber@acme-corp.de"),
        ];
        let names = |raw: &str| -> Vec<String> {
            autocomplete_matches(&contacts, raw)
                .iter()
                .map(|c| c.display_name.clone())
                .collect()
        };
        assert_eq!(names("ann"), ["Anna Weber", "Lukas Hartmann"]);
        assert_eq!(names("lukas@mailbox.org, ann"), ["Anna Weber"]);
        assert!(names("a").is_empty());
        assert!(names("lukas@mailbox.org").is_empty());
    }

    #[test]
    fn compose_body_survives_empty_selection_then_backspace() {
        // Shift+End at the end of the line leaves anchor == cursor; Backspace then shortened
        // the line below the stale anchor and the next insert panicked in `drain`.
        let mut body = MultiLineBody::new();
        body.insert_str("abc");
        body.move_right(false, true);
        body.handle_key(vexel_ui::InputKey::BackSpace, None, false, false, false);
        body.insert_str("x");
        assert_eq!(body.text(), "abx");
        assert!(body.selected_text().is_none());

        // A stale anchor beyond the text is clamped instead of slicing out of bounds.
        body.anchor = Some((5, 99));
        assert!(body.selected_text().is_none());
        body.insert_str("y");
        assert_eq!(body.text(), "abxy");
    }
    use crate::theme::default_fallback_theme;
    use vexel_mail_core::{seed_demo_data_if_empty, MailStore};

    #[test]
    fn renders_three_pane_layout_and_populates_hit_targets() {
        let store = MailStore::open_in_memory().unwrap();
        seed_demo_data_if_empty(&store).unwrap();

        let theme = default_fallback_theme();
        let accounts = store.list_accounts().unwrap();
        let account_unread = store.account_unread_counts().unwrap();
        let folders = store.list_folders().unwrap();
        let counts = store.counts().unwrap();
        let selection = FolderSelection::UnifiedInbox;
        let messages = store
            .query_message_headers(&selection, ListFilter::All, "")
            .unwrap();
        let selected_msg = store.get_message(&messages[0].0.id).unwrap();
        let events = store.list_events("").unwrap();
        let contacts = store.list_contacts("").unwrap();

        let mut canvas = Canvas::new(1220, 740).unwrap();
        let mut text = TextEngine::new();
        let mut renderer = MailRenderer::new();
        let mut search = TextInput::new();
        let mut quick_reply = TextInput::new();
        let mut compose = ComposeState::new();
        let mut account_modal = AccountModalState::new();
        let move_modal = MoveFolderModalState::new();
        let mut folder_modal = FolderModalState::new();
        let mut event_modal = NewEventModalState::new();
        let mut contact_modal = NewContactModalState::new();
        let mut settings = SettingsState::default();
        let settings_view = SettingsView {
            accounts: &accounts,
            theme_id: None,
            compact: false,
            spell_lang: "de_DE",
            reminder_minutes: 15,
            notify_new_mail: true,
            sync_limit: 50,
        };

        let multi = HashSet::new();
        let mut input = MailRenderInput {
            mode: AppMode::Mail,
            theme: &theme,
            accounts: &accounts,
            account_unread: &account_unread,
            folders: &folders,
            counts: &counts,
            selection: &selection,
            can_load_older: true,
            filter: ListFilter::All,
            messages: &messages,
            selected_id: Some(&messages[0].0.id),
            selected_message: selected_msg.as_ref(),
            multi_selected: &multi,
            undo_label: None,
            outbox: &[],
            outbox_open: false,
            spell: None,
            spell_label: "ABC",
            compose_crypto: None,
            conversation: &[],
            events: &events,
            selected_event_id: events.first().map(|e| e.id.as_str()),
            cal_year: 2026,
            cal_month: 12,
            cal_scroll: 0.0,
            contacts: &contacts,
            contact_filter: ContactFilter::All,
            selected_contact_id: contacts.first().map(|c| c.id.as_str()),
            armed_delete: None,
            contacts_scroll: 0.0,
            compact: false,
            last_sync: None,
            syncing: false,
            status_msg: "",
            hovered_url: None,
            list_scroll: 0.0,
            reader_scroll: 0.0,
            focus: FocusTarget::None,
            pointer_pos: (-1.0, -1.0),
        };

        renderer.render(
            &mut canvas,
            &mut text,
            &input,
            &mut search,
            &mut quick_reply,
            &mut compose,
            &mut account_modal,
            &move_modal,
            &mut folder_modal,
            &mut event_modal,
            &mut contact_modal,
            &mut settings,
            &settings_view,
            1.0,
        );

        assert!(renderer.hits.iter().any(|(_, h)| *h == UiHit::ComposeBtn));
        assert!(renderer
            .hits
            .iter()
            .any(|(_, h)| *h == UiHit::QuickReplySend));
        assert!(renderer
            .hits
            .iter()
            .any(|(_, h)| matches!(h, UiHit::SelectMessage(_))));
        assert!(renderer.hits.iter().any(|(_, h)| *h == UiHit::MoveBtn));

        // Multi-selection shows the bulk actions, a pending move the undo toast.
        let multi2: HashSet<String> = messages.iter().take(2).map(|(m, _)| m.id.clone()).collect();
        input.multi_selected = &multi2;
        input.undo_label = Some("Nachricht archiviert");
        renderer.render(
            &mut canvas,
            &mut text,
            &input,
            &mut search,
            &mut quick_reply,
            &mut compose,
            &mut account_modal,
            &move_modal,
            &mut folder_modal,
            &mut event_modal,
            &mut contact_modal,
            &mut settings,
            &settings_view,
            1.0,
        );
        assert!(renderer
            .hits
            .iter()
            .any(|(_, h)| *h == UiHit::ClearSelection));
        assert!(renderer.hits.iter().any(|(_, h)| *h == UiHit::Undo));
        assert!(!renderer
            .hits
            .iter()
            .any(|(_, h)| *h == UiHit::QuickReplySend));
        input.multi_selected = &multi;
        input.undo_label = None;

        // Verify Calendar mode renders cleanly
        input.mode = AppMode::Calendar;
        renderer.render(
            &mut canvas,
            &mut text,
            &input,
            &mut search,
            &mut quick_reply,
            &mut compose,
            &mut account_modal,
            &move_modal,
            &mut folder_modal,
            &mut event_modal,
            &mut contact_modal,
            &mut settings,
            &settings_view,
            1.0,
        );
        assert!(renderer.hits.iter().any(|(_, h)| *h == UiHit::NewEventBtn));
        assert!(renderer
            .hits
            .iter()
            .any(|(_, h)| matches!(h, UiHit::SelectEvent(_))));

        // Verify Contacts mode renders cleanly
        input.mode = AppMode::Contacts;
        renderer.render(
            &mut canvas,
            &mut text,
            &input,
            &mut search,
            &mut quick_reply,
            &mut compose,
            &mut account_modal,
            &move_modal,
            &mut folder_modal,
            &mut event_modal,
            &mut contact_modal,
            &mut settings,
            &settings_view,
            1.0,
        );
        assert!(renderer
            .hits
            .iter()
            .any(|(_, h)| *h == UiHit::NewContactBtn));
        assert!(renderer
            .hits
            .iter()
            .any(|(_, h)| matches!(h, UiHit::ComposeToContact(_))));

        // The settings window draws every page on top and offers its controls.
        settings.open_at(SettingsPage::General, None);
        for page in [
            SettingsPage::General,
            SettingsPage::Accounts,
            SettingsPage::Shortcuts,
        ] {
            settings.select_page(page);
            renderer.render(
                &mut canvas,
                &mut text,
                &input,
                &mut search,
                &mut quick_reply,
                &mut compose,
                &mut account_modal,
                &move_modal,
                &mut folder_modal,
                &mut event_modal,
                &mut contact_modal,
                &mut settings,
                &settings_view,
                1.0,
            );
            assert!(renderer
                .hits
                .iter()
                .any(|(_, h)| *h == UiHit::SettingsClose));
        }
        // General page, top and scrolled to the end (it is taller than the window).
        settings.select_page(SettingsPage::General);
        let mut general_hits = Vec::new();
        for _ in 0..2 {
            renderer.render(
                &mut canvas,
                &mut text,
                &input,
                &mut search,
                &mut quick_reply,
                &mut compose,
                &mut account_modal,
                &move_modal,
                &mut folder_modal,
                &mut event_modal,
                &mut contact_modal,
                &mut settings,
                &settings_view,
                1.0,
            );
            general_hits.extend(renderer.hits.iter().map(|(_, h)| h.clone()));
            settings.scroll_by(10_000.0);
        }
        for change in [
            SettingsChange::Theme(Some("latte".into())),
            SettingsChange::Compact(true),
            SettingsChange::SpellLang("off".into()),
            SettingsChange::ReminderMinutes(30),
            SettingsChange::SyncLimit(500),
        ] {
            assert!(
                general_hits.contains(&UiHit::SettingsSet(change.clone())),
                "{change:?} not offered"
            );
        }
    }

    #[test]
    fn multiline_body_supports_word_jump_selection_and_bold_toggle() {
        let mut body = MultiLineBody::new();
        body.insert_str("Hallo Welt\nZweite Zeile");
        assert_eq!(body.row, 1);

        // Ctrl+Shift+Left selects "Zeile"
        body.move_left(true, true);
        assert_eq!(body.selected_text().as_deref(), Some("Zeile"));

        // Bold wrap -> "**Zeile**"
        body.apply_format(ComposeFormat::Bold);
        assert_eq!(body.text(), "Hallo Welt\nZweite **Zeile**");

        // Bold toggle again -> unwraps back to "Zeile"
        body.apply_format(ComposeFormat::Bold);
        assert_eq!(body.text(), "Hallo Welt\nZweite Zeile");

        // Select all & replace
        body.select_all();
        body.insert_str("Neu");
        assert_eq!(body.text(), "Neu");
    }
}
