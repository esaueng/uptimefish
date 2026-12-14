//! Node B's read-only input and single-writer session boundary.
//! An unsealed session belongs to a crashed engine. A sealed session
//! must go through replay before a normal engine may use the primary.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use sqlx::{PgPool, postgres::PgPoolOptions};
use uptimefish_core::{MonitorId, Timestamp};
use uptimefish_engine::Clock;
use uptimefish_notify::SUBSCRIBER_LINK_SECRET;
use uptimefish_spool::{Header, Limits, Spool, Standby, SystemDisk, Writer};
use uptimefish_storage::{OutboxEntry, Page, PostgresStore, Result, Storage, StorageError};

use super::store::{JournalStore, Outstanding, Snapshot};

#[derive(Debug, Default, Clone)]
pub(crate) struct Gate(Arc<AtomicU8>);

impl Gate {
    const OPEN: u8 = 0;
    const PENDING: u8 = 1;
    const REPLAYED: u8 = 2;

    pub(crate) fn pending(&self) -> bool {
        self.0.load(Ordering::Acquire) == Self::PENDING
    }

    // REPLAYED admits the normal engine but defers voluntary hand-back
    // until it has claimed outstanding alerts and begun scheduling.
    pub(crate) fn replayed(&self) {
        self.0.store(Self::REPLAYED, Ordering::Release);
    }

    pub(crate) fn hold_lease(&self) -> bool {
        self.0.load(Ordering::Acquire) != Self::OPEN
    }

