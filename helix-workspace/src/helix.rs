//! Helix panes: an `hx-pane` process whose frames this window paints.
//!
//! The editor runs in its own process and sends whole frames, with the
//! layout of its views (see `helix-pane-protocol`). [`HelixPane`] paints
//! them with GPUI and animates between them as `hx-gui` does: a view that
//! scrolled slides by pixels, the rows that left it drawn from the previous
//! frame, and the primary cursor glides to its new cell. Input goes back as
//! editor key, mouse and paste events.

use std::{
    collections::BTreeMap,
    rc::Rc,
    io::{BufReader, BufWriter, Read as _},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

use gpui_cn::terminal::{
    ExitStatus, TerminalAppearance, TerminalColors, TerminalEvent, TerminalStatus, frame::Rgb,
};
use gpui_kit::{prelude::*, *};
use helix_pane_protocol as proto;

/// What to start.
pub struct HelixLaunch {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    pub title: String,
}

enum FromEditor {
    Frame(proto::Frame),
    Font(proto::Font),
    State(proto::EditorState),
    Exited(Option<i32>, String),
}

/// Keys the window binds for itself that Helix needs: the window root
/// binds Tab and Shift+Tab to move focus between elements, and Ctrl+C to
/// copy. Unbound in the pane's own context, they reach Helix as keys.
pub fn init(cx: &mut App) {
    let pane = Some("HelixPane");
    cx.bind_keys([
        KeyBinding::new("tab", NoAction, pane),
        KeyBinding::new("shift-tab", NoAction, pane),
        KeyBinding::new("ctrl-c", NoAction, pane),
    ]);
}

pub struct HelixPane {
    focus: FocusHandle,
    input: mpsc::Sender<proto::Input>,
    /// `None` when the editor could not start.
    child: Option<Arc<Mutex<Child>>>,
    closed: bool,
    status: TerminalStatus,
    title: SharedString,
    /// The frame on screen, and the one before it for rows a scroll moves out.
    frame: Option<proto::Frame>,
    animation: Animation,
    look: Look,
    /// The window's appearance, which the editor's `[gui]` font refines.
    appearance: TerminalAppearance,
    /// The grid last sent to the editor.
    grid: (u16, u16),
    /// Where the grid was painted, for placing the mouse.
    origin: Point<Pixels>,
    held: Option<proto::Button>,
    scroll: (f32, f32),
    /// The editor's focused document and selections, as last reported.
    state: Option<proto::EditorState>,
    _frames: Task<()>,
    _focus: [Subscription; 2],
}

#[derive(Clone)]
struct Look {
    font: Font,
    font_size: Pixels,
    cell: Size<Pixels>,
    padding: Pixels,
    colors: TerminalColors,
}

impl Look {
    fn new(
        appearance: TerminalAppearance,
        colors: TerminalColors,
        features: FontFeatures,
        window: &mut Window,
        cx: &App,
    ) -> Self {
        let (cell, padding) = appearance.measure(window, cx);
        let mut font = gpui_kit::font(
            appearance
                .font_family()
                .cloned()
                .unwrap_or_else(|| "Cascadia Mono".into()),
        );
        font.weight = appearance.font_weight();
        font.features = features;
        Self {
            font,
            cell,
            padding,
            colors,
            font_size: appearance.font_size().unwrap_or(px(14.)),
        }
    }
}

impl EventEmitter<TerminalEvent> for HelixPane {}

/// The editor's focused document or its selections changed (see
/// [`HelixPane::state`]).
pub struct EditorChanged;

impl EventEmitter<EditorChanged> for HelixPane {}

impl Focusable for HelixPane {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl HelixPane {
    pub fn new(
        launch: HelixLaunch,
        appearance: &TerminalAppearance,
        colors: TerminalColors,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let look = Look::new(appearance.clone(), colors, FontFeatures::disable_ligatures(), window, cx);

        let (input, frames, child, status) = match start(&launch) {
            Ok((input, frames, child)) => (input, Some(frames), Some(child), TerminalStatus::Starting),
            Err(e) => {
                let (tx, _) = mpsc::channel();
                (tx, None, None, TerminalStatus::Failed(e))
            }
        };
        let _frames = cx.spawn_in(window, async move |this, cx| {
            let Some(frames) = frames else { return };
            while let Ok(first) = frames.recv().await {
                // Several frames may be waiting: only the newest is drawn,
                // but every font change and the exit are kept.
                let mut batch = vec![first];
                while let Ok(next) = frames.try_recv() {
                    if matches!(next, FromEditor::Frame(_))
                        && matches!(batch.last(), Some(FromEditor::Frame(_)))
                    {
                        batch.pop();
                    }
                    batch.push(next);
                }
                let applied = this.update_in(cx, |this, window, cx| {
                    for message in batch {
                        this.receive(message, window, cx);
                    }
                });
                if applied.is_err() {
                    break;
                }
            }
        });
        let focus = cx.focus_handle();
        let _focus = [
            cx.on_focus_in(&focus, window, |this: &mut Self, _, cx| {
                let _ = this.input.send(proto::Input::Focus(true));
                cx.emit(TerminalEvent::Focused);
            }),
            cx.on_focus_out(&focus, window, |this: &mut Self, _, _, _| {
                let _ = this.input.send(proto::Input::Focus(false));
            }),
        ];
        Self {
            focus,
            input,
            child,
            closed: false,
            status,
            title: launch.title.into(),
            frame: None,
            animation: Animation::default(),
            look,
            appearance: appearance.clone(),
            grid: (0, 0),
            origin: Point::default(),
            held: None,
            scroll: (0., 0.),
            state: None,
            _frames,
            _focus,
        }
    }

    fn receive(&mut self, message: FromEditor, window: &mut Window, cx: &mut Context<Self>) {
        match message {
            FromEditor::Font(font) => self.apply_font(&font, window, cx),
            FromEditor::State(state) => {
                self.state = Some(state);
                cx.emit(EditorChanged);
                return;
            }
            FromEditor::Frame(frame) => {
                if matches!(self.status, TerminalStatus::Starting) {
                    self.status = TerminalStatus::Live;
                }
                let grid = Grid {
                    width: f32::from(self.look.cell.width),
                    height: f32::from(self.look.cell.height),
                };
                if let Some(previous) = self.frame.take() {
                    self.animation
                        .retarget(&Rc::new(previous), &frame, grid, Instant::now());
                }
                self.frame = Some(frame);
            }
            FromEditor::Exited(code, errors) => {
                if code != Some(0) || self.frame.is_none() {
                    self.frame = Some(message_frame(&errors, code));
                    self.animation = Animation::default();
                }
                self.status = TerminalStatus::Exited(ExitStatus::new(code, None::<String>));
                cx.emit(TerminalEvent::Exited(ExitStatus::new(code, None::<String>)));
            }
        }
        cx.notify();
    }

    /// Use the editor's `[gui]` font over the window's, and measure the
    /// cells again; the next paint sends the editor its new grid.
    fn apply_font(&mut self, font: &proto::Font, window: &mut Window, cx: &mut Context<Self>) {
        let mut appearance = self.appearance.clone();
        if let Some(family) = font.family.as_deref().map(str::trim).filter(|f| !f.is_empty()) {
            appearance = crate::resolve_grid_font(appearance.with_font_family(family.to_owned()));
        }
        if let Some(points) = font.size {
            appearance = appearance.with_font_size(px(points * 96. / 72.));
        }
        // Ligatures off unless the config turns them on: they would pull
        // glyphs off their cells.
        let mut features: Vec<(String, u32)> = vec![("calt".into(), 0)];
        for (tag, value) in &font.features {
            let tag = String::from_utf8_lossy(tag).into_owned();
            features.retain(|(t, _)| *t != tag);
            features.push((tag, *value));
        }
        self.look = Look::new(appearance, self.look.colors.clone(), FontFeatures(Arc::new(features)), window, cx);
        self.animation.stop();
        cx.notify();
    }

    pub fn title(&self) -> &SharedString {
        &self.title
    }

    pub fn status(&self) -> &TerminalStatus {
        &self.status
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    pub fn focus_handle(&self) -> &FocusHandle {
        &self.focus
    }

    /// Ask the editor to quit as closing a window would, and make sure it ends.
    pub fn close(&mut self) {
        if std::mem::replace(&mut self.closed, true) {
            return;
        }
        let _ = self.input.send(proto::Input::Close);
        let Some(child) = self.child.clone() else {
            return;
        };
        thread::spawn(move || {
            for _ in 0..100 {
                if !matches!(child.lock().unwrap().try_wait(), Ok(None)) {
                    return;
                }
                thread::sleep(Duration::from_millis(20));
            }
            let _ = child.lock().unwrap().kill();
        });
    }

    /// Text from a script (`hxw send-text`): one character is a key, a
    /// control character the key that types it, longer text a paste.
    pub fn send_text(&mut self, text: String) {
        let mut chars = text.chars();
        let message = match (chars.next(), chars.next()) {
            (Some(c), None) => proto::Input::Key(match c {
                '\r' | '\n' => plain(proto::KeyCode::Enter),
                '\x1b' => plain(proto::KeyCode::Esc),
                '\t' => plain(proto::KeyCode::Tab),
                '\x08' | '\x7f' => plain(proto::KeyCode::Backspace),
                c if (c as u32) < 0x20 => proto::Key {
                    code: proto::KeyCode::Char((b'a' + c as u8 - 1) as char),
                    modifiers: proto::modifiers::CONTROL,
                },
                c => plain(proto::KeyCode::Char(c)),
            }),
            (Some(_), Some(_)) => proto::Input::Paste(text),
            _ => return,
        };
        let _ = self.input.send(message);
    }

    /// The editor's focused document and selections, once it has said.
    pub fn state(&self) -> Option<&proto::EditorState> {
        self.state.as_ref()
    }

    /// Open `path` in the editor's focused view with `selection` selected.
    pub fn open(&self, path: String, selection: proto::TextRange) {
        let _ = self.input.send(proto::Input::Open { path, selection });
    }

    /// The screen as text, one line per row.
    pub fn text(&self) -> String {
        let Some(frame) = &self.frame else {
            return String::new();
        };
        frame
            .rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|c| if c.symbol.is_empty() { " " } else { c.symbol.as_str() })
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    // ---------- input ----------

    fn key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let k = &event.keystroke;
        let m = &k.modifiers;
        if m.control && m.shift && !m.alt && k.key.eq_ignore_ascii_case("v") {
            if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                let _ = self.input.send(proto::Input::Paste(text));
            }
            cx.stop_propagation();
            return;
        }
        if let Some(key) = key(&k.key, k.key_char.as_deref(), m) {
            let _ = self.input.send(proto::Input::Key(key));
            cx.stop_propagation();
        }
    }

    fn cell_at(&self, position: Point<Pixels>) -> (u16, u16) {
        let x = f32::from(position.x - self.origin.x).max(0.);
        let y = f32::from(position.y - self.origin.y).max(0.);
        (
            (x / f32::from(self.look.cell.width)) as u16,
            (y / f32::from(self.look.cell.height)) as u16,
        )
    }

    fn mouse(&mut self, kind: proto::MouseKind, position: Point<Pixels>, modifiers: &Modifiers) {
        let (column, row) = self.cell_at(position);
        let _ = self.input.send(proto::Input::Mouse(proto::Mouse {
            kind,
            column,
            row,
            modifiers: modifier_bits(modifiers),
        }));
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(button) = button(event.button) else {
            return;
        };
        self.focus.focus(window, cx);
        self.animation.stop();
        self.held = Some(button);
        self.mouse(proto::MouseKind::Down(button), event.position, &event.modifiers);
    }

    fn mouse_up(&mut self, event: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        let Some(button) = button(event.button) else {
            return;
        };
        if self.held == Some(button) {
            self.held = None;
        }
        self.mouse(proto::MouseKind::Up(button), event.position, &event.modifiers);
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, _: &mut Context<Self>) {
        let Some(button) = self.held else {
            return;
        };
        if event.pressed_button.is_none() {
            self.held = None;
            return;
        }
        self.mouse(proto::MouseKind::Drag(button), event.position, &event.modifiers);
    }

    fn scroll_wheel(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let (x, y) = match event.delta {
            ScrollDelta::Lines(lines) => (lines.x, lines.y),
            ScrollDelta::Pixels(pixels) => (
                f32::from(pixels.x) / f32::from(self.look.cell.width),
                f32::from(pixels.y) / f32::from(self.look.cell.height),
            ),
        };
        let x = x + self.scroll.0;
        let y = y + self.scroll.1;
        self.scroll = (x.fract(), y.fract());
        // A fling can report a huge delta; cap what one event queues.
        let steps = |n: f32| (n.abs() as usize).min(32);
        for _ in 0..steps(y) {
            let kind = if y > 0. { proto::MouseKind::ScrollUp } else { proto::MouseKind::ScrollDown };
            self.mouse(kind, event.position, &event.modifiers);
        }
        for _ in 0..steps(x) {
            let kind = if x > 0. { proto::MouseKind::ScrollLeft } else { proto::MouseKind::ScrollRight };
            self.mouse(kind, event.position, &event.modifiers);
        }
        cx.stop_propagation();
    }

    // ---------- painting ----------

    fn paint(&mut self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
        let look = self.look.clone();
        let origin = bounds.origin + point(look.padding, look.padding);
        self.origin = origin;
        let columns = (f32::from(bounds.size.width - look.padding * 2.) / f32::from(look.cell.width))
            .floor()
            .max(1.) as u16;
        let rows = (f32::from(bounds.size.height - look.padding * 2.) / f32::from(look.cell.height))
            .floor()
            .max(1.) as u16;
        if (columns, rows) != self.grid {
            self.grid = (columns, rows);
            let _ = self.input.send(proto::Input::Resize {
                width: columns,
                height: rows,
            });
        }

        let Some(frame) = self.frame.take() else {
            window.paint_quad(fill(bounds, hsla(look.colors.background())));
            return;
        };
        self.paint_frame(&frame, bounds, origin, &look, window, cx);
        self.frame = Some(frame);
    }

    fn paint_frame(
        &mut self,
        frame: &proto::Frame,
        bounds: Bounds<Pixels>,
        origin: Point<Pixels>,
        look: &Look,
        window: &mut Window,
        cx: &mut App,
    ) {
        let palette = Palette::new(&look.colors, frame.background);
        window.paint_quad(fill(bounds, palette.background));

        let now = Instant::now();
        self.animation.tick(now);
        let painter = Painter {
            look,
            palette: &palette,
            origin,
        };
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            for y in 0..frame.rows.len() as u16 {
                painter.row(frame, y, 0..frame.width, painter.row_top(y), window, cx);
            }
            // Views that are scrolling: their rows slide, and the rows that
            // left them come from the frames before, each where it was when
            // it was replaced. Oldest first and the current frame last, every
            // row over its own background, so a newer frame covers an older
            // one wherever both reach: what shows is what was shown, moved.
            for motion in &self.animation.scrolls {
                let area = painter.area_bounds(motion.area);
                window.paint_quad(fill(area, palette.background));
                window.with_content_mask(Some(ContentMask { bounds: area }), |window| {
                    let columns = motion.area.x..motion.area.x + motion.area.width;
                    let layers = motion
                        .history
                        .iter()
                        .map(|(frame, travel)| (frame.as_ref(), *travel))
                        .chain(std::iter::once((frame, 0.)));
                    for (layer, travel) in layers {
                        for y in motion.area.y..motion.area.y + motion.area.height {
                            let top = painter.row_top(y) + px(motion.offset - travel);
                            let band = Bounds::new(
                                point(area.origin.x, top),
                                size(area.size.width, look.cell.height),
                            );
                            if band.bottom() <= area.top() || band.top() >= area.bottom() {
                                continue;
                            }
                            window.paint_quad(fill(band, palette.background));
                            painter.row(layer, y, columns.clone(), top, window, cx);
                        }
                    }
                });
            }
        });

        // The compositor cursor: the prompt's, or the only one when the
        // editor sent no layout. While searching, the document cursor
        // still moves separately below.
        if let Some(cursor) = frame.cursor
            && frame.layout.as_ref().is_none_or(|l| l.prompt_top.is_some())
            && cursor.kind != proto::CursorKind::Hidden
        {
            let at = point(
                f32::from(look.cell.width) * f32::from(cursor.column),
                f32::from(look.cell.height) * f32::from(cursor.row),
            );
            painter.cursor(frame, cursor.column, cursor.row, cursor.kind, None, at, false, window, cx);
        }
        let grid = Grid {
            width: f32::from(look.cell.width),
            height: f32::from(look.cell.height),
        };
        if let Some(layout) = &frame.layout
            && let Some(cursor) = layout.cursor
            && let Some(pane) = layout.panes.iter().find(|p| p.id == layout.focused)
            && let Some(at) = self.animation.cursor(frame, grid, now)
        {
            let clip = painter.area_bounds(layout.visible_area(pane.area));
            let moving = self.animation.cursor_is_moving();
            window.with_content_mask(Some(ContentMask { bounds: clip }), |window| {
                painter.cursor(
                    frame,
                    cursor.column,
                    cursor.row,
                    cursor.kind,
                    cursor.style,
                    point(at.0, at.1),
                    moving,
                    window,
                    cx,
                );
            });
        }
        if self.animation.is_active() {
            window.request_animation_frame();
        }
    }
}

