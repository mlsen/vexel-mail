use chrono::{Datelike, Local, NaiveDate, Timelike};
use vexel_mail_core::{
    Account, AutoReplyStatus, CalendarEvent, Contact, ContactSource, EventResponseStatus,
    ExternalAudience, Folder, FolderRole, OutboxItem, ProtocolKind,
};
use vexel_protocol::Theme;
use vexel_ui::{
    Canvas, Color, ScrollbarMetrics, TextAlign, TextEngine, TextInput, TextStyle, UiRect,
};

use crate::ui::{draw_proto_chip, draw_section_label, draw_subtle_button, FocusTarget, UiHit};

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

pub struct MoveFolderModalState {
    pub open: bool,
    /// The mails the dialog was opened for (the open one or a multi-selection).
    pub message_ids: Vec<String>,
    pub account_id: String,
    /// The folder all of them are in: not offered as a target.
    pub from_folder_id: Option<String>,
}

impl MoveFolderModalState {
    pub fn new() -> Self {
        Self {
            open: false,
            message_ids: Vec::new(),
            account_id: String::new(),
            from_folder_id: None,
        }
    }
}

/// Out-of-office editor of a Microsoft 365 account (opened from Konten → Verwalten).
pub struct AutoReplyModalState {
    pub open: bool,
    pub account_id: String,
    /// Waiting for the current settings from the server.
    pub loading: bool,
    pub status: AutoReplyStatus,
    pub audience: ExternalAudience,
    pub start: TextInput,
    pub end: TextInput,
    pub internal: TextInput,
    pub external: TextInput,
    pub error_msg: Option<String>,
}

impl AutoReplyModalState {
    pub fn new() -> Self {
        let input = || {
            let mut t = TextInput::new();
            t.focused = false;
            t
        };
        Self {
            open: false,
            account_id: String::new(),
            loading: false,
            status: AutoReplyStatus::Disabled,
            audience: ExternalAudience::All,
            start: input(),
            end: input(),
            internal: input(),
            external: input(),
            error_msg: None,
        }
    }
}

/// "Ordner verwalten": create, rename and delete an account's own folders.
pub struct FolderModalState {
    pub open: bool,
    pub account_id: String,
    pub name: TextInput,
    /// Folder being renamed (its name is in `name`); `None` = the input creates a new folder.
    pub renaming: Option<String>,
    pub error_msg: Option<String>,
}

impl FolderModalState {
    pub fn new() -> Self {
        let mut name = TextInput::new();
        name.focused = false;
        Self {
            open: false,
            account_id: String::new(),
            name,
            renaming: None,
            error_msg: None,
        }
    }
}

pub struct NewEventModalState {
    pub open: bool,
    pub account_id: String,
    pub title: TextInput,
    pub date: TextInput,
    pub start_time: TextInput,
    pub end_time: TextInput,
    pub location: TextInput,
    pub attendees: TextInput,
    pub notes: TextInput,
    pub error_msg: Option<String>,
}

impl NewEventModalState {
    pub fn new() -> Self {
        let mut title = TextInput::new();
        title.focused = false;
        let mut date = TextInput::new();
        date.focused = false;
        let mut start_time = TextInput::new();
        start_time.focused = false;
        let mut end_time = TextInput::new();
        end_time.focused = false;
        let mut location = TextInput::new();
        location.focused = false;
        let mut attendees = TextInput::new();
        attendees.focused = false;
        let mut notes = TextInput::new();
        notes.focused = false;
        Self {
            open: false,
            account_id: String::new(),
            title,
            date,
            start_time,
            end_time,
            location,
            attendees,
            notes,
            error_msg: None,
        }
    }

    /// Opens the dialog for `day`: today starts at the next full hour, other days at 10:00.
    pub fn open_fresh(&mut self, account_id: String, day: NaiveDate) {
        let now = Local::now();
        let start_hour = if day == now.date_naive() {
            (now.hour() + 1).clamp(8, 22)
        } else {
            10
        };
        self.account_id = account_id;
        self.title.clear();
        self.date.set_text(day.format("%d.%m.%Y").to_string());
        self.start_time.set_text(format!("{start_hour:02}:00"));
        self.end_time.set_text(format!("{:02}:00", start_hour + 1));
        self.location.clear();
        self.attendees.clear();
        self.notes.clear();
        self.error_msg = None;
        self.open = true;
    }
}

pub struct NewContactModalState {
    pub open: bool,
    pub display_name: TextInput,
    pub email: TextInput,
    pub phone: TextInput,
    pub company: TextInput,
    pub job_title: TextInput,
    pub notes: TextInput,
    pub error_msg: Option<String>,
}

impl NewContactModalState {
    pub fn new() -> Self {
        let mut display_name = TextInput::new();
        display_name.focused = false;
        let mut email = TextInput::new();
        email.focused = false;
        let mut phone = TextInput::new();
        phone.focused = false;
        let mut company = TextInput::new();
        company.focused = false;
        let mut job_title = TextInput::new();
        job_title.focused = false;
        let mut notes = TextInput::new();
        notes.focused = false;
        Self {
            open: false,
            display_name,
            email,
            phone,
            company,
            job_title,
            notes,
            error_msg: None,
        }
    }

    pub fn open_fresh(&mut self) {
        self.display_name.clear();
        self.email.clear();
        self.phone.clear();
        self.company.clear();
        self.job_title.clear();
        self.notes.clear();
        self.error_msg = None;
        self.open = true;
    }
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

/// Agenda layout metrics shared by the renderer and [`agenda_offset_for_day`].
fn agenda_metrics(s: f32) -> (f32, f32) {
    ((68.0 * s).round(), (24.0 * s).round())
}

/// Scroll offset in the calendar agenda that brings the first event still running on or after
/// `day` to the top (its day header included). Past the last event this is the end of the list.
pub fn agenda_offset_for_day(events: &[CalendarEvent], day: NaiveDate, s: f32) -> f32 {
    let (card_h, day_hdr_h) = agenda_metrics(s);
    let mut y = 8.0 * s;
    let mut prev_day: Option<NaiveDate> = None;
    for ev in events {
        let d = ev.start_at.with_timezone(&Local).date_naive();
        let new_day = prev_day != Some(d);
        if ev.day_span().1 >= day {
            return (y - 4.0 * s).max(0.0);
        }
        if new_day {
            y += day_hdr_h + 4.0 * s;
            prev_day = Some(d);
        }
        y += card_h + 6.0 * s;
    }
    y
}

#[allow(clippy::too_many_arguments)]
pub fn render_calendar_view(
    canvas: &mut Canvas,
    text: &mut TextEngine,
    pal: &ViewPalette<'_>,
    events: &[CalendarEvent],
    selected_event_id: Option<&str>,
    cal_year: i32,
    cal_month: u32,
    scroll: f32,
    pointer: (f32, f32),
    body_y: f32,
    w: f32,
    body_h: f32,
    s: f32,
    hits: &mut Vec<(UiRect, UiHit)>,
) -> (UiRect, f32) {
    let (mx, my) = pointer;
    let left_w = (242.0 * s).round();
    let list_w = (350.0 * s).min((w - left_w) * 0.44).round();
    let detail_x = left_w + list_w;
    let detail_w = (w - detail_x).max(160.0);

    // 1. Left Sidebar: Mini Month Calendar + Summary
    canvas.fill_rect(0.0, body_y, left_w, body_h, pal.surface);
    canvas.fill_rect(left_w - 1.0, body_y, 1.0, body_h, pal.border_soft);

    let pad = 12.0 * s;
    let mut sy = body_y + 12.0 * s;

    // Month header with < > arrows
    let month_name = match cal_month {
        1 => "Januar",
        2 => "Februar",
        3 => "März",
        4 => "April",
        5 => "Mai",
        6 => "Juni",
        7 => "Juli",
        8 => "August",
        9 => "September",
        10 => "Oktober",
        11 => "November",
        _ => "Dezember",
    };
    let prev_r = UiRect::new(pad, sy, 22.0 * s, 22.0 * s);
    let next_r = UiRect::new(left_w - pad - 22.0 * s, sy, 22.0 * s, 22.0 * s);
    draw_subtle_button(
        canvas,
        text,
        prev_r,
        "‹",
        prev_r.contains(mx, my),
        pal.bg,
        pal.hover,
        pal.border_soft,
        pal.text_sec,
        pal.ui_font,
        13.0 * s,
        s,
    );
    draw_subtle_button(
        canvas,
        text,
        next_r,
        "›",
        next_r.contains(mx, my),
        pal.bg,
        pal.hover,
        pal.border_soft,
        pal.text_sec,
        pal.ui_font,
        13.0 * s,
        s,
    );
    text.draw_text(
        canvas,
        &format!("{month_name} {cal_year}"),
        (prev_r.x + prev_r.w + 4.0 * s) as i32,
        sy as i32,
        (next_r.x - prev_r.x - prev_r.w - 8.0 * s).max(40.0) as i32,
        (22.0 * s) as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 12.2 * s,
            bold: true,
            color: pal.text,
            align: TextAlign::Center,
            ..TextStyle::default()
        },
    );
    hits.push((prev_r, UiHit::CalendarPrevMonth));
    hits.push((next_r, UiHit::CalendarNextMonth));
    sy += 30.0 * s;

    // Weekday headers
    let cell_w = ((left_w - pad * 2.0) / 7.0).floor();
    let cell_h = (24.0 * s).round();
    for (idx, wd) in ["Mo", "Di", "Mi", "Do", "Fr", "Sa", "So"]
        .iter()
        .enumerate()
    {
        let cx = pad + (idx as f32) * cell_w;
        text.draw_text(
            canvas,
            wd,
            cx as i32,
            sy as i32,
            cell_w as i32,
            (18.0 * s) as i32,
            TextStyle {
                font_family: pal.mono_font,
                monospace: true,
                size: 10.0 * s,
                bold: true,
                color: pal.text_muted,
                align: TextAlign::Center,
            },
        );
    }
    sy += 20.0 * s;

    // Month grid days
    let today = Local::now().date_naive();
    if let Some(first_day) = NaiveDate::from_ymd_opt(cal_year, cal_month, 1) {
        let start_col = first_day.weekday().num_days_from_monday() as usize;
        let days_in_month = days_in_month(cal_year, cal_month);
        for d in 1..=days_in_month {
            let slot = start_col + (d as usize - 1);
            let row = slot / 7;
            let col = slot % 7;
            let cx = pad + (col as f32) * cell_w;
            let cy = sy + (row as f32) * cell_h;
            let this_date = NaiveDate::from_ymd_opt(cal_year, cal_month, d);
            let is_today = this_date == Some(today);
            let cell = UiRect::new(
                cx + 2.0 * s,
                cy + 1.0 * s,
                cell_w - 4.0 * s,
                cell_h - 2.0 * s,
            );
            if let Some(td) = this_date {
                hits.push((cell, UiHit::CalendarDay(td)));
                if !is_today && cell.contains(mx, my) {
                    canvas.fill_rounded_rect(cell.x, cell.y, cell.w, cell.h, 5.0 * s, pal.hover);
                }
            }
            let has_event = this_date.is_some_and(|td| events.iter().any(|e| e.covers_day(td)));

            if is_today {
                canvas.fill_rounded_rect(
                    cx + 2.0 * s,
                    cy + 1.0 * s,
                    cell_w - 4.0 * s,
                    cell_h - 2.0 * s,
                    5.0 * s,
                    pal.accent,
                );
            } else if has_event {
                canvas.fill_rounded_rect(
                    cx + 2.0 * s,
                    cy + 1.0 * s,
                    cell_w - 4.0 * s,
                    cell_h - 2.0 * s,
                    5.0 * s,
                    pal.accent_soft,
                );
            }
            text.draw_text(
                canvas,
                &d.to_string(),
                cx as i32,
                cy as i32,
                cell_w as i32,
                cell_h as i32,
                TextStyle {
                    font_family: pal.mono_font,
                    monospace: true,
                    size: 10.6 * s,
                    bold: is_today || has_event,
                    color: if is_today {
                        pal.accent_text
                    } else if has_event {
                        pal.accent
                    } else {
                        pal.text_sec
                    },
                    align: TextAlign::Center,
                },
            );
        }
        let rows = (start_col + days_in_month as usize).div_ceil(7);
        sy += (rows as f32) * cell_h + 14.0 * s;
    }

