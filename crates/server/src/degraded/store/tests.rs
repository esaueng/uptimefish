use super::*;
use std::num::NonZeroU32;
use std::time::Duration;
use uptimefish_core::{
    Failure, HeartbeatCheck, Interval, Monitor, Outcome, Status, TcpCheck, schedule::first_due,
};
use uptimefish_engine::CancellationToken;
use uptimefish_notify::{ChannelConfig, DeliveryError, Event, EventKind, OutgoingEmail};
use uptimefish_spool::{Header, Limits, Session, Spool, Standby, SystemDisk};
use uptimefish_storage::{ChannelId, ChannelInput, DeliveryKey, Page, SqliteStore, TokenHash};

const AT: Timestamp = Timestamp::from_unix_millis(1_000_000);

struct Fixed(Timestamp);
impl Clock for Fixed {
    fn now(&self) -> Timestamp {
        self.0
    }
}

struct Scene {
    _tmp: tempfile::TempDir,
    db: Arc<dyn Storage>,
    account: AccountId,
    id: MonitorId,
    spool: Spool,
    header: Header,
}

impl Scene {
    async fn new() -> Self {
        Self::seed(Arc::new(SqliteStore::open_in_memory().await.unwrap())).await
    }

    async fn seed(db: Arc<dyn Storage>) -> Self {
        let account = db.ensure_default_account(AT).await.unwrap().id;
        let monitor = Monitor {
            id: MonitorId(0),
            name: "site".into(),
            check: Check::Tcp(TcpCheck {
                host: "example.com".into(),
                port: 443,
            }),
            interval: Interval::MIN,
            timeout: Duration::from_secs(5),
            failure_threshold: NonZeroU32::MIN,
            paused: false,
        };
        let id = db
            .create_monitor(account, &monitor, None, AT)
            .await
            .unwrap()
            .monitor
            .id;
        db.create_monitor(
            account,
            &Monitor {
                check: Check::Heartbeat(HeartbeatCheck {
                    grace: Duration::ZERO,
                }),
                name: "ping".into(),
                ..monitor
            },
            Some(&TokenHash::of("test")),
            AT,
        )
        .await
        .unwrap();
        let channel = db
            .create_channel(
                account,
                &ChannelInput {
                    name: "hook".into(),
                    kind: "webhook".into(),
                    config: uptimefish_storage::ChannelConfig::new(
                        serde_json::json!({"kind":"webhook","url":"https://example.com/hook"}),
                    ),
                    enabled: true,
                },
                AT,
            )
            .await
            .unwrap();
        db.set_monitor_channels(account, id, &[channel.id])
            .await
            .unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let spool = Spool::open(tmp.path().join("spool")).unwrap();
        let header = Header::new(
            "b",
            Some(7),
            AT,
            "test",
            "abcd",
            Standby {
                replay_lsn: "0/10".into(),
                replay_at: AT,
            },
        )
        .unwrap();
        Self {
            _tmp: tmp,
            db,
            account,
            id,
            spool,
            header,
        }
    }

    async fn load(&self, restart: bool) -> JournalStore {
        self.load_with_limit(restart, Limits::default().transitions_max_bytes)
            .await
    }

    async fn load_with_limit(&self, restart: bool, transitions_max_bytes: u64) -> JournalStore {
        let limits = Limits {
            transitions_max_bytes,
            max_result_bytes: 0,
            ..Limits::default()
        };
        let writer = if restart {
            self.spool.reopen(&self.header.session, limits, SystemDisk)
        } else {
            self.spool.create(&self.header, limits, SystemDisk)
        }
        .unwrap();
        self.load_writer(writer).await
    }

    async fn load_writer(&self, writer: Writer) -> JournalStore {
        let rows = self
            .db
            .monitor_outbox(self.id, Page::first(20))
            .await
            .unwrap();
        JournalStore::load(
            self.db.clone(),
            writer,
            Arc::new(Fixed(first_due(self.id, Interval::MIN, AT))),
            None,
            rows,
        )
        .await
        .unwrap()
    }

    fn incident(&self) -> Incident {
        Incident {
            monitor: self.id,
            started_at: AT,
            resolved_at: None,
            cause: Failure::Timeout,
        }
    }

    fn down(&self) -> MonitorState {
        MonitorState {
            status: Status::Down,
            since: Some(AT),
            outage_since: Some(AT),
            last_failure_at: Some(AT),
            consecutive_failures: 1,
        }
    }

    fn draft(&self) -> NewOutbox {
        NewOutbox {
            monitor_name: "site".into(),
            monitor_target: "example.com".into(),
            down_since: AT,
            created_at: AT,
            raised_epoch: Some(7),
            owner: SenderId::new("b").unwrap(),
            claim: ClaimToken::new("raise").unwrap(),
        }
    }
}

struct Timeout;
#[async_trait]
impl Probe for Timeout {
    fn can_run(&self, _: &Check) -> bool {
        true
    }
    async fn check(&self, m: &Monitor, started_at: Timestamp) -> CheckResult {
        assert!(matches!(m.check, Check::Tcp(_)));
        CheckResult {
            monitor: m.id,
            location: LocationId(2),
            started_at,
            elapsed: Duration::ZERO,
            outcome: Outcome::Down {
                failure: Failure::Timeout,
            },
            tls_days_remaining: None,
        }
    }
}

struct Sink(std::path::PathBuf, tokio::sync::Notify);
#[async_trait]
impl Notifier for Sink {
    async fn send(&self, _: u64, _: &ChannelConfig, event: &Event) -> Result<(), DeliveryError> {
        assert!(matches!(event.kind, EventKind::Down { .. }));
        let session = Session::open(&self.0).unwrap();
        let snapshot = Recovery::read(&session, AT).unwrap();
        assert_eq!(snapshot.open.len(), 1);
        assert_eq!(snapshot.pending.len(), 1);
        self.1.notify_one();
        Ok(())
    }
    fn email_configured(&self) -> bool {
        false
    }
    async fn send_email(&self, _: u64, _: &OutgoingEmail) -> Result<(), DeliveryError> {
        panic!()
    }
}

#[tokio::test]
async fn engine_dispatches_from_disk_and_never_writes_the_standby() {
    exercise_engine(&Scene::new().await, None).await;
}

#[tokio::test]
async fn refused_results_leave_incidents_and_alerts_intact() {
    use uptimefish_spool::DropReason;
    for reason in [DropReason::ResultCap, DropReason::FreeSpace] {
        exercise_engine(&Scene::new().await, Some(reason)).await;
    }
}

struct TestSpace(u64);
impl uptimefish_spool::DiskSpace for TestSpace {
    fn space(&self, _: &std::path::Path) -> std::io::Result<uptimefish_spool::Space> {
        Ok(uptimefish_spool::Space {
            available: self.0,
            total: 32 << 30,
        })
    }
}

