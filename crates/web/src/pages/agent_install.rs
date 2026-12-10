//! The command shown with a new agent token, which installs the agent with
//! Docker.
//!
//! It runs the agent image's `save-token` at the terminal, which asks for
//! the token with echo off and writes it into a named volume, then starts
//! the agent with that volume mounted read-only. The token is never part
//! of the command, so it stays out of shell history. The volume and the
//! container are named after this server and the agent, so agents
//! installed on one host keep their own tokens, even agents of different
//! servers, whose ids can be the same. The private ranges it names are checked as the
//! agent checks its `allow_cidrs`, and are only used to fill in the
//! command: nothing here is stored.

use uptimefish_api::ApiConfig;
use uptimefish_checker::{Cidr, CidrError, is_guarded_range};
use uptimefish_core::agent::MAX_ALLOW_CIDRS;
use url::{Host, Url};

/// The agent's published image, without a tag.
pub(crate) const AGENT_IMAGE: &str = "ghcr.io/esaueng/uptimefish-agent";
/// This server's version, which tags the agent image of the same release.
const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Shown when this server's address is not known.
pub(crate) const PLACEHOLDER_URL: &str = "https://uptime.example.com";
/// Where the image looks for the token's directory.
const TOKEN_DIR: &str = "/run/secrets/uptimefish-agent";

/// The install command and what to say about it.
pub(crate) struct Install {
    /// The command, one shell command over several lines.
    pub command: String,
    /// Its first part alone, which saves a new token: for rotating it.
    pub save_command: String,
    /// The named volume and the container, `uptimefish-agent-<server>-<hash>-<id>`
    /// (see [`docker_name`]).
    pub name: String,
    /// The server URL it names.
    pub server_url: String,
    /// The URL is a placeholder: `server.base_url` names this machine
    /// alone, such as the default `http://localhost:8080`.
    pub url_unknown: bool,
    /// The URL is plain `http`, which the agent refuses.
    pub url_insecure: bool,
    /// No range was given, so the agent reaches public addresses only.
    pub public_only: bool,
}

impl Install {
    /// The command that asks for the token of agent `agent`, saves it,
    /// and starts the agent against this server, allowed to reach
    /// `ranges` besides public addresses.
    pub(crate) fn new(config: &ApiConfig, agent: u64, ranges: &[Cidr]) -> Self {
        let (server_url, url_unknown) = if names_this_machine(&config.base_url) {
            (PLACEHOLDER_URL.to_owned(), true)
        } else {
            (
                config.base_url.as_str().trim_end_matches('/').to_owned(),
                false,
            )
        };
        let url_insecure = !url_unknown && config.base_url.scheme() != "https";
        let name = docker_name(&config.base_url, agent);
        let image = quote(&format!("{AGENT_IMAGE}:{VERSION}"));
        let save = [
            "docker run --rm -it --network none".to_owned(),
            format!("-v {name}:{TOKEN_DIR}"),
            format!("{image} save-token"),
        ];
        let mut command = vec![
            format!("{} \\", save[0]),
            format!("    {} \\", save[1]),
            format!("    {} \\", save[2]),
            format!("  && docker run -d --name {name} --restart unless-stopped \\"),
            "    --read-only --cap-drop ALL --security-opt no-new-privileges \\".to_owned(),
            format!("    -v {name}:{TOKEN_DIR}:ro \\"),
            format!(
                "    -e UPTIMEFISH_AGENT_SERVER_URL={} \\",
                quote(&server_url)
            ),
        ];
        // Without ranges the agent reaches public addresses only: no
        // range is put in for the user to forget to change.
        if !ranges.is_empty() {
            let ranges: Vec<String> = ranges.iter().map(Cidr::to_string).collect();
            command.push(format!(
                "    -e UPTIMEFISH_AGENT_ALLOW_CIDRS={} \\",
                quote(&ranges.join(","))
            ));
        }
        command.push(format!("    {image}"));
        Self {
            command: command.join("\n"),
            // Rotating replaces the token the volume holds; installing
            // never does, so a second install that picked the same name
            // stops rather than take over the first agent's token.
            save_command: format!("{} --replace", save.join(" ")),
            name,
            server_url,
            url_unknown,
            url_insecure,
            public_only: ranges.is_empty(),
        }
    }
}

/// Longest readable server part of a [`docker_name`].
const MAX_SERVER_SLUG: usize = 24;

