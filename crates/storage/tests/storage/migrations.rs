//! Opening a database again reruns migrations without harm, later
//! migrations keep existing data, the in-memory SQLite store works, and a
//! Postgres store opened without migrating checks the applied migrations
//! with reads alone.

use std::path::{Path, PathBuf};
use std::str::FromStr;

use sqlx::Connection;
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgConnection, PgPoolOptions};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use uptimefish_storage::{
    AccountId, DeliveryKey, EMAIL_KIND, MigrationName, NewDelivery, Page, PageLook, PostgresStore,
    SchemaMismatch, SqliteStore, StatusPageInput, Storage, StorageError,
};

use crate::harness::{
    BASE, Backend, account, drop_schema, fresh_schema, monitor, now, postgres_pool, postgres_url,
    ts,
};

async fn reopen(backend: Backend) {
    let acme = account(&*backend.store, "Acme").await;
    let created = backend
        .store
        .create_monitor(acme.id, &monitor("api"), None, now())
        .await
        .unwrap();
    for _ in 0..2 {
        let again = backend.reopen().await;
        assert_eq!(again.account(acme.id).await.unwrap(), acme);
        assert_eq!(
            again.monitors(acme.id).await.unwrap(),
            std::slice::from_ref(&created)
        );
    }
    backend.finish().await;
}

#[tokio::test]
async fn sqlite_migrations_run_twice() {
    reopen(Backend::sqlite().await).await;
}

#[tokio::test]
async fn postgres_migrations_run_twice() {
    if let Some(backend) = Backend::postgres().await {
        reopen(backend).await;
    }
}

#[tokio::test]
async fn sqlite_in_memory() {
    let store = SqliteStore::open_in_memory().await.unwrap();
    let first = store.ensure_default_account(now()).await.unwrap();
    assert_eq!(store.ensure_default_account(now()).await.unwrap(), first);
    store.close().await;
}

/// The last migration before delivery keys.
const BEFORE_DELIVERY_KEYS: i64 = 2;

/// A migrator for `backend`'s migrations up to and including `through`,
/// copied into `dir`.
async fn migrator_through(backend: &str, through: i64, dir: &Path) -> Migrator {
    let source: PathBuf = [env!("CARGO_MANIFEST_DIR"), "migrations", backend]
        .iter()
        .collect();
    for entry in std::fs::read_dir(source).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap().to_owned();
        let version: i64 = name.split('_').next().unwrap().parse().unwrap();
        if version <= through {
            std::fs::copy(&path, dir.join(name)).unwrap();
        }
    }
    Migrator::new(dir).await.unwrap()
}

/// Entries logged before delivery keys, written as that schema had them:
/// two sent emails and a failed one.
const OLD_DELIVERIES: &str = "    INSERT INTO accounts (name, created_at) VALUES ('Acme', 0);
    INSERT INTO deliveries (account_id, channel_kind, event, at, ok, error_code) VALUES
        (1, 'email', 'down', 1767225600000, TRUE, NULL),
        (1, 'email', 'recovered', 1767225600001, TRUE, NULL),
        (1, 'email', 'down', 1767225600002, FALSE, 'timeout');";

/// After the delivery key migration, entries logged before it read back
/// without a key and still count, and keyed entries are logged once.
async fn old_deliveries_survive_the_key_migration(store: &dyn Storage) {
    let acme = AccountId(1);
    let log = store.deliveries(acme, Page::first(10)).await.unwrap();
    assert_eq!(log.len(), 3);
    assert!(log.iter().all(|d| d.key.is_none()));
    assert_eq!(log[0].error_code.as_deref(), Some("timeout"));
    let count = || store.count_monthly_deliveries(acme, EMAIL_KIND, ts(BASE));
    assert_eq!(count().await.unwrap(), 2);

    let sent = NewDelivery {
        account: acme,
        channel: None,
        incident: None,
        channel_kind: EMAIL_KIND.into(),
        event: "down".into(),
        at: ts(BASE + 10),
        ok: true,
        error_code: None,
        key: Some(DeliveryKey::from_bytes([9; 16])),
    };
    let first = store.record_delivery(&sent).await.unwrap();
    assert_eq!(store.record_delivery(&sent).await.unwrap(), first);
    let keyless = NewDelivery { key: None, ..sent };
    store.record_delivery(&keyless).await.unwrap();
    store.record_delivery(&keyless).await.unwrap();
    assert_eq!(count().await.unwrap(), 5);
}

