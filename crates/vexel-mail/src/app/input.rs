use smithay_client_toolkit::seat::keyboard::Keysym;
use vexel_mail_core::i18n::t;
use vexel_mail_core::AutoReplyStatus;
use vexel_ui::{ui_layout_scale, InputKey, TextInputEvent};

use crate::settings::SettingsPage;
use crate::textarea::AreaKey;
use crate::ui::{self, FocusTarget, UiHit};
use crate::views::AppMode;
use crate::wizard::WizardStep;

use super::MailApp;

impl MailApp {
    /// ↑/↓ walk the recipient suggestions, Enter/Tab take the highlighted one, Esc hides them.
    /// Returns whether the key was used.
    pub(super) fn handle_autocomplete_key(&mut self, keysym: Keysym, shift: bool) -> bool {
        let raw = match self.focus {
            FocusTarget::ComposeTo => self.compose.to.text(),
            FocusTarget::ComposeCc => self.compose.cc.text(),
            FocusTarget::ComposeBcc => self.compose.bcc.text(),
            _ => return false,
        };
        if self.compose.ac_dismissed {
            return false;
        }
        let emails: Vec<String> = ui::autocomplete_matches(&self.contacts, raw)
            .into_iter()
            .map(|c| c.email.clone())
            .collect();
        if emails.is_empty() {
            self.compose.ac_index = None;
            return false;
        }
        let n = emails.len();
        let current = self.compose.ac_index.filter(|&i| i < n);
        match keysym {
            Keysym::Down => {
                self.compose.ac_index = Some(current.map_or(0, |i| (i + 1) % n));
            }
            Keysym::Up => {
                self.compose.ac_index = Some(current.map_or(n - 1, |i| (i + n - 1) % n));
            }
            Keysym::Return | Keysym::KP_Enter | Keysym::Tab if !shift => {
                let Some(i) = current else {
                    return false;
                };
                let ft = self.focus;
                self.pick_autocomplete(ft, &emails[i]);
            }
            Keysym::Escape => {
                self.compose.ac_dismissed = true;
                self.compose.ac_index = None;
            }
            _ => return false,
        }
        self.dirty = true;
        true
    }

    pub(super) fn handle_wizard_key(&mut self, keysym: Keysym, utf8: Option<&str>) {
        let (ctrl, shift, alt) = (
            self.modifiers.ctrl,
            self.modifiers.shift,
            self.modifiers.alt,
        );
        if keysym == Keysym::Escape {
            return self.close_wizard();
        }
        let order = self.wizard_fields();
        if matches!(keysym, Keysym::Tab | Keysym::ISO_Left_Tab) {
            if order.is_empty() {
                return;
            }
            let back = shift || keysym == Keysym::ISO_Left_Tab;
            self.focus = match order.iter().position(|f| *f == self.focus) {
                Some(i) if back => order[(i + order.len() - 1) % order.len()],
                Some(i) => order[(i + 1) % order.len()],
                None => order[0],
            };
            return;
        }
        let focus = self.focus;
        if !order.contains(&focus) {
            if matches!(keysym, Keysym::Return | Keysym::KP_Enter) {
                self.wizard_primary();
            }
            return;
        }
        let key = keysym_to_input_key(keysym, utf8);
        let Some(input) = self.wizard_input(focus) else {
            return;
        };
        match input.handle_key(key, utf8, ctrl, shift, alt) {
            TextInputEvent::Submitted
                if self.account_modal.step == WizardStep::Address
                    && focus == FocusTarget::AccountName =>
            {
                self.focus = FocusTarget::AccountEmail;
            }
            TextInputEvent::Submitted => self.wizard_primary(),
            TextInputEvent::Cancelled => self.close_wizard(),
            _ => {
                if self.account_modal.step == WizardStep::Address {
                    self.account_modal.error_msg = None;
                }
            }
        }
    }

