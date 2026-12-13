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
//! # The outbox
//!
//! An alert raised by a transition is sent from its row in the alert outbox
//! (see [`crate::outbox`]). Before every attempt, to a channel or a
//! subscriber, the first included, the engine checks that it still holds
//! the row ([`Store::fence_outbox`]). If it does not, because another
//! engine took the row over or the monitor was deleted, that delivery
//! stops: no attempt, no failure counted, and an email reservation is given
//! back. If the check itself fails or takes longer than
//! [`EngineConfig::notification_timeout`], this attempt is not made, since
//! another engine may hold the row and be sending it: the check is tried
//! again after the usual retry backoff, as an attempt that failed, but no
//! failure is logged or counted. Once the attempts run out, the delivery
//! stops as if the row had been taken over, and the row stays unsent for
//! an engine that takes it over. Once every channel and subscriber has a
//! final outcome (delivered, given up, or skipped for settings that do not
//! parse or the monthly email limit), the row is marked sent. "Sent" so
//! means handled; the delivery log keeps what happened to each. Every
//! attempt is logged with its outbox row, the engine's lease epoch and, for
//! a notice, its subscriber.
//!
//! A retry the policy waits [`BUSY_FROM`] or longer for, as a
//! destination's `Retry-After` can ask, is first noted on the outbox row
//! ([`Store::outbox_busy`]), so a periodic claim of another engine leaves
//! the row alone until the wait is over, rather than taking it from a
//! holder still sending it and retrying before the destination allows.
//!
//! An alert taken over from another holder ([`OutboxHold::replayed`]) goes
//! the same way, with a fresh retry budget, except that the channels and
//! subscribers the delivery log already shows as delivered for its row are
//! skipped ([`Store::outbox_progress`]). One that gave up or was skipped
//! before is tried again. If that log cannot be read, the alert goes to
//! every channel and subscriber, as a duplicate is better than a missed
//! alert.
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

use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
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
    AccountId, Channel, ChannelId, DELIVERY_LOG_RETRIES, DeliveryKey, EMAIL_KIND, EmailBook,
    IncidentId, MaintenanceId, MaintenanceWindow, MonitorRecord, NewDelivery, OutboxId,
    OutboxProgress, StorageError, SubscriberId, SubscriberTarget, record_delivery_with_retries,
};
use url::Url;

use crate::clock::Clock;
use crate::config::EngineConfig;
use crate::engine::Grace;
use crate::handle::Counters;
use crate::lanes::Lanes;
use crate::outbox::{OutboxHold, Pending};
use crate::retry::{RetryPolicy, jitter};
use crate::store::Store;
use uptimefish_notify::Notifier;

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
    /// The outbox row it is sent from, if it has one. `None` only when the
    /// engine writes no outbox (see [`EngineConfig::sender`]).
    pub outbox: Option<OutboxHold>,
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
    pub fn new(
        record: &MonitorRecord,
        incident: Option<IncidentId>,
        kind: AlertKind,
        outbox: Option<OutboxHold>,
    ) -> Self {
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
            outbox,
        }
    }

    /// The alert a row of the outbox announces, sent under `hold`: a row
    /// claimed from another holder, or one this engine raised whose id the
    /// commit's lost reply never gave it. It says what the row says, as
    /// fixed when the alert was raised.
    pub fn from_outbox(entry: &uptimefish_storage::OutboxEntry, hold: OutboxHold) -> Self {
        use uptimefish_storage::OutboxEvent;
        let kind = match entry.event {
            OutboxEvent::Down { cause } => AlertKind::Down {
                cause,
                started_at: entry.started_at,
            },
            OutboxEvent::Recovered { resolved_at } => AlertKind::Recovered {
                started_at: entry.started_at,
                resolved_at,
            },
        };
        Self {
            account: entry.account,
            monitor: MonitorDetails {
                id: entry.monitor,
                name: entry.monitor_name.clone(),
                target: entry.monitor_target.clone(),
            },
            incident: entry.incident,
            kind,
            outbox: Some(hold),
        }
    }
}

