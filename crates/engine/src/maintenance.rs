//! Periodic pruning of expired data.

use std::sync::Arc;
use std::time::Duration;

use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use uptimefish_core::Timestamp;
use uptimefish_storage::{OUTBOX_REPLAY_WINDOW, month_bounds};

use crate::config::Retention;
use crate::engine::Shared;
use crate::store::Store;

/// How long an agent's batch ids are remembered. Far longer than the hour
/// within which a result is accepted, so a batch sent again is always
/// recognised while any of it could still be taken.
pub(crate) const AGENT_BATCH_RETENTION: Duration = Duration::from_secs(86_400);

/// Prunes once at startup, then every `maintenance_interval`.
pub(crate) async fn run(shared: Arc<Shared>, stop: CancellationToken) {
    let mut ticker = tokio::time::interval(shared.config.maintenance_interval);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            biased;
            () = stop.cancelled() => return,
            _ = ticker.tick() => {}
        }
        prune(&*shared.store, shared.clock.now(), &shared.config.retention).await;
    }
}

/// Deletes results, rollups, delivery log entries, alert outbox rows,
/// unconfirmed subscribers and agents' batch ids older than their
/// retention, and expired sessions. Each step runs even if another fails.
///
/// Deliveries from the current UTC month are always kept, whatever the
/// retention, because they are the count behind the monthly email limit.
/// Outbox rows are kept as long as the delivery log, and never less than
/// [`OUTBOX_REPLAY_WINDOW`], so no row is pruned while it could still be
/// sent. Rows pruned that were never sent are logged.
pub(crate) async fn prune(store: &dyn Store, now: Timestamp, retention: &Retention) {
    match store
        .prune_outbox(before(now, retention.deliveries.max(OUTBOX_REPLAY_WINDOW)))
        .await
    {
        Ok(pruned) if pruned.unsent > 0 => tracing::warn!(
            deleted = pruned.deleted,
            never_sent = pruned.unsent,
            "pruned expired alert outbox rows, some of them never sent"
        ),
        Ok(pruned) if pruned.deleted > 0 => tracing::info!(
            what = "alert outbox rows",
            deleted = pruned.deleted,
            "pruned expired data"
        ),
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(what = "alert outbox rows", %error, "could not prune expired data");
        }
    }
    let results = store.prune_results(before(now, retention.results)).await;
    let rollups = store.prune_rollups(before(now, retention.rollups)).await;
    let (month_start, _) = month_bounds(now);
    let deliveries = store
        .prune_deliveries(before(now, retention.deliveries).min(month_start))
        .await;
    let sessions = store.prune_sessions(now).await;
    let subscribers = store
        .prune_unconfirmed_subscribers(before(now, retention.unconfirmed_subscribers))
        .await;
    let batches = store
        .prune_agent_batches(before(now, AGENT_BATCH_RETENTION))
        .await;
    for (what, outcome) in [
        ("results", results),
        ("rollups", rollups),
        ("deliveries", deliveries),
        ("sessions", sessions),
        ("unconfirmed subscribers", subscribers),
        ("agent batch ids", batches),
    ] {
        match outcome {
            Ok(0) => {}
            Ok(deleted) => tracing::info!(what, deleted, "pruned expired data"),
            Err(error) => tracing::warn!(what, %error, "could not prune expired data"),
        }
    }
}

fn before(now: Timestamp, keep: Duration) -> Timestamp {
    let keep = i64::try_from(keep.as_millis()).unwrap_or(i64::MAX);
    Timestamp::from_unix_millis(now.as_unix_millis().saturating_sub(keep))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cutoffs_saturate() {
        let now = Timestamp::from_unix_millis(10_000);
        assert_eq!(
            before(now, Duration::from_secs(4)),
            Timestamp::from_unix_millis(6_000)
        );
        assert_eq!(
            before(Timestamp::from_unix_millis(i64::MIN + 1), Duration::MAX),
            Timestamp::from_unix_millis(i64::MIN)
        );
    }
}
