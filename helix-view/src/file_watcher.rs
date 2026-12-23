//! Recursive file system watcher for the workspace.
//!
//! Raw `notify` events are coalesced over a short window and handed to the
//! editor as batches. The editor uses them to reload unmodified buffers and to
//! forward `workspace/didChangeWatchedFiles` notifications to language servers.

use std::{
    collections::HashMap,
    path::{Component, Path, PathBuf},
    time::{Duration, SystemTime},
};

use notify::{
    event::{ModifyKind, RenameMode},
    EventKind, RecommendedWatcher, RecursiveMode, Watcher,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{
    mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender},
    oneshot,
};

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

pub(crate) enum WatchEvent {
    /// Ask for open buffers once registration covers the entire tree.
    Ready(oneshot::Sender<Vec<(PathBuf, SystemTime)>>),
    Changes(FileChanges),
}

pub struct FileWatcher {
    root: PathBuf,
    pub(crate) events: UnboundedReceiver<WatchEvent>,
}

impl std::fmt::Debug for FileWatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileWatcher")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

impl FileWatcher {
    /// Return immediately even if registering the recursive watch takes seconds.
    pub fn start(root: PathBuf) -> Option<Self> {
        // A workspace marker (including an empty .git) can be present at home.
        let home = helix_stdx::path::home_dir().ok();
        if root.parent().is_none() || Some(&root) == home.as_ref() {
            return None;
        }

        let (tx, events) = unbounded_channel();
        let path = root.clone();
        tokio::task::spawn_blocking(move || {
            if tx.is_closed() {
                return;
            }
            // A logical working directory may itself be a link to home or /.
            if let Ok(real) = path.canonicalize() {
                if real.parent().is_none()
                    || home.and_then(|h| h.canonicalize().ok()).as_ref() == Some(&real)
                {
                    return;
                }
            }
            let (raw_tx, raw_rx) = unbounded_channel();
            let watcher = match register(&path, raw_tx) {
                Ok(watcher) => watcher,
                Err(err) => {
                    log::warn!("failed to start file watcher for {}: {err}", path.display());
                    return;
                }
            };
            tokio::spawn(run(watcher, path, raw_rx, tx));
        });
        Some(Self { root, events })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
}

fn register(
    root: &Path,
    raw: UnboundedSender<notify::Event>,
) -> notify::Result<RecommendedWatcher> {
    let mut watcher = RecommendedWatcher::new(
        move |res: notify::Result<notify::Event>| match res {
            Ok(event) => {
                let _ = raw.send(event);
            }
            Err(err) => log::warn!("file watcher error: {err}"),
        },
        notify::Config::default().with_follow_symlinks(false),
    )?;
    watcher.watch(root, RecursiveMode::Recursive)?;
    Ok(watcher)
}

// Each workspace owns its receiver. Dropping it during :cd or a config change
// releases the watch even if registration finishes after the switch.
async fn run(
    _watcher: RecommendedWatcher,
    root: PathBuf,
    raw: UnboundedReceiver<notify::Event>,
    tx: UnboundedSender<WatchEvent>,
) {
    let (ready, buffers) = oneshot::channel();
    if tx.send(WatchEvent::Ready(ready)).is_err() {
        return;
    }
    log::info!("watching {} for file changes", root.display());

    // Changes before registration reached a directory may have been missed.
    // Later events are already queued and go through the normal debounce path.
    let Ok(files) = buffers.await else { return };
    if !files.is_empty() {
        let tx = tx.clone();
        tokio::task::spawn_blocking(move || recheck(files, &tx));
    }
    tokio::select! {
        _ = tx.closed() => (),
        _ = debounce(raw, &tx) => (),
    }
}

fn recheck(files: Vec<(PathBuf, SystemTime)>, tx: &UnboundedSender<WatchEvent>) {
    let changes: FileChanges = files
        .into_iter()
        .take_while(|_| !tx.is_closed())
        .filter_map(|(path, saved)| {
            let modified = path.metadata().ok()?.modified().ok()?;
            (modified > saved).then_some((path, FileChangeKind::Changed))
        })
        .collect();
    if !changes.is_empty() {
        let _ = tx.send(WatchEvent::Changes(changes));
    }
}

async fn debounce(mut raw: UnboundedReceiver<notify::Event>, tx: &UnboundedSender<WatchEvent>) {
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
        if !batch.is_empty() && tx.send(WatchEvent::Changes(batch)).is_err() {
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

    #[test]
    fn skips_home_and_filesystem_root() {
        let home = helix_stdx::path::home_dir().unwrap();
        let root = home.ancestors().last().unwrap().to_owned();
        assert!(FileWatcher::start(home).is_none());
        assert!(FileWatcher::start(root).is_none());
    }

    async fn next_event(watcher: &mut FileWatcher) -> WatchEvent {
        tokio::time::timeout(Duration::from_secs(5), watcher.events.recv())
            .await
            .expect("timed out waiting for file events")
            .expect("watcher stopped")
    }

    async fn ready(watcher: &mut FileWatcher, files: Vec<(PathBuf, SystemTime)>) {
        let WatchEvent::Ready(reply) = next_event(watcher).await else {
            panic!("expected registration before changes");
        };
        reply.send(files).unwrap();
    }

    #[test]
    fn can_switch_workspaces_while_registration_is_pending() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let first = tempfile::tempdir().unwrap();
            let second = tempfile::tempdir().unwrap();
            // Occupy the only blocking worker until both starts have returned.
            let (release, gate) = oneshot::channel();
            let worker = tokio::task::spawn_blocking(move || gate.blocking_recv());
            let mut old = FileWatcher::start(first.path().to_owned()).unwrap();
            assert!(matches!(
                old.events.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ));
            drop(old);
            let mut current = FileWatcher::start(second.path().to_owned()).unwrap();
            release.send(()).unwrap();
            worker.await.unwrap().unwrap();
            ready(&mut current, vec![]).await;

            std::fs::write(first.path().join("old"), "ignored").unwrap();
            std::fs::write(second.path().join("new"), "watched").unwrap();
            let WatchEvent::Changes(batch) = next_event(&mut current).await else {
                panic!("expected file changes");
            };
            assert!(batch.iter().all(|(path, _)| path.ends_with("new")));
        });
    }

    #[tokio::test]
    async fn reports_created_and_changed_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let mut watcher = FileWatcher::start(root.clone()).unwrap();
        ready(&mut watcher, vec![]).await;

        let file = root.join("new.txt");
        std::fs::write(&file, "hello").unwrap();

        let WatchEvent::Changes(batch) = next_event(&mut watcher).await else {
            panic!("expected file changes");
        };
        assert!(
            batch.iter().any(|(path, _)| path.ends_with("new.txt")),
            "unexpected batch: {batch:?}"
        );
    }

    #[tokio::test]
    async fn rechecks_only_newer_files_after_registration() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let changed = root.join("changed");
        let unchanged = root.join("unchanged");
        std::fs::write(&changed, "updated").unwrap();
        std::fs::write(&unchanged, "same").unwrap();
        let saved = unchanged.metadata().unwrap().modified().unwrap();

        let mut watcher = FileWatcher::start(root).unwrap();
        ready(
            &mut watcher,
            vec![
                (changed.clone(), SystemTime::UNIX_EPOCH),
                (unchanged, saved),
            ],
        )
        .await;
        let WatchEvent::Changes(batch) = next_event(&mut watcher).await else {
            panic!("expected file changes");
        };
        assert_eq!(batch, vec![(changed, FileChangeKind::Changed)]);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn does_not_follow_directory_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("link")).unwrap();
        let mut watcher = FileWatcher::start(root.clone()).unwrap();
        ready(&mut watcher, vec![]).await;

        std::fs::write(outside.path().join("outside"), "ignored").unwrap();
        std::fs::write(root.join("inside"), "watched").unwrap();
        let WatchEvent::Changes(batch) = next_event(&mut watcher).await else {
            panic!("expected file changes");
        };
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].0, root.join("inside"));
    }
}
