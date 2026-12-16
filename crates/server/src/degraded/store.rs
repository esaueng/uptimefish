//! One journal store per degraded engine. The standby supplies reads only.
//! The store serializes changes through a local lock and the spool's single
//! writer. Publish a transition to memory and enqueue it before yielding,
//! then hold the lock through sync so a delivery cannot overtake its commit.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use tokio::sync::Mutex;
use uptimefish_core::{
    Check, CheckResult, Incident, LocationId, MonitorId, MonitorState, Timestamp,
};
use uptimefish_engine::{Clock, ConfigError, Engine, EngineConfig, EngineStore, Probe, Suspend};
use uptimefish_notify::{Notifier, SUBSCRIBER_LINK_SECRET};
use uptimefish_spool::{AppendError, Body, Key, Ref, Writer};
use uptimefish_storage::{
    AccountId, AgentLiveness, AgentMark, Channel, ClaimToken, ConflictKind, EMAIL_KIND, IncidentId,
    IncidentRecord, MaintenanceId, MaintenanceWindow, MonitorRecord, NewDelivery, NewOutbox,
    OutboxClaim, OutboxEntry, OutboxId, OutboxProgress, OutboxPruned, Result, SenderId, Storage,
    StorageError, SubscriberTarget, month_bounds,
};

use super::journal::{Recovery, Transition};

mod outbox;
use outbox::Outbox;
#[cfg(test)]
mod tests;

const LOCAL: u64 = 1 << 62;

fn backend(error: impl std::error::Error + Send + Sync + 'static) -> StorageError {
    StorageError::Backend(Box::new(error))
}

pub(super) fn runnable(row: &MonitorRecord) -> bool {
    row.location.is_none() && !matches!(row.monitor.check, Check::Heartbeat(_))
}

type Rows = Vec<(MonitorRecord, Option<MonitorState>)>;
type Addition = (
    MonitorId,
    AccountId,
    Option<MonitorState>,
    Option<IncidentRecord>,
);

pub(super) struct Snapshot {
    pub rows: Rows,
    suspended: Vec<(MonitorId, Option<MonitorState>)>,
    additions: Vec<Addition>,
}

pub(super) struct Outstanding {
    rows: Vec<OutboxEntry>,
    resolved: Vec<Ref>,
}

pub(crate) struct JournalStore {
    pub(crate) permit: Option<crate::supervisor::Permit>,
    initial: Mutex<Option<Rows>>,
    pub(crate) standby: Arc<dyn Storage>,
    writer: Writer,
    clock: Arc<dyn Clock>,
    subscriber_links: Option<Vec<u8>>,
    progress_attempts: OnceLock<u32>,
    inner: Mutex<Inner>,
}

struct Inner {
    overlay: Recovery,
    accounts: HashMap<MonitorId, AccountId>,
    baseline: BTreeMap<MonitorId, MonitorState>,
    active: HashMap<MonitorId, MonitorRecord>,
    next_incident: u64,
    outbox: Outbox,
    progress_failures: HashMap<OutboxId, u32>,
    errors: u64,
    result_failure_reported: bool,
}

impl Inner {
    // Once the spool fails it cannot accept further transitions. Keep
    // alerting from memory, reporting the resulting durability gap.
    fn failed(&mut self, error: impl std::fmt::Display) {
        self.errors = self.errors.saturating_add(1);
        tracing::error!(%error, journal_errors=self.errors, "journal write failed, continuing in memory");
    }

    fn result_failure(&mut self, error: impl std::fmt::Display) {
        if !self.result_failure_reported {
            self.result_failure_reported = true;
            self.errors = self.errors.saturating_add(1);
            tracing::error!(%error, journal_errors=self.errors, "result history disabled for this writer; continuing checks and alerts");
        }
    }

    fn account(&self, id: MonitorId) -> Result<AccountId> {
        self.accounts
            .get(&id)
            .copied()
            .ok_or(StorageError::NotFound)
    }
}

