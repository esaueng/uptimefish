//! Per-account settings.

use std::sync::Arc;

use serde_json::json;
use uptimeworker_storage::{Storage, StorageError};

use crate::harness::{account, suite};

suite!(settings_round_trip);

async fn settings_round_trip(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let other = account(&*store, "Other").await;
    assert_eq!(
        store.setting(acme.id, "dashboard.timezone").await.unwrap(),
        None
    );
    store
        .set_setting(acme.id, "dashboard.timezone", &json!("Europe/Oslo"))
        .await
        .unwrap();
    store
        .set_setting(acme.id, "charts", &json!({"range_days": 7}))
        .await
        .unwrap();
    store
        .set_setting(acme.id, "dashboard.timezone", &json!("UTC"))
        .await
        .unwrap();
    assert_eq!(
        store.setting(acme.id, "dashboard.timezone").await.unwrap(),
        Some(json!("UTC"))
    );
    assert_eq!(
        store.settings(acme.id).await.unwrap(),
        [
            ("charts".to_string(), json!({"range_days": 7})),
            ("dashboard.timezone".to_string(), json!("UTC")),
        ]
    );
    assert!(store.settings(other.id).await.unwrap().is_empty());
    assert!(!store.delete_setting(other.id, "charts").await.unwrap());
    assert!(store.delete_setting(acme.id, "charts").await.unwrap());
    assert_eq!(store.setting(acme.id, "charts").await.unwrap(), None);
    assert!(matches!(
        store.set_setting(acme.id, "Bad Key", &json!(1)).await,
        Err(StorageError::Invalid(_))
    ));
    let big = json!("x".repeat(70_000));
    assert!(matches!(
        store.set_setting(acme.id, "big", &big).await,
        Err(StorageError::Invalid(_))
    ));
}
