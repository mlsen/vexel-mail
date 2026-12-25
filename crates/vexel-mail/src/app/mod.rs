mod actions;
mod input;
pub(crate) mod run;
mod threads;
mod wayland;

#[cfg(test)]
pub(crate) use input::keysym_to_input_key;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use chrono::{Datelike, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Timelike, Utc};
use smithay_client_toolkit::{
    activation::ActivationState,
    compositor::{CompositorState, FrameCallbackData},
    output::OutputState,
    registry::RegistryState,
    seat::{
        keyboard::{Keysym, Modifiers},
        pointer::ThemedPointer,
        SeatState,
    },
    shell::{
        xdg::{window::Window, XdgShell},
        WaylandSurface,
    },
    shm::{slot::SlotPool, Shm},
};
use tracing::warn;
use vexel_mail_core::i18n::{format_date, format_time, t, tf, tn, tnf};
use vexel_mail_core::{
    config::image_sender_listed, Account, AccountConfig, AppConfig, CalendarEvent, Contact, Folder,
    FolderRole, FolderSelection, ListFilter, MailStore, MailboxCounts, Message, OutboxItem,
    OutgoingDraft,
};
use vexel_protocol::Theme;
use vexel_ui::{
    ui_layout_scale, write_clipboard_text, AppearanceWatcher, Canvas, KeyRepeater, SurfaceScale,
    TextEngine, TextInput,
};
use wayland_client::{
    protocol::{wl_keyboard, wl_seat, wl_shm},
    QueueHandle,
};

use crate::frame::WindowFrame;
use crate::images::RemoteImageCache;
use crate::picker;
use crate::settings::{
    account_color_slot, SettingsChange, SettingsPage, SettingsState, SettingsView,
};
use crate::spell;
use crate::theme::load_builtin_theme;
use crate::ui::{
    AccountModalState, ComposeState, FocusTarget, M365AuthUiPrompt, MailRenderInput, MailRenderer,
    ReaderFindState, ReaderSelection, UiHit,
};
use crate::views::{
    self, AppMode, CalendarViewMode, ContactFilter, ContextMenuState, FolderModalState,
    MoveFolderModalState, NewContactModalState, NewEventModalState, SourceModalState,
};
use crate::waker::{Waker, WallTimer};
use crate::wizard::{default_label, WizardStep};
use crate::worker::{SyncWorker, WorkerCmd, WorkerEvent, OUTBOX_CLAIM_LEASE};

/// Smallest window the views are laid out for, in logical pixels (without the title strip
/// the window draws itself where the compositor draws none).
pub(super) const MIN_WIDTH: u32 = 680;
pub(super) const MIN_HEIGHT: u32 = 420;
pub(super) const BTN_LEFT: u32 = 0x110;
pub(super) const BTN_RIGHT: u32 = 0x111;
/// How often due reminders are looked for when the wall-clock timer is unavailable.
pub(crate) const REMINDER_CHECK_INTERVAL: Duration = Duration::from_secs(20);
pub(crate) const OUTBOX_RETRY_INTERVAL: Duration = Duration::from_secs(60);
/// How often everything is synced. The servers only announce new mail in the inbox; calendars,
/// contacts and the other folders have to be asked for.
pub(crate) const FULL_SYNC_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// How long a delete/archive/move can be undone before it is carried out on the server.
pub(super) const UNDO_WINDOW: Duration = Duration::from_secs(7);
pub(super) const COMPOSE_AUTOSAVE_INTERVAL: Duration = Duration::from_secs(10);
/// How long a redraw waits for the compositor's frame callback before drawing anyway.
const FRAME_CALLBACK_PATIENCE: Duration = Duration::from_millis(250);

/// Moves staged for the undo window: `(message id, target folder id)`.
pub(super) struct UndoBatch {
    pub(super) moves: Vec<(String, String)>,
    pub(super) label: String,
    pub(super) deadline: Instant,
    pub(super) started: Instant,
}

/// Outgoing mail held briefly before transmission so the user can click Undo. It already sits
/// in the outbox (as scheduled for the end of the window), so a crash in the window does not
/// lose it: the next start, or the daemon, sends it.
pub(super) struct PendingSend {
    pub(super) outbox_id: String,
    pub(super) claimed_until: chrono::DateTime<Utc>,
    pub(super) draft: OutgoingDraft,
    pub(super) label: String,
    pub(super) deadline: Instant,
    pub(super) started: Instant,
}

/// A mail to reopen in compose: sending it failed, or it was taken out of the outbox. It waits
/// there (`outbox_id`) until compose has it, so it is not lost with the window.
pub(super) struct FailedDraft {
    pub(super) outbox_id: Option<String>,
    pub(super) draft: Box<OutgoingDraft>,
    /// Send time of a scheduled mail.
    pub(super) send_at: Option<chrono::DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SplitterDrag {
    Sidebar,
    List,
}

#[derive(Debug, Clone)]
pub(super) struct RepeatKey {
    pub(super) keysym: Keysym,
    pub(super) utf8: Option<String>,
}

/// Repeats list navigation (j/k, arrows) a little slower than typing.
pub(super) fn nav_repeater() -> KeyRepeater<Keysym> {
    KeyRepeater::new(300, 95)
}

pub(crate) struct MailApp {
    registry_state: RegistryState,
    #[allow(dead_code)]
    compositor_state: CompositorState,
    output_state: OutputState,
    seat_state: SeatState,
    shm: Shm,
    #[allow(dead_code)]
    xdg_shell: XdgShell,

    window: Window,
    pool: SlotPool,
    /// Size of the window's surface in logical pixels, the title strip of `frame` included.
    width: u32,
    height: u32,
    /// The compositor has left the window's size to the window so far.
    own_size: bool,
    /// Bounds the compositor named for a size the window chooses itself.
    size_bounds: Option<(u32, u32)>,
    /// Title strip and resize edges of our own where the compositor draws no decoration.
    frame: WindowFrame,
    /// Last press on the title strip, for the double click that maximizes.
    frame_last_click: Option<(Instant, (f64, f64))>,
    scale: SurfaceScale,
    configured: bool,
    dirty: bool,
    exit: bool,
    frame_pending_since: Option<Instant>,

    theme: Theme,
    follow_wm_theme: bool,
    appearance: AppearanceWatcher,

    store: MailStore,
    worker: SyncWorker,
    waker: Option<Waker>,
    db_path: std::path::PathBuf,
    notifier: crate::notify::Notifier,
    /// Requests of later starts of the program (a mailto link, "come to the front").
    instance_rx: Option<std::sync::mpsc::Receiver<crate::instance::Handoff>>,
    /// xdg-activation, to come to the front with the token such a start brings along.
    activation: Option<ActivationState>,
    syncing: bool,
    /// "10:14" of the last finished sync, for the sync button.
    last_sync: Option<String>,

