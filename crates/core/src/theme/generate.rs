//! A whole theme from one brand colour.
//!
//! Every colour starts from a design: a lightness, a chroma and a hue,
//! given for each [`Mood`] and scheme in the tables below, with the brand
//! giving the hue. The same search that repairs a palette then settles
//! whatever still misses a contrast rule, so a generated palette always
//! passes, whatever the brand colour.

use serde::{Deserialize, Serialize};

use super::repair::{nearest, settle};
use super::rules::Colors;
use super::{
    Color, Fonts, GRAPHIC_CONTRAST, Palette, Scheme, TEXT_CONTRAST, THEME_SCHEMA, ThemePack,
    contrast,
};

/// How strongly a brand colour tints the pages of a generated theme.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mood {
    /// Near-neutral pages with a hint of the brand's hue.
    Calm,
    /// Clearly tinted pages, as deep as the Fish theme's teal.
    #[default]
    Tinted,
    /// Deeper, more saturated pages.
    Bold,
}

impl Mood {
    /// Every mood, for forms and documentation.
    pub const ALL: [Self; 3] = [Self::Calm, Self::Tinted, Self::Bold];

    /// The mood's name in a form or a request.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Calm => "calm",
            Self::Tinted => "tinted",
            Self::Bold => "bold",
        }
    }
}

impl ThemePack {
    /// A theme built around one brand colour, with a dark and a light
    /// palette that both pass [`validate`](Self::validate) for any colour,
    /// black, white and neon included. Fonts, corners and scenery are left
    /// out, so they stay the Fish theme's. `name` is used as it is given and
    /// checked like any other pack's.
    ///
    /// Primary buttons are the brand colour itself unless it would vanish
    /// into the page. Then the dark page gets it just light enough to stand
    /// out, and the light page dark enough to carry a white label.
    pub fn from_brand(name: &str, brand: Color, mood: Mood) -> Self {
        Self {
            schema: THEME_SCHEMA,
            name: name.to_owned(),
            dark: Some(Palette::from_colors(palette(brand, mood, Scheme::Dark))),
            light: Some(Palette::from_colors(palette(brand, mood, Scheme::Light))),
            fonts: Fonts::default(),
            radius: None,
            scenery: None,
        }
    }
}

/// The lightness and chroma of a palette's grounds, in the brand's hue. A
/// chroma past what sRGB holds at that lightness is cut to what it does.
struct Grounds {
    bg: [f64; 2],
    surface: [f64; 2],
    surface_2: [f64; 2],
    surface_3: [f64; 2],
    border: [f64; 2],
    button: [f64; 2],
}

/// The steps between grounds follow the Fish theme's palettes.
const fn grounds(mood: Mood, scheme: Scheme) -> Grounds {
    match (scheme, mood) {
        (Scheme::Dark, Mood::Calm) => Grounds {
            bg: [0.200, 0.010],
            surface: [0.235, 0.012],
            surface_2: [0.268, 0.014],
            surface_3: [0.308, 0.016],
            border: [0.370, 0.018],
            button: [0.325, 0.018],
        },
        (Scheme::Dark, Mood::Tinted) => Grounds {
            bg: [0.258, 0.050],
            surface: [0.290, 0.052],
            surface_2: [0.320, 0.054],
            surface_3: [0.356, 0.057],
            border: [0.412, 0.055],
            button: [0.374, 0.060],
        },
        (Scheme::Dark, Mood::Bold) => Grounds {
            bg: [0.218, 0.076],
            surface: [0.258, 0.082],
            surface_2: [0.294, 0.088],
            surface_3: [0.336, 0.094],
            border: [0.408, 0.088],
            button: [0.360, 0.098],
        },
        (Scheme::Light, Mood::Calm) => Grounds {
            bg: [0.976, 0.003],
            surface: [0.995, 0.001],
            surface_2: [0.956, 0.005],
            surface_3: [0.928, 0.007],
            border: [0.872, 0.009],
            button: [0.938, 0.007],
        },
        (Scheme::Light, Mood::Tinted) => Grounds {
            bg: [0.966, 0.018],
            surface: [0.987, 0.009],
            surface_2: [0.944, 0.026],
            surface_3: [0.913, 0.036],
            border: [0.855, 0.040],
            button: [0.925, 0.036],
        },
        (Scheme::Light, Mood::Bold) => Grounds {
            bg: [0.938, 0.040],
            surface: [0.972, 0.020],
            surface_2: [0.914, 0.052],
            surface_3: [0.882, 0.066],
            border: [0.815, 0.075],
            button: [0.900, 0.064],
        },
    }
}