    // Overview stats
    sy = draw_section_label(
        canvas,
        text,
        "ÜBERSICHT",
        pad,
        sy,
        left_w - pad * 2.0,
        pal.text_muted,
        pal.ui_font,
        s,
    );
    let today_count = events.iter().filter(|e| e.covers_day(today)).count();
    let upcoming_count = events.iter().filter(|e| e.day_span().1 >= today).count();
    for (label, val, col) in [
        ("Heute", today_count, pal.accent),
        ("Bevorstehend", upcoming_count, pal.info),
        ("Gesamt geladen", events.len(), pal.text_sec),
    ] {
        let r = UiRect::new(pad, sy, left_w - pad * 2.0, 24.0 * s);
        text.draw_text(
            canvas,
            label,
            (r.x + 4.0 * s) as i32,
            r.y as i32,
            (r.w - 40.0 * s) as i32,
            r.h as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 11.6 * s,
                color: pal.text_sec,
                ..TextStyle::default()
            },
        );
        text.draw_text(
            canvas,
            &val.to_string(),
            (r.x + r.w - 36.0 * s) as i32,
            r.y as i32,
            (32.0 * s) as i32,
            r.h as i32,
            TextStyle {
                font_family: pal.mono_font,
                monospace: true,
                size: 11.2 * s,
                bold: true,
                color: col,
                align: TextAlign::Right,
            },
        );
        sy += 24.0 * s;
    }

    // Sync Calendar Button
    sy += 10.0 * s;
    let sync_cal_r = UiRect::new(pad, sy, left_w - pad * 2.0, 26.0 * s);
    draw_subtle_button(
        canvas,
        text,
        sync_cal_r,
        "Kalender & Kontakte syncen",
        sync_cal_r.contains(mx, my),
        pal.bg,
        pal.hover,
        pal.border_soft,
        pal.text_sec,
        pal.ui_font,
        11.2 * s,
        s,
    );
    hits.push((sync_cal_r, UiHit::SyncCalContactsBtn));

    // 2. Middle Column: Agenda List
    let list_x = left_w;
    canvas.fill_rect(list_x + list_w - 1.0, body_y, 1.0, body_h, pal.border_soft);
    let head_h = (32.0 * s).round();
    let list_viewport = UiRect::new(list_x, body_y + head_h, list_w, (body_h - head_h).max(1.0));

    let (card_h, day_hdr_h) = agenda_metrics(s);
    let mut total_h = 8.0 * s;
    let mut prev_day: Option<NaiveDate> = None;
    for ev in events {
        let d = ev.start_at.with_timezone(&Local).date_naive();
        if prev_day != Some(d) {
            total_h += day_hdr_h + 4.0 * s;
            prev_day = Some(d);
        }
        total_h += card_h + 6.0 * s;
    }
    let max_scroll = (total_h - list_viewport.h).max(0.0);
    let eff_scroll = scroll.clamp(0.0, max_scroll);

    let mut cy = list_viewport.y + 8.0 * s - eff_scroll;
    let mut prev_day: Option<NaiveDate> = None;
    if events.is_empty() {
        text.draw_text_wrapped(
            canvas,
            "Keine Termine im Zeitraum.\n\nKlicke oben auf „+ Termin“ oder verbinde Exchange 365 mit Scope Calendars.ReadWrite.",
            (list_x + 18.0 * s) as i32,
            (list_viewport.y + 32.0 * s) as i32,
            (list_w - 36.0 * s) as i32,
            (120.0 * s) as i32,
            1.4,
            TextStyle {
                font_family: pal.ui_font,
                size: 12.0 * s,
                color: pal.text_muted,
                ..TextStyle::default()
            },
        );
    }
    for ev in events {
        let d = ev.start_at.with_timezone(&Local).date_naive();
        if prev_day != Some(d) {
            if cy + day_hdr_h > list_viewport.y && cy < list_viewport.y + list_viewport.h {
                text.draw_text(
                    canvas,
                    &ev.formatted_day_header(),
                    (list_x + 12.0 * s) as i32,
                    cy as i32,
                    (list_w - 24.0 * s) as i32,
                    day_hdr_h as i32,
                    TextStyle {
                        font_family: pal.ui_font,
                        size: 11.0 * s,
                        bold: true,
                        color: if d == today {
                            pal.accent
                        } else {
                            pal.text_muted
                        },
                        ..TextStyle::default()
                    },
                );
            }
            cy += day_hdr_h + 4.0 * s;
            prev_day = Some(d);
        }

        if cy + card_h > list_viewport.y && cy < list_viewport.y + list_viewport.h {
            let rect = UiRect::new(list_x + 8.0 * s, cy, list_w - 18.0 * s, card_h);
            let selected = selected_event_id == Some(ev.id.as_str());
            let hovered = rect.contains(mx, my);
            let st_col = status_color(ev.response_status, pal);

            canvas.fill_rounded_rect(
                rect.x,
                rect.y,
                rect.w,
                rect.h,
                6.0 * s,
                if selected {
                    pal.accent_soft
                } else if hovered {
                    pal.hover
                } else {
                    pal.surface.with_alpha(155)
                },
            );
            canvas.fill_rounded_rect(
                rect.x,
                rect.y + 4.0 * s,
                3.0 * s,
                rect.h - 8.0 * s,
                1.5 * s,
                st_col,
            );
            if selected {
                canvas.stroke_rounded_rect(
                    rect.x,
                    rect.y,
                    rect.w,
                    rect.h,
                    6.0 * s,
                    1.0,
                    pal.accent_border,
                );
            }

            text.draw_text_ellipsized(
                canvas,
                &ev.title,
                (rect.x + 12.0 * s) as i32,
                (rect.y + 8.0 * s) as i32,
                (rect.w - 22.0 * s) as i32,
                (18.0 * s) as i32,
                TextStyle {
                    font_family: pal.ui_font,
                    size: 12.4 * s,
                    bold: true,
                    color: pal.text,
                    ..TextStyle::default()
                },
            );
            text.draw_text_ellipsized(
                canvas,
                &ev.formatted_time_range(),
                (rect.x + 12.0 * s) as i32,
                (rect.y + 28.0 * s) as i32,
                (rect.w - 92.0 * s) as i32,
                (16.0 * s) as i32,
                TextStyle {
                    font_family: pal.mono_font,
                    monospace: true,
                    size: 10.6 * s,
                    color: pal.accent,
                    ..TextStyle::default()
                },
            );
            text.draw_text(
                canvas,
                ev.response_status.label_de(),
                (rect.x + rect.w - 82.0 * s) as i32,
                (rect.y + 28.0 * s) as i32,
                (72.0 * s) as i32,
                (16.0 * s) as i32,
                TextStyle {
                    font_family: pal.mono_font,
                    monospace: true,
                    size: 9.8 * s,
                    bold: true,
                    color: st_col,
                    align: TextAlign::Right,
                },
            );
            let sub = if ev.location.is_empty() {
                &ev.organizer_name
            } else {
                &ev.location
            };
            text.draw_text_ellipsized(
                canvas,
                sub,
                (rect.x + 12.0 * s) as i32,
                (rect.y + 46.0 * s) as i32,
                (rect.w - 22.0 * s) as i32,
                (16.0 * s) as i32,
                TextStyle {
                    font_family: pal.ui_font,
                    size: 11.0 * s,
                    color: pal.text_muted,
                    ..TextStyle::default()
                },
            );
            hits.push((rect, UiHit::SelectEvent(ev.id.clone())));
        }
        cy += card_h + 6.0 * s;
    }

    if let Some(sb) = ScrollbarMetrics::compute(
        list_x + list_w - 7.0 * s,
        list_viewport.y + 4.0 * s,
        4.5 * s,
        list_viewport.h - 8.0 * s,
        total_h as usize,
        list_viewport.h as usize,
        eff_scroll as usize,
        24.0 * s,
    ) {
        sb.render(canvas, false, false, pal.theme);
    }

    // Agenda top header bar (drawn after list to clip overflow)
    canvas.fill_rect(list_x, body_y, list_w - 1.0, head_h, pal.bg);
    canvas.fill_rect(
        list_x,
        body_y + head_h - 1.0,
        list_w - 1.0,
        1.0,
        pal.border_soft,
    );
    text.draw_text(
        canvas,
        &format!("Agenda ({} Termine)", events.len()),
        (list_x + 12.0 * s) as i32,
        body_y as i32,
        (list_w - 24.0 * s) as i32,
        head_h as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 11.8 * s,
            bold: true,
            color: pal.text_sec,
            ..TextStyle::default()
        },
    );

    // 3. Right Column: Event Detail Pane
    let dpad = 22.0 * s;
    if let Some(ev) = selected_event_id
        .and_then(|id| events.iter().find(|e| e.id == id))
        .or_else(|| events.first())
    {
        let mut dy = body_y + 20.0 * s;
        // Advance by the wrapped title height: a two-line title overlapped the date line.
        let title_h = text.draw_text_wrapped(
            canvas,
            &ev.title,
            (detail_x + dpad) as i32,
            dy as i32,
            (detail_w - dpad * 2.0) as i32,
            (60.0 * s) as i32,
            1.3,
            TextStyle {
                font_family: pal.ui_font,
                size: 17.0 * s,
                bold: true,
                color: pal.text,
                ..TextStyle::default()
            },
        ) as f32;
        dy += title_h.max(22.0 * s) + 12.0 * s;

        let when_line = format!(
            "{}  ·  {}",
            ev.formatted_day_header(),
            ev.formatted_time_range()
        );
        text.draw_text(
            canvas,
            &when_line,
            (detail_x + dpad) as i32,
            dy as i32,
            (detail_w - dpad * 2.0) as i32,
            (20.0 * s) as i32,
            TextStyle {
                font_family: pal.mono_font,
                monospace: true,
                size: 12.0 * s,
                bold: true,
                color: pal.accent,
                ..TextStyle::default()
            },
        );
        dy += 24.0 * s;

        if !ev.location.is_empty() {
            text.draw_text_ellipsized(
                canvas,
                &format!("Ort: {}", ev.location),
                (detail_x + dpad) as i32,
                dy as i32,
                (detail_w - dpad * 2.0) as i32,
                (18.0 * s) as i32,
                TextStyle {
                    font_family: pal.ui_font,
                    size: 12.2 * s,
                    color: pal.text_sec,
                    ..TextStyle::default()
                },
            );
            dy += 20.0 * s;
        }
        if !ev.organizer_name.is_empty() {
            let org = if ev.organizer_email.is_empty() {
                format!("Organisator: {}", ev.organizer_name)
            } else {
                format!(
                    "Organisator: {} <{}>",
                    ev.organizer_name, ev.organizer_email
                )
            };
            text.draw_text_ellipsized(
                canvas,
                &org,
                (detail_x + dpad) as i32,
                dy as i32,
                (detail_w - dpad * 2.0) as i32,
                (18.0 * s) as i32,
                TextStyle {
                    font_family: pal.ui_font,
                    size: 12.0 * s,
                    color: pal.text_muted,
                    ..TextStyle::default()
                },
            );
            dy += 24.0 * s;
        }

        // RSVP Buttons + Online Meeting Join Button
        let mut bx = detail_x + dpad;
        let bh = 26.0 * s;
        for (lbl, st, col) in [
            ("✓ Zusagen", EventResponseStatus::Accepted, pal.ok),
            ("? Vorbehalt", EventResponseStatus::Tentative, pal.warn),
            ("✕ Ablehnen", EventResponseStatus::Declined, pal.err),
        ] {
            let bw = 88.0 * s;
            let r = UiRect::new(bx, dy, bw, bh);
            let active = ev.response_status == st;
            draw_subtle_button(
                canvas,
                text,
                r,
                lbl,
                r.contains(mx, my) || active,
                if active {
                    col.with_alpha(36)
                } else {
                    pal.surface
                },
                col.with_alpha(48),
                if active { col } else { pal.border_soft },
                if active { col } else { pal.text_sec },
                pal.ui_font,
                11.4 * s,
                s,
            );
            hits.push((r, UiHit::RespondEvent(ev.id.clone(), st)));
            bx += bw + 8.0 * s;
        }

        if let Some(ref url) = ev.meeting_url {
            let jw = 132.0 * s;
            // Not enough room next to the RSVP buttons: put "Beitreten" on its own row instead
            // of letting it run past the panel edge.
            let jr = if bx + 6.0 * s + jw > detail_x + detail_w - dpad {
                dy += bh + 8.0 * s;
                UiRect::new(detail_x + dpad, dy, jw, bh)
            } else {
                UiRect::new(bx + 6.0 * s, dy, jw, bh)
            };
            canvas.fill_rounded_rect(jr.x, jr.y, jr.w, jr.h, 5.0 * s, pal.accent);
            text.draw_text(
                canvas,
                "Beitreten ↗",
                jr.x as i32,
                jr.y as i32,
                jr.w as i32,
                jr.h as i32,
                TextStyle {
                    font_family: pal.ui_font,
                    size: 11.8 * s,
                    bold: true,
                    color: pal.accent_text,
                    align: TextAlign::Center,
                    ..TextStyle::default()
                },
            );
            hits.push((jr, UiHit::OpenUrl(url.clone())));
        }
        dy += bh + 18.0 * s;

        canvas.fill_rect(
            detail_x + dpad,
            dy,
            detail_w - dpad * 2.0,
            1.0,
            pal.border_soft,
        );
        dy += 14.0 * s;

        if !ev.body_preview.trim().is_empty() {
            text.draw_text_wrapped(
                canvas,
                &ev.body_preview,
                (detail_x + dpad) as i32,
                dy as i32,
                (detail_w - dpad * 2.0) as i32,
                (body_y + body_h - dy - 20.0 * s).max(40.0) as i32,
                1.48,
                TextStyle {
                    font_family: pal.ui_font,
                    size: 12.6 * s,
                    color: pal.text,
                    ..TextStyle::default()
                },
            );
        }
    } else {
        text.draw_text(
            canvas,
            "Kein Termin ausgewählt",
            detail_x as i32,
            (body_y + body_h * 0.45) as i32,
            detail_w as i32,
            (26.0 * s) as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 13.0 * s,
                color: pal.text_muted,
                align: TextAlign::Center,
                ..TextStyle::default()
            },
        );
    }

    (list_viewport, max_scroll)
}

