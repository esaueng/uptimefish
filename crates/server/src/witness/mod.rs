//! The witness client: holds this node's alert lease and reports its figures.
//!
//! The witness is a small service that grants one node at a time an "alert
//! lease", so that of two nodes only one sends alerts. Because each node
//! polls it every few seconds, it also records when each node last called,
//! which an outside watchdog reads as the node's heartbeat. A node has its
//! own bearer token, which tells the witness which node is calling.
//!
//! With a `[witness]` section, [`Witness::spawn`] starts a task that
//! sends its first request at once, then one every `ttl_ms / 3` (20 s
//! before the first grant), or every 2 s while this node sends without a
//! grant (see [Roles](#roles)). It:
//!
//! - renews with `POST /v1/lease {"epoch": n}` while it holds the lease,
//!   and acquires with `POST /v1/lease {}` otherwise;
//! - keeps one request in flight and gives up on it after 10 s;
//! - on `200`, holds the lease, and may send alerts until
//!   `t0 + ttl_ms - 5 s`, where `t0` is when the request started;
//! - on `409`, does not hold it, from the moment the status arrives,
//!   whatever the body says and before reading it. After an acquire whose reply was lost, the witness answers
//!   `409` naming this node as the holder until that grant lapses; the
//!   client waits like any other node. A `409` to a renewal that names no
//!   holder means the lease lapsed with nobody holding it, so the client
//!   acquires again at once rather than at its next poll;
//! - on any other status below `500` but `429`, such as `401` or `403` for a
//!   wrong or rotated token, `400`, `404`, or an unexpected `2xx` or `3xx`,
//!   also does not hold it: the witness answered, and did not grant. The
//!   node goes passive, and does not take over by rule 5, until the witness
//!   grants it the lease. The status is logged as an error;
//! - on a timeout, a network error, a `5xx`, a `429` (try later, as when
//!   rate-limited), or a `200` that is not a grant
//!   or whose body does not arrive whole, keeps what it had (a held lease
//!   is still renewed with its epoch) and marks the witness unreachable.
//!
//! It logs each change once: lease acquired (with its epoch), lease lost,
//! request rejected (with its status), witness unreachable, witness
//! reachable again. On a graceful shutdown it
//! starts no new request, and lets one in flight finish, for up to 3 s, so
//! a grant it brings is not lost. It then releases a held lease with
//! `POST /v1/lease/release {"epoch": n}`, giving up after another 3 s, so
//! another node or a restarted process can take it at once instead of
//! waiting for it to lapse.
//!
//! The current [`WitnessState`] is published on a `watch` channel. The
//! [`supervisor`](crate::supervisor) reads it to run the check engine only
//! while this node may send alerts, and `/readyz` reports it.
//!
//! # Roles
//!
//! [`WitnessState::role`] says what the node does:
//!
//! - `active` while it holds the lease, until its deadline;
//! - `active_without_lease` by rule 5 of the protocol, while the witness
//!   cannot be reached: at once for a node that held the lease at its last
//!   definite answer, once its deadline has passed; and for one that did
//!   not, once the witness has been unreachable for 2 minutes in a row,
//!   counted from the start of the first request without an answer. Rule 5
//!   asks the other node first; with no peer to ask yet, this node takes it
//!   as not answering. Either way the node polls every 2 s, takes the lease
//!   as soon as the witness grants it, and turns passive at its first
//!   `409` or other refusal;
//! - `passive` once the witness has refused it, with a `409` or another
//!   status below `500` but `429`, or when its deadline passed
//!   while the witness still counted as reachable (only a stalled client
//!   leaves that);
//! - `starting` before the first definite answer, for up to 2 minutes.
//!
//! An active node checks and sends alerts; the others do neither.
//!
//! # Figures
//!
//! Every lease request also carries
//! `"stats": {"results_per_minute": r, "expected_per_minute": e}`, which the
//! watchdog compares: it pages when `r < 0.5 * e` while `e >= 1`, or when a
//! node sends no figures for 3 minutes. A passive node runs no engine and
//! sends `0 / 0`, idle and healthy. Otherwise the figures come from the
//! engine that runs, as follows; an engine started on a new grant starts
//! its window afresh, so no slot counts while no engine ran.
//!
//! Both count the same slots of the schedule, so that a healthy node
//! reports `r` equal to `e` however many monitors it has, however long
//! their checks take, and while monitors are being added, paused or
//! resumed (see [`Throughput`]):
//!
//! - the slots are those of the monitors with an active check booked: not
//!   paused, with a check type the node can run, in a maintenance window or
//!   not. Heartbeat monitors count in neither figure, as they store a
//!   result only when a ping is overdue;
//! - the window is the 5 minutes of slot times that ended
//!   [`SETTLE`](uptimefish_engine::SETTLE), 90 s, ago: long enough for a
//!   check at the longest timeout to have run and stored its result. While
//!   the engine has been scheduling for less than that, the window starts
//!   when it did. Until the engine has loaded its monitors and the window
//!   is a minute long, 2½ minutes after it starts, the figures are left
//!   out, so an engine stuck at startup shows as a node sending no figures
//!   rather than a healthy `0 / 0`;
//! - `expected_per_minute` is the number of slots in the window, divided by
//!   its length in minutes. A slot counts whether or not its check runs, so
//!   a task that is stuck, or whose checks panic, still adds its slots. A
//!   slot never started because the monitor was paused, edited or removed
//!   first was never owed, and does not count;
//! - `results_per_minute` is the number of those slots whose result was
//!   stored, divided the same way. A result counts for the slot its check
//!   ran for, whenever its write succeeds, so a failing database shows as a
//!   drop, and a slow check does not move its result into another window.
//!
//! One monitor checked every minute reads exactly `1` expected a minute.
//!
//! Known limit: if a monitor's state write stalls for minutes, for example
//! behind a database lock, while that monitor is paused, its checks still
//! count as expected until the write finishes. The figures then show them
//! missing, and the watchdog can page falsely. It clears once the write
//! completes: the pause is then applied, and the slots it left unrun are
//! no longer counted.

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
/// The figures cover this much of the schedule, ending
/// [`SETTLE`](uptimefish_engine::SETTLE) ago.
pub const STATS_WINDOW: Duration = Duration::from_secs(5 * 60);
/// The figures are left out until their window is this long.
pub const STATS_MIN_SPAN: Duration = Duration::from_secs(60);
/// How long the witness must have been unreachable before a node that did
/// not hold the lease starts sending without it (rule 5).
pub const TAKEOVER_AFTER: Duration = Duration::from_secs(120);
/// How often a node sending without a grant polls the witness.
pub const UNGRANTED_POLL_EVERY: Duration = Duration::from_secs(2);
/// The shortest poll interval, whatever lease length the witness reports.
const MIN_POLL_EVERY: Duration = Duration::from_secs(1);
/// The most of a reply body that is read.
const MAX_REPLY_BYTES: usize = 16 * 1024;
/// How long to wait for a `409`'s body, only to log the holder. The lease
/// is already dropped by then.
const HOLDER_READ_TIMEOUT: Duration = Duration::from_secs(1);

