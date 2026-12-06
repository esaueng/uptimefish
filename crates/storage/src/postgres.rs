//! The Postgres backend, for the hosted platform.
//!
//! TLS uses rustls. Migrations take a Postgres advisory lock, so several
//! servers starting at once migrate one at a time.

use sqlx::migrate::Migrator;
use sqlx::postgres::{PgPool, PgPoolOptions};

use crate::error::Result;

type Db = sqlx::Postgres;
const BEGIN_WRITE: &str = "BEGIN";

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
