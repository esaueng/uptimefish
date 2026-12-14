use std::collections::HashMap;

use super::*;

const FILE: &str = "uptimefish.toml";

/// Loads `toml` (if any) with `vars`, `_FILE` contents from `files`, and the
/// local default database.
fn load_with(
    toml: Option<&str>,
    vars: &[(&str, &str)],
    files: &[(&str, &str)],
) -> Result<Config, ConfigError> {
    let files: HashMap<PathBuf, String> = files
        .iter()
        .map(|(p, c)| (PathBuf::from(p), (*c).to_owned()))
        .collect();
    Config::from_sources(
        toml.map(|t| (Path::new(FILE), t)),
        vars.iter()
            .map(|(k, v)| (OsString::from(k), OsString::from(v))),
        |path| {
            files
                .get(path)
                .cloned()
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing"))
        },
        || DatabaseUrl::default_given(false),
    )
}

fn load(toml: &str) -> Result<Config, ConfigError> {
    load_with(Some(toml), &[], &[])
}

#[test]
fn defaults_alone_give_a_local_instance() {
    let config = load_with(None, &[], &[]).unwrap();
    assert_eq!(config.server.listen, "0.0.0.0:8080".parse().unwrap());
    assert_eq!(config.server.base_url.as_str(), "http://localhost:8080/");
    assert_eq!(config.server.trusted_proxy_header, None);
    assert_eq!(config.database.to_string(), LOCAL_DATABASE);
    assert!(config.migrate);
    assert_eq!(config.checks.network, Network::Any);
    assert_eq!(config.checks.max_concurrent, 256);
    assert_eq!(config.checks.dns_upstream, None);
    assert_eq!(config.checks.location_name, "local");
    assert_eq!(config.checks.location_id, LocationId(1));
    assert_eq!(config.retention.results, Duration::from_secs(90 * 86_400));
    assert_eq!(config.retention.rollups, Duration::from_secs(400 * 86_400));
    assert_eq!(
        config.retention.deliveries,
        Duration::from_secs(400 * 86_400)
    );
    assert_eq!(
        config.retention.unconfirmed_subscribers,
        Duration::from_secs(7 * 86_400)
    );
    assert_eq!(
        config.auth.subscription_link,
        Duration::from_secs(48 * 3600)
    );
    assert!(config.smtp.is_none());
    assert!(!config.auth.allow_signup);
    assert_eq!(config.auth.session_idle, Duration::from_secs(168 * 3600));
    assert_eq!(
        config.auth.session_absolute,
        Duration::from_secs(30 * 86_400)
    );
    assert_eq!(config.log.level, "info");
    assert_eq!(config.log.format, LogFormat::Text);
    assert!(config.witness.is_none());
    assert!(!config.agents.enabled);
    assert!(!config.api_config().agents_enabled);
    assert!(!config.engine_config().agents_enabled);

    // An empty file is the same as none.
    assert_eq!(format!("{:?}", load("").unwrap()), format!("{config:?}"));

    let api = config.api_config();
    assert_eq!(api.network, Network::Any);
    assert_eq!(api.client_ip_header, None);
    let engine = config.engine_config();
    assert_eq!(engine.max_concurrent_checks, 256);
    assert_eq!(engine.shutdown_grace, SHUTDOWN_GRACE);
    assert_eq!(engine.location, SELF_HOSTED_LOCATION);
    assert_eq!(config.checker_config().location, SELF_HOSTED_LOCATION);
}

#[test]
fn reads_every_key_from_a_file() {
    let config = load(
        r#"
        [server]
        listen = "127.0.0.1:9000"
        base_url = "https://uptime.example.com/"
        trusted_proxy_header = "X-Forwarded-For"

        [database]
        url = "postgres://uw:pw@db.internal/uw"
        migrate = false

        [checks]
        network = "public"
        max_concurrent = 64
        dns_upstream = "9.9.9.9"
        location_name = "office"
        location_id = 2

        [retention]
        results_days = 30
        rollups_days = 365
        deliveries_days = 60
        unconfirmed_subscribers_days = 3

        [smtp]
        host = "smtp.example.com"
        security = "tls"
        username = "mailer"
        password = "smtp-pw"
        from = "Uptime Fish <alerts@example.com>"

        [auth]
        allow_signup = true
        session_idle_hours = 12
        session_absolute_days = 7
        subscription_link_hours = 24

        [agents]
        enabled = true

        [log]
        level = "debug"
        format = "json"
        "#,
    )
    .unwrap();
    assert_eq!(config.server.listen, "127.0.0.1:9000".parse().unwrap());
    assert_eq!(
        config.server.trusted_proxy_header,
        Some(HeaderName::from_static("x-forwarded-for"))
    );
    assert_eq!(config.database.backend(), "postgres");
    assert!(!config.migrate);
    assert_eq!(config.checks.network, Network::Public);
    assert_eq!(config.checks.max_concurrent, 64);
    assert_eq!(
        config.checks.dns_upstream,
        Some("9.9.9.9:53".parse().unwrap())
    );
    assert_eq!(config.checks.location_name, "office");
    assert_eq!(config.checks.location_id, LocationId(2));
    assert_eq!(config.engine_config().location, LocationId(2));
    assert_eq!(config.checker_config().location, LocationId(2));
    assert_eq!(
        config.retention.deliveries,
        Duration::from_secs(60 * 86_400)
    );
    let smtp = config.smtp.as_ref().unwrap();
    assert_eq!(smtp.port, 465);
    assert_eq!(smtp.tls, SmtpTls::Implicit);
    assert_eq!(smtp.credentials.as_ref().unwrap().password, "smtp-pw");
    assert!(config.auth.allow_signup);
    assert_eq!(config.auth.session_idle, Duration::from_secs(12 * 3600));
    assert_eq!(
        config.retention.unconfirmed_subscribers,
        Duration::from_secs(3 * 86_400)
    );
    assert_eq!(
        config.auth.subscription_link,
        Duration::from_secs(24 * 3600)
    );
    assert_eq!(
        config.api_config().subscription_confirm_ttl,
        Duration::from_secs(24 * 3600)
    );
    assert_eq!(config.log.format, LogFormat::Json);

    let api = config.api_config();
    assert_eq!(api.network, Network::Public);
    assert_eq!(
        api.client_ip_header,
        Some(HeaderName::from_static("x-forwarded-for"))
    );
    assert!(api.allow_signup);
    assert!(config.agents.enabled);
    assert!(api.agents_enabled);
    assert!(config.engine_config().agents_enabled);
    assert_eq!(
        config.engine_config().public_base_url.unwrap().as_str(),
        "https://uptime.example.com/"
    );
}

