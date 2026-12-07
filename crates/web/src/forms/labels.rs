//! A monitor's group and tags as form fields: the group by name, the tags
//! as a comma-separated list. Names that do not exist yet are created when
//! the form is saved. A Tags field sent back as the form showed it keeps
//! the monitor's tags as they are, so a tag whose name has a comma (the
//! API allows one) survives an edit of other fields.

use uptimeworker_api::actions;
use uptimeworker_api::auth::CurrentUser;
use uptimeworker_core::MonitorId;
use uptimeworker_storage::{AccountId, MAX_LABELS, MAX_NAME_BYTES, MonitorGroupId, TagId};

use super::FieldErrors;
use crate::error::WebError;
use crate::state::WebState;

/// Most tags on one monitor.
const MAX_TAGS: usize = 20;

/// The Group and Tags fields, checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Labels {
    /// `None` for no group.
    pub group: Option<String>,
    /// Deduplicated ignoring case, in the order written; `None` keeps the
    /// monitor's tags unchanged.
    pub tags: Option<Vec<String>>,
}

/// A Tags field as a browser sends it back: text inputs drop line breaks,
/// which an API-made tag name may have.
fn as_shown(tags: &str) -> String {
    tags.replace(['\r', '\n'], "").trim().to_owned()
}

/// Whether two label names are the same one: storage keys them by their
/// lowercase form.
fn same(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

impl Labels {
    /// Reads the fields, or says what is wrong with them. `current` is the
    /// Tags field as the form showed it, when editing a monitor: the same
    /// text back keeps the monitor's tags.
    pub(crate) fn parse(
        group: &str,
        tags: &str,
        current: Option<&str>,
    ) -> Result<Self, FieldErrors> {
        let mut errors = FieldErrors::default();
        let group = group.trim();
        if group.len() > MAX_NAME_BYTES {
            errors.add("group", "The group name is too long.");
        }
        if current.is_some_and(|current| as_shown(current) == as_shown(tags)) {
            if !errors.is_empty() {
                return Err(errors);
            }
            return Ok(Self {
                group: (!group.is_empty()).then(|| group.to_owned()),
                tags: None,
            });
        }
        let mut names: Vec<String> = Vec::new();
        for name in tags.split(',').map(str::trim).filter(|n| !n.is_empty()) {
            if name.len() > MAX_NAME_BYTES {
                errors.add("tags", "A tag is too long.");
            } else if !names.iter().any(|n| same(n, name)) {
                names.push(name.to_owned());
            }
        }
        if names.len() > MAX_TAGS {
            errors.add("tags", format!("Use at most {MAX_TAGS} tags."));
        }
        if !errors.is_empty() {
            return Err(errors);
        }
        Ok(Self {
            group: (!group.is_empty()).then(|| group.to_owned()),
            tags: Some(names),
        })
    }

    /// Field errors for groups or tags the account has no room for, checked
    /// before the monitor is saved so a full account fails cleanly.
    pub(crate) async fn limits(
        &self,
        state: &WebState,
        account: AccountId,
    ) -> Result<FieldErrors, WebError> {
        let storage = state.api().storage();
        let mut errors = FieldErrors::default();
        if let Some(name) = &self.group {
            let groups = storage.groups(account).await?;
            if !groups.iter().any(|g| same(&g.name, name)) && groups.len() >= MAX_LABELS as usize {
                errors.add(
                    "group",
                    format!(
                        "This account already has {MAX_LABELS} groups. Choose an existing one."
                    ),
                );
            }
        }
        if let Some(names) = &self.tags {
            let tags = storage.tags(account).await?;
            let new = names
                .iter()
                .filter(|name| !tags.iter().any(|t| same(&t.name, name)))
                .count();
            if new > 0 && tags.len() + new > MAX_LABELS as usize {
                errors.add(
                    "tags",
                    format!("This account already has {MAX_LABELS} tags. Use existing ones."),
                );
            }
        }
        Ok(errors)
    }

    /// The monitor's current group and tags, as the form shows them.
    pub(crate) async fn of(
        state: &WebState,
        account: AccountId,
        monitor: MonitorId,
        group: Option<MonitorGroupId>,
    ) -> Result<(String, String), WebError> {
        let storage = state.api().storage();
        let group = match group {
            Some(id) => storage
                .groups(account)
                .await?
                .into_iter()
                .find(|g| g.id == id)
                .map(|g| g.name)
                .unwrap_or_default(),
            None => String::new(),
        };
        let ids: Vec<TagId> = storage
            .monitor_tags(account)
            .await?
            .into_iter()
            .filter(|(m, _)| *m == monitor)
            .map(|(_, tag)| tag)
            .collect();
        let tags: Vec<String> = storage
            .tags(account)
            .await?
            .into_iter()
            .filter(|tag| ids.contains(&tag.id))
            .map(|tag| tag.name)
            .collect();
        Ok((group, tags.join(", ")))
    }

    /// Puts a saved monitor in its group and gives it its tags, creating
    /// any that do not exist yet. Labels come after the monitor, so a
    /// refused monitor leaves none behind, and their failure is logged
    /// rather than returned: the monitor is saved, and its page may carry
    /// a one-time ping URL that must be shown. [`Labels::limits`] checks
    /// beforehand for room, so this fails only on a race or a database
    /// error. Returns whether it succeeded, so the page can warn the person
    /// who saved the monitor.
    pub(crate) async fn apply(
        &self,
        state: &WebState,
        user: &CurrentUser,
        monitor: MonitorId,
    ) -> bool {
        let applied = match self.resolve(state, user).await {
            Ok(resolved) => resolved.assign(state, user.account(), monitor).await,
            Err(error) => Err(error),
        };
        match applied {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(
                    %error,
                    monitor = monitor.get(),
                    "could not give a saved monitor its group or tags"
                );
                false
            }
        }
    }

    /// Creates any group or tag that does not exist yet. The caller must
    /// be an admin.
    async fn resolve(&self, state: &WebState, user: &CurrentUser) -> Result<Resolved, WebError> {
        user.require(uptimeworker_storage::Role::Admin)?;
        let storage = state.api().storage();
        let account = user.account();
        let now = state.api().now();
        let group = match &self.group {
            None => None,
            Some(name) => {
                let existing = storage
                    .groups(account)
                    .await?
                    .into_iter()
                    .find(|g| same(&g.name, name));
                Some(match existing {
                    Some(group) => group.id,
                    None => {
                        actions::create_monitor_group(state.api(), user, name)
                            .await?
                            .id
                    }
                })
            }
        };
        let Some(names) = &self.tags else {
            return Ok(Resolved { group, tags: None });
        };
        let mut all = storage.tags(account).await?;
        let mut ids = Vec::with_capacity(names.len());
        for name in names {
            let id = match all.iter().find(|t| same(&t.name, name)) {
                Some(tag) => tag.id,
                None => {
                    let tag = storage.create_tag(account, name, now).await?;
                    let id = tag.id;
                    all.push(tag);
                    id
                }
            };
            ids.push(id);
        }
        Ok(Resolved {
            group,
            tags: Some(ids),
        })
    }
}