impl Render for HelixPane {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        div()
            .id("helix")
            .key_context("HelixPane")
            .track_focus(&self.focus)
            .size_full()
            .on_key_down(cx.listener(Self::key_down))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::mouse_down))
            .on_mouse_down(MouseButton::Middle, cx.listener(Self::mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::mouse_up))
            .on_mouse_up(MouseButton::Right, cx.listener(Self::mouse_up))
            .on_mouse_up(MouseButton::Middle, cx.listener(Self::mouse_up))
            .on_mouse_move(cx.listener(Self::mouse_move))
            .on_scroll(cx.listener(Self::scroll_wheel))
            .child(
                canvas(
                    |_, _, _| (),
                    move |bounds, (), window, cx| {
                        this.update(cx, |this, cx| this.paint(bounds, window, cx));
                    },
                )
                .size_full(),
            )
    }
}

// ---------- the editor process ----------

type Started = (
    mpsc::Sender<proto::Input>,
    async_channel::Receiver<FromEditor>,
    Arc<Mutex<Child>>,
);

fn start(launch: &HelixLaunch) -> Result<Started, String> {
    let mut command = Command::new(&launch.program);
    command
        .args(&launch.args)
        .current_dir(&launch.cwd)
        .envs(&launch.env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command
        .spawn()
        .map_err(|e| format!("{}: {e}", launch.program.display()))?;
    let stdin = child.stdin.take().expect("piped");
    let stdout = child.stdout.take().expect("piped");
    let mut stderr = child.stderr.take().expect("piped");
    let child = Arc::new(Mutex::new(child));

    let (input, queued) = mpsc::channel::<proto::Input>();
    thread::Builder::new()
        .name("helix-input".into())
        .spawn(move || {
            let mut out = BufWriter::new(stdin);
            for message in queued {
                if proto::write_input(&mut out, &message).is_err() {
                    break;
                }
            }
        })
        .map_err(|e| e.to_string())?;

    let errors = Arc::new(Mutex::new(String::new()));
    let collected = Arc::clone(&errors);
    thread::Builder::new()
        .name("helix-stderr".into())
        .spawn(move || {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text);
            *collected.lock().unwrap() = text;
        })
        .map_err(|e| e.to_string())?;

    let (frames, received) = async_channel::unbounded();
    let waited = Arc::clone(&child);
    thread::Builder::new()
        .name("helix-frames".into())
        .spawn(move || {
            let mut reader = BufReader::new(stdout);
            while let Ok(Some(output)) = proto::read_output(&mut reader) {
                let message = match output {
                    proto::Output::Frame(frame) => FromEditor::Frame(frame),
                    proto::Output::Font(font) => FromEditor::Font(font),
                    proto::Output::State(state) => FromEditor::State(state),
                };
                if frames.send_blocking(message).is_err() {
                    return;
                }
            }
            let code = loop {
                match waited.lock().unwrap().try_wait() {
                    Ok(Some(status)) => break status.code(),
                    Ok(None) => {}
                    Err(_) => break None,
                }
                thread::sleep(Duration::from_millis(20));
            };
            // Let the stderr reader finish.
            thread::sleep(Duration::from_millis(50));
            let text = errors.lock().unwrap().clone();
            let _ = frames.send_blocking(FromEditor::Exited(code, text));
        })
        .map_err(|e| e.to_string())?;
    Ok((input, received, child))
}

