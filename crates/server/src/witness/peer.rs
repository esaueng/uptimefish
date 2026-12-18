//! The other node: what this node asks it, and what it answers.
//!
//! With the `peer_*` keys of `[witness]`, each node answers
//! `GET /v1/peer/status` on a second listener, `peer_listen`, which must
//! only be reachable over a private link such as WireGuard, and asks the
//! other node's at `peer_url`. Both sides send
//! `Authorization: Bearer <peer token>`, one token the two nodes share,
//! compared in constant time; anything else gets `401`. The answer is
//!
//! ```json
//! {"node": "a", "sending": false, "role": "passive", "holds_lease": false,
//!  "epoch": null, "witness_reachable": true, "ready": true}
//! ```
//!
//! - `sending`: whether the node checks and sends alerts now, by its
//!   [role](super::Role). Without a live grant, idle B yields to A
//!   until contact with A is lost in both directions. An engine still loading counts as busy;
//! - `holds_lease`: whether it holds a grant whose deadline has not passed,
//!   and `epoch` the lease it holds, or held at the witness's last definite
//!   answer. A node that holds a grant drops it as lost on an answer that
//!   holds a live grant with a strictly higher epoch, to a question asked
//!   at or after its own last grant: the witness granted that lease after
//!   this node's, so this node's is gone, whatever its deadline says (see
//!   [A newer lease wins](#a-newer-lease-wins));
//! - `witness_reachable`: whether its last lease request got a definite
//!   answer;
//! - `ready`: whether it could take the alerts over at once: an active node
//!   while its engine schedules checks, a passive one while its witness
//!   client runs, the witness answers it, and has not rejected it (as with
//!   a `401` for a wrong token). Never while it starts, shuts down, or its
//!   database does not answer.
//!
//! Nothing in it is secret, and the listener serves nothing else.
//!
//! # What each node does
//!
//! The asking is done by a poller (see [`poll`]), which asks only while
//! the answer matters, one request at a time, each given up after
//! [`PEER_REQUEST_TIMEOUT`](super::PEER_REQUEST_TIMEOUT). A timeout, a
//! connection error, any status but `200`, or an answer that makes no sense
//! is no answer. A `401` is no answer too, and is logged as an error: the
//! two nodes' tokens differ.
//!
//! **Both nodes, rule 5.** While the witness cannot be reached, a node asks
//! every 2 s. One that did not hold the lease starts sending once the
//! witness has been unreachable for 2 minutes if the other node does not
//! answer, or answers that it is not sending and this node is node A, the
//! tie-breaker. If the other node is sending, it stays passive. While
//! sending without a grant, it keeps asking, and stops if the other node
//! sends with a live grant; node B also stops if node A sends without one,
//! so that when the two can reach each other again only one goes on. A node
//! that held the lease keeps sending past its deadline under the same two
//! conditions. Either way the witness is still polled every 2 s, and its
//! first definite answer decides, as without a peer.
//!
//! **Node B, the hand-back.** The lease has no preferred node, and node A
//! releases it on every graceful restart, so without this node B would keep
//! the alerts after every deploy of node A, writing across the Atlantic.
//! While node B holds the lease it asks every 5 s. Once node A has answered
//! three times in a row that it is ready, reaches the witness, and is not
//! sending, and the witness answers node B too, node B hands the lease
//! back. Answers that come faster, as those every 2 s during an outage,
//! count only when at least 5 s after the last one counted. The count
//! starts over when the witness cannot be reached as node B asks or is
//! answered, or when any witness call fails in between, even if the next
//! is answered:
//!
//! 1. it hands its engine over, as on a lost lease: no new checks; those in
//!    flight finish and their alerts go out. It keeps renewing the lease
//!    meanwhile, so node A cannot start yet. Should node A stop answering
//!    as ready, or the witness stop answering node B, it keeps the lease
//!    and starts checking again;
//! 2. once its engine has stopped checking, it releases the lease, with
//!    `POST /v1/lease/release {"epoch": n}`. A release without an answer
//!    is sent again, 2 s later, up to 3 tries in all, until one is
//!    answered: `200`, or `409`, which is also what a release the witness
//!    already carried out gets. From the first on, node B takes the lease
//!    as given up, whatever the answer, even none: the witness may have
//!    carried out a release whose answer was lost, and node A may already
//!    hold the next lease. It neither renews nor acquires meanwhile. If no
//!    release reached the witness, the lease lapses within its length,
//!    and node A, or node B once done backing off, takes it. Once the
//!    service or the node starts shutting down, none is sent, one still on
//!    its way is dropped, and the 2 s between two end at once (see
//!    Shutdown);
//! 3. it then backs off: for up to twice the lease's length it does not
//!    acquire, and calls `GET /v1/lease` instead, which takes nothing but
//!    still shows the watchdog that it calls. It asks node A every 2 s, and
//!    acquires again at once if node A stops answering as ready, reaching
//!    the witness and not sending, so a node A that fails just after the
//!    release does not leave the alerts with nobody. The back-off also ends
//!    once the witness names a holder other than node B, or node A answers
//!    that it sends.
//!
//! After a hand-back, kept or not, node B starts no other for 5 minutes,
//! so a node A whose readiness comes and goes cannot make the lease flap.
//!
//! **Node A** never hands back. It acquires the released lease at its next
//! poll, at most a third of the lease's length later.
//!
//! **Timings.** With a 60 s lease, node A sends again at most 20 s, plus
//! request time, after node B releases, and node B checks nothing new from
//! the start of the hand-over until then: as long as its checks in flight
//! take, at most [`HAND_OVER_DRAIN`](uptimefish_engine::HAND_OVER_DRAIN),
//! plus those 20 s. If none of the 3 releases reaches the witness, which
//! takes at most 3 × 3 s plus 2 × 2 s, 13 s, the lease must lapse first:
//! node B renewed it at most 20 s before the first release, so node A
//! sends again at most `ttl_ms` plus a third of it, about 80 s, plus
//! request time, after the first release.
//!
//! If node A fails right after the release, node B finds out from its
//! questions, each given up after 3 s, which it asks every 2 s once the
//! releases are done, at most 6 s after the failure, or once the releases
//! are done if that is later. The worst alignment: node A sends a ready
//! answer just before it fails, which reaches node B just inside the
//! question's 3 s timeout; as that question started over 2 s before,
//! node B asks the next at once, and that one gets no answer within its
//! own 3 s. Node B then stops backing off and acquires at once. Neither node checks in between, and the two never check at once.
//! How soon node B checks again depends on whether a release reached the
//! witness:
//!
//! - a release reached it, and its answer came back: the lease is free,
//!   and node B's acquire gets it. Node B learns of the failure at most
//!   6 s after it, and the acquire takes at most its 10 s timeout, so node
//!   B checks again within about 16 s of node A's failure, plus the time
//!   its engine takes to start. The release's answer, at most 3 s, comes
//!   before node A's failure is noticed;
//! - a release reached it, but no answer came back: node B sends all 3,
//!   which takes up to 13 s, before it acts on node A's answers, and then
//!   acquires: within about 23 s of the first release;
//! - no release reached it: the witness still names node B until its lease
//!   lapses, `ttl_ms` after node B's last renewal, at most a third of it
//!   before the first release. Node B's acquires get `409` until then, and
//!   it tries again every third of the lease, so it checks again within
//!   `ttl_ms` plus a third of it, about 80 s, plus request time, after the
//!   first release.
//!
//! If node A took the lease first, node B
//! waits for it to lapse, as for any holder that stops: at most
//! `4/3 × ttl_ms`, about 80 s, plus request time, after node A's grant,
//! and so under 2 minutes after the release. A node A that stays ready
//! without ever taking the lease, which only a lost grant (rule 6)
//! explains, holds node B back for at most twice the lease's length,
//! 2 minutes.
//!
//! **Shutdown.** Once the service starts shutting down, node B sends
//! nothing more of a hand-back: no release and no retry. A release still
//! on its way, even one still connecting, is dropped, and the 2 s between
//! two end at once. If no release had gone out, or the first was the one
//! dropped, node B keeps the lease, passive, renews it while the service
//! drains, and releases it once, as at any shutdown, when the witness
//! client stops. Otherwise it has taken the lease as given up, and sends
//! nothing more.
//!
//! # A newer lease wins
//!
//! A node asks the other only as above: while the witness cannot be
//! reached, during a hand-back, and while node B holds the lease. If, while
//! it holds a grant, an answer to a question asked at or after its grant
//! says that the other node holds a live grant with a strictly higher
//! epoch, it drops its lease at once, as on a `409`, and calls off a
//! hand-back it had started. Its grant here is the request that first
//! granted the epoch it holds, not the renewals since, so an answer counts
//! the same whether it arrives before or after a renewal's. An equal, lower
//! or missing epoch, an answer to a question asked before its grant, and a
//! higher epoch whose grant has lapsed change nothing. So a node cut off
//! from the witness that has lost its lease to the other node stops as soon
//! as it asks, rather than at its own deadline, up to a lease's length
//! later.
//!
//! Once it has dropped a lease so, a node takes no grant below the other
//! node's epoch, such as a renewal's whose answer was still on its way.
//! The same holds for any live grant the other node reports in an answer
//! to a question asked while a renewal or an acquire is out, whether this
//! node holds a lease then or not: no grant that request brings below it
//! is taken, as one would be dropped on that answer were the grant to
//! arrive first.
//!
//! This relies on the witness never granting an epoch it granted before,
//! even after its storage is wiped, so that a higher epoch always means a
//! later grant. The witness change in uptimefish-cloud guarantees it with
//! clock-derived epochs that never repeat: a new grant's epoch is above the
//! last one's and derived from the witness's clock, so one granted after a
//! wipe is still above any granted before it. They are large, around
//! 1.8e15, and fit a `u64` with room to spare. With a witness that numbers
//! leases from 1 again after a reset, a node still reporting a stale lease
//! from before the reset could make the other give up a valid one. Node B
//! must not run the service against a witness without that change.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uptimefish_storage::Storage;
use url::Url;

