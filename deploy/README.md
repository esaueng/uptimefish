# Running UptimeWorker

UptimeWorker is one binary, `uptimeworker`. It stores everything in SQLite or
Postgres and needs nothing else. This guide covers running it with Docker,
with Docker Compose and Postgres, or as a systemd service.

Files in this directory:

| File | What it is |
| --- | --- |
| `Dockerfile` | The container image. Build from the repository root. |
| `docker-compose.yml` | UptimeWorker on SQLite, data in a named volume. |
| `docker-compose.postgres.yml` | UptimeWorker on Postgres 17. |
| `.env.example` | Optional settings for the Postgres compose file. |
| `uptimeworker.service` | A hardened systemd unit for the binary. |
| `config.example.toml` | Every configuration key, with its default. |

## Quick start

### Docker

```sh
docker volume create uptimeworker
docker run -d --name uptimeworker \
  -p 127.0.0.1:8080:8080 \
  -v uptimeworker:/var/lib/uptimeworker \
  -e UPTIMEWORKER_DATABASE_URL=sqlite:///var/lib/uptimeworker/uptimeworker.db \
  ghcr.io/esaueng/uptimeworker:latest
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

The image runs as UID 10001, keeps its data in the `/var/lib/uptimeworker`
volume and listens on port 8080. It starts `uptimeworker serve` by default.
Run any other subcommand by naming it:

```sh
docker run --rm ghcr.io/esaueng/uptimeworker:latest version
```

To use a config file, mount it and point `UPTIMEWORKER_CONFIG` at it:

```sh
  -v /srv/uptimeworker/config.toml:/etc/uptimeworker/config.toml:ro \
  -e UPTIMEWORKER_CONFIG=/etc/uptimeworker/config.toml \
```

Images are published for `linux/amd64` and `linux/arm64`. Tags follow the
release: `1.2.3`, `1.2` and `latest`. Pin a version in production.
Images are published from release tags only. To run an unreleased version,
or before the first release, build the image from the repository root under
the same name:

```sh
docker buildx build -f deploy/Dockerfile -t ghcr.io/esaueng/uptimeworker:latest .
```

To build the image yourself, from the repository root:

```sh
docker buildx build -f deploy/Dockerfile -t uptimeworker .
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
printf 'postgres://uptimeworker:%s@postgres:5432/uptimeworker' "$pw" \
  > deploy/secrets/database_url
