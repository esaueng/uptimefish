//! Storage trait with SQLite and Postgres backends, and migrations.
//!
//! The API, web UI and check engine share one [`Storage`], usually as
//! `Arc<dyn Storage>`. It is an object-safe `async-trait` trait rather than an
//! enum over backends, so tests and the hosted platform can wrap or replace
//! it, and callers never name a backend. Two backends implement it:
//!
//! - [`SqliteStore`] for self-hosting: one file, WAL, foreign keys and a busy
//!   timeout. [`SqliteStore::open`] creates and migrates the file.
//! - [`PostgresStore`] for the hosted platform, over rustls.
//!   [`PostgresStore::connect`] connects and migrates.
//!
//! Both run their embedded migrations when opened, except that
//! [`PostgresStore::connect_verified`] only checks them (see [`schema`]),
//! for a server that shares another's database. They share one SQL
//! implementation: every query is written in the subset of SQL both
//! databases accept, and the two schemas differ only in column types. Queries
//! are plain `sqlx::query` calls, so building needs no database.
//!
//! # Data model
//!
//! Accounts own users, monitors, channels and status pages, and every call
//! that takes an [`AccountId`] is scoped to it (see [`Storage`]). A
//! self-hosted install has one account, made on first run by
//! [`Storage::ensure_default_account`].
//!
//! Core types are stored as they are: a [`Monitor`](uptimefish_core::Monitor)
//! with its [`Check`](uptimefish_core::Check) as JSON, so new check types
//! need no schema change, and [`CheckResult`](uptimefish_core::CheckResult),
//! [`MonitorState`](uptimefish_core::MonitorState) and
//! [`Incident`](uptimefish_core::Incident). Times are integer milliseconds
//! and ids 64-bit integers in both databases.
//!
//! Secrets never sit in the database in usable form: session, API and ping
//! tokens are stored as SHA-256 hashes ([`TokenHash`]), and passwords as PHC
//! hashes made by the API ([`PasswordHash`]). Channel configs do hold
//! secrets, so [`ChannelConfig`] never prints them.
//!
//! See [`results`] for how hourly rollups keep charts and status pages fast,
//! [`dashboard`] for the batched reads behind the monitor list and status
//! pages, and [`maintenance`] for how maintenance windows affect results.
//!
//! Push agents (see [`Agent`]) are an account's own check locations. A
//! monitor assigned to one, [`MonitorRecord::location`], runs only there.
//!
//! Opening or resolving an incident can also write a row of the alert
//! outbox, so an alert is owed exactly when its transition committed (see
//! [`OutboxEntry`]).
//!
//! Monitors can be organised in groups and tagged (see [`MonitorGroup`] and
//! [`Tag`]), and status pages list them in sections and take email
//! subscribers (see [`Subscriber`]).

mod account;
mod agent;
mod calendar;
mod channel;
mod claim;
pub mod dashboard;
mod delivery_log;
mod email_book;
mod error;
mod group;
mod id;
mod incident;
pub mod maintenance;
mod monitor;
mod outbox;
pub mod postgres;
mod reconciliation;
pub mod results;
pub mod schema;
mod secret;
mod setting;
pub mod sqlite;
mod status_page;
mod store;
mod subscriber;

pub use account::{
    Account, ApiToken, DEFAULT_ACCOUNT_NAME, MAX_NAME_BYTES, NewApiToken, NewUser, Role, Session,
    User, UserUpdate, check_email,
};
pub use agent::{Agent, AgentLiveness, AgentMark, AgentToken, MAX_ACTIVE_AGENT_TOKENS};
pub use calendar::month_bounds;
pub use channel::{
    Channel, ChannelConfig, ChannelInput, Delivery, DeliveryKey, EMAIL_KIND, NewDelivery,
};
pub use claim::ClaimClock;
pub use dashboard::{
    BarStatus, CheckStatus, MonitorSummary, RecentCheck, RollupBucket, SearchHit, SearchKind,
};
pub use delivery_log::{DELIVERY_LOG_RETRIES, record_delivery_with_retries};
pub use email_book::EmailBook;
pub use error::{ConflictKind, Result, StorageError};
pub use group::{MAX_LABELS, MonitorGroup, Tag};
pub use id::{
    AccountId, AgentTokenId, ApiTokenId, ChannelId, DeliveryId, IncidentId, MaintenanceId,
    MonitorGroupId, NoteId, OutboxId, SectionId, SessionId, StatusPageId, SubscriberId, TagId,
    UserId,
};
pub use incident::{IncidentCounts, IncidentFilter, IncidentNote, IncidentRecord, MAX_NOTE_BYTES};
pub use maintenance::{MaintenanceFilter, MaintenanceInput, MaintenanceWindow};
pub use monitor::MonitorRecord;
pub use outbox::{
    ClaimToken, ExpiredAlert, NewOutbox, OUTBOX_CLAIM_PAGE, OUTBOX_REPLAY_WINDOW, OutboxClaim,
    OutboxEntry, OutboxEvent, OutboxProgress, OutboxPruned, SenderId, SupersededAlert,
};
pub use postgres::PostgresStore;
pub use results::{Bucket, DayUptime, Page, TimeRange, Uptime};
pub use schema::{MigrationName, SchemaMismatch};
pub use secret::{PasswordHash, TokenHash};
pub use setting::{MAX_KEY_BYTES, MAX_VALUE_BYTES};
pub use sqlite::SqliteStore;
pub use status_page::{
    BarWindow, MAX_DESCRIPTION_BYTES, MAX_PAGE_MONITORS, MAX_PAGE_SECTIONS, PageLayout,
    SectionInput, StatusPage, StatusPageInput, StatusPageMonitor, StatusPageSection, is_valid_slug,
    normalize_hostname,
};
pub use store::Storage;

/// Validate the shape and ordering of journal transitions without writes.
pub fn validate_transitions(
    header: &uptimefish_spool::Header,
    records: &[uptimefish_spool::Record],
) -> Result<()> {
    reconciliation::Plan::parse(header, records).map(|_| ())
}
pub use subscriber::{Subscriber, SubscriberTarget, Subscription};

/// How long a call waits for a free connection from either store's pool
/// before it fails. SQLx's default, set explicitly so that callers that
/// bound a call of their own can allow for it.
pub const ACQUIRE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