async fn exercise_engine(scene: &Scene, refused: Option<uptimefish_spool::DropReason>) {
    let before = scene.db.account_states(scene.account).await.unwrap();
    use uptimefish_spool::DropReason;
    let mut config = crate::config::SpoolConfig::default();
    if refused == Some(DropReason::ResultCap) {
        config.max_result_bytes = 0;
    }
    let available = config.min_free_bytes - u64::from(refused == Some(DropReason::FreeSpace));
    let writer = scene
        .spool
        .create(&scene.header, config.limits(), TestSpace(available))
        .unwrap();
    let store = Arc::new(scene.load_writer(writer).await);
    let sink = Arc::new(Sink(
        store.writer.dir().to_owned(),
        tokio::sync::Notify::new(),
    ));
    let mut config = EngineConfig::new(LocationId(2));
    config.agents_enabled = true;
    let engine = store
        .engine(config, Arc::new(Timeout), sink.clone())
        .unwrap();
    let handle = engine.handle();
    let stop = CancellationToken::new();
    let run = tokio::spawn(engine.run(stop.clone()));
    tokio::time::timeout(Duration::from_secs(5), sink.1.notified())
        .await
        .unwrap();
    assert_eq!(handle.stats().monitors_scheduled, 1);
    stop.cancel();
    run.await.unwrap().unwrap();
    Arc::into_inner(store).unwrap().seal().await.unwrap();
    let session = scene.spool.read(&scene.header.session).unwrap();
    let snapshot = Recovery::read(&session, AT).unwrap();
    assert_eq!(snapshot.open.len(), 1);
    assert!(snapshot.pending.is_empty());
    assert_eq!(snapshot.deliveries.len(), 1);
    let results = session
        .results()
        .unwrap()
        .collect::<std::result::Result<Vec<_>, _>>()
        .unwrap();
    let drops = session
        .transitions()
        .unwrap()
        .filter_map(|r| match r.unwrap().body {
            Body::ResultsDropped { reason, count, .. } => Some((reason, count)),
            _ => None,
        })
        .collect::<Vec<_>>();
    if let Some(reason) = refused {
        assert!(results.is_empty());
        assert_eq!(drops, [(reason, 1)]);
    } else {
        assert!(drops.is_empty());
        assert_eq!(results.len(), 1);
        let entry = &results[0];
        assert_eq!((entry.segment, entry.offset), (1, 0));
        assert_eq!(entry.result.monitor, scene.id);
        assert_eq!(entry.result.location, LocationId(2));
        assert_eq!(
            entry.result.outcome,
            Outcome::Down {
                failure: Failure::Timeout
            }
        );
    }
    assert_eq!(
        scene.db.account_states(scene.account).await.unwrap(),
        before
    );
    assert!(
        scene
            .db
            .open_incident_for(scene.account, scene.id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        scene
            .db
            .monitor_outbox(scene.id, Page::first(1))
            .await
            .unwrap()
            .is_empty()
    );
    assert!(scene.db.newest_result_at(scene.id).await.unwrap().is_none());
}

struct Gate {
    armed: Arc<std::sync::atomic::AtomicBool>,
    initial: std::cell::Cell<bool>,
    entered: std::cell::Cell<Option<tokio::sync::oneshot::Sender<()>>>,
    release: std::sync::mpsc::Receiver<()>,
}
impl uptimefish_spool::DiskSpace for Gate {
    fn space(&self, dir: &std::path::Path) -> std::io::Result<uptimefish_spool::Space> {
        if self.initial.replace(false) || !self.armed.load(std::sync::atomic::Ordering::Acquire) {
            return SystemDisk.space(dir);
        } else if let Some(entered) = self.entered.take() {
            let _ = entered.send(());
            let _ = self.release.recv();
        }
        SystemDisk.space(dir)
    }
}

#[tokio::test]
async fn refusal_waits_for_the_writer_before_reporting_progress() {
    let scene = Scene::new().await;
    let (entered, blocked) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer = scene
        .spool
        .create(
            &scene.header,
            Limits::default(),
            Gate {
                armed: armed.clone(),
                initial: true.into(),
                entered: Some(entered).into(),
                release: wait,
            },
        )
        .unwrap();
    let store = scene.load_writer(writer).await;
    let (incident, row) = store
        .open_incident(&scene.incident(), &scene.down(), None, Some(&scene.draft()))
        .await
        .unwrap();
    let delivery = NewDelivery {
        account: scene.account,
        channel: Some(ChannelId(4)),
        incident: Some(incident.id),
        channel_kind: EMAIL_KIND.into(),
        event: "down".into(),
        at: AT,
        ok: false,
        error_code: Some("standby_email_limit".into()),
        key: DeliveryKey::random(),
        outbox: row,
        lease_epoch: Some(7),
        subscriber: None,
    };
    armed.store(true, std::sync::atomic::Ordering::Release);
    let barrier = store.writer.flush();
    blocked.await.unwrap();
    let mut save = Box::pin(store.record_delivery(&delivery));
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(save.as_mut().poll(&mut cx).is_pending());
    drop(save);
    let mut save = Box::pin(store.record_delivery(&delivery));
    let pending = save.as_mut().poll(&mut cx).is_pending();
    release.send(()).unwrap();
    assert!(pending);
    barrier.await.unwrap();
    save.await.unwrap();
    assert!(
        store
            .outbox_progress(row.unwrap())
            .await
            .unwrap()
            .channels
            .contains(&ChannelId(4))
    );
    assert_eq!(store.monthly_emails(scene.account, AT).await.unwrap(), 0);
    store.seal().await.unwrap();
    let session = scene.spool.read(&scene.header.session).unwrap();
    assert_eq!(
        session
            .transitions()
            .unwrap()
            .map(|r| r.unwrap())
            .filter(|r| matches!(r.body, Body::Delivery { .. }))
            .count(),
        1
    );
}

#[tokio::test]
async fn interrupted_delivery_reclaims_only_pending_recipients_and_preserves_monthly_count() {
    let scene = Scene::new().await;
    let store = scene.load(false).await;
    let draft = scene.draft();
    let (incident, row) = store
        .open_incident(&scene.incident(), &scene.down(), None, Some(&draft))
        .await
        .unwrap();
    let row = row.unwrap();
    assert!(matches!(
        store
            .open_incident(&scene.incident(), &scene.down(), None, Some(&draft))
            .await,
        Err(StorageError::Conflict(ConflictKind::OpenIncident))
    ));
    let delivery = NewDelivery {
        account: scene.account,
        channel: Some(ChannelId(3)),
        incident: Some(incident.id),
        channel_kind: EMAIL_KIND.into(),
        event: "down".into(),
        at: AT,
        ok: true,
        error_code: None,
        key: DeliveryKey::random(),
        outbox: Some(row),
        lease_epoch: Some(7),
        subscriber: None,
    };
    store.record_delivery(&delivery).await.unwrap();
    store.record_delivery(&delivery).await.unwrap();
    assert_eq!(store.monthly_emails(scene.account, AT).await.unwrap(), 1);
    store.writer.close().await.unwrap();
    let store = scene.load(true).await;
    let token = ClaimToken::new("take").unwrap();
    let claim = store
        .claim_outbox(&draft.owner, Some(8), &token, AT, 10)
        .await
        .unwrap();
    assert_eq!(claim.claimed.len(), 1);
    assert_eq!(claim.claimed[0].incident, Some(incident.id));
    let id = claim.claimed[0].id;
    assert_eq!(
        store.outbox_progress(id).await.unwrap().channels,
        [ChannelId(3)].into()
    );
    assert_eq!(store.monthly_emails(scene.account, AT).await.unwrap(), 1);
    assert_eq!(
        store
            .monthly_emails(scene.account, month_bounds(AT).1)
            .await
            .unwrap(),
        0
    );
    assert!(
        !store
            .fence_outbox(id, &draft.owner, &draft.claim, AT)
            .await
            .unwrap()
    );
    assert!(
        store
            .fence_outbox(id, &draft.owner, &token, AT)
            .await
            .unwrap()
    );
    assert!(
        store
            .outbox_sent(id, &draft.owner, &token, AT)
            .await
            .unwrap()
    );
    assert!(
        !store
            .fence_outbox(id, &draft.owner, &token, AT)
            .await
            .unwrap()
    );
    store.seal().await.unwrap();
}

#[tokio::test]
async fn resolving_a_standby_incident_suppresses_its_down_without_mutating_the_replica() {
    let scene = Scene::new().await;
    let draft = scene.draft();
    let (incident, _) = scene
        .db
        .open_incident(&scene.incident(), &scene.down(), Some(&draft))
        .await
        .unwrap();
    let store = scene.load(false).await;
    let up = MonitorState {
        status: Status::Up,
        since: Some(AT),
        ..MonitorState::new()
    };
    let (resolved, _) = store
        .resolve_incident(scene.id, AT, &up, None, Some(&draft))
        .await
        .unwrap();
    assert_eq!(resolved.unwrap().id, incident.id);
    store.writer.close().await.unwrap();
    let store = scene.load(true).await;
    let claim = store
        .claim_outbox(
            &draft.owner,
            Some(8),
            &ClaimToken::new("new").unwrap(),
            AT,
            1,
        )
        .await
        .unwrap();
    assert_eq!(claim.superseded.len(), 1);
    assert!(
        !claim.more_pending,
        "recovery must be taken before probes start"
    );
    assert_eq!(claim.claimed.len(), 1);
    assert!(matches!(
        claim.claimed[0].event,
        uptimefish_storage::OutboxEvent::Recovered { .. }
    ));
    assert_eq!(
        store.state(scene.account, scene.id).await.unwrap(),
        Some(up)
    );
    assert!(
        scene
            .db
            .incident(scene.account, incident.id)
            .await
            .unwrap()
            .incident
            .is_open()
    );
    store.seal().await.unwrap();
}

#[tokio::test]
async fn standby_claim_retries_keep_progress_and_completion_survives_a_restart() {
    let scene = Scene::new().await;
    let draft = scene.draft();
    let (incident, id) = scene
        .db
        .open_incident(&scene.incident(), &scene.down(), Some(&draft))
        .await
        .unwrap();
    let id = id.unwrap();
    let owner = SenderId::new("standby").unwrap();
    let token = ClaimToken::new("first").unwrap();
    let store = scene.load(false).await;
    let claim = store
        .claim_outbox(&owner, Some(8), &token, AT, 1)
        .await
        .unwrap();
    assert_eq!(claim.claimed[0].id, id);
    assert_eq!(
        store
            .claim_outbox(&owner, Some(8), &token, AT, 1)
            .await
            .unwrap(),
        claim
    );
    assert!(matches!(
        store.claim_outbox(&owner, Some(9), &token, AT, 1).await,
        Err(StorageError::Conflict(ConflictKind::ClaimToken))
    ));
    let delivery = NewDelivery {
        account: scene.account,
        channel: Some(ChannelId(1)),
        incident: Some(incident.id),
        channel_kind: EMAIL_KIND.into(),
        event: "down".into(),
        at: AT,
        ok: true,
        error_code: None,
        key: DeliveryKey::random(),
        outbox: Some(id),
        lease_epoch: Some(8),
        subscriber: None,
    };
    store.record_delivery(&delivery).await.unwrap();
    store.writer.close().await.unwrap();
    let mut store = scene.load(true).await;
    let token = ClaimToken::new("second").unwrap();
    let claim = store
        .claim_outbox(&owner, Some(9), &token, AT, 1)
        .await
        .unwrap();
    assert_eq!(claim.claimed[0].id, id);
    assert_eq!(store.monthly_emails(scene.account, AT).await.unwrap(), 1);
    assert_eq!(
        store.outbox_progress(id).await.unwrap().channels,
        [ChannelId(1)].into()
    );
    let offline = Arc::new(SqliteStore::open_in_memory().await.unwrap());
    offline.close().await;
    store.standby = offline;
    let store = Arc::new(store);
    let mut config = EngineConfig::new(LocationId(2));
    config.retry.max_attempts = 2;
    let sink = Arc::new(Sink(
        store.writer.dir().to_owned(),
        tokio::sync::Notify::new(),
    ));
    drop(store.engine(config, Arc::new(Timeout), sink).unwrap());
    assert!(matches!(
        store.outbox_progress(id).await,
        Err(StorageError::Backend(_))
    ));
    assert!(matches!(
        store.outbox_progress(id).await,
        Err(StorageError::Backend(_))
    ));
    assert_eq!(
        store.fallback_progress(id).await.channels,
        [ChannelId(1)].into()
    );
    assert!(store.outbox_sent(id, &owner, &token, AT).await.unwrap());
    Arc::into_inner(store)
        .unwrap()
        .writer
        .close()
        .await
        .unwrap();
    let store = scene.load(true).await;
    assert!(
        store
            .claim_outbox(&owner, Some(10), &token, AT, 1)
            .await
            .unwrap()
            .claimed
            .is_empty()
    );
    assert!(
        scene
            .db
            .monitor_outbox(scene.id, Page::first(1))
            .await
            .unwrap()[0]
            .sent_at
            .is_none()
    );
    store.seal().await.unwrap();
}

#[tokio::test]
async fn resync_hides_suspended_inputs_and_maintenance_cannot_claim_or_create_secrets() {
    let scene = Scene::new().await;
    let store = scene.load(false).await;
    let rows = scene.db.active_monitors().await.unwrap();
    let mut agent = rows
        .iter()
        .find(|r| r.monitor.id == scene.id)
        .unwrap()
        .clone();
    agent.location = Some(LocationId(1 << 32));
    assert!(!runnable(&agent));
    let ping = rows.iter().find(|r| r.monitor.id != scene.id).unwrap();
    assert!(
        store
            .monitor(Some(scene.account), ping.monitor.id)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(store.active_monitors_with_states().await.unwrap().len(), 1);
    assert!(
        !store
            .claim_maintenance_start(MaintenanceId(1), AT, AT)
            .await
            .unwrap()
    );
    assert!(matches!(
        store.server_secret(SUBSCRIBER_LINK_SECRET, &[1; 32]).await,
        Err(StorageError::NotFound)
    ));
    assert_eq!(
        scene
            .db
            .server_secret(SUBSCRIBER_LINK_SECRET, &[2; 32])
            .await
            .unwrap(),
        vec![2; 32]
    );
    assert!(matches!(
        store
            .open_incident(&scene.incident(), &scene.down(), agent.location, None)
            .await,
        Err(StorageError::Conflict(ConflictKind::NotAssigned))
    ));
    store.seal().await.unwrap();
}

#[tokio::test]
async fn engine_reads_from_a_physical_postgres_standby() {
    use uptimefish_storage::PostgresStore;
    let (Ok(primary), Ok(standby)) = (
        std::env::var("UPTIMEFISH_TEST_POSTGRES_URL"),
        std::env::var("UPTIMEFISH_TEST_STANDBY_URL"),
    ) else {
        return;
    };
    // Both schema statements interpolate only a fixed prefix and 32 hex digits.
    let schema = format!("journal_{}", Key::random().unwrap());
    let scoped = |url: &str| {
        let sep = if url.contains('?') { '&' } else { '?' };
        format!("{url}{sep}options[search_path]={schema}")
    };
    let db = sqlx::PgPool::connect(&primary).await.unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&db)
        .await
        .unwrap();
    let mut scene = Scene::seed(Arc::new(
        PostgresStore::connect(&scoped(&primary)).await.unwrap(),
    ))
    .await;
    let cluster = scene.db.spool_cluster_id().await.unwrap();
    scene.db.save_state(scene.id, &one_failure()).await.unwrap();
    let lsn: String = sqlx::query_scalar("SELECT pg_current_wal_insert_lsn()::text")
        .fetch_one(&db)
        .await
        .unwrap();
    let replica = sqlx::PgPool::connect(&standby).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !sqlx::query_scalar::<_, bool>(
            "SELECT pg_is_in_recovery() AND pg_last_wal_replay_lsn() >= $1::text::pg_lsn",
        )
        .bind(&lsn)
        .fetch_one(&replica)
        .await
        .unwrap()
        {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    scene.db = Arc::new(
        PostgresStore::connect_verified(&scoped(&standby))
            .await
            .unwrap(),
    );
    use crate::degraded::activation::{Gate, Replica};
    let root = scene._tmp.path().join("activation");
    let gate = Gate::default();
    let local = Replica::configure(
        &scoped(&standby),
        root.clone(),
        &gate,
        Limits::default(),
        None,
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!gate.pending());
    let cancelled = local.prepare(Some(6), Arc::new(Fixed(AT))).await.unwrap();
    assert!(
        cancelled
            .open(&gate, || false, || true)
            .await
            .unwrap()
            .is_none()
    );
    assert!(!gate.pending());
    drop(local);
    assert!(Spool::open(&root).unwrap().pending().unwrap().is_empty());
    let local = Replica::configure(
        &scoped(&standby),
        root.clone(),
        &gate,
        Limits::default(),
        None,
    )
    .await
    .unwrap()
    .unwrap();
    let store = local
        .load(Some(7), Arc::new(Fixed(AT)), &gate)
        .await
        .unwrap();
    assert!(gate.pending());
    let dir = store.writer.dir().to_owned();
    let session = Session::open(&dir).unwrap();
    assert_eq!(session.header().cluster_id, cluster);
    assert_eq!(session.header().base_states[&scene.id], one_failure());
    assert_eq!(session.header().suspended.len(), 1);
    store.writer.close().await.unwrap();
    drop(local);
    let gate = Gate::default();
    let local = Replica::configure(&scoped(&standby), root, &gate, Limits::default(), None)
        .await
        .unwrap()
        .unwrap();
    assert!(gate.pending());
    let store = local
        .load(Some(8), Arc::new(Fixed(AT)), &gate)
        .await
        .unwrap();
    assert_eq!(store.writer.dir(), dir);
    store.writer.close().await.unwrap();
    run_replica_until_handover(&scene, local.clone(), gate).await;
    assert!(Session::open(&dir).unwrap().is_sealed());
    assert!(
        local
            .load(Some(9), Arc::new(Fixed(AT)), &Gate::default())
            .await
            .is_err()
    );
    drop(local);
    let gate = Gate::default();
    let local = Replica::configure(
        &scoped(&standby),
        scene._tmp.path().join("interrupted"),
        &gate,
        Limits::default(),
        None,
    )
    .await
    .unwrap()
    .unwrap();
    let store = local
        .load(Some(10), Arc::new(Fixed(AT)), &gate)
        .await
        .unwrap();
    let dir = store.writer.dir().to_owned();
    store.writer.close().await.unwrap();
    let cancelled = local.prepare(Some(11), Arc::new(Fixed(AT))).await.unwrap();
    assert!(
        cancelled
            .open(&gate, || false, || true)
            .await
            .unwrap()
            .is_none()
    );
    assert!(gate.pending());
    assert!(Session::open(&dir).unwrap().is_sealed());
    drop(local);
    exercise_engine(&scene, None).await;
    assert!(scene.db.replay_target().await.is_err());
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&scoped(&primary))
        .await
        .unwrap();
    let target = Arc::new(
        PostgresStore::from_pool_verified(pool.clone())
            .await
            .unwrap(),
    );
    let gate = Gate::default();
    let local = Replica::configure(
        &scoped(&standby),
        scene._tmp.path().join("drill"),
        &gate,
        Limits {
            min_free_bytes: 0,
            min_free_percent: 0,
            ..Limits::default()
        },
        None,
    )
    .await
    .unwrap()
    .unwrap();
    // Hold the only primary connection through the first notification.
    let held = pool.acquire().await.unwrap();
    drill(&scene, local, gate, target, Some(held)).await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&db)
        .await
        .unwrap();
}

