# UptimeWorker REST API, version 1

Every endpoint below is under `/api/v1` unless it starts with `/ping` or
`/healthz`. Requests and responses are JSON (`Content-Type:
application/json`). Times are Unix milliseconds (UTC), durations are
milliseconds unless a field says seconds, and ids are integers.

## Authentication

Each request is authenticated by one of:

- **Session cookie.** `POST /auth/login` (or `/setup`, `/signup`) sets it.
  It is named `__Host-uw_session` when the service's base URL is https, and
  `uw_session` when it is plain http (local self-hosting). It is `HttpOnly`,
  `SameSite=Lax`, `Path=/`, and `Secure` on https. The token is 256 random
  bits; the server stores only its SHA-256. A session ends after 7 days
  without use or 30 days after login, whichever is first (both
  configurable). Logging in replaces the session the browser presented.
- **API token.** `Authorization: Bearer uw_<64 hex digits>`. Create one with
  `POST /tokens`; the secret is shown only in that response and stored
  hashed. A token acts as the user who created it, with their role.
  A `read_only` token may only make GET and HEAD requests (403
  `read_only_token` otherwise).

If an `Authorization` header is present it alone decides; an invalid token
is 401 even when a valid cookie is also sent.

### CSRF

A request that changes state (any method other than GET, HEAD, OPTIONS and
TRACE) and has no `Authorization` header must:

1. send `X-UptimeWorker-CSRF` with any non-empty value, or htmx's
   `HX-Request: true`; and
2. if it has an `Origin` header (else a `Referer`), come from the base URL's
   origin or from the origin matching its `Host` header; and
3. if it has `Sec-Fetch-Site`, have the value `same-origin` or `none`.

Otherwise it is rejected with 403 `csrf`. This applies to login, setup and
logout as well. htmx pages pass the check without extra markup, because htmx
sends `HX-Request: true` on every request. Bearer-token requests are exempt.
The API sends no CORS headers, so other origins cannot add either header.

### Roles

| Role   | May |
|--------|-----|
| owner  | everything, including managing owners |
| admin  | everything except creating, changing or deleting owners |
| viewer | read monitors, results, incidents, channels (redacted) and status pages; change their own password; log out |

Users, API tokens and channel changes need admin or owner. An account always
keeps one owner (422 `last_owner`), and nobody can delete themselves.

### Accounts

Every object belongs to the caller's account. Another account's object, or
an id that does not parse, is 404 `not_found`, exactly like a missing one.

## Errors

Every error has this shape and an HTTP status to match:

```json
{"error": {"code": "not_found", "message": "not found"}}
```

| Status | Codes |
|--------|-------|
| 400 | `bad_request`, `invalid_json`, `invalid_query` |
| 401 | `unauthorized`, `invalid_credentials` (login) |
| 403 | `forbidden`, `read_only_token`, `csrf`, `invalid_credentials` (password change) |
| 404 | `not_found` |
| 405 | `method_not_allowed` |
| 409 | `conflict`, `email_taken`, `slug_taken`, `hostname_taken`, `setup_done` |
| 413 | `payload_too_large` (bodies over 64 KiB; pings over 1 KiB) |
| 415 | `unsupported_media_type` |
| 422 | `invalid`, `invalid_body`, `limit_reached`, `last_owner`, `not_heartbeat` |
| 429 | `rate_limited` (with `Retry-After`), `email_limit_reached` |
| 500 | `internal` |
| 502/503 | `delivery_*` (test notifications); 503 `timeout` (request took over 30 s) |

Lists are returned as `{"items": [...]}`; paged lists add `limit` and
`offset`, take `?limit=` (1–1000, default 100) and `?offset=`, and are newest
first.

## Setup, signup and login