#[allow(clippy::too_many_arguments)]
pub fn render_contacts_view(
    canvas: &mut Canvas,
    text: &mut TextEngine,
    pal: &ViewPalette<'_>,
    all_contacts: &[Contact],
    filter: ContactFilter,
    selected_contact_id: Option<&str>,
    armed_delete: Option<&UiHit>,
    scroll: f32,
    pointer: (f32, f32),
    body_y: f32,
    w: f32,
    body_h: f32,
    s: f32,
    hits: &mut Vec<(UiRect, UiHit)>,
) -> (UiRect, f32) {
    let (mx, my) = pointer;
    let left_w = (220.0 * s).round();
    let list_w = (350.0 * s).min((w - left_w) * 0.44).round();
    let detail_x = left_w + list_w;
    let detail_w = (w - detail_x).max(160.0);

    // 1. Left Filter Sidebar
    canvas.fill_rect(0.0, body_y, left_w, body_h, pal.surface);
    canvas.fill_rect(left_w - 1.0, body_y, 1.0, body_h, pal.border_soft);

    let pad = 10.0 * s;
    let sw = left_w - pad * 2.0;
    let row_h = (28.0 * s).round();
    let mut sy = body_y + 12.0 * s;
    sy = draw_section_label(
        canvas,
        text,
        "ADRESSBUCH",
        pad,
        sy,
        sw,
        pal.text_muted,
        pal.ui_font,
        s,
    );

    let c_graph = all_contacts
        .iter()
        .filter(|c| matches!(c.source, ContactSource::Graph | ContactSource::CardDav))
        .count();
    let c_local = all_contacts
        .iter()
        .filter(|c| c.source == ContactSource::Local)
        .count();
    let c_harv = all_contacts
        .iter()
        .filter(|c| c.source == ContactSource::Harvested)
        .count();

    for (lbl, flt, cnt) in [
        ("Alle Kontakte", ContactFilter::All, all_contacts.len()),
        ("Server", ContactFilter::Graph, c_graph),
        ("Lokal gespeichert", ContactFilter::Local, c_local),
        ("Aus E-Mails erkannt", ContactFilter::Harvested, c_harv),
    ] {
        let rect = UiRect::new(pad, sy, sw, row_h);
        let active = filter == flt;
        if active {
            canvas.fill_rounded_rect(rect.x, rect.y, rect.w, rect.h, 6.0 * s, pal.accent_soft);
        } else if rect.contains(mx, my) {
            canvas.fill_rounded_rect(rect.x, rect.y, rect.w, rect.h, 6.0 * s, pal.hover);
        }
        text.draw_text_ellipsized(
            canvas,
            lbl,
            (rect.x + 10.0 * s) as i32,
            rect.y as i32,
            (rect.w - 46.0 * s) as i32,
            rect.h as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 12.0 * s,
                bold: active,
                color: if active { pal.accent } else { pal.text_sec },
                ..TextStyle::default()
            },
        );
        text.draw_text(
            canvas,
            &cnt.to_string(),
            (rect.x + rect.w - 36.0 * s) as i32,
            rect.y as i32,
            (28.0 * s) as i32,
            rect.h as i32,
            TextStyle {
                font_family: pal.mono_font,
                monospace: true,
                size: 10.4 * s,
                color: if active { pal.accent } else { pal.text_muted },
                align: TextAlign::Right,
                ..TextStyle::default()
            },
        );
        hits.push((rect, UiHit::SetContactFilter(flt)));
        sy += row_h + 2.0 * s;
    }

    // Filtered list
    let filtered: Vec<&Contact> = all_contacts
        .iter()
        .filter(|c| match filter {
            ContactFilter::All => true,
            ContactFilter::Graph => {
                matches!(c.source, ContactSource::Graph | ContactSource::CardDav)
            }
            ContactFilter::Local => c.source == ContactSource::Local,
            ContactFilter::Harvested => c.source == ContactSource::Harvested,
        })
        .collect();

    // 2. Middle Column: Contacts List
    let list_x = left_w;
    canvas.fill_rect(list_x + list_w - 1.0, body_y, 1.0, body_h, pal.border_soft);
    let head_h = (32.0 * s).round();
    let list_viewport = UiRect::new(list_x, body_y + head_h, list_w, (body_h - head_h).max(1.0));
    let card_h = (56.0 * s).round();
    let stride = card_h + 4.0 * s;
    let total_h = (filtered.len() as f32) * stride + 12.0 * s;
    let max_scroll = (total_h - list_viewport.h).max(0.0);
    let eff_scroll = scroll.clamp(0.0, max_scroll);

    for (idx, ct) in filtered.iter().enumerate() {
        let cy = list_viewport.y + 6.0 * s + (idx as f32) * stride - eff_scroll;
        if cy + card_h <= list_viewport.y {
            continue;
        }
        if cy >= list_viewport.y + list_viewport.h {
            break;
        }
        let rect = UiRect::new(list_x + 8.0 * s, cy, list_w - 18.0 * s, card_h);
        let selected = selected_contact_id == Some(ct.id.as_str());
        let hovered = rect.contains(mx, my);
        canvas.fill_rounded_rect(
            rect.x,
            rect.y,
            rect.w,
            rect.h,
            6.0 * s,
            if selected {
                pal.accent_soft
            } else if hovered {
                pal.hover
            } else {
                pal.surface.with_alpha(140)
            },
        );
        if selected {
            canvas.stroke_rounded_rect(
                rect.x,
                rect.y,
                rect.w,
                rect.h,
                6.0 * s,
                1.0,
                pal.accent_border,
            );
        }

        let av_sz = 32.0 * s;
        let av_col = match ct.source {
            ContactSource::Graph | ContactSource::CardDav => pal.accent,
            ContactSource::Local => pal.ok,
            ContactSource::Harvested => pal.info,
        };
        canvas.fill_rounded_rect(
            rect.x + 10.0 * s,
            rect.y + (rect.h - av_sz) * 0.5,
            av_sz,
            av_sz,
            8.0 * s,
            av_col.with_alpha(40),
        );
        text.draw_text(
            canvas,
            &ct.initials(),
            (rect.x + 10.0 * s) as i32,
            (rect.y + (rect.h - av_sz) * 0.5) as i32,
            av_sz as i32,
            av_sz as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 11.4 * s,
                bold: true,
                color: av_col,
                align: TextAlign::Center,
                ..TextStyle::default()
            },
        );

        let tx = rect.x + 18.0 * s + av_sz;
        text.draw_text_ellipsized(
            canvas,
            &ct.display_name,
            tx as i32,
            (rect.y + 9.0 * s) as i32,
            (rect.w - (tx - rect.x) - 52.0 * s) as i32,
            (18.0 * s) as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 12.2 * s,
                bold: true,
                color: pal.text,
                ..TextStyle::default()
            },
        );
        text.draw_text_ellipsized(
            canvas,
            &ct.email,
            tx as i32,
            (rect.y + 29.0 * s) as i32,
            (rect.w - (tx - rect.x) - 12.0 * s) as i32,
            (16.0 * s) as i32,
            TextStyle {
                font_family: pal.mono_font,
                monospace: true,
                size: 10.5 * s,
                color: pal.text_muted,
                ..TextStyle::default()
            },
        );
        text.draw_text(
            canvas,
            ct.source.badge_label(),
            (rect.x + rect.w - 48.0 * s) as i32,
            (rect.y + 9.0 * s) as i32,
            (40.0 * s) as i32,
            (16.0 * s) as i32,
            TextStyle {
                font_family: pal.mono_font,
                monospace: true,
                size: 9.4 * s,
                bold: true,
                color: av_col,
                align: TextAlign::Right,
            },
        );
        hits.push((rect, UiHit::SelectContact(ct.id.clone())));
    }

    if let Some(sb) = ScrollbarMetrics::compute(
        list_x + list_w - 7.0 * s,
        list_viewport.y + 4.0 * s,
        4.5 * s,
        list_viewport.h - 8.0 * s,
        total_h as usize,
        list_viewport.h as usize,
        eff_scroll as usize,
        24.0 * s,
    ) {
        sb.render(canvas, false, false, pal.theme);
    }

    canvas.fill_rect(list_x, body_y, list_w - 1.0, head_h, pal.bg);
    canvas.fill_rect(
        list_x,
        body_y + head_h - 1.0,
        list_w - 1.0,
        1.0,
        pal.border_soft,
    );
    text.draw_text(
        canvas,
        &format!("Kontakte ({})", filtered.len()),
        (list_x + 12.0 * s) as i32,
        body_y as i32,
        (list_w - 24.0 * s) as i32,
        head_h as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 11.8 * s,
            bold: true,
            color: pal.text_sec,
            ..TextStyle::default()
        },
    );

    // 3. Right Column: Contact Detail Card
    let dpad = 24.0 * s;
    if let Some(ct) = selected_contact_id
        .and_then(|id| filtered.iter().copied().find(|c| c.id == id))
        .or_else(|| filtered.first().copied())
    {
        let mut dy = body_y + 24.0 * s;
        let av_sz = 52.0 * s;
        canvas.fill_rounded_rect(detail_x + dpad, dy, av_sz, av_sz, 12.0 * s, pal.accent_soft);
        text.draw_text(
            canvas,
            &ct.initials(),
            (detail_x + dpad) as i32,
            dy as i32,
            av_sz as i32,
            av_sz as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 18.0 * s,
                bold: true,
                color: pal.accent,
                align: TextAlign::Center,
                ..TextStyle::default()
            },
        );
        let nx = detail_x + dpad + av_sz + 14.0 * s;
        text.draw_text_ellipsized(
            canvas,
            &ct.display_name,
            nx as i32,
            (dy + 4.0 * s) as i32,
            (detail_w - dpad * 2.0 - av_sz - 16.0 * s) as i32,
            (24.0 * s) as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 17.0 * s,
                bold: true,
                color: pal.text,
                ..TextStyle::default()
            },
        );
        let sub = match (ct.job_title.is_empty(), ct.company.is_empty()) {
            (false, false) => format!("{} · {}", ct.job_title, ct.company),
            (false, true) => ct.job_title.clone(),
            (true, false) => ct.company.clone(),
            (true, true) => format!("Quelle: {}", ct.source.badge_label()),
        };
        text.draw_text_ellipsized(
            canvas,
            &sub,
            nx as i32,
            (dy + 30.0 * s) as i32,
            (detail_w - dpad * 2.0 - av_sz - 16.0 * s) as i32,
            (18.0 * s) as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 12.0 * s,
                color: pal.text_sec,
                ..TextStyle::default()
            },
        );
        dy += av_sz + 18.0 * s;

        // Action buttons: Write Email + Delete
        let write_r = UiRect::new(detail_x + dpad, dy, 138.0 * s, 28.0 * s);
        canvas.fill_rounded_rect(
            write_r.x,
            write_r.y,
            write_r.w,
            write_r.h,
            5.0 * s,
            pal.accent,
        );
        text.draw_text(
            canvas,
            "E-Mail schreiben",
            write_r.x as i32,
            write_r.y as i32,
            write_r.w as i32,
            write_r.h as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 12.0 * s,
                bold: true,
                color: pal.accent_text,
                align: TextAlign::Center,
                ..TextStyle::default()
            },
        );
        hits.push((write_r, UiHit::ComposeToContact(ct.email.clone())));

        let del_r = if write_r.x + write_r.w + 8.0 * s + 84.0 * s > detail_x + detail_w - dpad {
            // No room beside "E-Mail schreiben": next row instead of past the panel edge.
            dy += 28.0 * s + 8.0 * s;
            UiRect::new(detail_x + dpad, dy, 84.0 * s, 28.0 * s)
        } else {
            UiRect::new(write_r.x + write_r.w + 8.0 * s, dy, 84.0 * s, 28.0 * s)
        };
        let del_hit = UiHit::DeleteContact(ct.id.clone());
        let armed = armed_delete == Some(&del_hit);
        draw_subtle_button(
            canvas,
            text,
            del_r,
            if armed { "Wirklich?" } else { "Entfernen" },
            armed || del_r.contains(mx, my),
            pal.surface,
            pal.err.with_alpha(36),
            pal.border_soft,
            if armed || del_r.contains(mx, my) {
                pal.err
            } else {
                pal.text_sec
            },
            pal.ui_font,
            11.4 * s,
            s,
        );
        hits.push((del_r, del_hit));
        dy += 42.0 * s;

        canvas.fill_rect(
            detail_x + dpad,
            dy,
            detail_w - dpad * 2.0,
            1.0,
            pal.border_soft,
        );
        dy += 14.0 * s;

        for (lbl, val, mono) in [
            ("E-Mail", ct.email.as_str(), true),
            ("Telefon", ct.phone.as_str(), true),
            ("Firma", ct.company.as_str(), false),
            ("Position", ct.job_title.as_str(), false),
            ("Notizen", ct.notes.as_str(), false),
        ] {
            if val.is_empty() {
                continue;
            }
            text.draw_text(
                canvas,
                lbl,
                (detail_x + dpad) as i32,
                dy as i32,
                (90.0 * s) as i32,
                (20.0 * s) as i32,
                TextStyle {
                    font_family: pal.ui_font,
                    size: 11.6 * s,
                    color: pal.text_muted,
                    ..TextStyle::default()
                },
            );
            // Narrow panel: label above the value instead of a value column a few characters
            // wide. Rows advance by the wrapped height (multi-line values overlapped before).
            let stacked = detail_w - dpad * 2.0 - 94.0 * s < 160.0 * s;
            let (vx, vy, vw) = if stacked {
                (detail_x + dpad, dy + 20.0 * s, detail_w - dpad * 2.0)
            } else {
                (
                    detail_x + dpad + 94.0 * s,
                    dy,
                    detail_w - dpad * 2.0 - 94.0 * s,
                )
            };
            let drawn_h = text.draw_text_wrapped(
                canvas,
                val,
                vx as i32,
                vy as i32,
                vw.max(60.0 * s) as i32,
                (96.0 * s) as i32,
                1.4,
                TextStyle {
                    font_family: if mono { pal.mono_font } else { pal.ui_font },
                    monospace: mono,
                    size: 12.2 * s,
                    color: pal.text,
                    ..TextStyle::default()
                },
            ) as f32;
            dy = vy + drawn_h.max(18.0 * s) + 8.0 * s;
        }
    } else {
        text.draw_text(
            canvas,
            "Keine Kontakte gefunden",
            detail_x as i32,
            (body_y + body_h * 0.45) as i32,
            detail_w as i32,
            (26.0 * s) as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 13.0 * s,
                color: pal.text_muted,
                align: TextAlign::Center,
                ..TextStyle::default()
            },
        );
    }

    (list_viewport, max_scroll)
}

