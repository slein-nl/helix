use std::{collections::HashMap, num::NonZeroU32, ops::Range, sync::Arc, time::Instant};

use anyhow::{anyhow, Result};
use cosmic_text::{
    Buffer as TextBuffer, Color as GlyphColor, FontSystem, Metrics, PhysicalGlyph, Shaping,
    SwashCache, Wrap,
};
use helix_term::{
    config::GuiConfig,
    frontend::frame::{Frame, FrameCursor},
};
use helix_view::graphics::{Color, CursorKind, Modifier, Rect, UnderlineStyle};
use tui::buffer::{Cell, Symbol};

use crate::{animation::Animation, font::Font};
use winit::{
    dpi::{PhysicalPosition, PhysicalSize},
    window::Window,
};

#[derive(Clone, Copy)]
pub struct Grid {
    pub cell_width: u32,
    pub cell_height: u32,
}

impl Grid {
    pub fn area(self, size: PhysicalSize<u32>) -> Rect {
        let cells = |pixels: u32, cell_size: u32| (pixels / cell_size).clamp(1, 512) as u16;
        Rect::new(
            0,
            0,
            cells(size.width, self.cell_width),
            cells(size.height, self.cell_height),
        )
    }

    fn pixels(self, rect: Rect, size: PhysicalSize<u32>) -> Clip {
        let x = |col| (u32::from(col) * self.cell_width).min(size.width);
        let y = |row| (u32::from(row) * self.cell_height).min(size.height);
        Clip {
            left: x(rect.left()),
            top: y(rect.top()),
            right: x(rect.right()),
            bottom: y(rect.bottom()),
        }
    }

    pub fn cell(self, position: PhysicalPosition<f64>, size: PhysicalSize<u32>) -> (u16, u16) {
        let area = self.area(size);
        let col = (position.x / f64::from(self.cell_width)) as u16;
        let row = (position.y / f64::from(self.cell_height)) as u16;
        (col.min(area.width - 1), row.min(area.height - 1))
    }
}

const COLORS: (u32, u32) = (0xe0e0e0, 0x000000);
const PIXELS_PER_POINT: f64 = 96. / 72.;
const DEFAULT_FONT_PIXELS: f64 = 15.;
const DEFAULT_FONT_POINTS: f32 = (DEFAULT_FONT_PIXELS / PIXELS_PER_POINT) as f32;

struct Scene {
    frame: Frame,
    pixels: Vec<u32>,
}

impl Scene {
    fn matches_pixels(&self, frame: &Frame) -> bool {
        self.frame.background == frame.background && self.frame.buffer == frame.buffer
    }
}

pub struct Renderer {
    surface: softbuffer::Surface<Arc<Window>, Arc<Window>>,
    glyphs: Glyphs,
    font_config: GuiConfig,
    font_size_override: Option<f32>,
    pub grid: Grid,
    size: PhysicalSize<u32>,
    scene: Option<Scene>,
    displayed: Vec<u32>,
    outgoing: Vec<u32>,
    animation: Animation,
    needs_raster: bool,
}

struct Glyphs {
    fonts: FontSystem,
    font: Font,
    text: TextBuffer,
    raster: SwashCache,
    shapes: HashMap<(Symbol, bool, bool), Vec<PhysicalGlyph>>,
}

impl Renderer {
    pub fn new(window: &Arc<Window>, config: &GuiConfig) -> Result<Self> {
        let context = softbuffer::Context::new(window.clone()).map_err(|err| anyhow!("{err}"))?;
        let surface =
            softbuffer::Surface::new(&context, window.clone()).map_err(|err| anyhow!("{err}"))?;
        let mut fonts = FontSystem::new();
        let font = Font::resolve(&fonts, config);
        let mut text = TextBuffer::new(&mut fonts, Metrics::new(15., 20.));
        text.set_wrap(&mut fonts, Wrap::None);
        let mut renderer = Self {
            surface,
            glyphs: Glyphs {
                fonts,
                font,
                text,
                raster: SwashCache::new(),
                shapes: HashMap::new(),
            },
            font_config: config.clone(),
            font_size_override: None,
            grid: Grid {
                cell_width: 1,
                cell_height: 1,
            },
            size: PhysicalSize::new(0, 0),
            scene: None,
            displayed: Vec::new(),
            outgoing: Vec::new(),
            animation: Animation::default(),
            needs_raster: true,
        };
        renderer.rescale(window.scale_factor());
        Ok(renderer)
    }

