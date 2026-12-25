mod chrome;
mod compose;
mod list;
mod quote_fold;
mod reader;
mod sidebar;
#[cfg(test)]
mod tests;

pub(crate) use compose::recipient_parts;
#[cfg(test)]
pub use compose::MultiLineBody;
pub use compose::{autocomplete_matches, ComposeState};
use reader::ReaderLayoutCache;
#[cfg(test)]
pub use reader::ReaderPos;
pub use reader::{ReaderFindState, ReaderSelection};

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use vexel_mail_core::discover::Discovery;
use vexel_mail_core::{
    Account, AccountConfig, AutoReplyStatus, CalendarEvent, Contact, EventResponseStatus, Folder,
    FolderSelection, ListFilter, MailboxCounts, Message, OutboxItem,
};
use vexel_protocol::Theme;
use vexel_ui::{
    ui_layout_scale, Canvas, Color, TextAlign, TextEngine, TextInput, TextStyle, UiRect,
};

use crate::settings::{
    render_settings, CryptoChoice, SettingsChange, SettingsPage, SettingsState, SettingsView,
};
use crate::views::{
    render_auto_reply_modal, render_calendar_view, render_contacts_view, render_context_menu,
    render_folder_modal, render_move_folder_modal, render_new_contact_modal,
    render_new_event_modal, render_outbox_modal, render_source_modal, AppMode, AutoReplyModalState,
    CalendarViewMode, ContactFilter, ContextMenuState, FolderModalState, MoveFolderModalState,
    NewContactModalState, NewEventModalState, SourceModalState, ViewPalette,
};
use crate::wizard::{render_account_wizard, WizardStep};

pub(super) struct RenderCtx<'a> {
    pub theme: &'a Theme,
    pub w: f32,
    pub h: f32,
    pub s: f32,
    pub toolbar_h: f32,
    pub status_h: f32,
    pub body_y: f32,
    pub body_h: f32,
    pub sidebar_w: f32,
    pub list_w: f32,
    pub reader_x: f32,
    pub reader_w: f32,
    pub mx: f32,
    pub my: f32,
    pub c_bg: Color,
    pub c_surface: Color,
    pub c_titlebar: Color,
    pub c_crust: Color,
    pub c_border: Color,
    pub c_border_soft: Color,
    pub c_hover: Color,
    pub c_accent: Color,
    pub c_accent_soft: Color,
    pub c_accent_border: Color,
    pub c_accent_text: Color,
    pub c_text: Color,
    pub c_text_sec: Color,
    pub c_text_muted: Color,
    pub c_ok: Color,
    pub c_warn: Color,
    pub c_err: Color,
    pub c_info: Color,
    pub acc_palette: [Color; 5],
    pub ui_font: Option<&'a str>,
    pub mono_font: Option<&'a str>,
}

