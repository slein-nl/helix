//! The configuration file: programs and key bindings.
//!
//! Found at `--config PATH`, `$HX_WORKSPACE_CONFIG`, or
//! `%APPDATA%\hx-workspace\config.json` (`~/.config/hx-workspace/config.json`
//! elsewhere). `"include": "other.json"` loads another file first; keys in
//! this one win, and a binding set to `null` removes one. In strings,
//! `{config_dir}` is the folder of the file it appears in and `{env:NAME}`
//! an environment variable.
//!
//! ```json
//! {
//!   "shell": ["powershell.exe", "-NoLogo"],
//!   "tab": { "argv": ["powershell.exe", "-NoLogo", "-NoExit", "-Command", "claude"], "cwd": "C:/work" },
//!   "keys": {
//!     "ctrl-alt-q": "stack-next",
//!     "ctrl-alt-g": { "run": ["powershell.exe", "-File", "{config_dir}/lazygit.ps1"] },
//!     "ctrl-alt-s": { "pick": {
//!       "title": "Sessions",
//!       "command": ["powershell.exe", "-File", "{config_dir}/sessions.ps1"],
//!       "run": ["powershell.exe", "-File", "{config_dir}/open.ps1", "{id}"]
//!     } }
//!   }
//! }
//! ```
//!
//! A picker's command prints a JSON array. Each item is shown by its
//! `label` field (or the field `"label"` names) and chosen with `run`,
//! whose `{field}` placeholders take the item's fields; an item may carry
//! its own `run` array instead. Built-in pickers are `"stack"` and `"tabs"`.
//!
//! `{ "panel": { "command": [...] } }` toggles a panel over the panes whose
//! tree comes from that program (see `panel.rs` for what it speaks).
//!
//! `"powershell_host": true` runs the bindings' `powershell.exe -File`
//! scripts in one PowerShell kept running, which starts them in
//! milliseconds instead of a second or more (see `pshost.rs`).
//!
//! `"appearance"` sets fonts, colours and the title bar (see `theme.rs`);
//! an including file's settings merge over the included one's.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use gpui_kit::Keystroke;
use serde_json::Value;

use crate::theme::Theme;

#[derive(Clone, Debug, PartialEq)]
pub enum KeyAction {
    Builtin(Builtin),
    Run(Vec<String>),
    Pick(Pick),
    /// Toggle the panel this provider program fills.
    Panel(Vec<String>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Pick {
    pub title: String,
    pub source: PickSource,
    pub label: String,
    pub run: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PickSource {
    Command(Vec<String>),
    Stack,
    Tabs,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Builtin {
    NewTab,
    OpenEditor,
    RestoreLayout,
    SplitRight,
    SplitDown,
    ClosePane,
    CloseTab,
    Zoom,
    FocusLeft,
    FocusRight,
    FocusUp,
    FocusDown,
    NextTab,
    PreviousTab,
    Tab(usize),
    StackNext,
    StackPrevious,
    /// Move the nearest divider of that orientation around the focused pane.
    ResizeLeft,
    ResizeRight,
    ResizeUp,
    ResizeDown,
    /// Mention the editor's selection to the tab's agent.
    MentionSelection,
}

impl Builtin {
    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "new-tab" => Self::NewTab,
            "open-editor" => Self::OpenEditor,
            "restore-layout" => Self::RestoreLayout,
            "split-right" => Self::SplitRight,
            "split-down" => Self::SplitDown,
            "close-pane" => Self::ClosePane,
            "close-tab" => Self::CloseTab,
            "zoom" => Self::Zoom,
            "focus-left" => Self::FocusLeft,
            "focus-right" => Self::FocusRight,
            "focus-up" => Self::FocusUp,
            "focus-down" => Self::FocusDown,
            "next-tab" => Self::NextTab,
            "previous-tab" => Self::PreviousTab,
            "stack-next" => Self::StackNext,
            "stack-previous" => Self::StackPrevious,
            "resize-left" => Self::ResizeLeft,
            "resize-right" => Self::ResizeRight,
            "resize-up" => Self::ResizeUp,
            "resize-down" => Self::ResizeDown,
            "mention-selection" => Self::MentionSelection,
            other => {
                let n: usize = other.strip_prefix("tab-")?.parse().ok()?;
                (1..=9).contains(&n).then_some(Self::Tab(n - 1))?
            }
        })
    }
}

#[derive(Clone, Debug)]
pub struct Program {
    pub argv: Vec<String>,
    pub cwd: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug)]
