//! Engine scenarios under paused Tokio time, with an in-memory store and
//! scripted checker and notifier. No network I/O, so every run is
//! deterministic. `tests/` covers the real checker, dispatcher and SQLite.

use std::collections::{HashMap, VecDeque};
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use uptimefish_core::schedule::{first_due, slot_start};
use uptimefish_core::{
    Check, CheckResult, Failure, HeartbeatCheck, HttpCheck, Incident, Interval, Limits, LocationId,
    Monitor, MonitorId, MonitorState, Outcome, Status, Timestamp,
};
use uptimefish_notify::{ChannelConfig, DeliveryError, Event, EventKind, OutgoingEmail};
use uptimefish_storage::{
    AccountId, Agent, AgentLiveness, AgentMark, Channel, ChannelId, ClaimToken, ConflictKind,
    DELIVERY_LOG_RETRIES, ExpiredAlert, IncidentId, IncidentRecord, MaintenanceId,
    MaintenanceWindow, MonitorRecord, NewDelivery, NewOutbox, OUTBOX_REPLAY_WINDOW, OutboxClaim,
    OutboxEntry, OutboxEvent, OutboxId, OutboxProgress, OutboxPruned, Result, SenderId,
    StatusPageId, StorageError, Subscriber, SubscriberId, SubscriberTarget, SupersededAlert,
};
use url::Url;

use crate::HAND_OVER_DRAIN;
use crate::engine::Tasks;
use crate::handle::Counters;
use crate::monitor_task::{Loaded, PING_READ_TIMEOUT};
use crate::ports::Probe;
use crate::resync::Plan;
use crate::store::Store;
use crate::{
    CancellationToken, Clock, Engine, EngineConfig, EngineError, EngineHandle, MONITOR_RESYNC,
    MonotonicClock,
};
use uptimefish_notify::Notifier;

const T0: i64 = 1_800_000_000_000;
const ACCOUNT: AccountId = AccountId(1);
const SEC: Duration = Duration::from_secs(1);

fn ts(ms: i64) -> Timestamp {
    Timestamp::from_unix_millis(ms)
}

fn down() -> Outcome {
    Outcome::Down {
        failure: Failure::Status { code: 503 },
    }
}

fn up() -> Outcome {
    Outcome::Up { status: Some(200) }
}

// ---------------------------------------------------------------------------
// Fakes

#[derive(Default)]
struct StoreInner {
    resume_at: Option<Timestamp>,
    monitors: HashMap<MonitorId, MonitorRecord>,
    states: HashMap<MonitorId, MonitorState>,
    results: Vec<CheckResult>,
    incidents: Vec<IncidentRecord>,
    channels: HashMap<MonitorId, Vec<Channel>>,
    deliveries: Vec<NewDelivery>,
    /// Upcoming `open_incident` calls to fail with a backend error.
    fail_open_incident: u32,
    /// `open_incident` calls never return while this is set, as when the
    /// write waits on a lock an idle transaction holds.
    hang_open_incident: bool,
    /// Upcoming `monitor_channels` calls to fail with a backend error.
    fail_channels: u32,
    /// Upcoming `monitor` calls to fail with a backend error.
    fail_monitor: u32,
    /// Upcoming `monitor` calls that never return.
    hang_monitor: u32,
    /// How long the next `monitor` call takes before it reads.
    slow_monitor: Duration,
    /// Commit a pause just after the next single-monitor snapshot.
    pause_after_read: bool,
    /// Upcoming `resolve_incident` calls to fail with a backend error.
    fail_resolve: u32,
    /// Upcoming `open_incident` calls that commit and then fail with a
    /// backend error, as if the reply were lost.
    lose_open_replies: u32,
    /// Upcoming `resolve_incident` calls that commit and then fail with a
    /// backend error, as if the reply were lost.
    lose_resolve_replies: u32,
    /// Upcoming `append_result` calls to fail with a backend error.
    fail_append: u32,
    /// Upcoming `record_observation` calls to fail with a backend error,
    /// writing neither the result nor the state.
    fail_record: u32,
    /// A monitor whose next `record_observation` call fails with a backend
    /// error, writing nothing.
    fail_record_for: Option<MonitorId>,
    /// Moves the monitor to the server right after the next incident write
    /// for an agent's result commits, as another node might.
    move_after_transition: bool,
    /// How long each `append_result` call takes.
    append_delay: Duration,
    /// Emails sent this month before the test started.
    prior_emails: u32,
    interrupt_on_count: Option<Arc<TestClock>>,
    /// How long the next `record_delivery` of a sent email takes, after the
    /// email is already in the log.
    slow_email_log: Option<Duration>,
    /// Upcoming `record_delivery` calls to fail with a backend error.
    fail_deliveries: u32,
    /// Upcoming `record_delivery` calls that store the entry and then fail
    /// with a backend error, as if the reply were lost.
    lose_delivery_replies: u32,
    pruned: Vec<(&'static str, Timestamp)>,
    /// Results stored as maintenance.
    maintenance_results: Vec<CheckResult>,
    /// Those of `results` stored as beyond the schedule.
    extra_results: Vec<CheckResult>,
    windows: Vec<MaintenanceWindow>,
    /// How long reading the maintenance windows takes.
    maintenance_delay: Duration,
    /// Reads of the maintenance windows so far.
    maintenance_reads: u32,
    /// Upcoming reads of the maintenance windows to fail.
    fail_maintenance: u32,
    /// Upcoming maintenance start claims to refuse.
    refuse_claims: u32,
    /// How long the next maintenance start claim takes.
    slow_claim: Duration,
    /// A window to move, to these times, right after the next read.
    move_after_read: Option<(MaintenanceId, Timestamp, Timestamp)>,
    /// Confirmed subscribers and the monitors their pages list.
    subscribers: Vec<(Vec<MonitorId>, SubscriberTarget)>,
    secret: Option<Vec<u8>>,
    /// How long loading the monitors at startup takes.
    startup_delay: Duration,
    /// How long each `save_state` call takes.
    save_delay: Duration,
    /// Agents, for the offline watcher.
    agents: Vec<AgentLiveness>,
    /// Every `set_agent_offline` call that changed a mark.
    agent_marks: Vec<(LocationId, Option<Timestamp>)>,
    /// Upcoming `newest_result_at` calls to fail with a backend error.
    fail_newest: u32,
    /// Reads of every active monitor so far, at startup and reconciling.
    monitors_reads: u32,
    /// Upcoming reads of every active monitor to fail.
    fail_monitors_read: u32,
    /// Reads of one monitor so far.
    monitor_reads: u32,
    /// How long a read of every active monitor takes to return after it
    /// takes its snapshot.
    read_lag: Duration,
    /// Alert outbox rows, by id from 1.
    outbox: Vec<OutboxRow>,
    /// Fence checks so far.
    fences: u32,
    /// Upcoming fence checks to fail with a backend error.
    fail_fences: u32,
    /// Upcoming fence checks that never return, as when the check waits
    /// on a row lock another transaction holds.
    hang_fences: u32,
    /// `outbox_sent` calls so far.
    sent_calls: u32,
    /// Upcoming `outbox_sent` calls to fail with a backend error.
    fail_outbox_sent: u32,
    /// Rows are taken over by another process as soon as they commit.
    take_over_rows: bool,
    /// The process, epoch and time of every claim recorded, by token.
    claims: HashMap<ClaimToken, (SenderId, Option<u64>)>,
    /// The token of every `claim_outbox` call, in order.
    claim_calls: Vec<ClaimToken>,
    /// Upcoming `claim_outbox` calls to fail with a backend error, writing
    /// nothing.
    fail_claims: u32,
    /// Upcoming `claim_outbox` calls that commit and then fail with a
    /// backend error, as if the reply were lost.
    lose_claim_replies: u32,
    /// The most rows a claim takes, in place of the caller's limit.
    claim_limit: Option<u32>,
    /// Rows another transaction holds, so a claim skips them but counts
    /// them as pending, as on Postgres.
    locked_rows: Vec<OutboxId>,
    /// `outbox_progress` reads so far.
    progress_reads: u32,
    /// Upcoming `outbox_progress` reads to fail with a backend error.
    fail_progress: u32,
    local_progress: OutboxProgress,
    /// How long the next `claim_outbox` call takes.
    slow_outbox_claim: Duration,
}

/// An alert outbox row, as storage keeps it.
#[derive(Debug, Clone)]
struct OutboxRow {
    id: OutboxId,
    monitor: MonitorId,
    incident: Option<IncidentId>,
    event: &'static str,
    /// What it announces, and from when.
    kind: OutboxEvent,
    started_at: Timestamp,
    draft: NewOutbox,
    /// The current hold, as a claim would change it.
    owner: SenderId,
    epoch: Option<u64>,
    token: ClaimToken,
    claims: u32,
    /// When it was written or last claimed.
    claimed_at: Timestamp,
    sent_at: Option<Timestamp>,
    expired_at: Option<Timestamp>,
    superseded_at: Option<Timestamp>,
}

impl OutboxRow {
    /// As a claim reports it superseded.
    fn superseded(&self) -> SupersededAlert {
        SupersededAlert {
            id: self.id,
            monitor: self.monitor,
            incident: self.incident.expect("a superseded down has its incident"),
            created_at: self.draft.created_at,
        }
    }

    /// As storage returns it.
    fn entry(&self) -> OutboxEntry {
        OutboxEntry {
            id: self.id,
            account: ACCOUNT,
            monitor: self.monitor,
            incident: self.incident,
            event: self.kind,
            monitor_name: self.draft.monitor_name.clone(),
            monitor_target: self.draft.monitor_target.clone(),
            started_at: self.started_at,
            created_at: self.draft.created_at,
            raised_epoch: self.draft.raised_epoch,
            owner: self.owner.clone(),
            owner_epoch: self.epoch,
            claim: self.token.clone(),
            claimed_at: self.claimed_at,
            claims: self.claims,
            sent_at: self.sent_at,
            expired_at: self.expired_at,
            superseded_at: self.superseded_at,
        }
    }
}

impl StoreInner {
    /// Writes `draft`, if any, as storage does in the transition's
    /// transaction.
    fn write_outbox(
        &mut self,
        monitor: MonitorId,
        incident: Option<IncidentId>,
        kind: OutboxEvent,
        started_at: Timestamp,
        draft: Option<&NewOutbox>,
    ) -> Option<OutboxId> {
        let draft = draft?;
        let event = kind.name();
        let id = OutboxId(self.outbox.len() as u64 + 1);
        let (owner, token) = if self.take_over_rows {
            (
                SenderId::new("b:other").unwrap(),
                ClaimToken::new("c:other").unwrap(),
            )
        } else {
            (draft.owner.clone(), draft.claim.clone())
        };
        self.outbox.push(OutboxRow {
            id,
            monitor,
            incident,
            event,
            kind,
            started_at,
            draft: draft.clone(),
            owner,
            epoch: draft.raised_epoch,
            token,
            claims: 1,
            claimed_at: draft.created_at,
            sent_at: None,
            expired_at: None,
            superseded_at: None,
        });
        Some(id)
    }

    /// A claim, as storage makes it (see `Storage::claim_outbox`), without
    /// its locks: rows in `locked_rows` are skipped and left pending.
    fn claim(
        &mut self,
        owner: &SenderId,
        epoch: Option<u64>,
        token: &ClaimToken,
        now: Timestamp,
        limit: u32,
    ) -> Result<OutboxClaim> {
        if epoch.is_some_and(|epoch| i64::try_from(epoch).is_err()) {
            return Err(StorageError::Invalid("the epoch is too large"));
        }
        let cutoff = Timestamp::from_unix_millis(
            now.as_unix_millis() - OUTBOX_REPLAY_WINDOW.as_millis() as i64,
        );
        let ours = |row: &OutboxRow| &row.owner == owner;
        let open = |row: &OutboxRow| row.sent_at.is_none() && row.expired_at.is_none();
        let may_take = |row: &OutboxRow| match (epoch, row.epoch) {
            (Some(mine), Some(theirs)) => theirs < mine,
            _ => true,
        };
        // As storage reads it after every claim, a retry's included:
        // whether rows remain that this owner and epoch could take or
        // expire.
        let pending = |outbox: &[OutboxRow]| {
            outbox.iter().any(|row| {
                open(row) && !ours(row) && (row.draft.created_at < cutoff || may_take(row))
            })
        };
        if let Some(made) = self.claims.get(token) {
            if made != &(owner.clone(), epoch) {
                return Err(StorageError::Conflict(ConflictKind::ClaimToken));
            }
            // A retry: what the claim still holds, unchanged.
            let held: Vec<&OutboxRow> = self
                .outbox
                .iter()
                .filter(|r| &r.token == token && (r.sent_at.is_none() || r.superseded_at.is_some()))
                .collect();
            return Ok(OutboxClaim {
                claimed: held
                    .iter()
                    .filter(|r| r.sent_at.is_none() && r.expired_at.is_none() && ours(r))
                    .map(|r| r.entry())
                    .collect(),
                expired: held
                    .iter()
                    .filter(|r| r.expired_at.is_some())
                    .map(|r| ExpiredAlert {
                        id: r.id,
                        monitor: r.monitor,
                        event: r.event,
                        created_at: r.draft.created_at,
                    })
                    .collect(),
                superseded: held
                    .iter()
                    .filter(|r| r.superseded_at.is_some())
                    .map(|r| r.superseded())
                    .collect(),
                more_pending: pending(&self.outbox),
            });
        }
        self.claims.insert(token.clone(), (owner.clone(), epoch));
        let locked = self.locked_rows.clone();
        let mut claim = OutboxClaim::default();
        for row in &mut self.outbox {
            if open(row) && !ours(row) && row.draft.created_at < cutoff && !locked.contains(&row.id)
            {
                row.expired_at = Some(now);
                row.token = token.clone();
                claim.expired.push(ExpiredAlert {
                    id: row.id,
                    monitor: row.monitor,
                    event: row.event,
                    created_at: row.draft.created_at,
                });
            }
        }
        // A down whose incident is resolved is never taken: it is marked
        // superseded once the takeover is done.
        let incidents = &self.incidents;
        let covered = |row: &OutboxRow| {
            row.event == "down"
                && row.incident.is_some_and(|incident| {
                    incidents
                        .iter()
                        .any(|r| r.id == incident && !r.incident.is_open())
                })
        };
        let due = |row: &OutboxRow| {
            open(row)
                && !ours(row)
                && may_take(row)
                && row.draft.created_at >= cutoff
                && !locked.contains(&row.id)
        };
        let limit = self.claim_limit.unwrap_or(limit) as usize;
        for row in &mut self.outbox {
            if claim.claimed.len() == limit {
                break;
            }
            if due(row) && !covered(row) {
                row.owner = owner.clone();
                row.epoch = epoch;
                row.token = token.clone();
                row.claims += 1;
                row.claimed_at = now;
                claim.claimed.push(row.entry());
            }
        }
        for row in &mut self.outbox {
            if due(row) && covered(row) {
                row.sent_at = Some(now);
                row.superseded_at = Some(now);
                row.token = token.clone();
                claim.superseded.push(row.superseded());
            }
        }
        claim.more_pending = pending(&self.outbox);
        Ok(claim)
    }

    /// The row, if `owner` holds it under `token` and it is unsent and
    /// unexpired.
    fn held(
        &mut self,
        id: OutboxId,
        owner: &SenderId,
        token: &ClaimToken,
    ) -> Option<&mut OutboxRow> {
        self.outbox
            .iter_mut()
            .find(|row| row.id == id && &row.owner == owner && &row.token == token)
            .filter(|row| row.sent_at.is_none() && row.expired_at.is_none())
    }
}

/// Whether `results` already holds this agent result, which storage keeps
/// once. Node results are never duplicates.
/// As storage does: an agent's result is skipped when the agent already has
/// one, maintenance or not, in the same schedule slot of the monitor's
/// interval.
fn already_stored(inner: &StoreInner, result: &CheckResult) -> bool {
    if !result.location.is_agent() {
        return false;
    }
    let Some(record) = inner.monitors.get(&result.monitor) else {
        return false;
    };
    let slot = |at| slot_start(result.monitor, record.monitor.interval, at);
    inner
        .results
        .iter()
        .chain(&inner.maintenance_results)
        .any(|r| {
            r.monitor == result.monitor
                && r.location == result.location
                && slot(r.started_at) == slot(result.started_at)
        })
}

#[derive(Default)]
struct FakeStore(Mutex<StoreInner>);

/// As storage does: a write for an agent's result needs the monitor, if it
/// still exists, to run from that agent still.
fn check_assigned(s: &StoreInner, monitor: MonitorId, on: LocationId) -> Result<()> {
    if !on.is_agent() {
        return Ok(());
    }
    match s.monitors.get(&monitor) {
        Some(record) if record.location != Some(on) => {
            Err(StorageError::Conflict(ConflictKind::NotAssigned))
        }
        _ => Ok(()),
    }
}

impl FakeStore {
    fn with<T>(&self, f: impl FnOnce(&mut StoreInner) -> T) -> T {
        f(&mut self.0.lock().unwrap())
    }

    fn save(inner: &mut StoreInner, id: MonitorId, state: &MonitorState) {
        inner.states.insert(id, *state);
    }

    /// Appends a result, checking an agent's assignment if `guarded`.
    async fn append(&self, result: &CheckResult, guarded: bool) -> Result<()> {
        let delay = self.with(|s| s.append_delay);
        tokio::time::sleep(delay).await;
        self.with(|s| {
            if s.fail_append > 0 {
                s.fail_append -= 1;
                return Err(backend());
            }
            if guarded {
                check_assigned(s, result.monitor, result.location)?;
            }
            if s.monitors.contains_key(&result.monitor) && !already_stored(s, result) {
                s.results.push(result.clone());
            }
            Ok(())
        })
    }

    /// Does what [`StoreInner::move_after_transition`] asks, if anything.
    fn moved_after_transition(inner: &mut StoreInner, id: MonitorId, on: Option<LocationId>) {
        if on.is_some()
            && std::mem::take(&mut inner.move_after_transition)
            && let Some(record) = inner.monitors.get_mut(&id)
        {
            record.location = None;
        }
    }

    fn incidents(&self) -> Vec<Incident> {
        self.with(|s| s.incidents.iter().map(|r| r.incident).collect())
    }

    fn state(&self, id: u64) -> MonitorState {
        self.with(|s| s.states.get(&MonitorId(id)).copied().unwrap_or_default())
    }

    fn results(&self, id: u64) -> Vec<CheckResult> {
        self.with(|s| {
            s.results
                .iter()
                .filter(|r| r.monitor == MonitorId(id))
                .cloned()
                .collect()
        })
    }

    /// (channel, event, ok, code) for every logged delivery.
    fn deliveries(&self) -> Vec<(u64, String, bool, Option<String>)> {
        self.with(|s| {
            s.deliveries
                .iter()
                .map(|d| {
                    (
                        d.channel.map_or(0, |c| c.get()),
                        d.event.clone(),
                        d.ok,
                        d.error_code.clone(),
                    )
                })
                .collect()
        })
    }

    fn edit(&self, id: u64, f: impl FnOnce(&mut Monitor)) {
        self.with(|s| f(&mut s.monitors.get_mut(&MonitorId(id)).unwrap().monitor));
    }

    /// Edits a monitor as the API on another node does: the change is
    /// stored, with a new `updated_at`, and never reported to this engine.
    fn edit_elsewhere(&self, id: u64, f: impl FnOnce(&mut Monitor)) {
        self.with(|s| {
            let record = s.monitors.get_mut(&MonitorId(id)).unwrap();
            f(&mut record.monitor);
            record.updated_at = ts(record.updated_at.as_unix_millis() + 1);
        });
    }

    /// (reads of every active monitor, reads of one monitor) so far.
    fn reads(&self) -> (u32, u32) {
        self.with(|s| (s.monitors_reads, s.monitor_reads))
    }
}

fn backend() -> StorageError {
    StorageError::Backend("injected failure".into())
}

#[async_trait]
impl Store for FakeStore {
    async fn heartbeats_resume_at(&self) -> Result<Option<Timestamp>> {
        Ok(self.with(|s| s.resume_at))
    }

    async fn active_monitors_with_states(
        &self,
    ) -> Result<Vec<(MonitorRecord, Option<MonitorState>)>> {
        let delay = self.with(|s| {
            s.monitors_reads += 1;
            s.startup_delay
        });
        tokio::time::sleep(delay).await;
        let (read, lag) = self.with(|s| {
            if s.fail_monitors_read > 0 {
                s.fail_monitors_read -= 1;
                return (Err(backend()), Duration::ZERO);
            }
            let read = s
                .monitors
                .values()
                .filter(|r| !r.monitor.paused)
                .map(|r| (r.clone(), s.states.get(&r.monitor.id).copied()))
                .collect();
            (Ok(read), s.read_lag)
        });
        tokio::time::sleep(lag).await;
        read
    }

    async fn monitor(
        &self,
        account: Option<AccountId>,
        id: MonitorId,
    ) -> Result<Option<MonitorRecord>> {
        let hang = self.with(|s| {
            s.monitor_reads += 1;
            let hang = s.hang_monitor > 0;
            s.hang_monitor = s.hang_monitor.saturating_sub(1);
            hang
        });
        if hang {
            std::future::pending::<()>().await;
        }
        let delay = self.with(|s| std::mem::take(&mut s.slow_monitor));
        tokio::time::sleep(delay).await;
        self.with(|s| {
            if s.fail_monitor > 0 {
                s.fail_monitor -= 1;
                return Err(backend());
            }
            let snapshot = s.monitors.get(&id).cloned().filter(|r| match account {
                Some(account) => r.account == account,
                None => !r.monitor.paused,
            });
            if std::mem::take(&mut s.pause_after_read) {
                s.monitors.get_mut(&id).unwrap().monitor.paused = true;
            }
            Ok(snapshot)
        })
    }

    async fn state(&self, _account: AccountId, id: MonitorId) -> Result<Option<MonitorState>> {
        Ok(self.with(|s| s.states.get(&id).copied()))
    }

    async fn append_result(&self, result: &CheckResult) -> Result<()> {
        self.append(result, true).await
    }

    async fn append_applied_result(&self, result: &CheckResult) -> Result<()> {
        self.append(result, false).await
    }

    async fn save_state(&self, id: MonitorId, state: &MonitorState) -> Result<()> {
        let delay = self.with(|s| s.save_delay);
        tokio::time::sleep(delay).await;
        self.with(|s| Self::save(s, id, state));
        Ok(())
    }

    async fn record_observation(&self, result: &CheckResult, state: &MonitorState) -> Result<()> {
        self.with(|s| {
            if s.fail_record > 0 {
                s.fail_record -= 1;
                return Err(backend());
            }
            if s.fail_record_for == Some(result.monitor) {
                s.fail_record_for = None;
                return Err(backend());
            }
            check_assigned(s, result.monitor, result.location)?;
            if !s.monitors.contains_key(&result.monitor) {
                return Err(StorageError::NotFound);
            }
            if !already_stored(s, result) {
                s.results.push(result.clone());
            }
            Self::save(s, result.monitor, state);
            Ok(())
        })
    }

    async fn open_incident(
        &self,
        incident: &Incident,
        state: &MonitorState,
        on: Option<LocationId>,
        outbox: Option<&NewOutbox>,
    ) -> Result<(IncidentRecord, Option<OutboxId>)> {
        if self.with(|s| s.hang_open_incident) {
            std::future::pending::<()>().await;
        }
        self.with(|s| {
            if s.fail_open_incident > 0 {
                s.fail_open_incident -= 1;
                return Err(backend());
            }
            if let Some(on) = on {
                check_assigned(s, incident.monitor, on)?;
            }
            let open = s
                .incidents
                .iter()
                .any(|r| r.incident.monitor == incident.monitor && r.incident.is_open());
            if open {
                return Err(StorageError::Conflict(ConflictKind::OpenIncident));
            }
            let record = IncidentRecord {
                id: IncidentId(s.incidents.len() as u64 + 1),
                account: ACCOUNT,
                incident: *incident,
            };
            s.incidents.push(record);
            let row = s.write_outbox(
                incident.monitor,
                Some(record.id),
                OutboxEvent::Down {
                    cause: incident.cause,
                },
                incident.started_at,
                outbox,
            );
            Self::save(s, incident.monitor, state);
            Self::moved_after_transition(s, incident.monitor, on);
            if s.lose_open_replies > 0 {
                s.lose_open_replies -= 1;
                return Err(backend());
            }
            Ok((record, row))
        })
    }

    async fn resolve_incident(
        &self,
        id: MonitorId,
        at: Timestamp,
        state: &MonitorState,
        on: Option<LocationId>,
        outbox: Option<&NewOutbox>,
    ) -> Result<(Option<IncidentRecord>, Option<OutboxId>)> {
        self.with(|s| {
            if s.fail_resolve > 0 {
                s.fail_resolve -= 1;
                return Err(backend());
            }
            if let Some(on) = on {
                check_assigned(s, id, on)?;
            }
            Self::save(s, id, state);
            Self::moved_after_transition(s, id, on);
            let resolved = s
                .incidents
                .iter_mut()
                .find(|r| r.incident.monitor == id && r.incident.is_open())
                .map(|open| {
                    // Like storage, a resolution before the start, from
                    // clock skew, is moved up to the start.
                    let started_at = open.incident.started_at;
                    open.incident.resolve(at.max(started_at));
                    *open
                });
            // Like storage, a recovery row only with an incident resolved.
            let row = match resolved {
                Some(r) => s.write_outbox(
                    id,
                    Some(r.id),
                    OutboxEvent::Recovered { resolved_at: at },
                    r.incident.started_at,
                    outbox,
                ),
                None => None,
            };
            if s.lose_resolve_replies > 0 {
                s.lose_resolve_replies -= 1;
                return Err(backend());
            }
            Ok((resolved, row))
        })
    }

    async fn fence_outbox(
        &self,
        id: OutboxId,
        owner: &SenderId,
        token: &ClaimToken,
        _now: Timestamp,
    ) -> Result<bool> {
        let hang = self.with(|s| {
            s.fences += 1;
            let hang = s.hang_fences > 0;
            s.hang_fences = s.hang_fences.saturating_sub(1);
            hang
        });
        if hang {
            std::future::pending::<()>().await;
        }
        self.with(|s| {
            if s.fail_fences > 0 {
                s.fail_fences -= 1;
                return Err(backend());
            }
            Ok(s.held(id, owner, token).is_some())
        })
    }

    async fn outbox_sent(
        &self,
        id: OutboxId,
        owner: &SenderId,
        token: &ClaimToken,
        now: Timestamp,
    ) -> Result<bool> {
        self.with(|s| {
            s.sent_calls += 1;
            if s.fail_outbox_sent > 0 {
                s.fail_outbox_sent -= 1;
                return Err(backend());
            }
            Ok(match s.held(id, owner, token) {
                Some(row) => {
                    row.sent_at = Some(now);
                    true
                }
                None => false,
            })
        })
    }

    async fn claim_outbox(
        &self,
        owner: &SenderId,
        epoch: Option<u64>,
        token: &ClaimToken,
        now: Timestamp,
        limit: u32,
    ) -> Result<OutboxClaim> {
        let slow = self.with(|s| std::mem::take(&mut s.slow_outbox_claim));
        tokio::time::sleep(slow).await;
        self.with(|s| {
            s.claim_calls.push(token.clone());
            if s.fail_claims > 0 {
                s.fail_claims -= 1;
                return Err(backend());
            }
            let claim = s.claim(owner, epoch, token, now, limit)?;
            if s.lose_claim_replies > 0 {
                s.lose_claim_replies -= 1;
                return Err(backend());
            }
            Ok(claim)
        })
    }

