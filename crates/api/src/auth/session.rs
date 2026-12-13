//! Login sessions in cookies.
//!
//! The cookie holds a random token; storage holds its SHA-256, the user and
//! two times: when the session was created and when it expires. Each use
//! moves the expiry to `session_idle` from now, but never past
//! `session_absolute` after creation. Logging in always issues a fresh
//! token and deletes the session the browser presented, if any, so a token
//! planted before login is worthless after it.

use std::net::IpAddr;

use axum::http::{HeaderMap, HeaderValue, header};
use uptimefish_core::Timestamp;
use uptimefish_storage::{StorageError, TokenHash, User};

use super::password::verify_password;
use super::rate_limit::Limiters;
use super::token::random_token;
use crate::config::ApiConfig;
use crate::error::ApiError;
use crate::state::ApiState;

/// The session cookie's name on https. The `__Host-` prefix makes browsers
/// refuse it unless it is `Secure`, has `Path=/` and no `Domain`, so a
/// sibling subdomain cannot set or shadow it.
pub const SECURE_SESSION_COOKIE: &str = "__Host-uw_session";
/// The session cookie's name when the base URL is plain http, where
/// browsers refuse `__Host-` cookies.
pub const PLAIN_SESSION_COOKIE: &str = "uw_session";

/// The session cookie's name for this deployment.
pub fn session_cookie_name(config: &ApiConfig) -> &'static str {
    if config.is_https() {
        SECURE_SESSION_COOKIE
    } else {
        PLAIN_SESSION_COOKIE
    }
}

/// The session token from the request's cookies, if any.
pub(crate) fn session_token<'a>(config: &ApiConfig, headers: &'a HeaderMap) -> Option<&'a str> {
    let name = session_cookie_name(config);
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value.trim_matches('"'))
        .filter(|value| !value.is_empty())
}

/// When a session created at `created` and used at `now` expires.
pub(crate) fn expiry(config: &ApiConfig, created: Timestamp, now: Timestamp) -> Timestamp {
    now.saturating_add(config.session_idle)
        .min(created.saturating_add(config.session_absolute))
}

/// Logs `user` in: deletes the session the request carried, if any, creates
/// a new one and returns the `Set-Cookie` value to send. Fails with 401,
/// leaving no session, if the user's password changed since `user` was read.
pub async fn start_session(
    state: &ApiState,
    user: &User,
    request_headers: &HeaderMap,
) -> Result<HeaderValue, ApiError> {
    let config = state.config();
    if let Some(old) = session_token(config, request_headers) {
        state.storage().delete_session(&TokenHash::of(old)).await?;
    }
    let token = random_token()?;
    let hash = TokenHash::of(&token);
    let now = state.now();
    state
        .storage()
        .create_session(user.id, &hash, now, expiry(config, now, now))
        .await?;
    // A password change that committed after `user` was read has already
    // deleted the user's sessions, but not this one. Re-read after
    // inserting: either the change is visible here, or its deletion runs
    // after the insert and removes the session.
    let unchanged = match state.storage().user(user.account, user.id).await {
        Ok(current) => Ok(current.password_hash == user.password_hash),
        Err(StorageError::NotFound) => Ok(false),
        Err(error) => Err(error),
    };
    if !matches!(unchanged, Ok(true)) {
        state.storage().delete_session(&hash).await?;
        unchanged?;
        return Err(invalid_credentials());
    }
    let max_age = config.session_absolute.as_secs();
    cookie(config, &token, max_age)
}

/// Logs out: deletes the request's session, if any, and returns the
/// `Set-Cookie` value that clears the cookie.
pub async fn end_session(
    state: &ApiState,
    request_headers: &HeaderMap,
) -> Result<HeaderValue, ApiError> {
    if let Some(token) = session_token(state.config(), request_headers) {
        state
            .storage()
            .delete_session(&TokenHash::of(token))
            .await?;
    }
    clear_session_cookie(state.config())
}

