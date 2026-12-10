//! Twingate service keys: checking an uploaded one, writing it where the
//! Twingate client reads it, and reading back the parts that are not
//! secret.
//!
//! A service key lets whoever holds it connect as the service account, so
//! it is never logged, echoed, returned by the API or stored in the
//! database: it exists only in the key file. Only its `network` and
//! `key_id` are ever shown.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

use serde_json::{Map, Value};

use crate::view::TwingateKey;

/// Largest key file accepted. Twingate's are about 530 bytes.
pub const MAX_KEY_BYTES: usize = 16 * 1024;

/// The fields every service key has, each a string.
pub const REQUIRED_FIELDS: [&str; 7] = [
    "version",
    "network",
    "service_account_id",
    "private_key",
    "key_id",
    "expires_at",
    "login_path",
];

/// Longest `network` or `key_id` shown.
const MAX_SHOWN_CHARS: usize = 256;

/// Why a key was refused. The messages never quote the key.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum KeyError {
    #[error("this server is not set up to take a Twingate service key")]
    NotEnabled,
    #[error("choose the service key file to upload")]
    Empty,
    #[error("the file is larger than a service key ({MAX_KEY_BYTES} bytes at most)")]
    TooLarge,
    #[error("the file is not a Twingate service key: it is not a JSON object")]
    NotObject,
    #[error("the file is not a Twingate service key: it has no {0} field")]
    Missing(&'static str),
    #[error("the file is not a Twingate service key: its {0} field is not plain text")]
    Unprintable(&'static str),
    #[error("the key could not be saved; the server's log says why")]
    Write,
}

/// Checks that `bytes` is a service key and returns the parts that may be
/// shown. Nothing else in it is used.
pub fn validate(bytes: &[u8]) -> Result<TwingateKey, KeyError> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Err(KeyError::Empty);
    }
    if bytes.len() > MAX_KEY_BYTES {
        return Err(KeyError::TooLarge);
    }
    // serde_json's error would quote no input, but it is not shown anyway.
    let object: Map<String, Value> =
        serde_json::from_slice(bytes).map_err(|_| KeyError::NotObject)?;
    for field in REQUIRED_FIELDS {
        match object.get(field) {
            Some(Value::String(text)) if !text.trim().is_empty() => {}
            _ => return Err(KeyError::Missing(field)),
        }
    }
    let shown = |field: &'static str| -> Result<String, KeyError> {
        let text = object
            .get(field)
            .and_then(Value::as_str)
            .ok_or(KeyError::Missing(field))?;
        if text.chars().count() > MAX_SHOWN_CHARS || text.chars().any(char::is_control) {
            return Err(KeyError::Unprintable(field));
        }
        Ok(text.to_owned())
    };
    Ok(TwingateKey {
        network: shown("network")?,
        key_id: shown("key_id")?,
    })
}

/// What the key file holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyFile {
    /// Whether a non-empty file is in place.
    pub present: bool,
    /// Its shown parts, when it is a valid key.
    pub key: Option<TwingateKey>,
}

/// Reads the key file at `path`. A missing, unreadable or empty file is no
/// key.
pub fn read(path: &Path) -> KeyFile {
    let mut bytes = Vec::new();
    let read = File::open(path).and_then(|file| {
        io::Read::read_to_end(
            &mut io::Read::take(file, MAX_KEY_BYTES as u64 + 1),
            &mut bytes,
        )
    });
    if read.is_err() || bytes.iter().all(u8::is_ascii_whitespace) {
        return KeyFile {
            present: false,
            key: None,
        };
    }
    KeyFile {
        present: true,
        key: validate(&bytes).ok(),
    }
}

/// Replaces the file at `path` with `bytes`, readable by its owner only.
/// The new file is written beside it and renamed over it, so a reader sees
/// the old key or the new one, never part of one.
pub fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "the key path names no file"))?;
    let mut suffix = [0u8; 8];
    getrandom::fill(&mut suffix).map_err(io::Error::other)?;
    let suffix: String = suffix.iter().map(|byte| format!("{byte:02x}")).collect();
    let temp = dir.join(format!(".{}.{suffix}.tmp", name.to_string_lossy()));
    let written = (|| {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temp, path)?;
        // So the rename survives a crash too.
        #[cfg(unix)]
        File::open(dir)?.sync_all()?;
        Ok(())
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temp);
    }
    written
}

