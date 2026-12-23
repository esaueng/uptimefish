//! Theme packs: an account's own colours, fonts, corner radius and scenery,
//! laid over the Uptime Fish theme.
//!
//! A theme pack is data, never code. It names a fixed set of design tokens
//! (the public theming contract, version [`THEME_SCHEMA`]) and the server
//! compiles it into a small stylesheet with [`ThemePack::css`]. People and
//! agents edit the pack; templates, scripts and `app.css` stay as shipped,
//! so a themed install keeps upgrading.
//!
//! Every value is checked before it is stored: colours must be `#rrggbb`,
//! fonts come from a fixed list of stacks, and
//! [`ThemePack::validate`] holds each palette to the same WCAG contrast
//! rules the built-in looks meet (4.5:1 for text, 3:1 for graphics). A
//! pack's text never reaches the stylesheet except as a parsed colour,
//! number or one of the listed font stacks, so it cannot inject CSS.
//!
//! Nobody has to pick every colour by hand: [`ThemePack::from_brand`] makes
//! a whole pack from one brand colour, and [`ThemePack::repaired`] moves the
//! colours that fail those checks just far enough to pass.
//!
//! The JSON Schema in [`THEME_JSON_SCHEMA`] describes the same format for
//! tools and agents.

use std::fmt;
use std::str::FromStr;
use std::sync::LazyLock;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

mod generate;
mod oklch;
mod presets;
mod repair;
mod rules;

pub use generate::Mood;
pub use presets::{PRESETS, Preset};
pub use repair::Repair;

/// The theme pack format this build reads and writes.
pub const THEME_SCHEMA: u32 = 1;

/// The longest name a theme pack may have, in characters.
pub const MAX_THEME_NAME_CHARS: usize = 60;

/// The largest corner radius, in CSS pixels.
pub const MAX_RADIUS: u8 = 16;

/// The minimum contrast for text (WCAG 2 AA, 1.4.3).
pub const TEXT_CONTRAST: f64 = 4.5;

/// The minimum contrast for focus rings, edges and status glyphs (WCAG 2,
/// 1.4.11).
pub const GRAPHIC_CONTRAST: f64 = 3.0;

/// A JSON Schema (draft 2020-12) for theme packs, for tools and agents.
/// [`ThemePack::validate`] also checks what a schema cannot: contrast.
pub const THEME_JSON_SCHEMA: &str = include_str!("../theme.schema.json");

/// An account's theme: colours for dark and light, fonts, corner radius
/// and scenery. Each part is optional; what a pack leaves out keeps the Fish
/// look's value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThemePack {
    /// The format version: [`THEME_SCHEMA`].
    pub schema: u32,
    /// A name for people, such as "Acme brand".
    pub name: String,
    /// The colours used while the page is dark.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dark: Option<Palette>,
    /// The colours used while the page is light.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub light: Option<Palette>,
    #[serde(default, skip_serializing_if = "Fonts::is_empty")]
    pub fonts: Fonts,
    /// Corner radius of cards, buttons and fields, in CSS pixels, from 0
    /// (square) to [`MAX_RADIUS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub radius: Option<u8>,
    /// Whether the look's sea artwork is shown. Absent means shown; `false`
    /// hides it, for people who want a plain page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scenery: Option<bool>,
}

/// One colour scheme. Every colour is required, so the whole scheme can be
/// checked for contrast; hover and pressed shades are derived from these.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Palette {
    /// The page behind everything.
    pub bg: Color,
    /// Cards and panels.
    pub surface: Color,
    /// Raised areas inside cards, such as table headers.
    pub surface_2: Color,
    /// The highest surface, and the current navigation entry.
    pub surface_3: Color,
    /// Quiet dividers.
    pub border: Color,
    /// Field and control edges (3:1 against every background).
    pub border_strong: Color,
    /// Body text.
    pub text: Color,
    /// Secondary text.
    pub text_2: Color,
    /// Hints and labels.
    pub muted: Color,
    /// Links.
    pub accent: Color,
    /// The keyboard focus ring (3:1 against every background).
    pub focus: Color,
    /// Primary buttons.
    pub primary: Color,
    /// Labels on primary buttons.
    pub primary_text: Color,
    /// Secondary buttons, labelled in `text`.
    pub button: Color,
    /// Destructive buttons.
    pub danger: Color,
    /// Labels on destructive buttons.
    pub danger_text: Color,
    /// Up: also used as text, so 4.5:1 against every background.
    pub up: Color,
    /// Degraded.
    pub warn: Color,
    /// Down. The page colour is also written on it, so `bg` on `down`
    /// must reach 4.5:1 too.
    pub down: Color,
    /// Paused.
    pub paused: Color,
    /// In maintenance.
    pub maint: Color,
}

/// The palette's colours by name, in declaration order. The names are the
/// pack's JSON keys and the public token names.
pub const PALETTE_KEYS: [&str; 21] = [
    "bg",
    "surface",
    "surface_2",
    "surface_3",
    "border",
    "border_strong",
    "text",
    "text_2",
    "muted",
    "accent",
    "focus",
    "primary",
    "primary_text",
    "button",
    "danger",
    "danger_text",
    "up",
    "warn",
    "down",
    "paused",
    "maint",
];

/// Font choices. Only these stacks are offered: they name system fonts and
/// the one face the server hosts itself, so nothing is fetched from
/// elsewhere, and the page's Content Security Policy stays as it is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fonts {
    /// Body text, tables and controls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<FontStack>,
    /// Page and card headings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headings: Option<FontStack>,
}

impl Fonts {
    fn is_empty(&self) -> bool {
        self.body.is_none() && self.headings.is_none()
    }
}

