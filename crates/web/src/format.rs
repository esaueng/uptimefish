//! Times, durations, percentages and other values as pages show them.
//!
//! Times are written in UTC, here rather than with a date library: the
//! dashboard only needs dates, hours and minutes. `time.js` rewrites a
//! [`Stamp`] in the reader's own time zone.

use std::fmt;
use std::time::Duration;

use uptimefish_core::Timestamp;
use uptimefish_storage::Uptime;

/// `2026-01-31 14:05 UTC`.
pub(crate) fn time(at: Timestamp) -> String {
    let (date, hour, minute) = parts(at);
    format!("{date} {hour:02}:{minute:02} UTC")
}

/// A moment in a page's text: a `<time>` with the UTC text of [`time`],
/// which `time.js` rewrites in the reader's time zone, zone name included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stamp(pub Timestamp);

impl fmt::Display for Stamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (date, hour, minute) = parts(self.0);
        // The clock and its zone stay on one line where a cell is narrow.
        write!(
            f,
            "<time datetime=\"{}\" data-local>{date} {hour:02}:{minute:02}\u{a0}UTC</time>",
            iso(self.0)
        )
    }
}

/// Only digits, punctuation and the markup above.
impl askama::filters::HtmlSafe for Stamp {}

/// A moment in a list, short enough for a phone: a `<time>` with the text of
/// [`short_time`] and the whole time in its tooltip. `time.js` rewrites both
/// in the reader's time zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ShortStamp {
    pub now: Timestamp,
    pub at: Timestamp,
}

impl fmt::Display for ShortStamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "<time datetime=\"{}\" data-local=\"short\" title=\"{}\">{}</time>",
            iso(self.at),
            time(self.at),
            short_time(self.now, self.at)
        )
    }
}

/// Only digits, letters, punctuation and the markup above.
impl askama::filters::HtmlSafe for ShortStamp {}

/// A stretch of time in a page's text, `2026-01-31 14:05 to 15:30 UTC`,
/// with the end's date where it is another day. `time.js` rewrites it in
/// the reader's time zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Span {
    pub from: Timestamp,
    pub to: Timestamp,
}

impl fmt::Display for Span {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let day = date(self.from);
        write!(
            f,
            "<time datetime=\"{}\" data-until=\"{}\">{day} {} to ",
            iso(self.from),
            iso(self.to),
            clock(self.from)
        )?;
        let last = date(self.to);
        if last != day {
            write!(f, "{last} ")?;
        }
        write!(f, "{}\u{a0}UTC</time>", clock(self.to))
    }
}

/// Only digits, punctuation and the markup above.
impl askama::filters::HtmlSafe for Span {}

/// A moment as words, "3 hours ago" or "in 5 days", with the exact time in
/// its tooltip. `time.js` keeps the words current.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Relative {
    now: Timestamp,
    at: Timestamp,
    ahead: bool,
}

impl Relative {
    /// A moment gone by: "3 hours ago".
    pub(crate) fn past(now: Timestamp, at: Timestamp) -> Self {
        Self {
            now,
            at,
            ahead: false,
        }
    }

    /// A moment to come: "in 5 days".
    pub(crate) fn ahead(now: Timestamp, at: Timestamp) -> Self {
        Self {
            now,
            at,
            ahead: true,
        }
    }
}

impl fmt::Display for Relative {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (kind, words) = if self.ahead {
            ("=\"ahead\"", ahead_words(self.now, self.at))
        } else {
            ("", ago_words(self.now, self.at))
        };
        write!(
            f,
            "<time datetime=\"{}\" title=\"{}\" data-relative{kind}>{words}</time>",
            iso(self.at),
            time(self.at)
        )
    }
}

/// Only digits, words from this file and the markup above.
impl askama::filters::HtmlSafe for Relative {}

impl Stamp {
    /// The same moment without its date, for a list under a day's heading.
    pub(crate) fn clock(&self) -> Clock {
        Clock(self.0)
    }

    /// The ISO 8601 time, for `data-at`.
    pub(crate) fn iso(&self) -> String {
        iso(self.0)
    }
}