/// The name of agent `agent`'s volume and container on a Docker host:
/// `uptimefish-agent-<server>-<hash>-<id>`. Ids start alike on every
/// server, so the name tells servers apart twice over: `<server>` is the
/// host, and port if given, as lowercase letters, digits and dashes, at
/// most [`MAX_SERVER_SLUG`] long, for people to read; `<hash>` is a short
/// hash of the scheme, host, port and path in full, since the readable
/// part can lose them (a long host cut short, `a.b` and `a-b` alike, a
/// path left out). The whole is a valid Docker volume and container name.
///
/// A short hash can still meet another, and servers left at the default
/// `http://localhost:8080` all get one name. So the name is not relied on
/// alone: the install command's `save-token` keeps a token already in the
/// volume, and only rotating passes `--replace`.
pub(crate) fn docker_name(base_url: &Url, agent: u64) -> String {
    use sha2::{Digest, Sha256};

    let host = base_url.host_str().unwrap_or_default();
    let mut place = host.to_owned();
    if let Some(port) = base_url.port() {
        place.push_str(&format!("-{port}"));
    }
    let mut slug = String::new();
    for c in place.chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            slug.push(c);
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.truncate(MAX_SERVER_SLUG);
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        slug.push_str("server");
    }
    let server = format!(
        "{}://{host}:{}{}",
        base_url.scheme(),
        base_url.port_or_known_default().unwrap_or_default(),
        base_url.path().trim_end_matches('/')
    );
    let digest = Sha256::digest(server.as_bytes());
    let hash: String = digest[..4].iter().map(|b| format!("{b:02x}")).collect();
    format!("uptimefish-agent-{slug}-{hash}-{agent}")
}

/// `value` in single quotes for a POSIX shell, a `'` in it closed, escaped
/// and reopened, so it is always one word, taken literally.
pub(crate) fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

/// Whether `url` names this machine alone, so an agent elsewhere could not
/// reach it: `localhost`, a loopback address or none at all.
fn names_this_machine(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(name)) => {
            let name = name.trim_end_matches('.').to_ascii_lowercase();
            name == "localhost" || name.ends_with(".localhost")
        }
        Some(Host::Ipv4(ip)) => ip.is_loopback() || ip.is_unspecified(),
        Some(Host::Ipv6(ip)) => ip.is_loopback() || ip.is_unspecified(),
        None => true,
    }
}

