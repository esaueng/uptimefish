//! Export and import endpoints: native Uptime Fish round-trip, legacy
//! Uptime Worker and Uptime Kuma migration, dry-run preview, skip/overwrite
//! modes, role restrictions, and large payloads.

use axum::http::StatusCode;
use serde_json::json;

use crate::harness::app;

#[tokio::test]
async fn native_export_and_import_round_trip_across_accounts() {
    let app = app().await;
    let owner = app.setup_owner().await;

    // Seed groups, tags, channel, monitors (http + heartbeat), status page and maintenance.
    let res = app
        .post("/api/v1/groups")
        .auth(&owner)
        .json(json!({"name": "Core Services"}))
        .send()
        .await;
    res.expect(StatusCode::CREATED, "");
    let group_id = res.body["id"].as_u64().unwrap();

    let res = app
        .post("/api/v1/tags")
        .auth(&owner)
        .json(json!({"name": "prod"}))
        .send()
        .await;
    res.expect(StatusCode::CREATED, "");
    let tag_id = res.body["id"].as_u64().unwrap();

    let res = app
        .post("/api/v1/channels")
        .auth(&owner)
        .json(json!({
            "name": "Ops Slack",
            "enabled": true,
            "config": {"kind": "slack", "url": "https://hooks.slack.com/services/T00/B00/SECRET"}
        }))
        .send()
        .await;
    res.expect(StatusCode::CREATED, "");
    let channel_id = res.body["id"].as_u64().unwrap();

    let res = app
        .post("/api/v1/monitors")
        .auth(&owner)
        .json(json!({
            "name": "Main Site",
            "check": {
                "type": "http",
                "url": "https://example.com/health",
                "method": "GET",
                "headers": [["X-Probe", "fish"]],
                "accepted_status": [{"min": 200, "max": 299}],
                "follow_redirects": true
            },
            "interval": 60,
            "timeout": 10000,
            "failure_threshold": 2,
            "paused": false,
            "group": group_id,
            "tags": [tag_id]
        }))
        .send()
        .await;
    res.expect(StatusCode::CREATED, "");
    let web_id = res.body["id"].as_u64().unwrap();

    app.put(&format!("/api/v1/monitors/{web_id}/channels/{channel_id}"))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::OK, "");

    app.post("/api/v1/monitors")
        .auth(&owner)
        .json(json!({
            "name": "Nightly Backup",
            "check": {"type": "heartbeat", "grace": 300000},
            "interval": 3600,
            "timeout": 10000,
            "failure_threshold": 1,
            "paused": false
        }))
        .send()
        .await
        .expect(StatusCode::CREATED, "");

    app.post("/api/v1/status-pages")
        .auth(&owner)
        .json(json!({
            "slug": "acme-status",
            "title": "Acme Status",
            "description": "Public status",
            "published": true,
            "sections": [{
                "name": "Web",
                "monitors": [{"monitor": web_id, "display_name": "Public Website"}]
            }]
        }))
        .send()
        .await
        .expect(StatusCode::CREATED, "");

    let start = app.clock_now().as_unix_millis() + 60_000;
    let end = start + 3_600_000;
    app.post("/api/v1/maintenance")
        .auth(&owner)
        .json(json!({
            "title": "Planned upgrade",
            "description": "Rolling deploy",
            "starts_at": start,
            "ends_at": end,
            "monitors": [web_id]
        }))
        .send()
        .await
        .expect(StatusCode::CREATED, "");

    // Redacted export omits channel secrets.
    let redacted = app.get("/api/v1/export").auth(&owner).send().await;
    redacted.expect(StatusCode::OK, "");
    assert_eq!(redacted.body["format"], "uptimefish");
    assert_eq!(redacted.body["version"], 1);
    assert_eq!(redacted.body["include_secrets"], false);
    assert!(redacted.body["channels"][0].get("config").is_none());
    assert_eq!(redacted.body["channels"][0]["redacted"]["kind"], "slack");
    assert!(!redacted.body.to_string().contains("SECRET"));
    assert_eq!(redacted.body["status_pages"][0].get("look"), None);

    // Secrets are never served over HTTP, even to the owner.
    app.get("/api/v1/export?include_secrets=true")
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::BAD_REQUEST, "");

    // Import into a second account (using a unique slug so it does not collide
    // globally), with the channel's secret filled in as an operator's
    // `uptimefish export --include-secrets` would carry it.
    let _ = app.other_account("other@example.com").await;
    let other = app.session("other@example.com").await;
    let mut bundle = redacted.body.clone();
    bundle["include_secrets"] = json!(true);
    bundle["channels"][0] = json!({
        "name": "Ops Slack",
        "kind": "slack",
        "enabled": true,
        "config": {"kind": "slack", "url": "https://hooks.slack.com/services/T00/B00/SECRET"}
    });
    bundle["status_pages"][0]["slug"] = json!("other-status");
    // Exports made while pages had a choice of looks still import.
    bundle["status_pages"][0]["look"] = json!("plain");

    // Dry-run first writes nothing.
    let preview = app
        .post("/api/v1/import?dry_run=true")
        .auth(&other)
        .json(bundle.clone())
        .send()
        .await;
    preview.expect(StatusCode::OK, "");
    assert_eq!(preview.body["dry_run"], true);
    assert_eq!(preview.body["counts"]["monitors_created"], 2);
    assert_eq!(preview.body["counts"]["channels_created"], 1);
    assert_eq!(preview.body["counts"]["status_pages_created"], 1);
    assert_eq!(preview.body["counts"]["maintenance_created"], 1);

    let empty = app.get("/api/v1/monitors").auth(&other).send().await;
    empty.expect(StatusCode::OK, "");
    assert_eq!(empty.body["items"].as_array().unwrap().len(), 0);

    // Live import creates everything and issues a fresh ping URL for the heartbeat monitor.
    let imported = app
        .post("/api/v1/import")
        .auth(&other)
        .json(bundle.clone())
        .send()
        .await;
    imported.expect(StatusCode::OK, "");
    assert_eq!(imported.body["dry_run"], false);
    assert_eq!(imported.body["source_format"], "uptimefish");
    assert_eq!(imported.body["counts"]["groups_created"], 1);
    assert_eq!(imported.body["counts"]["tags_created"], 1);
    assert_eq!(imported.body["counts"]["channels_created"], 1);
    assert_eq!(imported.body["counts"]["monitors_created"], 2);
    assert_eq!(imported.body["counts"]["status_pages_created"], 1);
    assert_eq!(imported.body["counts"]["maintenance_created"], 1);

    let items = imported.body["items"].as_array().unwrap();
    let hb = items
        .iter()
        .find(|i| i["name"] == "Nightly Backup")
        .unwrap();
    assert!(
        hb["ping_url"]
            .as_str()
            .unwrap()
            .starts_with("https://uptime.example/ping/")
    );

    // Re-importing with default skip mode skips duplicates cleanly.
    let skipped = app
        .post("/api/v1/import")
        .auth(&other)
        .json(bundle.clone())
        .send()
        .await;
    skipped.expect(StatusCode::OK, "");
    assert_eq!(skipped.body["counts"]["monitors_skipped"], 2);
    assert_eq!(skipped.body["counts"]["channels_skipped"], 1);
    assert_eq!(skipped.body["counts"]["status_pages_skipped"], 1);
    assert_eq!(skipped.body["counts"]["maintenance_skipped"], 1);

    // Re-importing with overwrite updates existing monitors/channels/pages.
    let overwritten = app
        .post("/api/v1/import?mode=overwrite")
        .auth(&other)
        .json(bundle)
        .send()
        .await;
    overwritten.expect(StatusCode::OK, "");
    assert_eq!(overwritten.body["counts"]["monitors_updated"], 2);
    assert_eq!(overwritten.body["counts"]["channels_updated"], 1);
    assert_eq!(overwritten.body["counts"]["status_pages_updated"], 1);
}

