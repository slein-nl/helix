//! How the window looks: the terminals' font and colours, the window's own
//! colours, and the title bar. Set under `"appearance"` in the config; every
//! key is optional and falls back to the defaults below.
//!
//! ```json
//! "appearance": {
//!   "font-family": "Cascadia Mono",
//!   "font-size": 13,
//!   "padding": 8,
//!   "cursor": "bar",
//!   "cursor-blink": false,
//!   "foreground": "#CCCCCC",
//!   "background": "#000000",
//!   "cursor-color": "#FFFFFF",
//!   "selection-foreground": "#0C0C0C",
//!   "selection-background": "#FFFFFF",
//!   "palette": ["#0C0C0C", "#C50F1F", "…16 colours, ANSI order"],
//!   "ui-font-family": "Segoe UI",
//!   "titlebar": "custom",
//!   "colors": { "bar": "#000000", "accent": "#3A96DD", "red": "#E74856" },
//!   "status-colors": { "working": "#3B78FF", "reviewing": "#B4009E" }
//! }
//! ```
//!
//! `font-size` is in points. `cursor` is the terminals' cursor until a
//! program sets its own (`bar`, `block` or `underline`). `titlebar` is
//! `custom` (the session bar is the title bar) or `system`.
//!
//! `colors` sets the window's own colours: `background` (behind the panes),
//! `bar`, `card`, `card-active`, `accent` (the active card), `attention`,
//! `divider`, `text`, `text-active`, `dim`, `error`, `status` (a status no
//! entry names), `panel-background`, `panel-selected`, `panel-border`,
//! `panel-text`, and the named colours panels use: `red`, `green`, `yellow`,
//! `blue`, `magenta`, `cyan`, `white` and their `bright_` forms.
//!
//! `status-colors` colours a session's status by its first word, over the
//! defaults (`working`, `waiting`, `idle`, `exited` and their synonyms).

use std::collections::BTreeMap;

use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cursor {
    Bar,
    Block,
    Underline,
}

#[derive(Clone, Debug)]
pub struct Theme {
    pub font_family: String,
    /// In points.
    pub font_size: f32,
    pub padding: f32,
    pub cursor: Cursor,
    pub cursor_blink: bool,
    pub foreground: u32,
    pub background: u32,
    pub cursor_color: u32,
    pub selection_foreground: u32,
    pub selection_background: u32,
    pub palette: [u32; 16],
    pub ui_font_family: String,
    pub system_titlebar: bool,
    /// The window's own colours by name; see the module docs.
    colors: BTreeMap<String, u32>,
    /// Status colours by first word.
    status: BTreeMap<String, u32>,
}

/// The Windows Terminal "Campbell" scheme.
const CAMPBELL: [u32; 16] = [
    0x0C0C0C, 0xC50F1F, 0x13A10E, 0xC19C00, 0x0037DA, 0x881798, 0x3A96DD, 0xCCCCCC,
    0x767676, 0xE74856, 0x16C60C, 0xF9F1A5, 0x3B78FF, 0xB4009E, 0x61D6D6, 0xF2F2F2,
];

const COLORS: &[(&str, u32)] = &[
    ("background", 0x000000),
    ("bar", 0x000000),
    ("card", 0x2A2A2A),
    ("card-active", 0x3A3A3A),
    ("accent", 0x3A96DD),
    ("attention", 0xF9A825),
    ("divider", 0x333333),
    ("text", 0xB0B0B0),
    ("text-active", 0xF2F2F2),
    ("dim", 0x767676),
    ("error", 0xE74856),
    ("status", 0x555555),
    ("panel-background", 0x000000),
    ("panel-selected", 0x2C3E50),
    ("panel-border", 0x333333),
    ("panel-text", 0xCCCCCC),
    // Named colours for panels, readable on the panel background.
    ("red", 0xE74856),
    ("green", 0x16C60C),
    ("yellow", 0xC19C00),
    ("blue", 0x3B8EEA),
    ("magenta", 0xC266D9),
    ("cyan", 0x3A96DD),
    ("white", 0xCCCCCC),
    ("bright_red", 0xFF6E6E),
    ("bright_green", 0x5AF78E),
    ("bright_yellow", 0xF9F1A5),
    ("bright_blue", 0x6CA8FF),
    ("bright_magenta", 0xF27AF2),
    ("bright_cyan", 0x61D6D6),
    ("bright_white", 0xF2F2F2),
];

const STATUS: &[(&str, u32)] = &[
    ("working", 0x3B78FF),
    ("running", 0x3B78FF),
    ("busy", 0x3B78FF),
    ("waiting", 0xF9A825),
    ("input", 0xF9A825),
    ("permission", 0xF9A825),
    ("idle", 0x16C60C),
    ("done", 0x16C60C),
    ("ready", 0x16C60C),
    ("exited", 0xE74856),
    ("failed", 0xE74856),
    ("error", 0xE74856),
];

impl Default for Theme {
    fn default() -> Self {
        Theme {
            font_family: "Cascadia Mono".into(),
            font_size: 13.,
            padding: 8.,
            cursor: Cursor::Bar,
            cursor_blink: false,
            foreground: 0xCCCCCC,
            background: 0x000000,
            cursor_color: 0xFFFFFF,
            selection_foreground: 0x0C0C0C,
            selection_background: 0xFFFFFF,
            palette: CAMPBELL,
            ui_font_family: "Segoe UI".into(),
            system_titlebar: false,
            colors: COLORS.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
            status: STATUS.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
        }
    }
}

