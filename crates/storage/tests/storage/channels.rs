//! Notification channels, monitor links, the delivery log and monthly counts.

use std::sync::Arc;

use serde_json::json;
use uptimefish_core::{Failure, Incident, MonitorState};
use uptimefish_storage::{
    ChannelConfig, ChannelInput, ConflictKind, DeliveryKey, EMAIL_KIND, NewDelivery, Page, Storage,
    StorageError, month_bounds,
};

use crate::harness::{BASE, Backend, account, backend_suite, monitor, now, suite, ts};

suite!(
    channels_round_trip,
    monitor_links_replace_atomically,
    monitors_are_counted_per_channel,
    deliveries_are_logged,
    a_delivery_key_is_logged_once,
    concurrent_writes_of_one_key_store_one_entry,
    monthly_email_count_respects_month_boundaries,
);

backend_suite!(a_retry_finds_a_write_that_commits_during_its_checks);

fn email(name: &str) -> ChannelInput {
    ChannelInput {
        name: name.into(),
        kind: EMAIL_KIND.into(),
        config: ChannelConfig::new(json!({"to": "ops@example.com"})),
        enabled: true,
    }
}

fn slack() -> ChannelInput {
    ChannelInput {
        name: "Slack".into(),
        kind: "slack".into(),
        config: ChannelConfig::new(json!({"webhook": "https://hooks.example/secret"})),
        enabled: false,
    }
}

async fn channels_round_trip(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let mail = store
        .create_channel(acme.id, &email("On call"), ts(1))
        .await
        .unwrap();
    assert_eq!(mail.kind, "email");
    assert_eq!(mail.config.expose(), &json!({"to": "ops@example.com"}));
    assert!(mail.enabled);
    let chat = store
        .create_channel(acme.id, &slack(), ts(2))
        .await
        .unwrap();
    assert_eq!(store.channel(acme.id, chat.id).await.unwrap(), chat);
    assert_eq!(
        store.channels(acme.id).await.unwrap(),
        [mail.clone(), chat.clone()]
    );

    let mut change = slack();
    change.enabled = true;
    change.config = ChannelConfig::new(json!({"webhook": "https://hooks.example/rotated"}));
    let updated = store
        .update_channel(acme.id, chat.id, &change, ts(3))
        .await
        .unwrap();
    assert!(updated.enabled);
    assert_eq!(updated.config, change.config);
    assert_eq!((updated.created_at, updated.updated_at), (ts(2), ts(3)));

    let mut bad = slack();
    bad.kind = "not a kind".into();
    assert!(matches!(
        store.create_channel(acme.id, &bad, now()).await,
        Err(StorageError::Invalid(_))
    ));

    store.delete_channel(acme.id, chat.id).await.unwrap();
    assert!(matches!(
        store.channel(acme.id, chat.id).await,
        Err(StorageError::NotFound)
    ));
    assert!(matches!(
        store.delete_channel(acme.id, chat.id).await,
        Err(StorageError::NotFound)
    ));
}

async fn monitor_links_replace_atomically(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let other = account(&*store, "Other").await;
    let id = store
        .create_monitor(acme.id, &monitor("api"), None, now())
        .await
        .unwrap()
        .monitor
        .id;
    let mail = store
        .create_channel(acme.id, &email("Mail"), now())
        .await
        .unwrap();
    let chat = store
        .create_channel(acme.id, &slack(), now())
        .await
        .unwrap();
    let foreign = store
        .create_channel(other.id, &email("Theirs"), now())
        .await
        .unwrap();

    store
        .set_monitor_channels(acme.id, id, &[chat.id, mail.id, chat.id])
        .await
        .unwrap();
    assert_eq!(
        store.monitor_channels(acme.id, id).await.unwrap(),
        [mail.clone(), chat.clone()]
    );

    // A channel from another account fails the whole change.
    assert!(matches!(
        store
            .set_monitor_channels(acme.id, id, &[mail.id, foreign.id])
            .await,
        Err(StorageError::NotFound)
    ));
    assert_eq!(store.monitor_channels(acme.id, id).await.unwrap().len(), 2);

    store
        .set_monitor_channels(acme.id, id, &[chat.id])
        .await
        .unwrap();
    assert_eq!(
        store.monitor_channels(acme.id, id).await.unwrap(),
        std::slice::from_ref(&chat)
    );
    store.delete_channel(acme.id, chat.id).await.unwrap();
    assert!(
        store
            .monitor_channels(acme.id, id)
            .await
            .unwrap()
            .is_empty()
    );
}

