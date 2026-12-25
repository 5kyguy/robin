//! Theme roles from R2-D2's theme document.
//!
//! The file lives at `$XDG_STATE_HOME/r2-d2/theme.json` (default
//! `~/.local/state/r2-d2/theme.json`), written by the R2-D2 theme system
//! when a live config sync selects a theme. The document is the
//! `skyguy-visual` v3 shape: the roles sit under `colors.dark`. Only the
//! dark roles are read. Every tint the UI uses is one of these roles with
//! an alpha, computed here.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::error::{Error, Result};

/// One color. Alpha is 0–255.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba {
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    /// `role@NN%` from the visual spec. `percent` is 0–100.
    pub fn at(self, percent: u8) -> Self {
        let percent = percent.min(100);
        Self {
            a: ((u16::from(percent) * 255) / 100) as u8,
            ..self
        }
    }

    pub fn to_slint(self) -> slint::Color {
        slint::Color::from_argb_u8(self.a, self.r, self.g, self.b)
    }

    pub fn parse(text: &str) -> Option<Self> {
        let hex = text.trim().trim_start_matches('#');
        let value = u32::from_str_radix(hex, 16).ok()?;
        match hex.len() {
            6 => Some(Self::rgb(
                ((value >> 16) & 0xff) as u8,
                ((value >> 8) & 0xff) as u8,
                (value & 0xff) as u8,
            )),
            8 => Some(Self {
                r: ((value >> 24) & 0xff) as u8,
                g: ((value >> 16) & 0xff) as u8,
                b: ((value >> 8) & 0xff) as u8,
                a: (value & 0xff) as u8,
            }),
            _ => None,
        }
    }
}

/// Dark roles. `deep` and `spark` are optional chart colors.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Theme {
    pub bg: Rgba,
    pub surface: Rgba,
    pub line: Rgba,
    pub accent: Rgba,
    pub on_accent: Rgba,
    pub text: Rgba,
    pub muted: Rgba,
    pub danger: Rgba,
    pub on_danger: Rgba,
    pub warning: Rgba,
    pub on_warning: Rgba,
    pub deep: Rgba,
    pub spark: Rgba,
}

impl Theme {
    /// Cyan reference values from the visual spec.
    pub fn cyan() -> Self {
        Self::from_hex([
            "#061216", "#0E1E26", "#1E6A78", "#00E5FF", "#042028", "#E7FBFF", "#7EC8D4", "#FF2A4A",
            "#FFF5F6", "#FFB000", "#1A1200", "#031014", "#7AF7FF",
        ])
    }

    /// Monochrome pass. Hue is gone so a frame still has to read from value alone.
    pub fn black() -> Self {
        Self::from_hex([
            "#0C0C0C", "#161616", "#3A3A3A", "#E6E6E6", "#101010", "#F4F4F4", "#8E8E8E", "#D0D0D0",
            "#101010", "#A6A6A6", "#101010", "#080808", "#FFFFFF",
        ])
    }

    /// Dark roles for the White accent in R2-D2's `palette.toml`. This is
    /// the desktop fallback when a wallpaper cannot be read, and Robin's
    /// fallback when `theme.json` is missing.
    pub fn white() -> Self {
        Self::from_hex([
            "#0C0C0C", "#181818", "#4A4A4A", "#FFFFFF", "#0A0A0A", "#F7F7F7", "#A3A3A3", "#FF2A4A",
            "#2A0008", "#FFB000", "#2A2100", "#E6E6E6", "#F7F7F7",
        ])
    }

    fn from_hex(values: [&str; 13]) -> Self {
        let color = |index: usize| Rgba::parse(values[index]).expect("built-in theme color");
        Self {
            bg: color(0),
            surface: color(1),
            line: color(2),
            accent: color(3),
            on_accent: color(4),
            text: color(5),
            muted: color(6),
            danger: color(7),
            on_danger: color(8),
            warning: color(9),
            on_warning: color(10),
            deep: color(11),
            spark: color(12),
        }
    }

    pub fn load_str(text: &str) -> Result<Self> {
        let value: Value =
            serde_json::from_str(text).map_err(|e| Error::Message(format!("theme.json: {e}")))?;
        if let Some(contract) = value.get("contract").and_then(Value::as_str) {
            if contract != "skyguy-visual" {
                return Err(Error::Message(format!(
                    "theme.json: contract {contract} is not skyguy-visual"
                )));
            }
        }
        // v3 documents nest the roles under `colors.dark`; older notes put
        // `dark` at the top level or spelled it `Dark`. All three are read,
        // in that order, so a flat document still works.
        let roles = value
            .get("colors")
            .and_then(|colors| colors.get("dark"))
            .or_else(|| value.get("dark"))
            .or_else(|| value.get("Dark"))
            .unwrap_or(&value);
        let mut theme = Self::white();
        assign(&mut theme.bg, roles, "bg");
        assign(&mut theme.surface, roles, "surface");
        assign(&mut theme.line, roles, "line");
        assign(&mut theme.accent, roles, "accent");
        assign(&mut theme.on_accent, roles, "on_accent");
        assign(&mut theme.text, roles, "text");
        assign(&mut theme.muted, roles, "muted");
        assign(&mut theme.danger, roles, "danger");
        assign(&mut theme.on_danger, roles, "on_danger");
        assign(&mut theme.warning, roles, "warning");
        assign(&mut theme.on_warning, roles, "on_warning");
        assign(&mut theme.deep, roles, "deep");
        assign(&mut theme.spark, roles, "spark");
        Ok(theme)
    }

    pub fn load_path(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path).map_err(|e| Error::io(path, e))?;
        Self::load_str(&text)
    }
}

