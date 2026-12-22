//! Monitors, limits, results and incidents.

use std::time::Duration;

use axum::http::StatusCode;
use serde_json::json;
use uptimefish_core::{
    CheckResult, Failure, Incident, Interval, Limits, LocationId, MonitorId, MonitorState, Outcome,
    Status, Timestamp,
};

use crate::harness::{Recorded, START, app, app_with, heartbeat_monitor, http_monitor};

#[tokio::test]
async fn crud_pause_resume_and_events() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let created = app
        .post("/api/v1/monitors")
        .auth(&owner)
        .json(http_monitor("  Site  ", 60))
        .send()
        .await;
    created.expect(StatusCode::CREATED, "");
    let id = created.body["id"].as_u64().unwrap();
    assert_eq!(created.body["name"], "Site");
    assert_eq!(created.body["interval"], 60);
    assert_eq!(created.body["timeout"], 5000);
    assert_eq!(created.body["paused"], false);
    assert_eq!(created.body["has_ping_token"], false);
    assert!(created.body.get("ping_token").is_none());
    assert_eq!(app.events.take(), [Recorded::Changed(MonitorId(id))]);

    let mut changed = http_monitor("Renamed", 120);
    changed["check"]["url"] = json!("https://example.org/");
    let updated = app
        .put(&format!("/api/v1/monitors/{id}"))
        .auth(&owner)
        .json(changed)
        .send()
        .await;
    updated.expect(StatusCode::OK, "");
    assert_eq!(updated.body["name"], "Renamed");
    assert_eq!(updated.body["check"]["url"], "https://example.org/");

    let paused = app
        .post(&format!("/api/v1/monitors/{id}/pause"))
        .auth(&owner)
        .send()
        .await;
    paused.expect(StatusCode::OK, "");
    assert_eq!(paused.body["paused"], true);
    // PUT keeps the paused flag unless it is given.
    let kept = app
        .put(&format!("/api/v1/monitors/{id}"))
        .auth(&owner)
        .json(http_monitor("Renamed", 120))
        .send()
        .await;
    assert_eq!(kept.body["paused"], true);
    let resumed = app
        .post(&format!("/api/v1/monitors/{id}/resume"))
        .auth(&owner)
        .send()
        .await;
    assert_eq!(resumed.body["paused"], false);

    let listed = app.get("/api/v1/monitors").auth(&owner).send().await;
    assert_eq!(listed.body["items"].as_array().unwrap().len(), 1);

    app.delete(&format!("/api/v1/monitors/{id}"))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::NO_CONTENT, "");
    app.get(&format!("/api/v1/monitors/{id}"))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::NOT_FOUND, "not_found");
    let id = MonitorId(id);
    assert_eq!(
        app.events.take(),
        [
            Recorded::Changed(id),
            Recorded::Changed(id),
            Recorded::Changed(id),
            Recorded::Changed(id),
            Recorded::Removed(id)
        ]
    );
}

#[tokio::test]
async fn validation_uses_core_rules() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let mut bad = http_monitor("Site", 60);
    bad["check"]["url"] = json!("ftp://example.com/");
    let response = app
        .post("/api/v1/monitors")
        .auth(&owner)
        .json(bad)
        .send()
        .await;
    response.expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid");
    assert_eq!(
        response.body["error"]["message"],
        "only http and https URLs can be checked"
    );

    let mut slow = http_monitor("Site", 20);
    slow["timeout"] = json!(30_000);
    app.post("/api/v1/monitors")
        .auth(&owner)
        .json(slow)
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid");

    // Out-of-range interval fails while reading the body.
    app.post("/api/v1/monitors")
        .auth(&owner)
        .json(http_monitor("Site", 5))
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid_body");
    let mut unknown = http_monitor("Site", 60);
    unknown["colour"] = json!("red");
    app.post("/api/v1/monitors")
        .auth(&owner)
        .json(unknown)
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid_body");
}