/// What the alert says about where the monitor points. Query strings and
/// fragments are left out of URLs, since they often hold tokens.
pub(crate) fn target(check: &Check) -> String {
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

    /// Sends `alert` in the background, and marks its outbox row sent once
    /// every channel and subscriber has a final outcome.
    pub fn dispatch(self: &Arc<Self>, alert: Alert) {
        let span = tracing::info_span!(
            "alert",
            monitor = %alert.monitor.id,
            incident = ?alert.incident.map(|id| id.get()),
            event = alert.kind.name(),
            outbox = ?alert.outbox.as_ref().map(|hold| hold.id.get()),
        );
        // Two parts to start with: the channels' fan-out and the notices.
        let pending = alert
            .outbox
            .clone()
            .map(|hold| Arc::new(Pending::new(hold, 2)));
        let this = self.clone();
        let monitor = alert.monitor.id;
        let notice = alert.clone();
        let fan_out = pending.clone();
        let job =
            Box::pin(async move { this.fan_out(alert, fan_out).await }.instrument(span.clone()));
        if self
            .monitor_lanes
            .push(monitor, job, &self.tasks, &self.abandon)
            .is_err()
        {
            self.lane_full(&span, "alert");
        }
        let this = self.clone();
        let job = Box::pin(
            async move { this.notify_subscribers(&notice, pending.as_deref()).await }
                .instrument(span.clone()),
        );
        if self
            .notice_lanes
            .push(
                NoticeLane::Monitor(monitor),
                job,
                &self.tasks,
                &self.abandon,
            )
            .is_err()
        {
            self.lane_full(&span, "subscriber notices");
        }
    }

    /// Logs and counts a job dropped because its lane was full: its
    /// destination has fallen [`MAX_QUEUED`](crate::lanes::MAX_QUEUED) jobs
    /// behind.
    fn lane_full(&self, span: &tracing::Span, what: &'static str) {
        span.in_scope(|| {
            tracing::error!(
                what,
                "too many notifications already waiting for this destination; dropped"
            );
        });
        self.counters.failed(false, self.clock.now());
    }

    /// Tells subscribers, in the background, that `window` started.
    pub fn maintenance_started(self: &Arc<Self>, window: MaintenanceWindow) {
        let span = tracing::info_span!("maintenance", window = %window.id);
        let this = self.clone();
        let id = window.id;
        let job = Box::pin(
            async move { this.notify_maintenance(&window).await }.instrument(span.clone()),
        );
        if self
            .notice_lanes
            .push(NoticeLane::Window(id), job, &self.tasks, &self.abandon)
            .is_err()
        {
            self.lane_full(&span, "maintenance notices");
        }
    }

    /// Waits for pending deliveries, with their retries, until `grace`
    /// expires, then drops the rest.
    pub async fn shut_down(&self, grace: &Grace) {
        self.tasks.close();
        let finished = tokio::select! {
            biased;
            () = self.tasks.wait() => true,
            () = grace.expired() => false,
        };
        if !finished {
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
    /// Channels that could not be looked up leave the outbox row unsent.
    async fn fan_out(self: &Arc<Self>, alert: Alert, pending: Option<Arc<Pending>>) {
        let Some(channels) = self.channels(&alert).await else {
            self.counters.failed(false, self.clock.now());
            return;
        };
        let mut channels: Vec<Channel> = channels.into_iter().filter(|c| c.enabled).collect();
        if let Some(progress) = self.progress(pending.as_deref()).await {
            channels.retain(|channel| {
                let done = progress.channels.contains(&channel.id);
                if done {
                    tracing::info!(channel = %channel.id, "already delivered before the takeover; skipping");
                }
                !done
            });
        }
        if let Some(pending) = &pending {
            pending.add(channels.len());
        }
        let event = Arc::new(self.event(&alert));
        let alert = Arc::new(alert);
        for channel in channels {
            let span = tracing::info_span!("delivery", channel = %channel.id, kind = %channel.kind);
            let key = (alert.monitor.id, channel.id);
            let (this, alert, event, pending) =
                (self.clone(), alert.clone(), event.clone(), pending.clone());
            let job = Box::pin(
                async move {
                    this.deliver(&channel, &alert, &event, pending.as_deref())
                        .await;
                }
                .instrument(span.clone()),
            );
            if self
                .channel_lanes
                .push(key, job, &self.tasks, &self.abandon)
                .is_err()
            {
                // Its part never finishes: the row stays unsent.
                self.lane_full(&span, "delivery");
            }
        }
        self.finish(pending.as_deref()).await;
    }

    /// Checks before attempt number `attempt` (counting from 1) that this
    /// engine still holds the alert's outbox row, if it has one. Another
    /// engine may have taken it over, or it may have been sent, expired or
    /// deleted with its monitor: then the delivery stops. A check that
    /// fails, or takes longer than the notification timeout, so that a
    /// row lock held elsewhere never holds up the lane, says nothing about
    /// who holds the row, so this attempt is not made either: it waits for
    /// the next, as a failed attempt would, or stops once none is left.
    async fn fence(&self, pending: Option<&Pending>, attempt: u32) -> Fence {
        let Some(pending) = pending else {
            return Fence::Send;
        };
        let hold = &pending.hold;
        let now = self.clock.now();
        let checked = tokio::time::timeout(
            self.config.notification_timeout,
            self.store
                .fence_outbox(hold.id, &hold.owner, &hold.token, now),
        )
        .await;
        let error = match checked {
            Ok(Ok(true)) => return Fence::Send,
            Ok(Ok(false)) => {
                tracing::info!(
                    outbox = %hold.id,
                    "this engine no longer holds the alert's outbox row; not sending"
                );
                return Fence::Stop;
            }
            Ok(Err(error)) => error.to_string(),
            Err(_) => "timed out".to_owned(),
        };
        let retry = self.config.retry;
        if attempt < retry.max_attempts {
            let delay = retry.backoff(attempt, jitter());
            tracing::warn!(%error, outbox = %hold.id, attempt, ?delay, "could not check the alert's outbox row; not sending this attempt, will retry");
            Fence::Wait(delay)
        } else {
            tracing::warn!(%error, outbox = %hold.id, attempt, "could not check the alert's outbox row; giving up, and leaving it unsent for an engine that takes it over");
            Fence::Stop
        }
    }

    /// Waits `delay` before the next attempt at a delivery of the alert
    /// whose part `pending` is. A wait of [`BUSY_FROM`] or more, as a
    /// destination's `Retry-After` can ask for, is first noted on the
    /// outbox row ([`Store::outbox_busy`]): the row is untouched while it
    /// lasts, and a periodic claim would otherwise take it as idle from a
    /// holder still sending it, and retry before the destination allows.
    /// If that note cannot be written, the wait goes on, as the row may
    /// still be this engine's; it may then be sent twice. `false`, without
    /// waiting, if this engine no longer holds the row: the delivery stops
    /// as at a failed fence.
    async fn retry_wait(&self, pending: Option<&Pending>, delay: Duration) -> bool {
        if let Some(pending) = pending.filter(|_| delay >= BUSY_FROM) {
            let hold = &pending.hold;
            let noted = tokio::time::timeout(
                self.config.notification_timeout,
                self.store
                    .outbox_busy(hold.id, &hold.owner, &hold.token, delay),
            )
            .await;
            match noted {
                Ok(Ok(true)) => {}
                Ok(Ok(false)) => {
                    tracing::info!(
                        outbox = %hold.id,
                        "this engine no longer holds the alert's outbox row; not retrying"
                    );
                    return false;
                }
                Ok(Err(error)) => {
                    tracing::warn!(%error, outbox = %hold.id, ?delay, "could not note the wait on the alert's outbox row; another engine may take it over meanwhile");
                }
                Err(_) => {
                    tracing::warn!(outbox = %hold.id, ?delay, "noting the wait on the alert's outbox row timed out; another engine may take it over meanwhile");
                }
            }
        }
        tokio::time::sleep(delay).await;
        true
    }

    /// For an alert taken over from another holder, the channels and
    /// subscribers already sent it, read once per alert. The read is
    /// retried as a channel lookup is; if it still fails, nobody is
    /// skipped. `None` for any other alert.
    async fn progress<'p>(&self, pending: Option<&'p Pending>) -> Option<&'p OutboxProgress> {
        let pending = pending.filter(|pending| pending.hold.replayed)?;
        let id = pending.hold.id;
        let progress = pending
            .progress
            .get_or_init(|| async {
                let mut attempt = 1;
                loop {
                    match self.store.outbox_progress(id).await {
                        Ok(progress) => return progress,
                        Err(error) if attempt < self.config.retry.max_attempts => {
                            let delay = self.config.retry.backoff(attempt, jitter());
                            tracing::warn!(%error, outbox = %id, attempt, ?delay, "could not read who already has the alert; will retry");
                            tokio::time::sleep(delay).await;
                            attempt += 1;
                        }
                        Err(error) => {
                            tracing::warn!(%error, outbox = %id, attempt, "could not read who already has the alert; sending it to everyone, which may repeat it");
                            return OutboxProgress::default();
                        }
                    }
                }
            })
            .await;
        Some(progress)
    }

    /// One part of the alert has a final outcome. The last one marks the
    /// outbox row sent.
    async fn finish(&self, pending: Option<&Pending>) {
        if let Some(pending) = pending
            && pending.finish()
        {
            self.mark_sent(&pending.hold).await;
        }
    }

    /// Marks the row sent, retrying a backend error briefly. A row left
    /// unsent may be sent again by an engine that takes it over.
    async fn mark_sent(&self, hold: &OutboxHold) {
        let mut waits = DELIVERY_LOG_RETRIES.into_iter();
        loop {
            let now = self.clock.now();
            let error = match self
                .store
                .outbox_sent(hold.id, &hold.owner, &hold.token, now)
                .await
            {
                Ok(true) => {
                    tracing::debug!(outbox = %hold.id, "alert handled; outbox row marked sent");
                    return;
                }
                Ok(false) => {
                    tracing::info!(
                        outbox = %hold.id,
                        "alert handled, but its outbox row was already sent, taken over, expired or deleted"
                    );
                    return;
                }
                Err(error) => error,
            };
            match waits.next() {
                Some(wait) if matches!(error, StorageError::Backend(_)) => {
                    tokio::time::sleep(wait).await;
                }
                _ => {
                    tracing::warn!(%error, outbox = %hold.id, "could not mark the alert's outbox row sent");
                    return;
                }
            }
        }
    }

    /// The monitor's channels, retrying a storage failure as a delivery
    /// would be retried, since otherwise only an engine that takes the
    /// alert's outbox row over sends it.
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

    /// Delivers to one channel, retrying as the policy allows, and finishes
    /// its part of the alert with a final outcome.
    async fn deliver(
        &self,
        channel: &Channel,
        alert: &Alert,
        event: &Event,
        pending: Option<&Pending>,
    ) {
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
                self.finish(pending).await;
                return;
            }
        };
        let email = matches!(config, ChannelConfig::Email { .. });
        let reserved = if email {
            match self.reserve_email(alert.account).await {
                Some(reserved) => reserved,
                None => {
                    tracing::warn!("monthly alert email limit reached; skipping");
                    let at = self.clock.now();
                    self.log(channel, alert, false, Some(EMAIL_LIMIT), Reserved::Nothing)
                        .await;
                    self.counters.failed(true, at);
                    self.finish(pending).await;
                    return;
                }
            }
        } else {
            Reserved::Nothing
        };
        let retry: RetryPolicy = self.config.retry;
        let mut attempt = 1;
        loop {
            match self.fence(pending, attempt).await {
                Fence::Send => {}
                Fence::Wait(delay) => {
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                    continue;
                }
                Fence::Stop => {
                    self.release_email(alert.account, reserved).await;
                    return;
                }
            }
            let result = tokio::time::timeout(
                self.config.notification_timeout,
                self.notifier.send(alert.account.get(), &config, event),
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
                    if !self.retry_wait(pending, delay).await {
                        self.release_email(alert.account, reserved).await;
                        return;
                    }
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
        self.finish(pending).await;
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
            outbox: alert.outbox.as_ref().map(|hold| hold.id),
            lease_epoch: self.config.lease_epoch,
            subscriber: None,
        };
        if let Err(error) = self.record(&delivery, reserved).await {
            tracing::warn!(%error, "could not log the delivery");
        }
    }
}