async fn monitors_are_counted_per_channel(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let other = account(&*store, "Other").await;
    assert!(
        store
            .channel_monitor_counts(acme.id)
            .await
            .unwrap()
            .is_empty()
    );
    let mut channels = Vec::new();
    for (account, name) in [
        (acme.id, "Mail"),
        (acme.id, "Unused"),
        (acme.id, "Chat"),
        (other.id, "Theirs"),
    ] {
        let channel = store
            .create_channel(account, &email(name), now())
            .await
            .unwrap();
        channels.push(channel.id);
    }
    let [mail, _, chat, theirs] = channels[..] else {
        unreachable!("four channels");
    };
    let mut monitors = Vec::new();
    for (account, name, linked) in [
        (acme.id, "api", vec![mail, chat]),
        (acme.id, "web", vec![mail]),
        (acme.id, "job", vec![]),
        (other.id, "theirs", vec![theirs]),
    ] {
        let id = store
            .create_monitor(account, &monitor(name), None, now())
            .await
            .unwrap()
            .monitor
            .id;
        store
            .set_monitor_channels(account, id, &linked)
            .await
            .unwrap();
        monitors.push(id);
    }
    let counts = store.channel_monitor_counts(acme.id).await.unwrap();
    assert_eq!(counts, [(mail, 2), (chat, 1)]);
    let counts = store.channel_monitor_counts(other.id).await.unwrap();
    assert_eq!(counts, [(theirs, 1)]);

    store.delete_monitor(acme.id, monitors[0]).await.unwrap();
    let counts = store.channel_monitor_counts(acme.id).await.unwrap();
    assert_eq!(counts, [(mail, 1)]);
}

fn delivery(account: uptimefish_storage::AccountId, kind: &str, at: i64, ok: bool) -> NewDelivery {
    NewDelivery {
        account,
        channel: None,
        incident: None,
        channel_kind: kind.into(),
        event: "down".into(),
        at: ts(at),
        ok,
        error_code: (!ok).then(|| "http_500".into()),
        key: None,
        outbox: None,
        lease_epoch: None,
        subscriber: None,
    }
}

fn key(byte: u8) -> Option<DeliveryKey> {
    Some(DeliveryKey::from_bytes([byte; 16]))
}

async fn email_count(store: &dyn Storage, account: uptimefish_storage::AccountId) -> u32 {
    store
        .count_monthly_deliveries(account, EMAIL_KIND, ts(BASE))
        .await
        .unwrap()
}

