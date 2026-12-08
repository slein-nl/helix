//! `hx-pane`: Helix for a window that draws it, such as hx-workspace.
//!
//! The editor runs here, as it does in `hx`, and keeps its own state; the
//! window paints the frames it publishes and sends back input. Frames go to
//! stdout and input comes from stdin, in `helix-pane-protocol`'s format.
//! The window sends the size first. When stdin closes the editor exits; an
//! input `Close` asks it to quit as closing a window would.

use std::{
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    io::{self, BufReader, BufWriter},
    sync::{Arc, Condvar, Mutex},
    thread,
};

use anyhow::{Context, Result};
use helix_core::Position;
use helix_pane_protocol as proto;
use helix_term::{
    application::Application,
    cli::{self, Command, Startup},
    frontend::{
        frame::{Frame, FrameFrontend, FrameLayout, FrameState},
        FrontendEvent,
    },
};
use helix_view::{
    graphics::{Color, CursorKind, Modifier, Rect, UnderlineStyle},
    input::{Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind},
};
use tokio::sync::mpsc;
use tokio_stream::wrappers::UnboundedReceiverStream;

fn main() -> Result<()> {
    let exit_code = match cli::prepare("hx-pane", true)? {
        Command::Exit(code) => code,
        Command::Start(startup) => run(startup)?,
    };
    std::process::exit(exit_code);
}

/// The latest frame not yet written: a slow reader skips frames rather
/// than queueing them.
type Pending = Arc<(Mutex<Option<Frame>>, Condvar)>;

fn run(startup: Box<Startup>) -> Result<i32> {
    let mut input = BufReader::new(io::stdin());
    let area = loop {
        match proto::read_input(&mut input).context("reading the window's first message")? {
            Some(proto::Input::Resize { width, height }) => {
                break Rect::new(0, 0, width.max(1), height.max(1))
            }
            Some(_) => continue,
            None => return Ok(0),
        }
    };

    let (tx, rx) = mpsc::unbounded_channel();
    thread::Builder::new()
        .name("pane-input".into())
        .spawn(move || loop {
            match proto::read_input(&mut input) {
                Ok(Some(message)) => {
                    if let Some(event) = event(message) {
                        if tx.send(Ok(event)).is_err() {
                            break;
                        }
                    }
                }
                // The window went away: nobody is left to ask about unsaved work.
                Ok(None) | Err(_) => {
                    let _ = tx.send(Ok(FrontendEvent::Exit));
                    break;
                }
            }
        })?;

    let pending: Pending = Arc::default();
    let writer = Arc::clone(&pending);
    thread::Builder::new()
        .name("pane-output".into())
        .spawn(move || {
            let mut out = BufWriter::new(io::stdout().lock());
            let mut styles = Styles::default();
            let mut font: Option<proto::Font> = None;
            let mut state: Option<proto::EditorState> = None;
            loop {
                let frame = {
                    let (slot, ready) = &*writer;
                    let mut slot = slot.lock().unwrap();
                    loop {
                        if let Some(frame) = slot.take() {
                            break frame;
                        }
                        slot = ready.wait(slot).unwrap();
                    }
                };
                // The `[gui]` font, before the first frame and when it changes.
                let wanted = proto::Font {
                    family: frame.gui.font_family.clone(),
                    size: frame.gui.font_size,
                    features: frame
                        .gui
                        .font_features
                        .iter()
                        .map(|f| (f.tag, f.value))
                        .collect(),
                };
                if font.as_ref() != Some(&wanted) {
                    if proto::write_output(&mut out, &proto::Output::Font(wanted.clone())).is_err() {
                        break;
                    }
                    font = Some(wanted);
                }
                // The focused document and selections, when they change.
                if let Some(now) = frame.state.as_ref().map(editor_state) {
                    if state.as_ref() != Some(&now) {
                        if proto::write_output(&mut out, &proto::Output::State(now.clone())).is_err() {
                            break;
                        }
                        state = Some(now);
                    }
                }
                let frame = styles.encode(&frame);
                if proto::write_output(&mut out, &proto::Output::Frame(frame)).is_err() {
                    break;
                }
            }
        })?;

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
        let frontend = FrameFrontend::new(area, None, &config, move |frame| {
            let (slot, ready) = &*pending;
            *slot.lock().unwrap() = Some(frame);
            ready.notify_one();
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
        app.run(&mut UnboundedReceiverStream::new(rx)).await
    })
}

/// Builds each frame's style table; the map is reused between frames.
#[derive(Default)]
struct Styles {
    index: HashMap<proto::Style, u16>,
}

