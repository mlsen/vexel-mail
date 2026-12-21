use std::time::{Duration, Instant};

use smithay_client_toolkit::{
    activation::{ActivationHandler, RequestData},
    compositor::CompositorHandler,
    delegate_dispatch2, delegate_registry,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers, RawModifiers, RepeatInfo},
        pointer::{PointerEvent, PointerEventKind, PointerHandler},
        Capability, SeatHandler, SeatState,
    },
    shell::xdg::window::{Window, WindowConfigure, WindowHandler},
    shm::{Shm, ShmHandler},
};
use vexel_ui::{ui_layout_scale, FractionalScaleHandler};
use wayland_client::{
    protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_surface},
    Connection, QueueHandle,
};

use crate::ui::{pane_widths, FocusTarget, ReaderSelection, UiHit};
use crate::views::AppMode;

use super::input::is_repeatable_keysym;
use super::{MailApp, RepeatKey, SplitterDrag, BTN_LEFT, BTN_RIGHT};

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

impl ActivationHandler for MailApp {
    type RequestUdata = ();

    /// The window never asks for tokens of its own: it only uses the one a later start of the
    /// program hands over (see `poll_instance_requests`).
    fn new_token(&mut self, _token: String, _data: &RequestData<()>) {}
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
        self.key_repeater.clear();
        self.nav_repeater.clear();
        self.repeatable_key = None;
    }

    fn press_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        // Whether this key goes to a text field / dialog, decided BEFORE handling it: a
        // single-letter shortcut that opens compose (c, r, …) must not auto-repeat into the
        // freshly focused field, and holding `d`/`e` must never delete/archive a mail per repeat.
        let typing = self.any_modal_open() || self.focus != FocusTarget::None;
        self.handle_key_input(event.keysym, event.utf8.as_deref());
        let is_list_nav = self.focus == FocusTarget::None
            && !self.compose.open
            && !self.account_modal.open
            && matches!(
                event.keysym,
                Keysym::j | Keysym::k | Keysym::Down | Keysym::Up
            );
        let ctrl_nav_repeatable = self.modifiers.ctrl
            && !self.modifiers.alt
            && matches!(
                event.keysym,
                Keysym::Left
                    | Keysym::Right
                    | Keysym::Up
                    | Keysym::Down
                    | Keysym::BackSpace
                    | Keysym::Delete
            );
        self.repeatable_key = None;
        if is_list_nav && !self.modifiers.ctrl && !self.modifiers.alt {
            self.key_repeater.clear();
            self.nav_repeater.on_press(event.keysym);
            self.repeatable_key = Some(event.keysym);
        } else if typing
            && ((!self.modifiers.ctrl && !self.modifiers.alt) || ctrl_nav_repeatable)
            && is_repeatable_keysym(event.keysym)
        {
            self.nav_repeater.clear();
            self.repeatable_key = Some(event.keysym);
            self.key_repeater.on_press(RepeatKey {
                keysym: event.keysym,
                utf8: event.utf8,
            });
        } else {
            self.key_repeater.clear();
            self.nav_repeater.clear();
        }
    }

    /// A repeat the compositor sends itself (wl_keyboard v10, after a repeat rate of 0): it
    /// counts only for a key the app would have repeated on its own, never for `d` or `e`.
    fn repeat_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        if self.repeatable_key == Some(event.keysym) {
            self.handle_key_input(event.keysym, event.utf8.as_deref());
        }
    }

    /// The system's repeat rate and delay for typing; rate 0 turns the app's own repeating off
    /// (the compositor then repeats, or nothing does).
    fn update_repeat_info(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        info: RepeatInfo,
    ) {
        match info {
            RepeatInfo::Repeat { rate, delay } => {
                let rate = i32::try_from(rate.get()).unwrap_or(i32::MAX);
                let delay = i32::try_from(delay).unwrap_or(i32::MAX);
                self.key_repeater.set_repeat_info(rate, delay);
                self.nav_repeater = super::nav_repeater();
            }
            RepeatInfo::Disable => {
                self.key_repeater.set_repeat_info(0, 0);
                self.nav_repeater.set_repeat_info(0, 0);
            }
        }
    }

    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        self.key_repeater
            .on_release_if(|held| held.keysym == event.keysym);
        self.nav_repeater.on_release_if(|&sym| sym == event.keysym);
        if self.repeatable_key == Some(event.keysym) {
            self.repeatable_key = None;
        }
    }

    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        modifiers: Modifiers,
        _: RawModifiers,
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
                    if let Some(which) = self.splitter_drag {
                        let s = ui_layout_scale(bs);
                        let phys_w = self.width as f32 * bs;
                        // Store what the layout will actually draw, so the saved widths
                        // never lie outside what the window allows.
                        let (sb_w, list_w) = match which {
                            SplitterDrag::Sidebar => {
                                pane_widths(phys_w, s, Some(px / s), self.list_width)
                            }
                            SplitterDrag::List => {
                                let (sb_w, _) =
                                    pane_widths(phys_w, s, self.sidebar_width, self.list_width);
                                pane_widths(phys_w, s, self.sidebar_width, Some((px - sb_w) / s))
                            }
                        };
                        self.sidebar_width = Some((sb_w / s).round());
                        self.list_width = Some((list_w / s).round());
                        self.dirty = true;
                        continue;
                    }
                    if self.reader_dragging {
                        if let Some(pos) = self.renderer.reader_point_to_pos(
                            px,
                            py,
                            &mut self.text_engine,
                            &self.theme,
                        ) {
                            if let Some(sel) = self.reader_selection.as_mut() {
                                if sel.focus != pos {
                                    sel.focus = pos;
                                    self.dirty = true;
                                }
                            }
                        }
                        continue;
                    }
                    let next_hover = self.renderer.hit_test(px, py);
                    if next_hover != self.hovered_hit {
                        self.hovered_hit = next_hover;
                        self.dirty = true;
                    }
                }
                PointerEventKind::Leave { .. } => {
                    self.pointer_pos = (-1.0, -1.0);
                    self.reader_dragging = false;
                    if self.splitter_drag.take().is_some() {
                        self.save_pane_widths();
                    }
                    if self.hovered_hit.take().is_some() {
                        self.dirty = true;
                    }
                }
                PointerEventKind::Press {
                    button: BTN_RIGHT, ..
                } => {
                    self.pointer_pos = (px, py);
                    if !self.any_modal_open() && self.mode == AppMode::Mail {
                        if let Some(UiHit::SelectMessage(id)) = self.renderer.hit_test(px, py) {
                            self.open_message_context_menu(id, px, py);
                        } else if self.context_menu.open {
                            self.context_menu.close();
                            self.dirty = true;
                        }
                    }
                }
                PointerEventKind::Press {
                    button: BTN_LEFT, ..
                } => {
                    self.pointer_pos = (px, py);
                    if !self.any_modal_open()
                        && !self.context_menu.open
                        && self.mode == AppMode::Mail
                    {
                        if self.renderer.sidebar_splitter.contains(px, py) {
                            self.splitter_drag = Some(SplitterDrag::Sidebar);
                            continue;
                        }
                        if self.renderer.list_splitter.contains(px, py) {
                            self.splitter_drag = Some(SplitterDrag::List);
                            continue;
                        }
                    }
                    if let Some(hit) = self.renderer.hit_test(px, py) {
                        self.reader_dragging = false;
                        self.handle_hit(hit);
                    } else if !self.any_modal_open()
                        && self.mode == AppMode::Mail
                        && self.selected_message.is_some()
                        && self.renderer.reader_content_rect().contains(px, py)
                    {
                        self.focus = FocusTarget::None;
                        let now = Instant::now();
                        let clicks = match self.reader_last_click {
                            Some((t, (lx, ly), count))
                                if now.duration_since(t) <= Duration::from_millis(380)
                                    && (px - lx).hypot(py - ly) <= 8.0 * bs =>
                            {
                                (count % 3) + 1
                            }
                            _ => 1,
                        };
                        self.reader_last_click = Some((now, (px, py), clicks));
                        if let Some(pos) = self.renderer.reader_point_to_pos(
                            px,
                            py,
                            &mut self.text_engine,
                            &self.theme,
                        ) {
                            if clicks == 2 {
                                if let Some((a, b)) = self.renderer.reader_word_bounds(pos) {
                                    self.reader_selection = Some(ReaderSelection {
                                        anchor: a,
                                        focus: b,
                                    });
                                }
                                self.reader_dragging = false;
                            } else if clicks == 3 {
                                if let Some((a, b)) = self.renderer.reader_block_bounds(pos) {
                                    self.reader_selection = Some(ReaderSelection {
                                        anchor: a,
                                        focus: b,
                                    });
                                }
                                self.reader_dragging = false;
                            } else {
                                self.reader_selection = Some(ReaderSelection {
                                    anchor: pos,
                                    focus: pos,
                                });
                                self.reader_dragging = true;
                            }
                        } else {
                            self.reader_selection = None;
                            self.reader_dragging = false;
                        }
                        self.dirty = true;
                    } else if !self.compose.open && !self.account_modal.open {
                        self.reader_selection = None;
                        self.reader_dragging = false;
                        self.focus = FocusTarget::None;
                        self.dirty = true;
                    }
                }
                PointerEventKind::Release {
                    button: BTN_LEFT, ..
                } => {
                    if self.splitter_drag.take().is_some() {
                        self.save_pane_widths();
                        self.dirty = true;
                    }
                    if self.reader_dragging {
                        self.reader_dragging = false;
                        if self.reader_selection.is_some_and(|s| s.is_empty()) {
                            self.reader_selection = None;
                            self.dirty = true;
                        }
                    }
                }
                PointerEventKind::Axis { vertical, .. } => {
                    if self.source_modal.open {
                        if self.source_modal.viewport.contains(px, py) {
                            let delta = if vertical.discrete != 0 {
                                (vertical.discrete as f32) * 42.0 * bs
                            } else {
                                (vertical.absolute as f32) * 2.2 * bs
                            };
                            self.source_modal.scroll = (self.source_modal.scroll + delta)
                                .clamp(0.0, self.source_modal.max_scroll);
                            self.dirty = true;
                        }
                        continue;
                    }
                    if self.settings.open {
                        if self.settings.content_rect.contains(px, py) {
                            let delta = if vertical.discrete != 0 {
                                (vertical.discrete as f32) * 42.0 * bs
                            } else {
                                (vertical.absolute as f32) * 2.2 * bs
                            };
                            self.settings.scroll_by(delta);
                            self.dirty = true;
                        }
                        continue;
                    }
                    if self.compose.open
                        || self.account_modal.open
                        || self.move_modal.open
                        || self.folder_modal.open
                        || self.outbox_open
                        || self.event_modal.open
                        || self.contact_modal.open
                    {
                        continue;
                    }
                    let delta = if vertical.discrete != 0 {
                        (vertical.discrete as f32) * 42.0 * bs
                    } else {
                        (vertical.absolute as f32) * 2.2 * bs
                    };
                    if self.renderer.list_viewport.contains(px, py) {
                        match self.mode {
                            AppMode::Mail => {
                                self.list_scroll = (self.list_scroll + delta)
                                    .clamp(0.0, self.renderer.list_max_scroll);
                            }
                            AppMode::Calendar => {
                                self.cal_scroll_target = None;
                                self.cal_scroll = (self.cal_scroll + delta)
                                    .clamp(0.0, self.renderer.list_max_scroll);
                            }
                            AppMode::Contacts => {
                                self.contacts_scroll = (self.contacts_scroll + delta)
                                    .clamp(0.0, self.renderer.list_max_scroll);
                            }
                        }
                        self.dirty = true;
                    } else if self.mode == AppMode::Mail
                        && self.renderer.reader_viewport.contains(px, py)
                    {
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

vexel_ui::delegate_fractional_scale!(MailApp);
delegate_registry!(MailApp);
delegate_dispatch2!(MailApp);

impl ProvidesRegistryState for MailApp {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}