    async fn outbox_progress(&self, id: OutboxId) -> Result<OutboxProgress> {
        self.with(|s| {
            s.progress_reads += 1;
            if s.fail_progress > 0 {
                s.fail_progress -= 1;
                return Err(backend());
            }
            let mut progress = OutboxProgress::default();
            for delivery in s.deliveries.iter().filter(|d| d.outbox == Some(id) && d.ok) {
                progress.channels.extend(delivery.channel);
                progress.subscribers.extend(delivery.subscriber);
            }
            Ok(progress)
        })
    }

    async fn fallback_progress(&self, _: OutboxId) -> OutboxProgress {
        self.with(|s| s.local_progress.clone())
    }

    async fn prune_outbox(&self, before: Timestamp) -> Result<OutboxPruned> {
        self.with(|s| {
            s.pruned.push(("outbox", before));
            let old = |row: &OutboxRow| row.draft.created_at < before;
            let pruned = OutboxPruned {
                deleted: s.outbox.iter().filter(|r| old(r)).count() as u64,
                unsent: s
                    .outbox
                    .iter()
                    .filter(|r| old(r) && r.sent_at.is_none())
                    .count() as u64,
            };
            s.outbox.retain(|r| !old(r));
            Ok(pruned)
        })
    }

    async fn monitor_channels(&self, _account: AccountId, id: MonitorId) -> Result<Vec<Channel>> {
        self.with(|s| {
            if s.fail_channels > 0 {
                s.fail_channels -= 1;
                return Err(backend());
            }
            Ok(s.channels.get(&id).cloned().unwrap_or_default())
        })
    }

    async fn record_delivery(&self, delivery: &NewDelivery) -> Result<()> {
        let slow = self.with(|s| {
            if s.fail_deliveries > 0 {
                s.fail_deliveries -= 1;
                return Err(backend());
            }
            // Idempotent on the key, as storage is.
            let logged =
                delivery.key.is_some() && s.deliveries.iter().any(|d| d.key == delivery.key);
            if !logged {
                s.deliveries.push(delivery.clone());
            }
            if s.lose_delivery_replies > 0 {
                s.lose_delivery_replies -= 1;
                return Err(backend());
            }
            let sent_email = delivery.ok && delivery.channel_kind == "email";
            Ok(if sent_email {
                s.slow_email_log.take()
            } else {
                None
            })
        })?;
        if let Some(slow) = slow {
            tokio::time::sleep(slow).await;
        }
        Ok(())
    }

    async fn monthly_emails(&self, _account: AccountId, _at: Timestamp) -> Result<u32> {
        Ok(self.with(|s| {
            if let Some(clock) = s.interrupt_on_count.take() {
                clock.interrupted.store(true, Ordering::SeqCst);
            }
            s.prior_emails
                + s.deliveries
                    .iter()
                    .filter(|d| d.ok && d.channel_kind == "email")
                    .count() as u32
        }))
    }

    async fn prune_results(&self, before: Timestamp) -> Result<u64> {
        self.with(|s| s.pruned.push(("results", before)));
        Ok(0)
    }

    async fn prune_rollups(&self, before: Timestamp) -> Result<u64> {
        self.with(|s| s.pruned.push(("rollups", before)));
        Ok(0)
    }

    async fn prune_deliveries(&self, before: Timestamp) -> Result<u64> {
        self.with(|s| s.pruned.push(("deliveries", before)));
        Ok(0)
    }

    async fn prune_sessions(&self, now: Timestamp) -> Result<u64> {
        self.with(|s| s.pruned.push(("sessions", now)));
        Err(backend())
    }

    async fn append_maintenance_result(&self, result: &CheckResult) -> Result<()> {
        self.with(|s| {
            check_assigned(s, result.monitor, result.location)?;
            if !already_stored(s, result) {
                s.maintenance_results.push(result.clone());
            }
            Ok(())
        })
    }

    async fn append_extra_result(&self, result: &CheckResult) -> Result<()> {
        self.append(result, true).await?;
        self.with(|s| s.extra_results.push(result.clone()));
        Ok(())
    }

    async fn current_maintenance(&self, now: Timestamp) -> Result<Vec<MaintenanceWindow>> {
        let delay = self.with(|s| s.maintenance_delay);
        tokio::time::sleep(delay).await;
        let failed = self.with(|s| {
            s.maintenance_reads += 1;
            if s.fail_maintenance > 0 {
                s.fail_maintenance -= 1;
                true
            } else {
                false
            }
        });
        if failed {
            return Err(backend());
        }
        Ok(self.with(|s| {
            let read = s
                .windows
                .iter()
                .filter(|w| w.ends_at > now)
                .cloned()
                .collect();
            // An admin moves a window just after the engine read it.
            if let Some((id, starts_at, ends_at)) = s.move_after_read.take()
                && let Some(w) = s.windows.iter_mut().find(|w| w.id == id)
            {
                w.starts_at = starts_at;
                w.ends_at = ends_at;
            }
            read
        }))
    }

    async fn claim_maintenance_start(
        &self,
        id: MaintenanceId,
        starts_at: Timestamp,
        ends_at: Timestamp,
    ) -> Result<bool> {
        let delay = self.with(|s| std::mem::take(&mut s.slow_claim));
        tokio::time::sleep(delay).await;
        Ok(self.with(|s| {
            if s.refuse_claims > 0 {
                // As when the database's clock does not see it running yet.
                s.refuse_claims -= 1;
                return false;
            }
            let window = s.windows.iter_mut().find(|w| w.id == id);
            match window {
                Some(w)
                    if !w.start_notified && w.starts_at == starts_at && w.ends_at == ends_at =>
                {
                    w.start_notified = true;
                    true
                }
                _ => false,
            }
        }))
    }

    async fn monitor_subscribers(&self, monitor: MonitorId) -> Result<Vec<SubscriberTarget>> {
        Ok(self.with(|s| {
            s.subscribers
                .iter()
                .filter(|(monitors, _)| monitors.contains(&monitor))
                .map(|(_, target)| SubscriberTarget {
                    monitor_name: Some(format!("Service {}", monitor.get())),
                    ..target.clone()
                })
                .collect()
        }))
    }

    async fn maintenance_subscribers(&self, id: MaintenanceId) -> Result<Vec<SubscriberTarget>> {
        Ok(self.with(|s| {
            let Some(window) = s.windows.iter().find(|w| w.id == id) else {
                return vec![];
            };
            s.subscribers
                .iter()
                .filter(|(monitors, _)| monitors.iter().any(|m| window.monitors.contains(m)))
                .map(|(_, target)| target.clone())
                .collect()
        }))
    }

    async fn prune_unconfirmed_subscribers(&self, before: Timestamp) -> Result<u64> {
        self.with(|s| s.pruned.push(("unconfirmed subscribers", before)));
        Ok(0)
    }

    async fn server_secret(&self, _name: &str, candidate: &[u8]) -> Result<Vec<u8>> {
        Ok(self.with(|s| s.secret.get_or_insert_with(|| candidate.to_vec()).clone()))
    }

    async fn prune_agent_batches(&self, before: Timestamp) -> Result<u64> {
        self.with(|s| s.pruned.push(("agent batch ids", before)));
        Ok(0)
    }

    async fn agent_liveness(&self) -> Result<Vec<AgentLiveness>> {
        Ok(self.with(|s| s.agents.clone()))
    }

    async fn newest_result_at(&self, monitor: MonitorId) -> Result<Option<Timestamp>> {
        self.with(|s| {
            if s.fail_newest > 0 {
                s.fail_newest -= 1;
                return Err(backend());
            }
            Ok(s.results
                .iter()
                .chain(&s.maintenance_results)
                .filter(|r| r.monitor == monitor)
                .map(|r| r.started_at)
                .max())
        })
    }

    async fn set_agent_offline(&self, agent: LocationId, mark: AgentMark) -> Result<bool> {
        Ok(self.with(|s| {
            let Some(liveness) = s.agents.iter_mut().find(|l| l.agent.id == agent) else {
                return false;
            };
            // As storage does: an offline mark needs the last contact to be
            // the one read still.
            let since = match mark {
                AgentMark::Offline { seen, since } => {
                    if liveness.agent.last_seen_at != Some(seen) {
                        return false;
                    }
                    Some(since)
                }
                AgentMark::Online => None,
            };
            let mark = &mut liveness.agent.offline_since;
            if mark.is_some() == since.is_some() {
                return false;
            }
            *mark = since;
            s.agent_marks.push((agent, since));
            true
        }))
    }
}

/// A checker whose outcomes the test sets.
#[derive(Default)]
struct FakeProbe {
    /// The outcome every check gets, per monitor. Up when unset.
    outcomes: Mutex<HashMap<MonitorId, Outcome>>,
    /// Outcomes for the next checks, used before `outcomes`.
    script: Mutex<HashMap<MonitorId, VecDeque<Outcome>>>,
    /// How long each check takes.
    delay: Mutex<Duration>,
    /// How long one monitor's checks take, overriding `delay`.
    delays: Mutex<HashMap<MonitorId, Duration>>,
    /// Every check started: monitor and the engine's time.
    calls: Mutex<Vec<(MonitorId, Timestamp)>>,
    /// Whether DNS checks can run, like a checker with a resolver.
    no_dns: std::sync::atomic::AtomicBool,
    /// Monitors whose checks panic.
    panics: Mutex<Vec<MonitorId>>,
}

impl FakeProbe {
    fn set(&self, id: u64, outcome: Outcome) {
        self.outcomes.lock().unwrap().insert(MonitorId(id), outcome);
    }

    fn script(&self, id: u64, outcomes: impl IntoIterator<Item = Outcome>) {
        self.script
            .lock()
            .unwrap()
            .insert(MonitorId(id), outcomes.into_iter().collect());
    }

    fn calls(&self, id: u64) -> Vec<Timestamp> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| *m == MonitorId(id))
            .map(|(_, at)| *at)
            .collect()
    }
}

#[async_trait]
impl Probe for FakeProbe {
    fn can_run(&self, check: &Check) -> bool {
        !(matches!(check, Check::Dns(_)) && self.no_dns.load(std::sync::atomic::Ordering::Relaxed))
    }

    async fn check(&self, monitor: &Monitor, started_at: Timestamp) -> CheckResult {
        self.calls.lock().unwrap().push((monitor.id, started_at));
        let delay = self
            .delays
            .lock()
            .unwrap()
            .get(&monitor.id)
            .copied()
            .unwrap_or(*self.delay.lock().unwrap());
        tokio::time::sleep(delay).await;
        let panics = self.panics.lock().unwrap().contains(&monitor.id);
        assert!(!panics, "check of {} panicked", monitor.id);
        let scripted = self
            .script
            .lock()
            .unwrap()
            .get_mut(&monitor.id)
            .and_then(VecDeque::pop_front);
        let outcome = scripted.unwrap_or_else(|| {
            self.outcomes
                .lock()
                .unwrap()
                .get(&monitor.id)
                .cloned()
                .unwrap_or_else(up)
        });
        CheckResult {
            monitor: monitor.id,
            location: LocationId(1),
            started_at,
            elapsed: delay,
            outcome,
            tls_days_remaining: None,
        }
    }
}

/// One delivery attempt the notifier saw.
#[derive(Debug, Clone)]
struct Sent {
    /// The account the alert was sent for.
    account: u64,
    channel: String,
    event: &'static str,
    cause: Option<Failure>,
    at: Instant,
}

/// A notifier that records attempts and answers from a per-channel script.
#[derive(Default)]
struct FakeNotifier {
    interrupt_on_reply: Mutex<Option<Arc<TestClock>>>,
    script: Mutex<HashMap<String, VecDeque<std::result::Result<(), DeliveryError>>>>,
    delay: Mutex<HashMap<String, Duration>>,
    sent: Mutex<Vec<Sent>>,
    /// Subscriber emails sent through the server's SMTP settings.
    emails: Mutex<Vec<OutgoingEmail>>,
    /// The account each of `emails` was sent for.
    email_accounts: Mutex<Vec<u64>>,
    /// Whether SMTP is unset.
    no_smtp: std::sync::atomic::AtomicBool,
    /// Channels whose sends never return and never reach the provider,
    /// as when the engine stops before the request goes out.
    held: Mutex<Vec<String>>,
    /// Answers to subscriber emails, by address; then `Ok`.
    email_script: Mutex<HashMap<String, VecDeque<std::result::Result<(), DeliveryError>>>>,
}

impl FakeNotifier {
    fn script(&self, channel: &str, answers: Vec<std::result::Result<(), DeliveryError>>) {
        self.script
            .lock()
            .unwrap()
            .insert(channel.into(), answers.into());
    }

    fn script_email(&self, to: &str, answers: Vec<std::result::Result<(), DeliveryError>>) {
        self.email_script
            .lock()
            .unwrap()
            .insert(to.into(), answers.into());
    }

    fn sent(&self, channel: &str) -> Vec<Sent> {
        self.sent
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.channel == channel)
            .cloned()
            .collect()
    }

    fn events(&self, channel: &str) -> Vec<&'static str> {
        self.sent(channel).iter().map(|s| s.event).collect()
    }

    /// (to, subject) of every subscriber email.
    fn emails(&self) -> Vec<(String, String)> {
        self.emails
            .lock()
            .unwrap()
            .iter()
            .map(|e| (e.to.clone(), e.subject.clone()))
            .collect()
    }
}

fn channel_key(channel: &ChannelConfig) -> String {
    match channel {
        ChannelConfig::Webhook { url, .. } => url.host_str().unwrap_or_default().to_owned(),
        ChannelConfig::Email { recipients } => recipients[0].clone(),
        _ => "other".into(),
    }
}

#[async_trait]
impl Notifier for FakeNotifier {
    async fn send(
        &self,
        account: u64,
        channel: &ChannelConfig,
        event: &Event,
    ) -> std::result::Result<(), DeliveryError> {
        let key = channel_key(channel);
        if self.held.lock().unwrap().contains(&key) {
            std::future::pending::<()>().await;
        }
        let (name, cause) = match &event.kind {
            EventKind::Down { cause, .. } => ("down", Some(*cause)),
            EventKind::Recovered { .. } => ("recovered", None),
            EventKind::Test => ("test", None),
        };
        self.sent.lock().unwrap().push(Sent {
            account,
            channel: key.clone(),
            event: name,
            cause,
            at: Instant::now(),
        });
        let delay = self.delay.lock().unwrap().get(&key).copied();
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        if let Some(clock) = self.interrupt_on_reply.lock().unwrap().take() {
            clock.interrupted.store(true, Ordering::SeqCst);
        }
        self.script
            .lock()
            .unwrap()
            .get_mut(&key)
            .and_then(VecDeque::pop_front)
            .unwrap_or(Ok(()))
    }

    fn email_configured(&self) -> bool {
        !self.no_smtp.load(std::sync::atomic::Ordering::Relaxed)
    }

    async fn send_email(
        &self,
        account: u64,
        email: &OutgoingEmail,
    ) -> std::result::Result<(), DeliveryError> {
        self.email_accounts.lock().unwrap().push(account);
        self.emails.lock().unwrap().push(email.clone());
        if let Some(clock) = self.interrupt_on_reply.lock().unwrap().take() {
            clock.interrupted.store(true, Ordering::SeqCst);
        }
        self.email_script
            .lock()
            .unwrap()
            .get_mut(&email.to)
            .and_then(VecDeque::pop_front)
            .unwrap_or(Ok(()))
    }
}

// ---------------------------------------------------------------------------
// Harness

fn interval(secs: u32) -> Interval {
    Interval::from_secs(secs).unwrap()
}

fn http_monitor(id: u64, interval_secs: u32, threshold: u32) -> Monitor {
    Monitor {
        id: MonitorId(id),
        name: format!("monitor {id}"),
        check: Check::Http(HttpCheck::get(Url::parse("https://example.com/").unwrap())),
        interval: interval(interval_secs),
        timeout: Duration::from_secs(10),
        failure_threshold: NonZeroU32::new(threshold).unwrap(),
        paused: false,
    }
}

fn heartbeat_monitor(id: u64, interval_secs: u32, grace: Duration, threshold: u32) -> Monitor {
    Monitor {
        check: Check::Heartbeat(HeartbeatCheck { grace }),
        ..http_monitor(id, interval_secs, threshold)
    }
}

/// The engine's clock in these tests: Tokio's paused time from a start,
/// which a test can step back like an adjusted wall clock.
struct TestClock {
    time: MonotonicClock,
    back_ms: AtomicI64,
    interrupted: std::sync::atomic::AtomicBool,
}

impl TestClock {
    fn starting_at(start: Timestamp) -> Self {
        Self {
            time: MonotonicClock::starting_at(start),
            back_ms: AtomicI64::new(0),
            interrupted: Default::default(),
        }
    }

    /// As after the process was stopped for a while.
    fn step_forward(&self, by: Duration) {
        let by = i64::try_from(by.as_millis()).unwrap();
        self.back_ms.fetch_sub(by, Ordering::Relaxed);
    }

    fn step_back(&self, by: Duration) {
        let by = i64::try_from(by.as_millis()).unwrap();
        self.back_ms.fetch_add(by, Ordering::Relaxed);
    }
}

impl Clock for TestClock {
    fn interrupted(&self) -> bool {
        self.interrupted.load(Ordering::SeqCst)
    }

    fn now(&self) -> Timestamp {
        let back = self.back_ms.load(Ordering::Relaxed);
        ts(self.time.now().as_unix_millis() - back)
    }
}

struct Harness<S = FakeStore> {
    store: Arc<S>,
    probe: Arc<FakeProbe>,
    notifier: Arc<FakeNotifier>,
    config: EngineConfig,
    clock: Arc<TestClock>,
}

struct Running {
    handle: EngineHandle,
    shutdown: CancellationToken,
    hand_over: CancellationToken,
    /// Ends once the engine has stopped checking.
    checks_stopped: JoinHandle<()>,
    task: JoinHandle<std::result::Result<(), EngineError>>,
}

impl Running {
    async fn stop(self) {
        self.shutdown.cancel();
        self.task.await.unwrap().unwrap();
    }
}

impl<S: crate::EngineStore> Harness<S> {
    fn start(&self) -> Running {
        let engine = Engine::with_store(
            self.config.clone(),
            self.store.clone(),
            self.probe.clone(),
            self.notifier.clone(),
            self.clock.clone(),
        )
        .unwrap();
        let handle = engine.handle();
        let checks_stopped = tokio::spawn(engine.checks_stopped());
        let shutdown = CancellationToken::new();
        let hand_over = CancellationToken::new();
        let task = tokio::spawn(engine.run_with(shutdown.clone(), hand_over.clone()));
        Running {
            handle,
            shutdown,
            hand_over,
            checks_stopped,
            task,
        }
    }
}

impl Harness {
    fn new() -> Self {
        let mut config = EngineConfig::new(LocationId(1));
        config.retry.initial_backoff = 10 * SEC;
        config.retry.max_backoff = 60 * SEC;
        config.public_base_url = Some(Url::parse("https://up.example.com/").unwrap());
        Self {
            store: Arc::default(),
            probe: Arc::default(),
            notifier: Arc::default(),
            config,
            clock: Arc::new(TestClock::starting_at(ts(T0))),
        }
    }

    fn add(&self, monitor: Monitor) {
        let record = MonitorRecord {
            account: ACCOUNT,
            monitor,
            group: None,
            created_at: ts(T0),
            updated_at: ts(T0),
            has_ping_token: false,
            last_ping_at: None,
            location: None,
        };
        self.store
            .with(|s| s.monitors.insert(record.monitor.id, record));
    }

    /// Adds a monitor assigned to the agent at `agent`.
    fn add_on_agent(&self, monitor: Monitor, agent: LocationId) {
        let id = monitor.id;
        self.add(monitor);
        self.store
            .with(|s| s.monitors.get_mut(&id).unwrap().location = Some(agent));
    }

    /// Adds a maintenance window covering `monitors` over `[start, end)`.
    fn window(&self, id: u64, start: Timestamp, end: Timestamp, monitors: &[u64]) {
        let window = MaintenanceWindow {
            id: MaintenanceId(id),
            account: ACCOUNT,
            title: format!("window {id}"),
            description: "Planned work".into(),
            starts_at: start,
            ends_at: end,
            monitors: monitors.iter().copied().map(MonitorId).collect(),
            start_notified: false,
            created_at: ts(T0),
            updated_at: ts(T0),
        };
        self.store.with(|s| s.windows.push(window));
    }

    /// Adds a confirmed subscriber of a page listing `monitors`.
    fn subscriber(&self, id: u64, email: &str, monitors: &[u64]) {
        let target = SubscriberTarget {
            subscriber: Subscriber {
                id: SubscriberId(id),
                page: StatusPageId(1),
                account: ACCOUNT,
                email: email.into(),
                token_nonce: vec![id as u8; 16],
                created_at: ts(T0),
                confirmation_sent_at: Some(ts(T0)),
                confirmed_at: Some(ts(T0)),
            },
            page_title: "Acme".into(),
            page_slug: "acme".into(),
            page_hostname: None,
            monitor_name: None,
        };
        let monitors = monitors.iter().copied().map(MonitorId).collect();
        self.store.with(|s| s.subscribers.push((monitors, target)));
    }

    /// Links a channel to the monitor. Webhooks are named by host; emails by
    /// address.
    fn link(&self, monitor: u64, channel: u64, kind: &str, name: &str) {
        let config = match kind {
            "email" => json!({"kind": "email", "recipients": [name]}),
            _ => json!({"kind": "webhook", "url": format!("https://{name}/hook")}),
        };
        let channel = Channel {
            id: ChannelId(channel),
            account: ACCOUNT,
            name: name.into(),
            kind: kind.into(),
            config: uptimefish_storage::ChannelConfig::new(config),
            enabled: true,
            created_at: ts(T0),
            updated_at: ts(T0),
        };
        self.store.with(|s| {
            s.channels
                .entry(MonitorId(monitor))
                .or_default()
                .push(channel)
        });
    }

    /// The engine time of monitor `id`'s first slot after the start.
    fn first_slot(&self, id: u64, interval_secs: u32) -> Timestamp {
        first_due(MonitorId(id), interval(interval_secs), ts(T0))
    }

    /// Sleeps until just after engine time `at`.
    async fn sleep_past(&self, at: Timestamp) {
        let wait = at.duration_since(self.clock.now()).unwrap_or_default();
        tokio::time::sleep(wait + Duration::from_millis(1)).await;
    }
}

async fn settle() {
    tokio::time::sleep(Duration::from_millis(10)).await;
}

// ---------------------------------------------------------------------------
// Scenarios

#[tokio::test(start_paused = true)]
async fn down_after_threshold_opens_one_incident_and_alerts_once() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 3));
    h.link(1, 10, "webhook", "hook");
    h.probe.set(1, down());
    let engine = h.start();

    // Two failures: not down yet.
    h.sleep_past(h.first_slot(1, 20).saturating_add(20 * SEC))
        .await;
    assert_eq!(h.store.state(1).consecutive_failures, 2);
    assert_eq!(h.store.state(1).status, Status::Pending);
    assert!(h.store.incidents().is_empty());

    // The third opens one incident and sends one alert; more failures add nothing.
    tokio::time::sleep(100 * SEC).await;
    assert_eq!(h.probe.calls(1).len(), 7);
    let incidents = h.store.incidents();
    assert_eq!(incidents.len(), 1);
    assert!(incidents[0].is_open());
    assert_eq!(incidents[0].cause, Failure::Status { code: 503 });
    assert_eq!(h.store.state(1).status, Status::Down);
    let sent = h.notifier.sent("hook");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].event, "down");
    assert_eq!(sent[0].cause, Some(Failure::Status { code: 503 }));
    assert_eq!(
        sent[0].account,
        ACCOUNT.get(),
        "the alert names its account"
    );
    assert_eq!(h.store.deliveries(), vec![(10, "down".into(), true, None)]);
    assert_eq!(h.store.results(1).len(), h.probe.calls(1).len());
    let stats = engine.handle.stats();
    assert_eq!(stats.monitors_scheduled, 1);
    assert_eq!(stats.notifications_sent, 1);
    assert_eq!(stats.checks_completed as usize, h.probe.calls(1).len());
    assert!(stats.last_check_at.is_some());
    assert!(stats.last_notification_at.is_some());
    assert_eq!(stats.last_notification_failure_at, None);
    assert_eq!((stats.emails_sent, stats.email_failures), (0, 0));
    assert_eq!(
        (stats.last_email_at, stats.last_email_failure_at),
        (None, None)
    );
    engine.stop().await;
}

#[test]
fn a_later_time_is_never_overwritten_by_an_earlier_one() {
    let counters = Counters::default();
    let (early, late) = (
        Timestamp::from_unix_millis(1_000),
        Timestamp::from_unix_millis(2_000),
    );
    counters.delivered(true, late);
    counters.delivered(true, early);
    counters.failed(false, late);
    counters.failed(false, early);
    let stats = counters.snapshot();
    assert_eq!(stats.last_email_at, Some(late));
    assert_eq!(stats.last_notification_at, Some(late));
    assert_eq!(stats.last_notification_failure_at, Some(late));
    assert_eq!(
        stats.last_email_failure_at, None,
        "the failures were not emails"
    );
    assert_eq!((stats.notifications_sent, stats.emails_sent), (2, 2));
    assert_eq!((stats.notification_failures, stats.email_failures), (2, 0));
}

