use chrono::NaiveDate;
use smithay_client_toolkit::seat::keyboard::Keysym;
use vexel_ui::InputKey;

use super::{
    due_reminders, keysym_to_input_key, parse_local_date, parse_local_datetime,
    points_at_server_addresses, reminder_text,
};

/// A draft that is continued still has its Cc, Bcc, the mail it answers and its encryption.
#[test]
fn a_continued_draft_keeps_everything_it_was_written_with() {
    use super::continued_draft;
    use crate::ui::ComposeState;
    use vexel_mail_core::{Account, MailStore, OutgoingDraft, ProtocolKind};
    let store = MailStore::open_in_memory().unwrap();
    let account = Account {
        id: "a".into(),
        name: "Test".into(),
        email: "test@example.org".into(),
        protocol: ProtocolKind::Imap,
        host: String::new(),
        enabled: true,
    };
    store.upsert_account(&account).unwrap();
    let here = std::env::current_exe().unwrap();
    let here = here.to_string_lossy().into_owned();
    let draft = OutgoingDraft {
        account_id: "a".into(),
        to: vec!["anna@example.org".into()],
        cc: vec!["chef@example.org".into()],
        bcc: vec!["ben@example.org".into()],
        subject: "Re: Angebot".into(),
        body_text: "Hallo".into(),
        in_reply_to: Some("<orig@example.org>".into()),
        reply_to: Some("team@example.org".into()),
        html_signature: Some("/tmp/team.html".into()),
        attachments: vec![here.clone()],
        sign: true,
        encrypt: true,
        ..Default::default()
    };
    let id = store.record_local_draft(&draft).unwrap().id;
    let (back, missing) = continued_draft(&store, &id).unwrap().unwrap();
    assert_eq!(missing, Some(0));
    let mut compose = ComposeState::new();
    compose.restore_draft(&back, Some(&account));
    assert_eq!(compose.to.text(), "anna@example.org");
    assert_eq!(compose.cc.text(), "chef@example.org");
    assert_eq!(compose.bcc.text(), "ben@example.org");
    assert_eq!(compose.in_reply_to.as_deref(), Some("<orig@example.org>"));
    assert_eq!(compose.draft_id.as_deref(), Some(id.as_str()));
    assert!(compose.sign && compose.encrypt);
    let restored = compose.to_draft(None);
    assert_eq!(restored.reply_to, draft.reply_to);
    assert_eq!(restored.html_signature, draft.html_signature);
    let mut second =
        vexel_mail_core::AccountConfig::new_exchange365("b", "B", "b@example.org", "tenant", "app");
    second.reply_to = Some("private@example.org".into());
    compose.switch_account(&second.to_account(), None, None);
    let switched = compose.to_draft(Some(&second));
    assert_eq!(switched.reply_to, second.reply_to);
    assert_eq!(switched.html_signature, None);

    // A file is gone: said, and the saved draft stays when the new version is stored.
    let two_files = OutgoingDraft {
        attachments: vec![here.clone(), "/nonexistent/a.pdf".into()],
        ..draft
    };
    let id = store.record_local_draft(&two_files).unwrap().id;
    let (back, missing) = continued_draft(&store, &id).unwrap().unwrap();
    assert_eq!((missing, back.draft_id), (Some(1), None));
    assert_eq!(back.attachments, [here]);

    store.delete_message(&id).unwrap();
    assert!(continued_draft(&store, &id).unwrap().is_none());
}

#[test]
fn an_unavailable_attachment_list_keeps_the_original_draft() {
    use super::continued_draft;
    use vexel_mail_core::{AccountConfig, MailStore, OutgoingDraft};
    let store = MailStore::open_in_memory().unwrap();
    let account = AccountConfig::new_exchange365("a", "Test", "test@example.org", "tenant", "app");
    store.upsert_account(&account.to_account()).unwrap();
    let draft = OutgoingDraft {
        account_id: "a".into(),
        subject: "Plan".into(),
        ..Default::default()
    };
    let mut msg = store.record_local_draft(&draft).unwrap();
    msg.remote_uid = "server".into();
    msg.id = "remote-draft".into();
    store.upsert_message(&msg).unwrap();
    for _ in 0..10 {
        store.attachments_failed(&msg.id).unwrap();
        let (back, missing) = continued_draft(&store, &msg.id).unwrap().unwrap();
        assert_eq!((missing, back.draft_id), (None, None));
        assert_eq!(back.subject, "Plan");
    }
    store
        .complete_attachments(&msg.id, &[], None, None)
        .unwrap();
    let (back, missing) = continued_draft(&store, &msg.id).unwrap().unwrap();
    assert_eq!((missing, back.draft_id), (Some(0), Some(msg.id)));
}

