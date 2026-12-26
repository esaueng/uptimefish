//! The theme studio: the account's theme pack as a guided form, for owners
//! and admins who would rather pick colours than write JSON.
//!
//! It leads with the choices that matter: one brand colour, from which
//! [`ThemePack::from_brand`] makes both palettes, then type, corners and
//! scenery. All 21 colours of each scheme are there too, folded away under
//! "Fine-tune". The form writes the same pack as `PUT /api/v1/theme` and
//! goes through the same checks, so every problem is shown next to its
//! field, in words; [`ThemePack::repaired`] can put the colours right.
//!
//! While it is open the page previews the draft: its theme stylesheet
//! points at `/account/theme/preview.css` with the form's values, which
//! `js/theme_editor.js` keeps current as fields change. The other small
//! endpoints here answer the same script: the palettes a brand colour
//! makes, and what is wrong with a draft. None of them stores anything.
//!
//! The themes that come with Uptime Fish can be opened here as an unsaved
//! draft, previewed like any other. Saving one of the account's own themes
//! changes that theme; saving anything else makes a new one
//! ([`own_themes`](crate::own_themes)).

use std::collections::{BTreeMap, HashMap};

use askama::Template;
use axum::Form;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};
use uptimefish_api::actions;
use uptimefish_core::theme::{
    Color, FontStack, Mood, PALETTE_KEYS, PRESETS, Palette, Preset, Problem, THEME_SCHEMA,
    ThemePack,
};
use url::form_urlencoded;

use super::appearance::{self, Picture};
use super::{html, html_with};
use crate::auth::{SignedIn, is_htmx, see_other};
use crate::error::{WebError, sentence};
use crate::forms::{FieldErrors, SelectOption, options};
use crate::layout::Layout;
use crate::notice::Notice;
use crate::own_themes::{self, FISH, MAX_OWN, OwnTheme, Themes};
use crate::state::WebState;

/// Where the studio lives, and where its preview stylesheet is served.
pub(crate) const ROUTE: &str = "/account/theme";
pub(crate) const PREVIEW_ROUTE: &str = "/account/theme/preview.css";
/// The three palettes a brand colour makes.
pub(crate) const MOODS_ROUTE: &str = "/account/theme/moods";
/// What is wrong with a draft, and what would put it right.
pub(crate) const CHECK_ROUTE: &str = "/account/theme/check";
/// Opens a pasted pack as a draft.
pub(crate) const IMPORT_ROUTE: &str = "/account/theme/import";

/// One of a palette's colours, as the studio describes it.
struct Colour {
    key: &'static str,
    label: &'static str,
    hint: &'static str,
    /// What it is called as something to read words on, in a sentence.
    ground: &'static str,
}

const fn colour(
    key: &'static str,
    label: &'static str,
    hint: &'static str,
    ground: &'static str,
) -> Colour {
    Colour {
        key,
        label,
        hint,
        ground,
    }
}

/// Every colour, in the groups the studio shows them in. A test checks that
/// it lists each palette key once.
const GROUPS: [(&str, &[Colour]); 4] = [
    (
        "Page and surfaces",
        &[
            colour("bg", "Page", "Behind everything.", "the page"),
            colour("surface", "Cards", "Cards and panels.", "cards"),
            colour(
                "surface_2",
                "Raised",
                "Table headers and other raised areas.",
                "raised areas",
            ),
            colour(
                "surface_3",
                "Highest",
                "Tags, messages and the top layer.",
                "the highest areas",
            ),
            colour(
                "border",
                "Dividers",
                "Quiet lines, and empty uptime bars.",
                "empty uptime bars",
            ),
            colour(
                "border_strong",
                "Edges",
                "Around fields and buttons.",
                "edges",
            ),
        ],
    ),
    (
        "Text",
        &[
            colour("text", "Text", "Headings and body text.", "text"),
            colour(
                "text_2",
                "Second text",
                "Introductions and menus.",
                "second text",
            ),
            colour("muted", "Hints", "Hints, labels and times.", "hints"),
            colour("accent", "Links", "Links in text.", "links"),
            colour(
                "focus",
                "Focus ring",
                "Shows where the keyboard is.",
                "the focus ring",
            ),
        ],
    ),
    (
        "Buttons",
        &[
            colour(
                "primary",
                "Main button",
                "Also the current page's tab.",
                "the main button",
            ),
            colour(
                "primary_text",
                "Main button words",
                "",
                "the main button's words",
            ),
            colour("button", "Other buttons", "", "other buttons"),
            colour(
                "danger",
                "Delete button",
                "For what cannot be undone.",
                "the delete button",
            ),
            colour(
                "danger_text",
                "Delete button words",
                "",
                "the delete button's words",
            ),
        ],
    ),
    (
        "Status",
        &[
            colour("up", "Up", "", "the Up colour"),
            colour("warn", "Slow or pending", "", "the Slow colour"),
            colour("down", "Down", "", "the Down colour"),
            colour("paused", "Paused", "", "the Paused colour"),
            colour("maint", "Maintenance", "", "the Maintenance colour"),
        ],
    ),
];

