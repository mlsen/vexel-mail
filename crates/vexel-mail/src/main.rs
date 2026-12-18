mod theme;
mod ui;

use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use clap::Parser;
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    delegate_compositor, delegate_keyboard, delegate_output, delegate_pointer, delegate_registry,
    delegate_seat, delegate_shm, delegate_xdg_shell, delegate_xdg_window,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers},
        pointer::{PointerEvent, PointerEventKind, PointerHandler},
        Capability, SeatHandler, SeatState,
    },
    shell::{
        xdg::{
            window::{Window, WindowConfigure, WindowDecorations, WindowHandler},
            XdgShell,
        },
        WaylandSurface,
    },
    shm::{slot::SlotPool, Shm, ShmHandler},
};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;
use vexel_mail_core::{
    seed_demo_data_if_empty, Account, AppConfig, Folder, FolderRole, FolderSelection, ListFilter,
    MailStore, MailboxCounts, Message, OutgoingDraft,
};
use vexel_protocol::Theme;
use vexel_ui::{
    AppearanceWatcher, Canvas, FractionalScaleHandler, FractionalScaling, InputKey, SurfaceScale,
    TextEngine, TextInput, TextInputEvent,
};
use wayland_client::{
    globals::registry_queue_init,
    protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface},
    Connection, QueueHandle,
};

use crate::theme::{next_builtin_theme, resolve_initial_theme};
use crate::ui::{ComposeState, FocusTarget, MailRenderInput, MailRenderer, UiHit};

const BTN_LEFT: u32 = 0x110;

#[derive(Debug, Parser)]
#[command(
    name = "vexel-mail",
    about = "VEXEL Mail — Lightweight Wayland Mail Client (IMAP, Exchange 365, On-Prem EWS)"
)]
struct Cli {
    /// Theme override when running standalone (frappe, macchiato, mocha, latte)
    #[arg(long)]
    theme: Option<String>,

    /// Path to SQLite cache database (defaults to ~/.local/share/vexel-mail/cache.db)
    #[arg(long)]
    db: Option<PathBuf>,

    /// Start in compact density mode
    #[arg(long)]
    compact: bool,
}

struct MailApp {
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
    width: u32,
    height: u32,
    scale: SurfaceScale,
    configured: bool,
    dirty: bool,
    exit: bool,
    frame_pending_since: Option<Instant>,

    theme: Theme,
    follow_wm_theme: bool,
    appearance: AppearanceWatcher,

    store: MailStore,
    accounts: Vec<Account>,
    folders: Vec<Folder>,
    counts: MailboxCounts,
    selection: FolderSelection,
    filter: ListFilter,
    messages: Vec<Message>,
    selected_id: Option<String>,
    compact: bool,

    search_input: TextInput,
    quick_reply_input: TextInput,
    compose: ComposeState,
    focus: FocusTarget,

    list_scroll: f32,
    reader_scroll: f32,
    status_msg: String,
    status_until: Option<Instant>,
    last_title: String,

    text_engine: TextEngine,
    renderer: MailRenderer,
    canvas: Option<Canvas>,
    shm_argb: Vec<u8>,

    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    modifiers: Modifiers,
    pointer_pos: (f32, f32),
}

impl MailApp {
    fn set_status(&mut self, msg: impl Into<String>) {
        self.status_msg = msg.into();
        self.status_until = Some(Instant::now() + Duration::from_secs(4));
        self.dirty = true;
    }

    fn reload_from_store(&mut self) {
        self.accounts = self.store.list_accounts().unwrap_or_default();
        self.folders = self.store.list_folders().unwrap_or_default();
        self.counts = self.store.counts().unwrap_or_default();
        self.messages = self
            .store
            .query_messages(&self.selection, self.filter, self.search_input.text())
            .unwrap_or_default();

        let still_exists = self
            .selected_id
            .as_deref()
            .is_some_and(|id| self.messages.iter().any(|m| m.id == id));
        if !still_exists {
            self.selected_id = self.messages.first().map(|m| m.id.clone());
            self.reader_scroll = 0.0;
        }
        self.dirty = true;
    }

    fn selected_message(&self) -> Option<&Message> {
        self.selected_id
            .as_deref()
            .and_then(|id| self.messages.iter().find(|m| m.id == id))
            .or_else(|| self.messages.first())
    }