#[tokio::test]
async fn limits_are_enforced() {
    let app = app_with(|config| {
        config.limits = Limits {
            max_monitors: Some(1),
            min_interval: Interval::from_secs(120).unwrap(),
            monthly_alert_emails: Some(0),
            max_agents: None,
            max_subscribers: None,
        };
    })
    .await;
    let owner = app.setup_owner().await;
    let response = app
        .post("/api/v1/monitors")
        .auth(&owner)
        .json(http_monitor("Fast", 60))
        .send()
        .await;
    response.expect(StatusCode::UNPROCESSABLE_ENTITY, "limit_reached");
    assert_eq!(
        response.body["error"]["message"],
        "the interval must be at least 120s"
    );

    let created = app
        .post("/api/v1/monitors")
        .auth(&owner)
        .json(http_monitor("Ok", 120))
        .send()
        .await;
    created.expect(StatusCode::CREATED, "");
    let id = created.body["id"].as_u64().unwrap();
    app.post("/api/v1/monitors")
        .auth(&owner)
        .json(http_monitor("Second", 300))
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "limit_reached");
    app.put(&format!("/api/v1/monitors/{id}"))
        .auth(&owner)
        .json(http_monitor("Ok", 60))
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "limit_reached");
    assert_eq!(
        app.store
            .monitors(uptimefish_storage::AccountId(1))
            .await
            .unwrap()
            .len(),
        1
    );
}

fn result(monitor: u64, at: i64, up: bool, elapsed_ms: u64) -> CheckResult {
    CheckResult {
        monitor: MonitorId(monitor),
        location: LocationId(1),
        started_at: Timestamp::from_unix_millis(at),
        elapsed: Duration::from_millis(elapsed_ms),
        outcome: if up {
            Outcome::Up { status: Some(200) }
        } else {
            Outcome::Down {
                failure: Failure::Timeout,
            }
        },
        tls_days_remaining: None,
    }
}

#[tokio::test]
async fn results_series_and_uptime() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let id = app.monitor(&owner, "Site").await;
    let minute = 60_000;
    // Ten results in the last ten minutes, one down; one from 3 days ago.
    let mut results: Vec<_> = (0..10)
        .map(|i| result(id, START - (10 - i) * minute, i != 4, 100 + i as u64))
        .collect();
    results.push(result(id, START - 3 * 86_400_000, true, 50));
    app.store.append_results(&results).await.unwrap();

    let recent = app
        .get(&format!("/api/v1/monitors/{id}/results?limit=3"))
        .auth(&owner)
        .send()
        .await;
    recent.expect(StatusCode::OK, "");
    let items = recent.body["items"].as_array().unwrap();
    assert_eq!(items.len(), 3);
    assert_eq!(items[0]["started_at"], START - minute, "newest first");
    assert_eq!(recent.body["limit"], 3);
    let page2 = app
        .get(&format!("/api/v1/monitors/{id}/results?limit=3&offset=3"))
        .auth(&owner)
        .send()
        .await;
    assert_eq!(page2.body["items"][0]["started_at"], START - 4 * minute);
    app.get(&format!("/api/v1/monitors/{id}/results?limit=0"))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid");

    let uptime = app
        .get(&format!("/api/v1/monitors/{id}/uptime"))
        .auth(&owner)
        .send()
        .await;
    uptime.expect(StatusCode::OK, "");
    assert_eq!(uptime.body["24h"]["checks"], 10);
    assert_eq!(uptime.body["24h"]["up"], 9);
    assert_eq!(uptime.body["24h"]["ratio"], 0.9);
    assert_eq!(uptime.body["7d"]["checks"], 11);
    assert_eq!(uptime.body["90d"]["up"], 10);

    let series = app
        .get(&format!(
            "/api/v1/monitors/{id}/series?from={}&to={}&width=300",
            START - 10 * minute,
            START
        ))
        .auth(&owner)
        .send()
        .await;
    series.expect(StatusCode::OK, "");
    assert_eq!(series.body["width"], 300);
    let buckets = series.body["buckets"].as_array().unwrap();
    let total: u64 = buckets
        .iter()
        .map(|b| b["uptime"]["checks"].as_u64().unwrap())
        .sum();
    assert_eq!(total, 10);
    app.get(&format!("/api/v1/monitors/{id}/series?width=1"))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid");
    let default = app
        .get(&format!("/api/v1/monitors/{id}/series"))
        .auth(&owner)
        .send()
        .await;
    default.expect(StatusCode::OK, "");
    assert_eq!(
        default.body["width"], 480,
        "24h in about 200 whole-minute buckets"
    );

    let daily = app
        .get(&format!("/api/v1/monitors/{id}/daily?days=7"))
        .auth(&owner)
        .send()
        .await;
    daily.expect(StatusCode::OK, "");
    assert_eq!(daily.body["items"].as_array().unwrap().len(), 7);
}

