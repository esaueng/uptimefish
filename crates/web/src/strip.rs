//! The two status graphics: a monitor's recent-checks strip and a status
//! page's row of hourly or daily squares.
//!
//! A strip is one small SVG per monitor, kept lean because the dashboard
//! draws one per row: each run of good checks uses one patterned path
//! (one rounded block per check), and only checks worth a closer look — slow,
//! failed, or run during maintenance — are separate blocks, each with a
//! `<title>` tooltip. The SVG's `aria-label` sums the strip up in words,
//! so status never depends on colour.

use std::time::Duration;

use uptimefish_core::Timestamp;
use uptimefish_storage::Uptime;

use crate::format;

/// Checks in a dashboard strip.
pub(crate) const STRIP_CHECKS: usize = 70;
/// Horizontal distance between checks, in SVG units.
const PITCH: usize = 6;
/// A good check's height, and so the strip's, in SVG units.
const HEIGHT: usize = 18;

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

/// A check with its own colour and tooltip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Mark {
    pub class: &'static str,
    pub x: usize,
    /// Where the bar starts, from the top, and its height: each kind of
    /// check has its own, so they differ by more than colour.
    pub y: usize,
    pub height: usize,
    pub title: String,
}

/// A strip, ready for `strip.html`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Strip {
    /// The `viewBox` width.
    pub width: usize,
    /// Path covering the runs of good checks, filled by the SVG pattern.
    pub runs: String,
    pub marks: Vec<Mark>,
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
/// newest is always at the same edge, even with a partial history.
pub(crate) fn strip(checks: &[StripCheck]) -> Strip {
    let checks = &checks[checks.len().saturating_sub(STRIP_CHECKS)..];
    let offset = STRIP_CHECKS - checks.len();
    let slow = slow_threshold(checks);
    let mut runs = String::new();
    let mut marks = Vec::new();
    let mut run: Option<(usize, usize)> = None;
    let (mut up, mut slow_count, mut down, mut maint) = (0, 0, 0, 0);
    let flush = |run: &mut Option<(usize, usize)>, runs: &mut String| {
        if let Some((first, last)) = run.take() {
            let x = first * PITCH;
            let length = (last - first + 1) * PITCH;
            runs.push_str(&format!("M{x} 0h{length}v{HEIGHT}H{x}Z"));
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
                    flush(&mut previous, &mut runs);
                    Some((slot, slot))
                }
            };
            continue;
        }
        flush(&mut run, &mut runs);
        let when = format::time(check.at);
        let took = format::millis(check.latency);
        let (class, y, height, title) = match check.kind {
            CheckKind::Up => {
                slow_count += 1;
                ("s-slow", 6, 12, format!("{when}: slow, {took}"))
            }
            CheckKind::Down => {
                down += 1;
                let why = check.detail.as_deref().map_or_else(String::new, |detail| {
                    format!(", {}", detail.trim_end_matches('.'))
                });
                ("s-down", 11, 7, format!("{when}: down{why}, {took}"))
            }
            CheckKind::Maintenance => {
                maint += 1;
                (
                    "s-maint",
                    6,
                    6,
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
    flush(&mut run, &mut runs);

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
    Strip {
        width: STRIP_CHECKS * PITCH,
        runs,
        marks,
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
    fn runs_of_good_checks_are_one_patterned_segment_each() {
        let mut checks = vec![check(CheckKind::Up, 100); 10];
        checks[4] = check(CheckKind::Down, 30);
        let strip = strip(&checks);
        // Right-aligned: the first check is in slot 60.
        assert_eq!(strip.runs, "M360 0h24v18H360ZM390 0h30v18H390Z");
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
        let strip = strip(&checks);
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
        let strip = strip(&[]);
        assert!(strip.empty);
        assert_eq!(strip.runs, "");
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
