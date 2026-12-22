//! The state every handler receives.

use axum::extract::FromRef;
use uptimefish_api::ApiState;

use crate::page_cache::PageCache;

/// What the dashboard needs: the API's state, whose storage, configuration,
/// clock, dispatcher and engine connection it shares. Cheap to clone.
#[derive(Debug, Clone)]
pub struct WebState {
    api: ApiState,
    pages: PageCache,
}

impl WebState {
    /// Wraps the API's state. Pass a clone of the one given to
    /// [`uptimefish_api::router`], so sessions, rate limits and the
    /// engine connection are shared.
    pub fn new(api: ApiState) -> Self {
        Self {
            api,
            pages: PageCache::default(),
        }
    }

    pub fn api(&self) -> &ApiState {
        &self.api
    }

    pub(crate) fn pages(&self) -> &PageCache {
        &self.pages
    }
}

/// Lets the API's extractors, such as
/// [`CurrentUser`](uptimefish_api::auth::CurrentUser), run on web routes.
impl FromRef<WebState> for ApiState {
    fn from_ref(state: &WebState) -> Self {
        state.api.clone()
    }
}
