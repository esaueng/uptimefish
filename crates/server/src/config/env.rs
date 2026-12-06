//! Settings from `UPTIMEWORKER_<SECTION>_<KEY>` environment variables.
//!
//! A variable names its section, then its key, in upper case:
//! `UPTIMEWORKER_SERVER_LISTEN` sets `[server] listen`, and
//! `UPTIMEWORKER_CHECKS_MAX_CONCURRENT` sets `[checks] max_concurrent`.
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

/// Every environment variable this binary reads starts with this.
pub const PREFIX: &str = "UPTIMEWORKER_";
/// The config file's path, like `--config`.
pub const CONFIG_VAR: &str = "UPTIMEWORKER_CONFIG";
/// The new user's password for `create-user`.
pub const PASSWORD_VAR: &str = "UPTIMEWORKER_PASSWORD";
/// A file holding the new user's password, for `create-user`.
pub const PASSWORD_FILE_VAR: &str = "UPTIMEWORKER_PASSWORD_FILE";

/// The config file's sections.
pub(super) const SECTIONS: [&str; 7] = [
    "server",
    "database",
    "checks",
    "retention",
    "smtp",
    "auth",
    "log",
];

/// Prefixed variables that are not settings.
const NOT_SETTINGS: [&str; 3] = ["CONFIG", "PASSWORD", "PASSWORD_FILE"];

/// One setting from the environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Override {
    /// The variable it came from, for error messages.
    pub var: String,
    pub section: String,
    pub key: String,
    pub value: String,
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
        let (section, key) = rest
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
            value,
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
                ("UPTIMEWORKER_SERVER_LISTEN", "127.0.0.1:9000"),
                ("UPTIMEWORKER_CHECKS_MAX_CONCURRENT", "8"),
                ("UPTIMEWORKER_SERVER_TRUSTED_PROXY_HEADER", "X-Real-IP"),
                ("UPTIMEWORKER_CONFIG", "/etc/uptimeworker.toml"),
                ("UPTIMEWORKER_PASSWORD", "not a setting"),
                ("UPTIMEWORKER_LOG_LEVEL", ""),
                ("PATH", "/usr/bin"),
            ]),
            no_files,
        )
        .unwrap();
        let keys: Vec<_> = found
            .iter()
            .map(|o| format!("{}.{}={}", o.section, o.key, o.value))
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
            vars(&[("UPTIMEWORKER_DATABASE_URL_FILE", "/run/secrets/db")]),
            |path| {
                assert_eq!(path, Path::new("/run/secrets/db"));
                Ok("postgres://u:p@db/uw\r\n".into())
            },
        )
        .unwrap();
        assert_eq!(found[0].key, "url");
        assert_eq!(found[0].value, "postgres://u:p@db/uw");

        let error = overrides(
            vars(&[("UPTIMEWORKER_SMTP_PASSWORD_FILE", "/missing")]),
            no_files,
        )
        .unwrap_err();
        assert!(matches!(error, ConfigError::SecretFile { .. }), "{error}");
    }

    #[test]
    fn rejects_unknown_sections_and_duplicates() {
        for name in [
            "UPTIMEWORKER_SEVER_LISTEN",
            "UPTIMEWORKER_LISTEN",
            "UPTIMEWORKER_LOG_",
        ] {
            let error = overrides(vars(&[(name, "x")]), no_files).unwrap_err();
            assert!(error.to_string().contains(name), "{error}");
        }
        let error = overrides(
            vars(&[
                ("UPTIMEWORKER_SMTP_PASSWORD", "a"),
                ("UPTIMEWORKER_SMTP_PASSWORD_FILE", "/run/secrets/smtp"),
            ]),
            |_| Ok("b".into()),
        )
        .unwrap_err();
        assert!(error.to_string().contains("same setting"), "{error}");
    }
}
