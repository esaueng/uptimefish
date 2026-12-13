//! Alerts written to the alert outbox with their transitions and sent from
//! it: the fake store under paused time, and one restart against SQLite.

use uptimefish_storage::{ChannelInput, OUTBOX_CLAIM_PAGE, SqliteStore, Storage};

const MS: Duration = Duration::from_millis(1);

use std::collections::HashSet;

use super::*;
use crate::lost_reply;
use crate::takeover::{CLAIM_RETRIES, CLAIM_RETRY_DELAY, IDLE_CLAIM, PERIODIC_CLAIM};
use crate::{Engine, SystemClock};

impl FakeStore {
    fn rows(&self) -> Vec<OutboxRow> {
        self.with(|s| s.outbox.clone())
    }

    /// Takes row `id` over for another process, as its claim would, which
    /// keeps sending it: its fence checks keep the row from ever looking
    /// idle to a periodic claim.
    fn take_over(&self, id: u64) {
        self.with(|s| {
            let row = s.outbox.iter_mut().find(|r| r.id == OutboxId(id)).unwrap();
            row.owner = SenderId::new("b:other").unwrap();
            row.token = ClaimToken::new("c:other").unwrap();
            row.claimed_at = Timestamp::from_unix_millis(i64::MAX);
        });
    }

    /// How idle a row had to be for each claim so far to take it.
    fn claim_idles(&self) -> Vec<Option<Duration>> {
        self.with(|s| s.claim_idles.clone())
    }

    /// (fence checks, `outbox_sent` calls) so far.
    fn outbox_calls(&self) -> (u32, u32) {
        self.with(|s| (s.fences, s.sent_calls))
    }

    /// (outbox row, lease epoch, subscriber) of every logged delivery.
    fn delivery_links(&self) -> Vec<(Option<OutboxId>, Option<u64>, Option<SubscriberId>)> {
        self.with(|s| {
            s.deliveries
                .iter()
                .map(|d| (d.outbox, d.lease_epoch, d.subscriber))
                .collect()
        })
    }
}

/// A monitor that goes down at its first check, with one webhook.
fn down_with_a_hook(h: &Harness) {
    h.add(http_monitor(1, 60, 1));
    h.link(1, 10, "webhook", "hook");
    h.probe.set(1, down());
}

#[tokio::test(start_paused = true)]
async fn each_transition_writes_its_alert_to_the_outbox_and_sends_it_from_there() {
    let mut h = Harness::new();
    h.config.lease_epoch = Some(7);
    let sender = h.config.sender.clone().unwrap();
    down_with_a_hook(&h);
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 60)).await;
    settle().await;

    let incident = h.store.with(|s| s.incidents[0]);
    let rows = h.store.rows();
    assert_eq!(rows.len(), 1);
    let down = &rows[0];
    assert_eq!(
        (down.monitor, down.incident, down.event),
        (MonitorId(1), Some(incident.id), "down")
    );
    let draft = &down.draft;
    assert_eq!(draft.owner, sender);
    assert_eq!(draft.raised_epoch, Some(7));
    assert_eq!(draft.monitor_name, "monitor 1");
    assert_eq!(draft.monitor_target, "https://example.com/");
    assert_eq!(draft.down_since, incident.incident.started_at);
    assert!(draft.created_at >= draft.down_since);
    // Sent once, from the row: one fence, then marked sent.
    assert_eq!(h.notifier.events("hook"), ["down"]);
    assert!(down.sent_at.is_some());
    assert_eq!(h.store.outbox_calls(), (1, 1));
    assert_eq!(h.store.delivery_links(), [(Some(down.id), Some(7), None)]);

    // The recovery writes a row of its own, with the same raise token.
    h.probe.set(1, up());
    tokio::time::sleep(60 * SEC).await;
    let rows = h.store.rows();
    assert_eq!(rows.len(), 2);
    let recovered = &rows[1];
    assert_eq!(
        (recovered.incident, recovered.event),
        (Some(incident.id), "recovered")
    );
    assert_eq!(recovered.draft.down_since, incident.incident.started_at);
    assert_eq!(recovered.draft.claim, draft.claim);
    assert!(recovered.sent_at.is_some());
    assert_eq!(h.notifier.events("hook"), ["down", "recovered"]);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_new_engine_raises_under_a_token_of_its_own() {
    let h = Harness::new();
    down_with_a_hook(&h);
    let first = h.start();
    h.sleep_past(h.first_slot(1, 60)).await;
    settle().await;
    first.stop().await;
    h.probe.set(1, up());
    let second = h.start();
    tokio::time::sleep(60 * SEC).await;
    second.stop().await;
    let rows = h.store.rows();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].draft.owner, rows[1].draft.owner, "one process");
    assert_ne!(rows[0].draft.claim, rows[1].draft.claim);
}

#[tokio::test(start_paused = true)]
async fn a_transition_that_does_not_commit_writes_no_row() {
    let h = Harness::new();
    down_with_a_hook(&h);
    h.store.with(|s| s.fail_open_incident = 1);
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 60)).await;
    settle().await;
    assert!(h.store.rows().is_empty());
    assert!(h.notifier.events("hook").is_empty());
    // The next check writes the incident and its row together.
    tokio::time::sleep(60 * SEC).await;
    assert_eq!(h.store.rows().len(), 1);
    assert_eq!(h.notifier.events("hook"), ["down"]);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn an_adopted_outage_writes_no_row() {
    let h = Harness::new();
    down_with_a_hook(&h);
    h.store.with(|s| {
        s.incidents.push(IncidentRecord {
            id: IncidentId(1),
            account: ACCOUNT,
            incident: Incident {
                monitor: MonitorId(1),
                started_at: ts(T0 - 60_000),
                resolved_at: None,
                cause: Failure::Timeout,
            },
        });
    });
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 60)).await;
    settle().await;
    assert_eq!(h.store.state(1).status, Status::Down);
    assert!(h.store.rows().is_empty());
    assert!(h.notifier.events("hook").is_empty());
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn the_row_is_marked_sent_after_the_last_channel_and_subscriber() {
    let h = Harness::new();
    h.add(http_monitor(1, 60, 1));
    h.link(1, 10, "webhook", "fast");
    h.link(1, 11, "webhook", "flaky");
    h.link(1, 12, "webhook", "rejects");
    h.subscriber(7, "sub@example.com", &[1]);
    h.subscriber(8, "two@example.com", &[1]);
    h.notifier.script(
        "flaky",
        vec![Err(DeliveryError::HttpUnavailable { status: 500 }), Ok(())],
    );
    h.notifier.script(
        "rejects",
        vec![Err(DeliveryError::HttpRejected { status: 400 })],
    );
    h.probe.set(1, down());
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 60)).await;
    settle().await;

    // Delivered, given up and the notices are final; the retry is not.
    assert_eq!(h.notifier.sent("fast").len(), 1);
    assert_eq!(h.notifier.sent("rejects").len(), 1);
    assert_eq!(h.notifier.emails().len(), 2);
    assert_eq!(h.notifier.sent("flaky").len(), 1);
    assert_eq!(h.store.rows()[0].sent_at, None);
    assert_eq!(h.store.outbox_calls().1, 0);

    tokio::time::sleep(10 * SEC).await;
    assert_eq!(h.notifier.sent("flaky").len(), 2);
    let row = &h.store.rows()[0];
    assert!(row.sent_at.is_some());
    // One fence per attempt, then one mark.
    assert_eq!(h.store.outbox_calls(), (6, 1));
    // Each notice names its subscriber and row.
    for subscriber in [7, 8] {
        assert!(h.store.delivery_links().contains(&(
            Some(row.id),
            None,
            Some(SubscriberId(subscriber))
        )));
    }
    engine.stop().await;
}

/// The channels are done, and so is the first subscriber's notice, but the
/// second subscriber's is still retrying when the engine stops: the
/// notices never finished, so the row stays unsent.
#[tokio::test(start_paused = true)]
async fn a_row_stays_unsent_while_a_later_subscriber_still_retries_at_shutdown() {
    let mut h = Harness::new();
    h.config.shutdown_grace = 5 * SEC;
    h.add(http_monitor(1, 60, 1));
    h.link(1, 10, "webhook", "hook");
    h.subscriber(7, "one@example.com", &[1]);
    h.subscriber(8, "two@example.com", &[1]);
    h.notifier.script_email(
        "two@example.com",
        vec![Err(DeliveryError::SmtpUnavailable); 10],
    );
    h.probe.set(1, down());
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 60)).await;
    settle().await;
    assert_eq!(h.notifier.events("hook"), ["down"]);
    let to: Vec<String> = h.notifier.emails().into_iter().map(|(to, _)| to).collect();
    assert_eq!(to, ["one@example.com", "two@example.com"]);
    assert_eq!(h.store.rows()[0].sent_at, None);

    engine.stop().await;
    assert_eq!(h.notifier.emails().len(), 2, "the retry never went out");
    assert_eq!(h.store.rows()[0].sent_at, None);
    assert_eq!(h.store.outbox_calls().1, 0);
}

