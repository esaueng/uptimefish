//! Applying an observation to a monitor's state, and the incident it opens
//! or resolves.
//!
//! The state in memory only advances once storage has committed the write
//! that goes with it. A failed write leaves the previous state, so the next
//! result repeats the transition and retries the write. See the crate docs
//! for the crash-consistency argument.

use uptimeworker_core::{Incident, MonitorState, Outcome, Timestamp, Transition};
use uptimeworker_storage::{ConflictKind, MonitorRecord, StorageError};

use crate::alert::{Alert, AlertKind};
use crate::store::Store;

/// Applies `outcome`, observed at `at`, to `state` and persists the change.
/// Returns the alert to send, if any.
pub(crate) async fn observe(
    store: &dyn Store,
    record: &MonitorRecord,
    state: &mut MonitorState,
    outcome: &Outcome,
    at: Timestamp,
) -> Option<Alert> {
    let monitor = &record.monitor;
    let mut next = *state;
    let transition = next.observe(outcome, at, monitor.failure_threshold);
    match transition {
        None => {
            if next != *state
                && let Err(error) = store.save_state(monitor.id, &next).await
            {
                // Later writes carry the same counters, so keep going.
                tracing::warn!(%error, "could not save the monitor state");
            }
            *state = next;
            None
        }
        Some(Transition::Down { at, cause }) => {
            let incident = Incident {
                monitor: monitor.id,
                started_at: at,
                resolved_at: None,
                cause,
            };
            match store.open_incident(&incident, &next).await {
                Ok(opened) => {
                    *state = next;
                    tracing::info!(incident = %opened.id, cause = %cause, "monitor down");
                    Some(Alert::new(
                        record,
                        Some(opened.id),
                        AlertKind::Down {
                            cause,
                            started_at: at,
                        },
                    ))
                }
                Err(StorageError::Conflict(ConflictKind::OpenIncident)) => {
                    // An incident is already open, so this outage was already
                    // reported. Adopt it without a second alert.
                    match store.save_state(monitor.id, &next).await {
                        Ok(()) => {
                            *state = next;
                            tracing::info!("monitor down; incident already open");
                        }
                        Err(error) => {
                            tracing::warn!(%error, "could not save the monitor state");
                        }
                    }
                    None
                }
                Err(error) => {
                    tracing::error!(%error, "could not open an incident; will retry");
                    None
                }
            }
        }
        Some(Transition::Recovered { at, down_since }) => {
            match store.resolve_incident(monitor.id, at, &next).await {
                Ok(resolved) => {
                    *state = next;
                    let started_at = resolved.map_or(down_since, |r| r.incident.started_at);
                    match &resolved {
                        Some(r) => tracing::info!(incident = %r.id, "monitor recovered"),
                        None => tracing::warn!("monitor recovered with no open incident"),
                    }
                    Some(Alert::new(
                        record,
                        resolved.map(|r| r.id),
                        AlertKind::Recovered {
                            started_at,
                            resolved_at: at,
                        },
                    ))
                }
                Err(error) => {
                    tracing::error!(%error, "could not resolve the incident; will retry");
                    None
                }
            }
        }
    }
}