fn assign(slot: &mut Rgba, roles: &Value, key: &str) {
    let Some(raw) = roles.get(key).and_then(Value::as_str) else {
        return;
    };
    if let Some(color) = Rgba::parse(raw) {
        *slot = color;
    }
}

/// `$XDG_STATE_HOME/r2-d2/theme.json`, else `~/.local/state/r2-d2/theme.json`.
pub fn state_theme_path() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .unwrap_or_else(|| PathBuf::from(".local/state"));
    base.join("r2-d2").join("theme.json")
}

/// The desktop's theme document, or the White/monochrome fallback when
/// R2-D2's state directory has none (no R2-D2, or no theme picked yet).
pub fn load_user_or_default() -> Theme {
    let path = state_theme_path();
    Theme::load_path(&path).unwrap_or_else(|_| Theme::white())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cyan_matches_the_spec_hex() {
        let theme = Theme::cyan();
        assert_eq!(theme.bg, Rgba::rgb(0x06, 0x12, 0x16));
        assert_eq!(theme.accent, Rgba::rgb(0x00, 0xe5, 0xff));
        assert_eq!(theme.danger, Rgba::rgb(0xff, 0x2a, 0x4a));
        assert_eq!(theme.warning, Rgba::rgb(0xff, 0xb0, 0x00));
    }

    #[test]
    fn white_matches_the_r2d2_fallback() {
        let theme = Theme::white();
        assert_eq!(theme.bg, Rgba::rgb(0x0c, 0x0c, 0x0c));
        assert_eq!(theme.accent, Rgba::rgb(0xff, 0xff, 0xff));
        assert_eq!(theme.surface, Rgba::rgb(0x18, 0x18, 0x18));
        assert_eq!(theme.line, Rgba::rgb(0x4a, 0x4a, 0x4a));
    }

    #[test]
    fn a_missing_document_falls_back_to_white() {
        let root =
            std::env::temp_dir().join(format!("robin-theme-fallback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let had = std::env::var_os("XDG_STATE_HOME");
        std::env::set_var("XDG_STATE_HOME", &root);
        let theme = load_user_or_default();
        match had {
            Some(value) => std::env::set_var("XDG_STATE_HOME", value),
            None => std::env::remove_var("XDG_STATE_HOME"),
        }
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(theme, Theme::white());
    }

    #[test]
    fn alpha_percent_is_role_at() {
        let text = Theme::cyan().text.at(12);
        assert_eq!(text.r, 0xe7);
        assert_eq!(text.a, ((12 * 255) / 100) as u8);
    }

    #[test]
    fn dark_object_is_read_and_light_is_ignored() {
        let theme = Theme::load_str(
            r##"{"light":{"bg":"#ffffff","text":"#000000"},"dark":{"bg":"#111111","accent":"#abcdef"}}"##,
        )
        .unwrap();
        assert_eq!(theme.bg, Rgba::rgb(0x11, 0x11, 0x11));
        assert_eq!(theme.accent, Rgba::rgb(0xab, 0xcd, 0xef));
        assert_eq!(theme.text, Theme::white().text);
    }

    #[test]
    fn flat_object_works() {
        let theme = Theme::load_str(r##"{"surface":"#222222"}"##).unwrap();
        assert_eq!(theme.surface, Rgba::rgb(0x22, 0x22, 0x22));
    }

    /// The shape `r2-d2-theme-state activate` writes: `skyguy-visual` v3,
    /// dark roles under `colors.dark`, plus a revision.
    #[test]
    fn the_v3_state_document_is_read() {
        let theme = Theme::load_str(
            r##"{
              "colors": {
                "dark": {
                  "accent": "#FF2A4A", "bg": "#16080C", "danger": "#FF2A4A",
                  "deep": "#C01030", "line": "#8A3040", "muted": "#E09AA6",
                  "on_accent": "#2A0008", "on_danger": "#2A0008",
                  "on_spark": "#042028", "on_warning": "#2A2100",
                  "spark": "#00E5FF", "surface": "#261018", "text": "#FFE8EC",
                  "warning": "#FFB000"
                },
                "light": {"bg": "#FAFAFA"}
              },
              "contract": "skyguy-visual",
              "contract_version": 3,
              "revision": "4e973a692edd249d",
              "scheme": "fixed",
              "source": "#FF2A4A",
              "version": 3
            }"##,
        )
        .unwrap();
        assert_eq!(theme.bg, Rgba::rgb(0x16, 0x08, 0x0c));
        assert_eq!(theme.accent, Rgba::rgb(0xff, 0x2a, 0x4a));
        assert_eq!(theme.on_accent, Rgba::rgb(0x2a, 0x00, 0x08));
        assert_eq!(theme.line, Rgba::rgb(0x8a, 0x30, 0x40));
        assert_eq!(theme.deep, Rgba::rgb(0xc0, 0x10, 0x30));
        assert_eq!(theme.spark, Rgba::rgb(0x00, 0xe5, 0xff));
    }

    #[test]
    fn a_foreign_contract_is_rejected() {
        let error = Theme::load_str(
            r##"{"contract":"some-other-visual","colors":{"dark":{"bg":"#111111"}}}"##,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("skyguy-visual"), "{error}");
    }

    #[test]
    fn the_theme_document_lives_in_the_state_directory() {
        let path = state_theme_path();
        assert!(path.ends_with(Path::new("r2-d2/theme.json")));
        assert!(
            !path
                .components()
                .any(|c| c.as_os_str() == ".config" || c.as_os_str() == ".local/share"),
            "the consumer document is never in {path:?}"
        );
    }
}
