//! Monitor groups, tags and bulk monitor changes.

use std::sync::Arc;

use uptimeworker_core::MonitorId;
use uptimeworker_storage::{ConflictKind, MonitorGroupId, Storage, StorageError, TagId};

use crate::harness::{account, monitor, now, suite, ts};

suite!(
    groups_round_trip,
    tags_round_trip,
    bulk_pause_and_delete,
    labels_stay_in_their_account
);

async fn groups_round_trip(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await.id;
    let api = store
        .create_monitor(acme, &monitor("api"), None, now())
        .await
        .unwrap();
    let web = store
        .create_monitor(acme, &monitor("web"), None, now())
        .await
        .unwrap();
    assert_eq!(api.group, None);

    let prod = store
        .create_group(acme, " Production ", ts(1))
        .await
        .unwrap();
    assert_eq!(prod.name, "Production");
    let staging = store.create_group(acme, "Staging", ts(2)).await.unwrap();
    assert!(staging.position > prod.position, "new groups go last");
    name_taken(store.create_group(acme, "production", ts(3)).await);
    assert!(matches!(
        store.create_group(acme, "  ", ts(3)).await,
        Err(StorageError::Invalid(_))
    ));

    let renamed = store
        .rename_group(acme, staging.id, "Pre-prod", ts(4))
        .await
        .unwrap();
    assert_eq!(renamed.name, "Pre-prod");
    assert_eq!(renamed.updated_at, ts(4));
    name_taken(
        store
            .rename_group(acme, staging.id, "PRODUCTION", ts(4))
            .await,
    );

    store
        .reorder_groups(acme, &[staging.id, prod.id], ts(5))
        .await
        .unwrap();
    let names: Vec<String> = store
        .groups(acme)
        .await
        .unwrap()
        .into_iter()
        .map(|g| g.name)
        .collect();
    assert_eq!(names, ["Pre-prod", "Production"]);

    store
        .set_monitors_group(
            acme,
            &[api.monitor.id, web.monitor.id],
            Some(prod.id),
            ts(6),
        )
        .await
        .unwrap();
    assert_eq!(
        store.monitor(acme, api.monitor.id).await.unwrap().group,
        Some(prod.id)
    );
    store
        .set_monitors_group(acme, &[web.monitor.id], None, ts(7))
        .await
        .unwrap();
    assert_eq!(
        store.monitor(acme, web.monitor.id).await.unwrap().group,
        None
    );

    // Deleting a group leaves its monitors ungrouped.
    store.delete_group(acme, prod.id).await.unwrap();
    assert_eq!(
        store.monitor(acme, api.monitor.id).await.unwrap().group,
        None
    );
    not_found(store.delete_group(acme, prod.id).await);
    not_found(
        store
            .set_monitors_group(acme, &[api.monitor.id], Some(prod.id), ts(8))
            .await,
    );
}

async fn tags_round_trip(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await.id;
    let api = store
        .create_monitor(acme, &monitor("api"), None, now())
        .await
        .unwrap()
        .monitor
        .id;
    let web = store
        .create_monitor(acme, &monitor("web"), None, now())
        .await
        .unwrap()
        .monitor
        .id;
    let eu = store.create_tag(acme, "eu", ts(1)).await.unwrap();
    let critical = store.create_tag(acme, "critical", ts(1)).await.unwrap();
    name_taken(store.create_tag(acme, "EU", ts(1)).await);
    let names: Vec<String> = store
        .tags(acme)
        .await
        .unwrap()
        .into_iter()
        .map(|t| t.name)
        .collect();
    assert_eq!(names, ["critical", "eu"], "by name");

    store
        .set_monitor_tags(acme, api, &[eu.id, critical.id, eu.id])
        .await
        .unwrap();
    store.tag_monitors(acme, &[api, web], eu.id).await.unwrap();
    store.tag_monitors(acme, &[web], eu.id).await.unwrap();
    let mut pairs = store.monitor_tags(acme).await.unwrap();
    pairs.sort();
    let mut expected = vec![(api, eu.id), (api, critical.id), (web, eu.id)];
    expected.sort();
    assert_eq!(pairs, expected);

    store
        .untag_monitors(acme, &[api, web], eu.id)
        .await
        .unwrap();
    assert_eq!(
        store.monitor_tags(acme).await.unwrap(),
        vec![(api, critical.id)]
    );
    store.set_monitor_tags(acme, api, &[]).await.unwrap();
    assert!(store.monitor_tags(acme).await.unwrap().is_empty());

    let renamed = store.rename_tag(acme, eu.id, "europe").await.unwrap();
    assert_eq!(renamed.name, "europe");
    store.set_monitor_tags(acme, web, &[eu.id]).await.unwrap();
    store.delete_tag(acme, eu.id).await.unwrap();
    assert!(store.monitor_tags(acme).await.unwrap().is_empty());
    not_found(store.set_monitor_tags(acme, web, &[eu.id]).await);
    // Deleting a monitor drops its tags.
    store
        .set_monitor_tags(acme, web, &[critical.id])
        .await
        .unwrap();
    store.delete_monitor(acme, web).await.unwrap();
    assert!(store.monitor_tags(acme).await.unwrap().is_empty());
}

