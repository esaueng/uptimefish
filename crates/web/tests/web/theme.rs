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
    let at = html.find(r#"<link rel="stylesheet" href="/theme/"#)?;
    let href = &html[at + r#"<link rel="stylesheet" href=""#.len()..];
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