#[test]
fn the_environment_overrides_the_file() {
    let config = load_with(
        Some(
            r#"
            [server]
            listen = "127.0.0.1:9000"
            [checks]
            max_concurrent = 64
            "#,
        ),
        &[
            ("UPTIMEFISH_SERVER_LISTEN", "127.0.0.1:9100"),
            ("UPTIMEFISH_CHECKS_MAX_CONCURRENT", "8"),
            ("UPTIMEFISH_AUTH_ALLOW_SIGNUP", "true"),
            ("UPTIMEFISH_AGENTS_ENABLED", "true"),
            ("UPTIMEFISH_SMTP_HOST", "mail.internal"),
            ("UPTIMEFISH_SMTP_SECURITY", "none"),
            ("UPTIMEFISH_SMTP_FROM", "alerts@example.com"),
            ("UPTIMEFISH_DATABASE_URL", "sqlite:///data/uw.db"),
        ],
        &[],
    )
    .unwrap();
    assert_eq!(config.server.listen, "127.0.0.1:9100".parse().unwrap());
    assert_eq!(config.checks.max_concurrent, 8);
    assert!(config.auth.allow_signup);
    assert!(config.agents.enabled);
    assert_eq!(config.smtp.as_ref().unwrap().port, 25);
    assert_eq!(
        config.database,
        DatabaseUrl::Sqlite(PathBuf::from("/data/uw.db"))
    );
}

#[test]
fn secrets_can_come_from_files() {
    let config = load_with(
        Some(
            r#"
            [smtp]
            host = "smtp.example.com"
            username = "mailer"
            from = "alerts@example.com"
            "#,
        ),
        &[
            ("UPTIMEFISH_DATABASE_URL_FILE", "/run/secrets/db"),
            ("UPTIMEFISH_SMTP_PASSWORD_FILE", "/run/secrets/smtp"),
        ],
        &[
            ("/run/secrets/db", "postgres://uw:file-pw@db/uw\n"),
            ("/run/secrets/smtp", "smtp-file-pw\n"),
        ],
    )
    .unwrap();
    assert_eq!(config.database.backend(), "postgres");
    let DatabaseUrl::Postgres(url) = &config.database else {
        panic!("expected postgres");
    };
    assert_eq!(url.expose(), "postgres://uw:file-pw@db/uw");
    let smtp = config.smtp.as_ref().unwrap();
    assert_eq!(smtp.port, 587);
    assert_eq!(smtp.credentials.as_ref().unwrap().password, "smtp-file-pw");

    let missing = load_with(
        None,
        &[("UPTIMEFISH_DATABASE_URL_FILE", "/run/secrets/none")],
        &[],
    )
    .unwrap_err();
    assert!(
        missing.to_string().contains("UPTIMEFISH_DATABASE_URL_FILE"),
        "{missing}"
    );
}

#[test]
fn unknown_keys_are_rejected() {
    let error = load("[server]\nlisten = \"0.0.0.0:80\"\nlistn = \"x\"\n").unwrap_err();
    let shown = error.to_string();
    assert!(
        shown.contains("listn") && shown.contains("server"),
        "{shown}"
    );

    let error = load("[serve]\nlisten = \"0.0.0.0:80\"\n").unwrap_err();
    assert!(error.to_string().contains("serve"), "{error}");

    let error = load_with(None, &[("UPTIMEFISH_SERVER_LISTN", "x")], &[]).unwrap_err();
    assert!(
        error.to_string().contains("UPTIMEFISH_SERVER_LISTN"),
        "{error}"
    );

    let error = load_with(None, &[("UPTIMEFISH_SEVER_LISTEN", "x")], &[]).unwrap_err();
    assert!(
        error.to_string().contains("UPTIMEFISH_SEVER_LISTEN"),
        "{error}"
    );
}

