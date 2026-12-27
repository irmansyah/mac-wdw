//! Configuration model (the shape of `config.toml`). Loading from disk lives in
//! the infrastructure layer.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::domain::drop::PreviewStyle;
use crate::domain::mouse::{MouseButton, MouseSettings};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub general: General,
    pub gaps: Gaps,
    pub layout: Layout,
    pub mouse: Mouse,
    pub drop_preview: DropPreview,
    pub monitors: Monitors,
    /// Window rules, applied once when a window first appears (first match wins).
    pub rules: Vec<Rule>,
    /// External sources of events ("listen to other apps").
    pub listeners: Vec<ListenerConfig>,
    /// Reactions: when an event happens, run mac-wdw commands and/or shell commands.
    pub on: Vec<OnRule>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct General {
    /// How often the daemon looks for new/closed/focused windows.
    pub poll_interval_ms: u64,
    pub default_workspace: String,
    /// What happens to windows no rule matches: `tiling` or `floating`.
    pub default_layout: DefaultLayout,
    /// Predefined window tree (workspaces, splits, sizes, floating windows).
    /// Relative to this config file's folder; empty string disables it.
    pub window_tree: String,
    /// Workspaces that always exist (others are created on demand).
    pub workspaces: Vec<String>,
    /// mac-wdw command lines run once when the daemon starts.
    pub startup: Vec<String>,
}

