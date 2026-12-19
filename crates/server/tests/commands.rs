//! The `uptimefish` binary's subcommands, run as a process against a
//! temporary SQLite file.

use std::path::Path;
use std::process::{Command, Output, Stdio};

use uptimefish_storage::{Role, SqliteStore, Storage};

/// The binary with no inherited `UPTIMEFISH_*` variables, the database in
/// `dir`, and quiet logs.
fn uptimefish(dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_uptimefish"));
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("UPTIMEFISH_") {
            command.env_remove(name);
        }
    }
    command
        .env(
            "UPTIMEFISH_DATABASE_URL",
            format!("sqlite://{}", dir.join("uw.db").display()),
        )
        .env("UPTIMEFISH_LOG_LEVEL", "warn")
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
    let output = run(uptimefish(dir.path()).arg("migrate"));
    assert!(output.status.success());
    assert!(dir.path().join("uw.db").exists());
    let store = open(dir.path()).await;
    assert_eq!(store.count_users().await.unwrap(), 0);
    store.close().await;

    // Running it again is a no-op.
    assert!(run(uptimefish(dir.path()).arg("migrate")).status.success());
}

/// `migrate` and `create-user` run without the service's witness token;
/// `serve` and `check-config` need it.
#[test]
fn admin_commands_run_without_the_witness_token() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("uptimefish.toml");
    std::fs::write(
        &config,
        "[witness]\nurl = \"https://witness.example.workers.dev\"\n",
    )
    .unwrap();
    let missing = dir.path().join("no-such-credential");
    let with_witness = |command: &str| {
        let mut c = uptimefish(dir.path());
        c.arg(command)
            .arg("--config")
            .arg(&config)
            .env("UPTIMEFISH_WITNESS_TOKEN_FILE", &missing);
        c
    };
    assert!(run(&mut with_witness("migrate")).status.success());
    let output = run(with_witness("create-user")
        .args(["--email", "admin@example.com", "--role", "owner"])
        .env("UPTIMEFISH_PASSWORD", "a-long-enough-password"));
    assert!(output.status.success());
    let output = run(&mut with_witness("check-config"));
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("UPTIMEFISH_WITNESS_TOKEN_FILE"),
        "{}",
        stderr(&output)
    );
}

#[tokio::test]
async fn create_user_adds_a_user_with_its_role() {
    let dir = tempfile::tempdir().unwrap();
    let output = run(uptimefish(dir.path())
        .args([
            "create-user",
            "--email",
            "Owner@Example.com",
            "--role",
            "owner",
        ])
        .env("UPTIMEFISH_PASSWORD", "correct horse battery"));
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("created owner user"));

    let output = run(uptimefish(dir.path())
        .args([
            "create-user",
            "--email",
            "viewer@example.com",
            "--role",
            "viewer",
        ])
        .env("UPTIMEFISH_PASSWORD", "another good password"));
    assert!(output.status.success());

    // The password can come from a file, for Docker secrets.
    let password_file = dir.path().join("admin-password");
    std::fs::write(
        &password_file,
        "a password from a file
",
    )
    .unwrap();
    let output = run(uptimefish(dir.path())
        .args([
            "create-user",
            "--email",
            "admin@example.com",
            "--role",
            "admin",
        ])
        .env("UPTIMEFISH_PASSWORD_FILE", &password_file));
    assert!(output.status.success());

    let store = open(dir.path()).await;
    let admin = store
        .user_by_email("admin@example.com")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(admin.role, Role::Admin);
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
    let output = run(uptimefish(dir.path())
        .args([
            "create-user",
            "--email",
            "owner@example.com",
            "--role",
            "admin",
        ])
        .env("UPTIMEFISH_PASSWORD", "correct horse battery"));
    assert!(!output.status.success());
    assert!(stderr(&output).contains("already exists"));

    let output = run(uptimefish(dir.path())
        .args([
            "create-user",
            "--email",
            "admin2@example.com",
            "--role",
            "admin",
        ])
        .env("UPTIMEFISH_PASSWORD", "short"));
    assert!(!output.status.success());
    assert!(stderr(&output).contains("at least 8 characters"));

    let output = run(uptimefish(dir.path()).args([
        "create-user",
        "--email",
        "admin3@example.com",
        "--role",
        "admin",
    ]));
    assert!(!output.status.success());
    assert!(stderr(&output).contains("UPTIMEFISH_PASSWORD"));
}

