use std::{fs::File, io::Write, path::Path, process::Command};

use tempfile::TempDir;

use crate::git;

fn exec_git_cmd(args: &str, git_dir: &Path) {
    let res = Command::new("git")
        .arg("-C")
        .arg(git_dir) // execute the git command in this directory
        .args(args.split_whitespace())
        .env_remove("GIT_DIR")
        .env_remove("GIT_ASKPASS")
        .env_remove("SSH_ASKPASS")
        .env("GIT_TERMINAL_PROMPT", "false")
        .env("GIT_AUTHOR_DATE", "2000-01-01 00:00:00 +0000")
        .env("GIT_AUTHOR_EMAIL", "author@example.com")
        .env("GIT_AUTHOR_NAME", "author")
        .env("GIT_COMMITTER_DATE", "2000-01-02 00:00:00 +0000")
        .env("GIT_COMMITTER_EMAIL", "committer@example.com")
        .env("GIT_COMMITTER_NAME", "committer")
        .env("GIT_CONFIG_COUNT", "2")
        .env("GIT_CONFIG_KEY_0", "commit.gpgsign")
        .env("GIT_CONFIG_VALUE_0", "false")
        .env("GIT_CONFIG_KEY_1", "init.defaultBranch")
        .env("GIT_CONFIG_VALUE_1", "main")
        .output()
        .unwrap_or_else(|_| panic!("`git {args}` failed"));
    if !res.status.success() {
        println!("{}", String::from_utf8_lossy(&res.stdout));
        eprintln!("{}", String::from_utf8_lossy(&res.stderr));
        panic!("`git {args}` failed (see output above)")
    }
}

fn create_commit(repo: &Path, add_modified: bool) {
    if add_modified {
        exec_git_cmd("add -A", repo);
    }
    exec_git_cmd("commit -m message", repo);
}

fn empty_git_repo() -> TempDir {
    let tmp = tempfile::tempdir().expect("create temp dir for git testing");
    exec_git_cmd("init", tmp.path());
    exec_git_cmd("config user.email test@helix.org", tmp.path());
    exec_git_cmd("config user.name helix-test", tmp.path());
    tmp
}

#[test]
fn comparison_revision_and_registry_lifecycle() {
    let temp_git = empty_git_repo();
    let file = temp_git.path().join("file.txt");
    std::fs::write(&file, "before\n").unwrap();
    create_commit(temp_git.path(), true);
    exec_git_cmd("tag baseline", temp_git.path());
    std::fs::write(&file, "after\n").unwrap();
    create_commit(temp_git.path(), true);

    let mut registry = crate::DiffProviderRegistry::default();
    registry.add(&file, true);
    assert_eq!(registry.diff_base(&file).unwrap(), b"after\n");
    registry.set_diff_revision(&file, "HEAD~1").unwrap();
    assert_eq!(registry.diff_base(&file).unwrap(), b"before\n");
    assert!(registry
        .set_diff_revision(&file, "missing-revision")
        .is_err());
    assert_eq!(registry.diff_revision(&file), "HEAD~1");
    registry.reload(&file, true);
    assert_eq!(registry.diff_base(&file).unwrap(), b"before\n");
    registry.reset();
    registry.add(&file, true);
    assert_eq!(registry.diff_revision(&file), "HEAD~1");
    registry.set_diff_revision(&file, "baseline").unwrap();
    assert_eq!(registry.diff_base(&file).unwrap(), b"before\n");
    registry.set_diff_revision(&file, "HEAD").unwrap();
    assert_eq!(registry.diff_base(&file).unwrap(), b"after\n");
}

#[test]
fn comparison_base_missing_file_is_empty() {
    let temp_git = empty_git_repo();
    std::fs::write(temp_git.path().join("existing.txt"), "existing\n").unwrap();
    create_commit(temp_git.path(), true);
    let file = temp_git.path().join("new file.txt");
    std::fs::write(&file, "new\n").unwrap();
    let repo = git::open_repo(temp_git.path(), true).unwrap();
    assert!(git::get_diff_base_at(&repo, &file, "HEAD")
        .unwrap()
        .is_empty());
}

