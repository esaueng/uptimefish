//! The theme, the frame's menus and the status page's privacy, across
//! every page.

use axum::http::StatusCode;
use uptimefish_core::{
    Check, DnsCheck, DnsRecordType, Failure, HeartbeatCheck, Incident, MonitorState, Status,
    TcpCheck, Timestamp, TlsCheck,
};
use uptimefish_web::assets;

use crate::harness::{App, OWNER, app};

/// Signed-in pages to check, after `seeded`.
async fn seeded() -> (App, String, Vec<String>) {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let mut paths = vec![
        "/".to_owned(),
        "/?status=down&sort=name".into(),
        "/incidents".into(),
        "/channels".into(),
        "/channels/new".into(),
        "/status-pages".into(),
        "/status-pages/new".into(),
        "/tokens".into(),
        "/users".into(),
        "/users/new".into(),
        "/account".into(),
        "/monitors/new".into(),
        "/no-such-page".into(),
    ];
    let checks = [
        Check::Http(uptimefish_core::HttpCheck::get(
            url::Url::parse("https://example.com/").unwrap(),
        )),
        Check::Tcp(TcpCheck {
            host: "db.example.com".into(),
            port: 5432,
        }),
        Check::Dns(DnsCheck {
            name: "example.com".into(),
            record_type: DnsRecordType::Mx,
            expected_values: Vec::new(),
        }),
        Check::Tls(TlsCheck {
            host: "example.com".into(),
            port: 443,
            sni: None,
            min_days_remaining: 14,
        }),
        Check::Heartbeat(HeartbeatCheck {
            grace: std::time::Duration::from_secs(60),
        }),
    ];
    for (i, check) in checks.into_iter().enumerate() {
        let id = app.monitor(account, &format!("Monitor {i}"), check).await;
        app.results(id, 80, i != 1).await;
        paths.push(format!("/monitors/{id}"));
        paths.push(format!("/monitors/{id}/edit"));
        paths.push(format!("/monitors/{id}/delete"));
        if i == 1 {
            let incident = app.incident(id).await;
            paths.push(format!("/incidents/{}", incident.id));
        }
    }
    (app, owner, paths)
}

#[tokio::test]
async fn every_page_renders_in_both_themes() {
    let (app, owner, paths) = seeded().await;
    for path in &paths {
        let system = app.get(path).cookie(&owner).send().await;
        assert!(
            system.status == StatusCode::OK || system.status == StatusCode::NOT_FOUND,
            "{path}: {}",
            system.status
        );
        assert!(
            system.text.contains("<html lang=\"en\">"),
            "{path}: follows the system"
        );
        for theme in ["light", "dark"] {
            let page = app
                .get(path)
                .cookie(&owner)
                .with_cookie(&format!("uf_theme={theme}"))
                .send()
                .await;
            assert_eq!(page.status, system.status, "{path} {theme}");
            assert!(
                page.text
                    .contains(&format!("<html lang=\"en\" data-theme=\"{theme}\">")),
                "{path} {theme}"
            );
            // The theme menu marks the choice.
            if page.status == StatusCode::OK {
                assert!(
                    page.text
                        .contains(&format!("data-theme-set=\"{theme}\" aria-checked=\"true\"")),
                    "{path} {theme}"
                );
            }
            // Runs before first paint, so never deferred.
            assert!(page.text.contains("/theme-init.js\"></script>"), "{path}");
        }
    }
    // A forged cookie value is ignored, not echoed.
    let forged = app
        .get("/")
        .cookie(&owner)
        .with_cookie("uf_theme=\"><script>alert(1)</script>")
        .send()
        .await;
    assert!(forged.text.contains("<html lang=\"en\">"));
    assert!(!forged.text.contains("<script>alert"));
    // Signed-out pages follow the cookie too.
    let login = app.get("/login").with_cookie("uf_theme=light").send().await;
    assert!(login.text.contains("data-theme=\"light\""));
    // The cookie was renamed with the product: the old one is ignored.
    let old = app
        .get("/")
        .cookie(&owner)
        .with_cookie("uw_theme=light")
        .send()
        .await;
    assert!(old.text.contains("<html lang=\"en\">"));
}

#[tokio::test]
async fn every_page_renders_in_both_looks() {
    let (app, owner, paths) = seeded().await;
    for path in &paths {
        let fish = app.get(path).cookie(&owner).send().await;
        // The fish look is the default and needs no attribute.
        assert!(!fish.text.contains("data-look="), "{path}: fish");
        let plain = app
            .get(path)
            .cookie(&owner)
            .with_cookie("uf_look=plain")
            .send()
            .await;
        assert_eq!(plain.status, fish.status, "{path}");
        assert!(
            plain
                .text
                .contains("<html lang=\"en\" data-look=\"plain\">"),
            "{path}: plain"
        );
        let both = app
            .get(path)
            .cookie(&owner)
            .with_cookie("uf_theme=light; uf_look=plain")
            .send()
            .await;
        assert!(
            both.text
                .contains("<html lang=\"en\" data-theme=\"light\" data-look=\"plain\">"),
            "{path}: theme and look"
        );
        // The look menu marks the choice, and the favicon follows it.
        if fish.status == StatusCode::OK {
            assert!(
                fish.text
                    .contains("data-look-set=\"fish\" aria-checked=\"true\""),
                "{path}"
            );
            assert!(
                plain
                    .text
                    .contains("data-look-set=\"plain\" aria-checked=\"true\""),
                "{path}"
            );
        }
        let icon = |page: &crate::harness::Response| {
            let at = page.text.find("<link rel=\"icon\" href=\"").unwrap();
            page.text[at..at + page.text[at..].find('>').unwrap()].to_owned()
        };
        assert!(icon(&fish).contains("/favicon"), "{path}");
        assert!(!icon(&fish).contains("/favicon-plain"), "{path}");
        assert!(icon(&plain).contains("/favicon-plain"), "{path}");
        // Both looks' logos are on the page; CSS shows one.
        for page in [&fish, &plain] {
            assert!(
                page.text.contains(
                    "<svg class=\"logo masthead bm-fish\" viewBox=\"0 0 460 140\" role=\"img\" aria-label=\"Uptime Fish\""
                ),
                "{path}"
            );
            assert!(
                page.text.contains("class=\"brand-mark bm-plain\""),
                "{path}"
            );
        }
    }
    // A forged or unknown value is ignored, not echoed.
    for forged in [
        "uf_look=\"><script>alert(1)</script>",
        "uf_look=fish",
        "uf_look=PLAIN",
    ] {
        let page = app.get("/").cookie(&owner).with_cookie(forged).send().await;
        assert!(page.text.contains("<html lang=\"en\">"), "{forged}");
        assert!(!page.text.contains("<script>alert"), "{forged}");
    }
    // Signed-out pages have a toggle of their own and follow the cookie.
    let login = app.get("/login").send().await;
    assert!(
        login
            .text
            .contains("data-look-toggle aria-pressed=\"false\"")
    );
    let plain = app.get("/login").with_cookie("uf_look=plain").send().await;
    assert!(plain.text.contains("data-look=\"plain\""));
    assert!(
        plain
            .text
            .contains("data-look-toggle aria-pressed=\"true\"")
    );
}

/// The `<link rel="icon">` tag for the favicon called `name`.
fn icon_link(name: &str) -> String {
    format!(
        "<link rel=\"icon\" href=\"{}\"",
        uptimefish_web::assets::url(name)
    )
}

