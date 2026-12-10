//! Checks the shape of `deploy/docker-compose.twingate.yml`: the Twingate
//! client alone holds `NET_ADMIN`, both containers share a network neither
//! owns, the client mounts only its key file, read-only, and Uptime Fish is
//! pointed at the same file and interface.

const COMPOSE: &str = include_str!("../../../deploy/docker-compose.twingate.yml");
const DOCKERFILE: &str = include_str!("../../../deploy/Dockerfile");

/// Each service's lines, by service name, from the two-space indented
/// `services:` block, comments left out.
fn services() -> Vec<(String, Vec<String>)> {
    let mut services: Vec<(String, Vec<String>)> = Vec::new();
    let mut inside = false;
    for line in COMPOSE.lines() {
        if line == "services:" {
            inside = true;
            continue;
        }
        if inside && !line.is_empty() && !line.starts_with(' ') && !line.starts_with('#') {
            break;
        }
        if !inside || line.trim_start().starts_with('#') || line.trim().is_empty() {
            continue;
        }
        if let Some(name) = line.strip_prefix("  ").and_then(|l| l.strip_suffix(':'))
            && !name.starts_with(' ')
        {
            services.push((name.to_owned(), Vec::new()));
            continue;
        }
        if let Some((_, lines)) = services.last_mut() {
            lines.push(line.to_owned());
        }
    }
    services
}

fn service(name: &str) -> Vec<String> {
    services()
        .into_iter()
        .find(|(service, _)| service == name)
        .unwrap_or_else(|| panic!("no {name} service"))
        .1
}

/// The service's top-level keys, such as `restart: unless-stopped`.
fn keys(name: &str) -> Vec<String> {
    service(name)
        .iter()
        .filter_map(|line| line.strip_prefix("    "))
        .filter(|rest| !rest.starts_with(' ') && !rest.starts_with('-'))
        .map(str::to_owned)
        .collect()
}

/// The service's lines, trimmed.
fn lines(name: &str) -> Vec<String> {
    service(name)
        .iter()
        .map(|line| line.trim().to_owned())
        .collect()
}

#[test]
fn the_client_is_the_official_image_pinned_by_digest() {
    let keys = keys("twingate");
    let image = keys
        .iter()
        .find_map(|key| key.strip_prefix("image: "))
        .expect("an image");
    let (name, digest) = image.split_once('@').expect("pinned by digest");
    assert!(name.starts_with("twingate/client:2"), "{image}");
    assert!(!name.ends_with(":latest"), "{image}");
    assert!(
        digest.starts_with("sha256:") && digest.len() == 71,
        "{image}"
    );
    // Started again after exiting without a key.
    assert!(keys.iter().any(|k| k == "restart: unless-stopped"));
    // Never built here: the client is Twingate's, unchanged.
    assert!(!keys.iter().any(|k| k.starts_with("build")));
    assert!(!keys.iter().any(|k| k.starts_with("entrypoint")));
    assert!(!keys.iter().any(|k| k.starts_with("command")));
}

#[test]
fn only_the_client_holds_net_admin_and_the_tunnel() {
    let client = lines("twingate");
    assert!(client.iter().any(|l| l == "- NET_ADMIN"));
    assert!(client.iter().any(|l| l == "- /dev/net/tun:/dev/net/tun"));
    for name in ["uptimefish", "network"] {
        let lines = lines(name);
        assert!(!lines.iter().any(|l| l.starts_with("cap_add")), "{name}");
        assert!(!lines.iter().any(|l| l.contains("/dev/net/tun")), "{name}");
        assert!(!lines.iter().any(|l| l.starts_with("privileged")), "{name}");
    }
}

/// A restart of the container that owns a shared network leaves the others
/// on it with only loopback until they restart too, so neither Twingate nor
/// Uptime Fish may own it: a holder that never restarts on its own does.
#[test]
fn twingate_and_uptimefish_share_a_network_neither_owns() {
    for joiner in ["twingate", "uptimefish"] {
        let keys = keys(joiner);
        assert!(
            keys.iter().any(|k| k == "network_mode: service:network"),
            "{joiner} must join the network service: {keys:?}"
        );
        // Docker refuses a hostname on a container that joins another's
        // network.
        assert!(!keys.iter().any(|k| k.starts_with("hostname:")), "{joiner}");
        // Restarted with the holder, onto its new network.
        let lines = service(joiner).join("\n");
        assert!(
            lines.contains(
                "      network:\n        condition: service_started\n        restart: true"
            ),
            "{joiner}"
        );
    }
    assert!(keys("uptimefish").iter().any(|k| k == "ports: !reset []"));
    assert!(!keys("twingate").iter().any(|k| k.starts_with("ports:")));
    let holder = keys("network");
    assert!(holder.iter().any(|k| k == "ports:"));
    assert!(holder.iter().any(|k| k == "hostname: uptimefish"));
    assert!(holder.iter().any(|k| k == "restart: unless-stopped"));
    assert!(!holder.iter().any(|k| k.starts_with("network_mode:")));
    assert!(
        holder
            .iter()
            .any(|k| k.starts_with("image: registry.k8s.io/pause:") && k.contains("@sha256:"))
    );
    // Loopback only: a reverse proxy goes in front.
    let published: Vec<&str> = COMPOSE
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("- \"") && line.contains(":8080"))
        .collect();
    assert_eq!(published, [r#"- "127.0.0.1:8080:8080""#]);
}

/// The image ships settings in /etc/twingate, so only the key file is
/// mounted there, read-only, from the volume Uptime Fish writes it to.
#[test]
fn the_client_mounts_only_its_key_file_read_only() {
    let client = service("twingate").join("\n");
    assert!(
        client.contains(
            "      - type: volume\n        source: twingate-key\n        target: /etc/twingate/service_key.json\n        read_only: true\n        volume:\n          subpath: service_key.json"
        ),
        "{client}"
    );
    assert!(!client.contains(":/etc/twingate\n"));
    assert!(!client.contains("target: /etc/twingate\n"));
    // The volume is seeded from Uptime Fish's image, so the file exists
    // before the client's container mounts it.
    assert!(client.contains("      uptimefish:\n        condition: service_started"));

    let uptimefish = lines("uptimefish");
    assert!(uptimefish.contains(&"- twingate-key:/var/lib/uptimefish-twingate".to_owned()));
    assert!(uptimefish.contains(&"UPTIMEFISH_CHECKS_NETWORK: public".to_owned()));
    assert!(uptimefish.contains(&"UPTIMEFISH_CHECKS_TWINGATE_INTERFACE: sdwan0".to_owned()));
    assert!(
        uptimefish.contains(
            &"UPTIMEFISH_CHECKS_TWINGATE_KEY_PATH: /var/lib/uptimefish-twingate/service_key.json"
                .to_owned()
        )
    );
    assert!(DOCKERFILE.contains(
        "COPY --from=builder --chown=10001:10001 /out/twingate /var/lib/uptimefish-twingate"
    ));
    assert!(DOCKERFILE.contains(": > /out/twingate/service_key.json"));
    assert!(DOCKERFILE.contains("chmod 600 /out/twingate/service_key.json"));
}
