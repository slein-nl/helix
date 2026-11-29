use std::{
    fs::{self, OpenOptions},
    io,
    path::{Path, PathBuf},
};

use helix_stdx::{
    env::current_working_dir,
    path::{expand_tilde, fold_home_dir},
};
use helix_view::{editor::ConfigEvent, Editor};

use crate::{
    compositor::Component,
    job,
    ui::{completers, overlay::overlaid, Picker, PickerColumn, Prompt, PromptEvent},
};

const RECENT_LIMIT: usize = 50;

#[derive(Clone)]
enum Folder {
    Directory(PathBuf),
    Browse,
}

pub fn picker() -> Box<dyn Component> {
    let history = helix_loader::data_dir().join("gui-recent-directories.json");
    let mut directories = load_history(&history);
    directories.retain(|path| path.is_absolute() && path.is_dir());
    directories.truncate(RECENT_LIMIT);
    let cwd = current_working_dir();
    if !directories.contains(&cwd) {
        directories.push(cwd);
    }
    let options = directories
        .into_iter()
        .map(Folder::Directory)
        .chain([Folder::Browse]);
    let columns = [PickerColumn::new("Open folder", |item: &Folder, _| {
        match item {
            Folder::Directory(path) => fold_home_dir(path.as_path()).display().to_string(),
            Folder::Browse => "Browse or type a folder path…".into(),
        }
        .into()
    })];
    let picker = Picker::new(columns, 0, options, (), |_, _, _| {})
        .without_reopen()
        .with_deferred_callback(move |compositor, cx, choice, _| {
            let input = match choice {
                Folder::Browse => String::new(),
                Folder::Directory(path) if select(cx.editor, path, &history) => return,
                Folder::Directory(path) => path.display().to_string(),
            };
            compositor.push(Box::new(path_prompt(cx.editor, history.clone(), input)));
        });
    Box::new(overlaid(picker))
}

fn path_prompt(editor: &Editor, history: PathBuf, input: String) -> Prompt {
    let label = if input.is_empty() {
        "Folder path (Tab to complete): "
    } else {
        "Could not open folder. Retry: "
    };
    Prompt::new(
        label.into(),
        None,
        |editor, input| completers::directory_with_git_ignore(editor, input, false),
        move |cx, input, event| {
            if event != PromptEvent::Validate || input.is_empty() {
                return;
            }
            let path = expand_tilde(Path::new(input));
            if !select(cx.editor, &path, &history) {
                let input = input.to_owned();
                let history = history.clone();
                // Enter removes the prompt before we can offer the failed
                // path for editing again.
                job::dispatch_blocking(move |editor, compositor| {
                    compositor.push(Box::new(path_prompt(editor, history, input)));
                });
            }
        },
    )
    .with_line(input, editor)
}

fn select(editor: &mut Editor, path: &Path, history: &Path) -> bool {
    if let Err(err) = editor.set_cwd(path) {
        editor.set_error(format!("Could not open folder '{}': {err}", path.display()));
        return false;
    }
    if let Err(err) = save_selection(history, &current_working_dir()) {
        log::warn!(
            "Could not save recent folders to {}: {err}",
            history.display()
        );
    }
    let _ = editor
        .config_events
        .0
        .send(ConfigEvent::StartupDirectoryChanged);
    true
}

fn load_history(history: &Path) -> Vec<PathBuf> {
    let result = fs::File::open(history).and_then(|file| {
        serde_json::from_reader(io::BufReader::new(file)).map_err(io::Error::from)
    });
    match result {
        Ok(paths) => paths,
        Err(err) => {
            if err.kind() != io::ErrorKind::NotFound {
                log::warn!(
                    "Could not read recent folders from {}: {err}",
                    history.display()
                );
            }
            Vec::new()
        }
    }
}

fn save_selection(history: &Path, selected: &Path) -> io::Result<()> {
    let parent = history
        .parent()
        .expect("recent folders history has a parent");
    fs::create_dir_all(parent)?;
    // Lock a separate file so replacing the history leaves the lock intact.
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(history.with_extension("lock"))?;
    lock.lock()?;

    let mut paths = load_history(history);
    paths.retain(|path| path != selected);
    paths.truncate(RECENT_LIMIT - 1);
    paths.insert(0, selected.to_owned());
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer_pretty(temp.as_file_mut(), &paths)?;
    temp.persist(history)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_is_bounded_and_promotes_existing_entries() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let history = dir.path().join("recent.json");
        for i in 0..RECENT_LIMIT + 2 {
            save_selection(&history, &dir.path().join(format!("folder {i}")))?;
        }
        let selected = dir.path().join("folder 10");
        save_selection(&history, &selected)?;
        let paths = load_history(&history);
        assert_eq!(paths.len(), RECENT_LIMIT);
        assert_eq!(paths[0], selected);
        assert_eq!(paths.iter().filter(|path| **path == selected).count(), 1);
        assert!(!paths.contains(&dir.path().join("folder 0")));
        Ok(())
    }

    #[test]
    fn concurrent_windows_keep_both_selections() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let history = dir.path().join("recent.json");
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        std::thread::scope(|scope| {
            let first = scope.spawn(|| save_selection(&history, &a));
            save_selection(&history, &b)?;
            first.join().unwrap()
        })?;
        let mut paths = load_history(&history);
        paths.sort_unstable();
        assert_eq!(paths, vec![a, b]);
        Ok(())
    }
}