/// The favicon gains a red badge while a monitor is down, in either look.
#[tokio::test]
async fn the_dashboard_favicon_shows_a_monitor_down() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let id = app
        .http_monitor(account, "Website", "https://example.com/")
        .await;
    app.results(id, 10, true).await;
    let calm = app.get("/").cookie(&owner).send().await;
    assert!(calm.text.contains(&icon_link("favicon.svg")));
    // The page renders the banner in place (out of band only in the poll)
    // and tells the favicon script nothing is down.
    assert!(calm.text.contains("<div id=\"incident-banner\"></div>"));
    assert!(!calm.text.contains("hx-swap-oob"));
    assert!(calm.text.contains("data-down=\"false\""));
    // Each row has a status pill with the word; CSS shows it in the fish
    // look, where it stands in for the bare symbol.
    assert!(
        calm.text
            .contains("row-pill\"><span class=\"dot dot-sm dot-")
    );
    app.results(id, 10, false).await;
    app.store
        .save_state(
            id,
            &MonitorState {
                status: Status::Down,
                consecutive_failures: 10,
                since: Some(app.now()),
                outage_since: Some(app.now()),
                last_failure_at: Some(app.now()),
            },
        )
        .await
        .unwrap();
    let down = app.get("/").cookie(&owner).send().await;
    assert!(down.text.contains(&icon_link("favicon-down.svg")));
    // The incident shows as a banner over the table, and the row's pill
    // says Down in words.
    assert!(down.text.contains(&format!(
        "<p class=\"notice error incident-note\"><a class=\"signal\" href=\"/incidents\" aria-label=\"View incidents, 1 down\">1 down</a> <a href=\"/monitors/{}\">Website</a> <time",
        id.get()
    )));
    assert!(
        down.text
            .contains("<span class=\"badge badge-down row-pill\">")
    );
    assert!(down.text.contains("data-down=\"true\""));
    // Filtering swaps the whole #monitors from the full page, and htmx
    // runs out-of-band swaps before it selects: a banner marked
    // out of band there would be swapped into the old #monitors and lost,
    // leaving later polls nowhere to put it. So the filtered page carries
    // exactly one banner, in place, and the poll that follows the filter
    // carries it out of band, with the favicon's down flag.
    let filtered = app.get("/?status=up").cookie(&owner).send().await;
    assert_eq!(filtered.text.matches("id=\"incident-banner\"").count(), 1);
    assert!(
        filtered
            .text
            .contains("<div id=\"incident-banner\"><p class=\"notice error incident-note\">")
    );
    assert!(!filtered.text.contains("hx-swap-oob"));
    let monitors = filtered.text.find("<div id=\"monitors\" ").unwrap();
    let banner = filtered.text.find("id=\"incident-banner\"").unwrap();
    assert!(
        monitors < banner,
        "the banner is inside #monitors, which filters replace"
    );
    let rows = app
        .get("/fragments/monitors?status=up")
        .cookie(&owner)
        .send()
        .await;
    assert!(rows.text.contains(
        "<div id=\"incident-banner\" hx-swap-oob=\"true\"><p class=\"notice error incident-note\">"
    ));
    for (key, count) in [
        ("all", 1),
        ("up", 0),
        ("down", 1),
        ("pending", 0),
        ("paused", 0),
        ("maint", 0),
    ] {
        let target = format!(r#"id="count-{key}""#);
        assert_eq!(filtered.text.matches(&target).count(), 1);
        assert!(
            rows.text
                .contains(&format!(r#"{target} hx-swap-oob="true">{count}</span>"#))
        );
    }
    assert_eq!(rows.text.matches("id=\"incident-banner\"").count(), 1);
    assert!(rows.text.contains("data-down=\"true\""));
    let plain = app
        .get("/")
        .cookie(&owner)
        .with_cookie("uf_look=plain")
        .send()
        .await;
    assert!(plain.text.contains(&icon_link("favicon-plain-down.svg")));
    // Only the dashboard counts monitors; other pages show the calm mark.
    let other = app.get("/incidents").cookie(&owner).send().await;
    assert!(other.text.contains(&icon_link("favicon.svg")));
}

#[tokio::test]
async fn status_pages_never_vary_by_cookie() {
    let app = app().await;
    app.setup().await;
    let account = app.account_of(OWNER).await;
    let id = app
        .http_monitor(account, "Website", "https://example.com/")
        .await;
    app.page(account, "acme", true, None, &[(id, None)]).await;
    let plain = app.get("/status/acme").send().await;
    let themed = app
        .get("/status/acme")
        .with_cookie("uf_theme=light; uf_look=plain")
        .send()
        .await;
    plain.ok();
    assert_eq!(plain.text, themed.text, "shared caches keep one copy");
    // Status pages are plain whatever the visitor's own look.
    assert!(
        plain
            .text
            .contains("<html lang=\"en\" data-look=\"plain\">")
    );
    assert!(plain.text.contains(&icon_link("favicon-plain.svg")));
    assert!(!plain.text.contains("data-look-set"));
    assert!(plain.text.contains("/theme-init.js\"></script>"));
    assert!(plain.text.contains("data-theme-toggle"));
    assert!(plain.text.contains("data-relative"), "a live updated time");
}

/// An owner can switch a status page to the fish look; visitors' cookies
/// still change nothing, and the page stays free of the dashboard's fish.
#[tokio::test]
async fn status_pages_take_the_owners_look() {
    let app = app().await;
    app.setup().await;
    let account = app.account_of(OWNER).await;
    let id = app
        .http_monitor(account, "Website", "https://example.com/")
        .await;
    app.page(account, "acme", true, None, &[(id, None)]).await;
    let page = app
        .store
        .status_page_by_slug("acme")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        page.look,
        uptimefish_storage::PageLook::Plain,
        "the default"
    );
    let input = uptimefish_storage::StatusPageInput {
        slug: page.slug.clone(),
        title: page.title.clone(),
        description: page.description.clone(),
        published: true,
        custom_hostname: None,
        bar_window: Some(page.bar_window),
        look: Some(uptimefish_storage::PageLook::Fish),
        subscriptions_enabled: Some(false),
        use_theme: None,
    };
    app.store
        .update_status_page(account, page.id, &input, app.now())
        .await
        .unwrap();

    let fish = app.get("/status/acme").send().await;
    fish.ok();
    let visitor = app
        .get("/status/acme")
        .with_cookie("uf_theme=light; uf_look=plain")
        .send()
        .await;
    assert_eq!(fish.text, visitor.text, "shared caches keep one copy");
    assert!(fish.text.contains("<html lang=\"en\" data-look=\"fish\">"));
    assert!(fish.text.contains(&icon_link("favicon.svg")));
    // The header is the page's own title, with no mark; the footer is
    // "Powered by" and the Uptime Fish wordmark.
    assert!(!fish.text.contains("class=\"doodle"));
    assert!(!fish.text.contains("class=\"brand-mark"));
    assert!(fish.text.contains(
        "<footer class=\"sp-foot\"><span>Powered by</span><svg class=\"logo sp-foot-mark\" viewBox=\"0 0 460 140\" role=\"img\" aria-label=\"Uptime Fish\""
    ));
    for dashboard_only in ["id=\"aquarium\"", "data-look-set", "hx-", "htmx", "fish.js"] {
        assert!(!fish.text.contains(dashboard_only), "{dashboard_only}");
    }
}

#[tokio::test]
async fn status_pages_show_no_targets_or_other_accounts_data() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let listed = [
        app.http_monitor(
            account,
            "Shop",
            "https://shop-target.example/health?key=s3cret",
        )
        .await,
        app.monitor(
            account,
            "Database",
            Check::Tcp(TcpCheck {
                host: "db-target.internal".into(),
                port: 6543,
            }),
        )
        .await,
        app.monitor(
            account,
            "Mail",
            Check::Dns(DnsCheck {
                name: "mx-target.example".into(),
                record_type: DnsRecordType::Mx,
                expected_values: vec!["mail-expected.example".into()],
            }),
        )
        .await,
    ];
    for id in listed {
        app.results(id, 30, true).await;
    }
    let unlisted = app
        .http_monitor(account, "Admin panel", "https://admin-target.example/")
        .await;
    let unlisted_incident = app.incident(unlisted).await;
    app.post(&format!("/incidents/{}/notes", unlisted_incident.id))
        .cookie(&owner)
        .form(&[("body", "Unlisted incident note")])
        .send()
        .await;
    let other = app.other_account("other@example.com").await;
    let foreign = app
        .http_monitor(other, "Foreign monitor", "https://foreign-target.example/")
        .await;
    app.incident(foreign).await;
    app.page(
        account,
        "acme",
        true,
        None,
        &[
            (listed[0], Some("Online shop")),
            (listed[1], None),
            (listed[2], None),
        ],
    )
    .await;

    let page = app.get("/status/acme").send().await;
    page.ok();
    for shown in ["Online shop", "Database", "Mail"] {
        assert!(page.text.contains(shown), "{shown}");
    }
    for hidden in [
        "Shop<",
        "shop-target",
        "s3cret",
        "db-target",
        "6543",
        "mx-target",
        "mail-expected",
        "Admin panel",
        "admin-target",
        "Unlisted incident note",
        "Foreign monitor",
        "foreign-target",
        "/monitors/",
        "/incidents/",
        "HTTP",
        "TCP",
        "owner@example.com",
        "hx-",
        "htmx",
    ] {
        assert!(!page.text.contains(hidden), "status page shows {hidden}");
    }
}

