//! The storage behaviour suite. Every test runs against SQLite, and against
//! Postgres when `UPTIMEFISH_TEST_POSTGRES_URL` is set.

mod harness;

mod accounts;
mod agents;
mod channels;
mod dashboard;
mod incidents;
mod isolation;
mod labels;
mod maintenance;
mod migrations;
mod monitors;
mod observations;
mod outbox;
mod pages;
mod races;
mod results;
mod sections;
mod settings;
mod subscribers;