use super::{BuildError, Role, Timing, WitnessState, describe, endpoint, read_body};
use crate::config::PeerConfig;
use crate::events::CurrentEngine;
use crate::secret::Secret;

/// The path of the one route the peer listener serves.
pub const STATUS_PATH: &str = "/v1/peer/status";

/// A node, as the witness names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Node {
    /// Node A: breaks rule 5's ties and never hands the lease back.
    A,
    /// Node B: hands the lease back to node A once it is ready.
    B,
}

impl Node {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::A => "a",
            Self::B => "b",
        }
    }
}

impl fmt::Display for Node {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What the other node said, as far as this node's decisions go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Answer {
    pub sending: bool,
    pub holds_lease: bool,
    /// The lease it holds, or held at the witness's last definite answer.
    pub epoch: Option<u64>,
    pub ready: bool,
    pub witness_reachable: bool,
}

impl Answer {
    /// Whether the other node is about to take the lease: ready, reaching
    /// the witness, and not sending yet. What node B hands back to, and
    /// backs off for.
    pub fn taking_over(self) -> bool {
        self.ready && self.witness_reachable && !self.sending
    }

    /// Whether the other node holds a live grant with an epoch strictly
    /// higher than `epoch`. As the witness never grants an epoch it
    /// granted before, and grants a higher one only once the last has
    /// ended, the lease `epoch` names is then gone, whatever its deadline
    /// says. See [A newer lease wins](self#a-newer-lease-wins).
    pub fn supersedes(self, epoch: u64) -> bool {
        self.holds_lease && self.epoch.is_some_and(|theirs| theirs > epoch)
    }
}

