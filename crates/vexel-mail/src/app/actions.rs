use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;
use std::time::Instant;

use chrono::{Datelike, Local, NaiveDate, NaiveDateTime, NaiveTime, Utc};
use smithay_client_toolkit::shell::WaylandSurface;
use tracing::warn;
use vexel_mail_core::i18n::{t, tf, tn, tnf};
use vexel_mail_core::store::DEFAULT_LIST_LIMIT;
use vexel_mail_core::{
    guess_imap_smtp_hosts, parse_mailto_uri, sanitize_html_for_browser, Account, AccountConfig,
    AppConfig, AutoReplySettings, AutoReplyStatus, Contact, ContactSource, Folder, FolderRole,
    FolderSelection, Message, NewEventDraft, OutgoingDraft, ProtocolKind,
};
use vexel_ui::{ui_layout_scale, write_clipboard_text, TextInput};

use crate::cli::{parse_host_port, slugify_account_id};
use crate::print;
use crate::save;
use crate::settings::{account_color_slot, CryptoChoice, SettingsPage, ACCOUNT_COLOR_KEYS};
use crate::spell;
use crate::ui::{AccountModalTab, FocusTarget, UiHit};
use crate::views::{AppMode, CalendarViewMode};
use crate::wizard::{default_label, finished_config, host_port, WizardStep};
use crate::worker::{
    remove_outbox_files, spawn_detached, stash_outbox_attachments, PendingMove, WorkerCmd,
    OUTBOX_CLAIM_LEASE,
};

use super::{
    continued_draft, datetime_field_text, due_reminders, local_to_utc, parse_local_date,
    parse_local_datetime, quick_reply_draft, reminder_text, remove_compose_autosave,
    run_native_file_picker, take_from_outbox, write_compose_autosave, write_private_preview,
    FailedDraft, MailApp, PendingSend, PickerResult, UndoBatch, UnsavedEdit,
    COMPOSE_AUTOSAVE_INTERVAL, FULL_SYNC_INTERVAL, OUTBOX_RETRY_INTERVAL, UNDO_WINDOW,
};

impl MailApp {
    /// Sends the automatic-reply form to the server (status, both texts and, when scheduled,
    /// the period, which must end after it starts).
    pub(super) fn save_auto_reply(&mut self) {
        let ar = &mut self.account_modal.auto_reply;
        if ar.loading {
            return;
        }
        let text = |t: &TextInput| t.text().trim().replace("\\n", "\n");
        let internal = text(&ar.internal);
        let external = text(&ar.external);
        let (mut start, mut end) = (None, None);
        if ar.status == AutoReplyStatus::Scheduled {
            let parse = |t: &TextInput| parse_local_datetime(t.text()).map(local_to_utc);
            match (parse(&ar.start), parse(&ar.end)) {
                (Some(a), Some(b)) if b > a => {
                    start = Some(a);
                    end = Some(b);
                }
                (Some(_), Some(_)) => {
                    ar.error_msg = Some(t("mail.app.auto_reply.end_before_start"));
                    self.dirty = true;
                    return;
                }
                _ => {
                    ar.error_msg = Some(t("mail.app.auto_reply.dates_format"));
                    self.dirty = true;
                    return;
                }
            }
        }
        if ar.status != AutoReplyStatus::Disabled && internal.is_empty() {
            ar.error_msg = Some(t("mail.app.auto_reply.text_missing"));
            self.focus = FocusTarget::AutoReplyInternal;
            self.dirty = true;
            return;
        }
        let settings = AutoReplySettings {
            status: ar.status,
            external_message: if external.is_empty() {
                internal.clone()
            } else {
                external
            },
            internal_message: internal,
            external_audience: ar.audience,
            start,
            end,
        };
        let account_id = ar.account_id.clone();
        ar.open = false;
        self.focus = FocusTarget::None;
        self.worker.send(WorkerCmd::SaveAutoReply {
            account_id,
            settings,
        });
        self.set_status(t("mail.app.auto_reply.saving"));
    }

    pub(super) fn open_folder_modal(&mut self) {
        let is_remote = |id: &str, accounts: &[Account]| {
            accounts.iter().any(|a| {
                a.id == id && matches!(a.protocol, ProtocolKind::Imap | ProtocolKind::Exchange365)
            })
        };
        // Start with the account the user is looking at.
        let preferred = match &self.selection {
            FolderSelection::CustomFolder { account_id, .. } => Some(account_id.clone()),
            _ => self.selected_message().map(|m| m.account_id.clone()),
        };
        let account_id = preferred
            .filter(|id| is_remote(id, &self.accounts))
            .or_else(|| {
                self.accounts
                    .iter()
                    .find(|a| is_remote(&a.id, &self.accounts))
                    .map(|a| a.id.clone())
            });
        let Some(account_id) = account_id else {
            self.set_status(t("mail.app.folder.no_remote_account"));
            return;
        };
        self.folder_modal.account_id = account_id;
        self.folder_modal.name.clear();
        self.folder_modal.renaming = None;
        self.folder_modal.error_msg = None;
        self.folder_modal.open = true;
        self.focus = FocusTarget::FolderName;
        self.dirty = true;
    }

    pub(super) fn submit_folder_modal(&mut self) {
        let name = self.folder_modal.name.text().trim().to_string();
        if name.is_empty() {
            self.folder_modal.error_msg = Some(t("mail.app.folder.name_missing"));
            self.focus = FocusTarget::FolderName;
            self.dirty = true;
            return;
        }
        let account_id = self.folder_modal.account_id.clone();
        let renaming = self.folder_modal.renaming.clone();
        let taken = self.folders.iter().any(|f| {
            f.account_id == account_id
                && (f.name.eq_ignore_ascii_case(&name)
                    || f.display_name().eq_ignore_ascii_case(&name))
                && renaming.as_deref() != Some(f.id.as_str())
        });
        if taken {
            self.folder_modal.error_msg =
                Some(tf("mail.app.folder.name_taken", &[("name", &name)]));
            self.dirty = true;
            return;
        }
        match renaming {
            Some(folder_id) => {
                self.worker.send(WorkerCmd::RenameFolder {
                    folder_id,
                    new_name: name,
                });
                self.set_status(t("mail.app.folder.renaming"));
            }
            None => {
                self.worker
                    .send(WorkerCmd::CreateFolder { account_id, name });
                self.set_status(t("mail.app.folder.creating"));
            }
        }
        self.folder_modal.renaming = None;
        self.folder_modal.error_msg = None;
        self.folder_modal.name.clear();
        self.dirty = true;
    }

    pub(super) fn confirm_destructive(&mut self, hit: UiHit) -> bool {
        self.dirty = true;
        if self.armed_delete.as_ref() == Some(&hit) {
            self.armed_delete = None;
            true
        } else {
            self.armed_delete = Some(hit);
            self.set_status(t("mail.app.status.confirm_click_again"));
            false
        }
    }

    pub(super) fn close_compose(&mut self) {
        self.compose.open = false;
        self.compose.schedule_open = false;
        self.compose.schedule_input.clear();
        self.compose_dragging = false;
        // A file dialog still open belongs to this mail, not to the next one.
        self.attach_picker = None;
        self.attach_picker_inline = false;
        self.focus = FocusTarget::None;
        self.compose_autosave = None;
        remove_compose_autosave();
        self.dirty = true;
    }

    /// Month navigation in the mini calendar also moves the agenda: to today in the current
    /// month, otherwise to the first of the shown month.
    pub(super) fn scroll_calendar_to_month(&mut self) {
        let today = Local::now().date_naive();
        self.cal_scroll_target = if today.year() == self.cal_year && today.month() == self.cal_month
        {
            Some(today)
        } else {
            NaiveDate::from_ymd_opt(self.cal_year, self.cal_month, 1)
        };
        // The week grid shows the week of the picked day: follow the month there too.
        if self.cal_view_mode == CalendarViewMode::Week {
            self.cal_picked_day = self.cal_scroll_target;
        }
    }

    /// Puts a suggested address in place of the recipient being typed, ready for the next one.
    pub(super) fn pick_autocomplete(&mut self, ft: FocusTarget, email: &str) {
        let input = match ft {
            FocusTarget::ComposeCc => &mut self.compose.cc,
            FocusTarget::ComposeBcc => &mut self.compose.bcc,
            _ => &mut self.compose.to,
        };
        let existing = input.text().to_string();
        let next_val = match existing.rfind([',', ';']) {
            Some(pos) => format!("{}, {email}, ", existing[..pos].trim_end()),
            None => format!("{email}, "),
        };
        input.set_text(next_val);
        self.compose.ac_index = None;
        self.compose.ac_dismissed = false;
        self.focus = ft;
        self.dirty = true;
    }

    /// Esc / ✕: a stray Esc must not throw away a half-written mail, so a changed one is kept
    /// as a draft. It is in the local drafts folder before the compose window closes; the
    /// worker then takes it to the server. The window stays open if it cannot be stored.
    pub(super) fn request_close_compose(&mut self) {
        let draft = self.compose_to_draft();
        let keep = self.compose.has_unsaved(&draft) && !draft.account_id.is_empty();
        if keep {
            match self.store.record_local_draft(&draft) {
                Ok(saved) => {
                    // The continued draft has a new id: it stays the selected one, so that the
                    // next key does not go to its neighbour.
                    if draft.draft_id.is_some() && draft.draft_id == self.selected_id {
                        self.selected_id = Some(saved.id.clone());
                    }
                    self.worker.send(WorkerCmd::SaveDraft {
                        draft,
                        local_id: saved.id,
                    });
                }
                Err(err) => {
                    self.set_status(tf(
                        "mail.worker.draft.save_failed",
                        &[("err", &err.to_string())],
                    ));
                    return;
                }
            }
        }
        self.close_compose();
        if keep {
            self.reload_from_store();
            self.set_status(t("mail.app.compose.draft_saving"));
        }
    }

    /// The compose window's current content as a draft (also used to send it).
    pub(super) fn compose_to_draft(&self) -> OutgoingDraft {
        let split = |raw: &str| -> Vec<String> {
            raw.split([',', ';'])
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect()
        };
        OutgoingDraft {
            account_id: self.compose.account_id.clone(),
            to: split(self.compose.to.text()),
            cc: split(self.compose.cc.text()),
            bcc: split(self.compose.bcc.text()),
            subject: self.compose.subject.text().to_string(),
            body_text: self.compose.body.text(),
            in_reply_to: self.compose.in_reply_to.clone(),
            attachments: self.compose.attachments.clone(),
            draft_id: self.compose.draft_id.clone(),
            reply_to: self
                .account_configs
                .iter()
                .find(|a| a.id == self.compose.account_id)
                .and_then(|a| a.reply_to.clone()),
            html_signature: self.html_signature_for(&self.compose.account_id),
            sign: self.compose.sign,
            encrypt: self.compose.encrypt,
        }
    }

