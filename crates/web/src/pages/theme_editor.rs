//! The theme editor: the account's theme pack as a form, for owners and
//! admins who would rather pick colours than write JSON.
//!
//! The form writes the same pack as `PUT /api/v1/theme` and goes through
//! the same checks, so every problem is shown next to its field. While it
//! is open the page previews the draft: its theme stylesheet points at
//! `/account/theme/preview.css` with the form's values, which
//! `js/theme_editor.js` keeps current as fields change.
//!
//! The themes that come with Uptime Fish are offered above the form:
//! choosing one opens it as an unsaved draft, previewed like any other.

use std::collections::HashMap;

use askama::Template;
use axum::Form;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};
use uptimefish_api::actions;
use uptimefish_core::theme::{
    FontStack, PALETTE_KEYS, PRESETS, Palette, Preset, Problem, THEME_SCHEMA, ThemePack,
};
use url::form_urlencoded;

use super::{html, html_with};
use crate::auth::{SignedIn, see_other};
use crate::error::WebError;
use crate::forms::{FieldErrors, SelectOption, options};
use crate::layout::Layout;
use crate::state::WebState;

/// Where the editor lives, and where its preview stylesheet is served.
pub(crate) const ROUTE: &str = "/account/theme";
pub(crate) const PREVIEW_ROUTE: &str = "/account/theme/preview.css";

/// Each colour's label and what it paints, in [`PALETTE_KEYS`] order.
const COLOURS: [(&str, &str); 21] = [
    ("Page", "Behind everything."),
    ("Cards", "Cards and panels."),
    (
        "Raised",
        "Areas raised inside cards, such as table headers.",
    ),
    ("Highest", "The current navigation entry."),
    ("Dividers", "Quiet lines, and empty uptime squares."),
    ("Control edges", "Fields and buttons."),
    ("Text", "Body text."),
    ("Secondary text", ""),
    ("Hints", "Hints and labels."),
    ("Links", ""),
    ("Focus ring", "Shows where the keyboard is."),
    ("Primary button", ""),
    ("Primary button label", ""),
    ("Secondary button", "Labelled in Text."),
    ("Danger button", "For deleting."),
    ("Danger button label", ""),
    ("Up", "Also used as text."),
    ("Degraded", "Also used as text."),
    ("Down", "Also used as text."),
    ("Paused", "Also used as text."),
    ("Maintenance", "Also used as text."),
];

/// The font choices, with the Fish look's own first.
const FONTS: [(&str, &str); 8] = [
    ("", "As the Fish look"),
    ("system", "System (the Fish look's body text)"),
    ("serif", "Serif (the Fish look's headings)"),
    ("book", "Book serif"),
    ("rounded", "Rounded"),
    ("humanist", "Humanist sans-serif"),
    ("geometric", "Geometric sans-serif"),
    ("mono", "Monospace"),
];

/// One colour field.
pub(crate) struct ColourField {
    /// The form name, such as `dark.muted`.
    pub name: String,
    pub label: &'static str,
    pub hint: &'static str,
    pub value: String,
    /// What the checks found wrong with it.
    pub problems: Vec<String>,
}

/// A font choice.
pub(crate) struct FontField {
    /// `body` or `headings`.
    pub name: &'static str,
    pub label: &'static str,
    pub options: Vec<SelectOption>,
}

/// A few of a scheme's colours, drawn as a small picture of a card.
pub(crate) struct Swatch {
    pub bg: String,
    pub surface: String,
    pub text: String,
    pub primary: String,
    pub up: String,
    pub warn: String,
    pub down: String,
}

impl Swatch {
    fn of(palette: &Palette) -> Self {
        Self {
            bg: palette.bg.to_string(),
            surface: palette.surface.to_string(),
            text: palette.text.to_string(),
            primary: palette.primary.to_string(),
            up: palette.up.to_string(),
            warn: palette.warn.to_string(),
            down: palette.down.to_string(),
        }
    }
}

/// A theme to start from: the Fish look or one that comes with Uptime
/// Fish.
pub(crate) struct StartFrom {
    pub slug: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub dark: Swatch,
    pub light: Swatch,
    /// The draft on the page was opened from it.
    pub current: bool,
}

/// The slug that starts from the Fish look's colours.
const FISH: &str = "fish";