#[allow(clippy::too_many_arguments)]
pub fn render_move_folder_modal(
    canvas: &mut Canvas,
    text: &mut TextEngine,
    pal: &ViewPalette<'_>,
    modal: &MoveFolderModalState,
    folders: &[Folder],
    pointer: (f32, f32),
    w: f32,
    h: f32,
    s: f32,
    hits: &mut Vec<(UiRect, UiHit)>,
) {
    let (mx, my) = pointer;
    let acc_folders: Vec<&Folder> = folders
        .iter()
        .filter(|f| {
            f.account_id == modal.account_id && modal.from_folder_id.as_ref() != Some(&f.id)
        })
        .collect();
    let row_h = 28.0 * s;
    let row_step = row_h + 4.0 * s;
    // All folders must be reachable (the old `take(12)` silently hid the rest): when they don't
    // fit below each other, lay them out in columns.
    let rows_fit = (((h - 48.0 * s - 56.0 * s) / row_step).floor() as usize).max(1);
    let col_w = 300.0 * s;
    let max_cols = (((w - 32.0 * s) / col_w).floor() as usize).max(1);
    let cols = acc_folders.len().div_ceil(rows_fit).clamp(1, max_cols);
    let rows = acc_folders.len().div_ceil(cols).max(1);
    let mw = (col_w * cols as f32 + 40.0 * s).min(w - 32.0 * s);
    let col_inner_w = (mw - 24.0 * s - (cols as f32 - 1.0) * 8.0 * s) / cols as f32;
    let mh = (56.0 * s + rows as f32 * row_step).min(h - 32.0 * s);
    let mx0 = ((w - mw) * 0.5).max(16.0 * s);
    let my0 = ((h - mh) * 0.5).max(16.0 * s);

    canvas.fill_rect(0.0, 0.0, w, h, Color::rgba(10, 12, 20, 130));
    canvas.fill_rounded_rect(mx0, my0, mw, mh, 8.0 * s, pal.titlebar);
    canvas.stroke_rounded_rect(mx0, my0, mw, mh, 8.0 * s, 1.0, pal.accent_border);

    let head_h = 34.0 * s;
    canvas.fill_rounded_rect_corners(
        mx0 + 1.0,
        my0 + 1.0,
        mw - 2.0,
        head_h,
        7.0 * s,
        7.0 * s,
        0.0,
        0.0,
        pal.surface,
    );
    let title = match modal.message_ids.len() {
        0 | 1 => "In Ordner verschieben".to_string(),
        n => format!("{n} Nachrichten verschieben"),
    };
    text.draw_text(
        canvas,
        &title,
        (mx0 + 12.0 * s) as i32,
        my0 as i32,
        (mw - 48.0 * s) as i32,
        head_h as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 12.4 * s,
            bold: true,
            color: pal.text,
            ..TextStyle::default()
        },
    );
    let close_r = UiRect::new(mx0 + mw - 28.0 * s, my0 + 5.0 * s, 22.0 * s, 22.0 * s);
    text.draw_text(
        canvas,
        "✕",
        close_r.x as i32,
        close_r.y as i32,
        close_r.w as i32,
        close_r.h as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 12.0 * s,
            color: pal.text_sec,
            align: TextAlign::Center,
            ..TextStyle::default()
        },
    );
    hits.push((close_r, UiHit::MoveModalClose));

    let top = my0 + head_h + 10.0 * s;
    for (i, f) in acc_folders.into_iter().enumerate() {
        let (col, row) = (i / rows, i % rows);
        let r = UiRect::new(
            mx0 + 12.0 * s + col as f32 * (col_inner_w + 8.0 * s),
            top + row as f32 * row_step,
            col_inner_w,
            row_h,
        );
        if r.y + r.h > my0 + mh {
            break;
        }
        if r.contains(mx, my) {
            canvas.fill_rounded_rect(r.x, r.y, r.w, r.h, 5.0 * s, pal.accent_soft);
        } else {
            canvas.fill_rounded_rect(r.x, r.y, r.w, r.h, 5.0 * s, pal.bg);
        }
        text.draw_text_ellipsized(
            canvas,
            &f.name,
            (r.x + 10.0 * s) as i32,
            r.y as i32,
            (r.w - 20.0 * s) as i32,
            r.h as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 12.0 * s,
                color: if r.contains(mx, my) {
                    pal.accent
                } else {
                    pal.text
                },
                ..TextStyle::default()
            },
        );
        hits.push((r, UiHit::MoveToFolder(f.id.clone())));
    }
}

