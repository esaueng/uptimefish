//! The account's theme pack.

use axum::http::StatusCode;
use serde_json::{Value, json};

use crate::harness::app;

/// The Fish look's own dark colours: a pack that passes every check.
pub fn harbour() -> Value {
    json!({
        "schema": 1,
        "name": "Harbour",
        "dark": {
            "bg": "#052939", "surface": "#0a3142", "surface_2": "#0f394b",
            "surface_3": "#164357", "border": "#2a5162", "border_strong": "#6a8f9a",
            "text": "#ffeccb", "text_2": "#f3e3c4", "muted": "#a9c3c6",
            "accent": "#ffeccb", "focus": "#ffe6b6", "primary": "#ffe6b6",
            "primary_text": "#052939", "button": "#1b475a", "danger": "#ff8a5c",
            "danger_text": "#052939", "up": "#7fd6b4", "warn": "#f2a65a",
            "down": "#ff8a5c", "paused": "#a7bcc2", "maint": "#e5b660"
        },
        "fonts": { "body": "humanist" },
        "radius": 10
    })
}

#[tokio::test]
async fn a_pack_is_stored_read_back_and_cleared() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let none = app.get("/api/v1/theme").auth(&owner).send().await;
    none.expect(StatusCode::OK, "");
    assert_eq!(none.body, json!({ "theme": null }));

    let put = app
        .put("/api/v1/theme")
        .auth(&owner)
        .json(harbour())
        .send()
        .await;
    put.expect(StatusCode::OK, "");
    assert_eq!(put.body["theme"], harbour());
    let got = app.get("/api/v1/theme").auth(&owner).send().await;
    assert_eq!(got.body["theme"], harbour());

    // Colours are stored in one spelling.
    let mut upper = harbour();
    upper["dark"]["bg"] = json!("#05293A");
    let put = app
        .put("/api/v1/theme")
        .auth(&owner)
        .json(upper)
        .send()
        .await;
    put.expect(StatusCode::OK, "");
    assert_eq!(put.body["theme"]["dark"]["bg"], "#05293a");

    app.delete("/api/v1/theme")
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::NO_CONTENT, "");
    let gone = app.get("/api/v1/theme").auth(&owner).send().await;
    assert_eq!(gone.body, json!({ "theme": null }));
}

#[tokio::test]
async fn an_invalid_pack_is_refused_with_every_problem() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let mut bad = harbour();
    bad["dark"]["muted"] = json!("#3a5a6a");
    bad["radius"] = json!(40);
    let put = app
        .put("/api/v1/theme")
        .auth(&owner)
        .json(bad.clone())
        .send()
        .await;
    put.expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid_theme");
    let message = put.body["error"]["message"].as_str().unwrap();
    assert!(message.contains("radius: from 0 to 16"), "{message}");
    assert!(
        message.contains("dark.muted: text #3a5a6a on dark.bg"),
        "{message}"
    );

    // Nothing was stored.
    let got = app.get("/api/v1/theme").auth(&owner).send().await;
    assert_eq!(got.body["theme"], Value::Null);

    // Values that could reach the stylesheet must parse.
    let mut injected = harbour();
    injected["dark"]["bg"] = json!("#000000; } body { display: none");
    app.put("/api/v1/theme")
        .auth(&owner)
        .json(injected)
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid_theme");
    let mut unknown = harbour();
    unknown["custom_css"] = json!("body { display: none }");
    app.put("/api/v1/theme")
        .auth(&owner)
        .json(unknown)
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid_theme");

    // Validation lists the problems without storing anything.
    let checked = app
        .post("/api/v1/theme/validate")
        .auth(&owner)
        .json(bad)
        .send()
        .await;
    checked.expect(StatusCode::OK, "");
    assert_eq!(checked.body["valid"], false);
    let paths: Vec<&str> = checked.body["problems"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["path"].as_str().unwrap())
        .collect();
    assert!(
        paths.contains(&"radius") && paths.contains(&"dark.muted"),
        "{paths:?}"
    );
    assert!(checked.body.get("css").is_none());

    let good = app
        .post("/api/v1/theme/validate")
        .auth(&owner)
        .json(harbour())
        .send()
        .await;
    assert_eq!(good.body["valid"], true);
    assert!(
        good.body["css"]
            .as_str()
            .unwrap()
            .contains("--bg: #052939;")
    );
}

