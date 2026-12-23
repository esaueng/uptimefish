//! Repair: the smallest changes that make a palette pass the contrast
//! rules, so a theme someone is still working on can be fixed for them
//! instead of only refused.

use std::fmt;

use serde::Serialize;

use super::generate::{self, Mood};
use super::rules::key::{
    ACCENT, BG, BORDER, BORDER_STRONG, BUTTON, DANGER_TEXT, FOCUS, MUTED, PAUSED, PRIMARY,
    PRIMARY_TEXT, SURFACE, SURFACE_2, TEXT, TEXT_2,
};
use super::rules::{BACKGROUNDS, Colors, Ground, RULES, Rule, SQUARES, check, suits_scheme};
use super::{
    Color, GRAPHIC_CONTRAST, PALETTE_KEYS, Palette, SOFT, Scheme, TEXT_CONTRAST, ThemePack,
    contrast,
};

/// One colour [`ThemePack::repaired`] changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Repair {
    /// Where, as in [`Problem`](super::Problem): `dark.muted`.
    pub path: String,
    pub from: Color,
    pub to: Color,
}

impl fmt::Display for Repair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {} became {}", self.path, self.from, self.to)
    }
}

/// How far a lightness search moves at a time, before it narrows down.
const STEP: f64 = 0.02;

/// How far apart backgrounds that move together may stay in lightness.
const SPREAD: f64 = 0.14;

/// The colours that are drawn on others, in the order they are settled:
/// the status colours first, because their tints are backgrounds for the
/// text and links.
const FOREGROUNDS: [usize; 13] = [
    SQUARES[0],
    SQUARES[1],
    SQUARES[2],
    SQUARES[3],
    PAUSED,
    TEXT,
    TEXT_2,
    MUTED,
    ACCENT,
    FOCUS,
    BORDER_STRONG,
    PRIMARY_TEXT,
    DANGER_TEXT,
];

impl ThemePack {
    /// This pack with colours that read, and what was changed to get there;
    /// a palette that already passes is left exactly as it is.
    ///
    /// Each failing colour moves only in lightness, and only until every
    /// rule holds, so it keeps its hue. A background moves only when
    /// nothing readable could be put on it, such as a pale page in a dark
    /// palette. Should that ever fail to settle a palette, it is made anew
    /// from its primary colour, so the colours always pass afterwards.
    ///
    /// Only colours are repaired: a problem with the schema version, the
    /// name or the radius stays for the person to settle.
    #[must_use]
    pub fn repaired(&self) -> (Self, Vec<Repair>) {
        let mut pack = self.clone();
        let mut repairs = Vec::new();
        for (scheme, slot) in [
            (Scheme::Dark, &mut pack.dark),
            (Scheme::Light, &mut pack.light),
        ] {
            let Some(palette) = slot else { continue };
            let before = palette.colors();
            let after = repair(before, scheme);
            for (i, (from, to)) in before.into_iter().zip(after).enumerate() {
                if from != to {
                    repairs.push(Repair {
                        path: format!("{}.{}", scheme.as_str(), PALETTE_KEYS[i]),
                        from,
                        to,
                    });
                }
            }
            *palette = Palette::from_colors(after);
        }
        (pack, repairs)
    }
}

fn repair(given: Colors, scheme: Scheme) -> Colors {
    if passes(&given, scheme) {
        return given;
    }
    let mut start = given;
    // Each round either settles everything or moves at least one of the
    // six backgrounds to where it can no longer be in the way.
    for _ in 0..=BACKGROUNDS.len() + 2 {
        let mut colors = start;
        let in_the_way = settle(&mut colors, scheme);
        if in_the_way.is_empty() {
            if passes(&colors, scheme) {
                return colors;
            }
            break;
        }
        make_room(&mut start, scheme, &in_the_way);
    }
    // Not reached by any palette the tests try, but a repair must end with
    // a palette that passes, and a generated one always does.
    generate::palette(given[PRIMARY], Mood::default(), scheme)
}

fn passes(colors: &Colors, scheme: Scheme) -> bool {
    let mut problems = Vec::new();
    check(colors, scheme, &mut problems);
    problems.is_empty()
}