/// A frame showing why the editor stopped.
fn message_frame(errors: &str, code: Option<i32>) -> proto::Frame {
    let mut lines: Vec<&str> = errors.lines().collect();
    let fallback = match code {
        Some(code) => format!("hx-pane exited with code {code}"),
        None => "hx-pane ended".to_owned(),
    };
    if lines.is_empty() {
        lines.push(&fallback);
    }
    let rows: Vec<Vec<proto::Cell>> = lines
        .iter()
        .map(|line| {
            line.chars()
                .map(|c| proto::Cell {
                    symbol: c.to_string(),
                    width: 1,
                    style: 0,
                })
                .collect()
        })
        .collect();
    proto::Frame {
        width: rows.iter().map(Vec::len).max().unwrap_or(0) as u16,
        height: rows.len() as u16,
        styles: vec![proto::Style::default()],
        rows,
        ..proto::Frame::default()
    }
}

// ---------- keys ----------

fn plain(code: proto::KeyCode) -> proto::Key {
    proto::Key { code, modifiers: 0 }
}

fn modifier_bits(m: &Modifiers) -> u8 {
    let mut bits = 0;
    if m.shift {
        bits |= proto::modifiers::SHIFT;
    }
    if m.control {
        bits |= proto::modifiers::CONTROL;
    }
    if m.alt {
        bits |= proto::modifiers::ALT;
    }
    if m.platform {
        bits |= proto::modifiers::SUPER;
    }
    bits
}

