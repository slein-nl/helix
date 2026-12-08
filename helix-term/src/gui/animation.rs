use std::time::{Duration, Instant};

use helix_term::frontend::frame::{Frame, FramePane};
use helix_view::{
    graphics::{CursorKind, Rect},
    ViewId,
};

use crate::render::Grid;

const SCROLL_TIME: Duration = Duration::from_millis(112);
const CURSOR_TIME: Duration = Duration::from_millis(62);

#[derive(Clone, Copy, Default)]
pub struct Point {
    pub x: f32,
    pub y: f32,
}

struct CursorMotion {
    from: Point,
    started: Instant,
}

pub struct ScrollMotion {
    pane: ViewId,
    pub area: Rect,
    pub travel: i32,
    pub offset: i32,
    started: Instant,
}

#[derive(Default)]
pub struct Animation {
    pub scrolls: Vec<ScrollMotion>,
    cursor: Option<CursorMotion>,
    last_cursor: Option<Point>,
}

impl Animation {
    /// Returns whether to retain the last presented image for the outgoing rows.
    pub fn retarget(&mut self, from: &Frame, to: &Frame, grid: Grid, now: Instant) -> bool {
        let (Some(old), Some(new)) = (&from.layout, &to.layout) else {
            *self = Self::default();
            return false;
        };

        let mut keep: Vec<_> = new
            .panes
            .iter()
            .filter_map(|pane| {
                // An info box is baked into the frame and must stay put.
                if old.info_visible || new.info_visible {
                    return None;
                }
                let previous = old.panes.iter().find(|previous| previous.id == pane.id)?;
                let area = new.visible_area(pane.area);
                if area.height == 0 || area != old.visible_area(previous.area) {
                    return None;
                }
                let delta = scroll_delta(previous, pane)? * grid.cell_height as i32;
                Some((pane.id, area, delta))
            })
            .collect();

        let new_scroll = keep.iter().any(|(_, _, delta)| *delta != 0);
        if new_scroll {
            let existing = std::mem::take(&mut self.scrolls);
            for (pane, area, delta) in keep.drain(..) {
                let remaining = existing
                    .iter()
                    .find(|motion| motion.pane == pane)
                    .map_or(0, |motion| motion.offset);
                let height = i32::from(area.height) * grid.cell_height as i32;
                let travel = (remaining + delta).clamp(-height, height);
                if travel != 0 {
                    self.scrolls.push(ScrollMotion {
                        pane,
                        area,
                        travel,
                        offset: travel,
                        started: now,
                    });
                }
            }
        } else {
            self.scrolls
                .retain(|motion| keep.iter().any(|(pane, _, _)| *pane == motion.pane));
        }

        let same_pane = old.focused == new.focused
            && old
                .panes
                .iter()
                .find(|pane| pane.id == old.focused)
                .zip(new.panes.iter().find(|pane| pane.id == new.focused))
                .is_some_and(|(a, b)| a.area == b.area && a.document == b.document);
        let cursors = old.cursor.zip(new.cursor).filter(|(old, new)| {
            same_pane && old.kind == new.kind && new.kind != CursorKind::Hidden
        });
        let Some((old_cursor, new_cursor)) = cursors else {
            self.cursor = None;
            self.last_cursor = None;
            return new_scroll;
        };
        if new.info_visible {
            self.cursor = None;
        } else if old_cursor.position != new_cursor.position || new_scroll {
            self.cursor = self.last_cursor.and_then(|last| {
                let mut target = self.target(to, grid)?;
                let offset = self.scroll_offset(to) as f32;
                target.y += offset;
                (last.x != target.x || (last.y - target.y).abs() > 0.5).then_some(CursorMotion {
                    from: Point {
                        x: last.x,
                        y: last.y - offset,
                    },
                    started: now,
                })
            });
        }
        new_scroll
    }

    pub fn tick(&mut self, now: Instant) {
        self.scrolls.retain_mut(|motion| {
            let remaining = remaining(now, motion.started, SCROLL_TIME);
            motion.offset = (motion.travel as f32 * remaining).round() as i32;
            motion.offset != 0
        });
        if self
            .cursor
            .as_ref()
            .is_some_and(|motion| now.duration_since(motion.started) >= CURSOR_TIME)
        {
            self.cursor = None;
        }
    }

    pub fn cursor(&mut self, frame: &Frame, grid: Grid, now: Instant) -> Option<Point> {
        let mut target = self.target(frame, grid)?;
        if let Some(motion) = &self.cursor {
            let fraction = remaining(now, motion.started, CURSOR_TIME);
            target.x += (motion.from.x - target.x) * fraction;
            target.y += (motion.from.y - target.y) * fraction;
        }
        target.y += self.scroll_offset(frame) as f32;
        self.last_cursor = Some(target);
        Some(target)
    }