#[tokio::test]
async fn sqlite_delivery_keys_migrate_existing_rows() {
    let dir = tempfile::tempdir().unwrap();
    let migrations = dir.path().join("migrations");
    std::fs::create_dir(&migrations).unwrap();
    let file = dir.path().join("uptimefish.db");
    let options = SqliteConnectOptions::new()
        .filename(&file)
        .create_if_missing(true)
        .foreign_keys(true);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .unwrap();
    migrator_through("sqlite", BEFORE_DELIVERY_KEYS, &migrations)
        .await
        .run(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(OLD_DELIVERIES).execute(&pool).await.unwrap();
    pool.close().await;

    let store = SqliteStore::open(&file).await.unwrap();
    old_deliveries_survive_the_key_migration(&store).await;
    store.close().await;
}

#[tokio::test]
async fn postgres_delivery_keys_migrate_existing_rows() {
    let Some(url) = postgres_url() else {
        return;
    };
    let schema = fresh_schema(&url).await;
    let dir = tempfile::tempdir().unwrap();
    let pool = postgres_pool(&url, &schema).await;
    migrator_through("postgres", BEFORE_DELIVERY_KEYS, dir.path())
        .await
        .run(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(OLD_DELIVERIES).execute(&pool).await.unwrap();
    pool.close().await;

    let store = PostgresStore::from_pool(postgres_pool(&url, &schema).await)
        .await
        .unwrap();
    old_deliveries_survive_the_key_migration(&store).await;
    store.close().await;
    drop_schema(&url, &schema).await;
}

/// The last migration before status pages had a look.
const BEFORE_PAGE_LOOKS: i64 = 3;

/// A status page made before looks, written as that schema had it.
const OLD_PAGE: &str = "    INSERT INTO accounts (name, created_at) VALUES ('Acme', 0);
    INSERT INTO status_pages (account_id, slug, title, description, published, created_at,
        updated_at) VALUES (1, 'acme', 'Acme', '', TRUE, 0, 0);";

/// After the look migration, pages made before it are plain, and an owner
/// can switch one to the fish look and back.
async fn old_pages_stay_plain(store: &dyn Storage) {
    let page = store.status_page_by_slug("acme").await.unwrap().unwrap();
    assert_eq!(page.look, PageLook::Plain);
    let mut input = StatusPageInput {
        slug: page.slug.clone(),
        title: page.title.clone(),
        description: page.description.clone(),
        published: page.published,
        custom_hostname: None,
        bar_window: Some(page.bar_window),
        look: Some(PageLook::Fish),
        subscriptions_enabled: Some(page.subscriptions_enabled),
    };
    let fish = store
        .update_status_page(AccountId(1), page.id, &input, ts(BASE))
        .await
        .unwrap();
    assert_eq!(fish.look, PageLook::Fish);
    let read = store.status_page_by_slug("acme").await.unwrap().unwrap();
    assert_eq!(read.look, PageLook::Fish);
    // An update made from a read taken before the switch to fish leaves
    // the look out: the switch stands.
    input.look = None;
    input.title = "Acme Inc".into();
    let kept = store
        .update_status_page(AccountId(1), page.id, &input, ts(BASE))
        .await
        .unwrap();
    assert_eq!(kept.look, PageLook::Fish);
    assert_eq!(kept.title, "Acme Inc");
    input.look = Some(PageLook::Plain);
    let plain = store
        .update_status_page(AccountId(1), page.id, &input, ts(BASE))
        .await
        .unwrap();
    assert_eq!(plain.look, PageLook::Plain);
}

#[tokio::test]
async fn sqlite_page_looks_migrate_existing_pages() {
    let dir = tempfile::tempdir().unwrap();
    let migrations = dir.path().join("migrations");
    std::fs::create_dir(&migrations).unwrap();
    let file = dir.path().join("uptimefish.db");
    let options = SqliteConnectOptions::new()
        .filename(&file)
        .create_if_missing(true)
        .foreign_keys(true);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .unwrap();
    migrator_through("sqlite", BEFORE_PAGE_LOOKS, &migrations)
        .await
        .run(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(OLD_PAGE).execute(&pool).await.unwrap();
    pool.close().await;

    let store = SqliteStore::open(&file).await.unwrap();
    old_pages_stay_plain(&store).await;
    store.close().await;
}

#[tokio::test]
async fn postgres_page_looks_migrate_existing_pages() {
    let Some(url) = postgres_url() else {
        return;
    };
    let schema = fresh_schema(&url).await;
    let dir = tempfile::tempdir().unwrap();
    let pool = postgres_pool(&url, &schema).await;
    migrator_through("postgres", BEFORE_PAGE_LOOKS, dir.path())
        .await
        .run(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(OLD_PAGE).execute(&pool).await.unwrap();
    pool.close().await;

    let store = PostgresStore::from_pool(postgres_pool(&url, &schema).await)
        .await
        .unwrap();
    old_pages_stay_plain(&store).await;
    store.close().await;
    drop_schema(&url, &schema).await;
}

/// The newest migration, which every check below expects to be applied.
const NEWEST: i64 = 5;

/// Why opening `schema` without migrating failed.
async fn mismatch(pool: sqlx::PgPool) -> SchemaMismatch {
    match PostgresStore::from_pool_verified(pool).await {
        Ok(_) => panic!("the store opened"),
        Err(StorageError::Backend(error)) => error
            .downcast_ref::<SchemaMismatch>()
            .unwrap_or_else(|| panic!("not a schema mismatch: {error}"))
            .clone(),
        Err(error) => panic!("not a schema mismatch: {error}"),
    }
}

/// A pool on `schema` whose transactions are all read-only, as on a hot
/// standby.
async fn read_only_pool(url: &str, schema: &str) -> sqlx::PgPool {
    let options = PgConnectOptions::from_str(url).unwrap().options([
        ("search_path", schema),
        ("default_transaction_read_only", "on"),
    ]);
    PgPoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await
        .unwrap()
}

/// The versions recorded in `schema`'s migrations table, or `None` without
/// one.
async fn recorded(url: &str, schema: &str) -> Option<Vec<i64>> {
    let pool = postgres_pool(url, schema).await;
    let exists: bool = sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations') IS NOT NULL")
        .fetch_one(&pool)
        .await
        .unwrap();
    let versions = if exists {
        Some(
            sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
                .fetch_all(&pool)
                .await
                .unwrap(),
        )
    } else {
        None
    };
    pool.close().await;
    versions
}

/// Migrates `schema` fully, then runs `sql` against it.
async fn migrated_then(url: &str, schema: &str, sql: &str) {
    let store = PostgresStore::from_pool(postgres_pool(url, schema).await)
        .await
        .unwrap();
    store.close().await;
    let pool = postgres_pool(url, schema).await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
}

#[tokio::test]
async fn postgres_verified_open_accepts_an_up_to_date_schema() {
    let Some(url) = postgres_url() else {
        return;
    };
    let schema = fresh_schema(&url).await;
    let store = PostgresStore::from_pool(postgres_pool(&url, &schema).await)
        .await
        .unwrap();
    let acme = account(&store, "Acme").await;
    store.close().await;

    let store = PostgresStore::from_pool_verified(postgres_pool(&url, &schema).await)
        .await
        .unwrap();
    assert_eq!(store.account(acme.id).await.unwrap(), acme);
    store.close().await;
    assert_eq!(recorded(&url, &schema).await, Some((1..=NEWEST).collect()));
    drop_schema(&url, &schema).await;
}

#[tokio::test]
async fn postgres_verified_open_works_read_only() {
    let Some(url) = postgres_url() else {
        return;
    };
    let schema = fresh_schema(&url).await;
    let store = PostgresStore::from_pool(postgres_pool(&url, &schema).await)
        .await
        .unwrap();
    let acme = account(&store, "Acme").await;
    store.close().await;

    let store = PostgresStore::from_pool_verified(read_only_pool(&url, &schema).await)
        .await
        .unwrap();
    assert_eq!(store.account(acme.id).await.unwrap(), acme);
    // The session really is read-only: a write fails.
    assert!(store.create_account("Other", now()).await.is_err());
    store.close().await;
    drop_schema(&url, &schema).await;
}

#[tokio::test]
async fn postgres_verified_open_refuses_a_database_never_migrated() {
    let Some(url) = postgres_url() else {
        return;
    };
    let schema = fresh_schema(&url).await;
    for pool in [
        postgres_pool(&url, &schema).await,
        read_only_pool(&url, &schema).await,
    ] {
        assert_eq!(mismatch(pool).await, SchemaMismatch::NeverMigrated);
    }
    // Nothing was created, not even the migrations table.
    assert_eq!(recorded(&url, &schema).await, None);

    // An empty migrations table is the same.
    let pool = postgres_pool(&url, &schema).await;
    sqlx::raw_sql(
        "CREATE TABLE _sqlx_migrations (version BIGINT PRIMARY KEY, \
         description TEXT NOT NULL, installed_on TIMESTAMPTZ NOT NULL DEFAULT now(), \
         success BOOLEAN NOT NULL, checksum BYTEA NOT NULL, execution_time BIGINT NOT NULL)",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(mismatch(pool).await, SchemaMismatch::NeverMigrated);
    drop_schema(&url, &schema).await;
}

#[tokio::test]
async fn postgres_verified_open_refuses_a_missing_migration() {
    let Some(url) = postgres_url() else {
        return;
    };
    let schema = fresh_schema(&url).await;
    let dir = tempfile::tempdir().unwrap();
    let pool = postgres_pool(&url, &schema).await;
    migrator_through("postgres", NEWEST - 1, dir.path())
        .await
        .run(&pool)
        .await
        .unwrap();
    pool.close().await;

    for pool in [
        postgres_pool(&url, &schema).await,
        read_only_pool(&url, &schema).await,
    ] {
        let error = mismatch(pool).await;
        assert_eq!(
            error,
            SchemaMismatch::Missing(vec![MigrationName {
                version: NEWEST,
                description: "agents".into(),
            }])
        );
        assert!(
            error.to_string().contains("lacks migration 0005 agents"),
            "{error}"
        );
    }
    // Checking applied nothing.
    assert_eq!(recorded(&url, &schema).await, Some((1..NEWEST).collect()));
    drop_schema(&url, &schema).await;
}

#[tokio::test]
async fn postgres_verified_open_refuses_an_unknown_migration() {
    let Some(url) = postgres_url() else {
        return;
    };
    let schema = fresh_schema(&url).await;
    migrated_then(
        &url,
        &schema,
        "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
         VALUES (9999, 'from a newer build', TRUE, '\\x00', 0)",
    )
    .await;
    let error = mismatch(read_only_pool(&url, &schema).await).await;
    assert_eq!(
        error,
        SchemaMismatch::Extra(vec![MigrationName {
            version: 9999,
            description: "from a newer build".into(),
        }])
    );
    assert!(error.to_string().contains("upgrade this node"), "{error}");
    drop_schema(&url, &schema).await;
}

#[tokio::test]
async fn postgres_verified_open_refuses_a_changed_or_failed_migration() {
    let Some(url) = postgres_url() else {
        return;
    };
    let schema = fresh_schema(&url).await;
    migrated_then(
        &url,
        &schema,
        "UPDATE _sqlx_migrations SET checksum = '\\xdeadbeef' WHERE version = 3",
    )
    .await;
    let error = mismatch(read_only_pool(&url, &schema).await).await;
    assert!(
        matches!(&error, SchemaMismatch::Changed(names)
            if names.iter().map(|n| n.version).eq([3])),
        "{error:?}"
    );
    assert!(error.to_string().contains("checksum mismatch"), "{error}");
    drop_schema(&url, &schema).await;

    let schema = fresh_schema(&url).await;
    migrated_then(
        &url,
        &schema,
        &format!("UPDATE _sqlx_migrations SET success = FALSE WHERE version = {NEWEST}"),
    )
    .await;
    let error = mismatch(read_only_pool(&url, &schema).await).await;
    assert!(
        matches!(&error, SchemaMismatch::Failed(names)
            if names.iter().map(|n| n.version).eq([NEWEST])),
        "{error:?}"
    );
    assert!(error.to_string().contains("dirty"), "{error}");
    drop_schema(&url, &schema).await;
}

#[tokio::test]
async fn postgres_verified_open_refuses_a_duplicate_version() {
    let Some(url) = postgres_url() else {
        return;
    };
    let schema = fresh_schema(&url).await;
    // As a restore that lost the primary key might leave it.
    migrated_then(
        &url,
        &schema,
        "ALTER TABLE _sqlx_migrations DROP CONSTRAINT _sqlx_migrations_pkey; \
         INSERT INTO _sqlx_migrations SELECT * FROM _sqlx_migrations WHERE version = 2",
    )
    .await;
    let error = mismatch(read_only_pool(&url, &schema).await).await;
    assert!(
        matches!(&error, SchemaMismatch::Duplicate(names)
            if names.iter().map(|n| n.version).eq([2])),
        "{error:?}"
    );
    assert!(error.to_string().contains("more than once"), "{error}");
    drop_schema(&url, &schema).await;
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

/// The advisory lock key sqlx's Postgres migrator takes for `database`
/// (`generate_lock_id` in sqlx-postgres 0.9's `migrate.rs`).
fn migration_lock_id(database: &str) -> i64 {
    0x3d32_ad9e * i64::from(crc32(database.as_bytes()))
}

#[test]
fn the_migration_lock_id_follows_sqlx() {
    assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
    assert_eq!(migration_lock_id(""), 0);
}

/// A verified open never takes the migration lock: it finishes while
/// another session holds it, as during a migration on the primary.
#[tokio::test]
async fn postgres_verified_open_ignores_the_migration_lock() {
    let Some(url) = postgres_url() else {
        return;
    };
    let schema = fresh_schema(&url).await;
    migrated_then(&url, &schema, "SELECT 1").await;

    let mut holder = PgConnection::connect(&url).await.unwrap();
    let database: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(&mut holder)
        .await
        .unwrap();
    let lock = migration_lock_id(&database);
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(lock)
        .execute(&mut holder)
        .await
        .unwrap();
    // Every test migrating this database waits meanwhile, so keep it short.
    let opened = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        PostgresStore::from_pool_verified(read_only_pool(&url, &schema).await),
    )
    .await;
    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(lock)
        .execute(&mut holder)
        .await
        .unwrap();
    holder.close().await.unwrap();
    let store = opened
        .expect("the verified open waited for the migration lock")
        .unwrap();
    store.close().await;
    drop_schema(&url, &schema).await;
}

/// The default account, read without writing: `None` on a migrated
/// database with no accounts, which stays empty, then the oldest one.
#[tokio::test]
async fn postgres_default_account_only_reads() {
    let Some(url) = postgres_url() else {
        return;
    };
    let schema = fresh_schema(&url).await;
    migrated_then(&url, &schema, "SELECT 1").await;

    let store = PostgresStore::from_pool_verified(read_only_pool(&url, &schema).await)
        .await
        .unwrap();
    assert_eq!(store.default_account().await.unwrap(), None);
    store.close().await;

    let store = PostgresStore::from_pool(postgres_pool(&url, &schema).await)
        .await
        .unwrap();
    assert_eq!(
        store.default_account().await.unwrap(),
        None,
        "none was made"
    );
    let first = account(&store, "First").await;
    account(&store, "Second").await;
    assert_eq!(store.default_account().await.unwrap(), Some(first.clone()));
    assert_eq!(store.ensure_default_account(now()).await.unwrap(), first);
    store.close().await;
    drop_schema(&url, &schema).await;
}