#[tokio::test(start_paused = true)]
async fn a_row_with_nobody_to_tell_is_marked_sent_at_once() {
    let h = Harness::new();
    h.add(http_monitor(1, 60, 1));
    h.probe.set(1, down());
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 60)).await;
    settle().await;
    let rows = h.store.rows();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].sent_at.is_some());
    assert_eq!(h.store.outbox_calls(), (0, 1));
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_row_another_engine_took_over_stops_its_retries() {
    let mut h = Harness::new();
    h.config.limits = Arc::new(Limits {
        monthly_alert_emails: Some(1),
        ..Limits::UNLIMITED
    });
    h.add(http_monitor(1, 60, 1));
    h.link(1, 10, "email", "ops@example.com");
    h.notifier.script(
        "ops@example.com",
        vec![Err(DeliveryError::HttpUnavailable { status: 500 }); 10],
    );
    h.probe.set(1, down());
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 60)).await;
    settle().await;
    assert_eq!(h.notifier.sent("ops@example.com").len(), 1);

    // Another engine claims the row while this one waits to retry.
    h.store.take_over(1);
    tokio::time::sleep(300 * SEC).await;
    assert_eq!(
        h.notifier.sent("ops@example.com").len(),
        1,
        "no attempt after the fence failed"
    );
    let stats = engine.handle.stats();
    assert_eq!((stats.notification_failures, stats.email_failures), (0, 0));
    // Not marked sent: the row is the other engine's now.
    assert_eq!(h.store.rows()[0].sent_at, None);
    assert_eq!(h.store.outbox_calls().1, 0);

    // The email reservation was given back: the next alert's email fits.
    h.probe.set(1, up());
    h.notifier.script("ops@example.com", vec![Ok(())]);
    tokio::time::sleep(60 * SEC).await;
    assert_eq!(h.notifier.events("ops@example.com"), ["down", "recovered"]);
    assert!(h.store.rows()[1].sent_at.is_some());
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_row_taken_over_stops_the_subscriber_notices() {
    let h = Harness::new();
    h.add(http_monitor(1, 60, 1));
    h.subscriber(7, "one@example.com", &[1]);
    h.subscriber(8, "two@example.com", &[1]);
    h.probe.set(1, down());
    // Another engine claims the row the moment it commits.
    h.store.with(|s| s.take_over_rows = true);
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 60)).await;
    tokio::time::sleep(60 * SEC).await;
    assert!(h.notifier.emails().is_empty(), "{:?}", h.notifier.emails());
    // The first notice's fence failed, and the run stopped there.
    assert_eq!(h.store.outbox_calls(), (1, 0));
    assert!(h.store.deliveries().is_empty());
    assert_eq!(h.store.rows()[0].sent_at, None);
    engine.stop().await;
}

/// A fence check that fails says nothing about who holds the row: another
/// engine may have claimed it and be sending it. So that attempt is not
/// made, and the check is tried again after the usual backoff, with no
/// failure logged or counted.
#[tokio::test(start_paused = true)]
async fn a_failed_fence_check_skips_the_attempt_and_retries() {
    let h = Harness::new();
    h.add(http_monitor(1, 60, 1));
    h.link(1, 10, "webhook", "hook");
    h.subscriber(7, "sub@example.com", &[1]);
    // The channel's first check and the notice's both fail.
    h.store.with(|s| s.fail_fences = 2);
    h.probe.set(1, down());
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 60)).await;
    settle().await;
    assert!(h.notifier.events("hook").is_empty());
    assert!(h.notifier.emails().is_empty());
    assert!(h.store.deliveries().is_empty());
    let stats = engine.handle.stats();
    assert_eq!((stats.notification_failures, stats.email_failures), (0, 0));
    assert_eq!(h.store.rows()[0].sent_at, None);

    // The first backoff is at most ten seconds.
    tokio::time::sleep(10 * SEC).await;
    assert_eq!(h.notifier.events("hook"), ["down"]);
    assert_eq!(h.notifier.emails().len(), 1);
    assert!(h.store.rows()[0].sent_at.is_some());
    assert_eq!(h.store.outbox_calls(), (4, 1));
    let stats = engine.handle.stats();
    assert_eq!((stats.notification_failures, stats.email_failures), (0, 0));
    engine.stop().await;
}

/// A fence check that fails at every attempt stops the delivery unsent,
/// like a row taken over: the row is left for an engine that takes it
/// over, no failure is counted, and the email reservation is given back.
#[tokio::test(start_paused = true)]
async fn a_fence_check_that_keeps_failing_leaves_the_row_unsent() {
    let mut h = Harness::new();
    h.config.limits = Arc::new(Limits {
        monthly_alert_emails: Some(1),
        ..Limits::UNLIMITED
    });
    h.add(http_monitor(1, 60, 1));
    h.link(1, 10, "email", "ops@example.com");
    h.store.with(|s| s.fail_fences = 100);
    h.probe.set(1, down());
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 60)).await;
    tokio::time::sleep(600 * SEC).await;
    assert!(h.notifier.sent("ops@example.com").is_empty());
    assert!(h.store.deliveries().is_empty());
    let stats = engine.handle.stats();
    assert_eq!((stats.notification_failures, stats.email_failures), (0, 0));
    // One check per attempt, five in all; never marked sent.
    let max = h.config.retry.max_attempts;
    assert_eq!(h.store.outbox_calls(), (max, 0));
    assert_eq!(h.store.rows()[0].sent_at, None);

    // The reservation was given back: the next alert's email fits.
    h.store.with(|s| s.fail_fences = 0);
    h.probe.set(1, up());
    tokio::time::sleep(60 * SEC).await;
    assert_eq!(h.notifier.events("ops@example.com"), ["recovered"]);
    assert!(h.store.rows()[1].sent_at.is_some());
    engine.stop().await;
}

/// A fence check stuck on a row lock is bounded by the configured
/// notification timeout, counts as a failed check, and never holds up the
/// channel's lane past it. With a three-second timeout, the retry goes out
/// within five seconds, long before a fixed thirty would let it.
#[tokio::test(start_paused = true)]
async fn a_fence_check_that_hangs_times_out_and_is_retried() {
    let mut h = Harness::new();
    h.config.notification_timeout = 3 * SEC;
    h.config.retry.initial_backoff = SEC;
    down_with_a_hook(&h);
    h.store.with(|s| s.hang_fences = 1);
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 60)).await;
    tokio::time::sleep(2 * SEC).await;
    assert!(h.notifier.events("hook").is_empty());
    assert_eq!(h.store.outbox_calls(), (1, 0), "still waiting on the fence");
    // The timeout, then a backoff of at most a second.
    tokio::time::sleep(3 * SEC).await;
    assert_eq!(h.notifier.events("hook"), ["down"]);
    assert!(h.store.rows()[0].sent_at.is_some());
    assert_eq!(h.store.outbox_calls(), (2, 1));
    let stats = engine.handle.stats();
    assert_eq!(stats.notification_failures, 0);
    engine.stop().await;
}

/// A recovery that committed, with its row, but whose reply was lost, is
/// retried by the next passing check, which finds the incident already
/// resolved and writes no second row. The engine still holds the first row
/// (no claim takes its own process's rows), so once that retry shows
/// storage answering it looks the row up and sends it: once.
#[tokio::test(start_paused = true)]
async fn a_recovery_whose_reply_was_lost_is_sent_once_from_its_row() {
    let h = Harness::new();
    down_with_a_hook(&h);
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 60)).await;
    settle().await;
    assert_eq!(h.notifier.events("hook"), ["down"]);

    h.store.with(|s| s.lose_resolve_replies = 1);
    h.probe.set(1, up());
    tokio::time::sleep(60 * SEC).await;
    // Committed, with its row, but the engine heard an error.
    let rows = h.store.rows();
    assert_eq!(rows.len(), 2);
    assert!(h.store.with(|s| !s.incidents[0].incident.is_open()));
    assert_eq!(rows[1].sent_at, None);
    assert_eq!(h.notifier.events("hook"), ["down"]);
    tokio::time::sleep(60 * SEC).await;
    assert_eq!(h.store.state(1).status, Status::Up);

    let rows = h.store.rows();
    assert_eq!(rows.len(), 2, "no second recovery row: {rows:?}");
    let incident = h.store.with(|s| s.incidents[0].id);
    assert_eq!(
        (rows[1].incident, rows[1].event),
        (Some(incident), "recovered")
    );
    // Found and sent by the engine that raised it, under its own hold.
    assert!(rows[1].sent_at.is_some());
    assert_eq!(h.notifier.events("hook"), ["down", "recovered"]);
    assert_eq!(h.store.delivery_links()[1].0, Some(rows[1].id));
    tokio::time::sleep(300 * SEC).await;
    assert_eq!(h.notifier.events("hook"), ["down", "recovered"], "once");
    engine.stop().await;
}

/// The same for a down: the retry finds the incident open and adopts it,
/// with no second row, and the engine sends the first row once.
#[tokio::test(start_paused = true)]
async fn a_down_whose_reply_was_lost_is_sent_once_from_its_row() {
    let h = Harness::new();
    down_with_a_hook(&h);
    h.store.with(|s| s.lose_open_replies = 1);
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 60)).await;
    settle().await;
    assert_eq!(h.store.rows()[0].sent_at, None);
    assert!(h.notifier.events("hook").is_empty());
    tokio::time::sleep(60 * SEC).await;
    assert_eq!(h.store.state(1).status, Status::Down);
    let rows = h.store.rows();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(rows[0].sent_at.is_some());
    assert_eq!(h.notifier.events("hook"), ["down"]);
    tokio::time::sleep(300 * SEC).await;
    assert_eq!(h.notifier.events("hook"), ["down"], "once");
    engine.stop().await;
}

