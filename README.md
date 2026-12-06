# UptimeWorker

An uptime monitoring service written in Rust. It runs as a single binary with
SQLite for self-hosting, or with Postgres behind a hosted platform.

Licensed under the [Apache License 2.0](LICENSE).

## Layout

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
deploy/        # docker image, systemd unit, example configs
```

The web UI is server-rendered Rust: Askama templates, htmx and uPlot, with no
JavaScript build step.

## Run it

```sh
cargo run -p uptimeworker-server -- serve
```

With no config file this listens on `0.0.0.0:8080`, keeps its data in
`./uptimeworker.db` and may check any address, private ones included. Open
<http://localhost:8080> to create the owner account, or create one from the
command line:

```sh
UPTIMEWORKER_PASSWORD='a long password' \
  cargo run -p uptimeworker-server -- create-user --email you@example.com --role owner
```

The binary is `uptimeworker`. Its subcommands are `serve` (the default),
`migrate`, `create-user`, `check-config` and `version`. Settings come from a
TOML file (`--config` or `UPTIMEWORKER_CONFIG`) and
`UPTIMEWORKER_<SECTION>_<KEY>` environment variables; `check-config` prints
the effective settings with secrets hidden. `GET /healthz` answers while the
process runs, and `GET /readyz` also checks the database and the engine.

To run it as a service with Docker, Docker Compose or systemd, and for every
setting, backups and upgrades, see [deploy/README.md](deploy/README.md).

## Development

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

The toolchain is pinned in `rust-toolchain.toml`.

## Contributing

Contributions are welcome under the Apache-2.0 licence, with a DCO sign-off on
every commit and no CLA. See [CONTRIBUTING.md](CONTRIBUTING.md).
