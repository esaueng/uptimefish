//! Applying an observation to a monitor's state, storing it, and the
//! incident it opens or resolves.
//!
//! The state in memory only advances once storage has committed the write
//! that goes with it. A failed write leaves the previous state, so the next
//! result repeats the change and retries the write. See the crate docs for
//! the crash-consistency argument.
//!
//! A check result is stored only together with, or after, the state that
//! counts it:
//!
//! - Without a transition, the result and the state it led to are one write,
//!   [`Store::record_observation`]. Every failure changes the state (its
//!   count and time), so every heartbeat miss goes this way. A passing
//!   result that leaves the state as it was is appended on its own, since
//!   there is nothing to keep in step.
//! - A transition writes the incident and the state in one transaction,
//!   with the alert it raises in the alert outbox, and the result is
//!   appended once that commits, after its alert is handed off, so a slow
//!   or stuck append never holds back the alert.
//!
//! A transition whose write committed but whose reply was lost is retried
//! by the next result, and finds its own work done: the down finds the
//! incident open and adopts it, and the recovery finds none open. Neither
//! writes a second outbox row or sends a second alert; the row the first
//! write committed is still owed, and stays in the outbox for an engine
//! that takes it over. A recovery written without the outbox, as by an
//! engine with no sender or of the release before, whose reply was lost,
//! sent nothing and left no row: the next recovery written with the
//! outbox finds its incident, resolved during this outage, without a row,
//! writes that row and sends it (see `Storage::resolve_incident`).
//!
//! So the saved state always counts every stored failure, and loading a
//! monitor can trust it alone.

use uptimefish_core::{
    CheckResult, Incident, MonitorId, MonitorState, Outcome, Timestamp, Transition,
};
use uptimefish_storage::{ConflictKind, MonitorRecord, NewOutbox, OutboxId, Result, StorageError};

use crate::alert::{Alert, AlertKind};
use crate::outbox::{OutboxHold, Raiser};
use crate::store::Store;

/// What applying one observation leaves for the caller to do.
pub(crate) struct Applied {
    /// The alert to send.
    pub alert: Option<Alert>,
    /// Whether a transition committed whose check result still has to be
    /// appended, with [`append`], once the alert is on its way.
    pub append_result: bool,
    /// Whether the check result was stored, for the
    /// `check_results_stored` counter. A result still to be appended is not stored yet.
    pub stored: bool,
    /// Whether storage refused an agent's result because the monitor no
    /// longer runs from that agent. Nothing was written and the state is
    /// as it was; the result is dropped, as sending it again cannot help.
    pub refused: bool,
}

impl Applied {
    const NOTHING: Self = Self {
        alert: None,
        append_result: false,
        stored: false,
        refused: false,
    };

    /// What a failed write leaves: nothing, or a refusal to note.
    fn failed(error: &StorageError) -> Self {
        Self {
            refused: is_refusal(error),
            ..Self::NOTHING
        }
    }
}

/// Whether `error` is storage refusing an agent's result for a monitor
/// that has since moved off that agent.
pub(crate) fn is_refusal(error: &StorageError) -> bool {
    matches!(error, StorageError::Conflict(ConflictKind::NotAssigned))
}

/// How a transition's alert is written to the outbox: as `raiser`, at
/// `now`.
#[derive(Clone, Copy)]
pub(crate) struct Raise<'a> {
    pub raiser: &'a Raiser,
    pub now: Timestamp,
}

impl Raise<'_> {
    fn draft(self, record: &MonitorRecord, down_since: Timestamp) -> NewOutbox {
        self.raiser.draft(record, down_since, self.now)
    }
}