/// A monitor's group and tags, all existing.
struct Resolved {
    group: Option<MonitorGroupId>,
    /// `None` keeps the monitor's tags.
    tags: Option<Vec<TagId>>,
}

impl Resolved {
    /// Puts the monitor in its group and gives it its tags.
    async fn assign(
        &self,
        state: &WebState,
        account: AccountId,
        monitor: MonitorId,
    ) -> Result<(), WebError> {
        let storage = state.api().storage();
        storage
            .set_monitors_group(account, &[monitor], self.group, state.api().now())
            .await?;
        if let Some(ids) = &self.tags {
            storage.set_monitor_tags(account, monitor, ids).await?;
        }
        Ok(())
    }
}

/// Group and tag names to suggest on the form, in display order.
pub(crate) async fn suggestions(
    state: &WebState,
    account: AccountId,
) -> Result<(Vec<String>, Vec<String>), WebError> {
    let storage = state.api().storage();
    let groups = storage.groups(account).await?;
    let tags = storage.tags(account).await?;
    Ok((
        groups.into_iter().map(|g| g.name).collect(),
        tags.into_iter().map(|t| t.name).collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields_are_trimmed_and_deduplicated() {
        let labels = Labels::parse("  Core ", "prod, eu,, Prod ,api", None).unwrap();
        assert_eq!(labels.group.as_deref(), Some("Core"));
        assert_eq!(labels.tags.unwrap(), vec!["prod", "eu", "api"]);
        assert_eq!(Labels::parse("", "", None).unwrap().group, None);
        assert!(Labels::parse(&"x".repeat(201), "", None).is_err());
        let many: Vec<String> = (0..21).map(|n| format!("t{n}")).collect();
        assert!(Labels::parse("", &many.join(","), None).is_err());
        let unicode = Labels::parse("", "Ärger, äRGER", None).unwrap();
        assert_eq!(unicode.tags.unwrap(), vec!["Ärger"]);
    }

    #[test]
    fn unchanged_tags_are_kept_as_they_are() {
        // "East, West" is one tag; sent back unchanged it is not split.
        let kept = Labels::parse("", " East, West ", Some("East, West")).unwrap();
        assert_eq!(kept.tags, None);
        // Browsers drop line breaks from a text input's value.
        let kept = Labels::parse("", "East,West", Some("East,\nWest")).unwrap();
        assert_eq!(kept.tags, None);
        let changed = Labels::parse("", "East, West, North", Some("East, West")).unwrap();
        assert_eq!(changed.tags.unwrap(), vec!["East", "West", "North"]);
    }
}