#[tokio::test]
async fn the_frame_menus_load_their_fragments() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let id = app
        .http_monitor(account, "Checkout", "https://example.com/")
        .await;
    app.incident(id).await;
    let other = app.other_account("other@example.com").await;
    let foreign = app
        .http_monitor(other, "Checkout elsewhere", "https://example.org/")
        .await;
    app.incident(foreign).await;

    let page = app.get("/").cookie(&owner).send().await;
    for part in [
        "hx-get=\"/fragments/notifications\"",
        "id=\"palette\"",
        "hx-get=\"/fragments/search\"",
        "aria-keyshortcuts",
        "class=\"search-trigger\" aria-label=\"Quick search\"",
        "href=\"/maintenance\"",
        "href=\"/settings\"",
    ] {
        assert!(page.text.contains(part), "{part}");
    }

    let bell = app
        .get("/fragments/notifications")
        .cookie(&owner)
        .send()
        .await;
    bell.ok();
    assert!(bell.text.contains("Checkout: HTTP 503"));
    assert!(!bell.text.contains("elsewhere"));
    assert!(bell.text.contains("class=\"indicator\""));
    assert!(!bell.text.contains("<html"));

    let search = app
        .get("/fragments/search?q=check")
        .cookie(&owner)
        .send()
        .await;
    search.ok();
    assert!(search.text.contains(&format!("href=\"/monitors/{id}\"")));
    assert!(search.text.contains("role=\"option\""));
    assert!(
        !search.text.contains("elsewhere"),
        "other accounts' monitors"
    );
    let empty = app.get("/fragments/search?q=").cookie(&owner).send().await;
    assert!(empty.text.contains("New monitor"), "places to go");
    let none = app
        .get("/fragments/search?q=%3Cscript%3E")
        .cookie(&owner)
        .send()
        .await;
    assert!(none.text.contains("&#60;script&#62;"));

    let signed_out = app.get("/fragments/search?q=x").send().await;
    assert_ne!(signed_out.status, StatusCode::OK);
    let settings = app.get("/settings").cookie(&owner).send().await;
    assert_eq!(settings.redirect(), Some("/channels"));
}

