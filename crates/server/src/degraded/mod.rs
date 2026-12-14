//! Node B's outage detection and local monitoring. The supervisor remains
//! responsible for authorizing engine starts and draining the previous run.

pub(crate) mod detect;
mod journal;
pub(crate) mod replay;

pub(crate) mod activation;
pub(crate) mod recovery;
pub(crate) mod store;