/// The other node's latest answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seen {
    /// Not asked since the witness last became unreachable.
    Unknown,
    /// No answer, a `401` included.
    NoAnswer,
    Answered(Answer),
}

/// The peer's part of [`WitnessState`]: what the other node said, and the
/// hand-back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerState {
    pub node: Node,
    /// The other node's latest answer. Cleared when the witness becomes
    /// unreachable, so rule 5 only acts on answers given since.
    pub seen: Seen,
    /// Whether this node was sending without a live grant when `seen`
    /// arrived: it then goes on unless the other node sends with a grant,
    /// rather than starting only if the other node is silent.
    pub was_sending: bool,
    /// Node B is handing the lease back: still held and renewed, but its
    /// engine is handed over; the lease is released once it has stopped
    /// checking.
    pub handing_back: bool,
    /// After a hand-back, node B does not acquire until then.
    pub back_off_until: Option<Instant>,
    /// Node B starts no hand-back before then.
    pub hold_down_until: Option<Instant>,
    /// When the request that first granted the epoch this node holds
    /// started; its renewals leave it. Only an answer to a question asked
    /// at or after it can [supersede](Answer::supersedes) the lease.
    pub granted_at: Option<Instant>,
    /// The highest epoch of the other node's live grants that replaced a
    /// lease of this node's, or that it reported while a renewal or an
    /// acquire was out. No grant below it is taken, such as a renewal's
    /// whose answer was still on its way.
    pub superseded_by: Option<u64>,
    /// How many witness calls have got no definite answer, so the poller
    /// can tell whether one failed while it asked, even if the next one
    /// was answered.
    pub witness_failures: u64,
    /// Whether the last question got an answer; `None` before the first.
    pub reachable: Option<bool>,
    /// `sending` in the last answer; `None` before the first.
    pub last_seen_sending: Option<bool>,
}

