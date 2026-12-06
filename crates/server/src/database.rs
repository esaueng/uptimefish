//! Opening and closing the configured database.

use std::sync::Arc;

use uptimeworker_storage::{PostgresStore, SqliteStore, Storage, StorageError};

use crate::config::DatabaseUrl;

/// An open, migrated database. Keeps the concrete backend so it can be
/// closed cleanly at shutdown.
#[derive(Debug, Clone)]
pub enum Database {
    Sqlite(SqliteStore),
    Postgres(PostgresStore),
}

impl Database {
    /// Opens the database at `url`, creating a SQLite file if needed, and runs
    /// any pending migrations.
    pub async fn open(url: &DatabaseUrl) -> Result<Self, StorageError> {
        Ok(match url {
            DatabaseUrl::Sqlite(path) => Self::Sqlite(SqliteStore::open(path).await?),
            DatabaseUrl::SqliteMemory => Self::Sqlite(SqliteStore::open_in_memory().await?),
            DatabaseUrl::Postgres(url) => {
                Self::Postgres(PostgresStore::connect(url.expose()).await?)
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
