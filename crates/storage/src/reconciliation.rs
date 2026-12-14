//! Validate the complete transition stream before committing any monitor.
//! Keep references into the caller's buffer rather than copying payloads.
use crate::{Result, StorageError};
use std::collections::{BTreeMap, HashMap, HashSet};
use uptimefish_core::{MonitorId, MonitorState, Status, Timestamp};
use uptimefish_spool::{Body, Header, Key, Record, Ref};

#[derive(Default)]
pub(crate) struct MonitorReplay<'a> {
    pub changes: Vec<&'a Record>,
    pub ends: HashMap<Ref, Timestamp>,
    pub state: Option<MonitorState>,
    pub alerts: Vec<&'a Record>,
    pub deliveries: Vec<&'a Record>,
}

#[derive(Default)]
pub(crate) struct Plan<'a> {
    pub monitors: BTreeMap<MonitorId, MonitorReplay<'a>>,
    pub done: HashMap<Key, Timestamp>,
    pub sent: BTreeMap<u64, Timestamp>,
    pub standalone: Vec<u64>,
}

pub(crate) const INVALID: StorageError = StorageError::Invalid("inconsistent journal records");

impl<'a> Plan<'a> {
    pub fn parse(header: &Header, records: &'a [Record]) -> Result<Self> {
        let mut plan = Self::default();
        let mut keys = HashSet::new();
        let mut prepared = HashMap::new();
        let mut legacy = HashSet::new();
        let mut owners = HashMap::new();
        let mut last = 0;
        for r in records {
            if r.seq <= last {
                return Err(INVALID);
            }
            last = r.seq;
            let (monitor, key, target, event, state) = match r.body {
                Body::IncidentOpen {
                    monitor,
                    key,
                    state,
                    ..
                } => (monitor, key, Ref::Journal(key), "down", state),
                Body::IncidentResolve {
                    monitor,
                    key,
                    target,
                    state,
                    resolved_at,
                } => {
                    if plan
                        .monitors
                        .entry(monitor)
                        .or_default()
                        .ends
                        .insert(target, resolved_at)
                        .is_some()
                    {
                        return Err(INVALID);
                    }
                    (monitor, key, target, "recovered", state)
                }
                Body::State { monitor, state } => {
                    plan.monitors.entry(monitor).or_default().state = Some(state);
                    continue;
                }
                Body::Gap { ref reason } => {
                    if let Some(id) = reason
                        .strip_prefix("dropped failure reset for monitor ")
                        .and_then(|s| s.parse().ok())
                        .map(MonitorId)
                    {
                        let group = plan.monitors.entry(id).or_default();
                        if let Some(mut state) =
                            group.state.or_else(|| header.base_states.get(&id).copied())
                            && state.status != Status::Down
                            && state.outage_since.is_none()
                        {
                            state.consecutive_failures = 0;
                            state.last_failure_at = None;
                            group.state = Some(state);
                        }
                    }
                    continue;
                }
                Body::ResultsDropped { .. } => continue,
                Body::Alert {
                    key,
                    monitor,
                    outbox,
                    incident,
                    ref event,
                    ..
                } => {
                    if !keys.insert(key) || owners.insert(outbox, monitor).is_some() {
                        return Err(INVALID);
                    }
                    match outbox {
                        Ref::Db(_) => (),
                        Ref::Journal(commit) if commit == key => {
                            if !legacy.remove(&(monitor, incident.ok_or(INVALID)?, event.as_str()))
                            {
                                return Err(INVALID);
                            }
                        }
                        Ref::Journal(commit) => {
                            prepared.insert(commit, r);
                            continue;
                        }
                    }
                    plan.monitors.entry(monitor).or_default().alerts.push(r);
                    continue;
                }
                Body::Delivery { alert, key, .. } => {
                    let monitor = *owners.get(&alert).ok_or(INVALID)?;
                    if !keys.insert(key) {
                        return Err(INVALID);
                    }
                    plan.monitors.entry(monitor).or_default().deliveries.push(r);
                    continue;
                }
                Body::AlertDone { alert } => {
                    plan.done.entry(alert).or_insert(r.at);
                    continue;
                }
                Body::OutboxSent { outbox_id } => {
                    plan.sent.entry(outbox_id).or_insert(r.at);
                    continue;
                }
            };
            if !keys.insert(key) {
                return Err(INVALID);
            }
            let group = plan.monitors.entry(monitor).or_default();
            group.changes.push(r);
            group.state = Some(state);
            if let Some(alert) = prepared.remove(&key) {
                if !matches!(&alert.body, Body::Alert{monitor:id,incident:Some(reference),event:kind,..}
                    if *id==monitor && *reference==target && kind==event)
                {
                    return Err(INVALID);
                }
                group.alerts.push(alert);
            } else {
                legacy.insert((monitor, target, event));
            }
        }
        // A crash may leave a preparation without its committing transition.
        // It is deliberately absent from the plan.
        plan.standalone = plan
            .sent
            .keys()
            .copied()
            .filter(|id| !owners.contains_key(&Ref::Db(*id)))
            .collect();
        Ok(plan)
    }
}
