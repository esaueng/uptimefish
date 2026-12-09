//! A local demo of the dashboard and status pages, for screenshots and
//! design work: the API and web routers on an in-memory store, seeded with
//! about 30 made-up monitors and 30 days of results. Nothing runs checks;
//! the data stays as seeded.
//!
//! ```text
//! cargo run -p uptimefish-web --example demo -- 4100
//! ```
//!
//! Then open <http://localhost:4100> and log in as `demo@acme.test` with
//! the password `demo-password`. The public page is `/status/acme`.

use std::future::Future;
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use uptimefish_api::{ApiConfig, ApiState};
use uptimefish_core::{
    Check, CheckResult, DnsCheck, DnsRecordType, Failure, HeartbeatCheck, HttpCheck, Incident,
    Interval, LocationId, Monitor, MonitorId, MonitorState, Outcome, Status, TcpCheck, Timestamp,
    TlsCheck,
};
use uptimefish_notify::{DeliveryError, Dispatcher, MailTransport, Network};
use uptimefish_storage::{
    AccountId, BarWindow, MaintenanceInput, MonitorGroupId, NewUser, Role, SectionInput,
    SqliteStore, StatusPageInput, StatusPageMonitor, Storage,
};
use uptimefish_web::WebState;
use url::Url;

const EMAIL: &str = "demo@acme.test";
const PASSWORD: &str = "demo-password";
const MINUTE: i64 = 60_000;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;
/// The monitor in a maintenance window, and how long ago the window began.
const IN_MAINTENANCE: &str = "Redis cache";
const MAINTENANCE_AGO: i64 = 20 * MINUTE;

/// How a demo monitor behaves.
#[derive(Clone, Copy, PartialEq)]
enum Pattern {
    Steady,
    /// A few slow checks.
    Spiky,
    /// Some failed checks in the last day, recovered.
    Flaky,
    /// Failing for the last few minutes, with an open incident.
    Down,
    Paused,
    /// Created a moment ago, never checked.
    New,
}

struct Demo {
    group: &'static str,
    name: &'static str,
    check: Check,
    base_ms: u64,
    pattern: Pattern,
}

fn http(url: &str) -> Check {
    Check::Http(HttpCheck::get(Url::parse(url).expect("a valid demo URL")))
}

fn tcp(host: &str, port: u16) -> Check {
    Check::Tcp(TcpCheck {
        host: host.into(),
        port,
    })
}

fn tls(host: &str) -> Check {
    Check::Tls(TlsCheck {
        host: host.into(),
        port: 443,
        sni: None,
        min_days_remaining: 14,
    })
}

fn dns(name: &str, record_type: DnsRecordType) -> Check {
    Check::Dns(DnsCheck {
        name: name.into(),
        record_type,
        expected_values: Vec::new(),
    })
}

fn heartbeat() -> Check {
    Check::Heartbeat(HeartbeatCheck {
        grace: Duration::from_secs(300),
    })
}

