//! Sending alerts to a monitor's channels.
//!
//! Each channel is delivered by its own task, with retries, so a slow or
//! failing destination never holds up checks or other channels. Alerts for
//! one monitor reach each channel in order: a channel still retrying "down"
//! gets "recovered" only after it. Every
//! attempt goes in the delivery log, which also gives the monthly email
//! count for [`Limits::monthly_alert_emails`](uptimefish_core::Limits::monthly_alert_emails).
//! An [`EmailBook`] adds the emails under way or not logged, and an email
//! counts once, whether logged or under way. Each delivery carries a random
//! key and a failed log write is retried with it, so a write whose reply was
//! lost is stored once and its email counts once (see
//! [`record_delivery_with_retries`]). Other processes keep their own books,
//! so across processes the limit is approximate.
//!
//! # Subscriber notices
//!
//! Down and recovery alerts also go to the confirmed email subscribers of
//! every published status page, with subscriptions on, that lists the
//! monitor; a maintenance window that starts goes to the subscribers of
//! pages listing a monitor it covers. These emails use the server's SMTP
//! settings, carry a signed unsubscribe link and the one-click
//! `List-Unsubscribe` headers, count toward the monthly email limit like
//! email channels, and are logged with no channel. They need
//! [`EngineConfig::public_base_url`] for their links and are skipped
//! without it, or without SMTP settings. Each monitor's or window's
//! notices go out in order, one subscriber at a time, in their own lane,
//! so they never hold up channel alerts.
//!
//! # The alert gate
//!
//! Before every delivery attempt, the first included, of an alert or a
//! notice, the engine asks [`EngineConfig::alert_gate`] whether this node
//! may still send. When it may not, as once another node holds the alert
//! lease, the attempt is dropped: it is neither sent nor logged as a
//! delivery, and an email it had reserved is given back. A dropped alert is
//! logged once, however many channels and subscribers it had.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Mutex;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::Instrument;
use uptimefish_core::MonitorId;
use uptimefish_core::{Check, DnsRecordType, Failure, Timestamp};
use uptimefish_notify::{
    ChannelConfig, DeliveryError, Event, EventKind, LinkPurpose, LinkSigner, Links, MonitorDetails,
    Notice, OutgoingEmail, SUBSCRIBER_LINK_SECRET, notice_email, one_click_url, unsubscribe_url,
};
use uptimefish_storage::{
    AccountId, Channel, ChannelId, DeliveryKey, EMAIL_KIND, EmailBook, IncidentId, MaintenanceId,
    MaintenanceWindow, MonitorRecord, NewDelivery, SubscriberTarget, record_delivery_with_retries,
};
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
/// Delivery log events for subscriber notices.
pub(crate) const SUBSCRIBER_DOWN: &str = "subscriber_down";
pub(crate) const SUBSCRIBER_RECOVERED: &str = "subscriber_recovered";
pub(crate) const MAINTENANCE_STARTED: &str = "maintenance_started";

