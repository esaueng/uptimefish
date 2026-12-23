//! Choosing a theme in Settings, Appearance, and making one in the studio.

use axum::http::StatusCode;
use serde_json::{Value, json};
use uptimefish_core::theme::{Color, FontStack, Mood, PRESETS, Palette, Preset, ThemePack};
use uptimefish_storage::AccountId;

use crate::harness::{App, OWNER, Response, app};

const PAGE: &str = "/settings/appearance";
const STUDIO: &str = "/account/theme";

async fn stored(app: &App, account: AccountId) -> Option<Value> {
    app.store
        .setting(account, "appearance.theme")
        .await
        .unwrap()
}

async fn set_theme(app: &App, account: AccountId, pack: &ThemePack) {
    app.store
        .set_setting(account, "appearance.theme", &json!(pack))
        .await
        .unwrap();
}

async fn choose(app: &App, session: &str, theme: &str) -> Response {
    app.post(PAGE)
        .cookie(session)
        .form(&[("theme", theme)])
        .send()
        .await
}

fn acme() -> ThemePack {
    ThemePack::from_brand("Acme", Color([0xc0, 0x39, 0x2b]), Mood::Bold)
}

/// The opening tag of the gallery's radio button for `slug`.
fn radio<'a>(html: &'a str, slug: &str) -> Option<&'a str> {
    let at = html.find(&format!(
        r#"<input type="radio" name="theme" value="{slug}""#
    ))?;
    Some(&html[at..at + html[at..].find('>').unwrap()])
}

fn is_in_use(html: &str, slug: &str) -> bool {
    radio(html, slug).is_some_and(|tag| tag.contains("data-in-use"))
}

fn is_ticked(html: &str, slug: &str) -> bool {
    radio(html, slug).is_some_and(|tag| tag.contains(" checked"))
}

/// What the page's policy forbids: a style attribute, a style element, an
/// inline script or an event handler.
fn assert_nothing_inline(html: &str, what: &str) {
    assert!(!html.contains(" style="), "{what} has a style attribute");
    assert!(!html.contains("<style"), "{what} has a style element");
    for handler in [
        " onclick=",
        " onchange=",
        " oninput=",
        " onload=",
        " onsubmit=",
    ] {
        assert!(!html.contains(handler), "{what} has{handler}");
    }
    for (at, _) in html.match_indices("<script") {
        let tag = &html[at..at + html[at..].find('>').unwrap()];
        assert!(tag.contains(" src="), "{what} has an inline script: {tag}");
    }
}

/// The form fields of a palette, with `changes` over them.
fn palette_fields(
    scheme: &str,
    palette: &Palette,
    changes: &[(&str, &str)],
) -> Vec<(String, String)> {
    let mut form = vec![(scheme.to_owned(), "on".to_owned())];
    form.extend(palette.entries().iter().map(|(key, colour)| {
        let value = changes
            .iter()
            .find(|(k, _)| k == key)
            .map_or_else(|| colour.to_string(), |(_, v)| (*v).to_owned());
        (format!("{scheme}.{key}"), value)
    }));
    form
}

fn borrowed(form: &[(String, String)]) -> Vec<(&str, &str)> {
    form.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect()
}

fn query(form: &[(String, String)]) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(form)
        .finish()
}