/// The colour called `key`.
fn described(key: &str) -> Option<&'static Colour> {
    GROUPS
        .iter()
        .flat_map(|(_, colours)| colours.iter())
        .find(|colour| colour.key == key)
}

/// The fonts, with the Fish theme's own first.
const FONTS: [(&str, &str); 9] = [
    ("", "Same as Fish"),
    ("system", "System: your device's own"),
    ("slab", "Slab: Besley, sturdy"),
    ("serif", "Serif: Georgia"),
    ("book", "Book: a quieter serif"),
    ("rounded", "Rounded: soft and friendly"),
    ("humanist", "Humanist: warm and open"),
    ("geometric", "Geometric: clean circles"),
    ("mono", "Monospace: like a terminal"),
];

/// Corners by name, with the radius each sets: none is the Fish theme's own,
/// which are soft.
const CORNERS: [(&str, &str); 3] = [("0", "Square"), ("", "Soft"), ("14", "Round")];

/// One colour field.
pub(crate) struct ColourField {
    /// The form name, such as `dark.muted`.
    pub name: String,
    /// Its name with the scheme, for people who cannot see the columns.
    pub label: String,
    /// `Dark` or `Light`.
    pub scheme: &'static str,
    pub value: String,
    /// What the checks found wrong with it.
    pub problems: Vec<String>,
}

/// A colour in both schemes, side by side.
pub(crate) struct ColourRow {
    pub label: &'static str,
    pub hint: &'static str,
    pub fields: Vec<ColourField>,
}

pub(crate) struct ColourGroup {
    pub title: &'static str,
    pub rows: Vec<ColourRow>,
}

/// A font choice.
pub(crate) struct FontField {
    /// `body` or `headings`.
    pub name: &'static str,
    pub label: &'static str,
    /// Words to show the font with.
    pub sample: &'static str,
    pub options: Vec<SelectOption>,
}

/// A theme to start from, as a link with its main colours.
pub(crate) struct StartFrom {
    pub slug: String,
    pub name: String,
    pub picture: Picture,
    /// The draft on the page was opened from it.
    pub current: bool,
    pub in_use: bool,
}

/// Where a draft came from when it was not a theme: a brand colour, or JSON.
const BRAND: &str = "brand";
const PASTED: &str = "pasted";

/// The studio with the theme called `slug` open.
pub(crate) fn start_url(slug: &str) -> String {
    format!("{ROUTE}?start={slug}")
}

/// The stylesheet that previews `pack`.
pub(crate) fn preview_url(pack: &ThemePack) -> String {
    format!("{PREVIEW_ROUTE}?{}", Draft::from_pack(Some(pack)).query())
}

/// The orange of the fish's eye, offered as a brand colour until there is a
/// better one to offer.
const EYE: Color = Color([0xff, 0x69, 0x2e]);

/// The colour to offer as `pack`'s brand colour: its main button in the
/// light, which a theme made from a brand colour paints in it. The Fish
/// look's own button is its ink, which makes no theme to speak of.
pub(crate) fn brand_of(pack: &ThemePack) -> String {
    pack.light
        .or(pack.dark)
        .map(|palette| palette.primary)
        .filter(|colour| *colour != Palette::FISH_LIGHT.primary)
        .unwrap_or(EYE)
        .to_string()
}

/// The themes to start from: the account's own, the Fish theme and those
/// that come with Uptime Fish. `current` is the one the draft came from.
fn start_from(current: &str, themes: &Themes) -> Vec<StartFrom> {
    let entry = |slug: &str, name: &str, pack: &ThemePack| StartFrom {
        slug: slug.to_owned(),
        name: name.to_owned(),
        picture: Picture::of(pack),
        current: current == slug,
        in_use: themes.in_use == slug,
    };
    themes
        .own
        .iter()
        .map(|own| entry(&own.id, &own.pack.name, &own.pack))
        .chain([entry(FISH, "Fish", &ThemePack::fish())])
        .chain(
            PRESETS
                .iter()
                .map(|preset| entry(preset.slug, preset.name, &preset.pack())),
        )
        .collect()
}

/// A mood: how strongly the brand colour tints the pages.
struct MoodCard {
    value: &'static str,
    label: &'static str,
    hint: &'static str,
    picture: Picture,
    /// Both palettes by form field, as JSON, for the script to fill in.
    palettes: String,
    checked: bool,
}

/// The moods of one brand colour, which the page includes and the script
/// swaps when the colour changes.
#[derive(Template)]
#[template(path = "theme_moods.html")]
struct Moods {
    moods: Vec<MoodCard>,
}

/// The three moods of `brand`, with `chosen` ticked.
fn mood_cards(brand: Color, chosen: Option<Mood>) -> Vec<MoodCard> {
    Mood::ALL
        .into_iter()
        .map(|mood| {
            let pack = ThemePack::from_brand("Preview", brand, mood);
            let (label, hint) = match mood {
                Mood::Calm => ("Calm", "Nearly neutral pages"),
                Mood::Tinted => ("Tinted", "A clear hint of the colour"),
                Mood::Bold => ("Bold", "Deep, full colour"),
            };
            MoodCard {
                value: mood.as_str(),
                label,
                hint,
                picture: Picture::of(&pack),
                palettes: json!(by_field(&pack)).to_string(),
                checked: chosen == Some(mood),
            }
        })
        .collect()
}

