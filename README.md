# Uptime Fish

[![CI](https://github.com/esaueng/uptimefish/actions/workflows/ci.yml/badge.svg)](https://github.com/esaueng/uptimefish/actions/workflows/ci.yml)
[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

An uptime monitoring service written in Rust. It runs as a single binary with
SQLite for self-hosting, or with Postgres behind a hosted platform. The
dashboard and public status pages are served by the same binary, with no
JavaScript build step and nothing else to run.

> Uptime Fish is young (0.x) and was called UptimeWorker until 0.1.0. Expect breaking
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
- **Push agents** (preview, off by default): check targets inside another
  network without opening it to the server. See [below](#push-agents).
- **Accounts:** owner, admin and viewer roles, browser sessions, and API
  tokens that can be limited to read-only.
- **REST API:** everything the dashboard does, under `/api/v1`
  ([reference](crates/api/API.md)).
- **Operations:** one binary or a distroless container image for amd64 and
  arm64, a hardened systemd unit, `/healthz` and `/readyz`, and structured
  logs in text or JSON.

## Dashboard appearance

The sun and moon button switches between light and dark, on the dashboard
and on public status pages. Choose **Match my device** under **Settings →
Appearance** to follow the device again. **Keep the scenery still**, on the
same page, stops the boat, the waves and the fish from moving. Both choices
stay in the browser.

Owners and admins pick a theme for the whole account on the same page: one
of eight ready-made ones, or one of up to ten of their own. The theme studio makes one
from a single brand colour, for dark and light, checks that everything can
be read, and lets you change the fonts, corners, scenery and any colour. A
theme is checked data, not CSS, so you can also write one through the API or
hand the job to an AI agent. See
[crates/api/THEMING.md](crates/api/THEMING.md), which includes a prompt to
give the agent.

On the Monitors page, expand a row for its last check and quick actions,
or follow the monitor name to see its history. **Filter** narrows the list
by status, type, group, tag and more; the filters are in the address, so a
view can be bookmarked or shared. The number beside each choice is how many
monitors it would show with the other filters in use. The round arrow checks
a monitor at once.

**Quick search** (Ctrl K, or ⌘ K) finds monitors, incidents and pages from
anywhere, and acts on them: type `check orders`, `pause orders` or
`new channel`. Press `?` for the other keyboard shortcuts.

## Quick start

From source, with the Rust toolchain installed:

```sh
cargo run -p uptimefish-server -- serve
```

Or with Docker, building the image from this repository:

```sh
docker buildx build -f deploy/Dockerfile -t uptimefish .
docker run --rm -p 127.0.0.1:8080:8080 -v uptimefish:/var/lib/uptimefish uptimefish
```

Open <http://localhost:8080> and create the owner account. Until that
account exists, anyone who can reach the server can claim it, so keep it on
loopback until setup is done.

With no config file the server listens on `0.0.0.0:8080`, keeps its data in
`./uptimefish.db` (or the `/var/lib/uptimefish` volume in the image) and
may check any address, private ones included. You can also create the owner
from the command line:

```sh
UPTIMEFISH_PASSWORD='a long password' \
  cargo run -p uptimefish-server -- create-user --email you@example.com --role owner
```

## Running it in production

[deploy/README.md](deploy/README.md) covers Docker, Docker Compose with SQLite
or Postgres, systemd, every configuration key, reverse proxies, backups,
upgrades and health checks.

The binary is `uptimefish`. Its subcommands are `serve` (the default),
`migrate`, `create-user`, `check-config` and `version`. Settings come from a
TOML file (`--config` or `UPTIMEFISH_CONFIG`) and
`UPTIMEFISH_<SECTION>_<KEY>` environment variables; `check-config` prints
the effective settings with secrets hidden. `GET /healthz` answers while the
process runs, and `GET /readyz` also checks the database and the engine.

Each release on the [releases page](https://github.com/esaueng/uptimefish/releases)
has Linux binaries for x86_64 and aarch64, and the same version is published
as a multi-arch image at `ghcr.io/esaueng/uptimefish`. Changes are listed
in [CHANGELOG.md](CHANGELOG.md).

## Push agents

Some targets live where the server cannot reach them: a printer in an
office, a NAS at home. A push agent runs inside that network and reaches
out to the server; the server never connects to it.

1. Turn agents on with `[agents] enabled = true` and add one under
   **Settings → Agents**, with the private ranges it may reach. Its token
   is shown once, with a command that installs the agent.
2. Create monitors in the dashboard as usual and set **Runs from** to the
   agent. Its monitors are checked only by the agent, never by the server.
3. Run that command on a machine with Docker inside the network, and paste
   the token when it asks; it is not echoed, and never part of the
   command. It saves the token into a Docker volume named after the
   server and the agent, then starts the agent with it:

   ```sh
   docker run --rm -it --network none \
       -v uptimefish-agent-uptime-example-com-76b2793b-4294967296:/run/secrets/uptimefish-agent \
       ghcr.io/esaueng/uptimefish-agent:X.Y.Z save-token \
     && docker run -d --name uptimefish-agent-uptime-example-com-76b2793b-4294967296 --restart unless-stopped \
       --read-only --cap-drop ALL --security-opt no-new-privileges \
       -v uptimefish-agent-uptime-example-com-76b2793b-4294967296:/run/secrets/uptimefish-agent:ro \
       -e UPTIMEFISH_AGENT_SERVER_URL=https://uptime.example.com \
       -e UPTIMEFISH_AGENT_ALLOW_CIDRS=192.168.1.0/24 \
       ghcr.io/esaueng/uptimefish-agent:X.Y.Z
   ```

   It pulls its monitors over HTTPS, checks them, and pushes the results
   back, keeping them in memory for up to an hour while the server is out
   of reach. Each token works for its own agent only, and only on the
   agent endpoints.

The agent decides for itself what it may reach: public addresses and the
private ranges in its own `allow_cidrs`, never loopback or cloud metadata,
checked after DNS resolution and at every redirect. The server cannot point
it anywhere its operator has not allowed. When an agent goes quiet for
three intervals of its shortest monitor (at least two minutes) it shows as
offline, and its monitors' state waits for it instead of opening
incidents. Setup, settings and hardening are in
[deploy/README.md](deploy/README.md#push-agent), and the endpoints in the
[API reference](crates/api/API.md#push-agents).

## Documentation

| Document | What it covers |
| --- | --- |
| [deploy/README.md](deploy/README.md) | Installing, configuring and operating the server |
| [deploy/config.example.toml](deploy/config.example.toml) | Every configuration key with its default |
| [crates/api/API.md](crates/api/API.md) | The REST API, authentication and CSRF rules |
| [crates/api/THEMING.md](crates/api/THEMING.md) | Theme packs: restyling the dashboard and status pages, by hand or with an agent |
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
  agent/       # the push agent, uptimefish-agent, run inside other networks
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
`cargo run -p uptimefish-web --example demo -- 4100` and log in at
<http://localhost:4100> as `demo@acme.test` with `demo-password`. The
release binary serves the public demo with
`uptimefish demo --base-url https://demo.example.com`: everyone who signs
in gets a copy of the same data for two hours to change as they like.
Monitors they add are checked for real, at public addresses only, and
nothing is ever sent: alerts and emails land in the copy's Inbox page.

See [CONTRIBUTING.md](CONTRIBUTING.md) for Postgres tests, the benchmark and
the commit rules.

## Contributing

Contributions are welcome under the Apache-2.0 licence, with a DCO sign-off on
every commit and no CLA. Please read [CONTRIBUTING.md](CONTRIBUTING.md) and the
[Code of Conduct](CODE_OF_CONDUCT.md). Report security issues privately as
described in [SECURITY.md](SECURITY.md), not in public issues.

## License

Licensed under the [Apache License, Version 2.0](LICENSE). See [NOTICE](NOTICE).