/// Pixel widths of the mail sidebar and message list for a window `w` pixels wide, from the
/// saved widths (logical px, `None` = default). The minimums win over the maximums, so a
/// window too narrow for both never yields an inverted range.
///
/// In a narrow window the reader keeps room for its text and buttons: the list gives way
/// first, then the sidebar, each down to its minimum. (At 760 px the two used to leave the
/// reader a third of the window.)
pub(crate) fn pane_widths(w: f32, s: f32, sidebar: Option<f32>, list: Option<f32>) -> (f32, f32) {
    const SIDEBAR_MIN: f32 = 150.0;
    const LIST_MIN: f32 = 220.0;
    const READER_MIN: f32 = 330.0;
    let mut sidebar_w = (sidebar.unwrap_or(212.0) * s)
        .min(w * 0.34)
        .max(SIDEBAR_MIN * s)
        .round();
    let mut list_w = (list.unwrap_or(324.0) * s)
        .min((w - sidebar_w) * 0.52)
        .max(LIST_MIN * s)
        .round();
    let mut short = READER_MIN * s - (w - sidebar_w - list_w);
    if short > 0.0 {
        let give = short.min(list_w - LIST_MIN * s).max(0.0).round();
        list_w -= give;
        short -= give;
    }
    if short > 0.0 {
        sidebar_w -= short.min(sidebar_w - SIDEBAR_MIN * s).max(0.0).round();
    }
    (sidebar_w, list_w)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusTarget {
    None,
    Search,
    ReaderFind,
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
    ComposeSchedule,
    ComposeBody,
    AccountName,
    AccountEmail,
    AccountImapHost,
    AccountSmtpHost,
    AccountPassword,
    AccountM365ClientId,
    AccountM365TenantId,
    /// "Konto hinzufügen", last step: the account's name.
    AccountLabel,
    AccountManageName,
    AccountManageSender,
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
    EventEndDate,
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

impl FocusTarget {
    /// A field of Einstellungen › Konten.
    pub fn is_account_form(self) -> bool {
        matches!(
            self,
            Self::AccountManageName
                | Self::AccountManageSender
                | Self::AccountManageSignature
                | Self::AccountManageReplyTo
                | Self::AccountManageCrypto
                | Self::AccountManageSigHtml
                | Self::AccountManageCalDav
                | Self::AccountManageCardDav
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountModalTab {
    Imap,
    Exchange365,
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
    /// Settings › Konten: add an account, pick a colour / crypto method, choose or drop the
    /// HTML signature file, remove the account (asks first).
    SettingsAddAccount,
    SettingsAccountColor(usize),
    SettingsCrypto(CryptoChoice),
    SettingsPickSigHtml,
    SettingsClearSigHtml,
    SettingsRemoveAccount,
    SettingsRemoveConfirm,
    SettingsRemoveCancel,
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
    /// The × in the search field.
    SearchClear,
    /// The × of a dialog's text field: clears the field behind that focus target.
    ClearField(FocusTarget),
    SelectFolder(FolderSelection),
    SetFilter(ListFilter),
    ToggleThreads,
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
    ComposeToggleSchedule,
    ComposeScheduleField,
    /// "Bearbeiten" on a mail in a Drafts folder.
    EditDraft,
    AccountClose,
    /// "Konto hinzufügen": next/previous step, show the servers or app registration, IMAP
    /// instead of Microsoft 365 (and back), the name and colour at the end.
    AccountWizardNext,
    AccountWizardBack,
    AccountToggleAdvanced,
    AccountSwitchKind,
    AccountFieldLabel,
    AccountColor(usize),
    AccountFinish,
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
    AccountManageFieldSender,
    AccountManageFieldSignature,
    AccountManageFieldReplyTo,
    AccountManageFieldCrypto,
    /// Pick an image and put it into the text (`![name](path)`, embedded when sent).
    ComposeInsertImage,
    AccountManageFieldSigHtml,
    AccountManageFieldCalDav,
    AccountManageFieldCardDav,
    AccountManageSave,
    AccountSave,
    AccountCancel,
    CalendarPrevMonth,
    CalendarNextMonth,
    CalendarSetView(CalendarViewMode),
    ToggleCalendarAccount(String),
    /// A day in the mini month grid: scroll the agenda there.
    CalendarDay(chrono::NaiveDate),
    SelectEvent(String),
    EditEvent(String),
    DeleteEvent(String),
    RespondEvent(String, EventResponseStatus),
    NewEventClose,
    NewEventCycleAccount,
    EventCycleRecurrence,
    NewEventSave,
    EventFieldTitle,
    EventFieldDate,
    EventFieldStart,
    EventFieldEnd,
    EventFieldEndDate,
    EventToggleAllDay,
    EventFieldLocation,
    EventFieldAttendees,
    EventFieldNotes,
    SetContactFilter(ContactFilter),
    SelectContact(String),
    ComposeToContact(String),
    EditContact(String),
    DeleteContact(String),
    ImportVCard,
    ExportVCard,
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
    OutboxSendItem(String),
    OutboxEdit(String),
    OutboxDelete(String),
    ReaderFindBox,
    ReaderFindPrev,
    ReaderFindNext,
    ReaderFindClose,
    LoadRemoteImages,
    /// Reader: show / fold the earlier mails quoted at the end of the open one.
    ToggleQuotedText,
    TrustImageSender,
    Unsubscribe,
    ViewSource,
    SourceCopy,
    SourceClose,
    ContextMenuClose,
}

#[derive(Debug, Clone)]
pub struct M365AuthUiPrompt {
    pub url: String,
    pub code: Option<String>,
}

pub struct AccountModalState {
    pub open: bool,
    pub step: WizardStep,
    /// Account type being added (from the address; can be switched).
    pub tab: AccountModalTab,
    /// What the address told us (provider, servers).
    pub discovery: Option<Discovery>,
    /// Looking the address up.
    pub detecting: bool,
    /// Server fields (IMAP) or app registration (Microsoft 365) shown.
    pub advanced: bool,
    /// Connecting / waiting for the Microsoft login.
    pub busy: bool,
    /// VEXEL Mail has a Microsoft app registration of its own (config or build).
    pub has_default_client_id: bool,
    /// The account just added (last step).
    pub added: Option<AccountConfig>,
    pub label: TextInput,
    pub color: Option<usize>,
    pub name: TextInput,
    pub email: TextInput,
    pub imap_host: TextInput,
    pub smtp_host: TextInput,
    pub password: TextInput,
    pub m365_client_id: TextInput,
    pub m365_tenant_id: TextInput,
    pub m365_prompt: Option<M365AuthUiPrompt>,
    /// Out-of-office dialog of the Microsoft 365 account edited in the settings.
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
        Self {
            open: false,
            step: WizardStep::Address,
            tab: AccountModalTab::Imap,
            discovery: None,
            detecting: false,
            advanced: false,
            busy: false,
            has_default_client_id: false,
            added: None,
            label: TextInput::new(),
            color: None,
            name,
            email,
            imap_host,
            smtp_host,
            password,
            m365_client_id,
            m365_tenant_id,
            m365_prompt: None,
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
        self.m365_client_id.clear();
        self.m365_tenant_id.clear();
        self.label.clear();
        self.color = None;
        self.step = WizardStep::Address;
        self.tab = AccountModalTab::Imap;
        self.discovery = None;
        self.detecting = false;
        self.advanced = false;
        self.busy = false;
        self.added = None;
        self.m365_prompt = None;
        self.error_msg = None;
        self.open = true;
    }

    /// Connecting or signing in failed: the open wizard says why and can be used again.
    pub fn adding_failed(&mut self, err: &str) {
        if !self.open {
            return;
        }
        self.m365_prompt = None;
        self.busy = false;
        self.error_msg = Some(crate::wizard::explain_error(err, self));
        if crate::app::points_at_server_addresses(err) {
            self.advanced = true;
        }
    }
}

pub struct MailRenderInput<'a> {
    pub mode: AppMode,
    pub theme: &'a Theme,
    pub accounts: &'a [Account],
    /// Account colours chosen in the settings (palette slot by account id).
    pub account_colors: &'a HashMap<String, usize>,
    pub account_unread: &'a HashMap<String, usize>,
    pub folders: &'a [Folder],
    pub counts: &'a MailboxCounts,
    pub selection: &'a FolderSelection,
    /// Offer "Ältere Nachrichten laden" below the list.
    pub can_load_older: bool,
    pub filter: ListFilter,
    pub group_threads: bool,
    pub thread_counts: &'a HashMap<String, usize>,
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
    pub cal_view_mode: CalendarViewMode,
    pub cal_anchor_day: chrono::NaiveDate,
    pub hidden_calendar_accounts: &'a HashSet<String>,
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
    pub reader_selection: Option<ReaderSelection>,
    /// The open mail's quoted tail is shown in full (it is folded behind a toggle otherwise).
    pub quotes_expanded: bool,
    pub remote_images_allowed: bool,
    pub remote_images: &'a crate::images::RemoteImageCache,
    pub remote_images_rev: u64,
    pub sidebar_width: Option<f32>,
    pub list_width: Option<f32>,
    pub context_menu: &'a ContextMenuState,
    pub focus: FocusTarget,
    pub pointer_pos: (f32, f32),
}

pub struct MailRenderer {
    hits: Vec<(UiRect, UiHit)>,
    sidebar_viewport: UiRect,
    sidebar_scroll: f32,
    sidebar_max_scroll: f32,
    pub list_viewport: UiRect,
    pub reader_viewport: UiRect,
    pub sidebar_splitter: UiRect,
    pub list_splitter: UiRect,
    pub list_max_scroll: f32,
    pub reader_max_scroll: f32,
    /// `reader_max_scroll` with the quoted tail of the open mail unfolded.
    pub reader_max_scroll_unfolded: f32,
    /// First block of the quoted tail while it is folded away (see `reader::QuoteFold`).
    pub(super) reader_hidden_from: Option<usize>,
    pub(super) reader_content_rect: UiRect,
    pub(super) reader_text_x: f32,
    pub(super) reader_last_scroll: f32,
    reader_cache: Option<ReaderLayoutCache>,
    compose_body_rect: UiRect,
    /// First visible *visual* (wrapped) row of the compose body.
    compose_first_line: usize,
    /// Rows that fit into the compose body.
    compose_vis_lines: usize,
    /// Caret, text and size of the body when it was last drawn: the view follows the caret
    /// when one of them changes, and otherwise stays where the mouse wheel put it.
    compose_followed: Option<(usize, usize, (u64, u64), usize)>,
    /// What the wheel has turned of the next row (touchpads send less than a row at a time).
    compose_scroll_rest: f32,
    compose_line_h: f32,
    compose_pad: f32,
    /// Soft-wrapped visual rows of the compose body: `(logical row, byte start, byte end)`.
    compose_vrows: Vec<(usize, usize, usize)>,
    /// What `compose_vrows` was computed for: hash of the text, hash of width, scale and font.
    compose_wrap_key: Option<(u64, u64)>,
    /// Wrapped rows per line text (for the layout in `compose_wrap_key`), so a keystroke
    /// re-wraps the line it changed instead of the whole body.
    compose_line_wraps: HashMap<String, Rc<[(usize, usize)]>>,
    /// Byte offsets for unchanged shaping windows within a long line.
    compose_wrap_probes: HashMap<String, usize>,
}

impl MailRenderer {
    /// Lays the open mail out anew: its cached layout contains texts in the old language.
    pub fn forget_layouts(&mut self) {
        self.reader_cache = None;
    }

    pub fn new() -> Self {
        Self {
            hits: Vec::with_capacity(96),
            sidebar_viewport: UiRect::default(),
            sidebar_scroll: 0.0,
            sidebar_max_scroll: 0.0,
            list_viewport: UiRect::default(),
            reader_viewport: UiRect::default(),
            sidebar_splitter: UiRect::default(),
            list_splitter: UiRect::default(),
            list_max_scroll: 0.0,
            reader_max_scroll: 0.0,
            reader_max_scroll_unfolded: 0.0,
            reader_hidden_from: None,
            reader_content_rect: UiRect::default(),
            reader_text_x: 0.0,
            reader_last_scroll: 0.0,
            reader_cache: None,
            compose_body_rect: UiRect::default(),
            compose_first_line: 0,
            compose_vis_lines: 1,
            compose_followed: None,
            compose_scroll_rest: 0.0,
            compose_line_h: 18.0,
            compose_pad: 10.0,
            compose_vrows: Vec::new(),
            compose_wrap_key: None,
            compose_line_wraps: HashMap::new(),
            compose_wrap_probes: HashMap::new(),
        }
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
        reader_find: &mut ReaderFindState,
        compose: &mut ComposeState,
        account_modal: &mut AccountModalState,
        move_modal: &MoveFolderModalState,
        folder_modal: &mut FolderModalState,
        event_modal: &mut NewEventModalState,
        contact_modal: &mut NewContactModalState,
        source_modal: &mut SourceModalState,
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

        let (sidebar_w, list_w) = pane_widths(w, s, input.sidebar_width, input.list_width);
        let reader_x = sidebar_w + list_w;
        let reader_w = (w - reader_x).max(1.0);
        if input.mode == AppMode::Mail {
            self.sidebar_splitter = UiRect::new(sidebar_w - 3.0 * s, body_y, 6.0 * s, body_h);
            self.list_splitter = UiRect::new(reader_x - 3.0 * s, body_y, 6.0 * s, body_h);
        } else {
            self.sidebar_splitter = UiRect::default();
            self.list_splitter = UiRect::default();
            self.sidebar_viewport = UiRect::default();
        }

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

        let ctx = RenderCtx {
            theme,
            w,
            h,
            s,
            toolbar_h,
            status_h,
            body_y,
            body_h,
            sidebar_w,
            list_w,
            reader_x,
            reader_w,
            mx,
            my,
            c_bg,
            c_surface,
            c_titlebar,
            c_crust,
            c_border,
            c_border_soft,
            c_hover,
            c_accent,
            c_accent_soft,
            c_accent_border,
            c_accent_text,
            c_text,
            c_text_sec,
            c_text_muted,
            c_ok,
            c_warn,
            c_err,
            c_info,
            acc_palette,
            ui_font,
            mono_font,
        };

        if input.mode == AppMode::Calendar {
            let (lv, ms) = render_calendar_view(
                canvas,
                text,
                &pal,
                input.accounts,
                input.account_colors,
                input.hidden_calendar_accounts,
                input.events,
                input.selected_event_id,
                input.armed_delete,
                input.cal_view_mode,
                input.cal_anchor_day,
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
            self.render_sidebar(canvas, text, input, &ctx);
            self.render_mail_list(canvas, text, input, search_input, &ctx);
            self.render_reader_pane(canvas, text, input, quick_reply_input, reader_find, &ctx);
            // Highlight resizable splitters softly on hover
            if self.sidebar_splitter.contains(mx, my) {
                canvas.fill_rect(
                    sidebar_w - 1.5,
                    body_y,
                    3.0,
                    body_h,
                    c_accent.with_alpha(130),
                );
            }
            if self.list_splitter.contains(mx, my) {
                canvas.fill_rect(
                    reader_x - 1.5,
                    body_y,
                    3.0,
                    body_h,
                    c_accent.with_alpha(130),
                );
            }
        }

        // Toolbar after the columns, so content scrolled under it is covered.
        self.render_toolbar(canvas, text, input, search_input, &ctx);
        self.render_statusbar_and_toasts(canvas, text, input, &ctx);
        self.render_compose_modal(canvas, text, input, compose, &ctx);

        // ===================================================================
        // 7. ADD ACCOUNT WIZARD
        // ===================================================================
        if account_modal.open {
            render_account_wizard(
                canvas,
                text,
                &pal,
                account_modal,
                input.focus,
                input.accounts,
                (mx, my),
                w,
                h,
                s,
                &mut self.hits,
            );
        }

        // ===================================================================
        // 8. MOVE-TO-FOLDER, NEW EVENT & NEW CONTACT MODALS
        // ===================================================================
        if move_modal.open
            || folder_modal.open
            || input.outbox_open
            || event_modal.open
            || contact_modal.open
            || source_modal.open
        {
            self.hits
                .push((UiRect::new(0.0, 0.0, w, h), UiHit::ModalBackdrop));
        }
        if source_modal.open {
            render_source_modal(
                canvas,
                text,
                &pal,
                source_modal,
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
        // Opened from Einstellungen › Konten: on top of the settings window.
        if account_modal.auto_reply.open {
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
        if input.context_menu.open {
            render_context_menu(
                canvas,
                text,
                &pal,
                input.context_menu,
                input.pointer_pos,
                w,
                h,
                s,
                &mut self.hits,
            );
        }
    }
}

/// The text engine keeps shaped and rasterised labels only up to this many bytes
/// (`MAX_CACHED_TEXT_BYTES` in vexel-ui). Longer text is shaped from scratch on every call,
/// which costs milliseconds: a list of mails with 255-character previews took ~75 ms per frame.
pub(crate) const LABEL_CACHE_BYTES: usize = 180;

/// `label`, or its start followed by "…" when it is too long for the text engine's cache.
/// For one-line labels only: their box cuts them off long before this many bytes.
pub(crate) fn clip_label(label: &str) -> std::borrow::Cow<'_, str> {
    if label.len() <= LABEL_CACHE_BYTES {
        return std::borrow::Cow::Borrowed(label);
    }
    let mut cut = LABEL_CACHE_BYTES - '…'.len_utf8();
    while !label.is_char_boundary(cut) {
        cut -= 1;
    }
    std::borrow::Cow::Owned(format!("{}…", label[..cut].trim_end()))
}

/// Pieces of `line` of at most [`LABEL_CACHE_BYTES`] bytes each, cut after a space where
/// there is one (the widths of such pieces add up exactly), else at a char boundary.
pub(crate) fn label_chunks(rest: &str) -> impl Iterator<Item = &str> {
    text_chunks(rest, LABEL_CACHE_BYTES)
}

/// Wrapped text is cached up to this many bytes (`MAX_CACHED_WRAPPED_BYTES` in vexel-ui).
const WRAPPED_CACHE_BYTES: usize = 1024;

fn text_chunks(mut rest: &str, limit: usize) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let mut cut = rest.len().min(limit);
        if cut < rest.len() {
            while !rest.is_char_boundary(cut) {
                cut -= 1;
            }
            if let Some(space) = rest[..cut].rfind(' ') {
                cut = space + 1;
            }
        }
        let (head, tail) = rest.split_at(cut);
        rest = tail;
        Some(head)
    })
}

/// Text drawing that always goes through the text engine's label cache.
pub(crate) trait CachedText {
    /// `draw_text_ellipsized` for labels of any length (see [`clip_label`]).
    #[allow(clippy::too_many_arguments)]
    fn draw_ellipsized(
        &mut self,
        canvas: &mut Canvas,
        label: &str,
        x: i32,
        y: i32,
        max_w: i32,
        max_h: i32,
        style: TextStyle<'_>,
    );

    /// Width of one line of any length, measured in cacheable pieces.
    fn measure_line(&mut self, line: &str, style: TextStyle<'_>) -> f32;

    /// Draws one left-aligned line of any length in cacheable pieces, clipped to `max_w`.
    #[allow(clippy::too_many_arguments)]
    fn draw_line(
        &mut self,
        canvas: &mut Canvas,
        line: &str,
        x: i32,
        y: i32,
        max_w: i32,
        max_h: i32,
        style: TextStyle<'_>,
    );

    /// `draw_text_wrapped` for text of any length: beyond the engine's cache limit it is
    /// drawn paragraph by paragraph (a long event description was shaped on every frame).
    /// Returns the height used, at most `max_h`.
    #[allow(clippy::too_many_arguments)]
    fn draw_wrapped(
        &mut self,
        canvas: &mut Canvas,
        text: &str,
        x: i32,
        y: i32,
        max_w: i32,
        max_h: i32,
        line_spacing: f32,
        style: TextStyle<'_>,
    ) -> i32;
}

impl CachedText for TextEngine {
    fn draw_ellipsized(
        &mut self,
        canvas: &mut Canvas,
        label: &str,
        x: i32,
        y: i32,
        max_w: i32,
        max_h: i32,
        style: TextStyle<'_>,
    ) {
        self.draw_text_ellipsized(canvas, &clip_label(label), x, y, max_w, max_h, style);
    }

    fn measure_line(&mut self, line: &str, style: TextStyle<'_>) -> f32 {
        if line.len() <= LABEL_CACHE_BYTES {
            return self.measure_width(line, style);
        }
        label_chunks(line)
            .map(|piece| self.measure_width(piece, style))
            .sum()
    }

    fn draw_line(
        &mut self,
        canvas: &mut Canvas,
        line: &str,
        x: i32,
        y: i32,
        max_w: i32,
        max_h: i32,
        style: TextStyle<'_>,
    ) {
        let style = TextStyle {
            align: TextAlign::Left,
            ..style
        };
        if line.len() <= LABEL_CACHE_BYTES {
            self.draw_text(canvas, line, x, y, max_w, max_h, style);
            return;
        }
        let right = x + max_w;
        let mut px = x as f32;
        for piece in label_chunks(line) {
            let at = px.round() as i32;
            if at >= right {
                break;
            }
            self.draw_text(canvas, piece, at, y, right - at, max_h, style);
            px += self.measure_width(piece, style);
        }
    }

    fn draw_wrapped(
        &mut self,
        canvas: &mut Canvas,
        text: &str,
        x: i32,
        y: i32,
        max_w: i32,
        max_h: i32,
        line_spacing: f32,
        style: TextStyle<'_>,
    ) -> i32 {
        if text.len() <= WRAPPED_CACHE_BYTES {
            return self.draw_text_wrapped(canvas, text, x, y, max_w, max_h, line_spacing, style);
        }
        let line_h = (style.size.max(8.0) * line_spacing.max(1.1)).ceil() as i32;
        let mut used = 0;
        for para in text.split('\n') {
            if used >= max_h {
                break;
            }
            if para.trim().is_empty() {
                used += line_h;
                continue;
            }
            // A paragraph beyond the limit is rare; it gets a line break at a space.
            for piece in text_chunks(para, WRAPPED_CACHE_BYTES) {
                if used >= max_h {
                    break;
                }
                used += self.draw_text_wrapped(
                    canvas,
                    piece,
                    x,
                    y + used,
                    max_w,
                    max_h - used,
                    line_spacing,
                    style,
                );
            }
        }
        used.min(max_h)
    }
}

/// Splits `line` into byte ranges that each fit `max_w`, breaking after the last space where
/// possible (else mid-word). An empty line yields one empty range.
///
/// Shaping costs time in proportion to the text handed over, so a row is found in a window
/// of about two rows of text instead of the whole rest of the line (which made a paragraph
/// of n characters cost n² and froze the reader on mails without line breaks), and a line
/// that fits is only measured, which the text engine remembers across re-layouts.
pub(crate) fn wrap_line_segments(
    text: &mut TextEngine,
    line: &str,
    max_w: f32,
    style: TextStyle<'_>,
) -> Vec<(usize, usize)> {
    wrap_line_with_probes(text, line, max_w, style, None)
}

/// Latin prose is shaped word by word. Reuse those widths across the many
/// small blocks of one message. A word wider than the row still needs the
/// regular glyph-level break.
fn prose_row_end(
    text: &mut TextEngine,
    rest: &str,
    max_w: f32,
    style: TextStyle<'_>,
) -> Option<usize> {
    // TextEngine keys widths by tenths of a pixel. Allow one such step
    // over the entire row, plus a little room for rounding the sum.
    let margin = 0.25 + 0.1 * max_w / (style.size.max(8.0) - 0.1);
    let mut x = 0.0;
    let mut end = 0;
    let space = text.measure_width(" ", style);
    for token in rest.split_inclusive(' ') {
        let word = token.strip_suffix(' ').unwrap_or(token);
        x += text.measure_width(word, style);
        let fits = if (max_w - x).abs() <= margin {
            // Close call: shape through the trailing space too, so the last
            // glyph is tested as part of the row. The space itself may hang.
            let word_end = end + word.len();
            text.byte_offset_for_x(&rest[..end + token.len()], max_w, style) >= word_end
        } else {
            x <= max_w
        };
        if !fits {
            return (end > 0).then_some(end);
        }
        x += space;
        end += token.len();
    }
    Some(end)
}

/// Reuse repeated windows of a paragraph. Compose keeps the bounded cache
/// over successive keystrokes while the width, font and scale stay the same.
fn wrap_line_with_probes(
    text: &mut TextEngine,
    line: &str,
    max_w: f32,
    style: TextStyle<'_>,
    mut probes: Option<&mut HashMap<String, usize>>,
) -> Vec<(usize, usize)> {
    if line.is_empty() {
        return vec![(0, 0)];
    }
    // Bytes a row holds at an average glyph width of half the font size; twice that is the
    // window (doubled again if it all fits after all).
    let row_bytes = ((max_w / (style.size.max(8.0) * 0.5)) as usize).clamp(24, 2048);
    let window = row_bytes * 2;
    // Compose reuses its own exact windows. In the reader, only split
    // plain Latin words at single spaces. Keep whole-row shaping for bidi
    // text, combining marks, unusual spacing and long unbroken runs.
    let reuse_words = probes.is_none()
        && line.len() > LABEL_CACHE_BYTES
        && line.split_terminator(' ').all(|word| {
            !word.is_empty()
                && word.len() <= row_bytes.min(LABEL_CACHE_BYTES)
                && word
                    .chars()
                    .all(|c| matches!(c, '!'..='~' | '\u{00c0}'..='\u{024f}'))
        });
    let mut out = Vec::new();
    let mut start = 0;
    while start < line.len() {
        let rest = &line[start..];
        if rest.len() <= row_bytes.min(LABEL_CACHE_BYTES)
            && text.measure_width(rest, style) <= max_w
        {
            out.push((start, line.len()));
            break;
        }
        // Even a single glyph may overrun a narrow cell. After its forced
        // break, the next row can start on the space preceding another word.
        if reuse_words && !rest.starts_with(' ') {
            if let Some(cut) = prose_row_end(text, rest, max_w, style) {
                out.push((start, start + cut));
                start += cut;
                continue;
            }
        }
        let mut probe_len = window;
        let fit = loop {
            let mut end = probe_len.min(rest.len());
            while !rest.is_char_boundary(end) {
                end -= 1;
            }
            let probe = &rest[..end];
            let cache = probes
                .as_deref_mut()
                .filter(|_| line.len() >= 512 && probe.len() <= 1024);
            let mut fit = match cache {
                Some(cache) => match cache.get(probe) {
                    Some(&fit) => fit,
                    None => {
                        let fit = text.byte_offset_for_x(probe, max_w, style).min(end);
                        if cache.len() >= 256 {
                            cache.clear();
                        }
                        cache.insert(probe.to_owned(), fit);
                        fit
                    }
                },
                None => text.byte_offset_for_x(probe, max_w, style).min(end),
            };
            while fit > 0 && !rest.is_char_boundary(fit) {
                fit -= 1;
            }
            // Everything in the window fits: the row may go on behind it.
            if fit < end || end == rest.len() {
                break fit;
            }
            probe_len = probe_len.saturating_mul(2);
        };
        if fit >= rest.len() {
            out.push((start, line.len()));
            break;
        }
        let cut = if fit == 0 {
            rest.chars().next().map_or(rest.len(), char::len_utf8)
        } else if rest.as_bytes()[fit] == b' ' {
            // The word fits exactly; only its space does not, and that may hang over.
            fit + 1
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

/// Colour of an account: chosen in the settings, else by its position in the account list,
/// so two accounts of the same kind are still told apart (the protocol used to decide, and
/// was printed on every mail).
pub(crate) fn account_color(
    accounts: &[Account],
    chosen: &HashMap<String, usize>,
    account_id: &str,
    palette: &[Color; 5],
) -> Color {
    let idx = chosen.get(account_id).copied().unwrap_or_else(|| {
        accounts
            .iter()
            .position(|a| a.id == account_id)
            .unwrap_or(0)
    });
    palette[idx % palette.len()]
}

/// The hit of a text field's × (drawn by `TextInput` once it has text), so it clears the
/// field instead of only focusing it. Password fields draw an eye there instead.
pub(crate) fn clear_button_hit(
    res: &vexel_ui::TextInputDrawResult,
    input: &vexel_ui::TextInput,
    target: FocusTarget,
) -> Option<(UiRect, UiHit)> {
    res.action_rect
        .filter(|_| !input.masked && !input.is_empty())
        .map(|r| (r, UiHit::ClearField(target)))
}
