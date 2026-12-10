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

/// A second install into the same volume keeps the first agent's token;
/// `--replace`, as rotating does, replaces it.
#[test]
fn a_saved_token_is_replaced_only_when_asked() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("token");
    let vars = [("UPTIMEFISH_AGENT_TOKEN_FILE", path.as_path())];
    let first = format!("uwa_{}", "Ab12".repeat(16));
    let second = format!("uwa_{}", "Cd34".repeat(16));
    assert!(save_token(&first, &vars, &[]).status.success());
    let output = save_token(&second, &vars, &[]);
    assert!(!output.status.success());
    assert!(shown(&output).contains("--replace"), "{}", shown(&output));
    assert!(!shown(&output).contains(&second), "{}", shown(&output));
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("{first}\n")
    );
    let output = save_token(&second, &vars, &["--replace"]);
    assert!(output.status.success(), "{}", shown(&output));
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("{second}\n")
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

/// At a terminal, as `docker run -it` gives it, save-token prompts for the
/// token with echo off and puts the terminal back afterwards.
#[cfg(unix)]
mod at_a_terminal {
    use std::fs::File;
    use std::io::{Read, Write};
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use rustix::fs::{Mode, OFlags, open};
    use rustix::process::{Pid, Signal, kill_process};
    use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
    use rustix::termios::{LocalModes, tcgetattr};

    use super::AGENT;

    const PROMPT: &str = "Paste the agent token: ";
    const WAIT: Duration = Duration::from_secs(30);

    /// A pseudo-terminal: the side a person types into, and the side the
    /// program reads.
    fn pty() -> (File, File) {
        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
        grantpt(&master).unwrap();
        unlockpt(&master).unwrap();
        let name = ptsname(&master, Vec::new()).unwrap();
        let slave = open(
            name.as_c_str(),
            OFlags::RDWR | OFlags::NOCTTY,
            Mode::empty(),
        )
        .unwrap();
        (File::from(master), File::from(slave))
    }

    fn echoes(terminal: &File) -> bool {
        tcgetattr(terminal)
            .unwrap()
            .local_modes
            .contains(LocalModes::ECHO)
    }

    /// Starts save-token reading from `terminal`, and returns once it has
    /// shown its prompt, with what it wrote to standard error so far and a
    /// channel for the rest.
    fn start(terminal: &File, token_file: &std::path::Path) -> (Child, String, mpsc::Receiver<u8>) {
        let mut child = Command::new(AGENT)
            .arg("save-token")
            .env_clear()
            .env("UPTIMEFISH_AGENT_TOKEN_FILE", token_file)
            .stdin(terminal.try_clone().unwrap())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let (bytes, received) = mpsc::channel();
        std::thread::spawn(move || {
            let mut byte = [0u8];
            while stderr.read(&mut byte).is_ok_and(|n| n == 1) {
                if bytes.send(byte[0]).is_err() {
                    break;
                }
            }
        });
        let deadline = Instant::now() + WAIT;
        let mut shown = Vec::new();
        while !shown.ends_with(PROMPT.as_bytes()) {
            let left = deadline.saturating_duration_since(Instant::now());
            match received.recv_timeout(left) {
                Ok(byte) => shown.push(byte),
                Err(_) => {
                    let _ = child.kill();
                    panic!("no prompt: {}", String::from_utf8_lossy(&shown));
                }
            }
        }
        (child, String::from_utf8(shown).unwrap(), received)
    }

    fn finish(mut child: Child, received: &mpsc::Receiver<u8>) -> (ExitStatus, String) {
        let deadline = Instant::now() + WAIT;
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                panic!("save-token did not finish");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        // The reader thread ends with the pipe.
        let rest: Vec<u8> = received.iter().collect();
        (status, String::from_utf8_lossy(&rest).into_owned())
    }

    #[test]
    fn the_token_is_pasted_with_echo_off() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        let (mut keyboard, terminal) = pty();
        assert!(echoes(&terminal));
        let (child, _, received) = start(&terminal, &path);
        assert!(!echoes(&terminal), "echo is still on at the prompt");