pub struct Layout {
    pub editor: f32,
    pub terminal: f32,
}

impl Default for Layout {
    fn default() -> Self {
        Self {
            editor: 0.5,
            terminal: 0.35,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Config {
    /// What splits and plain new panes run; the platform shell when empty.
    pub shell: Vec<String>,
    /// What a new tab runs, and where.
    pub tab: Option<Program>,
    /// Trusted launch commands keyed by checkout root (including its symlink aliases).
    pub folder_launchers: BTreeMap<PathBuf, Vec<String>>,
    /// The `hx-pane` program (and leading arguments) for Helix panes; by
    /// default the one beside this executable, else on the PATH.
    pub helix: Vec<String>,
    pub layout: Layout,
    pub keys: Vec<(Keystroke, KeyAction)>,
    /// Where commands from bindings run.
    pub dir: Option<PathBuf>,
    /// Restore the last session on start (`"restore": false` turns it off).
    pub restore: bool,
    /// Run bindings' `powershell.exe -File` scripts in one PowerShell kept
    /// running (`"powershell_host": true`, see `pshost.rs`).
    pub powershell_host: bool,
    /// Fonts, colours and the title bar (`"appearance"`, see `theme.rs`).
    pub theme: Theme,
    /// Problems found while loading, shown on the bar.
    pub errors: Vec<String>,
}

const DEFAULT_KEYS: &[(&str, &str)] = &[
    ("ctrl-alt-n", "new-tab"),
    ("ctrl-alt-e", "open-editor"),
    ("ctrl-alt-shift-r", "restore-layout"),
    ("ctrl-alt-v", "split-right"),
    ("ctrl-alt-shift-v", "split-down"),
    ("ctrl-alt-x", "close-pane"),
    ("ctrl-shift-w", "close-tab"),
    ("ctrl-alt-z", "zoom"),
    ("ctrl-alt-h", "focus-left"),
    ("ctrl-alt-l", "focus-right"),
    ("ctrl-alt-k", "focus-up"),
    ("ctrl-alt-j", "focus-down"),
    ("ctrl-tab", "next-tab"),
    ("ctrl-shift-tab", "previous-tab"),
    // Alt, not Ctrl+Alt: Ctrl+Alt+digit is AltGr+digit, which types
    // braces and brackets on Nordic and German layouts.
    ("alt-1", "tab-1"),
    ("alt-2", "tab-2"),
    ("alt-3", "tab-3"),
    ("alt-4", "tab-4"),
    ("alt-5", "tab-5"),
    ("alt-6", "tab-6"),
    ("alt-7", "tab-7"),
    ("alt-8", "tab-8"),
    ("alt-9", "tab-9"),
    ("ctrl-alt-q", "stack-next"),
    ("ctrl-alt-shift-q", "stack-previous"),
    ("ctrl-alt-shift-h", "resize-left"),
    ("ctrl-alt-shift-l", "resize-right"),
    ("ctrl-alt-shift-k", "resize-up"),
    ("ctrl-alt-shift-j", "resize-down"),
    ("ctrl-alt-m", "mention-selection"),
];

pub fn default_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("HX_WORKSPACE_CONFIG") {
        return Some(path.into());
    }
    let base = if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from)
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
    }?;
    Some(base.join("hx-workspace").join("config.json"))
}

