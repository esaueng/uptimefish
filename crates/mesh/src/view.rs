//! The VPN meshes the server uses, as owners see them.
//!
//! The server watches each mesh it is set up for and publishes what it last
//! saw here; the API and dashboard only read it. A login link lets whoever
//! opens it join this server to their tailnet, so only owners see it, and it
//! is never logged. Twingate's service key is a secret too: only its
//! network name and key id are ever shown (see [`crate::twingate_key`]).

use std::net::IpAddr;
use std::path::{Path, PathBuf};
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

/// Whether Twingate's network interface carries routes, as of the server's
/// last look.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TwingateState {
    /// The server has not looked yet.
    Checking,
    /// The interface has routes: checks may reach the private ranges they
    /// lead to.
    Connected,
    /// No interface, or one with no routes. Checks reach none of Twingate.
    NotConnected,
    /// The server cannot read routes on this system (only Linux is
    /// supported), so it allows nothing of Twingate.
    Unsupported,
}

/// The parts of a Twingate service key that are not secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TwingateKey {
    /// The Twingate network, such as `example` for example.twingate.com.
    pub network: String,
    pub key_id: String,
}

/// What the server last saw of Twingate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TwingateView {
    pub state: TwingateState,
    /// The network interface whose routes are followed, such as `sdwan0`.
    pub interface: String,
    /// The ranges checks may reach through Twingate.
    pub ranges: Vec<String>,
    /// Whether a non-empty key file is in place.
    pub key_present: bool,
    /// The key's network and id, when the file holds a valid key.
    pub key: Option<TwingateKey>,
    /// Whether owners may upload a key here (`checks.twingate_key_path`).
    pub key_upload: bool,
    pub checked_at: Option<Timestamp>,
}

/// The server's view of Twingate, written by its watcher and read by
/// handlers, and where owners' uploaded service keys go.
#[derive(Debug)]
pub struct Twingate {
    view: RwLock<TwingateView>,
    look: Notify,
    key_path: Option<PathBuf>,
    /// Serializes key changes, so two owners' uploads cannot interleave.
    key_change: tokio::sync::Mutex<()>,
}

impl Twingate {
    /// Follows `interface`'s routes, with uploaded keys going to
    /// `key_path` if set.
    pub fn new(interface: String, key_path: Option<PathBuf>) -> Arc<Self> {
        Arc::new(Self {
            view: RwLock::new(TwingateView {
                state: TwingateState::Checking,
                interface,
                ranges: Vec::new(),
                key_present: false,
                key: None,
                key_upload: key_path.is_some(),
                checked_at: None,
            }),
            look: Notify::new(),
            key_path,
            key_change: tokio::sync::Mutex::new(()),
        })
    }

    /// What the watcher last saw.
    pub fn view(&self) -> TwingateView {
        self.view
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Replaces the view; for the watcher.
    pub fn set(&self, view: TwingateView) {
        *self.view.write().unwrap_or_else(PoisonError::into_inner) = view;
    }

    /// Where uploaded service keys go, if owners may upload one.
    pub fn key_path(&self) -> Option<&Path> {
        self.key_path.as_deref()
    }

    /// Replaces the key file with `key`, after checking it is a service
    /// key, and shows its details at once.
    pub async fn upload_key(
        &self,
        key: Vec<u8>,
    ) -> Result<TwingateKey, crate::twingate_key::KeyError> {
        use crate::twingate_key::{KeyError, validate, write};
        let path = self.key_path.clone().ok_or(KeyError::NotEnabled)?;
        let summary = validate(&key)?;
        let _change = self.key_change.lock().await;
        tokio::task::spawn_blocking(move || write(&path, &key))
            .await
            .map_err(|_| KeyError::Write)?
            .map_err(|error| {
                tracing::error!(%error, "twingate: could not write the service key");
                KeyError::Write
            })?;
        self.show_key(true, Some(summary.clone()));
        Ok(summary)
    }

    /// Empties the key file. It stays in place, as an empty file, so a
    /// container that mounts it can still start; Twingate refuses to run
    /// with it until a new key is uploaded.
    pub async fn remove_key(&self) -> Result<(), crate::twingate_key::KeyError> {
        use crate::twingate_key::{KeyError, write};
        let path = self.key_path.clone().ok_or(KeyError::NotEnabled)?;
        let _change = self.key_change.lock().await;
        tokio::task::spawn_blocking(move || write(&path, b""))
            .await
            .map_err(|_| KeyError::Write)?
            .map_err(|error| {
                tracing::error!(%error, "twingate: could not remove the service key");
                KeyError::Write
            })?;
        self.show_key(false, None);
        Ok(())
    }

    fn show_key(&self, present: bool, key: Option<TwingateKey>) {
        let mut view = self.view.write().unwrap_or_else(PoisonError::into_inner);
        view.key_present = present;
        view.key = key;
    }

    /// Asks the watcher to look again soon, as when an owner opens the
    /// page and may be connecting.
    pub fn look_now(&self) {
        self.look.notify_one();
    }

    /// Resolves after [`look_now`](Self::look_now); for the watcher.
    pub async fn look_requested(&self) {
        self.look.notified().await;
    }
}
