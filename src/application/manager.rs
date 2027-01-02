//! The window manager use cases. Owns all state; talks to the OS only through
//! the [`WindowBackend`] port and reports what happened as [`Event`]s.
//!
//! Model: workspaces are global. Every monitor shows exactly one workspace;
//! the *focused monitor's* workspace is the "current" one.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::{anyhow, bail, Result};
use regex::Regex;
use serde_json::json;

use super::config::{Config, DefaultLayout, Rule};
use super::layout_spec::{CompiledTree, FrameSpec, TreeSpec};
use super::ports::WindowBackend;
use super::protocol::Event;
use crate::domain::command::{Command, Dimension, FloatMode, Selector};
use crate::domain::drop::{apply, plan_drop, DropAction, DropPlan, Dragged, Preview, Scene, Screen};
use crate::domain::geometry::{neighbor, Direction, Orientation, Rect};
use crate::domain::mouse::{DragAction, MouseEvent, MousePhase, Pointer};
use crate::domain::tree::{Side, SlotId, TilingTree};
use crate::domain::monitor::{fit_into, monitor_at, resolve_monitor, sorted, Monitor, MonitorId, MonitorTarget};
use crate::domain::window::{is_system_dialog, Window, WindowId, WindowInfo};
use crate::domain::workspace::Workspace;

struct CompiledRule {
    app: Option<Regex>,
    app_id: Option<Regex>,
    title: Option<Regex>,
    workspace: Option<String>,
    floating: Option<bool>,
    ignore: bool,
}

impl CompiledRule {
    fn compile(r: &Rule) -> Result<Self> {
        Ok(Self {
            app: r.app.as_deref().map(Regex::new).transpose()?,
            app_id: r.app_id.as_deref().map(Regex::new).transpose()?,
            title: r.title.as_deref().map(Regex::new).transpose()?,
            workspace: r.workspace.clone(),
            floating: r.floating,
            ignore: r.ignore,
        })
    }
    fn matches(&self, app: &str, app_id: &str, title: &str) -> bool {
        // A rule with no criteria would match everything; require at least one.
        (self.app.is_some() || self.app_id.is_some() || self.title.is_some())
            && self.app.as_ref().map_or(true, |r| r.is_match(app))
            && self.app_id.as_ref().map_or(true, |r| r.is_match(app_id))
            && self.title.as_ref().map_or(true, |r| r.is_match(title))
    }
}

/// An in-progress modifier+mouse drag.
#[derive(Clone)]
struct Drag {
    id: WindowId,
    action: DragAction,
    start: (f64, f64),
    last: (f64, f64),
    start_frame: Rect,
    tiled: bool,
    /// Which corner was grabbed (for resizing).
    left: bool,
    top: bool,
}

pub struct WindowManager {
    backend: Box<dyn WindowBackend>,
    config: Config,
    rules: Vec<CompiledRule>,
    /// Workspace name → monitor it is pinned to (`[monitors.assign]`).
    pinned: HashMap<String, MonitorTarget>,
    windows: BTreeMap<WindowId, Window>,
    ignored: HashSet<WindowId>,
    workspaces: Vec<Workspace>,
    monitors: Vec<Monitor>,
    /// Workspace currently shown on each monitor.
    visible: BTreeMap<MonitorId, String>,
    focused_monitor: MonitorId,
    /// Workspace shown on the focused monitor (kept in sync by `refresh_current`).
    current: String,
    focused: Option<WindowId>,
    /// Last focus reported by the OS; used to detect *user* focus changes.
    observed_focus: Option<WindowId>,
    dirty: bool,
    events: Vec<Event>,
    /// Predefined window tree (window_tree.json).
    tree: CompiledTree,
    /// For tiled windows: (target we asked for, frame we got back). Lets us
    /// tell "user dragged it" from "app refuses that size" and not fight the latter.
    settled: HashMap<WindowId, (Rect, Rect)>,
    drag: Option<Drag>,
    /// Tiled window being moved by its title bar (no modifier).
    held: Option<WindowId>,
    /// What the overlay currently shows.
    preview: Option<Preview>,
    /// Was the primary mouse button down at the previous poll?
    button_was_down: bool,
    /// How often we re-tried a tiled window that seems to refuse its size.
    /// Focus order, most recent last.
    history: Vec<WindowId>,
    retries: HashMap<WindowId, u8>,
}

impl WindowManager {
    pub fn new(mut backend: Box<dyn WindowBackend>, config: Config) -> Result<Self> {
        let mut monitors = backend.monitors();
        if monitors.is_empty() {
            monitors.push(Monitor { id: 0, name: "default".into(), frame: Rect::new(0.0, 0.0, 1440.0, 900.0), main: true });
        }
        let focused_monitor = monitors.iter().find(|m| m.main).unwrap_or(&monitors[0]).id;
        let mut m = Self {
            backend,
            rules: vec![],
            pinned: HashMap::new(),
            config: Config::default(),
            windows: BTreeMap::new(),
            ignored: HashSet::new(),
            workspaces: vec![],
            monitors,
            visible: BTreeMap::new(),
            focused_monitor,
            current: String::new(),
            focused: None,
            history: vec![],
            observed_focus: None,
            dirty: false,
            events: vec![],
            tree: CompiledTree::default(),
            settled: HashMap::new(),
            drag: None,
            held: None,
            preview: None,
            button_was_down: false,
            retries: HashMap::new(),
        };
        m.reconfigure(config)?;
        Ok(m)
    }

    /// Applies a (new) configuration without losing window state.
    pub fn reconfigure(&mut self, config: Config) -> Result<()> {
        self.cancel_drag();
        let rules = config.rules.iter().map(CompiledRule::compile).collect::<Result<Vec<_>>>()?;
        let mut pinned = HashMap::new();
        for (ws, spec) in &config.monitors.assign {
            let t: MonitorTarget = spec.parse().map_err(|e| anyhow!("[monitors.assign] \"{ws}\": {e}"))?;
            if t.is_relative() {
                bail!("[monitors.assign] \"{ws}\": use main, a number or a name, not '{spec}'");
            }
            pinned.insert(ws.clone(), t);
        }
        for o in &config.gaps.overrides {
            if let Some(spec) = &o.monitor {
                let t: MonitorTarget = spec.parse().map_err(|e| anyhow!("[[gaps.override]] monitor: {e}"))?;
                if t.is_relative() {
                    bail!("[[gaps.override]]: use main, a number or a name, not '{spec}'");
                }
            }
        }
        let style = config.drop_preview.style().map_err(anyhow::Error::msg)?;
        self.rules = rules;
        self.pinned = pinned;
        self.backend.set_preview_style(style);
        self.backend.set_park_position(config.layout.park_position.map(|[x, y]| (x, y)));
        self.config = config;

        let mut names: Vec<String> = self.config.general.workspaces.clone();
        names.push(self.config.general.default_workspace.clone());
        names.extend(self.pinned.keys().cloned());
        for n in names {
            self.ws_index(&n);
        }
        self.assign_monitors();
        self.dirty = true;
        self.flush()
    }

