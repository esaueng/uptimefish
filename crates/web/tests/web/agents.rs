//! Settings → Agents, and choosing where a monitor runs from.

use axum::http::StatusCode;
use uptimefish_core::LocationId;

use crate::harness::{App, app, app_with};

async fn enabled() -> App {
    app_with(|config| config.agents_enabled = true).await
}

/// The agent token a page shows once.
#[track_caller]
fn shown_token(text: &str) -> String {
    let marker = "<code class=\"secret\" tabindex=\"0\">";
    let start = text.find(marker).expect("a new token is shown") + marker.len();
    let token: String = text[start..].chars().take_while(|c| *c != '<').collect();
    assert!(token.starts_with("uwa_") && token.len() == 68, "{token}");
    token
}

/// An HTTP monitor's form fields, running from `runs_from`.
fn monitor_form<'a>(name: &'a str, runs_from: &'a str) -> Vec<(&'a str, &'a str)> {
    vec![
        ("name", name),
        ("type", "http"),
        ("interval", "60"),
        ("timeout", "10"),
        ("failure_threshold", "1"),
        ("url", "https://printer.office.example/"),
        ("method", "GET"),
        ("accepted_status", "200-299"),
        ("runs_from", runs_from),
    ]
}

#[tokio::test]
async fn agents_are_hidden_unless_enabled() {
    let app = app().await;
    let owner = app.setup().await;
    let page = app.get("/channels").cookie(&owner).send().await;
    page.ok();
    assert!(!page.text.contains("/settings/agents"));
    let response = app.get("/settings/agents").cookie(&owner).send().await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);
    let response = app
        .post("/settings/agents")
        .cookie(&owner)
        .form(&[("name", "nas")])
        .send()
        .await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);
    let form = app.get("/monitors/new").cookie(&owner).send().await;
    form.ok();
    assert!(!form.text.contains("Runs from"));
}