/// `14:05 UTC` in a `<time>`, which `time.js` rewrites like a [`Stamp`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Clock(pub Timestamp);

impl fmt::Display for Clock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "<time datetime=\"{}\" data-local=\"clock\">{}\u{a0}UTC</time>",
            iso(self.0),
            clock(self.0)
        )
    }
}

/// Only digits, punctuation and the markup above.
impl askama::filters::HtmlSafe for Clock {}

/// What happened on one day of a list, newest day first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Day<T> {
    /// `Today`, `Yesterday`, `Monday 21 December`.
    pub label: String,
    pub rows: Vec<T>,
}

/// Splits rows, already in order of time, into days in UTC. `time.js` does
/// the same again in the reader's time zone.
pub(crate) fn by_day<T>(
    rows: impl IntoIterator<Item = T>,
    at: impl Fn(&T) -> Timestamp,
    now: Timestamp,
) -> Vec<Day<T>> {
    let mut days: Vec<Day<T>> = Vec::new();
    for row in rows {
        let label = day_words(at(&row), now);
        match days.last_mut() {
            Some(day) if day.label == label => day.rows.push(row),
            _ => days.push(Day {
                label,
                rows: vec![row],
            }),
        }
    }
    days
}

/// A day as people say it, with the year when it is not this one's:
/// `Today`, `Yesterday`, `Monday 21 December`, `Friday 2 January 2026`.
fn day_words(at: Timestamp, now: Timestamp) -> String {
    const WEEKDAYS: [&str; 7] = [
        "Thursday",
        "Friday",
        "Saturday",
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
    ];
    const MONTHS: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    let day_of = |at: Timestamp| at.as_unix_millis().div_euclid(86_400_000);
    let (days, today) = (day_of(at), day_of(now));
    if days == today {
        return "Today".to_owned();
    }
    if days == today - 1 {
        return "Yesterday".to_owned();
    }
    let (year, month, day) = civil_from_days(days);
    // 1970-01-01, day 0, was a Thursday. Both indexes are in range.
    let weekday = WEEKDAYS[usize::try_from(days.rem_euclid(7)).unwrap_or(0)];
    let month = MONTHS[usize::try_from(month - 1).unwrap_or(0)];
    if year == civil_from_days(today).0 {
        format!("{weekday} {day} {month}")
    } else {
        format!("{weekday} {day} {month} {year}")
    }
}

/// An ISO 8601 time in UTC to the second, for `<time datetime>`:
/// `2026-01-31T14:05:09Z`.
pub(crate) fn iso(at: Timestamp) -> String {
    let (date, hour, minute) = parts(at);
    let second = at.as_unix_millis().rem_euclid(60_000) / 1000;
    format!("{date}T{hour:02}:{minute:02}:{second:02}Z")
}

/// `14:05`, the hour and minute in UTC.
pub(crate) fn clock(at: Timestamp) -> String {
    let (_, hour, minute) = parts(at);
    format!("{hour:02}:{minute:02}")
}

/// The hour and minute today, with the day on any other, and the year in
/// another year: `14:05`, `31 Jan 14:05`, `31 Jan 2025 14:05`. In UTC, as
/// `time.js` writes it in the reader's time zone.
pub(crate) fn short_time(now: Timestamp, at: Timestamp) -> String {
    const DAY: i64 = 86_400_000;
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let days = |at: Timestamp| at.as_unix_millis().div_euclid(DAY);
    let clock = clock(at);
    if days(now) == days(at) {
        return clock;
    }
    let (this_year, _, _) = civil_from_days(days(now));
    let (year, month, day) = civil_from_days(days(at));
    let month = usize::try_from(month - 1)
        .ok()
        .and_then(|month| MONTHS.get(month))
        .unwrap_or(&"");
    if year == this_year {
        format!("{day} {month} {clock}")
    } else {
        format!("{day} {month} {year} {clock}")
    }
}

/// `2026-01-31`.
pub(crate) fn date(at: Timestamp) -> String {
    parts(at).0
}

/// A `datetime-local` input's value in UTC: `2026-01-31T14:05`.
pub(crate) fn datetime_local(at: Timestamp) -> String {
    let (date, hour, minute) = parts(at);
    format!("{date}T{hour:02}:{minute:02}")
}

