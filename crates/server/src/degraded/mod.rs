//! Node B's outage detection and local monitoring. The supervisor remains
//! responsible for authorizing engine starts and draining the previous run.

pub(crate) mod detect;
mod journal;

// The mode controller will own the session and start the engine.
#[allow(dead_code)]
pub(crate) mod store;
