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

/// The shell commands in `text`, a continued line joined to the next, with
/// a comment's `#` dropped.
fn commands(text: &str) -> Vec<String> {
    let mut commands = Vec::new();
    let mut current = String::new();
    for line in text.lines() {
        let line = line.trim_start().trim_start_matches('#');
        match line.trim_end().strip_suffix('\\') {
            Some(start) => {
                current.push_str(start);
                current.push(' ');
            }
            None => {
                current.push_str(line);
                commands.push(std::mem::take(&mut current));
            }
        }
    }
    commands
}

/// The targets of the `-v` mounts and compose volumes in `command` that
/// point under `/run/secrets`.
fn secret_mounts(command: &str) -> Vec<&str> {
    command
        .split_whitespace()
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
        let mut read_only = 0;
        for command in commands(text) {
            for mount in secret_mounts(&command) {
                // Only save-token writes the token, into the directory.
                if mount == "/uptimefish-agent" && command.contains(" save-token") {
                    continue;
                }
                assert_eq!(
                    mount, "/uptimefish-agent:ro",
                    "{name} mounts {mount}, not the token directory read-only: {command}"
                );
                read_only += 1;
            }
        }
        assert!(read_only > 0, "{name} shows no token mount");
    }
    // Compose secrets are single-file bind mounts too.
    assert!(
        !COMPOSE.lines().any(|line| line.trim_start() == "secrets:"),
        "docker-compose.agent.yml uses a compose secret"
    );
}

#[test]
fn the_image_gives_the_token_directory_to_the_agents_user() {
    assert!(
        DOCKERFILE.contains(&format!(
            "COPY --from=builder --chown=10001:10001 --chmod=0700 /out-empty {DIR}\n"
        )),
        "a new named volume at {DIR} must be writable by save-token"
    );
    assert!(DOCKERFILE.contains("USER 10001:10001\n"));
}

#[test]
fn the_default_token_file_lies_in_the_mounted_directory() {
    assert!(TOKEN_FILE.starts_with(&format!("{DIR}/")));
    // save-token's default, when nothing sets token_file.
    assert_eq!(uptimefish_agent::config::DEFAULT_TOKEN_FILE, TOKEN_FILE);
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