impl PeerState {
    /// Before the first question.
    pub fn new(node: Node) -> Self {
        Self {
            node,
            seen: Seen::Unknown,
            was_sending: false,
            handing_back: false,
            back_off_until: None,
            hold_down_until: None,
            granted_at: None,
            superseded_by: None,
            witness_failures: 0,
            reachable: None,
            last_seen_sending: None,
        }
    }

    /// Whether a node already sending without a live grant goes on: unless
    /// the other node sends with one, or, for node B, sends at all.
    pub fn keeps_sending(&self) -> bool {
        match self.seen {
            Seen::Answered(Answer {
                sending: true,
                holds_lease,
                ..
            }) => !holds_lease && self.node == Node::A,
            Seen::Answered(_) | Seen::Unknown | Seen::NoAnswer => true,
        }
    }

    /// Whether a node that did not hold the lease sends once the witness
    /// has been unreachable for the takeover time: if the other node does
    /// not answer, or answers that it is not sending and this is node A.
    /// One that already sends goes on by [`Self::keeps_sending`].
    pub fn takes_over(&self) -> bool {
        if self.was_sending {
            return self.keeps_sending();
        }
        match self.seen {
            Seen::Unknown | Seen::NoAnswer => true,
            Seen::Answered(answer) => !answer.sending && self.node == Node::A,
        }
    }
}

/// The status a node answers, by its witness state and how it is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct PeerStatus {
    pub node: Node,
    pub sending: bool,
    pub role: &'static str,
    pub holds_lease: bool,
    pub epoch: Option<u64>,
    pub witness_reachable: bool,
    pub ready: bool,
}

/// How the node is doing, beyond its witness state.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Health {
    /// From before loading begins through the end of checking.
    pub checking: bool,
    /// Its engine schedules checks.
    pub engine_scheduling: bool,
    /// Its witness client still runs.
    pub client_running: bool,
    /// It is shutting down.
    pub stopping: bool,
    /// Its database answers.
    pub storage_ok: bool,
}

impl PeerStatus {
    /// What `node` answers at `now`.
    pub(crate) fn of(node: Node, state: &WitnessState, now: Instant, health: Health) -> Self {
        // This response is itself evidence of inbound contact.
        let role = state.engine_role(now, health.checking, true);
        let reachable = state.reachable == Some(true);
        let handing_back = state.peer.is_some_and(|p| p.handing_back);
        let ready = !health.stopping
            && health.storage_ok
            && match role {
                Role::Active | Role::ActiveWithoutLease => health.engine_scheduling,
                Role::Passive => {
                    health.client_running && reachable && !state.rejected && !handing_back
                }
                Role::Starting => false,
            };
        Self {
            node,
            sending: role.may_send(),
            role: role.as_str(),
            holds_lease: matches!(state.lease, super::Lease::Held { until, .. } if now < until),
            epoch: state.held_epoch(),
            witness_reachable: reachable,
            ready,
        }
    }
}

