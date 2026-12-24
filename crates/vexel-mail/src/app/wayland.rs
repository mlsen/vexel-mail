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
        pointer::{CursorIcon, PointerEvent, PointerEventKind, PointerHandler, ThemeSpec},
        Capability, SeatHandler, SeatState,
    },
    shell::{
        xdg::window::{Window, WindowConfigure, WindowHandler},
        WaylandSurface,
    },
    shm::{Shm, ShmHandler},
};
use vexel_ui::{ui_layout_scale, FractionalScaleHandler};
use wayland_client::{
    protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_surface},
    Connection, QueueHandle,
};

use crate::frame::{FrameButton, FrameZone};
use crate::ui::{pane_widths, FocusTarget, ReaderSelection, UiHit};
use crate::views::AppMode;

use super::input::is_repeatable_keysym;
use super::{MailApp, RepeatKey, SplitterDrag, BTN_LEFT, BTN_RIGHT, MIN_HEIGHT, MIN_WIDTH};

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
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {
        self.fit_own_size_to_outputs();
    }
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {
        self.fit_own_size_to_outputs();
    }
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
        // Without server-side decorations (GNOME) the window draws its own title strip, on
        // top of the room the views need.
        let had_title = self.frame.title_height();
        self.frame.configure(&configure);
        let title_h = self.frame.title_height();
        if title_h != had_title {
            self.window
                .set_min_size(Some((MIN_WIDTH, MIN_HEIGHT + title_h)));
            self.frame.hover = None;
            self.frame.pressed = None;
        }
        // A size the compositor leaves to the window stays within what fits the screen (the
        // default is larger than a small or highly scaled display): within the bounds the
        // compositor names, else within the smallest output.
        self.own_size = configure.new_size.0.is_none() && configure.new_size.1.is_none();
        self.size_bounds = configure.suggested_bounds.filter(|(w, h)| *w > 0 && *h > 0);
        let (fit_w, fit_h) = self
            .size_bounds
            .or_else(|| self.smallest_output())
            .unwrap_or((u32::MAX, u32::MAX));
        self.width = configure
            .new_size
            .0
            .map(|v| v.get())
            .unwrap_or(self.width.min(fit_w))
            .max(MIN_WIDTH);
        self.height = configure
            .new_size
            .1
            .map(|v| v.get())
            .unwrap_or((self.height - had_title + title_h).min(fit_h))
            .max(MIN_HEIGHT + title_h);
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
            // With a surface for the pointer image, so that the window's own frame can show
            // the resize arrows at its edges.
            let cursor_surface = self.compositor_state.create_surface(qh);
            self.pointer = self
                .seat_state
                .get_pointer_with_theme::<Self, ()>(
                    qh,
                    &seat,
                    self.shm.wl_shm(),
                    cursor_surface,
                    ThemeSpec::default(),
                )
                .ok();
            self.seat = self.pointer.is_some().then_some(seat);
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
            // Dropping it releases the pointer.
            self.pointer = None;
            self.seat = None;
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
        conn: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        let bs = self.scale.factor() as f32;
        let window_surface = self.window.wl_surface().clone();
        for event in events {
            if event.surface != window_surface {
                continue;
            }
            if self.frame.shown() && self.frame_pointer_event(conn, event) {
                continue;
            }
            // The views are drawn below the window's own title strip, if it has one.
            let px = (event.position.0 as f32) * bs;
            let py = (event.position.1 as f32) * bs - self.frame_title_px() as f32;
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
                    if self.compose_dragging {
                        let (row, col) = self.renderer.compose_drag_to_caret(
                            px,
                            py,
                            &self.compose.body,
                            &mut self.text_engine,
                            &self.theme,
                            bs,
                        );
                        if (row, col) != (self.compose.body.row, self.compose.body.col) {
                            self.compose.body.move_to(row, col, true);
                            self.dirty = true;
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
                    self.compose_dragging = false;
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
                        let in_body = hit == UiHit::ComposeFieldBody
                            && self.renderer.over_compose_body(px, py);
                        self.handle_hit(hit);
                        if in_body {
                            match self.count_text_click(px, py, bs) {
                                2 => self.compose.body.select_word(),
                                3 => self.compose.body.select_line(),
                                _ => self.compose_dragging = true,
                            }
                        }
                    } else if !self.any_modal_open()
                        && self.mode == AppMode::Mail
                        && self.selected_message.is_some()
                        && self.renderer.reader_content_rect().contains(px, py)
                    {
                        self.focus = FocusTarget::None;
                        let clicks = self.count_text_click(px, py, bs);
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
                    self.compose_dragging = false;
                    if self.reader_dragging {
                        self.reader_dragging = false;
                        if self.reader_selection.is_some_and(|s| s.is_empty()) {
                            self.reader_selection = None;
                            self.dirty = true;
                        }
                    }
                }
                PointerEventKind::Axis { vertical, .. } => {
                    let delta = if vertical.discrete != 0 {
                        (vertical.discrete as f32) * 42.0 * bs
                    } else {
                        (vertical.absolute as f32) * 2.2 * bs
                    };
                    if self.source_modal.open {
                        if self.source_modal.viewport.contains(px, py) {
                            self.source_modal.scroll = (self.source_modal.scroll + delta)
                                .clamp(0.0, self.source_modal.max_scroll);
                            self.dirty = true;
                        }
                        continue;
                    }
                    if self.settings.open {
                        if self.settings.content_rect.contains(px, py) {
                            self.settings.scroll_by(delta);
                            self.dirty = true;
                        }
                        continue;
                    }
                    if self.account_modal.open
                        || self.move_modal.open
                        || self.folder_modal.open
                        || self.outbox_open
                        || self.event_modal.open
                        || self.contact_modal.open
                    {
                        continue;
                    }
                    if self.compose.open {
                        self.dirty |= self.renderer.scroll_compose_body(px, py, delta);
                        continue;
                    }
                    if self.renderer.scroll_sidebar(px, py, delta) {
                        self.dirty = true;
                        continue;
                    }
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

impl MailApp {
    /// Counts a click into a text: 2 for a double, 3 for a triple click.
    fn count_text_click(&mut self, px: f32, py: f32, bs: f32) -> u8 {
        let now = Instant::now();
        let clicks = match self.text_last_click {
            Some((t, (lx, ly), count))
                if now.duration_since(t) <= Duration::from_millis(380)
                    && (px - lx).hypot(py - ly) <= 8.0 * bs =>
            {
                (count % 3) + 1
            }
            _ => 1,
        };
        self.text_last_click = Some((now, (px, py), clicks));
        clicks
    }

    /// Logical size every output has room for: the smallest width and the smallest height.
    fn smallest_output(&self) -> Option<(u32, u32)> {
        self.output_state
            .outputs()
            .filter_map(|output| {
                let info = self.output_state.info(&output)?;
                let (w, h) = info.logical_size.or_else(|| {
                    let mode = info.modes.iter().find(|m| m.current)?;
                    let scale = info.scale_factor.max(1);
                    Some((mode.dimensions.0 / scale, mode.dimensions.1 / scale))
                })?;
                (w > 0 && h > 0).then_some((w as u32, h as u32))
            })
            .reduce(|(w, h), (ow, oh)| (w.min(ow), h.min(oh)))
    }

    /// The outputs' sizes can become known only after the first configure: a window still at
    /// the size it chose itself is then brought down to what fits, unless the compositor
    /// named bounds of its own.
    fn fit_own_size_to_outputs(&mut self) {
        if !self.configured || !self.own_size || self.size_bounds.is_some() {
            return;
        }
        let Some((fit_w, fit_h)) = self.smallest_output() else {
            return;
        };
        let width = self.width.min(fit_w).max(MIN_WIDTH);
        let height = self
            .height
            .min(fit_h)
            .max(MIN_HEIGHT + self.frame.title_height());
        if (width, height) != (self.width, self.height) {
            self.width = width;
            self.height = height;
            self.dirty = true;
        }
    }

    /// The pointer on the window's own frame (title strip, window buttons, resize edges).
    /// Returns whether the frame took the event; the views get the rest.
    fn frame_pointer_event(&mut self, conn: &Connection, event: &PointerEvent) -> bool {
        let (x, y) = event.position;
        let zone = self.frame.zone_at(x, y, self.width, self.height);
        // A drag that began in a view (splitter, text selection) keeps the pointer.
        let view_drag =
            self.splitter_drag.is_some() || self.reader_dragging || self.compose_dragging;
        match event.kind {
            PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                if matches!(event.kind, PointerEventKind::Enter { .. }) {
                    self.frame.cursor = None;
                }
                if view_drag {
                    return false;
                }
                let cursor = zone.map_or(CursorIcon::Default, FrameZone::cursor);
                if self.frame.cursor != Some(cursor) {
                    if let Some(pointer) = &self.pointer {
                        let _ = pointer.set_cursor(conn, cursor);
                    }
                    self.frame.cursor = Some(cursor);
                }
                if self.frame.hover != zone {
                    self.frame.hover = zone;
                    self.dirty = true;
                }
                if zone.is_none() {
                    return false;
                }
                // On the frame the views have no pointer.
                self.pointer_pos = (-1.0, -1.0);
                if self.hovered_hit.take().is_some() {
                    self.dirty = true;
                }
                true
            }
            PointerEventKind::Leave { .. } => {
                self.frame.cursor = None;
                self.frame.pressed = None;
                if self.frame.hover.take().is_some() {
                    self.dirty = true;
                }
                false
            }
            PointerEventKind::Press { button, serial, .. } => {
                let Some(zone) = zone else {
                    return false;
                };
                let Some(seat) = self.seat.clone() else {
                    return true;
                };
                match (zone, button) {
                    (FrameZone::Resize(edge), BTN_LEFT) => self.window.resize(&seat, serial, edge),
                    (FrameZone::Button(button), BTN_LEFT) => {
                        self.frame.pressed = Some(button);
                        self.dirty = true;
                    }
                    (FrameZone::Title, BTN_LEFT) => {
                        let now = Instant::now();
                        let double = self.frame_last_click.is_some_and(|(at, (lx, ly))| {
                            now.duration_since(at) <= Duration::from_millis(400)
                                && (x - lx).hypot(y - ly) <= 6.0
                        });
                        if double && self.frame.can_maximize() {
                            self.frame_last_click = None;
                            self.frame_button_action(FrameButton::Maximize);
                        } else {
                            self.frame_last_click = Some((now, (x, y)));
                            // The compositor takes the pointer from here until the button is
                            // released; a plain click moves the window by nothing.
                            self.window.move_(&seat, serial);
                        }
                    }
                    (FrameZone::Title, BTN_RIGHT) => {
                        self.window
                            .show_window_menu(&seat, serial, (x as i32, y as i32));
                    }
                    _ => {}
                }
                true
            }
            PointerEventKind::Release { button, .. } => {
                let pressed = if button == BTN_LEFT {
                    self.frame.pressed.take()
                } else {
                    None
                };
                if let Some(pressed) = pressed {
                    self.dirty = true;
                    if zone == Some(FrameZone::Button(pressed)) {
                        self.frame_button_action(pressed);
                    }
                    return true;
                }
                // A release that ends a drag begun in a view belongs to the view.
                zone.is_some() && !view_drag
            }
            _ => zone.is_some(),
        }
    }

    fn frame_button_action(&mut self, button: FrameButton) {
        match button {
            FrameButton::Close => self.exit = true,
            FrameButton::Minimize => self.window.set_minimized(),
            FrameButton::Maximize if self.frame.is_maximized() => self.window.unset_maximized(),
            FrameButton::Maximize => self.window.set_maximized(),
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