    accounts: Vec<Account>,
    account_configs: Vec<AccountConfig>,
    /// Account colours chosen in the settings (palette slot by account id).
    account_colors: HashMap<String, usize>,
    /// File picker for the HTML signature (Einstellungen › Konten), runs on its own thread.
    sig_picker: Option<std::sync::mpsc::Receiver<PickerResult>>,
    /// File picker for importing a `.vcf` vCard file in Contacts.
    vcard_picker: Option<std::sync::mpsc::Receiver<PickerResult>>,
    /// "Konto hinzufügen": provider lookup of the address, runs on its own thread.
    discover_rx: Option<std::sync::mpsc::Receiver<vexel_mail_core::discover::Discovery>>,
    account_unread: HashMap<String, usize>,
    folders: Vec<Folder>,
    counts: MailboxCounts,
    mode: AppMode,
    selection: FolderSelection,
    filter: ListFilter,
    messages: Vec<(Message, usize)>,
    /// Rows the mail list loads from the cache; "Ältere laden" raises it.
    list_limit: usize,
    /// Server folders where "Ältere Nachrichten laden" found nothing more (this session).
    older_exhausted: HashSet<String>,
    /// Whether the list footer still offers "Ältere Nachrichten laden".
    older_available: bool,
    selected_id: Option<String>,
    selected_message: Option<Message>,
    /// List index of the selection when it was last seen in `messages`; used to pick the
    /// neighbour after the selected mail left the list (deleted, archived, filtered out).
    selected_idx: usize,
    /// Mails picked with Ctrl/Shift-click, Shift+↑/↓ or Ctrl+A; actions apply to all of them.
    multi_selected: HashSet<String>,
    /// Range start (list index) of a Shift selection, and its moving end.
    multi_anchor: Option<usize>,
    multi_cursor: Option<usize>,
    /// Delete/archive/move that can still be undone: hidden from the list, not yet moved.
    undo: Option<UndoBatch>,
    /// Recently sent mail waiting briefly for Undo Send before handing to the worker.
    pending_send: Option<PendingSend>,
    /// Outbox ids of such mails the worker is sending right now: not listed as waiting.
    sending_parked: HashSet<String>,
    undo_send_secs: u64,
    group_threads: bool,
    thread_counts: HashMap<String, usize>,
    /// With grouped threads: for each list row, the mails of its conversation it hides.
    thread_members: HashMap<String, Vec<String>>,
    /// Mails to reopen in compose as soon as it is free.
    failed_drafts: std::collections::VecDeque<FailedDraft>,
    /// Changes to events and contacts the server did not take, to be opened again as soon as
    /// no other dialog is open.
    unsaved_edits: std::collections::VecDeque<UnsavedEdit>,
    /// The mailto link the program was started with, while a restored mail is in the way.
    waiting_mailto: Option<vexel_mail_core::MailtoIntent>,
    /// Last autosave attempt and, only on success, its content hash.
    compose_autosave: Option<(Instant, Option<u64>)>,
    /// Horizontal caret position kept across consecutive Up/Down presses in the compose body.
    compose_goal_x: Option<f32>,
    /// Destructive button waiting for its confirming second click.
    armed_delete: Option<UiHit>,
    /// Result channel of a running native file picker.
    attach_picker: Option<std::sync::mpsc::Receiver<PickerResult>>,
    /// The open picker inserts images into the text instead of attaching files.
    attach_picker_inline: bool,
    /// Default reminder lead time in minutes (config `reminder_minutes`; negative = off).
    reminder_default: i64,
    /// When the next reminder comes due; `reminder_timer` wakes the loop then.
    next_reminder: Option<chrono::DateTime<Utc>>,
    /// The events or the lead time changed: look for due reminders again.
    reminders_stale: bool,
    reminder_timer: Option<WallTimer>,
    /// Status line of a running "Anhang speichern unter" job.
    save_job: Option<std::sync::mpsc::Receiver<String>>,
    /// Running "Drucken / PDF" conversion (status line when done).
    print_job: Option<std::sync::mpsc::Receiver<String>>,
    /// Spell checker for compose, started when compose first opens.
    spell: Option<spell::SpellChecker>,
    spell_enabled: bool,
    spell_lang: String,
    spell_error_shown: bool,
    /// Opened (decrypted) mails of this session, by id: only in memory, never stored.
    decrypted: HashMap<String, Message>,
    decrypt_job: Option<std::sync::mpsc::Receiver<std::result::Result<Message, String>>>,
    events: Vec<CalendarEvent>,
    selected_event_id: Option<String>,
    cal_view_mode: CalendarViewMode,
    hidden_calendar_accounts: HashSet<String>,
    cal_year: i32,
    cal_month: u32,
    cal_scroll: f32,
    /// Day the agenda should scroll to on the next frame (view switch, month navigation, a
    /// click in the mini month). Kept until events are loaded so a first sync still lands there.
    cal_scroll_target: Option<NaiveDate>,
    /// Day last clicked in the mini month: "+ Termin" proposes it.
    cal_picked_day: Option<NaiveDate>,
    contacts: Vec<Contact>,
    contact_filter: ContactFilter,
    selected_contact_id: Option<String>,
    contacts_scroll: f32,
    compact: bool,
    settings: SettingsState,
    /// Desktop notification for new mail (config `notify_new_mail`).
    notify_new_mail: bool,
    /// Mails fetched per folder (config `sync_limit`).
    sync_limit: usize,

    search_input: TextInput,
    /// Each mode's search text while another mode is shown (Mail, Calendar, Contacts): the
    /// field is shared, the searches are not.
    parked_searches: [String; 3],
    quick_reply_input: TextInput,
    compose: ComposeState,
    account_modal: AccountModalState,
    move_modal: MoveFolderModalState,
    folder_modal: FolderModalState,
    /// Mails waiting in the outbox, and whether its dialog is open.
    outbox: Vec<OutboxItem>,
    outbox_open: bool,
    next_outbox_flush: Instant,
    next_full_sync: Instant,
    /// Other mails of the open mail's thread, and the mail (and its cache revision) they
    /// were looked up for.
    conversation: Vec<Message>,
    conversation_for: Option<(String, u64)>,
    store_revision: u64,
    event_modal: NewEventModalState,
    contact_modal: NewContactModalState,
    source_modal: SourceModalState,
    context_menu: ContextMenuState,
    focus: FocusTarget,

    list_scroll: f32,
    reader_scroll: f32,
    reader_selection: Option<ReaderSelection>,
    reader_dragging: bool,
    /// The mouse selects text in the compose body.
    compose_dragging: bool,
    /// Last click into a text (reader, compose body), for double and triple clicks.
    text_last_click: Option<(Instant, (f32, f32), u8)>,
    reader_find: ReaderFindState,
    /// Mail whose quoted tail is unfolded in the reader; a mail opened later starts folded.
    quotes_expanded_for: Option<String>,
    remote_images: RemoteImageCache,
    remote_images_rev: u64,
    allowed_image_messages: HashSet<String>,
    allowed_image_senders: Vec<String>,
    sidebar_width: Option<f32>,
    list_width: Option<f32>,
    splitter_drag: Option<SplitterDrag>,
    status_msg: String,
    status_until: Option<Instant>,
    last_title: String,

    text_engine: TextEngine,
    renderer: MailRenderer,
    canvas: Option<Canvas>,
    shm_argb: Vec<u8>,

    /// The seat the pointer belongs to: moving and resizing the window name it.
    seat: Option<wl_seat::WlSeat>,
    pointer: Option<ThemedPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    modifiers: Modifiers,
    key_repeater: KeyRepeater<RepeatKey>,
    nav_repeater: KeyRepeater<Keysym>,
    /// The held key that may repeat (decided on press), for repeats the compositor sends
    /// itself (wl_keyboard v10).
    repeatable_key: Option<Keysym>,
    pointer_pos: (f32, f32),
    hovered_hit: Option<UiHit>,
}

/// See [`MailApp::unsaved_edits`].
enum UnsavedEdit {
    Event {
        original: Box<CalendarEvent>,
        draft: Box<vexel_mail_core::NewEventDraft>,
        error: String,
    },
    Contact {
        contact: Box<Contact>,
        error: String,
    },
}

impl MailApp {
    /// Closes the window (everything of it is dropped) and leaves the worker.
    pub(super) fn into_worker(mut self) -> SyncWorker {
        self.notifier.close_new_mail();
        self.worker
    }

    /// What a click on a notification of this window does: the same as a second start, which
    /// hands its activation token to the running window.
    pub(super) fn bring_to_front_on_click(&self) -> impl FnOnce(Option<String>) + Send + 'static {
        let db_path = self.db_path.clone();
        move |activation_token| {
            let request = crate::instance::Handoff {
                mailto: None,
                activation_token,
            };
            crate::instance::hand_off(&db_path, &request);
        }
    }

    pub(super) fn any_modal_open(&self) -> bool {
        self.compose.open
            || self.account_modal.open
            || self.move_modal.open
            || self.folder_modal.open
            || self.outbox_open
            || self.event_modal.open
            || self.contact_modal.open
            || self.source_modal.open
            || self.settings.open
    }

