//! Checking monitors on request.

use std::time::Duration;

use axum::extract::FromRequestParts;
use axum::http::{Request, StatusCode, header};
use serde_json::json;
use uptimefish_api::actions::{self, CheckNow};
use uptimefish_api::auth::CurrentUser;
use uptimefish_core::{Failure, MonitorId, Outcome};

use crate::harness::{
    App, Auth, COOKIE, CheckReply, Recorded, Response, app, app_with, heartbeat_monitor,
    http_monitor,
};

/// Asks for a check over HTTP.
async fn check(app: &App, by: &Auth, id: u64) -> Response {
    app.post(&format!("/api/v1/monitors/{id}/check"))
        .auth(by)
        .send()
        .await
}

/// The checks the engine was asked for since the last look.
fn asked(app: &App) -> Vec<u64> {
    app.events
        .take()
        .into_iter()
        .filter_map(|event| match event {
            Recorded::CheckNow(id) => Some(id.get()),
            _ => None,
        })
        .collect()
}

/// The signed-in user, as the dashboard passes it to the actions.
async fn user(app: &App, by: &Auth) -> CurrentUser {
    let Auth::Cookie(token) = by else {
        panic!("a session");
    };
    let request = Request::builder()
        .header(header::COOKIE, format!("{COOKIE}={token}"))
        .body(())
        .unwrap();
    let (mut parts, ()) = request.into_parts();
    CurrentUser::from_request_parts(&mut parts, &app.state)
        .await
        .unwrap()
}

async fn create(app: &App, by: &Auth, body: serde_json::Value) -> u64 {
    let response = app
        .post("/api/v1/monitors")
        .auth(by)
        .json(body)
        .send()
        .await;
    assert_eq!(response.status, StatusCode::CREATED, "{}", response.text);
    response.body["id"].as_u64().unwrap()
}

/// A monitor that runs on an agent, in an app with agents enabled.
async fn monitor_on_agent(app: &App, by: &Auth) -> u64 {
    let agent = app
        .post("/api/v1/agents")
        .auth(by)
        .json(json!({ "name": "Office" }))
        .send()
        .await;
    assert_eq!(agent.status, StatusCode::CREATED, "{}", agent.text);
    let mut body = http_monitor("Inside", 60);
    body["agent"] = agent.body["id"].clone();
    create(app, by, body).await
}

#[tokio::test]
async fn a_finished_check_answers_200_with_the_result_as_results_lists_it() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let id = app.monitor(&owner, "Site").await;
    asked(&app);
    for (outcome, state) in [
        (Outcome::Up { status: Some(200) }, "up"),
        (
            Outcome::Down {
                failure: Failure::Status { code: 503 },
            },
            "down",
        ),
    ] {
        app.advance(Duration::from_secs(60));
        app.events.check_reply(CheckReply::Finished(outcome));
        let response = check(&app, &owner, id).await;
        response.expect(StatusCode::OK, "");
        assert_eq!(response.headers[header::CACHE_CONTROL], "no-store");
        assert_eq!(asked(&app), [id]);
        assert_eq!(response.body["outcome"]["state"], state);
        // The engine stores it; do so in its place.
        let result = serde_json::from_value(response.body.clone()).unwrap();
        app.store.append_results(&[result]).await.unwrap();
        let listed = app
            .get(&format!("/api/v1/monitors/{id}/results"))
            .auth(&owner)
            .send()
            .await;
        assert_eq!(listed.body["items"][0], response.body);
    }
}

#[tokio::test]
async fn a_check_still_running_answers_202() {
    let app = app_with(|config| config.check_now_timeout = Duration::from_millis(50)).await;
    let owner = app.setup_owner().await;
    let id = app.monitor(&owner, "Site").await;
    asked(&app);
    app.events.check_reply(CheckReply::Hold);
    let response = check(&app, &owner, id).await;
    response.expect(StatusCode::ACCEPTED, "");
    assert_eq!(response.body, json!({ "status": "running" }));
    assert_eq!(asked(&app), [id]);
}

