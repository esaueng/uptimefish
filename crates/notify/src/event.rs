//! The event shared by every channel and the text rendered from it.

use std::fmt;
use std::time::Duration;

use serde::Serialize;
use uptimeworker_core::{Failure, MonitorId, Timestamp};
use url::Url;

/// What happened and where the recipient can find more information.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub kind: EventKind,
    pub links: Links,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventKind {
    Down {
        monitor: MonitorDetails,
        cause: Failure,
        started_at: Timestamp,
    },
    Recovered {
        monitor: MonitorDetails,
        started_at: Timestamp,
        resolved_at: Timestamp,
    },
    Test,
}

/// The caller supplies the target as safe display text for the recipient.
/// The notifier does not inspect the check type or fetch the target.
#[derive(Clone, PartialEq, Eq)]
pub struct MonitorDetails {
    pub id: MonitorId,
    pub name: String,
    pub target: String,
}

impl fmt::Debug for MonitorDetails {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MonitorDetails")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

/// Optional links. Delivery includes only absolute HTTP(S) links with no
/// user info and at most 1024 bytes each.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Links {
    pub dashboard: Option<Url>,
    pub status_page: Option<Url>,
}

impl fmt::Debug for Links {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Links")
            .field("has_dashboard", &self.dashboard.is_some())
            .field("has_status_page", &self.status_page.is_some())
            .finish()
    }
}

impl Links {
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&'static str, &str)> {
        [
            ("Dashboard", display_url(self.dashboard.as_ref())),
            ("Status page", display_url(self.status_page.as_ref())),
        ]
        .into_iter()
        .filter_map(|(label, url)| Some((label, url?)))
    }
}

impl Event {
    /// Creates an event with no optional links.
    pub fn new(kind: EventKind) -> Self {
        Self {
            kind,
            links: Links::default(),
        }
    }

    /// Time from opening to resolution for a recovery. Earlier resolution
    /// timestamps (for example, after a clock adjustment) give zero.
    pub fn outage_duration(&self) -> Option<Duration> {
        match self.kind {
            EventKind::Recovered {
                started_at,
                resolved_at,
                ..
            } => Some(resolved_at.duration_since(started_at).unwrap_or_default()),
            _ => None,
        }
    }

    pub(crate) fn text(&self) -> Text {
        match &self.kind {
            EventKind::Down { monitor, cause, .. } => Text {
                title: title("Monitor down", monitor),
                body: format!(
                    "Target: {}\nCause: {}",
                    single_line(&monitor.target, 400),
                    failure(*cause).description
                ),
            },
            EventKind::Recovered { monitor, .. } => Text {
                title: title("Monitor recovered", monitor),
                body: format!(
                    "Target: {}\nOutage duration: {}",
                    single_line(&monitor.target, 400),
                    format_duration(self.outage_duration().unwrap_or_default())
                ),
            },
            EventKind::Test => Text {
                title: "UptimeWorker test notification".into(),
                body: "Your UptimeWorker notification channel is working.".into(),
            },
        }
    }

    pub(crate) fn webhook_body(&self) -> Result<Vec<u8>, serde_json::Error> {
        let data = match &self.kind {
            EventKind::Down {
                monitor,
                cause,
                started_at,
            } => WebhookEvent::MonitorDown {
                monitor: monitor.into(),
                failure: failure(*cause),
                started_at: *started_at,
            },
            EventKind::Recovered {
                monitor,
                started_at,
                resolved_at,
            } => WebhookEvent::MonitorRecovered {
                monitor: monitor.into(),
                started_at: *started_at,
                resolved_at: *resolved_at,
                outage_duration_ms: self.outage_duration().unwrap_or_default(),
            },
            EventKind::Test => WebhookEvent::Test,
        };
        serde_json::to_vec(&WebhookPayload {
            version: 1,
            data,
            links: WebhookLinks {
                dashboard: display_url(self.links.dashboard.as_ref()),
                status_page: display_url(self.links.status_page.as_ref()),
            },
        })
    }
}

pub(crate) struct Text {
    pub title: String,
    pub body: String,
}

impl Text {
    pub fn body_with_links(&self, links: &Links, max_bytes: usize) -> String {
        let mut body = self.body.clone();
        for (label, url) in links.iter() {
            if body.len() + 3 + label.len() + url.len() <= max_bytes {
                body.push_str(&format!("\n{label}: {url}"));
            }
        }
        body
    }
}

fn title(prefix: &str, monitor: &MonitorDetails) -> String {
    format!(
        "{prefix}: {}",
        single_line(&monitor.name, 100 - prefix.len() - 2)
    )
}

fn single_line(value: &str, max_units: usize) -> String {
    let mut units = 0;
    value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take_while(|c| {
            units += c.len_utf16();
            units <= max_units
        })
        .collect()
}

fn format_duration(duration: Duration) -> String {
    let seconds = duration.as_secs();
    let hours = seconds / 3600;
    let minutes = seconds % 3600 / 60;
    let seconds = seconds % 60;
    if hours > 0 {
        format!("{hours}h {minutes}m {seconds}s")
    } else if minutes > 0 {
        format!("{minutes}m {seconds}s")
    } else if seconds > 0 {
        format!("{seconds}s")
    } else {
        format!("{}ms", duration.as_millis())
    }
}

fn display_url(url: Option<&Url>) -> Option<&str> {
    url.filter(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.as_str().len() <= 1024
    })
    .map(Url::as_str)
}