async fn a_delivery_key_is_logged_once(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let mail = store
        .create_channel(acme.id, &email("Mail"), now())
        .await
        .unwrap();
    let sent = NewDelivery {
        channel: Some(mail.id),
        key: key(1),
        ..delivery(acme.id, EMAIL_KIND, BASE, true)
    };
    // A retry after a lost reply writes the same key again.
    let first = store.record_delivery(&sent).await.unwrap();
    let again = store.record_delivery(&sent).await.unwrap();
    assert_eq!(again, first);
    assert_eq!(first.key, key(1));
    assert_eq!(
        store.deliveries(acme.id, Page::first(10)).await.unwrap(),
        std::slice::from_ref(&first)
    );
    assert_eq!(email_count(&*store, acme.id).await, 1);

    // The same key on a send to another channel, or for another incident,
    // is another delivery.
    let pager = store
        .create_channel(acme.id, &email("Pager"), now())
        .await
        .unwrap();
    let id = store
        .create_monitor(acme.id, &monitor("api"), None, now())
        .await
        .unwrap()
        .monitor
        .id;
    let (incident, _) = store
        .open_incident(
            &Incident {
                monitor: id,
                started_at: now(),
                resolved_at: None,
                cause: Failure::Dns,
            },
            &MonitorState::new(),
            None,
        )
        .await
        .unwrap();
    for other in [
        NewDelivery {
            channel: Some(pager.id),
            ..sent.clone()
        },
        NewDelivery {
            channel: None,
            ..sent.clone()
        },
    ] {
        assert!(matches!(
            store.record_delivery(&other).await,
            Err(StorageError::Conflict(ConflictKind::Other))
        ));
    }
    let for_incident = NewDelivery {
        incident: Some(incident.id),
        key: key(4),
        ..sent.clone()
    };
    store.record_delivery(&for_incident).await.unwrap();
    assert!(matches!(
        store
            .record_delivery(&NewDelivery {
                incident: None,
                ..for_incident
            })
            .await,
        Err(StorageError::Conflict(ConflictKind::Other))
    ));
    assert_eq!(email_count(&*store, acme.id).await, 2);

    // Found by its key even after its channel is gone.
    store.delete_channel(acme.id, mail.id).await.unwrap();
    let after_delete = store.record_delivery(&sent).await.unwrap();
    assert_eq!(after_delete.id, first.id);
    assert_eq!(after_delete.channel, None);

    // A key reused for another delivery is refused and stores nothing.
    for other in [
        NewDelivery {
            event: "recovered".into(),
            ..sent.clone()
        },
        NewDelivery {
            channel: None,
            ..delivery(acme.id, EMAIL_KIND, BASE, false)
        },
    ] {
        assert!(matches!(
            store
                .record_delivery(&NewDelivery {
                    key: key(1),
                    ..other
                })
                .await,
            Err(StorageError::Conflict(ConflictKind::Other))
        ));
    }
    let other = account(&*store, "Other").await;
    assert!(matches!(
        store
            .record_delivery(&NewDelivery {
                key: key(1),
                ..delivery(other.id, EMAIL_KIND, BASE, true)
            })
            .await,
        Err(StorageError::Conflict(ConflictKind::Other))
    ));

    // Entries without a key never conflict, and other keys are separate.
    let keyless = delivery(acme.id, EMAIL_KIND, BASE + 1, true);
    store.record_delivery(&keyless).await.unwrap();
    store.record_delivery(&keyless).await.unwrap();
    store
        .record_delivery(&NewDelivery {
            key: key(2),
            ..delivery(acme.id, EMAIL_KIND, BASE + 2, true)
        })
        .await
        .unwrap();
    let log = store.deliveries(acme.id, Page::first(10)).await.unwrap();
    assert_eq!(log.len(), 5);
    assert_eq!(
        log.iter().map(|d| d.key).collect::<Vec<_>>(),
        [key(2), None, None, key(4), key(1)]
    );
    assert_eq!(email_count(&*store, acme.id).await, 5);
    assert!(
        store
            .deliveries(other.id, Page::first(10))
            .await
            .unwrap()
            .is_empty()
    );
}

async fn a_retry_finds_a_write_that_commits_during_its_checks(backend: &Backend) {
    let store = backend.store.clone();
    let acme = account(&*store, "Acme").await;
    let mail = store
        .create_channel(acme.id, &email("Mail"), now())
        .await
        .unwrap();
    let sent = NewDelivery {
        channel: Some(mail.id),
        key: key(5),
        ..delivery(acme.id, EMAIL_KIND, BASE, true)
    };
    // The first write, still committing, and an admin deleting its channel.
    // In Postgres the retry misses the uncommitted entry, then waits to
    // check the channel and finds it gone; SQLite runs it after the commit.
    let holder = backend
        .hold_table(
            "channels",
            &format!(
                "INSERT INTO deliveries                  (account_id, channel_id, channel_kind, event, at, ok, delivery_key)                  VALUES ({}, {}, 'email', 'down', {BASE}, TRUE, '{}');                  DELETE FROM channels WHERE id = {};",
                acme.id.get(),
                mail.id.get(),
                DeliveryKey::from_bytes([5; 16]),
                mail.id.get(),
            ),
        )
        .await;
    let retry = tokio::spawn({
        let store = store.clone();
        async move { store.record_delivery(&sent).await }
    });
    let mut holder = holder;
    holder.wait_for_waiter().await;
    holder.release().await;
    let logged = retry.await.unwrap().unwrap();
    assert_eq!(logged.key, key(5));
    assert_eq!(logged.channel, None);
    assert_eq!(email_count(&*store, acme.id).await, 1);
}

async fn concurrent_writes_of_one_key_store_one_entry(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let sent = NewDelivery {
        key: key(3),
        ..delivery(acme.id, EMAIL_KIND, BASE, true)
    };
    let writes = (0..4).map(|_| {
        let store = store.clone();
        let sent = sent.clone();
        tokio::spawn(async move { store.record_delivery(&sent).await.unwrap() })
    });
    let mut ids = Vec::new();
    for write in writes.collect::<Vec<_>>() {
        ids.push(write.await.unwrap().id);
    }
    ids.dedup();
    assert_eq!(ids.len(), 1, "every write returns the one entry");
    assert_eq!(email_count(&*store, acme.id).await, 1);
}

