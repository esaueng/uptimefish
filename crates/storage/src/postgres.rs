//! The Postgres backend, for the hosted platform.
//!
//! TLS uses rustls. Migrations take a Postgres advisory lock, so several
//! servers starting at once migrate one at a time. A server waiting for the
//! lock polls for it rather than block in a query, and builds indexes
//! concurrently outside it (see [`migrate`]).
//!
//! A server that must not migrate, because another server owns the schema
//! or the database is a read-only standby, opens it with
//! [`PostgresStore::connect_verified`] instead, which only reads (see
//! [`crate::schema`]).

use std::time::Duration;

use sqlx::Connection;
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnection, PgPool, PgPoolOptions};

use crate::error::{Result, StorageError};
use crate::schema::{self, Applied, MIGRATIONS_TABLE};

type Db = sqlx::Postgres;
const REPLAY_WRITABLE: &str =
    "SELECT NOT pg_is_in_recovery() AND NOT current_setting('transaction_read_only')::boolean";
const BEGIN_WRITE: &str = "BEGIN";
// Read committed lets concurrent transactions miss each other's uncommitted
// rows, so changes that read before writing lock the parent row first.
// Serializes incident and link changes for one monitor without blocking
// result inserts, which take the shared lock.
const LOCK_MONITOR: &str = "SELECT 1 FROM monitors WHERE id = $1 FOR NO KEY UPDATE";
// Keeps the monitor from being deleted until the transaction ends, and finds
// nothing once a concurrent delete commits.
const SHARE_MONITOR: &str = "SELECT 1 FROM monitors WHERE id = $1 FOR KEY SHARE";
// Reads where the monitor runs, for an agent's result, and keeps that from
// changing until the transaction ends: moving a monitor updates its row,
// which waits for this lock, and a move that committed first is what the
// read finds, as a locking read sees the newest row.
const LOCK_MONITOR_LOCATION: &str =
    "SELECT location_id FROM monitors WHERE id = $1 FOR NO KEY UPDATE";
const LOCK_PAGE: &str = "SELECT 1 FROM status_pages WHERE id = $1 FOR NO KEY UPDATE";
// Blocks other writes to users until the transaction ends, and conflicts
// with itself, so two first-run setups cannot both see an empty table and
// two owner-keeping changes cannot both count an owner the other removes.
const LOCK_USERS: &str = "LOCK TABLE users IN SHARE ROW EXCLUSIVE MODE";
// Claims lock their row first, then read the clock: a lone `UPDATE` would
// not do, as after waiting for a lock released without a change (a
// rollback, or a lock taken only to read), Postgres updates the row with
// the values it worked out before the wait.
const LOCK_SUBSCRIBER: &str =
    "SELECT 1 FROM status_page_subscribers WHERE id = $1 FOR NO KEY UPDATE";
const LOCK_MAINTENANCE: &str = "SELECT 1 FROM maintenance_windows WHERE id = $1 FOR NO KEY UPDATE";
// Serializes token changes and deletion of one agent, so two new tokens
// cannot both see room for one more.
const LOCK_AGENT: &str = "SELECT 1 FROM agents WHERE id = $1 FOR NO KEY UPDATE";
// Serializes writes of agent results for one monitor, so two cannot both
// find a schedule slot empty (see `results::append`). An advisory lock, not
// a row lock, taken first in the transaction, for every such monitor at
// once in id order: it never waits while holding a row lock, so it cannot
// join a deadlock with the row locks other writes take. The two-key form
// keeps clear of the migrations' one-key lock; $1 is a fixed class.
const LOCK_AGENT_RESULTS: &str = "SELECT pg_advisory_xact_lock($1, $2)";
// Appended to a query that selects several monitors `ORDER BY id`, to lock
// them in id order before a bulk change writes them. A lone `UPDATE` or
// `DELETE ... WHERE id IN (...)` locks rows in the order it finds them,
// which is not id order, and so could deadlock with a result batch, which
// takes its monitors in id order (see `in_lock_order`). Postgres locks the
// rows after sorting them. Deleting takes the strong lock that conflicts
// with a result's shared one; other changes take the one that does not.
const LOCK_TO_DELETE: &str = " FOR UPDATE";
const LOCK_TO_UPDATE: &str = " FOR NO KEY UPDATE";
const LOCK_TO_SHARE: &str = " FOR KEY SHARE";
// Deletes old hourly rollups, skipping any row another transaction holds,
// such as a result batch adding to it, so pruning never waits for a lock
// and cannot deadlock. A skipped row goes in a later run.
const PRUNE_ROLLUPS: &str = "WITH old AS (SELECT monitor_id, hour_start FROM check_rollups \
     WHERE hour_start < $1 FOR UPDATE SKIP LOCKED) \
     DELETE FROM check_rollups r USING old \
     WHERE r.monitor_id = old.monitor_id AND r.hour_start = old.hour_start";
