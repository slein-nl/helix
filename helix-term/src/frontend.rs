use std::io;

use helix_core::Position;
use helix_view::{
    editor::Config,
    graphics::{Color, CursorKind, Rect},
    input::Event,
    theme,
};
use tui::buffer::Buffer;

pub mod frame;
pub mod terminal;

pub enum FrontendEvent {
    Input(Event),
    ThemeChanged(theme::Mode),
    Redraw,
    ReloadConfig,
    PasteClipboard,
    CloseRequested,
    /// Open a file in the focused view and select a range of it: start and
    /// end (exclusive) in lines and characters, the same for a cursor.
    Open {
        path: std::path::PathBuf,
        start: Position,
        end: Position,
    },
    Exit,
}

/// The display and input endpoints used by the shared editor loop.
pub trait Frontend {
    type Input;

    fn handle_input(&mut self, input: Self::Input) -> io::Result<Option<FrontendEvent>>;
    fn area(&self) -> Rect;
    fn resize(&mut self, area: Rect) -> io::Result<()>;
    fn prepare_frame(&mut self, clear: bool) -> io::Result<&mut Buffer>;
    fn present(
        &mut self,
        position: Option<Position>,
        kind: CursorKind,
        background: Option<Color>,
        layout: Option<frame::FrameLayout>,
    ) -> io::Result<()>;

    fn captures_layout(&self) -> bool {
        false
    }

    /// Called before each `present`, for a frontend that reports the focused
    /// document and selections along with its frames.
    fn capture_state(&mut self, _editor: &helix_view::Editor) {}

    fn supports_true_color(&self) -> bool {
        true
    }

    fn theme_mode(&self) -> Option<theme::Mode> {
        None
    }

    fn prepare_config(&self, _config: &mut Config) {}

    fn reconfigure(&mut self, _config: &crate::config::Config) -> io::Result<()> {
        Ok(())
    }

    fn set_background_color(&mut self, _color: Option<Color>) -> io::Result<()> {
        Ok(())
    }
}
