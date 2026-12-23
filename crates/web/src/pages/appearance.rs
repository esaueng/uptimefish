//! Settings → Appearance: how Uptime Fish looks, for this browser and for
//! everyone in the account.
//!
//! Light or dark, and whether the scenery moves, is each person's own and
//! stays in their browser (see `js/theme.js`). The theme belongs to the account: owners and admins pick
//! one from a gallery of small pictures, which previews on the page before
//! it is saved, and viewers see which one is in use.
//!
//! The gallery offers the ready-made themes and those the account made
//! ([`own_themes`](crate::own_themes)). One of its own that is not in use
//! can be deleted here.

use askama::Template;
use axum::Form;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use serde::Deserialize;
use serde_json::json;
use uptimefish_api::actions;
use uptimefish_core::theme::{Color, FontStack, PRESETS, Palette, ThemePack};

use super::theme_editor::{self, PREVIEW_ROUTE};
use super::{Confirm, html, html_with};
use crate::auth::{SignedIn, see_other};
use crate::error::WebError;
use crate::layout::Layout;
use crate::own_themes::{self, FISH, Themes};
use crate::state::WebState;

pub(crate) const ROUTE: &str = "/settings/appearance";
/// Back to the Fish theme.
pub(crate) const RESET_ROUTE: &str = "/account/theme/reset";
/// Deletes one of the account's own themes.
pub(crate) const DELETE_ROUTE: &str = "/account/theme/{id}/delete";

/// The colours, corners and type of a small picture of the dashboard, in
/// one scheme. They are written as SVG attributes, which the page's style
/// policy allows where `style` attributes are not.
pub(crate) struct Scene {
    pub bg: String,
    pub surface: String,
    pub border: String,
    pub edge: String,
    pub text: String,
    pub muted: String,
    pub primary: String,
    pub primary_text: String,
    pub up: String,
    pub warn: String,
    pub down: String,
    pub sea: String,
    pub orb: String,
    /// The outline of the boat's hull, as on the real page.
    pub hull_edge: String,
    /// The class that gives the picture one scheme's colours, for a picture
    /// in the page's own theme; empty for one with colours of its own.
    pub scope: &'static str,
    pub scenery: bool,
    /// Corner radii of the card and the button, at the picture's scale.
    pub card_radius: String,
    pub button_radius: String,
    /// The class of the heading's font.
    pub font: &'static str,
}

/// The Fish look's corner radii, which a pack without a radius keeps.
const FISH_RADII: (f64, f64) = (8.0, 6.0);

/// The picture shows a page about 400 pixels wide in 160 units.
const SCALE: f64 = 0.4;

impl Scene {
    /// `palette` drawn with `pack`'s corners, type and scenery. The sea and
    /// the sky are mixed as app.css mixes them.
    fn of(pack: &ThemePack, palette: &Palette, light: bool) -> Self {
        let (sea, orb) = if light {
            (
                palette.primary.mix(palette.up, 0.20),
                Color([0xf6, 0xd0, 0x8f]),
            )
        } else {
            (
                palette.surface_3.mix(palette.up, 0.10),
                palette.surface_3.mix(palette.up, 0.20),
            )
        };
        Self {
            bg: palette.bg.to_string(),
            surface: palette.surface.to_string(),
            border: palette.border.to_string(),
            edge: palette.border_strong.to_string(),
            text: palette.text.to_string(),
            muted: palette.muted.to_string(),
            primary: palette.primary.to_string(),
            primary_text: palette.primary_text.to_string(),
            up: palette.up.to_string(),
            warn: palette.warn.to_string(),
            down: palette.down.to_string(),
            sea: sea.to_string(),
            orb: orb.to_string(),
            hull_edge: if light { "#102e39" } else { "none" }.to_owned(),
            scope: "",
            scenery: pack.scenery != Some(false),
            ..Self::shape(pack)
        }
    }

