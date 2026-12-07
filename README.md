# UptimeWorker

[![CI](https://github.com/esaueng/uptimeworker/actions/workflows/ci.yml/badge.svg)](https://github.com/esaueng/uptimeworker/actions/workflows/ci.yml)
[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

An uptime monitoring service written in Rust. It runs as a single binary with
SQLite for self-hosting, or with Postgres behind a hosted platform. The
dashboard and public status pages are served by the same binary, with no
JavaScript build step and nothing else to run.

> UptimeWorker is young and has no tagged release yet. Expect breaking
> changes to the configuration, the API and the database schema until 1.0.

## Features

- **Checks:** HTTP(S) status, keyword, JSON field, TCP port, DNS record,
  TLS certificate expiry and heartbeat (push) monitors. An address policy
  decides whether checks may reach private networks.
- **Incidents:** a monitor goes down only after a configurable number of
  consecutive failures, and incidents keep their outage durations.
- **Alerts:** email (SMTP), Slack, Discord, Telegram, Microsoft Teams,
  Pushover, ntfy and signed webhooks ([payload format](crates/notify/README.md)).
- **Organisation:** monitor groups, tags and maintenance windows.
- **Status pages:** public pages with uptime history, and email
  subscriptions for visitors.
- **Accounts:** owner, admin and viewer roles, browser sessions, and API
  tokens that can be limited to read-only.
- **REST API:** everything the dashboard does, under `/api/v1`
  ([reference](crates/api/API.md)).
- **Operations:** one binary or a distroless container image for amd64 and
  arm64, a hardened systemd unit, `/healthz` and `/readyz`, and structured
  logs in text or JSON.

## Quick start

From source, with the Rust toolchain installed:

```sh
cargo run -p uptimeworker-server -- serve
```

Or with Docker, building the image from this repository:

```sh
docker buildx build -f deploy/Dockerfile -t uptimeworker .
docker run --rm -p 127.0.0.1:8080:8080 -v uptimeworker:/var/lib/uptimeworker uptimeworker
```

Open <http://localhost:8080> and create the owner account. Until that
account exists, anyone who can reach the server can claim it, so keep it on
loopback until setup is done.

With no config file the server listens on `0.0.0.0:8080`, keeps its data in
`./uptimeworker.db` (or the `/var/lib/uptimeworker` volume in the image) and
may check any address, private ones included. You can also create the owner
from the command line:

```sh
UPTIMEWORKER_PASSWORD='a long password' \
  cargo run -p uptimeworker-server -- create-user --email you@example.com --role owner
```

## Running it in production

[deploy/README.md](deploy/README.md) covers Docker, Docker Compose with SQLite
or Postgres, systemd, every configuration key, reverse proxies, backups,
upgrades and health checks.

The binary is `uptimeworker`. Its subcommands are `serve` (the default),
`migrate`, `create-user`, `check-config` and `version`. Settings come from a
TOML file (`--config` or `UPTIMEWORKER_CONFIG`) and
`UPTIMEWORKER_<SECTION>_<KEY>` environment variables; `check-config` prints
the effective settings with secrets hidden. `GET /healthz` answers while the
process runs, and `GET /readyz` also checks the database and the engine.

Each release on the [releases page](https://github.com/esaueng/uptimeworker/releases)
has Linux binaries for x86_64 and aarch64, and the same version is published
as a multi-arch image at `ghcr.io/esaueng/uptimeworker`. Changes are listed
in [CHANGELOG.md](CHANGELOG.md).

## Documentation

| Document | What it covers |
| --- | --- |
| [deploy/README.md](deploy/README.md) | Installing, configuring and operating the server |
| [deploy/config.example.toml](deploy/config.example.toml) | Every configuration key with its default |
| [crates/api/API.md](crates/api/API.md) | The REST API, authentication and CSRF rules |
| [crates/notify/README.md](crates/notify/README.md) | Webhook payloads and signatures |
| [CONTRIBUTING.md](CONTRIBUTING.md) | Building, testing and sending changes |
| [CHANGELOG.md](CHANGELOG.md) | Changes in each release |
| [RELEASING.md](RELEASING.md) | How a release is cut |
| [SECURITY.md](SECURITY.md) | Reporting a vulnerability |

## Repository layout

```
crates/
  core/        # monitor model, schedules, state machine, incidents
  checker/     # http, keyword, json, tcp, dns, tls, heartbeat
  notify/      # email, slack, discord, telegram, teams, pushover, ntfy, webhook
  engine/      # scheduler, state tracking, incidents and alert delivery
  storage/     # trait + sqlite and postgres backends, migrations
  api/         # axum REST API and auth
  web/         # dashboard and status page handlers, rendered by axum
    templates/ # Askama templates, checked at compile time
    assets/    # vendored htmx and uPlot, served from inside the binary
  server/      # the single binary: config, startup, shutdown, health
  bench/       # measures sustained checks per machine against a mock target
deploy/        # docker image, systemd unit, compose files, example config
```

The web UI is server-rendered Rust: Askama templates, htmx and uPlot.

## Development

The toolchain is pinned in `rust-toolchain.toml`; `rustup` installs it on
first use. Before sending a change, run what CI runs:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

To browse the dashboard with made-up data, run
`cargo run -p uptimeworker-web --example demo -- 4100` and log in at
<http://localhost:4100> as `demo@acme.test` with `demo-password`.

See [CONTRIBUTING.md](CONTRIBUTING.md) for Postgres tests, the benchmark and
the commit rules.

## Contributing

Contributions are welcome under the Apache-2.0 licence, with a DCO sign-off on
every commit and no CLA. Please read [CONTRIBUTING.md](CONTRIBUTING.md) and the
[Code of Conduct](CODE_OF_CONDUCT.md). Report security issues privately as
described in [SECURITY.md](SECURITY.md), not in public issues.

## License

Licensed under the [Apache License, Version 2.0](LICENSE). See [NOTICE](NOTICE).