/// A font stack: fonts that ship with common systems, or the Fish theme's
/// own heading face, which the server hosts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FontStack {
    /// The system's interface font: the Fish theme's body text.
    System,
    /// Besley, a sturdy slab serif served with the app: the Fish theme's
    /// headings.
    Slab,
    /// Georgia.
    Serif,
    /// A book serif such as Charter or Cambria.
    Book,
    /// Rounded sans-serif.
    Rounded,
    /// Humanist sans-serif such as Gill Sans or Calibri.
    Humanist,
    /// Geometric sans-serif such as Avenir or Montserrat.
    Geometric,
    /// Monospace.
    Mono,
}

impl FontStack {
    /// Every stack, for forms and documentation.
    pub const ALL: [Self; 8] = [
        Self::System,
        Self::Slab,
        Self::Serif,
        Self::Book,
        Self::Rounded,
        Self::Humanist,
        Self::Geometric,
        Self::Mono,
    ];

    /// The stack's name in a pack.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Slab => "slab",
            Self::Serif => "serif",
            Self::Book => "book",
            Self::Rounded => "rounded",
            Self::Humanist => "humanist",
            Self::Geometric => "geometric",
            Self::Mono => "mono",
        }
    }

    /// The CSS `font-family` value. All but System, Slab and Serif follow
    /// modernfontstacks.com (CC0).
    pub fn css(self) -> &'static str {
        match self {
            Self::System => {
                r#"system-ui, -apple-system, "Segoe UI", Roboto, "Helvetica Neue", Arial, "Noto Sans", sans-serif"#
            }
            Self::Slab => r#"Besley, Georgia, "Times New Roman", serif"#,
            Self::Serif => r#"Georgia, "Times New Roman", serif"#,
            Self::Book => r#"Charter, "Bitstream Charter", "Sitka Text", Cambria, serif"#,
            Self::Rounded => {
                r#"ui-rounded, "Hiragino Maru Gothic ProN", Quicksand, Comfortaa, Manjari, "Arial Rounded MT", "Arial Rounded MT Bold", Calibri, source-sans-pro, sans-serif"#
            }
            Self::Humanist => {
                r#"Seravek, "Gill Sans Nova", Ubuntu, Calibri, "DejaVu Sans", source-sans-pro, sans-serif"#
            }
            Self::Geometric => {
                r#"Avenir, Montserrat, Corbel, "URW Gothic", source-sans-pro, sans-serif"#
            }
            Self::Mono => {
                r#"ui-monospace, SFMono-Regular, "SF Mono", Menlo, Consolas, "Liberation Mono", monospace"#
            }
        }
    }
}

/// An sRGB colour, written `#rrggbb` (`#RRGGBB` is read too).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Color(pub [u8; 3]);

impl Color {
    pub const WHITE: Self = Self([0xff, 0xff, 0xff]);
    pub const BLACK: Self = Self([0, 0, 0]);

    /// The WCAG 2 relative luminance, from 0 (black) to 1 (white).
    pub fn luminance(self) -> f64 {
        let [r, g, b] = self.linear();
        0.2126 * r + 0.7152 * g + 0.0722 * b
    }

    /// The channels without their gamma, from 0 to 1. Looked up, because
    /// settling a palette compares thousands of colours.
    fn linear(self) -> [f64; 3] {
        static LINEAR: LazyLock<[f64; 256]> = LazyLock::new(|| {
            let mut table = [0.0; 256];
            for (slot, c) in table.iter_mut().zip(0_u8..=255) {
                let c = f64::from(c) / 255.0;
                // sRGB says 0.04045 where WCAG 2 says 0.03928; no byte
                // falls between them.
                *slot = if c <= 0.040_45 {
                    c / 12.92
                } else {
                    ((c + 0.055) / 1.055).powf(2.4)
                };
            }
            table
        });
        self.0.map(|c| LINEAR[usize::from(c)])
    }

    /// `amount` (0 to 1) of the way from this colour to `other`, per
    /// channel, as CSS `color-mix(in srgb, ...)` does.
    #[must_use]
    pub fn mix(self, other: Self, amount: f64) -> Self {
        let amount = amount.clamp(0.0, 1.0);
        let mut out = [0; 3];
        for (i, slot) in out.iter_mut().enumerate() {
            let from = f64::from(self.0[i]);
            let to = f64::from(other.0[i]);
            // In 0..=255 by construction, so the cast cannot truncate.
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            {
                *slot = (from + (to - from) * amount).round() as u8;
            }
        }
        Self(out)
    }

    /// This colour moved `amount` of the way away from `label`: toward
    /// white under a darker label, toward black under a lighter one. The
    /// label's contrast against the result never drops.
    #[must_use]
    pub fn away_from(self, label: Self, amount: f64) -> Self {
        let target = if label.luminance() <= self.luminance() {
            Self::WHITE
        } else {
            Self::BLACK
        };
        self.mix(target, amount)
    }

    fn rgba(self, alpha: &str) -> String {
        let [r, g, b] = self.0;
        format!("rgba({r}, {g}, {b}, {alpha})")
    }
}

/// The WCAG 2 contrast ratio of two colours, from 1 to 21.
pub fn contrast(a: Color, b: Color) -> f64 {
    let (a, b) = (a.luminance(), b.luminance());
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

impl fmt::Display for Color {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [r, g, b] = self.0;
        write!(f, "#{r:02x}{g:02x}{b:02x}")
    }
}

impl fmt::Debug for Color {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// A colour that is not `#rrggbb`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("expected a colour written #rrggbb, such as \"#1a2b3c\"")]
pub struct ColorError;

impl FromStr for Color {
    type Err = ColorError;

