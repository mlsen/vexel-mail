//! Careful edits of existing iCalendar / vCard objects: write the properties the user changed
//! and keep everything else as the server has it (alarms, attendees, categories, photos,
//! `X-` properties, other mail addresses, …).
//!
//! Objects are handled as unfolded content lines; [`join_lines`] folds them again.

use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, Offset, TimeZone, Utc};

/// The logical (unfolded) content lines of an iCalendar or vCard text.
pub(crate) fn unfold_lines(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in text.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if let Some(cont) = line.strip_prefix([' ', '\t']) {
            if let Some(last) = out.last_mut() {
                last.push_str(cont);
                continue;
            }
        }
        if !line.trim().is_empty() {
            out.push(line.to_string());
        }
    }
    out
}

/// Folds a content line at 75 octets without splitting a UTF-8 character (RFC 5545 §3.1,
/// RFC 6350 §3.2).
pub(crate) fn fold_line(line: &str) -> String {
    let mut out = String::with_capacity(line.len() + line.len() / 70 * 3);
    let mut width = 0;
    for ch in line.chars() {
        let n = ch.len_utf8();
        if width + n > 75 {
            out.push_str("\r\n ");
            width = 1;
        }
        out.push(ch);
        width += n;
    }
    out
}

/// Folded lines, CRLF-terminated.
pub(crate) fn join_lines(lines: &[String]) -> String {
    let mut out = String::new();
    for line in lines {
        out.push_str(&fold_line(line));
        out.push_str("\r\n");
    }
    out
}

/// TEXT value escaping (RFC 5545 §3.3.11, RFC 6350 §3.4).
pub(crate) fn escape_text(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace(';', "\\;")
        .replace(',', "\\,")
        .replace("\r\n", "\\n")
        .replace('\n', "\\n")
}

/// Reverses [`escape_text`] in one pass, so an escaped backslash before `n` stays a backslash.
pub(crate) fn unescape_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n' | 'N') => out.push('\n'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

/// One content line split up: upper-case name without an Apple group prefix (`item1.`).
pub(crate) struct Prop<'a> {
    pub name: String,
    pub params: &'a str,
    pub value: &'a str,
}

pub(crate) fn split_prop(line: &str) -> Option<Prop<'_>> {
    let mut in_quotes = false;
    let colon = line.char_indices().find_map(|(i, c)| match c {
        '"' => {
            in_quotes = !in_quotes;
            None
        }
        ':' if !in_quotes => Some(i),
        _ => None,
    })?;
    let head = &line[..colon];
    let (name, params) = head.split_once(';').unwrap_or((head, ""));
    let name = name.rsplit('.').next().unwrap_or(name).to_ascii_uppercase();
    Some(Prop {
        name,
        params,
        value: &line[colon + 1..],
    })
}

/// A component's `BEGIN` and `END` line indices.
pub(crate) type Range = (usize, usize);

/// The top-level `name` components (`VEVENT`, `VCARD`) of `lines`.
pub(crate) fn components(lines: &[String], name: &str) -> Vec<Range> {
    let begin = format!("BEGIN:{name}");
    let end = format!("END:{name}");
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    let mut nested = 0usize;
    for (i, line) in lines.iter().enumerate() {
        let line = line.trim();
        match start {
            None if line.eq_ignore_ascii_case(&begin) => {
                start = Some(i);
                nested = 0;
            }
            None => {}
            Some(s) => {
                if nested == 0 && line.eq_ignore_ascii_case(&end) {
                    out.push((s, i));
                    start = None;
                } else if starts_with_ci(line, "BEGIN:") {
                    nested += 1;
                } else if starts_with_ci(line, "END:") {
                    nested = nested.saturating_sub(1);
                }
            }
        }
    }
    out
}

/// ASCII case-insensitive prefix test that cannot split a UTF-8 character.
fn starts_with_ci(line: &str, prefix: &str) -> bool {
    line.get(..prefix.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
}

/// Indices of the component's own properties (not those of nested VALARMs and the like).
pub(crate) fn own_props(lines: &[String], range: Range) -> Vec<usize> {
    let mut out = Vec::new();
    let mut nested = 0usize;
    for (i, line) in lines.iter().enumerate().take(range.1).skip(range.0 + 1) {
        let line = line.trim();
        if starts_with_ci(line, "BEGIN:") {
            nested += 1;
        } else if starts_with_ci(line, "END:") {
            nested = nested.saturating_sub(1);
        } else if nested == 0 {
            out.push(i);
        }
    }
    out
}

/// The component's first own `name` property.
pub(crate) fn find_prop<'a>(lines: &'a [String], range: Range, name: &str) -> Option<Prop<'a>> {
    own_props(lines, range)
        .into_iter()
        .filter_map(|i| split_prop(&lines[i]))
        .find(|p| p.name == name)
}