#[tokio::test]
async fn strips_describe_every_check_in_words() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let id = app
        .http_monitor(account, "Flaky", "https://example.com/")
        .await;
    app.results(id, 60, true).await;
    app.clock.advance(std::time::Duration::from_secs(600));
    app.results(id, 5, false).await;
    app.store
        .save_state(
            id,
            &MonitorState {
                status: Status::Down,
                consecutive_failures: 5,
                since: Some(app.now()),
                outage_since: Some(app.now()),
                last_failure_at: Some(app.now()),
            },
        )
        .await
        .unwrap();
    for path in ["/".to_owned(), format!("/monitors/{id}")] {
        let page = app.get(&path).cookie(&owner).send().await;
        page.ok();
        assert!(
            page.text
                .contains("aria-label=\"Last 65 checks: 60 up, 5 down\""),
            "{path}"
        );
        // The healthy pattern and the five exceptions share the same rounded block.
        assert_eq!(
            page.text
                .matches(r#"width="4.8" height="6" rx=".8""#)
                .count(),
            6
        );
        assert_eq!(
            page.text
                .matches(r#"class="check-symbol" d="M1.3 3h2.2""#)
                .count(),
            5
        );
        // Each failed check has its own tooltip; the monitor's page also
        // says why it failed.
        assert_eq!(page.text.matches(": down, ").count(), 5, "{path}");
        let why = if path == "/" { 0 } else { 5 };
        assert_eq!(page.text.matches("down, HTTP 503, ").count(), why, "{path}");
    }
}

/// Every element the dashboard's scripts look up by id is on the page
/// they run on, for an admin with monitors.
#[tokio::test]
async fn dashboard_scripts_find_their_elements() {
    let app = crate::harness::app().await;
    let owner = app.setup().await;
    let account = app.account_of(crate::harness::OWNER).await;
    app.http_monitor(account, "API", "https://api.example/")
        .await;
    let page = app.get("/").cookie(&owner).send().await;
    page.ok();
    // A bulk selection must not bubble a change to the filter form, which
    // replaces the dashboard. Boosted links must leave the toolbar in view.
    let filters = page.text.split_once(r#"<form id="filters""#).unwrap().1;
    let (form, _) = filters.split_once("</form>").unwrap();
    assert!(!form.contains(r#"id="select-all""#));
    assert!(
        page.text
            .contains(r##"hx-target="#monitors" hx-swap="outerHTML show:none""##)
    );
    let poll = app.get("/fragments/monitors").cookie(&owner).send().await;
    poll.ok();
    for html in [&page.text, &poll.text] {
        let controls = html.split_once(r#"aria-controls="checks-"#).unwrap().1;
        let id = controls.split_once('"').unwrap().0;
        assert!(html.contains(&format!(r#"id="checks-{id}" hidden"#)));
        assert!(html.contains(&format!(r#"id="toggle-{id}""#)));
        assert!(html.contains(&format!(r#"id="view-{id}""#)));
        assert!(html.contains(r#"aria-label="More about API""#));
        assert!(html.contains(r#"class="check-summary""#));
    }
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/js");
    for script in [
        "bulk.js",
        "groups.js",
        "palette.js",
        "menus.js",
        "theme.js",
        "look.js",
        "fish.js",
    ] {
        let source = std::fs::read_to_string(dir.join(script)).unwrap();
        for part in source.split("getElementById(\"").skip(1) {
            let id = &part[..part.find('"').unwrap()];
            assert!(
                page.text.contains(&format!("id=\"{id}\"")),
                "{script} looks up #{id}, which the dashboard lacks"
            );
        }
    }
}

/// Filtering replaces the whole monitor list, so the scripts working on
/// it must look its elements up when used, never keep them from load.
#[test]
fn list_scripts_keep_no_elements() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/js");
    for script in ["bulk.js", "groups.js"] {
        let source = std::fs::read_to_string(dir.join(script)).unwrap();
        for line in source.lines() {
            assert!(
                !((line.starts_with("const ") || line.starts_with("let "))
                    && (line.contains("getElementById(") || line.contains("querySelector("))),
                "{script} keeps an element from load: {line}"
            );
        }
    }
}

/// The custom properties set in the first `selector {` block of app.css.
fn tokens(css: &str, selector: &str) -> std::collections::BTreeMap<String, String> {
    let open = format!("{selector} {{\n");
    let at = css
        .find(&open)
        .unwrap_or_else(|| panic!("app.css has no `{selector}` block"));
    assert_eq!(
        css.matches(&open).count(),
        1,
        "`{selector}` is defined once"
    );
    let body = &css[at + open.len()..];
    let body = &body[..body.find('}').unwrap()];
    body.lines()
        .filter_map(|line| {
            let (name, value) = line.trim().strip_suffix(';')?.split_once(": ")?;
            name.starts_with("--")
                .then(|| (name.to_owned(), value.to_owned()))
        })
        .collect()
}

/// A timestamp was clipped inside the 130px uptime columns on phones.
#[test]
fn incident_timestamps_can_wrap_in_their_own_grid() {
    let incident = include_str!("../../templates/incident.html");
    let css = include_str!("../../assets/app.css");
    assert!(incident.contains(r#"class="stats timing""#));
    assert!(css.contains(
        ".stats.timing { grid-template-columns: repeat(auto-fit, minmax(min(100%, 270px), 1fr)); }"
    ));
    assert!(css.contains(".timing .stat .v { white-space: normal; overflow-wrap: anywhere; }"));
}

/// The WCAG 2 contrast ratio of two `#rrggbb` colours, by the same
/// function that checks theme packs.
fn contrast(a: &str, b: &str) -> f64 {
    let colour = |hex: &str| {
        hex.parse::<uptimefish_core::theme::Color>()
            .unwrap_or_else(|_| panic!("{hex}"))
    };
    uptimefish_core::theme::contrast(colour(a), colour(b))
}

/// Theme packs override the Fish look's tokens with selectors that are
/// more specific than app.css's token blocks: `:root` plus two attribute
/// conditions. A new block that sets the palette with a more specific
/// selector would quietly beat every theme pack, so this lists them.
#[test]
fn theme_packs_outrank_every_token_block() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/app.css");
    let css = std::fs::read_to_string(path).unwrap().replace("\r\n", "\n");
    let mut selectors = Vec::new();
    let mut at = 0;
    for line in css.split_inclusive('\n') {
        at += line.len();
        if !line.trim_start().starts_with("--bg:") {
            continue;
        }
        let open = css[..at].rfind('{').unwrap();
        let line = css[..open].rfind('\n').unwrap();
        selectors.push(css[line + 1..open].trim().to_owned());
    }
    assert_eq!(
        selectors,
        [
            ":root",
            r#":root:not([data-theme="dark"])"#,
            r#":root[data-theme="light"]"#,
            r#":root[data-look="plain"]"#,
            r#":root[data-look="plain"]:not([data-theme="dark"])"#,
            r#":root[data-look="plain"][data-theme="light"]"#,
        ]
    );
}

/// Every text colour meets WCAG AA (4.5:1) on every background, in both
/// looks and both themes, as app.css's header promises.
#[test]
fn text_colours_meet_wcag_aa() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/app.css");
    let css = std::fs::read_to_string(path).unwrap().replace("\r\n", "\n");
    let base = tokens(&css, ":root");
    let light = tokens(&css, ":root[data-theme=\"light\"]");
    let plain = tokens(&css, ":root[data-look=\"plain\"]");
    let plain_light = tokens(&css, ":root[data-look=\"plain\"][data-theme=\"light\"]");
    // The system-preference copies match the explicit theme blocks.
    assert_eq!(
        tokens(&css, "  :root:not([data-theme=\"dark\"])"),
        light,
        "fish light"
    );
    assert_eq!(
        tokens(
            &css,
            "  :root[data-look=\"plain\"]:not([data-theme=\"dark\"])"
        ),
        plain_light,
        "plain light"
    );
    let merged = |layers: &[&std::collections::BTreeMap<String, String>]| {
        let mut all = std::collections::BTreeMap::new();
        for layer in layers {
            all.extend(layer.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
        all
    };
    let combos = [
        ("fish dark", merged(&[&base])),
        ("fish light", merged(&[&base, &light])),
        ("plain dark", merged(&[&base, &plain])),
        ("plain light", merged(&[&base, &light, &plain_light])),
    ];
    let texts = [
        "--text",
        "--text-2",
        "--muted",
        "--accent",
        "--up-text",
        "--warn-text",
        "--down-text",
        "--paused-text",
        "--maint-text",
    ];
    let backgrounds = ["--bg", "--surface", "--surface-2", "--surface-3"];
    // The uptime squares are painted in those status colours, unmixed, so
    // the 3:1 check below covers them. Their shape overlays only cut back
    // to the empty square's colour.
    let mut shaped = Vec::new();
    for (at, _) in css.match_indices(".squares .q-") {
        let rule = &css[at..at + css[at..].find('}').unwrap()];
        let paint = rule.split("background:").nth(1).unwrap().trim();
        if rule.contains("::after") {
            assert!(paint.starts_with("var(--none);"), "{rule}");
            shaped.push(&rule[".squares .q-".len()..rule.find("::after").unwrap()]);
            continue;
        }
        assert!(
            [
                "var(--up);",
                "var(--warn);",
                "var(--down);",
                "var(--maint);"
            ]
            .contains(&paint),
            "{rule}"
        );
    }
    // Every square but an all-up one carries a shape as well as a colour.
    shaped.sort_unstable();
    assert_eq!(shaped, ["down", "maint", "partial"]);
    for (combo, t) in &combos {
        let get = |name: &str| {
            t.get(name)
                .unwrap_or_else(|| panic!("{combo}: {name} is not set"))
                .as_str()
        };
        for text in texts {
            for background in backgrounds {
                let ratio = contrast(get(text), get(background));
                assert!(
                    ratio >= 4.5,
                    "{combo}: {text} on {background} is {ratio:.2}:1"
                );
            }
        }
        for background in ["--primary-bg", "--primary-hover"] {
            let ratio = contrast(get("--primary-text"), get(background));
            assert!(ratio >= 4.5, "{combo}: --primary-text on {background}");
        }
        // The focus ring is a graphic (WCAG 1.4.11, 3:1).
        for background in backgrounds {
            assert!(
                contrast(get("--focus"), get(background)) >= 3.0,
                "{combo}: --focus on {background}"
            );
        }
        // Status glyphs and the status pages' uptime squares are graphics
        // too (3:1): the shape against the page or card, and a glyph's mark
        // cut out of it in the surface colour.
        for glyph in ["--up", "--warn", "--down", "--paused", "--maint"] {
            for background in backgrounds {
                let ratio = contrast(get(glyph), get(background));
                assert!(
                    ratio >= 3.0,
                    "{combo}: {glyph} glyph on {background} is {ratio:.2}:1"
                );
            }
        }
        // The fish look's control edges (3:1, as graphics), the current
        // page's label over the highlighter, and the solid buttons' labels
        // at rest, hovered and pressed.
        if combo.starts_with("fish") {
            for background in backgrounds {
                assert!(
                    contrast(get("--border-strong"), get(background)) >= 3.0,
                    "{combo}: --border-strong on {background}"
                );
            }
            assert!(contrast(get("--text"), get("--hi")) >= 4.5, "{combo}: --hi");
            let buttons = [
                ("--primary-text", "--primary-active"),
                ("--text", "--btn-bg"),
                ("--text", "--btn-hover"),
                ("--text", "--btn-active"),
                ("--text-2", "--btn-bg"),
                ("--muted", "--btn-bg"),
                ("--danger-text", "--danger-bg"),
                ("--danger-text", "--danger-hover"),
                ("--danger-text", "--danger-active"),
                // The incident ribbon: the page colour on a down chip.
                ("--bg", "--down"),
            ];
            for (label, fill) in buttons {
                let ratio = contrast(get(label), get(fill));
                assert!(ratio >= 4.5, "{combo}: {label} on {fill} is {ratio:.2}:1");
            }
            // The secondary buttons' edges against the page (3:1).
            for background in backgrounds {
                assert!(
                    contrast(get("--btn-edge"), get(background)) >= 3.0,
                    "{combo}: --btn-edge on {background}"
                );
            }
        }
        // Plain's early-web touches: visited links, the grey bevelled
        // buttons' labels, and the sunken fields' edges (3:1, as graphics).
        if combo.starts_with("plain") {
            for background in backgrounds {
                let ratio = contrast(get("--visited"), get(background));
                assert!(ratio >= 4.5, "{combo}: --visited on {background}");
                assert!(
                    contrast(get("--border-strong"), get(background)) >= 3.0,
                    "{combo}: --border-strong on {background}"
                );
            }
            for label in ["--bevel-text", "--bevel-danger"] {
                let ratio = contrast(get(label), get("--bevel"));
                assert!(ratio >= 4.5, "{combo}: {label} on --bevel is {ratio:.2}:1");
            }
            assert!(
                contrast(get("--bevel"), get("--bevel-text")) >= 4.5,
                "{combo}: the look switch's chosen side"
            );
        }
    }
    assert!((contrast("#000000", "#ffffff") - 21.0).abs() < 1e-9);
}

/// Basic's later, narrower rules must win over its shared ones: a focused
/// Theme or Look choice stays black on grey (the menu's navy highlight is
/// white text), a field with an error keeps its red edge, and danger
/// buttons keep their dark red label at rest.
#[test]
fn basic_states_keep_their_own_colours() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/app.css");
    let css = std::fs::read_to_string(path).unwrap();
    let rule = |selector: &str| -> String {
        let at = css
            .find(&format!("{selector} {{"))
            .unwrap_or_else(|| panic!("no rule for {selector}"));
        let body = &css[at + selector.len()..];
        body[..body.find('}').unwrap()].to_string()
    };
    let highlight = ":root[data-look=\"plain\"] :is(.menu-item, .notif-list a, .palette-list a):is(:hover, :focus-visible, [aria-selected=\"true\"])";
    assert!(rule(highlight).contains("color: var(--primary-text) !important"));
    let choice =
        rule(":root[data-look=\"plain\"] .theme-switch .menu-item:is(:hover, :focus-visible)");
    assert!(choice.contains("background: var(--bevel)"), "{choice}");
    assert!(
        choice.contains("color: var(--bevel-text) !important"),
        "{choice}"
    );
    assert!(
        css.find(highlight).unwrap()
            < css
                .find(".theme-switch .menu-item:is(:hover, :focus-visible)")
                .unwrap(),
        "the choice rule comes after the highlight"
    );

    // At rest as well as hovered or focused: the rule's selector list
    // starts with the resting field.
    let error = rule(
        ":root[data-look=\"plain\"] .has-error :is(input, select, textarea), \
         :root[data-look=\"plain\"] .has-error :is(input, select, textarea):is(:hover, :focus-visible)",
    );
    assert!(error.contains("border-color: var(--down)"), "{error}");
    let fields = css
        .find(":root[data-look=\"plain\"] :is(input[type=\"text\"]")
        .unwrap();
    let focus = css
        .find(":root[data-look=\"plain\"] :is(input, select, textarea):focus-visible")
        .unwrap();
    let errors = css.find(":root[data-look=\"plain\"] .has-error").unwrap();
    assert!(
        fields < errors && focus < errors,
        "the error edge comes after the field rules"
    );

    // The shared bevel rule's :is() takes the specificity of its most
    // specific entry, `.menu > summary.avatar-button` (0,2,1), so the
    // danger rule names the element as well to outrank it.
    let danger =
        rule(":root[data-look=\"plain\"] :is(a, button).button:is(.danger, .danger-outline)");
    assert!(danger.contains("color: var(--bevel-danger)"), "{danger}");
    let bevel = css
        .find(":root[data-look=\"plain\"] :is(.button, .button.subtle")
        .unwrap();
    assert!(bevel < css.find(":is(a, button).button:is(.danger").unwrap());
}

/// The incident ribbon's count was painted in the link colour, because the
/// shared link rule (`main a:not(…)`, 0,4,2) outranked the fish ribbon rule
/// (0,4,1): 1.8:1 on orange in dark and 1.27:1 in light. It is now a solid
/// down chip in the page colour, under a selector that outranks the link
/// rule (0,5,2), and its contrast is checked with the other tokens.
#[test]
fn the_incident_ribbon_is_a_readable_chip() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/app.css");
    let css = std::fs::read_to_string(path).unwrap();
    let selector = ":root:not([data-look=\"plain\"]) main .incident-note a.signal.signal {";
    let at = css.find(selector).expect("the ribbon rule");
    let rule = &css[at..at + css[at..].find('}').unwrap()];
    assert!(
        rule.contains("background: var(--down); color: var(--bg);"),
        "{rule}"
    );
    assert!(css.contains("main a:not(.button):not(.chip):not(.row-link):not(.toggle-button) {"));
    // The old cut-out ribbon and the double rules are gone.
    assert!(!css.contains("a.signal::before"));
    assert!(!css.contains("4px double"));
}

/// Review fixes: the chosen range keeps an edge as well as a fill, a
/// monitor's name keeps its room where the row runs short, and quick search
/// shows where focus is.
#[test]
fn the_clean_fish_look_keeps_its_cues() {
    let css = include_str!("../../assets/app.css");
    let rule = |selector: &str| {
        let at = css.find(selector).unwrap_or_else(|| panic!("{selector}"));
        &css[at..at + css[at..].find('}').unwrap()]
    };
    // The selected segment's fill alone is under 3:1 against its card.
    let chosen = rule(".segmented a[aria-current=\"true\"]) {");
    assert!(
        chosen.contains("box-shadow: inset 0 0 0 1px var(--text);"),
        "{chosen}"
    );
    // The glyph carries a row's status, and the words stay out of the
    // name's way. Forced colours would drop the glyph's fills, so it is drawn
    // in system colours there.
    assert!(css.contains(
        ".row-pill, :root:not([data-look=\"plain\"]) .badge.row-pill { display: none; }"
    ));
    let at = css
        .find("@media (forced-colors: active) {")
        .expect("forced colours");
    let forced = &css[at..at + css[at..].find("\n}").unwrap()];
    for line in [
        ":root:not([data-look=\"plain\"]) .dot { forced-color-adjust: none; background: CanvasText; box-shadow: none; }",
        ":root:not([data-look=\"plain\"]) .dot::after { background: Canvas; }",
    ] {
        assert!(forced.contains(line), "{forced}");
    }
    assert!(!forced.contains("row-pill"), "{forced}");
    let at = css.find("@media (max-width: 1200px) {\n  :root:not([data-look=\"plain\"]) .name-cell .cell { gap: 5px; }").expect("the narrow row");
    let narrow = &css[at..at + css[at..].find("\n}").unwrap()];
    for line in [
        ".mtable td.name-cell { padding-right: var(--s2); }",
        ".name-cell .tag { padding: 0 4px; }",
        ".name-cell .row-tags { max-width: 22%; }",
    ] {
        assert!(narrow.contains(line), "{line}");
    }
    // On phones a long name wraps rather than being cut short.
    let at = css.find("@media (max-width: 720px) {\n  :root:not([data-look=\"plain\"]) .mtable .name-cell .cell { gap: 4px; }").expect("the phone row");
    let phone = &css[at..at + css[at..].find("\n}").unwrap()];
    assert!(
        phone.contains(
            ".mtable .name-cell .row-link { white-space: normal; overflow-wrap: break-word; }"
        ),
        "{phone}"
    );
    // The field hides its own outline, so its row shows the ring.
    assert!(css.contains(".palette-input:has(input:focus-visible) { outline: 2px solid var(--focus); outline-offset: -2px; }"));
}

/// The fish look is flat and needs nothing from another site: no blurred,
/// glowing or graded fills, and its one font is bundled.
#[test]
fn the_fish_look_is_flat_and_self_hosted() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/app.css");
    let css = std::fs::read_to_string(path).unwrap();
    for banned in [
        "radial-gradient",
        "drop-shadow",
        "text-shadow",
        "url(http",
        "fonts.googleapis",
        "@import",
    ] {
        assert!(!css.contains(banned), "{banned}");
    }
    // Only the select's arrow, which predates the looks, is drawn with a
    // linear gradient.
    assert_eq!(css.matches("linear-gradient").count(), 2);
    // Plain's frosted top bar and the down symbol's halo are off in fish.
    assert!(css.contains(":root:not([data-look=\"plain\"]) .topbar { background: var(--bg); border-bottom-color: transparent; backdrop-filter: none; }"));
    assert!(css.contains(":root:not([data-look=\"plain\"]) .dot-down { box-shadow: none; }"));
    // Both looks use the system's fonts; the wordmark is drawn, not set.
    assert!(!css.contains("@font-face"));
    // The wordmark takes its colours from the look, never fixed ones, and
    // its body is edged in navy on a light page.
    let icons = include_str!("../../templates/icons.html");
    let mark = &icons[icons.find("{% macro wordmark(class) %}").unwrap()..];
    let mark = &mark[..mark.find("{% endmacro %}").unwrap()];
    assert!(!mark.contains("fill=\"#"), "{mark}");
    assert!(!mark.contains("stroke=\"#"), "{mark}");
    assert!(css.contains(".logo .wm-body { fill: var(--mark-body); stroke: var(--mark-edge); }"));
}

/// Marks a monitor down, as the engine would after failed checks.
async fn mark_down(app: &App, id: uptimefish_core::MonitorId) {
    app.results(id, 5, false).await;
    app.store
        .save_state(
            id,
            &MonitorState {
                status: Status::Down,
                consecutive_failures: 5,
                since: Some(app.now()),
                outage_since: Some(app.now()),
                last_failure_at: Some(app.now()),
            },
        )
        .await
        .unwrap();
}

/// The aquarium is decoration under every signed-in page, and its sea
/// follows the monitors on the dashboard: down outranks maintenance.
#[tokio::test]
async fn the_aquarium_follows_the_monitors() {
    let (app, owner, paths) = seeded().await;
    for path in paths.iter().filter(|path| *path != "/no-such-page") {
        let page = app.get(path).cookie(&owner).send().await;
        assert_eq!(page.text.matches("id=\"aquarium\"").count(), 1, "{path}");
        assert!(
            page.text.contains(
                "<div class=\"aquarium fish-aquarium\" id=\"aquarium\" aria-hidden=\"true\">"
            ),
            "{path}"
        );
        // The boat and gulls that move, and no fish under them.
        assert!(
            page.text
                .contains("<g class=\"boat\" transform=\"translate(735 64) rotate(-5)\"")
                && page.text.contains("<path class=\"gulls\""),
            "{path}"
        );
        assert!(!page.text.contains("class=\"doodle"), "{path}");
    }
    // `seeded` has one monitor down. The dashboard counts it as it renders,
    // so its mood is known, with no timer of its own: the table's poll
    // refreshes it.
    let dashboard = app.get("/").cookie(&owner).send().await;
    assert_eq!(mood(&dashboard.text), Some(("down", None)));
    // The table's refresh carries the mood out of band, so the two agree.
    let rows = app.get("/fragments/monitors").cookie(&owner).send().await;
    rows.ok();
    assert!(
        rows.text
            .contains("<span id=\"fish-mood\" class=\"fish-mood\" data-sea=\"down\"")
    );
    assert!(rows.text.contains(
        "<span id=\"fish-mood\" class=\"fish-mood\" data-sea=\"down\" hx-swap-oob=\"true\" hidden>"
    ));
    // A filter that hides the down monitor does not calm the sea.
    let filtered = app.get("/?status=up").cookie(&owner).send().await;
    assert_eq!(mood(&filtered.text), Some(("down", None)));
    // Other pages fetch the account's mood once loaded, then poll it; the
    // poll's answer polls on without loading again.
    let other = app.get("/incidents").cookie(&owner).send().await;
    assert_eq!(
        mood(&other.text),
        Some(("unknown", Some("load, every 30s, refresh-mood")))
    );
    let fetched = app.get("/fragments/mood").cookie(&owner).send().await;
    fetched.ok();
    assert_eq!(
        mood(&fetched.text),
        Some(("down", Some("every 30s, refresh-mood")))
    );
    assert!(!fetched.text.contains("hx-swap-oob"));
    let css = std::str::from_utf8(
        assets::ASSETS
            .iter()
            .find(|a| a.name == "app.css")
            .unwrap()
            .bytes,
    )
    .unwrap();
    for rule in [
        ".aquarium .boat { transform-box: view-box; transform-origin: 0 0; animation: boat-rock",
        "  .aquarium * { animation: none !important; }",
    ] {
        assert!(css.contains(rule), "{rule}");
    }
    // No fish swims, wiggles or rests in the sea, and the sea's state
    // draws nothing: it only badges the favicon.
    for gone in [
        "fish-travel",
        "fish-drift",
        "tail-wiggle",
        "is-feeding",
        "fish-track",
        "swimmer",
        ".fish-mood[",
    ] {
        assert!(!css.contains(gone), "{gone}");
    }
    // The boat's keyframes start where its transform attribute puts it, so
    // reduced motion, which drops the animation, shows the same boat.
    assert!(css.contains("0%, 100% { transform: translate(735px, 64px) rotate(-5deg); }"));
    // The mood no longer comes from the notification menu's recent eight.
    assert!(!css.contains("notif-indicator"));
    // The sea is the page's footer, never fixed over the content.
    let aquarium = &css[css.find("\n.aquarium {").unwrap()..];
    let aquarium = &aquarium[..aquarium.find('}').unwrap()];
    assert!(aquarium.contains("position: relative"), "{aquarium}");
    assert!(!aquarium.contains("fixed"), "{aquarium}");
    assert!(!css.contains("padding-bottom: var(--sea-band)"));
    assert!(
        dashboard.text.find("</main>").unwrap() < dashboard.text.find("id=\"aquarium\"").unwrap()
    );
    // Nothing turns.
    for turn in ["rotateY", "scaleX(-1)", "fish-turn"] {
        assert!(!css.contains(turn), "{turn}");
    }
    // Plain keeps the markup, so switching back needs no reload; CSS hides it.
    let plain = app
        .get("/")
        .cookie(&owner)
        .with_cookie("uf_look=plain")
        .send()
        .await;
    assert!(plain.text.contains("id=\"aquarium\""));
    // Signed-out pages get the sea without the account's state, and no
    // fish.
    let login = app.get("/login").send().await;
    assert!(login.text.contains("id=\"aquarium\""));
    assert!(!login.text.contains("id=\"fish-mood\""));
    assert!(!login.text.contains("class=\"doodle"));
}

/// The account's sea on a page: its state and its poll trigger, if it
/// polls.
fn mood(page: &str) -> Option<(&str, Option<&str>)> {
    let at = page.find("id=\"fish-mood\"")?;
    let tag = &page[at..at + page[at..].find('>')?];
    let attr = |name: &str| {
        let key = format!("{name}=\"");
        let start = tag.find(&key)? + key.len();
        Some(&tag[start..start + tag[start..].find('"')?])
    };
    Some((attr("data-sea")?, attr("hx-trigger")))
}

/// The mood every signed-in page fetches.
async fn fetched_mood(app: &App, owner: &str) -> String {
    let page = app.get("/fragments/mood").cookie(owner).send().await;
    page.ok();
    mood(&page.text).unwrap().0.to_owned()
}

#[tokio::test]
async fn the_sea_is_calm_or_in_maintenance() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let db = app
        .http_monitor(account, "Database", "https://db.example/")
        .await;
    app.results(db, 10, true).await;
    let calm = app.get("/").cookie(&owner).send().await;
    assert_eq!(mood(&calm.text).unwrap().0, "calm");
    assert_eq!(fetched_mood(&app, &owner).await, "calm");
    let saved = app
        .post("/maintenance")
        .cookie(&owner)
        .form(&[
            ("title", "Upgrade"),
            ("description", ""),
            ("starts_at", "2026-01-01T00:00"),
            ("ends_at", "2026-01-01T01:00"),
            ("monitor", &db.get().to_string()),
        ])
        .send()
        .await;
    assert_eq!(saved.redirect(), Some("/maintenance"), "{}", saved.text);
    let maint = app.get("/").cookie(&owner).send().await;
    assert_eq!(mood(&maint.text).unwrap().0, "maint");
    // Asleep on every page, not only the dashboard: other pages fetch it.
    let other = app.get("/channels").cookie(&owner).send().await;
    assert_eq!(
        mood(&other.text),
        Some(("unknown", Some("load, every 30s, refresh-mood")))
    );
    assert_eq!(fetched_mood(&app, &owner).await, "maint");
    let web = app
        .http_monitor(account, "Website", "https://example.com/")
        .await;
    mark_down(&app, web).await;
    let down = app.get("/").cookie(&owner).send().await;
    assert_eq!(mood(&down.text).unwrap().0, "down");
    assert_eq!(fetched_mood(&app, &owner).await, "down");
}

/// The mood poll is background traffic: a tab left open on any page still
/// signs out at the idle deadline, while a person clicking around stays in.
#[tokio::test]
async fn mood_polls_never_keep_an_idle_session_alive() {
    let app = app().await;
    let idle = app.setup().await;
    let busy = app.login(OWNER).await;
    let day = std::time::Duration::from_secs(24 * 3600);
    for _ in 0..6 {
        app.clock.advance(day);
        let polled = app
            .get("/fragments/mood")
            .cookie(&idle)
            .header("hx-request", "true")
            .send()
            .await;
        polled.ok();
        app.get("/account").cookie(&busy).send().await.ok();
    }
    // Seven days and a minute after its last real request.
    app.clock.advance(day + std::time::Duration::from_secs(60));
    let polled = app
        .get("/fragments/mood")
        .cookie(&idle)
        .header("hx-request", "true")
        .send()
        .await;
    assert_eq!(polled.status, StatusCode::UNAUTHORIZED);
    assert_eq!(polled.header("hx-redirect"), Some("/login"));
    let page = app.get("/account").cookie(&idle).send().await;
    assert!(page.redirect().is_some_and(|to| to.starts_with("/login")));
    // The session that loaded pages is still signed in.
    app.get("/account").cookie(&busy).send().await.ok();
}

/// The fish worries while any monitor is down, however many incidents have
/// opened and closed since: the mood reads the monitors, not the eight most
/// recent incidents. The notification menu finds the outage as well.
#[tokio::test]
async fn an_old_outage_still_worries_the_fish() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let old = app
        .http_monitor(account, "Old outage", "https://old.example/")
        .await;
    app.incident(old).await;
    let up = MonitorState {
        status: Status::Up,
        consecutive_failures: 0,
        since: Some(app.now()),
        outage_since: None,
        last_failure_at: None,
    };
    for n in 0..9_i64 {
        let flaky = app
            .http_monitor(account, &format!("Flaky {n}"), "https://flaky.example/")
            .await;
        let at = Timestamp::from_unix_millis(app.now().as_unix_millis() - 300_000 + n * 1_000);
        app.store
            .open_incident(
                &Incident {
                    monitor: flaky,
                    started_at: at,
                    resolved_at: None,
                    cause: Failure::Status { code: 503 },
                },
                &MonitorState {
                    status: Status::Down,
                    consecutive_failures: 3,
                    since: Some(at),
                    outage_since: Some(at),
                    last_failure_at: Some(at),
                },
                None,
            )
            .await
            .unwrap();
        app.store
            .resolve_incident(flaky, app.now(), &up, None)
            .await
            .unwrap()
            .0
            .unwrap();
    }
    // The newest eight are all resolved, but the old outage is open.
    let bell = app
        .get("/fragments/notifications")
        .cookie(&owner)
        .send()
        .await;
    assert!(bell.text.contains("Old outage"));
    assert_eq!(fetched_mood(&app, &owner).await, "down");
}

/// The fish look's words appear only in quiet places, and plain keeps the
/// neutral ones.
#[tokio::test]
async fn quiet_places_speak_fish_only_in_the_fish_look() {
    let app = app().await;
    let owner = app.setup().await;
    let get = |path: &'static str, plain: bool| {
        let call = app.get(path).cookie(&owner);
        let call = if plain {
            call.with_cookie("uf_look=plain")
        } else {
            call
        };
        call.send()
    };
    // Both looks' words and pictures are in the page, each marked for CSS
    // to show in its own look, so switching the look needs no reload.
    let cases = [
        (
            "/",
            "<span class=\"fish-only\">Your tank is empty</span>",
            "<span class=\"plain-only\">No monitors yet</span>",
        ),
        (
            "/incidents",
            "<span class=\"fish-only\">Calm waters</span>",
            "<span class=\"plain-only\">No incidents</span>",
        ),
        (
            "/no-such-page",
            "<h1 class=\"fish-only\">This page swam off</h1>",
            "<h1 class=\"plain-only\">Not found</h1>",
        ),
    ];
    // Both looks show the same plain icon: the old doodles are gone.
    for (path, fish, plain) in cases {
        for look in [false, true] {
            let page = get(path, look).await;
            assert!(page.text.contains(fish), "{path}");
            assert!(page.text.contains(plain), "{path}");
            assert!(page.text.contains("<span class=\"empty-icon\">"), "{path}");
        }
    }
    for path in ["/channels", "/status-pages", "/maintenance"] {
        let page = get(path, true).await;
        assert!(page.text.contains("<span class=\"empty-icon\">"), "{path}");
    }
    let css = std::str::from_utf8(
        assets::ASSETS
            .iter()
            .find(|a| a.name == "app.css")
            .unwrap()
            .bytes,
    )
    .unwrap();
    assert!(css.contains(
        ":root[data-look=\"plain\"] .fish-only, :root:not([data-look=\"plain\"]) .plain-only { display: none !important; }"
    ));
    // Loading says so in words as well as dots.
    let page = get("/", false).await;
    assert!(
        page.text
            .contains("role=\"status\"><span class=\"loader\" aria-hidden=\"true\">")
    );
    assert!(
        page.text
            .contains("<span class=\"visually-hidden\">Loading</span>")
    );
    // Errors other than a 404 stay neutral in either look.
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;
    let forbidden = app.get("/users/new").cookie(&viewer).send().await;
    assert_eq!(forbidden.status, StatusCode::FORBIDDEN);
    assert!(!forbidden.text.contains("swam"));
}

/// The fish look's older decorations are gone: the fish peeking over the
/// login card, the 404's lost fish, empty fishbowls, bubbles, the water in
/// uptime cards and the bursts on recovered rows. The fish under the boat
/// and the boat itself are what remain.
#[tokio::test]
async fn the_old_fish_decorations_are_gone() {
    let (app, owner, paths) = seeded().await;
    let css = std::str::from_utf8(
        assets::ASSETS
            .iter()
            .find(|a| a.name == "app.css")
            .unwrap()
            .bytes,
    )
    .unwrap();
    let js = std::str::from_utf8(
        assets::ASSETS
            .iter()
            .find(|a| a.name == "fish.js")
            .unwrap()
            .bytes,
    )
    .unwrap();
    let gone = [
        "peek-fish",
        "lost-fish",
        "fish-art",
        "bubbles",
        "recovered",
        "class=\"water",
        "auth-stack",
        "fish-track",
        "swimmer",
        "pellet",
        "data-feed-fish",
        "Feed the fish",
    ];
    for old in gone {
        assert!(!css.contains(old), "app.css {old}");
        assert!(!js.contains(old), "fish.js {old}");
    }
    assert!(!css.contains("loader-rise"));
    for path in &paths {
        let page = app.get(path).cookie(&owner).send().await;
        for old in gone {
            assert!(!page.text.contains(old), "{path} {old}");
        }
    }
    // The uptime cards keep their figures without the water.
    let monitor = paths
        .iter()
        .find(|path| {
            path.starts_with("/monitors/") && !path.ends_with("/edit") && *path != "/monitors/new"
        })
        .unwrap();
    let page = app.get(monitor).cookie(&owner).send().await;
    let card = "<div class=\"stat\"><span class=\"micro\">Uptime 24h</span><span class=\"v\">";
    let at = page.text.find(card).expect("uptime card") + card.len();
    assert!(page.text[at..].split('<').next().unwrap().ends_with('%'));
    // The signed-out forms: login, and first-run setup on a new install.
    let fresh = crate::harness::app().await;
    for (on, path) in [(&app, "/login"), (&fresh, "/setup")] {
        let page = on.get(path).send().await;
        page.ok();
        for old in gone {
            assert!(!page.text.contains(old), "{path} {old}");
        }
        assert!(!page.text.contains("class=\"doodle"), "{path}");
    }
}

/// Fixes from a design review of the whole app, which nothing else pins.
#[tokio::test]
async fn design_review_fixes_hold() {
    let (app, owner, _) = seeded().await;
    let css = std::str::from_utf8(
        assets::ASSETS
            .iter()
            .find(|a| a.name == "app.css")
            .unwrap()
            .bytes,
    )
    .unwrap();
    let rule = |selector: &str| -> &str {
        let at = css
            .find(&format!("\n{selector} {{"))
            .unwrap_or_else(|| panic!("no rule for {selector}"));
        let body = &css[at..];
        &body[..body.find('}').unwrap()]
    };
    // The top bar's links scroll inside a box that would clip their focus
    // rings, so it pads them room and takes it back.
    let nav = rule(".nav");
    assert!(nav.contains("padding: 4px; margin: -4px;"), "{nav}");
    // So do the narrower layouts, which move the links to their own row.
    assert!(css.contains(
        "  .topbar-inner > .nav { order: 3; flex: 1 0 100%; margin: -4px calc(-1 * var(--s2)) 0 calc(-1 * var(--s3)); padding: 4px var(--s2) var(--s2); }"
    ));
    assert!(css.contains("  .topbar-inner > .nav { margin: -4px -4px 0; padding-inline: 4px; }"));
    assert!(!css.contains(".topbar-inner > .nav { margin: 0;"));
    // Fields side by side keep their own height.
    assert!(rule(".field").contains("align-content: start"));
    // The bulk bar's select is as tall as its small buttons.
    assert!(rule(".bulkbar select").contains("height: 30px; min-height: 30px;"));
    assert!(rule(".button.small").contains("min-height: 30px;"));
    // uPlot's stylesheet loads after ours, so the chart's font outranks it.
    assert!(css.contains("\n.uplot.uplot { font-family: var(--font);"));
    // Stacked tables' labels are in the page's font, not a figure's.
    assert!(css.contains(
        "table.stacked td[data-label]::before { content: attr(data-label); color: var(--muted); font-family: var(--font);"
    ));

    // The Group toggle is a link, which cannot be pressed: its state is in
    // its name and a class, never aria-pressed.
    let grouped = app.get("/").cookie(&owner).send().await;
    grouped.ok();
    assert!(
        grouped
            .text
            .contains("<a class=\"toggle-button is-on\" href=\"")
    );
    assert!(grouped.text.contains("aria-label=\"Group monitors: on\""));
    let flat = app.get("/?flat=1").cookie(&owner).send().await;
    flat.ok();
    assert!(flat.text.contains("<a class=\"toggle-button\" href=\""));
    assert!(flat.text.contains("aria-label=\"Group monitors: off\""));
    for page in [&grouped, &flat] {
        let toggle = &page.text[page.text.find("class=\"toggle-button").unwrap()..];
        let toggle = &toggle[..toggle.find('>').unwrap()];
        assert!(!toggle.contains("aria-pressed"), "{toggle}");
    }
    assert!(!css.contains(".toggle-button[aria-pressed"));

    // A form that comes back with errors can take focus at its notice, and
    // forms.js moves focus there or to the first invalid field.
    let invalid = app
        .post("/monitors")
        .cookie(&owner)
        .form(&[
            ("name", ""),
            ("type", "http"),
            ("interval", "5"),
            ("timeout", "10"),
            ("failure_threshold", "1"),
            ("url", "not a url"),
        ])
        .send()
        .await;
    assert_eq!(invalid.status.as_u16(), 422);
    assert!(invalid.text.contains(
        "<div class=\"notice error\" role=\"alert\" tabindex=\"-1\">Please correct the fields marked below.</div>"
    ));
    assert!(invalid.text.contains("aria-invalid=\"true\""));
    let js = std::str::from_utf8(
        assets::ASSETS
            .iter()
            .find(|a| a.name == "forms.js")
            .unwrap()
            .bytes,
    )
    .unwrap();
    assert!(js.contains("document.querySelector('main [aria-invalid=\"true\"]')"));
    assert!(js.contains("verb !== \"post\""));
    // htmx scrolls a boosted swap to the top as it settles, so the field is
    // focused and scrolled to a frame later.
    // Only afterSettle comes after that scroll is queued: afterSwap, or
    // focusing outside the frame, lands the field off screen again.
    assert_eq!(js.matches("addEventListener(").count(), 1);
    assert!(js.contains("document.addEventListener(\"htmx:afterSettle\", (event) => {"));
    for early in ["htmx:afterSwap", "htmx:beforeSwap", "htmx:load"] {
        assert!(!js.contains(early), "{early}");
    }
    let frame = &js[js
        .find("requestAnimationFrame(() => {")
        .expect("a frame later")..];
    let frame = &frame[..frame.find("\n  });").unwrap()];
    assert!(
        frame.contains("target.focus({ preventScroll: true });"),
        "{frame}"
    );
    assert!(
        frame.contains("target.scrollIntoView({ block: \"center\" });"),
        "{frame}"
    );
    assert_eq!(
        js.matches(".focus(").count(),
        1,
        "focus moves only in the frame"
    );
}