#[allow(clippy::too_many_arguments)]
pub fn render_new_event_modal(
    canvas: &mut Canvas,
    text: &mut TextEngine,
    pal: &ViewPalette<'_>,
    modal: &mut NewEventModalState,
    accounts: &[Account],
    focus: FocusTarget,
    pointer: (f32, f32),
    w: f32,
    h: f32,
    s: f32,
    hits: &mut Vec<(UiRect, UiHit)>,
) {
    let (mx, my) = pointer;
    let mw = (480.0 * s).min(w - 32.0 * s);
    let mh = (368.0 * s).min(h - 32.0 * s);
    let mx0 = ((w - mw) * 0.5).max(16.0 * s);
    let my0 = ((h - mh) * 0.5).max(16.0 * s);

    canvas.fill_rect(0.0, 0.0, w, h, Color::rgba(10, 12, 20, 130));
    canvas.fill_rounded_rect(mx0, my0, mw, mh, 8.0 * s, pal.titlebar);
    canvas.stroke_rounded_rect(mx0, my0, mw, mh, 8.0 * s, 1.0, pal.accent_border);

    let head_h = 34.0 * s;
    canvas.fill_rounded_rect_corners(
        mx0 + 1.0,
        my0 + 1.0,
        mw - 2.0,
        head_h,
        7.0 * s,
        7.0 * s,
        0.0,
        0.0,
        pal.surface,
    );
    text.draw_text(
        canvas,
        "Neuer Termin",
        (mx0 + 14.0 * s) as i32,
        my0 as i32,
        (mw - 50.0 * s) as i32,
        head_h as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 12.5 * s,
            bold: true,
            color: pal.text,
            ..TextStyle::default()
        },
    );
    let close_r = UiRect::new(mx0 + mw - 28.0 * s, my0 + 5.0 * s, 22.0 * s, 22.0 * s);
    text.draw_text(
        canvas,
        "✕",
        close_r.x as i32,
        close_r.y as i32,
        close_r.w as i32,
        close_r.h as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 12.0 * s,
            color: pal.text_sec,
            align: TextAlign::Center,
            ..TextStyle::default()
        },
    );
    hits.push((close_r, UiHit::NewEventClose));

    let mut fy = my0 + head_h + 10.0 * s;
    let lbl_w = 82.0 * s;
    let fx = mx0 + 14.0 * s + lbl_w;
    let fw = mw - 28.0 * s - lbl_w;
    let fh = 26.0 * s;

    // Account switcher row
    let acc_label = accounts
        .iter()
        .find(|a| a.id == modal.account_id)
        .map(|a| format!("{} ({})", a.email, a.protocol.badge_label()))
        .unwrap_or_else(|| "Lokaler Kalender".into());
    text.draw_text(
        canvas,
        "Kalender",
        (mx0 + 14.0 * s) as i32,
        fy as i32,
        lbl_w as i32,
        fh as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 11.4 * s,
            color: pal.text_muted,
            ..TextStyle::default()
        },
    );
    let acc_r = UiRect::new(fx, fy, fw, fh);
    draw_subtle_button(
        canvas,
        text,
        acc_r,
        &acc_label,
        acc_r.contains(mx, my),
        pal.bg,
        pal.hover,
        pal.border_soft,
        pal.text,
        pal.mono_font,
        11.0 * s,
        s,
    );
    hits.push((acc_r, UiHit::NewEventCycleAccount));
    fy += fh + 8.0 * s;

    draw_modal_row_input(
        canvas,
        text,
        pal,
        "Titel",
        &mut modal.title,
        FocusTarget::EventTitle,
        focus,
        "z. B. Kunden-Sync",
        UiHit::EventFieldTitle,
        mx0 + 14.0 * s,
        lbl_w,
        fx,
        fw,
        fh,
        &mut fy,
        s,
        hits,
    );
    draw_modal_row_input(
        canvas,
        text,
        pal,
        "Datum",
        &mut modal.date,
        FocusTarget::EventDate,
        focus,
        "JJJJ-MM-TT",
        UiHit::EventFieldDate,
        mx0 + 14.0 * s,
        lbl_w,
        fx,
        fw,
        fh,
        &mut fy,
        s,
        hits,
    );

    // Start & End time side-by-side
    text.draw_text(
        canvas,
        "Uhrzeit",
        (mx0 + 14.0 * s) as i32,
        fy as i32,
        lbl_w as i32,
        fh as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 11.4 * s,
            color: pal.text_muted,
            ..TextStyle::default()
        },
    );
    let half_w = (fw - 18.0 * s) * 0.5;
    modal.start_time.focused = focus == FocusTarget::EventStart;
    let r1 = modal.start_time.render(
        canvas,
        text,
        fx,
        fy,
        half_w,
        fh,
        s,
        pal.theme,
        "10:00",
        11.8 * s,
        None,
    );
    hits.push((r1.box_rect, UiHit::EventFieldStart));
    text.draw_text(
        canvas,
        "–",
        (fx + half_w) as i32,
        fy as i32,
        (18.0 * s) as i32,
        fh as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 12.0 * s,
            color: pal.text_muted,
            align: TextAlign::Center,
            ..TextStyle::default()
        },
    );
    modal.end_time.focused = focus == FocusTarget::EventEnd;
    let r2 = modal.end_time.render(
        canvas,
        text,
        fx + half_w + 18.0 * s,
        fy,
        half_w,
        fh,
        s,
        pal.theme,
        "11:00",
        11.8 * s,
        None,
    );
    hits.push((r2.box_rect, UiHit::EventFieldEnd));
    fy += fh + 7.0 * s;

    draw_modal_row_input(
        canvas,
        text,
        pal,
        "Ort",
        &mut modal.location,
        FocusTarget::EventLocation,
        focus,
        "Raum oder Online-Link",
        UiHit::EventFieldLocation,
        mx0 + 14.0 * s,
        lbl_w,
        fx,
        fw,
        fh,
        &mut fy,
        s,
        hits,
    );
    draw_modal_row_input(
        canvas,
        text,
        pal,
        "Teilnehmer",
        &mut modal.attendees,
        FocusTarget::EventAttendees,
        focus,
        "optional: a@b.de, c@d.de",
        UiHit::EventFieldAttendees,
        mx0 + 14.0 * s,
        lbl_w,
        fx,
        fw,
        fh,
        &mut fy,
        s,
        hits,
    );
    draw_modal_row_input(
        canvas,
        text,
        pal,
        "Notizen",
        &mut modal.notes,
        FocusTarget::EventNotes,
        focus,
        "Agenda / Beschreibung...",
        UiHit::EventFieldNotes,
        mx0 + 14.0 * s,
        lbl_w,
        fx,
        fw,
        fh,
        &mut fy,
        s,
        hits,
    );

    if let Some(ref err) = modal.error_msg {
        text.draw_text_ellipsized(
            canvas,
            err,
            (mx0 + 14.0 * s) as i32,
            fy as i32,
            (mw - 28.0 * s) as i32,
            (18.0 * s) as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 11.0 * s,
                color: pal.err,
                ..TextStyle::default()
            },
        );
    }

    let foot_h = 42.0 * s;
    let foot_y = my0 + mh - foot_h;
    canvas.fill_rounded_rect_corners(
        mx0 + 1.0,
        foot_y,
        mw - 2.0,
        foot_h - 1.0,
        0.0,
        0.0,
        7.0 * s,
        7.0 * s,
        pal.surface,
    );
    let by = foot_y + (foot_h - 26.0 * s) * 0.5;
    let save_r = UiRect::new(mx0 + mw - 14.0 * s - 96.0 * s, by, 96.0 * s, 26.0 * s);
    let cancel_r = UiRect::new(save_r.x - 8.0 * s - 82.0 * s, by, 82.0 * s, 26.0 * s);
    draw_subtle_button(
        canvas,
        text,
        cancel_r,
        "Abbrechen",
        cancel_r.contains(mx, my),
        pal.bg,
        pal.hover,
        pal.border_soft,
        pal.text_sec,
        pal.ui_font,
        11.6 * s,
        s,
    );
    canvas.fill_rounded_rect(save_r.x, save_r.y, save_r.w, save_r.h, 5.0 * s, pal.accent);
    text.draw_text(
        canvas,
        "Speichern",
        save_r.x as i32,
        save_r.y as i32,
        save_r.w as i32,
        save_r.h as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 11.8 * s,
            bold: true,
            color: pal.accent_text,
            align: TextAlign::Center,
            ..TextStyle::default()
        },
    );
    hits.push((cancel_r, UiHit::NewEventClose));
    hits.push((save_r, UiHit::NewEventSave));
}

