//! Node B's observations during primary outages. This module never grants
//! permission to run an engine or changes the witness state.

pub(crate) mod detect;

// The supervisor will start the journal only once the standby store is wired.
#[allow(dead_code)]
mod journal;
