//! The calendar's week grid: a pure layout step (which event goes where, testable without a
//! canvas) and the drawing on top of it.

use chrono::{Datelike, Duration, Local, NaiveDate, TimeZone, Timelike};
use vexel_mail_core::i18n::{first_day_of_week, weekday_short};
use vexel_mail_core::CalendarEvent;
use vexel_ui::{Canvas, TextAlign, TextEngine, TextStyle, UiRect};

use crate::ui::{CachedText, UiHit};

use super::{status_color, ViewPalette};

/// Hours a day has in the grid; the grid scrolls, and opens at [`WEEK_FIRST_HOUR`].
const DAY_HOURS: f32 = 24.0;
/// The hour the grid is scrolled to when nothing earlier happens in the week.
pub const WEEK_FIRST_HOUR: u32 = 7;
/// Most all-day rows drawn; further ones are summarised as "+n".
const MAX_ALL_DAY_ROWS: usize = 3;

/// Height of one hour in the week grid.
pub fn week_hour_height(s: f32) -> f32 {
    (44.0 * s).round()
}

/// First day of the week (in the language's convention) that contains `day`.
pub fn week_start(day: NaiveDate) -> NaiveDate {
    let first = u32::from(first_day_of_week()) % 7;
    let back = (day.weekday().num_days_from_monday() + 7 - first) % 7;
    day - Duration::days(i64::from(back))
}

/// A timed event's piece on one day of the week.
#[derive(Debug, Clone, PartialEq)]
pub struct TimedSlot {
    /// Index into the events handed to [`layout_week`].
    pub event: usize,
    /// Day of the week, `0..7`.
    pub day: usize,
    /// Start and end in hours since that day's midnight (`0.0..=24.0`).
    pub start_h: f32,
    pub end_h: f32,
    /// Column within its group of overlapping events, and the group's column count.
    pub col: usize,
    pub cols: usize,
}