/// The status colours: green, amber, red and violet at one visual weight,
/// always in the hues people know, however close the brand comes to one.
/// Violet keeps maintenance well apart from amber.
struct Status {
    up: Color,
    warn: Color,
    down: Color,
    maint: Color,
}

fn status(scheme: Scheme) -> Status {
    let c = Color::from_oklch;
    match scheme {
        Scheme::Dark => Status {
            up: c(0.810, 0.120, 163.0),
            warn: c(0.830, 0.130, 78.0),
            down: c(0.745, 0.150, 27.0),
            maint: c(0.800, 0.100, 300.0),
        },
        Scheme::Light => Status {
            up: c(0.475, 0.095, 163.0),
            warn: c(0.495, 0.105, 72.0),
            down: c(0.490, 0.170, 28.0),
            maint: c(0.480, 0.150, 300.0),
        },
    }
}

/// A brand colour, taken apart.
struct Brand {
    color: Color,
    lightness: f64,
    chroma: f64,
    hue: f64,
    /// How much of a mood's tint the brand gives the page: none for a grey,
    /// all of it from about a navy's chroma.
    tint: f64,
}

impl Brand {
    fn new(color: Color) -> Self {
        let [lightness, chroma, hue] = color.oklch();
        // Next to black, one step of one channel is a lot of chroma that
        // nobody can see.
        let seen = chroma * (lightness / 0.18).min(1.0);
        Self {
            color,
            lightness,
            chroma,
            hue,
            tint: ((seen - 0.008) / 0.04).clamp(0.0, 1.0),
        }
    }

    /// The brand's hue with as much of `chroma` as the brand has colour.
    fn tinted(&self, lightness: f64, chroma: f64) -> Color {
        Color::from_oklch(lightness, chroma * self.tint, self.hue)
    }

    /// A background. sRGB holds more colour in deep blues and violets than
    /// in other deep hues, and at a teal's chroma they look like slate, so
    /// they get more of it.
    fn ground(&self, [lightness, chroma]: [f64; 2], scheme: Scheme) -> Color {
        let more = match scheme {
            Scheme::Dark => (most_chroma(lightness, self.hue) / 0.11).clamp(1.0, 1.5),
            Scheme::Light => 1.0,
        };
        self.tinted(lightness, chroma * more)
    }

    /// The brand at another lightness. A pale pink made darker at the same
    /// chroma is a grey, so a brand that is strong for its own lightness
    /// stays part of the way as strong at the new one.
    fn shade(&self, lightness: f64) -> Color {
        let strength = self.chroma / most_chroma(self.lightness, self.hue).max(0.001);
        let as_strong = strength.min(1.0) * most_chroma(lightness, self.hue);
        let gain = (as_strong - self.chroma).max(0.0) * self.tint / 2.0;
        Color::from_oklch(lightness, self.chroma + gain, self.hue)
    }
}

/// The most chroma sRGB holds at a lightness and hue.
fn most_chroma(lightness: f64, hue: f64) -> f64 {
    Color::from_oklch(lightness, 0.4, hue).oklch()[1]
}

