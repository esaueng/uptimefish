//! The peer: rule 5's decisions and the status by the state alone; two
//! simulated nodes, with a simulated witness that keeps the real lease
//! rules and simulated links between them, under Tokio's paused clock, so
//! that minutes of the protocol run at the real timings, deterministically;
//! and the peer listener and its client over loopback, in real time.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Mutex;

use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use uptimefish_engine::{EngineError, Throughput};

use super::*;
use crate::supervisor::{Engines, Started, supervise};
use crate::witness::{
    Figures, HAND_BACK_POLL_EVERY, Lease, LeaseApi, PEER_POLL_EVERY, PEER_REQUEST_TIMEOUT,
    RELEASE_RETRY_AFTER, RELEASE_TIMEOUT, REQUEST_TIMEOUT, Refused, Reply as LeaseReply, Stats,
    StatusReply, Witness, fold,
};

const SEC: Duration = Duration::from_secs(1);
const MIN: Duration = Duration::from_secs(60);
const TOKEN: &str = "peer-s3cret-0123456789abcdef0123456789ab";

fn answer(sending: bool, holds_lease: bool) -> Seen {
    Seen::Answered(Answer {
        sending,
        holds_lease,
        epoch: None,
        ready: true,
        witness_reachable: true,
    })
}

#[test]
fn rule_5_by_what_the_other_node_said() {
    for node in [Node::A, Node::B] {
        let with = |seen, was_sending| PeerState {
            seen,
            was_sending,
            ..PeerState::new(node)
        };
        // Not sending yet: only if the other node is silent, or is not
        // sending and this is node A.
        assert!(with(Seen::Unknown, false).takes_over());
        assert!(with(Seen::NoAnswer, false).takes_over());
        assert!(!with(answer(true, true), false).takes_over());
        assert!(!with(answer(true, false), false).takes_over());
        assert_eq!(
            with(answer(false, false), false).takes_over(),
            node == Node::A
        );
        // Already sending: on, unless the other node sends with a grant,
        // or, for node B, sends at all.
        assert!(with(Seen::NoAnswer, true).takes_over());
        assert!(with(answer(false, false), true).takes_over());
        assert!(!with(answer(true, true), true).takes_over());
        assert_eq!(
            with(answer(true, false), true).takes_over(),
            node == Node::A
        );
        // A holder past its deadline counts as already sending.
        assert!(with(Seen::Unknown, false).keeps_sending());
        assert!(with(answer(false, false), false).keeps_sending());
        assert!(!with(answer(true, true), false).keeps_sending());
        assert_eq!(
            with(answer(true, false), false).keeps_sending(),
            node == Node::A
        );
    }
}

#[tokio::test(start_paused = true)]
async fn the_role_follows_the_peer_while_the_witness_cannot_be_reached() {
    let now = Instant::now();
    let later = now + 30 * SEC;
    let state = |node, seen, lease, takeover_at| WitnessState {
        lease,
        reachable: Some(false),
        takeover_at: Some(takeover_at),
        rejected: false,
        peer: Some(PeerState {
            seen,
            ..PeerState::new(node)
        }),
    };
    let not_held = |node, seen| state(node, seen, Lease::NotHeld, now);
    // Not holding the lease, past the takeover time.
    assert_eq!(
        not_held(Node::B, Seen::NoAnswer).role(now),
        Role::ActiveWithoutLease
    );
    assert_eq!(
        not_held(Node::B, Seen::Unknown).role(now),
        Role::ActiveWithoutLease
    );
    assert_eq!(
        not_held(Node::B, answer(true, true)).role(now),
        Role::Passive
    );
    assert_eq!(
        not_held(Node::A, answer(true, false)).role(now),
        Role::Passive
    );
    assert_eq!(
        not_held(Node::B, answer(false, false)).role(now),
        Role::Passive
    );
    assert_eq!(
        not_held(Node::A, answer(false, false)).role(now),
        Role::ActiveWithoutLease
    );
    // Before the takeover time, whatever the other node says.
    let early = state(Node::A, Seen::NoAnswer, Lease::Unknown, later);
    assert_eq!(early.role(now), Role::Starting);
    assert_eq!(early.role(later), Role::ActiveWithoutLease);
    // Held, past the deadline: on, unless the other node has a grant.
    let lapsed = Lease::Held {
        epoch: 4,
        until: now,
    };
    let holder = |node, seen| state(node, seen, lapsed, later);
    assert_eq!(
        holder(Node::B, answer(false, false)).role(now),
        Role::ActiveWithoutLease
    );
    assert_eq!(holder(Node::B, answer(true, true)).role(now), Role::Passive);
    assert_eq!(holder(Node::A, answer(true, true)).role(now), Role::Passive);
    assert_eq!(
        holder(Node::B, answer(true, false)).role(now),
        Role::Passive
    );
    assert_eq!(
        holder(Node::A, answer(true, false)).role(now),
        Role::ActiveWithoutLease
    );
    // Held before the deadline: active whatever the other node says, but
    // passive while handing it back.
    let mut granted = state(
        Node::B,
        answer(true, true),
        Lease::Held {
            epoch: 4,
            until: later,
        },
        later,
    );
    granted.reachable = Some(true);
    assert_eq!(granted.role(now), Role::Active);
    granted.peer.as_mut().unwrap().handing_back = true;
    assert_eq!(granted.role(now), Role::Passive);
}

#[tokio::test(start_paused = true)]
async fn the_status_says_whether_the_node_could_take_over_at_once() {
    let now = Instant::now();
    let healthy = Health {
        checking: false,
        engine_scheduling: false,
        client_running: true,
        stopping: false,
        storage_ok: true,
    };
    let passive = WitnessState {
        lease: Lease::NotHeld,
        reachable: Some(true),
        ..WitnessState::START
    };
    assert_eq!(
        PeerStatus::of(Node::A, &passive, now, healthy),
        PeerStatus {
            node: Node::A,
            sending: false,
            role: "passive",
            holds_lease: false,
            epoch: None,
            witness_reachable: true,
            ready: true,
        }
    );
    let ready = |state: &WitnessState, health| PeerStatus::of(Node::A, state, now, health).ready;
    // Not while the witness rejects it, cannot be reached, or before it
    // answered; nor while the client, the database or the node stops.
    let rejected = WitnessState {
        rejected: true,
        ..passive
    };
    assert!(!ready(&rejected, healthy));
    let cut_off = WitnessState {
        reachable: Some(false),
        takeover_at: Some(now + MIN),
        ..passive
    };
    assert!(!ready(&cut_off, healthy));
    assert!(!PeerStatus::of(Node::A, &cut_off, now, healthy).witness_reachable);
    assert!(!ready(&WitnessState::START, healthy));
    for unhealthy in [
        Health {
            client_running: false,
            ..healthy
        },
        Health {
            stopping: true,
            ..healthy
        },
        Health {
            storage_ok: false,
            ..healthy
        },
    ] {
        assert!(!ready(&passive, unhealthy));
    }
    // Active: ready once its engine schedules checks.
    let held = WitnessState {
        lease: Lease::Held {
            epoch: 9,
            until: now + MIN,
        },
        ..passive
    };
    let status = PeerStatus::of(Node::A, &held, now, healthy);
    assert_eq!(
        (
            status.sending,
            status.holds_lease,
            status.epoch,
            status.ready
        ),
        (true, true, Some(9), false)
    );
    let scheduling = Health {
        engine_scheduling: true,
        ..healthy
    };
    assert!(ready(&held, scheduling));
    // Past the deadline, the grant is no longer live.
    let status = PeerStatus::of(Node::A, &held, now + MIN, scheduling);
    assert_eq!((status.holds_lease, status.epoch), (false, Some(9)));
}

#[test]
fn tokens_compare_whole() {
    assert!(same_secret(b"abc", b"abc"));
    for other in [&b"abd"[..], b"ab", b"abcd", b"", b"ABC"] {
        assert!(!same_secret(other, b"abc"), "{other:?}");
    }
}

/// While the witness answers and node A holds the lease, node A does not
/// ask node B at all, and node B asks node A only while it matters.
#[tokio::test(start_paused = true)]
async fn the_peer_is_asked_only_while_it_matters() {
    let now = Instant::now();
    let timing = Timing::DEFAULT;
    let state = |node, lease, reachable| WitnessState {
        lease,
        reachable: Some(reachable),
        takeover_at: (!reachable).then_some(now + MIN),
        rejected: false,
        peer: Some(PeerState::new(node)),
    };
    let held = Lease::Held {
        epoch: 1,
        until: now + MIN,
    };
    assert_eq!(poll_every(&state(Node::A, held, true), now, &timing), None);
    assert_eq!(
        poll_every(&state(Node::A, Lease::NotHeld, true), now, &timing),
        None
    );
    assert_eq!(
        poll_every(&state(Node::B, Lease::NotHeld, true), now, &timing),
        None
    );
    assert_eq!(
        poll_every(&state(Node::B, held, true), now, &timing),
        Some(HAND_BACK_POLL_EVERY)
    );
    for node in [Node::A, Node::B] {
        assert_eq!(
            poll_every(&state(node, Lease::NotHeld, false), now, &timing),
            Some(PEER_POLL_EVERY)
        );
        assert_eq!(
            poll_every(&state(node, held, false), now, &timing),
            Some(PEER_POLL_EVERY)
        );
    }
    let mut backing_off = state(Node::B, Lease::NotHeld, true);
    backing_off.peer.as_mut().unwrap().back_off_until = Some(now + MIN);
    assert_eq!(
        poll_every(&backing_off, now, &timing),
        Some(PEER_POLL_EVERY)
    );
    assert_eq!(poll_every(&WitnessState::START, now, &timing), None);
}

#[tokio::test(start_paused = true)]
async fn a_reconnecting_peer_has_two_seconds_for_storage() {
    let replacement = async {
        tokio::time::sleep(Duration::from_millis(1700)).await;
        Ok::<u64, ()>(0)
    };
    assert!(storage_ready(replacement).await);
    assert!(!storage_ready(async { Err(()) }).await);

    let start = Instant::now();
    assert!(!storage_ready(std::future::pending::<Result<u64, ()>>()).await);
    assert_eq!(start.elapsed(), 2 * SEC);
    assert!(start.elapsed() < PEER_REQUEST_TIMEOUT);
}

// The listener and its client, over loopback.

