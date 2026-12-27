//! Modifier + mouse dragging (i3's `floating_modifier`).
//! The event source is macOS-only; elsewhere these types are only exercised by tests.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Modifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub cmd: bool,
}

impl FromStr for Modifiers {
    type Err = String;
    /// `"alt"`, `"cmd+shift"`, `"ctrl,alt"` ...
    fn from_str(s: &str) -> Result<Self, String> {
        let mut m = Modifiers::default();
        for part in s.split(|c: char| c == '+' || c == ',' || c.is_whitespace()).filter(|p| !p.is_empty()) {
            match part.to_ascii_lowercase().as_str() {
                "shift" => m.shift = true,
                "ctrl" | "control" => m.ctrl = true,
                "alt" | "option" | "opt" => m.alt = true,
                "cmd" | "command" | "super" | "meta" => m.cmd = true,
                other => return Err(format!("unknown modifier '{other}' (shift|ctrl|alt|cmd)")),
            }
        }
        if m == Modifiers::default() {
            return Err("at least one modifier is required".into());
        }
        Ok(m)
    }
}

/// Where the pointer is and whether the primary button is held (polled state,
/// as opposed to the event stream used for modifier dragging).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pointer {
    pub x: f64,
    pub y: f64,
    pub left_down: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
}

impl FromStr for MouseButton {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "left" => Ok(Self::Left),
            "right" => Ok(Self::Right),
            _ => Err(format!("invalid button '{s}' (left|right)")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragAction {
    Move,
    Resize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MousePhase {
    Press,
    Drag,
    Release,
    /// The release will never arrive: forget the drag.
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MouseEvent {
    pub phase: MousePhase,
    pub action: DragAction,
    /// Global screen coordinates (same space as window frames).
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, Copy)]
pub struct MouseSettings {
    pub enabled: bool,
    pub modifiers: Modifiers,
    pub move_button: MouseButton,
    pub resize_button: MouseButton,
}

impl Default for MouseSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            modifiers: Modifiers { alt: true, ..Default::default() },
            move_button: MouseButton::Left,
            resize_button: MouseButton::Right,
        }
    }
}

impl MouseSettings {
    pub fn action_for(&self, b: MouseButton) -> Option<DragAction> {
        if b == self.move_button {
            Some(DragAction::Move)
        } else if b == self.resize_button {
            Some(DragAction::Resize)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_modifiers() {
        let m: Modifiers = "cmd+Shift".parse().unwrap();
        assert!(m.cmd && m.shift && !m.alt && !m.ctrl);
        assert!("option".parse::<Modifiers>().unwrap().alt);
        assert!("".parse::<Modifiers>().is_err());
        assert!("hyper".parse::<Modifiers>().is_err());
    }
}
