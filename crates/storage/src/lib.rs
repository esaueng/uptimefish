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
//! Both run their embedded migrations when opened. They share one SQL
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
//! Core types are stored as they are: a [`Monitor`](uptimeworker_core::Monitor)
//! with its [`Check`](uptimeworker_core::Check) as JSON, so new check types
//! need no schema change, and [`CheckResult`](uptimeworker_core::CheckResult),
//! [`MonitorState`](uptimeworker_core::MonitorState) and
//! [`Incident`](uptimeworker_core::Incident). Times are integer milliseconds
//! and ids 64-bit integers in both databases.
//!
//! Secrets never sit in the database in usable form: session, API and ping
//! tokens are stored as SHA-256 hashes ([`TokenHash`]), and passwords as PHC
//! hashes made by the API ([`PasswordHash`]). Channel configs do hold
//! secrets, so [`ChannelConfig`] never prints them.
//!
//! See [`results`] for how hourly rollups keep charts and status pages fast.

mod account;
mod calendar;
mod channel;
mod error;
mod id;
mod incident;
mod monitor;
pub mod postgres;
pub mod results;
mod secret;
mod setting;
pub mod sqlite;
mod status_page;
mod store;

pub use account::{
    Account, ApiToken, DEFAULT_ACCOUNT_NAME, MAX_NAME_BYTES, NewApiToken, NewUser, Role, Session,
    User, UserUpdate,
};
pub use calendar::month_bounds;
pub use channel::{Channel, ChannelConfig, ChannelInput, Delivery, EMAIL_KIND, NewDelivery};
pub use error::{ConflictKind, Result, StorageError};
pub use id::{
    AccountId, ApiTokenId, ChannelId, DeliveryId, IncidentId, NoteId, SessionId, StatusPageId,
    UserId,
};
pub use incident::{IncidentNote, IncidentRecord, MAX_NOTE_BYTES};
pub use monitor::MonitorRecord;
pub use postgres::PostgresStore;
pub use results::{Bucket, DayUptime, Page, TimeRange, Uptime};
pub use secret::{PasswordHash, TokenHash};
pub use setting::{MAX_KEY_BYTES, MAX_VALUE_BYTES};
pub use sqlite::SqliteStore;
pub use status_page::{
    MAX_DESCRIPTION_BYTES, MAX_PAGE_MONITORS, StatusPage, StatusPageInput, StatusPageMonitor,
    is_valid_slug, normalize_hostname,
};
pub use store::Storage;
