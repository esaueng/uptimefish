//! The [`Storage`] trait.
//!
//! # Account scoping
//!
//! Every method that takes an [`AccountId`] only reads or changes rows of that
//! account. A row of another account behaves exactly like a missing one:
//! [`StorageError::NotFound`], an empty list or `None`. The API passes the
//! caller's account, so one account can never see or change another's data.
//!
//! Methods without an account are for callers that are not acting for a
//! user: the engine (all active monitors, appending results, opening
//! incidents), first-run setup, and lookups by a secret token hash, slug or
//! hostname, which then say which account the row belongs to.
//!
//! # Time
//!
//! Storage has no clock. Callers pass `now`, which keeps behaviour
//! deterministic and testable, as in the core crate.
//!
//! # Paging
//!
//! Lists that grow without bound take a [`Page`] and return newest first.
//! Lists bounded by what an account configures (users, monitors, channels,
//! pages) return everything, oldest first.
//!
//! [`StorageError::NotFound`]: crate::StorageError::NotFound

use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use uptimefish_core::{
    CheckResult, Incident, LocationId, Monitor, MonitorId, MonitorState, Timestamp,
};

use crate::account::{Account, ApiToken, NewApiToken, NewUser, Session, User, UserUpdate};
use crate::agent::{Agent, AgentLiveness, AgentMark, AgentToken};
use crate::channel::{Channel, ChannelInput, Delivery, NewDelivery};
use crate::claim::ClaimClock;
use crate::dashboard::{MonitorSummary, RollupBucket, SearchHit};
use crate::error::Result;
use crate::group::{MonitorGroup, Tag};
use crate::id::{
    AccountId, AgentTokenId, ApiTokenId, ChannelId, IncidentId, MaintenanceId, MonitorGroupId,
    NoteId, OutboxId, SessionId, StatusPageId, SubscriberId, TagId, UserId,
};
use crate::incident::{IncidentCounts, IncidentFilter, IncidentNote, IncidentRecord};
use crate::maintenance::{MaintenanceFilter, MaintenanceInput, MaintenanceWindow};
use crate::monitor::MonitorRecord;
use crate::outbox::{
    ClaimToken, NewOutbox, OutboxClaim, OutboxEntry, OutboxProgress, OutboxPruned, SenderId,
};
use crate::results::{Bucket, DayUptime, Page, TimeRange, Uptime};
use crate::secret::TokenHash;
use crate::status_page::{
    PageLayout, SectionInput, StatusPage, StatusPageInput, StatusPageMonitor, StatusPageSection,
};
use crate::subscriber::{Subscriber, SubscriberTarget, Subscription};