/// The part of an answer that is read. Other fields are ignored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub(crate) struct Reply {
    pub node: Node,
    pub sending: bool,
    pub holds_lease: bool,
    /// `null`, or missing, when it holds no lease and held none.
    #[serde(default)]
    pub epoch: Option<u64>,
    pub ready: bool,
    pub witness_reachable: bool,
}

impl From<PeerStatus> for Reply {
    fn from(status: PeerStatus) -> Self {
        Self {
            node: status.node,
            sending: status.sending,
            holds_lease: status.holds_lease,
            epoch: status.epoch,
            ready: status.ready,
            witness_reachable: status.witness_reachable,
        }
    }
}

/// The other node did not answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PeerError {
    /// `401`: the two nodes' peer tokens differ.
    Unauthorized,
    /// Anything else: why, in a few words.
    NoAnswer(String),
}

/// Asks the other node: over HTTP, or a fake in tests.
pub(crate) trait PeerApi: Send + Sync + 'static {
    fn status(&self) -> impl Future<Output = Result<Reply, PeerError>> + Send;
}

/// Which task requested this peer sample.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Poller {
    Regular,
    Passive,
}

/// Asks the other node's peer listener.
#[derive(Clone)]
pub(crate) struct PeerClient {
    pub(crate) silence: crate::degraded::detect::Silence,
    pub(crate) journal: crate::degraded::activation::Gate,
    http: Client,
    url: Url,
    /// `Bearer <token>`, marked sensitive so it is never logged.
    authorization: HeaderValue,
    timeout: Duration,
}

impl PeerClient {
    pub(crate) fn new(config: &PeerConfig, timing: &Timing) -> Result<Self, BuildError> {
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
            url: endpoint(&config.url, STATUS_PATH.trim_start_matches('/')),
            authorization,
            timeout: timing.peer_request_timeout,
            silence: Default::default(),
            journal: Default::default(),
        })
    }
}

impl PeerApi for PeerClient {
    async fn status(&self) -> Result<Reply, PeerError> {
        let mut reply = self.status_from(Poller::Regular).await?;
        // Keep observing superseding grants and rule 5 while suppressing
        // voluntary hand-back until the journal has been reconciled.
        if self.journal.hold_lease() {
            reply.ready = false;
        }
        Ok(reply)
    }
}

impl PeerClient {
    pub(crate) async fn status_from(&self, poller: Poller) -> Result<Reply, PeerError> {
        let deadline = Instant::now() + self.timeout;
        let request = self
            .http
            .get(self.url.clone())
            .header(header::AUTHORIZATION, self.authorization.clone())
            .send();
        let response = tokio::time::timeout_at(deadline, request).await;
        self.silence.observe(poller, matches!(response, Ok(Ok(_))));
        let response = match response {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => return Err(PeerError::NoAnswer(describe(error))),
            Err(_) => return Err(PeerError::NoAnswer("no answer in time".into())),
        };
        match response.status() {
            StatusCode::OK => {}
            StatusCode::UNAUTHORIZED => return Err(PeerError::Unauthorized),
            status => return Err(PeerError::NoAnswer(format!("the peer answered {status}"))),
        }
        let bytes = read_body(response, deadline)
            .await
            .map_err(PeerError::NoAnswer)?;
        serde_json::from_slice(&bytes)
            .map_err(|_| PeerError::NoAnswer("the peer's answer made no sense".into()))
    }
}

/// How a question went, for the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Answered,
    /// An answer naming this node: both are configured as the same node.
    SameNode,
    Unauthorized,
    NoAnswer,
}

/// One question's outcome, as the poller publishes it to the witness
/// client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Polled {
    pub seen: Seen,
    /// When the question started.
    pub asked_at: Instant,
    /// How many answers in a row, this one included, said the other node
    /// is [taking over](Answer::taking_over), counting only those that
    /// arrived at least [`Timing::hand_back_poll_every`] after the last one
    /// counted. A witness call that fails while a question is out, or the
    /// witness being unreachable when it is asked or answered, starts it
    /// over. Counted here, as the witness client may see only the latest
    /// of several.
    pub streak: u32,
}

