//! Validate the complete transition stream before committing any monitor.
//! Keep references into the caller's buffer rather than copying payloads.
use crate::{Result, StorageError};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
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

// None means the incident is still open. Keep this distinct from a
// resolution clamped to the start after a backwards clock adjustment.
type Window = (i64, Option<i64>);

impl MonitorReplay<'_> {
    fn openings(&self) -> impl Iterator<Item = (Ref, Window)> + '_ {
        self.changes.iter().filter_map(|change| {
            let Body::IncidentOpen {
                key, started_at, ..
            } = change.body
            else {
                return None;
            };
            let reference = Ref::Journal(key);
            let end = self.ends.get(&reference).map(|t| t.as_unix_millis());
            Some((reference, (started_at.as_unix_millis(), end)))
        })
    }

    pub fn bounds(&self) -> Option<(i64, i64)> {
        self.openings()
            .map(|(_, (start, end))| (start, end.unwrap_or(i64::MAX)))
            .reduce(|(a, b), (c, d)| (a.min(c), b.max(d)))
    }

    /// Match by strength across the whole monitor, never letting an early
    /// partial overlap take a later outage's exact database counterpart.
    pub fn match_history(
        &self,
        history: Vec<(i64, i64, Option<i64>)>,
        apply: bool,
    ) -> HashMap<Ref, i64> {
        let mut targets = HashMap::new();
        let mut available = BTreeSet::new();
        let mut open = None;
        for (id, start, end) in history {
            // Direct references already own their rows. In particular a
            // recovery may resolve a pre-session outage before the first open.
            if self.ends.contains_key(&Ref::Db(id as u64)) {
                continue;
            }
            if end.is_none() {
                open = Some(id);
            }
            available.insert((start, end, id));
        }
        // With an unchanged base the existing open incident is authoritative.
        // Adopt it before inserting anything under the one-open constraint.
        if apply
            && let Some(id) = open
            && let Some((reference, _)) = self.openings().next()
        {
            targets.insert(reference, id);
            available.retain(|&(_, _, row)| row != id);
        }

        // Equal endpoints are a match even for [t,t], which has no strict
        // interval overlap. Break ties by database id and journal sequence.
        for (reference, (start, end)) in self.openings() {
            if targets.contains_key(&reference) {
                continue;
            }
            if let Some(&key) = available
                .range((start, end, i64::MIN)..=(start, end, i64::MAX))
                .next()
            {
                available.remove(&key);
                targets.insert(reference, key.2);
            }
        }
        // The primary may still be open when the journal has a recovery.
        // A shared start is stronger evidence than incidental overlap.
        for (reference, (start, end)) in self.openings() {
            if targets.contains_key(&reference) {
                continue;
            }
            if let Some(&key) = available
                .range((start, None, i64::MIN)..=(start, Some(i64::MAX), i64::MAX))
                .filter(|(_, stop, _)| end.is_some() || stop.is_none())
                .min_by_key(|(_, stop, id)| {
                    (
                        stop.is_some() != end.is_some(),
                        stop.unwrap_or(i64::MAX).abs_diff(end.unwrap_or(i64::MAX)),
                        *id,
                    )
                })
            {
                available.remove(&key);
                targets.insert(reference, key.2);
            }
        }

        // Prefer a shared resolution over a partial overlap. This also
        // pairs two still-open outages when their observation times differ.
        let mut by_resolution: BTreeSet<_> = available
            .into_iter()
            .map(|(start, end, id)| (end, start, id))
            .collect();
        for (reference, (start, end)) in self.openings() {
            if targets.contains_key(&reference) {
                continue;
            }
            if let Some(&row) = by_resolution
                .range((end, i64::MIN, i64::MIN)..=(end, i64::MAX, i64::MAX))
                .filter(|(_, other, _)| end.is_none_or(|at| *other < at && start < at))
                .min_by_key(|(_, other, id)| (other.abs_diff(start), *id))
            {
                by_resolution.remove(&row);
                targets.insert(reference, row.2);
            }
        }
        // Among remaining overlaps process the earliest finishes first.
        // An unresolved journal incident must not leave a Down state
        // pointing at a closed row when replay writes the final state.
        let mut remaining: Vec<_> = self
            .openings()
            .filter(|(r, _)| !targets.contains_key(r))
            .collect();
        remaining.sort_by_key(|(_, (_, end))| end.unwrap_or(i64::MAX));
        let mut by_end: BTreeSet<_> = by_resolution
            .into_iter()
            .map(|(end, start, id)| (end.unwrap_or(i64::MAX), start, id))
            .collect();
        for (reference, (start, end)) in remaining {
            if apply && end.is_none() {
                continue;
            }
            let until = end.unwrap_or(i64::MAX);
            let Some(&row) = by_end
                .range((start, i64::MAX, i64::MAX)..)
                .find(|(_, other_start, _)| *other_start < until)
            else {
                continue;
            };
            by_end.remove(&row);
            targets.insert(reference, row.2);
        }
        targets
    }
}
