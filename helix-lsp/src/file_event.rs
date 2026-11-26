use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Weak,
};

use globset::{GlobBuilder, GlobMatcher};
use tokio::sync::mpsc;

use crate::{lsp, Client, LanguageServerId};

enum Event {
    FilesChanged {
        events: Vec<(PathBuf, lsp::FileChangeType)>,
    },
    Register {
        client_id: LanguageServerId,
        client: Weak<Client>,
        registration_id: String,
        options: lsp::DidChangeWatchedFilesRegistrationOptions,
    },
    Unregister {
        client_id: LanguageServerId,
        registration_id: String,
    },
    RemoveClient {
        client_id: LanguageServerId,
    },
}

/// A single `FileSystemWatcher` from a registration, compiled for matching.
struct CompiledWatcher {
    /// For relative patterns: the directory the pattern is relative to.
    base: Option<PathBuf>,
    glob: GlobMatcher,
    kind: lsp::WatchKind,
}

impl CompiledWatcher {
    fn new(watcher: lsp::FileSystemWatcher) -> Option<Self> {
        let (base, pattern) = match watcher.glob_pattern {
            lsp::GlobPattern::String(pattern) => (None, pattern),
            lsp::GlobPattern::Relative(relative) => {
                let base_uri = match relative.base_uri {
                    lsp::OneOf::Left(folder) => folder.uri,
                    lsp::OneOf::Right(uri) => uri,
                };
                let base = base_uri.to_file_path().ok()?;
                (Some(base), relative.pattern)
            }
        };
        let glob = GlobBuilder::new(&pattern)
            .case_insensitive(cfg!(windows))
            .build()
            .map_err(|err| log::warn!("Invalid didChangeWatchedFiles glob {pattern:?}: {err}"))
            .ok()?
            .compile_matcher();
        Some(Self {
            base,
            glob,
            kind: watcher.kind.unwrap_or(lsp::WatchKind::all()),
        })
    }

    fn matches(&self, path: &Path, typ: lsp::FileChangeType) -> bool {
        let wanted = match typ {
            lsp::FileChangeType::CREATED => lsp::WatchKind::Create,
            lsp::FileChangeType::DELETED => lsp::WatchKind::Delete,
            _ => lsp::WatchKind::Change,
        };
        if !self.kind.contains(wanted) {
            return false;
        }
        match &self.base {
            None => self.glob.is_match(path),
            Some(base) => match strip_base(path, base) {
                Some(relative) => self.glob.is_match(relative),
                None => false,
            },
        }
    }
}

/// `Path::strip_prefix`, but case-insensitive on Windows where language servers
/// frequently send lowercase drive letters (`file:///c%3A/...`).
fn strip_base<'a>(path: &'a Path, base: &Path) -> Option<&'a Path> {
    if let Ok(relative) = path.strip_prefix(base) {
        return Some(relative);
    }
    if !cfg!(windows) {
        return None;
    }
    let mut path_components = path.components();
    for base_component in base.components() {
        let path_component = path_components.next()?;
        if !path_component
            .as_os_str()
            .eq_ignore_ascii_case(base_component.as_os_str())
        {
            return None;
        }
    }
    Some(path_components.as_path())
}

#[derive(Default)]
struct ClientState {
    client: Weak<Client>,
    registered: HashMap<String, Vec<CompiledWatcher>>,
}

/// The Handler uses a dedicated tokio task to respond to file change events by
/// forwarding changes to LSPs that have registered for notifications with a
/// matching glob.
///
/// When an LSP registers for the DidChangeWatchedFiles notification, the
/// Handler is notified by sending the registration details in addition to a
/// weak reference to the LSP client. This is done so that the Handler can have
/// access to the client without preventing the client from being dropped if it
/// is closed and the Handler isn't properly notified.
#[derive(Clone, Debug)]
pub struct Handler {
    tx: mpsc::UnboundedSender<Event>,
}

impl Default for Handler {
    fn default() -> Self {
        Self::new()
    }
}