/// `pack`'s colours by form field, such as `dark.muted`.
fn by_field(pack: &ThemePack) -> BTreeMap<String, String> {
    [("dark", pack.dark), ("light", pack.light)]
        .into_iter()
        .filter_map(|(scheme, palette)| Some((scheme, palette?)))
        .flat_map(|(scheme, palette)| {
            palette
                .entries()
                .map(|(key, colour)| (format!("{scheme}.{key}"), colour.to_string()))
        })
        .collect()
}

fn mood(name: &str) -> Option<Mood> {
    Mood::ALL.into_iter().find(|mood| mood.as_str() == name)
}

#[derive(Template)]
#[template(path = "theme_editor.html")]
struct EditorPage {
    layout: Layout,
    route: &'static str,
    preview_route: &'static str,
    check_route: &'static str,
    moods_route: &'static str,
    import_route: &'static str,
    start_from: Vec<StartFrom>,
    /// Where the draft came from, for the form to send back.
    started_from: String,
    /// The name of the account's own theme that saving changes.
    changes: Option<String>,
    /// The account's own theme with the name of a pasted one, which saving
    /// writes over.
    replaces: Option<OwnTheme>,
    /// The ready-made theme the draft came from, and the name to give it
    /// once it is changed.
    ready_made: Option<(&'static str, String)>,
    /// How many themes the account has, when that leaves no room for this
    /// draft.
    full: Option<usize>,
    theme_name: String,
    brand: String,
    moods: Vec<MoodCard>,
    fonts: Vec<FontField>,
    corners: [(&'static str, &'static str); 3],
    radius: String,
    /// Whether the sea artwork is shown, and the field's value for that.
    scenery: bool,
    scenery_value: &'static str,
    dark: bool,
    light: bool,
    groups: Vec<ColourGroup>,
    errors: FieldErrors,
    /// Problems that belong to no field.
    general: Vec<String>,
    /// The page is showing an unsaved draft.
    previewing: bool,
    /// The draft holds work that leaving would lose.
    unsaved: bool,
    /// Some field has a problem.
    has_problems: bool,
    /// Some colour has a problem, so its fields are unfolded.
    colour_problems: bool,
    /// The colours "Fix contrast for me" just changed.
    fixed: Vec<String>,
    /// A saved pack's name and JSON, for copying into a file or an agent:
    /// the account's own theme the draft came from or replaces, otherwise
    /// the one in use.
    saved_json: Option<(String, String)>,
    /// A theme is in use to reset.
    can_reset: bool,
    /// A pasted pack that could not be read, and why.
    pasted: String,
    paste_error: Option<String>,
}

/// The form's values. Colours are read only for a scheme that is ticked.
#[derive(Debug, Default, Clone)]
struct Draft {
    name: String,
    body: String,
    headings: String,
    radius: String,
    /// `off` hides the sea artwork. `on` leaves the choice out of the pack,
    /// which shows it, and `true` writes it down, as some packs do.
    scenery: String,
    dark: bool,
    light: bool,
    colours: HashMap<String, String>,
    /// The brand colour and mood last used, as typed: not part of the pack.
    brand: String,
    mood: String,
    /// "Fix contrast for me" was pressed instead of Save.
    fix: bool,
    /// The draft is not the stored pack: it came back with problems, or
    /// was opened from a theme to start from.
    preview: bool,
    /// The draft holds changes somebody made by hand.
    unsaved: bool,
    /// Where the draft came from: a theme's slug, [`BRAND`] or [`PASTED`].
    started_from: String,
    /// The slug of the account's own theme that a pasted one has the name
    /// of, once the page has said that saving writes over it.
    replaces: String,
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
                // The switch sends `off` before its own value, so the last
                // one counts.
                "scenery" => draft.scenery = value,
                "brand" => draft.brand = value,
                "mood" => draft.mood = value,
                "fix" => draft.fix = !value.is_empty(),
                "dark" => draft.dark = !value.is_empty(),
                "light" => draft.light = !value.is_empty(),
                "started_from" => draft.started_from = value,
                "replaces" => draft.replaces = value,
                _ if key.starts_with("dark.") || key.starts_with("light.") => {
                    draft.colours.insert(key, value);
                }
                _ => {}
            }
        }
        draft
    }

    /// The unsaved draft of a theme to start from, by its slug.
    fn start_from(slug: &str, themes: &Themes) -> Option<Self> {
        let mut draft = match slug {
            FISH => Self::from_pack(None),
            _ => Self::from_pack(Some(&themes.pack(slug)?)),
        };
        draft.preview = true;
        slug.clone_into(&mut draft.started_from);
        Some(draft)
    }

    /// The theme in use, unchanged.
    fn in_use(themes: &Themes) -> Self {
        let mut draft = Self::from_pack(themes.stored.as_ref());
        draft.started_from.clone_from(&themes.in_use);
        draft
    }

    /// The account's own theme that saving the draft changes or replaces;
    /// `None` when it makes a new one.
    fn target<'a>(&self, themes: &'a Themes) -> Option<&'a OwnTheme> {
        themes.own(&self.started_from).or_else(|| {
            themes
                .named(&self.name)
                .filter(|own| self.started_from == PASTED && own.id == self.replaces)
        })
    }

    /// The unsaved draft of a theme made from a brand colour, or `None` when
    /// it is not a colour. The mood is Tinted unless it is one of the others.
    fn from_brand(brand: &str, mood_name: &str) -> Option<Self> {
        let colour: Color = brand.trim().parse().ok()?;
        let mood = mood(mood_name).unwrap_or_default();
        let mut draft = Self::from_pack(Some(&ThemePack::from_brand("", colour, mood)));
        draft.brand = colour.to_string();
        draft.mood = mood.as_str().to_owned();
        draft.preview = true;
        BRAND.clone_into(&mut draft.started_from);
        Some(draft)
    }

    /// The draft of a stored pack, or of the Fish theme when there is none.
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
        draft.scenery = match pack_or_fish.scenery {
            None => "on",
            Some(true) => "true",
            Some(false) => "off",
        }
        .to_owned();
        draft.brand = brand_of(pack_or_fish);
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

    /// The colour the form gives for `scheme.key`, or the Fish theme's.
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
        match self.scenery.as_str() {
            "off" => {
                pack.insert("scenery".into(), json!(false));
            }
            "true" => {
                pack.insert("scenery".into(), json!(true));
            }
            _ => {}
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

    /// The draft with readable colours, and the form fields that changed,
    /// or `None` when some value is not even a colour.
    fn repaired(&self) -> Option<(Self, BTreeMap<String, String>)> {
        let mut value = self.pack();
        value["name"] = json!("Preview");
        // A radius the checks refuse is no reason not to fix the colours.
        if let Some(pack) = value.as_object_mut() {
            pack.remove("radius");
            pack.remove("fonts");
        }
        let (pack, _) = ThemePack::from_json(value).ok()?.repaired();
        let mut draft = self.clone();
        let mut changed = BTreeMap::new();
        for (field, colour) in by_field(&pack) {
            let (scheme, key) = field.split_once('.')?;
            if !self.colour(scheme, key).eq_ignore_ascii_case(&colour) {
                draft.colours.insert(field.clone(), colour.clone());
                changed.insert(field, colour);
            }
        }
        Some((draft, changed))
    }

    /// The query string that previews this draft.
    fn query(&self) -> String {
        let mut query = form_urlencoded::Serializer::new(String::new());
        query.append_pair("name", &self.name);
        query.append_pair("body", &self.body);
        query.append_pair("headings", &self.headings);
        query.append_pair("radius", &self.radius);
        query.append_pair("scenery", &self.scenery);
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

/// The Fish theme's colour for `scheme.key`.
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

/// The studio for `draft`, with `problems` shown by their fields.
fn editor(user: &SignedIn, draft: &Draft, problems: &[Problem], themes: &Themes) -> EditorPage {
    let mut errors = FieldErrors::default();
    let mut general = Vec::new();
    for problem in problems {
        match problem.path.as_str() {
            "name" => errors.add("name", sentence(&problem.message)),
            "radius" => errors.add("radius", sentence(&problem.message)),
            "fonts.body" => errors.add("body", sentence(&problem.message)),
            "fonts.headings" => errors.add("headings", sentence(&problem.message)),
            path if path.starts_with("dark.") || path.starts_with("light.") => {}
            _ => general.push(problem.to_string()),
        }
    }
    let mut by_colour = colour_problems(problems);
    let colour_problems = !by_colour.is_empty();
    let has_problems = colour_problems || !errors.is_empty() || !general.is_empty();
    let groups = GROUPS
        .iter()
        .map(|(title, colours)| ColourGroup {
            title,
            rows: colours
                .iter()
                .map(|colour| ColourRow {
                    label: colour.label,
                    hint: colour.hint,
                    fields: [("dark", "Dark"), ("light", "Light")]
                        .into_iter()
                        .map(|(scheme, title)| {
                            let name = format!("{scheme}.{}", colour.key);
                            ColourField {
                                label: format!("{}, {scheme}", colour.label),
                                scheme: title,
                                value: draft.colour(scheme, colour.key),
                                problems: by_colour.remove(&name).unwrap_or_default(),
                                name,
                            }
                        })
                        .collect(),
                })
                .collect(),
        })
        .collect();
    // Preview the draft when it passes; otherwise keep the account's saved
    // theme, as the script does while editing.
    let mut layout = Layout::signed_in("Theme studio", "appearance", user);
    if draft.preview_pack().is_ok() {
        layout.theme_css = Some(format!("{PREVIEW_ROUTE}?{}", draft.query()));
    }
    let brand = draft.brand.parse::<Color>().unwrap_or(EYE);
    let replaces = (draft.started_from == PASTED)
        .then(|| themes.own(&draft.replaces))
        .flatten();
    let target = draft.target(themes);
    let copied = themes.own(&draft.started_from).or(replaces);
    EditorPage {
        layout,
        route: ROUTE,
        preview_route: PREVIEW_ROUTE,
        check_route: CHECK_ROUTE,
        moods_route: MOODS_ROUTE,
        import_route: IMPORT_ROUTE,
        start_from: start_from(&draft.started_from, themes),
        started_from: draft.started_from.clone(),
        changes: themes
            .own(&draft.started_from)
            .map(|own| own.pack.name.clone()),
        replaces: replaces.cloned(),
        ready_made: Preset::find(&draft.started_from)
            .map(|preset| (preset.name, themes.name_for_version_of(preset.name))),
        full: (target.is_none() && themes.is_full()).then_some(themes.own.len()),
        theme_name: draft.name.clone(),
        brand: brand.to_string(),
        moods: mood_cards(brand, mood(&draft.mood)),
        fonts: vec![
            FontField {
                name: "headings",
                label: "Headings",
                sample: "Calm waters",
                options: options(&FONTS, &draft.headings),
            },
            FontField {
                name: "body",
                label: "Everything else",
                sample: "Orders API answered in 127 ms, 2 minutes ago.",
                options: options(&FONTS, &draft.body),
            },
        ],
        corners: CORNERS,
        radius: draft.radius.clone(),
        scenery: draft.scenery != "off",
        scenery_value: if draft.scenery == "true" {
            "true"
        } else {
            "on"
        },
        dark: draft.dark,
        light: draft.light,
        groups,
        errors,
        general,
        previewing: draft.preview,
        unsaved: draft.unsaved,
        has_problems,
        colour_problems,
        fixed: Vec::new(),
        saved_json: copied
            .map(|own| &own.pack)
            .or(themes.stored.as_ref())
            .and_then(|pack| Some((pack.name.clone(), serde_json::to_string_pretty(pack).ok()?))),
        can_reset: themes.stored.is_some(),
        pasted: String::new(),
        paste_error: None,
    }
}

/// The problems with colours in words, by form field.
///
/// The checks report every pair of colours on its own, which suits a tool:
/// "text #3a5a6a on dark.bg (#052939) is 2.10:1; it needs at least 4.5:1",
/// and again for each background. A person needs one line per colour, so
/// pairs that need the same contrast are gathered into one, with the lowest.
fn colour_problems(problems: &[Problem]) -> BTreeMap<String, Vec<String>> {
    /// The pairs of one colour that need the same contrast.
    struct Gathered<'a> {
        needs: &'a str,
        lowest: f64,
        on: Vec<String>,
        /// Whether the colour is lighter than what it is on.
        lighter: bool,
    }
    let mut pairs: BTreeMap<&str, Vec<Gathered<'_>>> = BTreeMap::new();
    let mut words: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for problem in problems {
        let path = problem.path.as_str();
        if !path.starts_with("dark.") && !path.starts_with("light.") {
            continue;
        }
        let Some(pair) = Pair::read(&problem.message) else {
            words
                .entry(path.to_owned())
                .or_default()
                .push(sentence(&problem.message));
            continue;
        };
        let gathered = pairs.entry(path).or_default();
        match gathered.iter_mut().find(|g| g.needs == pair.needs) {
            Some(same) => {
                same.lowest = same.lowest.min(pair.ratio);
                if !same.on.contains(&pair.on) {
                    same.on.push(pair.on);
                }
            }
            None => gathered.push(Gathered {
                needs: pair.needs,
                lowest: pair.ratio,
                on: vec![pair.on],
                lighter: pair.lighter,
            }),
        }
    }
    for (path, gathered) in pairs {
        // The page's own colour is what everything else is measured
        // against, so changing it is not the way out.
        let way_out = |lighter: bool| match (path.ends_with(".bg"), lighter) {
            (true, _) => "",
            (false, true) => " Try a lighter colour.",
            (false, false) => " Try a darker colour.",
        };
        words
            .entry(path.to_owned())
            .or_default()
            .extend(gathered.iter().map(|g| {
                // Rounded down, so 4.47 does not read as the 4.5 it needs.
                format!(
                    "Hard to {} on {}: contrast is {:.1} and needs {}.{}",
                    if g.needs == "3" { "see" } else { "read" },
                    list(&g.on),
                    (g.lowest * 10.0).floor() / 10.0,
                    g.needs,
                    way_out(g.lighter),
                )
            }));
    }
    words
}

/// One contrast the checks report.
struct Pair<'a> {
    on: String,
    ratio: f64,
    needs: &'a str,
    lighter: bool,
}