/// What the node knows about its lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lease {
    /// No definite answer from the witness yet.
    Unknown,
    /// This node holds the lease with `epoch`. It may send alerts until
    /// `until`, a deadline that passes before the witness would let another
    /// node take over, measured from when the granting request started.
    Held { epoch: u64, until: Instant },
    /// The witness refused: another node holds the lease, a grant whose
    /// reply this node never got has yet to lapse, or it rejected the
    /// request, as for a token it does not accept.
    NotHeld,
}

/// The client's view of the witness, published after every request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WitnessState {
    /// The last definite answer. While the witness is unreachable, a held
    /// lease stays held here, past `until`, until the witness answers.
    pub lease: Lease,
    /// Whether the last request got a definite answer: a grant, or a
    /// status below `500` other than `429` or a `200` that is not a grant.
    /// `None`
    /// before the first request finishes.
    pub reachable: Option<bool>,
    /// While the witness is unreachable, when a node that does not hold the
    /// lease starts sending without it: [`TAKEOVER_AFTER`] after the first
    /// request of the run that got no definite answer started. `None` while
    /// the witness answers, and before the first request finishes.
    pub takeover_at: Option<Instant>,
}

/// What this node does, by the alert lease. See [`WitnessState::role`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// No definite answer from the witness yet, and it has not been
    /// unreachable for [`TAKEOVER_AFTER`]: not checking yet.
    Starting,
    /// Holds the lease, before its deadline: checks and sends alerts.
    Active,
    /// Checks and sends alerts without a grant, because the witness cannot
    /// be reached (rule 5 of the protocol).
    ActiveWithoutLease,
    /// Another node sends alerts, or may: not checking.
    Passive,
}