#[test]
fn comparison_revisions_are_scoped_to_each_repository() {
    let first = empty_git_repo();
    let second = empty_git_repo();
    for repo in [&first, &second] {
        std::fs::write(repo.path().join("file.txt"), "before\n").unwrap();
        create_commit(repo.path(), true);
        std::fs::write(repo.path().join("file.txt"), "after\n").unwrap();
        create_commit(repo.path(), true);
    }
    let mut registry = crate::DiffProviderRegistry::default();
    let first_file = first.path().join("file.txt");
    let second_file = second.path().join("file.txt");
    registry.add(&first_file, true);
    registry.add(&second_file, true);
    registry.set_diff_revision(&first_file, "HEAD~1").unwrap();
    assert_eq!(registry.diff_revision(&second_file), "HEAD");
    assert_eq!(registry.diff_base(&second_file).unwrap(), b"after\n");
    assert_eq!(registry.diff_base(&first_file).unwrap(), b"before\n");
}

#[tokio::test]
async fn relative_worktree_uses_the_same_paths_for_status_and_diff_bases() {
    let repo = empty_git_repo();
    let root = repo.path();
    std::fs::write(root.join("file.txt"), "base\n").unwrap();
    create_commit(root, true);
    std::fs::write(root.join("file.txt"), "main\n").unwrap();
    create_commit(root, true);
    exec_git_cmd("worktree add --detach linked HEAD~1", root);

    // Reproduce Git's --relative-paths layout even on older Git versions.
    let linked = gix::path::realpath(&root.join("linked")).unwrap();
    std::fs::write(linked.join(".git"), "gitdir: ../.git/worktrees/linked\n").unwrap();
    std::fs::write(
        root.join(".git/worktrees/linked/gitdir"),
        "../../../linked/.git\n",
    )
    .unwrap();
    let file = linked.join("file.txt");
    std::fs::write(&file, "edited\n").unwrap();

    let mut registry = crate::DiffProviderRegistry::default();
    registry.add(&linked, false);
    assert_eq!(registry.diff_base(&file).unwrap(), b"base\n");

    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    registry
        .clone()
        .for_each_changed_file(linked.into(), move |change| sender.send(change).is_ok());
    let change = receiver.recv().await.unwrap().unwrap();
    assert_eq!(change.path(), file);
    assert_eq!(registry.diff_base(change.path()).unwrap(), b"base\n");
    assert!(receiver.recv().await.is_none());
}

#[tokio::test]
async fn changed_file_picker_uses_the_registry_revision() {
    let temp_git = empty_git_repo();
    let file = temp_git.path().join("file.txt");
    std::fs::write(&file, "before\n").unwrap();
    create_commit(temp_git.path(), true);
    std::fs::write(&file, "after\n").unwrap();
    create_commit(temp_git.path(), true);
    let mut registry = crate::DiffProviderRegistry::default();
    registry.add(&file, true);
    registry.set_diff_revision(&file, "HEAD~1").unwrap();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    registry.for_each_changed_file(temp_git.path().into(), move |change| {
        sender.send(change).is_ok()
    });
    let change = tokio::time::timeout(std::time::Duration::from_secs(5), receiver.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(change, crate::FileChange::Modified { path } if path == file));
    assert!(receiver.recv().await.is_none());
}

#[test]
fn changed_files_preserve_merge_conflicts() {
    let temp_git = empty_git_repo();
    let file = temp_git.path().join("file.txt");
    std::fs::write(&file, "base\n").unwrap();
    create_commit(temp_git.path(), true);
    exec_git_cmd("checkout -b side", temp_git.path());
    std::fs::write(&file, "side\n").unwrap();
    create_commit(temp_git.path(), true);
    exec_git_cmd("checkout main", temp_git.path());
    std::fs::write(&file, "main\n").unwrap();
    create_commit(temp_git.path(), true);
    let merge = Command::new("git")
        .args(["merge", "side"])
        .current_dir(temp_git.path())
        .output()
        .unwrap();
    assert!(!merge.status.success());
    let repo = git::open_repo(temp_git.path(), true).unwrap();
    let changes = std::cell::RefCell::new(Vec::new());
    git::for_each_changed_file(&repo, "HEAD~1", |change| {
        changes.borrow_mut().push(change.unwrap());
        true
    })
    .unwrap();
    let changes = changes.into_inner();
    assert_eq!(changes.len(), 1);
    assert!(matches!(&changes[0], crate::FileChange::Conflict { path } if path == &file));
    let index_before = std::fs::read(temp_git.path().join(".git/index")).unwrap();
    let stages = git::conflict_stages(&repo, &file).unwrap();
    assert_eq!(stages.base.as_deref(), Some(b"base\n".as_slice()));
    assert_eq!(stages.ours.as_deref(), Some(b"main\n".as_slice()));
    assert_eq!(stages.theirs.as_deref(), Some(b"side\n".as_slice()));
    assert_eq!(
        std::fs::read(temp_git.path().join(".git/index")).unwrap(),
        index_before
    );
}

