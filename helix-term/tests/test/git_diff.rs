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