#[tokio::test(start_paused = true)]
async fn recovery_resolves_the_incident_and_alerts_once() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 2));
    h.link(1, 10, "webhook", "hook");
    h.probe.set(1, down());
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 20).saturating_add(40 * SEC))
        .await;
    assert_eq!(h.store.state(1).status, Status::Down);

    h.probe.set(1, up());
    tokio::time::sleep(80 * SEC).await;
    let incidents = h.store.incidents();
    assert_eq!(incidents.len(), 1);
    let resolved_at = incidents[0].resolved_at.expect("resolved");
    assert!(resolved_at > incidents[0].started_at);
    assert_eq!(h.store.state(1).status, Status::Up);
    assert_eq!(h.store.state(1).outage_since, None);
    assert_eq!(h.notifier.events("hook"), ["down", "recovered"]);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn flapping_opens_and_closes_one_incident_per_outage() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    h.add(http_monitor(2, 20, 2));
    h.link(1, 10, "webhook", "one");
    h.link(2, 20, "webhook", "two");
    let flaps = [down(), up(), down(), up(), down(), up()];
    h.probe.script(1, flaps.clone());
    h.probe.script(2, flaps);
    let engine = h.start();
    tokio::time::sleep(200 * SEC).await;

    // Threshold 1: every failure is an outage.
    let one: Vec<_> = h
        .store
        .incidents()
        .into_iter()
        .filter(|i| i.monitor == MonitorId(1))
        .collect();
    assert_eq!(one.len(), 3);
    assert!(one.iter().all(|i| !i.is_open()));
    assert_eq!(
        h.notifier.events("one"),
        [
            "down",
            "recovered",
            "down",
            "recovered",
            "down",
            "recovered"
        ]
    );
    // Threshold 2: single failures between passes never go down.
    assert!(
        h.store
            .incidents()
            .iter()
            .all(|i| i.monitor != MonitorId(2))
    );
    assert!(h.notifier.events("two").is_empty());
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn pause_and_resume_take_effect_without_a_restart() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    let engine = h.start();
    tokio::time::sleep(45 * SEC).await;
    let before = h.probe.calls(1).len();
    assert!(before >= 2);

    h.store.edit(1, |m| m.paused = true);
    engine.handle.monitor_changed(MonitorId(1));
    settle().await;
    assert_eq!(h.store.state(1).status, Status::Paused);
    assert_eq!(engine.handle.stats().monitors_scheduled, 0);
    tokio::time::sleep(120 * SEC).await;
    assert_eq!(h.probe.calls(1).len(), before);

    h.store.edit(1, |m| m.paused = false);
    engine.handle.monitor_changed(MonitorId(1));
    settle().await;
    assert_eq!(h.store.state(1).status, Status::Pending);
    assert_eq!(engine.handle.stats().monitors_scheduled, 1);
    tokio::time::sleep(45 * SEC).await;
    assert!(h.probe.calls(1).len() >= before + 2);
    assert_eq!(h.store.state(1).status, Status::Up);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_monitor_paused_at_startup_resumes_when_changed() {
    let h = Harness::new();
    let mut monitor = http_monitor(1, 20, 1);
    monitor.paused = true;
    h.add(monitor);
    h.store.with(|s| {
        let mut state = MonitorState::new();
        state.pause(ts(T0 - 1_000));
        s.states.insert(MonitorId(1), state);
    });
    let engine = h.start();
    tokio::time::sleep(60 * SEC).await;
    assert!(h.probe.calls(1).is_empty());
    assert_eq!(engine.handle.stats().monitors_scheduled, 0);

    h.store.edit(1, |m| m.paused = false);
    engine.handle.monitor_changed(MonitorId(1));
    tokio::time::sleep(45 * SEC).await;
    assert!(h.probe.calls(1).len() >= 2);
    assert_eq!(h.store.state(1).status, Status::Up);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn monitor_changed_picks_up_a_new_interval() {
    let h = Harness::new();
    h.add(http_monitor(1, 60, 1));
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 60)).await;
    assert_eq!(h.probe.calls(1).len(), 1);

    h.store.edit(1, |m| m.interval = interval(20));
    engine.handle.monitor_changed(MonitorId(1));
    tokio::time::sleep(130 * SEC).await;
    let calls = h.probe.calls(1);
    assert!(calls.len() >= 6, "{calls:?}");
    for pair in calls[1..].windows(2) {
        assert_eq!(pair[1].duration_since(pair[0]), Some(20 * SEC));
    }
    // An edit that keeps the interval keeps the booked slot.
    let before = h.probe.calls(1).len();
    h.store.edit(1, |m| m.name = "renamed".into());
    engine.handle.monitor_changed(MonitorId(1));
    tokio::time::sleep(60 * SEC).await;
    assert_eq!(h.probe.calls(1).len(), before + 3);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn monitor_removed_stops_its_checks() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    h.add(http_monitor(2, 20, 1));
    let engine = h.start();
    tokio::time::sleep(30 * SEC).await;
    assert_eq!(engine.handle.stats().monitors_scheduled, 2);

    h.store.with(|s| s.monitors.remove(&MonitorId(1)));
    engine.handle.monitor_removed(MonitorId(1));
    settle().await;
    let before = h.probe.calls(1).len();
    tokio::time::sleep(100 * SEC).await;
    assert_eq!(h.probe.calls(1).len(), before);
    assert!(h.probe.calls(2).len() >= 6);
    assert_eq!(engine.handle.stats().monitors_scheduled, 1);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_new_monitor_is_scheduled_when_reported() {
    let h = Harness::new();
    let engine = h.start();
    settle().await;
    h.add(http_monitor(5, 20, 1));
    engine.handle.monitor_changed(MonitorId(5));
    tokio::time::sleep(45 * SEC).await;
    assert!(h.probe.calls(5).len() >= 2);
    // Reported for a monitor that does not exist: nothing scheduled.
    engine.handle.monitor_changed(MonitorId(99));
    settle().await;
    assert_eq!(engine.handle.stats().monitors_scheduled, 1);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn checks_the_node_cannot_run_are_not_scheduled() {
    let h = Harness::new();
    h.probe
        .no_dns
        .store(true, std::sync::atomic::Ordering::Relaxed);
    h.add(Monitor {
        check: Check::Dns(uptimefish_core::DnsCheck {
            name: "example.com".into(),
            record_type: uptimefish_core::DnsRecordType::A,
            expected_values: vec![],
        }),
        ..http_monitor(1, 20, 1)
    });
    h.add(http_monitor(2, 20, 1));
    let engine = h.start();
    tokio::time::sleep(60 * SEC).await;
    assert!(h.probe.calls(1).is_empty());
    assert!(!h.probe.calls(2).is_empty());
    assert!(h.store.incidents().is_empty());
    assert_eq!(engine.handle.stats().monitors_scheduled, 1);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn an_overdue_heartbeat_goes_down_and_a_ping_recovers_it() {
    let h = Harness::new();
    h.add(heartbeat_monitor(1, 30, 5 * SEC, 1));
    h.link(1, 10, "webhook", "hook");
    let engine = h.start();

    // Due 35 s after creation. Not down just before.
    tokio::time::sleep(34 * SEC).await;
    assert!(h.store.incidents().is_empty());
    tokio::time::sleep(2 * SEC).await;
    let incidents = h.store.incidents();
    assert_eq!(incidents.len(), 1);
    assert_eq!(incidents[0].cause, Failure::HeartbeatOverdue);
    assert_eq!(incidents[0].started_at, ts(T0 + 35_000));
    let results = h.store.results(1);
    assert_eq!(results.len(), 1);
    assert_eq!(
        results[0].outcome.failure(),
        Some(Failure::HeartbeatOverdue)
    );
    let sent = h.notifier.sent("hook");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].cause, Some(Failure::HeartbeatOverdue));
    // Heartbeats are never actively checked.
    assert!(h.probe.calls(1).is_empty());

    // A ping recovers it at once and records nothing itself.
    let ping = h.clock.now();
    engine.handle.heartbeat(MonitorId(1), ping);
    settle().await;
    assert_eq!(h.store.incidents()[0].resolved_at, Some(ping));
    assert_eq!(h.notifier.events("hook"), ["down", "recovered"]);
    assert_eq!(h.store.results(1).len(), 1);
    assert_eq!(h.store.state(1).status, Status::Up);

    // Pings keep it up; silence takes it down again a full deadline later.
    tokio::time::sleep(20 * SEC).await;
    engine.handle.heartbeat(MonitorId(1), h.clock.now());
    tokio::time::sleep(34 * SEC).await;
    assert_eq!(h.store.incidents().len(), 1);
    tokio::time::sleep(2 * SEC).await;
    assert_eq!(h.store.incidents().len(), 2);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn missed_heartbeat_intervals_count_toward_the_threshold() {
    let h = Harness::new();
    h.add(heartbeat_monitor(1, 30, Duration::ZERO, 3));
    let engine = h.start();
    // Overdue at 30 s, then once per interval: 30, 60, 90.
    tokio::time::sleep(89 * SEC).await;
    assert_eq!(h.store.results(1).len(), 2);
    assert!(h.store.incidents().is_empty());
    tokio::time::sleep(2 * SEC).await;
    assert_eq!(h.store.results(1).len(), 3);
    assert_eq!(h.store.incidents().len(), 1);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_restart_mid_outage_neither_reopens_nor_realerts() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    h.link(1, 10, "webhook", "hook");
    h.probe.set(1, down());
    let first = h.start();
    tokio::time::sleep(50 * SEC).await;
    assert_eq!(h.store.incidents().len(), 1);
    first.stop().await;

    // A new engine over the same storage, still failing.
    let second = h.start();
    let checks = h.probe.calls(1).len();
    tokio::time::sleep(100 * SEC).await;
    assert!(h.probe.calls(1).len() >= checks + 4);
    assert_eq!(h.store.incidents().len(), 1);
    assert_eq!(h.notifier.events("hook"), ["down"]);

    h.probe.set(1, up());
    tokio::time::sleep(25 * SEC).await;
    assert!(!h.store.incidents()[0].is_open());
    assert_eq!(h.notifier.events("hook"), ["down", "recovered"]);
    second.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_incident_write_is_retried_by_the_next_check() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    h.link(1, 10, "webhook", "hook");
    h.probe.set(1, down());
    h.store.with(|s| s.fail_open_incident = 1);
    let engine = h.start();

    h.sleep_past(h.first_slot(1, 20)).await;
    // The write failed: no incident, no alert, no result, and the state did
    // not advance.
    assert!(h.store.incidents().is_empty());
    assert!(h.notifier.sent("hook").is_empty());
    assert!(h.store.results(1).is_empty());
    assert_ne!(h.store.state(1).status, Status::Down);

    tokio::time::sleep(20 * SEC).await;
    assert_eq!(h.store.incidents().len(), 1);
    assert_eq!(h.notifier.events("hook"), ["down"]);
    // The result of the check that opened it is stored after the incident.
    assert_eq!(h.store.results(1).len(), 1);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn an_alert_does_not_wait_for_its_result_to_be_stored() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    h.link(1, 10, "webhook", "hook");
    h.probe.set(1, down());
    // Appending results is stuck, as behind a locked rollup row.
    h.store.with(|s| s.append_delay = Duration::from_secs(3600));
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 20)).await;
    settle().await;
    // The incident committed and its alert went out; the result has not
    // been stored yet.
    assert_eq!(h.store.incidents().len(), 1);
    assert_eq!(h.notifier.events("hook"), ["down"]);
    assert!(h.store.results(1).is_empty());
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn an_already_open_incident_is_adopted_without_a_second_alert() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    h.link(1, 10, "webhook", "hook");
    // An incident is open but the saved state never recorded the outage.
    h.store.with(|s| {
        s.incidents.push(IncidentRecord {
            id: IncidentId(1),
            account: ACCOUNT,
            incident: Incident {
                monitor: MonitorId(1),
                started_at: ts(T0 - 60_000),
                resolved_at: None,
                cause: Failure::Timeout,
            },
        })
    });
    h.probe.script(1, [down()]);
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 20)).await;
    assert_eq!(h.store.state(1).status, Status::Down);
    assert_eq!(h.store.incidents().len(), 1);
    assert!(h.notifier.sent("hook").is_empty());

    tokio::time::sleep(20 * SEC).await;
    let incident = h.store.incidents()[0];
    assert!(!incident.is_open());
    assert_eq!(h.notifier.events("hook"), ["recovered"]);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn retries_server_errors_but_not_client_errors() {
    let h = Harness::new();
    h.add(http_monitor(1, 60, 1));
    h.link(1, 10, "webhook", "flaky");
    h.link(1, 20, "webhook", "rejects");
    h.link(1, 30, "webhook", "limited");
    h.notifier.script(
        "flaky",
        vec![Err(DeliveryError::HttpUnavailable { status: 500 }), Ok(())],
    );
    h.notifier.script(
        "rejects",
        vec![Err(DeliveryError::HttpRejected { status: 400 })],
    );
    h.notifier.script(
        "limited",
        vec![
            Err(DeliveryError::RateLimited {
                retry_after: Some(90 * SEC),
            }),
            Ok(()),
        ],
    );
    h.probe.set(1, down());
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 60)).await;
    tokio::time::sleep(100 * SEC).await;

    let flaky = h.notifier.sent("flaky");
    assert_eq!(flaky.len(), 2);
    let gap = flaky[1].at - flaky[0].at;
    // Jittered between half and all of the 10 s initial backoff.
    assert!((5 * SEC..=10 * SEC).contains(&gap), "{gap:?}");
    assert_eq!(h.notifier.sent("rejects").len(), 1);
    let limited = h.notifier.sent("limited");
    assert_eq!(limited.len(), 2);
    assert_eq!(limited[1].at - limited[0].at, 90 * SEC);

    let mut log = h.store.deliveries();
    log.sort();
    assert_eq!(
        log,
        vec![
            (10, "down".into(), false, Some("http_unavailable".into())),
            (10, "down".into(), true, None),
            (20, "down".into(), false, Some("http_rejected".into())),
            (30, "down".into(), false, Some("rate_limited".into())),
            (30, "down".into(), true, None),
        ]
    );
    let stats = engine.handle.stats();
    assert_eq!(stats.notifications_sent, 2);
    assert_eq!(stats.notification_failures, 1);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn retries_stop_after_the_last_attempt() {
    let mut h = Harness::new();
    h.config.retry.max_attempts = 3;
    h.add(http_monitor(1, 60, 1));
    h.link(1, 10, "webhook", "down");
    h.notifier
        .script("down", vec![Err(DeliveryError::Transport); 10]);
    h.probe.set(1, down());
    let engine = h.start();
    tokio::time::sleep(300 * SEC).await;
    assert_eq!(h.notifier.sent("down").len(), 3);
    assert_eq!(engine.handle.stats().notification_failures, 1);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_slow_channel_delays_neither_checks_nor_other_channels() {
    let mut h = Harness::new();
    h.config.notification_timeout = 30 * SEC;
    h.add(http_monitor(1, 20, 1));
    h.link(1, 10, "webhook", "slow");
    h.link(1, 20, "webhook", "fast");
    h.notifier
        .delay
        .lock()
        .unwrap()
        .insert("slow".into(), Duration::from_secs(3600));
    h.probe.set(1, down());
    let engine = h.start();
    let start = Instant::now();
    h.sleep_past(h.first_slot(1, 20)).await;
    settle().await;
    let fast = h.notifier.sent("fast");
    assert_eq!(fast.len(), 1);
    assert!(fast[0].at - start <= 21 * SEC);

    let checks = h.probe.calls(1).len();
    tokio::time::sleep(100 * SEC).await;
    assert!(h.probe.calls(1).len() >= checks + 5);
    // The slow channel timed out and is being retried in the background.
    assert!(h.notifier.sent("slow").len() >= 2);
    assert!(
        h.store
            .deliveries()
            .iter()
            .any(|(c, _, ok, code)| *c == 10 && !ok && code.as_deref() == Some("timeout"))
    );
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn the_monthly_email_limit_skips_emails_but_not_other_channels() {
    let mut h = Harness::new();
    h.config.limits = Arc::new(Limits {
        monthly_alert_emails: Some(2),
        max_agents: None,
        ..Limits::UNLIMITED
    });
    h.store.with(|s| s.prior_emails = 1);
    for id in [1, 2] {
        h.add(http_monitor(id, 20, 1));
        h.link(id, id * 10, "email", &format!("ops{id}@example.com"));
        h.link(id, id * 10 + 1, "webhook", &format!("hook{id}"));
        h.probe.set(id, down());
    }
    let engine = h.start();
    tokio::time::sleep(45 * SEC).await;

    let emails =
        h.notifier.sent("ops1@example.com").len() + h.notifier.sent("ops2@example.com").len();
    assert_eq!(emails, 1, "only one email fits under the limit");
    assert_eq!(h.notifier.sent("hook1").len(), 1);
    assert_eq!(h.notifier.sent("hook2").len(), 1);
    let skipped: Vec<_> = h
        .store
        .deliveries()
        .into_iter()
        .filter(|(_, _, ok, code)| !ok && code.as_deref() == Some("email_limit"))
        .collect();
    assert_eq!(skipped.len(), 1);
    let stats = engine.handle.stats();
    assert_eq!((stats.emails_sent, stats.email_failures), (1, 1));
    assert_eq!(stats.notifications_sent, 3);
    assert!(stats.last_email_at.is_some());
    assert!(stats.last_email_failure_at.is_some());
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn an_email_counts_as_sent_when_the_server_takes_it_not_when_it_is_logged() {
    let h = Harness::new();
    let first = h.first_slot(1, 20);
    let slow = 30 * SEC;
    h.store.with(|s| s.slow_email_log = Some(slow));
    h.add(http_monitor(1, 20, 1));
    h.link(1, 10, "email", "ops@example.com");
    h.probe.set(1, down());
    let engine = h.start();
    h.sleep_past(first.saturating_add(slow)).await;
    settle().await;

    assert_eq!(h.notifier.events("ops@example.com"), vec!["down"]);
    let sent = engine
        .handle
        .stats()
        .last_email_at
        .expect("an email was sent");
    assert!(first <= sent, "{sent} is before the check at {first}");
    assert!(
        sent < first.saturating_add(slow),
        "{sent} waited for the log write that finished at {}",
        first.saturating_add(slow)
    );
    engine.stop().await;
}

#[test]
fn times_at_and_before_the_epoch_are_kept() {
    let counters = Counters::default();
    assert_eq!(counters.snapshot().last_check_at, None);
    Counters::stamp(&counters.last_check_at, Timestamp::EPOCH);
    assert_eq!(counters.snapshot().last_check_at, Some(Timestamp::EPOCH));
    let before = Timestamp::from_unix_millis(-5);
    counters.failed(true, before);
    assert_eq!(counters.snapshot().last_email_failure_at, Some(before));
}

#[tokio::test(start_paused = true)]
async fn an_email_being_logged_counts_once_toward_the_limit() {
    let mut h = Harness::new();
    h.config.limits = Arc::new(Limits {
        monthly_alert_emails: Some(2),
        max_agents: None,
        ..Limits::UNLIMITED
    });
    let (first, second) = (h.first_slot(1, 20), h.first_slot(2, 20));
    assert!(first < second, "monitor 1 goes down first");
    // The first email is in the log while its log write is still running
    // when the second alert takes the account's last email.
    let slow = second.duration_since(first).unwrap() + 5 * SEC;
    h.store.with(|s| s.slow_email_log = Some(slow));
    for id in [1, 2] {
        h.add(http_monitor(id, 20, 1));
        h.link(id, id * 10, "email", &format!("ops{id}@example.com"));
        h.probe.set(id, down());
    }
    let engine = h.start();
    h.sleep_past(second.saturating_add(slow)).await;
    settle().await;

    assert_eq!(h.notifier.events("ops1@example.com"), vec!["down"]);
    assert_eq!(
        h.notifier.events("ops2@example.com"),
        vec!["down"],
        "the last email of the month is sent"
    );
    assert!(
        h.store
            .deliveries()
            .iter()
            .all(|(_, _, ok, code)| *ok && code.is_none()),
        "{:?}",
        h.store.deliveries()
    );
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn an_email_that_could_not_be_logged_still_counts() {
    let mut h = Harness::new();
    h.config.limits = Arc::new(Limits {
        monthly_alert_emails: Some(1),
        max_agents: None,
        ..Limits::UNLIMITED
    });
    assert!(h.first_slot(1, 20) < h.first_slot(2, 20));
    // The first write and every retry fail.
    h.store
        .with(|s| s.fail_deliveries = 1 + DELIVERY_LOG_RETRIES.len() as u32);
    for id in [1, 2] {
        h.add(http_monitor(id, 20, 1));
        h.link(id, id * 10, "email", &format!("ops{id}@example.com"));
        h.probe.set(id, down());
    }
    let engine = h.start();
    h.sleep_past(h.first_slot(2, 20)).await;
    settle().await;

    assert_eq!(h.notifier.events("ops1@example.com"), vec!["down"]);
    assert!(h.notifier.sent("ops2@example.com").is_empty());
    assert_eq!(
        h.store.deliveries(),
        vec![(20, "down".into(), false, Some("email_limit".into()))]
    );
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn an_email_whose_log_reply_was_lost_counts_once() {
    // Limit 2. The first email's log write is stored but its reply is lost,
    // so the write fails; it must not also count as unlogged, which would
    // refuse the second email.
    let mut h = Harness::new();
    h.config.limits = Arc::new(Limits {
        monthly_alert_emails: Some(2),
        max_agents: None,
        ..Limits::UNLIMITED
    });
    assert!(h.first_slot(1, 20) < h.first_slot(2, 20));
    h.store.with(|s| s.lose_delivery_replies = 1);
    for id in [1, 2] {
        h.add(http_monitor(id, 20, 1));
        h.link(id, id * 10, "email", &format!("ops{id}@example.com"));
        h.probe.set(id, down());
    }
    let engine = h.start();
    h.sleep_past(h.first_slot(2, 20)).await;
    settle().await;

    assert_eq!(h.notifier.events("ops1@example.com"), vec!["down"]);
    assert_eq!(h.notifier.events("ops2@example.com"), vec!["down"]);
    assert_eq!(
        h.store.deliveries(),
        vec![
            (10, "down".into(), true, None),
            (20, "down".into(), true, None)
        ]
    );
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn shutdown_lets_a_check_in_flight_finish() {
    let h = Harness::new();
    *h.probe.delay.lock().unwrap() = 5 * SEC;
    h.add(http_monitor(1, 20, 1));
    h.link(1, 10, "webhook", "hook");
    h.probe.set(1, down());
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 20)).await;
    assert_eq!(engine.handle.stats().checks_in_flight, 1);

    let stopping = Instant::now();
    let handle = engine.handle.clone();
    engine.stop().await;
    assert_eq!(
        Instant::now() - stopping,
        5 * SEC - Duration::from_millis(1)
    );
    // The check finished and went through the whole pipeline.
    assert_eq!(h.store.results(1).len(), 1);
    assert_eq!(h.store.incidents().len(), 1);
    assert_eq!(h.notifier.events("hook"), ["down"]);
    let stats = handle.stats();
    assert_eq!(stats.checks_in_flight, 0);
    assert_eq!(stats.monitors_scheduled, 0);

    // Nothing more runs, and the handle ignores changes.
    handle.monitor_changed(MonitorId(1));
    tokio::time::sleep(100 * SEC).await;
    assert_eq!(h.probe.calls(1).len(), 1);
}

/// Handing over, as when the node loses the alert lease, starts no new
/// check, but the check in flight finishes: its result and transition are
/// stored and its alert is sent. The next engine adopts the outage without
/// a second alert.
#[tokio::test(start_paused = true)]
async fn handing_over_finishes_the_check_in_flight_and_its_alert() {
    let h = Harness::new();
    *h.probe.delay.lock().unwrap() = 5 * SEC;
    h.add(http_monitor(1, 20, 1));
    h.link(1, 10, "webhook", "hook");
    h.probe.set(1, down());
    let first = h.start();
    h.sleep_past(h.first_slot(1, 20)).await;
    assert_eq!(first.handle.stats().checks_in_flight, 1);

    let handing_over = Instant::now();
    first.hand_over.cancel();
    settle().await;
    assert!(!first.handle.scheduling());
    assert!(!first.checks_stopped.is_finished());
    first.checks_stopped.await.unwrap();
    assert_eq!(
        Instant::now() - handing_over,
        5 * SEC - Duration::from_millis(1)
    );
    assert_eq!(h.store.results(1).len(), 1);
    assert_eq!(h.store.incidents().len(), 1);
    first.task.await.unwrap().unwrap();
    assert_eq!(h.notifier.events("hook"), ["down"]);
    assert_eq!(h.probe.calls(1).len(), 1);

    // The next engine, still failing, keeps the outage and stays quiet.
    let second = h.start();
    tokio::time::sleep(100 * SEC).await;
    assert!(h.probe.calls(1).len() >= 5);
    assert_eq!(h.store.incidents().len(), 1);
    assert_eq!(h.notifier.events("hook"), ["down"]);
    second.stop().await;
}

/// Regression: a transition committed just before the lease is lost still
/// has its alert delivered, retries included, however long they take.
#[tokio::test(start_paused = true)]
async fn an_alert_committed_before_a_hand_over_is_delivered_with_its_retries() {
    let h = Harness::new();
    h.add(http_monitor(1, 60, 1));
    h.link(1, 10, "webhook", "flaky");
    h.link(1, 11, "email", "ops@example.com");
    h.subscriber(7, "sub@example.com", &[1]);
    h.notifier.script(
        "flaky",
        vec![
            Err(DeliveryError::HttpUnavailable { status: 500 }),
            Err(DeliveryError::HttpUnavailable { status: 500 }),
            Ok(()),
        ],
    );
    h.probe.set(1, down());
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 60)).await;
    settle().await;
    assert_eq!(h.store.incidents().len(), 1);
    assert_eq!(h.notifier.sent("flaky").len(), 1);

    engine.hand_over.cancel();
    engine.checks_stopped.await.unwrap();
    assert!(!engine.task.is_finished(), "the alert is still retrying");
    engine.task.await.unwrap().unwrap();
    assert_eq!(h.notifier.events("flaky"), ["down", "down", "down"]);
    assert_eq!(h.notifier.events("ops@example.com"), ["down"]);
    assert_eq!(h.notifier.emails().len(), 1);
    let mut log = h.store.deliveries();
    log.sort();
    assert_eq!(log.iter().filter(|d| d.0 == 10 && d.2).count(), 1);
    // No check started after the hand-over.
    assert_eq!(h.probe.calls(1).len(), 1);
}

/// A shutdown during a hand-over still gives up at the grace deadline.
#[tokio::test(start_paused = true)]
async fn a_shutdown_during_a_hand_over_ends_it_within_the_grace() {
    let mut h = Harness::new();
    h.config.shutdown_grace = 10 * SEC;
    *h.probe.delay.lock().unwrap() = 500 * SEC;
    h.add(http_monitor(1, 20, 1));
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 20)).await;
    engine.hand_over.cancel();
    tokio::time::sleep(100 * SEC).await;
    assert!(!engine.task.is_finished(), "a hand-over has no deadline");
    let stopping = Instant::now();
    engine.shutdown.cancel();
    engine.task.await.unwrap().unwrap();
    assert_eq!(Instant::now() - stopping, 10 * SEC);
    assert!(engine.checks_stopped.is_finished());
}

/// An engine handed over while it loads its monitors stops at once and
/// schedules none.
#[tokio::test(start_paused = true)]
async fn handing_over_while_loading_schedules_nothing() {
    let h = Harness::new();
    h.store.with(|s| s.startup_delay = 3600 * SEC);
    h.add(http_monitor(1, 20, 1));
    let engine = h.start();
    tokio::time::sleep(SEC).await;
    assert!(!engine.handle.scheduling());
    let handing_over = Instant::now();
    engine.hand_over.cancel();
    engine.checks_stopped.await.unwrap();
    engine.task.await.unwrap().unwrap();
    assert_eq!(Instant::now(), handing_over);
    tokio::time::sleep(100 * SEC).await;
    assert!(h.probe.calls(1).is_empty());
    assert!(!engine.handle.scheduling());
}

/// Regression: a check whose write never completes holds a hand-over up
/// for [`HAND_OVER_DRAIN`] at most. It is then aborted, so the engine stops
/// checking and the next one can start, and the next one's check, which
/// finds the monitor still down, opens the incident and alerts.
#[tokio::test(start_paused = true)]
async fn a_hand_over_aborts_a_check_stuck_on_its_write_after_the_bound() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    h.link(1, 10, "webhook", "hook");
    h.probe.set(1, down());
    h.store.with(|s| s.hang_open_incident = true);
    let first = h.start();
    h.sleep_past(h.first_slot(1, 20)).await;
    settle().await;
    assert!(h.store.incidents().is_empty());

    // The lease is lost: the stuck check holds the hand-over up to the
    // bound, and no longer.
    let handing_over = Instant::now();
    first.hand_over.cancel();
    tokio::time::sleep(HAND_OVER_DRAIN - SEC).await;
    assert!(!first.checks_stopped.is_finished());
    // Bounded, so a drain that never ends fails the test rather than
    // hanging it.
    tokio::time::timeout(2 * SEC, first.checks_stopped)
        .await
        .expect("the drain outlasted its bound")
        .unwrap();
    assert_eq!(Instant::now() - handing_over, HAND_OVER_DRAIN);
    tokio::time::timeout(SEC, first.task)
        .await
        .expect("the engine did not stop after its checks")
        .unwrap()
        .unwrap();
    assert!(h.store.incidents().is_empty());
    assert!(h.notifier.sent("hook").is_empty());

    // A fresh grant: the next engine starts and checks.
    h.store.with(|s| s.hang_open_incident = false);
    let calls = h.probe.calls(1).len();
    let second = h.start();
    tokio::time::sleep(25 * SEC).await;
    assert!(second.handle.scheduling());
    assert!(h.probe.calls(1).len() > calls);
    assert_eq!(h.store.incidents().len(), 1);
    assert_eq!(h.notifier.events("hook"), ["down"]);
    second.stop().await;
}