impl<'a> Pair<'a> {
    /// Reads a message of the contrast checks, or `None` for any other.
    fn read(message: &'a str) -> Option<Self> {
        let (what, rest) = message.split_once(" on ")?;
        let (ground, rest) = rest.split_once(") is ")?;
        let (ground, ground_colour) = ground.rsplit_once(" (")?;
        let (ratio, rest) = rest.split_once(":1; it needs at least ")?;
        let colour: Color = what.rsplit_once(' ')?.1.parse().ok()?;
        let ground_colour: Color = ground_colour.parse().ok()?;
        let on = match ground.strip_prefix("the ") {
            // "the up tint over dark.surface": what badges and notices sit on.
            Some(tint) => format!("{} badges", described(tint.split(' ').next()?)?.label),
            None => described(ground.split_once('.')?.1)?.ground.to_owned(),
        };
        Some(Self {
            on,
            ratio: ratio.parse().ok()?,
            needs: rest.strip_suffix(":1")?,
            lighter: colour.luminance() >= ground_colour.luminance(),
        })
    }
}

/// "the page, cards and tags"
fn list(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [first @ .., last] => format!("{} and {last}", first.join(", ")),
    }
}

/// A form field's colour in words, such as "Hints (dark)".
fn field_words(field: &str) -> String {
    field
        .split_once('.')
        .and_then(|(scheme, key)| Some(format!("{} ({scheme})", described(key)?.label)))
        .unwrap_or_else(|| field.to_owned())
}