impl JournalStore {
    pub(super) async fn outstanding(
        standby: &dyn Storage,
        rows: Vec<OutboxEntry>,
    ) -> Result<Outstanding> {
        // WAL replay can remove an incident after the outbox snapshot.
        // Discard only that stale row. Backend failures remain retryable.
        let mut resolved = Vec::new();
        let mut current = Vec::with_capacity(rows.len());
        for row in rows {
            if let Some(id) = row.incident {
                let incident = match standby.incident(row.account, id).await {
                    Ok(record) => record.incident,
                    Err(StorageError::NotFound) => continue,
                    Err(e) => return Err(e),
                };
                if !incident.is_open() {
                    resolved.push(Ref::Db(id.get()));
                }
            }
            current.push(row);
        }
        Ok(Outstanding {
            rows: current,
            resolved,
        })
    }

    #[cfg(test)]
    async fn load(
        standby: Arc<dyn Storage>,
        writer: Writer,
        clock: Arc<dyn Clock>,
        subscriber_links: Option<Vec<u8>>,
        rows: Vec<OutboxEntry>,
    ) -> Result<Self> {
        let outstanding = Self::outstanding(&*standby, rows).await?;
        let snapshot = Snapshot::read(&*standby).await?;
        let store = Self::from_snapshot(
            standby,
            writer,
            clock,
            subscriber_links,
            outstanding,
            snapshot,
        )
        .await?;
        // Direct store tests start after engine initialization.
        store.initial.lock().await.take();
        Ok(store)
    }

    pub(super) async fn from_snapshot(
        standby: Arc<dyn Storage>,
        writer: Writer,
        clock: Arc<dyn Clock>,
        subscriber_links: Option<Vec<u8>>,
        outstanding: Outstanding,
        snapshot: Snapshot,
    ) -> Result<Self> {
        let dir = writer.dir().to_owned();
        let now = clock.now();
        let mut overlay = tokio::task::spawn_blocking(move || {
            let session = uptimefish_spool::Session::open(&dir)?;
            Recovery::read(&session, now)
        })
        .await
        .map_err(backend)?
        .map_err(backend)?;
        overlay.resolved.extend(outstanding.resolved);
        let current = outstanding.rows;
        let next_incident = overlay
            .local_ids
            .values()
            .copied()
            .max()
            .unwrap_or(LOCAL)
            .max(LOCAL);
        let outbox = Outbox::load(&mut overlay, current, now)?;
        let mut errors = 0;
        for (at, body) in outbox.standby_alerts(&overlay) {
            if let Err(error) = writer.append(at, body).await {
                tracing::error!(%error,"could not journal standby outbox, continuing in memory");
                errors = 1;
                break;
            }
        }
        let store = Self {
            permit: None,
            initial: Mutex::new(None),
            standby,
            writer,
            clock,
            subscriber_links,
            progress_attempts: OnceLock::new(),
            inner: Mutex::new(Inner {
                overlay,
                accounts: HashMap::new(),
                baseline: BTreeMap::new(),
                active: HashMap::new(),
                next_incident,
                outbox,
                progress_failures: HashMap::new(),
                errors,
                result_failure_reported: false,
            }),
        };
        let rows = store.install(snapshot).await;
        *store.initial.lock().await = Some(rows);
        Ok(store)
    }

    // Every snapshot can be the first one to observe a pause. There
    // may never be a task to reload it, including during engine startup.
    async fn reset_inactive_counts(
        &self,
        inner: &mut Inner,
        next: &HashMap<MonitorId, MonitorRecord>,
    ) {
        // A standby-only streak has no journal entry until the reset.
        for id in inner.active.keys() {
            if !next.contains_key(id)
                && let Some(state) = inner.baseline.get(id)
                && state.consecutive_failures > 0
                && state.status != uptimefish_core::Status::Down
                && state.outage_since.is_none()
                && !inner.overlay.open.contains_key(id)
            {
                inner.overlay.states.entry(*id).or_insert(*state);
            }
        }
        // A passing observation may still be queued when a monitor
        // leaves the active set. Flush that reset too.
        let mut needs_flush = inner.active.keys().any(|id| !next.contains_key(id));
        for (&id, state) in &mut inner.overlay.states {
            if next.contains_key(&id)
                || state.consecutive_failures == 0
                || state.status == uptimefish_core::Status::Down
                || state.outage_since.is_some()
                || inner.overlay.open.contains_key(&id)
            {
                continue;
            }
            state.consecutive_failures = 0;
            state.last_failure_at = None;
            self.append_state(id, state);
            needs_flush = true;
        }
        // Enqueue every reset and the flush before yielding. The writer
        // records any cap refusal itself, even if resync is cancelled.
        if needs_flush && let Err(error) = self.writer.flush().await {
            match error {
                AppendError::Results(e) => inner.result_failure(e),
                other => inner.failed(other),
            }
        }
    }

