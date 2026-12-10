//! The VPN meshes the agent follows, when its configuration names them.
//!
//! Each runs the server's own watcher, which adds what the mesh allows to
//! the agent's network as run-time ranges of its own source, on top of
//! public addresses and `allow_cidrs`. A watcher adds nothing while its
//! mesh is down, untagged or unreadable, and takes its ranges away when it
//! stops, so the agent fails closed.

use std::sync::Arc;

use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uptimefish_checker::Network;
use uptimefish_mesh::twingate::Tables;
use uptimefish_mesh::view::{Tailscale, Twingate};
use uptimefish_mesh::{SystemClock, tailscale, twingate};

use crate::config::Config;

/// The running watchers.
pub(crate) struct Meshes {
    tasks: Vec<JoinHandle<()>>,
}

impl Meshes {
    /// Starts a watcher for each mesh `config` names, reading Twingate's
    /// routes from `tables`. They run until `shutdown`.
    pub(crate) fn start(config: &Config, tables: Tables, shutdown: &CancellationToken) -> Self {
        let mut tasks = Vec::new();
        if let Some(socket) = &config.tailscale_socket {
            tracing::info!(socket = %socket.display(), "following tailscale");
            tasks.push(guard(
                tailscale::SOURCE,
                config.network.clone(),
                tokio::spawn(tailscale::watch(
                    socket.clone(),
                    config.network.clone(),
                    Tailscale::new(),
                    Arc::new(SystemClock),
                    shutdown.clone(),
                )),
            ));
        }
        if let Some(interface) = &config.twingate_interface {
            tracing::info!(%interface, "following twingate's routes");
            tasks.push(guard(
                twingate::SOURCE,
                config.network.clone(),
                tokio::spawn(twingate::watch(
                    tables,
                    config.network.clone(),
                    // No key path: the Twingate client reads its service
                    // key itself, and the agent never handles it.
                    Twingate::new(interface.clone(), None),
                    Arc::new(SystemClock),
                    shutdown.clone(),
                )),
            ));
        }
        Self { tasks }
    }

    /// Waits for every watcher to stop. Each has taken its ranges away.
    pub(crate) async fn stopped(self) {
        for task in self.tasks {
            let _ = task.await;
        }
    }
}

/// Waits for `watcher`, then takes `source`'s ranges away, so a watcher
/// that panics closes its mesh rather than leaving its last ranges open.
fn guard(source: &'static str, network: Network, watcher: JoinHandle<()>) -> JoinHandle<()> {
    tokio::spawn(async move {
        if let Err(error) = watcher.await {
            tracing::error!(%error, source, "a mesh watcher failed; its ranges are closed");
        }
        network.set_extra_for(source, Vec::new());
    })
}