#[tokio::test]
async fn viewers_and_read_only_tokens_can_read_but_not_change_it() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;
    let reader = app.token(&owner, true).await;
    for auth in [&viewer, &reader] {
        app.get("/api/v1/theme")
            .auth(auth)
            .send()
            .await
            .expect(StatusCode::OK, "");
        let put = app
            .put("/api/v1/theme")
            .auth(auth)
            .json(harbour())
            .send()
            .await;
        assert_eq!(put.status, StatusCode::FORBIDDEN, "{}", put.text);
        let delete = app.delete("/api/v1/theme").auth(auth).send().await;
        assert_eq!(delete.status, StatusCode::FORBIDDEN, "{}", delete.text);
    }
    app.post("/api/v1/theme/validate")
        .auth(&viewer)
        .json(harbour())
        .send()
        .await
        .expect(StatusCode::OK, "");
    app.get("/api/v1/theme")
        .send()
        .await
        .expect(StatusCode::UNAUTHORIZED, "unauthorized");
}

#[tokio::test]
async fn each_account_has_its_own_pack() {
    let app = app().await;
    let owner = app.setup_owner().await;
    app.put("/api/v1/theme")
        .auth(&owner)
        .json(harbour())
        .send()
        .await
        .expect(StatusCode::OK, "");
    let (_, other) = app.other_account("other@example.com").await;
    let other = app.session(&other.email).await;
    let theirs = app.get("/api/v1/theme").auth(&other).send().await;
    assert_eq!(theirs.body, json!({ "theme": null }));
}

#[tokio::test]
async fn the_schema_is_served() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let schema = app.get("/api/v1/theme/schema").auth(&owner).send().await;
    schema.expect(StatusCode::OK, "");
    assert_eq!(schema.headers["content-type"], "application/schema+json");
    assert_eq!(schema.body["properties"]["schema"]["const"], 1);
}

#[tokio::test]
async fn status_pages_opt_into_the_theme_and_keep_it_when_left_out() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let created = app
        .post("/api/v1/status-pages")
        .auth(&owner)
        .json(json!({ "slug": "acme", "title": "Acme", "look": "fish" }))
        .send()
        .await;
    created.expect(StatusCode::CREATED, "");
    assert_eq!(created.body["use_theme"], false);
    let id = created.body["id"].as_u64().unwrap();
    let path = format!("/api/v1/status-pages/{id}");
    let on = app
        .put(&path)
        .auth(&owner)
        .json(json!({ "slug": "acme", "title": "Acme", "use_theme": true }))
        .send()
        .await;
    on.expect(StatusCode::OK, "");
    assert_eq!(on.body["use_theme"], true);
    let kept = app
        .put(&path)
        .auth(&owner)
        .json(json!({ "slug": "acme", "title": "Acme 2" }))
        .send()
        .await;
    kept.expect(StatusCode::OK, "");
    assert_eq!(kept.body["use_theme"], true);
    assert_eq!(kept.body["look"], "fish");
}

/// Agents start from the Fish colours rather than inventing all of them:
/// the starting pack is valid as served and may be stored as it is.
#[tokio::test]
async fn the_fish_pack_is_a_valid_place_to_start() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;
    let fish = app.get("/api/v1/theme/fish").auth(&viewer).send().await;
    fish.expect(StatusCode::OK, "");
    let pack = fish.body["theme"].clone();
    assert_eq!(pack["name"], "Fish");
    assert_eq!(pack["dark"]["bg"], "#052939");
    assert_eq!(pack["light"]["bg"], "#fdf5e4");
    let checked = app
        .post("/api/v1/theme/validate")
        .auth(&viewer)
        .json(pack.clone())
        .send()
        .await;
    assert_eq!(checked.body["valid"], true, "{}", checked.text);
    let put = app
        .put("/api/v1/theme")
        .auth(&owner)
        .json(pack.clone())
        .send()
        .await;
    put.expect(StatusCode::OK, "");
    assert_eq!(put.body["theme"], pack);
    app.get("/api/v1/theme/fish")
        .send()
        .await
        .expect(StatusCode::UNAUTHORIZED, "unauthorized");
}

