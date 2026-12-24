//! A tab's panes as a tree of splits and stacks.

use hx_workspace::{Direction, PaneId};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Axis {
    /// Side by side.
    Row,
    /// Stacked.
    Column,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Node {
    Leaf(PaneId),
    Split {
        axis: Axis,
        /// The first child's share, 0 to 1.
        ratio: f32,
        first: Box<Node>,
        second: Box<Node>,
    },
    /// Several layouts sharing one place, one shown at a time: one Helix
    /// (with whatever is split into it) per repo, say. Hidden members keep
    /// running.
    Stack {
        name: String,
        members: Vec<Node>,
        current: usize,
    },
}

/// A pane's place in the tab, in fractions of the tab's size.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Node {
    /// Every pane, shown or in a hidden stack member.
    pub fn panes(&self) -> Vec<PaneId> {
        let mut out = Vec::new();
        self.collect(false, &mut out);
        out
    }

    /// The panes on screen: hidden stack members left out.
    pub fn visible_panes(&self) -> Vec<PaneId> {
        let mut out = Vec::new();
        self.collect(true, &mut out);
        out
    }

    fn collect(&self, visible: bool, out: &mut Vec<PaneId>) {
        match self {
            Node::Leaf(id) => out.push(*id),
            Node::Split { first, second, .. } => {
                first.collect(visible, out);
                second.collect(visible, out);
            }
            Node::Stack {
                members, current, ..
            } => {
                if visible {
                    if let Some(member) = members.get(*current) {
                        member.collect(visible, out);
                    }
                } else {
                    for member in members {
                        member.collect(visible, out);
                    }
                }
            }
        }
    }

    pub fn contains(&self, pane: PaneId) -> bool {
        match self {
            Node::Leaf(id) => *id == pane,
            Node::Split { first, second, .. } => first.contains(pane) || second.contains(pane),
            Node::Stack { members, .. } => members.iter().any(|m| m.contains(pane)),
        }
    }

    /// Put the editor beside the whole tab. Keep a stack together, including
    /// any splits inside its members, when moving an existing editor.
    pub fn editor_right(
        &self,
        editor: PaneId,
        width: f32,
        terminal: Option<(PaneId, f32)>,
    ) -> Node {
        fn column(root: &Node, editor: PaneId) -> Option<&Node> {
            match root {
                Node::Split { first, second, .. } => {
                    column(first, editor).or_else(|| column(second, editor))
                }
                _ => root.contains(editor).then_some(root),
            }
        }
        let right = column(self, editor).cloned().unwrap_or(Node::Leaf(editor));
        let Some(mut left) = self.remap(&|id| (!right.contains(id)).then_some(id)) else {
            return right;
        };
        // Reset the agent/shell split only for the simple two-pane column.
        // A more elaborate layout on the left belongs to the user.
        if let Some((shell, height)) = terminal
            && let Node::Split { first, second, .. } = &left
            && let (Node::Leaf(a), Node::Leaf(b)) = (&**first, &**second)
            && (*a == shell || *b == shell)
        {
            let top = if *a == shell { *b } else { *a };
            left = Node::Leaf(top);
            left.split(top, shell, Direction::Down, height);
        }
        Node::Split {
            axis: Axis::Row,
            ratio: 1. - width,
            first: Box::new(left),
            second: Box::new(right),
        }
    }

    /// Put `new` on the `direction` side of `target`, taking `share` of
    /// its space. False when `target` is not in the tree.
    pub fn split(&mut self, target: PaneId, new: PaneId, direction: Direction, share: f32) -> bool {
        self.replace_leaf(target, &mut |leaf| {
            let axis = match direction {
                Direction::Left | Direction::Right => Axis::Row,
                Direction::Up | Direction::Down => Axis::Column,
            };
            let new_first = matches!(direction, Direction::Left | Direction::Up);
            let share = share.clamp(0.05, 0.95);
            let (first, second, ratio) = if new_first {
                (Node::Leaf(new), leaf, share)
            } else {
                (leaf, Node::Leaf(new), 1.0 - share)
            };
            Node::Split {
                axis,
                ratio,
                first: Box::new(first),
                second: Box::new(second),
            }
        })
    }

    /// Wrap the leaf of `pane` in a new one-member stack.
    pub fn wrap_in_stack(&mut self, pane: PaneId, name: &str) -> bool {
        self.replace_leaf(pane, &mut |leaf| Node::Stack {
            name: name.to_owned(),
            members: vec![leaf],
            current: 0,
        })
    }

    fn replace_leaf(&mut self, pane: PaneId, with: &mut dyn FnMut(Node) -> Node) -> bool {
        match self {
            Node::Leaf(id) if *id == pane => {
                let leaf = std::mem::replace(self, Node::Leaf(0));
                *self = with(leaf);
                true
            }
            Node::Leaf(_) => false,
            Node::Split { first, second, .. } => {
                first.replace_leaf(pane, with) || second.replace_leaf(pane, with)
            }
            Node::Stack { members, .. } => members.iter_mut().any(|m| m.replace_leaf(pane, with)),
        }
    }

    /// The tree without `pane`, its sibling taking its space. `None` when
    /// nothing is left.
    pub fn without(self, pane: PaneId) -> Option<Node> {
        match self {
            Node::Leaf(id) if id == pane => None,
            leaf @ Node::Leaf(_) => Some(leaf),
            Node::Split {
                axis,
                ratio,
                first,
                second,
            } => match (first.without(pane), second.without(pane)) {
                (Some(first), Some(second)) => Some(Node::Split {
                    axis,
                    ratio,
                    first: Box::new(first),
                    second: Box::new(second),
                }),
                (Some(only), None) | (None, Some(only)) => Some(only),
                (None, None) => None,
            },
            Node::Stack {
                name,
                members,
                current,
            } => {
                let mut kept = Vec::new();
                let mut current_after = 0;
                for (index, member) in members.into_iter().enumerate() {
                    if let Some(member) = member.without(pane) {
                        if index <= current {
                            current_after = kept.len();
                        }
                        kept.push(member);
                    }
                }
                (!kept.is_empty()).then_some(Node::Stack {
                    name,
                    members: kept,
                    current: current_after,
                })
            }
        }
    }

    pub fn find_stack_mut(&mut self, wanted: &str) -> Option<&mut Node> {
        match self {
            Node::Leaf(_) => None,
            Node::Split { first, second, .. } => first
                .find_stack_mut(wanted)
                .or_else(|| second.find_stack_mut(wanted)),
            Node::Stack { name, .. } if name == wanted => Some(self),
            Node::Stack { members, .. } => members.iter_mut().find_map(|m| m.find_stack_mut(wanted)),
        }
    }

    /// The name of the innermost stack with a member containing `pane`.
    pub fn stack_of(&self, pane: PaneId) -> Option<&str> {
        match self {
            Node::Leaf(_) => None,
            Node::Split { first, second, .. } => {
                first.stack_of(pane).or_else(|| second.stack_of(pane))
            }
            Node::Stack { name, members, .. } => {
                let member = members.iter().find(|m| m.contains(pane))?;
                Some(member.stack_of(pane).unwrap_or(name))
            }
        }
    }

    /// Every stack: name, each member's panes, and the shown member.
    pub fn stacks(&self) -> Vec<(String, Vec<Vec<PaneId>>, usize)> {
        let mut out = Vec::new();
        self.collect_stacks(&mut out);
        out
    }

    fn collect_stacks(&self, out: &mut Vec<(String, Vec<Vec<PaneId>>, usize)>) {
        match self {
            Node::Leaf(_) => {}
            Node::Split { first, second, .. } => {
                first.collect_stacks(out);
                second.collect_stacks(out);
            }
            Node::Stack {
                name,
                members,
                current,
            } => {
                out.push((name.clone(), members.iter().map(Node::panes).collect(), *current));
                for member in members {
                    member.collect_stacks(out);
                }
            }
        }
    }

    pub fn rects(&self) -> Vec<(PaneId, Rect)> {
        let mut out = Vec::new();
        self.place(
            Rect {
                x: 0.0,
                y: 0.0,
                w: 1.0,
                h: 1.0,
            },
            &mut out,
        );
        out
    }

    fn place(&self, rect: Rect, out: &mut Vec<(PaneId, Rect)>) {
        match self {
            Node::Leaf(id) => out.push((*id, rect)),
            Node::Split {
                axis,
                ratio,
                first,
                second,
            } => {
                let (a, b) = match axis {
                    Axis::Row => (
                        Rect {
                            w: rect.w * ratio,
                            ..rect
                        },
                        Rect {
                            x: rect.x + rect.w * ratio,
                            w: rect.w * (1.0 - ratio),
                            ..rect
                        },
                    ),
                    Axis::Column => (
                        Rect {
                            h: rect.h * ratio,
                            ..rect
                        },
                        Rect {
                            y: rect.y + rect.h * ratio,
                            h: rect.h * (1.0 - ratio),
                            ..rect
                        },
                    ),
                };
                first.place(a, out);
                second.place(b, out);
            }
            Node::Stack {
                members, current, ..
            } => {
                if let Some(member) = members.get(*current) {
                    member.place(rect, out);
                }
            }
        }
    }

    /// The pane next to `from` in `direction`: the nearest one whose edge
    /// touches that side and overlaps it most.
    pub fn neighbor(&self, from: PaneId, direction: Direction) -> Option<PaneId> {
        const EPS: f32 = 1e-4;
        let rects = self.rects();
        let (_, cur) = rects.iter().find(|(id, _)| *id == from)?;
        let overlap = |a0: f32, a1: f32, b0: f32, b1: f32| (a1.min(b1) - a0.max(b0)).max(0.0);
        rects
            .iter()
            .filter(|(id, _)| *id != from)
            .filter_map(|(id, r)| {
                let (gap, shared) = match direction {
                    Direction::Right => (
                        r.x - (cur.x + cur.w),
                        overlap(cur.y, cur.y + cur.h, r.y, r.y + r.h),
                    ),
                    Direction::Left => (
                        cur.x - (r.x + r.w),
                        overlap(cur.y, cur.y + cur.h, r.y, r.y + r.h),
                    ),
                    Direction::Down => (
                        r.y - (cur.y + cur.h),
                        overlap(cur.x, cur.x + cur.w, r.x, r.x + r.w),
                    ),
                    Direction::Up => (
                        cur.y - (r.y + r.h),
                        overlap(cur.x, cur.x + cur.w, r.x, r.x + r.w),
                    ),
                };
                (gap > -EPS && shared > EPS).then_some((*id, gap, shared))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1).then(b.2.total_cmp(&a.2)))
            .map(|(id, ..)| id)
    }
}