    /// Keys while the settings window is open.
    pub(super) fn handle_settings_key(&mut self, keysym: Keysym, utf8: Option<&str>) {
        let ctrl = self.modifiers.ctrl;
        let shift = self.modifiers.shift;
        let alt = self.modifiers.alt;
        let form_page =
            self.settings.page == SettingsPage::Accounts && self.settings.form.account_id.is_some();
        if form_page && self.settings.form.confirm_remove {
            match keysym {
                Keysym::Escape => self.settings.form.confirm_remove = false,
                Keysym::Return | Keysym::KP_Enter => self.handle_hit(UiHit::SettingsRemoveConfirm),
                _ => {}
            }
            return;
        }
        if keysym == Keysym::Escape {
            self.close_settings();
            return;
        }
        if form_page && ctrl && matches!(keysym, Keysym::s | Keysym::S) {
            if self.save_manage_account() {
                self.set_status(t("mail.app.status.account_settings_saved"));
            }
            return;
        }
        let order = self.settings.form.field_order();
        if form_page && matches!(keysym, Keysym::Tab | Keysym::ISO_Left_Tab) {
            let back = shift || keysym == Keysym::ISO_Left_Tab;
            self.focus = match order.iter().position(|f| *f == self.focus) {
                Some(i) if back => order[(i + order.len() - 1) % order.len()],
                Some(i) => order[(i + 1) % order.len()],
                None if back => order[order.len() - 1],
                None => order[0],
            };
            if self.focus == FocusTarget::AccountManageSignature {
                self.settings.form.signature.caret_to_end();
            }
            return;
        }
        if form_page && self.focus == FocusTarget::AccountManageSignature {
            let area = &mut self.settings.form.signature;
            let key = match keysym {
                Keysym::Left => Some(AreaKey::Left),
                Keysym::Right => Some(AreaKey::Right),
                Keysym::Up => Some(AreaKey::Up),
                Keysym::Down => Some(AreaKey::Down),
                Keysym::Home => Some(AreaKey::Home),
                Keysym::End => Some(AreaKey::End),
                Keysym::BackSpace => Some(AreaKey::Backspace),
                Keysym::Delete => Some(AreaKey::Delete),
                Keysym::Return | Keysym::KP_Enter => Some(AreaKey::Enter),
                _ => None,
            };
            if let Some(key) = key {
                area.key(key);
            } else if ctrl && matches!(keysym, Keysym::v | Keysym::V) {
                if let Some(clip) = vexel_ui::read_clipboard_text() {
                    area.insert_str(&clip);
                }
            } else if !ctrl && !alt {
                if let Some(t) = utf8.filter(|t| !t.chars().any(char::is_control)) {
                    area.insert_str(t);
                }
            }
            return;
        }
        if form_page && order.contains(&self.focus) {
            let focus = self.focus;
            let key = keysym_to_input_key(keysym, utf8);
            let Some(input) = self.settings.form.input_mut(focus) else {
                return;
            };
            if input.handle_key(key, utf8, ctrl, shift, alt) == TextInputEvent::Submitted {
                match order.iter().position(|f| *f == focus) {
                    Some(i) if i + 1 < order.len() => self.focus = order[i + 1],
                    _ => {
                        if self.save_manage_account() {
                            self.set_status(t("mail.app.status.account_settings_saved"));
                        }
                    }
                }
            }
            return;
        }
        match keysym {
            Keysym::Down | Keysym::Next => self.settings.scroll_by(60.0),
            Keysym::Up | Keysym::Prior => self.settings.scroll_by(-60.0),
            _ => {}
        }
    }

    fn handle_context_menu_key(&mut self, keysym: Keysym) {
        match keysym {
            Keysym::Escape => self.context_menu.close(),
            Keysym::Down | Keysym::Tab => self.context_menu.step(1),
            Keysym::Up | Keysym::ISO_Left_Tab => self.context_menu.step(-1),
            Keysym::Home => self.context_menu.active = Some(0),
            Keysym::End => {
                self.context_menu.active = self.context_menu.items.len().checked_sub(1);
            }
            Keysym::Return | Keysym::KP_Enter | Keysym::space => {
                if let Some(hit) = self.context_menu.active_hit() {
                    self.context_menu.close();
                    self.handle_hit(hit);
                }
            }
            _ => return,
        }
        self.dirty = true;
    }

    fn handle_source_modal_key(&mut self, keysym: Keysym, ctrl: bool) {
        let s = ui_layout_scale(self.scale.factor() as f32);
        let line = 16.0 * s;
        let page = (self.source_modal.viewport.h - line).max(line);
        match keysym {
            Keysym::Escape => self.source_modal.open = false,
            Keysym::c | Keysym::C if ctrl => {
                self.handle_hit(UiHit::SourceCopy);
                return;
            }
            Keysym::Down => self.source_modal.scroll_by(line),
            Keysym::Up => self.source_modal.scroll_by(-line),
            Keysym::Page_Down | Keysym::space => self.source_modal.scroll_by(page),
            Keysym::Page_Up => self.source_modal.scroll_by(-page),
            Keysym::Home => self.source_modal.scroll = 0.0,
            Keysym::End => self.source_modal.scroll = self.source_modal.max_scroll,
            _ => return,
        }
        self.dirty = true;
    }

