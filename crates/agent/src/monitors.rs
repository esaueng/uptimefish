//! Which of the monitors the server sent the agent will run.
//!
//! The server decides what to check, but the agent does not take its word
//! that each monitor is sound: every one is validated as storage would,
//! passive kinds are refused, and the list is capped. What a check may
//! connect to is a separate matter, decided by the local address policy
//! when it runs.

use std::collections::HashSet;
use std::fmt;

use uptimefish_core::{Monitor, MonitorId, ValidationError};

/// Most monitors one agent runs. The rest of a longer list are refused.
pub const MAX_MONITORS: usize = 2000;

/// Why a monitor from the server is not run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Refusal {
    Invalid(ValidationError),
    /// Heartbeats are pushed to the server by the monitored job; there is
    /// nothing for an agent to probe.
    Passive,
    /// The server sends only unpaused monitors; a paused one is skipped.
    Paused,
    /// The id appeared earlier in the list.
    Duplicate,
    /// Beyond [`MAX_MONITORS`].
    OverLimit,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::Invalid(error) => write!(f, "invalid: {error}"),
            Refusal::Passive => f.write_str("heartbeat monitors cannot run on an agent"),
            Refusal::Paused => f.write_str("paused"),
            Refusal::Duplicate => f.write_str("listed twice"),
            Refusal::OverLimit => write!(f, "over the limit of {MAX_MONITORS} monitors"),
        }
    }
}

/// The monitors to run, and those refused.
#[derive(Debug, Default)]
pub(crate) struct Accepted {
    pub monitors: Vec<Monitor>,
    pub refused: Vec<(MonitorId, Refusal)>,
}

/// Sorts out the server's list. The first [`MAX_MONITORS`] sound monitors,
/// in the server's order, are run.
pub(crate) fn accept(monitors: Vec<Monitor>) -> Accepted {
    let mut accepted = Accepted::default();
    let mut seen = HashSet::new();
    for monitor in monitors {
        let refusal = if !seen.insert(monitor.id) {
            Some(Refusal::Duplicate)
        } else if !monitor.check.is_active() {
            Some(Refusal::Passive)
        } else if let Err(error) = monitor.validate() {
            Some(Refusal::Invalid(error))
        } else if monitor.paused {
            Some(Refusal::Paused)
        } else if accepted.monitors.len() >= MAX_MONITORS {
            Some(Refusal::OverLimit)
        } else {
            None
        };
        match refusal {
            Some(refusal) => accepted.refused.push((monitor.id, refusal)),
            None => accepted.monitors.push(monitor),
        }
    }
    accepted
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;
    use std::time::Duration;

    use uptimefish_core::{Check, HeartbeatCheck, Interval, TcpCheck};

    use super::*;

    fn tcp(id: u64, host: &str) -> Monitor {
        Monitor {
            id: MonitorId(id),
            name: format!("m{id}"),
            check: Check::Tcp(TcpCheck {
                host: host.into(),
                port: 80,
            }),
            interval: Interval::from_secs(60).unwrap(),
            timeout: Duration::from_secs(5),
            failure_threshold: NonZeroU32::MIN,
            paused: false,
        }
    }

    #[test]
    fn sound_monitors_are_kept_in_order() {
        let accepted = accept(vec![tcp(3, "10.0.0.1"), tcp(1, "nas.lan")]);
        let ids: Vec<u64> = accepted.monitors.iter().map(|m| m.id.0).collect();
        assert_eq!(ids, [3, 1]);
        assert!(accepted.refused.is_empty());
    }

    #[test]
    fn unsound_passive_paused_and_repeated_monitors_are_refused() {
        let mut heartbeat = tcp(2, "x");
        heartbeat.check = Check::Heartbeat(HeartbeatCheck {
            grace: Duration::from_secs(60),
        });
        let mut bad_host = tcp(3, "not a host");
        bad_host.name = "bad".into();
        let mut slow = tcp(4, "10.0.0.1");
        slow.timeout = Duration::from_secs(600);
        let mut paused = tcp(5, "10.0.0.1");
        paused.paused = true;
        let mut nameless = tcp(6, "10.0.0.1");
        nameless.name = " ".into();
        let accepted = accept(vec![
            tcp(1, "10.0.0.1"),
            heartbeat,
            bad_host,
            slow,
            paused,
            nameless,
            tcp(1, "10.0.0.2"),
        ]);
        assert_eq!(accepted.monitors, vec![tcp(1, "10.0.0.1")]);
        assert_eq!(
            accepted.refused,
            vec![
                (MonitorId(2), Refusal::Passive),
                (MonitorId(3), Refusal::Invalid(ValidationError::InvalidHost)),
                (
                    MonitorId(4),
                    Refusal::Invalid(ValidationError::TimeoutOutOfRange)
                ),
                (MonitorId(5), Refusal::Paused),
                (MonitorId(6), Refusal::Invalid(ValidationError::EmptyName)),
                (MonitorId(1), Refusal::Duplicate),
            ]
        );
        assert!(Refusal::Passive.to_string().contains("heartbeat"));
    }

    #[test]
    fn the_list_is_capped() {
        let list = (0..MAX_MONITORS as u64 + 5)
            .map(|id| tcp(id, "10.0.0.1"))
            .collect();
        let accepted = accept(list);
        assert_eq!(accepted.monitors.len(), MAX_MONITORS);
        assert_eq!(accepted.refused.len(), 5);
        assert!(
            accepted
                .refused
                .iter()
                .all(|(_, why)| *why == Refusal::OverLimit)
        );
    }
}