/// The themes to start from, with `current` marked.
fn start_from(current: Option<&str>) -> Vec<StartFrom> {
    let fish = StartFrom {
        slug: FISH,
        name: "Fish",
        description: "The Uptime Fish look's own colours, to change as you like.",
        dark: Swatch::of(&Palette::FISH_DARK),
        light: Swatch::of(&Palette::FISH_LIGHT),
        current: current == Some(FISH),
    };
    std::iter::once(fish)
        .chain(PRESETS.iter().map(|preset| StartFrom {
            slug: preset.slug,
            name: preset.name,
            description: preset.description,
            dark: Swatch::of(&preset.dark),
            light: Swatch::of(&preset.light),
            current: current == Some(preset.slug),
        }))
        .collect()
}

/// One scheme's colours.
pub(crate) struct SchemeForm {
    /// `dark` or `light`.
    pub scheme: &'static str,
    pub title: &'static str,
    /// Whether the pack sets this scheme's colours at all.
    pub on: bool,
    pub colours: Vec<ColourField>,
}

#[derive(Template)]
#[template(path = "theme_editor.html")]
struct EditorPage {
    layout: Layout,
    route: &'static str,
    preview_route: &'static str,
    start_from: Vec<StartFrom>,
    theme_name: String,
    fonts: Vec<FontField>,
    radius: String,
    schemes: Vec<SchemeForm>,
    errors: FieldErrors,
    /// Problems that belong to no field.
    general: Vec<String>,
    /// The page is showing an unsaved draft.
    previewing: bool,
    /// Some field has a problem.
    has_problems: bool,
    saved: bool,
    /// The stored pack as JSON, for copying into a file or an agent.
    stored_json: Option<String>,
}

/// The form's values. Colours are read only for a scheme that is ticked.
#[derive(Debug, Default)]
struct Draft {
    name: String,
    body: String,
    headings: String,
    radius: String,
    dark: bool,
    light: bool,
    colours: HashMap<String, String>,
    /// The draft is not the stored pack: it came back with problems, or
    /// was opened from a theme to start from.
    preview: bool,
    /// The theme to start from that the draft was opened from.
    started_from: Option<&'static str>,
    saved: bool,
}

impl Draft {
    fn from_pairs(pairs: Vec<(String, String)>) -> Self {
        let mut draft = Self::default();
        for (key, value) in pairs {
            match key.as_str() {
                "name" => draft.name = value,
                "body" => draft.body = value,
                "headings" => draft.headings = value,
                "radius" => draft.radius = value,
                "dark" => draft.dark = !value.is_empty(),
                "light" => draft.light = !value.is_empty(),
                "saved" => draft.saved = true,
                _ if key.starts_with("dark.") || key.starts_with("light.") => {
                    draft.colours.insert(key, value);
                }
                _ => {}
            }
        }
        draft
    }

    /// The unsaved draft of a theme to start from, by its slug.
    fn start_from(slug: &str) -> Option<Self> {
        let (mut draft, slug) = if slug == FISH {
            (Self::from_pack(None), FISH)
        } else {
            let preset = Preset::find(slug)?;
            (Self::from_pack(Some(&preset.pack())), preset.slug)
        };
        draft.preview = true;
        draft.started_from = Some(slug);
        Some(draft)
    }

    /// The draft of a stored pack, or of the Fish look when there is none.
    fn from_pack(pack: Option<&ThemePack>) -> Self {
        let mut draft = Self::default();
        let fish = ThemePack::fish();
        let pack_or_fish = pack.unwrap_or(&fish);
        draft.name = pack.map_or_else(String::new, |p| p.name.clone());
        draft.body = pack_or_fish
            .fonts
            .body
            .map_or("", FontStack::as_str)
            .to_owned();
        draft.headings = pack_or_fish
            .fonts
            .headings
            .map_or("", FontStack::as_str)
            .to_owned();
        draft.radius = pack_or_fish
            .radius
            .map_or_else(String::new, |r| r.to_string());
        draft.dark = pack.is_some_and(|p| p.dark.is_some());
        draft.light = pack.is_some_and(|p| p.light.is_some());
        for (scheme, palette, fish) in [
            ("dark", pack.and_then(|p| p.dark), Palette::FISH_DARK),
            ("light", pack.and_then(|p| p.light), Palette::FISH_LIGHT),
        ] {
            for (key, color) in palette.unwrap_or(fish).entries() {
                draft
                    .colours
                    .insert(format!("{scheme}.{key}"), color.to_string());
            }
        }
        draft
    }

