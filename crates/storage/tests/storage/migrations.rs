//! Opening a database again reruns migrations without harm, later
//! migrations keep existing data, the in-memory SQLite store works, and a
//! Postgres store opened without migrating checks the applied migrations
//! with reads alone. The previous release (0.8.0) keeps working against a
//! database with the alert outbox applied.

use std::path::{Path, PathBuf};
use std::str::FromStr;

use sqlx::Connection;
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgConnection, PgPoolOptions};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use uptimefish_core::{Failure, Incident, MonitorState};
use uptimefish_storage::{
    AccountId, ClaimToken, DeliveryKey, EMAIL_KIND, MigrationName, NewDelivery, NewOutbox, Page,
    PageLook, PostgresStore, SchemaMismatch, SenderId, SqliteStore, StatusPageInput, Storage,
    StorageError, SubscriberId,
};

use crate::harness::{
    BASE, Backend, DAY, account, drop_schema, fresh_schema, monitor, now, postgres_pool,
    postgres_url, ts,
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
async fn sqlite_in_memory_outlives_a_cancelled_call() {
    let store = SqliteStore::open_in_memory().await.unwrap();
    let first = store.ensure_default_account(now()).await.unwrap();
    for _ in 0..20 {
        // Back in the pool, the connection is tested before its next use.
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        // Polled once, the call has only got as far as that test.
        tokio::select! {
            biased;
            _ = store.account(first.id) => {}
            () = std::future::ready(()) => {}
        }
        assert_eq!(store.account(first.id).await.unwrap(), first);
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
/// copied into `dir`. It takes no migration lock: each test has a schema
/// of its own, and sqlx would wait for the lock inside a query, which a
/// concurrent index build in another test's migration would wait for in
/// turn (see `migrate` in src/postgres.rs).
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
    let mut migrator = Migrator::new(dir).await.unwrap();
    migrator.set_locking(false);
    migrator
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
        outbox: None,
        lease_epoch: None,
        subscriber: None,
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
        use_theme: None,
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
const NEWEST: i64 = 10;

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
                description: "indexes".into(),
            }])
        );
        assert!(
            error.to_string().contains("lacks migration 0010 indexes"),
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

/// Takes the migration lock on a connection of its own, as a migrating
/// server would, and returns the connection and the lock's key. Polls for
/// it, as the store does, rather than wait inside a query, which another
/// test's index build would wait for while its migration holds the lock.
async fn hold_migration_lock(url: &str) -> (PgConnection, i64) {
    hold_migration_lock_on(&PgConnectOptions::from_str(url).unwrap()).await
}

/// [`hold_migration_lock`] on the database `options` name.
async fn hold_migration_lock_on(options: &PgConnectOptions) -> (PgConnection, i64) {
    let mut holder = PgConnection::connect_with(options).await.unwrap();
    let database: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(&mut holder)
        .await
        .unwrap();
    let lock = migration_lock_id(&database);
    for _ in 0..3000 {
        let taken: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
            .bind(lock)
            .fetch_one(&mut holder)
            .await
            .unwrap();
        if taken {
            return (holder, lock);
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("the migration lock stayed taken for a minute");
}

/// Lets go of a lock taken by [`hold_migration_lock`].
async fn release_migration_lock(mut holder: PgConnection, lock: i64) {
    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(lock)
        .execute(&mut holder)
        .await
        .unwrap();
    holder.close().await.unwrap();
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

    let (holder, lock) = hold_migration_lock(&url).await;
    // Every test migrating this database waits meanwhile, so keep it short.
    let opened = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        PostgresStore::from_pool_verified(read_only_pool(&url, &schema).await),
    )
    .await;
    release_migration_lock(holder, lock).await;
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

/// The last migration before the alert outbox: what 0.8.0 runs.
const BEFORE_OUTBOX: i64 = 5;

/// A monitor, an open incident and a delivery for it, written as 0.8.0's
/// schema had them.
fn old_outage() -> String {
    let check = serde_json::to_string(&monitor("api").check).unwrap();
    format!(
        "INSERT INTO accounts (name, created_at) VALUES ('Acme', 0);
        INSERT INTO monitors (account_id, name, check_config, interval_secs, timeout_ms,
            failure_threshold, paused, created_at, updated_at)
            VALUES (1, 'api', '{check}', 60, 10000, 2, FALSE, 0, 0);
        INSERT INTO incidents (monitor_id, started_at, resolved_at, cause)
            VALUES (1, {BASE}, NULL, '{{\"kind\":\"timeout\"}}');
        INSERT INTO deliveries (account_id, channel_kind, event, at, ok, error_code,
            incident_id, delivery_key)
            VALUES (1, 'email', 'down', {BASE}, TRUE, NULL, 1,
            '0909090909090909090909090909090a');"
    )
}

/// After the outbox migration, 0.8.0's delivery reads back with no outbox,
/// epoch or subscriber, and its open incident, which has no outbox row,
/// resolves with one.
async fn an_old_outage_survives_the_outbox_migration(store: &dyn Storage) {
    let acme = AccountId(1);
    let log = store.deliveries(acme, Page::first(10)).await.unwrap();
    assert_eq!(log.len(), 1);
    assert_eq!(
        (log[0].outbox, log[0].lease_epoch, log[0].subscriber),
        (None, None, None)
    );
    assert!(log[0].key.is_some());
    let id = uptimefish_core::MonitorId(1);
    let open = store.open_incident_for(acme, id).await.unwrap().unwrap();
    assert!(
        store
            .monitor_outbox(id, Page::first(10))
            .await
            .unwrap()
            .is_empty()
    );

    let owner = SenderId::new("a:1").unwrap();
    let draft = NewOutbox {
        monitor_name: "api".into(),
        monitor_target: "https://example.com/health".into(),
        down_since: ts(BASE + 1),
        created_at: ts(BASE + 2),
        raised_epoch: Some(9),
        owner: owner.clone(),
        claim: ClaimToken::new("c:1").unwrap(),
    };
    let (resolved, outbox) = store
        .resolve_incident(id, ts(BASE + 2), &MonitorState::new(), Some(&draft))
        .await
        .unwrap();
    assert_eq!(resolved.unwrap().id, open.id);
    let rows = store.monitor_outbox(id, Page::first(10)).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(Some(rows[0].id), outbox);
    assert_eq!(rows[0].incident, Some(open.id));
    assert_eq!(rows[0].started_at, ts(BASE));
}

#[tokio::test]
async fn sqlite_the_outbox_migration_keeps_old_rows() {
    let dir = tempfile::tempdir().unwrap();
    let migrations = dir.path().join("migrations");
    std::fs::create_dir(&migrations).unwrap();
    let file = dir.path().join("uptimefish.db");
    let pool = sqlite_pool(&file).await;
    migrator_through("sqlite", BEFORE_OUTBOX, &migrations)
        .await
        .run(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(old_outage()))
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;

    let store = SqliteStore::open(&file).await.unwrap();
    an_old_outage_survives_the_outbox_migration(&store).await;
    store.close().await;
}

#[tokio::test]
async fn postgres_the_outbox_migration_keeps_old_rows() {
    let Some(url) = postgres_url() else {
        return;
    };
    let schema = fresh_schema(&url).await;
    let dir = tempfile::tempdir().unwrap();
    let pool = postgres_pool(&url, &schema).await;
    migrator_through("postgres", BEFORE_OUTBOX, dir.path())
        .await
        .run(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(old_outage()))
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;

    let store = PostgresStore::from_pool(postgres_pool(&url, &schema).await)
        .await
        .unwrap();
    an_old_outage_survives_the_outbox_migration(&store).await;
    store.close().await;
    drop_schema(&url, &schema).await;
}

async fn sqlite_pool(file: &Path) -> sqlx::SqlitePool {
    let options = SqliteConnectOptions::new()
        .filename(file)
        .create_if_missing(true)
        .foreign_keys(true);
    SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .unwrap()
}

/// Seeds what the outbox's foreign keys point at, with this release's
/// store: a monitor with an open incident and its outbox row, a channel,
/// and a delivery logged against the row. Returns the monitor.
async fn outbox_in_use(store: &dyn Storage) -> uptimefish_core::MonitorId {
    let acme = account(store, "Acme").await;
    let id = store
        .create_monitor(acme.id, &monitor("api"), None, now())
        .await
        .unwrap()
        .monitor
        .id;
    let draft = NewOutbox {
        monitor_name: "api".into(),
        monitor_target: "https://example.com/health".into(),
        down_since: ts(BASE),
        created_at: ts(BASE),
        raised_epoch: Some(3),
        owner: SenderId::new("a:1").unwrap(),
        claim: ClaimToken::new("c:1").unwrap(),
    };
    let (incident, outbox) = store
        .open_incident(
            &Incident {
                monitor: id,
                started_at: ts(BASE),
                resolved_at: None,
                cause: Failure::Timeout,
            },
            &MonitorState::new(),
            Some(&draft),
        )
        .await
        .unwrap();
    store
        .record_delivery(&NewDelivery {
            account: acme.id,
            channel: None,
            incident: Some(incident.id),
            channel_kind: EMAIL_KIND.into(),
            event: "down".into(),
            at: ts(BASE),
            ok: true,
            error_code: None,
            key: Some(DeliveryKey::from_bytes([1; 16])),
            outbox,
            lease_epoch: Some(3),
            subscriber: Some(SubscriberId(5)),
        })
        .await
        .unwrap();
    id
}

/// The previous release's own SQL, copied verbatim from 0.8.0's (and
/// 0.7.0's, which is the same) `sql/channels.rs`,
/// `sql/incidents.rs` and `sql/monitors.rs`, run in one transaction on
/// `$tx`. `$lock` is its backend's `LOCK_MONITOR`. Each statement must
/// still succeed with the outbox applied: the new columns are nullable and
/// 0.8.0's inserts name their columns.
macro_rules! previous_writes {
    ($tx:expr, $lock:expr) => {{
        let tx = $tx;
        let monitor = 1_i64;
        // Resolving the incident this release opened.
        sqlx::query($lock)
            .bind(monitor)
            .fetch_one(&mut **tx)
            .await
            .unwrap();
        let (resolved,): (i64,) = sqlx::query_as(
            "UPDATE incidents \
             SET resolved_at = CASE WHEN $1 < started_at THEN started_at ELSE $1 END \
             WHERE monitor_id = $2 AND resolved_at IS NULL RETURNING id",
        )
        .bind(BASE + 10)
        .bind(monitor)
        .fetch_one(&mut **tx)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO monitor_states (monitor_id, state) \
             SELECT $1, $2 WHERE EXISTS (SELECT 1 FROM monitors WHERE id = $1) \
             ON CONFLICT (monitor_id) DO UPDATE SET state = excluded.state",
        )
        .bind(monitor)
        .bind(sqlx::types::Json(MonitorState::new()))
        .execute(&mut **tx)
        .await
        .unwrap();
        // Opening another.
        sqlx::query($lock)
            .bind(monitor)
            .fetch_one(&mut **tx)
            .await
            .unwrap();
        let (opened,): (i64,) = sqlx::query_as(
            "INSERT INTO incidents (monitor_id, started_at, resolved_at, cause) \
             VALUES ($1, $2, $3, $4) RETURNING id",
        )
        .bind(monitor)
        .bind(BASE + 20)
        .bind(None::<i64>)
        .bind(sqlx::types::Json(Failure::Timeout))
        .fetch_one(&mut **tx)
        .await
        .unwrap();
        // Logging its delivery, and reading the log.
        let logged: Option<(
            i64,
            i64,
            Option<i64>,
            Option<i64>,
            String,
            String,
            i64,
            bool,
            Option<String>,
            Option<String>,
        )> = sqlx::query_as(
            "INSERT INTO deliveries \
             (account_id, channel_id, incident_id, channel_kind, event, at, ok, error_code, \
             delivery_key) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
             ON CONFLICT (delivery_key) WHERE delivery_key IS NOT NULL DO NOTHING RETURNING \
             id, account_id, channel_id, incident_id, channel_kind, event, at, ok, error_code, \
             delivery_key",
        )
        .bind(1_i64)
        .bind(None::<i64>)
        .bind(Some(opened))
        .bind(EMAIL_KIND)
        .bind("down")
        .bind(BASE + 20)
        .bind(true)
        .bind(None::<String>)
        .bind(Some("02020202020202020202020202020202"))
        .fetch_optional(&mut **tx)
        .await
        .unwrap();
        assert!(logged.is_some());
        let log: Vec<(
            i64,
            i64,
            Option<i64>,
            Option<i64>,
            String,
            String,
            i64,
            bool,
            Option<String>,
            Option<String>,
        )> = sqlx::query_as(
            "SELECT id, account_id, channel_id, incident_id, channel_kind, event, at, ok, \
             error_code, delivery_key FROM deliveries WHERE account_id = $1 \
             ORDER BY at DESC, id DESC LIMIT $2 OFFSET $3",
        )
        .bind(1_i64)
        .bind(10_i64)
        .bind(0_i64)
        .fetch_all(&mut **tx)
        .await
        .unwrap();
        assert_eq!(log.len(), 2);
        let (sent,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM deliveries WHERE account_id = $1 AND channel_kind = $2 \
             AND ok = TRUE AND at >= $3 AND at < $4",
        )
        .bind(1_i64)
        .bind(EMAIL_KIND)
        .bind(BASE)
        .bind(BASE + DAY)
        .fetch_one(&mut **tx)
        .await
        .unwrap();
        assert_eq!(sent, 2);
        (resolved, opened)
    }};
}

/// 0.8.0's pruning and deletes, which reach the outbox through its
/// foreign keys.
macro_rules! previous_deletes {
    ($pool:expr) => {{
        let pool = $pool;
        // Prunes the delivery logged against the outbox row.
        let pruned = sqlx::query("DELETE FROM deliveries WHERE at < $1")
            .bind(BASE + 20)
            .execute(pool)
            .await
            .unwrap();
        assert_eq!(pruned.rows_affected(), 1);
        // Deletes the monitor, and with it its outbox row.
        let deleted = sqlx::query("DELETE FROM monitors WHERE id = $1 AND account_id = $2")
            .bind(1_i64)
            .bind(1_i64)
            .execute(pool)
            .await
            .unwrap();
        assert_eq!(deleted.rows_affected(), 1);
    }};
}

/// What 0.8.0 wrote reads back through this release, without outbox
/// fields, and its deletes took the outbox rows with them.
async fn previous_writes_read_back(store: &dyn Storage, opened: i64) {
    let acme = AccountId(1);
    let log = store.deliveries(acme, Page::first(10)).await.unwrap();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].incident, None, "its incident went with the monitor");
    assert_eq!(
        (log[0].outbox, log[0].lease_epoch, log[0].subscriber),
        (None, None, None)
    );
    assert!(opened > 0);
    let monitor = uptimefish_core::MonitorId(1);
    assert!(
        store
            .monitor_outbox(monitor, Page::first(10))
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn sqlite_previous_keeps_working_after_the_outbox_migration() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("uptimefish.db");
    let store = SqliteStore::open(&file).await.unwrap();
    let id = outbox_in_use(&store).await;
    assert_eq!(id.get(), 1);

    let pool = sqlite_pool(&file).await;
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let (_, opened) = previous_writes!(&mut tx, "SELECT 1 FROM monitors WHERE id = $1");
    tx.commit().await.unwrap();
    // The outbox row from this release is still there, unchanged.
    assert_eq!(
        store
            .monitor_outbox(id, Page::first(10))
            .await
            .unwrap()
            .len(),
        1
    );
    previous_deletes!(&pool);
    pool.close().await;

    previous_writes_read_back(&store, opened).await;
    store.close().await;
}

#[tokio::test]
async fn postgres_previous_keeps_working_after_the_outbox_migration() {
    let Some(url) = postgres_url() else {
        return;
    };
    let schema = fresh_schema(&url).await;
    let store = PostgresStore::from_pool(postgres_pool(&url, &schema).await)
        .await
        .unwrap();
    let id = outbox_in_use(&store).await;
    assert_eq!(id.get(), 1);

    let pool = postgres_pool(&url, &schema).await;
    let mut tx = pool.begin().await.unwrap();
    let (_, opened) = previous_writes!(
        &mut tx,
        "SELECT 1 FROM monitors WHERE id = $1 FOR NO KEY UPDATE"
    );
    tx.commit().await.unwrap();
    assert_eq!(
        store
            .monitor_outbox(id, Page::first(10))
            .await
            .unwrap()
            .len(),
        1
    );
    previous_deletes!(&pool);
    pool.close().await;

    previous_writes_read_back(&store, opened).await;
    store.close().await;
    drop_schema(&url, &schema).await;
}

/// Rolling back to 0.8.0 with `migrate = true` fails once the outbox is
/// applied: sqlx refuses a database with a migration it does not know, so
/// a rollback needs a manual down script.
fn refused_as_unknown(error: sqlx::migrate::MigrateError) {
    assert!(
        matches!(error, sqlx::migrate::MigrateError::VersionMissing(6)),
        "{error:?}"
    );
}

#[tokio::test]
async fn sqlite_previous_cannot_migrate_after_the_outbox() {
    let dir = tempfile::tempdir().unwrap();
    let migrations = dir.path().join("migrations");
    std::fs::create_dir(&migrations).unwrap();
    let file = dir.path().join("uptimefish.db");
    SqliteStore::open(&file).await.unwrap().close().await;
    let pool = sqlite_pool(&file).await;
    let previous = migrator_through("sqlite", BEFORE_OUTBOX, &migrations).await;
    refused_as_unknown(previous.run(&pool).await.unwrap_err());
    pool.close().await;
}

#[tokio::test]
async fn postgres_previous_cannot_migrate_after_the_outbox() {
    let Some(url) = postgres_url() else {
        return;
    };
    let schema = fresh_schema(&url).await;
    migrated_then(&url, &schema, "SELECT 1").await;
    let dir = tempfile::tempdir().unwrap();
    let pool = postgres_pool(&url, &schema).await;
    let previous = migrator_through("postgres", BEFORE_OUTBOX, dir.path()).await;
    refused_as_unknown(previous.run(&pool).await.unwrap_err());
    pool.close().await;
    drop_schema(&url, &schema).await;
}

/// The last migration before the delivery log's outbox index.
const BEFORE_OUTBOX_INDEX: i64 = 6;

/// Whether the delivery log's outbox index is valid, and its definition,
/// or `None` without one.
async fn outbox_index(pool: &sqlx::PgPool) -> Option<(bool, String)> {
    sqlx::query_as(
        "SELECT indisvalid, pg_get_indexdef(indexrelid) FROM pg_index \
         WHERE indexrelid = to_regclass('deliveries_outbox')",
    )
    .fetch_optional(pool)
    .await
    .unwrap()
}

/// A connection to `schema`, outside any pool.
async fn postgres_connection(url: &str, schema: &str) -> PgConnection {
    let options = PgConnectOptions::from_str(url)
        .unwrap()
        .options([("search_path", schema)]);
    PgConnection::connect_with(&options).await.unwrap()
}

/// A concurrent build of the outbox index that fails partway leaves an
/// invalid index of its name, and 0007 unrecorded. The next migration drops
/// it and builds the index whole, rather than keep it through `IF NOT
/// EXISTS`.
#[tokio::test]
async fn postgres_an_interrupted_index_build_is_built_again() {
    let Some(url) = postgres_url() else {
        return;
    };
    let schema = fresh_schema(&url).await;
    let dir = tempfile::tempdir().unwrap();
    let pool = postgres_pool(&url, &schema).await;
    migrator_through("postgres", BEFORE_OUTBOX_INDEX, dir.path())
        .await
        .run(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(
        "INSERT INTO accounts (name, created_at) VALUES ('Acme', 0);
        INSERT INTO deliveries (account_id, channel_kind, event, at, ok)
            VALUES (1, 'email', 'down', 1, TRUE), (1, 'email', 'down', 2, TRUE);",
    )
    .execute(&pool)
    .await
    .unwrap();
    // A build under the index's name that fails after it began: the two
    // rows break its uniqueness.
    let failed = sqlx::raw_sql(
        "CREATE UNIQUE INDEX CONCURRENTLY deliveries_outbox ON deliveries (account_id)",
    )
    .execute(&pool)
    .await;
    assert!(failed.is_err());
    assert!(matches!(outbox_index(&pool).await, Some((false, _))));
    pool.close().await;

    let store = PostgresStore::from_pool(postgres_pool(&url, &schema).await)
        .await
        .unwrap();
    store.close().await;
    let pool = postgres_pool(&url, &schema).await;
    let (valid, definition) = outbox_index(&pool).await.unwrap();
    assert!(valid, "{definition}");
    assert!(
        definition.contains("(outbox_id) WHERE (outbox_id IS NOT NULL)")
            && !definition.contains("UNIQUE"),
        "{definition}"
    );
    pool.close().await;
    assert_eq!(recorded(&url, &schema).await, Some((1..=NEWEST).collect()));
    drop_schema(&url, &schema).await;
}

/// While 0007 builds the outbox index, a server on the previous release
/// still writes and reads deliveries: the build takes no lock that blocks
/// them. Here the build waits for one such write's open transaction, as it
/// waits for every transaction that could write the table, and meanwhile
/// another write and a read go through. 0006 added the foreign key NOT
/// VALID, so without reading the table, and it still holds for new rows.
#[tokio::test]
async fn postgres_the_index_build_blocks_no_delivery_writes() {
    let Some(url) = postgres_url() else {
        return;
    };
    let schema = fresh_schema(&url).await;
    let dir = tempfile::tempdir().unwrap();
    let pool = postgres_pool(&url, &schema).await;
    migrator_through("postgres", BEFORE_OUTBOX_INDEX, dir.path())
        .await
        .run(&pool)
        .await
        .unwrap();
    sqlx::raw_sql("INSERT INTO accounts (name, created_at) VALUES ('Acme', 0)")
        .execute(&pool)
        .await
        .unwrap();
    let insert = |at: i64| {
        format!(
            "INSERT INTO deliveries (account_id, channel_kind, event, at, ok) \
             VALUES (1, 'email', 'down', {at}, TRUE)"
        )
    };

    // The previous release, in the middle of logging a delivery.
    let mut writer = postgres_connection(&url, &schema).await;
    sqlx::query("BEGIN").execute(&mut writer).await.unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(insert(1)))
        .execute(&mut writer)
        .await
        .unwrap();
    let writer_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut writer)
        .await
        .unwrap();

    let migrating = {
        let pool = postgres_pool(&url, &schema).await;
        tokio::spawn(PostgresStore::from_pool(pool))
    };
    // Wait until the migration holds a lock on deliveries stronger than a
    // reader's or writer's: the build has begun. It may first wait its turn
    // for the index build and migration locks, which belong to the whole
    // database: every other test migrating a schema of it at the same time
    // goes one by one with this one, so allow as long as the migration
    // itself is given below, not a fixed number of polls.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
    let mut building = false;
    while tokio::time::Instant::now() < deadline {
        building = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE relation = to_regclass('deliveries') \
             AND pid <> $1 AND mode NOT IN ('AccessShareLock', 'RowExclusiveLock'))",
        )
        .bind(writer_pid)
        .fetch_one(&pool)
        .await
        .unwrap();
        if building {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(building, "the index build did not begin");

    let meanwhile = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        sqlx::raw_sql(sqlx::AssertSqlSafe(insert(2)))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM deliveries")
            .fetch_one(&pool)
            .await
            .unwrap()
    })
    .await
    .expect("a delivery write or read waited for the index build");
    assert_eq!(meanwhile, 1, "the open write is not visible yet");
    assert!(
        !migrating.is_finished(),
        "the build did not wait for the open write"
    );

    sqlx::query("COMMIT").execute(&mut writer).await.unwrap();
    writer.close().await.unwrap();
    let store = tokio::time::timeout(std::time::Duration::from_secs(60), migrating)
        .await
        .expect("the migration did not finish")
        .unwrap()
        .unwrap();
    store.close().await;

    assert!(matches!(outbox_index(&pool).await, Some((true, _))));
    let validated: bool = sqlx::query_scalar(
        "SELECT convalidated FROM pg_constraint \
         WHERE conrelid = to_regclass('deliveries') AND conname = 'deliveries_outbox_id_fkey'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!validated, "0006 checked the existing rows");
    let dangling = sqlx::raw_sql(
        "INSERT INTO deliveries (account_id, channel_kind, event, at, ok, outbox_id) \
         VALUES (1, 'email', 'down', 3, TRUE, 999)",
    )
    .execute(&pool)
    .await;
    assert!(dangling.is_err(), "a link to no outbox row was taken");
    pool.close().await;
    assert_eq!(recorded(&url, &schema).await, Some((1..=NEWEST).collect()));
    drop_schema(&url, &schema).await;
}

