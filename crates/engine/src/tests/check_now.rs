//! Checks on request: [`EngineHandle::check_now`].

use super::*;
use crate::handle::{CheckRequest, Command};

/// An id whose first slot, at `interval_secs`, is at least `away` after the
/// start, so a test can act before the schedule does.
fn id_due_after(h: &Harness, interval_secs: u32, away: Duration) -> u64 {
    (1..)
        .find(|&id| h.first_slot(id, interval_secs) >= ts(T0).saturating_add(away))
        .unwrap()
}

#[tokio::test(start_paused = true)]
async fn a_requested_check_runs_at_once_and_reports_its_stored_result() {
    let h = Harness::new();
    let id = id_due_after(&h, 600, 60 * SEC);
    h.add(http_monitor(id, 600, 1));
    *h.probe.delay.lock().unwrap() = 2 * SEC;
    let engine = h.start();
    settle().await;
    let asked = h.clock.now();

    let result = tokio::spawn(engine.handle.check_now(MonitorId(id)));
    settle().await;
    assert_eq!(engine.handle.stats().checks_in_flight, 1);
    let result = result.await.unwrap().expect("the check ran");
    assert_eq!(result.outcome, up());
    assert_eq!(result.monitor, MonitorId(id));
    let delay = result.started_at.duration_since(asked).unwrap();
    assert!(delay <= Duration::from_millis(10), "{delay:?}");
    // By the time it is reported it has been through the pipeline.
    assert_eq!(h.store.results(id), [result]);
    assert_eq!(h.store.state(id).status, Status::Up);
    let stats = engine.handle.stats();
    assert_eq!(
        (
            stats.checks_in_flight,
            stats.checks_completed,
            stats.check_results_stored,
            stats.skipped_slots,
            stats.monitors_scheduled,
        ),
        (0, 1, 1, 0, 1)
    );
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn requests_waiting_together_share_one_check() {
    let h = Harness::new();
    let id = id_due_after(&h, 600, 60 * SEC);
    h.add(http_monitor(id, 600, 1));
    *h.probe.delay.lock().unwrap() = 5 * SEC;
    let engine = h.start();
    settle().await;

    let check = || engine.handle.check_now(MonitorId(id));
    let (first, second) = tokio::join!(check(), check());
    assert_eq!(h.probe.calls(id).len(), 1);
    assert!(first.is_some());
    assert_eq!(first, second);

    // Two asked for while a check runs, at different times, share the one
    // that follows it.
    let running = tokio::spawn(check());
    tokio::time::sleep(SEC).await;
    let third = tokio::spawn(check());
    tokio::time::sleep(SEC).await;
    let asked = h.clock.now();
    let fourth = check().await.unwrap();
    assert_eq!(h.probe.calls(id).len(), 3);
    assert_eq!(third.await.unwrap().unwrap(), fourth);
    assert!(fourth.started_at >= asked, "a check begun after both asked");
    let running = running.await.unwrap().unwrap();
    assert!(running.started_at < asked);
    // One after the other, never at once.
    assert!(
        fourth
            .started_at
            .duration_since(running.started_at)
            .unwrap()
            >= 5 * SEC
    );
    assert_eq!(engine.handle.stats().checks_completed, 3);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn requested_checks_leave_the_schedule_and_the_ledger_alone() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    *h.probe.delay.lock().unwrap() = SEC;
    let engine = h.start();
    let first = h.first_slot(1, 20);
    let mut requested = Vec::new();
    // Each in the middle between two slots.
    h.sleep_past(first.saturating_add(10 * SEC)).await;
    while h.clock.now() < first.saturating_add(crate::SETTLE + WINDOW + 30 * SEC) {
        requested.push(
            engine
                .handle
                .check_now(MonitorId(1))
                .await
                .unwrap()
                .started_at,
        );
        tokio::time::sleep(39 * SEC).await;
    }
    assert!(requested.len() >= 10);

    let calls = h.probe.calls(1);
    let scheduled: Vec<Timestamp> = calls
        .iter()
        .copied()
        .filter(|at| !requested.contains(at))
        .collect();
    assert_eq!(scheduled.len() + requested.len(), calls.len());
    for (n, at) in scheduled.iter().enumerate() {
        let slot = first.saturating_add(u32::try_from(n).unwrap() * 20 * SEC);
        assert!(
            *at >= slot && *at < slot.saturating_add(SEC),
            "slot {n} at {at:?}"
        );
    }
    let now = figures(&engine);
    assert_eq!(now.span, WINDOW);
    assert_eq!((now.expected, now.stored), (15, 15));
    assert_near(now.booked_per_minute, 3.0, 1e-9);
    let stats = engine.handle.stats();
    assert_eq!(stats.skipped_slots, 0);
    assert_eq!(stats.check_results_stored as usize, calls.len());
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_slot_that_falls_due_during_a_requested_check_runs_right_after_it() {
    let h = Harness::new();
    let id = id_due_after(&h, 60, 20 * SEC);
    h.add(http_monitor(id, 60, 1));
    *h.probe.delay.lock().unwrap() = 10 * SEC;
    let engine = h.start();
    let slot = h.first_slot(id, 60);
    let ask_at = ts(slot.as_unix_millis() - 5_000);
    h.sleep_past(ask_at).await;
    let requested = tokio::spawn(engine.handle.check_now(MonitorId(id)));
    h.sleep_past(slot).await;
    // Asked for with the slot already due: the slot's own check answers it.
    let second = engine.handle.check_now(MonitorId(id)).await.unwrap();
    let requested = requested.await.unwrap().unwrap();
    let calls = h.probe.calls(id);
    assert_eq!(calls, [requested.started_at, second.started_at]);
    assert!(calls[0] < slot);
    let gap = calls[1].duration_since(calls[0]).unwrap();
    assert!(gap >= 10 * SEC && gap < 11 * SEC, "{gap:?}");

    // The next slot keeps its place, and both count once.
    h.sleep_past(slot.saturating_add(60 * SEC)).await;
    assert_eq!(h.probe.calls(id)[2..], [slot.saturating_add(60 * SEC)]);
    h.sleep_past(slot.saturating_add(60 * SEC + crate::SETTLE + 10 * SEC))
        .await;
    let now = figures(&engine);
    assert_eq!((now.expected, now.stored), (2, 2));
    assert_eq!(engine.handle.stats().skipped_slots, 0);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn monitors_this_engine_does_not_check_give_none_and_stay_unscheduled() {
    let mut h = Harness::new();
    h.config.suspend.heartbeats = true;
    h.probe.no_dns.store(true, Ordering::Relaxed);
    let paused = |id| Monitor {
        paused: true,
        ..http_monitor(id, 20, 1)
    };
    h.add(paused(1)); // Paused at the start: it has no task.
    h.add(http_monitor(2, 600, 1)); // Paused below: its task holds it.
    h.add(heartbeat_monitor(3, 3600, SEC, 1)); // Suspended.
    h.add_on_agent(http_monitor(4, 20, 1), AGENT);
    h.add(Monitor {
        check: Check::Dns(uptimefish_core::DnsCheck {
            name: "example.com".into(),
            record_type: uptimefish_core::DnsRecordType::A,
            expected_values: vec![],
        }),
        ..http_monitor(5, 20, 1)
    });
    let engine = h.start();
    settle().await;
    h.store.edit(2, |m| m.paused = true);
    engine.handle.monitor_changed(MonitorId(2));
    // Reported while paused: it has a task, which did not find it active.
    engine.handle.monitor_changed(MonitorId(1));
    settle().await;
    assert_eq!(engine.handle.stats().monitors_scheduled, 0);

    for id in [1, 2, 3, 4, 5, 99] {
        assert_eq!(engine.handle.check_now(MonitorId(id)).await, None, "{id}");
    }
    tokio::time::sleep(100 * SEC).await;
    for id in 1..=5 {
        assert!(h.probe.calls(id).is_empty(), "{id}");
        assert!(h.store.results(id).is_empty(), "{id}");
    }
    let stats = engine.handle.stats();
    assert_eq!((stats.monitors_scheduled, stats.checks_completed), (0, 0));
    let handle = engine.handle.clone();
    engine.stop().await;
    assert_eq!(handle.check_now(MonitorId(2)).await, None, "stopped");
}

#[tokio::test(start_paused = true)]
async fn a_request_for_a_heartbeat_neither_checks_it_nor_moves_its_deadline() {
    let h = Harness::new();
    h.add(heartbeat_monitor(1, 60, Duration::ZERO, 1));
    let engine = h.start();
    tokio::time::sleep(30 * SEC).await;
    assert_eq!(engine.handle.check_now(MonitorId(1)).await, None);
    assert!(h.store.results(1).is_empty());
    h.sleep_past(ts(T0 + 60_000)).await;
    assert_eq!(h.store.incidents()[0].started_at, ts(T0 + 60_000));
    assert!(h.probe.calls(1).is_empty());
    engine.stop().await;
}

/// A request starts no task, whether the monitor has none or its task has
/// ended, and does not keep one alive.
#[tokio::test(start_paused = true)]
async fn a_request_starts_no_task_and_keeps_none_alive() {
    let mut h = Harness::new();
    h.config.suspend.heartbeats = true;
    h.add(http_monitor(1, 600, 1));
    let engine = Engine::with_store(
        h.config.clone(),
        h.store.clone(),
        h.probe.clone(),
        h.notifier.clone(),
        h.clock.clone(),
    )
    .unwrap();
    let mut tasks = Tasks::new(
        engine.shared(),
        CancellationToken::new(),
        CancellationToken::new(),
    );
    let id = MonitorId(1);
    let ask = |tasks: &mut Tasks| {
        let (request, result) = CheckRequest::new();
        tasks.route(Command::CheckNow(id, request));
        result
    };
    // Active in storage, but this engine has no task for it.
    assert!(ask(&mut tasks).await.is_err());
    assert!(tasks.set.is_empty());

    // Suspended with a request on its heels: the task still ends.
    tasks.spawn(id, None);
    settle().await;
    h.store
        .edit(1, |m| m.check = heartbeat_monitor(1, 60, SEC, 1).check);
    tasks.route(Command::Changed(id));
    assert!(ask(&mut tasks).await.is_err());
    settle().await;
    assert!(!tasks.has_task(id));
    // Ended, not yet reaped.
    assert!(ask(&mut tasks).await.is_err());
    assert_eq!(tasks.set.len(), 1);
    let joined = tasks.set.join_next_with_id().await.unwrap();
    tasks.reap(joined);
    assert!(tasks.set.is_empty());
    assert!(h.probe.calls(1).is_empty());
}

#[tokio::test(start_paused = true)]
async fn requested_checks_open_and_resolve_an_incident_and_alert() {
    let h = Harness::new();
    let id = id_due_after(&h, 600, 60 * SEC);
    h.add(http_monitor(id, 600, 1));
    h.link(id, 10, "webhook", "hook");
    let engine = h.start();
    settle().await;
    engine.handle.check_now(MonitorId(id)).await.unwrap();

    h.probe.set(id, down());
    let failed = engine.handle.check_now(MonitorId(id)).await.unwrap();
    assert_eq!(failed.outcome, down());
    // Open by the time the result is known.
    let incidents = h.store.incidents();
    assert_eq!(incidents.len(), 1);
    assert_eq!(incidents[0].started_at, failed.started_at);
    assert_eq!(h.store.results(id).last(), Some(&failed));

    h.probe.set(id, up());
    let third = engine.handle.check_now(MonitorId(id)).await.unwrap();
    assert_eq!(h.store.incidents()[0].resolved_at, Some(third.started_at));
    settle().await;
    assert_eq!(h.notifier.events("hook"), ["down", "recovered"]);
    engine.stop().await;
}

/// A harness whose only permit monitor 1 holds from its first slot for
/// 100 s, and monitor `id`, due later than that, to ask for.
async fn starved() -> (Harness, Running, u64) {
    let mut h = Harness::new();
    h.config.max_concurrent_checks = 1;
    h.add(http_monitor(1, 120, 1));
    h.probe
        .delays
        .lock()
        .unwrap()
        .insert(MonitorId(1), 100 * SEC);
    let id = id_due_after(&h, 3600, 600 * SEC);
    h.add(http_monitor(id, 3600, 1));
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 120)).await;
    assert_eq!(engine.handle.stats().checks_in_flight, 1);
    (h, engine, id)
}

#[tokio::test(start_paused = true)]
async fn a_pause_reaches_a_requested_check_waiting_for_a_permit() {
    let (h, engine, id) = starved().await;
    let requested = tokio::spawn(engine.handle.check_now(MonitorId(id)));
    tokio::time::sleep(5 * SEC).await;
    assert!(!requested.is_finished());
    h.store.edit(id, |m| m.paused = true);
    engine.handle.monitor_changed(MonitorId(id));
    settle().await;
    assert!(requested.is_finished(), "answered without waiting on");
    assert_eq!(requested.await.unwrap(), None);
    assert_eq!(h.store.state(id).status, Status::Paused);
    tokio::time::sleep(200 * SEC).await;
    assert!(h.probe.calls(id).is_empty());
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn an_edit_while_waiting_for_a_permit_loses_no_request() {
    let (h, engine, id) = starved().await;
    let first = tokio::spawn(engine.handle.check_now(MonitorId(id)));
    tokio::time::sleep(5 * SEC).await;
    h.store.edit(id, |m| m.failure_threshold = NonZeroU32::MIN);
    engine.handle.monitor_changed(MonitorId(id));
    tokio::time::sleep(5 * SEC).await;
    let second = tokio::spawn(engine.handle.check_now(MonitorId(id)));
    settle().await;
    assert!(h.probe.calls(id).is_empty());

    let first = first.await.unwrap().expect("run once a permit was free");
    assert_eq!(second.await.unwrap(), Some(first));
    assert_eq!(h.probe.calls(id).len(), 1);
    engine.stop().await;
}

/// Requests that keep coming do not send a check back to the end of the
/// queue for permits.
#[tokio::test(start_paused = true)]
async fn requests_keep_a_waiting_check_its_place_in_the_queue() {
    let (h, engine, id) = starved().await;
    let other = (id + 1..)
        .find(|&other| h.first_slot(other, 3600) >= ts(T0 + 600_000))
        .unwrap();
    h.add(http_monitor(other, 3600, 1));
    engine.handle.monitor_changed(MonitorId(other));
    settle().await;
    let mut requests = vec![tokio::spawn(engine.handle.check_now(MonitorId(id)))];
    settle().await;
    let behind = tokio::spawn(engine.handle.check_now(MonitorId(other)));
    for _ in 0..5 {
        settle().await;
        requests.push(tokio::spawn(engine.handle.check_now(MonitorId(id))));
    }
    behind.await.unwrap().unwrap();
    let calls = h.probe.calls.lock().unwrap().clone();
    let order: Vec<u64> = calls.iter().skip(1).map(|(m, _)| m.get()).collect();
    assert_eq!(order, [id, other]);
    for request in requests {
        assert!(request.await.unwrap().is_some());
    }
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn dropping_the_future_neither_cancels_the_check_nor_breaks_the_task() {
    let h = Harness::new();
    let id = id_due_after(&h, 600, 60 * SEC);
    h.add(http_monitor(id, 600, 1));
    *h.probe.delay.lock().unwrap() = 2 * SEC;
    let engine = h.start();
    // Before it is first polled, and while the check runs.
    drop(engine.handle.check_now(MonitorId(id)));
    tokio::time::sleep(3 * SEC).await;
    assert_eq!(h.store.results(id).len(), 1);
    let waiting = tokio::spawn(engine.handle.check_now(MonitorId(id)));
    tokio::time::sleep(SEC).await;
    waiting.abort();
    tokio::time::sleep(2 * SEC).await;
    assert_eq!(h.store.results(id).len(), 2);
    // One still waiting is answered though another gave up.
    drop(engine.handle.check_now(MonitorId(id)));
    assert!(engine.handle.check_now(MonitorId(id)).await.is_some());
    assert_eq!(h.store.results(id).len(), 3);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_change_during_a_requested_check_is_handled_as_during_any() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Change {
        Pause,
        Switch,
        Remove,
        Gone,
    }
    for change in [Change::Pause, Change::Switch, Change::Remove, Change::Gone] {
        let mut h = Harness::new();
        h.config.monitor_resync = SEC;
        let id = id_due_after(&h, 600, 60 * SEC);
        h.add(http_monitor(id, 600, 1));
        h.link(id, 10, "webhook", "hook");
        h.probe.set(id, down());
        *h.probe.delay.lock().unwrap() = 5 * SEC;
        let engine = h.start();
        settle().await;
        let running = tokio::spawn(engine.handle.check_now(MonitorId(id)));
        settle().await;
        let after = tokio::spawn(engine.handle.check_now(MonitorId(id)));
        match change {
            Change::Pause => h.store.edit(id, |m| m.paused = true),
            Change::Switch => h.store.edit(id, |m| {
                m.check = Check::Heartbeat(HeartbeatCheck {
                    grace: Duration::ZERO,
                });
            }),
            Change::Remove | Change::Gone => {
                h.store.with(|s| s.monitors.remove(&MonitorId(id)));
            }
        }
        match change {
            Change::Remove => engine.handle.monitor_removed(MonitorId(id)),
            // Left for the reconcile to find.
            Change::Gone => {}
            _ => engine.handle.monitor_changed(MonitorId(id)),
        }
        let running = running.await.unwrap();
        assert_eq!(after.await.unwrap(), None, "{change:?}: nothing to check");
        settle().await;
        assert_eq!(h.probe.calls(id).len(), 1, "{change:?}");
        assert!(h.store.incidents().is_empty(), "{change:?}");
        assert!(h.notifier.events("hook").is_empty(), "{change:?}");
        if matches!(change, Change::Remove | Change::Gone) {
            assert_eq!(running, None, "{change:?}: no result to keep");
            assert_eq!(engine.handle.stats().monitors_scheduled, 0);
        } else {
            assert_eq!(h.store.results(id), [running.unwrap()], "{change:?}");
        }
        engine.stop().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_refused_check_gives_none_and_skips_no_slot() {
    use std::sync::atomic::AtomicBool;
    struct Refusing(AtomicBool);
    #[async_trait]
    impl crate::LimitsSource for Refusing {
        async fn limits(&self, _: AccountId) -> Limits {
            Limits::UNLIMITED
        }
        fn admit_check(&self, _: &Check) -> bool {
            !self.0.load(Ordering::Relaxed)
        }
    }
    let refusing = Arc::new(Refusing(AtomicBool::new(true)));
    let mut h = Harness::new();
    h.config.limits = refusing.clone();
    let id = id_due_after(&h, 60, 20 * SEC);
    h.add(http_monitor(id, 60, 1));
    let engine = h.start();
    settle().await;
    assert_eq!(engine.handle.check_now(MonitorId(id)).await, None);
    assert!(h.probe.calls(id).is_empty());
    assert_eq!(engine.handle.stats().skipped_slots, 0);
    refusing.0.store(false, Ordering::Relaxed);
    assert!(engine.handle.check_now(MonitorId(id)).await.is_some());

    // The slot was still booked, and still owed.
    let slot = h.first_slot(id, 60);
    h.sleep_past(slot).await;
    assert_eq!(h.probe.calls(id).last(), Some(&slot));
    h.sleep_past(slot.saturating_add(crate::SETTLE + 10 * SEC))
        .await;
    let now = figures(&engine);
    assert_eq!((now.expected, now.stored), (1, 1));
    engine.stop().await;
}

/// While a reload that failed waits to be retried, the settings held may be
/// stale, so a request waits for it too.
#[tokio::test(start_paused = true)]
async fn a_request_waits_for_settings_that_could_not_be_read() {
    for paused in [true, false] {
        let h = Harness::new();
        let id = id_due_after(&h, 600, 120 * SEC);
        h.add(http_monitor(id, 600, 1));
        let engine = h.start();
        settle().await;
        h.store.with(|s| s.fail_monitor = 1);
        h.store.edit(id, |m| m.paused = paused);
        engine.handle.monitor_changed(MonitorId(id));
        let asked = h.clock.now();
        let requested = tokio::spawn(engine.handle.check_now(MonitorId(id)));
        tokio::time::sleep(20 * SEC).await;
        assert!(!requested.is_finished());
        assert!(h.probe.calls(id).is_empty());
        let result = requested.await.unwrap();
        assert!(h.clock.now().duration_since(asked).unwrap() < 31 * SEC);
        assert_eq!(result.is_none(), paused);
        assert_eq!(h.probe.calls(id).len(), usize::from(!paused));
        engine.stop().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_stop_finishes_a_requested_check_under_way_and_starts_none() {
    for hand_over in [false, true] {
        // Under way: it goes through the pipeline and is reported.
        let h = Harness::new();
        let id = id_due_after(&h, 600, 60 * SEC);
        h.add(http_monitor(id, 600, 1));
        h.probe.set(id, down());
        *h.probe.delay.lock().unwrap() = 5 * SEC;
        let engine = h.start();
        settle().await;
        let running = tokio::spawn(engine.handle.check_now(MonitorId(id)));
        settle().await;
        let after = tokio::spawn(engine.handle.check_now(MonitorId(id)));
        settle().await;
        if hand_over {
            engine.hand_over.cancel();
        } else {
            engine.shutdown.cancel();
        }
        settle().await;
        let handle = engine.handle.clone();
        assert_eq!(handle.check_now(MonitorId(id)).await, None);
        engine.stop().await;
        assert_eq!(running.await.unwrap().unwrap().outcome, down());
        assert_eq!(h.store.incidents().len(), 1);
        assert_eq!(after.await.unwrap(), None);
        assert_eq!(h.probe.calls(id).len(), 1);

        // Waiting for a permit: it is not started.
        let (h, engine, id) = starved().await;
        let waiting = tokio::spawn(engine.handle.check_now(MonitorId(id)));
        settle().await;
        if hand_over {
            engine.hand_over.cancel();
        } else {
            engine.shutdown.cancel();
        }
        settle().await;
        assert!(waiting.is_finished());
        assert_eq!(waiting.await.unwrap(), None);
        assert!(h.probe.calls(id).is_empty());
        engine.stop().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_requested_check_in_maintenance_is_stored_as_such() {
    let h = Harness::new();
    let id = id_due_after(&h, 600, 60 * SEC);
    h.add(http_monitor(id, 600, 1));
    h.window(1, ts(T0), ts(T0 + 3_600_000), &[id]);
    h.probe.set(id, down());
    let engine = h.start();
    settle().await;
    let result = engine.handle.check_now(MonitorId(id)).await.unwrap();
    assert_eq!(h.store.with(|s| s.maintenance_results.clone()), [result]);
    assert!(h.store.results(id).is_empty());
    assert!(h.store.incidents().is_empty());
    assert_eq!(h.store.state(id).status, Status::Pending);
    assert_eq!(engine.handle.stats().check_results_stored, 1);
    engine.stop().await;
}

/// A check during maintenance counts for nothing, so the first after it is
/// not one too many.
#[tokio::test(start_paused = true)]
async fn a_check_in_maintenance_does_not_make_the_next_extra() {
    let h = Harness::new();
    let id = id_due_after(&h, 3600, 600 * SEC);
    h.add(http_monitor(id, 3600, 1));
    h.window(1, ts(T0), ts(T0 + 60_000), &[id]);
    let engine = h.start();
    settle().await;
    engine.handle.check_now(MonitorId(id)).await.unwrap();
    h.sleep_past(ts(T0 + 120_000)).await;
    engine.handle.check_now(MonitorId(id)).await.unwrap();
    assert_eq!(h.store.with(|s| s.maintenance_results.len()), 1);
    assert!(h.store.with(|s| s.extra_results.is_empty()));
    assert_eq!(h.store.results(id).len(), 1);
    engine.stop().await;
}

/// The check did run, so its result is reported though storage lost it.
#[tokio::test(start_paused = true)]
async fn a_result_storage_refused_is_still_reported() {
    let h = Harness::new();
    let id = id_due_after(&h, 600, 60 * SEC);
    h.add(http_monitor(id, 600, 1));
    let engine = h.start();
    settle().await;
    h.store.with(|s| s.fail_record = 1);
    assert!(engine.handle.check_now(MonitorId(id)).await.is_some());
    assert!(h.store.results(id).is_empty());
    assert_eq!(engine.handle.stats().check_results_stored, 0);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_check_that_panics_gives_none_and_the_next_request_works() {
    let h = Harness::new();
    let id = id_due_after(&h, 600, 60 * SEC);
    h.add(http_monitor(id, 600, 1));
    h.probe.panics.lock().unwrap().push(MonitorId(id));
    let engine = h.start();
    settle().await;
    assert_eq!(engine.handle.check_now(MonitorId(id)).await, None);
    h.probe.panics.lock().unwrap().clear();
    settle().await;
    assert!(engine.handle.check_now(MonitorId(id)).await.is_some());
    assert_eq!(engine.handle.stats().checks_in_flight, 0);
    engine.stop().await;
}

#[tokio::test(start_paused = true)]
async fn nothing_is_checked_on_request_once_the_clock_was_interrupted() {
    let h = Harness::new();
    let id = id_due_after(&h, 600, 60 * SEC);
    h.add(http_monitor(id, 600, 1));
    let engine = h.start();
    settle().await;
    h.clock.interrupted.store(true, Ordering::SeqCst);
    assert_eq!(engine.handle.check_now(MonitorId(id)).await, None);
    assert!(h.probe.calls(id).is_empty());
    engine.stop().await;
}

/// Asked for right after its creation is reported, before its task has
/// loaded it.
#[tokio::test(start_paused = true)]
async fn a_monitor_just_created_can_be_checked() {
    let h = Harness::new();
    let engine = h.start();
    settle().await;
    let id = id_due_after(&h, 600, 60 * SEC);
    h.add(http_monitor(id, 600, 1));
    engine.handle.monitor_changed(MonitorId(id));
    assert!(engine.handle.check_now(MonitorId(id)).await.is_some());
    engine.stop().await;
}

/// A check asked for just before a slot, of a target so slow that the two
/// checks take longer than the interval, costs no slot: without the request
/// none would have been skipped.
#[tokio::test(start_paused = true)]
async fn a_slow_requested_check_costs_no_slot() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    h.probe.set(1, down());
    *h.probe.delay.lock().unwrap() = 15 * SEC;
    let engine = h.start();
    let first = h.first_slot(1, 20);
    let slot = |n: u32| first.saturating_add(n * 20 * SEC);
    h.sleep_past(slot(0).saturating_add(19 * SEC)).await;
    let requested = engine.handle.check_now(MonitorId(1)).await.unwrap();
    assert!(requested.started_at < slot(1));
    // Asked for while the schedule catches up, it is met by a slot's check,
    // so requests cannot hold the schedule back for good.
    for n in 1..5 {
        h.sleep_past(slot(n).saturating_add(16 * SEC)).await;
        assert!(engine.handle.check_now(MonitorId(1)).await.is_some());
    }
    h.sleep_past(slot(12)).await;
    assert_eq!(engine.handle.stats().skipped_slots, 0);
    h.sleep_past(slot(12).saturating_add(crate::SETTLE + 10 * SEC))
        .await;
    let now = figures(&engine);
    assert_eq!(now.stored, now.expected, "{now:?}");
    engine.stop().await;
}

/// The threshold rides out a short blip, however often and whenever someone
/// asks. Only scheduled checks reach it.
#[tokio::test(start_paused = true)]
async fn asking_again_and_again_does_not_reach_the_threshold() {
    let h = Harness::new();
    let id = id_due_after(&h, 600, 60 * SEC);
    h.add(http_monitor(id, 600, 3));
    h.probe.set(id, down());
    let engine = h.start();
    settle().await;
    for _ in 0..5 {
        engine.handle.check_now(MonitorId(id)).await.unwrap();
        tokio::time::sleep(SEC).await;
    }
    assert_eq!(h.store.state(id).consecutive_failures, 0);
    assert_eq!(h.store.results(id).len(), 5, "all of them are kept");
    // One that is up says it is over at once.
    h.probe.set(id, up());
    engine.handle.check_now(MonitorId(id)).await.unwrap();
    assert_eq!(h.store.state(id).consecutive_failures, 0);
    assert_eq!(h.store.state(id).status, Status::Up);

    h.probe.set(id, down());
    let first = h.first_slot(id, 600);
    let before = ts(first.as_unix_millis() - 1_000);
    h.sleep_past(before).await;
    engine.handle.check_now(MonitorId(id)).await.unwrap();
    h.sleep_past(first.saturating_add(610 * SEC)).await;
    assert_eq!(h.store.state(id).consecutive_failures, 2);
    assert!(h.store.incidents().is_empty(), "one just before a slot too");
    h.sleep_past(first.saturating_add(1210 * SEC)).await;
    assert_eq!(h.store.state(id).consecutive_failures, 3);
    assert_eq!(h.store.incidents().len(), 1);
    engine.stop().await;
}

/// Uptime counts checks, so only those an interval apart may count: the
/// first of a new monitor, which has no figure otherwise, and every slot's.
#[tokio::test(start_paused = true)]
async fn only_a_first_requested_check_counts_toward_uptime() {
    let h = Harness::new();
    let id = id_due_after(&h, 600, 60 * SEC);
    h.add(http_monitor(id, 600, 1));
    let engine = h.start();
    settle().await;
    let extra = || h.store.with(|s| s.extra_results.clone());
    engine.handle.check_now(MonitorId(id)).await.unwrap();
    assert!(extra().is_empty());
    let again = engine.handle.check_now(MonitorId(id)).await.unwrap();
    assert_eq!(extra(), [again]);
    // Those of the schedule do, and make the next one asked for extra.
    h.sleep_past(h.first_slot(id, 600)).await;
    assert_eq!((h.store.results(id).len(), extra().len()), (3, 1));
    engine.handle.check_now(MonitorId(id)).await.unwrap();
    assert_eq!(extra().len(), 2);
    assert_eq!(engine.handle.stats().check_results_stored, 4);

    // After a pause longer than the interval, there is a gap to end.
    h.store.edit(id, |m| m.paused = true);
    engine.handle.monitor_changed(MonitorId(id));
    tokio::time::sleep(700 * SEC).await;
    h.store.edit(id, |m| m.paused = false);
    engine.handle.monitor_changed(MonitorId(id));
    settle().await;
    engine.handle.check_now(MonitorId(id)).await.unwrap();
    assert_eq!(extra().len(), 2);

    // The one that opens an incident counts, the rest of the outage not.
    h.probe.set(id, down());
    engine.handle.check_now(MonitorId(id)).await.unwrap();
    assert_eq!(h.store.incidents().len(), 1);
    assert_eq!(extra().len(), 2);
    engine.handle.check_now(MonitorId(id)).await.unwrap();
    h.probe.set(id, up());
    engine.handle.check_now(MonitorId(id)).await.unwrap();
    assert_eq!(extra().len(), 4);
    engine.stop().await;
}

/// Many slow checks asked for at once leave most of the permits free, and
/// one of them whose slot falls due no longer waits behind the others.
#[tokio::test(start_paused = true)]
async fn many_requests_at_once_do_not_hold_up_the_schedule() {
    let mut h = Harness::new();
    h.config.max_concurrent_checks = 8;
    h.add(http_monitor(1, 20, 1));
    let first = h.first_slot(1, 20);
    let slow: Vec<u64> = (2..)
        .filter(|&id| h.first_slot(id, 3600) >= ts(T0 + 900_000))
        .take(60)
        .collect();
    let soon = (*slow.last().unwrap()..)
        .skip(1)
        .find(|&id| {
            let due = h.first_slot(id, 3600);
            due > ts(T0 + 60_000) && due < ts(T0 + 200_000)
        })
        .unwrap();
    for &id in slow.iter().chain([&soon]) {
        h.add(http_monitor(id, 3600, 1));
        h.probe
            .delays
            .lock()
            .unwrap()
            .insert(MonitorId(id), 30 * SEC);
    }
    let engine = h.start();
    settle().await;
    let asked: Vec<_> = slow
        .iter()
        .chain([&soon])
        .map(|&id| tokio::spawn(engine.handle.check_now(MonitorId(id))))
        .collect();
    settle().await;
    assert_eq!(engine.handle.stats().checks_in_flight, 2, "a quarter of 8");
    h.sleep_past(h.first_slot(soon, 3600)).await;
    let ran = h.probe.calls(soon);
    assert_eq!(ran.len(), 1);
    let late = ran[0].duration_since(h.first_slot(soon, 3600)).unwrap();
    assert!(late <= SEC, "{late:?}");
    h.sleep_past(first.saturating_add(400 * SEC)).await;
    assert_eq!(h.probe.calls(1).len(), 21, "none was held up");
    assert_eq!(engine.handle.stats().skipped_slots, 0);
    for asked in asked {
        assert!(asked.await.unwrap().is_some());
    }
    engine.stop().await;
}

/// The process is stopped while a check on request runs. The slots gone
/// by are skipped, as for a monitor nobody asked for, not run in a row.
#[tokio::test(start_paused = true)]
async fn slots_missed_while_stopped_are_skipped_after_a_request_too() {
    let h = Harness::new();
    h.add(http_monitor(1, 20, 1));
    *h.probe.delay.lock().unwrap() = 3 * SEC;
    let engine = h.start();
    h.sleep_past(h.first_slot(1, 20).saturating_add(10 * SEC))
        .await;
    let asked = tokio::spawn(engine.handle.check_now(MonitorId(1)));
    tokio::time::sleep(SEC).await;
    h.clock.step_forward(200 * SEC);
    assert!(asked.await.unwrap().is_some());
    let before = h.probe.calls(1).len();
    tokio::time::sleep(45 * SEC).await;
    let ran = h.probe.calls(1).len() - before;
    assert!(ran <= 3, "{ran}");
    assert!(engine.handle.stats().skipped_slots >= 8);
    engine.stop().await;
}

/// Requests among edits, pauses, changes of kind and slow checks, in an
/// order that differs with each seed. Whatever comes when, every request is
/// answered, by a check begun after it was made; one monitor's checks never
/// overlap; and no slot is lost. Some seeds add removals and failed reads,
/// which may cost slots with or without requests, and some of those a
/// hand-over in the middle of it all.
#[tokio::test(start_paused = true)]
async fn requests_at_any_moment_are_answered_and_leave_nothing_behind() {
    const MONITORS: u64 = 6;
    for seed in 1..=60u64 {
        let rough = seed % 3 != 0;
        let handed_over = seed % 3 == 2;
        let mut h = Harness::new();
        h.config.max_concurrent_checks = 2;
        h.config.monitor_resync = 30 * SEC;
        for id in 1..=MONITORS {
            h.add(http_monitor(id, 60, 2));
            let delay = Duration::from_millis(id * id * 250);
            h.probe.delays.lock().unwrap().insert(MonitorId(id), delay);
        }
        let engine = h.start();
        let shutdown = engine.shutdown.clone().drop_guard();
        let mut random = seed;
        let mut roll = |n: u64| {
            // xorshift64
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            random % n
        };
        let mut waiting = Vec::new();
        for _ in 0..200 {
            let id = roll(MONITORS) + 1;
            let gone = h.store.with(|s| !s.monitors.contains_key(&MonitorId(id)));
            match roll(20) {
                0 if !gone => {
                    h.store.edit(id, |m| m.paused = !m.paused);
                    engine.handle.monitor_changed(MonitorId(id));
                }
                // Left for the reconcile to find.
                1 if !gone => h.store.edit_elsewhere(id, |m| m.paused = !m.paused),
                2 if !gone => {
                    let secs = [20, 60][roll(2) as usize];
                    h.store.edit(id, |m| m.interval = interval(secs));
                    engine.handle.monitor_changed(MonitorId(id));
                }
                3 if !gone => {
                    h.store.edit(id, |m| {
                        m.check = if m.check.is_active() {
                            heartbeat_monitor(id, 60, SEC, 1).check
                        } else {
                            http_monitor(id, 60, 1).check
                        };
                    });
                    engine.handle.monitor_changed(MonitorId(id));
                }
                4 if rough && roll(3) == 0 => {
                    if gone {
                        h.add(http_monitor(id, 60, 2));
                        engine.handle.monitor_changed(MonitorId(id));
                    } else {
                        h.store.with(|s| s.monitors.remove(&MonitorId(id)));
                        engine.handle.monitor_removed(MonitorId(id));
                    }
                }
                5 if rough => h.store.with(|s| s.fail_monitor = 1),
                6 => h.probe.set(id, if roll(2) == 0 { up() } else { down() }),
                7 => drop(engine.handle.check_now(MonitorId(id))),
                _ => {
                    let asked = h.clock.now();
                    let answer = tokio::spawn(engine.handle.check_now(MonitorId(id)));
                    waiting.push((id, asked, answer));
                }
            }
            match roll(4) {
                0 => {}
                1 => settle().await,
                _ => tokio::time::sleep(Duration::from_millis(roll(3_000))).await,
            }
        }
        let handle = engine.handle.clone();
        if handed_over {
            engine.hand_over.cancel();
            engine.task.await.unwrap().unwrap();
            settle().await;
        } else {
            // Longer than a failed read and the checks ahead can hold one
            // up, and for every slot to have settled.
            tokio::time::sleep(crate::SETTLE + 60 * SEC).await;
        }
        for (id, asked, answer) in waiting {
            assert!(answer.is_finished(), "seed {seed}: {id} never answered");
            if let Some(result) = answer.await.unwrap() {
                assert_eq!(result.monitor, MonitorId(id), "seed {seed}");
                assert!(result.started_at >= asked, "seed {seed}: an old result");
                assert!(h.store.results(id).contains(&result), "seed {seed}");
            }
        }
        let mut active = 0;
        for id in 1..=MONITORS {
            let took = h.probe.delays.lock().unwrap()[&MonitorId(id)];
            for pair in h.probe.calls(id).windows(2) {
                let apart = pair[1].duration_since(pair[0]).unwrap();
                assert!(apart >= took, "seed {seed}: {id} overlapped, {apart:?}");
            }
            active += u64::from(h.store.with(|s| {
                let record = s.monitors.get(&MonitorId(id));
                record.is_some_and(|r| !r.monitor.paused)
            }));
        }
        let stats = handle.stats();
        if handed_over {
            let left = (stats.checks_in_flight, stats.monitors_scheduled);
            assert_eq!(left, (0, 0), "seed {seed}");
        } else {
            assert_eq!(stats.monitors_scheduled, active, "seed {seed}");
        }
        if !rough {
            assert_eq!(stats.skipped_slots, 0, "seed {seed}");
            let now = handle.throughput(crate::MAX_WINDOW);
            assert_eq!(now.stored, now.expected, "seed {seed}: {now:?}");
            assert!(now.expected > 0, "seed {seed}");
        }
        drop(shutdown);
    }
}