/// The shortest wait between attempts that is noted on the alert's outbox
/// row (see [`Alerts::retry_wait`]). Shorter ones are covered by the fence
/// check before each attempt, which touches the row: a holder still
/// sending touches it more often than a periodic claim's idle span
/// ([`IDLE_CLAIM`](crate::takeover::IDLE_CLAIM)) even with this wait and a
/// whole notification timeout between two checks.
pub(crate) const BUSY_FROM: Duration = Duration::from_secs(60);

/// What [`Alerts::fence`] allows before an attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fence {
    /// Make the attempt: no outbox row, or this engine still holds it.
    Send,
    /// The check failed: skip this attempt and try again after the delay.
    Wait(std::time::Duration),
    /// Stop the delivery, unsent: the row is not this engine's, or it could
    /// not be checked before the attempts ran out.
    Stop,
}

/// What [`Alerts::reserve_email`] took.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reserved {
    /// Nothing to give back: not an email, or no limit applies.
    Nothing,
    /// One of the account's monthly emails.
    Email,
}

/// What one notice run sends.
struct NoticeRun<'a> {
    account: AccountId,
    incident: Option<IncidentId>,
    event: &'static str,
    notice: Notice,
    targets: &'a [SubscriberTarget],
    /// The alert's outbox row, held while the notices go out.
    pending: Option<&'a Pending>,
}

