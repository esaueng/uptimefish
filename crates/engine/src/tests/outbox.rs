//! Alerts written to the alert outbox with their transitions and sent from
//! it: the fake store under paused time, and one restart against SQLite.

use uptimefish_storage::{
    ChannelInput, OUTBOX_CLAIM_PAGE, OutboxEvent, Page, SqliteStore, Storage,
};

use super::*;
use crate::alert::Alert;
use crate::outbox::OutboxHold;
use crate::{Engine, SystemClock};

impl FakeStore {
    fn rows(&self) -> Vec<OutboxRow> {
        self.with(|s| s.outbox.clone())
    }

    /// Takes row `id` over for another process, as its claim would.
    fn take_over(&self, id: u64) {
        self.with(|s| {
            let row = s.outbox.iter_mut().find(|r| r.id == OutboxId(id)).unwrap();
            row.owner = SenderId::new("b:other").unwrap();
            row.token = ClaimToken::new("c:other").unwrap();
        });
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

/// Regression: a recovery whose write committed, with its outbox row, but
/// whose reply was lost, is retried by the next passing check, which finds
/// the incident already resolved. Before, that wrote a second recovery
/// row, with no incident, and sent it, while the first row stayed owed to
/// a takeover: the recovery went out twice.
#[tokio::test(start_paused = true)]
async fn a_recovery_whose_reply_was_lost_is_not_raised_twice() {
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
    tokio::time::sleep(60 * SEC).await;
    assert_eq!(h.store.state(1).status, Status::Up);

    let rows = h.store.rows();
    assert_eq!(rows.len(), 2, "no second recovery row: {rows:?}");
    let incident = h.store.with(|s| s.incidents[0].id);
    assert_eq!(
        (rows[1].incident, rows[1].event),
        (Some(incident), "recovered")
    );
    // Owed to a takeover, and not sent here.
    assert_eq!(rows[1].sent_at, None);
    assert_eq!(h.notifier.events("hook"), ["down"]);
    engine.stop().await;
}

/// The same for a down: the retry finds the incident open and adopts it,
/// with no second row and no alert of its own.
#[tokio::test(start_paused = true)]
async fn a_down_whose_reply_was_lost_is_not_raised_twice() {
    let h = Harness::new();
    down_with_a_hook(&h);
    h.store.with(|s| s.lose_open_replies = 1);
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 60)).await;
    settle().await;
    tokio::time::sleep(60 * SEC).await;
    assert_eq!(h.store.state(1).status, Status::Down);
    let rows = h.store.rows();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].sent_at, None);
    assert!(h.notifier.events("hook").is_empty());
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

/// Regression: an engine with no sender, as of the release before the
/// outbox, commits a recovery and loses the reply, so it sends nothing.
/// Still counting the monitor down, it saves the outage again at the next
/// failing check, with no incident. After the upgrade, the first passing
/// check finds no incident open, and the last one, resolved during this
/// outage, has no recovery row: storage writes that row with this
/// recovery, and it is sent, once. Before, the recovery was dropped as the
/// engine's own lost reply, and no row was left for a takeover to send.
#[tokio::test(start_paused = true)]
async fn a_recovery_lost_without_the_outbox_is_sent_after_the_upgrade() {
    let mut h = Harness::new();
    let sender = h.config.sender.take();
    down_with_a_hook(&h);
    let legacy = h.start();
    h.sleep_past(h.first_slot(1, 60)).await;
    settle().await;
    assert_eq!(h.notifier.events("hook"), ["down"]);
    let incident = h.store.with(|s| s.incidents[0]);

    // The recovery commits, with no row, and its reply is lost.
    h.store.with(|s| s.lose_resolve_replies = 1);
    h.probe.set(1, up());
    tokio::time::sleep(60 * SEC).await;
    assert!(h.store.with(|s| !s.incidents[0].incident.is_open()));
    // The next check fails, and the outage is saved again, with no
    // incident open.
    h.probe.set(1, down());
    tokio::time::sleep(60 * SEC).await;
    legacy.stop().await;
    let saved = h.store.state(1);
    assert_eq!(saved.status, Status::Down);
    assert_eq!(saved.outage_since, Some(incident.incident.started_at));
    assert_eq!(h.store.with(|s| s.incidents.len()), 1);
    assert!(h.store.rows().is_empty());
    assert_eq!(h.notifier.events("hook"), ["down"]);

    // The upgrade, with a sender, and the monitor passes.
    h.config.sender = sender;
    h.probe.set(1, up());
    let upgraded = h.start();
    tokio::time::sleep(60 * SEC).await;
    assert_eq!(h.store.state(1).status, Status::Up);
    let rows = h.store.rows();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        (rows[0].incident, rows[0].event),
        (Some(incident.id), "recovered")
    );
    assert!(rows[0].sent_at.is_some());
    assert_eq!(h.notifier.events("hook"), ["down", "recovered"]);
    // Nothing more at the next checks.
    tokio::time::sleep(120 * SEC).await;
    assert_eq!(h.store.rows().len(), 1);
    assert_eq!(h.notifier.events("hook"), ["down", "recovered"]);
    upgraded.stop().await;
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
// Against SQLite, in real time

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