/// `GET /account/theme`: the studio, filled from the stored pack or the
/// Fish theme's colours. `?start=` opens a theme to start from and
/// `?brand=` with `?mood=` one made from a brand colour, as an unsaved
/// draft. Owners and admins only.
pub(crate) async fn show(
    State(state): State<WebState>,
    user: SignedIn,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let themes = Themes::load(&state, user.account()).await?;
    let start = pairs
        .iter()
        .find_map(|(key, value)| (key == "start").then_some(value.as_str()))
        .filter(|slug| *slug != themes.in_use);
    let asked = Draft::from_pairs(pairs.clone());
    let draft = start
        .and_then(|slug| Draft::start_from(slug, &themes))
        .or_else(|| Draft::from_brand(&asked.brand, &asked.mood))
        .unwrap_or_else(|| Draft::in_use(&themes));
    html(&editor(&user, &draft, &[], &themes))
}

/// `POST /account/theme`: checks the draft, stores it and puts it in use, or
/// shows every problem by its field. A theme that is not ready-made changes
/// the account's own one it was opened from, or joins them. With `fix`,
/// puts the draft's colours right and shows it again instead of storing it.
/// Owners and admins only.
pub(crate) async fn save(
    State(state): State<WebState>,
    user: SignedIn,
    headers: HeaderMap,
    Form(pairs): Form<Vec<(String, String)>>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let mut draft = Draft::from_pairs(pairs);
    draft.preview = true;
    draft.unsaved = true;
    let _writing = own_themes::writing().await;
    let mut themes = Themes::load(&state, user.account()).await?;
    if draft.fix
        && let Some((repaired, changed)) = draft.repaired()
    {
        let mut page = editor(&user, &repaired, &[], &themes);
        page.fixed = changed
            .iter()
            .map(|(field, colour)| format!("{} is now {colour}", field_words(field)))
            .collect();
        return html(&page);
    }
    let target = draft.target(&themes).map(|own| own.id.clone());
    let parsed = ThemePack::parse(draft.pack());
    let own = !parsed
        .as_ref()
        .is_ok_and(|pack| own_themes::ready_made(pack).is_some());
    let refused = own
        .then(|| {
            themes
                .name_taken(&draft.name, target.as_deref())
                .or_else(|| (target.is_none() && themes.is_full()).then(no_room))
        })
        .flatten();
    let mut problems = parsed.as_ref().err().cloned().unwrap_or_default();
    problems.extend(refused.map(|message| Problem {
        path: "name".into(),
        message,
    }));
    match parsed {
        Ok(pack) if problems.is_empty() => {
            let value = json!(pack);
            match &target {
                _ if !own => {}
                Some(id) => {
                    themes.put(Some(id), pack);
                }
                None => themes.add(pack)?,
            }
            // The list first: if the second write fails, nothing is lost.
            themes.keep(&state, &user).await?;
            actions::set_account_theme(state.api(), &user, value).await?;
            Ok(
                Notice::good("Theme saved. Everyone in the account sees it now.")
                    .link("Back to Appearance", appearance::ROUTE.to_owned())
                    .waiting(&state, see_other(&headers, ROUTE)),
            )
        }
        _ => html_with(
            StatusCode::UNPROCESSABLE_ENTITY,
            &editor(&user, &draft, &problems, &themes),
        ),
    }
}

