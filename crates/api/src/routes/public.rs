//! Public status pages and their email subscriptions, unauthenticated.
//!
//! These routes sit under `/api/v1/public` and skip the CSRF check, since
//! they use no session: anyone may read a published page and ask to
//! subscribe to it.
//!
//! # Status pages
//!
//! `GET /public/status-pages/{slug}` shows a published page as JSON: its
//! sections, each monitor under its display name with its status, uptime
//! and bars over the page's window, and the page's current and upcoming
//! maintenance. Nothing else about a monitor is shown, and an unpublished
//! page is a 404 like a missing one.
//!
//! # Subscriptions
//!
//! Subscribing is double opt-in. `POST .../subscribe` always answers 202
//! the same way, whether the address is new, pending or already
//! confirmed, and sends the confirmation email in the background, so the
//! response says nothing about who is subscribed. A new or pending address
//! gets at most one confirmation email per [`RESEND_INTERVAL`]; requests
//! are also limited per client IP and per page. Confirmation emails count
//! toward the account's monthly alert-email limit, and are not sent past
//! it.
//!
//! The confirmation link expires after
//! [`ApiConfig::subscription_confirm_ttl`](crate::ApiConfig::subscription_confirm_ttl);
//! unsubscribe links never expire. Both are signed (see
//! [`uptimefish_notify::LinkSigner`]) and stop working once the
//! subscriber is deleted. Unsubscribing is idempotent. The one-click
//! `List-Unsubscribe-Post` endpoint (RFC 8058) takes the token in the path
//! and ignores the body.

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::time::Duration;

use axum::extract::State;
use axum::http::request::Parts;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use uptimefish_core::{MonitorId, Timestamp};
use uptimefish_notify::{
    LinkError, LinkPurpose, LinkToken, MAX_LINK_TOKEN_BYTES, confirm_url, confirmation_email,
};
use uptimefish_storage::{
    AccountId, BarStatus, BarWindow, DeliveryKey, EMAIL_KIND, MaintenanceWindow, NewDelivery,
    RollupBucket, StatusPage, Subscriber, Subscription, Uptime,
};

use super::dashboard::MonitorStatus;
use super::maintenance::WindowState;
use super::results::UptimeView;
use crate::auth::client_ip;
use crate::email_quota::Pause;
use crate::error::ApiError;
use crate::extract::{Json, Path};
use crate::state::ApiState;

/// Public pages may be cached briefly, by browsers and shared caches.
const CACHE_CONTROL: &str = "public, max-age=30";
/// Shortest time between two confirmation emails to one pending address.
pub const RESEND_INTERVAL: Duration = Duration::from_secs(10 * 60);
/// Longest time a confirmation email may take to send.
const SEND_TIMEOUT: Duration = Duration::from_secs(30);
/// The delivery-log event for a confirmation email.
pub const CONFIRMATION_EVENT: &str = "subscriber_confirmation";
const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 86_400_000;

/// A monitor's status as a status page shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PublicStatus {
    Up,
    Down,
    Pending,
    Paused,
    /// In an active maintenance window.
    Maintenance,
}

/// The page's overall status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OverallStatus {
    /// Every shown monitor is up.
    Operational,
    /// Some shown monitors are down.
    PartialOutage,
    /// Every shown monitor that is checked is down.
    MajorOutage,
    /// None is down and some are in maintenance.
    Maintenance,
    /// Nothing is down, but not everything has been checked yet.
    Unknown,
}

/// One bar: an hour or a UTC day.
#[derive(Debug, Clone, Serialize)]
pub struct PublicBar {
    pub start: Timestamp,
    pub status: BarStatus,
    pub uptime: UptimeView,
    /// Checks made during maintenance, which `uptime` leaves out.
    pub maintenance_checks: u64,
}

