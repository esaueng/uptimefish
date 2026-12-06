//! Every template renders, for every check type and channel kind.

use crate::harness::{OWNER, app};
use axum::http::StatusCode;

/// Form fields for one monitor of each check type.
fn monitor_forms() -> Vec<(&'static str, Vec<(&'static str, &'static str)>)> {
    let common = [
        ("interval", "60"),
        ("timeout", "10"),
        ("failure_threshold", "2"),
    ];
    let with = |kind: &'static str, fields: &[(&'static str, &'static str)]| {
        let mut all = vec![("name", kind), ("type", kind)];
        all.extend_from_slice(&common);
        all.extend_from_slice(fields);
        (kind, all)
    };
    let http = [
        ("url", "https://example.com/health"),
        ("method", "GET"),
        ("headers", "Accept: text/html"),
        ("accepted_status", "200-299"),
        ("follow_redirects", "on"),
    ];
    let mut keyword = http.to_vec();
    keyword.extend([("keyword", "Welcome"), ("keyword_case_sensitive", "on")]);
    let mut json = http.to_vec();
    json.extend([
        ("json_pointer", "/status"),
        ("json_expect", "equals"),
        ("json_value", "\"ok\""),
    ]);
    vec![
        with("http", &http),
        with("keyword", &keyword),
        with("json", &json),
        with("tcp", &[("host", "db.example.com"), ("port", "5432")]),
        with(
            "dns",
            &[
                ("dns_name", "example.com"),
                ("record_type", "MX"),
                ("expected_values", "mail.example.com"),
            ],
        ),
        with(
            "tls",
            &[("host", "example.com"), ("port", "443"), ("min_days", "14")],
        ),
        with("heartbeat", &[("grace", "300")]),
    ]
}

#[tokio::test]
async fn every_check_type_creates_renders_and_edits() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    for (kind, fields) in monitor_forms() {
        let blank = app
            .get(&format!("/monitors/new?type={kind}"))
            .cookie(&owner)
            .send()
            .await;
        blank.ok();
        // A new heartbeat's page is swapped in from this one, so the chart
        // scripts must already be loaded here.
        assert!(blank.text.contains("/uplot.min.js\""), "{kind}");
        assert!(blank.text.contains("/app.js\""), "{kind}");
        let swapped = app
            .get(&format!("/monitors/check-fields?type={kind}"))
            .cookie(&owner)
            .send()
            .await;
        swapped.ok();
        assert!(!swapped.text.contains("<html"), "{kind}: a fragment");

        let created = app
            .post("/monitors")
            .cookie(&owner)
            .form(&fields)
            .send()
            .await;
        let id = app
            .store
            .monitors(account)
            .await
            .unwrap()
            .into_iter()
            .find(|record| record.monitor.name == kind)
            .unwrap_or_else(|| panic!("{kind} not created: {}", created.text))
            .monitor
            .id;
        if kind == "heartbeat" {
            // The ping URL is shown once, right after creation.
            created.ok();
            assert!(
                created.text.contains("https://uptime.example/ping/"),
                "{kind}"
            );
            assert_eq!(
                created.header("hx-push-url").map(str::to_owned),
                Some(format!("/monitors/{id}"))
            );
        } else {
            assert_eq!(
                created.redirect().map(str::to_owned),
                Some(format!("/monitors/{id}")),
                "{kind}: {}",
                created.text
            );
        }
        app.results(id, 5, kind != "tcp").await;

        for path in [
            format!("/monitors/{id}"),
            format!("/monitors/{id}?range=7d"),
            format!("/monitors/{id}?range=30d"),
            format!("/monitors/{id}?range=90d"),
            format!("/monitors/{id}/edit"),
            format!("/monitors/{id}/delete"),
        ] {
            let page = app.get(&path).cookie(&owner).send().await;
            page.ok();
            assert!(page.text.contains(kind), "{path}");
        }
        let page = app
            .get(&format!("/monitors/{id}"))
            .cookie(&owner)
            .send()
            .await;
        if kind == "heartbeat" {
            let start = created.text.find("https://uptime.example/ping/").unwrap();
            let url: String = created.text[start..]
                .chars()
                .take_while(|c| *c != '<' && *c != '"')
                .collect();
            assert!(url.len() > 40, "{url}");
            assert!(
                !page.text.contains(&url),
                "the ping URL is never shown again"
            );
            assert!(page.text.contains(
                "/ping/\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}"
            ));
            assert!(page.text.contains("/ping-token"));
        }

        // Saving the edit form unchanged keeps the monitor as it was.
        let before = app.store.monitor(account, id).await.unwrap().monitor;
        let updated = app
            .post(&format!("/monitors/{id}"))
            .cookie(&owner)
            .form(&fields)
            .send()
            .await;
        assert_eq!(
            updated.redirect().map(str::to_owned),
            Some(format!("/monitors/{id}")),
            "{kind}: {}",
            updated.text
        );
        let after = app.store.monitor(account, id).await.unwrap().monitor;
        assert_eq!(before, after, "{kind}");
    }
    let dashboard = app.get("/").cookie(&owner).send().await;
    dashboard.ok();
    let rows = app.get("/fragments/monitors").cookie(&owner).send().await;
    rows.ok();
    assert!(rows.text.contains("hx-trigger"));
    assert!(!rows.text.contains("<html"));
}

