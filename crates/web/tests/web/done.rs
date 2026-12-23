//! What a form did is said once, on the page it leads to.

use crate::harness::{App, OWNER, Response, app};

/// The `uf_done` cookie a response sets, as a browser would send it back.
fn done(response: &Response) -> Option<String> {
    let set = response.headers.get_all("set-cookie").iter();
    set.filter_map(|value| value.to_str().ok())
        .find(|value| value.starts_with("uf_done="))
        .map(|value| value.split(';').next().unwrap().to_owned())
}

async fn load(app: &App, owner: &str, path: &str, cookie: &str) -> Response {
    let page = app.get(path).cookie(owner).with_cookie(cookie).send().await;
    page.ok();
    page
}

#[tokio::test]
async fn a_form_is_answered_once() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let id = app.http_monitor(account, "Site", "https://example.com/");
    let id = id.await;
    let paused = app.post(&format!("/monitors/{id}/pause")).cookie(&owner);
    let paused = paused.send().await;
    let cookie = done(&paused).unwrap();
    assert_eq!(cookie, "uf_done=monitor-paused.1");
    let whole = paused.header("set-cookie").unwrap();
    for part in ["Path=/", "Max-Age=60", "HttpOnly", "SameSite=Lax", "Secure"] {
        assert!(whole.contains(part), "{whole}");
    }

    // A background refresh in between does not use it up.
    let live = app.get(&format!("/monitors/{id}/live")).cookie(&owner);
    let live = live.header("hx-request", "true").with_cookie(&cookie);
    let live = live.send().await;
    assert_eq!(done(&live), None);

    let page = load(&app, &owner, paused.redirect().unwrap(), &cookie).await;
    assert!(
        page.text
            .contains("id=\"done\" role=\"status\">Monitor paused.<")
    );
    assert_eq!(done(&page).as_deref(), Some("uf_done="), "gone with it");
    assert_eq!(page.header("cache-control"), Some("no-store"));

    // Nothing but the fixed codes is said.
    for odd in [
        "uf_done=<b>hi.1",
        "uf_done=nope.1",
        "uf_done=monitor-paused",
    ] {
        let page = load(&app, &owner, "/", odd).await;
        assert!(!page.text.contains("id=\"done\""), "{odd}");
    }
}

#[tokio::test]
async fn bulk_actions_say_how_many() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let mut ids = Vec::new();
    for name in ["One", "Two", "Three"] {
        let id = app.http_monitor(account, name, "https://example.com/");
        ids.push(id.await.to_string());
    }
    let mut fields = vec![("action", "pause"), ("return", "/?sort=name&q=o")];
    fields.extend(ids.iter().map(|id| ("id", id.as_str())));
    let sent = app.post("/monitors/bulk").cookie(&owner).form(&fields);
    let sent = sent.send().await;
    let back = sent.redirect().unwrap();
    assert!(back.contains("q=o") && !back.contains("paused"), "{back}");
    let page = load(&app, &owner, back, &done(&sent).unwrap()).await;
    assert!(page.text.contains(">3 monitors paused.<"));
}

/// A published status page is linked to; a draft says that it is one. The
/// public page itself neither says nor varies by any of this.
#[tokio::test]
async fn a_saved_status_page_leads_to_it() {
    let app = app().await;
    let owner = app.setup().await;
    for (slug, published, words) in [
        (
            "live",
            true,
            "Everyone can see it. <a href=\"/status/live\">Open the page</a>",
        ),
        ("draft", false, "Nobody can see it until you publish it."),
    ] {
        let mut fields = vec![("title", "Acme"), ("slug", slug), ("bar_window", "90d")];
        if published {
            fields.push(("published", "on"));
        }
        let sent = app.post("/status-pages").cookie(&owner).form(&fields);
        let sent = sent.send().await;
        assert_eq!(sent.redirect(), Some("/status-pages"), "{}", sent.text);
        let page = load(&app, &owner, "/status-pages", &done(&sent).unwrap()).await;
        assert!(page.text.contains(words), "{slug}: {}", page.text);
    }
    let public = load(&app, &owner, "/status/live", "uf_done=page-live.1").await;
    assert!(!public.text.contains("id=\"done\""));
    assert_eq!(done(&public), None);
    let vary = public
        .header("vary")
        .unwrap_or_default()
        .to_ascii_lowercase();
    assert!(!vary.contains("cookie"), "{vary}");
}