/// Everything the API, web UI and engine store. Object safe: share it as
/// `Arc<dyn Storage>`.
#[async_trait]
pub trait Storage: Send + Sync + 'static {
    /// Read the migration-created lineage identifier without ever generating one.
    async fn spool_cluster_id(&self) -> Result<String> {
        Err(crate::StorageError::Invalid("spool replay is unsupported"))
    }

    /// Changes when replay commits monitor state or alert work. Engines
    /// already active on another node must refresh even on partial replay.
    async fn replay_revision(&self) -> Result<i64> {
        Ok(0)
    }

    /// Scope engine state writes to a replay revision. Backends without
    /// concurrent replay can continue using the original handle.
    fn at_replay_revision(&self, _revision: i64) -> Option<std::sync::Arc<dyn Storage>> {
        None
    }

    /// Identify a currently writable target for automatic journal replay.
    async fn replay_target(&self) -> Result<String> {
        Err(crate::StorageError::Invalid(
            "automatic replay is unsupported",
        ))
    }

    /// Commit at most 1,000 journaled results, their rollups and position
    /// receipts atomically. Returns the number of newly consumed positions,
    /// including results for monitors that have since been removed.
    async fn replay_results(
        &self,
        _header: &uptimefish_spool::Header,
        _batch: &[uptimefish_spool::ResultEntry],
        _now: Timestamp,
    ) -> Result<u64> {
        Err(crate::StorageError::Invalid("spool replay is unsupported"))
    }

    /// Reconcile one complete, immutable transition journal. Each monitor
    /// commits independently. Returns missing or divergent monitors whose
    /// incident/state changes were skipped, including on a retry.
    async fn replay_transitions(
        &self,
        _header: &uptimefish_spool::Header,
        _records: &[uptimefish_spool::Record],
        _now: Timestamp,
    ) -> Result<Vec<MonitorId>> {
        Err(crate::StorageError::Invalid("spool replay is unsupported"))
    }

    /// Record the end of an immutable journal once, after every replay
    /// batch committed. A retry cannot extend the heartbeat grace period.
    async fn finish_replay(
        &self,
        _header: &uptimefish_spool::Header,
        _at: Timestamp,
    ) -> Result<()> {
        Err(crate::StorageError::Invalid("spool replay is unsupported"))
    }

    /// Whether this database committed the final receipt for this session.
    async fn replay_finished(&self, _session: &uptimefish_spool::SessionId) -> Result<bool> {
        Ok(false)
    }

    /// The last successful replay, used only as a heartbeat deadline floor.
    async fn heartbeats_resume_at(&self) -> Result<Option<Timestamp>> {
        Ok(None)
    }

    // Accounts.

    async fn create_account(&self, name: &str, now: Timestamp) -> Result<Account>;

    async fn account(&self, id: AccountId) -> Result<Account>;

    /// Deletes the account and everything it owns: users and their
    /// sessions, monitors with their history, channels, status pages with
    /// their subscribers, agents and the rest. `NotFound` if there is no
    /// such account. The public demo deletes each visitor's copy this way
    /// when it expires; nothing else does. Tell the engine about the
    /// account's monitors afterwards.
    async fn delete_account(&self, id: AccountId) -> Result<()>;

    /// The oldest account, creating one named
    /// [`DEFAULT_ACCOUNT_NAME`](crate::DEFAULT_ACCOUNT_NAME) if there is none.
    /// Self-hosted mode calls this at startup. Not safe to race with itself on
    /// Postgres; call it once, before serving requests.
    async fn ensure_default_account(&self, now: Timestamp) -> Result<Account>;

    /// The oldest account, as [`ensure_default_account`](Self::ensure_default_account)
    /// returns it, or `None` if there is none. Reads only, for a server that
    /// must not write the database as it starts.
    async fn default_account(&self) -> Result<Option<Account>>;

    // Users.

    /// Users across all accounts. Zero means first-run setup is due.
    async fn count_users(&self) -> Result<u64>;

    /// `Conflict(Email)` if any account has a user with this email, ignoring case.
    async fn create_user(&self, account: AccountId, user: &NewUser, now: Timestamp)
    -> Result<User>;

    /// First-run setup: creates the user only if no account has any user
    /// yet, and returns `None`, changing nothing, otherwise. The check and
    /// the insert are one transaction that concurrent calls cannot both pass.
    async fn create_first_user(
        &self,
        account: AccountId,
        user: &NewUser,
        now: Timestamp,
    ) -> Result<Option<User>>;

    async fn user(&self, account: AccountId, id: UserId) -> Result<User>;

    /// For login: the user with this email in any account, ignoring case.
    async fn user_by_email(&self, email: &str) -> Result<Option<User>>;

    async fn users(&self, account: AccountId) -> Result<Vec<User>>;

    async fn update_user(
        &self,
        account: AccountId,
        id: UserId,
        update: &UserUpdate,
        now: Timestamp,
    ) -> Result<User>;

    /// Also deletes the user's sessions and API tokens.
    async fn delete_user(&self, account: AccountId, id: UserId) -> Result<()>;

    /// [`update_user`](Self::update_user), unless the change would leave an
    /// account that has an owner with none: then it fails with
    /// [`ConflictKind::LastOwner`](crate::ConflictKind::LastOwner) and
    /// changes nothing, not even the other fields. The check and the write
    /// are one transaction, serialized with every other `*_keeping_owner`
    /// call, so concurrent calls, from other processes too, cannot remove
    /// the last owner between them.
    async fn update_user_keeping_owner(
        &self,
        account: AccountId,
        id: UserId,
        update: &UserUpdate,
        now: Timestamp,
    ) -> Result<User>;

    /// [`delete_user`](Self::delete_user), under the same rule as
    /// [`update_user_keeping_owner`](Self::update_user_keeping_owner).
    async fn delete_user_keeping_owner(&self, account: AccountId, id: UserId) -> Result<()>;

    // Sessions.

    async fn create_session(
        &self,
        user: UserId,
        token: &TokenHash,
        now: Timestamp,
        expires_at: Timestamp,
    ) -> Result<Session>;

    /// The unexpired session with this token hash, and its user.
    async fn session(&self, token: &TokenHash, now: Timestamp) -> Result<Option<(Session, User)>>;

    /// Records activity and moves the expiry, for sliding sessions.
    async fn touch_session(
        &self,
        id: SessionId,
        now: Timestamp,
        expires_at: Timestamp,
    ) -> Result<()>;

    /// Logs out. Returns whether a session was deleted.
    async fn delete_session(&self, token: &TokenHash) -> Result<bool>;

    /// Logs a user out everywhere, such as after a password change. Returns
    /// how many sessions were deleted.
    async fn delete_user_sessions(&self, account: AccountId, user: UserId) -> Result<u64>;

    /// Deletes sessions that expired at or before `now`.
    async fn prune_sessions(&self, now: Timestamp) -> Result<u64>;

    // API tokens.

    /// `NotFound` if the token's user is not in `account`.
    async fn create_api_token(
        &self,
        account: AccountId,
        token: &NewApiToken,
        now: Timestamp,
    ) -> Result<ApiToken>;

    async fn api_tokens(&self, account: AccountId) -> Result<Vec<ApiToken>>;

    /// The unexpired token with this hash, and the user it acts as.
    async fn api_token_by_hash(
        &self,
        token: &TokenHash,
        now: Timestamp,
    ) -> Result<Option<(ApiToken, User)>>;

    /// Records that the token was used.
    async fn touch_api_token(&self, id: ApiTokenId, now: Timestamp) -> Result<()>;

    async fn delete_api_token(&self, account: AccountId, id: ApiTokenId) -> Result<()>;

    // Monitors.

    /// Stores a monitor under a new id; `monitor.id` is ignored. A heartbeat
    /// monitor passes the hash of its ping token.
    async fn create_monitor(
        &self,
        account: AccountId,
        monitor: &Monitor,
        ping_token: Option<&TokenHash>,
        now: Timestamp,
    ) -> Result<MonitorRecord>;

    async fn monitor(&self, account: AccountId, id: MonitorId) -> Result<MonitorRecord>;

    async fn monitors(&self, account: AccountId) -> Result<Vec<MonitorRecord>>;

    /// For [`Limits::allow_new`](uptimefish_core::Limits::allow_new).
    async fn count_monitors(&self, account: AccountId) -> Result<u32>;

    /// Replaces the monitor with id `monitor.id`. Keeps its ping token. A
    /// change between a heartbeat and an active check also starts its saved
    /// state over ([`MonitorState::start_over`], with the new paused
    /// setting) and clears its last ping, in the same transaction; the
    /// state is worked out from the one saved when the change commits, so
    /// an outage the engine opened meanwhile stays open.
    async fn update_monitor(
        &self,
        account: AccountId,
        monitor: &Monitor,
        now: Timestamp,
    ) -> Result<MonitorRecord>;

    /// Also deletes its results, rollups, state, incidents, channel links,
    /// tags, maintenance-window entries and status-page entries. On SQLite
    /// its results go first, a few at a time, so other writes get their
    /// turn: cut short, that leaves the monitor without its older results.
    async fn delete_monitor(&self, account: AccountId, id: MonitorId) -> Result<()>;

    /// Sets or clears the hash of the monitor's heartbeat ping token.
    async fn set_ping_token(
        &self,
        account: AccountId,
        id: MonitorId,
        token: Option<&TokenHash>,
        now: Timestamp,
    ) -> Result<()>;

    /// The monitor a heartbeat ping with this token is for.
    async fn monitor_by_ping_token(&self, token: &TokenHash) -> Result<Option<MonitorRecord>>;

    /// Records a heartbeat ping. `NotFound` if the monitor is gone.
    async fn record_ping(&self, id: MonitorId, at: Timestamp) -> Result<()>;

    /// Every monitor that is not paused, across all accounts, for the engine.
    async fn active_monitors(&self) -> Result<Vec<MonitorRecord>>;

    /// One of [`Storage::active_monitors`], or `None` if it is paused or
    /// gone.
    async fn active_monitor(&self, id: MonitorId) -> Result<Option<MonitorRecord>>;

    /// [`Storage::active_monitors`], each with its saved state if it has
    /// one, read together so the settings and the state are from the same
    /// moment, for the engine at startup.
    async fn active_monitors_with_states(
        &self,
    ) -> Result<Vec<(MonitorRecord, Option<MonitorState>)>>;

    /// [`create_monitor`](Self::create_monitor), running from `location`:
    /// one of the account's agents, or `None` for the server's own nodes.
    /// The monitor is stored with its location in one write, so it never
    /// exists without it. `NotFound`, storing nothing, if the agent is not
    /// in `account`.
    async fn create_monitor_at(
        &self,
        account: AccountId,
        monitor: &Monitor,
        ping_token: Option<&TokenHash>,
        location: Option<LocationId>,
        now: Timestamp,
    ) -> Result<MonitorRecord>;

    /// Moves a monitor to one of the account's agents, or back to the
    /// server's own nodes with `None`. `NotFound`, changing nothing, if the
    /// monitor or the agent is not in `account`.
    async fn set_monitor_location(
        &self,
        account: AccountId,
        id: MonitorId,
        location: Option<LocationId>,
        now: Timestamp,
    ) -> Result<MonitorRecord>;

    // Push agents. See the `agent` module.

    /// `Invalid` if the name is empty or too long.
    async fn create_agent(&self, account: AccountId, name: &str, now: Timestamp) -> Result<Agent>;

    async fn agent(&self, account: AccountId, id: LocationId) -> Result<Agent>;

    async fn agents(&self, account: AccountId) -> Result<Vec<Agent>>;

    /// For [`Limits::allow_new_agent`](uptimefish_core::Limits::allow_new_agent).
    async fn count_agents(&self, account: AccountId) -> Result<u32>;

    /// Also deletes its tokens and remembered batch ids; its results stay
    /// with their monitors. `Conflict(InUse)`, changing nothing, while a
    /// monitor is assigned to it.
    async fn delete_agent(&self, account: AccountId, id: LocationId) -> Result<()>;

    /// Stores a new token for the agent. `Conflict(TooManyTokens)`, storing
    /// nothing, if it already has
    /// [`MAX_ACTIVE_AGENT_TOKENS`](crate::MAX_ACTIVE_AGENT_TOKENS) that are
    /// not revoked; `Conflict(Token)` if the hash is in use. Concurrent
    /// calls cannot both pass the check.
    async fn create_agent_token(
        &self,
        account: AccountId,
        agent: LocationId,
        token: &TokenHash,
        now: Timestamp,
    ) -> Result<AgentToken>;

    /// The agent's tokens, revoked or not, oldest first.
    async fn agent_tokens(&self, account: AccountId, agent: LocationId) -> Result<Vec<AgentToken>>;

    /// Stops a token working at once. Revoking it again keeps the first
    /// time.
    async fn revoke_agent_token(
        &self,
        account: AccountId,
        agent: LocationId,
        id: AgentTokenId,
        now: Timestamp,
    ) -> Result<()>;

    /// The token with this hash, if it is not revoked, and its agent.
    async fn agent_by_token(&self, token: &TokenHash) -> Result<Option<(AgentToken, Agent)>>;

    /// Records an authenticated call from the agent with `token` at `now`.
    /// Times never move back. `NotFound` if the agent is gone.
    async fn touch_agent(
        &self,
        agent: LocationId,
        token: AgentTokenId,
        now: Timestamp,
    ) -> Result<()>;

    /// The monitors assigned to the agent, paused or not, by id.
    async fn agent_monitors(
        &self,
        account: AccountId,
        agent: LocationId,
    ) -> Result<Vec<MonitorRecord>>;

    /// Whether the agent's batch id is remembered: sent, handled and not
    /// yet pruned.
    async fn agent_batch_seen(&self, agent: LocationId, batch_id: &str) -> Result<bool>;

    /// Remembers a batch id the agent sent. `true` if it is new, `false` if
    /// the agent sent it before and it has not been pruned.
    async fn record_agent_batch(
        &self,
        agent: LocationId,
        batch_id: &str,
        now: Timestamp,
    ) -> Result<bool>;

    /// Forgets batch ids received before `before`.
    async fn prune_agent_batches(&self, before: Timestamp) -> Result<u64>;

    /// Every agent, across accounts, with its shortest active monitor
    /// interval, for the engine.
    async fn agent_liveness(&self) -> Result<Vec<AgentLiveness>>;

    /// Marks the agent offline or online again, unless it is already marked
    /// so. Returns `true` only to the call that changed it, so of several
    /// engines one acts on each change.
    ///
    /// An offline mark is written only while the agent's last contact is
    /// still exactly the one the caller read, so a decision made from a
    /// stale read is not written once the agent has called again, and an
    /// agent never seen is never marked offline. See [`AgentMark`].
    async fn set_agent_offline(&self, agent: LocationId, mark: AgentMark) -> Result<bool>;

    // Check results and aggregates. See the `results` module for how rollups
    // work.

    /// Appends results and updates the hourly rollups, in one transaction.
    /// Results for monitors that no longer exist are dropped.
    async fn append_results(&self, results: &[CheckResult]) -> Result<()>;

    /// Like [`append_results`](Self::append_results), for checks run during
    /// a maintenance window: they are stored flagged, and the rollups count
    /// them as maintenance checks, so no uptime figure includes them.
    async fn append_maintenance_results(&self, results: &[CheckResult]) -> Result<()>;

    /// Like [`append_results`](Self::append_results), for checks someone
    /// asked for soon after another: they are stored flagged, and the
    /// rollups count them apart, so asking often changes no uptime figure.
    async fn append_extra_results(&self, results: &[CheckResult]) -> Result<()>;

    /// When the newest stored result for the monitor started, from any
    /// location, or `None` without results. For the engine, which keeps an
    /// agent's late results from overriding newer ones across restarts.
    async fn newest_result_at(&self, monitor: MonitorId) -> Result<Option<Timestamp>>;

    /// Raw results in `range`, newest first.
    async fn results(
        &self,
        account: AccountId,
        monitor: MonitorId,
        range: TimeRange,
        page: Page,
    ) -> Result<Vec<CheckResult>>;

    /// The failed results in `range`, newest first: [`results`](Self::results)
    /// without the up ones, maintenance results included. See
    /// [`crate::results`] for how it finds them.
    async fn failed_results(
        &self,
        account: AccountId,
        monitor: MonitorId,
        range: TimeRange,
        page: Page,
    ) -> Result<Vec<CheckResult>>;

    /// Checks and up checks in `range`. Exact while raw results for the
    /// partial hours at either end are kept; see [`crate::results`] for what
    /// happens once they are pruned.
    async fn uptime(
        &self,
        account: AccountId,
        monitor: MonitorId,
        range: TimeRange,
    ) -> Result<Uptime>;

    /// Buckets of `width` aligned to multiples of `width` since the epoch,
    /// oldest first, leaving out empty buckets. Only checks inside `range`
    /// count, so the first and last buckets may cover part of their width.
    async fn series(
        &self,
        account: AccountId,
        monitor: MonitorId,
        range: TimeRange,
        width: Duration,
    ) -> Result<Vec<Bucket>>;

    /// One entry per UTC day for the `days` days ending with today, oldest
    /// first, including days without checks.
    async fn daily_uptime(
        &self,
        account: AccountId,
        monitor: MonitorId,
        days: u32,
        now: Timestamp,
    ) -> Result<Vec<DayUptime>>;

    /// Deletes raw results that started before `before`, on SQLite about an
    /// hour of them per transaction. Rollups are kept, and [`uptime`](Self::uptime) and [`series`](Self::series) read hours
    /// before the highest cutoff so far from them.
    async fn prune_results(&self, before: Timestamp) -> Result<u64>;

    /// Deletes rollups for hours that started before `before`. On Postgres
    /// it skips a rollup another transaction is writing, rather than wait
    /// for it, so a later run deletes that one.
    async fn prune_rollups(&self, before: Timestamp) -> Result<u64>;

    // Monitor state.

    /// Saves the state machine's state after a result.
    async fn save_state(&self, monitor: MonitorId, state: &MonitorState) -> Result<()>;

    /// Appends one result, updating its hourly rollup, and saves the state
    /// it led to for the result's monitor, in one transaction: if either
    /// write fails, neither happens. `NotFound` if the monitor is gone, and
    /// then nothing is written. The engine uses this for every result that
    /// changes the state without opening or resolving an incident, so a
    /// stored result is never missing from the saved state.
    async fn record_observation(&self, result: &CheckResult, state: &MonitorState) -> Result<()>;

    /// Every saved state, for the engine at startup.
    async fn states(&self) -> Result<Vec<(MonitorId, MonitorState)>>;

    /// Saved states of the account's monitors, for the dashboard.
    async fn account_states(&self, account: AccountId) -> Result<Vec<(MonitorId, MonitorState)>>;

    /// One of [`Storage::account_states`], or `None` if nothing is saved for
    /// the monitor or it is not the account's.
    async fn monitor_state(
        &self,
        account: AccountId,
        monitor: MonitorId,
    ) -> Result<Option<MonitorState>>;

    // Incidents.

    /// Opens an incident and saves the state that opened it, in one
    /// transaction. `Conflict(OpenIncident)` if one is already open, and
    /// then the state is not saved either.
    ///
    /// With `outbox`, the same transaction also writes the down alert the
    /// incident owes to the alert outbox, and returns its id: either both
    /// commit or neither does.
    async fn open_incident(
        &self,
        incident: &Incident,
        state: &MonitorState,
        outbox: Option<&NewOutbox>,
    ) -> Result<(IncidentRecord, Option<OutboxId>)>;

    /// Resolves the monitor's open incident at `at` and saves `state`, in one
    /// transaction. The state is saved even when no incident is open, and
    /// then the record is `None`.
    ///
    /// With `outbox`, the same transaction also writes the recovery alert to
    /// the alert outbox and returns its id, but only when it resolved an
    /// incident. With none open, no row is written and the id is `None`:
    /// whatever resolved the incident, such as an earlier call of this one
    /// that committed but whose reply was lost, owns its recovery, and a
    /// second row could announce it twice.
    async fn resolve_incident(
        &self,
        monitor: MonitorId,
        at: Timestamp,
        state: &MonitorState,
        outbox: Option<&NewOutbox>,
    ) -> Result<(Option<IncidentRecord>, Option<OutboxId>)>;

    // An agent's results. The API checks that a monitor runs from the agent
    // before it takes the agent's results, but the monitor can move before
    // the engine writes them. So each of these writes checks it again, in
    // its own transaction, and commits only while the monitor still runs
    // from that agent; a move waits for it. Otherwise it writes nothing and
    // fails with `Conflict(NotAssigned)`.

    /// One result of the agent at `result.location`, like
    /// [`append_results`](Self::append_results), or
    /// [`append_maintenance_results`](Self::append_maintenance_results) if
    /// `maintenance`. Skipped if the monitor is gone.
    async fn append_agent_result(&self, result: &CheckResult, maintenance: bool) -> Result<()>;

    /// [`record_observation`](Self::record_observation) for a result of the
    /// agent at `result.location`.
    async fn record_agent_observation(
        &self,
        result: &CheckResult,
        state: &MonitorState,
    ) -> Result<()>;

    /// [`open_incident`](Self::open_incident) for a result of `agent`.
    /// `NotFound` if the monitor is gone.
    async fn open_agent_incident(
        &self,
        agent: LocationId,
        incident: &Incident,
        state: &MonitorState,
        outbox: Option<&NewOutbox>,
    ) -> Result<(IncidentRecord, Option<OutboxId>)>;

    /// [`resolve_incident`](Self::resolve_incident) for a result of
    /// `agent`. `NotFound` if the monitor is gone.
    async fn resolve_agent_incident(
        &self,
        agent: LocationId,
        monitor: MonitorId,
        at: Timestamp,
        state: &MonitorState,
        outbox: Option<&NewOutbox>,
    ) -> Result<(Option<IncidentRecord>, Option<OutboxId>)>;

    async fn open_incident_for(
        &self,
        account: AccountId,
        monitor: MonitorId,
    ) -> Result<Option<IncidentRecord>>;

    async fn incident(&self, account: AccountId, id: IncidentId) -> Result<IncidentRecord>;

    /// The account's incidents, newest first.
    async fn incidents(&self, account: AccountId, page: Page) -> Result<Vec<IncidentRecord>>;

    /// The account's incidents that `filter` selects, newest first. A filter
    /// on another account's monitor selects nothing. `Invalid` if the text
    /// is over 200 bytes or holds a NUL.
    ///
    /// A monitor has at most one unresolved incident, so with `open` set to
    /// `Some(true)` a page of [`u32::MAX`] is every ongoing outage of the
    /// account, one per monitor that is down, in one statement.
    async fn filtered_incidents(
        &self,
        account: AccountId,
        filter: &IncidentFilter,
        page: Page,
    ) -> Result<Vec<IncidentRecord>>;

    /// How many incidents `filter` selects, unresolved and resolved. Its
    /// `open` is ignored, so one call has the figures for either choice.
    async fn incident_counts(
        &self,
        account: AccountId,
        filter: &IncidentFilter,
    ) -> Result<IncidentCounts>;

    /// One monitor's incidents, newest first.
    async fn monitor_incidents(
        &self,
        account: AccountId,
        monitor: MonitorId,
        page: Page,
    ) -> Result<Vec<IncidentRecord>>;

    /// Up to `limit` incidents of these monitors that are open or started at
    /// or after `since`, open ones first, then newest first, each with its
    /// notes, oldest first. Monitors of other accounts are ignored.
    async fn recent_incidents(
        &self,
        account: AccountId,
        monitors: &[MonitorId],
        since: Timestamp,
        limit: u32,
    ) -> Result<Vec<(IncidentRecord, Vec<IncidentNote>)>>;

    async fn add_incident_note(
        &self,
        account: AccountId,
        incident: IncidentId,
        at: Timestamp,
        body: &str,
    ) -> Result<IncidentNote>;

    /// Notes on an incident, oldest first.
    async fn incident_notes(
        &self,
        account: AccountId,
        incident: IncidentId,
    ) -> Result<Vec<IncidentNote>>;

    async fn delete_incident_note(&self, account: AccountId, id: NoteId) -> Result<()>;

    // The alert outbox (see `OutboxEntry`). Rows are written by the
    // incident writers above.
    //
    // Every `ClaimToken` given here, as an engine's raise token
    // (`NewOutbox::claim`) or as a claim's token, must be freshly generated,
    // as by `ClaimToken::random`, for that one raising engine or that one
    // claim. A token is never reused across raises and claims, nor between
    // two claims; the only reuse supported is a claim's retry with its own
    // token, described at `claim_outbox`. The store refuses some reuse it
    // can see, but not all of it: what any other reuse does is unspecified.

    /// Takes over unsent alerts for `owner`, a server process, whose engine
    /// runs under the lease `epoch` (`None` without one), as the claim
    /// `token`, in one transaction:
    ///
    /// - Unsent rows created more than
    ///   [`OUTBOX_REPLAY_WINDOW`](crate::OUTBOX_REPLAY_WINDOW) before `now`
    ///   that another process owns are marked expired, and returned in
    ///   [`OutboxClaim::expired`]. Their holders can no longer pass the
    ///   fence or mark them sent, so an alert reported expired is never
    ///   also sent.
    /// - Up to `limit` unsent rows within the window, oldest first, become
    ///   `owner`'s under `token`, unless `owner` already owns them (its
    ///   older engine may still be sending them) or their owner runs under
    ///   a higher epoch. A `None` epoch on either side may take a row.
    ///   [`OUTBOX_CLAIM_PAGE`](crate::OUTBOX_CLAIM_PAGE) is the usual
    ///   `limit`.
    /// - Of the rows it could take, a down alert whose incident is
    ///   resolved is never taken: it is marked superseded and sent, and
    ///   returned in [`OutboxClaim::superseded`]. Its recovery covers it,
    ///   sent or not, and sent now, the down could follow that recovery.
    ///   Its holder can no longer pass the fence. The incident is read in
    ///   the statement that picks the rows to take, so no down is taken
    ///   after the claim has seen its incident resolved; it does not count
    ///   against `limit`.
    /// - [`OutboxClaim::more_pending`] says whether rows remain that the
    ///   claim could have taken or expired. While it is set, the caller
    ///   must keep claiming on an interval, with a new token each time: on
    ///   Postgres, a row another transaction holds, such as a concurrent
    ///   claim's or its owner's fence, is skipped rather than waited for,
    ///   so a claim can return a short or empty page with rows still due.
    ///
    /// `token` must be new for each claim, and is reused only to retry the
    /// same claim after an error that left its outcome unknown, such as a
    /// connection lost during the commit. A claim retried with its token by
    /// the same `owner` and `epoch` changes nothing and returns the rows it
    /// still holds again, with the expiries it reported, so a claim that
    /// committed is never lost to a retry, even one that overlaps the
    /// first attempt while it commits. A token used before by another
    /// owner or epoch, or an engine's ([`NewOutbox::claim`]), is refused
    /// with [`ConflictKind::ClaimToken`](crate::ConflictKind::ClaimToken)
    /// and changes nothing: a job under a new epoch never shares a token
    /// with one under the old, and no caller gets another's claim.
    async fn claim_outbox(
        &self,
        owner: &SenderId,
        epoch: Option<u64>,
        token: &ClaimToken,
        now: Timestamp,
        limit: u32,
    ) -> Result<OutboxClaim>;

    /// Checks before a delivery attempt that the row is still held under
    /// `token` by `owner`, and is neither sent nor expired, and notes the
    /// time. `false` when it is not: a later claim took it over (even one
    /// by the same process), it was sent or expired, or its monitor was
    /// deleted. Then the attempt should not be made.
    async fn fence_outbox(
        &self,
        id: OutboxId,
        owner: &SenderId,
        token: &ClaimToken,
        now: Timestamp,
    ) -> Result<bool>;

    /// Marks the row sent, once every channel and subscriber has a final
    /// outcome. `false`, changing nothing, unless it passes the fence
    /// ([`fence_outbox`](Self::fence_outbox)).
    async fn outbox_sent(
        &self,
        id: OutboxId,
        owner: &SenderId,
        token: &ClaimToken,
        now: Timestamp,
    ) -> Result<bool>;

    /// Recipients already delivered or denied by the standby quota, for replay to skip.
    async fn outbox_progress(&self, id: OutboxId) -> Result<OutboxProgress>;

    /// A monitor's outbox rows, newest first.
    async fn monitor_outbox(&self, monitor: MonitorId, page: Page) -> Result<Vec<OutboxEntry>>;

    /// Deletes outbox rows created before `before`, counting those never
    /// sent. Delivery log entries for them stay, without the link. A claim
    /// made before `before` is forgotten with the last unsent row it holds,
    /// so its retry is replayed for as long as it has rows to return.
    async fn prune_outbox(&self, before: Timestamp) -> Result<OutboxPruned>;

    // Notification channels.

    async fn create_channel(
        &self,
        account: AccountId,
        channel: &ChannelInput,
        now: Timestamp,
    ) -> Result<Channel>;

    async fn channel(&self, account: AccountId, id: ChannelId) -> Result<Channel>;

    async fn channels(&self, account: AccountId) -> Result<Vec<Channel>>;

    async fn update_channel(
        &self,
        account: AccountId,
        id: ChannelId,
        channel: &ChannelInput,
        now: Timestamp,
    ) -> Result<Channel>;

    async fn delete_channel(&self, account: AccountId, id: ChannelId) -> Result<()>;

    /// Replaces the set of channels that alert for a monitor. `NotFound`,
    /// changing nothing, if the monitor or any channel is not in `account`.
    async fn set_monitor_channels(
        &self,
        account: AccountId,
        monitor: MonitorId,
        channels: &[ChannelId],
    ) -> Result<()>;

    /// Adds a channel to those that alert for a monitor, keeping the others,
    /// also those added at the same time. Returns whether it was not among
    /// them yet. `NotFound`, changing nothing, if the monitor or the channel
    /// is not in `account`.
    async fn add_monitor_channel(
        &self,
        account: AccountId,
        monitor: MonitorId,
        channel: ChannelId,
    ) -> Result<bool>;

    /// The channels that alert for a monitor, enabled or not.
    async fn monitor_channels(
        &self,
        account: AccountId,
        monitor: MonitorId,
    ) -> Result<Vec<Channel>>;

    /// Every (monitor, channel) link in the account, by monitor then
    /// channel, whether the channel is enabled or not.
    async fn channel_links(&self, account: AccountId) -> Result<Vec<(MonitorId, ChannelId)>>;

    /// Logs a delivery. `NotFound` if its channel or incident is not in its
    /// account. Idempotent on [`NewDelivery::key`]: when an entry with the
    /// key is already logged, stores nothing and returns that entry, or
    /// `Conflict` if it records a different delivery. Retry a failed write
    /// with [`record_delivery_with_retries`](crate::record_delivery_with_retries).
    async fn record_delivery(&self, delivery: &NewDelivery) -> Result<Delivery>;

    /// The account's delivery log, newest first.
    async fn deliveries(&self, account: AccountId, page: Page) -> Result<Vec<Delivery>>;

    /// Successful deliveries of `channel_kind` in the UTC calendar month
    /// containing `at`. With [`EMAIL_KIND`](crate::EMAIL_KIND), this is what
    /// [`Limits::allow_alert_email`](uptimefish_core::Limits::allow_alert_email)
    /// takes.
    async fn count_monthly_deliveries(
        &self,
        account: AccountId,
        channel_kind: &str,
        at: Timestamp,
    ) -> Result<u32>;

    /// Deletes log entries from before `before`.
    async fn prune_deliveries(&self, before: Timestamp) -> Result<u64>;

    // Status pages.

    /// `Conflict(Slug)` or `Conflict(Hostname)` if another page, in any
    /// account, has the slug or hostname.
    async fn create_status_page(
        &self,
        account: AccountId,
        page: &StatusPageInput,
        now: Timestamp,
    ) -> Result<StatusPage>;

    async fn status_page(&self, account: AccountId, id: StatusPageId) -> Result<StatusPage>;

    async fn status_pages(&self, account: AccountId) -> Result<Vec<StatusPage>>;

    async fn update_status_page(
        &self,
        account: AccountId,
        id: StatusPageId,
        page: &StatusPageInput,
        now: Timestamp,
    ) -> Result<StatusPage>;

    /// Replaces the page's settings and what it shows in one transaction,
    /// so on any error nothing changes. Fails as `update_status_page` and
    /// `set_status_page_monitors` or `set_status_page_sections` do.
    async fn replace_status_page(
        &self,
        account: AccountId,
        id: StatusPageId,
        page: &StatusPageInput,
        layout: &PageLayout,
        now: Timestamp,
    ) -> Result<StatusPage>;

    async fn delete_status_page(&self, account: AccountId, id: StatusPageId) -> Result<()>;

    /// For public requests. Returns unpublished pages too.
    async fn status_page_by_slug(&self, slug: &str) -> Result<Option<StatusPage>>;

    /// For public requests on a custom hostname, matched ignoring case.
    /// Returns unpublished pages too.
    async fn status_page_by_hostname(&self, hostname: &str) -> Result<Option<StatusPage>>;

    /// Replaces the page's monitors, in order, as one section named like
    /// the page's first section was. `NotFound`, changing nothing, if the
    /// page or any monitor is not in `account`; `Invalid` if a monitor is
    /// listed twice.
    async fn set_status_page_monitors(
        &self,
        account: AccountId,
        page: StatusPageId,
        monitors: &[StatusPageMonitor],
    ) -> Result<()>;

    /// The page's monitors, in order, across its sections.
    async fn status_page_monitors(
        &self,
        account: AccountId,
        page: StatusPageId,
    ) -> Result<Vec<StatusPageMonitor>>;

    /// The page's sections and their monitors, in order.
    async fn status_page_sections(
        &self,
        account: AccountId,
        page: StatusPageId,
    ) -> Result<Vec<StatusPageSection>>;

    /// Replaces the page's sections and their monitors, in order.
    /// `NotFound`, changing nothing, if the page or any monitor is not in
    /// `account`; `Invalid` if a monitor is listed twice, even in different
    /// sections, or there are too many.
    async fn set_status_page_sections(
        &self,
        account: AccountId,
        page: StatusPageId,
        sections: &[SectionInput],
    ) -> Result<()>;

    // Monitor groups and tags. See `MonitorGroup`.

    /// Adds a group after the account's others. `Conflict(Name)` if the
    /// account has a group with this name, ignoring case.
    async fn create_group(
        &self,
        account: AccountId,
        name: &str,
        now: Timestamp,
    ) -> Result<MonitorGroup>;

    /// The account's groups, in display order.
    async fn groups(&self, account: AccountId) -> Result<Vec<MonitorGroup>>;

    async fn rename_group(
        &self,
        account: AccountId,
        id: MonitorGroupId,
        name: &str,
        now: Timestamp,
    ) -> Result<MonitorGroup>;

    /// Puts the listed groups first, in the order given, and the rest after
    /// them in their current order. `NotFound`, changing nothing, if any is
    /// not in `account`.
    async fn reorder_groups(
        &self,
        account: AccountId,
        order: &[MonitorGroupId],
        now: Timestamp,
    ) -> Result<()>;

    /// Its monitors become ungrouped.
    async fn delete_group(&self, account: AccountId, id: MonitorGroupId) -> Result<()>;

    /// Moves monitors into a group, or out of any with `None`. `NotFound`,
    /// changing nothing, if the group or any monitor is not in `account`.
    async fn set_monitors_group(
        &self,
        account: AccountId,
        monitors: &[MonitorId],
        group: Option<MonitorGroupId>,
        now: Timestamp,
    ) -> Result<()>;

    /// `Conflict(Name)` if the account has a tag with this name, ignoring case.
    async fn create_tag(&self, account: AccountId, name: &str, now: Timestamp) -> Result<Tag>;

    /// The account's tags, by name.
    async fn tags(&self, account: AccountId) -> Result<Vec<Tag>>;

    async fn rename_tag(&self, account: AccountId, id: TagId, name: &str) -> Result<Tag>;

    /// Also removes it from every monitor.
    async fn delete_tag(&self, account: AccountId, id: TagId) -> Result<()>;

    /// Every (monitor, tag) link in the account, by monitor then tag.
    async fn monitor_tags(&self, account: AccountId) -> Result<Vec<(MonitorId, TagId)>>;

    /// Replaces one monitor's tags. `NotFound`, changing nothing, if the
    /// monitor or any tag is not in `account`.
    async fn set_monitor_tags(
        &self,
        account: AccountId,
        monitor: MonitorId,
        tags: &[TagId],
    ) -> Result<()>;

    /// Adds a tag to monitors that lack it. `NotFound`, changing nothing, if
    /// the tag or any monitor is not in `account`.
    async fn tag_monitors(
        &self,
        account: AccountId,
        monitors: &[MonitorId],
        tag: TagId,
    ) -> Result<()>;

    /// Removes a tag from monitors that have it. `NotFound`, changing
    /// nothing, if the tag or any monitor is not in `account`.
    async fn untag_monitors(
        &self,
        account: AccountId,
        monitors: &[MonitorId],
        tag: TagId,
    ) -> Result<()>;

    // Bulk monitor changes.

    /// Pauses or resumes monitors and returns the ones whose flag changed.
    /// `NotFound`, changing nothing, if any monitor is not in `account`.
    async fn set_monitors_paused(
        &self,
        account: AccountId,
        monitors: &[MonitorId],
        paused: bool,
        now: Timestamp,
    ) -> Result<Vec<MonitorId>>;

    /// Deletes monitors as [`delete_monitor`](Self::delete_monitor) does.
    /// `NotFound`, changing nothing, if any monitor is not in `account`.
    async fn delete_monitors(&self, account: AccountId, monitors: &[MonitorId]) -> Result<()>;

    // Dashboard and status-page aggregates. See the `dashboard` module.

    /// Figures for every monitor in the account, by monitor id. The recent
    /// strip holds up to `recent` checks, from the last `recent` intervals.
    async fn monitor_summaries(
        &self,
        account: AccountId,
        recent: u32,
        now: Timestamp,
    ) -> Result<Vec<MonitorSummary>>;

    /// For each listed monitor, `hours` hourly buckets ending with the hour
    /// containing `now`, oldest first, including empty ones. Monitors not
    /// in `account` are left out.
    async fn hourly_buckets(
        &self,
        account: AccountId,
        monitors: &[MonitorId],
        hours: u32,
        now: Timestamp,
    ) -> Result<Vec<(MonitorId, Vec<RollupBucket>)>>;

    /// Like [`hourly_buckets`](Self::hourly_buckets), per UTC day.
    async fn daily_buckets(
        &self,
        account: AccountId,
        monitors: &[MonitorId],
        days: u32,
        now: Timestamp,
    ) -> Result<Vec<(MonitorId, Vec<RollupBucket>)>>;

    /// Monitors, groups, status pages and maintenance windows whose name or
    /// title contains `query`, ignoring ASCII case, and the latest incidents
    /// of matching monitors. Up to `limit` of each kind.
    async fn search(&self, account: AccountId, query: &str, limit: u32) -> Result<Vec<SearchHit>>;

    // Maintenance windows. See the `maintenance` module.

    /// `NotFound`, changing nothing, if any monitor is not in `account`.
    async fn create_maintenance(
        &self,
        account: AccountId,
        window: &MaintenanceInput,
        now: Timestamp,
    ) -> Result<MaintenanceWindow>;

    async fn maintenance(&self, account: AccountId, id: MaintenanceId)
    -> Result<MaintenanceWindow>;

    async fn maintenance_windows(
        &self,
        account: AccountId,
        filter: MaintenanceFilter,
        page: Page,
    ) -> Result<Vec<MaintenanceWindow>>;

    /// Replaces the window's fields and monitors. Whether subscribers were
    /// told it started is kept, unless the update reopens a window that had
    /// ended by `now`: then its start can be announced again.
    async fn update_maintenance(
        &self,
        account: AccountId,
        id: MaintenanceId,
        window: &MaintenanceInput,
        now: Timestamp,
    ) -> Result<MaintenanceWindow>;

    async fn delete_maintenance(&self, account: AccountId, id: MaintenanceId) -> Result<()>;

    /// Every window, across accounts, that has not ended at `now`, for the
    /// engine.
    async fn current_maintenance(&self, now: Timestamp) -> Result<Vec<MaintenanceWindow>>;

    /// The account's monitors that a window covers at `now` (started, not
    /// ended), however many windows there are.
    async fn monitors_in_maintenance(
        &self,
        account: AccountId,
        now: Timestamp,
    ) -> Result<Vec<MonitorId>>;

    /// Marks that subscribers were told the window started, if it still
    /// starts at `starts_at` and ends at `ends_at` and is running when the
    /// claim takes effect. Returns `true` only to the first caller, so only
    /// one engine sends the emails, and never to one that read the window
    /// before it was moved, nor once it has ended. With
    /// [`ClaimClock::Database`], "running" is judged on the database's
    /// clock once the claim holds the row, after any wait for it.
    async fn claim_maintenance_start(
        &self,
        id: MaintenanceId,
        starts_at: Timestamp,
        ends_at: Timestamp,
        clock: ClaimClock,
    ) -> Result<bool>;

    /// Windows that have not ended at `now` and cover a monitor the page
    /// lists, soonest first, each with only the page's monitors.
    async fn status_page_maintenance(
        &self,
        account: AccountId,
        page: StatusPageId,
        now: Timestamp,
    ) -> Result<Vec<MaintenanceWindow>>;

    // Status-page subscribers. See the `subscriber` module.

    /// Adds `email` as a pending subscriber with `nonce`, or reports the
    /// existing subscription unchanged. `NotFound` if the page is not in
    /// `account`; `Invalid` if the address is not plausible.
    async fn subscribe(
        &self,
        account: AccountId,
        page: StatusPageId,
        email: &str,
        nonce: &[u8],
        now: Timestamp,
    ) -> Result<Subscription>;

    /// Claims the next confirmation email for an unconfirmed subscriber,
    /// unless one was sent less than `cooldown` before the claim's time:
    /// records that time as the send time and returns it, or `None`,
    /// changing nothing, if the subscriber is gone, confirmed or was sent
    /// one within `cooldown`. Of several concurrent claims, only one wins.
    ///
    /// With [`ClaimClock::Database`], the time is the database's clock once
    /// the claim holds the subscriber's row, after any wait for it, and the
    /// cooldown is compared with that same reading, so a wait cannot
    /// shorten the cooldown.
    async fn claim_confirmation(
        &self,
        id: SubscriberId,
        clock: ClaimClock,
        cooldown: Duration,
    ) -> Result<Option<Timestamp>>;

    /// Undoes a claim that stored `claimed_at` and whose email failed,
    /// putting `previous` back, unless another claim has replaced it since.
    async fn unclaim_confirmation(
        &self,
        id: SubscriberId,
        claimed_at: Timestamp,
        previous: Option<Timestamp>,
    ) -> Result<()>;

    /// For signed links: the subscriber with this id, in any account.
    async fn subscriber(&self, id: SubscriberId) -> Result<Option<Subscriber>>;

    /// Confirms a subscriber, keeping the first confirmation time.
    async fn confirm_subscriber(&self, id: SubscriberId, at: Timestamp) -> Result<Subscriber>;

    /// Unsubscribes. Returns whether a subscriber was deleted.
    async fn delete_subscriber(&self, id: SubscriberId) -> Result<bool>;

    /// A page's subscribers, newest first.
    async fn page_subscribers(
        &self,
        account: AccountId,
        page: StatusPageId,
        paging: Page,
    ) -> Result<Vec<Subscriber>>;

    /// The account's confirmed subscribers across all its pages, for
    /// [`Limits::allow_new_subscriber`](uptimefish_core::Limits::allow_new_subscriber).
    async fn count_subscribers(&self, account: AccountId) -> Result<u32>;

    /// Removes one subscriber from a page of the account.
    async fn remove_page_subscriber(
        &self,
        account: AccountId,
        page: StatusPageId,
        id: SubscriberId,
    ) -> Result<()>;

    /// Confirmed subscribers of published pages with subscriptions on that
    /// list the monitor, for the engine.
    async fn monitor_subscribers(&self, monitor: MonitorId) -> Result<Vec<SubscriberTarget>>;

    /// Confirmed subscribers of published pages with subscriptions on that
    /// list a monitor the window covers, once per page, for the engine.
    async fn maintenance_subscribers(&self, id: MaintenanceId) -> Result<Vec<SubscriberTarget>>;

    /// Deletes subscribers never confirmed whose last confirmation email,
    /// or else their subscription, came before `before`, so a link just
    /// sent stays usable.
    async fn prune_unconfirmed_subscribers(&self, before: Timestamp) -> Result<u64>;

    // Server secrets.

    /// The installation's secret named `name`, storing `candidate` as it if
    /// there is none yet. Concurrent callers all get the same value.
    async fn server_secret(&self, name: &str, candidate: &[u8]) -> Result<Vec<u8>>;

    // Settings.

    async fn setting(&self, account: AccountId, key: &str) -> Result<Option<Value>>;

    /// All of the account's settings, by key.
    async fn settings(&self, account: AccountId) -> Result<Vec<(String, Value)>>;

    async fn set_setting(&self, account: AccountId, key: &str, value: &Value) -> Result<()>;

    /// Returns whether the setting existed.
    async fn delete_setting(&self, account: AccountId, key: &str) -> Result<bool>;

    /// The setting `key` (the theme pack), and whether a published status
    /// page of the account shows the account's theme (`use_theme` on),
    /// read in one statement so the two agree: a theme only the dashboard
    /// ever used is never reported as shown.
    async fn setting_and_theme_shown(
        &self,
        account: AccountId,
        key: &str,
    ) -> Result<(Option<Value>, bool)>;
}
