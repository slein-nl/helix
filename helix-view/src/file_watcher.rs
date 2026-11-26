//! Recursive file system watcher for the workspace.
//!
//! Raw `notify` events are coalesced over a short window and handed to the
//! editor as batches. The editor uses them to reload unmodified buffers and to
//! forward `workspace/didChangeWatchedFiles` notifications to language servers.

use std::{
    collections::HashMap,
    path::{Component, Path, PathBuf},
    time::Duration,
};

use notify::{
    event::{ModifyKind, RenameMode},
    EventKind, RecommendedWatcher, RecursiveMode, Watcher,
};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

/// How long to wait for more events after the first one before flushing a batch.
/// Tools like `git checkout` or a formatter touch many files in quick succession.
const DEBOUNCE: Duration = Duration::from_millis(150);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileChangeKind {
    Created,
    Changed,
    Deleted,
}

pub type FileChanges = Vec<(PathBuf, FileChangeKind)>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", default, deny_unknown_fields)]
pub struct FileWatcherConfig {
    /// Watch the workspace for changes made outside of Helix and forward them
    /// to language servers. Defaults to `true`.
    pub enable: bool,
    /// Reload buffers without unsaved changes when their file changes on disk.
    /// Defaults to `true`.
    pub auto_reload: bool,
}

impl Default for FileWatcherConfig {
    fn default() -> Self {
        Self {
            enable: true,
            auto_reload: true,
        }
    }
}

pub struct FileWatcher {
    root: PathBuf,
    // Dropping the watcher stops it, so keep it alive alongside the receiver.
    _watcher: RecommendedWatcher,
    pub changes: UnboundedReceiver<FileChanges>,
}

impl std::fmt::Debug for FileWatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileWatcher")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

impl FileWatcher {
    /// Start watching `root` recursively. Must be called from within a tokio runtime.
    pub fn new(root: PathBuf) -> notify::Result<Self> {
        let (raw_tx, raw_rx) = unbounded_channel::<notify::Event>();
        let (tx, changes) = unbounded_channel();

        let mut watcher =
            notify::recommended_watcher(move |res: notify::Result<notify::Event>| match res {
                Ok(event) => {
                    let _ = raw_tx.send(event);
                }
                Err(err) => log::warn!("file watcher error: {err}"),
            })?;
        watcher.watch(&root, RecursiveMode::Recursive)?;
        log::info!("watching {} for file changes", root.display());

        tokio::spawn(debounce(raw_rx, tx));

        Ok(Self {
            root,
            _watcher: watcher,
            changes,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
}

async fn debounce(mut raw: UnboundedReceiver<notify::Event>, tx: UnboundedSender<FileChanges>) {
    while let Some(first) = raw.recv().await {
        // Keep insertion order so batches are deterministic.
        let mut order: Vec<PathBuf> = Vec::new();
        let mut pending: HashMap<PathBuf, FileChangeKind> = HashMap::new();
        let mut record = |event: notify::Event| {
            for (path, kind) in classify(event) {
                if is_ignored(&path) {
                    continue;
                }
                match pending.get_mut(&path) {
                    Some(prev) => *prev = merge(*prev, kind),
                    None => {
                        order.push(path.clone());
                        pending.insert(path, kind);
                    }
                }
            }
        };
        record(first);

        let deadline = tokio::time::sleep(DEBOUNCE);
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => break,
                event = raw.recv() => match event {
                    Some(event) => record(event),
                    None => break,
                },
            }
        }

        let batch: FileChanges = order
            .into_iter()
            .filter_map(|path| pending.remove(&path).map(|kind| (path, kind)))
            .collect();
        if !batch.is_empty() && tx.send(batch).is_err() {
            return;
        }
    }
}

/// Combine two events for the same path within one debounce window.
fn merge(prev: FileChangeKind, next: FileChangeKind) -> FileChangeKind {
    use FileChangeKind::*;
    match (prev, next) {
        // A file that was created and then written to is still "created".
        (Created, Changed) => Created,
        // Delete + create is how atomic saves look: report a change.
        (Deleted, Created) | (Changed, Created) => Changed,
        (_, next) => next,
    }
}

fn classify(event: notify::Event) -> Vec<(PathBuf, FileChangeKind)> {
    use FileChangeKind::*;
    let kind = match event.kind {
        EventKind::Access(_) => return Vec::new(),
        EventKind::Create(_) => Created,
        EventKind::Remove(_) => Deleted,
        EventKind::Modify(ModifyKind::Name(RenameMode::From)) => Deleted,
        EventKind::Modify(ModifyKind::Name(RenameMode::To)) => Created,
        EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => {
            let mut paths = event.paths.into_iter();
            return paths
                .next()
                .map(|from| (from, Deleted))
                .into_iter()
                .chain(paths.next().map(|to| (to, Created)))
                .collect();
        }
        EventKind::Modify(ModifyKind::Name(_)) => {
            // Unknown rename direction: decide by whether the path still exists.
            return event
                .paths
                .into_iter()
                .map(|path| {
                    let kind = if path.exists() { Created } else { Deleted };
                    (path, kind)
                })
                .collect();
        }
        EventKind::Modify(_) | EventKind::Any | EventKind::Other => Changed,
    };
    event.paths.into_iter().map(|path| (path, kind)).collect()
}

/// VCS internals change constantly (and on every git command); nothing that
/// consumes these events cares about them.
fn is_ignored(path: &Path) -> bool {
    path.components().any(|component| match component {
        Component::Normal(name) => [".git", ".jj", ".svn", ".hg"]
            .iter()
            .any(|dir| name == *dir),
        _ => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_rules() {
        use FileChangeKind::*;
        assert_eq!(merge(Created, Changed), Created);
        assert_eq!(merge(Deleted, Created), Changed);
        assert_eq!(merge(Changed, Deleted), Deleted);
        assert_eq!(merge(Changed, Changed), Changed);
    }

    #[test]
    fn ignores_vcs_dirs() {
        assert!(is_ignored(Path::new("/repo/.git/index")));
        assert!(!is_ignored(Path::new("/repo/src/.gitignore")));
        assert!(!is_ignored(Path::new("/repo/src/main.rs")));
    }

    #[tokio::test]
    async fn reports_created_and_changed_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let mut watcher = FileWatcher::new(root.clone()).unwrap();

        let file = root.join("new.txt");
        std::fs::write(&file, "hello").unwrap();

        let batch = tokio::time::timeout(Duration::from_secs(5), watcher.changes.recv())
            .await
            .expect("timed out waiting for file events")
            .unwrap();
        assert!(
            batch.iter().any(|(path, _)| path.ends_with("new.txt")),
            "unexpected batch: {batch:?}"
        );
    }
}
