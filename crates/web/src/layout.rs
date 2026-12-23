//! What every page's frame needs: its title, the navigation, the theme
//! and the signed-in user.

use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use uptimefish_api::auth::CurrentUser;
use uptimefish_storage::Role;

use crate::auth::SignedIn;
use crate::state::WebState;
use crate::{assets, done, theme};

tokio::task_local! {
    /// Whether push agents are enabled, for the request being handled.
    static AGENTS: bool;
}

/// Makes the deployment's optional features available to
/// [`agents_enabled`] while a request is handled.
pub(crate) async fn features_layer(
    State(state): State<WebState>,
    request: Request,
    next: Next,
) -> Response {
    let agents = state.api().config().agents_enabled;
    AGENTS.scope(agents, next.run(request)).await
}

/// Whether push agents are enabled: the Agents settings page and a
/// monitor's "Runs from" choice are shown only then.
pub(crate) fn agents_enabled() -> bool {
    AGENTS.try_with(|on| *on).unwrap_or(false)
}

/// The page frame, `layout` in every template.
#[derive(Debug, Clone)]
pub(crate) struct Layout {
    pub title: String,
    /// The navigation entry to mark as current, such as `"monitors"`, or a
    /// settings page: `"channels"`, `"tokens"`, `"users"`,
    /// `"appearance"` or `"account"`.
    pub section: &'static str,
    pub user: Option<NavUser>,
    /// `light` or `dark` when the person chose one; `None` follows the
    /// system.
    pub theme: Option<&'static str>,
    /// The person wants the scenery to keep still.
    pub still: bool,
    /// The state of the monitors, for the favicon: `down` while any is
    /// down, `maint` while one is in maintenance,
    /// otherwise `calm`. The dashboard counts them as it renders; other
    /// signed-in pages start `unknown`, and the aquarium's mood element
    /// fetches the account's sea once loaded and every 30 seconds after.
    pub sea: &'static str,
    /// The account's theme stylesheet, loaded after `app.css`, when it has
    /// a theme pack.
    pub theme_css: Option<String>,
    /// What the form that led here did, said once.
    pub done: Option<done::Note>,
}

/// The signed-in user, as the frame shows them.
#[derive(Debug, Clone)]
pub(crate) struct NavUser {
    pub email: String,
    pub role: &'static str,
    /// Owners and admins: may change the account's data.
    pub can_edit: bool,
}

impl NavUser {
    /// The avatar's letter: the email's first letter or digit.
    pub(crate) fn initial(&self) -> char {
        initial(&self.email)
    }
}

/// An avatar's letter for `email`: its first letter or digit.
pub(crate) fn initial(email: &str) -> char {
    email
        .chars()
        .find(char::is_ascii_alphanumeric)
        .unwrap_or('?')
        .to_ascii_uppercase()
}

/// The settings pages, shown as tabs under Settings.
pub(crate) const SETTINGS: [(&str, &str, &str); 8] = [
    ("channels", "/channels", "Notification channels"),
    ("tokens", "/tokens", "API tokens"),
    ("users", "/users", "Users"),
    ("networks", "/settings/networks", "Private networks"),
    ("agents", "/settings/agents", "Agents"),
    ("transfer", "/settings/transfer", "Import & export"),
    ("appearance", "/settings/appearance", "Appearance"),
    ("account", "/account", "Account"),
];

impl Layout {
    /// A frame without navigation, for signed-out pages and errors.
    pub(crate) fn bare(title: impl Into<String>) -> Self {
        let prefs = theme::current();
        Self {
            title: title.into(),
            section: "",
            user: None,
            theme: prefs.theme,
            still: prefs.still,
            sea: "calm",
            theme_css: None,
            done: None,
        }
    }

    /// A frame for a signed-in page.
    pub(crate) fn signed_in(
        title: impl Into<String>,
        section: &'static str,
        current: &SignedIn,
    ) -> Self {
        let prefs = theme::current();
        Self {
            title: title.into(),
            section,
            user: Some(NavUser {
                email: current.user.email.clone(),
                role: current.role().as_str(),
                can_edit: can_edit(current),
            }),
            theme: prefs.theme,
            still: prefs.still,
            sea: "unknown",
            theme_css: current.theme_css().map(str::to_owned),
            done: done::note(),
        }
    }

