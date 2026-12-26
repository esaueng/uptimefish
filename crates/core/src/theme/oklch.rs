//! Conversion between sRGB and OKLCH: lightness, chroma and hue, spaced
//! the way people see them. Moving a colour's lightness here keeps its hue,
//! which mixing with black or white does not.
//!
//! The matrices are Björn Ottosson's
//! (<https://bottosson.github.io/posts/oklab/>).

use super::Color;

/// Below this chroma a colour is a grey and its hue is only rounding noise.
const GREY: f64 = 0.000_5;

impl Color {
    /// This colour in OKLCH: lightness from 0 to 1, chroma from 0 (grey) to
    /// about 0.32, and hue in degrees from 0 to 360. A grey has chroma and
    /// hue 0.
    pub fn oklch(self) -> [f64; 3] {
        let [r, g, b] = self.linear();
        let l = (0.412_221_470_8 * r + 0.536_332_536_3 * g + 0.051_445_992_9 * b).cbrt();
        let m = (0.211_903_498_2 * r + 0.680_699_545_1 * g + 0.107_396_956_6 * b).cbrt();
        let s = (0.088_302_461_9 * r + 0.281_718_837_6 * g + 0.629_978_700_5 * b).cbrt();
        let lightness = 0.210_454_255_3 * l + 0.793_617_785_0 * m - 0.004_072_046_8 * s;
        let a = 1.977_998_495_1 * l - 2.428_592_205_0 * m + 0.450_593_709_9 * s;
        let b = 0.025_904_037_1 * l + 0.782_771_766_2 * m - 0.808_675_766_0 * s;
        let chroma = a.hypot(b);
        if chroma < GREY {
            [lightness, 0.0, 0.0]
        } else {
            [lightness, chroma, b.atan2(a).to_degrees().rem_euclid(360.0)]
        }
    }

    /// The sRGB colour nearest to an OKLCH one. A colour outside sRGB keeps
    /// its lightness and hue and loses only as much chroma as it must, so a
    /// ramp of one hue stays that hue. Lightness is held to 0 to 1.
    #[must_use]
    pub fn from_oklch(lightness: f64, chroma: f64, hue: f64) -> Self {
        let lightness = lightness.clamp(0.0, 1.0);
        let chroma = chroma.max(0.0);
        let (sin, cos) = hue.to_radians().sin_cos();
        let at = |chroma: f64| linear_srgb(lightness, chroma * cos, chroma * sin);
        let fits = |rgb: &[f64; 3]| rgb.iter().all(|c| (-0.000_1..=1.000_1).contains(c));
        let mut rgb = at(chroma);
        if !fits(&rgb) {
            let (mut inside, mut outside) = (0.0, chroma);
            for _ in 0..12 {
                let middle = f64::midpoint(inside, outside);
                if fits(&at(middle)) {
                    inside = middle;
                } else {
                    outside = middle;
                }
            }
            rgb = at(inside);
        }
        Self(rgb.map(encode))
    }
}

/// OKLab to linear sRGB, which may lie outside 0 to 1.
fn linear_srgb(lightness: f64, a: f64, b: f64) -> [f64; 3] {
    let cube = |x: f64| x * x * x;
    let l = cube(lightness + 0.396_337_777_4 * a + 0.215_803_757_3 * b);
    let m = cube(lightness - 0.105_561_345_8 * a - 0.063_854_172_8 * b);
    let s = cube(lightness - 0.089_484_177_5 * a - 1.291_485_548_0 * b);
    [
        4.076_741_662_1 * l - 3.307_711_591_3 * m + 0.230_969_929_2 * s,
        -1.268_438_004_6 * l + 2.609_757_401_1 * m - 0.341_319_396_5 * s,
        -0.004_196_086_3 * l - 0.703_418_614_7 * m + 1.707_614_700_9 * s,
    ]
}

/// One linear channel as an sRGB byte.
fn encode(linear: f64) -> u8 {
    let c = linear.clamp(0.0, 1.0);
    let c = if c <= 0.003_130_8 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    };
    // In 0..=255 by construction, so the cast cannot truncate.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    {
        (c * 255.0).round() as u8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_colours_convert() {
        // Reference values from CSS Color 4 and oklch.com.
        for (hex, [l, c, h]) in [
            ("#ff0000", [0.628, 0.2577, 29.23]),
            ("#00ff00", [0.8664, 0.2948, 142.5]),
            ("#0000ff", [0.452, 0.3132, 264.05]),
            ("#ffff00", [0.968, 0.211, 109.77]),
        ] {
            let [l2, c2, h2] = hex.parse::<Color>().unwrap().oklch();
            assert!((l - l2).abs() < 0.001, "{hex} lightness {l2}");
            assert!((c - c2).abs() < 0.001, "{hex} chroma {c2}");
            assert!((h - h2).abs() < 0.1, "{hex} hue {h2}");
        }
    }

    #[test]
    fn colours_survive_the_round_trip() {
        for r in (0..=255).step_by(17) {
            for g in (0..=255).step_by(17) {
                for b in (0..=255).step_by(17) {
                    let color = Color([r, g, b]);
                    let [l, c, h] = color.oklch();
                    assert_eq!(Color::from_oklch(l, c, h), color);
                }
            }
        }
    }

    #[test]
    fn greys_have_no_hue() {
        for v in 0..=255 {
            let [_, chroma, hue] = Color([v, v, v]).oklch();
            assert_eq!((chroma, hue), (0.0, 0.0), "{v}");
        }
    }

    /// Asking for more colour than sRGB holds gives up chroma, not hue or
    /// lightness.
    #[test]
    fn out_of_gamut_colours_keep_hue_and_lightness() {
        for hue in (0..360).step_by(15).map(f64::from) {
            for lightness in [0.3, 0.5, 0.7, 0.9] {
                let [l, c, h] = Color::from_oklch(lightness, 0.4, hue).oklch();
                assert!((l - lightness).abs() < 0.01, "{hue} {lightness}: {l}");
                assert!(c > 0.01 && c < 0.4);
                let off = (h - hue + 180.0).rem_euclid(360.0) - 180.0;
                assert!(off.abs() < 4.0, "{hue} {lightness}: {h}");
            }
        }
        assert_eq!(Color::from_oklch(1.2, 0.3, 40.0), Color::WHITE);
        assert_eq!(Color::from_oklch(-1.0, 0.3, 40.0), Color::BLACK);
    }
}