#[test]
fn bad_values_name_their_key() {
    let cases = [
        ("[server]\nlisten = \"localhost\"", "server.listen"),
        ("[server]\nbase_url = \"ftp://x\"", "server.base_url"),
        ("[server]\nbase_url = \"https://u:p@x\"", "server.base_url"),
        (
            "[server]\ntrusted_proxy_header = \"bad header\"",
            "server.trusted_proxy_header",
        ),
        ("[database]\nurl = \"mysql://x\"", "database.url"),
        ("[checks]\nnetwork = \"private\"", "checks.network"),
        ("[checks]\nallow_cidrs = []", "checks.allow_cidrs"),
        (
            "[checks]\ntailscale_socket = \"tailscaled.sock\"",
            "checks.tailscale_socket",
        ),
        (
            "[checks]\ntwingate_interface = \"sd wan0\"",
            "checks.twingate_interface",
        ),
        (
            "[checks]\ntwingate_interface = \"../sdwan0\"",
            "checks.twingate_interface",
        ),
        (
            "[checks]\ntwingate_interface = \"a-name-too-long-for-linux\"",
            "checks.twingate_interface",
        ),
        (
            "[checks]\ntwingate_interface = \"\"",
            "checks.twingate_interface",
        ),
        (
            "[checks]\ntwingate_interface = \"sdwan0\"\ntwingate_key_path = \"service_key.json\"",
            "checks.twingate_key_path",
        ),
        (
            "[checks]\ntwingate_interface = \"sdwan0\"\ntwingate_key_path = \"/\"",
            "checks.twingate_key_path",
        ),
        (
            "[checks]\ntwingate_key_path = \"/var/lib/twingate/service_key.json\"",
            "checks.twingate_key_path",
        ),
        (
            "[checks]\nallow_cidrs = [\"10.0.0.0/8\"]",
            "checks.allow_cidrs",
        ),
        (
            "[checks]\nnetwork = \"any\"\nallow_cidrs = \"10.0.0.0/8\"",
            "checks.allow_cidrs",
        ),
        (
            "[checks]\nnetwork = \"public\"\nallow_cidrs = [\"10.0.0.1/8\"]",
            "checks.allow_cidrs",
        ),
        (
            "[checks]\nnetwork = \"public\"\nallow_cidrs = [\"0.0.0.0/0\"]",
            "checks.allow_cidrs",
        ),
        (
            "[checks]\nnetwork = \"public\"\nallow_cidrs = [10]",
            "checks.allow_cidrs",
        ),
        ("[checks]\nmax_concurrent = 0", "checks.max_concurrent"),
        ("[checks]\nlocation_id = 0", "checks.location_id"),
        ("[checks]\nlocation_id = -1", "checks.location_id"),
        ("[checks]\nlocation_id = 4294967296", "checks.location_id"),
        ("[checks]\nlocation_id = \"node-b\"", "checks.location_id"),
        ("[database]\nmigrate = \"no\"", "database.migrate"),
        ("[database]\nmigrate = false", "database.migrate"),
        ("[checks]\nmax_concurrent = -1", "checks.max_concurrent"),
        (
            "[checks]\ndns_upstream = \"dns.google\"",
            "checks.dns_upstream",
        ),
        ("[retention]\nresults_days = 0", "retention.results_days"),
        ("[smtp]\nfrom = \"a@b.c\"", "smtp.host"),
        (
            "[smtp]\nhost = \"h\"\nfrom = \"a@b.c\"\nusername = \"u\"",
            "smtp.username",
        ),
        (
            "[smtp]\nhost = \"h\"\nfrom = \"a@b.c\"\nsecurity = \"ssl\"",
            "smtp.security",
        ),
        ("[auth]\nallow_signup = \"yes\"", "auth.allow_signup"),
        ("[agents]\nenabled = 1", "agents.enabled"),
        ("[log]\nformat = \"xml\"", "log.format"),
        ("[log]\nlevel = \"[[[\"", "log.level"),
    ];
    for (toml, key) in cases {
        let error = load(toml).unwrap_err().to_string();
        assert!(error.contains(key), "{toml}: {error}");
    }

    let error = load_with(None, &[("UPTIMEFISH_CHECKS_MAX_CONCURRENT", "many")], &[])
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("UPTIMEFISH_CHECKS_MAX_CONCURRENT"),
        "{error}"
    );

    let error = load("[server\nlisten = 1").unwrap_err().to_string();
    assert!(error.contains("line 1"), "{error}");
}

#[test]
fn the_location_id_stays_below_agent_ids() {
    let id = |toml: &str| load(toml).map(|c| c.checks.location_id);
    assert_eq!(id("[checks]\nlocation_id = 1").unwrap(), LocationId(1));
    let highest = AGENT_LOCATION_MIN - 1;
    assert_eq!(
        id(&format!("[checks]\nlocation_id = {highest}")).unwrap(),
        LocationId(highest)
    );
    assert_eq!(
        id("[checks]\nlocation_id = \" 7 \"").unwrap(),
        LocationId(7)
    );
    for bad in ["0", "4294967296", "9223372036854775807"] {
        let error = id(&format!("[checks]\nlocation_id = {bad}"))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("checks.location_id: must be from 1 to 4294967295"),
            "{bad}: {error}"
        );
    }

    let from_env = |value| {
        load_with(
            Some("[checks]\nlocation_id = 3"),
            &[("UPTIMEFISH_CHECKS_LOCATION_ID", value)],
            &[],
        )
    };
    let config = from_env("2").unwrap();
    assert_eq!(config.checks.location_id, LocationId(2));
    assert_eq!(config.engine_config().location, LocationId(2));
    assert_eq!(
        from_env("").unwrap().checks.location_id,
        LocationId(3),
        "an empty variable counts as unset"
    );
    let error = from_env("0").unwrap_err().to_string();
    assert!(error.contains("checks.location_id"), "{error}");
    let error = from_env("two").unwrap_err().to_string();
    assert!(error.contains("UPTIMEFISH_CHECKS_LOCATION_ID"), "{error}");
}

