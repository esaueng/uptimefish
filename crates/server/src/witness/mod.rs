//! The witness client: holds this node's alert lease and reports its figures.
//!
//! The witness is a small service that grants one node at a time an "alert
//! lease", so that of two nodes only one sends alerts. Because each node
//! polls it every few seconds, it also records when each node last called,
//! which an outside watchdog reads as the node's heartbeat. A node has its
//! own bearer token, which tells the witness which node is calling.
//!
//! With a `[witness]` section, [`Witness::spawn`] starts a task that, every
//! `ttl_ms / 3` (20 s before the first grant):
//!
//! - renews with `POST /v1/lease {"epoch": n}` while it holds the lease,
//!   and acquires with `POST /v1/lease {}` otherwise;
//! - keeps one request in flight and gives up on it after 10 s;
//! - on `200`, holds the lease, and may send alerts until
//!   `t0 + ttl_ms - 5 s`, where `t0` is when the request started;
//! - on `409`, does not hold it, whatever the body says or however much of
//!   it arrives. After an acquire whose reply was lost, the witness answers
//!   `409` naming this node as the holder until that grant lapses; the
//!   client waits like any other node;
//! - on a timeout, a network error, any other status or a `200` that is not
//!   a grant, keeps what it had (a held lease is still renewed with its
//!   epoch) and marks the witness unreachable.
//!
//! It logs each change once: lease acquired (with its epoch), lease lost,
//! witness unreachable, witness reachable again. On a graceful shutdown it
//! lets a lease request in flight finish, for up to 3 s, so a grant it
//! brings is not lost. It then releases a held lease with
//! `POST /v1/lease/release {"epoch": n}`, giving up after another 3 s, so
//! another node or a restarted process can take it at once instead of
//! waiting for it to lapse.
//!
//! The current [`WitnessState`] is published on a `watch` channel. Nothing
//! reads it yet: alerts do not depend on the lease while there is one node.
//! Asking the other node over WireGuard while the witness is unreachable
//! (rule 5 of the protocol) is not implemented either.
//!
//! # Figures
//!
//! Every lease request also carries
//! `"stats": {"results_per_minute": r, "expected_per_minute": e}`, which the
//! watchdog compares: it pages when `r < 0.5 * e` while `e >= 1`.
//!
//! Both cover the same monitors and the same window, so that a healthy
//! node reports `r` close to `e` even while monitors are being added,
//! paused or resumed (see [`FiguresWindow`]):
//!
//! - the monitors are those with an active check booked: not paused, with a
//!   check type the node can run, in a maintenance window or not. Heartbeat
//!   monitors count in neither figure, as they store a result only when a
//!   ping is overdue (see [`Throughput`]);
//! - the window is the last 5 minutes, or the time since the engine started
//!   scheduling while that is shorter. Until the engine has loaded its
//!   monitors and the window is a minute long, the figures are left out, so
//!   an engine stuck at startup shows as a node sending no figures rather
//!   than a healthy `0 / 0`;
//! - `results_per_minute` is the number of check results stored in the
//!   window, divided by its length in minutes. A result counts only once
//!   its write succeeds, so a failing database shows as a drop;
//! - `expected_per_minute` is the number of results the schedule called for
//!   in the window, divided the same way: the average over the window of
//!   the sum of `60 / interval` over the booked checks.
//!
//! Monitors with intervals near the 5-minute window or longer make both
//! figures lumpy; the watchdog's 0.5 factor and its `expected >= 1` floor
//! allow for that.

mod rate;

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use reqwest::header::{AUTHORIZATION, HeaderValue};
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uptimefish_engine::{EngineHandle, Throughput};
use url::Url;

use crate::config::WitnessConfig;

pub use rate::FiguresWindow;

/// How often to poll before the witness has said how long a lease lasts.
pub const FIRST_POLL_EVERY: Duration = Duration::from_secs(20);
/// Longest one lease request may take.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// At shutdown, the longest to wait for a lease request in flight, and
/// then the longest the release may take.
pub const RELEASE_TIMEOUT: Duration = Duration::from_secs(3);
/// How long before the lease ends a holder stops sending alerts, so its
/// deadline always passes before the witness lets another node in.
pub const DEADLINE_MARGIN: Duration = Duration::from_secs(5);
/// The figures cover this much of the recent past.
pub const STATS_WINDOW: Duration = Duration::from_secs(5 * 60);
/// The figures are left out until their window is this long.
pub const STATS_MIN_SPAN: Duration = Duration::from_secs(60);
/// The shortest poll interval, whatever lease length the witness reports.
const MIN_POLL_EVERY: Duration = Duration::from_secs(1);
/// The most of a reply body that is read.
const MAX_REPLY_BYTES: usize = 16 * 1024;

