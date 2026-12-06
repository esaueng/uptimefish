//! The `[database] url` setting.

use std::fmt;
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};

use url::Url;

use crate::secret::Secret;

/// Where the service runs as a system service, and keeps its database.
pub const DATA_DIR: &str = "/var/lib/uptimeworker";
/// The database inside [`DATA_DIR`].
pub const SERVICE_DATABASE: &str = "sqlite:///var/lib/uptimeworker/uptimeworker.db";
/// The database for a local run, in the working directory.
pub const LOCAL_DATABASE: &str = "sqlite://./uptimeworker.db";

/// Which database to use. Its `Display` and `Debug` never show a password.
#[derive(Clone, PartialEq, Eq)]
pub enum DatabaseUrl {
    /// `sqlite://<path>`: a file, created if missing. `sqlite:///abs/path`
    /// is absolute and `sqlite://./rel/path` relative to the working
    /// directory.
    Sqlite(PathBuf),
    /// `sqlite::memory:`: a private database that is gone at exit, for
    /// trying things out and tests.
    SqliteMemory,
    /// `postgres://` or `postgresql://`, passed to the driver as is.
    Postgres(Secret),
}

impl DatabaseUrl {
    /// Parses a URL. The reason for a failure never repeats the URL, which
    /// may hold a password.
    pub fn parse(value: &str) -> Result<Self, &'static str> {
        let value = value.trim();
        if value == "sqlite::memory:" {
            return Ok(Self::SqliteMemory);
        }
        if let Some(path) = value.strip_prefix("sqlite://") {
            if path.is_empty() {
                return Err(
                    "a sqlite:// URL needs a file path, such as sqlite://./uptimeworker.db",
                );
            }
            return Ok(Self::Sqlite(PathBuf::from(path)));
        }
        if value.starts_with("postgres://") || value.starts_with("postgresql://") {
            let url = Url::parse(value).map_err(|_| "not a valid postgres:// URL")?;
            if url.host_str().is_none_or(str::is_empty) && url.query().is_none() {
                return Err("a postgres:// URL needs a host");
            }
            // The driver logs an unrecognized parameter with its value, which
            // could be a misspelled password, so refuse those instead.
            if url
                .query_pairs()
                .any(|(key, _)| !is_known_postgres_parameter(&key))
            {
                return Err(
                    "a postgres:// URL has an unrecognized query parameter; see the driver's list",
                );
            }
            return Ok(Self::Postgres(Secret::new(value)));
        }
        Err("expected sqlite://<path>, sqlite::memory: or postgres://...")
    }

    /// The default: [`SERVICE_DATABASE`] when [`DATA_DIR`] exists and is
    /// writable, as when installed as a service, else [`LOCAL_DATABASE`].
    pub fn default_for_host() -> Self {
        Self::default_given(data_dir_usable(Path::new(DATA_DIR)))
    }

    pub(crate) fn default_given(data_dir_usable: bool) -> Self {
        let url = if data_dir_usable {
            SERVICE_DATABASE
        } else {
            LOCAL_DATABASE
        };
        match Self::parse(url) {
            Ok(url) => url,
            Err(_) => Self::SqliteMemory,
        }
    }

    /// `sqlite` or `postgres`.
    pub fn backend(&self) -> &'static str {
        match self {
            Self::Sqlite(_) | Self::SqliteMemory => "sqlite",
            Self::Postgres(_) => "postgres",
        }
    }
}

impl fmt::Display for DatabaseUrl {
    /// The URL with any password and query string replaced, for logs.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sqlite(path) => write!(f, "sqlite://{}", path.display()),
            Self::SqliteMemory => f.write_str("sqlite::memory:"),
            Self::Postgres(secret) => {
                let Ok(mut url) = Url::parse(secret.expose()) else {
                    return f.write_str("postgres://[redacted]");
                };
                if url.password().is_some() {
                    // Only fails for URLs that cannot have a password.
                    url.set_password(Some("redacted")).ok();
                }
                let had_query = url.query().is_some();
                url.set_query(None);
                url.set_fragment(None);
                write!(f, "{url}")?;
                if had_query {
                    f.write_str("?[redacted]")?;
                }
                Ok(())
            }
        }
    }
}

impl fmt::Debug for DatabaseUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DatabaseUrl({self})")
    }
}