    fn select_message_by_id(&mut self, id: String) {
        if self.selected_id.as_deref() != Some(id.as_str()) {
            self.reader_scroll = 0.0;
        }
        if let Some(msg) = self.messages.iter().find(|m| m.id == id) {
            if msg.unread {
                let _ = self.store.set_unread(&id, false);
            }
        }
        self.selected_id = Some(id);
        self.reload_from_store();
    }

    fn step_selection(&mut self, delta: isize) {
        if self.messages.is_empty() {
            return;
        }
        let cur = self
            .selected_id
            .as_deref()
            .and_then(|id| self.messages.iter().position(|m| m.id == id))
            .unwrap_or(0);
        let next = (cur as isize + delta).clamp(0, (self.messages.len() - 1) as isize) as usize;
        let id = self.messages[next].id.clone();
        self.select_message_by_id(id);
    }

    fn send_quick_reply(&mut self) {
        let body = self.quick_reply_input.text().trim().to_string();
        if body.is_empty() {
            return;
        }
        let Some(msg) = self.selected_message().cloned() else {
            return;
        };
        let subject = if msg.subject.starts_with("Re:") {
            msg.subject.clone()
        } else {
            format!("Re: {}", msg.subject)
        };
        let draft = OutgoingDraft {
            account_id: msg.account_id.clone(),
            to: vec![msg.sender_email.clone()],
            cc: vec![],
            subject,
            body_text: body,
            in_reply_to: Some(msg.id.clone()),
        };
        match self.store.record_sent_draft(&draft) {
            Ok(_) => {
                self.quick_reply_input.clear();
                self.focus = FocusTarget::None;
                self.reload_from_store();
                self.set_status(format!(
                    "Antwort an {} gespeichert (Gesendet)",
                    msg.sender_name
                ));
            }
            Err(err) => {
                self.set_status(format!("Fehler beim Speichern: {err}"));
            }
        }
    }

