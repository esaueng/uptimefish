//! The themes an account made, and which theme it uses.
//!
//! The theme in use is one setting, which the API reads and writes
//! ([`actions::account_theme`]). The themes the account made are a list in
//! another, which only the dashboard knows, so that choosing a ready-made
//! theme, or making a second one, never costs anybody the first.
//!
//! [`Themes::load`] reads the two together. A pack in use that is not
//! ready-made and not in the list was stored through the API: it counts as
//! the account's own too, as the newest version of the theme with its name
//! if there is one, and [`Themes::keep`] writes it to the list before
//! another takes its place.

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, MutexGuard};
use uptimefish_api::{ApiError, actions};
use uptimefish_core::theme::{PRESETS, Preset, ThemePack};
use uptimefish_storage::AccountId;

use crate::assets::hex;
use crate::auth::SignedIn;
use crate::error::WebError;
use crate::state::WebState;

/// The account setting with the list: `[{"id", "theme"}]`, and
/// `{"id", "gone": true}` for a deleted theme. A pack on its own is read as a
/// list of that one.
const SETTING: &str = "appearance.custom_theme";

/// How many themes of its own an account can make. One stored through the
/// API is kept even when there are this many: nothing is lost for a limit.
pub(crate) const MAX_OWN: usize = 10;

/// How many deleted themes' slugs are remembered, the newest ones. A page
/// left open through more deletions than this is not expected.
const MAX_GONE: usize = 100;

/// The slug of the Fish theme, which is no pack at all.
pub(crate) const FISH: &str = "fish";
const FISH_NAME: &str = "Fish";

/// A theme the account made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OwnTheme {
    /// Its slug in links and forms. It stays when the theme is renamed.
    pub id: String,
    pub pack: ThemePack,
}

/// The account's themes.
#[derive(Debug)]
pub(crate) struct Themes {
    /// The pack in use; `None` for the Fish theme.
    pub stored: Option<ThemePack>,
    /// The themes the account made, oldest first.
    pub own: Vec<OwnTheme>,
    /// The slug of the theme in use: [`FISH`], a ready-made theme's or an
    /// own theme's `id`.
    pub in_use: String,
    /// Entries this build cannot read, such as a newer version's. They are
    /// not shown, and written back as they are.
    unread: Vec<Value>,
    /// The slugs of deleted themes, oldest first. No theme gets one again:
    /// a page still open on the deleted one would save over it.
    gone: Vec<String>,
}

/// Held from reading the list to writing it, so that two people saving at
/// once both keep their theme.
static WRITING: Mutex<()> = Mutex::const_new(());

pub(crate) async fn writing() -> MutexGuard<'static, ()> {
    WRITING.lock().await
}

/// Whether two names are the same to a person reading them.
fn same_name(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

/// The ready-made theme `pack` is exactly, if it is one.
pub(crate) fn ready_made(pack: &ThemePack) -> Option<&'static Preset> {
    PRESETS.iter().find(|preset| preset.pack() == *pack)
}

impl Themes {
    pub(crate) async fn load(state: &WebState, account: AccountId) -> Result<Self, WebError> {
        let stored = actions::account_theme(state.api(), account).await?;
        let list = state.api().storage().setting(account, SETTING).await?;
        Ok(Self::read(stored, list))
    }