impl Styles {
    fn encode(&mut self, frame: &Frame) -> proto::Frame {
        self.index.clear();
        let mut table = Vec::new();
        let area = frame.buffer.area;
        let mut rows = Vec::with_capacity(area.height as usize);
        for y in area.top()..area.bottom() {
            let mut row = Vec::new();
            let mut x = area.left();
            while x < area.right() {
                let cell = &frame.buffer[(x, y)];
                let width = cell.width().clamp(1, (area.right() - x) as usize) as u8;
                let style = proto::Style {
                    fg: color(cell.fg),
                    bg: color(cell.bg),
                    underline_color: color(cell.underline_color),
                    modifier: cell.modifier.bits(),
                    underline: underline(cell.underline_style),
                };
                let index = *self.index.entry(style).or_insert_with(|| {
                    table.push(style);
                    (table.len() - 1) as u16
                });
                row.push(proto::Cell {
                    symbol: cell.symbol.to_string(),
                    width,
                    style: index,
                });
                x += u16::from(width);
            }
            rows.push(row);
        }
        proto::Frame {
            width: area.width,
            height: area.height,
            cursor: frame.cursor.map(|position| proto::Cursor {
                column: position.col as u16,
                row: position.row as u16,
                kind: cursor_kind(frame.cursor_kind),
            }),
            background: frame.background.map_or(proto::Color::Reset, color),
            // The frontend drops mouse input itself when the editor disables it.
            mouse: true,
            styles: table,
            rows,
            layout: frame
                .layout
                .as_ref()
                .filter(|layout| !layout.info_visible)
                .map(layout),
        }
    }
}

fn layout(layout: &FrameLayout) -> proto::Layout {
    proto::Layout {
        focused: id(&layout.focused),
        cursor: layout.cursor.map(|cursor| proto::LayoutCursor {
            column: cursor.position.col as u16,
            row: cursor.position.row as u16,
            kind: cursor_kind(cursor.kind),
            style: cursor.style.map(|style| proto::StylePatch {
                fg: style.fg.map(color),
                bg: style.bg.map(color),
                add_modifier: style.add_modifier.bits(),
                sub_modifier: style.sub_modifier.bits(),
            }),
        }),
        panes: layout
            .panes
            .iter()
            .map(|pane| proto::Pane {
                id: id(&pane.id),
                document: id(&pane.document),
                version: pane.version,
                area: proto::Area {
                    x: pane.area.x,
                    y: pane.area.y,
                    width: pane.area.width,
                    height: pane.area.height,
                },
                anchor: pane.offset.anchor as u64,
                vertical_offset: pane.offset.vertical_offset as u64,
                horizontal_offset: pane.offset.horizontal_offset as u64,
                anchor_line: pane.anchor_line as u64,
                rows: pane.rows.iter().map(|row| row.map(|a| a as u64)).collect(),
            })
            .collect(),
        prompt_top: layout.prompt_top,
    }
}

/// An id that stays the same for the same view or document in this process.
fn id(value: &impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

fn cursor_kind(kind: CursorKind) -> proto::CursorKind {
    match kind {
        CursorKind::Block => proto::CursorKind::Block,
        CursorKind::Bar => proto::CursorKind::Bar,
        CursorKind::Underline => proto::CursorKind::Underline,
        CursorKind::Hidden => proto::CursorKind::Hidden,
    }
}

/// Named colors as the terminal frontend sends them.
fn color(color: Color) -> proto::Color {
    use proto::Color::Indexed;
    match color {
        Color::Reset => proto::Color::Reset,
        Color::Black => Indexed(0),
        Color::Red => Indexed(1),
        Color::Green => Indexed(2),
        Color::Yellow => Indexed(3),
        Color::Blue => Indexed(4),
        Color::Magenta => Indexed(5),
        Color::Cyan => Indexed(6),
        Color::LightGray => Indexed(7),
        Color::Gray => Indexed(8),
        Color::LightRed => Indexed(9),
        Color::LightGreen => Indexed(10),
        Color::LightYellow => Indexed(11),
        Color::LightBlue => Indexed(12),
        Color::LightMagenta => Indexed(13),
        Color::LightCyan => Indexed(14),
        Color::White => Indexed(15),
        Color::Indexed(i) => Indexed(i),
        Color::Rgb(r, g, b) => proto::Color::Rgb(r, g, b),
    }
}

fn underline(style: UnderlineStyle) -> proto::Underline {
    match style {
        UnderlineStyle::Reset => proto::Underline::None,
        UnderlineStyle::Line => proto::Underline::Line,
        UnderlineStyle::Curl => proto::Underline::Curl,
        UnderlineStyle::Dotted => proto::Underline::Dotted,
        UnderlineStyle::Dashed => proto::Underline::Dashed,
        UnderlineStyle::DoubleLine => proto::Underline::Double,
    }
}

fn modifiers(bits: u8) -> KeyModifiers {
    let mut m = KeyModifiers::empty();
    m.set(KeyModifiers::SHIFT, bits & proto::modifiers::SHIFT != 0);
    m.set(KeyModifiers::CONTROL, bits & proto::modifiers::CONTROL != 0);
    m.set(KeyModifiers::ALT, bits & proto::modifiers::ALT != 0);
    m.set(KeyModifiers::SUPER, bits & proto::modifiers::SUPER != 0);
    m
}

fn button(b: proto::Button) -> MouseButton {
    match b {
        proto::Button::Left => MouseButton::Left,
        proto::Button::Right => MouseButton::Right,
        proto::Button::Middle => MouseButton::Middle,
    }
}

fn editor_state(state: &FrameState) -> proto::EditorState {
    let pos = |p: &Position| proto::TextPos {
        line: p.row as u32,
        column: p.col as u32,
    };
    proto::EditorState {
        cwd: state.cwd.to_string_lossy().into_owned(),
        path: state
            .path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned()),
        modified: state.modified,
        selections: state
            .selections
            .iter()
            .map(|(start, end)| proto::TextRange {
                start: pos(start),
                end: pos(end),
            })
            .collect(),
        primary: state.primary as u32,
        text: state.text.clone(),
    }
}