/// The quick reply to an encrypted mail goes out encrypted, like one from the compose window.
#[test]
fn a_quick_reply_is_encrypted_like_any_other() {
    use super::quick_reply_draft;
    use vexel_mail_core::{fixtures::seed_mailbox, FolderSelection, ListFilter, MailStore};
    let store = MailStore::open_in_memory().unwrap();
    seed_mailbox(&store).unwrap();
    let inbox = FolderSelection::UnifiedInbox;
    let mails = store.query_message_headers(&inbox, ListFilter::All, "");
    let msg = &mails.unwrap()[0].0;
    let secret = quick_reply_draft(msg, "Ja".into(), true, Some("team@example.org".into()));
    assert_eq!(secret.reply_to.as_deref(), Some("team@example.org"));
    assert!(secret.encrypt && secret.sign);
    assert_eq!(secret.to, msg.reply_addresses());
    assert_eq!(secret.in_reply_to.as_deref(), Some(msg.id.as_str()));
    let plain = quick_reply_draft(msg, "Ja".into(), false, None);
    assert!(!plain.encrypt && !plain.sign);
}

/// A rejected mail waits in the outbox until compose has it on disk.
#[test]
fn a_failed_mail_leaves_the_outbox_only_for_the_autosave() {
    use super::take_from_outbox;
    use vexel_mail_core::{MailStore, OutgoingDraft};
    let store = MailStore::open_in_memory().unwrap();
    let draft = OutgoingDraft {
        subject: "Angebot".into(),
        ..Default::default()
    };
    store.outbox_add("a", &draft, "zu groß").unwrap();
    store.outbox_hold("a", "zu groß").unwrap();

    // Disk full: opened all the same, but not taken out.
    let full = || Err(std::io::Error::other("full"));
    assert!(take_from_outbox(&store, "a", full));
    assert_eq!(store.outbox_list().unwrap().len(), 1);
    assert!(take_from_outbox(&store, "a", || Ok(())));
    assert!(store.outbox_list().unwrap().is_empty());
    // Deleted (or sent) in the meantime: not opened, the autosave left alone.
    assert!(!take_from_outbox(&store, "a", || panic!("must not save")));
}

#[test]
fn failed_autosaves_retry_even_without_another_keystroke() {
    let mut state = None;
    let full = || Err(std::io::Error::other("full"));
    assert!(super::autosave_if_changed(&mut state, 7, full).is_err());
    assert!(state.unwrap().1.is_none());
    super::autosave_if_changed(&mut state, 7, || Ok(())).unwrap();
    assert_eq!(state.unwrap().1, Some(7));
    super::autosave_if_changed(&mut state, 7, || panic!("already saved")).unwrap();
    assert!(super::autosave_if_changed(&mut state, 8, full).is_err());
    assert!(state.unwrap().1.is_none());
}

#[test]
fn local_datetimes_parse() {
    let d = NaiveDate::from_ymd_opt(2026, 12, 24).unwrap();
    assert_eq!(
        parse_local_datetime(" 24.12.2026 08:30 "),
        d.and_hms_opt(8, 30, 0)
    );
    assert_eq!(
        parse_local_datetime("2026-12-24 08:30"),
        d.and_hms_opt(8, 30, 0)
    );
    assert_eq!(parse_local_datetime("24.12.2026"), d.and_hms_opt(0, 0, 0));
    assert_eq!(parse_local_datetime("morgen"), None);
}

fn event_soon(now: chrono::DateTime<chrono::Utc>) -> vexel_mail_core::CalendarEvent {
    vexel_mail_core::CalendarEvent {
        id: "e".into(),
        account_id: "a".into(),
        remote_id: String::new(),
        title: "Review".into(),
        start_at: now + chrono::Duration::seconds(14 * 60 + 30),
        end_at: now + chrono::Duration::minutes(45),
        location: "Raum B2".into(),
        organizer_name: String::new(),
        organizer_email: String::new(),
        is_all_day: false,
        response_status: vexel_mail_core::EventResponseStatus::Accepted,
        body_preview: String::new(),
        meeting_url: None,
        reminder_minutes: None,
    }
}