// Uses check_results_time, which SQLite does without: monitor by monitor, as
// there, the planner reads the whole table once its statistics are a few
// prunes old.
const PRUNE_RESULTS: &str = "DELETE FROM check_results WHERE started_at < $1";
// In one go: after a few hundred slices of a backlog the planner's statistics
// are stale, and it reads the whole table for each one after that.
const PRUNE_IN_SLICES: bool = false;
// Postgres locks rows, not the database, so a monitor's results go with it.
const DELETE_SOME_RESULTS: Option<&str> = None;
// Reads a monitor's saved state and keeps it from changing until the
// transaction ends, so a change worked out from it cannot overwrite a
// state the engine saved meanwhile, such as one that opened an incident.
const LOCK_STATE: &str = "SELECT state FROM monitor_states WHERE monitor_id = $1 FOR NO KEY UPDATE";

/// The database's clock in Unix milliseconds, for claims (see
/// [`ClaimClock`](crate::ClaimClock)): the time now, unlike `now()`, the
/// time the transaction began.
macro_rules! clock_ms {
    () => {
        "floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint"
    };
}

/// Appended to the alert outbox's claim queries, after `ORDER BY` and
/// `LIMIT`: rows another transaction holds, such as a concurrent claim's,
/// are skipped rather than waited for, so concurrent claims take disjoint
/// sets and never deadlock. `NO KEY`, as a claim changes no key, so it does
/// not wait for delivery log inserts that refer to the row.
macro_rules! skip_locked {
    () => {
        " FOR NO KEY UPDATE SKIP LOCKED"
    };
}

/// Joins each hour `h` to the results `r` that meet `$results`, up to and
/// including the `WHERE` or `AND` before the conditions on the hours.
///
/// In a plain join the planner cannot tell how few results an hour has, and
/// finds it cheaper to read all the monitor's results once, however short
/// the range. The `OFFSET` keeps the subquery apart from the query around
/// it, so it runs for one hour after another.
macro_rules! for_each_hour {
    ($results:literal) => {
        concat!(
            "CROSS JOIN LATERAL (SELECT * FROM check_results r WHERE ",
            $results,
            " OFFSET 0) r WHERE"
        )
    };
}

// The shared SQL implementation, compiled once per backend on purpose.
#[allow(clippy::duplicate_mod)]
#[path = "sql/mod.rs"]
mod sql;

pub use sql::Store as PostgresStore;

static MIGRATOR: Migrator = sqlx::migrate!("./migrations/postgres");

/// Connections in a pool made by [`PostgresStore::connect`].
pub const MAX_CONNECTIONS: u32 = 16;

impl PostgresStore {
    /// Connects to a `postgres://` URL and migrates the database. Pass
    /// `sslmode=require` or `verify-full` in the URL for TLS, and
    /// `options=-c search_path=...` to use a schema other than `public`.
    pub async fn connect(url: &str) -> Result<Self> {
        let pool = PgPoolOptions::new()
            .max_connections(MAX_CONNECTIONS)
            .acquire_timeout(crate::ACQUIRE_TIMEOUT)
            .connect(url)
            .await?;
        Self::from_pool(pool).await
    }

    /// Migrates the database behind a pool built elsewhere, then uses it.
    pub async fn from_pool(pool: PgPool) -> Result<Self> {
        migrate(&pool).await?;
        Ok(Self::new(pool))
    }

    /// Connects like [`connect`](Self::connect), but never migrates: it
    /// checks that the database's applied migrations are exactly this
    /// build's, and fails with a [`SchemaMismatch`](crate::SchemaMismatch)
    /// in [`StorageError::Backend`] if not. Reads only, so it works on a
    /// read-only standby.
    pub async fn connect_verified(url: &str) -> Result<Self> {
        let pool = PgPoolOptions::new()
            .max_connections(MAX_CONNECTIONS)
            .acquire_timeout(crate::ACQUIRE_TIMEOUT)
            .connect(url)
            .await?;
        Self::from_pool_verified(pool).await
    }

