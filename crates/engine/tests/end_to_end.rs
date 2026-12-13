//! The engine with real parts: SQLite storage, the checker against a local
//! mock target, and the dispatcher posting to a local mock webhook.
//!
//! These use real time, because network I/O and Tokio's paused clock do not
//! mix. The clock starts just before each monitor's first slot, so the first
//! check runs at once instead of up to an interval later.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use uptimefish_checker::{Checker, Config, Network};
use uptimefish_core::schedule::first_due;
use uptimefish_core::{
    Check, CheckResult, Failure, HeartbeatCheck, HttpCheck, Incident, Interval, LocationId,
    Monitor, MonitorId, MonitorState, Outcome, Status, Timestamp,
};
use uptimefish_engine::{
    CancellationToken, Clock, Engine, EngineConfig, EngineError, EngineHandle, MonotonicClock,
    SystemClock,
};
use uptimefish_notify::Dispatcher;
use uptimefish_storage::{
    AccountId, ChannelConfig, ChannelInput, IncidentRecord, Page, SqliteStore, Storage, TimeRange,
};
use url::Url;

/// A tiny HTTP server answering each request with the next scripted status,
/// then `fallback`, and keeping the request bodies.
#[derive(Clone)]
struct Mock {
    addr: SocketAddr,
    statuses: Arc<Mutex<VecDeque<u16>>>,
    fallback: Arc<Mutex<u16>>,
    bodies: Arc<Mutex<Vec<Value>>>,
}

impl Mock {
    async fn start(fallback: u16) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock = Self {
            addr: listener.local_addr().unwrap(),
            statuses: Arc::default(),
            fallback: Arc::new(Mutex::new(fallback)),
            bodies: Arc::default(),
        };
        let server = mock.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(server.clone().serve(stream));
            }
        });
        mock
    }

    fn url(&self, path: &str) -> Url {
        Url::parse(&format!("http://{}{path}", self.addr)).unwrap()
    }

    fn script(&self, statuses: &[u16]) {
        self.statuses.lock().unwrap().extend(statuses);
    }

    fn set(&self, status: u16) {
        *self.fallback.lock().unwrap() = status;
    }

    fn bodies(&self) -> Vec<Value> {
        self.bodies.lock().unwrap().clone()
    }

    async fn serve(self, mut stream: tokio::net::TcpStream) {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            let Ok(n) = stream.read(&mut chunk).await else {
                return;
            };
            if n == 0 {
                return;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i + 4;
            }
        };
        let head = String::from_utf8_lossy(&buf[..header_end]).to_ascii_lowercase();
        let length = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length:"))
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(0);
        while buf.len() < header_end + length {
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
        if length > 0
            && let Ok(body) = serde_json::from_slice(&buf[header_end..header_end + length])
        {
            self.bodies.lock().unwrap().push(body);
        }
        let status = self
            .statuses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(*self.fallback.lock().unwrap());
        let response =
            format!("HTTP/1.1 {status} X\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok");
        let _ = stream.write_all(response.as_bytes()).await;
        let _ = stream.shutdown().await;
    }
}

struct Setup {
    store: Arc<SqliteStore>,
    account: AccountId,
}

impl Setup {
    async fn new() -> Self {
        let store = Arc::new(SqliteStore::open_in_memory().await.unwrap());
        let account = store
            .ensure_default_account(SystemClock.now())
            .await
            .unwrap()
            .id;
        Self { store, account }
    }

    async fn monitor(&self, check: Check, threshold: u32, created_at: Timestamp) -> MonitorId {
        let monitor = Monitor {
            id: MonitorId(0),
            name: "shop".into(),
            check,
            interval: Interval::MIN,
            timeout: Duration::from_secs(5),
            failure_threshold: NonZeroU32::new(threshold).unwrap(),
            paused: false,
        };
        let record = self
            .store
            .create_monitor(self.account, &monitor, None, created_at)
            .await
            .unwrap();
        record.monitor.id
    }