/// Migrating takes the advisory lock sqlx's migrator takes, which every
/// earlier release uses, so they never migrate at once. It polls for the
/// lock rather than wait inside a query: a waiting query would hold a
/// snapshot that another migrator's concurrent index build waits for,
/// while that migrator holds the lock it waits for.
#[tokio::test]
async fn postgres_migrating_polls_for_the_migration_lock() {
    let Some(url) = postgres_url() else {
        return;
    };
    let schema = fresh_schema(&url).await;
    let (mut holder, lock) = hold_migration_lock(&url).await;
    let migrating = {
        let pool = postgres_pool(&url, &schema).await;
        tokio::spawn(PostgresStore::from_pool(pool))
    };
    // Every test migrating this database waits meanwhile, so keep it short.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let finished = migrating.is_finished();
    let waiting: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_stat_activity \
         WHERE wait_event_type = 'Lock' AND wait_event = 'advisory' \
         AND pg_backend_pid() = ANY (pg_blocking_pids(pid)))",
    )
    .fetch_one(&mut holder)
    .await
    .unwrap();
    release_migration_lock(holder, lock).await;
    assert!(!finished, "the migration did not wait for the lock");
    assert!(!waiting, "a session waited for the lock inside a query");
    let store = tokio::time::timeout(std::time::Duration::from_secs(60), migrating)
        .await
        .expect("the migration did not finish")
        .unwrap()
        .unwrap();
    store.close().await;
    assert_eq!(recorded(&url, &schema).await, Some((1..=NEWEST).collect()));
    drop_schema(&url, &schema).await;
}