    pub(crate) fn read(stored: Option<ThemePack>, list: Option<Value>) -> Self {
        let mut themes = Self {
            stored,
            own: Vec::new(),
            in_use: FISH.to_owned(),
            unread: Vec::new(),
            gone: Vec::new(),
        };
        let entries = match list {
            Some(Value::Array(entries)) => entries,
            Some(pack) => vec![json!({ "theme": pack })],
            None => Vec::new(),
        };
        let (gone, entries): (Vec<_>, Vec<_>) =
            entries.into_iter().partition(|entry| entry["gone"] == true);
        let gone = gone.iter().filter_map(|entry| entry["id"].as_str());
        themes.gone = gone.map(str::to_owned).collect();
        for entry in entries {
            match ThemePack::from_json(entry["theme"].clone()) {
                Ok(pack) => {
                    let id = entry["id"]
                        .as_str()
                        .map_or_else(|| themes.new_id(&pack), str::to_owned);
                    themes.own.push(OwnTheme { id, pack });
                }
                Err(_) => themes.unread.push(entry),
            }
        }
        if let Some(pack) = themes.stored.clone() {
            themes.in_use = match ready_made(&pack) {
                Some(preset) => preset.slug.to_owned(),
                None => {
                    let known = themes.named(&pack.name).map(|own| own.id.clone());
                    themes.put(known.as_deref(), pack)
                }
            };
        }
        themes
    }

    /// The account's own theme with this slug.
    pub(crate) fn own(&self, id: &str) -> Option<&OwnTheme> {
        self.own.iter().find(|own| own.id == id)
    }

    /// The account's own theme with this name.
    pub(crate) fn named(&self, name: &str) -> Option<&OwnTheme> {
        self.own.iter().find(|own| same_name(&own.pack.name, name))
    }

    /// The pack with this slug: an own theme or a ready-made one. The Fish
    /// theme has none.
    pub(crate) fn pack(&self, slug: &str) -> Option<ThemePack> {
        self.own(slug)
            .map(|own| own.pack.clone())
            .or_else(|| Preset::find(slug).map(Preset::pack))
    }

    /// Whether there is no room for another theme.
    pub(crate) fn is_full(&self) -> bool {
        self.own.len() >= MAX_OWN
    }

    /// Why an own theme may not be called `name`, or `None` when it may:
    /// two themes in the gallery with one name cannot be told apart.
    /// `itself` is the slug of the theme being named, if it has one yet.
    pub(crate) fn name_taken(&self, name: &str, itself: Option<&str>) -> Option<String> {
        let ready_made = PRESETS.iter().map(|preset| preset.name);
        if let Some(theirs) = ready_made
            .chain([FISH_NAME])
            .find(|theirs| same_name(theirs, name))
        {
            return Some(format!(
                "{theirs} comes with Uptime Fish. Give your version a name of its own, such as {}.",
                self.name_for_version_of(theirs)
            ));
        }
        self.named(name)
            .filter(|own| Some(own.id.as_str()) != itself)
            .map(|own| {
                format!(
                    "You already have a theme called {}. Give this one another name.",
                    own.pack.name.trim()
                )
            })
    }

    /// A free name for the account's version of a ready-made theme.
    pub(crate) fn name_for_version_of(&self, ready_made: &str) -> String {
        let name = format!("Our {ready_made}");
        std::iter::once(name.clone())
            .chain((2..=self.own.len() + 1).map(|n| format!("{name} {n}")))
            .find(|name| self.named(name).is_none())
            .unwrap_or(name)
    }

    /// Adds a theme made in the studio. Its slug is drawn at random, so that
    /// a tab still open on a deleted theme never saves over another that
    /// was given the same name.
    pub(crate) fn add(&mut self, pack: ThemePack) -> Result<(), WebError> {
        let mut bytes = [0; 6];
        getrandom::fill(&mut bytes).map_err(|error| {
            tracing::error!(%error, "no randomness");
            ApiError::internal()
        })?;
        let id = format!("own-{}", hex(&bytes));
        self.own.push(OwnTheme { id, pack });
        Ok(())
    }

    /// Puts `pack` in the list, over the theme `id` or as a new one, and
    /// returns its slug.
    pub(crate) fn put(&mut self, id: Option<&str>, pack: ThemePack) -> String {
        if let Some(own) = self.own.iter_mut().find(|own| Some(own.id.as_str()) == id) {
            own.pack = pack;
            return own.id.clone();
        }
        let id = self.new_id(&pack);
        self.own.push(OwnTheme {
            id: id.clone(),
            pack,
        });
        id
    }

