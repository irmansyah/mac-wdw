//! Where a dragged tiled window lands. Pure: the drop (and later its preview)
//! goes through [`plan_drop`] and [`apply`], so the two cannot disagree.

use super::geometry::{Direction, Orientation, Rect};
use super::monitor::MonitorId;
use super::window::WindowId;
use super::workspace::Workspace;

/// Share of the target, from each side, that splits it.
const EDGE: f64 = 0.20;
/// Width and height of the central zone, as a share of the target.
const CENTER: f64 = 0.30;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Zone {
    Edge(Direction),
    Center,
    Rest,
}

/// The zone of `frame` that the point is in. In a corner the nearer edge wins.
pub fn zone_at(frame: Rect, x: f64, y: f64) -> Zone {
    let (fx, fy) = ((x - frame.x) / frame.w.max(1.0), (y - frame.y) / frame.h.max(1.0));
    let (dist, side) = [(fx, Direction::Left), (1.0 - fx, Direction::Right), (fy, Direction::Up), (1.0 - fy, Direction::Down)]
        .into_iter()
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .expect("four edges");
    if dist < EDGE {
        Zone::Edge(side)
    } else if (fx - 0.5).abs() <= CENTER / 2.0 && (fy - 0.5).abs() <= CENTER / 2.0 {
        Zone::Center
    } else {
        Zone::Rest
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum DropAction {
    Swap { target: WindowId },
    Split { target: WindowId, side: Direction },
    /// Share an accordion with the target.
    Stack { target: WindowId },
    /// Join the (empty) workspace of another monitor.
    MoveTo { workspace: String },
    /// Back to where it was.
    Return,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DropPlan {
    pub action: DropAction,
    /// Monitor the window ends up on.
    pub monitor: MonitorId,
    /// Frame the window ends up with.
    pub rect: Rect,
    pub label: String,
}

/// What the overlay shows while a tiled window is being dragged.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub struct Preview {
    /// Screen coordinates, top-left origin (like window frames).
    pub rect: Rect,
    pub label: String,
}

/// An sRGB color, components from 0 to 1.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub struct Color {
    pub r: f64,
    pub g: f64,
    pub b: f64,
    pub a: f64,
}

impl std::str::FromStr for Color {
    type Err = String;
    /// `"#RRGGBB"` or `"#RRGGBBAA"`.
    fn from_str(s: &str) -> Result<Self, String> {
        let bad = || format!("invalid color '{s}' (\"#RRGGBB\" or \"#RRGGBBAA\")");
        let hex = s.strip_prefix('#').ok_or_else(bad)?;
        if !matches!(hex.len(), 6 | 8) || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(bad());
        }
        let part = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).map(|v| v as f64 / 255.0).map_err(|_| bad());
        Ok(Self { r: part(0)?, g: part(2)?, b: part(4)?, a: if hex.len() == 8 { part(6)? } else { 1.0 } })
    }
}

/// Colors of the drop preview overlay.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub struct PreviewStyle {
    pub fill: Color,
    pub border: Color,
    pub text: Color,
    /// Background behind the label.
    pub label: Color,
}

/// The window being dragged.
pub struct Dragged {
    pub id: WindowId,
    pub app: String,
    pub app_id: String,
    pub title: String,
}

/// One monitor and the workspace it shows.
pub struct Screen<'a> {
    pub monitor: MonitorId,
    pub frame: Rect,
    /// The frame minus the outer gaps.
    pub area: Rect,
    pub gap: f64,
    pub workspace: &'a Workspace,
}

pub struct Scene<'a> {
    pub screens: Vec<Screen<'a>>,
    /// Visible tiled windows as they are now, topmost first.
    pub tiles: Vec<(WindowId, Rect)>,
    pub accordion_pad: f64,
    pub min_tile: (f64, f64),
}

struct Outcome {
    monitor: MonitorId,
    rect: Rect,
    after: Vec<(WindowId, Rect)>,
    /// Windows in the accordion the dragged one ends up in.
    stack: usize,
}

impl Scene<'_> {
    fn layout(&self, screen: &Screen, workspace: &Workspace) -> Vec<(WindowId, Rect)> {
        workspace.tree.layout_with(screen.area, screen.gap, self.accordion_pad)
    }

    /// Every tiled window's frame as the layout has it now.
    fn current(&self) -> Vec<(WindowId, Rect)> {
        self.screens.iter().flat_map(|s| self.layout(s, s.workspace)).collect()
    }

    /// What the screens would look like after `action`.
    fn outcome(&self, dragged: &Dragged, action: &DropAction) -> Option<Outcome> {
        let mut spaces: Vec<Workspace> = self.screens.iter().map(|s| s.workspace.clone()).collect();
        apply(&mut spaces, dragged, action);
        let i = spaces.iter().position(|w| w.tree.contains(dragged.id))?;
        let after = self.layout(&self.screens[i], &spaces[i]);
        let rect = after.iter().find(|(id, _)| *id == dragged.id)?.1;
        let stack = spaces[i].tree.stack_size(dragged.id);
        Some(Outcome { monitor: self.screens[i].monitor, rect, after, stack })
    }

    /// Would any window shrink below the minimum?
    fn too_small(&self, after: &[(WindowId, Rect)]) -> bool {
        let before = self.current();
        let (min_w, min_h) = self.min_tile;
        after.iter().any(|(id, new)| {
            before.iter().find(|(i, _)| i == id).is_some_and(|(_, old)| {
                (new.w < min_w && new.w < old.w - 0.5) || (new.h < min_h && new.h < old.h - 0.5)
            })
        })
    }
}