/// A peer listener for node A in `state`, with an empty database.
async fn listener(state: WitnessState) -> (SocketAddr, watch::Sender<WitnessState>, CurrentEngine) {
    let store = uptimefish_storage::SqliteStore::open_in_memory()
        .await
        .unwrap();
    let (tx, rx) = watch::channel(state);
    let engine = CurrentEngine::default();
    let app = router(PeerEndpoint {
        node: Node::A,
        token: Secret::new(TOKEN),
        witness: rx,
        engine: engine.clone(),
        shutdown: CancellationToken::new(),
        storage: crate::database::Database::Sqlite(store).storage(),
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (addr, tx, engine)
}

fn passive() -> WitnessState {
    WitnessState {
        lease: Lease::NotHeld,
        reachable: Some(true),
        ..WitnessState::START
    }
}

#[tokio::test]
async fn the_status_needs_the_peer_token() {
    let (addr, _tx, engine) = listener(passive()).await;
    let http = reqwest::Client::new();
    let url = format!("http://{addr}{STATUS_PATH}");
    for authorization in [
        None,
        Some(format!("Bearer {TOKEN}x")),
        Some(format!("Bearer {}", &TOKEN[1..])),
        Some(format!("bearer {TOKEN}")),
        Some(format!("Bearer  {TOKEN}")),
        Some(format!("Basic {TOKEN}")),
        Some(TOKEN.to_owned()),
        Some("Bearer ".to_owned()),
    ] {
        let mut request = http.get(&url);
        if let Some(authorization) = &authorization {
            request = request.header("authorization", authorization);
        }
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), 401, "{authorization:?}");
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert_eq!(response.text().await.unwrap(), "");
    }

    assert!(engine.contact.until(Instant::now()).is_none());
    let response = http.get(&url).bearer_auth(TOKEN).send().await.unwrap();
    assert!(engine.contact.until(Instant::now()).is_some());
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(
        body,
        serde_json::json!({
            "node": "a",
            "sending": false,
            "role": "passive",
            "holds_lease": false,
            "epoch": null,
            "witness_reachable": true,
            "ready": true,
        })
    );

    // Nothing else is served, with the token or without.
    for path in ["/", "/readyz", "/healthz", "/v1/peer", "/api/v1/monitors"] {
        let response = http
            .get(format!("http://{addr}{path}"))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 404, "{path}");
    }
    let response = http.post(&url).bearer_auth(TOKEN).send().await.unwrap();
    assert_eq!(response.status(), 405);
}

fn client_config(addr: SocketAddr, token: &str) -> PeerConfig {
    PeerConfig {
        node: Node::B,
        listen: "127.0.0.1:0".parse().unwrap(),
        url: Url::parse(&format!("http://{addr}")).unwrap(),
        token: Secret::new(token),
    }
}

#[tokio::test]
async fn the_client_reads_the_status_and_takes_anything_else_as_no_answer() {
    let (addr, tx, _) = listener(passive()).await;
    let timing = Timing {
        peer_request_timeout: Duration::from_millis(300),
        ..Timing::DEFAULT
    };
    let client = PeerClient::new(&client_config(addr, TOKEN), &timing).unwrap();
    assert_eq!(
        client.status().await,
        Ok(Reply {
            node: Node::A,
            sending: false,
            holds_lease: false,
            epoch: None,
            ready: true,
            witness_reachable: true,
        })
    );
    tx.send_replace(WitnessState {
        lease: Lease::Held {
            epoch: 3,
            until: Instant::now() + MIN,
        },
        ..passive()
    });
    let reply = client.status().await.unwrap();
    assert!(reply.sending && reply.holds_lease && !reply.ready);
    assert_eq!(reply.epoch, Some(3));

    // A token the other node does not share: a 401, told apart.
    let other = "peer-other-0123456789abcdef0123456789ab";
    let wrong = PeerClient::new(&client_config(addr, other), &timing).unwrap();
    assert_eq!(wrong.status().await, Err(PeerError::Unauthorized));

    // Nothing listening.
    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_addr = closed.local_addr().unwrap();
    drop(closed);
    let nobody = PeerClient::new(&client_config(closed_addr, TOKEN), &timing).unwrap();
    assert!(matches!(nobody.status().await, Err(PeerError::NoAnswer(_))));

    // A listener that never answers, given up on in time.
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let silent_addr = silent.local_addr().unwrap();
    let held = tokio::spawn(async move {
        let mut open = Vec::new();
        loop {
            let (socket, _) = silent.accept().await.unwrap();
            open.push(socket);
        }
    });
    let hanging = PeerClient::new(&client_config(silent_addr, TOKEN), &timing).unwrap();
    let started = std::time::Instant::now();
    assert_eq!(
        hanging.status().await,
        Err(PeerError::NoAnswer("no answer in time".into()))
    );
    assert!(started.elapsed() < Duration::from_secs(2));
    held.abort();

    // An answer that makes no sense.
    let app = Router::new().route(
        STATUS_PATH,
        get(|| async { Json(serde_json::json!({"node": "a", "sending": "yes"})) }),
    );
    let odd = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let odd_addr = odd.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(odd, app).await.unwrap() });
    let confused = PeerClient::new(&client_config(odd_addr, TOKEN), &timing).unwrap();
    assert!(matches!(
        confused.status().await,
        Err(PeerError::NoAnswer(_))
    ));
}

// Two simulated nodes.

/// How long each simulated request takes when it is answered.
const LATENCY: Duration = Duration::from_millis(50);
/// How long a simulated engine takes to load, and to stop checking once
/// handed over.
const LOAD: Duration = Duration::from_secs(1);
const DRAIN: Duration = Duration::from_secs(5);
const TTL: Duration = Duration::from_secs(60);

/// Something the simulated witness did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Event {
    at: Instant,
    node: Node,
    what: &'static str,
}

#[derive(Default)]
struct SimLease {
    holder: Option<Node>,
    epoch: u64,
    expires: Option<Instant>,
    cut_off: HashSet<Node>,
    /// With `Some(start)`, epochs are clock-derived and never repeat, even
    /// across a reset, as the witness change in uptimefish-cloud makes
    /// them: `max(previous + 1, now_ms * 1024 + 1023)`, around 1.8e15. The
    /// clock reads [`WALL_CLOCK_MS`] at `start`. Otherwise they count up
    /// from 1.
    clock: Option<Instant>,
    /// How many of the next releases are carried out, if they can be, but
    /// their replies lost, each given up after [`RELEASE_TIMEOUT`] as in
    /// production.
    lose_release_replies: usize,
    /// How many of the next releases are lost on the way, never reaching
    /// the witness.
    drop_releases: usize,
    events: Vec<Event>,
}

/// What the simulated witness's clock reads when a test starts it, in ms
/// since the Unix epoch.
const WALL_CLOCK_MS: u64 = 1_800_000_000_000;

impl SimLease {
    /// The epoch of the next grant.
    fn next_epoch(&self, now: Instant) -> u64 {
        match self.clock {
            Some(start) => {
                let now_ms = WALL_CLOCK_MS + u64::try_from((now - start).as_millis()).unwrap();
                (self.epoch + 1).max(now_ms * 1024 + 1023)
            }
            None => self.epoch + 1,
        }
    }

    fn live(&self, now: Instant) -> Option<Node> {
        self.holder
            .filter(|_| self.expires.is_some_and(|at| at > now))
    }

    fn record(&mut self, node: Node, what: &'static str) {
        self.events.push(Event {
            at: Instant::now(),
            node,
            what,
        });
    }
}

/// A witness with the real lease rules: an acquire starts a new epoch when
/// the lease is free or lapsed, a renewal needs the holder's current epoch
/// before it lapses, and a release frees it at once.
struct SimWitness(Mutex<SimLease>);

impl SimWitness {
    fn cut_off(&self, node: Node, cut: bool) {
        let mut lease = self.0.lock().unwrap();
        if cut {
            lease.cut_off.insert(node);
        } else {
            lease.cut_off.remove(&node);
        }
    }

    /// Starts over with no lease and no epoch, as a witness whose storage
    /// was reset.
    fn reset(&self) {
        let mut lease = self.0.lock().unwrap();
        lease.holder = None;
        lease.epoch = 0;
        lease.expires = None;
    }

    /// Frees the lease without its holder knowing, as when it releases it
    /// on its way down and a restarted process acquires it again.
    fn free(&self) {
        let mut lease = self.0.lock().unwrap();
        if let Some(node) = lease.holder.take() {
            lease.record(node, "freed");
        }
    }

    fn holder(&self) -> Option<Node> {
        self.0.lock().unwrap().live(Instant::now())
    }

    fn epoch(&self) -> u64 {
        self.0.lock().unwrap().epoch
    }

    fn events(&self, node: Node, what: &str) -> Vec<Instant> {
        self.0
            .lock()
            .unwrap()
            .events
            .iter()
            .filter(|e| e.node == node && e.what == what)
            .map(|e| e.at)
            .collect()
    }

    /// Waits as a request does: [`LATENCY`], or the request timeout for a
    /// node cut off from the witness.
    async fn reach(&self, node: Node) -> Result<(), String> {
        let cut = self.0.lock().unwrap().cut_off.contains(&node);
        if cut {
            tokio::time::sleep(REQUEST_TIMEOUT).await;
            return Err("no answer in time".into());
        }
        tokio::time::sleep(LATENCY).await;
        Ok(())
    }
}

struct SimClient {
    witness: Arc<SimWitness>,
    node: Node,
    /// The node's engines, to catch a release while one still checks.
    engine: Arc<Mutex<EngineLog>>,
}

impl LeaseApi for SimClient {
    async fn lease(&self, epoch: Option<u64>, _: Option<Stats>) -> Result<LeaseReply, String> {
        self.witness.reach(self.node).await?;
        let now = Instant::now();
        let mut lease = self.witness.0.lock().unwrap();
        let live = lease.live(now);
        match epoch {
            None if live.is_none() => {
                lease.epoch = lease.next_epoch(now);
                lease.holder = Some(self.node);
                lease.expires = Some(now + TTL);
                lease.record(self.node, "acquired");
            }
            Some(epoch) if live == Some(self.node) && epoch == lease.epoch => {
                lease.expires = Some(now + TTL);
                lease.record(self.node, "renewed");
            }
            _ => {
                lease.record(self.node, "refused");
                let holder = live.map(|node| node.as_str().to_owned());
                return Ok(LeaseReply::Refused(Refused::new(
                    async move { Some(holder) },
                )));
            }
        }
        Ok(LeaseReply::Granted {
            epoch: lease.epoch,
            ttl: TTL,
        })
    }

