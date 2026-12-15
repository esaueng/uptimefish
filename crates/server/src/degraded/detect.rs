//! Read-only outage detection. Start counting while B is passive so
//! acquiring a lease doesn't add another 90 seconds to an outage.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use sqlx::{ConnectOptions, PgConnection, postgres::PgConnectOptions};
use tokio::sync::watch;
use tokio::time::{Instant, MissedTickBehavior, interval, timeout};
use uptimefish_storage::StorageError;

use crate::events::PeerContact;
use crate::witness::{
    Timing, WitnessState,
    peer::{PeerClient, Poller, poll_every},
};

const PERIOD: Duration = Duration::from_secs(5);
const TIMEOUT: Duration = Duration::from_secs(3);
const ENTER_AFTER: Duration = Duration::from_secs(90);

// When a lease lapses, the regular poller can stop just before its
// next request. Allow one additional tick for the passive poller to
// take over, but still require a fresh sample to report eligibility.
const SAMPLE_GAP: Duration = PERIOD.saturating_add(TIMEOUT);
const HANDOFF_GAP: Duration = SAMPLE_GAP.saturating_add(PERIOD);

#[derive(Default)]
struct Window {
    first: Option<Instant>,
    last: Option<Instant>,
}

impl Window {
    fn sample(&mut self, now: Instant, holds: bool, max_gap: Duration) {
        if !holds {
            *self = Self::default();
            return;
        }
        if !self.fresh(now, max_gap) {
            self.first = Some(now);
        }
        self.last = Some(now);
    }

    fn fresh(&self, now: Instant, max_gap: Duration) -> bool {
        self.last
            .is_some_and(|last| now.duration_since(last) <= max_gap)
    }

    fn sustained(&self, now: Instant) -> bool {
        self.fresh(now, SAMPLE_GAP)
            && self
                .first
                .is_some_and(|first| now.duration_since(first) >= ENTER_AFTER)
    }
}

#[derive(Default)]
struct PeerHistory {
    window: Window,
    last_poller: Option<Poller>,
}

/// Every HTTP response breaks the silence, even a 401 or invalid body.
/// Keep the history here so a brief reply between database samples counts.
#[derive(Clone, Default)]
pub(crate) struct Silence(Arc<Mutex<PeerHistory>>);

impl Silence {
    pub(crate) fn observe(&self, poller: Poller, answered: bool) {
        let mut history = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let gap = match (history.last_poller, poller) {
            (Some(Poller::Regular), Poller::Passive) => HANDOFF_GAP,
            _ => SAMPLE_GAP,
        };
        history.window.sample(Instant::now(), !answered, gap);
        history.last_poller = Some(poller);
    }

    fn sustained(&self, now: Instant) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .window
            .sustained(now)
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Replay {
    lsn: Option<String>,
    at_ms: Option<i64>,
}

trait Probes: Sync {
    async fn primary_down(&self) -> bool;
    async fn standby(&self) -> Option<Replay>;
}

/// One connection per endpoint. A probe owns its socket until the query
/// succeeds, so cancellation drops it without a background health check.
/// Connecting directly also preserves server replies such as SQLSTATE
/// 53300 that a pool could retry until the probe deadline.
pub(crate) struct Endpoint {
    options: PgConnectOptions,
    idle: Mutex<Option<PgConnection>>,
}

impl Endpoint {
    pub(crate) fn new(url: &str) -> Result<Self, StorageError> {
        Ok(Self {
            options: url.parse::<PgConnectOptions>()?,
            idle: Mutex::new(None),
        })
    }

    async fn ping(&self) -> Result<(), sqlx::Error> {
        let mut connection = self.take().await?;
        sqlx::query("SELECT 1").execute(&mut connection).await?;
        self.reuse(connection);
        Ok(())
    }

    async fn down(&self) -> bool {
        matches!(self.ping().await, Err(sqlx::Error::Io(_)))
    }

    async fn take(&self) -> Result<PgConnection, sqlx::Error> {
        let idle = self
            .idle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        match idle {
            Some(connection) => Ok(connection),
            None => self.options.connect().await,
        }
    }

