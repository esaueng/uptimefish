//! The two status graphics: a monitor's recent-checks strip and a status
//! page's row of hourly or daily squares.
//!
//! A strip is one small SVG per monitor, kept lean because the dashboard
//! draws one per row: every run of good checks is a single dashed line
//! (one dash per check), and only checks worth a closer look — slow,
//! failed, or run during maintenance — are separate bars, each with a
//! `<title>` tooltip. The SVG's `aria-label` sums the strip up in words,
//! so status never depends on colour.

use std::time::Duration;

use uptimeworker_core::Timestamp;
use uptimeworker_storage::Uptime;

use crate::format;

/// Checks in a dashboard strip.
pub(crate) const STRIP_CHECKS: usize = 70;
/// Horizontal distance between checks, in SVG units.
const PITCH: usize = 6;
/// Width of a dot or bar.
const MARK: usize = 3;

/// How one check went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CheckKind {
    Up,
    Down,
    /// Run during a maintenance window: shown, but not counted.
    Maintenance,
}

/// One check in a strip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StripCheck {
    pub at: Timestamp,
    pub kind: CheckKind,
    pub latency: Duration,
    /// Why it failed, when known, such as "HTTP 503".
    pub detail: Option<String>,
}

/// A bar that stands out from the dots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Mark {
    pub class: &'static str,
    pub x: usize,
    pub y: usize,
    pub height: usize,
    pub title: String,
}

/// A strip, ready for `strip.html`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Strip {
    /// The `viewBox` width.
    pub width: usize,
    /// `d` of the dashed path that draws every good check.
    pub dots: String,
    pub marks: Vec<Mark>,
    /// The current status's class for the end dot, such as `up`.
    pub now: &'static str,
    /// Where the end dot sits.
    pub now_x: usize,
    /// The strip in words.
    pub label: String,
    pub empty: bool,
}

/// Whether an up check was slow: well above the strip's usual response
/// time, at least three times the median and 300 ms more.
fn slow_threshold(checks: &[StripCheck]) -> Option<Duration> {
    let mut up: Vec<Duration> = checks
        .iter()
        .filter(|check| check.kind == CheckKind::Up)
        .map(|check| check.latency)
        .collect();
    if up.len() < 5 {
        return None;
    }
    up.sort_unstable();
    let median = up[up.len() / 2];
    Some((median * 3).max(median + Duration::from_millis(300)))
}

/// Draws up to [`STRIP_CHECKS`] checks, oldest first, right-aligned so the
/// newest is next to the status dot. `now` is the monitor's status class
/// (`up`, `down`, `pending`, `paused` or `maint`).
pub(crate) fn strip(checks: &[StripCheck], now: &'static str) -> Strip {
    let checks = &checks[checks.len().saturating_sub(STRIP_CHECKS)..];
    let offset = STRIP_CHECKS - checks.len();
    let slow = slow_threshold(checks);
    let mut dots = String::new();
    let mut marks = Vec::new();
    let mut run: Option<(usize, usize)> = None;
    let (mut up, mut slow_count, mut down, mut maint) = (0, 0, 0, 0);
    let flush = |run: &mut Option<(usize, usize)>, dots: &mut String| {
        if let Some((first, last)) = run.take() {
            let x = first * PITCH;
            let length = (last - first) * PITCH + MARK;
            dots.push_str(&format!("M{x} 8.5h{length}"));
        }
    };
    for (i, check) in checks.iter().enumerate() {
        let slot = offset + i;
        let is_slow =
            check.kind == CheckKind::Up && slow.is_some_and(|limit| check.latency > limit);
        if check.kind == CheckKind::Up && !is_slow {
            up += 1;
            run = match run {
                Some((first, last)) if last + 1 == slot => Some((first, slot)),
                other => {
                    let mut previous = other;
                    flush(&mut previous, &mut dots);
                    Some((slot, slot))
                }
            };
            continue;
        }
        flush(&mut run, &mut dots);
        let when = format::time(check.at);
        let took = format::millis(check.latency);
        let (class, y, height, title) = match check.kind {
            CheckKind::Up => {
                slow_count += 1;
                ("s-slow", 4, 9, format!("{when}: slow, {took}"))
            }
            CheckKind::Down => {
                down += 1;
                let why = check.detail.as_deref().map_or_else(String::new, |detail| {
                    format!(", {}", detail.trim_end_matches('.'))
                });
                ("s-down", 1, 15, format!("{when}: down{why}, {took}"))
            }
            CheckKind::Maintenance => {
                maint += 1;
                (
                    "s-maint",
                    4,
                    9,
                    format!("{when}: during maintenance, {took}"),
                )
            }
        };
        marks.push(Mark {
            class,
            x: slot * PITCH,
            y,
            height,
            title,
        });
    }
    flush(&mut run, &mut dots);

    let mut parts = vec![format!("{up} up")];
    if slow_count > 0 {
        parts.push(format!("{slow_count} slow"));
    }
    if down > 0 {
        parts.push(format!("{down} down"));
    }
    if maint > 0 {
        parts.push(format!("{maint} during maintenance"));
    }
    let label = if checks.is_empty() {
        "No checks yet".to_owned()
    } else {
        format!(
            "Last {} {}: {}",
            checks.len(),
            if checks.len() == 1 { "check" } else { "checks" },
            parts.join(", ")
        )
    };
    let now_x = STRIP_CHECKS * PITCH + 2;
    Strip {
        width: now_x + 6,
        dots,
        marks,
        now,
        now_x: now_x + 2,
        label,
        empty: checks.is_empty(),
    }
}

