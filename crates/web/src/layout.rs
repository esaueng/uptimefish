//! What every page's frame needs: its title, the navigation and the
//! signed-in user.

use uptimeworker_api::auth::CurrentUser;
use uptimeworker_storage::Role;

use crate::assets;

/// The page frame, `layout` in every template.
#[derive(Debug, Clone)]
pub(crate) struct Layout {
    pub title: String,
    /// The navigation entry to mark as current, such as `"monitors"`.
    pub section: &'static str,
    pub user: Option<NavUser>,
}

/// The signed-in user, as the frame shows them.
#[derive(Debug, Clone)]
pub(crate) struct NavUser {
    pub email: String,
    pub role: &'static str,
    /// Owners and admins: may change the account's data.
    pub can_edit: bool,
}

impl Layout {
    /// A frame without navigation, for signed-out pages and errors.
    pub(crate) fn bare(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            section: "",
            user: None,
        }
    }

    /// A frame for a signed-in page.
    pub(crate) fn signed_in(
        title: impl Into<String>,
        section: &'static str,
        current: &CurrentUser,
    ) -> Self {
        Self {
            title: title.into(),
            section,
            user: Some(NavUser {
                email: current.user.email.clone(),
                role: current.role().as_str(),
                can_edit: can_edit(current),
            }),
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

    /// `aria-current` for a navigation entry.
    pub(crate) fn current(&self, section: &str) -> &'static str {
        if self.section == section {
            "page"
        } else {
            "false"
        }
    }
}

/// Owners and admins may change data; viewers only read.
pub(crate) fn can_edit(current: &CurrentUser) -> bool {
    matches!(current.role(), Role::Owner | Role::Admin)
}
