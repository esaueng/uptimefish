//! Sending alerts to a monitor's channels.
//!
//! Each channel is delivered by its own task, with retries, so a slow or
//! failing destination never holds up checks or other channels. Alerts for
//! one monitor reach each channel in order: a channel still retrying "down"
//! gets "recovered" only after it. Every
//! attempt goes in the delivery log, which also gives the monthly email
//! count for [`Limits::monthly_alert_emails`](uptimeworker_core::Limits::monthly_alert_emails).

use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::Instrument;
use uptimeworker_core::MonitorId;
use uptimeworker_core::{Check, DnsRecordType, Failure, Timestamp};
use uptimeworker_notify::{ChannelConfig, DeliveryError, Event, EventKind, Links, MonitorDetails};
use uptimeworker_storage::{AccountId, Channel, ChannelId, IncidentId, MonitorRecord, NewDelivery};
use url::Url;

use crate::clock::Clock;
use crate::config::EngineConfig;
use crate::handle::Counters;
use crate::lanes::Lanes;
use crate::ports::Notifier;
use crate::retry::{RetryPolicy, jitter};
use crate::store::Store;

/// Delivery log code for an email skipped by the monthly limit.
pub(crate) const EMAIL_LIMIT: &str = "email_limit";
/// Delivery log code for a channel whose stored settings do not parse.
pub(crate) const INVALID_CONFIG: &str = "invalid_config";

/// An alert for one monitor's channels.
#[derive(Debug, Clone)]
pub(crate) struct Alert {
    pub account: AccountId,
    pub monitor: MonitorDetails,
    pub incident: Option<IncidentId>,
    pub kind: AlertKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AlertKind {
    Down {
        cause: Failure,
        started_at: Timestamp,
    },
    Recovered {
        started_at: Timestamp,
        resolved_at: Timestamp,
    },
}

impl AlertKind {
    /// The event name in the delivery log.
    pub fn name(self) -> &'static str {
        match self {
            AlertKind::Down { .. } => "down",
            AlertKind::Recovered { .. } => "recovered",
        }
    }
}

impl Alert {
    pub fn new(record: &MonitorRecord, incident: Option<IncidentId>, kind: AlertKind) -> Self {
        let monitor = &record.monitor;
        Self {
            account: record.account,
            monitor: MonitorDetails {
                id: monitor.id,
                name: monitor.name.clone(),
                target: target(&monitor.check),
            },
            incident,
            kind,
        }
    }
}

/// What the alert says about where the monitor points. Query strings and
/// fragments are left out of URLs, since they often hold tokens.
fn target(check: &Check) -> String {
    fn endpoint(host: &str, port: u16) -> String {
        if host.contains(':') {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        }
    }
    match check {
        Check::Http(http) | Check::Keyword { http, .. } | Check::Json { http, .. } => {
            let mut url: Url = http.url.clone();
            url.set_query(None);
            url.set_fragment(None);
            url.into()
        }
        Check::Tcp(tcp) => endpoint(&tcp.host, tcp.port),
        Check::Tls(tls) => endpoint(&tls.host, tls.port),
        Check::Dns(dns) => {
            let kind = match dns.record_type {
                DnsRecordType::A => "A",
                DnsRecordType::Aaaa => "AAAA",
                DnsRecordType::Cname => "CNAME",
                DnsRecordType::Mx => "MX",
                DnsRecordType::Txt => "TXT",
                DnsRecordType::Ns => "NS",
            };
            format!("{} {kind}", dns.name)
        }
        Check::Heartbeat(_) => "heartbeat".to_owned(),
    }
}

/// Fans alerts out to channels and tracks the delivery tasks for shutdown.
pub(crate) struct Alerts {
    store: Arc<dyn Store>,
    notifier: Arc<dyn Notifier>,
    clock: Arc<dyn Clock>,
    config: EngineConfig,
    counters: Arc<Counters>,
    tasks: TaskTracker,
    /// Cancelled when shutdown gives up on pending deliveries.
    abandon: CancellationToken,
    /// Email deliveries started but not yet in the log, per account, so
    /// concurrent alerts cannot all pass the limit check.
    pending_emails: Mutex<HashMap<AccountId, u32>>,
    /// Orders each monitor's alerts while their channels are looked up.
    monitor_lanes: Arc<Lanes<MonitorId>>,
    /// Orders deliveries to each channel of each monitor.
    channel_lanes: Arc<Lanes<(MonitorId, ChannelId)>>,
}