    pub fn take_events(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.events)
    }

    fn emit(&mut self, ev: Event) {
        self.events.push(ev);
    }

    /// Before exiting: bring every managed window to the centre of the main monitor.
    pub fn release_all(&mut self) {
        self.cancel_drag();
        let main = self.monitors.iter().find(|m| m.main).map_or(self.focused_monitor, |m| m.id);
        let area = self.area_of(main);
        let windows: Vec<(WindowId, Rect)> = self.windows.values().map(|w| (w.id, w.frame)).collect();
        for (id, f) in windows {
            let (w, h) = (f.w.min(area.w), f.h.min(area.h));
            let centred = Rect::new(area.x + (area.w - w) / 2.0, area.y + (area.h - h) / 2.0, w, h);
            self.set_frame_checked(id, centred);
        }
    }

    // ------------------------------------------------------------- monitors

    fn refresh_current(&mut self) {
        self.current = self.visible.get(&self.focused_monitor).cloned().unwrap_or_default();
    }

    fn monitor_of_ws(&self, name: &str) -> Option<MonitorId> {
        self.visible.iter().find(|(_, w)| w.as_str() == name).map(|(m, _)| *m)
    }

    fn pinned_monitor(&self, ws: &str) -> Option<MonitorId> {
        let t = self.pinned.get(ws)?;
        resolve_monitor(&self.monitors, t, self.focused_monitor)
    }

    fn target_monitor(&self, t: &MonitorTarget) -> Result<MonitorId> {
        resolve_monitor(&self.monitors, t, self.focused_monitor).ok_or_else(|| anyhow!("no such monitor"))
    }

    fn area_of(&self, mid: MonitorId) -> Rect {
        let o = self.gaps_of(mid).1;
        let frame = self.monitors.iter().find(|m| m.id == mid).map(|m| m.frame).unwrap_or_default();
        frame.inset(o.left as f64, o.top as f64, o.right as f64, o.bottom as f64)
    }

    fn new_workspace_name(&self) -> String {
        (1..)
            .map(|n: u32| n.to_string())
            .find(|n| !self.workspaces.iter().any(|w| &w.name == n))
            .expect("unbounded range")
    }

    /// Makes sure every monitor shows a workspace (after startup / hot-plug).
    fn assign_monitors(&mut self) {
        let present: Vec<MonitorId> = self.monitors.iter().map(|m| m.id).collect();
        self.visible.retain(|id, _| present.contains(id));

        // Main display first so it gets the default workspace.
        let mut order: Vec<(MonitorId, bool)> = sorted(&self.monitors).iter().map(|m| (m.id, m.main)).collect();
        order.sort_by_key(|(_, main)| !*main);

        for (mid, is_main) in order {
            if self.visible.contains_key(&mid) {
                continue;
            }
            let names: Vec<String> = self.workspaces.iter().map(|w| w.name.clone()).collect();
            let free = |n: &String| !self.visible.values().any(|v| v == n);
            let default = Some(self.config.general.default_workspace.clone())
                .filter(|n| is_main && free(n) && self.pinned_monitor(n).map_or(true, |p| p == mid));
            let pinned_here = names.iter().find(|n| free(n) && self.pinned_monitor(n) == Some(mid)).cloned();
            let unpinned = names.iter().find(|n| free(n) && self.pinned_monitor(n).is_none()).cloned();
            let name = default.or(pinned_here).or(unpinned).unwrap_or_else(|| self.new_workspace_name());
            self.ws_index(&name);
            self.visible.insert(mid, name);
        }

        if !self.visible.contains_key(&self.focused_monitor) {
            self.focused_monitor = self.monitors.iter().find(|m| m.main).or(self.monitors.first()).map_or(0, |m| m.id);
        }
        self.refresh_current();
    }

    fn refresh_monitors(&mut self) {
        let mons = self.backend.monitors();
        if mons.is_empty() || mons == self.monitors {
            return;
        }
        self.monitors = mons;
        self.cancel_drag();
        self.assign_monitors();
        self.dirty = true;
        let n = self.monitors.len().to_string();
        self.emit(Event::new("monitors_changed", n));
    }

    fn focus_monitor_id(&mut self, m: MonitorId) {
        if self.focused_monitor == m {
            return;
        }
        self.focused_monitor = m;
        self.refresh_current();
        let ws = self.current.clone();
        self.emit(Event::new("monitor_changed", m.to_string()).with("workspace", ws));
    }

    // ----------------------------------------------------------- workspaces

    fn ws_index(&mut self, name: &str) -> usize {
        if let Some(i) = self.workspaces.iter().position(|w| w.name == name) {
            return i;
        }
        self.workspaces.push(Workspace::new(name));
        self.workspaces.len() - 1
    }

    fn current_idx(&mut self) -> usize {
        let c = self.current.clone();
        self.ws_index(&c)
    }

    fn gaps_of(&self, mid: MonitorId) -> (u32, crate::application::config::Outer) {
        let ws = self.visible.get(&mid).map(String::as_str).unwrap_or_default();
        self.config.gaps.resolve(ws, |spec| {
            spec.parse::<MonitorTarget>()
                .ok()
                .and_then(|t| resolve_monitor(&self.monitors, &t, self.focused_monitor))
                == Some(mid)
        })
    }

    fn gap(&self, mid: MonitorId) -> f64 {
        self.gaps_of(mid).0 as f64
    }

    fn current_rects(&mut self) -> Vec<(WindowId, Rect)> {
        let area = self.area_of(self.focused_monitor);
        let (gap, pad) = (self.gap(self.focused_monitor), self.accordion_pad());
        let idx = self.current_idx();
        self.workspaces[idx].tree.layout_with(area, gap, pad)
    }

    fn accordion_pad(&self) -> f64 {
        self.config.layout.accordion_padding as f64
    }

    // ----------------------------------------------------------------- sync

    /// Reconciles internal state with what the OS reports. Call periodically.
    pub fn sync(&mut self) -> Result<()> {
        self.refresh_monitors();
        let infos = self.backend.windows()?;
        let seen: HashSet<WindowId> = infos.iter().map(|i| i.id).collect();
        let known: HashSet<WindowId> = self.windows.keys().copied().collect();

        for info in infos {
            if self.ignored.contains(&info.id) {
                continue;
            }
            match self.windows.get_mut(&info.id) {
                Some(w) => {
                    w.title = info.title;
                    if !w.hidden {
                        w.frame = info.frame;
                    }
                }
                None => self.on_new_window(info),
            }
        }
        self.ignored.retain(|id| seen.contains(id));

        let gone: Vec<WindowId> = self.windows.keys().filter(|id| !seen.contains(id)).copied().collect();
        for id in gone {
            self.on_window_gone(id);
        }

        self.reassign_dragged()?;
        self.track_drag()?;
        self.enforce_tiling();

        if let Some(f) = self.backend.focused_window() {
            if Some(f) != self.observed_focus {
                self.observed_focus = Some(f);
                if let Some(ws) = self.windows.get(&f).map(|w| w.workspace.clone()) {
                    let shown = self.monitor_of_ws(&ws);
                    if shown.is_none() && !known.contains(&f) {
                        // A brand-new window that a rule / predefined slot sent to a hidden
                        // workspace: it opens in the background, we stay where we are.
                        self.focus_any()?;
                    } else {
                        self.set_focused(Some(f));
                        match shown {
                            Some(m) => self.focus_monitor_id(m),
                            // The user activated a window of a hidden workspace (e.g. Cmd-Tab).
                            // A system dialog never pulls us to its workspace.
                            None if self.is_dialog(f) => {}
                            None => self.switch_workspace(&ws)?,
                        }
                    }
                }
            }
        }
        self.flush()
    }

    /// A visible window whose centre lies on another monitor (the user dragged
    /// it there) joins the workspace shown on that monitor.
    fn reassign_dragged(&mut self) -> Result<()> {
        if self.monitors.len() < 2 || self.drag.is_some() {
            return Ok(());
        }
        let lock = self.config.layout.lock_tiled;
        let moves: Vec<(WindowId, MonitorId, String)> = self
            .windows
            .values()
            // Locked tiled windows can't be dragged away: they are snapped back instead.
            .filter(|w| !w.hidden && (w.floating || !lock))
            .filter_map(|w| {
                let home = self.monitor_of_ws(&w.workspace)?;
                let (cx, cy) = w.frame.center();
                let at = monitor_at(&self.monitors, cx, cy)?;
                if at.id == home {
                    return None;
                }
                Some((w.id, at.id, self.visible.get(&at.id)?.clone()))
            })
            .collect();
        for (id, mid, ws) in moves {
            if self.focused == Some(id) {
                self.focus_monitor_id(mid);
            }
            self.move_to_workspace(&ws, vec![id])?;
        }
        Ok(())
    }

    fn is_dialog(&self, id: WindowId) -> bool {
        self.windows.get(&id).is_some_and(|w| is_system_dialog(&w.app))
    }

    fn on_new_window(&mut self, info: WindowInfo) {
        let rule = self.rules.iter().find(|r| r.matches(&info.app, &info.app_id, &info.title));
        if rule.is_some_and(|r| r.ignore) {
            self.ignored.insert(info.id);
            return;
        }
        // Where it would land by default: the workspace shown on the monitor it opened on.
        let (cx, cy) = info.frame.center();
        let on_monitor = monitor_at(&self.monitors, cx, cy).and_then(|m| self.visible.get(&m.id)).cloned();
        let landing = rule
            .and_then(|r| r.workspace.clone())
            .or(on_monitor)
            .unwrap_or_else(|| self.current.clone());
        let rule_floating = rule.and_then(|r| r.floating);

        // Precedence: window_tree.json floating entry > window_tree.json slot >
        // [[rules]] > default_layout.
        let dialog = is_system_dialog(&info.app);
        let (ws_name, floating, float_spec) = match self.tree.floating_for(&info.app, &info.app_id, &info.title) {
            _ if dialog => (landing, true, None),
            Some(f) => (f.workspace.clone().unwrap_or(landing), true, Some(f.frame.clone())),
            None => {
                let floating = rule_floating.unwrap_or(self.config.general.default_layout == DefaultLayout::Floating);
                let spec = if floating { self.tree.defaults.clone() } else { None };
                (landing, floating, spec)
            }
        };
        self.ws_index(&ws_name);

        let id = info.id;
        self.windows.insert(
            id,
            Window {
                id,
                pid: info.pid,
                app: info.app,
                app_id: info.app_id,
                title: info.title,
                frame: info.frame,
                workspace: ws_name.clone(),
                floating,
                hidden: false,
            },
        );
        if floating {
            if let Some(spec) = float_spec {
                self.place_floating(id, &spec);
            }
        } else {
            self.place_tiled(id, &ws_name, false);
        }
        self.dirty = true;

        let w = &self.windows[&id];
        let ev = Event::new("window_created", id.to_string())
            .with("app", &w.app)
            .with("app_id", &w.app_id)
            .with("title", &w.title)
            .with("workspace", &w.workspace)
            .with("floating", floating.to_string());
        self.emit(ev);
    }

    fn on_window_gone(&mut self, id: WindowId) {
        let Some(w) = self.windows.remove(&id) else { return };
        self.detach(&w.workspace, id);
        self.settled.remove(&id);
        self.history.retain(|w| *w != id);
        let idx = self.ws_index(&w.workspace);
        if self.workspaces[idx].last_focused == Some(id) {
            self.workspaces[idx].last_focused = None;
        }
        if self.focused == Some(id) {
            self.focused = None;
        }
        if self.drag.as_ref().is_some_and(|d| d.id == id) {
            self.drag = None;
            self.set_preview(None);
        }
        if self.held == Some(id) {
            self.held = None;
            self.set_preview(None);
        }
        self.dirty = true;
        self.emit(Event::new("window_destroyed", id.to_string()).with("app", &w.app).with("workspace", &w.workspace));
        if w.workspace == self.current && self.focused.is_none() {
            let _ = self.focus_any();
        }
    }

    /// The window next to which a new/unfloated window should be inserted.
    fn anchor_in(&self, ws_name: &str, exclude: WindowId) -> Option<WindowId> {
        let ws = self.workspaces.iter().find(|w| w.name == ws_name)?;
        [self.focused, ws.last_focused]
            .into_iter()
            .flatten()
            .find(|id| *id != exclude && ws.tree.contains(*id))
    }

    // ---------------------------------------------------------------- focus

    fn set_focused(&mut self, id: Option<WindowId>) {
        if self.focused == id {
            return;
        }
        self.focused = id;
        if let Some(id) = id {
            self.history.retain(|w| *w != id);
            self.history.push(id);
            if let Some(w) = self.windows.get(&id) {
                let ev = Event::new("focus_changed", id.to_string())
                    .with("app", &w.app)
                    .with("app_id", &w.app_id)
                    .with("title", &w.title)
                    .with("workspace", &w.workspace);
                let ws = w.workspace.clone();
                let idx = self.ws_index(&ws);
                if !self.is_dialog(id) {
                    self.workspaces[idx].last_focused = Some(id);
                }
                self.emit(ev);
            }
        }
    }

    fn focus_window(&mut self, id: WindowId) -> Result<()> {
        self.backend.focus(id)?;
        self.observed_focus = Some(id);
        self.set_focused(Some(id));
        Ok(())
    }

    /// Focuses something sensible in the current workspace, if anything is there.
    fn focus_any(&mut self) -> Result<()> {
        let idx = self.current_idx();
        let ws = &self.workspaces[idx];
        let tiled = ws.tree.windows();
        let candidate = ws
            .last_focused
            .filter(|id| self.windows.contains_key(id))
            .or_else(|| tiled.first().copied())
            .or_else(|| {
                self.windows
                    .values()
                    .find(|w| w.workspace == self.current && w.floating)
                    .map(|w| w.id)
            });
        match candidate {
            Some(id) => self.focus_window(id),
            None => Ok(()),
        }
    }

    /// Like `focus_any`, but clears the focus when the workspace is empty.
    fn focus_any_or_clear(&mut self) -> Result<()> {
        if self.windows.values().any(|w| w.workspace == self.current) {
            self.focus_any()
        } else {
            self.focused = None;
            Ok(())
        }
    }

    fn focused_tiled(&mut self, rects: &[(WindowId, Rect)]) -> Option<WindowId> {
        self.focused.filter(|id| rects.iter().any(|(i, _)| i == id))
    }

    /// When entering a stack from outside, pick its most recently focused window.
    fn top_of_stack(&self, rects: &[(WindowId, Rect)], cur: WindowId, target: WindowId) -> WindowId {
        let rect = |id| rects.iter().find(|(i, _)| *i == id).map(|(_, r)| *r);
        let (Some(c), Some(t)) = (rect(cur), rect(target)) else { return target };
        let covers = |a: Rect, b: Rect| {
            let w = (a.right().min(b.right()) - a.x.max(b.x)).max(0.0);
            let h = (a.bottom().min(b.bottom()) - a.y.max(b.y)).max(0.0);
            w * h > 0.5 * (a.w * a.h).min(b.w * b.h)
        };
        if covers(c, t) {
            return target; // already inside this stack: step through it
        }
        rects
            .iter()
            .filter(|(_, r)| covers(*r, t))
            .filter_map(|(id, _)| self.history.iter().position(|h| h == id).map(|p| (p, *id)))
            .max()
            .map_or(target, |(_, id)| id)
    }

    fn focus_dir(&mut self, dir: Direction) -> Result<()> {
        let rects = self.current_rects();
        let Some(cur) = self.focused_tiled(&rects) else {
            // Only tiled windows keep the focus here; floating ones are ignored.
            if !rects.is_empty() {
                return self.focus_any();
            }
            // Empty workspace: just go to the monitor in that direction.
            if let Some(m) = resolve_monitor(&self.monitors, &MonitorTarget::Direction(dir), self.focused_monitor) {
                self.focus_monitor_id(m);
                self.focus_any_or_clear()?;
            }
            return Ok(());
        };
        if let Some(t) = neighbor(&rects, cur, dir) {
            let t = self.top_of_stack(&rects, cur, t);
            return self.focus_window(t);
        }

        // Left/right continue onto the next monitor. Up/down stay in the workspace.
        if matches!(dir, Direction::Left | Direction::Right) {
            if let Some(m) = resolve_monitor(&self.monitors, &MonitorTarget::Direction(dir), self.focused_monitor) {
                self.focus_monitor_id(m);
                return self.focus_any_or_clear();
            }
        }

        // Wrap around to the far side, staying in the same row or column.
        let Some(c) = rects.iter().find(|(id, _)| *id == cur).map(|(_, r)| *r) else {
            return Ok(());
        };
        let key = |r: &Rect| match dir {
            Direction::Right => r.x,
            Direction::Left => -r.right(),
            Direction::Down => r.y,
            Direction::Up => -r.bottom(),
        };
        // Wrapping upwards starts from the end of a stack.
        let mut order: Vec<_> = rects.iter().collect();
        if matches!(dir, Direction::Up) {
            order.reverse();
        }
        let target = order
            .into_iter()
            .filter(|(_, r)| match dir {
                Direction::Left | Direction::Right => r.y < c.bottom() && c.y < r.bottom(),
                Direction::Up | Direction::Down => r.x < c.right() && c.x < r.right(),
            })
            .min_by(|a, b| key(&a.1).total_cmp(&key(&b.1)))
            .map(|(id, _)| *id);
        match target {
            Some(id) if id != cur => {
                let id = self.top_of_stack(&rects, cur, id);
                self.focus_window(id)
            }
            _ => Ok(()),
        }
    }

    fn move_dir(&mut self, dir: Direction) -> Result<()> {
        let rects = self.current_rects();
        let Some(cur) = self.focused_tiled(&rects) else {
            bail!("no focused tiled window");
        };
        if let Some(t) = neighbor(&rects, cur, dir) {
            let idx = self.current_idx();
            self.workspaces[idx].tree.swap(cur, t);
            self.dirty = true;
        } else if let Some(m) = resolve_monitor(&self.monitors, &MonitorTarget::Direction(dir), self.focused_monitor) {
            // Pushed past the edge: the window follows onto the next monitor.
            self.focus_monitor_id(m);
            let ws = self.current.clone();
            self.move_to_workspace(&ws, vec![cur])?;
            self.focus_window(cur)?;
        }
        Ok(())
    }

    // ----------------------------------------------------------- workspaces

    fn switch_workspace(&mut self, name: &str) -> Result<()> {
        if name == self.current {
            return Ok(());
        }
        self.ws_index(name);
        if let Some(m) = self.monitor_of_ws(name) {
            // Already shown on another monitor: just go there.
            self.focus_monitor_id(m);
            return self.focus_any_or_clear();
        }
        let target = self.pinned_monitor(name).unwrap_or(self.focused_monitor);
        let previous = self.visible.insert(target, name.to_string()).unwrap_or_default();
        self.focused_monitor = target;
        self.refresh_current();
        self.dirty = true;
        self.emit(Event::new("workspace_changed", name).with("previous", previous).with("monitor", target.to_string()));
        self.flush()?;
        self.focus_any_or_clear()
    }

    fn move_to_workspace(&mut self, name: &str, ids: Vec<WindowId>) -> Result<()> {
        self.ws_index(name);
        let mut focus_lost = false;
        for id in ids {
            let Some(w) = self.windows.get(&id) else { continue };
            if w.workspace == name {
                continue;
            }
            let (old, floating) = (w.workspace.clone(), w.floating);
            if !floating {
                self.detach(&old, id);
            }
            if let Some(w) = self.windows.get_mut(&id) {
                w.workspace = name.to_string();
            }
            if !floating {
                self.place_tiled(id, name, true);
            }
            if self.focused == Some(id) && name != self.current {
                focus_lost = true;
            }
            self.emit(Event::new("window_moved", id.to_string()).with("from", old).with("workspace", name));
        }
        self.dirty = true;
        self.flush()?;
        if focus_lost {
            self.focused = None;
            self.focus_any()?;
        }
        Ok(())
    }

    // ------------------------------------------------------------ selection

    fn select(&self, sel: &Selector) -> Result<Vec<WindowId>> {
        if sel.is_empty() {
            return Ok(self.focused.into_iter().collect());
        }
        let app = sel.app.as_deref().map(Regex::new).transpose()?;
        let app_id = sel.app_id.as_deref().map(Regex::new).transpose()?;
        let title = sel.title.as_deref().map(Regex::new).transpose()?;
        let monitor = sel.monitor.as_ref().map(|t| self.target_monitor(t)).transpose()?;
        Ok(self
            .windows
            .values()
            .filter(|w| sel.ids.is_empty() || sel.ids.contains(&w.id))
            .filter(|w| app.as_ref().map_or(true, |r| r.is_match(&w.app)))
            .filter(|w| app_id.as_ref().map_or(true, |r| r.is_match(&w.app_id)))
            .filter(|w| title.as_ref().map_or(true, |r| r.is_match(&w.title)))
            .filter(|w| sel.workspace.as_deref().map_or(true, |n| n == w.workspace))
            .filter(|w| monitor.map_or(true, |m| self.monitor_of_ws(&w.workspace) == Some(m)))
            .map(|w| w.id)
            .collect())
    }

    fn select_nonempty(&self, sel: &Selector) -> Result<Vec<WindowId>> {
        let ids = self.select(sel)?;
        if ids.is_empty() {
            bail!("no window matches");
        }
        Ok(ids)
    }

    // ------------------------------------------------------------- floating

    fn set_floating(&mut self, id: WindowId, floating: bool) {
        let Some(w) = self.windows.get_mut(&id) else { return };
        if w.floating == floating || is_system_dialog(&w.app) {
            return;
        }
        w.floating = floating;
        let ws = w.workspace.clone();
        if floating {
            self.detach(&ws, id);
            if let Some(spec) = self.float_spec_for(id, false) {
                self.place_floating(id, &spec);
            }
        } else {
            self.place_tiled(id, &ws, true);
        }
        self.dirty = true;
        self.emit(Event::new("window_floating", id.to_string()).with("floating", floating.to_string()));
    }

    // --------------------------------------------------------------- layout

    /// Applies pending layout changes to the OS.
    fn flush(&mut self) -> Result<()> {
        if !self.dirty {
            return Ok(());
        }
        self.dirty = false;
        self.apply_layout();
        Ok(())
    }

    fn apply_layout(&mut self) {
        enum Act {
            Place(WindowId, Rect),
            Hide(WindowId),
        }
        let (gap, pad) = (self.gap(self.focused_monitor), self.accordion_pad());
        // A tiled window being moved by hand follows the cursor, not the layout.
        let held = self.drag.as_ref().filter(|d| d.tiled && d.action == DragAction::Move).map(|d| d.id);
        let mut acts = vec![];
        for ws in &self.workspaces {
            match self.monitor_of_ws(&ws.name) {
                Some(mid) => {
                    let area = self.area_of(mid);
                    let frame = self.monitors.iter().find(|m| m.id == mid).map(|m| m.frame).unwrap_or_default();
                    for (id, r) in ws.tree.layout_with(area, gap, pad) {
                        if Some(id) != held {
                            acts.push(Act::Place(id, r));
                        }
                    }
                    for w in self.windows.values().filter(|w| w.workspace == ws.name && w.floating && !is_system_dialog(&w.app)) {
                        let fitted = fit_into(w.frame, frame);
                        if w.hidden || !w.frame.approx_eq(&fitted, 0.5) {
                            acts.push(Act::Place(w.id, fitted));
                        }
                    }
                }
                None => {
                    for w in self.windows.values().filter(|w| w.workspace == ws.name && !w.hidden && !is_system_dialog(&w.app)) {
                        acts.push(Act::Hide(w.id));
                    }
                }
            }
        }
        acts.sort_by_key(|a| matches!(a, Act::Hide(_)));
        for act in acts {
            match act {
                Act::Place(id, r) => {
                    let Some(w) = self.windows.get(&id) else { continue };
                    if w.hidden || !w.frame.approx_eq(&r, 1.5) {
                        self.set_frame_checked(id, r);
                    }
                    if let Some(w) = self.windows.get_mut(&id) {
                        w.hidden = false;
                    }
                }
                Act::Hide(id) => {
                    if let Err(e) = self.backend.hide(id) {
                        log::warn!("hide({id}) failed: {e:#}");
                    }
                    if let Some(w) = self.windows.get_mut(&id) {
                        w.hidden = true;
                    }
                }
            }
        }
    }


    // ------------------------------------------------- predefined window tree

    /// Installs (or clears) the predefined tree from window_tree.json and
    /// re-places the tiled windows of the workspaces it describes.
    pub fn set_tree(&mut self, spec: Option<TreeSpec>) -> Result<()> {
        let compiled = match spec {
            Some(s) => s.compile()?,
            None => CompiledTree::default(),
        };
        let defined: Vec<&str> = compiled.workspaces.iter().map(|w| w.name.as_str()).collect();

        let mut replace: Vec<WindowId> = vec![];
        // Workspaces that had a predefined shape but no longer do: back to a plain tree.
        for ws in &mut self.workspaces {
            if !ws.slots.is_empty() && !defined.contains(&ws.name.as_str()) {
                replace.extend(ws.tree.windows());
                ws.tree = TilingTree::new();
                ws.slots.clear();
                ws.slot_of.clear();
            }
        }
        for c in &compiled.workspaces {
            let idx = self.ws_index(&c.name);
            let ws = &mut self.workspaces[idx];
            replace.extend(ws.tree.windows());
            ws.tree = TilingTree::from_template(&c.template);
            ws.slots = c.slots.clone();
            ws.slot_of.clear();
        }
        self.tree = compiled;
        for id in replace {
            if let Some(ws) = self.windows.get(&id).map(|w| w.workspace.clone()) {
                self.place_tiled(id, &ws, false);
            }
        }
        self.dirty = true;
        self.flush()
    }

    /// Slot for a window: a specific match in any predefined workspace (unless
    /// `strict`, which only looks in `default_ws`), else a catch-all in `default_ws`.
    fn find_slot(&self, app: &str, app_id: &str, title: &str, default_ws: &str, strict: bool) -> Option<(String, SlotId)> {
        let specific = |ws: &Workspace| ws.specific_slot(app, app_id, title).map(|s| (ws.name.clone(), s));
        if strict {
            let ws = self.workspaces.iter().find(|w| w.name == default_ws)?;
            return specific(ws).or_else(|| ws.any_slot().map(|s| (ws.name.clone(), s)));
        }
        for c in &self.tree.workspaces {
            if let Some(found) = self.workspaces.iter().find(|w| w.name == c.name).and_then(specific) {
                return Some(found);
            }
        }
        let ws = self.workspaces.iter().find(|w| w.name == default_ws)?;
        ws.any_slot().map(|s| (ws.name.clone(), s))
    }

    /// Puts a tiled window into the tree: into a matching predefined slot if
    /// there is one, otherwise next to the focused window.
    fn place_tiled(&mut self, id: WindowId, default_ws: &str, strict: bool) {
        let Some(w) = self.windows.get(&id) else { return };
        let (app, app_id, title) = (w.app.clone(), w.app_id.clone(), w.title.clone());
        if let Some((ws, slot)) = self.find_slot(&app, &app_id, &title, default_ws, strict) {
            let idx = self.ws_index(&ws);
            if self.workspaces[idx].tree.fill_slot(slot, id) {
                self.workspaces[idx].slot_of.insert(id, slot);
                if let Some(w) = self.windows.get_mut(&id) {
                    w.workspace = ws;
                }
                return;
            }
        }
        let anchor = self.anchor_in(default_ws, id);
        let idx = self.ws_index(default_ws);
        let ws = &mut self.workspaces[idx];
        let split = ws.next_split.take();
        ws.tree.insert(id, anchor, split);
        if let Some(w) = self.windows.get_mut(&id) {
            w.workspace = default_ws.to_string();
        }
    }

    /// Removes a tiled window from its workspace tree, leaving its slot behind.
    fn detach(&mut self, ws_name: &str, id: WindowId) {
        let idx = self.ws_index(ws_name);
        self.workspaces[idx].detach(id);
    }

    /// The predefined floating frame for a window (falling back to the
    /// defaults when `use_defaults`).
    fn float_spec_for(&self, id: WindowId, use_defaults: bool) -> Option<FrameSpec> {
        let w = self.windows.get(&id)?;
        self.tree
            .floating_for(&w.app, &w.app_id, &w.title)
            .map(|f| f.frame.clone())
            .or_else(|| if use_defaults { self.tree.defaults.clone() } else { None })
    }

    fn place_floating(&mut self, id: WindowId, spec: &FrameSpec) {
        let Some(w) = self.windows.get(&id) else { return };
        let (ws, current) = (w.workspace.clone(), w.frame);
        let mid = self.monitor_of_ws(&ws);
        let area = self.area_of(mid.unwrap_or(self.focused_monitor));
        let frame = spec.resolve(area, current);
        if let Some(w) = self.windows.get_mut(&id) {
            w.frame = frame;
        }
        if mid.is_some() {
            self.set_frame_checked(id, frame);
        }
        // Not visible yet: the frame is remembered and applied when its workspace is shown.
    }

    /// Sets a frame and reads back what the app actually accepted.
    fn set_frame_checked(&mut self, id: WindowId, rect: Rect) {
        let result = self.backend.set_frame(id, rect);
        // Read back even on failure: the window may have moved partway.
        let actual = self.backend.frame(id).or(result.is_ok().then_some(rect));
        if let Err(e) = result {
            log::warn!("set_frame({id}) failed: {e:#}");
        }
        let Some(w) = self.windows.get_mut(&id) else { return };
        if let Some(actual) = actual {
            w.frame = actual;
        }
        self.settled.insert(id, (rect, w.frame));
    }

    /// Where every tiled window of every visible workspace belongs right now.
    fn tiled_targets(&self) -> Vec<(WindowId, Rect)> {
        let (gap, pad) = (self.gap(self.focused_monitor), self.accordion_pad());
        let mut out = vec![];
        for ws in &self.workspaces {
            if let Some(mid) = self.monitor_of_ws(&ws.name) {
                out.extend(ws.tree.layout_with(self.area_of(mid), gap, pad));
            }
        }
        out
    }

    /// Tiled windows can't be moved or resized by hand: whatever the user did
    /// is undone. Windows whose app refuses the exact size are left alone
    /// (we only retry once the window changes again).
    fn enforce_tiling(&mut self) {
        if !self.config.layout.lock_tiled || self.drag.is_some() {
            return;
        }
        let pointer = self.backend.pointer();
        let down = pointer.is_some_and(|p| p.left_down);
        // Mouse activity (button held now, or just released) means a displaced
        // window is the user's doing, not an app quirk.
        let mouse_active = down || self.button_was_down;
        self.button_was_down = down;

        const MAX_RETRIES: u8 = 3;
        let mut dropped = vec![];
        for (id, target) in self.tiled_targets() {
            let Some(w) = self.windows.get(&id) else { continue };
            if w.hidden || w.floating {
                continue;
            }
            if w.frame.approx_eq(&target, 2.0) {
                self.retries.remove(&id); // it fits: forget past failures
                continue;
            }
            let settled = self.settled.get(&id).copied();
            let by_user = settled.map_or(true, |(_, got)| !got.approx_eq(&w.frame, 3.0));
            if by_user {
                self.retries.remove(&id); // the user did something new: start fresh
            }
            if mouse_active && by_user {
                if !down {
                    dropped.push((id, target, w.frame));
                }
                continue;
            }
            if let Some((t, got)) = settled {
                if t.approx_eq(&target, 1.0) && got.approx_eq(&w.frame, 2.0) {
                    let n = self.retries.entry(id).or_insert(0);
                    if *n >= MAX_RETRIES {
                        continue; // really can't do better (min size etc.)
                    }
                    *n += 1; // maybe the app was just slow: try again
                }
            }
            self.set_frame_checked(id, target);
        }
        for (id, target, frame) in dropped {
            self.manual_change(id, target, frame, pointer);
        }
    }

    /// The user dragged or resized a tiled window by hand and let go. Like i3:
    /// a moved window is re-attached where it was dropped, a resized border
    /// resizes the split. Either way the layout is recalculated afterwards.
    fn manual_change(&mut self, id: WindowId, target: Rect, frame: Rect, pointer: Option<Pointer>) {
        let resized = (frame.w - target.w).abs() > 6.0 || (frame.h - target.h).abs() > 6.0;
        if resized {
            self.border_drag(id, target, frame, pointer);
        } else {
            let (x, y) = pointer.map(|p| (p.x, p.y)).unwrap_or_else(|| frame.center());
            if let Err(e) = self.drop_tiled(id, x, y) {
                log::warn!("re-attaching window {id} failed: {e:#}");
            }
        }
        self.dirty = true; // flushed at the end of sync: everything is laid out again
    }

    /// A window border was dragged: move the matching split boundary.
    fn border_drag(&mut self, id: WindowId, target: Rect, frame: Rect, pointer: Option<Pointer>) {
        let ws = self.windows[&id].workspace.clone();
        let Some(mid) = self.monitor_of_ws(&ws) else { return };
        let (area, gap, pad) = (self.area_of(mid), self.gap(self.focused_monitor), self.accordion_pad());
        let idx = self.ws_index(&ws);
        let tree = &mut self.workspaces[idx].tree;
        let mut changed = false;
        const MOVED: f64 = 4.0;
        // The pointer must be at the edge that moved: that is what tells a border
        // drag apart from the green zoom button or an app resizing itself.
        const GRAB: f64 = 40.0;
        let at_x = |edge: f64| pointer.map_or(true, |p| (p.x - edge).abs() <= GRAB);
        let at_y = |edge: f64| pointer.map_or(true, |p| (p.y - edge).abs() <= GRAB);
        // A border counts when exactly one of the two opposite edges moved and the
        // pointer is at it (both moving = zoom / an app resizing itself: snap back).
        let (l, r) = ((frame.x - target.x).abs() > MOVED, (frame.right() - target.right()).abs() > MOVED);
        if l != r {
            if l && at_x(frame.x) {
                changed |= tree.resize_px(id, Orientation::Horizontal, target.x - frame.x, area, gap, pad, Some(Side::Before));
            } else if r && at_x(frame.right()) {
                changed |= tree.resize_px(id, Orientation::Horizontal, frame.right() - target.right(), area, gap, pad, Some(Side::After));
            }
        }
        let (t, b) = ((frame.y - target.y).abs() > MOVED, (frame.bottom() - target.bottom()).abs() > MOVED);
        if t != b {
            if t && at_y(frame.y) {
                changed |= tree.resize_px(id, Orientation::Vertical, target.y - frame.y, area, gap, pad, Some(Side::Before));
            } else if b && at_y(frame.bottom()) {
                changed |= tree.resize_px(id, Orientation::Vertical, frame.bottom() - target.bottom(), area, gap, pad, Some(Side::After));
            }
        }
        if !changed {
            log::debug!("window {id}: no neighbouring window to trade space with along that border, snapping back");
        }
    }

    fn dragged(&self, id: WindowId) -> Option<Dragged> {
        let w = self.windows.get(&id)?;
        Some(Dragged { id, app: w.app.clone(), app_id: w.app_id.clone(), title: w.title.clone() })
    }

    /// What releasing the tiled window `id` at `(x, y)` would do.
    pub fn plan_drop(&self, id: WindowId, x: f64, y: f64) -> Option<DropPlan> {
        let screens = self
            .visible
            .iter()
            .filter_map(|(&monitor, name)| {
                Some(Screen {
                    monitor,
                    frame: self.monitors.iter().find(|m| m.id == monitor)?.frame,
                    area: self.area_of(monitor),
                    gap: self.gap(monitor),
                    workspace: self.workspaces.iter().find(|w| &w.name == name)?,
                })
            })
            .collect();
        let mut tiles: Vec<&Window> = self
            .windows
            .values()
            .filter(|w| !w.hidden && !w.floating && self.monitor_of_ws(&w.workspace).is_some())
            .collect();
        // Most recently focused first: that one is on top of an accordion.
        let rank = |w: &Window| self.history.iter().position(|h| *h == w.id);
        tiles.sort_by(|a, b| rank(b).cmp(&rank(a)).then((a.frame.w * a.frame.h).total_cmp(&(b.frame.w * b.frame.h))));
        let scene = Scene {
            screens,
            tiles: tiles.iter().map(|w| (w.id, w.frame)).collect(),
            accordion_pad: self.accordion_pad(),
            min_tile: (self.config.layout.min_width as f64, self.config.layout.min_height as f64),
        };
        plan_drop(&scene, &self.dragged(id)?, x, y)
    }

    /// Re-attaches a dropped tiled window as [`plan_drop`] decided.
    fn drop_tiled(&mut self, id: WindowId, x: f64, y: f64) -> Result<()> {
        let (Some(plan), Some(dragged)) = (self.plan_drop(id, x, y), self.dragged(id)) else {
            return Ok(());
        };
        log::debug!("drop {id}: {} -> {:?}", plan.label, plan.rect);
        let from = self.windows[&id].workspace.clone();
        apply(&mut self.workspaces, &dragged, &plan.action);

        let swapped = match plan.action {
            DropAction::Swap { target } => Some(target),
            _ => None,
        };
        for moved in [Some(id), swapped].into_iter().flatten() {
            let now = self.workspaces.iter().find(|w| w.tree.contains(moved)).map(|w| w.name.clone());
            if let (Some(name), Some(w)) = (now, self.windows.get_mut(&moved)) {
                w.workspace = name;
            }
        }
        let to = self.windows[&id].workspace.clone();
        if swapped.is_none() && from != to {
            self.emit(Event::new("window_moved", id.to_string()).with("from", from).with("workspace", to));
        }
        self.focus_monitor_id(plan.monitor);
        let _ = self.focus_window(id);
        self.dirty = true;
        Ok(())
    }

    // --------------------------------------------------------- drop preview

    fn set_preview(&mut self, preview: Option<Preview>) {
        if self.preview != preview {
            self.backend.show_preview(preview.as_ref());
            self.preview = preview;
        }
    }

    fn preview_drop(&mut self, id: WindowId, x: f64, y: f64) {
        let plan = self.config.drop_preview.enabled.then(|| self.plan_drop(id, x, y)).flatten();
        let preview = plan.map(|p| Preview { rect: p.rect, label: p.label });
        self.set_preview(preview);
    }

    fn cancel_drag(&mut self) {
        self.held = None;
        if self.drag.take().is_some() {
            self.dirty = true;
        }
        self.set_preview(None);
    }

    /// Is a window being dragged? The daemon then calls [`Self::track_drag`]
    /// much more often than it syncs.
    pub fn title_drag_active(&self) -> bool {
        self.held.is_some() || self.button_was_down
    }

    /// Follows a plain title-bar drag of a tiled window: shows the preview while
    /// the button is held and performs the drop where it was released.
    pub fn track_drag(&mut self) -> Result<()> {
        if !self.config.layout.lock_tiled || self.drag.is_some() {
            return Ok(());
        }
        let Some(p) = self.backend.pointer() else { return Ok(()) };
        if !p.left_down {
            let Some(id) = self.held.take() else { return Ok(()) };
            self.set_preview(None);
            self.drop_tiled(id, p.x, p.y)?;
            self.button_was_down = false; // handled: not a second drop for `enforce_tiling`
            return self.flush();
        }
        if self.held.is_none() {
            self.held = self.find_held(p);
        }
        let Some(id) = self.held else { return Ok(()) };
        let Some(frame) = self.backend.frame(id) else { return Ok(()) };
        let target = self.tiled_targets().into_iter().find(|(i, _)| *i == id);
        if target.is_some_and(|(_, t)| self.displacement(id, frame, t).1) {
            // It is being resized after all: leave it to `enforce_tiling`.
            self.held = None;
            self.set_preview(None);
            return Ok(());
        }
        if let Some(w) = self.windows.get_mut(&id) {
            w.frame = frame;
        }
        self.preview_drop(id, p.x, p.y);
        Ok(())
    }

    /// Has the window been moved, or resized, from where it was left? "Left"
    /// means where we wanted it or what its app made of that.
    fn displacement(&self, id: WindowId, f: Rect, target: Rect) -> (bool, bool) {
        let got = self.settled.get(&id).map_or(target, |(_, got)| *got);
        let moved = |r: Rect| (f.x - r.x).abs() > 6.0 || (f.y - r.y).abs() > 6.0;
        let resized = |r: Rect| (f.w - r.w).abs() > 6.0 || (f.h - r.h).abs() > 6.0;
        (moved(target) && moved(got), resized(target) && resized(got))
    }

    /// The tiled window under the pointer that was moved (not resized) by hand.
    fn find_held(&mut self, p: Pointer) -> Option<WindowId> {
        // The frame trails the pointer a little during a fast drag.
        const SLACK: f64 = 100.0;
        for (id, target) in self.tiled_targets() {
            if self.windows.get(&id).map_or(true, |w| w.hidden || w.floating) {
                continue;
            }
            let Some(f) = self.backend.frame(id) else { continue };
            let under = p.x >= f.x - SLACK && p.x < f.right() + SLACK && p.y >= f.y - SLACK && p.y < f.bottom() + SLACK;
            let (moved, resized) = self.displacement(id, f, target);
            if under && moved && !resized {
                return Some(id);
            }
        }
        None
    }

    // ------------------------------------------------------- mouse dragging

    /// The window under a point; floating windows win over tiled ones.
    fn window_at(&self, x: f64, y: f64, exclude: Option<WindowId>, tiled_only: bool) -> Option<WindowId> {
        let area = |w: &Window| w.frame.w * w.frame.h;
        // Higher = focused more recently, i.e. on top of an accordion.
        let rank = |w: &Window| self.history.iter().position(|h| *h == w.id);
        self.windows
            .values()
            .filter(|w| !w.hidden && Some(w.id) != exclude && (!tiled_only || !w.floating))
            .filter(|w| self.monitor_of_ws(&w.workspace).is_some())
            .filter(|w| x >= w.frame.x && x < w.frame.right() && y >= w.frame.y && y < w.frame.bottom())
            .min_by(|a, b| {
                (!a.floating)
                    .cmp(&!b.floating)
                    .then_with(|| rank(b).cmp(&rank(a)))
                    .then(area(a).total_cmp(&area(b)))
            })
            .map(|w| w.id)
    }

    /// Handles one modifier+mouse event (move with one button, resize with the other).
    pub fn mouse(&mut self, ev: MouseEvent) -> Result<()> {
        match ev.phase {
            MousePhase::Press => self.drag_start(ev),
            MousePhase::Drag => self.drag_update(ev.x, ev.y),
            MousePhase::Release => {
                self.drag_update(ev.x, ev.y)?;
                self.drag_finish(ev.x, ev.y)
            }
            MousePhase::Cancel => {
                self.cancel_drag();
                self.flush()
            }
        }
    }

    fn drag_start(&mut self, ev: MouseEvent) -> Result<()> {
        if self.drag.is_some() {
            return Ok(());
        }
        let Some(id) = self.window_at(ev.x, ev.y, None, false) else { return Ok(()) };
        let w = &self.windows[&id];
        let (frame, floating, ws) = (w.frame, w.floating, w.workspace.clone());
        if let Some(m) = self.monitor_of_ws(&ws) {
            self.focus_monitor_id(m);
        }
        let _ = self.focus_window(id);
        let (cx, cy) = frame.center();
        self.drag = Some(Drag {
            id,
            action: ev.action,
            start: (ev.x, ev.y),
            last: (ev.x, ev.y),
            start_frame: frame,
            tiled: !floating,
            left: ev.x < cx,
            top: ev.y < cy,
        });
        Ok(())
    }

    fn drag_update(&mut self, x: f64, y: f64) -> Result<()> {
        let Some(d) = self.drag.clone() else { return Ok(()) };
        let (dx, dy) = (x - d.start.0, y - d.start.1);
        match (d.action, d.tiled) {
            (DragAction::Move, _) => {
                let (nx, ny) = (d.start_frame.x + dx, d.start_frame.y + dy);
                if let Err(e) = self.backend.move_to(d.id, nx, ny) {
                    log::debug!("move_to failed: {e:#}");
                }
                if let Some(w) = self.windows.get_mut(&d.id) {
                    w.frame.x = nx;
                    w.frame.y = ny;
                }
                if d.tiled {
                    self.preview_drop(d.id, x, y);
                }
            }
            (DragAction::Resize, false) => {
                let r = resize_rect(d.start_frame, dx, dy, d.left, d.top);
                if let Err(e) = self.backend.set_frame(d.id, r) {
                    log::debug!("set_frame failed: {e:#}");
                }
                if let Some(w) = self.windows.get_mut(&d.id) {
                    w.frame = r;
                }
            }
            (DragAction::Resize, true) => {
                // Move the boundary of the tiled window by the pointer delta.
                let (ddx, ddy) = (x - d.last.0, y - d.last.1);
                let ws = self.windows[&d.id].workspace.clone();
                if let Some(mid) = self.monitor_of_ws(&ws) {
                    let (area, gap, pad) = (self.area_of(mid), self.gap(self.focused_monitor), self.accordion_pad());
                    let idx = self.ws_index(&ws);
                    let tree = &mut self.workspaces[idx].tree;
                    let hx = if d.left { -ddx } else { ddx };
                    let vy = if d.top { -ddy } else { ddy };
                    if hx != 0.0 {
                        tree.resize_px(d.id, Orientation::Horizontal, hx, area, gap, pad, Some(if d.left { Side::Before } else { Side::After }));
                    }
                    if vy != 0.0 {
                        tree.resize_px(d.id, Orientation::Vertical, vy, area, gap, pad, Some(if d.top { Side::Before } else { Side::After }));
                    }
                    self.dirty = true;
                    self.flush()?;
                }
            }
        }
        if let Some(dd) = self.drag.as_mut() {
            dd.last = (x, y);
        }
        Ok(())
    }

    fn drag_finish(&mut self, x: f64, y: f64) -> Result<()> {
        let Some(d) = self.drag.take() else { return Ok(()) };
        self.set_preview(None);
        if d.tiled && d.action == DragAction::Move {
            self.drop_tiled(d.id, x, y)?;
        }
        self.dirty = true;
        self.flush()
    }

    // -------------------------------------------------------------- execute

    pub fn execute(&mut self, cmd: Command) -> Result<Option<String>> {
        let out = match cmd {
            Command::Focus { direction } => {
                self.focus_dir(direction)?;
                None
            }
            Command::FocusWindow { selector } => {
                let id = *self.select_nonempty(&selector)?.first().expect("non-empty");
                let ws = self.windows[&id].workspace.clone();
                self.switch_workspace(&ws)?;
                self.focus_window(id)?;
                None
            }
            Command::Move { direction } => {
                self.move_dir(direction)?;
                None
            }
            Command::FocusMonitor { target } => {
                let m = self.target_monitor(&target)?;
                self.focus_monitor_id(m);
                self.focus_any_or_clear()?;
                None
            }
            Command::MoveToMonitor { target, selector } => {
                let m = self.target_monitor(&target)?;
                let ws = self.visible.get(&m).cloned().ok_or_else(|| anyhow!("monitor shows no workspace"))?;
                let ids = self.select_nonempty(&selector)?;
                self.move_to_workspace(&ws, ids)?;
                None
            }
            Command::MoveWorkspaceToMonitor { target } => {
                let to = self.target_monitor(&target)?;
                let from = self.focused_monitor;
                if to != from {
                    let mine = self.visible.get(&from).cloned().unwrap_or_default();
                    let theirs = self.visible.get(&to).cloned().unwrap_or_default();
                    self.visible.insert(to, mine.clone());
                    self.visible.insert(from, theirs);
                    self.focused_monitor = to;
                    self.refresh_current();
                    self.dirty = true;
                    self.emit(Event::new("workspace_moved", mine).with("monitor", to.to_string()));
                }
                None
            }
            Command::Workspace { name } => {
                self.switch_workspace(&name)?;
                None
            }
            Command::MoveToWorkspace { name, selector } => {
                let ids = self.select_nonempty(&selector)?;
                self.move_to_workspace(&name, ids)?;
                None
            }
            Command::Float { mode, selector } => {
                for id in self.select_nonempty(&selector)? {
                    let cur = self.windows[&id].floating;
                    let target = match mode {
                        FloatMode::On => true,
                        FloatMode::Off => false,
                        FloatMode::Toggle => !cur,
                    };
                    self.set_floating(id, target);
                }
                None
            }
            Command::Close { selector } => {
                for id in self.select_nonempty(&selector)? {
                    self.backend.close(id)?;
                }
                None
            }
            Command::CloseOrQuit { selector } => {
                let ids = self.select_nonempty(&selector)?;
                let mut quitting = HashSet::new();
                for &id in &ids {
                    let Some(w) = self.windows.get(&id) else { continue };
                    let (pid, app_id) = (w.pid, w.app_id.clone());
                    let last = self.windows.values().filter(|w| w.pid == pid).all(|w| ids.contains(&w.id));
                    // Finder stays running; without a bundle id we can only close.
                    if last && !app_id.is_empty() && app_id != "com.apple.finder" {
                        if quitting.insert(pid) {
                            self.backend.quit(&app_id)?;
                        }
                    } else {
                        self.backend.close(id)?;
                    }
                }
                None
            }
            Command::Frame { rect, selector } => {
                for id in self.select_nonempty(&selector)? {
                    self.set_floating(id, true);
                    let visible = self.monitor_of_ws(&self.windows[&id].workspace).is_some();
                    if let Some(w) = self.windows.get_mut(&id) {
                        w.frame = rect;
                    }
                    if visible {
                        self.backend.set_frame(id, rect)?;
                    }
                }
                None
            }
            Command::Split { orientation } => {
                let idx = self.current_idx();
                self.workspaces[idx].next_split = Some(orientation);
                None
            }
            Command::Flip => {
                let f = self.focused.ok_or_else(|| anyhow!("no focused window"))?;
                let idx = self.current_idx();
                if self.workspaces[idx].tree.toggle_parent(f) {
                    self.dirty = true;
                }
                None
            }
            Command::Layout { layout } => {
                let f = self.focused.ok_or_else(|| anyhow!("no focused window"))?;
                let idx = self.current_idx();
                if !self.workspaces[idx].tree.set_parent_layout(f, layout) {
                    bail!("focused window is not tiled");
                }
                self.dirty = true;
                None
            }
            Command::Resize { dimension, percent } => {
                let f = self.focused.ok_or_else(|| anyhow!("no focused window"))?;
                let axis = match dimension {
                    Dimension::Width => Orientation::Horizontal,
                    Dimension::Height => Orientation::Vertical,
                };
                let idx = self.current_idx();
                if !self.workspaces[idx].tree.resize(f, axis, percent as f64 / 100.0) {
                    bail!("focused window cannot be resized along that axis");
                }
                self.dirty = true;
                None
            }
            Command::Balance { all } => {
                if all {
                    for ws in &mut self.workspaces {
                        ws.tree.balance();
                    }
                } else {
                    let idx = self.current_idx();
                    self.workspaces[idx].tree.balance();
                }
                self.dirty = true;
                None
            }
            Command::Retile => {
                // Force every tiled window to be re-placed.
                for w in self.windows.values_mut() {
                    w.hidden = w.hidden || !w.floating;
                }
                self.dirty = true;
                None
            }
            Command::ListWindows { selector } => {
                let ids = if selector.is_empty() {
                    self.windows.keys().copied().collect()
                } else {
                    self.select(&selector)?
                };
                let list: Vec<_> = ids.iter().filter_map(|id| self.windows.get(id)).collect();
                Some(serde_json::to_string_pretty(&list)?)
            }
            Command::ListWorkspaces => {
                let list: Vec<_> = self
                    .workspaces
                    .iter()
                    .map(|ws| {
                        let count = self.windows.values().filter(|w| w.workspace == ws.name).count();
                        json!({
                            "name": ws.name,
                            "windows": count,
                            "current": ws.name == self.current,
                            "monitor": self.monitor_of_ws(&ws.name),
                        })
                    })
                    .collect();
                Some(serde_json::to_string_pretty(&list)?)
            }
            Command::ListMonitors => {
                let list: Vec<_> = sorted(&self.monitors)
                    .iter()
                    .map(|m| {
                        let ws = self.visible.get(&m.id);
                        let count = self
                            .windows
                            .values()
                            .filter(|w| Some(&w.workspace) == ws)
                            .count();
                        json!({
                            "id": m.id,
                            "name": m.name,
                            "main": m.main,
                            "focused": m.id == self.focused_monitor,
                            "frame": m.frame,
                            "workspace": ws,
                            "windows": count,
                        })
                    })
                    .collect();
                Some(serde_json::to_string_pretty(&list)?)
            }
            Command::Status => Some(serde_json::to_string_pretty(&json!({
                "workspace": self.current,
                "monitor": self.focused_monitor,
                "monitors": self.monitors.len(),
                "focused_window": self.focused,
                "windows": self.windows.len(),
                "workspaces": self.workspaces.iter().map(|w| &w.name).collect::<Vec<_>>(),
            }))?),
        };
        self.flush()?;
        Ok(out)
    }
}

