//! Runs each behaviour test against every backend.
//!
//! SQLite always runs, on a fresh file in a temporary directory. Postgres
//! runs when `UPTIMEFISH_TEST_POSTGRES_URL` is set, in a fresh schema per
//! test that is dropped afterwards; otherwise those tests pass without
//! doing anything, except in CI, where they fail.

use std::num::NonZeroU32;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sqlx::AssertSqlSafe;
use sqlx::Connection;
use sqlx::postgres::{PgConnectOptions, PgConnection, PgPoolOptions};
use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection, SqlitePoolOptions};
use tempfile::TempDir;
use uptimefish_core::{
    Check, HttpCheck, Interval, JsonExpect, JsonMatch, KeywordMatch, Monitor, MonitorId, Timestamp,
};
use uptimefish_storage::{
    Account, NewUser, PasswordHash, PostgresStore, Role, SqliteStore, Storage, User,
};
use url::Url;

pub const POSTGRES_URL: &str = "UPTIMEFISH_TEST_POSTGRES_URL";

/// A lock taken by [`Backend::hold_subscriber`].
pub enum Holder {
    Sqlite(SqliteConnection),
    Postgres(PgConnection),
}

impl Holder {
    /// Waits until another connection is waiting for this lock. Postgres
    /// reports it; SQLite cannot, so there it waits half a second.
    pub async fn wait_for_waiter(&mut self) {
        match self {
            Self::Sqlite(_) => tokio::time::sleep(Duration::from_millis(500)).await,
            Self::Postgres(conn) => {
                for _ in 0..500 {
                    // Inside a transaction the activity view is read once
                    // and cached; read it afresh, so a backend that connects
                    // after the first poll is seen.
                    sqlx::query("SELECT pg_stat_clear_snapshot()")
                        .execute(&mut *conn)
                        .await
                        .unwrap();
                    // Not a `CREATE INDEX CONCURRENTLY` of another test's
                    // migration, which waits for every open transaction to
                    // end (on its `virtualxid`), this one's included.
                    let waiting: bool = sqlx::query_scalar(
                        "SELECT EXISTS (SELECT 1 FROM pg_stat_activity \
                         WHERE wait_event_type = 'Lock' AND wait_event <> 'virtualxid' \
                         AND pg_backend_pid() = ANY (pg_blocking_pids(pid)))",
                    )
                    .fetch_one(&mut *conn)
                    .await
                    .unwrap();
                    if waiting {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                panic!("nothing waited for the lock within 10 seconds");
            }
        }
    }

    /// Waits until a connection waits for one that waits for this lock: a
    /// chain of two. Postgres reports it; SQLite cannot, so there it waits
    /// half a second.
    pub async fn wait_for_chain(&mut self) {
        match self {
            Self::Sqlite(_) => tokio::time::sleep(Duration::from_millis(500)).await,
            Self::Postgres(conn) => {
                for _ in 0..500 {
                    sqlx::query("SELECT pg_stat_clear_snapshot()")
                        .execute(&mut *conn)
                        .await
                        .unwrap();
                    let chained: bool = sqlx::query_scalar(
                        "SELECT EXISTS (SELECT 1 FROM pg_stat_activity first \
                         JOIN pg_stat_activity second \
                         ON first.pid = ANY (pg_blocking_pids(second.pid)) \
                         WHERE pg_backend_pid() = ANY (pg_blocking_pids(first.pid)) \
                         AND first.wait_event <> 'virtualxid' \
                         AND second.wait_event <> 'virtualxid')",
                    )
                    .fetch_one(&mut *conn)
                    .await
                    .unwrap();
                    if chained {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                panic!("no chain of two waited for the lock within 10 seconds");
            }
        }
    }

    /// Reads the database's clock, then lets the lock go, changing nothing.
    /// Returns the reading: anything waiting for the lock runs after it.
    pub async fn release(self) -> Timestamp {
        let at: i64 = match self {
            Self::Sqlite(mut conn) => {
                let at =
                    sqlx::query_scalar("SELECT CAST(round(unixepoch('subsec') * 1000) AS INTEGER)")
                        .fetch_one(&mut conn)
                        .await
                        .unwrap();
                sqlx::query("COMMIT").execute(&mut conn).await.unwrap();
                conn.close().await.unwrap();
                at
            }
            Self::Postgres(mut conn) => {
                let at = sqlx::query_scalar(
                    "SELECT floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint",
                )
                .fetch_one(&mut conn)
                .await
                .unwrap();
                sqlx::query("COMMIT").execute(&mut conn).await.unwrap();
                conn.close().await.unwrap();
                at
            }
        };
        Timestamp::from_unix_millis(at)
    }
}

/// A store on a fresh database, and what is needed to reopen or remove it.
pub struct Backend {
    pub store: Arc<dyn Storage>,
    kind: Kind,
}

enum Kind {
    Sqlite(TempDir),
    Postgres { url: String, schema: String },
}

impl Backend {
    pub async fn sqlite() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(dir.path().join("uptimefish.db"))
            .await
            .unwrap();
        Self {
            store: Arc::new(store),
            kind: Kind::Sqlite(dir),
        }
    }

    pub async fn postgres() -> Option<Self> {
        let url = postgres_url()?;
        let schema = fresh_schema(&url).await;
        let store = postgres_store(&url, &schema).await;
        Some(Self {
            store: Arc::new(store),
            kind: Kind::Postgres { url, schema },
        })
    }

    /// Opens the same database again, running migrations again.
    pub async fn reopen(&self) -> Arc<dyn Storage> {
        match &self.kind {
            Kind::Sqlite(dir) => Arc::new(
                SqliteStore::open(dir.path().join("uptimefish.db"))
                    .await
                    .unwrap(),
            ),
            Kind::Postgres { url, schema } => Arc::new(postgres_store(url, schema).await),
        }
    }

    /// Holds row `id` of `table` over a separate connection until the
    /// holder is released: in Postgres a row lock, in SQLite the write lock.
    pub async fn hold_row(&self, table: &str, id: u64) -> Holder {
        let id = i64::try_from(id).unwrap();
        match &self.kind {
            Kind::Sqlite(dir) => {
                let options =
                    SqliteConnectOptions::new().filename(dir.path().join("uptimefish.db"));
                let mut conn = SqliteConnection::connect_with(&options).await.unwrap();
                sqlx::query("BEGIN IMMEDIATE")
                    .execute(&mut conn)
                    .await
                    .unwrap();
                sqlx::query(AssertSqlSafe(format!(
                    "SELECT 1 FROM {table} WHERE id = $1"
                )))
                .bind(id)
                .fetch_one(&mut conn)
                .await
                .unwrap();
                Holder::Sqlite(conn)
            }
            Kind::Postgres { url, schema } => {
                let options = PgConnectOptions::from_str(url)
                    .unwrap()
                    .options([("search_path", schema)]);
                let mut conn = PgConnection::connect_with(&options).await.unwrap();
                sqlx::query("BEGIN").execute(&mut conn).await.unwrap();
                sqlx::query(AssertSqlSafe(format!(
                    "SELECT 1 FROM {table} WHERE id = $1 FOR UPDATE"
                )))
                .bind(id)
                .fetch_one(&mut conn)
                .await
                .unwrap();
                Holder::Postgres(conn)
            }
        }
    }

    /// Whether this is the Postgres backend.
    pub fn is_postgres(&self) -> bool {
        matches!(self.kind, Kind::Postgres { .. })
    }

    /// Runs `statements` over a separate connection, outside any store, as
    /// another server or an older release would.
    pub async fn execute(&self, statements: &str) -> Result<(), sqlx::Error> {
        let statements = AssertSqlSafe(statements.to_owned());
        match &self.kind {
            Kind::Sqlite(dir) => {
                let options = SqliteConnectOptions::new()
                    .filename(dir.path().join("uptimefish.db"))
                    .foreign_keys(true);
                let mut conn = SqliteConnection::connect_with(&options).await?;
                sqlx::raw_sql(statements).execute(&mut conn).await?;
                conn.close().await
            }
            Kind::Postgres { url, schema } => {
                let options = PgConnectOptions::from_str(url)
                    .unwrap()
                    .options([("search_path", schema)]);
                let mut conn = PgConnection::connect_with(&options).await?;
                sqlx::raw_sql(statements).execute(&mut conn).await?;
                conn.close().await
            }
        }
    }

    /// Holds row `id` of `table` like [`hold_row`](Self::hold_row), then
    /// runs `statements` in the same transaction, which commit when the
    /// holder is released: a change caught in flight.
    pub async fn hold_row_with(&self, table: &str, id: u64, statements: &str) -> Holder {
        let mut holder = self.hold_row(table, id).await;
        let statements = AssertSqlSafe(statements.to_owned());
        match &mut holder {
            Holder::Sqlite(conn) => {
                sqlx::raw_sql(statements).execute(&mut *conn).await.unwrap();
            }
            Holder::Postgres(conn) => {
                sqlx::raw_sql(statements).execute(&mut *conn).await.unwrap();
            }
        }
        holder
    }

    /// Runs `statements` in a transaction over a separate connection that
    /// holds `table` until the holder is released, when they commit. In
    /// Postgres the lock is `ACCESS EXCLUSIVE`, so even reads of `table`
    /// wait; in SQLite it is the write lock.
    pub async fn hold_table(&self, table: &str, statements: &str) -> Holder {
        match &self.kind {
            Kind::Sqlite(dir) => {
                let options = SqliteConnectOptions::new()
                    .filename(dir.path().join("uptimefish.db"))
                    .foreign_keys(true);
                let mut conn = SqliteConnection::connect_with(&options).await.unwrap();
                sqlx::query("BEGIN IMMEDIATE")
                    .execute(&mut conn)
                    .await
                    .unwrap();
                sqlx::raw_sql(AssertSqlSafe(statements.to_owned()))
                    .execute(&mut conn)
                    .await
                    .unwrap();
                Holder::Sqlite(conn)
            }
            Kind::Postgres { url, schema } => {
                let options = PgConnectOptions::from_str(url)
                    .unwrap()
                    .options([("search_path", schema)]);
                let mut conn = PgConnection::connect_with(&options).await.unwrap();
                sqlx::query("BEGIN").execute(&mut conn).await.unwrap();
                sqlx::query(AssertSqlSafe(format!(
                    "LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE"
                )))
                .execute(&mut conn)
                .await
                .unwrap();
                sqlx::raw_sql(AssertSqlSafe(statements.to_owned()))
                    .execute(&mut conn)
                    .await
                    .unwrap();
                Holder::Postgres(conn)
            }
        }
    }

    /// Makes every later insert or update of `table` fail, with a trigger
    /// added over a separate connection. For tests of what a transaction
    /// leaves behind when one of its writes fails.
    pub async fn fail_writes_to(&self, table: &str) {
        match &self.kind {
            Kind::Sqlite(dir) => {
                let options =
                    SqliteConnectOptions::new().filename(dir.path().join("uptimefish.db"));
                let pool = SqlitePoolOptions::new()
                    .max_connections(1)
                    .connect_with(options)
                    .await
                    .unwrap();
                for event in ["INSERT", "UPDATE"] {
                    sqlx::query(AssertSqlSafe(format!(
                        "CREATE TRIGGER fail_{event}_{table} BEFORE {event} ON {table} \
                         BEGIN SELECT RAISE(ABORT, 'injected failure'); END"
                    )))
                    .execute(&pool)
                    .await
                    .unwrap();
                }
                pool.close().await;
            }
            Kind::Postgres { url, schema } => {
                let options = PgConnectOptions::from_str(url)
                    .unwrap()
                    .options([("search_path", schema)]);
                let pool = PgPoolOptions::new()
                    .max_connections(1)
                    .connect_with(options)
                    .await
                    .unwrap();
                sqlx::query(
                    "CREATE FUNCTION fail_write() RETURNS trigger LANGUAGE plpgsql AS \
                     $$ BEGIN RAISE EXCEPTION 'injected failure'; END $$",
                )
                .execute(&pool)
                .await
                .unwrap();
                sqlx::query(AssertSqlSafe(format!(
                    "CREATE TRIGGER fail_write_{table} BEFORE INSERT OR UPDATE ON {table} \
                     FOR EACH ROW EXECUTE FUNCTION fail_write()"
                )))
                .execute(&pool)
                .await
                .unwrap();
                pool.close().await;
            }
        }
    }

    pub async fn finish(self) {
        drop(self.store);
        if let Kind::Postgres { url, schema } = self.kind {
            drop_schema(&url, &schema).await;
        }
    }
}

/// The test database's URL, or `None` to skip Postgres tests, which CI
/// never does.
pub fn postgres_url() -> Option<String> {
    let url = std::env::var(POSTGRES_URL).ok();
    // CI must not skip Postgres silently.
    assert!(
        url.is_some() || std::env::var_os("CI").is_none(),
        "{POSTGRES_URL} must be set in CI"
    );
    url
}

/// Makes an empty schema with a unique name and returns the name. Drop it
/// when done, as [`Backend::finish`] does.
pub async fn fresh_schema(url: &str) -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    let schema = format!(
        "uwtest_{}_{}_{nanos}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let admin = sqlx::PgPool::connect(url).await.unwrap();
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
    schema
}

/// Drops a schema made by [`fresh_schema`].
pub async fn drop_schema(url: &str, schema: &str) {
    let admin = sqlx::PgPool::connect(url).await.unwrap();
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
}

/// A pool on `schema` with no migrations run.
pub async fn postgres_pool(url: &str, schema: &str) -> sqlx::PgPool {
    let options = PgConnectOptions::from_str(url)
        .unwrap()
        .options([("search_path", schema)]);
    PgPoolOptions::new()
        .max_connections(4)
        .connect_with(options)
        .await
        .unwrap()
}

pub async fn postgres_store(url: &str, schema: &str) -> PostgresStore {
    PostgresStore::from_pool(postgres_pool(url, schema).await)
        .await
        .unwrap()
}

/// Defines `sqlite` and `postgres` test modules that each run the listed
/// `async fn(Arc<dyn Storage>)` behaviours from the enclosing module.
macro_rules! suite {
    ($($name:ident),* $(,)?) => {
        mod sqlite {
            $(
                #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
                async fn $name() {
                    let backend = $crate::harness::Backend::sqlite().await;
                    super::$name(backend.store.clone()).await;
                    backend.finish().await;
                }
            )*
        }

        mod postgres {
            $(
                #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
                async fn $name() {
                    let Some(backend) = $crate::harness::Backend::postgres().await else {
                        eprintln!("{} is not set; skipping", $crate::harness::POSTGRES_URL);
                        return;
                    };
                    super::$name(backend.store.clone()).await;
                    backend.finish().await;
                }
            )*
        }
    };
}
pub(crate) use suite;

/// Like [`suite`], for behaviours that also need the [`Backend`], as
/// `async fn(&Backend)`.
macro_rules! backend_suite {
    ($($name:ident),* $(,)?) => {
        mod sqlite_backend {
            $(
                #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
                async fn $name() {
                    let backend = $crate::harness::Backend::sqlite().await;
                    super::$name(&backend).await;
                    backend.finish().await;
                }
            )*
        }

        mod postgres_backend {
            $(
                #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
                async fn $name() {
                    let Some(backend) = $crate::harness::Backend::postgres().await else {
                        eprintln!("{} is not set; skipping", $crate::harness::POSTGRES_URL);
                        return;
                    };
                    super::$name(&backend).await;
                    backend.finish().await;
                }
            )*
        }
    };
}
pub(crate) use backend_suite;

/// 2026-01-01T00:00:00Z, a day and hour boundary.
pub const BASE: i64 = 1_767_225_600_000;
pub const MINUTE: i64 = 60_000;
pub const HOUR: i64 = 60 * MINUTE;
pub const DAY: i64 = 24 * HOUR;

pub fn ts(ms: i64) -> Timestamp {
    Timestamp::from_unix_millis(ms)
}

pub fn now() -> Timestamp {
    ts(BASE)
}

pub fn http(url: &str) -> HttpCheck {
    HttpCheck::get(Url::parse(url).unwrap())
}

pub fn monitor(name: &str) -> Monitor {
    Monitor {
        id: MonitorId(0),
        name: name.into(),
        check: Check::Http(http("https://example.com/health")),
        interval: Interval::from_secs(60).unwrap(),
        timeout: Duration::from_secs(10),
        failure_threshold: NonZeroU32::new(2).unwrap(),
        paused: false,
    }
}

pub fn keyword_monitor() -> Monitor {
    Monitor {
        check: Check::Keyword {
            http: http("https://example.com/"),
            keyword: KeywordMatch {
                text: "Welcome".into(),
                case_sensitive: false,
                present: true,
            },
        },
        ..monitor("keyword")
    }
}

pub fn json_monitor() -> Monitor {
    Monitor {
        check: Check::Json {
            http: http("https://example.com/status.json"),
            json: JsonMatch {
                pointer: "/status".into(),
                expect: JsonExpect::Equals(serde_json::json!("ok")),
            },
        },
        ..monitor("json")
    }
}

pub fn password() -> PasswordHash {
    PasswordHash::new("$argon2id$v=19$m=19456,t=2,p=1$c2FsdA$aGFzaA").unwrap()
}

pub fn new_user(email: &str, role: Role) -> NewUser {
    NewUser {
        email: email.into(),
        password_hash: password(),
        role,
    }
}

pub async fn account(store: &dyn Storage, name: &str) -> Account {
    store.create_account(name, now()).await.unwrap()
}

pub async fn user(store: &dyn Storage, account: &Account, email: &str) -> User {
    store
        .create_user(account.id, &new_user(email, Role::Owner), now())
        .await
        .unwrap()
}
