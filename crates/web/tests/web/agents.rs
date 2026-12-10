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

/// Undoes the HTML escaping of text in a page.
fn unescape(text: &str) -> String {
    text.replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&#34;", "\"")
        .replace("&quot;", "\"")
        .replace("&#60;", "<")
        .replace("&lt;", "<")
        .replace("&#62;", ">")
        .replace("&gt;", ">")
        .replace("&#38;", "&")
        .replace("&amp;", "&")
}

/// The install command a page shows with a new token, as it would be
/// pasted.
#[track_caller]
fn install_command(text: &str) -> String {
    let marker = "<pre class=\"snippet install-command\"";
    let start = text.find(marker).expect("an install command is shown");
    let rest = &text[start..];
    let start = rest.find("<code>").unwrap() + "<code>".len();
    let end = rest.find("</code>").unwrap();
    unescape(&rest[start..end])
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
    let command = install_command(&created.text);
    // The token is pasted at the prompt, never part of the command, so it
    // stays out of shell history.
    assert!(!command.contains(&token), "{command}");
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

#[tokio::test]
async fn a_new_token_comes_with_a_command_that_installs_the_agent() {
    let app = enabled().await;
    let owner = app.setup().await;
    let created = app
        .post("/settings/agents")
        .cookie(&owner)
        .form(&[
            ("name", "nas"),
            ("ranges", " 10.0.0.0/8, 192.168.1.5 ,10.0.0.0/8"),
        ])
        .send()
        .await;
    created.ok();
    let token = shown_token(&created.text);
    let command = install_command(&created.text);
    let account = app.account_of(crate::harness::OWNER).await;
    let id = app.store.agents(account).await.unwrap()[0].id.get();
    // Named after this server, https://uptime.example, and the agent.
    let name = format!("uptimefish-agent-uptime-example-07c5f3c9-{id}");
    let image = format!(
        "'ghcr.io/esaueng/uptimefish-agent:{}'",
        env!("CARGO_PKG_VERSION")
    );
    let expected = [
        "docker run --rm -it --network none \\".to_owned(),
        format!("    -v {name}:/run/secrets/uptimefish-agent \\"),
        format!("    {image} save-token \\"),
        format!("  && docker run -d --name {name} --restart unless-stopped \\"),
        "    --read-only --cap-drop ALL --security-opt no-new-privileges \\".to_owned(),
        format!("    -v {name}:/run/secrets/uptimefish-agent:ro \\"),
        format!(
            "    -e UPTIMEFISH_AGENT_SERVER_URL='{}' \\",
            crate::harness::BASE
        ),
        "    -e UPTIMEFISH_AGENT_ALLOW_CIDRS='10.0.0.0/8,192.168.1.5/32' \\".to_owned(),
        format!("    {image}"),
    ]
    .join("\n");
    assert_eq!(command, expected);
    assert!(!command.contains(&token));
    // The token has its own box, and the page says to paste it when asked.
    assert!(created.text.contains("paste the token above"));
    // https and real ranges: nothing to warn about.
    assert!(!created.text.contains("id=\"install-url\""));
    assert!(!created.text.contains("id=\"install-public-only\""));
    assert!(created.text.contains(&format!(
        "run only <code>docker run --rm -it --network none -v {name}:/run/secrets/uptimefish-agent"
    )));
    assert!(
        created
            .text
            .contains("save-token --replace</code>, paste the new token")
    );
    // A second install that met this name is told to give this server
    // its own address and make a new token, never to edit the name by hand
    // or to replace the token: that would take another agent's.
    assert!(
        created
            .text
            .contains("set <code>server.base_url</code> on this server to its own address, create a new token here, and run the command shown then")
    );
    assert!(!created.text.contains(&format!("{name}-2")));
    assert!(
        created
            .text
            .contains("Never use <code>--replace</code> to get past that stop")
    );
    assert!(created.text.contains("docker-compose.agent.yml"));
    // The form is cleared, and the ranges are not kept anywhere.
    assert!(
        created
            .text
            .contains("id=\"f-ranges\" name=\"ranges\" type=\"text\" value=\"\""),
        "{}",
        created.text
    );
    let shown = app
        .get(&format!("/settings/agents/{id}"))
        .cookie(&owner)
        .send()
        .await;
    shown.ok();
    assert!(!shown.text.contains("192.168.1.5"));
    assert!(!shown.text.contains("install-command"));
    assert!(shown.text.contains("Private ranges it may reach"));

    // A new token without ranges: the agent reaches public addresses
    // only, and no range is put in for it.
    let second = app
        .post(&format!("/settings/agents/{id}/tokens"))
        .cookie(&owner)
        .form(&[("ranges", "")])
        .send()
        .await;
    second.ok();
    let token = shown_token(&second.text);
    let command = install_command(&second.text);
    assert!(!command.contains(&token), "{command}");
    assert!(!command.contains("ALLOW_CIDRS"), "{command}");
    assert!(command.contains(&format!("--name {name} ")), "{command}");
    assert!(second.text.contains("id=\"install-public-only\""));
    assert!(second.text.contains("check public addresses only"));
}

#[tokio::test]
async fn agents_on_one_machine_get_their_own_volume_and_container() {
    let app = enabled().await;
    let owner = app.setup().await;
    let mut names = Vec::new();
    for agent in ["office", "lab"] {
        let created = app
            .post("/settings/agents")
            .cookie(&owner)
            .form(&[("name", agent)])
            .send()
            .await;
        created.ok();
        let command = install_command(&created.text);
        let start = command.find("--name ").unwrap() + "--name ".len();
        let name: String = command[start..].chars().take_while(|c| *c != ' ').collect();
        assert!(
            command.contains(&format!("-v {name}:/run/secrets/uptimefish-agent \\")),
            "{command}"
        );
        assert!(
            command.contains(&format!("-v {name}:/run/secrets/uptimefish-agent:ro")),
            "{command}"
        );
        names.push(name);
    }
    let account = app.account_of(crate::harness::OWNER).await;
    let mut ids: Vec<u64> = app
        .store
        .agents(account)
        .await
        .unwrap()
        .iter()
        .map(|agent| agent.id.get())
        .collect();
    ids.sort_unstable();
    let mut expected: Vec<String> = ids
        .iter()
        .map(|id| format!("uptimefish-agent-uptime-example-07c5f3c9-{id}"))
        .collect();
    names.sort();
    expected.sort();
    assert_eq!(names, expected);
}

#[tokio::test]
async fn a_new_token_needs_a_form_that_reads() {
    let app = enabled().await;
    let owner = app.setup().await;
    let account = app.account_of(crate::harness::OWNER).await;
    let agent = app
        .store
        .create_agent(account, "nas", app.now())
        .await
        .unwrap();
    let path = format!("/settings/agents/{}/tokens", agent.id.get());
    let form = "application/x-www-form-urlencoded";
    for (content_type, body, status) in [
        // Two values for one field.
        (
            form,
            b"ranges=10.0.0.0/8&ranges=10.1.0.0/16".to_vec(),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        // Not UTF-8.
        (
            form,
            b"ranges=%ff%fe".to_vec(),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        // Not a form at all.
        (
            "application/json",
            b"{\"ranges\":\"\"}".to_vec(),
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
        ),
        // Larger than any form may be.
        (
            form,
            format!("ranges={}", "1".repeat(70 * 1024)).into_bytes(),
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
    ] {
        let refused = app
            .post(&path)
            .cookie(&owner)
            .body(content_type, body.clone())
            .send()
            .await;
        assert_eq!(
            refused.status,
            status,
            "{}",
            String::from_utf8_lossy(&body[..body.len().min(60)])
        );
        assert!(!refused.text.contains("class=\"secret\""));
        assert!(
            app.store
                .agent_tokens(account, agent.id)
                .await
                .unwrap()
                .is_empty(),
            "a token was made"
        );
    }
    // No body at all, as from a page served before the form had fields, is
    // still a request for a token.
    let made = app.post(&path).cookie(&owner).send().await;
    made.ok();
    shown_token(&made.text);
    assert_eq!(
        app.store
            .agent_tokens(account, agent.id)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn ranges_the_agent_would_refuse_are_shown_inline_and_add_nothing() {
    let app = enabled().await;
    let owner = app.setup().await;
    let account = app.account_of(crate::harness::OWNER).await;
    for (ranges, says) in [
        ("10.0.0.0/8, nope", "nope: expected an address"),
        ("10.0.0.1/8", "the range is 10.0.0.0/8"),
        ("0.0.0.0/0", "the prefix length must be 1 to 32"),
        ("169.254.169.254", "lies inside a guarded range"),
        ("127.0.0.0/8", "lies inside a guarded range"),
    ] {
        let refused = app
            .post("/settings/agents")
            .cookie(&owner)
            .form(&[("name", "nas"), ("ranges", ranges)])
            .send()
            .await;
        assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY, "{ranges}");
        assert!(refused.text.contains("id=\"e-ranges\""), "{ranges}");
        assert!(refused.text.contains(says), "{ranges}: {}", refused.text);
        // What was typed is kept.
        assert!(refused.text.contains("value=\"nas\""));
        assert!(!refused.text.contains("install-command"));
    }
    let many: Vec<String> = (0..=256)
        .map(|i| format!("10.{}.{}.0/24", i / 256, i % 256))
        .collect();
    let refused = app
        .post("/settings/agents")
        .cookie(&owner)
        .form(&[("name", "nas"), ("ranges", many.join(",").as_str())])
        .send()
        .await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(refused.text.contains("List at most 256 ranges."));
    assert!(app.store.agents(account).await.unwrap().is_empty());

    // The same on the agent's page, and no token is made.
    let agent = app
        .store
        .create_agent(account, "nas", app.now())
        .await
        .unwrap();
    let id = agent.id.get();
    let refused = app
        .post(&format!("/settings/agents/{id}/tokens"))
        .cookie(&owner)
        .form(&[("ranges", "192.168.1.0/24, fd7a:115c:a1e0::53")])
        .send()
        .await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(refused.text.contains("id=\"e-ranges\""));
    assert!(refused.text.contains("lies inside a guarded range"));
    assert!(
        refused
            .text
            .contains("value=\"192.168.1.0/24, fd7a:115c:a1e0::53\"")
    );
    assert!(!refused.text.contains("class=\"secret\""));
    assert!(
        app.store
            .agent_tokens(account, agent.id)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn viewers_cannot_make_tokens_even_with_bad_ranges() {
    let app = enabled().await;
    let owner = app.setup().await;
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;
    let account = app.account_of(crate::harness::OWNER).await;
    let agent = app
        .store
        .create_agent(account, "nas", app.now())
        .await
        .unwrap();
    for (path, form) in [
        (
            "/settings/agents".to_owned(),
            vec![("name", "x"), ("ranges", "nope")],
        ),
        (
            format!("/settings/agents/{}/tokens", agent.id.get()),
            vec![("ranges", "nope")],
        ),
    ] {
        let response = app.post(&path).cookie(&viewer).form(&form).send().await;
        assert_eq!(response.status, StatusCode::FORBIDDEN, "{path}");
    }
}