/// A monitor as a status page shows it.
#[derive(Debug, Clone, Serialize)]
pub struct PublicMonitor {
    /// For looking up more about it on the server; not shown to visitors.
    #[serde(skip)]
    pub id: MonitorId,
    /// The page's display name for it, or its own name.
    pub name: String,
    pub status: PublicStatus,
    /// Over the page's bar window.
    pub uptime: UptimeView,
    /// Estimated time up over the window: each bar's up share of its
    /// length (to now, for the current bar), summed over bars with checks.
    pub time_up_ms: u64,
    /// The length of the bars with checks, which `time_up_ms` is out of.
    pub observed_ms: u64,
    /// Oldest first: 24 hours or 90 days.
    pub bars: Vec<PublicBar>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PublicSection {
    /// Blank for a section shown without a heading.
    pub name: String,
    pub monitors: Vec<PublicMonitor>,
}

/// A maintenance window as a status page shows it.
#[derive(Debug, Clone, Serialize)]
pub struct PublicMaintenance {
    pub title: String,
    pub description: String,
    pub starts_at: Timestamp,
    pub ends_at: Timestamp,
    pub state: WindowState,
    /// Display names of the page's monitors it covers.
    pub monitors: Vec<String>,
}

/// A published status page.
#[derive(Debug, Clone, Serialize)]
pub struct PublicPage {
    pub slug: String,
    pub title: String,
    pub description: String,
    pub bar_window: BarWindow,
    pub status: OverallStatus,
    /// Whether the page offers email subscriptions: they are on and the
    /// server can send email.
    pub subscriptions_available: bool,
    pub generated_at: Timestamp,
    pub sections: Vec<PublicSection>,
    /// Active and upcoming, soonest first.
    pub maintenance: Vec<PublicMaintenance>,
}

/// Builds a published page's public view. Reads only the page's own
/// account and the monitors it lists.
pub async fn public_page(state: &ApiState, page: &StatusPage) -> Result<PublicPage, ApiError> {
    let storage = state.storage();
    let account = page.account;
    let now = state.now();
    let sections = storage.status_page_sections(account, page.id).await?;
    let records: HashMap<MonitorId, _> = storage
        .monitors(account)
        .await?
        .into_iter()
        .map(|record| (record.monitor.id, record))
        .collect();
    let states: HashMap<MonitorId, _> =
        storage.account_states(account).await?.into_iter().collect();
    let listed: Vec<MonitorId> = sections
        .iter()
        .flat_map(|s| s.monitors.iter().map(|m| m.monitor))
        .filter(|id| records.contains_key(id))
        .collect();
    let (buckets, bucket_ms) = match page.bar_window {
        BarWindow::Hours24 => (
            storage.hourly_buckets(account, &listed, 24, now).await?,
            HOUR_MS,
        ),
        BarWindow::Days90 => (
            storage.daily_buckets(account, &listed, 90, now).await?,
            DAY_MS,
        ),
    };
    let mut buckets: HashMap<MonitorId, Vec<RollupBucket>> = buckets.into_iter().collect();
    let windows = storage
        .status_page_maintenance(account, page.id, now)
        .await?;
    let in_maintenance: HashSet<MonitorId> = windows
        .iter()
        .filter(|w| w.is_active(now))
        .flat_map(|w| w.monitors.iter().copied())
        .collect();

    let mut names: HashMap<MonitorId, String> = HashMap::new();
    let mut out_sections = Vec::with_capacity(sections.len());
    let mut statuses = Vec::new();
    for section in sections {
        let mut monitors = Vec::with_capacity(section.monitors.len());
        for entry in section.monitors {
            let Some(record) = records.get(&entry.monitor) else {
                continue;
            };
            let name = entry
                .display_name
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| record.monitor.name.clone());
            names.insert(entry.monitor, name.clone());
            let status = if in_maintenance.contains(&entry.monitor) {
                PublicStatus::Maintenance
            } else {
                match MonitorStatus::of(record, states.get(&entry.monitor)) {
                    MonitorStatus::Up => PublicStatus::Up,
                    MonitorStatus::Down => PublicStatus::Down,
                    MonitorStatus::Pending => PublicStatus::Pending,
                    MonitorStatus::Paused => PublicStatus::Paused,
                }
            };
            statuses.push(status);
            let bars = buckets.remove(&entry.monitor).unwrap_or_default();
            monitors.push(public_monitor(
                entry.monitor,
                name,
                status,
                &bars,
                bucket_ms,
                now,
            ));
        }
        out_sections.push(PublicSection {
            name: section.name,
            monitors,
        });
    }
    let maintenance = windows
        .into_iter()
        .map(|w| public_maintenance(w, &names, now))
        .collect();
    Ok(PublicPage {
        slug: page.slug.clone(),
        title: page.title.clone(),
        description: page.description.clone(),
        bar_window: page.bar_window,
        status: overall(&statuses),
        subscriptions_available: page.subscriptions_enabled
            && state.dispatcher().email_configured(),
        generated_at: now,
        sections: out_sections,
        maintenance,
    })
}