impl Default for General {
    fn default() -> Self {
        Self {
            poll_interval_ms: 150,
            default_workspace: "1".into(),
            default_layout: DefaultLayout::Tiling,
            window_tree: "window_tree.json".into(),
            workspaces: ["1", "2", "3", "4", "5"].map(String::from).to_vec(),
            startup: vec![],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DefaultLayout {
    #[default]
    Tiling,
    Floating,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Layout {
    /// Tiled windows snap back into place when dragged or resized by hand.
    pub lock_tiled: bool,
    /// Visible strip (px) of each window in an accordion container.
    pub accordion_padding: u32,
    /// Where hidden windows are parked, as `[x, y]` in screen coordinates.
    pub park_position: Option<[f64; 2]>,
    /// Dropping on an edge never splits a window below this size (px); the
    /// windows are stacked instead. 0 removes the limit.
    pub min_width: u32,
    pub min_height: u32,
}

impl Default for Layout {
    fn default() -> Self {
        Self { lock_tiled: true, accordion_padding: 30, park_position: None, min_width: 300, min_height: 200 }
    }
}

/// The overlay shown while a tiled window is dragged. Colors are `"#RRGGBB"`
/// or `"#RRGGBBAA"` (AA = opacity).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DropPreview {
    pub enabled: bool,
    pub fill_color: String,
    pub border_color: String,
    pub text_color: String,
    /// Background behind the label.
    pub label_color: String,
}

impl Default for DropPreview {
    fn default() -> Self {
        Self {
            enabled: true,
            fill_color: "#338CFF40".into(),
            border_color: "#338CFFF2".into(),
            text_color: "#FFFFFF".into(),
            label_color: "#000000BF".into(),
        }
    }
}

impl DropPreview {
    pub fn style(&self) -> Result<PreviewStyle, String> {
        let parse = |key: &str, value: &str| value.parse().map_err(|e| format!("[drop_preview] {key}: {e}"));
        Ok(PreviewStyle {
            fill: parse("fill_color", &self.fill_color)?,
            border: parse("border_color", &self.border_color)?,
            text: parse("text_color", &self.text_color)?,
            label: parse("label_color", &self.label_color)?,
        })
    }
}

/// i3-style `floating_modifier`: hold the modifier and drag.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Mouse {
    pub enabled: bool,
    /// `alt`, `cmd`, `ctrl`, `shift` or a combination such as `"cmd+shift"`.
    pub modifier: String,
    pub move_button: String,
    pub resize_button: String,
}

impl Default for Mouse {
    fn default() -> Self {
        Self { enabled: true, modifier: "alt".into(), move_button: "left".into(), resize_button: "right".into() }
    }
}

impl Mouse {
    pub fn settings(&self) -> Result<MouseSettings, String> {
        let move_button: MouseButton = self.move_button.parse()?;
        let resize_button: MouseButton = self.resize_button.parse()?;
        if move_button == resize_button {
            return Err("[mouse] move_button and resize_button must differ".into());
        }
        Ok(MouseSettings {
            enabled: self.enabled,
            modifiers: self.modifier.parse().map_err(|e| format!("[mouse] modifier: {e}"))?,
            move_button,
            resize_button,
        })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Monitors {
    /// Pin workspaces to monitors: `"3" = "2"`. A monitor is `main`, a 1-based
    /// position (left → right) or a regex on the display name.
    pub assign: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Gaps {
    pub inner: u32,
    pub outer: Outer,
    /// `[[gaps.override]]` blocks, applied in order (later wins).
    #[serde(rename = "override")]
    pub overrides: Vec<GapOverride>,
}

impl Default for Gaps {
    fn default() -> Self {
        Self { inner: 8, outer: Outer::default(), overrides: vec![] }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GapOverride {
    /// `main`, a 1-based position (left → right) or a display name regex.
    pub monitor: Option<String>,
    pub workspace: Option<String>,
    pub inner: Option<u32>,
    pub left: Option<u32>,
    pub right: Option<u32>,
    pub top: Option<u32>,
    pub bottom: Option<u32>,
}

impl Gaps {
    /// Inner and outer gaps for workspace `ws` on the monitor `is_monitor` accepts.
    pub fn resolve(&self, ws: &str, is_monitor: impl Fn(&str) -> bool) -> (u32, Outer) {
        let (mut inner, mut outer) = (self.inner, self.outer.clone());
        for o in &self.overrides {
            if o.workspace.as_deref().is_some_and(|w| w != ws) || o.monitor.as_deref().is_some_and(|m| !is_monitor(m)) {
                continue;
            }
            inner = o.inner.unwrap_or(inner);
            outer.left = o.left.unwrap_or(outer.left);
            outer.right = o.right.unwrap_or(outer.right);
            outer.top = o.top.unwrap_or(outer.top);
            outer.bottom = o.bottom.unwrap_or(outer.bottom);
        }
        (inner, outer)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Outer {
    pub left: u32,
    pub right: u32,
    /// Includes room for the macOS menu bar (and Sketchybar, if you use it).
    pub top: u32,
    pub bottom: u32,
}

impl Default for Outer {
    fn default() -> Self {
        Self { left: 8, right: 8, top: 40, bottom: 8 }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Rule {
    /// Regex on the application name.
    pub app: Option<String>,
    /// Regex on the bundle identifier, e.g. `^com\\.apple\\.Safari$`.
    pub app_id: Option<String>,
    /// Regex on the window title.
    pub title: Option<String>,
    /// Send the window to this workspace.
    pub workspace: Option<String>,
    pub floating: Option<bool>,
    /// Do not manage the window at all.
    pub ignore: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListenerConfig {
    pub name: String,
    /// Event name emitted for each message (defaults to `name`).
    #[serde(default)]
    pub event: Option<String>,
    #[serde(flatten)]
    pub kind: ListenerKind,
}

impl ListenerConfig {
    pub fn event_name(&self) -> &str {
        self.event.as_deref().unwrap_or(&self.name)
    }
}

fn yes() -> bool {
    true
}
fn default_interval() -> u64 {
    1000
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum ListenerKind {
    /// Long-running command; every stdout line becomes an event.
    Process {
        command: String,
        #[serde(default = "yes")]
        restart: bool,
    },
    /// Command run periodically; an event fires whenever its output changes.
    Poll {
        command: String,
        #[serde(default = "default_interval")]
        interval_ms: u64,
        #[serde(default)]
        emit_initial: bool,
    },
    /// Unix domain socket; every line read becomes an event.
    Socket { path: String },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OnRule {
    /// Event name. `*` matches all, `foo.*` matches by prefix.
    pub event: String,
    /// Optional regex on the event payload. Captures are usable as `{1}`, `{name}`.
    #[serde(rename = "match")]
    pub pattern: Option<String>,
    /// mac-wdw command lines, e.g. `["workspace {1}"]`.
    pub run: Vec<String>,
    /// Shell command. Event data is exported as `MAC_WDW_*` env vars.
    pub exec: Option<String>,
}