/// A database of its own, for a test with a session that waits for the
/// migration lock inside a query, as sqlx's own migrator does. The lock's
/// key comes from the database's name, and an index build waits only for
/// snapshots in its own database, so the other tests' migrations neither
/// wait for this test's sessions nor make them wait. Returns the
/// database's connection options and its name, for [`drop_database`].
async fn fresh_database(url: &str) -> (PgConnectOptions, String) {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let next = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = format!("uwlock_{}_{next}_{nanos}", std::process::id());
    let mut admin = PgConnection::connect(url).await.unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&mut admin)
        .await
        .unwrap();
    admin.close().await.unwrap();
    let options = PgConnectOptions::from_str(url).unwrap().database(&name);
    (options, name)
}

/// Drops a database made by [`fresh_database`].
async fn drop_database(url: &str, name: &str) {
    let mut admin = PgConnection::connect(url).await.unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE {name} WITH (FORCE)"
    )))
    .execute(&mut admin)
    .await
    .unwrap();
    admin.close().await.unwrap();
}

/// What a 0.8.0 server does when it starts with `database.migrate = true`:
/// sqlx's own migrator over 0001 to 0005, which waits for the migration
/// lock inside a query (`SELECT pg_advisory_lock`). On a pool of its own,
/// closed after, as a server that fails to migrate exits.
async fn previous_release_migrates(
    options: &PgConnectOptions,
) -> Result<(), sqlx::migrate::MigrateError> {
    let dir = tempfile::tempdir().unwrap();
    let mut previous = migrator_through("postgres", BEFORE_OUTBOX, dir.path()).await;
    previous.set_locking(true);
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options.clone())
        .await
        .unwrap();
    let result = previous.run(&pool).await;
    pool.close().await;
    result
}