    /// Remote images of `msg` may load: allowed for this mail, or its sender is trusted —
    /// except in Spam, where the sender address is too easily forged to go by.
    pub(super) fn is_remote_images_allowed(&self, msg: &Message) -> bool {
        remote_images_allowed(
            msg,
            &self.allowed_image_messages,
            &self.allowed_image_senders,
            &self.folders,
        )
    }

    pub(crate) fn poll_remote_images(&mut self) {
        let shown = self.renderer.reader_image_urls();
        let done = self.remote_images.poll(&shown);
        // Only a finished image of the open mail changes its layout.
        if done.iter().any(|u| shown.contains(u)) {
            self.remote_images_rev = self.remote_images_rev.wrapping_add(1);
            self.dirty = true;
        }
    }

    pub(super) fn request_allowed_images(&mut self) {
        let Some(msg) = self.selected_message() else {
            return;
        };
        if !self.is_remote_images_allowed(msg) {
            return;
        }
        let urls = self.renderer.reader_image_urls();
        self.remote_images
            .request_for_message(&urls, self.waker.clone());
    }

    pub(crate) fn set_status(&mut self, msg: impl Into<String>) {
        self.status_msg = msg.into();
        self.status_until = Some(Instant::now() + Duration::from_secs(5));
        self.dirty = true;
    }

    /// The single-line dialog field behind a focus target, for its × button.
    fn text_input_mut(&mut self, focus: FocusTarget) -> Option<&mut TextInput> {
        let ev = &mut self.event_modal;
        let ct = &mut self.contact_modal;
        Some(match focus {
            FocusTarget::EventTitle => &mut ev.title,
            FocusTarget::EventDate => &mut ev.date,
            FocusTarget::EventEndDate => &mut ev.end_date,
            FocusTarget::EventStart => &mut ev.start_time,
            FocusTarget::EventEnd => &mut ev.end_time,
            FocusTarget::EventLocation => &mut ev.location,
            FocusTarget::EventAttendees => &mut ev.attendees,
            FocusTarget::EventNotes => &mut ev.notes,
            FocusTarget::ContactName => &mut ct.display_name,
            FocusTarget::ContactEmail => &mut ct.email,
            FocusTarget::ContactPhone => &mut ct.phone,
            FocusTarget::ContactCompany => &mut ct.company,
            FocusTarget::ContactJobTitle => &mut ct.job_title,
            FocusTarget::ContactNotes => &mut ct.notes,
            FocusTarget::FolderName => &mut self.folder_modal.name,
            FocusTarget::ReaderFind => &mut self.reader_find.input,
            FocusTarget::QuickReply => &mut self.quick_reply_input,
            other => return self.settings.form.input_mut(other),
        })
    }

    /// The mail search, also while the calendar or contacts show their own search.
    pub(crate) fn mail_search(&self) -> &str {
        if self.mode == AppMode::Mail {
            self.search_input.text()
        } else {
            &self.parked_searches[0]
        }
    }

    /// Switches the shared search field to `mode`'s own search text.
    pub(crate) fn swap_search_for_mode(&mut self, mode: AppMode) {
        let slot = |m: AppMode| match m {
            AppMode::Mail => 0,
            AppMode::Calendar => 1,
            AppMode::Contacts => 2,
        };
        if mode == self.mode {
            return;
        }
        self.parked_searches[slot(self.mode)] = self.search_input.text().to_string();
        let next = std::mem::take(&mut self.parked_searches[slot(mode)]);
        self.search_input.set_text(next);
    }

    pub(crate) fn reload_from_store(&mut self) {
        self.accounts = self.store.list_accounts().unwrap_or_default();
        self.account_configs = AppConfig::load_or_default().accounts;
        self.account_colors = self
            .account_configs
            .iter()
            .filter_map(|c| Some((c.id.clone(), account_color_slot(c.color.as_deref())?)))
            .collect();
        self.account_unread = self.store.account_unread_counts().unwrap_or_default();
        self.folders = self.store.list_folders().unwrap_or_default();
        self.counts = self.store.counts().unwrap_or_default();
        self.outbox = self.visible_outbox();
        // A sync may have brought new replies: look the conversation up again.
        self.store_revision += 1;
        if self.outbox.is_empty() {
            self.outbox_open = false;
        }
        if let Some(idx) = self.selected_list_position() {
            self.selected_idx = idx;
        }
        self.messages = self
            .store
            .query_message_headers_limited(
                &self.selection,
                self.filter,
                self.mail_search(),
                self.list_limit,
            )
            .unwrap_or_default();
        if let Some(undo) = &self.undo {
            let hidden: HashSet<&str> = undo.moves.iter().map(|(id, _)| id.as_str()).collect();
            self.messages
                .retain(|(m, _)| !hidden.contains(m.id.as_str()));
        }
        self.thread_counts.clear();
        self.thread_members.clear();
        if self.group_threads {
            let ids: Vec<&str> = self.messages.iter().map(|(m, _)| m.id.as_str()).collect();
            let roots = self.store.thread_roots(&ids).unwrap_or_default();
            let grouped = threads::group(std::mem::take(&mut self.messages), &roots);
            for (rep, hidden) in &grouped.members {
                self.thread_counts.insert(rep.clone(), hidden.len() + 1);
            }
            self.messages = grouped.rows;
            self.thread_members = grouped.members;
        }
        self.update_older_available();
        if !self.multi_selected.is_empty() {
            let listed: HashSet<&str> = self.messages.iter().map(|(m, _)| m.id.as_str()).collect();
            self.multi_selected
                .retain(|id| listed.contains(id.as_str()));
        }

        let had_selection = self.selected_id.is_some();
        let fresh = self
            .selected_id
            .as_deref()
            .and_then(|id| self.load_full(id));
        match self.selected_list_position() {
            Some(idx) => {
                self.selected_idx = idx;
                self.selected_message = fresh;
            }
            None => {
                // The selected mail left the list. If it still sits in the same folder it was
                // merely filtered out (e.g. read under the "Ungelesen" filter by a background
                // sync): keep showing it instead of silently switching the reader to another
                // mail. Otherwise (deleted, archived, moved) select its neighbour, not the top.
                let staged = self.undo.as_ref().is_some_and(|u| {
                    self.selected_id
                        .as_deref()
                        .is_some_and(|id| u.moves.iter().any(|(m, _)| m == id))
                });
                let gone = staged
                    || match (&fresh, &self.selected_message) {
                        (Some(new), Some(old)) => new.folder_id != old.folder_id,
                        _ => true,
                    };
                if !gone && self.mail_search().is_empty() {
                    self.selected_message = fresh;
                } else {
                    // Search narrowed the list: start at its top; a removed mail: neighbour.
                    let idx = if gone { self.selected_idx } else { 0 }
                        .min(self.messages.len().saturating_sub(1));
                    self.selected_id = self.messages.get(idx).map(|(m, _)| m.id.clone());
                    self.selected_idx = idx;
                    self.reader_scroll = 0.0;
                    self.quick_reply_input.clear();
                    // A context menu opened for the mail that just left (a sync finishing
                    // meanwhile) must not act on the neighbour now selected instead.
                    if self.context_menu.open {
                        self.context_menu.close();
                    }
                    self.selected_message = self
                        .selected_id
                        .as_deref()
                        .and_then(|id| self.load_full(id));
                    if had_selection && gone {
                        // Moving on to the neighbour after delete/archive reads it, like a
                        // click would; the initial auto-selection on a view switch does not.
                        self.mark_selected_read();
                    }
                }
            }
        }

        let search_q = self.search_input.text();
        let events = self
            .store
            .list_events(if self.mode == AppMode::Calendar {
                search_q
            } else {
                ""
            })
            .unwrap_or_default();
        self.selected_event_id = kept_event_selection(
            self.selected_event_id.take(),
            &self.events,
            &events,
            &self.hidden_calendar_accounts,
            Utc::now(),
        );
        self.events = events;
        self.reminders_stale = true;

        self.contacts = self
            .store
            .list_contacts(if self.mode == AppMode::Contacts {
                search_q
            } else {
                ""
            })
            .unwrap_or_default();
        if !self
            .selected_contact_id
            .as_deref()
            .is_some_and(|id| self.contacts.iter().any(|c| c.id == id))
        {
            self.selected_contact_id = self.contacts.first().map(|c| c.id.clone());
        }

        self.dirty = true;
    }