#[test]
fn not_migrating_needs_postgres() {
    let postgres = "postgres://uw@db.internal/uw";
    let config = load(&format!("[database]\nurl = {postgres:?}\nmigrate = false")).unwrap();
    assert!(!config.migrate);
    let config = load(&format!("[database]\nurl = {postgres:?}\nmigrate = true")).unwrap();
    assert!(config.migrate);

    let config = load_with(
        None,
        &[
            ("UPTIMEFISH_DATABASE_URL", postgres),
            ("UPTIMEFISH_DATABASE_MIGRATE", "false"),
        ],
        &[],
    )
    .unwrap();
    assert!(!config.migrate);
    let config = load_with(
        Some(&format!("[database]\nurl = {postgres:?}\nmigrate = false")),
        &[("UPTIMEFISH_DATABASE_MIGRATE", "TRUE")],
        &[],
    )
    .unwrap();
    assert!(config.migrate, "the environment wins over the file");

    // A SQLite file, given or the default, belongs to this server alone.
    for database in [None, Some("sqlite:///data/uw.db"), Some("sqlite::memory:")] {
        let mut vars = vec![("UPTIMEFISH_DATABASE_MIGRATE", "false")];
        vars.extend(database.map(|url| ("UPTIMEFISH_DATABASE_URL", url)));
        let error = load_with(None, &vars, &[]).unwrap_err().to_string();
        assert!(
            error.contains("database.migrate: false needs a postgres:// database.url"),
            "{database:?}: {error}"
        );
    }
    let error = load_with(None, &[("UPTIMEFISH_DATABASE_MIGRATE", "no")], &[])
        .unwrap_err()
        .to_string();
    assert!(error.contains("UPTIMEFISH_DATABASE_MIGRATE"), "{error}");
}

#[test]
fn secrets_never_show() {
    let config = load_with(
        Some(
            r#"
            [database]
            url = "postgres://uw:db-s3cret@db.internal/uw"
            [smtp]
            host = "smtp.example.com"
            username = "mailer"
            password = "smtp-s3cret"
            from = "alerts@example.com"
            "#,
        ),
        &[],
        &[],
    )
    .unwrap();
    let debug = format!("{config:?}");
    let toml = config.to_redacted_toml();
    let logged = config.database.to_string();
    for shown in [&debug, &toml, &logged] {
        assert!(!shown.contains("s3cret"), "{shown}");
    }
    assert!(toml.contains("password = \"[redacted]\""), "{toml}");
    assert!(
        toml.contains("postgres://uw:redacted@db.internal/uw"),
        "{toml}"
    );

    // A syntax error near a secret reports the line, not the text.
    let error = load("[database]\nurl = \"postgres://uw:db-s3cret@db/uw\"\nurl = 1\n")
        .unwrap_err()
        .to_string();
    assert!(!error.contains("s3cret"), "{error}");
    // So does a secret of the wrong type.
    let error = load("[smtp]\npassword = 123456789\n")
        .unwrap_err()
        .to_string();
    assert!(!error.contains("123456789"), "{error}");
}

#[test]
fn allow_cidrs_list_private_ranges_for_a_public_network() {
    let config = load(
        r#"
        [checks]
        network = "public"
        allow_cidrs = ["100.64.0.0/10", "fd7a:115c:a1e0::/48"]
        "#,
    )
    .unwrap();
    let ranges: Vec<Cidr> = vec![
        "100.64.0.0/10".parse().unwrap(),
        "fd7a:115c:a1e0::/48".parse().unwrap(),
    ];
    assert_eq!(config.checks.network, Network::listed(ranges.clone()));
    assert!(config.checks.network.allows("100.101.1.1".parse().unwrap()));
    assert!(!config.checks.network.allows("10.0.0.1".parse().unwrap()));
    // The checker and the API get the same ranges.
    assert_eq!(config.checker_config().network, config.checks.network);
    assert_eq!(config.api_config().network, config.checks.network);

    let from_env = load_with(
        None,
        &[
            ("UPTIMEFISH_CHECKS_NETWORK", "public"),
            (
                "UPTIMEFISH_CHECKS_ALLOW_CIDRS",
                " 100.64.0.0/10 ,fd7a:115c:a1e0::/48,",
            ),
        ],
        &[],
    )
    .unwrap();
    assert_eq!(from_env.checks.network, Network::listed(ranges));

    let empty = load("[checks]\nnetwork = \"public\"\nallow_cidrs = []").unwrap();
    assert_eq!(empty.checks.network, Network::Public);

    let too_many: Vec<String> = (0..=MAX_ALLOW_CIDRS)
        .map(|i| format!("\"10.{}.{}.0/24\"", i / 256, i % 256))
        .collect();
    let error = load(&format!(
        "[checks]\nnetwork = \"public\"\nallow_cidrs = [{}]",
        too_many.join(", ")
    ))
    .unwrap_err();
    assert!(error.to_string().contains("at most 256"), "{error}");
}

#[test]
fn a_tailscale_socket_gives_a_network_tailscale_can_add_to() {
    let config = load(
        "[checks]\nnetwork = \"public\"\ntailscale_socket = \"/var/run/tailscale/tailscaled.sock\"",
    )
    .unwrap();
    assert_eq!(
        config.checks.tailscale_socket.as_deref(),
        Some(Path::new("/var/run/tailscale/tailscaled.sock"))
    );
    // Listed with no ranges of its own, so the watcher's ranges apply.
    assert!(matches!(config.checks.network, Network::Listed(_)));
    assert!(config.checks.network.configured().is_empty());
    assert!(
        config
            .checks
            .network
            .set_extra(vec!["100.101.1.2/32".parse().unwrap()])
    );
    assert!(
        config
            .checker_config()
            .network
            .allows("100.101.1.2".parse().unwrap())
    );

    // With "any" there is nothing to add, and the network stays as it was.
    let any = load("[checks]\ntailscale_socket = \"/run/ts.sock\"").unwrap();
    assert_eq!(any.checks.network, Network::Any);

    let plain = load("[checks]\nnetwork = \"public\"").unwrap();
    assert_eq!(plain.checks.network, Network::Public);
    assert_eq!(plain.checks.tailscale_socket, None);
}