/// Why one more theme is refused.
fn no_room() -> String {
    format!(
        "An account can have {MAX_OWN} themes of its own, and yours has that many. Delete one in \
         Appearance, then save this one."
    )
}

/// A pasted theme pack.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(default)]
pub(crate) struct Pasted {
    json: String,
}

/// `POST /account/theme/import`: opens a pasted pack as an unsaved draft,
/// with whatever is wrong with its colours shown by their fields. What
/// cannot be read is said beside it, and the draft on the page stays. Stores
/// nothing. Owners and admins only.
pub(crate) async fn import(
    State(state): State<WebState>,
    user: SignedIn,
    headers: HeaderMap,
    Form(pasted): Form<Pasted>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let themes = Themes::load(&state, user.account()).await?;
    let read = serde_json::from_str::<Value>(&pasted.json)
        .map_err(|_| "That is not JSON. Copy the whole theme, from { to }.".to_owned())
        .and_then(|value| {
            ThemePack::from_json(value)
                .map_err(|problem| format!("That is not a theme Uptime Fish can read: {problem}."))
        });
    match read {
        Ok(pack) => {
            let mut draft = Draft::from_pack(Some(&pack));
            draft.preview = true;
            draft.unsaved = true;
            PASTED.clone_into(&mut draft.started_from);
            if let Some(own) = themes.named(&pack.name) {
                draft.replaces.clone_from(&own.id);
            }
            let problems = pack.validate();
            let status = if problems.is_empty() {
                StatusCode::OK
            } else {
                StatusCode::UNPROCESSABLE_ENTITY
            };
            html_with(status, &editor(&user, &draft, &problems, &themes))
        }
        Err(message) => {
            let mut page = editor(&user, &Draft::in_use(&themes), &[], &themes);
            page.pasted = pasted.json;
            page.paste_error = Some(message);
            let mut response = html_with(StatusCode::UNPROCESSABLE_ENTITY, &page)?;
            if is_htmx(&headers) {
                // Only this part of the page, so the draft above it stays.
                for (name, value) in [
                    ("hx-retarget", "#studio-files"),
                    ("hx-reselect", "#studio-files"),
                    ("hx-reswap", "outerHTML"),
                ] {
                    response
                        .headers_mut()
                        .insert(name, HeaderValue::from_static(value));
                }
            }
            Ok(response)
        }
    }
}