/// Which notices run one after another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum NoticeLane {
    Monitor(MonitorId),
    Window(MaintenanceId),
}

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
    /// Emails under way or not logged, so concurrent alerts cannot all pass
    /// the limit check and a failed log does not hand an email back.
    email_book: Mutex<EmailBook>,
    /// Orders each monitor's alerts while their channels are looked up.
    monitor_lanes: Arc<Lanes<MonitorId>>,
    /// Orders deliveries to each channel of each monitor.
    channel_lanes: Arc<Lanes<(MonitorId, ChannelId)>>,
    /// Orders each monitor's and window's subscriber notices.
    notice_lanes: Arc<Lanes<NoticeLane>>,
    /// Signs unsubscribe links; loaded on first use.
    signer: tokio::sync::OnceCell<LinkSigner>,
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
            email_book: Mutex::new(EmailBook::default()),
            monitor_lanes: Arc::new(Lanes::new()),
            channel_lanes: Arc::new(Lanes::new()),
            notice_lanes: Arc::new(Lanes::new()),
            signer: tokio::sync::OnceCell::new(),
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
        let notice = alert.clone();
        let withheld = Arc::new(Withheld::default());
        let job = {
            let withheld = withheld.clone();
            Box::pin(async move { this.fan_out(alert, withheld).await }.instrument(span.clone()))
        };
        self.monitor_lanes
            .push(monitor, job, &self.tasks, &self.abandon);
        let this = self.clone();
        let job = Box::pin(
            async move { this.notify_subscribers(&notice, &withheld).await }.instrument(span),
        );
        self.notice_lanes.push(
            NoticeLane::Monitor(monitor),
            job,
            &self.tasks,
            &self.abandon,
        );
    }

    /// Tells subscribers, in the background, that `window` started.
    pub fn maintenance_started(self: &Arc<Self>, window: MaintenanceWindow) {
        let span = tracing::info_span!("maintenance", window = %window.id);
        let this = self.clone();
        let id = window.id;
        let job = Box::pin(
            async move {
                this.notify_maintenance(&window, &Withheld::default()).await;
            }
            .instrument(span),
        );
        self.notice_lanes
            .push(NoticeLane::Window(id), job, &self.tasks, &self.abandon);
    }

    /// Waits for pending deliveries until `deadline`, or until `abandon` is
    /// cancelled, then drops the rest.
    pub async fn shut_down(&self, deadline: Instant, abandon: &CancellationToken) {
        self.tasks.close();
        let finished = tokio::select! {
            biased;
            waited = tokio::time::timeout_at(deadline, self.tasks.wait()) => waited.is_ok(),
            () = abandon.cancelled() => false,
        };
        if !finished {
            if abandon.is_cancelled() {
                tracing::info!(
                    pending = self.tasks.len(),
                    "dropping pending notifications at once"
                );
            } else {
                tracing::warn!(
                    pending = self.tasks.len(),
                    "notifications still pending at the shutdown deadline; dropping them"
                );
            }
            self.abandon.cancel();
            self.tasks.wait().await;
        }
    }

    /// Whether this node may still send, logging a dropped alert once.
    fn may_send(&self, withheld: &Withheld) -> bool {
        if self.config.alert_gate.may_send() {
            return true;
        }
        withheld.log_once();
        false
    }

    /// Looks up the monitor's channels and queues a delivery to each. Runs
    /// in the monitor's lane, so deliveries are queued in alert order.
    async fn fan_out(self: &Arc<Self>, alert: Alert, withheld: Arc<Withheld>) {
        let Some(channels) = self.channels(&alert).await else {
            self.counters.failed(false, self.clock.now());
            return;
        };
        let event = Arc::new(self.event(&alert));
        let alert = Arc::new(alert);
        for channel in channels.into_iter().filter(|c| c.enabled) {
            let span = tracing::info_span!("delivery", channel = %channel.id, kind = %channel.kind);
            let key = (alert.monitor.id, channel.id);
            let (this, alert, event) = (self.clone(), alert.clone(), event.clone());
            let withheld = withheld.clone();
            let job = Box::pin(
                async move { this.deliver(&channel, &alert, &event, &withheld).await }
                    .instrument(span),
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

    /// Delivers to one channel, retrying as the policy allows, while this
    /// node may send.
    async fn deliver(&self, channel: &Channel, alert: &Alert, event: &Event, withheld: &Withheld) {
        let config = match serde_json::from_value::<ChannelConfig>(channel.config.expose().clone())
        {
            Ok(config) => config,
            Err(_) => {
                // The parse error could quote the settings, so it is not logged.
                tracing::warn!("channel settings are invalid; skipping");
                let at = self.clock.now();
                self.log(
                    channel,
                    alert,
                    false,
                    Some(INVALID_CONFIG),
                    Reserved::Nothing,
                )
                .await;
                self.counters.failed(channel.kind == "email", at);
                return;
            }
        };
        let email = matches!(config, ChannelConfig::Email { .. });
        // Asked again before each attempt; this saves reserving an email
        // that will not be sent.
        if !self.may_send(withheld) {
            return;
        }
        let reserved = if email {
            match self.reserve_email(alert.account).await {
                Some(reserved) => reserved,
                None => {
                    tracing::warn!("monthly alert email limit reached; skipping");
                    let at = self.clock.now();
                    self.log(channel, alert, false, Some(EMAIL_LIMIT), Reserved::Nothing)
                        .await;
                    self.counters.failed(true, at);
                    return;
                }
            }
        } else {
            Reserved::Nothing
        };
        let retry: RetryPolicy = self.config.retry;
        let mut attempt = 1;
        loop {
            if !self.may_send(withheld) {
                self.release_email(alert.account, reserved).await;
                return;
            }
            let result = tokio::time::timeout(
                self.config.notification_timeout,
                self.notifier.send(&config, event),
            )
            .await
            .unwrap_or(Err(DeliveryError::Timeout));
            // When the server answered, not when the log write finished.
            let at = self.clock.now();
            self.log(
                channel,
                alert,
                result.is_ok(),
                result.err().map(|e| e.code()),
                reserved,
            )
            .await;
            let error = match result {
                Ok(()) => {
                    tracing::info!(attempt, "notification delivered");
                    self.counters.delivered(email, at);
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
                    self.counters.failed(email, at);
                    self.release_email(alert.account, reserved).await;
                    break;
                }
            }
        }
    }

    /// Takes one of `account`'s monthly emails, or `None` at the limit.
    /// A [`Reserved::Email`] is given back when the email is logged as sent
    /// (see [`Self::record`]) or by [`Self::release_email`].
    async fn reserve_email(&self, account: AccountId) -> Option<Reserved> {
        let limits = self.config.limits.limits(account).await;
        if limits.monthly_alert_emails.is_none() {
            return Some(Reserved::Nothing);
        }
        let mut book = self.email_book.lock().await;
        let now = self.clock.now();
        let sent = match self.store.monthly_emails(account, now).await {
            Ok(sent) => sent,
            Err(error) => {
                // An alert matters more than a quota; send it and say so.
                tracing::warn!(%error, "could not count this month's alert emails; sending anyway");
                0
            }
        };
        let held = book.held(account, now);
        if !limits.allow_alert_email(sent.saturating_add(held)) {
            return None;
        }
        book.reserve(account);
        Some(Reserved::Email)
    }

    /// Gives back an email that was not sent.
    async fn release_email(&self, account: AccountId, reserved: Reserved) {
        if reserved == Reserved::Email {
            self.email_book.lock().await.release(account);
        }
    }

    /// Logs a delivery, retrying a failed write with the delivery's key, so
    /// a write whose reply was lost is stored once. A sent email that holds
    /// a reservation is logged and its reservation given back under one
    /// lock, so no count sees it both logged and under way; one that could
    /// not be logged after every retry stays counted for its month. Those
    /// retries hold the lock, so other accounts' reservations wait for them,
    /// about half a second plus the tries.
    async fn record(
        &self,
        delivery: &NewDelivery,
        reserved: Reserved,
    ) -> uptimefish_storage::Result<()> {
        let write = || self.store.record_delivery(delivery);
        if !(delivery.ok && reserved == Reserved::Email) {
            return record_delivery_with_retries(delivery, write).await;
        }
        let mut book = self.email_book.lock().await;
        let result = record_delivery_with_retries(delivery, write).await;
        if result.is_err() {
            book.keep_unlogged(delivery.account, delivery.at);
        }
        book.release(delivery.account);
        result
    }

    async fn log(
        &self,
        channel: &Channel,
        alert: &Alert,
        ok: bool,
        code: Option<&str>,
        reserved: Reserved,
    ) {
        let delivery = NewDelivery {
            account: alert.account,
            channel: Some(channel.id),
            incident: alert.incident,
            channel_kind: channel.kind.clone(),
            event: alert.kind.name().to_owned(),
            at: self.clock.now(),
            ok,
            error_code: code.map(str::to_owned),
            key: DeliveryKey::random(),
        };
        if let Err(error) = self.record(&delivery, reserved).await {
            tracing::warn!(%error, "could not log the delivery");
        }
    }
}

/// What [`Alerts::reserve_email`] took.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reserved {
    /// Nothing to give back: not an email, or no limit applies.
    Nothing,
    /// One of the account's monthly emails.
    Email,
}

/// Logs, once per alert or notice run, that it was dropped because this
/// node may no longer send.
#[derive(Debug, Default)]
struct Withheld(AtomicBool);

impl Withheld {
    fn log_once(&self) {
        if !self.0.swap(true, Ordering::Relaxed) {
            tracing::warn!("this node may no longer send alerts; not sending this one");
        }
    }
}

/// What one notice run sends.
struct NoticeRun<'a> {
    account: AccountId,
    incident: Option<IncidentId>,
    event: &'static str,
    notice: Notice,
    targets: &'a [SubscriberTarget],
    withheld: &'a Withheld,
}