impl Node {
    /// For a stack: add a member, optionally showing it.
    pub fn push_member(&mut self, member: Node, show: bool) {
        if let Node::Stack {
            members, current, ..
        } = self
        {
            members.push(member);
            if show {
                *current = members.len() - 1;
            }
        }
    }

    /// For a stack: show the member `step` away from the current one.
    pub fn cycle(&mut self, step: isize) {
        if let Node::Stack {
            members, current, ..
        } = self
            && !members.is_empty()
        {
            *current = (*current as isize + step).rem_euclid(members.len() as isize) as usize;
        }
    }

    /// For a stack: show the member containing `pane`.
    pub fn show_member(&mut self, pane: PaneId) -> bool {
        if let Node::Stack {
            members, current, ..
        } = self
            && let Some(index) = members.iter().position(|m| m.contains(pane))
        {
            *current = index;
            return true;
        }
        false
    }

    /// The split at `path`: from the root, `false` takes a split's first
    /// child and `true` its second; stacks are passed through to their shown
    /// member without a step, as the screen shows them.
    pub fn split_at_mut(&mut self, path: &[bool]) -> Option<&mut Node> {
        if path.is_empty() && matches!(self, Node::Split { .. }) {
            return Some(self);
        }
        match self {
            Node::Stack {
                members, current, ..
            } => members.get_mut(*current)?.split_at_mut(path),
            Node::Split { first, second, .. } => match path.split_first()? {
                (false, rest) => first.split_at_mut(rest),
                (true, rest) => second.split_at_mut(rest),
            },
            Node::Leaf(_) => None,
        }
    }

