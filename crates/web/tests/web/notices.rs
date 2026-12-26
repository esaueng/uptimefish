//! What a form did is said once, on the page it leads to.

use crate::harness::{OWNER, Response, app};

/// The notice a response leaves for the next page, as `toast.js` reads it:
/// its kind, its words, and a link's words and path.
fn notice(response: &Response) -> Option<String> {
    let set = response.headers.get_all("set-cookie").iter();
    let value = set
        .filter_map(|value| value.to_str().ok())
        .find_map(|value| value.strip_prefix("uf_notice="))?;
    let value = value.split(';').next().unwrap();
    let (key, _) = url::form_urlencoded::parse(value.as_bytes()).next()?;
    Some(key.into_owned())
}

#[tokio::test]
async fn a_form_is_answered_once() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let id = app.http_monitor(account, "Site; <b>50%</b>|x", "https://example.com/");
    let id = id.await;
    let deleted = app.post(&format!("/monitors/{id}/delete")).cookie(&owner);
    let deleted = deleted.send().await;
    let words = notice(&deleted).unwrap();
    assert!(words.starts_with("good."), "{words}");
    let whole = deleted.header("set-cookie").unwrap();
    // Scripts read it, so it is not HttpOnly, and it is gone by itself soon.
    for part in ["Path=/", "Max-Age=30", "SameSite=Lax", "Secure"] {
        assert!(whole.contains(part), "{whole}");
    }
    assert!(!whole.contains("HttpOnly"));
    // Nothing of it is ever markup in the page.
    let page = app.get("/").cookie(&owner);
    let page = page.with_cookie("uf_notice=good.%3Cb%3Ehi").send().await;
    assert!(!page.ok().text.contains("<b>hi"));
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
            "good.Status page saved. Everyone can see it.|Open the page|/status/live",
        ),
        (
            "draft",
            false,
            "good.Status page saved. Nobody can see it until you publish it.",
        ),
    ] {
        let mut fields = vec![("title", "Acme"), ("slug", slug), ("bar_window", "90d")];
        if published {
            fields.push(("published", "on"));
        }
        let sent = app.post("/status-pages").cookie(&owner).form(&fields);
        let sent = sent.send().await;
        assert_eq!(sent.redirect(), Some("/status-pages"), "{}", sent.text);
        assert_eq!(notice(&sent).as_deref(), Some(words));
    }
    let public = app.get("/status/live").cookie(&owner);
    let public = public.with_cookie("uf_notice=good.Hi").send().await;
    assert_eq!(notice(&public), None);
    let vary = public.ok().header("vary");
    assert!(
        !vary
            .unwrap_or_default()
            .to_ascii_lowercase()
            .contains("cookie")
    );
}
