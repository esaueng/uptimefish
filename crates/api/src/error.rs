//! The one error shape every API response uses.

use std::borrow::Cow;
use std::fmt;
use std::time::Duration;

use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::json;
use uptimefish_core::{LimitError, ValidationError};
use uptimefish_storage::{ConflictKind, StorageError};

/// An error response: `{"error":{"code":"...","message":"..."}}` with a
/// matching status. Codes are stable and machine-readable; messages are for
/// people and never contain secrets or internal details.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiError {
    status: StatusCode,
    code: Cow<'static, str>,
    message: Cow<'static, str>,
    retry_after: Option<Duration>,
}

impl ApiError {
    pub fn new(
        status: StatusCode,
        code: impl Into<Cow<'static, str>>,
        message: impl Into<Cow<'static, str>>,
    ) -> Self {
        Self {
            status,
            code: code.into(),
            message: message.into(),
            retry_after: None,
        }
    }

    /// 404. Also used for other accounts' objects, so they cannot be probed.
    pub fn not_found() -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", "not found")
    }

    /// 401: no valid credentials.
    pub fn unauthorized() -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "authentication required",
        )
    }

    /// 403: authenticated, but not allowed.
    pub fn forbidden(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(StatusCode::FORBIDDEN, "forbidden", message)
    }

    /// 400: the request could not be read.
    pub fn bad_request(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "bad_request", message)
    }

    /// 422: the request was read but its content is not acceptable.
    pub fn invalid(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, "invalid", message)
    }

    /// 409.
    pub fn conflict(
        code: impl Into<Cow<'static, str>>,
        message: impl Into<Cow<'static, str>>,
    ) -> Self {
        Self::new(StatusCode::CONFLICT, code, message)
    }

    /// 429 with a `Retry-After` header.
    pub fn rate_limited(retry_after: Duration) -> Self {
        Self::new(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "too many requests, try again later",
        )
        .with_retry_after(retry_after)
    }

    /// 500 with a generic message. Log the cause before returning this.
    pub fn internal() -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "internal error",
        )
    }

    /// Adds a `Retry-After` header, rounded up to whole seconds.
    pub fn with_retry_after(mut self, after: Duration) -> Self {
        self.retry_after = Some(after);
        self
    }

    pub fn status(&self) -> StatusCode {
        self.status
    }

    pub fn code(&self) -> &str {
        &self.code
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    /// Logs `error` and returns a generic 500.
    pub(crate) fn log(what: &str, error: impl fmt::Display) -> Self {
        tracing::error!(%error, "{what}");
        Self::internal()
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {}: {}",
            self.status.as_u16(),
            self.code,
            self.message
        )
    }
}

impl std::error::Error for ApiError {}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = Json(json!({
            "error": { "code": self.code, "message": self.message }
        }));
        let mut response = (self.status, body).into_response();
        if let Some(after) = self.retry_after {
            let secs = after.as_secs() + u64::from(after.subsec_nanos() > 0);
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(secs.max(1)));
        }
        response
    }
}

impl From<StorageError> for ApiError {
    fn from(error: StorageError) -> Self {
        match error {
            StorageError::NotFound => Self::not_found(),
            StorageError::Conflict(ConflictKind::LastOwner) => Self::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "last_owner",
                ConflictKind::LastOwner.to_string(),
            ),
            StorageError::Conflict(kind) => {
                let code = match kind {
                    ConflictKind::Email => "email_taken",
                    ConflictKind::Slug => "slug_taken",
                    ConflictKind::Hostname => "hostname_taken",
                    ConflictKind::Name => "name_taken",
                    ConflictKind::InUse => "in_use",
                    ConflictKind::TooManyTokens => "too_many_tokens",
                    _ => "conflict",
                };
                Self::conflict(code, kind.to_string())
            }
            StorageError::Invalid(message) => Self::invalid(message),
            StorageError::Backend(_) => Self::log("storage error", error),
        }
    }
}

impl From<ValidationError> for ApiError {
    fn from(error: ValidationError) -> Self {
        Self::invalid(error.to_string())
    }
}

impl From<LimitError> for ApiError {
    fn from(error: LimitError) -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "limit_reached",
            error.to_string(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_errors_map_to_statuses() {
        let status = |e: StorageError| ApiError::from(e).status();
        assert_eq!(status(StorageError::NotFound), StatusCode::NOT_FOUND);
        assert_eq!(
            status(StorageError::Conflict(ConflictKind::Slug)),
            StatusCode::CONFLICT
        );
        assert_eq!(
            status(StorageError::Invalid("bad")),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        let backend = ApiError::from(StorageError::Backend("secret detail".into()));
        assert_eq!(backend.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(backend.message(), "internal error");
    }

    #[test]
    fn retry_after_rounds_up() {
        let response = ApiError::rate_limited(Duration::from_millis(1_500)).into_response();
        assert_eq!(response.headers()[header::RETRY_AFTER], "2");
    }
}