impl Role {
    /// Whether this node checks and sends alerts.
    pub fn may_send(self) -> bool {
        matches!(self, Self::Active | Self::ActiveWithoutLease)
    }

    /// The name `/readyz` reports.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Active => "active",
            Self::ActiveWithoutLease => "active_without_lease",
            Self::Passive => "passive",
        }
    }
}

impl WitnessState {
    /// Before the first request finishes.
    pub const START: Self = Self {
        lease: Lease::Unknown,
        reachable: None,
        takeover_at: None,
    };

    /// The epoch of the lease this node holds, if any.
    pub fn held_epoch(&self) -> Option<u64> {
        match self.lease {
            Lease::Held { epoch, .. } => Some(epoch),
            Lease::Unknown | Lease::NotHeld => None,
        }
    }

    /// What this node does at `now`, by the protocol's rules:
    ///
    /// - holding the lease, before its deadline: [`Role::Active`];
    /// - holding it at the last definite answer, past the deadline, while
    ///   the witness cannot be reached: [`Role::ActiveWithoutLease`] at
    ///   once, until a definite answer (rule 5);
    /// - not holding it, once the witness has been unreachable since
    ///   `takeover_at`: [`Role::ActiveWithoutLease`], until a definite
    ///   answer. Rule 5 first asks the other node; there is no peer yet, so
    ///   this node takes it as not answering;
    /// - otherwise [`Role::Starting`] before the first definite answer, and
    ///   [`Role::Passive`] after it. That includes a held lease whose
    ///   deadline passed while the witness counted as reachable, which only
    ///   a stalled client leaves behind.
    pub fn role(&self, now: Instant) -> Role {
        let unreachable = self.reachable == Some(false);
        match self.lease {
            Lease::Held { until, .. } if now < until => Role::Active,
            Lease::Held { .. } if unreachable => Role::ActiveWithoutLease,
            _ if unreachable && self.takeover_at.is_some_and(|at| now >= at) => {
                Role::ActiveWithoutLease
            }
            Lease::Unknown => Role::Starting,
            Lease::Held { .. } | Lease::NotHeld => Role::Passive,
        }
    }

    /// The next time after `now` at which [`Self::role`] may change with
    /// no new answer from the witness: the lease's deadline, or
    /// `takeover_at`.
    pub fn next_change(&self, now: Instant) -> Option<Instant> {
        let until = match self.lease {
            Lease::Held { until, .. } => Some(until),
            Lease::Unknown | Lease::NotHeld => None,
        };
        [until, self.takeover_at]
            .into_iter()
            .flatten()
            .filter(|&at| at > now)
            .min()
    }
}

/// Where the figures come from: the engine, or a fake in tests.
pub trait Figures: Send + Sync + 'static {
    /// The engine's counts over `window` of settled slots.
    fn throughput(&self, window: Duration) -> Throughput;
}

impl Figures for EngineHandle {
    fn throughput(&self, window: Duration) -> Throughput {
        EngineHandle::throughput(self, window)
    }
}

/// The figures sent with each lease request.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Stats {
    pub results_per_minute: f64,
    pub expected_per_minute: f64,
}