#[tokio::test]
async fn everyone_can_choose_light_or_dark_for_their_own_browser() {
    let app = app().await;
    let owner = app.setup().await;
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;
    for session in [&owner, &viewer] {
        let page = app.get(PAGE).cookie(session).send().await;
        let html = &page.ok().text;
        for choice in ["light", "dark", "system"] {
            assert!(
                html.contains(&format!(
                    r#"role="radio" data-theme-set="{choice}" aria-checked="{}""#,
                    choice == "system"
                )),
                "{choice}: {html}"
            );
        }
        // Settings lists the page, and so does the account's menu.
        assert!(html.matches(r#"href="/settings/appearance""#).count() >= 2);
    }
}

#[tokio::test]
async fn owners_and_admins_see_every_theme_and_the_one_in_use() {
    let app = app().await;
    let owner = app.setup().await;
    let admin = app.user(&owner, "admin@example.com", "admin").await;
    for session in [&owner, &admin] {
        let page = app.get(PAGE).cookie(session).send().await;
        let html = &page.ok().text;
        assert!(is_in_use(html, "fish") && is_ticked(html, "fish"), "{html}");
        for preset in &PRESETS {
            assert!(html.contains(preset.name), "{}", preset.name);
            assert!(radio(html, preset.slug).is_some(), "{}", preset.slug);
            assert!(!is_in_use(html, preset.slug), "{}", preset.slug);
        }
        assert_eq!(html.matches("data-in-use").count(), 1);
        // The account has made no theme of its own.
        assert!(radio(html, "custom").is_none());
        // Nothing is being previewed, so there is nothing to save.
        assert!(html.contains(r#"id="theme-preview-bar" hidden"#));
        assert!(!html.contains(r#"id="theme-pack""#));
    }
}

#[tokio::test]
async fn viewers_see_the_theme_in_use_and_cannot_change_it() {
    let app = app().await;
    let owner = app.setup().await;
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;
    let account = app.account_of(OWNER).await;
    set_theme(&app, account, &Preset::find("kelp").unwrap().pack()).await;

    // Asking for a preview changes nothing for a viewer.
    for path in [PAGE.to_owned(), format!("{PAGE}?theme=coral")] {
        let page = app.get(&path).cookie(&viewer).send().await;
        let html = &page.ok().text;
        assert!(html.contains("Kelp"), "{html}");
        assert!(!html.contains("Coral"));
        assert!(html.contains("An owner or admin can change them."));
        assert!(!html.contains(r#"name="theme""#));
        assert!(!html.contains(STUDIO), "{html}");
        assert!(html.contains(r#"href="/theme/"#));
    }

    assert_eq!(
        choose(&app, &viewer, "coral").await.status,
        StatusCode::FORBIDDEN
    );
    for path in [
        "/account/theme/moods?brand=%23c0392b",
        "/account/theme/check?radius=99",
        "/account/theme/reset",
    ] {
        let refused = app.get(path).cookie(&viewer).send().await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{path}");
    }
    let refused = app
        .post("/account/theme/import")
        .cookie(&viewer)
        .form(&[("json", "{}")])
        .send()
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert_eq!(
        stored(&app, account).await,
        Some(json!(Preset::find("kelp").unwrap().pack()))
    );
    // Signed out, all of it asks for a login.
    for path in [PAGE, "/account/theme/moods", "/account/theme/check"] {
        let out = app.get(path).send().await;
        assert!(
            out.status.is_redirection() || out.status == StatusCode::UNAUTHORIZED,
            "{path}: {}",
            out.status
        );
    }
}

/// Without scripts the gallery previews with a link: the page comes back in
/// the theme asked for, with the bar that saves it.
#[tokio::test]
async fn a_link_previews_a_theme_and_saves_nothing() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let page = app
        .get(&format!("{PAGE}?theme=coral"))
        .cookie(&owner)
        .send()
        .await;
    let html = &page.ok().text;
    assert!(
        is_ticked(html, "coral") && !is_ticked(html, "fish"),
        "{html}"
    );
    assert!(is_in_use(html, "fish"));
    let href = "/account/theme/preview.css?start=coral";
    assert!(html.contains(&format!(
        r#"<link id="theme-pack" rel="stylesheet" href="{href}""#
    )));
    assert!(!html.contains(r#"id="theme-preview-bar" hidden"#));
    assert!(html.contains("Previewing <b>Coral</b>"));
    assert_eq!(stored(&app, account).await, None);

    let css = app.get(href).cookie(&owner).send().await;
    assert_eq!(css.ok().text, Preset::find("coral").unwrap().pack().css());
    assert_eq!(css.header("cache-control"), Some("no-store"));

    // A theme that is not on offer previews as none.
    let page = app
        .get(&format!("{PAGE}?theme=nope"))
        .cookie(&owner)
        .send()
        .await;
    assert!(is_ticked(&page.ok().text, "fish"));
    let css = app
        .get("/account/theme/preview.css?start=nope")
        .cookie(&owner)
        .send()
        .await;
    assert_eq!(css.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn a_theme_from_the_gallery_is_saved_for_everyone() {
    let app = app().await;
    let owner = app.setup().await;
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;
    let account = app.account_of(OWNER).await;
    let saved = choose(&app, &owner, "sonar").await;
    assert_eq!(
        saved.redirect(),
        Some("/settings/appearance?saved=1"),
        "{}",
        saved.text
    );
    assert_eq!(
        stored(&app, account).await,
        Some(json!(Preset::find("sonar").unwrap().pack()))
    );
    let page = app
        .get(&format!("{PAGE}?saved=1"))
        .cookie(&owner)
        .send()
        .await;
    let html = &page.ok().text;
    assert!(html.contains("Everyone in the account now sees Sonar."));
    assert!(is_in_use(html, "sonar"));
    let seen = app.get("/").cookie(&viewer).send().await;
    assert!(seen.ok().text.contains(r#"href="/theme/"#));

    // Going back to Fish is choosing its card.
    let saved = choose(&app, &owner, "fish").await;
    assert!(saved.redirect().is_some(), "{}", saved.text);
    assert_eq!(stored(&app, account).await, None);
    let page = app.get(PAGE).cookie(&owner).send().await;
    assert!(is_in_use(&page.ok().text, "fish"));
}

#[tokio::test]
async fn a_theme_that_is_not_on_offer_is_refused() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    set_theme(&app, account, &Preset::find("kelp").unwrap().pack()).await;
    // The account made no theme of its own, so `custom` is none either.
    for theme in ["nope", "", "custom", "../kelp"] {
        let refused = choose(&app, &owner, theme).await;
        assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY, "{theme}");
        assert!(refused.text.contains("nothing changed"), "{theme}");
        assert!(is_in_use(&refused.text, "kelp"), "{theme}");
    }
    assert_eq!(
        stored(&app, account).await,
        Some(json!(Preset::find("kelp").unwrap().pack()))
    );
}

/// An account has one theme at a time, so trying a ready-made one must not
/// cost it the theme it made.
#[tokio::test]
async fn the_accounts_own_theme_survives_choosing_another() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    set_theme(&app, account, &acme()).await;
    let page = app.get(PAGE).cookie(&owner).send().await;
    assert!(is_in_use(&page.ok().text, "custom"));
    assert!(page.text.contains("Acme"));

    for other in ["harbour", "fish", "coral"] {
        assert!(choose(&app, &owner, other).await.redirect().is_some());
        let page = app.get(PAGE).cookie(&owner).send().await;
        let html = &page.ok().text;
        assert!(is_in_use(html, other), "{other}");
        assert!(
            radio(html, "custom")
                .unwrap()
                .contains(r#"data-name="Acme""#)
        );
    }
    // The studio opens it too, though it is not in use.
    let page = app
        .get("/account/theme?start=custom")
        .cookie(&owner)
        .send()
        .await;
    assert!(page.ok().text.contains(r#"value="Acme""#));

    assert!(choose(&app, &owner, "custom").await.redirect().is_some());
    assert_eq!(stored(&app, account).await, Some(json!(acme())));

    // Resetting puts it aside as well.
    let reset = app.post("/account/theme/reset").cookie(&owner).send().await;
    assert_eq!(reset.redirect(), Some("/settings/appearance?saved=1"));
    assert_eq!(stored(&app, account).await, None);
    let page = app.get(PAGE).cookie(&owner).send().await;
    assert!(radio(&page.ok().text, "custom").is_some());

    // And it is this account's alone.
    app.other_account("other@example.com").await;
    let stranger = app.login("other@example.com").await;
    let page = app.get(PAGE).cookie(&stranger).send().await;
    assert!(radio(&page.ok().text, "custom").is_none());
    assert!(!page.text.contains("Acme"));
}

#[tokio::test]
async fn a_brand_colour_opens_the_studio_with_both_palettes() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    for (mood, link) in [
        (Mood::Tinted, "/account/theme?brand=%230a7f5a"),
        (Mood::Bold, "/account/theme?brand=%230a7f5a&mood=bold"),
    ] {
        let pack = ThemePack::from_brand("", Color([0x0a, 0x7f, 0x5a]), mood);
        let page = app.get(link).cookie(&owner).send().await;
        let html = &page.ok().text;
        for (scheme, palette) in [("dark", pack.dark), ("light", pack.light)] {
            assert!(html.contains(&format!(
                r#"name="{scheme}" type="checkbox" value="on" checked"#
            )));
            for (key, colour) in palette.unwrap().entries() {
                assert!(
                    html.contains(&format!(
                        r#"name="{scheme}.{key}" type="color" value="{colour}""#
                    )),
                    "{link} {scheme}.{key}"
                );
            }
        }
        assert!(html.contains(&format!(r#"value="{}" checked"#, mood.as_str())));
        assert!(html.contains(r##"name="brand" type="color" value="#0a7f5a""##));
        assert!(html.contains("Not saved yet."));
    }
    // What is not a colour opens the theme in use.
    let page = app
        .get("/account/theme?brand=red%22%3E")
        .cookie(&owner)
        .send()
        .await;
    assert!(page.ok().text.contains("No changes yet."));
    assert!(!page.text.contains("red\""));
    assert_eq!(stored(&app, account).await, None);
}

#[tokio::test]
async fn moods_are_made_on_the_server() {
    let app = app().await;
    let owner = app.setup().await;
    let moods = app
        .get("/account/theme/moods?brand=%23c0392b&mood=bold")
        .cookie(&owner)
        .send()
        .await;
    let html = &moods.ok().text;
    assert_eq!(moods.header("cache-control"), Some("no-store"));
    assert!(!html.contains("<html"), "a part of a page");
    assert_eq!(html.matches(r#"name="mood""#).count(), 3);
    assert!(html.contains(r#"value="bold" checked"#), "{html}");
    let bold = acme();
    assert!(html.contains(&bold.dark.unwrap().bg.to_string()));
    assert_nothing_inline(html, "the moods");
    for bad in ["", "?brand=", "?brand=red", "?brand=%23c0392b%22%3E"] {
        let refused = app
            .get(&format!("/account/theme/moods{bad}"))
            .cookie(&owner)
            .send()
            .await;
        assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
        assert_eq!(refused.header("cache-control"), Some("no-store"), "{bad}");
    }
}

/// Each problem comes with its field and a colour that puts it right.
#[tokio::test]
async fn the_check_explains_problems_and_offers_fixes() {
    let app = app().await;
    let owner = app.setup().await;
    let form = palette_fields("dark", &Palette::FISH_DARK, &[("muted", "#3a5a6a")]);
    let checked = app
        .get(&format!("/account/theme/check?{}&radius=40", query(&form)))
        .cookie(&owner)
        .send()
        .await;
    checked.ok();
    assert_eq!(checked.header("cache-control"), Some("no-store"));
    let answer: Value = serde_json::from_str(&checked.text).unwrap();
    let said = answer["problems"]["dark.muted"][0].as_str().unwrap();
    assert!(said.starts_with("Hard to read on the page"), "{said}");
    assert!(said.ends_with("Try a lighter colour."), "{said}");
    assert!(answer["problems"]["radius"][0].is_string(), "{answer}");
    let fixes = answer["fixes"].as_object().unwrap();
    assert_eq!(fixes.len(), 1, "{answer}");
    let fix = fixes["dark.muted"].as_str().unwrap();

    // With the fix in place the draft previews.
    let form = palette_fields("dark", &Palette::FISH_DARK, &[("muted", fix)]);
    let css = app
        .get(&format!("/account/theme/preview.css?{}", query(&form)))
        .cookie(&owner)
        .send()
        .await;
    css.ok();

    // What is not a colour cannot be fixed, only reported.
    let checked = app
        .get("/account/theme/check?dark=on&dark.text=red%3B%7D")
        .cookie(&owner)
        .send()
        .await;
    let answer: Value = serde_json::from_str(&checked.ok().text).unwrap();
    assert!(answer["problems"]["dark.text"][0].is_string(), "{answer}");
    assert_eq!(answer["fixes"], json!({}));
}

/// The same without scripts: the button sends the form, which comes back
/// with the colours put right and nothing saved.
#[tokio::test]
async fn fixing_contrast_changes_the_form_and_saves_nothing() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let mut form = palette_fields("dark", &Palette::FISH_DARK, &[("muted", "#3a5a6a")]);
    form.push(("name".into(), "Acme".into()));
    let refused = app
        .post(STUDIO)
        .cookie(&owner)
        .form(&borrowed(&form))
        .send()
        .await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(refused.text.contains(r#"name="fix""#));
    assert!(!refused.text.contains(r#"id="fix-contrast" hidden"#));
    assert!(refused.text.contains(r#"id="fine-tune" open"#));

    form.push(("fix".into(), "on".into()));
    let fixed = app
        .post(STUDIO)
        .cookie(&owner)
        .form(&borrowed(&form))
        .send()
        .await;
    let html = &fixed.ok().text;
    assert!(html.contains("Hints (dark) is now #"), "{html}");
    assert!(!html.contains(r##"name="dark.muted" type="color" value="#3a5a6a""##));
    assert!(html.contains(r#"value="Acme""#));
    assert!(html.contains("data-unsaved"));
    assert!(html.contains(r#"id="fix-contrast" hidden"#));
    assert_eq!(stored(&app, account).await, None);
}

/// The switch sends `off` and then, when it is on, its own value. A form
/// without the field, as before there was one, keeps the scenery.
#[tokio::test]
async fn scenery_can_be_turned_off() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    for (sent, expected) in [
        (vec!["off"], json!(false)),
        (vec!["off", "on"], Value::Null),
        (vec!["off", "true"], json!(true)),
        (vec![], Value::Null),
    ] {
        let mut form = vec![("name", "Acme"), ("radius", "4")];
        form.extend(sent.iter().map(|value| ("scenery", *value)));
        let saved = app.post(STUDIO).cookie(&owner).form(&form).send().await;
        assert!(saved.redirect().is_some(), "{}", saved.text);
        let pack = stored(&app, account).await.unwrap();
        assert_eq!(pack["scenery"], expected, "{sent:?}");
        let page = app.get(STUDIO).cookie(&owner).send().await;
        let on = page
            .ok()
            .text
            .contains(r#"value="on" checked aria-describedby="h-scenery""#)
            || page
                .text
                .contains(r#"value="true" checked aria-describedby="h-scenery""#);
        assert_eq!(on, expected != json!(false), "{sent:?}");
    }
}

#[tokio::test]
async fn a_theme_opens_from_json_without_being_saved() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let import = async |json: &str| {
        app.post("/account/theme/import")
            .cookie(&owner)
            .form(&[("json", json)])
            .send()
            .await
    };
    let opened = import(&json!(acme()).to_string()).await;
    let html = &opened.ok().text;
    assert!(html.contains(r#"value="Acme""#));
    assert!(html.contains("data-unsaved"));

    // One with colours that cannot be read opens too, with them marked.
    let mut hard = json!(acme());
    hard["dark"]["muted"] = hard["dark"]["bg"].clone();
    let opened = import(&hard.to_string()).await;
    assert_eq!(opened.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(opened.text.contains(r#"id="e-dark.muted""#));

    for bad in ["", "not json <b>", "[]", r#"{"name": 3}"#] {
        let refused = import(bad).await;
        assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
        assert!(refused.text.contains(r#"id="e-json""#), "{bad}");
        assert!(!refused.text.contains("<b>\n</textarea>"), "{bad}");
        assert!(!refused.text.contains("not json <b>"), "{bad}");
    }
    assert_eq!(stored(&app, account).await, None);
}

#[tokio::test]
async fn the_theme_pages_have_nothing_inline() {
    let app = app().await;
    let owner = app.setup().await;
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;
    for (session, path) in [
        (&owner, "/settings/appearance"),
        (&owner, "/settings/appearance?theme=coral"),
        (&viewer, "/settings/appearance"),
        (&owner, "/account/theme"),
        (&owner, "/account/theme?brand=%23c0392b"),
        (&owner, "/account/theme/reset"),
    ] {
        let page = app.get(path).cookie(session).send().await;
        assert_nothing_inline(&page.ok().text, path);
        let policy = page.header("content-security-policy").unwrap();
        assert!(!policy.contains("unsafe-inline"), "{policy}");
    }
}

/// Every id is used once, so labels and messages point at one field.
#[tokio::test]
async fn ids_are_unique() {
    let app = app().await;
    let owner = app.setup().await;
    for path in [PAGE, STUDIO] {
        let page = app.get(path).cookie(&owner).send().await;
        let mut seen = std::collections::HashSet::new();
        for part in page.ok().text.split(" id=\"").skip(1) {
            let id = &part[..part.find('"').unwrap()];
            assert!(seen.insert(id), "{path}: {id}");
        }
    }
}

/// The gallery shows each theme's name, and the studio each choice, in the
/// font a theme would use. The stacks live in the core and in app.css.
#[test]
fn font_samples_use_the_stacks_themes_use() {
    let css = include_str!("../../assets/app.css");
    for font in FontStack::ALL {
        let name = font.as_str();
        let stack = font.css();
        assert!(
            css.contains(&format!(".font-{name} {{ font-family: {stack}; }}")),
            "{name}: {stack}"
        );
        assert!(
            css.contains(&format!(
                r#".font-field option[value="{name}"], .font-field:has(option[value="{name}"]:checked) .font-sample {{ font-family: {stack}; }}"#
            )),
            "{name}"
        );
    }
}
