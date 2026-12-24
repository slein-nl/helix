use anyhow::{bail, Context, Result};
use arc_swap::ArcSwap;
use gix::filter::plumbing::driver::apply::Delay;
use std::collections::HashSet;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use gix::bstr::ByteSlice;
use gix::diff::Rewrites;
use gix::dir::entry::Status;
use gix::objs::tree::EntryKind;
use gix::sec::trust::DefaultForLevel;
use gix::status::{
    index_worktree::Item,
    plumbing::index_as_worktree::{Change, EntryStatus},
    UntrackedFiles,
};
use gix::{Commit, ObjectId, Repository, ThreadSafeRepository};

use crate::FileChange;

#[cfg(test)]
mod test;

#[cfg(test)]
pub(super) fn get_diff_base(repo: &ThreadSafeRepository, file: &Path) -> Result<Vec<u8>> {
    get_diff_base_at(repo, file, "HEAD")
}

pub(super) fn resolve_revision<'repo>(
    repo: &'repo Repository,
    revision: &str,
) -> Result<Commit<'repo>> {
    if revision == "HEAD" {
        return Ok(repo.head_commit()?);
    }
    repo.rev_parse_single(revision)?
        .object()?
        .peel_to_commit()
        .with_context(|| format!("Invalid comparison revision: {revision}"))
}

pub(super) fn get_diff_base_at(
    repo: &ThreadSafeRepository,
    file: &Path,
    revision: &str,
) -> Result<Vec<u8>> {
    debug_assert!(!file.exists() || file.is_file());
    debug_assert!(file.is_absolute());
    let file = gix::path::realpath(file).context("resolve symlinks")?;

    let repo = repo.to_thread_local();
    let head = resolve_revision(&repo, revision)?;
    let Some(file_oid) = find_file_in_commit(&repo, &head, &file)? else {
        return Ok(Vec::new());
    };

    let file_object = repo.find_object(file_oid)?;
    let data = file_object.detach().data;
    // Get the actual data that git would make out of the git object.
    // This will apply the user's git config or attributes like crlf conversions.
    //
    // The whole filter pipeline still runs in untrusted (`Trust::Reduced`) mode so built-in
    // conversions like autocrlf keep working, but gix drops `filter.*.clean` / `filter.*.smudge`
    // drivers defined in untrusted (repository-local) config, so those external programs are not
    // executed unless the workspace was explicitly trusted. This relies on `open_repo` forcing the
    // trust level instead of letting gix re-derive it from `.git` ownership; see the note there.
    if let Some(work_dir) = repo.workdir() {
        let rela_path = file.strip_prefix(work_dir)?;
        let rela_path = gix::path::try_into_bstr(rela_path)?;
        let (mut pipeline, _) = repo.filter_pipeline(None)?;
        let mut worktree_outcome =
            pipeline.convert_to_worktree(&data, rela_path.as_ref(), Delay::Forbid)?;
        let mut buf = Vec::with_capacity(data.len());
        worktree_outcome.read_to_end(&mut buf)?;
        Ok(buf)
    } else {
        Ok(data)
    }
}

pub(super) fn get_current_head_name(repo: &ThreadSafeRepository) -> Result<Arc<ArcSwap<Box<str>>>> {
    let repo = repo.to_thread_local();
    let head_ref = repo.head_ref()?;
    let head_commit = repo.head_commit()?;

    let name = match head_ref {
        Some(reference) => reference.name().shorten().to_string(),
        None => head_commit.id.to_hex_with_len(8).to_string(),
    };

    Ok(Arc::new(ArcSwap::from_pointee(name.into_boxed_str())))
}

