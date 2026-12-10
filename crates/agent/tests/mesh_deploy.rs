//! The agent's Tailscale and Twingate Compose overlays match the server's:
//! the same pinned images, the same Tailscale sidecar script (whose
//! behaviour `crates/server/tests/tailscale_sidecar.rs` checks), a `pause`
//! holder for the shared network, no published ports, and the mesh's
//! secrets kept out of the agent's reach and out of the logs.

const AGENT: &str = include_str!("../../../deploy/docker-compose.agent.yml");
const AGENT_TAILSCALE: &str = include_str!("../../../deploy/docker-compose.agent.tailscale.yml");
const AGENT_TWINGATE: &str = include_str!("../../../deploy/docker-compose.agent.twingate.yml");
const SERVER_TAILSCALE: &str = include_str!("../../../deploy/docker-compose.tailscale.yml");
const SERVER_TWINGATE: &str = include_str!("../../../deploy/docker-compose.twingate.yml");
const DEPLOY_README: &str = include_str!("../../../deploy/README.md");

/// The lines of `service` in `compose`, without comments.
fn service(compose: &str, name: &str) -> Vec<String> {
    let header = format!("  {name}:");
    let lines: Vec<&str> = compose.lines().collect();
    let start = lines
        .iter()
        .position(|line| *line == header)
        .unwrap_or_else(|| panic!("no {name} service"));
    lines[start + 1..]
        .iter()
        .take_while(|line| line.is_empty() || line.starts_with("   "))
        .filter(|line| !line.trim_start().starts_with('#') && !line.trim().is_empty())
        .map(|line| line.to_string())
        .collect()
}

/// The `image:` of `service`.
fn image(compose: &str, name: &str) -> String {
    service(compose, name)
        .into_iter()
        .find_map(|line| line.trim().strip_prefix("image: ").map(str::to_owned))
        .unwrap_or_else(|| panic!("{name} has no image"))
}

