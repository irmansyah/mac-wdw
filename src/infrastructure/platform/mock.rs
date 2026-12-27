//! In-memory backend used by tests and on non-macOS hosts.
#![allow(dead_code)]

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

use anyhow::{anyhow, Result};

use crate::application::ports::WindowBackend;
use crate::domain::drop::{Preview, PreviewStyle};
use crate::domain::geometry::Rect;
use crate::domain::monitor::Monitor;
use crate::domain::mouse::Pointer;
use crate::domain::window::{WindowId, WindowInfo};

#[derive(Default)]
pub struct MockState {
    pub windows: Vec<WindowInfo>,
    pub focused: Option<WindowId>,
    pub monitors: Vec<Monitor>,
    pub pointer: Option<Pointer>,
    /// Windows that ignore resize requests (like apps with a minimum size).
    pub stubborn: HashSet<WindowId>,
    pub log: Vec<String>,
    /// What the drop preview overlay shows.
    pub preview: Option<Preview>,
    pub style: Option<PreviewStyle>,
}

/// Cheap to clone; clones share state so tests can inspect/drive the backend.
#[derive(Clone)]
pub struct MockBackend(pub Rc<RefCell<MockState>>);

impl MockBackend {
    pub fn new(screen: Rect) -> Self {
        Self::with_monitors(&[screen])
    }

    /// First rect is the main display.
    pub fn with_monitors(screens: &[Rect]) -> Self {
        let b = Self(Rc::new(RefCell::new(MockState::default())));
        b.set_monitors(screens);
        b
    }

    pub fn set_monitors(&self, screens: &[Rect]) {
        self.0.borrow_mut().monitors = screens
            .iter()
            .enumerate()
            .map(|(i, r)| Monitor { id: i as u32 + 1, name: format!("Display {}", i + 1), frame: *r, main: i == 0 })
            .collect();
    }

    pub fn add_window_at(&self, id: WindowId, app: &str, frame: Rect) {
        self.add_window(id, app, "");
        self.set_window_frame(id, frame);
    }

    pub fn set_window_frame(&self, id: WindowId, frame: Rect) {
        let mut s = self.0.borrow_mut();
        if let Some(w) = s.windows.iter_mut().find(|w| w.id == id) {
            w.frame = frame;
        }
    }

    pub fn demo() -> Self {
        let b = Self::new(Rect::new(0.0, 0.0, 1440.0, 900.0));
        for (i, app) in ["Terminal", "Safari", "Notes"].iter().enumerate() {
            b.add_window(100 + i as u32, app, "demo");
        }
        b
    }

    pub fn add_window(&self, id: WindowId, app: &str, title: &str) {
        let mut s = self.0.borrow_mut();
        s.windows.push(WindowInfo {
            id,
            pid: id as i32,
            app: app.into(),
            // e.g. "Safari" -> "com.test.safari"
            app_id: format!("com.test.{}", app.to_ascii_lowercase().replace(' ', "-")),
            title: title.into(),
            frame: Rect::new(50.0, 50.0, 400.0, 300.0),
        });
        s.focused = Some(id);
    }

    pub fn preview(&self) -> Option<Preview> {
        self.0.borrow().preview.clone()
    }

    pub fn style(&self) -> Option<PreviewStyle> {
        self.0.borrow().style
    }

    /// Simulates the mouse: position and whether the button is held.
    pub fn set_pointer(&self, x: f64, y: f64, left_down: bool) {
        self.0.borrow_mut().pointer = Some(Pointer { x, y, left_down });
    }

    pub fn set_stubborn(&self, id: WindowId) {
        self.0.borrow_mut().stubborn.insert(id);
    }

    pub fn count(&self, what: &str) -> usize {
        self.0.borrow().log.iter().filter(|l| l.starts_with(what)).count()
    }

    pub fn remove_window(&self, id: WindowId) {
        self.0.borrow_mut().windows.retain(|w| w.id != id);
    }

    pub fn frame(&self, id: WindowId) -> Rect {
        self.0.borrow().windows.iter().find(|w| w.id == id).unwrap().frame
    }
}

impl WindowBackend for MockBackend {
    fn windows(&mut self) -> Result<Vec<WindowInfo>> {
        Ok(self.0.borrow().windows.clone())
    }
    fn focused_window(&mut self) -> Option<WindowId> {
        self.0.borrow().focused
    }
    fn monitors(&mut self) -> Vec<Monitor> {
        self.0.borrow().monitors.clone()
    }
    fn pointer(&mut self) -> Option<Pointer> {
        self.0.borrow().pointer
    }
    fn set_frame(&mut self, id: WindowId, frame: Rect) -> Result<()> {
        let mut s = self.0.borrow_mut();
        s.log.push(format!("set_frame {id}"));
        if s.stubborn.contains(&id) {
            return Ok(());
        }
        s.windows.iter_mut().find(|w| w.id == id).ok_or_else(|| anyhow!("no window {id}"))?.frame = frame;
        Ok(())
    }
    fn move_to(&mut self, id: WindowId, x: f64, y: f64) -> Result<()> {
        let mut s = self.0.borrow_mut();
        let w = s.windows.iter_mut().find(|w| w.id == id).ok_or_else(|| anyhow!("no window {id}"))?;
        w.frame.x = x;
        w.frame.y = y;
        Ok(())
    }
    fn frame(&mut self, id: WindowId) -> Option<Rect> {
        self.0.borrow().windows.iter().find(|w| w.id == id).map(|w| w.frame)
    }
    fn hide(&mut self, id: WindowId) -> Result<()> {
        let mut s = self.0.borrow_mut();
        let right = s.monitors.iter().map(|m| m.frame.right()).fold(0.0, f64::max);
        let bottom = s.monitors.iter().map(|m| m.frame.bottom()).fold(0.0, f64::max);
        let off = Rect::new(right - 1.0, bottom - 1.0, 400.0, 300.0);
        s.log.push(format!("hide {id}"));
        s.windows.iter_mut().find(|w| w.id == id).ok_or_else(|| anyhow!("no window {id}"))?.frame = off;
        Ok(())
    }
    fn set_preview_style(&mut self, style: PreviewStyle) {
        self.0.borrow_mut().style = Some(style);
    }
    fn show_preview(&mut self, preview: Option<&Preview>) {
        self.0.borrow_mut().preview = preview.cloned();
    }
    fn focus(&mut self, id: WindowId) -> Result<()> {
        self.0.borrow_mut().focused = Some(id);
        Ok(())
    }
    fn close(&mut self, id: WindowId) -> Result<()> {
        self.remove_window(id);
        Ok(())
    }
    fn quit(&mut self, app_id: &str) -> Result<()> {
        let mut s = self.0.borrow_mut();
        s.log.push(format!("quit {app_id}"));
        s.windows.retain(|w| w.app_id != app_id);
        Ok(())
    }
}