/// New frame for a floating window resized from the corner nearest the grab point.
fn resize_rect(f: Rect, dx: f64, dy: f64, left: bool, top: bool) -> Rect {
    const MIN_W: f64 = 120.0;
    const MIN_H: f64 = 80.0;
    let (x, w) = if left {
        let w = (f.w - dx).max(MIN_W);
        (f.right() - w, w)
    } else {
        (f.x, (f.w + dx).max(MIN_W))
    };
    let (y, h) = if top {
        let h = (f.h - dy).max(MIN_H);
        (f.bottom() - h, h)
    } else {
        (f.y, (f.h + dy).max(MIN_H))
    };
    Rect::new(x, y, w, h)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::config::{Config, Rule};
    use crate::infrastructure::platform::mock::MockBackend;

    fn setup(config: Config) -> (WindowManager, MockBackend) {
        let backend = MockBackend::new(Rect::new(0.0, 0.0, 1000.0, 600.0));
        let mut config = config;
        config.gaps.inner = 0;
        config.gaps.outer = crate::application::config::Outer { left: 0, right: 0, top: 0, bottom: 0 };
        let m = WindowManager::new(Box::new(backend.clone()), config).unwrap();
        (m, backend)
    }

    fn names(m: &mut WindowManager) -> Vec<String> {
        m.take_events().into_iter().map(|e| format!("{}:{}", e.name, e.payload)).collect()
    }

    fn sel(ids: &[u32]) -> Selector {
        Selector { ids: ids.to_vec(), ..Default::default() }
    }

    #[test]
    fn tiles_new_windows_and_reacts_to_close() {
        let (mut m, b) = setup(Config::default());
        b.add_window(1, "A", "one");
        b.add_window(2, "B", "two");
        m.sync().unwrap();
        assert_eq!(b.frame(1), Rect::new(0.0, 0.0, 500.0, 600.0));
        assert_eq!(b.frame(2), Rect::new(500.0, 0.0, 500.0, 600.0));
        assert!(names(&mut m).contains(&"window_created:2".to_string()));

        b.remove_window(2);
        m.sync().unwrap();
        assert_eq!(b.frame(1), Rect::new(0.0, 0.0, 1000.0, 600.0));
        assert!(names(&mut m).contains(&"window_destroyed:2".to_string()));
    }

    #[test]
    fn workspaces_hide_and_restore() {
        let (mut m, b) = setup(Config::default());
        b.add_window(1, "A", "one");
        m.sync().unwrap();
        m.execute(Command::Workspace { name: "2".into() }).unwrap();
        assert!(b.frame(1).x >= 999.0, "window parked off-screen");
        b.add_window(2, "B", "two");
        m.sync().unwrap();
        assert_eq!(b.frame(2), Rect::new(0.0, 0.0, 1000.0, 600.0));
        m.execute(Command::Workspace { name: "1".into() }).unwrap();
        assert_eq!(b.frame(1), Rect::new(0.0, 0.0, 1000.0, 600.0));
        assert!(b.frame(2).x >= 999.0);
        let ev = names(&mut m);
        assert!(ev.contains(&"workspace_changed:2".to_string()));
        assert!(ev.contains(&"workspace_changed:1".to_string()));
    }

    #[test]
    fn rules_place_and_ignore() {
        let cfg = Config {
            rules: vec![
                Rule { app: Some("^Slack$".into()), workspace: Some("4".into()), ..Default::default() },
                Rule { app: Some("^Popup$".into()), ignore: true, ..Default::default() },
                Rule { title: Some("^Calc".into()), floating: Some(true), ..Default::default() },
            ],
            ..Default::default()
        };
        let (mut m, b) = setup(cfg);
        b.add_window(1, "Term", "t");
        b.add_window(2, "Slack", "s");
        b.add_window(3, "Popup", "p");
        b.add_window(4, "Calculator", "Calc");
        m.sync().unwrap();
        assert!(b.frame(2).x >= 999.0, "slack lives on hidden workspace 4");
        assert_eq!(b.frame(3), Rect::new(50.0, 50.0, 400.0, 300.0), "ignored window untouched");
        assert_eq!(b.frame(4), Rect::new(50.0, 50.0, 400.0, 300.0), "floating window untouched");
        assert_eq!(b.frame(1), Rect::new(0.0, 0.0, 1000.0, 600.0));
    }

    #[test]
    fn selectors_move_multiple_windows() {
        let (mut m, b) = setup(Config::default());
        for (i, app) in ["Chrome", "Chrome", "Term"].iter().enumerate() {
            b.add_window(i as u32 + 1, app, "x");
        }
        m.sync().unwrap();
        m.execute(Command::MoveToWorkspace {
            name: "3".into(),
            selector: Selector { app: Some("Chrome".into()), ..Default::default() },
        })
        .unwrap();
        assert!(b.frame(1).x >= 999.0 && b.frame(2).x >= 999.0);
        assert_eq!(b.frame(3), Rect::new(0.0, 0.0, 1000.0, 600.0));
        let out = m.execute(Command::ListWindows { selector: Selector { workspace: Some("3".into()), ..Default::default() } }).unwrap().unwrap();
        assert_eq!(serde_json::from_str::<Vec<serde_json::Value>>(&out).unwrap().len(), 2);
    }

    #[test]
    fn focus_move_resize_float_frame() {
        let (mut m, b) = setup(Config::default());
        b.add_window(1, "A", "");
        b.add_window(2, "B", "");
        m.sync().unwrap(); // focus ends on 2 (right)
        m.execute(Command::Focus { direction: Direction::Left }).unwrap();
        assert_eq!(b.0.borrow().focused, Some(1));
        m.execute(Command::Resize { dimension: Dimension::Width, percent: 10 }).unwrap();
        assert!((b.frame(1).w - 600.0).abs() < 1e-6);
        m.execute(Command::Move { direction: Direction::Right }).unwrap();
        assert_eq!(b.frame(1).x, 600.0 - 0.0); // swapped: window 1 is now on the right
        m.execute(Command::Float { mode: FloatMode::On, selector: sel(&[1]) }).unwrap();
        assert_eq!(b.frame(2), Rect::new(0.0, 0.0, 1000.0, 600.0));
        let r = Rect::new(10.0, 20.0, 300.0, 200.0);
        m.execute(Command::Frame { rect: r, selector: sel(&[1, 2]) }).unwrap();
        assert_eq!(b.frame(1), r);
        assert_eq!(b.frame(2), r);
    }

    #[test]
    fn close_and_errors() {
        let (mut m, b) = setup(Config::default());
        b.add_window(1, "A", "");
        m.sync().unwrap();
        assert!(m.execute(Command::Close { selector: sel(&[99]) }).is_err());
        m.execute(Command::Close { selector: Selector { all: true, ..Default::default() } }).unwrap();
        m.sync().unwrap();
        assert!(b.0.borrow().windows.is_empty());
    }

    #[test]
    fn user_focus_change_switches_workspace() {
        let (mut m, b) = setup(Config::default());
        b.add_window(1, "A", "");
        b.add_window(2, "B", "");
        m.sync().unwrap();
        m.execute(Command::MoveToWorkspace { name: "2".into(), selector: sel(&[1]) }).unwrap();
        b.0.borrow_mut().focused = Some(2);
        m.sync().unwrap();
        b.0.borrow_mut().focused = Some(1); // user Cmd-Tabs to the hidden window
        m.sync().unwrap();
        let st = m.execute(Command::Status).unwrap().unwrap();
        assert!(st.contains("\"workspace\": \"2\""), "{st}");
    }

    // ---------------------------------------------------------------- multi-monitor

    const M1: Rect = Rect::new(0.0, 0.0, 1000.0, 600.0);
    const M2: Rect = Rect::new(1000.0, 0.0, 800.0, 600.0);

    fn setup2(config: Config) -> (WindowManager, MockBackend) {
        let backend = MockBackend::with_monitors(&[M1, M2]);
        let mut config = config;
        config.gaps.inner = 0;
        config.gaps.outer = crate::application::config::Outer { left: 0, right: 0, top: 0, bottom: 0 };
        let m = WindowManager::new(Box::new(backend.clone()), config).unwrap();
        (m, backend)
    }

    fn status(m: &mut WindowManager) -> serde_json::Value {
        serde_json::from_str(&m.execute(Command::Status).unwrap().unwrap()).unwrap()
    }

    #[test]
    fn each_monitor_tiles_its_own_windows() {
        let (mut m, b) = setup2(Config::default());
        b.add_window_at(1, "A", Rect::new(100.0, 100.0, 300.0, 200.0)); // on monitor 1
        b.add_window_at(2, "B", Rect::new(1100.0, 100.0, 300.0, 200.0)); // on monitor 2
        m.sync().unwrap();
        assert_eq!(b.frame(1), M1);
        assert_eq!(b.frame(2), M2);
        let out = m.execute(Command::ListMonitors).unwrap().unwrap();
        let v: Vec<serde_json::Value> = serde_json::from_str(&out).unwrap();
        assert_eq!(v[0]["workspace"], "1");
        assert_eq!(v[1]["workspace"], "2");
    }

    #[test]
    fn focus_and_move_cross_the_monitor_edge() {
        let (mut m, b) = setup2(Config::default());
        b.add_window_at(1, "A", Rect::new(100.0, 100.0, 300.0, 200.0));
        b.add_window_at(2, "B", Rect::new(1100.0, 100.0, 300.0, 200.0));
        m.sync().unwrap();
        m.execute(Command::FocusWindow { selector: sel(&[1]) }).unwrap();
        m.execute(Command::Focus { direction: Direction::Right }).unwrap();
        assert_eq!(b.0.borrow().focused, Some(2));
        assert_eq!(status(&mut m)["monitor"], 2);
        m.execute(Command::Focus { direction: Direction::Left }).unwrap();
        assert_eq!(b.0.borrow().focused, Some(1));

        // pushing window 1 right past the edge sends it to monitor 2 and follows it
        m.execute(Command::Move { direction: Direction::Right }).unwrap();
        assert_eq!(status(&mut m)["monitor"], 2);
        assert_eq!(b.0.borrow().focused, Some(1));
        assert_eq!(b.frame(1).w, 400.0);
        assert_eq!(b.frame(2).w, 400.0);
    }

    #[test]
    fn move_to_monitor_and_selector() {
        let (mut m, b) = setup2(Config::default());
        b.add_window_at(1, "Slack", Rect::new(100.0, 100.0, 300.0, 200.0));
        b.add_window_at(2, "Slack", Rect::new(120.0, 120.0, 300.0, 200.0));
        b.add_window_at(3, "Term", Rect::new(1100.0, 100.0, 300.0, 200.0));
        m.sync().unwrap();
        m.execute(Command::MoveToMonitor {
            target: MonitorTarget::Index(2),
            selector: Selector { app: Some("Slack".into()), ..Default::default() },
        })
        .unwrap();
        for id in [1, 2, 3] {
            assert!((b.frame(id).w - 800.0 / 3.0).abs() < 1e-6, "window {id}: {:?}", b.frame(id));
            assert!(b.frame(id).x >= 1000.0);
        }
        let out = m
            .execute(Command::ListWindows {
                selector: Selector { monitor: Some(MonitorTarget::Index(2)), ..Default::default() },
            })
            .unwrap()
            .unwrap();
        assert_eq!(serde_json::from_str::<Vec<serde_json::Value>>(&out).unwrap().len(), 3);
    }

    #[test]
    fn workspace_switch_respects_monitors_and_pins() {
        let mut cfg = Config::default();
        cfg.monitors.assign.insert("3".into(), "2".into());
        let (mut m, b) = setup2(cfg);
        b.add_window_at(1, "A", Rect::new(100.0, 100.0, 300.0, 200.0));
        b.add_window_at(2, "B", Rect::new(1100.0, 100.0, 300.0, 200.0));
        m.sync().unwrap();
        // pinned to monitor 2 -> monitor 2 shows "3" from the start, not "2"
        let out = m.execute(Command::ListMonitors).unwrap().unwrap();
        let v: Vec<serde_json::Value> = serde_json::from_str(&out).unwrap();
        assert_eq!(v[1]["workspace"], "3");

        // "3" is already visible on monitor 2: just jump there, nothing is hidden
        m.execute(Command::Workspace { name: "3".into() }).unwrap();
        assert_eq!(status(&mut m)["monitor"], 2);
        assert_eq!(b.frame(1), M1);

        // "5" has no pin: it replaces the workspace on the focused monitor
        m.execute(Command::Workspace { name: "5".into() }).unwrap();
        assert!(b.frame(2).x >= 1799.0, "workspace 3 hidden");
        assert_eq!(status(&mut m)["workspace"], "5");

        // swap the current workspace onto monitor 1
        m.execute(Command::MoveWorkspaceToMonitor { target: MonitorTarget::Main }).unwrap();
        assert_eq!(status(&mut m)["monitor"], 1);
        assert_eq!(status(&mut m)["workspace"], "5");
        assert_eq!(b.frame(1), M2, "workspaces swapped: 1 now lives on monitor 2");
    }

    #[test]
    fn dragging_a_window_to_another_monitor_changes_its_workspace() {
        let mut cfg = Config::default();
        cfg.layout.lock_tiled = false; // free dragging: tiled windows may leave their monitor
        let (mut m, b) = setup2(cfg);
        b.add_window_at(1, "A", Rect::new(100.0, 100.0, 300.0, 200.0));
        b.add_window_at(2, "B", Rect::new(1100.0, 100.0, 300.0, 200.0));
        m.sync().unwrap();
        b.set_window_frame(1, Rect::new(1300.0, 200.0, 300.0, 200.0)); // user drags it over
        m.sync().unwrap();
        assert_eq!(b.frame(1).w, 400.0);
        assert_eq!(b.frame(2).w, 400.0);
    }

    #[test]
    fn default_layout_floating_with_tiling_rule() {
        let mut cfg = Config::default();
        cfg.general.default_layout = DefaultLayout::Floating;
        cfg.rules.push(Rule { app: Some("^Term$".into()), floating: Some(false), ..Default::default() });
        let (mut m, b) = setup(cfg);
        b.add_window(1, "Notes", "");
        b.add_window(2, "Term", "");
        m.sync().unwrap();
        assert_eq!(b.frame(1), Rect::new(50.0, 50.0, 400.0, 300.0), "floats: untouched");
        assert_eq!(b.frame(2), Rect::new(0.0, 0.0, 1000.0, 600.0), "tiled by rule");
    }

    #[test]
    fn unplugging_a_monitor_is_survivable() {
        let (mut m, b) = setup2(Config::default());
        b.add_window_at(1, "A", Rect::new(100.0, 100.0, 300.0, 200.0));
        b.add_window_at(2, "B", Rect::new(1100.0, 100.0, 300.0, 200.0));
        m.sync().unwrap();
        b.set_monitors(&[M1]);
        m.sync().unwrap();
        assert!(m.take_events().iter().any(|e| e.name == "monitors_changed"));
        assert_eq!(b.frame(1), M1);
        assert!(b.frame(2).x >= 999.0, "its workspace is no longer shown, window parked");
        // plug it back: the monitor gets a workspace again
        b.set_monitors(&[M1, M2]);
        m.sync().unwrap();
        assert_eq!(status(&mut m)["monitors"], 2);
    }

    // ------------------------------------------- locking, predefined tree, mouse

    use crate::domain::geometry::ContainerLayout;
    use crate::domain::mouse::{DragAction, MouseEvent, MousePhase};

    fn with_tree(m: &mut WindowManager, json: &str) {
        m.set_tree(Some(serde_json::from_str(json).unwrap())).unwrap();
    }

    fn near(a: Rect, x: f64, y: f64, w: f64, h: f64) -> bool {
        (a.x - x).abs() < 0.01 && (a.y - y).abs() < 0.01 && (a.w - w).abs() < 0.01 && (a.h - h).abs() < 0.01
    }

    fn mouse(phase: MousePhase, action: DragAction, x: f64, y: f64) -> MouseEvent {
        MouseEvent { phase, action, x, y }
    }

    #[test]
    fn tiled_windows_snap_back_when_dragged() {
        let (mut m, b) = setup(Config::default());
        b.add_window(1, "A", "");
        b.add_window(2, "B", "");
        m.sync().unwrap();
        b.set_window_frame(1, Rect::new(300.0, 200.0, 400.0, 300.0)); // user drags / resizes it
        m.sync().unwrap();
        assert_eq!(b.frame(1), Rect::new(0.0, 0.0, 500.0, 600.0));
        assert_eq!(b.frame(2), Rect::new(500.0, 0.0, 500.0, 600.0));
    }

    #[test]
    fn lock_can_be_turned_off() {
        let mut cfg = Config::default();
        cfg.layout.lock_tiled = false;
        let (mut m, b) = setup(cfg);
        b.add_window(1, "A", "");
        m.sync().unwrap();
        let free = Rect::new(300.0, 200.0, 400.0, 300.0);
        b.set_window_frame(1, free);
        m.sync().unwrap();
        assert_eq!(b.frame(1), free);
    }

    #[test]
    fn stubborn_windows_do_not_cause_a_retry_loop() {
        let (mut m, b) = setup(Config::default());
        b.add_window(1, "A", "");
        b.add_window(2, "B", "");
        m.sync().unwrap();
        b.set_stubborn(2); // app that refuses the size we ask for
        b.set_window_frame(2, Rect::new(700.0, 100.0, 300.0, 300.0));
        let before = b.count("set_frame 2");
        for _ in 0..6 {
            m.sync().unwrap();
        }
        assert_eq!(b.count("set_frame 2") - before, 4, "first attempt + 3 retries, then left alone");
        // ...but if the user moves it again we try again
        b.set_window_frame(2, Rect::new(650.0, 80.0, 300.0, 300.0));
        m.sync().unwrap();
        assert_eq!(b.count("set_frame 2") - before, 5);
    }

    const CODING: &str = r#"{ "workspaces": [ { "name": "1", "root": { "layout": "horizontal", "children": [
        { "window": { "app": "^Code$" }, "size": "2/3" },
        { "layout": "vertical", "children": [
            { "window": { "app": "^Term$" } }, { "window": { "app": "^Safari$" } } ] } ] } } ] }"#;

    #[test]
    fn predefined_tree_places_windows_by_slot() {
        let (mut m, b) = setup(Config::default());
        with_tree(&mut m, CODING);
        b.add_window(1, "Term", "");
        m.sync().unwrap();
        assert!(near(b.frame(1), 0.0, 0.0, 1000.0, 600.0), "alone it fills the screen");
        b.add_window(2, "Code", "");
        m.sync().unwrap();
        assert!(near(b.frame(2), 0.0, 0.0, 2000.0 / 3.0, 600.0), "editor gets 2/3");
        assert!(near(b.frame(1), 2000.0 / 3.0, 0.0, 1000.0 / 3.0, 600.0));
        b.add_window(3, "Safari", "");
        m.sync().unwrap();
        assert!(near(b.frame(1), 2000.0 / 3.0, 0.0, 1000.0 / 3.0, 300.0), "terminal on top");
        assert!(near(b.frame(3), 2000.0 / 3.0, 300.0, 1000.0 / 3.0, 300.0), "browser below");

        // closing a window keeps the shape; reopening refills its slot
        b.remove_window(1);
        m.sync().unwrap();
        assert!(near(b.frame(3), 2000.0 / 3.0, 0.0, 1000.0 / 3.0, 600.0));
        assert!(near(b.frame(2), 0.0, 0.0, 2000.0 / 3.0, 600.0), "still 2/3");
        b.add_window(4, "Term", "");
        m.sync().unwrap();
        assert!(near(b.frame(4), 2000.0 / 3.0, 0.0, 1000.0 / 3.0, 300.0), "back in its slot");
    }

    #[test]
    fn slots_route_windows_to_their_workspace() {
        let (mut m, b) = setup(Config::default());
        with_tree(
            &mut m,
            r#"{ "workspaces": [ { "name": "4", "root": { "layout": "accordion-vertical", "children": [
                { "window": { "app": "^Slack$" } }, { "window": { "app": "^Mail$" } } ] } } ] }"#,
        );
        b.add_window(1, "Term", "");
        b.add_window(2, "Slack", ""); // lands on workspace 4, which is not shown
        m.sync().unwrap();
        assert!(near(b.frame(1), 0.0, 0.0, 1000.0, 600.0));
        assert!(b.frame(2).x >= 999.0, "parked on hidden workspace 4");
        m.execute(Command::Workspace { name: "4".into() }).unwrap();
        b.add_window(3, "Mail", "");
        m.sync().unwrap();
        // accordion: both stacked, offset by the 30px padding
        assert!(near(b.frame(2), 0.0, 0.0, 1000.0, 570.0));
        assert!(near(b.frame(3), 0.0, 30.0, 1000.0, 570.0));
    }

    #[test]
    fn catch_all_slots_share_equally() {
        let (mut m, b) = setup(Config::default());
        with_tree(
            &mut m,
            r#"{ "workspaces": [ { "name": "3", "root": { "children": [
                { "window": {} }, { "window": {} }, { "window": {} } ] } } ] }"#,
        );
        m.execute(Command::Workspace { name: "3".into() }).unwrap();
        for id in 1..=3 {
            b.add_window(id, &format!("App{id}"), "");
        }
        m.sync().unwrap();
        for (i, id) in (1..=3).enumerate() {
            assert!(near(b.frame(id), 1000.0 / 3.0 * i as f64, 0.0, 1000.0 / 3.0, 600.0), "window {id}");
        }
    }

    #[test]
    fn moving_a_window_by_hand_is_not_undone_by_slots() {
        let (mut m, b) = setup(Config::default());
        with_tree(&mut m, CODING);
        b.add_window(1, "Term", "");
        m.sync().unwrap();
        m.execute(Command::MoveToWorkspace { name: "2".into(), selector: sel(&[1]) }).unwrap();
        m.sync().unwrap();
        let out = m.execute(Command::ListWindows { selector: sel(&[1]) }).unwrap().unwrap();
        assert!(out.contains("\"workspace\": \"2\""), "{out}");
    }

    #[test]
    fn predefined_floating_size_and_position() {
        let mut cfg = Config::default();
        cfg.rules.push(Rule { app: Some("^Widget$".into()), floating: Some(true), ..Default::default() });
        let (mut m, b) = setup(cfg);
        with_tree(
            &mut m,
            r#"{ "floating": [ { "match": { "app": "^Calculator$" },
                                 "size": { "width": 360, "height": 520 }, "position": "top-right" } ],
                 "floating_defaults": { "size": { "width": "50%", "height": "60%" }, "position": "center" } }"#,
        );
        b.add_window(1, "Calculator", "");
        b.add_window(2, "Widget", "");
        b.add_window(3, "Term", "");
        m.sync().unwrap();
        assert!(near(b.frame(1), 640.0, 0.0, 360.0, 520.0), "{:?}", b.frame(1));
        assert!(near(b.frame(2), 250.0, 120.0, 500.0, 360.0), "defaults for other floating windows");
        assert!(near(b.frame(3), 0.0, 0.0, 1000.0, 600.0), "tiled windows are unaffected");
    }

    #[test]
    fn layout_command_switches_to_accordion() {
        let (mut m, b) = setup(Config::default());
        b.add_window(1, "A", "");
        b.add_window(2, "B", "");
        m.sync().unwrap();
        let layout: ContainerLayout = "accordion-horizontal".parse().unwrap();
        m.execute(Command::Layout { layout }).unwrap();
        assert!(near(b.frame(1), 0.0, 0.0, 970.0, 600.0));
        assert!(near(b.frame(2), 30.0, 0.0, 970.0, 600.0));
    }

    #[test]
    fn mouse_moves_and_resizes_floating_windows() {
        let (mut m, b) = setup(Config::default());
        b.add_window(1, "A", ""); // 50,50 400x300
        m.sync().unwrap();
        m.execute(Command::Float { mode: FloatMode::On, selector: sel(&[1]) }).unwrap();
        b.set_window_frame(1, Rect::new(50.0, 50.0, 400.0, 300.0));
        m.sync().unwrap();

        m.mouse(mouse(MousePhase::Press, DragAction::Move, 100.0, 100.0)).unwrap();
        m.mouse(mouse(MousePhase::Drag, DragAction::Move, 130.0, 120.0)).unwrap();
        m.mouse(mouse(MousePhase::Release, DragAction::Move, 150.0, 130.0)).unwrap();
        assert!(near(b.frame(1), 100.0, 80.0, 400.0, 300.0), "{:?}", b.frame(1));

        // grab near the bottom-right corner and pull
        m.mouse(mouse(MousePhase::Press, DragAction::Resize, 490.0, 370.0)).unwrap();
        m.mouse(mouse(MousePhase::Release, DragAction::Resize, 590.0, 420.0)).unwrap();
        assert!(near(b.frame(1), 100.0, 80.0, 500.0, 350.0), "{:?}", b.frame(1));

        // grab near the top-left corner and pull: the opposite corner stays put
        m.mouse(mouse(MousePhase::Press, DragAction::Resize, 110.0, 90.0)).unwrap();
        m.mouse(mouse(MousePhase::Release, DragAction::Resize, 160.0, 120.0)).unwrap();
        assert!(near(b.frame(1), 150.0, 110.0, 450.0, 320.0), "{:?}", b.frame(1));
    }

    #[test]
    fn mouse_drop_swaps_tiled_windows() {
        let (mut m, b) = setup(Config::default());
        b.add_window(1, "A", "");
        b.add_window(2, "B", "");
        m.sync().unwrap();
        m.mouse(mouse(MousePhase::Press, DragAction::Move, 100.0, 100.0)).unwrap();
        m.mouse(mouse(MousePhase::Drag, DragAction::Move, 600.0, 120.0)).unwrap();
        // it follows the pointer (+500,+20), and layout enforcement stays out of the way
        m.sync().unwrap();
        assert!(near(b.frame(1), 500.0, 20.0, 500.0, 600.0), "{:?}", b.frame(1));
        m.mouse(mouse(MousePhase::Release, DragAction::Move, 640.0, 300.0)).unwrap(); // B, off centre
        assert!(near(b.frame(1), 500.0, 0.0, 500.0, 600.0));
        assert!(near(b.frame(2), 0.0, 0.0, 500.0, 600.0));
    }

    #[test]
    fn mouse_drop_without_target_returns_to_layout() {
        let (mut m, b) = setup(Config::default());
        b.add_window(1, "A", "");
        b.add_window(2, "B", "");
        m.sync().unwrap();
        m.mouse(mouse(MousePhase::Press, DragAction::Move, 100.0, 100.0)).unwrap();
        m.mouse(mouse(MousePhase::Release, DragAction::Move, 100.0, 900.0)).unwrap(); // dropped nowhere
        assert!(near(b.frame(1), 0.0, 0.0, 500.0, 600.0));
    }

    #[test]
    fn mouse_resizes_the_split_of_tiled_windows() {
        let (mut m, b) = setup(Config::default());
        b.add_window(1, "A", "");
        b.add_window(2, "B", "");
        m.sync().unwrap();
        m.mouse(mouse(MousePhase::Press, DragAction::Resize, 450.0, 300.0)).unwrap(); // right half of A
        m.mouse(mouse(MousePhase::Drag, DragAction::Resize, 500.0, 300.0)).unwrap();
        m.mouse(mouse(MousePhase::Release, DragAction::Resize, 550.0, 300.0)).unwrap();
        assert!(near(b.frame(1), 0.0, 0.0, 600.0, 600.0), "{:?}", b.frame(1));
        assert!(near(b.frame(2), 600.0, 0.0, 400.0, 600.0), "{:?}", b.frame(2));
        m.sync().unwrap();
        assert!(near(b.frame(1), 0.0, 0.0, 600.0, 600.0), "the new split sticks");
    }

    #[test]
    fn mouse_drop_on_a_window_of_another_monitor_swaps_them() {
        let (mut m, b) = setup2(Config::default());
        b.add_window_at(1, "A", Rect::new(100.0, 100.0, 300.0, 200.0));
        b.add_window_at(2, "B", Rect::new(1100.0, 100.0, 300.0, 200.0));
        m.sync().unwrap();
        m.mouse(mouse(MousePhase::Press, DragAction::Move, 200.0, 200.0)).unwrap();
        m.mouse(mouse(MousePhase::Release, DragAction::Move, 1224.0, 300.0)).unwrap(); // B, off centre
        assert!(near(b.frame(1), 1000.0, 0.0, 800.0, 600.0), "{:?}", b.frame(1));
        assert!(near(b.frame(2), 0.0, 0.0, 1000.0, 600.0), "{:?}", b.frame(2));
        m.sync().unwrap();
        assert!(near(b.frame(1), 1000.0, 0.0, 800.0, 600.0), "swap sticks");
    }

    #[test]
    fn mouse_drop_on_an_empty_monitor_moves_the_window_there() {
        let (mut m, b) = setup2(Config::default());
        b.add_window_at(1, "A", Rect::new(100.0, 100.0, 300.0, 200.0));
        b.add_window_at(2, "B", Rect::new(120.0, 120.0, 300.0, 200.0));
        m.sync().unwrap(); // both on monitor 1, monitor 2 shows an empty workspace
        m.mouse(mouse(MousePhase::Press, DragAction::Move, 200.0, 200.0)).unwrap();
        m.mouse(mouse(MousePhase::Release, DragAction::Move, 1500.0, 300.0)).unwrap();
        let moved = if b.frame(1).x >= 1000.0 { 1 } else { 2 };
        assert!(near(b.frame(moved), 1000.0, 0.0, 800.0, 600.0), "{:?}", b.frame(moved));
    }

    #[test]
    fn tiled_windows_cannot_be_dragged_to_another_monitor_by_hand() {
        let (mut m, b) = setup2(Config::default());
        b.add_window_at(1, "A", Rect::new(100.0, 100.0, 300.0, 200.0));
        b.add_window_at(2, "B", Rect::new(1100.0, 100.0, 300.0, 200.0));
        m.sync().unwrap();
        b.set_window_frame(1, Rect::new(1300.0, 200.0, 300.0, 200.0)); // plain drag, no modifier
        m.sync().unwrap();
        assert_eq!(b.frame(1), M1, "snapped back");
        assert_eq!(b.frame(2), M2);
    }

    #[test]
    fn floating_windows_dragged_to_another_monitor_change_workspace() {
        let (mut m, b) = setup2(Config::default());
        b.add_window_at(1, "A", Rect::new(100.0, 100.0, 300.0, 200.0));
        m.sync().unwrap();
        m.execute(Command::Float { mode: FloatMode::On, selector: sel(&[1]) }).unwrap();
        b.set_window_frame(1, Rect::new(1300.0, 200.0, 300.0, 200.0));
        m.sync().unwrap();
        let out = m.execute(Command::ListWindows { selector: sel(&[1]) }).unwrap().unwrap();
        assert!(out.contains("\"workspace\": \"2\""), "{out}");
    }

    #[test]
    fn background_windows_do_not_steal_the_workspace() {
        let (mut m, b) = setup(Config::default());
        with_tree(
            &mut m,
            r#"{ "workspaces": [ { "name": "4", "root": { "children": [ { "window": { "app": "^Slack$" } } ] } } ] }"#,
        );
        b.add_window(1, "Term", "");
        m.sync().unwrap();
        b.add_window(2, "Slack", ""); // the OS focuses it, but it belongs to workspace 4
        m.sync().unwrap();
        assert_eq!(status(&mut m)["workspace"], "1");
        assert_eq!(b.0.borrow().focused, Some(1), "focus handed back to a visible window");
        assert!(near(b.frame(1), 0.0, 0.0, 1000.0, 600.0));
    }

    // ----------------------------------------------------- drop zones

    /// Modifier-drags window 1 to `(x, y)`, checks that the window ends up
    /// exactly where the plan said, and returns the plan.
    fn drop_at(m: &mut WindowManager, b: &MockBackend, x: f64, y: f64) -> DropPlan {
        let (sx, sy) = b.frame(1).center();
        m.mouse(mouse(MousePhase::Press, DragAction::Move, sx, sy)).unwrap();
        m.mouse(mouse(MousePhase::Drag, DragAction::Move, x, y)).unwrap();
        let plan = m.plan_drop(1, x, y).unwrap();
        let shown = Preview { rect: plan.rect, label: plan.label.clone() };
        assert_eq!(b.preview(), Some(shown), "preview at ({x}, {y})");
        m.mouse(mouse(MousePhase::Release, DragAction::Move, x, y)).unwrap();
        assert_eq!(b.preview(), None, "preview gone after release");
        let got = b.frame(1);
        assert!(got.approx_eq(&plan.rect, 1.5), "at ({x}, {y}): planned {:?}, got {got:?}", plan.rect);
        plan
    }

    fn pair() -> (WindowManager, MockBackend) {
        let (mut m, b) = setup(Config::default());
        b.add_window(1, "A", "");
        b.add_window(2, "B", "");
        m.sync().unwrap();
        (m, b)
    }

    #[test]
    fn every_zone_of_the_target() {
        let split = |side| DropAction::Split { target: 2, side };
        let swap = DropAction::Swap { target: 2 };
        // B fills x 500..1000, y 0..600
        for (x, y, action, label) in [
            (510.0, 300.0, split(Direction::Left), "Split left"),
            (990.0, 300.0, split(Direction::Right), "Split right"),
            (750.0, 10.0, split(Direction::Up), "Split above"),
            (750.0, 590.0, split(Direction::Down), "Split below"),
            (750.0, 300.0, DropAction::Stack { target: 2 }, "Stack (2 windows)"),
            (640.0, 300.0, swap.clone(), "Swap"),
            (750.0, 900.0, DropAction::Return, "Return"),
        ] {
            let (mut m, b) = pair();
            let plan = drop_at(&mut m, &b, x, y);
            assert_eq!((plan.action, plan.label.as_str()), (action, label), "at ({x}, {y})");
        }
    }

    #[test]
    fn empty_monitor_takes_the_window() {
        let (mut m, b) = setup2(Config::default());
        b.add_window_at(1, "A", Rect::new(100.0, 100.0, 300.0, 200.0));
        b.add_window_at(2, "B", Rect::new(120.0, 120.0, 300.0, 200.0));
        m.sync().unwrap();
        let plan = drop_at(&mut m, &b, 1500.0, 300.0);
        assert_eq!(plan.action, DropAction::MoveTo { workspace: "2".into() });
        assert_eq!(plan.rect, M2);
    }

    #[test]
    fn a_gap_on_an_occupied_monitor_returns_the_window() {
        let (mut m, b) = setup2(Config::default());
        b.add_window_at(1, "A", Rect::new(100.0, 100.0, 300.0, 200.0));
        b.add_window_at(2, "C", Rect::new(1100.0, 100.0, 300.0, 200.0));
        let mut cfg = Config::default();
        cfg.gaps.outer = crate::application::config::Outer { left: 0, right: 0, top: 0, bottom: 50 };
        m.reconfigure(cfg).unwrap();
        m.sync().unwrap();
        let home = b.frame(1);
        let plan = drop_at(&mut m, &b, 1400.0, 580.0);
        assert_eq!(plan.action, DropAction::Return);
        assert_eq!(b.frame(1), home);
    }

    #[test]
    fn plan_and_drop_agree_everywhere() {
        for x in (5..1000).step_by(55) {
            for y in (5..600).step_by(55) {
                let (mut m, b) = setup(Config::default());
                stacked(&mut m, &b);
                drop_at(&mut m, &b, x as f64, y as f64);
            }
        }
    }

    #[test]
    fn plan_and_drop_agree_with_slots_and_two_monitors() {
        for x in (5..1800).step_by(95) {
            for y in (5..600).step_by(85) {
                let (mut m, b) = setup2(Config::default());
                with_tree(
                    &mut m,
                    r#"{ "workspaces": [
                        { "name": "1", "root": { "children": [
                            { "layout": "accordion-vertical", "children": [
                                { "window": { "app": "^Work$" } }, { "window": { "app": "^Other$" } } ] },
                            { "window": { "app": "^Term$" } } ] } },
                        { "name": "2", "root": { "layout": "accordion-vertical", "children": [
                            { "window": { "app": "^Vlc$" } } ] } } ] }"#,
                );
                for (id, app) in [(1, "Term"), (2, "Work"), (3, "Other"), (4, "Vlc")] {
                    b.add_window(id, app, "");
                }
                m.sync().unwrap();
                drop_at(&mut m, &b, x as f64, y as f64);
            }
        }
    }

    #[test]
    fn a_split_that_would_be_too_small_is_not_offered() {
        let backend = MockBackend::new(Rect::new(0.0, 0.0, 1000.0, 380.0));
        let mut cfg = Config::default();
        cfg.gaps.inner = 0;
        cfg.gaps.outer = crate::application::config::Outer { left: 0, right: 0, top: 0, bottom: 0 };
        let mut m = WindowManager::new(Box::new(backend.clone()), cfg).unwrap();
        backend.add_window(1, "A", "");
        backend.add_window(2, "B", "");
        m.sync().unwrap();
        let plan = drop_at(&mut m, &backend, 750.0, 370.0); // bottom edge: 190px each
        assert_eq!(plan.action, DropAction::Stack { target: 2 });
        assert_eq!(plan.label, "Stack (2 windows, too small to split)");
    }

    #[test]
    fn a_crowded_row_can_still_be_reordered() {
        let (mut m, b) = setup(Config::default());
        for id in 1..=4 {
            b.add_window(id, &format!("App{id}"), "");
        }
        m.sync().unwrap(); // four columns of 250px, already under the minimum
        let plan = drop_at(&mut m, &b, 990.0, 300.0);
        assert_eq!(plan.action, DropAction::Split { target: 4, side: Direction::Right });
    }

    #[test]
    fn an_edge_drop_splits_the_whole_stack() {
        let (mut m, b) = setup(Config::default());
        stacked(&mut m, &b); // 1 on the left, 2 and 3 on the right
        m.execute(Command::Layout { layout: "accordion-vertical".parse().unwrap() }).unwrap();
        drop_at(&mut m, &b, 750.0, 10.0);
        assert!(near(b.frame(1), 0.0, 0.0, 1000.0, 300.0), "{:?}", b.frame(1));
        assert!(b.frame(2).y >= 300.0 && b.frame(3).y >= 300.0, "stack is below");
    }

    /// Stacked windows overlap exactly.
    fn no_padding() -> Config {
        let mut cfg = Config::default();
        cfg.layout.accordion_padding = 0;
        cfg
    }

    /// 1 on the left; 2 and 3 in an accordion on the right.
    fn one_beside_a_stack() -> (WindowManager, MockBackend) {
        let (mut m, b) = setup(no_padding());
        stacked(&mut m, &b);
        m.execute(Command::Layout { layout: "accordion-vertical".parse().unwrap() }).unwrap();
        (m, b)
    }

    #[test]
    fn a_centre_drop_joins_an_existing_stack() {
        let (mut m, b) = one_beside_a_stack();
        let plan = drop_at(&mut m, &b, 750.0, 300.0);
        assert_eq!(plan.label, "Stack (3 windows)");
        m.sync().unwrap();
        for id in 1..=3 {
            assert_eq!(b.frame(id), b.frame(1), "window {id}");
        }
    }

    #[test]
    fn a_centre_drop_within_its_own_stack_returns() {
        let (mut m, b) = one_beside_a_stack();
        drop_at(&mut m, &b, 750.0, 300.0); // 1 joins: all three in one stack
        let (x, y) = b.frame(1).center();
        let plan = drop_at(&mut m, &b, x, y);
        assert_eq!((plan.action, plan.label.as_str()), (DropAction::Return, "Return (already stacked)"));
    }

    #[test]
    fn an_edge_drop_takes_a_window_out_of_its_stack() {
        let (mut m, b) = one_beside_a_stack();
        drop_at(&mut m, &b, 750.0, 300.0);
        let f = b.frame(1);
        drop_at(&mut m, &b, f.x + 10.0, f.center().1);
        assert!(b.frame(1).right() <= b.frame(2).x, "left of the rest");
        assert_eq!(b.frame(2), b.frame(3), "the others stay stacked");
    }

    #[test]
    fn a_centre_drop_stacks_across_monitors() {
        let (mut m, b) = setup2(no_padding());
        b.add_window_at(1, "A", Rect::new(100.0, 100.0, 300.0, 200.0));
        b.add_window_at(2, "B", Rect::new(1100.0, 100.0, 300.0, 200.0));
        m.sync().unwrap();
        m.take_events();
        let plan = drop_at(&mut m, &b, 1400.0, 300.0);
        assert_eq!(plan.label, "Stack (2 windows)");
        assert_eq!((b.frame(1), b.frame(2)), (M2, M2));
        assert!(m.take_events().iter().any(|e| e.name == "window_moved"));
    }

    #[test]
    fn a_plain_title_bar_drop_on_the_centre_stacks() {
        let (mut m, b) = setup(no_padding());
        b.add_window(1, "A", "");
        b.add_window(2, "B", "");
        m.sync().unwrap();
        hand_drag(&mut m, &b, 1, Rect::new(300.0, 100.0, 500.0, 600.0), (750.0, 300.0));
        m.sync().unwrap();
        assert_eq!(b.frame(1), Rect::new(0.0, 0.0, 1000.0, 600.0));
        assert_eq!(b.frame(2), b.frame(1));
    }

    // --------------------------------------------------------- drop preview

    /// Picks up window 1 of `pair` by its title bar and carries it over B.
    fn pick_up(m: &mut WindowManager, b: &MockBackend) {
        b.set_pointer(250.0, 10.0, true);
        m.sync().unwrap();
        b.set_window_frame(1, Rect::new(500.0, 290.0, 500.0, 600.0));
        b.set_pointer(750.0, 300.0, true);
        m.track_drag().unwrap();
    }

    #[test]
    fn a_title_bar_drag_previews_and_drops_where_released() {
        let (mut m, b) = setup(no_padding());
        b.add_window(1, "A", "");
        b.add_window(2, "B", "");
        m.sync().unwrap();
        pick_up(&mut m, &b);
        assert_eq!(b.preview().unwrap().label, "Stack (2 windows)");
        assert!(m.title_drag_active());
        b.set_pointer(990.0, 300.0, true);
        m.track_drag().unwrap();
        let shown = b.preview().unwrap();
        assert_eq!(shown.label, "Split right");

        b.set_pointer(990.0, 300.0, false);
        m.track_drag().unwrap(); // no full sync needed
        assert_eq!(b.preview(), None);
        assert_eq!(b.frame(1), shown.rect);
        b.set_pointer(100.0, 100.0, false); // moving on changes nothing
        m.sync().unwrap();
        assert_eq!(b.frame(1), shown.rect);
        assert!(!m.title_drag_active());
    }

    #[test]
    fn a_click_or_a_border_drag_shows_no_preview() {
        let (mut m, b) = pair();
        b.set_pointer(250.0, 10.0, true);
        m.sync().unwrap();
        assert_eq!(b.preview(), None, "click");
        b.set_window_frame(1, Rect::new(0.0, 0.0, 600.0, 600.0));
        b.set_pointer(600.0, 300.0, true);
        m.sync().unwrap();
        assert_eq!(b.preview(), None, "resize");
    }

    #[test]
    fn a_window_that_keeps_its_own_size_still_gets_a_preview() {
        let (mut m, b) = setup(no_padding());
        b.add_window(1, "A", "");
        b.set_stubborn(1); // stays 400x300 at (50, 50)
        b.add_window(2, "B", "");
        m.sync().unwrap();
        b.set_pointer(100.0, 60.0, true);
        m.sync().unwrap();
        b.set_window_frame(1, Rect::new(700.0, 290.0, 400.0, 300.0));
        b.set_pointer(750.0, 300.0, true);
        m.track_drag().unwrap();
        assert_eq!(b.preview().unwrap().label, "Stack (2 windows)");
    }

    #[test]
    fn a_move_that_turns_into_a_resize_loses_its_preview() {
        let (mut m, b) = setup(no_padding());
        b.add_window(1, "A", "");
        b.add_window(2, "B", "");
        m.sync().unwrap();
        pick_up(&mut m, &b);
        b.set_window_frame(1, Rect::new(500.0, 290.0, 300.0, 600.0));
        m.track_drag().unwrap();
        assert_eq!(b.preview(), None);
    }

    #[test]
    fn no_title_bar_preview_without_the_lock() {
        let mut cfg = Config::default();
        cfg.layout.lock_tiled = false;
        let (mut m, b) = setup(cfg);
        b.add_window(1, "A", "");
        b.add_window(2, "B", "");
        m.sync().unwrap();
        pick_up(&mut m, &b);
        assert_eq!(b.preview(), None);
    }

    #[test]
    fn the_preview_goes_away_when_the_drag_is_cancelled() {
        let (mut m, b) = pair();
        let press = mouse(MousePhase::Press, DragAction::Move, 100.0, 100.0);
        let drag = mouse(MousePhase::Drag, DragAction::Move, 990.0, 300.0);
        // the release is lost
        m.mouse(press).unwrap();
        m.mouse(drag).unwrap();
        assert!(b.preview().is_some());
        m.mouse(mouse(MousePhase::Cancel, DragAction::Move, 0.0, 0.0)).unwrap();
        assert_eq!(b.preview(), None);
        assert_eq!(b.frame(1), Rect::new(0.0, 0.0, 500.0, 600.0), "back home");
        // reload, shutdown, closed window
        for cancel in 0..3 {
            let (mut m, b) = pair();
            m.mouse(press).unwrap();
            m.mouse(drag).unwrap();
            match cancel {
                0 => m.reconfigure(Config::default()).unwrap(),
                1 => m.release_all(),
                _ => {
                    b.remove_window(1);
                    m.sync().unwrap();
                }
            }
            assert_eq!(b.preview(), None, "case {cancel}");
        }
    }

    #[test]
    fn floating_windows_have_no_preview() {
        let (mut m, b) = pair();
        m.execute(Command::Float { mode: FloatMode::On, selector: sel(&[1]) }).unwrap();
        let (x, y) = b.frame(1).center();
        m.mouse(mouse(MousePhase::Press, DragAction::Move, x, y)).unwrap();
        m.mouse(mouse(MousePhase::Drag, DragAction::Move, x + 50.0, y)).unwrap();
        assert_eq!(b.preview(), None);
    }

    // ------------------------------------------------------- preview config

    #[test]
    fn a_disabled_preview_shows_nothing_but_drops_the_same() {
        let mut cfg = no_padding();
        cfg.drop_preview.enabled = false;
        let (mut m, b) = setup(cfg);
        b.add_window(1, "A", "");
        b.add_window(2, "B", "");
        m.sync().unwrap();
        m.mouse(mouse(MousePhase::Press, DragAction::Move, 100.0, 100.0)).unwrap();
        m.mouse(mouse(MousePhase::Drag, DragAction::Move, 750.0, 300.0)).unwrap();
        assert_eq!(b.preview(), None, "modifier drag");
        m.mouse(mouse(MousePhase::Release, DragAction::Move, 750.0, 300.0)).unwrap();
        assert_eq!(b.frame(1), b.frame(2), "stacked all the same");

        let f = b.frame(1);
        b.set_pointer(250.0, 10.0, true);
        m.sync().unwrap();
        b.set_window_frame(1, Rect::new(500.0, 290.0, f.w, f.h));
        b.set_pointer(750.0, 300.0, true);
        m.track_drag().unwrap();
        assert_eq!(b.preview(), None, "title-bar drag");
    }

    #[test]
    fn the_minimum_size_comes_from_the_config() {
        // A over B, each 1000x300; A goes beside B
        let beside = |min_width| {
            let mut cfg = Config::default();
            cfg.layout.min_width = min_width;
            let (mut m, b) = pair();
            m.reconfigure(Config { gaps: m.config.gaps.clone(), ..cfg }).unwrap();
            m.execute(Command::Flip).unwrap();
            drop_at(&mut m, &b, 990.0, 450.0).action
        };
        assert_eq!(beside(600), DropAction::Stack { target: 2 }, "500px is too narrow");
        assert_eq!(beside(500), DropAction::Split { target: 2, side: Direction::Right });
        assert_eq!(beside(0), DropAction::Split { target: 2, side: Direction::Right });
        // A beside B, each 500x600; A goes under B
        let under = |min_height| {
            let mut cfg = Config::default();
            cfg.layout.min_height = min_height;
            let (mut m, b) = setup(cfg);
            b.add_window(1, "A", "");
            b.add_window(2, "B", "");
            m.sync().unwrap();
            drop_at(&mut m, &b, 750.0, 590.0).action
        };
        assert_eq!(under(400), DropAction::Stack { target: 2 }, "300px is too low");
        assert_eq!(under(300), DropAction::Split { target: 2, side: Direction::Down });
    }

    #[test]
    fn reload_applies_colors_and_a_bad_one_changes_nothing() {
        let (mut m, b) = setup(Config::default());
        let red = "#FF0000".parse().unwrap();
        let mut cfg = Config::default();
        cfg.drop_preview.fill_color = "#FF0000".into();
        m.reconfigure(cfg.clone()).unwrap();
        assert_eq!(b.style().unwrap().fill, red);
        cfg.drop_preview.fill_color = "blue".into();
        let err = m.reconfigure(cfg).unwrap_err().to_string();
        assert!(err.contains("fill_color"), "{err}");
        assert_eq!(b.style().unwrap().fill, red);
    }

    // ------------------------------------------------ plain drag & drop (i3 style)

    /// Simulates grabbing a tiled window with the mouse (no modifier), carrying it
    /// to `frame`, and letting go with the pointer at `drop`.
    fn hand_drag(m: &mut WindowManager, b: &MockBackend, id: WindowId, frame: Rect, drop: (f64, f64)) {
        let c = b.frame(id).center();
        b.set_pointer(c.0, c.1, true); // button goes down on the window
        m.sync().unwrap();
        b.set_window_frame(id, frame); // the OS moves it with the pointer
        b.set_pointer(drop.0, drop.1, true);
        m.sync().unwrap();
        b.set_pointer(drop.0, drop.1, false); // released
        m.sync().unwrap();
    }

    fn three(m: &mut WindowManager, b: &MockBackend) {
        for (id, app) in [(1, "A"), (2, "B"), (3, "C")] {
            b.add_window(id, app, "");
        }
        m.sync().unwrap();
    }

    #[test]
    fn window_follows_the_pointer_while_held_then_reattaches() {
        let (mut m, b) = setup(Config::default());
        three(&mut m, &b);
        let third = 1000.0 / 3.0;
        let c = b.frame(1).center();
        b.set_pointer(c.0, c.1, true);
        m.sync().unwrap();
        let moved = Rect::new(400.0, 150.0, third, 600.0);
        b.set_window_frame(1, moved);
        b.set_pointer(500.0, 300.0, true);
        m.sync().unwrap();
        assert_eq!(b.frame(1), moved, "not fought while the button is held");
        let sets = b.count("set_frame 1");
        m.sync().unwrap();
        assert_eq!(b.count("set_frame 1"), sets, "no jitter either");

        // dropped in empty space between windows' centres of nothing: goes back to its place
        b.set_pointer(500.0, 900.0, false);
        m.sync().unwrap();
        assert!(near(b.frame(1), 0.0, 0.0, third, 600.0), "{:?}", b.frame(1));
    }

    #[test]
    fn dropping_on_a_window_edge_inserts_beside_it() {
        let (mut m, b) = setup(Config::default());
        three(&mut m, &b);
        let third = 1000.0 / 3.0;
        // drag A onto the RIGHT edge of C
        hand_drag(&mut m, &b, 1, Rect::new(800.0, 100.0, third, 600.0), (990.0, 300.0));
        assert!(near(b.frame(2), 0.0, 0.0, third, 600.0), "B {:?}", b.frame(2));
        assert!(near(b.frame(3), third, 0.0, third, 600.0), "C {:?}", b.frame(3));
        assert!(near(b.frame(1), 2.0 * third, 0.0, third, 600.0), "A {:?}", b.frame(1));
        m.sync().unwrap();
        assert!(near(b.frame(1), 2.0 * third, 0.0, third, 600.0), "and it stays there");
    }

    #[test]
    fn dropping_on_the_left_edge_inserts_before() {
        let (mut m, b) = setup(Config::default());
        three(&mut m, &b);
        let third = 1000.0 / 3.0;
        // drag C onto the LEFT edge of A
        hand_drag(&mut m, &b, 3, Rect::new(300.0, 100.0, third, 600.0), (10.0, 300.0));
        assert!(near(b.frame(3), 0.0, 0.0, third, 600.0), "C {:?}", b.frame(3));
        assert!(near(b.frame(1), third, 0.0, third, 600.0), "A {:?}", b.frame(1));
        assert!(near(b.frame(2), 2.0 * third, 0.0, third, 600.0), "B {:?}", b.frame(2));
    }

    #[test]
    fn dropping_on_a_top_or_bottom_edge_splits_vertically() {
        let (mut m, b) = setup(Config::default());
        for (id, app) in [(1, "A"), (2, "B")] {
            b.add_window(id, app, "");
        }
        m.sync().unwrap();
        // drag A onto the BOTTOM edge of B: B over A on the right, nothing left of them
        hand_drag(&mut m, &b, 1, Rect::new(300.0, 100.0, 500.0, 600.0), (750.0, 590.0));
        assert!(near(b.frame(2), 0.0, 0.0, 1000.0, 300.0), "B {:?}", b.frame(2));
        assert!(near(b.frame(1), 0.0, 300.0, 1000.0, 300.0), "A {:?}", b.frame(1));
    }

    #[test]
    fn dropping_off_centre_swaps() {
        let (mut m, b) = setup(Config::default());
        three(&mut m, &b);
        let third = 1000.0 / 3.0;
        hand_drag(&mut m, &b, 1, Rect::new(300.0, 100.0, third, 600.0), (2.28 * third, 300.0));
        assert!(near(b.frame(3), 0.0, 0.0, third, 600.0), "C {:?}", b.frame(3));
        assert!(near(b.frame(1), 2.0 * third, 0.0, third, 600.0), "A {:?}", b.frame(1));
        assert!(near(b.frame(2), third, 0.0, third, 600.0), "B untouched");
    }

    #[test]
    fn dropping_on_another_monitor_reattaches_there() {
        let (mut m, b) = setup2(Config::default());
        b.add_window_at(1, "A", Rect::new(100.0, 100.0, 300.0, 200.0));
        b.add_window_at(2, "B", Rect::new(120.0, 120.0, 300.0, 200.0));
        b.add_window_at(3, "C", Rect::new(1100.0, 100.0, 300.0, 200.0));
        m.sync().unwrap(); // A|B on monitor 1, C alone on monitor 2
        // drop A on the LEFT edge of C (monitor 2)
        hand_drag(&mut m, &b, 1, Rect::new(900.0, 100.0, 500.0, 600.0), (1010.0, 300.0));
        assert!(near(b.frame(1), 1000.0, 0.0, 400.0, 600.0), "A {:?}", b.frame(1));
        assert!(near(b.frame(3), 1400.0, 0.0, 400.0, 600.0), "C {:?}", b.frame(3));
        assert!(near(b.frame(2), 0.0, 0.0, 1000.0, 600.0), "B now fills monitor 1");
    }

    #[test]
    fn dragging_a_border_resizes_the_split_like_i3() {
        let (mut m, b) = setup(Config::default());
        three(&mut m, &b);
        let third = 1000.0 / 3.0;
        // grab B's RIGHT border and pull it 100px right (B's frame is now wider)
        let c = b.frame(2).center();
        b.set_pointer(c.0, c.1, true);
        m.sync().unwrap();
        b.set_window_frame(2, Rect::new(third, 0.0, third + 100.0, 600.0));
        m.sync().unwrap();
        b.set_pointer(2.0 * third + 100.0, 300.0, false);
        m.sync().unwrap();
        assert!(near(b.frame(1), 0.0, 0.0, third, 600.0), "A untouched {:?}", b.frame(1));
        assert!(near(b.frame(2), third, 0.0, third + 100.0, 600.0), "B grew {:?}", b.frame(2));
        assert!(near(b.frame(3), 2.0 * third + 100.0, 0.0, third - 100.0, 600.0), "C gave way {:?}", b.frame(3));
        m.sync().unwrap();
        assert!(near(b.frame(2), third, 0.0, third + 100.0, 600.0), "the new split sticks");
    }

    #[test]
    fn dragging_a_left_border_takes_space_from_the_left_neighbour() {
        let (mut m, b) = setup(Config::default());
        three(&mut m, &b);
        let third = 1000.0 / 3.0;
        let c = b.frame(2).center();
        b.set_pointer(c.0, c.1, true);
        m.sync().unwrap();
        b.set_window_frame(2, Rect::new(third - 80.0, 0.0, third + 80.0, 600.0)); // LEFT border pulled left
        m.sync().unwrap();
        b.set_pointer(third - 80.0, 300.0, false);
        m.sync().unwrap();
        assert!(near(b.frame(1), 0.0, 0.0, third - 80.0, 600.0), "A shrank {:?}", b.frame(1));
        assert!(near(b.frame(2), third - 80.0, 0.0, third + 80.0, 600.0), "B grew {:?}", b.frame(2));
        assert!(near(b.frame(3), 2.0 * third, 0.0, third, 600.0), "C untouched {:?}", b.frame(3));
    }

    #[test]
    fn maximize_button_just_snaps_back() {
        let (mut m, b) = setup(Config::default());
        for (id, app) in [(1, "A"), (2, "B")] {
            b.add_window(id, app, "");
        }
        m.sync().unwrap();
        let c = b.frame(1).center();
        b.set_pointer(c.0, c.1, true);
        m.sync().unwrap();
        b.set_window_frame(1, Rect::new(0.0, 0.0, 1000.0, 600.0)); // zoomed: both edges moved
        b.set_pointer(c.0, c.1, false);
        m.sync().unwrap();
        assert!(near(b.frame(1), 0.0, 0.0, 500.0, 600.0), "{:?}", b.frame(1));
        assert!(near(b.frame(2), 500.0, 0.0, 500.0, 600.0));
    }

    #[test]
    fn a_window_that_resists_resizing_is_not_mistaken_for_a_border_drag() {
        let (mut m, b) = setup(Config::default());
        for (id, app) in [(1, "A"), (2, "B")] {
            b.add_window(id, app, "");
        }
        m.sync().unwrap();
        b.set_stubborn(2); // app that keeps its own size
        // an unrelated click elsewhere makes the mouse "active"
        b.set_pointer(10.0, 10.0, true);
        m.sync().unwrap();
        b.set_pointer(10.0, 10.0, false);
        m.sync().unwrap();
        m.sync().unwrap();
        assert!(near(b.frame(1), 0.0, 0.0, 500.0, 600.0), "split unchanged {:?}", b.frame(1));
    }

    // ------------------------------------------------------------------ app_id

    #[test]
    fn rules_match_on_app_id() {
        let cfg = Config {
            rules: vec![
                Rule { app_id: Some(r"^com\.test\.popup$".into()), ignore: true, ..Default::default() },
                Rule { app_id: Some(r"^com\.test\.google-chrome$".into()), floating: Some(true), ..Default::default() },
                // name AND id must both match
                Rule { app: Some("^Notes$".into()), app_id: Some("^com.other$".into()), floating: Some(true), ..Default::default() },
            ],
            ..Default::default()
        };
        let (mut m, b) = setup(cfg);
        b.add_window(1, "Popup", "");
        b.add_window(2, "Google Chrome", "");
        b.add_window(3, "Notes", ""); // name matches but the id doesn't: stays tiled
        m.sync().unwrap();
        assert_eq!(b.frame(1), Rect::new(50.0, 50.0, 400.0, 300.0), "ignored by bundle id");
        assert_eq!(b.frame(2), Rect::new(50.0, 50.0, 400.0, 300.0), "floating by bundle id");
        assert_eq!(b.frame(3), Rect::new(0.0, 0.0, 1000.0, 600.0), "both criteria are required");
    }

    #[test]
    fn slots_and_floating_entries_match_on_app_id() {
        let (mut m, b) = setup(Config::default());
        with_tree(
            &mut m,
            r#"{ "workspaces": [ { "name": "1", "root": { "children": [
                  { "window": { "app_id": "^com\\.test\\.safari$" }, "size": "2/3" },
                  { "window": { "app_id": "^com\\.test\\.mail$" } } ] } } ],
                "floating": [ { "match": { "app_id": "^com\\.test\\.calculator$" },
                                "size": { "width": 300, "height": 200 }, "position": "top-left" } ] }"#,
        );
        b.add_window(1, "Mail", "");
        b.add_window(2, "Safari", "");
        b.add_window(3, "Calculator", "");
        m.sync().unwrap();
        assert!(near(b.frame(2), 0.0, 0.0, 2000.0 / 3.0, 600.0), "Safari slot by id: {:?}", b.frame(2));
        assert!(near(b.frame(1), 2000.0 / 3.0, 0.0, 1000.0 / 3.0, 600.0), "Mail slot by id: {:?}", b.frame(1));
        assert!(near(b.frame(3), 0.0, 0.0, 300.0, 200.0), "floating by id: {:?}", b.frame(3));
    }

    #[test]
    fn selectors_filter_on_app_id_and_windows_report_it() {
        let (mut m, b) = setup(Config::default());
        b.add_window(1, "Safari", "");
        b.add_window(2, "Google Chrome", "");
        m.sync().unwrap();
        let out = m
            .execute(Command::ListWindows {
                selector: Selector { app_id: Some(r"google-chrome$".into()), ..Default::default() },
            })
            .unwrap()
            .unwrap();
        let v: Vec<serde_json::Value> = serde_json::from_str(&out).unwrap();
        assert_eq!(v.len(), 1);
        assert_eq!(v[0]["app"], "Google Chrome");
        assert_eq!(v[0]["app_id"], "com.test.google-chrome");
        assert!(m.take_events().iter().any(|e| e.name == "window_created"));
    }

    // ----------------------------------------------- height borders & balance

    /// A (left) over B, C stacked in the right column; windows 2 and 3 share the right half.
    fn stacked(m: &mut WindowManager, b: &MockBackend) {
        b.add_window(1, "A", "");
        b.add_window(2, "B", "");
        m.sync().unwrap();
        m.execute(Command::Split { orientation: Orientation::Vertical }).unwrap();
        b.add_window(3, "C", "");
        m.sync().unwrap();
    }

    fn hold(m: &mut WindowManager, b: &MockBackend, id: WindowId) {
        let c = b.frame(id).center();
        b.set_pointer(c.0, c.1, true);
        m.sync().unwrap();
    }

    #[test]
    fn dragging_the_bottom_border_resizes_height() {
        let (mut m, b) = setup(Config::default());
        stacked(&mut m, &b);
        assert!(near(b.frame(2), 500.0, 0.0, 500.0, 300.0), "{:?}", b.frame(2));
        assert!(near(b.frame(3), 500.0, 300.0, 500.0, 300.0), "{:?}", b.frame(3));
        // pull B's bottom border down 90px
        hold(&mut m, &b, 2);
        b.set_window_frame(2, Rect::new(500.0, 0.0, 500.0, 390.0));
        m.sync().unwrap();
        b.set_pointer(750.0, 390.0, false);
        m.sync().unwrap();
        assert!(near(b.frame(2), 500.0, 0.0, 500.0, 390.0), "B grew {:?}", b.frame(2));
        assert!(near(b.frame(3), 500.0, 390.0, 500.0, 210.0), "C gave way {:?}", b.frame(3));
        assert!(near(b.frame(1), 0.0, 0.0, 500.0, 600.0), "A untouched");
        m.sync().unwrap();
        assert!(near(b.frame(2), 500.0, 0.0, 500.0, 390.0), "and it sticks");
    }

    #[test]
    fn dragging_the_top_border_resizes_height() {
        let (mut m, b) = setup(Config::default());
        stacked(&mut m, &b);
        // pull C's TOP border up 100px
        hold(&mut m, &b, 3);
        b.set_window_frame(3, Rect::new(500.0, 200.0, 500.0, 400.0));
        m.sync().unwrap();
        b.set_pointer(750.0, 200.0, false);
        m.sync().unwrap();
        assert!(near(b.frame(3), 500.0, 200.0, 500.0, 400.0), "C grew {:?}", b.frame(3));
        assert!(near(b.frame(2), 500.0, 0.0, 500.0, 200.0), "B gave way {:?}", b.frame(2));
    }

    #[test]
    fn height_in_a_plain_row_has_nothing_to_trade_with_and_snaps_back() {
        let (mut m, b) = setup(Config::default());
        for (id, app) in [(1, "A"), (2, "B")] {
            b.add_window(id, app, "");
        }
        m.sync().unwrap();
        hold(&mut m, &b, 1);
        b.set_window_frame(1, Rect::new(0.0, 0.0, 500.0, 400.0)); // bottom border pulled up
        m.sync().unwrap();
        b.set_pointer(250.0, 400.0, false);
        m.sync().unwrap();
        assert!(near(b.frame(1), 0.0, 0.0, 500.0, 600.0), "{:?}", b.frame(1));
    }

    #[test]
    fn balance_resets_all_sizes_of_the_workspace() {
        let (mut m, b) = setup(Config::default());
        stacked(&mut m, &b);
        m.execute(Command::FocusWindow { selector: sel(&[1]) }).unwrap();
        m.execute(Command::Resize { dimension: Dimension::Width, percent: 20 }).unwrap();
        m.execute(Command::FocusWindow { selector: sel(&[2]) }).unwrap();
        m.execute(Command::Resize { dimension: Dimension::Height, percent: 25 }).unwrap();
        assert!(b.frame(1).w > 650.0 && b.frame(2).h > 400.0, "sizes are uneven first");
        m.execute(Command::Balance { all: false }).unwrap();
        assert!(near(b.frame(1), 0.0, 0.0, 500.0, 600.0), "{:?}", b.frame(1));
        assert!(near(b.frame(2), 500.0, 0.0, 500.0, 300.0), "{:?}", b.frame(2));
        assert!(near(b.frame(3), 500.0, 300.0, 500.0, 300.0), "{:?}", b.frame(3));
    }

    #[test]
    fn accordion_remembers_its_top_window() {
        let (mut m, b) = setup(Config::default());
        stacked(&mut m, &b); // 1 on the left, 2 and 3 on the right, 3 focused
        m.execute(Command::Layout { layout: "accordion-vertical".parse().unwrap() }).unwrap();
        m.execute(Command::Focus { direction: Direction::Left }).unwrap();
        assert_eq!(b.0.borrow().focused, Some(1));
        m.execute(Command::Focus { direction: Direction::Right }).unwrap();
        assert_eq!(b.0.borrow().focused, Some(3));
    }

    #[test]
    fn mouse_grabs_the_top_of_an_accordion() {
        let (mut m, b) = setup(Config::default());
        stacked(&mut m, &b); // 2 and 3 in the right column, 3 focused
        m.execute(Command::Layout { layout: "accordion-vertical".parse().unwrap() }).unwrap();
        m.mouse(mouse(MousePhase::Press, DragAction::Move, 750.0, 300.0)).unwrap();
        assert_eq!(b.0.borrow().focused, Some(3));
    }

    #[test]
    fn release_all_centres_hidden_windows_too() {
        let (mut m, b) = setup(Config::default());
        b.add_window(1, "A", "");
        b.add_window(2, "B", "");
        m.sync().unwrap();
        m.execute(Command::MoveToWorkspace { name: "2".into(), selector: sel(&[2]) }).unwrap();
        m.release_all();
        for id in [1, 2] {
            assert_eq!(b.frame(id).center(), (500.0, 300.0), "window {id}");
        }
    }

    #[test]
    fn balance_all_reaches_hidden_workspaces() {
        let (mut m, b) = setup(Config::default());
        for id in 1..=3 {
            b.add_window(id, &format!("App{id}"), "");
        }
        m.sync().unwrap();
        m.execute(Command::Resize { dimension: Dimension::Width, percent: 15 }).unwrap();
        m.execute(Command::MoveToWorkspace { name: "2".into(), selector: Selector { all: true, ..Default::default() } }).unwrap();
        m.execute(Command::Balance { all: true }).unwrap();
        m.execute(Command::Workspace { name: "2".into() }).unwrap();
        for id in 1..=3 {
            assert!((b.frame(id).w - 1000.0 / 3.0).abs() < 1e-6, "window {id}: {:?}", b.frame(id));
        }
    }
    #[test]
    fn system_dialogs_are_listed_but_left_alone() {
        let (mut m, b) = setup(Config::default());
        b.add_window(1, "A", "");
        b.add_window(2, "B", "");
        m.sync().unwrap();
        b.add_window(9, "coreautha", "");
        m.sync().unwrap();
        m.execute(Command::Float { mode: FloatMode::Off, selector: sel(&[9]) }).unwrap();
        let out = m.execute(Command::ListWindows { selector: sel(&[9]) }).unwrap().unwrap();
        assert!(out.contains("\"floating\": true"), "{out}");
        assert_eq!(b.frame(9), Rect::new(50.0, 50.0, 400.0, 300.0));

        b.remove_window(9);
        m.sync().unwrap();
        assert_eq!(b.0.borrow().focused, Some(2), "back to the previous window");

        b.add_window(9, "coreautha", "");
        m.sync().unwrap();
        m.execute(Command::Workspace { name: "2".into() }).unwrap();
        b.add_window(3, "C", "");
        m.sync().unwrap();
        b.0.borrow_mut().focused = Some(9);
        m.sync().unwrap();
        assert_eq!(status(&mut m)["workspace"], "2");
        assert_eq!(b.count("hide 9"), 0);
    }

    #[test]
    fn quits_the_app_only_with_its_last_window() {
        let (mut m, b) = setup(Config::default());
        b.add_window(1, "A", "");
        b.add_window(2, "A", "");
        b.0.borrow_mut().windows[1].pid = 1; // both belong to one process
        m.sync().unwrap();
        m.execute(Command::CloseOrQuit { selector: sel(&[1]) }).unwrap();
        assert_eq!(b.count("quit"), 0);
        m.sync().unwrap();
        m.execute(Command::CloseOrQuit { selector: sel(&[2]) }).unwrap();
        assert_eq!(b.count("quit com.test.a"), 1);
    }
}
