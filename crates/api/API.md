# Uptime Fish REST API, version 1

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

Push agents use a third kind of credential, an **agent token**
(`Bearer uwa_<64 hex digits>`), on the `/agent/...` endpoints only. An
agent token is 401 everywhere else, and a session cookie or API token is
401 on the agent endpoints. See [Push agents](#push-agents).

### CSRF

A request that changes state (any method other than GET, HEAD, OPTIONS and
TRACE) and has no `Authorization` header must:

1. send `X-UptimeFish-CSRF` with any non-empty value, or htmx's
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
| 400 | `bad_request`, `invalid_json`, `invalid_query`, `invalid_link`, `invalid_gzip` |
| 401 | `unauthorized`, `invalid_credentials` (login) |
| 403 | `forbidden`, `read_only_token`, `csrf`, `invalid_credentials` (password change), `subscriptions_unavailable`, `subscriptions_full` |
| 404 | `not_found` |
| 405 | `method_not_allowed` |
| 409 | `conflict`, `email_taken`, `slug_taken`, `hostname_taken`, `name_taken`, `setup_done`, `in_use`, `too_many_tokens`, `monitor_paused`, `heartbeat_monitor`, `runs_on_agent` |
| 410 | `link_expired` |
| 413 | `payload_too_large` (bodies over 64 KiB; imports over 10 MiB; pings over 1 KiB; agent result batches over 256 KiB as sent or 1 MiB inflated) |
| 415 | `unsupported_media_type`, `unsupported_encoding` |
| 422 | `invalid`, `invalid_theme`, `invalid_body`, `limit_reached`, `last_owner`, `not_heartbeat`, `invalid_batch_id`, `too_many_results` |
| 429 | `rate_limited` (with `Retry-After`), `email_limit_reached` |
| 500 | `internal` |
| 502/503 | `delivery_*` (test notifications); 503 `timeout` (request took over 30 s); 503 `retry_later` (agent results not stored yet, with `Retry-After`); 503 `check_not_run` (a check asked for was not run) |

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
| `GET /monitors` | any | monitors, filtered and sorted by the query below |
| `POST /monitors` | admin | 201 monitor |
| `GET /monitors/{id}` | any | monitor |
| `PUT /monitors/{id}` | admin | monitor |
| `DELETE /monitors/{id}` | admin | 204, with its results and incidents |
| `POST /monitors/{id}/pause` | admin | monitor |
| `POST /monitors/{id}/resume` | admin | monitor |
| `POST /monitors/{id}/check` | admin | 200 result, or 202 while it is still running: see [below](#checking-a-monitor-now) |
| `POST /monitors/{id}/ping-token` | admin | `{ping_url, ping_token}`; heartbeat monitors only (422 `not_heartbeat`). The old token stops working |
| `PUT /monitors/{id}/tags` | admin | `{tags: [ids]}` → `{tags}`: replaces its tags |
| `POST /monitors/bulk` | admin | `{monitors: [ids], action, ...}` → `{monitors, changed}` |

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
  "paused": false,
  "group": 3,
  "tags": [1, 2],
  "agent": null
}
```

`check` is the core crate's `Check`, tagged by `type`. `interval` is in
seconds; `timeout` (default 10000) and `failure_threshold` (default 1) are
optional; `paused` defaults to false on create and to the current value on
replace. Settings are validated by the core crate (422 `invalid`) and
checked against the deployment's limits (422 `limit_reached`). `group` (an
id, or `null` for none) and `tags` (ids) are optional: left out, a new
monitor has none and a replaced one keeps its own. Each must be the
account's (422 `invalid`). `agent` is the [push agent](#push-agents) it
runs from, or `null` for the server itself: optional, defaulting to the
server on create and keeping the current value on replace. Choosing an
agent is 422 `invalid` while agents are disabled, for a heartbeat monitor,
or for an agent that is not the account's.

A monitor is the request's fields plus `id`, `created_at`, `updated_at`,
`has_ping_token`, `last_ping_at` and `state` (the engine's last saved
`{status, consecutive_failures, since, outage_since, last_failure_at}`, or
`null`; `last_failure_at` is when the latest failed check was observed, and
`null` in states saved before it existed; a monitor that changes between a
heartbeat and an active check starts over, `pending` unless paused, with
no failures counted and any open outage kept, and its `last_ping_at` is
cleared), `group` (id or `null`),
`tags` (ids, sorted) and `agent`: the agent's id, present only for a
monitor that runs from one. A monitor run by the server has no `agent`
field, so its JSON is unchanged.

`GET /monitors` takes, all optional:

| Query | Meaning |
|---|---|
| `status` | `up`, `down`, `pending`, `paused`, or `maintenance` (in a window now) |
| `group` | a group id, or `none` for ungrouped monitors |
| `tag` | a tag id |
| `q` | text the name contains, ignoring case |
| `sort` | `status` (default: down, pending, up, paused, then name), `name`, `uptime` (24-hour, lowest first, none last) or `last_change` (latest first, never last) |
| `order` | `asc` (default) or `desc`, which reverses the sort |

Bulk actions name up to 1000 monitors, all of which must be the account's,
or nothing changes (404): `{"action": "pause"}`, `"resume"`, `"delete"`,
`{"action": "move_to_group", "group": id | null}`, `{"action": "add_tag",
"tag": id}` and `{"action": "remove_tag", "tag": id}`. `changed` counts
the monitors that changed; pausing a paused one does not.

### Checking a monitor now

`POST /monitors/{id}/check` checks a monitor now, besides its schedule,
and takes no body. Its result is stored, and it can open or resolve an
incident and send alerts. Its next scheduled check stays when it was. If a
check of the monitor is already running, one more follows it.

Asking often changes no figure and raises no false alarm:

- The result counts toward uptime and response times only if no other check
  has counted for an interval, as for a monitor just created or resumed, or
  if it opens an incident. Otherwise it is listed among the results and
  nothing more.
- A failure opens an incident only when `failure_threshold` is 1. It adds
  nothing toward a higher one, which only scheduled checks reach.
- When very many are asked for at once, they take turns: at most a quarter
  of the checks that may run at once are on request.

- 200 once the check has finished, up or down, with its result as
  `GET /monitors/{id}/results` lists it. The monitor's `state` and
  incidents follow from it by then.
- 202 `{"status": "running"}` if it has not finished within 20 s. It goes
  on, and its result appears among the monitor's results.
- 404 `not_found` for a monitor that is not the account's.
- 409 for one this server does not check: `heartbeat_monitor` (it waits for
  pings), `runs_on_agent`, or `monitor_paused`.
- 429 `rate_limited` with `Retry-After`: each monitor can be checked this
  way three times at once, then once every 10 s, whoever asks.
- 503 `check_not_run` if no check was run: the server is starting or on
  standby, or cannot run this type of check. It does not count against the
  limit.

### Groups and tags

| Method and path | Role | Result |
|---|---|---|
| `GET /groups` | any | groups in display order |
| `POST /groups` | admin | `{name}` → 201 group, placed last |
| `PATCH /groups/{id}` | admin | `{name}` → group |
| `PUT /groups/order` | admin | `{groups: [ids]}` → groups; the listed ones first, in that order |
| `DELETE /groups/{id}` | admin | 204; its monitors become ungrouped |
| `GET /tags` | any | tags by name |
| `POST /tags` | admin | `{name}` → 201 tag |
| `PATCH /tags/{id}` | admin | `{name}` → tag |
| `DELETE /tags/{id}` | admin | 204; removed from every monitor |

A group is `{id, name, position, created_at, updated_at}`; a tag is `{id,
name, created_at}`. A monitor is in at most one group and has any number of
tags. Names are trimmed, 1–200 bytes, and unique in the account ignoring
case (409 `name_taken`); an account has at most 500 of each.

### Dashboard and search

`GET /dashboard` (any role) returns every monitor of the account with its
figures, in a fixed number of queries whatever the count:

```json
{
  "generated_at": 1767225600000,
  "counts": {"all": 12, "up": 9, "down": 1, "pending": 1, "paused": 1, "maintenance": 2},
  "groups": [{"id": 3, "name": "Production", "position": 0, ...}],
  "tags": [{"id": 1, "name": "eu", ...}],
  "monitors": [{
    "id": 7, "name": "API", "kind": "http", "group": 3, "tags": [1],
    "status": "up", "in_maintenance": false, "alerts_enabled": true,
    "uptime_24h": {"checks": 1440, "up": 1439, "ratio": 0.9993},
    "uptime_30d": {"checks": 43200, "up": 43190, "ratio": 0.9998},
    "latency_avg_24h_ms": 182,
    "last_change_at": 1767100000000,
    "recent": [{"at": 1767225540000, "status": "up", "latency_ms": 175}]
  }]
}
```

It takes the same query as `GET /monitors`, plus `recent` (0–200, default
70): checks in each `recent` strip, oldest first, from the monitor's last
`recent` intervals; a strip check's `status` is `up`, `down` or
`maintenance`. `counts` cover every monitor, before filtering. Uptime
counts whole hours: the current hour and the 23 (or 719) before it, from
the hourly rollups, leaving out checks made during maintenance. Latency is
the mean of up checks. `status` is the monitor's own; `in_maintenance` says
whether a window covers it now. `alerts_enabled` is whether at least one
enabled channel is linked.

`GET /search?q=&limit=` (any role) finds monitors, groups, status pages and
maintenance windows whose name or title contains `q`, ignoring case
(`%`, `_` and `\` match themselves), and the latest incidents of matching
monitors: up to `limit` (1–100, default 10) of each kind, as `{items:
[{kind, id, title, detail?}]}`. `kind` is `monitor`, `group`,
`status_page` (`detail` is its slug), `maintenance` or `incident` (`title`
is the monitor's name, `detail` the start time).

Creating a heartbeat monitor, or changing a monitor into one, adds
`ping_url` and `ping_token` to that one response. Only the token's hash is
stored, so it cannot be shown again; regenerate it if lost.

### Results

| Method and path | Query | Result |
|---|---|---|
| `GET /monitors/{id}/results` | `from`, `to`, `outcome`, `limit`, `offset` | raw check results, newest first; `outcome=down` lists only the failed ones |
| `GET /monitors/{id}/series` | `from`, `to`, `width` (seconds, ≥ 60) | `{from, to, width, buckets: [{start, uptime: {checks, up}, latency_avg, latency_max}]}`, oldest first, empty buckets left out |
| `GET /monitors/{id}/uptime` | | `{"24h", "7d", "30d", "90d"}`, each `{checks, up, ratio}` (`ratio` is `null` with no checks) |
| `GET /monitors/{id}/daily` | `days` (1–400, default 90) | per UTC day `{day, uptime}`, oldest first |

Ranges are `from` inclusive to `to` exclusive and default to the last 24
hours. Without `width`, a series uses whole minutes for about 200 buckets.
`outcome` takes `down` only; another value is 400 `invalid_query`.

### Incidents

| Method and path | Role | Result |
|---|---|---|
| `GET /incidents?status=&monitor_id=&since=&q=` | any | paged incidents, newest first |
| `GET /monitors/{id}/incidents?status=` | any | the monitor's, paged |
| `GET /incidents/{id}` | any | incident |
| `GET /incidents/{id}/notes` | any | notes, oldest first |
| `POST /incidents/{id}/notes` | admin | `{body}` → 201 `{id, incident, at, body}` |

An incident is `{id, monitor, started_at, resolved_at, cause, open, duration}`.

Every filter is optional, and an incident must pass all that are given:

- `status` is `open` (not resolved yet) or `resolved`. Another value is 400
  `invalid_query`.
- `monitor_id` is one monitor's id. An id that is not the account's gives an
  empty list, unlike `/monitors/{id}/incidents`, which is 404.
- `since` is a time in Unix milliseconds. It keeps the incidents still going
  at that time or later: those resolved at or after it and those not
  resolved, however long before it they started.
- `q` is text that the monitor's name or the description of the cause
  contains: `timed out`, `connection failed` or `HTTP 503`, say, and not the
  `kind` in `cause`. The case of the letters A to Z does not matter; on
  SQLite that of other letters, such as `Ö`, does. `%`, `_` and `\` match
  themselves, and a blank `q` filters nothing. Over 200 bytes, or with a NUL
  in it, is 422 `invalid`.

## Maintenance windows

| Method and path | Role | Result |
|---|---|---|
| `GET /maintenance` | any | `?state=current` (default: active and upcoming, soonest first), `past` (latest end first) or `all` (newest start first); paged |
| `POST /maintenance` | admin | 201 window |
| `GET /maintenance/{id}` | any | window |
| `PUT /maintenance/{id}` | admin | window |
| `POST /maintenance/{id}/end` | admin | window, ended now; 422 unless active |
| `DELETE /maintenance/{id}` | admin | 204 |

Body: `{title, description?, starts_at, ends_at, monitors?: [ids]}`, times
in Unix milliseconds, `ends_at` after `starts_at` (422 `invalid`) and at
least one minute after it (400 `window_too_short`, on create and on every
edit); every monitor must be the account's (422 `invalid`). Ending a
running window early may leave it shorter. A window is the body's fields plus `id`,
`state` (`upcoming`, `active` or `past`), `created_at` and `updated_at`.
Windows are one-off; recurring windows are not supported yet.

While a window covers a monitor, its checks still run and are stored,
flagged as maintenance, but they never change its state, open or resolve
an incident, or alert anyone. They are left out of every uptime figure
and shown as `maintenance` in recent strips and status-page bars. After the
window, checks count again: a monitor still failing goes down and alerts
then. When a window starts, the subscribers of status pages listing one of
its monitors are emailed, once, while it runs. A window the engine never
sees running (over within a moment, ended early before its start was
seen, or wholly within engine downtime) emails no one: news of
maintenance that is already over is noise. The engine is guaranteed to
see a window's start, and send its start emails, only for windows at
least a minute long, and only while storage answers it within that
minute; the emails then follow the usual monthly email limit and
delivery retries. Editing a window keeps whether
it was announced, unless the edit reopens one that had ended. Changes
reach the engine at once.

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

| `GET /status-pages/{id}/subscribers` | admin | paged subscribers, newest first |
| `DELETE /status-pages/{id}/subscribers/{subscriber}` | admin | 204 |

Body: `{slug, title, description?, published?, custom_hostname?, monitors?:
[{monitor, display_name?}], sections?: [{name, monitors}], bar_window?,
subscriptions_enabled?, use_theme?}`. Slugs are 1–63 lowercase letters,
digits or inner hyphens, unique across all accounts (409 `slug_taken`).
Monitors are shown in the given order, each once across the page, and must
be the account's.

A page lists its monitors in named, ordered sections (at most 50; a blank
name shows no heading). Give either `sections` or a flat `monitors` list,
not both: a flat list fills a single section, keeping the current first
section's name. Pages made before sections have one unnamed section.
`bar_window` is `24h` (24 hourly bars, the default for new pages) or `90d`
(90 daily bars). `subscriptions_enabled` (default false) lets visitors
subscribe by email. `use_theme` (default false) lays the account's
[theme pack](#theme-pack) over the page. On update, `bar_window`,
`subscriptions_enabled` and `use_theme` keep their values when left out.

`look`, which chose between two looks before the Basic one was removed, is
deprecated: it is still accepted with any value, ignored, and no longer in
responses.

A page is the body's fields plus `id`, `created_at`, `updated_at`,
`sections: [{id, name, monitors}]`, `monitors` (every section's, flattened,
for older clients) and `subscriptions_available`: subscriptions are on
*and* the server has SMTP settings, so the UI can offer them.

A subscriber is `{id, email, confirmed, created_at, confirmed_at}`; only
confirmed subscribers get email.

## Theme pack

An account can lay its own colours, fonts, corner radius and scenery over
the Fish theme: on every signed-in page, and on status pages with `use_theme` on. A
pack is data, never code, so it is safe to let an AI agent write one: give
the agent an API token with the admin role and point it at
`GET /theme/guide` ([THEMING.md](THEMING.md)). It starts from
`GET /theme/fish` and `POST`s to `/theme/validate` until the pack is valid,
then `PUT`s it.

| Method and path | Role | Result |
|---|---|---|
| `GET /theme` | any | `{"theme": pack}`, or `{"theme": null}` for the Fish theme |
| `PUT /theme` | admin | `{"theme": pack}`; 422 `invalid_theme` listing every problem |
| `DELETE /theme` | admin | 204, back to the Fish theme |
| `POST /theme/validate` | any | `{"valid", "problems": [{path, message}], "css"?}`; stores nothing |
| `GET /theme/schema` | any | the format as a JSON Schema (`application/schema+json`) |
| `GET /theme/fish` | any | `{"theme": pack}`: the Fish theme's colours as a valid pack to start from |
| `GET /theme/guide` | any | the theming guide for people and agents (`text/markdown`) |

A pack is `{schema: 1, name, dark?, light?, fonts?: {body?, headings?},
radius?, scenery?}`:

- `name`: 1–60 characters.
- `dark` and `light`: the colours for each scheme, every one `#rrggbb`. A
  palette gives all of `bg`, `surface`, `surface_2`, `surface_3`,
  `border`, `border_strong`, `text`, `text_2`, `muted`, `accent`, `focus`,
  `primary`, `primary_text`, `button`, `danger`, `danger_text`, `up`,
  `warn`, `down`, `paused` and `maint`; hover and pressed shades are
  derived. A scheme left out keeps the Fish theme's colours.
- `fonts.body` and `fonts.headings`: one of `system`, `slab`, `serif`,
  `book`, `rounded`, `humanist`, `geometric` or `mono`. `slab` is Besley,
  which the app serves itself; the others are stacks of fonts that ship with
  common systems. Nothing comes from another server.
- `radius`: corners in CSS pixels, 0–16.
- `scenery`: `false` leaves out the boat, the waves and the fish.

Unknown keys are refused. Each palette must also pass the contrast checks
the Fish theme does: 4.5:1 for `text`, `text_2`, `muted`, `accent` and
the five status colours against `bg` and the three surfaces; 3:1 for
`focus` and `border_strong` against them; 4.5:1 for `primary_text` on
`primary`, `danger_text` on `danger`, `text`, `text_2` and `muted` on
`button`, and `bg` on `down`; 3:1 for `up`, `warn`, `down` and `maint`
against `border`, which paints empty uptime squares and the shapes cut out
of down and maintenance squares; and, on a 10% tint of each of those four
over `bg`, `surface` and `surface_2`, where badges and notices sit, 4.5:1
for that colour itself and for `text`. A dark palette's `bg` must be
darker than its `text`, and a light one's lighter. Links in `accent` are
held to the same 4.5:1 on those tints. `null` is not accepted in place of
a part; leave it out. Every problem is reported at once, each with its
path, such as `dark.muted`, and for contrast the ratio it reached.

`PUT` and `DELETE` replace the theme for good. The dashboard keeps a theme
the account made when another is chosen there, so `GET /theme` first to keep
one from here.

Pages load the compiled pack from `/theme/{account}/{hash}.css`, a
same-origin stylesheet named by its content, so the Content Security Policy
is unchanged. The account's signed-in users may load it (`private,
no-cache`, so it is checked again on each use); anyone may while a published
status page shows the theme (`public, max-age=30`, like the page).
Otherwise it answers 404.

```sh
curl -X PUT https://status.example.com/api/v1/theme \
  -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
  -d '{"schema": 1, "name": "Square", "fonts": {"headings": "geometric"}, "radius": 0}'
```

## Private networks (owner)

| Method and path | Role | Result |
|---|---|---|
| `GET /networks` | owner | `{tailscale, twingate}` |

`tailscale` is `null` unless the server watches a tailscaled
(`checks.tailscale_socket`). Otherwise it is `{state, checked_at, ...}`,
where `checked_at` is when the server last looked (`null` before the first
look) and `state` is one of:

- `checking`, `unreachable`, `starting`, `stopped` or `needs_approval`.
- `needs_login`, with `login_url`: an https link that joins this server to
  the tailnet of whoever opens it, or `null` until the login starts. Treat
  it as a secret.
- `untagged`, with `tailnet` and `host_name`: connected as a person, so
  checks reach none of the tailnet.
- `connected`, with `tailnet`, `host_name`, `dns_name`, `addresses`, `tags`
  and `peers: [{host_name, dns_name, addresses, online, os}]`: the devices
  checks may reach, at those addresses only.

`twingate` is `null` unless the server follows a Twingate client's routes
(`checks.twingate_interface`). Otherwise it is `{state, interface, ranges,
key_present, key, key_upload, checked_at}`:

- `state` is `checking` (before the first look), `connected` (the
  interface has routes), `not_connected` (no interface, or no routes on it)
  or `unsupported` (the server cannot read routes: Linux only). Only
  `connected` lets checks reach anything through Twingate.
- `interface` is the interface followed, such as `sdwan0`, and `ranges`
  the ranges checks may reach through it, such as `["100.96.0.0/12"]`.
- `key_present` says whether a non-empty service key file is in place, and
  `key` is `{network, key_id}` when it holds a valid key, else `null`. The
  key itself is never returned.
- `key_upload` says whether owners can upload a key on the dashboard
  (`checks.twingate_key_path`).

Asking also makes the server look again within seconds.

## Push agents

Off unless the server sets `[agents] enabled = true`; until then every
endpoint here answers 404 `not_found`, and so does choosing an agent for a
monitor (422 `invalid`).

A push agent runs inside another network. It fetches the monitors assigned
to it and pushes their results; the server never connects to it. The agent
applies its own local address policy to every check, so the server does
not decide what it may reach.

### Managing agents

| Method and path | Role | Result |
|---|---|---|
| `GET /agents` | any | agents |
| `POST /agents` | admin | `{name}` → 201 agent with `token`, its first token with the secret |
| `GET /agents/{id}` | any | agent |
| `DELETE /agents/{id}` | admin | 204, with its tokens. 409 `in_use` while a monitor runs from it |
| `GET /agents/{id}/tokens` | any | tokens, without secrets |
| `POST /agents/{id}/tokens` | admin | 201 token with `token`, the secret, shown once. 409 `too_many_tokens` while two are not revoked |
| `DELETE /agents/{id}/tokens/{token}` | admin | 204: revokes it at once. Revoking again keeps the first time |

An agent is `{id, name, created_at, last_seen_at, status, monitors}`.
`id` is at least 2^32 (4294967296), so it never collides with a server
node's location id; it is the `location` of the agent's results.
`name` is 1 to 100 characters after trimming. `monitors` counts the
monitors assigned to it, paused or not. `status` is:

- `never_seen`: no call yet.
- `online`: its last call was at most three intervals of its shortest
  unpaused monitor ago, and at least two minutes (two minutes with no
  monitors).
- `offline`: longer than that. Its monitors' states stay as they were
  until results arrive again; no incidents are opened for the silence.

Creating an agent is checked against the deployment's agent limit (422
`limit_reached`). A token is `{id, created_at, last_used_at, revoked_at}`,
plus `token` (`uwa_` and 64 hex digits) only in the response that created
it; only its SHA-256 is stored. An agent has at most two tokens that are
not revoked, so a new one can be rolled out before the old one is revoked.

### Agent endpoints

Called by the agent with `Authorization: Bearer uwa_...`, and nothing
else: cookies are ignored, there is no CSRF check, and responses are
`no-store`. Each call counts as the agent being seen. Calls are limited to
600 per minute per client address and 120 per minute per agent (429
`rate_limited` with `Retry-After`). A missing, unknown or revoked token,
or one of another kind, is 401 `unauthorized`.

**`GET /agent/config`** returns the agent and its unpaused monitors, each
in the same form as the monitor model (no dashboard fields):

```json
{
  "agent": {"id": 4294967296, "name": "Office NAS"},
  "monitors": [
    {"id": 7, "name": "Printer", "check": {"type": "tcp", "host": "10.0.0.20", "port": 631},
     "interval": 60, "timeout": 10000, "failure_threshold": 1, "paused": false}
  ]
}
```

The response has an `ETag`. Sent back in `If-None-Match`, it answers 304
with no body while the list has not changed.

**`POST /agent/results`** takes a batch:

```json
{
  "batch_id": "2026-12-10T08:00:00Z-1",
  "results": [
    {"monitor": 7, "started_at": 1796896800000, "elapsed": 42,
     "outcome": {"state": "up", "status": null}, "tls_days_remaining": 30}
  ]
}
```

and answers 200:

```json
{"accepted": 1, "duplicate": false,
 "rejected": [{"index": 3, "monitor": 9, "reason": "not_assigned"}]}
```

- The body is `Content-Type: application/json`, sent as is or with
  `Content-Encoding: gzip` (else 415 `unsupported_media_type` or
  `unsupported_encoding`). It may be at most 256 KiB as sent and 1 MiB
  inflated (413 `payload_too_large`); bad gzip is 400 `invalid_gzip`.
  Malformed JSON is 400 `invalid_json`, the wrong shape 422
  `invalid_body`. Unknown fields are ignored.
- `batch_id` is 1 to 64 ASCII letters, digits, `-`, `_`, `.` or `:` (422
  `invalid_batch_id`), unique per agent. A batch holds at most 1000
  results (422 `too_many_results`).
- The reply comes once the taken results are stored. If they cannot be
  within 10 s, or storing fails, the answer is 503 `retry_later` with
  `Retry-After`, and the batch is not remembered: send the same batch
  again (any 5xx or a lost reply means the same). A batch id is remembered
  for 24 hours only after a 200, and sending it again within that time
  answers `{"accepted": 0, "duplicate": true, "rejected": []}` and takes
  nothing. Sending again is always safe: storage keeps one result per
  monitor, agent and schedule slot (the monitor's `interval`, offset as
  the agent's schedule places its checks), and a result already stored
  changes no state. A second result for a slot that already has one, in
  the same batch or a later one, counts as taken but is not stored.
- A batch that timed out stays with the server until it is stored. While
  it does, the same batch id from the same agent is answered 503
  `retry_later` with `Retry-After` at once, and nothing more is queued;
  send it again later. The server also holds at most 10,000 agent results
  queued at once, across all agents, and answers a batch that would pass
  that 503 `retry_later` before taking any of it.
- A result for a monitor that moves off the agent after the batch was
  checked is dropped, writing nothing; it still counts as taken. One whose
  state change was written before the move is normally kept in the history
  too; but if storing it to the history fails just then, the retry finds
  the monitor moved and refuses it as `not_assigned`, so that one check is
  missing from the history while its state change stands.
- Each result is `outcome` and `tls_days_remaining` as a check result has
  them, with `started_at` in Unix milliseconds and `elapsed` in
  milliseconds. Results are checked one by one; refused ones are listed in
  `rejected` by their index in the batch, and the rest are taken. Reasons:
  `not_assigned` (the monitor is not this agent's, including any other
  account's), `paused`, `too_old` (started over an hour ago), `in_future`
  (over five minutes ahead of the server's clock) and `invalid_elapsed`
  (over 120 s). New reasons may be added.
- Taken results are applied per monitor in `started_at` order, at most one
  per schedule slot. A result in a slot no later than one already applied
  to the monitor is kept in its history, if its slot has none, but does
  not change its state, so a late batch cannot undo a newer one.
- Slots follow the monitor's interval when the server receives the
  result. A known limitation: after the interval changes, results the
  agent ran on the old interval and had not yet sent can share a slot on
  the new one, and only one of them is kept. Going from 20 to 60 seconds
  can drop up to two checks around the change, or more if the agent was
  offline then.
- An agent's batches may hand the server four times as many results as
  its active monitors produce (60 / `interval` a minute each), and at
  least 1,000 a minute, so an agent back from an outage catches up three
  times as fast as new results arrive. Refused results, and a second
  result for a slot in the same batch, do not count. A batch over that is
  answered 429 `rate_limited` with `Retry-After` and nothing in it is
  taken; send it again after the wait.
- **Send batches one at a time, in order.** Put results in batches oldest
  first, and do not send a new batch until the previous one has been
  answered 200, or refused with a 4xx other than 429. After a 429, a 5xx
  or a lost reply, send that same batch again (same `batch_id`, same
  results) before anything newer. The rule above depends on it: a result
  that arrives after a newer one for the same monitor was applied is kept
  as history only, so a batch sent out of order or skipped past can leave
  a failure uncounted and an outage never opened.

## Public routes

### Status pages and subscriptions: `/api/v1/public/...`

No authentication and no CSRF header; these never use a session.

| Method and path | Result |
|---|---|
| `GET /public/status-pages/{slug}` | the published page, below; 404 if unpublished or missing. `Cache-Control: public, max-age=30` |
| `POST /public/status-pages/{slug}/subscribe` | `{email}` → 202 `{"status": "pending"}` |
| `POST /public/subscriptions/confirm` | `{token}` → `{"status": "confirmed", "page": {slug, title}}` |
| `POST /public/subscriptions/unsubscribe` | `{token}` → `{"status": "unsubscribed", "page"?: {slug, title}}` |
| `POST /public/subscriptions/unsubscribe/{token}` | the same; RFC 8058 one-click target of `List-Unsubscribe`, body ignored |

A public page shows only what the page lists, under display names:

```json
{
  "slug": "acme", "title": "Acme", "description": "", "bar_window": "24h",
  "status": "operational", "subscriptions_available": true,
  "generated_at": 1767225600000,
  "sections": [{"name": "APIs", "monitors": [{
    "name": "Public API", "status": "up",
    "uptime": {"checks": 1440, "up": 1440, "ratio": 1.0},
    "time_up_ms": 86400000, "observed_ms": 86400000,
    "bars": [{"start": 1767139200000, "status": "up",
              "uptime": {"checks": 60, "up": 60, "ratio": 1.0},
              "maintenance_checks": 0}]
  }]}],
  "maintenance": [{"title": "DB upgrade", "description": "", "starts_at": 1767229200000,
                   "ends_at": 1767232800000, "state": "upcoming", "monitors": ["Public API"]}]
}
```

`status` is `operational`, `partial_outage`, `major_outage`, `maintenance`
or `unknown`; a monitor's is `up`, `down`, `pending`, `paused` or
`maintenance`. `bars` hold 24 hours or 90 UTC days, oldest first, each
`up`, `partial`, `down`, `maintenance` (only maintenance checks) or
`no_data`. `uptime` sums the bars. `time_up_ms` estimates time up as each
bar's up share of its length (up to now for the current bar) over the bars
with checks, whose total length is `observed_ms`. `maintenance` lists
active and upcoming windows covering the page's monitors.

Subscribing is double opt-in. The subscribe request answers 202 the same
way for a new, pending or already confirmed address, so it reveals nothing;
a new or pending address is emailed a confirmation link
(`{base_url}/subscriptions/confirm/{token}`, served by the web dashboard,
which posts the token to the confirm endpoint) at most once per 10
minutes. The link expires after 48 hours by default (410 `link_expired`).
Confirmation emails count toward the monthly alert-email limit. Requests
are limited to 10 per IP address and 100 per page per hour (429). 403
`subscriptions_unavailable` when the page has subscriptions off or the
server has no SMTP settings; 404 for an unpublished page. Unconfirmed
addresses are deleted after 7 days.

`Limits::max_subscribers` caps the confirmed subscribers across all of an
account's pages; addresses waiting to confirm are not counted. At the cap,
subscribing is 403 `subscriptions_full` for every address, and confirming a
pending one is 403 `subscriptions_full` too; its link keeps working until
it expires, so it can be followed again once there is room. The response
does not say what the limit is. The check counts before it writes, so
simultaneous confirmations can go past the cap by a few, as the monitor
and agent limits can.

Confirmed subscribers are emailed when a listed monitor goes down or
recovers, and when a maintenance window covering one starts, counted
toward the monthly alert-email limit. Every such email carries an
unsubscribe link to `{base_url}/subscriptions/unsubscribe/{token}`, a web
page that asks before posting the token, and the headers
`List-Unsubscribe: <{base_url}/api/v1/public/subscriptions/unsubscribe/{token}>`
and `List-Unsubscribe-Post: List-Unsubscribe=One-Click`. Unsubscribe links
never expire; unsubscribing twice succeeds. Malformed, forged or dead
tokens are 400 `invalid_link`.

### `GET|POST|HEAD /ping/{token}`

Records a heartbeat for the monitor whose ping token this is. No other
authentication. Answers 200 `OK` (text/plain). An unknown token and a paused
monitor both answer the same 404 `not_found`. The body is ignored; a
declared body over 1 KiB is 413. Limited to 10 pings per token and 120 per
IP address per minute (429 with `Retry-After`).

### `GET /healthz`

200 `{"status": "ok"}` while the process serves requests.

## Import and export

### `GET /export`

Exports the caller's account configuration as a portable, name-referenced
JSON document (`format: "uptimefish"`, `version: 1`) containing groups,
tags, notification channels, monitors, status pages and current
maintenance windows.

Notification channel secrets are always omitted, as every other channel
read omits them: channels carry redacted metadata only. A server operator
can export them with `uptimefish export --include-secrets`, which reads the
database directly. Heartbeat ping tokens are stored hashed only and are
never exported. Monitor names need not be unique, but the export refers to
monitors by name, so a repeated name is exported with a suffix such as
` (2)`.

### `POST /import`

Admin or owner. Accepts JSON payloads up to 10 MiB and automatically
detects:

- **Uptime Fish** native exports (`format: "uptimefish"`, `version: 1`).
  A status page's `look`, which older exports carry, is ignored
- **Uptime Worker** (`wgsglobalservices/uptimeworker`) API responses
  (`GET /api/monitors`, `GET /api/dashboard/bootstrap`, or a combined
  bundle with `monitors`, `notifications`, `tags`, `statusPages`,
  `statusPageDetails`, `maintenances`)
- **Uptime Kuma** JSON backups (`monitorList`, `notificationList`)
- A bare JSON array of monitors

Query parameters:

- `mode`: `skip` (default) leaves existing monitors, channels and status
  pages with matching names/slugs untouched; `overwrite` updates them.
- `dry_run`: `true` validates and previews every item without writing to
  storage.

Returns 200 with a structured report (`source_format`, `dry_run`, `mode`,
`counts`, and per-item `items` including `status`, `reason`, `warnings`
and newly issued `ping_url`s for heartbeat monitors). Unsupported legacy
types (such as ICMP `ping` or `websocket-upgrade`) and redacted Uptime
Worker notification channels are reported clearly instead of failing the
whole import.