    pub fn is_active(&self) -> bool {
        self.cursor.is_some() || !self.scrolls.is_empty()
    }

    pub fn cursor_is_moving(&self) -> bool {
        self.cursor.is_some()
    }

    fn target(&self, frame: &Frame, grid: Grid) -> Option<Point> {
        let cursor = frame.layout.as_ref()?.cursor?.position;
        Some(Point {
            x: cursor.col as f32 * grid.cell_width as f32,
            y: cursor.row as f32 * grid.cell_height as f32,
        })
    }

    fn scroll_offset(&self, frame: &Frame) -> i32 {
        frame
            .layout
            .as_ref()
            .and_then(|layout| {
                self.scrolls
                    .iter()
                    .find(|motion| motion.pane == layout.focused)
            })
            .map_or(0, |motion| motion.offset)
    }
}

fn remaining(now: Instant, started: Instant, duration: Duration) -> f32 {
    let progress = (now.duration_since(started).as_secs_f32() / duration.as_secs_f32()).min(1.);
    (1. - progress).powi(3)
}

/// A positive delta means the viewport advanced down the document.
fn scroll_delta(old: &FramePane, new: &FramePane) -> Option<i32> {
    if old.document != new.document
        || old.version != new.version
        || old.area != new.area
        || old.offset.horizontal_offset != new.offset.horizontal_offset
    {
        return None;
    }
    if old.offset == new.offset {
        return (old.rows == new.rows).then_some(0);
    }

    // Real document rows have increasing anchors, even when wrapped. Matching them
    // avoids guessing from the document line number or from identical-looking text.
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
        while old_rows
            .peek()
            .is_some_and(|&(previous, _)| previous < anchor)
        {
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

    // A page can have no overlapping rows. Use a full-pane slide for nearby
    // pages and jump immediately for distant targets.
    if old.rows.iter().all(Option::is_none) || new.rows.iter().all(Option::is_none) {
        return None;
    }
    let height = i32::from(new.area.height);
    let distance = old.anchor_line.abs_diff(new.anchor_line);
    if distance > usize::from(new.area.height) * 2 {
        return None;
    }
    let previous = (old.offset.anchor, old.offset.vertical_offset);
    let current = (new.offset.anchor, new.offset.vertical_offset);
    Some(if current > previous { height } else { -height })
}

#[cfg(test)]
mod tests {
    use helix_core::Position;
    use helix_term::frontend::frame::{FrameCursor, FrameLayout};
    use helix_view::{view::ViewPosition, DocumentId};

    use super::*;

    fn pane(anchor: usize, rows: Vec<Option<usize>>) -> FramePane {
        FramePane {
            id: ViewId::default(),
            document: DocumentId::default(),
            version: 0,
            area: Rect::new(0, 0, 60, rows.len() as u16),
            offset: ViewPosition {
                anchor,
                ..ViewPosition::default()
            },
            anchor_line: 0,
            rows,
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
    fn snaps_when_virtual_rows_change_the_layout() {
        let before = pane(1, vec![Some(1), Some(45), None, Some(93), Some(96)]);
        let after = pane(45, vec![Some(45), Some(93), Some(96), Some(135), None]);
        assert_eq!(scroll_delta(&before, &after), None);
    }

    #[test]
    fn animates_a_long_document_jump_while_prompt_cursor_stays_in_prompt() {
        let frame = |row| Frame {
            buffer: tui::buffer::Buffer::empty(Rect::new(0, 0, 60, 35)),
            cursor: Some(Position::new(34, 9)),
            cursor_kind: CursorKind::Bar,
            background: None,
            layout: Some(FrameLayout {
                focused: ViewId::default(),
                cursor: Some(FrameCursor {
                    position: Position::new(row, 0),
                    kind: CursorKind::Block,
                    style: None,
                }),
                panes: vec![pane(0, vec![None; 33])],
                prompt_top: Some(34),
                info_visible: false,
            }),
            gui: Default::default(),
            state: None,
        };
        let from = frame(2);
        let to = frame(30);
        let grid = Grid {
            cell_width: 10,
            cell_height: 20,
        };
        let now = Instant::now();
        let mut animation = Animation::default();
        assert_eq!(animation.cursor(&from, grid, now).unwrap().y, 40.);

        assert!(!animation.retarget(&from, &to, grid, now));
        let halfway = now + CURSOR_TIME / 2;
        let pos = animation.cursor(&to, grid, halfway).unwrap();
        assert!(animation.is_active());
        assert!(pos.y > 40. && pos.y < 600.);
    }
}