/// An all-day or multi-day event in the row above the grid.
#[derive(Debug, Clone, PartialEq)]
pub struct AllDaySlot {
    pub event: usize,
    /// First and last day of the week it covers (`0..7`, inclusive).
    pub first_day: usize,
    pub last_day: usize,
    pub row: usize,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct WeekLayout {
    pub all_day: Vec<AllDaySlot>,
    pub timed: Vec<TimedSlot>,
    /// Rows the all-day band needs.
    pub all_day_rows: usize,
}

/// Local midnight of `day`, falling back to the next valid instant on DST gaps.
fn local_midnight(day: NaiveDate) -> chrono::DateTime<Local> {
    let naive = day.and_hms_opt(0, 0, 0).unwrap_or_default();
    Local
        .from_local_datetime(&naive)
        .earliest()
        .unwrap_or_else(|| Local.from_utc_datetime(&naive))
}

/// Places `events` in the week starting at `start`. Timed events are cut at midnight, so
/// one running from 22:00 to 02:00 shows on both days; events that are all-day or last a
/// full day or more go to the all-day band. Overlapping events share their day's width.
pub fn layout_week(events: &[&CalendarEvent], start: NaiveDate) -> WeekLayout {
    let end = start + Duration::days(6);
    let mut out = WeekLayout::default();

    // Only events that can touch the week go through the local-time maths below: this runs
    // on every frame, and a calendar holds a year of events. A day of slack on both sides
    // covers all-day events, whose dates are UTC-labelled.
    let from = local_midnight(start) - Duration::days(1);
    let to = local_midnight(end + Duration::days(1)) + Duration::days(1);
    let nearby: Vec<(usize, &CalendarEvent)> = events
        .iter()
        .copied()
        .enumerate()
        .filter(|(_, ev)| ev.start_at <= to && ev.end_at.max(ev.start_at) >= from)
        .collect();

    // All-day band: greedy row assignment in start order.
    let mut banded: Vec<(usize, usize, usize)> = Vec::new();
    for &(idx, ev) in &nearby {
        let long = ev.end_at - ev.start_at >= Duration::hours(24);
        if !ev.is_all_day && !long {
            continue;
        }
        let (first, last) = ev.day_span();
        if last < start || first > end {
            continue;
        }
        let a = (first.max(start) - start).num_days() as usize;
        let b = (last.min(end) - start).num_days() as usize;
        banded.push((idx, a, b));
    }
    banded.sort_by_key(|&(idx, a, b)| (a, std::cmp::Reverse(b), idx));
    let mut row_ends: Vec<usize> = Vec::new();
    for (idx, a, b) in banded {
        let row = match row_ends.iter().position(|&last| last < a) {
            Some(r) => r,
            None => {
                row_ends.push(0);
                row_ends.len() - 1
            }
        };
        row_ends[row] = b;
        out.all_day.push(AllDaySlot {
            event: idx,
            first_day: a,
            last_day: b,
            row,
        });
    }
    out.all_day_rows = row_ends.len();

    // Timed events, cut into one piece per day.
    let timed: Vec<(usize, chrono::DateTime<Local>, chrono::DateTime<Local>)> = nearby
        .iter()
        .filter(|(_, ev)| !ev.is_all_day && ev.end_at - ev.start_at < Duration::hours(24))
        .map(|&(idx, ev)| {
            let st = ev.start_at.with_timezone(&Local);
            (idx, st, ev.end_at.with_timezone(&Local).max(st))
        })
        .collect();
    for day_idx in 0..7usize {
        let day = start + Duration::days(day_idx as i64);
        let day_start = local_midnight(day);
        let day_end = local_midnight(day + Duration::days(1));
        let day_len_h = (day_end - day_start).num_minutes() as f32 / 60.0;
        let mut pieces: Vec<TimedSlot> = Vec::new();
        for &(idx, st, en) in &timed {
            // A zero-length event still belongs to the day it starts on.
            let touches = if en == st {
                st >= day_start && st < day_end
            } else {
                st < day_end && en > day_start
            };
            if !touches {
                continue;
            }
            let from = st.max(day_start);
            let to = en.min(day_end);
            let to_h = |t: chrono::DateTime<Local>| {
                ((t - day_start).num_minutes() as f32 / 60.0).clamp(0.0, day_len_h)
            };
            // Hours on the grid's 24-hour scale, so a 23- or 25-hour DST day still fits.
            let scale = DAY_HOURS / day_len_h.max(1.0);
            pieces.push(TimedSlot {
                event: idx,
                day: day_idx,
                start_h: to_h(from) * scale,
                end_h: to_h(to) * scale,
                col: 0,
                cols: 1,
            });
        }
        assign_columns(&mut pieces);
        out.timed.extend(pieces);
    }
    out
}

/// Splits overlapping pieces of one day into side-by-side columns.
fn assign_columns(pieces: &mut [TimedSlot]) {
    // Draw height of very short events, in hours: they overlap whatever they visibly cover.
    const MIN_H: f32 = 0.4;
    pieces.sort_by(|a, b| {
        a.start_h
            .total_cmp(&b.start_h)
            .then(b.end_h.total_cmp(&a.end_h))
            .then(a.event.cmp(&b.event))
    });
    let mut group_start = 0usize;
    let mut group_end = f32::MIN;
    let mut col_ends: Vec<f32> = Vec::new();
    for i in 0..pieces.len() {
        let st = pieces[i].start_h;
        let en = pieces[i].end_h.max(st + MIN_H);
        if st >= group_end {
            finish_group(&mut pieces[group_start..i], col_ends.len());
            group_start = i;
            col_ends.clear();
        }
        let col = match col_ends.iter().position(|&e| e <= st) {
            Some(c) => c,
            None => {
                col_ends.push(f32::MIN);
                col_ends.len() - 1
            }
        };
        col_ends[col] = en;
        pieces[i].col = col;
        group_end = if i == group_start {
            en
        } else {
            group_end.max(en)
        };
    }
    let n = col_ends.len();
    finish_group(&mut pieces[group_start..], n);
}

fn finish_group(group: &mut [TimedSlot], cols: usize) {
    for p in group {
        p.cols = cols.max(1);
    }
}

/// Scroll offset that shows `WEEK_FIRST_HOUR`, or the week's earliest event if that starts
/// before it.
pub fn week_scroll_for_day(events: &[&CalendarEvent], day: NaiveDate, s: f32) -> f32 {
    let layout = layout_week(events, week_start(day));
    let first = layout
        .timed
        .iter()
        .map(|p| p.start_h.floor())
        .fold(WEEK_FIRST_HOUR as f32, f32::min);
    (first.max(0.0) * week_hour_height(s)).max(0.0)
}

pub struct WeekGrid<'a> {
    pub events: &'a [&'a CalendarEvent],
    pub anchor_day: NaiveDate,
    pub today: NaiveDate,
    pub selected_event_id: Option<&'a str>,
    /// The area below the week header: day headers, all-day band and the hour grid.
    pub viewport: UiRect,
    pub scroll: f32,
    pub pointer: (f32, f32),
    pub s: f32,
}