    /// Set a split's first-child share, kept between 5% and 95%.
    pub fn set_ratio(&mut self, value: f32) {
        if let Node::Split { ratio, .. } = self {
            *ratio = value.clamp(0.05, 0.95);
        }
    }

    /// Move the divider of the innermost `axis` split around `pane` by
    /// `delta` of the split's size (positive: right or down).
    pub fn move_divider(&mut self, pane: PaneId, axis: Axis, delta: f32) -> bool {
        match self {
            Node::Leaf(_) => false,
            Node::Stack { members, .. } => members.iter_mut().any(|m| m.move_divider(pane, axis, delta)),
            Node::Split {
                axis: own,
                ratio,
                first,
                second,
            } => {
                if !first.contains(pane) && !second.contains(pane) {
                    return false;
                }
                if first.move_divider(pane, axis, delta) || second.move_divider(pane, axis, delta) {
                    return true;
                }
                if *own != axis {
                    return false;
                }
                *ratio = (*ratio + delta).clamp(0.05, 0.95);
                true
            }
        }
    }

    /// The tree with each pane's id mapped; panes `map` has no id for are
    /// left out. `None` when none is left.
    pub fn remap(&self, map: &impl Fn(PaneId) -> Option<PaneId>) -> Option<Node> {
        match self {
            Node::Leaf(id) => map(*id).map(Node::Leaf),
            Node::Split {
                axis,
                ratio,
                first,
                second,
            } => match (first.remap(map), second.remap(map)) {
                (Some(first), Some(second)) => Some(Node::Split {
                    axis: *axis,
                    ratio: *ratio,
                    first: Box::new(first),
                    second: Box::new(second),
                }),
                (Some(only), None) | (None, Some(only)) => Some(only),
                (None, None) => None,
            },
            Node::Stack {
                name,
                members,
                current,
            } => {
                let mut kept = Vec::new();
                let mut shown = 0;
                for (index, member) in members.iter().enumerate() {
                    if let Some(member) = member.remap(map) {
                        if index <= *current {
                            shown = kept.len();
                        }
                        kept.push(member);
                    }
                }
                (!kept.is_empty()).then(|| Node::Stack {
                    name: name.clone(),
                    members: kept,
                    current: shown,
                })
            }
        }
    }