    fn send_compose(&mut self) {
        let to_raw = self.compose.to.text().trim().to_string();
        if to_raw.is_empty() {
            self.set_status("Bitte mindestens einen Empfänger angeben");
            self.focus = FocusTarget::ComposeTo;
            return;
        }
        let recipients: Vec<String> = to_raw
            .split([',', ';'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
        let draft = OutgoingDraft {
            account_id: self.compose.account_id.clone(),
            to: recipients,
            cc: vec![],
            subject: self.compose.subject.text().to_string(),
            body_text: self.compose.body.text().to_string(),
            in_reply_to: self.compose.in_reply_to.clone(),
        };
        match self.store.record_sent_draft(&draft) {
            Ok(_) => {
                self.compose.open = false;
                self.focus = FocusTarget::None;
                self.reload_from_store();
                self.set_status("Nachricht gespeichert (Ordner Gesendet)");
            }
            Err(err) => {
                self.set_status(format!("Fehler beim Senden: {err}"));
            }
        }
    }

    fn open_compose_new(&mut self) {
        let acc = self.accounts.first().cloned();
        self.compose.open_new(acc.as_ref());
        self.focus = FocusTarget::ComposeTo;
        self.dirty = true;
    }

    fn open_compose_reply(&mut self) {
        let Some(msg) = self.selected_message().cloned() else {
            return;
        };
        let acc = self
            .accounts
            .iter()
            .find(|a| a.id == msg.account_id)
            .or_else(|| self.accounts.first())
            .cloned();
        self.compose.open_reply(&msg, acc.as_ref());
        self.focus = FocusTarget::ComposeBody;
        self.dirty = true;
    }

    fn handle_hit(&mut self, hit: UiHit) {
        match hit {
            UiHit::ComposeBtn => self.open_compose_new(),
            UiHit::SyncBtn => {
                self.reload_from_store();
                self.set_status("Lokaler Cache synchronisiert · bereit für IMAP/M365-Backends");
            }
            UiHit::SearchBox => {
                self.focus = FocusTarget::Search;
                self.dirty = true;
            }
            UiHit::ToggleDensity => {
                self.compact = !self.compact;
                self.dirty = true;
            }
            UiHit::CycleTheme => {
                self.follow_wm_theme = false;
                self.theme = next_builtin_theme(&self.theme.meta.id);
                self.set_status(format!("Theme: {}", self.theme.meta.name));
            }
            UiHit::SelectFolder(sel) => {
                self.selection = sel;
                self.list_scroll = 0.0;
                self.reader_scroll = 0.0;
                self.focus = FocusTarget::None;
                self.reload_from_store();
            }
            UiHit::SetFilter(flt) => {
                self.filter = flt;
                self.list_scroll = 0.0;
                self.reload_from_store();
            }
            UiHit::SelectMessage(id) => {
                self.focus = FocusTarget::None;
                self.select_message_by_id(id);
            }
            UiHit::ReplyBtn => self.open_compose_reply(),
            UiHit::FlagBtn => {
                if let Some(id) = self.selected_message().map(|m| m.id.clone()) {
                    if let Ok(flagged) = self.store.toggle_flagged(&id) {
                        self.reload_from_store();
                        self.set_status(if flagged {
                            "Nachricht markiert"
                        } else {
                            "Markierung entfernt"
                        });
                    }
                }
            }
            UiHit::ToggleUnreadBtn => {
                if let Some(msg) = self.selected_message().cloned() {
                    let next = !msg.unread;
                    if self.store.set_unread(&msg.id, next).is_ok() {
                        self.reload_from_store();
                        self.set_status(if next {
                            "Als ungelesen markiert"
                        } else {
                            "Als gelesen markiert"
                        });
                    }
                }
            }
            UiHit::ArchiveBtn => {
                if let Some(id) = self.selected_message().map(|m| m.id.clone()) {
                    if self
                        .store
                        .move_message_to_role(&id, FolderRole::Archive)
                        .is_ok()
                    {
                        self.reload_from_store();
                        self.set_status("Nachricht archiviert");
                    }
                }
            }
            UiHit::DeleteBtn => {
                if let Some(id) = self.selected_message().map(|m| m.id.clone()) {
                    if self
                        .store
                        .move_message_to_role(&id, FolderRole::Trash)
                        .is_ok()
                    {
                        self.reload_from_store();
                        self.set_status("In den Papierkorb verschoben");
                    }
                }
            }
            UiHit::QuickReplyBox => {
                self.focus = FocusTarget::QuickReply;
                self.dirty = true;
            }
            UiHit::QuickReplySend => self.send_quick_reply(),
            UiHit::ComposeClose | UiHit::ComposeDiscard => {
                self.compose.open = false;
                self.focus = FocusTarget::None;
                self.dirty = true;
            }
            UiHit::ComposeFieldTo => {
                self.focus = FocusTarget::ComposeTo;
                self.dirty = true;
            }
            UiHit::ComposeFieldSubject => {
                self.focus = FocusTarget::ComposeSubject;
                self.dirty = true;
            }
            UiHit::ComposeFieldBody => {
                self.focus = FocusTarget::ComposeBody;
                self.dirty = true;
            }
            UiHit::ComposeSend => self.send_compose(),
        }
    }

    fn update_title(&mut self) {
        let title = format!(
            "VEXEL Mail — {}",
            self.selection.title(&self.accounts, &self.folders)
        );
        if title != self.last_title {
            self.window.set_title(&title);
            self.last_title = title;
        }
    }

    fn sync_theme_from_wm(&mut self) {
        if !self.follow_wm_theme {
            return;
        }
        if let Some(t) = vexel_ui::query_wm_theme() {
            self.theme = t;
            self.dirty = true;
        }
    }

    fn can_draw_now(&self) -> bool {
        if !self.configured {
            return false;
        }
        match self.frame_pending_since {
            None => true,
            Some(t) => t.elapsed() > Duration::from_millis(250),
        }
    }

    fn draw(&mut self, qh: &QueueHandle<Self>) {
        if !self.configured {
            return;
        }
        let scale = self.scale.factor() as f32;
        let (phys_w, phys_h) = self.scale.buffer_size(self.width, self.height);
        let stride = (phys_w * 4) as i32;
        let byte_len = (phys_w * phys_h * 4) as usize;

        if self.pool.len() < byte_len * 2 {
            let _ = self.pool.resize(byte_len * 2);
        }

        let (buffer, shm_canvas) = match self.pool.create_buffer(
            phys_w as i32,
            phys_h as i32,
            stride,
            wl_shm::Format::Argb8888,
        ) {
            Ok(pair) => pair,
            Err(err) => {
                warn!(error = ?err, "failed to allocate wl_shm buffer");
                return;
            }
        };

        let need_new_canvas = self
            .canvas
            .as_ref()
            .is_none_or(|c| c.width() != phys_w || c.height() != phys_h);
        if need_new_canvas {
            self.canvas = Canvas::new(phys_w, phys_h);
            self.shm_argb.resize(byte_len, 0);
        }

        if let Some(ref mut canvas) = self.canvas {
            let render_in = MailRenderInput {
                theme: &self.theme,
                accounts: &self.accounts,
                folders: &self.folders,
                counts: &self.counts,
                selection: &self.selection,
                filter: self.filter,
                messages: &self.messages,
                selected_id: self.selected_id.as_deref(),
                compact: self.compact,
                follow_wm_theme: self.follow_wm_theme,
                status_msg: &self.status_msg,
                list_scroll: self.list_scroll,
                reader_scroll: self.reader_scroll,
                focus: self.focus,
                pointer_pos: self.pointer_pos,
            };
            self.renderer.render(
                canvas,
                &mut self.text_engine,
                &render_in,
                &mut self.search_input,
                &mut self.quick_reply_input,
                &mut self.compose,
                scale,
            );
            canvas.write_wl_shm_argb8888(&mut self.shm_argb);
            let copy_len = shm_canvas.len().min(self.shm_argb.len());
            shm_canvas[..copy_len].copy_from_slice(&self.shm_argb[..copy_len]);
        }

        let surface = self.window.wl_surface();
        self.scale.apply(surface, self.width, self.height);
        surface.damage_buffer(0, 0, phys_w as i32, phys_h as i32);
        surface.frame(qh, surface.clone());
        if let Err(err) = buffer.attach_to(surface) {
            warn!(error = ?err, "failed to attach buffer");
            return;
        }
        surface.commit();
        self.frame_pending_since = Some(Instant::now());
        self.dirty = false;
    }

    fn poll_timeout_ms(&self) -> i32 {
        let mut timeout = self.appearance.max_sleep_ms().unwrap_or(5_000);
        if let Some(until) = self.status_until {
            let rem = until.saturating_duration_since(Instant::now()).as_millis() as i32;
            timeout = timeout.min(rem.max(16));
        }
        timeout
    }
}

fn keysym_to_input_key(keysym: Keysym, utf8: Option<&str>) -> InputKey {
    match keysym {
        Keysym::Left => InputKey::Left,
        Keysym::Right => InputKey::Right,
        Keysym::Home => InputKey::Home,
        Keysym::End => InputKey::End,
        Keysym::BackSpace => InputKey::BackSpace,
        Keysym::Delete => InputKey::Delete,
        Keysym::Return | Keysym::KP_Enter => InputKey::Return,
        Keysym::Escape => InputKey::Escape,
        Keysym::Tab => InputKey::Tab,
        _ => utf8
            .and_then(|s| s.chars().next())
            .filter(|c| !c.is_control())
            .map(InputKey::Char)
            .unwrap_or(InputKey::Other),
    }
}

impl CompositorHandler for MailApp {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        new_factor: i32,
    ) {
        if self.scale.set_integer_scale(new_factor) {
            self.dirty = true;
        }
    }

    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }

    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {
        self.frame_pending_since = None;
    }

    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl FractionalScaleHandler for MailApp {
    fn fractional_scale_changed(&mut self, _surface: &wl_surface::WlSurface, _scale: f64) {
        self.dirty = true;
    }
}

impl OutputHandler for MailApp {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl WindowHandler for MailApp {
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window) {
        self.exit = true;
    }

