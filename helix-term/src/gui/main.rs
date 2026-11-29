mod animation;
mod font;
mod input;
mod render;

use std::{
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{anyhow, Context, Result};
use helix_term::{
    application::Application,
    cli::{self, Command, Startup},
    frontend::{
        frame::{Frame, FrameFrontend},
        FrontendEvent,
    },
};
use helix_view::{
    graphics::Rect,
    input::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind},
    theme,
};
use tokio::sync::mpsc::{self, UnboundedSender};
use tokio_stream::wrappers::UnboundedReceiverStream;
use winit::{
    application::ApplicationHandler,
    dpi::{LogicalSize, PhysicalPosition, PhysicalSize},
    event::{ElementState, Ime, MouseScrollDelta, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy},
    raw_window_handle::{HasWindowHandle, RawWindowHandle},
    window::{Theme, Window, WindowId},
};

use render::Renderer;

enum WindowMessage {
    FrameReady,
    EditorStopped,
}

type LatestFrame = Arc<Mutex<Option<Frame>>>;

fn main() -> Result<()> {
    let exit_code = match cli::prepare("hx-gui", true)? {
        Command::Exit(code) => code,
        Command::Start(startup) => run(startup)?,
    };
    std::process::exit(exit_code);
}

fn run(startup: Box<Startup>) -> Result<i32> {
    let event_loop = EventLoop::with_user_event().build()?;
    let mut app = WindowApp {
        startup: Some(startup),
        proxy: event_loop.create_proxy(),
        latest: LatestFrame::default(),
        window: None,
        editor: None,
        input: None,
        error: None,
    };
    let result = event_loop.run_app(&mut app);
    // Wake the editor if the window loop exited on a platform or drawing error.
    drop(app.input.take());
    let editor_result = app
        .editor
        .take()
        .map(|editor| {
            editor
                .join()
                .map_err(|_| anyhow!("editor thread panicked"))?
        })
        .transpose();
    result?;
    if let Some(err) = app.error {
        return Err(err);
    }
    Ok(editor_result?.unwrap_or(0))
}

struct WindowApp {
    startup: Option<Box<Startup>>,
    proxy: EventLoopProxy<WindowMessage>,
    latest: LatestFrame,
    window: Option<DesktopWindow>,
    editor: Option<JoinHandle<Result<i32>>>,
    input: Option<UnboundedSender<std::io::Result<FrontendEvent>>>,
    error: Option<anyhow::Error>,
}

impl WindowApp {
    fn open(&mut self, event_loop: &ActiveEventLoop, startup: Box<Startup>) -> Result<()> {
        let attributes = Window::default_attributes()
            .with_title("Helix")
            .with_inner_size(LogicalSize::new(1000., 700.))
            .with_min_inner_size(LogicalSize::new(220., 120.));
        let window = Arc::new(event_loop.create_window(attributes)?);
        window.set_ime_allowed(true);
        let renderer = Renderer::new(&window, &startup.config.gui)
            .context("unable to start the window renderer")?;
        let area = renderer.grid.area(window.inner_size());
        let mode = window.theme().map(theme_mode);
        let compositor_paced = matches!(
            window.window_handle().map(|handle| handle.as_raw()),
            Ok(RawWindowHandle::Wayland(_))
        );

        let (tx, rx) = mpsc::unbounded_channel();
        let latest = self.latest.clone();
        let proxy = self.proxy.clone();
        self.editor = Some(thread::Builder::new().name("helix-editor".into()).spawn(
            move || {
                // Notify the window even if initialization fails or the editor unwinds.
                struct NotifyExit(EventLoopProxy<WindowMessage>);
                impl Drop for NotifyExit {
                    fn drop(&mut self) {
                        let _ = self.0.send_event(WindowMessage::EditorStopped);
                    }
                }
                let _notify = NotifyExit(proxy.clone());
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()?;
                runtime.block_on(async move {
                    let Startup {
                        args,
                        config,
                        lang_loader,
                        workspace_trust,
                    } = *startup;
                    let choose_directory = args.files.is_empty()
                        && args.working_directory.is_none()
                        && !args.load_tutor
                        && !args.diff;
                    let frontend = FrameFrontend::new(area, mode, &config, move |frame| {
                        let is_pending = latest.lock().unwrap().replace(frame).is_some();
                        if !is_pending {
                            let _ = proxy.send_event(WindowMessage::FrameReady);
                        }
                    });
                    let mut app = Application::with_frontend(
                        args,
                        config,
                        lang_loader,
                        workspace_trust,
                        frontend,
                        false,
                    )
                    .context("unable to start Helix")?;
                    if choose_directory {
                        app.show_startup_directory_picker();
                    }
                    app.run(&mut UnboundedReceiverStream::new(rx)).await
                })
            },
        )?);
        self.input = Some(tx);
        self.window = Some(DesktopWindow {
            window,
            renderer,
            area,
            frame: None,
            next_frame: None,
            compositor_paced,
            modifiers: KeyModifiers::empty(),
            pointer: None,
            drag: None,
            scroll_remainder: (0., 0.),
            zoom_scroll_remainder: 0.,
        });
        Ok(())
    }