#[test]
fn a_twingate_interface_gives_a_network_twingate_can_add_to() {
    let config = load(
        "[checks]\nnetwork = \"public\"\ntwingate_interface = \" sdwan0 \"\ntwingate_key_path = \"/var/lib/uptimefish-twingate/service_key.json\"",
    )
    .unwrap();
    assert_eq!(config.checks.twingate_interface.as_deref(), Some("sdwan0"));
    assert_eq!(
        config.checks.twingate_key_path.as_deref(),
        Some(Path::new("/var/lib/uptimefish-twingate/service_key.json"))
    );
    assert!(matches!(config.checks.network, Network::Listed(_)));
    assert!(config.checks.network.configured().is_empty());
    assert!(
        config
            .checks
            .network
            .set_extra_for("twingate", vec!["100.96.0.0/12".parse().unwrap()])
    );
    assert!(
        config
            .checker_config()
            .network
            .allows("100.97.77.47".parse().unwrap())
    );

    // The environment sets them as it sets any other key.
    let from_env = load_with(
        Some("[checks]\nnetwork = \"public\""),
        &[
            ("UPTIMEFISH_CHECKS_TWINGATE_INTERFACE", "sdwan0"),
            (
                "UPTIMEFISH_CHECKS_TWINGATE_KEY_PATH",
                "/var/lib/uptimefish-twingate/service_key.json",
            ),
        ],
        &[],
    )
    .unwrap();
    assert_eq!(
        from_env.checks.twingate_interface.as_deref(),
        Some("sdwan0")
    );
    assert!(from_env.checks.twingate_key_path.is_some());
    assert!(matches!(from_env.checks.network, Network::Listed(_)));

    // With "any" there is nothing to add, and the network stays as it was.
    let any = load("[checks]\ntwingate_interface = \"sdwan0\"").unwrap();
    assert_eq!(any.checks.network, Network::Any);
    // Without the key path, no upload is offered.
    assert_eq!(any.checks.twingate_key_path, None);
}

#[test]
fn the_redacted_toml_loads_back() {
    let config = load(
        r#"
        [server]
        trusted_proxy_header = "x-real-ip"
        [database]
        url = "postgres://uw:pw@db.internal/uw"
        migrate = false
        [checks]
        location_id = 2
        network = "public"
        allow_cidrs = ["10.0.0.0/8", "fd7a:115c:a1e0::/48"]
        tailscale_socket = "/var/run/tailscale/tailscaled.sock"
        twingate_interface = "sdwan0"
        twingate_key_path = "/var/lib/uptimefish-twingate/service_key.json"
        dns_upstream = "[2606:4700:4700::1111]:53"
        [smtp]
        host = "smtp.example.com"
        from = "alerts@example.com"
        [witness]
        url = "https://witness.example.workers.dev"
        token = "node-a-token"
        [agents]
        enabled = true
        "#,
    )
    .unwrap();
    let again = load(&config.to_redacted_toml()).unwrap();
    assert_eq!(format!("{again:?}"), format!("{config:?}"));
}

const WITNESS_TOKEN: &str = "witness-s3cret-0123456789abcdef0123456789";

#[test]
fn the_witness_token_comes_from_a_credential_file() {
    let config = load_with(
        Some("[witness]\nurl = \"https://witness.example.workers.dev\""),
        &[(
            "UPTIMEFISH_WITNESS_TOKEN_FILE",
            "/run/credentials/uptimefish.service/witness-token",
        )],
        &[(
            "/run/credentials/uptimefish.service/witness-token",
            &format!("{WITNESS_TOKEN}\n"),
        )],
    )
    .unwrap();
    let witness = config.witness.as_ref().expect("a witness");
    assert_eq!(witness.url.as_str(), "https://witness.example.workers.dev/");
    assert_eq!(witness.token.expose(), WITNESS_TOKEN);

    // Both keys can come from the environment alone.
    let config = load_with(
        None,
        &[
            ("UPTIMEFISH_WITNESS_URL", "https://w.example/base/"),
            ("UPTIMEFISH_WITNESS_TOKEN_FILE", "/token"),
        ],
        &[("/token", WITNESS_TOKEN)],
    )
    .unwrap();
    assert_eq!(
        config.witness.unwrap().url.as_str(),
        "https://w.example/base/"
    );
}

#[test]
fn a_witness_url_needs_a_readable_non_empty_token() {
    let url = "[witness]\nurl = \"https://witness.example.workers.dev\"";
    let error = load(url).unwrap_err().to_string();
    assert!(error.contains("witness.token"), "{error}");
    assert!(error.contains("UPTIMEFISH_WITNESS_TOKEN_FILE"), "{error}");

    // A file that cannot be read stops startup.
    let error = load_with(
        Some(url),
        &[("UPTIMEFISH_WITNESS_TOKEN_FILE", "/missing")],
        &[],
    )
    .unwrap_err();
    assert!(matches!(error, ConfigError::SecretFile { .. }), "{error}");
    assert!(
        error.to_string().contains("UPTIMEFISH_WITNESS_TOKEN_FILE"),
        "{error}"
    );

    // So does an empty one, even with just its newline.
    for contents in ["", "\n"] {
        let error = load_with(
            Some(url),
            &[("UPTIMEFISH_WITNESS_TOKEN_FILE", "/empty")],
            &[("/empty", contents)],
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("witness.token: must not be empty"),
            "{error}"
        );
    }

    // A token alone, without a URL, is an error too.
    let error = load_with(
        None,
        &[("UPTIMEFISH_WITNESS_TOKEN_FILE", "/token")],
        &[("/token", WITNESS_TOKEN)],
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("witness.url: required"), "{error}");
}