    /// A picture in the page's own theme, whatever that is by the time it is
    /// looked at: its colours are app.css's tokens.
    fn live(pack: &ThemePack, scope: &'static str) -> Self {
        let token = |name: &str| format!("var(--{name})");
        Self {
            bg: token("bg"),
            surface: token("surface"),
            border: token("border"),
            edge: token("border-strong"),
            text: token("text"),
            muted: token("muted"),
            primary: token("primary-bg"),
            primary_text: token("primary-text"),
            up: token("up"),
            warn: token("warn"),
            down: token("down"),
            sea: token("sea-1"),
            orb: token("orb"),
            hull_edge: token("art-edge"),
            scope,
            scenery: true,
            font: "font-headings",
            ..Self::shape(pack)
        }
    }

    /// The parts of a scene that have no colour.
    fn shape(pack: &ThemePack) -> Self {
        let (card, button) = pack
            .radius
            .map_or(FISH_RADII, |r| (f64::from(r), f64::from(r)));
        let radius = |pixels: f64| format!("{:.1}", pixels * SCALE);
        Self {
            bg: String::new(),
            surface: String::new(),
            border: String::new(),
            edge: String::new(),
            text: String::new(),
            muted: String::new(),
            primary: String::new(),
            primary_text: String::new(),
            up: String::new(),
            warn: String::new(),
            down: String::new(),
            sea: String::new(),
            orb: String::new(),
            hull_edge: String::new(),
            scope: "",
            scenery: true,
            card_radius: radius(card),
            button_radius: radius(button),
            font: font_class(pack.fonts.headings.unwrap_or(FontStack::Slab)),
        }
    }
}

/// The class in app.css that sets text in `font`. A test checks that the
/// two lists of stacks agree.
pub(crate) fn font_class(font: FontStack) -> &'static str {
    match font {
        FontStack::System => "font-system",
        FontStack::Slab => "font-slab",
        FontStack::Serif => "font-serif",
        FontStack::Book => "font-book",
        FontStack::Rounded => "font-rounded",
        FontStack::Humanist => "font-humanist",
        FontStack::Geometric => "font-geometric",
        FontStack::Mono => "font-mono",
    }
}

/// A theme's picture: the dashboard in the dark and in the light.
pub(crate) struct Picture {
    pub dark: Scene,
    pub light: Scene,
}

impl Picture {
    /// `pack` as it would look: a scheme it leaves out keeps the Fish
    /// look's colours.
    pub(crate) fn of(pack: &ThemePack) -> Self {
        Self {
            dark: Scene::of(pack, &pack.dark.unwrap_or(Palette::FISH_DARK), false),
            light: Scene::of(pack, &pack.light.unwrap_or(Palette::FISH_LIGHT), true),
        }
    }

    fn live(pack: &ThemePack) -> Self {
        Self {
            dark: Scene::live(pack, "scheme-dark"),
            light: Scene::live(pack, "scheme-light"),
        }
    }
}

/// A theme in the gallery.
struct Card {
    /// Its value in the form: `fish`, a ready-made theme's slug or an own
    /// theme's.
    slug: String,
    name: String,
    description: &'static str,
    picture: Picture,
    /// The stylesheet that previews it; empty for the Fish theme, which has
    /// none.
    css: String,
    /// Where the studio opens it.
    studio: String,
    /// Where it is deleted; empty for one that cannot be.
    delete: String,
    in_use: bool,
    /// Ticked: the theme in use, or the one being previewed.
    checked: bool,
}

#[derive(Template)]
#[template(path = "appearance.html")]
struct AppearancePage {
    layout: Layout,
    route: &'static str,
    /// The dashboard in the page's own theme, for the light and dark
    /// choices.
    view: Picture,
    cards: Vec<Card>,
    /// The name of the theme that was just saved.
    saved: Option<String>,
    /// A theme was just deleted.
    deleted: bool,
    /// Why what was asked for was not done.
    refused: Option<&'static str>,
    /// The brand colour the studio's shortcut starts at.
    brand: String,
}