fn public_monitor(
    id: MonitorId,
    name: String,
    status: PublicStatus,
    bars: &[RollupBucket],
    bucket_ms: i64,
    now: Timestamp,
) -> PublicMonitor {
    let mut total = Uptime::default();
    let mut time_up = 0f64;
    let mut observed = 0i64;
    for bar in bars {
        total.checks += bar.uptime.checks;
        total.up += bar.uptime.up;
        if let Some(ratio) = bar.uptime.ratio() {
            let start = bar.start.as_unix_millis();
            let end = start
                .saturating_add(bucket_ms)
                .min(now.as_unix_millis())
                .max(start);
            let length = end - start;
            observed += length;
            time_up += ratio * length as f64;
        }
    }
    PublicMonitor {
        id,
        name,
        status,
        uptime: UptimeView::from(total),
        time_up_ms: time_up.round().max(0.0) as u64,
        observed_ms: u64::try_from(observed).unwrap_or(0),
        bars: bars
            .iter()
            .map(|bar| PublicBar {
                start: bar.start,
                status: bar.status(),
                uptime: UptimeView::from(bar.uptime),
                maintenance_checks: bar.maintenance,
            })
            .collect(),
    }
}

fn public_maintenance(
    window: MaintenanceWindow,
    names: &HashMap<MonitorId, String>,
    now: Timestamp,
) -> PublicMaintenance {
    PublicMaintenance {
        state: WindowState::of(&window, now),
        monitors: window
            .monitors
            .iter()
            .filter_map(|id| names.get(id).cloned())
            .collect(),
        title: window.title,
        description: window.description,
        starts_at: window.starts_at,
        ends_at: window.ends_at,
    }
}

/// The page's overall status from its monitors'.
pub fn overall(statuses: &[PublicStatus]) -> OverallStatus {
    let checked: Vec<PublicStatus> = statuses
        .iter()
        .copied()
        .filter(|s| !matches!(s, PublicStatus::Paused))
        .collect();
    let down = checked.iter().filter(|s| **s == PublicStatus::Down).count();
    if down > 0 {
        let others_down_or_pending = checked
            .iter()
            .all(|s| matches!(s, PublicStatus::Down | PublicStatus::Pending));
        return if others_down_or_pending {
            OverallStatus::MajorOutage
        } else {
            OverallStatus::PartialOutage
        };
    }
    if checked.contains(&PublicStatus::Maintenance) {
        OverallStatus::Maintenance
    } else if !checked.is_empty() && checked.iter().all(|s| *s == PublicStatus::Up) {
        OverallStatus::Operational
    } else {
        OverallStatus::Unknown
    }
}

/// A published page by slug, or 404.
async fn published(state: &ApiState, slug: &str) -> Result<StatusPage, ApiError> {
    state
        .storage()
        .status_page_by_slug(slug)
        .await?
        .filter(|page| page.published)
        .ok_or_else(ApiError::not_found)
}

