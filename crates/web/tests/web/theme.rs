//! The account's theme pack on signed-in pages and status pages.

use axum::http::StatusCode;
use serde_json::{Value, json};
use uptimefish_storage::{AccountId, PageLook, StatusPageInput};

use crate::harness::{App, OWNER, app};

fn harbour() -> Value {
    json!({
        "schema": 1,
        "name": "Harbour",
        "dark": {
            "bg": "#052939", "surface": "#0a3142", "surface_2": "#0f394b",
            "surface_3": "#164357", "border": "#2a5162", "border_strong": "#6a8f9a",
            "text": "#ffeccb", "text_2": "#f3e3c4", "muted": "#a9c3c6",
            "accent": "#ffeccb", "focus": "#ffe6b6", "primary": "#ffe6b6",
            "primary_text": "#052939", "button": "#1b475a", "danger": "#ff8a5c",
            "danger_text": "#052939", "up": "#7fd6b4", "warn": "#f2a65a",
            "down": "#ff8a5c", "paused": "#a7bcc2", "maint": "#e5b660"
        },
        "radius": 0
    })
}

async fn set_theme(app: &App, account: AccountId, pack: &Value) {
    app.store
        .set_setting(account, "appearance.theme", pack)
        .await
        .unwrap();
}

/// The theme stylesheet a page links, if any.
fn theme_link(html: &str) -> Option<String> {
    let at = html.find(r#"rel="stylesheet" href="/theme/"#)?;
    let href = &html[at + r#"rel="stylesheet" href=""#.len()..];
    Some(href[..href.find('"').unwrap()].to_owned())
}

async fn page(app: &App, account: AccountId, slug: &str, look: PageLook, use_theme: bool) {
    page_with(app, account, slug, true, look, use_theme).await;
}

async fn page_with(
    app: &App,
    account: AccountId,
    slug: &str,
    published: bool,
    look: PageLook,
    use_theme: bool,
) {
    app.store
        .create_status_page(
            account,
            &StatusPageInput {
                slug: slug.into(),
                title: format!("{slug} status"),
                description: String::new(),
                published,
                custom_hostname: None,
                bar_window: None,
                look: Some(look),
                subscriptions_enabled: None,
                use_theme: Some(use_theme),
            },
            app.now(),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn signed_in_pages_link_the_accounts_stylesheet() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let before = app.get("/").cookie(&owner).send().await;
    assert_eq!(theme_link(&before.ok().text), None);

    set_theme(&app, account, &harbour()).await;
    let page = app.get("/").cookie(&owner).send().await;
    let href = theme_link(&page.ok().text).expect("a theme link");
    assert!(
        href.starts_with(&format!("/theme/{}/", account.get())),
        "{href}"
    );
    // After app.css, so it wins ties.
    let html = &page.text;
    assert!(html.find("app.css").unwrap() < html.find(&href).unwrap());

    let css = app.get(&href).cookie(&owner).send().await;
    css.ok();
    assert_eq!(css.header("content-type"), Some("text/css; charset=utf-8"));
    assert_eq!(css.header("cache-control"), Some("private, no-cache"));
    assert!(css.text.contains("--bg: #052939;"));
    assert!(css.text.contains("--r-card: 0px;"));
    assert!(css.text.contains(r#":root:not([data-look="plain"])"#));
    let etag = css.header("etag").unwrap().to_owned();
    let again = app
        .get(&href)
        .cookie(&owner)
        .header("if-none-match", &etag)
        .send()
        .await;
    assert_eq!(again.status, StatusCode::NOT_MODIFIED);

    // A changed pack gets a new URL; the old one is gone.
    let mut changed = harbour();
    changed["radius"] = json!(12);
    set_theme(&app, account, &changed).await;
    let page = app.get("/").cookie(&owner).send().await;
    let new_href = theme_link(&page.ok().text).unwrap();
    assert_ne!(new_href, href);
    let old = app.get(&href).cookie(&owner).send().await;
    assert_eq!(old.status, StatusCode::NOT_FOUND);
    app.get(&new_href).cookie(&owner).send().await.ok();
}

#[tokio::test]
async fn stylesheet_urls_cannot_be_guessed() {
    let app = app().await;
    app.setup().await;
    let account = app.account_of(OWNER).await;
    set_theme(&app, account, &harbour()).await;
    let id = account.get();
    for path in [
        format!("/theme/{id}/00000000000000000000000000000000.css"),
        format!("/theme/{id}/latest.css"),
        format!("/theme/{id}/x"),
        "/theme/0/x.css".to_owned(),
        "/theme/abc/x.css".to_owned(),
        format!("/theme/{}/x.css", id + 1),
    ] {
        assert_eq!(
            app.get(&path).send().await.status,
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
}

#[tokio::test]
async fn an_unreadable_stored_pack_is_ignored() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    set_theme(&app, account, &json!({ "schema": 2, "future": true })).await;
    let page = app.get("/").cookie(&owner).send().await;
    assert_eq!(theme_link(&page.ok().text), None);
}

#[tokio::test]
async fn status_pages_show_the_theme_only_when_opted_in_with_the_fish_look() {
    let app = app().await;
    app.setup().await;
    let account = app.account_of(OWNER).await;
    set_theme(&app, account, &harbour()).await;
    page(&app, account, "themed", PageLook::Fish, true).await;
    page(&app, account, "fish", PageLook::Fish, false).await;
    page(&app, account, "basic", PageLook::Plain, true).await;

    let themed = app.get("/status/themed").send().await;
    let href = theme_link(&themed.ok().text).expect("a theme link");
    let css = app.get(&href).send().await;
    css.ok();
    assert_eq!(css.header("cache-control"), Some("public, max-age=30"));
    for slug in ["fish", "basic"] {
        let other = app.get(&format!("/status/{slug}")).send().await;
        assert_eq!(theme_link(&other.ok().text), None, "{slug}");
    }
}

#[tokio::test]
async fn the_status_page_form_saves_the_choice() {
    let app = app().await;
    let owner = app.setup().await;
    let created = app
        .post("/status-pages")
        .cookie(&owner)
        .form(&[
            ("slug", "acme"),
            ("title", "Acme"),
            ("bar_window", "24h"),
            ("look", "fish"),
            ("use_theme", "on"),
        ])
        .send()
        .await;
    assert!(
        created.status.is_redirection() || created.status == StatusCode::NO_CONTENT,
        "{}",
        created.text
    );
    let account = app.account_of(OWNER).await;
    let pages = app.store.status_pages(account).await.unwrap();
    assert!(pages[0].use_theme);
    let form = app
        .get(&format!("/status-pages/{}/edit", pages[0].id.get()))
        .cookie(&owner)
        .send()
        .await;
    assert!(
        form.ok()
            .text
            .contains(r#"name="use_theme" type="checkbox" value="on" checked"#)
    );
}

#[tokio::test]
async fn owners_and_admins_can_reset_to_the_fish_look() {
    let app = app().await;
    let owner = app.setup().await;
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;
    let account = app.account_of(OWNER).await;
    let plain = app.get("/account").cookie(&owner).send().await;
    assert!(plain.ok().text.contains("This account uses the Fish look."));

    set_theme(&app, account, &harbour()).await;
    let shown = app.get("/account").cookie(&owner).send().await;
    assert!(shown.ok().text.contains("<dd>Harbour</dd>"));
    assert!(shown.text.contains(r#"action="/account/theme/reset""#));
    let seen = app.get("/account").cookie(&viewer).send().await;
    assert!(seen.ok().text.contains("<dd>Harbour</dd>"));
    assert!(!seen.text.contains("/account/theme/reset"));
    let refused = app
        .post("/account/theme/reset")
        .cookie(&viewer)
        .send()
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert!(
        app.store
            .setting(account, "appearance.theme")
            .await
            .unwrap()
            .is_some()
    );

    let reset = app.post("/account/theme/reset").cookie(&owner).send().await;
    assert!(
        reset.status.is_redirection() || reset.status == StatusCode::NO_CONTENT,
        "{}",
        reset.text
    );
    assert!(
        app.store
            .setting(account, "appearance.theme")
            .await
            .unwrap()
            .is_none()
    );
}

/// A theme only the dashboard uses is private to the account, even though
/// its URL can be predicted: a pack that only sets a radius has a handful
/// of possible stylesheets.
#[tokio::test]
async fn a_dashboard_only_theme_is_private_to_the_account() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    set_theme(
        &app,
        account,
        &json!({ "schema": 1, "name": "Square", "radius": 0 }),
    )
    .await;
    let page = app.get("/").cookie(&owner).send().await;
    let href = theme_link(&page.ok().text).expect("a theme link");
    app.get(&href).cookie(&owner).send().await.ok();
    assert_eq!(app.get(&href).send().await.status, StatusCode::NOT_FOUND);
    let other = app.other_account("other@example.com").await;
    assert_ne!(other, account);
    let stranger = app.login("other@example.com").await;
    let refused = app.get(&href).cookie(&stranger).send().await;
    assert_eq!(refused.status, StatusCode::NOT_FOUND);

    // Pages that do not show it keep it private; one that does makes it
    // public.
    page_with(&app, account, "unpublished", false, PageLook::Fish, true).await;
    page_with(&app, account, "basic", true, PageLook::Plain, true).await;
    page_with(&app, account, "fish", true, PageLook::Fish, false).await;
    assert_eq!(app.get(&href).send().await.status, StatusCode::NOT_FOUND);
    page_with(&app, account, "themed", true, PageLook::Fish, true).await;
    let public = app.get(&href).send().await;
    public.ok();
    assert_eq!(public.header("cache-control"), Some("public, max-age=30"));
}

/// Access ends when it should: a member's revalidation after signing out,
/// and a stranger's request once no published page shows the theme.
#[tokio::test]
async fn access_ends_with_the_session_and_the_last_page() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    set_theme(&app, account, &harbour()).await;
    let page = app.get("/").cookie(&owner).send().await;
    let href = theme_link(&page.ok().text).unwrap();
    let css = app.get(&href).cookie(&owner).send().await;
    let etag = css.ok().header("etag").unwrap().to_owned();
    app.post("/logout").cookie(&owner).send().await;
    let after = app
        .get(&href)
        .cookie(&owner)
        .header("if-none-match", &etag)
        .send()
        .await;
    assert_eq!(after.status, StatusCode::NOT_FOUND);

    page_with(&app, account, "themed", true, PageLook::Fish, true).await;
    app.get(&href).send().await.ok();
    let pages = app.store.status_pages(account).await.unwrap();
    let mut input = StatusPageInput {
        slug: "themed".into(),
        title: "themed status".into(),
        description: String::new(),
        published: false,
        custom_hostname: None,
        bar_window: None,
        look: None,
        subscriptions_enabled: None,
        use_theme: None,
    };
    app.store
        .update_status_page(account, pages[0].id, &input, app.now())
        .await
        .unwrap();
    assert_eq!(app.get(&href).send().await.status, StatusCode::NOT_FOUND);
    input.published = true;
    input.use_theme = Some(false);
    app.store
        .update_status_page(account, pages[0].id, &input, app.now())
        .await
        .unwrap();
    assert_eq!(app.get(&href).send().await.status, StatusCode::NOT_FOUND);
}

/// Status pages are kept for a few seconds, but never past a change of
/// theme: the stylesheet they link would no longer be served.
#[tokio::test]
async fn a_kept_status_page_follows_the_theme() {
    let app = app().await;
    app.setup().await;
    let account = app.account_of(OWNER).await;
    page(&app, account, "themed", PageLook::Fish, true).await;
    let mut seen = Vec::new();
    for radius in [4, 9] {
        let mut pack = harbour();
        pack["radius"] = json!(radius);
        set_theme(&app, account, &pack).await;
        let shown = app.get("/status/themed").send().await;
        let href = theme_link(&shown.ok().text).unwrap();
        app.get(&href).send().await.ok();
        seen.push(href);
    }
    assert_ne!(seen[0], seen[1]);
}

/// The Fish palettes handed out as a starting pack are the Fish look's
/// colours in app.css, except for the two light status colours the pack
/// format needs darker (see `Palette::FISH_LIGHT`).
#[test]
fn the_fish_starting_pack_follows_app_css() {
    use uptimefish_core::theme::Palette;

    let css = include_str!("../../assets/app.css").replace("\r\n", "\n");
    let block = |opening: &str| -> std::collections::HashMap<String, String> {
        let start = css.find(opening).unwrap_or_else(|| panic!("{opening}"));
        let body = &css[start + opening.len()..];
        let body = &body[..body.find("\n}").unwrap()];
        body.lines()
            .filter_map(|line| {
                let (name, value) = line.trim().strip_prefix("--")?.split_once(':')?;
                Some((
                    name.to_owned(),
                    value.trim().trim_end_matches(';').to_owned(),
                ))
            })
            .collect()
    };
    let token = |key: &str| match key {
        "primary" => "primary-bg".to_owned(),
        "button" => "btn-bg".to_owned(),
        "danger" => "danger-bg".to_owned(),
        key => key.replace('_', "-"),
    };
    let dark = block("\n:root {\n");
    let light = block("\n:root[data-theme=\"light\"] {\n");
    for (key, color) in Palette::FISH_DARK.entries() {
        assert_eq!(color.to_string(), dark[&token(key)], "dark {key}");
    }
    for (key, color) in Palette::FISH_LIGHT.entries() {
        let expected = match key {
            "warn" => light["warn-text"].clone(),
            "down" => "#a8360e".to_owned(),
            key => light[&token(key)].clone(),
        };
        assert_eq!(color.to_string(), expected, "light {key}");
    }
}

/// The Fish look's dark colours as editor form fields.
fn fish_dark_fields() -> Vec<(String, String)> {
    harbour()["dark"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(key, value)| (format!("dark.{key}"), value.as_str().unwrap().to_owned()))
        .collect()
}

fn fields(list: &[(String, String)]) -> Vec<(&str, &str)> {
    list.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect()
}

#[tokio::test]
async fn the_editor_starts_from_the_fish_colours_and_previews_them() {
    let app = app().await;
    let owner = app.setup().await;
    let page = app.get("/account/theme").cookie(&owner).send().await;
    let html = &page.ok().text;
    assert!(html.contains(r#"id="theme-editor""#));
    assert!(html.contains(r##"name="dark.bg" type="color" value="#052939""##));
    assert!(html.contains(r##"name="light.bg" type="color" value="#fdf5e4""##));
    // The page's theme stylesheet is the draft's preview, for the script
    // to keep current.
    assert!(
        html.contains(
            r#"<link id="theme-pack" rel="stylesheet" href="/account/theme/preview.css?"#
        ),
        "{html}"
    );
    let account = app.get("/account").cookie(&owner).send().await;
    assert!(
        account
            .ok()
            .text
            .contains(r#"href="/account/theme">Make a theme"#)
    );
}

#[tokio::test]
async fn the_editor_saves_a_theme_that_passes_the_checks() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let mut form = fish_dark_fields();
    form.extend(
        [
            ("name", "Harbour"),
            ("dark", "on"),
            ("radius", "0"),
            ("body", ""),
            ("headings", ""),
            // A light colour without its scheme ticked is not saved.
            ("light.bg", "#ffffff"),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned())),
    );
    let saved = app
        .post("/account/theme")
        .cookie(&owner)
        .form(&fields(&form))
        .send()
        .await;
    assert_eq!(
        saved.redirect(),
        Some("/account/theme?saved=1"),
        "{}",
        saved.text
    );
    let stored = app
        .store
        .setting(account, "appearance.theme")
        .await
        .unwrap();
    assert_eq!(stored, Some(harbour()));

    let page = app
        .get("/account/theme?saved=1")
        .cookie(&owner)
        .send()
        .await;
    let html = &page.ok().text;
    assert!(html.contains("The theme is saved."));
    assert!(html.contains(r#"value="Harbour""#));
    assert!(html.contains("The saved theme as JSON"));
}

#[tokio::test]
async fn the_editor_shows_each_problem_by_its_field_and_saves_nothing() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let mut form = fish_dark_fields();
    for (key, value) in &mut form {
        if key == "dark.muted" {
            *value = "#3a5a6a".to_owned();
        }
    }
    form.extend([("name", ""), ("dark", "on")].map(|(k, v)| (k.to_owned(), v.to_owned())));
    let refused = app
        .post("/account/theme")
        .cookie(&owner)
        .form(&fields(&form))
        .send()
        .await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    let html = &refused.text;
    assert!(html.contains("The theme was not saved."));
    assert!(
        html.contains(r#"id="f-name" name="name" type="text" value="" aria-invalid="true""#),
        "{html}"
    );
    assert!(
        html.contains(r##"name="dark.muted" type="color" value="#3a5a6a" aria-invalid="true""##),
        "{html}"
    );
    assert!(
        html.contains("Text #3a5a6a on dark.bg (#052939) is"),
        "{html}"
    );
    assert!(
        app.store
            .setting(account, "appearance.theme")
            .await
            .unwrap()
            .is_none()
    );
}

/// The preview compiles a draft that passes the checks, named or not, and
/// is never cached. One that fails gets an empty 422, so its colours can
/// never hide the editor's own messages.
#[tokio::test]
async fn the_preview_stylesheet_compiles_only_drafts_that_pass() {
    let app = app().await;
    let owner = app.setup().await;
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.append_pair("dark", "on");
    for (key, value) in fish_dark_fields() {
        query.append_pair(&key, &value);
    }
    query.append_pair("radius", "3");
    query.append_pair("body", "mono");
    let css = app
        .get(&format!("/account/theme/preview.css?{}", query.finish()))
        .cookie(&owner)
        .send()
        .await;
    css.ok();
    assert_eq!(css.header("content-type"), Some("text/css; charset=utf-8"));
    assert_eq!(css.header("cache-control"), Some("no-store"));
    assert!(css.text.contains("--bg: #052939;"), "{}", css.text);
    assert!(css.text.contains("--r-card: 3px;"), "{}", css.text);

    for bad in [
        // Down as dark as the cards: its own error text would vanish.
        "dark=on&dark.down=%230a3142",
        "dark=on&dark.text=red%3B%7D",
        "radius=1e",
        "body=Comic+Sans",
    ] {
        let refused = app
            .get(&format!("/account/theme/preview.css?{bad}"))
            .cookie(&owner)
            .send()
            .await;
        assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
        assert_eq!(refused.text, "", "{bad}");
        assert_eq!(refused.header("cache-control"), Some("no-store"), "{bad}");
    }
}

/// A malformed radius is reported, never taken as blank: blank would put
/// the Fish look's corners back without a word.
#[tokio::test]
async fn a_malformed_radius_is_refused_not_cleared() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let mut pack = harbour();
    pack["radius"] = json!(8);
    set_theme(&app, account, &pack).await;
    let page = app.get("/account/theme").cookie(&owner).send().await;
    assert!(
        page.ok()
            .text
            .contains(r#"id="f-radius" name="radius" type="text" value="8""#),
        "{}",
        page.text
    );
    let refused = app
        .post("/account/theme")
        .cookie(&owner)
        .form(&[("name", "Harbour"), ("radius", "1e")])
        .send()
        .await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        refused
            .text
            .contains(r#"id="f-radius" name="radius" type="text" value="1e" aria-invalid="true""#),
        "{}",
        refused.text
    );
    // While the errors show, the page keeps the saved theme, not a
    // preview of a draft that fails.
    let link = theme_link(&refused.text).expect("the saved theme's link");
    assert!(link.starts_with("/theme/"), "{link}");
    // htmx keeps the page's head when it swaps in the refused form, so the
    // form names the same stylesheet for the editor's script to restore.
    assert!(
        refused
            .text
            .contains(&format!(r#"data-theme-css="{link}""#)),
        "{}",
        refused.text
    );
    let stored = app
        .store
        .setting(account, "appearance.theme")
        .await
        .unwrap();
    assert_eq!(stored.unwrap()["radius"], 8);
}

/// The editor stores the name as typed, as the API does, so opening and
/// saving a theme an agent wrote changes nothing.
#[tokio::test]
async fn saving_keeps_the_name_as_typed() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let saved = app
        .post("/account/theme")
        .cookie(&owner)
        .form(&[("name", " Harbour "), ("radius", "0")])
        .send()
        .await;
    assert!(saved.redirect().is_some(), "{}", saved.text);
    let stored = app
        .store
        .setting(account, "appearance.theme")
        .await
        .unwrap();
    assert_eq!(
        stored,
        Some(json!({"schema": 1, "name": " Harbour ", "radius": 0}))
    );
}

/// The form fields that save `pack` from the editor.
fn pack_fields(pack: &uptimefish_core::theme::ThemePack) -> Vec<(String, String)> {
    let mut form = vec![
        ("name".to_owned(), pack.name.clone()),
        (
            "body".to_owned(),
            pack.fonts.body.map_or("", |f| f.as_str()).to_owned(),
        ),
        (
            "headings".to_owned(),
            pack.fonts.headings.map_or("", |f| f.as_str()).to_owned(),
        ),
        (
            "radius".to_owned(),
            pack.radius.map_or_else(String::new, |r| r.to_string()),
        ),
    ];
    for (scheme, palette) in [("dark", pack.dark), ("light", pack.light)] {
        if let Some(palette) = palette {
            form.push((scheme.to_owned(), "on".to_owned()));
            for (key, colour) in palette.entries() {
                form.push((format!("{scheme}.{key}"), colour.to_string()));
            }
        }
    }
    form
}

#[tokio::test]
async fn the_editor_offers_the_built_in_themes_and_saves_one_only_when_asked() {
    use uptimefish_core::theme::{PRESETS, Preset};

    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let page = app.get("/account/theme").cookie(&owner).send().await;
    let html = &page.ok().text;
    assert!(
        html.contains(r#"href="/account/theme?start=fish""#),
        "{html}"
    );
    for preset in &PRESETS {
        assert!(
            html.contains(&format!(r#"href="/account/theme?start={}""#, preset.slug)),
            "{}",
            preset.slug
        );
        assert!(html.contains(preset.name), "{}", preset.name);
    }
    assert!(!html.contains(r#"aria-current="true""#));

    // Opening one fills the form and previews it, but saves nothing.
    let sonar = Preset::find("sonar").unwrap();
    let page = app
        .get("/account/theme?start=sonar")
        .cookie(&owner)
        .send()
        .await;
    let html = &page.ok().text;
    assert!(html.contains(r#"value="Sonar""#), "{html}");
    assert!(html.contains(&format!(
        r#"name="dark.bg" type="color" value="{}""#,
        sonar.dark.bg
    )));
    assert!(html.contains(&format!(
        r#"name="light.bg" type="color" value="{}""#,
        sonar.light.bg
    )));
    assert!(html.contains(r#"<option value="mono" selected>"#), "{html}");
    assert!(html.contains(r#"href="/account/theme?start=sonar" aria-current="true""#));
    assert!(html.contains("This page previews changes that are not saved yet."));
    assert!(
        html.contains(
            r#"<link id="theme-pack" rel="stylesheet" href="/account/theme/preview.css?"#
        )
    );
    assert!(html.contains(r#"data-theme-css="/account/theme/preview.css?"#));
    let stored = app
        .store
        .setting(account, "appearance.theme")
        .await
        .unwrap();
    assert_eq!(stored, None);

    // Saving the form as opened stores the built-in theme as it is.
    let form = pack_fields(&sonar.pack());
    let saved = app
        .post("/account/theme")
        .cookie(&owner)
        .form(&fields(&form))
        .send()
        .await;
    assert_eq!(
        saved.redirect(),
        Some("/account/theme?saved=1"),
        "{}",
        saved.text
    );
    let stored = app
        .store
        .setting(account, "appearance.theme")
        .await
        .unwrap();
    assert_eq!(stored, Some(serde_json::to_value(sonar.pack()).unwrap()));

    // Starting from the Fish look, or from a theme that does not exist,
    // leaves the saved theme alone.
    let page = app
        .get("/account/theme?start=fish")
        .cookie(&owner)
        .send()
        .await;
    let html = &page.ok().text;
    assert!(html.contains(r##"name="dark.bg" type="color" value="#052939""##));
    assert!(html.contains(r#"href="/account/theme?start=fish" aria-current="true""#));
    let page = app
        .get("/account/theme?start=nope")
        .cookie(&owner)
        .send()
        .await;
    let html = &page.ok().text;
    assert!(html.contains(r#"value="Sonar""#));
    assert!(!html.contains(r#"aria-current="true""#));
    // A link that says "saved" does not mark a theme just opened as saved.
    let page = app
        .get("/account/theme?start=coral&saved=1")
        .cookie(&owner)
        .send()
        .await;
    let html = &page.ok().text;
    assert!(html.contains(r#"value="Coral""#));
    assert!(!html.contains("The theme is saved."));
    assert!(html.contains("This page previews changes that are not saved yet."));
    let stored = app
        .store
        .setting(account, "appearance.theme")
        .await
        .unwrap();
    assert_eq!(stored, Some(serde_json::to_value(sonar.pack()).unwrap()));
}

/// After a refused save htmx swaps in a new form but keeps the page's
/// head, so the script puts back the stylesheet the server chose. Other
/// swaps on the page settle too, such as the aquarium's poll: they must not
/// undo a preview, cancel a pending one or clear its notice.
#[test]
fn the_preview_script_restores_the_stylesheet_only_for_a_new_form() {
    let js = std::str::from_utf8(
        uptimefish_web::assets::ASSETS
            .iter()
            .find(|a| a.name == "theme_editor.js")
            .unwrap()
            .bytes,
    )
    .unwrap()
    .replace("\r\n", "\n");
    assert!(js.contains(r#"let shownForm = document.getElementById("theme-editor");"#));
    let settle = &js[js
        .find(r#"document.addEventListener("htmx:afterSettle", () => {"#)
        .expect("an afterSettle handler")..];
    let guard = "  if (!form || form === shownForm) {\n    return;\n  }\n  shownForm = form;\n";
    let guarded = settle
        .find(guard)
        .expect("the handler skips the form it has shown");
    for effect in [
        "generation += 1;",
        "clearTimeout(timer);",
        "say(\"\");",
        "form.dataset.themeCss",
    ] {
        let at = settle.find(effect).unwrap_or_else(|| panic!("{effect}"));
        assert!(at > guarded, "{effect} runs before the guard");
    }
}

#[tokio::test]
async fn only_owners_and_admins_can_use_the_editor() {
    let app = app().await;
    let owner = app.setup().await;
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;
    let account = app.account_of(OWNER).await;
    for path in ["/account/theme", "/account/theme/preview.css"] {
        let refused = app.get(path).cookie(&viewer).send().await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{path}");
    }
    let refused = app
        .post("/account/theme")
        .cookie(&viewer)
        .form(&[("name", "Mine")])
        .send()
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert!(
        app.store
            .setting(account, "appearance.theme")
            .await
            .unwrap()
            .is_none()
    );
    let account_page = app.get("/account").cookie(&viewer).send().await;
    assert!(!account_page.ok().text.contains(r#"href="/account/theme""#));
    // Signed out, the editor asks for a login.
    let signed_out = app.get("/account/theme").send().await;
    assert!(signed_out.status.is_redirection() || signed_out.status == StatusCode::UNAUTHORIZED);
}
