//! Private networks: the VPN meshes checks may reach. Owners only, since a
//! pending Tailscale login link lets whoever opens it join this server to
//! their own tailnet.

use std::net::IpAddr;

use askama::Template;
use axum::extract::State;
use axum::response::Response;
use uptimefish_api::mesh::{TailscalePeer, TailscaleState, TailscaleView};
use uptimefish_notify::Network;

use super::html;
use crate::auth::SignedIn;
use crate::error::WebError;
use crate::format;
use crate::layout::Layout;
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

#[derive(Template)]
#[template(path = "networks.html")]
struct NetworksPage {
    layout: Layout,
    /// `None` when the server is not set up to use Tailscale.
    panel: Option<Panel>,
}

#[derive(Template)]
#[template(path = "networks_panel.html")]
struct PanelFragment {
    panel: Panel,
}

/// `GET /settings/networks`.
pub(crate) async fn show(
    State(state): State<WebState>,
    user: SignedIn,
) -> Result<Response, WebError> {
    user.require_owner()?;
    html(&NetworksPage {
        layout: Layout::signed_in("Private networks", "networks", &user),
        panel: current(&state),
    })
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
