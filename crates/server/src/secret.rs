//! A string that never prints.

use std::fmt;

use serde::Deserialize;
use serde::de::{self, Deserializer, Unexpected, Visitor};

/// A secret from the config file or environment, such as a password. Its
/// `Debug` shows only that it is set, and it has no `Display`, so it cannot
/// end up in a log line by accident. Read it with [`Secret::expose`].
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The secret itself, for the one place that needs it.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret([redacted])")
    }
}

/// Reads a string. A value of another type is reported without echoing it,
/// as serde's own message would.
impl<'de> Deserialize<'de> for Secret {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SecretVisitor;

        impl SecretVisitor {
            fn wrong<E: de::Error>(self) -> Result<Secret, E> {
                Err(E::invalid_type(
                    Unexpected::Other("a non-string value"),
                    &self,
                ))
            }
        }

        impl Visitor<'_> for SecretVisitor {
            type Value = Secret;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a string")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Secret, E> {
                Ok(Secret::new(value))
            }

            fn visit_string<E: de::Error>(self, value: String) -> Result<Secret, E> {
                Ok(Secret(value))
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Secret, E> {
                self.wrong()
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Secret, E> {
                self.wrong()
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Secret, E> {
                self.wrong()
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Secret, E> {
                self.wrong()
            }
        }

        deserializer.deserialize_string(SecretVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_hides_the_value() {
        let secret = Secret::new("hunter2-hunter2");
        assert_eq!(format!("{secret:?}"), "Secret([redacted])");
        assert_eq!(secret.expose(), "hunter2-hunter2");
    }

    #[test]
    fn a_wrong_type_is_not_echoed() {
        #[derive(Debug, Deserialize)]
        struct Holder {
            #[allow(dead_code)]
            password: Secret,
        }
        let error = toml::from_str::<Holder>("password = 987654321").unwrap_err();
        // The config loader reports the message and line, never the snippet.
        assert!(!error.message().contains("987654321"), "{error}");
    }
}
