# Changelog

Notable changes to UptimeWorker, newest first. Versions follow
[Semantic Versioning](https://semver.org/). Before 1.0, a minor version
(0.x.0) may change the configuration, the API or the database schema in ways
that are not backwards compatible; such changes are listed under **Breaking**.

Add a line under **Unreleased** in the same pull request as each
user-visible change. [RELEASING.md](RELEASING.md) describes how a release is
cut.

## Unreleased

### Fixed

- An email whose delivery-log write was stored but whose reply was lost no
  longer counts twice toward the monthly email limit. Each delivery now has a
  unique key, and a failed log write is retried with it. The database gains a
  `deliveries.delivery_key` column through an automatic migration.

## 0.1.0 - 2026-12-07

The first public release.

### Added

- A single `uptimeworker` binary with SQLite or Postgres storage, and the
  `serve`, `migrate`, `create-user`, `check-config` and `version`
  subcommands.
- HTTP(S), keyword, JSON, TCP, DNS, TLS certificate and heartbeat monitors,
  with an address policy for private networks.
- Incidents after a configurable number of consecutive failures.
- Alerts by email, Slack, Discord, Telegram, Microsoft Teams, Pushover, ntfy
  and signed webhooks.
- Monitor groups, tags and maintenance windows.
- Public status pages with uptime history and email subscriptions.
- Owner, admin and viewer roles, sessions and read-only API tokens.
- The REST API under `/api/v1`.
- A server-rendered dashboard with light and dark themes.
- Container images for `linux/amd64` and `linux/arm64`, a hardened systemd
  unit and Docker Compose files.