#[tokio::test]
async fn imports_legacy_uptimeworker_and_uptime_kuma_payloads() {
    let app = app().await;
    let owner = app.setup_owner().await;

    let uptimeworker_payload = json!({
        "monitors": [
            {"id": 1, "name": "INTERNAL SERVICES", "type": "group", "active": true, "parent": null},
            {"id": 2, "name": "Core Apps", "type": "group", "active": true, "parent": 1},
            {
                "id": 10,
                "name": "Odyssey MCP",
                "type": "http",
                "url": "https://odyssey.example.com/health",
                "method": "GET",
                "headers": "{\"Accept\":\"application/json\"}",
                "accepted_statuscodes": ["200-299"],
                "interval": 60,
                "timeout": 20,
                "maxretries": 2,
                "active": true,
                "parent": 2,
                "tags": [{"id": 1, "name": "team", "value": "platform"}],
                "notificationIDList": {"5": true}
            },
            {
                "id": 11,
                "name": "Auth Health",
                "type": "json-query",
                "url": "https://auth.example.com/status",
                "jsonPath": "$.checks[0].ok",
                "expectedValue": "true",
                "interval": 60,
                "timeout": 15,
                "active": true,
                "parent": 1
            },
            {
                "id": 12,
                "name": "Legacy DB",
                "type": "port",
                "hostname": "db.example.com",
                "port": 5432,
                "interval": 60,
                "timeout": 10,
                "active": false,
                "parent": 1
            },
            {
                "id": 13,
                "name": "Conference Computer",
                "type": "ping",
                "hostname": "10.1.2.3",
                "active": true,
                "parent": 1,
                "twingatePingFallbackPorts": [443]
            }
        ],
        "notifications": [
            {
                "id": 5,
                "name": "WGS Teams",
                "active": true,
                "config": "{\"type\":\"teams\",\"webhookUrl\":\"__UPTIME_WORKER_NOTIFICATION_SECRET_STORED__\",\"__secretFields\":[\"webhookUrl\"]}"
            }
        ],
        "statusPageDetails": [
            {
                "config": {
                    "slug": "wgs-status",
                    "title": "WGS Global Status",
                    "description": "Service status",
                    "published": true,
                    "subscriptionEnabled": true
                },
                "publicGroupList": [
                    {
                        "name": "Core",
                        "monitorList": [
                            {"id": 10, "name": "Odyssey"},
                            {"id": 13, "name": "Conference Computer"}
                        ]
                    }
                ]
            }
        ],
        "maintenances": [
            {
                "id": 1,
                "title": "Weekly Cron",
                "strategy": "cron",
                "active": true
            }
        ]
    });

    let res = app
        .post("/api/v1/import")
        .auth(&owner)
        .json(uptimeworker_payload)
        .send()
        .await;
    res.expect(StatusCode::OK, "");

    assert_eq!(res.body["source_format"], "uptimeworker");
    assert_eq!(res.body["counts"]["groups_created"], 2);
    assert_eq!(res.body["counts"]["tags_created"], 1);
    assert_eq!(res.body["counts"]["channels_skipped"], 1);
    assert_eq!(res.body["counts"]["monitors_created"], 3);
    assert_eq!(res.body["counts"]["monitors_unsupported"], 1);
    assert_eq!(res.body["counts"]["status_pages_created"], 1);
    assert_eq!(res.body["counts"]["maintenance_unsupported"], 1);

    // Verify nested group naming, paused flag, JSON pointer conversion, and status page.
    let groups = app.get("/api/v1/groups").auth(&owner).send().await;
    groups.expect(StatusCode::OK, "");
    let group_names: Vec<&str> = groups.body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["name"].as_str().unwrap())
        .collect();
    assert!(group_names.contains(&"INTERNAL SERVICES"));
    assert!(group_names.contains(&"INTERNAL SERVICES / Core Apps"));

    let monitors = app.get("/api/v1/monitors").auth(&owner).send().await;
    monitors.expect(StatusCode::OK, "");
    let list = monitors.body["items"].as_array().unwrap();
    assert_eq!(list.len(), 3);
    let auth = list.iter().find(|m| m["name"] == "Auth Health").unwrap();
    assert_eq!(auth["check"]["type"], "json");
    assert_eq!(auth["check"]["json"]["pointer"], "/checks/0/ok");
    assert_eq!(auth["check"]["json"]["expect"]["kind"], "equals");
    assert_eq!(auth["check"]["json"]["expect"]["value"], true);

    let db = list.iter().find(|m| m["name"] == "Legacy DB").unwrap();
    assert_eq!(db["check"]["type"], "tcp");
    assert_eq!(db["paused"], true);

    // Uptime Kuma backup format with unredacted notification channel links monitors automatically.
    let kuma_backup = json!({
        "version": "1.23.15",
        "notificationList": [
            {
                "id": 9,
                "name": "Kuma Teams",
                "active": true,
                "config": "{\"type\":\"teams\",\"webhookUrl\":\"https://outlook.office.com/webhook/abc\"}"
            }
        ],
        "monitorList": [
            {
                "id": 20,
                "name": "Kuma Keyword",
                "type": "keyword",
                "url": "https://kuma.example.com/",
                "keyword": "OK",
                "invertKeyword": false,
                "interval": 60,
                "timeout": 10,
                "active": 1,
                "notificationIDList": {"9": true}
            }
        ]
    });

    let kuma_res = app
        .post("/api/v1/import")
        .auth(&owner)
        .json(kuma_backup)
        .send()
        .await;
    kuma_res.expect(StatusCode::OK, "");
    assert_eq!(kuma_res.body["source_format"], "uptime_kuma");
    assert_eq!(kuma_res.body["counts"]["channels_created"], 1);
    assert_eq!(kuma_res.body["counts"]["monitors_created"], 1);

    let kuma_id = kuma_res.body["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["name"] == "Kuma Keyword")
        .unwrap()["id"]
        .as_u64()
        .unwrap();
    let linked = app
        .get(&format!("/api/v1/monitors/{kuma_id}/channels"))
        .auth(&owner)
        .send()
        .await;
    linked.expect(StatusCode::OK, "");
    assert_eq!(linked.body["items"].as_array().unwrap().len(), 1);
    assert_eq!(linked.body["items"][0]["name"], "Kuma Teams");
}