    pub(crate) fn started(&self) {
        let _ = self.0.compare_exchange(
            Self::REPLAYED,
            Self::OPEN,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    pub(crate) fn block(&self) {
        self.0.store(Self::PENDING, Ordering::Release);
    }
}

#[derive(Clone)]
pub(crate) struct Replica {
    pool: PgPool,
    cluster: String,
    spool: Spool,
    limits: Limits,
    #[cfg(test)]
    fixture: Option<Arc<std::sync::Mutex<Option<Prepared>>>>,
}

fn backend(error: impl std::error::Error + Send + Sync + 'static) -> StorageError {
    StorageError::Backend(Box::new(error))
}

impl Replica {
    pub(crate) async fn configure(
        url: &str,
        root: PathBuf,
        gate: &Gate,
        limits: Limits,
        primary_cluster: Option<String>,
    ) -> Result<Option<Self>> {
        let pool = PgPoolOptions::new()
            .acquire_timeout(Duration::from_secs(3))
            .after_connect(|conn, _| {
                Box::pin(async move {
                    sqlx::query("SET default_transaction_read_only = on")
                        .execute(conn)
                        .await?;
                    Ok(())
                })
            })
            .connect_lazy(url)?;
        // Only the primary migration can establish the lineage. Never
        // invent a replay identity on the standby.
        // Recovery may bootstrap on the verified primary. prepare()
        // independently verifies the standby schema, lineage and recovery
        // state before it can ever supply monitors.
        let cluster: Option<String> = match primary_cluster {
            Some(cluster) => Some(cluster),
            None => {
                sqlx::query_scalar(
                    "SELECT encode(value, 'hex') FROM server_secrets WHERE name = 'cluster_id'",
                )
                .fetch_optional(&pool)
                .await?
            }
        };
        let Some(cluster) = cluster else {
            // A standby missing its identity cannot establish ownership of an
            // existing journal. Refuse startup rather than bypass replay.
            tokio::task::spawn_blocking(move || check_empty_spool(root))
                .await
                .map_err(backend)??;
            return Ok(None);
        };
        if cluster.len() != 32 {
            return Err(StorageError::Invalid("invalid standby cluster identity"));
        }
        let (spool, pending) = tokio::task::spawn_blocking(move || {
            let spool = Spool::open(root)?;
            let pending = !spool.pending()?.is_empty();
            Ok::<_, uptimefish_spool::SpoolError>((spool, pending))
        })
        .await
        .map_err(backend)?
        .map_err(backend)?;
        if pending {
            gate.block();
        }
        Ok(Some(Self {
            pool,
            cluster,
            spool,
            limits,
            #[cfg(test)]
            fixture: None,
        }))
    }

    pub(crate) fn recovery(&self, gate: Gate, db: Arc<dyn Storage>) -> super::recovery::Recovery {
        super::recovery::Recovery {
            spool: self.spool.clone(),
            cluster: self.cluster.clone(),
            gate,
            db,
        }
    }

    async fn metadata(&self) -> Result<Standby> {
        let (lsn, at): (String, i64) = sqlx::query_as(
            "SELECT pg_last_wal_replay_lsn()::text,
                    (extract(epoch FROM pg_last_xact_replay_timestamp()) * 1000)::bigint
             FROM server_secrets WHERE name = 'cluster_id' AND encode(value,'hex') = $1
             AND pg_is_in_recovery()",
        )
        .bind(&self.cluster)
        .fetch_one(&self.pool)
        .await?;
        Ok(Standby {
            replay_lsn: lsn,
            replay_at: Timestamp::from_unix_millis(at),
        })
    }

    #[cfg(test)]
    pub(crate) async fn load(
        &self,
        epoch: Option<u64>,
        clock: Arc<dyn Clock>,
        gate: &Gate,
    ) -> Result<JournalStore> {
        self.prepare(epoch, clock)
            .await?
            .open(gate, || true, || true)
            .await?
            .ok_or(StorageError::Invalid("cancelled test activation"))
    }

    pub(crate) async fn prepare(
        &self,
        epoch: Option<u64>,
        clock: Arc<dyn Clock>,
    ) -> Result<Prepared> {
        #[cfg(test)]
        if let Some(fixture) = &self.fixture {
            return Ok(fixture.lock().unwrap().take().expect("one activation"));
        }
        let db = PostgresStore::from_pool_verified(self.pool.clone()).await?;
        let now = clock.now();
        let mut header = Header::new(
            "b",
            epoch,
            now,
            env!("CARGO_PKG_VERSION"),
            self.cluster.clone(),
            self.metadata().await?,
        )
        .map_err(backend)?;
        let links =
            sqlx::query_scalar::<_, Vec<u8>>("SELECT value FROM server_secrets WHERE name = $1")
                .bind(SUBSCRIBER_LINK_SECRET)
                .fetch_optional(&self.pool)
                .await?;
        let rows = self.outstanding(&db, now).await?;
        let outstanding = JournalStore::outstanding(&db, rows).await?;
        let snapshot = Snapshot::capture(&db, &mut header).await?;
        header.standby = self.metadata().await?;
        Ok(Prepared {
            #[cfg(test)]
            opener: Box::new(open_writer),
            db: Arc::new(db),
            spool: self.spool.clone(),
            limits: self.limits.clone(),
            header,
            clock,
            links,
            outstanding,
            snapshot,
        })
    }

    async fn outstanding(&self, db: &dyn Storage, now: Timestamp) -> Result<Vec<OutboxEntry>> {
        let window =
            i64::try_from(uptimefish_storage::OUTBOX_REPLAY_WINDOW.as_millis()).unwrap_or(i64::MAX);
        let cutoff = now.as_unix_millis().saturating_sub(window);
        let ids = sqlx::query_as::<_, (i64, i64)>(
            "SELECT monitor_id, min(id) FROM alert_outbox
             WHERE sent_at IS NULL AND expired_at IS NULL AND created_at >= $1
             GROUP BY monitor_id ORDER BY monitor_id",
        )
        .bind(cutoff)
        .fetch_all(&self.pool)
        .await?;
        let mut rows = Vec::new();
        for (id, oldest) in ids {
            let oldest = u64::try_from(oldest).map_err(backend)?;
            let id = MonitorId(id.try_into().map_err(backend)?);
            let mut page = Page::first(256);
            loop {
                let batch = db.monitor_outbox(id, page).await?;
                let done = batch.len() < page.limit as usize
                    || batch.last().is_some_and(|r| r.id.get() <= oldest);
                rows.extend(
                    batch
                        .into_iter()
                        .filter(|r| r.sent_at.is_none() && r.expired_at.is_none()),
                );
                if done {
                    break;
                }
                page.offset += u64::from(page.limit);
            }
        }
        rows.sort_by_key(|row| row.id);
        rows.dedup_by_key(|row| row.id);
        Ok(rows)
    }
}

fn open_writer(spool: &Spool, header: &Header, limits: Limits) -> Result<Writer> {
    open_writer_on(spool, header, limits, SystemDisk)
}

pub(super) fn open_writer_on(
    spool: &Spool,
    header: &Header,
    limits: Limits,
    disk: impl uptimefish_spool::DiskSpace,
) -> Result<Writer> {
    match spool.pending().map_err(backend)?.as_slice() {
        [] => spool.create(header, limits, disk).map_err(backend),
        [id] => {
            let session = spool.read(id).map_err(backend)?;
            if session.header().cluster_id != header.cluster_id || session.header().node != "b" {
                return Err(StorageError::Invalid(
                    "pending journal belongs to another cluster or node",
                ));
            }
            if session
                .dir()
                .join(super::replay::REPLAYING)
                .try_exists()
                .map_err(backend)?
            {
                return Err(StorageError::Invalid(
                    "interrupted replay must finish before monitoring",
                ));
            }
            if session.is_sealed() {
                return Err(StorageError::Invalid("sealed journal awaits replay"));
            }
            spool
                .reopen_for_monitoring(id, limits, disk)
                .map_err(backend)
        }
        _ => Err(StorageError::Invalid(
            "multiple pending journals await replay",
        )),
    }
}

fn check_empty_spool(root: PathBuf) -> Result<()> {
    if root.try_exists().map_err(backend)? {
        let spool = Spool::open(root).map_err(backend)?;
        if !spool.pending().map_err(backend)?.is_empty() {
            return Err(StorageError::Invalid(
                "pending journal requires replay support and a verified cluster identity",
            ));
        }
    }
    Ok(())
}

pub(crate) struct Prepared {
    db: Arc<dyn Storage>,
    #[cfg(test)]
    opener: TestOpener,
    limits: Limits,
    spool: Spool,
    header: Header,
    clock: Arc<dyn Clock>,
    links: Option<Vec<u8>>,
    outstanding: Outstanding,
    snapshot: Snapshot,
}

#[cfg(test)]
type TestOpener = Box<dyn FnOnce(&Spool, &Header, Limits) -> Result<Writer> + Send>;

#[cfg(test)]
impl Replica {
    pub(super) async fn fixture(
        db: Arc<dyn Storage>,
        spool: Spool,
        header: Header,
        clock: Arc<dyn Clock>,
        opener: TestOpener,
    ) -> Self {
        let cluster = header.cluster_id.clone();
        let prepared = Prepared {
            snapshot: Snapshot::read(&*db).await.unwrap(),
            outstanding: JournalStore::outstanding(&*db, vec![]).await.unwrap(),
            db,
            spool: spool.clone(),
            limits: Limits::default(),
            header,
            clock,
            links: None,
            opener,
        };
        Self {
            pool: PgPoolOptions::new()
                .connect_lazy("postgres://localhost")
                .unwrap(),
            cluster,
            spool,
            limits: Limits::default(),
            fixture: Some(Arc::new(std::sync::Mutex::new(Some(prepared)))),
        }
    }
}

impl Prepared {
    // No database waits after publishing the session. Once the blocking
    // create starts, join it even on handover and settle its writer.
    pub(crate) async fn open(
        self,
        gate: &Gate,
        permitted: impl Fn() -> bool,
        eligible: impl Fn() -> bool,
    ) -> Result<Option<JournalStore>> {
        let Self {
            #[cfg(test)]
            opener,
            limits,
            db,
            spool,
            header,
            clock,
            links,
            outstanding,
            snapshot,
        } = self;
        #[cfg(not(test))]
        let opener = open_writer;
        // Publication precedes writer thread startup. Even an error may
        // leave a durable session, so unblock only on proven absence.
        gate.block();
        let publication = gate.clone();
        let (writer, created, spool, id) = tokio::task::spawn_blocking(move || {
            let created = spool.pending().map_err(backend)?.is_empty();
            let writer = opener(&spool, &header, limits).inspect_err(|_| {
                if spool.pending().is_ok_and(|sessions| sessions.is_empty()) {
                    publication.0.store(Gate::OPEN, Ordering::Release);
                }
            })?;
            Ok::<_, StorageError>((writer, created, spool, header.session))
        })
        .await
        .map_err(backend)??;
        let store =
            JournalStore::from_snapshot(db, writer, clock, links, outstanding, snapshot).await?;
        let authorized = permitted();
        if !authorized || !eligible() {
            if authorized && !created {
                // A missed detector sample is not a handover. Leave a
                // recovered session resumable for the next fresh sample.
                store.close().await?;
                return Ok(None);
            }
            store.seal().await?;
            if created {
                // No engine ever saw this new session. Its only possible
                // records are copies of the standby's own outstanding rows.
                tokio::task::spawn_blocking(move || {
                    spool.finish(&id, uptimefish_spool::Finish::Discarded)
                })
                .await
                .map_err(backend)?
                .map_err(backend)?;
                gate.0.store(Gate::OPEN, Ordering::Release);
            }
            return Ok(None);
        }
        Ok(Some(store))
    }
}

#[tokio::test]
async fn missing_identity_refuses_pending_session_only() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("legacy");
    check_empty_spool(root.clone()).unwrap();
    assert!(!root.exists());
    let header = Header::new(
        "b",
        Some(7),
        Timestamp::EPOCH,
        "test",
        "abcd",
        Standby {
            replay_lsn: "0/10".into(),
            replay_at: Timestamp::EPOCH,
        },
    )
    .unwrap();
    drop(Spool::open(&root).unwrap());
    check_empty_spool(root.clone()).unwrap();
    let spool = Spool::open(&root).unwrap();
    let writer = open_writer(&spool, &header, Limits::default()).unwrap();
    writer.close().await.unwrap();
    let marker = spool
        .session_dir(&header.session)
        .join(super::replay::REPLAYING);
    std::fs::write(&marker, b"").unwrap();
    assert!(open_writer(&spool, &header, Limits::default()).is_err());
    drop(spool);
    assert!(matches!(
        check_empty_spool(root.clone()),
        Err(StorageError::Invalid(_))
    ));
}
