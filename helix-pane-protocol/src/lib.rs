//! What a Helix pane process (`hx-pane`) and the window drawing it exchange.
//!
//! The editor runs in its own process and owns its state; the window draws
//! its frames and sends it input. The pane writes [`Output`] messages to its
//! stdout and reads [`Input`] messages from its stdin. Each message is a
//! little-endian `u32` length, then a tag byte and the payload the length
//! covers. The first input is always a [`Input::Resize`], which gives the
//! editor its initial size.
//!
//! A frame is the whole screen: the window needs no earlier frame to draw
//! it. Styles are sent once per frame in a table that cells index, which
//! keeps a frame of a large screen to a few bytes per cell.

use std::io::{self, Read, Write};

/// The largest message either side accepts.
const MAX_MESSAGE: u32 = 64 << 20;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Color {
    /// The window's default foreground or background.
    #[default]
    Reset,
    /// A palette entry: 0 to 15 are the named terminal colors.
    Indexed(u8),
    Rgb(u8, u8, u8),
}

/// Modifier bits, the same as Helix's `Modifier`.
pub mod modifier {
    pub const BOLD: u16 = 1;
    pub const DIM: u16 = 1 << 1;
    pub const ITALIC: u16 = 1 << 2;
    pub const SLOW_BLINK: u16 = 1 << 4;
    pub const RAPID_BLINK: u16 = 1 << 5;
    pub const REVERSED: u16 = 1 << 6;
    pub const HIDDEN: u16 = 1 << 7;
    pub const CROSSED_OUT: u16 = 1 << 8;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Underline {
    #[default]
    None,
    Line,
    Curl,
    Dotted,
    Dashed,
    Double,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Style {
    pub fg: Color,
    pub bg: Color,
    pub underline_color: Color,
    pub modifier: u16,
    pub underline: Underline,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Cell {
    /// One grapheme cluster; empty draws as a space.
    pub symbol: String,
    /// Columns covered, at least 1.
    pub width: u8,
    /// An index into the frame's style table.
    pub style: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorKind {
    Block,
    Bar,
    Underline,
    Hidden,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cursor {
    pub column: u16,
    pub row: u16,
    pub kind: CursorKind,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Frame {
    pub width: u16,
    pub height: u16,
    pub cursor: Option<Cursor>,
    /// The theme's background, for the window around the grid.
    pub background: Color,
    /// Whether the editor wants mouse input.
    pub mouse: bool,
    pub styles: Vec<Style>,
    /// Each row's cells, left to right. A cell `width` columns wide covers
    /// the columns after it, which have no cell of their own.
    pub rows: Vec<Vec<Cell>>,
    /// Where the editor's views are and what they show, for animating
    /// scrolling and cursor motion. When present, the primary cursor is not
    /// in the cells: the window draws [`Layout::cursor`].
    pub layout: Option<Layout>,
}

/// A rectangle of cells.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Area {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

/// Changes a style makes to a cell's: unset colors keep the cell's.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StylePatch {
    pub fg: Option<Color>,
    pub bg: Option<Color>,
    pub add_modifier: u16,
    pub sub_modifier: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LayoutCursor {
    pub column: u16,
    pub row: u16,
    pub kind: CursorKind,
    pub style: Option<StylePatch>,
}

/// One editor view (split).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pane {
    /// Stable while the view exists.
    pub id: u64,
    pub document: u64,
    pub version: i32,
    /// Text and gutters, without the status line.
    pub area: Area,
    pub anchor: u64,
    pub vertical_offset: u64,
    pub horizontal_offset: u64,
    pub anchor_line: u64,
    /// The first document character on each row; `None` for virtual rows.
    pub rows: Vec<Option<u64>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Layout {
    pub focused: u64,
    pub cursor: Option<LayoutCursor>,
    pub panes: Vec<Pane>,
    /// The first row covered by a prompt and its completions.
    pub prompt_top: Option<u16>,
}

impl Layout {
    /// `area` less what a prompt covers.
    pub fn visible_area(&self, area: Area) -> Area {
        match self.prompt_top {
            Some(top) if top < area.y + area.height => Area {
                height: top.saturating_sub(area.y),
                ..area
            },
            _ => area,
        }
    }
}

/// The editor's `[gui]` font settings. Sent before the first frame and
/// whenever they change; unset fields leave the window's choice.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Font {
    pub family: Option<String>,
    /// Points.
    pub size: Option<f32>,
    /// OpenType features: a four-letter tag and its value.
    pub features: Vec<([u8; 4], u32)>,
}

/// A place in a document: a zero-based line, and a zero-based column in
/// characters (Unicode scalar values) from the start of that line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TextPos {
    pub line: u32,
    pub column: u32,
}

/// A stretch of a document, `end` exclusive. A bare cursor has `start ==
/// end`; Helix's one-character cursor selection is sent that way.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TextRange {
    pub start: TextPos,
    pub end: TextPos,
}

/// The most of the primary selection's text an [`EditorState`] carries.
pub const MAX_SELECTION_TEXT: usize = 64 << 10;

/// What the editor has in front of the user: its focused document and
/// selections. Sent before the frame that first shows it changed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EditorState {
    /// The editor's working directory.
    pub cwd: String,
    /// The focused document's path; `None` for a buffer with no file.
    pub path: Option<String>,
    /// The document has changes not yet written.
    pub modified: bool,
    pub selections: Vec<TextRange>,
    /// Index of the primary selection in `selections`.
    pub primary: u32,
    /// The primary selection's text: empty for a bare cursor, cut to
    /// [`MAX_SELECTION_TEXT`] bytes.
    pub text: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Output {
    Frame(Frame),
    Font(Font),
    State(EditorState),
}

/// Modifier bits for keys and the mouse.
pub mod modifiers {
    pub const SHIFT: u8 = 1;
    pub const CONTROL: u8 = 1 << 1;
    pub const ALT: u8 = 1 << 2;
    pub const SUPER: u8 = 1 << 3;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyCode {
    Char(char),
    F(u8),
    Backspace,
    Enter,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    PageUp,
    PageDown,
    Tab,
    Delete,
    Insert,
    Esc,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Key {
    pub code: KeyCode,
    pub modifiers: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Left,
    Right,
    Middle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseKind {
    Down(Button),
    Up(Button),
    Drag(Button),
    Moved,
    ScrollUp,
    ScrollDown,
    ScrollLeft,
    ScrollRight,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mouse {
    pub kind: MouseKind,
    pub column: u16,
    pub row: u16,
    pub modifiers: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Input {
    Key(Key),
    Mouse(Mouse),
    Resize { width: u16, height: u16 },
    Paste(String),
    Focus(bool),
    /// Quit as the window closing would.
    Close,
    /// Open `path` (absolute, or relative to the editor's working directory)
    /// in the focused view, select `selection` and bring it into view. The
    /// place left is kept on the jumplist.
    Open { path: String, selection: TextRange },
}

// ---------- encoding ----------

struct Enc(Vec<u8>);

impl Enc {
    fn new(tag: u8) -> Self {
        // Length placeholder, then the tag.
        Self(vec![0, 0, 0, 0, tag])
    }
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn str(&mut self, s: &str) {
        self.u32(s.len() as u32);
        self.0.extend_from_slice(s.as_bytes());
    }
    fn color(&mut self, c: Color) {
        match c {
            Color::Reset => self.u8(0),
            Color::Indexed(i) => {
                self.u8(1);
                self.u8(i);
            }
            Color::Rgb(r, g, b) => {
                self.u8(2);
                self.u8(r);
                self.u8(g);
                self.u8(b);
            }
        }
    }
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn opt_color(&mut self, c: Option<Color>) {
        match c {
            None => self.u8(3),
            Some(c) => self.color(c),
        }
    }
    fn pos(&mut self, p: TextPos) {
        self.u32(p.line);
        self.u32(p.column);
    }
    fn range(&mut self, r: TextRange) {
        self.pos(r.start);
        self.pos(r.end);
    }
    fn area(&mut self, a: Area) {
        self.u16(a.x);
        self.u16(a.y);
        self.u16(a.width);
        self.u16(a.height);
    }
    fn finish(mut self, w: &mut impl Write) -> io::Result<()> {
        let len = (self.0.len() - 4) as u32;
        self.0[..4].copy_from_slice(&len.to_le_bytes());
        w.write_all(&self.0)?;
        w.flush()
    }
}

struct Dec<'a>(&'a [u8]);

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("bad pane message: {what}"))
}

impl Dec<'_> {
    fn take(&mut self, n: usize) -> io::Result<&[u8]> {
        if self.0.len() < n {
            return Err(invalid("truncated"));
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }
    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> io::Result<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn str(&mut self) -> io::Result<String> {
        let len = self.u32()? as usize;
        String::from_utf8(self.take(len)?.to_vec()).map_err(|_| invalid("text is not UTF-8"))
    }
    fn color(&mut self) -> io::Result<Color> {
        self.opt_color()?.ok_or_else(|| invalid("color"))
    }
    fn opt_color(&mut self) -> io::Result<Option<Color>> {
        Ok(Some(match self.u8()? {
            0 => Color::Reset,
            1 => Color::Indexed(self.u8()?),
            2 => Color::Rgb(self.u8()?, self.u8()?, self.u8()?),
            3 => return Ok(None),
            _ => return Err(invalid("color")),
        }))
    }
    fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn pos(&mut self) -> io::Result<TextPos> {
        Ok(TextPos {
            line: self.u32()?,
            column: self.u32()?,
        })
    }
    fn range(&mut self) -> io::Result<TextRange> {
        Ok(TextRange {
            start: self.pos()?,
            end: self.pos()?,
        })
    }
    fn area(&mut self) -> io::Result<Area> {
        Ok(Area {
            x: self.u16()?,
            y: self.u16()?,
            width: self.u16()?,
            height: self.u16()?,
        })
    }
}

fn cursor_kind_code(kind: CursorKind) -> u8 {
    match kind {
        CursorKind::Block => 1,
        CursorKind::Bar => 2,
        CursorKind::Underline => 3,
        CursorKind::Hidden => 4,
    }
}

fn cursor_kind(code: u8) -> CursorKind {
    match code {
        1 => CursorKind::Block,
        2 => CursorKind::Bar,
        3 => CursorKind::Underline,
        _ => CursorKind::Hidden,
    }
}

/// One message's tag and payload, or `None` at the end of the stream.
fn read_message(r: &mut impl Read) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes(len);
    if len == 0 || len > MAX_MESSAGE {
        return Err(invalid("length"));
    }
    let mut body = vec![0u8; len as usize];
    r.read_exact(&mut body)?;
    let tag = body[0];
    body.remove(0);
    Ok(Some((tag, body)))
}

const FRAME: u8 = 1;
const FONT: u8 = 2;
const STATE: u8 = 3;

const KEY: u8 = 1;
const MOUSE: u8 = 2;
const RESIZE: u8 = 3;
const PASTE: u8 = 4;
const FOCUS: u8 = 5;
const CLOSE: u8 = 6;
const OPEN: u8 = 7;

pub fn write_output(w: &mut impl Write, output: &Output) -> io::Result<()> {
    match output {
        Output::State(state) => {
            let mut e = Enc::new(STATE);
            e.str(&state.cwd);
            match &state.path {
                None => e.u8(0),
                Some(path) => {
                    e.u8(1);
                    e.str(path);
                }
            }
            e.u8(state.modified as u8);
            e.u32(state.selections.len() as u32);
            for range in &state.selections {
                e.range(*range);
            }
            e.u32(state.primary);
            e.str(&state.text);
            e.finish(w)
        }
        Output::Font(font) => {
            let mut e = Enc::new(FONT);
            match &font.family {
                None => e.u8(0),
                Some(family) => {
                    e.u8(1);
                    e.str(family);
                }
            }
            match font.size {
                None => e.u8(0),
                Some(size) => {
                    e.u8(1);
                    e.u32(size.to_bits());
                }
            }
            e.u16(font.features.len() as u16);
            for (tag, value) in &font.features {
                e.0.extend_from_slice(tag);
                e.u32(*value);
            }
            e.finish(w)
        }
        Output::Frame(frame) => {
            let mut e = Enc::new(FRAME);
            e.u16(frame.width);
            e.u16(frame.height);
            match frame.cursor {
                None => e.u8(0),
                Some(c) => {
                    e.u8(match c.kind {
                        CursorKind::Block => 1,
                        CursorKind::Bar => 2,
                        CursorKind::Underline => 3,
                        CursorKind::Hidden => 4,
                    });
                    e.u16(c.column);
                    e.u16(c.row);
                }
            }
            e.color(frame.background);
            e.u8(frame.mouse as u8);
            e.u16(frame.styles.len() as u16);
            for s in &frame.styles {
                e.color(s.fg);
                e.color(s.bg);
                e.color(s.underline_color);
                e.u16(s.modifier);
                e.u8(s.underline as u8);
            }
            e.u16(frame.rows.len() as u16);
            for row in &frame.rows {
                e.u16(row.len() as u16);
                for cell in row {
                    e.u16(cell.style);
                    e.u8(cell.width);
                    // Symbols are short: a byte of length is enough.
                    let mut end = cell.symbol.len().min(255);
                    while !cell.symbol.is_char_boundary(end) {
                        end -= 1;
                    }
                    let symbol = &cell.symbol[..end];
                    e.u8(symbol.len() as u8);
                    e.0.extend_from_slice(symbol.as_bytes());
                }
            }
            match &frame.layout {
                None => e.u8(0),
                Some(layout) => {
                    e.u8(1);
                    e.u64(layout.focused);
                    match layout.cursor {
                        None => e.u8(0),
                        Some(c) => {
                            e.u8(1);
                            e.u16(c.column);
                            e.u16(c.row);
                            e.u8(cursor_kind_code(c.kind));
                            match c.style {
                                None => e.u8(0),
                                Some(s) => {
                                    e.u8(1);
                                    e.opt_color(s.fg);
                                    e.opt_color(s.bg);
                                    e.u16(s.add_modifier);
                                    e.u16(s.sub_modifier);
                                }
                            }
                        }
                    }
                    match layout.prompt_top {
                        None => e.u8(0),
                        Some(top) => {
                            e.u8(1);
                            e.u16(top);
                        }
                    }
                    e.u16(layout.panes.len() as u16);
                    for pane in &layout.panes {
                        e.u64(pane.id);
                        e.u64(pane.document);
                        e.u32(pane.version as u32);
                        e.area(pane.area);
                        e.u64(pane.anchor);
                        e.u64(pane.vertical_offset);
                        e.u64(pane.horizontal_offset);
                        e.u64(pane.anchor_line);
                        e.u16(pane.rows.len() as u16);
                        for row in &pane.rows {
                            // Anchor plus one; zero for a virtual row.
                            e.u64(row.map_or(0, |a| a + 1));
                        }
                    }
                }
            }
            e.finish(w)
        }
    }
}

pub fn read_output(r: &mut impl Read) -> io::Result<Option<Output>> {
    let Some((tag, body)) = read_message(r)? else {
        return Ok(None);
    };
    let mut d = Dec(&body);
    match tag {
        STATE => {
            let cwd = d.str()?;
            let path = match d.u8()? {
                0 => None,
                _ => Some(d.str()?),
            };
            let modified = d.u8()? != 0;
            let count = d.u32()? as usize;
            // Each range takes 16 bytes: refuse a count the body cannot hold.
            if count > d.0.len() / 16 {
                return Err(invalid("selection count"));
            }
            let selections = (0..count).map(|_| d.range()).collect::<io::Result<_>>()?;
            Ok(Some(Output::State(EditorState {
                cwd,
                path,
                modified,
                selections,
                primary: d.u32()?,
                text: d.str()?,
            })))
        }
        FONT => {
            let family = match d.u8()? {
                0 => None,
                _ => Some(d.str()?),
            };
            let size = match d.u8()? {
                0 => None,
                _ => Some(f32::from_bits(d.u32()?)),
            };
            let mut features = Vec::new();
            for _ in 0..d.u16()? {
                let tag: [u8; 4] = d.take(4)?.try_into().unwrap();
                features.push((tag, d.u32()?));
            }
            Ok(Some(Output::Font(Font {
                family,
                size,
                features,
            })))
        }
        FRAME => {
            let width = d.u16()?;
            let height = d.u16()?;
            let cursor = match d.u8()? {
                0 => None,
                kind => Some(Cursor {
                    kind: match kind {
                        1 => CursorKind::Block,
                        2 => CursorKind::Bar,
                        3 => CursorKind::Underline,
                        _ => CursorKind::Hidden,
                    },
                    column: d.u16()?,
                    row: d.u16()?,
                }),
            };
            let background = d.color()?;
            let mouse = d.u8()? != 0;
            let mut styles = Vec::new();
            for _ in 0..d.u16()? {
                styles.push(Style {
                    fg: d.color()?,
                    bg: d.color()?,
                    underline_color: d.color()?,
                    modifier: d.u16()?,
                    underline: match d.u8()? {
                        1 => Underline::Line,
                        2 => Underline::Curl,
                        3 => Underline::Dotted,
                        4 => Underline::Dashed,
                        5 => Underline::Double,
                        _ => Underline::None,
                    },
                });
            }
            let mut rows = Vec::new();
            for _ in 0..d.u16()? {
                let count = d.u16()?;
                let mut row = Vec::with_capacity(count as usize);
                for _ in 0..count {
                    let style = d.u16()?;
                    let width = d.u8()?;
                    let len = d.u8()? as usize;
                    let symbol = String::from_utf8_lossy(d.take(len)?).into_owned();
                    row.push(Cell {
                        symbol,
                        width,
                        style,
                    });
                }
                rows.push(row);
            }
            let layout = match d.u8()? {
                0 => None,
                _ => {
                    let focused = d.u64()?;
                    let cursor = match d.u8()? {
                        0 => None,
                        _ => Some(LayoutCursor {
                            column: d.u16()?,
                            row: d.u16()?,
                            kind: cursor_kind(d.u8()?),
                            style: match d.u8()? {
                                0 => None,
                                _ => Some(StylePatch {
                                    fg: d.opt_color()?,
                                    bg: d.opt_color()?,
                                    add_modifier: d.u16()?,
                                    sub_modifier: d.u16()?,
                                }),
                            },
                        }),
                    };
                    let prompt_top = match d.u8()? {
                        0 => None,
                        _ => Some(d.u16()?),
                    };
                    let mut panes = Vec::new();
                    for _ in 0..d.u16()? {
                        let mut pane = Pane {
                            id: d.u64()?,
                            document: d.u64()?,
                            version: d.u32()? as i32,
                            area: d.area()?,
                            anchor: d.u64()?,
                            vertical_offset: d.u64()?,
                            horizontal_offset: d.u64()?,
                            anchor_line: d.u64()?,
                            rows: Vec::new(),
                        };
                        for _ in 0..d.u16()? {
                            pane.rows.push(d.u64()?.checked_sub(1));
                        }
                        panes.push(pane);
                    }
                    Some(Layout {
                        focused,
                        cursor,
                        panes,
                        prompt_top,
                    })
                }
            };
            Ok(Some(Output::Frame(Frame {
                width,
                height,
                cursor,
                background,
                mouse,
                styles,
                rows,
                layout,
            })))
        }
        _ => Err(invalid("output tag")),
    }
}

fn button_code(b: Button) -> u8 {
    match b {
        Button::Left => 0,
        Button::Right => 1,
        Button::Middle => 2,
    }
}

fn button(code: u8) -> io::Result<Button> {
    Ok(match code {
        0 => Button::Left,
        1 => Button::Right,
        2 => Button::Middle,
        _ => return Err(invalid("button")),
    })
}

pub fn write_input(w: &mut impl Write, input: &Input) -> io::Result<()> {
    match input {
        Input::Key(key) => {
            let mut e = Enc::new(KEY);
            let (kind, value) = match key.code {
                KeyCode::Char(c) => (0, c as u32),
                KeyCode::F(n) => (1, u32::from(n)),
                KeyCode::Backspace => (2, 0),
                KeyCode::Enter => (3, 0),
                KeyCode::Left => (4, 0),
                KeyCode::Right => (5, 0),
                KeyCode::Up => (6, 0),
                KeyCode::Down => (7, 0),
                KeyCode::Home => (8, 0),
                KeyCode::End => (9, 0),
                KeyCode::PageUp => (10, 0),
                KeyCode::PageDown => (11, 0),
                KeyCode::Tab => (12, 0),
                KeyCode::Delete => (13, 0),
                KeyCode::Insert => (14, 0),
                KeyCode::Esc => (15, 0),
            };
            e.u8(kind);
            e.u32(value);
            e.u8(key.modifiers);
            e.finish(w)
        }
        Input::Mouse(m) => {
            let mut e = Enc::new(MOUSE);
            let (kind, b) = match m.kind {
                MouseKind::Down(b) => (0, button_code(b)),
                MouseKind::Up(b) => (1, button_code(b)),
                MouseKind::Drag(b) => (2, button_code(b)),
                MouseKind::Moved => (3, 0),
                MouseKind::ScrollUp => (4, 0),
                MouseKind::ScrollDown => (5, 0),
                MouseKind::ScrollLeft => (6, 0),
                MouseKind::ScrollRight => (7, 0),
            };
            e.u8(kind);
            e.u8(b);
            e.u16(m.column);
            e.u16(m.row);
            e.u8(m.modifiers);
            e.finish(w)
        }
        Input::Resize { width, height } => {
            let mut e = Enc::new(RESIZE);
            e.u16(*width);
            e.u16(*height);
            e.finish(w)
        }
        Input::Paste(text) => {
            let mut e = Enc::new(PASTE);
            e.str(text);
            e.finish(w)
        }
        Input::Focus(focused) => {
            let mut e = Enc::new(FOCUS);
            e.u8(*focused as u8);
            e.finish(w)
        }
        Input::Close => Enc::new(CLOSE).finish(w),
        Input::Open { path, selection } => {
            let mut e = Enc::new(OPEN);
            e.str(path);
            e.range(*selection);
            e.finish(w)
        }
    }
}

pub fn read_input(r: &mut impl Read) -> io::Result<Option<Input>> {
    let Some((tag, body)) = read_message(r)? else {
        return Ok(None);
    };
    let mut d = Dec(&body);
    Ok(Some(match tag {
        KEY => {
            let kind = d.u8()?;
            let value = d.u32()?;
            let code = match kind {
                0 => KeyCode::Char(char::from_u32(value).ok_or_else(|| invalid("char"))?),
                1 => KeyCode::F(value as u8),
                2 => KeyCode::Backspace,
                3 => KeyCode::Enter,
                4 => KeyCode::Left,
                5 => KeyCode::Right,
                6 => KeyCode::Up,
                7 => KeyCode::Down,
                8 => KeyCode::Home,
                9 => KeyCode::End,
                10 => KeyCode::PageUp,
                11 => KeyCode::PageDown,
                12 => KeyCode::Tab,
                13 => KeyCode::Delete,
                14 => KeyCode::Insert,
                15 => KeyCode::Esc,
                _ => return Err(invalid("key")),
            };
            Input::Key(Key {
                code,
                modifiers: d.u8()?,
            })
        }
        MOUSE => {
            let kind = d.u8()?;
            let b = d.u8()?;
            let kind = match kind {
                0 => MouseKind::Down(button(b)?),
                1 => MouseKind::Up(button(b)?),
                2 => MouseKind::Drag(button(b)?),
                3 => MouseKind::Moved,
                4 => MouseKind::ScrollUp,
                5 => MouseKind::ScrollDown,
                6 => MouseKind::ScrollLeft,
                7 => MouseKind::ScrollRight,
                _ => return Err(invalid("mouse")),
            };
            Input::Mouse(Mouse {
                kind,
                column: d.u16()?,
                row: d.u16()?,
                modifiers: d.u8()?,
            })
        }
        RESIZE => Input::Resize {
            width: d.u16()?,
            height: d.u16()?,
        },
        PASTE => Input::Paste(d.str()?),
        FOCUS => Input::Focus(d.u8()? != 0),
        CLOSE => Input::Close,
        OPEN => Input::Open {
            path: d.str()?,
            selection: d.range()?,
        },
        _ => return Err(invalid("input tag")),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip() {
        let frame = Frame {
            width: 3,
            height: 1,
            cursor: Some(Cursor {
                column: 1,
                row: 0,
                kind: CursorKind::Bar,
            }),
            background: Color::Rgb(1, 2, 3),
            mouse: true,
            styles: vec![
                Style::default(),
                Style {
                    fg: Color::Indexed(9),
                    modifier: modifier::BOLD | modifier::ITALIC,
                    underline: Underline::Curl,
                    ..Style::default()
                },
            ],
            rows: vec![vec![
                Cell {
                    symbol: "a".into(),
                    width: 1,
                    style: 0,
                },
                Cell {
                    symbol: "\u{4e16}".into(),
                    width: 2,
                    style: 1,
                },
            ]],
            layout: Some(Layout {
                focused: 7,
                cursor: Some(LayoutCursor {
                    column: 2,
                    row: 0,
                    kind: CursorKind::Block,
                    style: Some(StylePatch {
                        fg: None,
                        bg: Some(Color::Rgb(9, 9, 9)),
                        add_modifier: modifier::BOLD,
                        sub_modifier: 0,
                    }),
                }),
                panes: vec![Pane {
                    id: 7,
                    document: 3,
                    version: -1,
                    area: Area {
                        x: 0,
                        y: 0,
                        width: 3,
                        height: 1,
                    },
                    anchor: 40,
                    vertical_offset: 0,
                    horizontal_offset: 2,
                    anchor_line: 4,
                    rows: vec![Some(40), None],
                }],
                prompt_top: Some(1),
            }),
        };
        let font = Font {
            family: Some("Iosevka Term".into()),
            size: Some(12.5),
            features: vec![(*b"calt", 0), (*b"ss01", 1)],
        };
        let state = EditorState {
            cwd: "C:\\repo".into(),
            path: Some("C:\\repo\\src\\lib.rs".into()),
            modified: true,
            selections: vec![
                TextRange::default(),
                TextRange {
                    start: TextPos { line: 3, column: 2 },
                    end: TextPos { line: 3, column: 8 },
                },
            ],
            primary: 1,
            text: "select\u{e6}".into(),
        };
        let mut bytes = Vec::new();
        write_output(&mut bytes, &Output::Font(font.clone())).unwrap();
        write_output(&mut bytes, &Output::State(state.clone())).unwrap();
        write_output(&mut bytes, &Output::Frame(frame.clone())).unwrap();
        let mut r = bytes.as_slice();
        assert_eq!(read_output(&mut r).unwrap(), Some(Output::Font(font)));
        assert_eq!(read_output(&mut r).unwrap(), Some(Output::State(state)));
        assert_eq!(read_output(&mut r).unwrap(), Some(Output::Frame(frame)));
        assert_eq!(read_output(&mut r).unwrap(), None);
    }

    #[test]
    fn input_round_trips() {
        let inputs = [
            Input::Key(Key {
                code: KeyCode::Char('R'),
                modifiers: modifiers::CONTROL,
            }),
            Input::Key(Key {
                code: KeyCode::F(5),
                modifiers: 0,
            }),
            Input::Mouse(Mouse {
                kind: MouseKind::Drag(Button::Middle),
                column: 4,
                row: 7,
                modifiers: modifiers::SHIFT,
            }),
            Input::Resize {
                width: 120,
                height: 40,
            },
            Input::Paste("multi\nline \u{e6}".into()),
            Input::Focus(false),
            Input::Close,
            Input::Open {
                path: "src/main.rs".into(),
                selection: TextRange {
                    start: TextPos { line: 9, column: 4 },
                    end: TextPos { line: 11, column: 0 },
                },
            },
        ];
        let mut bytes = Vec::new();
        for input in &inputs {
            write_input(&mut bytes, input).unwrap();
        }
        let mut r = bytes.as_slice();
        for input in inputs {
            assert_eq!(read_input(&mut r).unwrap(), Some(input));
        }
        assert_eq!(read_input(&mut r).unwrap(), None);
    }
}
