//! i3-style container tree. A node is a window, an (optionally empty)
//! predefined *slot*, or a container that arranges its children either by
//! splitting the area according to weights, or as an *accordion*.
//!
//! Slots keep the shape of a predefined layout stable: an empty slot takes no
//! space (its siblings share the room), and a window that later fills it gets
//! its original share back.

use super::geometry::{ContainerLayout, Orientation, Rect};
use super::window::WindowId;

pub type SlotId = u32;

/// Which border of a window is being moved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Before,
    After,
}

#[allow(dead_code)]
pub const DEFAULT_ACCORDION_PAD: f64 = 30.0;
const MIN_WEIGHT: f64 = 0.08;

#[derive(Debug, Clone)]
pub enum Node {
    Window(WindowId),
    Slot(SlotId),
    Container(Container),
}

impl Node {
    fn contains(&self, id: WindowId) -> bool {
        match self {
            Node::Window(w) => *w == id,
            Node::Slot(_) => false,
            Node::Container(c) => c.contains(id),
        }
    }
    /// Takes up space: holds at least one window.
    fn occupied(&self) -> bool {
        match self {
            Node::Window(_) => true,
            Node::Slot(_) => false,
            Node::Container(c) => c.occupied(),
        }
    }
}

/// Blueprint for building a tree (used by predefined layouts).
#[derive(Debug, Clone)]
pub enum Template {
    Slot(SlotId),
    Container { layout: ContainerLayout, children: Vec<(Template, f64)> },
}

#[derive(Debug, Clone)]
pub struct Container {
    pub orientation: Orientation,
    pub accordion: bool,
    pub children: Vec<Node>,
    /// Relative shares, same length as `children` (normalised to sum 1).
    pub weights: Vec<f64>,
}

impl Container {
    fn new(orientation: Orientation) -> Self {
        Self { orientation, accordion: false, children: vec![], weights: vec![] }
    }

    fn normalize(&mut self) {
        let n = self.weights.len();
        if n == 0 {
            return;
        }
        let sum: f64 = self.weights.iter().sum();
        if sum <= f64::EPSILON {
            self.weights = vec![1.0 / n as f64; n];
        } else {
            self.weights.iter_mut().for_each(|w| *w /= sum);
        }
    }

    fn insert_at(&mut self, idx: usize, node: Node) {
        let share = 1.0 / (self.children.len() as f64 + 1.0);
        self.weights.iter_mut().for_each(|w| *w *= 1.0 - share);
        self.children.insert(idx, node);
        self.weights.insert(idx, share);
        self.normalize();
    }

    fn remove_at(&mut self, idx: usize) {
        self.children.remove(idx);
        self.weights.remove(idx);
        self.normalize();
    }

    fn contains(&self, id: WindowId) -> bool {
        self.children.iter().any(|c| c.contains(id))
    }

    fn occupied(&self) -> bool {
        self.children.iter().any(Node::occupied)
    }

    fn insert_near(&mut self, target: WindowId, new: WindowId, split: Option<Orientation>) -> bool {
        self.insert_beside(target, new, split, false)
    }

    /// Inserts `new` next to `target`: after it, or before it when `before`.
    fn insert_beside(&mut self, target: WindowId, new: WindowId, split: Option<Orientation>, before: bool) -> bool {
        for i in 0..self.children.len() {
            if matches!(self.children[i], Node::Window(w) if w == target) {
                let want = split.unwrap_or(self.orientation);
                if self.children.len() == 1 {
                    self.orientation = want;
                }
                if self.orientation == want {
                    self.insert_at(if before { i } else { i + 1 }, Node::Window(new));
                } else {
                    let mut c = Container::new(want);
                    c.children = if before {
                        vec![Node::Window(new), Node::Window(target)]
                    } else {
                        vec![Node::Window(target), Node::Window(new)]
                    };
                    c.weights = vec![0.5, 0.5];
                    self.children[i] = Node::Container(c);
                }
                return true;
            }
            if let Node::Container(c) = &mut self.children[i] {
                if c.insert_beside(target, new, split, before) {
                    return true;
                }
            }
        }
        false
    }

