//! Who is making a request, and what they may do.

use std::marker::PhantomData;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::ops::Deref;
use std::time::Duration;

use axum::extract::{ConnectInfo, FromRef, FromRequestParts, OptionalFromRequestParts};
use axum::http::request::Parts;
use axum::http::{Extensions, HeaderMap, StatusCode, header};
use uptimefish_core::agent::AGENT_TOKEN_PREFIX;
use uptimefish_storage::{AccountId, ApiTokenId, Role, SessionId, TokenHash, User};

use super::session::{expiry, session_token};
use super::token::MAX_TOKEN_BYTES;
use crate::config::ApiConfig;
use crate::error::ApiError;
use crate::state::ApiState;

/// Sessions and tokens are written back at most this often, so reads stay
/// reads.
const TOUCH_EVERY: Duration = Duration::from_secs(60);
/// The most a session's write may wait. An open dashboard polls all day, and
/// moving a deadline days away by a minute is not worth a write each time.
const MAX_SESSION_TOUCH: Duration = Duration::from_secs(600);

/// How often a used session is written back: a sixtieth of the idle limit,
/// which is how much earlier than that limit it may then end.
fn session_touch_every(idle: Duration) -> Duration {
    (idle / 60).clamp(TOUCH_EVERY, MAX_SESSION_TOUCH)
}

/// The authenticated user of a request.
///
/// Extracting it reads `Authorization: Bearer` if that header is present,
/// and the session cookie otherwise. It fails with 401 when neither is valid,
/// and with 403 when a read-only token is used for anything but GET or HEAD.
/// Extracting it twice in one request authenticates once.
#[derive(Debug, Clone)]
pub struct CurrentUser {
    pub user: User,
    pub method: AuthMethod,
}

/// How a request was authenticated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthMethod {
    Session(SessionId),
    Token { id: ApiTokenId, read_only: bool },
}

impl CurrentUser {
    pub fn account(&self) -> AccountId {
        self.user.account
    }

    pub fn role(&self) -> Role {
        self.user.role
    }

    /// 403 unless the user's role is at least `min`.
    pub fn require(&self, min: Role) -> Result<(), ApiError> {
        if role_rank(self.user.role) >= role_rank(min) {
            Ok(())
        } else {
            Err(ApiError::forbidden(match min {
                Role::Owner => "only an owner can do this",
                Role::Admin | Role::Viewer => "your role can only view",
            }))
        }
    }

    /// Whether the request came with a session cookie.
    pub fn is_session(&self) -> bool {
        matches!(self.method, AuthMethod::Session(_))
    }
}

/// Orders roles: viewer, then admin, then owner.
pub(crate) fn role_rank(role: Role) -> u8 {
    match role {
        Role::Viewer => 0,
        Role::Admin => 1,
        Role::Owner => 2,
    }
}

/// Marks a request as background traffic, such as a page's poll, in its
/// extensions (add it with `axum::Extension(BackgroundRequest)` as a route
/// layer). It authenticates as usual but is not the person's activity, so
/// it never extends a session's idle expiry: a tab left open still signs
/// out at the idle deadline.
#[derive(Debug, Clone, Copy)]
pub struct BackgroundRequest;

/// The outcome of authenticating, cached in the request's extensions.
#[derive(Clone)]
struct Authenticated(Option<CurrentUser>);

impl<S> FromRequestParts<S> for CurrentUser
where
    ApiState: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let user = <Self as OptionalFromRequestParts<S>>::from_request_parts(parts, state)
            .await?
            .ok_or_else(ApiError::unauthorized)?;
        if let AuthMethod::Token {
            read_only: true, ..
        } = user.method
            && !matches!(parts.method.as_str(), "GET" | "HEAD")
        {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "read_only_token",
                "this API token can only read",
            ));
        }
        Ok(user)
    }
}

/// `Option<CurrentUser>`: `None` when the request has no valid credentials.
/// Storage failures are still errors.
impl<S> OptionalFromRequestParts<S> for CurrentUser
where
    ApiState: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &S,
    ) -> Result<Option<Self>, Self::Rejection> {
        if let Some(Authenticated(cached)) = parts.extensions.get::<Authenticated>() {
            return Ok(cached.clone());
        }
        let state = ApiState::from_ref(state);
        let activity = parts.extensions.get::<BackgroundRequest>().is_none();
        let user = authenticate(&state, &parts.headers, activity).await?;
        parts.extensions.insert(Authenticated(user.clone()));
        Ok(user)
    }
}

/// `activity`: whether a session this authenticates is touched, sliding its
/// idle expiry (see [`BackgroundRequest`]).
async fn authenticate(
    state: &ApiState,
    headers: &HeaderMap,
    activity: bool,
) -> Result<Option<CurrentUser>, ApiError> {
    if headers.contains_key(header::AUTHORIZATION) {
        // A request that offers a token is judged by it alone. An agent's
        // token authenticates its agent on the agent endpoints only, never
        // a user.
        let Some(token) = bearer_token(headers).filter(|t| !t.starts_with(AGENT_TOKEN_PREFIX))
        else {
            return Ok(None);
        };
        return by_token(state, token).await;
    }
    match session_token(state.config(), headers) {
        Some(token) if token.len() <= MAX_TOKEN_BYTES => by_session(state, token, activity).await,
        _ => Ok(None),
    }
}

