//! The command shown with a new agent token, which installs the agent with
//! Docker.
//!
//! It runs the agent image's `save-token` at the terminal, which asks for
//! the token with echo off and writes it into a named volume, then starts
//! the agent with that volume mounted read-only. The token is never part
//! of the command, so it stays out of shell history. The volume and the
//! container are named after the agent, so agents installed on one host
//! keep their own tokens. The private ranges it names are checked as the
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
    /// The named volume and the container, `uptimefish-agent-<id>`.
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
        let name = format!("uptimefish-agent-{agent}");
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
            save_command: save.join(" "),
            name,
            server_url,
            url_unknown,
            url_insecure,
            public_only: ranges.is_empty(),
        }
    }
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
        let expected = format!(
            "docker run --rm -it --network none \\\n\
             \x20   -v uptimefish-agent-7:/run/secrets/uptimefish-agent \\\n\
             \x20   {image} save-token \\\n\
             \x20 && docker run -d --name uptimefish-agent-7 --restart unless-stopped \\\n\
             \x20   --read-only --cap-drop ALL --security-opt no-new-privileges \\\n\
             \x20   -v uptimefish-agent-7:/run/secrets/uptimefish-agent:ro \\\n\
             \x20   -e UPTIMEFISH_AGENT_SERVER_URL='https://uptime.example.org/fish' \\\n\
             \x20   -e UPTIMEFISH_AGENT_ALLOW_CIDRS='10.0.0.0/8,192.168.1.5/32' \\\n\
             \x20   {image}"
        );
        assert_eq!(install.command, expected);
        assert_eq!(
            install.save_command,
            format!(
                "docker run --rm -it --network none \
                 -v uptimefish-agent-7:/run/secrets/uptimefish-agent {image} save-token"
            )
        );
    }

    #[test]
    fn each_agent_gets_its_own_volume_and_container() {
        let one = Install::new(&config("https://u.example"), 1, &[]);
        let two = Install::new(&config("https://u.example"), 2, &[]);
        assert_eq!(one.name, "uptimefish-agent-1");
        assert!(
            one.command
                .contains("-v uptimefish-agent-1:/run/secrets/uptimefish-agent \\")
        );
        assert!(
            one.command
                .contains("-v uptimefish-agent-1:/run/secrets/uptimefish-agent:ro")
        );
        assert!(one.command.contains("--name uptimefish-agent-1 "));
        assert!(!one.command.contains("uptimefish-agent-2"));
        assert!(two.command.contains("--name uptimefish-agent-2 "));
        assert!(two.save_command.contains("-v uptimefish-agent-2:"));
        // Never the shared name of before.
        assert!(!one.command.contains("uptimefish-agent:/"));
        assert!(!one.command.contains("--name uptimefish-agent "));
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
