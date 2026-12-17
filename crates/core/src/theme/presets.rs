//! The themes that come with Uptime Fish. Each is an ordinary theme pack
//! with both colour schemes, held to the same checks as any other, so an
//! account can use one as it is or start a theme of its own from it.

use super::{FontStack, Fonts, Palette, THEME_SCHEMA, ThemePack, rgb};

/// A theme that comes with Uptime Fish.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Preset {
    /// Its name in a link, such as `deep-sea`.
    pub slug: &'static str,
    /// Its name as shown, and the name of a pack made from it.
    pub name: &'static str,
    /// One sentence on how it looks.
    pub description: &'static str,
    pub dark: Palette,
    pub light: Palette,
    pub fonts: Fonts,
    pub radius: Option<u8>,
}

impl Preset {
    /// The preset with this slug.
    pub fn find(slug: &str) -> Option<&'static Self> {
        PRESETS.iter().find(|preset| preset.slug == slug)
    }

    /// The preset as a theme pack.
    pub fn pack(&self) -> ThemePack {
        ThemePack {
            schema: THEME_SCHEMA,
            name: self.name.to_owned(),
            dark: Some(self.dark),
            light: Some(self.light),
            fonts: self.fonts,
            radius: self.radius,
        }
    }
}

/// Every built-in theme, in the order they are offered.
pub static PRESETS: [Preset; 5] = [
    Preset {
        slug: "deep-sea",
        name: "Deep Sea",
        description: "Navy and bright blue, with geometric type and soft corners.",
        dark: Palette {
            bg: rgb(0x0b_16_30),
            surface: rgb(0x10_1d_3b),
            surface_2: rgb(0x16_26_48),
            surface_3: rgb(0x1d_30_58),
            border: rgb(0x2b_3d_66),
            border_strong: rgb(0x6f_84_b0),
            text: rgb(0xe6_ec_ff),
            text_2: rgb(0xcd_d6_f2),
            muted: rgb(0x9f_b0_d6),
            accent: rgb(0x7c_c4_ff),
            focus: rgb(0x7c_c4_ff),
            primary: rgb(0x7c_c4_ff),
            primary_text: rgb(0x0b_16_30),
            button: rgb(0x1f_33_60),
            danger: rgb(0xff_8b_7a),
            danger_text: rgb(0x0b_16_30),
            up: rgb(0x6e_e0_b0),
            warn: rgb(0xf5_b8_60),
            down: rgb(0xff_8b_7a),
            paused: rgb(0xa9_b6_d0),
            maint: rgb(0xd6_b0_ff),
        },
        light: Palette {
            bg: rgb(0xf3_f6_fc),
            surface: rgb(0xff_ff_ff),
            surface_2: rgb(0xe9_ee_f8),
            surface_3: rgb(0xdb_e3_f3),
            border: rgb(0xc9_d3_e6),
            border_strong: rgb(0x5f_6f_8f),
            text: rgb(0x0f_1d_3a),
            text_2: rgb(0x22_33_5a),
            muted: rgb(0x4a_5a_7c),
            accent: rgb(0x1d_5f_b8),
            focus: rgb(0x1d_5f_b8),
            primary: rgb(0x1d_4f_9c),
            primary_text: rgb(0xff_ff_ff),
            button: rgb(0xe3_e9_f5),
            danger: rgb(0xb3_26_1e),
            danger_text: rgb(0xff_ff_ff),
            up: rgb(0x0d_6b_4a),
            warn: rgb(0x8a_52_00),
            down: rgb(0xb3_26_1e),
            paused: rgb(0x4f_5d_75),
            maint: rgb(0x6b_3f_a0),
        },
        fonts: Fonts {
            body: Some(FontStack::Geometric),
            headings: Some(FontStack::Geometric),
        },
        radius: Some(10),
    },
    Preset {
        slug: "kelp",
        name: "Kelp",
        description: "Forest greens, with humanist type and book-serif headings.",
        dark: Palette {
            bg: rgb(0x0c_1f_17),
            surface: rgb(0x11_28_1e),
            surface_2: rgb(0x17_31_26),
            surface_3: rgb(0x1e_3c_2f),
            border: rgb(0x2c_4a_3c),
            border_strong: rgb(0x6f_95_85),
            text: rgb(0xe8_f3_e4),
            text_2: rgb(0xd0_e2_ca),
            muted: rgb(0xa3_bf_a9),
            accent: rgb(0x9f_e0_8a),
            focus: rgb(0xc6_e8_6b),
            primary: rgb(0x9f_e0_8a),
            primary_text: rgb(0x0c_1f_17),
            button: rgb(0x20_40_2f),
            danger: rgb(0xff_9a_7a),
            danger_text: rgb(0x0c_1f_17),
            up: rgb(0x7b_e0_a0),
            warn: rgb(0xf0_c0_60),
            down: rgb(0xff_9a_7a),
            paused: rgb(0xae_bf_b4),
            maint: rgb(0xc0_b0_f0),
        },
        light: Palette {
            bg: rgb(0xf4_f7_ef),
            surface: rgb(0xfb_fd_f7),
            surface_2: rgb(0xe9_f0_e1),
            surface_3: rgb(0xdc_e6_d1),
            border: rgb(0xc8_d5_bb),
            border_strong: rgb(0x62_75_66),
            text: rgb(0x13_26_1b),
            text_2: rgb(0x24_39_2c),
            muted: rgb(0x4b_60_52),
            accent: rgb(0x2c_6a_2a),
            focus: rgb(0x2c_6a_2a),
            primary: rgb(0x24_56_2b),
            primary_text: rgb(0xff_ff_ff),
            button: rgb(0xe2_ea_db),
            danger: rgb(0xa8_36_1e),
            danger_text: rgb(0xff_ff_ff),
            up: rgb(0x1c_6b_3a),
            warn: rgb(0x7f_52_00),
            down: rgb(0xa8_36_1e),
            paused: rgb(0x4d_5e_55),
            maint: rgb(0x66_44_9a),
        },
        fonts: Fonts {
            body: Some(FontStack::Humanist),
            headings: Some(FontStack::Book),
        },
        radius: Some(6),
    },
    Preset {
        slug: "coral",
        name: "Coral",
        description: "Plum and coral, with rounded type and round corners.",
        dark: Palette {
            bg: rgb(0x24_14_20),
            surface: rgb(0x2d_19_28),
            surface_2: rgb(0x36_1f_30),
            surface_3: rgb(0x42_27_3b),
            border: rgb(0x57_35_46),
            border_strong: rgb(0xa2_7a_8e),
            text: rgb(0xfb_e9_ee),
            text_2: rgb(0xf0_d6_de),
            muted: rgb(0xcf_ad_b9),
            accent: rgb(0xff_9f_b2),
            focus: rgb(0xff_b3_8a),
            primary: rgb(0xff_9f_b2),
            primary_text: rgb(0x24_14_20),
            button: rgb(0x4a_2c_40),
            danger: rgb(0xff_8f_7a),
            danger_text: rgb(0x24_14_20),
            up: rgb(0x8f_e0_b8),
            warn: rgb(0xff_c4_6b),
            down: rgb(0xff_8f_7a),
            paused: rgb(0xc4_b0_ba),
            maint: rgb(0xc9_b3_ff),
        },
        light: Palette {
            bg: rgb(0xff_f5_f2),
            surface: rgb(0xff_fb_fa),
            surface_2: rgb(0xfd_e9_e4),
            surface_3: rgb(0xf8_da_d3),
            border: rgb(0xef_cd_c5),
            border_strong: rgb(0x8a_66_70),
            text: rgb(0x3a_16_26),
            text_2: rgb(0x4e_24_34),
            muted: rgb(0x74_50_5c),
            accent: rgb(0xb0_2a_55),
            focus: rgb(0xb0_2a_55),
            primary: rgb(0xb0_2a_55),
            primary_text: rgb(0xff_ff_ff),
            button: rgb(0xfb_e2_dc),
            danger: rgb(0xa8_28_1e),
            danger_text: rgb(0xff_ff_ff),
            up: rgb(0x19_69_4a),
            warn: rgb(0x8a_4c_00),
            down: rgb(0xa8_28_1e),
            paused: rgb(0x6a_56_60),
            maint: rgb(0x6c_3a_a0),
        },
        fonts: Fonts {
            body: Some(FontStack::Rounded),
            headings: Some(FontStack::Rounded),
        },
        radius: Some(16),
    },
    Preset {
        slug: "sonar",
        name: "Sonar",
        description: "Green on black like a terminal, monospace and square.",
        dark: Palette {
            bg: rgb(0x05_0a_07),
            surface: rgb(0x0a_12_0d),
            surface_2: rgb(0x0f_1a_13),
            surface_3: rgb(0x16_24_1b),
            border: rgb(0x1f_35_27),
            border_strong: rgb(0x3f_8a_5a),
            text: rgb(0xb8_f5_c8),
            text_2: rgb(0x9f_e0_b0),
            muted: rgb(0x7f_b8_92),
            accent: rgb(0x6d_ff_9e),
            focus: rgb(0x6d_ff_9e),
            primary: rgb(0x6d_ff_9e),
            primary_text: rgb(0x05_0a_07),
            button: rgb(0x12_26_1a),
            danger: rgb(0xff_6b_5a),
            danger_text: rgb(0x05_0a_07),
            up: rgb(0x6d_ff_9e),
            warn: rgb(0xff_d2_5a),
            down: rgb(0xff_6b_5a),
            paused: rgb(0x8f_a8_98),
            maint: rgb(0x7f_c8_ff),
        },
        light: Palette {
            bg: rgb(0xf1_f6_ee),
            surface: rgb(0xf8_fb_f6),
            surface_2: rgb(0xe6_ef_e2),
            surface_3: rgb(0xd8_e6_d3),
            border: rgb(0xc3_d4_bd),
            border_strong: rgb(0x5a_74_62),
            text: rgb(0x0d_24_14),
            text_2: rgb(0x1c_35_24),
            muted: rgb(0x43_60_4c),
            accent: rgb(0x0f_6b_33),
            focus: rgb(0x0f_6b_33),
            primary: rgb(0x0f_5a_2c),
            primary_text: rgb(0xf1_f6_ee),
            button: rgb(0xe0_eb_dc),
            danger: rgb(0xa3_2a_1c),
            danger_text: rgb(0xff_ff_ff),
            up: rgb(0x0f_6b_33),
            warn: rgb(0x7a_52_00),
            down: rgb(0xa3_2a_1c),
            paused: rgb(0x4c_5c_52),
            maint: rgb(0x1f_5a_8a),
        },
        fonts: Fonts {
            body: Some(FontStack::Mono),
            headings: Some(FontStack::Mono),
        },
        radius: Some(0),
    },
    Preset {
        slug: "newsprint",
        name: "Newsprint",
        description: "Black and white like a newspaper, with book-serif headings.",
        dark: Palette {
            bg: rgb(0x14_14_14),
            surface: rgb(0x1b_1b_1b),
            surface_2: rgb(0x23_23_23),
            surface_3: rgb(0x2d_2d_2d),
            border: rgb(0x3a_3a_3a),
            border_strong: rgb(0x8a_8a_8a),
            text: rgb(0xf2_f0_eb),
            text_2: rgb(0xdc_da_d4),
            muted: rgb(0xb0_ae_a8),
            accent: rgb(0xf2_f0_eb),
            focus: rgb(0xff_d8_4d),
            primary: rgb(0xf2_f0_eb),
            primary_text: rgb(0x14_14_14),
            button: rgb(0x2a_2a_2a),
            danger: rgb(0xff_8a_7a),
            danger_text: rgb(0x14_14_14),
            up: rgb(0x8f_d4_a8),
            warn: rgb(0xf0_c0_70),
            down: rgb(0xff_8a_7a),
            paused: rgb(0xb8_b8_b8),
            maint: rgb(0xc4_b8_f0),
        },
        light: Palette {
            bg: rgb(0xf7_f5_f0),
            surface: rgb(0xff_fe_fb),
            surface_2: rgb(0xee_eb_e4),
            surface_3: rgb(0xe2_de_d5),
            border: rgb(0xd2_cd_c2),
            border_strong: rgb(0x6e_6a_62),
            text: rgb(0x16_15_13),
            text_2: rgb(0x2b_29_25),
            muted: rgb(0x55_52_4c),
            accent: rgb(0x16_15_13),
            focus: rgb(0x1a_4f_d0),
            primary: rgb(0x16_15_13),
            primary_text: rgb(0xf7_f5_f0),
            button: rgb(0xeb_e7_df),
            danger: rgb(0xa8_26_1c),
            danger_text: rgb(0xff_ff_ff),
            up: rgb(0x1d_66_40),
            warn: rgb(0x7d_4f_00),
            down: rgb(0xa8_26_1c),
            paused: rgb(0x57_53_4c),
            maint: rgb(0x5a_3d_94),
        },
        fonts: Fonts {
            body: Some(FontStack::System),
            headings: Some(FontStack::Book),
        },
        radius: Some(2),
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_preset_passes_the_checks() {
        for preset in &PRESETS {
            let pack = preset.pack();
            assert_eq!(pack.validate(), Vec::new(), "{}", preset.name);
            let json = serde_json::to_value(&pack).unwrap();
            assert_eq!(ThemePack::parse(json).unwrap(), pack, "{}", preset.name);
        }
    }

    #[test]
    fn presets_are_found_by_slug_and_named_once() {
        for preset in &PRESETS {
            assert_eq!(Preset::find(preset.slug), Some(preset));
            assert!(
                preset
                    .slug
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c == '-'),
                "{}",
                preset.slug
            );
        }
        let mut slugs: Vec<_> = PRESETS.iter().map(|p| p.slug).collect();
        slugs.sort_unstable();
        slugs.dedup();
        assert_eq!(slugs.len(), PRESETS.len());
        assert_eq!(Preset::find("fish"), None);
        assert_eq!(Preset::find(""), None);
    }
}