/// What the node knows about its lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lease {
    /// No definite answer from the witness yet.
    Unknown,
    /// This node holds the lease with `epoch`. It may send alerts until
    /// `until`, a deadline that passes before the witness would let another
    /// node take over, measured from when the granting request started.
    Held { epoch: u64, until: Instant },
    /// The witness refused: another node holds the lease, or a grant whose
    /// reply this node never got has yet to lapse.
    NotHeld,
}

/// The client's view of the witness, published after every request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WitnessState {
    /// The last definite answer. While the witness is unreachable, a held
    /// lease stays held here, past `until`, until the witness answers.
    pub lease: Lease,
    /// Whether the last request got a definite answer, `200` or `409`.
    /// `None` before the first request finishes.
    pub reachable: Option<bool>,
}

impl WitnessState {
    const START: Self = Self {
        lease: Lease::Unknown,
        reachable: None,
    };

    /// The epoch of the lease this node holds, if any.
    pub fn held_epoch(&self) -> Option<u64> {
        match self.lease {
            Lease::Held { epoch, .. } => Some(epoch),
            Lease::Unknown | Lease::NotHeld => None,
        }
    }
}

/// Where the figures come from: the engine, or a fake in tests.
pub trait Figures: Send + Sync + 'static {
    /// The engine's running totals, now.
    fn throughput(&self) -> Throughput;
}

impl Figures for EngineHandle {
    fn throughput(&self) -> Throughput {
        EngineHandle::throughput(self)
    }
}

/// The figures sent with each lease request.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Stats {
    pub results_per_minute: f64,
    pub expected_per_minute: f64,
}

/// The client could not be built.
#[derive(Debug, Error)]
pub enum BuildError {
    #[error("could not build the HTTP client")]
    Http(#[source] reqwest::Error),
    /// Not possible with a validated config, which allows only printable
    /// ASCII. The token is not repeated.
    #[error("the witness token cannot be sent in a header")]
    Token,
}

/// Timings, shortened in tests.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Timing {
    pub first_poll_every: Duration,
    pub min_poll_every: Duration,
    pub request_timeout: Duration,
    pub release_timeout: Duration,
    pub deadline_margin: Duration,
    pub stats_window: Duration,
    pub stats_min_span: Duration,
}

impl Timing {
    const DEFAULT: Self = Self {
        first_poll_every: FIRST_POLL_EVERY,
        min_poll_every: MIN_POLL_EVERY,
        request_timeout: REQUEST_TIMEOUT,
        release_timeout: RELEASE_TIMEOUT,
        deadline_margin: DEADLINE_MARGIN,
        stats_window: STATS_WINDOW,
        stats_min_span: STATS_MIN_SPAN,
    };
}

/// A running witness client.
pub struct Witness {
    url: Url,
    state: watch::Receiver<WitnessState>,
    stop: CancellationToken,
    task: JoinHandle<()>,
    release_timeout: Duration,
}

impl fmt::Debug for Witness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Witness")
            .field("url", &self.url.as_str())
            .field("state", &*self.state.borrow())
            .finish_non_exhaustive()
    }
}

impl Witness {
    /// Starts polling the witness in `config`, reporting `figures`.
    pub fn spawn(config: &WitnessConfig, figures: Arc<dyn Figures>) -> Result<Self, BuildError> {
        Self::spawn_with(config, figures, Timing::DEFAULT)
    }

    pub(crate) fn spawn_with(
        config: &WitnessConfig,
        figures: Arc<dyn Figures>,
        timing: Timing,
    ) -> Result<Self, BuildError> {
        let client = WitnessClient::new(config, timing)?;
        let (tx, state) = watch::channel(WitnessState::START);
        let stop = CancellationToken::new();
        let task = tokio::spawn(run(client, figures, tx, stop.clone(), timing));
        Ok(Self {
            url: config.url.clone(),
            state,
            stop,
            task,
            release_timeout: timing.release_timeout,
        })
    }

    /// The current state, updated after every request. Cheap to clone and
    /// to read with `borrow`.
    pub fn state(&self) -> watch::Receiver<WitnessState> {
        self.state.clone()
    }