    /// Writes the open compose window to disk every few seconds while it changes, so a crash
    /// or a killed session doesn't lose a long mail; restored on the next start. A mail in
    /// which nothing was typed, or everything deleted, is not worth restoring: then an earlier
    /// snapshot goes too.
    pub(crate) fn autosave_compose(&mut self) {
        if !self.compose.open {
            return;
        }
        if self
            .compose_autosave
            .is_some_and(|(at, _)| at.elapsed() < COMPOSE_AUTOSAVE_INTERVAL)
        {
            return;
        }
        let draft = self.compose_to_draft();
        let hash = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            serde_json::to_string(&draft)
                .unwrap_or_default()
                .hash(&mut h);
            h.finish()
        };
        let unchanged = self.compose_autosave.is_some_and(|(_, prev)| prev == hash);
        self.compose_autosave = Some((Instant::now(), hash));
        if unchanged {
            return;
        }
        if !self.compose.has_unsaved(&draft) {
            remove_compose_autosave();
        } else if let Err(err) = write_compose_autosave(&draft) {
            warn!(error = %err, "compose autosave failed");
        }
    }

    /// The window is closing with compose open: write the snapshot now, the periodic one may
    /// be ten seconds behind. The next start reopens it.
    pub(crate) fn autosave_compose_now(&mut self) {
        self.compose_autosave = None;
        self.autosave_compose();
    }

    /// Opens a saved draft (server or local) in compose to continue it.
    pub(super) fn open_compose_edit_draft(&mut self) {
        let Some(id) = self.selected_message().map(|m| m.id.clone()) else {
            return;
        };
        let (draft, missing) = match continued_draft(&self.store, &id) {
            Ok(Some(found)) => found,
            Ok(None) => {
                // Replaced meanwhile, e.g. by the copy the server now has.
                self.reload_from_store();
                self.set_status(t("mail.app.compose.draft_gone"));
                return;
            }
            Err(err) => {
                self.set_status(tf(
                    "mail.app.compose.draft_open_failed",
                    &[("err", &err.to_string())],
                ));
                return;
            }
        };
        let account = self
            .accounts
            .iter()
            .find(|a| a.id == draft.account_id)
            .cloned();
        self.compose.restore_draft(&draft, account.as_ref());
        self.focus = if draft.to.is_empty() {
            FocusTarget::ComposeTo
        } else {
            FocusTarget::ComposeBody
        };
        self.compose.mark_pristine();
        match missing {
            None => self.set_status(t("mail.app.compose.draft_files_not_loaded")),
            Some(0) => {}
            Some(n) => self.set_status(tn("mail.app.compose.draft_files_missing", n)),
        }
        self.dirty = true;
    }

    pub(crate) fn open_mailto_intent(&mut self, intent: &vexel_mail_core::MailtoIntent) {
        let acc = self.default_compose_account();
        let sig = acc.as_ref().and_then(|a| self.signature_for(&a.id));
        self.compose
            .open_mailto(intent, acc.as_ref(), sig.as_deref());
        self.focus = if intent.to.is_empty() {
            FocusTarget::ComposeTo
        } else if intent.subject.is_empty() {
            FocusTarget::ComposeSubject
        } else {
            FocusTarget::ComposeBody
        };
        self.compose.mark_pristine();
        self.dirty = true;
    }

    /// Opens the mailto link that had to wait for a restored mail, once that one is closed and,
    /// if it was sent, can no longer be undone (compose would cover the button).
    pub(crate) fn open_waiting_mailto(&mut self) {
        if self.waiting_mailto.is_none()
            || self.any_modal_open()
            || self.pending_send.is_some()
            || !self.failed_drafts.is_empty()
        {
            return;
        }
        if let Some(intent) = self.waiting_mailto.take() {
            self.show_mail_mode();
            self.open_mailto_intent(&intent);
        }
    }

    /// Later starts of the program end up here (see [`crate::instance`]): the window comes to
    /// the front if the start brought an activation token, and a `mailto:` link opens compose.
    pub(crate) fn poll_instance_requests(&mut self) {
        let Some(rx) = self.instance_rx.as_ref() else {
            return;
        };
        let requests: Vec<_> = rx.try_iter().collect();
        for request in requests {
            if let (Some(token), Some(activation)) =
                (request.activation_token, self.activation.as_ref())
            {
                activation.activate::<Self>(self.window.wl_surface(), token);
            }
            let Some(uri) = request.mailto else {
                continue;
            };
            if self.context_menu.open {
                self.context_menu.close();
            }
            match parse_mailto_uri(&uri) {
                Some(_) if self.compose.open => {
                    self.set_status(t("mail.app.status.mailto_close_first"))
                }
                Some(_) if self.any_modal_open() => {
                    self.set_status(t("mail.app.status.mailto_dialog_open"))
                }
                Some(intent) => {
                    self.show_mail_mode();
                    self.open_mailto_intent(&intent);
                }
                None => self.set_status(tf("mail.app.status.mailto_invalid", &[("url", &uri)])),
            }
        }
    }

    /// Switches to the mail view for an action that belongs there (compose): like a click on
    /// "Mail", so the shared search field shows the mail search again.
    pub(super) fn show_mail_mode(&mut self) {
        if self.mode != AppMode::Mail {
            self.swap_search_for_mode(AppMode::Mail);
            self.mode = AppMode::Mail;
            self.reload_from_store();
        }
    }

    pub(crate) fn restore_failed_draft(&mut self) {
        if self.compose.open {
            return;
        }
        let Some(FailedDraft {
            outbox_id,
            draft,
            send_at,
        }) = self.failed_drafts.pop_front()
        else {
            return;
        };
        if let Some(id) = outbox_id {
            let taken = take_from_outbox(&self.store, &id, || write_compose_autosave(&draft));
            self.reload_from_store();
            if !taken {
                return;
            }
        }
        let account = self
            .accounts
            .iter()
            .find(|a| a.id == draft.account_id)
            .cloned();
        self.compose.restore_draft(&draft, account.as_ref());
        // A scheduled mail taken back for editing keeps its send time.
        if let Some(at) = send_at.filter(|at| *at > Utc::now()) {
            self.compose.schedule_open = true;
            self.compose
                .schedule_input
                .set_text(datetime_field_text(at.with_timezone(&Local).naive_local()));
        }
        self.focus = FocusTarget::ComposeBody;
        self.dirty = true;
    }

    /// Opens the dialog again for a change the server did not take, with what was typed.
    pub(crate) fn reopen_unsaved_edit(&mut self) {
        if self.any_modal_open() || !self.failed_drafts.is_empty() {
            return;
        }
        match self.unsaved_edits.pop_front() {
            Some(UnsavedEdit::Event {
                original,
                draft,
                error,
            }) => {
                self.event_modal.open_unsaved(&original, &draft, error);
                self.focus = FocusTarget::EventTitle;
            }
            Some(UnsavedEdit::Contact { contact, error }) => {
                self.contact_modal.open_edit(&contact);
                self.contact_modal.error_msg = Some(error);
                self.focus = FocusTarget::ContactName;
            }
            None => return,
        }
        self.dirty = true;
    }

    pub(super) fn select_message_by_id(&mut self, id: String) {
        if self.selected_id.as_deref() == Some(id.as_str()) {
            return;
        }
        self.reader_scroll = 0.0;
        // A half-typed quick reply belongs to the previous mail; never send it to this one.
        self.quick_reply_input.clear();
        self.reader_selection = None;
        self.reader_dragging = false;
        self.reader_find.current = 0;
        if self.focus == FocusTarget::QuickReply {
            self.focus = FocusTarget::None;
        }
        self.selected_id = Some(id);
        if let Some(idx) = self.selected_list_position() {
            self.selected_idx = idx;
        }
        self.selected_message = self
            .selected_id
            .as_deref()
            .and_then(|id| self.load_full(id));
        self.mark_selected_read();
        self.dirty = true;
    }

    /// Marks the open mail read here and on the server. It need not be in the list: the
    /// conversation in the reader also opens mails a row hides and mails of other folders.
    pub(super) fn mark_selected_read(&mut self) {
        if let Some(msg) = self.selected_message.clone() {
            self.set_unread_for(&msg, false);
        }
    }

    /// Shows a list row the way the mails behind it are stored now: with grouped threads it is
    /// unread or flagged as long as one of its conversation is.
    fn refresh_row_of(&mut self, message_id: &str) {
        let members = &self.thread_members;
        let Some((row, _)) = self.messages.iter_mut().find(|(m, _)| {
            m.id == message_id
                || members
                    .get(&m.id)
                    .is_some_and(|hidden| hidden.iter().any(|id| id == message_id))
        }) else {
            return;
        };
        if let Err(err) = super::threads::refresh_row(&self.store, row, members) {
            warn!(error = %err, "could not read the state of a list row");
        }
    }

    pub(super) fn step_selection(&mut self, delta: isize) {
        if self.messages.is_empty() {
            return;
        }
        let next = match self.selected_list_position() {
            Some(cur) => cur as isize + delta,
            // Selection was filtered out of the list: continue from where it used to be.
            None if delta > 0 => self.selected_idx as isize,
            None => self.selected_idx as isize + delta,
        };
        let next = next.clamp(0, (self.messages.len() - 1) as isize) as usize;
        let id = self.messages[next].0.id.clone();
        self.select_message_by_id(id);
        self.ensure_list_index_visible(next);
    }

    pub(super) fn ensure_list_index_visible(&mut self, idx: usize) {
        let s = ui_layout_scale(self.scale.factor() as f32);
        let card_h = if self.compact { 68.0 * s } else { 82.0 * s };
        let stride = card_h + 4.0 * s;
        let top = 6.0 * s + (idx as f32) * stride;
        let bottom = top + card_h;
        let view_h = self.renderer.list_viewport.h.max(card_h);
        if top < self.list_scroll {
            self.list_scroll = (top - 6.0 * s).max(0.0);
        } else if bottom > self.list_scroll + view_h {
            self.list_scroll =
                (bottom - view_h + 6.0 * s).clamp(0.0, self.renderer.list_max_scroll);
        }
    }

    /// Shows more cached mails and fetches older ones from the servers of the folders the
    /// current view lists.
    /// The open view's folders that can fetch older mail from a server.
    pub(super) fn server_folder_ids_for_selection(&self) -> Vec<String> {
        self.store
            .folders_for_selection(&self.selection)
            .unwrap_or_default()
            .into_iter()
            .filter(|f| {
                self.accounts.iter().any(|a| {
                    a.id == f.account_id
                        && matches!(a.protocol, ProtocolKind::Imap | ProtocolKind::Exchange365)
                })
            })
            .map(|f| f.id)
            .collect()
    }

    /// More mail behind the list: cached beyond the current limit, or on a server that hasn't
    /// said "nothing older" yet.
    pub(super) fn update_older_available(&mut self) {
        self.older_available = self.messages.len() >= self.list_limit
            || self
                .server_folder_ids_for_selection()
                .iter()
                .any(|id| !self.older_exhausted.contains(id));
    }

    pub(super) fn load_older_mail(&mut self) {
        self.list_limit += 100;
        let folder_ids = self.server_folder_ids_for_selection();
        self.reload_from_store();
        if folder_ids.is_empty() {
            self.set_status(t("mail.app.status.no_server_folder"));
            return;
        }
        self.syncing = true;
        self.worker.send(WorkerCmd::LoadOlder { folder_ids });
    }

    pub(super) fn search_on_server(&mut self) {
        let query = self.search_input.text().trim().to_string();
        if query.chars().count() < 2 {
            self.set_status(t("mail.app.status.search_too_short"));
            return;
        }
        self.syncing = true;
        self.worker.send(WorkerCmd::SearchServer { query });
    }

    pub(super) fn send_quick_reply(&mut self) {
        let body = self.quick_reply_input.text().trim().to_string();
        if body.is_empty() {
            return;
        }
        let Some(msg) = self.selected_message().cloned() else {
            return;
        };
        let draft = quick_reply_draft(&msg, body, self.answer_encrypted(&msg));
        self.quick_reply_input.clear();
        self.focus = FocusTarget::None;
        let label = tf(
            "mail.app.compose.sending_reply",
            &[("name", &msg.sender_name)],
        );
        self.enqueue_or_send_draft(draft, label);
    }

    /// Signing or encryption is on (from a reply to an encrypted mail, say), but the sender
    /// account has neither set up. It is not switched off behind the user's back: the mail
    /// may quote something that was encrypted.
    fn compose_lacks_crypto(&self) -> bool {
        (self.compose.sign || self.compose.encrypt)
            && self.crypto_label_for(&self.compose.account_id).is_none()
    }

    pub(super) fn send_compose(&mut self) {
        if self.compose.account_id.is_empty() {
            self.set_status(t("mail.app.compose.no_sender_account"));
            return;
        }
        if self.compose_lacks_crypto() {
            self.set_status(t("mail.app.compose.no_crypto"));
            return;
        }
        let draft = self.compose_to_draft();
        if draft.to.is_empty() {
            self.set_status(t("mail.app.compose.no_recipient"));
            self.focus = FocusTarget::ComposeTo;
            return;
        }
        let fields = [
            (&draft.to, FocusTarget::ComposeTo),
            (&draft.cc, FocusTarget::ComposeCc),
            (&draft.bcc, FocusTarget::ComposeBcc),
        ];
        for (list, field) in fields {
            if let Some(bad) = list
                .iter()
                .find(|r| !vexel_mail_core::model::is_plausible_recipient(r))
            {
                self.set_status(tf("mail.app.compose.invalid_address", &[("address", bad)]));
                self.focus = field;
                return;
            }
        }
        if self.compose.schedule_open && !self.compose.schedule_input.text().trim().is_empty() {
            let raw = self.compose.schedule_input.text().trim().to_string();
            let Some(ndt) = parse_local_datetime(&raw) else {
                self.set_status(t("mail.app.status.schedule_invalid"));
                self.focus = FocusTarget::ComposeSchedule;
                return;
            };
            let send_at = local_to_utc(ndt);
            if send_at <= Utc::now() {
                self.set_status(t("mail.app.status.schedule_invalid"));
                self.focus = FocusTarget::ComposeSchedule;
                return;
            }
            let id = format!("sched-{}", uuid::Uuid::new_v4());
            // Attachments are copied: the originals may be gone by the send time.
            let saved = stash_outbox_attachments(&id, &draft)
                .and_then(|queued| self.store.outbox_schedule(&id, &queued, send_at));
            if let Err(err) = saved {
                remove_outbox_files(&id);
                self.set_status(tf(
                    "mail.app.status.schedule_failed",
                    &[("err", &err.to_string())],
                ));
                return;
            }
            self.close_compose();
            self.reload_from_store();
            self.set_status(tf(
                "mail.app.status.scheduled",
                &[("when", &datetime_field_text(ndt))],
            ));
            return;
        }
        self.close_compose();
        self.enqueue_or_send_draft(draft, t("mail.app.status.sending_undo"));
    }

    pub(super) fn enqueue_or_send_draft(&mut self, draft: OutgoingDraft, label: String) {
        self.commit_pending_send();
        let window = std::time::Duration::from_secs(self.undo_send_secs);
        let outbox_id = format!("undo-{}", uuid::Uuid::new_v4());
        let due = Utc::now() + chrono::Duration::from_std(window).unwrap_or_default();
        // Parked in the outbox until it is sent, without an undo window too: survives a crash,
        // and the GUI's claim keeps a running daemon from sending it while it can still be
        // undone.
        let parked = self.store.outbox_schedule(&outbox_id, &draft, due).is_ok()
            && self
                .store
                .outbox_claim(&outbox_id, OUTBOX_CLAIM_LEASE)
                .unwrap_or(false);
        if parked {
            let now = Instant::now();
            self.pending_send = Some(PendingSend {
                outbox_id,
                draft,
                label,
                deadline: now + window,
                started: now,
            });
            self.dirty = true;
            if window.is_zero() {
                self.commit_pending_send();
            }
            return;
        }
        let _ = self.store.outbox_remove(&outbox_id);
        self.syncing = true;
        self.set_status(t("mail.app.compose.sending"));
        self.worker.send(WorkerCmd::SendDraft(draft));
    }

    pub(crate) fn commit_pending_send(&mut self) {
        let Some(ps) = self.pending_send.take() else {
            return;
        };
        // The worker sends it right away (and reopens compose if the server rejects it). It
        // stays in the outbox until it is sent: when the window is closed or the app dies in
        // the middle of that, the next start or the daemon sends it.
        self.syncing = true;
        self.set_status(t("mail.app.compose.sending"));
        self.sending_parked.insert(ps.outbox_id.clone());
        self.worker.send(WorkerCmd::SendParked {
            id: ps.outbox_id,
            draft: ps.draft,
        });
    }

    /// Whether Undo / Ctrl+Z means the pending send rather than the last move: whichever
    /// happened last.
    pub(crate) fn undo_targets_send(&self) -> bool {
        match (&self.pending_send, &self.undo) {
            (Some(ps), Some(batch)) => ps.started >= batch.started,
            (Some(_), None) => true,
            _ => false,
        }
    }

    pub(crate) fn tick_pending_send(&mut self) {
        if self
            .pending_send
            .as_ref()
            .is_some_and(|p| Instant::now() >= p.deadline)
        {
            self.commit_pending_send();
            self.dirty = true;
        }
    }

    pub(super) fn wizard_error(&mut self, msg: &str, focus: FocusTarget) {
        self.account_modal.error_msg = Some(msg.to_string());
        self.focus = focus;
        self.dirty = true;
    }

    /// "Weiter" on the address step: look the address up.
    pub(super) fn wizard_next(&mut self) {
        let m = &mut self.account_modal;
        if m.detecting {
            return;
        }
        let email = m.email.text().trim().to_string();
        let domain_ok = email
            .rsplit_once('@')
            .is_some_and(|(local, d)| !local.is_empty() && d.contains('.'));
        if !domain_ok {
            return self.wizard_error(
                &t("mail.app.account.not_an_address"),
                FocusTarget::AccountEmail,
            );
        }
        if m.name.text().trim().is_empty() {
            return self.wizard_error(
                &t("mail.app.account.name_missing"),
                FocusTarget::AccountName,
            );
        }
        m.error_msg = None;
        m.detecting = true;
        let (tx, rx) = std::sync::mpsc::channel();
        let waker = self.waker.clone();
        std::thread::spawn(move || {
            let _ = tx.send(vexel_mail_core::discover::discover(&email));
            if let Some(w) = waker {
                w.wake();
            }
        });
        self.discover_rx = Some(rx);
        self.dirty = true;
    }

    pub(crate) fn poll_discovery(&mut self) {
        let Some(rx) = self.discover_rx.as_ref() else {
            return;
        };
        let d = match rx.try_recv() {
            Ok(d) => d,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.discover_rx = None;
                self.account_modal.detecting = false;
                self.dirty = true;
                return;
            }
        };
        self.discover_rx = None;
        let m = &mut self.account_modal;
        m.detecting = false;
        if !m.open || m.step != WizardStep::Address {
            return;
        }
        m.tab = match d.kind {
            vexel_mail_core::discover::DiscoveredKind::Microsoft365 => AccountModalTab::Exchange365,
            vexel_mail_core::discover::DiscoveredKind::Imap => AccountModalTab::Imap,
        };
        m.imap_host.set_text(host_port(&d.imap_host, d.imap_port));
        m.smtp_host.set_text(host_port(&d.smtp_host, d.smtp_port));
        m.discovery = Some(d);
        m.step = WizardStep::SignIn;
        self.wizard_reset_advanced();
        self.dirty = true;
    }

    /// Opens the server fields when the servers are only guessed, the app registration when
    /// there is no default; focuses what comes next.
    pub(super) fn wizard_reset_advanced(&mut self) {
        let m = &mut self.account_modal;
        m.advanced = match m.tab {
            AccountModalTab::Imap => !m.discovery.as_ref().is_some_and(|d| d.confident),
            AccountModalTab::Exchange365 => !m.has_default_client_id,
        };
        self.focus = match m.tab {
            AccountModalTab::Imap => FocusTarget::AccountPassword,
            AccountModalTab::Exchange365 if m.advanced => FocusTarget::AccountM365ClientId,
            AccountModalTab::Exchange365 => FocusTarget::None,
        };
    }

    /// Stops a running Microsoft login or connection test of the wizard.
    pub(super) fn wizard_abort(&mut self) {
        if self.account_modal.busy || self.account_modal.m365_prompt.is_some() {
            self.worker.send(WorkerCmd::CancelOAuthLogin);
            self.syncing = false;
        }
        self.account_modal.busy = false;
        self.account_modal.m365_prompt = None;
    }

    /// Applies name, sender and colour of the last step and closes the wizard.
    pub(super) fn finish_wizard(&mut self) {
        let m = &self.account_modal;
        if let Some(cfg) = m.added.as_ref() {
            let out = finished_config(m, cfg);
            match out
                .color
                .as_deref()
                .and_then(|c| account_color_slot(Some(c)))
            {
                Some(slot) => self.account_colors.insert(out.id.clone(), slot),
                None => self.account_colors.remove(&out.id),
            };
            self.set_status(tf("mail.app.account.ready", &[("name", &out.name)]));
            self.worker.send(WorkerCmd::SaveAccountSettings {
                account_id: out.id,
                name: out.name,
                sender_name: out.sender_name,
                color: out.color,
                signature: out.signature,
                reply_to: out.reply_to,
                signature_html_file: out.signature_html_file,
                crypto: out.crypto,
                caldav_url: out.caldav_url,
                carddav_url: out.carddav_url,
            });
        }
        self.account_modal.open = false;
        self.account_modal.added = None;
        self.focus = self.focus_behind_dialog();
        self.dirty = true;
    }

    pub(super) fn close_wizard(&mut self) {
        if self.account_modal.step == WizardStep::Name {
            return self.finish_wizard();
        }
        self.wizard_abort();
        self.discover_rx = None;
        self.account_modal.detecting = false;
        self.account_modal.open = false;
        self.focus = self.focus_behind_dialog();
        self.dirty = true;
    }

    pub(super) fn submit_account_modal(&mut self) {
        if self.account_modal.busy {
            return;
        }
        self.account_modal.error_msg = None;
        let email = self.account_modal.email.text().trim().to_string();
        let password = self.account_modal.password.text().to_string();
        if password.is_empty() {
            return self.wizard_error(
                &t("mail.app.account.password_missing"),
                FocusTarget::AccountPassword,
            );
        }
        let (g_imap_h, g_imap_p, g_smtp_h, g_smtp_p) = guess_imap_smtp_hosts(&email);
        let imap_raw = self.account_modal.imap_host.text().trim();
        let (imap_host, imap_port) = if imap_raw.is_empty() {
            (g_imap_h, g_imap_p)
        } else {
            parse_host_port(imap_raw, 993)
        };
        let smtp_raw = self.account_modal.smtp_host.text().trim();
        let (smtp_host, smtp_port) = if smtp_raw.is_empty() {
            (g_smtp_h, g_smtp_p)
        } else {
            parse_host_port(smtp_raw, 587)
        };
        let label = default_label(&email, self.account_modal.discovery.as_ref());
        let mut acc_cfg = AccountConfig::new_imap(
            slugify_account_id(&email),
            label,
            email,
            imap_host,
            imap_port,
            smtp_host,
            smtp_port,
        );
        let me = self.account_modal.name.text().trim();
        acc_cfg.sender_name = (!me.is_empty()).then(|| me.to_string());
        self.account_modal.busy = true;
        self.syncing = true;
        self.set_status(t("mail.app.account.testing_imap"));
        self.worker.send(WorkerCmd::AddImapAccount {
            cfg: acc_cfg,
            password,
        });
    }

    pub(super) fn start_m365_login(&mut self, device_code: bool) {
        if self.account_modal.busy {
            return;
        }
        self.account_modal.error_msg = None;
        self.account_modal.m365_prompt = None;
        let typed = self.account_modal.m365_client_id.text().trim().to_string();
        let client_id = if typed.is_empty() {
            AppConfig::load_or_default().default_m365_client_id()
        } else {
            Some(typed)
        };
        let Some(client_id) = client_id else {
            self.account_modal.advanced = true;
            return self.wizard_error(
                &t("mail.app.account.client_id_missing"),
                FocusTarget::AccountM365ClientId,
            );
        };
        let tenant_raw = self.account_modal.m365_tenant_id.text().trim();
        let tenant_id = if tenant_raw.is_empty() {
            "common".to_string()
        } else {
            tenant_raw.to_string()
        };

        self.account_modal.busy = true;
        self.syncing = true;
        if device_code {
            self.set_status(t("mail.app.account.requesting_device_code"));
            self.worker.send(WorkerCmd::StartM365DeviceCodeLogin {
                tenant_id,
                client_id,
            });
        } else {
            self.set_status(t("mail.app.account.starting_pkce"));
            self.worker.send(WorkerCmd::StartM365PkceLogin {
                tenant_id,
                client_id,
            });
        }
    }

    /// Fields of the current wizard step in Tab order.
    pub(super) fn wizard_fields(&self) -> Vec<FocusTarget> {
        let m = &self.account_modal;
        match (m.step, m.tab) {
            (WizardStep::Address, _) => vec![FocusTarget::AccountName, FocusTarget::AccountEmail],
            (WizardStep::SignIn, AccountModalTab::Imap) if m.advanced => vec![
                FocusTarget::AccountPassword,
                FocusTarget::AccountImapHost,
                FocusTarget::AccountSmtpHost,
            ],
            (WizardStep::SignIn, AccountModalTab::Imap) => vec![FocusTarget::AccountPassword],
            (WizardStep::SignIn, AccountModalTab::Exchange365) if m.advanced => vec![
                FocusTarget::AccountM365ClientId,
                FocusTarget::AccountM365TenantId,
            ],
            (WizardStep::SignIn, AccountModalTab::Exchange365) => Vec::new(),
            (WizardStep::Name, _) => vec![FocusTarget::AccountLabel],
        }
    }

    pub(super) fn wizard_input(&mut self, focus: FocusTarget) -> Option<&mut TextInput> {
        let m = &mut self.account_modal;
        Some(match focus {
            FocusTarget::AccountName => &mut m.name,
            FocusTarget::AccountEmail => &mut m.email,
            FocusTarget::AccountPassword => &mut m.password,
            FocusTarget::AccountImapHost => &mut m.imap_host,
            FocusTarget::AccountSmtpHost => &mut m.smtp_host,
            FocusTarget::AccountM365ClientId => &mut m.m365_client_id,
            FocusTarget::AccountM365TenantId => &mut m.m365_tenant_id,
            FocusTarget::AccountLabel => &mut m.label,
            _ => return None,
        })
    }

    /// Enter: the step's main action.
    pub(super) fn wizard_primary(&mut self) {
        match (self.account_modal.step, self.account_modal.tab) {
            (WizardStep::Address, _) => self.wizard_next(),
            (WizardStep::SignIn, AccountModalTab::Imap) => self.submit_account_modal(),
            (WizardStep::SignIn, AccountModalTab::Exchange365) => self.start_m365_login(false),
            (WizardStep::Name, _) => self.finish_wizard(),
        }
    }

    /// The account a new mail is sent from: the one whose inbox or folder is open, else the
    /// one of the mail being read, else the first that can send (on-prem Exchange can't yet).
    pub(super) fn default_compose_account(&self) -> Option<Account> {
        let can_send = |a: &&Account| a.protocol != ProtocolKind::ExchangeOnPrem;
        let by_id = |id: &str| self.accounts.iter().find(|a| a.id == id).filter(can_send);
        match &self.selection {
            FolderSelection::AccountInbox(id)
            | FolderSelection::CustomFolder { account_id: id, .. } => by_id(id),
            _ => None,
        }
        .or_else(|| {
            self.selected_message()
                .filter(|_| self.mode == AppMode::Mail)
                .and_then(|m| by_id(&m.account_id))
        })
        .or_else(|| self.accounts.iter().find(can_send))
        .or_else(|| self.accounts.first())
        .cloned()
    }

    pub(super) fn open_compose_new(&mut self) {
        let acc = self.default_compose_account();
        let sig = acc.as_ref().and_then(|a| self.signature_for(&a.id));
        self.show_mail_mode();
        self.compose.open_new(acc.as_ref(), sig.as_deref());
        self.focus = FocusTarget::ComposeTo;
        self.compose.mark_pristine();
        self.dirty = true;
    }

    pub(super) fn open_compose_reply(&mut self) {
        let Some(msg) = self.selected_message().cloned() else {
            return;
        };
        if msg.folder_role == FolderRole::Drafts {
            self.open_compose_edit_draft();
            return;
        }
        let acc = self
            .accounts
            .iter()
            .find(|a| a.id == msg.account_id)
            .or_else(|| self.accounts.first())
            .cloned();
        let sig = acc.as_ref().and_then(|a| self.signature_for(&a.id));
        self.compose.open_reply(&msg, acc.as_ref(), sig.as_deref());
        self.inherit_encryption(&msg);
        self.focus = FocusTarget::ComposeBody;
        self.compose.mark_pristine();
        self.dirty = true;
    }

    pub(super) fn open_compose_reply_all(&mut self) {
        let Some(msg) = self.selected_message().cloned() else {
            return;
        };
        let acc = self
            .accounts
            .iter()
            .find(|a| a.id == msg.account_id)
            .or_else(|| self.accounts.first())
            .cloned();
        let sig = acc.as_ref().and_then(|a| self.signature_for(&a.id));
        self.compose
            .open_reply_all(&msg, acc.as_ref(), sig.as_deref());
        self.inherit_encryption(&msg);
        self.focus = FocusTarget::ComposeBody;
        self.compose.mark_pristine();
        self.dirty = true;
    }

    pub(super) fn open_compose_forward(&mut self) {
        let Some(msg) = self.selected_message().cloned() else {
            return;
        };
        let acc = self
            .accounts
            .iter()
            .find(|a| a.id == msg.account_id)
            .or_else(|| self.accounts.first())
            .cloned();
        let sig = acc.as_ref().and_then(|a| self.signature_for(&a.id));
        self.compose
            .open_forward(&msg, acc.as_ref(), sig.as_deref());
        self.inherit_encryption(&msg);
        let missing = msg.attachments.len() - self.compose.attachments.len();
        if missing > 0 {
            self.set_status(tn("mail.app.compose.forward_missing", missing));
        }
        self.focus = FocusTarget::ComposeTo;
        self.compose.mark_pristine();
        self.dirty = true;
    }

    pub(super) fn open_compose_to_email(&mut self, email: &str) {
        // A contact from an account's address book is written to from that account.
        let acc = self
            .contacts
            .iter()
            .filter(|c| c.email.eq_ignore_ascii_case(email))
            .find_map(|c| {
                self.accounts
                    .iter()
                    .find(|a| a.id == c.account_id && a.protocol != ProtocolKind::ExchangeOnPrem)
            })
            .cloned()
            .or_else(|| self.default_compose_account());
        let sig = acc.as_ref().and_then(|a| self.signature_for(&a.id));
        self.show_mail_mode();
        self.compose.open_new(acc.as_ref(), sig.as_deref());
        self.compose.to.set_text(email);
        self.focus = FocusTarget::ComposeSubject;
        self.compose.mark_pristine();
        self.dirty = true;
    }

    /// Shows an account on Einstellungen › Konten; saves the one shown first. Stays on it if
    /// that fails (the error is shown in the footer).
    pub(super) fn select_settings_account(&mut self, acc_id: &str) {
        if self.settings.form.account_id.as_deref() == Some(acc_id) {
            return;
        }
        if !self.save_manage_account() {
            return;
        }
        if let Some(cfg) = self.account_configs.iter().find(|a| a.id == acc_id) {
            self.settings.form.load(cfg);
        } else if let Some(acc) = self.accounts.iter().find(|a| a.id == acc_id) {
            // Cached, but not in config.toml (taken out by hand, or the file is unreadable):
            // start from the stored account.
            let mut cfg = vexel_mail_core::AccountConfig::new_imap(
                acc.id.clone(),
                acc.name.clone(),
                acc.email.clone(),
                "",
                993,
                "",
                465,
            );
            cfg.protocol = acc.protocol;
            self.settings.form.load(&cfg);
            self.settings.form.read_only = true;
        }
        if self.focus.is_account_form() {
            self.focus = FocusTarget::None;
        }
        self.settings.scroll = 0.0;
        self.dirty = true;
    }

    /// On Einstellungen › Konten, shows the first account if none (or a removed one) is shown.
    pub(super) fn ensure_settings_account(&mut self) {
        if !self.settings.open || self.settings.page != SettingsPage::Accounts {
            return;
        }
        let shown = self.settings.form.account_id.as_deref();
        if shown.is_some_and(|id| self.accounts.iter().any(|a| a.id == id)) {
            return;
        }
        self.settings.form.clear();
        if let Some(id) = self.accounts.first().map(|a| a.id.clone()) {
            self.select_settings_account(&id);
        }
    }

    pub(super) fn account_form_error(
        &mut self,
        msg: impl Into<String>,
        focus: FocusTarget,
    ) -> bool {
        self.settings.form.error = Some(msg.into());
        self.focus = focus;
        self.dirty = true;
        false
    }

    /// Saves Einstellungen › Konten if changed; `false` if a value is invalid.
    pub(super) fn save_manage_account(&mut self) -> bool {
        let form = &self.settings.form;
        let Some(acc_id) = form.account_id.clone() else {
            return true;
        };
        if !form.is_dirty() {
            return true;
        }
        let opt = |t: &TextInput| {
            let v = t.text().trim().to_string();
            (!v.is_empty()).then_some(v)
        };
        let Some(name) = opt(&form.name) else {
            return self.account_form_error(
                t("mail.app.account.label_missing"),
                FocusTarget::AccountManageName,
            );
        };
        // Same as the account name: not stored, so it keeps following the name.
        let sender_name = opt(&form.sender).filter(|n| *n != name);
        let reply_to = opt(&form.reply_to);
        if reply_to.as_deref().is_some_and(|r| !r.contains('@')) {
            return self.account_form_error(
                t("mail.app.account.reply_to_invalid"),
                FocusTarget::AccountManageReplyTo,
            );
        }
        let sig = form.signature.text();
        let sig = sig.trim_end();
        let signature = (!sig.trim().is_empty()).then(|| sig.to_string());
        let signature_html_file = opt(&form.sig_html);
        if let Some(path) = signature_html_file.as_deref() {
            if let Err(err) = vexel_mail_core::outgoing_html::load_html_signature(path) {
                return self.account_form_error(err.to_string(), FocusTarget::None);
            }
        }
        let crypto = form.crypto_value();
        let caldav_url = opt(&form.caldav);
        let carddav_url = opt(&form.carddav);
        for (url, ft) in [
            (&caldav_url, FocusTarget::AccountManageCalDav),
            (&carddav_url, FocusTarget::AccountManageCardDav),
        ] {
            if url.as_deref().is_some_and(|u| !u.starts_with("https://")) {
                return self.account_form_error(t("mail.app.account.dav_https"), ft);
            }
        }
        let color = form.color;
        let dav_changed = self
            .account_configs
            .iter()
            .find(|a| a.id == acc_id)
            .is_some_and(|a| a.caldav_url != caldav_url || a.carddav_url != carddav_url);
        match color {
            Some(slot) => self.account_colors.insert(acc_id.clone(), slot),
            None => self.account_colors.remove(&acc_id),
        };
        self.worker.send(WorkerCmd::SaveAccountSettings {
            account_id: acc_id,
            name,
            sender_name,
            color: color.map(|i| ACCOUNT_COLOR_KEYS[i].to_string()),
            signature,
            reply_to,
            signature_html_file,
            crypto,
            caldav_url,
            carddav_url,
        });
        if dav_changed {
            // Pick the new calendar/address book up right away.
            self.worker.send(WorkerCmd::SyncCalendarAndContacts);
        }
        self.settings.form.error = None;
        self.settings.form.mark_saved();
        self.dirty = true;
        true
    }

    /// Closes the settings window, saving the account shown; stays open if that fails.
    pub(super) fn close_settings(&mut self) {
        if !self.save_manage_account() {
            return;
        }
        self.settings.open = false;
        self.settings.form.confirm_remove = false;
        if self.focus.is_account_form() {
            self.focus = self.focus_behind_dialog();
        }
        self.dirty = true;
    }

    /// What gets the keys when the settings or the account wizard close: the mail being
    /// written, if there is one behind them.
    fn focus_behind_dialog(&self) -> FocusTarget {
        if self.compose.open {
            FocusTarget::ComposeBody
        } else {
            FocusTarget::None
        }
    }

    pub(super) fn pick_signature_file(&mut self) {
        if self.sig_picker.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let waker = self.waker.clone();
        std::thread::spawn(move || {
            let title = t("mail.app.picker.signature_title");
            let _ = tx.send(run_native_file_picker(&title, false));
            if let Some(w) = waker {
                w.wake();
            }
        });
        self.sig_picker = Some(rx);
    }

    pub(crate) fn poll_sig_picker(&mut self) {
        let Some(rx) = self.sig_picker.as_ref() else {
            return;
        };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => PickerResult::Unavailable,
        };
        self.sig_picker = None;
        match result {
            PickerResult::Picked(paths) => {
                if let Some(path) = paths.into_iter().next() {
                    match vexel_mail_core::outgoing_html::load_html_signature(&path) {
                        Ok(_) => {
                            self.settings.form.sig_html.set_text(&path);
                            self.settings.form.error = None;
                        }
                        Err(err) => self.settings.form.error = Some(err.to_string()),
                    }
                }
            }
            PickerResult::Cancelled => {}
            PickerResult::Unavailable => {
                self.settings.form.error = Some(t("mail.app.picker.none_found"))
            }
        }
        self.dirty = true;
    }

    pub(super) fn pick_or_toggle_attachment(&mut self) {
        if self.compose.attach_path_open {
            self.compose.attach_path_open = false;
            self.focus = FocusTarget::ComposeBody;
            self.dirty = true;
            return;
        }
        if self.attach_picker.is_some() {
            self.set_status(t("mail.app.picker.already_open"));
            return;
        }
        // The file dialog runs on its own thread: waiting for it on the UI thread froze the
        // window (no redraws, compositor "not responding") while the dialog was open.
        let (tx, rx) = std::sync::mpsc::channel();
        let waker = self.waker.clone();
        std::thread::spawn(move || {
            let title = t("mail.app.picker.attachment_title");
            let _ = tx.send(run_native_file_picker(&title, true));
            if let Some(w) = waker {
                w.wake();
            }
        });
        self.attach_picker = Some(rx);
        self.set_status(t("mail.app.picker.opened"));
    }

    /// "Speichern unter" for one attachment of the open mail (`Some(index)`) or all of them.
    pub(super) fn save_attachments(&mut self, which: Option<usize>) {
        if self.save_job.is_some() {
            self.set_status(t("mail.app.save.dialog_open"));
            return;
        }
        let Some(msg) = self.selected_message() else {
            return;
        };
        let items: Vec<save::SaveItem> = msg
            .attachments
            .iter()
            .enumerate()
            .filter(|(i, _)| which.is_none_or(|w| w == *i))
            .filter_map(|(_, a)| {
                let path = PathBuf::from(a.local_path.as_ref()?);
                path.is_file().then(|| save::SaveItem {
                    source: path,
                    filename: a.filename.clone(),
                })
            })
            .collect();
        if items.is_empty() {
            self.set_status(t("mail.app.save.not_local"));
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let waker = self.waker.clone();
        std::thread::spawn(move || {
            let _ = tx.send(save::run_save_job(items));
            if let Some(w) = waker {
                w.wake();
            }
        });
        self.save_job = Some(rx);
        self.set_status(t("mail.app.save.dialog_opened"));
    }

    /// Looks up the open mail's conversation when the mail or the cache changed.
    pub(crate) fn ensure_conversation(&mut self) {
        let key = self
            .selected_message
            .as_ref()
            .map(|m| (m.id.clone(), self.store_revision));
        if key == self.conversation_for {
            return;
        }
        self.conversation = match &key {
            Some((id, _)) => self.store.conversation_of(id, 30).unwrap_or_default(),
            None => Vec::new(),
        };
        self.conversation_for = key;
        self.dirty = true;
    }

    /// Retries the outbox every minute while mails wait in it (the worker skips the ones whose
    /// back-off hasn't passed yet).
    pub(crate) fn tick_outbox(&mut self) {
        if self.outbox.is_empty() || Instant::now() < self.next_outbox_flush {
            return;
        }
        self.next_outbox_flush = Instant::now() + OUTBOX_RETRY_INTERVAL;
        self.worker.send(WorkerCmd::FlushOutbox {
            force: false,
            report: false,
        });
    }

    /// Syncs everything regularly while the window is open; the daemon rests meanwhile.
    pub(crate) fn tick_full_sync(&mut self) {
        if self.accounts.is_empty() || Instant::now() < self.next_full_sync {
            return;
        }
        self.next_full_sync = Instant::now() + FULL_SYNC_INTERVAL;
        self.worker.send(WorkerCmd::SyncAll);
    }

    /// Desktop notification when a calendar event's reminder is due. Each occurrence is
    /// reminded once (remembered in the cache, also across restarts); one that started more
    /// than 5 minutes ago while the app was closed is skipped.
    ///
    /// Looks only when something changed (events, lead time) or the next reminder has come
    /// due, and then sets the timer for the one after: no query while nothing is pending.
    pub(crate) fn check_reminders(&mut self) {
        let utc_now = Utc::now();
        if !self.reminders_stale && self.next_reminder.is_none_or(|at| utc_now < at) {
            return;
        }
        self.reminders_stale = false;
        // The calendar's own search narrows `events`: then ask the cache for all of them.
        let all;
        let events: &[_] = if self.mode == AppMode::Calendar && !self.search_input.is_empty() {
            all = self.store.list_events("").unwrap_or_default();
            &all
        } else {
            &self.events
        };
        let (due, next) = due_reminders(events, self.reminder_default, utc_now);
        let mut texts = Vec::new();
        let mut shown = None;
        for ev in due {
            // Claimed before notifying: the daemon may be checking the same reminder.
            if !self
                .store
                .claim_reminder(&ev.id, ev.start_at)
                .unwrap_or(false)
            {
                continue;
            }
            texts.push(reminder_text(ev, utc_now));
        }
        for (summary, body) in texts {
            let to_front = self.bring_to_front_on_click();
            self.notifier.show(&summary, &body, to_front);
            shown = Some(summary);
        }
        self.next_reminder = next;
        if let Some(timer) = &self.reminder_timer {
            // Rounded up: a timer firing a moment early would find nothing due yet.
            timer.set(next.map(|at| at.timestamp() + i64::from(at.timestamp_subsec_nanos() > 0)));
        }
        if let Some(summary) = shown {
            self.set_status(format!("🔔 {summary}"));
        }
    }

    /// "Drucken / PDF" for the open mail: print view → PDF in Downloads (or the browser).
    pub(super) fn print_selected(&mut self) {
        if self.print_job.is_some() {
            self.set_status(t("mail.app.print.running"));
            return;
        }
        let Some(msg) = self.selected_message().cloned() else {
            return;
        };
        let attachments = msg
            .attachments
            .iter()
            .map(|a| a.filename.clone())
            .collect::<Vec<_>>()
            .join(", ");
        let html = vexel_mail_core::rich_html::print_view_html(
            &msg.subject,
            &[
                (t("mail.app.print.from").as_str(), msg.sender_display()),
                (t("mail.app.print.to").as_str(), msg.recipients.join(", ")),
                (t("mail.app.print.date").as_str(), msg.formatted_datetime()),
                (t("mail.app.print.attachments").as_str(), attachments),
            ],
            msg.body_html.as_deref(),
            &msg.body_text,
        );
        let path = match write_private_preview(&html) {
            Ok(p) => p,
            Err(err) => {
                self.set_status(tf(
                    "mail.app.print.view_failed",
                    &[("err", &err.to_string())],
                ));
                return;
            }
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let waker = self.waker.clone();
        let subject = msg.subject.clone();
        std::thread::spawn(move || {
            let _ = tx.send(print::run_print_job(path, subject));
            if let Some(w) = waker {
                w.wake();
            }
        });
        self.print_job = Some(rx);
        self.set_status(t("mail.app.print.creating"));
    }

    pub(crate) fn tick_spell(&mut self) {
        if !self.compose.open || !self.spell_enabled {
            return;
        }
        let lang = self.spell_lang.clone();
        let waker = self.waker.clone();
        let sp = self
            .spell
            .get_or_insert_with(|| spell::SpellChecker::start(&lang, waker));
        if sp.poll() {
            self.dirty = true;
        }
        sp.request(&self.compose.body.lines);
        if let Some(err) = sp.failed.clone() {
            if !self.spell_error_shown {
                self.spell_error_shown = true;
                self.set_status(err);
            }
        }
    }

    /// (row, byte range) of the word at the compose caret.
    pub(super) fn spell_word_at_caret(&self) -> Option<(usize, usize, usize)> {
        let (row, col) = (self.compose.body.row, self.compose.body.col);
        let line = self.compose.body.lines.get(row)?;
        spell::spell_tokens(line)
            .into_iter()
            .find(|&(a, b)| a <= col && col <= b)
            .map(|(a, b)| (row, a, b))
    }

    pub(super) fn spell_label(&self) -> String {
        match &self.spell {
            _ if !self.spell_enabled => t("mail.app.spell.label_off"),
            Some(sp) if sp.failed.is_some() => "ABC –".into(),
            _ => format!("ABC {}", self.spell_lang.split('_').next().unwrap_or("")),
        }
    }

    pub(crate) fn poll_print_job(&mut self) {
        let Some(rx) = self.print_job.as_ref() else {
            return;
        };
        let msg = match rx.try_recv() {
            Ok(msg) => msg,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => t("mail.app.print.failed"),
        };
        self.print_job = None;
        self.set_status(msg);
    }

    pub(crate) fn poll_save_job(&mut self) {
        let Some(rx) = self.save_job.as_ref() else {
            return;
        };
        let msg = match rx.try_recv() {
            Ok(msg) => msg,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => t("mail.app.save.failed"),
        };
        self.save_job = None;
        self.set_status(msg);
    }

    pub(crate) fn poll_attachment_picker(&mut self) {
        let Some(rx) = self.attach_picker.as_ref() else {
            return;
        };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => PickerResult::Unavailable,
        };
        self.attach_picker = None;
        if !self.compose.open {
            return;
        }
        let inline = std::mem::take(&mut self.attach_picker_inline);
        match result {
            PickerResult::Picked(paths) if inline => {
                let mut inserted = 0;
                for path in paths {
                    let p = std::path::Path::new(&path);
                    let is_image = p
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(|e| e.to_ascii_lowercase())
                        .is_some_and(|e| {
                            matches!(
                                e.as_str(),
                                "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "bmp"
                            )
                        });
                    if is_image {
                        let name = p
                            .file_stem()
                            .and_then(|n| n.to_str())
                            .map(String::from)
                            .unwrap_or_else(|| t("mail.app.compose.image_alt"))
                            .replace([']', '['], "");
                        // Markdown can't hold `)` or line breaks in the target.
                        if path.contains(')') || path.contains('\n') {
                            self.compose.attachments.push(path);
                        } else {
                            self.compose
                                .body
                                .insert_str(&format!("![{name}]({path})\n"));
                            inserted += 1;
                        }
                    } else if !self.compose.attachments.contains(&path) {
                        self.compose.attachments.push(path);
                    }
                }
                self.focus = FocusTarget::ComposeBody;
                self.set_status(if inserted > 0 {
                    tn("mail.app.compose.images_inserted", inserted)
                } else {
                    t("mail.app.compose.no_image")
                });
            }
            PickerResult::Picked(paths) => {
                let mut added = 0;
                for path in paths {
                    if !self.compose.attachments.contains(&path) {
                        self.compose.attachments.push(path);
                        added += 1;
                    }
                }
                if added > 0 {
                    self.set_status(tn("mail.app.compose.attachments_added", added));
                } else {
                    self.set_status(t("mail.app.compose.already_attached"));
                }
            }
            PickerResult::Cancelled => self.set_status(t("mail.app.compose.no_file_selected")),
            PickerResult::Unavailable => {
                // No native dialog installed: fall back to the inline path bar.
                self.compose.attach_path_open = true;
                self.focus = FocusTarget::ComposeAttachPath;
                self.set_status(t("mail.app.compose.enter_path"));
            }
        }
        self.dirty = true;
    }

    pub(super) fn confirm_attachment_path(&mut self) {
        let raw = self.compose.attach_path_input.text().trim().to_string();
        if raw.is_empty() {
            self.compose.attach_path_open = false;
            self.focus = FocusTarget::ComposeBody;
            self.dirty = true;
            return;
        }
        let expanded = if let Some(rest) = raw.strip_prefix("~/") {
            std::env::var("HOME")
                .map(|h| format!("{h}/{rest}"))
                .unwrap_or(raw)
        } else {
            raw
        };
        if !std::path::Path::new(&expanded).is_file() {
            self.set_status(tf(
                "mail.app.compose.file_not_found",
                &[("path", &expanded)],
            ));
            return;
        }
        if !self.compose.attachments.contains(&expanded) {
            self.compose.attachments.push(expanded.clone());
        }
        self.compose.attach_path_input.clear();
        self.compose.attach_path_open = false;
        self.focus = FocusTarget::ComposeBody;
        self.set_status(tf(
            "mail.app.compose.attachment_added",
            &[("path", &expanded)],
        ));
    }

    pub(super) fn submit_new_event(&mut self) {
        self.event_modal.error_msg = None;
        let title = self.event_modal.title.text().trim().to_string();
        if title.is_empty() {
            self.event_modal.error_msg = Some(t("mail.app.event.title_missing"));
            self.focus = FocusTarget::EventTitle;
            self.dirty = true;
            return;
        }
        let Some(date) = parse_local_date(self.event_modal.date.text()) else {
            self.event_modal.error_msg = Some(t("mail.app.event.date_format"));
            self.focus = FocusTarget::EventDate;
            self.dirty = true;
            return;
        };
        let one_day = self.event_modal.end_date.text().trim().is_empty();
        let end_date = if one_day {
            date
        } else {
            match parse_local_date(self.event_modal.end_date.text()) {
                Some(d) if d >= date => d,
                Some(_) => {
                    self.event_modal.error_msg = Some(t("mail.app.event.end_before_start"));
                    self.focus = FocusTarget::EventEndDate;
                    self.dirty = true;
                    return;
                }
                None => {
                    self.event_modal.error_msg = Some(t("mail.app.event.date_format"));
                    self.focus = FocusTarget::EventEndDate;
                    self.dirty = true;
                    return;
                }
            }
        };
        let all_day = self.event_modal.all_day;
        let (start_at, end_at) = if all_day {
            // Like synced all-day events: UTC-labelled midnights, the end exclusive.
            let midnight = |d: NaiveDate| d.and_time(NaiveTime::MIN).and_utc();
            (
                midnight(date),
                midnight(end_date + chrono::Duration::days(1)),
            )
        } else {
            let Ok(st) =
                NaiveTime::parse_from_str(self.event_modal.start_time.text().trim(), "%H:%M")
            else {
                self.event_modal.error_msg = Some(t("mail.app.event.start_format"));
                self.focus = FocusTarget::EventStart;
                self.dirty = true;
                return;
            };
            let Ok(et) =
                NaiveTime::parse_from_str(self.event_modal.end_time.text().trim(), "%H:%M")
            else {
                self.event_modal.error_msg = Some(t("mail.app.event.end_format"));
                self.focus = FocusTarget::EventEnd;
                self.dirty = true;
                return;
            };
            let start_at = local_to_utc(NaiveDateTime::new(date, st));
            let end_at = local_to_utc(super::event_end(end_date, one_day, et));
            if end_at <= start_at {
                self.event_modal.error_msg = Some(t("mail.app.event.end_before_start"));
                self.focus = FocusTarget::EventEnd;
                self.dirty = true;
                return;
            }
            (start_at, end_at)
        };

        let attendees: Vec<String> = self
            .event_modal
            .attendees
            .text()
            .split([',', ';'])
            .map(str::trim)
            .filter(|s| s.contains('@'))
            .map(String::from)
            .collect();

        let draft = NewEventDraft {
            account_id: self.event_modal.account_id.clone(),
            title,
            start_at,
            end_at,
            location: self.event_modal.location.text().trim().to_string(),
            attendees,
            body: self.event_modal.notes.text().trim().to_string(),
            body_appends: self.event_modal.notes_append,
            recurrence: self.event_modal.recurrence,
            all_day,
        };
        let editing = self.event_modal.editing.take();
        self.event_modal.open = false;
        self.focus = FocusTarget::None;
        self.syncing = true;
        self.set_status(t("mail.app.event.saving"));
        match editing {
            Some(original) => self.worker.send(WorkerCmd::UpdateEvent {
                original: Box::new(original),
                draft,
            }),
            None => self.worker.send(WorkerCmd::CreateEvent(draft)),
        }
    }

    pub(super) fn submit_new_contact(&mut self) {
        self.contact_modal.error_msg = None;
        let name = self.contact_modal.display_name.text().trim().to_string();
        let email = self.contact_modal.email.text().trim().to_string();
        if name.is_empty() && email.is_empty() {
            self.contact_modal.error_msg = Some(t("mail.app.event.contact_missing"));
            self.focus = FocusTarget::ContactName;
            self.dirty = true;
            return;
        }
        let base = self.contact_modal.editing.take();
        let account_id = base
            .as_ref()
            .map(|c| c.account_id.clone())
            .filter(|s| !s.is_empty())
            .or_else(|| self.accounts.first().map(|a| a.id.clone()))
            .unwrap_or_else(|| "local".into());
        let display_name = if name.is_empty() { email.clone() } else { name };
        let ct = Contact {
            id: base
                .as_ref()
                .map(|c| c.id.clone())
                .unwrap_or_else(|| format!("local-ct-{}", uuid::Uuid::new_v4())),
            account_id,
            remote_id: base
                .as_ref()
                .map(|c| c.remote_id.clone())
                .unwrap_or_default(),
            display_name,
            email,
            phone: self.contact_modal.phone.text().trim().to_string(),
            company: self.contact_modal.company.text().trim().to_string(),
            job_title: self.contact_modal.job_title.text().trim().to_string(),
            notes: self.contact_modal.notes.text().trim().to_string(),
            source: base
                .as_ref()
                .map(|c| c.source)
                .unwrap_or(ContactSource::Local),
        };
        self.contact_modal.open = false;
        self.focus = FocusTarget::None;
        self.worker.send(WorkerCmd::SaveContact(ct));
    }

    pub(super) fn pick_vcard_import(&mut self) {
        if self.vcard_picker.is_some() {
            return;
        }
        let title = t("mail.views.contacts.import_vcard");
        let (tx, rx) = std::sync::mpsc::channel();
        let waker = self.waker.clone();
        std::thread::spawn(move || {
            let _ = tx.send(run_native_file_picker(&title, false));
            if let Some(w) = waker {
                w.wake();
            }
        });
        self.vcard_picker = Some(rx);
    }

    pub(crate) fn poll_vcard_picker(&mut self) {
        let Some(rx) = self.vcard_picker.as_ref() else {
            return;
        };
        let res = match rx.try_recv() {
            Ok(r) => r,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.vcard_picker = None;
                return;
            }
        };
        self.vcard_picker = None;
        let PickerResult::Picked(paths) = res else {
            return;
        };
        let Some(path) = paths.into_iter().next() else {
            return;
        };
        let raw = match std::fs::read(&path) {
            Ok(raw) => raw,
            Err(err) => {
                self.set_status(tf(
                    "mail.app.status.vcard_read_failed",
                    &[("path", &path), ("err", &err.to_string())],
                ));
                return;
            }
        };
        // Older exports are often Latin-1.
        let raw = String::from_utf8(raw)
            .unwrap_or_else(|e| e.into_bytes().iter().map(|&b| b as char).collect());
        let parsed = vexel_mail_core::parse_vcards(&raw);
        // Importing the same file twice must not double the address book.
        // `contacts` holds only what the search in the view finds.
        let mut known = match self.store.contact_keys() {
            Ok(known) => known,
            Err(err) => {
                self.set_status(tf(
                    "mail.worker.contact.error",
                    &[("err", &err.to_string())],
                ));
                return;
            }
        };
        let mut skipped = 0usize;
        let account_id = self
            .accounts
            .first()
            .map(|a| a.id.clone())
            .unwrap_or_else(|| "local".into());
        let mut imported = 0usize;
        for vc in parsed {
            let email = vc.emails.into_iter().next().unwrap_or_default();
            if vc.full_name.trim().is_empty() && email.trim().is_empty() {
                continue;
            }
            if !known.insert(vexel_mail_core::store::contact_key(&vc.full_name, &email)) {
                skipped += 1;
                continue;
            }
            let ct = Contact {
                id: format!("local-ct-{}", uuid::Uuid::new_v4()),
                account_id: account_id.clone(),
                remote_id: String::new(),
                display_name: if vc.full_name.trim().is_empty() {
                    email.clone()
                } else {
                    vc.full_name
                },
                email,
                phone: vc.phones.into_iter().next().unwrap_or_default(),
                company: vc.org,
                job_title: vc.title,
                notes: vc.note,
                source: ContactSource::Local,
            };
            if self.store.upsert_contact(&ct).is_ok() {
                imported += 1;
            }
        }
        if imported > 0 {
            self.reload_from_store();
        }
        if imported > 0 || skipped > 0 {
            self.set_status(tf(
                "mail.app.status.vcard_imported",
                &[
                    ("count", &imported.to_string()),
                    ("skipped", &skipped.to_string()),
                ],
            ));
        } else {
            self.set_status(t("mail.app.status.vcard_empty"));
        }
    }

    pub(super) fn export_vcards(&mut self) {
        if self.contacts.is_empty() {
            self.set_status(t("mail.app.status.vcard_empty"));
            return;
        }
        let content = vexel_mail_core::contacts_to_vcards(&self.contacts);
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let dir = home
            .as_ref()
            .map(|h| h.join("Downloads"))
            .filter(|p| p.is_dir())
            .or(home)
            .unwrap_or_else(std::env::temp_dir);
        // Never overwrite an earlier export.
        let stamp = Local::now().format("%Y%m%d-%H%M%S");
        let written = [
            "vexel-contacts.vcf".to_string(),
            format!("vexel-contacts-{stamp}.vcf"),
        ]
        .into_iter()
        .map(|name| dir.join(name))
        .find_map(|target| {
            use std::io::Write;
            let file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&target);
            match file {
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => None,
                Err(err) => Some(Err(err)),
                Ok(mut f) => Some(f.write_all(content.as_bytes()).map(|()| target)),
            }
        })
        .unwrap_or_else(|| Err(std::io::ErrorKind::AlreadyExists.into()));
        match written {
            Ok(target) => self.set_status(tf(
                "mail.app.status.vcard_exported",
                &[
                    ("count", &self.contacts.len().to_string()),
                    ("path", &target.display().to_string()),
                ],
            )),
            Err(err) => self.set_status(tf(
                "mail.app.status.vcard_export_failed",
                &[("err", &err.to_string())],
            )),
        }
    }

    /// The mails an action applies to: [`Self::action_rows`], with grouped threads each row's
    /// whole conversation, all as they are stored (a row shows the conversation's combined
    /// unread/flag state, which is not any one mail's).
    pub(super) fn action_targets(&self) -> Vec<Message> {
        let rows = self.action_rows();
        if !self.group_threads {
            return rows;
        }
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let hidden = self.thread_members.get(&row.id);
            let ids = std::iter::once(&row.id).chain(hidden.into_iter().flatten());
            out.extend(ids.filter_map(|id| self.store.get_message(id).ok().flatten()));
        }
        out
    }

    /// The rows an action is about: the multi-selection (in list order), else the open mail.
    pub(super) fn action_rows(&self) -> Vec<Message> {
        if !self.multi_selected.is_empty() {
            return self
                .messages
                .iter()
                .filter(|(m, _)| self.multi_selected.contains(&m.id))
                .map(|(m, _)| m.clone())
                .collect();
        }
        self.selected_message().cloned().into_iter().collect()
    }

    pub(super) fn move_messages_to_folder(
        &mut self,
        message_ids: &[String],
        target_folder_id: &str,
    ) {
        let Some(dest) = self
            .folders
            .iter()
            .find(|f| f.id == target_folder_id)
            .cloned()
        else {
            return;
        };
        // Move exactly the mails the dialog was opened for, even if a background sync changed
        // the selection meanwhile.
        let moves: Vec<(String, String)> = message_ids
            .iter()
            .filter_map(|id| self.store.get_message(id).ok().flatten())
            .filter(|m| m.folder_id != dest.id && m.account_id == dest.account_id)
            .map(|m| (m.id, dest.id.clone()))
            .collect();
        if moves.is_empty() {
            return;
        }
        let label = tnf(
            "mail.app.move.moved_to",
            moves.len(),
            &[("folder", &dest.display_name())],
        );
        self.stage_moves(moves, label);
    }

    pub(super) fn move_selected_to_role(&mut self, target_role: FolderRole) {
        let targets = self.action_targets();
        if targets.is_empty() {
            return;
        }
        let role_label = target_role.label();
        let what = role_label
            .clone()
            .unwrap_or_else(|| t("mail.app.move.target_folder"));
        let mut dests: HashMap<String, Option<Folder>> = HashMap::new();
        let mut moves = Vec::new();
        let mut already = 0usize;
        let mut no_dest = 0usize;
        for msg in &targets {
            let dest = dests
                .entry(msg.account_id.clone())
                .or_insert_with(|| {
                    self.store
                        .folder_by_role(&msg.account_id, target_role)
                        .ok()
                        .flatten()
                })
                .clone();
            match dest {
                Some(d) if d.id == msg.folder_id => already += 1,
                Some(d) => moves.push((msg.id.clone(), d.id)),
                None => no_dest += 1,
            }
        }
        if moves.is_empty() {
            self.set_status(if no_dest > 0 {
                match &role_label {
                    Some(folder) => tf("mail.app.move.no_folder", &[("folder", folder)]),
                    None => t("mail.app.move.no_target_folder"),
                }
            } else if already == 1 {
                tf("mail.app.move.already_in", &[("folder", &what)])
            } else {
                tf("mail.app.move.all_already_in", &[("folder", &what)])
            });
            return;
        }
        let n = moves.len();
        let label = match target_role {
            FolderRole::Archive => tn("mail.app.move.archived", n),
            FolderRole::Trash => tn("mail.app.move.trashed", n),
            FolderRole::Spam => tn("mail.app.move.spam", n),
            FolderRole::Inbox => tn("mail.app.move.not_spam", n),
            _ => tnf("mail.app.move.moved", n, &[("folder", &what)]),
        };
        self.stage_moves(moves, label);
    }

    /// Hides the mails right away but moves them only when the undo window has passed (or the
    /// next move/exit commits it): until then, "Rückgängig" just shows them again.
    pub(super) fn stage_moves(&mut self, moves: Vec<(String, String)>, label: String) {
        self.commit_undo();
        self.multi_selected.clear();
        self.multi_anchor = None;
        self.multi_cursor = None;
        self.undo = Some(UndoBatch {
            moves,
            label,
            deadline: Instant::now() + UNDO_WINDOW,
            started: Instant::now(),
        });
        self.reload_from_store();
        self.dirty = true;
    }

    /// Carries out the staged moves: local cache now, server via the worker.
    pub(crate) fn commit_undo(&mut self) {
        let Some(batch) = self.undo.take() else {
            return;
        };
        let mut remote_moves = Vec::new();
        for (id, to_folder_id) in batch.moves {
            // Gone meanwhile (deleted by a sync) or moved elsewhere: nothing to do.
            let Some(msg) = self.store.get_message(&id).ok().flatten() else {
                continue;
            };
            let Some(tf) = self.store.folder_by_id(&to_folder_id).ok().flatten() else {
                continue;
            };
            if msg.folder_id == tf.id || self.store.move_message_to_folder(&id, &tf.id).is_err() {
                continue;
            }
            if matches!(
                msg.account_protocol,
                ProtocolKind::Imap | ProtocolKind::Exchange365
            ) {
                let _ = self.store.mark_remote_pending(&id);
                remote_moves.push(PendingMove {
                    account_id: msg.account_id,
                    message_id: msg.id,
                    from_remote: self.folder_remote_name(&msg.folder_id),
                    from_folder_id: msg.folder_id,
                    to_folder_id: tf.id,
                    to_remote: tf.remote_name,
                    remote_uid: msg.remote_uid,
                });
            }
        }
        if !remote_moves.is_empty() {
            self.worker.send(WorkerCmd::MoveMessages(remote_moves));
        }
        self.reload_from_store();
    }

    pub(super) fn undo_last(&mut self) {
        if !self.undo_targets_send() {
            return self.undo_last_move();
        }
        if let Some(ps) = self.pending_send.take() {
            let _ = self.store.outbox_remove(&ps.outbox_id);
            let acc = self
                .accounts
                .iter()
                .find(|a| a.id == ps.draft.account_id)
                .cloned();
            self.compose.restore_draft(&ps.draft, acc.as_ref());
            self.focus = FocusTarget::ComposeBody;
            self.set_status(t("mail.app.status.send_cancelled"));
        }
    }

    fn undo_last_move(&mut self) {
        let Some(batch) = self.undo.take() else {
            self.set_status(t("mail.app.status.undo_nothing"));
            return;
        };
        self.reload_from_store();
        // Select the restored list rows: with grouped threads, the mails of one conversation
        // are one row, which is a single selection again, not "2 messages selected".
        let mut rows: Vec<String> = Vec::new();
        for (id, _) in batch.moves {
            let row = self
                .thread_members
                .iter()
                .find(|(_, hidden)| hidden.contains(&id))
                .map_or(id, |(rep, _)| rep.clone());
            if !rows.contains(&row) {
                rows.push(row);
            }
        }
        if let Some(first) = rows.first().cloned() {
            self.selected_id = None;
            self.select_message_by_id(first);
            if rows.len() > 1 {
                self.multi_selected = rows.into_iter().collect();
            }
            if let Some(idx) = self.selected_list_position() {
                self.ensure_list_index_visible(idx);
            }
        }
        self.set_status(t("mail.app.status.undo_done"));
    }

    pub(crate) fn tick_undo(&mut self) {
        if self
            .undo
            .as_ref()
            .is_some_and(|u| Instant::now() >= u.deadline)
        {
            self.commit_undo();
            self.dirty = true;
        }
    }

    pub(super) fn clear_multi_selection(&mut self) {
        self.multi_selected.clear();
        self.multi_anchor = None;
        self.multi_cursor = None;
        self.dirty = true;
    }

    pub(super) fn list_index_of(&self, id: &str) -> Option<usize> {
        self.messages.iter().position(|(m, _)| m.id == id)
    }

    /// Ctrl-click: add/remove one mail.
    pub(super) fn toggle_multi(&mut self, id: String) {
        if self.multi_selected.is_empty() {
            if let Some(cur) = self.selected_id.clone() {
                if cur != id && self.list_index_of(&cur).is_some() {
                    self.multi_selected.insert(cur);
                }
            }
        }
        if !self.multi_selected.remove(&id) {
            self.multi_selected.insert(id.clone());
        }
        self.multi_anchor = self.list_index_of(&id);
        self.multi_cursor = self.multi_anchor;
        if self.multi_selected.len() == 1 {
            // A single remaining mail is just the normal selection again.
            let only = self.multi_selected.drain().next().unwrap_or(id);
            self.clear_multi_selection();
            self.select_message_by_id(only);
        }
        self.dirty = true;
    }

    /// Shift-click / Shift+↑↓: select the range from the anchor to `idx`.
    pub(super) fn select_range_to(&mut self, idx: usize) {
        if self.messages.is_empty() {
            return;
        }
        let idx = idx.min(self.messages.len() - 1);
        let anchor = self
            .multi_anchor
            .or_else(|| self.selected_list_position())
            .unwrap_or(idx);
        self.multi_anchor = Some(anchor);
        self.multi_cursor = Some(idx);
        let (lo, hi) = if anchor <= idx {
            (anchor, idx)
        } else {
            (idx, anchor)
        };
        self.multi_selected = self.messages[lo..=hi]
            .iter()
            .map(|(m, _)| m.id.clone())
            .collect();
        if self.multi_selected.len() == 1 {
            let id = self.messages[idx].0.id.clone();
            self.multi_selected.clear();
            self.select_message_by_id(id);
        }
        self.ensure_list_index_visible(idx);
        self.dirty = true;
    }

    pub(super) fn extend_selection(&mut self, delta: isize) {
        if self.messages.is_empty() {
            return;
        }
        let cur = self
            .multi_cursor
            .or_else(|| self.selected_list_position())
            .unwrap_or(0);
        let next = (cur as isize + delta).clamp(0, self.messages.len() as isize - 1) as usize;
        self.select_range_to(next);
    }

    pub(super) fn select_all_listed(&mut self) {
        if self.messages.len() < 2 {
            return;
        }
        self.multi_selected = self.messages.iter().map(|(m, _)| m.id.clone()).collect();
        self.multi_anchor = Some(0);
        self.multi_cursor = Some(self.messages.len() - 1);
        self.set_status(tn("mail.app.status.selected", self.multi_selected.len()));
    }

    pub(super) fn set_unread_for(&mut self, msg: &Message, unread: bool) {
        if msg.unread == unread || self.store.set_unread(&msg.id, unread).is_err() {
            return;
        }
        self.refresh_row_of(&msg.id);
        if let Some(sel) = self.selected_message.as_mut().filter(|m| m.id == msg.id) {
            sel.unread = unread;
        }
        if msg.folder_role == FolderRole::Inbox {
            let per_account = self
                .account_unread
                .entry(msg.account_id.clone())
                .or_insert(0);
            if unread {
                self.counts.unread_inbox += 1;
                *per_account += 1;
            } else {
                self.counts.unread_inbox = self.counts.unread_inbox.saturating_sub(1);
                *per_account = per_account.saturating_sub(1);
            }
        }
        if matches!(
            msg.account_protocol,
            ProtocolKind::Imap | ProtocolKind::Exchange365
        ) {
            self.worker.send(WorkerCmd::SendFlags {
                account_id: msg.account_id.clone(),
            });
        }
    }

    pub(super) fn set_flagged_for(&mut self, msg: &Message, flagged: bool) {
        if msg.flagged == flagged || self.store.set_flagged(&msg.id, flagged).is_err() {
            return;
        }
        self.refresh_row_of(&msg.id);
        if let Some(sel) = self.selected_message.as_mut().filter(|m| m.id == msg.id) {
            sel.flagged = flagged;
        }
        if flagged {
            self.counts.flagged_total += 1;
        } else {
            self.counts.flagged_total = self.counts.flagged_total.saturating_sub(1);
        }
        if matches!(
            msg.account_protocol,
            ProtocolKind::Imap | ProtocolKind::Exchange365
        ) {
            self.worker.send(WorkerCmd::SendFlags {
                account_id: msg.account_id.clone(),
            });
        }
    }

    pub(super) fn handle_hit(&mut self, hit: UiHit) {
        if self.context_menu.open {
            self.context_menu.close();
            if matches!(hit, UiHit::ContextMenuClose) {
                self.dirty = true;
                return;
            }
        }
        if self.armed_delete.is_some()
            && !matches!(
                hit,
                UiHit::DeleteContact(_)
                    | UiHit::DeleteEvent(_)
                    | UiHit::ComposeDiscard
                    | UiHit::FolderDelete(_)
                    | UiHit::OutboxDelete(_)
            )
        {
            self.armed_delete = None;
            self.dirty = true;
        }
        match hit {
            UiHit::ModalBackdrop => {}
            UiHit::SettingsOpen(page) => self.open_settings(page),
            UiHit::SettingsClose => self.close_settings(),
            UiHit::SettingsPage(page) => {
                if page != self.settings.page && !self.save_manage_account() {
                    return;
                }
                if self.focus.is_account_form() {
                    self.focus = FocusTarget::None;
                }
                self.settings.select_page(page);
                self.ensure_settings_account();
                self.dirty = true;
            }
            UiHit::SettingsSet(change) => self.apply_setting(change),
            UiHit::SettingsAddAccount => {
                if !self.save_manage_account() {
                    return;
                }
                self.close_settings();
                self.handle_hit(UiHit::AddAccountBtn);
            }
            UiHit::SettingsAccountColor(slot) => {
                self.settings.form.color = Some(slot);
                self.dirty = true;
            }
            UiHit::SettingsCrypto(choice) => {
                self.settings.form.crypto = choice;
                if choice == CryptoChoice::Off && self.focus == FocusTarget::AccountManageCrypto {
                    self.focus = FocusTarget::None;
                }
                self.dirty = true;
            }
            UiHit::SettingsPickSigHtml => self.pick_signature_file(),
            UiHit::SettingsClearSigHtml => {
                self.settings.form.sig_html.clear();
                self.dirty = true;
            }
            UiHit::SettingsRemoveAccount => {
                self.settings.form.confirm_remove = true;
                self.dirty = true;
            }
            UiHit::SettingsRemoveCancel => {
                self.settings.form.confirm_remove = false;
                self.dirty = true;
            }
            UiHit::SettingsRemoveConfirm => {
                self.settings.form.confirm_remove = false;
                if let Some(id) = self.settings.form.account_id.clone() {
                    self.worker.send(WorkerCmd::RemoveAccount(id));
                }
                self.dirty = true;
            }
            UiHit::ManageFolders => self.open_folder_modal(),
            UiHit::OpenConversationMessage(id) => {
                if !self.multi_selected.is_empty() {
                    self.clear_multi_selection();
                }
                self.select_message_by_id(id);
            }
            UiHit::AutoReplyOpen => {
                if let Some(id) = self.settings.form.account_id.clone() {
                    let ar = &mut self.account_modal.auto_reply;
                    ar.open = true;
                    ar.loading = true;
                    ar.account_id = id.clone();
                    ar.error_msg = None;
                    for input in [
                        &mut ar.start,
                        &mut ar.end,
                        &mut ar.internal,
                        &mut ar.external,
                    ] {
                        input.clear();
                    }
                    self.worker
                        .send(WorkerCmd::LoadAutoReply { account_id: id });
                    self.focus = FocusTarget::None;
                    self.dirty = true;
                }
            }
            UiHit::AutoReplyClose => {
                self.account_modal.auto_reply.open = false;
                self.focus = FocusTarget::None;
                self.dirty = true;
            }
            UiHit::AutoReplySetStatus(st) => {
                let ar = &mut self.account_modal.auto_reply;
                ar.status = st;
                if st == AutoReplyStatus::Scheduled && ar.start.text().trim().is_empty() {
                    // Sensible default: from now until tomorrow evening.
                    let now = Local::now();
                    ar.start.set_text(datetime_field_text(now.naive_local()));
                    let end = (now + chrono::Duration::days(1))
                        .date_naive()
                        .and_hms_opt(18, 0, 0)
                        .unwrap_or(now.naive_local());
                    ar.end.set_text(datetime_field_text(end));
                }
                self.dirty = true;
            }
            UiHit::AutoReplyCycleAudience => {
                let ar = &mut self.account_modal.auto_reply;
                ar.audience = ar.audience.next();
                self.dirty = true;
            }
            UiHit::AutoReplyField(ft) => {
                self.focus = ft;
                self.dirty = true;
            }
            UiHit::AutoReplySave => self.save_auto_reply(),
            UiHit::OpenOutbox => {
                self.outbox = self.visible_outbox();
                self.outbox_open = true;
                self.dirty = true;
            }
            UiHit::OutboxClose => {
                self.outbox_open = false;
                self.dirty = true;
            }
            UiHit::OutboxSendNow => {
                self.worker.send(WorkerCmd::FlushOutbox {
                    force: true,
                    report: true,
                });
                self.next_outbox_flush = Instant::now() + OUTBOX_RETRY_INTERVAL;
                self.set_status(t("mail.app.status.outbox_sending"));
            }
            UiHit::OutboxSendItem(id) => {
                self.worker.send(WorkerCmd::OutboxSendItem { id });
                self.set_status(t("mail.app.status.outbox_sending"));
            }
            UiHit::OutboxEdit(id) => {
                self.outbox_open = false;
                self.worker.send(WorkerCmd::OutboxTake { id });
                self.dirty = true;
            }
            UiHit::OutboxDelete(id) => {
                if self.confirm_destructive(UiHit::OutboxDelete(id.clone())) {
                    self.worker.send(WorkerCmd::OutboxDelete { id });
                }
            }
            UiHit::FolderModalClose => {
                self.folder_modal.open = false;
                self.focus = FocusTarget::None;
                self.dirty = true;
            }
            UiHit::FolderModalCycleAccount => {
                let remote: Vec<String> = self
                    .accounts
                    .iter()
                    .filter(|a| {
                        matches!(a.protocol, ProtocolKind::Imap | ProtocolKind::Exchange365)
                    })
                    .map(|a| a.id.clone())
                    .collect();
                if let Some(pos) = remote
                    .iter()
                    .position(|id| *id == self.folder_modal.account_id)
                {
                    self.folder_modal.account_id = remote[(pos + 1) % remote.len()].clone();
                } else if let Some(first) = remote.first() {
                    self.folder_modal.account_id = first.clone();
                }
                self.folder_modal.renaming = None;
                self.folder_modal.name.clear();
                self.folder_modal.error_msg = None;
                self.dirty = true;
            }
            UiHit::FolderFieldName => {
                self.focus = FocusTarget::FolderName;
                self.dirty = true;
            }
            UiHit::FolderRenameStart(id) => {
                if let Some(f) = self.folders.iter().find(|f| f.id == id) {
                    self.folder_modal.name.set_text(&f.name);
                    self.folder_modal.renaming = Some(id);
                    self.folder_modal.error_msg = None;
                    self.focus = FocusTarget::FolderName;
                    self.dirty = true;
                }
            }
            UiHit::FolderDelete(id) => {
                if self.confirm_destructive(UiHit::FolderDelete(id.clone())) {
                    if matches!(&self.selection, FolderSelection::CustomFolder { folder_id, .. } if *folder_id == id)
                    {
                        self.handle_hit(UiHit::SelectFolder(FolderSelection::UnifiedInbox));
                    }
                    if self.folder_modal.renaming.as_deref() == Some(id.as_str()) {
                        self.folder_modal.renaming = None;
                        self.folder_modal.name.clear();
                    }
                    self.worker.send(WorkerCmd::DeleteFolder { folder_id: id });
                    self.set_status(t("mail.app.folder.deleting"));
                }
            }
            UiHit::FolderSubmit => self.submit_folder_modal(),
            UiHit::SetMode(m) => {
                if m == AppMode::Calendar && self.mode != AppMode::Calendar {
                    let today = Local::now().date_naive();
                    self.cal_year = today.year();
                    self.cal_month = today.month();
                    self.cal_scroll_target = Some(today);
                    self.cal_picked_day = None;
                    // The list opens at today: so do the details, unless something still to
                    // come was selected before.
                    let now = Utc::now();
                    let over =
                        |id: &String| self.events.iter().any(|e| e.id == *id && e.end_at <= now);
                    if self.selected_event_id.as_ref().is_some_and(over) {
                        self.selected_event_id = None;
                    }
                }
                self.swap_search_for_mode(m);
                self.mode = m;
                self.focus = FocusTarget::None;
                self.reload_from_store();
                if matches!(m, AppMode::Calendar | AppMode::Contacts)
                    && self.events.is_empty()
                    && self
                        .accounts
                        .iter()
                        .any(|a| a.protocol == ProtocolKind::Exchange365)
                {
                    self.worker.send(WorkerCmd::SyncCalendarAndContacts);
                }
            }
            UiHit::ComposeBtn => self.open_compose_new(),
            UiHit::NewEventBtn => {
                let default_acc = self
                    .accounts
                    .iter()
                    .find(|a| a.protocol == ProtocolKind::Exchange365)
                    .or_else(|| self.accounts.first())
                    .map(|a| a.id.clone())
                    .unwrap_or_default();
                let day = self
                    .cal_picked_day
                    .unwrap_or_else(|| Local::now().date_naive());
                self.event_modal.open_fresh(default_acc, day);
                self.focus = FocusTarget::EventTitle;
                self.dirty = true;
            }
            UiHit::NewContactBtn => {
                self.contact_modal.open_fresh();
                self.focus = FocusTarget::ContactName;
                self.dirty = true;
            }
            UiHit::SyncBtn => {
                self.syncing = true;
                self.set_status(t("mail.app.status.syncing"));
                if matches!(self.mode, AppMode::Calendar | AppMode::Contacts) {
                    self.worker.send(WorkerCmd::SyncCalendarAndContacts);
                } else {
                    self.worker.send(WorkerCmd::SyncAll);
                }
            }
            UiHit::AddAccountBtn => {
                // An open compose window stays as it is behind the wizard.
                self.move_modal.open = false;
                self.account_modal.open_fresh();
                self.account_modal.has_default_client_id = AppConfig::load_or_default()
                    .default_m365_client_id()
                    .is_some();
                self.focus = FocusTarget::AccountName;
                self.dirty = true;
            }
            UiHit::SearchBox => {
                self.focus = FocusTarget::Search;
                self.dirty = true;
            }
            UiHit::ClearField(target) => {
                if let Some(input) = self.text_input_mut(target) {
                    input.clear();
                }
                self.focus = target;
                self.dirty = true;
            }
            UiHit::SearchClear => {
                self.search_input.clear();
                self.list_scroll = 0.0;
                self.focus = FocusTarget::Search;
                self.reload_from_store();
            }
            UiHit::SelectFolder(sel) => {
                if let FolderSelection::CustomFolder {
                    ref account_id,
                    ref folder_id,
                } = sel
                {
                    self.worker.send(WorkerCmd::SyncFolder {
                        account_id: account_id.clone(),
                        folder_id: folder_id.clone(),
                    });
                }
                self.selection = sel;
                self.list_limit = DEFAULT_LIST_LIMIT;
                self.list_scroll = 0.0;
                self.reader_scroll = 0.0;
                self.focus = FocusTarget::None;
                self.reset_selection();
                self.reload_from_store();
            }
            UiHit::SetFilter(flt) => {
                self.filter = flt;
                self.list_limit = DEFAULT_LIST_LIMIT;
                self.list_scroll = 0.0;
                self.reset_selection();
                self.reload_from_store();
            }
            UiHit::ToggleThreads => {
                self.group_threads = !self.group_threads;
                let on = self.group_threads;
                self.update_config(|cfg| cfg.group_threads = on);
                self.list_scroll = 0.0;
                self.clear_multi_selection();
                self.reload_from_store();
                self.dirty = true;
            }
            UiHit::SelectMessage(id) => {
                self.focus = FocusTarget::None;
                if self.modifiers.ctrl {
                    self.toggle_multi(id);
                } else if self.modifiers.shift {
                    if let Some(idx) = self.list_index_of(&id) {
                        self.select_range_to(idx);
                    }
                } else {
                    if !self.multi_selected.is_empty() {
                        self.clear_multi_selection();
                    }
                    self.select_message_by_id(id);
                }
            }
            UiHit::LoadOlder => self.load_older_mail(),
            UiHit::SearchServer => self.search_on_server(),
            UiHit::ReplyBtn => self.open_compose_reply(),
            UiHit::ReplyAllBtn => self.open_compose_reply_all(),
            UiHit::ForwardBtn => self.open_compose_forward(),
            UiHit::MoveBtn => {
                let targets = self.action_targets();
                if let Some(first) = targets.first() {
                    let account_id = first.account_id.clone();
                    if targets.iter().any(|m| m.account_id != account_id) {
                        self.set_status(t("mail.app.move.cross_account"));
                        return;
                    }
                    let from = first.folder_id.clone();
                    self.move_modal.from_folder_id =
                        targets.iter().all(|m| m.folder_id == from).then_some(from);
                    self.move_modal.message_ids = targets.into_iter().map(|m| m.id).collect();
                    self.move_modal.account_id = account_id;
                    self.move_modal.open = true;
                    self.dirty = true;
                }
            }
            UiHit::MoveModalClose => {
                self.move_modal.open = false;
                self.dirty = true;
            }
            UiHit::MoveToFolder(folder_id) => {
                self.move_modal.open = false;
                let ids = std::mem::take(&mut self.move_modal.message_ids);
                self.move_messages_to_folder(&ids, &folder_id);
            }
            UiHit::FlagBtn => {
                let targets = self.action_targets();
                if !targets.is_empty() {
                    let flag = !targets.iter().all(|m| m.flagged);
                    for msg in &targets {
                        self.set_flagged_for(msg, flag);
                    }
                    let n = targets.len();
                    self.set_status(if flag {
                        tn("mail.app.move.flagged", n)
                    } else {
                        tn("mail.app.move.unflagged", n)
                    });
                }
            }
            UiHit::ToggleUnreadBtn => {
                let targets = self.action_targets();
                if !targets.is_empty() {
                    // Any unread among them → all read; all read → all unread.
                    let unread = !targets.iter().any(|m| m.unread);
                    for msg in &targets {
                        self.set_unread_for(msg, unread);
                    }
                    let n = targets.len();
                    self.set_status(if unread {
                        tn("mail.app.move.marked_unread", n)
                    } else {
                        tn("mail.app.move.marked_read", n)
                    });
                }
            }
            UiHit::ArchiveBtn => self.move_selected_to_role(FolderRole::Archive),
            UiHit::DeleteBtn => self.move_selected_to_role(FolderRole::Trash),
            UiHit::SpamBtn => {
                // Moving to/out of the junk folder is what the servers learn from (Exchange,
                // rspamd/Dovecot "learn on move", Gmail, mailbox.org, …).
                let targets = self.action_targets();
                if !targets.is_empty() && targets.iter().all(|m| m.folder_role == FolderRole::Spam)
                {
                    self.move_selected_to_role(FolderRole::Inbox);
                } else {
                    self.move_selected_to_role(FolderRole::Spam);
                }
            }
            UiHit::PrintBtn => self.print_selected(),
            UiHit::OpenEncrypted => self.open_encrypted(),
            UiHit::ComposeToggleSign => {
                self.compose.sign = !self.compose.sign;
                self.dirty = true;
            }
            UiHit::ComposeToggleEncrypt => {
                self.compose.encrypt = !self.compose.encrypt;
                if self.compose.encrypt && !self.compose.bcc.text().trim().is_empty() {
                    self.set_status(t("mail.app.status.bcc_hidden"));
                }
                self.dirty = true;
            }
            UiHit::AccountManageFieldCrypto => {
                self.focus = FocusTarget::AccountManageCrypto;
                self.dirty = true;
            }
            UiHit::AccountManageFieldSender => {
                self.focus = FocusTarget::AccountManageSender;
                self.dirty = true;
            }
            UiHit::SpellToggle => {
                if self.spell.as_ref().and_then(|s| s.failed.clone()).is_some() {
                    let err = self.spell.as_ref().and_then(|s| s.failed.clone());
                    self.set_status(err.unwrap_or_default());
                } else {
                    self.spell_enabled = !self.spell_enabled;
                    self.set_status(if self.spell_enabled {
                        tf("mail.app.spell.on", &[("lang", &self.spell_lang)])
                    } else {
                        t("mail.app.spell.off")
                    });
                }
                self.focus = FocusTarget::ComposeBody;
            }
            UiHit::SpellReplace(word) => {
                if let Some((row, a, b)) = self.spell_word_at_caret() {
                    let line = &mut self.compose.body.lines[row];
                    line.replace_range(a..b, &word);
                    self.compose.body.col = a + word.len();
                    self.compose.body.anchor = None;
                }
                self.focus = FocusTarget::ComposeBody;
                self.dirty = true;
            }
            UiHit::SpellAddWord => {
                if let Some((row, a, b)) = self.spell_word_at_caret() {
                    let word = self.compose.body.lines[row][a..b].to_string();
                    if let Some(sp) = self.spell.as_mut() {
                        match sp.add_to_dictionary(&word) {
                            Ok(()) => {
                                self.set_status(tf("mail.app.spell.word_added", &[("word", &word)]))
                            }
                            Err(err) => self.set_status(tf(
                                "mail.app.spell.dictionary_error",
                                &[("err", &err.to_string())],
                            )),
                        }
                    }
                }
                self.focus = FocusTarget::ComposeBody;
                self.dirty = true;
            }
            UiHit::Undo => self.undo_last(),
            UiHit::ClearSelection => self.clear_multi_selection(),
            UiHit::ToastBody => {}
            UiHit::OpenHtmlInBrowser => {
                if let Some(msg) = self.selected_message().cloned() {
                    if let Some(ref html) = msg.body_html {
                        let safe = sanitize_html_for_browser(&msg.subject, html);
                        match write_private_preview(&safe) {
                            Ok(preview_path) => {
                                spawn_detached(Command::new("xdg-open").arg(&preview_path));
                                self.set_status(t("mail.app.status.html_opening"));
                            }
                            Err(err) => self.set_status(tf(
                                "mail.app.status.html_failed",
                                &[("err", &err.to_string())],
                            )),
                        }
                    }
                }
            }
            UiHit::OpenUrl(url) if url.to_ascii_lowercase().starts_with("mailto:") => {
                // We are the mail client: handle mailto links in mails ourselves instead of
                // letting xdg-open start a second vexel-mail instance.
                match parse_mailto_uri(&url) {
                    Some(intent) if !self.compose.open => self.open_mailto_intent(&intent),
                    Some(_) => self.set_status(t("mail.app.status.mailto_close_first")),
                    None => self.set_status(tf("mail.app.status.mailto_invalid", &[("url", &url)])),
                }
            }
            UiHit::OpenUrl(url) => {
                spawn_detached(Command::new("xdg-open").arg(&url));
                self.set_status(tf("mail.app.status.opening_link", &[("url", &url)]));
            }
            UiHit::OpenAttachment(path) => {
                spawn_detached(Command::new("xdg-open").arg(&path));
                self.set_status(tf("mail.app.status.opening_attachment", &[("path", &path)]));
            }
            UiHit::SaveAttachment(idx) => self.save_attachments(Some(idx)),
            UiHit::SaveAllAttachments => self.save_attachments(None),
            UiHit::QuickReplyBox => {
                self.focus = FocusTarget::QuickReply;
                self.dirty = true;
            }
            UiHit::QuickReplySend => self.send_quick_reply(),
            UiHit::ComposeDiscard => {
                // Esc/✕ keep the text as a draft; this button throws it away, so a click on
                // a non-empty window needs a second one.
                if !self.compose_to_draft().has_content()
                    || self.confirm_destructive(UiHit::ComposeDiscard)
                {
                    self.close_compose();
                    self.set_status(t("mail.app.compose.draft_discarded"));
                }
            }
            UiHit::ComposeSaveDraft => self.request_close_compose(),
            UiHit::ComposeToggleSchedule => {
                self.compose.schedule_open = !self.compose.schedule_open;
                if self.compose.schedule_open {
                    if self.compose.schedule_input.text().trim().is_empty() {
                        let soon = (Local::now() + chrono::Duration::hours(1)).naive_local();
                        self.compose
                            .schedule_input
                            .set_text(datetime_field_text(soon));
                    }
                    self.focus = FocusTarget::ComposeSchedule;
                } else if self.focus == FocusTarget::ComposeSchedule {
                    self.focus = FocusTarget::ComposeBody;
                }
                self.dirty = true;
            }
            UiHit::ComposeScheduleField => {
                self.focus = FocusTarget::ComposeSchedule;
                self.dirty = true;
            }
            UiHit::EditDraft => self.open_compose_edit_draft(),
            UiHit::ComposeClose => self.request_close_compose(),
            UiHit::ComposeFieldTo => {
                self.focus = FocusTarget::ComposeTo;
                self.dirty = true;
            }
            UiHit::ComposeCycleAccount => {
                if self.accounts.len() > 1 {
                    let cur = self
                        .accounts
                        .iter()
                        .position(|a| a.id == self.compose.account_id)
                        .unwrap_or(0);
                    let next = (cur + 1) % self.accounts.len();
                    let acc = self.accounts[next].clone();
                    let old_sig = self.signature_for(&self.compose.account_id);
                    let new_sig = self.signature_for(&acc.id);
                    self.compose
                        .switch_account(&acc, old_sig.as_deref(), new_sig.as_deref());
                    self.compose_goal_x = None;
                    if self.compose_lacks_crypto() {
                        self.set_status(t("mail.app.compose.no_crypto"));
                    } else {
                        self.set_status(tf("mail.app.compose.sender", &[("email", &acc.email)]));
                    }
                }
            }
            UiHit::ComposeFieldCc => {
                self.focus = FocusTarget::ComposeCc;
                self.dirty = true;
            }
            UiHit::ComposeFieldBcc => {
                self.focus = FocusTarget::ComposeBcc;
                self.dirty = true;
            }
            UiHit::ComposeFieldSubject => {
                self.focus = FocusTarget::ComposeSubject;
                self.dirty = true;
            }
            UiHit::ComposeAddAttachment => {
                self.attach_picker_inline = false;
                self.pick_or_toggle_attachment();
            }
            UiHit::ComposeInsertImage => {
                if self.compose.attach_path_open {
                    self.compose.attach_path_open = false;
                }
                if self.attach_picker.is_none() {
                    self.attach_picker_inline = true;
                }
                self.pick_or_toggle_attachment();
            }
            UiHit::ComposeRemoveAttachment(idx) => {
                if idx < self.compose.attachments.len() {
                    self.compose.attachments.remove(idx);
                    self.dirty = true;
                }
            }
            UiHit::ComposeAttachPathField => {
                self.focus = FocusTarget::ComposeAttachPath;
                self.dirty = true;
            }
            UiHit::ComposeAttachPathConfirm => self.confirm_attachment_path(),
            UiHit::ComposePickAutocomplete(ft, email) => self.pick_autocomplete(ft, &email),
            UiHit::ComposeFieldBody => {
                self.focus = FocusTarget::ComposeBody;
                self.compose_goal_x = None;
                let (px, py) = self.pointer_pos;
                let bs = self.scale.factor() as f32;
                if let Some((row, col)) = self.renderer.compose_click_to_caret(
                    px,
                    py,
                    &self.compose.body,
                    &mut self.text_engine,
                    &self.theme,
                    bs,
                ) {
                    if self.modifiers.shift {
                        if self.compose.body.anchor.is_none() {
                            self.compose.body.anchor =
                                Some((self.compose.body.row, self.compose.body.col));
                        }
                    } else {
                        self.compose.body.anchor = None;
                    }
                    self.compose.body.row = row;
                    self.compose.body.col = col;
                }
                self.dirty = true;
            }
            UiHit::ComposeFormatBtn(fmt) => {
                self.focus = FocusTarget::ComposeBody;
                self.compose.body.apply_format(fmt);
                self.dirty = true;
            }
            UiHit::ComposeClearField(target) => {
                match target {
                    FocusTarget::ComposeTo => self.compose.to.clear(),
                    FocusTarget::ComposeCc => self.compose.cc.clear(),
                    FocusTarget::ComposeBcc => self.compose.bcc.clear(),
                    FocusTarget::ComposeSubject => self.compose.subject.clear(),
                    _ => {}
                }
                self.focus = target;
                self.dirty = true;
            }
            UiHit::ComposeSend => self.send_compose(),
            UiHit::AccountClose | UiHit::AccountCancel => self.close_wizard(),
            UiHit::AccountWizardNext => self.wizard_next(),
            UiHit::AccountWizardBack => {
                self.wizard_abort();
                self.account_modal.password.clear();
                self.account_modal.step = WizardStep::Address;
                self.account_modal.error_msg = None;
                self.focus = FocusTarget::AccountEmail;
                self.dirty = true;
            }
            UiHit::AccountSwitchKind => {
                self.wizard_abort();
                let m = &mut self.account_modal;
                m.tab = match m.tab {
                    AccountModalTab::Imap => AccountModalTab::Exchange365,
                    AccountModalTab::Exchange365 => AccountModalTab::Imap,
                };
                m.error_msg = None;
                self.wizard_reset_advanced();
                // Microsoft's servers don't take a password: show IMAP's fields.
                if self.account_modal.tab == AccountModalTab::Imap
                    && self.account_modal.discovery.as_ref().is_some_and(|d| {
                        d.kind == vexel_mail_core::discover::DiscoveredKind::Microsoft365
                    })
                {
                    self.account_modal.advanced = true;
                }
                self.dirty = true;
            }
            UiHit::AccountToggleAdvanced => {
                self.account_modal.advanced = !self.account_modal.advanced;
                self.dirty = true;
            }
            UiHit::AccountFieldLabel => {
                self.focus = FocusTarget::AccountLabel;
                self.dirty = true;
            }
            UiHit::AccountColor(slot) => {
                self.account_modal.color = Some(slot);
                self.dirty = true;
            }
            UiHit::AccountFinish => self.finish_wizard(),
            UiHit::AccountFieldEmail => {
                self.focus = FocusTarget::AccountEmail;
                self.dirty = true;
            }
            UiHit::AccountFieldName => {
                self.focus = FocusTarget::AccountName;
                self.dirty = true;
            }
            UiHit::AccountFieldImap => {
                self.focus = FocusTarget::AccountImapHost;
                self.dirty = true;
            }
            UiHit::AccountFieldSmtp => {
                self.focus = FocusTarget::AccountSmtpHost;
                self.dirty = true;
            }
            UiHit::AccountFieldPassword => {
                self.focus = FocusTarget::AccountPassword;
                self.dirty = true;
            }
            UiHit::AccountFieldM365ClientId => {
                self.focus = FocusTarget::AccountM365ClientId;
                self.dirty = true;
            }
            UiHit::AccountFieldM365TenantId => {
                self.focus = FocusTarget::AccountM365TenantId;
                self.dirty = true;
            }
            UiHit::AccountTogglePasswordReveal => {
                self.account_modal.password.toggle_reveal();
                self.focus = FocusTarget::AccountPassword;
                self.dirty = true;
            }
            UiHit::AccountClearField(target) => {
                match target {
                    FocusTarget::AccountEmail => self.account_modal.email.clear(),
                    FocusTarget::AccountName => self.account_modal.name.clear(),
                    FocusTarget::AccountImapHost => self.account_modal.imap_host.clear(),
                    FocusTarget::AccountSmtpHost => self.account_modal.smtp_host.clear(),
                    FocusTarget::AccountM365ClientId => self.account_modal.m365_client_id.clear(),
                    FocusTarget::AccountM365TenantId => self.account_modal.m365_tenant_id.clear(),
                    _ => {}
                }
                self.focus = target;
                self.dirty = true;
            }
            UiHit::AccountM365PkceLogin => self.start_m365_login(false),
            UiHit::AccountM365DeviceCodeLogin => self.start_m365_login(true),
            UiHit::AccountM365CopyCode => {
                if let Some(ref code) = self
                    .account_modal
                    .m365_prompt
                    .as_ref()
                    .and_then(|p| p.code.clone())
                {
                    let _ = write_clipboard_text(code);
                    self.set_status(tf("mail.app.account.device_code_copied", &[("code", code)]));
                }
            }
            UiHit::AccountM365OpenUrl => {
                if let Some(url) = self
                    .account_modal
                    .m365_prompt
                    .as_ref()
                    .map(|p| p.url.clone())
                {
                    spawn_detached(Command::new("xdg-open").arg(&url));
                    self.set_status(tf("mail.app.account.opening_url", &[("url", &url)]));
                }
            }
            UiHit::AccountSave => self.submit_account_modal(),
            UiHit::AccountManageSelect(id) => self.select_settings_account(&id),
            UiHit::AccountManageFieldName => {
                self.focus = FocusTarget::AccountManageName;
                self.dirty = true;
            }
            UiHit::AccountManageFieldSignature => {
                if self.focus != FocusTarget::AccountManageSignature {
                    self.settings.form.signature.caret_to_end();
                }
                self.focus = FocusTarget::AccountManageSignature;
                self.dirty = true;
            }
            UiHit::AccountManageFieldReplyTo => {
                self.focus = FocusTarget::AccountManageReplyTo;
                self.dirty = true;
            }
            UiHit::AccountManageFieldSigHtml => {
                self.focus = FocusTarget::AccountManageSigHtml;
                self.dirty = true;
            }
            UiHit::AccountManageFieldCalDav => {
                self.focus = FocusTarget::AccountManageCalDav;
                self.dirty = true;
            }
            UiHit::AccountManageFieldCardDav => {
                self.focus = FocusTarget::AccountManageCardDav;
                self.dirty = true;
            }
            UiHit::AccountManageSave => {
                if self.save_manage_account() {
                    self.set_status(t("mail.app.status.account_settings_saved"));
                }
            }
            UiHit::CalendarPrevMonth => {
                if self.cal_month == 1 {
                    self.cal_month = 12;
                    self.cal_year -= 1;
                } else {
                    self.cal_month -= 1;
                }
                self.scroll_calendar_to_month();
                self.dirty = true;
            }
            UiHit::CalendarNextMonth => {
                if self.cal_month == 12 {
                    self.cal_month = 1;
                    self.cal_year += 1;
                } else {
                    self.cal_month += 1;
                }
                self.scroll_calendar_to_month();
                self.dirty = true;
            }
            UiHit::CalendarSetView(vm) => {
                self.cal_view_mode = vm;
                self.cal_scroll = 0.0;
                self.cal_scroll_target = Some(
                    self.cal_picked_day
                        .unwrap_or_else(|| Local::now().date_naive()),
                );
                self.dirty = true;
            }
            UiHit::ToggleCalendarAccount(acc_id) => {
                if !self.hidden_calendar_accounts.remove(&acc_id) {
                    self.hidden_calendar_accounts.insert(acc_id);
                }
                self.keep_event_selection_visible();
                let mut hidden: Vec<String> =
                    self.hidden_calendar_accounts.iter().cloned().collect();
                hidden.sort();
                self.update_config(|cfg| cfg.hidden_calendar_accounts = hidden);
                self.dirty = true;
            }
            UiHit::CalendarDay(day) => {
                self.cal_scroll_target = Some(day);
                self.cal_picked_day = Some(day);
                self.cal_year = day.year();
                self.cal_month = day.month();
                if let Some(ev) =
                    super::visible_events(&self.events, &self.hidden_calendar_accounts)
                        .find(|e| e.covers_day(day))
                {
                    self.selected_event_id = Some(ev.id.clone());
                }
                self.dirty = true;
            }
            UiHit::SelectEvent(id) => {
                self.selected_event_id = Some(id);
                self.dirty = true;
            }
            UiHit::EditEvent(id) => {
                if let Some(ev) = self.events.iter().find(|e| e.id == id).cloned() {
                    self.event_modal.open_edit(&ev);
                    self.focus = FocusTarget::EventTitle;
                    self.dirty = true;
                }
            }
            UiHit::DeleteEvent(id) => {
                if self.confirm_destructive(UiHit::DeleteEvent(id.clone())) {
                    if let Some(ev) = self.events.iter().find(|e| e.id == id).cloned() {
                        self.worker.send(WorkerCmd::DeleteEvent(Box::new(ev)));
                    }
                }
            }
            UiHit::EventToggleAllDay => {
                self.event_modal.all_day = !self.event_modal.all_day;
                if matches!(self.focus, FocusTarget::EventStart | FocusTarget::EventEnd) {
                    self.focus = FocusTarget::EventDate;
                }
                self.dirty = true;
            }
            UiHit::EventFieldEndDate => {
                self.focus = FocusTarget::EventEndDate;
                self.dirty = true;
            }
            UiHit::EventCycleRecurrence => {
                self.event_modal.recurrence = self.event_modal.recurrence.next();
                self.dirty = true;
            }
            UiHit::RespondEvent(event_id, status) => {
                if let Some(ev) = self.events.iter().find(|e| e.id == event_id).cloned() {
                    self.worker.send(WorkerCmd::RespondEvent {
                        account_id: ev.account_id,
                        event_id: ev.id,
                        remote_id: ev.remote_id,
                        status,
                    });
                }
            }
            UiHit::NewEventClose => {
                self.event_modal.open = false;
                self.focus = FocusTarget::None;
                self.dirty = true;
            }
            UiHit::NewEventCycleAccount => {
                if !self.accounts.is_empty() {
                    let cur = self
                        .accounts
                        .iter()
                        .position(|a| a.id == self.event_modal.account_id)
                        .unwrap_or(0);
                    let next = (cur + 1) % self.accounts.len();
                    self.event_modal.account_id = self.accounts[next].id.clone();
                    self.dirty = true;
                }
            }
            UiHit::NewEventSave => self.submit_new_event(),
            UiHit::EventFieldTitle => {
                self.focus = FocusTarget::EventTitle;
                self.dirty = true;
            }
            UiHit::EventFieldDate => {
                self.focus = FocusTarget::EventDate;
                self.dirty = true;
            }
            UiHit::EventFieldStart => {
                self.focus = FocusTarget::EventStart;
                self.dirty = true;
            }
            UiHit::EventFieldEnd => {
                self.focus = FocusTarget::EventEnd;
                self.dirty = true;
            }
            UiHit::EventFieldLocation => {
                self.focus = FocusTarget::EventLocation;
                self.dirty = true;
            }
            UiHit::EventFieldAttendees => {
                self.focus = FocusTarget::EventAttendees;
                self.dirty = true;
            }
            UiHit::EventFieldNotes => {
                self.focus = FocusTarget::EventNotes;
                self.dirty = true;
            }
            UiHit::SetContactFilter(flt) => {
                self.contact_filter = flt;
                self.contacts_scroll = 0.0;
                self.dirty = true;
            }
            UiHit::SelectContact(id) => {
                self.selected_contact_id = Some(id);
                self.dirty = true;
            }
            UiHit::ComposeToContact(email) => self.open_compose_to_email(&email),
            UiHit::EditContact(id) => {
                if let Some(ct) = self.contacts.iter().find(|c| c.id == id).cloned() {
                    self.contact_modal.open_edit(&ct);
                    self.focus = FocusTarget::ContactName;
                    self.dirty = true;
                }
            }
            UiHit::DeleteContact(id) => {
                if self.confirm_destructive(UiHit::DeleteContact(id.clone())) {
                    self.worker.send(WorkerCmd::DeleteContact(id));
                }
            }
            UiHit::ImportVCard => self.pick_vcard_import(),
            UiHit::ExportVCard => self.export_vcards(),
            UiHit::NewContactClose => {
                self.contact_modal.open = false;
                self.focus = FocusTarget::None;
                self.dirty = true;
            }
            UiHit::NewContactSave => self.submit_new_contact(),
            UiHit::ContactFieldName => {
                self.focus = FocusTarget::ContactName;
                self.dirty = true;
            }
            UiHit::ContactFieldEmail => {
                self.focus = FocusTarget::ContactEmail;
                self.dirty = true;
            }
            UiHit::ContactFieldPhone => {
                self.focus = FocusTarget::ContactPhone;
                self.dirty = true;
            }
            UiHit::ContactFieldCompany => {
                self.focus = FocusTarget::ContactCompany;
                self.dirty = true;
            }
            UiHit::ContactFieldJobTitle => {
                self.focus = FocusTarget::ContactJobTitle;
                self.dirty = true;
            }
            UiHit::ContactFieldNotes => {
                self.focus = FocusTarget::ContactNotes;
                self.dirty = true;
            }
            UiHit::ReaderFindBox => {
                self.focus = FocusTarget::ReaderFind;
                self.dirty = true;
            }
            UiHit::ReaderFindPrev => self.step_reader_find(-1),
            UiHit::ReaderFindNext => self.step_reader_find(1),
            UiHit::ReaderFindClose => self.close_reader_find(),
            UiHit::ToggleQuotedText => {
                let open = self.selected_id.clone();
                self.quotes_expanded_for = if self.quotes_expanded_for == open {
                    None
                } else {
                    open
                };
                // A selection may reach into the text that is folded away now.
                self.reader_selection = None;
                self.dirty = true;
            }
            UiHit::LoadRemoteImages => {
                if let Some(id) = self.selected_id.clone() {
                    self.allowed_image_messages.insert(id);
                    self.request_allowed_images();
                    self.dirty = true;
                }
            }
            UiHit::TrustImageSender => {
                if let Some(msg) = self.selected_message().cloned() {
                    self.allowed_image_messages.insert(msg.id.clone());
                    let sender = msg.sender_email.clone();
                    self.update_config(|cfg| {
                        cfg.allow_image_sender(&sender);
                    });
                    vexel_mail_core::config::add_image_sender(
                        &mut self.allowed_image_senders,
                        &sender,
                    );
                    self.request_allowed_images();
                    self.set_status(tf(
                        "mail.app.status.images_trusted",
                        &[("sender", &msg.sender_email)],
                    ));
                }
            }
            UiHit::Unsubscribe => {
                if let Some(target) = self
                    .selected_message()
                    .and_then(|m| m.list_unsubscribe.clone())
                {
                    if target.to_ascii_lowercase().starts_with("mailto:") {
                        if let Some(intent) = parse_mailto_uri(&target) {
                            self.open_mailto_intent(&intent);
                        }
                    } else if target.to_ascii_lowercase().starts_with("https://") {
                        spawn_detached(Command::new("xdg-open").arg(&target));
                        self.set_status(t("mail.app.status.unsubscribe_opened"));
                    }
                }
            }
            UiHit::ViewSource => {
                if let Some(msg) = self.selected_message().cloned() {
                    // Only the headers are stored as received; say so instead of passing the
                    // decoded body off as the original message.
                    let note = if msg.raw_headers.is_some() {
                        t("mail.views.source.note_decoded")
                    } else {
                        t("mail.views.source.note_rebuilt")
                    };
                    self.source_modal
                        .open_for(msg.subject.clone(), msg.formatted_source(), note);
                    self.dirty = true;
                }
            }
            UiHit::SourceCopy => {
                if write_clipboard_text(&self.source_modal.raw) {
                    self.set_status(t("mail.app.status.source_copied"));
                }
            }
            UiHit::SourceClose => {
                self.source_modal.open = false;
                self.dirty = true;
            }
            UiHit::ContextMenuClose => {
                self.context_menu.close();
                self.dirty = true;
            }
        }
    }

    pub(super) fn open_message_context_menu(&mut self, msg_id: String, x: f32, y: f32) {
        if !self.multi_selected.contains(&msg_id) {
            self.clear_multi_selection();
            self.select_message_by_id(msg_id);
        }
        // Right-clicking inside a multi-selection acts on the whole selection, like the
        // toolbar; labels follow those targets, not whichever mail the reader shows.
        let targets = self.action_rows();
        if targets.is_empty() {
            return;
        }
        let single = (targets.len() == 1).then(|| &targets[0]);
        let mut items = Vec::new();
        if single.is_some() {
            items.push((t("mail.ui.reader.reply"), UiHit::ReplyBtn, false));
            items.push((t("mail.ui.reader.reply_all"), UiHit::ReplyAllBtn, false));
            items.push((t("mail.ui.reader.forward"), UiHit::ForwardBtn, false));
        }
        items.push((
            if targets.iter().any(|m| m.unread) {
                t("mail.ui.selection.mark_read")
            } else {
                t("mail.ui.selection.mark_unread")
            },
            UiHit::ToggleUnreadBtn,
            false,
        ));
        items.push((
            if targets.iter().all(|m| m.flagged) {
                t("mail.ui.selection.unflag")
            } else {
                t("mail.ui.selection.flag")
            },
            UiHit::FlagBtn,
            false,
        ));
        items.push((t("mail.ui.selection.archive"), UiHit::ArchiveBtn, false));
        items.push((t("mail.ui.selection.move"), UiHit::MoveBtn, false));
        let all_spam = targets.iter().all(|m| m.folder_role == FolderRole::Spam);
        items.push((
            if all_spam {
                t("mail.ui.selection.not_spam")
            } else {
                t("mail.ui.selection.spam")
            },
            UiHit::SpamBtn,
            false,
        ));
        if let Some(msg) = single {
            // Unsubscribing from spam only confirms the address to the sender.
            if msg.list_unsubscribe.is_some() && msg.folder_role != FolderRole::Spam {
                items.push((t("mail.ui.reader.unsubscribe"), UiHit::Unsubscribe, false));
            }
            items.push((t("mail.ui.reader.source"), UiHit::ViewSource, false));
        }
        items.push((t("mail.ui.selection.delete"), UiHit::DeleteBtn, true));
        self.context_menu.open_at(x, y, items);
        self.dirty = true;
    }

    pub(super) fn open_reader_find(&mut self) {
        self.reader_find.open = true;
        self.focus = FocusTarget::ReaderFind;
        self.scroll_to_reader_find_match();
        self.dirty = true;
    }

    pub(super) fn close_reader_find(&mut self) {
        self.reader_find.open = false;
        if self.focus == FocusTarget::ReaderFind {
            self.focus = FocusTarget::None;
        }
        self.dirty = true;
    }

    pub(super) fn step_reader_find(&mut self, delta: isize) {
        let matches = self
            .renderer
            .reader_find_matches(self.reader_find.input.text());
        if matches.is_empty() {
            self.reader_find.current = 0;
            self.dirty = true;
            return;
        }
        let len = matches.len() as isize;
        let next = (self.reader_find.current as isize + delta).rem_euclid(len) as usize;
        self.reader_find.current = next;
        self.scroll_to_reader_find_match();
        self.dirty = true;
    }

    pub(super) fn scroll_to_reader_find_match(&mut self) {
        let matches = self
            .renderer
            .reader_find_matches(self.reader_find.input.text());
        if matches.is_empty() {
            self.reader_find.current = 0;
            return;
        }
        if self.reader_find.current >= matches.len() {
            self.reader_find.current = 0;
        }
        // The find bar searches the whole mail: a match in the folded quote unfolds it.
        if self.renderer.reader_fold_hides(&matches) {
            self.quotes_expanded_for = self.selected_id.clone();
            self.renderer.reader_unfold_quote();
        }
        let target_y = matches[self.reader_find.current].y_off;
        let view_h = self.renderer.reader_content_rect().h.max(1.0);
        let desired = (target_y - view_h * 0.35).clamp(0.0, self.renderer.reader_max_scroll);
        self.reader_scroll = desired;
    }

    pub(super) fn copy_reader_selection(&mut self) -> bool {
        let Some(sel) = self.reader_selection else {
            return false;
        };
        let Some(copied) = self.renderer.reader_selected_text(sel) else {
            return false;
        };
        if write_clipboard_text(&copied) {
            self.set_status(t("mail.app.status.copied_selection"));
            return true;
        }
        false
    }
}