/// Load `path` (absent is fine) over the defaults.
pub fn load(path: Option<&Path>) -> Config {
    let mut errors = Vec::new();
    let mut raw = serde_json::Map::new();
    let mut dir = None;
    if let Some(path) = path
        && path.exists()
    {
        dir = path.parent().map(Path::to_path_buf);
        read(path, &mut raw, &mut errors, 0);
    }

    let mut config = Config {
        dir,
        restore: raw.get("restore").and_then(Value::as_bool).unwrap_or(true),
        powershell_host: raw.get("powershell_host").and_then(Value::as_bool).unwrap_or(false),
        ..Config::default()
    };
    if let Some(shell) = raw.get("shell") {
        config.shell = strings(shell);
    }
    if let Some(helix) = raw.get("helix") {
        config.helix = strings(helix);
    }
    if let Some(layout) = raw.get("layout") {
        for (key, share) in [
            ("editor-percent", &mut config.layout.editor),
            ("terminal-percent", &mut config.layout.terminal),
        ] {
            if let Some(value) = layout.get(key) {
                match value.as_u64() {
                    Some(n @ 5..=95) => *share = n as f32 / 100.,
                    _ => errors.push(format!("layout.{key} needs a percentage from 5 to 95")),
                }
            }
        }
    }
    if let Some(tab) = raw.get("tab") {
        config.tab = Some(Program {
            argv: tab.get("argv").map(strings).unwrap_or_default(),
            cwd: tab.get("cwd").and_then(Value::as_str).map(normalize),
        });
    }

    if let Some(launchers) = raw.get("folder-launchers") {
        use serde::Deserialize;
        match BTreeMap::<String, Vec<String>>::deserialize(launchers) {
            Ok(entries) => {
                for (root, argv) in entries {
                    let path = crate::folders::typed_path(Path::new(""), &root);
                    if path.is_absolute() && argv.first().is_some_and(|s| !s.is_empty()) {
                        config.folder_launchers.insert(path, argv);
                    } else {
                        errors.push(format!("folder-launchers: {root} needs an absolute root and a launch command"));
                    }
                }
            }
            Err(e) => errors.push(format!("folder-launchers: {e}")),
        }
    }

    let mut keys: BTreeMap<String, Value> = DEFAULT_KEYS
        .iter()
        .map(|(k, v)| (k.to_string(), Value::String(v.to_string())))
        .collect();
    if let Some(Value::Object(bound)) = raw.get("keys") {
        for (key, value) in bound {
            if value.is_null() {
                keys.remove(key);
            } else {
                keys.insert(key.clone(), value.clone());
            }
        }
    }
    for (key, value) in keys {
        // Keystroke parsing wants static text; bindings live as long as the app.
        let source: &'static str = Box::leak(key.clone().into_boxed_str());
        let keystroke = match Keystroke::parse(source) {
            Ok(k) => k,
            Err(e) => {
                errors.push(format!("key {key}: {e}"));
                continue;
            }
        };
        match action(&value) {
            Ok(action) => config.keys.push((keystroke, action)),
            Err(e) => errors.push(format!("key {key}: {e}")),
        }
    }
    config.theme = Theme::load(raw.get("appearance"), &mut errors);
    config.errors = errors;
    config
}

fn read(path: &Path, into: &mut serde_json::Map<String, Value>, errors: &mut Vec<String>, depth: u8) {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) => return errors.push(format!("{}: {e}", path.display())),
    };
    let value: Value = match serde_json::from_str(text.trim_start_matches('\u{feff}')) {
        Ok(v) => v,
        Err(e) => return errors.push(format!("{}: {e}", path.display())),
    };
    let dir = path.parent().unwrap_or(Path::new("."));
    let Value::Object(mut map) = expand(value, dir) else {
        return errors.push(format!("{}: not a JSON object", path.display()));
    };
    if let Some(Value::String(include)) = map.remove("include") {
        if depth > 4 {
            errors.push(format!("{}: includes nest too deep", path.display()));
        } else {
            let include = dir.join(include);
            read(&include, into, errors, depth + 1);
        }
    }
    for (key, value) in map {
        match (into.get_mut(&key), value) {
            // Merge key maps so an including file adds bindings.
            (Some(Value::Object(existing)), Value::Object(more))
                if matches!(key.as_str(), "keys" | "folder-launchers" | "layout") =>
            {
                existing.extend(more);
            }
            // And appearance, its colour maps included, setting by setting.
            (Some(Value::Object(existing)), Value::Object(more)) if key == "appearance" => {
                for (name, value) in more {
                    match (existing.get_mut(&name), value) {
                        (Some(Value::Object(inner)), Value::Object(more)) => inner.extend(more),
                        (_, value) => {
                            existing.insert(name, value);
                        }
                    }
                }
            }
            (_, value) => {
                into.insert(key, value);
            }
        }
    }
}

