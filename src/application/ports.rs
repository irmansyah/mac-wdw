use anyhow::Result;

use crate::domain::drop::{Preview, PreviewStyle};
use crate::domain::geometry::Rect;
use crate::domain::monitor::Monitor;
use crate::domain::mouse::Pointer;
use crate::domain::window::{WindowId, WindowInfo};

/// Everything the window manager needs from the operating system.
pub trait WindowBackend {
    /// All manageable windows currently known to the OS.
    fn windows(&mut self) -> Result<Vec<WindowInfo>>;
    fn focused_window(&mut self) -> Option<WindowId>;
    /// Pointer position and primary-button state (None if unknown).
    fn pointer(&mut self) -> Option<Pointer>;
    /// All active displays (full bounds, global coordinates).
    fn monitors(&mut self) -> Vec<Monitor>;
    fn set_frame(&mut self, id: WindowId, frame: Rect) -> Result<()>;
    /// Cheap move without resizing (used while dragging).
    fn move_to(&mut self, id: WindowId, x: f64, y: f64) -> Result<()>;
    /// The window's frame as it is right now.
    fn frame(&mut self, id: WindowId) -> Option<Rect>;
    /// Park a window out of sight (workspace switching).
    fn hide(&mut self, id: WindowId) -> Result<()>;
    /// Where hidden windows are parked (None = backend default).
    fn set_park_position(&mut self, _point: Option<(f64, f64)>) {}
    /// Colors of the drop preview overlay.
    fn set_preview_style(&mut self, _style: PreviewStyle) {}
    /// Shows, moves or (with `None`) removes the drop preview overlay.
    fn show_preview(&mut self, _preview: Option<&Preview>) {}
    fn focus(&mut self, id: WindowId) -> Result<()>;
    fn close(&mut self, id: WindowId) -> Result<()>;
    /// Asks an application to quit, as Cmd-Q would.
    fn quit(&mut self, app_id: &str) -> Result<()>;
}