    fn from_str(text: &str) -> Result<Self, ColorError> {
        let hex = text.strip_prefix('#').ok_or(ColorError)?;
        if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(ColorError);
        }
        let byte = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).map_err(|_| ColorError);
        Ok(Self([byte(0)?, byte(2)?, byte(4)?]))
    }
}

impl Serialize for Color {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Color {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse()
            .map_err(|_| serde::de::Error::custom(format!("{text:?}: {ColorError}")))
    }
}

/// One thing wrong with a theme pack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Problem {
    /// Where, as a dotted path such as `dark.muted`; empty for the whole
    /// pack.
    pub path: String,
    pub message: String,
}

impl Problem {
    fn new(path: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.path.is_empty() {
            f.write_str(&self.message)
        } else {
            write!(f, "{}: {}", self.path, self.message)
        }
    }
}

/// Which scheme a palette is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scheme {
    Dark,
    Light,
}

impl Scheme {
    fn as_str(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }
}

/// How far hover and pressed shades move away from their label.
const HOVER: f64 = 0.12;
const PRESSED: f64 = 0.24;

/// The opacity of a status colour's tint behind badges and notices.
const SOFT: f64 = 0.10;

/// The keys a pack may have.
const PACK_KEYS: [&str; 7] = [
    "schema", "name", "dark", "light", "fonts", "radius", "scenery",
];

/// Reads a pack's JSON by hand, so that every unknown key and malformed
/// value is reported with its path rather than only the first. Returns the
/// pack read so far, with neutral stand-ins for the parts that could not be
/// read (which are already reported), so [`ThemePack::validate`] can check
/// the rest in the same pass. `null` is refused like any other wrong type,
/// as the JSON Schema does: leave a part out instead.
fn read(value: &serde_json::Value) -> Result<(ThemePack, Vec<Problem>), Vec<Problem>> {
    use serde_json::Value;
    let mut problems = Vec::new();
    let Value::Object(map) = value else {
        return Err(vec![Problem::new("", "a theme pack is a JSON object")]);
    };
    for key in map.keys() {
        if !PACK_KEYS.contains(&key.as_str()) {
            problems.push(Problem::new(
                key.as_str(),
                format!("unknown key; a pack has {}", PACK_KEYS.join(", ")),
            ));
        }
    }
    let schema = match map.get("schema") {
        Some(value) => match value.as_u64().and_then(|n| u32::try_from(n).ok()) {
            Some(n) => n,
            None => {
                problems.push(Problem::new("schema", format!("must be {THEME_SCHEMA}")));
                THEME_SCHEMA
            }
        },
        None => {
            problems.push(Problem::new(
                "schema",
                format!("required; it is {THEME_SCHEMA}"),
            ));
            THEME_SCHEMA
        }
    };
    let name = match map.get("name") {
        Some(Value::String(name)) => name.clone(),
        Some(_) => {
            problems.push(Problem::new("name", "must be a string"));
            UNREAD_NAME.to_owned()
        }
        None => {
            problems.push(Problem::new("name", "required"));
            UNREAD_NAME.to_owned()
        }
    };
    let dark = read_palette(map.get("dark"), "dark", &mut problems);
    let light = read_palette(map.get("light"), "light", &mut problems);
    let mut fonts = Fonts::default();
    match map.get("fonts") {
        None => {}
        Some(Value::Object(given)) => {
            for (key, value) in given {
                let slot = match key.as_str() {
                    "body" => &mut fonts.body,
                    "headings" => &mut fonts.headings,
                    _ => {
                        problems.push(Problem::new(
                            format!("fonts.{key}"),
                            "unknown key; fonts has body and headings",
                        ));
                        continue;
                    }
                };
                let found = value
                    .as_str()
                    .and_then(|text| FontStack::ALL.into_iter().find(|f| f.as_str() == text));
                match found {
                    Some(font) => *slot = Some(font),
                    None => problems.push(Problem::new(
                        format!("fonts.{key}"),
                        format!(
                            "one of {}",
                            FontStack::ALL.map(FontStack::as_str).join(", ")
                        ),
                    )),
                }
            }
        }
        Some(_) => problems.push(Problem::new("fonts", "must be an object")),
    }
    let radius = match map.get("radius") {
        None => None,
        Some(value) => match value.as_u64().and_then(|n| u8::try_from(n).ok()) {
            Some(radius) => Some(radius),
            None => {
                problems.push(Problem::new(
                    "radius",
                    format!("a whole number of pixels from 0 to {MAX_RADIUS}"),
                ));
                None
            }
        },
    };
    let scenery = match map.get("scenery") {
        None => None,
        Some(Value::Bool(shown)) => Some(*shown),
        Some(_) => {
            problems.push(Problem::new(
                "scenery",
                "true to show the sea artwork, or false to hide it",
            ));
            None
        }
    };
    let pack = ThemePack {
        schema,
        name,
        dark,
        light,
        fonts,
        radius,
        scenery,
    };
    Ok((pack, problems))
}

/// The name [`read`] stands in for one it could not read, so `validate`
/// does not report it twice.
const UNREAD_NAME: &str = "(unread)";

/// Reads one palette, reporting each missing, malformed or unknown colour.
fn read_palette(
    value: Option<&serde_json::Value>,
    scheme: &str,
    problems: &mut Vec<Problem>,
) -> Option<Palette> {
    use serde_json::Value;
    let map = match value {
        None => return None,
        Some(Value::Object(map)) => map,
        Some(_) => {
            problems.push(Problem::new(scheme, "must be an object of colours"));
            return None;
        }
    };
    for key in map.keys() {
        if !PALETTE_KEYS.contains(&key.as_str()) {
            problems.push(Problem::new(
                format!("{scheme}.{key}"),
                "unknown colour; see the schema's palette keys",
            ));
        }
    }
    let mut colors = [Color::BLACK; 21];
    let mut complete = true;
    for (slot, key) in colors.iter_mut().zip(PALETTE_KEYS) {
        let path = format!("{scheme}.{key}");
        match map.get(key) {
            None => {
                problems.push(Problem::new(path, "required: a palette gives every colour"));
                complete = false;
            }
            Some(value) => match value.as_str().map(str::parse::<Color>) {
                Some(Ok(color)) => *slot = color,
                _ => {
                    problems.push(Problem::new(path, ColorError.to_string()));
                    complete = false;
                }
            },
        }
    }
    complete.then(|| Palette::from_colors(colors))
}