/// One scheme's palette for `brand`.
pub(super) fn palette(brand: Color, mood: Mood, scheme: Scheme) -> Colors {
    let brand = Brand::new(brand);
    let ground = |tone| brand.ground(tone, scheme);
    let ink = |lightness, chroma| brand.tinted(lightness, chroma);
    let grounds = grounds(mood, scheme);
    let status = status(scheme);
    let bg = ground(grounds.bg);
    let surface = ground(grounds.surface);
    let primary = primary(&brand, bg, surface, scheme);

    // Links take the brand's hue at a lightness that reads. One without a
    // hue would look like a hint in grey, so it is as strong as the text.
    let accent = match scheme {
        Scheme::Dark if brand.tint == 0.0 => ink(0.95, 0.0),
        Scheme::Light if brand.tint == 0.0 => ink(0.24, 0.0),
        Scheme::Dark => brand.shade(brand.lightness.clamp(0.78, 0.88)),
        Scheme::Light => brand.shade(brand.lightness.clamp(0.40, 0.50)),
    };
    let [text, text_2, muted, border_strong, paused] = match scheme {
        Scheme::Dark => [
            ink(0.955, 0.014),
            ink(0.900, 0.020),
            ink(0.785, 0.030),
            ink(0.630, 0.040),
            ink(0.780, 0.012),
        ],
        Scheme::Light => [
            ink(0.240, 0.035),
            ink(0.330, 0.040),
            ink(0.465, 0.040),
            ink(0.570, 0.035),
            ink(0.470, 0.014),
        ],
    };

    let dark = ink(0.170, 0.030);
    let mut colors = Palette {
        bg,
        surface,
        surface_2: ground(grounds.surface_2),
        surface_3: ground(grounds.surface_3),
        border: ground(grounds.border),
        border_strong,
        text,
        text_2,
        muted,
        accent,
        focus: accent,
        primary,
        primary_text: label(primary, dark),
        button: ground(grounds.button),
        danger: status.down,
        danger_text: label(status.down, dark),
        up: status.up,
        warn: status.warn,
        down: status.down,
        paused,
        maint: status.maint,
    }
    .colors();
    let in_the_way = settle(&mut colors, scheme);
    debug_assert!(
        in_the_way.is_empty(),
        "{} {mood:?} {in_the_way:?}",
        brand.color
    );
    colors
}

/// The brand colour as a button: itself, or the nearest lightness at which
/// it stands clear of the page.
fn primary(brand: &Brand, bg: Color, surface: Color, scheme: Scheme) -> Color {
    let reaches = |color, min| contrast(color, bg) >= min;
    let min = match scheme {
        Scheme::Dark if reaches(brand.color, GRAPHIC_CONTRAST) => return brand.color,
        Scheme::Dark => GRAPHIC_CONTRAST,
        // A bright yellow has little contrast with white paper and yet is
        // plain to see, so here any clear difference will do, in colour as
        // well as in lightness.
        Scheme::Light
            if [bg, surface]
                .iter()
                .all(|&on| distance(brand.color, on) >= 0.12) =>
        {
            return brand.color;
        }
        // One too pale even for that has to give up its own look anyway, so
        // it goes on to where it carries a white label: a mid-tone with a
        // dark one looks like a button that is turned off.
        Scheme::Light => TEXT_CONTRAST,
    };
    nearest(
        brand.color,
        [0.0, 1.0],
        |lightness| brand.shade(lightness),
        |color| reaches(color, min),
    )
    .unwrap_or(brand.color)
}

/// How different two colours look: their distance in OKLab.
fn distance(a: Color, b: Color) -> f64 {
    let [l1, c1, h1] = a.oklch();
    let [l2, c2, h2] = b.oklch();
    let (y1, x1) = h1.to_radians().sin_cos();
    let (y2, x2) = h2.to_radians().sin_cos();
    let across = (c1 * x1 - c2 * x2).hypot(c1 * y1 - c2 * y2);
    (l1 - l2).hypot(across)
}

/// The label for a button: white if it reads, or else `dark`, which
/// [`settle`] darkens further if it must.
fn label(fill: Color, dark: Color) -> Color {
    if contrast(Color::WHITE, fill) >= TEXT_CONTRAST {
        Color::WHITE
    } else {
        dark
    }
}

#[cfg(test)]
mod tests {
    use super::super::Problem;
    use super::*;

