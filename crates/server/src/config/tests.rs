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
    assert_eq!(config.checks.network, Network::Any);
    assert_eq!(config.checks.max_concurrent, 256);
    assert_eq!(config.checks.dns_upstream, None);
    assert_eq!(config.checks.location_name, "local");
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

    // An empty file is the same as none.
    assert_eq!(format!("{:?}", load("").unwrap()), format!("{config:?}"));

    let api = config.api_config();
    assert_eq!(api.network, Network::Any);
    assert_eq!(api.client_ip_header, None);
    let engine = config.engine_config();
    assert_eq!(engine.max_concurrent_checks, 256);
    assert_eq!(engine.shutdown_grace, SHUTDOWN_GRACE);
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

        [checks]
        network = "public"
        max_concurrent = 64
        dns_upstream = "9.9.9.9"
        location_name = "office"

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
    assert_eq!(config.checks.network, Network::Public);
    assert_eq!(config.checks.max_concurrent, 64);
    assert_eq!(
        config.checks.dns_upstream,
        Some("9.9.9.9:53".parse().unwrap())
    );
    assert_eq!(config.checks.location_name, "office");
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
fn the_redacted_toml_loads_back() {
    let config = load(
        r#"
        [server]
        trusted_proxy_header = "x-real-ip"
        [checks]
        network = "public"
        allow_cidrs = ["10.0.0.0/8", "fd7a:115c:a1e0::/48"]
        dns_upstream = "[2606:4700:4700::1111]:53"
        [smtp]
        host = "smtp.example.com"
        from = "alerts@example.com"
        "#,
    )
    .unwrap();
    let again = load(&config.to_redacted_toml()).unwrap();
    assert_eq!(format!("{again:?}"), format!("{config:?}"));
}