impl Stats {
    /// What a passive node reports: no checks expected, none stored.
    pub const IDLE: Self = Self {
        results_per_minute: 0.0,
        expected_per_minute: 0.0,
    };

    /// Both counts per minute of the window, once the engine has started
    /// and the window is at least `min_span` long.
    pub fn from_counts(counts: Throughput, min_span: Duration) -> Option<Self> {
        if !counts.started || counts.span < min_span || counts.span.is_zero() {
            return None;
        }
        let minutes = counts.span.as_secs_f64() / 60.0;
        Some(Self {
            results_per_minute: round(counts.stored as f64 / minutes),
            expected_per_minute: round(counts.expected as f64 / minutes),
        })
    }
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

/// The client's timings: the constants of this module, shortened in tests.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    pub first_poll_every: Duration,
    pub min_poll_every: Duration,
    pub ungranted_poll_every: Duration,
    pub takeover_after: Duration,
    pub request_timeout: Duration,
    pub release_timeout: Duration,
    pub deadline_margin: Duration,
    pub stats_window: Duration,
    pub stats_min_span: Duration,
}

impl Timing {
    /// The constants of this module.
    pub const DEFAULT: Self = Self {
        first_poll_every: FIRST_POLL_EVERY,
        min_poll_every: MIN_POLL_EVERY,
        ungranted_poll_every: UNGRANTED_POLL_EVERY,
        takeover_after: TAKEOVER_AFTER,
        request_timeout: REQUEST_TIMEOUT,
        release_timeout: RELEASE_TIMEOUT,
        deadline_margin: DEADLINE_MARGIN,
        stats_window: STATS_WINDOW,
        stats_min_span: STATS_MIN_SPAN,
    };
}

impl Default for Timing {
    fn default() -> Self {
        Self::DEFAULT
    }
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

    /// [`Witness::spawn`] with other timings.
    pub fn spawn_with(
        config: &WitnessConfig,
        figures: Arc<dyn Figures>,
        timing: Timing,
    ) -> Result<Self, BuildError> {
        let (tx, _) = watch::channel(WitnessState::START);
        Self::spawn_publishing(config, figures, timing, tx)
    }

    /// [`Witness::spawn_with`], publishing its state on `tx`, so that what
    /// reads it can be set up before the client starts.
    pub fn spawn_publishing(
        config: &WitnessConfig,
        figures: Arc<dyn Figures>,
        timing: Timing,
        tx: watch::Sender<WitnessState>,
    ) -> Result<Self, BuildError> {
        let client = WitnessClient::new(config, timing)?;
        let state = tx.subscribe();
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
#[derive(Debug)]
enum Reply {
    /// `200` with a complete grant: this node holds the lease.
    Granted { epoch: u64, ttl: Duration },
    /// `409`: it does not. Decided by the status alone; the body, still
    /// unread, only names the holder.
    Refused(Refused),
    /// Any other status below `500` but `200` and `429`: the witness
    /// answered and did not grant, as for a token it does not accept. This node does not
    /// hold the lease.
    Rejected(StatusCode),
}

/// A `409` whose body has not been read.
#[derive(Debug)]
struct Refused {
    response: reqwest::Response,
    deadline: Instant,
}

impl Refused {
    /// The holder the body names, if it arrives soon and makes sense:
    /// `Some(None)` when it names none.
    async fn holder(self) -> Option<Option<String>> {
        let deadline = self.deadline.min(Instant::now() + HOLDER_READ_TIMEOUT);
        let bytes = read_body(self.response, deadline).await.ok()?;
        Some(serde_json::from_slice::<Refusal>(&bytes).ok()?.holder)
    }
}

/// The body of a `200` to a lease request.
#[derive(Debug, Deserialize)]
struct Grant {
    held: bool,
    epoch: u64,
    ttl_ms: u64,
}

/// The part of a `409`'s body that is read, if it can be: the holder,
/// `null` when none.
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
        let deadline = Instant::now() + self.timing.request_timeout;
        let response = self.send(&self.lease_url, body, deadline).await?;
        match response.status() {
            // The status alone refuses, as soon as it arrives. The body
            // only names the holder for the log, and may be slow, cut short
            // or malformed.
            StatusCode::CONFLICT => Ok(Reply::Refused(Refused { response, deadline })),
            // A grant must arrive whole to be trusted.
            StatusCode::OK => {
                match serde_json::from_slice::<Grant>(&read_body(response, deadline).await?) {
                    Ok(Grant {
                        held: true,
                        epoch,
                        ttl_ms,
                    }) if epoch >= 1 && ttl_ms >= 1 => Ok(Reply::Granted {
                        epoch,
                        ttl: Duration::from_millis(ttl_ms),
                    }),
                    _ => Err("the witness answered 200 without a valid grant".into()),
                }
            }
            // The witness itself failing, or a proxy in front of it: no
            // answer. A 429 asks to try later, as when rate-limited, and
            // says nothing about who holds the lease.
            status if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS => {
                Err(format!("the witness answered {status}"))
            }
            status => Ok(Reply::Rejected(status)),
        }
    }