/// The private ranges typed in the form, comma-separated, checked as the
/// agent checks `allow_cidrs`: at most [`MAX_ALLOW_CIDRS`], each an address
/// or a range, duplicates dropped. A range inside a guarded one, such as
/// loopback or cloud metadata, is refused here: the agent opens exactly
/// such a range when its configuration lists it, which is a choice to make
/// by hand, not in a command to paste.
pub(crate) fn parse_ranges(text: &str) -> Result<Vec<Cidr>, String> {
    let entries: Vec<&str> = text
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .collect();
    if entries.len() > MAX_ALLOW_CIDRS {
        return Err(format!("List at most {MAX_ALLOW_CIDRS} ranges."));
    }
    let mut ranges: Vec<Cidr> = Vec::with_capacity(entries.len());
    for entry in entries {
        let range = entry.parse::<Cidr>().map_err(|error| {
            let reason = match error {
                // The checker's message suggests network = "any", which the
                // agent does not offer.
                CidrError::Length(max) => format!("the prefix length must be 1 to {max}"),
                other => other.to_string(),
            };
            format!("{entry}: {reason}.")
        })?;
        if is_guarded_range(&range) {
            return Err(format!(
                "{range} lies inside a guarded range, such as loopback, link-local, cloud \
                 metadata or a VPN's resolver, which checks never reach unless the agent's \
                 own configuration lists it. Leave it out here, and add it to the agent's \
                 configuration by hand if you mean it."
            ));
        }
        if !ranges.contains(&range) {
            ranges.push(range);
        }
    }
    Ok(ranges)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(base_url: &str) -> ApiConfig {
        ApiConfig::new(base_url.parse().unwrap())
    }

    #[test]
    fn the_command_saves_the_token_then_runs_the_agent() {
        let ranges = parse_ranges("10.0.0.0/8, 192.168.1.5").unwrap();
        let install = Install::new(&config("https://uptime.example.org/fish/"), 7, &ranges);
        assert!(!install.url_unknown && !install.url_insecure && !install.public_only);
        let image = format!("'ghcr.io/esaueng/uptimefish-agent:{VERSION}'");
        // The path is hashed in.
        let name = &install.name;
        assert!(
            name.starts_with("uptimefish-agent-uptime-example-org-"),
            "{name}"
        );
        assert!(
            name.ends_with("-7") && name.len() == "uptimefish-agent-uptime-example-org-".len() + 10
        );
        let expected = format!(
            "docker run --rm -it --network none \\\n\
             \x20   -v {name}:/run/secrets/uptimefish-agent \\\n\
             \x20   {image} save-token \\\n\
             \x20 && docker run -d --name {name} --restart unless-stopped \\\n\
             \x20   --read-only --cap-drop ALL --security-opt no-new-privileges \\\n\
             \x20   -v {name}:/run/secrets/uptimefish-agent:ro \\\n\
             \x20   -e UPTIMEFISH_AGENT_SERVER_URL='https://uptime.example.org/fish' \\\n\
             \x20   -e UPTIMEFISH_AGENT_ALLOW_CIDRS='10.0.0.0/8,192.168.1.5/32' \\\n\
             \x20   {image}"
        );
        assert_eq!(install.command, expected);
        assert_eq!(
            install.save_command,
            format!(
                "docker run --rm -it --network none \
                 -v {name}:/run/secrets/uptimefish-agent {image} save-token --replace"
            )
        );
        // Installing never replaces a token; rotating does.
        assert!(!install.command.contains("--replace"));
    }

    #[test]
    fn each_agent_gets_its_own_volume_and_container() {
        let one = Install::new(&config("https://u.example"), 1, &[]);
        let two = Install::new(&config("https://u.example"), 2, &[]);
        assert_eq!(one.name, "uptimefish-agent-u-example-cbbee0bd-1");
        assert!(
            one.command.contains(
                "-v uptimefish-agent-u-example-cbbee0bd-1:/run/secrets/uptimefish-agent \\"
            )
        );
        assert!(
            one.command.contains(
                "-v uptimefish-agent-u-example-cbbee0bd-1:/run/secrets/uptimefish-agent:ro"
            )
        );
        assert!(
            one.command
                .contains("--name uptimefish-agent-u-example-cbbee0bd-1 ")
        );
        assert!(
            !one.command
                .contains("uptimefish-agent-u-example-cbbee0bd-2")
        );
        assert!(
            two.command
                .contains("--name uptimefish-agent-u-example-cbbee0bd-2 ")
        );
        assert!(
            two.save_command
                .contains("-v uptimefish-agent-u-example-cbbee0bd-2:")
        );
        // Never the shared name of before.
        assert!(!one.command.contains("uptimefish-agent:/"));
        assert!(!one.command.contains("--name uptimefish-agent "));
    }

    /// What Docker takes as a volume or container name.
    fn valid_docker_name(name: &str) -> bool {
        let mut chars = name.chars();
        chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
            && chars.all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
            && name.len() <= 63
    }

    #[test]
    fn agents_of_different_servers_get_different_names() {
        // Every new database gives its first agent the same id.
        let id = 4_294_967_296;
        let names: Vec<String> = [
            "https://uptime.example.com",
            "https://uptime.example.com/",
            "https://status.example.com",
            "https://uptime.example.com:8443",
            "https://uptime.example.com/fish",
            "https://uptime.example.com/fish/",
            "https://uptime.example.com/other",
            "http://localhost:8080",
            "http://127.0.0.1:8080",
            "http://[::1]:8080",
            "https://ÜPTIME.example",
            "https://a-very-long-host-name-for-uptime-fish.departments.example.com:65535/x",
            // Alike once cut to the readable length, or once dots become
            // dashes: the hash tells them apart.
            "https://monitoring.department.example.com:8443",
            "https://monitoring.department.example.com:9443",
            "https://uptime.example.net",
            "https://uptime-example.net",
        ]
        .iter()
        .map(|url| docker_name(&url.parse().unwrap(), id))
        .collect();
        for name in &names {
            assert!(valid_docker_name(name), "{name}");
            assert!(name.starts_with("uptimefish-agent-"), "{name}");
            assert!(name.ends_with("-4294967296"), "{name}");
            assert!(!name.contains("--"), "{name}");
        }
        assert_eq!(
            names[0],
            "uptimefish-agent-uptime-example-com-76b2793b-4294967296"
        );
        assert_eq!(names[0], names[1], "a trailing slash is the same server");
        assert_eq!(names[4], names[5]);
        let distinct: std::collections::BTreeSet<&String> = [0, 2, 3, 4, 6, 7, 8, 9]
            .iter()
            .map(|&i| &names[i])
            .collect();
        assert_eq!(distinct.len(), 8, "{names:?}");
        assert_ne!(names[12], names[13]);
        assert_ne!(names[14], names[15]);
        // Their readable parts are the same; only the hash differs.
        let readable = |name: &str| name.rsplitn(3, '-').nth(2).unwrap().to_owned();
        assert_eq!(readable(&names[12]), readable(&names[13]));
        assert_eq!(readable(&names[14]), readable(&names[15]));
        assert_eq!(
            names[7],
            "uptimefish-agent-localhost-8080-a76d8c3e-4294967296"
        );
        assert_eq!(names[9], "uptimefish-agent-1-8080-23f440d8-4294967296");
        assert_eq!(
            names[10],
            "uptimefish-agent-xn-ptime-jva-example-7e25a476-4294967296"
        );
        // The placeholder case names this server's own address.
        let install = Install::new(&config("http://localhost:8080"), id, &[]);
        assert!(install.url_unknown);
        assert!(valid_docker_name(&install.name));
        // A server's part is capped.
        assert!(names[11].len() <= "uptimefish-agent-".len() + 24 + 9 + 11);
    }

    #[test]
    fn without_ranges_the_agent_reaches_public_addresses_only() {
        let install = Install::new(&config("https://u.example"), 1, &[]);
        assert!(install.public_only);
        assert!(
            !install.command.contains("ALLOW_CIDRS"),
            "{}",
            install.command
        );
        assert!(!install.command.contains("192.168."), "{}", install.command);
        assert!(install.command.ends_with(&format!(
            "UPTIMEFISH_AGENT_SERVER_URL='https://u.example' \\\n    \
             'ghcr.io/esaueng/uptimefish-agent:{VERSION}'"
        )));
    }

    #[test]
    fn values_are_quoted_for_the_shell() {
        assert_eq!(quote("plain"), "'plain'");
        assert_eq!(quote("it's $(x) `y`"), r"'it'\''s $(x) `y`'");
        assert_eq!(quote(""), "''");
        // A base URL with a quote in its path stays one literal word.
        let install = Install::new(&config("https://uptime.example/a'b"), 1, &[]);
        assert!(
            install
                .command
                .contains(r"UPTIMEFISH_AGENT_SERVER_URL='https://uptime.example/a'\''b'"),
            "{}",
            install.command
        );
    }

    #[test]
    fn an_address_agents_cannot_use_is_flagged() {
        for local in [
            "http://localhost:8080",
            "https://localhost",
            "http://app.localhost",
            "http://127.0.0.1:8080",
            "http://[::1]:8080",
            "http://0.0.0.0:8080",
        ] {
            let install = Install::new(&config(local), 1, &[]);
            assert!(install.url_unknown, "{local}");
            assert!(!install.url_insecure, "{local}");
            assert_eq!(install.server_url, PLACEHOLDER_URL);
            assert!(
                install
                    .command
                    .contains(&format!("UPTIMEFISH_AGENT_SERVER_URL='{PLACEHOLDER_URL}'"))
            );
        }
        let install = Install::new(&config("http://uptime.lan:8080/"), 1, &[]);
        assert!(install.url_insecure && !install.url_unknown);
        assert_eq!(install.server_url, "http://uptime.lan:8080");
    }

    #[test]
    fn ranges_are_checked_as_the_agent_checks_them() {
        assert!(parse_ranges("").unwrap().is_empty());
        assert!(parse_ranges(" , ,").unwrap().is_empty());
        assert_eq!(
            parse_ranges("10.0.0.0/8,10.0.0.0/8, fd00::/8").unwrap(),
            vec![
                "10.0.0.0/8".parse::<Cidr>().unwrap(),
                "fd00::/8".parse().unwrap()
            ]
        );
        for (bad, says) in [
            ("nope", "nope: expected an address"),
            ("10.0.0.1/8", "the range is 10.0.0.0/8"),
            ("0.0.0.0/0", "the prefix length must be 1 to 32"),
            ("127.0.0.1", "127.0.0.1/32 lies inside a guarded range"),
            (
                "10.0.0.0/8, 169.254.169.254",
                "169.254.169.254/32 lies inside",
            ),
            ("fd7a:115c:a1e0::53", "lies inside a guarded range"),
            ("64:ff9b:1::/48", "local-use NAT64"),
        ] {
            let error = parse_ranges(bad).unwrap_err();
            assert!(error.contains(says), "{bad}: {error}");
            assert!(!error.contains("network = \"any\""), "{error}");
        }
        // A broad range that merely contains guarded addresses is fine:
        // the agent still refuses those addresses inside it.
        assert!(parse_ranges("100.64.0.0/10").is_ok());

        let many: Vec<String> = (0..=MAX_ALLOW_CIDRS)
            .map(|i| format!("10.{}.{}.0/24", i / 256, i % 256))
            .collect();
        let error = parse_ranges(&many.join(",")).unwrap_err();
        assert!(error.contains("at most 256"), "{error}");
        assert!(parse_ranges(&many[..MAX_ALLOW_CIDRS].join(",")).is_ok());
    }
}