    pub(crate) fn handle_key_input(&mut self, keysym: Keysym, utf8: Option<&str>) {
        let ctrl = self.modifiers.ctrl;
        let shift = self.modifiers.shift;
        let alt = self.modifiers.alt;

        if ctrl && matches!(keysym, Keysym::q | Keysym::Q) {
            self.exit = true;
            return;
        }

        // Overlays on top of everything take every key, so nothing reaches the mail list
        // underneath (a stray `d` must not delete the mail behind a menu).
        if self.context_menu.open {
            self.handle_context_menu_key(keysym);
            return;
        }
        if self.source_modal.open {
            self.handle_source_modal_key(keysym, ctrl);
            return;
        }

        if ctrl && keysym == Keysym::comma && !self.account_modal.auto_reply.open {
            if self.settings.open {
                self.close_settings();
            } else {
                self.open_settings(SettingsPage::General);
            }
            return;
        }
        if self.settings.open && !self.account_modal.auto_reply.open {
            self.handle_settings_key(keysym, utf8);
            self.dirty = true;
            return;
        }

        if self.outbox_open {
            if keysym == Keysym::Escape {
                self.outbox_open = false;
                self.dirty = true;
            }
            return;
        }

        if self.folder_modal.open {
            match keysym {
                Keysym::Escape if self.folder_modal.renaming.is_some() => {
                    self.folder_modal.renaming = None;
                    self.folder_modal.name.clear();
                }
                Keysym::Escape => {
                    self.folder_modal.open = false;
                    self.focus = FocusTarget::None;
                }
                _ => {
                    let key = keysym_to_input_key(keysym, utf8);
                    match self
                        .folder_modal
                        .name
                        .handle_key(key, utf8, ctrl, shift, alt)
                    {
                        TextInputEvent::Submitted => self.submit_folder_modal(),
                        TextInputEvent::Ignored => return,
                        _ => {}
                    }
                }
            }
            self.dirty = true;
            return;
        }

        // Move-to-folder modal keyboard handling
        if self.move_modal.open {
            if keysym == Keysym::Escape {
                self.move_modal.open = false;
                self.dirty = true;
            }
            return;
        }

        // New Event modal keyboard handling
        if self.event_modal.open {
            if keysym == Keysym::Escape {
                self.event_modal.open = false;
                self.focus = FocusTarget::None;
                self.dirty = true;
                return;
            }
            if keysym == Keysym::Tab || keysym == Keysym::ISO_Left_Tab {
                let backwards = shift || keysym == Keysym::ISO_Left_Tab;
                let all_day = self.event_modal.all_day;
                let order: Vec<FocusTarget> = [
                    FocusTarget::EventTitle,
                    FocusTarget::EventDate,
                    FocusTarget::EventEndDate,
                    FocusTarget::EventStart,
                    FocusTarget::EventEnd,
                    FocusTarget::EventLocation,
                    FocusTarget::EventAttendees,
                    FocusTarget::EventNotes,
                ]
                .into_iter()
                .filter(|f| {
                    !(all_day && matches!(f, FocusTarget::EventStart | FocusTarget::EventEnd))
                })
                .collect();
                let idx = order.iter().position(|&f| f == self.focus).unwrap_or(0);
                let next = if backwards {
                    (idx + order.len() - 1) % order.len()
                } else {
                    (idx + 1) % order.len()
                };
                self.focus = order[next];
                self.dirty = true;
                return;
            }
            let key = keysym_to_input_key(keysym, utf8);
            let target = match self.focus {
                FocusTarget::EventDate => &mut self.event_modal.date,
                FocusTarget::EventEndDate => &mut self.event_modal.end_date,
                FocusTarget::EventStart => &mut self.event_modal.start_time,
                FocusTarget::EventEnd => &mut self.event_modal.end_time,
                FocusTarget::EventLocation => &mut self.event_modal.location,
                FocusTarget::EventAttendees => &mut self.event_modal.attendees,
                FocusTarget::EventNotes => &mut self.event_modal.notes,
                _ => &mut self.event_modal.title,
            };
            match target.handle_key(key, utf8, ctrl, shift, alt) {
                TextInputEvent::Submitted => {
                    if self.focus == FocusTarget::EventNotes {
                        self.submit_new_event();
                    } else {
                        self.focus = match self.focus {
                            FocusTarget::EventTitle => FocusTarget::EventDate,
                            FocusTarget::EventDate => FocusTarget::EventEndDate,
                            FocusTarget::EventEndDate if self.event_modal.all_day => {
                                FocusTarget::EventLocation
                            }
                            FocusTarget::EventEndDate => FocusTarget::EventStart,
                            FocusTarget::EventStart => FocusTarget::EventEnd,
                            FocusTarget::EventEnd => FocusTarget::EventLocation,
                            FocusTarget::EventLocation => FocusTarget::EventAttendees,
                            _ => FocusTarget::EventNotes,
                        };
                    }
                }
                TextInputEvent::Cancelled => {
                    self.event_modal.open = false;
                    self.focus = FocusTarget::None;
                }
                _ => {}
            }
            self.dirty = true;
            return;
        }

        // New Contact modal keyboard handling
        if self.contact_modal.open {
            if keysym == Keysym::Escape {
                self.contact_modal.open = false;
                self.focus = FocusTarget::None;
                self.dirty = true;
                return;
            }
            if keysym == Keysym::Tab || keysym == Keysym::ISO_Left_Tab {
                let backwards = shift || keysym == Keysym::ISO_Left_Tab;
                let order = [
                    FocusTarget::ContactName,
                    FocusTarget::ContactEmail,
                    FocusTarget::ContactPhone,
                    FocusTarget::ContactCompany,
                    FocusTarget::ContactJobTitle,
                    FocusTarget::ContactNotes,
                ];
                let idx = order.iter().position(|&f| f == self.focus).unwrap_or(0);
                let next = if backwards {
                    (idx + order.len() - 1) % order.len()
                } else {
                    (idx + 1) % order.len()
                };
                self.focus = order[next];
                self.dirty = true;
                return;
            }
            let key = keysym_to_input_key(keysym, utf8);
            let target = match self.focus {
                FocusTarget::ContactEmail => &mut self.contact_modal.email,
                FocusTarget::ContactPhone => &mut self.contact_modal.phone,
                FocusTarget::ContactCompany => &mut self.contact_modal.company,
                FocusTarget::ContactJobTitle => &mut self.contact_modal.job_title,
                FocusTarget::ContactNotes => &mut self.contact_modal.notes,
                _ => &mut self.contact_modal.display_name,
            };
            match target.handle_key(key, utf8, ctrl, shift, alt) {
                TextInputEvent::Submitted => {
                    if self.focus == FocusTarget::ContactNotes {
                        self.submit_new_contact();
                    } else {
                        self.focus = match self.focus {
                            FocusTarget::ContactName => FocusTarget::ContactEmail,
                            FocusTarget::ContactEmail => FocusTarget::ContactPhone,
                            FocusTarget::ContactPhone => FocusTarget::ContactCompany,
                            FocusTarget::ContactCompany => FocusTarget::ContactJobTitle,
                            _ => FocusTarget::ContactNotes,
                        };
                    }
                }
                TextInputEvent::Cancelled => {
                    self.contact_modal.open = false;
                    self.focus = FocusTarget::None;
                }
                _ => {}
            }
            self.dirty = true;
            return;
        }

        if self.account_modal.auto_reply.open {
            let scheduled = self.account_modal.auto_reply.status == AutoReplyStatus::Scheduled;
            let mut order = vec![
                FocusTarget::AutoReplyInternal,
                FocusTarget::AutoReplyExternal,
            ];
            if scheduled {
                order.insert(0, FocusTarget::AutoReplyEnd);
                order.insert(0, FocusTarget::AutoReplyStart);
            }
            match keysym {
                Keysym::Escape => {
                    self.account_modal.auto_reply.open = false;
                    self.focus = FocusTarget::None;
                }
                Keysym::Tab | Keysym::ISO_Left_Tab => {
                    let back = shift || keysym == Keysym::ISO_Left_Tab;
                    let idx = order.iter().position(|f| *f == self.focus).unwrap_or(0);
                    let next = if back {
                        (idx + order.len() - 1) % order.len()
                    } else {
                        (idx + 1) % order.len()
                    };
                    self.focus = order[next];
                }
                _ => {
                    let ar = &mut self.account_modal.auto_reply;
                    let target = match self.focus {
                        FocusTarget::AutoReplyStart => &mut ar.start,
                        FocusTarget::AutoReplyEnd => &mut ar.end,
                        FocusTarget::AutoReplyExternal => &mut ar.external,
                        FocusTarget::AutoReplyInternal => &mut ar.internal,
                        _ => return,
                    };
                    let key = keysym_to_input_key(keysym, utf8);
                    if let TextInputEvent::Submitted =
                        target.handle_key(key, utf8, ctrl, shift, alt)
                    {
                        self.save_auto_reply();
                    }
                }
            }
            self.dirty = true;
            return;
        }

        // Account modal keyboard handling
        if self.account_modal.open {
            self.handle_wizard_key(keysym, utf8);
            self.dirty = true;
            return;
        }

        // Compose modal keyboard handling
        if self.compose.open {
            if !ctrl && !alt && self.handle_autocomplete_key(keysym, shift) {
                return;
            }
            if keysym == Keysym::Escape {
                self.request_close_compose();
                return;
            }
            if keysym == Keysym::Tab || keysym == Keysym::ISO_Left_Tab {
                let backwards = shift || keysym == Keysym::ISO_Left_Tab;
                self.compose.ac_index = None;
                self.compose.ac_dismissed = false;
                self.focus = if backwards {
                    match self.focus {
                        FocusTarget::ComposeTo => FocusTarget::ComposeBody,
                        FocusTarget::ComposeCc => FocusTarget::ComposeTo,
                        FocusTarget::ComposeBcc => FocusTarget::ComposeCc,
                        FocusTarget::ComposeSubject => FocusTarget::ComposeBcc,
                        _ => FocusTarget::ComposeSubject,
                    }
                } else {
                    match self.focus {
                        FocusTarget::ComposeTo => FocusTarget::ComposeCc,
                        FocusTarget::ComposeCc => FocusTarget::ComposeBcc,
                        FocusTarget::ComposeBcc => FocusTarget::ComposeSubject,
                        FocusTarget::ComposeSubject => FocusTarget::ComposeBody,
                        _ => FocusTarget::ComposeTo,
                    }
                };
                self.dirty = true;
                return;
            }
            if ctrl && matches!(keysym, Keysym::Return | Keysym::KP_Enter) {
                self.send_compose();
                return;
            }
            if self.focus == FocusTarget::ComposeSchedule {
                let key = keysym_to_input_key(keysym, utf8);
                match self
                    .compose
                    .schedule_input
                    .handle_key(key, utf8, ctrl, shift, alt)
                {
                    TextInputEvent::Submitted => self.send_compose(),
                    TextInputEvent::Cancelled => {
                        self.compose.schedule_open = false;
                        self.focus = FocusTarget::ComposeBody;
                        self.dirty = true;
                    }
                    TextInputEvent::Changed | TextInputEvent::Moved => {
                        self.dirty = true;
                    }
                    TextInputEvent::Ignored => {}
                }
                return;
            }
            if self.focus == FocusTarget::ComposeAttachPath {
                let key = keysym_to_input_key(keysym, utf8);
                match self
                    .compose
                    .attach_path_input
                    .handle_key(key, utf8, ctrl, shift, alt)
                {
                    TextInputEvent::Submitted => self.confirm_attachment_path(),
                    TextInputEvent::Cancelled => {
                        self.compose.attach_path_open = false;
                        self.focus = FocusTarget::ComposeBody;
                    }
                    _ => {}
                }
                self.dirty = true;
                return;
            }
            if self.focus == FocusTarget::ComposeBody {
                match keysym {
                    Keysym::Up | Keysym::Down | Keysym::Page_Up | Keysym::Page_Down => {
                        let page = self.renderer.compose_page_rows();
                        let rows = match keysym {
                            Keysym::Up => -1,
                            Keysym::Down => 1,
                            Keysym::Page_Up => -page,
                            _ => page,
                        };
                        let bs = self.scale.factor() as f32;
                        match self.renderer.compose_vertical_target(
                            &self.compose.body,
                            rows,
                            self.compose_goal_x,
                            &mut self.text_engine,
                            &self.theme,
                            bs,
                        ) {
                            Some(((row, col), x)) => {
                                self.compose.body.move_to(row, col, shift);
                                self.compose_goal_x = Some(x);
                            }
                            None => {
                                if rows > 0 {
                                    self.compose.body.move_down(shift);
                                } else {
                                    self.compose.body.move_up(shift);
                                }
                                self.compose_goal_x = None;
                            }
                        }
                        self.dirty = true;
                        return;
                    }
                    _ => {
                        self.compose_goal_x = None;
                        let key = keysym_to_input_key(keysym, utf8);
                        if self.compose.body.handle_key(key, utf8, ctrl, shift, alt) {
                            self.dirty = true;
                        }
                        return;
                    }
                }
            }
            let key = keysym_to_input_key(keysym, utf8);
            let target = match self.focus {
                FocusTarget::ComposeCc => &mut self.compose.cc,
                FocusTarget::ComposeBcc => &mut self.compose.bcc,
                FocusTarget::ComposeSubject => &mut self.compose.subject,
                _ => &mut self.compose.to,
            };
            match target.handle_key(key, utf8, ctrl, shift, alt) {
                TextInputEvent::Submitted => {
                    self.focus = match self.focus {
                        FocusTarget::ComposeTo => FocusTarget::ComposeCc,
                        FocusTarget::ComposeCc => FocusTarget::ComposeBcc,
                        FocusTarget::ComposeBcc => FocusTarget::ComposeSubject,
                        _ => FocusTarget::ComposeBody,
                    };
                }
                TextInputEvent::Cancelled => self.request_close_compose(),
                TextInputEvent::Changed => {
                    self.compose.ac_index = None;
                    self.compose.ac_dismissed = false;
                }
                TextInputEvent::Moved | TextInputEvent::Ignored => {}
            }
            self.dirty = true;
            return;
        }

        // Search input focus
        if self.focus == FocusTarget::Search {
            let key = keysym_to_input_key(keysym, utf8);
            match self.search_input.handle_key(key, utf8, ctrl, shift, alt) {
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
                    if self.mode == AppMode::Mail {
                        self.search_on_server();
                    }
                    self.dirty = true;
                }
                TextInputEvent::Moved => {
                    self.dirty = true;
                }
                TextInputEvent::Ignored => {}
            }
            return;
        }

