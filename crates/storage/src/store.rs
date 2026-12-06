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
use uptimeworker_core::{CheckResult, Incident, Monitor, MonitorId, MonitorState, Timestamp};

use crate::account::{Account, ApiToken, NewApiToken, NewUser, Session, User, UserUpdate};
use crate::channel::{Channel, ChannelInput, Delivery, NewDelivery};
use crate::error::Result;
use crate::id::{
    AccountId, ApiTokenId, ChannelId, IncidentId, NoteId, SessionId, StatusPageId, UserId,
};
use crate::incident::{IncidentNote, IncidentRecord};
use crate::monitor::MonitorRecord;
use crate::results::{Bucket, DayUptime, Page, TimeRange, Uptime};
use crate::secret::TokenHash;
use crate::status_page::{StatusPage, StatusPageInput, StatusPageMonitor};

/// Everything the API, web UI and engine store. Object safe: share it as
/// `Arc<dyn Storage>`.
#[async_trait]
pub trait Storage: Send + Sync + 'static {
    // Accounts.

    async fn create_account(&self, name: &str, now: Timestamp) -> Result<Account>;

    async fn account(&self, id: AccountId) -> Result<Account>;

    /// The oldest account, creating one named
    /// [`DEFAULT_ACCOUNT_NAME`](crate::DEFAULT_ACCOUNT_NAME) if there is none.
    /// Self-hosted mode calls this at startup. Not safe to race with itself on
    /// Postgres; call it once, before serving requests.
    async fn ensure_default_account(&self, now: Timestamp) -> Result<Account>;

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

    /// For [`Limits::allow_new`](uptimeworker_core::Limits::allow_new).
    async fn count_monitors(&self, account: AccountId) -> Result<u32>;

    /// Replaces the monitor with id `monitor.id`. Keeps its ping token.
    async fn update_monitor(
        &self,
        account: AccountId,
        monitor: &Monitor,
        now: Timestamp,
    ) -> Result<MonitorRecord>;

    /// Also deletes its results, rollups, state, incidents, channel links and
    /// status-page entries.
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

    // Check results and aggregates. See the `results` module for how rollups
    // work.

    /// Appends results and updates the hourly rollups, in one transaction.
    /// Results for monitors that no longer exist are dropped.
    async fn append_results(&self, results: &[CheckResult]) -> Result<()>;

    /// Raw results in `range`, newest first.
    async fn results(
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

    /// Deletes raw results that started before `before`. Rollups are kept,
    /// and [`uptime`](Self::uptime) and [`series`](Self::series) read hours
    /// before the highest cutoff so far from them.
    async fn prune_results(&self, before: Timestamp) -> Result<u64>;

    /// Deletes rollups for hours that started before `before`.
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

    // Incidents.

    /// Opens an incident and saves the state that opened it, in one
    /// transaction. `Conflict(OpenIncident)` if one is already open, and
    /// then the state is not saved either.
    async fn open_incident(
        &self,
        incident: &Incident,
        state: &MonitorState,
    ) -> Result<IncidentRecord>;

    /// Resolves the monitor's open incident at `at` and saves `state`, in one
    /// transaction. The state is saved even when no incident is open, and
    /// then the result is `None`.
    async fn resolve_incident(
        &self,
        monitor: MonitorId,
        at: Timestamp,
        state: &MonitorState,
    ) -> Result<Option<IncidentRecord>>;

    async fn open_incident_for(
        &self,
        account: AccountId,
        monitor: MonitorId,
    ) -> Result<Option<IncidentRecord>>;

    async fn incident(&self, account: AccountId, id: IncidentId) -> Result<IncidentRecord>;

    /// The account's incidents, newest first.
    async fn incidents(&self, account: AccountId, page: Page) -> Result<Vec<IncidentRecord>>;

    /// One monitor's incidents, newest first.
    async fn monitor_incidents(
        &self,
        account: AccountId,
        monitor: MonitorId,
        page: Page,
    ) -> Result<Vec<IncidentRecord>>;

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

    /// The channels that alert for a monitor, enabled or not.
    async fn monitor_channels(
        &self,
        account: AccountId,
        monitor: MonitorId,
    ) -> Result<Vec<Channel>>;

    /// Logs a delivery. `NotFound` if its channel or incident is not in its
    /// account.
    async fn record_delivery(&self, delivery: &NewDelivery) -> Result<Delivery>;

    /// The account's delivery log, newest first.
    async fn deliveries(&self, account: AccountId, page: Page) -> Result<Vec<Delivery>>;

    /// Successful deliveries of `channel_kind` in the UTC calendar month
    /// containing `at`. With [`EMAIL_KIND`](crate::EMAIL_KIND), this is what
    /// [`Limits::allow_alert_email`](uptimeworker_core::Limits::allow_alert_email)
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

    async fn delete_status_page(&self, account: AccountId, id: StatusPageId) -> Result<()>;

    /// For public requests. Returns unpublished pages too.
    async fn status_page_by_slug(&self, slug: &str) -> Result<Option<StatusPage>>;

    /// For public requests on a custom hostname, matched ignoring case.
    /// Returns unpublished pages too.
    async fn status_page_by_hostname(&self, hostname: &str) -> Result<Option<StatusPage>>;

    /// Replaces the page's monitors, in order. `NotFound`, changing nothing,
    /// if the page or any monitor is not in `account`; `Invalid` if a
    /// monitor is listed twice.
    async fn set_status_page_monitors(
        &self,
        account: AccountId,
        page: StatusPageId,
        monitors: &[StatusPageMonitor],
    ) -> Result<()>;

    /// The page's monitors, in order.
    async fn status_page_monitors(
        &self,
        account: AccountId,
        page: StatusPageId,
    ) -> Result<Vec<StatusPageMonitor>>;

    // Settings.

    async fn setting(&self, account: AccountId, key: &str) -> Result<Option<Value>>;

    /// All of the account's settings, by key.
    async fn settings(&self, account: AccountId) -> Result<Vec<(String, Value)>>;

    async fn set_setting(&self, account: AccountId, key: &str, value: &Value) -> Result<()>;

    /// Returns whether the setting existed.
    async fn delete_setting(&self, account: AccountId, key: &str) -> Result<bool>;
}