    pub(crate) fn engine(
        self: &Arc<Self>,
        mut config: EngineConfig,
        probe: Arc<dyn Probe>,
        notifier: Arc<dyn Notifier>,
    ) -> Result<Engine, ConfigError> {
        config.suspend = Suspend {
            agents: true,
            heartbeats: true,
        };
        config.agents_enabled = false;
        let attempts = config.retry.max_attempts;
        let engine = Engine::with_store(config, self.clone(), probe, notifier, self.clock.clone())?;
        self.progress_attempts.get_or_init(|| attempts);
        Ok(engine)
    }

    // A timer-driven sync can fail after append returned successfully.
    // Observe the writer independently of probe traffic or monitor edits.
    pub(crate) async fn watch_results(&self) {
        loop {
            if let Some(error) = self.writer.result_error() {
                self.inner.lock().await.result_failure(error);
                return;
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    }

    pub(super) async fn close(self) -> Result<()> {
        self.finish(Writer::close).await
    }

    pub(crate) async fn seal(self) -> Result<()> {
        self.finish(Writer::seal).await
    }

    async fn finish(self, stop: fn(Writer) -> uptimefish_spool::Pending<()>) -> Result<()> {
        // We own the last handle. Drain all queued results before stop
        // consumes the writer, so even a failed gap sync cannot mask the
        // original result error. Stop still releases the session and
        // reports sticky failures in the writer's usual priority order.
        let mut inner = self.inner.into_inner();
        let _ = self.writer.flush().await;
        if let Some(error) = self.writer.result_error() {
            inner.result_failure(error);
        }
        stop(self.writer).await.map_err(backend)
    }

    async fn commit(
        &self,
        inner: &mut Inner,
        tx: Transition,
        draft: Option<&NewOutbox>,
        record: IncidentRecord,
    ) -> Result<Option<OutboxId>> {
        let id = record.incident.monitor;
        let state = match tx.change {
            Body::IncidentOpen { key, state, .. } => {
                inner
                    .overlay
                    .open
                    .insert(id, (Ref::Journal(key), record.id.get(), record.incident));
                state
            }
            Body::IncidentResolve { target, state, .. } => {
                inner.overlay.open.remove(&id);
                inner.overlay.resolved.insert(target);
                state
            }
            _ => unreachable!(),
        };
        inner.overlay.states.insert(id, state);
        let outbox = match (&tx.prepared, draft) {
            (Some((_, Body::Alert { key, outbox, .. })), Some(row)) => {
                Some(inner.outbox.raise(*key, *outbox, row, record.account))
            }
            _ => None,
        };
        if let Err(e) = tx.append(&self.writer, self.clock.now()).await {
            inner.failed(e);
        }
        Ok(outbox)
    }

    fn journal_state(&self, inner: &mut Inner, id: MonitorId, state: &MonitorState) {
        inner.overlay.states.insert(id, *state);
        self.append_state(id, state);
    }

    fn append_state(&self, id: MonitorId, state: &MonitorState) {
        drop(self.writer.append(
            self.clock.now(),
            Body::State {
                monitor: id,
                state: *state,
            },
        ));
    }

    async fn resync_from(&self, rows: Rows, retries: usize) -> Result<Rows> {
        let snapshot = Snapshot::sample(&*self.standby, Some(self), rows, retries).await?;
        Ok(self.install(snapshot).await)
    }

    async fn install(&self, snapshot: Snapshot) -> Rows {
        let Snapshot {
            mut rows,
            additions,
            ..
        } = snapshot;
        let mut inner = self.inner.lock().await;
        for (id, account, state, incident) in additions {
            if *inner.accounts.entry(id).or_insert(account) != account {
                continue;
            }
            inner.baseline.remove(&id);
            if let Some(state) = state {
                inner.baseline.insert(id, state);
            }

            // A locally opened incident stays authoritative until B resolves
            // it. A standby incident may have changed while an agent owned
            // the monitor. Replace its cached state and reference as a pair.
            let previous = inner.overlay.open.get(&id).map(|entry| entry.0);
            if matches!(previous, Some(Ref::Journal(_))) {
                continue;
            }
            let current =
                incident.filter(|r| !inner.overlay.resolved.contains(&Ref::Db(r.id.get())));
            // A saved observation can also survive a process restart,
            // when there is no cached database reference yet. Keep it only
            // if it describes the same outage as the incoming incident.
            if let Some(saved) = inner.overlay.states.get(&id) {
                let outage = if saved.status == uptimefish_core::Status::Down {
                    saved.outage_since.or(saved.since)
                } else {
                    saved.outage_since
                };
                // An adopted outage is dated by its observation, which
                // can be later than the database incident it refers to.
                let baseline_outage = current.and_then(|row| {
                    state
                        .and_then(|s| s.outage_since.or(s.since))
                        .or(Some(row.incident.started_at))
                });
                if outage != baseline_outage {
                    inner.overlay.states.remove(&id);
                }
            }
            // Apply the reset to the selected standby state, after
            // discarding any journal state from a different outage.
            if inner.overlay.pending_resets.remove(&id)
                && current.is_none()
                && let Some(mut saved) = state
                && saved.status != uptimefish_core::Status::Down
                && saved.outage_since.is_none()
            {
                saved.consecutive_failures = 0;
                saved.last_failure_at = None;
                inner.overlay.states.insert(id, saved);
            }
            if previous != current.map(|r| Ref::Db(r.id.get())) {
                inner.overlay.open.remove(&id);
                if let Some(row) = current {
                    inner
                        .overlay
                        .open
                        .insert(id, (Ref::Db(row.id.get()), row.id.get(), row.incident));
                }
            }
        }
        rows.retain(|(r, _)| inner.accounts.get(&r.monitor.id) == Some(&r.account));
        let next = rows
            .iter()
            .map(|(r, _)| (r.monitor.id, r.clone()))
            .collect();
        self.reset_inactive_counts(&mut inner, &next).await;
        inner.active = next;
        for (r, state) in &mut rows {
            // A journaled observation overrides the corresponding standby baseline.
            *state = inner
                .overlay
                .states
                .get(&r.monitor.id)
                .or_else(|| inner.baseline.get(&r.monitor.id))
                .copied();
        }
        rows
    }
}

impl Snapshot {
    pub(super) async fn capture(
        standby: &dyn Storage,
        header: &mut uptimefish_spool::Header,
    ) -> Result<Self> {
        // Paused monitors are absent from the active query. Keep their
        // comparison bases too, then prefer the exact active sample used
        // by the engine, including monitors initially assigned to agents.
        header.base_states = standby.states().await?.into_iter().collect();
        let snapshot = Self::read(standby).await?;
        header.suspended = snapshot.suspended.iter().map(|(id, _)| *id).collect();
        for (id, state) in snapshot
            .rows
            .iter()
            .map(|(r, s)| (r.monitor.id, *s))
            .chain(snapshot.suspended.iter().copied())
        {
            if let Some(state) = state {
                header.base_states.insert(id, state);
            } else {
                header.base_states.remove(&id);
            }
        }
        Ok(snapshot)
    }

    pub(super) async fn read(standby: &dyn Storage) -> Result<Self> {
        let rows = standby.active_monitors_with_states().await?;
        Self::sample(standby, None, rows, 2).await
    }

    async fn sample(
        standby: &dyn Storage,
        store: Option<&JournalStore>,
        mut rows: Rows,
        mut retries: usize,
    ) -> Result<Self> {
        let mut suspended = Vec::new();
        // The state and incident queries run in separate snapshots. WAL
        // replay may resolve or replace an outage between them. Retry the
        // whole sample before publishing any changes, bounded so a moving
        // replica cannot keep a resync alive indefinitely.
        let additions = 'sample: loop {
            suspended.clear();
            rows.retain(|(r, state)| {
                if runnable(r) {
                    true
                } else {
                    suspended.push((r.monitor.id, *state));
                    false
                }
            });
            let changed = {
                let inner = match store {
                    Some(store) => Some(store.inner.lock().await),
                    None => None,
                };
                rows.iter()
                    .enumerate()
                    .filter_map(|(position, (record, state))| {
                        let id = record.monitor.id;
                        // Match the engine's resync plan. A running task
                        // keeps its state until a reload or reassignment.
                        (inner
                            .as_ref()
                            .and_then(|i| i.active.get(&id))
                            .map(|r| r.updated_at)
                            != Some(record.updated_at))
                        .then_some((position, id, record.account, *state))
                    })
                    .collect::<Vec<_>>()
            };
            let mut additions = Vec::with_capacity(changed.len());
            let mut verify = HashMap::new();
            for (position, id, account, state) in changed {
                let incident = if state.is_some_and(|s| {
                    s.outage_since.is_some() || s.status == uptimefish_core::Status::Down
                }) {
                    let open = standby.open_incident_for(account, id).await?;
                    verify.insert(id, (position, additions.len()));
                    open
                } else {
                    None
                };
                additions.push((id, account, state, incident));
            }
            if !verify.is_empty() {
                // An adopted incident can predate the Down observation.
                // Compare outage identity across reads, not incident time
                // or counters that advance with every failed check.
                let after = standby.active_monitors_with_states().await?;
                for (record, state) in &after {
                    let id = record.monitor.id;
                    let Some(&(position, index)) = verify.get(&id) else {
                        continue;
                    };
                    let (_, account, before, incident) = &mut additions[index];
                    if runnable(record)
                        && record.account == *account
                        && incident.is_some()
                        && let (Some(old), Some(new)) = (*before, *state)
                        && old.status == new.status
                        && old.since == new.since
                        && old.outage_since == new.outage_since
                    {
                        // The verification read may also have advanced
                        // the check target. Publish its settings and state
                        // as one snapshot.
                        rows[position] = (record.clone(), Some(new));
                        *before = Some(new);
                        verify.remove(&id);
                    }
                }
                if !verify.is_empty() {
                    if retries == 0 {
                        return Err(StorageError::Backend(
                            "standby state and incident disagree".into(),
                        ));
                    }
                    retries -= 1;
                    rows = after;
                    continue 'sample;
                }
            }
            break additions;
        };
        Ok(Self {
            rows,
            additions,
            suspended,
        })
    }
}

#[async_trait]
impl EngineStore for JournalStore {
    async fn active_monitors_with_states(
        &self,
    ) -> Result<Vec<(MonitorRecord, Option<MonitorState>)>> {
        // The first engine read must use the exact replay comparison
        // base captured before the writer published its header.
        if let Some(rows) = self.initial.lock().await.take() {
            return Ok(rows);
        }
        let rows = self.standby.active_monitors_with_states().await?;
        self.resync_from(rows, 2).await
    }