    /// Stops polling, letting a request in flight finish for up to
    /// [`RELEASE_TIMEOUT`], and releases the lease if this node holds it,
    /// waiting up to as long again. Call it once alerts have stopped.
    pub async fn shut_down(self) {
        self.stop.cancel();
        let mut task = self.task;
        // Both steps have their own timeouts; this only guards against a
        // task that never gets to them.
        let limit = 2 * self.release_timeout + Duration::from_secs(1);
        match tokio::time::timeout(limit, &mut task).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::error!(%error, "the witness client failed"),
            Err(_) => {
                tracing::warn!("the witness client did not stop in time");
                task.abort();
            }
        }
    }
}

/// A definite answer to a lease request.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Reply {
    /// `200`: this node holds the lease.
    Granted { epoch: u64, ttl: Duration },
    /// `409`: it does not.
    Refused { holder: Option<String> },
}

/// The body of a `200` to a lease request.
#[derive(Debug, Deserialize)]
struct Grant {
    held: bool,
    epoch: u64,
    ttl_ms: u64,
}

/// The part of a `409`'s body that is logged, if it can be read.
#[derive(Debug, Deserialize)]
struct Refusal {
    holder: Option<String>,
}

/// The lease requests themselves.
struct WitnessClient {
    http: Client,
    lease_url: Url,
    release_url: Url,
    /// `Bearer <token>`, marked sensitive so it is never logged.
    authorization: HeaderValue,
    timing: Timing,
}

impl WitnessClient {
    fn new(config: &WitnessConfig, timing: Timing) -> Result<Self, BuildError> {
        let http = Client::builder()
            .user_agent(concat!("UptimeFish/", env!("CARGO_PKG_VERSION")))
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .referer(false)
            .connection_verbose(false)
            .build()
            .map_err(BuildError::Http)?;
        let mut authorization = HeaderValue::from_str(&format!("Bearer {}", config.token.expose()))
            .map_err(|_| BuildError::Token)?;
        authorization.set_sensitive(true);
        Ok(Self {
            http,
            lease_url: endpoint(&config.url, "v1/lease"),
            release_url: endpoint(&config.url, "v1/lease/release"),
            authorization,
            timing,
        })
    }

    /// Renews `epoch`, or acquires without one.
    async fn lease(&self, epoch: Option<u64>, stats: Option<Stats>) -> Result<Reply, String> {
        let mut body = serde_json::Map::new();
        if let Some(epoch) = epoch {
            body.insert("epoch".into(), epoch.into());
        }
        if let Some(stats) = stats {
            body.insert(
                "stats".into(),
                serde_json::to_value(stats).map_err(|e| e.to_string())?,
            );
        }
        let (status, bytes) = self
            .post(&self.lease_url, body, self.timing.request_timeout)
            .await?;
        match status {
            // The status alone refuses: the body only names the holder for
            // the log, and may be cut short or malformed.
            StatusCode::CONFLICT => Ok(Reply::Refused {
                holder: serde_json::from_slice::<Refusal>(&bytes)
                    .ok()
                    .and_then(|r| r.holder),
            }),
            // A grant must be complete to be trusted.
            StatusCode::OK => match serde_json::from_slice::<Grant>(&bytes) {
                Ok(Grant {
                    held: true,
                    epoch,
                    ttl_ms,
                }) if epoch >= 1 && ttl_ms >= 1 => Ok(Reply::Granted {
                    epoch,
                    ttl: Duration::from_millis(ttl_ms),
                }),
                _ => Err("the witness answered 200 without a valid grant".into()),
            },
            _ => Err(format!("the witness answered {status}")),
        }
    }

    /// Gives up `epoch`. `Ok(false)` if it was no longer held.
    async fn release(&self, epoch: u64) -> Result<bool, String> {
        let mut body = serde_json::Map::new();
        body.insert("epoch".into(), epoch.into());
        let (status, _) = self
            .post(&self.release_url, body, self.timing.release_timeout)
            .await?;
        match status {
            StatusCode::OK => Ok(true),
            StatusCode::CONFLICT => Ok(false),
            _ => Err(format!("the witness answered {status}")),
        }
    }