fn button(b: MouseButton) -> Option<proto::Button> {
    Some(match b {
        MouseButton::Left => proto::Button::Left,
        MouseButton::Right => proto::Button::Right,
        MouseButton::Middle => proto::Button::Middle,
        _ => return None,
    })
}

/// A GPUI key as Helix sees it. Characters arrive as typed (`R` for
/// Shift+R), which is how Helix's own terminal frontend reports them.
pub fn key(name: &str, text: Option<&str>, m: &Modifiers) -> Option<proto::Key> {
    let mut modifiers = modifier_bits(m);
    let code = match name {
        "enter" => proto::KeyCode::Enter,
        "escape" => proto::KeyCode::Esc,
        "backspace" => proto::KeyCode::Backspace,
        "tab" => proto::KeyCode::Tab,
        "space" => proto::KeyCode::Char(' '),
        "up" => proto::KeyCode::Up,
        "down" => proto::KeyCode::Down,
        "left" => proto::KeyCode::Left,
        "right" => proto::KeyCode::Right,
        "home" => proto::KeyCode::Home,
        "end" => proto::KeyCode::End,
        "pageup" => proto::KeyCode::PageUp,
        "pagedown" => proto::KeyCode::PageDown,
        "delete" => proto::KeyCode::Delete,
        "insert" => proto::KeyCode::Insert,
        name if name.len() > 1
            && name.starts_with('f')
            && let Ok(n @ 1..=24) = name[1..].parse::<u8>() =>
        {
            proto::KeyCode::F(n)
        }
        name => {
            let typed = text
                .filter(|t| t.chars().count() == 1)
                .and_then(|t| t.chars().next())
                .filter(|c| !c.is_control());
            // Ctrl+Alt with text is AltGr on Windows: the character itself.
            if m.control && m.alt && !m.platform && typed.is_some() {
                modifiers = 0;
            }
            let plain = !m.control && !m.alt && !m.platform;
            let c = match typed {
                Some(c) if plain || modifiers == 0 => c,
                _ => {
                    let mut chars = name.chars();
                    let c = chars.next()?;
                    if chars.next().is_some() {
                        // A modifier alone, or a key Helix has no name for.
                        return None;
                    }
                    if m.shift { c.to_uppercase().next().unwrap_or(c) } else { c }
                }
            };
            proto::KeyCode::Char(c)
        }
    };
    Some(proto::Key { code, modifiers })
}

