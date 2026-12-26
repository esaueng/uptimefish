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

/// Every page has the wordmark and one favicon. The look some browsers still
/// have in a cookie, from when there were two, changes nothing.
#[tokio::test]
async fn every_page_has_the_mark_and_ignores_the_old_look_cookie() {
    let (app, owner, paths) = seeded().await;
    for path in &paths {
        let page = app.get(path).cookie(&owner).send().await;
        let old = app
            .get(path)
            .cookie(&owner)
            .with_cookie("uf_look=plain")
            .send()
            .await;
        assert_eq!(old.status, page.status, "{path}");
        for page in [&page, &old] {
            assert!(page.text.contains("<html lang=\"en\">"), "{path}");
            assert!(
                page.text.contains(&icon_link("favicon.svg"))
                    || page.text.contains(&icon_link("favicon-down.svg")),
                "{path}"
            );
            assert!(
                page.text.contains(
                    "<svg class=\"logo masthead\" viewBox=\"0 0 460 140\" role=\"img\" aria-label=\"Uptime Fish\""
                ),
                "{path}"
            );
        }
    }
}

/// The `<link rel="icon">` tag for the favicon called `name`.
fn icon_link(name: &str) -> String {
    format!(
        "<link rel=\"icon\" href=\"{}\"",
        uptimefish_web::assets::url(name)
    )
}

