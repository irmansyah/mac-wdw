use std::str::FromStr;

use serde::{Deserialize, Serialize};

use super::geometry::{ContainerLayout, Direction, Orientation, Rect};
use super::monitor::MonitorTarget;

/// Chooses which windows a command acts on.
///
/// * empty selector → the focused window
/// * `all`          → every managed window
/// * otherwise      → windows matching *all* the given criteria
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Selector {
    pub ids: Vec<u32>,
    /// Regex matched against the application name.
    pub app: Option<String>,
    /// Regex matched against the bundle identifier (e.g. `com.apple.Safari`).
    pub app_id: Option<String>,
    /// Regex matched against the window title.
    pub title: Option<String>,
    pub workspace: Option<String>,
    /// Windows on this monitor (via the workspace it currently shows).
    pub monitor: Option<MonitorTarget>,
    pub all: bool,
}

impl Selector {
    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
            && self.app.is_none()
            && self.app_id.is_none()
            && self.title.is_none()
            && self.workspace.is_none()
            && self.monitor.is_none()
            && !self.all
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Dimension {
    Width,
    Height,
}

impl FromStr for Dimension {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "width" | "w" => Ok(Self::Width),
            "height" | "h" => Ok(Self::Height),
            _ => Err(format!("invalid dimension '{s}' (width|height)")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FloatMode {
    On,
    Off,
    Toggle,
}

impl FromStr for FloatMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "on" => Ok(Self::On),
            "off" => Ok(Self::Off),
            "toggle" => Ok(Self::Toggle),
            _ => Err(format!("invalid mode '{s}' (on|off|toggle)")),
        }
    }
}

/// Everything the window manager can be told to do.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Command {
    Focus { direction: Direction },
    FocusWindow { selector: Selector },
    Move { direction: Direction },
    /// Focus another monitor.
    FocusMonitor { target: MonitorTarget },
    /// Send window(s) to the workspace shown on another monitor.
    MoveToMonitor { target: MonitorTarget, selector: Selector },
    /// Show the current workspace on another monitor (swapping with the one there).
    MoveWorkspaceToMonitor { target: MonitorTarget },
    Workspace { name: String },
    MoveToWorkspace { name: String, selector: Selector },
    Float { mode: FloatMode, selector: Selector },
    Close { selector: Selector },
    /// Like `Close`, but quits the app when these are its last windows.
    CloseOrQuit { selector: Selector },
    /// Float the selected windows at an explicit frame.
    Frame { rect: Rect, selector: Selector },
    /// Orientation used for the next window inserted next to the focused one.
    Split { orientation: Orientation },
    /// Flip the orientation of the focused window's parent container.
    Flip,
    /// Change how the focused window's container arranges its children.
    Layout { layout: ContainerLayout },
    /// Grow (+) or shrink (-) the focused window by `percent` of its container.
    Resize { dimension: Dimension, percent: i32 },
    /// Equal shares for every split (widths and heights).
    Balance { all: bool },
    Retile,
    ListWindows { selector: Selector },
    ListWorkspaces,
    ListMonitors,
    Status,
}