// ---------- colors and painting ----------

fn hsla(Rgb(r, g, b): Rgb) -> Hsla {
    rgb((u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b)).into()
}

struct Palette {
    foreground: Hsla,
    background: Hsla,
    entries: Vec<Hsla>,
}

impl Palette {
    fn new(colors: &TerminalColors, background: proto::Color) -> Self {
        let entries: Vec<Hsla> = colors.palette().iter().map(|c| hsla(*c)).collect();
        let mut palette = Self {
            foreground: hsla(colors.foreground()),
            background: hsla(colors.background()),
            entries,
        };
        if background != proto::Color::Reset {
            palette.background = palette.color(background, palette.background);
        }
        palette
    }

    fn color(&self, color: proto::Color, default: Hsla) -> Hsla {
        match color {
            proto::Color::Reset => default,
            proto::Color::Indexed(i) => self.entries.get(i as usize).copied().unwrap_or(default),
            proto::Color::Rgb(r, g, b) => hsla(Rgb(r, g, b)),
        }
    }

    /// A cell's foreground and background after reverse, dim and hidden.
    fn cell(&self, style: &proto::Style) -> (Hsla, Hsla) {
        use proto::modifier as m;
        let mut fg = self.color(style.fg, self.foreground);
        let mut bg = self.color(style.bg, self.background);
        if style.modifier & m::REVERSED != 0 {
            std::mem::swap(&mut fg, &mut bg);
        }
        if style.modifier & m::DIM != 0 {
            fg.a *= 0.5;
        }
        if style.modifier & m::HIDDEN != 0 {
            fg = bg;
        }
        (fg, bg)
    }
}

struct Painter<'a> {
    look: &'a Look,
    palette: &'a Palette,
    origin: Point<Pixels>,
}

// Keep glyph offsets inside each grapheme, even across font fallback runs.
fn align_glyphs(runs: &mut [ShapedRun], columns: &[u16], width: u16, cell_width: Pixels) {
    let mut anchors = vec![None; usize::from(width)];
    for glyph in runs.iter_mut().flat_map(|run| &mut run.glyphs) {
        let Some(&column) = columns.get(glyph.index) else {
            continue;
        };
        let anchor = *anchors[usize::from(column)].get_or_insert(glyph.position.x);
        glyph.position.x = cell_width * f32::from(column) + (glyph.position.x - anchor);
    }
}

impl Painter<'_> {
    fn row_top(&self, row: u16) -> Pixels {
        self.origin.y + self.look.cell.height * f32::from(row)
    }

    fn column_left(&self, column: u16) -> Pixels {
        self.origin.x + self.look.cell.width * f32::from(column)
    }

    fn area_bounds(&self, area: proto::Area) -> Bounds<Pixels> {
        Bounds::new(
            point(self.column_left(area.x), self.row_top(area.y)),
            size(
                self.look.cell.width * f32::from(area.width),
                self.look.cell.height * f32::from(area.height),
            ),
        )
    }

    fn style(&self, frame: &proto::Frame, index: u16) -> proto::Style {
        frame.styles.get(index as usize).copied().unwrap_or_default()
    }

    /// Paint `row`'s cells in `columns` with the row's top at `top`.
    fn row(
        &self,
        frame: &proto::Frame,
        row: u16,
        columns: std::ops::Range<u16>,
        top: Pixels,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(cells) = frame.rows.get(row as usize) else {
            return;
        };
        let cell = self.look.cell;
        let mut column = 0u16;
        let mut index = 0;
        while index < cells.len() && column < columns.end {
            let style_index = cells[index].style;
            let start_column = column;
            let mut end = index;
            while end < cells.len() && cells[end].style == style_index {
                column += u16::from(cells[end].width.max(1));
                end += 1;
            }
            if column > columns.start {
                let style = self.style(frame, style_index);
                let (fg, bg) = self.palette.cell(&style);
                let span = Bounds::new(
                    point(self.column_left(start_column), top),
                    size(cell.width * f32::from(column - start_column), cell.height),
                );
                if bg != self.palette.background {
                    window.paint_quad(fill(span, bg));
                }
                let run = &cells[index..end];
                if run.iter().any(|c| !c.symbol.trim().is_empty())
                    || style.underline != proto::Underline::None
                    || style.modifier & proto::modifier::CROSSED_OUT != 0
                {
                    self.text(run, &style, fg, span.origin, window, cx);
                }
            }
            index = end;
        }
    }

    /// Join the light box-drawing strokes at cell edges, including any
    /// leading between rows. Glyph ink alone need not fill the cell.
    fn box_strokes(
        &self,
        symbol: &str,
        origin: Point<Pixels>,
        color: Hsla,
        window: &mut Window,
    ) -> bool {
        let bounds = Bounds::new(origin, self.look.cell);
        let Some(strokes) = gpui_cn::terminal::light_box_strokes(symbol, bounds, window.scale_factor()) else {
            return false;
        };
        for stroke in strokes {
            window.paint_quad(fill(stroke, color));
        }
        true
    }

    fn text(
        &self,
        cells: &[proto::Cell],
        style: &proto::Style,
        color: Hsla,
        origin: Point<Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) {
        use proto::modifier as m;
        let mut font = self.look.font.clone();
        if style.modifier & m::BOLD != 0 {
            font.weight = FontWeight(font.weight.0.max(FontWeight::BOLD.0));
        }
        if style.modifier & m::ITALIC != 0 {
            font.style = FontStyle::Italic;
        }
        let decoration = self.palette.color(style.underline_color, color);
        let underline = (style.underline != proto::Underline::None).then(|| UnderlineStyle {
            thickness: px(1.),
            color: Some(decoration),
            wavy: style.underline == proto::Underline::Curl,
        });
        let strikethrough = (style.modifier & m::CROSSED_OUT != 0).then(|| StrikethroughStyle {
            thickness: px(1.),
            color: Some(color),
        });
        // A shaped glyph identifies its source UTF-8 byte. Helix supplies
        // columns per grapheme, including empty cells and double-width cells.
        let mut text = String::new();
        let mut columns = Vec::new();
        let mut width = 0;
        for cell in cells {
            let at = point(origin.x + self.look.cell.width * f32::from(width), origin.y);
            if cell.symbol.is_empty() || self.box_strokes(&cell.symbol, at, color, window) {
                text.push(' ');
            } else {
                text.push_str(&cell.symbol);
            }
            columns.resize(text.len(), width);
            width += u16::from(cell.width.max(1));
        }
        if underline.is_none() && strikethrough.is_none() && text.trim().is_empty() {
            return;
        }
        let run = TextRun {
            len: text.len(),
            font,
            color,
            background_color: None,
            underline,
            strikethrough,
        };
        let mut line =
            window
                .text_system()
                .shape_line(text.into(), self.look.font_size, &[run], None);
        let mut runs = line.runs.clone();
        align_glyphs(&mut runs, &columns, width, self.look.cell.width);
        *line = Arc::new(LineLayout {
            font_size: line.font_size,
            width: self.look.cell.width * f32::from(width),
            ascent: line.ascent,
            descent: line.descent,
            runs,
            len: line.len(),
        });
        let _ = line.paint(
            origin,
            self.look.cell.height,
            TextAlign::Left,
            None,
            window,
            cx,
        );
    }

    /// A cursor at `at` (relative to the grid), over the cell at
    /// `column`, `row`. A moving block cursor is drawn see-through.
    #[allow(clippy::too_many_arguments)]
    fn cursor(
        &self,
        frame: &proto::Frame,
        column: u16,
        row: u16,
        kind: proto::CursorKind,
        style: Option<proto::StylePatch>,
        at: Point<f32>,
        moving: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        if kind == proto::CursorKind::Hidden {
            return;
        }
        let cell = self.look.cell;
        let origin = point(self.origin.x + px(at.x), self.origin.y + px(at.y));
        // The cell under the cursor, for its colors and glyph.
        let cursor_cell = frame
            .rows
            .get(row as usize)
            .and_then(|cells| {
                let mut x = 0;
                cells.iter().find_map(|c| {
                    let found = (x == column).then_some(c);
                    x += u16::from(c.width.max(1));
                    found
                })
            });
        let cell_style = cursor_cell.map(|c| self.style(frame, c.style)).unwrap_or_default();
        let width = cursor_cell.map_or(1, |c| c.width.max(1));
        let (fg, bg) = self.palette.cell(&cell_style);
        match kind {
            proto::CursorKind::Bar => window.paint_quad(fill(
                Bounds::new(origin, size((cell.width / 5.).max(px(1.)), cell.height)),
                fg,
            )),
            proto::CursorKind::Underline => window.paint_quad(fill(
                Bounds::new(
                    point(origin.x, origin.y + cell.height - px(2.)),
                    size(cell.width, px(2.)),
                ),
                fg,
            )),
            proto::CursorKind::Block => {
                let mut styled = cell_style;
                let (cursor_fg, cursor_bg) = match style {
                    Some(patch) => {
                        if let Some(c) = patch.fg {
                            styled.fg = c;
                        }
                        if let Some(c) = patch.bg {
                            styled.bg = c;
                        }
                        styled.modifier = (styled.modifier | patch.add_modifier) & !patch.sub_modifier;
                        let (cfg, cbg) = self.palette.cell(&styled);
                        if cbg == bg { (bg, fg) } else { (cfg, cbg) }
                    }
                    None => (bg, fg),
                };
                let bounds = Bounds::new(origin, size(cell.width * f32::from(width), cell.height));
                if moving {
                    window.paint_quad(fill(bounds, cursor_bg.opacity(0.75)));
                } else {
                    window.paint_quad(fill(bounds, cursor_bg));
                    if let Some(cell) = cursor_cell.filter(|c| !c.symbol.trim().is_empty()) {
                        self.text(std::slice::from_ref(cell), &styled, cursor_fg, origin, window, cx);
                    }
                }
            }
            proto::CursorKind::Hidden => {}
        }
    }
}

