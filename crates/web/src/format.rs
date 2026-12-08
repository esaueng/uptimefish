//! Times, durations, percentages and other values as pages show them.
//!
//! Times are shown in UTC, written out here rather than with a date
//! library: the dashboard only needs dates, hours and minutes.

use std::time::Duration;

use uptimefish_core::Timestamp;
use uptimefish_storage::Uptime;

/// `2026-01-31 14:05 UTC`.
pub(crate) fn time(at: Timestamp) -> String {
    let (date, hour, minute) = parts(at);
    format!("{date} {hour:02}:{minute:02} UTC")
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
    const MINUTE: f64 = 60.0;
    const HOUR: f64 = 3600.0;
    const DAY: f64 = 86_400.0;
    let seconds = now.duration_since(at).unwrap_or_default().as_secs_f64();
    let unit = |size: f64, one: &str, many: &str| {
        let n = (seconds / size).round();
        if n <= 1.0 {
            one.to_owned()
        } else {
            format!("{n} {many}")
        }
    };
    if seconds < 45.0 {
        "just now".to_owned()
    } else if seconds < 45.0 * MINUTE {
        unit(MINUTE, "a minute ago", "minutes ago")
    } else if seconds < 22.0 * HOUR {
        unit(HOUR, "an hour ago", "hours ago")
    } else {
        unit(DAY, "a day ago", "days ago")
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

/// How full an uptime card's water is, in tenths (2 to 9), or `None` with
/// no checks. Decoration for the fish look: 90% uptime or less is the
/// lowest level and 100% the highest, so the level shows small changes
/// near the top. The number on the card stays the content.
pub(crate) fn water_level(uptime: Uptime) -> Option<u8> {
    let ratio = uptime.ratio()?;
    let fill = ((ratio - 0.9) / 0.1).clamp(0.0, 1.0);
    // 2.0 to 9.0 after clamping, so the cast is exact.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let level = (2.0 + 7.0 * fill).round() as u8;
    Some(level)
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
        assert_eq!(words(50 * 60), "an hour ago");
        assert_eq!(words(12 * 3600), "12 hours ago");
        assert_eq!(words(23 * 3600), "a day ago");
        assert_eq!(words(4 * 86_400), "4 days ago");
        assert_eq!(short_percent(1.0, 2), "100%");
        assert_eq!(short_percent(0.98756, 2), "98.75%");
        assert_eq!(short_percent(0.9999999, 2), "99.99%");
        assert_eq!(short_percent(0.987, 1), "98.7%");
        assert_eq!(short_percent(0.5, 2), "50%");
        assert_eq!(ms_number(Duration::from_millis(347)), "347");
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

    #[test]
    fn water_levels() {
        let level = |checks, up| water_level(Uptime { checks, up });
        assert_eq!(level(0, 0), None);
        assert_eq!(level(10, 10), Some(9));
        assert_eq!(level(1000, 999), Some(9));
        assert_eq!(level(100, 97), Some(7));
        assert_eq!(level(100, 96), Some(6));
        assert_eq!(level(10, 9), Some(2));
        assert_eq!(level(10, 0), Some(2));
    }
}