/// A one-check outage whose "down" lost its reply: the next check passes,
/// which the task, still holding the state from before the outage, would
/// see as no change. The lookup before it finds the committed down, so the
/// task takes on the saved state, open incident and all, and sends the
/// down; then the passing check resolves the incident and sends the
/// recovery.
#[tokio::test(start_paused = true)]
async fn a_one_check_outage_whose_down_lost_its_reply_still_recovers() {
    let h = Harness::new();
    down_with_a_hook(&h);
    h.store.with(|s| s.lose_open_replies = 1);
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 60)).await;
    settle().await;
    assert_eq!(h.store.rows().len(), 1);
    assert!(h.notifier.events("hook").is_empty());

    h.probe.set(1, up());
    tokio::time::sleep(60 * SEC).await;
    settle().await;
    assert_eq!(h.notifier.events("hook"), ["down", "recovered"]);
    assert!(
        h.store.with(|s| !s.incidents[0].incident.is_open()),
        "the incident is resolved"
    );
    assert_eq!(h.store.state(1).status, Status::Up);
    let rows = h.store.rows();
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!((rows[0].event, rows[1].event), ("down", "recovered"));
    assert!(rows.iter().all(|row| row.sent_at.is_some()), "{rows:?}");
    tokio::time::sleep(300 * SEC).await;
    assert_eq!(
        h.notifier.events("hook"),
        ["down", "recovered"],
        "once each"
    );
    engine.stop().await;
}

/// A "down" lost its reply, and every lookup of its row fails. The task
/// goes on: the next check's pass resolves the incident, and a second
/// outage starts and ends, each result stored and each transition written.
/// Only their alerts wait, held behind the down still owed, so none goes
/// out ahead of it. Once a lookup goes through, the down goes out first,
/// then the rest, in order, each once.
#[tokio::test(start_paused = true)]
async fn failed_lookups_hold_only_the_alerts_while_results_flow() {
    let h = Harness::new();
    down_with_a_hook(&h);
    h.store.with(|s| {
        s.lose_open_replies = 1;
        s.fail_outbox_reads = u32::MAX;
    });
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 60)).await;
    settle().await;
    assert_eq!(h.store.rows().len(), 1, "committed");
    assert!(h.notifier.events("hook").is_empty());

    // The outage ends, and a second starts and ends, while lookups fail.
    for outcome in [up(), down(), up()] {
        h.probe.set(1, outcome);
        tokio::time::sleep(60 * SEC).await;
        settle().await;
    }
    // The lost write's own result went with it, as any failed write's
    // does; every one since is stored.
    assert_eq!(h.store.results(1).len(), 3, "every result stored");
    assert_eq!(h.store.state(1).status, Status::Up);
    let incidents = h.store.with(|s| s.incidents.clone());
    assert_eq!(incidents.len(), 2, "the second outage was seen");
    assert!(incidents.iter().all(|i| !i.incident.is_open()));
    let rows = h.store.rows();
    let events: Vec<_> = rows.iter().map(|row| row.event).collect();
    assert_eq!(events, ["down", "recovered", "down", "recovered"]);
    assert!(h.store.with(|s| s.outbox_reads) >= 4, "kept trying");
    assert!(h.notifier.events("hook").is_empty(), "held behind the down");

    h.store.with(|s| s.fail_outbox_reads = 0);
    tokio::time::sleep(lost_reply::RETRY_MAX + SEC).await;
    settle().await;
    assert_eq!(
        h.notifier.events("hook"),
        ["down", "recovered", "down", "recovered"]
    );
    let links: Vec<_> = h.store.delivery_links().iter().map(|l| l.0).collect();
    let ids: Vec<_> = h.store.rows().iter().map(|row| Some(row.id)).collect();
    assert_eq!(links, ids, "each row once, in order");
    assert!(h.store.rows().iter().all(|row| row.sent_at.is_some()));
    tokio::time::sleep(300 * SEC).await;
    assert_eq!(h.notifier.events("hook").len(), 4, "once each");
    engine.stop().await;
}

/// The same with lookups that hang: each is cut off, and the task goes on
/// storing results and writing transitions all the while. The alerts held
/// behind the lost down wait for `GIVE_UP`, and at most one more lookup:
/// then the lookup is given up, they go out, in order, and the down is
/// left unsent for another process to take over.
#[tokio::test(start_paused = true)]
async fn hung_lookups_are_cut_off_and_given_up_after_a_while() {
    let h = Harness::new();
    down_with_a_hook(&h);
    h.store.with(|s| {
        s.lose_open_replies = 1;
        s.hang_outbox_reads = u32::MAX;
    });
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 60)).await;
    let failed_at = Instant::now();
    settle().await;
    assert_eq!(h.store.rows().len(), 1, "committed");

    for outcome in [up(), down(), up()] {
        h.probe.set(1, outcome);
        tokio::time::sleep(60 * SEC).await;
        settle().await;
    }
    // The lost write's own result went with it, as any failed write's
    // does; every one since is stored.
    assert_eq!(h.store.results(1).len(), 3, "every result stored");
    let incidents = h.store.with(|s| s.incidents.clone());
    assert_eq!(incidents.len(), 2, "the second outage was seen");
    assert!(incidents.iter().all(|i| !i.incident.is_open()));
    assert_eq!(h.store.rows().len(), 4);
    assert!(h.notifier.events("hook").is_empty(), "held behind the down");
    let reads = h.store.with(|s| s.outbox_reads);
    assert!(reads >= 2, "each hung lookup was cut off: {reads}");

    // Still held just before the cap; given up by the end of the first
    // lookup to end after it.
    tokio::time::sleep_until(failed_at + lost_reply::GIVE_UP - SEC).await;
    assert!(h.notifier.events("hook").is_empty());
    assert_eq!(h.store.results(1).len(), 9, "results go on");
    let bound = lost_reply::GIVE_UP + lost_reply::RETRY_MAX + lost_reply::LOOKUP_TIMEOUT;
    tokio::time::sleep_until(failed_at + bound + SEC).await;
    settle().await;
    assert_eq!(
        h.notifier.events("hook"),
        ["recovered", "down", "recovered"]
    );
    let rows = h.store.rows();
    assert_eq!(rows[0].sent_at, None, "left for another process");
    assert!(
        rows[1..].iter().all(|row| row.sent_at.is_some()),
        "{rows:?}"
    );
    // No more lookups once given up.
    let reads = h.store.with(|s| s.outbox_reads);
    tokio::time::sleep(600 * SEC).await;
    assert_eq!(h.store.with(|s| s.outbox_reads), reads);
    engine.stop().await;
}

/// Without the outbox, a recovery whose reply was lost sent nothing, so
/// the retry that finds no open incident is the only one to alert.
#[tokio::test(start_paused = true)]
async fn without_a_sender_a_recovery_whose_reply_was_lost_is_sent_once() {
    let mut h = Harness::new();
    h.config.sender = None;
    down_with_a_hook(&h);
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 60)).await;
    settle().await;
    h.store.with(|s| s.lose_resolve_replies = 1);
    h.probe.set(1, up());
    tokio::time::sleep(120 * SEC).await;
    assert_eq!(h.notifier.events("hook"), ["down", "recovered"]);
    engine.stop().await;
}

/// With no incident at all, nothing is owed: no down alert went out for
/// the outage, so its recovery is not announced either.
#[tokio::test(start_paused = true)]
async fn a_recovery_with_no_incident_at_all_is_not_sent() {
    let h = Harness::new();
    h.add(http_monitor(1, 60, 1));
    h.link(1, 10, "webhook", "hook");
    h.store.with(|s| {
        s.states.insert(
            MonitorId(1),
            MonitorState {
                status: Status::Down,
                consecutive_failures: 1,
                since: Some(ts(T0)),
                outage_since: Some(ts(T0)),
                last_failure_at: Some(ts(T0)),
            },
        );
    });
    h.probe.set(1, up());
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 60)).await;
    settle().await;
    assert_eq!(h.store.state(1).status, Status::Up);
    assert!(h.store.rows().is_empty());
    assert!(h.notifier.events("hook").is_empty());
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn marking_sent_retries_a_backend_error() {
    let h = Harness::new();
    down_with_a_hook(&h);
    h.store.with(|s| s.fail_outbox_sent = 1);
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 60)).await;
    tokio::time::sleep(SEC).await;
    assert!(h.store.rows()[0].sent_at.is_some());
    assert_eq!(h.store.outbox_calls().1, 2);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_row_stays_unsent_when_its_channels_cannot_be_read() {
    let h = Harness::new();
    down_with_a_hook(&h);
    h.store.with(|s| s.fail_channels = 100);
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 60)).await;
    tokio::time::sleep(600 * SEC).await;
    assert!(h.notifier.events("hook").is_empty());
    assert_eq!(h.store.rows()[0].sent_at, None);
    assert_eq!(h.store.outbox_calls(), (0, 0));
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_row_stays_unsent_when_the_shutdown_grace_cuts_its_delivery_short() {
    let mut h = Harness::new();
    h.config.shutdown_grace = 5 * SEC;
    down_with_a_hook(&h);
    h.notifier.script(
        "hook",
        vec![Err(DeliveryError::HttpUnavailable { status: 500 }); 10],
    );
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 60)).await;
    settle().await;
    engine.stop().await;
    assert_eq!(h.notifier.sent("hook").len(), 1);
    assert_eq!(h.store.rows()[0].sent_at, None);
    assert_eq!(h.store.outbox_calls().1, 0);
}

#[tokio::test(start_paused = true)]
async fn without_a_sender_alerts_go_out_from_memory() {
    let mut h = Harness::new();
    h.config.sender = None;
    down_with_a_hook(&h);
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 60)).await;
    settle().await;
    assert!(h.store.rows().is_empty());
    assert_eq!(h.notifier.events("hook"), ["down"]);
    assert_eq!(h.store.outbox_calls(), (0, 0));
    assert_eq!(h.store.delivery_links(), [(None, None, None)]);
    engine.stop().await;
}