/// Regression: a hand-over while a background reload claims one window's
/// start drops that claim and makes no other, so the engine stops
/// checking at once.
#[tokio::test(start_paused = true)]
async fn handing_over_during_a_background_claim_claims_nothing_more() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    h.window(1, ts(T0 + 30_000), ts(T0 + 3_600_000), &[1]);
    h.window(2, ts(T0 + 30_000), ts(T0 + 3_600_000), &[1]);
    h.subscriber(7, "sub@example.com", &[1]);
    let engine = h.start();
    settle().await;
    // Window 1's claim, the first, hangs.
    h.store.with(|s| s.slow_claim = 3600 * SEC);
    tokio::time::sleep(31 * SEC).await;
    let handing_over = Instant::now();
    engine.hand_over.cancel();
    engine.checks_stopped.await.unwrap();
    engine.task.await.unwrap().unwrap();
    assert!(Instant::now() - handing_over < SEC);
    tokio::time::sleep(3600 * SEC).await;
    let notified: Vec<bool> = h
        .store
        .with(|s| s.windows.iter().map(|w| w.start_notified).collect());
    assert_eq!(notified, [false, false]);
    assert!(h.notifier.emails().is_empty());
}

/// Regression: a maintenance claim that never returns, as on a row an
/// idle transaction holds locked, does not hold up the monitors: they are
/// scheduled at once and checked, in maintenance as the windows read says.
/// A hand-over then stops at once, and the next engine claims and
/// announces the window.
#[tokio::test(start_paused = true)]
async fn a_stuck_maintenance_claim_holds_up_no_check() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    h.add(http_monitor(2, 20, 1));
    h.window(1, ts(T0 - 60_000), ts(T0 + 3_600_000), &[1]);
    h.subscriber(7, "sub@example.com", &[1]);
    h.store.with(|s| s.slow_claim = 36_000 * SEC);
    let first = h.start();
    settle().await;
    assert!(first.handle.scheduling());
    tokio::time::sleep(41 * SEC).await;
    assert!(!h.probe.calls(1).is_empty());
    assert!(!h.probe.calls(2).is_empty());
    // Monitor 1 is in the window, read at startup though never claimed.
    assert!(!h.store.with(|s| s.maintenance_results.is_empty()));
    assert!(h.store.results(1).is_empty());
    assert!(!h.store.results(2).is_empty());
    assert!(h.notifier.emails().is_empty());

    let handing_over = Instant::now();
    first.hand_over.cancel();
    first.checks_stopped.await.unwrap();
    first.task.await.unwrap().unwrap();
    assert_eq!(Instant::now(), handing_over);

    // The cut-off claim did not commit; the next engine claims and
    // announces the window.
    let second = h.start();
    settle().await;
    assert!(second.handle.scheduling());
    assert_eq!(h.notifier.emails().len(), 1);
    second.stop().await;
}

#[tokio::test(start_paused = true)]
async fn admission_skips_slots_without_health_changes_and_resumes() {
    use std::sync::atomic::AtomicBool;
    struct Gate(AtomicBool);
    #[async_trait]
    impl crate::LimitsSource for Gate {
        async fn limits(&self, _: AccountId) -> Limits {
            Limits::UNLIMITED
        }
        fn admit_check(&self, _: &Check) -> bool {
            self.0.load(Ordering::Relaxed)
        }
    }
    let gate = Arc::new(Gate(AtomicBool::new(false)));
    let mut h = Harness::new();
    h.config.limits = gate.clone();
    h.add(http_monitor(1, 60, 1));
    let engine = h.start();
    let first = h.first_slot(1, 60);
    for n in 0..3 {
        h.sleep_past(first.saturating_add(n * 60 * SEC)).await;
        settle().await;
        assert_eq!(engine.handle.stats().skipped_slots, u64::from(n + 1));
    }
    let stats = engine.handle.stats();
    let counts = figures(&engine);
    assert!(!counts.span.is_zero());
    assert_eq!((counts.expected, counts.stored), (0, 0));
    assert_eq!(stats.checks_completed, 0);
    assert!(h.probe.calls(1).is_empty());
    assert!(h.store.results(1).is_empty());
    assert!(h.store.incidents().is_empty());
    gate.0.store(true, Ordering::Relaxed);
    h.sleep_past(first.saturating_add(180 * SEC)).await;
    settle().await;
    assert_eq!(h.probe.calls(1).len(), 1);
    assert_eq!(h.store.results(1).len(), 1);
    gate.0.store(false, Ordering::Relaxed);
    h.sleep_past(first.saturating_add(275 * SEC)).await;
    let counts = figures(&engine);
    assert_eq!((counts.expected, counts.stored), (1, 1));
    // Wake the 300 s slot after the 360 s and 420 s slots also fell due.
    // Only the 300 s slot was explicitly denied. The other two remain owed.
    let before = engine.handle.stats().skipped_slots;
    tokio::time::advance(150 * SEC).await;
    settle().await;
    assert_eq!(engine.handle.stats().skipped_slots, before + 3);
    h.sleep_past(first.saturating_add(525 * SEC)).await;
    let counts = figures(&engine);
    assert_eq!((counts.expected, counts.stored), (3, 1));
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn shutdown_gives_up_at_the_grace_deadline() {
    let mut h = Harness::new();
    h.config.shutdown_grace = 10 * SEC;
    *h.probe.delay.lock().unwrap() = 50 * SEC;
    h.add(http_monitor(1, 60, 1));
    h.add(http_monitor(2, 60, 1));
    h.link(2, 20, "webhook", "stuck");
    h.notifier
        .script("stuck", vec![Err(DeliveryError::Transport); 10]);
    h.probe.set(2, down());
    let engine = h.start();
    // Monitor 2 goes down and its alert retries; monitor 1 is mid-check.
    tokio::time::sleep(70 * SEC).await;
    let handle = engine.handle.clone();
    let stopping = Instant::now();
    engine.stop().await;
    assert!(Instant::now() - stopping <= 10 * SEC);
    assert_eq!(handle.stats().checks_in_flight, 0);
}

#[tokio::test(start_paused = true)]
async fn falling_behind_skips_slots_instead_of_bursting() {
    let mut h = Harness::new();
    h.config.max_concurrent_checks = 1;
    *h.probe.delay.lock().unwrap() = 15 * SEC;
    for id in 1..=3 {
        h.add(http_monitor(id, 20, 1));
    }
    let engine = h.start();
    tokio::time::sleep(400 * SEC).await;
    let stats = engine.handle.stats();
    assert!(stats.skipped_slots > 0, "{stats:?}");
    for id in 1..=3 {
        let calls = h.probe.calls(id);
        // Never two checks of one monitor within an interval.
        for pair in calls.windows(2) {
            assert!(pair[1].duration_since(pair[0]).unwrap() >= 20 * SEC);
        }
    }
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn maintenance_prunes_by_retention_at_startup() {
    let h = Harness::new();
    let engine = h.start();
    settle().await;
    let pruned = h.store.with(|s| s.pruned.clone());
    let retention = h.config.retention;
    let before = |keep: Duration| ts(T0 - keep.as_millis() as i64);
    assert_eq!(
        pruned,
        vec![
            ("outbox", before(retention.deliveries)),
            ("results", before(retention.results)),
            ("rollups", before(retention.rollups)),
            ("deliveries", before(retention.deliveries)),
            ("sessions", ts(T0)),
            (
                "unconfirmed subscribers",
                before(retention.unconfirmed_subscribers)
            ),
            ("agent batch ids", ts(T0 - 86_400_000)),
        ]
    );
    tokio::time::sleep(h.config.maintenance_interval).await;
    assert_eq!(h.store.with(|s| s.pruned.len()), 14);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn short_delivery_retention_keeps_this_months_email_count() {
    let mut h = Harness::new();
    h.config.retention.deliveries = Duration::from_secs(86_400);
    let engine = h.start();
    settle().await;
    let cutoff = h.store.with(|s| {
        s.pruned
            .iter()
            .find(|(what, _)| *what == "deliveries")
            .map(|(_, at)| *at)
    });
    // Engine time is 2027-01-15T08:00Z; the month began on 2027-01-01.
    let (month_start, _) = uptimefish_storage::month_bounds(ts(T0));
    assert!(ts(T0 - 86_400_000) > month_start);
    assert_eq!(cutoff, Some(month_start));
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_stored_ping_that_was_never_reported_recovers_on_startup() {
    let h = Harness::new();
    h.add(heartbeat_monitor(1, 60, Duration::ZERO, 1));
    h.link(1, 10, "webhook", "hook");
    // Down since T0 - 120 s, with its incident open; the API then stored a
    // ping at T0 - 10 s but the engine stopped before hearing about it.
    h.store.with(|s| {
        let mut state = MonitorState::new();
        state.observe(
            &Outcome::Down {
                failure: Failure::HeartbeatOverdue,
            },
            ts(T0 - 120_000),
            NonZeroU32::MIN,
        );
        s.states.insert(MonitorId(1), state);
        s.incidents.push(IncidentRecord {
            id: IncidentId(1),
            account: ACCOUNT,
            incident: Incident {
                monitor: MonitorId(1),
                started_at: ts(T0 - 120_000),
                resolved_at: None,
                cause: Failure::HeartbeatOverdue,
            },
        });
        s.monitors.get_mut(&MonitorId(1)).unwrap().last_ping_at = Some(ts(T0 - 10_000));
    });
    let engine = h.start();
    settle().await;
    assert_eq!(h.store.incidents()[0].resolved_at, Some(ts(T0 - 10_000)));
    assert_eq!(h.store.state(1).status, Status::Up);
    assert_eq!(h.notifier.events("hook"), ["recovered"]);
    // The deadline counts from that ping.
    tokio::time::sleep(49 * SEC).await;
    assert_eq!(h.store.incidents().len(), 1);
    tokio::time::sleep(2 * SEC).await;
    assert_eq!(h.store.incidents().len(), 2);
    engine.stop().await;
}

/// An open heartbeat incident from before the start, as `down_at` left it.
fn open_heartbeat_outage(s: &mut StoreInner, down_at: Timestamp) -> MonitorState {
    let mut state = MonitorState::new();
    state.observe(
        &Outcome::Down {
            failure: Failure::HeartbeatOverdue,
        },
        down_at,
        NonZeroU32::MIN,
    );
    s.incidents.push(IncidentRecord {
        id: IncidentId(s.incidents.len() as u64 + 1),
        account: ACCOUNT,
        incident: Incident {
            monitor: MonitorId(1),
            started_at: down_at,
            resolved_at: None,
            cause: Failure::HeartbeatOverdue,
        },
    });
    state
}

#[tokio::test(start_paused = true)]
async fn a_stored_ping_recovers_a_monitor_resumed_while_stopped() {
    let h = Harness::new();
    h.add(heartbeat_monitor(1, 60, Duration::ZERO, 1));
    h.link(1, 10, "webhook", "hook");
    // Went down, was paused, then unpaused and pinged while the engine was
    // stopped. Starting resumes it at T0, after the ping.
    h.store.with(|s| {
        let mut state = open_heartbeat_outage(s, ts(T0 - 300_000));
        state.pause(ts(T0 - 200_000));
        s.states.insert(MonitorId(1), state);
        s.monitors.get_mut(&MonitorId(1)).unwrap().last_ping_at = Some(ts(T0 - 10_000));
    });
    let engine = h.start();
    settle().await;
    assert_eq!(h.store.incidents()[0].resolved_at, Some(ts(T0 - 10_000)));
    assert_eq!(h.store.state(1).status, Status::Up);
    assert_eq!(h.notifier.events("hook"), ["recovered"]);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_stored_ping_clears_misses_counted_before_a_restart() {
    let h = Harness::new();
    h.add(heartbeat_monitor(1, 60, Duration::ZERO, 3));
    // Up with two misses counted, then pinged at T0 - 10 s while stopped.
    h.store.with(|s| {
        let mut state = MonitorState::new();
        state.observe(&up(), ts(T0 - 300_000), NonZeroU32::MIN);
        let threshold = NonZeroU32::new(3).unwrap();
        state.observe(&down(), ts(T0 - 120_000), threshold);
        state.observe(&down(), ts(T0 - 60_000), threshold);
        s.states.insert(MonitorId(1), state);
        s.monitors.get_mut(&MonitorId(1)).unwrap().last_ping_at = Some(ts(T0 - 10_000));
    });
    let engine = h.start();
    settle().await;
    assert_eq!(h.store.state(1).consecutive_failures, 0);
    // The next miss, a minute after the ping, is the first of three.
    tokio::time::sleep(51 * SEC).await;
    assert_eq!(h.store.results(1).len(), 1);
    assert_eq!(h.store.state(1).consecutive_failures, 1);
    assert!(h.store.incidents().is_empty());
    engine.stop().await;
}

/// A missed heartbeat deadline as the engine stores it.
fn missed(id: u64, at: Timestamp) -> CheckResult {
    CheckResult {
        monitor: MonitorId(id),
        location: LocationId(1),
        started_at: at,
        elapsed: Duration::ZERO,
        outcome: Outcome::Down {
            failure: Failure::HeartbeatOverdue,
        },
        tls_days_remaining: None,
    }
}

#[tokio::test(start_paused = true)]
async fn an_expired_stored_ping_still_clears_older_misses() {
    let h = Harness::new();
    h.add(heartbeat_monitor(1, 60, Duration::ZERO, 3));
    // Two misses, then a ping at T0 - 90 s whose deadline passed while the
    // engine was stopped.
    h.store.with(|s| {
        let mut state = MonitorState::new();
        state.observe(&up(), ts(T0 - 300_000), NonZeroU32::MIN);
        let threshold = NonZeroU32::new(3).unwrap();
        for at in [ts(T0 - 200_000), ts(T0 - 140_000)] {
            state.observe(&down(), at, threshold);
            s.results.push(missed(1, at));
        }
        s.states.insert(MonitorId(1), state);
        s.monitors.get_mut(&MonitorId(1)).unwrap().last_ping_at = Some(ts(T0 - 90_000));
    });
    let engine = h.start();
    settle().await;
    // The ping cleared both; the deadline it missed is the first of three.
    assert_eq!(h.store.state(1).consecutive_failures, 1);
    assert!(h.store.incidents().is_empty());
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_stored_ping_older_than_the_last_miss_is_not_replayed() {
    let h = Harness::new();
    h.add(heartbeat_monitor(1, 60, Duration::ZERO, 3));
    // Pinged at T0 - 100 s and missed its deadline at T0 - 40 s.
    h.store.with(|s| {
        let mut state = MonitorState::new();
        state.observe(&up(), ts(T0 - 100_000), NonZeroU32::MIN);
        state.observe(&down(), ts(T0 - 40_000), NonZeroU32::new(3).unwrap());
        s.results.push(missed(1, ts(T0 - 40_000)));
        s.states.insert(MonitorId(1), state);
        s.monitors.get_mut(&MonitorId(1)).unwrap().last_ping_at = Some(ts(T0 - 100_000));
    });
    let engine = h.start();
    settle().await;
    // The miss stands, and is not counted again: the next is due an
    // interval after it, at T0 + 20 s.
    assert_eq!(h.store.state(1).consecutive_failures, 1);
    tokio::time::sleep(19 * SEC).await;
    assert_eq!(h.store.state(1).consecutive_failures, 1);
    tokio::time::sleep(2 * SEC).await;
    assert_eq!(h.store.state(1).consecutive_failures, 2);
    assert_eq!(h.store.state(1).last_failure_at, Some(ts(T0 + 20_000)));
    engine.stop().await;
}

/// Starts a heartbeat monitor, interval 60 s, no grace, threshold 2, that
/// misses its first deadline at 60 s, then restarts the engine at 61 s.
async fn restart_after_a_counted_miss(h: &Harness) -> Running {
    h.add(heartbeat_monitor(1, 60, Duration::ZERO, 2));
    h.link(1, 10, "webhook", "hook");
    let engine = h.start();
    tokio::time::sleep(61 * SEC).await;
    assert_eq!(h.store.state(1).consecutive_failures, 1);
    assert_eq!(h.store.results(1).len(), 1);
    engine.stop().await;
    let engine = h.start();
    settle().await;
    // The deadline at 60 s was counted before the restart; it is not
    // counted again.
    assert_eq!(h.store.state(1).consecutive_failures, 1);
    assert_eq!(h.store.results(1).len(), 1);
    assert!(h.store.incidents().is_empty());
    assert!(h.notifier.events("hook").is_empty());
    engine
}

/// Regression: a restart, as at a hand-over, does not count a heartbeat
/// deadline counted before it a second time; the next miss is due an
/// interval after the counted one.
#[tokio::test(start_paused = true)]
async fn a_restart_does_not_count_a_counted_heartbeat_deadline_again() {
    let h = Harness::new();
    let engine = restart_after_a_counted_miss(&h).await;
    tokio::time::sleep(57 * SEC).await;
    assert!(h.store.incidents().is_empty());
    assert_eq!(h.store.results(1).len(), 1);
    tokio::time::sleep(3 * SEC).await;
    let incidents = h.store.incidents();
    assert_eq!(incidents.len(), 1);
    assert_eq!(incidents[0].started_at, ts(T0 + 120_000));
    assert_eq!(h.notifier.events("hook"), ["down"]);
    engine.stop().await;
}

/// Regression: after a restart that kept a counted miss, a ping before
/// the next deadline clears it, and no incident opens.
#[tokio::test(start_paused = true)]
async fn a_ping_after_a_restart_clears_a_counted_miss() {
    let h = Harness::new();
    let engine = restart_after_a_counted_miss(&h).await;
    tokio::time::sleep(29 * SEC).await;
    engine.handle.heartbeat(MonitorId(1), h.clock.now());
    settle().await;
    assert_eq!(h.store.state(1).consecutive_failures, 0);
    assert_eq!(h.store.state(1).status, Status::Up);
    // The next deadline counts from the ping, at 150 s.
    tokio::time::sleep(40 * SEC).await;
    assert!(h.store.incidents().is_empty());
    assert!(h.notifier.events("hook").is_empty());
    assert_eq!(h.store.results(1).len(), 1);
    engine.stop().await;
}

/// Regression for #87: a monitor created at 0 s fails an HTTP check at
/// 3,599 s, then becomes a one-hour heartbeat monitor while no engine runs,
/// and an engine starts at 3,601 s. The API started its saved state over,
/// so the HTTP failure is not taken for a counted miss: the deadline due at
/// 3,600 s is counted at once, not postponed to 7,199 s.
#[tokio::test(start_paused = true)]
async fn a_switch_to_heartbeat_before_a_start_does_not_postpone_its_deadline() {
    let h = Harness::new();
    h.add(heartbeat_monitor(1, 3600, Duration::ZERO, 1));
    h.link(1, 10, "webhook", "hook");
    let created = ts(T0 - 3_601_000);
    h.store.with(|s| {
        s.monitors.get_mut(&MonitorId(1)).unwrap().created_at = created;
        let threshold = NonZeroU32::new(2).unwrap();
        let mut state = MonitorState::new();
        state.observe(&up(), ts(T0 - 3_000_000), threshold);
        state.observe(&down(), ts(T0 - 2_000), threshold);
        // As the API leaves it when the check changes, at 3,600.5 s.
        state.start_over(ts(T0 - 500), false);
        s.states.insert(MonitorId(1), state);
    });
    let engine = h.start();
    settle().await;
    let results = h.store.results(1);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].started_at, ts(T0));
    assert_eq!(
        results[0].outcome,
        Outcome::Down {
            failure: Failure::HeartbeatOverdue
        }
    );
    assert_eq!(h.store.incidents()[0].started_at, ts(T0));
    assert_eq!(h.notifier.events("hook"), ["down"]);
    engine.stop().await;
}

/// Regression for #87, in a running engine: a monitor that becomes a
/// heartbeat monitor right after an HTTP check failed starts its state
/// over in memory too. The failure neither stands in for a missed
/// deadline nor counts toward the heartbeat's threshold, and the engine's
/// next write does not save it again.
#[tokio::test(start_paused = true)]
async fn a_switch_to_heartbeat_in_a_running_engine_does_not_postpone_its_deadline() {
    let h = Harness::new();
    h.add(http_monitor(1, 60, 2));
    // Created a minute ago: as a heartbeat monitor, its first deadline was
    // due at T0.
    h.store.with(|s| {
        s.monitors.get_mut(&MonitorId(1)).unwrap().created_at = ts(T0 - 60_000);
    });
    h.probe.set(1, down());
    let engine = h.start();
    let failed = h.first_slot(1, 60);
    h.sleep_past(failed).await;
    assert_eq!(h.store.state(1).consecutive_failures, 1);
    assert_eq!(h.store.state(1).last_failure_at, Some(failed));

    h.store.edit(1, |m| {
        m.check = Check::Heartbeat(HeartbeatCheck {
            grace: Duration::ZERO,
        });
    });
    engine.handle.monitor_changed(MonitorId(1));
    settle().await;
    // The deadline at T0 is counted now, as the first miss of two.
    let switched = h.clock.now();
    let results = h.store.results(1);
    assert_eq!(results.len(), 2);
    assert!(results[1].started_at <= switched && results[1].started_at > failed);
    let state = h.store.state(1);
    assert_eq!(state.consecutive_failures, 1);
    assert_eq!(state.last_failure_at, Some(results[1].started_at));
    assert!(h.store.incidents().is_empty());
    engine.stop().await;
}

/// A switch between a heartbeat and an active check leaves an open
/// incident open; the new check's first pass closes it, alerting once.
#[tokio::test(start_paused = true)]
async fn a_switch_keeps_an_open_incident_for_the_new_check_to_close() {
    let h = Harness::new();
    h.add(http_monitor(1, 60, 1));
    h.link(1, 10, "webhook", "hook");
    h.probe.set(1, down());
    let engine = h.start();
    let failed = h.first_slot(1, 60);
    h.sleep_past(failed).await;
    assert_eq!(h.notifier.events("hook"), ["down"]);

    h.store.edit(1, |m| {
        m.check = Check::Heartbeat(HeartbeatCheck {
            grace: Duration::ZERO,
        });
    });
    engine.handle.monitor_changed(MonitorId(1));
    settle().await;
    let state = h.store.state(1);
    assert_eq!(state.status, Status::Pending);
    assert_eq!(state.consecutive_failures, 0);
    assert_eq!(state.outage_since, Some(failed));
    assert!(h.store.incidents()[0].is_open());

    engine.handle.heartbeat(MonitorId(1), h.clock.now());
    settle().await;
    assert_eq!(h.store.state(1).status, Status::Up);
    assert_eq!(h.store.incidents().len(), 1);
    assert!(!h.store.incidents()[0].is_open());
    assert_eq!(h.notifier.events("hook"), ["down", "recovered"]);
    engine.stop().await;
}

/// Regression for #87's review: an HTTP check still running when the
/// monitor becomes a heartbeat monitor finishes after the change is
/// reported. Its result is kept in the history, but it was a check the
/// monitor no longer has: it opens no incident and sends no alert.
#[tokio::test(start_paused = true)]
async fn a_check_of_the_old_kind_that_ends_after_a_switch_is_not_applied() {
    let h = Harness::new();
    h.add(http_monitor(1, 60, 1));
    h.link(1, 10, "webhook", "hook");
    h.probe.set(1, down());
    *h.probe.delay.lock().unwrap() = 5 * SEC;
    let engine = h.start();
    let slot = h.first_slot(1, 60);
    h.sleep_past(slot).await;
    assert_eq!(h.probe.calls(1), [slot]);

    h.store.edit(1, |m| {
        m.check = Check::Heartbeat(HeartbeatCheck {
            grace: Duration::ZERO,
        });
        m.interval = interval(3600);
    });
    engine.handle.monitor_changed(MonitorId(1));
    tokio::time::sleep(6 * SEC).await;
    let results = h.store.results(1);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].started_at, slot);
    assert!(h.store.incidents().is_empty());
    assert!(h.notifier.events("hook").is_empty());
    let state = h.store.state(1);
    assert_eq!(state.status, Status::Pending);
    assert_eq!(state.consecutive_failures, 0);
    assert_eq!(engine.handle.stats().check_results_stored, 1);
    // It is a heartbeat monitor now: no more checks.
    tokio::time::sleep(120 * SEC).await;
    assert_eq!(h.probe.calls(1).len(), 1);
    engine.stop().await;
}

/// A pause reported while a check runs takes effect once it ends: the
/// check's result is stored, but no further slot is booked.
#[tokio::test(start_paused = true)]
async fn a_pause_reported_during_a_check_holds_after_it() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    *h.probe.delay.lock().unwrap() = 5 * SEC;
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 20)).await;
    h.store.edit(1, |m| m.paused = true);
    engine.handle.monitor_changed(MonitorId(1));
    tokio::time::sleep(6 * SEC).await;
    assert_eq!(h.store.results(1).len(), 1);
    assert_eq!(h.store.state(1).status, Status::Paused);
    assert_eq!(engine.handle.stats().monitors_scheduled, 0);
    tokio::time::sleep(60 * SEC).await;
    assert_eq!(h.probe.calls(1).len(), 1);
    engine.stop().await;
}

/// Regression for #87's review: a heartbeat deadline that comes after the
/// monitor became an active check, before the change was reported, counts
/// no miss. The read of the last ping finds the change and applies it.
#[tokio::test(start_paused = true)]
async fn a_deadline_after_an_unreported_switch_counts_no_miss() {
    let h = Harness::new();
    h.add(heartbeat_monitor(1, 60, Duration::ZERO, 1));
    h.link(1, 10, "webhook", "hook");
    h.probe.set(1, up());
    let engine = h.start();
    settle().await;
    h.store.edit(1, |m| {
        m.check = Check::Http(HttpCheck::get(Url::parse("https://example.com/").unwrap()));
    });
    tokio::time::sleep(61 * SEC).await;
    assert!(h.store.results(1).iter().all(|r| r.outcome.is_up()));
    assert!(h.store.incidents().is_empty());
    assert!(h.notifier.events("hook").is_empty());
    // It runs as an HTTP monitor from then on.
    tokio::time::sleep(60 * SEC).await;
    assert!(!h.probe.calls(1).is_empty());
    assert_eq!(h.store.state(1).status, Status::Up);
    engine.stop().await;
}