#[tokio::test]
async fn deleted_incident_does_not_block_startup_or_send_a_stale_alert() {
    let scene = Scene::new().await;
    let draft = scene.draft();
    scene
        .db
        .open_incident(&scene.incident(), &scene.down(), Some(&draft))
        .await
        .unwrap();
    let rows = scene
        .db
        .monitor_outbox(scene.id, Page::first(10))
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    let mut other = scene
        .db
        .monitor(scene.account, scene.id)
        .await
        .unwrap()
        .monitor;
    other.name = "other".into();
    let other = scene
        .db
        .create_monitor(scene.account, &other, None, AT)
        .await
        .unwrap();
    scene
        .db
        .delete_monitor(scene.account, scene.id)
        .await
        .unwrap();
    let writer = scene
        .spool
        .create(&scene.header, Limits::default(), SystemDisk)
        .unwrap();
    let store = JournalStore::load(scene.db.clone(), writer, Arc::new(Fixed(AT)), None, rows)
        .await
        .unwrap();
    let active = store.active_monitors_with_states().await.unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].0.monitor.id, other.monitor.id);
    assert!(
        store
            .claim_outbox(&draft.owner, Some(8), &draft.claim, AT, 1)
            .await
            .unwrap()
            .claimed
            .is_empty()
    );
    store.seal().await.unwrap();
}

#[tokio::test]
async fn unpause_on_resync_imports_the_standby_incident_once() {
    let scene = Scene::new().await;
    let (incident, _) = scene
        .db
        .open_incident(&scene.incident(), &scene.down(), None)
        .await
        .unwrap();
    scene
        .db
        .set_monitors_paused(scene.account, &[scene.id], true, AT)
        .await
        .unwrap();
    let store = scene.load(false).await;
    assert!(
        store
            .active_monitors_with_states()
            .await
            .unwrap()
            .is_empty()
    );
    scene
        .db
        .set_monitors_paused(scene.account, &[scene.id], false, AT)
        .await
        .unwrap();
    let rows = store.active_monitors_with_states().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0.monitor.id, scene.id);
    assert!(store.monitor(None, scene.id).await.unwrap().is_some());
    let up = MonitorState {
        status: Status::Up,
        since: Some(AT),
        ..MonitorState::new()
    };
    let (resolved, _) = store
        .resolve_incident(scene.id, AT, &up, None, None)
        .await
        .unwrap();
    assert_eq!(resolved.unwrap().id, incident.id);
    assert_eq!(
        store.active_monitors_with_states().await.unwrap()[0].1,
        Some(up)
    );
    assert!(
        store
            .resolve_incident(scene.id, AT, &up, None, None)
            .await
            .unwrap()
            .0
            .is_none()
    );
    store.seal().await.unwrap();
}

#[tokio::test]
async fn resync_retries_when_replay_resolves_between_the_state_and_incident_reads() {
    let scene = Scene::new().await;
    scene
        .db
        .set_monitors_paused(scene.account, &[scene.id], true, AT)
        .await
        .unwrap();
    let store = scene.load(false).await;
    scene
        .db
        .set_monitors_paused(scene.account, &[scene.id], false, AT)
        .await
        .unwrap();
    scene
        .db
        .open_incident(&scene.incident(), &scene.down(), None)
        .await
        .unwrap();
    let before = scene.db.active_monitors_with_states().await.unwrap();
    let up = MonitorState {
        status: Status::Up,
        since: Some(AT),
        ..MonitorState::new()
    };
    scene
        .db
        .resolve_incident(scene.id, AT, &up, None)
        .await
        .unwrap();
    let rows = store.resync_from(before, 2).await.unwrap();
    assert_eq!(rows[0].1, Some(up));
    assert_eq!(
        store.state(scene.account, scene.id).await.unwrap(),
        Some(up)
    );
    assert!(
        store
            .open_incident(&scene.incident(), &scene.down(), None, Some(&scene.draft()))
            .await
            .unwrap()
            .1
            .is_some()
    );
    store.seal().await.unwrap();
}

#[tokio::test]
async fn returning_from_an_agent_replaces_local_up_with_the_agents_open_incident() {
    let scene = Scene::new().await;
    let up = MonitorState {
        status: Status::Up,
        since: Some(AT),
        ..MonitorState::new()
    };
    scene.db.save_state(scene.id, &up).await.unwrap();
    let store = scene.load(false).await;
    store.save_state(scene.id, &up).await.unwrap();
    let agent = scene
        .db
        .create_agent(scene.account, "agent", AT)
        .await
        .unwrap();
    scene
        .db
        .set_monitor_location(scene.account, scene.id, Some(agent.id), AT)
        .await
        .unwrap();
    assert!(
        store
            .active_monitors_with_states()
            .await
            .unwrap()
            .is_empty()
    );
    let (opened, _) = scene
        .db
        .open_agent_incident(agent.id, &scene.incident(), &scene.down(), None)
        .await
        .unwrap();
    scene
        .db
        .set_monitor_location(scene.account, scene.id, None, AT)
        .await
        .unwrap();
    // Gone is handled after WAL replay has already returned the monitor
    // to this server. Never load the new settings with the old Up state.
    assert!(
        store
            .monitor(Some(scene.account), scene.id)
            .await
            .unwrap()
            .is_none()
    );
    let rows = store.active_monitors_with_states().await.unwrap();
    assert_eq!(
        store.monitor(Some(scene.account), scene.id).await.unwrap(),
        Some(rows[0].0.clone())
    );
    assert_eq!(rows[0].1, Some(scene.down()));
    assert_eq!(
        store.state(scene.account, scene.id).await.unwrap(),
        Some(scene.down())
    );
    assert!(matches!(
        store
            .open_incident(&scene.incident(), &scene.down(), None, None)
            .await,
        Err(StorageError::Conflict(ConflictKind::OpenIncident))
    ));
    let (resolved, _) = store
        .resolve_incident(scene.id, AT, &up, None, None)
        .await
        .unwrap();
    assert_eq!(resolved.unwrap().id, opened.id);
    store.seal().await.unwrap();
}

#[tokio::test]
async fn local_incident_survives_a_round_trip_through_agent_assignment() {
    let scene = Scene::new().await;
    let store = scene.load(false).await;
    let (opened, _) = store
        .open_incident(&scene.incident(), &scene.down(), None, None)
        .await
        .unwrap();
    let agent = scene
        .db
        .create_agent(scene.account, "agent", AT)
        .await
        .unwrap();
    scene
        .db
        .set_monitor_location(scene.account, scene.id, Some(agent.id), AT)
        .await
        .unwrap();
    assert!(
        store
            .active_monitors_with_states()
            .await
            .unwrap()
            .is_empty()
    );
    scene
        .db
        .set_monitor_location(scene.account, scene.id, None, AT)
        .await
        .unwrap();
    let rows = store.active_monitors_with_states().await.unwrap();
    assert_eq!(rows[0].1, Some(scene.down()));
    let up = MonitorState {
        status: Status::Up,
        since: Some(AT),
        ..MonitorState::new()
    };
    let (resolved, _) = store
        .resolve_incident(scene.id, AT, &up, None, None)
        .await
        .unwrap();
    assert_eq!(resolved.unwrap().id, opened.id);
    store.seal().await.unwrap();
}

#[tokio::test]
async fn adopted_incident_may_predate_the_down_observation() {
    let scene = Scene::new().await;
    let (opened, _) = scene
        .db
        .open_incident(&scene.incident(), &scene.down(), None)
        .await
        .unwrap();
    let later = AT.saturating_add(Duration::from_secs(60));
    let adopted = MonitorState {
        since: Some(later),
        outage_since: Some(later),
        last_failure_at: Some(later),
        ..scene.down()
    };
    scene.db.save_state(scene.id, &adopted).await.unwrap();
    let store = scene.load(false).await;
    assert_eq!(
        store.active_monitors_with_states().await.unwrap()[0].1,
        Some(adopted)
    );
    let observed = MonitorState {
        consecutive_failures: 3,
        ..adopted
    };
    store.save_state(scene.id, &observed).await.unwrap();
    store.writer.close().await.unwrap();
    let store = scene.load(true).await;
    assert_eq!(
        store.state(scene.account, scene.id).await.unwrap(),
        Some(observed)
    );
    let up = MonitorState {
        status: Status::Up,
        since: Some(later),
        ..MonitorState::new()
    };
    let (resolved, _) = store
        .resolve_incident(scene.id, later, &up, None, None)
        .await
        .unwrap();
    assert_eq!(resolved.unwrap().id, opened.id);
    store.seal().await.unwrap();
}

#[tokio::test]
async fn failed_observations_during_replay_do_not_consume_a_resync_retry() {
    let scene = Scene::new().await;
    let store = scene.load(false).await;
    let (opened, _) = scene
        .db
        .open_incident(&scene.incident(), &scene.down(), None)
        .await
        .unwrap();
    scene
        .db
        .set_monitors_paused(scene.account, &[scene.id], true, AT)
        .await
        .unwrap();
    assert!(
        store
            .active_monitors_with_states()
            .await
            .unwrap()
            .is_empty()
    );
    scene
        .db
        .set_monitors_paused(scene.account, &[scene.id], false, AT)
        .await
        .unwrap();
    scene.db.save_state(scene.id, &scene.down()).await.unwrap();
    let before = scene.db.active_monitors_with_states().await.unwrap();
    let later = MonitorState {
        consecutive_failures: 4,
        last_failure_at: Some(AT.saturating_add(Duration::from_secs(60))),
        ..scene.down()
    };
    scene.db.save_state(scene.id, &later).await.unwrap();
    // Even the final allowed sample must succeed for the same outage.
    let rows = store.resync_from(before, 0).await.unwrap();
    assert_eq!(rows[0].1, Some(later));
    let up = MonitorState {
        status: Status::Up,
        since: Some(AT),
        ..MonitorState::new()
    };
    let (resolved, _) = store
        .resolve_incident(scene.id, AT, &up, None, None)
        .await
        .unwrap();
    assert_eq!(resolved.unwrap().id, opened.id);
    store.seal().await.unwrap();
}