#[test]
fn the_calendar_selects_what_comes_next_and_after_a_delete_the_neighbour() {
    use super::kept_event_selection;
    use std::collections::HashSet;
    let now = chrono::Utc::now();
    let event = |id: &str, account: &str, days: i64| vexel_mail_core::CalendarEvent {
        id: id.into(),
        account_id: account.into(),
        start_at: now + chrono::Duration::days(days),
        end_at: now + chrono::Duration::days(days) + chrono::Duration::hours(1),
        ..event_soon(now)
    };
    let all = [
        event("old", "a", -40),
        event("yesterday", "a", -1),
        event("now", "a", 0),
        event("tomorrow", "b", 1),
    ];
    let none = HashSet::new();
    let pick = |selected: Option<&str>, events: &[_], hidden: &HashSet<String>| {
        kept_event_selection(selected.map(String::from), &all, events, hidden, now).unwrap()
    };
    assert_eq!(pick(None, &all, &none), "now");
    assert_eq!(pick(Some("old"), &all, &none), "old");
    let without = |id: &str| {
        all.iter()
            .filter(|e| e.id != id)
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(pick(Some("yesterday"), &without("yesterday"), &none), "now");
    assert_eq!(pick(Some("tomorrow"), &without("tomorrow"), &none), "now");
    let hidden = HashSet::from(["b".to_string()]);
    assert_eq!(pick(Some("tomorrow"), &all, &hidden), "now");
    // Only past ones: the latest.
    assert_eq!(pick(None, &all[..2], &none), "yesterday");
    assert!(kept_event_selection(Some("x".into()), &all, &[], &none, now).is_none());
}

#[test]
fn an_event_until_midnight_can_be_saved_as_it_is() {
    use super::{event_end, local_to_utc};
    use chrono::NaiveTime;
    let day = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
    let ev = vexel_mail_core::CalendarEvent {
        start_at: local_to_utc(day.and_hms_opt(20, 0, 0).unwrap()),
        end_at: local_to_utc(day.succ_opt().unwrap().and_time(NaiveTime::MIN)),
        ..event_soon(chrono::Utc::now())
    };
    let mut modal = crate::views::NewEventModalState::new();
    modal.open_edit(&ev);
    let end_date = parse_local_date(modal.end_date.text()).unwrap();
    let time = NaiveTime::parse_from_str(modal.end_time.text(), "%H:%M").unwrap();
    assert_eq!(local_to_utc(event_end(end_date, false, time)), ev.end_at);
    // Typed without an end date.
    assert_eq!(local_to_utc(event_end(day, true, time)), ev.end_at);
    let ten = NaiveTime::from_hms_opt(22, 0, 0).unwrap();
    assert_eq!(event_end(day, true, ten), day.and_time(ten));
}

/// The dialog comes back as it was sent off, and saving again still changes the same event.
#[test]
fn an_event_the_server_refused_is_opened_with_what_was_typed() {
    use vexel_mail_core::{NewEventDraft, RecurrenceRule};
    let now = chrono::Utc::now();
    let original = event_soon(now);
    let day = NaiveDate::from_ymd_opt(2026, 12, 24).unwrap();
    let draft = NewEventDraft {
        account_id: "a".into(),
        title: "Review (neu)".into(),
        start_at: super::local_to_utc(day.and_hms_opt(9, 15, 0).unwrap()),
        end_at: super::local_to_utc(day.and_hms_opt(10, 45, 0).unwrap()),
        location: "Raum A1".into(),
        attendees: vec!["anna@example.org".into(), "ben@example.org".into()],
        body: "Unterlagen mitbringen".into(),
        body_appends: true,
        recurrence: RecurrenceRule::None,
        all_day: false,
    };
    let mut modal = crate::views::NewEventModalState::new();
    modal.open_unsaved(&original, &draft, "keine Verbindung".into());
    assert!(modal.open);
    assert_eq!(modal.editing.as_ref(), Some(&original));
    assert_eq!(modal.title.text(), "Review (neu)");
    assert_eq!(parse_local_date(modal.date.text()), Some(day));
    assert_eq!(modal.start_time.text(), "09:15");
    assert_eq!(modal.end_time.text(), "10:45");
    assert_eq!(modal.location.text(), "Raum A1");
    assert_eq!(modal.attendees.text(), "anna@example.org, ben@example.org");
    assert_eq!(modal.notes.text(), "Unterlagen mitbringen");
    assert!(modal.notes_append);
    assert_eq!(modal.error_msg.as_deref(), Some("keine Verbindung"));
}

#[test]
fn reminder_texts() {
    use vexel_mail_core::CalendarEvent;
    let now = chrono::Utc::now();
    let ev = event_soon(now);
    vexel_mail_core::i18n::set_locale("de");
    let (summary, body) = reminder_text(&ev, now);
    assert_eq!(summary, "In 15 Minuten: Review");
    assert!(body.ends_with(" · Raum B2"), "{body}");
    assert_eq!(
        ev.reminder_at(15),
        Some(ev.start_at - chrono::Duration::minutes(15))
    );
    let off = CalendarEvent {
        reminder_minutes: Some(-1),
        ..ev.clone()
    };
    assert_eq!(off.reminder_at(15), None);
    let (summary, _) = reminder_text(&ev, ev.start_at);
    assert_eq!(summary, "Jetzt: Review");
}

#[test]
fn event_dates_in_german_or_iso_form() {
    let d = NaiveDate::from_ymd_opt(2026, 12, 24).unwrap();
    assert_eq!(parse_local_date("24.12.2026"), Some(d));
    assert_eq!(parse_local_date(" 24.12.26 "), Some(d));
    assert_eq!(parse_local_date("2026-12-24"), Some(d));
    assert_eq!(parse_local_date("24.12."), None);
    assert_eq!(parse_local_date("morgen"), None);
}

#[test]
fn server_address_errors_are_recognised() {
    assert!(points_at_server_addresses(
        "backend error: connection timed out"
    ));
    assert!(points_at_server_addresses(
        "failed to lookup address information"
    ));
    assert!(!points_at_server_addresses(
        "NO [AUTHENTICATIONFAILED] Invalid credentials"
    ));
    assert!(!points_at_server_addresses("connection refused"));
}

#[test]
fn keysym_maps_ctrl_chords_despite_control_utf8() {
    assert_eq!(
        keysym_to_input_key(Keysym::v, Some("\x16")),
        InputKey::Char('v')
    );
    assert_eq!(
        keysym_to_input_key(Keysym::a, Some("\x01")),
        InputKey::Char('a')
    );
    assert_eq!(
        keysym_to_input_key(Keysym::c, Some("\x03")),
        InputKey::Char('c')
    );
    assert_eq!(
        keysym_to_input_key(Keysym::ISO_Left_Tab, None),
        InputKey::Tab
    );
}

#[test]
fn due_reminders_and_the_next_one() {
    use chrono::Duration;
    use vexel_mail_core::{CalendarEvent, EventResponseStatus};
    let now = chrono::Utc::now();
    let event = |id: &str, starts_in_min: i64, reminder: Option<i64>| CalendarEvent {
        id: id.into(),
        account_id: "a".into(),
        remote_id: String::new(),
        title: id.into(),
        start_at: now + Duration::minutes(starts_in_min),
        end_at: now + Duration::minutes(starts_in_min + 30),
        location: String::new(),
        organizer_name: String::new(),
        organizer_email: String::new(),
        is_all_day: false,
        response_status: EventResponseStatus::Accepted,
        body_preview: String::new(),
        meeting_url: None,
        reminder_minutes: reminder,
    };
    let events = [
        event("soon", 10, None),    // default 15 min: due
        event("running", -3, None), // started 3 min ago: still due
        event("missed", -20, None), // started long ago: skipped
        event("later", 120, None),  // due in 105 min
        event("tomorrow", 24 * 60, Some(30)),
        event("silent", 5, Some(-1)), // reminder switched off
    ];
    let (due, next) = due_reminders(&events, 15, now);
    let ids: Vec<&str> = due.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(ids, ["soon", "running"]);
    assert_eq!(next, Some(now + Duration::minutes(105)));

    // Nothing ahead: no timer at all.
    let (due, next) = due_reminders(&events[..3], 15, now);
    assert_eq!(due.len(), 2);
    assert_eq!(next, None);
    // Reminders off by default: only events with their own lead time count.
    let (due, next) = due_reminders(&events, -1, now);
    assert!(due.is_empty());
    assert_eq!(next, Some(now + Duration::minutes(24 * 60 - 30)));
}
