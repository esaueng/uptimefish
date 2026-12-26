//! `uptimefish theme`: work on theme pack files offline, with no
//! configuration or database, so people and agents can check a pack before
//! they store it.

use std::io::Read;
use std::path::{Path, PathBuf};

use uptimefish_api::actions::THEME_GUIDE;
use uptimefish_core::theme::{THEME_JSON_SCHEMA, ThemePack};

#[derive(Debug, clap::Subcommand)]
pub enum ThemeCommand {
    /// Print the Fish theme's colours as a theme pack, to start from.
    Fish,
    /// Check a theme pack file and list every problem.
    Validate {
        /// The pack, or - for standard input.
        file: PathBuf,
    },
    /// Print the stylesheet a valid theme pack compiles to.
    Css {
        /// The pack, or - for standard input.
        file: PathBuf,
    },
    /// Print the theme pack format as a JSON Schema.
    Schema,
    /// Print the theming guide, in Markdown.
    Guide,
}

/// Runs `command`, reading `-` from `stdin`. `Ok` is what to print; `Err`
/// is what went wrong, such as every problem with an invalid pack.
pub fn theme(command: &ThemeCommand, stdin: impl Read) -> Result<String, String> {
    match command {
        ThemeCommand::Fish => serde_json::to_string_pretty(&ThemePack::fish())
            .map_err(|e| format!("could not write the pack: {e}")),
        ThemeCommand::Schema => Ok(THEME_JSON_SCHEMA.trim_end().to_owned()),
        ThemeCommand::Guide => Ok(THEME_GUIDE.trim_end().to_owned()),
        ThemeCommand::Validate { file } => read_pack(file, stdin).map(|_| "valid".to_owned()),
        ThemeCommand::Css { file } => read_pack(file, stdin).map(|pack| pack.css()),
    }
}

/// Reads and checks the pack in `file`, or `stdin` for `-`.
fn read_pack(file: &Path, mut stdin: impl Read) -> Result<ThemePack, String> {
    let name = file.display();
    let mut text = String::new();
    if file == Path::new("-") {
        stdin
            .read_to_string(&mut text)
            .map_err(|e| format!("could not read standard input: {e}"))?;
    } else {
        text = std::fs::read_to_string(file).map_err(|e| format!("could not read {name}: {e}"))?;
    }
    let value: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("{name} is not JSON: {e}"))?;
    ThemePack::parse(value).map_err(|problems| {
        let mut out = format!("{name} is not a valid theme pack:");
        for problem in problems {
            out.push_str("\n  ");
            out.push_str(&problem.to_string());
        }
        out
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(command: ThemeCommand, stdin: &str) -> Result<String, String> {
        theme(&command, stdin.as_bytes())
    }

    fn stdin_file() -> PathBuf {
        PathBuf::from("-")
    }

    #[test]
    fn the_fish_pack_validates_and_compiles() {
        let fish = run(ThemeCommand::Fish, "").unwrap();
        assert_eq!(
            run(ThemeCommand::Validate { file: stdin_file() }, &fish).unwrap(),
            "valid"
        );
        let css = run(ThemeCommand::Css { file: stdin_file() }, &fish).unwrap();
        assert!(css.contains("--bg: #052939;"), "{css}");
        assert!(css.contains("--bg: #fdf5e4;"), "{css}");
    }

    #[test]
    fn every_problem_is_listed_with_its_path() {
        let error = run(
            ThemeCommand::Validate { file: stdin_file() },
            r#"{"schema": 1, "name": "", "radius": 99, "sparkle": true}"#,
        )
        .unwrap_err();
        assert!(error.starts_with("- is not a valid theme pack:"), "{error}");
        for line in ["\n  sparkle: ", "\n  radius: ", "\n  name: "] {
            assert!(error.contains(line), "{line}: {error}");
        }
        let error = run(ThemeCommand::Css { file: stdin_file() }, "{nope").unwrap_err();
        assert!(error.starts_with("- is not JSON"), "{error}");
    }

    #[test]
    fn files_are_read_and_missing_ones_reported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pack.json");
        std::fs::write(&path, r#"{"schema": 1, "name": "Square", "radius": 0}"#).unwrap();
        let css = run(ThemeCommand::Css { file: path }, "").unwrap();
        assert!(css.contains("--r-card: 0px;"), "{css}");
        let missing = dir.path().join("missing.json");
        let error = run(ThemeCommand::Validate { file: missing }, "").unwrap_err();
        assert!(error.starts_with("could not read"), "{error}");
    }

    #[test]
    fn the_schema_and_guide_are_printed() {
        let schema = run(ThemeCommand::Schema, "").unwrap();
        let schema: serde_json::Value = serde_json::from_str(&schema).unwrap();
        assert_eq!(schema["properties"]["schema"]["const"], 1);
        assert!(
            run(ThemeCommand::Guide, "")
                .unwrap()
                .starts_with("# Theming")
        );
    }
}