    /// Gives up `epoch`. `Ok(false)` if it was no longer held.
    async fn release(&self, epoch: u64) -> Result<bool, String> {
        let mut body = serde_json::Map::new();
        body.insert("epoch".into(), epoch.into());
        let deadline = Instant::now() + self.timing.release_timeout;
        let response = self.send(&self.release_url, body, deadline).await?;
        match response.status() {
            StatusCode::OK => Ok(true),
            StatusCode::CONFLICT => Ok(false),
            status => Err(format!("the witness answered {status}")),
        }
    }

    /// Sends `body` to `url` and returns the response once its status
    /// arrives, by `deadline`. The body is left unread.
    async fn send(
        &self,
        url: &Url,
        body: serde_json::Map<String, serde_json::Value>,
        deadline: Instant,
    ) -> Result<reqwest::Response, String> {
        let request = self
            .http
            .post(url.clone())
            .header(AUTHORIZATION, self.authorization.clone())
            .json(&body)
            .send();
        match tokio::time::timeout_at(deadline, request).await {
            Ok(Ok(response)) => Ok(response),
            Ok(Err(error)) => Err(describe(error)),
            Err(_) => Err("no answer in time".into()),
        }
    }
}

/// The whole body of `response`, by `deadline`. A body cut short, by an
/// error or the deadline, or longer than [`MAX_REPLY_BYTES`], is an error.
async fn read_body(mut response: reqwest::Response, deadline: Instant) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    loop {
        match tokio::time::timeout_at(deadline, response.chunk()).await {
            Ok(Ok(Some(chunk))) => {
                if bytes.len() + chunk.len() > MAX_REPLY_BYTES {
                    return Err("the answer was too long".into());
                }
                bytes.extend_from_slice(&chunk);
            }
            Ok(Ok(None)) => return Ok(bytes),
            Ok(Err(error)) => return Err(format!("the answer was cut short: {}", describe(error))),
            Err(_) => return Err("the answer was cut short: no more of it in time".into()),
        }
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
    let mut poll_every = timing.first_poll_every;
    let mut current = WitnessState::START;
    // The status of the last rejection, while no grant or 409 has come
    // since, so each is logged once.
    let mut rejected: Option<StatusCode> = None;
    loop {
        // Once shutdown is requested, no new request starts: a grant it
        // brought might come too late to release.
        if stop.is_cancelled() {
            break;
        }
        let t0 = Instant::now();
        // A passive node runs no engine, and reads as idle rather than as
        // sending no figures, which the watchdog would take for a stuck
        // node.
        let stats = if current.role(t0) == Role::Passive {
            Some(Stats::IDLE)
        } else {
            let counts = figures.throughput(timing.stats_window);
            Stats::from_counts(counts, timing.stats_min_span)
        };
        let held = current.held_epoch();
        // Reading the figures may have taken a while: check again, and once
        // more when the request first runs, so nothing is sent after it.
        if stop.is_cancelled() {
            break;
        }
        let request = async {
            if stop.is_cancelled() {
                return None;
            }
            Some(client.lease(held, stats).await)
        };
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
        let Some(reply) = reply else { break };
        // Whether to poll again at once rather than wait.
        let mut poll_now = false;
        let next = match reply {
            Ok(Reply::Granted { epoch, ttl }) => {
                if held != Some(epoch) {
                    tracing::info!(epoch, "witness: alert lease acquired");
                }
                rejected = None;
                poll_every = (ttl / 3).max(timing.min_poll_every);
                let until = t0 + ttl.saturating_sub(timing.deadline_margin);
                answered(current, Lease::Held { epoch, until })
            }
            Ok(Reply::Refused(refused)) => {
                // Drop the lease at once, then read who holds it.
                rejected = None;
                let next = answered(current, Lease::NotHeld);
                state.send_replace(next);
                if current.lease != Lease::NotHeld && !stop.is_cancelled() {
                    let holder = refused.holder().await;
                    // A renewal refused with nobody holding the lease: it
                    // lapsed, as after a pause longer than its length.
                    // Nothing stops this node taking it again now.
                    poll_now = held.is_some() && holder == Some(None);
                    let holder = holder.flatten();
                    let holder = holder.as_deref().unwrap_or("unknown");
                    match current.lease {
                        Lease::Held { epoch, .. } if poll_now => {
                            tracing::warn!(
                                epoch,
                                "witness: alert lease lapsed with nobody holding it; acquiring it again"
                            );
                        }
                        Lease::Held { epoch, .. } => {
                            tracing::warn!(epoch, holder, "witness: alert lease lost");
                        }
                        _ => tracing::info!(
                            holder,
                            "witness: alert lease not granted; waiting for it"
                        ),
                    }
                }
                next
            }
            Ok(Reply::Rejected(status)) => {
                if rejected != Some(status) {
                    tracing::error!(
                        status = status.as_u16(),
                        "witness: request rejected, so this node does not hold the alert lease \
                         and sends no alerts; a 401 or 403 means its token is wrong or was rotated"
                    );
                }
                rejected = Some(status);
                answered(current, Lease::NotHeld)
            }
            Err(reason) => {
                if current.reachable != Some(false) {
                    tracing::warn!(%reason, "witness: unreachable");
                }
                WitnessState {
                    lease: current.lease,
                    reachable: Some(false),
                    takeover_at: current.takeover_at.or(Some(t0 + timing.takeover_after)),
                }
            }
        };
        current = next;
        state.send_replace(current);
        if poll_now {
            continue;
        }
        if !wait_to_poll(&current, t0, poll_every, &timing, &stop).await {
            break;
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
            takeover_at: None,
        });
    }
}

/// Waits until the next request is due: `poll_every` after `t0`, or
/// [`UNGRANTED_POLL_EVERY`] after it while this node sends without a grant,
/// so that it acquires as soon as the witness answers, and stops at its
/// first `409`. Wakes early when the role may change, as when the lease's
/// deadline passes. `false` if `stop` came first.
async fn wait_to_poll(
    current: &WitnessState,
    t0: Instant,
    poll_every: Duration,
    timing: &Timing,
    stop: &CancellationToken,
) -> bool {
    loop {
        let now = Instant::now();
        let every = if current.role(now) == Role::ActiveWithoutLease {
            poll_every.min(timing.ungranted_poll_every)
        } else {
            poll_every
        };
        let due = t0 + every;
        if now >= due {
            return true;
        }
        let wake = current.next_change(now).map_or(due, |at| at.min(due));
        tokio::select! {
            biased;
            () = stop.cancelled() => return false,
            () = tokio::time::sleep_until(wake) => {}
        }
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
        takeover_at: None,
    }
}

/// Three decimal places are plenty, and keep the request readable.
fn round(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

#[cfg(test)]
mod tests;
