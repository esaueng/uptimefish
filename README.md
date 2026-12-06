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
  server/      # the single binary: self-host mode
deploy/        # docker image, systemd unit, example configs
```

The web UI is server-rendered Rust: Askama templates, htmx and uPlot, with no
JavaScript build step.

## Running it

See [deploy/README.md](deploy/README.md) for Docker, Docker Compose and
systemd, configuration, backups and upgrades.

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
