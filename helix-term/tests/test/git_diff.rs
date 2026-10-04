use super::*;
use std::{path::Path, process::Command};

fn git(repo: &Path, args: &[&str]) -> anyhow::Result<()> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()?;
    anyhow::ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn repository() -> anyhow::Result<tempfile::TempDir> {
    let repo = tempfile::tempdir()?;
    git(repo.path(), &["init"])?;
    let file = repo.path().join("example.txt");
    std::fs::write(&file, "one\nold\nthree\n")?;
    git(repo.path(), &["add", "."])?;
    git(repo.path(), &["commit", "-m", "before"])?;
    std::fs::write(&file, "one\nnew\nthree\n")?;
    git(repo.path(), &["commit", "-am", "after"])?;
    Ok(repo)
}

fn merge_repository(operation: &str, add_add: bool) -> anyhow::Result<tempfile::TempDir> {
    let repo = tempfile::tempdir()?;
    git(repo.path(), &["init", "-b", "main"])?;
    git(repo.path(), &["config", "core.autocrlf", "false"])?;
    git(repo.path(), &["config", "merge.conflictStyle", "diff3"])?;
    std::fs::write(repo.path().join("other.txt"), "other\n")?;
    let file = repo.path().join("example.txt");
    if !add_add {
        std::fs::write(&file, "header\nbase\nfooter\n")?;
    }
    git(repo.path(), &["add", "."])?;
    git(repo.path(), &["commit", "-m", "base"])?;
    git(repo.path(), &["checkout", "-b", "incoming"])?;
    std::fs::write(&file, "header\ntheirs\nfooter\n")?;
    git(repo.path(), &["add", "."])?;
    git(repo.path(), &["commit", "-m", "incoming"])?;
    git(repo.path(), &["checkout", "main"])?;
    std::fs::write(&file, "header\nours\nfooter\n")?;
    git(repo.path(), &["add", "."])?;
    git(repo.path(), &["commit", "-m", "local"])?;
    assert!(git(repo.path(), &[operation, "incoming"]).is_err());
    Ok(repo)
}

#[tokio::test(flavor = "multi_thread")]
async fn diff_picker_open_jumps_to_first_change_using_selected_base() -> anyhow::Result<()> {
    let repo = repository()?;
    let file = repo.path().join("example.txt");
    let mut app = AppBuilder::new().build()?;
    app.editor.set_git_diff_revision(&file, "HEAD~1")?;
    app.editor
        .open_git_diff_file(&file, helix_view::editor::Action::Replace)?;
    let session = &app.editor.diff_sessions[0];
    let source = &app.editor.documents[&session.doc_b()];
    assert_eq!(app.editor.tree.focus, session.view_b());
    assert_eq!(
        source
            .selection(session.view_b())
            .primary()
            .cursor_line(source.text().slice(..)),
        1
    );
    assert_eq!(
        app.editor.documents[&session.doc_a()].text().to_string(),
        "one\nold\nthree\n"
    );
    assert!(
        app.editor.tree.get(session.view_a()).area.x > app.editor.tree.get(session.view_b()).area.x
    );
    assert!(!source.is_modified());
    test_key_sequences(&mut app, vec![(Some(":qa!<ret>"), None)], true).await
}