#[allow(clippy::too_many_arguments)]
pub fn render_new_contact_modal(
    canvas: &mut Canvas,
    text: &mut TextEngine,
    pal: &ViewPalette<'_>,
    modal: &mut NewContactModalState,
    focus: FocusTarget,
    pointer: (f32, f32),
    w: f32,
    h: f32,
    s: f32,
    hits: &mut Vec<(UiRect, UiHit)>,
) {
    let (mx, my) = pointer;
    let mw = (460.0 * s).min(w - 32.0 * s);
    let mh = (336.0 * s).min(h - 32.0 * s);
    let mx0 = ((w - mw) * 0.5).max(16.0 * s);
    let my0 = ((h - mh) * 0.5).max(16.0 * s);

    canvas.fill_rect(0.0, 0.0, w, h, Color::rgba(10, 12, 20, 130));
    canvas.fill_rounded_rect(mx0, my0, mw, mh, 8.0 * s, pal.titlebar);
    canvas.stroke_rounded_rect(mx0, my0, mw, mh, 8.0 * s, 1.0, pal.accent_border);

    let head_h = 34.0 * s;
    canvas.fill_rounded_rect_corners(
        mx0 + 1.0,
        my0 + 1.0,
        mw - 2.0,
        head_h,
        7.0 * s,
        7.0 * s,
        0.0,
        0.0,
        pal.surface,
    );
    text.draw_text(
        canvas,
        "Neuer Kontakt",
        (mx0 + 14.0 * s) as i32,
        my0 as i32,
        (mw - 50.0 * s) as i32,
        head_h as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 12.5 * s,
            bold: true,
            color: pal.text,
            ..TextStyle::default()
        },
    );
    let close_r = UiRect::new(mx0 + mw - 28.0 * s, my0 + 5.0 * s, 22.0 * s, 22.0 * s);
    text.draw_text(
        canvas,
        "✕",
        close_r.x as i32,
        close_r.y as i32,
        close_r.w as i32,
        close_r.h as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 12.0 * s,
            color: pal.text_sec,
            align: TextAlign::Center,
            ..TextStyle::default()
        },
    );
    hits.push((close_r, UiHit::NewContactClose));

    let mut fy = my0 + head_h + 12.0 * s;
    let lbl_w = 78.0 * s;
    let fx = mx0 + 14.0 * s + lbl_w;
    let fw = mw - 28.0 * s - lbl_w;
    let fh = 26.0 * s;

    let mut row_input = |lbl: &str,
                         input: &mut TextInput,
                         ft: FocusTarget,
                         placeholder: &str,
                         hit: UiHit,
                         fy: &mut f32| {
        text.draw_text(
            canvas,
            lbl,
            (mx0 + 14.0 * s) as i32,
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
        *fy += fh + 7.0 * s;
    };

    row_input(
        "Name",
        &mut modal.display_name,
        FocusTarget::ContactName,
        "Vor- und Nachname",
        UiHit::ContactFieldName,
        &mut fy,
    );
    row_input(
        "E-Mail",
        &mut modal.email,
        FocusTarget::ContactEmail,
        "name@firma.de",
        UiHit::ContactFieldEmail,
        &mut fy,
    );
    row_input(
        "Telefon",
        &mut modal.phone,
        FocusTarget::ContactPhone,
        "+49 ...",
        UiHit::ContactFieldPhone,
        &mut fy,
    );
    row_input(
        "Firma",
        &mut modal.company,
        FocusTarget::ContactCompany,
        "Unternehmen",
        UiHit::ContactFieldCompany,
        &mut fy,
    );
    row_input(
        "Position",
        &mut modal.job_title,
        FocusTarget::ContactJobTitle,
        "Rolle / Abteilung",
        UiHit::ContactFieldJobTitle,
        &mut fy,
    );
    row_input(
        "Notizen",
        &mut modal.notes,
        FocusTarget::ContactNotes,
        "Optionale Notiz",
        UiHit::ContactFieldNotes,
        &mut fy,
    );

    if let Some(ref err) = modal.error_msg {
        text.draw_text_ellipsized(
            canvas,
            err,
            (mx0 + 14.0 * s) as i32,
            fy as i32,
            (mw - 28.0 * s) as i32,
            (18.0 * s) as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 11.0 * s,
                color: pal.err,
                ..TextStyle::default()
            },
        );
    }

    let foot_h = 42.0 * s;
    let foot_y = my0 + mh - foot_h;
    canvas.fill_rounded_rect_corners(
        mx0 + 1.0,
        foot_y,
        mw - 2.0,
        foot_h - 1.0,
        0.0,
        0.0,
        7.0 * s,
        7.0 * s,
        pal.surface,
    );
    let by = foot_y + (foot_h - 26.0 * s) * 0.5;
    let save_r = UiRect::new(mx0 + mw - 14.0 * s - 96.0 * s, by, 96.0 * s, 26.0 * s);
    let cancel_r = UiRect::new(save_r.x - 8.0 * s - 82.0 * s, by, 82.0 * s, 26.0 * s);
    draw_subtle_button(
        canvas,
        text,
        cancel_r,
        "Abbrechen",
        cancel_r.contains(mx, my),
        pal.bg,
        pal.hover,
        pal.border_soft,
        pal.text_sec,
        pal.ui_font,
        11.6 * s,
        s,
    );
    canvas.fill_rounded_rect(save_r.x, save_r.y, save_r.w, save_r.h, 5.0 * s, pal.accent);
    text.draw_text(
        canvas,
        "Speichern",
        save_r.x as i32,
        save_r.y as i32,
        save_r.w as i32,
        save_r.h as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 11.8 * s,
            bold: true,
            color: pal.accent_text,
            align: TextAlign::Center,
            ..TextStyle::default()
        },
    );
    hits.push((cancel_r, UiHit::NewContactClose));
    hits.push((save_r, UiHit::NewContactSave));
}

#[allow(clippy::too_many_arguments)]
pub fn render_account_manage_tab(
    canvas: &mut Canvas,
    text: &mut TextEngine,
    pal: &ViewPalette<'_>,
    accounts: &[Account],
    selected_id: Option<&str>,
    armed_delete: Option<&UiHit>,
    name_input: &mut TextInput,
    sig_input: &mut TextInput,
    sig_html_input: &mut TextInput,
    reply_to_input: &mut TextInput,
    crypto_input: &mut TextInput,
    caldav_input: &mut TextInput,
    carddav_input: &mut TextInput,
    focus: FocusTarget,
    pointer: (f32, f32),
    mx0: f32,
    mw: f32,
    mut fy: f32,
    s: f32,
    hits: &mut Vec<(UiRect, UiHit)>,
) -> f32 {
    let (mx, my) = pointer;
    if accounts.is_empty() {
        text.draw_text(
            canvas,
            "Noch keine echten Konten konfiguriert.",
            (mx0 + 14.0 * s) as i32,
            fy as i32,
            (mw - 28.0 * s) as i32,
            (22.0 * s) as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 12.0 * s,
                color: pal.text_muted,
                ..TextStyle::default()
            },
        );
        return fy + 28.0 * s;
    }

    for acc in accounts.iter().take(crate::ui::MAX_MANAGED_ACCOUNTS_SHOWN) {
        let r = UiRect::new(mx0 + 14.0 * s, fy, mw - 28.0 * s, 30.0 * s);
        let active = selected_id == Some(acc.id.as_str());
        canvas.fill_rounded_rect(
            r.x,
            r.y,
            r.w,
            r.h,
            5.0 * s,
            if active {
                pal.accent_soft
            } else if r.contains(mx, my) {
                pal.hover
            } else {
                pal.bg
            },
        );
        if active {
            canvas.stroke_rounded_rect(r.x, r.y, r.w, r.h, 5.0 * s, 1.0, pal.accent_border);
        }
        draw_proto_chip(
            canvas,
            text,
            r.x + 8.0 * s,
            r.y + 7.5 * s,
            34.0 * s,
            15.0 * s,
            acc.protocol,
            pal.info,
            pal.accent,
            pal.warn,
            pal.mono_font,
            s,
        );
        let del_w = 72.0 * s;
        text.draw_text_ellipsized(
            canvas,
            &format!("{}  <{}>", acc.name, acc.email),
            (r.x + 48.0 * s) as i32,
            r.y as i32,
            (r.w - 58.0 * s - del_w) as i32,
            r.h as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 11.6 * s,
                bold: active,
                color: pal.text,
                ..TextStyle::default()
            },
        );
        let del_r = UiRect::new(r.x + r.w - del_w - 4.0 * s, r.y + 4.0 * s, del_w, 22.0 * s);
        let del_hit = UiHit::AccountRemove(acc.id.clone());
        let armed = armed_delete == Some(&del_hit);
        draw_subtle_button(
            canvas,
            text,
            del_r,
            if armed { "Wirklich?" } else { "Entfernen" },
            armed || del_r.contains(mx, my),
            pal.surface,
            pal.err.with_alpha(38),
            pal.border_soft,
            if armed || del_r.contains(mx, my) {
                pal.err
            } else {
                pal.text_sec
            },
            pal.ui_font,
            10.2 * s,
            s,
        );
        hits.push((r, UiHit::AccountManageSelect(acc.id.clone())));
        hits.push((del_r, del_hit));
        fy += 34.0 * s;
    }

    fy += 6.0 * s;
    let lbl_w = 88.0 * s;
    let fx = mx0 + 14.0 * s + lbl_w;
    let fw = mw - 28.0 * s - lbl_w;
    let fh = 26.0 * s;

    text.draw_text(
        canvas,
        "Anzeigename",
        (mx0 + 14.0 * s) as i32,
        fy as i32,
        lbl_w as i32,
        fh as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 11.4 * s,
            color: pal.text_muted,
            ..TextStyle::default()
        },
    );
    name_input.focused = focus == FocusTarget::AccountManageName;
    let nr = name_input.render(
        canvas,
        text,
        fx,
        fy,
        fw,
        fh,
        s,
        pal.theme,
        "Anzeigename...",
        11.8 * s,
        None,
    );
    hits.push((nr.box_rect, UiHit::AccountManageFieldName));
    fy += fh + 7.0 * s;

    text.draw_text(
        canvas,
        "Signatur",
        (mx0 + 14.0 * s) as i32,
        fy as i32,
        lbl_w as i32,
        fh as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 11.4 * s,
            color: pal.text_muted,
            ..TextStyle::default()
        },
    );
    sig_input.focused = focus == FocusTarget::AccountManageSignature;
    let sr = sig_input.render(
        canvas,
        text,
        fx,
        fy,
        fw,
        fh,
        s,
        pal.theme,
        "z. B. Viele Grüße, Marius (\\n für Umbruch)",
        11.6 * s,
        None,
    );
    hits.push((sr.box_rect, UiHit::AccountManageFieldSignature));
    fy += fh + 7.0 * s;
    draw_modal_row_input(
        canvas,
        text,
        pal,
        "HTML-Signatur",
        sig_html_input,
        FocusTarget::AccountManageSigHtml,
        focus,
        "optional: ~/Signaturen/firma.html (ersetzt die Text-Signatur)",
        UiHit::AccountManageFieldSigHtml,
        mx0 + 14.0 * s,
        lbl_w,
        fx,
        fw,
        fh,
        &mut fy,
        s,
        hits,
    );
    draw_modal_row_input(
        canvas,
        text,
        pal,
        "Antwort an",
        reply_to_input,
        FocusTarget::AccountManageReplyTo,
        focus,
        "optional: Reply-To, z. B. team@firma.de",
        UiHit::AccountManageFieldReplyTo,
        mx0 + 14.0 * s,
        lbl_w,
        fx,
        fw,
        fh,
        &mut fy,
        s,
        hits,
    );
    draw_modal_row_input(
        canvas,
        text,
        pal,
        "PGP/S-MIME",
        crypto_input,
        FocusTarget::AccountManageCrypto,
        focus,
        "optional: pgp oder smime, z. B. pgp:0x1234ABCD (Schlüssel aus GnuPG)",
        UiHit::AccountManageFieldCrypto,
        mx0 + 14.0 * s,
        lbl_w,
        fx,
        fw,
        fh,
        &mut fy,
        s,
        hits,
    );
    if accounts
        .iter()
        .any(|a| Some(a.id.as_str()) == selected_id && a.protocol == ProtocolKind::Imap)
    {
        for (label, input, ft, hit, placeholder) in [
            (
                "CalDAV",
                caldav_input,
                FocusTarget::AccountManageCalDav,
                UiHit::AccountManageFieldCalDav,
                "optional: https://cloud…/remote.php/dav/",
            ),
            (
                "CardDAV",
                carddav_input,
                FocusTarget::AccountManageCardDav,
                UiHit::AccountManageFieldCardDav,
                "optional: Adressbuch oder DAV-Adresse",
            ),
        ] {
            draw_modal_row_input(
                canvas,
                text,
                pal,
                label,
                input,
                ft,
                focus,
                placeholder,
                hit,
                mx0 + 14.0 * s,
                lbl_w,
                fx,
                fw,
                fh,
                &mut fy,
                s,
                hits,
            );
        }
    }
    if accounts
        .iter()
        .any(|a| Some(a.id.as_str()) == selected_id && a.protocol == ProtocolKind::Exchange365)
    {
        let r = UiRect::new(fx, fy, 170.0 * s, 26.0 * s);
        draw_subtle_button(
            canvas,
            text,
            r,
            "Abwesenheitsnotiz…",
            r.contains(mx, my),
            pal.bg,
            pal.hover,
            pal.border_soft,
            pal.accent,
            pal.ui_font,
            11.4 * s,
            s,
        );
        hits.push((r, UiHit::AutoReplyOpen));
        fy += 26.0 * s + 7.0 * s;
    }
    fy - 1.0 * s
}

