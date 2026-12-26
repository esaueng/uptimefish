//! Private networks: the VPN meshes checks may reach. Owners only, since a
//! pending Tailscale login link lets whoever opens it join this server to
//! their own tailnet, and a Twingate service key lets whoever holds it
//! connect as its service account. The key is uploaded here and written to
//! its file; it is never shown again, logged or stored in the database.

use std::net::IpAddr;

use askama::Template;
use axum::extract::{Multipart, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use uptimefish_api::mesh::{
    TailscalePeer, TailscaleState, TailscaleView, Twingate, TwingateState, TwingateView,
};
use uptimefish_api::twingate_key::{KeyError, MAX_KEY_BYTES};
use uptimefish_notify::Network;

use super::{Confirm, html, html_with};
use crate::auth::{SignedIn, see_other};
use crate::error::WebError;
use crate::format;
use crate::forms::FieldErrors;
use crate::layout::Layout;
use crate::notice::Notice;
use crate::state::WebState;

/// What the Tailscale card shows, ready for the template.
pub(crate) struct Panel {
    /// The state, as `TailscaleState` names it in the API.
    pub kind: &'static str,
    pub login_url: Option<String>,
    pub tailnet: String,
    pub host_name: String,
    pub addresses: String,
    pub tags: String,
    pub peers: Vec<PeerRow>,
    pub checked: String,
    /// The htmx trigger that refreshes the card: often while someone may be
    /// signing in, rarely once settled.
    pub poll: &'static str,
    /// Checks may reach any address anyway, so Tailscale adds nothing.
    pub network_any: bool,
}

pub(crate) struct PeerRow {
    pub name: String,
    pub addresses: String,
    pub online: bool,
    pub os: String,
    /// New-monitor links for the device, filled in with its address.
    pub monitor_links: Option<MonitorLinks>,
}

pub(crate) struct MonitorLinks {
    pub http: String,
    pub tcp: String,
}

impl MonitorLinks {
    /// Links that start an HTTP and a TCP monitor for `peer`, by address,
    /// since MagicDNS names resolve only where the resolver is Tailscale's.
    /// IPv4 is preferred, as the shorter and more familiar address.
    fn for_peer(peer: &TailscalePeer) -> Option<Self> {
        let address = peer
            .addresses
            .iter()
            .find(|address| address.is_ipv4())
            .or_else(|| peer.addresses.first())?;
        let name = if peer.host_name.is_empty() {
            peer.dns_name.split('.').next().unwrap_or_default()
        } else {
            &peer.host_name
        };
        let url = match address {
            IpAddr::V4(v4) => format!("http://{v4}/"),
            IpAddr::V6(v6) => format!("http://[{v6}]/"),
        };
        let link = |pairs: &[(&str, &str)]| {
            let query = url::form_urlencoded::Serializer::new(String::new())
                .extend_pairs(pairs)
                .finish();
            format!("/monitors/new?{query}")
        };
        let host = address.to_string();
        Some(Self {
            http: link(&[("type", "http"), ("name", name), ("url", &url)]),
            tcp: link(&[("type", "tcp"), ("name", name), ("host", &host)]),
        })
    }
}

/// What the Twingate card shows, ready for the template.
pub(crate) struct TwingatePanel {
    /// The state, as `TwingateState` names it in the API.
    pub kind: &'static str,
    pub interface: String,
    pub ranges: Vec<String>,
    pub key_present: bool,
    /// The key's network and id, when its file holds a valid key.
    pub key: Option<(String, String)>,
    pub checked: String,
    /// Often while waiting for the client to connect, less once connected.
    pub poll: &'static str,
    /// Checks may reach any address anyway, so Twingate adds nothing.
    pub network_any: bool,
}

#[derive(Template)]
#[template(path = "networks.html")]
struct NetworksPage {
    layout: Layout,
    /// `None` when the server is not set up to use Tailscale.
    panel: Option<Panel>,
    /// `None` when the server is not set up to use Twingate.
    twingate: Option<TwingatePanel>,
    /// Whether owners may upload a Twingate service key here.
    key_upload: bool,
    /// A key just uploaded: its network and id.
    uploaded: Option<(String, String)>,
    errors: FieldErrors,
}

#[derive(Template)]
#[template(path = "networks_panel.html")]
struct PanelFragment {
    panel: Panel,
}

#[derive(Template)]
#[template(path = "networks_twingate.html")]
struct TwingateFragment {
    twingate: TwingatePanel,
}

fn page(
    state: &WebState,
    user: &SignedIn,
    uploaded: Option<(String, String)>,
    errors: FieldErrors,
) -> NetworksPage {
    let twingate = state.api().twingate();
    NetworksPage {
        layout: Layout::signed_in("Private networks", "networks", user),
        panel: current(state),
        key_upload: twingate.is_some_and(|twingate| twingate.key_path().is_some()),
        twingate: twingate_card(state),
        uploaded,
        errors,
    }
}

/// `GET /settings/networks`.
pub(crate) async fn show(
    State(state): State<WebState>,
    user: SignedIn,
) -> Result<Response, WebError> {
    user.require_owner()?;
    html(&page(&state, &user, None, FieldErrors::default()))
}

/// `GET /settings/networks/twingate`: the Twingate card, polled.
pub(crate) async fn twingate_panel(
    State(state): State<WebState>,
    user: SignedIn,
) -> Result<Response, WebError> {
    user.require_owner()?;
    let twingate = twingate_card(&state).ok_or_else(WebError::not_found)?;
    html(&TwingateFragment { twingate })
}

/// The server's Twingate, if it takes uploaded keys.
fn key_taker(state: &WebState) -> Result<&std::sync::Arc<Twingate>, WebError> {
    state
        .api()
        .twingate()
        .filter(|twingate| twingate.key_path().is_some())
        .ok_or_else(WebError::not_found)
}

/// `POST /settings/networks/twingate/key`: writes an uploaded service key
/// to its file. The key is checked first and never echoed back.
pub(crate) async fn upload_key(
    State(state): State<WebState>,
    user: SignedIn,
    mut form: Multipart,
) -> Result<Response, WebError> {
    user.require_owner()?;
    let twingate = key_taker(&state)?;
    let refused = |state: &WebState, message: String| {
        let errors = {
            let mut errors = FieldErrors::default();
            errors.add("key", message);
            errors
        };
        html_with(
            StatusCode::UNPROCESSABLE_ENTITY,
            &page(state, &user, None, errors),
        )
    };
    let mut key = None;
    loop {
        let field = match form.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(_) => {
                return refused(&state, "The upload could not be read. Try again.".into());
            }
        };
        if field.name() != Some("key") {
            continue;
        }
        let mut bytes = Vec::new();
        let mut field = field;
        loop {
            match field.chunk().await {
                Ok(Some(chunk)) => {
                    if bytes.len() + chunk.len() > MAX_KEY_BYTES {
                        return refused(&state, sentence(&KeyError::TooLarge));
                    }
                    bytes.extend_from_slice(&chunk);
                }
                Ok(None) => break,
                Err(_) => {
                    return refused(&state, "The upload could not be read. Try again.".into());
                }
            }
        }
        key = Some(bytes);
    }
    match twingate.upload_key(key.unwrap_or_default()).await {
        Ok(key) => {
            twingate.look_now();
            tracing::info!(
                user = user.user.id.get(),
                "twingate: an owner uploaded a service key"
            );
            html(&page(
                &state,
                &user,
                Some((key.network, key.key_id)),
                FieldErrors::default(),
            ))
        }
        Err(error) => refused(&state, sentence(&error)),
    }
}

