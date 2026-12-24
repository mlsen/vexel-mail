//! Works out the dates of a repeating event (`RRULE`, RFC 5545 §3.3.10) for CalDAV servers
//! that hand out a series as one entry instead of expanding it.

use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime, Weekday};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Freq {
    Daily,
    Weekly,
    Monthly,
    Yearly,
}

/// A recurrence rule with whole days as its smallest step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Rule {
    freq: Freq,
    interval: i64,
    count: Option<usize>,
    /// The last date (and time) as written; the caller knows what zone it is in.
    pub until: Option<String>,
    /// `(nth, weekday)`; 0 = every such weekday.
    by_day: Vec<(i32, Weekday)>,
    by_month_day: Vec<i32>,
    by_month: Vec<u32>,
    by_set_pos: Vec<i32>,
    week_start: Weekday,
}

impl Rule {
    /// `None` for a rule this module cannot work out (steps below a day, week numbers, days
    /// of the year) or that is broken: a wrong date is worse than none.
    pub(crate) fn parse(value: &str) -> Option<Rule> {
        fn list<T: std::str::FromStr>(v: &str) -> Option<Vec<T>> {
            v.split(',').map(|x| x.trim().parse().ok()).collect()
        }
        let mut freq = None;
        let mut rule = Rule {
            freq: Freq::Daily,
            interval: 1,
            count: None,
            until: None,
            by_day: Vec::new(),
            by_month_day: Vec::new(),
            by_month: Vec::new(),
            by_set_pos: Vec::new(),
            week_start: Weekday::Mon,
        };
        for part in value.trim().split(';').filter(|p| !p.trim().is_empty()) {
            let (key, v) = part.split_once('=')?;
            let v = v.trim();
            match key.trim().to_ascii_uppercase().as_str() {
                "FREQ" => {
                    freq = Some(match v.to_ascii_uppercase().as_str() {
                        "DAILY" => Freq::Daily,
                        "WEEKLY" => Freq::Weekly,
                        "MONTHLY" => Freq::Monthly,
                        "YEARLY" => Freq::Yearly,
                        _ => return None,
                    })
                }
                "INTERVAL" => {
                    rule.interval = v.parse().ok().filter(|n| (1..=10_000).contains(n))?
                }
                "COUNT" => rule.count = Some(v.parse().ok()?),
                "UNTIL" => rule.until = Some(v.to_string()),
                "BYDAY" => {
                    rule.by_day = v
                        .split(',')
                        .map(|d| parse_by_day(d.trim()))
                        .collect::<Option<_>>()?
                }
                "BYMONTHDAY" => rule.by_month_day = list(v)?,
                "BYMONTH" => rule.by_month = list(v)?,
                "BYSETPOS" => rule.by_set_pos = list(v)?,
                "WKST" => rule.week_start = parse_by_day(v)?.1,
                // BYWEEKNO, BYYEARDAY, BYHOUR, …
                key if key.starts_with("BY") => return None,
                _ => {}
            }
        }
        rule.freq = freq?;
        Some(rule)
    }

    /// The occurrences from `start` (always the first one) to `last`, in order, in the wall
    /// time of the event. `past_until` says whether an occurrence lies after `UNTIL`.
    pub(crate) fn occurrences(
        &self,
        start: NaiveDateTime,
        last: NaiveDateTime,
        past_until: impl Fn(NaiveDateTime) -> bool,
    ) -> Vec<NaiveDateTime> {
        let mut out = vec![start];
        let mut period = 0;
        while let Some((first_day, mut days)) = self.period(start.date(), period) {
            if first_day > last.date() {
                break;
            }
            period += 1;
            days.sort_unstable();
            days.dedup();
            if !self.by_set_pos.is_empty() {
                let n = days.len() as i32;
                days = (0..n)
                    .filter(|i| {
                        self.by_set_pos.contains(&(i + 1)) || self.by_set_pos.contains(&(i - n))
                    })
                    .map(|i| days[i as usize])
                    .collect();
            }
            for at in days.into_iter().map(|d| d.and_time(start.time())) {
                if at <= start {
                    continue;
                }
                if at > last || past_until(at) || self.count.is_some_and(|c| out.len() >= c) {
                    return out;
                }
                out.push(at);
            }
        }
        out
    }