        // In-mail Find Bar focus (Ctrl+F)
        if self.focus == FocusTarget::ReaderFind && self.reader_find.open {
            if ctrl && matches!(keysym, Keysym::f | Keysym::F) {
                self.step_reader_find(1);
                return;
            }
            let key = keysym_to_input_key(keysym, utf8);
            match self
                .reader_find
                .input
                .handle_key(key, utf8, ctrl, shift, alt)
            {
                TextInputEvent::Submitted => self.step_reader_find(if shift { -1 } else { 1 }),
                TextInputEvent::Cancelled => self.close_reader_find(),
                TextInputEvent::Changed => {
                    self.reader_find.current = 0;
                    self.scroll_to_reader_find_match();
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
            let key = keysym_to_input_key(keysym, utf8);
            match self
                .quick_reply_input
                .handle_key(key, utf8, ctrl, shift, alt)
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

        // Global power-user shortcuts when no text input is focused. Single-letter shortcuts
        // only fire without Ctrl/Alt/Super (Ctrl+C must not open compose, Ctrl+D not delete).
        let plain = !ctrl && !alt && !self.modifiers.logo;
        if !plain
            && !(alt && !ctrl && matches!(keysym, Keysym::_1 | Keysym::_2 | Keysym::_3))
            && !matches!(keysym, Keysym::F5 | Keysym::Down | Keysym::Up)
        {
            if ctrl && matches!(keysym, Keysym::f | Keysym::F) {
                if self.mode == AppMode::Mail && self.selected_message.is_some() && !shift {
                    self.open_reader_find();
                } else {
                    self.focus = FocusTarget::Search;
                    self.dirty = true;
                }
            }
            if ctrl && matches!(keysym, Keysym::k | Keysym::K) {
                self.focus = FocusTarget::Search;
                self.dirty = true;
            }
            if alt && !ctrl && matches!(keysym, Keysym::u | Keysym::U) && self.mode == AppMode::Mail
            {
                self.handle_hit(UiHit::ViewSource);
                return;
            }
            if ctrl && self.mode == AppMode::Mail {
                match keysym {
                    Keysym::c | Keysym::C => {
                        let _ = self.copy_reader_selection();
                    }
                    Keysym::a | Keysym::A => self.select_all_listed(),
                    Keysym::z | Keysym::Z => self.undo_last(),
                    Keysym::p | Keysym::P => self.print_selected(),
                    _ => {}
                }
            }
            return;
        }
        match keysym {
            Keysym::Escape if self.reader_find.open => self.close_reader_find(),
            Keysym::Escape if self.reader_selection.is_some() => {
                self.reader_selection = None;
                self.dirty = true;
            }
            Keysym::_1 if alt => self.handle_hit(UiHit::SetMode(AppMode::Mail)),
            Keysym::_2 if alt => self.handle_hit(UiHit::SetMode(AppMode::Calendar)),
            Keysym::_3 if alt => self.handle_hit(UiHit::SetMode(AppMode::Contacts)),
            Keysym::J | Keysym::Down if self.mode == AppMode::Mail && shift => {
                self.extend_selection(1)
            }
            Keysym::K | Keysym::Up if self.mode == AppMode::Mail && shift => {
                self.extend_selection(-1)
            }
            Keysym::j | Keysym::Down if self.mode == AppMode::Mail => {
                if !self.multi_selected.is_empty() {
                    self.clear_multi_selection();
                }
                self.step_selection(1)
            }
            Keysym::k | Keysym::Up if self.mode == AppMode::Mail => {
                if !self.multi_selected.is_empty() {
                    self.clear_multi_selection();
                }
                self.step_selection(-1)
            }
            Keysym::Escape if !self.multi_selected.is_empty() => self.clear_multi_selection(),
            Keysym::Delete if self.mode == AppMode::Mail => self.handle_hit(UiHit::DeleteBtn),
            Keysym::slash => {
                self.focus = FocusTarget::Search;
                self.dirty = true;
            }
            Keysym::c => self.open_compose_new(),
            Keysym::r if self.mode == AppMode::Mail => self.open_compose_reply(),
            Keysym::a if self.mode == AppMode::Mail => self.open_compose_reply_all(),
            Keysym::f if self.mode == AppMode::Mail => self.open_compose_forward(),
            Keysym::m if self.mode == AppMode::Mail => self.handle_hit(UiHit::MoveBtn),
            Keysym::d if self.mode == AppMode::Mail => self.handle_hit(UiHit::DeleteBtn),
            Keysym::s if self.mode == AppMode::Mail => self.handle_hit(UiHit::FlagBtn),
            Keysym::u if self.mode == AppMode::Mail => self.handle_hit(UiHit::ToggleUnreadBtn),
            Keysym::e if self.mode == AppMode::Mail => self.handle_hit(UiHit::ArchiveBtn),
            Keysym::exclam if self.mode == AppMode::Mail => self.handle_hit(UiHit::SpamBtn),
            Keysym::F5 => self.handle_hit(UiHit::SyncBtn),
            Keysym::question => self.open_settings(SettingsPage::Shortcuts),
            _ => {}
        }
    }
}

pub(super) fn is_repeatable_keysym(keysym: Keysym) -> bool {
    !matches!(
        keysym,
        Keysym::Escape
            | Keysym::Return
            | Keysym::KP_Enter
            | Keysym::Tab
            | Keysym::ISO_Left_Tab
            | Keysym::Shift_L
            | Keysym::Shift_R
            | Keysym::Control_L
            | Keysym::Control_R
            | Keysym::Alt_L
            | Keysym::Alt_R
            | Keysym::Super_L
            | Keysym::Super_R
            | Keysym::Caps_Lock
            | Keysym::F5
    )
}

pub(crate) fn keysym_to_input_key(keysym: Keysym, utf8: Option<&str>) -> InputKey {
    match keysym {
        Keysym::Left => InputKey::Left,
        Keysym::Right => InputKey::Right,
        Keysym::Home => InputKey::Home,
        Keysym::End => InputKey::End,
        Keysym::BackSpace => InputKey::BackSpace,
        Keysym::Delete => InputKey::Delete,
        Keysym::Return | Keysym::KP_Enter => InputKey::Return,
        Keysym::Escape => InputKey::Escape,
        Keysym::Tab | Keysym::ISO_Left_Tab => InputKey::Tab,
        _ => {
            if let Some(ch) = utf8.and_then(|s| s.chars().next()) {
                if !ch.is_control() {
                    return InputKey::Char(ch);
                }
            }
            let raw = keysym.raw();
            if (0x20..=0x7e).contains(&raw) {
                InputKey::Char(raw as u8 as char)
            } else {
                InputKey::Other
            }
        }
    }
}
