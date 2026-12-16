//! Node B's local transaction boundary. An alert is prepared first, then
//! committed by its incident record. Its outbox reference names that
//! transition, while the alert's own key identifies it to alert_done.
//! An unmatched preparation is invisible, even after reopening and writing
//! more records. The original v1 ordering instead writes the transition
//! first and uses the alert's own key as its outbox reference. A transition
//! with neither kind of alert is suppressed.
//! Match by key, never by adjacency: concurrent monitors share the writer.

use std::collections::{BTreeMap, HashMap, HashSet};

use uptimefish_core::{Incident, MonitorId, MonitorState, Timestamp};
use uptimefish_spool::{AppendError, Body, Key, Record, Ref, Session, SpoolError, Writer};
use uptimefish_storage::{
    AccountId, ChannelId, NewOutbox, OUTBOX_REPLAY_WINDOW, OutboxEvent, OutboxProgress,
    SubscriberId,
};

#[cfg(test)]
mod tests;

// The v1 journal still accepts gap records at the state cap. Identify
// exactly which missing reset invalidates a previously saved streak.
const RESET_GAP: &str = "dropped failure reset for monitor ";

#[derive(Debug, thiserror::Error)]
pub(super) enum Error {
    #[error(transparent)]
    Read(#[from] SpoolError),
    #[error(transparent)]
    Write(#[from] AppendError),
    #[error("could not allocate a journal key")]
    Random,
    #[error("inconsistent incident or alert at journal sequence {0}")]
    Invalid(u64),
}

fn key() -> Result<Key, Error> {
    Key::random().ok_or(Error::Random)
}

pub(super) struct Transition {
    pub(super) change: Body,
    pub(super) prepared: Option<(Timestamp, Body)>,
}

impl Transition {
    pub fn open(
        incident: Incident,
        local_id: u64,
        state: MonitorState,
        account: AccountId,
        alert: Option<&NewOutbox>,
    ) -> Result<Self, Error> {
        let key = key()?;
        let change = Body::IncidentOpen {
            key,
            monitor: incident.monitor,
            started_at: incident.started_at,
            cause: incident.cause,
            local_id,
            state,
        };
        Self::new(change, key, Ref::Journal(key), incident, account, alert)
    }

    pub fn resolve(
        mut incident: Incident,
        target: Ref,
        resolved_at: Timestamp,
        state: MonitorState,
        account: AccountId,
        alert: Option<&NewOutbox>,
    ) -> Result<Self, Error> {
        let key = key()?;
        let resolved_at = resolved_at.max(incident.started_at);
        incident.resolved_at = Some(resolved_at);
        let change = Body::IncidentResolve {
            key,
            monitor: incident.monitor,
            resolved_at,
            target,
            state,
        };
        Self::new(change, key, target, incident, account, alert)
    }

    fn new(
        change: Body,
        commit: Key,
        target: Ref,
        incident: Incident,
        account: AccountId,
        alert: Option<&NewOutbox>,
    ) -> Result<Self, Error> {
        let prepared = if let Some(row) = alert {
            let event = match incident.resolved_at {
                None => OutboxEvent::Down {
                    cause: incident.cause,
                },
                Some(resolved_at) => OutboxEvent::Recovered { resolved_at },
            };
            Some((
                row.created_at,
                Body::Alert {
                    key: key()?,
                    monitor: incident.monitor,
                    event: event.name().into(),
                    incident: Some(target),
                    outbox: Ref::Journal(commit),
                    account: account.get(),
                    name: row.monitor_name.clone(),
                    target: row.monitor_target.clone(),
                    started_at: incident.started_at,
                    resolved_at: incident.resolved_at,
                    cause: incident.resolved_at.is_none().then_some(incident.cause),
                },
            ))
        } else {
            None
        };
        Ok(Self { change, prepared })
    }

    /// Enqueue both before yielding. Cancellation cannot leave a queued
    /// preparation without its commit. A crash can, so readers still match.
    pub async fn append(&self, writer: &Writer, now: Timestamp) -> Result<u64, Error> {
        let prep = self
            .prepared
            .as_ref()
            .map(|(at, body)| writer.append(*at, body.clone()));
        let commit = writer.append(now, self.change.clone());
        if let Some(ack) = prep {
            ack.await?;
        }
        Ok(commit.await?)
    }
}

/// The session overlay for a restart. A resolved database incident must
/// stay closed even though the standby still lists it as open.
#[derive(Default)]
pub(super) struct Recovery {
    pub states: BTreeMap<MonitorId, MonitorState>,
    // A dropped reset can refer to a standby state that has not yet
    // replaced an obsolete journal observation.
    pub pending_resets: HashSet<MonitorId>,
    pub open: BTreeMap<MonitorId, (Ref, u64, Incident)>,
    pub resolved: HashSet<Ref>,
    pub sent: HashSet<u64>,
    pub pending: Vec<Record>,
    pub local_ids: HashMap<Key, u64>,
    pub accounts: HashMap<Ref, AccountId>,
    pub deliveries: HashSet<Key>,
    pub emails: HashMap<(AccountId, Timestamp), u32>,
    /// Successful attempts by outbox reference, for per-recipient skips.
    pub progress: HashMap<Ref, OutboxProgress>,
}

impl Recovery {
    pub fn read(session: &Session, now: Timestamp) -> Result<Self, Error> {
        // The header is the replay comparison base. The standby may have
        // advanced since then, so only journal writes override its state.
        let mut overlay = Self::default();
        let mut unpaired = HashSet::new();
        let mut prepared = HashMap::new();
        let mut done = HashSet::new();
        let mut database_rows = HashSet::new();
        for item in session.transitions()? {
            let record = item.map_err(SpoolError::from)?;
            let seq = record.seq;
            if let Body::Alert {
                outbox, account, ..
            } = record.body
            {
                overlay.accounts.insert(outbox, AccountId(account));
            }
            let (key, monitor, target, event) = match record.body {
                Body::Alert {
                    key,
                    monitor,
                    incident: Some(target),
                    ref event,
                    outbox: Ref::Journal(id),
                    ..
                } if id == key => {
                    // A v1 self-reference is valid only after its matching
                    // transition. Never expose an abandoned preparation.
                    let kind = match event.as_str() {
                        "down" => "down",
                        "recovered" => "recovered",
                        _ => return Err(Error::Invalid(seq)),
                    };
                    if !unpaired.remove(&(monitor, target, kind)) {
                        return Err(Error::Invalid(seq));
                    }
                    overlay.pending.push(record);
                    continue;
                }
                Body::Alert {
                    outbox: Ref::Journal(commit),
                    ..
                } => {
                    if prepared.insert(commit, record).is_some() {
                        return Err(Error::Invalid(seq));
                    }
                    continue;
                }
                Body::Alert {
                    outbox: Ref::Db(id),
                    key,
                    ..
                } => {
                    database_rows.insert((id, key));
                    overlay.pending.push(record);
                    continue;
                }
                Body::AlertDone { alert } => {
                    done.insert(alert);
                    continue;
                }
                Body::OutboxSent { outbox_id } => {
                    overlay.sent.insert(outbox_id);
                    continue;
                }
                Body::State { monitor, state } => {
                    overlay.pending_resets.remove(&monitor);
                    overlay.states.insert(monitor, state);
                    continue;
                }
                Body::IncidentOpen {
                    key,
                    monitor,
                    started_at,
                    cause,
                    local_id,
                    state,
                } => {
                    overlay.local_ids.insert(key, local_id);
                    let target = Ref::Journal(key);
                    let incident = Incident {
                        monitor,
                        started_at,
                        cause,
                        resolved_at: None,
                    };
                    if overlay
                        .open
                        .insert(monitor, (target, local_id, incident))
                        .is_some()
                    {
                        return Err(Error::Invalid(seq));
                    }
                    overlay.pending_resets.remove(&monitor);
                    overlay.states.insert(monitor, state);
                    (key, monitor, target, "down")
                }
                Body::IncidentResolve {
                    key,
                    monitor,
                    target,
                    state,
                    ..
                } => {
                    let current = overlay.open.remove(&monitor).map(|entry| entry.0);
                    if current.is_some_and(|id| id != target) || !overlay.resolved.insert(target) {
                        return Err(Error::Invalid(seq));
                    }
                    overlay.pending_resets.remove(&monitor);
                    overlay.states.insert(monitor, state);
                    (key, monitor, target, "recovered")
                }
                Body::Delivery {
                    alert,
                    ok,
                    key,
                    ref kind,
                    ref error_code,
                    channel,
                    subscriber,
                    ..
                } => {
                    if !overlay.deliveries.insert(key)
                        || (!ok && error_code.as_deref() != Some("standby_email_limit"))
                    {
                        continue;
                    }
                    if ok
                        && kind == uptimefish_storage::EMAIL_KIND
                        && let Some(&account) = overlay.accounts.get(&alert)
                    {
                        let month = uptimefish_storage::month_bounds(record.at).0;
                        let count = overlay.emails.entry((account, month)).or_default();
                        *count = count.saturating_add(1);
                    }
                    let progress = overlay.progress.entry(alert).or_default();
                    if let Some(id) = channel {
                        progress.channels.insert(ChannelId(id));
                    }
                    if let Some(id) = subscriber {
                        progress.subscribers.insert(SubscriberId(id));
                    }
                    continue;
                }
                Body::Gap { ref reason } => {
                    if let Some(id) = reason
                        .strip_prefix(RESET_GAP)
                        .and_then(|id| id.parse().ok())
                        .map(MonitorId)
                        && !overlay.open.contains_key(&id)
                    {
                        if let Some(state) = overlay.states.get_mut(&id)
                            && state.status != uptimefish_core::Status::Down
                            && state.outage_since.is_none()
                        {
                            state.consecutive_failures = 0;
                            state.last_failure_at = None;
                        } else {
                            overlay.pending_resets.insert(id);
                        }
                    }
                    continue;
                }
                Body::ResultsDropped { .. } => continue,
            };
            if let Some(alert) = prepared.remove(&key) {
                if !matches!(&alert.body, Body::Alert { monitor: id, incident: Some(reference), event: kind, .. }
                    if *id == monitor && *reference == target && kind == event)
                {
                    return Err(Error::Invalid(seq));
                }
                overlay.pending.push(alert);
            } else {
                unpaired.insert((monitor, target, event));
            }
        }
        // A crash can split alert_done and outbox_sent. Either proves that
        // the database row was handled, including on a later standby scan.
        for (id, key) in database_rows {
            if done.contains(&key) {
                overlay.sent.insert(id);
            }
        }
        let mut seen = HashSet::new();
        // Use creation time, including the exact cutoff, like the SQL claim.
        overlay.pending.retain(|row| {
            let Body::Alert {
                key,
                event,
                incident,
                outbox,
                ..
            } = &row.body
            else {
                return false;
            };
            !done.contains(key)
                && !matches!(outbox, Ref::Db(id) if overlay.sent.contains(id))
                && !(event == "down" && incident.is_some_and(|id| overlay.resolved.contains(&id)))
                && row.at.saturating_add(OUTBOX_REPLAY_WINDOW) >= now
                && seen.insert(*outbox)
        });
        Ok(overlay)
    }
}