impl Alerts {
    pub fn new(
        store: Arc<dyn Store>,
        notifier: Arc<dyn Notifier>,
        clock: Arc<dyn Clock>,
        config: EngineConfig,
        counters: Arc<Counters>,
    ) -> Self {
        Self {
            store,
            notifier,
            clock,
            config,
            counters,
            tasks: TaskTracker::new(),
            abandon: CancellationToken::new(),
            pending_emails: Mutex::new(HashMap::new()),
            monitor_lanes: Arc::new(Lanes::new()),
            channel_lanes: Arc::new(Lanes::new()),
        }
    }

    /// Sends `alert` in the background.
    pub fn dispatch(self: &Arc<Self>, alert: Alert) {
        let span = tracing::info_span!(
            "alert",
            monitor = %alert.monitor.id,
            incident = ?alert.incident.map(|id| id.get()),
            event = alert.kind.name(),
        );
        let this = self.clone();
        let monitor = alert.monitor.id;
        let job = Box::pin(async move { this.fan_out(alert).await }.instrument(span));
        self.monitor_lanes
            .push(monitor, job, &self.tasks, &self.abandon);
    }

    /// Waits for pending deliveries until `deadline`, then drops the rest.
    pub async fn shut_down(&self, deadline: Instant) {
        self.tasks.close();
        if tokio::time::timeout_at(deadline, self.tasks.wait())
            .await
            .is_err()
        {
            tracing::warn!(
                pending = self.tasks.len(),
                "notifications still pending at the shutdown deadline; dropping them"
            );
            self.abandon.cancel();
            self.tasks.wait().await;
        }
    }

    /// Looks up the monitor's channels and queues a delivery to each. Runs
    /// in the monitor's lane, so deliveries are queued in alert order.
    async fn fan_out(self: &Arc<Self>, alert: Alert) {
        let Some(channels) = self.channels(&alert).await else {
            Counters::add(&self.counters.notification_failures, 1);
            return;
        };
        let event = Arc::new(self.event(&alert));
        let alert = Arc::new(alert);
        for channel in channels.into_iter().filter(|c| c.enabled) {
            let span = tracing::info_span!("delivery", channel = %channel.id, kind = %channel.kind);
            let key = (alert.monitor.id, channel.id);
            let (this, alert, event) = (self.clone(), alert.clone(), event.clone());
            let job = Box::pin(
                async move { this.deliver(&channel, &alert, &event).await }.instrument(span),
            );
            self.channel_lanes
                .push(key, job, &self.tasks, &self.abandon);
        }
    }

    /// The monitor's channels, retrying a storage failure as a delivery
    /// would be retried, since the alert exists only in memory.
    async fn channels(&self, alert: &Alert) -> Option<Vec<Channel>> {
        let mut attempt = 1;
        loop {
            match self
                .store
                .monitor_channels(alert.account, alert.monitor.id)
                .await
            {
                Ok(channels) => return Some(channels),
                Err(error) if attempt < self.config.retry.max_attempts => {
                    let delay = self.config.retry.backoff(attempt, jitter());
                    tracing::warn!(%error, attempt, ?delay, "could not load the monitor's channels; will retry");
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                }
                Err(error) => {
                    tracing::error!(%error, attempt, "could not load the monitor's channels; alert dropped");
                    return None;
                }
            }
        }
    }

    pub(crate) fn event(&self, alert: &Alert) -> Event {
        let kind = match alert.kind {
            AlertKind::Down { cause, started_at } => EventKind::Down {
                monitor: alert.monitor.clone(),
                cause,
                started_at,
            },
            AlertKind::Recovered {
                started_at,
                resolved_at,
            } => EventKind::Recovered {
                monitor: alert.monitor.clone(),
                started_at,
                resolved_at,
            },
        };
        Event {
            kind,
            links: Links {
                dashboard: self.config.monitor_link(alert.monitor.id.get()),
                status_page: None,
            },
        }
    }

