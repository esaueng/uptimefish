//! The agent's local address policy, as the agent builds it from its own
//! configuration: whatever monitor the server sends, a check reaches only
//! public addresses and the ranges in `allow_cidrs`, and never loopback or
//! cloud metadata, whether the address comes as a literal, from a DNS
//! answer, or from a redirect.

use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::path::Path;
use std::time::Duration;

use axum::Router;
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::get;
use tokio::net::TcpListener;
use uptimefish_agent::checker_config;
use uptimefish_agent::config::Config;
use uptimefish_checker::Checker;
use uptimefish_core::{
    Check, Failure, HttpCheck, Interval, Monitor, MonitorId, Outcome, TcpCheck, Timestamp, TlsCheck,
};

/// The checker an agent with these `allow_cidrs` runs, built the way the
/// agent builds it.
fn agent_checker(allow_cidrs: &[&str]) -> Checker {
    let ranges: Vec<String> = allow_cidrs.iter().map(|r| format!("\"{r}\"")).collect();
    let toml = format!(
        "server_url = \"https://uptime.example.com\"\n\
         token_file = \"/run/secrets/token\"\n\
         allow_cidrs = [{}]\n",
        ranges.join(", ")
    );
    let config = Config::from_sources(Some((Path::new("agent.toml"), &toml)), Vec::new()).unwrap();
    Checker::new(checker_config(&config)).unwrap()
}

fn monitor(check: Check) -> Monitor {
    let monitor = Monitor {
        id: MonitorId(1),
        name: "from the server".into(),
        check,
        interval: Interval::MIN,
        timeout: Duration::from_secs(2),
        failure_threshold: NonZeroU32::MIN,
        paused: false,
    };
    monitor.validate().unwrap();
    monitor
}

fn tcp(host: &str, port: u16) -> Check {
    Check::Tcp(TcpCheck {
        host: host.into(),
        port,
    })
}

fn http(url: &str) -> Check {
    Check::Http(HttpCheck::get(url.parse().unwrap()))
}

async fn failure(checker: &Checker, check: Check) -> Option<Failure> {
    checker
        .check(&monitor(check), Timestamp::EPOCH)
        .await
        .outcome
        .failure()
}

async fn assert_blocked(checker: &Checker, check: Check) {
    let shown = format!("{check:?}");
    assert_eq!(
        failure(checker, check).await,
        Some(Failure::BlockedAddress),
        "{shown}"
    );
}

/// Nothing connects to `listener` for a moment.
async fn assert_untouched(listener: &TcpListener) {
    assert!(
        tokio::time::timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err(),
        "a check connected to {}",
        listener.local_addr().unwrap()
    );
}

#[tokio::test]
async fn private_addresses_outside_allow_cidrs_are_blocked() {
    let checker = agent_checker(&["192.168.77.0/24"]);
    for host in [
        "10.20.30.40",
        "172.16.5.5",
        "192.168.78.1",
        "100.64.1.1",
        "fd12:3456::1",
    ] {
        assert_blocked(&checker, tcp(host, 80)).await;
        assert_blocked(&checker, http(&format!("http://{}/", bracket(host)))).await;
    }
    // An address inside the listed range is attempted: whatever happens,
    // the policy did not stop it.
    assert_ne!(
        failure(&checker, tcp("192.168.77.10", 9)).await,
        Some(Failure::BlockedAddress)
    );
}

#[tokio::test]
async fn loopback_is_blocked_as_a_literal_and_as_a_dns_answer() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let checker = agent_checker(&["10.0.0.0/8"]);
    for host in ["127.0.0.1", "localhost", "::1", "::ffff:127.0.0.1"] {
        assert_blocked(&checker, tcp(host, port)).await;
        assert_blocked(&checker, http(&format!("http://{}:{port}/", bracket(host)))).await;
        assert_blocked(
            &checker,
            Check::Tls(TlsCheck {
                host: host.into(),
                port,
                sni: Some("service.test".into()),
                min_days_remaining: 0,
            }),
        )
        .await;
    }
    assert_untouched(&listener).await;
}

#[tokio::test]
async fn cloud_metadata_is_blocked() {
    let checker = agent_checker(&["10.0.0.0/8"]);
    assert_blocked(
        &checker,
        http("http://169.254.169.254/latest/meta-data/iam/"),
    )
    .await;
    assert_blocked(&checker, http("http://[fd00:ec2::254]/latest/")).await;
    assert_blocked(&checker, http("http://168.63.129.16/machine")).await;
    assert_blocked(&checker, http("http://100.100.100.200/latest/")).await;
    assert_blocked(&checker, tcp("169.254.169.254", 80)).await;
    assert_blocked(
        &checker,
        Check::Tls(TlsCheck {
            host: "169.254.169.254".into(),
            port: 443,
            sni: Some("metadata.test".into()),
            min_days_remaining: 0,
        }),
    )
    .await;
}

#[tokio::test]
async fn broad_ranges_keep_guarded_addresses_guarded() {
    // Every IPv4 address listed: loopback and metadata are still refused.
    let checker = agent_checker(&["0.0.0.0/1", "128.0.0.0/1", "100.64.0.0/10"]);
    assert_blocked(&checker, tcp("127.0.0.1", 80)).await;
    assert_blocked(&checker, http("http://169.254.169.254/")).await;
    assert_blocked(&checker, tcp("100.100.100.100", 53)).await;
    assert_ne!(
        failure(&checker, tcp("10.255.255.1", 9)).await,
        Some(Failure::BlockedAddress)
    );
}

/// A target the agent may reach, which redirects elsewhere.
async fn redirector() -> SocketAddr {
    let app = Router::new().route("/ok", get(|| async { "fine" })).route(
        "/to/{*target}",
        get(
            |axum::extract::Path(target): axum::extract::Path<String>| async move {
                (StatusCode::FOUND, [(header::LOCATION, target)]).into_response()
            },
        ),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

#[tokio::test]
async fn redirects_out_of_the_allowed_ranges_are_blocked() {
    let addr = redirector().await;
    // Only the redirector itself is allowed.
    let checker = agent_checker(&["127.0.0.1/32"]);
    let base = format!("http://{addr}");
    assert_eq!(
        checker
            .check(&monitor(http(&format!("{base}/ok"))), Timestamp::EPOCH)
            .await
            .outcome,
        Outcome::Up { status: Some(200) },
        "the listed address is reachable"
    );

    // Another loopback address, listening, but outside the listed /32.
    let other = TcpListener::bind("127.0.0.2:0").await.unwrap();
    let other_port = other.local_addr().unwrap().port();
    for target in [
        format!("http://127.0.0.2:{other_port}/ok"),
        "http://169.254.169.254/latest/meta-data/".to_owned(),
        "http://10.9.9.9/".to_owned(),
        "http://[::1]/".to_owned(),
    ] {
        assert_blocked(&checker, http(&format!("{base}/to/{target}"))).await;
    }
    assert_untouched(&other).await;
}

fn bracket(host: &str) -> String {
    if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_owned()
    }
}
