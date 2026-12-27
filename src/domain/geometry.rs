use std::str::FromStr;

use serde::{Deserialize, Serialize};

use super::window::WindowId;

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    pub const fn new(x: f64, y: f64, w: f64, h: f64) -> Self {
        Self { x, y, w, h }
    }
    pub fn right(&self) -> f64 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f64 {
        self.y + self.h
    }
    pub fn center(&self) -> (f64, f64) {
        (self.x + self.w / 2.0, self.y + self.h / 2.0)
    }
    /// Shrinks the rect by the given insets (never below 1x1).
    pub fn inset(&self, left: f64, top: f64, right: f64, bottom: f64) -> Rect {
        Rect::new(
            self.x + left,
            self.y + top,
            (self.w - left - right).max(1.0),
            (self.h - top - bottom).max(1.0),
        )
    }
    /// From window coordinates (origin top-left of the primary display, y down)
    /// to Cocoa's (origin bottom-left of the primary display, y up). Holds for
    /// every monitor, wherever it sits relative to the primary one.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn to_cocoa(&self, primary_height: f64) -> Rect {
        Rect::new(self.x, primary_height - self.bottom(), self.w, self.h)
    }
    /// True when every edge is within `tol` pixels of `other`.
    pub fn approx_eq(&self, other: &Rect, tol: f64) -> bool {
        (self.x - other.x).abs() <= tol
            && (self.y - other.y).abs() <= tol
            && (self.w - other.w).abs() <= tol
            && (self.h - other.h).abs() <= tol
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

impl FromStr for Direction {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "left" | "h" => Ok(Self::Left),
            "right" | "l" => Ok(Self::Right),
            "up" | "k" => Ok(Self::Up),
            "down" | "j" => Ok(Self::Down),
            _ => Err(format!("invalid direction '{s}' (left|right|up|down)")),
        }
    }
}

/// `Horizontal`: children are laid out side by side (i3 "splith").
/// `Vertical`: children are stacked (i3 "splitv").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Orientation {
    Horizontal,
    Vertical,
}

impl Orientation {
    pub fn flipped(self) -> Self {
        match self {
            Self::Horizontal => Self::Vertical,
            Self::Vertical => Self::Horizontal,
        }
    }
}

impl FromStr for Orientation {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "horizontal" | "h" => Ok(Self::Horizontal),
            "vertical" | "v" => Ok(Self::Vertical),
            _ => Err(format!("invalid orientation '{s}' (horizontal|vertical)")),
        }
    }
}

/// How a container arranges its children.
///
/// * `horizontal` (left/right) and `vertical` (top/bottom) split the space.
/// * `accordion-*` stacks all children on top of each other, offset by a small
///   padding so every window stays reachable (focused one is raised).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerLayout {
    pub orientation: Orientation,
    pub accordion: bool,
}

impl FromStr for ContainerLayout {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        let (orientation, accordion) = match s.trim().to_ascii_lowercase().as_str() {
            "horizontal" | "h" | "left-right" | "splith" => (Orientation::Horizontal, false),
            "vertical" | "v" | "top-bottom" | "splitv" => (Orientation::Vertical, false),
            "accordion-horizontal" | "accordion-h" | "h-accordion" => (Orientation::Horizontal, true),
            "accordion-vertical" | "accordion-v" | "v-accordion" | "stacking" | "stacked" => {
                (Orientation::Vertical, true)
            }
            other => {
                return Err(format!(
                    "invalid layout '{other}' (horizontal | vertical | accordion-horizontal | accordion-vertical)"
                ))
            }
        };
        Ok(Self { orientation, accordion })
    }
}

fn overlap(a0: f64, a1: f64, b0: f64, b1: f64) -> f64 {
    (a1.min(b1) - a0.max(b0)).max(0.0)
}