#[test]
fn conflict_stages_distinguish_missing_from_empty_and_reject_binary() {
    for (ours, theirs) in [
        (None, Some(b"theirs\n".as_slice())),
        (Some(b"ours\n".as_slice()), None),
        (Some(b"".as_slice()), Some(b"theirs\n".as_slice())),
        (Some(b"ours\0".as_slice()), Some(b"theirs\0".as_slice())),
    ] {
        let temp_git = empty_git_repo();
        let file = temp_git.path().join("file.txt");
        std::fs::write(&file, b"base\n").unwrap();
        create_commit(temp_git.path(), true);
        exec_git_cmd("checkout -b side", temp_git.path());
        if let Some(bytes) = theirs {
            std::fs::write(&file, bytes).unwrap();
        } else {
            std::fs::remove_file(&file).unwrap();
        }
        create_commit(temp_git.path(), true);
        exec_git_cmd("checkout main", temp_git.path());
        if let Some(bytes) = ours {
            std::fs::write(&file, bytes).unwrap();
        } else {
            std::fs::remove_file(&file).unwrap();
        }
        create_commit(temp_git.path(), true);
        let merge = Command::new("git")
            .args(["merge", "side"])
            .current_dir(temp_git.path())
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .output()
            .unwrap();
        assert!(!merge.status.success());
        let repo = git::open_repo(temp_git.path(), false).unwrap();
        let stages = git::conflict_stages(&repo, &file);
        if ours.is_some_and(|bytes| bytes.contains(&0)) {
            assert!(stages.unwrap_err().to_string().contains("Binary"));
        } else {
            let stages = stages.unwrap();
            assert_eq!(stages.ours.as_deref(), ours);
            assert_eq!(stages.theirs.as_deref(), theirs);
            assert_eq!(stages.base.as_deref(), Some(b"base\n".as_slice()));
        }
    }
}

#[test]
fn changed_files_compare_revision_to_worktree_without_touching_index() {
    let temp_git = empty_git_repo();
    let file = temp_git.path().join("file.txt");
    std::fs::write(&file, "before\n").unwrap();
    create_commit(temp_git.path(), true);
    std::fs::write(&file, "committed\n").unwrap();
    create_commit(temp_git.path(), true);
    std::fs::write(&file, "staged\n").unwrap();
    exec_git_cmd("add file.txt", temp_git.path());
    let index_path = temp_git.path().join(".git/index");
    let original_index = std::fs::read(&index_path).unwrap();
    let repo = git::open_repo(temp_git.path(), true).unwrap();
    let changes = std::cell::RefCell::new(Vec::new());
    git::for_each_changed_file(&repo, "HEAD", |change| {
        changes.borrow_mut().push(change.unwrap());
        true
    })
    .unwrap();
    assert_eq!(changes.borrow().len(), 1);
    assert!(matches!(&changes.borrow()[0], crate::FileChange::Modified { path } if path == &file));

    std::fs::write(&file, "before\n").unwrap();
    changes.borrow_mut().clear();
    git::for_each_changed_file(&repo, "HEAD~1", |change| {
        changes.borrow_mut().push(change.unwrap());
        true
    })
    .unwrap();
    assert!(changes.borrow().is_empty());
    assert_eq!(std::fs::read(index_path).unwrap(), original_index);
}

#[test]
fn changed_files_include_committed_ignored_additions_and_deletions() {
    let temp_git = empty_git_repo();
    let deleted = temp_git.path().join("deleted.txt");
    std::fs::write(&deleted, "deleted\n").unwrap();
    std::fs::write(temp_git.path().join(".gitignore"), "ignored.txt\n").unwrap();
    create_commit(temp_git.path(), true);
    let added = temp_git.path().join("ignored.txt");
    std::fs::write(&added, "added\n").unwrap();
    exec_git_cmd("add -f ignored.txt", temp_git.path());
    std::fs::remove_file(&deleted).unwrap();
    create_commit(temp_git.path(), true);
    let untracked = temp_git.path().join("untracked.txt");
    std::fs::write(&untracked, "untracked\n").unwrap();
    let repo = git::open_repo(temp_git.path(), true).unwrap();
    let changes = std::cell::RefCell::new(Vec::new());
    git::for_each_changed_file(&repo, "HEAD~1", |change| {
        changes.borrow_mut().push(change.unwrap());
        true
    })
    .unwrap();
    let changes = changes.into_inner();
    assert_eq!(changes.len(), 3);
    assert!(changes
        .iter()
        .any(|change| matches!(change, crate::FileChange::Added { path } if path == &added)));
    assert!(changes
        .iter()
        .any(|change| matches!(change, crate::FileChange::Deleted { path } if path == &deleted)));
    assert!(changes.iter().any(
        |change| matches!(change, crate::FileChange::Untracked { path } if path == &untracked)
    ));
}

