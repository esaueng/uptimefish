//! Runs the entrypoint of `deploy/docker-compose.tailscale.yml` under `sh`,
//! with stand-ins for `tailscale` and `tailscaled`, to check that the
//! sidecar keeps the shields up and keeps the login link out of its log.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

const COMPOSE: &str = include_str!("../../../deploy/docker-compose.tailscale.yml");

/// The `tailscale` service's entrypoint script, with Compose's `$$` escapes
/// undone.
fn entrypoint() -> String {
    let lines: Vec<&str> = COMPOSE.lines().collect();
    let start = lines
        .iter()
        .position(|line| line.trim() == "- |")
        .expect("the entrypoint script is a block scalar");
    let body: Vec<&str> = lines[start + 1..]
        .iter()
        .take_while(|line| line.is_empty() || line.starts_with("        "))
        .copied()
        .collect();
    let script = body
        .iter()
        .map(|line| line.get(8..).unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n");
    script.replace("$$", "$")
}

const TAILSCALE: &str = r#"#!/bin/sh
stub=$(dirname "$0")
echo "$2" >> "$stub/calls"
case "$2" in
  status) exit "$(cat "$stub/status_rc")" ;;
  debug) printf '{\n\t"WantRunning": true,\n\t"ShieldsUp": %s\n}\n' "$(cat "$stub/shields")" ;;
  up) echo "To authenticate, visit: https://login.tailscale.com/a/stub-secret"; echo "To authenticate, visit: https://login.tailscale.com/a/stub-secret" >&2; exit "$(cat "$stub/up_rc")" ;;
esac
"#;

const TAILSCALED: &str = r#"#!/bin/sh
stub=$(dirname "$0")
echo daemon >> "$stub/calls"
echo "control: AuthURL is https://login.tailscale.com/a/stub-secret"
echo "magicsock: ready"
exec sleep 60
"#;

struct Sidecar {
    dir: tempfile::TempDir,
    child: Child,
}

impl Sidecar {
    fn socket(&self) -> PathBuf {
        self.dir.path().join("tailscaled.sock")
    }

    fn stub(&self) -> PathBuf {
        self.dir.path().join("bin")
    }

    fn set(&self, name: &str, value: &str) {
        fs::write(self.stub().join(name), value).unwrap();
    }

    fn calls(&self) -> Vec<String> {
        fs::read_to_string(self.stub().join("calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn count(&self, call: &str) -> usize {
        self.calls().iter().filter(|c| *c == call).count()
    }

    fn output(&self) -> String {
        fs::read_to_string(self.dir.path().join("out")).unwrap_or_default()
    }

    /// Starts the script with `status`, `shields` and `up` answers. With
    /// `stale`, a socket file is left behind first, as an unclean stop does.
    fn start(status_rc: u8, shields: bool, up_rc: u8, stale: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let stub = dir.path().join("bin");
        fs::create_dir(&stub).unwrap();
        for (name, body) in [("tailscale", TAILSCALE), ("tailscaled", TAILSCALED)] {
            let path = stub.join(name);
            fs::write(&path, body).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let socket = dir.path().join("tailscaled.sock");
        if stale {
            drop(UnixListener::bind(&socket).unwrap());
            assert!(socket.exists());
        }
        let script = entrypoint()
            .replace(
                "/var/run/tailscale/tailscaled.sock",
                socket.to_str().unwrap(),
            )
            .replace(
                "/tmp/tailscaled.log",
                dir.path().join("tailscaled.log").to_str().unwrap(),
            );
        let path = format!("{}:{}", stub.display(), std::env::var("PATH").unwrap());
        let out = fs::File::create(dir.path().join("out")).unwrap();
        let child = Command::new("sh")
            .arg("-c")
            .arg(script)
            .env("PATH", path)
            .stdin(Stdio::null())
            .stdout(out.try_clone().unwrap())
            .stderr(out)
            .process_group(0)
            .spawn()
            .unwrap();
        let sidecar = Self { dir, child };
        sidecar.set("status_rc", &status_rc.to_string());
        sidecar.set("shields", if shields { "true" } else { "false" });
        sidecar.set("up_rc", &up_rc.to_string());
        sidecar
    }
}

impl Drop for Sidecar {
    fn drop(&mut self) {
        let group = format!("-{}", self.child.id());
        let _ = Command::new("kill").args(["-KILL", "--", &group]).status();
        let _ = self.child.wait();
    }
}

fn eventually(what: &str, within: Duration, check: impl Fn() -> bool) {
    let deadline = Instant::now() + within;
    while !check() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        sleep(Duration::from_millis(50));
    }
}

fn listen(path: &Path) -> UnixListener {
    UnixListener::bind(path).unwrap()
}

#[test]
fn a_stale_socket_does_not_stand_in_for_tailscaled() {
    let sidecar = Sidecar::start(1, false, 1, true);
    eventually("tailscaled to start", Duration::from_secs(5), || {
        sidecar.count("daemon") == 1
    });
    sleep(Duration::from_millis(700));
    assert_eq!(
        sidecar.calls(),
        ["daemon"],
        "the CLI ran before tailscaled made its socket"
    );

    let _listening = listen(&sidecar.socket());
    eventually(
        "a failed login to be retried",
        Duration::from_secs(5),
        || sidecar.count("up") >= 2,
    );
}

#[test]
fn a_connected_node_with_its_shields_down_gets_them_back() {
    let sidecar = Sidecar::start(0, false, 0, false);
    eventually("tailscaled to start", Duration::from_secs(5), || {
        sidecar.count("daemon") == 1
    });
    let _listening = listen(&sidecar.socket());
    eventually("the shields to be put up", Duration::from_secs(5), || {
        sidecar.count("up") == 1
    });
}

#[test]
fn a_connected_node_with_its_shields_up_is_left_alone() {
    let sidecar = Sidecar::start(0, true, 0, false);
    eventually("tailscaled to start", Duration::from_secs(5), || {
        sidecar.count("daemon") == 1
    });
    let _listening = listen(&sidecar.socket());
    eventually("the first check", Duration::from_secs(5), || {
        sidecar.count("debug") == 1
    });
    sleep(Duration::from_millis(500));
    assert_eq!(sidecar.count("up"), 0);
}

#[test]
fn the_login_link_stays_out_of_the_log() {
    let sidecar = Sidecar::start(1, false, 0, false);
    eventually("tailscaled to start", Duration::from_secs(5), || {
        sidecar.count("daemon") == 1
    });
    let _listening = listen(&sidecar.socket());
    eventually("a login", Duration::from_secs(5), || {
        sidecar.count("up") == 1
    });
    eventually("tailscaled's log", Duration::from_secs(5), || {
        sidecar.output().contains("magicsock: ready")
    });
    let output = sidecar.output();
    assert!(output.contains("login link hidden"), "{output}");
    assert!(!output.contains("stub-secret"), "{output}");
}

/// Each service's top-level keys, by service name, from the Compose file's
/// two-space indented `services:` block.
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
        if !inside || line.trim_start().starts_with('#') {
            continue;
        }
        if let Some(name) = line.strip_prefix("  ").and_then(|l| l.strip_suffix(':'))
            && !name.starts_with(' ')
        {
            services.push((name.to_owned(), Vec::new()));
            continue;
        }
        if let (Some(rest), Some((_, keys))) = (line.strip_prefix("    "), services.last_mut())
            && !rest.starts_with(' ')
            && !rest.starts_with('-')
        {
            keys.push(rest.to_owned());
        }
    }
    services
}