impl NoticeRun<'_> {
    fn outbox(&self) -> Option<OutboxId> {
        self.pending.map(|pending| pending.hold.id)
    }
}

impl Alerts {
    /// Emails a monitor's alert to its status pages' subscribers, and
    /// finishes the notices' part of the alert once each has a final
    /// outcome. Subscribers that could not be loaded, or a link secret that
    /// could not be, leave the outbox row unsent.
    async fn notify_subscribers(&self, alert: &Alert, pending: Option<&Pending>) {
        if !self.can_email_subscribers() {
            self.finish(pending).await;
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
            self.finish(pending).await;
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
        let handled = self
            .send_notices(NoticeRun {
                account: alert.account,
                incident: alert.incident,
                event,
                notice,
                targets: &targets,
                pending,
            })
            .await;
        if handled {
            self.finish(pending).await;
        }
    }

    /// Emails a started window to its status pages' subscribers.
    async fn notify_maintenance(&self, window: &MaintenanceWindow) {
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
            pending: None,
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

    /// Sends one notice to each target, in turn. `true` once each has a
    /// final outcome; `false` if the link secret could not be loaded, or
    /// this engine no longer holds the alert's outbox row or could not
    /// check that it does.
    async fn send_notices(&self, run: NoticeRun<'_>) -> bool {
        let Some(base) = self.config.public_base_url.clone() else {
            return true;
        };
        let Some(signer) = self.signer().await else {
            return false;
        };
        let progress = self.progress(run.pending).await;
        for target in run.targets {
            let subscriber = &target.subscriber;
            if progress.is_some_and(|progress| progress.subscribers.contains(&subscriber.id)) {
                tracing::info!(subscriber = %subscriber.id, "notice already sent before the takeover; skipping");
                continue;
            }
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
            if !self.send_notice(&run, subscriber.id, &email).await {
                return false;
            }
        }
        true
    }

    /// Sends one notice within the account's email limit, retrying as the
    /// policy allows, and logs each attempt. `false` only if this engine no
    /// longer holds the alert's outbox row, or could not check that it
    /// does, and then nothing was sent.
    async fn send_notice(
        &self,
        run: &NoticeRun<'_>,
        subscriber: SubscriberId,
        email: &OutgoingEmail,
    ) -> bool {
        let Some(reserved) = self.reserve_email(run.account).await else {
            tracing::warn!("monthly alert email limit reached; subscriber notice skipped");
            let at = self.clock.now();
            self.log_notice(run, subscriber, false, Some(EMAIL_LIMIT), Reserved::Nothing)
                .await;
            self.counters.failed(true, at);
            return true;
        };
        let retry: RetryPolicy = self.config.retry;
        let mut attempt = 1;
        loop {
            match self.fence(run.pending, attempt).await {
                Fence::Send => {}
                Fence::Wait(delay) => {
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                    continue;
                }
                Fence::Stop => {
                    self.release_email(run.account, reserved).await;
                    return false;
                }
            }
            let result = tokio::time::timeout(
                self.config.notification_timeout,
                self.notifier.send_email(run.account.get(), email),
            )
            .await
            .unwrap_or(Err(DeliveryError::Timeout));
            // When the server answered, not when the log write finished.
            let at = self.clock.now();
            self.log_notice(
                run,
                subscriber,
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
                    if !self.retry_wait(run.pending, delay).await {
                        self.release_email(run.account, reserved).await;
                        return false;
                    }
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
        true
    }

    async fn log_notice(
        &self,
        run: &NoticeRun<'_>,
        subscriber: SubscriberId,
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
            outbox: run.outbox(),
            lease_epoch: self.config.lease_epoch,
            subscriber: Some(subscriber),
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