        let token = format!("uwa_{}", "Ef56".repeat(16));
        keyboard.write_all(format!("{token}\n").as_bytes()).unwrap();
        let (status, shown) = finish(child, &received);
        assert!(status.success(), "{shown}");
        assert!(!shown.contains(&token), "{shown}");
        assert!(echoes(&terminal), "echo was not turned back on");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("{token}\n")
        );
    }

    fn signal(child: &Child, signal: Signal) {
        kill_process(Pid::from_raw(child.id() as i32).unwrap(), signal).unwrap();
    }

    #[test]
    fn every_signal_that_ends_the_prompt_turns_echo_back_on() {
        for (sent, code) in [
            (Signal::INT, 130),
            (Signal::QUIT, 131),
            (Signal::TERM, 143),
            (Signal::HUP, 129),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("token");
            let (_keyboard, terminal) = pty();
            let (child, _, received) = start(&terminal, &path);
            assert!(!echoes(&terminal));
            signal(&child, sent);
            let (status, _) = finish(child, &received);
            assert_eq!(status.code(), Some(code), "{sent:?}");
            assert!(echoes(&terminal), "{sent:?} left echo off");
            assert!(!path.exists());
        }
    }

    /// Whether the process is stopped, as by Ctrl+Z.
    fn stopped(child: &Child) -> bool {
        std::fs::read_to_string(format!("/proc/{}/stat", child.id()))
            .ok()
            .and_then(|stat| {
                // The state follows the command name, in parentheses.
                let after = stat.rsplit_once(") ")?.1;
                after.chars().next()
            })
            .is_some_and(|state| state == 'T' || state == 't')
    }

    #[test]
    fn ctrl_z_at_the_prompt_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        let (mut keyboard, terminal) = pty();
        let (child, _, received) = start(&terminal, &path);
        signal(&child, Signal::TSTP);
        std::thread::sleep(Duration::from_millis(200));
        assert!(!stopped(&child), "suspended at the prompt");
        let token = format!("uwa_{}", "Gh78".repeat(16));
        keyboard.write_all(format!("{token}\n").as_bytes()).unwrap();
        let (status, shown) = finish(child, &received);
        assert!(status.success(), "{shown}");
        assert!(echoes(&terminal));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("{token}\n")
        );
    }

    /// A signal at any moment, before, while and after echo goes off,
    /// leaves echo on: the handlers are in place before the settings are
    /// touched, and the change and a handler's exit never interleave.
    #[test]
    fn a_signal_at_any_moment_leaves_echo_on() {
        let mut handled = 0;
        for attempt in 0u64..60 {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("token");
            let (_keyboard, terminal) = pty();
            let child = Command::new(AGENT)
                .arg("save-token")
                .env_clear()
                .env("UPTIMEFISH_AGENT_TOKEN_FILE", &path)
                .stdin(terminal.try_clone().unwrap())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            // From at once to well after the prompt.
            std::thread::sleep(Duration::from_micros(attempt * attempt * 4));
            let sent = [Signal::INT, Signal::QUIT, Signal::TERM, Signal::HUP][attempt as usize % 4];
            signal(&child, sent);
            let (_, never) = mpsc::channel();
            let (status, _) = finish(child, &never);
            if status.code().is_some_and(|code| code >= 129) {
                handled += 1;
            }
            assert!(
                echoes(&terminal),
                "{sent:?} after {} µs left echo off ({status})",
                attempt * attempt * 4
            );
        }
        assert!(handled > 0, "no signal reached a handler");
    }

    #[test]
    fn a_bad_paste_still_turns_echo_back_on() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        let (mut keyboard, terminal) = pty();
        let (child, _, received) = start(&terminal, &path);
        keyboard.write_all(b"not-a-token\n").unwrap();
        let (status, shown) = finish(child, &received);
        assert!(!status.success());
        assert!(shown.contains("does not hold an agent token"), "{shown}");
        assert!(!shown.contains("not-a-token"), "{shown}");
        assert!(echoes(&terminal));
        assert!(!path.exists());
    }
}
