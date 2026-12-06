//! The storage behaviour suite. Every test runs against SQLite, and against
//! Postgres when `UPTIMEWORKER_TEST_POSTGRES_URL` is set.

mod harness;

mod accounts;
mod channels;
mod incidents;
mod isolation;
mod migrations;
mod monitors;
mod observations;
mod pages;
mod races;
mod results;
mod settings;
