//! Automatic recovery belongs to the supervisor. No writer is alive while
//! replay runs, and replay does not require permission to send alerts.

use super::{activation::Gate, replay};
use std::{sync::Arc, time::Duration};
use tokio::time::{Instant, MissedTickBehavior, interval, timeout};
use tokio_util::sync::CancellationToken;
use uptimefish_spool::Spool;
use uptimefish_storage::{Storage, StorageError};

const EVERY: Duration = Duration::from_secs(5);
const TIMEOUT: Duration = Duration::from_secs(3);
const STABLE: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub(crate) struct Recovery {
    pub spool: Spool,
    pub cluster: String,
    pub db: Arc<dyn Storage>,
    pub gate: Gate,
}

#[derive(Default)]
struct Window {
    first: Option<Instant>,
    last: Option<Instant>,
}

impl Window {
    fn observe(&mut self, now: Instant, matches: bool) -> bool {
        if !matches {
            *self = Self::default();
            return false;
        }
        if self
            .last
            .is_none_or(|last| now.duration_since(last) > EVERY + TIMEOUT)
        {
            self.first = Some(now);
        }
        self.last = Some(now);
        self.first
            .is_some_and(|first| now.duration_since(first) >= STABLE)
    }
}

impl Recovery {
    async fn matches(&self) -> bool {
        match timeout(TIMEOUT, self.db.replay_target()).await {
            Ok(Ok(id)) if id == self.cluster => true,
            Ok(Ok(_)) => {
                tracing::error!(
                    "primary and standby cluster identities differ; refusing automatic replay"
                );
                false
            }
            _ => false,
        }
    }

    /// Pin this future for the entire run. Witness renewals must not
    /// reset the timer, and a delayed probe cannot bridge a missing sample.
    pub async fn stable(&self) {
        let mut window = Window::default();
        let mut timer = interval(EVERY);
        timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            timer.tick().await;
            let healthy = self.matches().await;
            if window.observe(Instant::now(), healthy) {
                return;
            }
        }
    }

    /// A sealed or interrupted replay stays gated on failure. The outage
    /// detector and writer checks decide whether an unsealed run can resume.
    pub async fn reconcile(&self, shutdown: CancellationToken) -> Result<bool, StorageError> {
        if !self.matches().await {
            return Ok(false);
        }
        apply(self.spool.clone(), self.db.clone(), shutdown).await?;
        self.gate.replayed();
        Ok(true)
    }
}

fn backend(error: impl std::error::Error + Send + Sync + 'static) -> StorageError {
    StorageError::Backend(Box::new(error))
}

// A full result history can be gigabytes. Keep file scans and syncs off
// the async workers renewing the witness lease. Join even on shutdown.
async fn apply(
    spool: Spool,
    db: Arc<dyn Storage>,
    shutdown: CancellationToken,
) -> Result<(), StorageError> {
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        runtime.block_on(async {
            tokio::select! {
                biased;
                () = shutdown.cancelled() => return Err(StorageError::Invalid("replay interrupted by shutdown")),
                result = replay::run(&spool, &*db, None, false, false, false) => {
                    let summary = result.map_err(backend)?;
                    tracing::info!(%summary, "automatic standby replay complete");
                }
            }
            // A previous attempt may have renamed the last session but
            // failed syncing the archive. The open spool lock spans retries.
            #[cfg(unix)]
            {
                let archive = spool.root().join("replayed");
                if archive.try_exists().map_err(backend)? {
                    for dir in [archive, spool.root().join("sessions")] {
                        std::fs::File::open(dir).and_then(|file| file.sync_all()).map_err(backend)?;
                    }
                }
            }
            Ok(())
        })
    }).await.map_err(backend)?
}

/// Prefer the primary only for a pending journal and only if the
/// non-migrating pool verifies schema, account and writability.
pub async fn bootstrap(
    root: &std::path::Path,
    url: &crate::config::DatabaseUrl,
) -> Result<Option<(uptimefish_storage::PostgresStore, String)>, StorageError> {
    let crate::config::DatabaseUrl::Postgres(url) = url else {
        return Ok(None);
    };
    if !root.try_exists().map_err(backend)?
        || Spool::open(root)
            .map_err(backend)?
            .pending()
            .map_err(backend)?
            .is_empty()
    {
        return Ok(None);
    }
    let db = uptimefish_storage::PostgresStore::connect_lazy_verified(url.expose())?;
    match timeout(TIMEOUT, db.replay_target()).await {
        Ok(Ok(cluster)) => Ok(Some((db, cluster))),
        _ => Ok(None),
    }
}

/// Removing standby_url must not let a pending session bypass recovery.
pub async fn startup(root: std::path::PathBuf, db: Arc<dyn Storage>) -> Result<(), StorageError> {
    if !root.try_exists().map_err(backend)? {
        return Ok(());
    }
    let spool = Spool::open(root).map_err(backend)?;
    if !spool.pending().map_err(backend)?.is_empty() {
        db.replay_target().await?;
        apply(spool, db, CancellationToken::new()).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn thirty_seconds_require_continuous_matching_samples() {
        let start = Instant::now();
        let mut window = Window::default();
        for s in (0..30).step_by(5) {
            assert!(!window.observe(start + Duration::from_secs(s), true));
        }
        assert!(!window.observe(start + STABLE, false));
        for s in (35..65).step_by(5) {
            assert!(!window.observe(start + Duration::from_secs(s), true));
        }
        for s in (70..100).step_by(5) {
            assert!(!window.observe(start + Duration::from_secs(s), true));
        }
        assert!(window.observe(start + Duration::from_secs(100), true));
    }
}