    /// Text compose inserts as signature: the plain rendering of the HTML signature (swapped
    /// back for the HTML when the mail is built), else the text signature.
    pub(super) fn signature_for(&self, account_id: &str) -> Option<String> {
        let cfg = self.account_configs.iter().find(|a| a.id == account_id)?;
        if let Some(path) = cfg.signature_html_file.as_deref() {
            match vexel_mail_core::outgoing_html::load_html_signature(path) {
                Ok(sig) if !sig.plain.is_empty() => return Some(sig.plain),
                Ok(_) => {}
                Err(err) => warn!(error = %err, "HTML signature unavailable"),
            }
        }
        cfg.signature.clone()
    }

    pub(crate) fn drain_worker_events(&mut self) {
        for ev in self.worker.poll_events() {
            match ev {
                WorkerEvent::SyncStarted(msg) => {
                    self.syncing = true;
                    self.set_status(msg);
                }
                WorkerEvent::SyncFinished { summary, new_mail } => {
                    self.syncing = false;
                    let now = Local::now();
                    self.last_sync = Some(format_time(now.hour(), now.minute()));
                    self.reload_from_store();
                    if !self.outbox.is_empty() {
                        // A sync got through, so the connection is back: don't wait for the
                        // back-off.
                        self.worker.send(WorkerCmd::FlushOutbox {
                            force: true,
                            report: false,
                        });
                        self.next_outbox_flush = Instant::now() + OUTBOX_RETRY_INTERVAL;
                    }
                    self.set_status(summary);
                    if new_mail > 0 && self.notify_new_mail {
                        let body = tn("mail.app.notify.new_mail", new_mail);
                        let to_front = self.bring_to_front_on_click();
                        self.notifier.new_mail(&body, to_front);
                    }
                }
                WorkerEvent::ParkedUnavailable(id) => {
                    self.syncing = false;
                    self.sending_parked.remove(&id);
                    self.reload_from_store();
                    self.set_status(t("mail.app.status.send_unavailable"));
                }
                WorkerEvent::MailSent(msg) => {
                    self.syncing = false;
                    // Whatever is still in the outbox now is waiting there for real.
                    self.sending_parked.clear();
                    self.reload_from_store();
                    self.set_status(msg);
                }
                WorkerEvent::SendFailed {
                    outbox_id,
                    draft,
                    error,
                    send_at,
                } => {
                    self.syncing = false;
                    if let Some(id) = &outbox_id {
                        self.sending_parked.remove(id);
                    }
                    // Reopened by `restore_failed_draft` as soon as compose is free (the user
                    // may already be writing another mail, which must not be clobbered).
                    self.failed_drafts.push_back(FailedDraft {
                        outbox_id,
                        draft,
                        send_at,
                    });
                    self.reload_from_store();
                    self.set_status(tf(
                        "mail.app.compose.send_failed_reopen",
                        &[("error", &error)],
                    ));
                }
                WorkerEvent::Info(msg) => {
                    self.syncing = false;
                    self.set_status(msg);
                }
                WorkerEvent::OutboxHeld { subject, error } => {
                    self.syncing = false;
                    self.reload_from_store();
                    self.set_status(tf(
                        "mail.worker.outbox.rejected",
                        &[("subject", &subject), ("error", &error)],
                    ));
                }
                WorkerEvent::M365AuthPrompt { url, code } => {
                    if let Some(ref c) = code {
                        let _ = write_clipboard_text(c);
                    }
                    let status = if let Some(ref c) = code {
                        tf(
                            "mail.app.account.m365_code_copied",
                            &[("code", c), ("url", &url)],
                        )
                    } else {
                        tf("mail.app.account.m365_browser_opened", &[("url", &url)])
                    };
                    self.account_modal.m365_prompt = Some(M365AuthUiPrompt { url, code });
                    self.account_modal.error_msg = None;
                    self.set_status(status);
                }
                WorkerEvent::AccountAdded { cfg, summary } => {
                    self.syncing = false;
                    let m = &mut self.account_modal;
                    m.m365_prompt = None;
                    m.error_msg = None;
                    m.busy = false;
                    if m.open {
                        // Last step: name and colour.
                        m.step = WizardStep::Name;
                        m.label
                            .set_text(default_label(&cfg.email, m.discovery.as_ref()));
                        m.color = None;
                        m.added = Some((*cfg).clone());
                        self.focus = FocusTarget::AccountLabel;
                    } else if !self.compose.open {
                        self.focus = FocusTarget::None;
                    }
                    if self.compose.open && self.compose.account_id.is_empty() {
                        // Begun before there was any account to send it from.
                        self.compose.set_account(&cfg.to_account());
                    }
                    self.selection = FolderSelection::AccountInbox(cfg.id);
                    self.reset_selection();
                    self.reload_from_store();
                    self.set_status(summary);
                }
                WorkerEvent::AccountRemoved(acc_id) => {
                    self.syncing = false;
                    let name = self
                        .accounts
                        .iter()
                        .find(|a| a.id == acc_id)
                        .map(|a| a.display_name().to_string())
                        .unwrap_or(acc_id.clone());
                    if self.settings.form.account_id.as_deref() == Some(acc_id.as_str()) {
                        self.settings.form.clear();
                        if self.focus.is_account_form() {
                            self.focus = FocusTarget::None;
                        }
                    }
                    self.selection = FolderSelection::UnifiedInbox;
                    self.reset_selection();
                    self.reload_from_store();
                    self.ensure_settings_account();
                    self.set_status(tf("mail.app.status.account_removed", &[("name", &name)]));
                }
                WorkerEvent::AutoReplyLoaded {
                    account_id,
                    settings,
                } => {
                    let ar = &mut self.account_modal.auto_reply;
                    if ar.open && ar.account_id == account_id {
                        ar.loading = false;
                        ar.status = settings.status;
                        ar.audience = settings.external_audience;
                        let show = |t: &str| t.replace('\n', "\\n");
                        ar.internal.set_text(show(&settings.internal_message));
                        ar.external.set_text(show(&settings.external_message));
                        let fmt = |d: chrono::DateTime<Utc>| {
                            datetime_field_text(d.with_timezone(&Local).naive_local())
                        };
                        ar.start
                            .set_text(settings.start.map(fmt).unwrap_or_default());
                        ar.end.set_text(settings.end.map(fmt).unwrap_or_default());
                        self.focus = FocusTarget::AutoReplyInternal;
                        self.dirty = true;
                    }
                }
                WorkerEvent::Error(err) => {
                    self.syncing = false;
                    self.set_status(err);
                }
                WorkerEvent::AddAccountFailed(err) => {
                    self.syncing = false;
                    self.account_modal.adding_failed(&err);
                    self.set_status(err);
                }
                WorkerEvent::AutoReplyLoadFailed { account_id, error } => {
                    self.syncing = false;
                    self.account_modal
                        .auto_reply
                        .loading_failed(&account_id, &error);
                    self.set_status(error);
                }
                WorkerEvent::EventNotSaved {
                    original,
                    draft,
                    error,
                } => {
                    self.syncing = false;
                    self.set_status(error.clone());
                    self.unsaved_edits.push_back(UnsavedEdit::Event {
                        original,
                        draft,
                        error,
                    });
                }
                WorkerEvent::ContactNotSaved { contact, error } => {
                    self.syncing = false;
                    self.set_status(error.clone());
                    self.unsaved_edits
                        .push_back(UnsavedEdit::Contact { contact, error });
                }
                WorkerEvent::WorkerFailed(err) => {
                    self.syncing = false;
                    let modal = &mut self.account_modal;
                    let account_id = modal.auto_reply.account_id.clone();
                    modal.auto_reply.loading_failed(&account_id, &err);
                    // A login in the browser runs on its own thread and is not affected.
                    if modal.busy && modal.m365_prompt.is_none() {
                        modal.adding_failed(&err);
                    }
                    self.set_status(err);
                }
                WorkerEvent::EventIdChanged { old, new } => {
                    if self.selected_event_id.as_deref() == Some(old.as_str()) {
                        self.selected_event_id = Some(new);
                    }
                }
                WorkerEvent::StoreChanged => {
                    self.reload_from_store();
                }
                WorkerEvent::OlderExhausted(folder_ids) => {
                    self.older_exhausted.extend(folder_ids);
                    self.update_older_available();
                    self.dirty = true;
                }
            }
        }
    }