    pub fn update_font(&mut self, config: &GuiConfig, scale: f64) -> bool {
        if self.font_config == *config {
            return false;
        }

        if self.font_config.font_size != config.font_size {
            self.font_size_override = None;
        }
        self.font_config = config.clone();
        self.glyphs.font = Font::resolve(&self.glyphs.fonts, config);
        self.rescale(scale);
        true
    }

    pub fn zoom(&mut self, steps: i32, scale: f64) -> bool {
        let base = self.font_config.font_size.unwrap_or(DEFAULT_FONT_POINTS);
        let current = self.font_size_override.unwrap_or(base);
        let size = (current + steps as f32).clamp(1., 256.);
        if size == current {
            return false;
        }

        self.font_size_override = (size != base).then_some(size);
        self.rescale(scale);
        true
    }

    pub fn rescale(&mut self, scale: f64) {
        let points = self.font_size_override.or(self.font_config.font_size);
        let size = points.map_or((DEFAULT_FONT_PIXELS * scale) as f32, |points| {
            (f64::from(points) * PIXELS_PER_POINT * scale)
                .round()
                .max(1.) as f32
        });
        let Glyphs {
            fonts, font, text, ..
        } = &mut self.glyphs;
        let line = if self.font_config.font_size.is_some() || self.font_config.font_family.is_some()
        {
            font.line_height(fonts, size)
                .unwrap_or_else(|| (size * (20. / 15.)).ceil())
        } else {
            let scaled_height = points.map_or(20. * scale, |_| f64::from(size) * (20. / 15.));
            scaled_height.ceil() as f32
        };
        text.set_metrics(fonts, Metrics::new(size, line));
        text.set_text(fonts, "M", &font.attrs(false, false), Shaping::Advanced);
        let advance = text
            .layout_runs()
            .next()
            .map_or(size * 0.6, |run| run.line_w);
        self.grid = Grid {
            cell_width: advance.round().max(1.) as u32,
            cell_height: line.max(1.) as u32,
        };
        self.glyphs.clear_cache();
        self.needs_raster = true;
        self.stop_motion();
    }

    pub fn stop_motion(&mut self) {
        self.animation = Animation::default();
        self.outgoing.clear();
    }

