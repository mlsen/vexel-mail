mod calendar;
mod contacts;
mod modals;
mod week;

pub use calendar::{
    agenda_offset_for_day, render_calendar_view, render_new_event_modal, CalendarViewMode,
    NewEventModalState,
};
pub use contacts::{render_contacts_view, render_new_contact_modal, NewContactModalState};
pub use modals::{
    render_auto_reply_modal, render_context_menu, render_folder_modal, render_move_folder_modal,
    render_outbox_modal, render_source_modal, AutoReplyModalState, ContextMenuState,
    FolderModalState, MoveFolderModalState, SourceModalState,
};
pub use week::week_scroll_for_day;

use chrono::NaiveDate;
use vexel_mail_core::i18n::t;
use vexel_mail_core::{ContactSource, EventResponseStatus, ExternalAudience};
use vexel_protocol::Theme;
use vexel_ui::{Canvas, Color, TextEngine, TextInput, TextStyle, UiRect};

use crate::ui::{FocusTarget, UiHit};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppMode {
    Mail,
    Calendar,
    Contacts,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContactFilter {
    All,
    Graph,
    Local,
    Harvested,
}

pub struct ViewPalette<'a> {
    pub theme: &'a Theme,
    pub ui_font: Option<&'a str>,
    pub mono_font: Option<&'a str>,
    pub bg: Color,
    pub surface: Color,
    pub titlebar: Color,
    pub hover: Color,
    pub border_soft: Color,
    pub accent: Color,
    pub accent_soft: Color,
    pub accent_border: Color,
    pub accent_text: Color,
    pub text: Color,
    pub text_sec: Color,
    pub text_muted: Color,
    pub ok: Color,
    pub warn: Color,
    pub err: Color,
    pub info: Color,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_modal_row_input(
    canvas: &mut Canvas,
    text: &mut TextEngine,
    pal: &ViewPalette<'_>,
    lbl: &str,
    input: &mut TextInput,
    ft: FocusTarget,
    focus: FocusTarget,
    placeholder: &str,
    hit: UiHit,
    lx: f32,
    lbl_w: f32,
    fx: f32,
    fw: f32,
    fh: f32,
    fy: &mut f32,
    s: f32,
    hits: &mut Vec<(UiRect, UiHit)>,
) {
    text.draw_text(
        canvas,
        lbl,
        lx as i32,
        *fy as i32,
        lbl_w as i32,
        fh as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 11.4 * s,
            color: pal.text_muted,
            ..TextStyle::default()
        },
    );
    input.focused = focus == ft;
    let res = input.render(
        canvas,
        text,
        fx,
        *fy,
        fw,
        fh,
        s,
        pal.theme,
        placeholder,
        11.8 * s,
        None,
    );
    hits.push((res.box_rect, hit));
    hits.extend(crate::ui::clear_button_hit(&res, input, ft));
    *fy += fh + 7.0 * s;
}

/// Reply status of an event as shown on its agenda card.
pub(super) fn response_label(st: EventResponseStatus) -> String {
    match st {
        EventResponseStatus::None => t("mail.views.calendar.status.none"),
        EventResponseStatus::Accepted => t("mail.views.calendar.status.accepted"),
        EventResponseStatus::Tentative => t("mail.views.calendar.status.tentative"),
        EventResponseStatus::Declined => t("mail.views.calendar.status.declined"),
        EventResponseStatus::Organizer => t("mail.views.calendar.status.organizer"),
    }
}

/// Short badge naming where a contact comes from.
pub(super) fn source_badge(src: ContactSource) -> String {
    match src {
        ContactSource::Graph => t("mail.views.contacts.badge.graph"),
        ContactSource::Local => t("mail.views.contacts.badge.local"),
        ContactSource::Harvested => t("mail.views.contacts.badge.harvested"),
        ContactSource::CardDav => t("mail.views.contacts.badge.carddav"),
    }
}

/// Who outside the organisation gets the automatic reply.
pub(super) fn audience_label(audience: ExternalAudience) -> String {
    match audience {
        ExternalAudience::None => t("mail.views.auto_reply.audience_none"),
        ExternalAudience::ContactsOnly => t("mail.views.auto_reply.audience_contacts"),
        ExternalAudience::All => t("mail.views.auto_reply.audience_all"),
    }
}

