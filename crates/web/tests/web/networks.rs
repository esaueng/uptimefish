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

/// The `href` of the link labelled `label` in `html`, unescaped.
fn link_labelled(html: &str, label: &str) -> String {
    let at = html
        .find(&format!(r#"aria-label="{label}""#))
        .unwrap_or_else(|| panic!("no link labelled {label}"));
    let start = html[..at].rfind(r#"href=""#).unwrap() + r#"href=""#.len();
    let end = start + html[start..].find('"').unwrap();
    html[start..end].replace("&#38;", "&")
}

fn connected(peers: Vec<TailscalePeer>) -> TailscaleState {
    TailscaleState::Connected {
        tailnet: Some("example.github".into()),
        host_name: "uptimefish".into(),
        dns_name: "uptimefish.tail1234.ts.net.".into(),
        addresses: vec!["100.64.0.5".parse().unwrap()],
        tags: vec!["tag:uptimefish".into()],
        peers,
    }
}

#[tokio::test]
async fn each_device_links_to_a_monitor_form_filled_in_with_its_address() {
    let (app, _) = with_tailscale(
        connected(vec![TailscalePeer {
            host_name: "nas".into(),
            dns_name: "nas.tail1234.ts.net.".into(),
            addresses: vec![
                "fd7a:115c:a1e0::1".parse().unwrap(),
                "100.101.1.2".parse().unwrap(),
            ],
            online: true,
            os: "linux".into(),
        }]),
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

    let http = link_labelled(&panel.text, "Add an HTTP monitor for nas.tail1234.ts.net");
    assert_eq!(
        http,
        "/monitors/new?type=http&name=nas&url=http%3A%2F%2F100.101.1.2%2F"
    );
    let form = app.get(&http).cookie(&owner).send().await;
    form.ok();
    assert!(
        form.text.contains(r#"name="name" type="text" value="nas""#),
        "{}",
        form.text
    );
    assert!(
        form.text.contains(r#"value="http://100.101.1.2/""#),
        "{}",
        form.text
    );

    // Stable ids, so a refresh keeps keyboard focus on the link.
    assert!(panel.text.contains(r#"<a id="peer-1-http" href="#));
    assert!(panel.text.contains(r#"<a id="peer-1-tcp" href="#));

    let tcp = link_labelled(
        &panel.text,
        "Add a TCP port monitor for nas.tail1234.ts.net",
    );
    assert_eq!(tcp, "/monitors/new?type=tcp&name=nas&host=100.101.1.2");
    let form = app.get(&tcp).cookie(&owner).send().await;
    form.ok();
    assert!(
        form.text
            .contains(r#"name="host" type="text" value="100.101.1.2""#)
    );
    assert!(form.text.contains(r#"<option value="tcp" selected"#));
}

#[tokio::test]
async fn an_ipv6_only_device_gets_a_bracketed_url() {
    let (app, _) = with_tailscale(
        connected(vec![TailscalePeer {
            host_name: String::new(),
            dns_name: "printer.tail1234.ts.net.".into(),
            addresses: vec!["fd7a:115c:a1e0::9".parse().unwrap()],
            online: false,
            os: String::new(),
        }]),
        Network::listed(Vec::new()),
    )
    .await;
    let owner = app.setup().await;
    let panel = app
        .get("/settings/networks/panel")
        .cookie(&owner)
        .send()
        .await;
    let http = link_labelled(
        &panel.text,
        "Add an HTTP monitor for printer.tail1234.ts.net",
    );
    assert_eq!(
        http,
        "/monitors/new?type=http&name=printer&url=http%3A%2F%2F%5Bfd7a%3A115c%3Aa1e0%3A%3A9%5D%2F"
    );
    let tcp = link_labelled(
        &panel.text,
        "Add a TCP port monitor for printer.tail1234.ts.net",
    );
    assert_eq!(
        tcp,
        "/monitors/new?type=tcp&name=printer&host=fd7a%3A115c%3Aa1e0%3A%3A9"
    );
}

#[tokio::test]
async fn starting_values_are_escaped_and_overlong_ones_ignored() {
    let app = app().await;
    let owner = app.setup().await;
    let form = app
        .get("/monitors/new?type=http&name=%22%3E%3Cscript%3Ex%3C%2Fscript%3E&url=")
        .cookie(&owner)
        .send()
        .await;
    form.ok();
    assert!(!form.text.contains("<script>x"));
    assert!(form.text.contains(r#"value="&#34;&#62;&#60;script&#62;x"#));

    let long = "a".repeat(2049);
    let form = app
        .get(&format!("/monitors/new?type=tcp&host={long}&name=ok"))
        .cookie(&owner)
        .send()
        .await;
    form.ok();
    assert!(!form.text.contains(&long));
    assert!(form.text.contains(r#"name="name" type="text" value="ok""#));
}

#[tokio::test]
async fn viewers_cannot_open_a_filled_in_form() {
    let app = app().await;
    let owner = app.setup().await;
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;
    let form = app
        .get("/monitors/new?type=tcp&name=nas&host=100.101.1.2")
        .cookie(&viewer)
        .send()
        .await;
    assert_eq!(form.status, StatusCode::FORBIDDEN);
}
