//! The window's arrangement, saved as it changes and restored on start.
//!
//! Panes are started again from what they were started with, or from what
//! a script registered for restoring them (`hxw restore-as`, say `claude
//! --resume <id>` for an agent). Tabs, splits and their ratios, stacks,
//! parked panes, owners, metadata, labels and the session cards come back;
//! pane ids are new.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use hx_workspace::PaneId;
use serde::{Deserialize, Serialize};

use crate::layout::Node;

const VERSION: u32 = 1;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Saved {
    pub version: u32,
    pub panes: Vec<SavedPane>,
    pub tabs: Vec<SavedTab>,
    /// Index into `tabs`.
    pub active: Option<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SavedPane {
    pub id: PaneId,
    /// What to run; for a Helix pane, its arguments.
    pub argv: Vec<String>,
    pub cwd: Option<PathBuf>,
    #[serde(default)]
    pub helix: bool,
    pub owner: Option<PaneId>,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub meta: BTreeMap<String, String>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub summary: String,
    /// Order of the last prompts: larger is more recent, 0 never.
    #[serde(default)]
    pub prompted: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SavedTab {
    pub root: Node,
    pub focused: PaneId,
    pub zoomed: Option<PaneId>,
    #[serde(default)]
    pub created: u64,
}

/// `$HX_WORKSPACE_SESSION`, else `hx-workspace\session.json` in the local
/// app data (or state) folder. Separate windows can each keep their own.
pub fn path() -> PathBuf {
    if let Some(path) = std::env::var_os("HX_WORKSPACE_SESSION") {
        return path.into();
    }
    state_dir().join("session.json")
}

pub fn state_dir() -> PathBuf {
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else {
        std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
    }
    .unwrap_or_else(std::env::temp_dir);
    base.join("hx-workspace")
}

/// The saved arrangement, if there is one worth restoring.
pub fn load(path: &Path) -> Option<Saved> {
    let text = std::fs::read_to_string(path).ok()?;
    let saved: Saved = serde_json::from_str(&text).ok()?;
    (saved.version == VERSION && !saved.tabs.is_empty()).then_some(saved)
}

/// Write `saved` whole: to a temporary file first, so a crash mid-write
/// leaves the previous one.
pub fn store(path: &Path, mut saved: Saved) -> std::io::Result<()> {
    saved.version = VERSION;
    write_json(path, &saved)
}

pub fn write_json(path: &Path, value: &impl Serialize) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer_pretty(temp.as_file_mut(), value)?;
    temp.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hx_workspace::Direction;

    #[test]
    fn round_trips_through_a_file() {
        let mut root = Node::Leaf(1);
        root.split(1, 2, Direction::Right, 0.6);
        root.wrap_in_stack(2, "repos");
        let saved = Saved {
            panes: vec![SavedPane {
                id: 2,
                argv: vec![".".into()],
                cwd: Some("C:/repo".into()),
                helix: true,
                owner: Some(1),
                label: "repo".into(),
                meta: BTreeMap::from([("ucn".into(), "hx".into())]),
                title: String::new(),
                repo: String::new(),
                summary: String::new(),
                prompted: 0,
            }],
            tabs: vec![SavedTab {
                root,
                focused: 1,
                zoomed: None,
                created: 1,
            }],
            active: Some(0),
            ..Saved::default()
        };
        let path = std::env::temp_dir().join(format!("hxw-session-{}.json", std::process::id()));
        store(&path, saved.clone()).unwrap();
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.tabs[0].root, saved.tabs[0].root);
        assert_eq!(loaded.panes[0].meta, saved.panes[0].meta);
        assert!(loaded.panes[0].helix);
        let _ = std::fs::remove_file(path);
    }
}