    fn fail(&mut self, event_loop: &ActiveEventLoop, err: anyhow::Error) {
        self.error = Some(err);
        event_loop.exit();
    }
}

impl ApplicationHandler<WindowMessage> for WindowApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(startup) = self.startup.take() {
            if let Err(err) = self.open(event_loop, startup) {
                self.fail(event_loop, err);
            }
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: WindowMessage) {
        match event {
            WindowMessage::FrameReady => {
                let frame = self.latest.lock().unwrap().take();
                if let (Some(window), Some(tx), Some(frame)) =
                    (&mut self.window, &self.input, frame)
                {
                    if window
                        .renderer
                        .update_font(&frame.gui, window.window.scale_factor())
                    {
                        window.resize(window.window.inner_size(), |event| {
                            let _ = tx.send(Ok(FrontendEvent::Input(event)));
                        });
                    }
                    window.frame = Some(frame);
                    window.window.request_redraw();
                }
            }
            WindowMessage::EditorStopped => event_loop.exit(),
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let next = self.window.as_mut().and_then(|window| {
            let deadline = window.next_frame?;
            if Instant::now() >= deadline {
                window.next_frame = None;
                window.window.request_redraw();
                None
            } else {
                Some(deadline)
            }
        });
        event_loop.set_control_flow(next.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let (Some(window), Some(tx)) = (&mut self.window, &self.input) else {
            return;
        };
        if id != window.window.id() {
            return;
        }
        if let Err(err) = window.event(event, tx) {
            self.fail(event_loop, err);
        }
    }
}

struct DesktopWindow {
    window: Arc<Window>,
    renderer: Renderer,
    area: Rect,
    frame: Option<Frame>,
    next_frame: Option<Instant>,
    compositor_paced: bool,
    modifiers: KeyModifiers,
    pointer: Option<PhysicalPosition<f64>>,
    drag: Option<MouseButton>,
    scroll_remainder: (f64, f64),
    zoom_scroll_remainder: f64,
}

impl DesktopWindow {
    fn event(
        &mut self,
        event: WindowEvent,
        tx: &UnboundedSender<std::io::Result<FrontendEvent>>,
    ) -> Result<()> {
        let send = |event| {
            let _ = tx.send(Ok(event));
        };
        let send_input = |event| send(FrontendEvent::Input(event));

        match event {
            WindowEvent::CloseRequested => send(FrontendEvent::CloseRequested),
            WindowEvent::Destroyed => send(FrontendEvent::Exit),
            WindowEvent::RedrawRequested => {
                let started = Instant::now();
                let animating = self
                    .renderer
                    .draw(&self.window, self.frame.take(), self.drag.is_none())
                    .context("unable to draw editor window")?;
                self.next_frame = None;
                if animating {
                    if self.compositor_paced {
                        // Wayland paces redraw requests using the frame callback
                        // registered by the renderer before presentation.
                        self.window.request_redraw();
                    } else {
                        self.next_frame = Some(started + monitor_frame_interval(&self.window));
                    }
                }
            }
            WindowEvent::Resized(size) => self.resize(size, send_input),
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                self.renderer.rescale(scale_factor);
                self.resize(self.window.inner_size(), send_input);
            }
            WindowEvent::Focused(focused) => {
                if !focused {
                    self.renderer.stop_motion();
                    self.window.request_redraw();
                    self.drag = None;
                    self.modifiers = KeyModifiers::empty();
                    self.zoom_scroll_remainder = 0.;
                }
                send_input(if focused {
                    Event::FocusGained
                } else {
                    Event::FocusLost
                });
            }
            WindowEvent::ThemeChanged(theme) => {
                send(FrontendEvent::ThemeChanged(theme_mode(theme)));
                self.window.request_redraw();
            }
            WindowEvent::ModifiersChanged(mods) => {
                let modifiers = input::modifiers(mods.state());
                if modifiers != self.modifiers {
                    self.zoom_scroll_remainder = 0.;
                }
                self.modifiers = modifiers;
            }
            WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } => {
                if let Some(steps) = input::zoom_key(&event, self.modifiers) {
                    self.zoom(steps, send_input);
                } else if let Some(event) = input::key(event, self.modifiers) {
                    send(event);
                }
            }
            WindowEvent::Ime(Ime::Commit(text)) if !text.is_empty() => {
                send_input(Event::Paste(text))
            }
            WindowEvent::CursorMoved { position, .. } => {
                let old_cell = self.pointer.replace(position).map(|pos| self.cell(pos));
                if Some(self.cell(position)) != old_cell {
                    let kind = self
                        .drag
                        .map_or(MouseEventKind::Moved, MouseEventKind::Drag);
                    self.mouse(kind, send_input);
                }
            }
            WindowEvent::CursorLeft { .. } if self.drag.is_none() => self.pointer = None,
            WindowEvent::MouseInput { state, button, .. } => {
                if let Some(button) = input::button(button) {
                    let kind = match state {
                        ElementState::Pressed => {
                            self.renderer.stop_motion();
                            self.window.request_redraw();
                            self.drag = Some(button);
                            MouseEventKind::Down(button)
                        }
                        ElementState::Released => {
                            if self.drag == Some(button) {
                                self.drag = None;
                            }
                            MouseEventKind::Up(button)
                        }
                    };
                    self.mouse(kind, send_input);
                }
            }
            WindowEvent::MouseWheel { delta, .. } if self.modifiers == KeyModifiers::CONTROL => {
                let delta = match delta {
                    MouseScrollDelta::LineDelta(_, y) => f64::from(y),
                    // Trackpad zoom should have the same sensitivity at every font size.
                    MouseScrollDelta::PixelDelta(pos) => pos.y / (40. * self.window.scale_factor()),
                };
                let amount = delta + self.zoom_scroll_remainder;
                self.zoom_scroll_remainder = amount.fract();
                self.zoom(amount.clamp(-32., 32.) as i32, send_input);
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let (x, y) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (f64::from(x), f64::from(y)),
                    MouseScrollDelta::PixelDelta(pos) => (
                        pos.x / f64::from(self.renderer.grid.cell_width),
                        pos.y / f64::from(self.renderer.grid.cell_height),
                    ),
                };
                let x = x + self.scroll_remainder.0;
                let y = y + self.scroll_remainder.1;
                self.scroll_remainder = (x.fract(), y.fract());
                let horizontal =
                    input::scroll(x, MouseEventKind::ScrollLeft, MouseEventKind::ScrollRight);
                let vertical =
                    input::scroll(y, MouseEventKind::ScrollUp, MouseEventKind::ScrollDown);
                for kind in horizontal.chain(vertical) {
                    self.mouse(kind, send_input);
                }
            }
            _ => (),
        }
        Ok(())
    }

    fn zoom(&mut self, steps: i32, send: impl Fn(Event)) {
        if self.renderer.zoom(steps, self.window.scale_factor()) {
            self.resize(self.window.inner_size(), send);
        }
    }

    fn resize(&mut self, size: PhysicalSize<u32>, send: impl Fn(Event)) {
        let area = self.renderer.grid.area(size);
        if area != self.area {
            self.area = area;
            send(Event::Resize(area.width, area.height));
        }
        self.window.request_redraw();
    }

    fn cell(&self, position: PhysicalPosition<f64>) -> (u16, u16) {
        self.renderer.grid.cell(position, self.window.inner_size())
    }

    fn mouse(&self, kind: MouseEventKind, send: impl Fn(Event)) {
        if let Some(position) = self.pointer {
            let (column, row) = self.cell(position);
            send(Event::Mouse(MouseEvent {
                kind,
                column,
                row,
                modifiers: self.modifiers,
            }));
        }
    }
}

fn monitor_frame_interval(window: &Window) -> Duration {
    let millihertz = window
        .current_monitor()
        .and_then(|monitor| monitor.refresh_rate_millihertz())
        .filter(|&rate| rate != 0)
        .unwrap_or(60_000);
    Duration::from_nanos(1_000_000_000_000 / u64::from(millihertz))
}

fn theme_mode(theme: Theme) -> theme::Mode {
    match theme {
        Theme::Light => theme::Mode::Light,
        Theme::Dark => theme::Mode::Dark,
    }
}