    fn configure(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        _: &Window,
        configure: WindowConfigure,
        _: u32,
    ) {
        let was_configured = self.configured;
        self.width = configure
            .new_size
            .0
            .map(|v| v.get())
            .unwrap_or(self.width)
            .max(680);
        self.height = configure
            .new_size
            .1
            .map(|v| v.get())
            .unwrap_or(self.height)
            .max(420);
        self.configured = true;
        self.dirty = true;
        if !was_configured {
            self.draw(qh);
        }
    }
}

impl SeatHandler for MailApp {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }
    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        cap: Capability,
    ) {
        if cap == Capability::Keyboard && self.keyboard.is_none() {
            self.keyboard = self.seat_state.get_keyboard(qh, &seat, None).ok();
        }
        if cap == Capability::Pointer && self.pointer.is_none() {
            self.pointer = self.seat_state.get_pointer(qh, &seat).ok();
        }
    }
    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: wl_seat::WlSeat,
        cap: Capability,
    ) {
        if cap == Capability::Keyboard {
            if let Some(kb) = self.keyboard.take() {
                kb.release();
            }
        }
        if cap == Capability::Pointer {
            if let Some(ptr) = self.pointer.take() {
                ptr.release();
            }
        }
    }
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl KeyboardHandler for MailApp {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
    }

    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
    ) {
    }

    fn press_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        let ctrl = self.modifiers.ctrl;
        let shift = self.modifiers.shift;
        let alt = self.modifiers.alt;

        if ctrl && matches!(event.keysym, Keysym::q | Keysym::Q) {
            self.exit = true;
            return;
        }

        // Compose modal keyboard handling
        if self.compose.open {
            if event.keysym == Keysym::Escape {
                self.compose.open = false;
                self.focus = FocusTarget::None;
                self.dirty = true;
                return;
            }
            if event.keysym == Keysym::Tab {
                self.focus = match self.focus {
                    FocusTarget::ComposeTo => FocusTarget::ComposeSubject,
                    FocusTarget::ComposeSubject => FocusTarget::ComposeBody,
                    _ => FocusTarget::ComposeTo,
                };
                self.dirty = true;
                return;
            }
            let key = keysym_to_input_key(event.keysym, event.utf8.as_deref());
            let target = match self.focus {
                FocusTarget::ComposeSubject => &mut self.compose.subject,
                FocusTarget::ComposeBody => &mut self.compose.body,
                _ => &mut self.compose.to,
            };
            match target.handle_key(key, event.utf8.as_deref(), ctrl, shift, alt) {
                TextInputEvent::Submitted => {
                    if self.focus == FocusTarget::ComposeBody || ctrl {
                        self.send_compose();
                    } else if self.focus == FocusTarget::ComposeTo {
                        self.focus = FocusTarget::ComposeSubject;
                    } else {
                        self.focus = FocusTarget::ComposeBody;
                    }
                }
                TextInputEvent::Cancelled => {
                    self.compose.open = false;
                    self.focus = FocusTarget::None;
                }
                TextInputEvent::Changed | TextInputEvent::Moved => {}
                TextInputEvent::Ignored => {}
            }
            self.dirty = true;
            return;
        }

        // Search input focus
        if self.focus == FocusTarget::Search {
            let key = keysym_to_input_key(event.keysym, event.utf8.as_deref());
            match self
                .search_input
                .handle_key(key, event.utf8.as_deref(), ctrl, shift, alt)
            {
                TextInputEvent::Changed => {
                    self.list_scroll = 0.0;
                    self.reload_from_store();
                }
                TextInputEvent::Cancelled => {
                    self.search_input.clear();
                    self.focus = FocusTarget::None;
                    self.reload_from_store();
                }
                TextInputEvent::Submitted => {
                    self.focus = FocusTarget::None;
                    self.dirty = true;
                }
                TextInputEvent::Moved => {
                    self.dirty = true;
                }
                TextInputEvent::Ignored => {}
            }
            return;
        }

        // Quick Reply input focus
        if self.focus == FocusTarget::QuickReply {
            let key = keysym_to_input_key(event.keysym, event.utf8.as_deref());
            match self
                .quick_reply_input
                .handle_key(key, event.utf8.as_deref(), ctrl, shift, alt)
            {
                TextInputEvent::Submitted => self.send_quick_reply(),
                TextInputEvent::Cancelled => {
                    self.focus = FocusTarget::None;
                    self.dirty = true;
                }
                TextInputEvent::Changed | TextInputEvent::Moved => {
                    self.dirty = true;
                }
                TextInputEvent::Ignored => {}
            }
            return;
        }

        // Global power-user shortcuts when no text input is focused
        match event.keysym {
            Keysym::j | Keysym::Down => self.step_selection(1),
            Keysym::k | Keysym::Up => self.step_selection(-1),
            Keysym::slash => {
                self.focus = FocusTarget::Search;
                self.dirty = true;
            }
            Keysym::c => self.open_compose_new(),
            Keysym::r => self.open_compose_reply(),
            Keysym::s => self.handle_hit(UiHit::FlagBtn),
            Keysym::u => self.handle_hit(UiHit::ToggleUnreadBtn),
            Keysym::e => self.handle_hit(UiHit::ArchiveBtn),
            Keysym::t if alt => self.handle_hit(UiHit::CycleTheme),
            Keysym::F5 => self.handle_hit(UiHit::SyncBtn),
            _ => {}
        }
    }

    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        _: KeyEvent,
    ) {
    }

    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        modifiers: Modifiers,
        _: u32,
    ) {
        self.modifiers = modifiers;
    }
}

