//! `uptimefish-agent save-token`, as the dashboard's install command runs
//! it: the token on standard input, no other setting, and the token never
//! echoed.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

const AGENT: &str = env!("CARGO_BIN_EXE_uptimefish-agent");

/// Runs `save-token` with only `vars` set, `input` on standard input.
fn save_token(input: &str, vars: &[(&str, &Path)], args: &[&str]) -> Output {
    let mut command = Command::new(AGENT);
    command
        .arg("save-token")
        .args(args)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (name, value) in vars {
        command.env(name, value);
    }
    let mut child = command.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn shown(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn the_token_is_saved_with_nothing_else_configured_and_never_shown() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("token");
    let token = format!("uwa_{}", "Ab12".repeat(16));
    let output = save_token(
        &format!("{token}\n"),
        &[("UPTIMEFISH_AGENT_TOKEN_FILE", &path)],
        &[],
    );
    assert!(output.status.success(), "{}", shown(&output));
    assert!(!shown(&output).contains(&token), "{}", shown(&output));
    assert!(shown(&output).contains("token saved to"));
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("{token}\n")
    );

    // A bad token leaves the saved one alone, and is not shown either.
    let output = save_token(
        "uw_notanagenttoken\n",
        &[("UPTIMEFISH_AGENT_TOKEN_FILE", &path)],
        &[],
    );
    assert!(!output.status.success());
    assert!(
        !shown(&output).contains("notanagenttoken"),
        "{}",
        shown(&output)
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("{token}\n")
    );
}

#[test]
fn the_config_files_token_file_is_used() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("token");
    let config = dir.path().join("agent.toml");
    // No server_url: save-token does not need one.
    std::fs::write(
        &config,
        format!("token_file = {:?}\n", path.display().to_string()),
    )
    .unwrap();
    let token = format!("uwa_{}", "cd34".repeat(16));
    let output = save_token(&token, &[], &["--config", config.to_str().unwrap()]);
    assert!(output.status.success(), "{}", shown(&output));
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("{token}\n")
    );
}
