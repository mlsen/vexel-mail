use std::collections::HashSet;

use chrono::{Datelike, Local, NaiveDate, Timelike};
use vexel_mail_core::i18n::{first_day_of_week, format_date, month_name, t, tf, tn, weekday_short};
use vexel_mail_core::{Account, CalendarEvent, EventResponseStatus, RecurrenceRule};
use vexel_ui::{
    Canvas, Color, ScrollbarMetrics, TextAlign, TextEngine, TextInput, TextStyle, UiRect,
};

use crate::ui::{draw_section_label, draw_subtle_button, FocusTarget, UiHit};

use super::{days_in_month, draw_modal_row_input, response_label, status_color, ViewPalette};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CalendarViewMode {
    #[default]
    Agenda,
    Week,
}

pub struct NewEventModalState {
    pub open: bool,
    pub account_id: String,
    /// When `Some`, saving updates this event instead of creating a new one.
    pub editing_event_id: Option<String>,
    pub editing_remote_id: Option<String>,
    pub title: TextInput,
    pub date: TextInput,
    pub start_time: TextInput,
    pub end_time: TextInput,
    pub location: TextInput,
    pub attendees: TextInput,
    pub notes: TextInput,
    pub recurrence: RecurrenceRule,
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
            editing_event_id: None,
            editing_remote_id: None,
            title,
            date,
            start_time,
            end_time,
            location,
            attendees,
            notes,
            recurrence: RecurrenceRule::None,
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
        self.editing_event_id = None;
        self.editing_remote_id = None;
        self.title.clear();
        self.date
            .set_text(format_date(day.year(), day.month(), day.day()));
        self.start_time.set_text(format!("{start_hour:02}:00"));
        self.end_time.set_text(format!("{:02}:00", start_hour + 1));
        self.location.clear();
        self.attendees.clear();
        self.notes.clear();
        self.recurrence = RecurrenceRule::None;
        self.error_msg = None;
        self.open = true;
    }

    /// Opens the dialog prefilled with an existing event for editing.
    pub fn open_edit(&mut self, ev: &CalendarEvent) {
        let st = ev.start_at.with_timezone(&Local);
        let en = ev.end_at.with_timezone(&Local);
        self.account_id = ev.account_id.clone();
        self.editing_event_id = Some(ev.id.clone());
        self.editing_remote_id = Some(ev.remote_id.clone());
        self.title.set_text(&ev.title);
        self.date
            .set_text(format_date(st.year(), st.month(), st.day()));
        self.start_time
            .set_text(format!("{:02}:{:02}", st.hour(), st.minute()));
        self.end_time
            .set_text(format!("{:02}:{:02}", en.hour(), en.minute()));
        self.location.set_text(&ev.location);
        self.attendees.clear();
        self.notes.set_text(&ev.body_preview);
        self.recurrence = RecurrenceRule::None;
        self.error_msg = None;
        self.open = true;
    }
}