    /// A non-migrating primary pool that can be built during an outage.
    /// No connection enters the pool until it is writable, its schema matches
    /// and a default account exists. Recheck replacements too, including after a restore.
    pub fn connect_lazy_verified(url: &str) -> Result<Self> {
        let pool = PgPoolOptions::new()
            .max_connections(MAX_CONNECTIONS)
            .acquire_timeout(crate::ACQUIRE_TIMEOUT)
            .after_connect(|conn, _| {
                Box::pin(async move {
                    verify_connection(conn)
                        .await
                        .map_err(|e| sqlx::Error::Configuration(Box::new(e)))?;
                    // Run outside verification's read-only transaction.
                    let writable: bool = sqlx::query_scalar(
                        "SELECT NOT pg_is_in_recovery() AND NOT current_setting('transaction_read_only')::boolean"
                    ).fetch_one(&mut *conn).await?;
                    if !writable {
                        return Err(sqlx::Error::Protocol("primary is read-only".into()));
                    }
                    let initialized: bool =
                        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM accounts)")
                            .fetch_one(conn)
                            .await?;
                    if !initialized {
                        return Err(sqlx::Error::Protocol(
                            "primary has no default account".into(),
                        ));
                    }
                    Ok(())
                })
            })
            .connect_lazy(url)?;
        Ok(Self::new(pool))
    }

    /// Like [`connect_verified`](Self::connect_verified), for a pool built
    /// elsewhere.
    pub async fn from_pool_verified(pool: PgPool) -> Result<Self> {
        verify_migrations(&pool).await?;
        Ok(Self::new(pool))
    }
}

/// How long a migration waits between tries for a lock.
const MIGRATION_LOCK_RETRY: Duration = Duration::from_millis(100);

/// Indexes that migrations build with `CREATE INDEX CONCURRENTLY ... IF NOT
/// EXISTS`, each with the version of the migration that builds it.
///
/// Such a build waits, at its end, for every snapshot older than its own to
/// go. A migrator of an earlier release waits for the migration lock inside
/// a query, which holds a snapshot. A build under the migration lock would
/// wait for that query, which waits for the lock: Postgres would cancel one
/// of them, and a server of an earlier release starting during every long
/// build would cancel every one. So the build runs outside the migration
/// lock, under [`INDEX_BUILD_LOCK`], which earlier releases never take.
///
/// A build that fails or is cut off leaves its index behind, marked
/// invalid, and its migration unrecorded; run again, `IF NOT EXISTS` would
/// keep the invalid index. So one found invalid is dropped before the
/// build. Under the build lock, no other build of it is in progress.
const CONCURRENT_INDEXES: &[(i64, &str)] = &[(7, "deliveries_outbox")];

/// The advisory lock a migrator holds from start to end, around the
/// migration lock, so only one builds an index at a time. The two-key
/// form, a fixed class and 0, keeps clear of the migration lock's one-key
/// form and of the agent results' class.
const INDEX_BUILD_LOCK: (i32, i32) = (0x5546_0002, 0);

/// Migrates `pool`'s database under sqlx's migration lock, which every
/// release takes, so servers starting at once migrate one at a time.
///
/// sqlx's own locking waits for the lock inside a query, which holds a
/// snapshot that a concurrent index build would wait for. So this polls
/// for its locks between queries instead, with sqlx's locking off, and
/// builds such indexes outside the migration lock (see
/// [`CONCURRENT_INDEXES`]). The locks belong to the session, so the work
/// runs on a connection of its own, closed at the end, even on error.
async fn migrate(pool: &PgPool) -> Result<()> {
    // Nothing to do, so no lock to wait for, when every migration is
    // applied: the common case of a restart.
    if verify_migrations(pool).await.is_ok() {
        return Ok(());
    }
    let mut conn = pool.acquire().await?.detach();
    let migrated = migrate_locked(&mut conn).await;
    let closed = conn.close().await;
    migrated?;
    Ok(closed?)
}

async fn migrate_locked(conn: &mut PgConnection) -> Result<()> {
    let database: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(&mut *conn)
        .await?;
    let lock = migration_lock_id(&database);
    // The build lock first, always: no migrator polls for it while holding
    // the migration lock, so two never wait for each other.
    let (class, key) = INDEX_BUILD_LOCK;
    while !sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_lock($1, $2)")
        .bind(class)
        .bind(key)
        .fetch_one(&mut *conn)
        .await?
    {
        tokio::time::sleep(MIGRATION_LOCK_RETRY).await;
    }
    take_migration_lock(conn, lock).await?;

    let mut migrator = Migrator::with_migrations(MIGRATOR.iter().cloned().collect());
    migrator.set_locking(false);
    for &(version, index) in CONCURRENT_INDEXES {
        // `run_direct`, which `run` calls, as `run` on a connection makes a
        // future that is not `Send`. Everything before the build first.
        migrator.run_direct(Some(version - 1), conn, false).await?;
        let applied: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT EXISTS (SELECT 1 FROM {MIGRATIONS_TABLE} WHERE version = $1)"
        )))
        .bind(version)
        .fetch_one(&mut *conn)
        .await?;
        if applied {
            continue;
        }
        let build = MIGRATOR
            .iter()
            .find(|migration| migration.version == version)
            .ok_or_else(|| StorageError::Backend("a concurrent index has no migration".into()))?;

        sqlx::query("SELECT pg_advisory_unlock($1)")
            .bind(lock)
            .execute(&mut *conn)
            .await?;
        // Resolved through `search_path`, as the migrations' names are.
        let invalid: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_index \
             WHERE indexrelid = to_regclass($1) AND NOT indisvalid)",
        )
        .bind(index)
        .fetch_one(&mut *conn)
        .await?;
        if invalid {
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "DROP INDEX CONCURRENTLY IF EXISTS {index}"
            )))
            .execute(&mut *conn)
            .await?;
        }
        sqlx::raw_sql(sqlx::AssertSqlSafe(build.sql.as_str().to_owned()))
            .execute(&mut *conn)
            .await?;
        // Recorded below, under the lock, by running the migration again:
        // `IF NOT EXISTS` finds the index whole and returns at once,
        // waiting for no snapshot.
        take_migration_lock(conn, lock).await?;
    }
    migrator.run_direct(None, conn, false).await?;
    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(lock)
        .execute(&mut *conn)
        .await?;
    sqlx::query("SELECT pg_advisory_unlock($1, $2)")
        .bind(class)
        .bind(key)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Polls for the migration lock, `lock`, until this session holds it.