    pub fn draw(&mut self, window: &Window, frame: Option<Frame>, animate: bool) -> Result<bool> {
        let size = window.inner_size();
        let (Some(width), Some(height)) =
            (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
        else {
            self.stop_motion();
            if let Some(frame) = frame {
                self.scene = Some(Scene {
                    frame,
                    pixels: Vec::new(),
                });
                self.needs_raster = true;
            }
            return Ok(false);
        };
        if size != self.size {
            self.surface
                .resize(width, height)
                .map_err(|err| anyhow!("{err}"))?;
            self.size = size;
            self.needs_raster = true;
        }
        if self.needs_raster || !animate {
            self.stop_motion();
        }
        let now = Instant::now();
        if let Some(frame) = frame {
            let rasterize = self.needs_raster
                || self
                    .scene
                    .as_ref()
                    .is_none_or(|scene| !scene.matches_pixels(&frame));
            if animate && !self.needs_raster {
                if let Some(previous) = &self.scene {
                    if self
                        .animation
                        .retarget(&previous.frame, &frame, self.grid, now)
                    {
                        std::mem::swap(&mut self.displayed, &mut self.outgoing);
                    }
                }
            }
            let mut pixels = self
                .scene
                .take()
                .map_or_else(Vec::new, |scene| scene.pixels);
            if rasterize {
                self.glyphs.rasterize(&frame, self.grid, size, &mut pixels);
            }
            self.scene = Some(Scene { frame, pixels });
        } else if self.needs_raster {
            if let Some(scene) = &mut self.scene {
                self.glyphs
                    .rasterize(&scene.frame, self.grid, size, &mut scene.pixels);
            }
        }
        self.needs_raster = false;
        let Some(scene) = &self.scene else {
            return Ok(false);
        };

        self.animation.tick(now);
        self.displayed.resize(scene.pixels.len(), 0);
        self.displayed.copy_from_slice(&scene.pixels);
        for motion in &self.animation.scrolls {
            let clip = self.grid.pixels(motion.area, size);
            let stride = size.width as usize;
            for row in clip.top..clip.bottom {
                let current_row = row as i32 - motion.offset;
                let outgoing_row = current_row + motion.travel;
                let current = clip.contains_row(current_row);
                let (source, source_row) = if current {
                    (&scene.pixels, current_row)
                } else if clip.contains_row(outgoing_row) && !self.outgoing.is_empty() {
                    (&self.outgoing, outgoing_row)
                } else {
                    continue;
                };
                let from = source_row as usize * stride;
                let to = row as usize * stride;
                let cols = clip.left as usize..clip.right as usize;
                self.displayed[to + cols.start..to + cols.end]
                    .copy_from_slice(&source[from + cols.start..from + cols.end]);
            }
        }
        if self.animation.scrolls.is_empty() {
            self.outgoing.clear();
        }

        let mut buffer = self.surface.buffer_mut().map_err(|err| anyhow!("{err}"))?;
        buffer.copy_from_slice(&self.displayed);
        let mut canvas = Canvas {
            pixels: &mut buffer,
            size,
            clip: Clip::window(size),
        };
        let point = |cursor: helix_core::Position| {
            (
                (cursor.col as u32 * self.grid.cell_width) as i32,
                (cursor.row as u32 * self.grid.cell_height) as i32,
            )
        };

        // The compositor cursor still controls IME placement. During search it
        // stays in the prompt while a separate cursor moves in the document.
        if let Some(position) = scene.frame.cursor {
            let (x, y) = point(position);
            window.set_ime_cursor_area(
                PhysicalPosition::new(x, y),
                PhysicalSize::new(self.grid.cell_width, self.grid.cell_height),
            );
            if scene
                .frame
                .layout
                .as_ref()
                .is_none_or(|layout| layout.prompt_top.is_some() || layout.info_visible)
            {
                self.glyphs.draw_cursor(
                    &scene.frame,
                    self.grid,
                    &mut canvas,
                    (x, y),
                    FrameCursor {
                        position,
                        kind: scene.frame.cursor_kind,
                        style: None,
                    },
                    false,
                );
            }
        }
        if let Some(layout) = &scene.frame.layout {
            // The cursor is already composited behind an info box. Keep its
            // position as the origin for the next command's animation.
            let position = self.animation.cursor(&scene.frame, self.grid, now);
            if let (Some(cursor), Some(pos), Some(pane)) = (
                layout.cursor.filter(|_| !layout.info_visible),
                position,
                layout.panes.iter().find(|pane| pane.id == layout.focused),
            ) {
                canvas.clip = self.grid.pixels(layout.visible_area(pane.area), size);
                self.glyphs.draw_cursor(
                    &scene.frame,
                    self.grid,
                    &mut canvas,
                    (pos.x.round() as i32, pos.y.round() as i32),
                    cursor,
                    self.animation.cursor_is_moving(),
                );
            }
        }
        window.pre_present_notify();
        buffer.present().map_err(|err| anyhow!("{err}"))?;
        Ok(self.animation.is_active())
    }
}

impl Glyphs {
    fn clear_cache(&mut self) {
        self.shapes.clear();
        self.raster = SwashCache::new();
    }

