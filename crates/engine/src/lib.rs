//! Runs scheduled checks, tracks monitor state, raises incidents and sends alerts.
//!
//! The engine is the long-running part of a node. The server builds one with
//! [`Engine::new`], keeps an [`EngineHandle`] for the API, and calls
//! [`Engine::run`] until shutdown.
//!
//! # Scheduling
//!
//! [`Engine::with_store`] accepts a custom [`EngineStore`]. Use
//! [`EngineConfig::suspend`] when heartbeat or agent input is unavailable.
//! Suspension leaves saved state intact and excludes those monitors from
//! scheduling, including during reconciliation and individual reloads.
//!
//! Every non-suspended monitor gets its own small task. An active check runs on the core
//! schedule grid, `phase + k * interval`, so a monitor keeps the same slots
//! across restarts and on every node. Checks share a semaphore of
//! [`EngineConfig::max_concurrent_checks`] permits. A monitor that falls behind,
//! because permits ran out or storage was slow, runs once and then moves to the
//! next slot after now: missed slots are skipped and counted, never burst.
//!
//! The API tells the engine about changes through the [`EngineHandle`]. A
//! changed monitor is reloaded from storage by its own task, so pausing,
//! resuming and editing take effect without a restart. Because one task owns
//! each monitor, its results, reloads and heartbeats are handled one at a
//! time and never race.
//!
//! The API reports a change only to the engine in its own process, so with
//! two nodes over one database, an edit made through the other node never
//! reaches this engine that way. Every [`EngineConfig::monitor_resync`]
//! ([`MONITOR_RESYNC`], 30 s), the engine therefore reads every active
//! monitor and its state in one statement and reconciles them with its
//! tasks, the same way a reported change would: a monitor it has no task
//! for is started, a monitor whose `updated_at` moved is reloaded, with
//! its state, by its task unless the task holds that update already, and
//! a monitor a task holds as active that the read did not find is
//! reloaded too, so a paused one pauses and a deleted one's task ends. So
//! a change takes effect within one period plus the time the read takes.
//! In the steady state that read is all a reconcile costs. A read that fails
//! is logged and tried again at the next tick; the monitors running carry
//! on as they are. The reconcile stops with the engine, and once a
//! hand-over begins it starts nothing. Pings stored through the other node
//! are not part of it: a heartbeat deadline reads the last ping again (see
//! below), and maintenance windows have their own refresh.
//!
//! # Checks on request
//!
//! [`EngineHandle::check_now`] has a monitor checked at once, for a person
//! who does not want to wait for its next slot. The request goes to the
//! monitor's task like a reported change, so the check never overlaps
//! another of the same monitor. It takes a permit like any other, and also
//! one of a quarter as many for checks ahead of their slot, so that a
//! thousand asked for at once leave room for the schedule.
//!
//! Its result goes through the pipeline below: it can open or resolve an
//! incident and send alerts. But asking often changes no figure and trips no
//! alarm. A failure adds nothing toward a `failure_threshold` above 1, which
//! only the schedule reaches. And the result counts toward uptime only if
//! none has for an interval, as for a monitor just created or resumed, or if
//! it opens an incident; otherwise it is stored as an extra one, which shows
//! in the history alone.
//!
//! It is extra to the schedule. The slot booked stays booked, and one that
//! falls due while the check runs is run right after it. The result is
//! credited to no slot, so [`Throughput`] counts it neither as expected nor
//! as stored. Nor does it cost a slot, however slow it is: if it and the
//! slot's own check together run past the slot after that, that one runs
//! late too, and so on until the schedule has caught up. If the process was
//! stopped meanwhile, for longer than an interval, the slots gone by are
//! skipped as usual.
//!
//! The next check to start, a slot's included, answers every request
//! waiting by then, so many requests at once cost one check. One that
//! arrives while a check runs waits for the next, as it asked for a result
//! newer than that check's.
//!
//! A request starts nothing for a monitor this engine does not check: one
//! that is paused, suspended, a heartbeat, run by an agent, of a type this
//! node cannot check, or unknown. It resolves to `None` then, as it does
//! when the engine stops first.
//!
//! # The per-result pipeline
//!
//! 1. Apply the [`CheckResult`](uptimefish_core::CheckResult) to a copy of
//!    the [`MonitorState`](uptimefish_core::MonitorState).
//! 2. On `Down`, open an incident; on `Recovered`, resolve the open one.
//!    Either way, storage saves the new state and writes the alert to the
//!    alert outbox in the same transaction, and allows at most one open
//!    incident per monitor. The result is appended once that commits and
//!    the alert is handed off.
//! 3. Otherwise, store the result and the new state in one transaction.
//! 4. Notify, in the background.
//!
//! The state only advances in memory once its write commits. If the write
//! fails, nothing of the observation is stored and the monitor keeps its
//! previous state, so the next check produces the same change and the write
//! is retried. So the saved state always counts every stored failure and
//! everything the engine has counted. After a crash, the restarted engine
//! reads the saved state: a monitor that was down stays down without a
//! second incident or alert, and a recovery always finds the incident it
//! closes.
//!
//! An alert goes out after the write commits, from the outbox row written
//! with it. An alert cut off before it is handled, by a crash, the shutdown
//! deadline, a failed lookup of its channels, or a database outage that
//! outlasts every check of its row before an attempt, leaves its row
//! unsent, and the next engine of another server process takes it over
//! (see [Takeover](#takeover)): the other node's, or this node's after a
//! restart, as a restarted server is a new process. A crash between a
//! transition's commit and appending its result loses that result from the
//! history, never the state that counts it.
//!
//! A transition whose write committed but whose reply was lost is retried
//! by the next result, which finds its work done and writes no second row
//! and sends no alert of its own. The row the first write committed is
//! still owed, but its own process never claims it, so it waits for the
//! next engine of another process (see [Takeover](#takeover)).
//!
//! One alert can be missed at the upgrade to the outbox. An engine of an
//! earlier release, or one with no sender, writes no outbox row with a
//! recovery, so a recovery it committed but lost the reply to just before
//! the node is upgraded is never sent: the upgraded engine finds no
//! incident open, or loads the monitor up, and cannot tell that recovery
//! from one already announced. It sends nothing rather than risk a second
//! "recovered" alert. It can happen only on the first upgrade to an outbox
//! release, or when an engine first runs with a sender. A retried write
//! never sends a second alert; a delivery the recipient handled but did not
//! acknowledge in time is retried, as before, and can arrive twice.
//!
//! # Heartbeats
//!
//! Heartbeat monitors are never checked. Their task sleeps until the deadline
//! from [`HeartbeatCheck::overdue_at`](uptimefish_core::HeartbeatCheck::overdue_at)
//! and then records a failed result, [`Failure::HeartbeatOverdue`], which
//! goes through the same pipeline. Each further interval without a ping
//! counts as one more failure, so `failure_threshold` means missed intervals.
//! A deadline counted before the engine restarts is not counted again: the
//! next is due an interval after the state's last failure.
//! [`EngineHandle::heartbeat`] moves the deadline and observes the monitor up
//! at once, so recovery needs no wait. A ping stored but never reported, for
//! example because the process stopped in between, is applied when the
//! monitor is loaded, if it is newer than the state's last failure and the
//! start of any open outage. If recording a ping fails, the task reloads the
//! monitor and applies the stored ping again. While a failed reload waits to be retried, the task runs nothing
//! else, so a pause it has not read yet cannot be ignored.
//!
//! A monitor that changes between a heartbeat and an active check starts
//! its state over (see [`MonitorState::start_over`](uptimefish_core::MonitorState::start_over)),
//! as the old check's failures and pings say nothing about the new one.
//! Storage does so, and forgets the last ping, in the transaction that
//! saves the change, and the engine reads each monitor's settings and state
//! at startup in one statement, so it never pairs the new kind with the old
//! state. A running task does the same to the state it holds when it
//! reloads the changed monitor, so its next write does not save the old
//! failures again. A check of the old kind that ends after the change is
//! reported is stored in the history without moving the state, and a
//! deadline whose read of the last ping finds the monitor no longer a
//! heartbeat counts no miss.
//!
//! Gaps remain where a check of the old kind is applied after the change
//! committed. An engine that never hears of the change, such as one
//! handing over with that check still running, saves the state it leads
//! to, and the next engine loads that state with the new settings: the
//! failures it counts were the old check's, so a heartbeat's next deadline
//! may come up to an interval late, once. A running engine applies a check
//! that ends in the moment between the change's commit and its report,
//! then starts the state over when the report arrives, keeping an outage
//! that check opened. Either way an incident it opened stays open, and
//! alerts, as the check did fail, until the new check passes.
//!
//! # Agents
//!
//! A monitor assigned to a push agent ([`MonitorRecord::location`]) is
//! never checked here and never confirmed by another location: its task
//! books no slot and no deadline. Only its agent's results move it. The API
//! checks a pushed batch (the agent's token, the monitor's assignment and
//! account, the time window) and passes each result to
//! [`EngineHandle::agent_results`], which routes it to the monitor's task
//! like a heartbeat, so it goes through the same pipeline as a node's
//! check: state, incidents, alerts and maintenance windows all apply.
//!
//! Results are applied in time order. One that started no later than the
//! newest result stored for the monitor (read from storage once per task,
//! so it holds across restarts) is stored in the history but leaves the
//! state alone, so a stale outcome never overrides a newer one. When a
//! result does not match the settings a task holds (another agent, or the
//! monitor held as server-run or paused), the task reloads the monitor
//! first, as it may have been edited through another node, and drops the
//! result only if the fresh settings agree. The handle's future resolves
//! once every result is stored or dropped, and the API remembers the batch
//! only then. A batch whose reply was lost is sent again; storage keeps one
//! copy of each agent result, and the stored ones are no newer than the
//! newest, so sending it again changes nothing. This relies on the agent
//! sending batches one at a time, in order (see `uptimefish_core::agent`).
//! Once a monitor's result in a delivery fails to store, that monitor's
//! later results in it wait for the retry, which applies them in order;
//! other monitors' results go ahead. Each write that applies an agent's
//! result checks, in its transaction, that the monitor still runs from that
//! agent, so a monitor moved after the API checked it takes none and the
//! result is dropped. Once a transition has committed, though, its result
//! is appended to the history even if the monitor has moved since. At most
//! [`MAX_QUEUED_AGENT_RESULTS`] are queued at once; a batch that would pass
//! that is refused whole.
//!
//! With [`EngineConfig::agents_enabled`], the engine also watches whether
//! each agent is online, marking it offline after three of its shortest
//! interval without contact (at least two minutes). Going offline raises
//! no incident: its monitors keep their last state, so their evaluation
//! pauses, and resumes with the results the agent sends when it returns.
//! The offline and online marks are recorded once each and logged; no
//! notification is sent for them yet.
//!
//! # Notifications
//!
//! Each enabled channel linked to the monitor gets its own task, so a slow or
//! failing channel never holds up checks or other channels. Within one
//! engine, a channel gets a monitor's alerts in order, so "recovered" never
//! overtakes a "down" that engine is still retrying; alerts of different
//! engines, as across a hand-over, have no such order (see Takeover).
//! Retryable errors
//! are retried with jittered exponential backoff, honouring `Retry-After`
//! ([`RetryPolicy`]). Every attempt is written to the delivery log. Email
//! channels count against [`Limits::monthly_alert_emails`](uptimefish_core::Limits::monthly_alert_emails);
//! over the limit, the delivery is skipped and logged as `email_limit`.
//! Status-page subscribers get down and recovery notices by email too, as
//! described in the `alert` module, counted against the same limit.
//!
//! Each attempt first checks that this engine still holds the alert's
//! outbox row, and the row is marked sent once every channel and subscriber
//! has a final outcome. A row is held by the process that raised it, named
//! by [`EngineConfig::sender`], under a token of the raising engine's own,
//! so a delivery stops once another engine takes its row over, or the
//! monitor is deleted. Every attempt is logged with its outbox row and
//! [`EngineConfig::lease_epoch`].
//!
//! # Takeover
//!
//! Each engine, as it starts, claims the outbox rows that other server
//! processes left unsent, up to an hour old, and queues them before it
//! schedules any monitor, so within a monitor the alerts claimed then go
//! ahead of those this engine's checks raise. A lane holds a bounded
//! number of alerts; one a full lane refuses is left unsent, as any alert
//! a full lane refuses is. Rows a claim skipped because another
//! transaction held them, or rows of a claim that failed at startup, may
//! be claimed before the checks run, while pages come back full, or else
//! from the background once they run. Beyond that the order of replayed alerts is best-effort:
//! across monitors sharing a channel, across claims, and across engines,
//! including a hand-over within one process, a replayed alert can reach a
//! channel after a newer one, and a "down" after its "recovered". A claim
//! never takes a
//! row its own process owns, since an older engine of the process may still
//! be sending it, nor one whose owner runs under a higher alert-lease
//! epoch; an engine with no epoch, or a row raised without one, may take
//! any. The holder a row is taken from stops at its next attempt, when its
//! fence check fails, so at most the attempt already on the wire is sent
//! twice. A replayed alert gets a fresh retry budget and skips the channels
//! and subscribers the delivery log shows it already reached; one that
//! gave up or was skipped there is tried again.
//!
//! A claim that fails is tried again with the same claim token, which
//! finds the rows of a claim that committed but lost its reply, 3 times a
//! second apart; then the engine starts anyway and keeps trying every
//! 30 s until a try goes through, and alerts it takes over then may go out
//! after newer ones. While any claim that returns reports more rows
//! pending, a retry of an earlier engine's claim included, it claims
//! again with a new token: at once, before scheduling, while pages come
//! back full, then every 5 s until none is pending. A claim storage
//! refuses for good, as for an epoch it cannot store, is dropped. Rows
//! that nobody sent within the hour are marked expired, never sent, logged
//! once and counted in [`EngineStats::alerts_expired_unsent`]. Maintenance
//! prunes outbox rows with the delivery log's retention, and logs those
//! pruned that were never sent.
//!
//! A claim whose outcome is not known outlives its engine. It stays in its
//! process's book of unresolved claims until a try at it returns, and each
//! claim of any engine of the process first retries those, with their own
//! token and the epoch they were made under, and sends what they took. So
//! when a claim commits but loses its reply and a new lease grant hands
//! the engine over before it retries, the next engine of the same process,
//! which takes none of its own process's rows, still sends them. Those
//! tries run one at a time, so a claim's rows are sent by one engine only.
//!
//! A "down" whose incident is resolved is never taken over: the claim
//! marks it superseded, and it is logged. Its "recovered" covers it,
//! whether that was sent, gave up after its retries, or is still unsent,
//! and then taken over and sent in its own right. The claim reads the
//! incident in the statement that picks the rows it takes, so it never
//! takes a down after it has seen its incident resolved. That makes a late
//! "down" rarer, not impossible: a down taken while its incident was open
//! can still follow its "recovered" when the two go out from different
//! claims or engines. The accepted cost: in rare cases where a down's
//! sending was cut short, a webhook may receive a "recovered" without its
//! "down".
//!
//! An engine claims only as it starts, and from the background until those
//! claims are done. These gaps remain:
//!
//! - An alert whose transition committed but whose reply was lost waits
//!   until an engine of another process starts: the next restart, or the
//!   other node taking over. It is lost if that happens more than an hour
//!   later. The same goes for an alert whose delivery its engine stopped
//!   unsent, at the shutdown grace or after a database outage that
//!   outlasts every fence check, while the process runs on.
//! - An alert the old owner commits after this engine's claims at startup,
//!   as from a check still in flight as its lease lapsed, waits in the same
//!   way, and is lost the same way.
//! - Expiry compares the `created_at` the raising server gave a row with
//!   the claiming server's clock, so a claimant whose clock runs more than
//!   an hour ahead expires rows still due, and one that runs behind may
//!   send a row somewhat past the hour.
//!
//! # Maintenance windows
//!
//! While a maintenance window covers a monitor, its checks still run and
//! are stored, flagged as maintenance, but they skip steps 2 to 4: the
//! state does not move, no incident opens or resolves and nobody is
//! alerted. Uptime leaves those checks out. After the window, checks count
//! again: a monitor still failing goes down and alerts as usual, and one
//! that was down and came back during the window recovers on its first
//! check after it. The engine keeps the windows in memory, reloading them
//! every [`EngineConfig::maintenance_refresh`] and on
//! [`EngineHandle::maintenance_changed`]; when a window starts, the first
//! engine to notice emails the subscribers of the status pages it affects.
//! At startup the engine reads the windows before it schedules any check,
//! and claims their starts only after, so a claim that waits on a lock
//! holds up the notice, never the checks.
//!
//! # Shutdown
//!
//! When the token passed to [`Engine::run`] is cancelled, no new checks
//! start. Checks in flight finish and go through the pipeline, and pending
//! notifications keep trying, until [`EngineConfig::shutdown_grace`] runs
//! out; whatever is left then is dropped. State is written after every
//! result, so there is nothing else to flush.
//!
//! [`Engine::run_with`] adds a second token, for a node handing its work
//! over to another. It stops the scheduling at once, but loses nothing
//! already under way: checks in flight finish and go through the whole
//! pipeline, for up to [`HAND_OVER_DRAIN`], and every alert and notice
//! raised by a committed transition is delivered, with its retries, with no
//! deadline until shutdown begins, unless the next engine of another
//! process takes its row over first. A missed alert is worse than a
//! duplicate. [`Engine::checks_stopped`] says when the checks are done, so
//! the next engine can start once they are, while the last notifications
//! may still be going out. A check still running at [`HAND_OVER_DRAIN`] is
//! stuck, and is aborted so that it cannot keep the next engine from
//! starting; see there for what that risks.
//!
//! An engine runs once. To start again, as when a node becomes active once
//! more, build a new one over the same storage: it loads every monitor and
//! its saved state, as at startup, so a monitor that is down with an open
//! incident stays down without a second incident or alert. Its counters
//! and figures start afresh.
//!
//! # Time
//!
//! Every timestamp the engine writes comes from its [`Clock`]. Use
//! [`MonotonicClock`]: it reads the wall clock once and then advances with
//! the monotonic clock, so a wall-clock step neither bursts nor stalls the
//! schedule.
//!
//! [`Failure::HeartbeatOverdue`]: uptimefish_core::Failure::HeartbeatOverdue
//! [`MonitorRecord::location`]: uptimefish_storage::MonitorRecord::location

mod agents;
mod alert;
mod clock;
mod config;
mod engine;
mod handle;
mod lanes;
mod ledger;
mod maintenance;
mod monitor_task;
mod outbox;
mod pipeline;
mod ports;
mod resync;
mod retry;
mod store;
mod takeover;
mod windows;

pub use clock::{Clock, MonotonicClock, SystemClock};
pub use config::{ConfigError, EngineConfig, LimitsSource, MONITOR_RESYNC, Retention, Suspend};
pub use engine::{Engine, EngineError, HAND_OVER_DRAIN};
pub use handle::{EngineHandle, EngineStats, MAX_QUEUED_AGENT_RESULTS};
pub use ledger::{MAX_WINDOW, SETTLE, Throughput};
pub use ports::Probe;
pub use retry::RetryPolicy;
pub use store::EngineStore;
pub use tokio_util::sync::CancellationToken;

#[cfg(test)]
mod tests;