/// A restart of the container that owns a shared network leaves the others
/// on it with only loopback until they restart too, so neither Tailscale
/// nor Uptime Fish may own it: a holder that never restarts on its own does.
#[test]
fn tailscale_and_uptimefish_share_a_network_neither_owns() {
    let services = services();
    let keys = |name: &str| -> &Vec<String> {
        &services
            .iter()
            .find(|(service, _)| service == name)
            .unwrap_or_else(|| panic!("no {name} service"))
            .1
    };
    for joiner in ["tailscale", "uptimefish"] {
        let keys = keys(joiner);
        assert!(
            keys.iter().any(|k| k == "network_mode: service:network"),
            "{joiner} must join the network service: {keys:?}"
        );
        // Docker refuses a hostname on a container that joins another's
        // network; Tailscale's device name comes from `up --hostname`.
        assert!(!keys.iter().any(|k| k.starts_with("hostname:")), "{joiner}");
    }
    assert!(keys("uptimefish").iter().any(|k| k == "ports: !reset []"));
    assert!(!keys("tailscale").iter().any(|k| k.starts_with("ports:")));
    let holder = keys("network");
    assert!(holder.iter().any(|k| k == "ports:"));
    assert!(holder.iter().any(|k| k == "hostname: uptimefish"));
    // Loopback only, and nothing else: a reverse proxy goes in front.
    assert_eq!(holder_ports(), [r#""127.0.0.1:8080:8080""#]);
    assert!(!holder.iter().any(|k| k.starts_with("network_mode:")));
    assert!(entrypoint().contains("up --reset --hostname=uptimefish "));
}

/// Every entry of the `network` service's `ports` list, comments aside.
fn holder_ports() -> Vec<String> {
    let mut in_holder = false;
    let mut in_ports = false;
    let mut ports = Vec::new();
    for line in COMPOSE.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        if indent == 2 {
            in_holder = trimmed == "network:";
            in_ports = false;
        } else if in_holder && indent == 4 {
            in_ports = trimmed == "ports:";
        } else if in_holder && in_ports && indent > 4 {
            let entry = trimmed
                .strip_prefix("- ")
                .unwrap_or_else(|| panic!("unexpected ports line: {line}"));
            ports.push(entry.to_owned());
        } else if indent < 2 {
            in_holder = false;
            in_ports = false;
        }
    }
    ports
}