    /// The colour the form gives for `scheme.key`, or the Fish look's.
    fn colour(&self, scheme: &str, key: &str) -> String {
        self.colours
            .get(&format!("{scheme}.{key}"))
            .cloned()
            .unwrap_or_else(|| fish_colour(scheme, key))
    }

    /// The pack as JSON, exactly as the form gives it, for the checks.
    fn pack(&self) -> Value {
        let mut pack = Map::new();
        pack.insert("schema".into(), json!(THEME_SCHEMA));
        // As typed, as the API stores it: the checks refuse a blank name.
        pack.insert("name".into(), json!(self.name));
        let mut fonts = Map::new();
        for (key, value) in [("body", &self.body), ("headings", &self.headings)] {
            if !value.is_empty() {
                fonts.insert(key.into(), json!(value));
            }
        }
        if !fonts.is_empty() {
            pack.insert("fonts".into(), Value::Object(fonts));
        }
        // Typed as text, so a malformed number reaches the checks rather
        // than arriving blank and clearing the radius.
        let radius = self.radius.trim();
        if !radius.is_empty() {
            let radius = radius
                .parse::<u64>()
                .map_or_else(|_| json!(radius), |n| json!(n));
            pack.insert("radius".into(), radius);
        }
        for (scheme, on) in [("dark", self.dark), ("light", self.light)] {
            if on {
                let palette: Map<String, Value> = PALETTE_KEYS
                    .iter()
                    .map(|key| ((*key).to_owned(), json!(self.colour(scheme, key))))
                    .collect();
                pack.insert(scheme.into(), Value::Object(palette));
            }
        }
        Value::Object(pack)
    }

    /// The draft as a pack to preview, when it passes the checks. Its name
    /// does not matter here, so a new theme previews before it is named.
    /// A draft that fails is not previewed: its colours could hide the very
    /// messages that say what is wrong.
    fn preview_pack(&self) -> Result<ThemePack, Vec<Problem>> {
        let mut value = self.pack();
        value["name"] = json!("Preview");
        ThemePack::parse(value)
    }

    /// The query string that previews this draft.
    fn query(&self) -> String {
        let mut query = form_urlencoded::Serializer::new(String::new());
        query.append_pair("name", &self.name);
        query.append_pair("body", &self.body);
        query.append_pair("headings", &self.headings);
        query.append_pair("radius", &self.radius);
        for (scheme, on) in [("dark", self.dark), ("light", self.light)] {
            if on {
                query.append_pair(scheme, "on");
                for key in PALETTE_KEYS {
                    query.append_pair(&format!("{scheme}.{key}"), &self.colour(scheme, key));
                }
            }
        }
        query.finish()
    }
}

/// The Fish look's colour for `scheme.key`.
fn fish_colour(scheme: &str, key: &str) -> String {
    let palette = if scheme == "light" {
        Palette::FISH_LIGHT
    } else {
        Palette::FISH_DARK
    };
    palette
        .entries()
        .iter()
        .find(|(k, _)| *k == key)
        .map_or_else(String::new, |(_, c)| c.to_string())
}