    pub(super) fn selected_message(&self) -> Option<&Message> {
        self.selected_message.as_ref()
    }

    /// The full mail for the reader: from the store, or its opened (decrypted) version.
    pub(super) fn load_full(&self, id: &str) -> Option<Message> {
        let fresh = self.store.get_message(id).ok().flatten()?;
        Some(match self.decrypted.get(id) {
            Some(d) => Message {
                unread: fresh.unread,
                flagged: fresh.flagged,
                folder_id: fresh.folder_id,
                folder_role: fresh.folder_role,
                ..d.clone()
            },
            None => fresh,
        })
    }

    pub(super) fn open_encrypted(&mut self) {
        if self.decrypt_job.is_some() {
            self.set_status(t("mail.app.decrypt.running"));
            return;
        }
        let Some(msg) = self.selected_message().cloned() else {
            return;
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let waker = self.waker.clone();
        std::thread::spawn(move || {
            let res = vexel_mail_core::crypto::open_wrapped(&msg)
                .map(|o| o.message)
                .map_err(|e| e.to_string());
            let _ = tx.send(res);
            if let Some(w) = waker {
                w.wake();
            }
        });
        self.decrypt_job = Some(rx);
        self.set_status(t("mail.app.decrypt.started"));
    }

    pub(crate) fn poll_decrypt_job(&mut self) {
        let Some(rx) = self.decrypt_job.as_ref() else {
            return;
        };
        let res = match rx.try_recv() {
            Ok(r) => r,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Err(t("mail.app.decrypt.failed")),
        };
        self.decrypt_job = None;
        match res {
            Ok(m) => {
                let id = m.id.clone();
                let summary = m
                    .crypto
                    .as_ref()
                    .map(|c| c.summary(&m.sender_email))
                    .unwrap_or_default();
                self.decrypted.insert(id.clone(), m);
                if self.selected_id.as_deref() == Some(id.as_str()) {
                    self.selected_message = self.load_full(&id);
                    self.reader_scroll = 0.0;
                }
                self.set_status(tf("mail.app.decrypt.done", &[("summary", &summary)]));
            }
            Err(err) => self.set_status(err),
        }
    }

    /// The account's crypto kind label if it can sign/encrypt.
    pub(super) fn crypto_label_for(&self, account_id: &str) -> Option<&'static str> {
        self.account_configs
            .iter()
            .find(|a| a.id == account_id)
            .and_then(vexel_mail_core::crypto::account_crypto)
            .map(|(k, _)| k.label())
    }

    /// Replying to an encrypted mail: encrypt the answer too, if the account can.
    pub(super) fn answer_encrypted(&self, msg: &Message) -> bool {
        msg.crypto.as_ref().is_some_and(|c| c.encrypted)
            && self.crypto_label_for(&msg.account_id).is_some()
    }

    pub(super) fn inherit_encryption(&mut self, msg: &Message) {
        if self.answer_encrypted(msg) {
            self.compose.encrypt = true;
            self.compose.sign = true;
        }
    }

    /// Forget the current selection on an explicit view change (folder, filter, account) so
    /// the reload shows the first mail of the new list.
    pub(super) fn reset_selection(&mut self) {
        self.selected_id = None;
        self.selected_message = None;
        self.selected_idx = 0;
        self.quick_reply_input.clear();
    }

    /// The list row of the selected mail, or of the conversation hiding it.
    pub(super) fn selected_list_position(&self) -> Option<usize> {
        let id = self.selected_id.as_deref()?;
        self.messages
            .iter()
            .position(|(m, _)| m.id == id)
            .or_else(|| {
                let rep = self
                    .thread_members
                    .iter()
                    .find(|(_, hidden)| hidden.iter().any(|h| h == id))?
                    .0;
                self.messages.iter().position(|(m, _)| &m.id == rep)
            })
    }

    /// Height of our own title strip in buffer pixels (0 with server-side decorations).
    pub(super) fn frame_title_px(&self) -> u32 {
        match self.frame.title_height() {
            0 => 0,
            h => self.scale.buffer_size(1, h).1,
        }
    }

    pub(crate) fn update_title(&mut self) {
        let title = match self.mode {
            AppMode::Mail => format!(
                "VEXEL Mail — {}",
                self.selection.title(&self.accounts, &self.folders)
            ),
            AppMode::Calendar => t("mail.app.title_calendar"),
            AppMode::Contacts => t("mail.app.title_contacts"),
        };
        if title != self.last_title {
            self.window.set_title(&title);
            self.last_title = title;
            // Our own title strip shows it.
            self.dirty |= self.frame.shown();
        }
    }

    pub(super) fn open_settings(&mut self, page: SettingsPage) {
        let desktop = vexel_ui::query_wm_theme();
        self.settings.open_at(page, desktop.as_ref());
        self.ensure_settings_account();
        if !self.compose.open {
            self.focus = FocusTarget::None;
        }
        self.dirty = true;
    }

    /// Applies a value changed in the settings window and writes it to `config.toml`.
    pub(super) fn apply_setting(&mut self, change: SettingsChange) {
        match &change {
            SettingsChange::Theme(None) => {
                let Some(t) = vexel_ui::query_wm_theme() else {
                    self.set_status(t("mail.app.status.desktop_unreachable"));
                    return;
                };
                self.theme = t;
                self.follow_wm_theme = true;
            }
            SettingsChange::Theme(Some(id)) => {
                let Some(t) = load_builtin_theme(id) else {
                    return;
                };
                self.theme = t;
                self.follow_wm_theme = false;
            }
            SettingsChange::Compact(c) => self.compact = *c,
            SettingsChange::SpellLang(lang) if lang == "off" => self.spell_enabled = false,
            SettingsChange::SpellLang(lang) => {
                self.spell_enabled = true;
                if *lang != self.spell_lang {
                    // Restarted with the new dictionary on the next check.
                    self.spell_lang = lang.clone();
                    self.spell = None;
                    self.spell_error_shown = false;
                }
            }
            SettingsChange::ReminderMinutes(m) => {
                self.reminder_default = *m;
                self.reminders_stale = true;
            }
            SettingsChange::NotifyNewMail(on) => self.notify_new_mail = *on,
            SettingsChange::SyncLimit(n) => {
                self.sync_limit = *n;
                self.worker.set_sync_limit(*n);
            }
        }
        self.dirty = true;
        self.update_config(|cfg| match change {
            SettingsChange::Theme(t) => cfg.theme = t,
            SettingsChange::Compact(c) => {
                cfg.density = if c { "compact" } else { "comfortable" }.to_string();
            }
            SettingsChange::SpellLang(lang) => cfg.spell_lang = Some(lang),
            SettingsChange::ReminderMinutes(m) => cfg.reminder_minutes = m,
            SettingsChange::NotifyNewMail(on) => cfg.notify_new_mail = on,
            SettingsChange::SyncLimit(n) => cfg.sync_limit = n,
        });
    }

    /// Read-modify-write of `config.toml` for a UI preference. Goes through
    /// [`AppConfig::load_for_update`], so an unreadable file is reported instead of being
    /// replaced by defaults (which would drop every account in it).
    pub(crate) fn update_config(&mut self, change: impl FnOnce(&mut AppConfig)) {
        let saved = AppConfig::load_for_update().and_then(|mut cfg| {
            change(&mut cfg);
            cfg.save_default()
        });
        if let Err(err) = saved {
            self.set_status(tf(
                "mail.app.status.setting_not_saved",
                &[("err", &err.to_string())],
            ));
        }
    }

