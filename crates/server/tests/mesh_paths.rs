//! The mesh watchers moved to `uptimefish-mesh`, but their old paths here
//! and in the API still work, and take the API's clock as before: code
//! that passed `uptimefish_api::SystemClock` or any
//! `Arc<dyn uptimefish_api::Clock>` to them still compiles.

use std::path::PathBuf;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;
use uptimefish_api::mesh::{Tailscale, Twingate};
use uptimefish_api::{Clock, ManualClock, SystemClock};
use uptimefish_checker::Network;
use uptimefish_core::Timestamp;

#[test]
fn the_watchers_take_the_apis_clock_at_their_old_paths() {
    let network = Network::listed(Vec::new());
    let shutdown = CancellationToken::new();
    // Built, not run: this checks the signatures. Each watcher takes both
    // the API's own clock and any clock behind the trait.
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(Timestamp::from_unix_millis(0)));
    let tailscale = uptimefish_server::tailscale::watch(
        PathBuf::from("/var/run/tailscale/tailscaled.sock"),
        network.clone(),
        Tailscale::new(),
        clock.clone(),
        shutdown.clone(),
    );
    let system = uptimefish_server::tailscale::watch(
        PathBuf::from("/var/run/tailscale/tailscaled.sock"),
        network.clone(),
        Tailscale::new(),
        Arc::new(SystemClock),
        shutdown.clone(),
    );
    let twingate_system = uptimefish_server::twingate::watch(
        uptimefish_server::twingate::Tables::default(),
        network.clone(),
        Twingate::new("sdwan0".into(), None),
        Arc::new(SystemClock),
        shutdown.clone(),
    );
    drop((system, twingate_system));
    let twingate = uptimefish_server::twingate::watch(
        uptimefish_server::twingate::Tables::default(),
        network,
        Twingate::new("sdwan0".into(), None),
        clock.clone(),
        shutdown,
    );
    drop((tailscale, twingate));
    // One trait, wherever it is named from.
    let _: Arc<dyn uptimefish_mesh::Clock> = clock;
    let _: Arc<dyn uptimefish_core::clock::Clock> = Arc::new(uptimefish_mesh::SystemClock);
    let _ = uptimefish_api::twingate_key::MAX_KEY_BYTES;
}