/// `GET /public/status-pages/{slug}`.
pub(super) async fn page(
    State(state): State<ApiState>,
    Path(slug): Path<String>,
) -> Result<Response, ApiError> {
    let page = published(&state, &slug).await?;
    let view = public_page(&state, &page).await?;
    let mut response = axum::Json(view).into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(CACHE_CONTROL),
    );
    Ok(response)
}

/// `{"email": "..."}`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubscribeInput {
    pub email: String,
}

/// `{"token": "..."}`, from a confirm or unsubscribe link.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenInput {
    pub token: String,
}

/// What a subscription request, confirmation or unsubscribe did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SubscriptionStatus {
    /// Check your inbox. Said whatever the address's state.
    Pending,
    Confirmed,
    Unsubscribed,
}

/// The response to a subscription request.
#[derive(Debug, Clone, Serialize)]
pub struct SubscriptionResult {
    pub status: SubscriptionStatus,
    /// The page subscribed to, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<PageRef>,
}

/// Enough of a page to link back to it.
#[derive(Debug, Clone, Serialize)]
pub struct PageRef {
    pub slug: String,
    pub title: String,
}

/// `POST /public/status-pages/{slug}/subscribe`: 202 whatever the address's
/// state.
pub(super) async fn subscribe_handler(
    State(state): State<ApiState>,
    parts: Parts,
    Path(slug): Path<String>,
    Json(input): Json<SubscribeInput>,
) -> Result<Response, ApiError> {
    let ip = client_ip(state.config(), &parts.headers, &parts.extensions);
    let page = published(&state, &slug).await?;
    subscribe(&state, &page, &input.email, ip).await?;
    let result = SubscriptionResult {
        status: SubscriptionStatus::Pending,
        page: None,
    };
    Ok((StatusCode::ACCEPTED, axum::Json(result)).into_response())
}

/// Asks to subscribe `email` to a published page, from a visitor at `ip`.
/// Succeeds the same way whether the address is new, pending or confirmed;
/// a confirmation email, when due, is sent in the background.
///
/// 403 `subscriptions_unavailable` when the page does not offer
/// subscriptions, 403 `subscriptions_full` at the account's subscriber
/// limit, 422 for an implausible address, 429 past the rate limits.
pub async fn subscribe(
    state: &ApiState,
    page: &StatusPage,
    email: &str,
    ip: IpAddr,
) -> Result<(), ApiError> {
    if !page.published {
        return Err(ApiError::not_found());
    }
    if !page.subscriptions_enabled || !state.dispatcher().email_configured() {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "subscriptions_unavailable",
            "this status page does not offer email updates",
        ));
    }
    let now = state.now();
    let limiters = state.limiters();
    limiters
        .subscribe_ip
        .take(&ip, now)
        .map_err(ApiError::rate_limited)?;
    limiters
        .subscribe_page
        .take(&page.id.0, now)
        .map_err(ApiError::rate_limited)?;
    // Refused alike for every address, so a full page reveals nothing
    // about who is subscribed, and no confirmation goes out for a
    // subscription that could not be confirmed.
    room_for_subscriber(state, page.account).await?;

    let mut nonce = [0u8; 16];
    getrandom::fill(&mut nonce).map_err(|error| ApiError::log("no randomness", error))?;
    let subscription = state
        .storage()
        .subscribe(page.account, page.id, email.trim(), &nonce, now)
        .await?;
    let subscriber = match subscription {
        Subscription::Confirmed(_) => return Ok(()),
        Subscription::Created(s) | Subscription::Pending(s) => s,
    };
    // Whether the cooldown has passed is left to the claim, which judges it
    // on the database's clock, as it stored the last send time.
    let signer = state.link_signer().await?;
    let ttl =
        i64::try_from(state.config().subscription_confirm_ttl.as_millis()).unwrap_or(i64::MAX);
    let expires = Timestamp::from_unix_millis(now.as_unix_millis().saturating_add(ttl));
    let token = signer.sign(
        LinkPurpose::Confirm,
        subscriber.id.0,
        &subscriber.token_nonce,
        Some(expires),
    );
    let Some(link) = confirm_url(&state.config().base_url, &token) else {
        return Err(ApiError::log(
            "could not build a confirmation link",
            "bad base URL",
        ));
    };
    let message = confirmation_email(&subscriber.email, &page.title, &link);
    let state = state.clone();
    tokio::spawn(async move {
        send_confirmation(&state, &subscriber, &message).await;
    });
    Ok(())
}