/// Polls `sql`, a query for one boolean, for up to a minute, and returns
/// whether it came true.
async fn comes_true(pool: &sqlx::PgPool, sql: String) -> bool {
    for _ in 0..3000 {
        let found: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.clone()))
            .fetch_one(pool)
            .await
            .unwrap();
        if found {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    false
}

/// A database migrated through 0006, with an account, and a connection in
/// the middle of logging a delivery, which holds a build of the outbox
/// index at its start until it commits, with its backend's pid.
async fn before_the_index_build(
    url: &str,
) -> (PgConnectOptions, String, sqlx::PgPool, PgConnection, i32) {
    let (options, database) = fresh_database(url).await;
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(options.clone())
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    migrator_through("postgres", BEFORE_OUTBOX_INDEX, dir.path())
        .await
        .run(&pool)
        .await
        .unwrap();
    sqlx::raw_sql("INSERT INTO accounts (name, created_at) VALUES ('Acme', 0)")
        .execute(&pool)
        .await
        .unwrap();
    let mut writer = PgConnection::connect_with(&options).await.unwrap();
    sqlx::query("BEGIN").execute(&mut writer).await.unwrap();
    sqlx::raw_sql(
        "INSERT INTO deliveries (account_id, channel_kind, event, at, ok) \
         VALUES (1, 'email', 'down', 1, TRUE)",
    )
    .execute(&mut writer)
    .await
    .unwrap();
    let writer_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut writer)
        .await
        .unwrap();
    (options, database, pool, writer, writer_pid)
}

