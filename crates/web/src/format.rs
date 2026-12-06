//! Times, durations, percentages and other values as pages show them.
//!
//! Times are shown in UTC, written out here rather than with a date
//! library: the dashboard only needs dates, hours and minutes.

use std::time::Duration;

use uptimeworker_core::Timestamp;
use uptimeworker_storage::Uptime;

/// `2026-01-31 14:05 UTC`.
pub(crate) fn time(at: Timestamp) -> String {
    let (date, hour, minute) = parts(at);
    format!("{date} {hour:02}:{minute:02} UTC")
}

/// `2026-01-31`.
pub(crate) fn date(at: Timestamp) -> String {
    parts(at).0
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

/// How long before `now` something happened: `just now`, `5m ago`.
pub(crate) fn ago(now: Timestamp, at: Timestamp) -> String {
    match now.duration_since(at) {
        Some(since) if since >= Duration::from_secs(60) => format!("{} ago", duration(since)),
        _ => "just now".to_owned(),
    }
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

/// A sparkline's `points` for an SVG `viewBox="0 0 100 24"`: values scaled
/// to the box, highest at the top, with gaps skipped. `None` without at
/// least two values.
pub(crate) fn sparkline(values: &[Option<f64>]) -> Option<String> {
    let known: Vec<(usize, f64)> = values
        .iter()
        .enumerate()
        .filter_map(|(i, v)| v.map(|v| (i, v)))
        .collect();
    if known.len() < 2 || values.len() < 2 {
        return None;
    }
    let max = known.iter().map(|(_, v)| *v).fold(f64::MIN, f64::max);
    let min = known.iter().map(|(_, v)| *v).fold(f64::MAX, f64::min);
    let span = (max - min).max(1.0);
    let step = 100.0 / (values.len() - 1) as f64;
    let points: Vec<String> = known
        .iter()
        .map(|(i, v)| {
            let x = *i as f64 * step;
            let y = 22.0 - (v - min) / span * 20.0;
            format!("{x:.1},{y:.1}")
        })
        .collect();
    Some(points.join(" "))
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
        assert_eq!(ago(ts(120_000), ts(0)), "2m ago");
        assert_eq!(ago(ts(1_000), ts(0)), "just now");
        assert_eq!(millis(Duration::from_millis(250)), "250 ms");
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
    fn sparklines() {
        assert_eq!(sparkline(&[Some(1.0)]), None);
        assert_eq!(sparkline(&[None, None, Some(3.0)]), None);
        assert_eq!(
            sparkline(&[Some(10.0), None, Some(20.0)]).unwrap(),
            "0.0,22.0 100.0,2.0"
        );
    }
}