    /// Sends `body` to `url`, and returns the status and as much of the
    /// reply body as arrives by `timeout`. Only a request that gets no
    /// status in time, or fails before one, is an error: the status alone
    /// carries the answer.
    async fn post(
        &self,
        url: &Url,
        body: serde_json::Map<String, serde_json::Value>,
        timeout: Duration,
    ) -> Result<(StatusCode, Vec<u8>), String> {
        let deadline = Instant::now() + timeout;
        let request = self
            .http
            .post(url.clone())
            .header(AUTHORIZATION, self.authorization.clone())
            .json(&body)
            .send();
        let mut response = match tokio::time::timeout_at(deadline, request).await {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => return Err(describe(error)),
            Err(_) => return Err(format!("no answer within {} s", timeout.as_secs_f64())),
        };
        let status = response.status();
        let mut bytes = Vec::new();
        // A body cut short, by an error or the deadline, is kept as far as
        // it got.
        while let Ok(Ok(Some(chunk))) = tokio::time::timeout_at(deadline, response.chunk()).await {
            if bytes.len() + chunk.len() > MAX_REPLY_BYTES {
                break;
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok((status, bytes))
    }
}

/// A request error in a few words. Neither the URL nor the error carries
/// the token, which is only ever in a sensitive header.
fn describe(error: reqwest::Error) -> String {
    if error.is_connect() {
        "could not connect".into()
    } else {
        crate::report(&error.without_url())
    }
}

/// `path` under the base URL, which may or may not end in a slash.
fn endpoint(base: &Url, path: &str) -> Url {
    let mut base = base.clone();
    if !base.path().ends_with('/') {
        let with_slash = format!("{}/", base.path());
        base.set_path(&with_slash);
    }
    base.join(path).expect("a relative path joins any base URL")
}

/// Polls until `stop`, then releases a held lease.
async fn run(
    client: WitnessClient,
    figures: Arc<dyn Figures>,
    state: watch::Sender<WitnessState>,
    stop: CancellationToken,
    timing: Timing,
) {
    let mut window = FiguresWindow::new(timing.stats_window, timing.stats_min_span);
    let mut poll_every = timing.first_poll_every;
    let mut current = WitnessState::START;
    loop {
        let t0 = Instant::now();
        let stats = window.sample(t0, figures.throughput()).map(|stats| Stats {
            results_per_minute: round(stats.results_per_minute),
            expected_per_minute: round(stats.expected_per_minute),
        });
        let held = current.held_epoch();
        let request = client.lease(held, stats);
        tokio::pin!(request);
        let reply = tokio::select! {
            biased;
            reply = &mut request => reply,
            () = stop.cancelled() => {
                // Let it finish, briefly: an acquire may bring a grant
                // that should be released rather than left to lapse.
                match tokio::time::timeout(timing.release_timeout, &mut request).await {
                    Ok(reply) => reply,
                    // A renewal cut short keeps its epoch; an acquire's
                    // grant, if any, is left to lapse.
                    Err(_) => break,
                }
            }
        };
        let next = match reply {
            Ok(Reply::Granted { epoch, ttl }) => {
                if held != Some(epoch) {
                    tracing::info!(epoch, "witness: alert lease acquired");
                }
                poll_every = (ttl / 3).max(timing.min_poll_every);
                let until = t0 + ttl.saturating_sub(timing.deadline_margin);
                answered(current, Lease::Held { epoch, until })
            }
            Ok(Reply::Refused { holder }) => {
                match current.lease {
                    Lease::Held { epoch, .. } => tracing::warn!(
                        epoch,
                        holder = holder.as_deref().unwrap_or("unknown"),
                        "witness: alert lease lost"
                    ),
                    Lease::Unknown => tracing::info!(
                        holder = holder.as_deref().unwrap_or("unknown"),
                        "witness: alert lease not granted; waiting for it"
                    ),
                    Lease::NotHeld => {}
                }
                answered(current, Lease::NotHeld)
            }
            Err(reason) => {
                if current.reachable != Some(false) {
                    tracing::warn!(%reason, "witness: unreachable");
                }
                WitnessState {
                    lease: current.lease,
                    reachable: Some(false),
                }
            }
        };
        current = next;
        state.send_replace(current);
        tokio::select! {
            biased;
            () = stop.cancelled() => break,
            () = tokio::time::sleep_until(t0 + poll_every) => {}
        }
    }

    if let Some(epoch) = current.held_epoch() {
        match client.release(epoch).await {
            Ok(true) => tracing::info!(epoch, "witness: alert lease released"),
            Ok(false) => tracing::info!(epoch, "witness: alert lease had already lapsed"),
            Err(reason) => {
                tracing::warn!(epoch, %reason, "witness: could not release the alert lease");
            }
        }
        state.send_replace(WitnessState {
            lease: Lease::NotHeld,
            reachable: current.reachable,
        });
    }
}

/// The state after a definite answer, logging a witness that is back.
fn answered(current: WitnessState, lease: Lease) -> WitnessState {
    if current.reachable == Some(false) {
        tracing::info!("witness: reachable again");
    }
    WitnessState {
        lease,
        reachable: Some(true),
    }
}

/// Three decimal places are plenty, and keep the request readable.
fn round(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

#[cfg(test)]
mod tests;