#[tokio::test]
async fn series_is_json_for_each_range() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let id = app
        .http_monitor(account, "Site", "https://example.com/")
        .await;
    app.results(id, 30, true).await;
    for range in ["24h", "7d", "30d", "90d", "bogus"] {
        let response = app
            .get(&format!("/monitors/{id}/series.json?range={range}"))
            .cookie(&owner)
            .send()
            .await;
        response.ok();
        assert!(
            response
                .header("content-type")
                .is_some_and(|t| t.starts_with("application/json"))
        );
        let value: serde_json::Value = serde_json::from_str(&response.text).unwrap();
        let times = value["t"].as_array().unwrap();
        assert_eq!(times.len(), value["avg"].as_array().unwrap().len());
        assert!(!times.is_empty(), "{range}");
    }
    let missing = app
        .get("/monitors/9999/series.json")
        .cookie(&owner)
        .send()
        .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn every_channel_kind_renders() {
    let app = app().await;
    let owner = app.setup().await;
    for kind in [
        "email", "slack", "discord", "telegram", "teams", "pushover", "ntfy", "webhook",
    ] {
        let form = app
            .get(&format!("/channels/new?kind={kind}"))
            .cookie(&owner)
            .send()
            .await;
        form.ok();
        assert!(
            form.text.contains(&format!("value=\"{kind}\" selected")),
            "{kind}"
        );
        let fields = app
            .get(&format!("/channels/fields?kind={kind}"))
            .cookie(&owner)
            .send()
            .await;
        fields.ok();
        assert!(!fields.text.contains("<html"), "{kind}: a fragment");
    }
}

#[tokio::test]
async fn every_list_page_renders_empty_and_full() {
    let app = app().await;
    let owner = app.setup().await;
    let pages = [
        "/",
        "/incidents",
        "/channels",
        "/status-pages",
        "/tokens",
        "/users",
        "/account",
    ];
    for path in pages {
        app.get(path).cookie(&owner).send().await.ok();
    }
    let account = app.account_of(OWNER).await;
    let id = app
        .http_monitor(account, "Site", "https://example.com/")
        .await;
    app.results(id, 10, false).await;
    let incident = app.incident(id).await;
    app.page(account, "acme", true, None, &[(id, None)]).await;
    for path in pages {
        let page = app.get(path).cookie(&owner).send().await;
        page.ok();
    }
    app.get(&format!("/incidents/{}", incident.id))
        .cookie(&owner)
        .send()
        .await
        .ok();
    assert!(
        app.get("/incidents")
            .cookie(&owner)
            .send()
            .await
            .text
            .contains("Site")
    );
}