#[allow(clippy::too_many_arguments)]
pub fn render_folder_modal(
    canvas: &mut Canvas,
    text: &mut TextEngine,
    pal: &ViewPalette<'_>,
    modal: &mut FolderModalState,
    accounts: &[Account],
    folders: &[Folder],
    armed_delete: Option<&UiHit>,
    focus: FocusTarget,
    pointer: (f32, f32),
    w: f32,
    h: f32,
    s: f32,
    hits: &mut Vec<(UiRect, UiHit)>,
) {
    let (mx, my) = pointer;
    let own: Vec<&Folder> = folders
        .iter()
        .filter(|f| f.account_id == modal.account_id && f.role == FolderRole::Custom)
        .collect();
    let account_name = accounts
        .iter()
        .find(|a| a.id == modal.account_id)
        .map(|a| a.name.as_str())
        .unwrap_or("–");
    let row_h = 30.0 * s;
    let head_h = 34.0 * s;
    let mw = (460.0 * s).min(w - 32.0 * s);
    let list_max = ((h - 220.0 * s) / row_h).floor().max(1.0) as usize;
    let shown = own.len().min(list_max);
    let mh = head_h + 44.0 * s + (shown.max(1) as f32) * row_h + 92.0 * s;
    let mx0 = ((w - mw) * 0.5).max(16.0 * s);
    let my0 = ((h - mh) * 0.5).max(16.0 * s);

    canvas.fill_rect(0.0, 0.0, w, h, Color::rgba(10, 12, 20, 130));
    canvas.fill_rounded_rect(mx0, my0, mw, mh, 8.0 * s, pal.titlebar);
    canvas.stroke_rounded_rect(mx0, my0, mw, mh, 8.0 * s, 1.0, pal.accent_border);
    canvas.fill_rounded_rect_corners(
        mx0 + 1.0,
        my0 + 1.0,
        mw - 2.0,
        head_h,
        7.0 * s,
        7.0 * s,
        0.0,
        0.0,
        pal.surface,
    );
    text.draw_text(
        canvas,
        "Ordner verwalten",
        (mx0 + 12.0 * s) as i32,
        my0 as i32,
        (mw - 48.0 * s) as i32,
        head_h as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 12.4 * s,
            bold: true,
            color: pal.text,
            ..TextStyle::default()
        },
    );
    let close_r = UiRect::new(mx0 + mw - 28.0 * s, my0 + 5.0 * s, 22.0 * s, 22.0 * s);
    text.draw_text(
        canvas,
        "✕",
        close_r.x as i32,
        close_r.y as i32,
        close_r.w as i32,
        close_r.h as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 12.0 * s,
            color: pal.text_sec,
            align: TextAlign::Center,
            ..TextStyle::default()
        },
    );
    hits.push((close_r, UiHit::FolderModalClose));

    // Account (click cycles through the mail accounts).
    let mut y = my0 + head_h + 10.0 * s;
    let acc_r = UiRect::new(mx0 + 12.0 * s, y, mw - 24.0 * s, 26.0 * s);
    draw_subtle_button(
        canvas,
        text,
        acc_r,
        &format!("Konto: {account_name}  ▸"),
        acc_r.contains(mx, my),
        pal.bg,
        pal.hover,
        pal.border_soft,
        pal.text,
        pal.ui_font,
        11.6 * s,
        s,
    );
    hits.push((acc_r, UiHit::FolderModalCycleAccount));
    y += 34.0 * s;

    if own.is_empty() {
        text.draw_text(
            canvas,
            "Noch keine eigenen Ordner.",
            (mx0 + 14.0 * s) as i32,
            y as i32,
            (mw - 28.0 * s) as i32,
            row_h as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 11.6 * s,
                color: pal.text_muted,
                ..TextStyle::default()
            },
        );
    }
    for f in own.iter().take(shown) {
        let r = UiRect::new(mx0 + 12.0 * s, y, mw - 24.0 * s, row_h - 4.0 * s);
        let renaming = modal.renaming.as_deref() == Some(f.id.as_str());
        canvas.fill_rounded_rect(
            r.x,
            r.y,
            r.w,
            r.h,
            5.0 * s,
            if renaming { pal.accent_soft } else { pal.bg },
        );
        let del_w = 74.0 * s;
        let ren_w = 96.0 * s;
        let del_r = UiRect::new(
            r.x + r.w - del_w - 3.0 * s,
            r.y + 3.0 * s,
            del_w,
            r.h - 6.0 * s,
        );
        let ren_r = UiRect::new(del_r.x - ren_w - 6.0 * s, del_r.y, ren_w, del_r.h);
        text.draw_text_ellipsized(
            canvas,
            &f.name,
            (r.x + 10.0 * s) as i32,
            r.y as i32,
            (ren_r.x - r.x - 16.0 * s) as i32,
            r.h as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 12.0 * s,
                color: pal.text,
                ..TextStyle::default()
            },
        );
        draw_subtle_button(
            canvas,
            text,
            ren_r,
            "Umbenennen",
            ren_r.contains(mx, my),
            pal.surface,
            pal.hover,
            pal.border_soft,
            pal.text_sec,
            pal.ui_font,
            11.0 * s,
            s,
        );
        hits.push((ren_r, UiHit::FolderRenameStart(f.id.clone())));
        let del_hit = UiHit::FolderDelete(f.id.clone());
        let armed = armed_delete == Some(&del_hit);
        draw_subtle_button(
            canvas,
            text,
            del_r,
            if armed { "Wirklich?" } else { "Löschen" },
            del_r.contains(mx, my) || armed,
            pal.surface,
            pal.err.with_alpha(36),
            pal.border_soft,
            pal.err,
            pal.ui_font,
            11.0 * s,
            s,
        );
        hits.push((del_r, del_hit));
        y += row_h;
    }
    if own.len() > shown {
        text.draw_text(
            canvas,
            &format!("… und {} weitere", own.len() - shown),
            (mx0 + 14.0 * s) as i32,
            y as i32,
            (mw - 28.0 * s) as i32,
            (18.0 * s) as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 10.8 * s,
                color: pal.text_muted,
                ..TextStyle::default()
            },
        );
    }

    // Name input + create/rename button at the bottom.
    let fy = my0 + mh - 82.0 * s;
    let btn_w = 104.0 * s;
    let fh = 28.0 * s;
    let fw = mw - 36.0 * s - btn_w;
    modal.name.focused = focus == FocusTarget::FolderName;
    let res = modal.name.render(
        canvas,
        text,
        mx0 + 12.0 * s,
        fy,
        fw,
        fh,
        s,
        pal.theme,
        if modal.renaming.is_some() {
            "Neuer Name…"
        } else {
            "Neuer Ordner…"
        },
        12.0 * s,
        None,
    );
    hits.push((res.box_rect, UiHit::FolderFieldName));
    let ok_r = UiRect::new(mx0 + mw - 12.0 * s - btn_w, fy, btn_w, fh);
    canvas.fill_rounded_rect(ok_r.x, ok_r.y, ok_r.w, ok_r.h, 5.0 * s, pal.accent);
    text.draw_text(
        canvas,
        if modal.renaming.is_some() {
            "Umbenennen"
        } else {
            "Anlegen"
        },
        ok_r.x as i32,
        ok_r.y as i32,
        ok_r.w as i32,
        ok_r.h as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 12.0 * s,
            bold: true,
            color: pal.accent_text,
            align: TextAlign::Center,
            ..TextStyle::default()
        },
    );
    hits.push((ok_r, UiHit::FolderSubmit));
    let note = match &modal.error_msg {
        Some(err) => (err.as_str(), pal.err),
        None => (
            "Löschen entfernt den Ordner samt Inhalt auch auf dem Server.",
            pal.text_muted,
        ),
    };
    text.draw_text_ellipsized(
        canvas,
        note.0,
        (mx0 + 14.0 * s) as i32,
        (fy + fh + 8.0 * s) as i32,
        (mw - 28.0 * s) as i32,
        (18.0 * s) as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 10.8 * s,
            color: note.1,
            ..TextStyle::default()
        },
    );
}

#[allow(clippy::too_many_arguments)]
pub fn render_auto_reply_modal(
    canvas: &mut Canvas,
    text: &mut TextEngine,
    pal: &ViewPalette<'_>,
    modal: &mut AutoReplyModalState,
    account_name: &str,
    focus: FocusTarget,
    pointer: (f32, f32),
    w: f32,
    h: f32,
    s: f32,
    hits: &mut Vec<(UiRect, UiHit)>,
) {
    let (mx, my) = pointer;
    let head_h = 34.0 * s;
    let fh = 28.0 * s;
    let row = fh + 7.0 * s;
    let scheduled = modal.status == AutoReplyStatus::Scheduled;
    let mw = (560.0 * s).min(w - 32.0 * s);
    let mh = head_h
        + 54.0 * s
        + if scheduled { 2.0 * row } else { 0.0 }
        + 2.0 * row
        + 34.0 * s
        + 58.0 * s;
    let mx0 = ((w - mw) * 0.5).max(16.0 * s);
    let my0 = ((h - mh) * 0.5).max(16.0 * s);

    canvas.fill_rect(0.0, 0.0, w, h, Color::rgba(10, 12, 20, 130));
    canvas.fill_rounded_rect(mx0, my0, mw, mh, 8.0 * s, pal.titlebar);
    canvas.stroke_rounded_rect(mx0, my0, mw, mh, 8.0 * s, 1.0, pal.accent_border);
    canvas.fill_rounded_rect_corners(
        mx0 + 1.0,
        my0 + 1.0,
        mw - 2.0,
        head_h,
        7.0 * s,
        7.0 * s,
        0.0,
        0.0,
        pal.surface,
    );
    text.draw_text_ellipsized(
        canvas,
        &format!("Abwesenheitsnotiz · {account_name}"),
        (mx0 + 12.0 * s) as i32,
        my0 as i32,
        (mw - 48.0 * s) as i32,
        head_h as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 12.4 * s,
            bold: true,
            color: pal.text,
            ..TextStyle::default()
        },
    );
    let close_r = UiRect::new(mx0 + mw - 28.0 * s, my0 + 5.0 * s, 22.0 * s, 22.0 * s);
    text.draw_text(
        canvas,
        "✕",
        close_r.x as i32,
        close_r.y as i32,
        close_r.w as i32,
        close_r.h as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 12.0 * s,
            color: pal.text_sec,
            align: TextAlign::Center,
            ..TextStyle::default()
        },
    );
    hits.push((close_r, UiHit::AutoReplyClose));

    let mut fy = my0 + head_h + 12.0 * s;
    if modal.loading {
        text.draw_text(
            canvas,
            "Lade Einstellungen vom Server…",
            (mx0 + 14.0 * s) as i32,
            fy as i32,
            (mw - 28.0 * s) as i32,
            fh as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 12.0 * s,
                color: pal.text_muted,
                ..TextStyle::default()
            },
        );
        return;
    }

    // Aus / An / Zeitraum
    let seg_w = 110.0 * s;
    for (i, (label, st)) in [
        ("Aus", AutoReplyStatus::Disabled),
        ("An", AutoReplyStatus::AlwaysEnabled),
        ("Zeitraum", AutoReplyStatus::Scheduled),
    ]
    .into_iter()
    .enumerate()
    {
        let r = UiRect::new(mx0 + 14.0 * s + i as f32 * (seg_w + 6.0 * s), fy, seg_w, fh);
        let active = modal.status == st;
        canvas.fill_rounded_rect(
            r.x,
            r.y,
            r.w,
            r.h,
            5.0 * s,
            if active {
                pal.accent
            } else if r.contains(mx, my) {
                pal.hover
            } else {
                pal.bg
            },
        );
        text.draw_text(
            canvas,
            label,
            r.x as i32,
            r.y as i32,
            r.w as i32,
            r.h as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 12.0 * s,
                bold: active,
                color: if active { pal.accent_text } else { pal.text },
                align: TextAlign::Center,
                ..TextStyle::default()
            },
        );
        hits.push((r, UiHit::AutoReplySetStatus(st)));
    }
    fy += fh + 14.0 * s;

    let lbl_w = 70.0 * s;
    let lx = mx0 + 14.0 * s;
    let fx = lx + lbl_w;
    let fw = mw - 28.0 * s - lbl_w;
    let rows: Vec<(&str, FocusTarget, &str)> = if scheduled {
        vec![
            ("Von", FocusTarget::AutoReplyStart, "TT.MM.JJJJ HH:MM"),
            ("Bis", FocusTarget::AutoReplyEnd, "TT.MM.JJJJ HH:MM"),
        ]
    } else {
        Vec::new()
    };
    for (label, ft, placeholder) in rows.into_iter().chain([
        (
            "Intern",
            FocusTarget::AutoReplyInternal,
            "Antwort an Kollegen (\\n für Umbruch)",
        ),
        (
            "Extern",
            FocusTarget::AutoReplyExternal,
            "Antwort an Externe (leer = wie intern)",
        ),
    ]) {
        let input = match ft {
            FocusTarget::AutoReplyStart => &mut modal.start,
            FocusTarget::AutoReplyEnd => &mut modal.end,
            FocusTarget::AutoReplyInternal => &mut modal.internal,
            _ => &mut modal.external,
        };
        draw_modal_row_input(
            canvas,
            text,
            pal,
            label,
            input,
            ft,
            focus,
            placeholder,
            UiHit::AutoReplyField(ft),
            lx,
            lbl_w,
            fx,
            fw,
            fh,
            &mut fy,
            s,
            hits,
        );
    }
    let aud_r = UiRect::new(fx, fy, 190.0 * s, 26.0 * s);
    draw_subtle_button(
        canvas,
        text,
        aud_r,
        modal.audience.label(),
        aud_r.contains(mx, my),
        pal.bg,
        pal.hover,
        pal.border_soft,
        pal.text,
        pal.ui_font,
        11.4 * s,
        s,
    );
    hits.push((aud_r, UiHit::AutoReplyCycleAudience));

    let save_w = 120.0 * s;
    let save_r = UiRect::new(
        mx0 + mw - 14.0 * s - save_w,
        my0 + mh - 42.0 * s,
        save_w,
        fh,
    );
    canvas.fill_rounded_rect(save_r.x, save_r.y, save_r.w, save_r.h, 5.0 * s, pal.accent);
    text.draw_text(
        canvas,
        "Speichern",
        save_r.x as i32,
        save_r.y as i32,
        save_r.w as i32,
        save_r.h as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 12.0 * s,
            bold: true,
            color: pal.accent_text,
            align: TextAlign::Center,
            ..TextStyle::default()
        },
    );
    hits.push((save_r, UiHit::AutoReplySave));
    if let Some(err) = &modal.error_msg {
        text.draw_text_ellipsized(
            canvas,
            err,
            (mx0 + 14.0 * s) as i32,
            save_r.y as i32,
            (save_r.x - mx0 - 24.0 * s) as i32,
            save_r.h as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 11.0 * s,
                color: pal.err,
                ..TextStyle::default()
            },
        );
    }
}

