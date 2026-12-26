//! One account can never read, change or delete another's rows. Every
//! account-scoped call is made from account B against account A's ids, and
//! must behave as if the row did not exist; then A's rows are checked
//! unchanged.

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use uptimefish_core::{CheckResult, Failure, Incident, LocationId, MonitorState, Outcome};
use uptimefish_storage::{
    ChannelConfig, ChannelInput, NewApiToken, Page, Role, StatusPageInput, StatusPageMonitor,
    Storage, StorageError, TimeRange, TokenHash, UserUpdate,
};

use crate::harness::{BASE, DAY, account, monitor, new_user, now, suite, ts, user};

suite!(accounts_cannot_touch_each_other);

fn not_found<T: std::fmt::Debug>(result: Result<T, StorageError>) {
    assert!(
        matches!(result, Err(StorageError::NotFound)),
        "expected NotFound, got {result:?}"
    );
}

async fn accounts_cannot_touch_each_other(store: Arc<dyn Storage>) {
    let a = account(&*store, "A").await;
    let b = account(&*store, "B").await;
    let b_user = user(&*store, &b, "b@example.com").await;

    // Account A's data.
    let a_user = user(&*store, &a, "a@example.com").await;
    let a_token = store
        .create_api_token(
            a.id,
            &NewApiToken {
                user: a_user.id,
                name: "A token".into(),
                token_hash: TokenHash::of("a-token"),
                read_only: false,
                expires_at: None,
            },
            now(),
        )
        .await
        .unwrap();
    store
        .create_session(
            a_user.id,
            &TokenHash::of("a-session"),
            now(),
            ts(BASE + DAY),
        )
        .await
        .unwrap();
    let a_monitor = store
        .create_monitor(
            a.id,
            &monitor("A api"),
            Some(&TokenHash::of("a-ping")),
            now(),
        )
        .await
        .unwrap();
    let m = a_monitor.monitor.id;
    store
        .append_results(&[CheckResult {
            monitor: m,
            location: LocationId(1),
            started_at: ts(BASE),
            elapsed: Duration::from_millis(100),
            outcome: Outcome::Up { status: Some(200) },
            tls_days_remaining: None,
        }])
        .await
        .unwrap();
    let (a_incident, _) = store
        .open_incident(
            &Incident {
                monitor: m,
                started_at: ts(BASE),
                resolved_at: None,
                cause: Failure::Connect,
            },
            &MonitorState::new(),
            None,
        )
        .await
        .unwrap();
    let a_note = store
        .add_incident_note(a.id, a_incident.id, now(), "Looking into it.")
        .await
        .unwrap();
    let a_channel = store
        .create_channel(
            a.id,
            &ChannelInput {
                name: "A mail".into(),
                kind: "email".into(),
                config: ChannelConfig::new(json!({"to": "a@example.com"})),
                enabled: true,
            },
            now(),
        )
        .await
        .unwrap();
    store
        .set_monitor_channels(a.id, m, &[a_channel.id])
        .await
        .unwrap();
    let page_input = StatusPageInput {
        slug: "a-status".into(),
        title: "A".into(),
        description: String::new(),
        published: true,
        custom_hostname: None,
        bar_window: Some(uptimefish_storage::BarWindow::Days90),
        subscriptions_enabled: Some(false),
        use_theme: None,
    };
    let a_page = store
        .create_status_page(a.id, &page_input, now())
        .await
        .unwrap();
    let a_entries = [StatusPageMonitor {
        monitor: m,
        display_name: None,
    }];
    store
        .set_status_page_monitors(a.id, a_page.id, &a_entries)
        .await
        .unwrap();
    store
        .set_setting(a.id, "theme", &json!("dark"))
        .await
        .unwrap();

    // Users and tokens.
    not_found(store.user(b.id, a_user.id).await);
    not_found(
        store
            .update_user(
                b.id,
                a_user.id,
                &UserUpdate {
                    role: Some(Role::Viewer),
                    ..UserUpdate::default()
                },
                now(),
            )
            .await,
    );
    not_found(store.delete_user(b.id, a_user.id).await);
    assert_eq!(
        store.delete_user_sessions(b.id, a_user.id).await.unwrap(),
        0
    );
    assert!(
        store
            .users(b.id)
            .await
            .unwrap()
            .iter()
            .all(|u| u.id == b_user.id)
    );
    assert!(store.api_tokens(b.id).await.unwrap().is_empty());
    not_found(store.delete_api_token(b.id, a_token.id).await);
    not_found(
        store
            .create_api_token(
                b.id,
                &NewApiToken {
                    user: a_user.id,
                    name: "steal".into(),
                    token_hash: TokenHash::of("steal"),
                    read_only: false,
                    expires_at: None,
                },
                now(),
            )
            .await,
    );
    assert!(matches!(
        store
            .create_user(b.id, &new_user("A@example.com", Role::Owner), now())
            .await,
        Err(StorageError::Conflict(_))
    ));

    // Monitors and everything hanging off them.
    let range = TimeRange::new(ts(BASE - DAY), ts(BASE + DAY));
    not_found(store.monitor(b.id, m).await);
    not_found(store.update_monitor(b.id, &a_monitor.monitor, now()).await);
    not_found(store.delete_monitor(b.id, m).await);
    not_found(store.set_ping_token(b.id, m, None, now()).await);
    assert!(store.monitors(b.id).await.unwrap().is_empty());
    assert_eq!(store.count_monitors(b.id).await.unwrap(), 0);
    assert!(store.account_states(b.id).await.unwrap().is_empty());
    not_found(store.results(b.id, m, range, Page::first(10)).await);
    not_found(store.failed_results(b.id, m, range, Page::first(10)).await);
    not_found(store.uptime(b.id, m, range).await);
    not_found(
        store
            .series(b.id, m, range, Duration::from_secs(3_600))
            .await,
    );
    not_found(store.daily_uptime(b.id, m, 7, now()).await);

    // Incidents and notes.
    assert_eq!(store.open_incident_for(b.id, m).await.unwrap(), None);
    not_found(store.incident(b.id, a_incident.id).await);
    assert!(
        store
            .incidents(b.id, Page::first(10))
            .await
            .unwrap()
            .is_empty()
    );
    not_found(store.monitor_incidents(b.id, m, Page::first(10)).await);
    not_found(
        store
            .add_incident_note(b.id, a_incident.id, now(), "spoof")
            .await,
    );
    not_found(store.incident_notes(b.id, a_incident.id).await);
    not_found(store.delete_incident_note(b.id, a_note.id).await);

    // Channels and deliveries.
    let b_input = ChannelInput {
        name: "B".into(),
        kind: "email".into(),
        config: ChannelConfig::new(json!({})),
        enabled: true,
    };
    not_found(store.channel(b.id, a_channel.id).await);
    assert!(store.channels(b.id).await.unwrap().is_empty());
    not_found(
        store
            .update_channel(b.id, a_channel.id, &b_input, now())
            .await,
    );
    not_found(store.delete_channel(b.id, a_channel.id).await);
    not_found(store.set_monitor_channels(b.id, m, &[]).await);
    not_found(store.add_monitor_channel(b.id, m, a_channel.id).await);
    not_found(store.monitor_channels(b.id, m).await);
    assert!(store.channel_links(b.id).await.unwrap().is_empty());
    assert!(
        store
            .deliveries(b.id, Page::first(10))
            .await
            .unwrap()
            .is_empty()
    );

    // Status pages.
    not_found(store.status_page(b.id, a_page.id).await);
    assert!(store.status_pages(b.id).await.unwrap().is_empty());
    not_found(
        store
            .update_status_page(b.id, a_page.id, &page_input, now())
            .await,
    );
    not_found(store.delete_status_page(b.id, a_page.id).await);
    not_found(store.set_status_page_monitors(b.id, a_page.id, &[]).await);
    not_found(store.status_page_monitors(b.id, a_page.id).await);
    let b_page = store
        .create_status_page(
            b.id,
            &StatusPageInput {
                slug: "b-status".into(),
                ..page_input.clone()
            },
            now(),
        )
        .await
        .unwrap();
    not_found(
        store
            .set_status_page_monitors(b.id, b_page.id, &a_entries)
            .await,
    );

    // Settings.
    assert_eq!(store.setting(b.id, "theme").await.unwrap(), None);
    assert!(!store.delete_setting(b.id, "theme").await.unwrap());
    store
        .set_setting(b.id, "theme", &json!("light"))
        .await
        .unwrap();

    // A's data is untouched.
    assert_eq!(store.user(a.id, a_user.id).await.unwrap(), a_user);
    assert_eq!(store.api_tokens(a.id).await.unwrap(), [a_token]);
    assert!(
        store
            .session(&TokenHash::of("a-session"), now())
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(store.monitor(a.id, m).await.unwrap(), a_monitor);
    assert_eq!(
        store
            .results(a.id, m, range, Page::first(10))
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        store.incident(a.id, a_incident.id).await.unwrap(),
        a_incident
    );
    assert_eq!(
        store.incident_notes(a.id, a_incident.id).await.unwrap(),
        [a_note]
    );
    assert_eq!(store.channel(a.id, a_channel.id).await.unwrap(), a_channel);
    assert_eq!(store.monitor_channels(a.id, m).await.unwrap(), [a_channel]);
    assert_eq!(store.status_page(a.id, a_page.id).await.unwrap(), a_page);
    assert_eq!(
        store.status_page_monitors(a.id, a_page.id).await.unwrap(),
        a_entries
    );
    assert_eq!(
        store.setting(a.id, "theme").await.unwrap(),
        Some(json!("dark"))
    );
}