impl Alerts {
    /// Emails a monitor's alert to its status pages' subscribers.
    async fn notify_subscribers(&self, alert: &Alert, withheld: &Withheld) {
        if !self.can_email_subscribers() {
            return;
        }
        let targets = match self.store.monitor_subscribers(alert.monitor.id).await {
            Ok(targets) => targets,
            Err(error) => {
                tracing::warn!(%error, "could not load subscribers; notices dropped");
                return;
            }
        };
        if targets.is_empty() {
            return;
        }
        let (event, notice) = match alert.kind {
            AlertKind::Down { .. } => (
                SUBSCRIBER_DOWN,
                Notice::Down {
                    service: String::new(),
                },
            ),
            AlertKind::Recovered { .. } => (
                SUBSCRIBER_RECOVERED,
                Notice::Recovered {
                    service: String::new(),
                },
            ),
        };
        self.send_notices(NoticeRun {
            account: alert.account,
            incident: alert.incident,
            event,
            notice,
            targets: &targets,
            withheld,
        })
        .await;
    }

    /// Emails a started window to its status pages' subscribers.
    async fn notify_maintenance(&self, window: &MaintenanceWindow, withheld: &Withheld) {
        if !self.can_email_subscribers() {
            return;
        }
        let targets = match self.store.maintenance_subscribers(window.id).await {
            Ok(targets) => targets,
            Err(error) => {
                tracing::warn!(%error, "could not load subscribers; notices dropped");
                return;
            }
        };
        self.send_notices(NoticeRun {
            account: window.account,
            incident: None,
            event: MAINTENANCE_STARTED,
            notice: Notice::MaintenanceStarted {
                title: window.title.clone(),
                description: window.description.clone(),
                ends_at: window.ends_at,
            },
            targets: &targets,
            withheld,
        })
        .await;
    }

