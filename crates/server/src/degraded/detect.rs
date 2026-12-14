//! Read-only outage detection. Start counting while B is passive so
//! acquiring a lease doesn't add another 90 seconds to an outage.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use sqlx::{PgPool, postgres::PgPoolOptions};
use tokio::sync::watch;
use tokio::time::{Instant, MissedTickBehavior, interval, timeout};
use uptimefish_storage::StorageError;

use crate::events::PeerContact;
use crate::witness::{
    Timing, WitnessState,
    peer::{PeerApi, PeerClient, poll_every},
};

const PERIOD: Duration = Duration::from_secs(5);
const TIMEOUT: Duration = Duration::from_secs(3);
const ENTER_AFTER: Duration = Duration::from_secs(90);

/// A gap longer than a poll plus its timeout is missing evidence.
#[derive(Default)]
struct Window {
    first: Option<Instant>,
    last: Option<Instant>,
}

impl Window {
    fn sample(&mut self, now: Instant, holds: bool) {
        if !holds {
            *self = Self::default();
            return;
        }
        if !self.fresh(now) {
            self.first = Some(now);
        }
        self.last = Some(now);
    }

    fn fresh(&self, now: Instant) -> bool {
        self.last
            .is_some_and(|last| now.duration_since(last) <= PERIOD + TIMEOUT)
    }

    fn sustained(&self, now: Instant) -> bool {
        self.fresh(now)
            && self
                .first
                .is_some_and(|first| now.duration_since(first) >= ENTER_AFTER)
    }
}

/// Every HTTP response breaks the silence, even a 401 or invalid body.
/// Keep the history here so a brief reply between database samples counts.
#[derive(Clone, Default)]
pub(crate) struct Silence(Arc<Mutex<Window>>);

impl Silence {
    pub(crate) fn observe(&self, answered: bool) {
        let mut window = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        window.sample(Instant::now(), !answered);
    }

    fn sustained(&self, now: Instant) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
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

pub(crate) struct Databases {
    primary: PgPool,
    standby: PgPool,
}

impl Databases {
    /// Isolate probes from the application's pools. A saturated pool or
    /// failed schema verification does not mean that the primary is down.
    pub(crate) fn new(primary: &str, standby: &str) -> Result<Self, StorageError> {
        let pool = |url: &str| {
            PgPoolOptions::new()
                .max_connections(1)
                .acquire_timeout(TIMEOUT)
                .connect_lazy(url)
        };
        Ok(Self {
            primary: pool(primary)?,
            standby: pool(standby)?,
        })
    }
}

impl Probes for Databases {
    async fn primary_down(&self) -> bool {
        // An explicit database error is a reply, not proof of an outage.
        matches!(
            sqlx::query("SELECT 1").execute(&self.primary).await,
            Err(sqlx::Error::Io(_) | sqlx::Error::PoolTimedOut)
        )
    }

    async fn standby(&self) -> Option<Replay> {
        let (lsn, at_ms) = sqlx::query_as::<_, (Option<String>, Option<i64>)>(
            "SELECT pg_last_wal_replay_lsn()::text,
                    (EXTRACT(EPOCH FROM pg_last_xact_replay_timestamp()) * 1000)::bigint
             WHERE pg_is_in_recovery()",
        )
        .fetch_optional(&self.standby)
        .await
        .ok()??;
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

/// Observe only. The supervisor still owns all engine starts and stops.
pub(crate) async fn observe(
    databases: Databases,
    peer: PeerClient,
    witness: watch::Receiver<WitnessState>,
    contact: PeerContact,
    timing: Timing,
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
                let _ = peer.status().await;
            }
        });
        let ready = eligible_now(
            &mut outage,
            replay.is_some(),
            &peer.silence,
            &witness,
            &contact,
        );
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
    outage.sample(now, standby_only && !inbound);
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
            silence.observe(false);
            assert!(!eligible_now(&mut window, true, &silence, &rx, &contact));
            tokio::time::advance(PERIOD).await;
        }
        silence.observe(false);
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
            silence.observe(false);
            assert_eq!(
                eligible_now(&mut window, true, &silence, &rx, &contact),
                i == 18
            );
            tokio::time::advance(PERIOD).await;
        }
        // A reply between samples must not be overwritten by a failed poll.
        silence.observe(true);
        for i in 0..=18 {
            silence.observe(false);
            assert_eq!(
                eligible_now(&mut window, true, &silence, &rx, &contact),
                i == 18
            );
            tokio::time::advance(PERIOD).await;
        }
        assert!(!eligible_now(&mut window, false, &silence, &rx, &contact));
        for i in 0..=18 {
            silence.observe(false);
            assert_eq!(
                eligible_now(&mut window, true, &silence, &rx, &contact),
                i == 18
            );
            tokio::time::advance(PERIOD).await;
        }
        contact.note();
        assert!(!eligible_now(&mut window, true, &silence, &rx, &contact));
        tokio::time::advance(ENTER_AFTER).await;
        silence.observe(false);
        assert!(!silence.sustained(Instant::now()));
        assert!(!eligible_now(&mut window, true, &silence, &rx, &contact));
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
        use crate::witness::peer::PeerError;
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
        *observer.silence.0.lock().unwrap() = Window {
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
}
