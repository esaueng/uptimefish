//! The private networks page: owners only, and it shows what the server
//! last saw of Tailscale and Twingate, and takes Twingate's service key.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::http::StatusCode;
use uptimefish_api::mesh::{
    Tailscale, TailscalePeer, TailscaleState, TailscaleView, Twingate, TwingateKey, TwingateState,
    TwingateView,
};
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
        r#"<a class="button primary" id="tailscale-connect" href="https://login.tailscale.com/a/abc123" target="_blank" rel="noopener noreferrer">Connect Tailscale</a>"#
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
    assert_eq!(api.text, r#"{"tailscale":null,"twingate":null}"#);
    assert!(page.text.contains("not set up to use Twingate"));
    for path in [
        "/settings/networks/twingate",
        "/settings/networks/twingate/key/remove",
    ] {
        let response = app.get(path).cookie(&owner).send().await;
        assert_eq!(response.status, StatusCode::NOT_FOUND, "{path}");
    }
}

/// A made-up key in the service key format. Not a real key.
const KEY: &str = r#"{"version":"1","network":"example.twingate.com","service_account_id":"c2EtaWQ","private_key":"-----BEGIN PRIVATE KEY-----\nnot-a-real-secret\n-----END PRIVATE KEY-----","key_id":"a2V5LWlk","expires_at":"2027-01-01T00:00:00+00:00","login_path":"/api/v4/headless/login"}"#;

const BOUNDARY: &str = "----uptimefish-test-boundary";

/// A multipart body with one file field.
fn upload(name: &str, contents: &[u8]) -> Vec<u8> {
    let mut body = format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"service_key.json\"\r\nContent-Type: application/json\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(contents);
    body.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
    body
}

fn multipart() -> String {
    format!("multipart/form-data; boundary={BOUNDARY}")
}

async fn with_twingate(
    view: TwingateView,
    key_path: Option<PathBuf>,
) -> (crate::harness::App, Arc<Twingate>) {
    let twingate = Twingate::new("sdwan0".into(), key_path);
    twingate.set(view);
    let shared = twingate.clone();
    let app = app_with_state(
        |config| config.network = Network::listed(Vec::new()),
        move |state| state.with_twingate(shared),
    )
    .await;
    (app, twingate)
}

fn twingate_view(state: TwingateState, ranges: &[&str], key_upload: bool) -> TwingateView {
    TwingateView {
        state,
        interface: "sdwan0".into(),
        ranges: ranges.iter().map(|range| (*range).to_owned()).collect(),
        key_present: false,
        key: None,
        key_upload,
        checked_at: Some(Timestamp::from_unix_millis(0)),
    }
}