    /// Like `insert_beside`, but an accordion counts as one unit: `new` goes
    /// beside the whole stack that holds `target`, never into it.
    fn split_around(&mut self, target: WindowId, new: WindowId, want: Orientation, before: bool) -> bool {
        let Some(i) = self.children.iter().position(|c| c.contains(target)) else { return false };
        if let Node::Container(c) = &mut self.children[i] {
            if !c.accordion {
                return c.split_around(target, new, want, before);
            }
        }
        if self.children.len() == 1 {
            self.orientation = want;
        }
        if self.orientation == want {
            self.insert_at(if before { i } else { i + 1 }, Node::Window(new));
        } else {
            let unit = std::mem::replace(&mut self.children[i], Node::Window(new));
            let mut c = Container::new(want);
            c.children = vec![unit, Node::Window(new)];
            if before {
                c.children.reverse();
            }
            c.weights = vec![0.5, 0.5];
            self.children[i] = Node::Container(c);
        }
        true
    }

    /// The container that directly holds the window.
    fn parent_of(&self, id: WindowId) -> Option<&Container> {
        if self.children.iter().any(|n| matches!(n, Node::Window(w) if *w == id)) {
            return Some(self);
        }
        self.children.iter().find_map(|n| match n {
            Node::Container(c) => c.parent_of(id),
            _ => None,
        })
    }

    /// Puts `new` on the same accordion page stack as `target`, making one if
    /// `target` is not in a stack yet.
    fn stack_onto(&mut self, target: WindowId, new: WindowId) -> bool {
        let Some(i) = self.children.iter().position(|c| c.contains(target)) else { return false };
        if let Node::Container(c) = &mut self.children[i] {
            return c.stack_onto(target, new);
        }
        if self.accordion {
            self.insert_at(i + 1, Node::Window(new));
        } else {
            let mut stack = Container::new(Orientation::Vertical);
            stack.accordion = true;
            stack.children = vec![Node::Window(target), Node::Window(new)];
            stack.weights = vec![0.5, 0.5];
            self.children[i] = Node::Container(stack);
        }
        true
    }

    fn remove(&mut self, id: WindowId) -> bool {
        if let Some(i) = self
            .children
            .iter()
            .position(|n| matches!(n, Node::Window(w) if *w == id))
        {
            self.remove_at(i);
            return true;
        }
        for i in 0..self.children.len() {
            let remaining = match &mut self.children[i] {
                Node::Container(c) => {
                    if !c.remove(id) {
                        continue;
                    }
                    c.children.len()
                }
                _ => continue,
            };
            match remaining {
                0 => self.remove_at(i),
                1 => {
                    // Collapse single-child containers into their parent.
                    if let Node::Container(c) = &mut self.children[i] {
                        let only = c.children.pop().expect("one child");
                        self.children[i] = only;
                    }
                }
                _ => {}
            }
            return true;
        }
        false
    }

    fn fill_slot(&mut self, slot: SlotId, id: WindowId) -> bool {
        for node in &mut self.children {
            if matches!(node, Node::Slot(s) if *s == slot) {
                *node = Node::Window(id);
                return true;
            }
            if let Node::Container(c) = node {
                if c.fill_slot(slot, id) {
                    return true;
                }
            }
        }
        false
    }

    fn vacate(&mut self, id: WindowId, slot: SlotId) -> bool {
        for node in &mut self.children {
            if matches!(node, Node::Window(w) if *w == id) {
                *node = Node::Slot(slot);
                return true;
            }
            if let Node::Container(c) = node {
                if c.vacate(id, slot) {
                    return true;
                }
            }
        }
        false
    }

    /// Equal shares for every child, recursively (widths and heights alike).
    fn balance(&mut self) {
        let n = self.children.len();
        if n > 0 {
            self.weights = vec![1.0 / n as f64; n];
        }
        for c in &mut self.children {
            if let Node::Container(c) = c {
                c.balance();
            }
        }
    }

    fn collect(&self, out: &mut Vec<WindowId>) {
        for c in &self.children {
            match c {
                Node::Window(w) => out.push(*w),
                Node::Slot(_) => {}
                Node::Container(c) => c.collect(out),
            }
        }
    }

