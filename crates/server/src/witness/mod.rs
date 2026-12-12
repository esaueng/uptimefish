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
//! With the `peer_*` keys, the two nodes also ask each other whether they
//! are sending, for rule 5, and node B hands the lease back to node A once
//! node A is ready, as the [`peer`] module describes. While node B backs
//! off after a hand-back, its polls are `GET /v1/lease`, which takes
//! nothing, rather than acquires. A node that holds the lease also drops
//! it when the other node answers that it holds a live grant with a higher
//! epoch, which relies on the witness never repeating an epoch; the
//! witness change in uptimefish-cloud guarantees that (see
//! [A newer lease wins](peer#a-newer-lease-wins)). Without the keys,
//! everything is as with a single node.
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
//!   asks the other node first. Without a peer, this node takes it as not
//!   answering; with one, it follows the other node's answers (see
//!   [`peer`]). Either way the node polls every 2 s, takes the lease as
//!   soon as the witness grants it, and turns passive at its first `409`
//!   or other refusal;
//! - `passive` once the witness has refused it, with a `409` or another
//!   status below `500` but `429`, or when its deadline passed
//!   while the witness still counted as reachable (only a stalled client
//!   leaves that). With a peer, also while the other node's answers keep
//!   it from sending under rule 5, and while node B hands the lease back,
//!   still holding it until its engine has stopped checking;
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
use std::future::Future;
use std::pin::Pin;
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

pub mod peer;

pub use peer::{Node, PeerState, Seen};
use peer::{PeerApi, PeerClient, Polled};