impl Theme {
    /// The defaults with `appearance` over them; problems go to `errors`.
    pub fn load(appearance: Option<&Value>, errors: &mut Vec<String>) -> Self {
        let mut theme = Theme::default();
        let Some(appearance) = appearance else {
            return theme;
        };
        let Value::Object(map) = appearance else {
            errors.push("appearance: expected an object".into());
            return theme;
        };
        for (key, value) in map {
            let mut bad = |what: &str| errors.push(format!("appearance.{key}: expected {what}"));
            match key.as_str() {
                "font-family" => match value.as_str() {
                    Some(s) => theme.font_family = s.into(),
                    None => bad("a font name"),
                },
                "ui-font-family" => match value.as_str() {
                    Some(s) => theme.ui_font_family = s.into(),
                    None => bad("a font name"),
                },
                "font-size" => match value.as_f64().filter(|n| *n > 0.) {
                    Some(n) => theme.font_size = n as f32,
                    None => bad("a size in points"),
                },
                "padding" => match value.as_f64().filter(|n| *n >= 0.) {
                    Some(n) => theme.padding = n as f32,
                    None => bad("a number of pixels"),
                },
                "cursor" => match value.as_str() {
                    Some("bar") => theme.cursor = Cursor::Bar,
                    Some("block") => theme.cursor = Cursor::Block,
                    Some("underline") => theme.cursor = Cursor::Underline,
                    _ => bad("bar, block or underline"),
                },
                "cursor-blink" => match value.as_bool() {
                    Some(b) => theme.cursor_blink = b,
                    None => bad("true or false"),
                },
                "titlebar" => match value.as_str() {
                    Some("custom") => theme.system_titlebar = false,
                    Some("system") => theme.system_titlebar = true,
                    _ => bad("custom or system"),
                },
                "foreground" | "background" | "cursor-color" | "selection-foreground"
                | "selection-background" => match color(value) {
                    Some(c) => {
                        *match key.as_str() {
                            "foreground" => &mut theme.foreground,
                            "background" => &mut theme.background,
                            "cursor-color" => &mut theme.cursor_color,
                            "selection-foreground" => &mut theme.selection_foreground,
                            _ => &mut theme.selection_background,
                        } = c
                    }
                    None => bad("a colour like #RRGGBB"),
                },
                "palette" => match value.as_array().map(|a| a.iter().map(color).collect::<Option<Vec<_>>>()) {
                    Some(Some(colors)) if colors.len() == 16 => theme.palette.copy_from_slice(&colors),
                    _ => bad("16 colours like #RRGGBB"),
                },
                "colors" | "status-colors" => {
                    let Value::Object(entries) = value else {
                        bad("an object of colours");
                        continue;
                    };
                    for (name, value) in entries {
                        let Some(c) = color(value) else {
                            errors.push(format!("appearance.{key}.{name}: expected a colour like #RRGGBB"));
                            continue;
                        };
                        if key == "colors" {
                            if !theme.colors.contains_key(name) {
                                errors.push(format!("appearance.colors.{name}: unknown colour"));
                                continue;
                            }
                            theme.colors.insert(name.clone(), c);
                        } else {
                            theme.status.insert(name.to_lowercase(), c);
                        }
                    }
                }
                other => errors.push(format!("appearance.{other}: unknown setting")),
            }
        }
        theme
    }

    /// One of the window's own colours (see the module docs).
    pub fn color(&self, name: &str) -> u32 {
        self.colors.get(name).copied().unwrap_or(0xFF00FF)
    }

    /// A named colour for panel text, if `name` is one.
    pub fn named(&self, name: &str) -> Option<u32> {
        const NAMES: [&str; 14] = [
            "red", "green", "yellow", "blue", "magenta", "cyan", "white",
            "bright_red", "bright_green", "bright_yellow", "bright_blue", "bright_magenta",
            "bright_cyan", "bright_white",
        ];
        NAMES.contains(&name).then(|| self.color(name))
    }

    /// A session status's colour, by its first word ("exited 1" is exited).
    pub fn status_color(&self, status: &str) -> u32 {
        let word = status.split_whitespace().next().unwrap_or("").to_lowercase();
        self.status.get(&word).copied().unwrap_or_else(|| self.color("status"))
    }
}

/// `#RRGGBB` or `RRGGBB`.
fn color(value: &Value) -> Option<u32> {
    let text = value.as_str()?.trim();
    let hex = text.strip_prefix('#').unwrap_or(text);
    (hex.len() == 6).then(|| u32::from_str_radix(hex, 16).ok()).flatten()
}

#[cfg(test)]
mod tests {
    use core::prelude::v1::test;

    use super::*;
    use serde_json::json;

    #[test]
    fn defaults_and_overrides() {
        let mut errors = Vec::new();
        let theme = Theme::load(
            Some(&json!({
                "font-size": 11.5,
                "cursor": "block",
                "background": "#101010",
                "colors": { "accent": "ff0000", "nope": "#000000" },
                "status-colors": { "Reviewing": "#00FF00" },
                "palette": ["#000000"],
                "titlebar": "system",
            })),
            &mut errors,
        );
        assert_eq!(theme.font_size, 11.5);
        assert_eq!(theme.cursor, Cursor::Block);
        assert_eq!(theme.background, 0x101010);
        assert_eq!(theme.color("accent"), 0xFF0000);
        assert_eq!(theme.color("bar"), 0x000000);
        assert!(theme.system_titlebar);
        assert_eq!(theme.palette, CAMPBELL);
        assert_eq!(theme.status_color("reviewing now"), 0x00FF00);
        assert_eq!(theme.status_color("exited 1"), 0xE74856);
        assert_eq!(theme.status_color("something"), 0x555555);
        assert_eq!(theme.named("bright_cyan"), Some(0x61D6D6));
        assert_eq!(theme.named("accent"), None);
        assert_eq!(errors.len(), 2, "{errors:?}");
    }
}