/// Makes sure a key file exists at `path`, creating an empty one if not.
/// A container that mounts the file needs it to exist before it starts.
pub fn ensure_exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            write(path, b"")?;
            Ok(true)
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A made-up key in the service key format. Not a real key.
    pub(crate) const KEY: &str = r#"{
        "version": "1",
        "network": "example.twingate.com",
        "service_account_id": "c2VydmljZS1hY2NvdW50",
        "private_key": "-----BEGIN PRIVATE KEY-----\nnot-a-real-key\n-----END PRIVATE KEY-----",
        "key_id": "a2V5LWlk",
        "expires_at": "2027-01-01T00:00:00+00:00",
        "login_path": "/api/v4/headless/login"
    }"#;

    #[test]
    fn a_service_key_shows_only_its_network_and_id() {
        let key = validate(KEY.as_bytes()).unwrap();
        assert_eq!(
            key,
            TwingateKey {
                network: "example.twingate.com".into(),
                key_id: "a2V5LWlk".into(),
            }
        );
        let shown = serde_json::to_string(&key).unwrap();
        assert!(!shown.contains("not-a-real-key"), "{shown}");
    }

    #[test]
    fn anything_else_is_refused_without_quoting_it() {
        let without = |field: &str| {
            let mut object: Map<String, Value> = serde_json::from_str(KEY).unwrap();
            object.remove(field);
            serde_json::to_vec(&object).unwrap()
        };
        for field in REQUIRED_FIELDS {
            assert_eq!(
                validate(&without(field)),
                Err(KeyError::Missing(field)),
                "{field}"
            );
        }
        let numeric = KEY.replace(r#""version": "1""#, r#""version": 1"#);
        assert_eq!(
            validate(numeric.as_bytes()),
            Err(KeyError::Missing("version"))
        );
        let blank = KEY.replace(r#""key_id": "a2V5LWlk""#, r#""key_id": " ""#);
        assert_eq!(validate(blank.as_bytes()), Err(KeyError::Missing("key_id")));
        let control = KEY.replace("example.twingate.com", "exa\\u0007mple");
        assert_eq!(
            validate(control.as_bytes()),
            Err(KeyError::Unprintable("network"))
        );
        for bytes in [&b""[..], b"  \n", b"[]", b"\"key\"", b"{", b"\xff\xfe"] {
            let error = validate(bytes).unwrap_err();
            assert!(
                matches!(error, KeyError::Empty | KeyError::NotObject),
                "{bytes:?}"
            );
        }
        let large = format!("{}{}", KEY, " ".repeat(MAX_KEY_BYTES));
        assert_eq!(validate(large.as_bytes()), Err(KeyError::TooLarge));
        // No message quotes the key.
        let error = validate(&without("network")).unwrap_err().to_string();
        assert!(!error.contains("not-a-real-key"), "{error}");
    }

    #[test]
    fn the_key_file_is_replaced_whole_and_kept_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("service_key.json");
        assert_eq!(
            read(&path),
            KeyFile {
                present: false,
                key: None
            }
        );
        assert!(ensure_exists(&path).unwrap());
        assert!(!ensure_exists(&path).unwrap(), "an existing file is kept");
        assert_eq!(fs::read(&path).unwrap(), b"");
        assert!(!read(&path).present);

        write(&path, KEY.as_bytes()).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), KEY);
        let file = read(&path);
        assert!(file.present);
        assert_eq!(file.key.unwrap().key_id, "a2V5LWlk");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        // A file that is not a key is present but shows nothing.
        write(&path, b"{\"other\": true}").unwrap();
        assert_eq!(
            read(&path),
            KeyFile {
                present: true,
                key: None
            }
        );
        write(&path, b"").unwrap();
        assert!(!read(&path).present);
        // No temporary files are left behind.
        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, ["service_key.json"]);
        // A directory that does not exist fails, leaving nothing.
        assert!(write(&dir.path().join("missing/service_key.json"), b"").is_err());
    }
}