/// An edit that keeps a heartbeat monitor a heartbeat keeps the miss it
/// counted, in memory and across a restart, as in
/// [`a_restart_does_not_count_a_counted_heartbeat_deadline_again`].
#[tokio::test(start_paused = true)]
async fn an_edit_that_keeps_a_heartbeat_keeps_its_counted_miss() {
    let h = Harness::new();
    h.add(heartbeat_monitor(1, 60, Duration::ZERO, 2));
    h.link(1, 10, "webhook", "hook");
    let engine = h.start();
    tokio::time::sleep(61 * SEC).await;
    assert_eq!(h.store.state(1).consecutive_failures, 1);
    h.store.edit(1, |m| m.name = "renamed".to_owned());
    engine.handle.monitor_changed(MonitorId(1));
    settle().await;
    assert_eq!(h.store.state(1).consecutive_failures, 1);
    assert_eq!(h.store.results(1).len(), 1);
    engine.stop().await;

    let engine = h.start();
    settle().await;
    assert_eq!(h.store.state(1).consecutive_failures, 1);
    assert_eq!(h.store.results(1).len(), 1);
    // The next miss is due at 120 s, and is the second of two.
    tokio::time::sleep(57 * SEC).await;
    assert!(h.store.incidents().is_empty());
    tokio::time::sleep(3 * SEC).await;
    let incidents = h.store.incidents();
    assert_eq!(incidents.len(), 1);
    assert_eq!(incidents[0].started_at, ts(T0 + 120_000));
    assert_eq!(h.notifier.events("hook"), ["down"]);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_ping_before_a_legacy_outage_is_not_replayed() {
    let h = Harness::new();
    h.add(heartbeat_monitor(1, 60, Duration::ZERO, 1));
    h.link(1, 10, "webhook", "hook");
    // Down since T0 - 120 s, saved before `outage_since` existed, with the
    // miss that took it down already pruned; pinged before that.
    h.store.with(|s| {
        let mut state = open_heartbeat_outage(s, ts(T0 - 120_000));
        state.outage_since = None;
        state.last_failure_at = None;
        s.states.insert(MonitorId(1), state);
        s.monitors.get_mut(&MonitorId(1)).unwrap().last_ping_at = Some(ts(T0 - 180_000));
    });
    let engine = h.start();
    settle().await;
    assert_eq!(h.store.incidents()[0].resolved_at, None);
    assert!(h.notifier.events("hook").is_empty());
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_miss_whose_result_was_not_stored_still_outlasts_an_older_ping() {
    let h = Harness::new();
    h.add(heartbeat_monitor(1, 60, Duration::ZERO, 1));
    h.link(1, 10, "webhook", "hook");
    h.store.with(|s| {
        s.monitors.get_mut(&MonitorId(1)).unwrap().last_ping_at = Some(ts(T0));
    });
    let engine = h.start();
    settle().await;
    // The first miss opens an incident, but appending its result after that
    // commits fails: the state counts a miss that has no result.
    h.store.with(|s| s.fail_append = 1);
    tokio::time::sleep(61 * SEC).await;
    assert!(h.store.results(1).is_empty());
    assert_eq!(h.store.state(1).status, Status::Down);
    assert_eq!(h.notifier.events("hook"), ["down"]);
    // A reload does not let the older ping clear it.
    engine.handle.monitor_changed(MonitorId(1));
    settle().await;
    assert!(h.store.incidents()[0].is_open());
    assert_eq!(h.store.state(1).status, Status::Down);
    assert_eq!(h.notifier.events("hook"), ["down"]);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_observation_write_stores_and_counts_nothing() {
    let h = Harness::new();
    h.add(heartbeat_monitor(1, 60, Duration::ZERO, 2));
    let engine = h.start();
    // Writing the first miss, at 60 s, fails: neither its result nor the
    // state it led to is stored.
    h.store.with(|s| s.fail_record = 1);
    tokio::time::sleep(61 * SEC).await;
    assert!(h.store.results(1).is_empty());
    assert_eq!(h.store.state(1), MonitorState::new());
    // The engine did not count it either, so the miss at 120 s, also after
    // a reload, is the first of two.
    engine.handle.monitor_changed(MonitorId(1));
    settle().await;
    tokio::time::sleep(60 * SEC).await;
    assert_eq!(h.store.results(1).len(), 1);
    assert_eq!(h.store.state(1).consecutive_failures, 1);
    assert_eq!(h.store.state(1).last_failure_at, Some(ts(T0 + 120_000)));
    assert!(h.store.incidents().is_empty());
    // The one at 180 s is the second.
    tokio::time::sleep(60 * SEC).await;
    assert_eq!(h.store.results(1).len(), 2);
    assert_eq!(h.store.state(1).consecutive_failures, 2);
    assert_eq!(h.store.incidents().len(), 1);
    assert_eq!(h.store.incidents()[0].started_at, ts(T0 + 180_000));
    engine.stop().await;
}

/// Regression: a ping stored without a report, as by the other node's API
/// or while no engine ran here, is read at the deadline and moves it, so
/// the monitor does not go down.
#[tokio::test(start_paused = true)]
async fn a_ping_stored_without_a_report_moves_the_deadline() {
    let h = Harness::new();
    h.add(heartbeat_monitor(1, 30, 5 * SEC, 1));
    h.link(1, 10, "webhook", "hook");
    let engine = h.start();
    // Due 35 s after creation; a ping is stored at 20 s, never reported.
    tokio::time::sleep(20 * SEC).await;
    store_unreported_ping(&h, h.clock.now());
    tokio::time::sleep(16 * SEC).await;
    assert!(h.store.incidents().is_empty());
    assert!(h.store.results(1).is_empty());
    assert_eq!(h.store.state(1).consecutive_failures, 0);
    // The deadline counts from the stored ping: 55 s.
    tokio::time::sleep(18 * SEC).await;
    assert!(h.store.incidents().is_empty());
    tokio::time::sleep(2 * SEC).await;
    let incidents = h.store.incidents();
    assert_eq!(incidents.len(), 1);
    assert_eq!(incidents[0].started_at, ts(T0 + 55_000));
    assert_eq!(h.notifier.events("hook"), ["down"]);
    engine.stop().await;
}

/// A heartbeat whose last ping cannot be read at the deadline still goes
/// down: a failing database never holds back an alert.
#[tokio::test(start_paused = true)]
async fn a_failed_read_of_the_last_ping_still_counts_the_deadline() {
    let h = Harness::new();
    h.add(heartbeat_monitor(1, 30, 5 * SEC, 1));
    h.link(1, 10, "webhook", "hook");
    let engine = h.start();
    tokio::time::sleep(30 * SEC).await;
    h.store.with(|s| s.fail_monitor = 1);
    tokio::time::sleep(6 * SEC).await;
    assert_eq!(h.store.incidents().len(), 1);
    assert_eq!(h.notifier.events("hook"), ["down"]);
    engine.stop().await;
}

/// Regression: a read of the last ping that never returns does not hold
/// back the miss; after [`PING_READ_TIMEOUT`], 40 s, it counts.
#[tokio::test(start_paused = true)]
async fn a_stalled_read_of_the_last_ping_still_counts_the_deadline() {
    assert_eq!(PING_READ_TIMEOUT, 40 * SEC);
    let h = Harness::new();
    h.add(heartbeat_monitor(1, 30, 5 * SEC, 1));
    h.link(1, 10, "webhook", "hook");
    let engine = h.start();
    tokio::time::sleep(30 * SEC).await;
    h.store.with(|s| s.hang_monitor = 1);
    // Due at 35 s; the read gives up 40 s later.
    tokio::time::sleep(44 * SEC).await;
    assert!(h.store.incidents().is_empty());
    tokio::time::sleep(2 * SEC).await;
    let incidents = h.store.incidents();
    assert_eq!(incidents.len(), 1);
    assert_eq!(incidents[0].started_at, ts(T0 + 75_000));
    assert_eq!(h.notifier.events("hook"), ["down"]);
    engine.stop().await;
}

/// Regression: a read of the last ping that is slow, as when it queues for
/// a connection behind a busy pool, is waited for, so the ping it finds
/// still moves the deadline.
#[tokio::test(start_paused = true)]
async fn a_slow_read_of_the_last_ping_still_finds_a_newer_one() {
    let h = Harness::new();
    h.add(heartbeat_monitor(1, 30, 5 * SEC, 1));
    h.link(1, 10, "webhook", "hook");
    let engine = h.start();
    tokio::time::sleep(30 * SEC).await;
    // The read at the 35 s deadline takes 10 s; a ping is stored, never
    // reported, while it waits.
    h.store.with(|s| s.slow_monitor = 10 * SEC);
    tokio::time::sleep(10 * SEC).await;
    store_unreported_ping(&h, h.clock.now());
    tokio::time::sleep(10 * SEC).await;
    assert!(h.store.incidents().is_empty());
    assert!(h.store.results(1).is_empty());
    // The deadline counts from that ping: 40 + 35 = 75 s.
    tokio::time::sleep(24 * SEC).await;
    assert!(h.store.incidents().is_empty());
    tokio::time::sleep(2 * SEC).await;
    assert_eq!(h.store.incidents().len(), 1);
    assert_eq!(h.notifier.events("hook"), ["down"]);
    engine.stop().await;
}

/// Stores a heartbeat ping for monitor 1 at `at` without reporting it, as
/// the API does when its report to the engine is lost.
fn store_unreported_ping(h: &Harness, at: Timestamp) {
    h.store.with(|s| {
        s.monitors.get_mut(&MonitorId(1)).unwrap().last_ping_at = Some(at);
    });
}

#[tokio::test(start_paused = true)]
async fn an_unreported_ping_does_not_end_a_later_outage_after_pruning() {
    let h = Harness::new();
    h.add(heartbeat_monitor(1, 60, Duration::ZERO, 2));
    h.link(1, 10, "webhook", "hook");
    let engine = h.start();
    // A miss at 60 s, a ping at 70 s that the engine never hears about,
    // then a miss at 120 s that takes the monitor down: the read of the
    // last ping at that deadline fails, so the ping is not seen.
    tokio::time::sleep(61 * SEC).await;
    tokio::time::sleep(9 * SEC).await;
    store_unreported_ping(&h, h.clock.now());
    h.store.with(|s| s.fail_monitor = 1);
    tokio::time::sleep(51 * SEC).await;
    assert_eq!(h.notifier.events("hook"), ["down"]);
    assert_eq!(h.store.incidents()[0].started_at, ts(T0 + 120_000));
    engine.stop().await;

    // Retention prunes the misses' results; then the engine restarts.
    h.store.with(|s| s.results.clear());
    let engine = h.start();
    settle().await;
    assert!(h.store.incidents()[0].is_open());
    assert_eq!(h.store.state(1).status, Status::Down);
    assert_eq!(h.notifier.events("hook"), ["down"]);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn an_unreported_ping_does_not_outlast_a_later_miss_after_pruning() {
    let h = Harness::new();
    h.add(heartbeat_monitor(1, 60, Duration::ZERO, 1));
    h.link(1, 10, "webhook", "hook");
    let engine = h.start();
    // Down at 60 s. A ping at 70 s is stored but never reported.
    tokio::time::sleep(61 * SEC).await;
    tokio::time::sleep(9 * SEC).await;
    store_unreported_ping(&h, h.clock.now());
    // The miss at 120 s comes after the ping, but writing it fails; the one
    // at 180 s is stored, result and state together. The reads of the last
    // ping at both deadlines fail, so the ping is not seen.
    h.store.with(|s| {
        s.fail_record = 1;
        s.fail_monitor = 2;
    });
    tokio::time::sleep(51 * SEC).await;
    assert_eq!(h.store.results(1).len(), 1);
    assert_eq!(h.store.state(1).last_failure_at, Some(ts(T0 + 60_000)));
    tokio::time::sleep(60 * SEC).await;
    assert_eq!(h.store.results(1).len(), 2);
    assert_eq!(h.store.state(1).last_failure_at, Some(ts(T0 + 180_000)));
    engine.stop().await;

    // Retention prunes the results; then the engine restarts. The ping came
    // after the outage began but before a miss, so it does not end it.
    h.store.with(|s| s.results.clear());
    let engine = h.start();
    settle().await;
    assert!(h.store.incidents()[0].is_open());
    assert_eq!(h.store.incidents().len(), 1);
    assert_eq!(h.store.state(1).status, Status::Down);
    assert_eq!(h.notifier.events("hook"), ["down"]);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_clock_stepping_back_does_not_let_an_older_ping_outlast_a_miss() {
    let h = Harness::new();
    h.add(heartbeat_monitor(1, 60, Duration::ZERO, 1));
    h.link(1, 10, "webhook", "hook");
    let engine = h.start();
    // Down at 60 s, a ping at 70 s that is never reported, a miss at 120 s.
    // The reads of the last ping at both deadlines fail, so the ping is
    // not seen.
    tokio::time::sleep(70 * SEC).await;
    store_unreported_ping(&h, h.clock.now());
    h.store.with(|s| s.fail_monitor = 2);
    tokio::time::sleep(51 * SEC).await;
    assert_eq!(h.store.state(1).last_failure_at, Some(ts(T0 + 120_000)));
    // The clock steps back 115 s; the deadline already armed for 180 s
    // fires a minute later and records a miss at 65 s.
    h.clock.step_back(115 * SEC);
    tokio::time::sleep(60 * SEC).await;
    assert_eq!(h.store.results(1).len(), 3);
    assert_eq!(h.store.state(1).last_failure_at, Some(ts(T0 + 120_000)));
    engine.stop().await;

    // Pruned and restarted, the ping at 70 s still came before a miss.
    h.store.with(|s| s.results.clear());
    let engine = h.start();
    settle().await;
    assert!(h.store.incidents()[0].is_open());
    assert_eq!(h.notifier.events("hook"), ["down"]);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_recovery_after_a_clock_step_ends_the_old_misses_hold() {
    let h = Harness::new();
    h.add(heartbeat_monitor(1, 60, Duration::ZERO, 1));
    h.link(1, 10, "webhook", "hook");
    let engine = h.start();
    // Down at 60 s, missed again at 120 s; then the clock steps back 115 s
    // and a ping reported at once, at 6 s, recovers it.
    tokio::time::sleep(121 * SEC).await;
    h.clock.step_back(115 * SEC);
    engine.handle.heartbeat(MonitorId(1), h.clock.now());
    settle().await;
    assert_eq!(h.notifier.events("hook"), ["down", "recovered"]);
    // A new outage at 66 s; a ping at 70 s is stored but never reported.
    tokio::time::sleep(64 * SEC).await;
    assert_eq!(h.store.incidents().len(), 2);
    assert_eq!(h.store.state(1).last_failure_at, Some(ts(T0 + 66_000)));
    store_unreported_ping(&h, h.clock.now());
    let ping = h.clock.now();
    engine.stop().await;

    // The miss at 120 s belonged to the cleared outage, so it does not keep
    // the ping from ending the new one on restart.
    let engine = h.start();
    settle().await;
    assert_eq!(h.store.incidents()[1].resolved_at, Some(ping));
    assert_eq!(h.store.state(1).status, Status::Up);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn misses_whose_results_were_pruned_outlast_an_older_ping() {
    let h = Harness::new();
    h.add(heartbeat_monitor(1, 60, Duration::ZERO, 3));
    // Two misses whose results are pruned, after a ping.
    h.store.with(|s| {
        let mut state = MonitorState::new();
        state.observe(&up(), ts(T0 - 9_000_000), NonZeroU32::MIN);
        let threshold = NonZeroU32::new(3).unwrap();
        state.observe(&down(), ts(T0 - 7_200_000), threshold);
        state.observe(&down(), ts(T0 - 7_140_000), threshold);
        s.states.insert(MonitorId(1), state);
        s.monitors.get_mut(&MonitorId(1)).unwrap().last_ping_at = Some(ts(T0 - 8_000_000));
    });
    let engine = h.start();
    settle().await;
    // The misses stand, and the overdue deadline is the third.
    assert_eq!(h.store.state(1).consecutive_failures, 3);
    assert_eq!(h.store.incidents().len(), 1);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_legacy_state_with_misses_does_not_replay_a_ping() {
    let h = Harness::new();
    h.add(heartbeat_monitor(1, 60, Duration::ZERO, 3));
    // Saved before failures recorded their time: it cannot tell whether
    // the ping came before or after the misses, so it keeps them.
    h.store.with(|s| {
        let mut state = MonitorState::new();
        state.observe(&up(), ts(T0 - 300_000), NonZeroU32::MIN);
        state.observe(&down(), ts(T0 - 60_000), NonZeroU32::new(3).unwrap());
        state.last_failure_at = None;
        s.states.insert(MonitorId(1), state);
        s.monitors.get_mut(&MonitorId(1)).unwrap().last_ping_at = Some(ts(T0 - 10_000));
    });
    let engine = h.start();
    settle().await;
    assert_eq!(h.store.state(1).consecutive_failures, 1);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_longer_interval_does_not_recover_from_an_old_ping() {
    let h = Harness::new();
    h.add(heartbeat_monitor(1, 20, Duration::ZERO, 1));
    h.link(1, 10, "webhook", "hook");
    h.store.with(|s| {
        s.monitors.get_mut(&MonitorId(1)).unwrap().last_ping_at = Some(ts(T0));
    });
    let engine = h.start();
    tokio::time::sleep(21 * SEC).await;
    assert_eq!(h.notifier.events("hook"), ["down"]);
    // At 30 s, the ping at 0 s is within a 60 s interval, but it came before
    // the outage, so it does not end it.
    tokio::time::sleep(9 * SEC).await;
    h.store.edit(1, |m| m.interval = interval(60));
    engine.handle.monitor_changed(MonitorId(1));
    settle().await;
    assert_eq!(h.store.incidents()[0].resolved_at, None);
    assert_eq!(h.store.state(1).status, Status::Down);
    assert_eq!(h.notifier.events("hook"), ["down"]);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_ping_whose_recovery_write_failed_is_retried() {
    let h = Harness::new();
    // The retry comes after the ping's deadline.
    h.add(heartbeat_monitor(1, 20, Duration::ZERO, 2));
    h.link(1, 10, "webhook", "hook");
    h.store.with(|s| {
        let state = open_heartbeat_outage(s, ts(T0 - 120_000));
        s.states.insert(MonitorId(1), state);
        s.fail_resolve = 1;
    });
    let engine = h.start();
    settle().await;
    // The API stores the ping, then reports it; closing the incident fails.
    let ping = h.clock.now();
    h.store.with(|s| {
        s.monitors.get_mut(&MonitorId(1)).unwrap().last_ping_at = Some(ping);
    });
    engine.handle.heartbeat(MonitorId(1), ping);
    settle().await;
    assert_eq!(h.store.incidents()[0].resolved_at, None);
    assert!(h.notifier.events("hook").is_empty());
    // Retried without another ping, though the ping's deadline has passed
    // by then and counts as one miss.
    tokio::time::sleep(31 * SEC).await;
    assert_eq!(h.store.incidents()[0].resolved_at, Some(ping));
    assert_eq!(h.store.incidents().len(), 1);
    assert_eq!(h.store.state(1).status, Status::Up);
    assert_eq!(h.store.state(1).consecutive_failures, 1);
    assert_eq!(h.notifier.events("hook"), ["recovered"]);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_pause_whose_reload_failed_still_holds_back_a_waiting_check() {
    let mut h = Harness::new();
    h.config.max_concurrent_checks = 1;
    h.add(http_monitor(1, 120, 1));
    h.add(http_monitor(2, 20, 1));
    // Monitor 1 holds the only permit for 100 s of every 120.
    h.probe
        .delays
        .lock()
        .unwrap()
        .insert(MonitorId(1), 100 * SEC);
    h.probe.set(2, down());
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 120)).await;
    tokio::time::sleep(25 * SEC).await;
    let checks = h.probe.calls(2).len();
    let incidents = h.store.incidents().len();

    // Reading the pause fails once; the waiting check must not go ahead on
    // the old settings before the reload is retried.
    h.store.with(|s| s.fail_monitor = 1);
    h.store.edit(2, |m| m.paused = true);
    engine.handle.monitor_changed(MonitorId(2));
    tokio::time::sleep(200 * SEC).await;
    assert_eq!(h.store.state(2).status, Status::Paused);
    assert_eq!(h.probe.calls(2).len(), checks);
    assert_eq!(h.store.incidents().len(), incidents);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_pause_reaches_a_check_waiting_for_a_permit() {
    let mut h = Harness::new();
    h.config.max_concurrent_checks = 1;
    h.add(http_monitor(1, 120, 1));
    h.add(http_monitor(2, 20, 1));
    // Monitor 1 holds the only permit for 100 s of every 120.
    h.probe
        .delays
        .lock()
        .unwrap()
        .insert(MonitorId(1), 100 * SEC);
    h.probe.set(2, down());
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 120)).await;
    tokio::time::sleep(25 * SEC).await;
    // Monitor 2's slot has passed and it is waiting for the permit.
    let checks = h.probe.calls(2).len();
    let incidents = h.store.incidents().len();

    h.store.edit(2, |m| m.paused = true);
    engine.handle.monitor_changed(MonitorId(2));
    settle().await;
    assert_eq!(h.store.state(2).status, Status::Paused);
    tokio::time::sleep(200 * SEC).await;
    assert_eq!(h.probe.calls(2).len(), checks);
    assert_eq!(h.store.incidents().len(), incidents);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_channel_lookup_failure_is_retried() {
    let h = Harness::new();
    h.add(http_monitor(1, 60, 1));
    h.link(1, 10, "webhook", "hook");
    h.store.with(|s| s.fail_channels = 2);
    h.probe.set(1, down());
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 60)).await;
    assert!(h.notifier.sent("hook").is_empty());
    tokio::time::sleep(40 * SEC).await;
    assert_eq!(h.notifier.events("hook"), ["down"]);
    assert_eq!(engine.handle.stats().notification_failures, 0);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn recovered_never_overtakes_a_down_still_retrying() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    h.link(1, 10, "webhook", "limited");
    h.link(1, 20, "webhook", "fast");
    h.notifier.script(
        "limited",
        vec![
            Err(DeliveryError::RateLimited {
                retry_after: Some(60 * SEC),
            }),
            Ok(()),
        ],
    );
    h.probe.script(1, [down(), up()]);
    let engine = h.start();
    tokio::time::sleep(150 * SEC).await;

    let limited = h.notifier.sent("limited");
    let events: Vec<_> = limited.iter().map(|s| s.event).collect();
    assert_eq!(events, ["down", "down", "recovered"]);
    assert!(limited[2].at >= limited[1].at);
    // The other channel was not held up.
    let fast = h.notifier.sent("fast");
    assert_eq!(fast.len(), 2);
    assert_eq!(fast[1].at - fast[0].at, 20 * SEC);
    assert!(fast[1].at < limited[1].at);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn alerts_carry_the_dashboard_link() {
    let h = Harness::new();
    let alert = crate::alert::Alert {
        account: ACCOUNT,
        monitor: uptimefish_notify::MonitorDetails {
            id: MonitorId(4),
            name: "m".into(),
            target: "t".into(),
        },
        incident: None,
        kind: crate::alert::AlertKind::Down {
            cause: Failure::Timeout,
            started_at: ts(T0),
        },
        outbox: None,
    };
    let alerts = crate::alert::Alerts::new(
        h.store.clone(),
        h.notifier.clone(),
        h.clock.clone(),
        h.config.clone(),
        Arc::default(),
    );
    let event = alerts.event(&alert);
    assert_eq!(
        event.links.dashboard.unwrap().as_str(),
        "https://up.example.com/monitors/4"
    );
}

// ---------------------------------------------------------------------------
// Maintenance windows and subscriber notices

#[tokio::test(start_paused = true)]
async fn maintenance_suppresses_alerts_and_they_resume_after() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 2));
    h.link(1, 10, "webhook", "hook");
    h.subscriber(7, "sub@example.com", &[1]);
    h.probe.set(1, down());
    let end = ts(T0 + 200_000);
    h.window(1, ts(T0), end, &[1]);
    let engine = h.start();

    // Failing all through the window: stored as maintenance, nothing else.
    h.sleep_past(ts(end.as_unix_millis() - 1_000)).await;
    let during = h.store.with(|s| s.maintenance_results.len());
    assert!(during >= 9, "{during}");
    assert!(h.store.results(1).is_empty());
    assert!(h.store.incidents().is_empty());
    assert_eq!(h.store.state(1).consecutive_failures, 0);
    assert!(h.notifier.sent("hook").is_empty());
    assert!(
        h.notifier
            .emails()
            .iter()
            .all(|(_, subject)| subject.contains("Maintenance started")),
        "{:?}",
        h.notifier.emails()
    );

    // After it, the failures count again and alert as usual.
    tokio::time::sleep(60 * SEC).await;
    assert_eq!(h.store.with(|s| s.maintenance_results.len()), during);
    assert_eq!(h.store.incidents().len(), 1);
    assert_eq!(h.notifier.events("hook"), vec!["down"]);
    let downs: Vec<_> = h
        .notifier
        .emails()
        .into_iter()
        .filter(|(_, subject)| subject.contains("is down"))
        .collect();
    assert_eq!(
        downs,
        vec![(
            "sub@example.com".to_owned(),
            "[Acme] Service 1 is down".to_owned()
        )]
    );
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_recovery_during_maintenance_alerts_after_it() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    h.link(1, 10, "webhook", "hook");
    h.probe.set(1, down());
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 20)).await;
    settle().await;
    assert_eq!(h.notifier.events("hook"), vec!["down"]);

    // A window starts, and the monitor comes back during it.
    let start = h.clock.now();
    let end = start.saturating_add(120 * SEC);
    h.window(1, start, end, &[1]);
    engine.handle.maintenance_changed();
    settle().await;
    h.probe.set(1, up());
    h.sleep_past(ts(end.as_unix_millis() - 1_000)).await;
    assert_eq!(h.notifier.events("hook"), vec!["down"]);
    assert!(h.store.incidents()[0].is_open());
    assert_eq!(h.store.state(1).status, Status::Down);

    // The first check after it recovers the monitor.
    tokio::time::sleep(30 * SEC).await;
    assert_eq!(h.notifier.events("hook"), vec!["down", "recovered"]);
    assert!(!h.store.incidents()[0].is_open());
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn subscribers_get_down_and_recovery_emails_with_unsubscribe_links() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    h.add(http_monitor(2, 20, 1));
    h.subscriber(7, "a@example.com", &[1]);
    h.subscriber(8, "b@example.com", &[2]);
    h.probe.script(1, [down()]);
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 20).saturating_add(20 * SEC))
        .await;
    settle().await;

    assert_eq!(
        h.notifier.emails(),
        vec![
            (
                "a@example.com".to_owned(),
                "[Acme] Service 1 is down".to_owned()
            ),
            (
                "a@example.com".to_owned(),
                "[Acme] Service 1 has recovered".to_owned()
            ),
        ]
    );
    let logged: Vec<_> = h
        .store
        .deliveries()
        .into_iter()
        .filter(|(channel, ..)| *channel == 0)
        .collect();
    assert_eq!(
        logged,
        vec![
            (0, "subscriber_down".into(), true, None),
            (0, "subscriber_recovered".into(), true, None),
        ]
    );

    // The one-click link carries a token the shared secret verifies.
    assert!(
        h.notifier
            .email_accounts
            .lock()
            .unwrap()
            .iter()
            .all(|account| *account == ACCOUNT.get()),
        "each notice names its account"
    );
    let email = h.notifier.emails.lock().unwrap()[0].clone();
    let one_click = email.unsubscribe.expect("List-Unsubscribe");
    assert!(
        one_click
            .as_str()
            .starts_with("https://up.example.com/api/v1/public/subscriptions/unsubscribe/u.7.0."),
        "{one_click}"
    );
    assert!(
        email
            .text
            .contains("https://up.example.com/subscriptions/unsubscribe/u.7.0.")
    );
    let token = one_click.path_segments().unwrap().next_back().unwrap();
    let secret = h.store.with(|s| s.secret.clone()).unwrap();
    let parsed = uptimefish_notify::LinkToken::parse(token).unwrap();
    uptimefish_notify::LinkSigner::new(&secret)
        .verify(
            &parsed,
            uptimefish_notify::LinkPurpose::Unsubscribe,
            &[7; 16],
            ts(T0),
        )
        .unwrap();
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn subscriber_emails_count_toward_the_monthly_limit() {
    let mut h = Harness::new();
    h.config.limits = Arc::new(Limits {
        monthly_alert_emails: Some(1),
        max_agents: None,
        ..Limits::UNLIMITED
    });
    h.add(http_monitor(1, 20, 1));
    h.subscriber(7, "a@example.com", &[1]);
    h.probe.script(1, [down()]);
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 20).saturating_add(20 * SEC))
        .await;
    settle().await;
    assert_eq!(h.notifier.emails().len(), 1);
    assert_eq!(
        h.store.deliveries(),
        vec![
            (0, "subscriber_down".into(), true, None),
            (
                0,
                "subscriber_recovered".into(),
                false,
                Some("email_limit".into())
            ),
        ]
    );
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn no_subscriber_emails_without_smtp_settings() {
    let h = Harness::new();
    h.notifier
        .no_smtp
        .store(true, std::sync::atomic::Ordering::Relaxed);
    h.add(http_monitor(1, 20, 1));
    h.link(1, 10, "webhook", "hook");
    h.subscriber(7, "a@example.com", &[1]);
    h.probe.set(1, down());
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 20)).await;
    settle().await;
    assert_eq!(h.notifier.events("hook"), vec!["down"]);
    assert!(h.notifier.emails().is_empty());
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_started_window_emails_its_subscribers_once() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    h.add(http_monitor(2, 20, 1));
    h.subscriber(7, "a@example.com", &[1]);
    h.subscriber(8, "b@example.com", &[2]);
    let start = ts(T0 + 30_000);
    h.window(1, start, ts(T0 + 3_600_000), &[1]);
    let engine = h.start();

    // Not yet started at startup; the next reload sees it started.
    settle().await;
    assert!(h.notifier.emails().is_empty());
    tokio::time::sleep(h.config.maintenance_refresh + SEC).await;
    assert_eq!(
        h.notifier.emails(),
        vec![(
            "a@example.com".to_owned(),
            "[Acme] Maintenance started: window 1".to_owned()
        )]
    );
    // Later reloads and a change report send nothing more.
    engine.handle.maintenance_changed();
    tokio::time::sleep(3 * h.config.maintenance_refresh).await;
    assert_eq!(h.notifier.emails().len(), 1);
    assert_eq!(
        h.store.deliveries(),
        vec![(0, "maintenance_started".into(), true, None)]
    );
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_check_started_in_a_window_counts_in_it_after_it_ends() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    h.link(1, 10, "webhook", "hook");
    h.probe.set(1, down());
    h.probe
        .delays
        .lock()
        .unwrap()
        .insert(MonitorId(1), Duration::from_secs(30));
    let slot = h.first_slot(1, 20);
    let end = ts(slot.as_unix_millis() + 5_000);
    h.window(1, ts(T0), end, &[1]);
    let engine = h.start();

    // The check starts in the window; the window ends and is reloaded
    // away while it runs.
    h.sleep_past(ts(slot.as_unix_millis() + 10_000)).await;
    engine.handle.maintenance_changed();
    h.sleep_past(ts(slot.as_unix_millis() + 30_000)).await;
    settle().await;
    assert_eq!(h.store.with(|s| s.maintenance_results.len()), 1);
    assert!(h.store.results(1).is_empty());
    assert!(h.store.incidents().is_empty());
    assert!(h.notifier.sent("hook").is_empty());
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_window_shorter_than_the_refresh_is_announced() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    h.subscriber(7, "a@example.com", &[1]);
    let start = ts(T0 + 10_000);
    h.window(1, start, ts(T0 + 30_000), &[1]);
    assert!(h.config.maintenance_refresh > Duration::from_secs(30));
    let engine = h.start();

    h.sleep_past(ts(T0 + 11_000)).await;
    settle().await;
    assert_eq!(
        h.notifier.emails(),
        vec![(
            "a@example.com".to_owned(),
            "[Acme] Maintenance started: window 1".to_owned()
        )]
    );
    tokio::time::sleep(2 * h.config.maintenance_refresh).await;
    assert_eq!(h.notifier.emails().len(), 1);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_window_wholly_in_downtime_is_not_announced() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    h.subscriber(7, "a@example.com", &[1]);
    // Over a minute before the engine starts.
    h.window(1, ts(T0 - 300_000), ts(T0 - 60_000), &[1]);
    let engine = h.start();
    tokio::time::sleep(2 * h.config.maintenance_refresh).await;
    assert!(h.notifier.emails().is_empty(), "{:?}", h.notifier.emails());
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_window_over_before_it_was_seen_is_not_announced() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    h.subscriber(7, "a@example.com", &[1]);
    h.window(1, ts(T0 + 10_000), ts(T0 + 10_001), &[1]);
    let engine = h.start();
    tokio::time::sleep(2 * h.config.maintenance_refresh).await;
    assert!(h.notifier.emails().is_empty(), "{:?}", h.notifier.emails());
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_running_window_is_announced_once_across_restarts() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    h.subscriber(7, "a@example.com", &[1]);
    h.window(1, ts(T0 - 60_000), ts(T0 + 3_600_000), &[1]);
    let engine = h.start();
    settle().await;
    assert_eq!(h.notifier.emails().len(), 1);
    tokio::time::sleep(2 * h.config.maintenance_refresh).await;
    engine.stop().await;
    let engine = h.start();
    tokio::time::sleep(2 * h.config.maintenance_refresh).await;
    assert_eq!(h.notifier.emails().len(), 1);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_window_ended_before_its_start_was_seen_is_not_announced() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    h.subscriber(7, "a@example.com", &[1]);
    h.window(1, ts(T0 + 10_000), ts(T0 + 60_000), &[1]);
    let engine = h.start();

    // Ended early through the API at its first millisecond, before the
    // reload at its start.
    h.sleep_past(ts(T0 + 9_000)).await;
    h.store.with(|s| {
        let window = s.windows.last_mut().unwrap();
        window.ends_at = ts(T0 + 10_001);
        window.updated_at = ts(T0 + 10_001);
    });
    tokio::time::sleep(2 * h.config.maintenance_refresh).await;
    assert!(h.notifier.emails().is_empty(), "{:?}", h.notifier.emails());
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_start_during_a_slow_reload_is_still_announced() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    h.subscriber(7, "a@example.com", &[1]);
    let engine = h.start();
    settle().await;

    // A new window starts while the reload its creation causes is reading.
    h.sleep_past(ts(T0 + 5_000)).await;
    h.store.with(|s| s.maintenance_delay = SEC);
    h.window(1, ts(T0 + 5_500), ts(T0 + 20_000), &[1]);
    engine.handle.maintenance_changed();
    h.sleep_past(ts(T0 + 10_000)).await;
    assert_eq!(
        h.notifier.emails(),
        vec![(
            "a@example.com".to_owned(),
            "[Acme] Maintenance started: window 1".to_owned()
        )]
    );
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_window_starting_and_ending_during_a_slow_reload_is_announced() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    h.subscriber(7, "a@example.com", &[1]);
    let engine = h.start();
    settle().await;

    // The read takes from 5 s to 6 s; the window starts at 5.5 s and has
    // half a second left when the read returns, under the first retry.
    h.sleep_past(ts(T0 + 5_000)).await;
    h.store.with(|s| s.maintenance_delay = SEC);
    h.window(1, ts(T0 + 5_500), ts(T0 + 6_500), &[1]);
    engine.handle.maintenance_changed();
    h.sleep_past(ts(T0 + 10_000)).await;
    assert_eq!(
        h.notifier.emails(),
        vec![(
            "a@example.com".to_owned(),
            "[Acme] Maintenance started: window 1".to_owned()
        )]
    );
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_window_starting_during_another_windows_claim_is_announced() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    h.add(http_monitor(2, 20, 1));
    h.subscriber(7, "a@example.com", &[1]);
    h.subscriber(8, "b@example.com", &[2]);
    h.window(1, ts(T0 + 10_000), ts(T0 + 60_000), &[1]);
    // Reads take a second: the first window's start is read at 11 s and
    // its claim waits until 13 s. The second starts meanwhile and has half
    // a second left, under the first retry and under another read.
    h.window(2, ts(T0 + 12_000), ts(T0 + 13_500), &[2]);
    h.store.with(|s| {
        s.maintenance_delay = SEC;
        s.slow_claim = 2 * SEC;
    });
    let engine = h.start();

    h.sleep_past(ts(T0 + 16_000)).await;
    let mut emails = h.notifier.emails();
    emails.sort();
    assert_eq!(
        emails,
        vec![
            (
                "a@example.com".to_owned(),
                "[Acme] Maintenance started: window 1".to_owned()
            ),
            (
                "b@example.com".to_owned(),
                "[Acme] Maintenance started: window 2".to_owned()
            ),
        ]
    );
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_start_during_a_refused_claim_does_not_delay_its_retry() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    h.add(http_monitor(2, 20, 1));
    h.subscriber(7, "a@example.com", &[1]);
    h.subscriber(8, "b@example.com", &[2]);
    // The first window's claim waits from 10 s to 12 s, and the second
    // starts meanwhile. The database's clock lags, refusing the first two
    // claims. The first window's retry is due a second after its claim, at
    // 13 s, before it ends at 13.5 s; another try in between must not
    // push it later.
    h.window(1, ts(T0 + 10_000), ts(T0 + 13_500), &[1]);
    h.window(2, ts(T0 + 11_000), ts(T0 + 60_000), &[2]);
    h.store.with(|s| {
        s.slow_claim = 2 * SEC;
        s.refuse_claims = 2;
    });
    let engine = h.start();

    h.sleep_past(ts(T0 + 16_000)).await;
    let mut emails = h.notifier.emails();
    emails.sort();
    assert_eq!(
        emails,
        vec![
            (
                "a@example.com".to_owned(),
                "[Acme] Maintenance started: window 1".to_owned()
            ),
            (
                "b@example.com".to_owned(),
                "[Acme] Maintenance started: window 2".to_owned()
            ),
        ]
    );
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_window_moved_after_it_was_read_is_announced_when_it_runs() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    h.subscriber(7, "a@example.com", &[1]);
    h.window(1, ts(T0 - 60_000), ts(T0 + 3_600_000), &[1]);
    // Moved to tomorrow between the engine's read and its claim.
    let tomorrow = T0 + 86_400_000;
    h.store.with(|s| {
        s.move_after_read = Some((MaintenanceId(1), ts(tomorrow), ts(tomorrow + 3_600_000)));
    });
    let engine = h.start();
    settle().await;
    assert!(h.notifier.emails().is_empty(), "{:?}", h.notifier.emails());
    assert!(!h.store.with(|s| s.windows[0].start_notified));

    // The change reaches the engine, and the window runs tomorrow.
    engine.handle.maintenance_changed();
    h.sleep_past(ts(tomorrow + 1_000)).await;
    assert_eq!(
        h.notifier.emails(),
        vec![(
            "a@example.com".to_owned(),
            "[Acme] Maintenance started: window 1".to_owned()
        )]
    );
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_failing_reload_backs_off() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    h.window(1, ts(T0 + 5_000), ts(T0 + 3_600_000), &[1]);
    let engine = h.start();
    settle().await;
    let reads = || h.store.with(|s| s.maintenance_reads);
    let before = reads();
    h.store.with(|s| s.fail_maintenance = u32::MAX);

    // The window's start wakes a reload, which fails.
    h.sleep_past(ts(T0 + 5_000)).await;
    for _ in 0..1_000 {
        if reads() > before {
            break;
        }
        tokio::task::yield_now().await;
    }
    let failed = reads();
    assert_eq!(failed, before + 1);
    // Not retried at once, though the start it was woken for has passed.
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    assert_eq!(reads(), failed, "retried without waiting");

    // Then after 1, 2 and 4 seconds.
    h.sleep_past(ts(T0 + 12_500)).await;
    assert_eq!(reads(), failed + 3);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_refused_start_claim_is_retried_while_the_window_runs() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    h.subscriber(7, "a@example.com", &[1]);
    // Shorter than the refresh.
    h.window(1, ts(T0 + 5_000), ts(T0 + 35_000), &[1]);
    let engine = h.start();
    settle().await;
    // The database's clock lags: the first claim, just after the start,
    // does not see the window running yet.
    h.store.with(|s| s.refuse_claims = 1);
    h.sleep_past(ts(T0 + 5_000)).await;
    settle().await;
    assert!(h.notifier.emails().is_empty());

    // Retried a second later, well before the window ends.
    h.sleep_past(ts(T0 + 7_000)).await;
    let sent = vec![(
        "a@example.com".to_owned(),
        "[Acme] Maintenance started: window 1".to_owned(),
    )];
    assert_eq!(h.notifier.emails(), sent);
    // And sent once.
    h.sleep_past(ts(T0 + 100_000)).await;
    assert_eq!(h.notifier.emails(), sent);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_start_during_reload_back_off_is_still_announced() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    h.subscriber(7, "a@example.com", &[1]);
    // Known before storage fails, and over before the refresh.
    h.window(1, ts(T0 + 40_000), ts(T0 + 55_000), &[1]);
    let engine = h.start();
    settle().await;

    // Reloads fail at 1, 2, 4, 8, 16 and 32 seconds; the next retry would
    // be at 64, after the window.
    h.store.with(|s| s.fail_maintenance = 6);
    h.sleep_past(ts(T0 + 1_000)).await;
    engine.handle.maintenance_changed();
    h.sleep_past(ts(T0 + 33_000)).await;
    assert_eq!(h.store.with(|s| s.fail_maintenance), 0);
    assert!(h.notifier.emails().is_empty());

    h.sleep_past(ts(T0 + 41_000)).await;
    assert_eq!(
        h.notifier.emails(),
        vec![(
            "a@example.com".to_owned(),
            "[Acme] Maintenance started: window 1".to_owned()
        )]
    );
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_start_passed_during_a_failing_reload_is_still_announced() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    h.subscriber(7, "a@example.com", &[1]);
    h.window(1, ts(T0 + 40_000), ts(T0 + 55_000), &[1]);
    let engine = h.start();
    settle().await;

    // Reloads fail at 1, 2, 4, 8 and 16 seconds; the one at 32 takes nine
    // seconds and fails at 41, after the cached window started at 40.
    h.store.with(|s| s.fail_maintenance = 6);
    h.sleep_past(ts(T0 + 1_000)).await;
    engine.handle.maintenance_changed();
    h.sleep_past(ts(T0 + 31_000)).await;
    h.store.with(|s| s.maintenance_delay = 9 * SEC);
    h.sleep_past(ts(T0 + 33_000)).await;
    h.store.with(|s| s.maintenance_delay = Duration::ZERO);
    h.sleep_past(ts(T0 + 41_100)).await;
    assert_eq!(h.store.with(|s| s.fail_maintenance), 0);
    assert!(h.notifier.emails().is_empty());

    // Storage is back; the pending claim is retried a second later.
    h.sleep_past(ts(T0 + 43_000)).await;
    assert_eq!(
        h.notifier.emails(),
        vec![(
            "a@example.com".to_owned(),
            "[Acme] Maintenance started: window 1".to_owned()
        )]
    );
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn read_failures_do_not_stretch_a_refused_claims_retries() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    h.subscriber(7, "a@example.com", &[1]);
    h.window(1, ts(T0 + 5_000), ts(T0 + 30_000), &[1]);
    let engine = h.start();
    settle().await;

    // The claim just after the start is refused, then five reloads fail
    // (6, 7, 9, 13 and 21 s). Read failures alone would retry next at 37,
    // after the window; a pending claim retries within 8 s.
    h.store.with(|s| {
        s.refuse_claims = 1;
        s.fail_maintenance = 0;
    });
    h.sleep_past(ts(T0 + 5_000)).await;
    settle().await;
    h.store.with(|s| s.fail_maintenance = 5);
    h.sleep_past(ts(T0 + 21_500)).await;
    assert_eq!(h.store.with(|s| s.fail_maintenance), 0);
    assert!(h.notifier.emails().is_empty());

    h.sleep_past(ts(T0 + 29_500)).await;
    assert_eq!(
        h.notifier.emails(),
        vec![(
            "a@example.com".to_owned(),
            "[Acme] Maintenance started: window 1".to_owned()
        )]
    );
    engine.stop().await;
}