/// `GET /account/theme/preview.css`: the stylesheet of the draft in the
/// query, or of the ready-made theme `?start=` names, for previews. A draft
/// that fails the checks gets an empty 422, which the scripts take as "keep
/// the last preview". Owners and admins only, and never cached.
pub(crate) async fn preview_css(
    user: SignedIn,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let start = pairs
        .iter()
        .find_map(|(key, value)| (key == "start").then_some(value));
    let pack = match start {
        Some(slug) => Preset::find(slug).map(Preset::pack),
        None => Draft::from_pairs(pairs).preview_pack().ok(),
    };
    let (status, css) = match pack {
        Some(pack) => (StatusCode::OK, pack.css()),
        None => (StatusCode::UNPROCESSABLE_ENTITY, String::new()),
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

/// `GET /account/theme/moods?brand=&mood=`: the themes a brand colour
/// makes, as the studio's three cards, with Tinted ticked unless another is
/// asked for. 422 for anything but a colour. Owners and admins only.
pub(crate) async fn moods(
    user: SignedIn,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let asked = Draft::from_pairs(pairs);
    let Ok(brand) = asked.brand.trim().parse::<Color>() else {
        return Ok(StatusCode::UNPROCESSABLE_ENTITY.into_response());
    };
    html(&Moods {
        moods: mood_cards(brand, Some(mood(&asked.mood).unwrap_or_default())),
    })
}

/// `GET /account/theme/check`: what is wrong with the draft in the query, in
/// words by form field, and the colours that would put it right, as JSON
/// for the studio's script. The name is left out: a theme is named last.
/// Owners and admins only.
pub(crate) async fn check(
    user: SignedIn,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let draft = Draft::from_pairs(pairs);
    let problems = draft.preview_pack().err().unwrap_or_default();
    let mut words = colour_problems(&problems);
    for problem in &problems {
        let field = match problem.path.as_str() {
            "radius" => "radius",
            "fonts.body" => "body",
            "fonts.headings" => "headings",
            _ => continue,
        };
        words
            .entry(field.to_owned())
            .or_default()
            .push(sentence(&problem.message));
    }
    let fixes = draft
        .repaired()
        .map(|(_, changed)| changed)
        .unwrap_or_default();
    Ok(axum::Json(json!({ "problems": words, "fixes": fixes })).into_response())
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
        // Colours the form leaves out keep the Fish theme's.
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
        let mut themes = Themes::read(None, None);
        for preset in &PRESETS {
            let draft = Draft::start_from(preset.slug, &themes).unwrap();
            assert!(draft.preview && draft.dark && draft.light);
            assert_eq!(draft.started_from, preset.slug);
            assert_eq!(draft.pack(), serde_json::to_value(preset.pack()).unwrap());
            assert!(draft.preview_pack().is_ok(), "{}", preset.name);
            assert!(draft.target(&themes).is_none());
        }
        let fish = Draft::start_from(FISH, &themes).unwrap();
        assert_eq!(fish.pack(), Draft::from_pack(None).pack());
        assert!(fish.preview);
        assert!(Draft::start_from("nope", &themes).is_none());

        let acme = themes.put(None, ThemePack::from_brand("Acme", EYE, Mood::Bold));
        let draft = Draft::start_from(&acme, &themes).unwrap();
        assert_eq!(draft.name, "Acme");
        assert_eq!(draft.target(&themes).map(|own| &own.id), Some(&acme));

        let list = start_from("kelp", &themes);
        assert_eq!(list.len(), PRESETS.len() + 2);
        assert_eq!(
            (list[0].slug.as_str(), list[1].slug.as_str()),
            (acme.as_str(), FISH)
        );
        let current: Vec<_> = list.iter().filter(|t| t.current).map(|t| &t.slug).collect();
        assert_eq!(current, ["kelp"]);
        let in_use: Vec<_> = list.iter().filter(|t| t.in_use).map(|t| &t.slug).collect();
        assert_eq!(in_use, [FISH]);
    }

    /// A pasted theme replaces the one with its name only while it has that
    /// name, and only once the page has said so.
    #[test]
    fn a_pasted_theme_replaces_only_what_the_page_named() {
        let mut themes = Themes::read(None, None);
        let acme = themes.put(None, ThemePack::from_brand("Acme", EYE, Mood::Bold));
        let target = |name: &str, from: &str, replaces: &str| {
            let draft = Draft::from_pairs(pairs(&[
                ("name", name),
                ("started_from", from),
                ("replaces", replaces),
            ]));
            draft.target(&themes).is_some()
        };
        assert!(target("Acme", PASTED, &acme));
        assert!(!target("Acme", PASTED, ""));
        assert!(!target("Acme 2", PASTED, &acme));
        assert!(!target("Acme", BRAND, &acme));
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

    #[test]
    fn every_colour_is_described_once() {
        let mut keys: Vec<_> = GROUPS
            .iter()
            .flat_map(|(_, colours)| colours.iter().map(|c| c.key))
            .collect();
        let mut all = PALETTE_KEYS.to_vec();
        keys.sort_unstable();
        all.sort_unstable();
        assert_eq!(keys, all);
        assert!(
            FontStack::ALL
                .iter()
                .all(|font| { FONTS.iter().any(|(value, _)| *value == font.as_str()) })
        );
    }

    #[test]
    fn scenery_reads_back_as_it_was() {
        for scenery in [None, Some(true), Some(false)] {
            let mut pack = ThemePack::fish();
            pack.scenery = scenery;
            let draft = Draft::from_pack(Some(&pack));
            assert_eq!(draft.pack(), json!(pack));
        }
        // The switch sends `off` and then its own value when it is on.
        let on = Draft::from_pairs(pairs(&[("scenery", "off"), ("scenery", "on")]));
        assert!(on.pack().get("scenery").is_none());
        let off = Draft::from_pairs(pairs(&[("scenery", "off")]));
        assert_eq!(off.pack()["scenery"], false);
    }

    /// Every message the contrast checks write is understood: nobody is
    /// shown a field's name in the pack, such as `dark.surface_2`.
    #[test]
    fn contrast_problems_are_put_in_words() {
        let same = |hex: &str| {
            let mut draft = Draft::from_pack(None);
            draft.dark = true;
            draft.light = true;
            for colour in draft.colours.values_mut() {
                hex.clone_into(colour);
            }
            draft.preview_pack().unwrap_err()
        };
        for hex in ["#777777", "#000000"] {
            let problems = same(hex);
            assert!(problems.len() > 100);
            for (field, words) in colour_problems(&problems) {
                for word in words {
                    assert!(!word.contains("dark.") && !word.contains('_'), "{word}");
                    assert!(
                        word.starts_with("Hard to ") || word.contains("needs a background"),
                        "{field}: {word}"
                    );
                }
            }
        }
        let mut draft = Draft::from_pack(None);
        draft.dark = true;
        draft.colours.insert("dark.muted".into(), "#3a5a6a".into());
        let words = colour_problems(&draft.preview_pack().unwrap_err());
        assert_eq!(words.keys().collect::<Vec<_>>(), ["dark.muted"]);
        assert_eq!(
            words["dark.muted"],
            [
                "Hard to read on the page, cards, raised areas, the highest areas and other \
                 buttons: contrast is 1.3 and needs 4.5. Try a lighter colour."
            ]
        );
    }

    #[test]
    fn a_draft_is_repaired_only_where_it_fails() {
        let mut draft = Draft::from_pack(None);
        draft.dark = true;
        draft.radius = "99".into();
        assert!(draft.repaired().unwrap().1.is_empty());
        draft.colours.insert("dark.muted".into(), "#3A5A6A".into());
        let (repaired, changed) = draft.repaired().unwrap();
        assert_eq!(changed.keys().collect::<Vec<_>>(), ["dark.muted"]);
        assert_eq!(repaired.radius, "99", "left for the person to settle");
        let mut fine = repaired;
        fine.radius = String::new();
        assert!(fine.preview_pack().is_ok());
        draft.colours.insert("dark.muted".into(), "teal".into());
        assert!(draft.repaired().is_none());
    }

    #[test]
    fn a_brand_colour_opens_as_a_draft() {
        let draft = Draft::from_brand("#C0392B", "bold").unwrap();
        assert!(draft.dark && draft.light && draft.preview);
        assert_eq!(draft.mood, "bold");
        assert!(draft.preview_pack().is_ok());
        assert_eq!(Draft::from_brand("#c0392b", "loud").unwrap().mood, "tinted");
        assert!(Draft::from_brand("red", "bold").is_none());
    }
}
