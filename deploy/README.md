# Running Uptime Fish

Uptime Fish is one binary, `uptimefish`. It stores everything in SQLite or
Postgres and needs nothing else. This guide covers running it with Docker,
with Docker Compose and Postgres, or as a systemd service.

Files in this directory:

| File | What it is |
| --- | --- |
| `Dockerfile` | The container image. Build from the repository root. |
| `docker-compose.yml` | Uptime Fish on SQLite, data in a named volume. |
| `docker-compose.postgres.yml` | Uptime Fish on Postgres 17. |
| `.env.example` | Optional settings for the Postgres compose file. |
| `uptimefish.service` | A hardened systemd unit for the binary. |
| `config.example.toml` | Every configuration key, with its default. |
| `Dockerfile.agent` | The push agent's image. Build from the repository root. |
| `docker-compose.agent.yml` | The push agent, run inside the network it checks. |
| `docker-compose.agent.tailscale.yml` | Adds Tailscale to the agent. |
| `docker-compose.agent.twingate.yml` | Adds Twingate to the agent. |

## Quick start

### Docker

```sh
docker volume create uptimefish
docker run -d --name uptimefish \
  -p 127.0.0.1:8080:8080 \
  -v uptimefish:/var/lib/uptimefish \
  -e UPTIMEFISH_DATABASE_URL=sqlite:///var/lib/uptimefish/uptimefish.db \
  ghcr.io/esaueng/uptimefish:latest
```

Open <http://localhost:8080> and complete first-run setup.

The port is published on the host's loopback address only. Until setup is
done, anyone who can reach the server can make themselves the owner. Keep it
that way and put a reverse proxy in front (see below). On a remote host, use
an SSH tunnel for setup: `ssh -L 8080:127.0.0.1:8080 your-server`.