#[test]
fn the_witness_url_must_be_https() {
    for url in [
        "http://witness.example.workers.dev",
        "witness.example.workers.dev",
        "ftp://witness.example",
        "https://user:pass@witness.example",
        "https://witness.example/?node=a",
        "https://witness.example/#a",
        "",
    ] {
        let error = load_with(
            Some(&format!("[witness]\nurl = {url:?}\ntoken = \"t\"")),
            &[],
            &[],
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("witness.url"), "{url}: {error}");
    }
    let error = load("[witness]\nurl = \"https://w.example\"\ntoken = \"two words\"")
        .unwrap_err()
        .to_string();
    assert!(error.contains("witness.token"), "{error}");
    assert!(!error.contains("two words"), "{error}");
    let error = load("[witness]\nurl = \"https://w.example\"\nholder = \"a\"")
        .unwrap_err()
        .to_string();
    assert!(error.contains("holder"), "{error}");
}

#[test]
fn the_witness_token_never_shows() {
    let config = load_with(
        Some("[witness]\nurl = \"https://witness.example.workers.dev\""),
        &[("UPTIMEFISH_WITNESS_TOKEN_FILE", "/token")],
        &[("/token", WITNESS_TOKEN)],
    )
    .unwrap();
    let debug = format!("{config:?}");
    let witness_debug = format!("{:?}", config.witness.as_ref().unwrap());
    let toml = config.to_redacted_toml();
    for shown in [&debug, &witness_debug, &toml] {
        assert!(!shown.contains("s3cret"), "{shown}");
    }
    assert!(
        witness_debug.contains("Secret([redacted])"),
        "{witness_debug}"
    );
    assert!(toml.contains("[witness]"), "{toml}");
    assert!(toml.contains("token = \"[redacted]\""), "{toml}");

    // Nor in errors, whatever else is wrong.
    let error = load(&format!(
        "[witness]\nurl = \"http://w.example\"\ntoken = \"{WITNESS_TOKEN}\""
    ))
    .unwrap_err()
    .to_string();
    assert!(!error.contains("s3cret"), "{error}");
    let error = load("[witness]\ntoken = 123456789\n")
        .unwrap_err()
        .to_string();
    assert!(!error.contains("123456789"), "{error}");
}

/// Admin commands that only use the database skip `[witness]`, whose token
/// the admin often cannot read.
#[test]
fn admin_commands_skip_the_witness() {
    let file = "[witness]\nurl = \"https://witness.example.workers.dev\"";
    let vars = [(
        "UPTIMEFISH_WITNESS_TOKEN_FILE",
        "/run/credentials/unreadable",
    )];
    let load_for = |purpose| {
        Config::from_sources_for(
            purpose,
            Some((Path::new(FILE), file)),
            vars.iter()
                .map(|(k, v)| (OsString::from(k), OsString::from(v))),
            |_| Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied")),
            || DatabaseUrl::default_given(false),
        )
    };
    let error = load_for(Purpose::Serve).unwrap_err();
    assert!(matches!(error, ConfigError::SecretFile { .. }), "{error}");
    let config = load_for(Purpose::Admin).unwrap();
    assert!(config.witness.is_none());
    // Other sections still count.
    let error = Config::from_sources_for(
        Purpose::Admin,
        Some((
            Path::new(FILE),
            "[witness]\nurl = 1\n[checks]\nnetwork = \"x\"",
        )),
        Vec::new(),
        |_| unreachable!(),
        || DatabaseUrl::default_given(false),
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("checks.network"), "{error}");
}

const PEER_TOKEN: &str = "peer-s3cret-0123456789abcdef0123456789ab";

/// The witness keys every peer test starts from.
const WITNESS: &str = "[witness]\nurl = \"https://witness.example.workers.dev\"";

#[test]
fn without_peer_keys_there_is_no_peer() {
    let config = load_with(
        Some(WITNESS),
        &[("UPTIMEFISH_WITNESS_TOKEN_FILE", "/token")],
        &[("/token", WITNESS_TOKEN)],
    )
    .unwrap();
    let witness = config.witness.unwrap();
    assert!(witness.peer.is_none());
    assert_eq!(witness.node, None);

    // A node on its own changes nothing.
    let config = load_with(
        Some(&format!("{WITNESS}\nnode = \"B\"")),
        &[("UPTIMEFISH_WITNESS_TOKEN_FILE", "/token")],
        &[("/token", WITNESS_TOKEN)],
    )
    .unwrap();
    let engine = config.engine_config();
    let witness = config.witness.unwrap();
    assert!(witness.peer.is_none());
    assert_eq!(witness.node, Some(Node::B));
    // The alerts' sender is named for the node.
    let sender = engine.sender.unwrap();
    assert!(sender.as_str().starts_with("b:"), "{sender}");
}

#[test]
fn each_process_s_alerts_have_a_sender_of_their_own() {
    let config = load_with(None, &[], &[]).unwrap();
    let (one, two) = (config.engine_config(), config.engine_config());
    let sender = one.sender.clone().unwrap();
    assert!(sender.as_str().starts_with("n:"), "{sender}");
    assert_ne!(one.sender, two.sender);
    assert_eq!(one.lease_epoch, None);
}