impl AppearancePage {
    /// The card for the theme in use.
    fn current(&self) -> Option<&Card> {
        self.cards.iter().find(|card| card.in_use)
    }

    /// The card being previewed, when it is not the one in use.
    fn previewed(&self) -> Option<&Card> {
        self.cards.iter().find(|card| card.checked && !card.in_use)
    }

    /// Whether "Make your own" completes the last row of three cards. It has
    /// a row to itself otherwise.
    fn fills_the_row(&self) -> bool {
        (self.cards.len() + 1).is_multiple_of(3)
    }

    /// Whether the card being previewed can be deleted.
    fn can_delete(&self) -> bool {
        self.previewed().is_some_and(|card| !card.delete.is_empty())
    }
}

/// Every theme on offer, the account's own first. The one in use is marked,
/// and `preview` ticked instead of it when it is offered.
fn gallery(themes: &Themes, stored_css: Option<&str>, preview: Option<&str>) -> Vec<Card> {
    let card = |slug: &str, name: &str, description, picture, css: String| Card {
        slug: slug.to_owned(),
        name: name.to_owned(),
        description,
        picture,
        css,
        studio: theme_editor::start_url(slug),
        delete: String::new(),
        in_use: themes.in_use == slug,
        checked: false,
    };
    let mut cards = Vec::with_capacity(themes.own.len() + PRESETS.len() + 1);
    cards.extend(themes.own.iter().map(|own| {
        let mut card = card(
            &own.id,
            &own.pack.name,
            "Your own theme.",
            Picture::of(&own.pack),
            String::new(),
        );
        if card.in_use {
            card.css = stored_css.unwrap_or_default().to_owned();
        } else {
            card.css = theme_editor::preview_url(&own.pack);
            card.delete = DELETE_ROUTE.replace("{id}", &own.id);
        }
        card
    }));
    cards.push(card(
        FISH,
        "Fish",
        "The Uptime Fish look: a harbour at night, cream paper by day.",
        Picture::of(&ThemePack::fish()),
        String::new(),
    ));
    cards.extend(PRESETS.iter().map(|preset| {
        card(
            preset.slug,
            preset.name,
            preset.description,
            Picture::of(&preset.pack()),
            format!("{PREVIEW_ROUTE}?start={}", preset.slug),
        )
    }));
    let ticked = preview
        .and_then(|slug| cards.iter().position(|card| card.slug == slug))
        .or_else(|| cards.iter().position(|card| card.in_use));
    if let Some(card) = ticked.and_then(|at| cards.get_mut(at)) {
        card.checked = true;
    }
    cards
}

/// The page, previewing the theme called `preview` if it is offered.
async fn page(
    state: &WebState,
    user: &SignedIn,
    preview: Option<&str>,
) -> Result<AppearancePage, WebError> {
    let mut layout = Layout::signed_in("Appearance", "appearance", user);
    let themes = Themes::load(state, user.account()).await?;
    // Only those who may change the theme may load a preview of it.
    let preview = preview.filter(|_| layout.can_edit());
    let cards = gallery(&themes, layout.theme_css.as_deref(), preview);
    if let Some(card) = cards.iter().find(|card| card.checked && !card.in_use) {
        layout.theme_css = (!card.css.is_empty()).then(|| card.css.clone());
    }
    let pack = themes.stored.unwrap_or_else(|| ThemePack {
        dark: None,
        light: None,
        ..ThemePack::fish()
    });
    Ok(AppearancePage {
        layout,
        route: ROUTE,
        view: Picture::live(&pack),
        cards,
        saved: None,
        deleted: false,
        refused: None,
        brand: theme_editor::brand_of(&pack),
    })
}

/// What a link to the page may ask for.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct AppearanceQuery {
    /// A theme to preview.
    theme: Option<String>,
    /// Set after saving.
    saved: Option<String>,
    /// Set after deleting one.
    deleted: Option<String>,
}

