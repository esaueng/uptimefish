//! The router and its handlers, one module per resource.

pub(crate) mod agent;
pub(crate) mod agents;
pub(crate) mod auth;
pub(crate) mod channels;
pub(crate) mod checks;
pub(crate) mod dashboard;
pub(crate) mod groups;
mod incidents;
pub(crate) mod maintenance;
pub(crate) mod monitors;
mod networks;
pub(crate) mod pages;
mod ping;
pub(crate) mod public;
pub(crate) mod results;
pub(crate) mod theme;
pub(crate) mod tokens;
pub(crate) mod transfer;
pub(crate) mod users;

use axum::Router;
use axum::error_handling::HandleErrorLayer;
use axum::extract::DefaultBodyLimit;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use serde::{Deserialize, Serialize};
use tower::timeout::TimeoutLayer;
use tower::{BoxError, ServiceBuilder};
use uptimefish_storage::Page;

use crate::auth::csrf_layer;
use crate::error::ApiError;
use crate::state::ApiState;

/// Most items one page of a list may hold.
const MAX_PAGE: u32 = 1000;
/// Items per page when the request does not say.
const DEFAULT_PAGE: u32 = 100;

/// The API's routes: the JSON API under `/api/v1`, `/ping/{token}` and
/// `/healthz`. Merge it into the server's router; the web dashboard's
/// routes can share the same state.
///
/// The server must serve it with
/// `into_make_service_with_connect_info::<SocketAddr>()`, unless
/// [`ApiConfig::client_ip_header`](crate::ApiConfig::client_ip_header) is set,
/// so rate limits can tell clients apart.
pub fn router(state: ApiState) -> Router {
    let config = state.config();
    let api = Router::new()
        .route("/setup", get(auth::setup_status).post(auth::setup))
        .route("/signup", post(auth::signup))
        .route("/auth/login", post(auth::login))
        .route("/auth/logout", post(auth::logout))
        .route("/me", get(users::me))
        .route("/me/password", post(users::change_password))
        .route("/users", get(users::list).post(users::create))
        .route(
            "/users/{id}",
            get(users::get).patch(users::update).delete(users::delete),
        )
        .route("/networks", get(networks::show))
        .route("/agents", get(agents::list).post(agents::create))
        .route("/agents/{id}", get(agents::get).delete(agents::delete))
        .route(
            "/agents/{id}/tokens",
            get(agents::tokens).post(agents::create_token),
        )
        .route(
            "/agents/{id}/tokens/{token}",
            axum::routing::delete(agents::revoke_token),
        )
        .route("/tokens", get(tokens::list).post(tokens::create))
        .route("/tokens/{id}", axum::routing::delete(tokens::delete))
        .route("/monitors", get(monitors::list).post(monitors::create))
        .route("/monitors/bulk", post(dashboard::bulk))
        .route("/dashboard", get(dashboard::dashboard))
        .route("/search", get(dashboard::search))
        .route(
            "/groups",
            get(groups::list_groups).post(groups::create_group),
        )
        .route("/groups/order", put(groups::reorder_groups))
        .route(
            "/groups/{id}",
            axum::routing::patch(groups::rename_group).delete(groups::delete_group),
        )
        .route("/tags", get(groups::list_tags).post(groups::create_tag))
        .route(
            "/tags/{id}",
            axum::routing::patch(groups::rename_tag).delete(groups::delete_tag),
        )
        .route("/monitors/{id}/tags", put(groups::set_monitor_tags))
        .route(
            "/monitors/{id}",
            get(monitors::get)
                .put(monitors::update)
                .delete(monitors::delete),
        )
        .route("/monitors/{id}/pause", post(monitors::pause))
        .route("/monitors/{id}/resume", post(monitors::resume))
        .route("/monitors/{id}/check", post(checks::check))
        .route(
            "/monitors/{id}/ping-token",
            post(monitors::regenerate_ping_token),
        )
        .route(
            "/monitors/{id}/channels",
            get(channels::for_monitor).put(channels::set_for_monitor),
        )
        .route(
            "/monitors/{id}/channels/{channel}",
            put(channels::link).delete(channels::unlink),
        )
        .route("/monitors/{id}/results", get(results::list))
        .route("/monitors/{id}/series", get(results::series))
        .route("/monitors/{id}/uptime", get(results::uptime))
        .route("/monitors/{id}/daily", get(results::daily))
        .route("/monitors/{id}/incidents", get(incidents::for_monitor))
        .route("/incidents", get(incidents::list))
        .route("/incidents/{id}", get(incidents::get))
        .route(
            "/incidents/{id}/notes",
            get(incidents::notes).post(incidents::add_note),
        )
        .route("/channels", get(channels::list).post(channels::create))
        .route(
            "/channels/{id}",
            get(channels::get)
                .patch(channels::update)
                .delete(channels::delete),
        )
        .route("/channels/{id}/test", post(channels::test))
        .route(
            "/theme",
            get(theme::get).put(theme::put).delete(theme::delete),
        )
        .route("/theme/validate", post(theme::validate))
        .route("/theme/schema", get(theme::schema))
        .route("/theme/fish", get(theme::fish))
        .route("/theme/guide", get(theme::guide))
        .route("/export", get(transfer::export_handler))
        .route(
            "/import",
            post(transfer::import_handler).layer(DefaultBodyLimit::max(transfer::MAX_IMPORT_BYTES)),
        )
        .route("/status-pages", get(pages::list).post(pages::create))
        .route(
            "/status-pages/{id}",
            get(pages::get).put(pages::update).delete(pages::delete),
        )
        .route("/status-pages/{id}/subscribers", get(pages::subscribers))
        .route(
            "/maintenance",
            get(maintenance::list).post(maintenance::create),
        )
        .route(
            "/maintenance/{id}",
            get(maintenance::get)
                .put(maintenance::update)
                .delete(maintenance::delete),
        )
        .route("/maintenance/{id}/end", post(maintenance::end))
        .route(
            "/status-pages/{id}/subscribers/{subscriber}",
            axum::routing::delete(pages::remove_subscriber),
        )
        .fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed)
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            csrf_layer,
        ))
        .layer(axum::middleware::map_response(no_store))
        .layer(DefaultBodyLimit::max(config.max_body_bytes));

    // Unauthenticated and sessionless, so outside the CSRF check.
    let open = Router::new()
        .route("/status-pages/{slug}", get(public::page))
        .route(
            "/status-pages/{slug}/subscribe",
            post(public::subscribe_handler),
        )
        .route("/subscriptions/confirm", post(public::confirm_handler))
        .route(
            "/subscriptions/unsubscribe",
            post(public::unsubscribe_handler),
        )
        .route(
            "/subscriptions/unsubscribe/{token}",
            post(public::one_click_handler),
        )
        .fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed)
        .layer(axum::middleware::map_response(no_store_unless_set))
        .layer(DefaultBodyLimit::max(config.max_body_bytes));

    // Push agents authenticate with an agent token alone, never a session,
    // so they are outside the CSRF check. The handlers read and cap the
    // body themselves. Every route answers 404 while agents are disabled.
    let agent = Router::new()
        .route("/config", get(agent::config))
        .route("/results", post(agent::results))
        .fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed)
        .layer(axum::middleware::map_response(no_store));

    let public = Router::new()
        .route(
            "/ping/{token}",
            get(ping::ping).post(ping::ping).head(ping::ping),
        )
        .route("/healthz", get(healthz));

    Router::new()
        .nest("/api/v1/public", open)
        .nest("/api/v1/agent", agent)
        .nest("/api/v1", api)
        .merge(public)
        .layer(
            ServiceBuilder::new()
                .layer(HandleErrorLayer::new(timed_out))
                .layer(TimeoutLayer::new(config.request_timeout)),
        )
        .with_state(state)
}