/// An engine over SQLite, its notifier and its config, made by a process
/// whose alerts' sender is `sender`, under `epoch`.
fn sqlite_engine(
    store: &Arc<SqliteStore>,
    probe: &Arc<FakeProbe>,
    notifier: &Arc<FakeNotifier>,
    sender: &SenderId,
    epoch: u64,
    clock: MonotonicClock,
) -> Engine {
    let mut config = EngineConfig::new(LocationId(1));
    config.retry.initial_backoff = Duration::from_millis(100);
    config.shutdown_grace = Duration::from_millis(200);
    config.sender = Some(sender.clone());
    config.lease_epoch = Some(epoch);
    let storage: Arc<dyn Storage> = store.clone();
    Engine::with_probe(
        config,
        storage,
        probe.clone(),
        notifier.clone(),
        Arc::new(clock),
    )
    .unwrap()
}

/// A monitor checked every minute, with one webhook, in the default
/// account.
async fn sqlite_monitor_with_a_hook(store: &SqliteStore) -> (AccountId, MonitorId) {
    let account = store
        .ensure_default_account(SystemClock.now())
        .await
        .unwrap()
        .id;
    let monitor = http_monitor(0, 60, 1);
    let id = store
        .create_monitor(account, &monitor, None, SystemClock.now())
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
            SystemClock.now(),
        )
        .await
        .unwrap();
    store
        .set_monitor_channels(account, id, &[channel.id])
        .await
        .unwrap();
    (account, id)
}

/// Regression, against SQLite: what an engine of the release before
/// leaves when the reply to its recovery is lost (the incident resolved,
/// with no row, and the outage saved again, as it still counts the
/// monitor down) gets its recovery from the first engine with a sender:
/// one row, for that incident, sent once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recovery_lost_before_the_upgrade_is_sent_from_a_row_of_its_own() {
    let store = Arc::new(SqliteStore::open_in_memory().await.unwrap());
    let (account, id) = sqlite_monitor_with_a_hook(&store).await;
    let start = SystemClock.now().as_unix_millis() - 10 * 60_000;
    let (opened, _) = store
        .open_incident(
            &Incident {
                monitor: id,
                started_at: ts(start),
                resolved_at: None,
                cause: Failure::Status { code: 503 },
            },
            &MonitorState {
                status: Status::Down,
                consecutive_failures: 1,
                since: Some(ts(start)),
                outage_since: Some(ts(start)),
                last_failure_at: Some(ts(start)),
            },
            None,
        )
        .await
        .unwrap();
    let resolved = start + 5 * 60_000;
    store
        .resolve_incident(
            id,
            ts(resolved),
            &MonitorState {
                status: Status::Up,
                consecutive_failures: 0,
                since: Some(ts(resolved)),
                outage_since: None,
                last_failure_at: Some(ts(start)),
            },
            None,
        )
        .await
        .unwrap();
    store
        .save_state(
            id,
            &MonitorState {
                status: Status::Down,
                consecutive_failures: 2,
                since: Some(ts(start)),
                outage_since: Some(ts(start)),
                last_failure_at: Some(ts(resolved + 60_000)),
            },
        )
        .await
        .unwrap();

    let probe = Arc::new(FakeProbe::default());
    probe.set(id.get(), up());
    let slot = first_due(id, interval(60), SystemClock.now());
    let clock = MonotonicClock::starting_at(ts(slot.as_unix_millis() - 200));
    let notifier = Arc::new(FakeNotifier::default());
    let sender = SenderId::random("a").unwrap();
    let engine = sqlite_engine(&store, &probe, &notifier, &sender, 1, clock);
    let shutdown = CancellationToken::new();
    let run = tokio::spawn(engine.run(shutdown.clone()));
    let rows = || async { store.monitor_outbox(id, Page::first(10)).await.unwrap() };
    eventually("the recovery sent", || async {
        rows()
            .await
            .first()
            .is_some_and(|row| row.sent_at.is_some())
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    shutdown.cancel();
    run.await.unwrap().unwrap();

    let rows = rows().await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].incident, Some(opened.id));
    assert_eq!(rows[0].started_at, ts(start));
    assert!(matches!(rows[0].event, OutboxEvent::Recovered { .. }));
    assert_eq!(notifier.events("hook"), ["recovered"]);
    let log = store.deliveries(account, Page::first(10)).await.unwrap();
    assert_eq!(log.len(), 1);
    assert_eq!(
        (log[0].outbox, log[0].incident),
        (Some(rows[0].id), Some(opened.id))
    );
    let states = store.account_states(account).await.unwrap();
    assert_eq!(states[0].1.status, Status::Up);
}