    /// The URL of an embedded asset.
    pub(crate) fn asset(&self, name: &str) -> String {
        assets::url(name)
    }

    /// Whether this is the public demo (`uptimefish demo`): every page
    /// says so, the login page shows the demo's sign-in, and the
    /// navigation has the inbox.
    pub(crate) fn demo(&self) -> bool {
        crate::demo::current().is_some()
    }

    /// The demo's email address, for its login page.
    pub(crate) fn demo_email(&self) -> &'static str {
        crate::demo::EMAIL
    }

    /// The demo's password, for its login page.
    pub(crate) fn demo_password(&self) -> &'static str {
        crate::demo::PASSWORD
    }

    /// Whether the user may change data, so edit controls are shown.
    pub(crate) fn can_edit(&self) -> bool {
        self.user.as_ref().is_some_and(|user| user.can_edit)
    }

    /// The command palette's commands before anything is typed.
    pub(crate) fn commands(&self) -> Vec<(&'static str, Vec<crate::pages::shell::Command>)> {
        crate::pages::shell::commands(self.can_edit(), "")
    }

    /// Whether this is one of the settings pages.
    pub(crate) fn in_settings(&self) -> bool {
        SETTINGS.iter().any(|(key, _, _)| *key == self.section)
    }

    /// `aria-current` for a navigation entry. `settings` matches every
    /// settings page.
    pub(crate) fn current(&self, section: &str) -> &'static str {
        if self.section == section || (section == "settings" && self.in_settings()) {
            "page"
        } else {
            "false"
        }
    }

    /// Settings tabs the user may open: viewers see their account,
    /// the appearance, the channels list and agents only, private networks are for owners, and
    /// agents are shown only while enabled.
    pub(crate) fn settings_tabs(&self) -> Vec<(&'static str, &'static str, &'static str)> {
        let admin = self.can_edit();
        let owner = self.user.as_ref().is_some_and(|user| user.role == "owner");
        SETTINGS
            .into_iter()
            .filter(|(key, _, _)| match *key {
                "channels" | "appearance" | "account" => true,
                "networks" => owner,
                "agents" => agents_enabled(),
                _ => admin,
            })
            .collect()
    }

    /// The icon beside a settings page's name.
    pub(crate) fn settings_icon(&self, key: &str) -> &'static str {
        match key {
            "channels" => "bell",
            "tokens" => "key",
            "users" => "users",
            "networks" => "lock",
            "agents" => "server",
            "transfer" => "transfer",
            "appearance" => "palette",
            _ => "user",
        }
    }

    /// Whether the person chose `theme`, or the system theme for `system`.
    pub(crate) fn theme_is(&self, theme: &str) -> bool {
        self.theme.unwrap_or("system") == theme
    }

    /// The favicon's URL: the logo, or its bones while a monitor is down.
    pub(crate) fn favicon(&self) -> String {
        assets::url(favicon(self.sea == "down"))
    }
}

/// The sea for the dashboard's counts: down outranks maintenance.
pub(crate) fn sea(down: usize, maintenance: usize) -> &'static str {
    if down > 0 {
        "down"
    } else if maintenance > 0 {
        "maint"
    } else {
        "calm"
    }
}

/// The favicon while a monitor is down, and otherwise.
pub(crate) fn favicon(down: bool) -> &'static str {
    if down {
        "favicon-down.svg"
    } else {
        "favicon.svg"
    }
}

/// Owners and admins may change data; viewers only read.
pub(crate) fn can_edit(current: &CurrentUser) -> bool {
    matches!(current.role(), Role::Owner | Role::Admin)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seas_and_favicons() {
        assert_eq!(sea(0, 0), "calm");
        assert_eq!(sea(0, 2), "maint");
        assert_eq!(sea(1, 2), "down");
        assert_eq!(favicon(false), "favicon.svg");
        assert_eq!(favicon(true), "favicon-down.svg");
    }
}