    async fn monitor(
        &self,
        account: Option<AccountId>,
        id: MonitorId,
    ) -> Result<Option<MonitorRecord>> {
        // A task handling Gone must not see an assignment that returned
        // after the bulk read until its state and incident are installed too.
        {
            let inner = self.inner.lock().await;
            if let Some(record) = inner.active.get(&id) {
                return Ok(account
                    .is_none_or(|a| a == record.account)
                    .then(|| record.clone()));
            }
        }
        // Paused monitors are absent from the active snapshot. A task with
        // an in-flight result needs to distinguish a pause from deletion.
        // Never admit a newly active assignment through this lookup.
        let Some(owner) = account else {
            return Ok(None);
        };
        match self.standby.monitor(owner, id).await {
            Ok(record) if record.monitor.paused && runnable(&record) => Ok(Some(record)),
            Ok(_) | Err(StorageError::NotFound) => Ok(None),
            Err(error) => Err(error),
        }
    }

    async fn state(&self, account: AccountId, id: MonitorId) -> Result<Option<MonitorState>> {
        let inner = self.inner.lock().await;
        if inner.accounts.get(&id) != Some(&account) {
            return Ok(None);
        }
        let cached = inner
            .overlay
            .states
            .get(&id)
            .or_else(|| inner.baseline.get(&id))
            .copied();
        if inner.active.contains_key(&id)
            || matches!(inner.overlay.open.get(&id), Some((Ref::Journal(_), _, _)))
        {
            return Ok(cached);
        }
        // A paused row may have returned from an agent since the last
        // bulk read. Preserve the agent's outage across pause, unless
        // this journal already resolved that exact database incident.
        drop(inner);
        let saved = self
            .standby
            .account_states(account)
            .await?
            .into_iter()
            .find_map(|(monitor, state)| (monitor == id).then_some(state));
        if saved
            .is_some_and(|s| s.outage_since.is_some() || s.status == uptimefish_core::Status::Down)
        {
            let Some(open) = self.standby.open_incident_for(account, id).await? else {
                return Err(StorageError::Backend(
                    "standby outage changed during pause".into(),
                ));
            };
            if self
                .inner
                .lock()
                .await
                .overlay
                .resolved
                .contains(&Ref::Db(open.id.get()))
            {
                return Ok(cached);
            }
        }
        Ok(saved)
    }