    /// The first day of the `n`th period (day, week, month, year) and the days in it that
    /// match. `None` past the end of the calendar.
    fn period(&self, start: NaiveDate, n: i64) -> Option<(NaiveDate, Vec<NaiveDate>)> {
        let step = n.checked_mul(self.interval)?;
        let month_ok =
            |d: &NaiveDate| self.by_month.is_empty() || self.by_month.contains(&d.month());
        match self.freq {
            Freq::Daily => {
                let day = start.checked_add_signed(Duration::try_days(step)?)?;
                let matches = month_ok(&day) && self.month_day_ok(day) && self.weekday_ok(day);
                Some((day, if matches { vec![day] } else { Vec::new() }))
            }
            Freq::Weekly => {
                let into = start.weekday().days_since(self.week_start);
                let week = start
                    .checked_sub_signed(Duration::days(i64::from(into)))?
                    .checked_add_signed(Duration::try_weeks(step)?)?;
                let days = week
                    .iter_days()
                    .take(7)
                    .filter(|d| {
                        if self.by_day.is_empty() {
                            d.weekday() == start.weekday()
                        } else {
                            self.weekday_ok(*d)
                        }
                    })
                    .filter(month_ok)
                    .collect();
                Some((week, days))
            }
            Freq::Monthly => {
                let months = i64::from(start.year()) * 12 + i64::from(start.month0()) + step;
                let first = NaiveDate::from_ymd_opt(
                    i32::try_from(months.div_euclid(12)).ok()?,
                    months.rem_euclid(12) as u32 + 1,
                    1,
                )?;
                let days = if month_ok(&first) {
                    self.days_of_month(first, start.day())
                } else {
                    Vec::new()
                };
                Some((first, days))
            }
            Freq::Yearly => {
                let year = i32::try_from(i64::from(start.year()) + step).ok()?;
                let first = NaiveDate::from_ymd_opt(year, 1, 1)?;
                let days = if self.by_month.is_empty()
                    && self.by_month_day.is_empty()
                    && !self.by_day.is_empty()
                {
                    // "The 20th Monday of the year": counted over the whole year.
                    self.nth_weekdays(first.iter_days().take_while(|d| d.year() == year).collect())
                } else {
                    let months: Vec<u32> = if !self.by_month.is_empty() {
                        self.by_month.clone()
                    } else if !self.by_month_day.is_empty() {
                        (1..=12).collect()
                    } else {
                        vec![start.month()]
                    };
                    months
                        .into_iter()
                        .filter_map(|m| NaiveDate::from_ymd_opt(year, m, 1))
                        .flat_map(|m| self.days_of_month(m, start.day()))
                        .collect()
                };
                Some((first, days))
            }
        }
    }

    fn days_of_month(&self, first: NaiveDate, start_day: u32) -> Vec<NaiveDate> {
        let days = first
            .iter_days()
            .take_while(|d| d.month() == first.month())
            .collect::<Vec<_>>();
        if !self.by_month_day.is_empty() {
            days.into_iter()
                .filter(|d| self.month_day_ok(*d) && self.weekday_ok(*d))
                .collect()
        } else if !self.by_day.is_empty() {
            self.nth_weekdays(days)
        } else {
            // A month without the 31st has no occurrence.
            days.into_iter().filter(|d| d.day() == start_day).collect()
        }
    }

    /// The days that `BYDAY` picks from all days of a month or year.
    fn nth_weekdays(&self, days: Vec<NaiveDate>) -> Vec<NaiveDate> {
        let mut out = Vec::new();
        for &(nth, weekday) in &self.by_day {
            let hits: Vec<NaiveDate> = days
                .iter()
                .copied()
                .filter(|d| d.weekday() == weekday)
                .collect();
            let back = nth.unsigned_abs() as usize;
            match nth {
                0 => out.extend(hits),
                1.. => out.extend(hits.get(back - 1)),
                _ => out.extend(hits.len().checked_sub(back).map(|i| hits[i])),
            }
        }
        out
    }

    fn weekday_ok(&self, day: NaiveDate) -> bool {
        self.by_day.is_empty() || self.by_day.iter().any(|(_, w)| *w == day.weekday())
    }

    fn month_day_ok(&self, day: NaiveDate) -> bool {
        let from_end = |d: NaiveDate| {
            let next = d.iter_days().take_while(|x| x.month() == d.month()).count();
            -(next as i32)
        };
        self.by_month_day.is_empty()
            || self.by_month_day.contains(&(day.day() as i32))
            || self.by_month_day.contains(&from_end(day))
    }
}