/// Sends a confirmation email within the account's email limit and logs
/// it. The send is claimed in storage first, which records its time: only
/// one of several requests sends, the subscriber is not pruned while the
/// link is on its way, and nothing goes to one already gone. A failed send
/// gives the claim back, so the visitor can ask again.
async fn send_confirmation(
    state: &ApiState,
    subscriber: &Subscriber,
    message: &uptimefish_notify::OutgoingEmail,
) {
    let pauses = state.email_pauses();
    let _finished = pauses.finished_guard();
    let storage = state.storage();
    let account = subscriber.account;
    Pause::pass(pauses.before_claim.as_ref()).await;
    // Claimed before the email is reserved, so a request refused by the
    // cooldown never holds one of the account's emails. The claim reads the
    // database's clock once it holds the subscriber's row, after any wait
    // for a lock, and both compares that reading with the cooldown and
    // stores it as the send time. The rest of the API uses its own clock.
    let at = match storage
        .claim_confirmation(subscriber.id, state.claim_clock(), RESEND_INTERVAL)
        .await
    {
        Ok(Some(at)) => at,
        // Sent by another request, confirmed or gone meanwhile.
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(%error, "could not claim a confirmation email; not sending it");
            return;
        }
    };
    Pause::pass(pauses.after_claim.as_ref()).await;
    let give_back = || give_back(state, subscriber, at);
    // The email counts toward this reading's month and is logged at it.
    let now = state.now();
    let reservation = state.reserve_email(account, now).await;
    Pause::pass(pauses.reserved.as_ref()).await;
    let Some(reservation) = reservation else {
        tracing::info!(
            account = account.0,
            "monthly email limit reached; confirmation email not sent"
        );
        // Not sent, so the visitor can ask again.
        give_back().await;
        return;
    };
    let result = tokio::time::timeout(
        SEND_TIMEOUT,
        state.dispatcher().send_email(account.get(), message),
    )
    .await;
    let error_code = match &result {
        Ok(Ok(())) => None,
        Ok(Err(error)) => Some(error.code().to_owned()),
        Err(_) => Some("timeout".to_owned()),
    };
    // Not sent: the email goes back to the account and the claim to the
    // visitor, neither held up by the other or by the log. The email waits
    // only for the book, which a new reservation needs anyway.
    let reservation = match &error_code {
        Some(code) => {
            tracing::warn!(code, "confirmation email failed");
            tokio::join!(reservation.release(), give_back());
            None
        }
        None => Some(reservation),
    };
    let delivery = NewDelivery {
        account,
        channel: None,
        incident: None,
        channel_kind: EMAIL_KIND.to_owned(),
        event: CONFIRMATION_EVENT.to_owned(),
        at: now,
        ok: error_code.is_none(),
        error_code,
        key: DeliveryKey::random(),
        outbox: None,
        lease_epoch: None,
        subscriber: None,
    };
    match reservation {
        Some(reservation) => state.log_email(reservation, &delivery).await,
        None => state.log_unsent_email(&delivery).await,
    }
}

/// Waits before each try to give back an unsent confirmation's claim.
const GIVE_BACK_TRIES: [Duration; 3] = [
    Duration::ZERO,
    Duration::from_millis(250),
    Duration::from_secs(1),
];

