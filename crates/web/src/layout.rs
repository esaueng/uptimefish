//! What every page's frame needs: its title, the navigation, the theme and
//! look, and the signed-in user.

use uptimefish_api::auth::CurrentUser;
use uptimefish_storage::Role;

use crate::{assets, theme};

/// The page frame, `layout` in every template.
#[derive(Debug, Clone)]
pub(crate) struct Layout {
    pub title: String,
    /// The navigation entry to mark as current, such as `"monitors"`, or a
    /// settings page: `"channels"`, `"tokens"`, `"users"` or `"account"`.
    pub section: &'static str,
    pub user: Option<NavUser>,
    /// `light` or `dark` when the person chose one; `None` follows the
    /// system.
    pub theme: Option<&'static str>,
    /// `plain` when the person turned the fish look off; `None` is the
    /// default fish look.
    pub look: Option<&'static str>,
    /// The state of the monitors, for the favicon: `down` while any is
    /// down, `maint` while one is in maintenance, otherwise `calm`. Only
    /// the dashboard counts them, and its table carries the same value as
    /// `data-sea` for the aquarium fish's mood. Other pages start calm, and
    /// the notifications menu tells app.css and `fish.js` more.
    pub sea: &'static str,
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
        self.email
            .chars()
            .find(char::is_ascii_alphanumeric)
            .unwrap_or('?')
            .to_ascii_uppercase()
    }
}

/// The settings pages, shown as tabs under Settings.
pub(crate) const SETTINGS: [(&str, &str, &str); 4] = [
    ("channels", "/channels", "Notification channels"),
    ("tokens", "/tokens", "API tokens"),
    ("users", "/users", "Users"),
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
            look: prefs.look,
            sea: "calm",
        }
    }

    /// A frame for a signed-in page.
    pub(crate) fn signed_in(
        title: impl Into<String>,
        section: &'static str,
        current: &CurrentUser,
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
            look: prefs.look,
            sea: "calm",
        }
    }

    /// The URL of an embedded asset.
    pub(crate) fn asset(&self, name: &str) -> String {
        assets::url(name)
    }

    /// Whether the user may change data, so edit controls are shown.
    pub(crate) fn can_edit(&self) -> bool {
        self.user.as_ref().is_some_and(|user| user.can_edit)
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

    /// Settings tabs the user may open: viewers see their account and the
    /// channels list only.
    pub(crate) fn settings_tabs(&self) -> Vec<(&'static str, &'static str, &'static str)> {
        let admin = self.can_edit();
        SETTINGS
            .into_iter()
            .filter(|(key, _, _)| admin || matches!(*key, "channels" | "account"))
            .collect()
    }

    /// Whether the person chose `theme`, or the system theme for `system`.
    pub(crate) fn theme_is(&self, theme: &str) -> bool {
        self.theme.unwrap_or("system") == theme
    }

    /// Whether the page uses `look`: `fish` (the default) or `plain`.
    pub(crate) fn look_is(&self, look: &str) -> bool {
        self.look.unwrap_or("fish") == look
    }

    /// The swimming fish's URL, for the aquarium and the login card.
    pub(crate) fn aquarium_fish(&self) -> String {
        assets::url(AQUARIUM_FISH)
    }

    /// The favicon's URL: the logo in the page's look, with a red badge
    /// while a monitor is down.
    pub(crate) fn favicon(&self) -> String {
        assets::url(favicon(self.look_is("plain"), self.sea == "down"))
    }
}

/// The swimming fish: an animated SVG whose `#worried`, `#maintenance`,
/// `#still` and `#still-worried` fragments select its moods. Swap the
/// artwork here; app.css styles it through `.fish-aquarium`.
pub(crate) const AQUARIUM_FISH: &str = "aquarium-fish.svg";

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

/// The favicon for a look and status.
pub(crate) fn favicon(plain: bool, down: bool) -> &'static str {
    match (plain, down) {
        (false, false) => "favicon.svg",
        (false, true) => "favicon-down.svg",
        (true, false) => "favicon-plain.svg",
        (true, true) => "favicon-plain-down.svg",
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
        assert_eq!(favicon(false, false), "favicon.svg");
        assert_eq!(favicon(false, true), "favicon-down.svg");
        assert_eq!(favicon(true, false), "favicon-plain.svg");
        assert_eq!(favicon(true, true), "favicon-plain-down.svg");
    }
}
