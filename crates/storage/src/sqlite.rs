//! The SQLite backend, for self-hosting.
//!
//! One database file next to the binary. Connections use write-ahead
//! logging, so the dashboard reads while the engine writes, foreign keys (off
//! by default in SQLite), and a busy timeout, so a writer waits for another
//! instead of failing. Write transactions start with `BEGIN IMMEDIATE`, which
//! takes the write lock up front and so cannot fail halfway with a deadlock.

use std::path::Path;
use std::time::Duration;

use sqlx::migrate::Migrator;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};

use crate::error::Result;

type Db = sqlx::Sqlite;
const REPLAY_WRITABLE: &str = "SELECT 1";
const BEGIN_WRITE: &str = "BEGIN IMMEDIATE";
// Row locks are not needed: `BEGIN IMMEDIATE` already makes write
// transactions run one at a time.
const LOCK_MONITOR: &str = "SELECT 1 FROM monitors WHERE id = $1";
const SHARE_MONITOR: &str = "SELECT 1 FROM monitors WHERE id = $1";
const LOCK_MONITOR_LOCATION: &str = "SELECT location_id FROM monitors WHERE id = $1";
const LOCK_PAGE: &str = "SELECT 1 FROM status_pages WHERE id = $1";
const LOCK_USERS: &str = "SELECT 1";
const LOCK_SUBSCRIBER: &str = "SELECT 1 FROM status_page_subscribers WHERE id = $1";
const LOCK_MAINTENANCE: &str = "SELECT 1 FROM maintenance_windows WHERE id = $1";
const LOCK_AGENT: &str = "SELECT 1 FROM agents WHERE id = $1";
const LOCK_AGENT_RESULTS: &str = "SELECT $1, $2";
const LOCK_STATE: &str = "SELECT state FROM monitor_states WHERE monitor_id = $1";
const LOCK_TO_DELETE: &str = "";
const LOCK_TO_UPDATE: &str = "";
const LOCK_TO_SHARE: &str = "";
const PRUNE_ROLLUPS: &str = "DELETE FROM check_rollups WHERE hour_start < $1";
// Only this prune looks at results across monitors, so instead of an index on
// started_at alone, which every check would have to write, it goes monitor by
// monitor through check_results_monitor_time.
const PRUNE_RESULTS: &str = "DELETE FROM check_results \
     WHERE monitor_id IN (SELECT id FROM monitors) AND started_at < $1";
const PRUNE_IN_SLICES: bool = true;
// Deletes some of monitor $1's results, at most $2. SQLite has one writer at
// a time, so a monitor's months of results go in many short transactions
// rather than in one that keeps checks from being stored.
const DELETE_SOME_RESULTS: Option<&str> = Some(
    "DELETE FROM check_results WHERE id IN (SELECT id FROM check_results \
     WHERE monitor_id = $1 ORDER BY started_at LIMIT $2)",
);

/// The database's clock in Unix milliseconds, for claims (see
/// [`ClaimClock`](crate::ClaimClock)). Claims run in a `BEGIN IMMEDIATE`
/// transaction, which first waits (up to the busy timeout) for the one
/// write lock, so this is read after any wait; SQLite reads `'now'` once
/// per statement step. Rounded, as `unixepoch('subsec')` is a float of
/// seconds.
macro_rules! clock_ms {
    () => {
        "CAST(round(unixepoch('subsec') * 1000) AS INTEGER)"
    };
}

/// Nothing: `BEGIN IMMEDIATE` already makes claims run one at a time.
macro_rules! skip_locked {
    () => {
        ""
    };
}

/// Joins each hour `h` to the results `r` that meet `$results`, up to and
/// including the `WHERE` or `AND` before the conditions on the hours. SQLite
/// joins a `CROSS JOIN` in the order written, so it looks up one hour's
/// results after another.
macro_rules! for_each_hour {
    ($results:literal) => {
        concat!("CROSS JOIN check_results r WHERE ", $results, " AND")
    };
}

// The shared SQL implementation, compiled once per backend on purpose.
#[allow(clippy::duplicate_mod)]
#[path = "sql/mod.rs"]
mod sql;

pub use sql::Store as SqliteStore;

static MIGRATOR: Migrator = sqlx::migrate!("./migrations/sqlite");