    fn rasterize(
        &mut self,
        frame: &Frame,
        grid: Grid,
        size: PhysicalSize<u32>,
        pixels: &mut Vec<u32>,
    ) {
        if self.shapes.len() > 4096 {
            self.clear_cache();
        }
        let background = frame
            .background
            .map_or(COLORS.1, |color| rgb(color, COLORS.1));
        pixels.resize(size.width as usize * size.height as usize, background);
        pixels.fill(background);
        let mut canvas = Canvas {
            pixels,
            size,
            clip: Clip::window(size),
        };
        let columns = usize::from(frame.buffer.area.width);
        let dimensions = grid.area(size);

        for (row, cells) in frame
            .buffer
            .content
            .chunks_exact(columns)
            .take(usize::from(dimensions.height))
            .enumerate()
        {
            let cells = &cells[..cells.len().min(usize::from(dimensions.width))];
            let y = row as u32 * grid.cell_height;
            // Fill the whole row first so a neighboring cell's background
            // cannot erase the ink of a slanted glyph.
            for (col, span, cell) in row_cells(cells) {
                let (_, bg) = cell_colors(cell, COLORS);
                if bg != background {
                    canvas.fill(
                        col as u32 * grid.cell_width,
                        y,
                        span as u32 * grid.cell_width,
                        grid.cell_height,
                        bg,
                    );
                }
            }

            let mut previous = None;
            for (col, span, cell) in row_cells(cells) {
                let bounds = CellRect::new(
                    col as u32 * grid.cell_width,
                    y,
                    span as u32 * grid.cell_width,
                    grid.cell_height,
                );
                let (fg, bg) = cell_colors(cell, COLORS);
                let mut ink = bounds.columns();
                if cell.modifier.contains(Modifier::ITALIC) {
                    if previous.is_some_and(|neighbor| can_overhang(neighbor, bg)) {
                        ink.start -= grid.cell_width as i32;
                    }
                    if cells
                        .get(col + span)
                        .is_some_and(|neighbor| can_overhang(neighbor, bg))
                    {
                        ink.end += grid.cell_width as i32;
                    }
                }
                self.draw_text(&mut canvas, cell, bounds, fg, ink);
                previous = Some(cell);
            }
        }
    }

    fn draw_cursor(
        &mut self,
        frame: &Frame,
        grid: Grid,
        canvas: &mut Canvas<'_>,
        (x, y): (i32, i32),
        cursor: FrameCursor,
        moving: bool,
    ) {
        let FrameCursor {
            position,
            kind,
            style,
        } = cursor;
        if kind == CursorKind::Hidden
            || position.col >= usize::from(frame.buffer.area.width)
            || position.row >= usize::from(frame.buffer.area.height)
        {
            return;
        }
        let cell = &frame.buffer[(position.col as u16, position.row as u16)];
        let (fg, bg) = cell_colors(cell, COLORS);
        let (height, width) = (grid.cell_height, grid.cell_width);
        match kind {
            CursorKind::Bar => canvas.overlay(x, y, (width / 5).max(1), height, fg, 255),
            CursorKind::Underline => {
                canvas.overlay(x, y + height.saturating_sub(2) as i32, width, 2, fg, 255)
            }
            CursorKind::Block => {
                let mut styled = cell.clone();
                let (cursor_fg, cursor_bg) = if let Some(style) = style {
                    styled.set_style(style);
                    let (cursor_fg, cursor_bg) = cell_colors(&styled, COLORS);
                    if cursor_bg == bg {
                        (bg, fg)
                    } else {
                        (cursor_fg, cursor_bg)
                    }
                } else {
                    (bg, fg)
                };
                let span = cell
                    .width()
                    .max(1)
                    .min(usize::from(frame.buffer.area.width) - position.col);
                let width = span as u32 * width;
                if moving || x < 0 || y < 0 {
                    canvas.overlay(x, y, width, height, cursor_bg, 190);
                } else {
                    let bounds = CellRect::new(x as u32, y as u32, width, height);
                    canvas.fill(bounds.x, bounds.y, width, height, cursor_bg);
                    let ink = bounds.columns();
                    self.draw_text(canvas, &styled, bounds, cursor_fg, ink);
                }
            }
            CursorKind::Hidden => (),
        }
    }