/// How often to ask the other node in `state`, or `None` while the answer
/// does not matter: every [`Timing::peer_poll_every`] while the witness is
/// unreachable, the lease is being handed back or node B backs off, and
/// every [`Timing::hand_back_poll_every`] while node B holds the lease.
pub(crate) fn poll_every(state: &WitnessState, now: Instant, timing: &Timing) -> Option<Duration> {
    let peer = state.peer.as_ref()?;
    if state.reachable == Some(false) || peer.handing_back || peer.back_off_until.is_some() {
        Some(timing.peer_poll_every)
    } else if peer.node == Node::B && state.role(now) == Role::Active {
        Some(timing.hand_back_poll_every)
    } else {
        None
    }
}

/// Asks the other node as often as [`poll_every`] says, by the state
/// `witness` publishes, and publishes each outcome on `out`, until `stop`.
pub(crate) async fn poll(
    client: impl PeerApi,
    node: Node,
    mut witness: watch::Receiver<WitnessState>,
    out: watch::Sender<Polled>,
    stop: CancellationToken,
    timing: Timing,
) {
    let mut streak = 0;
    // When the last answer counted in `streak` arrived.
    let mut counted_at: Option<Instant> = None;
    // When the last question started, while asking.
    let mut last: Option<Instant> = None;
    // How the last question went, so each change is logged once.
    let mut was: Option<Outcome> = None;
    loop {
        let now = Instant::now();
        let state = *witness.borrow_and_update();
        // Answers while the witness cannot be reached count toward no
        // hand-back.
        if state.reachable == Some(false) {
            streak = 0;
            counted_at = None;
        }
        let every = poll_every(&state, now, &timing);
        let due = match (every, last) {
            (Some(every), Some(last)) => Some(last + every),
            (Some(_), None) => Some(now),
            (None, _) => {
                // A streak must be answers in a row, asked for in a row.
                streak = 0;
                counted_at = None;
                last = None;
                None
            }
        };
        if due.is_none_or(|due| now < due) {
            let wake = [due, state.next_change(now)].into_iter().flatten().min();
            tokio::select! {
                biased;
                () = stop.cancelled() => return,
                changed = witness.changed() => if changed.is_err() { return },
                () = sleep_until(wake) => {}
            }
            continue;
        }
        last = Some(now);
        let failures = witness_failures(&state);
        let reply = tokio::select! {
            biased;
            () = stop.cancelled() => return,
            reply = client.status() => reply,
        };
        let (outcome, seen) = match reply {
            Ok(reply) if reply.node == node => (Outcome::SameNode, Seen::NoAnswer),
            Ok(reply) => (
                Outcome::Answered,
                Seen::Answered(Answer {
                    sending: reply.sending,
                    holds_lease: reply.holds_lease,
                    epoch: reply.epoch,
                    ready: reply.ready,
                    witness_reachable: reply.witness_reachable,
                }),
            ),
            Err(PeerError::Unauthorized) => (Outcome::Unauthorized, Seen::NoAnswer),
            Err(PeerError::NoAnswer(reason)) => {
                if was != Some(Outcome::NoAnswer) {
                    tracing::warn!(%reason, "peer: no answer from the other node");
                }
                (Outcome::NoAnswer, Seen::NoAnswer)
            }
        };
        if was != Some(outcome) {
            match outcome {
                Outcome::Answered if was.is_some() => {
                    tracing::info!("peer: the other node answers again");
                }
                Outcome::SameNode => tracing::error!(
                    %node,
                    "peer: the other node says it is this node too, so this node takes it as \
                     not answering; check witness.node on both"
                ),
                Outcome::Unauthorized => tracing::error!(
                    "peer: the other node answered 401, so this node takes it as not answering; \
                     the two nodes' peer tokens differ"
                ),
                Outcome::Answered | Outcome::NoAnswer => {}
            }
        }
        was = Some(outcome);
        let arrived = Instant::now();
        // The witness failed while the question was out, even if it has
        // answered since, or cannot be reached now.
        let witness_failed = {
            let now = witness.borrow();
            now.reachable == Some(false) || witness_failures(&now) != failures
        };
        match seen {
            _ if witness_failed => {
                streak = 0;
                counted_at = None;
            }
            // The 2 s questions of an outage or a hand-back count no
            // faster than those of a node B that holds the lease.
            Seen::Answered(answer) if answer.taking_over() => {
                if counted_at.is_none_or(|at| arrived >= at + timing.hand_back_poll_every) {
                    streak += 1;
                    counted_at = Some(arrived);
                }
            }
            _ => {
                streak = 0;
                counted_at = None;
            }
        }
        out.send_replace(Polled {
            seen,
            asked_at: now,
            streak,
        });
    }
}