    async fn append_result(&self, result: &CheckResult) -> Result<()> {
        if result.location.is_agent() {
            return Err(StorageError::Conflict(ConflictKind::NotAssigned));
        }
        // The spool counts refusals in results_dropped. A result history
        // gap must never prevent a state transition or an alert.
        let _ = self.writer.append_result(result);
        Ok(())
    }

    async fn append_applied_result(&self, result: &CheckResult) -> Result<()> {
        self.append_result(result).await
    }
    async fn append_maintenance_result(&self, result: &CheckResult) -> Result<()> {
        if result.location.is_agent() {
            return Err(StorageError::Conflict(ConflictKind::NotAssigned));
        }
        let _ = self.writer.append_maintenance_result(result);
        Ok(())
    }

    async fn save_state(&self, id: MonitorId, state: &MonitorState) -> Result<()> {
        let mut inner = self.inner.lock().await;
        inner.account(id)?;
        self.journal_state(&mut inner, id, state);
        Ok(())
    }

    async fn record_observation(&self, result: &CheckResult, state: &MonitorState) -> Result<()> {
        if result.location.is_agent() {
            return Err(StorageError::Conflict(ConflictKind::NotAssigned));
        }
        self.save_state(result.monitor, state).await?;
        self.append_result(result).await
    }