#[derive(Default)]
struct HeldProbe {
    started: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[async_trait]
impl Probe for HeldProbe {
    fn can_run(&self, _: &Check) -> bool {
        true
    }
    async fn check(&self, m: &Monitor, at: Timestamp) -> CheckResult {
        self.started.notify_one();
        self.release.notified().await;
        Timeout.check(m, at).await
    }
}

#[tokio::test]
async fn a_pause_during_a_probe_keeps_the_result_without_opening_an_incident() {
    let scene = Scene::new().await;
    let store = Arc::new(scene.load(false).await);
    let probe = Arc::new(HeldProbe::default());
    let sink = Arc::new(Sink(
        store.writer.dir().to_owned(),
        tokio::sync::Notify::new(),
    ));
    let mut config = EngineConfig::new(LocationId(2));
    config.monitor_resync = Duration::from_millis(50);
    let engine = store.engine(config, probe.clone(), sink).unwrap();
    let handle = engine.handle();
    let stop = CancellationToken::new();
    let run = tokio::spawn(engine.run(stop.clone()));
    tokio::time::timeout(Duration::from_secs(5), async {
        probe.started.notified().await;
        scene
            .db
            .set_monitors_paused(scene.account, &[scene.id], true, AT)
            .await
            .unwrap();
        while store.inner.lock().await.active.contains_key(&scene.id) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        probe.release.notify_one();
        while handle.stats().monitors_scheduled != 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    stop.cancel();
    run.await.unwrap().unwrap();
    assert_eq!(handle.stats().checks_completed, 1);
    assert_eq!(handle.stats().check_results_stored, 1);
    Arc::into_inner(store).unwrap().seal().await.unwrap();
    let session = scene.spool.read(&scene.header.session).unwrap();
    let snapshot = Recovery::read(&session, AT).unwrap();
    assert!(snapshot.open.is_empty() && snapshot.pending.is_empty());
    assert_eq!(snapshot.states[&scene.id].status, Status::Paused);
    assert!(
        session
            .transitions()
            .unwrap()
            .any(|r| matches!(r.unwrap().body, Body::ResultsDropped { count: 1, .. }))
    );
}

#[tokio::test]
async fn verification_publishes_the_target_that_produced_the_newer_state() {
    let scene = Scene::new().await;
    scene
        .db
        .set_monitors_paused(scene.account, &[scene.id], true, AT)
        .await
        .unwrap();
    let store = scene.load(false).await;
    scene
        .db
        .set_monitors_paused(scene.account, &[scene.id], false, AT)
        .await
        .unwrap();
    scene
        .db
        .open_incident(&scene.incident(), &scene.down(), None)
        .await
        .unwrap();
    let before = scene.db.active_monitors_with_states().await.unwrap();
    let mut monitor = scene
        .db
        .monitor(scene.account, scene.id)
        .await
        .unwrap()
        .monitor;
    monitor.check = Check::Tcp(TcpCheck {
        host: "new.example.com".into(),
        port: 8443,
    });
    let later = AT.saturating_add(Duration::from_secs(60));
    let changed = scene
        .db
        .update_monitor(scene.account, &monitor, later)
        .await
        .unwrap();
    let state = MonitorState {
        consecutive_failures: 2,
        last_failure_at: Some(later),
        ..scene.down()
    };
    scene.db.save_state(scene.id, &state).await.unwrap();
    let rows = store.resync_from(before, 0).await.unwrap();
    assert_eq!(rows, vec![(changed.clone(), Some(state))]);
    assert_eq!(store.monitor(None, scene.id).await.unwrap(), Some(changed));
    store.seal().await.unwrap();
}

#[tokio::test]
async fn paused_return_from_an_agent_keeps_the_agents_outage() {
    let scene = Scene::new().await;
    let up = MonitorState {
        status: Status::Up,
        since: Some(AT),
        ..MonitorState::new()
    };
    scene.db.save_state(scene.id, &up).await.unwrap();
    let store = scene.load(false).await;
    store.save_state(scene.id, &up).await.unwrap();
    let agent = scene
        .db
        .create_agent(scene.account, "agent", AT)
        .await
        .unwrap();
    scene
        .db
        .set_monitor_location(scene.account, scene.id, Some(agent.id), AT)
        .await
        .unwrap();
    assert!(
        store
            .active_monitors_with_states()
            .await
            .unwrap()
            .is_empty()
    );
    let (opened, _) = scene
        .db
        .open_agent_incident(agent.id, &scene.incident(), &scene.down(), None)
        .await
        .unwrap();
    scene
        .db
        .set_monitors_paused(scene.account, &[scene.id], true, AT)
        .await
        .unwrap();
    scene
        .db
        .set_monitor_location(scene.account, scene.id, None, AT)
        .await
        .unwrap();
    let record = store
        .monitor(Some(scene.account), scene.id)
        .await
        .unwrap()
        .unwrap();
    assert!(record.monitor.paused);
    let mut state = store.state(scene.account, scene.id).await.unwrap().unwrap();
    state.pause(AT);
    assert_eq!(state.outage_since, Some(opened.incident.started_at));
    store.save_state(scene.id, &state).await.unwrap();
    store.seal().await.unwrap();
    let snapshot = Recovery::read(&scene.spool.read(&scene.header.session).unwrap(), AT).unwrap();
    assert_eq!(snapshot.states[&scene.id].outage_since, Some(AT));
}

#[tokio::test]
async fn replayed_pause_resets_journal_failures_across_resume_and_restart() {
    for restart in [false, true] {
        let scene = Scene::new().await;
        let store = scene.load(false).await;
        let threshold = NonZeroU32::new(2).unwrap();
        let failure = Outcome::Down {
            failure: Failure::Timeout,
        };
        let mut state = MonitorState::new();
        assert!(state.observe(&failure, AT, threshold).is_none());
        store.save_state(scene.id, &state).await.unwrap();

        scene
            .db
            .set_monitors_paused(scene.account, &[scene.id], true, AT)
            .await
            .unwrap();
        let mut paused = MonitorState::new();
        paused.pause(AT);
        scene.db.save_state(scene.id, &paused).await.unwrap();
        assert!(
            store
                .active_monitors_with_states()
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .monitor(Some(scene.account), scene.id)
                .await
                .unwrap()
                .unwrap()
                .monitor
                .paused
        );
        // The engine sees an already paused state and skips its own write.
        assert_eq!(
            store.state(scene.account, scene.id).await.unwrap(),
            Some(paused)
        );
        let store = if restart {
            store.writer.close().await.unwrap();
            scene.load(true).await
        } else {
            store
        };
        scene
            .db
            .set_monitors_paused(scene.account, &[scene.id], false, AT)
            .await
            .unwrap();
        paused.resume(AT);
        scene.db.save_state(scene.id, &paused).await.unwrap();
        let mut resumed = store.active_monitors_with_states().await.unwrap()[0]
            .1
            .unwrap();
        resumed.resume(AT);
        assert!(resumed.observe(&failure, AT, threshold).is_none());
        assert!(resumed.observe(&failure, AT, threshold).is_some());
        store.seal().await.unwrap();
    }
}

#[tokio::test]
async fn restart_while_paused_needs_no_task_to_reset_failures() {
    check_pause_restart(false).await;
}

#[tokio::test]
async fn full_journal_cannot_restore_failures_after_a_dropped_pause() {
    check_pause_restart(true).await;
}

async fn check_pause_restart(full: bool) {
    let scene = Scene::new().await;
    let limit = if full {
        1
    } else {
        Limits::default().transitions_max_bytes
    };
    let store = scene.load_with_limit(false, limit).await;
    let threshold = NonZeroU32::new(2).unwrap();
    let failure = Outcome::Down {
        failure: Failure::Timeout,
    };
    let mut state = MonitorState::new();
    assert!(state.observe(&failure, AT, threshold).is_none());
    store.save_state(scene.id, &state).await.unwrap();
    store.writer.flush().await.unwrap();
    assert_eq!(store.writer.stats().transitions_full, full);
    scene
        .db
        .set_monitors_paused(scene.account, &[scene.id], true, AT)
        .await
        .unwrap();
    state.pause(AT);
    scene.db.save_state(scene.id, &state).await.unwrap();
    if full {
        assert!(
            store
                .active_monitors_with_states()
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store.state(scene.account, scene.id).await.unwrap(),
            Some(state)
        );
        store.writer.flush().await.unwrap();
        assert_eq!(store.writer.stats().records_dropped, 1);
    }
    store.writer.close().await.unwrap();
    if !full {
        // No engine task observes the pause, even during this restart.
        let paused = scene.load(true).await;
        assert!(
            paused
                .active_monitors_with_states()
                .await
                .unwrap()
                .is_empty()
        );
        paused.writer.close().await.unwrap();
    }
    scene
        .db
        .set_monitors_paused(scene.account, &[scene.id], false, AT)
        .await
        .unwrap();
    state.resume(AT);
    scene.db.save_state(scene.id, &state).await.unwrap();
    let store = scene.load_with_limit(true, limit).await;
    let mut resumed = store.active_monitors_with_states().await.unwrap()[0]
        .1
        .unwrap();
    resumed.resume(AT);
    assert!(resumed.observe(&failure, AT, threshold).is_none());
    assert!(resumed.observe(&failure, AT, threshold).is_some());
    store.seal().await.unwrap();
}

#[tokio::test]
async fn ordinary_restart_keeps_active_failure_counts() {
    let scene = Scene::new().await;
    let store = scene.load(false).await;
    let state = MonitorState {
        consecutive_failures: 1,
        last_failure_at: Some(AT),
        ..MonitorState::new()
    };
    store.save_state(scene.id, &state).await.unwrap();
    store.writer.close().await.unwrap();
    let store = scene.load(true).await;
    assert_eq!(
        store.state(scene.account, scene.id).await.unwrap(),
        Some(state)
    );
    store.seal().await.unwrap();
}

#[tokio::test]
async fn second_startup_snapshot_can_observe_pause_without_a_task() {
    let scene = Scene::new().await;
    let store = scene.load(false).await;
    let streak = MonitorState {
        consecutive_failures: 1,
        last_failure_at: Some(AT),
        ..MonitorState::new()
    };
    store.save_state(scene.id, &streak).await.unwrap();
    store.writer.close().await.unwrap();
    let store = scene.load(true).await;
    scene
        .db
        .set_monitors_paused(scene.account, &[scene.id], true, AT)
        .await
        .unwrap();
    assert!(
        store
            .active_monitors_with_states()
            .await
            .unwrap()
            .is_empty()
    );
    scene
        .db
        .set_monitors_paused(scene.account, &[scene.id], false, AT)
        .await
        .unwrap();
    let resumed = store.active_monitors_with_states().await.unwrap()[0]
        .1
        .unwrap();
    assert_eq!(resumed.consecutive_failures, 0);
    store.seal().await.unwrap();
}

#[tokio::test]
async fn buffered_cap_crossing_cannot_hide_a_pause_from_crash_recovery() {
    let scene = Scene::new().await;
    let store = scene.load(false).await;
    let streak = MonitorState {
        consecutive_failures: 1,
        last_failure_at: Some(AT),
        ..MonitorState::new()
    };
    store.save_state(scene.id, &streak).await.unwrap();
    store.writer.flush().await.unwrap();
    let limit = store.writer.stats().transitions_bytes + 1;
    store.writer.close().await.unwrap();
    let store = scene.load_with_limit(true, limit).await;
    let buffered = store.writer.append(
        AT,
        Body::Gap {
            reason: "unrelated".into(),
        },
    );
    // A subsequent passing observation clears memory but is itself
    // dropped at the cap. The disk still holds the earlier failure.
    store
        .save_state(scene.id, &MonitorState::new())
        .await
        .unwrap();
    scene
        .db
        .set_monitors_paused(scene.account, &[scene.id], true, AT)
        .await
        .unwrap();
    assert!(
        store
            .active_monitors_with_states()
            .await
            .unwrap()
            .is_empty()
    );
    // Read the durable prefix directly, without closing or flushing the writer.
    let session = Session::open(store.writer.dir()).unwrap();
    let recovered = Recovery::read(&session, AT).unwrap();
    assert_eq!(recovered.states[&scene.id].consecutive_failures, 0);
    buffered.await.unwrap();
    assert!(store.writer.stats().transitions_full);
    store.seal().await.unwrap();
}

#[tokio::test]
async fn startup_alert_crossing_cap_preserves_unrelated_streak() {
    let scene = Scene::new().await;
    let mut monitor = scene
        .db
        .monitor(scene.account, scene.id)
        .await
        .unwrap()
        .monitor;
    monitor.name = "other".into();
    let other = scene
        .db
        .create_monitor(scene.account, &monitor, None, AT)
        .await
        .unwrap()
        .monitor
        .id;
    let store = scene.load(false).await;
    let streak = MonitorState {
        consecutive_failures: 1,
        last_failure_at: Some(AT),
        ..MonitorState::new()
    };
    store.save_state(other, &streak).await.unwrap();
    store.writer.flush().await.unwrap();
    let limit = store.writer.stats().transitions_bytes + 1;
    store.writer.close().await.unwrap();
    scene
        .db
        .open_incident(&scene.incident(), &scene.down(), Some(&scene.draft()))
        .await
        .unwrap();
    let store = scene.load_with_limit(true, limit).await;
    assert!(store.writer.stats().transitions_full);
    assert_eq!(
        store.state(scene.account, other).await.unwrap(),
        Some(streak)
    );
    store.seal().await.unwrap();
}

fn one_failure() -> MonitorState {
    MonitorState {
        consecutive_failures: 1,
        last_failure_at: Some(AT),
        ..MonitorState::new()
    }
}

#[tokio::test]
async fn standby_only_streak_is_reset_between_startup_snapshots() {
    for limit in [0, Limits::default().transitions_max_bytes] {
        let scene = Scene::new().await;
        let up = MonitorState {
            status: Status::Up,
            since: Some(AT),
            ..one_failure()
        };
        scene.db.save_state(scene.id, &up).await.unwrap();
        let store = scene.load_with_limit(false, limit).await;
        scene
            .db
            .set_monitors_paused(scene.account, &[scene.id], true, AT)
            .await
            .unwrap();
        assert!(
            store
                .active_monitors_with_states()
                .await
                .unwrap()
                .is_empty()
        );
        scene
            .db
            .set_monitors_paused(scene.account, &[scene.id], false, AT)
            .await
            .unwrap();
        assert_eq!(
            store.active_monitors_with_states().await.unwrap()[0]
                .1
                .unwrap()
                .consecutive_failures,
            0
        );
        store.writer.close().await.unwrap();
        let store = scene.load_with_limit(true, limit).await;
        assert_eq!(
            store
                .state(scene.account, scene.id)
                .await
                .unwrap()
                .unwrap()
                .consecutive_failures,
            0
        );
        assert_eq!(
            store.state(scene.account, scene.id).await.unwrap(),
            Some(MonitorState {
                consecutive_failures: 0,
                last_failure_at: None,
                ..up
            })
        );
        store.seal().await.unwrap();
    }
}

#[tokio::test]
async fn a_dropped_pass_invalidates_the_active_streak_on_restart() {
    let scene = Scene::new().await;
    let store = scene.load_with_limit(false, 1).await;
    store.save_state(scene.id, &one_failure()).await.unwrap();
    store.writer.flush().await.unwrap();
    assert!(store.writer.stats().transitions_full);
    let mut passing = MonitorState::new();
    passing.observe(&Outcome::Up { status: None }, AT, NonZeroU32::MIN);
    store.save_state(scene.id, &passing).await.unwrap();
    store.writer.close().await.unwrap();
    let store = scene.load_with_limit(true, 1).await;
    assert_eq!(
        store
            .state(scene.account, scene.id)
            .await
            .unwrap()
            .unwrap()
            .consecutive_failures,
        0
    );
    store.seal().await.unwrap();
}

#[tokio::test]
async fn cancelling_a_batch_cannot_skip_the_second_reset_at_the_cap() {
    let scene = Scene::new().await;
    let mut monitor = scene
        .db
        .monitor(scene.account, scene.id)
        .await
        .unwrap()
        .monitor;
    monitor.name = "second".into();
    let other = scene
        .db
        .create_monitor(scene.account, &monitor, None, AT)
        .await
        .unwrap()
        .monitor
        .id;
    let store = scene.load(false).await;
    for id in [scene.id, other] {
        store.save_state(id, &one_failure()).await.unwrap();
    }
    store.writer.flush().await.unwrap();
    let limit = store.writer.stats().transitions_bytes + 1;
    store.writer.close().await.unwrap();
    // Hold the writer on a space check before it processes either
    // reset. A fast sync cannot make the cancellation point disappear.
    let (entered, blocked) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let writer = scene
        .spool
        .reopen(
            &scene.header.session,
            Limits {
                transitions_max_bytes: limit,
                ..Limits::default()
            },
            Gate {
                armed: Arc::new(std::sync::atomic::AtomicBool::new(true)),
                initial: true.into(),
                entered: Some(entered).into(),
                release: wait,
            },
        )
        .unwrap();
    let store = scene.load_writer(writer).await;
    let barrier = store.writer.flush();
    blocked.await.unwrap();
    {
        let mut inner = store.inner.lock().await;
        let empty = HashMap::new();
        let mut reset = Box::pin(store.reset_inactive_counts(&mut inner, &empty));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(reset.as_mut().poll(&mut cx).is_pending());
        // Cancel at the first suspension point, as on a resync timeout.
    }
    release.send(()).unwrap();
    barrier.await.unwrap();
    store.writer.close().await.unwrap();
    let store = scene.load_with_limit(true, limit).await;
    for id in [scene.id, other] {
        assert_eq!(
            store
                .state(scene.account, id)
                .await
                .unwrap()
                .unwrap()
                .consecutive_failures,
            0
        );
    }
    store.seal().await.unwrap();
}

#[tokio::test]
async fn reset_after_standby_resolution_survives_a_stale_down_record() {
    let scene = Scene::new().await;
    scene
        .db
        .open_incident(&scene.incident(), &scene.down(), None)
        .await
        .unwrap();
    let store = scene.load_with_limit(false, 1).await;
    store.save_state(scene.id, &scene.down()).await.unwrap();
    store.writer.flush().await.unwrap();
    let later = AT.saturating_add(Duration::from_secs(60));
    let up = MonitorState {
        status: Status::Up,
        since: Some(later),
        last_failure_at: Some(later),
        ..one_failure()
    };
    scene
        .db
        .resolve_incident(scene.id, later, &up, None)
        .await
        .unwrap();
    let monitor = scene
        .db
        .monitor(scene.account, scene.id)
        .await
        .unwrap()
        .monitor;
    scene
        .db
        .update_monitor(scene.account, &monitor, later)
        .await
        .unwrap();
    assert_eq!(
        store.active_monitors_with_states().await.unwrap()[0].1,
        Some(up)
    );
    let passing = MonitorState {
        consecutive_failures: 0,
        last_failure_at: None,
        ..up
    };
    store.save_state(scene.id, &passing).await.unwrap();
    store.writer.close().await.unwrap();
    let store = scene.load_with_limit(true, 1).await;
    assert_eq!(
        store.state(scene.account, scene.id).await.unwrap(),
        Some(passing)
    );
    store.seal().await.unwrap();
}

async fn run_replica_until_handover(
    scene: &Scene,
    replica: crate::degraded::activation::Replica,
    gate: crate::degraded::activation::Gate,
) {
    exercise_activation(scene, replica, gate, ActivationCase::Normal).await;
}

enum ActivationCase {
    Normal,
    CaptureFailure,
    Cancel(Publication),
}

struct Publication {
    entered: tokio::sync::oneshot::Receiver<()>,
    release: std::sync::mpsc::Sender<()>,
}

async fn exercise_activation(
    scene: &Scene,
    replica: crate::degraded::activation::Replica,
    gate: crate::degraded::activation::Gate,
    case: ActivationCase,
) {
    use crate::config::{Config, DatabaseUrl, NOTIFICATION_TIMEOUT};
    use crate::degraded::detect::Signal;
    use crate::events::CurrentEngine;
    use crate::supervisor::{Builder, Engines};
    use crate::witness::peer::Poller;
    use tokio::time::Instant;
    let settings = Config::from_sources(
        None,
        Vec::new(),
        |_| unreachable!(),
        || DatabaseUrl::SqliteMemory,
    )
    .unwrap();
    let mut current = CurrentEngine::default();
    current.journal = gate;
    let (publish, samples) = tokio::sync::watch::channel(None);
    let signal = Signal {
        samples,
        silence: Default::default(),
        contact: current.contact.clone(),
    };
    tokio::time::pause();
    for _ in 0..18 {
        signal.silence.observe(Poller::Regular, false);
        tokio::time::advance(Duration::from_secs(5)).await;
    }
    signal.silence.observe(Poller::Regular, false);
    tokio::time::resume();
    publish.send_replace(Some(Instant::now()));
    // Start just after a slot so this test never contacts the fixture target.
    let now = first_due(scene.id, Interval::MIN, AT).saturating_add(Duration::from_millis(1));
    let (_tx, witness) = tokio::sync::watch::channel(crate::witness::WitnessState {
        lease: crate::witness::Lease::Held {
            epoch: 8,
            until: Instant::now() + Duration::from_secs(60),
        },
        reachable: Some(true),
        ..crate::witness::WitnessState::START
    });
    let mut builder = Builder {
        witness,
        config: settings.engine_config(),
        storage: scene.db.clone(),
        checker: Arc::new(uptimefish_checker::Checker::new(settings.checker_config()).unwrap()),
        standby_notifier: None,
        dispatcher: Arc::new(
            uptimefish_notify::Dispatcher::new(
                settings.checks.network.clone(),
                NOTIFICATION_TIMEOUT,
                None,
            )
            .unwrap(),
        ),
        clock: Arc::new(Fixed(now)),
        current: current.clone(),
        standby: Some((replica, signal)),
    };
    let stop = CancellationToken::new();
    let started = builder.start(CancellationToken::new(), stop.clone(), Some(8), true);
    if let ActivationCase::Cancel(publication) = case {
        let mut run = started.run;
        tokio::select! {
            result = &mut run => panic!("activation stopped before publication: {result:?}"),
            entered = publication.entered => entered.unwrap(),
        }
        stop.cancel();
        // Poll once with handover ready and the blocking worker held.
        // A select that abandons publication would return immediately.
        std::future::poll_fn(|cx| {
            assert!(run.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        assert!(current.journal.pending());
        publication.release.send(()).unwrap();
        run.await.unwrap();
        assert!(!current.journal.pending());
        assert!(scene.spool.pending().unwrap().is_empty());
        return;
    }
    if matches!(case, ActivationCase::CaptureFailure) {
        use tracing::instrument::WithSubscriber;
        let path = scene._tmp.path().join("watcher.log");
        let log = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(Arc::new(std::fs::File::create(&path).unwrap()))
            .finish();
        let mut run = tokio::spawn(started.run.with_subscriber(log));
        tokio::select! {
            result = &mut run => panic!("standby stopped before reporting: {result:?}"),
            () = async {
                loop {
                    let output = std::fs::read_to_string(&path).unwrap();
                    if current.scheduling() && output.contains("result history disabled") {
                        assert!(output.contains("journal_errors=1"), "{output}");
                        let segment = scene.spool.session_dir(&scene.header.session).join("results-000001.jsonl");
                        let cause = std::fs::File::create_new(segment).unwrap_err();
                        assert!(output.contains(&format!("error={cause}")), "{output}");
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            } => {}
            () = tokio::time::sleep(Duration::from_secs(4)) => panic!("no error before shutdown: {}", std::fs::read_to_string(&path).unwrap()),
        }
        assert_eq!(current.stats().checks_completed, 0);
        stop.cancel();
        assert!(run.await.unwrap().is_err());
        assert_eq!(
            std::fs::read_to_string(path)
                .unwrap()
                .matches("result history disabled")
                .count(),
            1
        );
        return;
    }
    let mut run = tokio::spawn(started.run);
    tokio::select! {
        result = &mut run => panic!("standby stopped during load: {result:?}"),
        () = async {
            while !current.scheduling() { tokio::time::sleep(Duration::from_millis(5)).await; }
        } => {}
        () = tokio::time::sleep(Duration::from_secs(4)) => panic!("standby did not start"),
    }
    assert_eq!(current.stats().monitors_scheduled, 1);
    stop.cancel();
    run.await.unwrap().unwrap();
    assert!(!current.scheduling());
}

#[tokio::test]
async fn local_claim_cannot_authorize_a_retry_after_refusal_or_handover() {
    use crate::witness::{Lease, WitnessState};
    let scene = Scene::new().await;
    let draft = scene.draft();
    scene
        .db
        .open_incident(&scene.incident(), &scene.down(), Some(&draft))
        .await
        .unwrap();
    let mut store = scene.load(false).await;
    let token = ClaimToken::new("take").unwrap();
    let claim = store
        .claim_outbox(&draft.owner, Some(8), &token, AT, 10)
        .await
        .unwrap();
    let id = claim.claimed[0].id;
    let grant = |epoch| WitnessState {
        lease: Lease::Held {
            epoch,
            until: tokio::time::Instant::now() + Duration::from_secs(60),
        },
        reachable: Some(true),
        ..WitnessState::START
    };
    let (tx, witness) = tokio::sync::watch::channel(grant(8));
    let hand_over = CancellationToken::new();
    store.permit = Some(crate::supervisor::Permit {
        witness,
        hand_over: hand_over.clone(),
        epoch: Some(8),
    });
    let retry = || store.fence_outbox(id, &draft.owner, &token, AT);
    assert!(retry().await.unwrap());
    tx.send_replace(WitnessState {
        lease: Lease::NotHeld,
        ..grant(8)
    });
    assert!(!retry().await.unwrap());
    tx.send_replace(grant(9));
    assert!(!retry().await.unwrap());
    tx.send_replace(grant(8));
    hand_over.cancel();
    assert!(!retry().await.unwrap());
    store.seal().await.unwrap();
}

#[tokio::test]
async fn initial_engine_read_uses_header_snapshot_before_live_resync() {
    let mut scene = Scene::new().await;
    scene.db.save_state(scene.id, &one_failure()).await.unwrap();
    let snapshot = Snapshot::read(&*scene.db).await.unwrap();
    scene.header.base_states.insert(scene.id, one_failure());
    scene
        .db
        .set_monitors_paused(scene.account, &[scene.id], true, AT)
        .await
        .unwrap();
    let writer = scene
        .spool
        .create(&scene.header, Limits::default(), SystemDisk)
        .unwrap();
    let outstanding = JournalStore::outstanding(&*scene.db, vec![]).await.unwrap();
    let store = JournalStore::from_snapshot(
        scene.db.clone(),
        writer,
        Arc::new(Fixed(AT)),
        None,
        outstanding,
        snapshot,
    )
    .await
    .unwrap();
    let rows = store.active_monitors_with_states().await.unwrap();
    assert_eq!(rows[0].1, Some(scene.header.base_states[&scene.id]));
    assert!(
        store
            .active_monitors_with_states()
            .await
            .unwrap()
            .is_empty()
    );
    store.seal().await.unwrap();
}

#[tokio::test]
async fn handover_joins_publication_before_discarding_unused_session() {
    use crate::degraded::activation::{Gate, Replica};
    let scene = Scene::new().await;
    let (notify, entered) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let replica = Replica::fixture(
        scene.db.clone(),
        scene.spool.clone(),
        scene.header.clone(),
        Arc::new(Fixed(AT)),
        Box::new(move |spool, header, limits| {
            notify.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
            Ok(spool.create(header, limits, SystemDisk).unwrap())
        }),
    )
    .await;
    exercise_activation(
        &scene,
        replica,
        Gate::default(),
        ActivationCase::Cancel(Publication { entered, release }),
    )
    .await;
}

#[tokio::test]
async fn writer_start_error_blocks_only_if_publication_left_a_session() {
    use crate::degraded::activation::{Gate, Replica};
    for publish in [false, true] {
        let scene = Scene::new().await;
        let gate = Gate::default();
        let replica = Replica::fixture(
            scene.db.clone(),
            scene.spool.clone(),
            scene.header.clone(),
            Arc::new(Fixed(AT)),
            Box::new(move |spool, header, limits| {
                if publish {
                    let writer = spool.create(header, limits, SystemDisk).unwrap();
                    tokio::runtime::Handle::current()
                        .block_on(writer.close())
                        .unwrap();
                }
                Err(StorageError::Invalid("writer startup failed"))
            }),
        )
        .await;
        let prepared = replica.prepare(Some(7), Arc::new(Fixed(AT))).await.unwrap();
        assert!(prepared.open(&gate, || true, || true).await.is_err());
        assert_eq!(gate.pending(), publish);
        assert_eq!(!scene.spool.pending().unwrap().is_empty(), publish);
    }
}

#[tokio::test]
async fn missed_sample_preserves_recovered_session_for_fresh_activation() {
    use crate::degraded::activation::{Gate, Replica};
    let scene = Scene::new().await;
    scene.load(false).await.close().await.unwrap();
    let gate = Gate::default();
    gate.block();
    for fresh in [false, true] {
        let replica = Replica::fixture(
            scene.db.clone(),
            scene.spool.clone(),
            scene.header.clone(),
            Arc::new(Fixed(AT)),
            Box::new(|spool, header, limits| {
                Ok(spool.reopen(&header.session, limits, SystemDisk).unwrap())
            }),
        )
        .await;
        let prepared = replica.prepare(Some(7), Arc::new(Fixed(AT))).await.unwrap();
        let store = prepared.open(&gate, || true, || fresh).await.unwrap();
        assert!(gate.pending());
        assert_eq!(store.is_some(), fresh);
        assert!(!scene.spool.read(&scene.header.session).unwrap().is_sealed());
        if let Some(store) = store {
            store.seal().await.unwrap();
        }
    }
}

#[tokio::test]
async fn reopening_uses_the_new_budget_and_preserves_existing_history() {
    use crate::degraded::activation::open_writer_on;
    let scene = Scene::new().await;
    let result = CheckResult {
        monitor: scene.id,
        location: LocationId(2),
        started_at: AT,
        elapsed: Duration::from_millis(45),
        outcome: Outcome::Up { status: Some(200) },
        tls_days_remaining: Some(20),
    };
    let first = open_writer_on(
        &scene.spool,
        &scene.header,
        Limits::default(),
        TestSpace(8 << 30),
    )
    .unwrap();
    let store = scene.load_writer(first).await;
    store.append_applied_result(&result).await.unwrap();
    let bytes = store.writer.stats().results_bytes;
    store.close().await.unwrap();
    assert!(bytes > 0);
    let limits = Limits {
        max_result_bytes: bytes,
        ..Limits::default()
    };
    let second = open_writer_on(&scene.spool, &scene.header, limits, TestSpace(8 << 30)).unwrap();
    let store = scene.load_writer(second).await;
    store.append_maintenance_result(&result).await.unwrap();
    store.seal().await.unwrap();
    let session = scene.spool.read(&scene.header.session).unwrap();
    let mut results = session.results().unwrap();
    assert_eq!(results.next().unwrap().unwrap().result, result);
    assert!(results.next().is_none());
    assert!(session.transitions().unwrap().any(|r| matches!(
        r.unwrap().body,
        Body::ResultsDropped {
            reason: uptimefish_spool::DropReason::ResultCap,
            count: 1,
            ..
        }
    )));
}

#[tokio::test]
async fn result_worker_failure_is_reported_once_without_another_probe() {
    let scene = Scene::new().await;
    let writer = scene
        .spool
        .create(&scene.header, Limits::default(), TestSpace(8 << 30))
        .unwrap();
    // Fail segment creation on the writer thread after enqueue succeeds.
    std::fs::create_dir(writer.dir().join("results-000001.jsonl")).unwrap();
    let store = scene.load_writer(writer).await;
    let result = CheckResult {
        monitor: scene.id,
        location: LocationId(2),
        started_at: AT,
        elapsed: Duration::ZERO,
        outcome: Outcome::Up { status: None },
        tls_days_remaining: None,
    };
    store.append_result(&result).await.unwrap();
    tokio::time::timeout(Duration::from_secs(4), store.watch_results())
        .await
        .unwrap();
    assert_eq!(store.inner.lock().await.errors, 1);
    store.watch_results().await;
    assert_eq!(store.inner.lock().await.errors, 1);
    assert!(store.seal().await.is_err());
}

#[tokio::test]
async fn damaged_history_does_not_block_standby_alerts_on_restart() {
    use crate::degraded::activation::open_writer_on;
    let scene = Scene::new().await;
    scene.load(false).await.close().await.unwrap();
    let path = scene
        .spool
        .session_dir(&scene.header.session)
        .join("results-000001.jsonl");
    let damaged = b"corrupt line\nmore data\n";
    std::fs::write(&path, damaged).unwrap();
    let writer = open_writer_on(
        &scene.spool,
        &scene.header,
        Limits::default(),
        TestSpace(8 << 30),
    )
    .unwrap();
    let store = Arc::new(scene.load_writer(writer).await);
    let sink = Arc::new(Sink(
        store.writer.dir().to_owned(),
        tokio::sync::Notify::new(),
    ));
    let engine = store
        .engine(
            EngineConfig::new(LocationId(2)),
            Arc::new(Timeout),
            sink.clone(),
        )
        .unwrap();
    let stop = CancellationToken::new();
    let run = tokio::spawn(engine.run(stop.clone()));
    tokio::time::timeout(Duration::from_secs(5), sink.1.notified())
        .await
        .unwrap();
    stop.cancel();
    run.await.unwrap().unwrap();
    assert!(Arc::into_inner(store).unwrap().seal().await.is_err());
    let session = scene.spool.read(&scene.header.session).unwrap();
    let snapshot = Recovery::read(&session, AT).unwrap();
    assert_eq!(snapshot.deliveries.len(), 1);
    assert!(snapshot.pending.is_empty());
    assert!(!session.is_sealed());
    assert_eq!(std::fs::read(path).unwrap(), damaged);
}

#[tokio::test]
async fn supervisor_logs_result_failure_before_quiet_engine_stops() {
    use crate::degraded::activation::{Gate, Replica};
    let scene = Scene::new().await;
    let id = scene.id;
    let replica = Replica::fixture(
        scene.db.clone(),
        scene.spool.clone(),
        scene.header.clone(),
        Arc::new(Fixed(AT)),
        Box::new(move |spool, header, limits| {
            let writer = spool.create(header, limits, TestSpace(8 << 30)).unwrap();
            std::fs::create_dir(writer.dir().join("results-000001.jsonl")).unwrap();
            writer
                .append_result(&CheckResult {
                    monitor: id,
                    location: LocationId(2),
                    started_at: AT,
                    elapsed: Duration::ZERO,
                    outcome: Outcome::Up { status: None },
                    tls_days_remaining: None,
                })
                .unwrap();
            Ok(writer)
        }),
    )
    .await;
    exercise_activation(
        &scene,
        replica,
        Gate::default(),
        ActivationCase::CaptureFailure,
    )
    .await;
}

#[tokio::test]
async fn finalization_logs_result_cause_even_when_seal_reports_another_failure() {
    use tracing::instrument::WithSubscriber;
    let scene = Scene::new().await;
    let writer = scene
        .spool
        .create(&scene.header, Limits::default(), TestSpace(8 << 30))
        .unwrap();
    let store = scene.load_writer(writer).await;
    let segment = store.writer.dir().join("results-000001.jsonl");
    let seal = store.writer.dir().join("SEALED");
    // The worker cannot create the segment and finalization cannot
    // create the seal. No supervisor watcher runs during shutdown.
    std::fs::create_dir(&segment).unwrap();
    std::fs::create_dir(&seal).unwrap();
    let cause = std::fs::File::create_new(&segment).unwrap_err();
    let seal_error = std::fs::File::create(&seal).unwrap_err();
    let path = scene._tmp.path().join("finalization.log");
    let log = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(Arc::new(std::fs::File::create(&path).unwrap()))
        .finish();
    store
        .append_result(&CheckResult {
            monitor: scene.id,
            location: LocationId(2),
            started_at: AT,
            elapsed: Duration::ZERO,
            outcome: Outcome::Up { status: None },
            tls_days_remaining: None,
        })
        .await
        .unwrap();
    let error = store.seal().with_subscriber(log).await.unwrap_err();
    let StorageError::Backend(error) = error else {
        panic!("expected seal failure")
    };
    assert!(
        matches!(error.downcast_ref::<AppendError>(), Some(AppendError::Failed(e)) if e.kind() == seal_error.kind())
    );
    let output = std::fs::read_to_string(path).unwrap();
    assert!(output.contains(&format!("error={cause}")), "{output}");
    assert_eq!(output.matches("journal_errors=1").count(), 1);
}

#[tokio::test]
async fn shutdown_reports_result_sync_failure_when_gap_sync_also_fails() {
    use tracing::instrument::WithSubscriber;
    for seal in [false, true] {
        let scene = Scene::new().await;
        let spool = uptimefish_spool::spool_with_failed_result_and_gap_sync(
            &scene._tmp.path().join("shutdown"),
        );
        // Keep the single result buffered until the finalizer forces a
        // sync. No periodic sync, capacity flush or watcher can report it.
        let limits = Limits {
            sync_interval: Duration::from_secs(3600),
            result_sync_bytes: u64::MAX,
            ..Limits::default()
        };
        let writer = spool
            .create(&scene.header, limits, TestSpace(8 << 30))
            .unwrap();
        let store = scene.load_writer(writer).await;
        store
            .append_result(&CheckResult {
                monitor: scene.id,
                location: LocationId(2),
                started_at: AT,
                elapsed: Duration::ZERO,
                outcome: Outcome::Up { status: None },
                tls_days_remaining: None,
            })
            .await
            .unwrap();
        assert!(store.writer.result_error().is_none());
        let path = scene._tmp.path().join("shutdown.log");
        let log = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(Arc::new(std::fs::File::create(&path).unwrap()))
            .finish();
        let error = async {
            if seal {
                store.seal().await
            } else {
                store.close().await
            }
        }
        .with_subscriber(log)
        .await
        .unwrap_err();
        let StorageError::Backend(error) = error else {
            panic!("expected gap sync failure")
        };
        assert!(matches!(error.downcast_ref::<AppendError>(),
            Some(AppendError::Failed(e)) if e.to_string() == "gap sync failed"));
        let output = std::fs::read_to_string(path).unwrap();
        assert_eq!(
            output.matches("error=result sync failed").count(),
            1,
            "{output}"
        );
        assert_eq!(output.matches("journal_errors=1").count(), 1, "{output}");
        assert!(!spool.read(&scene.header.session).unwrap().is_sealed());
    }
}

#[tokio::test]
async fn replay_preserves_maintenance_and_counts_normal_results_once() {
    use uptimefish_storage::{TimeRange, Uptime};
    let mut scene = Scene::new().await;
    scene.header.cluster_id = scene.db.spool_cluster_id().await.unwrap();
    let writer = scene
        .spool
        .create(&scene.header, Limits::default(), TestSpace(8 << 30))
        .unwrap();
    let store = scene.load_writer(writer).await;
    let mut result = CheckResult {
        monitor: scene.id,
        location: LocationId(2),
        started_at: AT,
        elapsed: Duration::ZERO,
        outcome: Outcome::Down {
            failure: Failure::Timeout,
        },
        tls_days_remaining: None,
    };
    store.append_maintenance_result(&result).await.unwrap();
    result.started_at = AT.saturating_add(Duration::from_secs(60));
    result.outcome = Outcome::Up { status: None };
    store.append_applied_result(&result).await.unwrap();
    store.seal().await.unwrap();
    let session = scene.spool.read(&scene.header.session).unwrap();
    let rows = session
        .results()
        .unwrap()
        .collect::<std::result::Result<Vec<_>, _>>()
        .unwrap();
    for expected in [2, 0] {
        assert_eq!(
            scene
                .db
                .replay_results(session.header(), &rows, AT)
                .await
                .unwrap(),
            expected
        );
    }
    let range = TimeRange::new(Timestamp::EPOCH, Timestamp::from_unix_millis(3_600_000));
    assert_eq!(
        scene
            .db
            .results(scene.account, scene.id, range, Page::first(10))
            .await
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        scene
            .db
            .uptime(scene.account, scene.id, range)
            .await
            .unwrap(),
        Uptime { checks: 1, up: 1 }
    );
}

#[tokio::test]
async fn sqlite_replays_outage_after_agent_returns_to_local_checks() {
    replay_after_agent_return(Scene::new().await, None).await;
}

#[tokio::test]
async fn postgres_replays_outage_after_agent_returns_to_local_checks() {
    let Ok(url) = std::env::var("UPTIMEFISH_TEST_POSTGRES_URL") else {
        return;
    };
    let schema = format!("agent_replay_{}", Key::random().unwrap());
    let pool = sqlx::PgPool::connect(&url).await.unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&pool)
        .await
        .unwrap();
    let sep = if url.contains('?') { '&' } else { '?' };
    let scoped = format!("{url}{sep}options[search_path]={schema}");
    let db = uptimefish_storage::PostgresStore::connect(&scoped)
        .await
        .unwrap();
    let barrier = sqlx::PgPool::connect(&scoped).await.unwrap();
    replay_after_agent_return(Scene::seed(Arc::new(db)).await, Some(&barrier)).await;
    barrier.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&pool)
        .await
        .unwrap();
}

async fn replay_after_agent_return(mut scene: Scene, pg: Option<&sqlx::PgPool>) {
    let agent = scene
        .db
        .create_agent(scene.account, "agent", AT)
        .await
        .unwrap();
    scene
        .db
        .set_monitor_location(scene.account, scene.id, Some(agent.id), AT)
        .await
        .unwrap();
    let up = MonitorState {
        status: Status::Up,
        since: Some(AT),
        ..MonitorState::new()
    };
    scene.db.save_state(scene.id, &up).await.unwrap();
    scene.header.cluster_id = scene.db.spool_cluster_id().await.unwrap();
    let snapshot = Snapshot::capture(&*scene.db, &mut scene.header)
        .await
        .unwrap();
    let writer = scene
        .spool
        .create(&scene.header, Limits::default(), SystemDisk)
        .unwrap();
    let outstanding = JournalStore::outstanding(&*scene.db, vec![]).await.unwrap();
    let store = JournalStore::from_snapshot(
        scene.db.clone(),
        writer,
        Arc::new(Fixed(AT)),
        None,
        outstanding,
        snapshot,
    )
    .await
    .unwrap();
    assert!(
        store
            .active_monitors_with_states()
            .await
            .unwrap()
            .is_empty()
    );
    scene
        .db
        .set_monitor_location(scene.account, scene.id, None, AT)
        .await
        .unwrap();
    let rows = store.active_monitors_with_states().await.unwrap();
    assert_eq!(rows[0].1, Some(up));
    let old = scene
        .db
        .at_replay_revision(scene.db.replay_revision().await.unwrap())
        .unwrap();
    store
        .open_incident(&scene.incident(), &scene.down(), None, Some(&scene.draft()))
        .await
        .unwrap();
    store.seal().await.unwrap();
    let session = scene.spool.read(&scene.header.session).unwrap();
    let records = session
        .transitions()
        .unwrap()
        .collect::<std::result::Result<Vec<_>, _>>()
        .unwrap();
    let replay = scene.db.replay_transitions(session.header(), &records, AT);
    let late = old.save_state(scene.id, &up);
    let outcome = if let Some(pool) = pg {
        // Hold the state row so replay stalls after locking the monitor.
        // The late writer must queue behind replay before reading its revision.
        let mut barrier = pool.begin().await.unwrap();
        sqlx::query("SELECT 1 FROM monitor_states WHERE monitor_id=$1 FOR UPDATE")
            .bind(scene.id.get() as i64)
            .fetch_one(&mut *barrier)
            .await
            .unwrap();
        let start = tokio::sync::Notify::new();
        let release = async {
            for depth in 1..=2 {
                tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        let blocked: bool = sqlx::query_scalar(
                            "SELECT EXISTS (SELECT 1 FROM pg_locks a
                             WHERE NOT a.granted AND pg_backend_pid() = ANY(pg_blocking_pids(a.pid))
                             AND ($1 = 1 OR EXISTS (SELECT 1 FROM pg_locks b
                                  WHERE NOT b.granted AND a.pid = ANY(pg_blocking_pids(b.pid)))))",
                        )
                        .bind(depth)
                        .fetch_one(&mut *barrier)
                        .await
                        .unwrap();
                        if blocked {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap();
                if depth == 1 {
                    start.notify_one();
                }
            }
            barrier.commit().await.unwrap();
        };
        let (applied, rejected, ()) = tokio::join!(
            replay,
            async {
                start.notified().await;
                late.await
            },
            release
        );
        assert!(applied.unwrap().is_empty());
        rejected
    } else {
        assert!(replay.await.unwrap().is_empty());
        late.await
    };
    assert!(matches!(
        outcome,
        Err(StorageError::Conflict(ConflictKind::Replayed))
    ));
    assert_eq!(scene.db.states().await.unwrap(), [(scene.id, scene.down())]);
    assert!(
        scene
            .db
            .open_incident_for(scene.account, scene.id)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        scene
            .db
            .monitor_outbox(scene.id, Page::first(10))
            .await
            .unwrap()
            .len(),
        1
    );
}

#[derive(Default)]
struct DrillSink(std::sync::atomic::AtomicUsize, tokio::sync::Notify);

#[async_trait]
impl Notifier for DrillSink {
    async fn send(&self, _: u64, _: &ChannelConfig, event: &Event) -> Result<(), DeliveryError> {
        assert!(matches!(event.kind, EventKind::Down { .. }));
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.1.notify_one();
        Ok(())
    }
    fn email_configured(&self) -> bool {
        false
    }
    async fn send_email(&self, _: u64, _: &OutgoingEmail) -> Result<(), DeliveryError> {
        unreachable!()
    }
}

#[tokio::test]
async fn losing_the_lease_replays_while_passive_without_a_second_notification() {
    use crate::degraded::activation::{Gate, Replica};
    let mut scene = Scene::new().await;
    scene.header.cluster_id = scene.db.spool_cluster_id().await.unwrap();
    let replica = Replica::fixture(
        scene.db.clone(),
        scene.spool.clone(),
        scene.header.clone(),
        Arc::new(Fixed(first_due(scene.id, Interval::MIN, AT))),
        Box::new(|spool, header, limits| {
            Ok(spool.create(header, limits, TestSpace(8 << 30)).unwrap())
        }),
    )
    .await;
    drill(&scene, replica, Gate::default(), scene.db.clone(), None).await;
}

async fn drill(
    scene: &Scene,
    replica: crate::degraded::activation::Replica,
    gate: crate::degraded::activation::Gate,
    db: Arc<dyn Storage>,
    held: Option<sqlx::pool::PoolConnection<sqlx::Postgres>>,
) {
    use crate::degraded::detect::Signal;
    use crate::events::CurrentEngine;
    use crate::supervisor::{Builder, supervise};
    use crate::witness::{Lease, WitnessState, peer::Poller};
    use tokio::{sync::watch, time::Instant};
    let active = held.is_some();
    let (publish, samples) = watch::channel(None);
    let signal = Signal {
        samples,
        silence: Default::default(),
        contact: Default::default(),
    };
    tokio::time::pause();
    for _ in 0..18 {
        signal.silence.observe(Poller::Regular, false);
        tokio::time::advance(Duration::from_secs(5)).await;
    }
    signal.silence.observe(Poller::Regular, false);
    tokio::time::resume();
    publish.send_replace(Some(Instant::now()));
    let (tx, witness) = watch::channel(WitnessState {
        lease: Lease::Held {
            epoch: 8,
            until: Instant::now() + Duration::from_secs(90),
        },
        reachable: Some(true),
        ..WitnessState::START
    });
    let (checking, checks) = watch::channel(false);
    let mut current = CurrentEngine::supervised(checks);
    current.journal = gate.clone();
    #[derive(Default)]
    struct Admission(std::sync::atomic::AtomicBool);
    #[async_trait]
    impl uptimefish_engine::LimitsSource for Admission {
        async fn limits(&self, _: uptimefish_storage::AccountId) -> uptimefish_core::Limits {
            uptimefish_core::Limits::UNLIMITED
        }
        fn admit_check(&self, _: &uptimefish_core::Check) -> bool {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            true
        }
    }
    let admission = Arc::new(Admission::default());
    let sink = Arc::new(DrillSink::default());
    let mut config = EngineConfig::new(LocationId(2));
    config.limits = admission.clone();
    config.sender = Some(SenderId::new("b").unwrap());
    let recovery = replica.recovery(gate.clone(), db.clone());
    let normal = Arc::new(DrillSink::default());
    let builder = Builder {
        witness: witness.clone(),
        storage: db.clone(),
        config,
        current: current.clone(),
        standby: Some((replica, signal)),
        checker: Arc::new(Timeout),
        standby_notifier: Some({
            let sink = sink.clone();
            Arc::new(move |_| sink.clone())
        }),
        dispatcher: normal.clone(),
        clock: Arc::new(Fixed(first_due(scene.id, Interval::MIN, AT))),
    };
    let shutdown = CancellationToken::new();
    let task = tokio::spawn(supervise(
        witness,
        builder,
        shutdown.clone(),
        checking,
        current.contact.clone(),
    ));
    tokio::time::timeout(Duration::from_secs(6), sink.1.notified())
        .await
        .unwrap();
    assert!(admission.0.load(std::sync::atomic::Ordering::SeqCst));
    assert!(gate.pending() && gate.hold_lease());
    let ids = recovery.spool.pending().unwrap();
    assert_eq!(ids.len(), 1);
    assert!(
        scene
            .db
            .open_incident_for(scene.account, scene.id)
            .await
            .unwrap()
            .is_none()
    );
    publish.send_replace(None);
    let restored = Instant::now();
    drop(held);
    if !active {
        tx.send_modify(|state| state.lease = Lease::NotHeld);
    }
    tokio::time::timeout(Duration::from_secs(if active { 48 } else { 8 }), async {
        while gate.pending() || (active && gate.hold_lease()) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    if active {
        assert!(restored.elapsed() >= Duration::from_secs(30));
        assert!(current.scheduling());
        tx.send_modify(|state| state.lease = Lease::NotHeld);
    }
    assert!(recovery.spool.pending().unwrap().is_empty());
    assert!(db.replay_finished(&ids[0]).await.unwrap());
    assert!(
        db.open_incident_for(scene.account, scene.id)
            .await
            .unwrap()
            .is_some()
    );
    let rows = db.monitor_outbox(scene.id, Page::first(10)).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].sent_at.is_some());
    assert!(db.newest_result_at(scene.id).await.unwrap().is_some());
    shutdown.cancel();
    task.await.unwrap().unwrap();
    assert_eq!(sink.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(normal.0.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[tokio::test]
async fn pending_startup_rejects_another_cluster_then_recovers_without_standby_config() {
    let mut scene = Scene::new().await;
    scene.header.cluster_id = scene.db.spool_cluster_id().await.unwrap();
    let store = scene.load(false).await;
    store
        .open_incident(&scene.incident(), &scene.down(), None, None)
        .await
        .unwrap();
    store.close().await.unwrap();
    let gate = crate::degraded::activation::Gate::default();
    gate.block();
    let other = Arc::new(SqliteStore::open_in_memory().await.unwrap());
    let recovery = crate::degraded::recovery::Recovery {
        cluster: scene.header.cluster_id.clone(),
        spool: scene.spool.clone(),
        db: other.clone(),
        gate: gate.clone(),
    };
    assert!(!recovery.reconcile(CancellationToken::new()).await.unwrap());
    assert!(gate.pending());
    drop(recovery);
    let root = scene.spool.root().to_owned();
    drop(scene.spool);
    assert!(
        crate::degraded::recovery::startup(root.clone(), other)
            .await
            .is_err()
    );
    assert!(
        !scene
            .db
            .replay_finished(&scene.header.session)
            .await
            .unwrap()
    );
    crate::degraded::recovery::startup(root.clone(), scene.db.clone())
        .await
        .unwrap();
    assert!(
        scene
            .db
            .replay_finished(&scene.header.session)
            .await
            .unwrap()
    );
    assert!(
        scene
            .db
            .open_incident_for(scene.account, scene.id)
            .await
            .unwrap()
            .is_some()
    );
    assert!(Spool::open(root).unwrap().pending().unwrap().is_empty());
}

#[derive(Default)]
struct Passing {
    events: std::sync::Mutex<Vec<&'static str>>,
    fail_first: std::sync::atomic::AtomicBool,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
    retrying: tokio::sync::Notify,
}
#[async_trait]
impl Probe for Passing {
    fn can_run(&self, _: &Check) -> bool {
        true
    }
    async fn check(&self, m: &Monitor, started_at: Timestamp) -> CheckResult {
        if self
            .fail_first
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            self.entered.notify_one();
            self.release.notified().await;
            return Timeout.check(m, started_at).await;
        }
        CheckResult {
            outcome: Outcome::Up { status: None },
            ..Timeout.check(m, started_at).await
        }
    }
}
#[async_trait]
impl Notifier for Passing {
    async fn send(&self, _: u64, _: &ChannelConfig, event: &Event) -> Result<(), DeliveryError> {
        if matches!(&event.kind, EventKind::Down { monitor, .. } if monitor.name == "unrelated") {
            self.retrying.notify_one();
            return Err(DeliveryError::RateLimited {
                retry_after: Some(Duration::from_secs(3600)),
            });
        }
        self.events.lock().unwrap().push(match event.kind {
            EventKind::Down { .. } => "down",
            EventKind::Recovered { .. } => "recovered",
            _ => unreachable!(),
        });
        Ok(())
    }
    fn email_configured(&self) -> bool {
        false
    }
    async fn send_email(&self, _: u64, _: &OutgoingEmail) -> Result<(), DeliveryError> {
        unreachable!()
    }
}

#[tokio::test]
async fn active_peer_reloads_replayed_down_and_claims_its_alert_before_recovery() {
    exercise_active_replay(false).await;
}

#[tokio::test]
async fn replay_survives_an_inflight_failure_and_an_unrelated_hour_long_retry() {
    exercise_active_replay(true).await;
}

async fn exercise_active_replay(racing: bool) {
    use crate::{
        events::CurrentEngine,
        supervisor::{Builder, supervise},
        witness::{Lease, WitnessState},
    };
    use tokio::{sync::watch, time::Instant};
    let mut scene = Scene::new().await;
    if racing {
        let mut monitor = scene
            .db
            .monitor(scene.account, scene.id)
            .await
            .unwrap()
            .monitor;
        monitor.failure_threshold = NonZeroU32::new(3).unwrap();
        scene
            .db
            .update_monitor(scene.account, &monitor, AT)
            .await
            .unwrap();
        monitor.name = "unrelated".into();
        monitor.paused = true;
        monitor.id = MonitorId(0);
        let other = scene
            .db
            .create_monitor(scene.account, &monitor, None, AT)
            .await
            .unwrap()
            .monitor
            .id;
        let channels = scene
            .db
            .monitor_channels(scene.account, scene.id)
            .await
            .unwrap();
        scene
            .db
            .set_monitor_channels(scene.account, other, &[channels[0].id])
            .await
            .unwrap();
        let incident = Incident {
            monitor: other,
            ..scene.incident()
        };
        let draft = NewOutbox {
            monitor_name: "unrelated".into(),
            ..scene.draft()
        };
        scene
            .db
            .open_incident(&incident, &scene.down(), Some(&draft))
            .await
            .unwrap();
    }
    let up = MonitorState {
        status: Status::Up,
        since: Some(AT),
        ..MonitorState::new()
    };
    scene.db.save_state(scene.id, &up).await.unwrap();
    scene.header.cluster_id = scene.db.spool_cluster_id().await.unwrap();
    scene.header.base_states.insert(scene.id, up);
    let store = scene.load(false).await;
    store
        .open_incident(&scene.incident(), &scene.down(), None, Some(&scene.draft()))
        .await
        .unwrap();
    store.seal().await.unwrap();

    let (_tx, witness) = watch::channel(WitnessState {
        lease: Lease::Held {
            epoch: 9,
            until: Instant::now() + Duration::from_secs(60),
        },
        reachable: Some(true),
        ..WitnessState::START
    });
    let (checking, checks) = watch::channel(false);
    let current = CurrentEngine::supervised(checks);
    let sink = Arc::new(Passing::default());
    let mut config = EngineConfig::new(LocationId(2));
    sink.fail_first
        .store(racing, std::sync::atomic::Ordering::SeqCst);
    config.shutdown_grace = Duration::from_millis(300);
    config.sender = Some(SenderId::random("a").unwrap());
    let now = first_due(scene.id, Interval::MIN, AT);
    let builder = Builder {
        witness: witness.clone(),
        storage: scene.db.clone(),
        config,
        current: current.clone(),
        standby: None,
        checker: sink.clone(),
        standby_notifier: None,
        dispatcher: sink.clone(),
        clock: Arc::new(Fixed(now)),
    };
    let shutdown = CancellationToken::new();
    let task = tokio::spawn(supervise(
        witness,
        builder,
        shutdown.clone(),
        checking,
        current.contact.clone(),
    ));
    tokio::time::timeout(Duration::from_secs(4), async {
        if racing {
            sink.entered.notified().await;
            sink.retrying.notified().await;
            return;
        }
        while !current.scheduling() || current.stats().checks_completed == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(sink.events.lock().unwrap().is_empty());
    let records = scene
        .spool
        .read(&scene.header.session)
        .unwrap()
        .transitions()
        .unwrap()
        .collect::<std::result::Result<Vec<_>, _>>()
        .unwrap();
    // Stop replay before the session receipt. An identical retry must
    // not trigger an additional reload.
    let baseline = scene.db.replay_revision().await.unwrap();
    for _ in 0..2 {
        assert!(
            scene
                .db
                .replay_transitions(&scene.header, &records, now)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(scene.db.replay_revision().await.unwrap(), baseline + 1);
    }
    if racing {
        // The previous engine's first failure would persist Up with one
        // failure. Release it after commit, before the five-second poll.
        sink.release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), async {
            while current.stats().check_results_stored == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let range =
            uptimefish_storage::TimeRange::new(AT, now.saturating_add(Duration::from_secs(1)));
        assert_eq!(
            scene
                .db
                .uptime(scene.account, scene.id, range)
                .await
                .unwrap(),
            uptimefish_storage::Uptime { checks: 1, up: 0 }
        );
        let history = scene
            .db
            .results(scene.account, scene.id, range, Page::first(10))
            .await
            .unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(
            scene
                .db
                .account_states(scene.account)
                .await
                .unwrap()
                .into_iter()
                .find(|(id, _)| *id == scene.id)
                .unwrap()
                .1
                .status,
            Status::Down
        );
    }
    tokio::time::timeout(Duration::from_secs(12), async {
        while sink.events.lock().unwrap().len() < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    shutdown.cancel();
    task.await.unwrap().unwrap();
    assert_eq!(*sink.events.lock().unwrap(), ["down", "recovered"]);
    assert!(
        scene
            .db
            .open_incident_for(scene.account, scene.id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        !scene
            .db
            .replay_finished(&scene.header.session)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn scheduling_with_failed_claims_does_not_release_the_replay_gate() {
    use crate::{
        events::CurrentEngine,
        supervisor::{Builder, Engines},
        witness::WitnessState,
    };
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("claim.db");
    let db = Arc::new(SqliteStore::open(&path).await.unwrap());
    db.ensure_default_account(AT).await.unwrap();
    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", path.display()))
        .await
        .unwrap();
    sqlx::query("CREATE TRIGGER refuse_claim BEFORE INSERT ON alert_outbox_claims BEGIN SELECT RAISE(FAIL,'claim unavailable'); END")
        .execute(&pool).await.unwrap();
    let (_tx, witness) = tokio::sync::watch::channel(WitnessState::START);
    let current = CurrentEngine::default();
    current.journal.replayed();
    let mut config = EngineConfig::new(LocationId(2));
    config.sender = Some(SenderId::new("replay-claim-test").unwrap());
    let mut builder = Builder {
        witness,
        storage: db,
        config,
        current: current.clone(),
        standby: None,
        checker: Arc::new(Timeout),
        standby_notifier: None,
        dispatcher: Arc::new(DrillSink::default()),
        clock: Arc::new(Fixed(AT)),
    };
    let stop = CancellationToken::new();
    let task = tokio::spawn(
        builder
            .start(stop.clone(), CancellationToken::new(), Some(7), false)
            .run,
    );
    tokio::time::timeout(Duration::from_secs(8), async {
        while !current.scheduling() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(current.journal.hold_lease());
    assert!(!current.get().unwrap().replay_claimed());
    sqlx::query("DROP TRIGGER refuse_claim")
        .execute(&pool)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(36), async {
        while current.journal.hold_lease() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    assert!(current.get().unwrap().replay_claimed());
    stop.cancel();
    task.await.unwrap().unwrap();
}
