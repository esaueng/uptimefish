//! The VPN meshes checks may reach, shared by the server and the push
//! agent.
//!
//! Each watcher follows one mesh and publishes what it may reach into the
//! checks' [`Network`](uptimefish_checker::Network) as run-time ranges of
//! its own source: [`tailscale`] reads tailscaled's status over its local
//! socket, and [`twingate`] reads the kernel's routing tables. Both fail
//! closed: while the mesh is down, untagged or unreadable they add
//! nothing, and they take their ranges away when they stop.
//!
//! What a watcher last saw is kept in [`view`], for the server's dashboard
//! and API. [`twingate_key`] reads and writes a Twingate service key file.
//!
//! This crate depends on no server crate, so the agent can use it.

pub mod tailscale;
pub mod twingate;
pub mod twingate_key;
pub mod view;

/// The clock the watchers stamp what they saw with: the API's, so the
/// server passes its own.
pub use uptimefish_core::clock::{Clock, SystemClock};