    /// Takes the theme `id` off the list, and remembers its slug.
    pub(crate) fn remove(&mut self, id: &str) {
        self.own.retain(|own| own.id != id);
        self.gone.push(id.to_owned());
        let old = self.gone.len().saturating_sub(MAX_GONE);
        self.gone.drain(..old);
    }

    /// A slug for a theme that was stored without one. It follows from the
    /// whole pack, so a theme stored through the API has the same one each
    /// time it is read, before it is in the list, and another of its name
    /// does not. Nor does the same one stored again after it was deleted.
    fn new_id(&self, pack: &ThemePack) -> String {
        let pack = json!(pack);
        (0_u32..)
            .map(|n| {
                let digest = Sha256::digest(format!("{n} {pack}"));
                format!("own-{}", hex(&digest[..6]))
            })
            .find(|id| self.own(id).is_none() && !self.gone.contains(id))
            .expect("one of four billion is free")
    }

    /// The list as it is stored.
    fn list(&self) -> Value {
        let own = self.own.iter();
        let gone = self.gone.iter();
        own.map(|own| json!({ "id": own.id, "theme": own.pack }))
            .chain(gone.map(|id| json!({ "id": id, "gone": true })))
            .chain(self.unread.iter().cloned())
            .collect()
    }

    /// Writes the list. Owners and admins only.
    pub(crate) async fn keep(&self, state: &WebState, user: &SignedIn) -> Result<(), WebError> {
        user.require_admin()?;
        if self.own.is_empty() && self.unread.is_empty() && self.gone.is_empty() {
            state
                .api()
                .storage()
                .delete_setting(user.account(), SETTING)
                .await?;
            return Ok(());
        }
        state
            .api()
            .storage()
            .set_setting(user.account(), SETTING, &self.list())
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pack(name: &str, radius: u8) -> ThemePack {
        ThemePack {
            name: name.to_owned(),
            radius: Some(radius),
            ..ThemePack::fish()
        }
    }

    fn names(themes: &Themes) -> Vec<&str> {
        themes
            .own
            .iter()
            .map(|own| own.pack.name.as_str())
            .collect()
    }

    #[test]
    fn the_theme_in_use_is_known_by_what_it_is() {
        let themes = Themes::read(None, None);
        assert_eq!((themes.in_use.as_str(), themes.own.len()), (FISH, 0));
        for preset in &PRESETS {
            let themes = Themes::read(Some(preset.pack()), None);
            assert_eq!(themes.in_use, preset.slug);
            assert!(themes.own.is_empty());
            // Changed in any way it is the account's own.
            let mut changed = preset.pack();
            changed.radius = Some(13);
            let themes = Themes::read(Some(changed), None);
            assert_eq!(themes.in_use, themes.own[0].id);
        }
    }

    /// A theme stored through the API joins the list, under a slug that
    /// stays the same until it is written there and after.
    #[test]
    fn a_theme_from_the_api_is_the_accounts_own() {
        let first = Themes::read(Some(pack("Acme", 4)), None);
        assert_eq!(names(&first), ["Acme"]);
        let again = Themes::read(Some(pack("Acme", 4)), None);
        assert_eq!(again.in_use, first.in_use);
        let kept = Themes::read(Some(pack("Acme", 4)), Some(first.list()));
        assert_eq!(kept.own, first.own);
        // The same name again is a newer version; another is another theme.
        let newer = Themes::read(Some(pack("acme ", 9)), Some(first.list()));
        assert_eq!(newer.in_use, first.in_use);
        assert_eq!(
            (names(&newer), newer.own[0].pack.radius),
            (vec!["acme "], Some(9))
        );
        let other = Themes::read(Some(pack("Beta", 4)), Some(first.list()));
        assert_eq!(names(&other), ["Acme", "Beta"]);
        assert_eq!(other.in_use, other.own[1].id);
    }

    /// The setting once held one pack by itself.
    #[test]
    fn one_pack_by_itself_is_a_list_of_one() {
        let themes = Themes::read(None, Some(json!(pack("Acme", 4))));
        assert_eq!(names(&themes), ["Acme"]);
        assert_eq!(themes.in_use, FISH);
        let again = Themes::read(Some(pack("Acme", 4)), Some(json!(pack("Acme", 4))));
        assert_eq!(names(&again), ["Acme"]);
        assert_eq!(again.in_use, themes.own[0].id);
    }

    #[test]
    fn entries_from_a_newer_version_are_left_alone() {
        let newer = json!({ "id": "own-1", "theme": { "schema": 2 } });
        let themes = Themes::read(
            None,
            Some(json!([newer, { "id": "own-2", "theme": pack("Acme", 4) }])),
        );
        assert_eq!(names(&themes), ["Acme"]);
        assert_eq!(themes.unread, [newer]);
    }

    #[test]
    fn slugs_stay_through_a_new_name_and_are_never_shared() {
        let mut themes = Themes::read(None, None);
        let acme = themes.put(None, pack("Acme", 4));
        assert_eq!(themes.put(Some(&acme), pack("Beta", 4)), acme);
        let second = themes.put(None, pack("Acme", 4));
        assert_ne!(second, acme);
        assert_eq!(names(&themes), ["Beta", "Acme"]);
        themes.remove(&acme);
        assert_eq!(names(&themes), ["Acme"]);
    }

    /// A page open on a theme names it by its slug, also once it is gone.
    #[test]
    fn a_slug_is_not_used_again_for_another_theme() {
        let mut themes = Themes::read(None, None);
        themes.add(pack("Acme", 4)).unwrap();
        let first = themes.own[0].id.clone();
        themes.remove(&first);
        themes.add(pack("Acme", 4)).unwrap();
        assert_ne!(themes.own[0].id, first);
        // Nor for one stored through the API.
        let first = Themes::read(Some(pack("Acme", 4)), None).in_use;
        assert_ne!(Themes::read(Some(pack("Acme", 9)), None).in_use, first);
    }

    /// Also not for the very same theme, stored through the API once more
    /// after it was deleted. Its new slug stays from one read to the next.
    #[test]
    fn a_deleted_themes_slug_is_not_used_again() {
        let mut themes = Themes::read(Some(pack("Acme", 4)), None);
        let first = themes.in_use.clone();
        themes.remove(&first);
        let list = themes.list();
        let again = Themes::read(Some(pack("Acme", 4)), Some(list.clone()));
        assert_eq!(names(&again), ["Acme"]);
        assert_ne!(again.in_use, first);
        assert_eq!(
            Themes::read(Some(pack("Acme", 4)), Some(list)).in_use,
            again.in_use
        );
        let kept = Themes::read(Some(pack("Acme", 4)), Some(again.list()));
        assert_eq!((kept.own, kept.gone), (again.own, vec![first]));

        for n in 0..=MAX_GONE {
            themes.remove(&format!("own-{n}"));
        }
        assert_eq!(themes.gone.len(), MAX_GONE);
        assert_eq!(themes.gone.last(), Some(&format!("own-{MAX_GONE}")));
    }

    #[test]
    fn no_two_themes_share_a_name() {
        let mut themes = Themes::read(None, None);
        let acme = themes.put(None, pack("Acme", 4));
        assert_eq!(themes.name_taken("Acme", Some(&acme)), None);
        assert!(
            themes
                .name_taken(" acme", None)
                .unwrap()
                .contains("already have")
        );
        assert_eq!(themes.name_taken("Acme 2", None), None);
        for theirs in ["Fish", "deep sea"] {
            let said = themes.name_taken(theirs, Some(&acme)).unwrap();
            assert!(said.contains("comes with Uptime Fish"), "{said}");
        }
        assert_eq!(themes.name_for_version_of("Kelp"), "Our Kelp");
        themes.put(None, pack("Our Kelp", 4));
        assert_eq!(themes.name_for_version_of("Kelp"), "Our Kelp 2");
    }
}