#[test]
fn the_peer_comes_from_the_file_and_the_environment() {
    let config = load_with(
        Some(&format!(
            "{WITNESS}\nnode = \"a\"\npeer_listen = \"10.77.0.1:8081\"\npeer_url = \"http://10.77.0.2:8081\""
        )),
        &[
            ("UPTIMEFISH_WITNESS_TOKEN_FILE", "/token"),
            (
                "UPTIMEFISH_WITNESS_PEER_TOKEN_FILE",
                "/run/credentials/uptimefish.service/peer-token",
            ),
        ],
        &[
            ("/token", WITNESS_TOKEN),
            (
                "/run/credentials/uptimefish.service/peer-token",
                &format!("{PEER_TOKEN}\n"),
            ),
        ],
    )
    .unwrap();
    let peer = config.witness.as_ref().unwrap().peer.clone().unwrap();
    assert_eq!(peer.node, Node::A);
    assert_eq!(peer.listen, "10.77.0.1:8081".parse().unwrap());
    assert_eq!(peer.url.as_str(), "http://10.77.0.2:8081/");
    assert_eq!(peer.token.expose(), PEER_TOKEN);
    // Never shown.
    let toml = config.to_redacted_toml();
    assert!(!toml.contains("s3cret"), "{toml}");
    assert!(!format!("{config:?}").contains("s3cret"));
    assert!(toml.contains("node = \"a\""), "{toml}");
    assert!(toml.contains("peer_listen = \"10.77.0.1:8081\""), "{toml}");
    assert!(toml.contains("peer_token = \"[redacted]\""), "{toml}");

    // Every key from the environment alone.
    let config = load_with(
        None,
        &[
            ("UPTIMEFISH_WITNESS_URL", "https://w.example"),
            ("UPTIMEFISH_WITNESS_TOKEN_FILE", "/token"),
            ("UPTIMEFISH_WITNESS_NODE", "b"),
            ("UPTIMEFISH_WITNESS_PEER_LISTEN", "10.77.0.2:8081"),
            ("UPTIMEFISH_WITNESS_PEER_URL", "http://10.77.0.1:8081"),
            ("UPTIMEFISH_WITNESS_PEER_TOKEN_FILE", "/peer"),
        ],
        &[("/token", WITNESS_TOKEN), ("/peer", PEER_TOKEN)],
    )
    .unwrap();
    let peer = config.witness.unwrap().peer.unwrap();
    assert_eq!(peer.node, Node::B);
    assert_eq!(peer.url.as_str(), "http://10.77.0.1:8081/");
}

#[test]
fn the_peer_keys_come_all_together_or_not_at_all() {
    let keys = [
        ("peer_listen", "\"10.77.0.1:8081\""),
        ("peer_url", "\"http://10.77.0.2:8081\""),
        ("peer_token", &format!("{PEER_TOKEN:?}")),
    ];
    // Any one left out is named.
    for (missing, _) in keys {
        let toml = keys
            .iter()
            .filter(|(key, _)| *key != missing)
            .map(|(key, value)| format!("{key} = {value}\n"))
            .collect::<String>();
        let error = load(&format!(
            "{WITNESS}\ntoken = {WITNESS_TOKEN:?}\nnode = \"a\"\n{toml}"
        ))
        .unwrap_err()
        .to_string();
        assert!(error.contains(&format!("witness.{missing}")), "{error}");
        assert!(!error.contains("s3cret"), "{error}");
    }
    // A node is required with them.
    let all = keys
        .iter()
        .map(|(key, value)| format!("{key} = {value}\n"))
        .collect::<String>();
    let error = load(&format!("{WITNESS}\ntoken = {WITNESS_TOKEN:?}\n{all}"))
        .unwrap_err()
        .to_string();
    assert!(error.contains("witness.node: required"), "{error}");
    let error = load(&format!(
        "{WITNESS}\ntoken = {WITNESS_TOKEN:?}\nnode = \"c\"\n{all}"
    ))
    .unwrap_err()
    .to_string();
    assert!(error.contains("witness.node"), "{error}");
}

#[test]
fn peer_values_are_checked() {
    let with = |listen: &str, url: &str, token: &str| {
        load(&format!(
            "{WITNESS}\ntoken = {WITNESS_TOKEN:?}\nnode = \"a\"\npeer_listen = {listen:?}\n\
             peer_url = {url:?}\npeer_token = {token:?}"
        ))
        .map(|config| config.witness.unwrap().peer.unwrap())
    };
    let ok = with("10.77.0.1:8081", "https://10.77.0.2:8443/base/", PEER_TOKEN).unwrap();
    assert_eq!(ok.url.as_str(), "https://10.77.0.2:8443/base/");
    for (listen, url, token, key) in [
        (
            "10.77.0.1",
            "http://10.77.0.2:8081",
            PEER_TOKEN,
            "peer_listen",
        ),
        (
            "nowhere",
            "http://10.77.0.2:8081",
            PEER_TOKEN,
            "peer_listen",
        ),
        ("10.77.0.1:8081", "10.77.0.2:8081", PEER_TOKEN, "peer_url"),
        ("10.77.0.1:8081", "ftp://10.77.0.2", PEER_TOKEN, "peer_url"),
        (
            "10.77.0.1:8081",
            "http://u:p@10.77.0.2",
            PEER_TOKEN,
            "peer_url",
        ),
        (
            "10.77.0.1:8081",
            "http://10.77.0.2/?a=1",
            PEER_TOKEN,
            "peer_url",
        ),
        // Too short, by one.
        (
            "10.77.0.1:8081",
            "http://10.77.0.2:8081",
            "s3cret-0123456789abcdef01234567",
            "peer_token",
        ),
        (
            "10.77.0.1:8081",
            "http://10.77.0.2:8081",
            "s3cret 0123456789abcdef0123456789ab",
            "peer_token",
        ),
        // The witness's own token.
        (
            "10.77.0.1:8081",
            "http://10.77.0.2:8081",
            WITNESS_TOKEN,
            "peer_token",
        ),
    ] {
        let error = with(listen, url, token).unwrap_err().to_string();
        assert!(
            error.contains(&format!("witness.{key}")),
            "{listen} {url}: {error}"
        );
        assert!(!error.contains("s3cret"), "{error}");
    }
    // Exactly 32 characters will do.
    assert_eq!(MIN_PEER_TOKEN, 32);
    with(
        "10.77.0.1:8081",
        "http://10.77.0.2:8081",
        "s3cret-0123456789abcdef012345678",
    )
    .unwrap();
}