    fn draw_text(
        &mut self,
        canvas: &mut Canvas<'_>,
        cell: &Cell,
        bounds: CellRect,
        fg: u32,
        ink: Range<i32>,
    ) {
        let CellRect {
            x,
            y,
            width,
            height,
        } = bounds;
        if cell.modifier.contains(Modifier::HIDDEN) {
            return;
        }

        if !cell.symbol.is_empty() && cell.symbol.as_str() != " " {
            let key = (
                cell.symbol,
                cell.modifier.contains(Modifier::BOLD),
                cell.modifier.contains(Modifier::ITALIC),
            );
            let glyphs = self.shapes.entry(key).or_insert_with(|| {
                let attrs = self.font.attrs(key.1, key.2);
                self.text
                    .set_text(&mut self.fonts, key.0.as_str(), &attrs, Shaping::Advanced);
                self.text
                    .layout_runs()
                    .flat_map(|run| {
                        run.glyphs.iter().map(move |glyph| {
                            let mut glyph = glyph.physical((0., 0.), 1.);
                            glyph.y += run.line_y as i32;
                            glyph
                        })
                    })
                    .collect()
            });
            let color = GlyphColor::rgb((fg >> 16) as u8, (fg >> 8) as u8, fg as u8);
            for glyph in glyphs {
                self.raster.with_pixels(
                    &mut self.fonts,
                    glyph.cache_key,
                    color,
                    |dx, dy, color| {
                        let gx = x as i32 + glyph.x + dx;
                        let gy = glyph.y + dy;
                        if ink.contains(&gx) && (0..height as i32).contains(&gy) {
                            canvas.blend(gx as u32, y + gy as u32, color);
                        }
                    },
                );
            }
        }
        canvas.decorate(cell, x, y, width, height, fg);
    }
}

fn row_cells(cells: &[Cell]) -> impl Iterator<Item = (usize, usize, &Cell)> {
    let mut col = 0;
    std::iter::from_fn(move || {
        let cell = cells.get(col)?;
        let span = cell.width().max(1).min(cells.len() - col);
        let item = (col, span, cell);
        col += span;
        Some(item)
    })
}

// Keep overhang within slanted text and whitespace on the same background.
// This keeps ink off upright cell boundaries such as split dividers.
fn can_overhang(neighbor: &Cell, background: u32) -> bool {
    !neighbor.modifier.contains(Modifier::HIDDEN)
        && (neighbor.modifier.contains(Modifier::ITALIC)
            || neighbor.symbol.is_empty()
            || neighbor.symbol.as_str() == " ")
        && cell_colors(neighbor, COLORS).1 == background
}

struct CellRect {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

impl CellRect {
    fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    fn columns(&self) -> Range<i32> {
        self.x as i32..(self.x + self.width) as i32
    }
}

#[derive(Clone, Copy)]
struct Clip {
    left: u32,
    top: u32,
    right: u32,
    bottom: u32,
}

impl Clip {
    fn window(size: PhysicalSize<u32>) -> Self {
        Self {
            left: 0,
            top: 0,
            right: size.width,
            bottom: size.height,
        }
    }

    fn contains_row(&self, row: i32) -> bool {
        (self.top as i32..self.bottom as i32).contains(&row)
    }
}

struct Canvas<'a> {
    pixels: &'a mut [u32],
    size: PhysicalSize<u32>,
    clip: Clip,
}

impl Canvas<'_> {
    fn fill(&mut self, x: u32, y: u32, width: u32, height: u32, color: u32) {
        self.overlay(x as i32, y as i32, width, height, color, 255);
    }

    fn overlay(&mut self, x: i32, y: i32, width: u32, height: u32, color: u32, opacity: u32) {
        let left = x.max(self.clip.left as i32);
        let right = (x + width as i32).min(self.clip.right as i32);
        if left >= right {
            return;
        }
        let stride = self.size.width as usize;
        let top = y.max(self.clip.top as i32);
        let bottom = (y + height as i32).min(self.clip.bottom as i32);
        for row in top..bottom {
            let start = row as usize * stride;
            let row = &mut self.pixels[start + left as usize..start + right as usize];
            if opacity == 255 {
                row.fill(color);
            } else {
                for pixel in row {
                    *pixel = mix(color, *pixel, opacity);
                }
            }
        }
    }