    /// Keeps the selected event, or picks another visible one when it is gone or hidden.
    pub(crate) fn keep_event_selection_visible(&mut self) {
        self.selected_event_id = kept_event_selection(
            self.selected_event_id.take(),
            &self.events,
            &self.events,
            &self.hidden_calendar_accounts,
            Utc::now(),
        );
    }

    /// The outbox as the user sees it: without the mail currently in its undo window, which
    /// the toast already shows.
    pub(crate) fn visible_outbox(&self) -> Vec<OutboxItem> {
        let pending = self.pending_send.as_ref().map(|p| p.outbox_id.as_str());
        let mut items = self.store.outbox_list().unwrap_or_default();
        items.retain(|i| Some(i.id.as_str()) != pending && !self.sending_parked.contains(&i.id));
        items
    }

    /// Remembers the dragged sidebar/list widths.
    pub(crate) fn save_pane_widths(&mut self) {
        let (sidebar, list) = (self.sidebar_width, self.list_width);
        self.update_config(|cfg| {
            cfg.sidebar_width = sidebar;
            cfg.list_width = list;
        });
    }

    pub(crate) fn sync_theme_from_wm(&mut self) {
        if !self.follow_wm_theme {
            return;
        }
        if let Some(t) = vexel_ui::query_wm_theme() {
            self.theme = t;
            self.dirty = true;
        }
    }

    /// The language was changed in the VEXEL settings: everything is shown in it from now on.
    pub(crate) fn sync_language_from_wm(&mut self) {
        if !crate::theme::follow_desktop_language() {
            return;
        }
        self.renderer.forget_layouts();
        self.reload_from_store();
        // The spelling follows, unless a language was chosen for it.
        let chosen = AppConfig::load_or_default().spell_lang;
        let lang = crate::spell::default_lang(chosen.as_deref());
        if lang != self.spell_lang {
            self.spell_lang = lang;
            self.spell = None;
            self.spell_error_shown = false;
        }
        self.dirty = true;
    }

    pub(crate) fn can_draw_now(&self) -> bool {
        if !self.configured {
            return false;
        }
        match self.frame_pending_since {
            None => true,
            Some(t) => t.elapsed() > FRAME_CALLBACK_PATIENCE,
        }
    }

    pub(crate) fn draw(&mut self, qh: &QueueHandle<Self>) {
        if !self.configured {
            return;
        }
        let spell_label = self.spell_label();
        let compose_crypto = if self.compose.open {
            self.crypto_label_for(&self.compose.account_id)
        } else {
            None
        };
        let scale = self.scale.factor() as f32;
        let (phys_w, full_h) = self.scale.buffer_size(self.width, self.height);
        // Our own title strip takes the top rows of the buffer; the views get the rest.
        let frame_px = self.frame_title_px().min(full_h.saturating_sub(1));
        let phys_h = full_h - frame_px;
        let stride = (phys_w * 4) as i32;
        let frame_len = (phys_w * frame_px * 4) as usize;
        let byte_len = (phys_w * full_h * 4) as usize;

        if self.pool.len() < byte_len * 2 {
            let _ = self.pool.resize(byte_len * 2);
        }

        let (buffer, shm_canvas) = match self.pool.create_buffer(
            phys_w as i32,
            full_h as i32,
            stride,
            wl_shm::Format::Argb8888,
        ) {
            Ok(pair) => pair,
            Err(err) => {
                warn!(error = ?err, "failed to allocate wl_shm buffer");
                // Still dirty: tried again after the usual wait, not in a tight loop.
                self.frame_pending_since = Some(Instant::now());
                return;
            }
        };

        let need_new_canvas = self
            .canvas
            .as_ref()
            .is_none_or(|c| c.width() != phys_w || c.height() != phys_h);
        if need_new_canvas {
            self.canvas = Canvas::new(phys_w, phys_h);
        }
        self.shm_argb.resize(byte_len, 0);
        if frame_px > 0 {
            if let Some(strip) = self.frame.render(
                &mut self.text_engine,
                &self.theme,
                &self.last_title,
                phys_w,
                frame_px,
                scale,
            ) {
                strip.write_wl_shm_argb8888(&mut self.shm_argb[..frame_len]);
            }
        }

        if self.mode == AppMode::Calendar {
            if let Some(day) = self.cal_scroll_target.take() {
                let s = ui_layout_scale(self.scale.factor() as f32);
                let visible: Vec<&CalendarEvent> =
                    visible_events(&self.events, &self.hidden_calendar_accounts).collect();
                self.cal_scroll = match self.cal_view_mode {
                    CalendarViewMode::Week => views::week_scroll_for_day(&visible, day, s),
                    CalendarViewMode::Agenda => views::agenda_offset_for_day(&visible, day, s),
                };
            }
        }
        if let Some(ref mut canvas) = self.canvas {
            let hovered_url = match self.hovered_hit {
                Some(UiHit::OpenUrl(ref u)) => Some(u.as_str()),
                _ => None,
            };
            let settings_view = SettingsView {
                accounts: &self.accounts,
                account_colors: &self.account_colors,
                focus: self.focus,
                theme_id: (!self.follow_wm_theme).then_some(self.theme.meta.id.as_str()),
                compact: self.compact,
                spell_lang: if self.spell_enabled {
                    &self.spell_lang
                } else {
                    "off"
                },
                reminder_minutes: self.reminder_default,
                notify_new_mail: self.notify_new_mail,
                sync_limit: self.sync_limit,
            };
            let images_allowed_now = self.selected_message.as_ref().is_some_and(|m| {
                remote_images_allowed(
                    m,
                    &self.allowed_image_messages,
                    &self.allowed_image_senders,
                    &self.folders,
                )
            });
            let render_in = MailRenderInput {
                mode: self.mode,
                theme: &self.theme,
                accounts: &self.accounts,
                account_colors: &self.account_colors,
                account_unread: &self.account_unread,
                folders: &self.folders,
                counts: &self.counts,
                selection: &self.selection,
                can_load_older: self.older_available,
                filter: self.filter,
                group_threads: self.group_threads,
                thread_counts: &self.thread_counts,
                messages: &self.messages,
                selected_id: self.selected_id.as_deref(),
                selected_message: self.selected_message.as_ref(),
                multi_selected: &self.multi_selected,
                // The most recent of a pending send and a staged move (see
                // `undo_targets_send`, which this mirrors field by field).
                undo_label: match (&self.pending_send, &self.undo) {
                    (Some(p), Some(u)) if p.started < u.started => Some(u.label.as_str()),
                    (Some(p), _) => Some(p.label.as_str()),
                    (None, u) => u.as_ref().map(|u| u.label.as_str()),
                },
                outbox: &self.outbox,
                outbox_open: self.outbox_open,
                spell: self
                    .spell
                    .as_ref()
                    .filter(|s| self.spell_enabled && s.failed.is_none())
                    .map(|s| &s.cache),
                spell_label: &spell_label,
                compose_crypto,
                conversation: &self.conversation,
                events: &self.events,
                selected_event_id: self.selected_event_id.as_deref(),
                cal_view_mode: self.cal_view_mode,
                cal_anchor_day: self
                    .cal_picked_day
                    .unwrap_or_else(|| Local::now().date_naive()),
                hidden_calendar_accounts: &self.hidden_calendar_accounts,
                cal_year: self.cal_year,
                cal_month: self.cal_month,
                cal_scroll: self.cal_scroll,
                contacts: &self.contacts,
                contact_filter: self.contact_filter,
                selected_contact_id: self.selected_contact_id.as_deref(),
                armed_delete: self.armed_delete.as_ref(),
                contacts_scroll: self.contacts_scroll,
                compact: self.compact,
                syncing: self.syncing,
                last_sync: self.last_sync.as_deref(),
                status_msg: &self.status_msg,
                hovered_url,
                list_scroll: self.list_scroll,
                reader_scroll: self.reader_scroll,
                reader_selection: self.reader_selection,
                quotes_expanded: self.quotes_expanded_for.is_some()
                    && self.quotes_expanded_for == self.selected_id,
                remote_images_allowed: images_allowed_now,
                remote_images: &self.remote_images,
                remote_images_rev: self.remote_images_rev,
                sidebar_width: self.sidebar_width,
                list_width: self.list_width,
                context_menu: &self.context_menu,
                focus: self.focus,
                pointer_pos: self.pointer_pos,
            };
            self.renderer.render(
                canvas,
                &mut self.text_engine,
                &render_in,
                &mut self.search_input,
                &mut self.quick_reply_input,
                &mut self.reader_find,
                &mut self.compose,
                &mut self.account_modal,
                &self.move_modal,
                &mut self.folder_modal,
                &mut self.event_modal,
                &mut self.contact_modal,
                &mut self.source_modal,
                &mut self.settings,
                &settings_view,
                scale,
            );
            if images_allowed_now {
                let urls = self.renderer.reader_image_urls();
                self.remote_images
                    .request_for_message(&urls, self.waker.clone());
            }
            if self.mode == AppMode::Calendar {
                self.cal_scroll = self.cal_scroll.min(self.renderer.list_max_scroll);
            }
            canvas.write_wl_shm_argb8888(&mut self.shm_argb[frame_len..]);
            let copy_len = shm_canvas.len().min(self.shm_argb.len());
            shm_canvas[..copy_len].copy_from_slice(&self.shm_argb[..copy_len]);
        }

        let surface = self.window.wl_surface();
        self.scale.apply(surface, self.width, self.height);
        surface.damage_buffer(0, 0, phys_w as i32, full_h as i32);
        surface.frame(qh, FrameCallbackData(surface.clone()));
        if let Err(err) = buffer.attach_to(surface) {
            warn!(error = ?err, "failed to attach buffer");
            self.frame_pending_since = Some(Instant::now());
            return;
        }
        surface.commit();
        self.frame_pending_since = Some(Instant::now());
        self.dirty = false;
    }

