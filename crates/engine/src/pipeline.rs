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
//! writes a second outbox row or sends a second alert. The row the first
//! write committed is still owed, and no claim takes it, as claims leave a
//! process's own rows alone, so the failed write is reported to the
//! monitor's task as [`Unconfirmed`]: the task looks the row up in the
//! background and sends it if this engine still holds it, holding the
//! monitor's newer alerts behind it until a lookup answers (see
//! `crate::lost_reply`). Meanwhile it applies each result to whichever of
//! the states before and after the transition the result moves, so the
//! write that follows asks storage which one holds (see
//! `MonitorTask::settle_states`). A recovery committed without the outbox, as by an
//! engine of an earlier release, left no row, and nothing here can tell it
//! from one already sent, so it is not sent either: the one alert the
//! upgrade can miss (see the crate docs).
//!
//! So the saved state always counts every stored failure, and loading a
//! monitor can trust it alone.

use uptimefish_core::{
    CheckResult, Incident, MonitorId, MonitorState, Outcome, Timestamp, Transition,
};
use uptimefish_storage::{ConflictKind, MonitorRecord, NewOutbox, OutboxId, Result, StorageError};

use crate::alert::{Alert, AlertKind};
use crate::outbox::{OutboxHold, Raiser, Unconfirmed};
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
    /// A transition whose write failed with an outbox draft, and so may
    /// have committed a row this engine never got the id of.
    pub unconfirmed: Option<Unconfirmed>,
    /// Whether the observation was written, so `state` now holds it.
    pub written: bool,
}

impl Applied {
    const NOTHING: Self = Self {
        alert: None,
        append_result: false,
        stored: false,
        refused: false,
        unconfirmed: None,
        written: false,
    };

    /// What a failed write leaves: nothing, or a refusal to note.
    fn failed(error: &StorageError) -> Self {
        Self {
            refused: is_refusal(error),
            ..Self::NOTHING
        }
    }

    /// What a failed transition write with `draft` leaves: as
    /// [`failed`](Self::failed), and the row it may have committed. A
    /// refusal committed nothing.
    fn failed_transition(
        error: &StorageError,
        event: &'static str,
        draft: Option<&NewOutbox>,
    ) -> Self {
        Self {
            unconfirmed: draft
                .filter(|_| !is_refusal(error))
                .map(|draft| Unconfirmed {
                    event,
                    created_at: draft.created_at,
                }),
            ..Self::failed(error)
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
                        written: true,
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
                        written: true,
                        ..Applied::NOTHING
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
                                written: true,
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
                    Applied::failed_transition(&error, "down", draft.as_ref())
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
                        Some(r) => {
                            tracing::info!(incident = %r.id, outbox = ?row.map(|id| id.get()), "monitor recovered")
                        }
                        // No incident was open. Most likely this engine's
                        // own earlier write resolved it, committed, and
                        // lost the reply, so its row exists; or an engine
                        // without the outbox resolved it and sent from
                        // memory; or the monitor was down with no incident,
                        // so no outage was announced. None can be told
                        // apart safely, and an alert could announce the
                        // recovery twice.
                        None if raise.is_some() => {
                            tracing::warn!(
                                "monitor recovered with no incident open; not alerting, as its recovery may already have been announced"
                            );
                            return Applied {
                                append_result: result.is_some(),
                                written: true,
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
                        written: true,
                        ..Applied::NOTHING
                    }
                }
                Err(error) => {
                    tracing::error!(%error, "could not resolve the incident; will retry");
                    Applied::failed_transition(&error, "recovered", draft.as_ref())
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