/// How long a connection waits for another writer before failing.
pub const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
/// Connections in a file-backed pool. SQLite has one writer at a time, so
/// more mostly helps concurrent readers.
pub const MAX_CONNECTIONS: u32 = 8;

impl SqliteStore {
    /// Opens or creates the database file at `path` and migrates it.
    pub async fn open(path: impl AsRef<Path>) -> Result<Self> {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            // Safe with WAL: a crash can lose the last commits, never corrupt.
            .synchronous(SqliteSynchronous::Normal)
            // Every check writes the same few pages again, and a checkpoint
            // copies each once however often it changed: 4000 pages (16 MB)
            // instead of 1000 write about a sixth less. It is also when the
            // log is synced, so a power cut can lose up to that much, unless
            // the system wrote it out first (Linux: within about 30 s).
            .pragma("wal_autocheckpoint", "4000")
            // Gives the disk back after a large write.
            .pragma("journal_size_limit", "67108864")
            .foreign_keys(true)
            .busy_timeout(BUSY_TIMEOUT);
        let pool = SqlitePoolOptions::new()
            .acquire_timeout(crate::ACQUIRE_TIMEOUT)
            .max_connections(MAX_CONNECTIONS)
            .connect_with(options)
            .await?;
        Self::migrated(pool).await
    }

    /// Open an existing journal replay target without creating the file
    /// or applying migrations, including during a dry run.
    pub async fn open_verified(path: impl AsRef<Path>, read_only: bool) -> Result<Self> {
        let options = SqliteConnectOptions::new()
            .read_only(read_only)
            .filename(path)
            .foreign_keys(true)
            .busy_timeout(BUSY_TIMEOUT);
        let pool = SqlitePoolOptions::new()
            .acquire_timeout(crate::ACQUIRE_TIMEOUT)
            .max_connections(MAX_CONNECTIONS)
            .connect_with(options)
            .await?;
        let rows: Vec<(i64, String, bool, Vec<u8>)> = sqlx::query_as(
            "SELECT version,description,success,checksum FROM _sqlx_migrations ORDER BY version",
        )
        .fetch_all(&pool)
        .await?;
        let applied: Vec<_> = rows
            .into_iter()
            .map(
                |(version, description, success, checksum)| crate::schema::Applied {
                    version,
                    description,
                    success,
                    checksum,
                },
            )
            .collect();
        crate::schema::compare(&MIGRATOR, &applied)
            .map_err(|e| crate::StorageError::Backend(Box::new(e)))?;
        Ok(Self::new(pool))
    }

    /// A private in-memory database, for tests and trying things out. It
    /// lives on one connection that is never closed, and is gone when the
    /// store is dropped.
    pub async fn open_in_memory() -> Result<Self> {
        Self::migrated(in_memory_pool().await?).await
    }

    async fn migrated(pool: sqlx::SqlitePool) -> Result<Self> {
        MIGRATOR.run(&pool).await?;
        Ok(Self::new(pool))
    }
}

async fn in_memory_pool() -> Result<sqlx::SqlitePool> {
    let options = SqliteConnectOptions::new()
        .in_memory(true)
        .foreign_keys(true)
        .busy_timeout(BUSY_TIMEOUT);
    let pool = SqlitePoolOptions::new()
        .acquire_timeout(crate::ACQUIRE_TIMEOUT)
        .min_connections(1)
        .max_connections(1)
        .idle_timeout(None)
        .max_lifetime(None)
        // The pool closes a connection whose caller gives up during this
        // test, and all the data would go with it.
        .test_before_acquire(false)
        .connect_with(options)
        .await?;
    Ok(pool)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_in_memory_database_outlives_a_cancelled_call() {
        let pool = in_memory_pool().await.unwrap();
        sqlx::query("CREATE TABLE kept (id INTEGER)")
            .execute(&pool)
            .await
            .unwrap();
        for _ in 0..50 {
            // Returning the connection takes a moment. Until then a call only
            // waits for it, and giving up does no harm.
            while pool.num_idle() == 0 {
                tokio::task::yield_now().await;
            }
            // Polled once and given up, while the pool may be testing it.
            tokio::select! {
                biased;
                _ = pool.acquire() => {}
                () = std::future::ready(()) => {}
            }
            sqlx::query("SELECT id FROM kept")
                .fetch_all(&pool)
                .await
                .unwrap();
        }
    }
}
