//! The `uptimeworker` binary's subcommands, run as a process against a
//! temporary SQLite file.

use std::path::Path;
use std::process::{Command, Output, Stdio};

use uptimeworker_storage::{Role, SqliteStore, Storage};

/// The binary with no inherited `UPTIMEWORKER_*` variables, the database in
/// `dir`, and quiet logs.
fn uptimeworker(dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_uptimeworker"));
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("UPTIMEWORKER_") {
            command.env_remove(name);
        }
    }
    command
        .env(
            "UPTIMEWORKER_DATABASE_URL",
            format!("sqlite://{}", dir.join("uw.db").display()),
        )
        .env("UPTIMEWORKER_LOG_LEVEL", "warn")
        .stdin(Stdio::null());
    command
}

fn run(command: &mut Command) -> Output {
    let output = command.output().unwrap();
    eprintln!("stdout: {}", String::from_utf8_lossy(&output.stdout));
    eprintln!("stderr: {}", String::from_utf8_lossy(&output.stderr));
    output
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

async fn open(dir: &Path) -> SqliteStore {
    SqliteStore::open(dir.join("uw.db")).await.unwrap()
}

#[tokio::test]
async fn migrate_creates_the_database() {
    let dir = tempfile::tempdir().unwrap();
    let output = run(uptimeworker(dir.path()).arg("migrate"));
    assert!(output.status.success());
    assert!(dir.path().join("uw.db").exists());
    let store = open(dir.path()).await;
    assert_eq!(store.count_users().await.unwrap(), 0);
    store.close().await;

    // Running it again is a no-op.
    assert!(
        run(uptimeworker(dir.path()).arg("migrate"))
            .status
            .success()
    );
}

#[tokio::test]
async fn create_user_adds_a_user_with_its_role() {
    let dir = tempfile::tempdir().unwrap();
    let output = run(uptimeworker(dir.path())
        .args([
            "create-user",
            "--email",
            "Owner@Example.com",
            "--role",
            "owner",
        ])
        .env("UPTIMEWORKER_PASSWORD", "correct horse battery"));
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("created owner user"));

    let output = run(uptimeworker(dir.path())
        .args([
            "create-user",
            "--email",
            "viewer@example.com",
            "--role",
            "viewer",
        ])
        .env("UPTIMEWORKER_PASSWORD", "another good password"));
    assert!(output.status.success());

    let store = open(dir.path()).await;
    let owner = store
        .user_by_email("owner@example.com")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(owner.role, Role::Owner);
    let viewer = store
        .user_by_email("viewer@example.com")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(viewer.role, Role::Viewer);
    assert_eq!(owner.account, viewer.account);
    store.close().await;

    // The same email again, a short password, or no password at all fail.
    let output = run(uptimeworker(dir.path())
        .args([
            "create-user",
            "--email",
            "owner@example.com",
            "--role",
            "admin",
        ])
        .env("UPTIMEWORKER_PASSWORD", "correct horse battery"));
    assert!(!output.status.success());
    assert!(stderr(&output).contains("already exists"));

    let output = run(uptimeworker(dir.path())
        .args([
            "create-user",
            "--email",
            "admin@example.com",
            "--role",
            "admin",
        ])
        .env("UPTIMEWORKER_PASSWORD", "short"));
    assert!(!output.status.success());
    assert!(stderr(&output).contains("at least 8 characters"));

    let output = run(uptimeworker(dir.path()).args([
        "create-user",
        "--email",
        "admin@example.com",
        "--role",
        "admin",
    ]));
    assert!(!output.status.success());
    assert!(stderr(&output).contains("UPTIMEWORKER_PASSWORD"));
}

#[test]
fn check_config_validates_and_hides_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("uptimeworker.toml");
    std::fs::write(
        &config,
        "[smtp]\nhost = \"smtp.example.com\"\nusername = \"mailer\"\nfrom = \"alerts@example.com\"\n",
    )
    .unwrap();
    let secret = dir.path().join("smtp-password");
    std::fs::write(&secret, "smtp-s3cret\n").unwrap();

    let output = run(uptimeworker(dir.path())
        .arg("check-config")
        .arg("--config")
        .arg(&config)
        .env("UPTIMEWORKER_SMTP_PASSWORD_FILE", &secret)
        .env("UPTIMEWORKER_SERVER_LISTEN", "127.0.0.1:9999"));
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("listen = \"127.0.0.1:9999\""), "{stdout}");
    assert!(stdout.contains("password = \"[redacted]\""), "{stdout}");
    assert!(!stdout.contains("s3cret") && !stderr(&output).contains("s3cret"));
    // check-config never touches the database.
    assert!(!dir.path().join("uw.db").exists());

    // The config path can also come from UPTIMEWORKER_CONFIG.
    std::fs::write(&config, "[server]\nlistn = \"0.0.0.0:80\"\n").unwrap();
    let output = run(uptimeworker(dir.path())
        .arg("check-config")
        .env("UPTIMEWORKER_CONFIG", &config));
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("listn"));
}

#[test]
fn version_prints_the_version() {
    let dir = tempfile::tempdir().unwrap();
    let output = run(uptimeworker(dir.path()).arg("version"));
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        format!("uptimeworker {}", env!("CARGO_PKG_VERSION"))
    );
}

/// SIGTERM stops `serve` gracefully with exit status 0.
#[cfg(unix)]
#[test]
fn serve_exits_cleanly_on_sigterm() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpStream;
    use std::time::{Duration, Instant};

    let dir = tempfile::tempdir().unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut child = uptimeworker(dir.path())
        .arg("serve")
        .env("UPTIMEWORKER_SERVER_LISTEN", format!("127.0.0.1:{port}"))
        .env("UPTIMEWORKER_LOG_LEVEL", "info")
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    // Wait until /readyz answers 200.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        assert!(Instant::now() < deadline, "the server never became ready");
        if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
            stream
                .write_all(b"GET /readyz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).ok();
            if response.starts_with("HTTP/1.1 200") {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    let status = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    let started = Instant::now();
    let exit = loop {
        if let Some(exit) = child.try_wait().unwrap() {
            break exit;
        }
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "no exit after SIGTERM"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(exit.code(), Some(0));
    let logs: Vec<String> = BufReader::new(child.stderr.take().unwrap())
        .lines()
        .map_while(Result::ok)
        .collect();
    let logs = logs.join("\n");
    assert!(logs.contains("no users yet"), "{logs}");
    assert!(logs.contains("shutdown requested"), "{logs}");
    assert!(logs.contains("stopped"), "{logs}");
}
