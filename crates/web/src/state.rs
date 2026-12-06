//! The state every handler receives.

use axum::extract::FromRef;
use uptimeworker_api::ApiState;

/// What the dashboard needs: the API's state, whose storage, configuration,
/// clock, dispatcher and engine connection it shares. Cheap to clone.
#[derive(Debug, Clone)]
pub struct WebState {
    api: ApiState,
}

impl WebState {
    /// Wraps the API's state. Pass a clone of the one given to
    /// [`uptimeworker_api::router`], so sessions, rate limits and the
    /// engine connection are shared.
    pub fn new(api: ApiState) -> Self {
        Self { api }
    }

    pub fn api(&self) -> &ApiState {
        &self.api
    }
}

/// Lets the API's extractors, such as
/// [`CurrentUser`](uptimeworker_api::auth::CurrentUser), run on web routes.
impl FromRef<WebState> for ApiState {
    fn from_ref(state: &WebState) -> Self {
        state.api.clone()
    }
}