/// How often to poll before the witness has said how long a lease lasts.
pub const FIRST_POLL_EVERY: Duration = Duration::from_secs(20);
/// Longest one lease request may take.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// At shutdown, the longest to wait for a lease request in flight, and
/// then the longest the release may take.
pub const RELEASE_TIMEOUT: Duration = Duration::from_secs(3);
/// How many times node B sends the release that hands the lease back,
/// while none gets an answer.
pub const RELEASE_TRIES: u32 = 3;
/// How long node B waits after a release without an answer before sending
/// it again.
pub const RELEASE_RETRY_AFTER: Duration = Duration::from_secs(2);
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
/// How often to ask the other node while the witness is unreachable, the
/// lease is being handed back, or node B backs off after a hand-back.
pub const PEER_POLL_EVERY: Duration = Duration::from_secs(2);
/// Longest one question to the other node may take.
pub const PEER_REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
/// How often node B asks node A while it holds the lease.
pub const HAND_BACK_POLL_EVERY: Duration = Duration::from_secs(5);
/// How many answers in a row node A must give as ready before node B hands
/// the lease back.
pub const HAND_BACK_AFTER: u32 = 3;
/// How long after a hand-back, kept or not, node B starts no other.
pub const HAND_BACK_HOLD_DOWN: Duration = Duration::from_secs(5 * 60);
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
    /// Whether the last definite answer rejected the request: a status
    /// below `500` other than `200`, `409` and `429`, such as `401` for a
    /// wrong token.
    pub rejected: bool,
    /// What the other node said, and node B's hand-back. `None` without a
    /// peer.
    pub peer: Option<PeerState>,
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
        rejected: false,
        peer: None,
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
    /// - holding the lease, before its deadline: [`Role::Active`], unless
    ///   node B is handing it back, which is [`Role::Passive`] until it is
    ///   released;
    /// - holding it at the last definite answer, past the deadline, while
    ///   the witness cannot be reached: [`Role::ActiveWithoutLease`] at
    ///   once, until a definite answer (rule 5). With a peer, unless the
    ///   other node sends with a live grant, or this is node B and node A
    ///   sends without one ([`PeerState::keeps_sending`]);
    /// - not holding it, once the witness has been unreachable since
    ///   `takeover_at`: [`Role::ActiveWithoutLease`], until a definite
    ///   answer. With a peer, only as [`PeerState::takes_over`] says: if
    ///   the other node does not answer, or answers that it is not sending
    ///   and this is node A. Without one, this node takes it as not
    ///   answering;
    /// - otherwise [`Role::Starting`] before the first definite answer, and
    ///   [`Role::Passive`] after it. That includes a held lease whose
    ///   deadline passed while the witness counted as reachable, which only
    ///   a stalled client leaves behind.
    pub fn role(&self, now: Instant) -> Role {
        let unreachable = self.reachable == Some(false);
        let peer = self.peer.as_ref();
        match self.lease {
            Lease::Held { .. } if peer.is_some_and(|p| p.handing_back) => Role::Passive,
            Lease::Held { until, .. } if now < until => Role::Active,
            Lease::Held { .. } if unreachable => {
                if peer.is_none_or(PeerState::keeps_sending) {
                    Role::ActiveWithoutLease
                } else {
                    Role::Passive
                }
            }
            _ if unreachable && self.takeover_at.is_some_and(|at| now >= at) => {
                if peer.is_none_or(PeerState::takes_over) {
                    Role::ActiveWithoutLease
                } else {
                    Role::Passive
                }
            }
            Lease::Unknown => Role::Starting,
            Lease::Held { .. } | Lease::NotHeld => Role::Passive,
        }
    }

    /// The next time after `now` at which [`Self::role`] may change with
    /// no new answer from the witness or the other node: the lease's
    /// deadline, or `takeover_at`.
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
    pub release_tries: u32,
    pub release_retry_after: Duration,
    pub deadline_margin: Duration,
    pub stats_window: Duration,
    pub stats_min_span: Duration,
    pub peer_poll_every: Duration,
    pub peer_request_timeout: Duration,
    pub hand_back_poll_every: Duration,
    pub hand_back_after: u32,
    pub hand_back_hold_down: Duration,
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
        release_tries: RELEASE_TRIES,
        release_retry_after: RELEASE_RETRY_AFTER,
        deadline_margin: DEADLINE_MARGIN,
        stats_window: STATS_WINDOW,
        stats_min_span: STATS_MIN_SPAN,
        peer_poll_every: PEER_POLL_EVERY,
        peer_request_timeout: PEER_REQUEST_TIMEOUT,
        hand_back_poll_every: HAND_BACK_POLL_EVERY,
        hand_back_after: HAND_BACK_AFTER,
        hand_back_hold_down: HAND_BACK_HOLD_DOWN,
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
    /// Ends a hand-back: cancelled with `stop`, or at the service's
    /// shutdown.
    halt: CancellationToken,
    task: JoinHandle<()>,
    /// Asks the other node, with a peer.
    poller: Option<JoinHandle<()>>,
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
        // No engine ever checks, as far as a hand-back goes.
        let (_, checking) = watch::channel(false);
        Self::spawn_publishing(
            config,
            figures,
            timing,
            tx,
            checking,
            CancellationToken::new(),
        )
    }

    /// [`Witness::spawn_with`], publishing its state on `tx`, so that what
    /// reads it can be set up before the client starts. With a peer, node B
    /// releases a lease it hands back only once `checking`, which the
    /// [`supervisor`](crate::supervisor) sets while an engine checks, is
    /// false, and sends nothing more of a hand-back to the witness once
    /// `stopping`, the service's shutdown, is cancelled: the lease is then
    /// kept, renewed while the service drains, and released once by
    /// [`Witness::shut_down`].
    pub fn spawn_publishing(
        config: &WitnessConfig,
        figures: Arc<dyn Figures>,
        timing: Timing,
        tx: watch::Sender<WitnessState>,
        checking: watch::Receiver<bool>,
        stopping: CancellationToken,
    ) -> Result<Self, BuildError> {
        let client = WitnessClient::new(config, timing)?;
        let peer = match &config.peer {
            Some(peer) => Some((peer.node, PeerClient::new(peer, &timing)?)),
            None => None,
        };
        Ok(Self::spawn_parts(
            config.url.clone(),
            client,
            peer,
            figures,
            timing,
            tx,
            checking,
            stopping,
        ))
    }

    /// Starts the client over `lease`, and with `peer`, the poller that
    /// asks the other node: the real ones, or fakes in tests.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn_parts(
        url: Url,
        lease: impl LeaseApi,
        peer: Option<(Node, impl PeerApi)>,
        figures: Arc<dyn Figures>,
        timing: Timing,
        tx: watch::Sender<WitnessState>,
        checking: watch::Receiver<bool>,
        stopping: CancellationToken,
    ) -> Self {
        let stop = CancellationToken::new();
        // Ends a hand-back at the service's shutdown, or this client's.
        let halt = stopping.child_token();
        let (poller, side) = match peer {
            Some((node, client)) => {
                tx.send_modify(|state| state.peer = Some(PeerState::new(node)));
                let (out, answers) = watch::channel(Polled {
                    seen: Seen::Unknown,
                    asked_at: Instant::now(),
                    streak: 0,
                });
                let poller = tokio::spawn(peer::poll(
                    client,
                    node,
                    tx.subscribe(),
                    out,
                    stop.clone(),
                    timing,
                ));
                (
                    Some(poller),
                    Some(PeerSide {
                        answers,
                        checking,
                        halt: halt.clone(),
                    }),
                )
            }
            None => (None, None),
        };
        let state = tx.subscribe();
        let task = tokio::spawn(run(lease, figures, tx, stop.clone(), timing, side));
        Self {
            url,
            state,
            stop,
            halt,
            task,
            poller,
            release_timeout: timing.release_timeout,
        }
    }

    /// The current state, updated after every request. Cheap to clone and
    /// to read with `borrow`.
    pub fn state(&self) -> watch::Receiver<WitnessState> {
        self.state.clone()
    }

    /// Stops at once, releasing nothing, as a node that crashes.
    #[cfg(test)]
    pub(crate) fn abort(&self) {
        self.task.abort();
        if let Some(poller) = &self.poller {
            poller.abort();
        }
    }

    /// Stops polling, letting a request in flight finish for up to
    /// [`RELEASE_TIMEOUT`], and releases the lease if this node holds it,
    /// waiting up to as long again. Call it once alerts have stopped.
    pub async fn shut_down(self) {
        self.halt.cancel();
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
        // It stops at once, dropping a question in flight.
        if let Some(poller) = self.poller
            && let Err(error) = poller.await
        {
            tracing::error!(%error, "the peer poller failed");
        }
    }
}