| Method and path | Auth | Body | Result |
|---|---|---|---|
| `GET /setup` | none | | `{"required": bool}`: whether no user exists yet |
| `POST /setup` | none | `{email, password}` | 201 user, sets the cookie. Creates the owner of the default account; only while no user exists (race-safe), else 409 `setup_done` |
| `POST /signup` | none | `{email, password, account_name}` | 201 user, sets the cookie. A new account and its owner. 404 unless open signup is enabled |
| `POST /auth/login` | none | `{email, password}` | 200 user, sets a new cookie. 401 `invalid_credentials` for any wrong email or password |
| `POST /auth/logout` | cookie | | 204, clears the cookie |
| `GET /me` | any | | `{user, account: {id, name}, auth: {kind, read_only?}}` |
| `POST /me/password` | any | `{current_password, new_password}` | 204. Ends all the user's sessions; a cookie caller gets a fresh one |

Passwords are 8 characters to 1024 bytes and hashed with Argon2id (19 MiB,
2 passes, 1 lane). Login is limited to 20 attempts per IP address and 5
failures per email address per 15 minutes; setup and signup share the IP
limit.

A user is `{id, email, role, created_at, updated_at}`.

## Users and API tokens (admin)

| Method and path | Body | Result |
|---|---|---|
| `GET /users` | | users |
| `POST /users` | `{email, password, role}` | 201 user |
| `GET /users/{id}` | | user |
| `PATCH /users/{id}` | `{email?, role?, password?}` | user. A new password logs that user out; your own password changes only through `POST /me/password` |
| `DELETE /users/{id}` | | 204. Also deletes their sessions and tokens |
| `GET /tokens` | | tokens, without secrets |
| `POST /tokens` | `{name, read_only?, expires_in_days?}` | 201 token with `token`, the secret, shown once |
| `DELETE /tokens/{id}` | | 204 |

A token is `{id, name, user, read_only, created_at, last_used_at, expires_at}`.

## Monitors

| Method and path | Role | Result |
|---|---|---|
| `GET /monitors` | any | monitors |
| `POST /monitors` | admin | 201 monitor |
| `GET /monitors/{id}` | any | monitor |
| `PUT /monitors/{id}` | admin | monitor |
| `DELETE /monitors/{id}` | admin | 204, with its results and incidents |
| `POST /monitors/{id}/pause` | admin | monitor |
| `POST /monitors/{id}/resume` | admin | monitor |
| `POST /monitors/{id}/ping-token` | admin | `{ping_url, ping_token}`; heartbeat monitors only (422 `not_heartbeat`). The old token stops working |

Request body (create and replace):

```json
{
  "name": "Website",
  "check": {"type": "http", "url": "https://example.com/health", "method": "GET",
            "headers": [], "accepted_status": [{"min": 200, "max": 299}],
            "follow_redirects": true},
  "interval": 60,
  "timeout": 10000,
  "failure_threshold": 2,
  "paused": false
}
```

`check` is the core crate's `Check`, tagged by `type`. `interval` is in
seconds; `timeout` (default 10000) and `failure_threshold` (default 1) are
optional; `paused` defaults to false on create and to the current value on
replace. Settings are validated by the core crate (422 `invalid`) and
checked against the deployment's limits (422 `limit_reached`).

A monitor is the request's fields plus `id`, `created_at`, `updated_at`,
`has_ping_token`, `last_ping_at` and `state` (the engine's last saved
`{status, consecutive_failures, since, outage_since, last_failure_at}`, or
`null`; `last_failure_at` is when the latest failed check was observed, and
`null` in states saved before it existed).

Creating a heartbeat monitor, or changing a monitor into one, adds
`ping_url` and `ping_token` to that one response. Only the token's hash is
stored, so it cannot be shown again; regenerate it if lost.

### Results

| Method and path | Query | Result |
|---|---|---|
| `GET /monitors/{id}/results` | `from`, `to`, `limit`, `offset` | raw check results, newest first |
| `GET /monitors/{id}/series` | `from`, `to`, `width` (seconds, ≥ 60) | `{from, to, width, buckets: [{start, uptime: {checks, up}, latency_avg, latency_max}]}`, oldest first, empty buckets left out |
| `GET /monitors/{id}/uptime` | | `{"24h", "7d", "30d", "90d"}`, each `{checks, up, ratio}` (`ratio` is `null` with no checks) |
| `GET /monitors/{id}/daily` | `days` (1–400, default 90) | per UTC day `{day, uptime}`, oldest first |

