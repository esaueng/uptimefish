# Changelog

Notable changes to Uptime Fish, newest first. Versions follow
[Semantic Versioning](https://semver.org/). Before 1.0, a minor version
(0.x.0) may change the configuration, the API or the database schema in ways
that are not backwards compatible; such changes are listed under **Breaking**.

Add a line under **Unreleased** in the same pull request as each
user-visible change. [RELEASING.md](RELEASING.md) describes how a release is
cut.

## Unreleased

## 0.14.0 - 2026-12-26

- A new design for the whole app, in the harbour style of uptime.fish: a
  slab headline that says in a sentence what is wrong, a boat on the water
  that shows how things are, drawings where a list is empty, and one set of
  buttons, cards and forms on every page. On phones the main pages sit in a
  tab bar at the bottom. Motion is small, none of it runs for people who ask
  for less, and a switch keeps the scenery still.

- Themes have a page of their own, **Settings → Appearance**, open to every
  role for light, dark or matching the device. Owners and admins choose the
  account's theme there from pictures, and see it on the page before saving.
  Two new ones: Harbour, quiet greys without scenery, and Lighthouse, the
  highest contrast.

- The theme editor (`/account/theme`) is now a studio: it makes a whole theme
  from one brand colour, dark and light, in three strengths, and can undo it.
  It has samples of the fonts, a switch for the scenery, colours one by one
  for those who want them, problems in plain words and a button that fixes
  contrast. An account can keep ten themes of its own; those stored through
  the API join them, and are kept when another is chosen.

- Theme packs can turn the scenery off (`"scenery": false`) and use the
  `slab` font, Besley, which is served by the app. It is now the default for
  headings: a pack without `fonts.headings` shows it instead of Georgia,
  which `"headings": "serif"` keeps.

- New monitors start from a picture of what to check, with buttons for the
  usual intervals and the tags in use. A new heartbeat starts at every day
  with an hour of grace; it was every minute with five.

- The Monitors list loads what an opened row shows when it is opened, so the
  refresh every 30 seconds is smaller. Replacing a ping URL asks first.

- Incidents are listed by day. Posting an update offers words to start with
  and says which public pages will show it.

- A status page's form suggests the address from the title. A public page
  explains its colours, folds older incidents, says when a section is in
  maintenance, and refreshes itself once a minute while it is open.

- Maintenance is split into in progress, upcoming and past, and is planned
  in the browser's time zone; it was UTC. When the clocks go back, the form
  says which of the two hours it means and offers the other. A window can
  start now with one click. One that has already ended is refused.

- Channels explain where to find each service's URL or token, and keep what
  was typed when the kind changes. A new channel can be used at once
  for the monitors that are already there.

- Forms say what to change, all at once, when something is wrong. A notice
  says when a monitor goes down or recovers while the list is open. Passwords
  can be shown while typing. An import that is too large says what the limit
  is.

- Keyboard and screen reader use is better throughout: focus stays where it
  was, sticky bars do not cover the field you are in, the squares on status
  pages can be read with the arrow keys, and states keep their shapes in
  forced colours.

- Channels added to a monitor at the same moment, in the dashboard or with
  `PUT /monitors/{id}/channels/{channel}`, no longer replace each other.

### Breaking

- The Basic look is gone, and with it the Fish/Basic switch in the account
  menu and the status page setting. The dashboard and status pages that used
  it now show Uptime Fish, and a status page that has **Use the account's
  theme** ticked shows that theme, whose colours anyone can then read. In
  the API, a status page's `look` is ignored on input and absent from
  responses and exports; older exports still import.

- Rust code that uses `uptimefish_storage` must drop `PageLook` and the
  `look` fields of `StatusPage` and `StatusPageInput`, and implementations of
  `Storage` must add `add_monitor_channel`. In `uptimefish_api`,
  `ExportStatusPage` has no `look` and `PageInput::look` is a placeholder to
  fill with `Default::default()`. In
  `uptimefish_core::theme`, code that builds a `ThemePack` or `Preset` with
  every field must add `scenery`, exhaustive matches on `FontStack` must
  handle `Slab`, and `FontStack::ALL` and `PRESETS` are longer.

## 0.13.0 - 2026-12-26

- **Import and export** under **Settings → Import & export**, for owners and
  admins: move monitors, groups, alert channels, status pages and maintenance
  windows here from Uptime Worker, Uptime Kuma or another Uptime Fish. The
  file's kind is recognised, a preview lists what would be created or left
  out before anything is saved, and duplicates are skipped or overwritten.
  Check history is not imported, heartbeats get new ping URLs, shown once,
  and Uptime Worker's alert channels must be added again, because it does not
  export their secrets. Exports leave out channel secrets. The same is
  available as `GET /api/v1/export`, `POST /api/v1/import`,
  `uptimefish export` and `uptimefish import`; only
  `uptimefish export --include-secrets` writes secrets.

- **Check now:** a monitor can be checked at once from its row, its page,
  an incident, quick search or, for many, the bulk bar, and through
  `POST /api/v1/monitors/{id}/check`. The result is listed with the others and
  can open or resolve an incident. Asking often leaves the uptime alone, adds
  nothing toward "Down after", and holds up no scheduled check. Agents and
  heartbeats run on their own time and have no button. A monitor that is added, resumed, or changed in what it checks is also
  checked at once, instead of an interval later.

- The Monitors list shows what each monitor checks, or why it is down, and
  its 30-day uptime. It can be filtered by status, type, group, tag, agent
  and missing alerts, with the number of monitors each choice would show
  beside the other filters, and searched by address, group and tag as well as
  name. Filters in use are listed above the table and go away one by one. Any column heading sorts.
  A row opens to its last check and to View, Check now, Pause, Edit and
  Duplicate.

- A monitor's page starts with what is wrong, since when and why, with the
  buttons to act on it beside its name. It says when the next check runs,
  how long the monitor was down in each period, and how its response times
  were, and can list only the failed checks. Heartbeats show when the last
  ping came and when the next is due.

- Incidents can be filtered by state, monitor, period and cause. Ongoing
  ones come first however old they are, here and under the bell. An
  incident's page has its duration, a timeline from the outage to the
  recovery, and the way to the monitor's other incidents.

- Quick search (Ctrl K) also acts: "pause orders", "check orders", "new
  channel". It finds monitors by address, and offers to add one for an
  address nothing checks yet.

- A monitor can be duplicated. Headers that may hold a secret are left out
  and named, to enter again.

- Buttons say what they did in a short notice, with a button that takes a
  pause back, and no longer reload the page or lose a selection. A form is
  sent once however often its button is pressed, a notice says when the
  server cannot be reached, and signing in again after a session has ended
  leads back to the page.

- Keyboard shortcuts: `/` searches the page, `?` lists the rest. They can
  be turned off there.

- Fixed: deleting monitors from the bulk bar asks first. The question was
  there but never shown.

- Fixed: a heartbeat whose pings are not stored read as 0% up on the
  Monitors list after one that did not come. It is counted by the clock now,
  as on its own page.

- A paused monitor's uptime ends at the pause, and does not go on counting
  an outage nobody watched the end of. Times "ago" are rounded down, as
  durations are.

- API: `GET /incidents` takes `status`, `monitor_id`, `since` and `q`,
  `GET /monitors/{id}/incidents` takes `status`, and
  `GET /monitors/{id}/results` takes `outcome=down`.

- Setting up a monitor takes less: the name is optional (the host is used),
  `https://` is assumed when a URL has no scheme, options most checks do not
  need are folded away, and the form lists the account's alert channels with
  all of them ticked. A monitor that alerts nobody says so on its page.
  Monitors created through the API still start with no channels.

- The dashboard has one **Filter** menu, columns that line up with their
  headings, and a bulk bar that stays in view, can select every monitor
  shown and can add an alert channel to them. The table no longer jumps when
  a monitor is selected.

- The lists under Settings, Status Pages and Maintenance say more in less
  room: how many monitors use a channel, when a token expires, whether a
  status page is up, how long a window has left. Long lists have a search
  field. A channel can be turned off and on from the list, a past window can
  be repeated, and monitors can be found and ticked together when planning
  maintenance or editing a status page. Saving and deleting there say so.

- Times are shown in the browser's time zone, with the zone named. The
  maintenance form is filled in in UTC and shows the same times in the
  browser's zone. Pages without scripts stay in UTC.

- A monitor's page updates itself while it waits for a first check or is
  down. Status pages say how many services are down. On phones, check
  results and the status page editor no longer overflow or break mid-date.

- A dashboard in a hidden tab only keeps its favicon current, and refreshes
  the table when shown again. Left hidden longer than
  `auth.session_idle_hours` (7 days by default), it now signs out; before,
  its refreshes kept the session alive up to `auth.session_absolute_days`.

- Status pages are built at most once every 5 seconds however many visitors
  they have, and are sent compressed. A change of status can take 5 seconds
  to show, on top of the 30 seconds browsers may already keep a page.

- Less disk and CPU: SQLite no longer keeps an index on raw results that
  only pruning used, copies its log back less often, and reads the
  24-hour and 30-day figures without scanning them twice. It also prunes a
  backlog, and deletes monitors, in small steps, so checks no longer wait
  for them. Importing monitors, and resuming ones that were paused when the
  server started, no longer reads every monitor once for each.

- Five built-in themes in the theme editor: Deep Sea, Kelp, Coral, Sonar
  and Newsprint, each with dark and light colours, fonts and corners. Under
  **Start from**, choosing one, or the Fish look, opens it as an unsaved
  draft to preview, change and save.

- A theme editor under Account → Theme (`/account/theme`) for owners and
  admins: colour pickers for dark and light, fonts and corner radius, with a
  live preview of the page as you change them. It saves the same theme pack
  as the API, through the same contrast checks, and shows each problem by
  its field.

- Theming tools for people and agents: `GET /api/v1/theme/fish` returns the
  Fish look's colours as a valid pack to start from, and
  `GET /api/v1/theme/guide` serves a theming guide
  ([crates/api/THEMING.md](crates/api/THEMING.md)) an agent can follow with
  just an API token. `uptimefish theme fish|validate|css|schema|guide` does
  the same offline, with no configuration or database.

- Theme packs: an account can lay its own colours, fonts and corner radius
  over the Fish look with `PUT /api/v1/theme`, for example from an AI agent.
  Packs are data, not CSS: colours are `#rrggbb`, fonts come from a list of
  system stacks, and every palette must pass the same WCAG contrast checks
  as the built-in looks. `POST /api/v1/theme/validate` lists every problem
  and `GET /api/v1/theme/schema` serves a JSON Schema. Status pages opt in
  with `use_theme` (migration 0009); Basic is never themed, and the Account
  page can reset to the Fish look. After migrating, an older build refuses
  to start against the database.

- Embedded servers can share an engine limits source with
  `server::start_with_limits`. Its optional `LimitsSource::admit_check` hook
  can skip a scheduled network check without changing monitor health.
  Skips count toward `skipped_slots`. Existing sources allow all checks.

- Paired servers now allow two seconds for the peer database check, matching
  `/readyz`. This gives the standby time to verify a replacement connection
  to a remote primary.

- Embedded engines can signal a clock discontinuity with `Clock::interrupted`
  while the host restarts. Confirmed deliveries drain. Interrupted
  outbox-backed attempts remain pending. Maintenance notices have no outbox
  and are not replayed. Existing clocks default to uninterrupted.

- A server on `sqlite::memory:` could lose all its data while running, when
  a request was cancelled at the wrong moment. Databases in a file and on
  Postgres were not affected.

### Breaking

- Migration 0010 drops the SQLite index on raw results by time and, on
  Postgres, adds an index on incidents. After migrating, an older build
  refuses to start against the database: back up first, and upgrade both
  nodes of a pair together. Migrations 0009 (themed status pages) and 0011
  (checks made on request are left out of uptime) apply at the same time.

- Rust implementations of `Storage` must add `active_monitor`,
  `monitor_state` and `recent_incidents`, and code that builds a
  `PublicMonitor` must set its `id`, which is not serialized. Servers that
  compress responses should skip `uptimefish_web::STATUS_PAGE_ROUTE`, whose
  pages arrive compressed.

## 0.12.0 - 2026-12-15

### Breaking

- Exhaustive Rust matches on `ServeError` must handle `PrimaryUnavailable`.
  Paired Node A drains and exits with this error after 90 seconds of
  continuous PostgreSQL connectivity failure. Configure automatic restart
  and allow one extra PostgreSQL connection for A’s probe.
  B still requires 90 seconds of peer silence. If A answers until it
  drains, allow roughly three minutes plus drain and polling time from
  database failure to standby monitoring.

### Added

- A running engine reports its standby monitoring mode on witness renewals
  so operators can receive entry and recovery notifications. Upgrade both
  the witness and the watchdog for these notifications. Older witnesses
  ignore the optional `degraded` field.

## 0.11.0 - 2026-12-14

### Added

- Node B automatically replays standby journals after 30 seconds of
  continuous access to the same writable primary. On restart or lease
  loss, B attempts replay immediately. Operators can inspect or recover
  sessions with `spool status`, `spool replay` and `spool discard`.

- Node B logs when a configured PostgreSQL standby meets the conditions
  for continuing checks during a primary outage. On databases with a
  replicated cluster identity, B can run local checks and journal alerts.
  During standby monitoring, `/readyz` returns HTTP 503 with
  `"role": "degraded"` and `"status": "unavailable"`. Heartbeat and agent
  monitors pause. After replay, heartbeats get a full interval
  plus their configured grace period before a miss can count.

- Node B stores local check history in a separate result journal. Under
  `[spool]`, `max_result_bytes` defaults to 2 GiB and `min_free_bytes` to
  5 GiB. The free-space floor is at least 10% of the filesystem. When
  history reaches a limit, checks and alerts continue. A damaged result
  segment can also leave a gap in history. Preserve the spool for repair.

- Rust callers can run an engine over an `EngineStore` with
  `Engine::with_store` and suspend heartbeat or agent monitoring while
  those inputs are unavailable.

- A paired Node B with `database.migrate = false` can set
  `database.standby_url` to start its witness and peer listeners while
  the primary is offline. The standby must have matching migrations
  and a default account. The dashboard still needs the primary.

### Breaking

- Migration 0008 adds the cluster identity and journal replay receipts.
  Older servers cannot start against this schema. Back up before upgrading
  and upgrade both nodes in one maintenance window, primary first.
  Follow the [paired upgrade checklist](https://github.com/esaueng/uptimefish/blob/v0.11.0/deploy/README.md#paired-upgrade-to-0110).

- Rust callers listing every `EngineConfig` field must add
  `suspend: Default::default()`. `EngineConfig::new` leaves both suspension flags off.

- Rust callers constructing the server's `Config` directly must supply
  `standby_url: None` and `spool: Default::default()` to retain existing
  behavior. Existing TOML files need no changes.

- Rust tests constructing `uptimefish_server::server::Hooks` with every
  field must add `spool_root: None` to keep the default journal path.

- Rust callers constructing `uptimefish_spool::ResultEntry` must set
  `maintenance`. Use `false` for ordinary checks. Older journal records
  without this field still count toward uptime.

### Fixed

- A server using a witness stays up when the engine cannot load monitors
  because of a storage backend error during takeover. It retries after
  five seconds if it may still send alerts. Checks wait for a successful
  load. Starting the server requires either the primary or a configured standby.

## 0.10.0 - 2026-12-13

### Breaking

- After a 0.10.0 server migrates a database (migrations `0006` and
  `0007`), servers of 0.9.x or earlier keep running against it but cannot
  start again. Upgrade every node that shares the database; see
  [deploy/README.md](deploy/README.md#upgrades) to roll back.
- On the first upgrade to this release, a node that lost the database's
  reply while saving a recovery just before it was upgraded may miss that
  one "recovered" alert.
- `Storage::open_incident`, `resolve_incident` and their agent variants
  take an optional outbox draft and also return the outbox row's id.
  `EngineConfig` gains `sender` and `lease_epoch`.

### Added

- Migrations `0006` and `0007` add the alert outbox: `alert_outbox` and
  `alert_outbox_claims` tables, and nullable `outbox_id`, `lease_epoch` and
  `subscriber_id` columns on `deliveries`. Storage can write an outbox row
  in the same transaction as each incident it opens or resolves, and claim,
  fence, mark sent and prune those rows. Each claim has its own token, which
  the fence and marking sent check, so a job from an earlier claim stops
  even when the row returns to its process; a claim retried with its token
  by the same process and lease epoch gets its rows back, and any other use
  of the token is refused; a claim says when rows it skipped are still
  pending; and a row reported expired is never marked sent.
- The migrations only add, so a 0.9.x or earlier node that shares the
  database keeps running once they are applied, and nothing it writes
  fails. On Postgres,
  `0006` changes only the catalog under its locks, reading no existing
  table, and `0007` builds the index on `deliveries.outbox_id` with `CREATE
  INDEX CONCURRENTLY`, so a running server's delivery log reads and writes
  never wait for it. A 0.9.x or earlier node cannot start again, though: with
  `database.migrate = false` it refuses the unknown migrations, and with
  `true` sqlx refuses to migrate. Upgrade every node, and see
  [deploy/README.md](deploy/README.md#upgrades) to roll back.
- The engine writes each down and recovery alert to the alert outbox in
  the same transaction that opens or resolves its incident, and sends the
  alert from that row. Before every attempt, to a channel or a status-page
  subscriber, it checks that it still holds the row; if it no longer does,
  that delivery stops, without counting a failure, and an email
  reservation is given back. If the check itself fails, or takes longer
  than the notification timeout, that attempt is not made, as another
  engine may hold the row: the check is tried again on the usual retry
  backoff, with no failure logged or counted, and once the attempts run
  out the delivery stops the same way and the row stays unsent, for the
  next engine of another process to take over (see below). A transition
  whose write committed but whose reply was lost writes no second row and
  sends no second alert when the next result retries it; the first row
  waits for the next engine of another process (see below). One limit
  remains at the upgrade: an engine of an earlier release, or one with no
  sender, writes no outbox row with a recovery. So on the first upgrade to an
  outbox release, a node that lost the database's reply while saving a
  recovery just before it was upgraded may miss that one "recovered"
  alert; a retried write never sends a second one. (A delivery the
  recipient handled but did not acknowledge in time is retried as before,
  and can still arrive twice.)
  The row is marked sent once every channel and subscriber has a
  final outcome: delivered, given up, or skipped. Delivery log entries now
  record their outbox row, the engine's alert-lease epoch and, for a
  notice, the subscriber.
- Engines take over the alerts other server processes left unsent. As it
  starts, before it schedules any check, an engine claims the outbox rows
  under an hour old that another process left unsent, and queues them
  ahead of any alert its own checks raise for the same monitor (a full
  lane leaves the rest unsent, as for any alert). Rows skipped because
  another transaction held them, and rows from a claim that failed at
  startup, may be claimed later from the background (every 5 s, or every
  30 s after a failure). The order of
  replayed alerts is best-effort beyond that: across monitors sharing a
  channel, across claims, and across engines, including a hand-over
  within one process, a replayed alert can reach a channel after a newer
  one, and a "down" after its "recovered". An alert
  cut off by a crash, a deploy, the shutdown grace or a hand-over is so
  sent by the other node's next engine, or by this node's after a
  restart. It never takes a row its own process owns,
  as an older engine of the process may still be sending it, nor one whose
  owner runs under a higher alert-lease epoch. The holder a row is taken
  from stops at its next attempt, so after a hand-back a node no longer
  retries for its whole lifetime what the other node has taken over. A
  replayed alert skips the channels and subscribers the delivery log
  shows it already reached. A claim that fails is retried 3 times, a
  second apart, with the same claim token; then the engine starts anyway
  and keeps trying every 30 s until a try goes through, and alerts it
  takes over then may go out after newer ones. While any claim that
  returns reports more rows pending, including the retry of an earlier
  engine's claim, the engine claims again with a new token until none
  does. Engines claim only as they start: once those claims are done, an
  engine claims no more.
- A claim never takes over a "down" whose incident is already resolved.
  It marks the down superseded (`OutboxEntry::superseded_at`, reported
  in `OutboxClaim::superseded`) and logs it. Its "recovered" covers it in
  every case: sent, given up after its retries, or unsent and taken over
  in its own right. The claim checks the incident in the same statement
  that picks the rows it takes, so it never takes a down after it has
  seen the incident resolved. This makes a late "down" rarer, not
  impossible: a down taken while its incident was still open can still
  arrive after its "recovered" when the two go out from different claims
  or engines, as above. The cost, in rare cases where a down's sending
  was cut short: a webhook may receive a "recovered" without its
  "down".
- A claim whose outcome is unknown outlives its engine: the next engine
  of the same process retries it first, with its token and the epoch it
  was made under, and sends what it took. So a claim that committed just
  before a hand-over, its reply lost, is not stranded. One that fails
  again is retried every 30 s; one that storage refuses for good, such as
  one under an epoch it cannot store, is dropped and logged. Neither keeps
  the engine from claiming for itself.
- Alerts nobody sent within the hour are never sent. The claim that finds
  each logs it once, and counts it in the new `alerts_expired_unsent`
  engine stat, also shown in `/readyz`.
- Maintenance prunes alert outbox rows with the delivery log's retention
  (never inside the hour), and logs how many it pruned were never sent.
- `EngineConfig::sender` names the server process that owns its engines'
  outbox rows: `a:` or `b:` after the witness's `node`, otherwise `n:`,
  then 32 random hex digits, made once per process. `EngineConfig::lease_epoch`
  is the alert-lease epoch an engine runs under, which the server sets
  for each engine it starts.

### Changed

- On Postgres, a server waiting to migrate polls for the migration lock
  instead of waiting for it inside a query, which a concurrent index build
  would wait for in turn. It is the same lock earlier releases take. A
  concurrent index build runs outside that lock, one at a time under a lock
  of its own, so an earlier release's migrator that starts during the build
  and waits for the migration lock inside a query never deadlocks with it. A
  concurrent index build that failed partway is dropped and built again the
  next time the server migrates.
- Deleting a monitor stops the retries of its alerts still under way, as
  its outbox rows go with it.
- `Storage::resolve_incident` and `resolve_agent_incident` write a
  recovery's outbox row only when they resolve an open incident; with
  none open they save the state and return no row. `NewOutbox::down_since`
  is no longer read.
- Each delivery attempt makes one more database round trip, to check the
  outbox row, and each alert one more, to mark it sent. Each engine start
  makes one more transaction, to claim unsent alerts, or more while rows
  are pending or a claim fails; each alert taken over makes one more read,
  of who already has it.
- Delivery is at least once. A duplicate is possible for the attempt
  already on its way when another engine takes the row over, and a
  channel or subscriber that gave up, or was skipped, before a takeover is
  tried again. If who already has a taken-over alert cannot be read, it
  goes to everyone.
- Known gaps, as takeover happens only when an engine starts, and an
  engine never takes over its own process's rows:
  - An alert whose save committed but whose reply was lost waits until
    another process starts: the next restart, or the other node taking
    over. It is lost if that happens more than an hour later, and then
    counted in `alerts_expired_unsent`. So is an alert whose delivery
    stopped unsent, at the shutdown grace or after a database outage that
    outlasted every attempt, while its server runs on.
  - An alert the old owner commits after the new engine's claims at
    startup, such as from a check still in flight as its lease lapsed,
    waits in the same way, and is lost in the same way.
  - Expiry compares the `created_at` the raising server gave the alert
    with the claiming server's clock. A claimant whose clock runs more
    than an hour ahead expires alerts still due, and one that runs behind
    may send an alert somewhat past the hour.

## 0.9.0 - 2026-12-13

### Breaking

- `ApiState::new` and `Engine::new` take any
  `uptimefish_notify::Notifier`, which a `Dispatcher` is; its methods name
  the account a notification is for. `Engine::with_probe` takes any
  `Probe` in place of a `Checker`.
- `uptimefish demo` runs an engine and checks the monitors its visitors
  add, so it now needs outbound network access. Fence it in to public
  addresses where it runs.

### Added

- `Limits::max_subscribers` caps the confirmed email subscribers across all
  of an account's status pages (default: no limit). At the cap, subscribing
  and confirming are refused with 403 `subscriptions_full`, and the public
  page says it is not taking new subscribers. Older configurations without
  the field load unchanged.
- `Storage::delete_account` deletes an account and everything it owns.

### Changed

- `uptimefish demo` is no longer read-only. Everyone who signs in with the
  published login gets a copy of the demo of their own, deleted after two
  hours, to change as they like: at most 40 monitors, checked every minute
  at most, 30 copies at once and 5 an hour from one address (an IPv6 /64
  counts as one), 120 changes an hour (signing out is never refused), with
  the status-page subscriptions taken signed out budgeted across the demo
  and per client (an IPv6 /64 as one), and request bodies of 16 KiB. The
  made-up monitors keep making up results, and their story goes on (the
  Orders API recovers 12 minutes in); monitors visitors add are checked for
  real, at public addresses only, DNS monitors through 1.1.1.1. Nothing is
  ever sent: alerts, test notifications and status-page emails land in the
  copy's new Inbox page, with working links, so subscribing to its status
  page works end to end. The demo runs an engine, so it now needs outbound
  network access.
- Dashboard, status and subscription pages ask proxies not to hide email
  addresses (`<!--email_off-->`): Cloudflare's Email Obfuscation showed
  them as "[email protected]", because the Content-Security-Policy blocks
  its decoding script.

### Removed

- The demo's `/demo` page and its `read_only_demo` API error, with
  `uptimefish_web::demo::read_only`.

## 0.8.1 - 2026-12-12

### Changed

- `uptimefish demo`'s login page fills in the demo's login, so a visitor
  only selects Log in, and fills it in again on every load, including after
  a login typed over it fails. The address is no longer written in the
  page's text, where proxies that hide email addresses, such as
  Cloudflare's Email Obfuscation, replaced it.
- The demo's read-only banner is now a small note in the bottom-left
  corner: "Read-only demo, made-up monitors · Get your own".

## 0.8.0 - 2026-12-12

### Added

- `uptimefish demo` serves a read-only public demo: about 30 made-up
  monitors with 30 days of history, groups, tags, maintenance and a status
  page at `/status/acme`, in a fresh SQLite file in a new temporary
  directory that is removed on exit. It needs no config file or database,
  runs no checks and sends nothing. Failed logins are limited per client
  address only, so one visitor's wrong guesses cannot lock the published
  login for everyone, and expired sessions are pruned every 10 minutes. Anyone may sign in with the login its login
  page shows (`demo@acme.test`, `demo-password`) and look around; every
  change, in the dashboard and the API, and every heartbeat ping is
  refused, and the dashboard explains why. `--listen` (default
  `127.0.0.1:8081`), `--base-url` and `--trusted-proxy-header` set where it
  is served. Restart it to reset the demo and bring its history up to date.
- `ApiConfig::limit_logins_per_account` (on by default) can turn off the
  per-email limit on failed logins; only the demo does.

## 0.7.0 - 2026-12-12

### Added

- Two nodes sharing an alert-lease witness can ask each other whether they
  are sending. With `witness.node`, `peer_listen`, `peer_url` and a shared
  peer token (`UPTIMEFISH_WITNESS_PEER_TOKEN_FILE`), each node serves
  `GET /v1/peer/status` on a second listener, meant for a private link such
  as WireGuard only. While the witness cannot be reached, a node takes over
  after 2 minutes only if the other node does not answer, or answers that
  it is not sending and this is node A; node B hands the lease back to
  node A once node A has been ready for three answers in a row.
  `/readyz` gains a `peer` section. Without the new keys, nothing changes.
- A node holding the alert lease drops it when the other node answers,
  since its grant, that it holds a live lease with a higher epoch, so a
  node cut off from the witness stops as soon as it asks rather than at
  its own deadline. A late renewal answer never restores a lease the
  other node's newer one replaced. This needs the witness change in
  uptimefish-cloud, whose epochs never repeat, even after a storage wipe.
- Once the service starts shutting down, a hand-back sends no release or
  retry, and drops one still on its way; the lease is released once at
  the end. If node A fails right after a hand-back, node B checks again
  within about 16 s if its release reached the witness and was answered,
  about 23 s if the answers were lost, and about 80 s if no release got
  through; no node checks in between, and never both.

### Changed

- Edits made through another node reach a running engine within one
  resync period (30 s) plus the time its read takes: the engine reads the
  active monitors every 30 s and starts, reloads, pauses or stops its
  monitors to match, without waiting for a restart.
- The Fish look is calmer: a sans-serif for everything but headings, which
  stay in Georgia, with five text sizes and two weights; labels are in
  sentence case instead of spaced capitals. Colours follow the logo, navy
  and cream, and orange now means only down or danger. Buttons are solid
  (primary, secondary, danger and subtle), the toolbar's controls share one
  height and show when they are on, and cards, menus and fields share one
  corner radius. A dashboard row shows its status as an icon whose shape
  differs per status, drawn in system colours in forced-colours mode, and on
  phones a long monitor name wraps instead of being cut short. The Basic
  look is unchanged.
- The Fish/Plain look choice moved from the top bar into the account menu,
  next to Theme, so the five main links fit beside the masthead again;
  "Settings" was cut off on wide screens with Georgia. The top bar's
  controls now share one height.
- The dashboard toolbar uses one font, size and border for every control,
  and the group toggle is labelled "Group" on wider screens.
- Figures in the Fish look line up: dates, times and uptimes use lining,
  equal-width digits instead of Georgia's old-style ones.
- Cards side by side on a monitor's page keep their own height, and its
  latest results show compact times on phones.
- Pages use the full width of the window, inside a margin that grows with
  it, instead of stopping at 1200px. The sea along the bottom spans the
  window too.
- The fish at the foot of signed-in pages is gone, and "Feed the fish"
  with it: the sea now shows only the boat rocking on the swell and the
  gulls drifting, in a band no taller than the drawing.
- A new Uptime Fish logo: a woodcut mackerel lettered UPTIME.FISH heads
  the top bar, and the tab icon is the mackerel's head on a navy tile,
  turning to its bones on red while a monitor is down. The logo is drawn
  in the page, so it keeps its colours in light and dark, and the old
  masthead image and the handwriting font are gone.
- Public status pages in the Uptime Fish look no longer draw the doodle
  fish: the header is the page's title alone, and the footer reads
  "Powered by" beside the logo.
- The fish look's older decorations are gone: the fish peeking over the
  login and setup cards, the 404 page's lost fish, the empty fishbowls,
  rising bubbles (while loading and in maintenance), the water filling
  uptime cards and the bubbles on a recovered row. Empty states and the
  404 page show the same plain icon in both looks, and loading shows three
  still dots.
- The Plain look is now called Basic, and it is a hand-written page from
  the early web: Times and Courier, blue underlined links that turn purple
  once visited, grey bevelled buttons, sunken fields, ruled tables and
  square corners, in basic colours on a white page or, in dark, a black
  one. Its logo and tab icon are a new pixel-art fish. Saved choices carry
  over: the cookie and the status page setting still say `plain`.

### Fixed

- The count on the dashboard's incident ribbon was hard to read (the link
  colour on orange, below 2:1); it is now a solid down chip that meets
  WCAG AA in both themes.
- In the Plain look the dashboard's down count was coloured like a link;
  it now shows in the down colour on a tinted badge.
- A public status page section listed only how many monitors were up, so
  a section with one down read "5 up"; it now reads "1 down · 5 up".
- Public uptime squares no longer rely on colour alone: a day or hour with
  some downtime fills half its square, a down one is split across the
  middle, and maintenance shows as a frame.
- The dashboard's group toggle used the link colour in every state, so on
  and off looked alike.
- The keyboard focus ring on the top bar's links was cut off at the top
  and bottom.
- Fields side by side in a form, such as the monitor form's Method and
  Accepted status codes, no longer stretch to different heights when one
  has a longer hint, and Basic's selects match its text fields.
- A form that comes back with errors moves keyboard focus to the first
  field to fix, instead of leaving it at the top of the page.
- The bulk action bar's select and buttons are one height.
- The response time chart's legend uses the page's fonts instead of the
  system font, and shows "–" for the time while the cursor is off the
  chart.
- In Basic, the unread marker no longer covers the notification bell.
- On phones, stacked tables label every value in the page's font, and a
  monitor's latest results put the date above the time, leaving the
  result room.
- The group toggle no longer claims to be a pressed button, which a link
  cannot be; its name says whether grouping is on.
- Postgres: deleting several monitors at once no longer deadlocks with
  incoming check results or with tagging those monitors, and rollup pruning
  no longer deadlocks with incoming check results. Postgres used to abort
  one side, so the bulk action failed or a batch of results was retried.
  Bulk monitor changes now lock their monitors in id order, the order
  result batches use, and pruning skips rollups being written, leaving them
  to its next run.
- Quick search shows a focus ring around its field when it opens from the
  keyboard; the field hid its own outline.

## 0.6.1 - 2026-12-11

### Fixed

- A monitor that changes between a heartbeat and an active check now starts
  its state over, together with the change: failures the old check counted
  no longer count toward the new one, so an HTTP failure just before a
  switch to a heartbeat no longer postpones its first missed-ping deadline
  by up to an interval. Its last ping is forgotten, so a ping from before
  the change recovers nothing after it. It shows as pending, or paused if
  the same change pauses it, until the new check's first result; an open
  incident stays open until the new check passes. A check of the old kind
  still running at the change is kept in the history but opens or closes
  no incident.

## 0.6.0 - 2026-12-11

### Changed

- **With a `[witness]` section, a node now checks and alerts only while it
  is active.** Before, every node checked and alerted whatever the lease
  said. Now the node runs checks, incidents, alerts, subscriber notices,
  heartbeat deadlines, agent-offline marks and pruning only while it holds
  the alert lease, or while the witness cannot be reached: at once for a
  node that held the lease, and after 2 minutes for one that did not.
  Otherwise it is passive: it starts no checks, answers push agents
  `503`, and reports idle figures (`0 / 0`) to the witness. A node that
  turns passive loses nothing under way: checks in flight finish and are
  stored, and alerts and notices already raised are still delivered, with
  their retries, so one may go out after the lease is lost; the other
  node does not send it again. Checks still stuck 2 minutes after the
  hand-over are aborted and logged, so the node can become active again;
  a write stuck that long that commits later may lose its alert. A grant
  under a new epoch restarts the engine, so it reloads the saved state;
  a heartbeat deadline counted before a restart is not counted again
  after it. An engine schedules its checks before it claims maintenance
  starts, so a claim held up by a database lock delays only the notice.
  Operators see the engine start once the
  witness first grants the lease, usually at the first request, instead
  of at startup; a node restarted after a crash waits up to the lease
  length (60 s) before checking. Installs without `[witness]` are
  unchanged.
- With a `[witness]` section, any status below `500` other than `200`,
  `409` and `429`, such as `401` or `403` for a wrong or rotated token, now
  counts as a refusal rather than as the witness being unreachable. A
  `429` still counts as unreachable, like a `5xx`. **A node whose
  token is refused goes passive** and stays so, logging the status as an
  error, instead of taking over after 2 minutes. A `409` to a renewal that
  names no holder makes the node acquire the lease again at once.
- A heartbeat monitor's deadline now reads the last stored ping before it
  counts the ping missed, so a ping stored without reaching the engine,
  as on the other node, moves the deadline instead of taking the monitor
  down. A read that fails or takes over 40 seconds (the database pool's
  30-second wait for a connection, plus 10) counts the miss.
- `/readyz` reports the node's `role`: `active`, `active_without_lease`,
  `passive` or `starting`. A passive node that is otherwise healthy answers
  200, though its engine is not running; a starting node answers 503. An
  active node, with a witness or without, answers 503 until its engine has
  loaded its monitors and schedules checks, and `engine.running` says so.
  The engine's counters now count from when the engine last started.
- The web dashboard and public status pages have an illustrated Fish look
  and a compact Plain look. Switch looks and light or dark themes from
  the dashboard header. Expand monitor rows for check summaries and
  filter by status with counts that refresh alongside the table.

### Fixed

- Incident start and resolution times stay readable on narrow screens.
- Selecting all monitors no longer refreshes the list and clears the selection.

## 0.5.0 - 2026-12-11

### Added

- `[checks] location_id` (`UPTIMEFISH_CHECKS_LOCATION_ID`) sets the
  location id stored with the node's results, so nodes that share a
  database keep their results apart. Default 1, as before; 1 to
  4294967295, as higher ids belong to push agents.
- `[database] migrate = false` (`UPTIMEFISH_DATABASE_MIGRATE`), for a node
  that shares another node's Postgres or reads a read-only standby. The
  server then neither migrates nor creates `_sqlx_migrations`: it reads it
  and refuses to start, naming the migration, if one this version needs is
  missing, one is unknown to this version, recorded twice, failed, or
  applied from different SQL. Nor does it create the default account: it
  refuses to start until a server that migrates has made it. Default true. SQLite refuses `false`.
  `uptimefish migrate` migrates either way.

### Fixed

- Push agents: one agent token can no longer flood the server with results.
  The server keeps and applies at most one result per monitor per schedule
  slot, so extra results with made-up start times no longer pad uptime
  history or open and close incidents faster than the monitor's interval.
  Each agent may also hand on at most four times the results its monitors
  produce, and at least 1,000 a minute (429 `rate_limited` past it). Each
  alert destination queues at most 256 notifications; past that, new ones
  are dropped and logged.
- Dependencies with security advisories: `lettre` 0.11.26, which fixes SMTP
  command and header injection through line breaks, among others
  (RUSTSEC-2026-0665 to 0669), and `serde_json` 1.0.157, which fixes a stack
  overflow parsing untrusted JSON, among others (RUSTSEC-2026-0649, 0650,
  0659). `serde` moves off a yanked release. A new **Audit** workflow runs
  `cargo audit` daily and on dependency changes.

## 0.4.0 - 2026-12-11

### Added

- Tailscale: with `[checks] tailscale_socket` set, checks may reach the
  devices on your tailnet that its access rules allow, while the node is
  connected as a tagged device. Owners connect it from **Settings → Private
  networks**, and `GET /api/v1/networks` shows its state.
  `deploy/docker-compose.tailscale.yml` runs Tailscale beside Uptime Fish.
- Twingate: with `[checks] twingate_interface` set, checks may reach the
  private ranges a Twingate client routes for its service account's
  Resources, less any address the machine delivers locally, and nothing
  else private.
  Access follows the client's routes within a second. Owners upload the
  service key from **Settings → Private networks**
  (`[checks] twingate_key_path`), and
  `GET /api/v1/networks` has a `twingate` member.
  `deploy/docker-compose.twingate.yml` runs Twingate's client beside Uptime
  Fish. Checks now also follow changes to `/etc/resolv.conf` within two
  seconds, and `100.95.0.251` to `100.95.0.254` (Twingate's resolvers) are
  guarded like Tailscale's.
- `/readyz` reports the alert lease as the node last saw it: `witness`
  with `configured`, `reachable` and `lease` (`held`, `lapsed`,
  `not_held` or `unknown`).
- Each Tailscale device listed under **Settings → Private networks** links
  to a new HTTP or TCP port monitor filled in with its address.
  `/monitors/new` takes `name`, `url` and `host` as starting values.
- Push agents, server side, off unless `[agents] enabled = true`
  (`UPTIMEFISH_AGENTS_ENABLED`). Owners and admins add agents and their
  tokens under **Settings → Agents** or `/api/v1/agents`, and a monitor's
  **Runs from** (`agent` in the API) assigns it to one. An agent fetches its
  monitors from `GET /api/v1/agent/config` and pushes results to
  `POST /api/v1/agent/results`, which answers once the results are stored
  (503 `retry_later` otherwise, so the agent sends the batch again; each
  result is stored once, and a copy of a batch still being stored, or a
  batch past the 10,000 results the server queues, is turned away the
  same way). An agent sends its batches one at a time, in order, as
  results older than ones already applied are kept as history only. The
  server never connects to it. An agent
  counts as offline after three intervals of its shortest monitor (at least
  two minutes) without a call, and its monitors' state then waits for it.
  Alerts when an agent goes offline come in a later release. Migration
  `0005` adds the `agents`, `agent_tokens` and `agent_batches` tables,
  `monitors.location_id`, and a unique index on agents' results in
  `check_results`.
- The push agent, `uptimefish-agent` (`crates/agent`), and its image,
  `deploy/Dockerfile.agent`, with `deploy/docker-compose.agent.yml`. It
  runs the monitors assigned to it on the server's schedule slots, pushes
  gzip-compressed batches that keep their id until the server answers 200,
  keeps up to an hour of results in memory while the server is away, and
  reaches only public addresses and the private ranges in its own
  `allow_cidrs`. Settings come from a TOML file and
  `UPTIMEFISH_AGENT_<KEY>` variables; the token only from a file.
  `uptimefish-agent check-config` shows the effective network policy.
- The push agent can follow Tailscale and Twingate like the server:
  `tailscale_socket` (`UPTIMEFISH_AGENT_TAILSCALE_SOCKET`) and
  `twingate_interface` (`UPTIMEFISH_AGENT_TWINGATE_INTERFACE`) add the
  tagged node's peers or the private ranges Twingate routes to what its
  checks may reach, on top of `allow_cidrs`, and nothing while the mesh is
  down, untagged or unreadable. An agent follows one mesh: setting both is
  an error. `deploy/docker-compose.agent.tailscale.yml`
  and `deploy/docker-compose.agent.twingate.yml` run each mesh's official
  client beside the agent. The watchers live in a new crate,
  `uptimefish-mesh`, shared by both; `uptimefish_api::mesh`,
  `uptimefish_api::twingate_key`, `uptimefish_server::tailscale` and
  `uptimefish_server::twingate` still work, and the watchers take the
  API's `Clock`, which moved to `uptimefish_core::clock` and is still
  re-exported as `uptimefish_api::{Clock, ManualClock, SystemClock}`.
- One-command agent install. Each release publishes the agent's image,
  `ghcr.io/esaueng/uptimefish-agent`, tagged like the server's, and a new
  agent or token under **Settings → Agents** comes with a `docker run`
  command that asks for the token, saves it into a volume named after the
  server and the agent (`uptimefish-agent-<server>-<hash>-<id>`), and starts the
  agent, in a container of the same name, from the image of the server's version. The token is
  pasted at a prompt, never part of the command, so it stays out of shell
  history. The forms take the private ranges the agent may reach, checked
  as the agent checks them, to fill in the command; they are not stored,
  and without them the agent checks public addresses only. The command
  uses `server.base_url`, and says so when that is not an `https://`
  address agents can reach. `uptimefish-agent save-token` reads a token
  with echo off at a terminal, which it always puts back, also on Ctrl-C,
  `Ctrl+\`, SIGTERM and SIGHUP, while ignoring Ctrl+Z; or from standard
  input otherwise; and
  writes it atomically as `token_file`, needing no other setting. It
  never replaces a token already saved unless given `--replace`, as the
  rotation command shown with the token is, so a second install that
  lands on the same volume stops instead of taking over an agent.
  `deploy/docker-compose.agent.yml` now pulls the published image.

### Changed

- `deploy/uptimefish.service` raises the open-file limit to 65536
  (`LimitNOFILE`). systemd's default of 1024 can run out with many checks
  in flight. Copy the line into an installed unit, then run
  `systemctl daemon-reload` and restart the service.

## 0.3.0 - 2026-12-09

### Added

- An optional `[witness]` section (`url`, and the token from
  `UPTIMEFISH_WITNESS_TOKEN_FILE`) makes the server hold an alert lease at
  an outside witness, polling it every 20 s, and release it on shutdown.
  Each request reports, for an outside watchdog, how many check slots the
  node's schedule called for per minute and how many of their results it
  stored, over the 5 minutes of slots that ended 90 s ago. Alerts do not depend on the lease yet. `migrate` and
  `create-user` ignore the section. Without it nothing changes.
- `/readyz` reports `check_results_stored`, the results of active checks
  written to the database since the process started.
- `[checks] allow_cidrs` lists private ranges, such as a Tailscale or
  Twingate mesh, that checks and alerts may reach with `network = "public"`.
  Loopback, link-local and cloud metadata addresses stay refused unless a
  range lies wholly inside them.
- `/readyz` reports more about each part: when the server started, how
  long the database took to answer, when the last check finished, when a
  notification was last delivered or last failed, and whether email is set
  up, with its own sent and failed counts and times. Nothing in it is
  secret, and the status code still depends only on the database, the
  engine and shutdown.

### Fixed

- Saving a status page through the API without `bar_window` or
  `subscriptions_enabled` could undo another admin's change to them made
  in between. Left out, they now keep whatever the page has when the save
  is written, as `look` already did.
- A status page form posted with uptime bars other than the last 24 hours
  or the last 90 days now shows an error instead of quietly saving the
  24-hour bars.

## 0.2.0 - 2026-12-07

### Breaking

- UptimeWorker is now **Uptime Fish** (https://uptime.fish). Every name
  changes, with no fallback to the old ones:
  - the binary is `uptimefish`, the crates are `uptimefish-*`, and the image
    is `ghcr.io/esaueng/uptimefish`;
  - environment variables start with `UPTIMEFISH_` instead of
    `UPTIMEWORKER_` (for example `UPTIMEFISH_CONFIG`,
    `UPTIMEFISH_DATABASE_URL`);
  - the default paths are `/etc/uptimefish/config.toml` and
    `/var/lib/uptimefish/uptimefish.db`, and the systemd unit and system
    user are `uptimefish`;
  - the Docker Compose project, service and Postgres database and role are
    named `uptimefish`;
  - webhooks are signed in `X-UptimeFish-Timestamp` and
    `X-UptimeFish-Signature` (same algorithm), API clients send
    `X-UptimeFish-CSRF`, and the user agent is `UptimeFish/<version>`.

  Existing installs need a one-time upgrade: follow the procedure for your
  setup (systemd, Docker Compose with SQLite, or Docker Compose with Postgres)
  in [deploy/README.md](deploy/README.md#upgrading-from-uptimeworker) from
  start to finish, and update webhook receivers to read the new header names.
- The dashboard's theme and collapsed-group cookies are now `uf_theme` and
  `uf_collapsed`, so everyone's light/dark choice and collapsed groups reset
  once after upgrading.

### Added

- A new look for the dashboard, the default: a formal, hand-drawn style on
  warm paper with ink outlines, slightly uneven corners, a wavy line under
  the top bar, a highlighter under the current page, dashed row dividers,
  status pills with words, and a doodle fish as the logo and favicon. The
  "Uptime Fish" wordmark uses Kalam Bold, bundled as a small subset under
  the SIL Open Font License 1.1 (no font is fetched from elsewhere). A
  Fish/Plain switch next to the theme switch (and on the login page) turns
  it off, remembered in the `uf_look` cookie; public status pages stay
  plain. Status symbols now have a shape and a mark as well as a colour,
  the dashboard shows down monitors in an incident banner over the table,
  and its favicon gets a red badge while a monitor is down.
- In the fish look, an aquarium at the foot of signed-in pages: a pale
  sea under a hand-drawn waterline, where the doodle fish swims across with
  a wiggling tail, looks worried (raised brows, a sweat drop) while any
  monitor is down and sleeps during maintenance, on every page and kept
  current while the page stays open. It never blocks clicks,
  pauses in a hidden tab and keeps still when the system asks for reduced
  motion. Empty lists, the 404 page, login, loading and uptime cards get
  small fish touches, and the command palette can feed the fish. The plain
  look has none of it.
- Status pages have a look setting, plain (the default, and what existing
  pages keep) or Uptime Fish, in the page form and as `look` in the API.
  Visitors' own theme and look choices never change it. The database gains
  a `status_pages.look` column (migration 0004).

### Changed

- Only requests for static assets negotiate compression. A request for an
  asset whose `Accept-Encoding` refuses both gzip and identity now gets
  `406 Not Acceptable`; API calls and pages ignore `Accept-Encoding` and
  are always answered uncompressed, as before.

### Fixed

- In the light theme, the up, pending and paused status symbols were too
  faint against white cards (the pending triangle was 2.6:1). They now reach
  at least 3:1, and the account menu's Theme and Look choices move with the
  arrow keys.
- Healthy squares in a status page's uptime bars were too faint in the light
  theme (2.5:1 against the card); they now use the full up colour.
- An email whose delivery-log write was stored but whose reply was lost no
  longer counts twice toward the monthly email limit. Each delivery now has a
  unique key, and a failed log write is retried with it. The database gains a
  `deliveries.delivery_key` column through an automatic migration.

## 0.1.0 - 2026-12-07

The first public release.

### Added

- A single `uptimefish` binary with SQLite or Postgres storage, and the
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
