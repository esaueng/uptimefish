//! The deploy files and docs mount the token's directory, never the token
//! file alone. A bind-mounted file is pinned to the inode it had when the
//! container started, so a token rotated on the host by renaming a new
//! file over the old one would never reach the agent. A directory mount
//! shows the rename at once.

const DIR: &str = "/run/secrets/uptimefish-agent";
const TOKEN_FILE: &str = "/run/secrets/uptimefish-agent/token";

const DOCKERFILE: &str = include_str!("../../../deploy/Dockerfile.agent");
const COMPOSE: &str = include_str!("../../../deploy/docker-compose.agent.yml");
const DEPLOY_README: &str = include_str!("../../../deploy/README.md");
const README: &str = include_str!("../../../README.md");

/// The targets of the `-v` mounts and compose volumes in `text` that
/// point under `/run/secrets`.
fn secret_mounts(text: &str) -> Vec<&str> {
    text.split_whitespace()
        .map(|word| word.trim_start_matches('-').trim_start_matches('#'))
        .filter_map(|word| word.split_once(":/run/secrets"))
        .map(|(_, rest)| rest)
        .collect()
}

#[test]
fn the_token_directory_is_mounted_read_only_never_the_file() {
    for (name, text) in [
        ("deploy/Dockerfile.agent", DOCKERFILE),
        ("deploy/docker-compose.agent.yml", COMPOSE),
        ("deploy/README.md", DEPLOY_README),
        ("README.md", README),
    ] {
        let mounts = secret_mounts(text);
        assert!(!mounts.is_empty(), "{name} shows no token mount");
        for mount in mounts {
            assert_eq!(
                mount, "/uptimefish-agent:ro",
                "{name} mounts {mount}, not the token directory read-only"
            );
        }
    }
    // Compose secrets are single-file bind mounts too.
    assert!(
        !COMPOSE.lines().any(|line| line.trim_start() == "secrets:"),
        "docker-compose.agent.yml uses a compose secret"
    );
}

#[test]
fn the_default_token_file_lies_in_the_mounted_directory() {
    assert!(TOKEN_FILE.starts_with(&format!("{DIR}/")));
    assert!(
        DOCKERFILE.contains(&format!("ENV UPTIMEFISH_AGENT_TOKEN_FILE={TOKEN_FILE}\n")),
        "the image's default token_file"
    );
    assert!(
        COMPOSE.contains(&format!("UPTIMEFISH_AGENT_TOKEN_FILE: {TOKEN_FILE}\n")),
        "the compose file's token_file"
    );
    assert!(DEPLOY_README.contains(&format!("`{TOKEN_FILE}` in the image")));
}
