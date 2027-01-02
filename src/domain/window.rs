use serde::{Deserialize, Serialize};

use super::geometry::Rect;

pub type WindowId = u32;

/// A window as reported by the operating system.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowInfo {
    pub id: WindowId,
    pub pid: i32,
    pub app: String,
    /// Bundle identifier, e.g. `com.apple.Safari` (empty when unknown).
    pub app_id: String,
    pub title: String,
    pub frame: Rect,
}

/// A window managed by Mac wdw.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Window {
    pub id: WindowId,
    pub pid: i32,
    pub app: String,
    pub app_id: String,
    pub title: String,
    pub frame: Rect,
    pub workspace: String,
    pub floating: bool,
    /// Parked off-screen because its workspace is not visible.
    pub hidden: bool,
}

/// macOS authentication prompts (Touch ID / password). They are listed, but
/// never tiled or parked.
pub fn is_system_dialog(app: &str) -> bool {
    app == "coreautha"
}