async fn bulk_pause_and_delete(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await.id;
    let mut ids = Vec::new();
    for name in ["a", "b", "c"] {
        let record = store
            .create_monitor(acme, &monitor(name), None, now())
            .await
            .unwrap();
        ids.push(record.monitor.id);
    }
    let mut changed = store
        .set_monitors_paused(acme, &[ids[0], ids[1]], true, ts(1))
        .await
        .unwrap();
    changed.sort();
    assert_eq!(changed, vec![ids[0], ids[1]]);
    // Only monitors whose flag changes are reported.
    let changed = store
        .set_monitors_paused(acme, &ids, true, ts(2))
        .await
        .unwrap();
    assert_eq!(changed, vec![ids[2]]);
    assert!(store.monitor(acme, ids[1]).await.unwrap().monitor.paused);
    let changed = store
        .set_monitors_paused(acme, &[ids[1]], false, ts(3))
        .await
        .unwrap();
    assert_eq!(changed, vec![ids[1]]);

    store
        .delete_monitors(acme, &[ids[0], ids[2]])
        .await
        .unwrap();
    let left: Vec<MonitorId> = store
        .monitors(acme)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.monitor.id)
        .collect();
    assert_eq!(left, vec![ids[1]]);
    not_found(store.delete_monitors(acme, &[ids[0]]).await);
}

async fn labels_stay_in_their_account(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await.id;
    let other = account(&*store, "Other").await.id;
    let ours = store
        .create_monitor(acme, &monitor("ours"), None, now())
        .await
        .unwrap()
        .monitor
        .id;
    let theirs = store
        .create_monitor(other, &monitor("theirs"), None, now())
        .await
        .unwrap()
        .monitor
        .id;
    let our_group = store.create_group(acme, "Prod", ts(1)).await.unwrap();
    // The same name is fine in another account.
    let their_group = store.create_group(other, "Prod", ts(1)).await.unwrap();
    let our_tag = store.create_tag(acme, "eu", ts(1)).await.unwrap();
    let their_tag = store.create_tag(other, "eu", ts(1)).await.unwrap();

    assert_eq!(store.groups(acme).await.unwrap(), vec![our_group.clone()]);
    not_found(
        store
            .rename_group(acme, their_group.id, "x", ts(2))
            .await
            .map(drop),
    );
    not_found(store.delete_group(acme, their_group.id).await);
    not_found(
        store
            .reorder_groups(acme, &[their_group.id, our_group.id], ts(2))
            .await,
    );
    not_found(
        store
            .set_monitors_group(acme, &[ours], Some(their_group.id), ts(2))
            .await,
    );
    not_found(
        store
            .set_monitors_group(acme, &[ours, theirs], Some(our_group.id), ts(2))
            .await,
    );
    assert_eq!(
        store.monitor(acme, ours).await.unwrap().group,
        None,
        "unchanged"
    );
    assert_eq!(store.monitor(other, theirs).await.unwrap().group, None);

    not_found(store.rename_tag(acme, their_tag.id, "x").await.map(drop));
    not_found(store.delete_tag(acme, their_tag.id).await);
    not_found(store.set_monitor_tags(acme, ours, &[their_tag.id]).await);
    not_found(store.set_monitor_tags(acme, theirs, &[our_tag.id]).await);
    not_found(store.tag_monitors(acme, &[ours, theirs], our_tag.id).await);
    not_found(store.tag_monitors(acme, &[ours], their_tag.id).await);
    assert!(store.monitor_tags(acme).await.unwrap().is_empty());
    assert!(store.monitor_tags(other).await.unwrap().is_empty());

    not_found(
        store
            .set_monitors_paused(acme, &[ours, theirs], true, ts(3))
            .await
            .map(drop),
    );
    assert!(!store.monitor(acme, ours).await.unwrap().monitor.paused);
    not_found(store.delete_monitors(acme, &[theirs]).await);
    assert!(store.monitor(other, theirs).await.is_ok());

    // Ids that do not exist at all are NotFound too.
    not_found(
        store
            .set_monitors_group(acme, &[ours], Some(MonitorGroupId(999_999)), ts(4))
            .await,
    );
    not_found(store.set_monitor_tags(acme, ours, &[TagId(999_999)]).await);
}

pub fn not_found<T: std::fmt::Debug>(result: Result<T, StorageError>) {
    assert!(matches!(result, Err(StorageError::NotFound)), "{result:?}");
}

fn name_taken<T: std::fmt::Debug>(result: Result<T, StorageError>) {
    assert!(
        matches!(result, Err(StorageError::Conflict(ConflictKind::Name))),
        "{result:?}"
    );
}