// ---------------------------------------------------------------------------
// Throughput figures

const WINDOW: Duration = Duration::from_secs(300);

fn figures(engine: &Running) -> crate::Throughput {
    engine.handle.throughput(WINDOW)
}

fn rate(engine: &Running) -> f64 {
    figures(engine).booked_per_minute
}

fn assert_near(actual: f64, expected: f64, within: f64) {
    assert!(
        (actual - expected).abs() <= within,
        "{actual} != {expected}"
    );
}

/// Samples the figures every 21 s, as the witness client does, for
/// `samples` times, once the window is full, and checks each.
async fn sample_figures(
    engine: &Running,
    samples: usize,
    mut check: impl FnMut(crate::Throughput),
) -> Vec<crate::Throughput> {
    let mut seen = Vec::new();
    while seen.len() < samples {
        tokio::time::sleep(21 * SEC).await;
        let now = figures(engine);
        assert!(now.started);
        if now.span == WINDOW {
            check(now);
            seen.push(now);
        }
    }
    seen
}

/// Waits until the figures cover a full window of slots after now.
async fn wait_out_the_window() {
    tokio::time::sleep(crate::SETTLE + WINDOW + SEC).await;
}

#[tokio::test(start_paused = true)]
async fn the_expected_rate_counts_the_active_checks_booked() {
    let h = Harness::new();
    h.probe
        .no_dns
        .store(true, std::sync::atomic::Ordering::Relaxed);
    h.add(http_monitor(1, 20, 1)); // 3 a minute
    h.add(http_monitor(2, 300, 1)); // 0.2 a minute
    // None of these store results on a schedule.
    h.add(heartbeat_monitor(3, 60, 5 * SEC, 1));
    h.add(Monitor {
        paused: true,
        ..http_monitor(4, 20, 1)
    });
    h.add(Monitor {
        check: Check::Dns(uptimefish_core::DnsCheck {
            name: "example.com".into(),
            record_type: uptimefish_core::DnsRecordType::A,
            expected_values: vec![],
        }),
        ..http_monitor(5, 20, 1)
    });
    // In maintenance, checks still run and are stored, so it counts.
    h.add(http_monitor(6, 60, 1)); // 1 a minute
    h.window(1, ts(T0), ts(T0 + 3_600_000), &[6]);
    let engine = h.start();
    settle().await;
    assert_eq!(engine.handle.stats().monitors_scheduled, 4);
    assert_near(rate(&engine), 4.2, 1e-6);

    // A new interval replaces the old rate.
    h.store.edit(1, |m| m.interval = interval(60));
    engine.handle.monitor_changed(MonitorId(1));
    settle().await;
    assert_near(rate(&engine), 2.2, 1e-6);

    // Pausing, resuming and removing move it in step.
    h.store.edit(2, |m| m.paused = true);
    engine.handle.monitor_changed(MonitorId(2));
    settle().await;
    assert_near(rate(&engine), 2.0, 1e-6);
    h.store.edit(4, |m| m.paused = false);
    engine.handle.monitor_changed(MonitorId(4));
    settle().await;
    assert_near(rate(&engine), 5.0, 1e-6);
    h.store.with(|s| s.monitors.remove(&MonitorId(1)));
    engine.handle.monitor_removed(MonitorId(1));
    settle().await;
    assert_near(rate(&engine), 4.0, 1e-6);

    // Over a window, a healthy node stores what it expects: 4 a minute
    // for 5 minutes. Monitor 3's overdue heartbeats, stored once a minute,
    // count in neither.
    wait_out_the_window().await;
    let now = figures(&engine);
    assert_eq!((now.expected, now.stored), (20, 20));
    assert!(!h.store.results(3).is_empty());

    let handle = engine.handle.clone();
    engine.stop().await;
    // Stopped tasks give back what they booked.
    let stopped = handle.throughput(WINDOW);
    assert_near(stopped.booked_per_minute, 0.0, 1e-9);
    assert!(!stopped.started);
}

/// Regression: an instantaneous expected rate against a 5-minute average
/// of results paged on every batch resume. Both now cover the same slots.
#[tokio::test(start_paused = true)]
async fn after_a_batch_resume_stored_keeps_pace_with_expected() {
    let h = Harness::new();
    for id in 1..=30 {
        h.add(Monitor {
            paused: true,
            ..http_monitor(id, 20, 1)
        });
    }
    let engine = h.start();
    tokio::time::sleep(840 * SEC).await;
    assert_eq!(figures(&engine).expected, 0);

    for id in 1..=30 {
        h.store.edit(id, |m| m.paused = false);
        engine.handle.monitor_changed(MonitorId(id));
    }
    let seen = sample_figures(&engine, 30, |now| {
        assert_eq!(now.stored, now.expected, "{now:?}");
    })
    .await;
    assert_eq!(seen.last().unwrap().expected, 450);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn the_engine_reports_started_only_once_it_schedules() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    h.store.with(|s| s.startup_delay = 600 * SEC);
    let engine = h.start();
    // Stuck loading the monitors: not started, nothing expected.
    tokio::time::sleep(300 * SEC).await;
    let throughput = figures(&engine);
    assert!(!throughput.started);
    assert_eq!(throughput.expected, 0);
    assert!(!engine.handle.scheduling());

    tokio::time::sleep(301 * SEC).await;
    let throughput = figures(&engine);
    assert!(throughput.started);
    assert!(engine.handle.scheduling());
    // Started, but no slot has settled yet.
    assert_eq!(throughput.span, Duration::ZERO);
    assert_near(rate(&engine), 3.0, 1e-6);
    let handle = engine.handle.clone();
    engine.stop().await;
    assert!(!handle.throughput(WINDOW).started);
    assert!(!handle.scheduling());
}

#[tokio::test(start_paused = true)]
async fn check_results_stored_counts_only_stored_active_checks() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 2));
    h.add(http_monitor(2, 20, 1));
    h.add(heartbeat_monitor(3, 30, 5 * SEC, 1));
    h.window(1, ts(T0), ts(T0 + 3_600_000), &[2]);
    h.probe.set(1, down());
    let engine = h.start();
    tokio::time::sleep(100 * SEC).await;

    // Monitor 1 went down (a transition, appended after the incident) and
    // monitor 2's results were stored as maintenance. Monitor 3's overdue
    // pings were stored too, but are not counted.
    let counted = |h: &Harness| {
        (h.store.results(1).len() + h.store.with(|s| s.maintenance_results.len())) as u64
    };
    assert!(!h.store.results(1).is_empty());
    assert!(!h.store.results(3).is_empty());
    assert!(h.store.with(|s| !s.maintenance_results.is_empty()));
    assert!(
        h.store
            .incidents()
            .iter()
            .any(|i| i.monitor == MonitorId(1))
    );
    assert_eq!(engine.handle.stats().check_results_stored, counted(&h));

    // Failed writes store nothing and count nothing.
    h.store.with(|s| {
        s.fail_record = 100;
        s.fail_append = 100;
    });
    let results = h.store.results(1).len();
    let checks = h.probe.calls(1).len();
    tokio::time::sleep(60 * SEC).await;
    assert!(h.probe.calls(1).len() > checks);
    assert_eq!(h.store.results(1).len(), results);
    // Only monitor 2's maintenance results still go through.
    assert_eq!(engine.handle.stats().check_results_stored, counted(&h));
    engine.stop().await;
}

/// Regression: expected results accrued from when a check was booked, and
/// then counted slots against results by when each was stored, so
/// monitors with long intervals, resumed with their first slots minutes
/// away, looked like a node storing nothing.
#[tokio::test(start_paused = true)]
async fn a_slow_resume_expects_nothing_before_its_first_slot() {
    let h = Harness::new();
    // Ten 10-minute monitors whose first slot after the resume is at least
    // 8 minutes away.
    let resume_at = ts(T0 + 60_000);
    let ids: Vec<u64> = (1..)
        .filter(|&id| {
            let due = first_due(MonitorId(id), interval(600), resume_at);
            due.duration_since(resume_at).unwrap() >= 481 * SEC
        })
        .take(10)
        .collect();
    for &id in &ids {
        h.add(Monitor {
            paused: true,
            ..http_monitor(id, 600, 1)
        });
    }
    let engine = h.start();
    h.sleep_past(resume_at).await;
    for &id in &ids {
        h.store.edit(id, |m| m.paused = false);
        engine.handle.monitor_changed(MonitorId(id));
    }
    settle().await;
    assert_near(rate(&engine), 1.0, 1e-6);
    // Every check runs on schedule, so every window has every result.
    let seen = sample_figures(&engine, 120, |now| {
        assert_eq!(now.stored, now.expected, "{now:?}");
    })
    .await;
    assert!(seen.iter().any(|now| now.expected >= 1));
    engine.stop().await;
}

/// Regression: a slot counted only while its task was alive, so a monitor
/// whose check panicked every time, and whose task restarted every time,
/// expected next to nothing and its total loss went unseen.
#[tokio::test(start_paused = true)]
async fn a_check_that_always_panics_still_counts_as_expected() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    h.probe.panics.lock().unwrap().push(MonitorId(1));
    // A real check takes a while before it fails, so the restarted task
    // books the next slot rather than the one that just panicked.
    h.probe.delays.lock().unwrap().insert(MonitorId(1), SEC);
    let engine = h.start();
    wait_out_the_window().await;
    assert!(h.probe.calls(1).len() >= 15, "{}", h.probe.calls(1).len());
    // A slot every 20 s for 5 minutes, and nothing stored.
    let now = figures(&engine);
    assert_eq!((now.expected, now.stored), (15, 0));
    assert_near(rate(&engine), 3.0, 1e-6);
    engine.stop().await;
}

/// Regression: a task booked its check only after saving its resumed
/// state, so a write that hung left it out of the expectation, and the
/// node reported a healthy 0 / 0.
#[tokio::test(start_paused = true)]
async fn a_task_stuck_on_its_first_write_still_counts_as_expected() {
    let h = Harness::new();
    // Resumed while the engine was down: active, but saved as paused.
    h.add(http_monitor(1, 20, 1));
    h.store.with(|s| {
        let mut state = MonitorState::new();
        state.pause(ts(T0 - 60_000));
        s.states.insert(MonitorId(1), state);
        s.save_delay = 3600 * SEC;
    });
    let engine = h.start();
    wait_out_the_window().await;
    let now = figures(&engine);
    assert_eq!((now.expected, now.stored), (15, 0));
    assert!(h.probe.calls(1).is_empty());
    engine.stop().await;
}

/// Regression: one 60 s monitor read 0.95 expected a minute over the
/// client's 315 s window, below the watchdog's floor of 1, so a node whose
/// every write failed never paged.
#[tokio::test(start_paused = true)]
async fn a_minutely_monitor_whose_writes_fail_reads_none_of_one_a_minute() {
    let h = Harness::new();
    h.add(http_monitor(1, 60, 1));
    h.store.with(|s| {
        s.fail_record = u32::MAX;
        s.fail_append = u32::MAX;
    });
    let engine = h.start();
    sample_figures(&engine, 60, |now| {
        let minutes = now.span.as_secs_f64() / 60.0;
        assert_near(now.expected as f64 / minutes, 1.0, 1e-9);
        assert_eq!(now.stored, 0);
    })
    .await;
    assert!(h.probe.calls(1).len() >= 20);
    engine.stop().await;
}

