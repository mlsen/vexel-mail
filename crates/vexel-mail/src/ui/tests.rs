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
        contact("Lukas Hartmann", "lukas@example.org"),
        contact("Anna Weber", "a.weber@acme-corp.example"),
    ];
    let names = |raw: &str| -> Vec<String> {
        autocomplete_matches(&contacts, raw)
            .iter()
            .map(|c| c.display_name.clone())
            .collect()
    };
    assert_eq!(names("ann"), ["Anna Weber", "Lukas Hartmann"]);
    assert_eq!(names("lukas@example.org, ann"), ["Anna Weber"]);
    assert_eq!(
        names(r#""Hartmann, Lukas" <lukas@example.org>; ann"#),
        ["Anna Weber"]
    );
    assert_eq!(
        names("xlukas@example.org, ann"),
        ["Anna Weber", "Lukas Hartmann"]
    );
    assert!(names("a").is_empty());
    assert!(names("lukas@example.org").is_empty());
}

#[test]
fn address_separators_in_quoted_names_stay_in_the_address() {
    let name = r#""Weber, Anna \"A; B\"" <anna@example.org>"#;
    let text = format!("{name}; bob@example.org, \"Roth, M");
    assert_eq!(
        recipient_parts(&text).collect::<Vec<_>>(),
        [name, " bob@example.org", " \"Roth, M"]
    );
}

#[test]
fn four_preferred_addresses_replace_earlier_substring_hits_in_contact_order() {
    let contacts: Vec<_> = [
        "Bann", "Mann", "Tann", "Dann", "Anna", "Annika", "Anne", "Ann", "Anneke",
    ]
    .iter()
    .map(|name| contact(name, &format!("{name}@example.org")))
    .collect();
    let names: Vec<_> = autocomplete_matches(&contacts, "ann")
        .into_iter()
        .map(|c| c.display_name.as_str())
        .collect();
    assert_eq!(names, ["Anna", "Annika", "Anne", "Ann"]);
}

/// The mouse in the compose body: the wheel scrolls without moving the caret, dragging
/// selects (and scrolls at the edge), typing brings the caret back into view.
#[test]
fn the_mouse_scrolls_and_selects_in_the_compose_body() {
    let fx = Fixture::mailbox();
    let mut stage = Stage::new(1220, 740);
    stage.compose.open_new(Some(&fx.accounts[0]), None);
    let text: Vec<String> = (0..60).map(|i| format!("Zeile {i}")).collect();
    stage.compose.body.insert_str(&text.join("\n"));
    stage.compose.body.move_to(0, 0, false);
    let mut input = fx.input();
    input.focus = FocusTarget::ComposeBody;
    stage.render(&input);
    let r = stage.renderer.compose_body_rect;
    let line_h = stage.renderer.compose_line_h;
    let (x, top) = (r.x + 60.0, r.y + stage.renderer.compose_pad + 2.0);

    // Outside the text the wheel does nothing; small steps add up.
    assert!(!stage.renderer.scroll_compose_body(1.0, 1.0, 500.0));
    assert!(!stage.renderer.scroll_compose_body(x, top, line_h * 0.6));
    assert!(stage.renderer.scroll_compose_body(x, top, line_h * 0.6));
    assert!(stage.renderer.scroll_compose_body(x, top, line_h * 9.0));
    stage.render(&input);
    assert_eq!(stage.renderer.compose_first_line, 10);
    assert_eq!((stage.compose.body.row, stage.compose.body.col), (0, 0));
    stage.renderer.scroll_compose_body(x, top, 1e6);
    let vis = stage.renderer.compose_vis_lines;
    assert_eq!(stage.renderer.compose_first_line, 60 - vis);
    stage.renderer.scroll_compose_body(x, top, -1e6);
    stage.renderer.scroll_compose_body(x, top, line_h * 10.5);

    // Press in the first visible row, drag two rows down.
    let theme = &fx.theme;
    let (row, _) = stage
        .renderer
        .compose_click_to_caret(x, top, &stage.compose.body, &mut stage.text, theme, 1.0)
        .unwrap();
    assert_eq!(row, 10);
    stage.compose.body.move_to(row, 0, false);
    let drag = |stage: &mut Stage, x: f32, y: f32| {
        let body = &stage.compose.body;
        let (row, col) =
            stage
                .renderer
                .compose_drag_to_caret(x, y, body, &mut stage.text, theme, 1.0);
        stage.compose.body.move_to(row, col, true);
        stage.render(&input);
    };
    drag(&mut stage, r.x - 50.0, top + 2.0 * line_h);
    let picked = stage.compose.body.selected_text().unwrap();
    assert_eq!(picked, "Zeile 10\nZeile 11\n");
    // Below the box: one more row comes into view each time.
    drag(&mut stage, x, r.y + r.h + 80.0);
    drag(&mut stage, x, r.y + r.h + 80.0);
    assert_eq!(stage.renderer.compose_first_line, 12);
    drag(&mut stage, x, r.y - 80.0);
    assert_eq!(stage.renderer.compose_first_line, 11);
    assert_eq!(stage.compose.body.row, 11);

    // Page Down moves a page, and stops at the end.
    stage.compose.body.move_to(0, 0, false);
    stage.render(&input);
    let page = stage.renderer.compose_page_rows();
    let mut turn = |rows: isize| {
        let body = &stage.compose.body;
        stage
            .renderer
            .compose_vertical_target(body, rows, None, &mut stage.text, theme, 1.0)
            .map(|(pos, _)| pos.0)
    };
    assert_eq!(turn(page), Some(page as usize));
    assert_eq!(turn(1000), Some(59));
    assert_eq!(turn(-page), None);

    // Scrolled away, then typed: the caret is in view again.
    stage.renderer.scroll_compose_body(x, top, line_h * 30.5);
    stage.render(&input);
    assert_eq!(stage.renderer.compose_first_line, 30);
    stage.compose.body.insert_str("a");
    stage.render(&input);
    assert_eq!(stage.renderer.compose_first_line, 0);
}

#[test]
fn double_and_triple_clicks_select_word_and_line() {
    let mut body = MultiLineBody::new();
    body.insert_str("Grüße aus Köln, bis bald");
    let mut word = |col: usize| {
        body.move_to(0, col, false);
        body.select_word();
        body.selected_text().unwrap()
    };
    assert_eq!(word(0), "Grüße");
    assert_eq!(word("Grüße aus Kö".len()), "Köln");
    assert_eq!(word("Grüße aus Köln".len()), ",");
    assert_eq!(word("Grüße aus Köln, bis bald".len()), "bald");
    body.select_line();
    assert_eq!(body.selected_text().unwrap(), "Grüße aus Köln, bis bald");
    // Nothing to select in an empty line.
    let mut empty = MultiLineBody::new();
    empty.select_word();
    empty.select_line();
    assert!(empty.selected_text().is_none());
}

/// Changing the sender changes the signature with it, wherever it stands.
#[test]
fn another_sender_brings_its_own_signature() {
    let store = MailStore::open_in_memory().unwrap();
    seed_mailbox(&store).unwrap();
    let accounts = store.list_accounts().unwrap();
    let (work, private) = (&accounts[0], &accounts[1]);
    let msg = store
        .query_message_headers(&FolderSelection::UnifiedInbox, ListFilter::All, "")
        .unwrap()[0]
        .0
        .id
        .clone();
    let msg = store.get_message(&msg).unwrap().unwrap();
    let firm = Some("Firma GmbH\\nAnna Weber");
    let home = Some("Anna");

    type Open<'a> = Box<dyn Fn(&mut ComposeState, &Account, Option<&str>) + 'a>;
    let kinds: [Open; 3] = [
        Box::new(|c, a, sig| c.open_new(Some(a), sig)),
        Box::new(|c, a, sig| c.open_reply(&msg, Some(a), sig)),
        Box::new(|c, a, sig| c.open_forward(&msg, Some(a), sig)),
    ];
    for open in &kinds {
        // Untouched, each way gives the mail the other account would have opened.
        for (old, new) in [(firm, home), (firm, None), (None, home)] {
            let mut want = ComposeState::new();
            open(&mut want, private, new);
            let mut c = ComposeState::new();
            open(&mut c, work, old);
            c.mark_pristine();
            c.switch_account(private, old, new);
            assert_eq!(c.body.lines, want.body.lines, "{old:?} -> {new:?}");
            assert_eq!(c.account_id, private.id);
            assert!(c.is_unchanged());
        }
    }

    // With text around it: only the signature changes, the caret stays in its line.
    let mut c = ComposeState::new();
    c.open_new(Some(work), firm);
    c.mark_pristine();
    c.body.insert_str("Hallo Ben");
    c.body.move_to(4, 4, false);
    c.body.move_to(0, 5, false);
    c.switch_account(private, firm, home);
    assert_eq!(c.body.text(), "Hallo Ben\n\n-- \nAnna");
    assert_eq!((c.body.row, c.body.col), (0, 5));
    assert!(!c.is_unchanged());
    assert!(c.body.undo());
    assert!(c.body.text().ends_with("Firma GmbH\nAnna Weber"));

    // A signature the user rewrote is his text.
    let mut c = ComposeState::new();
    c.open_new(Some(work), firm);
    c.body.move_to(3, 0, false);
    c.body.insert_str("Die ");
    let before = c.body.text();
    c.switch_account(private, firm, home);
    assert_eq!(c.body.text(), before);
    c.switch_account(work, None, firm);
    assert_eq!(c.body.text(), before);
}

/// Neither an untouched reply nor an emptied mail is saved or restored; a mail that could not
/// be sent always is.
#[test]
fn only_what_the_user_wrote_is_unsaved() {
    let draft = |to: &str| vexel_mail_core::OutgoingDraft {
        to: (!to.is_empty()).then(|| to.into()).into_iter().collect(),
        ..Default::default()
    };
    let mut compose = ComposeState::new();
    compose.open_new(None, None);
    compose.to.set_text("anna@example.org");
    compose.mark_pristine();
    assert!(!compose.has_unsaved(&draft("anna@example.org")));
    compose.body.insert_str("Hallo");
    assert!(compose.has_unsaved(&draft("anna@example.org")));
    compose.to.clear();
    compose.body.clear();
    assert!(!compose.has_unsaved(&draft("")));
    let failed = draft("anna@example.org");
    compose.restore_draft(&failed, None);
    assert!(compose.has_unsaved(&failed));
}

/// Encryption that is on stays visible for an account without it, to switch it off.
#[test]
fn encryption_can_be_switched_off_for_an_account_without_it() {
    let fx = Fixture::mailbox();
    let mut stage = Stage::new(1220, 740);
    stage.compose.open_new(Some(&fx.accounts[0]), None);
    let shown = |stage: &Stage| {
        let hits = &stage.renderer.hits;
        hits.iter().any(|(_, h)| *h == UiHit::ComposeToggleEncrypt)
    };
    stage.render(&fx.input());
    assert!(!shown(&stage));
    stage.compose.encrypt = true;
    stage.render(&fx.input());
    assert!(shown(&stage));
}

#[test]
fn compose_tab_cycles_through_every_visible_field_in_both_directions() {
    use FocusTarget::*;
    let mut compose = ComposeState::new();
    assert_eq!(compose.tab_target(ComposeSubject, false), ComposeBody);
    assert_eq!(compose.tab_target(ComposeTo, true), ComposeBody);
    compose.attach_path_open = true;
    compose.schedule_open = true;
    for pair in [
        ComposeTo,
        ComposeCc,
        ComposeBcc,
        ComposeSubject,
        ComposeAttachPath,
        ComposeBody,
        ComposeSchedule,
        ComposeTo,
    ]
    .windows(2)
    {
        assert_eq!(compose.tab_target(pair[0], false), pair[1]);
        assert_eq!(compose.tab_target(pair[1], true), pair[0]);
    }
}