impl PointerHandler for MailApp {
    fn pointer_frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        let bs = self.scale.factor() as f32;
        for event in events {
            let px = (event.position.0 as f32) * bs;
            let py = (event.position.1 as f32) * bs;
            match event.kind {
                PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                    self.pointer_pos = (px, py);
                    self.dirty = true;
                }
                PointerEventKind::Leave { .. } => {
                    self.pointer_pos = (-1.0, -1.0);
                    self.dirty = true;
                }
                PointerEventKind::Press {
                    button: BTN_LEFT, ..
                } => {
                    self.pointer_pos = (px, py);
                    if let Some(hit) = self.renderer.hit_test(px, py) {
                        self.handle_hit(hit);
                    } else if !self.compose.open {
                        self.focus = FocusTarget::None;
                        self.dirty = true;
                    }
                }
                PointerEventKind::Axis { vertical, .. } => {
                    let delta = if vertical.discrete != 0 {
                        (vertical.discrete as f32) * 42.0 * bs
                    } else {
                        (vertical.absolute as f32) * 2.2 * bs
                    };
                    if self.renderer.list_viewport.contains(px, py) {
                        self.list_scroll =
                            (self.list_scroll + delta).clamp(0.0, self.renderer.list_max_scroll);
                        self.dirty = true;
                    } else if self.renderer.reader_viewport.contains(px, py) {
                        self.reader_scroll = (self.reader_scroll + delta)
                            .clamp(0.0, self.renderer.reader_max_scroll);
                        self.dirty = true;
                    }
                }
                _ => {}
            }
        }
    }
}