impl ThemePack {
    /// The Fish theme's colours as a pack, to start a theme from: change
    /// what you like and leave out what you don't. Fonts, corners and
    /// scenery are left out, so they stay the Fish theme's.
    pub fn fish() -> Self {
        Self {
            schema: THEME_SCHEMA,
            name: "Fish".to_owned(),
            dark: Some(Palette::FISH_DARK),
            light: Some(Palette::FISH_LIGHT),
            fonts: Fonts::default(),
            radius: None,
            scenery: None,
        }
    }

    /// Reads a pack from JSON. The error says what could not be read, such
    /// as an unknown key or a colour that is not `#rrggbb`; it does not
    /// check contrast, which [`validate`](Self::validate) does.
    pub fn from_json(value: serde_json::Value) -> Result<Self, Problem> {
        serde_json::from_value(value).map_err(|error| Problem::new("", error.to_string()))
    }

    /// Reads and validates a pack, reporting every problem with its path:
    /// unknown keys, missing or malformed values, and what
    /// [`validate`](Self::validate) finds, so a tool can fix them all at
    /// once.
    pub fn parse(value: serde_json::Value) -> Result<Self, Vec<Problem>> {
        let (pack, mut problems) = read(&value)?;
        problems.extend(pack.validate());
        if problems.is_empty() {
            Ok(pack)
        } else {
            Err(problems)
        }
    }

    /// Everything wrong with the pack; empty when it may be stored.
    pub fn validate(&self) -> Vec<Problem> {
        let mut problems = Vec::new();
        if self.schema != THEME_SCHEMA {
            problems.push(Problem::new(
                "schema",
                format!("this server reads theme packs of schema {THEME_SCHEMA}"),
            ));
        }
        let name = self.name.trim();
        if name.is_empty() {
            problems.push(Problem::new("name", "give the theme a name"));
        } else if self.name.chars().count() > MAX_THEME_NAME_CHARS {
            problems.push(Problem::new(
                "name",
                format!("at most {MAX_THEME_NAME_CHARS} characters"),
            ));
        } else if self.name.chars().any(char::is_control) {
            problems.push(Problem::new("name", "no control characters"));
        }
        if let Some(radius) = self.radius
            && radius > MAX_RADIUS
        {
            problems.push(Problem::new(
                "radius",
                format!("from 0 to {MAX_RADIUS} pixels"),
            ));
        }
        if let Some(palette) = &self.dark {
            rules::check(&palette.colors(), Scheme::Dark, &mut problems);
        }
        if let Some(palette) = &self.light {
            rules::check(&palette.colors(), Scheme::Light, &mut problems);
        }
        problems
    }

    /// The pack as a stylesheet to load after `app.css`. Call it on a valid
    /// pack.
    ///
    /// Each palette is written for the page itself and for two classes,
    /// `scheme-dark` and `scheme-light`, which give one part of a page that
    /// scheme's colours whatever the page around it shows, such as a
    /// preview of both.
    pub fn css(&self) -> String {
        let mut css = String::from("/* Uptime Fish theme pack, generated by the server. */\n");
        let mut shared = Vec::new();
        if let Some(body) = self.fonts.body {
            shared.push(format!("--ui: {};", body.css()));
        }
        if let Some(headings) = self.fonts.headings {
            shared.push(format!("--serif: {};", headings.css()));
        }
        if let Some(radius) = self.radius {
            let radius = radius.min(MAX_RADIUS);
            let small = (u16::from(radius) * 2).div_ceil(3);
            shared.push(format!("--r1: {small}px; --r-chip: {small}px;"));
            for token in [
                "--r2",
                "--r3",
                "--r4",
                "--r",
                "--r-card",
                "--r-pill",
                "--r-button",
            ] {
                shared.push(format!("{token}: {radius}px;"));
            }
        }
        if self.scenery == Some(false) {
            shared.push("--scene: none;".to_owned());
        }
        if !shared.is_empty() {
            block(&mut css, ROOT, &shared, "");
        }
        if let Some(dark) = &self.dark {
            scheme_css(&mut css, Scheme::Dark, &dark.tokens());
        }
        if let Some(light) = &self.light {
            scheme_css(&mut css, Scheme::Light, &light.tokens());
        }
        css
    }
}

/// The page's root, written twice so that it outranks the token blocks in
/// `app.css`, which name it once.
const ROOT: &str = ":root:root";

