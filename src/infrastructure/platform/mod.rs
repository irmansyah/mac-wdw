//! Window backends. macOS gets the real Accessibility-API backend; other
//! platforms get an in-memory demo backend so the core stays buildable/testable.

use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use anyhow::Result;

use crate::application::ports::WindowBackend;
use crate::application::protocol::Inbound;
use crate::domain::mouse::MouseSettings;

pub mod mock;

#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "macos")]
pub mod mouse_macos;
#[cfg(target_os = "macos")]
pub mod overlay_macos;

/// Runs the daemon next to whatever the platform needs on the main thread.
#[cfg(target_os = "macos")]
pub fn run_app(daemon: impl FnOnce() -> Result<()> + Send + 'static) -> Result<()> {
    overlay_macos::run(daemon)
}

#[cfg(not(target_os = "macos"))]
pub fn run_app(daemon: impl FnOnce() -> Result<()> + Send + 'static) -> Result<()> {
    daemon()
}

/// Starts the global modifier+mouse listener (macOS event tap). Settings are
/// shared so a config reload takes effect without restarting the tap.
#[cfg(target_os = "macos")]
pub fn spawn_mouse(settings: Arc<Mutex<MouseSettings>>, tx: Sender<Inbound>) -> Result<()> {
    mouse_macos::spawn(settings, tx)
}

#[cfg(not(target_os = "macos"))]
pub fn spawn_mouse(_settings: Arc<Mutex<MouseSettings>>, _tx: Sender<Inbound>) -> Result<()> {
    log::warn!("modifier+mouse dragging needs macOS; ignored on this platform");
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn create_backend() -> Result<Box<dyn WindowBackend>> {
    Ok(Box::new(macos::MacBackend::new()?))
}

#[cfg(not(target_os = "macos"))]
pub fn create_backend() -> Result<Box<dyn WindowBackend>> {
    log::warn!("not running on macOS: using the in-memory demo backend");
    Ok(Box::new(mock::MockBackend::demo()))
}