    async fn release(&self, epoch: u64) -> Result<bool, String> {
        let dropped = {
            let mut lease = self.witness.0.lock().unwrap();
            lease.record(self.node, "release sent");
            let dropped = lease.drop_releases > 0;
            if dropped {
                lease.drop_releases -= 1;
                lease.record(self.node, "release dropped");
            }
            dropped
        };
        if dropped {
            tokio::time::sleep(RELEASE_TIMEOUT).await;
            return Err("no answer in time".into());
        }
        self.witness.reach(self.node).await?;
        let (released, lose_reply) = {
            let mut lease = self.witness.0.lock().unwrap();
            let released = lease.live(Instant::now()) == Some(self.node) && lease.epoch == epoch;
            if released {
                lease.holder = None;
                lease.record(self.node, "released");
                if self.engine.lock().unwrap().checking > 0 {
                    lease.record(self.node, "released while checking");
                }
            }
            let lose_reply = lease.lose_release_replies > 0;
            if lose_reply {
                lease.lose_release_replies -= 1;
            }
            (released, lose_reply)
        };
        if lose_reply {
            tokio::time::sleep(RELEASE_TIMEOUT - LATENCY).await;
            return Err("no answer in time".into());
        }
        Ok(released)
    }

    async fn status(&self) -> Result<StatusReply, String> {
        self.witness.reach(self.node).await?;
        let mut lease = self.witness.0.lock().unwrap();
        lease.record(self.node, "status");
        Ok(StatusReply::Answered {
            holder: lease
                .live(Instant::now())
                .map(|node| node.as_str().to_owned()),
        })
    }
}

/// How a node's peer listener answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Link {
    /// With the node's real status.
    Up,
    /// Refuses connections, as a node that is down.
    Down,
    /// Never answers.
    Hang,
    /// `401`, as with tokens that differ.
    Unauthorized,
    /// Always ready, reaching the witness and not sending, whatever the
    /// node does: a node A that never takes the lease.
    AlwaysReady,
}

/// What one node's simulated engines did.
#[derive(Debug, Default)]
struct EngineLog {
    starts: usize,
    checking: usize,
    scheduling: bool,
}

/// Engines checking on both nodes.
#[derive(Debug, Default)]
struct Both {
    checking: usize,
    max: usize,
}

/// Marks an engine as checking until dropped, as when it stops or its
/// node crashes.
struct Checking {
    log: Arc<Mutex<EngineLog>>,
    both: Arc<Mutex<Both>>,
}

impl Checking {
    fn new(log: Arc<Mutex<EngineLog>>, both: Arc<Mutex<Both>>) -> Self {
        {
            let mut log = log.lock().unwrap();
            log.starts += 1;
            log.checking += 1;
        }
        {
            let mut both = both.lock().unwrap();
            both.checking += 1;
            both.max = both.max.max(both.checking);
        }
        Self { log, both }
    }
}

impl Drop for Checking {
    fn drop(&mut self) {
        let mut log = self.log.lock().unwrap();
        log.checking -= 1;
        log.scheduling = false;
        self.both.lock().unwrap().checking -= 1;
    }
}

/// Engines that load for [`LOAD`], schedule until stopped or handed over,
/// then check for [`DRAIN`] more.
struct SimEngines {
    log: Arc<Mutex<EngineLog>>,
    both: Arc<Mutex<Both>>,
}

impl Engines for SimEngines {
    fn start(
        &mut self,
        shutdown: CancellationToken,
        hand_over: CancellationToken,
        _epoch: Option<u64>,
        _degraded: bool,
    ) -> Started {
        let checking = Checking::new(self.log.clone(), self.both.clone());
        let stopped = CancellationToken::new();
        let checks_stopped = stopped.clone();
        let run = Box::pin(async move {
            let log = checking.log.clone();
            tokio::select! {
                biased;
                () = shutdown.cancelled() => {}
                () = hand_over.cancelled() => {}
                () = async {
                    tokio::time::sleep(LOAD).await;
                    log.lock().unwrap().scheduling = true;
                    std::future::pending::<()>().await;
                } => {}
            }
            log.lock().unwrap().scheduling = false;
            tokio::time::sleep(DRAIN).await;
            drop(checking);
            stopped.cancel();
            Ok::<(), EngineError>(())
        });
        Started {
            run,
            checks_stopped: Box::pin(checks_stopped.cancelled_owned()),
        }
    }
}

/// No figures: none matter here.
struct NoFigures;

impl Figures for NoFigures {
    fn throughput(&self, _: Duration) -> Throughput {
        Throughput {
            started: false,
            span: Duration::ZERO,
            expected: 0,
            stored: 0,
            booked_per_minute: 0.0,
        }
    }
}

/// The other node, as one node's poller asks it.
struct SimPeer {
    other: Node,
    state: watch::Receiver<WitnessState>,
    engine: Arc<Mutex<EngineLog>>,
    link: Arc<Mutex<Link>>,
}

impl PeerApi for SimPeer {
    async fn status(&self) -> Result<Reply, PeerError> {
        let link = *self.link.lock().unwrap();
        match link {
            Link::Down => return Err(PeerError::NoAnswer("could not connect".into())),
            Link::Hang => {
                tokio::time::sleep(PEER_REQUEST_TIMEOUT).await;
                return Err(PeerError::NoAnswer("no answer in time".into()));
            }
            Link::Unauthorized => {
                tokio::time::sleep(LATENCY).await;
                return Err(PeerError::Unauthorized);
            }
            Link::AlwaysReady => {
                tokio::time::sleep(LATENCY).await;
                return Ok(Reply {
                    node: self.other,
                    sending: false,
                    holds_lease: false,
                    epoch: None,
                    ready: true,
                    witness_reachable: true,
                });
            }
            Link::Up => tokio::time::sleep(LATENCY).await,
        }
        // As the other node answers, after the latency.
        if *self.link.lock().unwrap() != Link::Up {
            return Err(PeerError::NoAnswer("connection reset".into()));
        }
        let state = *self.state.borrow();
        let engine = self.engine.lock().unwrap();
        let health = Health {
            checking: engine.checking > 0,
            engine_scheduling: engine.scheduling,
            client_running: true,
            stopping: false,
            storage_ok: true,
        };
        Ok(PeerStatus::of(self.other, &state, Instant::now(), health).into())
    }
}

/// One node's parts, made before either node starts, so each can be asked
/// by the other.
struct Parts {
    publish: Option<watch::Sender<WitnessState>>,
    state: watch::Receiver<WitnessState>,
    engine: Arc<Mutex<EngineLog>>,
    link: Arc<Mutex<Link>>,
}

impl Parts {
    fn new() -> Self {
        let (publish, state) = watch::channel(WitnessState::START);
        Self {
            publish: Some(publish),
            state,
            engine: Arc::default(),
            link: Arc::new(Mutex::new(Link::Down)),
        }
    }
}

/// Two nodes, one witness.
struct Cluster {
    witness: Arc<SimWitness>,
    both: Arc<Mutex<Both>>,
    a: Parts,
    b: Parts,
}

/// A started node.
struct SimNode {
    state: watch::Receiver<WitnessState>,
    witness: Witness,
    supervisor: JoinHandle<Result<(), EngineError>>,
    engine: Arc<Mutex<EngineLog>>,
    link: Arc<Mutex<Link>>,
    /// The service's shutdown, which the supervisor and the witness client
    /// share, as in the server.
    stopping: CancellationToken,
}

impl Cluster {
    fn new() -> Self {
        Self {
            witness: Arc::new(SimWitness(Mutex::default())),
            both: Arc::default(),
            a: Parts::new(),
            b: Parts::new(),
        }
    }

    fn parts(&mut self, node: Node) -> &mut Parts {
        match node {
            Node::A => &mut self.a,
            Node::B => &mut self.b,
        }
    }

    /// Starts `node`, with or without a peer.
    fn start(&mut self, node: Node, with_peer: bool) -> SimNode {
        let other = match node {
            Node::A => Node::B,
            Node::B => Node::A,
        };
        let theirs = self.parts(other);
        let peer = SimPeer {
            other,
            state: theirs.state.clone(),
            engine: theirs.engine.clone(),
            link: theirs.link.clone(),
        };
        let witness = self.witness.clone();
        let both = self.both.clone();
        let ours = self.parts(node);
        let publish = ours.publish.take().expect("each node starts once");
        *ours.link.lock().unwrap() = Link::Up;
        let (checking, checking_rx) = watch::channel(false);
        let stopping = CancellationToken::new();
        let client = Witness::spawn_parts(
            Url::parse("https://witness.invalid/").unwrap(),
            SimClient {
                witness,
                node,
                engine: ours.engine.clone(),
            },
            with_peer.then_some((node, peer)),
            Arc::new(NoFigures),
            Timing::DEFAULT,
            publish,
            checking_rx,
            stopping.clone(),
        );
        let engines = SimEngines {
            log: ours.engine.clone(),
            both,
        };
        let supervisor = tokio::spawn(supervise(
            client.state(),
            engines,
            stopping.clone(),
            checking,
            Default::default(),
        ));
        SimNode {
            state: client.state(),
            witness: client,
            supervisor,
            engine: ours.engine.clone(),
            link: ours.link.clone(),
            stopping,
        }
    }

    /// The most engines checking at once, on both nodes. A release while
    /// the releasing node's engine still checked counts as two: the other
    /// node could have started at once.
    fn checking_at_most(&self) -> usize {
        let early = self
            .witness
            .events(Node::B, "released while checking")
            .len()
            + self
                .witness
                .events(Node::A, "released while checking")
                .len();
        self.both.lock().unwrap().max + usize::from(early > 0)
    }
}

impl SimNode {
    fn role(&self) -> Role {
        self.state.borrow().role(Instant::now())
    }

    fn sending(&self) -> bool {
        self.role().may_send()
    }

    fn scheduling(&self) -> bool {
        self.engine.lock().unwrap().scheduling
    }

    fn peer(&self) -> PeerState {
        self.state.borrow().peer.expect("a peer")
    }

    fn set_link(&self, link: Link) {
        *self.link.lock().unwrap() = link;
    }

    /// Stops at once, releasing nothing, its engine with it.
    fn crash(&self) {
        self.set_link(Link::Down);
        self.witness.abort();
        self.supervisor.abort();
    }
}