/// Writes one scheme's tokens under the conditions `app.css` uses: dark
/// unless the system prefers light, and the person's own choice in
/// `data-theme` over both. The tokens are written twice, because a list of
/// selectors cannot reach across the media query.
fn scheme_css(css: &mut String, scheme: Scheme, tokens: &[String]) {
    let name = scheme.as_str();
    let (query, other) = match scheme {
        Scheme::Dark => ("not all and (prefers-color-scheme: light)", "light"),
        Scheme::Light => ("(prefers-color-scheme: light)", "dark"),
    };
    let mut lines = vec![format!("color-scheme: {name};")];
    lines.extend_from_slice(tokens);
    css.push_str(&format!("@media {query} {{\n"));
    block(
        css,
        &format!(r#"{ROOT}:not([data-theme="{other}"])"#),
        &lines,
        "  ",
    );
    css.push_str("}\n");
    block(
        css,
        &format!(r#"{ROOT}[data-theme="{name}"], .scheme-{name}.scheme-{name}"#),
        &lines,
        "",
    );
}

/// Writes `selector { lines… }`, with `indent` before each line.
fn block(css: &mut String, selector: &str, lines: &[String], indent: &str) {
    css.push_str(&format!("{indent}{selector} {{\n"));
    for line in lines {
        css.push_str(&format!("{indent}  {line}\n"));
    }
    css.push_str(&format!("{indent}}}\n"));
}

/// `#rrggbb` as a number, for the built-in palettes.
const fn rgb(hex: u32) -> Color {
    let [_, r, g, b] = hex.to_be_bytes();
    Color([r, g, b])
}

impl Palette {
    /// The Fish theme's dark colours, as `app.css` sets them.
    pub const FISH_DARK: Self = Self {
        bg: rgb(0x05_29_39),
        surface: rgb(0x0a_31_42),
        surface_2: rgb(0x0f_39_4b),
        surface_3: rgb(0x16_43_57),
        border: rgb(0x2a_51_62),
        border_strong: rgb(0x6a_8f_9a),
        text: rgb(0xff_ec_cb),
        text_2: rgb(0xf3_e3_c4),
        muted: rgb(0xa9_c3_c6),
        accent: rgb(0xff_ec_cb),
        focus: rgb(0xff_e6_b6),
        primary: rgb(0xff_e6_b6),
        primary_text: rgb(0x05_29_39),
        button: rgb(0x1b_47_5a),
        danger: rgb(0xff_8a_5c),
        danger_text: rgb(0x05_29_39),
        up: rgb(0x7f_d6_b4),
        warn: rgb(0xf2_a6_5a),
        down: rgb(0xff_8a_5c),
        paused: rgb(0xa7_bc_c2),
        maint: rgb(0xe5_b6_60),
    };

    /// The Fish theme's light colours, as `app.css` sets them, except for
    /// two status colours. A pack's status colour is also its text and
    /// badge label, on a 10% tint, so `warn` is the Fish theme's darker
    /// warning text colour and `down` is a shade darker than the Fish
    /// look's (`#b23a10`, still the `danger` button).
    pub const FISH_LIGHT: Self = Self {
        bg: rgb(0xfd_f5_e4),
        surface: rgb(0xff_fa_f0),
        surface_2: rgb(0xf7_ec_d6),
        surface_3: rgb(0xef_e1_c4),
        border: rgb(0xdc_cd_b0),
        border_strong: rgb(0x6d_7f_7b),
        text: rgb(0x10_2e_39),
        text_2: rgb(0x1d_3d_48),
        muted: rgb(0x46_63_6b),
        accent: rgb(0x10_2e_39),
        focus: rgb(0x10_2e_39),
        primary: rgb(0x10_2e_39),
        primary_text: rgb(0xfd_f5_e4),
        button: rgb(0xf1_e4_c8),
        danger: rgb(0xb2_3a_10),
        danger_text: rgb(0xfd_f5_e4),
        up: rgb(0x0a_6e_55),
        warn: rgb(0x8a_4a_08),
        down: rgb(0xa8_36_0e),
        paused: rgb(0x4c_61_68),
        maint: rgb(0x7a_54_10),
    };

    /// A palette from its colours in [`PALETTE_KEYS`] order.
    fn from_colors(c: [Color; 21]) -> Self {
        Self {
            bg: c[0],
            surface: c[1],
            surface_2: c[2],
            surface_3: c[3],
            border: c[4],
            border_strong: c[5],
            text: c[6],
            text_2: c[7],
            muted: c[8],
            accent: c[9],
            focus: c[10],
            primary: c[11],
            primary_text: c[12],
            button: c[13],
            danger: c[14],
            danger_text: c[15],
            up: c[16],
            warn: c[17],
            down: c[18],
            paused: c[19],
            maint: c[20],
        }
    }

    /// The palette's colours with their keys, in [`PALETTE_KEYS`] order.
    pub fn entries(&self) -> [(&'static str, Color); 21] {
        [
            ("bg", self.bg),
            ("surface", self.surface),
            ("surface_2", self.surface_2),
            ("surface_3", self.surface_3),
            ("border", self.border),
            ("border_strong", self.border_strong),
            ("text", self.text),
            ("text_2", self.text_2),
            ("muted", self.muted),
            ("accent", self.accent),
            ("focus", self.focus),
            ("primary", self.primary),
            ("primary_text", self.primary_text),
            ("button", self.button),
            ("danger", self.danger),
            ("danger_text", self.danger_text),
            ("up", self.up),
            ("warn", self.warn),
            ("down", self.down),
            ("paused", self.paused),
            ("maint", self.maint),
        ]
    }

    /// The palette's colours in [`PALETTE_KEYS`] order.
    fn colors(&self) -> [Color; 21] {
        self.entries().map(|(_, color)| color)
    }

    /// The palette as `--token: value;` declarations, with the derived
    /// hover, pressed, soft and chart shades.
    fn tokens(&self) -> Vec<String> {
        let hover = |fill: Color, label: Color| fill.away_from(label, HOVER);
        let pressed = |fill: Color, label: Color| fill.away_from(label, PRESSED);
        let mut out = vec![
            format!("--bg: {};", self.bg),
            format!("--surface: {};", self.surface),
            format!("--surface-2: {};", self.surface_2),
            format!("--surface-3: {};", self.surface_3),
            format!("--border: {};", self.border),
            format!("--border-strong: {};", self.border_strong),
            format!("--text: {};", self.text),
            format!("--text-2: {};", self.text_2),
            format!("--muted: {};", self.muted),
            format!("--accent: {};", self.accent),
            format!("--focus: {};", self.focus),
            format!("--primary-bg: {};", self.primary),
            format!("--primary-text: {};", self.primary_text),
            format!(
                "--primary-hover: {};",
                hover(self.primary, self.primary_text)
            ),
            format!(
                "--primary-active: {};",
                pressed(self.primary, self.primary_text)
            ),
            format!("--btn-bg: {};", self.button),
            format!("--btn-hover: {};", hover(self.button, self.text)),
            format!("--btn-active: {};", pressed(self.button, self.text)),
            format!("--btn-edge: {};", self.border_strong),
            format!("--danger-bg: {};", self.danger),
            format!("--danger-text: {};", self.danger_text),
            format!("--danger-hover: {};", hover(self.danger, self.danger_text)),
            format!(
                "--danger-active: {};",
                pressed(self.danger, self.danger_text)
            ),
            format!("--hi: {};", self.surface_3),
            format!("--none: {};", self.border),
        ];
        for (name, color) in [
            ("up", self.up),
            ("warn", self.warn),
            ("down", self.down),
            ("paused", self.paused),
            ("maint", self.maint),
        ] {
            out.push(format!("--{name}: {color};"));
            out.push(format!("--{name}-text: {color};"));
            if name != "paused" {
                out.push(format!("--{name}-soft: {};", color.rgba("0.10")));
                out.push(format!("--{name}-line: {color};"));
            }
        }
        out.push(format!("--chart-line: {};", self.up));
        out.push(format!("--chart-fill: {};", self.up.rgba("0.10")));
        out.push(format!("--chart-line-2: {};", self.muted));
        out
    }
}

/// `ratio` rounded down to two decimals, so a message never shows a
/// failing ratio as the minimum.
fn floor2(ratio: f64) -> f64 {
    (ratio * 100.0).floor() / 100.0
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn c(text: &str) -> Color {
        text.parse().unwrap()
    }

    fn fish_dark() -> Palette {
        Palette::FISH_DARK
    }

    fn pack() -> ThemePack {
        ThemePack {
            schema: 1,
            name: "Harbour".into(),
            dark: Some(fish_dark()),
            light: None,
            fonts: Fonts {
                body: Some(FontStack::Humanist),
                headings: None,
            },
            radius: Some(10),
            scenery: None,
        }
    }

    #[test]
    fn colours_parse_and_print() {
        assert_eq!(c("#1A2b3C").to_string(), "#1a2b3c");
        for bad in ["1a2b3c", "#1a2b3", "#1a2b3cd", "#gggggg", "red", "#fff", ""] {
            assert!(bad.parse::<Color>().is_err(), "{bad}");
        }
        assert!((contrast(Color::BLACK, Color::WHITE) - 21.0).abs() < 1e-9);
        assert_eq!(Color::BLACK.mix(Color::WHITE, 0.5), c("#808080"));
    }

    #[test]
    fn the_fish_palette_passes() {
        assert_eq!(pack().validate(), []);
    }

    /// The starting pack agents and the CLI hand out is valid as it is,
    /// and reads back from its own JSON.
    #[test]
    fn the_fish_pack_is_a_valid_start() {
        let fish = ThemePack::fish();
        assert_eq!(fish.validate(), []);
        let value = serde_json::to_value(&fish).unwrap();
        assert_eq!(value["light"]["bg"], "#fdf5e4");
        assert_eq!(value["dark"]["maint"], "#e5b660");
        assert_eq!(ThemePack::parse(value).unwrap(), fish);
    }

    #[test]
    fn packs_round_trip_through_json() {
        let pack = pack();
        let value = serde_json::to_value(&pack).unwrap();
        assert_eq!(value["dark"]["bg"], "#052939");
        assert_eq!(value["fonts"], json!({"body": "humanist"}));
        assert!(value.get("light").is_none());
        assert_eq!(ThemePack::parse(value).unwrap(), pack);
    }

    #[test]
    fn unknown_keys_and_bad_values_are_refused() {
        let paths = |value: serde_json::Value| -> Vec<String> {
            ThemePack::parse(value)
                .unwrap_err()
                .into_iter()
                .map(|p| p.path)
                .collect()
        };
        let mut value = serde_json::to_value(pack()).unwrap();
        value["dark"]["sparkle"] = json!("#ffffff");
        assert_eq!(paths(value), ["dark.sparkle"]);

        let mut value = serde_json::to_value(pack()).unwrap();
        value["dark"]["bg"] = json!("red; background: url(x)");
        let problems = ThemePack::parse(value).unwrap_err();
        assert_eq!(problems[0].path, "dark.bg");
        assert!(problems[0].message.contains("#rrggbb"), "{problems:?}");

        let mut value = serde_json::to_value(pack()).unwrap();
        value["fonts"]["body"] = json!("Comic Sans");
        assert_eq!(paths(value), ["fonts.body"]);

        let mut value = serde_json::to_value(pack()).unwrap();
        value["dark"].as_object_mut().unwrap().remove("maint");
        assert_eq!(paths(value), ["dark.maint"]);

        assert_eq!(paths(json!([])), [""]);
        assert_eq!(paths(json!({})), ["schema", "name"]);
        // `null` is not a way to leave a part out, as in the JSON Schema.
        for key in ["dark", "fonts", "radius"] {
            let mut value = serde_json::to_value(pack()).unwrap();
            value[key] = serde_json::Value::Null;
            assert_eq!(paths(value), [key]);
        }
        let mut value = serde_json::to_value(pack()).unwrap();
        value["fonts"]["headings"] = serde_json::Value::Null;
        assert_eq!(paths(value), ["fonts.headings"]);
    }

    /// An agent can fix everything in one pass: every malformed value is
    /// reported, each with its path.
    #[test]
    fn every_malformed_value_is_reported() {
        let mut value = serde_json::to_value(pack()).unwrap();
        value["dark"]["bg"] = json!("navy");
        value["dark"]["muted"] = json!(12);
        value["radius"] = json!(400);
        value["fonts"]["serif"] = json!("book");
        value["custom_css"] = json!("body {}");
        value["light"] = serde_json::to_value(fish_dark()).unwrap();
        let mut paths: Vec<_> = ThemePack::parse(value)
            .unwrap_err()
            .into_iter()
            .map(|p| p.path)
            .collect();
        paths.sort();
        assert_eq!(
            paths,
            [
                "custom_css",
                "dark.bg",
                "dark.muted",
                "fonts.serif",
                "light.bg",
                "radius"
            ]
        );

        // A value that reads but is out of range is reported in the same
        // pass as one that does not read.
        let mut value = serde_json::to_value(pack()).unwrap();
        value["sparkle"] = json!(true);
        value["radius"] = json!(MAX_RADIUS + 1);
        let problems = ThemePack::parse(value).unwrap_err();
        let paths: Vec<_> = problems.iter().map(|p| p.path.as_str()).collect();
        assert_eq!(paths, ["sparkle", "radius"]);
    }

    /// Uptime squares paint empty days and the shapes cut out of down,
    /// partial and maintenance squares in `border`: a status colour equal
    /// to it would make an outage look like no data, or like uptime.
    #[test]
    fn status_colours_must_stand_apart_from_the_empty_square() {
        let mut bad = pack();
        let dark = bad.dark.as_mut().unwrap();
        let mint = c("#7fd6b4");
        dark.border = mint;
        dark.warn = mint;
        dark.down = mint;
        dark.maint = mint;
        let problems = bad.validate();
        for status in ["up", "warn", "down", "maint"] {
            assert!(
                problems
                    .iter()
                    .any(|p| p.path == format!("dark.{status}")
                        && p.message.contains("on dark.border")),
                "{status}: {problems:?}"
            );
        }
    }

    /// Notices hold links in `accent` over a status tint.
    #[test]
    fn notice_links_keep_their_contrast_on_the_tint() {
        let mut bad = pack();
        let dark = bad.dark.as_mut().unwrap();
        for surface in [
            &mut dark.bg,
            &mut dark.surface,
            &mut dark.surface_2,
            &mut dark.surface_3,
        ] {
            *surface = Color::BLACK;
        }
        for status in [
            &mut dark.up,
            &mut dark.warn,
            &mut dark.down,
            &mut dark.maint,
        ] {
            *status = Color::WHITE;
        }
        dark.text = Color::WHITE;
        dark.accent = c("#777777");
        assert!(contrast(dark.accent, Color::BLACK) >= TEXT_CONTRAST);
        let problems = bad.validate();
        assert!(
            problems
                .iter()
                .any(|p| p.path == "dark.accent" && p.message.contains("maint tint")),
            "{problems:?}"
        );
    }

    /// Badges are labelled in their status colour over a tint of it, which
    /// lowers the contrast the plain background gave.
    #[test]
    fn badge_labels_keep_their_contrast_on_the_tint() {
        let mut bad = pack();
        let dark = bad.dark.as_mut().unwrap();
        for surface in [
            &mut dark.bg,
            &mut dark.surface,
            &mut dark.surface_2,
            &mut dark.surface_3,
        ] {
            *surface = Color::BLACK;
        }
        dark.maint = c("#777777");
        assert!(contrast(dark.maint, Color::BLACK) >= TEXT_CONTRAST);
        let problems = bad.validate();
        assert!(
            problems
                .iter()
                .any(|p| p.path == "dark.maint" && p.message.contains("maint tint")),
            "{problems:?}"
        );
    }

    #[test]
    fn names_schema_and_radius_are_checked() {
        let mut bad = pack();
        bad.schema = 2;
        bad.name = "  ".into();
        bad.radius = Some(MAX_RADIUS + 1);
        let paths: Vec<_> = bad.validate().into_iter().map(|p| p.path).collect();
        assert_eq!(paths, ["schema", "name", "radius"]);
        bad.name = "x".repeat(MAX_THEME_NAME_CHARS + 1);
        assert!(bad.validate().iter().any(|p| p.path == "name"));
        bad.name = "tab\there".into();
        assert!(bad.validate().iter().any(|p| p.path == "name"));
    }

    #[test]
    fn low_contrast_is_refused_with_the_pair_named() {
        let mut bad = pack();
        let dark = bad.dark.as_mut().unwrap();
        dark.muted = c("#3a5a6a");
        let problems = bad.validate();
        assert!(!problems.is_empty());
        assert!(
            problems.iter().all(|p| p.path == "dark.muted"),
            "{problems:?}"
        );
        assert!(
            problems[0].message.contains("on dark.bg (#052939)")
                && problems[0].message.contains("4.5:1"),
            "{}",
            problems[0]
        );
    }

    #[test]
    fn a_palette_must_suit_its_scheme() {
        let mut bad = pack();
        bad.light = bad.dark;
        assert!(
            bad.validate()
                .iter()
                .any(|p| p.path == "light.bg" && p.message.contains("lighter"))
        );
    }

    #[test]
    fn hover_and_pressed_shades_only_gain_contrast() {
        for fill in [c("#ffe6b6"), c("#102e39"), c("#808080"), c("#ff8a5c")] {
            for label in [Color::BLACK, Color::WHITE, c("#052939"), c("#fdf5e4")] {
                let base = contrast(fill, label);
                for amount in [HOVER, PRESSED] {
                    assert!(contrast(fill.away_from(label, amount), label) >= base - 1e-9);
                }
            }
        }
    }

    #[test]
    fn css_outranks_the_built_in_tokens_in_each_scheme() {
        let css = pack().css();
        assert!(css.contains("\n:root:root {\n  --ui: Seravek, \"Gill Sans Nova\""));
        assert!(css.contains("--r1: 7px; --r-chip: 7px;"));
        assert!(css.contains("--r-card: 10px;"));
        assert!(css.contains(
            "@media not all and (prefers-color-scheme: light) {\n  \
             :root:root:not([data-theme=\"light\"]) {\n    color-scheme: dark;\n    --bg: #052939;"
        ));
        assert!(css.contains(
            "\n:root:root[data-theme=\"dark\"], .scheme-dark.scheme-dark {\n  \
             color-scheme: dark;\n  --bg: #052939;"
        ));
        assert!(css.contains("--up-soft: rgba(127, 214, 180, 0.10);"));
        assert!(!css.contains("color-scheme: light;"), "no light palette");
        assert!(!css.contains("scheme-light"), "no light palette");
        assert!(!css.contains("data-look"), "{css}");
        assert_eq!(css.matches('{').count(), css.matches('}').count());
        // Only the pack's parsed values reach the stylesheet.
        assert!(!css.contains("Harbour"));
    }

    /// The tokens are written no more often than the media query makes
    /// necessary: each class shares its scheme's `data-theme` block.
    #[test]
    fn css_writes_each_palette_twice() {
        let css = ThemePack::fish().css();
        assert_eq!(css.matches("--bg: #052939;").count(), 2);
        assert_eq!(css.matches("--bg: #fdf5e4;").count(), 2);
        assert!(css.contains(
            "@media (prefers-color-scheme: light) {\n  \
             :root:root:not([data-theme=\"dark\"]) {\n    color-scheme: light;"
        ));
        assert!(css.contains(
            "\n:root:root[data-theme=\"light\"], .scheme-light.scheme-light {\n  \
             color-scheme: light;"
        ));
    }

    #[test]
    fn scenery_is_hidden_only_when_turned_off() {
        let base = json!({"schema": 1, "name": "Plain"});
        for (given, hidden) in [(None, false), (Some(true), false), (Some(false), true)] {
            let mut value = base.clone();
            if let Some(given) = given {
                value["scenery"] = json!(given);
            }
            let pack = ThemePack::parse(value.clone()).unwrap();
            assert_eq!(pack.scenery, given);
            assert_eq!(
                pack.css().contains(":root:root {\n  --scene: none;\n}"),
                hidden
            );
            // Written back only when it was set.
            assert_eq!(serde_json::to_value(&pack).unwrap(), value);
            assert_eq!(ThemePack::from_json(value).unwrap(), pack);
        }
        for bad in [json!(null), json!("no"), json!(0)] {
            let mut value = base.clone();
            value["scenery"] = bad;
            let problems = ThemePack::parse(value).unwrap_err();
            assert_eq!(problems.len(), 1, "{problems:?}");
            assert_eq!(problems[0].path, "scenery");
            assert!(problems[0].message.contains("false to hide"));
        }
    }

    #[test]
    fn the_slab_is_the_apps_own_face_with_a_fallback() {
        let mut slab = pack();
        slab.fonts.headings = Some(FontStack::Slab);
        assert!(
            slab.css()
                .contains("  --serif: Besley, Georgia, \"Times New Roman\", serif;\n")
        );
        assert_eq!(FontStack::ALL[1], FontStack::Slab);
        assert_eq!(serde_json::to_value(FontStack::Slab).unwrap(), "slab");
    }

    #[test]
    fn an_empty_pack_is_just_a_name() {
        let pack = ThemePack::parse(json!({"schema": 1, "name": "Plain fish"})).unwrap();
        assert_eq!(pack.css().lines().count(), 1);
    }

    #[test]
    fn the_json_schema_matches_the_types() {
        let schema: serde_json::Value = serde_json::from_str(THEME_JSON_SCHEMA).unwrap();
        let palette = &schema["$defs"]["palette"];
        let mut keys: Vec<_> = palette["properties"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        let mut required: Vec<_> = palette["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|k| k.as_str().unwrap().to_owned())
            .collect();
        let mut expected: Vec<_> = PALETTE_KEYS.iter().map(|k| (*k).to_owned()).collect();
        keys.sort();
        required.sort();
        expected.sort();
        assert_eq!(keys, expected);
        assert_eq!(required, expected);
        assert_eq!(
            fish_dark().entries().map(|(k, _)| k).to_vec(),
            PALETTE_KEYS.to_vec()
        );
        let mut pack_keys: Vec<_> = schema["properties"].as_object().unwrap().keys().collect();
        let mut expected = PACK_KEYS.to_vec();
        pack_keys.sort();
        expected.sort_unstable();
        assert_eq!(pack_keys, expected);
        assert_eq!(schema["properties"]["scenery"]["type"], "boolean");
        let fonts: Vec<_> = schema["$defs"]["font"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .map(|k| k.as_str().unwrap())
            .collect();
        assert_eq!(fonts, FontStack::ALL.map(FontStack::as_str).to_vec());
        assert_eq!(schema["properties"]["schema"]["const"], THEME_SCHEMA);
        assert_eq!(
            schema["properties"]["radius"]["maximum"],
            u64::from(MAX_RADIUS)
        );
        assert_eq!(
            schema["properties"]["name"]["maxLength"],
            MAX_THEME_NAME_CHARS
        );
    }
}
