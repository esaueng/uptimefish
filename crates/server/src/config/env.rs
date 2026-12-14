//! Settings from `UPTIMEFISH_<SECTION>_<KEY>` environment variables.
//!
//! A variable names its section, then its key, in upper case:
//! `UPTIMEFISH_SERVER_LISTEN` sets `[server] listen`, and
//! `UPTIMEFISH_CHECKS_MAX_CONCURRENT` sets `[checks] max_concurrent`.
//! Section names have no underscore, so the first one after the prefix ends
//! the section. Adding `_FILE` reads the value from that file instead, with
//! one trailing newline removed, for Docker and systemd secrets.
//!
//! Values are strings; the loader parses numbers and booleans. An empty
//! value counts as unset, as compose files often pass empty variables.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

use super::ConfigError;
use crate::secret::Secret;

/// Every environment variable this binary reads starts with this.
pub const PREFIX: &str = "UPTIMEFISH_";
/// The config file's path, like `--config`.
pub const CONFIG_VAR: &str = "UPTIMEFISH_CONFIG";
/// The new user's password for `create-user`.
pub const PASSWORD_VAR: &str = "UPTIMEFISH_PASSWORD";
/// A file holding the new user's password, for `create-user`.
pub const PASSWORD_FILE_VAR: &str = "UPTIMEFISH_PASSWORD_FILE";

/// The config file's sections.
pub(super) const SECTIONS: [&str; 10] = [
    "server",
    "database",
    "checks",
    "retention",
    "smtp",
    "auth",
    "log",
    "witness",
    "agents",
    "spool",
];

/// Prefixed variables that are not settings.
const NOT_SETTINGS: [&str; 3] = ["CONFIG", "PASSWORD", "PASSWORD_FILE"];

// The deployment credential uses STANDBY_DATABASE_URL. Accept the
// regular DATABASE_STANDBY_URL spelling too, with the same duplicate check.
fn canonical(rest: &str) -> &str {
    match rest {
        "standby_database_url" => "database_standby_url",
        "standby_database_url_file" => "database_standby_url_file",
        other => other,
    }
}

pub(super) fn is_standby_var(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .and_then(|s| s.strip_prefix(PREFIX))
        .is_some_and(|s| {
            matches!(
                canonical(&s.to_ascii_lowercase()),
                "database_standby_url" | "database_standby_url_file"
            )
        })
}

/// Whether `name` sets something in `[witness]`.
pub(super) fn is_witness_var(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .and_then(|name| name.strip_prefix(PREFIX))
        .is_some_and(|rest| rest.to_ascii_lowercase().starts_with("witness_"))
}

/// One setting from the environment. Any value may be a secret, so its
/// `Debug` never shows one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Override {
    /// The variable it came from, for error messages.
    pub var: String,
    pub section: String,
    pub key: String,
    pub value: Secret,
}

/// The settings in `vars`. `read_file` reads `_FILE` variables.
pub(super) fn overrides(
    vars: impl IntoIterator<Item = (OsString, OsString)>,
    read_file: impl Fn(&Path) -> io::Result<String>,
) -> Result<Vec<Override>, ConfigError> {
    let mut found: Vec<Override> = Vec::new();
    for (name, value) in vars {
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(rest) = name.strip_prefix(PREFIX) else {
            continue;
        };
        if NOT_SETTINGS.contains(&rest) {
            continue;
        }
        let value = value.into_string().map_err(|_| ConfigError::Env {
            var: name.to_owned(),
            reason: "the value is not valid UTF-8".into(),
        })?;
        if value.is_empty() {
            continue;
        }
        let rest = rest.to_ascii_lowercase();
        let (section, key) = canonical(&rest)
            .split_once('_')
            .filter(|(section, key)| SECTIONS.contains(section) && !key.is_empty())
            .ok_or_else(|| ConfigError::Env {
                var: name.to_owned(),
                reason: format!(
                    "not a setting: expected {PREFIX}<SECTION>_<KEY> with a section of {}",
                    SECTIONS.join(", ")
                ),
            })?;
        let (key, value) = match key.strip_suffix("_file") {
            Some(key) if !key.is_empty() => {
                let path = PathBuf::from(&value);
                let contents = read_file(&path).map_err(|source| ConfigError::SecretFile {
                    var: name.to_owned(),
                    path,
                    source,
                })?;
                (key, strip_newline(contents))
            }
            _ => (key, value),
        };
        if let Some(other) = found.iter().find(|o| o.section == section && o.key == key) {
            return Err(ConfigError::Env {
                var: name.to_owned(),
                reason: format!("{} sets the same setting; use one", other.var),
            });
        }
        found.push(Override {
            var: name.to_owned(),
            section: section.to_owned(),
            key: key.to_owned(),
            value: Secret::new(value),
        });
    }
    Ok(found)
}

