use std::{io, sync::Arc};

use helix_core::Position;
use helix_view::{
    clipboard::ClipboardProvider,
    graphics::{Color, CursorKind, Rect, Style},
    input::Event,
    theme,
    view::ViewPosition,
    DocumentId, ViewId,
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
    publish: P,
}

impl<P: FnMut(Frame)> FrameFrontend<P> {
    pub fn new(area: Rect, theme: Option<theme::Mode>, config: &Config, publish: P) -> Self {
        Self {
            buffer: Buffer::empty(area),
            theme,
            mouse: config.editor.mouse,
            gui: Arc::new(config.gui.clone()),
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
        });
        Ok(())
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
