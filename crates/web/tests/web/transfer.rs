//! Settings -> Import & export page, download endpoint, preview/import
//! multipart flow, role enforcement, CSRF, and escaping.

use axum::http::StatusCode;
use serde_json::json;
use uptimefish_web::CONTENT_SECURITY_POLICY;

use crate::harness::{OWNER, app};

/// A multipart body of `(name, filename, value)` parts, and its content type.
pub fn multipart(fields: &[(&str, Option<&str>, &str)]) -> (String, Vec<u8>) {
    let boundary = "----uptimefish-test-boundary";
    let mut body = Vec::new();
    for (name, filename, value) in fields {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        if let Some(filename) = filename {
            body.extend_from_slice(
                format!(
                    "Content-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"\r\nContent-Type: application/json\r\n\r\n"
                )
                .as_bytes(),
            );
        } else {
            body.extend_from_slice(
                format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
            );
        }
        body.extend_from_slice(value.as_bytes());
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

#[tokio::test]
async fn only_admins_and_owners_can_access_import_and_export() {
    let app = app().await;
    let owner = app.setup().await;
    let admin = app.user(&owner, "admin@example.com", "admin").await;
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;

    for cookie in [&owner, &admin] {
        let channels = app.get("/channels").cookie(cookie).send().await;
        channels.ok();
        assert!(channels.text.contains("href=\"/settings/transfer\""));

        let page = app.get("/settings/transfer").cookie(cookie).send().await;
        page.ok();
        assert_eq!(
            page.header("content-security-policy"),
            Some(CONTENT_SECURITY_POLICY)
        );
        assert!(page.text.contains("Download JSON export"));
        assert!(
            page.text
                .contains("How to export from legacy Uptime Worker")
        );
        assert!(!page.text.contains("<style"));
        assert!(!page.text.contains(" onclick="));
    }

    let channels = app.get("/channels").cookie(&viewer).send().await;
    channels.ok();
    assert!(!channels.text.contains("/settings/transfer"));

    for path in ["/settings/transfer", "/settings/transfer/export"] {
        let response = app.get(path).cookie(&viewer).send().await;
        assert_eq!(response.status, StatusCode::FORBIDDEN, "{path}");
    }
    let (ct, body) = multipart(&[
        ("json", None, "{\"monitors\":[]}"),
        ("action", None, "import"),
    ]);
    let response = app
        .post("/settings/transfer/import")
        .cookie(&viewer)
        .body(&ct, body)
        .send()
        .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn export_downloads_json_without_channel_secrets() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    app.http_monitor(account, "Homepage", "https://example.com/")
        .await;
    let created = app
        .post("/channels")
        .cookie(&owner)
        .form(&[
            ("name", "Alerts Slack"),
            ("kind", "slack"),
            ("enabled", "on"),
            ("url", "https://hooks.slack.com/services/A/B/TOPSECRET"),
        ])
        .send()
        .await;
    assert_eq!(created.redirect(), Some("/channels"), "{}", created.text);

    let safe = app
        .get("/settings/transfer/export")
        .cookie(&owner)
        .send()
        .await;
    safe.ok();
    assert!(
        safe.header("content-disposition")
            .is_some_and(|v| v.contains("attachment") && v.contains("uptimefish-export.json"))
    );
    assert!(!safe.text.contains("TOPSECRET"));
    let parsed: serde_json::Value = serde_json::from_str(&safe.text).unwrap();
    assert_eq!(parsed["format"], "uptimefish");
    assert_eq!(parsed["monitors"][0]["name"], "Homepage");

    // Asking for secrets changes nothing: they are never served over HTTP.
    let asked = app
        .get("/settings/transfer/export?include_secrets=on")
        .cookie(&owner)
        .send()
        .await;
    asked.ok();
    assert!(!asked.text.contains("TOPSECRET"));
}

#[tokio::test]
async fn import_preview_then_commit_from_uptimeworker_file_and_escapes_html() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;

    let payload = json!({
        "monitors": [
            {"id": 1, "name": "INTERNAL SERVICES", "type": "group", "active": true},
            {
                "id": 2,
                "name": "Atlas <script>alert(1)</script>",
                "type": "http",
                "url": "https://atlas.example.com/",
                "interval": 60,
                "timeout": 15,
                "active": true,
                "parent": 1
            },
            {
                "id": 3,
                "name": "Office Phone",
                "type": "ping",
                "hostname": "10.0.0.42",
                "active": true,
                "parent": 1
            }
        ]
    })
    .to_string();

    // Missing CSRF header is rejected.
    let (ct, body) = multipart(&[
        ("file", Some("uptimeworker-export.json"), &payload),
        ("mode", None, "skip"),
        ("action", None, "import"),
    ]);
    let csrf_fail = app
        .post("/settings/transfer/import")
        .cookie(&owner)
        .plain()
        .body(&ct, body)
        .send()
        .await;
    assert_eq!(csrf_fail.status, StatusCode::FORBIDDEN);

    // Dry-run preview writes nothing and shows escaped names and unsupported ping note.
    let (ct, body) = multipart(&[
        ("file", Some("uptimeworker-export.json"), &payload),
        ("mode", None, "skip"),
        ("action", None, "preview"),
    ]);
    let preview = app
        .post("/settings/transfer/import")
        .cookie(&owner)
        .body(&ct, body)
        .send()
        .await;
    preview.ok();
    assert!(
        preview
            .text
            .contains("Preview ready (Uptime Worker format)")
    );
    assert!(preview.text.contains("Will create"));
    assert!(preview.text.contains("Unsupported"));
    assert!(preview.text.contains("10.0.0.42"));
    assert!(!preview.text.contains("<script>alert(1)</script>"));
    assert!(
        preview
            .text
            .contains("&#60;script&#62;alert(1)&#60;/script&#62;")
    );
    assert!(app.store.monitors(account).await.unwrap().is_empty());

    // Live import creates the group and supported monitor.
    let (ct, body) = multipart(&[
        ("json", None, &payload),
        ("mode", None, "skip"),
        ("action", None, "import"),
    ]);
    let imported = app
        .post("/settings/transfer/import")
        .cookie(&owner)
        .body(&ct, body)
        .send()
        .await;
    imported.ok();
    assert!(
        imported
            .text
            .contains("Import complete (Uptime Worker format)")
    );
    assert_eq!(app.store.monitors(account).await.unwrap().len(), 1);
    assert_eq!(app.store.groups(account).await.unwrap().len(), 1);
}

/// A little over the limit, and so far over that the server stops reading:
/// both say what the limit is.
#[tokio::test]
async fn an_import_that_is_too_large_says_so() {
    let app = app().await;
    let owner = app.setup().await;
    for bytes in [(10 << 20) + 1, 11 << 20] {
        let value = " ".repeat(bytes);
        for (name, filename, words) in [
            ("file", Some("export.json"), "file"),
            ("json", None, "pasted JSON"),
        ] {
            let (content_type, body) = multipart(&[(name, filename, &value)]);
            let sent = app
                .post("/settings/transfer/import")
                .cookie(&owner)
                .body(&content_type, body)
                .send()
                .await;
            assert_eq!(sent.status, StatusCode::PAYLOAD_TOO_LARGE, "{name} {bytes}");
            // Past the server's own limit it may not know which field it was.
            let about = [words, "upload"]
                .map(|what| format!("The {what} is larger than the 10 MiB limit."));
            assert!(
                about.iter().any(|words| sent.text.contains(words)),
                "{name} {bytes}: {}",
                sent.text
            );
        }
    }
}