async fn take_migration_lock(conn: &mut PgConnection, lock: i64) -> Result<()> {
    while !sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_lock($1)")
        .bind(lock)
        .fetch_one(&mut *conn)
        .await?
    {
        tokio::time::sleep(MIGRATION_LOCK_RETRY).await;
    }
    Ok(())
}

/// The advisory lock key sqlx's Postgres migrator takes for `database`
/// (`generate_lock_id` in sqlx-postgres 0.9), so this build's migrations
/// and every earlier release's exclude each other.
fn migration_lock_id(database: &str) -> i64 {
    0x3d32_ad9e * i64::from(crc32(database.as_bytes()))
}

/// CRC-32 (IEEE), as the `crc` crate's `CRC_32_ISO_HDLC` computes it.
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// Checks that the migrations applied to `pool`'s database are exactly the
/// ones embedded in this build, as [`schema::compare`] defines. Runs in a
/// read-only transaction, so it never writes, creates the migrations table
/// or takes the migration lock.
async fn verify_migrations(pool: &PgPool) -> Result<()> {
    let mut conn = pool.acquire().await?;
    verify_connection(&mut conn).await
}

async fn verify_connection(conn: &mut PgConnection) -> Result<()> {
    let mut tx = conn.begin_with("BEGIN READ ONLY").await?;
    // Resolved through `search_path`, as sqlx's own unqualified queries are.
    let exists: bool = sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
        .bind(MIGRATIONS_TABLE)
        .fetch_one(&mut *tx)
        .await?;
    let rows: Vec<(i64, String, bool, Vec<u8>)> = if exists {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT version, description, success, checksum \
             FROM {MIGRATIONS_TABLE} ORDER BY version"
        )))
        .fetch_all(&mut *tx)
        .await?
    } else {
        Vec::new()
    };
    tx.rollback().await?;
    let applied: Vec<Applied> = rows
        .into_iter()
        .map(|(version, description, success, checksum)| Applied {
            version,
            description,
            success,
            checksum,
        })
        .collect();
    schema::compare(&MIGRATOR, &applied)
        .map_err(|mismatch| StorageError::Backend(Box::new(mismatch)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_migration_lock_follows_sqlx() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        assert_eq!(migration_lock_id(""), 0);
    }

    /// Every index named in [`CONCURRENT_INDEXES`] is built by a
    /// no-transaction migration of one `CREATE INDEX CONCURRENTLY IF NOT
    /// EXISTS` statement, and every such statement names one of them.
    #[test]
    fn concurrent_indexes_are_listed() {
        let mut built = Vec::new();
        for migration in MIGRATOR.iter() {
            let sql = migration.sql.as_str();
            let code = sql
                .lines()
                .filter(|line| !line.trim_start().starts_with("--"))
                .collect::<Vec<_>>()
                .join("\n");
            let statements: Vec<&str> = code
                .split(';')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            if sql.contains("CONCURRENTLY") {
                assert!(
                    migration.no_tx,
                    "{} runs in a transaction",
                    migration.version
                );
                assert_eq!(
                    statements.len(),
                    1,
                    "{} is not one statement",
                    migration.version
                );
                let name = statements[0]
                    .strip_prefix("CREATE INDEX CONCURRENTLY IF NOT EXISTS ")
                    .and_then(|rest| rest.split_whitespace().next())
                    .unwrap_or_else(|| panic!("{}: {}", migration.version, statements[0]));
                built.push((migration.version, name.to_owned()));
            } else {
                assert!(
                    !migration.no_tx,
                    "{} runs outside a transaction",
                    migration.version
                );
            }
        }
        let listed: Vec<(i64, String)> = CONCURRENT_INDEXES
            .iter()
            .map(|&(version, name)| (version, name.to_owned()))
            .collect();
        assert_eq!(built, listed);
    }
}