/// The query parameters the Postgres driver (sqlx 0.9) understands.
fn is_known_postgres_parameter(key: &str) -> bool {
    matches!(
        key,
        "sslmode"
            | "ssl-mode"
            | "sslrootcert"
            | "ssl-root-cert"
            | "ssl-ca"
            | "sslcert"
            | "ssl-cert"
            | "sslkey"
            | "ssl-key"
            | "statement-cache-capacity"
            | "host"
            | "hostaddr"
            | "port"
            | "dbname"
            | "user"
            | "password"
            | "application_name"
            | "options"
    ) || (key.starts_with("options[") && key.ends_with(']'))
}

/// Whether `dir` is a directory this process can create files in. Probes by
/// creating a new file under a random name and removing it: the only write
/// outside a database path the binary makes. Only a file this call created
/// counts, so a leftover probe never makes a directory look writable, and
/// no existing file is ever opened or removed.
fn data_dir_usable(dir: &Path) -> bool {
    if !dir.is_dir() {
        return false;
    }
    (0..PROBE_ATTEMPTS).any(|_| {
        let mut suffix = [0u8; 8];
        getrandom::fill(&mut suffix).is_ok()
            && probe(&dir.join(format!(
                ".uptimeworker-write-test-{}",
                u64::from_le_bytes(suffix)
            )))
            .is_ok()
    })
}

/// Names tried before deciding a directory is not writable. Each name is
/// random, so only a directory that refuses new files fails them all.
const PROBE_ATTEMPTS: usize = 3;

/// Creates `path`, which must not exist yet, and removes it.
fn probe(path: &Path) -> std::io::Result<()> {
    drop(OpenOptions::new().write(true).create_new(true).open(path)?);
    std::fs::remove_file(path).ok();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_each_kind() {
        assert_eq!(
            DatabaseUrl::parse(SERVICE_DATABASE),
            Ok(DatabaseUrl::Sqlite(PathBuf::from(
                "/var/lib/uptimeworker/uptimeworker.db"
            )))
        );
        assert_eq!(
            DatabaseUrl::parse(LOCAL_DATABASE),
            Ok(DatabaseUrl::Sqlite(PathBuf::from("./uptimeworker.db")))
        );
        assert_eq!(
            DatabaseUrl::parse("sqlite::memory:"),
            Ok(DatabaseUrl::SqliteMemory)
        );
        let pg = DatabaseUrl::parse("postgres://uw:pw@db.internal:5432/uw").unwrap();
        assert_eq!(pg.backend(), "postgres");
        for bad in ["sqlite://", "mysql://x", "postgres://", "", "sqlite:x.db"] {
            assert!(DatabaseUrl::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn errors_and_output_never_show_the_password() {
        let url = DatabaseUrl::parse(
            "postgres://uw:s3cret-pw@db.internal:5432/uw?sslmode=require&password=q-s3cret",
        )
        .unwrap();
        let shown = format!("{url} {url:?}");
        assert!(!shown.contains("s3cret"), "{shown}");
        assert!(shown.contains("db.internal:5432/uw"), "{shown}");
        assert_eq!(
            url.to_string(),
            "postgres://uw:redacted@db.internal:5432/uw?[redacted]"
        );
        let reason = DatabaseUrl::parse("postgres://uw:s3cret@[bad").unwrap_err();
        assert!(!reason.contains("s3cret"));
    }

    #[test]
    fn the_default_depends_on_the_data_dir() {
        assert_eq!(
            DatabaseUrl::default_given(true).to_string(),
            SERVICE_DATABASE
        );
        assert_eq!(
            DatabaseUrl::default_given(false).to_string(),
            LOCAL_DATABASE
        );
    }

    #[test]
    fn probes_the_data_dir_without_leaving_files() {
        let dir = tempfile::tempdir().unwrap();
        assert!(data_dir_usable(dir.path()));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        assert!(!data_dir_usable(&dir.path().join("missing")));
    }

    #[test]
    fn the_probe_never_touches_or_counts_existing_files() {
        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().join(".uptimeworker-write-test-1");
        std::fs::write(&existing, "keep me").unwrap();
        // An existing name is a failure, not proof of write access.
        let error = probe(&existing).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert!(data_dir_usable(dir.path()));
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "keep me");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn unknown_postgres_parameters_are_refused_without_echo() {
        for ok in [
            "postgres://uw@db/uw?sslmode=verify-full&application_name=uw",
            "postgres://uw@db/uw?options[search_path]=uw",
            "postgres:///uw?host=/var/run/postgresql",
        ] {
            assert!(DatabaseUrl::parse(ok).is_ok(), "{ok}");
        }
        let reason = DatabaseUrl::parse("postgres://uw@db/uw?passwd=s3cret").unwrap_err();
        assert!(reason.contains("unrecognized") && !reason.contains("s3cret"));
    }
}
