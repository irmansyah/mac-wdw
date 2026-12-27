use std::collections::{BTreeMap, HashMap};

use regex::Regex;

use super::geometry::Orientation;
use super::tree::{SlotId, TilingTree};
use super::window::WindowId;

/// What a predefined slot accepts. No criteria = "any window".
#[derive(Debug, Clone, Default)]
pub struct SlotMatch {
    pub app: Option<Regex>,
    /// Regex on the bundle identifier (e.g. `^com\\.apple\\.Safari$`).
    pub app_id: Option<Regex>,
    pub title: Option<Regex>,
}

impl SlotMatch {
    pub fn is_any(&self) -> bool {
        self.app.is_none() && self.app_id.is_none() && self.title.is_none()
    }
    pub fn matches(&self, app: &str, app_id: &str, title: &str) -> bool {
        self.app.as_ref().map_or(true, |r| r.is_match(app))
            && self.app_id.as_ref().map_or(true, |r| r.is_match(app_id))
            && self.title.as_ref().map_or(true, |r| r.is_match(title))
    }
}

#[derive(Debug, Clone)]
pub struct Workspace {
    pub name: String,
    pub tree: TilingTree,
    /// Orientation requested by `split`, consumed by the next inserted window.
    pub next_split: Option<Orientation>,
    pub last_focused: Option<WindowId>,
    /// Predefined placeholders (from window_tree.json) and which window fills which.
    pub slots: BTreeMap<SlotId, SlotMatch>,
    pub slot_of: HashMap<WindowId, SlotId>,
}

impl Workspace {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            tree: TilingTree::new(),
            next_split: None,
            last_focused: None,
            slots: BTreeMap::new(),
            slot_of: HashMap::new(),
        }
    }

    /// Removes a tiled window from the tree, leaving its slot behind.
    pub fn detach(&mut self, id: WindowId) {
        match self.slot_of.remove(&id) {
            Some(slot) => {
                self.tree.vacate(id, slot);
            }
            None => {
                self.tree.remove(id);
            }
        }
    }

    /// Takes in a window from another workspace: into a matching slot of this
    /// one if there is one, else at the end.
    pub fn adopt(&mut self, id: WindowId, app: &str, app_id: &str, title: &str) {
        if let Some(slot) = self.specific_slot(app, app_id, title).or_else(|| self.any_slot()) {
            if self.tree.fill_slot(slot, id) {
                self.slot_of.insert(id, slot);
                return;
            }
        }
        let split = self.next_split.take();
        self.tree.insert(id, None, split);
    }

    fn free(&self, id: SlotId) -> bool {
        !self.slot_of.values().any(|s| *s == id)
    }

    /// First empty slot with explicit criteria that accepts this window.
    pub fn specific_slot(&self, app: &str, app_id: &str, title: &str) -> Option<SlotId> {
        self.slots
            .iter()
            .find(|(id, m)| !m.is_any() && self.free(**id) && m.matches(app, app_id, title))
            .map(|(id, _)| *id)
    }

    /// First empty catch-all slot.
    pub fn any_slot(&self) -> Option<SlotId> {
        self.slots.iter().find(|(id, m)| m.is_any() && self.free(**id)).map(|(id, _)| *id)
    }
}