pub(super) fn conflict_stages(
    repo: &ThreadSafeRepository,
    file: &Path,
) -> Result<crate::ConflictStages> {
    use gix::index::entry::{Mode, Stage};

    let repo = repo.to_thread_local();
    let file = gix::path::realpath(file)?;
    let relative = file.strip_prefix(repo.workdir().context("Working tree not found")?)?;
    let relative = gix::path::try_into_bstr(relative)?;
    let index = repo.index_or_empty()?;
    let mut stages = crate::ConflictStages {
        base: None,
        ours: None,
        theirs: None,
    };
    let (mut pipeline, _) = repo.filter_pipeline(None)?;
    for entry in index.entries() {
        if entry.path(&index) != relative.as_ref() || entry.stage() == Stage::Unconflicted {
            continue;
        }
        anyhow::ensure!(
            entry.mode == Mode::FILE || entry.mode == Mode::FILE_EXECUTABLE,
            "Merge mode supports regular text files only"
        );
        let object = repo.find_object(entry.id)?;
        let mut outcome =
            pipeline.convert_to_worktree(&object.data, relative.as_ref(), Delay::Forbid)?;
        let mut bytes = Vec::new();
        outcome.read_to_end(&mut bytes)?;
        anyhow::ensure!(!bytes.contains(&0), "Binary conflicts are not supported");
        match entry.stage() {
            Stage::Base => stages.base = Some(bytes),
            Stage::Ours => stages.ours = Some(bytes),
            Stage::Theirs => stages.theirs = Some(bytes),
            Stage::Unconflicted => unreachable!(),
        }
    }
    anyhow::ensure!(
        stages.base.is_some() || stages.ours.is_some() || stages.theirs.is_some(),
        "This file has no unresolved Git index entries"
    );
    Ok(stages)
}

pub(super) fn for_each_changed_file(
    repo: &ThreadSafeRepository,
    revision: &str,
    f: impl Fn(Result<FileChange>) -> bool,
) -> Result<()> {
    status(&repo.to_thread_local(), revision, f)
}

pub(super) fn open_repo(path: &Path, trust_full: bool) -> Result<ThreadSafeRepository> {
    // `trust_full` is the workspace-trust decision made by the caller, and it must be the
    // authority on the gix trust level. gix's own discovery (`discover_*`) ignores a
    // caller-supplied trust level: it always re-derives trust from `.git` ownership, so a malicious
    // `.git/config` in a user-owned directory would be opened as `Trust::Full` regardless of our
    // gate. Worse, the GIT_DIR-environment branch of that discovery panics because it never sets a
    // trust level at all. So we split discovery from opening: find the repository path ourselves,
    // then `open_opts(..).with(trust)`, which forces the trust level and skips gix's ownership
    // check. Under `Trust::Reduced`, gix then refuses to honor untrusted repository-local config
    // such as `filter.*` smudge/clean drivers.

    let trust = if trust_full {
        gix::sec::Trust::Full
    } else {
        gix::sec::Trust::Reduced
    };

    // Ensure the repo itself is an absolute real path, else we'll not match prefixes with
    // symlink-resolved files in `get_diff_base()` above.
    let path = gix::path::realpath(path)?;

    // On Windows various configuration options are bundled as part of the git installation. The
    // lookup is expensive; only do it there.
    let config = gix::open::permissions::Config {
        system: true,
        git: true,
        user: true,
        env: true,
        includes: true,
        git_binary: cfg!(windows),
    };

    let permissions = gix::open::Permissions {
        config,
        ..gix::open::Permissions::default_for_level(trust)
    };

    let discover_options = gix::discover::upwards::Options {
        dot_git_only: true,
        ..Default::default()
    };
    let (repo_path, _trust_from_ownership) = gix::discover::upwards_opts(&path, discover_options)
        .context("failed to discover git repo")?;
    let (git_dir, work_dir) = repo_path.into_repository_and_work_tree_directories();
    // Open through the checkout's .git file to preserve the discovered worktree root.
    // Reopening the administrative directory follows its relative gitdir backlink
    // and can leave `..` components in status paths and diff-base prefix checks.
    let git_path = work_dir.map(|dir| dir.join(".git")).unwrap_or(git_dir);

    let options = gix::open::Options::default()
        .permissions(permissions)
        .open_path_as_is(true)
        .with(trust);

    Ok(ThreadSafeRepository::open_opts(git_path, options)?)
}