#[tokio::test]
async fn transfer_enforces_roles_and_accepts_large_payloads() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;

    // Viewer can read the redacted export, but cannot import.
    app.get("/api/v1/export")
        .auth(&viewer)
        .send()
        .await
        .expect(StatusCode::OK, "");
    app.post("/api/v1/import")
        .auth(&viewer)
        .json(json!({"monitors": []}))
        .send()
        .await
        .expect(StatusCode::FORBIDDEN, "forbidden");

    // Payload larger than the default 64 KiB API limit succeeds on /import.
    let monitors: Vec<_> = (0..180)
        .map(|i| {
            json!({
                "id": i + 1,
                "name": format!("Service-{i:03}"),
                "type": "http",
                "url": format!("https://svc-{i}.example.com/health?padding={}", "x".repeat(320)),
                "interval": 60,
                "timeout": 10,
                "active": true
            })
        })
        .collect();
    let payload = json!({"monitors": monitors});
    assert!(
        serde_json::to_vec(&payload).unwrap().len() > 64 * 1024,
        "test payload should exceed default 64 KiB API limit"
    );

    let big = app
        .post("/api/v1/import?dry_run=true")
        .auth(&owner)
        .json(payload)
        .send()
        .await;
    big.expect(StatusCode::OK, "");
    assert_eq!(big.body["counts"]["monitors_created"], 180);
}