/// How many witness calls have failed, by `state`.
fn witness_failures(state: &WitnessState) -> u64 {
    state.peer.map_or(0, |p| p.witness_failures)
}

async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// What the peer listener answers from.
#[derive(Clone)]
pub struct PeerEndpoint {
    pub node: Node,
    pub token: Secret,
    pub witness: watch::Receiver<WitnessState>,
    pub engine: CurrentEngine,
    pub shutdown: CancellationToken,
    pub storage: Arc<dyn Storage>,
}

/// The peer listener's application: `GET /v1/peer/status` and nothing
/// else.
pub fn router(endpoint: PeerEndpoint) -> Router {
    Router::new()
        .route(STATUS_PATH, get(status))
        .with_state(endpoint)
}

// A standby can need a fresh, schema-verified connection to the remote
// primary. Give it the same budget as /readyz, inside the peer request deadline.
async fn storage_ready<E>(probe: impl Future<Output = Result<u64, E>>) -> bool {
    matches!(
        tokio::time::timeout(crate::app::STORAGE_PROBE_TIMEOUT, probe).await,
        Ok(Ok(_))
    )
}

/// `GET /v1/peer/status`: this node's [`PeerStatus`], with the peer token.
async fn status(State(endpoint): State<PeerEndpoint>, headers: HeaderMap) -> Response {
    let no_store = [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))];
    if !authorized(&headers, &endpoint.token) {
        return (StatusCode::UNAUTHORIZED, no_store).into_response();
    }
    // Record before probing, then refresh before replying so a slow
    // probe cannot shorten the period after we advertise idle.
    endpoint.engine.contact.note();
    let storage_ok = storage_ready(endpoint.storage.count_users()).await;
    // Sample the deadline before the supervisor flag. A start that
    // sets the flag later must recheck its permission at a later time.
    endpoint.engine.contact.note();
    let state = endpoint.witness.borrow();
    let now = Instant::now();
    let health = Health {
        checking: endpoint.engine.checking(),
        engine_scheduling: endpoint.engine.scheduling(),
        // The witness client stops only at shutdown, or if it fails.
        client_running: endpoint.witness.has_changed().is_ok(),
        stopping: endpoint.shutdown.is_cancelled(),
        storage_ok: storage_ok && !endpoint.engine.journal.pending(),
    };
    let status = PeerStatus::of(endpoint.node, &state, now, health);
    (StatusCode::OK, no_store, Json(status)).into_response()
}

/// Whether `headers` carry `Authorization: Bearer <token>`.
fn authorized(headers: &HeaderMap, token: &Secret) -> bool {
    let Some(presented) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.as_bytes().strip_prefix(b"Bearer "))
    else {
        return false;
    };
    same_secret(presented, token.expose().as_bytes())
}

/// Whether `presented` is `expected`, taking the same time wherever they
/// first differ: every byte of `expected` is compared, whatever was
/// presented.
fn same_secret(presented: &[u8], expected: &[u8]) -> bool {
    let mut differ = u8::from(presented.len() != expected.len());
    for (i, &byte) in expected.iter().enumerate() {
        differ |= std::hint::black_box(presented.get(i).copied().unwrap_or(0) ^ byte);
    }
    std::hint::black_box(differ) == 0
}

#[cfg(test)]
mod tests;