    async fn open_incident(
        &self,
        incident: &Incident,
        state: &MonitorState,
        on: Option<LocationId>,
        outbox: Option<&NewOutbox>,
    ) -> Result<(IncidentRecord, Option<OutboxId>)> {
        if on.is_some() {
            return Err(StorageError::Conflict(ConflictKind::NotAssigned));
        }
        let mut inner = self.inner.lock().await;
        let account = inner.account(incident.monitor)?;
        if inner.overlay.open.contains_key(&incident.monitor) {
            return Err(StorageError::Conflict(ConflictKind::OpenIncident));
        }
        inner.next_incident += 1;
        let id = IncidentId(inner.next_incident);
        let row = IncidentRecord {
            id,
            account,
            incident: *incident,
        };
        let tx = Transition::open(*incident, id.get(), *state, account, outbox).map_err(backend)?;
        let alert = self.commit(&mut inner, tx, outbox, row).await?;
        Ok((row, alert))
    }

    async fn resolve_incident(
        &self,
        id: MonitorId,
        at: Timestamp,
        state: &MonitorState,
        on: Option<LocationId>,
        outbox: Option<&NewOutbox>,
    ) -> Result<(Option<IncidentRecord>, Option<OutboxId>)> {
        if on.is_some() {
            return Err(StorageError::Conflict(ConflictKind::NotAssigned));
        }
        let mut inner = self.inner.lock().await;
        let account = inner.account(id)?;
        let Some((target, number, mut incident)) = inner.overlay.open.get(&id).copied() else {
            inner.overlay.states.insert(id, *state);
            drop(self.writer.append(
                self.clock.now(),
                Body::State {
                    monitor: id,
                    state: *state,
                },
            ));
            return Ok((None, None));
        };
        let tx =
            Transition::resolve(incident, target, at, *state, account, outbox).map_err(backend)?;
        incident.resolve(at.max(incident.started_at));
        let row = IncidentRecord {
            id: IncidentId(number),
            account,
            incident,
        };
        let alert = self.commit(&mut inner, tx, outbox, row).await?;
        Ok((Some(row), alert))
    }