/// The favicon gains a red badge while a monitor is down.
#[tokio::test]
async fn the_dashboard_favicon_shows_a_monitor_down() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let id = app
        .http_monitor(account, "Website", "https://example.com/")
        .await;
    app.results(id, 10, true).await;
    app.store
        .save_state(
            id,
            &MonitorState {
                status: Status::Up,
                consecutive_failures: 0,
                since: Some(app.now()),
                outage_since: None,
                last_failure_at: None,
            },
        )
        .await
        .unwrap();
    let calm = app.get("/").cookie(&owner).send().await;
    assert!(calm.text.contains(&icon_link("favicon.svg")));
    // The page renders the headline in place (out of band only in the
    // poll) and tells the favicon script nothing is down.
    assert!(
        calm.text
            .contains("<div id=\"incident-banner\">\n<h1>Your monitor is up</h1>")
    );
    assert!(!calm.text.contains("hx-swap-oob"));
    assert!(calm.text.contains("data-down=\"false\""));
    // Each row's symbol is named, and says its status to the scripts.
    assert!(calm.text.contains("role=\"img\" aria-label=\"Up\""));
    assert!(calm.text.contains("data-status=\"up\""));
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
    // The headline counts what is down and names it, and the row says so
    // in words.
    let headline = "<h1>1 monitor is down</h1>";
    assert!(down.text.contains(headline));
    assert!(down.text.contains(&format!(
        "<a class=\"link\" id=\"down-{id}\" href=\"/monitors/{id}\">Website</a> <time",
    )));
    assert!(down.text.contains("role=\"img\" aria-label=\"Down\""));
    assert!(down.text.contains("data-status=\"down\""));
    assert!(down.text.contains("data-down=\"true\""));
    // Filtering swaps #monitors from the full page, and htmx runs
    // out-of-band swaps before it selects, so the filtered page carries
    // exactly one headline, in place, outside what the filter replaces. The
    // poll that follows carries it out of band, with the favicon's down
    // flag.
    let filtered = app.get("/?status=up").cookie(&owner).send().await;
    assert_eq!(filtered.text.matches("id=\"incident-banner\"").count(), 1);
    assert!(filtered.text.contains(headline));
    assert!(!filtered.text.contains("hx-swap-oob"));
    let monitors = filtered.text.find("<div id=\"monitors\" ").unwrap();
    let banner = filtered.text.find("id=\"incident-banner\"").unwrap();
    assert!(
        banner < monitors,
        "a filter replaces #monitors, never the headline"
    );
    let rows = app
        .get("/fragments/monitors?status=up")
        .cookie(&owner)
        .send()
        .await;
    assert!(rows.text.contains(&format!(
        "<div id=\"incident-banner\" hx-swap-oob=\"true\">\n{headline}"
    )));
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
    let page = app.get("/status/acme").send().await;
    let themed = app
        .get("/status/acme")
        .with_cookie("uf_theme=light; uf_look=plain")
        .send()
        .await;
    page.ok();
    assert_eq!(page.text, themed.text, "shared caches keep one copy");
    assert!(page.text.contains("<html lang=\"en\">"));
    assert!(page.text.contains(&icon_link("favicon.svg")));
    assert!(page.text.contains("/theme-init.js\"></script>"));
    assert!(page.text.contains("data-theme-toggle"));
    assert!(page.text.contains("data-relative"), "a live updated time");
    // The header is the page's own title, with no mark; the footer is
    // "Powered by" and the Uptime Fish wordmark.
    assert!(!page.text.contains("class=\"doodle"));
    assert!(!page.text.contains("class=\"brand-mark"));
    assert!(page.text.contains(
        "<footer class=\"sp-foot\"><span>Powered by</span><svg class=\"logo sp-foot-mark\" viewBox=\"0 0 460 140\" role=\"img\" aria-label=\"Uptime Fish\""
    ));
    for dashboard_only in ["id=\"aquarium\"", "hx-", "htmx", "fish.js"] {
        assert!(!page.text.contains(dashboard_only), "{dashboard_only}");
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
        // A healthy check fills the strip's height and a failed one is a
        // stub, so they differ without their colours.
        // The monitor's page has a key to them as well.
        let strip = page.text.split_once("<svg class=\"strip\"").unwrap().1;
        let strip = strip.split_once("</svg>").unwrap().0;
        assert_eq!(strip.matches(r#"width="4" height="18""#).count(), 1);
        assert_eq!(strip.matches(r#"class="s-down" x="#).count(), 5);
        assert_eq!(strip.matches(r#"width="4" height="7""#).count(), 5);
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
        assert!(html.contains(r#"aria-label="More about API""#));
    }
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/js");
    for script in [
        "bulk.js",
        "groups.js",
        "filters.js",
        "palette.js",
        "menus.js",
        "theme.js",
        "fish.js",
        "toast.js",
        "actions.js",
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
    for script in [
        "bulk.js",
        "groups.js",
        "filters.js",
        "toast.js",
        "actions.js",
    ] {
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

/// The custom properties app.css sets in its `selector {` blocks, later
/// ones winning, as in a browser.
fn tokens(css: &str, selector: &str) -> std::collections::BTreeMap<String, String> {
    let open = format!("\n{selector} {{\n");
    let mut found = std::collections::BTreeMap::new();
    for (at, _) in css.match_indices(&open) {
        let body = &css[at + open.len()..];
        let body = &body[..body.find('}').unwrap()];
        found.extend(body.lines().filter_map(|line| {
            let (name, value) = line.trim().strip_suffix(';')?.split_once(": ")?;
            name.starts_with("--")
                .then(|| (name.to_owned(), value.to_owned()))
        }));
    }
    assert!(!found.is_empty(), "app.css has no `{selector}` block");
    found
}

/// A lost closing brace puts every rule after it inside one media query,
/// which still parses. Outside its block, a rule starts in the first
/// column, so a nested one there means a brace is missing.
#[test]
fn the_stylesheet_closes_every_block() {
    let css = include_str!("../../assets/app.css");
    let mut depth = 0_i32;
    let mut comment = false;
    for (number, line) in css.lines().enumerate() {
        let starts_inside = comment;
        let mut code = String::new();
        let mut rest = line;
        while !rest.is_empty() {
            let (mark, next) = if comment { ("*/", false) } else { ("/*", true) };
            let (part, after) = rest.split_once(mark).unwrap_or((rest, ""));
            if !comment {
                code.push_str(part);
            }
            if part.len() == rest.len() {
                break;
            }
            comment = next;
            rest = after;
        }
        if !starts_inside && code.starts_with(|c: char| !c.is_whitespace() && c != '}') {
            assert_eq!(depth, 0, "app.css:{}: {line}", number + 1);
        }
        depth += i32::try_from(code.matches('{').count()).unwrap();
        depth -= i32::try_from(code.matches('}').count()).unwrap();
        assert!(depth >= 0, "app.css:{}: {line}", number + 1);
    }
    assert_eq!(depth, 0);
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

/// Theme packs override the Fish theme's tokens with selectors that are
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
        let selector = css[line + 1..open].trim();
        selectors.push(selector.to_owned());
    }
    assert_eq!(
        selectors,
        [
            ":root, .scheme-dark",
            r#":root:not([data-theme="dark"])"#,
            r#":root[data-theme="light"], .scheme-light"#,
        ]
    );
}

/// Every text colour meets WCAG AA (4.5:1) on every background in both
/// themes, as app.css's header promises.
#[test]
fn text_colours_meet_wcag_aa() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/app.css");
    let css = std::fs::read_to_string(path).unwrap().replace("\r\n", "\n");
    let base = tokens(&css, ":root, .scheme-dark");
    let light = tokens(&css, ":root[data-theme=\"light\"], .scheme-light");
    // The system-preference copy matches the explicit theme block.
    assert_eq!(tokens(&css, "  :root:not([data-theme=\"dark\"])"), light);
    let merged = |layers: &[&std::collections::BTreeMap<String, String>]| {
        let mut all = std::collections::BTreeMap::new();
        for layer in layers {
            all.extend(layer.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
        all
    };
    let combos = [
        ("dark", merged(&[&base])),
        ("light", merged(&[&base, &light])),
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
        // Control edges (3:1, as graphics), the current page's label over
        // the highlighter, and the solid buttons' labels at rest, hovered
        // and pressed.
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
    assert!((contrast("#000000", "#ffffff") - 21.0).abs() < 1e-9);
}

/// The states a quick look relies on: what is chosen is filled with the
/// primary colour (its contrast is checked with the other tokens), a long
/// name wraps on a phone instead of being cut short, and forced colours,
/// which drop backgrounds, get the glyphs and choices drawn again.
#[test]
fn chosen_things_look_chosen() {
    let css = include_str!("../../assets/app.css");
    for chosen in [
        ".chip:is([aria-current=\"true\"], [aria-pressed=\"true\"]) {",
        ".subnav a[aria-current=\"page\"] {",
        ".pick:has(input:checked) {",
        ".segmented > :is([aria-current=\"true\"], [aria-pressed=\"true\"], [aria-checked=\"true\"]), .theme-switch > .menu-item[aria-checked=\"true\"] {",
        ".palette-list a[aria-selected=\"true\"] {",
    ] {
        let at = css.find(chosen).unwrap_or_else(|| panic!("{chosen}"));
        let rule = &css[at..at + css[at..].find('}').unwrap()];
        assert!(
            rule.contains("background: var(--primary-bg);")
                && rule.contains("color: var(--primary-text);"),
            "{rule}"
        );
    }
    // The shared block, after the pages' own.
    let forced = &css[css
        .rfind("@media (forced-colors: active) {")
        .expect("forced colours")..];
    let forced = &forced[..forced.find("\n}").unwrap()];
    for line in [
        ".dot { forced-color-adjust: none; background: CanvasText; }",
        ".dot::after { background: Canvas; }",
        "background: Highlight; color: HighlightText;",
        ".palette-input:has(input:focus-visible) { outline: 2px solid Highlight;",
    ] {
        assert!(forced.contains(line), "{forced}");
    }
    let phone = &css[css.find("@media (max-width: 720px) {").unwrap()..];
    assert!(phone.contains(
        ".mtable .name-cell .row-link { white-space: normal; overflow-wrap: break-word; }"
    ));
}

/// Motion is decoration: none of it runs for someone who asked for less,
/// in a hidden tab, or on a public status page.
#[test]
fn motion_can_be_stopped() {
    let css = include_str!("../../assets/app.css");
    let at = css
        .find("@media (prefers-reduced-motion: reduce) {")
        .expect("reduced motion");
    let reduced = &css[at..at + css[at..].find("\n}").unwrap()];
    assert!(
        reduced.contains(
            "*, *::before, *::after { animation: none !important; transition: none !important; }"
        ),
        "{reduced}"
    );
    assert!(reduced.contains("navigation: none;"), "{reduced}");
    assert!(css.contains(".tab-hidden * { animation-play-state: paused !important; }"));
    assert!(css.contains("body.public :is(.swell, .weed, .swims) { animation: none; }"));
}

/// The design is flat and needs nothing from another site: no blurred,
/// glowing or graded fills, and its one font is served beside app.css.
#[test]
fn the_design_is_flat_and_self_hosted() {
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
    // Only the select's arrow is drawn with a linear gradient.
    assert_eq!(css.matches("linear-gradient").count(), 2);
    assert!(!css.contains("backdrop-filter"));
    // The headings' font comes from this server, under the name app.css
    // uses, and shows a system serif until it has loaded.
    assert_eq!(css.matches("@font-face").count(), 1);
    assert!(css.contains("src: url(\"besley-700.woff2\") format(\"woff2\");"));
    assert!(css.contains("font-display: swap;"));
    let font = assets::ASSETS
        .iter()
        .find(|asset| asset.name == "besley-700.woff2")
        .expect("the font is served");
    assert_eq!(font.content_type, "font/woff2");
    assert!(font.bytes.starts_with(b"wOF2"));
    // The wordmark takes its colours from the tokens, never fixed ones, and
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
            page.text
                .contains("<div class=\"aquarium scenery\" id=\"aquarium\" aria-hidden=\"true\">"),
            "{path}"
        );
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
        Some(("unknown", Some("load, every 30s")))
    );
    let fetched = app.get("/fragments/mood").cookie(&owner).send().await;
    fetched.ok();
    assert_eq!(mood(&fetched.text), Some(("down", Some("every 30s"))));
    assert!(!fetched.text.contains("hx-swap-oob"));
    let css = std::str::from_utf8(
        assets::ASSETS
            .iter()
            .find(|a| a.name == "app.css")
            .unwrap()
            .bytes,
    )
    .unwrap();
    // One fish shows its bones while something is down; the state itself is
    // only a hidden element, so a poll never restarts the scenery.
    assert!(css.contains(
        ":root:has(#fish-mood[data-sea=\"down\"]) .aquarium .fish-2 .dead { display: inline; }"
    ));
    assert!(css.contains(".fish-mood { display: none; }"));
    // A theme can leave the scenery out.
    assert!(css.contains(".scenery { display: var(--scene, block); }"));
    // The sea is the page's footer, never fixed over the content.
    let aquarium = &css[css.find("\n.aquarium {").unwrap()..];
    let aquarium = &aquarium[..aquarium.find('}').unwrap()];
    assert!(aquarium.contains("position: relative"), "{aquarium}");
    assert!(aquarium.contains("pointer-events: none"), "{aquarium}");
    assert!(
        dashboard.text.find("</main>").unwrap() < dashboard.text.find("id=\"aquarium\"").unwrap()
    );
    // Signed-out pages get the sea without the account's state.
    let login = app.get("/login").send().await;
    assert!(login.text.contains("id=\"aquarium\""));
    assert!(!login.text.contains("id=\"fish-mood\""));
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
        Some(("unknown", Some("load, every 30s")))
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
/// opened and closed since: the mood reads the monitors, not the
/// notification menu's eight most recent incidents.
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
    // The recent incidents are all resolved, but the old outage is still
    // open: the bell lists it and the sea shows it.
    let bell = app
        .get("/fragments/notifications")
        .cookie(&owner)
        .send()
        .await;
    assert!(bell.text.contains("Old outage"));
    assert_eq!(fetched_mood(&app, &owner).await, "down");
}

/// Whether a page's own content has a drawing or an icon for its empty
/// list, hidden from assistive technology.
fn has_picture(page: &str) -> bool {
    let main = page.split_once("<main").unwrap().1;
    let main = main.split_once("</main>").unwrap().0;
    main.contains("class=\"empty-icon\"") || main.contains("class=\"art scenery ")
}

/// The fish's words appear only in quiet places: empty lists and the 404.
#[tokio::test]
async fn quiet_places_speak_fish() {
    let app = app().await;
    let owner = app.setup().await;
    for (path, words) in [
        ("/", "<h1>No monitors yet</h1>"),
        ("/incidents", "<h2>Calm waters</h2>"),
        ("/no-such-page", "<h1>This page swam off</h1>"),
    ] {
        let page = app.get(path).cookie(&owner).send().await;
        assert!(page.text.contains(words), "{path}");
        assert!(has_picture(&page.text), "{path}");
    }
    for path in ["/channels", "/status-pages", "/maintenance"] {
        let page = app.get(path).cookie(&owner).send().await;
        assert!(has_picture(&page.text), "{path}");
    }
    // Loading says so in words as well as dots.
    let page = app.get("/").cookie(&owner).send().await;
    assert!(
        page.text
            .contains("role=\"status\"><span class=\"loader\" aria-hidden=\"true\">")
    );
    assert!(
        page.text
            .contains("<span class=\"visually-hidden\">Loading</span>")
    );
    // Errors other than a 404 stay neutral.
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;
    let forbidden = app.get("/users/new").cookie(&viewer).send().await;
    assert_eq!(forbidden.status, StatusCode::FORBIDDEN);
    assert!(!forbidden.text.contains("swam"));
}

/// Drawings are only ever decoration: hidden from assistive technology,
/// never in the way of a click, and never standing in for words. Nothing on
/// a page needs an inline style, which the Content-Security-Policy forbids.
#[tokio::test]
async fn drawings_are_only_decoration() {
    let (app, owner, paths) = seeded().await;
    for path in &paths {
        let page = app.get(path).cookie(&owner).send().await;
        for (at, _) in page.text.match_indices("<svg class=\"art") {
            let tag = &page.text[at..at + page.text[at..].find('>').unwrap()];
            let inside = page.text[..at].rfind("aria-hidden=\"true\"").is_some();
            assert!(
                tag.contains("aria-hidden=\"true\"")
                    || (tag.contains("focusable=\"false\"") && inside),
                "{path}: {tag}"
            );
        }
        assert!(!page.text.contains(" style=\""), "{path}");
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
    // Fields side by side keep their own height.
    assert!(rule(".field").contains("align-content: start"));
    // uPlot's stylesheet loads after ours, so the chart's font outranks it.
    assert!(css.contains("\n.uplot.uplot { font-family: var(--ui);"));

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

/// A form is sent once, however often its button is pressed. And a link
/// inside a boosted form would inherit its boost, and then load its
/// page under the form's own address: Cancel after Delete left `/delete`
/// behind for the next reload.
#[test]
fn links_in_a_boosted_form_are_plain_links() {
    let folder = concat!(env!("CARGO_MANIFEST_DIR"), "/templates");
    for file in std::fs::read_dir(folder).unwrap() {
        let path = file.unwrap().path();
        let html = std::fs::read_to_string(&path).unwrap();
        for form in html.split("<form").skip(1) {
            let tag = form.split_once("\n").map_or(form, |(tag, _)| tag);
            assert!(
                !tag.contains(r#"hx-push-url="false""#)
                    || (tag.contains(r#"hx-disinherit="hx-boost hx-push-url hx-sync""#)
                        && tag.contains("hx-sync=")),
                "{}: {tag}",
                path.display()
            );
        }
    }
}