/// Moves each failing foreground to the nearest lightness at which all its
/// rules hold. Returns the backgrounds that leave no such lightness for
/// some colour; empty when everything was settled.
pub(super) fn settle(colors: &mut Colors, scheme: Scheme) -> Vec<usize> {
    let mut in_the_way = Vec::new();
    for fg in FOREGROUNDS {
        let rules: Vec<Rule> = RULES.iter().copied().filter(|r| r.fg == fg).collect();
        let holds = |colors: &Colors| rules.iter().all(|rule| rule.holds(colors));
        if holds(colors) && (fg != TEXT || suits_scheme(colors, scheme)) {
            continue;
        }
        let label = matches!(fg, PRIMARY_TEXT | DANGER_TEXT);
        let mut tried = *colors;
        let [_, chroma, hue] = colors[fg].oklch();
        let shade = |lightness| Color::from_oklch(lightness, chroma, hue);
        let found = nearest(colors[fg], reach(fg, scheme), shade, |color| {
            tried[fg] = color;
            // A colour that has to move stays on the scheme's side of the
            // backgrounds: never dark text on a dark palette's one pale
            // surface. A button's label only has its own button to suit.
            (label || beyond_backgrounds(&tried, color, scheme)) && holds(&tried)
        });
        if let Some(color) = found {
            colors[fg] = color;
            continue;
        }
        // Whatever fails even at the far end of the colour's reach is what
        // stands in its way.
        let [low, high] = reach(fg, scheme);
        let end = if scheme == Scheme::Dark { high } else { low };
        tried[fg] = shade(end);
        for rule in rules.iter().filter(|rule| !rule.holds(&tried)) {
            let (Ground::Fill(ground) | Ground::Tint { over: ground, .. }) = rule.on;
            if !in_the_way.contains(&ground) {
                in_the_way.push(ground);
            }
        }
    }
    in_the_way
}

/// The lightnesses a colour may be moved to. Status colours stop short of
/// white and black, where up and down would look the same.
fn reach(key: usize, scheme: Scheme) -> [f64; 2] {
    match scheme {
        Scheme::Dark if SQUARES.contains(&key) => [0.0, 0.9],
        Scheme::Light if SQUARES.contains(&key) => [0.32, 1.0],
        _ => [0.0, 1.0],
    }
}

fn beyond_backgrounds(colors: &Colors, color: Color, scheme: Scheme) -> bool {
    let luminance = color.luminance();
    BACKGROUNDS.into_iter().all(|bg| {
        let bg = colors[bg].luminance();
        match scheme {
            Scheme::Dark => luminance > bg,
            Scheme::Light => luminance < bg,
        }
    })
}

/// The colour nearest to `from` in lightness, between `low` and `high`,
/// that `ok` takes. `shade` gives the colour at another lightness.
pub(super) fn nearest(
    from: Color,
    [low, high]: [f64; 2],
    shade: impl Fn(f64) -> Color,
    mut ok: impl FnMut(Color) -> bool,
) -> Option<Color> {
    if ok(from) {
        return Some(from);
    }
    let [lightness, _, _] = from.oklch();
    let at = |distance: f64| shade(lightness + distance);
    let mut distance: f64 = 0.0;
    while distance <= 1.0 {
        let previous = distance;
        distance += STEP;
        for way in [1.0, -1.0] {
            // The last step in each direction lands on the end itself.
            let room = if way > 0.0 {
                high - lightness
            } else {
                lightness - low
            };
            if previous >= room {
                continue;
            }
            let (mut near, mut far) = (previous, distance.min(room));
            if !ok(at(far * way)) {
                continue;
            }
            for _ in 0..5 {
                let middle = f64::midpoint(near, far);
                if ok(at(middle * way)) {
                    far = middle;
                } else {
                    near = middle;
                }
            }
            return Some(at(far * way));
        }
    }
    None
}

/// Moves the `in_the_way` backgrounds to where coloured text can be read on
/// them, together, so the steps between them stay visible.
fn make_room(colors: &mut Colors, scheme: Scheme, in_the_way: &[usize]) {
    // Work in distance from the scheme's own end, black or white, so that
    // both schemes are the same sum.
    let depth = |lightness: f64| match scheme {
        Scheme::Dark => lightness,
        Scheme::Light => 1.0 - lightness,
    };
    let mut deepest = f64::MIN;
    for &key in in_the_way {
        deepest = deepest.max(depth(colors[key].oklch()[0]));
    }
    for &key in in_the_way {
        let [lightness, chroma, hue] = colors[key].oklch();
        let at = |d: f64| Color::from_oklch(depth(d), chroma, hue);
        // The end itself always has room; find how far from it still does.
        let (mut inside, mut outside) = (0.0, 1.0);
        for _ in 0..10 {
            let middle = f64::midpoint(inside, outside);
            if has_room(key, at(middle), scheme) {
                inside = middle;
            } else {
                outside = middle;
            }
        }
        let behind = (deepest - depth(lightness)).min(SPREAD);
        colors[key] = at((inside - behind).clamp(0.0, depth(lightness)));
    }
}

