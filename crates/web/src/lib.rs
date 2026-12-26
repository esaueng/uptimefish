//! Server-rendered dashboard and public status pages: axum handlers and
//! Askama templates.
//!
//! [`router`] serves everything a browser sees: first-run setup, login, the
//! dashboard and its management pages for signed-in users, public status
//! pages, and the static assets they load. It shares the API's state, so the
//! server merges it with [`uptimefish_api::router`] over one
//! [`ApiState`](uptimefish_api::ApiState):
//!
//! ```ignore
//! let app = uptimefish_api::router(api_state.clone())
//!     .merge(uptimefish_web::router(WebState::new(api_state)));
//! ```
//!
//! # Rendering
//!
//! Pages are HTML rendered on the server by Askama templates in
//! `templates/`, which are compiled into the binary and type-checked against
//! the view structs here. Askama escapes every value for HTML; `|safe` is
//! never applied to data. Interactivity comes from vendored htmx: forms
//! submit through it, the dashboard polls a fragment, and monitor and
//! channel forms swap in the fields for the chosen type. A few small ES
//! modules in `assets/js/` add the rest (theme toggle, menus, the Ctrl-K
//! palette, collapsible groups, bulk selection, relative times), and
//! response-time charts are drawn by vendored uPlot from a JSON endpoint.
//! There is no JavaScript build step: `assets/` is embedded with
//! `include_bytes!` and served under a content-hashed path, see [`assets`].
//!
//! Pages are dark by default and light when the system prefers it. The
//! theme toggle stores a choice in the `uf_theme` cookie: signed-in pages
//! are rendered with it, and public status pages, which may be cached,
//! apply it before painting with `theme-init.js`. Collapsed dashboard groups
//! are kept in the `uf_collapsed` cookie the same way.
//!
//! An account's theme pack (`PUT /api/v1/theme`) is compiled into a
//! stylesheet served at `/theme/{account}/{hash}.css` and linked after
//! `app.css` on signed-in pages, and on status pages that opt in.
//!
//! # Security
//!
//! - **Sign-in** reuses the API's session cookie, login rate limits and
//!   password rules ([`uptimefish_api::auth`]). Pages accept a session
//!   only, never an API token, and send signed-out visitors to the login
//!   page.
//! - **Writes** go through [`uptimefish_api::actions`], the same functions
//!   the JSON API's endpoints call, so validation, limits, roles and engine
//!   notifications are identical. Viewers get pages without edit controls,
//!   and their writes are refused by the server.
//! - **CSRF**: every POST must pass the API's
//!   [`check_csrf`](uptimefish_api::auth::check_csrf). Forms are submitted
//!   by htmx, which sends `HX-Request: true`, a header no cross-site form can
//!   send, and the request's origin must be this site. The visitor routes
//!   for status-page email subscriptions (the sign-up form and the
//!   confirmation and unsubscribe links) use no session and are exempt,
//!   like the API's public routes; a link's signed token is its own
//!   credential, and opening a link only shows a button that posts.
//! - **Headers**: every response carries a strict Content Security Policy
//!   with no inline scripts or styles, `X-Content-Type-Options: nosniff` and
//!   `Referrer-Policy: same-origin`, and signed-in pages are `no-store`. See
//!   [`CONTENT_SECURITY_POLICY`].
//!
//! # Status pages
//!
//! A published status page is public at `/status/{slug}`, and at `/` when
//! the request's `Host` is the page's custom hostname. It shows the page's
//! listed monitors by display name only, never their targets or settings,
//! in the page's sections, with 24 hourly or 90 daily uptime bars, current
//! and scheduled maintenance for listed monitors, and recent incidents. It
//! may be cached for 30 seconds, and the server itself builds it at most
//! every 5 seconds, however many visitors it has. When the page allows it
//! and email is set up, visitors can subscribe by email. Unpublished pages
//! answer 404.

pub mod assets;
mod auth;
mod checks;
pub mod demo;
mod error;
mod format;
mod forms;
mod gzip;
mod layout;
mod notice;
mod own_themes;
mod page_cache;
mod pages;
mod security;
mod state;
mod strip;
mod theme;
mod theme_pack;

pub use security::CONTENT_SECURITY_POLICY;
pub use state::WebState;

