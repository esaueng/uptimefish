//! Usage limits.
//!
//! A self-hosted install runs [`Limits::UNLIMITED`]. A hosting platform maps
//! each of its plans to a `Limits` value; the plan catalogue itself lives with
//! the platform, not here.

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::monitor::Monitor;
use crate::schedule::Interval;

/// What an account may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    /// Most monitors, or `None` for no limit.
    pub max_monitors: Option<u32>,
    /// Shortest interval allowed.
    pub min_interval: Interval,
    /// Most alert emails per calendar month, or `None` for no limit. Push and
    /// webhook alerts are not counted.
    pub monthly_alert_emails: Option<u32>,
    /// Most push agents, or `None` for no limit.
    #[serde(default)]
    pub max_agents: Option<u32>,
    /// Most confirmed email subscribers across all of the account's status
    /// pages, or `None` for no limit. Subscribers waiting to confirm are not
    /// counted, so sign-ups nobody confirms cannot fill the allowance.
    #[serde(default)]
    pub max_subscribers: Option<u32>,
}

/// A change that would exceed the limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum LimitError {
    #[error("the monitor limit of {max} is reached")]
    TooManyMonitors { max: u32 },
    #[error("the interval must be at least {min}")]
    IntervalTooShort { min: Interval },
    #[error("the agent limit of {max} is reached")]
    TooManyAgents { max: u32 },
    #[error("the subscriber limit of {max} is reached")]
    TooManySubscribers { max: u32 },
}

impl Limits {
    /// No caps beyond the global interval floor.
    pub const UNLIMITED: Self = Self {
        max_monitors: None,
        min_interval: Interval::MIN,
        monthly_alert_emails: None,
        max_agents: None,
        max_subscribers: None,
    };

    /// Whether `monitor` may be added to an account that has `existing` other monitors.
    pub fn allow_new(&self, monitor: &Monitor, existing: u32) -> Result<(), LimitError> {
        if let Some(max) = self.max_monitors
            && existing >= max
        {
            return Err(LimitError::TooManyMonitors { max });
        }
        self.allow_settings(monitor)
    }

    /// Whether an existing monitor may take these settings.
    pub fn allow_settings(&self, monitor: &Monitor) -> Result<(), LimitError> {
        if monitor.interval < self.min_interval {
            return Err(LimitError::IntervalTooShort {
                min: self.min_interval,
            });
        }
        Ok(())
    }

    /// Whether an account that has `existing` agents may add another.
    pub fn allow_new_agent(&self, existing: u32) -> Result<(), LimitError> {
        match self.max_agents {
            Some(max) if existing >= max => Err(LimitError::TooManyAgents { max }),
            _ => Ok(()),
        }
    }

    /// Whether an account that has `existing` confirmed subscribers may
    /// take another.
    pub fn allow_new_subscriber(&self, existing: u32) -> Result<(), LimitError> {
        match self.max_subscribers {
            Some(max) if existing >= max => Err(LimitError::TooManySubscribers { max }),
            _ => Ok(()),
        }
    }

    /// Whether another alert email may go out this month after `sent` so far.
    pub fn allow_alert_email(&self, sent: u32) -> bool {
        self.monthly_alert_emails.is_none_or(|max| sent < max)
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;
    use std::time::Duration;

    use url::Url;

    use super::*;
    use crate::id::MonitorId;
    use crate::monitor::{Check, HttpCheck};

    fn monitor(interval_secs: u32) -> Monitor {
        Monitor {
            id: MonitorId(1),
            name: "m".into(),
            check: Check::Http(HttpCheck::get(Url::parse("https://example.com").unwrap())),
            interval: Interval::from_secs(interval_secs).unwrap(),
            timeout: Duration::from_secs(10),
            failure_threshold: NonZeroU32::MIN,
            paused: false,
        }
    }

    #[test]
    fn limited_account() {
        let limits = Limits {
            max_monitors: Some(50),
            min_interval: Interval::from_secs(180).unwrap(),
            monthly_alert_emails: Some(100),
            max_agents: Some(2),
            max_subscribers: Some(100),
        };
        assert_eq!(limits.allow_new(&monitor(180), 49), Ok(()));
        assert_eq!(
            limits.allow_new(&monitor(180), 50),
            Err(LimitError::TooManyMonitors { max: 50 })
        );
        assert_eq!(
            limits.allow_settings(&monitor(60)),
            Err(LimitError::IntervalTooShort {
                min: Interval::from_secs(180).unwrap()
            })
        );
        assert_eq!(limits.allow_new_agent(1), Ok(()));
        assert_eq!(
            limits.allow_new_agent(2),
            Err(LimitError::TooManyAgents { max: 2 })
        );
        assert_eq!(limits.allow_new_subscriber(99), Ok(()));
        assert_eq!(
            limits.allow_new_subscriber(100),
            Err(LimitError::TooManySubscribers { max: 100 })
        );
        assert!(limits.allow_alert_email(99));
        assert!(!limits.allow_alert_email(100));
    }

    #[test]
    fn unlimited_account() {
        assert_eq!(Limits::UNLIMITED.allow_new(&monitor(20), u32::MAX), Ok(()));
        assert!(Limits::UNLIMITED.allow_alert_email(u32::MAX));
        assert_eq!(Limits::UNLIMITED.max_agents, None);
        assert_eq!(Limits::UNLIMITED.allow_new_agent(u32::MAX), Ok(()));
        assert_eq!(Limits::UNLIMITED.allow_new_subscriber(u32::MAX), Ok(()));
    }

    #[test]
    fn older_configs_without_a_subscriber_limit_still_load() {
        let json = r#"{"max_monitors":null,"min_interval":300,"monthly_alert_emails":null}"#;
        let limits: Limits = serde_json::from_str(json).unwrap();
        assert_eq!(limits.max_subscribers, None);
    }
}