#[tokio::test]
async fn incidents_and_notes() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let id = app.monitor(&owner, "Site").await;
    let started = Timestamp::from_unix_millis(START - 60_000);
    let (record, _) = app
        .store
        .open_incident(
            &Incident {
                monitor: MonitorId(id),
                started_at: started,
                resolved_at: None,
                cause: Failure::Status { code: 503 },
            },
            &MonitorState {
                status: Status::Down,
                consecutive_failures: 2,
                since: Some(started),
                outage_since: Some(started),
                last_failure_at: Some(started),
            },
            None,
        )
        .await
        .unwrap();

    let list = app.get("/api/v1/incidents").auth(&owner).send().await;
    list.expect(StatusCode::OK, "");
    let first = &list.body["items"][0];
    assert_eq!(first["id"], record.id.get());
    assert_eq!(first["open"], true);
    assert_eq!(first["duration"], 60_000);
    assert_eq!(first["cause"], json!({"kind": "status", "code": 503}));
    let by_monitor = app
        .get(&format!("/api/v1/monitors/{id}/incidents"))
        .auth(&owner)
        .send()
        .await;
    assert_eq!(by_monitor.body["items"].as_array().unwrap().len(), 1);

    let path = format!("/api/v1/incidents/{}/notes", record.id);
    app.post(&path)
        .auth(&owner)
        .json(json!({ "body": "Investigating" }))
        .send()
        .await
        .expect(StatusCode::CREATED, "");
    app.post(&path)
        .auth(&owner)
        .json(json!({ "body": "  " }))
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid");
    let notes = app.get(&path).auth(&owner).send().await;
    assert_eq!(notes.body["items"][0]["body"], "Investigating");
    let single = app
        .get(&format!("/api/v1/incidents/{}", record.id))
        .auth(&owner)
        .send()
        .await;
    assert_eq!(single.body["monitor"], id);
    let monitor = app
        .get(&format!("/api/v1/monitors/{id}"))
        .auth(&owner)
        .send()
        .await;
    assert_eq!(monitor.body["state"]["status"], "down");
}