#[tokio::test]
async fn monitors_sharing_a_name_keep_their_own_references() {
    let app = app().await;
    let owner = app.setup_owner().await;

    let mut ids = Vec::new();
    for url in ["https://a.example/", "https://b.example/"] {
        let res = app
            .post("/api/v1/monitors")
            .auth(&owner)
            .json(json!({
                "name": "API",
                "check": {"type": "http", "url": url, "method": "GET", "headers": [], "accepted_status": [{"min": 200, "max": 299}], "follow_redirects": true},
                "interval": 60,
                "timeout": 10000,
                "failure_threshold": 1
            }))
            .send()
            .await;
        res.expect(StatusCode::CREATED, "");
        ids.push(res.body["id"].as_u64().unwrap());
    }
    app.post("/api/v1/status-pages")
        .auth(&owner)
        .json(json!({
            "slug": "dup-status",
            "title": "Dup",
            "sections": [{"name": "B only", "monitors": [{"monitor": ids[1]}]}]
        }))
        .send()
        .await
        .expect(StatusCode::CREATED, "");

    let export = app.get("/api/v1/export").auth(&owner).send().await;
    export.expect(StatusCode::OK, "");
    let names: Vec<&str> = export.body["monitors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["API", "API (2)"]);
    let section_ref = &export.body["status_pages"][0]["sections"][0]["monitors"][0]["monitor"];
    assert_eq!(section_ref, "API (2)");

    let _ = app.other_account("other@example.com").await;
    let other = app.session("other@example.com").await;
    let mut bundle = export.body.clone();
    bundle["status_pages"][0]["slug"] = json!("dup-status-copy");
    let imported = app
        .post("/api/v1/import")
        .auth(&other)
        .json(bundle)
        .send()
        .await;
    imported.expect(StatusCode::OK, "");
    assert_eq!(imported.body["counts"]["monitors_created"], 2);

    let monitors = app.get("/api/v1/monitors").auth(&other).send().await;
    let items = monitors.body["items"].as_array().unwrap();
    let b = items.iter().find(|m| m["name"] == "API (2)").unwrap();
    assert_eq!(b["check"]["url"], "https://b.example/");
}

#[tokio::test]
async fn legacy_monitors_sharing_a_name_are_both_imported() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let res = app
        .post("/api/v1/import")
        .auth(&owner)
        .json(json!({"monitors": [
            {"id": 1, "name": "Web", "type": "http", "url": "https://a.example/", "interval": 60, "active": true},
            {"id": 2, "name": "Web", "type": "http", "url": "https://b.example/", "interval": 60, "active": true}
        ]}))
        .send()
        .await;
    res.expect(StatusCode::OK, "");
    assert_eq!(res.body["counts"]["monitors_created"], 2);
    assert_eq!(res.body["counts"]["monitors_skipped"], 0);
}

