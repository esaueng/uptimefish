//! The VPN meshes checks may use. Only owners see them: a pending login
//! link would let its holder join this server to their own tailnet. The
//! Twingate service key itself is never shown, only its network and id.

use axum::Json;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use serde::Serialize;

use crate::auth::{Owner, RequireRole};
use crate::error::ApiError;
use crate::mesh::{TailscaleView, TwingateView};
use crate::state::ApiState;

#[derive(Serialize)]
struct Networks {
    /// `None` when the server is not set up to use Tailscale.
    tailscale: Option<TailscaleView>,
    /// `None` when the server is not set up to use Twingate.
    twingate: Option<TwingateView>,
}

/// `GET /networks`: what the server last saw of each mesh. Also asks it to
/// look again soon, so a sign-in in progress shows up quickly.
pub(super) async fn show(
    State(state): State<ApiState>,
    _current: RequireRole<Owner>,
) -> Result<Response, ApiError> {
    let tailscale = state.tailscale().map(|tailscale| {
        tailscale.look_now();
        tailscale.view()
    });
    let twingate = state.twingate().map(|twingate| {
        twingate.look_now();
        twingate.view()
    });
    Ok(Json(Networks {
        tailscale,
        twingate,
    })
    .into_response())
}
