//! Opening and closing the configured database.

use std::sync::Arc;

use uptimefish_storage::{PostgresStore, SqliteStore, Storage, StorageError};

use crate::config::DatabaseUrl;

/// An open database whose schema matches this build. Keeps the concrete
/// backend so it can be closed cleanly at shutdown.
#[derive(Debug, Clone)]
pub enum Database {
    Sqlite(SqliteStore),
    Postgres(PostgresStore),
}

impl Database {
    /// Opens the database at `url`, creating a SQLite file if needed. With
    /// `migrate`, runs any pending migrations. Without, only checks that the
    /// applied migrations are exactly this build's, reading and never
    /// writing, and fails with a
    /// [`SchemaMismatch`](uptimefish_storage::SchemaMismatch) if not; that
    /// is Postgres only, as configuration validation ensures.
    pub async fn open(url: &DatabaseUrl, migrate: bool) -> Result<Self, StorageError> {
        Ok(match url {
            DatabaseUrl::Sqlite(_) | DatabaseUrl::SqliteMemory if !migrate => {
                return Err(StorageError::Invalid(
                    "a SQLite database is always migrated by its server",
                ));
            }
            DatabaseUrl::Sqlite(path) => Self::Sqlite(SqliteStore::open(path).await?),
            DatabaseUrl::SqliteMemory => Self::Sqlite(SqliteStore::open_in_memory().await?),
            DatabaseUrl::Postgres(url) if migrate => {
                Self::Postgres(PostgresStore::connect(url.expose()).await?)
            }
            DatabaseUrl::Postgres(url) => {
                Self::Postgres(PostgresStore::connect_verified(url.expose()).await?)
            }
        })
    }

    /// The shared handle the API and engine use.
    pub fn storage(&self) -> Arc<dyn Storage> {
        match self {
            Self::Sqlite(store) => Arc::new(store.clone()),
            Self::Postgres(store) => Arc::new(store.clone()),
        }
    }

    /// Waits for connections in use to be returned, then closes them.
    pub async fn close(&self) {
        match self {
            Self::Sqlite(store) => store.close().await,
            Self::Postgres(store) => store.close().await,
        }
    }
}