/// Reads a `datetime-local` value as UTC: `2026-01-31T14:05`, optionally
/// with seconds, or with a space instead of `T`. `None` if it is not a
/// real date and time.
pub(crate) fn parse_datetime_local(text: &str) -> Option<Timestamp> {
    let text = text.trim();
    let (date, time) = text.split_once(['T', ' '])?;
    let mut date_parts = date.split('-');
    let year: i64 = date_parts.next()?.parse().ok()?;
    let month: i64 = date_parts.next()?.parse().ok()?;
    let day: i64 = date_parts.next()?.parse().ok()?;
    let mut time_parts = time.split(':');
    let hour: i64 = time_parts.next()?.parse().ok()?;
    let minute: i64 = time_parts.next()?.parse().ok()?;
    let second: i64 = match time_parts.next() {
        Some(second) => second.split('.').next()?.parse().ok()?,
        None => 0,
    };
    if date_parts.next().is_some()
        || time_parts.next().is_some()
        || !(1970..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || !(0..24).contains(&hour)
        || !(0..60).contains(&minute)
        || !(0..60).contains(&second)
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    // Rejects days past the month's end, such as 31 April.
    if day < 1 || civil_from_days(days) != (year, month, day) {
        return None;
    }
    Some(Timestamp::from_unix_millis(
        ((days * 86_400) + hour * 3_600 + minute * 60 + second) * 1000,
    ))
}

/// Days since 1970-01-01 of a date in the proleptic Gregorian calendar
/// (Howard Hinnant's `days_from_civil`).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year.rem_euclid(400);
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The date, hour and minute of a time in UTC.
fn parts(at: Timestamp) -> (String, i64, i64) {
    let millis = at.as_unix_millis();
    let days = millis.div_euclid(86_400_000);
    let of_day = millis.rem_euclid(86_400_000) / 1000;
    let (year, month, day) = civil_from_days(days);
    (
        format!("{year:04}-{month:02}-{day:02}"),
        of_day / 3600,
        of_day % 3600 / 60,
    )
}

/// Year, month and day of a day count since 1970-01-01, in the proleptic
/// Gregorian calendar (Howard Hinnant's `civil_from_days`).
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// A rough length of time: `45s`, `12m`, `3h 20m`, `2d 4h`.
pub(crate) fn duration(length: Duration) -> String {
    let secs = length.as_secs();
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        3600..86_400 => match secs % 3600 / 60 {
            0 => format!("{}h", secs / 3600),
            minutes => format!("{}h {minutes}m", secs / 3600),
        },
        _ => match secs % 86_400 / 3600 {
            0 => format!("{}d", secs / 86_400),
            hours => format!("{}d {hours}h", secs / 86_400),
        },
    }
}

/// How long ago, in words, as `time.js` writes it: `just now`,
/// `a minute ago`, `5 minutes ago`, `an hour ago`, `3 hours ago`,
/// `a day ago`, `4 days ago`.
pub(crate) fn ago_words(now: Timestamp, at: Timestamp) -> String {
    const MINUTE: u64 = 60;
    const HOUR: u64 = 3600;
    const DAY: u64 = 86_400;
    let seconds = now.duration_since(at).unwrap_or_default().as_secs();
    // Rounded down, as [`duration`] does: the two stand side by side.
    let unit = |size: u64, one: &str, many: &str| match seconds / size {
        1 => one.to_owned(),
        n => format!("{n} {many}"),
    };
    if seconds < MINUTE {
        "just now".to_owned()
    } else if seconds < HOUR {
        unit(MINUTE, "a minute ago", "minutes ago")
    } else if seconds < DAY {
        unit(HOUR, "an hour ago", "hours ago")
    } else {
        unit(DAY, "a day ago", "days ago")
    }
}

