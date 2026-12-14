//! Node B's read-only input and single-writer session boundary.
//! An unsealed session belongs to a crashed engine. A sealed session
//! must go through replay before a normal engine may use the primary.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use sqlx::{PgPool, postgres::PgPoolOptions};
use uptimefish_core::{MonitorId, Timestamp};
use uptimefish_engine::Clock;
use uptimefish_notify::SUBSCRIBER_LINK_SECRET;
use uptimefish_spool::{Header, Limits, Spool, Standby, SystemDisk, Writer};
use uptimefish_storage::{OutboxEntry, Page, PostgresStore, Result, Storage, StorageError};

use super::store::{JournalStore, runnable};

#[derive(Debug, Default, Clone)]
pub(crate) struct Gate(Arc<AtomicBool>);

impl Gate {
    pub(crate) fn pending(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    pub(crate) fn block(&self) {
        self.0.store(true, Ordering::Release);
    }
}

#[derive(Clone)]
pub(crate) struct Replica {
    pool: PgPool,
    cluster: String,
    spool: Spool,
}

fn backend(error: impl std::error::Error + Send + Sync + 'static) -> StorageError {
    StorageError::Backend(Box::new(error))
}

impl Replica {
    pub(crate) async fn configure(url: &str, root: PathBuf, gate: &Gate) -> Result<Option<Self>> {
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
            .connect(url)
            .await?;
        // Until the lineage migration, standby_url supports cold start
        // and detection only. Never invent a replay identity locally.
        let cluster: Option<String> = sqlx::query_scalar(
            "SELECT encode(value, 'hex') FROM server_secrets WHERE name = 'cluster_id'",
        )
        .fetch_optional(&pool)
        .await?;
        let Some(cluster) = cluster else {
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
        }))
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

    pub(crate) async fn load(
        &self,
        epoch: Option<u64>,
        clock: Arc<dyn Clock>,
        gate: &Gate,
    ) -> Result<JournalStore> {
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
        for (record, state) in db.active_monitors_with_states().await? {
            if !runnable(&record) {
                header.suspended.push(record.monitor.id);
            } else if let Some(state) = state {
                header.base_states.insert(record.monitor.id, state);
            }
        }
        let links =
            sqlx::query_scalar::<_, Vec<u8>>("SELECT value FROM server_secrets WHERE name = $1")
                .bind(SUBSCRIBER_LINK_SECRET)
                .fetch_optional(&self.pool)
                .await?;
        let rows = self.outstanding(&db, now).await?;
        header.standby = self.metadata().await?;
        let spool = self.spool.clone();
        let gate = gate.clone();
        let writer = tokio::task::spawn_blocking(move || {
            let writer = open_writer(&spool, &header)?;
            gate.block();
            Ok::<_, StorageError>(writer)
        })
        .await
        .map_err(backend)??;
        JournalStore::load(Arc::new(db), writer, clock, links, rows).await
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

fn open_writer(spool: &Spool, header: &Header) -> Result<Writer> {
    let limits = Limits {
        max_result_bytes: 0,
        ..Limits::default()
    };
    match spool.pending().map_err(backend)?.as_slice() {
        [] => spool.create(header, limits, SystemDisk).map_err(backend),
        [id] => {
            let session = spool.read(id).map_err(backend)?;
            if session.header().cluster_id != header.cluster_id || session.header().node != "b" {
                return Err(StorageError::Invalid(
                    "pending journal belongs to another cluster or node",
                ));
            }
            if session.is_sealed() {
                return Err(StorageError::Invalid("sealed journal awaits replay"));
            }
            spool.reopen(id, limits, SystemDisk).map_err(backend)
        }
        _ => Err(StorageError::Invalid(
            "multiple pending journals await replay",
        )),
    }
}
