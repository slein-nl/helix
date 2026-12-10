//! Workspace identity and the recent-folder list live outside the checkout.
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};

use sha2::{Digest, Sha256};

use crate::session;

pub fn root(dir: &Path) -> io::Result<PathBuf> {
    let dir = dir.canonicalize()?;
    if !dir.is_dir() {
        return Err(io::Error::other(format!(
            "{} is not a folder",
            dir.display()
        )));
    }
    // A linked worktree has a .git file. Respect the nearest checkout, including a submodule.
    Ok(dir
        .ancestors()
        .find(|p| p.join(".git").exists())
        .unwrap_or(&dir)
        .to_owned())
}

/// A registered profile owns its window, environment, session and first tab.
/// Match the canonical checkout, so its symlink also works while a linked
/// worktree can still have a different profile.
fn profile_command(config: &crate::config::Config, root: &Path, fresh: bool) -> Option<Command> {
    let (program, args) = config
        .folder_launchers
        .iter()
        .find(|(path, _)| path.canonicalize().is_ok_and(|path| path == root))?
        .1
        .split_first()?;
    let mut command = Command::new(program);
    command.args(args).current_dir(root);
    if fresh {
        command.arg("--fresh");
    }
    Some(command)
}

pub fn launch_profile(
    config: &crate::config::Config,
    root: &Path,
    fresh: bool,
) -> io::Result<Option<Child>> {
    let Some(mut command) = profile_command(config, root, fresh) else {
        return Ok(None);
    };
    let child = command.spawn().map_err(|e| {
        io::Error::new(
            e.kind(),
            format!(
                "Cannot start {}: {e}",
                command.get_program().to_string_lossy()
            ),
        )
    })?;
    if let Err(e) = remember(root) {
        eprintln!("Cannot save recent folders: {e}");
    }
    Ok(Some(child))
}

pub fn session_file(root: &Path) -> PathBuf {
    if let Some(path) = std::env::var_os("HX_WORKSPACE_SESSION") {
        return path.into();
    }
    let key = Sha256::digest(root.as_os_str().as_encoded_bytes());
    session::state_dir()
        .join("workspaces")
        .join(format!("{key:x}"))
        // The ACP branch uses a different pane format in session.json.
        .join("terminal-session.json")
}

fn history_file() -> PathBuf {
    session::state_dir().join("recent-workspaces.json")
}

fn load(file: &Path) -> Vec<PathBuf> {
    File::open(file)
        .ok()
        .and_then(|f| serde_json::from_reader(f).ok())
        .unwrap_or_default()
}

pub fn recent() -> Vec<PathBuf> {
    load(&history_file())
        .into_iter()
        .filter(|p| p.is_absolute() && p.is_dir())
        .collect()
}

pub fn remember(dir: &Path) -> io::Result<()> {
    record(&history_file(), dir)
}

fn record(file: &Path, dir: &Path) -> io::Result<()> {
    let parent = file.parent().unwrap();
    std::fs::create_dir_all(parent)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(file.with_extension("lock"))?;
    lock.lock()?;
    let mut dirs = load(file);
    dirs.retain(|p| p != dir);
    dirs.truncate(49);
    dirs.insert(0, dir.to_owned());
    session::write_json(file, &dirs)
}

pub fn typed_path(base: &Path, query: &str) -> PathBuf {
    let path = Path::new(query);
    if let Ok(rest) = path.strip_prefix("~")
        && let Some(home) = std::env::home_dir()
    {
        return home.join(rest);
    }
    base.join(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nested_and_linked_worktrees_have_distinct_sessions() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path();
        std::fs::create_dir(base.join(".git")).unwrap();
        std::fs::create_dir_all(base.join("inner/sub")).unwrap();
        assert_eq!(root(&base.join("inner/sub")).unwrap(), root(base).unwrap());
        std::fs::write(base.join("inner/.git"), "gitdir: elsewhere").unwrap();
        assert_ne!(root(&base.join("inner/sub")).unwrap(), root(base).unwrap());
    }

    #[test]
    fn folder_launcher_matches_the_checkout_but_not_its_linked_worktree() {
        let temp = tempfile::tempdir().unwrap();
        let checkout = temp.path();
        std::fs::create_dir(checkout.join(".git")).unwrap();
        std::fs::create_dir_all(checkout.join("worktree/src")).unwrap();
        std::fs::write(checkout.join("worktree/.git"), "gitdir: elsewhere").unwrap();
        let file = checkout.join("config.json");
        let value = serde_json::json!({"folder-launchers": {
            (checkout.to_str().unwrap()): ["example-launcher", "launch"]
        }});
        std::fs::write(&file, value.to_string()).unwrap();
        let config = crate::config::load(Some(&file));
        let root_dir = root(checkout).unwrap();
        let cmd = profile_command(&config, &root_dir, true).unwrap();
        assert_eq!(cmd.get_current_dir(), Some(root_dir.as_path()));
        assert_eq!(cmd.get_program(), "example-launcher");
        assert_eq!(cmd.get_args().collect::<Vec<_>>(), ["launch", "--fresh"]);
        assert!(
            profile_command(
                &config,
                &root(&checkout.join("worktree/src")).unwrap(),
                false
            )
            .is_none()
        );
    }

    #[test]
    fn history_promotes_a_reopened_folder() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("recent.json");
        for name in ["first", "second", "first"] {
            record(&file, Path::new(name)).unwrap();
        }
        assert_eq!(load(&file), [Path::new("first"), Path::new("second")]);
    }
}
