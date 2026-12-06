//! Opening a database again reruns migrations without harm, and the
//! in-memory SQLite store works.

use uptimeworker_storage::{SqliteStore, Storage};

use crate::harness::{Backend, account, monitor, now};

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
