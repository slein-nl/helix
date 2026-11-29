use std::cell::RefCell;

use helix_core::Position;
use helix_loader::workspace_trust::WorkspaceTrust;
use helix_term::{
    application::Application,
    args::Args,
    frontend::{frame::FrameFrontend, FrontendEvent},
};
use helix_view::{
    doc,
    graphics::{CursorKind, Rect},
    input::{parse_macro, Event},
};

use super::helpers::{test_config, test_syntax_loader};

#[tokio::test(flavor = "multi_thread")]
async fn desktop_input_produces_frames_and_checks_unsaved_buffers_on_close() -> anyhow::Result<()> {
    let latest = RefCell::new(None);
    let mut config = test_config();
    config.editor.file_watcher.enable = false;
    let frontend = FrameFrontend::new(Rect::new(0, 0, 70, 20), None, &config, |frame| {
        latest.replace(Some(frame));
    });
    let mut app = Application::with_frontend(
        Args::default(),
        config,
        test_syntax_loader(None),
        WorkspaceTrust::fully_trusted(),
        frontend,
        false,
    )?;
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let mut input = tokio_stream::wrappers::UnboundedReceiverStream::new(rx);

    tx.send(Ok(FrontendEvent::Input(Event::Resize(60, 15))))?;
    tx.send(Ok(FrontendEvent::Input(Event::Paste("hello 界".into()))))?;
    tx.send(Ok(FrontendEvent::CloseRequested))?;
    assert!(app.event_loop_until_idle(&mut input).await);
    assert!(doc!(app.editor).text().to_string().contains("hello 界"));
    {
        let latest = latest.borrow();
        let frame = latest.as_ref().expect("input should publish a frame");
        assert_eq!(frame.buffer.area, Rect::new(0, 0, 60, 15));
        assert!(frame.cursor.is_some());
        assert_eq!(frame.cursor_kind, CursorKind::Block);
        let layout = frame
            .layout
            .as_ref()
            .expect("document layout for the desktop frame");
        assert_eq!(layout.panes.len(), 1);
        assert_eq!(layout.panes[0].rows[0], Some(0));
        assert!(frame
            .buffer
            .content
            .iter()
            .any(|cell| { cell.symbol.as_str() == "界" && cell.width() == 2 }));
        let status: String = frame
            .buffer
            .content
            .iter()
            .rev()
            .take(60)
            .rev()
            .map(|cell| cell.symbol.as_str())
            .collect();
        assert!(status.contains("unsaved buffer"), "{status}");
    }

    for key in parse_macro(":qa!<ret>")? {
        tx.send(Ok(FrontendEvent::Input(Event::Key(key))))?;
    }
    assert!(!app.event_loop_until_idle(&mut input).await);
    assert!(app.close().await.is_empty());
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn incremental_search_exposes_document_and_prompt_cursors() -> anyhow::Result<()> {
    let file = tempfile::Builder::new().suffix(".txt").tempfile()?;
    let mut lines = vec![""; 32];
    lines[2] = "vertex";
    lines[5] = "vector";
    lines[27] = "vertex";
    std::fs::write(file.path(), lines.join("\n"))?;
    let mut args = Args::default();
    args.files
        .insert(file.path().into(), vec![Position::new(3, 0)]);

    let latest = RefCell::new(None);
    let mut config = test_config();
    config.editor.file_watcher.enable = false;
    config.editor.scrolloff = 0;
    let frontend = FrameFrontend::new(Rect::new(0, 0, 60, 35), None, &config, |frame| {
        latest.replace(Some(frame));
    });
    let mut app = Application::with_frontend(
        args,
        config,
        test_syntax_loader(None),
        WorkspaceTrust::fully_trusted(),
        frontend,
        false,
    )?;
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let mut input = tokio_stream::wrappers::UnboundedReceiverStream::new(rx);

    for (keys, row, searching) in [("/ve", 5, true), ("rtex", 27, true), ("<ret>n", 2, false)] {
        for key in parse_macro(keys)? {
            tx.send(Ok(FrontendEvent::Input(Event::Key(key))))?;
        }
        assert!(app.event_loop_until_idle(&mut input).await);
        let latest = latest.borrow();
        let frame = latest.as_ref().unwrap();
        let layout = frame
            .layout
            .as_ref()
            .expect("search should keep the document layout");
        let cursor = layout.cursor.expect("document cursor should be visible");
        assert_eq!(cursor.position.row, row);
        assert_eq!(layout.prompt_top.is_some(), searching);
        if searching {
            assert_eq!(frame.cursor.unwrap().row, 34);
        } else {
            assert_eq!(frame.cursor, Some(cursor.position));
        }
    }

    assert!(app.close().await.is_empty());
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn pending_goto_keys_keep_the_document_cursor_in_the_layout() -> anyhow::Result<()> {
    let file = tempfile::Builder::new().suffix(".txt").tempfile()?;
    std::fs::write(file.path(), "    a long line for testing goto commands\n")?;
    let mut args = Args::default();
    args.files
        .insert(file.path().into(), vec![Position::new(1, 0)]);

    let latest = RefCell::new(None);
    let mut config = test_config();
    config.editor.file_watcher.enable = false;
    config.editor.auto_info = true;
    let frontend = FrameFrontend::new(Rect::new(0, 0, 80, 30), None, &config, |frame| {
        latest.replace(Some(frame));
    });
    let mut app = Application::with_frontend(
        args,
        config,
        test_syntax_loader(None),
        WorkspaceTrust::fully_trusted(),
        frontend,
        false,
    )?;
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let mut input = tokio_stream::wrappers::UnboundedReceiverStream::new(rx);

    let mut columns = Vec::new();
    for (keys, info_visible) in [("20l", false), ("g", true), ("s", false)] {
        for key in parse_macro(keys)? {
            tx.send(Ok(FrontendEvent::Input(Event::Key(key))))?;
        }
        assert!(app.event_loop_until_idle(&mut input).await);
        let latest = latest.borrow();
        let frame = latest.as_ref().expect("input should publish a frame");
        let layout = frame.layout.as_ref().expect("document layout during goto");
        assert_eq!(layout.info_visible, info_visible);
        let cursor = layout.cursor.expect("document cursor during goto");
        columns.push(cursor.position.col);
        if info_visible {
            assert_eq!(frame.cursor_kind, CursorKind::Hidden);
        }
    }
    assert_eq!(columns[0], columns[1]);
    assert!(columns[2] < columns[1]);

    assert!(app.close().await.is_empty());
    Ok(())
}
