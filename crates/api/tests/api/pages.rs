//! Status pages.

use axum::http::StatusCode;
use serde_json::json;

use crate::harness::app;

#[tokio::test]
async fn crud_with_ordered_monitors() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let a = app.monitor(&owner, "Internal API name").await;
    let b = app.monitor(&owner, "Web").await;

    let created = app
        .post("/api/v1/status-pages")
        .auth(&owner)
        .json(json!({
            "slug": "acme",
            "title": "Acme status",
            "published": true,
            "monitors": [
                { "monitor": b },
                { "monitor": a, "display_name": "API" }
            ]
        }))
        .send()
        .await;
    created.expect(StatusCode::CREATED, "");
    assert_eq!(created.body["slug"], "acme");
    assert_eq!(
        created.body["monitors"],
        json!([
            { "monitor": b, "display_name": null },
            { "monitor": a, "display_name": "API" }
        ])
    );
    let id = created.body["id"].as_u64().unwrap();

    let updated = app
        .put(&format!("/api/v1/status-pages/{id}"))
        .auth(&owner)
        .json(json!({
            "slug": "acme-status",
            "title": "Acme",
            "description": "All systems",
            "custom_hostname": "Status.Acme.Example",
            "monitors": [{ "monitor": a }]
        }))
        .send()
        .await;
    updated.expect(StatusCode::OK, "");
    assert_eq!(updated.body["slug"], "acme-status");
    assert_eq!(updated.body["published"], false);
    assert_eq!(updated.body["custom_hostname"], "status.acme.example");
    assert_eq!(
        updated.body["monitors"],
        json!([{ "monitor": a, "display_name": null }])
    );

    let list = app.get("/api/v1/status-pages").auth(&owner).send().await;
    assert_eq!(list.body["items"].as_array().unwrap().len(), 1);
    app.delete(&format!("/api/v1/status-pages/{id}"))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::NO_CONTENT, "");
}

#[tokio::test]
async fn slugs_and_monitors_are_validated() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let a = app.monitor(&owner, "A").await;
    let create = |body| {
        app.post("/api/v1/status-pages")
            .auth(&owner)
            .json(body)
            .send()
    };
    for slug in ["", "Acme", "-acme", "acme status", &"a".repeat(64)] {
        create(json!({ "slug": slug, "title": "T" }))
            .await
            .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid");
    }
    create(json!({ "slug": "ok", "title": "T", "monitors": [{ "monitor": a }, { "monitor": a }] }))
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid");
    create(json!({ "slug": "ok", "title": "T", "monitors": [{ "monitor": 999 }] }))
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid");
    // The service's own hostname serves the dashboard, never a status page.
    for host in ["uptime.example", "Uptime.Example.", " uptime.example "] {
        create(json!({ "slug": "ok", "title": "T", "custom_hostname": host }))
            .await
            .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid");
    }
    create(json!({ "slug": "ok", "title": "T" }))
        .await
        .expect(StatusCode::CREATED, "");
    create(json!({ "slug": "ok", "title": "Again" }))
        .await
        .expect(StatusCode::CONFLICT, "slug_taken");
}