#[derive(Serialize)]
struct WebhookPayload<'a> {
    version: u8,
    #[serde(flatten)]
    data: WebhookEvent<'a>,
    links: WebhookLinks<'a>,
}

#[derive(Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum WebhookEvent<'a> {
    MonitorDown {
        monitor: WebhookMonitor<'a>,
        failure: FailureDetails,
        started_at: Timestamp,
    },
    MonitorRecovered {
        monitor: WebhookMonitor<'a>,
        started_at: Timestamp,
        resolved_at: Timestamp,
        #[serde(with = "uptimeworker_core::time::millis")]
        outage_duration_ms: Duration,
    },
    Test,
}

#[derive(Serialize)]
struct WebhookMonitor<'a> {
    id: MonitorId,
    name: &'a str,
    target: &'a str,
}

impl<'a> From<&'a MonitorDetails> for WebhookMonitor<'a> {
    fn from(monitor: &'a MonitorDetails) -> Self {
        Self {
            id: monitor.id,
            name: &monitor.name,
            target: &monitor.target,
        }
    }
}

#[derive(Serialize)]
struct WebhookLinks<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    dashboard: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status_page: Option<&'a str>,
}

#[derive(Serialize)]
struct FailureDetails {
    kind: &'static str,
    description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<u16>,
}

fn failure(cause: Failure) -> FailureDetails {
    let (kind, description) = match cause {
        Failure::Timeout => ("timeout", "The check timed out."),
        Failure::Dns => ("dns", "The host name could not be resolved."),
        Failure::DnsMismatch => (
            "dns_mismatch",
            "The DNS answer did not contain the expected records.",
        ),
        Failure::Connect => (
            "connect",
            "The connection could not be established or was lost.",
        ),
        Failure::Tls => (
            "tls",
            "The TLS connection or certificate validation failed.",
        ),
        Failure::TlsExpiringSoon => (
            "tls_expiring_soon",
            "The TLS certificate expires within the configured number of days.",
        ),
        Failure::HeartbeatOverdue => (
            "heartbeat_overdue",
            "No heartbeat ping arrived before the deadline.",
        ),
        Failure::Protocol => ("protocol", "The target sent an invalid response."),
        Failure::BlockedAddress => ("blocked_address", "The destination address is not allowed."),
        Failure::Redirect => ("redirect", "The redirect could not be followed."),
        Failure::Status { code } => {
            return FailureDetails {
                kind: "status",
                description: format!("The target returned HTTP {code}."),
                code: Some(code),
            };
        }
        Failure::BodyTooLarge => ("body_too_large", "The response exceeded the size limit."),
        Failure::Keyword => ("keyword", "The response did not meet the keyword rule."),
        Failure::InvalidJson => ("invalid_json", "The response was not valid JSON."),
        Failure::JsonMissing => ("json_missing", "The expected JSON value was missing."),
        Failure::JsonMismatch => (
            "json_mismatch",
            "The JSON value differed from the expected value.",
        ),
        _ => ("unknown", "The check failed."),
    };
    FailureDetails {
        kind,
        description: description.into(),
        code: None,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn monitor() -> MonitorDetails {
        MonitorDetails {
            id: MonitorId(9),
            name: "Example".into(),
            target: "example.com".into(),
        }
    }

    #[test]
    fn newer_failure_kinds_have_stable_names() {
        for (cause, kind) in [
            (Failure::DnsMismatch, "dns_mismatch"),
            (Failure::TlsExpiringSoon, "tls_expiring_soon"),
            (Failure::HeartbeatOverdue, "heartbeat_overdue"),
        ] {
            let event = Event::new(EventKind::Down {
                monitor: monitor(),
                cause,
                started_at: Timestamp::EPOCH,
            });
            let payload: Value = serde_json::from_slice(&event.webhook_body().unwrap()).unwrap();
            assert_eq!(payload["failure"]["kind"], kind);
            assert!(!event.text().body.contains("The check failed."));
        }
    }

    #[test]
    fn webhook_incident_payloads_use_stable_field_names_and_milliseconds() {
        let started_at = Timestamp::from_unix_millis(1010);
        let resolved_at = Timestamp::from_unix_millis(2050);
        let mut event = Event::new(EventKind::Down {
            monitor: monitor(),
            cause: Failure::Status { code: 503 },
            started_at,
        });
        event.links.status_page = Some("https://status.example.com/".parse().unwrap());
        let payload: Value = serde_json::from_slice(&event.webhook_body().unwrap()).unwrap();
        assert_eq!(
            payload,
            json!({
                "version": 1, "event": "monitor_down", "monitor": {"id": 9, "name": "Example", "target": "example.com"},
                "failure": {"kind": "status", "description": "The target returned HTTP 503.", "code": 503},
                "started_at": 1010, "links": {"status_page": "https://status.example.com/"},
            })
        );
        let event = Event::new(EventKind::Recovered {
            monitor: monitor(),
            started_at,
            resolved_at,
        });
        let payload: Value = serde_json::from_slice(&event.webhook_body().unwrap()).unwrap();
        assert_eq!(
            payload,
            json!({
                "version": 1, "event": "monitor_recovered", "monitor": {"id": 9, "name": "Example", "target": "example.com"},
                "started_at": 1010, "resolved_at": 2050, "outage_duration_ms": 1040, "links": {},
            })
        );
    }
}