/// Replaces the component's own `name` properties by `line` (`None` removes them). A new
/// property goes right before the `END` line. Returns the component's new range.
pub(crate) fn set_prop(
    lines: &mut Vec<String>,
    range: Range,
    name: &str,
    line: Option<String>,
) -> Range {
    let hits: Vec<usize> = own_props(lines, range)
        .into_iter()
        .filter(|&i| split_prop(&lines[i]).is_some_and(|p| p.name == name))
        .collect();
    let mut end = range.1;
    let mut to_remove: &[usize] = &hits;
    if let Some(new) = line {
        match hits.first() {
            Some(&first) => {
                lines[first] = new;
                to_remove = &hits[1..];
            }
            None => {
                lines.insert(end, new);
                end += 1;
            }
        }
    }
    for &i in to_remove.iter().rev() {
        lines.remove(i);
        end -= 1;
    }
    (range.0, end)
}

/// Swaps one value of a property that may occur several times (`EMAIL`, `TEL`): the property
/// whose value matches `old` gets `new` (keeping its TYPE parameters), or is removed when `new`
/// is empty. Without a match a non-empty `new` is added as `default_head:new`.
pub(crate) fn replace_value(
    lines: &mut Vec<String>,
    range: Range,
    name: &str,
    default_head: &str,
    old: &str,
    new: &str,
) -> Range {
    let norm = |v: &str| {
        let v = v.trim();
        let v = v
            .strip_prefix("tel:")
            .or_else(|| v.strip_prefix("mailto:"))
            .unwrap_or(v);
        v.to_lowercase()
    };
    let old_n = norm(old);
    let hit = own_props(lines, range).into_iter().find(|&i| {
        split_prop(&lines[i])
            .is_some_and(|p| p.name == name && !old_n.is_empty() && norm(p.value) == old_n)
    });
    match hit {
        Some(i) if new.trim().is_empty() => {
            lines.remove(i);
            (range.0, range.1 - 1)
        }
        Some(i) => {
            let line = &lines[i];
            let colon = line.len() - split_prop(line).map(|p| p.value.len()).unwrap_or(0);
            let head = line[..colon].to_string();
            let tel_uri = split_prop(line).is_some_and(|p| p.value.trim().starts_with("tel:"));
            let value = if tel_uri {
                format!("tel:{}", new.trim())
            } else {
                new.trim().to_string()
            };
            lines[i] = format!("{head}{value}");
            range
        }
        None if new.trim().is_empty() => range,
        None => {
            // Put it with its kind, or before END.
            let after = own_props(lines, range)
                .into_iter()
                .rfind(|&i| split_prop(&lines[i]).is_some_and(|p| p.name == name));
            let at = after.map_or(range.1, |i| i + 1);
            lines.insert(at, format!("{default_head}:{}", new.trim()));
            (range.0, range.1 + 1)
        }
    }
}

/// `YYYYMMDDTHHMMSSZ`.
pub(crate) fn utc_stamp(t: DateTime<Utc>) -> String {
    t.format("%Y%m%dT%H%M%SZ").to_string()
}

/// This machine's IANA time zone name (`Europe/Berlin`), if it can be told.
pub(crate) fn local_tz_name() -> Option<String> {
    iana_time_zone::get_timezone()
        .ok()
        .filter(|n| !n.is_empty() && n != "UTC" && n != "Etc/UTC")
}