Ranges are `from` inclusive to `to` exclusive and default to the last 24
hours. Without `width`, a series uses whole minutes for about 200 buckets.

### Incidents

| Method and path | Role | Result |
|---|---|---|
| `GET /incidents` | any | paged incidents, newest first |
| `GET /monitors/{id}/incidents` | any | the monitor's, paged |
| `GET /incidents/{id}` | any | incident |
| `GET /incidents/{id}/notes` | any | notes, oldest first |
| `POST /incidents/{id}/notes` | admin | `{body}` → 201 `{id, incident, at, body}` |

An incident is `{id, monitor, started_at, resolved_at, cause, open, duration}`.

## Notification channels

| Method and path | Role | Result |
|---|---|---|
| `GET /channels` | any | channels |
| `POST /channels` | admin | `{name, enabled?, config}` → 201 channel |
| `GET /channels/{id}` | any | channel |
| `PATCH /channels/{id}` | admin | `{name?, enabled?, config?}` → channel |
| `DELETE /channels/{id}` | admin | 204 |
| `POST /channels/{id}/test` | admin | sends a test notification now |
| `GET /monitors/{id}/channels` | any | the channels that alert for the monitor |
| `PUT /monitors/{id}/channels` | admin | `{channels: [ids]}` replaces them |
| `PUT /monitors/{id}/channels/{channel}` | admin | links one |
| `DELETE /monitors/{id}/channels/{channel}` | admin | unlinks one |

`config` is the notify crate's `ChannelConfig`, tagged by `kind`: `email`,
`slack`, `discord`, `telegram`, `teams`, `pushover`, `ntfy` or `webhook`.
It is validated against the deployment's destination policy (hosted:
https and public addresses only).

A channel is `{id, name, kind, enabled, config, created_at, updated_at}`
where `config` is the **redacted** form, `{kind, recipient_count?}`. URLs,
tokens, keys and addresses are never returned.

`PATCH` with a `config` of the same kind (or no `kind`) is merged onto the
stored settings: omitted fields keep their stored values, so a client can
change one setting without re-sending secrets it cannot see, and `null`
clears an optional field. A `config` with a different `kind` replaces the
settings and must be complete.

A test notification is logged in the delivery log and answers:

- 200 `{"delivered": true}`;
- 503 `delivery_<code>` when the failure may pass on retry (timeout,
  rate limiting, 5xx, connection errors), with `Retry-After` when the
  destination gave one;
- 502 `delivery_<code>` when the destination refused permanently;
- 429 `email_limit_reached` when the month's alert emails are used up.

`<code>` is the notify crate's delivery code, such as `timeout` or
`http_rejected`. The test waits at most 10 seconds.

## Status pages

| Method and path | Role | Result |
|---|---|---|
| `GET /status-pages` | any | pages |
| `POST /status-pages` | admin | 201 page |
| `GET /status-pages/{id}` | any | page |
| `PUT /status-pages/{id}` | admin | page |
| `DELETE /status-pages/{id}` | admin | 204 |

Body: `{slug, title, description?, published?, custom_hostname?, monitors?:
[{monitor, display_name?}]}`. Slugs are 1–63 lowercase letters, digits or
inner hyphens, unique across all accounts (409 `slug_taken`). Monitors are
shown in the given order, each once, and must be the account's.

## Public routes

### `GET|POST|HEAD /ping/{token}`

Records a heartbeat for the monitor whose ping token this is. No other
authentication. Answers 200 `OK` (text/plain). An unknown token and a paused
monitor both answer the same 404 `not_found`. The body is ignored; a
declared body over 1 KiB is 413. Limited to 10 pings per token and 120 per
IP address per minute (429 with `Retry-After`).

### `GET /healthz`

200 `{"status": "ok"}` while the process serves requests.