/// Agenda layout metrics shared by the renderer and [`agenda_offset_for_day`].
pub(super) fn agenda_metrics(s: f32) -> (f32, f32) {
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
    accounts: &[Account],
    hidden_accounts: &HashSet<String>,
    events: &[CalendarEvent],
    selected_event_id: Option<&str>,
    armed_delete: Option<&UiHit>,
    view_mode: CalendarViewMode,
    anchor_day: NaiveDate,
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
    let visible_events: Vec<&CalendarEvent> = events
        .iter()
        .filter(|e| !hidden_accounts.contains(&e.account_id))
        .collect();
    let list_w = if view_mode == CalendarViewMode::Week {
        ((w - left_w) * 0.66).max(360.0 * s).round()
    } else {
        (350.0 * s).min((w - left_w) * 0.44).round()
    };
    let detail_x = left_w + list_w;
    let detail_w = (w - detail_x).max(160.0);

    // 1. Left Sidebar: Mini Month Calendar + Summary
    canvas.fill_rect(0.0, body_y, left_w, body_h, pal.surface);
    canvas.fill_rect(left_w - 1.0, body_y, 1.0, body_h, pal.border_soft);

    let pad = 12.0 * s;
    let mut sy = body_y + 12.0 * s;

    // Month header with < > arrows
    let month_title = format!("{} {cal_year}", month_name(cal_month.clamp(1, 12)));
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
        &month_title,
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
    let week_start = u32::from(first_day_of_week() % 7);
    for idx in 0..7u32 {
        let cx = pad + (idx as f32) * cell_w;
        text.draw_text(
            canvas,
            &weekday_short((week_start + idx) % 7),
            cx as i32,
            sy as i32,
            cell_w as i32,
            (18.0 * s) as i32,
            TextStyle {
                font_family: pal.ui_font,
                monospace: false,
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
        let start_col =
            ((first_day.weekday().num_days_from_monday() + 7 - week_start) % 7) as usize;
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
                    font_family: pal.ui_font,
                    monospace: false,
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
        &t("mail.views.calendar.overview"),
        pad,
        sy,
        left_w - pad * 2.0,
        pal.text_muted,
        pal.ui_font,
        s,
    );
    let today_count = events.iter().filter(|e| e.covers_day(today)).count();
    let upcoming_count = events.iter().filter(|e| e.day_span().1 >= today).count();
    let week_end = today + chrono::Duration::days(6);
    let week_count = events
        .iter()
        .filter(|e| {
            let (first, last) = e.day_span();
            last >= today && first <= week_end
        })
        .count();
    for (label, val, col) in [
        (t("mail.views.calendar.today"), today_count, pal.accent),
        (t("mail.views.calendar.upcoming"), upcoming_count, pal.info),
        (
            t("mail.views.calendar.next_7_days"),
            week_count,
            pal.text_sec,
        ),
    ] {
        let r = UiRect::new(pad, sy, left_w - pad * 2.0, 24.0 * s);
        text.draw_text(
            canvas,
            &label,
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
                font_family: pal.ui_font,
                monospace: false,
                size: 11.2 * s,
                bold: true,
                color: col,
                align: TextAlign::Right,
            },
        );
        sy += 24.0 * s;
    }

    // View mode switcher: Agenda | Woche
    sy += 8.0 * s;
    let seg_w = ((left_w - pad * 2.0 - 4.0 * s) * 0.5).round();
    for (idx, (lbl, vm)) in [
        (
            t("mail.views.calendar.view_agenda"),
            CalendarViewMode::Agenda,
        ),
        (t("mail.views.calendar.view_week"), CalendarViewMode::Week),
    ]
    .into_iter()
    .enumerate()
    {
        let r = UiRect::new(pad + idx as f32 * (seg_w + 4.0 * s), sy, seg_w, 24.0 * s);
        let active = view_mode == vm;
        draw_subtle_button(
            canvas,
            text,
            r,
            &lbl,
            r.contains(mx, my) || active,
            if active { pal.accent_soft } else { pal.bg },
            pal.hover,
            if active { pal.accent } else { pal.border_soft },
            if active { pal.accent } else { pal.text_sec },
            pal.ui_font,
            11.0 * s,
            s,
        );
        hits.push((r, UiHit::CalendarSetView(vm)));
    }
    sy += 34.0 * s;

    // Multi-calendar account toggles
    if !accounts.is_empty() && sy + 44.0 * s < body_y + body_h {
        sy = draw_section_label(
            canvas,
            text,
            &t("mail.views.calendar.calendars"),
            pad,
            sy,
            left_w - pad * 2.0,
            pal.text_muted,
            pal.ui_font,
            s,
        );
        let palette = [pal.accent, pal.info, pal.warn, pal.ok, pal.err];
        for (idx, acc) in accounts.iter().enumerate() {
            if sy + 24.0 * s > body_y + body_h - 6.0 * s {
                break;
            }
            let r = UiRect::new(pad, sy, left_w - pad * 2.0, 22.0 * s);
            let shown = !hidden_accounts.contains(&acc.id);
            let col = palette[idx % palette.len()];
            if r.contains(mx, my) {
                canvas.fill_rounded_rect(r.x, r.y, r.w, r.h, 4.0 * s, pal.hover);
            }
            let dot = 8.0 * s;
            if shown {
                canvas.fill_rounded_rect(
                    r.x + 4.0 * s,
                    r.y + (r.h - dot) * 0.5,
                    dot,
                    dot,
                    dot * 0.5,
                    col,
                );
            } else {
                canvas.stroke_rounded_rect(
                    r.x + 4.0 * s,
                    r.y + (r.h - dot) * 0.5,
                    dot,
                    dot,
                    dot * 0.5,
                    1.2,
                    pal.text_muted,
                );
            }
            text.draw_text_ellipsized(
                canvas,
                acc.display_name(),
                (r.x + 18.0 * s) as i32,
                r.y as i32,
                (r.w - 22.0 * s) as i32,
                r.h as i32,
                TextStyle {
                    font_family: pal.ui_font,
                    size: 11.2 * s,
                    color: if shown { pal.text } else { pal.text_muted },
                    ..TextStyle::default()
                },
            );
            hits.push((r, UiHit::ToggleCalendarAccount(acc.id.clone())));
            sy += 24.0 * s;
        }
    }

    // 2. Middle Column: Agenda List OR 7-Day Week Grid
    let list_x = left_w;
    canvas.fill_rect(list_x + list_w - 1.0, body_y, 1.0, body_h, pal.border_soft);
    let head_h = (32.0 * s).round();
    let list_viewport = UiRect::new(list_x, body_y + head_h, list_w, (body_h - head_h).max(1.0));
    let max_scroll: f32;

    if view_mode == CalendarViewMode::Week {
        // Week header (Mon..Sun of the week containing `anchor_day`)
        let monday =
            anchor_day - chrono::Duration::days(anchor_day.weekday().num_days_from_monday() as i64);
        let sunday = monday + chrono::Duration::days(6);
        canvas.fill_rect(list_x, body_y, list_w - 1.0, head_h, pal.surface);
        canvas.fill_rect(
            list_x,
            body_y + head_h - 1.0,
            list_w - 1.0,
            1.0,
            pal.border_soft,
        );
        let title = format!(
            "{} – {}",
            format_date(monday.year(), monday.month(), monday.day()),
            format_date(sunday.year(), sunday.month(), sunday.day()),
        );
        let nav_w = 24.0 * s;
        let prev_w = UiRect::new(list_x + 8.0 * s, body_y + 5.0 * s, nav_w, 22.0 * s);
        let next_w = UiRect::new(
            prev_w.x + nav_w + 4.0 * s,
            body_y + 5.0 * s,
            nav_w,
            22.0 * s,
        );
        draw_subtle_button(
            canvas,
            text,
            prev_w,
            "‹",
            prev_w.contains(mx, my),
            pal.bg,
            pal.hover,
            pal.border_soft,
            pal.text_sec,
            pal.ui_font,
            12.5 * s,
            s,
        );
        draw_subtle_button(
            canvas,
            text,
            next_w,
            "›",
            next_w.contains(mx, my),
            pal.bg,
            pal.hover,
            pal.border_soft,
            pal.text_sec,
            pal.ui_font,
            12.5 * s,
            s,
        );
        hits.push((
            prev_w,
            UiHit::CalendarDay(monday - chrono::Duration::days(7)),
        ));
        hits.push((
            next_w,
            UiHit::CalendarDay(monday + chrono::Duration::days(7)),
        ));
        text.draw_text_ellipsized(
            canvas,
            &title,
            (next_w.x + nav_w + 10.0 * s) as i32,
            body_y as i32,
            (list_w - (next_w.x + nav_w - list_x) - 18.0 * s) as i32,
            head_h as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 11.6 * s,
                bold: true,
                color: pal.text,
                ..TextStyle::default()
            },
        );

        let time_gutter = (42.0 * s).round();
        let day_hdr_h = (26.0 * s).round();
        let grid_y0 = list_viewport.y + day_hdr_h;
        let grid_h = (list_viewport.h - day_hdr_h).max(60.0);
        let col_w = ((list_w - time_gutter - 6.0 * s) / 7.0).max(32.0);
        let start_hour = 7u32;
        let end_hour = 21u32;
        let hours = (end_hour - start_hour) as f32;
        let hour_h = (grid_h / hours).max(26.0 * s);
        let total_grid_h = hours * hour_h;
        max_scroll = (total_grid_h - grid_h).max(0.0);
        let eff_scroll = scroll.clamp(0.0, max_scroll);

        // Day column headers
        canvas.fill_rect(list_x, list_viewport.y, list_w - 1.0, day_hdr_h, pal.bg);
        canvas.fill_rect(list_x, grid_y0 - 1.0, list_w - 1.0, 1.0, pal.border_soft);
        for d_off in 0..7i64 {
            let day = monday + chrono::Duration::days(d_off);
            let cx = list_x + time_gutter + d_off as f32 * col_w;
            let is_today = day == today;
            let hdr_r = UiRect::new(cx, list_viewport.y, col_w, day_hdr_h);
            if is_today {
                canvas.fill_rect(cx, list_viewport.y, col_w, day_hdr_h, pal.accent_soft);
            }
            let lbl = format!("{} {}", weekday_short(d_off as u32), day.day());
            text.draw_text(
                canvas,
                &lbl,
                cx as i32,
                list_viewport.y as i32,
                col_w as i32,
                day_hdr_h as i32,
                TextStyle {
                    font_family: pal.ui_font,
                    size: 10.5 * s,
                    bold: is_today,
                    color: if is_today { pal.accent } else { pal.text_sec },
                    align: TextAlign::Center,
                    ..TextStyle::default()
                },
            );
            hits.push((hdr_r, UiHit::CalendarDay(day)));
        }

        // Hour rows + column dividers
        for h_idx in 0..=(end_hour - start_hour) {
            let y = grid_y0 + h_idx as f32 * hour_h - eff_scroll;
            if y >= grid_y0 && y <= body_y + body_h {
                canvas.fill_rect(
                    list_x + time_gutter,
                    y,
                    list_w - time_gutter - 4.0 * s,
                    1.0,
                    pal.border_soft.with_alpha(70),
                );
                if h_idx < (end_hour - start_hour) {
                    text.draw_text(
                        canvas,
                        &format!("{:02}:00", start_hour + h_idx),
                        (list_x + 2.0 * s) as i32,
                        (y - 6.0 * s) as i32,
                        (time_gutter - 6.0 * s) as i32,
                        (14.0 * s) as i32,
                        TextStyle {
                            font_family: pal.mono_font,
                            monospace: true,
                            size: 9.2 * s,
                            color: pal.text_muted,
                            align: TextAlign::Right,
                            ..TextStyle::default()
                        },
                    );
                }
            }
        }
        for d_off in 0..7i64 {
            let cx = list_x + time_gutter + d_off as f32 * col_w;
            canvas.fill_rect(cx, grid_y0, 1.0, grid_h, pal.border_soft.with_alpha(60));
        }

        // Render week events inside the 7 columns
        for ev in &visible_events {
            let st = ev.start_at.with_timezone(&Local);
            let en = ev.end_at.with_timezone(&Local);
            let day = st.date_naive();
            if day < monday || day > sunday {
                continue;
            }
            let d_off = (day - monday).num_days();
            let cx = list_x + time_gutter + d_off as f32 * col_w + 2.0 * s;
            let start_f = (st.hour() as f32 + st.minute() as f32 / 60.0)
                .clamp(start_hour as f32, end_hour as f32);
            let end_f = (en.hour() as f32 + en.minute() as f32 / 60.0)
                .clamp(start_f + 0.4, end_hour as f32);
            let ey = grid_y0 + (start_f - start_hour as f32) * hour_h - eff_scroll;
            let eh = ((end_f - start_f) * hour_h).max(18.0 * s);
            if ey + eh <= grid_y0 || ey >= body_y + body_h {
                continue;
            }
            let vis_y = ey.max(grid_y0);
            let vis_h = ((ey + eh).min(body_y + body_h) - vis_y).max(12.0 * s);
            let r = UiRect::new(cx, vis_y, (col_w - 4.0 * s).max(16.0), vis_h);
            let is_sel = selected_event_id == Some(ev.id.as_str());
            let col = status_color(ev.response_status, pal);
            canvas.fill_rounded_rect(
                r.x,
                r.y,
                r.w,
                r.h,
                4.0 * s,
                if is_sel {
                    col.with_alpha(85)
                } else {
                    col.with_alpha(45)
                },
            );
            canvas.fill_rounded_rect(r.x, r.y, 2.5 * s, r.h, 1.5 * s, col);
            text.draw_text_ellipsized(
                canvas,
                &ev.title,
                (r.x + 5.0 * s) as i32,
                (r.y + 2.0 * s) as i32,
                (r.w - 8.0 * s) as i32,
                (14.0 * s) as i32,
                TextStyle {
                    font_family: pal.ui_font,
                    size: 9.8 * s,
                    bold: is_sel,
                    color: pal.text,
                    ..TextStyle::default()
                },
            );
            hits.push((r, UiHit::SelectEvent(ev.id.clone())));
        }
    } else {
        let (card_h, day_hdr_h) = agenda_metrics(s);
        let mut total_h = 8.0 * s;
        let mut prev_day: Option<NaiveDate> = None;
        for ev in &visible_events {
            let d = ev.start_at.with_timezone(&Local).date_naive();
            if prev_day != Some(d) {
                total_h += day_hdr_h + 4.0 * s;
                prev_day = Some(d);
            }
            total_h += card_h + 6.0 * s;
        }
        max_scroll = (total_h - list_viewport.h).max(0.0);
        let eff_scroll = scroll.clamp(0.0, max_scroll);

        let mut cy = list_viewport.y + 8.0 * s - eff_scroll;
        let mut prev_day: Option<NaiveDate> = None;
        if visible_events.is_empty() {
            text.draw_text_wrapped(
                canvas,
                &t("mail.views.calendar.empty"),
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
        for ev in &visible_events {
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
                        font_family: pal.ui_font,
                        size: 10.6 * s,
                        color: pal.accent,
                        ..TextStyle::default()
                    },
                );
                text.draw_text(
                    canvas,
                    &response_label(ev.response_status),
                    (rect.x + rect.w - 82.0 * s) as i32,
                    (rect.y + 28.0 * s) as i32,
                    (72.0 * s) as i32,
                    (16.0 * s) as i32,
                    TextStyle {
                        font_family: pal.ui_font,
                        monospace: false,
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
            &tn("mail.views.calendar.agenda_title", visible_events.len()),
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
    } // end Agenda vs Week

    // 3. Right Column: Event Detail Pane
    let dpad = 22.0 * s;
    if let Some(ev) = selected_event_id
        .and_then(|id| visible_events.iter().copied().find(|e| e.id == id))
        .or_else(|| visible_events.first().copied())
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
                font_family: pal.ui_font,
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
                &tf(
                    "mail.views.calendar.location",
                    &[("location", &ev.location)],
                ),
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
                tf(
                    "mail.views.calendar.organizer",
                    &[("name", &ev.organizer_name)],
                )
            } else {
                tf(
                    "mail.views.calendar.organizer_with_email",
                    &[("name", &ev.organizer_name), ("email", &ev.organizer_email)],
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
            (
                t("mail.views.calendar.accept"),
                EventResponseStatus::Accepted,
                pal.ok,
            ),
            (
                t("mail.views.calendar.tentative"),
                EventResponseStatus::Tentative,
                pal.warn,
            ),
            (
                t("mail.views.calendar.decline"),
                EventResponseStatus::Declined,
                pal.err,
            ),
        ] {
            let bw = 88.0 * s;
            let r = UiRect::new(bx, dy, bw, bh);
            let active = ev.response_status == st;
            draw_subtle_button(
                canvas,
                text,
                r,
                &lbl,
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
                &t("mail.views.calendar.join"),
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
        dy += bh + 10.0 * s;

        // Edit & Delete Event buttons
        let edit_r = UiRect::new(detail_x + dpad, dy, 92.0 * s, bh);
        draw_subtle_button(
            canvas,
            text,
            edit_r,
            &t("mail.views.calendar.edit"),
            edit_r.contains(mx, my),
            pal.surface,
            pal.hover,
            pal.border_soft,
            pal.text,
            pal.ui_font,
            11.2 * s,
            s,
        );
        hits.push((edit_r, UiHit::EditEvent(ev.id.clone())));

        let del_hit = UiHit::DeleteEvent(ev.id.clone());
        let del_armed = armed_delete == Some(&del_hit);
        let del_r = UiRect::new(edit_r.x + edit_r.w + 8.0 * s, dy, 92.0 * s, bh);
        draw_subtle_button(
            canvas,
            text,
            del_r,
            &if del_armed {
                t("mail.views.really")
            } else {
                t("mail.views.calendar.delete")
            },
            del_r.contains(mx, my) || del_armed,
            if del_armed {
                pal.err.with_alpha(36)
            } else {
                pal.surface
            },
            pal.err.with_alpha(36),
            if del_armed { pal.err } else { pal.border_soft },
            pal.err,
            pal.ui_font,
            11.2 * s,
            s,
        );
        hits.push((del_r, del_hit));
        dy += bh + 16.0 * s;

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
            &t("mail.views.calendar.no_selection"),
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
    let mh = (402.0 * s).min(h - 32.0 * s);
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
        &if modal.editing_event_id.is_some() {
            t("mail.views.event.edit_title")
        } else {
            t("mail.views.event.title")
        },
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
        .unwrap_or_else(|| t("mail.views.event.local_calendar"));
    text.draw_text(
        canvas,
        &t("mail.views.event.calendar"),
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
        &t("mail.views.event.field_title"),
        &mut modal.title,
        FocusTarget::EventTitle,
        focus,
        &t("mail.views.event.title_placeholder"),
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
        &t("mail.views.event.date"),
        &mut modal.date,
        FocusTarget::EventDate,
        focus,
        &t("mail.views.event.date_placeholder"),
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
        &t("mail.views.event.time"),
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
        &t("mail.views.event.location"),
        &mut modal.location,
        FocusTarget::EventLocation,
        focus,
        &t("mail.views.event.location_placeholder"),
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
        &t("mail.views.event.attendees"),
        &mut modal.attendees,
        FocusTarget::EventAttendees,
        focus,
        &t("mail.views.event.attendees_placeholder"),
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
        &t("mail.views.event.notes"),
        &mut modal.notes,
        FocusTarget::EventNotes,
        focus,
        &t("mail.views.event.notes_placeholder"),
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

    // Recurrence selector row
    let rec_lbl = match modal.recurrence {
        RecurrenceRule::None => t("mail.views.event.recurrence_none"),
        RecurrenceRule::Daily => t("mail.views.event.recurrence_daily"),
        RecurrenceRule::Weekly => t("mail.views.event.recurrence_weekly"),
        RecurrenceRule::Monthly => t("mail.views.event.recurrence_monthly"),
        RecurrenceRule::Yearly => t("mail.views.event.recurrence_yearly"),
    };
    text.draw_text(
        canvas,
        &t("mail.views.event.recurrence"),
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
    let rec_r = UiRect::new(fx, fy, fw, fh);
    draw_subtle_button(
        canvas,
        text,
        rec_r,
        &format!("{rec_lbl} ▾"),
        rec_r.contains(mx, my),
        pal.surface,
        pal.hover,
        pal.border_soft,
        pal.text,
        pal.ui_font,
        11.4 * s,
        s,
    );
    hits.push((rec_r, UiHit::EventCycleRecurrence));
    fy += fh + 7.0 * s;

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
        &t("mail.views.cancel"),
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
        &t("mail.views.save"),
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