    /// Rect of every occupied child (`None` for empty ones).
    fn child_rects(&self, area: Rect, gap: f64, pad: f64) -> Vec<Option<Rect>> {
        let n = self.children.len();
        let mut out = vec![None; n];
        let occ: Vec<usize> = (0..n).filter(|i| self.children[*i].occupied()).collect();
        let m = occ.len();
        if m == 0 {
            return out;
        }
        if self.accordion {
            let k = (m - 1) as f64;
            let extent = match self.orientation {
                Orientation::Horizontal => area.w,
                Orientation::Vertical => area.h,
            };
            let pad = if k > 0.0 { pad.min(extent * 0.4 / k) } else { 0.0 };
            for (j, i) in occ.iter().enumerate() {
                let off = pad * j as f64;
                out[*i] = Some(match self.orientation {
                    Orientation::Horizontal => Rect::new(area.x + off, area.y, (area.w - pad * k).max(1.0), area.h),
                    Orientation::Vertical => Rect::new(area.x, area.y + off, area.w, (area.h - pad * k).max(1.0)),
                });
            }
            return out;
        }
        let wsum: f64 = occ.iter().map(|i| self.weights[*i]).sum();
        let total_gap = gap * (m as f64 - 1.0);
        let mut cursor = match self.orientation {
            Orientation::Horizontal => area.x,
            Orientation::Vertical => area.y,
        };
        for i in occ {
            let share = self.weights[i] / wsum;
            out[i] = Some(match self.orientation {
                Orientation::Horizontal => {
                    let w = (area.w - total_gap).max(m as f64) * share;
                    let r = Rect::new(cursor, area.y, w, area.h);
                    cursor += w + gap;
                    r
                }
                Orientation::Vertical => {
                    let h = (area.h - total_gap).max(m as f64) * share;
                    let r = Rect::new(area.x, cursor, area.w, h);
                    cursor += h + gap;
                    r
                }
            });
        }
        out
    }

    fn layout(&self, area: Rect, gap: f64, pad: f64, out: &mut Vec<(WindowId, Rect)>) {
        let rects = self.child_rects(area, gap, pad);
        for (child, rect) in self.children.iter().zip(rects) {
            let Some(rect) = rect else { continue };
            match child {
                Node::Window(id) => out.push((*id, rect)),
                Node::Slot(_) => {}
                Node::Container(c) => c.layout(rect, gap, pad, out),
            }
        }
    }

    fn rename(&mut self, from: WindowId, to: WindowId) {
        for c in &mut self.children {
            match c {
                Node::Window(w) if *w == from => *w = to,
                Node::Window(_) | Node::Slot(_) => {}
                Node::Container(c) => c.rename(from, to),
            }
        }
    }

    /// Neighbouring occupied child to trade space with.
    fn sibling_of(&self, i: usize) -> Option<usize> {
        (i + 1..self.children.len())
            .find(|j| self.children[*j].occupied())
            .or_else(|| (0..i).rev().find(|j| self.children[*j].occupied()))
    }

    fn occupied_weight(&self) -> f64 {
        self.children.iter().zip(&self.weights).filter(|(c, _)| c.occupied()).map(|(_, w)| *w).sum()
    }

    fn shift_weight(&mut self, i: usize, sib: usize, delta: f64) {
        let min = MIN_WEIGHT * self.occupied_weight();
        let max_d = (self.weights[sib] - min).max(0.0);
        let min_d = (min - self.weights[i]).min(0.0);
        let d = delta.clamp(min_d, max_d);
        self.weights[i] += d;
        self.weights[sib] -= d;
    }

    fn resize(&mut self, id: WindowId, axis: Orientation, delta: f64) -> bool {
        for i in 0..self.children.len() {
            if !self.children[i].contains(id) {
                continue;
            }
            if let Node::Container(c) = &mut self.children[i] {
                if c.resize(id, axis, delta) {
                    return true;
                }
            }
            if self.orientation != axis || self.accordion {
                return false;
            }
            let Some(sib) = self.sibling_of(i) else { return false };
            let wsum = self.occupied_weight();
            self.shift_weight(i, sib, delta * wsum);
            return true;
        }
        false
    }