/// Gives back the claim of a confirmation that was not sent, which stored
/// `at` as the send time, so the visitor can ask again at once. Tried a few
/// times over a second or so; if storage is down for longer, the claim
/// stays and the visitor can ask again once the cooldown expires, within
/// [`RESEND_INTERVAL`].
async fn give_back(state: &ApiState, subscriber: &Subscriber, at: Timestamp) {
    for wait in GIVE_BACK_TRIES {
        tokio::time::sleep(wait).await;
        let result = if state.email_pauses().take_give_back_failure() {
            Err("injected".to_owned())
        } else {
            state
                .storage()
                .unclaim_confirmation(subscriber.id, at, subscriber.confirmation_sent_at)
                .await
                .map_err(|error| error.to_string())
        };
        match result {
            Ok(()) => return,
            Err(error) => tracing::debug!(%error, "could not give back a confirmation email"),
        }
    }
    tracing::warn!(
        "could not give back a confirmation email; it can be asked for again once the cooldown ends"
    );
}

/// The subscriber a link names, checked against its purpose. 400
/// `invalid_link` for a malformed, forged or dead link; 410 `link_expired`
/// for an expired one.
async fn linked(
    state: &ApiState,
    token: &str,
    purpose: LinkPurpose,
) -> Result<Option<Subscriber>, ApiError> {
    let invalid = invalid_link;
    if token.len() > MAX_LINK_TOKEN_BYTES {
        return Err(invalid());
    }
    let parsed = LinkToken::parse(token).map_err(|_| invalid())?;
    let Some(subscriber) = state
        .storage()
        .subscriber(uptimefish_storage::SubscriberId(parsed.subscriber))
        .await?
    else {
        return Ok(None);
    };
    let signer = state.link_signer().await?;
    match signer.verify(&parsed, purpose, &subscriber.token_nonce, state.now()) {
        Ok(()) => Ok(Some(subscriber)),
        Err(LinkError::Expired) => Err(ApiError::new(
            StatusCode::GONE,
            "link_expired",
            "this link has expired; subscribe again for a new one",
        )),
        Err(LinkError::Invalid) => Err(invalid()),
    }
}

fn invalid_link() -> ApiError {
    ApiError::new(
        StatusCode::BAD_REQUEST,
        "invalid_link",
        "this link is not valid",
    )
}

async fn page_ref(state: &ApiState, subscriber: &Subscriber) -> Result<PageRef, ApiError> {
    let page = state
        .storage()
        .status_page(subscriber.account, subscriber.page)
        .await?;
    Ok(PageRef {
        slug: page.slug,
        title: page.title,
    })
}

/// 403 `subscriptions_full` when the account has as many confirmed
/// subscribers as its limits allow. The visitor is not told the limit,
/// which is the page owner's business.
async fn room_for_subscriber(state: &ApiState, account: AccountId) -> Result<(), ApiError> {
    let limits = &state.config().limits;
    if limits.max_subscribers.is_none() {
        return Ok(());
    }
    let existing = state.storage().count_subscribers(account).await?;
    limits.allow_new_subscriber(existing).map_err(|_| {
        ApiError::new(
            StatusCode::FORBIDDEN,
            "subscriptions_full",
            "this status page is not taking new subscribers right now",
        )
    })
}

/// Confirms the subscription a confirmation link names. A link whose
/// subscriber is gone is 400 `invalid_link`; one that would take the
/// account past its subscriber limit is 403 `subscriptions_full`, and
/// stays usable once there is room. Confirming again succeeds.
pub async fn confirm(state: &ApiState, token: &str) -> Result<SubscriptionResult, ApiError> {
    let Some(subscriber) = linked(state, token, LinkPurpose::Confirm).await? else {
        return Err(invalid_link());
    };
    if !subscriber.is_confirmed() {
        Pause::pass(state.email_pauses().before_room_check.as_ref()).await;
        if let Err(full) = room_for_subscriber(state, subscriber.account).await {
            // The same link may have been confirmed meanwhile, which then
            // took the last place; confirming again still succeeds.
            let now_confirmed = state
                .storage()
                .subscriber(subscriber.id)
                .await?
                .is_some_and(|s| s.is_confirmed());
            if !now_confirmed {
                return Err(full);
            }
        }
    }
    let subscriber = state
        .storage()
        .confirm_subscriber(subscriber.id, state.now())
        .await?;
    Ok(SubscriptionResult {
        status: SubscriptionStatus::Confirmed,
        page: Some(page_ref(state, &subscriber).await?),
    })
}

