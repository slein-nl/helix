use std::io::{self, IsTerminal};

#[cfg(all(not(windows), not(feature = "integration")))]
use anyhow::Context;
use anyhow::Result;
use futures_util::{Stream, StreamExt};
use helix_core::Position;
use helix_view::{
    editor::Config,
    graphics::{Color, CursorKind, Rect},
    theme,
};
use tui::{backend::Backend, buffer::Buffer, terminal::Terminal};

use super::{Frontend, FrontendEvent};

#[cfg(all(not(windows), not(feature = "integration")))]
use tui::backend::TerminaBackend as PlatformBackend;
#[cfg(all(windows, not(feature = "integration")))]
type PlatformBackend = tui::backend::CrosstermBackend<io::Stdout>;
#[cfg(feature = "integration")]
use tui::backend::TestBackend as PlatformBackend;

#[cfg(not(windows))]
use signal_hook::consts::signal;
#[cfg(not(windows))]
type RawEvent = termina::Event;
#[cfg(windows)]
type RawEvent = crossterm::event::Event;

pub enum TerminalInput {
    Event(FrontendEvent),
    #[cfg(not(windows))]
    Signal(i32),
}

pub struct TerminalFrontend(Terminal<PlatformBackend>);

impl TerminalFrontend {
    pub(crate) fn new(config: &Config) -> Result<Self> {
        #[cfg(all(not(windows), not(feature = "integration")))]
        let backend =
            PlatformBackend::new(config.into()).context("failed to create terminal backend")?;
        #[cfg(all(windows, not(feature = "integration")))]
        let backend = PlatformBackend::new(io::stdout(), config.into());

        #[cfg(feature = "integration")]
        let backend = {
            let _ = config;
            PlatformBackend::new(120, 150)
        };

        Ok(Self(Terminal::new(backend)?))
    }

    pub(crate) fn read_stdin() -> bool {
        !cfg!(feature = "integration") && !io::stdin().is_terminal()
    }

    pub(crate) fn claim(&mut self) -> io::Result<()> {
        self.0.claim()
    }

    pub(crate) fn restore(&mut self) -> io::Result<()> {
        self.0.backend_mut().show_cursor(CursorKind::Block).ok();
        self.0.restore()
    }

    #[cfg(not(windows))]
    fn handle_signal(&mut self, signal: i32) -> io::Result<Option<FrontendEvent>> {
        let event = match signal {
            signal::SIGTSTP => {
                self.restore()?;

                // Stop the process group so the user regains the terminal, even if Helix was
                // started by a process that is now waiting for it (such as git commit).
                // SAFETY: kill is called with a valid POSIX signal and process group selector.
                if unsafe { libc::kill(0, signal::SIGSTOP) } != 0 {
                    return Err(io::Error::last_os_error());
                }
                return Ok(None);
            }
            signal::SIGCONT => {
                // The terminal can take a short time to become available after resuming.
                for retries in 1..=10 {
                    match self.claim() {
                        Ok(()) => break,
                        Err(err) if retries == 10 => return Err(err),
                        Err(_) => continue,
                    }
                }
                self.0.clear()?;
                FrontendEvent::Redraw
            }
            signal::SIGUSR1 => FrontendEvent::ReloadConfig,
            signal::SIGTERM | signal::SIGINT => {
                self.restore()?;
                FrontendEvent::Exit
            }
            _ => unreachable!(),
        };
        Ok(Some(event))
    }

    #[cfg(all(not(feature = "integration"), not(windows)))]
    fn raw_events(&self) -> impl Stream<Item = io::Result<RawEvent>> + Unpin + use<> {
        use termina::{escape::csi, Terminal as _};
        let reader = self.0.backend().terminal().event_reader();
        termina::EventStream::new(reader, |event| {
            !event.is_escape()
                || matches!(
                    event,
                    RawEvent::Csi(csi::Csi::Mode(csi::Mode::ReportTheme(_)))
                )
        })
    }

    #[cfg(all(not(feature = "integration"), windows))]
    fn raw_events(&self) -> impl Stream<Item = io::Result<RawEvent>> + Unpin + use<> {
        crossterm::event::EventStream::new()
    }

    #[cfg(feature = "integration")]
    fn raw_events(&self) -> impl Stream<Item = io::Result<RawEvent>> + Unpin + use<> {
        futures_util::stream::pending()
    }

    pub(crate) fn events(
        &self,
    ) -> Result<impl Stream<Item = io::Result<TerminalInput>> + Unpin + use<>> {
        let events = self.raw_events().filter_map(|result| {
            std::future::ready(match result {
                Ok(event) => translate(event).map(|event| Ok(TerminalInput::Event(event))),
                Err(err) => Some(Err(err)),
            })
        });

        #[cfg(not(windows))]
        let events = {
            let signals = signal_hook_tokio::Signals::new([
                signal::SIGTSTP,
                signal::SIGCONT,
                signal::SIGUSR1,
                signal::SIGTERM,
                signal::SIGINT,
            ])?;
            futures_util::stream::select(
                signals.map(|signal| Ok(TerminalInput::Signal(signal))),
                events,
            )
        };

        Ok(events)
    }
}

fn translate(event: RawEvent) -> Option<FrontendEvent> {
    match event {
        #[cfg(not(windows))]
        RawEvent::Key(termina::event::KeyEvent {
            kind: termina::event::KeyEventKind::Release,
            ..
        }) => None,
        #[cfg(not(windows))]
        RawEvent::Csi(termina::escape::csi::Csi::Mode(
            termina::escape::csi::Mode::ReportTheme(mode),
        )) => Some(FrontendEvent::ThemeChanged(mode.into())),
        #[cfg(not(windows))]
        event if event.is_escape() => None,
        #[cfg(windows)]
        RawEvent::Key(crossterm::event::KeyEvent {
            kind: crossterm::event::KeyEventKind::Release,
            ..
        }) => None,
        event => Some(FrontendEvent::Input(event.into())),
    }
}

impl Frontend for TerminalFrontend {
    type Input = TerminalInput;

    fn handle_input(&mut self, input: Self::Input) -> io::Result<Option<FrontendEvent>> {
        match input {
            TerminalInput::Event(event) => Ok(Some(event)),
            #[cfg(not(windows))]
            TerminalInput::Signal(signal) => self.handle_signal(signal),
        }
    }

    fn area(&self) -> Rect {
        self.0.size()
    }

    fn resize(&mut self, area: Rect) -> io::Result<()> {
        self.0.resize(area)
    }

    fn prepare_frame(&mut self, clear: bool) -> io::Result<&mut Buffer> {
        if clear {
            self.0.clear()?;
        }
        self.0.autoresize()?;
        Ok(self.0.current_buffer_mut())
    }

    fn present(
        &mut self,
        position: Option<Position>,
        kind: CursorKind,
        _background: Option<Color>,
        _layout: Option<super::frame::FrameLayout>,
    ) -> io::Result<()> {
        self.0
            .draw(position.map(|pos| (pos.col as u16, pos.row as u16)), kind)
    }

    fn supports_true_color(&self) -> bool {
        self.0.backend().supports_true_color() || crate::true_color()
    }

    fn theme_mode(&self) -> Option<theme::Mode> {
        self.0.backend().get_theme_mode()
    }

    fn reconfigure(&mut self, config: &crate::config::Config) -> io::Result<()> {
        self.0.reconfigure((&config.editor).into())
    }

    fn set_background_color(&mut self, color: Option<Color>) -> io::Result<()> {
        self.0.backend_mut().set_background_color(color)
    }
}