/// One square on a status page: an hour or a day.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Square {
    /// `q-up`, `q-partial`, `q-down`, `q-maint` or `q-none`.
    pub class: &'static str,
    /// What it shows, such as "14:00–15:00 UTC: 2 failed of 60".
    pub label: String,
}

/// A square for the period `label` (such as "14:00–15:00 UTC"), from its
/// checks outside maintenance and the number during it.
pub(crate) fn square(period: &str, uptime: Uptime, maintenance: u64) -> Square {
    let failed = uptime.checks.saturating_sub(uptime.up);
    let (class, what) = if uptime.checks == 0 {
        if maintenance > 0 {
            ("q-maint", "maintenance".to_owned())
        } else {
            ("q-none", "no data".to_owned())
        }
    } else if failed == 0 {
        ("q-up", format!("all {} checks up", uptime.checks))
    } else if uptime.up == 0 {
        ("q-down", format!("all {} checks failed", uptime.checks))
    } else {
        ("q-partial", format!("{failed} failed of {}", uptime.checks))
    };
    let what = if maintenance > 0 && uptime.checks > 0 {
        format!("{what}, plus {maintenance} during maintenance")
    } else {
        what
    };
    Square {
        class,
        label: format!("{period}: {what}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(kind: CheckKind, ms: u64) -> StripCheck {
        StripCheck {
            at: Timestamp::EPOCH,
            kind,
            latency: Duration::from_millis(ms),
            detail: (kind == CheckKind::Down).then(|| "HTTP 503".to_owned()),
        }
    }

    #[test]
    fn runs_of_good_checks_are_one_dashed_segment_each() {
        let mut checks = vec![check(CheckKind::Up, 100); 10];
        checks[4] = check(CheckKind::Down, 30);
        let strip = strip(&checks, "up");
        // Right-aligned: the first check is in slot 60.
        assert_eq!(strip.dots, "M360 8.5h21M390 8.5h27");
        assert_eq!(strip.marks.len(), 1);
        assert_eq!(strip.marks[0].class, "s-down");
        assert_eq!(strip.marks[0].x, 64 * 6);
        assert!(strip.marks[0].title.contains("down, HTTP 503, 30 ms"));
        assert_eq!(strip.label, "Last 10 checks: 9 up, 1 down");
        assert!(!strip.empty);
    }

    #[test]
    fn slow_and_maintenance_checks_stand_out() {
        let mut checks = vec![check(CheckKind::Up, 100); 80];
        checks[79] = check(CheckKind::Up, 2_000);
        checks[78] = check(CheckKind::Maintenance, 100);
        let strip = strip(&checks, "maint");
        assert_eq!(strip.marks.len(), 2);
        assert_eq!(strip.marks[1].class, "s-slow");
        assert_eq!(strip.marks[1].x, 69 * 6);
        assert_eq!(
            strip.label,
            "Last 70 checks: 68 up, 1 slow, 1 during maintenance"
        );
    }

    #[test]
    fn empty_strips() {
        let strip = strip(&[], "pending");
        assert!(strip.empty);
        assert_eq!(strip.dots, "");
        assert_eq!(strip.label, "No checks yet");
    }

    #[test]
    fn squares() {
        let up = |checks, up| Uptime { checks, up };
        assert_eq!(square("p", up(0, 0), 0).class, "q-none");
        assert_eq!(square("p", up(0, 0), 4).class, "q-maint");
        assert_eq!(square("p", up(60, 60), 0).class, "q-up");
        assert_eq!(square("p", up(60, 0), 0).class, "q-down");
        let partial = square("14:00–15:00 UTC", up(60, 58), 0);
        assert_eq!(partial.class, "q-partial");
        assert_eq!(partial.label, "14:00–15:00 UTC: 2 failed of 60");
    }
}
