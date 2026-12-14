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

fn paired(primary: &str, standby: &str) -> Config {
    let vars = [
        ("SERVER_LISTEN", "127.0.0.1:0"),
        ("DATABASE_URL", primary),
        ("DATABASE_MIGRATE", "false"),
        ("STANDBY_DATABASE_URL", standby),
        ("WITNESS_URL", "https://127.0.0.1:1"),
        ("WITNESS_TOKEN", "witness-0123456789abcdef0123456789abcdef"),
        ("WITNESS_NODE", "b"),
        ("WITNESS_PEER_LISTEN", "127.0.0.1:0"),
        ("WITNESS_PEER_URL", "http://127.0.0.1:1"),
        (
            "WITNESS_PEER_TOKEN",
            "peer-0123456789abcdef0123456789abcdef",
        ),
    ];
    Config::from_sources(
        None,
        vars.into_iter()
            .map(|(k, v)| (format!("UPTIMEFISH_{k}").into(), OsString::from(v))),
        |_| unreachable!(),
        || DatabaseUrl::SqliteMemory,
    )
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cold_start_uses_standby_but_waits_for_a_verified_primary() {
    let Some(url) = postgres_url() else { return };
    let id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let replica = format!("replica_{id}");
    let primary = format!("primary_{id}");
    for schema in [&replica, &primary] {
        run(&url, format!("CREATE SCHEMA {schema}")).await;
    }
    let standby = url_for(&url, &replica, true);
    let primary_url = url_for(&url, &primary, false);
    let dir = tempfile::tempdir().unwrap();
    let hooks = || Hooks {
        spool_root: Some(dir.path().join("spool")),
        ..Hooks::default()
    };
    let config = paired(&primary_url, &standby);
    // Empty standby cannot be used as proof of a valid installation.
    assert!(matches!(
        server::start(&config, hooks()).await,
        Err(StartError::Database(_))
    ));
    let source = PostgresStore::connect(&url_for(&url, &replica, false))
        .await
        .unwrap();
    assert!(matches!(
        server::start(&config, hooks()).await,
        Err(StartError::NoAccount)
    ));
    source
        .ensure_default_account(Timestamp::from_unix_millis(0))
        .await
        .unwrap();
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(8))
        .build()
        .unwrap();
    // A listener that cannot complete a Postgres handshake must not delay startup.
    let offline = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let unavailable = paired(
        &format!("postgres://{}/db", offline.local_addr().unwrap()),
        &standby,
    );
    let running = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        server::start(&unavailable, hooks()),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(running.witness().is_some() && running.peer_addr().is_some());
    let base = format!("http://{}", running.local_addr());
    assert_eq!(
        client
            .get(format!("{base}/healthz"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    for path in ["/readyz", "/api/v1/monitors", "/"] {
        let response = client.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(response.status(), 503);
        assert!(response.headers().contains_key("x-request-id"));
        if path != "/readyz" {
            assert_eq!(response.headers()["cache-control"], "no-store");
        }
    }
    running.shutdown().await.unwrap();
    drop(offline);

    // An answering primary with missing migrations, then a migrated one
    // without an account. Neither should open the first-user setup page.
    let running = server::start(&config, hooks()).await.unwrap();
    let home = format!("http://{}/", running.local_addr());
    assert_eq!(client.get(&home).send().await.unwrap().status(), 503);
    let writer = PostgresStore::connect(&primary_url).await.unwrap();
    assert_eq!(client.get(&home).send().await.unwrap().status(), 503);
    assert!(writer.default_account().await.unwrap().is_none());
    writer
        .ensure_default_account(Timestamp::from_unix_millis(0))
        .await
        .unwrap();
    let status = client.get(&home).send().await.unwrap().status();
    assert!(status.is_success() || status.is_redirection(), "{status}");
    running.shutdown().await.unwrap();
    // A primary in read-only mode can answer every schema and account
    // query. It must still keep the API closed.
    let read_only = paired(&url_for(&url, &primary, true), &standby);
    let running = server::start(&read_only, hooks()).await.unwrap();
    let home = format!("http://{}/", running.local_addr());
    assert_eq!(client.get(home).send().await.unwrap().status(), 503);
    running.shutdown().await.unwrap();
    // A pending session can recover while the configured standby is
    // unavailable. No witness grant or operator configuration edit needed.
    let root = dir.path().join("spool");
    let header = uptimefish_spool::Header::new(
        "b",
        Some(7),
        Timestamp::EPOCH,
        "test",
        writer.spool_cluster_id().await.unwrap(),
        uptimefish_spool::Standby {
            replay_lsn: "0/1".into(),
            replay_at: Timestamp::EPOCH,
        },
    )
    .unwrap();
    {
        let spool = uptimefish_spool::Spool::open(&root).unwrap();
        spool
            .create(&header, Default::default(), uptimefish_spool::SystemDisk)
            .unwrap()
            .seal()
            .await
            .unwrap();
    }
    let offline = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = paired(
        &primary_url,
        &format!("postgres://{}/db", offline.local_addr().unwrap()),
    );
    let running = tokio::time::timeout(
        std::time::Duration::from_secs(6),
        server::start(&config, hooks()),
    )
    .await
    .unwrap()
    .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(6), async {
        while !root.join("replayed").join(header.session.as_str()).is_dir() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert!(writer.replay_finished(&header.session).await.unwrap());
    running.shutdown().await.unwrap();
    writer.close().await;
    source.close().await;
    for schema in [&replica, &primary] {
        run(&url, format!("DROP SCHEMA {schema} CASCADE")).await;
    }
}

#[tokio::test]
async fn direct_config_cannot_enable_standby_on_a() {
    let mut config = paired(
        "postgres://127.0.0.1:1/db",
        "postgres://127.0.0.1:1/replica",
    );
    let witness = config.witness.as_mut().unwrap();
    witness.node = Some(uptimefish_server::config::Node::A);
    witness.peer.as_mut().unwrap().node = uptimefish_server::config::Node::A;
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        server::start(&config, Hooks::default()),
    )
    .await;
    assert!(matches!(
        result,
        Ok(Err(StartError::Database(
            uptimefish_storage::StorageError::Invalid(_)
        )))
    ));
}
