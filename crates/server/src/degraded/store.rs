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
use uptimefish_spool::{Body, Key, Ref, Writer};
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

fn runnable(row: &MonitorRecord) -> bool {
    row.location.is_none() && !matches!(row.monitor.check, Check::Heartbeat(_))
}

pub(crate) struct JournalStore {
    standby: Arc<dyn Storage>,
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
    next_incident: u64,
    outbox: Outbox,
    progress_failures: HashMap<OutboxId, u32>,
    errors: u64,
}

impl Inner {
    // Once the spool fails it cannot accept further transitions. Keep
    // alerting from memory, reporting the resulting durability gap.
    fn failed(&mut self, error: impl std::fmt::Display) {
        self.errors = self.errors.saturating_add(1);
        tracing::error!(%error, journal_errors=self.errors, "journal write failed, continuing in memory");
    }

    fn account(&self, id: MonitorId) -> Result<AccountId> {
        self.accounts
            .get(&id)
            .copied()
            .ok_or(StorageError::NotFound)
    }
}

impl JournalStore {
    /// Supply only outstanding standby rows and the existing link secret.
    /// Storage::server_secret would try to insert on the read-only replica.
    pub(crate) async fn load(
        standby: Arc<dyn Storage>,
        writer: Writer,
        clock: Arc<dyn Clock>,
        subscriber_links: Option<Vec<u8>>,
        rows: Vec<OutboxEntry>,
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
        // WAL replay can remove an incident after the outbox snapshot.
        // Discard only that stale row. Backend failures remain retryable.
        let mut current = Vec::with_capacity(rows.len());
        for row in rows {
            if let Some(id) = row.incident {
                let incident = match standby.incident(row.account, id).await {
                    Ok(record) => record.incident,
                    Err(StorageError::NotFound) => continue,
                    Err(e) => return Err(e),
                };
                if !incident.is_open() {
                    overlay.resolved.insert(Ref::Db(id.get()));
                }
            }
            current.push(row);
        }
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
            standby,
            writer,
            clock,
            subscriber_links,
            progress_attempts: OnceLock::new(),
            inner: Mutex::new(Inner {
                overlay,
                accounts: HashMap::new(),
                baseline: BTreeMap::new(),
                next_incident,
                outbox,
                progress_failures: HashMap::new(),
                errors,
            }),
        };
        store.active_monitors_with_states().await?;
        Ok(store)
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

    pub(crate) async fn seal(self) -> Result<()> {
        self.writer.seal().await.map_err(backend)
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
}

#[async_trait]
impl EngineStore for JournalStore {
    async fn active_monitors_with_states(
        &self,
    ) -> Result<Vec<(MonitorRecord, Option<MonitorState>)>> {
        let mut rows = self.standby.active_monitors_with_states().await?;
        rows.retain(|(r, _)| runnable(r));
        // Replication can make more monitors runnable after entry. Load
        // their baseline and incident together before exposing them to the
        // engine. Never hold the journal lock during a standby read.
        let new = {
            let inner = self.inner.lock().await;
            rows.iter()
                .filter_map(|(record, state)| {
                    let id = record.monitor.id;
                    (!inner.accounts.contains_key(&id)).then_some((id, record.account, *state))
                })
                .collect::<Vec<_>>()
        };
        let mut additions = Vec::with_capacity(new.len());
        for (id, account, state) in new {
            let incident = if state.is_some_and(|s| {
                s.outage_since.is_some() || s.status == uptimefish_core::Status::Down
            }) {
                self.standby.open_incident_for(account, id).await?
            } else {
                None
            };
            additions.push((id, account, state, incident));
        }
        let mut inner = self.inner.lock().await;
        for (id, account, state, incident) in additions {
            if inner.accounts.contains_key(&id) {
                continue;
            }
            inner.accounts.insert(id, account);
            if let Some(state) = state {
                inner.baseline.insert(id, state);
            }
            if let Some(row) = incident {
                let target = Ref::Db(row.id.get());
                if !inner.overlay.resolved.contains(&target) {
                    inner
                        .overlay
                        .open
                        .entry(id)
                        .or_insert((target, row.id.get(), row.incident));
                }
            }
        }
        rows.retain(|(r, _)| inner.accounts.get(&r.monitor.id) == Some(&r.account));
        for (r, state) in &mut rows {
            // Refresh configuration, but keep the state and incident
            // pair loaded on first observation until this engine changes it.
            *state = inner
                .overlay
                .states
                .get(&r.monitor.id)
                .or_else(|| inner.baseline.get(&r.monitor.id))
                .copied();
        }
        Ok(rows)
    }

    async fn monitor(
        &self,
        account: Option<AccountId>,
        id: MonitorId,
    ) -> Result<Option<MonitorRecord>> {
        let Some(owner) = self.inner.lock().await.accounts.get(&id).copied() else {
            return Ok(None);
        };
        if account.is_some_and(|a| a != owner) {
            return Ok(None);
        }
        match self.standby.monitor(owner, id).await {
            Ok(r) if runnable(&r) && (account.is_some() || !r.monitor.paused) => Ok(Some(r)),
            Ok(_) | Err(StorageError::NotFound) => Ok(None),
            Err(e) => Err(e),
        }
    }

    async fn state(&self, account: AccountId, id: MonitorId) -> Result<Option<MonitorState>> {
        let inner = self.inner.lock().await;
        if inner.accounts.get(&id) != Some(&account) {
            return Ok(None);
        }
        Ok(inner
            .overlay
            .states
            .get(&id)
            .or_else(|| inner.baseline.get(&id))
            .copied())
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
        self.append_result(result).await
    }

    async fn save_state(&self, id: MonitorId, state: &MonitorState) -> Result<()> {
        let mut inner = self.inner.lock().await;
        inner.account(id)?;
        inner.overlay.states.insert(id, *state);
        drop(self.writer.append(
            self.clock.now(),
            Body::State {
                monitor: id,
                state: *state,
            },
        ));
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
        Ok(self.inner.lock().await.outbox.held(id, owner, token))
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
        if !inner.overlay.deliveries.insert(key) {
            return Ok(());
        }
        if d.ok {
            let progress = inner.overlay.progress.entry(alert).or_default();
            progress.channels.extend(d.channel);
            progress.subscribers.extend(d.subscriber);
            if d.channel_kind == EMAIL_KIND {
                let n = inner
                    .overlay
                    .emails
                    .entry((account, month_bounds(d.at).0))
                    .or_default();
                *n = n.saturating_add(1);
            }
        }
        drop(self.writer.append(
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
        ));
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