impl ShmHandler for MailApp {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

delegate_compositor!(MailApp);
vexel_ui::delegate_fractional_scale!(MailApp);
delegate_output!(MailApp);
delegate_shm!(MailApp);
delegate_seat!(MailApp);
delegate_keyboard!(MailApp);
delegate_pointer!(MailApp);
delegate_xdg_shell!(MailApp);
delegate_xdg_window!(MailApp);
delegate_registry!(MailApp);

impl ProvidesRegistryState for MailApp {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}

fn main() {
    vexel_ui::mem::tune_allocator();
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    let cfg = AppConfig::load_or_default();
    let db_path = cli.db.unwrap_or_else(|| cfg.resolved_db_path());

    let store = MailStore::open(&db_path).unwrap_or_else(|e| {
        error!(error = %e, path = %db_path.display(), "failed to open SQLite cache");
        std::process::exit(1);
    });
    if let Ok(true) = seed_demo_data_if_empty(&store) {
        info!(path = %db_path.display(), "seeded demo accounts & messages into SQLite cache");
    }

    let (theme, follow_wm_theme) =
        resolve_initial_theme(cli.theme.as_deref(), cfg.theme.as_deref());
    let compact = cli.compact || cfg.density.eq_ignore_ascii_case("compact");

    let conn = Connection::connect_to_env().unwrap_or_else(|e| {
        error!(error = %e, "failed to connect to WAYLAND_DISPLAY");
        std::process::exit(1);
    });
    let (globals, mut event_queue) = registry_queue_init(&conn).unwrap_or_else(|e| {
        error!(error = %e, "failed to initialize Wayland registry");
        std::process::exit(1);
    });
    let qh = event_queue.handle();

    let compositor_state = CompositorState::bind(&globals, &qh).expect("wl_compositor unavailable");
    let xdg_shell = XdgShell::bind(&globals, &qh).expect("xdg_wm_base unavailable");
    let shm = Shm::bind(&globals, &qh).expect("wl_shm unavailable");

    let init_w: u32 = 1220;
    let init_h: u32 = 740;
    let surface = compositor_state.create_surface(&qh);
    let scale = FractionalScaling::bind(&globals, &qh).surface(&surface, &qh);
    let window = xdg_shell.create_window(surface, WindowDecorations::RequestServer, &qh);
    window.set_title("VEXEL Mail");
    window.set_app_id("vexel-mail");
    window.set_min_size(Some((680, 420)));
    window.commit();

    let pool = SlotPool::new((init_w * init_h * 4 * 2) as usize, &shm)
        .expect("failed to allocate initial wl_shm pool");

    let mut search_input = TextInput::new();
    search_input.focused = false;
    let mut quick_reply_input = TextInput::new();
    quick_reply_input.focused = false;

    let mut app = MailApp {
        registry_state: RegistryState::new(&globals),
        compositor_state,
        output_state: OutputState::new(&globals, &qh),
        seat_state: SeatState::new(&globals, &qh),
        shm,
        xdg_shell,
        window,
        pool,
        width: init_w,
        height: init_h,
        scale,
        configured: false,
        dirty: true,
        exit: false,
        frame_pending_since: None,
        theme,
        follow_wm_theme,
        appearance: AppearanceWatcher::new(),
        store,
        accounts: Vec::new(),
        folders: Vec::new(),
        counts: MailboxCounts::default(),
        selection: FolderSelection::UnifiedInbox,
        filter: ListFilter::All,
        messages: Vec::new(),
        selected_id: None,
        compact,
        search_input,
        quick_reply_input,
        compose: ComposeState::new(),
        focus: FocusTarget::None,
        list_scroll: 0.0,
        reader_scroll: 0.0,
        status_msg: String::new(),
        status_until: None,
        last_title: "VEXEL Mail".into(),
        text_engine: TextEngine::new(),
        renderer: MailRenderer::new(),
        canvas: None,
        shm_argb: Vec::new(),
        pointer: None,
        keyboard: None,
        modifiers: Modifiers::default(),
        pointer_pos: (-1.0, -1.0),
    };

    app.reload_from_store();

    if let Err(err) = event_queue.roundtrip(&mut app) {
        error!(error = %err, "initial Wayland roundtrip failed");
        std::process::exit(1);
    }

    info!(
        accounts = app.accounts.len(),
        messages = app.messages.len(),
        theme = %app.theme.meta.id,
        follow_wm_theme = app.follow_wm_theme,
        "vexel-mail ready"
    );

    while !app.exit {
        if let Err(err) = event_queue.dispatch_pending(&mut app) {
            error!(error = %err, "Wayland dispatch error");
            break;
        }
        if app.exit {
            break;
        }

        if let Some(until) = app.status_until {
            if Instant::now() >= until {
                app.status_msg.clear();
                app.status_until = None;
                app.dirty = true;
            }
        }

        if app.appearance.changed() {
            app.sync_theme_from_wm();
        }

        app.update_title();
        if app.dirty && app.can_draw_now() {
            app.draw(&qh);
        }

        if conn.flush().is_err() || app.exit {
            break;
        }

        if let Some(guard) = event_queue.prepare_read() {
            let wl_fd = guard.connection_fd().as_raw_fd();
            let mut pfds = [
                libc::pollfd {
                    fd: wl_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: app.appearance.fd().unwrap_or(-1),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let poll_ms = app.poll_timeout_ms();
            let ret = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, poll_ms) };
            let wl = pfds[0].revents;
            if ret > 0 {
                if (wl & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0 {
                    drop(guard);
                    break;
                }
                if (wl & libc::POLLIN) != 0 {
                    if guard.read().is_err() {
                        break;
                    }
                } else {
                    drop(guard);
                }
            } else {
                drop(guard);
            }
        }
    }
}
