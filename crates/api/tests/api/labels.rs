//! Groups, tags, monitor filters, bulk actions, the dashboard and search.

use axum::http::StatusCode;
use serde_json::{Value, json};
use uptimeworker_core::MonitorId;

use crate::harness::{App, Auth, Recorded, app, http_monitor};

async fn create(app: &App, by: &Auth, path: &str, name: &str) -> u64 {
    let response = app
        .post(path)
        .auth(by)
        .json(json!({ "name": name }))
        .send()
        .await;
    response.expect(StatusCode::CREATED, "");
    response.body["id"].as_u64().unwrap()
}

fn names(body: &Value) -> Vec<String> {
    body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["name"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn groups_and_tags_crud_and_roles() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;

    let prod = create(&app, &owner, "/api/v1/groups", "Production").await;
    let staging = create(&app, &owner, "/api/v1/groups", "Staging").await;
    app.post("/api/v1/groups")
        .auth(&owner)
        .json(json!({ "name": "production" }))
        .send()
        .await
        .expect(StatusCode::CONFLICT, "name_taken");
    app.post("/api/v1/groups")
        .auth(&viewer)
        .json(json!({ "name": "Mine" }))
        .send()
        .await
        .expect(StatusCode::FORBIDDEN, "forbidden");

    let reordered = app
        .put("/api/v1/groups/order")
        .auth(&owner)
        .json(json!({ "groups": [staging, prod] }))
        .send()
        .await;
    reordered.expect(StatusCode::OK, "");
    assert_eq!(names(&reordered.body), ["Staging", "Production"]);
    let renamed = app
        .patch(&format!("/api/v1/groups/{staging}"))
        .auth(&owner)
        .json(json!({ "name": "Pre-prod" }))
        .send()
        .await;
    renamed.expect(StatusCode::OK, "");
    assert_eq!(renamed.body["name"], "Pre-prod");
    let listed = app.get("/api/v1/groups").auth(&viewer).send().await;
    assert_eq!(names(&listed.body), ["Pre-prod", "Production"]);

    let eu = create(&app, &owner, "/api/v1/tags", "eu").await;
    let critical = create(&app, &owner, "/api/v1/tags", "critical").await;
    let tags = app.get("/api/v1/tags").auth(&viewer).send().await;
    assert_eq!(names(&tags.body), ["critical", "eu"]);
    app.patch(&format!("/api/v1/tags/{eu}"))
        .auth(&owner)
        .json(json!({ "name": "europe" }))
        .send()
        .await
        .expect(StatusCode::OK, "");

    // A monitor made with a group and tags shows them.
    let mut body = http_monitor("api", 60);
    body["group"] = json!(prod);
    body["tags"] = json!([eu, critical, eu]);
    let created = app
        .post("/api/v1/monitors")
        .auth(&owner)
        .json(body)
        .send()
        .await;
    created.expect(StatusCode::CREATED, "");
    let id = created.body["id"].as_u64().unwrap();
    assert_eq!(created.body["group"], prod);
    assert_eq!(created.body["tags"], json!([eu, critical]));

    let set = app
        .put(&format!("/api/v1/monitors/{id}/tags"))
        .auth(&owner)
        .json(json!({ "tags": [critical] }))
        .send()
        .await;
    set.expect(StatusCode::OK, "");
    assert_eq!(set.body, json!({ "tags": [critical] }));
    app.put(&format!("/api/v1/monitors/{id}/tags"))
        .auth(&viewer)
        .json(json!({ "tags": [] }))
        .send()
        .await
        .expect(StatusCode::FORBIDDEN, "forbidden");

    // An update without `group` keeps it; `null` clears it.
    let mut update = http_monitor("api v2", 60);
    let kept = app
        .put(&format!("/api/v1/monitors/{id}"))
        .auth(&owner)
        .json(update.clone())
        .send()
        .await;
    kept.expect(StatusCode::OK, "");
    assert_eq!(kept.body["group"], prod);
    assert_eq!(kept.body["tags"], json!([critical]));
    update["group"] = Value::Null;
    let cleared = app
        .put(&format!("/api/v1/monitors/{id}"))
        .auth(&owner)
        .json(update)
        .send()
        .await;
    assert_eq!(cleared.body["group"], Value::Null);

    // Deleting a group or tag leaves the monitor without it.
    app.put(&format!("/api/v1/monitors/{id}"))
        .auth(&owner)
        .json({
            let mut b = http_monitor("api v2", 60);
            b["group"] = json!(prod);
            b
        })
        .send()
        .await
        .expect(StatusCode::OK, "");
    app.delete(&format!("/api/v1/groups/{prod}"))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::NO_CONTENT, "");
    app.delete(&format!("/api/v1/tags/{critical}"))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::NO_CONTENT, "");
    let after = app
        .get(&format!("/api/v1/monitors/{id}"))
        .auth(&owner)
        .send()
        .await;
    assert_eq!(after.body["group"], Value::Null);
    assert_eq!(after.body["tags"], json!([]));
}