/// Ends the subscription an unsubscribe link names. Succeeds again for one
/// already ended.
pub async fn unsubscribe(state: &ApiState, token: &str) -> Result<SubscriptionResult, ApiError> {
    let page = match linked(state, token, LinkPurpose::Unsubscribe).await? {
        Some(subscriber) => {
            let page = page_ref(state, &subscriber).await.ok();
            state.storage().delete_subscriber(subscriber.id).await?;
            page
        }
        None => None,
    };
    Ok(SubscriptionResult {
        status: SubscriptionStatus::Unsubscribed,
        page,
    })
}

/// `POST /public/subscriptions/confirm`.
pub(super) async fn confirm_handler(
    State(state): State<ApiState>,
    Json(input): Json<TokenInput>,
) -> Result<Response, ApiError> {
    Ok(axum::Json(confirm(&state, &input.token).await?).into_response())
}

/// `POST /public/subscriptions/unsubscribe`.
pub(super) async fn unsubscribe_handler(
    State(state): State<ApiState>,
    Json(input): Json<TokenInput>,
) -> Result<Response, ApiError> {
    Ok(axum::Json(unsubscribe(&state, &input.token).await?).into_response())
}

/// `POST /public/subscriptions/unsubscribe/{token}`: RFC 8058 one-click
/// unsubscribe from a mail client. The form body is not read.
pub(super) async fn one_click_handler(
    State(state): State<ApiState>,
    Path(token): Path<String>,
) -> Result<Response, ApiError> {
    Ok(axum::Json(unsubscribe(&state, &token).await?).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overall_status() {
        use PublicStatus::*;
        assert_eq!(overall(&[Up, Up]), OverallStatus::Operational);
        assert_eq!(overall(&[Up, Down]), OverallStatus::PartialOutage);
        assert_eq!(overall(&[Down, Paused]), OverallStatus::MajorOutage);
        assert_eq!(overall(&[Up, Maintenance]), OverallStatus::Maintenance);
        assert_eq!(overall(&[Up, Pending]), OverallStatus::Unknown);
        assert_eq!(overall(&[]), OverallStatus::Unknown);
        assert_eq!(overall(&[Paused]), OverallStatus::Unknown);
    }

    #[test]
    fn time_up_counts_the_current_bar_to_now() {
        let bars = [
            RollupBucket {
                start: Timestamp::from_unix_millis(0),
                uptime: Uptime { checks: 4, up: 3 },
                maintenance: 0,
            },
            RollupBucket {
                start: Timestamp::from_unix_millis(HOUR_MS),
                uptime: Uptime { checks: 0, up: 0 },
                maintenance: 2,
            },
            RollupBucket {
                start: Timestamp::from_unix_millis(2 * HOUR_MS),
                uptime: Uptime { checks: 2, up: 2 },
                maintenance: 0,
            },
        ];
        let now = Timestamp::from_unix_millis(2 * HOUR_MS + 600_000);
        let monitor = public_monitor(
            MonitorId(1),
            "a".into(),
            PublicStatus::Up,
            &bars,
            HOUR_MS,
            now,
        );
        assert_eq!(monitor.observed_ms, (HOUR_MS + 600_000) as u64);
        assert_eq!(monitor.time_up_ms, (HOUR_MS * 3 / 4 + 600_000) as u64);
        assert_eq!(monitor.bars[1].status, BarStatus::Maintenance);
    }
}