    fn blend(&mut self, x: u32, y: u32, color: GlyphColor) {
        if color.a() == 0
            || !(self.clip.left..self.clip.right).contains(&x)
            || !(self.clip.top..self.clip.bottom).contains(&y)
        {
            return;
        }
        let dst = &mut self.pixels[(y * self.size.width + x) as usize];
        let source = u32::from_be_bytes([0, color.r(), color.g(), color.b()]);
        *dst = mix(source, *dst, u32::from(color.a()));
    }

    fn decorate(&mut self, cell: &Cell, x: u32, y: u32, width: u32, height: u32, fg: u32) {
        let underline = rgb(cell.underline_color, fg);
        let bottom = y + height - 1;
        match cell.underline_style {
            UnderlineStyle::Reset => (),
            UnderlineStyle::Line => self.fill(x, bottom, width, 1, underline),
            UnderlineStyle::DoubleLine => {
                self.fill(x, bottom, width, 1, underline);
                self.fill(x, bottom.saturating_sub(2), width, 1, underline);
            }
            style => {
                for i in 0..width {
                    let col = x + i;
                    let row = match style {
                        UnderlineStyle::Dotted if !col.is_multiple_of(3) => continue,
                        UnderlineStyle::Dashed if col % 7 >= 4 => continue,
                        UnderlineStyle::Curl => bottom.saturating_sub((col % 4).abs_diff(2)),
                        _ => bottom,
                    };
                    self.fill(col, row, 1, 1, underline);
                }
            }
        }
        if cell.modifier.contains(Modifier::CROSSED_OUT) {
            self.fill(x, y + height / 2, width, 1, fg);
        }
    }
}

fn mix(fg: u32, bg: u32, opacity: u32) -> u32 {
    let channel = |shift: u32| {
        let a = (fg >> shift) & 0xff;
        let b = (bg >> shift) & 0xff;
        ((a * opacity + b * (255 - opacity)) / 255) << shift
    };
    channel(16) | channel(8) | channel(0)
}

fn cell_colors(cell: &Cell, (default_fg, default_bg): (u32, u32)) -> (u32, u32) {
    let mut fg = rgb(cell.fg, default_fg);
    let mut bg = rgb(cell.bg, default_bg);
    if cell.modifier.contains(Modifier::REVERSED) {
        std::mem::swap(&mut fg, &mut bg);
    }
    if cell.modifier.contains(Modifier::DIM) {
        fg = mix(fg, bg, 160);
    }
    (fg, bg)
}

fn rgb(color: Color, default: u32) -> u32 {
    const ANSI: [u32; 16] = [
        0x000000, 0x800000, 0x008000, 0x808000, 0x000080, 0x800080, 0x008080, 0x808080, 0xc0c0c0,
        0xff0000, 0x00ff00, 0xffff00, 0x0000ff, 0xff00ff, 0x00ffff, 0xffffff,
    ];
    match color {
        Color::Reset => default,
        Color::Black => ANSI[0],
        Color::Red => ANSI[1],
        Color::Green => ANSI[2],
        Color::Yellow => ANSI[3],
        Color::Blue => ANSI[4],
        Color::Magenta => ANSI[5],
        Color::Cyan => ANSI[6],
        Color::Gray => ANSI[7],
        Color::LightGray => ANSI[8],
        Color::LightRed => ANSI[9],
        Color::LightGreen => ANSI[10],
        Color::LightYellow => ANSI[11],
        Color::LightBlue => ANSI[12],
        Color::LightMagenta => ANSI[13],
        Color::LightCyan => ANSI[14],
        Color::White => ANSI[15],
        Color::Rgb(r, g, b) => u32::from_be_bytes([0, r, g, b]),
        Color::Indexed(i @ 0..=15) => ANSI[usize::from(i)],
        Color::Indexed(i @ 16..=231) => {
            let i = i - 16;
            let component = |n| if n == 0 { 0 } else { 55 + 40 * n };
            u32::from_be_bytes([0, component(i / 36), component(i / 6 % 6), component(i % 6)])
        }
        Color::Indexed(i) => {
            let v = 8 + 10 * (i - 232);
            u32::from_be_bytes([0, v, v, v])
        }
    }
}