#[test]
fn check_config_validates_and_hides_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("uptimefish.toml");
    std::fs::write(
        &config,
        "[smtp]\nhost = \"smtp.example.com\"\nusername = \"mailer\"\nfrom = \"alerts@example.com\"\n",
    )
    .unwrap();
    let secret = dir.path().join("smtp-password");
    std::fs::write(&secret, "smtp-s3cret\n").unwrap();

    let output = run(uptimefish(dir.path())
        .arg("check-config")
        .arg("--config")
        .arg(&config)
        .env("UPTIMEFISH_SMTP_PASSWORD_FILE", &secret)
        .env("UPTIMEFISH_SERVER_LISTEN", "127.0.0.1:9999"));
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("listen = \"127.0.0.1:9999\""), "{stdout}");
    assert!(stdout.contains("password = \"[redacted]\""), "{stdout}");
    assert!(!stdout.contains("s3cret") && !stderr(&output).contains("s3cret"));
    // check-config never touches the database.
    assert!(!dir.path().join("uw.db").exists());

    // The config path can also come from UPTIMEFISH_CONFIG.
    std::fs::write(&config, "[server]\nlistn = \"0.0.0.0:80\"\n").unwrap();
    let output = run(uptimefish(dir.path())
        .arg("check-config")
        .env("UPTIMEFISH_CONFIG", &config));
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("listn"));
}

/// The example config in `deploy/` loads as is, and with its optional
/// `[smtp]` section uncommented, and lists every key the loader knows.
#[test]
fn the_deploy_example_config_is_valid() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/config.example.toml");
    let example = std::fs::read_to_string(&path).unwrap();
    let load = |text: &str| {
        uptimefish_server::Config::from_sources(
            Some((&path, text)),
            Vec::new(),
            |_| unreachable!(),
            || uptimefish_server::config::DatabaseUrl::SqliteMemory,
        )
    };
    let config = load(&example).unwrap();
    uptimefish_server::commands::check_config(&config).unwrap();

    // Uncomment every key, including the optional sections.
    let mut in_optional = false;
    let full: String = example
        .lines()
        .map(|line| {
            if line == "# [smtp]" || line == "# [witness]" {
                in_optional = true;
                return line.trim_start_matches("# ").to_owned();
            }
            if line.starts_with('[') {
                in_optional = false;
            }
            let key = line.strip_prefix("# ").filter(|rest| {
                rest.split_once(" = ")
                    .is_some_and(|(key, _)| !key.contains(' ') && !key.starts_with('#'))
            });
            match key {
                Some(rest) if in_optional || !line.starts_with("# [") => rest.to_owned(),
                _ => line.to_owned(),
            }
        })
        .map(|line| {
            line + "
"
        })
        .collect();
    // allow_cidrs only works with a public network.
    let full = full.replacen("network = \"any\"\n", "network = \"public\"\n", 1);
    let config = load(&full).unwrap();
    uptimefish_server::commands::check_config(&config).unwrap();
    assert!(!config.checks.network.configured().is_empty());
    assert!(config.smtp.is_some());
    assert!(config.witness.is_some());
    assert!(config.server.trusted_proxy_header.is_some());
    assert!(config.checks.dns_upstream.is_some());
}

#[test]
fn version_prints_the_version() {
    let dir = tempfile::tempdir().unwrap();
    let output = run(uptimefish(dir.path()).arg("version"));
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        format!("uptimefish {}", env!("CARGO_PKG_VERSION"))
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
    let mut child = uptimefish(dir.path())
        .arg("serve")
        .env("UPTIMEFISH_SERVER_LISTEN", format!("127.0.0.1:{port}"))
        .env("UPTIMEFISH_LOG_LEVEL", "info")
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

#[test]
fn spool_status_does_not_require_database_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let output = run(uptimefish(dir.path())
        .env_remove("UPTIMEFISH_DATABASE_URL")
        .env("UPTIMEFISH_DATABASE_URL_FILE", dir.path().join("missing"))
        .args(["spool", "status"]));
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("pending sessions"));
}

