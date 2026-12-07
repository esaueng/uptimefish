//! The Postgres backend, for the hosted platform.
//!
//! TLS uses rustls. Migrations take a Postgres advisory lock, so several
//! servers starting at once migrate one at a time.

use sqlx::migrate::Migrator;
use sqlx::postgres::{PgPool, PgPoolOptions};

use crate::error::Result;

type Db = sqlx::Postgres;
const BEGIN_WRITE: &str = "BEGIN";
// Read committed lets concurrent transactions miss each other's uncommitted
// rows, so changes that read before writing lock the parent row first.
// Serializes incident and link changes for one monitor without blocking
// result inserts, which take the shared lock.
const LOCK_MONITOR: &str = "SELECT 1 FROM monitors WHERE id = $1 FOR NO KEY UPDATE";
// Keeps the monitor from being deleted until the transaction ends, and finds
// nothing once a concurrent delete commits.
const SHARE_MONITOR: &str = "SELECT 1 FROM monitors WHERE id = $1 FOR KEY SHARE";
const LOCK_PAGE: &str = "SELECT 1 FROM status_pages WHERE id = $1 FOR NO KEY UPDATE";
// Blocks other writes to users until the transaction ends, and conflicts
// with itself, so two first-run setups cannot both see an empty table and
// two owner-keeping changes cannot both count an owner the other removes.
const LOCK_USERS: &str = "LOCK TABLE users IN SHARE ROW EXCLUSIVE MODE";
const LOCK_SUBSCRIBER: &str =
    "SELECT 1 FROM status_page_subscribers WHERE id = $1 FOR NO KEY UPDATE";
// Run after `LOCK_SUBSCRIBER`, so `clock_timestamp()` (the time now, unlike
// `now()`, the time the transaction began) is read once the row is held.
// A lone `UPDATE` would not do: after waiting for a lock that is released
// without a change (a rollback, or a lock taken only to read), Postgres
// updates the row with the values it worked out before the wait. Read in
// one place, so the comparison and the stored time are the same reading.
const CLAIM_CONFIRMATION: &str = "UPDATE status_page_subscribers \
     SET confirmation_sent_at = c.at \
     FROM (SELECT COALESCE($2, floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint) \
           AS at) AS c \
     WHERE status_page_subscribers.id = $1 AND confirmed_at IS NULL \
     AND (confirmation_sent_at IS NULL OR confirmation_sent_at <= c.at - $3) \
     RETURNING confirmation_sent_at";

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
            .connect(url)
            .await?;
        Self::from_pool(pool).await
    }

    /// Migrates the database behind a pool built elsewhere, then uses it.
    pub async fn from_pool(pool: PgPool) -> Result<Self> {
        MIGRATOR.run(&pool).await?;
        Ok(Self::new(pool))
    }
}
