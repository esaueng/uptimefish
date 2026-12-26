//! The operations behind the API's write endpoints, for the web dashboard.
//!
//! Each takes the [`ApiState`](crate::ApiState) and the signed-in
//! [`CurrentUser`](crate::auth::CurrentUser), checks the caller's role itself,
//! and applies exactly the validation, limits, account scoping and engine
//! notifications its endpoint does, so the dashboard's forms and the JSON
//! API cannot drift apart. Errors are [`ApiError`](crate::ApiError)s with the
//! endpoint's status and code.

pub use crate::routes::agents::{
    AgentSummary, MAX_AGENT_NAME_CHARS, create_agent, create_agent_token, delete_agent,
    list_agents, revoke_agent_token,
};
pub use crate::routes::auth::setup_owner;
pub use crate::routes::channels::{
    ChannelChange, add_monitor_channel, create_channel, set_monitor_channels, test_channel,
    update_channel,
};
pub use crate::routes::checks::{CheckNow, check_now, request_checks};
pub use crate::routes::groups::create_monitor_group;
pub use crate::routes::maintenance::{
    MIN_WINDOW_LENGTH, WindowInput, WindowState, create_window, delete_window, end_window,
    update_window,
};
pub use crate::routes::monitors::{
    PingSecret, create_monitor, create_monitor_at, delete_monitor, new_monitor_ping_token,
    set_paused, update_monitor, update_monitor_at,
};
pub use crate::routes::pages::{
    PageInput, PageMonitor, PageSection, create_status_page, update_status_page,
};
pub use crate::routes::public::{
    OverallStatus, PageRef, PublicBar, PublicMaintenance, PublicMonitor, PublicPage, PublicSection,
    PublicStatus, SubscriptionResult, SubscriptionStatus, confirm, public_page, subscribe,
    unsubscribe,
};
pub use crate::routes::results::UptimeView;
pub use crate::routes::theme::{
    THEME_GUIDE, THEME_SETTING, account_theme, account_theme_and_shown, clear_account_theme,
    set_account_theme,
};
pub use crate::routes::tokens::create_api_token;
pub use crate::routes::transfer::{
    AccountExportCounts, EXPORT_FORMAT, EXPORT_VERSION, ExportBundle, ExportChannel, ExportGroup,
    ExportMaintenance, ExportMonitor, ExportStatusPage, ExportStatusPageMonitor,
    ExportStatusPageSection, ImportCounts, ImportItem, ImportItemKind, ImportItemStatus,
    ImportMode, ImportOptions, ImportReport, ImportSourceFormat, MAX_IMPORT_BYTES, account_counts,
    export_account, export_account_with_secrets, import_account,
};
pub use crate::routes::users::{
    UserChange, change_own_password, create_user, delete_user, update_user,
};