#[tokio::test]
async fn twingate_shows_its_ranges_and_never_a_secret() {
    let dir = tempfile::tempdir().unwrap();
    let mut view = twingate_view(TwingateState::Connected, &["100.96.0.0/12"], true);
    view.key_present = true;
    view.key = Some(TwingateKey {
        network: "example.twingate.com".into(),
        key_id: "a2V5LWlk".into(),
    });
    let (app, _) = with_twingate(view, Some(dir.path().join("service_key.json"))).await;
    let owner = app.setup().await;
    let page = app.get("/settings/networks").cookie(&owner).send().await;
    page.ok();
    assert!(page.text.contains("Connected through <code>sdwan0</code>"));
    assert!(page.text.contains("<code>100.96.0.0/12</code>"));
    assert!(
        page.text
            .contains("<strong>example.twingate.com</strong>, key a2V5LWlk")
    );
    assert!(
        page.text
            .contains(r#"hx-get="/settings/networks/twingate""#)
    );
    assert!(page.text.contains(r#"hx-trigger="every 15s""#));
    assert!(page.text.contains("Remove key"));
    // Tailscale is not set up on this server.
    assert!(page.text.contains("not set up to use Tailscale"));

    let api = app.get("/api/v1/networks").cookie(&owner).send().await;
    api.ok();
    let json: serde_json::Value = serde_json::from_str(&api.text).unwrap();
    assert_eq!(json["tailscale"], serde_json::Value::Null);
    let twingate = &json["twingate"];
    assert_eq!(twingate["state"], "connected");
    assert_eq!(twingate["interface"], "sdwan0");
    assert_eq!(twingate["ranges"], serde_json::json!(["100.96.0.0/12"]));
    assert_eq!(twingate["key_present"], true);
    assert_eq!(twingate["key"]["key_id"], "a2V5LWlk");
    assert_eq!(twingate["key_upload"], true);
    assert!(!twingate["checked_at"].is_null());
    assert!(!api.text.contains("private_key"));
}

#[tokio::test]
async fn an_owner_uploads_a_key_that_is_written_but_never_shown() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("service_key.json");
    std::fs::write(&path, b"").unwrap();
    let (app, twingate) = with_twingate(
        twingate_view(TwingateState::NotConnected, &[], true),
        Some(path.clone()),
    )
    .await;
    let owner = app.setup().await;
    let page = app.get("/settings/networks").cookie(&owner).send().await;
    page.ok();
    assert!(page.text.contains("Not connected"));
    assert!(page.text.contains("Generate Key"));
    assert!(page.text.contains(r#"enctype="multipart/form-data""#));
    assert!(!page.text.contains("Remove key"));

    let response = app
        .post("/settings/networks/twingate/key")
        .cookie(&owner)
        .body(&multipart(), upload("key", KEY.as_bytes()))
        .send()
        .await;
    response.ok();
    assert!(
        response
            .text
            .contains("Key uploaded for <strong>example.twingate.com</strong>")
    );
    assert!(!response.text.contains("not-a-real-secret"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), KEY);
    assert_private(&path);
    let view = twingate.view();
    assert!(view.key_present);
    assert_eq!(view.key.unwrap().key_id, "a2V5LWlk");
    let api = app.get("/api/v1/networks").cookie(&owner).send().await;
    assert!(!api.text.contains("not-a-real-secret"), "{}", api.text);

    // Not a key: refused, and the key in place stays.
    for (body, message) in [
        (
            upload("key", b"{\"network\": \"x\"}"),
            "has no version field",
        ),
        (upload("key", b""), "Choose the service key file"),
        (
            upload("other", KEY.as_bytes()),
            "Choose the service key file",
        ),
        (
            upload("key", &vec![b' '; 20_000]),
            "larger than a service key",
        ),
    ] {
        let response = app
            .post("/settings/networks/twingate/key")
            .cookie(&owner)
            .body(&multipart(), body)
            .send()
            .await;
        assert_eq!(
            response.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{message}"
        );
        assert!(
            response.text.contains(message),
            "{message}: {}",
            response.text
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), KEY);
    }

    // Removing it empties the file, which stays for a container's mount.
    let confirm = app
        .get("/settings/networks/twingate/key/remove")
        .cookie(&owner)
        .send()
        .await;
    confirm.ok();
    assert!(confirm.text.contains("revoke the key"));
    let removed = app
        .post("/settings/networks/twingate/key/remove")
        .cookie(&owner)
        .send()
        .await;
    assert_eq!(removed.status, StatusCode::NO_CONTENT);
    assert_eq!(removed.header("hx-redirect"), Some("/settings/networks"));
    assert_eq!(std::fs::read(&path).unwrap(), b"");
    assert!(!twingate.view().key_present);
}

#[cfg(unix)]
fn assert_private(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[cfg(not(unix))]
fn assert_private(_path: &Path) {}

#[tokio::test]
async fn only_owners_may_change_the_key_and_only_with_the_csrf_header() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("service_key.json");
    std::fs::write(&path, b"").unwrap();
    let (app, _) = with_twingate(
        twingate_view(TwingateState::NotConnected, &[], true),
        Some(path.clone()),
    )
    .await;
    let owner = app.setup().await;
    let admin = app.user(&owner, "admin@example.com", "admin").await;
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;
    for session in [&admin, &viewer] {
        for path in [
            "/settings/networks/twingate",
            "/settings/networks/twingate/key/remove",
        ] {
            let response = app.get(path).cookie(session).send().await;
            assert_eq!(response.status, StatusCode::FORBIDDEN, "{path}");
        }
        let response = app
            .post("/settings/networks/twingate/key")
            .cookie(session)
            .body(&multipart(), upload("key", KEY.as_bytes()))
            .send()
            .await;
        assert_eq!(response.status, StatusCode::FORBIDDEN);
        let response = app
            .post("/settings/networks/twingate/key/remove")
            .cookie(session)
            .send()
            .await;
        assert_eq!(response.status, StatusCode::FORBIDDEN);
    }
    // A plain form post, without htmx's header, fails the CSRF check.
    let response = app
        .post("/settings/networks/twingate/key")
        .cookie(&owner)
        .body(&multipart(), upload("key", KEY.as_bytes()))
        .plain()
        .send()
        .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
    assert_eq!(std::fs::read(&path).unwrap(), b"");
}

#[tokio::test]
async fn without_a_key_path_there_is_no_upload() {
    let (app, _) =
        with_twingate(twingate_view(TwingateState::NotConnected, &[], false), None).await;
    let owner = app.setup().await;
    let page = app.get("/settings/networks").cookie(&owner).send().await;
    page.ok();
    assert!(page.text.contains("Not connected"));
    assert!(!page.text.contains("multipart/form-data"));
    let response = app
        .post("/settings/networks/twingate/key")
        .cookie(&owner)
        .body(&multipart(), upload("key", KEY.as_bytes()))
        .send()
        .await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);
    let panel = app
        .get("/settings/networks/twingate")
        .cookie(&owner)
        .send()
        .await;
    panel.ok();
    assert!(panel.text.contains(r#"hx-trigger="every 5s""#));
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
    assert!(form.text.contains(r#"name="type" value="tcp" checked>"#));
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