chmod 644 deploy/secrets/*
docker compose -f deploy/docker-compose.postgres.yml up -d
```

Compose bind-mounts secret files as they are, so they must be readable by the
container's user. The `700` directory keeps other users on the host out. Both
`deploy/secrets/` and `deploy/.env` are in `.gitignore`.

Postgres starts first. UptimeWorker waits until `pg_isready` passes, then
runs its migrations and starts.

### Binary and systemd

Download the binary from a
[release](https://github.com/esaueng/uptimeworker/releases), build it, or take
it from the image:

```sh
# A release: pick the version and x86_64 or aarch64.
version=1.2.3 target=x86_64-unknown-linux-gnu
curl -fLO "https://github.com/esaueng/uptimeworker/releases/download/v$version/uptimeworker-$version-$target.tar.gz"
curl -fLO "https://github.com/esaueng/uptimeworker/releases/download/v$version/SHA256SUMS"
sha256sum --check --ignore-missing SHA256SUMS &&
  tar -xzf "uptimeworker-$version-$target.tar.gz"
# or build it
cargo build --release --locked -p uptimeworker-server
# or copy it out of the image
id=$(docker create ghcr.io/esaueng/uptimeworker:latest)
docker cp "$id":/usr/local/bin/uptimeworker ./uptimeworker
docker rm "$id"
```

The binary needs only glibc at run time (2.35 or later for the release
binaries). Install it with the unit, changing the first path to wherever
your binary is:

```sh
sudo install -m 0755 target/release/uptimeworker /usr/local/bin/uptimeworker
sudo useradd --system --home-dir /var/lib/uptimeworker \
  --shell /usr/sbin/nologin uptimeworker
sudo install -d -m 0755 /etc/uptimeworker
sudo install -m 0640 -g uptimeworker deploy/config.example.toml \
  /etc/uptimeworker/config.toml
sudo install -m 0644 deploy/uptimeworker.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now uptimeworker
```

The unit runs as the `uptimeworker` user. systemd creates
`/var/lib/uptimeworker` for it. The unit reads
`/etc/uptimeworker/config.toml` and, if it exists, the environment file
`/etc/uptimeworker/env`. Put secrets in the environment file, mode `0640`,
owner `root`, group `uptimeworker`.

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
`UPTIMEWORKER_PASSWORD`, or from the file named by
`UPTIMEWORKER_PASSWORD_FILE`, or prompts for it on a terminal:

```sh
# Docker
docker exec -it uptimeworker uptimeworker create-user --email you@example.com --role owner

# Compose
docker compose -f deploy/docker-compose.yml exec uptimeworker \
  uptimeworker create-user --email you@example.com --role owner

# systemd: the same user, config and environment file as the service
sudo systemd-run --pty --wait --collect \
  -p User=uptimeworker -p Group=uptimeworker \
  -p WorkingDirectory=/var/lib/uptimeworker \
  -p EnvironmentFile=-/etc/uptimeworker/env \
  -E UPTIMEWORKER_CONFIG=/etc/uptimeworker/config.toml \
  /usr/local/bin/uptimeworker create-user --email you@example.com --role owner
```

Roles are `owner`, `admin` and `viewer`. Run admin commands such as
`create-user` and `migrate` the same way as the service, as above. Then they
use the same database, and files in the data directory keep the right
owner.

## Configuration

Settings come from a TOML file, given by `--config <path>` or
`UPTIMEWORKER_CONFIG`, and from environment variables. Each key has a
variable named `UPTIMEWORKER_<SECTION>_<KEY>`, which wins over the file.
[`config.example.toml`](config.example.toml) lists every key with a comment.

Check a config without starting the server:

```sh
uptimeworker check-config
```

| Key | Default | Environment variable |
| --- | --- | --- |
| `server.listen` | `0.0.0.0:8080` | `UPTIMEWORKER_SERVER_LISTEN` |
| `server.base_url` | `http://localhost:8080` | `UPTIMEWORKER_SERVER_BASE_URL` |
| `server.trusted_proxy_header` | unset | `UPTIMEWORKER_SERVER_TRUSTED_PROXY_HEADER` |
| `database.url` | see below | `UPTIMEWORKER_DATABASE_URL` |
| `checks.network` | `any` | `UPTIMEWORKER_CHECKS_NETWORK` |
| `checks.max_concurrent` | `256`, at most 100000 | `UPTIMEWORKER_CHECKS_MAX_CONCURRENT` |
| `checks.dns_upstream` | unset, system resolver | `UPTIMEWORKER_CHECKS_DNS_UPSTREAM` |
| `checks.location_name` | `local` | `UPTIMEWORKER_CHECKS_LOCATION_NAME` |
| `retention.results_days` | `90` | `UPTIMEWORKER_RETENTION_RESULTS_DAYS` |
| `retention.rollups_days` | `400` | `UPTIMEWORKER_RETENTION_ROLLUPS_DAYS` |
| `retention.deliveries_days` | `400` | `UPTIMEWORKER_RETENTION_DELIVERIES_DAYS` |
| `retention.unconfirmed_subscribers_days` | `7` | `UPTIMEWORKER_RETENTION_UNCONFIRMED_SUBSCRIBERS_DAYS` |
| `smtp.host` | unset, no email | `UPTIMEWORKER_SMTP_HOST` |
| `smtp.port` | 587, 465 or 25, by `security` | `UPTIMEWORKER_SMTP_PORT` |
| `smtp.security` | `starttls`; or `tls` or `none` | `UPTIMEWORKER_SMTP_SECURITY` |
| `smtp.username` | unset | `UPTIMEWORKER_SMTP_USERNAME` |
| `smtp.password` | unset | `UPTIMEWORKER_SMTP_PASSWORD` |
| `smtp.from` | unset; an address without a display name | `UPTIMEWORKER_SMTP_FROM` |
| `auth.allow_signup` | `false` | `UPTIMEWORKER_AUTH_ALLOW_SIGNUP` |
| `auth.session_idle_hours` | `168` | `UPTIMEWORKER_AUTH_SESSION_IDLE_HOURS` |
| `auth.session_absolute_days` | `30` | `UPTIMEWORKER_AUTH_SESSION_ABSOLUTE_DAYS` |
| `auth.subscription_link_hours` | `48` | `UPTIMEWORKER_AUTH_SUBSCRIPTION_LINK_HOURS` |
| `log.level` | `info` | `UPTIMEWORKER_LOG_LEVEL` |
| `log.format` | `text` | `UPTIMEWORKER_LOG_FORMAT` |

`database.url` is either `sqlite:///var/lib/uptimeworker/uptimeworker.db`
(three slashes, then an absolute path) or
`postgres://user:password@host:5432/database`. Add `?sslmode=verify-full` to
a Postgres URL to require TLS with a verified certificate. Postgres
URLs may only carry query parameters the driver knows: `sslmode`,
`sslrootcert`, `sslcert`, `sslkey` (or their hyphenated forms, such as
`ssl-root-cert`, and `ssl-ca`), `host`, `hostaddr`, `port`, `dbname`,
`user`, `password`, `application_name`, `options`, `options[<name>]` and
`statement-cache-capacity`. Any other name is refused at startup, because
the driver would log its value. When `database.url` is unset, the server
uses `sqlite:///var/lib/uptimeworker/uptimeworker.db` if
`/var/lib/uptimeworker` exists and is writable, and
`sqlite://./uptimeworker.db` in the working directory otherwise. Run
`uptimeworker check-config` to see the value it picks.

Unknown keys are errors, in the file and in the environment: any variable
starting with `UPTIMEWORKER_` must name a setting, apart from
`UPTIMEWORKER_CONFIG`, and `UPTIMEWORKER_PASSWORD` and
`UPTIMEWORKER_PASSWORD_FILE`, which `create-user` reads. An empty variable counts
as unset.

### Secrets

Two settings usually hold secrets: the database URL, when it carries a
Postgres password, and the SMTP password. Each can be read from a file
instead of the environment, by adding `_FILE` to the variable's name:

| Variable | File variant |
| --- | --- |
| `UPTIMEWORKER_DATABASE_URL` | `UPTIMEWORKER_DATABASE_URL_FILE` |
| `UPTIMEWORKER_SMTP_PASSWORD` | `UPTIMEWORKER_SMTP_PASSWORD_FILE` |

The file holds the value alone; one trailing newline is ignored. Any other
setting takes a `_FILE` variant the same way. Use the file
variants with Docker or Compose secrets, systemd credentials or Kubernetes
secrets, so the value stays out of `docker inspect` and process listings.

Keep secrets out of `config.toml` unless the file is readable only by root
and the service user.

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

## Behind a reverse proxy

Put a proxy with TLS in front of UptimeWorker before exposing it. Set
`base_url` to the public https URL, so links in alerts and emails are right,
and set `trusted_proxy_header` so UptimeWorker sees the real client address
instead of the proxy's.

Only set `trusted_proxy_header` when every request comes through the proxy.
If clients can reach port 8080 directly, they can forge the header.

With systemd, bind UptimeWorker to loopback:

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
  -e UPTIMEWORKER_SERVER_BASE_URL=https://uptime.example.com \
  -e UPTIMEWORKER_SERVER_TRUSTED_PROXY_HEADER=X-Forwarded-For \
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
hostname, such as `status.example.com`. UptimeWorker picks the page by the
`Host` header, so the proxy must accept that hostname, hold a certificate
for it and pass `Host` through unchanged. In Caddy, list the hostname in the
site address (`uptime.example.com, status.example.com { ... }`). In nginx,
add it to `server_name` and the certificate.

## Backups

All state is in the database. Back it up, and test a restore.

### SQLite

SQLite runs in WAL mode. Recent writes sit in `uptimeworker.db-wal` until
they are copied into the main file, so copying `uptimeworker.db` alone while
the server runs can lose data or give a corrupt copy. Use one of these.

**Online, with the `sqlite3` tool.** `.backup` takes a consistent copy while
the server runs:

```sh
# systemd
sudo -u uptimeworker sqlite3 /var/lib/uptimeworker/uptimeworker.db \
  ".backup '/var/lib/uptimeworker/backup.db'"

# Docker: the image has no sqlite3, so use a throwaway container that
# mounts the same volume. It installs sqlite3 as root, then runs it as
# UID 10001 so any file it creates in the volume keeps the right owner.
docker run --rm -v uptimeworker:/data -v "$PWD":/backup alpine:3 sh -c \
  'apk add -q sqlite setpriv && setpriv --reuid=10001 --regid=10001 --clear-groups \
     sqlite3 /data/uptimeworker.db ".backup /backup/uptimeworker.db"'
```

For the Docker form, `$PWD` must be writable by UID 10001.

**Offline.** Stop the server, then copy the whole data directory, including
any `-wal` and `-shm` files. A clean shutdown folds the WAL into the main
file, but copying all three is always safe.

```sh
sudo systemctl stop uptimeworker
sudo cp -a /var/lib/uptimeworker /var/backups/uptimeworker-$(date +%F)
sudo systemctl start uptimeworker
```

To restore, stop the server, put the backup file in place as
`uptimeworker.db`, delete any `-wal` and `-shm` files next to it, fix the
owner and start the server.

### Postgres

```sh
pg_dump --format=custom --file=uptimeworker.dump "$DATABASE_URL"

# Compose
docker compose -f deploy/docker-compose.postgres.yml exec -T postgres \
  pg_dump -U uptimeworker --format=custom uptimeworker > uptimeworker.dump
```

Restore into an empty database with `pg_restore --no-owner -d <url>
uptimeworker.dump`.

## Upgrades

The server applies pending database migrations when it starts. Migrations
only move forward, so take a backup before every upgrade. To go back to an
older version, restore the backup taken before the upgrade.

```sh
# Docker Compose
docker compose -f deploy/docker-compose.yml pull
docker compose -f deploy/docker-compose.yml up -d

# systemd
sudo systemctl stop uptimeworker
sudo install -m 0755 uptimeworker /usr/local/bin/uptimeworker
sudo systemctl start uptimeworker
```

To run migrations by themselves first, for example to watch them on a large
database, run `uptimeworker migrate`.

Read the release notes before skipping versions.

## Logs and health

UptimeWorker logs to standard error. Set `log.format = "json"` for a log
collector.

```sh
docker logs -f uptimeworker
docker compose -f deploy/docker-compose.yml logs -f
journalctl -u uptimeworker -f
```

`GET /healthz` answers `200 {"status":"ok"}` while the process serves
requests: use it for liveness. `GET /readyz` also checks that the database
answers and the check engine runs, and reports the engine's counters:

```json
{"status":"ready","version":"0.1.0","storage":{"reachable":true},
 "engine":{"running":true,"stats":{"monitors_scheduled":12,"checks_in_flight":0,
 "checks_completed":3456,"skipped_slots":0,"notifications_sent":2,"notification_failures":0}}}
```

It answers 503, with `status` `unavailable` or `stopping`, when the database
does not answer within 2 seconds, the engine has stopped, or shutdown has
begun. Use it for readiness and for load balancer health checks. Neither
endpoint needs authentication or shows secrets.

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
requests 12, to finish. It then closes the database, waiting at most 3
seconds for connections a stuck request still holds, and exits 0: at most
about 15 seconds in all.
`docker stop`, Compose (`stop_grace_period: 30s`) and the systemd unit
(`TimeoutStopSec=30s`) give it 30 seconds before killing it.

## Uninstall

Back up first if you might want the data later.

**Docker:**

```sh
docker rm -f uptimeworker
docker volume rm uptimeworker        # deletes all data
```

**Compose:**

```sh
docker compose -f deploy/docker-compose.yml down -v       # -v deletes all data
docker compose -f deploy/docker-compose.postgres.yml down -v
rm -rf deploy/secrets deploy/.env
```

**systemd:**

```sh
sudo systemctl disable --now uptimeworker
sudo rm /etc/systemd/system/uptimeworker.service /usr/local/bin/uptimeworker
sudo systemctl daemon-reload
sudo rm -rf /var/lib/uptimeworker /etc/uptimeworker   # deletes all data and config
sudo userdel uptimeworker
```
