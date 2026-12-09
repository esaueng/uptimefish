//! The private networks page: owners only, and it shows what the server
//! last saw of Tailscale.

use std::sync::Arc;

use axum::http::StatusCode;
use uptimefish_api::mesh::{Tailscale, TailscalePeer, TailscaleState, TailscaleView};
use uptimefish_core::Timestamp;
use uptimefish_notify::Network;

use crate::harness::{app, app_with_state};

fn view(state: TailscaleState) -> TailscaleView {
    TailscaleView {
        state,
        checked_at: Some(Timestamp::from_unix_millis(0)),
    }
}

async fn with_tailscale(
    state: TailscaleState,
    network: Network,
) -> (crate::harness::App, Arc<Tailscale>) {
    let tailscale = Tailscale::new();
    tailscale.set(view(state));
    let shared = tailscale.clone();
    let app = app_with_state(
        |config| config.network = network,
        move |state| state.with_tailscale(shared),
    )
    .await;
    (app, tailscale)
}

#[tokio::test]
async fn only_owners_see_the_page_and_its_tab() {
    let (app, _) = with_tailscale(
        TailscaleState::NeedsLogin {
            login_url: Some("https://login.tailscale.com/a/secret-link".into()),
        },
        Network::listed(Vec::new()),
    )
    .await;
    let owner = app.setup().await;
    let admin = app.user(&owner, "admin@example.com", "admin").await;
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;

    let page = app.get("/channels").cookie(&owner).send().await;
    assert!(page.text.contains("href=\"/settings/networks\""));
    for session in [&admin, &viewer] {
        let page = app.get("/channels").cookie(session).send().await;
        page.ok();
        assert!(!page.text.contains("/settings/networks"));
        for path in [
            "/settings/networks",
            "/settings/networks/panel",
            "/api/v1/networks",
        ] {
            let response = app.get(path).cookie(session).send().await;
            assert_eq!(response.status, StatusCode::FORBIDDEN, "{path}");
            assert!(!response.text.contains("secret-link"), "{path}");
        }
    }
}

#[tokio::test]
async fn a_pending_login_offers_the_link() {
    let (app, _) = with_tailscale(
        TailscaleState::NeedsLogin {
            login_url: Some("https://login.tailscale.com/a/abc123".into()),
        },
        Network::listed(Vec::new()),
    )
    .await;
    let owner = app.setup().await;
    let page = app.get("/settings/networks").cookie(&owner).send().await;
    page.ok();
    assert!(page.text.contains(
        r#"<a class="button primary" href="https://login.tailscale.com/a/abc123" target="_blank" rel="noopener noreferrer">Connect Tailscale</a>"#
    ));
    assert!(page.text.contains("tag:uptimefish"));
    assert!(page.text.contains(r#"hx-trigger="every 5s""#));

    let api = app.get("/api/v1/networks").cookie(&owner).send().await;
    api.ok();
    let json: serde_json::Value = serde_json::from_str(&api.text).unwrap();
    assert_eq!(json["tailscale"]["state"], "needs_login");
    assert_eq!(
        json["tailscale"]["login_url"],
        "https://login.tailscale.com/a/abc123"
    );
}

#[tokio::test]
async fn a_connected_node_lists_its_reachable_devices() {
    let (app, _) = with_tailscale(
        TailscaleState::Connected {
            tailnet: Some("example.github".into()),
            host_name: "uptimefish".into(),
            dns_name: "uptimefish.tail1234.ts.net.".into(),
            addresses: vec!["100.64.0.5".parse().unwrap()],
            tags: vec!["tag:uptimefish".into()],
            peers: vec![TailscalePeer {
                host_name: "nas".into(),
                dns_name: "nas.tail1234.ts.net.".into(),
                addresses: vec!["100.101.1.2".parse().unwrap()],
                online: true,
                os: "linux".into(),
            }],
        },
        Network::listed(Vec::new()),
    )
    .await;
    let owner = app.setup().await;
    let panel = app
        .get("/settings/networks/panel")
        .cookie(&owner)
        .send()
        .await;
    panel.ok();
    assert!(
        panel
            .text
            .contains("Connected to <strong>example.github</strong>")
    );
    assert!(panel.text.contains("nas.tail1234.ts.net"));
    assert!(panel.text.contains("100.101.1.2"));
    assert!(panel.text.contains(r#"hx-trigger="every 30s""#));
    assert!(!panel.text.contains("network = &quot;any&quot;"));
}

#[tokio::test]
async fn an_untagged_node_is_called_out() {
    let (app, _) = with_tailscale(
        TailscaleState::Untagged {
            tailnet: Some("example.github".into()),
            host_name: "laptop".into(),
        },
        Network::Any,
    )
    .await;
    let owner = app.setup().await;
    let page = app.get("/settings/networks").cookie(&owner).send().await;
    page.ok();
    assert!(
        page.text
            .contains("as a person rather than as a tagged device")
    );
    // With network = "any", the page says Tailscale changes nothing.
    assert!(page.text.contains("may already reach any address"));
}

#[tokio::test]
async fn without_tailscale_the_page_explains_and_the_api_says_null() {
    let app = app().await;
    let owner = app.setup().await;
    let page = app.get("/settings/networks").cookie(&owner).send().await;
    page.ok();
    assert!(page.text.contains("not set up to use Tailscale"));
    let panel = app
        .get("/settings/networks/panel")
        .cookie(&owner)
        .send()
        .await;
    assert_eq!(panel.status, StatusCode::NOT_FOUND);
    let api = app.get("/api/v1/networks").cookie(&owner).send().await;
    api.ok();
    assert_eq!(api.text, r#"{"tailscale":null}"#);
}