impl Handler {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(Self::run(rx));
        Self { tx }
    }

    pub fn register(
        &self,
        client_id: LanguageServerId,
        client: Weak<Client>,
        registration_id: String,
        options: lsp::DidChangeWatchedFilesRegistrationOptions,
    ) {
        let _ = self.tx.send(Event::Register {
            client_id,
            client,
            registration_id,
            options,
        });
    }

    pub fn unregister(&self, client_id: LanguageServerId, registration_id: String) {
        let _ = self.tx.send(Event::Unregister {
            client_id,
            registration_id,
        });
    }

    /// Notify interested language servers that `path` was changed.
    pub fn file_changed(&self, path: PathBuf) {
        self.files_changed(vec![(path, lsp::FileChangeType::CHANGED)]);
    }

    /// Notify interested language servers about a batch of file system events.
    pub fn files_changed(&self, events: Vec<(PathBuf, lsp::FileChangeType)>) {
        if events.is_empty() {
            return;
        }
        let _ = self.tx.send(Event::FilesChanged { events });
    }

    pub fn remove_client(&self, client_id: LanguageServerId) {
        let _ = self.tx.send(Event::RemoveClient { client_id });
    }

    async fn run(mut rx: mpsc::UnboundedReceiver<Event>) {
        let mut state: HashMap<LanguageServerId, ClientState> = HashMap::new();
        while let Some(event) = rx.recv().await {
            match event {
                Event::FilesChanged { events } => {
                    log::debug!("Received {} file event(s)", events.len());

                    state.retain(|id, client_state| {
                        let changes: Vec<_> = events
                            .iter()
                            .filter(|(path, typ)| {
                                client_state
                                    .registered
                                    .values()
                                    .flatten()
                                    .any(|watcher| watcher.matches(path, *typ))
                            })
                            .filter_map(|(path, typ)| {
                                Some(lsp::FileEvent {
                                    uri: lsp::Url::from_file_path(path).ok()?,
                                    typ: *typ,
                                })
                            })
                            .collect();
                        if changes.is_empty() {
                            return true;
                        }
                        let Some(client) = client_state.client.upgrade() else {
                            log::warn!("LSP client was dropped: {id}");
                            return false;
                        };
                        log::debug!(
                            "Sending didChangeWatchedFiles notification ({} change(s)) to client '{}'",
                            changes.len(),
                            client.name()
                        );
                        client.did_change_watched_files(changes);
                        true
                    });
                }
                Event::Register {
                    client_id,
                    client,
                    registration_id,
                    options: ops,
                } => {
                    log::debug!(
                        "Registering didChangeWatchedFiles for client '{}' with id '{}'",
                        client_id,
                        registration_id
                    );

                    let entry = state.entry(client_id).or_default();
                    entry.client = client;

                    let watchers: Vec<_> = ops
                        .watchers
                        .into_iter()
                        .filter_map(CompiledWatcher::new)
                        .collect();
                    entry.registered.insert(registration_id, watchers);
                }
                Event::Unregister {
                    client_id,
                    registration_id,
                } => {
                    log::debug!(
                        "Unregistering didChangeWatchedFiles with id '{}' for client '{}'",
                        registration_id,
                        client_id
                    );
                    if let Some(client_state) = state.get_mut(&client_id) {
                        client_state.registered.remove(&registration_id);
                        if client_state.registered.is_empty() {
                            state.remove(&client_id);
                        }
                    }
                }
                Event::RemoveClient { client_id } => {
                    log::debug!("Removing LSP client: {client_id}");
                    state.remove(&client_id);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn watcher(glob_pattern: lsp::GlobPattern, kind: Option<lsp::WatchKind>) -> CompiledWatcher {
        CompiledWatcher::new(lsp::FileSystemWatcher { glob_pattern, kind }).unwrap()
    }

    fn root() -> PathBuf {
        if cfg!(windows) {
            PathBuf::from(r"C:\repo")
        } else {
            PathBuf::from("/repo")
        }
    }

    #[test]
    fn string_pattern_matches_absolute_paths() {
        let w = watcher(lsp::GlobPattern::String("**/*.cs".into()), None);
        let file = root().join("src").join("Foo.cs");
        assert!(w.matches(&file, lsp::FileChangeType::CREATED));
        assert!(!w.matches(&root().join("Foo.rs"), lsp::FileChangeType::CREATED));
    }

    #[test]
    fn relative_pattern_matches_below_base() {
        let base = lsp::Url::from_file_path(root()).unwrap();
        let w = watcher(
            lsp::GlobPattern::Relative(lsp::RelativePattern {
                base_uri: lsp::OneOf::Right(base),
                pattern: "**/*.{cs,csproj}".into(),
            }),
            None,
        );
        assert!(w.matches(
            &root().join("a").join("b.csproj"),
            lsp::FileChangeType::CHANGED
        ));
        let elsewhere = if cfg!(windows) {
            PathBuf::from(r"C:\other\x.cs")
        } else {
            PathBuf::from("/other/x.cs")
        };
        assert!(!w.matches(&elsewhere, lsp::FileChangeType::CHANGED));
    }

    #[test]
    fn respects_watch_kind() {
        let w = watcher(
            lsp::GlobPattern::String("**/*.cs".into()),
            Some(lsp::WatchKind::Create | lsp::WatchKind::Delete),
        );
        let file = root().join("Foo.cs");
        assert!(w.matches(&file, lsp::FileChangeType::CREATED));
        assert!(w.matches(&file, lsp::FileChangeType::DELETED));
        assert!(!w.matches(&file, lsp::FileChangeType::CHANGED));
    }

    #[cfg(windows)]
    #[test]
    fn relative_base_is_case_insensitive_on_windows() {
        let base = lsp::Url::parse("file:///c%3A/repo").unwrap();
        let w = watcher(
            lsp::GlobPattern::Relative(lsp::RelativePattern {
                base_uri: lsp::OneOf::Right(base),
                pattern: "**/*.cs".into(),
            }),
            None,
        );
        assert!(w.matches(Path::new(r"C:\repo\src\Foo.cs"), lsp::FileChangeType::CREATED));
    }
}