/// `MO`, `2TU`, `-1FR`.
fn parse_by_day(v: &str) -> Option<(i32, Weekday)> {
    let (nth, day) = v.split_at_checked(v.len().checked_sub(2)?)?;
    let weekday = match day.to_ascii_uppercase().as_str() {
        "MO" => Weekday::Mon,
        "TU" => Weekday::Tue,
        "WE" => Weekday::Wed,
        "TH" => Weekday::Thu,
        "FR" => Weekday::Fri,
        "SA" => Weekday::Sat,
        "SU" => Weekday::Sun,
        _ => return None,
    };
    let nth = if nth.is_empty() {
        0
    } else {
        nth.parse().ok().filter(|n: &i32| *n != 0)?
    };
    Some((nth, weekday))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(s: &str) -> NaiveDateTime {
        NaiveDate::parse_from_str(s, "%Y-%m-%d")
            .unwrap()
            .and_hms_opt(9, 0, 0)
            .unwrap()
    }

    fn dates(rule: &str, start: &str, last: &str) -> Vec<String> {
        Rule::parse(rule)
            .unwrap()
            .occurrences(day(start), day(last), |_| false)
            .into_iter()
            .map(|d| d.format("%m-%d").to_string())
            .collect()
    }

    #[test]
    fn common_rules_give_the_right_days() {
        let year = |rule: &str, start: &str| dates(rule, start, "2026-12-31");
        // 2026-01-05 is a Monday.
        assert_eq!(
            dates("FREQ=WEEKLY", "2026-01-05", "2026-01-26"),
            ["01-05", "01-12", "01-19", "01-26"]
        );
        assert_eq!(
            year("FREQ=WEEKLY;INTERVAL=2;BYDAY=MO,WE;COUNT=5", "2026-01-05"),
            ["01-05", "01-07", "01-19", "01-21", "02-02"]
        );
        // The week starts on Sunday: the examples of RFC 5545 differ by WKST.
        assert_eq!(
            dates(
                "FREQ=WEEKLY;INTERVAL=2;COUNT=4;BYDAY=TU,SU;WKST=MO",
                "1997-08-05",
                "1997-12-31"
            ),
            ["08-05", "08-10", "08-19", "08-24"]
        );
        assert_eq!(
            dates(
                "FREQ=WEEKLY;INTERVAL=2;COUNT=4;BYDAY=TU,SU;WKST=SU",
                "1997-08-05",
                "1997-12-31"
            ),
            ["08-05", "08-17", "08-19", "08-31"]
        );
        assert_eq!(
            dates(
                "FREQ=DAILY;BYDAY=MO,TU,WE,TH,FR",
                "2026-01-08",
                "2026-01-13"
            ),
            ["01-08", "01-09", "01-12", "01-13"]
        );
        assert_eq!(
            year("FREQ=MONTHLY;COUNT=4", "2026-01-31"),
            ["01-31", "03-31", "05-31", "07-31"]
        );
        assert_eq!(
            year("FREQ=MONTHLY;BYMONTHDAY=-1;COUNT=3", "2026-01-31"),
            ["01-31", "02-28", "03-31"]
        );
        assert_eq!(
            year("FREQ=MONTHLY;BYDAY=-1FR;COUNT=3", "2026-01-30"),
            ["01-30", "02-27", "03-27"]
        );
        // The last working day of the month.
        assert_eq!(
            year(
                "FREQ=MONTHLY;BYDAY=MO,TU,WE,TH,FR;BYSETPOS=-1;COUNT=3",
                "2026-01-30"
            ),
            ["01-30", "02-27", "03-31"]
        );
        assert_eq!(
            dates("FREQ=YEARLY", "2024-02-29", "2032-12-31"),
            ["02-29", "02-29", "02-29"]
        );
        assert_eq!(
            dates(
                "FREQ=YEARLY;BYMONTH=3;BYDAY=-1SU",
                "2025-03-30",
                "2026-12-31"
            ),
            ["03-30", "03-29"]
        );
        assert_eq!(
            dates("FREQ=YEARLY;BYDAY=20MO;COUNT=3", "1997-05-19", "2005-01-01"),
            ["05-19", "05-18", "05-17"]
        );
    }

    #[test]
    fn rules_it_cannot_work_out_are_refused() {
        for rule in [
            "FREQ=HOURLY",
            "FREQ=YEARLY;BYWEEKNO=20",
            "FREQ=DAILY;INTERVAL=0",
            "FREQ=WEEKLY;BYDAY=ä",
            "FREQ=WEEKLY;BYDAY=XX",
            "INTERVAL=2",
            "",
        ] {
            assert_eq!(Rule::parse(rule), None, "{rule}");
        }
        // A rule that never matches ends with the time asked for.
        assert_eq!(
            dates(
                "FREQ=MONTHLY;BYMONTH=2;BYMONTHDAY=30",
                "2026-01-01",
                "2040-01-01"
            )
            .len(),
            1
        );
    }
}