pub(super) fn status_color(st: EventResponseStatus, pal: &ViewPalette<'_>) -> Color {
    match st {
        EventResponseStatus::Accepted => pal.ok,
        EventResponseStatus::Tentative => pal.warn,
        EventResponseStatus::Declined => pal.err,
        EventResponseStatus::Organizer => pal.accent,
        EventResponseStatus::None => pal.info,
    }
}

pub(super) fn days_in_month(year: i32, month: u32) -> u32 {
    let (ny, nm) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    let first_this = NaiveDate::from_ymd_opt(year, month, 1).unwrap();
    let first_next = NaiveDate::from_ymd_opt(ny, nm, 1).unwrap();
    first_next.signed_duration_since(first_this).num_days() as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Local, TimeZone, Utc};
    use vexel_mail_core::{CalendarEvent, EventResponseStatus};

    fn ev(id: &str, day: u32, hour: u32) -> CalendarEvent {
        let start = Local
            .with_ymd_and_hms(2026, 12, day, hour, 0, 0)
            .unwrap()
            .with_timezone(&Utc);
        CalendarEvent {
            id: id.into(),
            account_id: "a".into(),
            remote_id: String::new(),
            title: id.into(),
            start_at: start,
            end_at: start + chrono::Duration::hours(1),
            location: String::new(),
            organizer_name: String::new(),
            organizer_email: String::new(),
            is_all_day: false,
            response_status: EventResponseStatus::None,
            body_preview: String::new(),
            meeting_url: None,
            reminder_minutes: None,
        }
    }

    #[test]
    fn agenda_offset_lands_on_the_first_event_of_the_day() {
        let owned = [ev("a", 1, 9), ev("b", 1, 11), ev("c", 3, 9), ev("d", 5, 9)];
        let events: Vec<&CalendarEvent> = owned.iter().collect();
        let d = |day| NaiveDate::from_ymd_opt(2026, 12, day).unwrap();
        let (card, hdr) = calendar::agenda_metrics(1.0);
        assert_eq!(agenda_offset_for_day(&events, d(1), 1.0), 4.0);
        // Day 2 has nothing: the next day with events (3rd) is the target.
        let third = 8.0 + (hdr + 4.0) + 2.0 * (card + 6.0) - 4.0;
        assert_eq!(agenda_offset_for_day(&events, d(2), 1.0), third);
        assert_eq!(agenda_offset_for_day(&events, d(3), 1.0), third);
        assert!(agenda_offset_for_day(&events, d(6), 1.0) > third);
    }

    #[test]
    fn a_description_known_only_in_part_is_not_offered_for_editing() {
        let mut modal = NewEventModalState::new();
        let mut event = ev("a", 1, 9);
        event.remote_id = "E1".into();
        event.body_preview = "Agenda".into();
        modal.open_edit(&event);
        assert!(!modal.notes_append);
        assert_eq!(modal.notes.text(), "Agenda");
        event.body_preview = "x".repeat(255);
        modal.open_edit(&event);
        assert!(modal.notes_append);
        assert!(modal.notes.is_empty());
        modal.open_fresh("a".into(), Local::now().date_naive());
        assert!(!modal.notes_append);
    }

    #[test]
    fn labels_stay_german() {
        vexel_mail_core::i18n::set_locale("de");
        assert_eq!(response_label(EventResponseStatus::None), "Offen");
        assert_eq!(
            response_label(EventResponseStatus::Organizer),
            "Organisator"
        );
        assert_eq!(source_badge(ContactSource::Local), "Lokal");
        assert_eq!(
            audience_label(ExternalAudience::ContactsOnly),
            "Extern: nur Kontakte"
        );
        assert_eq!(
            vexel_mail_core::i18n::tnf(
                "mail.views.outbox.attempts",
                2,
                &[("time", "09:30"), ("error", "Timeout")]
            ),
            "2 Versuche · nächster um 09:30 · Timeout"
        );
    }
}
