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
            &mut compose,
            modal,
            &move_modal,
            &mut folder_modal,
            &mut event_modal,
            &mut contact_modal,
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