    async fn webhooks(&self, monitor: MonitorId, hooks: &[Url]) {
        let mut ids = Vec::new();
        for url in hooks {
            let input = ChannelInput {
                name: "hook".into(),
                kind: "webhook".into(),
                config: ChannelConfig::new(json!({"kind": "webhook", "url": url})),
                enabled: true,
            };
            let channel = self
                .store
                .create_channel(self.account, &input, SystemClock.now())
                .await
                .unwrap();
            ids.push(channel.id);
        }
        self.store
            .set_monitor_channels(self.account, monitor, &ids)
            .await
            .unwrap();
    }

    /// Starts an engine whose clock begins just before `monitor`'s first slot.
    fn start(&self, monitor: MonitorId) -> Running {
        let slot = first_due(monitor, Interval::MIN, SystemClock.now());
        let start = Timestamp::from_unix_millis(slot.as_unix_millis() - 200);
        self.start_at(MonotonicClock::starting_at(start))
    }

    fn start_at(&self, clock: MonotonicClock) -> Running {
        self.start_with(clock, |_| {})
    }

    /// [`Setup::start_at`], with the settings changed by `configure`.
    fn start_with(
        &self,
        clock: MonotonicClock,
        configure: impl FnOnce(&mut EngineConfig),
    ) -> Running {
        let mut config = EngineConfig::new(LocationId(1));
        config.retry.initial_backoff = Duration::from_millis(100);
        config.shutdown_grace = Duration::from_secs(5);
        configure(&mut config);
        let checker = Checker::new(Config::new(LocationId(1), Network::Any)).unwrap();
        let dispatcher =
            Arc::new(Dispatcher::new(Network::Any, Duration::from_secs(5), None).unwrap());
        let engine = Engine::new(
            config,
            self.store.clone(),
            checker,
            dispatcher,
            Arc::new(clock),
        )
        .unwrap();
        let handle = engine.handle();
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(engine.run(shutdown.clone()));
        Running {
            handle,
            shutdown,
            task,
        }
    }

    async fn incidents(&self, monitor: MonitorId) -> Vec<IncidentRecord> {
        self.store
            .monitor_incidents(self.account, monitor, Page::first(100))
            .await
            .unwrap()
    }

    /// (ok, error code) for every delivery, oldest first.
    async fn deliveries(&self) -> Vec<(bool, Option<String>)> {
        let mut log = self
            .store
            .deliveries(self.account, Page::first(100))
            .await
            .unwrap();
        log.reverse();
        log.into_iter().map(|d| (d.ok, d.error_code)).collect()
    }
}

struct Running {
    handle: EngineHandle,
    shutdown: CancellationToken,
    task: JoinHandle<Result<(), EngineError>>,
}

impl Running {
    async fn stop(self) {
        self.shutdown.cancel();
        self.task.await.unwrap().unwrap();
    }
}