Docker Engine before 28.0 lets other machines on the same local network
reach ports published on `127.0.0.1`. On an older engine, upgrade, or create
the owner before publishing the port: start the container without `-p`, run
`create-user` (see [First run](#first-run)), then start it again with `-p`.

The image runs as UID 10001, keeps its data in the `/var/lib/uptimefish`
volume and listens on port 8080. It starts `uptimefish serve` by default.
Run any other subcommand by naming it:

```sh
docker run --rm ghcr.io/esaueng/uptimefish:latest version
```

To use a config file, mount it and point `UPTIMEFISH_CONFIG` at it:

```sh
  -v /srv/uptimefish/config.toml:/etc/uptimefish/config.toml:ro \
  -e UPTIMEFISH_CONFIG=/etc/uptimefish/config.toml \
```

Images are published for `linux/amd64` and `linux/arm64`. Tags follow the
release: `1.2.3`, `1.2` and `latest`. Pin a version in production.
Images are published from release tags only. To run an unreleased version,
or before the first release, build the image from the repository root under
the same name:

```sh
docker buildx build -f deploy/Dockerfile -t ghcr.io/esaueng/uptimefish:latest .
```

To build the image yourself, from the repository root:

```sh
docker buildx build -f deploy/Dockerfile -t uptimefish .
```

### Docker Compose with SQLite

```sh
docker compose -f deploy/docker-compose.yml up -d
```

### Docker Compose with Postgres

The Postgres password is kept in files under `deploy/secrets/`, which Compose
mounts as secrets. Nothing secret goes in the compose file or the
environment. Create the files once, from the repository root:

```sh
mkdir -m 700 deploy/secrets
pw="$(openssl rand -hex 24)"
printf '%s' "$pw" > deploy/secrets/postgres_password
printf 'postgres://uptimefish:%s@postgres:5432/uptimefish' "$pw" \
  > deploy/secrets/database_url
chmod 644 deploy/secrets/*
docker compose -f deploy/docker-compose.postgres.yml up -d
```

Compose bind-mounts secret files as they are, so they must be readable by the
container's user. The `700` directory keeps other users on the host out. Both
`deploy/secrets/` and `deploy/.env` are in `.gitignore`.

Postgres starts first. Uptime Fish waits until `pg_isready` passes, then
runs its migrations and starts.

### Binary and systemd

Download the binary from a
[release](https://github.com/esaueng/uptimefish/releases), build it, or take
it from the image:

```sh
# A release: pick the version and x86_64 or aarch64.
version=1.2.3 target=x86_64-unknown-linux-gnu
curl -fLO "https://github.com/esaueng/uptimefish/releases/download/v$version/uptimefish-$version-$target.tar.gz"
curl -fLO "https://github.com/esaueng/uptimefish/releases/download/v$version/SHA256SUMS"
sha256sum --check --ignore-missing SHA256SUMS &&
  tar -xzf "uptimefish-$version-$target.tar.gz"
# or build it
cargo build --release --locked -p uptimefish-server
# or copy it out of the image
id=$(docker create ghcr.io/esaueng/uptimefish:latest)
docker cp "$id":/usr/local/bin/uptimefish ./uptimefish
docker rm "$id"
```

The binary needs only glibc at run time (2.35 or later for the release
binaries). Install it with the unit, changing the first path to wherever
your binary is:

```sh
sudo install -m 0755 target/release/uptimefish /usr/local/bin/uptimefish
sudo useradd --system --home-dir /var/lib/uptimefish \
  --shell /usr/sbin/nologin uptimefish
sudo install -d -m 0755 /etc/uptimefish
sudo install -m 0640 -g uptimefish deploy/config.example.toml \
  /etc/uptimefish/config.toml
sudo install -m 0644 deploy/uptimefish.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now uptimefish
```

The unit runs as the `uptimefish` user. systemd creates
`/var/lib/uptimefish` for it. The unit reads
`/etc/uptimefish/config.toml` and, if it exists, the environment file
`/etc/uptimefish/env`. Put secrets in the environment file, mode `0640`,
owner `root`, group `uptimefish`.

The unit is locked down: no capabilities, a read-only system, no access to
home directories or devices, and only IPv4, IPv6 and Unix sockets. To listen
on port 80 or 443 directly, see the commented lines at the end of the unit.
A reverse proxy is the better choice.

## First run

A new install has no users. Create the owner in one of two ways.

**In the browser.** Open the server and fill in the setup form. Setup works
only while there are no users. Until then, anyone who can reach the server
can complete it, so do this before exposing the server to a network you
don't trust.

**On the command line.** `create-user` takes the password from
`UPTIMEFISH_PASSWORD`, or from the file named by
`UPTIMEFISH_PASSWORD_FILE`, or prompts for it on a terminal:

```sh
# Docker
docker exec -it uptimefish uptimefish create-user --email you@example.com --role owner

# Compose
docker compose -f deploy/docker-compose.yml exec uptimefish \
  uptimefish create-user --email you@example.com --role owner

# systemd: the same user, config and environment file as the service
sudo systemd-run --pty --wait --collect \
  -p User=uptimefish -p Group=uptimefish \
  -p WorkingDirectory=/var/lib/uptimefish \
  -p EnvironmentFile=-/etc/uptimefish/env \
  -E UPTIMEFISH_CONFIG=/etc/uptimefish/config.toml \
  /usr/local/bin/uptimefish create-user --email you@example.com --role owner
```

Roles are `owner`, `admin` and `viewer`. Run admin commands such as
`create-user` and `migrate` the same way as the service, as above. Then they
use the same database, and files in the data directory keep the right
owner.

## Configuration

Settings come from a TOML file, given by `--config <path>` or
`UPTIMEFISH_CONFIG`, and from environment variables. Each key has a
variable named `UPTIMEFISH_<SECTION>_<KEY>`, which wins over the file.
[`config.example.toml`](config.example.toml) lists every key with a comment.

Check a config without starting the server:

```sh
uptimefish check-config
```

| Key | Default | Environment variable |
| --- | --- | --- |
| `server.listen` | `0.0.0.0:8080` | `UPTIMEFISH_SERVER_LISTEN` |
| `server.base_url` | `http://localhost:8080` | `UPTIMEFISH_SERVER_BASE_URL` |
| `server.trusted_proxy_header` | unset | `UPTIMEFISH_SERVER_TRUSTED_PROXY_HEADER` |
| `database.url` | see below | `UPTIMEFISH_DATABASE_URL` |
| `database.migrate` | `true`; see below | `UPTIMEFISH_DATABASE_MIGRATE` |
| `checks.network` | `any` | `UPTIMEFISH_CHECKS_NETWORK` |
| `checks.allow_cidrs` | none | `UPTIMEFISH_CHECKS_ALLOW_CIDRS` (comma-separated) |
| `checks.tailscale_socket` | unset | `UPTIMEFISH_CHECKS_TAILSCALE_SOCKET` |
| `checks.twingate_interface` | unset | `UPTIMEFISH_CHECKS_TWINGATE_INTERFACE` |
| `checks.twingate_key_path` | unset | `UPTIMEFISH_CHECKS_TWINGATE_KEY_PATH` |
| `checks.max_concurrent` | `256`, at most 100000 | `UPTIMEFISH_CHECKS_MAX_CONCURRENT` |
| `checks.dns_upstream` | unset, system resolver | `UPTIMEFISH_CHECKS_DNS_UPSTREAM` |
| `checks.location_name` | `local` | `UPTIMEFISH_CHECKS_LOCATION_NAME` |
| `checks.location_id` | `1`; 1 to 4294967295 | `UPTIMEFISH_CHECKS_LOCATION_ID` |
| `retention.results_days` | `90` | `UPTIMEFISH_RETENTION_RESULTS_DAYS` |
| `retention.rollups_days` | `400` | `UPTIMEFISH_RETENTION_ROLLUPS_DAYS` |
| `retention.deliveries_days` | `400` | `UPTIMEFISH_RETENTION_DELIVERIES_DAYS` |
| `retention.unconfirmed_subscribers_days` | `7` | `UPTIMEFISH_RETENTION_UNCONFIRMED_SUBSCRIBERS_DAYS` |
| `smtp.host` | unset, no email | `UPTIMEFISH_SMTP_HOST` |
| `smtp.port` | 587, 465 or 25, by `security` | `UPTIMEFISH_SMTP_PORT` |
| `smtp.security` | `starttls`; or `tls` or `none` | `UPTIMEFISH_SMTP_SECURITY` |
| `smtp.username` | unset | `UPTIMEFISH_SMTP_USERNAME` |
| `smtp.password` | unset | `UPTIMEFISH_SMTP_PASSWORD` |
| `smtp.from` | unset; an address without a display name | `UPTIMEFISH_SMTP_FROM` |
| `auth.allow_signup` | `false` | `UPTIMEFISH_AUTH_ALLOW_SIGNUP` |
| `auth.session_idle_hours` | `168` | `UPTIMEFISH_AUTH_SESSION_IDLE_HOURS` |
| `auth.session_absolute_days` | `30` | `UPTIMEFISH_AUTH_SESSION_ABSOLUTE_DAYS` |
| `auth.subscription_link_hours` | `48` | `UPTIMEFISH_AUTH_SUBSCRIPTION_LINK_HOURS` |
| `agents.enabled` | `false`; push agents and their endpoints | `UPTIMEFISH_AGENTS_ENABLED` |
| `log.level` | `info` | `UPTIMEFISH_LOG_LEVEL` |
| `log.format` | `text` | `UPTIMEFISH_LOG_FORMAT` |
| `witness.url` | unset, no witness client | `UPTIMEFISH_WITNESS_URL` |
| `witness.token` | unset; required with `url` | `UPTIMEFISH_WITNESS_TOKEN` |
| `witness.node` | unset; `a` or `b`, required with a peer | `UPTIMEFISH_WITNESS_NODE` |
| `witness.peer_listen` | unset, no peer | `UPTIMEFISH_WITNESS_PEER_LISTEN` |
| `witness.peer_url` | unset; required with `peer_listen` | `UPTIMEFISH_WITNESS_PEER_URL` |
| `witness.peer_token` | unset; required with `peer_listen` | `UPTIMEFISH_WITNESS_PEER_TOKEN` |

`database.url` is either `sqlite:///var/lib/uptimefish/uptimefish.db`
(three slashes, then an absolute path) or
`postgres://user:password@host:5432/database`. Add `?sslmode=verify-full` to
a Postgres URL to require TLS with a verified certificate. Postgres
URLs may only carry query parameters the driver knows: `sslmode`,
`sslrootcert`, `sslcert`, `sslkey` (or their hyphenated forms, such as
`ssl-root-cert`, and `ssl-ca`), `host`, `hostaddr`, `port`, `dbname`,
`user`, `password`, `application_name`, `options`, `options[<name>]` and
`statement-cache-capacity`. Any other name is refused at startup, because
the driver would log its value. When `database.url` is unset, the server
uses `sqlite:///var/lib/uptimefish/uptimefish.db` if
`/var/lib/uptimefish` exists and is writable, and
`sqlite://./uptimefish.db` in the working directory otherwise. Run
`uptimefish check-config` to see the value it picks.

`database.migrate = false` is for a node that shares another node's
Postgres, or reads a read-only standby of it. The server then never
migrates and never writes to `_sqlx_migrations`; it reads that table and
refuses to start, naming the migration, if one this version needs is
missing, one is unknown to this version, recorded twice, failed, or
applied from different SQL. It does not create the default account
either, so start a server that migrates first, or run `uptimefish
create-user` against the primary. Opening works on a standby, as it only
reads. `uptimefish
migrate` still migrates, so run it only against the primary. SQLite refuses
`false`: its file belongs to one server, which migrates it. Give each node
that shares a database its own `checks.location_id`, so their results stay
apart; ids from 4294967296 up belong to push agents.

A paired witness node B with `migrate = false` may set
`[database] standby_url` to a second PostgreSQL URL. Supply the URL
through `UPTIMEFISH_STANDBY_DATABASE_URL_FILE` or the equivalent
`UPTIMEFISH_DATABASE_STANDBY_URL_FILE`. Choose only one. Admin commands
ignore this setting and continue to use the primary.

With a pending journal, Node B first tries the verified writable primary
so it can replay even if the local standby is offline. Otherwise startup
requires the configured standby. The server verifies its schema and
reads its default account, then closes that connection.
The witness client and peer listener can start while the primary is
unavailable. Each new primary connection must pass schema and account
checks, be outside recovery and accept read-write transactions before
entering the pool. Until the first verified primary read,
the dashboard and API return HTTP 503. The liveness probe stays available
and `/readyz` reports storage availability. The standby never receives
application writes. Local monitoring during an outage requires the
conditions below.

Paired Node A probes PostgreSQL every five seconds over one extra
connection. After 90 seconds of continuous transport failures or probe
timeouts (three seconds each), A drains, releases its lease and exits
with `ServeError::PrimaryUnavailable`. Keep `Restart=on-failure` enabled.
Any PostgreSQL reply, including a refusal due to connection limits,
breaks the failure window. This cannot detect failures confined to the
application pool. Standalone servers and B do not exit on this timer.

B still needs its own 90 seconds of peer silence. If A keeps answering
until it drains, allow roughly three minutes plus drain and polling time
from the database failure. While scheduling, the lease holder includes
`degraded` on renewals (true for standby checks, false for primary checks).
Older witnesses ignore this field. Idle nodes omit it.

With a standby configured, Node B also logs changes in outage eligibility.
Every five seconds it checks both databases with a three-second timeout,
using at most one additional connection on each. It reuses the peer poller
and asks Node A directly when the poller is idle. Eligibility requires
90 seconds of primary failure, no peer contact, and a standby in recovery.
B can collect those observations while passive but must have permission to
send before reporting eligibility.

Migration 0008 creates a database identity that follows physical replication
and a table of replay receipts. Earlier server versions refuse this schema.
Back up before migrating and upgrade both nodes together. Never copy the
identity to an unrelated database.

With `standby_url` and migration 0008, an eligible Node B drains
the primary engine, then runs local checks and alerts using a read-only
standby pool and `/var/lib/uptimefish/spool`. Heartbeat and agent monitors
are suspended. B journals transitions and local check results separately.

Under `[spool]`, `max_result_bytes` caps result history across pending sessions
at 2 GiB by default. Set it to zero to disable result history. B stops writing
results below `min_free_bytes` (default 5 GiB) or 10% free space, whichever
is higher. The transition journal records dropped counts and reasons.
Checks and alerts continue when results are dropped. Result segments rotate
at 64 MiB and sync every second or 4 MiB. A crash can lose unsynced results.

After a crash, B can reopen an unsealed session for the same cluster.
If B cannot verify any result segment, it logs the failure and
continues monitoring with the transition journal alone. It leaves the
session unsealed for repair. Preserve the spool, including the damaged
segment. Damage to the transition journal still blocks activation.

Shutdown or lease loss normally seals the session. A pending journal blocks
the API, normal engine starts and voluntary hand-back until replay.
While monitoring on the standby, B checks the primary every five seconds.
After 30 continuous seconds of writable responses with the same cluster
identity, B drains checks, seals the journal and replays into the primary.
B keeps renewing its lease during replay. Voluntary hand-back waits until
the normal engine is scheduling and its initial outbox claim has succeeded,
including any background retries.

After lease loss or a restart, B tries replay immediately, even when
passive. An active peer checks for replayed monitor transactions every
five seconds. A late check cannot overwrite a monitor state changed by
replay. When the peer detects replay, it stops the old checks and starts
a new engine under the current lease to reload state and claim outstanding
alerts. Earlier deliveries can finish in the background.
An unavailable primary leaves the journal pending. Failed replay
is retried every five seconds with the API and normal engine blocked.
If you remove `standby_url`, the server still checks for local journals
and must finish replay before listening. For a persistent error, stop the
service, preserve the spool and use the recovery commands below.

Unknown keys are errors, in the file and in the environment: any variable
starting with `UPTIMEFISH_` must name a setting, apart from
`UPTIMEFISH_CONFIG`, and `UPTIMEFISH_PASSWORD` and
`UPTIMEFISH_PASSWORD_FILE`, which `create-user` reads. An empty variable counts
as unset.

### Recovering a standby journal

Run these commands as the service user on the node holding
`/var/lib/uptimefish/spool`. Use the same configuration as the service.
`spool status` reads pending session headers without taking the writer lock
or loading database credentials.

```sh
uptimefish spool status
uptimefish spool replay --dry-run
uptimefish spool replay
```

Stop the service on the journal node before replay or discard. Point the
configured database URL at the intended writable primary. Both commands
check the existing schema and cluster identity and never migrate the database.
A dry run checks the selected journals, including checksums and transition
ordering. It does not simulate database writes or predict state conflicts.

Replay processes pending sessions oldest first. Use `--session ID` to select
one session. Each monitor commits separately and results commit in batches
of up to 1,000. If interrupted, retry against the same database with the
same journal files. The `REPLAYING` marker prevents the standby engine from
appending to a partly applied session. Successful sessions move to
`replayed/`. Keep the archives for recovery. An already running engine
checks for replay completion before counting a heartbeat miss. Both running
and newly started engines allow a full interval plus grace from completion.
Replay records no synthetic pings.

After an archive error, retry with the same session ID. Replay confirms
completion against the target database's receipt for that session. If the
archive exists but the receipt is missing, check the target and its restore
history before proceeding. Even `--force` requires the receipt to report
an archived session as complete.

If a line is corrupt, preserve the original files before considering
`--skip-corrupt`. This logs and omits damaged lines. Unreadable files and
inconsistent transition references can still prevent recovery.
`--force` overrides the database identity check for replay or discard.
Using it against an unrelated database risks associating incidents and
deliveries with the wrong monitors.

To abandon a session, use `uptimefish spool discard --session ID`.
This moves the files to `discarded/` without importing remaining history.
It cannot undo committed batches. Missing delivery history can cause
duplicate alerts.

### Secrets

Four settings usually hold secrets: the database URL, when it carries a
Postgres password, the SMTP password, and the witness and peer tokens.
Each can be read from a file instead of the environment, by adding
`_FILE` to the variable's name:

| Variable | File variant |
| --- | --- |
| `UPTIMEFISH_DATABASE_URL` | `UPTIMEFISH_DATABASE_URL_FILE` |
| `UPTIMEFISH_SMTP_PASSWORD` | `UPTIMEFISH_SMTP_PASSWORD_FILE` |
| `UPTIMEFISH_WITNESS_TOKEN` | `UPTIMEFISH_WITNESS_TOKEN_FILE` |
| `UPTIMEFISH_WITNESS_PEER_TOKEN` | `UPTIMEFISH_WITNESS_PEER_TOKEN_FILE` |

The file holds the value alone; one trailing newline is ignored. Any other
setting takes a `_FILE` variant the same way. Use the file
variants with Docker or Compose secrets, systemd credentials or Kubernetes
secrets, so the value stays out of `docker inspect` and process listings.

Keep secrets out of `config.toml` unless the file is readable only by root
and the service user.

### Alert-lease witness

A self-hosted node needs none of this; leave `[witness]` out. It is for a
node that runs alongside a second one, where a small outside service, the
witness, decides which of them is active by granting an alert lease.
Each node has its own bearer token, and the token tells the witness which
node is calling. With `witness.url` set, the server:

- calls `POST <url>/v1/lease` as it starts and then every third of the
  lease length (every 20 s until the witness first grants it, every 2 s
  while it checks without a grant, below), renewing with its epoch while
  it holds the lease and acquiring otherwise, one request at a time with a
  10-second timeout;
- treats any `409` as not holding the lease as soon as the status arrives,
  whatever its body. A `409` to a renewal that names no holder means the
  lease lapsed with nobody holding it, and the node acquires it again at
  once;
- treats any other status below `500` but `429` the same way: `401` or
  `403` (a wrong or rotated token), `400`, `404`, or an unexpected `2xx`
  or `3xx`. The witness answered and did not grant, so the node goes passive
  and does not take over by rule 5. The status is logged as an error, once
  each time it changes: a node whose token is refused stays passive until
  the token is fixed;
- treats a timeout, a network error, a `5xx`, a `429` (try later, as when
  rate-limited), or a `200` that is not a complete grant as no answer. It leaves the lease as it was, and is
  logged once as the witness being unreachable, and once more when it
  answers again. Acquiring and losing the lease are logged once each,
  with the epoch;
- on a graceful shutdown, after alerts have stopped, starts no new lease
  request and lets one in flight finish for up to 3 seconds, then releases the lease, waiting at
  most 3 seconds more, so another node can take it at once.

**Only the active node checks and alerts.** With `[witness]` set, the
server runs its checks, opens and resolves incidents, sends alerts and
subscriber notices, watches heartbeat deadlines and push agents, and
prunes old data only while it is active:

- **active**: it holds the lease, until 5 seconds before the lease runs
  out unless renewed. The check engine starts as soon as the first grant
  arrives, loading every monitor and its saved state, so a monitor already
  down with an open incident is not alerted again. A grant under a new
  epoch (the lease lapsed or changed hands since the engine started, or
  the engine started without a grant, below) restarts the engine, so it
  reloads the saved state, which the other node may have moved on.
- **active without the lease**, while the witness cannot be reached (a
  timeout, a network error or a `5xx`): a node that held the lease at its
  last answer keeps checking past its deadline, and one that did not
  starts once the witness has been unreachable for 2 minutes in a row. It
  then polls the witness every 2 seconds,
  keeps checking when the witness grants it the lease, and stops at its
  first `409` or other refusal. Without a [peer](#the-other-node), it
  takes the other node as not answering, so during a witness outage both
  nodes can be active at once. With one, it asks the other node first.
- **passive**: the witness refused it, because the other node holds the
  lease, a grant whose reply was lost has yet to expire (up to the lease
  length after a crash), or it does not accept the node's token; or, with
  a peer, the other node's answers keep it from sending while the witness
  cannot be reached, or node B is handing the lease back. The node
  starts no new check at once, and
  stops watching heartbeat deadlines, pruning and marking agents offline.
  Nothing under way is lost, because a missed alert is worse than a
  duplicate: checks in flight finish and are stored, and every alert and
  subscriber notice of an incident already opened or resolved, or a
  maintenance start already claimed, is still delivered, with its
  retries, until it succeeds, runs out of attempts, the server shuts
  down, or the other node takes it over. So a delivery can go out after
  the lease is lost. The other node, which adopts the saved state, raises
  no second alert for it, but its engine takes over, as it starts, every
  alert under an hour old that this node left unsent (they are kept in
  the database's alert outbox), and this node's retries of those stop at
  their next attempt. It claims as it starts, and from the background
  only until those claims are done, so an alert this node commits after
  that, from a check still in flight, may wait for the next engine start
  on the other node (or this node's own next restart), and is lost if
  that comes more than an hour later. The node becomes active
  again only once its checks in flight have finished, or after 2 minutes,
  when a check still stuck, as on a database lock, is aborted and its
  monitor logged; a write stuck that long that commits later leaves its
  alert waiting in the same way. The dashboard, API and status pages keep working from the shared database.
  Edits take effect when the node is next active. Heartbeat pings are
  stored; the active node reads the last stored ping before it counts a
  deadline missed, so a ping that reached the passive node counts too. A
  read that takes over 40 seconds (the database pool's 30-second wait for
  a connection, plus 10) counts the miss. A deadline counted before the
  engine restarts, as at a hand-over, is not counted again after it.
  An engine that starts reads the maintenance windows and schedules its
  checks before it claims any window's start, so a claim held up by a
  database lock delays only the maintenance notice.
  Push agents get `503` with `Retry-After` and keep their results to send
  again. A check asked for with `POST /api/v1/monitors/{id}/check` is not
  run, and gets `503` too.
- **starting**: no answer yet, for up to 2 minutes while the witness
  cannot be reached. Nothing is checked yet.

A restart hands the lease back on purpose, so a restarted node is usually
granted it again at its first request.

Because each node polls every 20 s, the witness also records when it last
heard from each node, which an outside watchdog reads as the node's
heartbeat. Each lease request carries two figures for it,
`"stats": {"results_per_minute": r, "expected_per_minute": e}`:

- Both count the same slots of the schedule: those of the monitors with
  an active check scheduled on the node, which are the monitors that are
  not paused and have a check type the node can run. Monitors in a
  maintenance window count, as their results are still stored. Heartbeat
  monitors count in neither, as they store a result only when a ping is
  overdue.
- The window is the 5 minutes of slot times that ended 90 s ago, so that
  every check in it, at up to the 60 s timeout, has had time to run and
  store its result. While the check engine has been scheduling for less
  than that, the window starts when it did, each time the node becomes
  active. Both figures are left out until the engine has loaded its
  monitors and the window is a minute long, about 2½ minutes after it
  starts, so an engine stuck at startup sends no figures rather than a
  healthy-looking `0 / 0`.
- A passive node runs no checks and sends `0 / 0`, so the watchdog sees
  it as idle rather than as a node that stopped sending figures.
- `expected_per_minute` is the number of slots in the window, per minute.
  A slot counts whether or not its check runs, so a stuck or crashing
  check still counts. A slot not yet started when its monitor was paused,
  edited or deleted was never owed, and does not count.
- `results_per_minute` is the number of those slots whose result was
  written to the database, per minute. A result counts for the slot it
  ran for, whenever its write succeeds; results whose write failed are not
  counted, so a failing database shows as a drop.

So a healthy node reports `r` equal to `e`, however few monitors it has
and however long their checks take: one monitor checked every minute
reads exactly `e = 1`. The watchdog pages when `r` is below half of `e`
while `e` is at least its floor.

Known limit: if a monitor's state write stalls for minutes, for example
behind a database lock, while that monitor is paused, its checks still
count as expected until the write finishes. The witness figures then show
them missing, and the watchdog can page falsely. It clears once the write
completes.

`witness.url` must be `https://`. Read the token from a file with
`UPTIMEFISH_WITNESS_TOKEN_FILE`. With systemd, pass it as a credential:

```ini
# systemctl edit uptimefish
[Service]
LoadCredential=witness-token:/etc/uptimefish/witness-token
Environment=UPTIMEFISH_WITNESS_URL=https://witness.example.workers.dev
Environment=UPTIMEFISH_WITNESS_TOKEN_FILE=%d/witness-token
```

A `url` without a token, a token file that cannot be read or is empty, or a
token alone without a `url` stops the server, and `check-config`, at
startup. `migrate` and `create-user` skip `[witness]` and its variables, so
an admin who cannot read the service's token can still run them. The token
never appears in logs, errors or `check-config` output.

#### The other node

With two nodes, set the `peer_*` keys on both, so each can ask the other
whether it is sending. Without them, each node behaves as a single one
would, which with two nodes lets node B take over whenever only node B
loses the witness, and leaves the alerts on node B after every restart of
node A.

```toml
[witness]
url = "https://witness.example.workers.dev"
node = "a"                          # "b" on the other node
peer_listen = "10.77.0.1:8081"      # this node's WireGuard address
peer_url = "http://10.77.0.2:8081"  # the other node's peer_listen
# peer_token from UPTIMEFISH_WITNESS_PEER_TOKEN_FILE
```

- `node` is how the witness names this node, `a` or `b`, matching its
  token. The two nodes must differ; an answer from a node that says it is
  this one is taken as no answer, and logged as an error.
- `peer_listen` is a second listener, serving only
  `GET /v1/peer/status`. **Bind it to an address on a private link such
  as WireGuard, never a public one, and let only the other node reach
  it.** It answers in plain HTTP. The server warns at startup if it is
  bound to every address.
- `peer_url` is the other node's `peer_listen`, as `http://` over the
  private link, or `https://`.
- `peer_token` is one bearer token the two nodes share, at least 32
  printable characters without spaces, and not the witness token. Read it
  from a file with `UPTIMEFISH_WITNESS_PEER_TOKEN_FILE`, as for the
  witness token. A request without it gets `401`; a `401` from the other
  node is logged as an error and taken as no answer.

Set all three `peer_*` keys and `node`, or none of the `peer_*` keys:
anything in between stops the server at startup. `node` alone changes
nothing.

The status answers what the node does, with nothing secret in it:

```json
{"node":"a","sending":false,"role":"passive","holds_lease":false,"epoch":null,
 "witness_reachable":true,"ready":true}
```

`sending` is whether it checks and sends alerts, `holds_lease` whether it
holds a grant whose deadline has not passed, and `epoch` the lease it
holds, or held at the witness's last definite answer. Epochs never
repeat, even after the witness's storage is wiped: the witness change in
uptimefish-cloud makes them clock-derived, so a later grant always has a
higher one (values are around 1.8e15). `ready` is
whether it could take the alerts over at once: an active node while its
engine schedules checks, and a passive one while the witness answers it
and has not rejected its token, and its database answers.

With a peer:

- **Rule 5.** While the witness cannot be reached, a node asks the other
  every 2 seconds, with a 3-second timeout. After 2 minutes, a node that
  did not hold the lease starts checking only if the other node does not
  answer (a timeout, a refused connection, any status but `200`, `401`
  included), or answers that it is not sending and this is node A, which
  breaks the tie. If the other node is sending, it stays passive. A node
  checking without a grant, whether or not it held the lease, stops as
  soon as the other node sends with a live grant; node B also stops if
  node A checks without one, so that once the two can reach each other
  again, only node A goes on.
- **Hand-back.** The lease has no preferred node, so node B gives it back.
  While it holds the lease it asks node A every 5 seconds. Once node A has
  answered three times in a row that it is ready, reaches the witness and
  is not sending, node B hands its engine over as on a lost lease, keeps
  renewing until its engine has stopped checking, and then releases the
  lease. Answers count no faster than every 5 seconds, and the count
  starts over whenever the witness fails node B meanwhile. A release
  without an answer is sent again 2 seconds later, up to 3 tries in all;
  a `200` or `409` ends it. Once node B has sent the first, it takes the
  lease as given up, even if no answer comes back, and neither renews nor
  acquires it. Once the service starts shutting down, node B sends no
  release or retry, and drops one still on its way, even one still
  connecting; if that was the first, it keeps the lease while the service
  drains and releases it once, as at any shutdown. Node A takes it at its
  next poll, within 20 seconds. Node B then acquires nothing for up to
  twice the lease length, calling `GET /v1/lease` instead so the
  watchdog still hears from it; it ends
  that early once node A sends or the witness names a holder, and
  acquires at once if node A stops answering as ready. If node A stops
  being ready before the release, node B keeps the lease and checks
  again. After a hand-back, done or called off, node B starts no other
  for 5 minutes. Node A never hands back.
- **A newer lease wins.** A node that holds a grant drops it as lost, and
  calls off a hand-back, when the other node answers that it holds a live
  grant with a strictly higher `epoch`, to a question asked at or after
  the request that granted this node its epoch. An equal, lower or
  missing epoch changes nothing. Once it has dropped a lease so, it takes
  no grant below the other node's epoch, such as a late answer to a
  renewal, nor any grant below a live one the other node reported while
  the renewal or acquire was out, holding a lease then or not. A node
  cut off from the witness whose lease has passed to the other node so
  stops as soon as it asks, not at its own deadline, up to a lease length
  later. This relies on the witness never repeating an
  epoch, even after a storage wipe, which the witness change in
  uptimefish-cloud guarantees. **Deploy that witness change before node B
  runs the service:** with a witness that numbers leases from 1 again
  after a wipe, a node still reporting a lease from before it could make
  the other give up a valid one.

From the start of the hand-over until node A checks, no new check runs:
as long as node B's checks in flight take (at most 2 minutes, when a
stuck one is aborted), plus up to 20 seconds. If none of node B's
releases reaches the witness, the lease has to lapse first: node A then
checks up to the lease length plus a third of it, about 80 seconds,
after node B's first release, instead of 20.

If node A fails just after the release, node B learns of it from its
questions within 6 seconds, or once its releases are done if that is
later, and acquires at once. The worst case is a ready answer node A sent
just before failing that arrives just inside the 3-second timeout,
followed at once by a question that gets no answer within its own 3
seconds. No node checks in between, and the two never
check at once. How soon node B checks again depends on the release:

- it reached the witness and its answer came back: within about
  16 seconds of node A's failure (6 to notice, then an acquire of at most
  10), plus engine start;
- it reached the witness but no answer came back: after all 3 releases,
  up to 13 seconds, so within about 23 seconds of the first;
- none reached the witness: node B's own lease has to lapse first, so
  within the lease length plus a third of it, about 80 seconds, of the
  first release.

If node A fails after taking the lease, node B takes it once it lapses,
within about 80 seconds of node A's grant, as for any holder that stops.

`/readyz` gains a `peer` section: `configured`, `reachable` (whether the
last question got an answer) and `last_seen_sending` (whether the other
node said it was sending, in its last answer), each `null` before the
first.

With systemd, alongside the witness token:

```ini
# systemctl edit uptimefish
[Service]
LoadCredential=peer-token:/etc/uptimefish/peer-token
Environment=UPTIMEFISH_WITNESS_NODE=a
Environment=UPTIMEFISH_WITNESS_PEER_LISTEN=10.77.0.1:8081
Environment=UPTIMEFISH_WITNESS_PEER_URL=http://10.77.0.2:8081
Environment=UPTIMEFISH_WITNESS_PEER_TOKEN_FILE=%d/peer-token
```

### Which addresses checks may reach

`checks.network` decides whether a monitor may point at private addresses.

- **`any`**, the default, allows every address: loopback, private ranges
  such as `10.0.0.0/8` and `192.168.0.0/16`, link-local and the cloud
  metadata address `169.254.169.254`. Use it when everyone with an account
  is trusted, which is the usual self-hosted case. Monitoring your own
  internal services needs it.
- **`public`** refuses those addresses, after DNS resolution and on every
  redirect. Use it whenever people you don't fully trust can create
  monitors, such as with `allow_signup = true`. Otherwise a monitor can probe
  your internal network, or read cloud credentials from the metadata
  service, and report what it finds through its results.

With `public`, `checks.allow_cidrs` lists private ranges checks may reach as
well, such as a VPN mesh or one office subnet:

```toml
[checks]
network = "public"
# Tailscale's addresses, and a subnet behind a router.
allow_cidrs = ["100.64.0.0/10", "fd7a:115c:a1e0::/48", "10.20.0.0/24"]
```

Each entry is a range such as `10.0.0.0/8`, or one address. Keep the list
as small as what you monitor. Some addresses stay refused even when a listed
range covers them: loopback, link-local and cloud metadata addresses,
`0.0.0.0/8`, multicast, reserved space, `100.100.100.0/24` (Tailscale's
resolver and Alibaba Cloud's metadata service), `100.95.0.251` to
`100.95.0.254` (Twingate's resolvers) and the matching IPv6 addresses. A range opens one of those only when it lies wholly inside it,
such as `127.0.0.1/32`. The same rules apply to webhook and chat alert
addresses, which still need https.

### Tailscale

Uptime Fish can check devices on your tailnet. It reads the status of a
`tailscaled` running next to it and, while that node is connected as a
**tagged device**, lets checks reach the Tailscale addresses of the
devices the node can see, and nothing else of the tailnet. Uptime Fish
only ever reads the status: it holds no Tailscale key and never changes
Tailscale's settings.

1. Once, in your tailnet's access controls, let the tag exist and reach
   only what you monitor. For example, tag those devices `tag:monitored`:

   ```jsonc
   "tagOwners": {
     "tag:uptimefish": ["autogroup:admin"],
   },
   "grants": [
     {"src": ["tag:uptimefish"], "dst": ["tag:monitored"], "ip": ["*"]},
   ],
   ```

2. Start Uptime Fish with Tailscale beside it:

   ```sh
   docker compose -f deploy/docker-compose.yml -f deploy/docker-compose.tailscale.yml up -d
   ```

   This runs the official `tailscale/tailscale` image, which alone gets
   `NET_ADMIN` and `/dev/net/tun`. Uptime Fish shares its network, reads its
   socket through a read-only mount, and switches to `network = "public"`.
   A small `network` container (Kubernetes' `pause` image) holds that shared
   network and publishes the port, so Tailscale or Uptime Fish can restart
   on its own and come back on the same network.
   The node runs with `--shields-up`, so no device on the tailnet can
   connect to it, the dashboard included, whatever the access rules say;
   checks' own connections still work. If the shields are turned off, the
   container turns them back on within about ten seconds.

3. As an owner, open **Settings → Private networks** and click **Connect
   Tailscale**. Sign in and approve the device; it joins as
   `tag:uptimefish`, not as you. The page shows the devices checks may
   reach once it is connected.

Use a device's Tailscale address, such as `100.101.1.2`, in monitors. Each
device's row on **Settings → Private networks** links to a new HTTP or TCP
port monitor with its address already filled in.
MagicDNS names resolve only if the container's resolver uses Tailscale's.

Some things to know:

- **Tagged only.** A node connected as a person could reach everything
  that person can, so Uptime Fish uses none of it and says so on the page.
  That includes a host that is already on your tailnet as you; run the
  Docker setup above instead.
- **Fails closed.** If Uptime Fish cannot read the status, or Tailscale is
  stopped or logged out, checks lose access to the tailnet until it is back.
- **Only what the rules allow.** Devices the access rules hide are not in
  the status and stay out of reach. Uptime Fish also ignores any address
  outside Tailscale's ranges and the guarded addresses listed above.
- **The login link is a secret.** Whoever opens it first joins this node to
  their own tailnet. Uptime Fish shows it to owners only and never logs it,
  and the Compose file hides it from the tailscale container's log.
  Tailscale's own diagnostic log keeps a copy while the login is pending,
  in the `tailscale-state` volume next to the node's key; keep that volume
  private. After connecting, check that the page names your tailnet.
- **Disconnecting.** Remove the device in the Tailscale admin console, or
  run `docker compose exec tailscale tailscale logout`. The container then
  starts a new login, and the page offers a new link. To stay disconnected,
  run `docker compose` with both files and `down`, then start Uptime Fish
  with `deploy/docker-compose.yml` alone; stopping only the `tailscale`
  service also takes Uptime Fish off the network.
- **Updating Tailscale.** The local status Uptime Fish reads is not a
  stable API, so the Compose file pins the image. After changing it, check
  that the page still shows the right state.

On a host install, set both of these, or checks keep the default
`network = "any"` and reach everything whatever Tailscale's state:

```toml
[checks]
network = "public"
tailscale_socket = "/var/run/tailscale/tailscaled.sock"
```

Then run `sudo tailscale up --advertise-tags=tag:uptimefish --shields-up`
and sign in with the link it prints. tailscaled also writes that link to
its journal while the login is pending, so keep the journal private. The
systemd unit needs no change.

Tailscale is a trademark of Tailscale Inc. Uptime Fish is not affiliated
with or endorsed by Tailscale.

### Twingate

Uptime Fish can check Twingate Resources. A Twingate client, connected as a
**service account**, runs next to it; checks may reach the private ranges
that client routes, which hold the Resources the service account may
reach, and nothing else private. Uptime Fish reads only the kernel's
routing table: it never talks to the Twingate client, and the client runs
from Twingate's official image, unchanged.

Service accounts need Twingate's Business or Enterprise plan, and Twingate
bills each one like a user.

1. In the Twingate Admin Console, under **Team → Services**, add a service
   account for Uptime Fish. Give it access to only the Resources you
   monitor. Leave the key for step 3.

2. Start Uptime Fish with the Twingate client beside it:

   ```sh
   docker compose -f deploy/docker-compose.yml -f deploy/docker-compose.twingate.yml up -d
   ```

   This runs the official `twingate/client` image, which alone gets
   `NET_ADMIN` and `/dev/net/tun`. A small `network` container (Kubernetes'
   `pause` image) holds the network both share and publishes the port, so
   either can restart on its own. Uptime Fish switches to
   `network = "public"` and follows the routes on the client's `sdwan0`
   interface. Until it has a key, the client exits and Docker starts it
   again, waiting up to a minute between tries; `docker compose ps` shows
   it restarting, which is expected.

3. In the Admin Console, open the service account, choose **Generate Key**
   and download the key file. As an owner, open **Settings → Private
   networks** in Uptime Fish and upload it. The client starts with it
   within about a minute, and the page shows the ranges checks may reach.

Monitor a Resource by the name or address you gave it in Twingate, such as
`https://wiki.internal.example`. A DNS Resource's name resolves, through
Twingate's resolvers, to an address in `100.96.0.0/12`, which the client
routes. Names that are not Resources still resolve to their public
addresses.

Some things to know:

- **Fails closed.** When the client stops or crashes, its interface and
  routes vanish, and checks lose access to Twingate within about three
  seconds. Uptime Fish also follows changes to `/etc/resolv.conf`, which
  the client points at its resolvers, within two seconds; while the client
  is down after a crash, names it served stop resolving.
- **Only what Twingate routes, and only private ranges.** Uptime Fish adds
  ranges routed through the client's interface that lie wholly inside
  `10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, `100.64.0.0/10` or
  `fc00::/7`, minus anything a more specific route sends elsewhere, such as
  the containers' own Docker network. Public addresses are reachable
  anyway; a default route or a broader range adds nothing; the guarded
  addresses listed above stay refused. CIDR and IP Resources work the same
  way, provided the client routes them through its interface; that case has
  not been tested yet.
- **The key is a secret.** Whoever holds it can reach the service account's
  Resources. Uptime Fish writes it to the key file only, readable by its
  owner alone, and never shows, logs or stores it in the database; the
  page shows only its network and key id. Back up the `twingate-key`
  volume as you would a password, or not at all: a new key can always be
  generated.
- **Replacing or removing a key.** A client that is already connected keeps
  its key until it restarts, so after uploading a new key run
  `docker compose -f deploy/docker-compose.yml -f deploy/docker-compose.twingate.yml restart twingate`.
  **Remove key** empties the key file, so the client cannot connect after
  its next restart; revoke the key in the Admin Console to cut it off at
  once. The file is emptied rather than deleted because the client's
  container mounts it and could not start without it.
- **Who can change the key.** Only owners can upload or remove it. Uptime
  Fish's container mounts the key volume read-write for this, so it can
  choose which service account the client connects as, though it holds no
  capability and cannot change the client otherwise. To keep the key out
  of its reach, remove the `twingate-key` mount and
  `UPTIMEFISH_CHECKS_TWINGATE_KEY_PATH` from Uptime Fish in the Compose
  file and copy the key into the volume yourself; the page then shows the
  connection but offers no upload.
- **Linux only.** The routing table is read from `/proc/net/route` and
  `/proc/net/ipv6_route`. Elsewhere the page says Twingate is unsupported,
  and checks reach none of it.
- **Updating Twingate.** The Compose file pins the client's image. After
  changing it, check that the page still shows the connection and ranges.

On a host install with Twingate's own client package in headless mode,
set both of these, or checks keep the default `network = "any"` and reach
everything whatever Twingate's state:

```toml
[checks]
network = "public"
twingate_interface = "sdwan0"
```

Set `twingate_key_path` too only if the `uptimefish` user should be able to
write the client's key file; otherwise give the key to the client as
Twingate's documentation describes.

Twingate is a trademark of Twingate Inc. Uptime Fish is not affiliated with
or endorsed by Twingate.

### TLS certificates

The image has no OpenSSL. All TLS is rustls. Two sets of roots are used:

- **TLS certificate checks** and **Postgres TLS** use the Mozilla root set
  built into the binary.
- **HTTP checks, webhooks and chat alerts, and SMTP** use the operating
  system's certificate store, read from `/etc/ssl/certs`.

So the host or image needs CA certificates. The distroless image ships
Debian's `ca-certificates`, and a server install usually has them. To trust
a private CA for HTTP checks, add it to the system store. In Docker, mount a
bundle over `/etc/ssl/certs/ca-certificates.crt`.

## Push agent

`uptimefish-agent` checks monitors from inside a network the server cannot
reach, such as an office LAN, and pushes the results to the server. It
only connects out, over HTTPS; nothing connects to it. Turn agents on in
the server with `[agents] enabled = true`, add one under **Settings →
Agents**, and set a monitor's **Runs from** to it.

### Running the agent

Each release publishes the agent's image, `ghcr.io/esaueng/uptimefish-agent`,
for `linux/amd64` and `linux/arm64`, tagged like the server's. The agent
needs an `https://` address for the server, so set `server.base_url` to the
address agents reach it at.

When you add an agent, or a token for one, under **Settings → Agents**, the
dashboard shows the token and a command that installs the agent. The
command holds the server's `server.base_url`, the agent's id (4294967296
here), the image of the server's own version and the private ranges you
give the form (they are not stored), but not the token:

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

`uptimefish-agent save-token` asks for the token and reads it with echo
off when standard input is a terminal (`docker run -it`), and puts the
terminal back afterwards, whether it ends with Enter, an error, Ctrl-D,
Ctrl-C, `Ctrl+\`, SIGTERM or SIGHUP; it ignores Ctrl+Z while it asks, so
the prompt is never suspended with echo off. Otherwise it reads standard
input to the end, so `printf '%s\n' "$token" | docker run --rm -i ...
save-token` works in a script; the token is then in that script, not typed.
It checks the token and writes it atomically as `token_file` (by default
`/run/secrets/uptimefish-agent/token`), mode 0400. It needs no other
setting and never prints the token. In the image that directory belongs to
the agent's user, UID 10001, mode 0700, so a new named volume mounted there
does too, and `save-token`, running as that user, can write to it. The
agent then runs read-only, without capabilities, with the volume mounted
read-only.

The volume and the container are named
`uptimefish-agent-<server>-<hash>-<id>`: the server's host, and port if it
has one, in lowercase letters, digits and dashes, at most 24 long; a short
hash of the server's full address, which tells apart servers whose
readable part is the same; then the agent's id. Agents on one machine
keep their own tokens, even agents of different servers, whose ids can be
the same. Should two installs still pick one name (two servers both left
at the default `http://localhost:8080`, say), the second stops at
`save-token`, which never replaces a token already in the volume, and the
first agent keeps its token. Then set `server.base_url` on the new
agent's server to that server's own address, create a new token for the
agent, and run the command shown then, which names the agent after that
address; don't edit names in the command by hand, as the rotation command
would not follow. Never use `--replace` to get past that stop: it would
take the other agent's token away. Without
ranges the command leaves out `UPTIMEFISH_AGENT_ALLOW_CIDRS`, and the agent
checks public addresses only. To rotate the token, run only the
`save-token` part, the first three lines without the final `\`, with
`--replace` added after `save-token`, paste the new token, then revoke the
old one; the agent reads the file again when
the server refuses the old token, with no restart.

To keep the token in a directory on the host instead, readable only by UID
10001, mount that directory read-only:

```sh
sudo install -d -m 0700 -o 10001 -g 10001 /srv/uptimefish-agent
sudo install -m 0400 -o 10001 -g 10001 /dev/stdin /srv/uptimefish-agent/token
# paste the token, then press Ctrl-D

docker run -d --name uptimefish-agent-uptime-example-com-76b2793b-4294967296 --restart unless-stopped \
  --read-only --cap-drop ALL --security-opt no-new-privileges \
  -v /srv/uptimefish-agent:/run/secrets/uptimefish-agent:ro \
  -e UPTIMEFISH_AGENT_SERVER_URL=https://uptime.example.com \
  -e UPTIMEFISH_AGENT_ALLOW_CIDRS=192.168.1.0/24 \
  ghcr.io/esaueng/uptimefish-agent:X.Y.Z
```

Or use [`docker-compose.agent.yml`](docker-compose.agent.yml), whose
comments walk through the same steps. To run an unreleased version, build
the image from the repository root:

```sh
docker buildx build -f deploy/Dockerfile.agent -t uptimefish-agent .
```

Without Docker, build the binary with
`cargo build --release -p uptimefish-agent` and run
`uptimefish-agent --config /etc/uptimefish-agent.toml` as an unprivileged
user.

Check the settings, the token file and the effective network policy
without contacting the server (with `/srv/uptimefish-agent` in place of
the volume for a host directory):

```sh
docker run --rm -v uptimefish-agent-uptime-example-com-76b2793b-4294967296:/run/secrets/uptimefish-agent:ro \
  -e UPTIMEFISH_AGENT_SERVER_URL=https://uptime.example.com \
  -e UPTIMEFISH_AGENT_ALLOW_CIDRS=192.168.1.0/24 \
  ghcr.io/esaueng/uptimefish-agent:X.Y.Z check-config
```

### Agent configuration

A TOML file given by `--config` or `UPTIMEFISH_AGENT_CONFIG`, and
`UPTIMEFISH_AGENT_<KEY>` variables, which win over the file. The file has
no sections. Unknown keys are errors and an empty variable counts as
unset, as for the server.

| Key | Default | Environment variable |
| --- | --- | --- |
| `server_url` | required; `https://` | `UPTIMEFISH_AGENT_SERVER_URL` |
| `token_file` | required; `/run/secrets/uptimefish-agent/token` in the image, and for `save-token` | `UPTIMEFISH_AGENT_TOKEN_FILE` |
| `allow_insecure_http` | `false` | `UPTIMEFISH_AGENT_ALLOW_INSECURE_HTTP` |
| `network` | `public`, the only value | `UPTIMEFISH_AGENT_NETWORK` |
| `allow_cidrs` | none | `UPTIMEFISH_AGENT_ALLOW_CIDRS` (comma-separated) |
| `tailscale_socket` | none; Tailscale off. An absolute path | `UPTIMEFISH_AGENT_TAILSCALE_SOCKET` |
| `twingate_interface` | none; Twingate off. An interface name, such as `sdwan0` | `UPTIMEFISH_AGENT_TWINGATE_INTERFACE` |
| `pull_interval_secs` | `60`; 5 to 60 | `UPTIMEFISH_AGENT_PULL_INTERVAL_SECS` |
| `push_interval_secs` | `60`; 5 to 60 | `UPTIMEFISH_AGENT_PUSH_INTERVAL_SECS` |
| `max_concurrent` | `32`; 1 to 1024 | `UPTIMEFISH_AGENT_MAX_CONCURRENT` |
| `log_level` | `info`; off, error, warn, info, debug or trace | `UPTIMEFISH_AGENT_LOG_LEVEL` |
| `log_format` | `text`; or `json` | `UPTIMEFISH_AGENT_LOG_FORMAT` |

The token is only ever read from `token_file`, never from the command line
or a setting, and never appears in logs or errors. Nor does any free text
the server sends, such as agent and monitor names, which the server could
use to echo the token back: the agent logs ids and counts instead. For the
same reason only the agent's own code logs: `log_level` is a plain level
(`off`, `error`, `warn`, `info`, `debug` or `trace`) and applies to it
alone, while the HTTP, TLS and DNS libraries, which log what peers send,
are always off. When the
server refuses the token, the agent logs that it was revoked or is wrong
and retries every five minutes, reading the file again each time. To
rotate it, write the new token to a file in the same directory and rename
it over `token`; the agent picks it up without a restart. Mount the
directory, as above, rather than the file alone: a bind-mounted file keeps
showing the old token after a rename on the host. `allow_insecure_http = true` allows a plain `http://`
`server_url` for local testing; the token and results then cross the
network unencrypted, and the agent warns about it at startup.

### What the agent may reach

The server decides which monitors the agent runs; the agent decides where
they may connect. Checks may reach public addresses, the ranges in
`allow_cidrs` and, if the agent follows a mesh, what that mesh allows (see
[Private networks for the agent](#private-networks-for-the-agent)), and
nothing else private, whatever monitors the server sends. The rules are
those of `checks.network = "public"` with `allow_cidrs` on the server (see
[Which addresses checks may reach](#which-addresses-checks-may-reach)):
loopback, link-local and cloud metadata addresses stay refused even when a
listed range covers them, unless the range lies wholly inside one, such as
`127.0.0.1/32`. The policy is applied to the addresses a name resolves to
and at every redirect, so a monitor, a DNS answer or a redirect cannot get
around it. A check refused by the policy reports `blocked_address`.

The agent also validates every monitor it receives, runs at most 2000,
and skips heartbeat monitors, which need no agent.

### Private networks for the agent

An agent can check devices on a Tailscale tailnet or Twingate Resources,
the way the server does (see [Tailscale](#tailscale) and
[Twingate](#twingate)). It runs the server's own code for it: set
`tailscale_socket` or `twingate_interface`, and the agent adds what the
mesh allows at the time to what its checks may reach, on top of public
addresses and `allow_cidrs`:

- **Tailscale:** the Tailscale addresses of the devices the node can see,
  only while it is connected as a tagged device.
- **Twingate:** the private ranges the client routes through its
  interface, less this machine's own addresses. Linux only.

**One mesh per agent, and one mesh per network namespace.** Setting both
is a configuration error. To check both meshes, run two agents, each with
its own client in its own network namespace: two separate Compose
projects with these overlays, or two machines. Each is an agent of its
own: add it under Settings -> Agents with its own token, and give each
project its own token directory (from one checkout, a copy of the
compose files whose `./secrets/agent` mount points elsewhere), so the two
never share a token or monitors. Never run both clients
where one agent's traffic goes: for example, not both on the host's
network with `network_mode: host`. Where both clients share a network,
Tailscale's routes take precedence over the routing table the Twingate
watcher reads, and Twingate's `100.96.0.0/12` lies inside Tailscale's
`100.64.0.0/10`, so a range allowed for Twingate could reach a tailnet
device that Tailscale's rules there would not allow.

The guarded addresses stay refused, as on the server. The agent fails
closed: while the mesh is down, logged out, untagged or unreadable, it
adds nothing, and it takes the ranges away when it stops. Its log says
when a mesh's state changes, with counts but no device names or
addresses; `check-config` and the startup log show the settings and what
they allow.

With Docker, add the mesh's client beside the agent with one overlay,
never both. Each runs the official image, unchanged, sharing a network
with the agent that a `pause` container holds, so either can restart on
its own. Neither publishes a port. For Tailscale:

```sh
docker compose -f deploy/docker-compose.agent.yml -f deploy/docker-compose.agent.tailscale.yml up -d
```

Or, for Twingate:

```sh
docker compose -f deploy/docker-compose.agent.yml -f deploy/docker-compose.agent.twingate.yml up -d
```

- **Tailscale.** Set up `tag:uptimefish` in your tailnet's access controls
  first, as for the server. The sidecar runs the server's script: it joins
  as `tag:uptimefish` with `--shields-up` and hides the login link from
  its log. The agent has no dashboard to show the link, so read it in your
  own terminal:

  ```sh
  docker compose -f deploy/docker-compose.agent.yml -f deploy/docker-compose.agent.tailscale.yml \
    exec tailscale tailscale status
  ```

  The link is a secret: whoever opens it first joins this node to their
  own tailnet. Open it, approve the device, and run the command again to
  see the devices it reaches. The agent reads tailscaled's socket through
  a read-only mount and holds no Tailscale key. As on the server,
  Tailscale's own diagnostic log keeps a copy of the link while the login
  is pending, in the `tailscale-state` volume next to the node's key, so
  keep that volume private. After connecting, check that `tailscale
  status` shows your tailnet; if it does not, run
  `docker compose … exec tailscale tailscale logout` and sign in again.
- **Twingate.** Save the service account's key as
  `deploy/secrets/twingate/service_key.json`, readable by root only, before
  starting. Only the Twingate client mounts it, read-only; the agent never
  sees it. After replacing the key, run the same `docker compose` command
  with `up -d --force-recreate twingate`.

Without Docker, run the mesh's client on the host and point the agent at
it, for example `tailscale_socket = "/var/run/tailscale/tailscaled.sock"`
after `sudo tailscale up --advertise-tags=tag:uptimefish --shields-up`, or
`twingate_interface = "sdwan0"` with Twingate's headless client.

### How it runs

- It fetches its monitors every `pull_interval_secs`, with the list's ETag,
  and applies added, changed and removed monitors at once.
- Checks run on the same schedule slots a server would use, at most
  `max_concurrent` at a time.
- Results are pushed every `push_interval_secs`, or as soon as 1000 are
  waiting, gzip-compressed. A batch keeps its id until the server answers
  200, so a retry is never counted twice. Batches go one at a time, oldest
  first, because the server keeps a result older than one it already
  applied as history only.
- A batch answered 413, as by a proxy with a smaller body limit, is split
  in two and sent again, older half first, and batches stay that small for
  an hour. A single result answered 413 is kept and sent again every five
  minutes, with an error in the log, until it is delivered or an hour
  old.
- While the server cannot be reached, results wait in memory: up to
  100000, and none older than 55 minutes, which the server would refuse.
  The oldest go first, and the agent logs how many it dropped.
- A batch the server refuses with one of its own error codes, such as
  `invalid_body`, is dropped and logged; a 4xx without one, as from a
  proxy, is retried like any other failure. Network errors are logged by
  kind only, never with their text, which can carry what the peer sent.
- Failed calls are retried with jittered exponential backoff up to five
  minutes. On 429 and 503 the agent waits for the server's `Retry-After`,
  at most an hour, but never less than that backoff.
- On SIGTERM it pushes what it holds, for up to ten seconds, and exits.

## Behind a reverse proxy

Put a proxy with TLS in front of Uptime Fish before exposing it. Set
`base_url` to the public https URL, so links in alerts and emails are right,
and set `trusted_proxy_header` so Uptime Fish sees the real client address
instead of the proxy's.

Only set `trusted_proxy_header` when every request comes through the proxy.
If clients can reach port 8080 directly, they can forge the header.

With systemd, bind Uptime Fish to loopback:

```toml
[server]
listen = "127.0.0.1:8080"
base_url = "https://uptime.example.com"
trusted_proxy_header = "X-Forwarded-For"
```

With Docker, keep the default `listen = "0.0.0.0:8080"` inside the
container. Docker forwards to the container's own network address, so a
container listening on loopback gets no traffic. Restrict the host side
instead, with `-p 127.0.0.1:8080:8080` as in the examples, and set the other
two keys:

```sh
  -e UPTIMEFISH_SERVER_BASE_URL=https://uptime.example.com \
  -e UPTIMEFISH_SERVER_TRUSTED_PROXY_HEADER=X-Forwarded-For \
```

**Caddy**, which gets certificates by itself:

```caddy
uptime.example.com {
	reverse_proxy 127.0.0.1:8080
}
```

Caddy sets `X-Forwarded-For` and passes `Host` through by default.

**nginx:**

```nginx
server {
    listen 443 ssl;
    http2 on;
    server_name uptime.example.com;

    ssl_certificate     /etc/letsencrypt/live/uptime.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/uptime.example.com/privkey.pem;

    location / {
        proxy_pass http://127.0.0.1:8080;
        proxy_set_header Host $host;
        # Replace, don't append, so a client can't add its own entries.
        proxy_set_header X-Forwarded-For $remote_addr;
        proxy_set_header X-Forwarded-Proto $scheme;
    }
}
```

**Status pages on their own hostnames.** A status page can have a custom
hostname, such as `status.example.com`. Uptime Fish picks the page by the
`Host` header, so the proxy must accept that hostname, hold a certificate
for it and pass `Host` through unchanged. In Caddy, list the hostname in the
site address (`uptime.example.com, status.example.com { ... }`). In nginx,
add it to `server_name` and the certificate.

## Backups

All state is in the database. Back it up, and test a restore.

### SQLite

SQLite runs in WAL mode. Recent writes sit in `uptimefish.db-wal` until
they are copied into the main file, so copying `uptimefish.db` alone while
the server runs can lose data or give a corrupt copy. Use one of these.

**Online, with the `sqlite3` tool.** `.backup` takes a consistent copy while
the server runs:

```sh
# systemd
sudo -u uptimefish sqlite3 /var/lib/uptimefish/uptimefish.db \
  ".backup '/var/lib/uptimefish/backup.db'"

# Docker: the image has no sqlite3, so use a throwaway container that
# mounts the same volume. It installs sqlite3 as root, then runs it as
# UID 10001 so any file it creates in the volume keeps the right owner.
docker run --rm -v uptimefish:/data -v "$PWD":/backup alpine:3 sh -c \
  'apk add -q sqlite setpriv && setpriv --reuid=10001 --regid=10001 --clear-groups \
     sqlite3 /data/uptimefish.db ".backup /backup/uptimefish.db"'
```

For the Docker form, `$PWD` must be writable by UID 10001.

**Offline.** Stop the server, then copy the whole data directory, including
any `-wal` and `-shm` files. A clean shutdown folds the WAL into the main
file, but copying all three is always safe.

```sh
sudo systemctl stop uptimefish
sudo cp -a /var/lib/uptimefish /var/backups/uptimefish-$(date +%F)
sudo systemctl start uptimefish
```

To restore, stop the server, put the backup file in place as
`uptimefish.db`, delete any `-wal` and `-shm` files next to it, fix the
owner and start the server.

### Postgres

```sh
pg_dump --format=custom --file=uptimefish.dump "$DATABASE_URL"

# Compose
docker compose -f deploy/docker-compose.postgres.yml exec -T postgres \
  pg_dump -U uptimefish --format=custom uptimefish > uptimefish.dump
```

Restore into an empty database with `pg_restore --no-owner -d <url>
uptimefish.dump`.

## Upgrades

### Paired upgrade to 0.11.0

1. Check that both nodes are healthy, the standby is streaming and
   only one node is sending alerts. Confirm the witness is reachable.
   Verify both release archives against `SHA256SUMS`.
   Take a physical PostgreSQL base backup of the primary. After it finishes,
   create a uniquely named restore point and record its name with the backup.
   Force a WAL switch and verify uninterrupted archived WAL from the start
   of the backup through the restore point. Before migrating, verify that
   you can restore to that point on an isolated instance. The `pg_dump`
   above cannot be used for [point-in-time recovery](https://www.postgresql.org/docs/current/continuous-archiving.html).
   Save the current binaries and configuration. Ensure deployment automation
   cannot restore an older binary on its own after the schema changes.
2. Upgrade Node A first. Confirm migration 0008 succeeded, A is ready and
   checks are running. Keep the old B process running until its upgrade.
   It cannot restart against schema 0008. If A fails, stop the rollout
   and follow the recovery instructions below.
3. Wait for the standby to replay migration 0008 and the primary's
   `cluster_id`. Verify the standby connection can read the account and
   remains in recovery. Check free space on the spool filesystem. Install
   B's matching binary together with its standby credential and any
   `[spool]` settings. Keep `database.migrate = false` on B. Older versions
   reject the new configuration keys.
4. Check both versions and readiness responses, one active sender,
   replication, recent checks and alert delivery. Inspect `spool status`
   on B. Investigate pending sessions before declaring the upgrade complete.
   Test outage and recovery on an isolated pair before a live failover drill.

If migration 0008 committed, prefer a forward fix. **Restoring loses all
writes after the restore point and can resend alerts.** An alert pending
at that point may have reached its recipients later. Restoring removes
the sent marker, so a restarted engine may deliver the alert again.

To return to 0.10.0 after migrating from schema 0007:

1. Stop both applications and keep them stopped through recovery. Move
   B's entire spool to a safe location outside the active spool path.
   Keep the journals for reconciliation. A future migration creates a
   new `cluster_id`, so pending sessions from the old identity would block
   B's startup replay. Do not force them into the new database.
2. Restore the primary from the physical backup, targeting the recorded
   restore point by name. Replaying WAL past that point can apply 0008
   again. Verify schema 0007 before continuing.
3. Reseed the standby from the restored primary and verify replication.
   Restore both 0.10.0 binaries and their original configurations.
   Start A, verify readiness, then start B and check both roles.

### General upgrade procedure

The server applies pending database migrations when it starts. Migrations
only move forward, so take a backup before every upgrade. To go back to an
older version, restore the backup taken before the upgrade.

```sh
# Docker Compose
docker compose -f deploy/docker-compose.yml pull
docker compose -f deploy/docker-compose.yml up -d

# systemd
sudo systemctl stop uptimefish
sudo install -m 0755 uptimefish /usr/local/bin/uptimefish
sudo systemctl start uptimefish
```

To run migrations by themselves first, for example to watch them on a large
database, run `uptimefish migrate`.

A node with `database.migrate = false` never migrates. Upgrade the server
that owns the database first, or run `uptimefish migrate` against the
primary, then the node: until its migrations match, it refuses to start.

Read the release notes before skipping versions.

A server older than the database's newest migration refuses to start, so to
go back past a migration, restore the backup taken before that upgrade.
**For schema 0008 or later, do not use the outbox downgrade below.**
It cannot make the database compatible with an earlier binary.

Only on PostgreSQL at schema 0007, you can downgrade to 0.8.0 by removing
the alert outbox. This permanently deletes the outbox and the delivery
log’s links to it. Stop every server first and run the entire transaction
together. The guard aborts the transaction unless the latest migration is 0007.

```sql
BEGIN;
DO $$
BEGIN
    IF (SELECT max(version) FROM _sqlx_migrations) IS DISTINCT FROM 7 THEN
        RAISE EXCEPTION 'Outbox downgrade requires schema 0007';
    END IF;
END $$;
ALTER TABLE deliveries DROP COLUMN outbox_id, DROP COLUMN lease_epoch,
    DROP COLUMN subscriber_id;
DROP TABLE alert_outbox_claims;
DROP TABLE alert_outbox;
DELETE FROM _sqlx_migrations WHERE version IN (6, 7);
COMMIT;
```

On Postgres, `0007` builds an index with `CREATE INDEX CONCURRENTLY`, which
does not block the delivery log's reads and writes but waits for every
transaction already open on the database to end, so a long one delays it. If
the build fails or is interrupted, the migration is not recorded, and the
next `uptimefish migrate` (or start with `database.migrate = true`) drops the
unfinished index and builds it again.

### Upgrading from UptimeWorker

Uptime Fish was called UptimeWorker up to 0.1.0. The rename changed every
name, with no fallback to the old ones, so an existing install needs these
one-time steps. Take a backup first (see [Backups](#backups)), and follow the
procedure for your setup from start to finish.

**systemd.** Stop the old service, install the new binary and unit, and move
the config and data to the new names. The data directory is readable only by
its owner, so the rename runs in a root shell:

```sh
sudo systemctl disable --now uptimeworker
sudo install -m 0755 uptimefish /usr/local/bin/uptimefish
sudo install -m 0644 deploy/uptimefish.service /etc/systemd/system/
sudo useradd --system --home-dir /var/lib/uptimefish --shell /usr/sbin/nologin uptimefish
sudo mv /etc/uptimeworker /etc/uptimefish
sudo mv /var/lib/uptimeworker /var/lib/uptimefish
sudo sh -c 'cd /var/lib/uptimefish && for f in uptimeworker.db*; do
  [ -e "$f" ] && mv "$f" "uptimefish${f#uptimeworker}"; done; ls -l'
```

Continue only if the listing shows your database file and no
`uptimeworker.db`. With the default settings that file is `uptimefish.db`; a
database you named yourself keeps its name, and a Postgres install has none.

Next, point the config at the moved directories, and rename the variable
names (only at the start of a line) in the env file. Other values, such as a
Postgres URL, stay as they are:

```sh
sudo sed -i \
  -e 's#/var/lib/uptimeworker/uptimeworker\.db#/var/lib/uptimefish/uptimefish.db#g' \
  -e 's#/var/lib/uptimeworker/#/var/lib/uptimefish/#g' \
  -e 's#/etc/uptimeworker/#/etc/uptimefish/#g' \
  /etc/uptimefish/config.toml /etc/uptimefish/env
sudo sed -i -E 's/^([[:space:]]*(export[[:space:]]+)?)UPTIMEWORKER_/\1UPTIMEFISH_/' \
  /etc/uptimefish/env
sudo chown -R uptimefish:uptimefish /var/lib/uptimefish
sudo chgrp -R uptimefish /etc/uptimefish
sudo systemd-run --pty --wait --collect \
  -p User=uptimefish -p Group=uptimefish \
  -p WorkingDirectory=/var/lib/uptimefish \
  -p EnvironmentFile=-/etc/uptimefish/env \
  -E UPTIMEFISH_CONFIG=/etc/uptimefish/config.toml \
  /usr/local/bin/uptimefish check-config
sudo systemctl daemon-reload
sudo systemctl enable --now uptimefish
```

Leave out `/etc/uptimefish/env` (and the second `sed`) if you don't have that
file, and check `check-config` shows the database you expect before starting.
Once the
new service runs, remove `/etc/systemd/system/uptimeworker.service`,
`/usr/local/bin/uptimeworker` and the `uptimeworker` user.

**Docker Compose with SQLite.** The project is now `uptimefish`, so its
volume is `uptimefish_data`. Stop the old stack, copy the old volume into a
new one, rename the database file, and check the result before starting:

```sh
docker stop uptimeworker-uptimeworker-1
docker volume create uptimefish_data
docker run --rm -v uptimeworker_data:/from:ro -v uptimefish_data:/to alpine sh -c '
  cp -a /from/. /to/ && cd /to &&
  for f in uptimeworker.db*; do [ -e "$f" ] && mv "$f" "uptimefish${f#uptimeworker}"; done; ls -l'
```

Continue only if the listing shows `uptimefish.db`. Then start the new stack:

```sh
docker compose -f deploy/docker-compose.yml up -d
```

**Docker Compose with Postgres.** The database and role are now
`uptimefish`, and Postgres only creates them in an empty volume, so the data
moves with a dump and restore into a fresh `uptimefish_postgres` volume:

```sh
# 1. Dump the old database while its Postgres still runs.
docker stop uptimeworker-uptimeworker-1
docker exec uptimeworker-postgres-1 pg_dump -U uptimeworker -Fc uptimeworker > uptimeworker.dump
docker stop uptimeworker-postgres-1

# 2. Rename the settings the new compose file reads. The URL keeps its
#    password exactly as written, including any %-encoding.
sed -i -E 's/^([[:space:]]*(export[[:space:]]+)?)UPTIMEWORKER_/\1UPTIMEFISH_/' deploy/.env
sed -i -E -e 's#^(postgres(ql)?://)uptimeworker:#\1uptimefish:#' \
  -e 's#(@[^/]*/)uptimeworker([?]|$)#\1uptimefish\2#' \
  deploy/secrets/database_url
cat deploy/secrets/database_url   # expect postgres://uptimefish:...@postgres:5432/uptimefish

# 3. Start only the new Postgres, wait until it is healthy, restore, and
#    start Uptime Fish only if the restore succeeded.
docker compose -f deploy/docker-compose.postgres.yml up -d --wait postgres
docker compose -f deploy/docker-compose.postgres.yml exec -T postgres \
  pg_restore -U uptimefish -d uptimefish --no-owner --exit-on-error < uptimeworker.dump \
  && docker compose -f deploy/docker-compose.postgres.yml up -d
```

Skip the `deploy/.env` line if you don't have that file. If the restore
fails, fix the cause, then remove the new volume
(`docker compose -f deploy/docker-compose.postgres.yml down -v`) and repeat
step 3, so the restore always starts from an empty database.

Container names follow `<project>-<service>-1`; check `docker ps -a` if
yours differ. When the new stack works, remove the old containers and
volumes.

**Webhook receivers and API clients.** Signed webhooks now arrive with
`X-UptimeFish-Timestamp` and `X-UptimeFish-Signature` (same algorithm and
secret), and API clients that use session cookies must send
`X-UptimeFish-CSRF`. Update both before or right after the upgrade.

## Logs and health

Uptime Fish logs to standard error. Set `log.format = "json"` for a log
collector.

```sh
docker logs -f uptimefish
docker compose -f deploy/docker-compose.yml logs -f
journalctl -u uptimefish -f
```

`GET /healthz` answers `200 {"status":"ok"}` while the process serves
requests: use it for liveness. `GET /readyz` also checks that the database
answers and the check engine schedules checks, and reports how each part
is doing:

```json
{"status":"ready","role":"active","version":"0.3.0","started_at":1796800000000,"uptime_seconds":86400,
 "storage":{"reachable":true,"latency_ms":2},
 "engine":{"running":true,"stats":{"monitors_scheduled":12,"checks_in_flight":0,
  "checks_completed":3456,"skipped_slots":0,"notifications_sent":2,"notification_failures":0,
  "check_results_stored":3455,"emails_sent":1,"email_failures":0,"last_check_at":1796886399000,
  "last_notification_at":1796880000000,"last_notification_failure_at":null,
  "last_email_at":1796880000000,"last_email_failure_at":null}},
 "email":{"configured":true,"sent":1,"failures":0,
  "last_sent_at":1796880000000,"last_failure_at":null},
 "witness":{"configured":true,"reachable":true,"lease":"held"}}
```

Times are Unix milliseconds, and `null` when it has not happened since the
engine started. `last_check_at` falling behind while monitors are
scheduled means checks have stalled; a recent `email.last_failure_at`
means alert emails are failing, and `email.configured` is false when no
`[smtp]` server is set.

`role` is what the node does: `active` when it checks and sends alerts,
which is always the case without a `[witness]` section;
`active_without_lease` when it does so while the witness cannot be
reached; `passive` when it checks nothing because the witness refused it
the lease or it yields to its peer; and `starting` before the witness first answers (see
[Alert-lease witness](#alert-lease-witness)). The engine's counters count
from when the engine last started, which with a witness is when the node
last became active. `engine.running` is true once the engine has loaded
its monitors and schedules checks, and false while it loads, after it
stops, and while the node is passive, when the counters are those of its
last active spell. While B schedules checks from a standby, `role` is
`degraded`. Readiness returns HTTP 503 and peer readiness stays false
while the journal is pending.

`witness` is the alert lease as the node last saw it. `lease` is `held`
while the node may send alerts under its grant, and `lapsed` once that
deadline has passed before the next grant, whether or not the witness
answers; a node whose lease lapsed while the witness could not be reached
can continue an existing engine as `active_without_lease`. An idle B
stays passive while A answers or polls it. If B cannot get an answer
from A, it waits eight seconds after the last authenticated peer contact
before starting without a grant. This allows three seconds for the last
reply, two for the poll interval and three for the next request. A live
grant takes precedence.
The lease is `not_held` when the
witness refused, because another node holds the lease, because a grant
whose reply was lost has yet to expire, or because it does not accept the
node's token. It is `unknown` until the witness
first answers. `reachable` says whether the last request got a definite
answer: a valid grant, or a status below `500` other than `429` or a `200`
that is not a grant. Without a `[witness]` section, `configured` is false and the
other two are `null`. With a [peer](#the-other-node), a `peer` section
follows: `{"configured":true,"reachable":true,"last_seen_sending":false}`.

It answers 503, with `status` `unavailable` or `stopping`, when the
database does not answer within 2 seconds, an active node's engine is
still loading its monitors or has stopped, the node is still `starting`,
a passive node's witness client has stopped, or shutdown has begun; the
other details never change the status code. A passive node that is otherwise healthy answers 200. Use it for
readiness and for load balancer health checks. Neither endpoint needs
authentication or shows secrets, settings or error messages.

The image has no shell or HTTP client, so it has no Docker `HEALTHCHECK`,
and a Compose `healthcheck` has nothing to run inside the container. Probe
`/healthz` from outside instead. In Kubernetes:

```yaml
livenessProbe:
  httpGet: { path: /healthz, port: 8080 }
readinessProbe:
  httpGet: { path: /readyz, port: 8080 }
```

The server shuts down gracefully on `SIGTERM` or Ctrl-C: it stops accepting
connections and gives checks and alerts in flight 10 seconds, and open
requests 12, to finish. With a witness configured, it then gives a lease
request in flight up to 3 seconds and releases the alert lease, waiting at
most 3 seconds more. It then closes the database, waiting at most 3 seconds
for connections a stuck request still holds, and exits 0: at most about 15
seconds in all, or 22 with a witness.
`docker stop`, Compose (`stop_grace_period: 30s`) and the systemd unit
(`TimeoutStopSec=30s`) give it 30 seconds before killing it.

## Uninstall

Back up first if you might want the data later.

**Docker:**

```sh
docker rm -f uptimefish
docker volume rm uptimefish        # deletes all data
```

**Compose:**

```sh
docker compose -f deploy/docker-compose.yml down -v       # -v deletes all data
docker compose -f deploy/docker-compose.postgres.yml down -v
rm -rf deploy/secrets deploy/.env
```

**systemd:**

```sh
sudo systemctl disable --now uptimefish
sudo rm /etc/systemd/system/uptimefish.service /usr/local/bin/uptimefish
sudo systemctl daemon-reload
sudo rm -rf /var/lib/uptimefish /etc/uptimefish   # deletes all data and config
sudo userdel uptimefish
```
