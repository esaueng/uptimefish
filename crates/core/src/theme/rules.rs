//! The contrast rules a palette must pass, as a list, so that checking a
//! palette, repairing one and generating one all hold it to the same.

use std::sync::LazyLock;

use super::{Color, GRAPHIC_CONTRAST, PALETTE_KEYS, Problem, SOFT, Scheme, TEXT_CONTRAST};
use super::{contrast, floor2};

/// A palette's colours in [`PALETTE_KEYS`] order.
pub(super) type Colors = [Color; 21];

/// Where each colour is in [`Colors`].
pub(super) mod key {
    pub const BG: usize = 0;
    pub const SURFACE: usize = 1;
    pub const SURFACE_2: usize = 2;
    pub const SURFACE_3: usize = 3;
    pub const BORDER: usize = 4;
    pub const BORDER_STRONG: usize = 5;
    pub const TEXT: usize = 6;
    pub const TEXT_2: usize = 7;
    pub const MUTED: usize = 8;
    pub const ACCENT: usize = 9;
    pub const FOCUS: usize = 10;
    pub const PRIMARY: usize = 11;
    pub const PRIMARY_TEXT: usize = 12;
    pub const BUTTON: usize = 13;
    pub const DANGER: usize = 14;
    pub const DANGER_TEXT: usize = 15;
    pub const UP: usize = 16;
    pub const WARN: usize = 17;
    pub const DOWN: usize = 18;
    pub const PAUSED: usize = 19;
    pub const MAINT: usize = 20;
}

use key::{
    ACCENT, BG, BORDER, BORDER_STRONG, BUTTON, DANGER, DANGER_TEXT, DOWN, FOCUS, MAINT, MUTED,
    PAUSED, PRIMARY, PRIMARY_TEXT, SURFACE, SURFACE_2, SURFACE_3, TEXT, TEXT_2, UP, WARN,
};

/// The backgrounds text is written on.
pub(super) const BACKGROUNDS: [usize; 4] = [BG, SURFACE, SURFACE_2, SURFACE_3];

/// The status colours that fill uptime squares, badges and notices.
pub(super) const SQUARES: [usize; 4] = [UP, WARN, DOWN, MAINT];

/// What a colour is drawn on.
#[derive(Debug, Clone, Copy)]
pub(super) enum Ground {
    /// Another of the palette's colours.
    Fill(usize),
    /// The 10% tint of `status` over `over`.
    Tint { status: usize, over: usize },
}

impl Ground {
    pub(super) fn color(self, colors: &Colors) -> Color {
        match self {
            Self::Fill(key) => colors[key],
            Self::Tint { status, over } => colors[over].mix(colors[status], SOFT),
        }
    }
}

/// One contrast the palette must reach: `fg` drawn on `on`, at least `min`.
#[derive(Debug, Clone, Copy)]
pub(super) struct Rule {
    pub fg: usize,
    pub on: Ground,
    pub min: f64,
    /// What `fg` is there, for the message.
    what: &'static str,
}

impl Rule {
    pub(super) fn holds(&self, colors: &Colors) -> bool {
        self.ratio(colors) >= self.min
    }

    fn ratio(&self, colors: &Colors) -> f64 {
        contrast(colors[self.fg], self.on.color(colors))
    }

    fn problem(&self, scheme: &str, colors: &Colors) -> Problem {
        let on = self.on.color(colors);
        let on = match self.on {
            Ground::Fill(key) => format!("{scheme}.{} ({on})", PALETTE_KEYS[key]),
            Ground::Tint { status, over } => format!(
                "the {} tint over {scheme}.{} ({on})",
                PALETTE_KEYS[status], PALETTE_KEYS[over]
            ),
        };
        Problem::new(
            format!("{scheme}.{}", PALETTE_KEYS[self.fg]),
            format!(
                "{} {} on {on} is {:.2}:1; it needs at least {}:1",
                self.what,
                colors[self.fg],
                floor2(self.ratio(colors)),
                self.min,
            ),
        )
    }
}

/// Every contrast pair the built-in looks are held to, in the order
/// problems are reported.
pub(super) static RULES: LazyLock<Vec<Rule>> = LazyLock::new(|| {
    let mut rules = Vec::new();
    let mut need = |fg, on, min, what| rules.push(Rule { fg, on, min, what });
    // Text, links and the status colours, which are also used as text.
    for fg in [TEXT, TEXT_2, MUTED, ACCENT, UP, WARN, DOWN, PAUSED, MAINT] {
        for bg in BACKGROUNDS {
            need(fg, Ground::Fill(bg), TEXT_CONTRAST, "text");
        }
    }
    // Graphics: the focus ring and control edges.
    for fg in [FOCUS, BORDER_STRONG] {
        for bg in BACKGROUNDS {
            need(fg, Ground::Fill(bg), GRAPHIC_CONTRAST, "edge");
        }
    }
    // Button labels. Hover and pressed shades move away from the label, so
    // they only gain contrast. The incident ribbon writes the page colour
    // on a down chip.
    for (fg, fill) in [
        (PRIMARY_TEXT, PRIMARY),
        (DANGER_TEXT, DANGER),
        (TEXT, BUTTON),
        (TEXT_2, BUTTON),
        (MUTED, BUTTON),
        (BG, DOWN),
    ] {
        need(fg, Ground::Fill(fill), TEXT_CONTRAST, "label");
    }
    // Uptime squares: an empty square and the shapes cut out of down,
    // partial and maintenance squares are painted in `border`, so each
    // status colour must stand apart from it (3:1, as graphics).
    for fg in SQUARES {
        need(fg, Ground::Fill(BORDER), GRAPHIC_CONTRAST, "uptime square");
    }
    // Badges and notices sit on a 10% tint of their status colour over the
    // page or a card (never the top surface, which only marks the current
    // navigation entry), labelled in the status colour or in `text`, with
    // links in `accent`, such as a maintenance notice's.
    for status in SQUARES {
        for over in [BG, SURFACE, SURFACE_2] {
            for fg in [status, TEXT, ACCENT] {
                need(fg, Ground::Tint { status, over }, TEXT_CONTRAST, "label");
            }
        }
    }
    rules
});

/// Whether the background is on the scheme's side of the text: darker in a
/// dark palette, lighter in a light one.
pub(super) fn suits_scheme(colors: &Colors, scheme: Scheme) -> bool {
    let darker = colors[BG].luminance() < colors[TEXT].luminance();
    darker == (scheme == Scheme::Dark)
}

/// Checks the scheme's direction and every rule.
pub(super) fn check(colors: &Colors, scheme: Scheme, problems: &mut Vec<Problem>) {
    let name = scheme.as_str();
    if !suits_scheme(colors, scheme) {
        problems.push(Problem::new(
            format!("{name}.bg"),
            match scheme {
                Scheme::Dark => "a dark palette needs a background darker than its text",
                Scheme::Light => "a light palette needs a background lighter than its text",
            },
        ));
    }
    problems.extend(
        RULES
            .iter()
            .filter(|rule| !rule.holds(colors))
            .map(|rule| rule.problem(name, colors)),
    );
}