    /// Like `resize`, but `dpx` is in pixels; `rect` is this container's area.
    fn resize_px(&mut self, id: WindowId, axis: Orientation, dpx: f64, rect: Rect, gap: f64, pad: f64, side: Option<Side>) -> bool {
        let rects = self.child_rects(rect, gap, pad);
        for i in 0..self.children.len() {
            if !self.children[i].contains(id) {
                continue;
            }
            let Some(child_rect) = rects[i] else { return false };
            if let Node::Container(c) = &mut self.children[i] {
                if c.resize_px(id, axis, dpx, child_rect, gap, pad, side) {
                    return true;
                }
            }
            if self.orientation != axis || self.accordion {
                return false;
            }
            let Some(sib) = self.neighbor(i, side) else { return false };
            let occupied = rects.iter().flatten().count() as f64;
            let total = match axis {
                Orientation::Horizontal => rect.w,
                Orientation::Vertical => rect.h,
            } - gap * (occupied - 1.0);
            if total <= 1.0 {
                return false;
            }
            let wsum = self.occupied_weight();
            self.shift_weight(i, sib, dpx / total * wsum);
            return true;
        }
        false
    }

    /// The occupied child on the given side of `i` (default: next, else previous).
    fn neighbor(&self, i: usize, side: Option<Side>) -> Option<usize> {
        match side {
            None => self.sibling_of(i),
            Some(Side::Before) => (0..i).rev().find(|j| self.children[*j].occupied()),
            Some(Side::After) => (i + 1..self.children.len()).find(|j| self.children[*j].occupied()),
        }
    }

    fn toggle_parent(&mut self, id: WindowId) -> bool {
        if self.children.iter().any(|n| matches!(n, Node::Window(w) if *w == id)) {
            if self.children.len() > 1 {
                self.orientation = self.orientation.flipped();
            }
            return true;
        }
        self.children.iter_mut().any(|n| match n {
            Node::Container(c) => c.toggle_parent(id),
            _ => false,
        })
    }

    fn set_parent_layout(&mut self, id: WindowId, layout: ContainerLayout) -> bool {
        if self.children.iter().any(|n| matches!(n, Node::Window(w) if *w == id)) {
            self.orientation = layout.orientation;
            self.accordion = layout.accordion;
            return true;
        }
        self.children.iter_mut().any(|n| match n {
            Node::Container(c) => c.set_parent_layout(id, layout),
            _ => false,
        })
    }
}

fn build(t: &Template) -> Node {
    match t {
        Template::Slot(s) => Node::Slot(*s),
        Template::Container { layout, children } => {
            let mut c = Container::new(layout.orientation);
            c.accordion = layout.accordion;
            for (child, w) in children {
                c.children.push(build(child));
                c.weights.push(*w);
            }
            c.normalize();
            Node::Container(c)
        }
    }
}

#[derive(Debug, Clone)]
pub struct TilingTree {
    root: Container,
}

impl Default for TilingTree {
    fn default() -> Self {
        Self::new()
    }
}

impl TilingTree {
    pub fn new() -> Self {
        Self { root: Container::new(Orientation::Horizontal) }
    }

    pub fn from_template(t: &Template) -> Self {
        match build(t) {
            Node::Container(root) => Self { root },
            other => {
                let mut root = Container::new(Orientation::Horizontal);
                root.children.push(other);
                root.weights.push(1.0);
                Self { root }
            }
        }
    }

