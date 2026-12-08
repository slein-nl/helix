use std::{io, path::PathBuf, sync::Arc};

use helix_core::{coords_at_pos, graphemes::next_grapheme_boundary, Position};
use helix_view::{
    clipboard::ClipboardProvider,
    graphics::{Color, CursorKind, Rect, Style},
    input::Event,
    theme,
    view::ViewPosition,
    DocumentId, Editor, ViewId,
};
use tui::buffer::Buffer;

use super::{Frontend, FrontendEvent};
use crate::config::{Config, GuiConfig};

/// A complete screen that can be presented independently of preceding frames.
pub struct Frame {
    pub buffer: Buffer,
    pub cursor: Option<Position>,
    pub cursor_kind: CursorKind,
    pub background: Option<Color>,
    pub layout: Option<FrameLayout>,
    pub gui: Arc<GuiConfig>,
    /// The focused document and its selections when the frame was drawn.
    pub state: Option<FrameState>,
}

/// The most of the primary selection's text a [`FrameState`] keeps, in bytes.
pub const MAX_STATE_TEXT: usize = 64 << 10;

/// What the editor has in front of the user, for a window that tells others
/// (such as an agent) what is being looked at.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FrameState {
    pub cwd: PathBuf,
    /// The focused document's file; `None` for a scratch buffer.
    pub path: Option<PathBuf>,
    pub modified: bool,
    /// Each selection's start and end (exclusive), in lines and characters.
    /// A cursor, Helix's selection of one grapheme, has `start == end`.
    pub selections: Vec<(Position, Position)>,
    pub primary: usize,
    /// The primary selection's text, empty for a cursor, cut to
    /// [`MAX_STATE_TEXT`] bytes.
    pub text: String,
}

impl FrameState {
    pub fn of(editor: &Editor) -> Self {
        let view = editor.tree.get(editor.tree.focus);
        let Some(doc) = editor.document(view.doc) else {
            return Self::default();
        };
        let text = doc.text().slice(..);
        let selection = doc.selection(view.id);
        let is_cursor = |range: &helix_core::Range| {
            range.to() <= next_grapheme_boundary(text, range.from())
        };
        let selections = selection
            .iter()
            .map(|range| {
                if is_cursor(range) {
                    let at = coords_at_pos(text, range.cursor(text));
                    (at, at)
                } else {
                    (coords_at_pos(text, range.from()), coords_at_pos(text, range.to()))
                }
            })
            .collect();
        let primary = selection.primary();
        let mut selected = String::new();
        if !is_cursor(&primary) {
            for chunk in text.slice(primary.from()..primary.to()).chunks() {
                let room = MAX_STATE_TEXT - selected.len();
                if chunk.len() > room {
                    let mut end = room;
                    while !chunk.is_char_boundary(end) {
                        end -= 1;
                    }
                    selected.push_str(&chunk[..end]);
                    break;
                }
                selected.push_str(chunk);
            }
        }
        Self {
            cwd: helix_stdx::env::current_working_dir(),
            path: doc.path().map(|p| p.to_path_buf()),
            modified: doc.is_modified(),
            selections,
            primary: selection.primary_index(),
            text: selected,
        }
    }
}

#[derive(Clone, Copy)]
pub struct FrameCursor {
    pub position: Position,
    pub kind: CursorKind,
    pub style: Option<Style>,
}

/// Information about the editor panes, captured during composition.
pub struct FrameLayout {
    pub focused: ViewId,
    pub cursor: Option<FrameCursor>,
    pub panes: Vec<FramePane>,
    /// First screen row covered by the search prompt and its completions.
    pub prompt_top: Option<u16>,
    /// A key hint or other info box is painted over the editor cells.
    pub info_visible: bool,
}

impl FrameLayout {
    pub fn visible_area(&self, area: Rect) -> Rect {
        self.prompt_top.map_or(area, |top| {
            area.clip_bottom(area.bottom().saturating_sub(top))
        })
    }
}

pub struct FramePane {
    pub id: ViewId,
    pub document: DocumentId,
    pub version: i32,
    /// Text and gutters, excluding the status line and split divider.
    pub area: Rect,
    pub offset: ViewPosition,
    pub anchor_line: usize,
    /// First document character rendered on each row. Virtual-only rows have no anchor.
    pub rows: Vec<Option<usize>>,
}

pub struct FrameFrontend<P> {
    buffer: Buffer,
    theme: Option<theme::Mode>,
    mouse: bool,
    gui: Arc<GuiConfig>,
    state: Option<FrameState>,
    publish: P,
}

impl<P: FnMut(Frame)> FrameFrontend<P> {
    pub fn new(area: Rect, theme: Option<theme::Mode>, config: &Config, publish: P) -> Self {
        Self {
            buffer: Buffer::empty(area),
            theme,
            mouse: config.editor.mouse,
            gui: Arc::new(config.gui.clone()),
            state: None,
            publish,
        }
    }
}

impl<P: FnMut(Frame)> Frontend for FrameFrontend<P> {
    type Input = FrontendEvent;

    fn handle_input(&mut self, input: Self::Input) -> io::Result<Option<FrontendEvent>> {
        if !self.mouse && matches!(input, FrontendEvent::Input(Event::Mouse(_))) {
            return Ok(None);
        }
        Ok(Some(input))
    }

    fn area(&self) -> Rect {
        self.buffer.area
    }

    fn resize(&mut self, area: Rect) -> io::Result<()> {
        self.buffer.resize(area);
        Ok(())
    }

    fn prepare_frame(&mut self, _clear: bool) -> io::Result<&mut Buffer> {
        self.buffer.reset();
        Ok(&mut self.buffer)
    }

    fn captures_layout(&self) -> bool {
        true
    }

    fn present(
        &mut self,
        cursor: Option<Position>,
        cursor_kind: CursorKind,
        background: Option<Color>,
        layout: Option<FrameLayout>,
    ) -> io::Result<()> {
        (self.publish)(Frame {
            buffer: self.buffer.clone(),
            cursor,
            cursor_kind,
            background,
            layout,
            gui: Arc::clone(&self.gui),
            state: self.state.take(),
        });
        Ok(())
    }

    fn capture_state(&mut self, editor: &Editor) {
        self.state = Some(FrameState::of(editor));
    }

    fn theme_mode(&self) -> Option<theme::Mode> {
        self.theme
    }

    fn prepare_config(&self, config: &mut helix_view::editor::Config) {
        // OSC 52 uses terminal I/O and cannot serve a standalone window.
        if matches!(config.clipboard_provider, ClipboardProvider::Termcode) {
            config.clipboard_provider = ClipboardProvider::None;
        }
    }

    fn reconfigure(&mut self, config: &Config) -> io::Result<()> {
        self.mouse = config.editor.mouse;
        if *self.gui != config.gui {
            self.gui = Arc::new(config.gui.clone());
        }
        Ok(())
    }
}