#[tokio::test(flavor = "multi_thread")]
async fn diff_picker_open_preserves_existing_buffer_and_selection() -> anyhow::Result<()> {
    let repo = repository()?;
    let file = repo.path().join("example.txt");
    let mut app = AppBuilder::new()
        .with_file(&file, None)
        .with_input_text("one\nUNSAVED\n#[|three]#\n")
        .build()?;
    let source_view = app.editor.tree.focus;
    let source_id = app.editor.tree.get(source_view).doc;
    let selection = app.editor.documents[&source_id]
        .selection(source_view)
        .clone();
    let other = repo.path().join("other.txt");
    std::fs::write(&other, "other\n")?;
    app.editor
        .open(&other, helix_view::editor::Action::VerticalSplit)?;
    app.editor
        .open_git_diff_file(&file, helix_view::editor::Action::Replace)?;
    assert_eq!(app.editor.tree.focus, source_view);
    assert_eq!(app.editor.tree.views().count(), 3);
    let source = &app.editor.documents[&source_id];
    assert_eq!(source.selection(source_view), &selection);
    assert_eq!(source.text().to_string(), "one\nUNSAVED\nthree\n");
    assert!(source.is_modified());
    let snapshot_view = app.editor.diff_sessions[0].view_a();
    let snapshot_id = app.editor.diff_sessions[0].doc_a();
    app.editor.focus(snapshot_view);
    app.editor
        .documents
        .get_mut(&snapshot_id)
        .unwrap()
        .set_selection(snapshot_view, Selection::point(0));
    app.editor
        .open_git_diff_file(&file, helix_view::editor::Action::Replace)?;
    assert_eq!(app.editor.tree.views().count(), 3);
    assert_eq!(app.editor.diff_sessions.len(), 1);
    assert_eq!(
        app.editor.documents[&source_id].selection(source_view),
        &selection
    );
    test_key_sequences(&mut app, vec![(Some(":qa!<ret>"), None)], true).await?;
    assert_eq!(std::fs::read_to_string(file)?, "one\nnew\nthree\n");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn diff_picker_open_handles_missing_and_unchanged_files() -> anyhow::Result<()> {
    use helix_view::editor::Action;

    for contents in [
        None,
        Some(""),
        Some("one\nnew\n"),
        Some("one\nnew\nthree\n"),
    ] {
        let repo = repository()?;
        let file = repo.path().join("example.txt");
        if let Some(contents) = contents {
            std::fs::write(&file, contents)?;
        } else {
            std::fs::remove_file(&file)?;
        }
        let index = std::fs::read(repo.path().join(".git/index"))?;
        let mut app = AppBuilder::new().build()?;
        app.editor
            .open_git_diff_file(&file, Action::VerticalSplit)?;
        let session = &app.editor.diff_sessions[0];
        let source = &app.editor.documents[&session.doc_b()];
        assert_eq!(app.editor.tree.views().count(), 3);
        assert_eq!(
            source.text().to_string(),
            contents.unwrap_or(helix_core::NATIVE_LINE_ENDING.as_str())
        );
        let cursor = source
            .selection(session.view_b())
            .primary()
            .cursor(source.text().slice(..));
        assert!(cursor <= source.text().len_chars());
        assert_eq!(
            session.hunks().is_empty(),
            contents == Some("one\nnew\nthree\n")
        );
        if contents.is_none() {
            assert!(!file.exists());
        }
        assert_eq!(std::fs::read(repo.path().join(".git/index"))?, index);
        test_key_sequences(&mut app, vec![(Some(":qa!<ret>"), None)], true).await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn diff_picker_open_compares_untracked_files_to_empty() -> anyhow::Result<()> {
    let repo = repository()?;
    let file = repo.path().join("untracked.txt");
    std::fs::write(&file, "new file\n")?;
    let mut app = AppBuilder::new().build()?;
    app.editor
        .open_git_diff_file(&file, helix_view::editor::Action::Replace)?;
    let session = &app.editor.diff_sessions[0];
    assert_eq!(app.editor.documents[&session.doc_a()].text().len_chars(), 0);
    let source = &app.editor.documents[&session.doc_b()];
    assert_eq!(
        source
            .selection(session.view_b())
            .primary()
            .cursor_line(source.text().slice(..)),
        0
    );
    test_key_sequences(&mut app, vec![(Some(":qa!<ret>"), None)], true).await
}

#[tokio::test(flavor = "multi_thread")]
async fn comparison_buffer_navigation_keeps_both_panes() -> anyhow::Result<()> {
    for command in [":diff", ":merge"] {
        let repo = merge_repository("merge", false)?;
        let file = repo.path().join("example.txt");
        let mut app = AppBuilder::new().with_file(&file, None).build()?;
        let source_view = app.editor.tree.focus;
        let source_id = app.editor.tree.get(source_view).doc;
        test_key_sequences(
            &mut app,
            vec![
                (
                    Some(&format!("iUNSAVED<esc>{command}<ret>gn")),
                    Some(&|app| {
                        helpers::assert_status_not_error(&app.editor);
                        assert_eq!(app.editor.tree.views().count(), 2);
                        let session = &app.editor.diff_sessions[0];
                        assert_eq!(app.editor.tree.focus, session.view_a());
                        assert_eq!(session.view_b(), source_view);
                        assert_eq!(session.doc_b(), source_id);
                        assert!(app.editor.documents[&session.doc_a()].readonly);
                        assert!(app.editor.documents[&source_id].is_modified());
                    }),
                ),
                (
                    Some("gp<C-w>l<C-w>hgn"),
                    Some(&|app| {
                        helpers::assert_status_not_error(&app.editor);
                        assert_eq!(app.editor.tree.views().count(), 2);
                        assert_eq!(app.editor.diff_sessions.len(), 1);
                        let session = &app.editor.diff_sessions[0];
                        assert_eq!(app.editor.tree.focus, session.view_a());
                        assert!(app.editor.documents[&source_id]
                            .text()
                            .to_string()
                            .starts_with("UNSAVED"));
                    }),
                ),
                (Some(":diff-off<ret>:qa!<ret>"), None),
            ],
            true,
        )
        .await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn comparison_jumps_use_the_surviving_view() -> anyhow::Result<()> {
    for merge in [false, true] {
        let repo = merge_repository("merge", false)?;
        let file = repo.path().join("example.txt");
        let mut app = AppBuilder::new().with_file(&file, None).build()?;
        let source_view = app.editor.tree.focus;
        let source_id = app.editor.tree.get(source_view).doc;
        if merge {
            app.editor.open_merge()?;
        } else {
            app.editor.open_git_diff(None)?;
        }
        let session = &app.editor.diff_sessions[0];
        let snapshot_view = session.view_a();
        let snapshot_id = session.doc_a();

        for (origin, destination, document_id, position) in [
            (source_view, snapshot_view, snapshot_id, 1),
            (snapshot_view, source_view, source_id, 2),
        ] {
            let document = app.editor.documents.get_mut(&document_id).unwrap();
            app.editor
                .tree
                .get_mut(origin)
                .push_jump(document, (document_id, Selection::point(position)));
            app.editor.jump_backward(origin, 1);
            assert_eq!(app.editor.tree.focus, destination);
            assert_eq!(app.editor.tree.views().count(), 2);
            assert_eq!(app.editor.diff_sessions.len(), 1);
            let document = &app.editor.documents[&document_id];
            assert_eq!(
                document
                    .selection(destination)
                    .primary()
                    .cursor(document.text().slice(..)),
                position
            );
        }

        let other_id = app.editor.open(
            &repo.path().join("other.txt"),
            helix_view::editor::Action::Load,
        )?;
        app.editor.focus(snapshot_view);
        let document = app.editor.documents.get_mut(&other_id).unwrap();
        app.editor
            .tree
            .get_mut(snapshot_view)
            .push_jump(document, (other_id, Selection::point(3)));
        app.editor.jump_backward(snapshot_view, 1);
        assert_eq!(app.editor.tree.focus, source_view);
        assert_eq!(app.editor.tree.views().count(), 1);
        assert_eq!(app.editor.tree.get(source_view).doc, other_id);
        assert!(app.editor.diff_sessions.is_empty());
        assert!(!app.editor.documents.contains_key(&snapshot_id));
        let document = &app.editor.documents[&other_id];
        assert_eq!(
            document
                .selection(source_view)
                .primary()
                .cursor(document.text().slice(..)),
            3
        );
        test_key_sequences(&mut app, vec![(Some(":qa!<ret>"), None)], true).await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn merge_resolutions_are_undoable_and_never_stage() -> anyhow::Result<()> {
    let repo = merge_repository("merge", false)?;
    let file = repo.path().join("example.txt");
    let original = std::fs::read_to_string(&file)?;
    let index_before = std::fs::read(repo.path().join(".git/index"))?;
    let mut app = AppBuilder::new().with_file(&file, None).build()?;
    let view_id = app.editor.tree.focus;
    let document_id = app.editor.tree.get(view_id).doc;
    test_key_sequences(
        &mut app,
        vec![
            (
                Some("iUNSAVED<esc>:merge<ret>:merge<ret>"),
                Some(&|app| {
                    helpers::assert_status_not_error(&app.editor);
                    assert_eq!(app.editor.tree.focus, view_id);
                    assert_eq!(app.editor.tree.views().count(), 2);
                    let session = &app.editor.diff_sessions[0];
                    assert!(session.merge.is_some());
                    assert!(
                        app.editor.tree.get(session.view_a()).area.x
                            > app.editor.tree.get(view_id).area.x
                    );
                    let reference = &app.editor.documents[&session.doc_a()];
                    assert!(reference.readonly);
                    assert_eq!(reference.text().to_string(), "header\ntheirs\nfooter\n");
                    assert_eq!(
                        app.editor.documents[&document_id].text().to_string(),
                        format!("UNSAVED{original}")
                    );
                }),
            ),
            (
                Some("]g:merge-ours<ret>"),
                Some(&|app| {
                    helpers::assert_status_not_error(&app.editor);
                    assert_eq!(
                        app.editor.documents[&document_id].text().to_string(),
                        "UNSAVEDheader\nours\nfooter\n"
                    );
                }),
            ),
            (
                Some("u"),
                Some(&|app| {
                    assert_eq!(
                        app.editor.documents[&document_id].text().to_string(),
                        format!("UNSAVED{original}")
                    );
                }),
            ),
            (
                Some("gg]g:merge-theirs<ret>"),
                Some(&|app| {
                    helpers::assert_status_not_error(&app.editor);
                    assert_eq!(
                        app.editor.documents[&document_id].text().to_string(),
                        "UNSAVEDheader\ntheirs\nfooter\n"
                    );
                }),
            ),
            (
                Some("ugg]g:merge-both<ret>"),
                Some(&|app| {
                    helpers::assert_status_not_error(&app.editor);
                    assert_eq!(
                        app.editor.documents[&document_id].text().to_string(),
                        "UNSAVEDheader\nours\ntheirs\nfooter\n"
                    );
                }),
            ),
            (
                Some(":merge-off<ret>"),
                Some(&|app| {
                    helpers::assert_status_not_error(&app.editor);
                    assert!(app.editor.diff_sessions.is_empty());
                    assert_eq!(app.editor.tree.views().count(), 1);
                    assert!(app.editor.documents[&document_id].is_modified());
                    assert!(app
                        .editor
                        .documents()
                        .all(|document| document.git_snapshot.is_none()));
                }),
            ),
            (Some(":qa!<ret>"), None),
        ],
        true,
    )
    .await?;
    assert_eq!(std::fs::read_to_string(&file)?, original);
    assert_eq!(std::fs::read(repo.path().join(".git/index"))?, index_before);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn merge_references_ignore_diff_base_and_are_readonly() -> anyhow::Result<()> {
    let repo = merge_repository("merge", false)?;
    let file = repo.path().join("example.txt");
    let original = std::fs::read_to_string(&file)?;
    let destination = repo.path().join("must-not-exist.txt");
    let mut app = AppBuilder::new().with_file(&file, None).build()?;
    test_key_sequences(
        &mut app,
        vec![
            (
                Some(":merge<ret>:merge-show ours<ret>:diff-base HEAD~1<ret>"),
                Some(&|app| {
                    helpers::assert_status_not_error(&app.editor);
                    let session = &app.editor.diff_sessions[0];
                    assert_eq!(
                        app.editor.documents[&session.doc_a()].text().to_string(),
                        "header\nours\nfooter\n"
                    );
                    assert_eq!(
                        app.editor.documents[&session.doc_b()].text().to_string(),
                        original
                    );
                }),
            ),
            (
                Some(":merge-show base<ret>"),
                Some(&|app| {
                    helpers::assert_status_not_error(&app.editor);
                    assert_eq!(
                        app.editor.documents[&app.editor.diff_sessions[0].doc_a()]
                            .text()
                            .to_string(),
                        "header\nbase\nfooter\n"
                    );
                }),
            ),
            (
                Some(&format!(
                    ":merge-show theirs<ret><C-w>wiedit<esc>:write! {}<ret>",
                    destination.display()
                )),
                Some(&|app| {
                    let session = &app.editor.diff_sessions[0];
                    assert_eq!(
                        app.editor.documents[&session.doc_a()].text().to_string(),
                        "header\ntheirs\nfooter\n"
                    );
                    assert!(!destination.exists());
                }),
            ),
            (
                Some(":merge-ours<ret>:diffput<ret>"),
                Some(&|app| {
                    assert_eq!(
                        app.editor.documents[&app.editor.diff_sessions[0].doc_b()]
                            .text()
                            .to_string(),
                        original
                    );
                }),
            ),
            (
                Some("]g"),
                Some(&|app| {
                    helpers::assert_status_not_error(&app.editor);
                    let session = &app.editor.diff_sessions[0];
                    assert_eq!(app.editor.tree.focus, session.view_b());
                }),
            ),
            (
                Some(":diffget<ret>:diff HEAD<ret>"),
                Some(&|app| {
                    assert!(app.editor.diff_sessions[0].merge.is_some());
                    assert_eq!(
                        app.editor.documents[&app.editor.diff_sessions[0].doc_b()]
                            .text()
                            .to_string(),
                        original
                    );
                }),
            ),
            (
                Some(&format!(
                    ":open {}<ret>",
                    repo.path().join("other.txt").display()
                )),
                Some(&|app| {
                    helpers::assert_status_not_error(&app.editor);
                    assert!(app.editor.diff_sessions.is_empty());
                    assert_eq!(app.editor.tree.views().count(), 1);
                    assert!(app
                        .editor
                        .documents()
                        .all(|document| document.git_snapshot.is_none()));
                }),
            ),
            (Some(":qa!<ret>"), None),
        ],
        true,
    )
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn merge_reads_index_stages_during_rebase() -> anyhow::Result<()> {
    let repo = merge_repository("rebase", false)?;
    let file = repo.path().join("example.txt");
    let mut app = AppBuilder::new().with_file(&file, None).build()?;
    test_key_sequences(
        &mut app,
        vec![
            (
                Some(":merge<ret>:merge-show ours<ret>"),
                Some(&|app| {
                    helpers::assert_status_not_error(&app.editor);
                    assert_eq!(
                        app.editor.documents[&app.editor.diff_sessions[0].doc_a()]
                            .text()
                            .to_string(),
                        "header\ntheirs\nfooter\n"
                    );
                }),
            ),
            (
                Some(":merge-show theirs<ret>"),
                Some(&|app| {
                    helpers::assert_status_not_error(&app.editor);
                    assert_eq!(
                        app.editor.documents[&app.editor.diff_sessions[0].doc_a()]
                            .text()
                            .to_string(),
                        "header\nours\nfooter\n"
                    );
                }),
            ),
            (Some(":merge-off<ret>:qa!<ret>"), None),
        ],
        true,
    )
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn merge_add_add_has_no_base_and_preserves_partial_resolution() -> anyhow::Result<()> {
    let repo = merge_repository("merge", true)?;
    let file = repo.path().join("example.txt");
    std::fs::write(&file, "already resolved manually\n")?;
    let mut app = AppBuilder::new().with_file(&file, None).build()?;
    test_key_sequences(
        &mut app,
        vec![
            (
                Some(":merge<ret>"),
                Some(&|app| {
                    helpers::assert_status_not_error(&app.editor);
                    let session = &app.editor.diff_sessions[0];
                    assert!(session.merge.as_ref().unwrap().base.is_none());
                    assert_eq!(
                        app.editor.documents[&session.doc_b()].text().to_string(),
                        "already resolved manually\n"
                    );
                }),
            ),
            (
                Some(":merge-show base<ret>:merge-ours<ret>"),
                Some(&|app| {
                    let session = &app.editor.diff_sessions[0];
                    assert_eq!(
                        app.editor.documents[&session.doc_b()].text().to_string(),
                        "already resolved manually\n"
                    );
                    assert_eq!(
                        app.editor.documents[&session.doc_a()].text().to_string(),
                        "header\ntheirs\nfooter\n"
                    );
                }),
            ),
            (Some(":merge-off<ret>:qa!<ret>"), None),
        ],
        true,
    )
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn merge_closing_views_preserves_unsaved_results() -> anyhow::Result<()> {
    let repo = merge_repository("merge", false)?;
    let file = repo.path().join("example.txt");
    let mut app = AppBuilder::new().with_file(&file, None).build()?;
    test_key_sequences(
        &mut app,
        vec![
            (
                Some(":merge<ret>]g:merge-ours<ret>:quit<ret>"),
                Some(&|app| {
                    assert_eq!(app.editor.tree.views().count(), 2);
                    assert!(app.editor.diff_sessions[0].merge.is_some());
                    assert!(
                        app.editor.documents[&app.editor.diff_sessions[0].doc_b()].is_modified()
                    );
                }),
            ),
            (
                Some("<C-w>w:quit<ret>"),
                Some(&|app| {
                    helpers::assert_status_not_error(&app.editor);
                    assert_eq!(app.editor.tree.views().count(), 1);
                    assert!(app.editor.diff_sessions.is_empty());
                    assert!(app
                        .editor
                        .documents()
                        .all(|document| document.git_snapshot.is_none()));
                    assert_eq!(
                        app.editor.documents[&app.editor.tree.get(app.editor.tree.focus).doc]
                            .text()
                            .to_string(),
                        "header\nours\nfooter\n"
                    );
                }),
            ),
            (
                Some(":merge<ret><C-w>w:buffer-close<ret>"),
                Some(&|app| {
                    helpers::assert_status_not_error(&app.editor);
                    assert_eq!(app.editor.tree.views().count(), 1);
                    assert!(app.editor.diff_sessions.is_empty());
                    assert!(app
                        .editor
                        .documents()
                        .all(|document| document.git_snapshot.is_none()));
                }),
            ),
            (Some(":merge<ret>:qa!<ret>"), None),
        ],
        true,
    )
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn merge_navigation_and_acceptance_track_current_markers() -> anyhow::Result<()> {
    let repo = merge_repository("merge", false)?;
    let file = repo.path().join("example.txt");
    let first = "<<<<<<< ours\none\n=======\nuno\n>>>>>>> theirs\n";
    let second = "<<<<<<< ours\ntwo\n||||||| base\nold\n=======\ndos\n>>>>>>> theirs\n";
    std::fs::write(&file, format!("header\n{first}middle\n{second}end\n"))?;
    let mut app = AppBuilder::new().with_file(&file, None).build()?;
    let document_id = app.editor.tree.get(app.editor.tree.focus).doc;
    let malformed = std::cell::RefCell::new(String::new());
    test_key_sequences(
        &mut app,
        vec![
            (
                Some(":merge<ret>2]g:merge-theirs<ret>"),
                Some(&|app| {
                    helpers::assert_status_not_error(&app.editor);
                    assert_eq!(
                        app.editor.documents[&document_id].text().to_string(),
                        format!("header\n{first}middle\ndos\nend\n")
                    );
                }),
            ),
            (
                Some("[g:merge-ours<ret>"),
                Some(&|app| {
                    helpers::assert_status_not_error(&app.editor);
                    assert_eq!(
                        app.editor.documents[&document_id].text().to_string(),
                        "header\none\nmiddle\ndos\nend\n"
                    );
                }),
            ),
            (
                Some("ugg]gxd"),
                Some(&|app| {
                    malformed.replace(app.editor.documents[&document_id].text().to_string());
                }),
            ),
            (
                Some(":merge-both<ret>"),
                Some(&|app| {
                    assert!(app.editor.get_status().unwrap().0.contains("marker"));
                    assert_eq!(
                        app.editor.documents[&document_id].text().to_string(),
                        *malformed.borrow()
                    );
                }),
            ),
            (Some(":qa!<ret>"), None),
        ],
        true,
    )
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn merge_rejects_unconflicted_files_without_opening_views() -> anyhow::Result<()> {
    let repo = repository()?;
    let file = repo.path().join("example.txt");
    let mut app = AppBuilder::new().with_file(&file, None).build()?;
    test_key_sequences(
        &mut app,
        vec![
            (
                Some(":merge<ret>"),
                Some(&|app| {
                    assert!(app.editor.diff_sessions.is_empty());
                    assert_eq!(app.editor.tree.views().count(), 1);
                    assert!(app
                        .editor
                        .get_status()
                        .unwrap()
                        .0
                        .contains("no unresolved Git index entries"));
                }),
            ),
            (Some(":qa!<ret>"), None),
        ],
        true,
    )
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn current_buffer_diff_preserves_unsaved_edits_selection_and_view() -> anyhow::Result<()> {
    let repo = repository()?;
    let file = repo.path().join("example.txt");
    let mut app = AppBuilder::new().with_file(&file, None).build()?;
    let view_id = app.editor.tree.focus;
    let document_id = app.editor.tree.get(view_id).doc;
    let selection_before = std::cell::RefCell::new(None);
    test_key_sequences(
        &mut app,
        vec![
            (
                Some("jiUNSAVED<esc>"),
                Some(&|app| {
                    selection_before.replace(Some(
                        app.editor.documents[&document_id]
                            .selection(view_id)
                            .clone(),
                    ));
                }),
            ),
            (
                Some(":diff<ret>"),
                Some(&|app| {
                    helpers::assert_status_not_error(&app.editor);
                    assert_eq!(app.editor.tree.focus, view_id);
                    assert_eq!(app.editor.tree.get(view_id).doc, document_id);
                    let source = &app.editor.documents[&document_id];
                    assert_eq!(source.text().to_string(), "one\nUNSAVEDnew\nthree\n");
                    assert_eq!(
                        Some(source.selection(view_id)),
                        selection_before.borrow().as_ref()
                    );
                    assert!(source.is_modified());
                    let session = &app.editor.diff_sessions[0];
                    let snapshot = &app.editor.documents[&session.doc_a()];
                    assert_eq!(snapshot.text().to_string(), "one\nnew\nthree\n");
                    assert!(snapshot.readonly);
                    assert!(snapshot.path().is_none());
                    assert!(snapshot.display_name().ends_with("@HEAD"));
                    assert!(
                        app.editor.tree.get(session.view_a()).area.x
                            > app.editor.tree.get(view_id).area.x
                    );
                }),
            ),
            (
                Some(":diff-off<ret>"),
                Some(&|app| {
                    helpers::assert_status_not_error(&app.editor);
                    assert_eq!(app.editor.tree.focus, view_id);
                    assert_eq!(app.editor.tree.views().count(), 1);
                    assert!(app.editor.diff_sessions.is_empty());
                    assert!(app
                        .editor
                        .documents()
                        .all(|document| document.git_snapshot.is_none()));
                    assert!(app.editor.documents[&document_id].is_modified());
                }),
            ),
            (Some(":qa!<ret>"), None),
        ],
        true,
    )
    .await?;
    assert_eq!(std::fs::read_to_string(file)?, "one\nnew\nthree\n");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn revision_changes_update_existing_diff_and_gutters_atomically() -> anyhow::Result<()> {
    let repo = repository()?;
    let file = repo.path().join("example.txt");
    let mut app = AppBuilder::new().with_file(&file, None).build()?;
    test_key_sequences(
        &mut app,
        vec![
            (
                Some(":diff HEAD~1<ret>"),
                Some(&|app| {
                    helpers::assert_status_not_error(&app.editor);
                    let session = &app.editor.diff_sessions[0];
                    assert_eq!(
                        app.editor.documents[&session.doc_a()].text().to_string(),
                        "one\nold\nthree\n"
                    );
                    assert_eq!(app.editor.diff_providers.diff_revision(&file), "HEAD~1");
                    assert_eq!(
                        app.editor.documents[&session.doc_b()]
                            .diff_handle()
                            .unwrap()
                            .load()
                            .diff_base()
                            .to_string(),
                        "one\nold\nthree\n"
                    );
                }),
            ),
            (
                Some(":diff invalid-revision<ret>"),
                Some(&|app| {
                    assert_eq!(app.editor.diff_providers.diff_revision(&file), "HEAD~1");
                    assert_eq!(app.editor.diff_sessions.len(), 1);
                    assert_eq!(
                        app.editor.documents[&app.editor.diff_sessions[0].doc_a()]
                            .text()
                            .to_string(),
                        "one\nold\nthree\n"
                    );
                }),
            ),
            (
                Some(":diff-base HEAD<ret>"),
                Some(&|app| {
                    helpers::assert_status_not_error(&app.editor);
                    assert_eq!(app.editor.tree.views().count(), 2);
                    let session = &app.editor.diff_sessions[0];
                    assert_eq!(
                        app.editor.documents[&session.doc_a()].text().to_string(),
                        "one\nnew\nthree\n"
                    );
                    assert!(app.editor.documents[&session.doc_a()]
                        .display_name()
                        .ends_with("@HEAD"));
                    assert_eq!(app.editor.diff_providers.diff_revision(&file), "HEAD");
                }),
            ),
            (Some(":diff<ret>:diff-off<ret>:qa!<ret>"), None),
        ],
        true,
    )
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn historical_buffer_rejects_edits_writes_and_diffput() -> anyhow::Result<()> {
    let repo = repository()?;
    let file = repo.path().join("example.txt");
    let destination = repo.path().join("must-not-exist.txt");
    let mut app = AppBuilder::new().with_file(&file, None).build()?;
    test_key_sequences(
        &mut app,
        vec![
            (
                Some("j:diff HEAD~1<ret>:diffput<ret><C-w>wiedit<esc>"),
                Some(&|app| {
                    let session = &app.editor.diff_sessions[0];
                    let snapshot = &app.editor.documents[&session.doc_a()];
                    assert_eq!(snapshot.text().to_string(), "one\nold\nthree\n");
                    assert!(!snapshot.is_modified());
                    assert_eq!(
                        app.editor.documents[&session.doc_b()].text().to_string(),
                        "one\nnew\nthree\n"
                    );
                }),
            ),
            (
                Some(&format!(":write! {}<ret>", destination.display())),
                Some(&|app| {
                    assert!(!destination.exists());
                    assert!(
                        !app.editor.documents[&app.editor.diff_sessions[0].doc_a()].is_modified()
                    );
                }),
            ),
            (
                Some(":diff-off<ret>"),
                Some(&|app| {
                    helpers::assert_status_not_error(&app.editor);
                    assert_eq!(app.editor.tree.views().count(), 1);
                    assert_eq!(
                        app.editor.documents[&app.editor.tree.get(app.editor.tree.focus).doc]
                            .path(),
                        Some(file.as_path())
                    );
                }),
            ),
            (Some(":qa!<ret>"), None),
        ],
        true,
    )
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn restoring_hunk_changes_only_the_working_buffer() -> anyhow::Result<()> {
    let repo = repository()?;
    let file = repo.path().join("example.txt");
    let mut app = AppBuilder::new().with_file(&file, None).build()?;
    test_key_sequences(
        &mut app,
        vec![
            (
                Some("j:diff HEAD~1<ret>:diffget<ret>"),
                Some(&|app| {
                    helpers::assert_status_not_error(&app.editor);
                    let session = &app.editor.diff_sessions[0];
                    assert_eq!(
                        app.editor.documents[&session.doc_b()].text().to_string(),
                        "one\nold\nthree\n"
                    );
                    assert!(app.editor.documents[&session.doc_b()].is_modified());
                }),
            ),
            (
                Some("u:diff-off<ret>"),
                Some(&|app| {
                    let document =
                        &app.editor.documents[&app.editor.tree.get(app.editor.tree.focus).doc];
                    assert_eq!(document.text().to_string(), "one\nnew\nthree\n");
                }),
            ),
            (Some(":qa!<ret>"), None),
        ],
        true,
    )
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn opening_another_file_cleans_up_git_diff() -> anyhow::Result<()> {
    let repo = repository()?;
    let file = repo.path().join("example.txt");
    let other = repo.path().join("other.txt");
    std::fs::write(&other, "other\n")?;
    let mut app = AppBuilder::new().with_file(&file, None).build()?;
    test_key_sequences(
        &mut app,
        vec![
            (
                Some(&format!(":diff<ret>:open {}<ret>", other.display())),
                Some(&|app| {
                    helpers::assert_status_not_error(&app.editor);
                    assert!(app.editor.diff_sessions.is_empty());
                    assert_eq!(app.editor.tree.views().count(), 1);
                    assert!(app
                        .editor
                        .documents()
                        .all(|document| document.git_snapshot.is_none()));
                    assert_eq!(
                        app.editor.documents[&app.editor.tree.get(app.editor.tree.focus).doc]
                            .path(),
                        Some(other.as_path())
                    );
                }),
            ),
            (
                Some(":diff<ret>"),
                Some(&|app| {
                    helpers::assert_status_not_error(&app.editor);
                    assert!(
                        app.editor.documents[&app.editor.diff_sessions[0].doc_a()]
                            .text()
                            .len_chars()
                            == 0
                    );
                }),
            ),
            (Some(":qa!<ret>"), None),
        ],
        true,
    )
    .await
}
