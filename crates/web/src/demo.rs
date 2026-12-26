//! The demo: made-up monitors with 30 days of history, and the public
//! demo's sandboxes.
//!
//! [`seed`] fills an empty store, for screenshots and design work: the
//! `examples/demo.rs` example serves it, and makes up the checks asked for
//! there with [`made_up_check`]. `uptimefish demo` serves the
//! public demo with a [`Demo`]: everyone who selects Log in with the
//! published login gets an account of their own, seeded the same way, to
//! change as they like until it is deleted. Its made-up monitors keep
//! making up results, through [`Demo::simulate`]; monitors visitors add
//! are really checked; and nothing is ever sent: every alert and email
//! lands in the visitor's inbox, a page of the dashboard, instead.

mod inbox;
mod sandbox;

pub(crate) use inbox::inbox_page;
pub use sandbox::{Demo, DemoSettings};
pub(crate) use sandbox::{StartError, current};

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use uptimefish_api::{ApiConfig, ApiError};
use uptimefish_core::{
    Check, CheckResult, DnsCheck, DnsRecordType, Failure, HeartbeatCheck, HttpCheck, Incident,
    Interval, LocationId, Monitor, MonitorId, MonitorState, Outcome, Status, TcpCheck, Timestamp,
    TlsCheck,
};
use uptimefish_notify::Network;
use uptimefish_storage::{
    AccountId, BarWindow, ChannelConfig, ChannelInput, MaintenanceInput, MonitorGroupId, NewUser,
    Page, Role, SectionInput, StatusPageInput, StatusPageMonitor, Storage, StorageError, TimeRange,
    User,
};
use url::Url;