/// Starts this release's migration of the database `options` name, as a
/// server would.
fn spawn_migration(
    options: &PgConnectOptions,
) -> tokio::task::JoinHandle<Result<PostgresStore, StorageError>> {
    let options = options.clone();
    tokio::spawn(async move {
        let pool = PgPoolOptions::new()
            .max_connections(2)
            .connect_with(options)
            .await
            .unwrap();
        PostgresStore::from_pool(pool).await
    })
}

/// Waits until a build of an index is held up by `writer_pid`'s open
/// transaction.
async fn build_waits_for(pool: &sqlx::PgPool, writer_pid: i32) {
    assert!(
        comes_true(
            pool,
            format!(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_progress_create_index \
                 WHERE {writer_pid} = ANY (pg_blocking_pids(pid)))"
            ),
        )
        .await,
        "the index build did not begin"
    );
}

/// Waits for a migration to end, for at most a minute.
async fn migration_ends(
    migrating: tokio::task::JoinHandle<Result<PostgresStore, StorageError>>,
) -> Result<(), StorageError> {
    let store = tokio::time::timeout(std::time::Duration::from_secs(60), migrating)
        .await
        .expect("the migration hung")
        .unwrap()?;
    store.close().await;
    Ok(())
}

/// The outbox index is whole, and every migration is recorded: 0.8.0's
/// 0001 to 0005 and this release's.
async fn fully_migrated(pool: &sqlx::PgPool) {
    let (valid, definition) = outbox_index(pool).await.expect("no outbox index");
    assert!(valid, "{definition}");
    let versions: Vec<i64> =
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(versions, (1..=NEWEST).collect::<Vec<_>>());
}