/// The Tailscale service's entrypoint script.
fn script(compose: &str) -> String {
    let lines = service(compose, "tailscale");
    let start = lines.iter().position(|line| line.trim() == "- |").unwrap();
    lines[start + 1..]
        .iter()
        .take_while(|line| line.starts_with("        "))
        .cloned()
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn the_images_are_the_servers_pinned_ones() {
    assert_eq!(
        image(AGENT_TAILSCALE, "tailscale"),
        image(SERVER_TAILSCALE, "tailscale")
    );
    assert_eq!(
        image(AGENT_TWINGATE, "twingate"),
        image(SERVER_TWINGATE, "twingate")
    );
    for (agent, server) in [
        (AGENT_TAILSCALE, SERVER_TAILSCALE),
        (AGENT_TWINGATE, SERVER_TWINGATE),
    ] {
        let pause = image(agent, "network");
        assert!(pause.starts_with("registry.k8s.io/pause:"), "{pause}");
        assert!(pause.contains("@sha256:"), "{pause}");
        assert_eq!(pause, image(server, "network"));
    }
}

#[test]
fn the_tailscale_sidecar_runs_the_servers_script() {
    let agent = script(AGENT_TAILSCALE);
    let server = script(SERVER_TAILSCALE);
    assert!(!server.is_empty());
    // Only the device's name differs, so the server's sidecar tests cover
    // the agent's: a tagged join with the shields up, the login link
    // hidden from the log.
    assert_eq!(
        agent,
        server.replace("--hostname=uptimefish ", "--hostname=uptimefish-agent ")
    );
    assert!(agent.contains("--advertise-tags=tag:uptimefish --shields-up"));
    assert!(agent.contains("login link hidden"));
}

#[test]
fn the_agent_shares_a_network_held_by_pause_and_publishes_nothing() {
    for (compose, mesh) in [(AGENT_TAILSCALE, "tailscale"), (AGENT_TWINGATE, "twingate")] {
        for joiner in [mesh, "agent"] {
            let lines = service(compose, joiner);
            assert!(
                lines.contains(&"    network_mode: service:network".to_owned()),
                "{mesh}: {joiner}"
            );
        }
        for name in ["network", mesh, "agent"] {
            assert!(
                !service(compose, name)
                    .iter()
                    .any(|line| line.trim() == "ports:" || line.contains("ports: ")),
                "{mesh}: {name} publishes a port"
            );
        }
        assert!(
            !service(AGENT, "agent")
                .iter()
                .any(|line| line.contains("ports"))
        );
        // Only the mesh's client gets the tunnel and NET_ADMIN.
        assert!(service(compose, mesh).contains(&"      - NET_ADMIN".to_owned()));
        let agent = service(compose, "agent").join("\n");
        assert!(!agent.contains("cap_add") && !agent.contains("devices"));
        assert!(!agent.contains("read_only: false") && !agent.contains("user:"));
    }
    // The base file keeps the agent read-only, without capabilities.
    let base = service(AGENT, "agent");
    for line in [
        "    read_only: true",
        "    cap_drop: [ALL]",
        "    user: \"10001:10001\"",
    ] {
        assert!(base.contains(&line.to_owned()), "{line}");
    }
}

#[test]
fn the_agent_reads_the_mesh_and_holds_no_mesh_secret() {
    let agent = service(AGENT_TAILSCALE, "agent");
    assert!(agent.contains(
        &"      UPTIMEFISH_AGENT_TAILSCALE_SOCKET: /var/run/tailscale/tailscaled.sock".to_owned()
    ));
    assert!(agent.contains(&"      - tailscale-socket:/var/run/tailscale:ro".to_owned()));
    assert!(!agent.iter().any(|line| line.contains("tailscale-state")));

    let agent = service(AGENT_TWINGATE, "agent");
    assert!(agent.contains(&"      UPTIMEFISH_AGENT_TWINGATE_INTERFACE: sdwan0".to_owned()));
    assert!(!agent.iter().any(|line| line.contains("service_key")));
    // The key is the client's file alone, mounted read-only, never the
    // whole of /etc/twingate, which holds the image's own settings.
    let client = service(AGENT_TWINGATE, "twingate").join("\n");
    assert!(client.contains(
        "      - type: bind\n        source: ./secrets/twingate/service_key.json\n        \
         target: /etc/twingate/service_key.json\n        read_only: true\n        \
         bind:\n          create_host_path: false"
    ));
    assert!(!client.contains("target: /etc/twingate\n"));
}

#[test]
fn the_readme_documents_the_settings_and_the_overlays() {
    for text in [
        "docker-compose.agent.tailscale.yml",
        "docker-compose.agent.twingate.yml",
        "| `tailscale_socket` |",
        "| `twingate_interface` |",
        "UPTIMEFISH_AGENT_TAILSCALE_SOCKET",
        "UPTIMEFISH_AGENT_TWINGATE_INTERFACE",
        "### Private networks for the agent",
        "**One mesh per agent, and one mesh per network namespace.**",
    ] {
        assert!(DEPLOY_README.contains(text), "{text}");
    }
    // Neither overlay suggests combining them, and the README never shows
    // both overlays in one command.
    for overlay in [AGENT_TAILSCALE, AGENT_TWINGATE] {
        assert!(overlay.contains("never both"));
    }
    assert!(!DEPLOY_README.lines().any(|line| {
        line.contains("docker-compose.agent.tailscale.yml")
            && line.contains("docker-compose.agent.twingate.yml")
    }));
    // The login link's copy in Tailscale's own log is documented for the
    // agent as for the server.
    assert!(AGENT_TAILSCALE.contains("keeps a copy of the link"));
    assert_eq!(
        DEPLOY_README
            .matches("Tailscale's own diagnostic log keeps a copy")
            .count(),
        2
    );
}