/// Admin commands skip the peer keys with the rest of `[witness]`.
#[test]
fn admin_commands_skip_the_peer_too() {
    let config = Config::from_sources_for(
        Purpose::Admin,
        Some((Path::new(FILE), WITNESS)),
        [(
            OsString::from("UPTIMEFISH_WITNESS_PEER_TOKEN_FILE"),
            OsString::from("/run/credentials/unreadable"),
        )],
        |_| Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied")),
        || DatabaseUrl::default_given(false),
    )
    .unwrap();
    assert!(config.witness.is_none());
}

fn paired_standby() -> String {
    format!(
        r#"[database]
url = "postgres://primary/db"
migrate = false
{WITNESS}
token = "{WITNESS_TOKEN}"
node = "b"
peer_listen = "127.0.0.1:0"
peer_url = "http://127.0.0.1:8081"
peer_token = "{PEER_TOKEN}"
"#
    )
}

#[test]
fn standby_requires_a_non_migrating_postgres_peer_on_b() {
    let file = paired_standby();
    let vars = [("UPTIMEFISH_STANDBY_DATABASE_URL_FILE", "/standby")];
    let files = [("/standby", "postgres://role:hidden@replica/db\n")];
    let c = load_with(Some(&file), &vars, &files).unwrap();
    assert!(matches!(c.standby_url, Some(DatabaseUrl::Postgres(_))));
    assert!(c.to_redacted_toml().contains("standby_url"));
    assert!(!c.to_redacted_toml().contains("hidden"));
    assert!(!format!("{c:?}").contains("hidden"));
    for invalid in [
        file.replace("migrate = false", "migrate = true"),
        file.replace("node = \"b\"", "node = \"a\""),
        file.split("[witness]").next().unwrap().to_owned(),
    ] {
        assert!(load_with(Some(&invalid), &vars, &files).is_err());
    }
    for url in ["sqlite::memory:", "postgres://primary/db", "invalid-hidden"] {
        let e = load_with(Some(&file), &vars, &[("/standby", url)]).unwrap_err();
        assert!(!e.to_string().contains("hidden"));
    }
    let both = [
        vars[0],
        ("UPTIMEFISH_DATABASE_STANDBY_URL", "postgres://other/db"),
    ];
    assert!(load_with(Some(&file), &both, &files).is_err());
}

#[test]
fn admin_commands_never_read_standby_credentials() {
    let file = paired_standby().replace(
        "[database]",
        "[database]\nstandby_url = \"postgres://replica/db\"",
    );
    let config = Config::from_sources_for(
        Purpose::Admin,
        Some((Path::new(FILE), &file)),
        [(
            "UPTIMEFISH_STANDBY_DATABASE_URL_FILE".into(),
            "/unavailable".into(),
        )],
        |_| panic!("admin command read standby credentials"),
        || DatabaseUrl::SqliteMemory,
    )
    .unwrap();
    assert!(config.standby_url.is_none());
    assert_eq!(config.database.to_string(), "postgres://primary/db");
}

#[test]
fn spool_limits_default_override_and_round_trip() {
    let defaults = load("").unwrap().spool;
    assert_eq!(defaults.max_result_bytes, 2 << 30);
    assert_eq!(defaults.min_free_bytes, 5 << 30);
    assert_eq!(defaults.limits(), uptimefish_spool::Limits::default());
    let config = load_with(
        Some("[spool]\nmax_result_bytes = 42\nmin_free_bytes = 12345678901"),
        &[("UPTIMEFISH_SPOOL_MAX_RESULT_BYTES", "0")],
        &[],
    )
    .unwrap();
    let limits = config.spool.limits();
    assert_eq!(limits.max_result_bytes, 0);
    assert_eq!(limits.min_free_bytes, 12345678901);
    assert_eq!(limits.min_free_percent, 10);
    let rendered = config.to_redacted_toml();
    assert_eq!(load(&rendered).unwrap().spool, config.spool);
    let large = load_with(
        None,
        &[("UPTIMEFISH_SPOOL_MIN_FREE_BYTES", "18446744073709551615")],
        &[],
    )
    .unwrap();
    assert_eq!(
        load(&large.to_redacted_toml())
            .unwrap()
            .spool
            .min_free_bytes,
        u64::MAX
    );
    assert!(rendered.contains("[spool]"));
    assert!(rendered.contains("max_result_bytes = 0"));
    assert!(rendered.contains("min_free_bytes = 12345678901"));
    for invalid in [
        "max_result_bytes = -1",
        "min_free_bytes = 0.5",
        "max_results_bytes = 1",
    ] {
        assert!(load(&format!("[spool]\n{invalid}")).is_err());
    }
}