/// Decides what releasing `dragged` at `(x, y)` does. `None` if it is not a
/// tiled window on a visible workspace.
pub fn plan_drop(scene: &Scene, dragged: &Dragged, x: f64, y: f64) -> Option<DropPlan> {
    let home = scene.screens.iter().find(|s| s.workspace.tree.contains(dragged.id))?;
    let under = scene.screens.iter().find(|s| {
        x >= s.frame.x && x < s.frame.right() && y >= s.frame.y && y < s.frame.bottom()
    });
    let tile = scene.tiles.iter().find(|(id, r)| {
        *id != dragged.id && x >= r.x && x < r.right() && y >= r.y && y < r.bottom()
    });

    // Stacking with a window it already shares a stack with changes nothing.
    let stack_with = |target| {
        if home.workspace.tree.stacked_together(dragged.id, target) {
            (DropAction::Return, Some("already stacked"))
        } else {
            (DropAction::Stack { target }, None)
        }
    };
    let mut note = None;
    let mut action = match (tile, under) {
        (Some(&(target, frame)), _) => match zone_at(frame, x, y) {
            Zone::Edge(side) => DropAction::Split { target, side },
            Zone::Center => {
                let (action, why) = stack_with(target);
                note = why;
                action
            }
            Zone::Rest => DropAction::Swap { target },
        },
        (None, Some(s)) if s.monitor != home.monitor && s.workspace.tree.windows().is_empty() => {
            DropAction::MoveTo { workspace: s.workspace.name.clone() }
        }
        _ => DropAction::Return,
    };

    let mut outcome = scene.outcome(dragged, &action)?;
    if let DropAction::Split { target, .. } = action {
        if scene.too_small(&outcome.after) {
            action = stack_with(target).0;
            outcome = scene.outcome(dragged, &action)?;
            note = Some("too small to split");
        }
    }
    let what = match &action {
        DropAction::Swap { .. } => "Swap",
        DropAction::Stack { .. } => "Stack",
        DropAction::Split { side: Direction::Left, .. } => "Split left",
        DropAction::Split { side: Direction::Right, .. } => "Split right",
        DropAction::Split { side: Direction::Up, .. } => "Split above",
        DropAction::Split { side: Direction::Down, .. } => "Split below",
        DropAction::MoveTo { .. } => "Move here",
        DropAction::Return => "Return",
    };
    let count = matches!(action, DropAction::Stack { .. }).then(|| format!("{} windows", outcome.stack));
    let details: Vec<String> = count.into_iter().chain(note.map(String::from)).collect();
    let label = if details.is_empty() { what.to_string() } else { format!("{what} ({})", details.join(", ")) };
    Some(DropPlan { action, monitor: outcome.monitor, rect: outcome.rect, label })
}

/// Performs `action` on the workspace trees.
pub fn apply(spaces: &mut [Workspace], dragged: &Dragged, action: &DropAction) {
    let id = dragged.id;
    let find = |spaces: &[Workspace], id| spaces.iter().position(|w| w.tree.contains(id));
    let Some(from) = find(spaces, id) else { return };
    match action {
        DropAction::Return => {}
        DropAction::Swap { target } => {
            let target = *target;
            let Some(to) = find(spaces, target) else { return };
            let (mine, theirs) = (spaces[from].slot_of.remove(&id), spaces[to].slot_of.remove(&target));
            if from == to {
                spaces[from].tree.swap(id, target);
            } else {
                spaces[from].tree.replace(id, target);
                spaces[to].tree.replace(target, id);
            }
            if let Some(slot) = mine {
                spaces[from].slot_of.insert(target, slot);
            }
            if let Some(slot) = theirs {
                spaces[to].slot_of.insert(id, slot);
            }
        }
        DropAction::Split { target, side } => {
            let target = *target;
            let Some(to) = find(spaces, target).filter(|_| target != id) else { return };
            let (orientation, before) = match side {
                Direction::Left => (Orientation::Horizontal, true),
                Direction::Right => (Orientation::Horizontal, false),
                Direction::Up => (Orientation::Vertical, true),
                Direction::Down => (Orientation::Vertical, false),
            };
            spaces[from].detach(id);
            spaces[to].tree.insert_beside(id, target, orientation, before);
        }
        DropAction::Stack { target } => {
            let target = *target;
            let Some(to) = find(spaces, target).filter(|_| target != id) else { return };
            if from == to && spaces[to].tree.stacked_together(id, target) {
                return;
            }
            spaces[from].detach(id);
            spaces[to].tree.stack(id, target);
        }
        DropAction::MoveTo { workspace } => {
            let Some(to) = spaces.iter().position(|w| &w.name == workspace) else { return };
            spaces[from].detach(id);
            spaces[to].adopt(id, &dragged.app, &dragged.app_id, &dragged.title);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zones() {
        let f = Rect::new(100.0, 100.0, 1000.0, 1000.0);
        let z = |fx: f64, fy: f64| zone_at(f, 100.0 + fx * 1000.0, 100.0 + fy * 1000.0);
        assert_eq!(z(0.10, 0.50), Zone::Edge(Direction::Left));
        assert_eq!(z(0.90, 0.50), Zone::Edge(Direction::Right));
        assert_eq!(z(0.50, 0.10), Zone::Edge(Direction::Up));
        assert_eq!(z(0.50, 0.90), Zone::Edge(Direction::Down));
        assert_eq!(z(0.50, 0.50), Zone::Center);
        assert_eq!(z(0.36, 0.64), Zone::Center);
        assert_eq!(z(0.28, 0.50), Zone::Rest);
        assert_eq!(z(0.50, 0.72), Zone::Rest);
        assert_eq!(z(0.05, 0.15), Zone::Edge(Direction::Left), "corner: nearer edge");
        assert_eq!(z(0.15, 0.05), Zone::Edge(Direction::Up));
    }
}