    /// Show every stack member on the way to `pane`, so it is on screen.
    pub fn reveal(&mut self, pane: PaneId) {
        match self {
            Node::Leaf(_) => {}
            Node::Split { first, second, .. } => {
                first.reveal(pane);
                second.reveal(pane);
            }
            Node::Stack {
                members, current, ..
            } => {
                if let Some(index) = members.iter().position(|m| m.contains(pane)) {
                    *current = index;
                    members[index].reveal(pane);
                }
            }
        }
    }

    /// For a stack: the shown member's panes.
    pub fn current_member_panes(&self) -> Vec<PaneId> {
        match self {
            Node::Stack {
                members, current, ..
            } => members.get(*current).map(Node::panes).unwrap_or_default(),
            _ => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_editor_takes_the_whole_right_side() {
        let mut left = Node::Leaf(1);
        left.split(1, 2, Direction::Down, 0.25);
        let layout = left.editor_right(3, 0.5, None);
        assert_eq!(
            layout.rects()[2],
            (
                3,
                Rect {
                    x: 0.5,
                    y: 0.,
                    w: 0.5,
                    h: 1.
                }
            )
        );
        assert_eq!(layout.without(3), Some(left));
    }

    #[test]
    fn restore_moves_a_nested_editor_and_resets_both_dividers() {
        let mut root = Node::Leaf(4);
        root.split(4, 6, Direction::Down, 0.55);
        root.split(6, 9, Direction::Left, 0.5);
        let restored = root.editor_right(9, 0.6, Some((6, 0.35)));
        let mut expected = Node::Leaf(4);
        expected.split(4, 9, Direction::Right, 0.6);
        expected.split(4, 6, Direction::Down, 0.35);
        assert_eq!(restored, expected);
        assert_eq!(restored.editor_right(9, 0.6, Some((6, 0.35))), expected);
        assert_eq!(Node::Leaf(9).editor_right(9, 0.6, None), Node::Leaf(9));
    }

    #[test]
    fn moving_an_editor_preserves_its_stack_and_extra_panes() {
        let mut root = Node::Leaf(1);
        root.split(1, 2, Direction::Down, 0.4);
        root.wrap_in_stack(2, "repos");
        root.find_stack_mut("repos")
            .unwrap()
            .push_member(Node::Leaf(3), false);
        root.split(3, 4, Direction::Down, 0.5);
        let mut layout = root.editor_right(3, 0.5, None);
        assert_eq!(layout.stacks(), root.stacks());
        layout.reveal(3);
        assert_eq!(layout.visible_panes(), vec![1, 3, 4]);
        assert_eq!(layout.neighbor(1, Direction::Right), Some(3));
    }

    #[test]
    fn split_remove_and_navigate() {
        let mut tree = Node::Leaf(1);
        assert!(tree.split(1, 2, Direction::Right, 0.6));
        assert!(tree.split(1, 3, Direction::Down, 0.3));
        // 1 top-left, 3 bottom-left, 2 right.
        assert_eq!(tree.panes(), vec![1, 3, 2]);
        assert_eq!(tree.neighbor(1, Direction::Right), Some(2));
        assert_eq!(tree.neighbor(3, Direction::Right), Some(2));
        assert_eq!(tree.neighbor(1, Direction::Down), Some(3));
        assert_eq!(tree.neighbor(2, Direction::Left), Some(1));
        assert_eq!(tree.neighbor(1, Direction::Left), None);
        let rects = tree.rects();
        let (_, right) = rects.iter().find(|(id, _)| *id == 2).unwrap();
        assert!((right.w - 0.6).abs() < 1e-6);
        let tree = tree.without(1).unwrap();
        assert_eq!(tree.panes(), vec![3, 2]);
        let tree = tree.without(3).unwrap();
        assert_eq!(tree, Node::Leaf(2));
        assert_eq!(tree.without(2), None);
    }

    #[test]
    fn stacks_show_one_member() {
        // Agent 1, with a stack of repos on its right: 2, then 3 with 4 under it.
        let mut tree = Node::Leaf(1);
        tree.split(1, 2, Direction::Right, 0.6);
        assert!(tree.wrap_in_stack(2, "repos"));
        let stack = tree.find_stack_mut("repos").unwrap();
        stack.push_member(Node::Leaf(3), false);
        assert_eq!(tree.visible_panes(), vec![1, 2]);
        assert_eq!(tree.panes(), vec![1, 2, 3]);
        // Splitting a hidden member keeps it hidden.
        assert!(tree.split(3, 4, Direction::Down, 0.35));
        assert_eq!(tree.visible_panes(), vec![1, 2]);
        assert_eq!(tree.stack_of(4), Some("repos"));
        tree.find_stack_mut("repos").unwrap().cycle(1);
        assert_eq!(tree.visible_panes(), vec![1, 3, 4]);
        assert_eq!(tree.neighbor(1, Direction::Right), Some(3));
        tree.find_stack_mut("repos").unwrap().show_member(2);
        assert_eq!(tree.visible_panes(), vec![1, 2]);
        // Removing the shown member shows its neighbour.
        let mut tree = tree.without(2).unwrap();
        assert_eq!(tree.visible_panes(), vec![1, 3, 4]);
        assert_eq!(tree.stacks(), vec![("repos".into(), vec![vec![3, 4]], 0)]);
        tree = tree.without(3).unwrap().without(4).unwrap();
        assert_eq!(tree, Node::Leaf(1));
    }

    #[test]
    fn dividers_move_by_path_and_by_pane() {
        // 1 left; 2 over 3 on the right.
        let mut tree = Node::Leaf(1);
        tree.split(1, 2, Direction::Right, 0.5);
        tree.split(2, 3, Direction::Down, 0.5);
        let ratio = |tree: &mut Node, path: &[bool]| match tree.split_at_mut(path) {
            Some(Node::Split { ratio, .. }) => *ratio,
            _ => panic!("no split at {path:?}"),
        };
        // From pane 3, a vertical move takes the inner split, a horizontal
        // one the outer split.
        assert!(tree.move_divider(3, Axis::Column, -0.1));
        assert!((ratio(&mut tree, &[true]) - 0.4).abs() < 1e-6);
        assert!(tree.move_divider(3, Axis::Row, 0.2));
        assert!((ratio(&mut tree, &[]) - 0.7).abs() < 1e-6);
        // Pane 1 has no vertical divider.
        assert!(!tree.move_divider(1, Axis::Column, 0.1));
        tree.split_at_mut(&[]).unwrap().set_ratio(2.0);
        assert!((ratio(&mut tree, &[]) - 0.95).abs() < 1e-6);
    }
}