    /// No windows (placeholders don't count).
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        !self.root.occupied()
    }

    pub fn contains(&self, id: WindowId) -> bool {
        self.root.contains(id)
    }

    /// Windows in tree (reading) order.
    pub fn windows(&self) -> Vec<WindowId> {
        let mut out = vec![];
        self.root.collect(&mut out);
        out
    }

    /// Inserts `new` next to `near` (or at the end of the root when `near` is
    /// `None` / not in this tree). `split` forces the orientation of the pair.
    pub fn insert(&mut self, new: WindowId, near: Option<WindowId>, split: Option<Orientation>) {
        if let Some(t) = near {
            if self.root.insert_near(t, new, split) {
                return;
            }
        }
        let end = self.root.children.len();
        self.root.insert_at(end, Node::Window(new));
    }

    /// i3-style drop: places `new` beside `target` (or beside the accordion
    /// holding it) in the given orientation, before or after it. Returns false
    /// if `target` is not in this tree.
    pub fn insert_beside(&mut self, new: WindowId, target: WindowId, orientation: Orientation, before: bool) -> bool {
        if !self.root.contains(target) {
            return false;
        }
        if !self.root.accordion {
            return self.root.split_around(target, new, orientation, before);
        }
        // The whole tree is one stack: put a split above it.
        let stack = std::mem::replace(&mut self.root, Container::new(orientation));
        self.root.children = vec![Node::Container(stack), Node::Window(new)];
        if before {
            self.root.children.reverse();
        }
        self.root.weights = vec![0.5, 0.5];
        true
    }

    /// Stacks `new` with `target` in an accordion. Returns false if `target`
    /// is not in this tree.
    pub fn stack(&mut self, new: WindowId, target: WindowId) -> bool {
        self.root.stack_onto(target, new)
    }

    /// Are both windows directly in the same accordion?
    pub fn stacked_together(&self, a: WindowId, b: WindowId) -> bool {
        self.root
            .parent_of(a)
            .is_some_and(|p| p.accordion && p.children.iter().any(|n| matches!(n, Node::Window(w) if *w == b)))
    }

    /// Number of windows in the accordion holding `id` (0: not in one).
    pub fn stack_size(&self, id: WindowId) -> usize {
        let Some(stack) = self.root.parent_of(id).filter(|p| p.accordion) else { return 0 };
        let mut windows = vec![];
        stack.collect(&mut windows);
        windows.len()
    }

    pub fn remove(&mut self, id: WindowId) -> bool {
        self.root.remove(id)
    }

    /// Puts `id` into the placeholder `slot`.
    pub fn fill_slot(&mut self, slot: SlotId, id: WindowId) -> bool {
        self.root.fill_slot(slot, id)
    }

    /// Takes `id` out but leaves its placeholder behind, so the layout keeps its shape.
    pub fn vacate(&mut self, id: WindowId, slot: SlotId) -> bool {
        self.root.vacate(id, slot)
    }

    pub fn swap(&mut self, a: WindowId, b: WindowId) {
        const TMP: WindowId = WindowId::MAX;
        self.root.rename(a, TMP);
        self.root.rename(b, a);
        self.root.rename(TMP, b);
    }

    /// Substitutes window `to` for `from` (used for swaps across workspaces).
    pub fn replace(&mut self, from: WindowId, to: WindowId) {
        self.root.rename(from, to);
    }

    #[allow(dead_code)]
    pub fn layout(&self, area: Rect, gap: f64) -> Vec<(WindowId, Rect)> {
        self.layout_with(area, gap, DEFAULT_ACCORDION_PAD)
    }

    pub fn layout_with(&self, area: Rect, gap: f64, accordion_pad: f64) -> Vec<(WindowId, Rect)> {
        let mut out = vec![];
        self.root.layout(area, gap, accordion_pad, &mut out);
        out
    }

    /// Moves the boundary of `id` along `axis` by `delta` (fraction of its container).
    pub fn resize(&mut self, id: WindowId, axis: Orientation, delta: f64) -> bool {
        self.root.resize(id, axis, delta)
    }

    /// Same, but in pixels; `area` is the area the whole tree is laid out in.
    pub fn resize_px(&mut self, id: WindowId, axis: Orientation, dpx: f64, area: Rect, gap: f64, pad: f64, side: Option<Side>) -> bool {
        self.root.resize_px(id, axis, dpx, area, gap, pad, side)
    }

    /// Resets every split to equal shares.
    pub fn balance(&mut self) {
        self.root.balance();
    }

    pub fn toggle_parent(&mut self, id: WindowId) -> bool {
        self.root.toggle_parent(id)
    }

    pub fn set_parent_layout(&mut self, id: WindowId, layout: ContainerLayout) -> bool {
        self.root.set_parent_layout(id, layout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AREA: Rect = Rect::new(0.0, 0.0, 1000.0, 600.0);

    fn rect_of(l: &[(WindowId, Rect)], id: WindowId) -> Rect {
        l.iter().find(|(i, _)| *i == id).unwrap().1
    }

    fn lay(orientation: Orientation, accordion: bool) -> ContainerLayout {
        ContainerLayout { orientation, accordion }
    }

    #[test]
    fn two_windows_split_evenly() {
        let mut t = TilingTree::new();
        t.insert(1, None, None);
        t.insert(2, Some(1), None);
        let l = t.layout(AREA, 0.0);
        assert_eq!(rect_of(&l, 1), Rect::new(0.0, 0.0, 500.0, 600.0));
        assert_eq!(rect_of(&l, 2), Rect::new(500.0, 0.0, 500.0, 600.0));
    }

    #[test]
    fn split_vertical_nests_container() {
        let mut t = TilingTree::new();
        t.insert(1, None, None);
        t.insert(2, Some(1), None);
        t.insert(3, Some(2), Some(Orientation::Vertical));
        let l = t.layout(AREA, 0.0);
        assert_eq!(rect_of(&l, 2), Rect::new(500.0, 0.0, 500.0, 300.0));
        assert_eq!(rect_of(&l, 3), Rect::new(500.0, 300.0, 500.0, 300.0));
    }

    #[test]
    fn remove_collapses_container() {
        let mut t = TilingTree::new();
        t.insert(1, None, None);
        t.insert(2, Some(1), None);
        t.insert(3, Some(2), Some(Orientation::Vertical));
        assert!(t.remove(3));
        let l = t.layout(AREA, 0.0);
        assert_eq!(rect_of(&l, 2), Rect::new(500.0, 0.0, 500.0, 600.0));
        assert!(t.remove(1) && t.remove(2));
        assert!(t.is_empty());
    }

    #[test]
    fn gaps_are_applied() {
        let mut t = TilingTree::new();
        t.insert(1, None, None);
        t.insert(2, Some(1), None);
        let l = t.layout(AREA, 10.0);
        assert_eq!(rect_of(&l, 1).w, 495.0);
        assert_eq!(rect_of(&l, 2).x, 505.0);
    }

    #[test]
    fn resize_and_swap() {
        let mut t = TilingTree::new();
        t.insert(1, None, None);
        t.insert(2, Some(1), None);
        assert!(t.resize(1, Orientation::Horizontal, 0.1));
        let l = t.layout(AREA, 0.0);
        assert!((rect_of(&l, 1).w - 600.0).abs() < 1e-6);
        t.swap(1, 2);
        let l = t.layout(AREA, 0.0);
        assert_eq!(rect_of(&l, 2).x, 0.0);
    }

    #[test]
    fn flip_changes_orientation() {
        let mut t = TilingTree::new();
        t.insert(1, None, None);
        t.insert(2, Some(1), None);
        assert!(t.toggle_parent(1));
        let l = t.layout(AREA, 0.0);
        assert_eq!(rect_of(&l, 2).y, 300.0);
    }

    #[test]
    fn accordion_overlaps_with_padding() {
        let mut t = TilingTree::new();
        for id in 1..=3 {
            t.insert(id, if id == 1 { None } else { Some(id - 1) }, None);
        }
        assert!(t.set_parent_layout(2, lay(Orientation::Horizontal, true)));
        let l = t.layout_with(AREA, 8.0, 30.0);
        for (i, id) in [1, 2, 3].iter().enumerate() {
            let r = rect_of(&l, *id);
            assert_eq!(r.x, 30.0 * i as f64);
            assert_eq!(r.w, 940.0);
            assert_eq!(r.h, 600.0);
        }
    }

    #[test]
    fn slots_collapse_and_restore_shares() {
        // [ slot1 (2/3) | vertical( slot2, slot3 ) (1/3) ]
        let tpl = Template::Container {
            layout: lay(Orientation::Horizontal, false),
            children: vec![
                (Template::Slot(1), 2.0 / 3.0),
                (
                    Template::Container {
                        layout: lay(Orientation::Vertical, false),
                        children: vec![(Template::Slot(2), 0.5), (Template::Slot(3), 0.5)],
                    },
                    1.0 / 3.0,
                ),
            ],
        };
        let mut t = TilingTree::from_template(&tpl);
        assert!(t.layout(AREA, 0.0).is_empty());

        assert!(t.fill_slot(1, 10));
        assert_eq!(rect_of(&t.layout(AREA, 0.0), 10), AREA, "alone it takes everything");

        assert!(t.fill_slot(2, 11));
        let l = t.layout(AREA, 0.0);
        assert!((rect_of(&l, 10).w - 2000.0 / 3.0).abs() < 1e-6);
        assert!((rect_of(&l, 11).w - 1000.0 / 3.0).abs() < 1e-6);
        assert_eq!(rect_of(&l, 11).h, 600.0, "slot3 empty: slot2 gets the full height");

        assert!(t.fill_slot(3, 12));
        assert_eq!(rect_of(&t.layout(AREA, 0.0), 12).h, 300.0);

        assert!(t.vacate(11, 2));
        assert_eq!(rect_of(&t.layout(AREA, 0.0), 12).h, 600.0);
        assert_eq!(t.windows(), vec![10, 12]);
    }

    #[test]
    fn insert_beside_places_before_or_after() {
        let mut t = TilingTree::new();
        t.insert(1, None, None);
        t.insert(2, Some(1), None);
        assert!(t.insert_beside(3, 2, Orientation::Horizontal, true));
        assert_eq!(t.windows(), vec![1, 3, 2]);
        assert!(t.insert_beside(4, 1, Orientation::Vertical, false));
        let l = t.layout(AREA, 0.0);
        assert_eq!(rect_of(&l, 1).h, 300.0);
        assert_eq!(rect_of(&l, 4).y, 300.0);
        assert!(!t.insert_beside(9, 77, Orientation::Horizontal, false));
    }

    #[test]
    fn insert_beside_splits_around_an_accordion() {
        for windows in [1, 2] {
            let mut t = TilingTree::new();
            for id in 1..=windows {
                t.insert(id, if id == 1 { None } else { Some(id - 1) }, None);
            }
            assert!(t.set_parent_layout(1, lay(Orientation::Vertical, true)));
            assert!(t.insert_beside(9, 1, Orientation::Vertical, true));
            let l = t.layout_with(AREA, 0.0, 0.0);
            assert_eq!(rect_of(&l, 9), Rect::new(0.0, 0.0, 1000.0, 300.0));
            for id in 1..=windows {
                assert_eq!(rect_of(&l, id), Rect::new(0.0, 300.0, 1000.0, 300.0), "stack of {windows}");
            }
        }
    }

    #[test]
    fn stack_makes_an_accordion_and_then_joins_it() {
        let mut t = TilingTree::new();
        t.insert(1, None, None);
        t.insert(2, Some(1), None);
        assert!(t.stack(3, 2));
        assert!(t.stacked_together(2, 3) && !t.stacked_together(1, 2));
        assert!(t.stack(4, 2));
        assert_eq!((t.stack_size(4), t.stack_size(1)), (3, 0));
        let l = t.layout_with(AREA, 0.0, 0.0);
        assert_eq!(rect_of(&l, 1), Rect::new(0.0, 0.0, 500.0, 600.0));
        for id in 2..=4 {
            assert_eq!(rect_of(&l, id), Rect::new(500.0, 0.0, 500.0, 600.0));
        }
        assert!(!t.stack(9, 77));
    }

    #[test]
    fn balance_equalizes_widths_and_heights() {
        let mut t = TilingTree::new();
        for id in 1..=3 {
            t.insert(id, if id == 1 { None } else { Some(id - 1) }, None);
        }
        t.insert(4, Some(3), Some(Orientation::Vertical)); // 3 over 4 in the last column
        assert!(t.resize(1, Orientation::Horizontal, 0.2));
        assert!(t.resize(3, Orientation::Vertical, 0.25));
        t.balance();
        let l = t.layout(AREA, 0.0);
        for id in 1..=3 {
            assert!((rect_of(&l, id).w - 1000.0 / 3.0).abs() < 1e-6, "width of {id}");
        }
        assert!((rect_of(&l, 3).h - 300.0).abs() < 1e-6, "height of 3");
        assert!((rect_of(&l, 4).h - 300.0).abs() < 1e-6, "height of 4");
    }

    #[test]
    fn vertical_borders_resize_height_like_horizontal_ones_resize_width() {
        // [ 1 | ( 2 over 3 over 4 ) ]
        let mut t = TilingTree::new();
        t.insert(1, None, None);
        t.insert(2, Some(1), None);
        t.insert(3, Some(2), Some(Orientation::Vertical));
        t.insert(4, Some(3), None);
        let h = |t: &TilingTree, id| rect_of(&t.layout(AREA, 0.0), id).h;
        assert!((h(&t, 3) - 200.0).abs() < 1e-6);
        // bottom border of 3 pulled down 50px: 3 grows, 4 (below) gives way, 2 untouched
        assert!(t.resize_px(3, Orientation::Vertical, 50.0, AREA, 0.0, 30.0, Some(Side::After)));
        assert!((h(&t, 3) - 250.0).abs() < 1e-6 && (h(&t, 4) - 150.0).abs() < 1e-6 && (h(&t, 2) - 200.0).abs() < 1e-6);
        // top border of 3 pulled up 40px: 3 grows, 2 (above) gives way
        assert!(t.resize_px(3, Orientation::Vertical, 40.0, AREA, 0.0, 30.0, Some(Side::Before)));
        assert!((h(&t, 3) - 290.0).abs() < 1e-6 && (h(&t, 2) - 160.0).abs() < 1e-6 && (h(&t, 4) - 150.0).abs() < 1e-6);
        // the outer edges of the column have nothing to trade with
        assert!(!t.resize_px(2, Orientation::Vertical, 10.0, AREA, 0.0, 30.0, Some(Side::Before)));
        assert!(!t.resize_px(4, Orientation::Vertical, 10.0, AREA, 0.0, 30.0, Some(Side::After)));
        // window 1 sits alone in its column: no vertical neighbour at all
        assert!(!t.resize_px(1, Orientation::Vertical, 10.0, AREA, 0.0, 30.0, None));
    }

    #[test]
    fn resize_px_can_target_a_border() {
        let mut t = TilingTree::new();
        for id in 1..=3 {
            t.insert(id, if id == 1 { None } else { Some(id - 1) }, None);
        }
        // middle window: drag its LEFT border 100px left -> grows at the expense of window 1
        assert!(t.resize_px(2, Orientation::Horizontal, 100.0, AREA, 0.0, 30.0, Some(Side::Before)));
        let l = t.layout(AREA, 0.0);
        assert!((rect_of(&l, 1).w - (1000.0 / 3.0 - 100.0)).abs() < 1e-6);
        assert!((rect_of(&l, 2).w - (1000.0 / 3.0 + 100.0)).abs() < 1e-6);
        assert!((rect_of(&l, 3).w - 1000.0 / 3.0).abs() < 1e-6, "right neighbour untouched");
        // window 1 has nothing on its left
        assert!(!t.resize_px(1, Orientation::Horizontal, 10.0, AREA, 0.0, 30.0, Some(Side::Before)));
    }

    #[test]
    fn resize_px_changes_shares() {
        let mut t = TilingTree::new();
        t.insert(1, None, None);
        t.insert(2, Some(1), None);
        assert!(t.resize_px(1, Orientation::Horizontal, 100.0, AREA, 0.0, 30.0, None));
        let l = t.layout(AREA, 0.0);
        assert!((rect_of(&l, 1).w - 600.0).abs() < 1e-6);
        assert!((rect_of(&l, 2).w - 400.0).abs() < 1e-6);
        // wrong axis for a flat horizontal tree
        assert!(!t.resize_px(1, Orientation::Vertical, 50.0, AREA, 0.0, 30.0, None));
    }
}