#[tokio::test]
async fn only_admins_with_write_access_may_ask() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let id = app.monitor(&owner, "Site").await;
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;
    let admin = app.user(&owner, "admin@example.com", "admin").await;
    let read_only = app.token(&owner, true).await;
    let writer = app.token(&owner, false).await;
    app.events.check_reply(CheckReply::UP);
    asked(&app);

    check(&app, &Auth::None, id)
        .await
        .expect(StatusCode::UNAUTHORIZED, "unauthorized");
    check(&app, &viewer, id)
        .await
        .expect(StatusCode::FORBIDDEN, "forbidden");
    check(&app, &read_only, id)
        .await
        .expect(StatusCode::FORBIDDEN, "read_only_token");
    app.post(&format!("/api/v1/monitors/{id}/check"))
        .auth(&owner)
        .no_csrf()
        .send()
        .await
        .expect(StatusCode::FORBIDDEN, "csrf");
    app.get(&format!("/api/v1/monitors/{id}/check"))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed");
    let viewer = user(&app, &viewer).await;
    for error in [
        actions::check_now(&app.state, &viewer, MonitorId(id))
            .await
            .unwrap_err(),
        actions::request_checks(&app.state, &viewer, &[MonitorId(id)])
            .await
            .unwrap_err(),
    ] {
        assert_eq!(error.status(), StatusCode::FORBIDDEN);
    }
    assert!(asked(&app).is_empty());

    check(&app, &admin, id).await.expect(StatusCode::OK, "");
    check(&app, &writer, id).await.expect(StatusCode::OK, "");
    assert_eq!(asked(&app), [id, id]);
}

#[tokio::test]
async fn another_accounts_monitor_is_not_found_and_not_checked() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let mine = app.monitor(&owner, "Mine").await;
    app.other_account("eve@example.com").await;
    let eve = app.session("eve@example.com").await;
    let theirs = app.monitor(&eve, "Theirs").await;
    app.events.check_reply(CheckReply::UP);
    asked(&app);

    for (by, id) in [(&owner, theirs), (&eve, mine), (&owner, 999)] {
        check(&app, by, id)
            .await
            .expect(StatusCode::NOT_FOUND, "not_found");
    }
    // In bulk, one foreign or unknown id stops the others too.
    let me = user(&app, &owner).await;
    for foreign in [theirs, 999] {
        let ids = [MonitorId(mine), MonitorId(foreign)];
        let error = actions::request_checks(&app.state, &me, &ids)
            .await
            .unwrap_err();
        assert_eq!(error.status(), StatusCode::NOT_FOUND);
    }
    assert!(asked(&app).is_empty());
    // Nor did any of it use up the monitor's own allowance.
    for _ in 0..3 {
        check(&app, &eve, theirs).await.expect(StatusCode::OK, "");
    }
}

#[tokio::test]
async fn a_monitor_that_is_not_checked_here_is_a_conflict() {
    let app = app_with(|config| config.agents_enabled = true).await;
    let owner = app.setup_owner().await;
    let paused = app.monitor(&owner, "Paused").await;
    let heartbeat = create(&app, &owner, heartbeat_monitor("Job")).await;
    let on_agent = monitor_on_agent(&app, &owner).await;
    let pause = async |id: u64| {
        app.post(&format!("/api/v1/monitors/{id}/pause"))
            .auth(&owner)
            .send()
            .await
            .expect(StatusCode::OK, "");
    };
    pause(paused).await;
    app.events.check_reply(CheckReply::UP);
    asked(&app);

    check(&app, &owner, paused)
        .await
        .expect(StatusCode::CONFLICT, "monitor_paused");
    for _ in 0..2 {
        check(&app, &owner, heartbeat)
            .await
            .expect(StatusCode::CONFLICT, "heartbeat_monitor");
        check(&app, &owner, on_agent)
            .await
            .expect(StatusCode::CONFLICT, "runs_on_agent");
        // Paused too, it is still told what resuming would not change.
        pause(heartbeat).await;
        pause(on_agent).await;
    }
    assert!(asked(&app).is_empty());

    app.post(&format!("/api/v1/monitors/{paused}/resume"))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::OK, "");
    check(&app, &owner, paused).await.expect(StatusCode::OK, "");
}

#[tokio::test]
async fn each_monitor_is_checked_only_so_often() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let id = app.monitor(&owner, "Site").await;
    let other = app.monitor(&owner, "Other").await;
    let admin = app.user(&owner, "admin@example.com", "admin").await;
    app.events.check_reply(CheckReply::UP);
    asked(&app);

    for _ in 0..3 {
        check(&app, &owner, id).await.expect(StatusCode::OK, "");
    }
    // Whoever asks: the limit protects the target.
    for by in [&owner, &admin] {
        let limited = check(&app, by, id).await;
        limited.expect(StatusCode::TOO_MANY_REQUESTS, "rate_limited");
        assert_eq!(limited.headers[header::RETRY_AFTER], "10");
    }
    assert_eq!(asked(&app), [id, id, id]);
    check(&app, &owner, other).await.expect(StatusCode::OK, "");
    // Then one every ten seconds.
    app.advance(Duration::from_secs(10));
    check(&app, &owner, id).await.expect(StatusCode::OK, "");
    check(&app, &owner, id)
        .await
        .expect(StatusCode::TOO_MANY_REQUESTS, "rate_limited");
}