#[tokio::test]
async fn monitor_list_filters_and_sorts() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let group = create(&app, &owner, "/api/v1/groups", "Core").await;
    let tag = create(&app, &owner, "/api/v1/tags", "eu").await;
    let alpha = app.monitor(&owner, "Alpha").await;
    let beta = app.monitor(&owner, "beta API").await;
    let gamma = app.monitor(&owner, "Gamma").await;
    app.post("/api/v1/monitors/bulk")
        .auth(&owner)
        .json(json!({ "monitors": [alpha, beta], "action": "move_to_group", "group": group }))
        .send()
        .await
        .expect(StatusCode::OK, "");
    app.post("/api/v1/monitors/bulk")
        .auth(&owner)
        .json(json!({ "monitors": [beta, gamma], "action": "add_tag", "tag": tag }))
        .send()
        .await
        .expect(StatusCode::OK, "");
    app.post(&format!("/api/v1/monitors/{gamma}/pause"))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::OK, "");

    let ids = |body: &Value| -> Vec<u64> {
        body["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_u64().unwrap())
            .collect()
    };
    let get = |query: &str| {
        let path = format!("/api/v1/monitors{query}");
        let owner = owner.clone();
        let app = &app;
        async move { app.get(&path).auth(&owner).send().await }
    };
    assert_eq!(ids(&get("?sort=name").await.body), [alpha, beta, gamma]);
    assert_eq!(
        ids(&get("?sort=name&order=desc").await.body),
        [gamma, beta, alpha]
    );
    assert_eq!(
        ids(&get(&format!("?group={group}&sort=name")).await.body),
        [alpha, beta]
    );
    assert_eq!(ids(&get("?group=none").await.body), [gamma]);
    assert_eq!(
        ids(&get(&format!("?tag={tag}&sort=name")).await.body),
        [beta, gamma]
    );
    assert_eq!(ids(&get("?status=paused").await.body), [gamma]);
    assert_eq!(ids(&get("?q=API").await.body), [beta]);
    assert_eq!(
        ids(&get("?status=pending&sort=name").await.body),
        [alpha, beta]
    );
    // Status sort: pending before paused.
    assert_eq!(ids(&get("").await.body).last(), Some(&gamma));
    get("?group=core")
        .await
        .expect(StatusCode::BAD_REQUEST, "bad_request");
    get("?sort=colour")
        .await
        .expect(StatusCode::BAD_REQUEST, "invalid_query");
    get("?recent=5")
        .await
        .expect(StatusCode::BAD_REQUEST, "bad_request");
}

#[tokio::test]
async fn bulk_actions_tell_the_engine() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;
    let a = app.monitor(&owner, "a").await;
    let b = app.monitor(&owner, "b").await;
    app.events.take();

    let paused = app
        .post("/api/v1/monitors/bulk")
        .auth(&owner)
        .json(json!({ "monitors": [a, b, a], "action": "pause" }))
        .send()
        .await;
    paused.expect(StatusCode::OK, "");
    assert_eq!(paused.body, json!({ "monitors": 2, "changed": 2 }));
    let mut events = app.events.take();
    events.sort_by_key(|e| format!("{e:?}"));
    assert_eq!(
        events,
        vec![
            Recorded::Changed(MonitorId(a)),
            Recorded::Changed(MonitorId(b))
        ]
    );
    let again = app
        .post("/api/v1/monitors/bulk")
        .auth(&owner)
        .json(json!({ "monitors": [a], "action": "pause" }))
        .send()
        .await;
    assert_eq!(again.body["changed"], 0);
    assert!(app.events.take().is_empty());
    app.post("/api/v1/monitors/bulk")
        .auth(&owner)
        .json(json!({ "monitors": [a], "action": "resume" }))
        .send()
        .await
        .expect(StatusCode::OK, "");
    assert_eq!(app.events.take(), vec![Recorded::Changed(MonitorId(a))]);

    app.post("/api/v1/monitors/bulk")
        .auth(&viewer)
        .json(json!({ "monitors": [a], "action": "delete" }))
        .send()
        .await
        .expect(StatusCode::FORBIDDEN, "forbidden");
    app.post("/api/v1/monitors/bulk")
        .auth(&owner)
        .json(json!({ "monitors": [a], "action": "explode" }))
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid_body");
    let deleted = app
        .post("/api/v1/monitors/bulk")
        .auth(&owner)
        .json(json!({ "monitors": [a, b], "action": "delete" }))
        .send()
        .await;
    deleted.expect(StatusCode::OK, "");
    assert_eq!(app.events.take().len(), 2);
    let left = app.get("/api/v1/monitors").auth(&owner).send().await;
    assert_eq!(left.body["items"], json!([]));
}

