//! Applying journal records and their receipts in the same transaction.

use super::{Conn, Store, ms};
use crate::{Result, StorageError};
use std::fmt::Write;
use uptimefish_core::Timestamp;
use uptimefish_spool::{Header, ResultEntry};

pub(super) async fn cluster(conn: &mut Conn) -> Result<String> {
    let bytes: Option<Vec<u8>> =
        sqlx::query_scalar("SELECT value FROM server_secrets WHERE name = 'cluster_id'")
            .fetch_optional(conn)
            .await?;
    let Some(bytes) = bytes.filter(|id| id.len() == 16) else {
        return Err(StorageError::Invalid("missing or invalid cluster identity"));
    };
    let mut id = String::with_capacity(32);
    for byte in bytes {
        write!(&mut id, "{byte:02x}").expect("writing to a string");
    }
    Ok(id)
}

pub(super) async fn results(
    store: &Store,
    header: &Header,
    batch: &[ResultEntry],
    now: Timestamp,
) -> Result<u64> {
    if batch.len() > 1000 {
        return Err(StorageError::Invalid(
            "too many journal results in one transaction",
        ));
    }
    let mut ordered: Vec<_> = batch.iter().collect();
    ordered.sort_unstable_by_key(|e| (e.segment, e.offset));
    if ordered
        .windows(2)
        .any(|w| (w[0].segment, w[0].offset) == (w[1].segment, w[1].offset))
        || ordered
            .iter()
            .any(|e| e.segment == 0 || e.result.location.is_agent())
    {
        return Err(StorageError::Invalid(
            "invalid journal result position or location",
        ));
    }
    let mut tx = store.begin_write().await?;
    if cluster(&mut tx).await? != header.cluster_id {
        return Err(StorageError::Invalid(
            "journal belongs to a different database",
        ));
    }
    // Lock receipts by position first, then take the same monitor and
    // hourly rollup lock order as ordinary check batches.
    let session = header.session.as_str();
    let mut fresh = Vec::new();
    for entry in ordered {
        let key = format!("{session}:results:{}:{}", entry.segment, entry.offset);
        let claimed = sqlx::query(
            "INSERT INTO spool_applied (key, session, kind, applied_at) \
             VALUES ($1, $2, 'results', $3) ON CONFLICT (key) DO NOTHING",
        )
        .bind(key)
        .bind(session)
        .bind(ms(now))
        .execute(&mut *tx)
        .await?;
        if claimed.rows_affected() == 1 {
            fresh.push(entry);
        }
    }
    fresh.sort_by_key(|e| (e.result.monitor, e.result.started_at));
    for entry in &fresh {
        super::results::append(&mut tx, &entry.result, entry.maintenance).await?;
    }
    tx.commit().await?;
    Ok(fresh.len() as u64)
}