/// Regression: results counted when stored and slots when due, so slow
/// checks on long intervals put a slot in one window and its result in
/// the next, and a healthy node read 2 of 5 and paged.
#[tokio::test(start_paused = true)]
async fn slow_checks_on_long_intervals_read_all_their_results() {
    let h = Harness::new();
    // Seventeen 16-minute monitors, with phases that read 1 in 3 before.
    for id in 1301..=1317 {
        h.add(http_monitor(id, 960, 1));
        h.probe
            .delays
            .lock()
            .unwrap()
            .insert(MonitorId(id), 59 * SEC);
    }
    let engine = h.start();
    let seen = sample_figures(&engine, 200, |now| {
        assert_eq!(now.stored, now.expected, "{now:?}");
    })
    .await;
    assert!(seen.iter().filter(|now| now.expected >= 1).count() > 100);
    engine.stop().await;
}

/// Random intervals, phases and check durations, all succeeding: every
/// window reads every result.
#[tokio::test(start_paused = true)]
async fn any_healthy_schedule_reads_every_result() {
    let h = Harness::new();
    let mut seed = 0x5eed_u64;
    let mut random = move |below: u64| {
        // SplitMix64, as for the phases.
        seed = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = seed;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (z ^ (z >> 31)) % below
    };
    for _ in 0..60 {
        let id = 1 + random(1_000_000);
        let secs = 20 + random(1_200) as u32;
        // Up to the longest timeout, and below the interval, as validation
        // requires.
        let longest = u64::from(secs.min(61) - 1) * 1000;
        let delay = Duration::from_millis(random(longest));
        h.add(http_monitor(id, secs, 1));
        h.probe.delays.lock().unwrap().insert(MonitorId(id), delay);
    }
    let engine = h.start();
    let seen = sample_figures(&engine, 300, |now| {
        assert_eq!(now.stored, now.expected, "{now:?}");
    })
    .await;
    assert!(seen.iter().all(|now| now.expected >= 1));
    engine.stop().await;
}

/// Regression (item C): a pause committed while a resume's write was held
/// up retired the slots that came due meanwhile, never run, into the
/// expected results, and a node with no other monitors read 0 against
/// more than 1 a minute.
#[tokio::test(start_paused = true)]
async fn a_pause_during_a_stalled_resume_owes_nothing() {
    let h = Harness::new();
    // Six 20 s monitors whose first slot after the resume comes during
    // the stalled write.
    let resume_at = ts(T0 + 60_000);
    let ids: Vec<u64> = (1..)
        .filter(|&id| {
            let due = first_due(MonitorId(id), interval(20), resume_at);
            due.duration_since(resume_at).unwrap() < 4 * SEC
        })
        .take(6)
        .collect();
    for &id in &ids {
        h.add(Monitor {
            paused: true,
            ..http_monitor(id, 20, 1)
        });
        h.store.with(|s| {
            let mut state = MonitorState::new();
            state.pause(ts(T0 - 60_000));
            s.states.insert(MonitorId(id), state);
        });
    }
    let engine = h.start();
    h.sleep_past(resume_at).await;
    // A row lock holds the resume writes for 5 s, and meanwhile a bulk
    // pause commits.
    h.store.with(|s| s.save_delay = 5 * SEC);
    for &id in &ids {
        h.store.edit(id, |m| m.paused = false);
        engine.handle.monitor_changed(MonitorId(id));
    }
    tokio::time::sleep(2 * SEC).await;
    for &id in &ids {
        h.store.edit(id, |m| m.paused = true);
        engine.handle.monitor_changed(MonitorId(id));
    }
    tokio::time::sleep(10 * SEC).await;
    h.store.with(|s| s.save_delay = Duration::ZERO);
    assert!(ids.iter().all(|&id| h.probe.calls(id).is_empty()));
    assert_near(rate(&engine), 0.0, 1e-9);
    sample_figures(&engine, 30, |now| {
        assert_eq!((now.expected, now.stored), (0, 0), "{now:?}");
    })
    .await;
    engine.stop().await;
}

/// Regression (item D): an interval change from 40 s to 20 s, read at a
/// slot both grids share before that slot's check started, counted the
/// slot in the old booking and again in the new one.
#[tokio::test(start_paused = true)]
async fn an_interval_change_at_a_shared_slot_counts_it_once() {
    let mut h = Harness::new();
    // One check at a time, and a slow neighbour holding it, so the slot's
    // check waits and the change is read first.
    h.config.max_concurrent_checks = 1;
    h.add(http_monitor(1, 40, 1));
    // The change lands on the third slot, which every 20 s grid of this
    // monitor shares with its 40 s one.
    let shared = first_due(MonitorId(1), interval(40), ts(T0 + 100_000));
    assert_eq!(first_due(MonitorId(1), interval(20), shared), shared);
    let hog = (2..)
        .find(|&id| {
            let slot = first_due(
                MonitorId(id),
                interval(20),
                ts(shared.as_unix_millis() - 20_000),
            );
            let start = shared.duration_since(slot).unwrap_or_default();
            slot < shared && start >= SEC && start <= 14 * SEC
        })
        .unwrap();
    h.add(http_monitor(hog, 20, 1));
    h.probe
        .delays
        .lock()
        .unwrap()
        .insert(MonitorId(hog), 15 * SEC);
    let engine = h.start();
    // Exactly at the shared slot, while its check waits for the permit.
    let wait = shared.duration_since(h.clock.now()).unwrap();
    tokio::time::sleep(wait).await;
    h.store.edit(1, |m| m.interval = interval(20));
    engine.handle.monitor_changed(MonitorId(1));
    settle().await;
    assert_near(rate(&engine), 6.0, 1e-6);
    let seen = sample_figures(&engine, 30, |now| {
        assert_eq!(now.stored, now.expected, "{now:?}");
    })
    .await;
    assert!(seen.iter().any(|now| now.expected >= 30));
    // The shared slot's check waited for the permit, and ran once.
    let late = |at: &Timestamp| *at > shared && *at <= ts(shared.as_unix_millis() + 15_000);
    assert_eq!(h.probe.calls(1).iter().filter(|at| late(at)).count(), 1);
    engine.stop().await;
}

// ---------------------------------------------------------------------------
// Agents

const AGENT: LocationId = LocationId(uptimefish_core::AGENT_LOCATION_MIN);

fn pushed(id: u64, at: Timestamp, outcome: Outcome) -> CheckResult {
    CheckResult {
        monitor: MonitorId(id),
        location: AGENT,
        started_at: at,
        elapsed: Duration::from_millis(40),
        outcome,
        tls_days_remaining: None,
    }
}