/// How soon, in words, as `time.js` writes and counts it down: `any moment
/// now`, `in 40 seconds`, `in a minute`, `in 5 minutes`, `in an hour`,
/// `in 3 hours`, `in a day`, `in 4 days`.
pub(crate) fn soon_words(now: Timestamp, at: Timestamp) -> String {
    const MINUTE: f64 = 60.0;
    const HOUR: f64 = 3600.0;
    const DAY: f64 = 86_400.0;
    let seconds = at.duration_since(now).unwrap_or_default().as_secs_f64();
    let unit = |size: f64, one: &str, many: &str| {
        let n = (seconds / size).round();
        if n <= 1.0 {
            one.to_owned()
        } else {
            format!("in {n} {many}")
        }
    };
    if seconds < 5.0 {
        "any moment now".to_owned()
    } else if seconds <= 55.0 {
        // In steps of five, so the count down stays calm.
        format!("in {} seconds", (seconds / 5.0).ceil() * 5.0)
    } else if seconds < 45.0 * MINUTE {
        unit(MINUTE, "in a minute", "minutes")
    } else if seconds < 22.0 * HOUR {
        unit(HOUR, "in an hour", "hours")
    } else {
        unit(DAY, "in a day", "days")
    }
}

/// How far ahead, in words, as `time.js` writes it: `in under a minute`,
/// `in 40 minutes`, `in 1 hour 20 minutes`, `in 1 day 4 hours`, `in 5 days`.
pub(crate) fn ahead_words(now: Timestamp, at: Timestamp) -> String {
    let minutes = whole_minutes(at.duration_since(now).unwrap_or_default());
    // Two days or more ahead, the hours no longer matter.
    let minutes = if minutes >= 2 * 1440 {
        minutes - minutes % 1440
    } else {
        minutes
    };
    format!("in {}", minutes_words(minutes))
}

/// A length of time in words, to the minute, or to the hour from a day on:
/// `30 minutes`, `2 hours`, `1 hour 30 minutes`, `2 days 4 hours`.
pub(crate) fn length_words(length: Duration) -> String {
    minutes_words(whole_minutes(length))
}

/// To the nearest minute.
fn whole_minutes(length: Duration) -> u64 {
    length.as_secs().saturating_add(30) / 60
}

fn minutes_words(minutes: u64) -> String {
    let count = |n: u64, one: &str| match n {
        1 => format!("1 {one}"),
        n => format!("{n} {one}s"),
    };
    let two = |large: String, small: u64, one: &str| match small {
        0 => large,
        n => format!("{large} {}", count(n, one)),
    };
    match minutes {
        0 => "under a minute".to_owned(),
        1..60 => count(minutes, "minute"),
        60..1440 => two(count(minutes / 60, "hour"), minutes % 60, "minute"),
        _ => two(count(minutes / 1440, "day"), minutes % 1440 / 60, "hour"),
    }
}

/// A ratio as a short percentage, rounded down so a single failure never
/// shows as 100%: `100%`, `99.95%`, `98.7%`. `decimals` is the most
/// decimals shown; trailing zeros are dropped.
pub(crate) fn short_percent(ratio: f64, decimals: u32) -> String {
    let scale = 10f64.powi(i32::try_from(decimals).unwrap_or(2));
    let value = (ratio * 100.0 * scale).floor() / scale;
    let text = format!("{value:.*}", decimals as usize);
    let text = if text.contains('.') {
        text.trim_end_matches('0').trim_end_matches('.')
    } else {
        &text
    };
    format!("{text}%")
}

/// Milliseconds as a bare number: `347`.
pub(crate) fn ms_number(length: Duration) -> String {
    length.as_millis().to_string()
}

/// Milliseconds: `123 ms`.
pub(crate) fn millis(length: Duration) -> String {
    format!("{} ms", length.as_millis())
}

/// Uptime as a percentage with two decimals, rounded down so a single
/// failure never shows as 100%: `99.95%`, or `-` with no checks.
pub(crate) fn uptime(uptime: Uptime) -> String {
    match uptime.ratio() {
        Some(ratio) => percent(ratio),
        None => "–".to_owned(),
    }
}