/// The route public status pages are served on, as axum's `MatchedPath`
/// reports it. At a custom hostname they are served on `/`.
pub const STATUS_PAGE_ROUTE: &str = "/status/{slug}";

use axum::Router;
use axum::routing::{get, post};

/// The dashboard, status pages and assets. Merge it with the API's router;
/// see the crate docs.
pub fn router(state: WebState) -> Router {
    use pages::{
        account, agents, appearance, auth as login, channels, dashboard, incidents, monitors,
        public, theme_editor,
    };
    use pages::{
        maintenance, networks, shell, status_pages, subscriptions, tokens, transfer, users,
    };

    Router::new()
        .route("/", get(dashboard::home))
        .route("/fragments/monitors", get(dashboard::rows))
        .route("/fragments/monitors/{id}", get(dashboard::row_details))
        .route("/fragments/notifications", get(shell::notifications))
        // A background poll: it must not keep an idle session signed in.
        .route(
            "/fragments/mood",
            get(shell::mood).layer(axum::Extension(uptimefish_api::auth::BackgroundRequest)),
        )
        .route("/fragments/search", get(shell::search))
        .route("/settings", get(shell::settings))
        .route(
            appearance::ROUTE,
            get(appearance::show).post(appearance::choose),
        )
        .route("/settings/networks", get(networks::show))
        .route(
            "/settings/networks/twingate",
            get(networks::twingate_panel)
                .layer(axum::Extension(uptimefish_api::auth::BackgroundRequest)),
        )
        .route(
            "/settings/networks/twingate/key",
            post(networks::upload_key),
        )
        .route(
            "/settings/networks/twingate/key/remove",
            get(networks::confirm_remove_key).post(networks::remove_key),
        )
        .route(
            "/settings/networks/panel",
            get(networks::panel).layer(axum::Extension(uptimefish_api::auth::BackgroundRequest)),
        )
        .route("/settings/agents", get(agents::list).post(agents::create))
        .route("/settings/agents/{id}", get(agents::show))
        .route("/settings/agents/{id}/tokens", post(agents::create_token))
        .route(
            "/settings/agents/{id}/tokens/{token}/revoke",
            get(agents::confirm_revoke).post(agents::revoke),
        )
        .route(
            "/settings/agents/{id}/delete",
            get(agents::confirm_delete).post(agents::delete),
        )
        .route("/settings/transfer", get(transfer::show))
        .route("/settings/transfer/export", get(transfer::export_download))
        .route(
            "/settings/transfer/import",
            post(transfer::import_submit).layer(axum::extract::DefaultBodyLimit::max(
                transfer::MAX_MULTIPART_BYTES,
            )),
        )
        .route("/monitors/bulk", post(dashboard::bulk))
        .route("/setup", get(login::setup_form).post(login::setup))
        .route("/login", get(login::login_form).post(login::login))
        .route("/inbox", get(demo::inbox_page))
        .route("/logout", post(login::logout))
        .route("/account", get(account::show))
        .route("/account/password", post(account::change_password))
        .route(
            appearance::RESET_ROUTE,
            get(appearance::confirm_reset).post(appearance::reset),
        )
        .route(
            appearance::DELETE_ROUTE,
            get(appearance::confirm_delete).post(appearance::delete),
        )
        .route(
            theme_editor::ROUTE,
            get(theme_editor::show).post(theme_editor::save),
        )
        .route(theme_editor::PREVIEW_ROUTE, get(theme_editor::preview_css))
        .route(theme_editor::MOODS_ROUTE, get(theme_editor::moods))
        .route(theme_editor::CHECK_ROUTE, get(theme_editor::check))
        .route(theme_editor::IMPORT_ROUTE, post(theme_editor::import))
        .route("/monitors/new", get(monitors::new_form))
        .route("/monitors", post(monitors::create))
        .route("/monitors/check-fields", get(monitors::check_fields))
        .route("/monitors/{id}", get(monitors::show).post(monitors::update))
        // The same page, for its own refresh, which must not keep an idle
        // session signed in.
        .route(
            "/monitors/{id}/live",
            get(monitors::live).layer(axum::Extension(uptimefish_api::auth::BackgroundRequest)),
        )
        .route("/monitors/{id}/edit", get(monitors::edit_form))
        .route("/monitors/{id}/series.json", get(monitors::series))
        .route("/monitors/{id}/check", post(monitors::check))
        .route("/monitors/{id}/pause", post(monitors::pause))
        .route("/monitors/{id}/resume", post(monitors::resume))
        .route(
            "/monitors/{id}/delete",
            get(monitors::confirm_delete).post(monitors::delete),
        )
        .route("/monitors/{id}/ping-token", post(monitors::new_ping_token))
        .route("/monitors/{id}/channels", post(monitors::set_channels))
        .route("/incidents", get(incidents::list))
        .route("/incidents/{id}", get(incidents::show))
        // The same pages, polled while something is ongoing, so they must
        // not keep an idle session signed in.
        .route(
            "/incidents/live",
            get(incidents::list).layer(axum::Extension(uptimefish_api::auth::BackgroundRequest)),
        )
        .route(
            "/incidents/{id}/live",
            get(incidents::live).layer(axum::Extension(uptimefish_api::auth::BackgroundRequest)),
        )
        .route("/incidents/{id}/notes", post(incidents::add_note))
        .route("/channels", get(channels::list).post(channels::create))
        .route("/channels/new", get(channels::new_form))
        .route("/channels/fields", get(channels::fields))
        .route("/channels/{id}", post(channels::update))
        .route("/channels/{id}/edit", get(channels::edit_form))
        .route(
            "/channels/{id}/delete",
            get(channels::confirm_delete).post(channels::delete),
        )
        .route("/channels/{id}/test", post(channels::test))
        .route("/channels/{id}/enable", post(channels::enable))
        .route("/channels/{id}/disable", post(channels::disable))
        .route(
            "/status-pages",
            get(status_pages::list).post(status_pages::create),
        )
        .route("/status-pages/new", get(status_pages::new_form))
        .route("/status-pages/{id}", post(status_pages::update))
        .route("/status-pages/{id}/edit", get(status_pages::edit_form))
        .route(
            "/status-pages/{id}/delete",
            get(status_pages::confirm_delete).post(status_pages::delete),
        )
        .route(
            "/maintenance",
            get(maintenance::list).post(maintenance::create),
        )
        .route("/maintenance/new", get(maintenance::new_form))
        .route("/maintenance/{id}", post(maintenance::update))
        .route("/maintenance/{id}/edit", get(maintenance::edit_form))
        .route("/maintenance/{id}/end", post(maintenance::end))
        .route(
            "/maintenance/{id}/delete",
            get(maintenance::confirm_delete).post(maintenance::delete),
        )
        .route("/tokens", get(tokens::list).post(tokens::create))
        .route(
            "/tokens/{id}/delete",
            get(tokens::confirm_delete).post(tokens::delete),
        )
        .route("/users", get(users::list).post(users::create))
        .route("/users/new", get(users::new_form))
        .route("/users/{id}", post(users::update))
        .route("/users/{id}/edit", get(users::edit_form))
        .route(
            "/users/{id}/delete",
            get(users::confirm_delete).post(users::delete),
        )
        .route(STATUS_PAGE_ROUTE, get(public::by_slug))
        .route(
            "/status/{slug}/subscribe",
            post(subscriptions::subscribe_by_slug),
        )
        .route("/subscribe", post(subscriptions::subscribe_by_hostname))
        .route(
            "/subscriptions/confirm/{token}",
            get(subscriptions::confirm_form).post(subscriptions::confirm),
        )
        .route(
            "/subscriptions/unsubscribe/{token}",
            get(subscriptions::unsubscribe_form).post(subscriptions::unsubscribe),
        )
        .route(assets::ROUTE, get(assets::serve))
        .route(
            theme_pack::ROUTE,
            // Loading a page's stylesheet is not activity of its own.
            get(theme_pack::serve).layer(axum::Extension(uptimefish_api::auth::BackgroundRequest)),
        )
        .fallback(error::not_found)
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            security::csrf_layer,
        ))
        .layer(axum::middleware::from_fn(theme::layer))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            layout::features_layer,
        ))
        .layer(axum::middleware::map_response(security::headers))
        .layer(axum::extract::DefaultBodyLimit::max(
            state.api().config().max_body_bytes,
        ))
        .with_state(state)
}