/// Draws the grid and returns its maximum scroll offset.
pub fn render_week_grid(
    canvas: &mut Canvas,
    text: &mut TextEngine,
    pal: &ViewPalette<'_>,
    g: &WeekGrid<'_>,
    hits: &mut Vec<(UiRect, UiHit)>,
) -> f32 {
    let s = g.s;
    let vp = g.viewport;
    let start = week_start(g.anchor_day);
    let layout = layout_week(g.events, start);

    // Wide enough for "12:00 AM" where the language uses a 12-hour clock.
    let time_gutter = (50.0 * s).round();
    let day_hdr_h = (26.0 * s).round();
    let row_h = (18.0 * s).round();
    let shown_rows = layout.all_day_rows.min(MAX_ALL_DAY_ROWS);
    let more_rows = layout.all_day_rows > MAX_ALL_DAY_ROWS;
    let band_h = if layout.all_day_rows == 0 {
        0.0
    } else {
        (shown_rows + usize::from(more_rows)) as f32 * row_h + 4.0 * s
    };
    let grid_y0 = vp.y + day_hdr_h + band_h;
    let grid_bottom = vp.y + vp.h;
    let grid_h = (grid_bottom - grid_y0).max(1.0);
    let col_w = ((vp.w - time_gutter - 6.0 * s) / 7.0).max(32.0);
    let hour_h = week_hour_height(s);
    let max_scroll = (DAY_HOURS * hour_h - grid_h).max(0.0);
    let scroll = g.scroll.clamp(0.0, max_scroll);
    let first_dow = u32::from(first_day_of_week()) % 7;
    let col_x = |d: usize| vp.x + time_gutter + d as f32 * col_w;

    // Day headers
    canvas.fill_rect(vp.x, vp.y, vp.w - 1.0, day_hdr_h + band_h, pal.bg);
    for d in 0..7usize {
        let day = start + Duration::days(d as i64);
        let cx = col_x(d);
        let is_today = day == g.today;
        if is_today {
            canvas.fill_rect(cx, vp.y, col_w, day_hdr_h, pal.accent_soft);
        }
        let lbl = format!(
            "{} {}",
            weekday_short((first_dow + d as u32) % 7),
            day.day()
        );
        text.draw_text(
            canvas,
            &lbl,
            cx as i32,
            vp.y as i32,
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
        hits.push((
            UiRect::new(cx, vp.y, col_w, day_hdr_h),
            UiHit::CalendarDay(day),
        ));
    }

    // All-day band
    let band_y = vp.y + day_hdr_h + 2.0 * s;
    let mut hidden_per_day = [0usize; 7];
    for slot in &layout.all_day {
        if slot.row >= MAX_ALL_DAY_ROWS {
            for c in &mut hidden_per_day[slot.first_day..=slot.last_day] {
                *c += 1;
            }
            continue;
        }
        let ev = g.events[slot.event];
        let x = col_x(slot.first_day) + 2.0 * s;
        let w = (slot.last_day - slot.first_day + 1) as f32 * col_w - 4.0 * s;
        let r = UiRect::new(x, band_y + slot.row as f32 * row_h, w, row_h - 2.0 * s);
        draw_event_block(canvas, text, pal, g, ev, r, false);
        hits.push((r, UiHit::SelectEvent(ev.id.clone())));
    }
    if more_rows {
        for (d, &n) in hidden_per_day.iter().enumerate() {
            if n == 0 {
                continue;
            }
            text.draw_text(
                canvas,
                &format!("+{n}"),
                (col_x(d) + 6.0 * s) as i32,
                (band_y + MAX_ALL_DAY_ROWS as f32 * row_h) as i32,
                (col_w - 8.0 * s) as i32,
                row_h as i32,
                TextStyle {
                    font_family: pal.ui_font,
                    size: 9.5 * s,
                    color: pal.text_muted,
                    ..TextStyle::default()
                },
            );
            hits.push((
                UiRect::new(
                    col_x(d),
                    band_y + MAX_ALL_DAY_ROWS as f32 * row_h,
                    col_w,
                    row_h,
                ),
                UiHit::CalendarDay(start + Duration::days(d as i64)),
            ));
        }
    }
    canvas.fill_rect(vp.x, grid_y0 - 1.0, vp.w - 1.0, 1.0, pal.border_soft);

    // Hour lines and labels
    for h in 0..=DAY_HOURS as u32 {
        let y = grid_y0 + h as f32 * hour_h - scroll;
        if y < grid_y0 || y > grid_bottom {
            continue;
        }
        canvas.fill_rect(
            vp.x + time_gutter,
            y,
            vp.w - time_gutter - 4.0 * s,
            1.0,
            pal.border_soft.with_alpha(70),
        );
        if h < DAY_HOURS as u32 && y + 8.0 * s <= grid_bottom {
            text.draw_text(
                canvas,
                &vexel_mail_core::i18n::format_time(h, 0),
                (vp.x + 2.0 * s) as i32,
                (y - 6.0 * s).max(grid_y0) as i32,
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
    for d in 0..7usize {
        canvas.fill_rect(
            col_x(d),
            grid_y0,
            1.0,
            grid_h,
            pal.border_soft.with_alpha(60),
        );
    }

    // "Now" line
    let now = Local::now();
    if let Some(d) = (0..7).find(|&d| start + Duration::days(d as i64) == now.date_naive()) {
        let y = grid_y0 + (now.hour() as f32 + now.minute() as f32 / 60.0) * hour_h - scroll;
        if y >= grid_y0 && y <= grid_bottom {
            canvas.fill_rect(col_x(d), y, col_w, (1.5 * s).max(1.0), pal.err);
        }
    }

    // Timed events
    for slot in &layout.timed {
        let ev = g.events[slot.event];
        let sub_w = (col_w - 4.0 * s) / slot.cols as f32;
        let x = col_x(slot.day) + 2.0 * s + slot.col as f32 * sub_w;
        let ey = grid_y0 + slot.start_h * hour_h - scroll;
        let eh = ((slot.end_h - slot.start_h) * hour_h).max(18.0 * s);
        if ey + eh <= grid_y0 || ey >= grid_bottom {
            continue;
        }
        let top = ey.max(grid_y0);
        let bottom = (ey + eh).min(grid_bottom);
        if bottom - top < 2.0 {
            continue;
        }
        let r = UiRect::new(x, top, (sub_w - 2.0 * s).max(8.0), bottom - top);
        draw_event_block(canvas, text, pal, g, ev, r, true);
        hits.push((r, UiHit::SelectEvent(ev.id.clone())));
    }
    max_scroll
}

fn draw_event_block(
    canvas: &mut Canvas,
    text: &mut TextEngine,
    pal: &ViewPalette<'_>,
    g: &WeekGrid<'_>,
    ev: &CalendarEvent,
    r: UiRect,
    timed: bool,
) {
    let s = g.s;
    let is_sel = g.selected_event_id == Some(ev.id.as_str());
    let hovered = r.contains(g.pointer.0, g.pointer.1);
    let col = status_color(ev.response_status, pal);
    let alpha = if is_sel {
        85
    } else if hovered {
        60
    } else {
        45
    };
    canvas.fill_rounded_rect(r.x, r.y, r.w, r.h, 4.0 * s, col.with_alpha(alpha));
    canvas.fill_rounded_rect(r.x, r.y, 2.5 * s, r.h, 1.5 * s, col);
    let line_h = (14.0 * s).round();
    let style = TextStyle {
        font_family: pal.ui_font,
        size: 9.8 * s,
        bold: is_sel,
        color: pal.text,
        ..TextStyle::default()
    };
    text.draw_ellipsized(
        canvas,
        &ev.title,
        (r.x + 5.0 * s) as i32,
        (r.y + 2.0 * s) as i32,
        (r.w - 8.0 * s) as i32,
        line_h.min(r.h) as i32,
        style,
    );
    if timed && r.h >= line_h * 2.0 + 2.0 * s {
        text.draw_ellipsized(
            canvas,
            &ev.formatted_time_range(),
            (r.x + 5.0 * s) as i32,
            (r.y + 2.0 * s + line_h) as i32,
            (r.w - 8.0 * s) as i32,
            line_h as i32,
            TextStyle {
                bold: false,
                color: pal.text_sec,
                size: 9.2 * s,
                ..style
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{NaiveTime, Utc};
    use vexel_mail_core::EventResponseStatus;

    fn at(day: NaiveDate, h: u32, m: u32) -> chrono::DateTime<Utc> {
        Local
            .from_local_datetime(&day.and_time(NaiveTime::from_hms_opt(h, m, 0).unwrap()))
            .earliest()
            .unwrap()
            .with_timezone(&Utc)
    }

    fn ev(id: &str, start: chrono::DateTime<Utc>, end: chrono::DateTime<Utc>) -> CalendarEvent {
        CalendarEvent {
            id: id.into(),
            account_id: "acc".into(),
            remote_id: id.into(),
            title: id.into(),
            start_at: start,
            end_at: end,
            location: String::new(),
            organizer_name: String::new(),
            organizer_email: String::new(),
            is_all_day: false,
            response_status: EventResponseStatus::Accepted,
            body_preview: String::new(),
            meeting_url: None,
            reminder_minutes: None,
        }
    }

    fn monday() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 14).unwrap()
    }

    #[test]
    fn late_evening_and_overnight_events_are_laid_out_without_panicking() {
        let mon = monday();
        let late = ev("late", at(mon, 21, 0), at(mon, 22, 0));
        let edge = ev("edge", at(mon, 23, 50), at(mon, 23, 59));
        let night = ev("night", at(mon, 22, 30), at(mon + Duration::days(1), 2, 0));
        let events = [&late, &edge, &night];
        let layout = layout_week(&events, mon);
        let late_slot = layout.timed.iter().find(|p| p.event == 0).unwrap();
        assert_eq!(
            (late_slot.day, late_slot.start_h, late_slot.end_h),
            (0, 21.0, 22.0)
        );
        let night_pieces: Vec<_> = layout.timed.iter().filter(|p| p.event == 2).collect();
        assert_eq!(night_pieces.len(), 2, "split at midnight");
        assert_eq!(night_pieces[0].day, 0);
        assert_eq!(night_pieces[0].end_h, 24.0);
        assert_eq!((night_pieces[1].day, night_pieces[1].start_h), (1, 0.0));
        assert_eq!(night_pieces[1].end_h, 2.0);
    }

    #[test]
    fn overlapping_events_share_the_day_width() {
        let mon = monday();
        let a = ev("a", at(mon, 9, 0), at(mon, 10, 0));
        let b = ev("b", at(mon, 9, 30), at(mon, 11, 0));
        let c = ev("c", at(mon, 10, 0), at(mon, 10, 30));
        let d = ev("d", at(mon, 12, 0), at(mon, 13, 0));
        let events = [&a, &b, &c, &d];
        let layout = layout_week(&events, mon);
        let slot = |i: usize| layout.timed.iter().find(|p| p.event == i).unwrap().clone();
        assert_eq!((slot(0).col, slot(0).cols), (0, 2));
        assert_eq!((slot(1).col, slot(1).cols), (1, 2));
        // c starts when a ends, so it reuses a's column.
        assert_eq!((slot(2).col, slot(2).cols), (0, 2));
        assert_eq!((slot(3).col, slot(3).cols), (0, 1));
    }

    #[test]
    fn all_day_and_multi_day_events_go_to_the_band() {
        let mon = monday();
        let mut holiday = ev(
            "holiday",
            Utc.from_utc_datetime(&(mon + Duration::days(2)).and_hms_opt(0, 0, 0).unwrap()),
            Utc.from_utc_datetime(&(mon + Duration::days(3)).and_hms_opt(0, 0, 0).unwrap()),
        );
        holiday.is_all_day = true;
        let trip = ev(
            "trip",
            at(mon - Duration::days(2), 8, 0),
            at(mon + Duration::days(1), 18, 0),
        );
        let events = [&holiday, &trip];
        let layout = layout_week(&events, mon);
        assert!(layout.timed.is_empty());
        let h = layout.all_day.iter().find(|s| s.event == 0).unwrap();
        assert_eq!((h.first_day, h.last_day), (2, 2));
        let t = layout.all_day.iter().find(|s| s.event == 1).unwrap();
        assert_eq!((t.first_day, t.last_day), (0, 1), "clipped to the week");
        assert_eq!(layout.all_day_rows, 1, "no overlap, one row");
    }

    #[test]
    fn events_of_other_weeks_are_left_out_and_the_week_edges_kept() {
        let mon = monday();
        let sun = mon + Duration::days(6);
        let before = ev("before", at(mon - Duration::days(1), 22, 0), at(mon, 1, 0));
        let last = ev("last", at(sun, 23, 0), at(sun + Duration::days(1), 0, 30));
        let far = ev(
            "far",
            at(mon + Duration::days(30), 9, 0),
            at(mon + Duration::days(30), 10, 0),
        );
        let mut all_day_sun = ev(
            "sun",
            Utc.from_utc_datetime(&sun.and_hms_opt(0, 0, 0).unwrap()),
            Utc.from_utc_datetime(&(sun + Duration::days(1)).and_hms_opt(0, 0, 0).unwrap()),
        );
        all_day_sun.is_all_day = true;
        let mut all_day_next = all_day_sun.clone();
        all_day_next.start_at += Duration::days(1);
        all_day_next.end_at += Duration::days(1);
        let events = [&before, &last, &far, &all_day_sun, &all_day_next];
        let layout = layout_week(&events, mon);
        let days = |i: usize| -> Vec<usize> {
            layout
                .timed
                .iter()
                .filter(|p| p.event == i)
                .map(|p| p.day)
                .collect()
        };
        assert_eq!(days(0), [0], "the part after midnight is in this week");
        assert_eq!(days(1), [6], "the part after the week's end is not");
        assert!(days(2).is_empty());
        let banded: Vec<(usize, usize)> = layout
            .all_day
            .iter()
            .map(|s| (s.event, s.first_day))
            .collect();
        assert_eq!(banded, [(3, 6)]);
    }

    #[test]
    fn scroll_opens_at_seven_or_the_earliest_event() {
        let mon = monday();
        let late = ev("late", at(mon, 21, 0), at(mon, 22, 0));
        assert_eq!(
            week_scroll_for_day(&[&late], mon, 1.0),
            WEEK_FIRST_HOUR as f32 * week_hour_height(1.0)
        );
        let thu = mon + Duration::days(3);
        let early = ev("early", at(thu, 5, 30), at(thu, 6, 0));
        assert_eq!(
            week_scroll_for_day(&[&late, &early], mon + Duration::days(1), 1.0),
            5.0 * week_hour_height(1.0)
        );
    }
}