#[tokio::test]
async fn overwrite_replaces_a_monitors_notification_channels() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let channel = app
        .post("/api/v1/channels")
        .auth(&owner)
        .json(json!({
            "name": "Old Hook",
            "config": {"kind": "webhook", "url": "https://hooks.example/old"}
        }))
        .send()
        .await;
    channel.expect(StatusCode::CREATED, "");
    let channel_id = channel.body["id"].as_u64().unwrap();
    let monitor = app
        .post("/api/v1/monitors")
        .auth(&owner)
        .json(json!({
            "name": "Checkout",
            "check": {"type": "http", "url": "https://shop.example/", "method": "GET", "headers": [], "accepted_status": [{"min": 200, "max": 299}], "follow_redirects": true},
            "interval": 60,
            "timeout": 10000,
            "failure_threshold": 1
        }))
        .send()
        .await;
    monitor.expect(StatusCode::CREATED, "");
    let monitor_id = monitor.body["id"].as_u64().unwrap();
    app.put(&format!(
        "/api/v1/monitors/{monitor_id}/channels/{channel_id}"
    ))
    .auth(&owner)
    .send()
    .await
    .expect(StatusCode::OK, "");

    let mut bundle = app.get("/api/v1/export").auth(&owner).send().await.body;
    bundle["channels"] = json!([]);
    bundle["monitors"][0]["channels"] = json!([]);
    let res = app
        .post("/api/v1/import?mode=overwrite")
        .auth(&owner)
        .json(bundle)
        .send()
        .await;
    res.expect(StatusCode::OK, "");
    assert_eq!(res.body["counts"]["monitors_updated"], 1);

    let linked = app
        .get(&format!("/api/v1/monitors/{monitor_id}/channels"))
        .auth(&owner)
        .send()
        .await;
    linked.expect(StatusCode::OK, "");
    assert_eq!(linked.body["items"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn a_preview_counts_a_repeated_slug_as_the_import_would() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let page = json!({"slug": "twice", "title": "Twice", "published": false});
    let bundle = json!({
        "format": "uptimefish",
        "version": 1,
        "exported_at": 0,
        "status_pages": [page.clone(), page]
    });
    for (query, created, other_key, other) in [
        ("dry_run=true", 1, "status_pages_skipped", 1),
        ("dry_run=true&mode=overwrite", 1, "status_pages_updated", 1),
    ] {
        let res = app
            .post(&format!("/api/v1/import?{query}"))
            .auth(&owner)
            .json(bundle.clone())
            .send()
            .await;
        res.expect(StatusCode::OK, "");
        assert_eq!(
            res.body["counts"]["status_pages_created"], created,
            "{query}"
        );
        assert_eq!(res.body["counts"][other_key], other, "{query}");
    }
    let live = app
        .post("/api/v1/import")
        .auth(&owner)
        .json(bundle)
        .send()
        .await;
    live.expect(StatusCode::OK, "");
    assert_eq!(live.body["counts"]["status_pages_created"], 1);
    assert_eq!(live.body["counts"]["status_pages_skipped"], 1);
}

#[tokio::test]
async fn overwrite_keeps_channels_when_a_listed_channel_is_not_imported() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let channel = app
        .post("/api/v1/channels")
        .auth(&owner)
        .json(json!({
            "name": "Ops",
            "config": {"kind": "webhook", "url": "https://hooks.example/ops"}
        }))
        .send()
        .await;
    channel.expect(StatusCode::CREATED, "");
    let channel_id = channel.body["id"].as_u64().unwrap();
    let monitor = app
        .post("/api/v1/monitors")
        .auth(&owner)
        .json(json!({
            "name": "Checkout",
            "check": {"type": "http", "url": "https://shop.example/", "method": "GET", "headers": [], "accepted_status": [{"min": 200, "max": 299}], "follow_redirects": true},
            "interval": 60,
            "timeout": 10000,
            "failure_threshold": 1
        }))
        .send()
        .await;
    monitor.expect(StatusCode::CREATED, "");
    let monitor_id = monitor.body["id"].as_u64().unwrap();
    app.put(&format!(
        "/api/v1/monitors/{monitor_id}/channels/{channel_id}"
    ))
    .auth(&owner)
    .send()
    .await
    .expect(StatusCode::OK, "");

    // "New Ops" comes without its secrets, so it cannot be imported.
    let mut bundle = app.get("/api/v1/export").auth(&owner).send().await.body;
    bundle["channels"] = json!([{"name": "New Ops", "kind": "webhook", "enabled": true}]);
    bundle["monitors"][0]["channels"] = json!(["New Ops"]);
    let res = app
        .post("/api/v1/import?mode=overwrite")
        .auth(&owner)
        .json(bundle)
        .send()
        .await;
    res.expect(StatusCode::OK, "");
    assert_eq!(res.body["counts"]["monitors_updated"], 1);

    let linked = app
        .get(&format!("/api/v1/monitors/{monitor_id}/channels"))
        .auth(&owner)
        .send()
        .await;
    assert_eq!(linked.body["items"].as_array().unwrap().len(), 1);
    assert_eq!(linked.body["items"][0]["name"], "Ops");
}