// ---------------------------------------------------------------------------
// Taking over what other processes left unsent (fake store, paused time)

impl FakeStore {
    /// Writes a row as another process's engine would have, raised under
    /// `epoch` at `created_at`, and returns it.
    fn seed(
        &self,
        monitor: u64,
        kind: OutboxEvent,
        created_at: Timestamp,
        owner: &str,
        epoch: Option<u64>,
    ) -> OutboxRow {
        self.with(|s| {
            let draft = NewOutbox {
                monitor_name: format!("monitor {monitor}"),
                monitor_target: "https://example.com/".into(),
                down_since: created_at,
                created_at,
                raised_epoch: epoch,
                owner: SenderId::new(owner).unwrap(),
                claim: ClaimToken::random().unwrap(),
            };
            let id = s
                .write_outbox(MonitorId(monitor), None, kind, created_at, Some(&draft))
                .unwrap();
            s.outbox[id.get() as usize - 1].clone()
        })
    }

    fn row(&self, id: OutboxId) -> OutboxRow {
        self.with(|s| s.outbox[id.get() as usize - 1].clone())
    }

    fn claim_calls(&self) -> Vec<ClaimToken> {
        self.with(|s| s.claim_calls.clone())
    }
}

fn down_event() -> OutboxEvent {
    OutboxEvent::Down {
        cause: Failure::Status { code: 503 },
    }
}

fn recovered_event(at: Timestamp) -> OutboxEvent {
    OutboxEvent::Recovered { resolved_at: at }
}

/// Saves monitor `id` as down since `at`, with its incident open.
fn open_outage(h: &Harness, id: u64, at: Timestamp) {
    h.store.with(|s| {
        let mut state = MonitorState::new();
        state.observe(&down(), at, NonZeroU32::MIN);
        s.states.insert(MonitorId(id), state);
        s.incidents.push(IncidentRecord {
            id: IncidentId(s.incidents.len() as u64 + 1),
            account: ACCOUNT,
            incident: Incident {
                monitor: MonitorId(id),
                started_at: at,
                resolved_at: None,
                cause: Failure::Status { code: 503 },
            },
        });
    });
}

/// A "down" another process raised and never sent is taken over as the
/// engine starts, before any check, so it reaches the channel ahead of
/// the "recovered" the first check raises, even while it waits out a
/// retry, and even when the claim is slow. The old holder's fence fails
/// from the claim on.
#[tokio::test(start_paused = true)]
async fn an_alert_left_unsent_goes_out_before_any_new_alert() {
    let mut h = Harness::new();
    h.config.lease_epoch = Some(2);
    let me = h.config.sender.clone().unwrap();
    h.add(http_monitor(1, 20, 1));
    h.link(1, 10, "webhook", "hook");
    open_outage(&h, 1, ts(T0 - 60_000));
    let left = h
        .store
        .seed(1, down_event(), ts(T0 - 30_000), "b:dead", Some(1));
    h.probe.set(1, up());
    h.notifier.script(
        "hook",
        vec![Err(DeliveryError::RateLimited {
            retry_after: Some(120 * SEC),
        })],
    );
    // Longer than the first check's slot is away.
    h.store.with(|s| s.slow_outbox_claim = 30 * SEC);
    let engine = h.start();
    tokio::time::sleep(29 * SEC).await;
    assert!(h.probe.calls(1).is_empty(), "no check while claiming");
    assert!(h.notifier.events("hook").is_empty());
    tokio::time::sleep(SEC + Duration::from_millis(10)).await;

    // Claimed, and its first attempt made, before any check.
    let row = h.store.row(left.id);
    assert_eq!((&row.owner, row.epoch, row.claims), (&me, Some(2), 2));
    assert_eq!(h.store.claim_calls(), std::slice::from_ref(&row.token));
    assert_eq!(h.notifier.events("hook"), ["down"]);
    let old = h
        .store
        .fence_outbox(left.id, &left.owner, &left.token, ts(T0))
        .await
        .unwrap();
    assert!(!old, "the old holder's next attempt stops");

    // The first check recovers the monitor while the down still waits.
    tokio::time::sleep(25 * SEC).await;
    assert!(!h.probe.calls(1).is_empty());
    assert_eq!(h.store.rows().len(), 2);
    assert_eq!(h.notifier.events("hook"), ["down"]);
    tokio::time::sleep(130 * SEC).await;
    assert_eq!(h.notifier.events("hook"), ["down", "down", "recovered"]);
    let rows = h.store.rows();
    assert!(rows.iter().all(|row| row.sent_at.is_some()), "{rows:?}");
    assert_eq!(h.store.delivery_links()[0], (Some(left.id), Some(2), None));
    assert_eq!(
        h.notifier.sent("hook")[0].cause,
        Some(Failure::Status { code: 503 })
    );
    assert_eq!(engine.handle.stats().alerts_expired_unsent, 0);
    engine.stop().await;
}

/// A claim leaves alone the rows of its own process, which an older engine
/// of it may still be sending, and those whose owner runs under a higher
/// epoch. It takes those of a lower epoch or of none.
#[tokio::test(start_paused = true)]
async fn a_claim_takes_neither_its_own_process_s_rows_nor_a_higher_epoch_s() {
    let mut h = Harness::new();
    h.config.lease_epoch = Some(3);
    let me = h.config.sender.clone().unwrap();
    h.add(http_monitor(1, 60, 1));
    h.link(1, 10, "webhook", "hook");
    h.probe.set(1, up());
    let at = ts(T0 - 10_000);
    let own = h.store.seed(1, down_event(), at, me.as_str(), Some(2));
    let newer = h.store.seed(1, down_event(), at, "b:newer", Some(4));
    let older = h.store.seed(1, down_event(), at, "b:older", Some(2));
    let none = h.store.seed(1, down_event(), at, "b:none", None);
    let engine = h.start();
    settle().await;

    for (row, owner) in [(&own, me.as_str()), (&newer, "b:newer")] {
        let now = h.store.row(row.id);
        assert_eq!((now.owner.as_str(), &now.token), (owner, &row.token));
        assert_eq!(now.sent_at, None);
    }
    for row in [&older, &none] {
        let now = h.store.row(row.id);
        assert_eq!((&now.owner, now.epoch), (&me, Some(3)));
        assert!(now.sent_at.is_some());
    }
    assert_eq!(h.notifier.events("hook"), ["down", "down"]);
    engine.stop().await;
}

/// An engine started by rule 5, with no epoch, takes rows of any epoch.
#[tokio::test(start_paused = true)]
async fn an_engine_without_an_epoch_takes_rows_of_any_epoch() {
    let mut h = Harness::new();
    h.config.lease_epoch = None;
    h.add(http_monitor(1, 60, 1));
    h.link(1, 10, "webhook", "hook");
    h.probe.set(1, up());
    let left = h
        .store
        .seed(1, down_event(), ts(T0 - 10_000), "a:dead", Some(9));
    let engine = h.start();
    settle().await;
    let row = h.store.row(left.id);
    assert_eq!(row.epoch, None);
    assert!(row.sent_at.is_some());
    assert_eq!(h.notifier.events("hook"), ["down"]);
    engine.stop().await;
}

/// A claim whose reply was lost had committed: only its token finds those
/// rows again, so it is retried with that token, a second later, and the
/// alert goes out once.
#[tokio::test(start_paused = true)]
async fn a_claim_whose_reply_was_lost_is_retried_with_its_token_and_sent_once() {
    let h = Harness::new();
    h.add(http_monitor(1, 60, 1));
    h.link(1, 10, "webhook", "hook");
    h.probe.set(1, up());
    let left = h
        .store
        .seed(1, down_event(), ts(T0 - 10_000), "b:dead", None);
    h.store.with(|s| s.lose_claim_replies = 1);
    let engine = h.start();
    settle().await;
    assert_eq!(h.store.claim_calls().len(), 1);
    assert!(h.notifier.events("hook").is_empty());
    tokio::time::sleep(SEC).await;
    settle().await;

    let calls = h.store.claim_calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0], calls[1], "retried with its token");
    let row = h.store.row(left.id);
    assert_eq!((&row.token, row.claims), (&calls[0], 2), "claimed once");
    assert!(row.sent_at.is_some());
    assert!(h.probe.calls(1).is_empty(), "before any check");
    tokio::time::sleep(300 * SEC).await;
    assert_eq!(h.notifier.events("hook"), ["down"]);
    // Then only the periodic claims, each with a token of its own.
    let calls = h.store.claim_calls();
    assert_eq!(calls.len(), 2 + 5, "{calls:?}");
    let tokens: HashSet<_> = calls[1..].iter().collect();
    assert_eq!(tokens.len(), 6);
    assert_eq!(h.store.row(left.id).claims, 2);
    engine.stop().await;
}

