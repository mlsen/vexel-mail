use chrono::NaiveDate;
use smithay_client_toolkit::seat::keyboard::Keysym;
use vexel_ui::InputKey;

use super::{
    keysym_to_input_key, parse_local_date, parse_local_datetime, points_at_server_addresses,
    reminder_text,
};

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

#[test]
fn reminder_texts() {
    use vexel_mail_core::{CalendarEvent, EventResponseStatus};
    let now = chrono::Utc::now();
    let ev = CalendarEvent {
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
        response_status: EventResponseStatus::Accepted,
        body_preview: String::new(),
        meeting_url: None,
        reminder_minutes: None,
    };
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