/// Regression for #87: a monitor that fails an HTTP check at 3,599 s and
/// becomes a one-hour heartbeat monitor before an engine starts. The saved
/// state starts over, so the engine does not take the HTTP failure for a
/// counted heartbeat miss and postpone the deadline due at 3,600 s.
#[tokio::test]
async fn changing_to_or_from_a_heartbeat_starts_the_state_over() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let created = app
        .post("/api/v1/monitors")
        .auth(&owner)
        .json(http_monitor("Backup", 3600))
        .send()
        .await;
    created.expect(StatusCode::CREATED, "");
    let id = created.body["id"].as_u64().unwrap();
    let at = |secs: i64| Timestamp::from_unix_millis(START + secs * 1000);
    let threshold = std::num::NonZeroU32::new(2).unwrap();
    let mut state = MonitorState::new();
    state.observe(&Outcome::Up { status: Some(200) }, at(1), threshold);
    state.observe(
        &Outcome::Down {
            failure: Failure::Timeout,
        },
        at(3599),
        threshold,
    );
    app.store.save_state(MonitorId(id), &state).await.unwrap();
    app.advance(Duration::from_millis(3_600_500));

    let path = format!("/api/v1/monitors/{id}");
    let mut heartbeat = heartbeat_monitor("Backup");
    heartbeat["interval"] = json!(3600);
    let switched = app.put(&path).auth(&owner).json(heartbeat).send().await;
    switched.expect(StatusCode::OK, "");
    let now = app.clock_now().as_unix_millis();
    assert_eq!(
        switched.body["state"],
        json!({
            "status": "pending",
            "consecutive_failures": 0,
            "since": now,
            "outage_since": null,
            "last_failure_at": null,
        })
    );
    assert_eq!(
        app.events.take().last(),
        Some(&Recorded::Changed(MonitorId(id)))
    );

    // An edit that keeps it a heartbeat keeps its counted miss.
    let mut missed = MonitorState::new();
    missed.observe(
        &Outcome::Down {
            failure: Failure::HeartbeatOverdue,
        },
        at(7200),
        threshold,
    );
    app.store.save_state(MonitorId(id), &missed).await.unwrap();
    let renamed = app
        .put(&path)
        .auth(&owner)
        .json(heartbeat_monitor("Backup job"))
        .send()
        .await;
    renamed.expect(StatusCode::OK, "");
    assert_eq!(renamed.body["state"]["consecutive_failures"], 1);
    assert_eq!(
        renamed.body["state"]["last_failure_at"],
        at(7200).as_unix_millis()
    );

    // Back to HTTP with an incident open: the misses no longer count, and
    // the outage stays open for the new check's first pass to close.
    let down = at(7260);
    app.store
        .open_incident(
            &Incident {
                monitor: MonitorId(id),
                started_at: down,
                resolved_at: None,
                cause: Failure::HeartbeatOverdue,
            },
            &MonitorState {
                status: Status::Down,
                consecutive_failures: 2,
                since: Some(down),
                outage_since: Some(down),
                last_failure_at: Some(down),
            },
            None,
        )
        .await
        .unwrap();
    let back = app
        .put(&path)
        .auth(&owner)
        .json(http_monitor("Backup", 3600))
        .send()
        .await;
    back.expect(StatusCode::OK, "");
    assert_eq!(back.body["state"]["status"], "pending");
    assert_eq!(back.body["state"]["consecutive_failures"], 0);
    assert_eq!(back.body["state"]["last_failure_at"], json!(null));
    assert_eq!(back.body["state"]["outage_since"], down.as_unix_millis());
    let incidents = app
        .get(&format!("/api/v1/monitors/{id}/incidents"))
        .auth(&owner)
        .send()
        .await;
    assert_eq!(incidents.body["items"][0]["open"], true);

    // Regression for #87's review: becoming a heartbeat monitor and paused
    // in one request saves the state paused, not pending, and the change
    // forgets the last ping, which was the old heartbeat's.
    app.store
        .record_ping(MonitorId(id), at(7300))
        .await
        .unwrap();
    let mut paused = heartbeat_monitor("Backup");
    paused["paused"] = json!(true);
    let paused = app.put(&path).auth(&owner).json(paused).send().await;
    paused.expect(StatusCode::OK, "");
    assert_eq!(paused.body["paused"], true);
    assert_eq!(paused.body["state"]["status"], "paused");
    assert_eq!(paused.body["state"]["outage_since"], down.as_unix_millis());
    assert_eq!(paused.body["last_ping_at"], json!(null));
}

/// SQLite deletes a monitor's results step by step. A browser that leaves
/// meanwhile must not leave the monitor behind without its history.
#[tokio::test]
async fn a_delete_goes_on_without_its_request() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let id = app.monitor(&owner, "Site").await;
    let results: Vec<_> = (1..=10_001)
        .map(|n| result(id, START - n * 1_000, true, 50))
        .collect();
    app.store.append_results(&results).await.unwrap();
    app.events.take();

    let deleting = app
        .delete(&format!("/api/v1/monitors/{id}"))
        .auth(&owner)
        .send();
    let mut deleting = Box::pin(deleting);
    let oldest = format!("/api/v1/monitors/{id}/results?limit=1&offset=10000");
    loop {
        tokio::select! {
            biased;
            _ = &mut deleting => panic!("deleted before the request could be dropped"),
            page = app.get(&oldest).auth(&owner).send() => {
                if page.body["items"].as_array().unwrap().is_empty() {
                    break;
                }
            }
        }
    }
    drop(deleting);

    let gone = async {
        while app.events.take() != [Recorded::Removed(MonitorId(id))] {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(20), gone)
        .await
        .expect("the delete ends by itself");
    app.get(&format!("/api/v1/monitors/{id}"))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::NOT_FOUND, "not_found");
}