/// Waits up to ten seconds for `condition`.
async fn eventually<F, Fut>(what: &str, mut condition: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    for _ in 0..500 {
        if condition().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for {what}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_http_outage_opens_an_incident_and_retries_the_webhook() {
    let target = Mock::start(503).await;
    let flaky = Mock::start(200).await;
    flaky.script(&[500]);
    let rejects = Mock::start(400).await;
    let setup = Setup::new().await;
    let check = Check::Http(HttpCheck::get(target.url("/health")));
    let id = setup.monitor(check, 1, SystemClock.now()).await;
    setup
        .webhooks(id, &[flaky.url("/hook"), rejects.url("/hook")])
        .await;
    let engine = setup.start(id);

    eventually("two attempts at the flaky webhook", || async {
        flaky.bodies().len() == 2
    })
    .await;
    let incidents = setup.incidents(id).await;
    assert_eq!(incidents.len(), 1);
    assert!(incidents[0].incident.is_open());
    assert_eq!(incidents[0].incident.cause, Failure::Status { code: 503 });
    let body = &flaky.bodies()[1];
    assert_eq!(body["event"], "monitor_down");
    assert_eq!(body["monitor"]["id"], id.get());
    assert_eq!(body["failure"]["code"], 503);

    // The 400 is permanent: one attempt only.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(rejects.bodies().len(), 1);
    let mut log = setup.deliveries().await;
    log.sort();
    assert_eq!(
        log,
        vec![
            (false, Some("http_rejected".into())),
            (false, Some("http_unavailable".into())),
            (true, None),
        ]
    );
    let stats = engine.handle.stats();
    assert_eq!(stats.monitors_scheduled, 1);
    assert_eq!(stats.notifications_sent, 1);
    assert_eq!(stats.notification_failures, 1);
    engine.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restarted_engine_does_not_reopen_or_realert() {
    let target = Mock::start(503).await;
    let hook = Mock::start(200).await;
    let setup = Setup::new().await;
    let check = Check::Http(HttpCheck::get(target.url("/")));
    let id = setup.monitor(check, 1, SystemClock.now()).await;
    setup.webhooks(id, &[hook.url("/hook")]).await;

    let first = setup.start(id);
    eventually("the down alert", || async { hook.bodies().len() == 1 }).await;
    first.stop().await;
    let states = setup.store.states().await.unwrap();
    assert_eq!(states.len(), 1);
    assert!(states[0].1.outage_since.is_some());

    // The second engine checks again, still failing.
    let second = setup.start(id);
    eventually("a check by the second engine", || async {
        second.handle.stats().checks_completed == 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(setup.incidents(id).await.len(), 1);
    assert_eq!(hook.bodies().len(), 1);
    second.stop().await;

    // Recovery on a third run closes the one incident.
    target.set(200);
    let third = setup.start(id);
    eventually("the recovery alert", || async { hook.bodies().len() == 2 }).await;
    assert_eq!(hook.bodies()[1]["event"], "monitor_recovered");
    let incidents = setup.incidents(id).await;
    assert_eq!(incidents.len(), 1);
    assert!(!incidents[0].incident.is_open());
    third.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_overdue_heartbeat_goes_down_and_a_ping_recovers_it() {
    let hook = Mock::start(200).await;
    let setup = Setup::new().await;
    let check = Check::Heartbeat(HeartbeatCheck {
        grace: Duration::ZERO,
    });
    // Created a full interval ago and never pinged: already overdue.
    let created = Timestamp::from_unix_millis(SystemClock.now().as_unix_millis() - 25_000);
    let id = setup.monitor(check, 1, created).await;
    setup.webhooks(id, &[hook.url("/hook")]).await;
    // Real time, so the ping below lines up with the engine's clock.
    let engine = setup.start_at(MonotonicClock::new());

    eventually("the down alert", || async { hook.bodies().len() == 1 }).await;
    assert_eq!(hook.bodies()[0]["event"], "monitor_down");
    assert_eq!(hook.bodies()[0]["failure"]["kind"], "heartbeat_overdue");
    assert_eq!(
        setup.incidents(id).await[0].incident.cause,
        Failure::HeartbeatOverdue
    );
    assert!(setup.incidents(id).await[0].incident.is_open());

    // The API stores the ping, then tells the engine.
    let at = SystemClock.now();
    setup.store.record_ping(id, at).await.unwrap();
    engine.handle.heartbeat(id, at);
    eventually("the recovery alert", || async { hook.bodies().len() == 2 }).await;
    assert_eq!(hook.bodies()[1]["event"], "monitor_recovered");
    assert!(!setup.incidents(id).await[0].incident.is_open());
    engine.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_replays_only_pings_newer_than_the_last_miss() {
    let hook = Mock::start(200).await;
    let setup = Setup::new().await;
    let check = Check::Heartbeat(HeartbeatCheck {
        grace: Duration::ZERO,
    });
    let created = Timestamp::from_unix_millis(SystemClock.now().as_unix_millis() - 25_000);
    let id = setup.monitor(check, 2, created).await;
    setup.webhooks(id, &[hook.url("/hook")]).await;
    let failures = || async {
        let states = setup.store.states().await.unwrap();
        states
            .into_iter()
            .find_map(|(monitor, state)| (monitor == id).then_some(state.consecutive_failures))
    };

    // Overdue at once: one miss of two, no alert.
    let engine = setup.start_at(MonotonicClock::new());
    eventually("the first miss", || async { failures().await == Some(1) }).await;
    engine.stop().await;
    assert!(hook.bodies().is_empty());

    // A ping from before that miss is no reason to clear it, so the next
    // miss, an interval after it, takes the monitor down. The restart does
    // not count the first miss again, so the engine's clock starts an
    // interval ahead rather than the test waiting for it.
    let ahead = || {
        let interval = i64::try_from(Interval::MIN.duration().as_millis()).unwrap();
        Timestamp::from_unix_millis(SystemClock.now().as_unix_millis() + interval)
    };
    let old = Timestamp::from_unix_millis(created.as_unix_millis() + 1_000);
    setup.store.record_ping(id, old).await.unwrap();
    let engine = setup.start_at(MonotonicClock::starting_at(ahead()));
    eventually("the down alert", || async { hook.bodies().len() == 1 }).await;
    assert_eq!(hook.bodies()[0]["event"], "monitor_down");
    engine.stop().await;

    // A ping stored after it, but never reported, recovers on restart.
    let later = ahead();
    setup.store.record_ping(id, later).await.unwrap();
    let engine = setup.start_at(MonotonicClock::starting_at(later));
    eventually("the recovery alert", || async { hook.bodies().len() == 2 }).await;
    assert_eq!(hook.bodies()[1]["event"], "monitor_recovered");
    assert!(!setup.incidents(id).await[0].incident.is_open());
    engine.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreported_ping_does_not_outlast_a_later_pruned_miss() {
    let hook = Mock::start(200).await;
    let setup = Setup::new().await;
    let check = Check::Heartbeat(HeartbeatCheck {
        grace: Duration::ZERO,
    });
    let now = SystemClock.now().as_unix_millis();
    let at = Timestamp::from_unix_millis;
    // Never pinged, so its next deadline is an interval after creation,
    // two seconds from now.
    let created = at(now - 18_000);
    let id = setup.monitor(check, 1, created).await;
    setup.webhooks(id, &[hook.url("/hook")]).await;
    // Down since ten seconds ago, with its incident open.
    let down_at = at(now - 10_000);
    let mut down = MonitorState::new();
    let overdue = Outcome::Down {
        failure: Failure::HeartbeatOverdue,
    };
    down.observe(&overdue, down_at, NonZeroU32::MIN);
    let incident = Incident {
        monitor: id,
        started_at: down_at,
        resolved_at: None,
        cause: Failure::HeartbeatOverdue,
    };
    setup
        .store
        .open_incident(&incident, &down, None)
        .await
        .unwrap();
    let last_failure = || async {
        let states = setup.store.states().await.unwrap();
        states
            .into_iter()
            .find_map(|(monitor, state)| (monitor == id).then_some(state.last_failure_at))
            .flatten()
    };

    // The API stores a ping after the outage began, but its report to the
    // engine is lost, and so is the deadline's read of it, so a miss after
    // the ping is stored with the state that counts it.
    let ping = at(now - 5_000);
    setup.store.record_ping(id, ping).await.unwrap();
    let missed_at = at(now - 1_000);
    down.observe(&overdue, missed_at, NonZeroU32::MIN);
    let miss = CheckResult {
        monitor: id,
        location: LocationId(1),
        started_at: missed_at,
        elapsed: Duration::ZERO,
        outcome: overdue,
        tls_days_remaining: None,
    };
    setup.store.record_observation(&miss, &down).await.unwrap();
    assert!(last_failure().await > Some(ping));

    // Retention prunes that miss's result.
    let everything = TimeRange::new(at(0), at(i64::MAX));
    setup.store.prune_results(at(i64::MAX)).await.unwrap();
    let left = setup
        .store
        .results(setup.account, id, everything, Page::first(10))
        .await
        .unwrap();
    assert!(left.is_empty());

    // On the engine's start, the saved state alone keeps the older ping
    // from ending the outage.
    let engine = setup.start_at(MonotonicClock::new());
    tokio::time::sleep(Duration::from_millis(300)).await;
    let incidents = setup.incidents(id).await;
    assert_eq!(incidents.len(), 1);
    assert!(incidents[0].incident.is_open());
    let states = setup.store.states().await.unwrap();
    assert_eq!(states[0].1.status, Status::Down);
    assert!(hook.bodies().is_empty());
    engine.stop().await;
}

/// A ping stored without a report to the engine, as by the other node's
/// API, is read at the deadline from the database and moves it, so the
/// monitor does not go down.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_ping_stored_without_a_report_is_read_at_the_deadline() {
    let hook = Mock::start(200).await;
    let setup = Setup::new().await;
    let check = Check::Heartbeat(HeartbeatCheck {
        grace: Duration::ZERO,
    });
    let now = SystemClock.now().as_unix_millis();
    // Never pinged, so its deadline is an interval after creation, two
    // seconds from now.
    let created = Timestamp::from_unix_millis(now - 18_000);
    let id = setup.monitor(check, 1, created).await;
    setup.webhooks(id, &[hook.url("/hook")]).await;
    let engine = setup.start_at(MonotonicClock::new());
    eventually("the monitor to load", || async {
        engine.handle.stats().monitors_scheduled == 1
    })
    .await;
    setup
        .store
        .record_ping(id, SystemClock.now())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(setup.incidents(id).await.is_empty());
    let everything = TimeRange::new(
        Timestamp::from_unix_millis(0),
        Timestamp::from_unix_millis(i64::MAX),
    );
    let results = setup
        .store
        .results(setup.account, id, everything, Page::first(10))
        .await
        .unwrap();
    assert!(results.is_empty(), "{results:?}");
    assert!(hook.bodies().is_empty());
    engine.stop().await;
}

fn heartbeat() -> Check {
    Check::Heartbeat(HeartbeatCheck {
        grace: Duration::ZERO,
    })
}

/// Waits until the engine schedules checks, then a little longer, for
/// whatever it does as it loads its monitors.
async fn loaded(engine: &Running) {
    eventually("the engine to start", || async {
        engine.handle.scheduling()
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
}

/// Regression for #87, through real storage: a monitor created an hour
/// and a second ago failed an HTTP check at 3,599 s, then became a
/// one-hour heartbeat monitor while no engine ran. Storage started its
/// state over with the change, and the engine reads the two together, so
/// the deadline due at 3,600 s is counted at once instead of at 7,199 s.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_switch_to_heartbeat_while_stopped_does_not_postpone_the_deadline() {
    let hook = Mock::start(200).await;
    let setup = Setup::new().await;
    let at = |secs: i64| {
        Timestamp::from_unix_millis(SystemClock.now().as_unix_millis() + (secs - 3_601) * 1_000)
    };
    let id = setup
        .monitor(Check::Http(HttpCheck::get(hook.url("/health"))), 1, at(0))
        .await;
    setup.webhooks(id, &[hook.url("/hook")]).await;
    let mut state = MonitorState::new();
    let threshold = NonZeroU32::new(2).unwrap();
    state.observe(&Outcome::Up { status: Some(200) }, at(1), threshold);
    state.observe(
        &Outcome::Down {
            failure: Failure::Timeout,
        },
        at(3_599),
        threshold,
    );
    setup.store.save_state(id, &state).await.unwrap();
    let mut monitor = setup
        .store
        .monitor(setup.account, id)
        .await
        .unwrap()
        .monitor;
    monitor.check = heartbeat();
    monitor.interval = Interval::from_secs(3_600).unwrap();
    setup
        .store
        .update_monitor(setup.account, &monitor, at(3_600))
        .await
        .unwrap();

    let engine = setup.start_at(MonotonicClock::new());
    eventually("the down alert", || async { hook.bodies().len() == 1 }).await;
    assert_eq!(hook.bodies()[0]["failure"]["kind"], "heartbeat_overdue");
    engine.stop().await;
}

/// Regression for #87's review: a heartbeat monitor down, pinged while no
/// engine ran, then changed to an HTTP check and back. The ping was for
/// the heartbeat before the changes and is forgotten with them, so the
/// engine does not replay it and close the incident: only a new ping does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_ping_from_before_a_change_of_kind_recovers_nothing() {
    let hook = Mock::start(200).await;
    let setup = Setup::new().await;
    let created = Timestamp::from_unix_millis(SystemClock.now().as_unix_millis() - 5_000);
    let id = setup.monitor(heartbeat(), 1, created).await;
    setup.webhooks(id, &[hook.url("/hook")]).await;
    let down = Timestamp::from_unix_millis(created.as_unix_millis() + 1_000);
    let mut state = MonitorState::new();
    state.observe(
        &Outcome::Down {
            failure: Failure::HeartbeatOverdue,
        },
        down,
        NonZeroU32::MIN,
    );
    setup
        .store
        .open_incident(
            &Incident {
                monitor: id,
                started_at: down,
                resolved_at: None,
                cause: Failure::HeartbeatOverdue,
            },
            &state,
            None,
        )
        .await
        .unwrap();
    let pinged = Timestamp::from_unix_millis(created.as_unix_millis() + 2_000);
    setup.store.record_ping(id, pinged).await.unwrap();
    let mut monitor = setup
        .store
        .monitor(setup.account, id)
        .await
        .unwrap()
        .monitor;
    for check in [
        Check::Http(HttpCheck::get(hook.url("/health"))),
        heartbeat(),
    ] {
        monitor.check = check;
        setup
            .store
            .update_monitor(setup.account, &monitor, SystemClock.now())
            .await
            .unwrap();
    }

    let engine = setup.start_at(MonotonicClock::new());
    loaded(&engine).await;
    assert!(setup.incidents(id).await[0].incident.is_open());
    assert!(hook.bodies().is_empty());

    let at = SystemClock.now();
    setup.store.record_ping(id, at).await.unwrap();
    engine.handle.heartbeat(id, at);
    eventually("the recovery alert", || async { hook.bodies().len() == 1 }).await;
    assert_eq!(hook.bodies()[0]["event"], "monitor_recovered");
    assert!(!setup.incidents(id).await[0].incident.is_open());
    engine.stop().await;
}

/// Through real storage: a monitor created, paused, resumed and deleted
/// directly in the database, as through the other node's API, with no
/// report to the engine, is started, paused, resumed and stopped by the
/// engine's reconcile.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn changes_stored_through_another_node_reach_a_running_engine() {
    let setup = Setup::new().await;
    let engine = setup.start_with(MonotonicClock::new(), |config| {
        config.monitor_resync = Duration::from_millis(200);
    });
    loaded(&engine).await;
    let scheduled = || engine.handle.stats().monitors_scheduled;
    assert_eq!(scheduled(), 0);

    let id = setup.monitor(heartbeat(), 1, SystemClock.now()).await;
    eventually("the new monitor to be scheduled", || async {
        scheduled() == 1
    })
    .await;

    let mut monitor = setup
        .store
        .monitor(setup.account, id)
        .await
        .unwrap()
        .monitor;
    monitor.paused = true;
    setup
        .store
        .update_monitor(setup.account, &monitor, SystemClock.now())
        .await
        .unwrap();
    eventually("the pause to be saved", || async {
        let states = setup.store.account_states(setup.account).await.unwrap();
        scheduled() == 0
            && states
                .iter()
                .any(|(m, s)| *m == id && s.status == Status::Paused)
    })
    .await;

    monitor.paused = false;
    setup
        .store
        .update_monitor(setup.account, &monitor, SystemClock.now())
        .await
        .unwrap();
    eventually("the monitor to resume", || async { scheduled() == 1 }).await;

    setup.store.delete_monitor(setup.account, id).await.unwrap();
    eventually("the monitor to stop", || async { scheduled() == 0 }).await;
    engine.stop().await;
}