    fn can_email_subscribers(&self) -> bool {
        if !self.notifier.email_configured() {
            tracing::debug!("no SMTP settings; subscriber notices skipped");
            return false;
        }
        if self.config.public_base_url.is_none() {
            tracing::warn!("no public base URL for unsubscribe links; subscriber notices skipped");
            return false;
        }
        true
    }

    async fn signer(&self) -> Option<&LinkSigner> {
        let loaded = self
            .signer
            .get_or_try_init(|| async {
                let mut candidate = [0u8; 32];
                getrandom::fill(&mut candidate).map_err(|error| error.to_string())?;
                let secret = self
                    .store
                    .server_secret(SUBSCRIBER_LINK_SECRET, &candidate)
                    .await
                    .map_err(|error| error.to_string())?;
                Ok::<_, String>(LinkSigner::new(&secret))
            })
            .await;
        match loaded {
            Ok(signer) => Some(signer),
            Err(error) => {
                tracing::warn!(%error, "could not load the link secret; subscriber notices dropped");
                None
            }
        }
    }

    /// Sends one notice to each target, in turn.
    async fn send_notices(&self, run: NoticeRun<'_>) {
        let Some(base) = self.config.public_base_url.clone() else {
            return;
        };
        let Some(signer) = self.signer().await else {
            return;
        };
        for target in run.targets {
            let subscriber = &target.subscriber;
            let token = signer.sign(
                LinkPurpose::Unsubscribe,
                subscriber.id.0,
                &subscriber.token_nonce,
                None,
            );
            let (Some(unsubscribe), Some(one_click)) =
                (unsubscribe_url(&base, &token), one_click_url(&base, &token))
            else {
                continue;
            };
            let page = page_link(&base, &target.page_slug);
            let notice = match &run.notice {
                Notice::Down { .. } => Notice::Down {
                    service: target.monitor_name.clone().unwrap_or_default(),
                },
                Notice::Recovered { .. } => Notice::Recovered {
                    service: target.monitor_name.clone().unwrap_or_default(),
                },
                other => other.clone(),
            };
            let email = notice_email(
                &subscriber.email,
                &target.page_title,
                &notice,
                page.as_ref(),
                &unsubscribe,
                &one_click,
            );
            self.send_notice(&run, &email).await;
        }
    }