#[tokio::test]
async fn a_check_the_engine_did_not_run_is_unavailable_and_not_counted() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let id = app.monitor(&owner, "Site").await;
    app.events.check_reply(CheckReply::NotRun);
    for _ in 0..5 {
        check(&app, &owner, id)
            .await
            .expect(StatusCode::SERVICE_UNAVAILABLE, "check_not_run");
    }
    app.events.check_reply(CheckReply::UP);
    check(&app, &owner, id).await.expect(StatusCode::OK, "");
}

/// The engine may turn a check down only later, such as when it stops.
#[tokio::test]
async fn a_check_called_off_while_waiting_is_unavailable() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let id = app.monitor(&owner, "Site").await;
    app.events.check_reply(CheckReply::NotRunLater);
    check(&app, &owner, id)
        .await
        .expect(StatusCode::SERVICE_UNAVAILABLE, "check_not_run");
}

#[tokio::test]
async fn a_server_without_an_engine_runs_no_check() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let id = app.monitor(&owner, "Site").await;
    let me = user(&app, &owner).await;
    let state = app
        .state
        .clone()
        .with_events(std::sync::Arc::new(uptimefish_api::NoopMonitorEvents));
    let error = actions::check_now(&state, &me, MonitorId(id))
        .await
        .unwrap_err();
    assert_eq!(error.status(), StatusCode::SERVICE_UNAVAILABLE);
    let error = actions::request_checks(&state, &me, &[MonitorId(id)])
        .await
        .unwrap_err();
    assert_eq!(error.code(), "check_not_run");
}

#[tokio::test]
async fn bulk_requests_skip_what_cannot_be_checked_and_wait_for_nothing() {
    let app = app_with(|config| config.agents_enabled = true).await;
    let owner = app.setup_owner().await;
    let first = app.monitor(&owner, "First").await;
    let second = app.monitor(&owner, "Second").await;
    let limited = app.monitor(&owner, "Limited").await;
    let paused = app.monitor(&owner, "Paused").await;
    app.post(&format!("/api/v1/monitors/{paused}/pause"))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::OK, "");
    let heartbeat = create(&app, &owner, heartbeat_monitor("Job")).await;
    let on_agent = monitor_on_agent(&app, &owner).await;
    app.events.check_reply(CheckReply::UP);
    for _ in 0..3 {
        check(&app, &owner, limited)
            .await
            .expect(StatusCode::OK, "");
    }
    asked(&app);

    let me = user(&app, &owner).await;
    let request = async |ids: &[u64]| {
        let ids: Vec<MonitorId> = ids.iter().copied().map(MonitorId).collect();
        actions::request_checks(&app.state, &me, &ids).await
    };
    // None ever finishes, and no request waits for it.
    app.events.check_reply(CheckReply::Hold);
    // Named twice, a monitor is asked for once.
    let ids = [
        second, first, first, limited, paused, heartbeat, on_agent, second,
    ];
    let started = std::time::Instant::now();
    assert_eq!(request(&ids).await, Ok(2));
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(asked(&app), [first, second]);

    // They count against each monitor's limit, as single ones do.
    assert_eq!(request(&[first]).await, Ok(1));
    assert_eq!(request(&[first]).await, Ok(1));
    assert_eq!(request(&[first, second]).await, Ok(1));
    asked(&app);
    assert_eq!(request(&[first]).await, Ok(0));
    check(&app, &owner, first)
        .await
        .expect(StatusCode::TOO_MANY_REQUESTS, "rate_limited");
    assert_eq!(request(&[paused, heartbeat, on_agent]).await, Ok(0));
    assert_eq!(request(&[]).await, Ok(0));
    assert!(asked(&app).is_empty());

    let too_many: Vec<u64> = (1..=1001).collect();
    let error = request(&too_many).await.unwrap_err();
    assert_eq!(error.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn the_action_tells_a_result_from_a_check_still_running() {
    let app = app_with(|config| config.check_now_timeout = Duration::from_millis(50)).await;
    let owner = app.setup_owner().await;
    let id = MonitorId(app.monitor(&owner, "Site").await);
    let me = user(&app, &owner).await;
    app.events.check_reply(CheckReply::UP);
    match actions::check_now(&app.state, &me, id).await {
        Ok(CheckNow::Finished(result)) => {
            assert_eq!(result.monitor, id);
            assert!(result.outcome.is_up());
        }
        other => panic!("{other:?}"),
    }
    app.events.check_reply(CheckReply::Hold);
    assert_eq!(
        actions::check_now(&app.state, &me, id).await,
        Ok(CheckNow::Running)
    );
}