/// A definite answer to a lease request.
#[derive(Debug)]
pub(crate) enum Reply {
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

/// The holder a `409` names, and its epoch, once read; `None` when the
/// body does not arrive soon or makes no sense.
type HolderRead = Pin<Box<dyn Future<Output = Option<Holder>> + Send>>;

/// A `409` whose body has not been read.
pub(crate) struct Refused {
    holder: HolderRead,
}

impl fmt::Debug for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Refused").finish_non_exhaustive()
    }
}

impl Refused {
    /// A refusal whose holder is read by `holder`.
    pub(crate) fn new(holder: impl Future<Output = Option<Holder>> + Send + 'static) -> Self {
        Self {
            holder: Box::pin(holder),
        }
    }

    /// The holder the body names, and its epoch, if it arrives soon and
    /// makes sense.
    async fn holder(self) -> Option<Holder> {
        self.holder.await
    }
}

/// A definite answer to `GET /v1/lease`, which node B sends while it backs
/// off after a hand-back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StatusReply {
    /// `200`, naming the live holder, if any and if the body says.
    Answered { holder: Option<String> },
    /// As [`Reply::Rejected`].
    Rejected(StatusCode),
}

/// The witness's lease requests: over HTTP, or a fake in tests. Each is
/// given up after its own timeout; an `Err` is no definite answer.
pub(crate) trait LeaseApi: Send + Sync + 'static {
    /// Renews `epoch`, or acquires without one.
    fn lease(
        &self,
        epoch: Option<u64>,
        stats: Option<Stats>,
    ) -> impl Future<Output = Result<Reply, String>> + Send;

    /// Gives up `epoch`. `Ok(false)` if it was no longer held.
    fn release(&self, epoch: u64) -> impl Future<Output = Result<bool, String>> + Send;

    /// Asks who holds the lease, taking nothing.
    fn status(&self) -> impl Future<Output = Result<StatusReply, String>> + Send;
}

/// The body of a `200` to a lease request.
#[derive(Debug, Deserialize)]
struct Grant {
    held: bool,
    epoch: u64,
    ttl_ms: u64,
}

/// The part of a `409`'s body, or of the lease's status, that is read, if
/// it can be: the holder, `null` when none, and the lease's epoch.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct Holder {
    pub holder: Option<String>,
    #[serde(default)]
    pub epoch: Option<u64>,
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

    /// Sends `request` with the token, and returns the response once its
    /// status arrives, by `deadline`. The body is left unread.
    async fn send(
        &self,
        request: reqwest::RequestBuilder,
        deadline: Instant,
    ) -> Result<reqwest::Response, String> {
        let request = request
            .header(AUTHORIZATION, self.authorization.clone())
            .send();
        match tokio::time::timeout_at(deadline, request).await {
            Ok(Ok(response)) => Ok(response),
            Ok(Err(error)) => Err(describe(error)),
            Err(_) => Err("no answer in time".into()),
        }
    }

    /// Posts `body` to `url`; see [`Self::send`].
    async fn post(
        &self,
        url: &Url,
        body: serde_json::Map<String, serde_json::Value>,
        deadline: Instant,
    ) -> Result<reqwest::Response, String> {
        self.send(self.http.post(url.clone()).json(&body), deadline)
            .await
    }
}

impl LeaseApi for WitnessClient {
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
        let response = self.post(&self.lease_url, body, deadline).await?;
        match response.status() {
            // The status alone refuses, as soon as it arrives. The body
            // only names the holder for the log, and may be slow, cut short
            // or malformed.
            StatusCode::CONFLICT => Ok(Reply::Refused(Refused::new(async move {
                let deadline = deadline.min(Instant::now() + HOLDER_READ_TIMEOUT);
                let bytes = read_body(response, deadline).await.ok()?;
                serde_json::from_slice::<Holder>(&bytes).ok()
            }))),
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
            status if no_answer(status) => Err(format!("the witness answered {status}")),
            status => Ok(Reply::Rejected(status)),
        }
    }

    async fn release(&self, epoch: u64) -> Result<bool, String> {
        let mut body = serde_json::Map::new();
        body.insert("epoch".into(), epoch.into());
        let deadline = Instant::now() + self.timing.release_timeout;
        let response = self.post(&self.release_url, body, deadline).await?;
        match response.status() {
            StatusCode::OK => Ok(true),
            StatusCode::CONFLICT => Ok(false),
            status => Err(format!("the witness answered {status}")),
        }
    }

    async fn status(&self) -> Result<StatusReply, String> {
        let deadline = Instant::now() + self.timing.request_timeout;
        let response = self
            .send(self.http.get(self.lease_url.clone()), deadline)
            .await?;
        match response.status() {
            // Only the holder is read. The call itself is what matters, so
            // a body that does not say names nobody.
            StatusCode::OK => {
                let holder = read_body(response, deadline)
                    .await
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<Holder>(&bytes).ok())
                    .and_then(|body| body.holder);
                Ok(StatusReply::Answered { holder })
            }
            status if no_answer(status) => Err(format!("the witness answered {status}")),
            status => Ok(StatusReply::Rejected(status)),
        }
    }
}