/// A claim that fails at every try at startup does not hold up the
/// checks: the engine starts, and keeps trying from the background every
/// 30 s, with the same token, until it goes through.
#[tokio::test(start_paused = true)]
async fn a_claim_that_keeps_failing_is_retried_from_the_background() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    h.link(1, 10, "webhook", "hook");
    h.probe.set(1, up());
    let left = h
        .store
        .seed(1, down_event(), ts(T0 - 10_000), "b:dead", None);
    h.store.with(|s| s.fail_claims = 5);
    let engine = h.start();
    tokio::time::sleep(3 * SEC + Duration::from_millis(10)).await;
    assert_eq!(h.store.claim_calls().len(), 4, "the first try and 3 more");
    tokio::time::sleep(25 * SEC).await;
    assert!(!h.probe.calls(1).is_empty(), "checks run meanwhile");
    assert!(h.notifier.events("hook").is_empty());

    // 30 s after the last try at startup, and 30 s after that.
    tokio::time::sleep(5 * SEC).await;
    assert_eq!(h.store.claim_calls().len(), 5);
    assert_eq!(h.store.row(left.id).owner.as_str(), "b:dead");
    tokio::time::sleep(30 * SEC).await;
    settle().await;
    let calls = h.store.claim_calls();
    assert_eq!(calls.len(), 6);
    assert!(calls.iter().all(|token| token == &calls[0]), "one claim");
    assert!(h.store.row(left.id).sent_at.is_some());
    assert_eq!(h.notifier.events("hook"), ["down"]);
    // Nothing is pending, so only the periodic claims of idle rows follow,
    // a minute apart.
    tokio::time::sleep(300 * SEC).await;
    assert_eq!(h.store.claim_calls().len(), 6 + 5);
    assert_eq!(h.store.claim_idles()[..6], [None; 6]);
    assert_eq!(h.store.claim_idles()[6..], [Some(IDLE_CLAIM); 5]);
    assert_eq!(h.notifier.events("hook"), ["down"]);
    engine.stop().await;
}

/// A claim committed, but its reply was lost, and a new lease grant
/// hands the engine over before it retries. The next engine of the same
/// process, under the new epoch, takes none of its own process's rows, and
/// storage refuses the old claim's token under the new epoch; so it first
/// retries that claim, with its token and the epoch it was made under, and
/// sends the alert, once.
#[tokio::test(start_paused = true)]
async fn a_claim_an_engine_handed_over_before_retrying_is_sent_by_the_next() {
    let mut h = Harness::new();
    h.config.lease_epoch = Some(1);
    let me = h.config.sender.clone().unwrap();
    h.add(http_monitor(1, 60, 1));
    h.link(1, 10, "webhook", "hook");
    h.probe.set(1, up());
    let left = h
        .store
        .seed(1, down_event(), ts(T0 - 10_000), "b:dead", None);
    h.store.with(|s| s.lose_claim_replies = 1);
    let old = h.start();
    settle().await;
    let first = h.store.claim_calls();
    assert_eq!(first.len(), 1);
    let row = h.store.row(left.id);
    assert_eq!((&row.owner, &row.token), (&me, &first[0]), "committed");

    // The grant arrives during the retry delay.
    old.hand_over.cancel();
    old.shutdown.cancel();
    old.task.await.unwrap().unwrap();
    assert!(h.notifier.events("hook").is_empty());

    h.config.lease_epoch = Some(2);
    let new = h.start();
    settle().await;
    let calls = h.store.claim_calls();
    assert_eq!(calls.len(), 3, "{calls:?}");
    assert_eq!(calls[1], first[0], "the old claim, retried first");
    assert_ne!(calls[2], first[0], "then a claim of its own");
    let row = h.store.row(left.id);
    assert_eq!((row.epoch, row.claims), (Some(1), 2), "claimed once");
    assert!(row.sent_at.is_some());
    assert_eq!(h.notifier.events("hook"), ["down"]);
    tokio::time::sleep(300 * SEC).await;
    assert_eq!(h.notifier.events("hook"), ["down"], "once");
    new.stop().await;
}

/// Each engine claims for its lifetime, not only at startup: a row another
/// process commits after the claims at startup found nothing, such as from
/// a check still in flight as its lease lapsed, is taken over once nobody
/// has touched it for the idle period. A row its holder keeps touching, as
/// a peer still sending does with its fence checks, is left alone.
#[tokio::test(start_paused = true)]
async fn a_row_committed_after_startup_is_taken_over_once_idle() {
    let mut h = Harness::new();
    h.config.lease_epoch = Some(2);
    let me = h.config.sender.clone().unwrap();
    h.add(http_monitor(1, 3600, 1));
    h.link(1, 10, "webhook", "hook");
    h.probe.set(1, up());
    let engine = h.start();
    settle().await;
    assert_eq!(h.store.claim_calls().len(), 1);

    // The old holder commits a down after that claim, then exits; a peer
    // keeps sending a row of its own.
    tokio::time::sleep(10 * SEC).await;
    let late = h
        .store
        .seed(1, down_event(), h.clock.now(), "a:old", Some(1));
    let busy = h.store.seed(
        1,
        recovered_event(h.clock.now()),
        h.clock.now(),
        "c:peer",
        None,
    );
    h.store
        .with(|s| s.outbox[busy.id.get() as usize - 1].claimed_at = ts(i64::MAX));

    // Not while it may still be sent by its holder.
    tokio::time::sleep(IDLE_CLAIM - 20 * SEC).await;
    assert_eq!(h.store.row(late.id).owner.as_str(), "a:old");
    assert!(h.notifier.events("hook").is_empty());

    tokio::time::sleep(IDLE_CLAIM).await;
    settle().await;
    let row = h.store.row(late.id);
    assert_eq!((&row.owner, row.epoch, row.claims), (&me, Some(2), 2));
    assert!(row.sent_at.is_some());
    assert_eq!(h.notifier.events("hook"), ["down"]);
    assert_eq!(h.store.row(busy.id).owner.as_str(), "c:peer", "left alone");
    let idles = h.store.claim_idles();
    assert_eq!(idles[0], None);
    assert!(
        idles[1..].iter().all(|idle| *idle == Some(IDLE_CLAIM)),
        "{idles:?}"
    );
    let calls = h.store.claim_calls();
    assert_eq!(calls.iter().collect::<HashSet<_>>().len(), calls.len());
    engine.stop().await;
}

/// Another process's engine commits a down after this engine's claims at
/// startup, and stops before sending it. This engine's next failed check
/// adopts the incident, without an alert, and the pass after it resolves
/// it and sends the recovery. The periodic claim that then finds the down
/// idle marks it superseded instead of sending it after its own recovery.
#[tokio::test(start_paused = true)]
async fn a_down_whose_recovery_went_first_is_superseded_not_sent() {
    let mut h = Harness::new();
    h.config.lease_epoch = Some(2);
    h.add(http_monitor(1, 60, 1));
    h.link(1, 10, "webhook", "hook");
    h.probe.set(1, up());
    let engine = h.start();
    settle().await;
    assert_eq!(h.store.claim_calls().len(), 1);

    let at = h.clock.now();
    open_outage(&h, 1, at);
    let late = h.store.seed(1, down_event(), at, "a:old", Some(1));
    h.store.with(|s| {
        let incident = s.incidents[0].id;
        s.outbox[late.id.get() as usize - 1].incident = Some(incident);
    });
    h.probe.set(1, down());
    h.sleep_past(h.first_slot(1, 60)).await;
    tokio::time::sleep(60 * SEC).await;
    assert_eq!(h.store.with(|s| s.incidents.len()), 1, "adopted");
    assert!(h.notifier.events("hook").is_empty());
    h.probe.set(1, up());
    tokio::time::sleep(60 * SEC).await;
    settle().await;
    assert_eq!(h.notifier.events("hook"), ["recovered"]);
    assert!(h.store.with(|s| !s.incidents[0].incident.is_open()));

    // The periodic claims find the down idle.
    tokio::time::sleep(IDLE_CLAIM + 2 * PERIODIC_CLAIM).await;
    settle().await;
    assert_eq!(h.notifier.events("hook"), ["recovered"], "no down after it");
    let row = h.store.row(late.id);
    assert!(row.superseded_at.is_some(), "{row:?}");
    assert!(row.sent_at.is_some(), "handled");
    assert!(h.store.claim_calls().contains(&row.token));
    assert_eq!(row.owner.as_str(), "a:old", "never taken over");
    assert!(h.store.rows().iter().all(|row| row.sent_at.is_some()));
    assert_eq!(engine.handle.stats().alerts_expired_unsent, 0);
    engine.stop().await;
}

/// A destination asks for a retry in ten minutes. The holder notes the
/// wait on the row before it sleeps, so a periodic claim by another
/// process, to which the row looks untouched for longer than the idle span,
/// leaves it alone; the holder retries when the destination allows, and
/// sends it once.
#[tokio::test(start_paused = true)]
async fn a_long_retry_after_keeps_a_periodic_claim_off_the_row() {
    let h = Harness::new();
    down_with_a_hook(&h);
    h.notifier.script(
        "hook",
        vec![Err(DeliveryError::RateLimited {
            retry_after: Some(600 * SEC),
        })],
    );
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 60)).await;
    settle().await;
    assert_eq!(h.notifier.events("hook"), ["down"]);
    assert_eq!(h.store.with(|s| s.busy_calls.clone()), [600 * SEC]);

    // Untouched for longer than the idle span, but still waiting.
    tokio::time::sleep(IDLE_CLAIM + 60 * SEC).await;
    let peer = SenderId::new("b:peer").unwrap();
    let now = h.clock.now();
    let claim = h
        .store
        .with(|s| {
            s.claim(
                &peer,
                None,
                &ClaimToken::random().unwrap(),
                now,
                Some(IDLE_CLAIM),
                OUTBOX_CLAIM_PAGE,
            )
        })
        .unwrap();
    assert!(claim.claimed.is_empty(), "took a row whose holder waits");
    assert!(!claim.more_pending);

    tokio::time::sleep(240 * SEC).await;
    settle().await;
    assert_eq!(h.notifier.events("hook"), ["down", "down"]);
    let row = &h.store.rows()[0];
    assert!(row.sent_at.is_some());
    assert_ne!(row.owner, peer);
    engine.stop().await;
}