    fn reuse(&self, connection: PgConnection) {
        *self.idle.lock().unwrap_or_else(PoisonError::into_inner) = Some(connection);
    }
}

/// Only paired A runs this probe. A lost connection is discarded, so a
/// subsequent tick must confirm the outage on a fresh connection. As on
/// B, a PostgreSQL error response counts as contact.
pub(crate) async fn primary_outage(primary: Option<Endpoint>) {
    let Some(primary) = primary else {
        return std::future::pending().await;
    };
    sustained_loss(|| primary.down()).await;
}

async fn sustained_loss<F: Future<Output = bool>>(mut probe: impl FnMut() -> F) {
    let mut ticker = interval(PERIOD);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut previous_start = Instant::now();
    // A timeout can wake slightly after its deadline. Bound this slack
    // on A alone, leaving B’s eligibility and peer freshness unchanged.
    const JITTER: Duration = Duration::from_millis(250);
    let mut outage = Window::default();
    loop {
        let scheduled = ticker.tick().await;
        let started = Instant::now();
        let lost = timeout(TIMEOUT, probe()).await.unwrap_or(true);
        let now = Instant::now();
        // Two delayed completions can mask a missed tick. Discard stale
        // evidence even when the preceding timeout was also slow.
        if now - scheduled > TIMEOUT + JITTER || started - previous_start > SAMPLE_GAP {
            outage = Window::default();
        }
        previous_start = started;
        // A fresh probe after a scheduler pause can start a new window.
        outage.sample(
            now,
            lost && now - started <= TIMEOUT + JITTER,
            SAMPLE_GAP + JITTER,
        );
        if outage.sustained(now) {
            return;
        }
    }
}

pub(crate) struct Databases {
    primary: Endpoint,
    standby: Endpoint,
}

impl Databases {
    pub(crate) fn new(primary: &str, standby: &str) -> Result<Self, StorageError> {
        Ok(Self {
            primary: Endpoint::new(primary)?,
            standby: Endpoint::new(standby)?,
        })
    }
}

impl Probes for Databases {
    async fn primary_down(&self) -> bool {
        self.primary.down().await
    }

    async fn standby(&self) -> Option<Replay> {
        let mut connection = self.standby.take().await.ok()?;
        let replay = sqlx::query_as::<_, (Option<String>, Option<i64>)>(
            "SELECT pg_last_wal_replay_lsn()::text,
                    (EXTRACT(EPOCH FROM pg_last_xact_replay_timestamp()) * 1000)::bigint
             WHERE pg_is_in_recovery()",
        )
        .fetch_optional(&mut connection)
        .await
        .ok()?;
        self.standby.reuse(connection);
        let Some((lsn, at_ms)) = replay else {
            tracing::error!("configured standby is outside recovery; check for promotion");
            return None;
        };
        Some(Replay { lsn, at_ms })
    }
}

async fn sample(probes: &impl Probes) -> Option<Replay> {
    let (down, standby) = tokio::join!(
        timeout(TIMEOUT, probes.primary_down()),
        timeout(TIMEOUT, probes.standby()),
    );
    if down.unwrap_or(true) {
        standby.ok().flatten()
    } else {
        None
    }
}

/// A positive sample expires even if the observer stalls or exits.
#[derive(Clone)]
pub(crate) struct Signal {
    pub samples: watch::Receiver<Option<Instant>>,
    pub silence: Silence,
    pub contact: PeerContact,
}

impl Signal {
    pub fn eligible(&self) -> bool {
        let now = Instant::now();
        self.samples.has_changed().is_ok()
            && self
                .samples
                .borrow()
                .is_some_and(|at| now.duration_since(at) <= SAMPLE_GAP)
            && self.contact.until(now).is_none()
            && self.silence.sustained(now)
    }