/// Applies `outcome`, observed at `at`, to `state` and persists the change
/// along with `result`, the check result to store, if any. A transition
/// writes its alert to the outbox with `raise`, if given.
pub(crate) async fn observe(
    store: &dyn Store,
    raise: Option<Raise<'_>>,
    record: &MonitorRecord,
    state: &mut MonitorState,
    result: Option<&CheckResult>,
    outcome: &Outcome,
    at: Timestamp,
) -> Applied {
    let monitor = &record.monitor;
    // An agent's result is written only while the monitor still runs from
    // that agent; see `Store`.
    let on = result.map(|r| r.location).filter(|l| l.is_agent());
    let mut next = *state;
    let transition = next.observe(outcome, at, monitor.failure_threshold);
    match transition {
        None => {
            let saved = if next != *state {
                save(store, monitor.id, result, &next).await
            } else if let Some(result) = result {
                store.append_result(result).await
            } else {
                Ok(())
            };
            match saved {
                Ok(()) => {
                    *state = next;
                    Applied {
                        stored: result.is_some(),
                        ..Applied::NOTHING
                    }
                }
                // Neither the result nor the state was stored, so the
                // observation is not counted; the next one retries.
                Err(error) => {
                    tracing::warn!(%error, "could not store the observation");
                    Applied::failed(&error)
                }
            }
        }
        Some(Transition::Down { at, cause }) => {
            let incident = Incident {
                monitor: monitor.id,
                started_at: at,
                resolved_at: None,
                cause,
            };
            let draft = raise.map(|raise| raise.draft(record, at));
            match store
                .open_incident(&incident, &next, on, draft.as_ref())
                .await
            {
                Ok((opened, row)) => {
                    *state = next;
                    tracing::info!(incident = %opened.id, cause = %cause, outbox = ?row.map(|id| id.get()), "monitor down");
                    Applied {
                        alert: Some(Alert::new(
                            record,
                            Some(opened.id),
                            AlertKind::Down {
                                cause,
                                started_at: at,
                            },
                            hold(raise, row),
                        )),
                        append_result: result.is_some(),
                        stored: false,
                        refused: false,
                    }
                }
                Err(StorageError::Conflict(ConflictKind::OpenIncident)) => {
                    // An incident is already open, so this outage was already
                    // reported. Adopt it without a second alert.
                    match save(store, monitor.id, result, &next).await {
                        Ok(()) => {
                            *state = next;
                            tracing::info!("monitor down; incident already open");
                            Applied {
                                stored: result.is_some(),
                                ..Applied::NOTHING
                            }
                        }
                        Err(error) => {
                            tracing::warn!(%error, "could not store the observation");
                            Applied::failed(&error)
                        }
                    }
                }
                Err(error) => {
                    tracing::error!(%error, "could not open an incident; will retry");
                    Applied::failed(&error)
                }
            }
        }
        Some(Transition::Recovered { at, down_since }) => {
            let draft = raise.map(|raise| raise.draft(record, down_since));
            match store
                .resolve_incident(monitor.id, at, &next, on, draft.as_ref())
                .await
            {
                Ok((resolved, row)) => {
                    *state = next;
                    let started_at = resolved.map_or(down_since, |r| r.incident.started_at);
                    match &resolved {
                        // An incident resolved earlier, by a write with no
                        // outbox whose reply was lost, such as one of an
                        // engine of the release before: it sent nothing,
                        // so storage wrote its recovery's row now.
                        Some(r)
                            if r.incident.resolved_at != Some(at.max(r.incident.started_at)) =>
                        {
                            tracing::warn!(incident = %r.id, outbox = ?row.map(|id| id.get()), "monitor recovered; its incident was resolved earlier with no alert, so alerting now")
                        }
                        Some(r) => {
                            tracing::info!(incident = %r.id, outbox = ?row.map(|id| id.get()), "monitor recovered")
                        }
                        // Only a transition resolves an incident, and the
                        // one that did wrote this recovery's row: most
                        // likely this engine's own earlier write, which
                        // committed but whose reply was lost. A second
                        // alert would announce the recovery twice. Storage
                        // returns an incident resolved without its row
                        // above, so none here means its row exists, or
                        // that this outage has no incident, and so had no
                        // down alert either.
                        None if raise.is_some() => {
                            tracing::warn!(
                                "monitor recovered with no incident open whose alert is owed; not alerting again"
                            );
                            return Applied {
                                append_result: result.is_some(),
                                ..Applied::NOTHING
                            };
                        }
                        // Without the outbox, a write whose reply was lost
                        // sent nothing, so this is the only alert.
                        None => tracing::warn!("monitor recovered with no open incident"),
                    }
                    Applied {
                        alert: Some(Alert::new(
                            record,
                            resolved.map(|r| r.id),
                            AlertKind::Recovered {
                                started_at,
                                resolved_at: at,
                            },
                            hold(raise, row),
                        )),
                        append_result: result.is_some(),
                        stored: false,
                        refused: false,
                    }
                }
                Err(error) => {
                    tracing::error!(%error, "could not resolve the incident; will retry");
                    Applied::failed(&error)
                }
            }
        }
    }
}

/// The hold on the outbox row a transition wrote, if it wrote one.
fn hold(raise: Option<Raise<'_>>, row: Option<OutboxId>) -> Option<OutboxHold> {
    Some(raise?.raiser.hold(row?))
}

/// Saves `state`, with `result` in the same transaction if there is one.
async fn save(
    store: &dyn Store,
    monitor: MonitorId,
    result: Option<&CheckResult>,
    state: &MonitorState,
) -> Result<()> {
    match result {
        Some(result) => store.record_observation(result, state).await,
        None => store.save_state(monitor, state).await,
    }
}

/// Appends the result of a transition whose write has committed. If this
/// fails, the result is missing from history but the saved state still
/// counts it. Returns whether a result was stored.
///
/// An agent's result is appended even if its monitor has moved off the
/// agent since the transition committed: the transition was written while
/// the agent ran it, so the check belongs in the history and uptime. Sent
/// again, it is still stored once.
pub(crate) async fn append(store: &dyn Store, result: Option<&CheckResult>) -> bool {
    let Some(result) = result else {
        return false;
    };
    match store.append_applied_result(result).await {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(%error, "could not store the check result");
            false
        }
    }
}