// ---------- animation, after hx-gui's ----------

const SCROLL_TIME: Duration = Duration::from_millis(112);
const CURSOR_TIME: Duration = Duration::from_millis(62);

#[derive(Clone, Copy)]
struct Grid {
    width: f32,
    height: f32,
}

struct CursorMotion {
    from: (f32, f32),
    started: Instant,
}

struct ScrollMotion {
    pane: u64,
    area: proto::Area,
    /// Pixels, positive when the view moved down the document.
    travel: f32,
    offset: f32,
    started: Instant,
    /// Earlier frames whose rows are still sliding out, oldest first, each
    /// with how far the view has moved since it: drawn `offset - travel`
    /// from its rows' places.
    history: Vec<(Rc<proto::Frame>, f32)>,
}

#[derive(Default)]
struct Animation {
    scrolls: Vec<ScrollMotion>,
    cursor: Option<CursorMotion>,
    last_cursor: Option<(f32, f32)>,
}

impl Animation {
    fn stop(&mut self) {
        *self = Self::default();
    }

    /// Start motions from `from` to `to`. Returns whether a new scroll began,
    /// so the caller keeps `from` for the rows that leave.
    fn retarget(&mut self, from: &Rc<proto::Frame>, to: &proto::Frame, grid: Grid, now: Instant) -> bool {
        let (Some(old), Some(new)) = (&from.layout, &to.layout) else {
            self.stop();
            return false;
        };

        let mut keep: Vec<(u64, proto::Area, f32)> = new
            .panes
            .iter()
            .filter_map(|pane| {
                let previous = old.panes.iter().find(|p| p.id == pane.id)?;
                let area = new.visible_area(pane.area);
                if area.height == 0 || area != old.visible_area(previous.area) {
                    return None;
                }
                let delta = scroll_delta(previous, pane)? as f32 * grid.height;
                Some((pane.id, area, delta))
            })
            .collect();

        let new_scroll = keep.iter().any(|(_, _, delta)| *delta != 0.);
        if new_scroll {
            let existing = std::mem::take(&mut self.scrolls);
            for (pane, area, delta) in keep.drain(..) {
                let previous = existing.iter().find(|m| m.pane == pane);
                let remaining = previous.map_or(0., |m| m.offset);
                let height = f32::from(area.height) * grid.height;
                let travel = (remaining + delta).clamp(-height, height);
                // `from` was shown `remaining` from its place, and the frames
                // before it as the previous motion drew them: all of them have
                // now moved `delta` further.
                let mut history: Vec<(Rc<proto::Frame>, f32)> = previous
                    .map(|m| m.history.iter().map(|(f, t)| (f.clone(), t + delta)).collect())
                    .unwrap_or_default();
                history.push((from.clone(), delta));
                // Keep only frames that can still show: some offset between
                // `travel` and 0 brings them within the view.
                history.retain(|(_, t)| {
                    let (near, far) = (travel - t, -t);
                    !((near >= height && far >= height) || (near <= -height && far <= -height))
                });
                if travel != 0. {
                    self.scrolls.push(ScrollMotion {
                        pane,
                        area,
                        travel,
                        offset: travel,
                        started: now,
                        history,
                    });
                }
            }
        } else {
            self.scrolls.retain(|m| keep.iter().any(|(pane, _, _)| *pane == m.pane));
        }

        let same_pane = old.focused == new.focused
            && old
                .panes
                .iter()
                .find(|p| p.id == old.focused)
                .zip(new.panes.iter().find(|p| p.id == new.focused))
                .is_some_and(|(a, b)| a.area == b.area && a.document == b.document);
        let cursors = old.cursor.zip(new.cursor).filter(|(old, new)| {
            same_pane && old.kind == new.kind && new.kind != proto::CursorKind::Hidden
        });
        let Some((old, new)) = cursors else {
            self.cursor = None;
            self.last_cursor = None;
            return new_scroll;
        };
        if (old.column, old.row) != (new.column, new.row) || new_scroll {
            self.cursor = self.last_cursor.and_then(|last| {
                let mut target = target(to, grid)?;
                let offset = self.scroll_offset(to);
                target.1 += offset;
                (last.0 != target.0 || (last.1 - target.1).abs() > 0.5).then_some(CursorMotion {
                    from: (last.0, last.1 - offset),
                    started: now,
                })
            });
        }
        new_scroll
    }