fn percent(ratio: f64) -> String {
    let hundredths = (ratio * 10_000.0).floor() / 100.0;
    format!("{hundredths:.2}%")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(ms: i64) -> Timestamp {
        Timestamp::from_unix_millis(ms)
    }

    #[test]
    fn times() {
        assert_eq!(time(ts(0)), "1970-01-01 00:00 UTC");
        // 2026-01-01T00:00:00Z plus 14h05m.
        assert_eq!(
            time(ts(1_767_225_600_000 + (14 * 60 + 5) * 60_000)),
            "2026-01-01 14:05 UTC"
        );
        assert_eq!(date(ts(951_782_400_000)), "2000-02-29");
        assert_eq!(date(ts(-86_400_000)), "1969-12-31");
    }

    #[test]
    fn lists_are_split_into_days() {
        const DAY: i64 = 86_400_000;
        // 2026-01-01, a Thursday, at 09:00.
        let now = ts(1_767_225_600_000 + 9 * 3_600_000);
        let ago = |ms: i64| ts(now.as_unix_millis() - ms);
        let days = by_day(
            [ago(0), ago(3_600_000), ago(DAY), ago(3 * DAY)],
            |at| *at,
            now,
        );
        let labels: Vec<_> = days
            .iter()
            .map(|day| (day.label.as_str(), day.rows.len()))
            .collect();
        assert_eq!(
            labels,
            [
                ("Today", 2),
                ("Yesterday", 1),
                ("Monday 29 December 2025", 1)
            ]
        );
        assert_eq!(day_words(ts(0), ts(9 * DAY)), "Thursday 1 January");
        assert_eq!(
            Clock(now).to_string(),
            "<time datetime=\"2026-01-01T09:00:00Z\" data-local=\"clock\">09:00\u{a0}UTC</time>"
        );
    }

    #[test]
    fn durations() {
        assert_eq!(duration(Duration::from_secs(45)), "45s");
        assert_eq!(duration(Duration::from_secs(12 * 60 + 5)), "12m");
        assert_eq!(duration(Duration::from_secs(3 * 3600)), "3h");
        assert_eq!(duration(Duration::from_secs(3 * 3600 + 20 * 60)), "3h 20m");
        assert_eq!(
            duration(Duration::from_secs(2 * 86_400 + 4 * 3600)),
            "2d 4h"
        );
        assert_eq!(millis(Duration::from_millis(250)), "250 ms");
    }

    #[test]
    fn datetime_inputs_round_trip() {
        let at = ts(1_767_225_600_000 + (14 * 60 + 5) * 60_000);
        assert_eq!(datetime_local(at), "2026-01-01T14:05");
        assert_eq!(parse_datetime_local("2026-01-01T14:05"), Some(at));
        assert_eq!(parse_datetime_local(" 2026-01-01 14:05:00 "), Some(at));
        assert_eq!(
            parse_datetime_local("2000-02-29T00:00"),
            Some(ts(951_782_400_000))
        );
        for bad in [
            "",
            "2026-01-01",
            "2026-02-30T10:00",
            "2026-13-01T10:00",
            "2026-01-01T24:00",
            "2026-01-01T10:60",
            "1969-12-31T23:59",
            "2026-01-01T10:00:00:00",
            "x-01-01T10:00",
        ] {
            assert_eq!(parse_datetime_local(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn words_and_isos() {
        let at = ts(1_767_225_600_000 + (14 * 60 + 5) * 60_000 + 9_000);
        assert_eq!(iso(at), "2026-01-01T14:05:09Z");
        assert_eq!(clock(at), "14:05");
        let words = |secs: i64| ago_words(ts(secs * 1000), ts(0));
        assert_eq!(words(10), "just now");
        assert_eq!(words(60), "a minute ago");
        assert_eq!(words(5 * 60), "5 minutes ago");
        assert_eq!(words(5 * 60 + 59), "5 minutes ago");
        assert_eq!(words(50 * 60), "50 minutes ago");
        assert_eq!(words(119 * 60), "an hour ago");
        assert_eq!(words(12 * 3600), "12 hours ago");
        assert_eq!(words(24 * 3600), "a day ago");
        assert_eq!(words(4 * 86_400), "4 days ago");
        let ahead = |secs: i64| ahead_words(ts(0), ts(secs * 1000));
        assert_eq!(ahead(-5), "in under a minute");
        assert_eq!(ahead(20), "in under a minute");
        assert_eq!(ahead(60), "in 1 minute");
        assert_eq!(ahead(40 * 60 - 10), "in 40 minutes");
        assert_eq!(ahead(80 * 60), "in 1 hour 20 minutes");
        assert_eq!(ahead(28 * 3600), "in 1 day 4 hours");
        assert_eq!(ahead(5 * 86_400 + 9 * 3600), "in 5 days");
        let span = |to: i64| Span {
            from: ts(50_400_000),
            to: ts(to),
        };
        assert_eq!(
            span(55_800_000).to_string(),
            "<time datetime=\"1970-01-01T14:00:00Z\" data-until=\"1970-01-01T15:30:00Z\">\
             1970-01-01 14:00 to 15:30\u{a0}UTC</time>"
        );
        assert!(
            span(86_400_000)
                .to_string()
                .contains("14:00 to 1970-01-02 00:00")
        );
        assert_eq!(
            Relative::ahead(ts(0), ts(86_400_000)).to_string(),
            "<time datetime=\"1970-01-02T00:00:00Z\" title=\"1970-01-02 00:00 UTC\" \
             data-relative=\"ahead\">in 1 day</time>"
        );
        assert!(
            Relative::past(ts(3_600_000), ts(0))
                .to_string()
                .ends_with("data-relative>an hour ago</time>")
        );
        let length = |secs: u64| length_words(Duration::from_secs(secs));
        assert_eq!(length(5), "under a minute");
        assert_eq!(length(30 * 60), "30 minutes");
        assert_eq!(length(2 * 3600), "2 hours");
        assert_eq!(length(86_400), "1 day");
        assert_eq!(length(2 * 86_400 + 4 * 3600), "2 days 4 hours");
        assert_eq!(short_percent(1.0, 2), "100%");
        assert_eq!(short_percent(0.98756, 2), "98.75%");
        assert_eq!(short_percent(0.9999999, 2), "99.99%");
        assert_eq!(short_percent(0.987, 1), "98.7%");
        assert_eq!(short_percent(0.5, 2), "50%");
        assert_eq!(ms_number(Duration::from_millis(347)), "347");
    }

    #[test]
    fn a_count_down_in_words() {
        let words = |secs: i64| soon_words(ts(0), ts(secs * 1000));
        assert_eq!(words(-60), "any moment now");
        assert_eq!(words(4), "any moment now");
        assert_eq!(words(38), "in 40 seconds");
        assert_eq!(words(55), "in 55 seconds");
        assert_eq!(words(56), "in a minute");
        assert_eq!(words(5 * 60), "in 5 minutes");
        assert_eq!(words(60 * 60), "in an hour");
        assert_eq!(words(3 * 3600), "in 3 hours");
        assert_eq!(words(24 * 3600), "in a day");
        assert_eq!(words(4 * 86_400), "in 4 days");
    }

    #[test]
    fn short_times() {
        // 2026-01-01T14:05:09Z.
        let now = ts(1_767_225_600_000 + (14 * 60 + 5) * 60_000 + 9_000);
        let before = |hours: i64| ts(now.as_unix_millis() - hours * 3_600_000);
        assert_eq!(short_time(now, before(1)), "13:05");
        assert_eq!(short_time(now, before(15)), "31 Dec 2025 23:05");
        assert_eq!(short_time(before(15), before(48)), "30 Dec 14:05");
        assert_eq!(
            ShortStamp { now, at: before(1) }.to_string(),
            "<time datetime=\"2026-01-01T13:05:09Z\" data-local=\"short\" \
             title=\"2026-01-01 13:05 UTC\">13:05</time>"
        );
    }

    #[test]
    fn uptimes() {
        assert_eq!(uptime(Uptime { checks: 0, up: 0 }), "–");
        assert_eq!(uptime(Uptime { checks: 4, up: 4 }), "100.00%");
        assert_eq!(uptime(Uptime { checks: 3, up: 2 }), "66.66%");
        assert_eq!(
            uptime(Uptime {
                checks: 100_000,
                up: 99_999
            }),
            "99.99%"
        );
    }
}