/// Whether `status` is no answer: the witness, or a proxy in front of it,
/// failing, or asking to try later.
fn no_answer(status: StatusCode) -> bool {
    status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS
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

/// What the client reads with a peer.
struct PeerSide {
    /// The poller's latest question to the other node.
    answers: watch::Receiver<Polled>,
    /// Whether an engine checks, from the supervisor.
    checking: watch::Receiver<bool>,
    /// Once cancelled, at the service's shutdown or this client's, a
    /// hand-back sends nothing more to the witness: no release, and no
    /// retry.
    halt: CancellationToken,
}

/// One request the loop sent, and its outcome.
enum Sent {
    Lease(Result<Reply, String>),
    Status(Result<StatusReply, String>),
}

/// Polls until `stop`, then releases a held lease. With a peer, also
/// follows the other node's answers, and, for node B, hands the lease back.
async fn run(
    client: impl LeaseApi,
    figures: Arc<dyn Figures>,
    state: watch::Sender<WitnessState>,
    stop: CancellationToken,
    timing: Timing,
    mut peer: Option<PeerSide>,
) {
    let mut poll_every = timing.first_poll_every;
    // The lease's length, from the last grant: node B backs off for twice
    // it after a hand-back.
    let mut ttl = Duration::ZERO;
    let mut current = *state.borrow();
    // The status of the last rejection, while no grant or 409 has come
    // since, so each is logged once.
    let mut rejected: Option<StatusCode> = None;
    // Whether to poll again at once rather than wait.
    let mut poll_now = false;
    // The epoch node B gave up when a hand-back ended early, until the
    // witness next answers a lease request: if it then names node B with
    // that epoch, no release got through, and node B still holds it.
    let mut given_up: Option<u64> = None;
    // That epoch, to renew rather than acquire, as the witness still
    // grants it to node B.
    let mut take_back: Option<u64> = None;
    loop {
        // Once shutdown is requested, no new request starts: a grant it
        // brought might come too late to release.
        if stop.is_cancelled() {
            break;
        }
        let t0 = Instant::now();
        // Node B handing the lease back, once its engine has stopped
        // checking: the release is this round's request.
        if let Some(side) = peer.as_mut()
            && ready_to_release(&current, Some(side))
        {
            let ended_early;
            (current, ended_early) = hand_back(&client, current, ttl, &timing, side).await;
            state.send_replace(current);
            if ended_early.is_some() {
                given_up = ended_early;
                continue;
            }
            if !wait_to_poll(
                &mut current,
                &state,
                t0,
                poll_every,
                &timing,
                &stop,
                peer.as_mut(),
            )
            .await
            {
                break;
            }
            continue;
        }
        if let Some(p) = current.peer.as_mut()
            && p.back_off_until.is_some_and(|until| t0 >= until)
        {
            tracing::info!(
                "witness: done backing off after handing the alert lease back; acquiring it if it is free"
            );
            p.back_off_until = None;
            state.send_replace(current);
        }
        let backing_off = current.peer.is_some_and(|p| p.back_off_until.is_some());
        // A passive node runs no engine, and reads as idle rather than as
        // sending no figures, which the watchdog would take for a stuck
        // node.
        let stats = if current.role(t0) == Role::Passive {
            Some(Stats::IDLE)
        } else {
            let counts = figures.throughput(timing.stats_window);
            Stats::from_counts(counts, timing.stats_min_span)
        };
        let held = current.held_epoch().or(take_back);
        // The highest epoch of a live grant the other node reported, in an
        // answer to a question asked since this request started. A new
        // grant must be above it, as it would be dropped on that answer
        // were it folded after the grant rather than before.
        let mut newest: Option<u64> = None;
        // Reading the figures may have taken a while: check again, and once
        // more when the request first runs, so nothing is sent after it.
        if stop.is_cancelled() {
            break;
        }
        let request = async {
            if stop.is_cancelled() {
                return None;
            }
            // Backing off, nothing is acquired: the call only shows the
            // watchdog that this node still calls, and who took the lease.
            Some(if backing_off {
                Sent::Status(client.status().await)
            } else {
                Sent::Lease(client.lease(held, stats).await)
            })
        };
        tokio::pin!(request);
        let reply = loop {
            tokio::select! {
                biased;
                reply = &mut request => break reply,
                () = stop.cancelled() => {
                    // Let it finish, briefly: an acquire may bring a grant
                    // that should be released rather than left to lapse. A
                    // renewal cut short keeps its epoch; an acquire's
                    // grant, if any, is left to lapse.
                    break tokio::time::timeout(timing.release_timeout, &mut request)
                        .await
                        .ok()
                        .flatten();
                }
                polled = next_answer(peer.as_mut()) => {
                    if polled.asked_at >= t0
                        && let Seen::Answered(answer) = polled.seen
                        && answer.holds_lease
                    {
                        newest = newest.max(answer.epoch);
                    }
                    poll_now |= fold(&mut current, polled, Instant::now(), &timing);
                    state.send_replace(current);
                }
            }
        };
        let Some(reply) = reply else { break };
        let next = match reply {
            Sent::Lease(Ok(Reply::Granted {
                epoch,
                ttl: granted,
            })) => {
                rejected = None;
                given_up = None;
                take_back = None;
                let renewal = held == Some(epoch);
                // A grant for a lease the other node's newer one replaced:
                // one dropped while this request was out, or one granted
                // before the other node's, which an answer since says is
                // live. Whichever of the two arrived first.
                let floor = current.peer.and_then(|p| p.superseded_by);
                let newer = newest.filter(|&theirs| !renewal && theirs > epoch);
                if floor.is_some_and(|floor| epoch <= floor) || newer.is_some() {
                    tracing::warn!(
                        epoch,
                        theirs = newer.or(floor),
                        "witness: a grant for an alert lease the other node's newer one \
                         replaced; not taking it"
                    );
                    let mut next = answered(current, Lease::NotHeld);
                    keep_lease(&mut next, &timing);
                    if let Some(p) = next.peer.as_mut() {
                        p.superseded_by = p.superseded_by.max(newer);
                    }
                    next
                } else {
                    if !renewal {
                        tracing::info!(epoch, "witness: alert lease acquired");
                    } else if current.held_epoch() != Some(epoch) {
                        tracing::info!(
                            epoch,
                            "witness: alert lease taken back; no release reached the witness"
                        );
                    }
                    ttl = granted;
                    poll_every = (granted / 3).max(timing.min_poll_every);
                    let until = t0 + granted.saturating_sub(timing.deadline_margin);
                    let mut next = answered(current, Lease::Held { epoch, until });
                    // Freshness counts from the request that first granted
                    // this epoch, not from its renewals, so an answer is
                    // judged the same whichever arrives first.
                    if !renewal && let Some(p) = next.peer.as_mut() {
                        p.granted_at = Some(t0);
                    }
                    // A new grant is not the lease that was being handed back.
                    if !renewal {
                        keep_lease(&mut next, &timing);
                    }
                    next
                }
            }
            Sent::Lease(Ok(Reply::Refused(refused))) => {
                // Drop the lease at once, then read who holds it.
                rejected = None;
                take_back = None;
                let gave_up = given_up.take();
                let mut next = answered(current, Lease::NotHeld);
                keep_lease(&mut next, &timing);
                state.send_replace(next);
                if (held.is_some() || gave_up.is_some()) && !stop.is_cancelled() {
                    let read = refused.holder().await;
                    // A renewal refused with nobody holding the lease: it
                    // lapsed, as after a pause longer than its length.
                    // Nothing stops this node taking it again now.
                    let lapsed =
                        held.is_some() && read.as_ref().is_some_and(|read| read.holder.is_none());
                    poll_now |= lapsed;
                    // After a hand-back that ended early, the witness names
                    // this node, with the very epoch it gave up, as the live
                    // holder: no release reached it. Renewing that epoch
                    // takes it back; the witness grants it only while that
                    // grant is still this node's and live.
                    let node = current.peer.map(|p| p.node.as_str());
                    if let Some(epoch) = gave_up
                        && let Some(read) = &read
                        && read.epoch == Some(epoch)
                        && read.holder.is_some()
                        && read.holder.as_deref() == node
                    {
                        tracing::info!(
                            epoch,
                            "witness: no release reached the witness, which still names this \
                             node; taking the alert lease back"
                        );
                        take_back = Some(epoch);
                        poll_now = true;
                    }
                    let holder = read.and_then(|read| read.holder);
                    let holder = holder.as_deref().unwrap_or("unknown");
                    match current.lease {
                        Lease::Held { epoch, .. } if lapsed => {
                            tracing::warn!(
                                epoch,
                                "witness: alert lease lapsed with nobody holding it; acquiring it again"
                            );
                        }
                        Lease::Held { epoch, .. } => {
                            tracing::warn!(epoch, holder, "witness: alert lease lost");
                        }
                        _ if take_back.is_some() || lapsed => {}
                        _ => tracing::info!(
                            holder,
                            "witness: alert lease not granted; waiting for it"
                        ),
                    }
                }
                next
            }
            Sent::Lease(Ok(Reply::Rejected(status)))
            | Sent::Status(Ok(StatusReply::Rejected(status))) => {
                given_up = None;
                take_back = None;
                if rejected != Some(status) {
                    tracing::error!(
                        status = status.as_u16(),
                        "witness: request rejected, so this node does not hold the alert lease \
                         and sends no alerts; a 401 or 403 means its token is wrong or was rotated"
                    );
                }
                rejected = Some(status);
                let mut next = answered(current, Lease::NotHeld);
                next.rejected = true;
                keep_lease(&mut next, &timing);
                next
            }
            Sent::Status(Ok(StatusReply::Answered { holder })) => {
                rejected = None;
                let mut next = answered(current, Lease::NotHeld);
                // Not this node: a release that never reached the witness
                // leaves this node named until the lease lapses.
                if let Some(holder) = holder
                    && let Some(p) = next.peer.as_mut()
                    && p.back_off_until.is_some()
                    && holder != p.node.as_str()
                {
                    tracing::info!(
                        %holder,
                        "witness: the alert lease was taken after the hand-back; done backing off"
                    );
                    p.back_off_until = None;
                }
                next
            }
            Sent::Lease(Err(reason)) | Sent::Status(Err(reason)) => {
                unanswered(current, t0, &reason, &timing)
            }
        };
        current = next;
        state.send_replace(current);
        if poll_now {
            poll_now = false;
            continue;
        }
        if !wait_to_poll(
            &mut current,
            &state,
            t0,
            poll_every,
            &timing,
            &stop,
            peer.as_mut(),
        )
        .await
        {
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
        let mut last = WitnessState {
            lease: Lease::NotHeld,
            takeover_at: None,
            ..current
        };
        if let Some(p) = last.peer.as_mut() {
            p.handing_back = false;
        }
        state.send_replace(last);
    }
}

/// Waits until the next request is due: `poll_every` after `t0`, or
/// [`UNGRANTED_POLL_EVERY`] after it while this node sends without a grant,
/// so that it acquires as soon as the witness answers, and stops at its
/// first `409`; or at once once node B is done backing off. Wakes early
/// when the role may change, as when the lease's deadline passes. With a
/// peer, it follows the other node's answers meanwhile, and stops waiting
/// when one ends node B's back-off, or when a lease being handed back can
/// be released. `false` if `stop` came first.
async fn wait_to_poll(
    current: &mut WitnessState,
    state: &watch::Sender<WitnessState>,
    t0: Instant,
    poll_every: Duration,
    timing: &Timing,
    stop: &CancellationToken,
    mut peer: Option<&mut PeerSide>,
) -> bool {
    loop {
        let now = Instant::now();
        let every = if current.role(now) == Role::ActiveWithoutLease {
            poll_every.min(timing.ungranted_poll_every)
        } else {
            poll_every
        };
        let mut due = t0 + every;
        if let Some(until) = current.peer.and_then(|p| p.back_off_until) {
            due = due.min(until);
        }
        if now >= due || ready_to_release(current, peer.as_deref()) {
            return true;
        }
        let wake = current.next_change(now).map_or(due, |at| at.min(due));
        let (answers, checking) = match peer.as_deref_mut() {
            Some(side) => (Some(&mut side.answers), Some(&mut side.checking)),
            None => (None, None),
        };
        tokio::select! {
            biased;
            () = stop.cancelled() => return false,
            polled = changed(answers) => {
                let poll_now = fold(current, polled, Instant::now(), timing);
                state.send_replace(*current);
                if poll_now {
                    return true;
                }
            }
            _ = changed(checking) => {}
            () = tokio::time::sleep_until(wake) => {}
        }
    }
}

/// The next value `rx` publishes; never, without one or once it is closed.
async fn changed<T: Copy>(rx: Option<&mut watch::Receiver<T>>) -> T {
    if let Some(rx) = rx
        && rx.changed().await.is_ok()
    {
        return *rx.borrow_and_update();
    }
    std::future::pending().await
}

/// The poller's next question to the other node.
async fn next_answer(peer: Option<&mut PeerSide>) -> Polled {
    changed(peer.map(|side| &mut side.answers)).await
}

/// Whether a lease being handed back can be released: no engine checks,
/// and the service is not shutting down. Once it is, the lease is kept,
/// and released once at the end, as at any shutdown.
fn ready_to_release(current: &WitnessState, peer: Option<&PeerSide>) -> bool {
    current.peer.is_some_and(|p| p.handing_back)
        && current.held_epoch().is_some()
        && peer.is_some_and(|side| !*side.checking.borrow() && !side.halt.is_cancelled())
}

/// Applies the other node's latest answer: what rule 5 acts on, and, for
/// node B, the hand-back. Returns whether to poll the witness at once.
fn fold(current: &mut WitnessState, polled: Polled, now: Instant, timing: &Timing) -> bool {
    let role = current.role(now);
    let witness_answers = current.reachable == Some(true);
    let epoch = current.held_epoch();
    let Some(peer) = current.peer.as_mut() else {
        return false;
    };
    peer.was_sending = role == Role::ActiveWithoutLease;
    note(peer, polled);
    // The other node holds a newer lease than this one, by an answer to a
    // question asked since this node's last grant: the witness granted it
    // after this one's, so this one is gone, whatever its deadline says.
    // Only as the witness never repeats an epoch.
    if let Seen::Answered(answer) = polled.seen
        && let Some(epoch) = epoch
        && answer.supersedes(epoch)
        && peer.granted_at.is_some_and(|at| polled.asked_at >= at)
    {
        tracing::warn!(
            epoch,
            theirs = answer.epoch,
            "witness: the other node holds a newer alert lease; this one is lost"
        );
        if peer.handing_back {
            peer.handing_back = false;
            peer.hold_down_until = Some(now + timing.hand_back_hold_down);
        }
        // No grant at or below it is taken from now on, such as a renewal's
        // that was still on its way.
        peer.superseded_by = peer.superseded_by.max(answer.epoch);
        current.lease = Lease::NotHeld;
        return false;
    }
    // Node A never hands back.
    if peer.node != Node::B {
        return false;
    }
    let taking_over = matches!(polled.seen, Seen::Answered(answer) if answer.taking_over());
    let mut poll_now = false;
    if peer.back_off_until.is_some() && !taking_over {
        match polled.seen {
            Seen::Answered(answer) if answer.sending => {
                tracing::info!("witness: node A sends after the hand-back; done backing off")
            }
            _ => tracing::warn!(
                "witness: node A is not taking the alert lease after the hand-back; acquiring it again"
            ),
        }
        peer.back_off_until = None;
        poll_now = true;
    }
    if peer.handing_back && !taking_over {
        tracing::warn!(
            epoch,
            "witness: node A is no longer ready; keeping the alert lease and checking again"
        );
        peer.handing_back = false;
        peer.hold_down_until = Some(now + timing.hand_back_hold_down);
    } else if !peer.handing_back
        && peer.back_off_until.is_none()
        && role == Role::Active
        && witness_answers
        && polled.streak >= timing.hand_back_after
        && peer.hold_down_until.is_none_or(|at| now >= at)
    {
        tracing::info!(
            epoch,
            "witness: node A is ready; handing the alert lease back to it once the engine has stopped checking"
        );
        peer.handing_back = true;
    }
    poll_now
}

/// Records the other node's latest answer, for rule 5 and `/readyz`.
fn note(peer: &mut PeerState, polled: Polled) {
    let seen = polled.seen;
    peer.seen = seen;
    peer.reachable = Some(matches!(seen, Seen::Answered(_)));
    if let Seen::Answered(answer) = seen {
        peer.last_seen_sending = Some(answer.sending);
    }
}

/// Ends a hand-back that did not get to the release: the lease was lost,
/// renewed under another epoch, or the witness stopped answering. No other
/// starts for [`Timing::hand_back_hold_down`].
fn keep_lease(next: &mut WitnessState, timing: &Timing) {
    if let Some(p) = next.peer.as_mut()
        && p.handing_back
    {
        p.handing_back = false;
        p.hold_down_until = Some(Instant::now() + timing.hand_back_hold_down);
    }
}

/// Releases the lease node B hands back, and backs off for twice its
/// length. Once the release is sent, the lease counts as given up whatever
/// comes back: a release that got no answer may still have been carried
/// out, and node A may already hold the next lease. One without an answer
/// is sent again, up to [`Timing::release_tries`] in all, until one is
/// answered, `409` included, which a release already carried out gets. If
/// none is, the witness may still count the lease, which then lapses
/// within its length, and node A, or node B once done backing off,
/// acquires it. Meanwhile node B stays passive, and neither renews nor
/// acquires. None is sent once [`PeerSide::halt`] is cancelled, at the
/// service's shutdown or the client's, and the wait between two ends with
/// it.
///
/// An answer from node A that arrives after the first release went out
/// and shows it not [taking over](peer::Answer::taking_over), as when it
/// fails right after the release, ends the retries at once, the release in
/// flight included; so does a question asked just before the release that
/// times out after it. Node B then does not back off, and the epoch
/// returned says to acquire at once: either a release went through and the
/// lease is free, or none did and the witness still names node B with that
/// epoch, which node B then renews to take it back. A late release cannot
/// free a lease granted since, as it carries the old epoch, which the
/// witness never grants again.
async fn hand_back(
    client: &impl LeaseApi,
    current: WitnessState,
    ttl: Duration,
    timing: &Timing,
    side: &mut PeerSide,
) -> (WitnessState, Option<u64>) {
    let t0 = Instant::now();
    let Some(epoch) = current.held_epoch() else {
        return (current, None);
    };
    let halt = side.halt.clone();
    let answers = &mut side.answers;
    // Only answers that arrive from now on.
    answers.borrow_and_update();
    let mut current = current;
    let mut tries = 1;
    // The last release's answer, if one came back before node A's.
    let mut last = None;
    // Node A's answer showing it will not take the lease, if one came.
    let gone = loop {
        tokio::select! {
            biased;
            reply = client.release(epoch) => last = Some(reply),
            polled = not_taking_over(answers) => break Some(polled),
        }
        let Some(Err(reason)) = &last else {
            break None;
        };
        if tries >= timing.release_tries || halt.is_cancelled() {
            break None;
        }
        tracing::warn!(
            epoch,
            %reason,
            "witness: no answer to the release; sending it again"
        );
        if let Some(p) = current.peer.as_mut() {
            p.witness_failures = p.witness_failures.wrapping_add(1);
        }
        tries += 1;
        tokio::select! {
            biased;
            () = halt.cancelled() => break None,
            polled = not_taking_over(answers) => break Some(polled),
            () = tokio::time::sleep(timing.release_retry_after) => {}
        }
        // Shutdown may have come as the wait ended.
        if halt.is_cancelled() {
            break None;
        }
    };
    // Not handing back any more, so that `unanswered` keeps no lease and
    // starts no hold-down of its own.
    if let Some(p) = current.peer.as_mut() {
        p.handing_back = false;
    }
    let mut next = match last {
        Some(Ok(released)) => {
            if released {
                tracing::info!(epoch, "witness: alert lease handed back to node A");
            } else {
                tracing::info!(
                    epoch,
                    "witness: the alert lease had already lapsed; node A can take it"
                );
            }
            answered(current, Lease::NotHeld)
        }
        Some(Err(reason)) => {
            tracing::warn!(
                epoch,
                %reason,
                tries,
                "witness: no answer to the release; taking the alert lease as handed back to \
                 node A all the same: the witness may have carried it out, and otherwise \
                 it lapses within its length"
            );
            WitnessState {
                lease: Lease::NotHeld,
                ..unanswered(current, t0, &reason, timing)
            }
        }
        // Node A answered before the first release did.
        None => WitnessState {
            lease: Lease::NotHeld,
            ..current
        },
    };
    let now = Instant::now();
    let Some(p) = next.peer.as_mut() else {
        return (next, None);
    };
    p.hold_down_until = Some(now + timing.hand_back_hold_down);
    match gone {
        Some(polled) => {
            tracing::warn!(
                epoch,
                tries,
                "witness: node A is not taking the alert lease after the hand-back; no more \
                 releases, acquiring it again"
            );
            note(p, polled);
            (next, Some(epoch))
        }
        None => {
            p.back_off_until = Some(now + 2 * ttl);
            (next, None)
        }
    }
}

/// The next answer from the other node that shows it not
/// [taking over](peer::Answer::taking_over): not ready, not reaching the
/// witness, sending, or not answering.
async fn not_taking_over(answers: &mut watch::Receiver<Polled>) -> Polled {
    while answers.changed().await.is_ok() {
        let polled = *answers.borrow_and_update();
        if !matches!(polled.seen, Seen::Answered(answer) if answer.taking_over()) {
            return polled;
        }
    }
    std::future::pending().await
}

/// The state after a request that got no definite answer, logging the
/// witness as unreachable the first time. A held lease stays held.
fn unanswered(current: WitnessState, t0: Instant, reason: &str, timing: &Timing) -> WitnessState {
    let mut next = WitnessState {
        reachable: Some(false),
        takeover_at: current.takeover_at.or(Some(t0 + timing.takeover_after)),
        ..current
    };
    if let Some(p) = next.peer.as_mut() {
        p.witness_failures = p.witness_failures.wrapping_add(1);
    }
    if current.reachable != Some(false) {
        tracing::warn!(%reason, "witness: unreachable");
        // Rule 5 acts only on what the other node said since.
        if let Some(p) = next.peer.as_mut() {
            p.seen = Seen::Unknown;
            p.was_sending = false;
        }
    }
    // A lease being handed back is kept: with the witness unreachable it
    // may not be released, and the other node may not get it.
    if next.peer.is_some_and(|p| p.handing_back) {
        tracing::warn!("witness: keeping the alert lease rather than handing it back");
        keep_lease(&mut next, timing);
    }
    next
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
        rejected: false,
        peer: current.peer,
    }
}

/// Three decimal places are plenty, and keep the request readable.
fn round(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

#[cfg(test)]
mod tests;