    /// How long the event loop may sleep: until the next thing that is due on its own, and
    /// without limit (`-1`) when nothing is — an idle window does not wake up at all.
    pub(crate) fn poll_timeout_ms(&self) -> i32 {
        const NEVER: i32 = i32::MAX;
        let now = Instant::now();
        let until = |deadline: Instant| {
            let ms = deadline.saturating_duration_since(now).as_millis();
            (ms.min(NEVER as u128 - 1) as i32).max(16)
        };
        // Unbounded with inotify, the fallback poll interval without.
        let mut timeout = self.appearance.max_sleep_ms().unwrap_or(NEVER);
        if self.compose.open {
            timeout = timeout.min(COMPOSE_AUTOSAVE_INTERVAL.as_millis() as i32);
        }
        let deadlines = [
            self.status_until,
            self.undo.as_ref().map(|u| u.deadline),
            self.pending_send.as_ref().map(|p| p.deadline),
            // Mails waiting in the outbox are retried every minute.
            (!self.outbox.is_empty()).then_some(self.next_outbox_flush),
            (!self.accounts.is_empty()).then_some(self.next_full_sync),
            // A frame callback that never comes (hidden window) must not hold a redraw back
            // for good: `can_draw_now` gives up on it after a quarter of a second.
            self.frame_pending_since
                .filter(|_| self.dirty)
                .map(|since| since + FRAME_CALLBACK_PATIENCE + Duration::from_millis(10)),
        ];
        for deadline in deadlines.into_iter().flatten() {
            timeout = timeout.min(until(deadline));
        }
        // Reminders have their own wall-clock timer; without one, look regularly.
        if self.reminder_timer.is_none() && self.next_reminder.is_some() {
            timeout = timeout.min(REMINDER_CHECK_INTERVAL.as_millis() as i32);
        }
        let timeout = self.key_repeater.poll_timeout_ms(timeout);
        let timeout = self.nav_repeater.poll_timeout_ms(timeout);
        if timeout == NEVER {
            -1
        } else {
            timeout
        }
    }
}

/// The reminders due at `now`, and when the next one comes due. A reminder is due from its
/// lead time before the event until five minutes after the event started (later, e.g. after
/// the app was closed, it is skipped).
pub(crate) fn due_reminders(
    events: &[CalendarEvent],
    default_minutes: i64,
    now: chrono::DateTime<Utc>,
) -> (Vec<&CalendarEvent>, Option<chrono::DateTime<Utc>>) {
    let mut due = Vec::new();
    let mut next: Option<chrono::DateTime<Utc>> = None;
    for ev in events {
        let Some(at) = ev.reminder_at(default_minutes) else {
            continue;
        };
        if now < at {
            next = Some(next.map_or(at, |n| n.min(at)));
        } else if now <= ev.start_at + chrono::Duration::minutes(5) {
            due.push(ev);
        }
    }
    (due, next)
}

/// "24.12.2026", "24.12.26" or "2026-12-24".
pub(crate) fn parse_local_date(raw: &str) -> Option<NaiveDate> {
    let raw = raw.trim();
    // `%Y` would read the "26" of "24.12.26" as the year 26.
    let short_year = raw.rsplit('.').next().is_some_and(|y| y.len() == 2) && raw.contains('.');
    let fmt = if short_year {
        "%d.%m.%y"
    } else if raw.contains('-') {
        "%Y-%m-%d"
    } else {
        "%d.%m.%Y"
    };
    NaiveDate::parse_from_str(raw, fmt).ok()
}

/// A date and time as the user's language writes it in a text field ("24.12.2026 08:00",
/// "2026-12-24 08:00"); `parse_local_datetime` reads it back.
pub(crate) fn datetime_field_text(ndt: NaiveDateTime) -> String {
    format!(
        "{} {}",
        format_date(ndt.year(), ndt.month(), ndt.day()),
        ndt.format("%H:%M")
    )
}

/// "24.12.2026 08:00", "2026-12-24 08:00" or a bare date (midnight).
pub(crate) fn parse_local_datetime(raw: &str) -> Option<NaiveDateTime> {
    let raw = raw.trim();
    for fmt in ["%d.%m.%Y %H:%M", "%Y-%m-%d %H:%M", "%d.%m.%y %H:%M"] {
        if let Ok(dt) = NaiveDateTime::parse_from_str(raw, fmt) {
            return Some(dt);
        }
    }
    ["%d.%m.%Y", "%Y-%m-%d"]
        .iter()
        .find_map(|fmt| NaiveDate::parse_from_str(raw, fmt).ok())
        .and_then(|d| d.and_hms_opt(0, 0, 0))
}

/// Local wall-clock time → UTC, DST-safe. The old fallback treated times that are ambiguous
/// (autumn: 02:30 exists twice) or skipped (spring: 02:30 doesn't exist) as *UTC*, i.e. one or
/// two hours off. Ambiguous → the first occurrence; skipped → shifted past the gap.
pub(crate) fn local_to_utc(ndt: NaiveDateTime) -> chrono::DateTime<Utc> {
    use chrono::offset::LocalResult;
    match Local.from_local_datetime(&ndt) {
        LocalResult::Single(d) => d.with_timezone(&Utc),
        LocalResult::Ambiguous(first, _) => first.with_timezone(&Utc),
        LocalResult::None => Local
            .from_local_datetime(&(ndt + chrono::Duration::hours(1)))
            .earliest()
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(|| chrono::DateTime::from_naive_utc_and_offset(ndt, Utc)),
    }
}

pub(super) enum PickerResult {
    Picked(Vec<String>),
    Cancelled,
    Unavailable,
}

/// Shows the desktop's file dialog (see [`crate::picker`]) and returns the chosen files.
/// Blocks: call it off the UI thread.
pub(super) fn run_native_file_picker(title: &str, multiple: bool) -> PickerResult {
    match picker::pick(&picker::Request::Open { title, multiple }) {
        picker::Picked::Chosen(paths) => PickerResult::Picked(
            paths
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
        ),
        picker::Picked::Cancelled => PickerResult::Cancelled,
        picker::Picked::Unavailable => PickerResult::Unavailable,
    }
}