#[tokio::test]
async fn owners_add_an_agent_and_see_its_token_once() {
    let app = enabled().await;
    let owner = app.setup().await;
    let page = app.get("/channels").cookie(&owner).send().await;
    assert!(page.text.contains("href=\"/settings/agents\""));

    let created = app
        .post("/settings/agents")
        .cookie(&owner)
        .form(&[("name", "Office <NAS>")])
        .send()
        .await;
    created.ok();
    let token = shown_token(&created.text);
    assert!(created.text.contains("later release"), "{}", created.text);
    assert!(
        created.text.contains("Office &#60;NAS&#62;")
            || created.text.contains("Office &lt;NAS&gt;")
    );
    assert!(!created.text.contains("Office <NAS>"));
    let account = app.account_of(crate::harness::OWNER).await;
    let agents = app.store.agents(account).await.unwrap();
    assert_eq!(agents.len(), 1);
    let id = agents[0].id.get();

    // Never again.
    let list = app.get("/settings/agents").cookie(&owner).send().await;
    list.ok();
    assert!(list.text.contains("Never connected"));
    assert!(!list.text.contains(&token));
    let shown = app
        .get(&format!("/settings/agents/{id}"))
        .cookie(&owner)
        .send()
        .await;
    shown.ok();
    assert!(!shown.text.contains(&token));
    assert!(shown.text.contains("New token"));

    // A second token, then no more until one is revoked.
    let second = app
        .post(&format!("/settings/agents/{id}/tokens"))
        .cookie(&owner)
        .send()
        .await;
    second.ok();
    shown_token(&second.text);
    assert!(!second.text.contains("New token</button>"));
    let third = app
        .post(&format!("/settings/agents/{id}/tokens"))
        .cookie(&owner)
        .send()
        .await;
    assert_eq!(third.status, StatusCode::CONFLICT);

    let tokens = app
        .store
        .agent_tokens(account, LocationId(id))
        .await
        .unwrap();
    let first = tokens[0].id.get();
    let confirm = app
        .get(&format!("/settings/agents/{id}/tokens/{first}/revoke"))
        .cookie(&owner)
        .send()
        .await;
    confirm.ok();
    let revoked = app
        .post(&format!("/settings/agents/{id}/tokens/{first}/revoke"))
        .cookie(&owner)
        .send()
        .await;
    let to = format!("/settings/agents/{id}");
    assert_eq!(revoked.redirect(), Some(to.as_str()), "{}", revoked.text);
    let tokens = app
        .store
        .agent_tokens(account, LocationId(id))
        .await
        .unwrap();
    assert!(tokens[0].revoked_at.is_some());

    let empty = app
        .post("/settings/agents")
        .cookie(&owner)
        .form(&[("name", "  ")])
        .send()
        .await;
    assert_eq!(empty.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(empty.text.contains("aria-invalid=\"true\""));

    let deleted = app
        .post(&format!("/settings/agents/{id}/delete"))
        .cookie(&owner)
        .send()
        .await;
    assert_eq!(
        deleted.redirect(),
        Some("/settings/agents"),
        "{}",
        deleted.text
    );
    assert!(app.store.agents(account).await.unwrap().is_empty());
}

#[tokio::test]
async fn viewers_see_agents_but_cannot_change_them() {
    let app = enabled().await;
    let owner = app.setup().await;
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;
    app.post("/settings/agents")
        .cookie(&owner)
        .form(&[("name", "nas")])
        .send()
        .await
        .ok();
    let account = app.account_of(crate::harness::OWNER).await;
    let id = app.store.agents(account).await.unwrap()[0].id.get();

    let tabs = app.get("/channels").cookie(&viewer).send().await;
    assert!(tabs.text.contains("href=\"/settings/agents\""));
    let list = app.get("/settings/agents").cookie(&viewer).send().await;
    list.ok();
    assert!(list.text.contains("nas"));
    assert!(!list.text.contains("Add agent"));
    let shown = app
        .get(&format!("/settings/agents/{id}"))
        .cookie(&viewer)
        .send()
        .await;
    shown.ok();
    assert!(!shown.text.contains("New token"));
    assert!(!shown.text.contains("Revoke"));
    assert!(!shown.text.contains("Delete agent"));

    for path in [
        "/settings/agents".to_owned(),
        format!("/settings/agents/{id}/tokens"),
        format!("/settings/agents/{id}/tokens/1/revoke"),
        format!("/settings/agents/{id}/delete"),
    ] {
        let response = app
            .post(&path)
            .cookie(&viewer)
            .form(&[("name", "mine")])
            .send()
            .await;
        assert_eq!(response.status, StatusCode::FORBIDDEN, "{path}");
    }
    assert_eq!(app.store.agents(account).await.unwrap().len(), 1);
    assert_eq!(
        app.store
            .agent_tokens(account, LocationId(id))
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn another_accounts_agent_is_not_found() {
    let app = enabled().await;
    let owner = app.setup().await;
    let other = app.other_account("other@example.com").await;
    let theirs = app
        .store
        .create_agent(other, "theirs", app.now())
        .await
        .unwrap();
    let id = theirs.id.get();
    let response = app
        .get(&format!("/settings/agents/{id}"))
        .cookie(&owner)
        .send()
        .await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);
    let response = app
        .post(&format!("/settings/agents/{id}/tokens"))
        .cookie(&owner)
        .send()
        .await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);
    let response = app
        .post(&format!("/settings/agents/{id}/delete"))
        .cookie(&owner)
        .send()
        .await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);
    // Nor can a monitor run from it.
    let response = app
        .post("/monitors")
        .cookie(&owner)
        .form(&monitor_form("sneaky", &id.to_string()))
        .send()
        .await;
    assert_eq!(response.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(app.store.agents(other).await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_monitor_runs_from_the_chosen_agent() {
    let app = enabled().await;
    let owner = app.setup().await;
    app.post("/settings/agents")
        .cookie(&owner)
        .form(&[("name", "Office NAS")])
        .send()
        .await
        .ok();
    let account = app.account_of(crate::harness::OWNER).await;
    let agent = app.store.agents(account).await.unwrap()[0].id;

    let form = app.get("/monitors/new").cookie(&owner).send().await;
    form.ok();
    assert!(form.text.contains("Runs from"));
    assert!(form.text.contains("Agent: Office NAS"));

    let created = app
        .post("/monitors")
        .cookie(&owner)
        .form(&monitor_form("printer", &agent.get().to_string()))
        .send()
        .await;
    let location = created.redirect().expect("saved").to_owned();
    let monitor = app.store.monitors(account).await.unwrap().remove(0);
    assert_eq!(monitor.location, Some(agent));
    let page = app.get(&location).cookie(&owner).send().await;
    page.ok();
    assert!(page.text.contains("Agent Office NAS"), "{}", page.text);

    let id = monitor.monitor.id.get();
    let edit = app
        .get(&format!("/monitors/{id}/edit"))
        .cookie(&owner)
        .send()
        .await;
    edit.ok();
    let selected = format!("<option value=\"{}\" selected>", agent.get());
    assert!(edit.text.contains(&selected), "{}", edit.text);

    // While it runs from an agent, the agent cannot be deleted.
    let refused = app
        .post(&format!("/settings/agents/{}/delete", agent.get()))
        .cookie(&owner)
        .send()
        .await;
    assert_eq!(refused.status, StatusCode::CONFLICT);

    let moved = app
        .post(&format!("/monitors/{id}"))
        .cookie(&owner)
        .form(&monitor_form("printer", "server"))
        .send()
        .await;
    assert!(moved.redirect().is_some(), "{}", moved.text);
    let monitor = app.store.monitors(account).await.unwrap().remove(0);
    assert_eq!(monitor.location, None);

    let nonsense = app
        .post(&format!("/monitors/{id}"))
        .cookie(&owner)
        .form(&monitor_form("printer", "somewhere"))
        .send()
        .await;
    assert_eq!(nonsense.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(nonsense.text.contains("e-runs-from"));
}

#[tokio::test]
async fn a_form_without_the_choice_keeps_where_a_monitor_runs_from() {
    let app = enabled().await;
    let owner = app.setup().await;
    app.post("/settings/agents")
        .cookie(&owner)
        .form(&[("name", "nas")])
        .send()
        .await
        .ok();
    let account = app.account_of(crate::harness::OWNER).await;
    let agent = app.store.agents(account).await.unwrap()[0].id;
    app.post("/monitors")
        .cookie(&owner)
        .form(&monitor_form("printer", &agent.get().to_string()))
        .send()
        .await;
    let id = app.store.monitors(account).await.unwrap()[0]
        .monitor
        .id
        .get();
    let mut fields = monitor_form("printer 2", "");
    fields.pop();
    let saved = app
        .post(&format!("/monitors/{id}"))
        .cookie(&owner)
        .form(&fields)
        .send()
        .await;
    assert!(saved.redirect().is_some(), "{}", saved.text);
    let monitor = app.store.monitors(account).await.unwrap().remove(0);
    assert_eq!(monitor.monitor.name, "printer 2");
    assert_eq!(monitor.location, Some(agent));
}