/// Runs the clock on, 100 ms at a time, until `done`, failing after
/// `limit`. Returns how long it took.
async fn until(limit: Duration, what: &str, mut done: impl FnMut() -> bool) -> Duration {
    let start = Instant::now();
    loop {
        if done() {
            return start.elapsed();
        }
        assert!(start.elapsed() < limit, "{what}: not within {limit:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Runs the clock on for `span`, 100 ms at a time, checking `holds` all
/// the while.
async fn during(span: Duration, what: &str, mut holds: impl FnMut() -> bool) {
    let start = Instant::now();
    while start.elapsed() < span {
        assert!(holds(), "{what}, after {:?}", start.elapsed());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Without the peer keys, rule 5 is as before: a node that never reached
/// the witness takes over 2 minutes after its first request started.
#[tokio::test(start_paused = true)]
async fn without_a_peer_rule_5_is_unchanged() {
    let mut cluster = Cluster::new();
    cluster.witness.cut_off(Node::B, true);
    let b = cluster.start(Node::B, false);
    assert!(b.state.borrow().peer.is_none());
    let took = until(5 * MIN, "rule 5", || b.sending()).await;
    assert!(took >= 2 * MIN && took < 2 * MIN + SEC, "{took:?}");
    assert_eq!(b.role(), Role::ActiveWithoutLease);
    until(5 * SEC, "the engine", || b.scheduling()).await;
}

/// The other node sends with the lease: this one, cut off from the
/// witness, stays passive however long that lasts.
#[tokio::test(start_paused = true)]
async fn a_node_whose_peer_sends_stays_passive_past_the_takeover_time() {
    let mut cluster = Cluster::new();
    let a = cluster.start(Node::A, true);
    until(MIN, "node A active", || a.role() == Role::Active).await;
    cluster.witness.cut_off(Node::B, true);
    let b = cluster.start(Node::B, true);
    during(10 * MIN, "only node A sends", || {
        a.role() == Role::Active && !b.sending()
    })
    .await;
    assert_eq!(b.role(), Role::Passive);
    assert_eq!(b.peer().reachable, Some(true));
    assert_eq!(b.peer().last_seen_sending, Some(true));
    assert_eq!(cluster.checking_at_most(), 1);
}

/// The other node does not answer: this one takes over at 2 minutes, as
/// without a peer, whether its listener refuses or hangs.
#[tokio::test(start_paused = true)]
async fn a_node_whose_peer_does_not_answer_takes_over_at_two_minutes() {
    for link in [Link::Down, Link::Hang] {
        let mut cluster = Cluster::new();
        cluster.witness.cut_off(Node::B, true);
        // Node A never starts; its listener refuses or hangs.
        *cluster.a.link.lock().unwrap() = link;
        let b = cluster.start(Node::B, true);
        let took = until(5 * MIN, "rule 5", || b.sending()).await;
        assert!(
            took >= 2 * MIN && took < 2 * MIN + SEC,
            "{link:?}: {took:?}"
        );
        assert_eq!(b.peer().reachable, Some(false), "{link:?}");
        during(5 * MIN, "node B goes on", || b.sending()).await;
    }
}

/// The witness is down for both, as when Cloudflare is, and the lease was
/// free: node A takes over at 2 minutes, node B does not.
#[tokio::test(start_paused = true)]
async fn with_both_cut_off_and_neither_sending_node_a_takes_over() {
    let mut cluster = Cluster::new();
    cluster.witness.cut_off(Node::A, true);
    cluster.witness.cut_off(Node::B, true);
    let a = cluster.start(Node::A, true);
    let b = cluster.start(Node::B, true);
    let took = until(5 * MIN, "node A takes over", || a.sending()).await;
    assert!(took >= 2 * MIN && took < 2 * MIN + SEC, "{took:?}");
    assert!(!b.sending());
    during(10 * MIN, "only node A sends", || {
        a.sending() && !b.sending()
    })
    .await;
    assert_eq!(cluster.checking_at_most(), 1);

    // The witness comes back: node A takes the lease, node B stays put.
    cluster.witness.cut_off(Node::A, false);
    cluster.witness.cut_off(Node::B, false);
    until(MIN, "node A holds the lease", || a.role() == Role::Active).await;
    during(5 * MIN, "only node A sends", || a.sending() && !b.sending()).await;
    assert_eq!(cluster.checking_at_most(), 1);
}

/// A `401` from the other node counts as no answer, as tokens that differ
/// leave the nodes unable to ask each other.
#[tokio::test(start_paused = true)]
async fn a_peer_answering_401_counts_as_no_answer() {
    let mut cluster = Cluster::new();
    let a = cluster.start(Node::A, true);
    until(MIN, "node A active", || a.role() == Role::Active).await;
    a.set_link(Link::Unauthorized);
    cluster.witness.cut_off(Node::B, true);
    let b = cluster.start(Node::B, true);
    let took = until(5 * MIN, "rule 5", || b.sending()).await;
    assert!(took >= 2 * MIN && took < 2 * MIN + SEC, "{took:?}");
    assert_eq!(b.peer().reachable, Some(false));
}

/// Once both can be reached again, of two nodes sending without a grant,
/// node B stops, and node A goes on.
#[tokio::test(start_paused = true)]
async fn of_two_nodes_sending_without_a_grant_node_b_stops() {
    let mut cluster = Cluster::new();
    cluster.witness.cut_off(Node::A, true);
    cluster.witness.cut_off(Node::B, true);
    let a = cluster.start(Node::A, true);
    let b = cluster.start(Node::B, true);
    // Neither can reach the other either.
    a.set_link(Link::Down);
    b.set_link(Link::Down);
    until(5 * MIN, "both take over", || a.sending() && b.sending()).await;
    a.set_link(Link::Up);
    b.set_link(Link::Up);
    until(10 * SEC, "node B stops", || !b.sending()).await;
    during(5 * MIN, "only node A sends", || a.sending() && !b.sending()).await;
}

/// Node B holds the lease when node A comes up. Once node A has answered
/// as ready three times in a row, node B hands its engine over, releases
/// the lease once it has stopped checking, and backs off, calling the
/// witness without acquiring; node A acquires at its next poll. Only one
/// engine checks at a time throughout, and it stays that way.
#[tokio::test(start_paused = true)]
async fn node_b_hands_the_lease_back_once_node_a_is_ready() {
    let mut cluster = Cluster::new();
    let b = cluster.start(Node::B, true);
    until(MIN, "node B active", || b.role() == Role::Active).await;
    until(5 * SEC, "node B's engine", || b.scheduling()).await;
    let a = cluster.start(Node::A, true);
    until(MIN, "node A passive", || a.role() == Role::Passive).await;
    let a_ready = Instant::now();

    until(2 * MIN, "node A holds the lease", || {
        cluster.witness.holder() == Some(Node::A)
    })
    .await;
    let released = cluster.witness.events(Node::B, "released");
    assert_eq!(released.len(), 1);
    let released = released[0];
    // Three answers in a row, 5 s apart, then the drain.
    let waited = released - a_ready;
    assert!(waited >= 10 * SEC, "{waited:?}");
    assert!(waited < 15 * SEC + DRAIN + SEC, "{waited:?}");
    let acquired = cluster.witness.events(Node::A, "acquired");
    assert_eq!(acquired.len(), 1);
    // At node A's next poll, a third of the lease later at most.
    assert!(acquired[0] - released <= TTL / 3 + SEC);
    // In between, node B called without acquiring.
    assert!(
        cluster
            .witness
            .events(Node::B, "acquired")
            .iter()
            .all(|&at| at < released)
    );
    until(5 * SEC, "node A's engine", || a.scheduling()).await;
    assert_eq!(b.engine.lock().unwrap().checking, 0);
    assert_eq!(b.role(), Role::Passive);

    during(15 * MIN, "node A keeps the lease", || {
        a.role() == Role::Active && !b.sending()
    })
    .await;
    assert_eq!(cluster.witness.events(Node::B, "released").len(), 1);
    assert_eq!(cluster.witness.events(Node::A, "acquired").len(), 1);
    // Node B kept calling, so the watchdog never saw it quiet.
    let mut calls: Vec<_> = ["status", "refused", "released", "renewed", "acquired"]
        .iter()
        .flat_map(|what| cluster.witness.events(Node::B, what))
        .collect();
    calls.sort();
    assert!(calls.windows(2).all(|w| w[1] - w[0] < MIN), "{calls:?}");
    assert_eq!(cluster.checking_at_most(), 1);
}

/// Node A's readiness comes and goes faster than three answers: node B
/// never hands back. A hand-back that node A stops being ready for is
/// called off, the lease kept, and no other starts for the hold-down.
#[tokio::test(start_paused = true)]
async fn no_flapping_when_node_a_readiness_comes_and_goes() {
    let mut cluster = Cluster::new();
    let b = cluster.start(Node::B, true);
    until(MIN, "node B active", || b.role() == Role::Active).await;
    let a = cluster.start(Node::A, true);
    until(MIN, "node A passive", || a.role() == Role::Passive).await;

    // Up for 7 s, down for 7 s: never three answers in a row.
    let start = Instant::now();
    while start.elapsed() < 5 * MIN {
        let link = if (start.elapsed().as_secs() / 7).is_multiple_of(2) {
            Link::Down
        } else {
            Link::Up
        };
        a.set_link(link);
        assert!(!b.peer().handing_back);
        assert_eq!(b.role(), Role::Active);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(cluster.witness.events(Node::B, "released").is_empty());

    // Ready for good: the hand-back starts; node A goes before it is done.
    a.set_link(Link::Up);
    until(MIN, "the hand-back", || b.peer().handing_back).await;
    let called_off = Instant::now();
    a.set_link(Link::Down);
    until(10 * SEC, "called off", || !b.peer().handing_back).await;
    until(DRAIN + 2 * SEC, "node B checks again", || {
        b.role() == Role::Active && b.scheduling()
    })
    .await;
    assert!(cluster.witness.events(Node::B, "released").is_empty());

    // Node A is back for good; no other hand-back for the hold-down.
    a.set_link(Link::Up);
    until(10 * MIN, "the next hand-back", || {
        !cluster.witness.events(Node::B, "released").is_empty()
    })
    .await;
    let gap = cluster.witness.events(Node::B, "released")[0] - called_off;
    assert!(gap >= 5 * MIN, "{gap:?}");
    assert!(gap < 5 * MIN + 30 * SEC, "{gap:?}");
    until(MIN, "node A holds the lease", || a.role() == Role::Active).await;
    assert_eq!(cluster.checking_at_most(), 1);
}

/// Node A fails right after node B released the lease, before taking it:
/// node B finds out at its next question and acquires at once, well within
/// the 16 s the module docs give.
#[tokio::test(start_paused = true)]
async fn node_a_failing_right_after_the_release_leaves_the_alerts_with_b() {
    for failure in [Link::Down, Link::Hang] {
        let mut cluster = Cluster::new();
        let b = cluster.start(Node::B, true);
        until(MIN, "node B active", || b.role() == Role::Active).await;
        let a = cluster.start(Node::A, true);
        until(2 * MIN, "the release", || {
            !cluster.witness.events(Node::B, "released").is_empty()
        })
        .await;
        assert_eq!(cluster.witness.holder(), None);
        a.crash();
        a.set_link(failure);
        let released = cluster.witness.events(Node::B, "released")[0];
        until(15 * SEC, "node B takes the alerts again", || {
            b.role() == Role::Active
        })
        .await;
        let took = Instant::now() - released;
        assert!(took < 15 * SEC, "{failure:?}: {took:?}");
        assert!(cluster.witness.events(Node::A, "acquired").is_empty());
        during(5 * MIN, "node B keeps them", || b.role() == Role::Active).await;
        assert_eq!(cluster.checking_at_most(), 1);
    }
}

/// Node A takes the lease and then fails: node B, done backing off, takes
/// it once it lapses, as for any holder that stops, within 2 minutes of
/// the release.
#[tokio::test(start_paused = true)]
async fn node_a_failing_after_taking_the_lease_is_replaced_as_any_holder() {
    let mut cluster = Cluster::new();
    let b = cluster.start(Node::B, true);
    until(MIN, "node B active", || b.role() == Role::Active).await;
    let a = cluster.start(Node::A, true);
    until(2 * MIN, "node A holds the lease", || {
        cluster.witness.holder() == Some(Node::A)
    })
    .await;
    a.crash();
    let released = cluster.witness.events(Node::B, "released")[0];
    let granted = cluster.witness.events(Node::A, "acquired")[0];
    until(3 * MIN, "node B takes the alerts again", || {
        b.role() == Role::Active
    })
    .await;
    let now = Instant::now();
    // The lease lapses `ttl` after node A's grant; node B polls every
    // third of it.
    assert!(now - granted < TTL + TTL / 3 + SEC, "{:?}", now - granted);
    assert!(now - released < 2 * MIN, "{:?}", now - released);
}

/// A node A that answers as ready but never takes the lease, as after a
/// lost grant, holds node B back for twice the lease's length at most.
#[tokio::test(start_paused = true)]
async fn the_back_off_ends_after_twice_the_lease() {
    let mut cluster = Cluster::new();
    // A node A that is never there, but always says it is ready.
    *cluster.a.link.lock().unwrap() = Link::AlwaysReady;
    let b = cluster.start(Node::B, true);
    until(MIN, "node B active", || b.role() == Role::Active).await;
    until(2 * MIN, "the release", || {
        !cluster.witness.events(Node::B, "released").is_empty()
    })
    .await;
    let released = cluster.witness.events(Node::B, "released")[0];
    until(3 * MIN, "node B takes the lease again", || {
        b.role() == Role::Active
    })
    .await;
    let reacquired = *cluster.witness.events(Node::B, "acquired").last().unwrap();
    let gap = reacquired - released;
    assert!(gap >= 2 * TTL && gap < 2 * TTL + SEC, "{gap:?}");
    // Calls went on meanwhile, without acquiring.
    let status = cluster.witness.events(Node::B, "status");
    assert!(status.len() >= 5, "{status:?}");
    // And the next hand-back waits for the hold-down.
    until(10 * MIN, "the next hand-back", || {
        cluster.witness.events(Node::B, "released").len() == 2
    })
    .await;
    let next = cluster.witness.events(Node::B, "released")[1];
    assert!(next - released >= 5 * MIN, "{:?}", next - released);
    assert_eq!(cluster.checking_at_most(), 1);
}

/// Node A never hands back, however ready node B is.
#[tokio::test(start_paused = true)]
async fn node_a_never_hands_back() {
    let mut cluster = Cluster::new();
    let a = cluster.start(Node::A, true);
    until(MIN, "node A active", || a.role() == Role::Active).await;
    let b = cluster.start(Node::B, true);
    until(MIN, "node B passive", || b.role() == Role::Passive).await;
    during(15 * MIN, "node A keeps the lease", || {
        a.role() == Role::Active && !b.sending() && !a.peer().handing_back
    })
    .await;
    assert!(cluster.witness.events(Node::A, "released").is_empty());
    assert_eq!(cluster.witness.events(Node::A, "acquired").len(), 1);
    assert_eq!(a.engine.lock().unwrap().starts, 1);
}

/// Node B's release reaches the witness, but its reply is lost. Node B
/// takes the lease as released all the same, and backs off; node A
/// acquires it. Node B's engine never starts again, and only one engine
/// checks at a time.
#[tokio::test(start_paused = true)]
async fn a_release_whose_reply_is_lost_still_hands_the_lease_back() {
    let mut cluster = Cluster::new();
    cluster.witness.0.lock().unwrap().lose_release_replies = usize::MAX;
    let b = cluster.start(Node::B, true);
    until(MIN, "node B active", || b.role() == Role::Active).await;
    until(5 * SEC, "node B's engine", || b.scheduling()).await;
    let a = cluster.start(Node::A, true);
    until(2 * MIN, "the release", || {
        !cluster.witness.events(Node::B, "released").is_empty()
    })
    .await;
    until(TTL / 3 + SEC, "node A holds the lease", || {
        cluster.witness.holder() == Some(Node::A)
    })
    .await;
    until(5 * SEC, "node A's engine", || a.scheduling()).await;
    during(5 * MIN, "only node A sends", || {
        a.role() == Role::Active && !b.sending()
    })
    .await;
    assert_eq!(b.state.borrow().held_epoch(), None);
    assert_eq!(b.engine.lock().unwrap().starts, 1);
    assert_eq!(cluster.witness.events(Node::B, "acquired").len(), 1);
    // Answered by a 409 on the second try at most: nothing more.
    assert!(cluster.witness.events(Node::B, "released").len() == 1);
    assert_eq!(cluster.checking_at_most(), 1);
}

/// A node that is always ready, and answers after the given time, for
/// the streak tests.
struct AlwaysReady(Duration);

impl PeerApi for AlwaysReady {
    async fn status(&self) -> Result<Reply, PeerError> {
        tokio::time::sleep(self.0).await;
        Ok(Reply {
            node: Node::A,
            sending: false,
            holds_lease: false,
            epoch: None,
            ready: true,
            witness_reachable: true,
        })
    }
}

/// Node B asks every 2 s while backing off, or during an outage, but ready
/// answers count toward a hand-back no more often than every 5 s, and not
/// at all while the witness cannot be reached.
#[tokio::test(start_paused = true)]
async fn the_ready_streak_counts_answers_five_seconds_apart() {
    let timing = Timing::DEFAULT;
    let start = Instant::now();
    let mut peer = PeerState::new(Node::B);
    peer.back_off_until = Some(start + 10 * MIN);
    let (state, witness) = watch::channel(WitnessState {
        lease: Lease::NotHeld,
        reachable: Some(true),
        takeover_at: None,
        rejected: false,
        peer: Some(peer),
    });
    let (out, mut answers) = watch::channel(Polled {
        seen: Seen::Unknown,
        asked_at: start,
        streak: 0,
    });
    let stop = CancellationToken::new();
    let poller = tokio::spawn(poll(
        AlwaysReady(Duration::ZERO),
        Node::B,
        witness,
        out,
        stop.clone(),
        timing,
    ));
    let mut next = async || {
        answers.changed().await.unwrap();
        let polled = *answers.borrow_and_update();
        (Instant::now() - start, polled.streak)
    };
    let mut seen = Vec::new();
    for _ in 0..7 {
        seen.push(next().await);
    }
    // Asked every 2 s; counted at 0, 6 and 12 s.
    assert_eq!(
        seen,
        [0, 2, 4, 6, 8, 10, 12]
            .into_iter()
            .map(Duration::from_secs)
            .zip([1, 1, 1, 2, 2, 2, 3])
            .collect::<Vec<_>>()
    );

    // The witness stops answering: the streak starts over, and stays at
    // nothing while it is unreachable.
    state.send_modify(|state| {
        state.reachable = Some(false);
        state.takeover_at = Some(Instant::now() + MIN);
    });
    for _ in 0..4 {
        assert_eq!(next().await.1, 0);
    }
    state.send_modify(|state| {
        state.reachable = Some(true);
        state.takeover_at = None;
    });
    let (_, streak) = next().await;
    assert_eq!(streak, 1);
    stop.cancel();
    poller.await.unwrap();
}

/// The witness's storage is wiped while one node holds the lease and is
/// cut off from it. With epochs by the witness's clock, as the witness
/// change in uptimefish-cloud makes them, the other node's fresh lease has
/// the higher epoch. The cut-off node, which still reports its own lease as
/// live, stops at the first answer naming the newer one, well before its
/// own deadline; the other keeps its lease, whichever node is which.
#[tokio::test(start_paused = true)]
async fn after_a_witness_reset_the_node_with_the_older_lease_stops() {
    for (old, new) in [(Node::B, Node::A), (Node::A, Node::B)] {
        let mut cluster = Cluster::new();
        cluster.witness.0.lock().unwrap().clock = Some(Instant::now());
        let holder = cluster.start(old, true);
        until(MIN, "the old holder active", || {
            holder.role() == Role::Active
        })
        .await;
        until(5 * SEC, "its engine", || holder.scheduling()).await;
        let renewals = cluster.witness.events(old, "renewed").len();
        until(MIN, "a renewal", || {
            cluster.witness.events(old, "renewed").len() > renewals
        })
        .await;
        let Lease::Held {
            epoch: old_epoch,
            until: deadline,
        } = holder.state.borrow().lease
        else {
            panic!("{old:?} holds the lease");
        };
        assert!(old_epoch > 1_800_000_000_000_000, "{old_epoch}");
        cluster.witness.cut_off(old, true);
        cluster.witness.reset();
        tokio::time::sleep(SEC).await;
        let other = cluster.start(new, true);
        until(5 * SEC, "the new holder active", || {
            other.role() == Role::Active
        })
        .await;
        let new_epoch = other.state.borrow().held_epoch().unwrap();
        assert!(new_epoch > old_epoch, "{new_epoch} {old_epoch}");
        // Node B asks node A every 5 s while it holds the lease; node A
        // asks node B once its renewal has failed, 30 s after the last at
        // most. Either is well before the deadline.
        until(40 * SEC, "the old holder stops", || {
            holder.state.borrow().held_epoch().is_none()
        })
        .await;
        assert!(
            Instant::now() + 15 * SEC < deadline,
            "{old:?}: {:?} before its deadline",
            deadline - Instant::now()
        );
        assert!(!holder.sending(), "{old:?}");
        during(3 * MIN, "only the new holder sends", || {
            other.role() == Role::Active
                && other.state.borrow().held_epoch() == Some(new_epoch)
                && !holder.sending()
        })
        .await;
        assert_eq!(holder.engine.lock().unwrap().starts, 1, "{old:?}");
        assert_eq!(other.engine.lock().unwrap().starts, 1, "{old:?}");
    }
}

/// Issue #102, scenario 1, with epochs that count up from 1 again after
/// the reset. Node B holds epoch 1 and is cut off from the witness, whose
/// storage is then wiped. Node A acquires epoch 1: the same epoch, so node
/// B keeps its lease. Node A then releases it and acquires epoch 2, as
/// across a restart: node B stops at its next question, rather than
/// sending on until its own deadline.
#[tokio::test(start_paused = true)]
async fn a_cut_off_holder_stops_when_the_other_node_holds_a_newer_epoch() {
    let mut cluster = Cluster::new();
    let b = cluster.start(Node::B, true);
    until(MIN, "node B active", || b.role() == Role::Active).await;
    until(5 * SEC, "node B's engine", || b.scheduling()).await;
    let renewals = cluster.witness.events(Node::B, "renewed").len();
    until(MIN, "a renewal", || {
        cluster.witness.events(Node::B, "renewed").len() > renewals
    })
    .await;
    let Lease::Held {
        epoch: 1,
        until: deadline,
    } = b.state.borrow().lease
    else {
        panic!("node B holds epoch 1");
    };
    cluster.witness.cut_off(Node::B, true);
    cluster.witness.reset();
    let a = cluster.start(Node::A, true);
    until(5 * SEC, "node A active", || a.role() == Role::Active).await;
    assert_eq!(a.state.borrow().held_epoch(), Some(1));
    during(10 * SEC, "node B keeps a lease with the same epoch", || {
        b.state.borrow().held_epoch() == Some(1) && b.sending()
    })
    .await;
    cluster.witness.free();
    until(TTL / 3 + SEC, "node A holds epoch 2", || {
        a.state.borrow().held_epoch() == Some(2) && cluster.witness.holder() == Some(Node::A)
    })
    .await;
    assert_eq!(cluster.witness.epoch(), 2);
    let took = until(HAND_BACK_POLL_EVERY + SEC, "node B stops", || {
        b.state.borrow().held_epoch().is_none()
    })
    .await;
    assert!(!b.sending(), "{took:?}");
    assert!(
        Instant::now() + 20 * SEC < deadline,
        "{:?} before its deadline",
        deadline - Instant::now()
    );
    during(3 * MIN, "only node A sends", || {
        a.role() == Role::Active && !b.sending()
    })
    .await;
    assert_eq!(b.engine.lock().unwrap().starts, 1);
}

/// A holder drops its lease on an answer naming a newer live lease, and
/// calls off a hand-back, but only on an answer to a question asked at or
/// after its last grant, and never for a lower, the same or no epoch, nor
/// for a newer one whose grant has lapsed.
#[tokio::test(start_paused = true)]
async fn only_a_fresh_answer_naming_a_newer_lease_takes_the_lease() {
    let timing = Timing::DEFAULT;
    let granted_at = Instant::now();
    let later = granted_at + SEC;
    let earlier = granted_at - SEC;
    let holding = |epoch, holds_lease| {
        Seen::Answered(Answer {
            sending: true,
            holds_lease,
            epoch,
            ready: true,
            witness_reachable: true,
        })
    };
    for node in [Node::A, Node::B] {
        let holder = WitnessState {
            lease: Lease::Held {
                epoch: 5,
                until: granted_at + MIN,
            },
            reachable: Some(true),
            takeover_at: None,
            rejected: false,
            peer: Some(PeerState {
                granted_at: Some(granted_at),
                ..PeerState::new(node)
            }),
        };
        let after = |state: WitnessState, asked_at, seen| {
            let mut state = state;
            fold(
                &mut state,
                Polled {
                    seen,
                    asked_at,
                    streak: 0,
                },
                later,
                &timing,
            );
            state
        };
        let lost = after(holder, later, holding(Some(6), true));
        assert_eq!(lost.lease, Lease::NotHeld, "{node:?}");
        assert_eq!(lost.role(later), Role::Passive, "{node:?}");
        // Asked at the very moment of the grant.
        let lost = after(holder, granted_at, holding(Some(6), true));
        assert_eq!(lost.lease, Lease::NotHeld, "{node:?}");
        for (asked_at, seen) in [
            // Asked before the grant: the answer may predate it.
            (earlier, holding(Some(6), true)),
            // Lower, the same, or no epoch.
            (later, holding(Some(4), true)),
            (later, holding(Some(5), true)),
            (later, holding(None, true)),
            // A newer epoch whose grant has lapsed.
            (later, holding(Some(6), false)),
            (later, Seen::NoAnswer),
        ] {
            let kept = after(holder, asked_at, seen);
            assert_eq!(kept.lease, holder.lease, "{node:?} {asked_at:?} {seen:?}");
            assert_eq!(kept.role(later), Role::Active, "{node:?} {seen:?}");
        }
        // No grant recorded: nothing to measure freshness by.
        let mut never = holder;
        never.peer.as_mut().unwrap().granted_at = None;
        let kept = after(never, later, holding(Some(6), true));
        assert_eq!(kept.lease, holder.lease, "{node:?}");
        // A hand-back under way is called off, with its hold-down.
        let mut handing_back = holder;
        handing_back.peer.as_mut().unwrap().handing_back = true;
        let lost = after(handing_back, later, holding(Some(6), true));
        assert_eq!(lost.lease, Lease::NotHeld, "{node:?}");
        let peer = lost.peer.unwrap();
        assert!(!peer.handing_back, "{node:?}");
        assert_eq!(
            peer.hold_down_until,
            Some(later + timing.hand_back_hold_down)
        );
    }
}

/// A witness call fails while a question to node A is out, and the next
/// one is answered before the answer arrives, so the witness reads as
/// reachable both when asking and when answered: the streak starts over
/// all the same. A failure between questions does not end it.
#[tokio::test(start_paused = true)]
async fn the_ready_streak_starts_over_when_the_witness_fails_meanwhile() {
    let timing = Timing::DEFAULT;
    let start = Instant::now();
    let (state, witness) = watch::channel(WitnessState {
        lease: Lease::Held {
            epoch: 1,
            until: start + 10 * MIN,
        },
        reachable: Some(true),
        takeover_at: None,
        rejected: false,
        peer: Some(PeerState::new(Node::B)),
    });
    let (out, mut answers) = watch::channel(Polled {
        seen: Seen::Unknown,
        asked_at: start,
        streak: 0,
    });
    let stop = CancellationToken::new();
    // Asked every 5 s while node B holds the lease; answered 2 s later.
    let poller = tokio::spawn(poll(
        AlwaysReady(2 * SEC),
        Node::B,
        witness,
        out,
        stop.clone(),
        timing,
    ));
    let mut next = async || {
        answers.changed().await.unwrap();
        let polled = *answers.borrow_and_update();
        (Instant::now() - start, polled.streak)
    };
    assert_eq!(next().await, (2 * SEC, 1));
    // Asked at 5 s; a renewal fails at 6 s, and the witness answers the
    // next one before the answer arrives at 7 s.
    tokio::time::sleep_until(start + 6 * SEC).await;
    let fail = |state: &mut WitnessState| {
        let peer = state.peer.as_mut().unwrap();
        peer.witness_failures += 1;
    };
    state.send_modify(fail);
    assert_eq!(state.borrow().reachable, Some(true));
    assert_eq!(next().await, (7 * SEC, 0));
    assert_eq!(next().await, (12 * SEC, 1));
    // A failure between questions, at 13 s, before the one at 15 s.
    tokio::time::sleep_until(start + 13 * SEC).await;
    state.send_modify(fail);
    assert_eq!(next().await, (17 * SEC, 2));
    stop.cancel();
    poller.await.unwrap();
}

/// Node B's first release is lost on the way. It sends it again shortly,
/// staying passive and neither renewing nor acquiring meanwhile; node A
/// acquires within the usual bound from the second.
#[tokio::test(start_paused = true)]
async fn a_release_lost_on_the_way_is_sent_again() {
    let mut cluster = Cluster::new();
    cluster.witness.0.lock().unwrap().drop_releases = 1;
    let b = cluster.start(Node::B, true);
    until(MIN, "node B active", || b.role() == Role::Active).await;
    until(5 * SEC, "node B's engine", || b.scheduling()).await;
    let a = cluster.start(Node::A, true);
    until(2 * MIN, "the first release", || {
        !cluster
            .witness
            .events(Node::B, "release dropped")
            .is_empty()
    })
    .await;
    let first = cluster.witness.events(Node::B, "release dropped")[0];
    until(MIN, "node A holds the lease", || {
        cluster.witness.holder() == Some(Node::A)
    })
    .await;
    let released = cluster.witness.events(Node::B, "released");
    assert_eq!(released.len(), 1);
    let retry = released[0] - first;
    assert!(retry >= RELEASE_TIMEOUT + RELEASE_RETRY_AFTER, "{retry:?}");
    assert!(
        retry <= RELEASE_TIMEOUT + RELEASE_RETRY_AFTER + SEC,
        "{retry:?}"
    );
    let acquired = cluster.witness.events(Node::A, "acquired")[0];
    assert!(acquired - released[0] <= TTL / 3 + SEC);
    for what in ["renewed", "acquired"] {
        assert!(
            cluster
                .witness
                .events(Node::B, what)
                .iter()
                .all(|&at| at < first),
            "{what}"
        );
    }
    until(5 * SEC, "node A's engine", || a.scheduling()).await;
    during(3 * MIN, "only node A sends", || {
        a.role() == Role::Active && !b.sending()
    })
    .await;
    assert_eq!(b.engine.lock().unwrap().starts, 1);
    assert_eq!(cluster.checking_at_most(), 1);
}

/// None of node B's releases reaches the witness. It sends three, then
/// gives the lease up all the same, and does not send again: the witness
/// names node B until the lease lapses, a lease's length after node B's
/// last renewal, and node A acquires it at its next poll.
#[tokio::test(start_paused = true)]
async fn when_no_release_gets_through_the_lease_lapses_first() {
    let mut cluster = Cluster::new();
    cluster.witness.0.lock().unwrap().drop_releases = usize::MAX;
    let b = cluster.start(Node::B, true);
    until(MIN, "node B active", || b.role() == Role::Active).await;
    until(5 * SEC, "node B's engine", || b.scheduling()).await;
    let a = cluster.start(Node::A, true);
    until(2 * MIN, "the first release", || {
        !cluster
            .witness
            .events(Node::B, "release dropped")
            .is_empty()
    })
    .await;
    let first = cluster.witness.events(Node::B, "release dropped")[0];
    // Not sending from the hand-over on, through the retries and the
    // lease's lapse, until node A holds it.
    let mut lapsed = false;
    while !lapsed {
        assert!(
            !b.sending(),
            "node B sends, {:?} after",
            Instant::now() - first
        );
        assert!(Instant::now() - first < 2 * MIN, "node A never acquired");
        lapsed = cluster.witness.holder() == Some(Node::A);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let tries = cluster.witness.events(Node::B, "release dropped");
    assert_eq!(tries.len(), 3, "{tries:?}");
    let spent = tries[2] - tries[0];
    assert!(
        spent <= 2 * (RELEASE_TIMEOUT + RELEASE_RETRY_AFTER),
        "{spent:?}"
    );
    let last_renewal = *cluster.witness.events(Node::B, "renewed").last().unwrap();
    assert!(last_renewal < first);
    let acquired = cluster.witness.events(Node::A, "acquired")[0];
    let waited = acquired - last_renewal;
    assert!(waited >= TTL && waited <= TTL + TTL / 3 + SEC, "{waited:?}");
    until(5 * SEC, "node A's engine", || a.scheduling()).await;
    during(3 * MIN, "only node A sends", || {
        a.role() == Role::Active && !b.sending()
    })
    .await;
    assert!(cluster.witness.events(Node::B, "released").is_empty());
    assert_eq!(cluster.witness.events(Node::B, "acquired").len(), 1);
    assert!(
        cluster
            .witness
            .events(Node::B, "renewed")
            .iter()
            .all(|&at| at < first)
    );
    assert_eq!(b.engine.lock().unwrap().starts, 1);
    assert_eq!(
        tries.len(),
        cluster.witness.events(Node::B, "release dropped").len()
    );
    assert_eq!(cluster.checking_at_most(), 1);
}

/// Node B shuts down while it hands the lease back and no release gets an
/// answer. Shutdown drops a release still out and sends no retry, and in
/// the wait between two does not sit it out. If it was the first that was
/// out, node B kept the lease, and releases it once as it stops, as at any
/// shutdown; otherwise it took the lease as given up, and sends nothing.
#[tokio::test(start_paused = true)]
async fn no_release_retry_is_sent_after_shutdown() {
    let after_first = RELEASE_TIMEOUT + RELEASE_RETRY_AFTER;
    // When shutdown comes, after the first release, and how many releases
    // node B sends in all.
    for (at, sent) in [
        // The first still out: dropped, then the one at shutdown.
        (SEC, 2),
        // In the wait after the first.
        (RELEASE_TIMEOUT + SEC, 1),
        // The second still out: dropped.
        (after_first + SEC, 2),
    ] {
        let mut cluster = Cluster::new();
        cluster.witness.0.lock().unwrap().drop_releases = usize::MAX;
        *cluster.a.link.lock().unwrap() = Link::AlwaysReady;
        let b = cluster.start(Node::B, true);
        until(MIN, "node B active", || b.role() == Role::Active).await;
        until(2 * MIN, "the first release", || {
            !cluster.witness.events(Node::B, "release sent").is_empty()
        })
        .await;
        let first = cluster.witness.events(Node::B, "release sent")[0];
        tokio::time::sleep_until(first + at).await;
        let before = cluster.witness.events(Node::B, "release sent").len();
        let state = b.state.clone();
        let started = Instant::now();
        b.witness.shut_down().await;
        let took = Instant::now() - started;
        let releases = cluster.witness.events(Node::B, "release sent");
        if sent > before {
            // The release at shutdown, given up after its own timeout.
            assert_eq!(releases[before], started, "{at:?}");
            assert!(took <= RELEASE_TIMEOUT, "{at:?}: {took:?}");
        } else {
            assert!(took < Duration::from_millis(100), "{at:?}: {took:?}");
        }
        tokio::time::sleep(5 * MIN).await;
        assert_eq!(
            cluster.witness.events(Node::B, "release sent").len(),
            sent,
            "{at:?}"
        );
        assert_eq!(state.borrow().held_epoch(), None, "{at:?}");
    }
}

/// None of node B's releases reaches the witness, and node A fails right
/// after the first. Node B, done retrying, finds node A gone and acquires,
/// but the witness still names node B until its lease lapses, a lease's
/// length after node B's last renewal; node B acquires it at its next poll
/// after that, about 80 s after the first release. No node checks
/// meanwhile, and the two never check at once.
#[tokio::test(start_paused = true)]
async fn node_a_failing_when_no_release_got_through_leaves_the_alerts_with_b_after_the_lapse() {
    let mut cluster = Cluster::new();
    cluster.witness.0.lock().unwrap().drop_releases = usize::MAX;
    let b = cluster.start(Node::B, true);
    until(MIN, "node B active", || b.role() == Role::Active).await;
    let a = cluster.start(Node::A, true);
    until(2 * MIN, "the first release", || {
        !cluster
            .witness
            .events(Node::B, "release dropped")
            .is_empty()
    })
    .await;
    a.crash();
    let first = cluster.witness.events(Node::B, "release dropped")[0];
    let took = until(
        TTL + TTL / 3 + 2 * SEC,
        "node B takes the alerts again",
        || {
            assert!(!b.sending() || !a.sending());
            b.role() == Role::Active
        },
    )
    .await;
    let last_renewal = *cluster.witness.events(Node::B, "renewed").last().unwrap();
    assert!(last_renewal < first);
    // The lease lapses a lease's length after node B's last renewal, at
    // most a third of it before the first release; node B then acquires
    // within a renewal period.
    let acquired = *cluster.witness.events(Node::B, "acquired").last().unwrap();
    assert!(acquired >= last_renewal + TTL, "{took:?}");
    assert!(
        acquired - first <= TTL + TTL / 3 + SEC,
        "{:?}",
        acquired - first
    );
    assert!(cluster.witness.events(Node::A, "acquired").is_empty());
    during(3 * MIN, "node B keeps them", || b.role() == Role::Active).await;
    assert_eq!(cluster.checking_at_most(), 1);
}

/// Node B's first release is carried out, but its reply lost; the witness
/// answers the second with a `409`, as the lease is no longer node B's.
/// That ends the retries: no third release is sent.
#[tokio::test(start_paused = true)]
async fn a_409_to_the_second_release_ends_the_retries() {
    let mut cluster = Cluster::new();
    cluster.witness.0.lock().unwrap().lose_release_replies = 1;
    // A node A that is always ready but never takes the lease, so that
    // only the witness's answers end the retries.
    *cluster.a.link.lock().unwrap() = Link::AlwaysReady;
    let b = cluster.start(Node::B, true);
    until(MIN, "node B active", || b.role() == Role::Active).await;
    until(2 * MIN, "the first release", || {
        !cluster.witness.events(Node::B, "release sent").is_empty()
    })
    .await;
    tokio::time::sleep(MIN).await;
    let sent = cluster.witness.events(Node::B, "release sent");
    assert_eq!(sent.len(), 2, "{sent:?}");
    let retry = sent[1] - sent[0];
    assert!(retry >= RELEASE_TIMEOUT + RELEASE_RETRY_AFTER, "{retry:?}");
    assert!(
        retry <= RELEASE_TIMEOUT + RELEASE_RETRY_AFTER + SEC,
        "{retry:?}"
    );
    // The first went through; the second found the lease free.
    assert_eq!(cluster.witness.events(Node::B, "released").len(), 1);
    assert_eq!(cluster.witness.holder(), None);
    assert_eq!(b.state.borrow().held_epoch(), None);
    assert!(!b.sending());
    assert!(b.peer().back_off_until.is_some());
}

/// One node's witness, by script, for the tests that need replies to line
/// up to the millisecond: the first acquire grants epoch 5 at once, a
/// renewal is granted `renewal_takes` later, and any other acquire is
/// refused, naming node A.
struct LateRenewal {
    renewal_takes: Duration,
    acquired: std::sync::atomic::AtomicBool,
}

impl LeaseApi for LateRenewal {
    async fn lease(&self, epoch: Option<u64>, _: Option<Stats>) -> Result<LeaseReply, String> {
        match epoch {
            Some(epoch) => {
                tokio::time::sleep(self.renewal_takes).await;
                Ok(LeaseReply::Granted { epoch, ttl: TTL })
            }
            None if !self
                .acquired
                .swap(true, std::sync::atomic::Ordering::SeqCst) =>
            {
                Ok(LeaseReply::Granted { epoch: 5, ttl: TTL })
            }
            None => Ok(LeaseReply::Refused(Refused::new(async {
                Some(Some("a".into()))
            }))),
        }
    }

    async fn release(&self, _: u64) -> Result<bool, String> {
        Ok(true)
    }

    async fn status(&self) -> Result<StatusReply, String> {
        Ok(StatusReply::Answered { holder: None })
    }
}

/// Node A, by script: passive and not ready for questions asked before
/// `from` after `start`, then holding a live grant with epoch 6; each
/// answer takes `takes`.
struct NewerFrom {
    start: Instant,
    from: Duration,
    takes: Duration,
}

impl PeerApi for NewerFrom {
    async fn status(&self) -> Result<Reply, PeerError> {
        let newer = Instant::now() - self.start >= self.from;
        tokio::time::sleep(self.takes).await;
        Ok(Reply {
            node: Node::A,
            sending: newer,
            holds_lease: newer,
            epoch: newer.then_some(6),
            ready: newer,
            witness_reachable: true,
        })
    }
}

/// Node B renews epoch 5 at 20 s; the witness commits it, but the reply
/// takes a second, during which the witness is wiped and node A acquires
/// epoch 6. Node A's answer to the question node B asked at 20 s arrives a
/// millisecond before the renewal's reply, at the same instant, or a
/// millisecond after: either way node B gives epoch 5 up and never takes
/// it back from the late reply.
#[tokio::test(start_paused = true)]
async fn a_late_renewal_never_restores_a_lease_a_newer_one_replaced() {
    for answer_takes in [
        SEC - Duration::from_millis(1),
        SEC,
        SEC + Duration::from_millis(1),
    ] {
        let start = Instant::now();
        let (tx, state) = watch::channel(WitnessState::START);
        let (_checking, checking) = watch::channel(false);
        let witness = Witness::spawn_parts(
            Url::parse("https://witness.invalid/").unwrap(),
            LateRenewal {
                renewal_takes: SEC,
                acquired: false.into(),
            },
            Some((
                Node::B,
                NewerFrom {
                    start,
                    from: 20 * SEC,
                    takes: answer_takes,
                },
            )),
            Arc::new(NoFigures),
            Timing::DEFAULT,
            tx,
            checking,
            CancellationToken::new(),
        );
        tokio::time::sleep(SEC).await;
        assert_eq!(state.borrow().held_epoch(), Some(5), "{answer_takes:?}");
        tokio::time::sleep_until(start + 21 * SEC + Duration::from_millis(100)).await;
        while Instant::now() < start + 2 * MIN {
            let lease = state.borrow().lease;
            assert!(
                !matches!(lease, Lease::Held { .. }),
                "{answer_takes:?}: {lease:?} after {:?}",
                Instant::now() - start
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(
            state.borrow().peer.unwrap().superseded_by,
            Some(6),
            "{answer_takes:?}"
        );
        witness.abort();
    }
}

/// A witness that does not answer the first request, then takes a second
/// to grant epoch 5, and renews whatever it is asked.
#[derive(Default)]
struct SlowFirstGrant {
    calls: std::sync::atomic::AtomicU32,
}

impl LeaseApi for SlowFirstGrant {
    async fn lease(&self, epoch: Option<u64>, _: Option<Stats>) -> Result<LeaseReply, String> {
        let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        match epoch {
            _ if call == 0 => Err("no answer in time".into()),
            Some(epoch) => Ok(LeaseReply::Granted { epoch, ttl: TTL }),
            None => {
                tokio::time::sleep(SEC).await;
                Ok(LeaseReply::Granted { epoch: 5, ttl: TTL })
            }
        }
    }

    async fn release(&self, _: u64) -> Result<bool, String> {
        Ok(true)
    }

    async fn status(&self) -> Result<StatusReply, String> {
        Ok(StatusReply::Answered { holder: None })
    }
}

/// Node B, holding no lease, acquires while node A holds a live grant with
/// a higher epoch, which node A's answer to a question asked while the
/// acquire was out says, before the grant arrives. Node B keeps that epoch
/// as its floor at once, and does not take the late, lower grant.
#[tokio::test(start_paused = true)]
async fn a_grant_older_than_a_live_grant_seen_meanwhile_is_not_taken() {
    let start = Instant::now();
    let (tx, state) = watch::channel(WitnessState::START);
    let (_checking, checking) = watch::channel(false);
    let witness = Witness::spawn_parts(
        Url::parse("https://witness.invalid/").unwrap(),
        SlowFirstGrant::default(),
        Some((
            Node::B,
            NewerFrom {
                start,
                from: Duration::ZERO,
                takes: Duration::from_millis(100),
            },
        )),
        Arc::new(NoFigures),
        Timing::DEFAULT,
        tx,
        checking,
        CancellationToken::new(),
    );
    // The acquire goes out at 20 s, and its grant comes back at 21 s; node
    // A's answer to the question asked at 20 s comes in between, and is
    // kept as the floor before the grant arrives.
    tokio::time::sleep_until(start + 20 * SEC + Duration::from_millis(500)).await;
    assert_eq!(state.borrow().peer.unwrap().superseded_by, Some(6));
    while Instant::now() < start + MIN {
        let lease = state.borrow().lease;
        assert!(
            !matches!(lease, Lease::Held { .. }),
            "{lease:?} after {:?}",
            Instant::now() - start
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let peer = state.borrow().peer.unwrap();
    assert_eq!(peer.superseded_by, Some(6));
    assert_eq!(state.borrow().lease, Lease::NotHeld);
    witness.abort();
}

/// Node B's first release is carried out, but its answer is slow; the
/// service starts shutting down while node B waits for it, so node B stops
/// waiting, keeps the lease, and drains. Node A acquires the next epoch
/// meanwhile. Node B's release as its witness client stops carries the
/// old epoch, and the witness refuses it: node A keeps checking, and node
/// B never checks again.
#[tokio::test(start_paused = true)]
async fn a_release_cut_short_at_shutdown_leaves_node_a_its_next_lease() {
    let mut cluster = Cluster::new();
    cluster.witness.0.lock().unwrap().lose_release_replies = 1;
    let b = cluster.start(Node::B, true);
    until(MIN, "node B active", || b.role() == Role::Active).await;
    let epoch = b.state.borrow().held_epoch().unwrap();
    // Node A comes up a little later, so that its polls come between node
    // B's: it acquires the released lease before node B next calls.
    tokio::time::sleep(7 * SEC).await;
    let a = cluster.start(Node::A, true);
    until(MIN, "the release", || {
        !cluster.witness.events(Node::B, "released").is_empty()
    })
    .await;
    b.stopping.cancel();
    let shutting_down = Instant::now();
    loop {
        assert!(
            Instant::now() - shutting_down < MIN,
            "node A never acquired"
        );
        if cluster.witness.holder() == Some(Node::A) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Node B still takes itself to hold the old epoch, being handed back.
    assert_eq!(b.state.borrow().held_epoch(), Some(epoch));
    assert!(!b.sending());
    let next = a.state.borrow().held_epoch();
    let state = b.state.clone();
    let b_engine = b.engine.clone();
    b.witness.shut_down().await;
    let sent = cluster.witness.events(Node::B, "release sent");
    assert_eq!(sent.len(), 2, "{sent:?}");
    // The first went through; the last, with the old epoch, was refused.
    assert_eq!(cluster.witness.events(Node::B, "released").len(), 1);
    assert_eq!(cluster.witness.holder(), Some(Node::A));
    assert_eq!(state.borrow().held_epoch(), None);
    until(5 * SEC, "node A's engine", || a.scheduling()).await;
    during(3 * MIN, "node A keeps checking", || {
        a.role() == Role::Active && a.state.borrow().held_epoch() == next && a.scheduling()
    })
    .await;
    let log = b_engine.lock().unwrap();
    assert_eq!((log.starts, log.checking, log.scheduling), (1, 0, false));
    assert_eq!(cluster.checking_at_most(), 1);
}

/// A witness for node B, by script: it grants epoch 5, refuses the renewal
/// at 20 s two seconds later naming nobody, as node A released its epoch 6
/// meanwhile, and grants epoch 7 to the next acquire.
#[derive(Default)]
struct RenewalRefusedFreed {
    acquires: std::sync::atomic::AtomicU32,
}

impl LeaseApi for RenewalRefusedFreed {
    async fn lease(&self, epoch: Option<u64>, _: Option<Stats>) -> Result<LeaseReply, String> {
        match epoch {
            Some(_) => {
                tokio::time::sleep(2 * SEC).await;
                Ok(LeaseReply::Refused(Refused::new(async { Some(None) })))
            }
            None => {
                let call = self
                    .acquires
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let epoch = if call == 0 { 5 } else { 7 };
                Ok(LeaseReply::Granted { epoch, ttl: TTL })
            }
        }
    }

    async fn release(&self, _: u64) -> Result<bool, String> {
        Ok(true)
    }

    async fn status(&self) -> Result<StatusReply, String> {
        Ok(StatusReply::Answered { holder: None })
    }
}

/// Node A, by script: holding a live grant with epoch 6 for questions asked
/// in the second from `from`, and restarting, so neither sending nor
/// ready, otherwise. Each answer takes half a second.
struct HoldsBriefly {
    start: Instant,
    from: Duration,
}

impl PeerApi for HoldsBriefly {
    async fn status(&self) -> Result<Reply, PeerError> {
        let asked = Instant::now() - self.start;
        let holds = asked >= self.from && asked < self.from + SEC;
        tokio::time::sleep(SEC / 2).await;
        Ok(Reply {
            node: Node::A,
            sending: holds,
            holds_lease: holds,
            epoch: holds.then_some(6),
            ready: false,
            witness_reachable: true,
        })
    }
}

/// Node B renews epoch 5 at 20 s; before the witness gets to it, node A
/// reports a live epoch 6, so node B gives its lease up, and then node A
/// releases epoch 6 for a restart. The renewal is refused naming nobody:
/// node B acquires the free lease at once, rather than at its next poll
/// 20 s later.
#[tokio::test(start_paused = true)]
async fn a_renewal_refused_naming_nobody_after_the_lease_was_given_up_acquires_at_once() {
    let start = Instant::now();
    let (tx, state) = watch::channel(WitnessState::START);
    let (_checking, checking) = watch::channel(false);
    let witness = Witness::spawn_parts(
        Url::parse("https://witness.invalid/").unwrap(),
        RenewalRefusedFreed::default(),
        Some((
            Node::B,
            HoldsBriefly {
                start,
                from: 20 * SEC,
            },
        )),
        Arc::new(NoFigures),
        Timing::DEFAULT,
        tx,
        checking,
        CancellationToken::new(),
    );
    tokio::time::sleep(SEC).await;
    assert_eq!(state.borrow().held_epoch(), Some(5));
    // Node A's answer to the question asked at 20 s, half a second later.
    tokio::time::sleep_until(start + 21 * SEC).await;
    assert_eq!(state.borrow().lease, Lease::NotHeld);
    // The renewal's refusal at 22 s, and the acquire right after it.
    tokio::time::sleep_until(start + 22 * SEC + Duration::from_millis(100)).await;
    assert_eq!(state.borrow().held_epoch(), Some(7));
    assert_eq!(state.borrow().role(Instant::now()), Role::Active);
    witness.abort();
}

#[tokio::test(start_paused = true)]
async fn b_without_storage_or_checks_does_not_block_rule_five_after_expiry() {
    let now = Instant::now();
    let held = WitnessState {
        lease: Lease::Held {
            epoch: 10,
            until: now + MIN,
        },
        peer: Some(PeerState::new(Node::B)),
        reachable: Some(false),
        takeover_at: Some(now + 2 * MIN),
        rejected: false,
    };
    let offline = Health {
        checking: false,
        engine_scheduling: false,
        storage_ok: false,
        stopping: false,
        client_running: true,
    };
    let live = PeerStatus::of(Node::B, &held, now, offline);
    assert!(live.sending && live.holds_lease);
    let later = now + 3 * MIN;
    // A can ask B, but B's own requests to A time out.
    let held = WitnessState {
        peer: Some(PeerState {
            seen: Seen::NoAnswer,
            ..PeerState::new(Node::B)
        }),
        ..held
    };
    let b = PeerStatus::of(Node::B, &held, later, offline);
    assert!(!b.holds_lease && !b.ready);
    let a = WitnessState {
        lease: Lease::NotHeld,
        peer: Some(PeerState {
            seen: answer(b.sending, b.holds_lease),
            ..PeerState::new(Node::A)
        }),
        ..held
    };
    assert_eq!(a.role(later), Role::ActiveWithoutLease);
    let recovered = Health {
        storage_ok: true,
        ..offline
    };
    assert!(!PeerStatus::of(Node::B, &held, later, recovered).sending);
    let loading = Health {
        checking: true,
        ..offline
    };
    assert!(PeerStatus::of(Node::B, &held, later, loading).sending);
    let checking = Health {
        checking: true,
        engine_scheduling: true,
        ..offline
    };
    assert!(PeerStatus::of(Node::B, &held, later, checking).sending);
}

#[tokio::test]
async fn a_pending_session_blocks_both_directions_of_hand_back() {
    let (addr, _tx, engine) = listener(passive()).await;
    let client = PeerClient::new(&client_config(addr, TOKEN), &Timing::DEFAULT).unwrap();
    assert!(client.status().await.unwrap().ready);
    client.journal.block();
    assert!(!client.status().await.unwrap().ready);
    let fresh = PeerClient::new(&client_config(addr, TOKEN), &Timing::DEFAULT).unwrap();
    engine.journal.block();
    assert!(!fresh.status().await.unwrap().ready);
}