#[allow(clippy::too_many_arguments)]
pub fn render_outbox_modal(
    canvas: &mut Canvas,
    text: &mut TextEngine,
    pal: &ViewPalette<'_>,
    items: &[OutboxItem],
    armed_delete: Option<&UiHit>,
    pointer: (f32, f32),
    w: f32,
    h: f32,
    s: f32,
    hits: &mut Vec<(UiRect, UiHit)>,
) {
    let (mx, my) = pointer;
    let row_h = 48.0 * s;
    let head_h = 34.0 * s;
    let mw = (560.0 * s).min(w - 32.0 * s);
    let list_max = ((h - 160.0 * s) / row_h).floor().max(1.0) as usize;
    let shown = items.len().min(list_max);
    let mh = head_h + 16.0 * s + (shown.max(1) as f32) * row_h + 56.0 * s;
    let mx0 = ((w - mw) * 0.5).max(16.0 * s);
    let my0 = ((h - mh) * 0.5).max(16.0 * s);

    canvas.fill_rect(0.0, 0.0, w, h, Color::rgba(10, 12, 20, 130));
    canvas.fill_rounded_rect(mx0, my0, mw, mh, 8.0 * s, pal.titlebar);
    canvas.stroke_rounded_rect(mx0, my0, mw, mh, 8.0 * s, 1.0, pal.accent_border);
    canvas.fill_rounded_rect_corners(
        mx0 + 1.0,
        my0 + 1.0,
        mw - 2.0,
        head_h,
        7.0 * s,
        7.0 * s,
        0.0,
        0.0,
        pal.surface,
    );
    text.draw_text(
        canvas,
        &format!("Postausgang ({})", items.len()),
        (mx0 + 12.0 * s) as i32,
        my0 as i32,
        (mw - 48.0 * s) as i32,
        head_h as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 12.4 * s,
            bold: true,
            color: pal.text,
            ..TextStyle::default()
        },
    );
    let close_r = UiRect::new(mx0 + mw - 28.0 * s, my0 + 5.0 * s, 22.0 * s, 22.0 * s);
    text.draw_text(
        canvas,
        "✕",
        close_r.x as i32,
        close_r.y as i32,
        close_r.w as i32,
        close_r.h as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 12.0 * s,
            color: pal.text_sec,
            align: TextAlign::Center,
            ..TextStyle::default()
        },
    );
    hits.push((close_r, UiHit::OutboxClose));

    let mut y = my0 + head_h + 8.0 * s;
    if items.is_empty() {
        text.draw_text(
            canvas,
            "Der Postausgang ist leer.",
            (mx0 + 14.0 * s) as i32,
            y as i32,
            (mw - 28.0 * s) as i32,
            row_h as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 11.8 * s,
                color: pal.text_muted,
                ..TextStyle::default()
            },
        );
    }
    for item in items.iter().take(shown) {
        let r = UiRect::new(mx0 + 12.0 * s, y, mw - 24.0 * s, row_h - 6.0 * s);
        canvas.fill_rounded_rect(r.x, r.y, r.w, r.h, 5.0 * s, pal.bg);
        let btn_w = 82.0 * s;
        let del_r = UiRect::new(
            r.x + r.w - btn_w - 6.0 * s,
            r.y + (r.h - 24.0 * s) * 0.5,
            btn_w,
            24.0 * s,
        );
        let edit_r = UiRect::new(del_r.x - btn_w - 6.0 * s, del_r.y, btn_w, del_r.h);
        let text_w = edit_r.x - r.x - 18.0 * s;
        let subject = if item.draft.subject.trim().is_empty() {
            "(Kein Betreff)"
        } else {
            item.draft.subject.trim()
        };
        text.draw_text_ellipsized(
            canvas,
            &format!("{subject}  ·  an {}", item.draft.to.join(", ")),
            (r.x + 10.0 * s) as i32,
            (r.y + 4.0 * s) as i32,
            text_w as i32,
            (18.0 * s) as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 12.0 * s,
                color: pal.text,
                ..TextStyle::default()
            },
        );
        let next = item.next_attempt_at.with_timezone(&Local);
        let detail = format!(
            "{} Versuch{} · nächster um {} · {}",
            item.attempts,
            if item.attempts == 1 { "" } else { "e" },
            next.format("%H:%M"),
            item.last_error
        );
        text.draw_text_ellipsized(
            canvas,
            &detail,
            (r.x + 10.0 * s) as i32,
            (r.y + 22.0 * s) as i32,
            text_w as i32,
            (16.0 * s) as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 10.6 * s,
                color: pal.text_muted,
                ..TextStyle::default()
            },
        );
        draw_subtle_button(
            canvas,
            text,
            edit_r,
            "Bearbeiten",
            edit_r.contains(mx, my),
            pal.surface,
            pal.hover,
            pal.border_soft,
            pal.text_sec,
            pal.ui_font,
            11.0 * s,
            s,
        );
        hits.push((edit_r, UiHit::OutboxEdit(item.id.clone())));
        let del_hit = UiHit::OutboxDelete(item.id.clone());
        let armed = armed_delete == Some(&del_hit);
        draw_subtle_button(
            canvas,
            text,
            del_r,
            if armed { "Wirklich?" } else { "Löschen" },
            del_r.contains(mx, my) || armed,
            pal.surface,
            pal.err.with_alpha(36),
            pal.border_soft,
            pal.err,
            pal.ui_font,
            11.0 * s,
            s,
        );
        hits.push((del_r, del_hit));
        y += row_h;
    }

    let send_w = 140.0 * s;
    let send_r = UiRect::new(
        mx0 + mw - 12.0 * s - send_w,
        my0 + mh - 40.0 * s,
        send_w,
        28.0 * s,
    );
    if !items.is_empty() {
        canvas.fill_rounded_rect(send_r.x, send_r.y, send_r.w, send_r.h, 5.0 * s, pal.accent);
        text.draw_text(
            canvas,
            "Jetzt senden",
            send_r.x as i32,
            send_r.y as i32,
            send_r.w as i32,
            send_r.h as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 12.0 * s,
                bold: true,
                color: pal.accent_text,
                align: TextAlign::Center,
                ..TextStyle::default()
            },
        );
        hits.push((send_r, UiHit::OutboxSendNow));
    }
    text.draw_text_ellipsized(
        canvas,
        "Wird automatisch gesendet, sobald die Verbindung wieder steht.",
        (mx0 + 14.0 * s) as i32,
        send_r.y as i32,
        (send_r.x - mx0 - 24.0 * s) as i32,
        send_r.h as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 10.8 * s,
            color: pal.text_muted,
            ..TextStyle::default()
        },
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_modal_row_input(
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
    *fy += fh + 7.0 * s;
}

fn status_color(st: EventResponseStatus, pal: &ViewPalette<'_>) -> Color {
    match st {
        EventResponseStatus::Accepted => pal.ok,
        EventResponseStatus::Tentative => pal.warn,
        EventResponseStatus::Declined => pal.err,
        EventResponseStatus::Organizer => pal.accent,
        EventResponseStatus::None => pal.info,
    }
}

fn days_in_month(year: i32, month: u32) -> u32 {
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
    use chrono::{TimeZone, Utc};
    use vexel_mail_core::EventResponseStatus;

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
        let events = [ev("a", 1, 9), ev("b", 1, 11), ev("c", 3, 9), ev("d", 5, 9)];
        let d = |day| NaiveDate::from_ymd_opt(2026, 12, day).unwrap();
        let (card, hdr) = agenda_metrics(1.0);
        assert_eq!(agenda_offset_for_day(&events, d(1), 1.0), 4.0);
        // Day 2 has nothing: the next day with events (3rd) is the target.
        let third = 8.0 + (hdr + 4.0) + 2.0 * (card + 6.0) - 4.0;
        assert_eq!(agenda_offset_for_day(&events, d(2), 1.0), third);
        assert_eq!(agenda_offset_for_day(&events, d(3), 1.0), third);
        assert!(agenda_offset_for_day(&events, d(6), 1.0) > third);
    }
}
