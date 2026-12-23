//! Monitors (displays) and how commands refer to them.

use std::str::FromStr;

use regex::Regex;
use serde::{Deserialize, Serialize};

use super::geometry::{neighbor, Direction, Rect};

pub type MonitorId = u32;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Monitor {
    pub id: MonitorId,
    pub name: String,
    /// Full bounds in global screen coordinates.
    pub frame: Rect,
    pub main: bool,
}

/// How a command or config entry points at a monitor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MonitorTarget {
    /// The monitor next to the focused one in that direction.
    Direction(Direction),
    Next,
    Prev,
    /// The primary display (the one with the menu bar).
    Main,
    /// 1-based position, ordered left → right (then top → bottom).
    Index(usize),
    /// Regex on the monitor name.
    Name(String),
}

impl FromStr for MonitorTarget {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        let lower = s.trim().to_ascii_lowercase();
        Ok(match lower.as_str() {
            "left" | "right" | "up" | "down" => Self::Direction(lower.parse()?),
            "next" => Self::Next,
            "prev" | "previous" => Self::Prev,
            "main" | "primary" => Self::Main,
            "" => return Err("empty monitor target".into()),
            _ => match lower.parse::<usize>() {
                Ok(0) => return Err("monitor indexes start at 1".into()),
                Ok(n) => Self::Index(n),
                Err(_) => Self::Name(s.trim().to_string()),
            },
        })
    }
}

impl MonitorTarget {
    /// Targets that only make sense relative to the focused monitor.
    pub fn is_relative(&self) -> bool {
        matches!(self, Self::Direction(_) | Self::Next | Self::Prev)
    }
}

/// Monitors ordered left → right, then top → bottom.
pub fn sorted(monitors: &[Monitor]) -> Vec<&Monitor> {
    let mut v: Vec<&Monitor> = monitors.iter().collect();
    v.sort_by(|a, b| a.frame.x.total_cmp(&b.frame.x).then(a.frame.y.total_cmp(&b.frame.y)));
    v
}

pub fn monitor_at(monitors: &[Monitor], x: f64, y: f64) -> Option<&Monitor> {
    monitors
        .iter()
        .find(|m| x >= m.frame.x && x < m.frame.right() && y >= m.frame.y && y < m.frame.bottom())
}

/// Resolves a target to a monitor id; `from` is the focused monitor.
pub fn resolve_monitor(monitors: &[Monitor], target: &MonitorTarget, from: MonitorId) -> Option<MonitorId> {
    let order = sorted(monitors);
    let pos = order.iter().position(|m| m.id == from);
    match target {
        MonitorTarget::Direction(d) => {
            let rects: Vec<_> = monitors.iter().map(|m| (m.id, m.frame)).collect();
            neighbor(&rects, from, *d)
        }
        MonitorTarget::Next => pos.map(|p| order[(p + 1) % order.len()].id),
        MonitorTarget::Prev => pos.map(|p| order[(p + order.len() - 1) % order.len()].id),
        MonitorTarget::Main => monitors.iter().find(|m| m.main).or(order.first().copied()).map(|m| m.id),
        MonitorTarget::Index(n) => order.get(n - 1).map(|m| m.id),
        MonitorTarget::Name(re) => {
            let re = Regex::new(re).ok()?;
            monitors.iter().find(|m| re.is_match(&m.name)).map(|m| m.id)
        }
    }
}

/// Keeps a floating window's frame on `monitor`: unchanged if its centre is
/// already there, otherwise centred on the monitor (size clamped to fit).
pub fn fit_into(frame: Rect, monitor: Rect) -> Rect {
    let (cx, cy) = frame.center();
    if cx >= monitor.x && cx < monitor.right() && cy >= monitor.y && cy < monitor.bottom() {
        return frame;
    }
    let w = frame.w.min(monitor.w);
    let h = frame.h.min(monitor.h);
    Rect::new(monitor.x + (monitor.w - w) / 2.0, monitor.y + (monitor.h - h) / 2.0, w, h)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn two() -> Vec<Monitor> {
        vec![
            Monitor { id: 7, name: "Studio Display".into(), frame: Rect::new(1000.0, 0.0, 800.0, 600.0), main: false },
            Monitor { id: 3, name: "Built-in".into(), frame: Rect::new(0.0, 0.0, 1000.0, 600.0), main: true },
        ]
    }

    #[test]
    fn parses_targets() {
        assert_eq!("right".parse(), Ok(MonitorTarget::Direction(Direction::Right)));
        assert_eq!("2".parse(), Ok(MonitorTarget::Index(2)));
        assert_eq!("main".parse(), Ok(MonitorTarget::Main));
        assert_eq!("Studio.*".parse(), Ok(MonitorTarget::Name("Studio.*".into())));
        assert!("0".parse::<MonitorTarget>().is_err());
    }

    #[test]
    fn resolves_targets() {
        let m = two();
        assert_eq!(resolve_monitor(&m, &MonitorTarget::Main, 7), Some(3));
        assert_eq!(resolve_monitor(&m, &MonitorTarget::Index(2), 3), Some(7)); // ordered by x
        assert_eq!(resolve_monitor(&m, &MonitorTarget::Direction(Direction::Right), 3), Some(7));
        assert_eq!(resolve_monitor(&m, &MonitorTarget::Direction(Direction::Left), 3), None);
        assert_eq!(resolve_monitor(&m, &MonitorTarget::Next, 7), Some(3));
        assert_eq!(resolve_monitor(&m, &MonitorTarget::Name("^Studio".into()), 3), Some(7));
        assert_eq!(monitor_at(&m, 1200.0, 100.0).map(|m| m.id), Some(7));
    }

    #[test]
    fn fits_floating_windows() {
        let mon = Rect::new(1000.0, 0.0, 800.0, 600.0);
        let inside = Rect::new(1100.0, 50.0, 300.0, 200.0);
        assert_eq!(fit_into(inside, mon), inside);
        let outside = Rect::new(10.0, 10.0, 300.0, 200.0);
        assert_eq!(fit_into(outside, mon), Rect::new(1250.0, 200.0, 300.0, 200.0));
    }
}