/// `GET /settings/appearance`: light or dark for this browser, and the
/// account's theme. `?theme=` previews one, for owners and admins. Every
/// role may open it.
pub(crate) async fn show(
    State(state): State<WebState>,
    user: SignedIn,
    Query(query): Query<AppearanceQuery>,
) -> Result<Response, WebError> {
    let mut page = page(&state, &user, query.theme.as_deref()).await?;
    if query.saved.is_some() && page.previewed().is_none() {
        page.saved = page.current().map(|card| card.name.clone());
    }
    page.deleted = query.deleted.is_some();
    html(&page)
}

/// The gallery's form.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Choice {
    theme: String,
}

/// `POST /settings/appearance`: makes a theme from the gallery the
/// account's. Its own themes stay in the gallery, one stored through the API
/// too. Owners and admins only.
pub(crate) async fn choose(
    State(state): State<WebState>,
    user: SignedIn,
    headers: HeaderMap,
    Form(choice): Form<Choice>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let writing = own_themes::writing().await;
    let themes = Themes::load(&state, user.account()).await?;
    let pack = themes.pack(&choice.theme);
    if pack.is_none() && choice.theme != FISH {
        drop(writing);
        return refuse(&state, &user, NOT_OFFERED).await;
    }
    themes.keep(&state, &user).await?;
    match pack {
        Some(pack) => {
            actions::set_account_theme(state.api(), &user, json!(pack)).await?;
        }
        None => {
            actions::clear_account_theme(state.api(), &user).await?;
        }
    }
    Ok(see_other(&headers, &format!("{ROUTE}?saved=1")))
}

const NOT_OFFERED: &str =
    "That theme is not here any more, so nothing changed. Pick another below.";
const IN_USE: &str =
    "That theme is in use, so it was not deleted. Pick another for everyone first.";

/// The page again, saying why nothing was done.
async fn refuse(
    state: &WebState,
    user: &SignedIn,
    why: &'static str,
) -> Result<Response, WebError> {
    let mut page = page(state, user, None).await?;
    page.refused = Some(why);
    html_with(StatusCode::UNPROCESSABLE_ENTITY, &page)
}

/// `GET /account/theme/{id}/delete`: asks before deleting one of the
/// account's own themes. Owners and admins only.
pub(crate) async fn confirm_delete(
    State(state): State<WebState>,
    user: SignedIn,
    Path(id): Path<String>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let themes = Themes::load(&state, user.account()).await?;
    let Some(own) = themes.own(&id) else {
        return refuse(&state, &user, NOT_OFFERED).await;
    };
    if themes.in_use == id {
        return refuse(&state, &user, IN_USE).await;
    }
    html(&Confirm {
        layout: Layout::signed_in(format!("Delete {}?", own.pack.name), "appearance", &user),
        message: "It is not in use, so nobody's pages change. This cannot be undone.".to_owned(),
        action: DELETE_ROUTE.replace("{id}", &id),
        button: "Delete theme",
        cancel: ROUTE.to_owned(),
    })
}

/// `POST /account/theme/{id}/delete`: deletes one of the account's own
/// themes, unless it is in use. Owners and admins only.
pub(crate) async fn delete(
    State(state): State<WebState>,
    user: SignedIn,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let writing = own_themes::writing().await;
    let mut themes = Themes::load(&state, user.account()).await?;
    let refused = if themes.own(&id).is_none() {
        Some(NOT_OFFERED)
    } else {
        (themes.in_use == id).then_some(IN_USE)
    };
    if let Some(why) = refused {
        drop(writing);
        return refuse(&state, &user, why).await;
    }
    themes.remove(&id);
    themes.keep(&state, &user).await?;
    Ok(see_other(&headers, &format!("{ROUTE}?deleted=1")))
}