    /// Sends one notice within the account's email limit, retrying as the
    /// policy allows, and logs each attempt.
    async fn send_notice(&self, run: &NoticeRun<'_>, email: &OutgoingEmail) {
        if !self.may_send(run.withheld) {
            return;
        }
        let Some(reserved) = self.reserve_email(run.account).await else {
            tracing::warn!("monthly alert email limit reached; subscriber notice skipped");
            let at = self.clock.now();
            self.log_notice(run, false, Some(EMAIL_LIMIT), Reserved::Nothing)
                .await;
            self.counters.failed(true, at);
            return;
        };
        let retry: RetryPolicy = self.config.retry;
        let mut attempt = 1;
        loop {
            if !self.may_send(run.withheld) {
                self.release_email(run.account, reserved).await;
                return;
            }
            let result = tokio::time::timeout(
                self.config.notification_timeout,
                self.notifier.send_email(email),
            )
            .await
            .unwrap_or(Err(DeliveryError::Timeout));
            // When the server answered, not when the log write finished.
            let at = self.clock.now();
            self.log_notice(
                run,
                result.is_ok(),
                result.err().map(|e| e.code()),
                reserved,
            )
            .await;
            let error = match result {
                Ok(()) => {
                    self.counters.delivered(true, at);
                    break;
                }
                Err(error) => error,
            };
            match retry.delay_after(attempt, error, jitter()) {
                Some(delay) => {
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                }
                None => {
                    tracing::warn!(
                        attempt,
                        code = error.code(),
                        "subscriber notice failed; giving up"
                    );
                    self.counters.failed(true, at);
                    self.release_email(run.account, reserved).await;
                    break;
                }
            }
        }
    }

    async fn log_notice(
        &self,
        run: &NoticeRun<'_>,
        ok: bool,
        code: Option<&str>,
        reserved: Reserved,
    ) {
        let delivery = NewDelivery {
            account: run.account,
            channel: None,
            incident: run.incident,
            channel_kind: EMAIL_KIND.to_owned(),
            event: run.event.to_owned(),
            at: self.clock.now(),
            ok,
            error_code: code.map(str::to_owned),
            key: DeliveryKey::random(),
        };
        if let Err(error) = self.record(&delivery, reserved).await {
            tracing::warn!(%error, "could not log the subscriber notice");
        }
    }
}

/// The public status page `{base}/status/{slug}`.
fn page_link(base: &Url, slug: &str) -> Option<Url> {
    let mut base = base.clone();
    if !base.path().ends_with('/') {
        base.set_path(&format!("{}/", base.path()));
    }
    base.join(&format!("status/{slug}")).ok()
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

    use uptimefish_core::{DnsCheck, HeartbeatCheck, HttpCheck, TcpCheck, TlsCheck};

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
