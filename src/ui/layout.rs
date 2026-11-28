use crate::render::Rect;
use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize, Deserialize)]
pub struct Pane {
    pub id: u64,
    pub tabs: Vec<u64>,
    pub active: usize,
}
#[derive(Clone)]
pub struct Divider {
    pub path: Vec<bool>,
    pub strip: Rect,
    pub parent: Rect,
    pub down: bool,
}
const GAP: u32 = 2;
/// Smallest pane size, in pixels, that a split keeps when its parent has room for it.
#[derive(Clone, Copy, Default)]
pub struct MinSize {
    pub width: u32,
    pub height: u32,
}
/// Splits `rect` at `ratio`. The cut moves so that the first part is at least `first_min`
/// and the second part at least `second_min` long, when `rect` is long enough for both.
fn children(rect: Rect, down: bool, ratio: f32, first_min: u32, second_min: u32) -> (Rect, Rect) {
    let ratio = ratio.clamp(0.15, 0.85);
    let total = if down { rect.height } else { rect.width };
    let mut cut = (total as f32 * ratio) as u32;
    if total >= first_min + second_min + 2 * GAP {
        cut = cut.clamp(first_min + GAP, total - second_min - GAP);
    }
    if down {
        (
            Rect {
                height: cut.saturating_sub(GAP),
                ..rect
            },
            Rect {
                y: rect.y + (cut + GAP) as i32,
                height: rect.height.saturating_sub(cut + GAP),
                ..rect
            },
        )
    } else {
        (
            Rect {
                width: cut.saturating_sub(GAP),
                ..rect
            },
            Rect {
                x: rect.x + (cut + GAP) as i32,
                width: rect.width.saturating_sub(cut + GAP),
                ..rect
            },
        )
    }
}
/// The parts of a branch in `rect`, with room for the smallest panes of each side when it fits.
fn branch_parts(rect: Rect, down: bool, ratio: f32, first: &Split, second: &Split, min: MinSize) -> (Rect, Rect) {
    let (a, b) = (first.min_extent(down, min), second.min_extent(down, min));
    children(rect, down, ratio, a, b)
}
impl Pane {
    pub fn tab(&self) -> Option<u64> {
        self.tabs.get(self.active).copied()
    }
    pub fn remove(&mut self, tab: u64) {
        let Some(index) = self.tabs.iter().position(|t| *t == tab) else {
            return;
        };
        self.tabs.remove(index);
        // Closing a tab left of the active one must keep the same tab active.
        if index < self.active {
            self.active -= 1;
        }
        self.active = self.active.min(self.tabs.len().saturating_sub(1));
    }
}
#[derive(Clone, Serialize, Deserialize)]
pub enum Split {
    Pane(Pane),
    Branch {
        down: bool,
        ratio: f32,
        first: Box<Split>,
        second: Box<Split>,
    },
}
impl Split {
    pub fn pane(&self, id: u64) -> Option<&Pane> {
        match self {
            Self::Pane(p) if p.id == id => Some(p),
            Self::Pane(_) => None,
            Self::Branch { first, second, .. } => first.pane(id).or_else(|| second.pane(id)),
        }
    }
    pub fn pane_mut(&mut self, id: u64) -> Option<&mut Pane> {
        match self {
            Self::Pane(p) if p.id == id => Some(p),
            Self::Pane(_) => None,
            Self::Branch { first, second, .. } => {
                first.pane_mut(id).or_else(|| second.pane_mut(id))
            }
        }
    }
    /// Pane ids in layout order.
    pub fn pane_ids(&self) -> Vec<u64> {
        match self {
            Self::Pane(p) => vec![p.id],
            Self::Branch { first, second, .. } => {
                let mut ids = first.pane_ids();
                ids.extend(second.pane_ids());
                ids
            }
        }
    }
    /// Splits pane `id`; with `before` the new pane goes left of / above it.
    pub fn split_at(&mut self, id: u64, new: Pane, down: bool, before: bool) -> bool {
        match self {
            Self::Pane(p) if p.id == id => {
                let old = Box::new(Self::Pane(p.clone()));
                let new = Box::new(Self::Pane(new));
                let (first, second) = if before { (new, old) } else { (old, new) };
                *self = Self::Branch { down, ratio: 0.5, first, second };
                true
            }
            Self::Branch { first, second, .. } => {
                first.split_at(id, new.clone(), down, before) || second.split_at(id, new, down, before)
            }
            _ => false,
        }
    }
    pub fn remove_empty(&mut self) {
        if let Self::Branch { first, second, .. } = self {
            first.remove_empty();
            second.remove_empty();
            if matches!(&**first, Self::Pane(p) if p.tabs.is_empty()) {
                *self = (**second).clone();
            } else if matches!(&**second, Self::Pane(p) if p.tabs.is_empty()) {
                *self = (**first).clone();
            }
        }
    }
    /// Smallest height (`down`) or width that keeps every pane of this split at `min`.
    fn min_extent(&self, down: bool, min: MinSize) -> u32 {
        match self {
            Self::Pane(_) => {
                if down {
                    min.height
                } else {
                    min.width
                }
            }
            Self::Branch { down: along, first, second, .. } => {
                let (a, b) = (first.min_extent(down, min), second.min_extent(down, min));
                if *along == down { a + b + 2 * GAP } else { a.max(b) }
            }
        }
    }
    /// Pane rectangles in layout order. Each pane is at least `min` large when `rect` has room.
    pub fn leaves(&self, rect: Rect, min: MinSize, output: &mut Vec<(u64, Rect)>) {
        match self {
            Self::Pane(p) => output.push((p.id, rect)),
            Self::Branch { down, ratio, first, second } => {
                let (a, b) = branch_parts(rect, *down, *ratio, first, second, min);
                first.leaves(a, min, output);
                second.leaves(b, min, output);
            }
        }
    }
    /// Draggable divider strips, each with the path of child choices that leads to its branch.
    /// Uses the same `min` as `leaves`, so the strips lie between the panes.
    pub fn dividers(&self, rect: Rect, min: MinSize, path: &mut Vec<bool>, out: &mut Vec<Divider>) {
        if let Self::Branch { down, ratio, first, second } = self {
            let (a, b) = branch_parts(rect, *down, *ratio, first, second, min);
            let strip = if *down {
                Rect {
                    y: a.y + a.height as i32 - 3,
                    height: b.y.saturating_sub(a.y + a.height as i32) as u32 + 6,
                    ..rect
                }
            } else {
                Rect {
                    x: a.x + a.width as i32 - 3,
                    width: b.x.saturating_sub(a.x + a.width as i32) as u32 + 6,
                    ..rect
                }
            };
            out.push(Divider {
                path: path.clone(),
                strip,
                parent: rect,
                down: *down,
            });
            path.push(false);
            first.dividers(a, min, path, out);
            path.pop();
            path.push(true);
            second.dividers(b, min, path, out);
            path.pop();
        }
    }
    pub fn ratio_mut(&mut self, path: &[bool]) -> Option<&mut f32> {
        match (self, path.split_first()) {
            (Self::Branch { ratio, .. }, None) => Some(ratio),
            (Self::Branch { first, second, .. }, Some((&to_second, rest))) => {
                if to_second { second } else { first }.ratio_mut(rest)
            }
            _ => None,
        }
    }
    pub fn first_pane(&self) -> u64 {
        match self {
            Self::Pane(p) => p.id,
            Self::Branch { first, .. } => first.first_pane(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nested_splits_collapse_without_losing_tabs() {
        let mut tree = Split::Pane(Pane {
            id: 1,
            tabs: vec![10],
            active: 0,
        });
        assert!(tree.split_at(
            1,
            Pane {
                id: 2,
                tabs: vec![20],
                active: 0
            },
            false,
            false
        ));
        assert!(tree.split_at(
            2,
            Pane {
                id: 3,
                tabs: vec![30],
                active: 0
            },
            true,
            false
        ));
        tree.pane_mut(2).unwrap().tabs.clear();
        tree.remove_empty();
        assert!(tree.pane(2).is_none());
        assert_eq!(tree.pane(3).unwrap().tab(), Some(30));
    }
    #[test]
    fn closing_a_left_tab_keeps_the_active_tab() {
        let mut pane = Pane { id: 1, tabs: vec![10, 11, 12], active: 1 };
        pane.remove(10);
        assert_eq!(pane.tab(), Some(11));
        pane.remove(11);
        assert_eq!(pane.tab(), Some(12));
    }
    #[test]
    fn panes_keep_a_minimum_size_when_there_is_room() {
        let pane = |id| Pane { id, tabs: vec![id], active: 0 };
        let mut tree = Split::Pane(pane(1));
        tree.split_at(1, pane(2), true, false);
        tree.split_at(2, pane(3), true, false);
        *tree.ratio_mut(&[]).unwrap() = 0.85;
        let min = MinSize { width: 160, height: 110 };
        let window = Rect { x: 0, y: 0, width: 800, height: 400 };
        let mut leaves = Vec::new();
        tree.leaves(window, min, &mut leaves);
        assert_eq!(leaves.len(), 3);
        for (_, rect) in &leaves {
            assert!(rect.height >= min.height, "{rect:?}");
        }
        // The dividers lie in the gaps between the panes.
        let mut dividers = Vec::new();
        tree.dividers(window, min, &mut Vec::new(), &mut dividers);
        for (divider, pair) in dividers.iter().zip(leaves.windows(2)) {
            let middle = divider.strip.y + divider.strip.height as i32 / 2;
            assert!(pair[0].1.y + pair[0].1.height as i32 <= middle && middle <= pair[1].1.y);
        }
        // Without room for all, the ratio decides and nothing overflows.
        let small = Rect { height: 200, ..window };
        let mut leaves = Vec::new();
        tree.leaves(small, min, &mut leaves);
        let bottom = leaves.iter().map(|(_, r)| r.y + r.height as i32).max().unwrap();
        assert!(bottom <= 200);
        // Side by side, the width counts.
        let mut wide = Split::Pane(pane(1));
        wide.split_at(1, pane(2), false, true);
        *wide.ratio_mut(&[]).unwrap() = 0.15;
        let mut leaves = Vec::new();
        wide.leaves(window, min, &mut leaves);
        assert!(leaves[0].1.width >= min.width);
    }
    #[test]
    fn dividers_resize_by_path() {
        let pane = |id| Pane { id, tabs: vec![id], active: 0 };
        let mut tree = Split::Pane(pane(1));
        tree.split_at(1, pane(2), false, false);
        tree.split_at(2, pane(3), true, false);
        let window = Rect { x: 0, y: 0, width: 1000, height: 600 };
        let mut dividers = Vec::new();
        tree.dividers(window, MinSize::default(), &mut Vec::new(), &mut dividers);
        assert_eq!(dividers.len(), 2);
        let inner = dividers.iter().find(|d| d.down).unwrap();
        assert_eq!(inner.path, vec![true]);
        *tree.ratio_mut(&inner.path).unwrap() = 0.25;
        let mut leaves = Vec::new();
        tree.leaves(window, MinSize::default(), &mut leaves);
        assert!(leaves[1].1.height < leaves[2].1.height);
    }
}