/// `GET /account/theme/reset`: asks before going back to the Fish theme.
/// Owners and admins only.
pub(crate) async fn confirm_reset(user: SignedIn) -> Result<Response, WebError> {
    user.require_admin()?;
    html(&Confirm {
        layout: Layout::signed_in("Go back to the Fish theme?", "appearance", &user),
        message: "Everyone in the account sees it at once. A theme you made yourself stays in \
                  Appearance, so you can come back to it."
            .to_owned(),
        action: RESET_ROUTE.to_owned(),
        button: "Go back to Fish",
        cancel: theme_editor::ROUTE.to_owned(),
    })
}

/// `POST /account/theme/reset`: back to the Fish theme. Owners and admins only.
pub(crate) async fn reset(
    State(state): State<WebState>,
    user: SignedIn,
    headers: HeaderMap,
) -> Result<Response, WebError> {
    let choice = Choice {
        theme: FISH.to_owned(),
    };
    choose(State(state), user, headers, Form(choice)).await
}

#[cfg(test)]
mod tests {
    use uptimefish_core::theme::Preset;

    use super::*;

    fn acme() -> ThemePack {
        ThemePack::from_brand(
            "Acme",
            Color([0xc0, 0x39, 0x2b]),
            uptimefish_core::theme::Mood::Bold,
        )
    }

    fn in_use(cards: &[Card]) -> Vec<&str> {
        cards
            .iter()
            .filter(|c| c.in_use)
            .map(|c| c.name.as_str())
            .collect()
    }

    #[test]
    fn exactly_one_theme_is_in_use_and_one_is_ticked() {
        let harbour = Preset::find("harbour").unwrap().pack();
        let mut beta = acme();
        beta.name = "Beta".into();
        for (stored, own, cards, name) in [
            (None, None, 8, "Fish"),
            (Some(harbour.clone()), None, 8, "Harbour"),
            (Some(harbour), Some(acme()), 9, "Harbour"),
            (Some(acme()), None, 9, "Acme"),
            (Some(beta), Some(acme()), 10, "Beta"),
        ] {
            let themes = Themes::read(stored, own.map(|pack| json!(pack)));
            let gallery = gallery(&themes, None, None);
            assert_eq!(gallery.len(), cards);
            assert_eq!(in_use(&gallery), [name]);
            assert_eq!(gallery.iter().filter(|c| c.checked).count(), 1);
            // Only a theme of its own that nobody uses can be deleted.
            let deletable = gallery.iter().filter(|c| !c.delete.is_empty());
            let idle = themes.own.iter().filter(|own| own.id != themes.in_use);
            assert_eq!(deletable.count(), idle.count());
        }
        let gallery = gallery(&Themes::read(None, None), None, Some("kelp"));
        assert_eq!(in_use(&gallery), ["Fish"]);
        let ticked: Vec<_> = gallery.iter().filter(|c| c.checked).collect();
        assert_eq!((ticked.len(), ticked[0].slug.as_str()), (1, "kelp"));
    }

    /// The pictures are truthful: each has its own theme's colours, corners,
    /// type and scenery.
    #[test]
    fn pictures_show_their_own_theme() {
        let sonar = Preset::find("sonar").unwrap();
        let picture = Picture::of(&sonar.pack());
        assert_eq!(picture.dark.bg, sonar.dark.bg.to_string());
        assert_eq!(picture.light.primary, sonar.light.primary.to_string());
        assert_eq!(picture.dark.card_radius, "0.0");
        assert_eq!(picture.dark.font, "font-mono");
        assert!(picture.dark.scenery);
        let harbour = Picture::of(&Preset::find("harbour").unwrap().pack());
        assert!(!harbour.dark.scenery && !harbour.light.scenery);
        // A pack that leaves a scheme out keeps the Fish look's there.
        let mut dark_only = acme();
        dark_only.light = None;
        assert_eq!(
            Picture::of(&dark_only).light.bg,
            Palette::FISH_LIGHT.bg.to_string()
        );
    }
}