/// A claim the process's book still holds, which storage now refuses for
/// good, as one made under an epoch it cannot store, is dropped. It never
/// keeps the next engine of the process from its own claim in the same
/// pass, nor from any later one.
#[tokio::test(start_paused = true)]
async fn a_claim_storage_refuses_for_good_does_not_block_later_claims() {
    let mut h = Harness::new();
    h.config.lease_epoch = Some(u64::MAX);
    let me = h.config.sender.clone().unwrap();
    h.add(http_monitor(1, 60, 1));
    h.link(1, 10, "webhook", "hook");
    h.probe.set(1, up());
    let left = h
        .store
        .seed(1, down_event(), ts(T0 - 10_000), "b:dead", None);
    // Every try at startup fails before storage reads the epoch.
    h.store.with(|s| s.fail_claims = CLAIM_RETRIES + 1);
    let old = h.start();
    tokio::time::sleep(CLAIM_RETRIES * CLAIM_RETRY_DELAY + SEC).await;
    let first = h.store.claim_calls();
    assert_eq!(first.len(), CLAIM_RETRIES as usize + 1);
    assert!(first.iter().all(|token| *token == first[0]), "one claim");
    old.hand_over.cancel();
    old.shutdown.cancel();
    old.task.await.unwrap().unwrap();

    h.config.lease_epoch = Some(7);
    let new = h.start();
    settle().await;
    let calls = h.store.claim_calls();
    assert_eq!(calls.len(), first.len() + 2, "{calls:?}");
    assert_eq!(calls[first.len()], first[0], "the old claim, refused");
    assert_ne!(calls[first.len() + 1], first[0], "then its own");
    let row = h.store.row(left.id);
    assert_eq!((&row.owner, row.epoch), (&me, Some(7)));
    assert!(row.sent_at.is_some());
    assert_eq!(h.notifier.events("hook"), ["down"]);

    // Dropped, so never tried again.
    tokio::time::sleep(3 * PERIODIC_CLAIM).await;
    let later = h.store.claim_calls();
    assert!(later.len() > calls.len());
    assert!(!later[calls.len()..].contains(&first[0]));
    new.stop().await;
}

/// Aborting the engine's run stops its claims too.
#[tokio::test(start_paused = true)]
async fn aborting_the_engine_stops_its_claims() {
    let h = Harness::new();
    h.add(http_monitor(1, 60, 1));
    h.probe.set(1, up());
    h.store.with(|s| s.fail_claims = u32::MAX);
    let engine = h.start();
    tokio::time::sleep(5 * SEC).await;
    assert_eq!(h.store.claim_calls().len(), 4, "the claims at startup");
    engine.task.abort();
    let _ = engine.task.await;
    tokio::time::sleep(10 * PERIODIC_CLAIM).await;
    assert_eq!(h.store.claim_calls().len(), 4, "no claims after the abort");
}

/// A full page means more may be due: the engine claims again at once,
/// with a new token, still before scheduling any check.
#[tokio::test(start_paused = true)]
async fn full_pages_are_claimed_one_after_another_before_any_check() {
    let h = Harness::new();
    // Over five monitors, as each monitor's lane holds a few hundred.
    for id in 1..=5 {
        h.add(http_monitor(id, 60, 1));
        h.probe.set(id, up());
    }
    let rows = OUTBOX_CLAIM_PAGE as usize + 1;
    for row in 0..rows {
        let monitor = row as u64 % 5 + 1;
        h.store
            .seed(monitor, down_event(), ts(T0 - 10_000), "b:dead", None);
    }
    let engine = h.start();
    settle().await;
    let calls = h.store.claim_calls();
    assert_eq!(calls.len(), 2);
    assert_ne!(calls[0], calls[1], "a new token for each claim");
    let tokens: Vec<ClaimToken> = h.store.rows().into_iter().map(|row| row.token).collect();
    assert_eq!(tokens.iter().filter(|t| *t == &calls[0]).count(), rows - 1);
    assert_eq!(tokens.iter().filter(|t| *t == &calls[1]).count(), 1);
    assert!(h.store.rows().iter().all(|row| row.sent_at.is_some()));
    assert!(h.probe.calls(1).is_empty());
    engine.stop().await;
}

/// A row held elsewhere, such as by its owner's fence check, is skipped
/// and reported pending. The engine claims again, with a new token, until
/// none is pending.
#[tokio::test(start_paused = true)]
async fn rows_held_elsewhere_are_claimed_again_while_more_are_pending() {
    let h = Harness::new();
    h.add(http_monitor(1, 60, 1));
    h.link(1, 10, "webhook", "hook");
    h.probe.set(1, up());
    let at = ts(T0 - 10_000);
    let held = h.store.seed(1, down_event(), at, "b:dead", None);
    let free = h.store.seed(1, recovered_event(at), at, "b:dead", None);
    h.store.with(|s| s.locked_rows = vec![held.id]);
    let engine = h.start();
    settle().await;
    assert_eq!(h.store.claim_calls().len(), 1);
    assert_eq!(h.store.row(held.id).owner.as_str(), "b:dead");
    assert!(h.store.row(free.id).sent_at.is_some());

    // Still held at the next claim: pending again.
    tokio::time::sleep(5 * SEC).await;
    settle().await;
    assert_eq!(h.store.claim_calls().len(), 2);
    h.store.with(|s| s.locked_rows.clear());
    tokio::time::sleep(5 * SEC).await;
    settle().await;
    let calls = h.store.claim_calls();
    assert_eq!(calls.len(), 3);
    assert!(calls[0] != calls[1] && calls[1] != calls[2]);
    assert!(h.store.row(held.id).sent_at.is_some());
    assert_eq!(h.notifier.events("hook"), ["recovered", "down"]);
    assert_eq!(h.store.claim_idles(), [None; 3], "the sweep at startup");
    tokio::time::sleep(300 * SEC).await;
    assert_eq!(
        h.store.claim_idles()[3..],
        [Some(IDLE_CLAIM); 5],
        "nothing pending: periodic claims only"
    );
    engine.stop().await;
}

/// A row left unsent past the replay window is never sent. The claim that
/// expires it counts and logs it, once.
#[tokio::test(start_paused = true)]
async fn rows_past_the_window_are_counted_once_and_never_sent() {
    let h = Harness::new();
    h.add(http_monitor(1, 60, 1));
    h.link(1, 10, "webhook", "hook");
    h.probe.set(1, up());
    let old = h
        .store
        .seed(1, down_event(), ts(T0 - 2 * 3_600_000), "b:dead", Some(1));
    let engine = h.start();
    settle().await;
    assert_eq!(engine.handle.stats().alerts_expired_unsent, 1);
    let row = h.store.row(old.id);
    assert!(row.expired_at.is_some());
    assert_eq!((row.owner.as_str(), row.sent_at), ("b:dead", None));
    tokio::time::sleep(300 * SEC).await;
    assert!(h.notifier.events("hook").is_empty());
    engine.stop().await;

    let again = h.start();
    settle().await;
    assert_eq!(again.handle.stats().alerts_expired_unsent, 0);
    again.stop().await;
}

/// An alert taken over skips the channels and subscribers the delivery
/// log shows it already reached, and goes to the rest.
#[tokio::test(start_paused = true)]
async fn a_takeover_skips_who_already_has_the_alert() {
    let h = Harness::new();
    h.add(http_monitor(1, 60, 1));
    h.link(1, 10, "webhook", "hook");
    h.link(1, 11, "webhook", "other");
    h.subscriber(1, "first@example.com", &[1]);
    h.subscriber(2, "second@example.com", &[1]);
    h.probe.set(1, up());
    let left = h
        .store
        .seed(1, down_event(), ts(T0 - 10_000), "b:dead", Some(1));
    for (channel, subscriber) in [(Some(ChannelId(10)), None), (None, Some(SubscriberId(1)))] {
        let delivery = NewDelivery {
            account: ACCOUNT,
            channel,
            incident: None,
            channel_kind: if channel.is_some() {
                "webhook"
            } else {
                "email"
            }
            .into(),
            event: "down".into(),
            at: ts(T0 - 9_000),
            ok: true,
            error_code: None,
            key: None,
            outbox: Some(left.id),
            lease_epoch: Some(1),
            subscriber,
        };
        h.store.with(|s| s.deliveries.push(delivery));
    }
    let engine = h.start();
    settle().await;
    assert!(h.notifier.events("hook").is_empty());
    assert_eq!(h.notifier.events("other"), ["down"]);
    let emails = h.notifier.emails();
    assert_eq!(emails.len(), 1);
    assert_eq!(emails[0].0, "second@example.com");
    assert!(h.store.row(left.id).sent_at.is_some());
    assert_eq!(h.store.with(|s| s.progress_reads), 1, "read once");
    engine.stop().await;
}

/// If who already has the alert cannot be read, it goes to everyone, as a
/// duplicate is better than a missed alert.
#[tokio::test(start_paused = true)]
async fn a_takeover_that_cannot_read_its_progress_sends_to_everyone() {
    let h = Harness::new();
    h.add(http_monitor(1, 60, 1));
    h.link(1, 10, "webhook", "hook");
    h.probe.set(1, up());
    let left = h
        .store
        .seed(1, down_event(), ts(T0 - 10_000), "b:dead", Some(1));
    h.store.with(|s| {
        s.deliveries.push(NewDelivery {
            account: ACCOUNT,
            channel: Some(ChannelId(10)),
            incident: None,
            channel_kind: "webhook".into(),
            event: "down".into(),
            at: ts(T0 - 9_000),
            ok: true,
            error_code: None,
            key: None,
            outbox: Some(left.id),
            lease_epoch: Some(1),
            subscriber: None,
        });
        s.fail_progress = u32::MAX;
    });
    let engine = h.start();
    tokio::time::sleep(600 * SEC).await;
    let attempts = h.config.retry.max_attempts;
    assert_eq!(h.store.with(|s| s.progress_reads), attempts);
    assert_eq!(h.notifier.events("hook"), ["down"]);
    assert!(h.store.row(left.id).sent_at.is_some());
    engine.stop().await;
}