async fn deliveries_are_logged(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let other = account(&*store, "Other").await;
    let id = store
        .create_monitor(acme.id, &monitor("api"), None, now())
        .await
        .unwrap()
        .monitor
        .id;
    let (incident, _) = store
        .open_incident(
            &Incident {
                monitor: id,
                started_at: now(),
                resolved_at: None,
                cause: Failure::Dns,
            },
            &MonitorState::new(),
            None,
        )
        .await
        .unwrap();
    let mail = store
        .create_channel(acme.id, &email("Mail"), now())
        .await
        .unwrap();
    let foreign = store
        .create_channel(other.id, &email("Theirs"), now())
        .await
        .unwrap();

    let first = store
        .record_delivery(&NewDelivery {
            channel: Some(mail.id),
            incident: Some(incident.id),
            ..delivery(acme.id, EMAIL_KIND, BASE, true)
        })
        .await
        .unwrap();
    assert_eq!(first.channel, Some(mail.id));
    assert_eq!(first.incident, Some(incident.id));
    let failed = store
        .record_delivery(&delivery(acme.id, "slack", BASE + 1, false))
        .await
        .unwrap();
    assert_eq!(failed.error_code.as_deref(), Some("http_500"));
    assert_eq!(
        store.deliveries(acme.id, Page::first(10)).await.unwrap(),
        [failed, first.clone()]
    );

    // Channels and incidents must be in the delivery's account.
    assert!(matches!(
        store
            .record_delivery(&NewDelivery {
                channel: Some(foreign.id),
                ..delivery(acme.id, EMAIL_KIND, BASE, true)
            })
            .await,
        Err(StorageError::NotFound)
    ));
    assert!(matches!(
        store
            .record_delivery(&NewDelivery {
                incident: Some(incident.id),
                ..delivery(other.id, EMAIL_KIND, BASE, true)
            })
            .await,
        Err(StorageError::NotFound)
    ));
    assert!(matches!(
        store
            .record_delivery(&delivery(acme.id, "has space", BASE, true))
            .await,
        Err(StorageError::Invalid(_))
    ));

    // Deleting the channel keeps the entry and its count.
    store.delete_channel(acme.id, mail.id).await.unwrap();
    let kept = &store.deliveries(acme.id, Page::new(1, 1)).await.unwrap()[0];
    assert_eq!(kept.id, first.id);
    assert_eq!(kept.channel, None);
    assert_eq!(
        store
            .count_monthly_deliveries(acme.id, EMAIL_KIND, ts(BASE))
            .await
            .unwrap(),
        1
    );

    assert_eq!(store.prune_deliveries(ts(BASE + 1)).await.unwrap(), 1);
    assert_eq!(
        store
            .deliveries(acme.id, Page::first(10))
            .await
            .unwrap()
            .len(),
        1
    );
}

async fn monthly_email_count_respects_month_boundaries(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let other = account(&*store, "Other").await;
    // BASE is 2026-01-01T00:00:00Z.
    let (dec_start, jan_start) = month_bounds(ts(BASE - 1));
    assert_eq!(jan_start, ts(BASE));
    let (_, feb_start) = month_bounds(ts(BASE));
    let feb = feb_start.as_unix_millis();
    for entry in [
        delivery(acme.id, EMAIL_KIND, dec_start.as_unix_millis(), true),
        delivery(acme.id, EMAIL_KIND, BASE - 1, true),
        delivery(acme.id, EMAIL_KIND, BASE, true),
        delivery(acme.id, EMAIL_KIND, BASE + 5, false),
        delivery(acme.id, "slack", BASE + 6, true),
        delivery(other.id, EMAIL_KIND, BASE + 7, true),
        delivery(acme.id, EMAIL_KIND, feb - 1, true),
        delivery(acme.id, EMAIL_KIND, feb, true),
    ] {
        store.record_delivery(&entry).await.unwrap();
    }
    let count = |at: i64| {
        let store = store.clone();
        async move {
            store
                .count_monthly_deliveries(acme.id, EMAIL_KIND, ts(at))
                .await
                .unwrap()
        }
    };
    assert_eq!(count(BASE - 1).await, 2, "December");
    assert_eq!(
        count(BASE).await,
        2,
        "January: failed, Slack and other account excluded"
    );
    assert_eq!(
        count(feb - 1).await,
        2,
        "any time in January counts January"
    );
    assert_eq!(count(feb).await, 1, "February");
    assert_eq!(
        store
            .count_monthly_deliveries(acme.id, "slack", ts(BASE))
            .await
            .unwrap(),
        1
    );
}
