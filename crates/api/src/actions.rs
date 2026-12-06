//! The operations behind the API's write endpoints, for the web dashboard.
//!
//! Each takes the [`ApiState`](crate::ApiState) and the signed-in
//! [`CurrentUser`](crate::auth::CurrentUser), checks the caller's role itself,
//! and applies exactly the validation, limits, account scoping and engine
//! notifications its endpoint does, so the dashboard's forms and the JSON
//! API cannot drift apart. Errors are [`ApiError`](crate::ApiError)s with the
//! endpoint's status and code.

pub use crate::routes::auth::setup_owner;
pub use crate::routes::channels::{
    ChannelChange, create_channel, set_monitor_channels, test_channel, update_channel,
};
pub use crate::routes::monitors::{
    PingSecret, create_monitor, delete_monitor, new_monitor_ping_token, set_paused, update_monitor,
};
pub use crate::routes::pages::{PageInput, PageMonitor, create_status_page, update_status_page};
pub use crate::routes::tokens::create_api_token;
pub use crate::routes::users::{
    UserChange, change_own_password, create_user, delete_user, update_user,
};