/// An engine that writes no outbox takes nothing over.
#[tokio::test(start_paused = true)]
async fn without_a_sender_nothing_is_claimed() {
    let mut h = Harness::new();
    h.config.sender = None;
    h.add(http_monitor(1, 60, 1));
    h.link(1, 10, "webhook", "hook");
    h.probe.set(1, up());
    h.store
        .seed(1, down_event(), ts(T0 - 10_000), "b:dead", None);
    let engine = h.start();
    tokio::time::sleep(120 * SEC).await;
    assert!(h.store.claim_calls().is_empty());
    assert!(h.notifier.events("hook").is_empty());
    engine.stop().await;
}

/// A down whose reply was lost, whose row another process takes over
/// before the retry, is that process's to send: the engine that raised it
/// sends nothing.
#[tokio::test(start_paused = true)]
async fn a_lost_reply_s_row_taken_over_meanwhile_is_not_sent_here() {
    let h = Harness::new();
    down_with_a_hook(&h);
    h.store.with(|s| s.lose_open_replies = 1);
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 60)).await;
    settle().await;
    h.store.take_over(1);
    tokio::time::sleep(60 * SEC).await;
    assert!(h.store.with(|s| s.outbox_reads) >= 1, "looked up");
    assert!(h.notifier.events("hook").is_empty());
    assert_eq!(h.store.rows()[0].sent_at, None);
    engine.stop().await;
}

/// A transition whose write failed without committing leaves nothing to
/// find. The next check writes it, with a row of its own, sent once; the
/// lookup stops after a minute.
#[tokio::test(start_paused = true)]
async fn a_failed_write_that_did_not_commit_is_looked_up_briefly_and_sends_once() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    h.link(1, 10, "webhook", "hook");
    h.probe.set(1, down());
    h.store.with(|s| s.fail_open_incident = 1);
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 20)).await;
    settle().await;
    assert!(h.store.rows().is_empty());
    tokio::time::sleep(20 * SEC).await;
    assert_eq!(h.store.rows().len(), 1);
    assert_eq!(h.notifier.events("hook"), ["down"]);
    tokio::time::sleep(120 * SEC).await;
    let reads = h.store.with(|s| s.outbox_reads);
    assert!((1..=4).contains(&reads), "{reads} lookups");
    tokio::time::sleep(120 * SEC).await;
    assert_eq!(h.store.with(|s| s.outbox_reads), reads, "no more lookups");
    assert_eq!(h.notifier.events("hook"), ["down"]);
    engine.stop().await;
}

/// Outbox rows are pruned with the delivery log, but never inside the
/// replay window, however short the retention.
#[tokio::test(start_paused = true)]
async fn outbox_rows_are_pruned_but_never_inside_the_replay_window() {
    let mut h = Harness::new();
    h.config.retention.deliveries = Duration::from_secs(60);
    h.store
        .seed(1, down_event(), ts(T0 - 2 * 3_600_000), "b:dead", None);
    let kept = h
        .store
        .seed(1, down_event(), ts(T0 - 30 * 60_000), "b:dead", None);
    let engine = h.start();
    settle().await;
    let cutoff = h.store.with(|s| {
        s.pruned
            .iter()
            .find(|(what, _)| *what == "outbox")
            .map(|(_, at)| *at)
    });
    assert_eq!(cutoff, Some(ts(T0 - 3_600_000)));
    let rows = h.store.rows();
    assert_eq!(rows.len(), 1, "the expired row pruned");
    assert_eq!(rows[0].draft.created_at, kept.draft.created_at);
    engine.stop().await;
}

// ---------------------------------------------------------------------------
// Against SQLite, and Postgres when `UPTIMEFISH_TEST_POSTGRES_URL` is set,
// in real time

const POSTGRES_URL: &str = "UPTIMEFISH_TEST_POSTGRES_URL";

/// A database for one test.
struct Backend {
    name: &'static str,
    store: Arc<dyn Storage>,
    /// For Postgres: the server and the test's own schema, dropped by
    /// [`Backend::finish`].
    schema: Option<(String, String)>,
}

impl Backend {
    /// SQLite in memory, then Postgres in a fresh schema if a server is
    /// given. In CI, where one always is, a missing server fails the test.
    async fn all() -> Vec<Backend> {
        let sqlite: Arc<dyn Storage> = Arc::new(SqliteStore::open_in_memory().await.unwrap());
        let mut backends = vec![Backend {
            name: "sqlite",
            store: sqlite,
            schema: None,
        }];
        let url = std::env::var(POSTGRES_URL).ok();
        assert!(
            url.is_some() || std::env::var_os("CI").is_none(),
            "{POSTGRES_URL} must be set in CI"
        );
        if let Some(url) = url {
            static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos();
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let schema = format!("uwtest_engine_{}_{nanos}_{n}", std::process::id());
            Self::execute(&url, format!("CREATE SCHEMA {schema}")).await;
            let sep = if url.contains('?') { '&' } else { '?' };
            let scoped = format!("{url}{sep}options[search_path]={schema}");
            let store = uptimefish_storage::PostgresStore::connect(&scoped)
                .await
                .unwrap();
            backends.push(Backend {
                name: "postgres",
                store: Arc::new(store),
                schema: Some((url, schema)),
            });
        }
        backends
    }

    async fn execute(url: &str, sql: String) {
        use sqlx::Connection;
        let mut conn = sqlx::PgConnection::connect(url).await.unwrap();
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(&mut conn)
            .await
            .unwrap();
        conn.close().await.unwrap();
    }

    async fn finish(self) {
        drop(self.store);
        if let Some((url, schema)) = self.schema {
            Self::execute(&url, format!("DROP SCHEMA {schema} CASCADE")).await;
        }
    }
}