async fn not_found() -> ApiError {
    ApiError::not_found()
}

async fn method_not_allowed() -> ApiError {
    ApiError::new(
        StatusCode::METHOD_NOT_ALLOWED,
        "method_not_allowed",
        "method not allowed",
    )
}

async fn timed_out(error: BoxError) -> ApiError {
    if error.is::<tower::timeout::error::Elapsed>() {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "timeout",
            "the request took too long",
        )
    } else {
        ApiError::log("request failed", error)
    }
}

async fn healthz() -> impl IntoResponse {
    axum::Json(serde_json::json!({ "status": "ok" }))
}

/// API responses are per-user and must not be cached.
async fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// Public responses are `no-store` unless the handler chose a policy.
async fn no_store_unless_set(mut response: Response) -> Response {
    response
        .headers_mut()
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    response
}

/// `?limit=&offset=` for lists that grow without bound.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Paging {
    limit: Option<u32>,
    offset: Option<u64>,
}

impl Paging {
    fn page(self) -> Result<Page, ApiError> {
        let limit = self.limit.unwrap_or(DEFAULT_PAGE);
        if limit == 0 || limit > MAX_PAGE {
            return Err(ApiError::invalid("limit must be between 1 and 1000"));
        }
        Ok(Page::new(limit, self.offset.unwrap_or(0)))
    }
}

/// A list response: `{"items": [...]}`, with paging for paged lists.
#[derive(Debug, Serialize)]
struct List<T> {
    items: Vec<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    limit: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    offset: Option<u64>,
}

impl<T> List<T> {
    fn all(items: Vec<T>) -> axum::Json<Self> {
        axum::Json(Self {
            items,
            limit: None,
            offset: None,
        })
    }

    fn paged(items: Vec<T>, page: Page) -> axum::Json<Self> {
        axum::Json(Self {
            items,
            limit: Some(page.limit),
            offset: Some(page.offset),
        })
    }
}