/// The guide an agent reads names every endpoint, colour and font, so it
/// cannot fall behind the format unnoticed.
#[tokio::test]
async fn the_guide_is_served_and_covers_the_format() {
    use uptimefish_core::theme::{FontStack, MAX_RADIUS, PALETTE_KEYS};

    let app = app().await;
    let owner = app.setup_owner().await;
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;
    let guide = app.get("/api/v1/theme/guide").auth(&viewer).send().await;
    guide.expect(StatusCode::OK, "");
    assert_eq!(
        guide.headers["content-type"],
        "text/markdown; charset=utf-8"
    );
    let text = &guide.text;
    for path in [
        "GET /theme`",
        "PUT /theme`",
        "DELETE /theme`",
        "POST /theme/validate`",
        "GET /theme/schema`",
        "GET /theme/fish`",
        "GET /api/v1/theme/guide`",
    ] {
        assert!(text.contains(path), "{path}");
    }
    for key in PALETTE_KEYS {
        assert!(text.contains(&format!("`{key}`")), "{key}");
    }
    for font in FontStack::ALL {
        assert!(text.contains(&format!("`{}`", font.as_str())), "{font:?}");
    }
    assert!(text.contains(&format!("from 0 (square) to {MAX_RADIUS}")));
    app.get("/api/v1/theme/guide")
        .send()
        .await
        .expect(StatusCode::UNAUTHORIZED, "unauthorized");
}

/// The guide's example pack is valid as printed, so an agent that copies
/// it gets a pack the server takes.
#[tokio::test]
async fn the_guides_example_pack_is_valid() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let guide = app.get("/api/v1/theme/guide").auth(&owner).send().await;
    let example = guide
        .text
        .split_once("```json\n")
        .and_then(|(_, rest)| rest.split_once("```"))
        .map(|(json, _)| json)
        .expect("a JSON example");
    let pack: Value = serde_json::from_str(example).unwrap();
    let checked = app
        .post("/api/v1/theme/validate")
        .auth(&owner)
        .json(pack)
        .send()
        .await;
    assert_eq!(checked.body["valid"], true, "{}", checked.text);
}

/// The guide's steps for turning the theme on for a status page: build
/// the update from the page as read, and keep its sections, names and
/// settings.
#[tokio::test]
async fn the_guides_status_page_steps_keep_the_page() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let api = app.monitor(&owner, "API").await;
    let web = app.monitor(&owner, "Web").await;
    let created = app
        .post("/api/v1/status-pages")
        .auth(&owner)
        .json(json!({
            "slug": "acme", "title": "Acme", "description": "Our services",
            "published": true, "bar_window": "90d", "subscriptions_enabled": true,
            "custom_hostname": "status.acme.io",
            "sections": [
                { "name": "Core", "monitors": [{ "monitor": api, "display_name": "Public API" }] },
                { "name": "", "monitors": [{ "monitor": web }] }
            ]
        }))
        .send()
        .await;
    created.expect(StatusCode::CREATED, "");
    let path = format!("/api/v1/status-pages/{}", created.body["id"]);
    let read = app.get(&path).auth(&owner).send().await;

    // As THEMING.md says: keep these, drop section ids and the rest, and
    // set the look and the theme.
    let mut body = read.body.clone();
    let page = body.as_object_mut().unwrap();
    for key in [
        "id",
        "monitors",
        "subscriptions_available",
        "created_at",
        "updated_at",
    ] {
        page.remove(key);
    }
    for section in page["sections"].as_array_mut().unwrap() {
        section.as_object_mut().unwrap().remove("id");
    }
    page.insert("look".into(), json!("fish"));
    page.insert("use_theme".into(), json!(true));

    let updated = app.put(&path).auth(&owner).json(body).send().await;
    updated.expect(StatusCode::OK, "");
    assert_eq!(updated.body["use_theme"], true);
    assert_eq!(updated.body["look"], "fish");
    for key in [
        "slug",
        "title",
        "description",
        "published",
        "custom_hostname",
        "bar_window",
        "subscriptions_enabled",
        "monitors",
    ] {
        assert_eq!(updated.body[key], read.body[key], "{key}");
    }
    let names = |page: &Value| -> Vec<Value> {
        page["sections"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| json!([s["name"], s["monitors"]]))
            .collect()
    };
    assert_eq!(names(&updated.body), names(&read.body));
}