/// The editor for `draft`, with `problems` shown by their fields.
fn editor(
    user: &SignedIn,
    draft: &Draft,
    problems: Vec<Problem>,
    stored: Option<&ThemePack>,
) -> EditorPage {
    let mut errors = FieldErrors::default();
    let mut general = Vec::new();
    let mut by_colour: HashMap<String, Vec<String>> = HashMap::new();
    for problem in problems {
        match problem.path.as_str() {
            "name" => errors.add("name", sentence(&problem.message)),
            "radius" => errors.add("radius", sentence(&problem.message)),
            "fonts.body" => errors.add("body", sentence(&problem.message)),
            "fonts.headings" => errors.add("headings", sentence(&problem.message)),
            path if path.starts_with("dark.") || path.starts_with("light.") => by_colour
                .entry(path.to_owned())
                .or_default()
                .push(sentence(&problem.message)),
            _ => general.push(problem.to_string()),
        }
    }
    let schemes: Vec<SchemeForm> = [
        ("dark", "Dark colours", draft.dark),
        ("light", "Light colours", draft.light),
    ]
    .into_iter()
    .map(|(scheme, title, on)| SchemeForm {
        scheme,
        title,
        on,
        colours: PALETTE_KEYS
            .iter()
            .zip(COLOURS)
            .map(|(key, (label, hint))| {
                let name = format!("{scheme}.{key}");
                ColourField {
                    value: draft.colour(scheme, key),
                    problems: by_colour.remove(&name).unwrap_or_default(),
                    name,
                    label,
                    hint,
                }
            })
            .collect(),
    })
    .collect();
    let has_problems = !errors.is_empty()
        || !general.is_empty()
        || schemes
            .iter()
            .any(|s: &SchemeForm| s.colours.iter().any(|c| !c.problems.is_empty()));
    // Preview the draft when it passes; otherwise keep the account's saved
    // theme, as the script does while editing.
    let mut layout = Layout::signed_in("Theme", "account", user);
    if draft.preview_pack().is_ok() {
        layout.theme_css = Some(format!("{PREVIEW_ROUTE}?{}", draft.query()));
    }
    EditorPage {
        layout,
        route: ROUTE,
        preview_route: PREVIEW_ROUTE,
        start_from: start_from(draft.started_from),
        theme_name: draft.name.clone(),
        fonts: vec![
            FontField {
                name: "body",
                label: "Body font",
                options: options(&FONTS, &draft.body),
            },
            FontField {
                name: "headings",
                label: "Heading font",
                options: options(&FONTS, &draft.headings),
            },
        ],
        radius: draft.radius.clone(),
        schemes,
        errors,
        general,
        previewing: draft.preview,
        has_problems,
        saved: draft.saved,
        stored_json: stored.and_then(|p| serde_json::to_string_pretty(p).ok()),
    }
}

/// A validator message as a sentence for a form.
fn sentence(message: &str) -> String {
    let mut chars = message.chars();
    let mut out: String = chars
        .next()
        .map(|c| c.to_uppercase().chain(chars).collect())
        .unwrap_or_default();
    if !out.ends_with('.') {
        out.push('.');
    }
    out
}

/// `GET /account/theme`: the editor, filled from the stored pack or the
/// Fish look's colours, or with `?start=` a theme to start from, as an
/// unsaved draft. Owners and admins only.
pub(crate) async fn show(
    State(state): State<WebState>,
    user: SignedIn,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let stored = actions::account_theme(state.api(), user.account()).await?;
    let start = pairs
        .iter()
        .find_map(|(key, value)| (key == "start").then_some(value.as_str()));
    let mut draft = start
        .and_then(Draft::start_from)
        .unwrap_or_else(|| Draft::from_pack(stored.as_ref()));
    // Only the saved theme was saved: a theme just opened to start from
    // is not, whatever the link says.
    draft.saved = draft.started_from.is_none() && Draft::from_pairs(pairs).saved;
    html(&editor(&user, &draft, Vec::new(), stored.as_ref()))
}

/// `POST /account/theme`: checks the draft and stores it, or shows every
/// problem by its field. Owners and admins only.
pub(crate) async fn save(
    State(state): State<WebState>,
    user: SignedIn,
    headers: HeaderMap,
    Form(pairs): Form<Vec<(String, String)>>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let draft = Draft::from_pairs(pairs);
    match ThemePack::parse(draft.pack()) {
        Ok(_) => {
            actions::set_account_theme(state.api(), &user, draft.pack()).await?;
            Ok(see_other(&headers, &format!("{ROUTE}?saved=1")))
        }
        Err(problems) => {
            let stored = actions::account_theme(state.api(), user.account()).await?;
            let mut draft = draft;
            draft.preview = true;
            html_with(
                StatusCode::UNPROCESSABLE_ENTITY,
                &editor(&user, &draft, problems, stored.as_ref()),
            )
        }
    }
}

