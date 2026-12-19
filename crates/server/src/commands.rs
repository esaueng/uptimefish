//! One-shot database, account, configuration, journal and theme commands.

mod spool;
mod theme;
mod transfer;
pub use spool::{SpoolCommand, spool, spool_status};
pub use theme::{ThemeCommand, theme};
pub use transfer::{export, format_report, import};

use std::io::IsTerminal;

use thiserror::Error;
use uptimefish_api::auth::{hash_password, validate_password};
use uptimefish_api::{Clock, SystemClock};
use uptimefish_checker::Checker;
use uptimefish_notify::Dispatcher;
use uptimefish_storage::{ConflictKind, NewUser, Role, StorageError, User};

use crate::config::env::{PASSWORD_FILE_VAR, PASSWORD_VAR, strip_newline};
use crate::config::{Config, NOTIFICATION_TIMEOUT};
use crate::database::Database;

/// Longest email address accepted, as in RFC 5321.
const MAX_EMAIL_BYTES: usize = 254;

/// A subcommand failed.
#[derive(Debug, Error)]
pub enum CommandError {
    #[error("could not open the database")]
    Database(#[source] StorageError),
    #[error("{0}")]
    Invalid(String),
    #[error("a user with this email already exists")]
    EmailTaken,
    #[error("could not create the user")]
    Storage(#[source] StorageError),
    #[error("could not read the password")]
    Prompt(#[source] std::io::Error),
    #[error("could not build the checker")]
    Checker(#[from] uptimefish_checker::BuildError),
    #[error("could not build the notification dispatcher")]
    Dispatcher(#[from] uptimefish_notify::BuildError),
}

/// Opens the database, which runs any pending migrations, and closes it.
/// Migrates even with `[database] migrate = false`: that setting keeps the
/// server from migrating as it starts, and this command is how an operator
/// migrates on purpose, against the primary.
pub async fn migrate(config: &Config) -> Result<(), CommandError> {
    let database = Database::open(&config.database, true)
        .await
        .map_err(CommandError::Database)?;
    database.close().await;
    tracing::info!(database = %config.database, "database migrated");
    Ok(())
}

/// Creates a user in the default account. The password comes from the file
/// named by `UPTIMEFISH_PASSWORD_FILE`, `UPTIMEFISH_PASSWORD`, or a
/// prompt without echo on a terminal.
pub async fn create_user(config: &Config, email: &str, role: Role) -> Result<User, CommandError> {
    let email = validate_email(email)?;
    let password = read_password()?;
    validate_password(&password).map_err(|e| CommandError::Invalid(e.message().to_owned()))?;

    let database = Database::open(&config.database, config.migrate)
        .await
        .map_err(CommandError::Database)?;
    let result = async {
        let storage = database.storage();
        let now = SystemClock.now();
        let account = storage
            .ensure_default_account(now)
            .await
            .map_err(CommandError::Storage)?;
        let password_hash = hash_password(password)
            .await
            .map_err(|e| CommandError::Invalid(e.message().to_owned()))?;
        let user = NewUser {
            email,
            password_hash,
            role,
        };
        storage
            .create_user(account.id, &user, now)
            .await
            .map_err(|error| match error {
                StorageError::Conflict(ConflictKind::Email) => CommandError::EmailTaken,
                other => CommandError::Storage(other),
            })
    }
    .await;
    database.close().await;
    result
}

/// Validates the config and builds the checker and dispatcher, which checks
/// the SMTP and DNS settings too. Returns the effective config as TOML, with
/// secrets replaced.
pub fn check_config(config: &Config) -> Result<String, CommandError> {
    Checker::new(config.checker_config())?;
    Dispatcher::new(
        config.checks.network.clone(),
        NOTIFICATION_TIMEOUT,
        config.smtp.as_ref(),
    )?;
    Ok(config.to_redacted_toml())
}

fn validate_email(email: &str) -> Result<String, CommandError> {
    let email = email.trim();
    let valid = email.len() <= MAX_EMAIL_BYTES
        && !email.chars().any(|c| c.is_whitespace() || c.is_control())
        && email
            .split_once('@')
            .is_some_and(|(local, domain)| !local.is_empty() && !domain.is_empty());
    if !valid {
        return Err(CommandError::Invalid("not a valid email address".into()));
    }
    Ok(email.to_owned())
}

fn read_password() -> Result<String, CommandError> {
    if let Some(path) = std::env::var_os(PASSWORD_FILE_VAR) {
        let password = std::fs::read_to_string(&path).map_err(CommandError::Prompt)?;
        return Ok(strip_newline(password));
    }
    if let Some(password) = std::env::var_os(PASSWORD_VAR) {
        return password
            .into_string()
            .map_err(|_| CommandError::Invalid(format!("{PASSWORD_VAR} is not valid UTF-8")));
    }
    if !std::io::stdin().is_terminal() {
        return Err(CommandError::Invalid(format!(
            "set {PASSWORD_VAR} or {PASSWORD_FILE_VAR}, or run on a terminal to be asked for the password"
        )));
    }
    let first = rpassword::prompt_password("Password: ").map_err(CommandError::Prompt)?;
    let second =
        rpassword::prompt_password("Repeat the password: ").map_err(CommandError::Prompt)?;
    if first != second {
        return Err(CommandError::Invalid("the passwords do not match".into()));
    }
    Ok(first)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emails_need_a_local_part_and_a_domain() {
        assert_eq!(validate_email(" a@b.c ").unwrap(), "a@b.c");
        for bad in [
            "",
            "a",
            "@b",
            "a@",
            "a b@c.d",
            &format!("{}@b.c", "a".repeat(260)),
        ] {
            assert!(validate_email(bad).is_err(), "{bad}");
        }
    }
}