    fn tick(&mut self, now: Instant) {
        self.scrolls.retain_mut(|m| {
            m.offset = (m.travel * remaining(now, m.started, SCROLL_TIME)).round();
            m.offset != 0.
        });
        if self
            .cursor
            .as_ref()
            .is_some_and(|m| now.duration_since(m.started) >= CURSOR_TIME)
        {
            self.cursor = None;
        }
    }

    /// Where to draw the layout cursor now, relative to the grid.
    fn cursor(&mut self, frame: &proto::Frame, grid: Grid, now: Instant) -> Option<(f32, f32)> {
        let mut at = target(frame, grid)?;
        if let Some(m) = &self.cursor {
            let fraction = remaining(now, m.started, CURSOR_TIME);
            at.0 += (m.from.0 - at.0) * fraction;
            at.1 += (m.from.1 - at.1) * fraction;
        }
        at.1 += self.scroll_offset(frame);
        self.last_cursor = Some(at);
        Some(at)
    }

    fn is_active(&self) -> bool {
        self.cursor.is_some() || !self.scrolls.is_empty()
    }

    fn cursor_is_moving(&self) -> bool {
        self.cursor.is_some()
    }

    fn scroll_offset(&self, frame: &proto::Frame) -> f32 {
        frame
            .layout
            .as_ref()
            .and_then(|l| self.scrolls.iter().find(|m| m.pane == l.focused))
            .map_or(0., |m| m.offset)
    }
}

fn target(frame: &proto::Frame, grid: Grid) -> Option<(f32, f32)> {
    let cursor = frame.layout.as_ref()?.cursor?;
    Some((
        f32::from(cursor.column) * grid.width,
        f32::from(cursor.row) * grid.height,
    ))
}

/// Eased fraction of a motion still to go: 1 at the start, 0 at the end.
fn remaining(now: Instant, started: Instant, duration: Duration) -> f32 {
    let progress = (now.duration_since(started).as_secs_f32() / duration.as_secs_f32()).min(1.);
    (1. - progress).powi(3)
}

/// Rows the view moved down the document between two frames, if a slide
/// shows it truthfully. A positive delta means the view advanced.
fn scroll_delta(old: &proto::Pane, new: &proto::Pane) -> Option<i32> {
    if old.document != new.document
        || old.version != new.version
        || old.area != new.area
        || old.horizontal_offset != new.horizontal_offset
    {
        return None;
    }
    if (old.anchor, old.vertical_offset) == (new.anchor, new.vertical_offset) {
        return (old.rows == new.rows).then_some(0);
    }

    // Real document rows have increasing anchors, even when wrapped. Matching
    // them avoids guessing from line numbers or identical-looking text.
    let mut old_rows = old
        .rows
        .iter()
        .enumerate()
        .filter_map(|(row, anchor)| anchor.map(|anchor| (anchor, row)))
        .peekable();
    let mut delta = None;
    for (row, anchor) in new
        .rows
        .iter()
        .enumerate()
        .filter_map(|(row, anchor)| anchor.map(|anchor| (row, anchor)))
    {
        while old_rows.peek().is_some_and(|&(previous, _)| previous < anchor) {
            old_rows.next();
        }
        if let Some(&(_, old_row)) = old_rows.peek().filter(|&&(previous, _)| previous == anchor) {
            let shift = old_row as i32 - row as i32;
            if delta.replace(shift).is_some_and(|prior| shift != prior) {
                return None;
            }
        }
    }
    if delta.is_some() {
        return delta;
    }

    // A page can have no rows in common: slide a whole view for nearby
    // pages, jump for distant ones.
    if old.rows.iter().all(Option::is_none) || new.rows.iter().all(Option::is_none) {
        return None;
    }
    let height = i32::from(new.area.height);
    if old.anchor_line.abs_diff(new.anchor_line) > u64::from(new.area.height) * 2 {
        return None;
    }
    let previous = (old.anchor, old.vertical_offset);
    let current = (new.anchor, new.vertical_offset);
    Some(if current > previous { height } else { -height })
}

#[cfg(test)]
mod tests {
    // The glob import of gpui_kit brings GPUI's own `test` attribute.
    use core::prelude::v1::test;

    use super::*;