#[tokio::test]
async fn dashboard_batches_every_monitor() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let group = create(&app, &owner, "/api/v1/groups", "Core").await;
    let a = app.monitor(&owner, "a").await;
    let b = app.monitor(&owner, "b").await;
    app.post(&format!("/api/v1/monitors/{b}/pause"))
        .auth(&owner)
        .send()
        .await;
    app.post("/api/v1/maintenance")
        .auth(&owner)
        .json(json!({
            "title": "Upgrade",
            "starts_at": crate::harness::START,
            "ends_at": crate::harness::START + 3_600_000,
            "monitors": [a]
        }))
        .send()
        .await
        .expect(StatusCode::CREATED, "");

    let view = app.get("/api/v1/dashboard").auth(&owner).send().await;
    view.expect(StatusCode::OK, "");
    assert_eq!(
        view.body["counts"],
        json!({ "all": 2, "up": 0, "down": 0, "pending": 1, "paused": 1, "maintenance": 1 })
    );
    assert_eq!(view.body["groups"][0]["id"], group);
    let first = &view.body["monitors"][0];
    assert_eq!(first["id"], a);
    assert_eq!(first["kind"], "http");
    assert_eq!(first["status"], "pending");
    assert_eq!(first["in_maintenance"], true);
    assert_eq!(first["alerts_enabled"], false);
    assert_eq!(
        first["uptime_24h"],
        json!({ "checks": 0, "up": 0, "ratio": null })
    );
    assert_eq!(first["recent"], json!([]));
    let maintenance = app
        .get("/api/v1/dashboard?status=maintenance")
        .auth(&owner)
        .send()
        .await;
    assert_eq!(maintenance.body["monitors"].as_array().unwrap().len(), 1);
    app.get("/api/v1/dashboard?recent=201")
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid");
}

#[tokio::test]
async fn search_finds_named_things_in_the_account() {
    let app = app().await;
    let owner = app.setup_owner().await;
    app.other_account("other@example.com").await;
    let theirs = app.session("other@example.com").await;
    app.monitor(&theirs, "Their API").await;
    let api = app.monitor(&owner, "Billing API").await;
    create(&app, &owner, "/api/v1/groups", "API servers").await;
    let hits = app.get("/api/v1/search?q=api").auth(&owner).send().await;
    hits.expect(StatusCode::OK, "");
    let found: Vec<(String, String)> = hits.body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| {
            (
                h["kind"].as_str().unwrap().to_owned(),
                h["title"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        found,
        vec![
            ("monitor".to_owned(), "Billing API".to_owned()),
            ("group".to_owned(), "API servers".to_owned())
        ]
    );
    assert_eq!(hits.body["items"][0]["id"], api);
    app.get("/api/v1/search?q=a&limit=0")
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid");
}

#[tokio::test]
async fn labels_and_bulk_stay_in_the_account() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let (other, _) = app.other_account("other@example.com").await;
    let now = app.clock_now();
    let their_group = app
        .store
        .create_group(other.id, "Theirs", now)
        .await
        .unwrap();
    let their_tag = app.store.create_tag(other.id, "theirs", now).await.unwrap();
    let ours = app.monitor(&owner, "ours").await;

    app.patch(&format!("/api/v1/groups/{}", their_group.id))
        .auth(&owner)
        .json(json!({ "name": "Mine" }))
        .send()
        .await
        .expect(StatusCode::NOT_FOUND, "not_found");
    app.delete(&format!("/api/v1/tags/{}", their_tag.id))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::NOT_FOUND, "not_found");
    let mut body = http_monitor("sneaky", 60);
    body["group"] = json!(their_group.id);
    app.post("/api/v1/monitors")
        .auth(&owner)
        .json(body)
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid");
    let mut body = http_monitor("sneaky", 60);
    body["tags"] = json!([their_tag.id]);
    app.post("/api/v1/monitors")
        .auth(&owner)
        .json(body)
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid");
    app.put(&format!("/api/v1/monitors/{ours}/tags"))
        .auth(&owner)
        .json(json!({ "tags": [their_tag.id] }))
        .send()
        .await
        .expect(StatusCode::NOT_FOUND, "not_found");
    app.post("/api/v1/monitors/bulk")
        .auth(&owner)
        .json(json!({ "monitors": [ours], "action": "move_to_group", "group": their_group.id }))
        .send()
        .await
        .expect(StatusCode::NOT_FOUND, "not_found");
    let theirs = app.session("other@example.com").await;
    let their_monitor = app.monitor(&theirs, "theirs").await;
    for action in [json!({"action": "pause"}), json!({"action": "delete"})] {
        let mut body = action;
        body["monitors"] = json!([ours, their_monitor]);
        app.post("/api/v1/monitors/bulk")
            .auth(&owner)
            .json(body)
            .send()
            .await
            .expect(StatusCode::NOT_FOUND, "not_found");
    }
    let still = app
        .get(&format!("/api/v1/monitors/{their_monitor}"))
        .auth(&theirs)
        .send()
        .await;
    assert_eq!(still.body["paused"], false);
    let hits = app.get("/api/v1/search?q=theirs").auth(&owner).send().await;
    assert_eq!(hits.body["items"], json!([]));
    let groups = app.get("/api/v1/groups").auth(&owner).send().await;
    assert_eq!(groups.body["items"], json!([]));
    let tags = app.get("/api/v1/tags").auth(&owner).send().await;
    assert_eq!(tags.body["items"], json!([]));
}