#[test]
fn a_recovered_message_keeps_its_schedule_until_explicitly_disabled() {
    let mut compose = ComposeState::new();
    compose.open_new(None, None);
    compose.subject.set_text("Termin");
    compose.mark_pristine();
    compose.schedule_open = true;
    compose.schedule_input.set_text("29.12.2026 10:15");
    let saved = compose.to_draft(None);
    assert!(compose.has_unsaved(&saved));
    let autosave = serde_json::to_string(&saved).unwrap();
    compose.restore_draft(&serde_json::from_str(&autosave).unwrap(), None);
    assert!(compose.schedule_open);
    assert_eq!(compose.schedule_input.text(), "29.12.2026 10:15");
    compose.schedule_input.clear();
    assert_eq!(compose.to_draft(None).schedule_input.as_deref(), Some(""));
    compose.schedule_open = false;
    assert_eq!(compose.to_draft(None).schedule_input, None);
    compose.restore_draft(&saved, None);
    compose.open_new(None, None);
    assert!(!compose.schedule_open);
    assert!(compose.schedule_input.text().is_empty());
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
use vexel_mail_core::{fixtures::seed_mailbox, MailStore};

#[test]
fn renders_three_pane_layout_and_populates_hit_targets() {
    let store = MailStore::open_in_memory().unwrap();
    seed_mailbox(&store).unwrap();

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
    let mut reader_find = ReaderFindState::new();
    let mut compose = ComposeState::new();
    let mut account_modal = AccountModalState::new();
    let move_modal = MoveFolderModalState::new();
    let mut folder_modal = FolderModalState::new();
    let mut event_modal = NewEventModalState::new();
    let mut contact_modal = NewContactModalState::new();
    let mut source_modal = SourceModalState::new();
    let context_menu = ContextMenuState::new();
    let remote_images = crate::images::RemoteImageCache::new();
    let mut settings = SettingsState::default();
    let no_colors = HashMap::new();
    let settings_view = SettingsView {
        accounts: &accounts,
        account_colors: &no_colors,
        focus: FocusTarget::None,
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
        account_colors: &HashMap::new(),
        account_unread: &account_unread,
        folders: &folders,
        counts: &counts,
        selection: &selection,
        can_load_older: true,
        filter: ListFilter::All,
        group_threads: false,
        thread_counts: &no_colors,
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
        cal_view_mode: CalendarViewMode::Agenda,
        cal_anchor_day: chrono::NaiveDate::from_ymd_opt(2026, 12, 19).unwrap(),
        hidden_calendar_accounts: &multi,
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
        reader_selection: None,
        quotes_expanded: false,
        remote_images_allowed: false,
        remote_images: &remote_images,
        remote_images_rev: 0,
        sidebar_width: None,
        list_width: None,
        context_menu: &context_menu,
        focus: FocusTarget::None,
        pointer_pos: (-1.0, -1.0),
    };

    renderer.render(
        &mut canvas,
        &mut text,
        &input,
        &mut search,
        &mut quick_reply,
        &mut reader_find,
        &mut compose,
        &mut account_modal,
        &move_modal,
        &mut folder_modal,
        &mut event_modal,
        &mut contact_modal,
        &mut source_modal,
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
        &mut reader_find,
        &mut compose,
        &mut account_modal,
        &move_modal,
        &mut folder_modal,
        &mut event_modal,
        &mut contact_modal,
        &mut source_modal,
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
        &mut reader_find,
        &mut compose,
        &mut account_modal,
        &move_modal,
        &mut folder_modal,
        &mut event_modal,
        &mut contact_modal,
        &mut source_modal,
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
        &mut reader_find,
        &mut compose,
        &mut account_modal,
        &move_modal,
        &mut folder_modal,
        &mut event_modal,
        &mut contact_modal,
        &mut source_modal,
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
            &mut reader_find,
            &mut compose,
            &mut account_modal,
            &move_modal,
            &mut folder_modal,
            &mut event_modal,
            &mut contact_modal,
            &mut source_modal,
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
            &mut reader_find,
            &mut compose,
            &mut account_modal,
            &move_modal,
            &mut folder_modal,
            &mut event_modal,
            &mut contact_modal,
            &mut source_modal,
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

    // Konten: one account loaded, all its controls and the remove confirmation reachable.
    settings.select_page(SettingsPage::Accounts);
    let acc = &accounts[0];
    let mut cfg = vexel_mail_core::AccountConfig::new_imap(
        acc.id.clone(),
        acc.name.clone(),
        acc.email.clone(),
        "imap.example.org",
        993,
        "smtp.example.org",
        465,
    );
    cfg.signature = Some("Viele Grüße\nMax".into());
    cfg.crypto = Some("smime:ABC123".into());
    settings.form.load(&cfg);
    assert_eq!(settings.form.crypto, CryptoChoice::Smime);
    assert_eq!(settings.form.crypto_key.text(), "ABC123");
    assert!(!settings.form.is_dirty());
    let mut account_hits = Vec::new();
    for _ in 0..2 {
        renderer.render(
            &mut canvas,
            &mut text,
            &input,
            &mut search,
            &mut quick_reply,
            &mut reader_find,
            &mut compose,
            &mut account_modal,
            &move_modal,
            &mut folder_modal,
            &mut event_modal,
            &mut contact_modal,
            &mut source_modal,
            &mut settings,
            &settings_view,
            1.0,
        );
        account_hits.extend(renderer.hits.iter().map(|(_, h)| h.clone()));
        settings.scroll_by(10_000.0);
    }
    for hit in [
        UiHit::AccountManageSelect(accounts[1].id.clone()),
        UiHit::SettingsAddAccount,
        UiHit::AccountManageFieldName,
        UiHit::AccountManageFieldSignature,
        UiHit::SettingsAccountColor(3),
        UiHit::SettingsCrypto(CryptoChoice::Pgp),
        UiHit::AccountManageFieldCrypto,
        UiHit::AccountManageFieldCardDav,
        UiHit::SettingsRemoveAccount,
        UiHit::AccountManageSave,
    ] {
        assert!(account_hits.contains(&hit), "{hit:?} not offered");
    }
    settings.form.color = Some(3);
    assert!(settings.form.is_dirty());
    assert_eq!(
        settings.form.crypto_value().as_deref(),
        Some("smime:ABC123")
    );
    settings.form.confirm_remove = true;
    renderer.render(
        &mut canvas,
        &mut text,
        &input,
        &mut search,
        &mut quick_reply,
        &mut reader_find,
        &mut compose,
        &mut account_modal,
        &move_modal,
        &mut folder_modal,
        &mut event_modal,
        &mut contact_modal,
        &mut source_modal,
        &mut settings,
        &settings_view,
        1.0,
    );
    assert_eq!(
        renderer.hit_test(600.0, 370.0).map(|h| matches!(
            h,
            UiHit::ModalBackdrop | UiHit::SettingsRemoveConfirm | UiHit::SettingsRemoveCancel
        )),
        Some(true)
    );
    assert!(renderer
        .hits
        .iter()
        .any(|(_, h)| *h == UiHit::SettingsRemoveConfirm));

    // "Konto hinzufügen": every step offers its way on.
    settings.open = false;
    account_modal.open_fresh();
    let mut wizard_hits = |modal: &mut AccountModalState| {
        renderer.render(
            &mut canvas,
            &mut text,
            &input,
            &mut search,
            &mut quick_reply,
            &mut reader_find,
            &mut compose,
            modal,
            &move_modal,
            &mut folder_modal,
            &mut event_modal,
            &mut contact_modal,
            &mut source_modal,
            &mut settings,
            &settings_view,
            1.0,
        );
        renderer
            .hits
            .iter()
            .map(|(_, h)| h.clone())
            .collect::<Vec<_>>()
    };
    let hits = wizard_hits(&mut account_modal);
    assert!(hits.contains(&UiHit::AccountWizardNext));
    assert!(hits.contains(&UiHit::AccountFieldEmail));
    account_modal.step = WizardStep::SignIn;
    account_modal.tab = AccountModalTab::Exchange365;
    account_modal.advanced = true;
    account_modal.m365_prompt = Some(M365AuthUiPrompt {
        url: "https://microsoft.com/devicelogin".into(),
        code: Some("ABCD-1234".into()),
    });
    let hits = wizard_hits(&mut account_modal);
    for hit in [
        UiHit::AccountM365CopyCode,
        UiHit::AccountFieldM365ClientId,
        UiHit::AccountSwitchKind,
        UiHit::AccountWizardBack,
    ] {
        assert!(hits.contains(&hit), "{hit:?} not offered");
    }
    account_modal.tab = AccountModalTab::Imap;
    let hits = wizard_hits(&mut account_modal);
    assert!(hits.contains(&UiHit::AccountSave));
    assert!(hits.contains(&UiHit::AccountFieldSmtp));
    account_modal.step = WizardStep::Name;
    let hits = wizard_hits(&mut account_modal);
    assert!(hits.contains(&UiHit::AccountFinish));
    assert!(hits.contains(&UiHit::AccountColor(4)));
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

#[test]
fn multiline_body_formats_italic_code_bullet_and_quote() {
    let mut body = MultiLineBody::new();
    body.insert_str("Wort");
    body.select_all();
    body.apply_format(ComposeFormat::Italic);
    assert_eq!(body.text(), "*Wort*");
    body.apply_format(ComposeFormat::Italic);
    assert_eq!(body.text(), "Wort");

    body.select_all();
    body.apply_format(ComposeFormat::Code);
    assert_eq!(body.text(), "`Wort`");

    let mut lines = MultiLineBody::new();
    lines.insert_str("Punkt eins");
    lines.apply_format(ComposeFormat::List);
    assert_eq!(lines.text(), "- Punkt eins");
    lines.apply_format(ComposeFormat::List);
    assert_eq!(lines.text(), "Punkt eins");

    lines.apply_format(ComposeFormat::Quote);
    assert_eq!(lines.text(), "> Punkt eins");
    lines.apply_format(ComposeFormat::Quote);
    assert_eq!(lines.text(), "Punkt eins");
}

#[test]
fn compose_state_reply_reply_all_forward_and_pristine() {
    let store = MailStore::open_in_memory().unwrap();
    seed_mailbox(&store).unwrap();
    let accounts = store.list_accounts().unwrap();
    let work = &accounts[0];
    let mut msg = store.get_message("msg-1").unwrap().unwrap();
    msg.reply_to = vec!["support@acme-corp.example".into()];
    msg.recipients = vec![work.email.clone(), "bob@acme-corp.example".into()];

    let mut compose = ComposeState::new();
    compose.open_new(Some(work), Some("Viele Grüße"));
    compose.mark_pristine();
    assert!(compose.open);
    assert!(compose.is_unchanged());
    assert!(compose.body.text().contains("Viele Grüße"));
    compose.encrypt = true;
    assert!(!compose.is_unchanged());
    compose.encrypt = false;
    assert!(compose.is_unchanged());
    compose.subject.set_text("Geändert");
    assert!(!compose.is_unchanged());

    // Reply honours Reply-To over From
    compose.open_reply(&msg, Some(work), None);
    compose.mark_pristine();
    assert_eq!(compose.to.text(), "support@acme-corp.example");
    assert!(compose.subject.text().starts_with("Re: "));
    assert!(compose.is_unchanged());

    // Reply-all includes other recipients in CC, excluding own account email
    compose.open_reply_all(&msg, Some(work), None);
    assert_eq!(compose.to.text(), "support@acme-corp.example");
    assert!(compose.cc.text().contains("bob@acme-corp.example"));
    assert!(!compose.cc.text().contains(&work.email));

    // Forward prefixes Fwd: and clears To
    compose.open_forward(&msg, Some(work), None);
    assert!(compose.to.text().is_empty());
    assert!(compose.subject.text().starts_with("Fwd: "));

    // mailto: prefill
    let intent = vexel_mail_core::parse_mailto_uri(
        "mailto:test@example.de?cc=cc@example.de&subject=Hi&body=Text",
    )
    .unwrap();
    compose.open_mailto(&intent, Some(work), None);
    assert_eq!(compose.to.text(), "test@example.de");
    assert_eq!(compose.cc.text(), "cc@example.de");
    assert_eq!(compose.subject.text(), "Hi");
    assert!(compose.body.text().starts_with("Text"));
}

#[test]
fn wrap_line_segments_breaks_at_spaces_and_handles_empty() {
    let mut text = TextEngine::new();
    let theme = default_fallback_theme();
    let style = TextStyle {
        font_family: Some(theme.typography.ui_font.as_str()),
        size: 13.0,
        ..TextStyle::default()
    };
    assert_eq!(
        wrap_line_segments(&mut text, "", 120.0, style),
        vec![(0, 0)]
    );

    let long = "Dies ist ein etwas längerer Satz zum Testen des Zeilenumbruchs";
    let segs = wrap_line_segments(&mut text, long, 140.0, style);
    assert!(segs.len() >= 2, "expected line wrap, got {segs:?}");
    let reconstructed: String = segs.iter().map(|&(a, b)| &long[a..b]).collect();
    assert_eq!(reconstructed, long);
}

#[test]
fn renders_compose_and_all_dialog_modals_with_expected_hits() {
    let store = MailStore::open_in_memory().unwrap();
    seed_mailbox(&store).unwrap();
    let theme = default_fallback_theme();
    let accounts = store.list_accounts().unwrap();
    let account_unread = store.account_unread_counts().unwrap();
    let folders = store.list_folders().unwrap();
    let counts = store.counts().unwrap();
    let selection = FolderSelection::UnifiedInbox;
    let messages = store
        .query_message_headers(&selection, ListFilter::All, "")
        .unwrap();
    let selected_msg = store.get_message(&messages[0].0.id).unwrap().unwrap();
    let events = store.list_events("").unwrap();
    let contacts = store.list_contacts("").unwrap();

    let mut canvas = Canvas::new(1280, 800).unwrap();
    let mut text = TextEngine::new();
    let mut renderer = MailRenderer::new();
    let mut search = TextInput::new();
    let mut quick_reply = TextInput::new();
    let mut reader_find = ReaderFindState::new();
    let mut compose = ComposeState::new();
    let mut account_modal = AccountModalState::new();
    let mut move_modal = MoveFolderModalState::new();
    let mut folder_modal = FolderModalState::new();
    let mut event_modal = NewEventModalState::new();
    let mut contact_modal = NewContactModalState::new();
    let mut source_modal = SourceModalState::new();
    let context_menu = ContextMenuState::new();
    let remote_images = crate::images::RemoteImageCache::new();
    let mut settings = SettingsState::default();
    let no_colors = HashMap::new();
    let settings_view = SettingsView {
        accounts: &accounts,
        account_colors: &no_colors,
        focus: FocusTarget::None,
        theme_id: None,
        compact: false,
        spell_lang: "de_DE",
        reminder_minutes: 15,
        notify_new_mail: true,
        sync_limit: 50,
    };
    let multi = HashSet::new();

    // 1. Compose modal with crypto + autocomplete + attachments
    compose.open_new(Some(&accounts[0]), None);
    compose.to.set_text("ann");
    compose.attachments.push("/tmp/report.pdf".into());
    let input = MailRenderInput {
        mode: AppMode::Mail,
        theme: &theme,
        accounts: &accounts,
        account_colors: &no_colors,
        account_unread: &account_unread,
        folders: &folders,
        counts: &counts,
        selection: &selection,
        can_load_older: false,
        filter: ListFilter::All,
        group_threads: false,
        thread_counts: &no_colors,
        messages: &messages,
        selected_id: Some(&selected_msg.id),
        selected_message: Some(&selected_msg),
        multi_selected: &multi,
        undo_label: None,
        outbox: &[],
        outbox_open: false,
        spell: None,
        spell_label: "ABC",
        compose_crypto: Some("OpenPGP"),
        conversation: &[],
        events: &events,
        selected_event_id: events.first().map(|e| e.id.as_str()),
        cal_view_mode: CalendarViewMode::Agenda,
        cal_anchor_day: chrono::NaiveDate::from_ymd_opt(2026, 12, 19).unwrap(),
        hidden_calendar_accounts: &multi,
        cal_year: 2026,
        cal_month: 12,
        cal_scroll: 0.0,
        contacts: &contacts,
        contact_filter: ContactFilter::All,
        selected_contact_id: contacts.first().map(|c| c.id.as_str()),
        armed_delete: None,
        contacts_scroll: 0.0,
        compact: true,
        last_sync: Some("12:00"),
        syncing: false,
        status_msg: "",
        hovered_url: None,
        list_scroll: 0.0,
        reader_scroll: 0.0,
        reader_selection: None,
        quotes_expanded: false,
        remote_images_allowed: false,
        remote_images: &remote_images,
        remote_images_rev: 0,
        sidebar_width: None,
        list_width: None,
        context_menu: &context_menu,
        focus: FocusTarget::ComposeTo,
        pointer_pos: (-1.0, -1.0),
    };
    renderer.render(
        &mut canvas,
        &mut text,
        &input,
        &mut search,
        &mut quick_reply,
        &mut reader_find,
        &mut compose,
        &mut account_modal,
        &move_modal,
        &mut folder_modal,
        &mut event_modal,
        &mut contact_modal,
        &mut source_modal,
        &mut settings,
        &settings_view,
        1.0,
    );
    for hit in [
        UiHit::ComposeSend,
        UiHit::ComposeSaveDraft,
        UiHit::ComposeToggleSign,
        UiHit::ComposeToggleEncrypt,
        UiHit::ComposeAddAttachment,
        UiHit::ComposeRemoveAttachment(0),
        UiHit::ComposeInsertImage,
        UiHit::ComposeFormatBtn(ComposeFormat::Bold),
    ] {
        assert!(
            renderer.hits.iter().any(|(_, h)| *h == hit),
            "missing compose hit {hit:?}"
        );
    }
    assert!(renderer
        .hits
        .iter()
        .any(|(_, h)| matches!(h, UiHit::ComposePickAutocomplete(FocusTarget::ComposeTo, _))));
    compose.open = false;

    // 2. Encrypted mail in reader offers OpenEncrypted
    let mut encrypted_msg = selected_msg.clone();
    encrypted_msg.crypto = Some(vexel_mail_core::model::CryptoInfo {
        kind: vexel_mail_core::model::CryptoKind::Pgp,
        wrapped: true,
        encrypted: true,
        signature: None,
    });
    let conv = vec![store.get_message("msg-2").unwrap().unwrap()];
    let mut input2 = input;
    input2.selected_message = Some(&encrypted_msg);
    input2.conversation = &conv;
    renderer.render(
        &mut canvas,
        &mut text,
        &input2,
        &mut search,
        &mut quick_reply,
        &mut reader_find,
        &mut compose,
        &mut account_modal,
        &move_modal,
        &mut folder_modal,
        &mut event_modal,
        &mut contact_modal,
        &mut source_modal,
        &mut settings,
        &settings_view,
        1.0,
    );
    assert!(renderer
        .hits
        .iter()
        .any(|(_, h)| *h == UiHit::OpenEncrypted));

    // 3. Move-to-folder, Folder management, New Event, New Contact, Outbox & Auto-Reply modals
    move_modal.open = true;
    move_modal.account_id = accounts[0].id.clone();
    move_modal.message_ids = vec![selected_msg.id.clone()];
    move_modal.from_folder_id = Some(selected_msg.folder_id.clone());
    renderer.render(
        &mut canvas,
        &mut text,
        &input2,
        &mut search,
        &mut quick_reply,
        &mut reader_find,
        &mut compose,
        &mut account_modal,
        &move_modal,
        &mut folder_modal,
        &mut event_modal,
        &mut contact_modal,
        &mut source_modal,
        &mut settings,
        &settings_view,
        1.0,
    );
    assert!(renderer
        .hits
        .iter()
        .any(|(_, h)| matches!(h, UiHit::MoveToFolder(_))));
    assert!(renderer
        .hits
        .iter()
        .all(|(_, h)| *h != UiHit::MoveToFolder(selected_msg.folder_id.clone())));
    move_modal.open = false;

    folder_modal.open = true;
    folder_modal.account_id = accounts[0].id.clone();
    renderer.render(
        &mut canvas,
        &mut text,
        &input2,
        &mut search,
        &mut quick_reply,
        &mut reader_find,
        &mut compose,
        &mut account_modal,
        &move_modal,
        &mut folder_modal,
        &mut event_modal,
        &mut contact_modal,
        &mut source_modal,
        &mut settings,
        &settings_view,
        1.0,
    );
    assert!(renderer.hits.iter().any(|(_, h)| *h == UiHit::FolderSubmit));
    folder_modal.open = false;

    event_modal.open_fresh(
        accounts[0].id.clone(),
        chrono::NaiveDate::from_ymd_opt(2026, 12, 20).unwrap(),
    );
    renderer.render(
        &mut canvas,
        &mut text,
        &input2,
        &mut search,
        &mut quick_reply,
        &mut reader_find,
        &mut compose,
        &mut account_modal,
        &move_modal,
        &mut folder_modal,
        &mut event_modal,
        &mut contact_modal,
        &mut source_modal,
        &mut settings,
        &settings_view,
        1.0,
    );
    assert!(renderer.hits.iter().any(|(_, h)| *h == UiHit::NewEventSave));
    event_modal.open = false;

    contact_modal.open_fresh();
    renderer.render(
        &mut canvas,
        &mut text,
        &input2,
        &mut search,
        &mut quick_reply,
        &mut reader_find,
        &mut compose,
        &mut account_modal,
        &move_modal,
        &mut folder_modal,
        &mut event_modal,
        &mut contact_modal,
        &mut source_modal,
        &mut settings,
        &settings_view,
        1.0,
    );
    assert!(renderer
        .hits
        .iter()
        .any(|(_, h)| *h == UiHit::NewContactSave));
    contact_modal.open = false;

    account_modal.auto_reply.open = true;
    account_modal.auto_reply.account_id = accounts[0].id.clone();
    renderer.render(
        &mut canvas,
        &mut text,
        &input2,
        &mut search,
        &mut quick_reply,
        &mut reader_find,
        &mut compose,
        &mut account_modal,
        &move_modal,
        &mut folder_modal,
        &mut event_modal,
        &mut contact_modal,
        &mut source_modal,
        &mut settings,
        &settings_view,
        1.0,
    );
    assert!(renderer
        .hits
        .iter()
        .any(|(_, h)| *h == UiHit::AutoReplySave));
}

#[test]
fn reader_supports_text_selection_word_bounds_and_ctrl_f_find() {
    let store = MailStore::open_in_memory().unwrap();
    seed_mailbox(&store).unwrap();
    let theme = default_fallback_theme();
    let accounts = store.list_accounts().unwrap();
    let account_unread = store.account_unread_counts().unwrap();
    let folders = store.list_folders().unwrap();
    let counts = store.counts().unwrap();
    let selection = FolderSelection::UnifiedInbox;
    let messages = store
        .query_message_headers(&selection, ListFilter::All, "")
        .unwrap();
    let selected_msg = store.get_message(&messages[0].0.id).unwrap().unwrap();
    let events = store.list_events("").unwrap();
    let contacts = store.list_contacts("").unwrap();

    let mut canvas = Canvas::new(1280, 800).unwrap();
    let mut text = TextEngine::new();
    let mut renderer = MailRenderer::new();
    let mut search = TextInput::new();
    let mut quick_reply = TextInput::new();
    let mut reader_find = ReaderFindState::new();
    reader_find.open = true;
    reader_find.input.set_text("microsoft");
    let mut compose = ComposeState::new();
    let mut account_modal = AccountModalState::new();
    let move_modal = MoveFolderModalState::new();
    let mut folder_modal = FolderModalState::new();
    let mut event_modal = NewEventModalState::new();
    let mut contact_modal = NewContactModalState::new();
    let mut source_modal = SourceModalState::new();
    let context_menu = ContextMenuState::new();
    let remote_images = crate::images::RemoteImageCache::new();
    let mut settings = SettingsState::default();
    let no_colors = HashMap::new();
    let settings_view = SettingsView {
        accounts: &accounts,
        account_colors: &no_colors,
        focus: FocusTarget::None,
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
        account_colors: &no_colors,
        account_unread: &account_unread,
        folders: &folders,
        counts: &counts,
        selection: &selection,
        can_load_older: false,
        filter: ListFilter::All,
        group_threads: false,
        thread_counts: &no_colors,
        messages: &messages,
        selected_id: Some(&selected_msg.id),
        selected_message: Some(&selected_msg),
        multi_selected: &multi,
        undo_label: None,
        outbox: &[],
        outbox_open: false,
        spell: None,
        spell_label: "ABC",
        compose_crypto: None,
        conversation: &[],
        events: &events,
        selected_event_id: None,
        cal_view_mode: CalendarViewMode::Agenda,
        cal_anchor_day: chrono::NaiveDate::from_ymd_opt(2026, 12, 19).unwrap(),
        hidden_calendar_accounts: &multi,
        cal_year: 2026,
        cal_month: 12,
        cal_scroll: 0.0,
        contacts: &contacts,
        contact_filter: ContactFilter::All,
        selected_contact_id: None,
        armed_delete: None,
        contacts_scroll: 0.0,
        compact: false,
        last_sync: None,
        syncing: false,
        status_msg: "",
        hovered_url: None,
        list_scroll: 0.0,
        reader_scroll: 0.0,
        reader_selection: None,
        quotes_expanded: false,
        remote_images_allowed: false,
        remote_images: &remote_images,
        remote_images_rev: 0,
        sidebar_width: None,
        list_width: None,
        context_menu: &context_menu,
        focus: FocusTarget::ReaderFind,
        pointer_pos: (-1.0, -1.0),
    };

    renderer.render(
        &mut canvas,
        &mut text,
        &input,
        &mut search,
        &mut quick_reply,
        &mut reader_find,
        &mut compose,
        &mut account_modal,
        &move_modal,
        &mut folder_modal,
        &mut event_modal,
        &mut contact_modal,
        &mut source_modal,
        &mut settings,
        &settings_view,
        1.0,
    );

    // Find bar hit targets exist
    for hit in [
        UiHit::ReaderFindBox,
        UiHit::ReaderFindPrev,
        UiHit::ReaderFindNext,
        UiHit::ReaderFindClose,
    ] {
        assert!(
            renderer.hits.iter().any(|(_, h)| *h == hit),
            "missing {hit:?}"
        );
    }

    // Case-insensitive match finding across blocks
    let matches = renderer.reader_find_matches("microsoft");
    assert!(
        !matches.is_empty(),
        "expected matches for 'microsoft' in the fixture mail"
    );
    let first = &matches[0];

    // Selection extraction from match range
    let sel = ReaderSelection {
        anchor: ReaderPos {
            block: first.block,
            byte: first.start,
        },
        focus: ReaderPos {
            block: first.block,
            byte: first.end,
        },
    };
    assert_eq!(
        renderer.reader_selected_text(sel).as_deref(),
        Some("Microsoft")
    );

    // Reverse selection order yields identical text
    let rev = ReaderSelection {
        anchor: sel.focus,
        focus: sel.anchor,
    };
    assert_eq!(
        renderer.reader_selected_text(rev).as_deref(),
        Some("Microsoft")
    );

    // Word bounds around the middle of "Microsoft"
    let mid = ReaderPos {
        block: first.block,
        byte: first.start + 3,
    };
    let (wa, wb) = renderer.reader_word_bounds(mid).unwrap();
    assert_eq!(
        renderer
            .reader_selected_text(ReaderSelection {
                anchor: wa,
                focus: wb
            })
            .as_deref(),
        Some("Microsoft")
    );

    // Re-render with selection active (verifies highlight drawing path doesn't panic)
    input.reader_selection = Some(sel);
    renderer.render(
        &mut canvas,
        &mut text,
        &input,
        &mut search,
        &mut quick_reply,
        &mut reader_find,
        &mut compose,
        &mut account_modal,
        &move_modal,
        &mut folder_modal,
        &mut event_modal,
        &mut contact_modal,
        &mut source_modal,
        &mut settings,
        &settings_view,
        1.0,
    );

    // Source modal & context menu & splitters render cleanly
    assert!(renderer.sidebar_splitter.w > 0.0);
    assert!(renderer.list_splitter.w > 0.0);
    source_modal.open_for(
        selected_msg.subject.clone(),
        selected_msg.formatted_source(),
        "note".into(),
    );
    renderer.render(
        &mut canvas,
        &mut text,
        &input,
        &mut search,
        &mut quick_reply,
        &mut reader_find,
        &mut compose,
        &mut account_modal,
        &move_modal,
        &mut folder_modal,
        &mut event_modal,
        &mut contact_modal,
        &mut source_modal,
        &mut settings,
        &settings_view,
        1.0,
    );
    assert!(renderer.hits.iter().any(|(_, h)| *h == UiHit::SourceCopy));
    assert!(renderer.hits.iter().any(|(_, h)| *h == UiHit::SourceClose));
    source_modal.open = false;

    // Image privacy banner + Unsubscribe + Source hit targets (wide reader fits all action buttons)
    let mut wide_canvas = Canvas::new(1720, 860).unwrap();
    let mut img_msg = selected_msg.clone();
    img_msg.body_html = Some(
        "<p>Hallo</p><img src=\"https://example.org/banner.png\" alt=\"Banner\" width=\"600\" height=\"200\"/>".into(),
    );
    img_msg.list_unsubscribe = Some("https://example.org/unsub".into());
    input.selected_message = Some(&img_msg);
    renderer.render(
        &mut wide_canvas,
        &mut text,
        &input,
        &mut search,
        &mut quick_reply,
        &mut reader_find,
        &mut compose,
        &mut account_modal,
        &move_modal,
        &mut folder_modal,
        &mut event_modal,
        &mut contact_modal,
        &mut source_modal,
        &mut settings,
        &settings_view,
        1.0,
    );
    assert!(renderer
        .hits
        .iter()
        .any(|(_, h)| *h == UiHit::LoadRemoteImages));
    assert!(renderer
        .hits
        .iter()
        .any(|(_, h)| *h == UiHit::TrustImageSender));
    assert!(renderer.hits.iter().any(|(_, h)| *h == UiHit::Unsubscribe));
    assert!(renderer.hits.iter().any(|(_, h)| *h == UiHit::ViewSource));

    // Right-click context menu renders cleanly and populates action hits
    let mut menu = ContextMenuState::new();
    menu.open = true;
    menu.x = 300.0;
    menu.y = 200.0;
    menu.items = vec![
        ("Antworten".into(), UiHit::ReplyBtn, false),
        ("Quelltext".into(), UiHit::ViewSource, false),
        ("Löschen".into(), UiHit::DeleteBtn, true),
    ];
    input.context_menu = &menu;
    renderer.render(
        &mut canvas,
        &mut text,
        &input,
        &mut search,
        &mut quick_reply,
        &mut reader_find,
        &mut compose,
        &mut account_modal,
        &move_modal,
        &mut folder_modal,
        &mut event_modal,
        &mut contact_modal,
        &mut source_modal,
        &mut settings,
        &settings_view,
        1.0,
    );
    assert!(renderer
        .hits
        .iter()
        .any(|(_, h)| *h == UiHit::ContextMenuClose));
    assert!(renderer.hits.iter().any(|(_, h)| *h == UiHit::ViewSource));
    assert!(renderer
        .hits
        .iter()
        .any(|(_, h)| *h == UiHit::ToggleThreads));

    // Compose schedule toggle + input
    compose.open_new(Some(&accounts[0]), None);
    compose.schedule_open = true;
    compose.schedule_input.set_text("20.12.2026 09:00");
    input.context_menu = &context_menu;
    renderer.render(
        &mut canvas,
        &mut text,
        &input,
        &mut search,
        &mut quick_reply,
        &mut reader_find,
        &mut compose,
        &mut account_modal,
        &move_modal,
        &mut folder_modal,
        &mut event_modal,
        &mut contact_modal,
        &mut source_modal,
        &mut settings,
        &settings_view,
        1.0,
    );
    assert!(renderer
        .hits
        .iter()
        .any(|(_, h)| *h == UiHit::ComposeToggleSchedule));
    assert!(renderer
        .hits
        .iter()
        .any(|(_, h)| *h == UiHit::ComposeScheduleField));
    compose.open = false;

    // Calendar Week View + Edit/Delete Event + Recurrence selector
    input.mode = AppMode::Calendar;
    input.cal_view_mode = CalendarViewMode::Week;
    // Someone else's invitation can be deleted from the calendar but not edited.
    let invite = events
        .iter()
        .find(|e| e.response_status == vexel_mail_core::EventResponseStatus::Accepted)
        .unwrap();
    input.selected_event_id = Some(invite.id.as_str());
    renderer.render(
        &mut canvas,
        &mut text,
        &input,
        &mut search,
        &mut quick_reply,
        &mut reader_find,
        &mut compose,
        &mut account_modal,
        &move_modal,
        &mut folder_modal,
        &mut event_modal,
        &mut contact_modal,
        &mut source_modal,
        &mut settings,
        &settings_view,
        1.0,
    );
    assert!(!renderer
        .hits
        .iter()
        .any(|(_, h)| matches!(h, UiHit::EditEvent(_))));
    assert!(renderer
        .hits
        .iter()
        .any(|(_, h)| matches!(h, UiHit::DeleteEvent(_))));
    input.selected_event_id = events
        .iter()
        .find(|e| e.response_status == vexel_mail_core::EventResponseStatus::Organizer)
        .map(|e| e.id.as_str());
    renderer.render(
        &mut canvas,
        &mut text,
        &input,
        &mut search,
        &mut quick_reply,
        &mut reader_find,
        &mut compose,
        &mut account_modal,
        &move_modal,
        &mut folder_modal,
        &mut event_modal,
        &mut contact_modal,
        &mut source_modal,
        &mut settings,
        &settings_view,
        1.0,
    );
    assert!(renderer
        .hits
        .iter()
        .any(|(_, h)| *h == UiHit::CalendarSetView(CalendarViewMode::Week)));
    assert!(renderer
        .hits
        .iter()
        .any(|(_, h)| matches!(h, UiHit::ToggleCalendarAccount(_))));
    assert!(renderer
        .hits
        .iter()
        .any(|(_, h)| matches!(h, UiHit::EditEvent(_))));
    assert!(renderer
        .hits
        .iter()
        .any(|(_, h)| matches!(h, UiHit::DeleteEvent(_))));

    event_modal.open_edit(&events[0]);
    renderer.render(
        &mut canvas,
        &mut text,
        &input,
        &mut search,
        &mut quick_reply,
        &mut reader_find,
        &mut compose,
        &mut account_modal,
        &move_modal,
        &mut folder_modal,
        &mut event_modal,
        &mut contact_modal,
        &mut source_modal,
        &mut settings,
        &settings_view,
        1.0,
    );
    // Editing: the calendar and the series stay as they are; dates and all-day are editable.
    for hit in [UiHit::EventCycleRecurrence, UiHit::NewEventCycleAccount] {
        assert!(!renderer.hits.iter().any(|(_, h)| *h == hit));
    }
    for hit in [UiHit::EventFieldEndDate, UiHit::EventToggleAllDay] {
        assert!(renderer.hits.iter().any(|(_, h)| *h == hit));
    }
    event_modal.open_fresh("acc".into(), chrono::Local::now().date_naive());
    renderer.render(
        &mut canvas,
        &mut text,
        &input,
        &mut search,
        &mut quick_reply,
        &mut reader_find,
        &mut compose,
        &mut account_modal,
        &move_modal,
        &mut folder_modal,
        &mut event_modal,
        &mut contact_modal,
        &mut source_modal,
        &mut settings,
        &settings_view,
        1.0,
    );
    assert!(renderer
        .hits
        .iter()
        .any(|(_, h)| *h == UiHit::EventCycleRecurrence));
    event_modal.open = false;

    // Contacts Edit + vCard Import/Export hit targets
    input.mode = AppMode::Contacts;
    input.selected_contact_id = contacts.first().map(|c| c.id.as_str());
    renderer.render(
        &mut canvas,
        &mut text,
        &input,
        &mut search,
        &mut quick_reply,
        &mut reader_find,
        &mut compose,
        &mut account_modal,
        &move_modal,
        &mut folder_modal,
        &mut event_modal,
        &mut contact_modal,
        &mut source_modal,
        &mut settings,
        &settings_view,
        1.0,
    );
    assert!(renderer
        .hits
        .iter()
        .any(|(_, h)| matches!(h, UiHit::EditContact(_))));
    assert!(renderer.hits.iter().any(|(_, h)| *h == UiHit::ImportVCard));
    assert!(renderer.hits.iter().any(|(_, h)| *h == UiHit::ExportVCard));
}

#[test]
fn pane_widths_never_invert_on_narrow_windows() {
    // The window's minimum is 680 logical px; dragging the list splitter there used to panic
    // in f32::clamp because the list's minimum exceeded its maximum.
    for s in [1.0f32, 1.15, 2.3] {
        for w_logical in [400.0f32, 680.0, 700.0, 729.0, 1200.0] {
            let w = w_logical * s;
            for drag in [-500.0f32, 0.0, 150.0, 2000.0] {
                let (sb, list) = super::pane_widths(w, s, Some(drag), Some(drag));
                assert!(sb >= 150.0 * s - 0.5 && list >= 220.0 * s - 0.5);
            }
        }
    }
    let (sb, list) = super::pane_widths(1200.0, 1.0, None, None);
    assert_eq!((sb, list), (212.0, 324.0));
}

#[test]
fn source_lines_wrap_without_losing_text() {
    let mut modal = SourceModalState::new();
    let long = "äb ".repeat(200) + &"x".repeat(250);
    modal.open_for("s".into(), format!("A: 1\n\n{long}\n"), String::new());
    assert_eq!(modal.lines[..2], ["A: 1".to_string(), String::new()]);
    assert!(modal.lines.iter().all(|l| l.chars().count() <= 96));
    assert_eq!(modal.lines[2..].concat(), long);
}

/// The fixture mailbox and empty state for a frame; [`Fixture::input`] borrows it.
struct Fixture {
    theme: Theme,
    accounts: Vec<Account>,
    account_colors: HashMap<String, usize>,
    account_unread: HashMap<String, usize>,
    folders: Vec<Folder>,
    counts: MailboxCounts,
    selection: FolderSelection,
    thread_counts: HashMap<String, usize>,
    messages: Vec<(Message, usize)>,
    selected: Option<Message>,
    none_selected: HashSet<String>,
    events: Vec<CalendarEvent>,
    contacts: Vec<Contact>,
    remote_images: crate::images::RemoteImageCache,
    context_menu: ContextMenuState,
}

impl Fixture {
    fn mailbox() -> Self {
        let store = MailStore::open_in_memory().unwrap();
        seed_mailbox(&store).unwrap();
        let selection = FolderSelection::UnifiedInbox;
        let messages = store
            .query_message_headers(&selection, ListFilter::All, "")
            .unwrap();
        let selected = store.get_message(&messages[0].0.id).unwrap();
        Self {
            theme: default_fallback_theme(),
            accounts: store.list_accounts().unwrap(),
            account_colors: HashMap::new(),
            account_unread: store.account_unread_counts().unwrap(),
            folders: store.list_folders().unwrap(),
            counts: store.counts().unwrap(),
            selection,
            thread_counts: HashMap::new(),
            messages,
            selected,
            none_selected: HashSet::new(),
            events: store.list_events("").unwrap(),
            contacts: store.list_contacts("").unwrap(),
            remote_images: crate::images::RemoteImageCache::new(),
            context_menu: ContextMenuState::new(),
        }
    }

    /// The mail view with the first mail open, nothing hovered or focused.
    fn input(&self) -> MailRenderInput<'_> {
        MailRenderInput {
            mode: AppMode::Mail,
            theme: &self.theme,
            accounts: &self.accounts,
            account_colors: &self.account_colors,
            account_unread: &self.account_unread,
            folders: &self.folders,
            counts: &self.counts,
            selection: &self.selection,
            can_load_older: false,
            filter: ListFilter::All,
            group_threads: false,
            thread_counts: &self.thread_counts,
            messages: &self.messages,
            selected_id: self.selected.as_ref().map(|m| m.id.as_str()),
            selected_message: self.selected.as_ref(),
            multi_selected: &self.none_selected,
            undo_label: None,
            outbox: &[],
            outbox_open: false,
            spell: None,
            spell_label: "ABC",
            compose_crypto: None,
            conversation: &[],
            events: &self.events,
            selected_event_id: None,
            cal_view_mode: CalendarViewMode::Agenda,
            cal_anchor_day: chrono::NaiveDate::from_ymd_opt(2026, 12, 19).unwrap(),
            hidden_calendar_accounts: &self.none_selected,
            cal_year: 2026,
            cal_month: 12,
            cal_scroll: 0.0,
            contacts: &self.contacts,
            contact_filter: ContactFilter::All,
            selected_contact_id: None,
            armed_delete: None,
            contacts_scroll: 0.0,
            compact: false,
            last_sync: None,
            syncing: false,
            status_msg: "",
            hovered_url: None,
            list_scroll: 0.0,
            reader_scroll: 0.0,
            reader_selection: None,
            quotes_expanded: false,
            remote_images_allowed: false,
            remote_images: &self.remote_images,
            remote_images_rev: 0,
            sidebar_width: None,
            list_width: None,
            context_menu: &self.context_menu,
            focus: FocusTarget::None,
            pointer_pos: (-1.0, -1.0),
        }
    }
}

/// The window's widgets and dialogs: renders an input in one call.
struct Stage {
    canvas: Canvas,
    text: TextEngine,
    renderer: MailRenderer,
    search: TextInput,
    quick_reply: TextInput,
    reader_find: ReaderFindState,
    compose: ComposeState,
    account_modal: AccountModalState,
    move_modal: MoveFolderModalState,
    folder_modal: FolderModalState,
    event_modal: NewEventModalState,
    contact_modal: NewContactModalState,
    source_modal: SourceModalState,
    settings: SettingsState,
}

impl Stage {
    fn new(w: u32, h: u32) -> Self {
        Self {
            canvas: Canvas::new(w, h).unwrap(),
            text: TextEngine::new(),
            renderer: MailRenderer::new(),
            search: TextInput::new(),
            quick_reply: TextInput::new(),
            reader_find: ReaderFindState::new(),
            compose: ComposeState::new(),
            account_modal: AccountModalState::new(),
            move_modal: MoveFolderModalState::new(),
            folder_modal: FolderModalState::new(),
            event_modal: NewEventModalState::new(),
            contact_modal: NewContactModalState::new(),
            source_modal: SourceModalState::new(),
            settings: SettingsState::default(),
        }
    }

    fn render(&mut self, input: &MailRenderInput<'_>) {
        let settings_view = SettingsView {
            accounts: input.accounts,
            account_colors: input.account_colors,
            focus: input.focus,
            theme_id: None,
            compact: input.compact,
            spell_lang: "de_DE",
            reminder_minutes: 15,
            notify_new_mail: true,
            sync_limit: 50,
        };
        self.renderer.render(
            &mut self.canvas,
            &mut self.text,
            input,
            &mut self.search,
            &mut self.quick_reply,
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
            1.0,
        );
    }
}

/// Frame times for the heavy cases; run with
/// `cargo test -p vexel-mail bench_ -- --ignored --nocapture`.
const TABLE_CELLS: [&str; 4] = [
    "1",
    "Wartungsvertrag für die Heizungsanlage im Nebengebäude, zweites Halbjahr 2026",
    "2 Stück",
    "1.190,00 EUR",
];

fn mail_with_a_table() -> Fixture {
    let mut fx = Fixture::mailbox();
    let mut msg = fx.selected.clone().unwrap();
    let cells: String = TABLE_CELLS
        .iter()
        .map(|c| format!("<td>{c}</td>"))
        .collect();
    msg.body_html = Some(format!(
        "<p>Ihre Rechnung</p><table><tr><td>Pos.</td><td>Leistung</td><td>Menge</td>\
         <td>Preis</td></tr><tr>{cells}</tr></table><p>Vielen Dank</p>"
    ));
    msg.invite = None;
    fx.selected = Some(msg);
    fx
}

#[test]
fn a_long_table_cell_is_wrapped_and_its_row_grows() {
    let mut stage = Stage::new(900, 600);
    stage.render(&mail_with_a_table().input());
    let cache = stage.renderer.reader_cache.as_ref().unwrap();
    let rows: Vec<_> = cache
        .blocks
        .iter()
        .filter(|b| !b.cells.is_empty())
        .collect();
    let [head, row] = rows[..] else {
        panic!("{} table rows", rows.len());
    };
    assert!(head.cells.iter().all(|lines| lines.len() == 1));
    assert!(row.cells[1].len() > 1);
    assert!(row.height > head.height);
    for (cell, lines) in TABLE_CELLS.iter().zip(&row.cells) {
        // Long words may be broken; nothing is left out.
        let shown: String = lines.iter().map(|&(a, b)| &cell[a..b]).collect();
        assert_eq!(shown.replace(' ', ""), cell.replace(' ', ""));
    }
}

#[test]
#[ignore = "prints timings, asserts nothing"]
fn bench_frames() {
    use std::time::Instant;
    let mut fx = Fixture::mailbox();
    let mut stage = Stage::new(1600, 900);
    let time = |stage: &mut Stage, input: &MailRenderInput<'_>, label: &str| {
        stage.render(input);
        let t = Instant::now();
        for _ in 0..20 {
            stage.render(input);
        }
        eprintln!(
            "{label}: {:.2} ms/frame",
            t.elapsed().as_secs_f64() * 1000.0 / 20.0
        );
    };
    time(&mut stage, &fx.input(), "mail");
    // long snippets (Graph bodyPreview: 255 chars)
    let long = "Sehr geehrte Damen und Herren, anbei erhalten Sie die gewünschten Unterlagen für das nächste Quartal. ".repeat(3);
    let base = fx.messages[0].clone();
    fx.messages = (0..400)
        .map(|i| {
            let mut m = base.clone();
            m.0.id = format!("m{i}");
            m.0.snippet = long.chars().take(255).collect();
            m
        })
        .collect();
    time(&mut stage, &fx.input(), "mail 400 long snippets");
    for m in &mut fx.messages {
        m.0.snippet.truncate(120);
    }
    time(&mut stage, &fx.input(), "mail 400 short snippets");
    // long mail body wide
    let mut sel = fx.selected.clone().unwrap();
    sel.body_html = None;
    sel.body_text = (0..200)
        .map(|i| format!("Absatz {i}: {}", long))
        .collect::<Vec<_>>()
        .join("\n\n");
    fx.selected = Some(sel);
    let mut wide = Stage::new(2560, 1300);
    time(&mut wide, &fx.input(), "reader long mail 2560 wide");
    time(&mut stage, &fx.input(), "reader long mail 1600 wide");
    // calendar with many events
    let ev0 = fx.events[0].clone();
    fx.events = (0..1500)
        .map(|i| {
            let mut e = ev0.clone();
            e.id = format!("e{i}");
            e.start_at = ev0.start_at + chrono::Duration::hours(6 * i as i64 - 1500);
            e.end_at = e.start_at + chrono::Duration::hours(1);
            e
        })
        .collect();
    let mut input = fx.input();
    input.mode = AppMode::Calendar;
    time(&mut stage, &input, "calendar agenda 1500 events");
    input.cal_view_mode = CalendarViewMode::Week;
    time(&mut stage, &input, "calendar week 1500 events");
    input.cal_year = 2030;
    input.cal_view_mode = CalendarViewMode::Agenda;
    time(
        &mut stage,
        &input,
        "calendar agenda 1500 events, empty month",
    );
}

/// Cost of a keystroke in a long compose body and of opening a mail with a huge paragraph.
#[test]
#[ignore = "prints timings, asserts nothing"]
fn bench_layouts() {
    use std::time::Instant;
    let fx = Fixture::mailbox();
    let mut stage = Stage::new(1600, 900);
    let sentence = "Sehr geehrte Damen und Herren, anbei erhalten Sie die gewünschten Unterlagen für das nächste Quartal. ";
    let long = sentence.repeat(3);
    // compose: reply with 500 quoted lines, one keystroke
    stage.compose.open_new(Some(&fx.accounts[0]), None);
    let quote = (0..500)
        .map(|i| format!("> Zeile {i}: {}", &long[..90]))
        .collect::<Vec<_>>()
        .join("\n");
    stage.compose.body.insert_str(&quote);
    stage.compose.body.row = 0;
    stage.compose.body.col = 0;
    let mut input = fx.input();
    input.focus = FocusTarget::ComposeBody;
    stage.render(&input);
    let t = Instant::now();
    for _ in 0..5 {
        stage.compose.body.insert_str("x");
        stage.render(&input);
    }
    eprintln!(
        "compose keystroke, 500 quoted lines: {:.1} ms",
        t.elapsed().as_secs_f64() * 200.0
    );
    stage.compose.body.clear();
    stage.compose.body.insert_str(&long.repeat(10));
    stage.render(&input);
    let t = Instant::now();
    for _ in 0..5 {
        stage.compose.body.insert_str("x");
        stage.render(&input);
    }
    eprintln!(
        "compose keystroke, one 3000-char paragraph: {:.1} ms",
        t.elapsed().as_secs_f64() * 200.0
    );
    // Distinguish repeated text, unique sentences and entirely new words.
    // Warm up the chrome on an unrelated mail in each run, so no case can
    // reuse words, rows or layouts from a previous one.
    let varied = (0..180)
        .map(|n| sentence.replace("Quartal", &format!("#{n:06}")))
        .collect::<String>();
    for (id, body) in [
        ("short", long.repeat(10)),
        ("repeated", long.repeat(60)),
        ("numbered", varied),
        (
            "unique",
            (0..1890).map(|n| format!("Wort{n:05} ")).collect(),
        ),
    ] {
        let mut fx = Fixture::mailbox();
        let mut stage = Stage::new(1600, 900);
        stage.render(&fx.input());
        let sel = fx.selected.as_mut().unwrap();
        sel.id = id.into();
        sel.body_html = None;
        let (size, chars) = (body.len(), body.chars().count());
        sel.body_text = body;
        let t = Instant::now();
        stage.render(&fx.input());
        eprintln!(
            "reader open, {id}, {chars} chars ({size} bytes): {:.1} ms",
            t.elapsed().as_secs_f64() * 1000.0
        );
    }
}

#[test]
fn long_labels_are_clipped_and_chunked_on_char_boundaries() {
    let short = "Grüße aus Köln";
    assert_eq!(clip_label(short), short);
    assert!(label_chunks(short).eq([short]));

    // Two-byte characters all the way: no cut may land inside one.
    let long = "äöü ß€".repeat(60);
    let clipped = clip_label(&long);
    assert!(clipped.len() <= LABEL_CACHE_BYTES && clipped.ends_with('…'));
    assert!(long.starts_with(clipped.trim_end_matches('…')));
    let pieces: Vec<&str> = label_chunks(&long).collect();
    assert!(pieces.len() > 1 && pieces.iter().all(|p| p.len() <= LABEL_CACHE_BYTES));
    assert_eq!(pieces.concat(), long);
    assert!(
        pieces[..pieces.len() - 1].iter().all(|p| p.ends_with(' ')),
        "pieces end after a space where there is one"
    );
    // No spaces at all (a long URL): still split, still nothing lost.
    let url = "é".repeat(500);
    assert_eq!(label_chunks(&url).collect::<String>(), url);
}

#[test]
fn chunked_lines_measure_like_whole_ones() {
    let mut text = TextEngine::new();
    let theme = default_fallback_theme();
    let style = TextStyle {
        font_family: Some(theme.typography.ui_font.as_str()),
        size: 12.8,
        ..TextStyle::default()
    };
    let line =
        "Die Prüfung der Unterlagen für das dritte Quartal ergab keine Auffälligkeiten. ".repeat(5);
    assert!(line.len() > 2 * LABEL_CACHE_BYTES);
    let whole = text.measure_width(&line, style);
    let pieces = text.measure_line(&line, style);
    assert!(
        (whole - pieces).abs() < 1.0,
        "chunked {pieces} vs whole {whole}"
    );
}

#[test]
fn wrapping_a_huge_paragraph_keeps_every_byte_and_fits_the_width() {
    let mut text = TextEngine::new();
    let theme = default_fallback_theme();
    let style = TextStyle {
        font_family: Some(theme.typography.ui_font.as_str()),
        size: 12.8,
        ..TextStyle::default()
    };
    // Words, a long unbreakable run and narrow glyphs (more of them fit than the window
    // guesses), without a single line break.
    let para = format!(
        "{}{}{}",
        "Größere Anhänge überträgt der Server nur zögerlich. ".repeat(40),
        "x".repeat(700),
        " il.,;:".repeat(120)
    );
    for max_w in [90.0f32, 420.0, 1900.0] {
        let segs = wrap_line_segments(&mut text, &para, max_w, style);
        let joined: String = segs.iter().map(|&(a, b)| &para[a..b]).collect();
        assert_eq!(joined, para, "width {max_w}");
        for &(a, b) in &segs {
            let w = text.measure_line(para[a..b].trim_end(), style);
            assert!(
                w <= max_w + 1.0,
                "row {a}..{b} is {w} px wide, limit {max_w}"
            );
        }
        // Rows are filled: a row that ends in the middle of the text is followed by a word
        // that would not have fitted behind it.
        for pair in segs.windows(2) {
            let (a, b) = pair[0];
            let next_word = para[pair[1].0..pair[1].1]
                .split_inclusive(' ')
                .next()
                .unwrap_or("");
            let with_next = format!("{}{}", &para[a..b], next_word.trim_end());
            assert!(
                text.measure_line(&with_next, style) > max_w,
                "row {a}..{b} was broken early at width {max_w}"
            );
        }
    }
}

#[test]
fn compose_rewraps_only_changed_lines() {
    let fx = Fixture::mailbox();
    let mut stage = Stage::new(1280, 800);
    stage.compose.open_new(Some(&fx.accounts[0]), None);
    stage
        .compose
        .body
        .insert_str("Erste Zeile\n> Zitat\n> Zitat\nLetzte Zeile");
    let mut input = fx.input();
    input.focus = FocusTarget::ComposeBody;
    stage.render(&input);
    // Three different lines, one of them twice.
    assert_eq!(stage.renderer.compose_line_wraps.len(), 3);
    assert_eq!(stage.renderer.compose_vrows.len(), 4);
    let kept = stage.renderer.compose_line_wraps["> Zitat"].clone();

    stage.compose.body.insert_str("!");
    stage.render(&input);
    let wraps = &stage.renderer.compose_line_wraps;
    assert!(wraps.contains_key("Letzte Zeile!") && !wraps.contains_key("Letzte Zeile"));
    assert!(
        Rc::ptr_eq(&kept, &wraps["> Zitat"]),
        "an untouched line is not wrapped again"
    );
}

#[test]
fn compose_reuses_unchanged_sections_of_a_long_paragraph() {
    let fx = Fixture::mailbox();
    let mut stage = Stage::new(1220, 740);
    stage.compose.open_new(fx.accounts.first(), None);
    let paragraph: String = (0..100)
        .map(|i| format!("Grüße aus Köln Nr. {i}. "))
        .collect();
    stage.compose.body.insert_str(&paragraph);
    stage.render(&fx.input());
    let count = stage.renderer.compose_wrap_probes.len();
    assert!(count > 10);
    stage.compose.body.insert_str("Neu");
    stage.render(&fx.input());
    assert!(stage.renderer.compose_wrap_probes.len() <= count + 4);
    let rows = stage.renderer.compose_vrows.clone();
    stage.renderer = MailRenderer::new();
    stage.render(&fx.input());
    assert_eq!(rows, stage.renderer.compose_vrows);
    stage.compose.open = false;
    stage.render(&fx.input());
    assert!(stage.renderer.compose_wrap_probes.is_empty());
}

#[test]
fn reader_prose_wrap_matches_whole_row_shaping() {
    let mut text = TextEngine::new();
    let theme = default_fallback_theme();
    let style = TextStyle {
        font_family: Some(theme.typography.ui_font.as_str()),
        size: 14.72,
        ..TextStyle::default()
    };
    let prose = "Grüße aus Köln, weitere Unterlagen für das nächste Quartal. ".repeat(6);
    let complex = "Grüße A\u{301}ß مرحبا 中文 👩‍👩‍👧‍👦 Straße ".repeat(5);
    let long_url = format!(
        "{}https://example.org/{} Ende",
        "Vorweg ".repeat(8),
        "a".repeat(220)
    );
    let spaces = "  Eins  zwei drei   vier     fünf. ".repeat(8);
    let narrow = "W iii ".repeat(32);
    let edge = text.measure_width("Grüße aus Köln,", style);
    // Compare every byte range to the editor's existing whole-row shaping.
    for (line, width) in [
        (&prose, 215.0),
        (&prose, edge),
        (&prose, edge - 0.1),
        (&prose, edge + 0.1),
        (&prose, 720.0),
        (&complex, 260.0),
        (&long_url, 175.0),
        (&spaces, 180.0),
        (&narrow, text.measure_width(" i", style) + 0.01),
    ] {
        let expected =
            wrap_line_with_probes(&mut text, line, width, style, Some(&mut HashMap::new()));
        let rows = wrap_line_segments(&mut text, line, width, style);
        assert_eq!(rows, expected, "width {width}, text {line}");
    }
}

#[test]
fn reader_long_prose_keeps_selection_links_and_image_controls() {
    let mut fx = Fixture::mailbox();
    let msg = fx.selected.as_mut().unwrap();
    let text = "Grüße aus Köln, weitere Unterlagen für das nächste Quartal. ".repeat(32);
    let url = "https://example.org/detail";
    let image = "https://example.org/banner.png";
    msg.body_html = Some(format!(
        r#"<p>{text}</p><p><a href="{url}">Details</a></p><img src="{image}" alt="Banner"/>"#
    ));
    msg.body_text.clear();
    let mut stage = Stage::new(1200, 820);
    let mut input = fx.input();
    stage.render(&input);
    assert_eq!(stage.renderer.reader_image_urls(), [image]);
    assert!(stage
        .renderer
        .hits
        .iter()
        .any(|(_, h)| *h == UiHit::LoadRemoteImages));
    let matches = stage.renderer.reader_find_matches("grüße");
    assert_eq!(matches.len(), 32);
    let first = &matches[0];
    let last = &matches[2];
    assert!(last.y_off > first.y_off);
    let selection = ReaderSelection {
        anchor: ReaderPos {
            block: first.block,
            byte: first.start,
        },
        focus: ReaderPos {
            block: last.block,
            byte: last.end,
        },
    };
    assert_eq!(
        stage.renderer.reader_selected_text(selection).as_deref(),
        Some(&text[..last.end])
    );
    input.reader_selection = Some(selection);
    input.reader_scroll = stage.renderer.reader_max_scroll;
    stage.render(&input);
    assert!(stage
        .renderer
        .hits
        .iter()
        .any(|(_, h)| matches!(h, UiHit::OpenUrl(u) if u == url)));
    input.reader_scroll = 0.0;
    input.remote_images_allowed = true;
    input.remote_images_rev += 1;
    stage.render(&input);
    assert_eq!(stage.renderer.reader_image_urls(), [image]);
    assert!(!stage
        .renderer
        .hits
        .iter()
        .any(|(_, h)| *h == UiHit::LoadRemoteImages));
}

#[test]
fn reader_draws_rows_longer_than_the_label_cache() {
    let mut fx = Fixture::mailbox();
    let mut msg = fx.selected.clone().unwrap();
    msg.body_html = None;
    msg.body_text =
        "Ein Absatz ohne Umbruch, der in einem sehr breiten Fenster lange Zeilen ergibt. "
            .repeat(30);
    fx.selected = Some(msg);
    let mut stage = Stage::new(3200, 900);
    stage.reader_find.open = true;
    stage.reader_find.input.set_text("fenster");
    let mut input = fx.input();
    stage.render(&input);
    let layout = stage.renderer.reader_cache.as_ref().unwrap();
    let longest = layout
        .blocks
        .iter()
        .flat_map(|b| b.lines.iter().map(|&(a, e)| e - a))
        .max()
        .unwrap();
    assert!(
        longest > LABEL_CACHE_BYTES,
        "test needs a long row, got {longest}"
    );
    // Find highlights and a selection across such rows are measured the same way.
    let matches = stage.renderer.reader_find_matches("fenster");
    assert_eq!(matches.len(), 30);
    input.reader_selection = Some(ReaderSelection {
        anchor: ReaderPos { block: 0, byte: 5 },
        focus: ReaderPos {
            block: matches[29].block,
            byte: matches[29].end,
        },
    });
    stage.render(&input);
}

#[test]
fn every_attachment_row_is_within_the_readers_scroll_range() {
    let mut fx = Fixture::mailbox();
    let mut msg = fx.selected.clone().unwrap();
    msg.body_html = None;
    msg.body_text = "Zeile\n\n".repeat(60);
    // Downloaded attachments: each chip carries a "save as" button, and "save all" is added.
    msg.attachments = (0..9)
        .map(|i| vexel_mail_core::model::Attachment {
            id: format!("att{i}"),
            filename: format!("Quartalsbericht-Anlage-{i}.pdf"),
            mime_type: "application/pdf".into(),
            size_bytes: 120_000,
            local_path: Some(format!("/tmp/anlage-{i}.pdf")),
        })
        .collect();
    fx.selected = Some(msg);
    let mut stage = Stage::new(900, 600);
    let mut input = fx.input();
    stage.render(&input);
    assert!(stage.renderer.reader_max_scroll > 0.0);
    input.reader_scroll = stage.renderer.reader_max_scroll;
    stage.render(&input);
    let view = stage.renderer.reader_content_rect();
    let fully_visible = |hit: &UiHit| {
        stage.renderer.hits.iter().any(|(r, h)| {
            h == hit && r.h > 20.0 && r.y >= view.y && r.y + r.h <= view.y + view.h + 0.5
        })
    };
    assert!(
        fully_visible(&UiHit::SaveAllAttachments),
        "the last chip cannot be scrolled into view"
    );
    assert!(fully_visible(&UiHit::SaveAttachment(8)));
    assert!(fully_visible(&UiHit::OpenAttachment(
        "/tmp/anlage-8.pdf".into()
    )));
}

#[test]
fn find_scrolls_to_the_row_a_match_starts_on() {
    let mut fx = Fixture::mailbox();
    let mut msg = fx.selected.clone().unwrap();
    let body: Vec<String> = (0..80).map(|i| format!("wort{i:02}x")).collect();
    msg.body_html = None;
    msg.body_text = body.join(" ");
    fx.selected = Some(msg.clone());
    let mut stage = Stage::new(1100, 700);
    stage.render(&fx.input());
    let rows = stage.renderer.reader_cache.as_ref().unwrap().blocks[0]
        .lines
        .clone();
    assert!(rows.len() >= 2, "the paragraph must wrap");
    let word_at = |byte: usize| msg.body_text[byte..].split(' ').next().unwrap().to_string();
    let y_of = |word: &str| stage.renderer.reader_find_matches(word)[0].y_off;
    let first = y_of(&word_at(0));
    // The first word of the second row is on the second row …
    let second_row = y_of(&word_at(rows[1].0));
    assert!(second_row > first, "{second_row} vs {first}");
    // … and the last word of the first row still on the first.
    let last_of_first = msg.body_text[..rows[0].1]
        .trim_end()
        .rsplit(' ')
        .next()
        .unwrap();
    assert_eq!(y_of(last_of_first), first);
}

#[test]
fn compose_body_undo_goes_back_word_by_word_and_redo_returns() {
    use vexel_ui::InputKey;
    let mut body = MultiLineBody::new();
    // Prefilled text (quote, signature) is not an undo step.
    body.insert_str("\n\n-- \nMax");
    body.row = 0;
    body.col = 0;
    let key = |body: &mut MultiLineBody, k: InputKey, ctrl: bool, shift: bool| {
        body.handle_key(k, None, ctrl, shift, false)
    };
    for ch in "Hallo Welt".chars() {
        key(&mut body, InputKey::Char(ch), false, false);
    }
    assert_eq!(body.lines[0], "Hallo Welt");
    assert!(key(&mut body, InputKey::Char('z'), true, false));
    assert_eq!(body.lines[0], "Hallo ");
    assert!(key(&mut body, InputKey::Char('z'), true, false));
    assert_eq!(body.text(), "\n\n-- \nMax");
    assert!(
        !key(&mut body, InputKey::Char('z'), true, false),
        "nothing left to undo"
    );
    assert_eq!(body.text(), "\n\n-- \nMax", "the prefilled text stays");
    assert!(key(&mut body, InputKey::Char('z'), true, true));
    assert!(key(&mut body, InputKey::Char('y'), true, false));
    assert_eq!(body.lines[0], "Hallo Welt");
    assert_eq!((body.row, body.col), (0, 10));

    // Select all + a key press wipes the mail: one undo brings it back.
    key(&mut body, InputKey::Char('a'), true, false);
    key(&mut body, InputKey::Char('x'), false, false);
    assert_eq!(body.text(), "x");
    key(&mut body, InputKey::Char('z'), true, false);
    assert_eq!(body.text(), "Hallo Welt\n\n-- \nMax");
    // Format buttons are steps too; a new edit drops what could be redone.
    body.select_all();
    body.apply_format(ComposeFormat::Quote);
    assert!(!body.redo());
    assert!(body.text().starts_with("> Hallo Welt\n> \n> -- "));
    assert!(body.undo());
    assert_eq!(body.text(), "Hallo Welt\n\n-- \nMax");
    // Typing somewhere else starts a new step instead of joining the old word.
    body.move_to(0, 0, false);
    key(&mut body, InputKey::Char('a'), false, false);
    body.move_to(3, 3, false);
    key(&mut body, InputKey::Char('b'), false, false);
    key(&mut body, InputKey::Char('z'), true, false);
    assert_eq!(body.text(), "aHallo Welt\n\n-- \nMax");
}

#[test]
fn compose_body_pastes_into_the_middle_of_a_line() {
    let mut body = MultiLineBody::new();
    body.insert_str("Anfang Ende");
    body.col = "Anfang ".len();
    body.insert_str("eins\r\n\tzwei\ndrei ");
    assert_eq!(body.text(), "Anfang eins\n    zwei\ndrei Ende");
    assert_eq!((body.row, body.col), (2, 5));
    // A big paste stays fast (it was quadratic in the length of the line).
    let big = "wort ".repeat(40_000);
    body.col = 2;
    let t = std::time::Instant::now();
    body.insert_str(&big);
    assert!(t.elapsed() < std::time::Duration::from_secs(2));
    assert_eq!(body.lines[2].len(), big.len() + "drei Ende".len());
}

#[test]
fn compose_shows_all_attachments_in_rows_or_counts_the_rest() {
    let fx = Fixture::mailbox();
    let mut stage = Stage::new(1280, 800);
    stage.compose.open_new(Some(&fx.accounts[0]), None);
    let removable = |stage: &Stage| {
        stage
            .renderer
            .hits
            .iter()
            .filter(|(_, h)| matches!(h, UiHit::ComposeRemoveAttachment(_)))
            .count()
    };
    let body_top = |stage: &Stage| {
        stage
            .renderer
            .hits
            .iter()
            .find(|(_, h)| *h == UiHit::ComposeFieldBody)
            .map(|(r, _)| r.y)
            .unwrap()
    };
    stage.compose.attachments = (0..6)
        .map(|i| format!("/tmp/Quartalsbericht-Anlage-{i}.pdf"))
        .collect();
    stage.render(&fx.input());
    assert_eq!(removable(&stage), 6, "a second row instead of hidden files");
    let two_rows = body_top(&stage);
    stage.compose.attachments.truncate(2);
    stage.render(&fx.input());
    assert!(
        body_top(&stage) < two_rows,
        "the body starts below the rows"
    );
    // More than three rows: the rest is counted, the body keeps its place.
    stage.compose.attachments = (0..40)
        .map(|i| format!("/tmp/Quartalsbericht-Anlage-{i}.pdf"))
        .collect();
    stage.render(&fx.input());
    let shown = removable(&stage);
    assert!((3..40).contains(&shown), "{shown} chips");
    let rows: HashSet<i32> = stage
        .renderer
        .hits
        .iter()
        .filter(|(_, h)| matches!(h, UiHit::ComposeRemoveAttachment(_)))
        .map(|(r, _)| r.y as i32)
        .collect();
    assert_eq!(rows.len(), 3);
}

#[test]
fn compose_scrolls_only_to_keep_the_caret_in_view() {
    let fx = Fixture::mailbox();
    let mut stage = Stage::new(1280, 800);
    stage.compose.open_new(Some(&fx.accounts[0]), None);
    let text: Vec<String> = (0..60).map(|i| format!("Zeile {i}")).collect();
    stage.compose.body.insert_str(&text.join("\n"));
    let mut input = fx.input();
    input.focus = FocusTarget::ComposeBody;
    stage.render(&input);
    let bottom = stage.renderer.compose_first_line;
    assert!(
        bottom > 0,
        "the caret is on the last line, the text is scrolled"
    );
    // One line up: the caret moves, the text does not.
    stage.compose.body.move_up(false);
    stage.render(&input);
    assert_eq!(stage.renderer.compose_first_line, bottom);
    // Above the visible part: the text follows.
    stage.compose.body.move_to(3, 0, false);
    stage.render(&input);
    assert_eq!(stage.renderer.compose_first_line, 3);
    stage.compose.body.move_to(4, 0, false);
    stage.render(&input);
    assert_eq!(stage.renderer.compose_first_line, 3);
    // Text removed below: no empty rows at the end.
    stage.compose.body.clear();
    stage.render(&input);
    assert_eq!(stage.renderer.compose_first_line, 0);
}

#[test]
fn scrolled_cards_are_not_clickable_through_the_list_headers() {
    let mut fx = Fixture::mailbox();
    let base = fx.contacts[0].clone();
    fx.contacts = (0..40)
        .map(|i| {
            let mut c = base.clone();
            c.id = format!("c{i}");
            c
        })
        .collect();
    let ev = fx.events[0].clone();
    fx.events = (0..40)
        .map(|i| {
            let mut e = ev.clone();
            e.id = format!("e{i}");
            e
        })
        .collect();
    // The calendar shows the colour chosen for an account, not the one of its position.
    fx.account_colors.insert(fx.accounts[0].id.clone(), 3);
    let mut stage = Stage::new(1280, 800);
    let mut input = fx.input();
    for (mode, scroll) in [(AppMode::Contacts, 30.0), (AppMode::Calendar, 50.0)] {
        input.mode = mode;
        input.contacts_scroll = scroll;
        input.cal_scroll = scroll;
        stage.render(&input);
        let view = stage.renderer.list_viewport;
        let cards: Vec<UiRect> = stage
            .renderer
            .hits
            .iter()
            .filter(|(_, h)| matches!(h, UiHit::SelectContact(_) | UiHit::SelectEvent(_)))
            .map(|(r, _)| *r)
            .collect();
        assert!(cards.len() > 3);
        assert!(
            cards.iter().all(|r| r.y >= view.y - 0.5),
            "{mode:?}: a card reaches under the header"
        );
    }
}

#[test]
fn long_wrapped_text_is_drawn_in_paragraphs_of_the_same_height() {
    let mut text = TextEngine::new();
    let mut canvas = Canvas::new(600, 2000).unwrap();
    let theme = default_fallback_theme();
    let style = TextStyle {
        font_family: Some(theme.typography.ui_font.as_str()),
        size: 12.6,
        color: Color::rgba(255, 255, 255, 255),
        ..TextStyle::default()
    };
    // An invitation's description: paragraphs, blank lines, 2000 characters.
    let para = "Bitte bringt die Unterlagen für die Besprechung der Quartalszahlen mit. ";
    let body = format!(
        "{}\n\n{}\n{}\n\nViele Grüße",
        para.repeat(8),
        para.repeat(9),
        para.repeat(10)
    );
    assert!(body.len() > 1024);
    let whole = text.draw_text_wrapped(&mut canvas, &body, 10, 10, 500, 1900, 1.48, style);
    let pieces = text.draw_wrapped(&mut canvas, &body, 10, 10, 500, 1900, 1.48, style);
    assert_eq!(pieces, whole);
    // The height limit holds for the pieces too.
    assert_eq!(
        text.draw_wrapped(&mut canvas, &body, 10, 10, 500, 100, 1.48, style),
        100
    );
}

/// A reply on top of the mail it answers, which in turn quotes an older one.
fn reply_chain_text() -> String {
    let mut text = String::from(
        "Hallo Erika,\n\ndas passt mir gut, bis Donnerstag.\n\nViele Grüße\nMax\n\n\
         -- \nMax Mustermann\nBeispiel GmbH\n\n\
         Am 12.03.2026 um 14:07 schrieb Erika Mustermann:\n",
    );
    for i in 0..30 {
        text.push_str(&format!(
            "> Absatz {i} der zitierten Nachricht mit dem Stichwort Zitatwort{i}.\n>\n"
        ));
    }
    text.push_str(">> Am 11.03.2026 um 09:00 schrieb Max Mustermann:\n>> Lass uns telefonieren.\n");
    text
}

#[test]
fn quoted_tail_is_folded_behind_a_toggle_until_asked_for() {
    let mut fx = Fixture::mailbox();
    let mut msg = fx.selected.clone().unwrap();
    msg.subject = "Re: Termin".into();
    msg.body_html = None;
    msg.body_text = reply_chain_text();
    msg.invite = None;
    msg.attachments = vec![vexel_mail_core::model::Attachment {
        id: "att0".into(),
        filename: "Agenda.pdf".into(),
        mime_type: "application/pdf".into(),
        size_bytes: 120_000,
        local_path: Some("/tmp/agenda.pdf".into()),
    }];
    fx.selected = Some(msg);
    let mut stage = Stage::new(1100, 700);
    let mut input = fx.input();
    stage.render(&input);

    let toggle = |stage: &Stage| {
        stage
            .renderer
            .hits
            .iter()
            .find(|(_, h)| *h == UiHit::ToggleQuotedText)
            .map(|(r, _)| *r)
    };
    let attachment = UiHit::OpenAttachment("/tmp/agenda.pdf".into());
    let view = stage.renderer.reader_content_rect();
    // Folded: the mail fits the pane, the toggle and the attachment are right there.
    let folded_toggle = toggle(&stage).expect("a toggle in front of the quoted tail");
    assert_eq!(stage.renderer.reader_max_scroll, 0.0);
    assert!(stage.renderer.reader_max_scroll_unfolded > 0.0);
    assert!(stage
        .renderer
        .hits
        .iter()
        .any(|(r, h)| *h == attachment && r.y > folded_toggle.y && r.y + r.h <= view.y + view.h));
    let first_hidden = stage.renderer.reader_hidden_from.unwrap();
    {
        let layout = stage.renderer.reader_cache.as_ref().unwrap();
        assert!(layout.blocks[first_hidden]
            .plain_text
            .starts_with("Am 12.03.2026 um 14:07 schrieb"));
        // The signature in front of it is drawn in the quiet colour, the text is not.
        assert!(layout.blocks[first_hidden - 1].dim);
        assert!(!layout.blocks[0].dim);
    }
    // A click below the toggle lands in visible text, never in the folded blocks.
    let pos = stage
        .renderer
        .reader_point_to_pos(
            folded_toggle.x + 4.0,
            folded_toggle.y + folded_toggle.h + 60.0,
            &mut stage.text,
            &fx.theme,
        )
        .unwrap();
    assert!(pos.block < first_hidden);

    // The find bar still searches the whole mail and says when a match is folded away …
    let in_quote = stage.renderer.reader_find_matches("Zitatwort17");
    assert_eq!(in_quote.len(), 1);
    assert!(stage.renderer.reader_fold_hides(&in_quote));
    let in_text = stage.renderer.reader_find_matches("Donnerstag");
    assert!(!stage.renderer.reader_fold_hides(&in_text));
    // … which unfolds the quote: the match can be scrolled to at once.
    stage.renderer.reader_unfold_quote();
    assert!(stage.renderer.reader_max_scroll >= in_quote[0].y_off - view.h);

    // Unfolded: the toggle in the same place; the quote follows and the attachment moves down.
    input.quotes_expanded = true;
    stage.render(&input);
    let shown_toggle = toggle(&stage).unwrap();
    assert_eq!(
        (shown_toggle.x, shown_toggle.y),
        (folded_toggle.x, folded_toggle.y)
    );
    assert_eq!(stage.renderer.reader_hidden_from, None);
    assert!(stage.renderer.reader_max_scroll > 0.0);
    assert!(!stage.renderer.reader_fold_hides(&in_quote));
    assert!(!stage
        .renderer
        .hits
        .iter()
        .any(|(r, h)| *h == attachment && r.y + r.h <= view.y + view.h));
    input.reader_scroll = stage.renderer.reader_max_scroll;
    stage.render(&input);
    assert!(stage.renderer.hits.iter().any(|(_, h)| *h == attachment));

    // A mail without a quoted tail has no toggle.
    let mut plain = fx.selected.clone().unwrap();
    plain.body_text = "Hallo,\n\nbis morgen.\n".into();
    fx.selected = Some(plain);
    let mut stage = Stage::new(1100, 700);
    stage.render(&fx.input());
    assert_eq!(toggle(&stage), None);
}

#[test]
fn narrow_windows_leave_the_reader_room_and_cut_no_buttons() {
    // The list gives way first, then the sidebar; neither goes below its minimum.
    let s = 1.15f32;
    for w_logical in [680.0f32, 760.0, 900.0, 1220.0] {
        let w = w_logical * s;
        let (sb, list) = super::pane_widths(w, s, None, None);
        let reader = w - sb - list;
        assert!(sb >= 150.0 * s - 0.5 && list >= 220.0 * s - 0.5);
        let at_minimum = sb <= 150.0 * s + 0.5 && list <= 220.0 * s + 0.5;
        assert!(
            reader >= 330.0 * s - 1.5 || at_minimum,
            "{w_logical}: reader {reader}, sidebar {sb}, list {list}"
        );
    }
    assert_eq!(super::pane_widths(1220.0, 1.0, None, None), (212.0, 324.0));
    // A list dragged wide in a narrow window stops where the reader's minimum begins.
    let (sb, list) = super::pane_widths(900.0, 1.0, Some(212.0), Some(600.0));
    assert_eq!((sb, list), (212.0, 358.0));

    // No click target reaches beyond the window in any view, also not at the smallest size.
    let fx = Fixture::mailbox();
    for (w, h) in [(680u32, 420u32), (760, 560), (900, 600)] {
        for (mode, view) in [
            (AppMode::Mail, CalendarViewMode::Agenda),
            (AppMode::Calendar, CalendarViewMode::Agenda),
            (AppMode::Calendar, CalendarViewMode::Week),
            (AppMode::Contacts, CalendarViewMode::Agenda),
        ] {
            let mut stage = Stage::new(w, h);
            let mut input = fx.input();
            input.mode = mode;
            input.cal_view_mode = view;
            input.selected_event_id = fx.events.first().map(|e| e.id.as_str());
            input.selected_contact_id = fx.contacts.first().map(|c| c.id.as_str());
            stage.render(&input);
            for (r, hit) in &stage.renderer.hits {
                assert!(
                    r.x >= -0.5 && r.x + r.w <= w as f32 + 0.5,
                    "{w}x{h} {mode:?}/{view:?}: {hit:?} at {r:?} leaves the window"
                );
            }
            if mode == AppMode::Calendar {
                // The view switcher stays above the status bar.
                let switcher = stage
                    .renderer
                    .hits
                    .iter()
                    .find(|(_, hit)| *hit == UiHit::CalendarSetView(CalendarViewMode::Week))
                    .map(|(r, _)| *r)
                    .expect("view switcher");
                assert!(switcher.y + switcher.h <= h as f32 - 25.0 * 1.15);
            }
        }
    }
}

/// Writes `canvas` as a PNG file.
fn write_png(canvas: &Canvas, path: &std::path::Path) {
    let file = std::fs::File::create(path).unwrap();
    let mut enc = png::Encoder::new(
        std::io::BufWriter::new(file),
        canvas.width(),
        canvas.height(),
    );
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().unwrap();
    writer.write_image_data(canvas.as_rgba_bytes()).unwrap();
}

/// A mailbox with 60 folders of the user's own (`many-0` …) in the first account.
fn mailbox_with_many_folders() -> Fixture {
    let mut fx = Fixture::mailbox();
    let account_id = fx.accounts[0].id.clone();
    for i in 0..60 {
        fx.folders.push(Folder {
            id: format!("many-{i}"),
            account_id: account_id.clone(),
            name: format!("Projekt {i}"),
            role: vexel_mail_core::FolderRole::Custom,
            remote_name: format!("Projekt {i}"),
            ..fx.folders[0].clone()
        });
    }
    fx
}

/// Frames of the fixture mailbox as PNG files, to look at a layout without a Wayland session:
/// `VEXEL_MAIL_SHOTS=/some/dir cargo test -p vexel-mail shots_ -- --ignored`.
#[test]
#[ignore = "writes PNG files, asserts nothing"]
fn shots_of_the_views() {
    let Some(dir) = std::env::var_os("VEXEL_MAIL_SHOTS").map(std::path::PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    let fx = Fixture::mailbox();
    for (w, h) in [(1220, 740), (900, 600), (760, 560), (680, 420)] {
        for mode in [AppMode::Mail, AppMode::Calendar, AppMode::Contacts] {
            let mut stage = Stage::new(w, h);
            let mut input = fx.input();
            input.mode = mode;
            stage.render(&input);
            write_png(&stage.canvas, &dir.join(format!("{mode:?}-{w}x{h}.png")));
        }
        let mut stage = Stage::new(w, h);
        let mut input = fx.input();
        input.mode = AppMode::Calendar;
        input.cal_view_mode = CalendarViewMode::Week;
        stage.render(&input);
        write_png(&stage.canvas, &dir.join(format!("Week-{w}x{h}.png")));
        let many = mailbox_with_many_folders();
        let mut stage = Stage::new(w, h);
        for name in ["Folders-top", "Folders-end"] {
            stage.render(&many.input());
            write_png(&stage.canvas, &dir.join(format!("{name}-{w}x{h}.png")));
            stage.renderer.scroll_sidebar(20.0, 200.0, 1e6);
        }
        let mut stage = Stage::new(w, h);
        stage.render(&mail_with_a_table().input());
        write_png(&stage.canvas, &dir.join(format!("Table-{w}x{h}.png")));
        // A reply chain, its quoted tail folded and shown.
        let mut reply = Fixture::mailbox();
        let mut msg = reply.selected.clone().unwrap();
        msg.subject = "Re: Termin".into();
        msg.body_html = None;
        msg.body_text = reply_chain_text();
        msg.invite = None;
        reply.selected = Some(msg);
        for expanded in [false, true] {
            let mut stage = Stage::new(w, h);
            let mut input = reply.input();
            input.quotes_expanded = expanded;
            stage.render(&input);
            let name = if expanded {
                "Quote-shown"
            } else {
                "Quote-folded"
            };
            write_png(&stage.canvas, &dir.join(format!("{name}-{w}x{h}.png")));
        }
        let mut stage = Stage::new(w, h);
        stage.compose.open_new(fx.accounts.first(), None);
        stage.render(&fx.input());
        write_png(&stage.canvas, &dir.join(format!("Compose-{w}x{h}.png")));
        let mut stage = Stage::new(w, h);
        stage.settings.open_at(SettingsPage::General, None);
        stage.render(&fx.input());
        write_png(&stage.canvas, &dir.join(format!("Settings-{w}x{h}.png")));
    }
}

#[test]
fn folders_below_the_window_edge_are_reached_by_scrolling() {
    let fx = mailbox_with_many_folders();
    let last = UiHit::SelectFolder(FolderSelection::CustomFolder {
        account_id: fx.accounts[0].id.clone(),
        folder_id: "many-59".into(),
    });
    let first = UiHit::SelectFolder(FolderSelection::UnifiedInbox);
    let mut stage = Stage::new(900, 600);
    let input = fx.input();
    stage.render(&input);
    let find = |stage: &Stage, hit: &UiHit| {
        let hits = &stage.renderer.hits;
        hits.iter().find(|(_, h)| h == hit).map(|(r, _)| *r)
    };
    let inbox = find(&stage, &first).unwrap();
    assert!(find(&stage, &last).is_none());
    // Beside the folder list the wheel is for something else.
    assert!(!stage.renderer.scroll_sidebar(500.0, 300.0, 1e6));
    assert!(stage.renderer.scroll_sidebar(inbox.x, inbox.y, 1e6));
    stage.render(&input);
    let row = find(&stage, &last).expect("the last folder can be clicked");
    let bottom = 600.0 - 25.0;
    assert!(row.h > 20.0 && row.y + row.h < bottom && row.y + row.h > bottom - 20.0);
    // Nothing of what is scrolled away can be clicked through the toolbar.
    assert!(find(&stage, &first).is_none());
    stage.renderer.scroll_sidebar(inbox.x, inbox.y, -1e6);
    stage.render(&input);
    assert_eq!(find(&stage, &first).map(|r| r.y), Some(inbox.y));
}