fn demos() -> Vec<Demo> {
    use Pattern::*;
    let d = |group, name, check, base_ms, pattern| Demo {
        group,
        name,
        check,
        base_ms,
        pattern,
    };
    vec![
        d(
            "Core services",
            "API gateway",
            http("https://api.acme.test/health"),
            84,
            Steady,
        ),
        d(
            "Core services",
            "Auth service",
            http("https://auth.acme.test/health"),
            61,
            Steady,
        ),
        d(
            "Core services",
            "Billing API",
            http("https://billing.acme.test/health"),
            212,
            Flaky,
        ),
        d(
            "Core services",
            "Search API",
            http("https://search.acme.test/health"),
            347,
            Spiky,
        ),
        d(
            "Core services",
            "Orders API",
            http("https://orders.acme.test/health"),
            128,
            Down,
        ),
        d(
            "Core services",
            "Inventory API",
            http("https://inventory.acme.test/health"),
            96,
            Steady,
        ),
        d(
            "Core services",
            "GraphQL edge",
            http("https://gql.acme.test/health"),
            143,
            Steady,
        ),
        d(
            "Core services",
            "Notifications worker",
            heartbeat(),
            0,
            Steady,
        ),
        d(
            "Websites",
            "Marketing site",
            http("https://www.acme.test/"),
            233,
            Steady,
        ),
        d(
            "Websites",
            "Docs",
            http("https://docs.acme.test/"),
            118,
            Steady,
        ),
        d(
            "Websites",
            "Blog",
            http("https://blog.acme.test/"),
            402,
            Spiky,
        ),
        d(
            "Websites",
            "Help center",
            http("https://help.acme.test/"),
            187,
            Paused,
        ),
        d(
            "Websites",
            "Careers",
            http("https://careers.acme.test/"),
            156,
            Steady,
        ),
        d(
            "Infrastructure",
            "Postgres primary",
            tcp("db1.acme.test", 5432),
            3,
            Steady,
        ),
        d(
            "Infrastructure",
            "Postgres replica",
            tcp("db2.acme.test", 5432),
            4,
            Spiky,
        ),
        d(
            "Infrastructure",
            "Redis cache",
            tcp("cache.acme.test", 6379),
            2,
            Steady,
        ),
        d(
            "Infrastructure",
            "DNS apex",
            dns("acme.test", DnsRecordType::A),
            21,
            Steady,
        ),
        d(
            "Infrastructure",
            "Mail exchangers",
            dns("acme.test", DnsRecordType::Mx),
            24,
            Steady,
        ),
        d(
            "Infrastructure",
            "Certificate www",
            tls("www.acme.test"),
            48,
            Steady,
        ),
        d(
            "Infrastructure",
            "Certificate api",
            tls("api.acme.test"),
            51,
            Steady,
        ),
        d(
            "External services",
            "Payments provider",
            http("https://status.payments.example/api"),
            291,
            Flaky,
        ),
        d(
            "External services",
            "Email delivery",
            http("https://api.mail.example/v1/ping"),
            176,
            Steady,
        ),
        d(
            "External services",
            "CDN edge",
            http("https://cdn.acme.test/ping"),
            18,
            Steady,
        ),
        d(
            "External services",
            "Object storage",
            http("https://files.acme.test/health"),
            64,
            Steady,
        ),
        d(
            "External services",
            "Maps API",
            http("https://maps.example/api/status"),
            225,
            Steady,
        ),
        d("Jobs", "Nightly backup", heartbeat(), 0, Steady),
        d("Jobs", "Invoice run", heartbeat(), 0, Steady),
        d("Jobs", "Data export", heartbeat(), 0, New),
        d("Jobs", "Cache warmer", heartbeat(), 0, Steady),
        d("Jobs", "Report mailer", heartbeat(), 0, Paused),
    ]
}

/// A small deterministic random number generator, so every run looks the
/// same.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn unit(&mut self) -> f64 {
        (self.next() % 10_000) as f64 / 10_000.0
    }
}