/// Whether a mid-tone, and so any colour, can be read on this background.
fn has_room(key: usize, color: Color, scheme: Scheme) -> bool {
    let ink = Color::from_oklch(
        match scheme {
            Scheme::Dark => 0.8,
            Scheme::Light => 0.45,
        },
        0.0,
        0.0,
    );
    match key {
        BORDER => contrast(ink, color) >= GRAPHIC_CONTRAST,
        BG | SURFACE | SURFACE_2 => {
            contrast(ink, color.mix(ink, SOFT)) >= TEXT_CONTRAST
                && contrast(ink, color) >= TEXT_CONTRAST
        }
        _ => {
            debug_assert!(key == BUTTON || BACKGROUNDS.contains(&key));
            contrast(ink, color) >= TEXT_CONTRAST
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::PRESETS;
    use super::*;

    fn c(text: &str) -> Color {
        text.parse().unwrap()
    }

    fn paths(repairs: &[Repair]) -> Vec<&str> {
        repairs.iter().map(|r| r.path.as_str()).collect()
    }

    /// A small pseudo-random generator (Knuth's MMIX constants), so the
    /// same palettes are tried on every run.
    struct Lcg(u64);

    impl Lcg {
        fn byte(&mut self) -> u8 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 56) as u8
        }

        fn color(&mut self) -> Color {
            Color([self.byte(), self.byte(), self.byte()])
        }
    }

    /// Repairs a palette for both schemes, and says how many had to be
    /// generated anew.
    fn repairs(colors: Colors) -> usize {
        let palette = Palette::from_colors(colors);
        let mut pack = ThemePack::fish();
        pack.dark = Some(palette);
        pack.light = Some(palette);
        let (fixed, repairs) = pack.repaired();
        assert_eq!(fixed.validate(), [], "{palette:?}");
        assert_eq!(fixed.repaired(), (fixed.clone(), Vec::new()));
        // Every change is listed, and nothing else.
        for (scheme, slot) in [("dark", fixed.dark), ("light", fixed.light)] {
            for ((key, to), from) in slot.unwrap().entries().into_iter().zip(colors) {
                let path = format!("{scheme}.{key}");
                let listed = repairs.iter().find(|r| r.path == path);
                assert_eq!(
                    listed.map(|r| (r.from, r.to)),
                    (from != to).then_some((from, to))
                );
            }
        }
        // Primary buttons are only repainted when a palette is given up on.
        paths(&repairs)
            .iter()
            .filter(|path| path.ends_with(".primary"))
            .count()
    }

    #[test]
    fn a_palette_that_passes_is_left_alone() {
        for pack in PRESETS
            .iter()
            .map(|preset| preset.pack())
            .chain([ThemePack::fish()])
        {
            assert_eq!(pack.repaired(), (pack.clone(), Vec::new()), "{}", pack.name);
        }
    }

    /// The failing colour moves, only as far as it must, and keeps its hue.
    #[test]
    fn one_faint_colour_is_nudged_until_it_reads() {
        let mut pack = ThemePack::fish();
        let faint = c("#3a6a7a");
        pack.dark.as_mut().unwrap().muted = faint;
        let (fixed, repairs) = pack.repaired();
        assert_eq!(fixed.validate(), []);
        assert_eq!(paths(&repairs), ["dark.muted"]);
        let muted = fixed.dark.unwrap().muted;
        assert_eq!((repairs[0].from, repairs[0].to), (faint, muted));
        assert_eq!(
            repairs[0].to_string(),
            format!("dark.muted: #3a6a7a became {muted}")
        );
        assert!((muted.oklch()[2] - faint.oklch()[2]).abs() < 3.0);
        // Just readable on the worst background for it, the button.
        let worst = contrast(muted, Palette::FISH_DARK.button);
        assert!(
            (TEXT_CONTRAST..TEXT_CONTRAST + 0.12).contains(&worst),
            "{worst}"
        );

        // Light palettes go the other way.
        let mut pack = ThemePack::fish();
        pack.light.as_mut().unwrap().up = c("#3dbb8a");
        let (fixed, repairs) = pack.repaired();
        assert_eq!(fixed.validate(), []);
        assert_eq!(paths(&repairs), ["light.up"]);
        assert!(repairs[0].to.luminance() < repairs[0].from.luminance());
    }

    /// A label goes whichever way is nearer, and its button stays.
    #[test]
    fn a_button_label_moves_and_the_button_stays() {
        let mut pack = ThemePack::fish();
        let dark = pack.dark.as_mut().unwrap();
        dark.primary = c("#1d4ed8");
        dark.primary_text = c("#6f8fe0");
        let (fixed, repairs) = pack.repaired();
        assert_eq!(fixed.validate(), []);
        assert_eq!(paths(&repairs), ["dark.primary_text"]);
        assert!(repairs[0].to.luminance() > repairs[0].from.luminance());
    }

    /// Only a background nothing can be read on moves, and colours still
    /// read as colours on it afterwards.
    #[test]
    fn a_pale_surface_in_a_dark_palette_is_darkened() {
        let mut pack = ThemePack::fish();
        pack.dark.as_mut().unwrap().surface_3 = c("#e0f0ff");
        let (fixed, repairs) = pack.repaired();
        assert_eq!(fixed.validate(), []);
        assert!(paths(&repairs).contains(&"dark.surface_3"));
        let dark = fixed.dark.unwrap();
        assert_eq!(dark.bg, Palette::FISH_DARK.bg);
        assert_eq!(dark.surface, Palette::FISH_DARK.surface);
        assert_eq!(dark.surface_2, Palette::FISH_DARK.surface_2);
        assert!(dark.down.oklch()[1] > 0.08, "{}", dark.down);
        assert!(dark.up.oklch()[1] > 0.05, "{}", dark.up);
    }

    /// The palettes the wrong way round: the backgrounds move together, so
    /// cards are still told from the page, and no status colour turns into
    /// plain white or black.
    #[test]
    fn swapped_palettes_become_usable() {
        for preset in &PRESETS {
            let mut pack = preset.pack();
            std::mem::swap(&mut pack.dark, &mut pack.light);
            let (fixed, _) = pack.repaired();
            assert_eq!(fixed.validate(), [], "{}", preset.name);
            for palette in [fixed.dark.unwrap(), fixed.light.unwrap()] {
                assert_ne!(palette.bg, palette.surface_2, "{}", preset.name);
                assert_ne!(palette.surface, palette.surface_3, "{}", preset.name);
                for status in [palette.up, palette.warn, palette.down, palette.maint] {
                    assert!(status.oklch()[1] > 0.02, "{}: {status}", preset.name);
                }
            }
        }
    }

    #[test]
    fn any_palette_can_be_repaired() {
        let rounds = if cfg!(debug_assertions) {
            1_500
        } else {
            20_000
        };
        let mut random = Lcg(2026);
        let mut given_up = 0;
        for round in 0..rounds {
            // Noise, greys, one colour for everything, and a preset with
            // some of its colours replaced.
            let colors: Colors = match round % 4 {
                0 => std::array::from_fn(|_| random.color()),
                1 => std::array::from_fn(|_| Color([random.byte(); 3])),
                2 => [random.color(); 21],
                _ => {
                    let preset = &PRESETS[usize::from(random.byte()) % PRESETS.len()];
                    preset.dark.colors().map(|color| {
                        if random.byte() < 64 {
                            random.color()
                        } else {
                            color
                        }
                    })
                }
            };
            given_up += repairs(colors);
        }
        for all in [Color::BLACK, Color::WHITE, c("#808080")] {
            given_up += repairs([all; 21]);
        }
        assert_eq!(given_up, 0, "every one could be nudged");
    }

    /// The name, the schema version and the radius are for the person.
    #[test]
    fn only_colours_are_repaired() {
        let mut pack = ThemePack::fish();
        pack.name = String::new();
        pack.radius = Some(200);
        pack.light = None;
        pack.dark.as_mut().unwrap().muted = c("#0a3142");
        let (fixed, repairs) = pack.repaired();
        assert_eq!(paths(&repairs), ["dark.muted"]);
        assert_eq!((fixed.name.as_str(), fixed.radius), ("", Some(200)));
        assert_eq!(fixed.light, None);
        let left: Vec<_> = fixed.validate().into_iter().map(|p| p.path).collect();
        assert_eq!(left, ["name", "radius"]);
    }
}