/// A 0.8.0 server starts with migrations on while 0007 builds the outbox
/// index, and the build goes on. The build does not hold the migration
/// lock, so the old migrator takes it at once rather than wait inside a
/// query whose snapshot the build would wait for, and fails, as it always
/// does once 0006 is applied. The migration finishes on its first try.
#[tokio::test]
async fn postgres_a_previous_migrator_during_the_index_build_fails_alone() {
    let Some(url) = postgres_url() else {
        return;
    };
    let (options, database, pool, mut writer, writer_pid) = before_the_index_build(&url).await;
    let migrating = spawn_migration(&options);
    build_waits_for(&pool, writer_pid).await;

    let previous = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        previous_release_migrates(&options),
    )
    .await
    .expect("the previous release's migrator waited for the build");
    refused_as_unknown(previous.unwrap_err());
    assert!(!migrating.is_finished(), "the build did not wait");

    sqlx::query("COMMIT").execute(&mut writer).await.unwrap();
    writer.close().await.unwrap();
    migration_ends(migrating).await.unwrap();
    fully_migrated(&pool).await;
    // Restarted, it fails the same way.
    refused_as_unknown(previous_release_migrates(&options).await.unwrap_err());
    pool.close().await;
    drop_database(&url, &database).await;
}

/// The same, while another session holds the migration lock: the 0.8.0
/// migrator waits for it inside a query, and the build, at its end, waits
/// out that query's snapshot. That wait is no cycle, as the build's
/// session does not hold the migration lock: past `deadlock_timeout`
/// neither is cancelled. Once the lock is let go, the old migrator fails
/// as before, the build finishes, and the migration records it.
#[tokio::test]
async fn postgres_the_index_build_waits_out_a_previous_migrator() {
    let Some(url) = postgres_url() else {
        return;
    };
    let (options, database, pool, mut writer, writer_pid) = before_the_index_build(&url).await;
    let migrating = spawn_migration(&options);
    build_waits_for(&pool, writer_pid).await;
    let (holder, lock) = hold_migration_lock_on(&options).await;

    let previous = previous_release_migrates(&options);
    let meanwhile = async {
        let waiting = comes_true(
            &pool,
            "SELECT EXISTS (SELECT 1 FROM pg_stat_activity \
             WHERE datname = current_database() \
             AND wait_event_type = 'Lock' AND wait_event = 'advisory')"
                .to_owned(),
        )
        .await;
        assert!(waiting, "the previous migrator did not wait for the lock");
        sqlx::query("COMMIT").execute(&mut writer).await.unwrap();
        // The build gets to its wait for older snapshots, and stays there
        // past the default deadlock_timeout of a second.
        let build_waits = comes_true(
            &pool,
            "SELECT EXISTS (SELECT 1 FROM pg_stat_progress_create_index \
             WHERE datname = current_database() \
             AND phase = 'waiting for old snapshots')"
                .to_owned(),
        )
        .await;
        tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
        let still_waits: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_stat_progress_create_index \
             WHERE datname = current_database() \
             AND phase = 'waiting for old snapshots')",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let finished = migrating.is_finished();
        release_migration_lock(holder, lock).await;
        (build_waits, still_waits, finished)
    };
    let (previous, (build_waits, still_waits, finished)) =
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            tokio::join!(previous, meanwhile)
        })
        .await
        .expect("the previous release's migrator hung");
    assert!(build_waits, "the build did not wait for the old migrator");
    assert!(still_waits && !finished, "the build did not keep waiting");
    refused_as_unknown(previous.unwrap_err());
    writer.close().await.unwrap();
    migration_ends(migrating).await.unwrap();
    fully_migrated(&pool).await;
    pool.close().await;
    drop_database(&url, &database).await;
}

