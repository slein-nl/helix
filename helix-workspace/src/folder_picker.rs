//! Keyboard-driven recent-workspace picker and directory browser.
use std::io;
use std::path::{Path, PathBuf};

use gpui_cn::{Command, CommandEvent, CommandItem, CommandState};
use gpui_kit::{prelude::*, *};

use crate::folders;
use crate::theme::Theme;

pub struct FolderPicker {
    launch: PathBuf,
    browsing: Option<PathBuf>,
    paths: Vec<PathBuf>,
    state: Entity<CommandState>,
    error: Option<String>,
    scan: Option<Task<()>>,
    theme: Theme,
    _events: Subscription,
}

impl EventEmitter<PathBuf> for FolderPicker {}

impl FolderPicker {
    pub fn new(launch: PathBuf, theme: Theme, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = cx.new(|cx| CommandState::new("Filter folders or type a path", window, cx));
        let events = cx.subscribe_in(&state, window, |this, _, event, window, cx| match event {
            CommandEvent::Confirmed(key) => this.choose(key, window, cx),
            CommandEvent::Submitted(query) => {
                let dir = folders::typed_path(this.base(), query);
                if dir.is_dir() {
                    this.select(dir, window, cx);
                } else {
                    this.error = Some(format!("Folder does not exist: {}", dir.display()));
                    this.state
                        .update(cx, |state, cx| state.set_query(query.clone(), window, cx));
                    cx.notify();
                }
            }
            CommandEvent::QueryChanged(_) => {
                if this.error.take().is_some() {
                    cx.notify();
                }
            }
        });
        state.read(cx).focus_handle(cx).focus(window, cx);
        let mut picker = Self {
            launch,
            theme,
            state,
            browsing: None,
            paths: vec![],
            error: None,
            scan: None,
            _events: events,
        };
        picker.recents(window, cx);
        picker
    }

    fn base(&self) -> &Path {
        self.browsing.as_deref().unwrap_or(&self.launch)
    }

    fn recents(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.browsing = None;
        self.scan = None;
        self.error = None;
        self.paths = folders::recent();
        if !self.paths.contains(&self.launch) {
            self.paths.push(self.launch.clone());
        }
        let entries = self
            .paths
            .iter()
            .enumerate()
            .map(|(i, path)| CommandItem::new(i.to_string(), path.display().to_string()))
            .chain([CommandItem::new("browse", "Browse folders…")]);
        self.state.update(cx, |state, cx| {
            state.set_query("", window, cx);
            state.set_entries(entries, cx);
        });
        cx.notify();
    }