/// A VTIMEZONE for this machine's local zone, built from its offsets in `year`: the rule set
/// recurring series need so they keep their wall-clock time across DST switches.
pub(crate) fn local_vtimezone(tzid: &str, year: i32) -> Vec<String> {
    let offset_at = |t: DateTime<Utc>| Local.offset_from_utc_datetime(&t.naive_utc()).fix();
    let start = NaiveDate::from_ymd_opt(year, 1, 1)
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|d| d.and_utc())
        .unwrap_or_else(Utc::now);
    // Switches of the year, found hourly: (utc instant, offset before, offset after).
    let mut switches = Vec::new();
    let mut prev = offset_at(start);
    let mut t = start;
    while t.year() == year {
        let next = t + Duration::hours(1);
        let off = offset_at(next);
        if off != prev {
            switches.push((next, prev.local_minus_utc(), off.local_minus_utc()));
            prev = off;
        }
        t = next;
    }
    let fmt_off = |secs: i32| {
        let sign = if secs < 0 { '-' } else { '+' };
        let a = secs.abs();
        format!("{sign}{:02}{:02}", a / 3600, (a % 3600) / 60)
    };
    let mut out = vec!["BEGIN:VTIMEZONE".to_string(), format!("TZID:{tzid}")];
    if switches.is_empty() {
        let off = fmt_off(offset_at(start).local_minus_utc());
        out.extend([
            "BEGIN:STANDARD".to_string(),
            "DTSTART:19700101T000000".to_string(),
            format!("TZOFFSETFROM:{off}"),
            format!("TZOFFSETTO:{off}"),
            "END:STANDARD".to_string(),
        ]);
    }
    for (at, from, to) in switches {
        // Onset in local wall time before the switch, recurring on the same nth weekday.
        let wall = (at + Duration::seconds(i64::from(from))).naive_utc();
        let day = wall.day();
        let days_in_month = (28..=31)
            .rev()
            .find(|&d| NaiveDate::from_ymd_opt(wall.year(), wall.month(), d).is_some())
            .unwrap_or(28);
        let nth = if day + 7 > days_in_month {
            "-1".to_string()
        } else {
            ((day - 1) / 7 + 1).to_string()
        };
        let wd = match wall.weekday() {
            chrono::Weekday::Mon => "MO",
            chrono::Weekday::Tue => "TU",
            chrono::Weekday::Wed => "WE",
            chrono::Weekday::Thu => "TH",
            chrono::Weekday::Fri => "FR",
            chrono::Weekday::Sat => "SA",
            chrono::Weekday::Sun => "SU",
        };
        let kind = if to > from { "DAYLIGHT" } else { "STANDARD" };
        out.extend([
            format!("BEGIN:{kind}"),
            format!("DTSTART:{}", wall.format("%Y%m%dT%H%M%S")),
            format!("TZOFFSETFROM:{}", fmt_off(from)),
            format!("TZOFFSETTO:{}", fmt_off(to)),
            format!("RRULE:FREQ=YEARLY;BYMONTH={};BYDAY={nth}{wd}", wall.month()),
            format!("END:{kind}"),
        ]);
    }
    out.push("END:VTIMEZONE".to_string());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folding_round_trips_and_respects_utf8() {
        let long = format!("DESCRIPTION:{}", "äöü ".repeat(40));
        let folded = fold_line(&long);
        assert!(folded.split("\r\n").all(|l| l.len() <= 75));
        assert_eq!(unfold_lines(&folded), vec![long]);
    }

    #[test]
    fn unescape_is_single_pass() {
        assert_eq!(unescape_text("a\\\\nb"), "a\\nb");
        assert_eq!(
            unescape_text("Zeile 1\\nZeile 2\\, mit\\; Zeichen"),
            "Zeile 1\nZeile 2, mit; Zeichen"
        );
        assert_eq!(
            unescape_text(&escape_text("C:\\new; a,b\nc")),
            "C:\\new; a,b\nc"
        );
    }

    #[test]
    fn props_of_nested_components_are_left_alone() {
        let mut lines = unfold_lines(
            "BEGIN:VEVENT\r\nSUMMARY:Alt\r\nBEGIN:VALARM\r\nDESCRIPTION:Alarm\r\nEND:VALARM\r\nX-FOO:bar\r\nEND:VEVENT\r\n",
        );
        let r = components(&lines, "VEVENT")[0];
        let r = set_prop(&mut lines, r, "DESCRIPTION", Some("DESCRIPTION:Neu".into()));
        let r = set_prop(&mut lines, r, "SUMMARY", Some("SUMMARY:Neu".into()));
        assert_eq!(r, (0, 7));
        assert_eq!(lines[1], "SUMMARY:Neu");
        assert_eq!(lines[3], "DESCRIPTION:Alarm");
        assert_eq!(lines[6], "DESCRIPTION:Neu");
        let r = set_prop(&mut lines, r, "X-FOO", None);
        assert_eq!(r, (0, 6));
        assert!(!lines.iter().any(|l| l.starts_with("X-FOO")));
    }

    #[test]
    fn replacing_one_of_several_values_keeps_the_rest() {
        let mut lines = unfold_lines(
            "BEGIN:VCARD\r\nitem1.EMAIL;TYPE=WORK:a@x.de\r\nEMAIL;TYPE=HOME:b@y.de\r\nTEL;VALUE=uri:tel:+49 1\r\nEND:VCARD\r\n",
        );
        let r = components(&lines, "VCARD")[0];
        let r = replace_value(&mut lines, r, "EMAIL", "EMAIL", "A@x.de", "c@x.de");
        let r = replace_value(&mut lines, r, "TEL", "TEL;TYPE=CELL", "+49 1", "+49 2");
        let r = replace_value(&mut lines, r, "TEL", "TEL;TYPE=CELL", "", "+49 3");
        assert_eq!(lines[1], "item1.EMAIL;TYPE=WORK:c@x.de");
        assert_eq!(lines[2], "EMAIL;TYPE=HOME:b@y.de");
        assert_eq!(lines[3], "TEL;VALUE=uri:tel:+49 2");
        assert_eq!(lines[4], "TEL;TYPE=CELL:+49 3");
        let r = replace_value(&mut lines, r, "EMAIL", "EMAIL", "b@y.de", "");
        assert_eq!(r, (0, 4));
    }

    #[test]
    fn local_vtimezone_is_well_formed() {
        let tz = local_vtimezone("Test/Zone", 2026);
        assert_eq!(tz.first().map(String::as_str), Some("BEGIN:VTIMEZONE"));
        assert_eq!(tz.last().map(String::as_str), Some("END:VTIMEZONE"));
        assert!(tz.iter().any(|l| l.starts_with("TZOFFSETTO:")));
    }
}