/// Waits up to ten seconds for `condition`.
async fn eventually<F, Fut>(what: &str, mut condition: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    for _ in 0..500 {
        if condition().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for {what}");
}

/// A monitor that is down at its first check, with one webhook, in the
/// default account.
struct Scene {
    store: Arc<dyn Storage>,
    account: AccountId,
    monitor: MonitorId,
    probe: Arc<FakeProbe>,
    slot: Timestamp,
}

impl Scene {
    async fn new(store: &Arc<dyn Storage>) -> Self {
        let now = SystemClock.now();
        let account = store.ensure_default_account(now).await.unwrap().id;
        let monitor = store
            .create_monitor(account, &http_monitor(0, 60, 1), None, now)
            .await
            .unwrap()
            .monitor
            .id;
        let channel = store
            .create_channel(
                account,
                &ChannelInput {
                    name: "hook".into(),
                    kind: "webhook".into(),
                    config: uptimefish_storage::ChannelConfig::new(
                        json!({"kind": "webhook", "url": "https://hook/hook"}),
                    ),
                    enabled: true,
                },
                now,
            )
            .await
            .unwrap();
        store
            .set_monitor_channels(account, monitor, &[channel.id])
            .await
            .unwrap();
        let probe = Arc::new(FakeProbe::default());
        probe.set(monitor.get(), down());
        Self {
            store: store.clone(),
            account,
            monitor,
            probe,
            slot: first_due(monitor, interval(60), now),
        }
    }

    /// An engine of the process whose alerts' sender is `sender`, under
    /// `epoch`, sending with `notifier` and retrying after `backoff`. Its
    /// clock starts just before the monitor's first slot.
    fn engine(
        &self,
        notifier: &Arc<FakeNotifier>,
        sender: &SenderId,
        epoch: Option<u64>,
        backoff: Duration,
    ) -> (Engine, EngineHandle) {
        let mut config = EngineConfig::new(LocationId(1));
        config.retry.initial_backoff = backoff;
        config.retry.max_backoff = backoff;
        config.shutdown_grace = Duration::from_millis(200);
        config.sender = Some(sender.clone());
        config.lease_epoch = epoch;
        let clock = MonotonicClock::starting_at(ts(self.slot.as_unix_millis() - 200));
        let engine = Engine::with_probe(
            config,
            self.store.clone(),
            self.probe.clone(),
            notifier.clone(),
            Arc::new(clock),
        )
        .unwrap();
        let handle = engine.handle();
        (engine, handle)
    }

    async fn rows(&self) -> Vec<uptimefish_storage::OutboxEntry> {
        self.store
            .monitor_outbox(self.monitor, Page::first(10))
            .await
            .unwrap()
    }

    async fn log(&self) -> Vec<uptimefish_storage::Delivery> {
        let mut log = self
            .store
            .deliveries(self.account, Page::first(10))
            .await
            .unwrap();
        log.sort_by_key(|d| d.id);
        log
    }
}

/// Runs `engine` until `shutdown`, or until `hand_over` and then
/// `shutdown`.
fn run(
    engine: Engine,
) -> (
    CancellationToken,
    CancellationToken,
    JoinHandle<std::result::Result<(), EngineError>>,
) {
    let (shutdown, hand_over) = (CancellationToken::new(), CancellationToken::new());
    let task = tokio::spawn(engine.run_with(shutdown.clone(), hand_over.clone()));
    (shutdown, hand_over, task)
}

/// The engine stops between committing a down transition and sending its
/// alert. The row it wrote with the transition is still owed: a restarted
/// server, a process of its own under a new epoch, claims it as its engine
/// starts and sends it once, and marks it sent. The stopped engine's hold
/// no longer passes the fence, and no later claim finds the row.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_alert_cut_off_after_its_commit_is_sent_once_by_the_next_process() {
    for backend in Backend::all().await {
        let name = backend.name;
        let scene = Scene::new(&backend.store).await;

        // The first process commits the outage and its row, then stops
        // before the webhook request goes out.
        let first_sender = SenderId::random("a").unwrap();
        let stalled = Arc::new(FakeNotifier::default());
        stalled.held.lock().unwrap().push("hook".into());
        let (first, _) = scene.engine(&stalled, &first_sender, Some(1), 100 * MS);
        let (shutdown, _, task) = run(first);
        eventually("the outbox row", || async {
            !scene.rows().await.is_empty()
        })
        .await;
        tokio::time::sleep(100 * MS).await;
        shutdown.cancel();
        task.await.unwrap().unwrap();

        let row = scene.rows().await.remove(0);
        assert!(matches!(row.event, OutboxEvent::Down { .. }), "{name}");
        assert_eq!(row.owner, first_sender, "{name}");
        assert_eq!((row.owner_epoch, row.claims), (Some(1), 1), "{name}");
        assert_eq!(row.sent_at, None, "{name}: cut off before it was sent");
        assert!(scene.log().await.is_empty(), "{name}");

        // The restarted server is a new process, under a new epoch.
        let second_sender = SenderId::random("a").unwrap();
        let notifier = Arc::new(FakeNotifier::default());
        let (second, _) = scene.engine(&notifier, &second_sender, Some(2), 100 * MS);
        let (shutdown, _, task) = run(second);
        eventually("the row marked sent", || async {
            scene.rows().await[0].sent_at.is_some()
        })
        .await;
        tokio::time::sleep(300 * MS).await;

        assert_eq!(notifier.events("hook"), ["down"], "{name}: exactly once");
        assert_eq!(
            notifier.sent("hook")[0].cause,
            Some(Failure::Status { code: 503 }),
            "{name}"
        );
        let now = scene.rows().await.remove(0);
        assert_eq!(
            (&now.owner, now.owner_epoch, now.claims),
            (&second_sender, Some(2), 2),
            "{name}"
        );
        let log = scene.log().await;
        assert_eq!(log.len(), 1, "{name}");
        assert!(log[0].ok, "{name}");
        assert_eq!(
            (log[0].outbox, log[0].lease_epoch, log[0].incident),
            (Some(row.id), Some(2), row.incident),
            "{name}"
        );
        // The first engine's hold is gone, and nothing is left to claim.
        let fenced = scene
            .store
            .fence_outbox(row.id, &first_sender, &row.claim, SystemClock.now())
            .await
            .unwrap();
        assert!(!fenced, "{name}");
        let again = scene
            .store
            .claim_outbox(
                &SenderId::random("b").unwrap(),
                Some(3),
                &ClaimToken::random().unwrap(),
                SystemClock.now(),
                OUTBOX_CLAIM_PAGE,
            )
            .await
            .unwrap();
        assert!(again.claimed.is_empty(), "{name}");
        assert!(!again.more_pending, "{name}");
        shutdown.cancel();
        task.await.unwrap().unwrap();
        backend.finish().await;
    }
}

/// Hand-back from B to A while B still retries: B raised a down whose
/// webhook keeps answering 503. B hands over, and A, under the next epoch,
/// claims the row as its engine starts and sends it. B's next retry fails
/// the fence and stops, without counting a failure.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hand_back_stops_the_old_holder_s_retries() {
    for backend in Backend::all().await {
        let name = backend.name;
        let scene = Scene::new(&backend.store).await;
        let b = SenderId::random("b").unwrap();
        let failing = Arc::new(FakeNotifier::default());
        failing.script(
            "hook",
            vec![Err(DeliveryError::HttpUnavailable { status: 503 }); 10],
        );
        let (b_engine, b_handle) = scene.engine(&failing, &b, Some(1), 1500 * MS);
        let (b_shutdown, b_hand_over, b_task) = run(b_engine);
        eventually("B's first attempt", || async {
            !failing.sent("hook").is_empty()
        })
        .await;
        b_hand_over.cancel();

        let a = SenderId::random("a").unwrap();
        let notifier = Arc::new(FakeNotifier::default());
        let (a_engine, a_handle) = scene.engine(&notifier, &a, Some(2), 100 * MS);
        let (a_shutdown, _, a_task) = run(a_engine);
        eventually("A's delivery", || async {
            scene.rows().await[0].sent_at.is_some()
        })
        .await;
        // Past B's next retry.
        tokio::time::sleep(2500 * MS).await;

        assert_eq!(notifier.events("hook"), ["down"], "{name}");
        assert_eq!(failing.events("hook"), ["down"], "{name}: B stopped");
        let row = scene.rows().await.remove(0);
        assert_eq!(
            (&row.owner, row.owner_epoch, row.claims),
            (&a, Some(2), 2),
            "{name}"
        );
        let log = scene.log().await;
        let entries: Vec<_> = log.iter().map(|d| (d.ok, d.lease_epoch)).collect();
        assert_eq!(entries, [(false, Some(1)), (true, Some(2))], "{name}");
        assert_eq!(b_handle.stats().notification_failures, 0, "{name}");
        assert_eq!(a_handle.stats().notifications_sent, 1, "{name}");
        b_shutdown.cancel();
        a_shutdown.cancel();
        b_task.await.unwrap().unwrap();
        a_task.await.unwrap().unwrap();
        backend.finish().await;
    }
}

/// A new epoch in the same process: the new engine takes nothing its own
/// process holds, so the old one, still retrying, finishes the alert.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_engine_leaves_its_own_process_s_rows_to_the_old_one() {
    for backend in Backend::all().await {
        let name = backend.name;
        let scene = Scene::new(&backend.store).await;
        let me = SenderId::random("a").unwrap();
        let notifier = Arc::new(FakeNotifier::default());
        notifier.script(
            "hook",
            vec![Err(DeliveryError::HttpUnavailable { status: 503 })],
        );
        let (old, _) = scene.engine(&notifier, &me, Some(1), 1500 * MS);
        let (old_shutdown, old_hand_over, old_task) = run(old);
        eventually("the first attempt", || async {
            !notifier.sent("hook").is_empty()
        })
        .await;
        old_hand_over.cancel();
        let (new, _) = scene.engine(&notifier, &me, Some(2), 100 * MS);
        let (new_shutdown, _, new_task) = run(new);
        eventually("the old engine's retry", || async {
            scene.rows().await[0].sent_at.is_some()
        })
        .await;
        tokio::time::sleep(300 * MS).await;

        assert_eq!(notifier.events("hook"), ["down", "down"], "{name}");
        let row = scene.rows().await.remove(0);
        assert_eq!(
            (&row.owner, row.owner_epoch, row.claims),
            (&me, Some(1), 1),
            "{name}"
        );
        let epochs: Vec<_> = scene.log().await.iter().map(|d| d.lease_epoch).collect();
        assert_eq!(epochs, [Some(1), Some(1)], "{name}");
        old_shutdown.cancel();
        new_shutdown.cancel();
        old_task.await.unwrap().unwrap();
        new_task.await.unwrap().unwrap();
        backend.finish().await;
    }
}

/// A rule-5 engine, without an epoch, takes over a stopped engine's row
/// raised under one; and an engine under a lower epoch leaves alone a row
/// whose owner runs under a higher one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn epochs_decide_who_may_take_a_row() {
    for backend in Backend::all().await {
        let name = backend.name;
        let scene = Scene::new(&backend.store).await;
        let stalled = Arc::new(FakeNotifier::default());
        stalled.held.lock().unwrap().push("hook".into());
        let (first, _) = scene.engine(&stalled, &SenderId::random("a").unwrap(), Some(5), 100 * MS);
        let (shutdown, _, task) = run(first);
        eventually("the outbox row", || async {
            !scene.rows().await.is_empty()
        })
        .await;
        tokio::time::sleep(100 * MS).await;
        shutdown.cancel();
        task.await.unwrap().unwrap();

        // A lower epoch takes nothing.
        let notifier = Arc::new(FakeNotifier::default());
        let lower = SenderId::random("b").unwrap();
        let (engine, _) = scene.engine(&notifier, &lower, Some(4), 100 * MS);
        let (shutdown, _, task) = run(engine);
        tokio::time::sleep(500 * MS).await;
        shutdown.cancel();
        task.await.unwrap().unwrap();
        assert!(notifier.events("hook").is_empty(), "{name}");
        assert_eq!(scene.rows().await[0].owner_epoch, Some(5), "{name}");

        // No epoch takes it.
        let rule_5 = SenderId::random("b").unwrap();
        let (engine, _) = scene.engine(&notifier, &rule_5, None, 100 * MS);
        let (shutdown, _, task) = run(engine);
        eventually("the row marked sent", || async {
            scene.rows().await[0].sent_at.is_some()
        })
        .await;
        shutdown.cancel();
        task.await.unwrap().unwrap();
        assert_eq!(notifier.events("hook"), ["down"], "{name}");
        let row = scene.rows().await.remove(0);
        assert_eq!((&row.owner, row.owner_epoch), (&rule_5, None), "{name}");
        backend.finish().await;
    }
}