    #[test]
    fn glyphs_follow_editor_cells_across_font_runs() {
        let glyph = |index, x| ShapedGlyph {
            id: GlyphId(1),
            position: point(px(x), px(0.)),
            index,
            is_emoji: false,
        };
        // One narrow letter, a base with a combining mark, a wide CJK cell, then a border.
        let columns = [0, 1, 1, 1, 2, 2, 2, 4];
        let mut runs = [
            ShapedRun {
                font_id: FontId(0),
                glyphs: vec![glyph(0, 0.), glyph(1, 3.)],
            },
            ShapedRun {
                font_id: FontId(1),
                glyphs: vec![glyph(2, 4.), glyph(4, 9.), glyph(7, 23.)],
            },
        ];
        align_glyphs(&mut runs, &columns, 5, px(10.));
        let positions: Vec<_> = runs
            .iter()
            .flat_map(|run| &run.glyphs)
            .map(|g| f32::from(g.position.x))
            .collect();
        assert_eq!(positions, [0., 10., 11., 20., 40.]);
    }

    fn press(name: &str, text: Option<&str>, shift: bool, control: bool, alt: bool) -> Option<proto::Key> {
        let m = Modifiers {
            shift,
            control,
            alt,
            ..Modifiers::default()
        };
        key(name, text, &m)
    }

    #[test]
    fn keys_reach_helix_as_typed() {
        let char_key = |c, m| proto::Key {
            code: proto::KeyCode::Char(c),
            modifiers: m,
        };
        assert_eq!(press("a", Some("a"), false, false, false), Some(char_key('a', 0)));
        assert_eq!(
            press("a", Some("A"), true, false, false),
            Some(char_key('A', proto::modifiers::SHIFT))
        );
        assert_eq!(
            press("r", None, true, true, false),
            Some(char_key('R', proto::modifiers::CONTROL | proto::modifiers::SHIFT))
        );
        assert_eq!(press("space", Some(" "), false, false, false), Some(char_key(' ', 0)));
        assert_eq!(
            press("f5", None, false, false, false).map(|k| k.code),
            Some(proto::KeyCode::F(5))
        );
        // AltGr+8 on a Danish layout types [.
        assert_eq!(press("8", Some("["), false, true, true), Some(char_key('[', 0)));
        assert_eq!(press("shift", None, true, false, false), None);
    }

    fn pane(anchor: u64, rows: Vec<Option<u64>>) -> proto::Pane {
        proto::Pane {
            id: 1,
            document: 1,
            area: proto::Area {
                x: 0,
                y: 0,
                width: 60,
                height: rows.len() as u16,
            },
            anchor,
            rows,
            ..proto::Pane::default()
        }
    }

    #[test]
    fn matches_wrapped_rows_across_virtual_lines() {
        let before = pane(1, vec![Some(1), Some(45), None, Some(93), Some(96)]);
        let after = pane(45, vec![Some(45), None, Some(93), Some(96), Some(135)]);
        assert_eq!(scroll_delta(&before, &after), Some(1));
        assert_eq!(scroll_delta(&after, &before), Some(-1));
    }

    #[test]
    fn scrolling_starts_a_motion_and_moves_the_cursor() {
        let frame = |anchor: u64, row: u16| proto::Frame {
            width: 60,
            height: 5,
            layout: Some(proto::Layout {
                focused: 1,
                cursor: Some(proto::LayoutCursor {
                    column: 0,
                    row,
                    kind: proto::CursorKind::Block,
                    style: None,
                }),
                panes: vec![pane(anchor, (0..5).map(|r| Some(anchor + r * 10)).collect())],
                prompt_top: None,
            }),
            ..proto::Frame::default()
        };
        let grid = Grid {
            width: 10.,
            height: 20.,
        };
        let now = Instant::now();
        let mut animation = Animation::default();
        let from = frame(0, 1);
        assert_eq!(animation.cursor(&from, grid, now), Some((0., 20.)));
        // One row further down the document, cursor two rows down.
        let to = frame(10, 3);
        let from = Rc::new(from);
        assert!(animation.retarget(&from, &to, grid, now));
        assert_eq!(animation.scrolls[0].travel, 20.);
        assert_eq!(animation.scrolls[0].history.len(), 1);
        assert_eq!(animation.scrolls[0].history[0].1, 20.);
        let halfway = animation.cursor(&to, grid, now + CURSOR_TIME / 2).unwrap();
        assert!(halfway.1 > 20. && halfway.1 < 80.);
        animation.tick(now + SCROLL_TIME);
        assert!(animation.scrolls.is_empty());
    }

    /// A wheel notch arriving mid-scroll keeps the frame it replaces where
    /// it was shown, and the one before that further along.
    #[test]
    fn chained_scrolls_keep_what_was_shown() {
        let pane = |anchor: u64| proto::Pane {
            id: 1,
            document: 1,
            version: 0,
            area: proto::Area { x: 0, y: 0, width: 10, height: 10 },
            anchor,
            vertical_offset: 0,
            horizontal_offset: 0,
            anchor_line: 0,
            rows: (0..10).map(|r| Some(anchor + r * 10)).collect(),
        };
        let frame = |anchor: u64| proto::Frame {
            layout: Some(proto::Layout {
                focused: 1,
                cursor: None,
                panes: vec![pane(anchor)],
                prompt_top: None,
            }),
            ..proto::Frame::default()
        };
        let grid = Grid { width: 10., height: 20. };
        let now = Instant::now();
        let mut animation = Animation::default();
        // Three rows down, then three more while that is a third done.
        let first = Rc::new(frame(0));
        assert!(animation.retarget(&first, &frame(30), grid, now));
        let later = now + SCROLL_TIME / 3;
        animation.tick(later);
        let remaining = animation.scrolls[0].offset;
        assert!(remaining > 0. && remaining < 60.);
        let second = Rc::new(frame(30));
        assert!(animation.retarget(&second, &frame(60), grid, later));
        let motion = &animation.scrolls[0];
        assert_eq!(motion.travel, remaining + 60.);
        // The second frame starts where it was shown (`remaining` from its
        // place); the first, 60 further.
        let starts: Vec<f32> = motion.history.iter().map(|(_, t)| motion.offset - t).collect();
        assert_eq!(starts, vec![remaining - 60., remaining]);
    }
}