/// Whether a connection error is one the wizard explains with "check the server addresses"
/// (`wizard::explain_error`): then the server fields are opened. Looks at the raw error, not at
/// the translated explanation.
pub(crate) fn points_at_server_addresses(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    let auth_failed = lower.contains("authenticationfailed")
        || lower.contains("invalid credentials")
        || lower.contains("login failed")
        || lower.contains("authentication failed");
    !auth_failed
        && (lower.contains("timed out")
            || lower.contains("timeout")
            || lower.contains("lookup")
            || lower.contains("resolve")
            || lower.contains("name or service not known"))
}

/// Notification title and body of an event reminder.
pub(crate) fn reminder_text(ev: &CalendarEvent, now: chrono::DateTime<Utc>) -> (String, String) {
    let mins = ((ev.start_at - now).num_seconds().max(0) + 59) / 60;
    let summary = if ev.start_at <= now {
        tf("mail.app.notify.reminder_now", &[("title", &ev.title)])
    } else {
        let mins = usize::try_from(mins.max(1)).unwrap_or(1);
        tnf("mail.app.notify.reminder_in", mins, &[("title", &ev.title)])
    };
    let start = ev.start_at.with_timezone(&Local);
    let end = ev.end_at.with_timezone(&Local);
    let mut body = format!(
        "{}–{}",
        format_time(start.hour(), start.minute()),
        format_time(end.hour(), end.minute())
    );
    if !ev.location.trim().is_empty() {
        body.push_str(&format!(" · {}", ev.location.trim()));
    }
    if ev.meeting_url.is_some() {
        body.push_str(" · ");
        body.push_str(&t("mail.app.notify.online_meeting"));
    }
    (summary, body)
}

pub(crate) fn compose_autosave_path() -> PathBuf {
    AppConfig::default_data_dir().join("compose-autosave.json")
}

/// Throttle failed attempts as well, but never mark the failed snapshot as
/// saved. The next interval has to retry even if the user stopped typing.
fn autosave_if_changed(
    state: &mut Option<(Instant, Option<u64>)>,
    hash: u64,
    save: impl FnOnce() -> std::io::Result<()>,
) -> std::io::Result<()> {
    let unchanged = state.is_some_and(|(_, prev)| prev == Some(hash));
    let result = if unchanged { Ok(()) } else { save() };
    *state = Some((Instant::now(), result.is_ok().then_some(hash)));
    result
}

/// Private (0600), atomically replaced snapshot of the open compose window.
pub(super) fn write_compose_autosave(draft: &OutgoingDraft) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let path = compose_autosave_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    let json = serde_json::to_vec(draft).map_err(std::io::Error::other)?;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(&json)?;
    f.sync_all()?;
    std::fs::rename(tmp, path)
}

pub(crate) fn read_compose_autosave() -> Option<OutgoingDraft> {
    let raw = std::fs::read(compose_autosave_path()).ok()?;
    serde_json::from_slice::<OutgoingDraft>(&raw)
        .ok()
        .filter(OutgoingDraft::has_content)
}

/// The mail that the quick reply field below `msg` sends.
pub(super) fn quick_reply_draft(
    msg: &Message,
    body: String,
    encrypt: bool,
    reply_to: Option<String>,
) -> OutgoingDraft {
    OutgoingDraft {
        account_id: msg.account_id.clone(),
        to: msg.reply_addresses(),
        subject: vexel_mail_core::model::reply_subject(&msg.subject),
        body_text: body,
        in_reply_to: Some(msg.id.clone()),
        reply_to,
        sign: encrypt,
        encrypt,
        ..Default::default()
    }
}

/// The saved draft `id` with everything it was written with, to continue it in compose, and how
/// many of its attachments are not on this computer. If some are missing, the new version does
/// not replace the old one (no `draft_id`): they would be gone with it.
pub(super) fn continued_draft(
    store: &MailStore,
    id: &str,
) -> vexel_mail_core::Result<Option<(OutgoingDraft, Option<usize>)>> {
    let Some((mut draft, attached)) = store.saved_draft_with_attachment_count(id)? else {
        return Ok(None);
    };
    draft
        .attachments
        .retain(|p| std::path::Path::new(p).is_file());
    let missing = attached.map(|total| total.saturating_sub(draft.attachments.len()));
    if missing != Some(0) {
        draft.draft_id = None;
    }
    Ok(Some((draft, missing)))
}

/// Hands a mail over from the outbox to compose: it leaves the outbox only once `save` has
/// written it to the autosave. `false` if it is not waiting there any more (sent or deleted
/// meanwhile) and must not be opened.
pub(super) fn take_from_outbox(
    store: &MailStore,
    id: &str,
    save: impl FnOnce() -> std::io::Result<()>,
) -> bool {
    if !store.outbox_claim(id, OUTBOX_CLAIM_LEASE).unwrap_or(false) {
        return false;
    }
    let _ = match save() {
        Ok(()) => store.outbox_remove(id),
        Err(err) => {
            warn!(error = %err, "compose autosave failed; the mail stays in the outbox too");
            store.outbox_release(id)
        }
    };
    true
}

pub(super) fn remove_compose_autosave() -> std::io::Result<()> {
    match std::fs::remove_file(compose_autosave_path()) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// Writes the browser preview to a fresh, private (0600) file in `$XDG_RUNTIME_DIR` (a 0700
/// tmpfs) instead of a fixed name in the world-writable /tmp, where other local users could
/// read it or pre-create it as a symlink.
pub(super) fn write_private_preview(html: &str) -> std::io::Result<PathBuf> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join("vexel-mail");
    std::fs::create_dir_all(&dir)?;
    // Previews are one-shot: remove the earlier ones.
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            let _ = std::fs::remove_file(e.path());
        }
    }
    let path = dir.join(format!("preview-{}.html", uuid::Uuid::new_v4().simple()));
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    f.write_all(html.as_bytes())?;
    Ok(path)
}

/// Events of calendars the user has not hidden.
pub(crate) fn visible_events<'a>(
    events: &'a [CalendarEvent],
    hidden: &'a HashSet<String>,
) -> impl Iterator<Item = &'a CalendarEvent> {
    events.iter().filter(|e| !hidden.contains(&e.account_id))
}

/// `selected` while it is a visible event. When it is gone, its neighbour in `before` (the
/// events as they were listed until now); without a selection, what is on now or comes next.
fn kept_event_selection(
    selected: Option<String>,
    before: &[CalendarEvent],
    events: &[CalendarEvent],
    hidden: &HashSet<String>,
    now: chrono::DateTime<Utc>,
) -> Option<String> {
    let visible: HashSet<&str> = visible_events(events, hidden)
        .map(|e| e.id.as_str())
        .collect();
    let old_place = match selected {
        Some(id) if visible.contains(id.as_str()) => return Some(id),
        Some(id) => before.iter().position(|e| e.id == id),
        None => None,
    };
    let neighbour = old_place.and_then(|at| {
        let after = before[at..].iter();
        let mut near = after.chain(before[..at].iter().rev());
        near.find(|e| visible.contains(e.id.as_str()))
    });
    neighbour
        .or_else(|| visible_events(events, hidden).find(|e| e.end_at > now))
        .or_else(|| visible_events(events, hidden).last())
        .map(|e| e.id.clone())
}

/// End of an event with times. Without a date of its own (`one_day`), 00:00 is the end of the
/// day, not its beginning.
fn event_end(end_date: NaiveDate, one_day: bool, time: NaiveTime) -> NaiveDateTime {
    let end = end_date.and_time(time);
    if one_day && time == NaiveTime::MIN {
        end + chrono::Duration::days(1)
    } else {
        end
    }
}

/// See [`MailApp::is_remote_images_allowed`].
fn remote_images_allowed(
    msg: &Message,
    allowed_messages: &HashSet<String>,
    allowed_senders: &[String],
    folders: &[Folder],
) -> bool {
    if allowed_messages.contains(&msg.id) {
        return true;
    }
    let in_spam = folders
        .iter()
        .any(|f| f.id == msg.folder_id && f.role == FolderRole::Spam);
    !in_spam && image_sender_listed(allowed_senders, &msg.sender_email)
}

#[cfg(test)]
mod tests;