fn results_for(id: MonitorId, demo: &Demo, now: i64, rng: &mut Rng) -> Vec<CheckResult> {
    let mut times = Vec::new();
    // Every 20 minutes for 30 days, then every minute for the last 26 hours.
    let mut at = now - 30 * DAY;
    while at < now - 26 * HOUR {
        times.push(at);
        at += 20 * MINUTE;
    }
    while at < now {
        times.push(at);
        at += MINUTE;
    }
    let base = demo.base_ms.max(1) as f64;
    times
        .into_iter()
        .map(|at| {
            let age = now - at;
            let jitter = 0.85 + rng.unit() * 0.3;
            let mut ms = base * jitter;
            let mut up = true;
            match demo.pattern {
                Pattern::Spiky if rng.unit() < 0.04 => ms *= 4.0 + rng.unit() * 6.0,
                Pattern::Spiky if age < 20 * HOUR && rng.unit() < 0.004 => up = false,
                Pattern::Flaky if (5 * HOUR..5 * HOUR + 9 * MINUTE).contains(&age) => up = false,
                Pattern::Flaky if (14 * HOUR..14 * HOUR + 3 * MINUTE).contains(&age) => up = false,
                Pattern::Flaky if age > DAY && rng.unit() < 0.002 => up = false,
                Pattern::Down if age < 7 * MINUTE => up = false,
                Pattern::Down if (9 * HOUR..9 * HOUR + 4 * MINUTE).contains(&age) => up = false,
                _ => {}
            }
            if demo.pattern != Pattern::Steady && rng.unit() < 0.0005 {
                up = false;
            }
            CheckResult {
                monitor: id,
                location: LocationId(1),
                started_at: Timestamp::from_unix_millis(at),
                elapsed: Duration::from_millis(if up { ms as u64 } else { 10_000 }),
                outcome: if up {
                    Outcome::Up {
                        status: demo.check.http().map(|_| 200),
                    }
                } else if demo.check.http().is_some() {
                    Outcome::Down {
                        failure: Failure::Status { code: 503 },
                    }
                } else {
                    Outcome::Down {
                        failure: Failure::Timeout,
                    }
                },
                tls_days_remaining: matches!(demo.check, Check::Tls(_)).then_some(64),
            }
        })
        .collect()
}

async fn seed(store: &Arc<dyn Storage>, account: AccountId, now: i64) -> Vec<(MonitorId, String)> {
    let mut rng = Rng(0x5eed_cafe_f00d_1234);
    let mut made = Vec::new();
    for demo in demos() {
        let monitor = Monitor {
            id: MonitorId(0),
            name: demo.name.into(),
            check: demo.check.clone(),
            interval: Interval::from_secs(60).expect("a valid interval"),
            timeout: Duration::from_secs(10),
            failure_threshold: NonZeroU32::new(2).expect("non-zero"),
            paused: demo.pattern == Pattern::Paused,
        };
        let created = Timestamp::from_unix_millis(now - 31 * DAY);
        let id = store
            .create_monitor(account, &monitor, None, created)
            .await
            .expect("create a monitor")
            .monitor
            .id;
        made.push((id, demo.group.to_owned()));
        if demo.pattern == Pattern::New {
            continue;
        }
        let results = results_for(id, &demo, now, &mut rng);
        // Checks in the active maintenance window are stored as such.
        let (during, outside): (Vec<_>, Vec<_>) = results.into_iter().partition(|r| {
            demo.name == IN_MAINTENANCE && r.started_at.as_unix_millis() >= now - MAINTENANCE_AGO
        });
        for chunk in outside.chunks(2_000) {
            store.append_results(chunk).await.expect("store results");
        }
        if !during.is_empty() {
            store
                .append_maintenance_results(&during)
                .await
                .expect("store maintenance results");
        }
        // Past incidents for failures longer than a check.
        for (start, minutes) in match demo.pattern {
            Pattern::Flaky => vec![(5 * HOUR + 9 * MINUTE, 9), (14 * HOUR + 3 * MINUTE, 3)],
            Pattern::Down => vec![(9 * HOUR + 4 * MINUTE, 4)],
            _ => vec![],
        } {
            let started = Timestamp::from_unix_millis(now - start);
            let incident = Incident {
                monitor: id,
                started_at: started,
                resolved_at: None,
                cause: Failure::Status { code: 503 },
            };
            let down = MonitorState {
                status: Status::Down,
                consecutive_failures: 2,
                since: Some(started),
                outage_since: Some(started),
                last_failure_at: Some(started),
            };
            store
                .open_incident(&incident, &down)
                .await
                .expect("open an incident");
            let resolved = Timestamp::from_unix_millis(now - start + minutes * MINUTE);
            let up = MonitorState {
                status: Status::Up,
                consecutive_failures: 0,
                since: Some(resolved),
                outage_since: None,
                last_failure_at: Some(started),
            };
            store
                .resolve_incident(id, resolved, &up)
                .await
                .expect("resolve an incident");
        }
        let state = match demo.pattern {
            Pattern::Down => {
                let started = Timestamp::from_unix_millis(now - 7 * MINUTE);
                let state = MonitorState {
                    status: Status::Down,
                    consecutive_failures: 7,
                    since: Some(started),
                    outage_since: Some(started),
                    last_failure_at: Some(Timestamp::from_unix_millis(now - MINUTE)),
                };
                let incident = store
                    .open_incident(
                        &Incident {
                            monitor: id,
                            started_at: started,
                            resolved_at: None,
                            cause: Failure::Status { code: 503 },
                        },
                        &state,
                    )
                    .await
                    .expect("open an incident");
                store
                    .add_incident_note(
                        account,
                        incident.id,
                        Timestamp::from_unix_millis(now - 4 * MINUTE),
                        "Investigating elevated errors from the orders service. Checkout may fail.",
                    )
                    .await
                    .expect("add a note");
                continue;
            }
            Pattern::Flaky => MonitorState {
                status: Status::Up,
                consecutive_failures: 0,
                since: Some(Timestamp::from_unix_millis(now - 5 * HOUR)),
                outage_since: None,
                last_failure_at: None,
            },
            _ => MonitorState {
                status: Status::Up,
                consecutive_failures: 0,
                since: Some(Timestamp::from_unix_millis(now - 30 * DAY)),
                outage_since: None,
                last_failure_at: None,
            },
        };
        store.save_state(id, &state).await.expect("save a state");
    }
    made
}