/// `GET /settings/networks/twingate/key/remove`.
pub(crate) async fn confirm_remove_key(
    State(state): State<WebState>,
    user: SignedIn,
) -> Result<Response, WebError> {
    user.require_owner()?;
    key_taker(&state)?;
    html(&Confirm {
        layout: Layout::signed_in("Remove the Twingate key?", "networks", &user),
        message: "Uptime Fish empties the key file. The Twingate client keeps its \
                  connection until it restarts, then cannot connect again until a \
                  new key is uploaded. To disconnect at once, also revoke the key \
                  in the Twingate Admin Console."
            .to_owned(),
        action: "/settings/networks/twingate/key/remove".to_owned(),
        button: "Remove key",
        cancel: "/settings/networks".to_owned(),
    })
}

/// `POST /settings/networks/twingate/key/remove`.
pub(crate) async fn remove_key(
    State(state): State<WebState>,
    user: SignedIn,
    headers: HeaderMap,
) -> Result<Response, WebError> {
    user.require_owner()?;
    let twingate = key_taker(&state)?;
    if let Err(error) = twingate.remove_key().await {
        let mut errors = FieldErrors::default();
        errors.add("key", sentence(&error));
        return html_with(
            StatusCode::INTERNAL_SERVER_ERROR,
            &page(&state, &user, None, errors),
        );
    }
    twingate.look_now();
    tracing::info!(
        user = user.user.id.get(),
        "twingate: an owner removed the service key"
    );
    Ok(Notice::good("Key removed.").waiting(&state, see_other(&headers, "/settings/networks")))
}