    fn c(text: &str) -> Color {
        text.parse().unwrap()
    }

    fn both(brand: Color, mood: Mood) -> [(Scheme, Palette); 2] {
        let pack = ThemePack::from_brand("Brand", brand, mood);
        assert_eq!(pack.validate(), Vec::<Problem>::new(), "{brand} {mood:?}");
        [
            (Scheme::Dark, pack.dark.unwrap()),
            (Scheme::Light, pack.light.unwrap()),
        ]
    }

    /// How far apart two hues are, in degrees.
    fn hue_gap(a: Color, b: Color) -> f64 {
        let gap = (a.oklch()[2] - b.oklch()[2]).rem_euclid(360.0);
        gap.min(360.0 - gap)
    }

    /// Everything that must hold for any brand colour.
    fn check(brand: Color, mood: Mood) {
        for (scheme, palette) in both(brand, mood) {
            let at = format!("{brand} {mood:?} {scheme:?}");
            let lightness = |color: Color| color.oklch()[0];

            // The steps between backgrounds are there to be seen.
            let steps = [
                palette.surface,
                palette.bg,
                palette.surface_2,
                palette.surface_3,
                palette.border,
            ]
            .map(lightness);
            if scheme == Scheme::Dark {
                assert!(steps[1] < 0.27, "{at}: the page is dark");
                assert!(steps[0] - steps[1] > 0.02, "{at}: card on page");
                assert!(steps[2] - steps[0] > 0.02, "{at}: header on card");
                assert!(steps[3] - steps[2] > 0.02, "{at}: top surface");
                assert!(steps[4] - steps[3] > 0.02, "{at}: border");
            } else {
                assert!(steps[1] > 0.92, "{at}: the page is light");
                assert!(steps.is_sorted_by(|a, b| a - b > 0.01), "{at}: {steps:?}");
            }

            // The button can be told from the page.
            match scheme {
                Scheme::Dark => {
                    assert!(
                        contrast(palette.primary, palette.bg) >= GRAPHIC_CONTRAST,
                        "{at}"
                    );
                }
                Scheme::Light => {
                    assert!(distance(palette.primary, palette.bg) >= 0.12, "{at}");
                    assert!(distance(palette.primary, palette.surface) >= 0.12, "{at}");
                }
            }
            if palette.primary != brand && brand.oklch()[1] > 0.05 {
                assert!(hue_gap(palette.primary, brand) < 5.0, "{at}: button's hue");
            }

            // Status colours keep the hues people know.
            let usual = status(scheme);
            for (color, usual) in [
                (palette.up, usual.up),
                (palette.warn, usual.warn),
                (palette.down, usual.down),
                (palette.maint, usual.maint),
            ] {
                assert!(hue_gap(color, usual) < 6.0, "{at}: {color} for {usual}");
                assert!(color.oklch()[1] > 0.06, "{at}: {color} is too grey");
            }
            assert!(palette.paused.oklch()[1] < 0.02, "{at}: paused is grey");
        }
    }

    /// Thinned out in debug builds to keep the suite quick; a release build
    /// (`cargo test --release`) checks a grid of 18 steps a channel.
    #[test]
    fn any_brand_colour_gives_a_valid_theme() {
        let step = if cfg!(debug_assertions) { 51 } else { 15 };
        for r in (0..=255).step_by(step) {
            for g in (0..=255).step_by(step) {
                for b in (0..=255).step_by(step) {
                    for mood in Mood::ALL {
                        check(Color([r, g, b]), mood);
                    }
                }
            }
        }
    }

    #[test]
    fn extreme_brand_colours_give_valid_themes() {
        for brand in [
            "#000000", "#ffffff", "#000001", "#010000", "#fffffe", "#fefeff", "#808080", "#777777",
            "#767676", "#ffff00", "#eaff00", "#00ff00", "#0000ff", "#00ffff", "#ff00ff", "#ff0000",
            "#052939", "#ffe6b6",
        ] {
            for mood in Mood::ALL {
                check(c(brand), mood);
            }
        }
    }