/// Why the demo could not be seeded.
#[derive(Debug, thiserror::Error)]
pub enum SeedError {
    #[error("storage: {0}")]
    Storage(#[from] StorageError),
    #[error("password: {0}")]
    Password(#[from] ApiError),
}

/// The API settings a public demo needs, on top of [`ApiConfig::new`]:
/// public destinations only; the sandboxes' limits; sessions that end
/// when the visitor's sandbox is deleted; and failed logins limited per
/// client address alone, because its one login is published and anyone
/// could otherwise lock it for everyone. Set `client_ip_header` behind a
/// proxy, or every visitor shares one client address.
pub fn configure(config: &mut ApiConfig, settings: &DemoSettings) {
    config.network = Network::Public;
    config.limits = settings.limits;
    config.session_idle = settings.lifetime;
    config.session_absolute = settings.lifetime;
    config.allow_signup = false;
    config.agents_enabled = false;
    config.limit_logins_per_account = false;
    // A sandbox's forms are small; a cap well below the default keeps any
    // one write, and so a sandbox's share of the database, small.
    config.max_body_bytes = WRITE_BODY_BYTES;
}

/// Fills an empty store with the demo: one account with an owner signed in
/// as [`EMAIL`], about 30 monitors with 30 days of results up to `now`
/// (Unix milliseconds), groups, tags, an alert email channel, a status
/// page at `/status/acme` and two maintenance windows.
pub async fn seed(store: &Arc<dyn Storage>, now: i64) -> Result<(), SeedError> {
    let account = store
        .ensure_default_account(Timestamp::from_unix_millis(now))
        .await?
        .id;
    seed_account(
        store,
        account,
        (EMAIL, PASSWORD.into()),
        "acme",
        now,
        Detail::Full,
    )
    .await
    .map(drop)
}

/// What [`seed_account`] made.
pub(crate) struct Seeded {
    /// The account's owner, who signs in with [`PASSWORD`].
    pub owner: User,
    /// Every monitor, with how it behaves.
    pub monitors: Vec<SeededMonitor>,
}

/// A made-up monitor, as seeded.
#[derive(Debug, Clone)]
pub(crate) struct SeededMonitor {
    pub id: MonitorId,
    pub check: Check,
    pub base_ms: u64,
    pub pattern: Pattern,
}

/// How much history [`seed_account`] makes up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Detail {
    /// A result every 20 minutes for 30 days and every minute for the last
    /// 26 hours, for screenshots.
    Full,
    /// Every hour, and every 5 minutes for the last 26 hours: about a
    /// quarter of the rows, so a visitor's sandbox is ready in a moment.
    Light,
}

/// Fills `account` with the demo, its owner signing in as `email` with
/// `password` and its status page at `/status/{slug}`; see [`seed`].
pub(crate) async fn seed_account(
    store: &Arc<dyn Storage>,
    account: AccountId,
    login: (&str, String),
    slug: &str,
    now: i64,
    detail: Detail,
) -> Result<Seeded, SeedError> {
    let (email, password) = login;
    let hash = uptimefish_api::auth::hash_password(password).await?;
    let owner = store
        .create_user(
            account,
            &NewUser {
                email: email.into(),
                password_hash: hash,
                role: Role::Owner,
            },
            Timestamp::from_unix_millis(now),
        )
        .await?;
    let seeded = seed_monitors(store, account, now, detail).await?;
    let monitors: Vec<(MonitorId, String)> = seeded
        .iter()
        .map(|(monitor, group)| (monitor.id, group.clone()))
        .collect();

    // Alerts go to the on-call address, which the public demo's inbox shows.
    let oncall = store
        .create_channel(
            account,
            &ChannelInput {
                name: "On-call email".into(),
                kind: "email".into(),
                config: ChannelConfig::new(json!({
                    "kind": "email",
                    "recipients": [ONCALL],
                })),
                enabled: true,
            },
            Timestamp::from_unix_millis(now),
        )
        .await?;
    for (id, _) in &monitors {
        store
            .set_monitor_channels(account, *id, &[oncall.id])
            .await?;
    }

    let page = store
        .create_status_page(
            account,
            &StatusPageInput {
                slug: slug.into(),
                title: "Acme Status".into(),
                description: String::new(),
                published: true,
                custom_hostname: None,
                bar_window: Some(BarWindow::Hours24),
                // The owner opted this page into the fish look.
                look: Some(uptimefish_storage::PageLook::Fish),
                subscriptions_enabled: Some(true),
                use_theme: None,
            },
            Timestamp::from_unix_millis(now),
        )
        .await?;
    // Dashboard groups, in the demo's order, and a few tags.
    let mut groups: Vec<(String, MonitorGroupId)> = Vec::new();
    for (_, group) in &monitors {
        if groups.iter().any(|(name, _)| name == group) {
            continue;
        }
        let made = store
            .create_group(account, group, Timestamp::from_unix_millis(now))
            .await?;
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
            .await?;
    }
    let prod = store
        .create_tag(account, "prod", Timestamp::from_unix_millis(now))
        .await?;
    let eu = store
        .create_tag(account, "eu", Timestamp::from_unix_millis(now))
        .await?;
    let ids: Vec<MonitorId> = monitors.iter().map(|(id, _)| *id).collect();
    store.tag_monitors(account, &ids[..8], prod.id).await?;
    store.tag_monitors(account, &ids[2..5], eu.id).await?;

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
        .await?;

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
        .await?;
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
        .await?;

    Ok(Seeded {
        owner,
        monitors: seeded.into_iter().map(|(monitor, _)| monitor).collect(),
    })
}

/// Where the demo's alerts go.
const ONCALL: &str = "oncall@acme.test";

/// The demo's sign-in, shown on its login page.
pub const EMAIL: &str = "demo@acme.test";
/// The largest request body a demo accepts.
pub const WRITE_BODY_BYTES: usize = 16 * 1024;
pub const PASSWORD: &str = "demo-password";
const MINUTE: i64 = 60_000;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;
/// The monitor in a maintenance window, and how long ago the window began.
const IN_MAINTENANCE: &str = "Redis cache";
const MAINTENANCE_AGO: i64 = 20 * MINUTE;

/// How a demo monitor behaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pattern {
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

#[derive(Clone)]
struct Made {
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

fn demos() -> Vec<Made> {
    use Pattern::*;
    let d = |group, name, check, base_ms, pattern| Made {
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

fn results_for(
    id: MonitorId,
    demo: &Made,
    now: i64,
    detail: Detail,
    rng: &mut Rng,
) -> Vec<CheckResult> {
    let (older, recent) = match detail {
        Detail::Full => (20 * MINUTE, MINUTE),
        Detail::Light => (HOUR, 5 * MINUTE),
    };
    let mut times = Vec::new();
    // Sparse for 30 days, then denser for the last 26 hours.
    let mut at = now - 30 * DAY;
    while at < now - 26 * HOUR {
        times.push(at);
        at += older;
    }
    while at < now {
        times.push(at);
        at += recent;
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
            made_up_result(id, &demo.check, at, up, ms)
        })
        .collect()
}

/// A made-up result: up after `ms` milliseconds, or down as the check
/// would fail, a 503 for HTTP and a timeout otherwise.
pub(crate) fn made_up_result(
    id: MonitorId,
    check: &Check,
    at: i64,
    up: bool,
    ms: f64,
) -> CheckResult {
    CheckResult {
        monitor: id,
        location: LocationId(1),
        started_at: Timestamp::from_unix_millis(at),
        elapsed: Duration::from_millis(if up { ms as u64 } else { 10_000 }),
        outcome: if up {
            Outcome::Up {
                status: check.http().map(|_| 200),
            }
        } else if check.http().is_some() {
            Outcome::Down {
                failure: Failure::Status { code: 503 },
            }
        } else {
            Outcome::Down {
                failure: Failure::Timeout,
            }
        },
        tls_days_remaining: matches!(check, Check::Tls(_)).then_some(64),
    }
}

/// Makes up a check of a monitor at `at` and stores it as the engine would
/// store a real one, sending nothing: for `examples/demo.rs`, which runs no
/// engine. It fails, as the monitor's check would, if the monitor is down,
/// and otherwise passes about as fast as it did lately, so the monitor's
/// state and incidents stay as they are; only one never checked before
/// comes up. `None` if the monitor is paused, gone or a heartbeat.
pub async fn made_up_check(
    store: &Arc<dyn Storage>,
    id: MonitorId,
    at: Timestamp,
) -> Result<Option<CheckResult>, StorageError> {
    let Some(record) = store.active_monitor(id).await? else {
        return Ok(None);
    };
    let monitor = &record.monitor;
    if matches!(monitor.check, Check::Heartbeat(_)) {
        return Ok(None);
    }
    let mut state = store
        .monitor_state(record.account, id)
        .await?
        .unwrap_or_default();
    let up = state.status != Status::Down && state.outage_since.is_none();
    let now = at.as_unix_millis();
    let day = TimeRange::new(Timestamp::from_unix_millis(now - DAY), at);
    let mut recent: Vec<u128> = store
        .results(record.account, id, day, Page::first(15))
        .await?
        .iter()
        .filter(|result| result.outcome.is_up())
        .map(|result| result.elapsed.as_millis())
        .collect();
    // The median, which a slow check among them does not move.
    recent.sort_unstable();
    let usual = recent.get(recent.len() / 2).map_or(120.0, |ms| *ms as f64);
    let ms = usual * (0.85 + sandbox::unit(id.get() ^ now.unsigned_abs()) * 0.3);
    let result = made_up_result(id, &monitor.check, now, up, ms);
    let in_maintenance = store
        .current_maintenance(at)
        .await?
        .iter()
        .any(|window| window.starts_at <= at && window.monitors.contains(&id));
    if in_maintenance {
        store
            .append_maintenance_results(std::slice::from_ref(&result))
            .await?;
    } else {
        // Never a transition: only a monitor already down fails.
        state.observe(&result.outcome, at, monitor.failure_threshold);
        store.record_observation(&result, &state).await?;
    }
    Ok(Some(result))
}

async fn seed_monitors(
    store: &Arc<dyn Storage>,
    account: AccountId,
    now: i64,
    detail: Detail,
) -> Result<Vec<(SeededMonitor, String)>, SeedError> {
    let mut rng = Rng(0x5eed_cafe_f00d_1234);
    let mut made = Vec::new();
    for demo in demos() {
        let monitor = Monitor {
            id: MonitorId(0),
            name: demo.name.into(),
            check: demo.check.clone(),
            // The new job reports once a day, so it is not overdue for a day.
            interval: Interval::from_secs(if demo.pattern == Pattern::New {
                86_400
            } else {
                60
            })
            .expect("a valid interval"),
            timeout: Duration::from_secs(10),
            failure_threshold: NonZeroU32::new(2).expect("non-zero"),
            paused: demo.pattern == Pattern::Paused,
        };
        let created = Timestamp::from_unix_millis(if demo.pattern == Pattern::New {
            now
        } else {
            now - 31 * DAY
        });
        let id = store
            .create_monitor(account, &monitor, None, created)
            .await?
            .monitor
            .id;
        made.push((
            SeededMonitor {
                id,
                check: demo.check.clone(),
                base_ms: demo.base_ms,
                pattern: demo.pattern,
            },
            demo.group.to_owned(),
        ));
        if demo.pattern == Pattern::New {
            continue;
        }
        let results = results_for(id, &demo, now, detail, &mut rng);
        // Its results stand for pings, so the last one is on record too.
        if let (Check::Heartbeat(_), Some(last)) =
            (&demo.check, results.iter().map(|r| r.started_at).max())
        {
            store.record_ping(id, last).await?;
        }
        // Checks in the active maintenance window are stored as such.
        let (during, outside): (Vec<_>, Vec<_>) = results.into_iter().partition(|r| {
            demo.name == IN_MAINTENANCE && r.started_at.as_unix_millis() >= now - MAINTENANCE_AGO
        });
        for chunk in outside.chunks(2_000) {
            store.append_results(chunk).await?;
        }
        if !during.is_empty() {
            store.append_maintenance_results(&during).await?;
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
            store.open_incident(&incident, &down, None).await?;
            let resolved = Timestamp::from_unix_millis(now - start + minutes * MINUTE);
            let up = MonitorState {
                status: Status::Up,
                consecutive_failures: 0,
                since: Some(resolved),
                outage_since: None,
                last_failure_at: Some(started),
            };
            store.resolve_incident(id, resolved, &up, None).await?;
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
                let (incident, _) = store
                    .open_incident(
                        &Incident {
                            monitor: id,
                            started_at: started,
                            resolved_at: None,
                            cause: Failure::Status { code: 503 },
                        },
                        &state,
                        None,
                    )
                    .await?;
                store
                    .add_incident_note(
                        account,
                        incident.id,
                        Timestamp::from_unix_millis(now - 4 * MINUTE),
                        "Investigating elevated errors from the orders service. Checkout may fail.",
                    )
                    .await?;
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
        store.save_state(id, &state).await?;
    }
    Ok(made)
}
