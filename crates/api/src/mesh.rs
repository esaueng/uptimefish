//! The VPN meshes the server uses, as owners see them.
//!
//! The server watches each mesh it is set up for and publishes what it last
//! saw here; the API and dashboard only read it. A login link lets whoever
//! opens it join this server to their tailnet, so only owners see it, and it
//! is never logged.

use std::net::IpAddr;
use std::sync::{Arc, PoisonError, RwLock};

use serde::Serialize;
use tokio::sync::Notify;
use uptimefish_core::Timestamp;

/// Where Tailscale stands, as of the server's last look.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum TailscaleState {
    /// The server has not looked yet.
    Checking,
    /// The server could not read tailscaled's status.
    Unreachable,
    /// tailscaled is starting up.
    Starting,
    /// Tailscale is turned off on this node.
    Stopped,
    /// The node waits for someone to sign in. `login_url`, an https link,
    /// appears once the login has started.
    NeedsLogin { login_url: Option<String> },
    /// Signed in; an admin of the tailnet still has to approve the device.
    NeedsApproval,
    /// Connected as a person rather than as a tagged device. It could reach
    /// everything that person can, so Uptime Fish allows none of it.
    Untagged {
        tailnet: Option<String>,
        host_name: String,
    },
    /// Connected as a tagged device. Checks may reach its peers' addresses.
    Connected {
        tailnet: Option<String>,
        host_name: String,
        dns_name: String,
        addresses: Vec<IpAddr>,
        tags: Vec<String>,
        peers: Vec<TailscalePeer>,
    },
}

/// A device the node can see, as its access rules allow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TailscalePeer {
    pub host_name: String,
    pub dns_name: String,
    /// The addresses checks may reach; guarded ones are left out.
    pub addresses: Vec<IpAddr>,
    pub online: bool,
    pub os: String,
}

/// [`TailscaleState`] and when the server looked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TailscaleView {
    #[serde(flatten)]
    pub state: TailscaleState,
    pub checked_at: Option<Timestamp>,
}

/// The server's view of Tailscale, written by its watcher and read by
/// handlers.
#[derive(Debug)]
pub struct Tailscale {
    view: RwLock<TailscaleView>,
    look: Notify,
}

impl Tailscale {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            view: RwLock::new(TailscaleView {
                state: TailscaleState::Checking,
                checked_at: None,
            }),
            look: Notify::new(),
        })
    }

    /// What the watcher last saw.
    pub fn view(&self) -> TailscaleView {
        self.view
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Replaces the view; for the watcher.
    pub fn set(&self, view: TailscaleView) {
        *self.view.write().unwrap_or_else(PoisonError::into_inner) = view;
    }

    /// Asks the watcher to look again soon, as when an owner opens the
    /// page and may be signing in.
    pub fn look_now(&self) {
        self.look.notify_one();
    }

    /// Resolves after [`look_now`](Self::look_now); for the watcher.
    pub async fn look_requested(&self) {
        self.look.notified().await;
    }
}