/// Two servers of this release migrate at once while the outbox index is
/// built. The second waits for the first's build rather than take its
/// unfinished index for one left by a failed build and drop it, and both
/// finish.
#[tokio::test]
async fn postgres_concurrent_migrations_build_the_index_once() {
    let Some(url) = postgres_url() else {
        return;
    };
    let (options, database, pool, mut writer, writer_pid) = before_the_index_build(&url).await;
    let first = spawn_migration(&options);
    build_waits_for(&pool, writer_pid).await;
    let second = spawn_migration(&options);
    tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
    let builds: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM pg_stat_progress_create_index \
         WHERE datname = current_database()",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(builds, 1, "the second migration dropped or built the index");
    assert!(!second.is_finished(), "the second migration did not wait");

    sqlx::query("COMMIT").execute(&mut writer).await.unwrap();
    writer.close().await.unwrap();
    migration_ends(first).await.unwrap();
    migration_ends(second).await.unwrap();
    fully_migrated(&pool).await;
    pool.close().await;
    drop_database(&url, &database).await;
}

#[tokio::test]
async fn postgres_documented_outbox_downgrade_stops_before_dropping_data_on_0008() {
    let Some(url) = postgres_url() else { return };
    let sql = include_str!("../../../../deploy/README.md")
        .split_once("Only on PostgreSQL at schema 0007")
        .unwrap()
        .1
        .split_once("```sql")
        .unwrap()
        .1
        .split_once("```")
        .unwrap()
        .0;
    for version in [7, 8] {
        let schema = fresh_schema(&url).await;
        let dir = tempfile::tempdir().unwrap();
        let pool = postgres_pool(&url, &schema).await;
        migrator_through("postgres", version, dir.path())
            .await
            .run(&pool)
            .await
            .unwrap();
        let mut conn = postgres_connection(&url, &schema).await;
        let result = sqlx::raw_sql(sql).execute(&mut conn).await;
        if version == 8 {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("Outbox downgrade requires schema 0007")
            );
            sqlx::query("ROLLBACK").execute(&mut conn).await.unwrap();
            sqlx::query("SELECT outbox_id FROM deliveries, alert_outbox LIMIT 0")
                .execute(&mut conn)
                .await
                .unwrap();
        } else {
            result.unwrap();
        }
        let latest: i64 = sqlx::query_scalar("SELECT max(version) FROM _sqlx_migrations")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(latest, if version == 8 { 8 } else { 5 });
        conn.close().await.unwrap();
        pool.close().await;
        drop_schema(&url, &schema).await;
    }
}