/// Removes one trailing newline, as editors and `echo` add.
pub(crate) fn strip_newline(mut value: String) -> String {
    if value.ends_with('\n') {
        value.pop();
        if value.ends_with('\r') {
            value.pop();
        }
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        pairs
            .iter()
            .map(|(k, v)| (OsString::from(k), OsString::from(v)))
            .collect()
    }

    fn no_files(_: &Path) -> io::Result<String> {
        Err(io::Error::new(io::ErrorKind::NotFound, "no files here"))
    }

    #[test]
    fn maps_section_and_key() {
        let found = overrides(
            vars(&[
                ("UPTIMEFISH_SERVER_LISTEN", "127.0.0.1:9000"),
                ("UPTIMEFISH_CHECKS_MAX_CONCURRENT", "8"),
                ("UPTIMEFISH_SERVER_TRUSTED_PROXY_HEADER", "X-Real-IP"),
                ("UPTIMEFISH_CONFIG", "/etc/uptimefish.toml"),
                ("UPTIMEFISH_PASSWORD", "not a setting"),
                ("UPTIMEFISH_LOG_LEVEL", ""),
                ("PATH", "/usr/bin"),
            ]),
            no_files,
        )
        .unwrap();
        let keys: Vec<_> = found
            .iter()
            .map(|o| format!("{}.{}={}", o.section, o.key, o.value.expose()))
            .collect();
        assert_eq!(
            keys,
            [
                "server.listen=127.0.0.1:9000",
                "checks.max_concurrent=8",
                "server.trusted_proxy_header=X-Real-IP",
            ]
        );
    }

    #[test]
    fn reads_file_variants() {
        let found = overrides(
            vars(&[("UPTIMEFISH_DATABASE_URL_FILE", "/run/secrets/db")]),
            |path| {
                assert_eq!(path, Path::new("/run/secrets/db"));
                Ok("postgres://u:p@db/uw\r\n".into())
            },
        )
        .unwrap();
        assert_eq!(found[0].key, "url");
        assert_eq!(found[0].value.expose(), "postgres://u:p@db/uw");

        let found = overrides(
            vars(&[("UPTIMEFISH_WITNESS_TOKEN_FILE", "/run/credentials/witness")]),
            |_| Ok("node-token\n".into()),
        )
        .unwrap();
        assert_eq!(
            (found[0].section.as_str(), found[0].key.as_str()),
            ("witness", "token")
        );
        assert_eq!(found[0].value.expose(), "node-token");

        let error = overrides(
            vars(&[("UPTIMEFISH_SMTP_PASSWORD_FILE", "/missing")]),
            no_files,
        )
        .unwrap_err();
        assert!(matches!(error, ConfigError::SecretFile { .. }), "{error}");
    }

    /// Regression: values, which `_FILE` variables read from secret
    /// files, showed in `Debug`.
    #[test]
    fn debug_never_shows_a_value() {
        let found = overrides(
            vars(&[
                ("UPTIMEFISH_WITNESS_TOKEN_FILE", "/run/credentials/witness"),
                ("UPTIMEFISH_SMTP_PASSWORD", "smtp-s3cret"),
            ]),
            |_| Ok("witness-s3cret".into()),
        )
        .unwrap();
        let debug = format!("{found:?}");
        assert!(!debug.contains("s3cret"), "{debug}");
        assert!(debug.contains("UPTIMEFISH_WITNESS_TOKEN_FILE"), "{debug}");
    }

    #[test]
    fn rejects_unknown_sections_and_duplicates() {
        for name in [
            "UPTIMEFISH_SEVER_LISTEN",
            "UPTIMEFISH_LISTEN",
            "UPTIMEFISH_LOG_",
        ] {
            let error = overrides(vars(&[(name, "x")]), no_files).unwrap_err();
            assert!(error.to_string().contains(name), "{error}");
        }
        let error = overrides(
            vars(&[
                ("UPTIMEFISH_SMTP_PASSWORD", "a"),
                ("UPTIMEFISH_SMTP_PASSWORD_FILE", "/run/secrets/smtp"),
            ]),
            |_| Ok("b".into()),
        )
        .unwrap_err();
        assert!(error.to_string().contains("same setting"), "{error}");
    }
}