/// Emulates the result of running `git status` from the command line.
fn status(repo: &Repository, revision: &str, f: impl Fn(Result<FileChange>) -> bool) -> Result<()> {
    let work_dir = repo
        .workdir()
        .ok_or_else(|| anyhow::anyhow!("working tree not found"))?
        .to_path_buf();

    let mut status_platform = repo
        .status(gix::progress::Discard)?
        // Here we discard the `status.showUntrackedFiles` config, as it makes little sense in
        // our case to not list new (untracked) files. We could have respected this config
        // if the default value weren't `Collapsed` though, as this default value would render
        // the feature unusable to many.
        .untracked_files(UntrackedFiles::Files)
        // Turn on file rename detection, which is off by default.
        .index_worktree_rewrites(Some(Rewrites {
            copies: None,
            percentage: Some(0.5),
            limit: 1000,
            ..Default::default()
        }));

    let current_index = repo.index_or_empty()?;
    let mut added_paths = HashSet::new();
    let mut conflict_paths = HashSet::new();
    for entry in current_index.entries() {
        if entry.stage() != gix::index::entry::Stage::Unconflicted {
            conflict_paths.insert(work_dir.join(entry.path(&current_index).to_path()?));
        }
    }
    match resolve_revision(repo, revision) {
        Ok(commit) => {
            let index = repo.index_from_tree(&commit.tree_id()?)?;
            let base_paths: HashSet<_> = index
                .entries()
                .iter()
                .map(|entry| entry.path(&index))
                .collect();
            for entry in current_index.entries() {
                let path = entry.path(&current_index);
                if !base_paths.contains(path) {
                    added_paths.insert(work_dir.join(path.to_path()?));
                }
            }
            status_platform = status_platform.index(index.into());
        }
        Err(_) if revision == "HEAD" && repo.head()?.is_unborn() => {}
        Err(err) => return Err(err),
    }

    // No filtering based on path
    let empty_patterns = vec![];

    let status_iter = status_platform.into_index_worktree_iter(empty_patterns)?;

    for item in status_iter {
        let Ok(item) = item.map_err(|err| f(Err(err.into()))) else {
            continue;
        };
        let change = match item {
            Item::Modification {
                rela_path, status, ..
            } => {
                let path = work_dir.join(rela_path.to_path()?);
                match status {
                    EntryStatus::Conflict { .. } => FileChange::Conflict { path },
                    EntryStatus::Change(Change::Removed) => FileChange::Deleted { path },
                    EntryStatus::Change(Change::Modification { .. }) => {
                        FileChange::Modified { path }
                    }
                    // Files marked with `git add --intent-to-add`. Such files
                    // still show up as new in `git status`, so it's appropriate
                    // to show them the same way as untracked files in the
                    // "changed file" picker. One example of this being used
                    // is Jujutsu, a Git-compatible VCS. It marks all new files
                    // with `--intent-to-add` automatically.
                    EntryStatus::IntentToAdd => FileChange::Untracked { path },
                    _ => continue,
                }
            }
            Item::DirectoryContents { entry, .. } if entry.status == Status::Untracked => {
                FileChange::Untracked {
                    path: work_dir.join(entry.rela_path.to_path()?),
                }
            }
            Item::Rewrite {
                source,
                dirwalk_entry,
                ..
            } => FileChange::Renamed {
                from_path: work_dir.join(source.rela_path().to_path()?),
                to_path: work_dir.join(dirwalk_entry.rela_path.to_path()?),
            },
            _ => continue,
        };
        let path = change.path();
        let is_added = added_paths.remove(path);
        let change = if conflict_paths.remove(path) {
            FileChange::Conflict {
                path: path.to_path_buf(),
            }
        } else if is_added && matches!(change, FileChange::Untracked { .. }) {
            FileChange::Added {
                path: path.to_path_buf(),
            }
        } else {
            change
        };
        if !f(Ok(change)) {
            return Ok(());
        }
    }

    for path in conflict_paths {
        added_paths.remove(&path);
        if !f(Ok(FileChange::Conflict { path })) {
            return Ok(());
        }
    }
    for path in added_paths {
        if path.exists() && !f(Ok(FileChange::Added { path })) {
            return Ok(());
        }
    }

    Ok(())
}

/// Finds the object that contains the contents of a file at a specific commit.
fn find_file_in_commit(
    repo: &Repository,
    commit: &Commit,
    file: &Path,
) -> Result<Option<ObjectId>> {
    let repo_dir = repo.workdir().context("repo has no worktree")?;
    let rel_path = file.strip_prefix(repo_dir)?;
    let tree = commit.tree()?;
    let Some(tree_entry) = tree.lookup_entry_by_path(rel_path)? else {
        return Ok(None);
    };
    match tree_entry.mode().kind() {
        // not a file, everything is new, do not show diff
        mode @ (EntryKind::Tree | EntryKind::Commit | EntryKind::Link) => {
            bail!("entry at {} is not a file but a {mode:?}", file.display())
        }
        // found a file
        EntryKind::Blob | EntryKind::BlobExecutable => Ok(Some(tree_entry.object_id())),
    }
}