/// The token in an `Authorization: Bearer` header, if it is one this API
/// could have issued: not empty and at most [`MAX_TOKEN_BYTES`].
pub(crate) fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()
        .and_then(|value| value.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, token)| token.trim())
        .filter(|token| !token.is_empty() && token.len() <= MAX_TOKEN_BYTES)
}

async fn by_token(state: &ApiState, token: &str) -> Result<Option<CurrentUser>, ApiError> {
    let now = state.now();
    let Some((api_token, user)) = state
        .storage()
        .api_token_by_hash(&TokenHash::of(token), now)
        .await?
    else {
        return Ok(None);
    };
    let stale = api_token
        .last_used_at
        .and_then(|used| now.duration_since(used))
        .is_none_or(|since| since >= TOUCH_EVERY);
    if stale {
        state.storage().touch_api_token(api_token.id, now).await?;
    }
    Ok(Some(CurrentUser {
        user,
        method: AuthMethod::Token {
            id: api_token.id,
            read_only: api_token.read_only,
        },
    }))
}

async fn by_session(
    state: &ApiState,
    token: &str,
    activity: bool,
) -> Result<Option<CurrentUser>, ApiError> {
    let now = state.now();
    let config = state.config();
    let hash = TokenHash::of(token);
    let Some((session, user)) = state.storage().session(&hash, now).await? else {
        return Ok(None);
    };
    let deadline = session.created_at.saturating_add(config.session_absolute);
    if now >= deadline {
        state.storage().delete_session(&hash).await?;
        return Ok(None);
    }
    let stale = now
        .duration_since(session.last_seen_at)
        .is_none_or(|since| since >= session_touch_every(config.session_idle));
    if activity && stale {
        state
            .storage()
            .touch_session(session.id, now, expiry(config, session.created_at, now))
            .await?;
    }
    Ok(Some(CurrentUser {
        user,
        method: AuthMethod::Session(session.id),
    }))
}

/// A role an endpoint requires, for [`RequireRole`].
pub trait MinimumRole: Send + Sync + 'static {
    const ROLE: Role;
}

/// Any signed-in user.
#[derive(Debug)]
pub struct Viewer;
/// Owners and admins: anyone who may change data.
#[derive(Debug)]
pub struct Admin;
/// Owners only.
#[derive(Debug)]
pub struct Owner;

impl MinimumRole for Viewer {
    const ROLE: Role = Role::Viewer;
}
impl MinimumRole for Admin {
    const ROLE: Role = Role::Admin;
}
impl MinimumRole for Owner {
    const ROLE: Role = Role::Owner;
}

/// A [`CurrentUser`] whose role is at least `R`'s; otherwise 403. Derefs to
/// the user.
#[derive(Debug)]
pub struct RequireRole<R>(pub CurrentUser, PhantomData<R>);

impl<R> Deref for RequireRole<R> {
    type Target = CurrentUser;

    fn deref(&self) -> &CurrentUser {
        &self.0
    }
}

impl<S, R> FromRequestParts<S> for RequireRole<R>
where
    ApiState: FromRef<S>,
    S: Send + Sync,
    R: MinimumRole,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let user = <CurrentUser as FromRequestParts<S>>::from_request_parts(parts, state).await?;
        user.require(R::ROLE)?;
        Ok(Self(user, PhantomData))
    }
}

/// The client's IP address for rate limiting: from the configured proxy
/// header, else the connection, else unspecified (so all such clients share
/// one bucket).
pub fn client_ip(config: &ApiConfig, headers: &HeaderMap, extensions: &Extensions) -> IpAddr {
    if let Some(name) = &config.client_ip_header {
        let forwarded = headers
            .get_all(name)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .next_back()
            .and_then(|last| last.trim().parse().ok());
        if let Some(ip) = forwarded {
            return ip;
        }
    }
    extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED), |info| info.0.ip())
}

#[cfg(test)]
mod tests {
    use axum::http::{HeaderName, HeaderValue};
    use url::Url;

    use super::*;

    #[test]
    fn sessions_are_touched_in_step_with_their_idle_limit() {
        let every = |secs| session_touch_every(Duration::from_secs(secs)).as_secs();
        assert_eq!(every(600), 60, "never more often than tokens");
        assert_eq!(every(2 * 3600), 120);
        assert_eq!(every(7 * 24 * 3600), 600);
    }

    #[test]
    fn roles_are_ordered() {
        assert!(role_rank(Role::Owner) > role_rank(Role::Admin));
        assert!(role_rank(Role::Admin) > role_rank(Role::Viewer));
    }

    #[test]
    fn client_ip_sources() {
        let mut config = ApiConfig::new(Url::parse("https://uptime.example").unwrap());
        let mut headers = HeaderMap::new();
        headers.append(
            "x-forwarded-for",
            HeaderValue::from_static("1.1.1.1, 2.2.2.2"),
        );
        headers.append("x-forwarded-for", HeaderValue::from_static("3.3.3.3"));
        let mut extensions = Extensions::new();
        assert_eq!(
            client_ip(&config, &headers, &extensions),
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        );
        extensions.insert(ConnectInfo(SocketAddr::from(([9, 9, 9, 9], 1234))));
        assert_eq!(
            client_ip(&config, &headers, &extensions).to_string(),
            "9.9.9.9"
        );
        config.client_ip_header = Some(HeaderName::from_static("x-forwarded-for"));
        assert_eq!(
            client_ip(&config, &headers, &extensions).to_string(),
            "3.3.3.3"
        );
    }
}