/// A `Set-Cookie` value that deletes the session cookie.
pub fn clear_session_cookie(config: &ApiConfig) -> Result<HeaderValue, ApiError> {
    cookie(config, "", 0)
}

fn cookie(config: &ApiConfig, value: &str, max_age: u64) -> Result<HeaderValue, ApiError> {
    let name = session_cookie_name(config);
    let secure = if config.is_https() { "; Secure" } else { "" };
    HeaderValue::from_str(&format!(
        "{name}={value}; Path=/; Max-Age={max_age}; HttpOnly; SameSite=Lax{secure}"
    ))
    .map_err(|error| ApiError::log("invalid session cookie", error))
}

/// Checks an email and password, applying the login rate limits, and
/// returns the user. Every failure is the same 401, whether the email is
/// unknown or the password wrong; too many attempts are 429.
pub async fn verify_login(
    state: &ApiState,
    ip: IpAddr,
    email: &str,
    password: &str,
) -> Result<User, ApiError> {
    let limiters: &Limiters = state.limiters();
    let account_key = email.trim().to_lowercase();
    limiters
        .login_ip
        .take(&ip, state.now())
        .map_err(ApiError::rate_limited)?;
    // Taken before verifying, so concurrent guesses cannot all pass a
    // check made before any of them failed. Success gives it back, so a
    // user who logs in often never locks themselves out, without undoing
    // what concurrent failed guesses took.
    let per_account = state.config().limit_logins_per_account;
    if per_account {
        limiters
            .login_account
            .take(&account_key, state.now())
            .map_err(ApiError::rate_limited)?;
    }

    let user = state.storage().user_by_email(email.trim()).await?;
    let hash = user.as_ref().map(|user| user.password_hash.clone());
    if verify_password(password.to_owned(), hash).await?
        && let Some(user) = user
    {
        if per_account {
            limiters.login_account.refund(&account_key);
        }
        return Ok(user);
    }
    Err(invalid_credentials())
}

fn invalid_credentials() -> ApiError {
    ApiError::new(
        axum::http::StatusCode::UNAUTHORIZED,
        "invalid_credentials",
        "the email or password is incorrect",
    )
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use url::Url;

    use super::*;

    fn config(base: &str) -> ApiConfig {
        ApiConfig::new(Url::parse(base).unwrap())
    }

    #[test]
    fn cookie_names_and_flags() {
        let https = config("https://uptime.example");
        assert_eq!(session_cookie_name(&https), "__Host-uw_session");
        assert_eq!(
            cookie(&https, "abc", 60).unwrap(),
            "__Host-uw_session=abc; Path=/; Max-Age=60; HttpOnly; SameSite=Lax; Secure"
        );
        let http = config("http://localhost:8080");
        assert_eq!(session_cookie_name(&http), "uw_session");
        assert_eq!(
            clear_session_cookie(&http).unwrap(),
            "uw_session=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax"
        );
    }

    #[test]
    fn reads_the_session_cookie() {
        let config = config("https://uptime.example");
        let mut headers = HeaderMap::new();
        headers.append(header::COOKIE, HeaderValue::from_static("a=1; b=2"));
        headers.append(
            header::COOKIE,
            HeaderValue::from_static("uw_session=plain; __Host-uw_session=tok"),
        );
        assert_eq!(session_token(&config, &headers), Some("tok"));
        assert_eq!(session_token(&config, &HeaderMap::new()), None);
    }

    #[test]
    fn expiry_is_capped_by_absolute_lifetime() {
        let mut config = config("https://uptime.example");
        config.session_idle = Duration::from_secs(10);
        config.session_absolute = Duration::from_secs(25);
        let t = Timestamp::from_unix_millis;
        assert_eq!(expiry(&config, t(0), t(0)), t(10_000));
        assert_eq!(expiry(&config, t(0), t(20_000)), t(25_000));
    }
}