#[tokio::test]
async fn legacy_references_by_a_shared_name_are_left_out() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let start = app.clock_now().as_unix_millis() + 60_000;
    let res = app
        .post("/api/v1/import")
        .auth(&owner)
        .json(json!({
            "monitors": [
                {"id": 1, "name": "API", "type": "http", "url": "https://a.example/", "interval": 60, "active": true},
                {"id": 2, "name": "API", "type": "http", "url": "https://b.example/", "interval": 60, "active": true}
            ],
            "maintenances": [{
                "title": "Upgrade",
                "strategy": "single",
                "start_date": start,
                "end_date": start + 3_600_000,
                "monitors": ["API", 2]
            }]
        }))
        .send()
        .await;
    res.expect(StatusCode::OK, "");
    assert_eq!(res.body["counts"]["maintenance_created"], 1, "{}", res.body);
    let item = res.body["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["kind"] == "maintenance")
        .unwrap();
    assert!(
        item["warnings"]
            .to_string()
            .contains("more than one monitor is named"),
        "{item}"
    );

    let windows = app.get("/api/v1/maintenance").auth(&owner).send().await;
    let monitor_ids = windows.body["items"][0]["monitors"].as_array().unwrap();
    assert_eq!(monitor_ids.len(), 1, "{}", windows.body);
    let b = app
        .get(&format!("/api/v1/monitors/{}", monitor_ids[0]))
        .auth(&owner)
        .send()
        .await;
    assert_eq!(b.body["name"], "API (2)");
}