    pub async fn changed(signal: &mut Option<Self>) {
        if let Some(signal) = signal
            && signal.samples.changed().await.is_ok()
        {
            return;
        }
        std::future::pending().await
    }
}

/// The supervisor owns all engine starts and stops.
pub(crate) async fn observe(
    databases: Databases,
    peer: PeerClient,
    witness: watch::Receiver<WitnessState>,
    contact: PeerContact,
    timing: Timing,
    samples: watch::Sender<Option<Instant>>,
) {
    let mut ticker = interval(PERIOD);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut outage = Window::default();
    let mut eligible = false;
    loop {
        ticker.tick().await;
        let idle = poll_every(&witness.borrow(), Instant::now(), &timing).is_none();
        let (replay, _) = tokio::join!(sample(&databases), async {
            // Only supplement the regular poller when it has no work.
            // Never feed passive samples into lease or hand-back decisions.
            if idle {
                let _ = peer.status_from(Poller::Passive).await;
            }
        });
        let ready = eligible_now(
            &mut outage,
            replay.is_some(),
            &peer.silence,
            &witness,
            &contact,
        );
        samples.send_replace(ready.then(Instant::now));
        if ready != eligible {
            eligible = ready;
            tracing::info!(eligible, ?replay, "standby outage conditions changed");
        }
    }
}

fn eligible_now(
    outage: &mut Window,
    standby_only: bool,
    silence: &Silence,
    witness: &watch::Receiver<WitnessState>,
    contact: &PeerContact,
) -> bool {
    let now = Instant::now();
    let state = *witness.borrow();
    let inbound = contact.until(now).is_some();
    outage.sample(now, standby_only && !inbound, SAMPLE_GAP);
    outage.sustained(now)
        && silence.sustained(now)
        && witness.has_changed().is_ok()
        && state.engine_role(now, false, inbound).may_send()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::witness::{Lease, Node, PeerState, Seen};

    fn granted() -> WitnessState {
        WitnessState {
            lease: Lease::Held {
                epoch: 1,
                until: Instant::now() + 10 * ENTER_AFTER,
            },
            reachable: Some(true),
            peer: Some(PeerState::new(Node::B)),
            ..WitnessState::START
        }
    }

    #[tokio::test(start_paused = true)]
    async fn counts_while_passive_but_requires_permission_and_a_live_client() {
        let (tx, rx) = watch::channel(WitnessState::START);
        let silence = Silence::default();
        let contact = PeerContact::default();
        let mut window = Window::default();
        for _ in 0..18 {
            silence.observe(Poller::Regular, false);
            assert!(!eligible_now(&mut window, true, &silence, &rx, &contact));
            tokio::time::advance(PERIOD).await;
        }
        silence.observe(Poller::Regular, false);
        assert!(!eligible_now(&mut window, true, &silence, &rx, &contact));
        tx.send_replace(granted());
        assert!(eligible_now(&mut window, true, &silence, &rx, &contact));
        tx.send_replace(WitnessState {
            lease: Lease::NotHeld,
            ..granted()
        });
        assert!(!eligible_now(&mut window, true, &silence, &rx, &contact));
        tx.send_replace(WitnessState {
            lease: Lease::NotHeld,
            reachable: Some(false),
            takeover_at: Some(Instant::now()),
            peer: Some(PeerState {
                seen: Seen::NoAnswer,
                ..PeerState::new(Node::B)
            }),
            ..WitnessState::START
        });
        assert!(eligible_now(&mut window, true, &silence, &rx, &contact));
        drop(tx);
        assert!(!eligible_now(&mut window, true, &silence, &rx, &contact));
    }

    #[tokio::test(start_paused = true)]
    async fn contact_blips_and_gaps_restart_the_window() {
        let (_tx, rx) = watch::channel(granted());
        let silence = Silence::default();
        let contact = PeerContact::default();
        let mut window = Window::default();
        for i in 0..=18 {
            silence.observe(Poller::Regular, false);
            assert_eq!(
                eligible_now(&mut window, true, &silence, &rx, &contact),
                i == 18
            );
            tokio::time::advance(PERIOD).await;
        }
        // A reply between samples must not be overwritten by a failed poll.
        silence.observe(Poller::Regular, true);
        for i in 0..=18 {
            silence.observe(Poller::Regular, false);
            assert_eq!(
                eligible_now(&mut window, true, &silence, &rx, &contact),
                i == 18
            );
            tokio::time::advance(PERIOD).await;
        }
        assert!(!eligible_now(&mut window, false, &silence, &rx, &contact));
        for i in 0..=18 {
            silence.observe(Poller::Regular, false);
            assert_eq!(
                eligible_now(&mut window, true, &silence, &rx, &contact),
                i == 18
            );
            tokio::time::advance(PERIOD).await;
        }
        contact.note();
        assert!(!eligible_now(&mut window, true, &silence, &rx, &contact));
        tokio::time::advance(ENTER_AFTER).await;
        silence.observe(Poller::Regular, false);
        assert!(!silence.sustained(Instant::now()));
        assert!(!eligible_now(&mut window, true, &silence, &rx, &contact));
    }

    #[tokio::test(start_paused = true)]
    async fn primary_contact_resets_the_entire_exit_window() {
        let start = Instant::now();
        sustained_loss(|| std::future::ready(start.elapsed() != Duration::from_secs(85))).await;
        assert_eq!(start.elapsed(), Duration::from_secs(180));
    }

    #[tokio::test(start_paused = true)]
    async fn alternating_refusals_and_late_timeouts_preserve_loss() {
        let start = Instant::now();
        let mut stall = true;
        let loss = sustained_loss(|| {
            stall = !stall;
            let pending = stall;
            async move {
                if pending {
                    return std::future::pending().await;
                }
                true
            }
        });
        tokio::pin!(loss);
        let mut poll = || {
            loss.as_mut()
                .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
        };
        // Wake the timeout one millisecond late on every other tick.
        let jitter = Duration::from_millis(1);
        for _ in 0..9 {
            assert!(poll().is_pending());
            tokio::time::advance(PERIOD).await;
            assert!(poll().is_pending());
            tokio::time::advance(TIMEOUT + jitter).await;
            assert!(poll().is_pending());
            tokio::time::advance(PERIOD - TIMEOUT - jitter).await;
        }
        assert_eq!(start.elapsed(), ENTER_AFTER);
        assert!(poll().is_ready());
    }

    #[tokio::test(start_paused = true)]
    async fn overdue_inflight_timeout_cannot_trigger_exit() {
        let start = Instant::now();
        let loss = sustained_loss(|| {
            let at = start.elapsed().as_secs();
            async move {
                match at {
                    85 => std::future::pending().await,
                    92 => false, // The next probe reaches the recovered database.
                    _ => true,
                }
            }
        });
        tokio::pin!(loss);
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        for _ in 0..17 {
            assert!(loss.as_mut().poll(&mut cx).is_pending());
            tokio::time::advance(PERIOD).await;
        }
        assert!(loss.as_mut().poll(&mut cx).is_pending());
        tokio::time::advance(Duration::from_secs(7)).await;
        assert!(loss.as_mut().poll(&mut cx).is_pending());
        loss.await;
        assert_eq!(start.elapsed(), Duration::from_secs(185));
    }

    #[tokio::test(start_paused = true)]
    async fn consecutive_timeouts_cannot_hide_a_missed_probe() {
        let start = Instant::now();
        let loss = sustained_loss(|| {
            let at = start.elapsed().as_secs();
            async move {
                match at {
                    80 | 85 => std::future::pending().await,
                    91 => false,
                    _ => true,
                }
            }
        });
        tokio::pin!(loss);
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        for secs in (0..=85).step_by(5).chain([91]) {
            tokio::time::advance(Duration::from_secs(secs) - start.elapsed()).await;
            assert!(loss.as_mut().poll(&mut cx).is_pending());
            if secs == 80 {
                tokio::time::advance(TIMEOUT).await;
                assert!(loss.as_mut().poll(&mut cx).is_pending());
            }
        }
        loss.await;
        assert_eq!(start.elapsed(), Duration::from_secs(185));
    }

    #[tokio::test(start_paused = true)]
    async fn missed_primary_samples_restart_the_exit_window() {
        let loss = sustained_loss(|| std::future::ready(true));
        tokio::pin!(loss);
        assert!(
            loss.as_mut()
                .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
                .is_pending()
        );
        tokio::time::advance(ENTER_AFTER).await;
        let resumed = Instant::now();
        loss.await;
        assert_eq!(resumed.elapsed(), ENTER_AFTER);
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_primary_must_time_out_for_the_whole_window() {
        let start = Instant::now();
        sustained_loss(std::future::pending).await;
        assert_eq!(start.elapsed(), ENTER_AFTER + TIMEOUT);
        assert!(
            timeout(ENTER_AFTER * 2, primary_outage(None))
                .await
                .is_err()
        );
    }

    struct Fake {
        primary: Option<bool>,
        replica: Option<bool>,
    }
    impl Probes for Fake {
        async fn primary_down(&self) -> bool {
            match self.primary {
                Some(down) => down,
                None => std::future::pending().await,
            }
        }

        async fn standby(&self) -> Option<Replay> {
            match self.replica {
                Some(true) => Some(Replay {
                    lsn: Some("0/1234".into()),
                    at_ms: None,
                }),
                Some(false) => None,
                None => std::future::pending().await,
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_blip_or_an_unusable_replica_cannot_qualify() {
        for primary in [Some(false), Some(true), None] {
            for replica in [Some(false), Some(true), None] {
                let start = Instant::now();
                let replay = sample(&Fake { primary, replica }).await;
                assert_eq!(
                    replay.is_some(),
                    primary != Some(false) && replica == Some(true)
                );
                assert!(start.elapsed() <= TIMEOUT);
            }
        }
    }

    #[tokio::test]
    async fn peer_http_errors_reset_silence_across_client_clones() {
        use crate::config::PeerConfig;
        use crate::witness::peer::{PeerApi, PeerError};
        use axum::{Router, http::StatusCode};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().fallback(|| async { StatusCode::UNAUTHORIZED });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let config = PeerConfig {
            node: Node::B,
            listen: addr,
            url: url::Url::parse(&format!("http://{addr}")).unwrap(),
            token: crate::Secret::new("test-only"),
        };
        let peer = PeerClient::new(&config, &Timing::DEFAULT).unwrap();
        let observer = peer.clone();
        let now = Instant::now();
        observer.silence.0.lock().unwrap().window = Window {
            first: Some(now - ENTER_AFTER),
            last: Some(now),
        };
        assert!(observer.silence.sustained(now));
        assert_eq!(peer.status().await, Err(PeerError::Unauthorized));
        assert!(!observer.silence.sustained(Instant::now()));
        server.abort();
    }

    #[tokio::test]
    async fn postgres_requires_physical_recovery() {
        let Ok(url) = std::env::var("UPTIMEFISH_TEST_POSTGRES_URL") else {
            return;
        };
        let databases = Databases::new(&url, &url).unwrap();
        assert!(!databases.primary_down().await);
        assert!(databases.standby().await.is_none());
        if let Ok(replica) = std::env::var("UPTIMEFISH_TEST_STANDBY_URL") {
            let db = Databases::new(&url, &replica).unwrap();
            assert!(db.standby().await.is_some());
            assert!(sample(&db).await.is_none());
            let db = Databases::new("postgres://127.0.0.1:1/db", &replica).unwrap();
            assert!(sample(&db).await.is_some());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn lease_lapse_between_pollers_keeps_peer_silence_but_not_stale_evidence() {
        let silence = Silence::default();
        let state = WitnessState {
            lease: Lease::Held {
                epoch: 1,
                until: Instant::now() + Duration::from_secs(81),
            },
            ..granted()
        };
        for _ in 0..15 {
            silence.observe(Poller::Regular, false);
            tokio::time::advance(PERIOD).await;
        }
        // A regular poll ended at 78.5 s. B held its grant at the 80 s
        // tick but lost it before the next poll. The passive probe starts
        // at 85 s and uses its entire timeout.
        silence.observe(Poller::Regular, false);
        tokio::time::advance(Duration::from_millis(3500)).await;
        silence.observe(Poller::Regular, false);
        tokio::time::advance(Duration::from_millis(1500)).await;
        assert!(poll_every(&state, Instant::now(), &Timing::DEFAULT).is_some());
        tokio::time::advance(PERIOD).await;
        assert!(poll_every(&state, Instant::now(), &Timing::DEFAULT).is_none());
        tokio::time::advance(TIMEOUT).await;
        silence.observe(Poller::Passive, false);
        tokio::time::advance(PERIOD).await;
        silence.observe(Poller::Passive, false);
        assert!(silence.sustained(Instant::now()));
        tokio::time::advance(2 * PERIOD).await;
        silence.observe(Poller::Passive, false);
        assert!(!silence.sustained(Instant::now()));
    }

    #[tokio::test(start_paused = true)]
    async fn a_regular_poller_delay_restarts_silence_while_the_lease_is_held() {
        let (_tx, rx) = watch::channel(granted());
        let silence = Silence::default();
        let contact = PeerContact::default();
        let mut outage = Window::default();
        for tick in 0..=18 {
            assert!(poll_every(&rx.borrow(), Instant::now(), &Timing::DEFAULT).is_some());
            // Database samples continue. Only the regular peer poll at 85 s is missed.
            if tick != 17 {
                silence.observe(Poller::Regular, false);
            }
            assert!(!eligible_now(&mut outage, true, &silence, &rx, &contact));
            tokio::time::advance(PERIOD).await;
        }
    }

    // A loopback PostgreSQL stub that reads only the startup packet.
    async fn startup(listener: &tokio::net::TcpListener) -> tokio::net::TcpStream {
        use tokio::io::AsyncReadExt;
        let (mut socket, _) = listener.accept().await.unwrap();
        let length = socket.read_u32().await.unwrap();
        assert!((8..4096).contains(&length));
        socket
            .read_exact(&mut vec![0; length as usize - 4])
            .await
            .unwrap();
        socket
    }

    #[tokio::test]
    async fn a_full_primary_is_still_answering() {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "postgres://probe@{}/db?sslmode=disable",
            listener.local_addr().unwrap()
        );
        let db = Databases::new(&url, &url).unwrap();
        let server = tokio::spawn(async move {
            loop {
                let mut socket = startup(&listener).await;
                let error = b"SFATAL\0C53300\0Mtoo many connections\0\0";
                socket.write_u8(b'E').await.unwrap();
                socket.write_u32(4 + error.len() as u32).await.unwrap();
                socket.write_all(error).await.unwrap();
            }
        });
        let result = timeout(TIMEOUT, db.primary_down()).await;
        server.abort();
        assert_eq!(result.ok(), Some(false));
    }

    #[tokio::test]
    async fn a_stalled_query_cannot_hold_the_next_probe_hostage() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "postgres://probe@{}/db?sslmode=disable",
            listener.local_addr().unwrap()
        );
        let db = Databases::new(&url, &url).unwrap();
        let mut first = Box::pin(db.primary_down());
        let accepted = async {
            let mut socket = startup(&listener).await;
            socket
                .write_all(b"R\0\0\0\x08\0\0\0\0Z\0\0\0\x05I")
                .await
                .unwrap();
            socket.read_u8().await.unwrap();
            socket
        };
        let _stalled = tokio::select! {
            socket = accepted => socket,
            result = &mut first => panic!("probe ended before query: {result}"),
            () = tokio::time::sleep(TIMEOUT) => panic!("no query received"),
        };
        // Cancel after checkout, leaving the first server connection open.
        drop(first);
        tokio::select! {
            _ = startup(&listener) => (),
            result = db.primary_down() => panic!("no fresh connection: {result}"),
            () = tokio::time::sleep(TIMEOUT) => panic!("next probe stuck"),
        }
    }
}