/// A key error as a sentence for the form.
fn sentence(error: &KeyError) -> String {
    crate::error::sentence(&error.to_string())
}

/// The Twingate card for what the server last saw, and a request to look
/// again.
fn twingate_card(state: &WebState) -> Option<TwingatePanel> {
    let api = state.api();
    let twingate = api.twingate()?;
    twingate.look_now();
    let network_any = matches!(api.config().network, Network::Any);
    Some(twingate_view(twingate.view(), api.now(), network_any))
}

fn twingate_view(
    view: TwingateView,
    now: uptimefish_core::Timestamp,
    network_any: bool,
) -> TwingatePanel {
    let (kind, poll) = match view.state {
        TwingateState::Checking => ("checking", "every 5s"),
        TwingateState::Connected => ("connected", "every 15s"),
        TwingateState::NotConnected => ("not_connected", "every 5s"),
        TwingateState::Unsupported => ("unsupported", "every 60s"),
    };
    TwingatePanel {
        kind,
        interface: view.interface,
        ranges: view.ranges,
        key_present: view.key_present,
        key: view.key.map(|key| (key.network, key.key_id)),
        checked: view
            .checked_at
            .map(|at| format::ago_words(now, at))
            .unwrap_or_default(),
        poll,
        network_any,
    }
}

/// `GET /settings/networks/panel`: the Tailscale card, polled.
pub(crate) async fn panel(
    State(state): State<WebState>,
    user: SignedIn,
) -> Result<Response, WebError> {
    user.require_owner()?;
    let panel = current(&state).ok_or_else(WebError::not_found)?;
    html(&PanelFragment { panel })
}

/// The card for what the server last saw, and a request to look again.
fn current(state: &WebState) -> Option<Panel> {
    let api = state.api();
    let tailscale = api.tailscale()?;
    tailscale.look_now();
    let network_any = matches!(api.config().network, Network::Any);
    Some(card(tailscale.view(), api.now(), network_any))
}

fn card(view: TailscaleView, now: uptimefish_core::Timestamp, network_any: bool) -> Panel {
    let checked = view
        .checked_at
        .map(|at| format::ago_words(now, at))
        .unwrap_or_default();
    let mut panel = Panel {
        kind: "checking",
        login_url: None,
        tailnet: String::new(),
        host_name: String::new(),
        addresses: String::new(),
        tags: String::new(),
        peers: Vec::new(),
        checked,
        poll: "every 5s",
        network_any,
    };
    match view.state {
        TailscaleState::Checking => {}
        TailscaleState::Unreachable => panel.kind = "unreachable",
        TailscaleState::Starting => panel.kind = "starting",
        TailscaleState::Stopped => panel.kind = "stopped",
        TailscaleState::NeedsLogin { login_url } => {
            panel.kind = "needs_login";
            panel.login_url = login_url;
        }
        TailscaleState::NeedsApproval => panel.kind = "needs_approval",
        TailscaleState::Untagged { tailnet, host_name } => {
            panel.kind = "untagged";
            panel.tailnet = tailnet.unwrap_or_default();
            panel.host_name = host_name;
            panel.poll = "every 30s";
        }
        TailscaleState::Connected {
            tailnet,
            host_name,
            addresses,
            tags,
            peers,
            ..
        } => {
            panel.kind = "connected";
            panel.tailnet = tailnet.unwrap_or_default();
            panel.host_name = host_name;
            panel.addresses = join(&addresses);
            panel.tags = tags.join(", ");
            panel.peers = peers
                .into_iter()
                .map(|peer| PeerRow {
                    monitor_links: MonitorLinks::for_peer(&peer),
                    name: if peer.dns_name.is_empty() {
                        peer.host_name
                    } else {
                        peer.dns_name.trim_end_matches('.').to_owned()
                    },
                    addresses: join(&peer.addresses),
                    online: peer.online,
                    os: peer.os,
                })
                .collect();
            panel.poll = "every 30s";
        }
    }
    panel
}

fn join(addresses: &[IpAddr]) -> String {
    addresses
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}