/// The engine stops between committing a down transition and sending its
/// alert. The row it wrote with the transition is still owed: a restarted
/// server, a process of its own, takes it over (by the claim an engine
/// makes as it starts) and sends it once per channel, and marks it sent.
/// The stopped engine's hold no longer passes the fence, and no later
/// claim finds the row.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_alert_cut_off_after_its_commit_is_sent_once_from_its_row() {
    let store = Arc::new(SqliteStore::open_in_memory().await.unwrap());
    let (account, id) = sqlite_monitor_with_a_hook(&store).await;
    let probe = Arc::new(FakeProbe::default());
    probe.set(id.get(), down());
    let slot = first_due(id, interval(60), SystemClock.now());
    let clock = || MonotonicClock::starting_at(ts(slot.as_unix_millis() - 200));

    // The first process commits the outage and its row, then stops before
    // the webhook request goes out.
    let first_sender = SenderId::random("a").unwrap();
    let stalled = Arc::new(FakeNotifier::default());
    stalled.held.lock().unwrap().push("hook".into());
    let first = sqlite_engine(&store, &probe, &stalled, &first_sender, 1, clock());
    let shutdown = CancellationToken::new();
    let run = tokio::spawn(first.run(shutdown.clone()));
    let rows = || async { store.monitor_outbox(id, Page::first(10)).await.unwrap() };
    eventually("the outbox row", || async { !rows().await.is_empty() }).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    shutdown.cancel();
    run.await.unwrap().unwrap();

    let row = rows().await.remove(0);
    assert!(matches!(row.event, OutboxEvent::Down { .. }));
    assert_eq!(row.owner, first_sender);
    assert_eq!((row.owner_epoch, row.claims), (Some(1), 1));
    assert_eq!(row.sent_at, None, "cut off before it was sent");
    let incidents = store
        .monitor_incidents(account, id, Page::first(10))
        .await
        .unwrap();
    assert_eq!(row.incident, Some(incidents[0].id));
    assert!(stalled.sent("hook").is_empty());
    assert!(
        store
            .deliveries(account, Page::first(10))
            .await
            .unwrap()
            .is_empty()
    );

    // The restarted server is a new process, under a new epoch.
    let second_sender = SenderId::random("a").unwrap();
    let notifier = Arc::new(FakeNotifier::default());
    let second = sqlite_engine(&store, &probe, &notifier, &second_sender, 2, clock());
    let token = ClaimToken::random().unwrap();
    let claim = store
        .claim_outbox(
            &second_sender,
            Some(2),
            &token,
            SystemClock.now(),
            OUTBOX_CLAIM_PAGE,
        )
        .await
        .unwrap();
    assert_eq!(claim.claimed.len(), 1);
    let claimed = &claim.claimed[0];
    let hold = OutboxHold {
        id: claimed.id,
        owner: second_sender.clone(),
        token: token.clone(),
    };
    second
        .shared()
        .alerts
        .dispatch(Alert::from_outbox(claimed, hold));
    eventually("the row marked sent", || async {
        rows().await[0].sent_at.is_some()
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;

    assert_eq!(notifier.events("hook"), ["down"], "sent exactly once");
    assert_eq!(
        notifier.sent("hook")[0].cause,
        Some(Failure::Status { code: 503 })
    );
    let log = store.deliveries(account, Page::first(10)).await.unwrap();
    assert_eq!(log.len(), 1);
    assert!(log[0].ok);
    assert_eq!(
        (log[0].outbox, log[0].lease_epoch, log[0].incident),
        (Some(row.id), Some(2), row.incident)
    );
    // The first engine's hold is gone, and nothing is left to claim.
    assert!(
        !store
            .fence_outbox(row.id, &first_sender, &row.claim, SystemClock.now())
            .await
            .unwrap()
    );
    let again = store
        .claim_outbox(
            &SenderId::random("b").unwrap(),
            Some(3),
            &ClaimToken::random().unwrap(),
            SystemClock.now(),
            OUTBOX_CLAIM_PAGE,
        )
        .await
        .unwrap();
    assert!(again.claimed.is_empty());
    assert!(!again.more_pending);
}