/// Fill `{config_dir}` and `{env:NAME}` in every string.
fn expand(value: Value, dir: &Path) -> Value {
    match value {
        Value::String(s) => Value::String(expand_str(&s, dir)),
        Value::Array(items) => Value::Array(items.into_iter().map(|v| expand(v, dir)).collect()),
        Value::Object(map) => Value::Object(map.into_iter().map(|(k, v)| (k, expand(v, dir))).collect()),
        other => other,
    }
}

fn expand_str(s: &str, dir: &Path) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        let Some(end) = tail.find('}') else {
            out.push_str(tail);
            return out;
        };
        let name = &tail[1..end];
        if name == "config_dir" {
            out.push_str(&dir.to_string_lossy());
        } else if let Some(var) = name.strip_prefix("env:") {
            out.push_str(&std::env::var(var).unwrap_or_default());
        } else {
            // A picker placeholder, filled when an item is chosen.
            out.push_str(&tail[..=end]);
        }
        rest = &tail[end + 1..];
    }
    out.push_str(rest);
    out
}

/// Remove `.` and `..` so a child sees a plain working directory.
pub fn normalize(path: &str) -> PathBuf {
    let mut out = PathBuf::new();
    for component in Path::new(path).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

fn strings(value: &Value) -> Vec<String> {
    match value {
        Value::Array(items) => items
            .iter()
            .filter_map(|v| match v {
                Value::String(s) => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            })
            .collect(),
        Value::String(s) => vec![s.clone()],
        _ => Vec::new(),
    }
}

fn action(value: &Value) -> Result<KeyAction, String> {
    match value {
        Value::String(name) => Builtin::parse(name)
            .map(KeyAction::Builtin)
            .ok_or_else(|| format!("unknown action {name}")),
        Value::Object(map) => {
            if let Some(run) = map.get("run") {
                let argv = strings(run);
                if argv.is_empty() {
                    return Err("run needs a program".into());
                }
                return Ok(KeyAction::Run(argv));
            }
            if let Some(panel) = map.get("panel") {
                let argv = panel.get("command").map(strings).unwrap_or_default();
                if argv.is_empty() {
                    return Err("panel needs a command".into());
                }
                return Ok(KeyAction::Panel(argv));
            }
            if let Some(pick) = map.get("pick") {
                let source = match pick.get("command") {
                    Some(Value::String(s)) if s == "stack" => PickSource::Stack,
                    Some(Value::String(s)) if s == "tabs" => PickSource::Tabs,
                    Some(command) => {
                        let argv = strings(command);
                        if argv.is_empty() {
                            return Err("pick command needs a program".into());
                        }
                        PickSource::Command(argv)
                    }
                    None => return Err("pick needs a command".into()),
                };
                return Ok(KeyAction::Pick(Pick {
                    title: pick
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or("Pick")
                        .to_owned(),
                    source,
                    label: pick
                        .get("label")
                        .and_then(Value::as_str)
                        .unwrap_or("label")
                        .to_owned(),
                    run: pick.get("run").map(strings).unwrap_or_default(),
                }));
            }
            Err("expected run, pick or panel".into())
        }
        _ => Err("expected an action name or an object".into()),
    }
}

/// Fill a picker's `{field}` placeholders from the chosen item.
pub fn fill(template: &[String], item: &Value) -> Vec<String> {
    template
        .iter()
        .map(|part| {
            let mut out = String::new();
            let mut rest = part.as_str();
            while let Some(start) = rest.find('{') {
                out.push_str(&rest[..start]);
                let tail = &rest[start..];
                let Some(end) = tail.find('}') else {
                    out.push_str(tail);
                    rest = "";
                    break;
                };
                match item.get(&tail[1..end]) {
                    Some(Value::String(s)) => out.push_str(s),
                    Some(Value::Null) | None => {}
                    Some(other) => out.push_str(&other.to_string()),
                }
                rest = &tail[end + 1..];
            }
            out.push_str(rest);
            out
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editor_bindings_and_layout() {
        let defaults = load(None);
        for (binding, action) in [
            ("ctrl-alt-e", Builtin::OpenEditor),
            ("ctrl-alt-shift-r", Builtin::RestoreLayout),
        ] {
            let key = Keystroke::parse(binding).unwrap();
            assert!(defaults.keys.contains(&(key, KeyAction::Builtin(action))));
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{"layout": {"editor-percent": 60, "terminal-percent": 0}}"#,
        )
        .unwrap();
        let config = load(Some(&path));
        assert_eq!(config.layout.editor, 0.6);
        assert_eq!(config.layout.terminal, defaults.layout.terminal);
        assert_eq!(config.errors.len(), 1);
    }

    #[test]
    fn placeholders() {
        let dir = Path::new("C:/cfg");
        assert_eq!(expand_str("{config_dir}/x {id}", dir), "C:/cfg/x {id}");
        let item = serde_json::json!({ "id": "abc", "pane": 7 });
        assert_eq!(
            fill(&["open".into(), "{id}".into(), "p{pane}{missing}".into()], &item),
            vec!["open", "abc", "p7"]
        );
        assert_eq!(normalize("C:/a/b/../../c/./d"), PathBuf::from("C:/c/d"));
    }

    #[test]
    fn defaults_and_overrides() {
        let dir = std::env::temp_dir().join(format!("hxw-config-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("base.json"),
            r##"{ "shell": ["pwsh"], "keys": { "ctrl-alt-g": { "run": ["{config_dir}/g.cmd"] } },
                "appearance": { "font-size": 12, "colors": { "bar": "#111111" } } }"##,
        )
        .unwrap();
        std::fs::write(
            dir.join("config.json"),
            r##"{ "include": "base.json", "keys": { "ctrl-alt-z": null, "ctrl-alt-e": { "pick": { "command": "stack" } },
                "ctrl-alt-o": { "panel": { "command": ["overview.exe"] } } },
                "appearance": { "colors": { "card": "#222222" } } }"##,
        )
        .unwrap();
        let config = load(Some(&dir.join("config.json")));
        assert!(config.errors.is_empty(), "{:?}", config.errors);
        assert_eq!(config.shell, vec!["pwsh"]);
        // Appearance merges setting by setting, colours one by one.
        assert_eq!(config.theme.font_size, 12.);
        assert_eq!(config.theme.color("bar"), 0x111111);
        assert_eq!(config.theme.color("card"), 0x222222);
        let find = |k: &'static str| {
            let wanted = Keystroke::parse(k).unwrap();
            config
                .keys
                .iter()
                .find(|(ks, _)| ks.key == wanted.key && ks.modifiers == wanted.modifiers)
                .map(|(_, a)| a.clone())
        };
        assert_eq!(find("ctrl-alt-z"), None);
        assert_eq!(find("ctrl-alt-q"), Some(KeyAction::Builtin(Builtin::StackNext)));
        assert!(matches!(find("ctrl-alt-e"), Some(KeyAction::Pick(p)) if p.source == PickSource::Stack));
        assert_eq!(find("ctrl-alt-o"), Some(KeyAction::Panel(vec!["overview.exe".into()])));
        assert!(
            matches!(find("ctrl-alt-g"), Some(KeyAction::Run(argv)) if argv[0].ends_with("g.cmd"))
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