#[tokio::test(start_paused = true)]
async fn monitors_on_an_agent_are_never_checked_here_and_move_only_with_its_results() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    h.add_on_agent(http_monitor(2, 20, 2), AGENT);
    h.link(2, 10, "webhook", "hook");
    let engine = h.start();
    tokio::time::sleep(300 * SEC).await;
    assert!(!h.probe.calls(1).is_empty());
    assert!(h.probe.calls(2).is_empty(), "never checked locally");
    assert_eq!(engine.handle.stats().monitors_scheduled, 1);
    assert_eq!(h.store.state(2), MonitorState::new(), "nothing moved it");
    assert!(h.store.incidents().is_empty());

    // Its agent's results go through the pipeline: two failures take it down.
    let now = h.clock.now();
    assert!(
        engine
            .handle
            .agent_results([
                pushed(2, ts(now.as_unix_millis() - 40_000), up()),
                pushed(2, ts(now.as_unix_millis() - 20_000), down()),
                pushed(2, now, down()),
            ])
            .await
    );
    settle().await;
    assert_eq!(h.store.state(2).status, Status::Down);
    let incidents = h.store.incidents();
    assert_eq!(incidents.len(), 1);
    assert_eq!(incidents[0].started_at, now);
    assert_eq!(h.notifier.events("hook"), ["down"]);
    let stored = h.store.results(2);
    assert_eq!(stored.len(), 3);
    assert!(stored.iter().all(|r| r.location == AGENT));
    // Pushed results are not this node's checks.
    let local = h.store.results(1).len() as u64;
    assert_eq!(engine.handle.stats().check_results_stored, local);

    // The next slot's result recovers it.
    assert!(
        engine
            .handle
            .agent_results([pushed(2, ts(now.as_unix_millis() + 20_000), up())])
            .await
    );
    settle().await;
    assert_eq!(h.store.state(2).status, Status::Up);
    assert!(h.store.incidents()[0].resolved_at.is_some());
    assert_eq!(h.notifier.events("hook"), ["down", "recovered"]);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn an_agent_result_older_than_one_applied_is_kept_but_not_applied() {
    let h = Harness::new();
    h.add_on_agent(http_monitor(1, 20, 1), AGENT);
    let engine = h.start();
    settle().await;
    let t = h.clock.now().as_unix_millis();
    assert!(engine.handle.agent_results([pushed(1, ts(t), up())]).await);
    // Sent again out of order: an older failure.
    assert!(
        engine
            .handle
            .agent_results([pushed(1, ts(t - 20_000), down())])
            .await
    );
    settle().await;
    assert_eq!(h.store.state(1).status, Status::Up);
    assert_eq!(h.store.state(1).consecutive_failures, 0);
    assert!(h.store.incidents().is_empty());
    assert_eq!(h.store.results(1).len(), 2, "both are in the history");

    // A newer one still applies.
    assert!(
        engine
            .handle
            .agent_results([pushed(1, ts(t + 20_000), down())])
            .await
    );
    settle().await;
    assert_eq!(h.store.state(1).status, Status::Down);
    engine.stop().await;

    // After a restart, the saved state still orders them.
    let engine = h.start();
    settle().await;
    assert!(
        engine
            .handle
            .agent_results([pushed(1, ts(t - 40_000), up())])
            .await
    );
    settle().await;
    assert_eq!(h.store.state(1).status, Status::Down);
    assert_eq!(h.store.results(1).len(), 4);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn an_agent_flooding_one_slot_moves_the_state_and_history_once() {
    // A leaked agent token sends many results for one slot, alternating
    // outcomes a millisecond apart. One check ran in that slot, so one
    // result is stored and applied, and one alert goes out.
    let h = Harness::new();
    h.add_on_agent(http_monitor(1, 20, 1), AGENT);
    h.link(1, 10, "webhook", "hook");
    let engine = h.start();
    settle().await;
    let slot = first_due(MonitorId(1), interval(20), h.clock.now());
    let flood = (0..500).map(|i| {
        let outcome = if i % 2 == 0 { down() } else { up() };
        pushed(1, ts(slot.as_unix_millis() + i), outcome)
    });
    assert!(engine.handle.agent_results(flood).await);
    settle().await;
    assert_eq!(h.store.state(1).status, Status::Down);
    assert_eq!(h.store.incidents().len(), 1);
    assert_eq!(h.notifier.events("hook"), ["down"]);
    assert_eq!(h.store.results(1).len(), 1);

    // The same for earlier slots, which are stored but not applied: one
    // result each, however many are sent.
    let earlier = (1..=3).flat_map(|k| {
        let start = slot.as_unix_millis() - k * 20_000;
        (0..100).map(move |i| pushed(1, ts(start + i), up()))
    });
    assert!(engine.handle.agent_results(earlier).await);
    settle().await;
    assert_eq!(h.store.state(1).status, Status::Down);
    assert_eq!(h.store.results(1).len(), 4);

    // The next slot applies as usual.
    let next = ts(slot.as_unix_millis() + 20_000 + 5);
    assert!(engine.handle.agent_results([pushed(1, next, up())]).await);
    settle().await;
    assert_eq!(h.store.state(1).status, Status::Up);
    assert_eq!(h.notifier.events("hook"), ["down", "recovered"]);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn agent_results_for_other_locations_or_paused_monitors_are_dropped() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    h.add_on_agent(http_monitor(2, 20, 1), AGENT);
    h.add_on_agent(http_monitor(3, 20, 1), AGENT);
    h.store.edit(3, |m| m.paused = true);
    let engine = h.start();
    settle().await;
    let now = h.clock.now();
    let other = LocationId(AGENT.get() + 1);
    assert!(
        engine
            .handle
            .agent_results([
                // A server-run monitor takes no agent's results.
                pushed(1, now, down()),
                // Another agent's result for this monitor.
                CheckResult {
                    location: other,
                    ..pushed(2, now, down())
                },
                pushed(3, now, down()),
            ])
            .await
    );
    settle().await;
    let pushed_down = |id| {
        h.store
            .results(id)
            .iter()
            .any(|r| r.location.is_agent() && !r.outcome.is_up())
    };
    assert!(!pushed_down(1));
    assert!(!pushed_down(2));
    assert!(!pushed_down(3));
    assert!(h.store.incidents().is_empty());
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn moving_a_monitor_to_an_agent_stops_its_local_checks() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    let engine = h.start();
    tokio::time::sleep(60 * SEC).await;
    let before = h.probe.calls(1).len();
    assert!(before > 0);
    h.store
        .with(|s| s.monitors.get_mut(&MonitorId(1)).unwrap().location = Some(AGENT));
    engine.handle.monitor_changed(MonitorId(1));
    tokio::time::sleep(120 * SEC).await;
    assert_eq!(h.probe.calls(1).len(), before);
    assert_eq!(engine.handle.stats().monitors_scheduled, 0);

    // And back.
    h.store
        .with(|s| s.monitors.get_mut(&MonitorId(1)).unwrap().location = None);
    engine.handle.monitor_changed(MonitorId(1));
    tokio::time::sleep(60 * SEC).await;
    assert!(h.probe.calls(1).len() > before);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn an_agent_result_for_a_monitor_held_as_server_run_reloads_it_first() {
    // Assigned to the agent through another node: this engine never heard,
    // and still runs the monitor itself.
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    let engine = h.start();
    tokio::time::sleep(30 * SEC).await;
    assert!(!h.probe.calls(1).is_empty());
    h.store
        .with(|s| s.monitors.get_mut(&MonitorId(1)).unwrap().location = Some(AGENT));
    let checked = h.probe.calls(1).len();

    // In the slot after the last local check, which may have started just
    // now: a result in the same slot as it would be a second one for it.
    let now = first_due(
        MonitorId(1),
        interval(20),
        ts(h.clock.now().as_unix_millis() + 1),
    );
    assert!(engine.handle.agent_results([pushed(1, now, down())]).await);
    assert_eq!(
        h.store.state(1).status,
        Status::Down,
        "applied, not dropped"
    );
    assert!(h.store.results(1).iter().any(|r| r.location == AGENT));
    assert_eq!(h.store.incidents().len(), 1);
    // And the reload stopped its local checks.
    tokio::time::sleep(120 * SEC).await;
    assert_eq!(h.probe.calls(1).len(), checked);
    assert_eq!(engine.handle.stats().monitors_scheduled, 0);

    // Moved on to another agent through another node, whose results this
    // task does not expect: it reloads and applies them.
    let other = LocationId(AGENT.get() + 1);
    h.store
        .with(|s| s.monitors.get_mut(&MonitorId(1)).unwrap().location = Some(other));
    let from_other = |at| CheckResult {
        location: other,
        ..pushed(1, at, up())
    };
    let at = h.clock.now();
    assert!(engine.handle.agent_results([from_other(at)]).await);
    assert_eq!(h.store.state(1).status, Status::Up);

    // Moved back to the server since the API took a result: the reload
    // finds it no longer on that agent and drops it, which still counts as
    // handled, as sending it again would not help.
    h.store
        .with(|s| s.monitors.get_mut(&MonitorId(1)).unwrap().location = None);
    let late = ts(h.clock.now().as_unix_millis() + 1);
    let last = CheckResult {
        location: AGENT,
        ..pushed(1, late, down())
    };
    assert!(engine.handle.agent_results([last]).await);
    assert_eq!(h.store.state(1).status, Status::Up);
    assert!(!h.store.results(1).iter().any(|r| r.started_at == late));
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn after_a_restart_an_older_agent_result_still_opens_no_incident() {
    let h = Harness::new();
    h.add_on_agent(http_monitor(1, 20, 1), AGENT);
    let engine = h.start();
    settle().await;
    let t = h.clock.now().as_unix_millis();
    assert!(
        engine
            .handle
            .agent_results([pushed(1, ts(t), up()), pushed(1, ts(t + 40_000), up())])
            .await
    );
    assert_eq!(h.store.state(1).status, Status::Up);
    assert_eq!(h.store.state(1).since, Some(ts(t)));
    engine.stop().await;

    // The failure from between the two arrives only after a restart.
    let engine = h.start();
    settle().await;
    assert!(
        engine
            .handle
            .agent_results([pushed(1, ts(t + 20_000), down())])
            .await
    );
    assert_eq!(h.store.state(1).status, Status::Up);
    assert_eq!(h.store.state(1).consecutive_failures, 0);
    assert!(h.store.incidents().is_empty());
    assert_eq!(h.store.results(1).len(), 3, "kept in the history");
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_batch_sent_again_after_its_results_were_stored_changes_nothing() {
    let h = Harness::new();
    h.add_on_agent(http_monitor(1, 20, 1), AGENT);
    h.link(1, 10, "webhook", "hook");
    let engine = h.start();
    settle().await;
    let t = h.clock.now().as_unix_millis();
    let batch = [pushed(1, ts(t), up()), pushed(1, ts(t + 20_000), down())];
    assert!(engine.handle.agent_results(batch.clone()).await);
    settle().await;
    assert_eq!(h.store.state(1).status, Status::Down);
    let state = h.store.state(1);
    assert_eq!(h.notifier.events("hook"), ["down"]);
    engine.stop().await;

    // The server stopped before it could record the batch, so the agent
    // sends it again, to a restarted engine.
    let engine = h.start();
    settle().await;
    assert!(engine.handle.agent_results(batch).await);
    settle().await;
    assert_eq!(h.store.results(1).len(), 2, "stored once");
    assert_eq!(h.store.state(1), state);
    assert_eq!(h.store.incidents().len(), 1);
    assert_eq!(h.notifier.events("hook"), ["down"]);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn an_agent_result_that_could_not_be_stored_is_not_confirmed() {
    let h = Harness::new();
    h.add_on_agent(http_monitor(1, 20, 1), AGENT);
    let engine = h.start();
    settle().await;
    let now = h.clock.now();
    h.store.with(|s| s.fail_newest = 1);
    assert!(!engine.handle.agent_results([pushed(1, now, down())]).await);
    assert!(h.store.results(1).is_empty());
    h.store.with(|s| s.fail_open_incident = 1);
    assert!(!engine.handle.agent_results([pushed(1, now, down())]).await);
    assert!(h.store.results(1).is_empty());
    // Sent again, it goes through.
    assert!(engine.handle.agent_results([pushed(1, now, down())]).await);
    assert_eq!(h.store.state(1).status, Status::Down);
    let handle = engine.handle.clone();
    engine.stop().await;
    // An engine that has stopped confirms nothing.
    assert!(!handle.agent_results([pushed(1, now, up())]).await);
}

#[tokio::test(start_paused = true)]
async fn after_an_agent_result_fails_to_store_the_later_ones_wait_for_the_retry() {
    // Two failures open an incident. The first one's write fails, so the
    // second must not be applied in its place: the retried first would then
    // look older than what was applied, and the outage would never open.
    let h = Harness::new();
    h.add_on_agent(http_monitor(1, 20, 2), AGENT);
    let engine = h.start();
    settle().await;
    let t = h.clock.now().as_unix_millis();
    let batch = [pushed(1, ts(t), down()), pushed(1, ts(t + 20_000), down())];
    h.store.with(|s| s.fail_record = 1);
    assert!(!engine.handle.agent_results(batch.clone()).await);
    assert!(h.store.results(1).is_empty(), "the later one is left too");
    assert_eq!(h.store.state(1), MonitorState::new());

    // The retry applies both, in order.
    assert!(engine.handle.agent_results(batch).await);
    let state = h.store.state(1);
    assert_eq!(state.status, Status::Down);
    assert_eq!(state.consecutive_failures, 2);
    assert_eq!(h.store.incidents().len(), 1);
    assert_eq!(h.store.results(1).len(), 2);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn an_agent_result_for_a_monitor_moved_since_the_api_took_it_is_dropped() {
    // The API found the monitor on the agent and handed its results on; it
    // moves before the engine writes them. Storage refuses each write, and
    // the results are dropped as handled, leaving state and history alone.
    let h = Harness::new();
    h.add_on_agent(http_monitor(1, 20, 1), AGENT);
    let engine = h.start();
    settle().await;
    let t = h.clock.now().as_unix_millis();
    assert!(engine.handle.agent_results([pushed(1, ts(t), up())]).await);
    let state = h.store.state(1);
    assert_eq!(state.status, Status::Up);
    // Moved through another node: this engine still holds it as the
    // agent's, so nothing makes it reload before writing.
    h.store
        .with(|s| s.monitors.get_mut(&MonitorId(1)).unwrap().location = None);
    let late = [
        // Newer, and down: would open an incident.
        pushed(1, ts(t + 20_000), down()),
        // No newer than one applied: history only.
        pushed(1, ts(t), up()),
    ];
    assert!(engine.handle.agent_results(late.clone()).await);
    assert_eq!(h.store.state(1), state);
    assert!(h.store.incidents().is_empty());
    assert_eq!(h.store.results(1).len(), 1);

    // Back on the agent with one already open: a recovery is refused too.
    h.store.with(|s| {
        s.monitors.get_mut(&MonitorId(1)).unwrap().location = Some(AGENT);
    });
    engine.handle.monitor_changed(MonitorId(1));
    settle().await;
    assert!(
        engine
            .handle
            .agent_results([pushed(1, ts(t + 40_000), down())])
            .await
    );
    assert_eq!(h.store.incidents().len(), 1);
    h.store
        .with(|s| s.monitors.get_mut(&MonitorId(1)).unwrap().location = None);
    let down = h.store.state(1);
    assert!(
        engine
            .handle
            .agent_results([pushed(1, ts(t + 60_000), up())])
            .await
    );
    assert_eq!(h.store.state(1), down);
    assert!(h.store.incidents()[0].is_open());
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn one_monitors_failed_write_does_not_hold_back_anothers_results() {
    // Two failures open an incident. Monitor 1's write fails; monitor 2's
    // result in the same delivery is applied all the same, so its next
    // failure, in a later batch sent before the retry, opens the incident.
    let h = Harness::new();
    h.add_on_agent(http_monitor(1, 20, 2), AGENT);
    h.add_on_agent(http_monitor(2, 20, 2), AGENT);
    let engine = h.start();
    settle().await;
    let t = h.clock.now().as_unix_millis();
    let first = [pushed(1, ts(t), down()), pushed(2, ts(t), down())];
    h.store.with(|s| s.fail_record_for = Some(MonitorId(1)));
    assert!(!engine.handle.agent_results(first.clone()).await);
    assert_eq!(h.store.state(1), MonitorState::new());
    assert_eq!(h.store.state(2).consecutive_failures, 1, "applied");

    assert!(
        engine
            .handle
            .agent_results([pushed(2, ts(t + 20_000), down())])
            .await
    );
    assert_eq!(h.store.state(2).status, Status::Down);
    assert_eq!(h.store.incidents().len(), 1);
    assert_eq!(h.store.incidents()[0].monitor, MonitorId(2));

    // The retry applies monitor 1's result and changes nothing for 2.
    let down = h.store.state(2);
    assert!(engine.handle.agent_results(first).await);
    assert_eq!(h.store.state(1).consecutive_failures, 1);
    assert_eq!(h.store.state(2), down);
    assert_eq!(h.store.results(2).len(), 2);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn an_agent_result_whose_transition_committed_is_kept_if_its_monitor_moves() {
    // The failure opens an incident; the monitor moves before its result
    // is appended. The check happened while the agent ran the monitor, so
    // it stays in the history, once.
    let h = Harness::new();
    h.add_on_agent(http_monitor(1, 20, 1), AGENT);
    let engine = h.start();
    settle().await;
    let now = h.clock.now();
    let failure = [pushed(1, now, down())];
    h.store.with(|s| s.move_after_transition = true);
    assert!(engine.handle.agent_results(failure.clone()).await);
    assert_eq!(h.store.with(|s| s.monitors[&MonitorId(1)].location), None);
    assert_eq!(h.store.state(1).status, Status::Down);
    assert_eq!(h.store.incidents().len(), 1);
    let kept = |h: &Harness| {
        h.store
            .results(1)
            .iter()
            .filter(|r| **r == failure[0])
            .count()
    };
    assert_eq!(kept(&h), 1);
    // Sent again, it is still there once, and nothing else changes.
    assert!(engine.handle.agent_results(failure.clone()).await);
    assert_eq!(kept(&h), 1);
    assert_eq!(h.store.incidents().len(), 1);
    engine.stop().await;
}

fn liveness(id: LocationId, last_seen: Option<Timestamp>, shortest: Option<u32>) -> AgentLiveness {
    AgentLiveness {
        agent: Agent {
            id,
            account: ACCOUNT,
            name: format!("agent {id}"),
            created_at: ts(T0),
            last_seen_at: last_seen,
            offline_since: None,
        },
        shortest_interval: shortest.map(interval),
    }
}

#[tokio::test(start_paused = true)]
async fn a_silent_agent_is_marked_offline_once_without_incidents() {
    let mut h = Harness::new();
    h.config.agents_enabled = true;
    let never = LocationId(AGENT.get() + 1);
    h.add_on_agent(http_monitor(1, 60, 1), AGENT);
    h.store.with(|s| {
        s.agents = vec![
            liveness(AGENT, Some(ts(T0)), Some(60)),
            liveness(never, None, Some(60)),
        ];
    });
    let engine = h.start();
    // Three intervals of the shortest monitor: still online.
    tokio::time::sleep(170 * SEC).await;
    assert!(h.store.with(|s| s.agent_marks.is_empty()));
    // Past them, it is marked offline once, dated from the deadline.
    tokio::time::sleep(30 * SEC).await;
    assert_eq!(
        h.store.with(|s| s.agent_marks.clone()),
        vec![(AGENT, Some(ts(T0 + 180_000)))]
    );
    tokio::time::sleep(600 * SEC).await;
    assert_eq!(h.store.with(|s| s.agent_marks.len()), 1, "marked once");
    // Its monitor waits: no incident, no failures counted.
    assert!(h.store.incidents().is_empty());
    assert_eq!(h.store.state(1), MonitorState::new());
    assert!(h.probe.calls(1).is_empty());

    // It calls again: marked online once.
    let back = h.clock.now();
    h.store
        .with(|s| s.agents[0].agent.last_seen_at = Some(back));
    tokio::time::sleep(20 * SEC).await;
    assert_eq!(
        h.store.with(|s| s.agent_marks.clone()),
        vec![(AGENT, Some(ts(T0 + 180_000))), (AGENT, None)]
    );
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn agents_are_not_watched_unless_enabled() {
    let h = Harness::new();
    h.store
        .with(|s| s.agents = vec![liveness(AGENT, Some(ts(T0 - 3_600_000)), None)]);
    let engine = h.start();
    tokio::time::sleep(120 * SEC).await;
    assert!(h.store.with(|s| s.agent_marks.is_empty()));
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn the_watch_skips_marks_already_recorded() {
    let store = FakeStore::default();
    let mut offline = liveness(AGENT, Some(ts(0)), None);
    offline.agent.offline_since = Some(ts(120_000));
    store.with(|s| s.agents = vec![offline]);
    assert!(crate::agents::watch(&store, ts(T0)).await.is_empty());
    assert!(store.with(|s| s.agent_marks.is_empty()));
}

// ---------------------------------------------------------------------------
// Reconciling with storage

/// A monitor created through another node, which never reports it here, is
/// found by the next reconcile and checked from its first slot after it.
#[tokio::test(start_paused = true)]
async fn a_monitor_added_elsewhere_is_scheduled_by_the_next_reconcile() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    let engine = h.start();
    settle().await;
    let added = h.clock.now();
    h.add(http_monitor(5, 20, 1));
    tokio::time::sleep(MONITOR_RESYNC - 2 * SEC).await;
    assert_eq!(engine.handle.stats().monitors_scheduled, 1);
    assert!(h.probe.calls(5).is_empty());

    tokio::time::sleep(2 * SEC).await;
    assert_eq!(engine.handle.stats().monitors_scheduled, 2);
    tokio::time::sleep(20 * SEC).await;
    let calls = h.probe.calls(5);
    assert_eq!(calls.len(), 1, "{calls:?}");
    let within = MONITOR_RESYNC + 20 * SEC;
    assert!(calls[0].duration_since(added).unwrap() <= within);
    // Started from what the reconcile read: no read of its own.
    assert_eq!(h.store.reads(), (2, 0));
    engine.stop().await;
}

/// An edit made through another node is applied at the next reconcile.
#[tokio::test(start_paused = true)]
async fn a_settings_change_made_elsewhere_is_applied() {
    let h = Harness::new();
    h.add(http_monitor(1, 60, 1));
    let engine = h.start();
    settle().await;
    h.store.edit_elsewhere(1, |m| m.interval = interval(20));
    tokio::time::sleep(MONITOR_RESYNC + 130 * SEC).await;
    let reconciled = ts(T0 + 30_000);
    let calls: Vec<_> = h
        .probe
        .calls(1)
        .into_iter()
        .filter(|&at| at > reconciled)
        .collect();
    assert!(calls.len() >= 6, "{calls:?}");
    for pair in calls.windows(2) {
        assert_eq!(pair[1].duration_since(pair[0]), Some(20 * SEC));
    }
    // The changed monitor alone was read again.
    assert_eq!(h.store.reads(), (6, 1));
    engine.stop().await;
}

/// A change this engine was told of and has applied is not read again when
/// the reconcile sees it.
#[tokio::test(start_paused = true)]
async fn a_change_already_reported_is_not_read_again() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    let engine = h.start();
    settle().await;
    h.store.edit_elsewhere(1, |m| m.name = "renamed".into());
    engine.handle.monitor_changed(MonitorId(1));
    settle().await;
    assert_eq!(h.store.reads(), (1, 1));
    tokio::time::sleep(MONITOR_RESYNC).await;
    assert_eq!(h.store.reads(), (2, 1));
    engine.stop().await;
}

/// Pausing a monitor through another node stops its checks at the next
/// reconcile and saves the pause; resuming it there starts them again.
#[tokio::test(start_paused = true)]
async fn a_pause_made_elsewhere_stops_checks() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    let engine = h.start();
    tokio::time::sleep(45 * SEC).await;
    assert!(h.probe.calls(1).len() >= 2);

    h.store.edit_elsewhere(1, |m| m.paused = true);
    tokio::time::sleep(15 * SEC).await;
    settle().await;
    assert_eq!(h.store.state(1).status, Status::Paused);
    assert_eq!(engine.handle.stats().monitors_scheduled, 0);
    let before = h.probe.calls(1).len();
    tokio::time::sleep(120 * SEC).await;
    assert_eq!(h.probe.calls(1).len(), before);

    h.store.edit_elsewhere(1, |m| m.paused = false);
    tokio::time::sleep(MONITOR_RESYNC + 45 * SEC).await;
    assert!(h.probe.calls(1).len() >= before + 2);
    assert_eq!(h.store.state(1).status, Status::Up);
    assert_eq!(engine.handle.stats().monitors_scheduled, 1);
    engine.stop().await;
}

/// Deleting a monitor through another node ends its task at the next
/// reconcile; the other monitors carry on.
#[tokio::test(start_paused = true)]
async fn a_deletion_made_elsewhere_stops_the_task() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    h.add(http_monitor(2, 20, 1));
    let engine = h.start();
    tokio::time::sleep(35 * SEC).await;
    assert_eq!(engine.handle.stats().monitors_scheduled, 2);

    h.store.with(|s| s.monitors.remove(&MonitorId(1)));
    tokio::time::sleep(25 * SEC + SEC).await;
    assert_eq!(engine.handle.stats().monitors_scheduled, 1);
    assert_eq!(h.store.reads(), (3, 1));
    let before = h.probe.calls(1).len();
    tokio::time::sleep(100 * SEC).await;
    assert_eq!(h.probe.calls(1).len(), before);
    assert!(h.probe.calls(2).len() >= 7);

    // Its task has ended: a monitor with the same id is started afresh
    // from the read, rather than offered to a task that reads it again.
    h.add(http_monitor(1, 20, 1));
    tokio::time::sleep(MONITOR_RESYNC + 20 * SEC).await;
    assert!(h.probe.calls(1).len() > before);
    assert_eq!(h.store.reads().1, 1);
    engine.stop().await;
}

/// A read that fails changes nothing: the monitors keep their checks, and
/// the next tick tries again.
#[tokio::test(start_paused = true)]
async fn a_failed_read_keeps_the_existing_monitors() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    let engine = h.start();
    settle().await;
    h.store.with(|s| s.fail_monitors_read = 2);
    h.add(http_monitor(5, 20, 1));
    tokio::time::sleep(2 * MONITOR_RESYNC + SEC).await;
    assert_eq!(h.store.reads(), (3, 0));
    assert!(engine.handle.scheduling());
    assert_eq!(engine.handle.stats().monitors_scheduled, 1);
    let checked = h.probe.calls(1).len();
    assert!(checked >= 2, "{checked}");
    assert!(h.probe.calls(5).is_empty());

    tokio::time::sleep(MONITOR_RESYNC).await;
    assert_eq!(engine.handle.stats().monitors_scheduled, 2);
    tokio::time::sleep(40 * SEC).await;
    assert!(h.probe.calls(1).len() >= checked + 3);
    assert!(!h.probe.calls(5).is_empty());
    // Monitor 1 was never taken for gone.
    assert_eq!(h.store.reads(), (5, 0));
    engine.stop().await;
}

/// A reconcile whose read is under way when the engine hands over starts
/// nothing from it, not even the write a new task makes as it loads.
#[tokio::test(start_paused = true)]
async fn no_reconcile_starts_a_task_after_a_hand_over() {
    let h = Harness::new();
    h.add(http_monitor(2, 20, 1));
    let engine = h.start();
    settle().await;
    // Down with its incident open, and a ping stored through the other
    // node: a task that loads it recovers it at once.
    h.add(heartbeat_monitor(1, 3600, Duration::ZERO, 1));
    h.store.with(|s| {
        let state = open_heartbeat_outage(s, ts(T0 - 120_000));
        s.states.insert(MonitorId(1), state);
        s.monitors.get_mut(&MonitorId(1)).unwrap().last_ping_at = Some(ts(T0));
        s.startup_delay = 10 * SEC;
    });
    tokio::time::sleep(MONITOR_RESYNC).await;
    assert_eq!(h.store.reads(), (2, 0));
    engine.hand_over.cancel();
    engine.checks_stopped.await.unwrap();
    engine.task.await.unwrap().unwrap();
    tokio::time::sleep(5 * MONITOR_RESYNC).await;
    assert_eq!(h.store.state(1).status, Status::Down);
    assert_eq!(h.store.incidents().len(), 1);
    assert_eq!(h.store.incidents()[0].resolved_at, None);
    assert_eq!(h.store.reads(), (2, 0));

    // Any task that loads it does recover it.
    h.store.with(|s| s.startup_delay = Duration::ZERO);
    let next = h.start();
    settle().await;
    assert_eq!(h.store.incidents()[0].resolved_at, Some(ts(T0)));
    assert_eq!(h.store.state(1).status, Status::Up);
    next.stop().await;
}

/// In the steady state a reconcile is one read per tick, however many
/// monitors there are: none is read on its own.
#[tokio::test(start_paused = true)]
async fn the_steady_state_reads_once_per_tick() {
    let h = Harness::new();
    for id in 1..=50 {
        h.add(http_monitor(id, 20, 1));
    }
    let engine = h.start();
    tokio::time::sleep(5 * MONITOR_RESYNC + SEC).await;
    assert_eq!(h.store.reads(), (6, 0));
    assert!(h.probe.calls(50).len() >= 7);
    assert_eq!(engine.handle.stats().monitors_scheduled, 50);
    engine.stop().await;
}

/// Regression: a monitor created through this node just after a read, and
/// paused or deleted through the other before the next, was never read as
/// active. Its task, not the last read, tells the reconcile it runs, so it
/// still stops. A paused task is told once, not at every tick.
#[tokio::test(start_paused = true)]
async fn a_monitor_never_read_as_active_still_stops_when_paused_or_deleted_elsewhere() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    let engine = h.start();
    tokio::time::sleep(MONITOR_RESYNC + SEC).await;
    for id in [5, 6] {
        h.add(http_monitor(id, 20, 1));
        engine.handle.monitor_changed(MonitorId(id));
    }
    settle().await;
    assert_eq!(engine.handle.stats().monitors_scheduled, 3);
    h.store.edit_elsewhere(5, |m| m.paused = true);
    h.store.with(|s| s.monitors.remove(&MonitorId(6)));

    tokio::time::sleep(MONITOR_RESYNC).await;
    assert_eq!(h.store.state(5).status, Status::Paused);
    assert_eq!(engine.handle.stats().monitors_scheduled, 1);
    let reads = h.store.reads().1;
    let before = (h.probe.calls(5).len(), h.probe.calls(6).len());
    tokio::time::sleep(3 * MONITOR_RESYNC).await;
    assert_eq!((h.probe.calls(5).len(), h.probe.calls(6).len()), before);
    assert_eq!(h.store.reads().1, reads);
    engine.stop().await;
}

/// A monitor created through this node while a read is under way, after
/// its snapshot, is missing from it. Its task reads it once to confirm,
/// finds it active and carries on.
#[tokio::test(start_paused = true)]
async fn a_monitor_created_here_during_a_read_is_not_ended() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    let engine = h.start();
    settle().await;
    h.store.with(|s| s.read_lag = 5 * SEC);
    tokio::time::sleep(MONITOR_RESYNC).await;
    h.add(http_monitor(5, 20, 1));
    engine.handle.monitor_changed(MonitorId(5));
    settle().await;
    assert_eq!(h.store.reads(), (2, 1));

    tokio::time::sleep(5 * SEC).await;
    assert_eq!(h.store.reads(), (2, 2), "read once more to confirm");
    assert_eq!(engine.handle.stats().monitors_scheduled, 2);
    h.store.with(|s| s.read_lag = Duration::ZERO);
    tokio::time::sleep(2 * MONITOR_RESYNC).await;
    assert!(h.probe.calls(5).len() >= 2);
    assert_eq!(engine.handle.stats().monitors_scheduled, 2);
    assert_eq!(h.store.reads().1, 2);
    engine.stop().await;
}

/// Regression: a monitor changed through the other node to a heartbeat and
/// back between two reads has the settings its task holds, but storage
/// started its state over twice. The reconcile sees a new `updated_at`, so
/// the task reloads the state too, rather than writing its old failures
/// back.
#[tokio::test(start_paused = true)]
async fn a_round_trip_of_check_kind_elsewhere_starts_the_state_over() {
    let h = Harness::new();
    h.add(http_monitor(1, 60, 3));
    h.probe.set(1, down());
    let engine = h.start();
    let first = h.first_slot(1, 60);
    h.sleep_past(first.saturating_add(60 * SEC)).await;
    assert_eq!(h.store.state(1).consecutive_failures, 2);

    let now = h.clock.now();
    h.store.with(|s| {
        let record = s.monitors.get_mut(&MonitorId(1)).unwrap();
        record.updated_at = ts(record.updated_at.as_unix_millis() + 2);
        record.last_ping_at = None;
        let state = s.states.get_mut(&MonitorId(1)).unwrap();
        state.start_over(now, false);
        state.start_over(now, false);
    });
    // At least one reconcile runs before the next check.
    h.sleep_past(first.saturating_add(120 * SEC)).await;
    settle().await;
    assert_eq!(h.store.state(1).consecutive_failures, 1);
    assert_eq!(h.store.state(1).status, Status::Pending);
    assert!(h.store.incidents().is_empty());
    engine.stop().await;
}

/// Regression: a task that panicked and is reaped only after a reconcile
/// started its replacement is not restarted a second time. A monitor never
/// has two tasks.
#[tokio::test(start_paused = true)]
async fn a_panicked_task_reaped_after_its_replacement_is_not_restarted() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    h.probe.panics.lock().unwrap().push(MonitorId(1));
    let engine = Engine::with_store(
        h.config.clone(),
        h.store.clone(),
        h.probe.clone(),
        h.notifier.clone(),
        h.clock.clone(),
    )
    .unwrap();
    let mut tasks = Tasks::new(
        engine.shared(),
        CancellationToken::new(),
        CancellationToken::new(),
    );
    tasks.spawn(MonitorId(1), None);
    h.sleep_past(h.first_slot(1, 20)).await;
    assert!(!tasks.has_task(MonitorId(1)), "it panicked");
    h.probe.panics.lock().unwrap().clear();

    let changed = h.store.active_monitors_with_states().await.unwrap();
    tasks.resync(Plan {
        changed,
        gone: Vec::new(),
    });
    assert!(tasks.has_task(MonitorId(1)));
    let joined = tasks.set.join_next_with_id().await.unwrap();
    assert!(joined.as_ref().is_err_and(|error| error.is_panic()));
    tasks.reap(joined);
    assert_eq!(tasks.set.len(), 1);
    let before = h.probe.calls(1).len();
    tokio::time::sleep(40 * SEC).await;
    assert_eq!(h.probe.calls(1).len(), before + 2);
}

/// Regression: a task started just before the engine stops or hands over,
/// and first run after, loads and applies nothing: here, a stored ping
/// that would resolve the incident and send the recovery. And a reconcile
/// once stopped or handed over starts no task.
#[tokio::test(start_paused = true)]
async fn a_task_first_run_after_a_stop_or_hand_over_applies_nothing() {
    for stopping in ["stop", "hand_over"] {
        let h = Harness::new();
        h.add(heartbeat_monitor(1, 3600, Duration::ZERO, 1));
        h.link(1, 10, "webhook", "hook");
        h.store.with(|s| {
            let state = open_heartbeat_outage(s, ts(T0 - 120_000));
            s.states.insert(MonitorId(1), state);
            s.monitors.get_mut(&MonitorId(1)).unwrap().last_ping_at = Some(ts(T0));
        });
        let engine = Engine::with_store(
            h.config.clone(),
            h.store.clone(),
            h.probe.clone(),
            h.notifier.clone(),
            h.clock.clone(),
        )
        .unwrap();
        let (stop, hand_over) = (CancellationToken::new(), CancellationToken::new());
        let mut tasks = Tasks::new(engine.shared(), stop.clone(), hand_over.clone());
        let read = h.store.active_monitors_with_states().await.unwrap();
        let (record, state) = read.into_iter().next().unwrap();
        let state = state.unwrap();
        tasks.spawn(MonitorId(1), Some(Loaded { record, state }));
        match stopping {
            "stop" => stop.cancel(),
            _ => hand_over.cancel(),
        }
        tasks.set.join_next().await.unwrap().unwrap();
        settle().await;
        assert_eq!(h.store.state(1).status, Status::Down, "{stopping}");
        assert_eq!(h.store.incidents()[0].resolved_at, None, "{stopping}");
        assert!(h.notifier.events("hook").is_empty(), "{stopping}");

        let changed = h.store.active_monitors_with_states().await.unwrap();
        tasks.resync(Plan {
            changed,
            gone: Vec::new(),
        });
        assert!(tasks.set.is_empty(), "{stopping}");
    }
}

mod check_now;
mod outbox;

#[tokio::test(start_paused = true)]
async fn suspended_inputs_leave_state_alone_at_startup_and_reconciliation() {
    let mut h = Harness::new();
    h.config.suspend = crate::Suspend {
        heartbeats: true,
        agents: true,
    };
    h.config.agents_enabled = true;
    h.add(http_monitor(1, 20, 1));
    h.add(heartbeat_monitor(2, 20, SEC, 1));
    h.add_on_agent(http_monitor(3, 20, 1), AGENT);
    h.store.with(|s| {
        s.agents = vec![liveness(AGENT, Some(ts(T0)), Some(20))];
        s.monitors.get_mut(&MonitorId(2)).unwrap().last_ping_at = Some(ts(T0));
    });
    let engine = h.start();
    settle().await;
    assert_eq!(engine.handle.stats().monitors_scheduled, 1);
    h.add(heartbeat_monitor(4, 20, SEC, 1));
    h.add_on_agent(http_monitor(5, 20, 1), AGENT);
    tokio::time::sleep(200 * SEC).await;
    engine.handle.heartbeat(MonitorId(2), h.clock.now());
    assert!(
        !engine
            .handle
            .agent_results([pushed(3, h.clock.now(), down())])
            .await
    );
    settle().await;
    assert_eq!(h.store.reads().1, 0);
    assert_eq!(engine.handle.stats().monitors_scheduled, 1);
    assert_near(rate(&engine), 3.0, 1e-6);
    assert!(!h.store.results(1).is_empty());
    assert!(h.store.with(|s| s.agent_marks.is_empty()));
    for id in 2..=5 {
        assert!(h.store.results(id).is_empty());
        assert!(h.store.with(|s| !s.states.contains_key(&MonitorId(id))));
    }
    assert!(h.store.incidents().is_empty());
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn heartbeat_suspension_follows_local_and_remote_edits_without_suspending_agents() {
    let mut h = Harness::new();
    h.config.suspend.heartbeats = true;
    h.add(http_monitor(1, 20, 1));
    h.add_on_agent(http_monitor(2, 20, 1), AGENT);
    let engine = h.start();
    settle().await;
    h.store
        .edit(1, |m| m.check = heartbeat_monitor(1, 20, SEC, 1).check);
    engine.handle.monitor_changed(MonitorId(1));
    settle().await;
    assert_eq!(engine.handle.stats().monitors_scheduled, 0);
    assert!(
        engine
            .handle
            .agent_results([pushed(2, h.clock.now(), up())])
            .await
    );
    assert_eq!(h.store.results(2).len(), 1);
    tokio::time::sleep(60 * SEC).await;
    assert!(h.store.results(1).is_empty());
    h.store
        .edit_elsewhere(1, |m| m.check = http_monitor(1, 20, 1).check);
    tokio::time::sleep(MONITOR_RESYNC + 21 * SEC).await;
    assert!(!h.store.results(1).is_empty());
    h.store
        .edit_elsewhere(1, |m| m.check = heartbeat_monitor(1, 20, SEC, 1).check);
    tokio::time::sleep(MONITOR_RESYNC + SEC).await;
    assert_eq!(engine.handle.stats().monitors_scheduled, 0);
    assert!(h.store.incidents().is_empty());
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn agent_suspension_still_counts_overdue_heartbeats() {
    let mut h = Harness::new();
    h.config.suspend.agents = true;
    h.add(heartbeat_monitor(1, 20, SEC, 1));
    let engine = h.start();
    tokio::time::sleep(45 * SEC).await;
    assert_eq!(h.store.state(1).status, Status::Down);
    assert_eq!(h.store.incidents().len(), 1);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn suspension_during_a_probe_preserves_history_and_slot_credit() {
    for local in [true, false] {
        let mut h = Harness::new();
        h.config.suspend.heartbeats = true;
        h.config.monitor_resync = SEC;
        h.add(http_monitor(1, 60, 1));
        h.probe.set(1, down());
        *h.probe.delay.lock().unwrap() = 5 * SEC;
        let engine = h.start();
        let slot = h.first_slot(1, 60);
        h.sleep_past(slot).await;
        assert_eq!(h.probe.calls(1), [slot]);
        h.store
            .edit_elsewhere(1, |m| m.check = heartbeat_monitor(1, 60, SEC, 1).check);
        if local {
            engine.handle.monitor_changed(MonitorId(1));
        }
        tokio::time::sleep(crate::SETTLE + 10 * SEC).await;
        let results = h.store.results(1);
        assert_eq!(results.len(), 1, "local edit: {local}");
        assert_eq!(results[0].started_at, slot);
        assert!(h.store.incidents().is_empty());
        assert!(h.store.with(|s| !s.states.contains_key(&MonitorId(1))));
        assert_eq!(engine.handle.stats().check_results_stored, 1);
        assert_eq!(engine.handle.stats().monitors_scheduled, 0);
        let stats = figures(&engine);
        assert_eq!((stats.stored, stats.expected), (1, 1));
        engine.stop().await;
    }
}

#[tokio::test(start_paused = true)]
async fn suspension_releases_the_task_after_a_local_edit() {
    let mut h = Harness::new();
    h.config.suspend.heartbeats = true;
    h.add(http_monitor(1, 60, 1));
    let engine = Engine::with_store(
        h.config.clone(),
        h.store.clone(),
        h.probe.clone(),
        h.notifier.clone(),
        h.clock.clone(),
    )
    .unwrap();
    let mut tasks = Tasks::new(
        engine.shared(),
        CancellationToken::new(),
        CancellationToken::new(),
    );
    let id = MonitorId(1);
    let tx = tasks.spawn(id, None).clone();
    settle().await;
    assert!(tasks.has_task(id));
    h.store
        .edit(1, |m| m.check = heartbeat_monitor(1, 60, SEC, 1).check);
    tx.send(crate::monitor_task::Msg::Reload).unwrap();
    settle().await;
    assert!(!tasks.has_task(id));
    let joined = tasks.set.join_next_with_id().await.unwrap();
    assert!(joined.is_ok());
    tasks.reap(joined);
    assert!(tasks.set.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_pause_queued_after_suspension_keeps_the_probe_and_retires_the_task() {
    use crate::monitor_task::Msg;
    let mut h = Harness::new();
    h.config.suspend.heartbeats = true;
    h.add(http_monitor(1, 60, 1));
    h.probe.set(1, down());
    *h.probe.delay.lock().unwrap() = 5 * SEC;
    let engine = Engine::with_store(
        h.config.clone(),
        h.store.clone(),
        h.probe.clone(),
        h.notifier.clone(),
        h.clock.clone(),
    )
    .unwrap();
    let mut tasks = Tasks::new(
        engine.shared(),
        CancellationToken::new(),
        CancellationToken::new(),
    );
    let id = MonitorId(1);
    let tx = tasks.spawn(id, None).clone();
    let slot = h.first_slot(1, 60);
    h.sleep_past(slot).await;
    assert_eq!(h.probe.calls(1), [slot]);
    h.store
        .edit(1, |m| m.check = heartbeat_monitor(1, 60, SEC, 1).check);
    h.store.with(|s| s.pause_after_read = true);
    tx.send(Msg::Reload).unwrap();
    tx.send(Msg::Reload).unwrap();
    tokio::time::sleep(6 * SEC).await;
    assert!(h.store.with(|s| s.monitors[&id].monitor.paused));
    assert_eq!(h.store.results(1).len(), 1);
    assert_eq!(engine.handle().stats().check_results_stored, 1);
    assert!(h.store.incidents().is_empty());
    assert!(!tasks.has_task(id));
}

#[tokio::test(start_paused = true)]
async fn failed_gone_reload_keeps_the_probe_without_applying_it_to_old_settings() {
    let mut h = Harness::new();
    h.config.monitor_resync = SEC;
    h.add(http_monitor(1, 20, 1));
    h.link(1, 10, "webhook", "hook");
    h.probe.set(1, down());
    *h.probe.delay.lock().unwrap() = 5 * SEC;
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 20)).await;
    h.store.edit_elsewhere(1, |m| m.paused = true);
    h.store.with(|s| s.fail_monitor = 10);
    tokio::time::sleep(6 * SEC).await;
    assert_eq!(h.store.results(1).len(), 1);
    assert!(h.store.incidents().is_empty());
    assert!(h.notifier.events("hook").is_empty());
    h.store.with(|s| s.fail_monitor = 0);
    tokio::time::sleep(10 * SEC).await;
    assert_eq!(h.store.state(1).status, Status::Paused);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn replay_gives_a_full_heartbeat_interval_without_creating_a_ping() {
    let h = Harness::new();
    h.add(heartbeat_monitor(1, 30, 5 * SEC, 1));
    tokio::time::sleep(90 * SEC).await;
    let resume = h.clock.now();
    h.store.with(|s| s.resume_at = Some(resume));
    let engine = h.start();
    tokio::time::sleep(34 * SEC).await;
    assert!(h.store.results(1).is_empty());
    assert!(h.store.incidents().is_empty());
    assert!(
        h.store
            .with(|s| s.monitors[&MonitorId(1)].last_ping_at.is_none())
    );
    tokio::time::sleep(2 * SEC).await;
    assert_eq!(
        h.store.incidents()[0].started_at,
        resume.saturating_add(35 * SEC)
    );
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn running_engine_observes_replay_before_counting_a_miss() {
    let h = Harness::new();
    h.add(heartbeat_monitor(1, 30, 5 * SEC, 1));
    let engine = h.start();
    tokio::time::sleep(25 * SEC).await;
    let resume = h.clock.now();
    h.store.with(|s| s.resume_at = Some(resume));
    tokio::time::sleep(34 * SEC).await;
    assert!(h.store.results(1).is_empty());
    tokio::time::sleep(2 * SEC).await;
    assert_eq!(
        h.store.incidents()[0].started_at,
        resume.saturating_add(35 * SEC)
    );
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn expired_replay_grace_does_not_rearm_a_future_saved_miss() {
    let h = Harness::new();
    h.add(heartbeat_monitor(1, 60, Duration::ZERO, 2));
    h.store.with(|s| {
        s.resume_at = Some(ts(T0 - 120_000));
        let state = s.states.entry(MonitorId(1)).or_default();
        state.consecutive_failures = 1;
        state.last_failure_at = Some(ts(T0 + 300_000));
    });
    let engine = h.start();
    tokio::time::sleep(61 * SEC).await;
    assert_eq!(h.store.incidents()[0].started_at, ts(T0 + 60_000));
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn clock_interruption_during_a_probe_keeps_history_without_opening_an_incident() {
    let h = Harness::new();
    h.add(http_monitor(1, 60, 1));
    h.probe.set(1, down());
    *h.probe.delay.lock().unwrap() = 5 * SEC;
    let engine = h.start();
    let slot = h.first_slot(1, 60);
    h.sleep_past(slot).await;
    assert_eq!(h.probe.calls(1), [slot]);
    h.clock.interrupted.store(true, Ordering::SeqCst);
    tokio::time::sleep(120 * SEC).await;
    assert_eq!(h.probe.calls(1), [slot]);
    assert_eq!(h.store.results(1).len(), 1);
    assert!(h.store.incidents().is_empty());
    engine.stop().await;
}