#[test]
fn missing_file() {
    let temp_git = empty_git_repo();
    let file = temp_git.path().join("file.txt");
    File::create(&file).unwrap().write_all(b"foo").unwrap();

    let repo = git::open_repo(temp_git.path(), true).unwrap();
    assert!(git::get_diff_base(&repo, &file).is_err());
}

#[test]
fn unmodified_file() {
    let temp_git = empty_git_repo();
    let file = temp_git.path().join("file.txt");
    let contents = b"foo".as_slice();
    File::create(&file).unwrap().write_all(contents).unwrap();
    create_commit(temp_git.path(), true);

    let repo = git::open_repo(temp_git.path(), true).unwrap();
    assert_eq!(
        git::get_diff_base(&repo, &file).unwrap(),
        Vec::from(contents)
    );
}

#[test]
fn modified_file() {
    let temp_git = empty_git_repo();
    let file = temp_git.path().join("file.txt");
    let contents = b"foo".as_slice();
    File::create(&file).unwrap().write_all(contents).unwrap();
    create_commit(temp_git.path(), true);
    File::create(&file).unwrap().write_all(b"bar").unwrap();

    let repo = git::open_repo(temp_git.path(), true).unwrap();
    assert_eq!(
        git::get_diff_base(&repo, &file).unwrap(),
        Vec::from(contents)
    );
}

/// Test that `get_file_head` does not return content for a directory.
/// This is important to correctly cover cases where a directory is removed and replaced by a file.
/// If the contents of the directory object were returned a diff between a path and the directory children would be produced.
#[test]
fn directory() {
    let temp_git = empty_git_repo();
    let dir = temp_git.path().join("file.txt");
    std::fs::create_dir(&dir).expect("");
    let file = dir.join("file.txt");
    let contents = b"foo".as_slice();
    File::create(file).unwrap().write_all(contents).unwrap();

    create_commit(temp_git.path(), true);

    std::fs::remove_dir_all(&dir).unwrap();
    File::create(&dir).unwrap().write_all(b"bar").unwrap();

    let repo = git::open_repo(temp_git.path(), true).unwrap();
    assert!(git::get_diff_base(&repo, &dir).is_err());
}

/// Test that `get_diff_base` resolves symlinks so that the same diff base is
/// used as the target file.
///
/// This is important to correctly cover cases where a symlink is removed and
/// replaced by a file. If the contents of the symlink object were returned
/// a diff between a literal file path and the actual file content would be
/// produced (bad ui).
#[cfg(any(unix, windows))]
#[test]
fn symlink() {
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    #[cfg(not(unix))]
    use std::os::windows::fs::symlink_file as symlink;

    let temp_git = empty_git_repo();
    let file = temp_git.path().join("file.txt");
    let contents = Vec::from(b"foo");
    File::create(&file).unwrap().write_all(&contents).unwrap();
    let file_link = temp_git.path().join("file_link.txt");

    symlink("file.txt", &file_link).unwrap();
    create_commit(temp_git.path(), true);

    let repo = git::open_repo(temp_git.path(), true).unwrap();
    assert_eq!(git::get_diff_base(&repo, &file_link).unwrap(), contents);
    assert_eq!(git::get_diff_base(&repo, &file).unwrap(), contents);
}

/// Test that `get_diff_base` returns content when the file is a symlink to
/// another file that is in a git repo, but the symlink itself is not.
#[cfg(any(unix, windows))]
#[test]
fn symlink_to_git_repo() {
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    #[cfg(not(unix))]
    use std::os::windows::fs::symlink_file as symlink;

    let temp_dir = tempfile::tempdir().expect("create temp dir");
    let temp_git = empty_git_repo();

    let file = temp_git.path().join("file.txt");
    let contents = Vec::from(b"foo");
    File::create(&file).unwrap().write_all(&contents).unwrap();
    create_commit(temp_git.path(), true);

    let file_link = temp_dir.path().join("file_link.txt");
    symlink(&file, &file_link).unwrap();

    let repo = git::open_repo(temp_git.path(), true).unwrap();
    assert_eq!(git::get_diff_base(&repo, &file_link).unwrap(), contents);
    assert_eq!(git::get_diff_base(&repo, &file).unwrap(), contents);
}
