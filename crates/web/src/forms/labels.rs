//! A monitor's group and tags as form fields: the group by name, the tags
//! as a comma-separated list. Names that do not exist yet are created when
//! the form is saved.

use uptimeworker_api::actions;
use uptimeworker_api::auth::CurrentUser;
use uptimeworker_core::MonitorId;
use uptimeworker_storage::{AccountId, MAX_NAME_BYTES, MonitorGroupId, TagId};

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
    /// Deduplicated ignoring case, in the order written.
    pub tags: Vec<String>,
}

impl Labels {
    /// Reads the fields, or says what is wrong with them.
    pub(crate) fn parse(group: &str, tags: &str) -> Result<Self, FieldErrors> {
        let mut errors = FieldErrors::default();
        let group = group.trim();
        if group.len() > MAX_NAME_BYTES {
            errors.add("group", "The group name is too long.");
        }
        let mut names: Vec<String> = Vec::new();
        for name in tags.split(',').map(str::trim).filter(|n| !n.is_empty()) {
            if name.len() > MAX_NAME_BYTES {
                errors.add("tags", "A tag is too long.");
            } else if !names.iter().any(|n| n.eq_ignore_ascii_case(name)) {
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
            tags: names,
        })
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

    /// Puts the monitor in its group and gives it its tags, creating any
    /// group or tag that does not exist yet. The caller must be an admin.
    pub(crate) async fn apply(
        &self,
        state: &WebState,
        user: &CurrentUser,
        monitor: MonitorId,
    ) -> Result<(), WebError> {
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
                    .find(|g| g.name.eq_ignore_ascii_case(name));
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
        storage
            .set_monitors_group(account, &[monitor], group, now)
            .await?;
        let mut all = storage.tags(account).await?;
        let mut ids = Vec::with_capacity(self.tags.len());
        for name in &self.tags {
            let id = match all.iter().find(|t| t.name.eq_ignore_ascii_case(name)) {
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
        storage.set_monitor_tags(account, monitor, &ids).await?;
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
        let labels = Labels::parse("  Core ", "prod, eu,, Prod ,api").unwrap();
        assert_eq!(labels.group.as_deref(), Some("Core"));
        assert_eq!(labels.tags, vec!["prod", "eu", "api"]);
        assert_eq!(Labels::parse("", "").unwrap().group, None);
        assert!(Labels::parse(&"x".repeat(201), "").is_err());
        let many: Vec<String> = (0..21).map(|n| format!("t{n}")).collect();
        assert!(Labels::parse("", &many.join(",")).is_err());
    }
}