    /// Delivers to one channel, retrying as the policy allows.
    async fn deliver(&self, channel: &Channel, alert: &Alert, event: &Event) {
        let config = match serde_json::from_value::<ChannelConfig>(channel.config.expose().clone())
        {
            Ok(config) => config,
            Err(_) => {
                // The parse error could quote the settings, so it is not logged.
                tracing::warn!("channel settings are invalid; skipping");
                self.log(channel, alert, false, Some(INVALID_CONFIG)).await;
                Counters::add(&self.counters.notification_failures, 1);
                return;
            }
        };
        let email = matches!(config, ChannelConfig::Email { .. });
        if email && !self.reserve_email(alert.account).await {
            tracing::warn!("monthly alert email limit reached; skipping");
            self.log(channel, alert, false, Some(EMAIL_LIMIT)).await;
            Counters::add(&self.counters.notification_failures, 1);
            return;
        }
        let retry: RetryPolicy = self.config.retry;
        let mut attempt = 1;
        loop {
            let result = tokio::time::timeout(
                self.config.notification_timeout,
                self.notifier.send(&config, event),
            )
            .await
            .unwrap_or(Err(DeliveryError::Timeout));
            self.log(
                channel,
                alert,
                result.is_ok(),
                result.err().map(|e| e.code()),
            )
            .await;
            let error = match result {
                Ok(()) => {
                    tracing::info!(attempt, "notification delivered");
                    Counters::add(&self.counters.notifications_sent, 1);
                    break;
                }
                Err(error) => error,
            };
            match retry.delay_after(attempt, error, jitter()) {
                Some(delay) => {
                    tracing::info!(
                        attempt,
                        code = error.code(),
                        ?delay,
                        "delivery failed; will retry"
                    );
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                }
                None => {
                    tracing::warn!(attempt, code = error.code(), "delivery failed; giving up");
                    Counters::add(&self.counters.notification_failures, 1);
                    break;
                }
            }
        }
        if email {
            self.release_email(alert.account).await;
        }
    }

    /// Whether another alert email may go out for `account`. When it may and
    /// the account has a limit, holds a place until [`Self::release_email`].
    async fn reserve_email(&self, account: AccountId) -> bool {
        let limits = self.config.limits.limits(account).await;
        if limits.monthly_alert_emails.is_none() {
            return true;
        }
        let mut pending = self.pending_emails.lock().await;
        let sent = match self.store.monthly_emails(account, self.clock.now()).await {
            Ok(sent) => sent,
            Err(error) => {
                // An alert matters more than a quota; send it and say so.
                tracing::warn!(%error, "could not count this month's alert emails; sending anyway");
                0
            }
        };
        let held = pending.get(&account).copied().unwrap_or(0);
        if !limits.allow_alert_email(sent.saturating_add(held)) {
            return false;
        }
        *pending.entry(account).or_default() += 1;
        true
    }

    async fn release_email(&self, account: AccountId) {
        let mut pending = self.pending_emails.lock().await;
        if let Some(held) = pending.get_mut(&account) {
            *held -= 1;
            if *held == 0 {
                pending.remove(&account);
            }
        }
    }

    async fn log(&self, channel: &Channel, alert: &Alert, ok: bool, code: Option<&str>) {
        let delivery = NewDelivery {
            account: alert.account,
            channel: Some(channel.id),
            incident: alert.incident,
            channel_kind: channel.kind.clone(),
            event: alert.kind.name().to_owned(),
            at: self.clock.now(),
            ok,
            error_code: code.map(str::to_owned),
        };
        if let Err(error) = self.store.record_delivery(&delivery).await {
            tracing::warn!(%error, "could not log the delivery");
        }
    }
}

impl std::fmt::Debug for Alerts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Alerts")
            .field("pending", &self.tasks.len())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use uptimeworker_core::{DnsCheck, HeartbeatCheck, HttpCheck, TcpCheck, TlsCheck};

    use super::*;

    #[test]
    fn targets_leave_out_queries_and_name_endpoints() {
        let url = Url::parse("https://user.example.com/health?token=secret#x").unwrap();
        assert_eq!(
            target(&Check::Http(HttpCheck::get(url))),
            "https://user.example.com/health"
        );
        assert_eq!(
            target(&Check::Tcp(TcpCheck {
                host: "2001:db8::1".into(),
                port: 5432
            })),
            "[2001:db8::1]:5432"
        );
        assert_eq!(
            target(&Check::Tls(TlsCheck {
                host: "example.com".into(),
                port: 443,
                sni: None,
                min_days_remaining: 7
            })),
            "example.com:443"
        );
        assert_eq!(
            target(&Check::Dns(DnsCheck {
                name: "example.com".into(),
                record_type: DnsRecordType::Aaaa,
                expected_values: vec![],
            })),
            "example.com AAAA"
        );
        assert_eq!(
            target(&Check::Heartbeat(HeartbeatCheck {
                grace: Duration::ZERO
            })),
            "heartbeat"
        );
    }

    #[test]
    fn event_names() {
        let at = Timestamp::EPOCH;
        assert_eq!(
            AlertKind::Down {
                cause: Failure::Timeout,
                started_at: at
            }
            .name(),
            "down"
        );
        assert_eq!(
            AlertKind::Recovered {
                started_at: at,
                resolved_at: at
            }
            .name(),
            "recovered"
        );
    }
}