/// Prints emails instead of sending them.
struct PrintMail;

impl MailTransport for PrintMail {
    fn send(
        &self,
        message: lettre::Message,
    ) -> Pin<Box<dyn Future<Output = Result<(), DeliveryError>> + Send + '_>> {
        let text = String::from_utf8_lossy(&message.formatted()).into_owned();
        Box::pin(async move {
            println!(
                "--- email ---
{text}
--- end ---"
            );
            Ok(())
        })
    }
}

#[tokio::main]
async fn main() {
    let port: u16 = std::env::args()
        .nth(1)
        .and_then(|port| port.parse().ok())
        .unwrap_or(4100);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("a clock after 1970")
        .as_millis() as i64;
    let store: Arc<dyn Storage> = Arc::new(
        SqliteStore::open_in_memory()
            .await
            .expect("an in-memory store"),
    );
    let account = store
        .ensure_default_account(Timestamp::from_unix_millis(now))
        .await
        .expect("an account")
        .id;
    let hash = uptimefish_api::auth::hash_password(PASSWORD.into())
        .await
        .expect("hash the password");
    store
        .create_user(
            account,
            &NewUser {
                email: EMAIL.into(),
                password_hash: hash,
                role: Role::Owner,
            },
            Timestamp::from_unix_millis(now),
        )
        .await
        .expect("create the demo user");
    let monitors = seed(&store, account, now).await;

    let page = store
        .create_status_page(
            account,
            &StatusPageInput {
                slug: "acme".into(),
                title: "Acme Status".into(),
                description: String::new(),
                published: true,
                custom_hostname: None,
                bar_window: Some(BarWindow::Hours24),
                // The owner opted this page into the fish look.
                look: Some(uptimefish_storage::PageLook::Fish),
                subscriptions_enabled: Some(true),
            },
            Timestamp::from_unix_millis(now),
        )
        .await
        .expect("create a status page");
    // Dashboard groups, in the demo's order, and a few tags.
    let mut groups: Vec<(String, MonitorGroupId)> = Vec::new();
    for (_, group) in &monitors {
        if groups.iter().any(|(name, _)| name == group) {
            continue;
        }
        let made = store
            .create_group(account, group, Timestamp::from_unix_millis(now))
            .await
            .expect("create a group");
        groups.push((group.clone(), made.id));
    }
    for (name, id) in &groups {
        let members: Vec<MonitorId> = monitors
            .iter()
            .filter(|(_, group)| group == name)
            .map(|(id, _)| *id)
            .collect();
        store
            .set_monitors_group(
                account,
                &members,
                Some(*id),
                Timestamp::from_unix_millis(now),
            )
            .await
            .expect("group monitors");
    }
    let prod = store
        .create_tag(account, "prod", Timestamp::from_unix_millis(now))
        .await
        .expect("a tag");
    let eu = store
        .create_tag(account, "eu", Timestamp::from_unix_millis(now))
        .await
        .expect("a tag");
    let ids: Vec<MonitorId> = monitors.iter().map(|(id, _)| *id).collect();
    store
        .tag_monitors(account, &ids[..8], prod.id)
        .await
        .expect("tag monitors");
    store
        .tag_monitors(account, &ids[2..5], eu.id)
        .await
        .expect("tag monitors");

    // Status-page sections from the groups, leaving some monitors off.
    let sections: Vec<SectionInput> = groups
        .iter()
        .filter(|(name, _)| name != "Jobs")
        .map(|(name, _)| SectionInput {
            name: name.clone(),
            monitors: monitors
                .iter()
                .enumerate()
                .filter(|(i, (_, group))| group == name && i % 4 != 3)
                .map(|(_, (id, _))| StatusPageMonitor {
                    monitor: *id,
                    display_name: None,
                })
                .collect(),
        })
        .collect();
    store
        .set_status_page_sections(account, page.id, &sections)
        .await
        .expect("list monitors on the page");

    // One window in progress and one planned.
    let in_maintenance: Vec<MonitorId> = monitors
        .iter()
        .zip(demos())
        .filter(|(_, demo)| demo.name == IN_MAINTENANCE)
        .map(|((id, _), _)| *id)
        .collect();
    store
        .create_maintenance(
            account,
            &MaintenanceInput {
                title: "Cache node replacement".into(),
                description: "Replacing a cache node. Requests may be slower.".into(),
                starts_at: Timestamp::from_unix_millis(now - MAINTENANCE_AGO),
                ends_at: Timestamp::from_unix_millis(now + 40 * MINUTE),
                monitors: in_maintenance,
            },
            Timestamp::from_unix_millis(now),
        )
        .await
        .expect("a maintenance window");
    let hour = 3_600_000;
    let next = (now / hour + 26) * hour;
    store
        .create_maintenance(
            account,
            &MaintenanceInput {
                title: "Database upgrade".into(),
                description: "Upgrading the primary database. Writes pause for a few minutes."
                    .into(),
                starts_at: Timestamp::from_unix_millis(next),
                ends_at: Timestamp::from_unix_millis(next + 2 * hour),
                monitors: ids[..4].to_vec(),
            },
            Timestamp::from_unix_millis(now),
        )
        .await
        .expect("a maintenance window");

    let base = Url::parse(&format!("http://localhost:{port}/")).expect("a base URL");
    let mut config = ApiConfig::new(base);
    config.network = Network::Any;
    // Emails are printed, not sent, so subscribing works.
    let dispatcher = Dispatcher::with_mail_transport(
        config.network.clone(),
        Duration::from_secs(5),
        "status@acme.test",
        Arc::new(PrintMail),
    )
    .expect("a dispatcher");
    let state = ApiState::new(store, Arc::new(dispatcher), config);
    let app =
        uptimefish_api::router(state.clone()).merge(uptimefish_web::router(WebState::new(state)));
    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port)))
        .await
        .expect("bind the port");
    println!("demo on http://localhost:{port} as {EMAIL} / {PASSWORD}");
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await
    .expect("serve");
}
