//! A server with `[database] migrate = false`, against Postgres. Runs when
//! `UPTIMEFISH_TEST_POSTGRES_URL` is set, in a fresh schema dropped
//! afterwards, as the storage tests do; otherwise it passes without doing
//! anything, except in CI, where it fails.

use std::ffi::OsString;
use std::time::{SystemTime, UNIX_EPOCH};

use sqlx::AssertSqlSafe;
use uptimefish_core::Timestamp;
use uptimefish_server::config::DatabaseUrl;
use uptimefish_server::server::{self, Hooks, StartError};
use uptimefish_server::{Config, report};
use uptimefish_storage::{PostgresStore, Storage};

const POSTGRES_URL: &str = "UPTIMEFISH_TEST_POSTGRES_URL";

fn postgres_url() -> Option<String> {
    let url = std::env::var(POSTGRES_URL).ok();
    assert!(
        url.is_some() || std::env::var_os("CI").is_none(),
        "{POSTGRES_URL} must be set in CI"
    );
    url
}

/// `url` with `search_path` set to `schema`, and every transaction
/// read-only if `read_only`, as on a hot standby.
fn url_for(url: &str, schema: &str, read_only: bool) -> String {
    let sep = if url.contains('?') { '&' } else { '?' };
    let mut url = format!("{url}{sep}options[search_path]={schema}");
    if read_only {
        url.push_str("&options[default_transaction_read_only]=on");
    }
    url
}

fn config(database_url: &str) -> Config {
    let vars = [
        ("UPTIMEFISH_SERVER_LISTEN", "127.0.0.1:0"),
        ("UPTIMEFISH_LOG_LEVEL", "warn"),
        ("UPTIMEFISH_DATABASE_URL", database_url),
        ("UPTIMEFISH_DATABASE_MIGRATE", "false"),
    ];
    let config = Config::from_sources(
        None,
        vars.iter()
            .map(|(k, v)| (OsString::from(k), OsString::from(v))),
        |_| unreachable!(),
        || DatabaseUrl::SqliteMemory,
    )
    .unwrap();
    assert!(!config.migrate);
    config
}

async fn run(url: &str, sql: String) {
    let pool = sqlx::PgPool::connect(url).await.unwrap();
    sqlx::query(AssertSqlSafe(sql))
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
}

/// Regression: with `migrate = false` the server made the default account
/// when there was none, writing to a database it must only read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_an_account_it_refuses_to_start_and_creates_none() {
    let Some(url) = postgres_url() else {
        eprintln!("{POSTGRES_URL} is not set; skipping");
        return;
    };
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    let schema = format!("uwtest_server_{}_{nanos}", std::process::id());
    run(&url, format!("CREATE SCHEMA {schema}")).await;

    // Migrated by a server that migrates, which has not made the account.
    let migrating = PostgresStore::connect(&url_for(&url, &schema, false))
        .await
        .unwrap();

    for read_only in [false, true] {
        let config = config(&url_for(&url, &schema, read_only));
        let error = server::start(&config, Hooks::default()).await.unwrap_err();
        assert!(matches!(error, StartError::NoAccount), "{}", report(&error));
        assert!(report(&error).contains("no account yet"), "{error}");
    }
    assert_eq!(migrating.default_account().await.unwrap(), None);

    // Once the migrating server has made it, the node starts.
    let account = migrating
        .ensure_default_account(Timestamp::from_unix_millis(0))
        .await
        .unwrap();
    let running = server::start(&config(&url_for(&url, &schema, false)), Hooks::default())
        .await
        .unwrap();
    running.shutdown().await.unwrap();
    assert_eq!(migrating.default_account().await.unwrap(), Some(account));
    migrating.close().await;

    run(&url, format!("DROP SCHEMA {schema} CASCADE")).await;
}