#[tokio::test]
async fn a_preview_does_not_let_a_failing_page_hold_its_slug() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let sections: Vec<_> = (0..51).map(|i| json!({"name": format!("S{i}")})).collect();
    let bundle = json!({
        "format": "uptimefish",
        "version": 1,
        "exported_at": 0,
        "status_pages": [
            {"slug": "twice", "title": "Too big", "sections": sections},
            {"slug": "twice", "title": "Fine"}
        ]
    });
    for query in ["dry_run=true", ""] {
        let res = app
            .post(&format!("/api/v1/import?{query}"))
            .auth(&owner)
            .json(bundle.clone())
            .send()
            .await;
        res.expect(StatusCode::OK, "");
        assert_eq!(
            res.body["counts"]["status_pages_failed"], 1,
            "{query}: {}",
            res.body
        );
        assert_eq!(res.body["counts"]["status_pages_created"], 1, "{query}");
        assert_eq!(res.body["counts"]["status_pages_skipped"], 0, "{query}");
    }
}

#[tokio::test]
async fn a_preview_checks_pages_that_list_monitors_it_plans_to_create() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let bundle = json!({
        "format": "uptimefish",
        "version": 1,
        "exported_at": 0,
        "monitors": [{
            "name": "New",
            "check": {"type": "http", "url": "https://new.example/", "method": "GET", "headers": [], "accepted_status": [{"min": 200, "max": 299}], "follow_redirects": true},
            "interval": 60,
            "timeout": 10000,
            "failure_threshold": 1
        }],
        "status_pages": [
            {"slug": "twice", "title": "Bad", "sections": [
                {"name": "S", "monitors": [{"monitor": "New", "display_name": "   "}]}
            ]},
            {"slug": "twice", "title": "Fine"}
        ]
    });
    for query in ["dry_run=true", ""] {
        let res = app
            .post(&format!("/api/v1/import?{query}"))
            .auth(&owner)
            .json(bundle.clone())
            .send()
            .await;
        res.expect(StatusCode::OK, "");
        assert_eq!(
            res.body["counts"]["status_pages_failed"], 1,
            "{query}: {}",
            res.body
        );
        assert_eq!(res.body["counts"]["status_pages_created"], 1, "{query}");
        let failed = res.body["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["status"] == "failed")
            .unwrap();
        assert_eq!(
            failed["reason"], "the display name of monitor 'New' is empty or too long",
            "{query}"
        );
    }
}