    fn browse(&mut self, dir: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.error = None;
        self.paths.clear();
        // Resolve typed parent components before computing the next Alt+Up destination.
        let dir = if dir
            .components()
            .any(|c| c == std::path::Component::ParentDir)
        {
            dir.canonicalize().unwrap_or(dir)
        } else {
            dir
        };
        self.browsing = Some(dir.clone());
        self.state.update(cx, |state, cx| {
            state.set_query("", window, cx);
            state.set_entries(Vec::<CommandItem>::new(), cx);
        });
        let listing = cx.background_spawn(async move { children(&dir) });
        self.scan = Some(cx.spawn(async move |this, cx| {
            let listing = listing.await;
            let _ = this.update(cx, |this, cx| {
                this.scan = None;
                match listing {
                    Ok(paths) => {
                        this.paths = paths;
                        let entries = this.paths.iter().enumerate().map(|(i, path)| {
                            CommandItem::new(
                                i.to_string(),
                                path.file_name()
                                    .unwrap_or(path.as_os_str())
                                    .to_string_lossy()
                                    .into_owned(),
                            )
                        });
                        this.state
                            .update(cx, |state, cx| state.set_entries(entries, cx));
                    }
                    Err(e) => {
                        this.error = Some(format!("Cannot list {}: {e}", this.base().display()))
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn select(&mut self, dir: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        if self.browsing.is_some() {
            self.browse(dir, window, cx);
        } else {
            cx.emit(dir);
        }
    }

    fn choose(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        if key == "browse" {
            self.browse(self.launch.clone(), window, cx);
        } else if let Some(dir) = key.parse::<usize>().ok().and_then(|i| self.paths.get(i)) {
            self.select(dir.clone(), window, cx);
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = &event.keystroke;
        let query = self.state.read(cx).query(cx);
        match key.key.as_str() {
            "enter" if key.modifiers.control && self.browsing.is_some() => {
                cx.emit(self.base().to_owned())
            }
            "up" if key.modifiers.alt && self.browsing.is_some() => {
                if let Some(parent) = self.base().parent() {
                    self.browse(parent.to_owned(), window, cx);
                }
            }
            "escape" if self.browsing.is_some() && query.is_empty() => self.recents(window, cx),
            "tab" if key.modifiers == Modifiers::default() => {
                let path = folders::typed_path(self.base(), &query);
                let highlighted = self.state.read(cx).highlighted();
                let dir = if !query.is_empty() && path.is_dir() {
                    Some(path)
                } else if highlighted.as_deref() == Some("browse") {
                    Some(self.launch.clone())
                } else {
                    highlighted
                        .and_then(|key| key.parse::<usize>().ok())
                        .and_then(|i| self.paths.get(i).cloned())
                };
                if let Some(dir) = dir {
                    self.browse(dir, window, cx);
                }
            }
            // An explicit path takes precedence over a fuzzy recent match.
            "enter"
                if key.modifiers == Modifiers::default()
                    && !query.is_empty()
                    && (matches!(query.as_ref(), "~" | "." | "..")
                        || query.contains(std::path::is_separator)
                        || Path::new(query.as_ref()).is_absolute()
                        || self.state.read(cx).highlighted().is_none()) =>
            {
                let dir = folders::typed_path(self.base(), &query);
                if !dir.is_dir() {
                    self.error = Some(format!("Folder does not exist: {}", dir.display()));
                    cx.notify();
                } else {
                    self.select(dir, window, cx);
                }
            }
            _ => return,
        }
        cx.stop_propagation();
        window.prevent_default();
    }
}

fn children(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in dir.read_dir()? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() || (kind.is_symlink() && entry.path().is_dir()) {
            paths.push(entry.path());
        }
    }
    paths.sort_by_cached_key(|p| p.file_name().unwrap().to_ascii_lowercase());
    Ok(paths)
}

impl Render for FolderPicker {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (heading, hint) = match &self.browsing {
            Some(dir) => (
                dir.display().to_string(),
                "↑↓ Select    Enter Descend    Alt+↑ Parent    Ctrl+Enter Open    Esc Recents",
            ),
            None => (
                "Open workspace".into(),
                "↑↓ Select    Enter Open    Tab Browse",
            ),
        };
        div()
            .w(px(560.))
            .max_w_full()
            .flex()
            .flex_col()
            .gap_2()
            .capture_key_down(cx.listener(Self::key_down))
            .child(
                div()
                    .text_color(rgb(self.theme.color("panel-text")))
                    .child(heading),
            )
            .child(
                Command::new("workspace-folders", &self.state)
                    .bg(rgb(self.theme.color("panel-background")))
                    .empty(if self.scan.is_some() {
                        "Reading folders…"
                    } else {
                        "No matching folders"
                    }),
            )
            .child(
                div()
                    .text_size(px(13.))
                    .text_color(rgb(self.theme.color("text")))
                    .child(hint),
            )
            .children(self.error.clone().map(|error| {
                div()
                    .text_color(rgb(self.theme.color("error")))
                    .child(error)
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::children;
    use std::fs;

    #[test]
    fn browser_lists_only_immediate_directories_including_hidden_ones() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("Alpha project/nested")).unwrap();
        fs::create_dir(root.join(".git")).unwrap();
        fs::create_dir(root.join("beta")).unwrap();
        fs::write(root.join("README"), "").unwrap();
        assert_eq!(
            children(root).unwrap(),
            [
                root.join(".git"),
                root.join("Alpha project"),
                root.join("beta")
            ]
        );
    }
}
