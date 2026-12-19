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

    // Export with secrets includes channel config.
    let full = app
        .get("/api/v1/export?include_secrets=true")
        .auth(&owner)
        .send()
        .await;
    full.expect(StatusCode::OK, "");
    assert_eq!(full.body["include_secrets"], true);
    assert_eq!(
        full.body["channels"][0]["config"]["url"],
        "https://hooks.slack.com/services/T00/B00/SECRET"
    );

    // Import into a second account (using a unique slug so it does not collide globally).
    let _ = app.other_account("other@example.com").await;
    let other = app.session("other@example.com").await;
    let mut bundle = full.body.clone();
    bundle["status_pages"][0]["slug"] = json!("other-status");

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

    // Viewer can read redacted export, but cannot include secrets or import.
    app.get("/api/v1/export")
        .auth(&viewer)
        .send()
        .await
        .expect(StatusCode::OK, "");
    app.get("/api/v1/export?include_secrets=true")
        .auth(&viewer)
        .send()
        .await
        .expect(StatusCode::FORBIDDEN, "forbidden");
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