/// `GET /account/theme/preview.css`: the stylesheet of the draft in the
/// query, for the editor's preview. A draft that fails the checks gets an
/// empty 422, which the editor's script takes as "keep the last preview".
/// Owners and admins only, and never cached.
pub(crate) async fn preview_css(
    user: SignedIn,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let (status, css) = match Draft::from_pairs(pairs).preview_pack() {
        Ok(pack) => (StatusCode::OK, pack.css()),
        Err(_) => (StatusCode::UNPROCESSABLE_ENTITY, String::new()),
    };
    Ok((
        status,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/css; charset=utf-8"),
            ),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        css,
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn a_new_draft_starts_from_the_fish_colours_and_reads_back() {
        let draft = Draft::from_pack(None);
        assert!(!draft.dark && !draft.light);
        assert_eq!(draft.colour("dark", "bg"), "#052939");
        assert_eq!(draft.colour("light", "bg"), "#fdf5e4");
        let query: Vec<(String, String)> = form_urlencoded::parse(draft.query().as_bytes())
            .into_owned()
            .collect();
        let again = Draft::from_pairs(query);
        assert_eq!(again.pack(), draft.pack());
    }

    #[test]
    fn colours_count_only_for_a_ticked_scheme() {
        let draft = Draft::from_pairs(pairs(&[
            ("name", "Acme"),
            ("dark.bg", "#000000"),
            ("light", "on"),
            ("light.bg", "#ffffff"),
            ("radius", "4"),
            ("body", "mono"),
        ]));
        let pack = draft.pack();
        assert!(pack.get("dark").is_none());
        assert_eq!(pack["light"]["bg"], "#ffffff");
        // Colours the form leaves out keep the Fish look's.
        assert_eq!(pack["light"]["text"], "#102e39");
        assert_eq!(pack["radius"], 4);
        assert_eq!(pack["fonts"], json!({"body": "mono"}));
    }

    /// Only a draft that passes the checks is previewed, named or not; a
    /// tampered value fails them, so it never reaches a stylesheet.
    #[test]
    fn only_drafts_that_pass_are_previewed() {
        let mut fish = Draft::from_pack(None);
        fish.dark = true;
        let css = fish.preview_pack().unwrap().css();
        assert!(css.contains("--bg: #052939;"), "{css}");
        for (key, value) in [
            ("dark.bg", "red;}body{display:none"),
            ("dark.down", "#0a3142"),
            ("body", "Comic Sans"),
            ("radius", "99"),
            ("radius", "1e"),
        ] {
            let mut draft = Draft::from_pack(None);
            draft.dark = true;
            match key {
                "body" => draft.body = value.to_owned(),
                "radius" => draft.radius = value.to_owned(),
                _ => {
                    draft.colours.insert(key.to_owned(), value.to_owned());
                }
            }
            assert!(draft.preview_pack().is_err(), "{key}: {value}");
        }
    }

    #[test]
    fn a_theme_to_start_from_opens_as_an_unsaved_draft() {
        for preset in &PRESETS {
            let draft = Draft::start_from(preset.slug).unwrap();
            assert!(draft.preview && draft.dark && draft.light);
            assert_eq!(draft.started_from, Some(preset.slug));
            assert_eq!(draft.pack(), serde_json::to_value(preset.pack()).unwrap());
            assert!(draft.preview_pack().is_ok(), "{}", preset.name);
        }
        let fish = Draft::start_from(FISH).unwrap();
        assert_eq!(fish.pack(), Draft::from_pack(None).pack());
        assert!(fish.preview);
        assert!(Draft::start_from("nope").is_none());
        let list = start_from(Some("kelp"));
        assert_eq!(list.len(), PRESETS.len() + 1);
        assert_eq!(list[0].slug, FISH);
        assert_eq!(
            list.iter()
                .filter(|t| t.current)
                .map(|t| t.slug)
                .collect::<Vec<_>>(),
            ["kelp"]
        );
    }

    /// The name is stored as typed, as the API stores it.
    #[test]
    fn names_are_kept_as_typed() {
        let draft = Draft::from_pairs(pairs(&[("name", " Harbour ")]));
        assert_eq!(draft.pack()["name"], " Harbour ");
    }

    #[test]
    fn the_checks_name_each_field() {
        let draft = Draft::from_pairs(pairs(&[
            ("name", ""),
            ("dark", "on"),
            ("dark.muted", "#3a5a6a"),
        ]));
        let paths: Vec<_> = ThemePack::parse(draft.pack())
            .unwrap_err()
            .into_iter()
            .map(|p| p.path)
            .collect();
        assert!(paths.contains(&"name".to_owned()), "{paths:?}");
        assert!(paths.contains(&"dark.muted".to_owned()), "{paths:?}");
        assert_eq!(sentence("give the theme a name"), "Give the theme a name.");
    }
}
