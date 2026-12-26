//! Embedded assets: types, caching and versioned URLs.

use axum::http::StatusCode;
use uptimefish_web::assets::{self, ASSETS, CACHE_CONTROL};

use crate::harness::{app, gunzip};

#[tokio::test]
async fn served_with_types_and_long_caching() {
    let app = app().await;
    let expected = [
        ("app.css", "text/css; charset=utf-8"),
        ("uplot.min.css", "text/css; charset=utf-8"),
        ("favicon.svg", "image/svg+xml"),
        ("besley-700.woff2", "font/woff2"),
        ("favicon-down.svg", "image/svg+xml"),
        ("theme-init.js", "text/javascript; charset=utf-8"),
        ("app.js", "text/javascript; charset=utf-8"),
        ("theme.js", "text/javascript; charset=utf-8"),
        ("fish.js", "text/javascript; charset=utf-8"),
        ("menus.js", "text/javascript; charset=utf-8"),
        ("time.js", "text/javascript; charset=utf-8"),
        ("toast.js", "text/javascript; charset=utf-8"),
        ("actions.js", "text/javascript; charset=utf-8"),
        ("copy.js", "text/javascript; charset=utf-8"),
        ("clicks.js", "text/javascript; charset=utf-8"),
        ("shortcuts.js", "text/javascript; charset=utf-8"),
        ("settings.js", "text/javascript; charset=utf-8"),
        ("palette.js", "text/javascript; charset=utf-8"),
        ("groups.js", "text/javascript; charset=utf-8"),
        ("filters.js", "text/javascript; charset=utf-8"),
        ("place.js", "text/javascript; charset=utf-8"),
        ("bulk.js", "text/javascript; charset=utf-8"),
        ("forms.js", "text/javascript; charset=utf-8"),
        ("fields.js", "text/javascript; charset=utf-8"),
        ("quickfill.js", "text/javascript; charset=utf-8"),
        ("kinds.js", "text/javascript; charset=utf-8"),
        ("strips.js", "text/javascript; charset=utf-8"),
        ("appearance.js", "text/javascript; charset=utf-8"),
        ("theme_editor.js", "text/javascript; charset=utf-8"),
        ("chart.js", "text/javascript; charset=utf-8"),
        ("public.js", "text/javascript; charset=utf-8"),
        ("htmx.min.js", "text/javascript; charset=utf-8"),
        ("uplot.min.js", "text/javascript; charset=utf-8"),
    ];
    assert_eq!(expected.len(), ASSETS.len());
    for (name, content_type) in expected {
        let response = app.get(&assets::url(name)).send().await;
        response.ok();
        assert_eq!(
            response.header("content-type"),
            Some(content_type),
            "{name}"
        );
        assert_eq!(response.header("cache-control"), Some(CACHE_CONTROL));
        assert_eq!(
            CACHE_CONTROL, "public, max-age=31536000, immutable",
            "the contract"
        );
        assert_eq!(response.header("x-content-type-options"), Some("nosniff"));
        let etag = response.header("etag").unwrap().to_owned();
        assert!(etag.starts_with('"') && etag.len() == 34, "{etag}");
        let asset = ASSETS.iter().find(|a| a.name == name).unwrap();
        assert_eq!(response.bytes, asset.bytes, "{name}");
        assert_eq!(response.header("content-encoding"), None);
        assert_eq!(response.header("vary"), Some("accept-encoding"));

        let packed = app
            .get(&assets::url(name))
            .header("accept-encoding", "gzip, br")
            .send()
            .await;
        packed.ok();
        assert_eq!(packed.header("content-encoding"), Some("gzip"));
        assert_eq!(packed.header("content-type"), Some(content_type));
        assert_eq!(packed.header("vary"), Some("accept-encoding"));
        assert_eq!(gunzip(&packed.bytes), asset.bytes, "{name}");

        let cached = app
            .get(&assets::url(name))
            .header("if-none-match", &etag)
            .send()
            .await;
        assert_eq!(cached.status, StatusCode::NOT_MODIFIED);
        assert!(cached.text.is_empty());
        assert_eq!(cached.header("etag"), Some(etag.as_str()));
        assert_eq!(cached.header("vary"), Some("accept-encoding"));
    }
}

/// The favicons are images under the page's CSP, and are served with it
/// too: nothing in them may need inline styles or scripts, or load
/// anything else.
#[test]
fn images_are_self_contained() {
    for asset in ASSETS.iter().filter(|a| a.content_type == "image/svg+xml") {
        let svg = std::str::from_utf8(asset.bytes).unwrap();
        assert!(
            svg.starts_with("<svg xmlns=\"http://www.w3.org/2000/svg\""),
            "{}",
            asset.name
        );
        for banned in [
            "<style",
            "style=",
            "<script",
            "<image",
            "<foreignObject",
            "javascript:",
        ] {
            assert!(!svg.contains(banned), "{} has {banned}", asset.name);
        }
        // Event handlers and links to anything but the file's own parts.
        assert!(
            !svg.split_whitespace()
                .any(|word| word.starts_with("on") && word.contains('=')),
            "{} has an event handler",
            asset.name
        );
        for (at, _) in svg.match_indices("href=\"") {
            assert_eq!(&svg[at + 6..at + 7], "#", "{} links out", asset.name);
        }
    }
}

#[tokio::test]
async fn other_versions_and_names_are_not_found() {
    let app = app().await;
    let old = app.get("/assets/0000000000000000/app.css").send().await;
    assert_eq!(old.status, StatusCode::NOT_FOUND);
    let missing = app
        .get(&format!("/assets/{}/secret.txt", assets::version()))
        .send()
        .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    let traversal = app
        .get(&format!("/assets/{}/../Cargo.toml", assets::version()))
        .send()
        .await;
    assert_eq!(traversal.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn pages_link_the_current_version() {
    let app = app().await;
    let page = app.get("/setup").send().await;
    assert!(page.text.contains(&assets::url("app.css")));
    assert!(page.text.contains(&assets::url("htmx.min.js")));
}