    async fn fence_outbox(
        &self,
        id: OutboxId,
        owner: &SenderId,
        token: &ClaimToken,
        _now: Timestamp,
    ) -> Result<bool> {
        let inner = self.inner.lock().await;
        Ok(inner.outbox.held(id, owner, token)
            && self.permit.as_ref().is_none_or(|permit| permit.valid()))
    }

    async fn outbox_sent(
        &self,
        id: OutboxId,
        owner: &SenderId,
        token: &ClaimToken,
        now: Timestamp,
    ) -> Result<bool> {
        let mut inner = self.inner.lock().await;
        let Some(body) = inner.outbox.finish(id, owner, token) else {
            return Ok(false);
        };
        if let Err(e) = self.writer.append(now, body).await {
            inner.failed(e);
        }
        Ok(true)
    }

    async fn claim_outbox(
        &self,
        owner: &SenderId,
        epoch: Option<u64>,
        token: &ClaimToken,
        now: Timestamp,
        limit: u32,
    ) -> Result<OutboxClaim> {
        let mut inner = self.inner.lock().await;
        let Inner {
            outbox, overlay, ..
        } = &mut *inner;
        outbox.claim(owner, epoch, token, now, limit, overlay)
    }

    async fn outbox_progress(&self, id: OutboxId) -> Result<OutboxProgress> {
        let inner = self.inner.lock().await;
        let (reference, _) = inner.outbox.lookup(id)?;
        let mut progress = inner
            .overlay
            .progress
            .get(&reference)
            .cloned()
            .unwrap_or_default();
        drop(inner);
        if let Ref::Db(db) = reference {
            match self.standby.outbox_progress(OutboxId(db)).await {
                Ok(saved) => {
                    progress.channels.extend(saved.channels);
                    progress.subscribers.extend(saved.subscribers);
                }
                Err(e) if progress.channels.is_empty() && progress.subscribers.is_empty() => {
                    return Err(e);
                }
                Err(error) => {
                    // The engine retries this lookup once per attempt and
                    // caches the result for the whole alert. Let it retry
                    // transient failures, but on the last attempt retain
                    // the recipients the journal already proves.
                    let mut inner = self.inner.lock().await;
                    let failures = inner.progress_failures.entry(id).or_default();
                    *failures += 1;
                    if *failures < self.progress_attempts.get().copied().unwrap_or(1) {
                        return Err(error);
                    }
                    tracing::warn!(%error, outbox = db, "standby delivery history unavailable, using journal progress");
                }
            }
        }
        self.inner.lock().await.progress_failures.remove(&id);
        Ok(progress)
    }