/// `theme` works on files alone: no configuration or database is read,
/// and an invalid pack fails with every problem on standard error.
#[test]
fn theme_commands_need_no_configuration() {
    let dir = tempfile::tempdir().unwrap();
    let offline = |args: &[&str]| {
        run(uptimefish(dir.path())
            .env_remove("UPTIMEFISH_DATABASE_URL")
            .env("UPTIMEFISH_DATABASE_URL_FILE", dir.path().join("missing"))
            .args(args))
    };
    let fish = offline(&["theme", "fish"]);
    assert!(fish.status.success(), "{}", stderr(&fish));
    let pack = dir.path().join("fish.json");
    std::fs::write(&pack, &fish.stdout).unwrap();
    let pack = pack.to_str().unwrap();

    let valid = offline(&["theme", "validate", pack]);
    assert!(valid.status.success(), "{}", stderr(&valid));
    assert_eq!(String::from_utf8_lossy(&valid.stdout).trim(), "valid");
    let css = offline(&["theme", "css", pack]);
    assert!(String::from_utf8_lossy(&css.stdout).contains("--bg: #052939;"));

    let bad = dir.path().join("bad.json");
    std::fs::write(&bad, r#"{"schema": 1, "name": "Bad", "radius": 99}"#).unwrap();
    let invalid = offline(&["theme", "validate", bad.to_str().unwrap()]);
    assert!(!invalid.status.success());
    assert!(
        stderr(&invalid).contains("radius: "),
        "{}",
        stderr(&invalid)
    );
}

#[tokio::test]
async fn cli_imports_uptimeworker_and_exports_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let legacy = dir.path().join("uptimeworker.json");
    std::fs::write(
        &legacy,
        r#"{
            "monitors": [
                {"id": 1, "name": "EXTERNAL SERVICES", "type": "group", "active": true},
                {
                    "id": 2,
                    "name": "Microsoft Teams | Web",
                    "type": "http",
                    "url": "https://teams.microsoft.com/",
                    "interval": 60,
                    "timeout": 20,
                    "active": true,
                    "parent": 1
                }
            ]
        }"#,
    )
    .unwrap();

    // Dry run previews without writing to the database.
    let preview =
        run(uptimefish(dir.path()).args(["import", legacy.to_str().unwrap(), "--dry-run"]));
    assert!(preview.status.success(), "{}", stderr(&preview));
    let preview_out = String::from_utf8_lossy(&preview.stdout);
    assert!(preview_out.contains("Dry run (Uptime Worker format"));
    assert!(preview_out.contains("monitors: 1 created"));

    let store = open(dir.path()).await;
    let account = store.default_account().await.unwrap().unwrap();
    assert!(store.monitors(account.id).await.unwrap().is_empty());
    store.close().await;

    // Live import writes the group and monitor.
    let imported = run(uptimefish(dir.path()).args(["import", legacy.to_str().unwrap()]));
    assert!(imported.status.success(), "{}", stderr(&imported));
    let store = open(dir.path()).await;
    assert_eq!(store.monitors(account.id).await.unwrap().len(), 1);
    assert_eq!(store.groups(account.id).await.unwrap().len(), 1);
    store.close().await;

    // Export to a file and re-import into a brand-new database.
    let exported_file = dir.path().join("uptimefish-export.json");
    let exported =
        run(uptimefish(dir.path()).args(["export", "--output", exported_file.to_str().unwrap()]));
    assert!(exported.status.success(), "{}", stderr(&exported));
    let exported_json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&exported_file).unwrap()).unwrap();
    assert_eq!(exported_json["format"], "uptimefish");
    assert_eq!(exported_json["version"], 1);
    assert_eq!(
        exported_json["monitors"][0]["name"],
        "Microsoft Teams | Web"
    );
    assert_eq!(exported_json["monitors"][0]["group"], "EXTERNAL SERVICES");

    let fresh = tempfile::tempdir().unwrap();
    let reimported =
        run(uptimefish(fresh.path()).args(["import", exported_file.to_str().unwrap(), "--json"]));
    assert!(reimported.status.success(), "{}", stderr(&reimported));
    let report: serde_json::Value = serde_json::from_slice(&reimported.stdout).unwrap();
    assert_eq!(report["source_format"], "uptimefish");
    assert_eq!(report["counts"]["monitors_created"], 1);
    assert_eq!(report["counts"]["groups_created"], 1);
}