fn event(input: proto::Input) -> Option<FrontendEvent> {
    let event = match input {
        proto::Input::Key(key) => Event::Key(KeyEvent {
            code: match key.code {
                proto::KeyCode::Char(c) => KeyCode::Char(c),
                proto::KeyCode::F(n) => KeyCode::F(n),
                proto::KeyCode::Backspace => KeyCode::Backspace,
                proto::KeyCode::Enter => KeyCode::Enter,
                proto::KeyCode::Left => KeyCode::Left,
                proto::KeyCode::Right => KeyCode::Right,
                proto::KeyCode::Up => KeyCode::Up,
                proto::KeyCode::Down => KeyCode::Down,
                proto::KeyCode::Home => KeyCode::Home,
                proto::KeyCode::End => KeyCode::End,
                proto::KeyCode::PageUp => KeyCode::PageUp,
                proto::KeyCode::PageDown => KeyCode::PageDown,
                proto::KeyCode::Tab => KeyCode::Tab,
                proto::KeyCode::Delete => KeyCode::Delete,
                proto::KeyCode::Insert => KeyCode::Insert,
                proto::KeyCode::Esc => KeyCode::Esc,
            },
            modifiers: modifiers(key.modifiers),
        }),
        proto::Input::Mouse(mouse) => Event::Mouse(MouseEvent {
            kind: match mouse.kind {
                proto::MouseKind::Down(b) => MouseEventKind::Down(button(b)),
                proto::MouseKind::Up(b) => MouseEventKind::Up(button(b)),
                proto::MouseKind::Drag(b) => MouseEventKind::Drag(button(b)),
                proto::MouseKind::Moved => MouseEventKind::Moved,
                proto::MouseKind::ScrollUp => MouseEventKind::ScrollUp,
                proto::MouseKind::ScrollDown => MouseEventKind::ScrollDown,
                proto::MouseKind::ScrollLeft => MouseEventKind::ScrollLeft,
                proto::MouseKind::ScrollRight => MouseEventKind::ScrollRight,
            },
            column: mouse.column,
            row: mouse.row,
            modifiers: modifiers(mouse.modifiers),
        }),
        proto::Input::Resize { width, height } => Event::Resize(width.max(1), height.max(1)),
        proto::Input::Paste(text) => Event::Paste(text),
        proto::Input::Focus(true) => Event::FocusGained,
        proto::Input::Focus(false) => Event::FocusLost,
        proto::Input::Close => return Some(FrontendEvent::CloseRequested),
        proto::Input::Open { path, selection } => {
            let at = |p: proto::TextPos| Position::new(p.line as usize, p.column as usize);
            return Some(FrontendEvent::Open {
                path: path.into(),
                start: at(selection.start),
                end: at(selection.end),
            });
        }
    };
    Some(FrontendEvent::Input(event))
}

#[allow(dead_code)]
fn _modifier_bits_match() {
    // The protocol reuses Helix's modifier bits.
    const _: () = assert!(Modifier::BOLD.bits() == proto::modifier::BOLD);
    const _: () = assert!(Modifier::CROSSED_OUT.bits() == proto::modifier::CROSSED_OUT);
}