    async fn record_delivery(&self, d: &NewDelivery) -> Result<()> {
        let mut inner = self.inner.lock().await;
        let (alert, account) = inner
            .outbox
            .lookup(d.outbox.ok_or(StorageError::NotFound)?)?;
        if d.account != account {
            return Err(StorageError::NotFound);
        }
        let key = match &d.key {
            Some(k) => Key::from_bytes(*k.as_bytes()),
            None => Key::random().ok_or(StorageError::Invalid("no journal randomness"))?,
        };
        if inner.overlay.deliveries.contains(&key) {
            return Ok(());
        }
        let ack = self.writer.append(
            d.at,
            Body::Delivery {
                key,
                alert,
                channel: d.channel.map(|c| c.get()),
                subscriber: d.subscriber.map(|s| s.get()),
                kind: d.channel_kind.clone(),
                event: d.event.clone(),
                ok: d.ok,
                error_code: d.error_code.clone(),
                epoch: d.lease_epoch,
            },
        );
        if d.error_code.as_deref() == Some("standby_email_limit")
            && let Err(error) = ack.await
        {
            inner.failed(&error);
            return Err(backend(error));
        }
        inner.overlay.deliveries.insert(key);
        if d.ok || d.error_code.as_deref() == Some("standby_email_limit") {
            let progress = inner.overlay.progress.entry(alert).or_default();
            progress.channels.extend(d.channel);
            progress.subscribers.extend(d.subscriber);
            if d.ok && d.channel_kind == EMAIL_KIND {
                let n = inner
                    .overlay
                    .emails
                    .entry((account, month_bounds(d.at).0))
                    .or_default();
                *n = n.saturating_add(1);
            }
        }
        Ok(())
    }

    async fn monthly_emails(&self, account: AccountId, at: Timestamp) -> Result<u32> {
        let saved = self
            .standby
            .count_monthly_deliveries(account, EMAIL_KIND, at)
            .await?;
        let inner = self.inner.lock().await;
        Ok(saved.saturating_add(
            inner
                .overlay
                .emails
                .get(&(account, month_bounds(at).0))
                .copied()
                .unwrap_or_default(),
        ))
    }

    async fn monitor_channels(&self, account: AccountId, id: MonitorId) -> Result<Vec<Channel>> {
        self.standby.monitor_channels(account, id).await
    }
    async fn current_maintenance(&self, now: Timestamp) -> Result<Vec<MaintenanceWindow>> {
        self.standby.current_maintenance(now).await
    }
    async fn monitor_subscribers(&self, monitor: MonitorId) -> Result<Vec<SubscriberTarget>> {
        self.standby.monitor_subscribers(monitor).await
    }
    async fn server_secret(&self, name: &str, _candidate: &[u8]) -> Result<Vec<u8>> {
        if name != SUBSCRIBER_LINK_SECRET {
            return Err(StorageError::NotFound);
        }
        self.subscriber_links.clone().ok_or(StorageError::NotFound)
    }
    async fn newest_result_at(&self, monitor: MonitorId) -> Result<Option<Timestamp>> {
        self.standby.newest_result_at(monitor).await
    }

    // No maintenance-start announcements, pruning or agent writes on B.
    async fn claim_maintenance_start(
        &self,
        _: MaintenanceId,
        _: Timestamp,
        _: Timestamp,
    ) -> Result<bool> {
        Ok(false)
    }
    async fn maintenance_subscribers(&self, _: MaintenanceId) -> Result<Vec<SubscriberTarget>> {
        Ok(vec![])
    }
    async fn agent_liveness(&self) -> Result<Vec<AgentLiveness>> {
        Ok(vec![])
    }
    async fn set_agent_offline(&self, _: LocationId, _: AgentMark) -> Result<bool> {
        Ok(false)
    }
    async fn prune_outbox(&self, _: Timestamp) -> Result<OutboxPruned> {
        Ok(OutboxPruned::default())
    }
    async fn prune_results(&self, _: Timestamp) -> Result<u64> {
        Ok(0)
    }
    async fn prune_rollups(&self, _: Timestamp) -> Result<u64> {
        Ok(0)
    }
    async fn prune_deliveries(&self, _: Timestamp) -> Result<u64> {
        Ok(0)
    }
    async fn prune_sessions(&self, _: Timestamp) -> Result<u64> {
        Ok(0)
    }
    async fn prune_agent_batches(&self, _: Timestamp) -> Result<u64> {
        Ok(0)
    }
    async fn prune_unconfirmed_subscribers(&self, _: Timestamp) -> Result<u64> {
        Ok(0)
    }
}