    #[test]
    fn a_brand_that_stands_out_is_the_button_itself() {
        for (brand, dark_label) in [
            ("#ffe600", true),
            ("#f97316", true),
            ("#38bdf8", true),
            ("#dc2626", false),
        ] {
            for mood in Mood::ALL {
                for (scheme, palette) in both(c(brand), mood) {
                    assert_eq!(palette.primary, c(brand), "{mood:?} {scheme:?}");
                    if dark_label {
                        assert!(palette.primary_text.luminance() < 0.05, "{brand}");
                    } else {
                        assert_eq!(palette.primary_text, Color::WHITE, "{brand}");
                    }
                }
            }
        }
        // A dark brand is lightened on a dark page and kept on a light one,
        // with a white label on both.
        let [(_, dark), (_, light)] = both(c("#0b1f4b"), Mood::Tinted);
        assert_eq!(light.primary, c("#0b1f4b"));
        assert!(dark.primary.luminance() > light.primary.luminance());
        assert!(contrast(dark.primary, dark.bg) < GRAPHIC_CONTRAST + 0.2);
        assert_eq!(dark.primary_text, Color::WHITE);
        assert_eq!(light.primary_text, Color::WHITE);
    }

    #[test]
    fn moods_tint_the_page_more_and_more() {
        for brand in ["#2563eb", "#a855f7", "#dc2626", "#16a34a"] {
            for i in 0..2 {
                let [calm, tinted, bold] =
                    Mood::ALL.map(|mood| both(c(brand), mood)[i].1.surface_2.oklch()[1]);
                assert!(calm < 0.025, "{brand}: {calm}");
                assert!(tinted > calm * 2.0, "{brand}: {tinted}");
                assert!(bold > tinted * 1.2, "{brand}: {bold}");
            }
        }
    }

    /// Black, white and grey have no hue to give, and neither has a brand
    /// one step away from them.
    #[test]
    fn a_grey_brand_keeps_the_page_neutral() {
        for brand in [
            "#000000", "#000001", "#ffffff", "#fffffe", "#808080", "#7f8081",
        ] {
            for mood in Mood::ALL {
                for (scheme, palette) in both(c(brand), mood) {
                    for color in [
                        palette.bg,
                        palette.surface,
                        palette.surface_2,
                        palette.surface_3,
                        palette.border,
                        palette.text,
                        palette.accent,
                    ] {
                        let [r, g, b] = color.0;
                        assert!(r == g && g == b, "{brand} {mood:?} {scheme:?}: {color}");
                    }
                }
            }
        }
    }

    #[test]
    fn links_take_the_brands_hue() {
        for brand in ["#0f766e", "#2563eb", "#dc2626", "#fbbf24", "#6b3f1d"] {
            for (scheme, palette) in both(c(brand), Mood::default()) {
                assert!(
                    hue_gap(palette.accent, c(brand)) < 6.0,
                    "{brand} {scheme:?}"
                );
                assert!(palette.accent.oklch()[1] > 0.05, "{brand} {scheme:?}");
            }
        }
    }

    #[test]
    fn moods_have_names() {
        for mood in Mood::ALL {
            assert_eq!(serde_json::to_value(mood).unwrap(), mood.as_str());
            assert_eq!(
                serde_json::from_value::<Mood>(mood.as_str().into()).unwrap(),
                mood
            );
        }
        assert_eq!(Mood::default(), Mood::Tinted);
    }

    /// The generator leaves everything but colours to the Fish theme.
    #[test]
    fn a_generated_pack_is_only_colours() {
        let pack = ThemePack::from_brand("Acme", c("#2563eb"), Mood::Calm);
        assert_eq!(pack.name, "Acme");
        assert_eq!((pack.radius, pack.scenery), (None, None));
        assert_eq!(pack.fonts, Fonts::default());
        let json = serde_json::to_value(&pack).unwrap();
        assert_eq!(ThemePack::parse(json).unwrap(), pack);
    }
}