/// Finds the window adjacent to `from` in direction `dir`, using laid-out rects.
pub fn neighbor(rects: &[(WindowId, Rect)], from: WindowId, dir: Direction) -> Option<WindowId> {
    let cur = rects.iter().find(|(id, _)| *id == from)?.1;
    let (cx, cy) = cur.center();
    const EPS: f64 = 1.0;

    rects
        .iter()
        .filter(|(id, _)| *id != from)
        .filter_map(|(id, r)| {
            let (ahead, ov, dist) = match dir {
                Direction::Right => (
                    r.x >= cur.right() - EPS,
                    overlap(cur.y, cur.bottom(), r.y, r.bottom()),
                    r.x - cur.right(),
                ),
                Direction::Left => (
                    r.right() <= cur.x + EPS,
                    overlap(cur.y, cur.bottom(), r.y, r.bottom()),
                    cur.x - r.right(),
                ),
                Direction::Down => (
                    r.y >= cur.bottom() - EPS,
                    overlap(cur.x, cur.right(), r.x, r.right()),
                    r.y - cur.bottom(),
                ),
                Direction::Up => (
                    r.bottom() <= cur.y + EPS,
                    overlap(cur.x, cur.right(), r.x, r.right()),
                    cur.y - r.bottom(),
                ),
            };
            let (rx, ry) = r.center();
            // Accordion windows cover each other, so compare their offset instead.
            let shared = overlap(cur.x, cur.right(), r.x, r.right()) * overlap(cur.y, cur.bottom(), r.y, r.bottom());
            let stacked = shared > 0.5 * (cur.w * cur.h).min(r.w * r.h);
            let (ahead, dist) = if stacked {
                let offset = match dir {
                    Direction::Right => rx - cx,
                    Direction::Left => cx - rx,
                    Direction::Down => ry - cy,
                    Direction::Up => cy - ry,
                };
                // Same frame (padding 0): fall back to list order.
                let pos = |w: WindowId| rects.iter().position(|(i, _)| *i == w);
                let later = pos(*id) > pos(from);
                let tied = offset.abs() <= EPS
                    && match dir {
                        Direction::Down => later,
                        Direction::Up => !later,
                        _ => false,
                    };
                (offset > EPS || tied, 0.0)
            } else {
                (ahead, dist)
            };
            if ahead && ov > 0.0 {
                let center_dist = (rx - cx).hypot(ry - cy);
                let pos = |w: WindowId| rects.iter().position(|(i, _)| *i == w).unwrap_or(0);
                Some((*id, dist.max(0.0), center_dist, pos(*id).abs_diff(pos(from))))
            } else {
                None
            }
        })
        .min_by(|a, b| a.1.total_cmp(&b.1).then(a.2.total_cmp(&b.2)).then(a.3.cmp(&b.3)))
        .map(|t| t.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_to_cocoa_on_both_monitors() {
        // 2560x1440 main, 1440x900 to its right and 163 lower
        assert_eq!(Rect::new(0.0, 0.0, 2560.0, 1440.0).to_cocoa(1440.0), Rect::new(0.0, 0.0, 2560.0, 1440.0));
        assert_eq!(Rect::new(8.0, 8.0, 100.0, 50.0).to_cocoa(1440.0), Rect::new(8.0, 1382.0, 100.0, 50.0));
        assert_eq!(Rect::new(2560.0, 163.0, 1440.0, 900.0).to_cocoa(1440.0), Rect::new(2560.0, 377.0, 1440.0, 900.0));
    }

    #[test]
    fn neighbor_picks_adjacent() {
        let rects = vec![
            (1, Rect::new(0.0, 0.0, 100.0, 100.0)),
            (2, Rect::new(100.0, 0.0, 100.0, 50.0)),
            (3, Rect::new(100.0, 50.0, 100.0, 50.0)),
        ];
        assert_eq!(neighbor(&rects, 1, Direction::Right), Some(2));
        assert_eq!(neighbor(&rects, 2, Direction::Down), Some(3));
        assert_eq!(neighbor(&rects, 3, Direction::Left), Some(1));
        assert_eq!(neighbor(&rects, 1, Direction::Left), None);
    }

    #[test]
    fn neighbor_steps_through_an_accordion() {
        let rects = vec![
            (1, Rect::new(0.0, 0.0, 100.0, 270.0)),
            (2, Rect::new(0.0, 30.0, 100.0, 270.0)),
        ];
        assert_eq!(neighbor(&rects, 1, Direction::Down), Some(2));
        assert_eq!(neighbor(&rects, 2, Direction::Up), Some(1));
        assert_eq!(neighbor(&rects, 2, Direction::Down), None); // focus_dir wraps to 1
    }
}
