//! `window_tree.json`: predefined workspaces, window trees and floating windows.
//!
//! ```json
//! { "workspaces": [ { "name": "1", "root": {
//!     "layout": "horizontal",
//!     "children": [
//!       { "window": { "app": "^Code$" }, "size": "2/3" },          // by name
//!       { "window": { "app_id": "^com\\.apple\\.Terminal$" } },     // or by bundle id
//!       { "layout": "vertical", "children": [ { "window": { "app": "^Terminal$" } },
//!                                             { "window": { "app": "^Safari$" } } ] } ] } } ],
//!   "floating": [ { "match": { "app": "^Calculator$" },
//!                   "size": { "width": 360, "height": 520 }, "position": "top-right" } ],
//!   "floating_defaults": { "size": { "width": "50%", "height": "60%" }, "position": "center" } }
//! ```

use std::collections::BTreeMap;

use anyhow::{anyhow, bail, Context, Result};
use regex::Regex;
use serde::Deserialize;

use crate::domain::geometry::{ContainerLayout, Orientation, Rect};
use crate::domain::tree::{SlotId, Template};
use crate::domain::workspace::SlotMatch;

// ------------------------------------------------------------------ raw JSON

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TreeSpec {
    #[serde(rename = "$schema")]
    pub schema: Option<String>,
    pub version: Option<u32>,
    pub comment: Option<String>,
    pub workspaces: Vec<WorkspaceSpec>,
    pub floating: Vec<FloatingSpec>,
    pub floating_defaults: Option<FrameSpec>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceSpec {
    pub name: String,
    #[serde(default)]
    pub comment: Option<String>,
    pub root: NodeSpec,
}

/// Either a container (`layout` + `children`) or a window slot (`window`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NodeSpec {
    /// horizontal (left/right) | vertical (top/bottom) | accordion-horizontal | accordion-vertical
    pub layout: Option<String>,
    pub children: Vec<NodeSpec>,
    /// `{}` accepts any window; `app` / `title` are regexes.
    pub window: Option<MatchSpec>,
    /// Share of the parent along its layout axis: `"2/3"`, `"25%"` (fractions) or a
    /// number (weight). Omitted = fair share of what is left.
    /// `width` / `height` are the explicit spellings: in a `horizontal` parent the
    /// children share the parent's width, in a `vertical` one its height.
    pub size: Option<SizeSpec>,
    pub width: Option<SizeSpec>,
    pub height: Option<SizeSpec>,
    pub comment: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MatchSpec {
    /// Regex on the application name.
    pub app: Option<String>,
    /// Regex on the bundle identifier, e.g. `^com\\.apple\\.Safari$`.
    pub app_id: Option<String>,
    pub title: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum SizeSpec {
    Weight(f64),
    Text(String),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FloatingSpec {
    #[serde(rename = "match")]
    pub matcher: MatchSpec,
    #[serde(default)]
    pub workspace: Option<String>,
    #[serde(default)]
    pub size: Option<SizeXY>,
    #[serde(default)]
    pub position: Option<Position>,
    #[serde(default)]
    pub comment: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FrameSpec {
    pub size: Option<SizeXY>,
    pub position: Option<Position>,
    pub comment: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SizeXY {
    pub width: Option<Dim>,
    pub height: Option<Dim>,
}

/// Pixels, or `"40%"` of the monitor's usable area.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum Dim {
    Px(f64),
    Text(String),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum Position {
    /// center | top-left | top | top-right | left | right | bottom-left | bottom | bottom-right
    Anchor(String),
    Xy(Xy),
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Xy {
    pub x: Option<Dim>,
    pub y: Option<Dim>,
}

// ------------------------------------------------------------------ compiled

pub struct CompiledWorkspace {
    pub name: String,
    pub template: Template,
    pub slots: BTreeMap<SlotId, SlotMatch>,
}

pub struct CompiledFloating {
    pub matcher: SlotMatch,
    pub workspace: Option<String>,
    pub frame: FrameSpec,
}

#[derive(Default)]
pub struct CompiledTree {
    pub workspaces: Vec<CompiledWorkspace>,
    pub floating: Vec<CompiledFloating>,
    pub defaults: Option<FrameSpec>,
}

impl CompiledTree {
    pub fn floating_for(&self, app: &str, app_id: &str, title: &str) -> Option<&CompiledFloating> {
        self.floating.iter().find(|f| f.matcher.matches(app, app_id, title))
    }
}

fn slot_match(m: &MatchSpec) -> Result<SlotMatch> {
    Ok(SlotMatch {
        app: m.app.as_deref().map(Regex::new).transpose().context("invalid `app` regex")?,
        app_id: m.app_id.as_deref().map(Regex::new).transpose().context("invalid `app_id` regex")?,
        title: m.title.as_deref().map(Regex::new).transpose().context("invalid `title` regex")?,
    })
}

#[derive(Debug, Clone, Copy)]
enum Share {
    Fraction(f64),
    Weight(f64),
}

fn parse_share(s: Option<&SizeSpec>) -> Result<Share> {
    Ok(match s {
        None => Share::Weight(1.0),
        Some(SizeSpec::Weight(w)) if *w > 0.0 => Share::Weight(*w),
        Some(SizeSpec::Weight(w)) => bail!("size must be positive, got {w}"),
        Some(SizeSpec::Text(t)) => {
            let t = t.trim();
            let frac = if let Some(p) = t.strip_suffix('%') {
                p.trim().parse::<f64>().map(|p| p / 100.0).ok()
            } else if let Some((a, b)) = t.split_once('/') {
                match (a.trim().parse::<f64>(), b.trim().parse::<f64>()) {
                    (Ok(a), Ok(b)) if b != 0.0 => Some(a / b),
                    _ => None,
                }
            } else {
                return Ok(Share::Weight(
                    t.parse::<f64>().ok().filter(|w| *w > 0.0).ok_or_else(|| anyhow!("invalid size '{t}'"))?,
                ));
            };
            match frac {
                Some(f) if f > 0.0 && f <= 1.0 => Share::Fraction(f),
                _ => bail!("invalid size '{t}' (use \"2/3\", \"25%\" or a positive number)"),
            }
        }
    })
}

/// Turns sizes into fractions summing to 1. Fractions ("2/3", "25%") claim
/// their share of the whole; weights (numbers, or nothing = 1) split the rest.
fn resolve_sizes(sizes: &[Option<&SizeSpec>]) -> Result<Vec<f64>> {
    let shares = sizes.iter().map(|s| parse_share(*s)).collect::<Result<Vec<_>>>()?;
    let fsum: f64 = shares.iter().map(|s| if let Share::Fraction(f) = s { *f } else { 0.0 }).sum();
    let wsum: f64 = shares.iter().map(|s| if let Share::Weight(w) = s { *w } else { 0.0 }).sum();
    if fsum > 1.0 + 1e-9 {
        bail!("sizes add up to more than the whole container");
    }
    if wsum == 0.0 {
        return Ok(shares.iter().map(|s| if let Share::Fraction(f) = s { f / fsum } else { 0.0 }).collect());
    }
    if fsum >= 1.0 - 1e-9 {
        bail!("fractional sizes use all the space, nothing left for the other children");
    }
    let rest = 1.0 - fsum;
    Ok(shares
        .iter()
        .map(|s| match s {
            Share::Fraction(f) => *f,
            Share::Weight(w) => rest * w / wsum,
        })
        .collect())
}

/// The share a child asks for along its parent's axis, from `size`, or from
/// `width` (horizontal parent) / `height` (vertical parent).
fn child_share<'a>(c: &'a NodeSpec, parent: Orientation, path: &str) -> Result<Option<&'a SizeSpec>> {
    let (along, across, along_name, across_name, parent_name, wanted) = match parent {
        Orientation::Horizontal => (&c.width, &c.height, "width", "height", "horizontal", "vertical"),
        Orientation::Vertical => (&c.height, &c.width, "height", "width", "vertical", "horizontal"),
    };
    if across.is_some() {
        bail!(
            "{path}: `{across_name}` has no effect here: the children of a {parent_name} container share its \
             {along_name} and each spans its full {across_name}. To size a window's {across_name}, put it in a \
             {wanted} container (\"layout\": \"{wanted}\") and set `{across_name}` on the children there"
        );
    }
    if c.size.is_some() && along.is_some() {
        bail!("{path}: give either `size` or `{along_name}`, not both (they mean the same here)");
    }
    Ok(c.size.as_ref().or(along.as_ref()))
}

fn build_node(
    n: &NodeSpec,
    next: &mut SlotId,
    slots: &mut BTreeMap<SlotId, SlotMatch>,
    path: &str,
) -> Result<Template> {
    match (&n.window, n.children.is_empty()) {
        (Some(_), false) => bail!("{path}: a node is either a `window` or a container with `children`, not both"),
        (Some(m), true) => {
            if n.layout.is_some() {
                bail!("{path}: a window slot has no `layout`");
            }
            *next += 1;
            slots.insert(*next, slot_match(m).with_context(|| path.to_string())?);
            Ok(Template::Slot(*next))
        }
        (None, true) => bail!("{path}: empty node, give it `window` or `children`"),
        (None, false) => {
            let layout: ContainerLayout = n
                .layout
                .as_deref()
                .unwrap_or("horizontal")
                .parse()
                .map_err(|e| anyhow!("{path}: {e}"))?;
            let sizes = n
                .children
                .iter()
                .enumerate()
                .map(|(i, c)| child_share(c, layout.orientation, &format!("{path}.children[{i}]")))
                .collect::<Result<Vec<_>>>()?;
            let weights = resolve_sizes(&sizes).with_context(|| path.to_string())?;
            let mut children = vec![];
            for (i, c) in n.children.iter().enumerate() {
                children.push((build_node(c, next, slots, &format!("{path}.children[{i}]"))?, weights[i]));
            }
            Ok(Template::Container { layout, children })
        }
    }
}

const ANCHORS: [&str; 9] =
    ["center", "top-left", "top", "top-right", "left", "right", "bottom-left", "bottom", "bottom-right"];

impl FrameSpec {
    fn validate(&self, what: &str) -> Result<()> {
        if let Some(s) = &self.size {
            for d in [&s.width, &s.height].into_iter().flatten() {
                dim(d, 1.0).with_context(|| format!("{what}: size"))?;
            }
        }
        match &self.position {
            Some(Position::Anchor(a)) if !ANCHORS.contains(&a.as_str()) => {
                bail!("{what}: unknown position '{a}' (one of {})", ANCHORS.join(", "))
            }
            Some(Position::Xy(xy)) => {
                for d in [&xy.x, &xy.y].into_iter().flatten() {
                    if !matches!(d, Dim::Text(t) if t == "center") {
                        dim(d, 1.0).with_context(|| format!("{what}: position"))?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// The frame for a window: `area` is the monitor's usable area, `current`
    /// the window's present frame (used for sizes the spec leaves out).
    pub fn resolve(&self, area: Rect, current: Rect) -> Rect {
        let size = self.size.clone().unwrap_or_default();
        let w = size.width.as_ref().and_then(|d| dim(d, area.w).ok()).unwrap_or(current.w).clamp(1.0, area.w);
        let h = size.height.as_ref().and_then(|d| dim(d, area.h).ok()).unwrap_or(current.h).clamp(1.0, area.h);
        let (cx, cy) = (area.x + (area.w - w) / 2.0, area.y + (area.h - h) / 2.0);
        let (l, t, r, b) = (area.x, area.y, area.right() - w, area.bottom() - h);
        let (x, y) = match &self.position {
            None => (cx, cy),
            Some(Position::Anchor(a)) => match a.as_str() {
                "top-left" => (l, t),
                "top" => (cx, t),
                "top-right" => (r, t),
                "left" => (l, cy),
                "right" => (r, cy),
                "bottom-left" => (l, b),
                "bottom" => (cx, b),
                "bottom-right" => (r, b),
                _ => (cx, cy),
            },
            Some(Position::Xy(xy)) => {
                let coord = |d: &Option<Dim>, origin: f64, total: f64, centred: f64| match d {
                    None => centred,
                    Some(Dim::Text(t)) if t == "center" => centred,
                    Some(d) => origin + dim(d, total).unwrap_or(0.0),
                };
                (coord(&xy.x, area.x, area.w, cx), coord(&xy.y, area.y, area.h, cy))
            }
        };
        Rect::new(x, y, w, h)
    }
}

fn dim(d: &Dim, total: f64) -> Result<f64> {
    match d {
        Dim::Px(p) => Ok(*p),
        Dim::Text(t) => {
            let t = t.trim();
            if let Some(p) = t.strip_suffix('%') {
                let p: f64 = p.trim().parse().map_err(|_| anyhow!("invalid percentage '{t}'"))?;
                return Ok(total * p / 100.0);
            }
            t.parse::<f64>().map_err(|_| anyhow!("invalid size/position '{t}' (pixels or \"40%\")"))
        }
    }
}

impl TreeSpec {
    pub fn compile(&self) -> Result<CompiledTree> {
        let mut workspaces = vec![];
        let mut seen = std::collections::HashSet::new();
        for w in &self.workspaces {
            if !seen.insert(w.name.clone()) {
                bail!("workspace '{}' is defined twice", w.name);
            }
            let mut slots = BTreeMap::new();
            let mut next = 0;
            let template = build_node(&w.root, &mut next, &mut slots, &format!("workspace '{}'.root", w.name))?;
            workspaces.push(CompiledWorkspace { name: w.name.clone(), template, slots });
        }
        let mut floating = vec![];
        for (i, f) in self.floating.iter().enumerate() {
            let what = format!("floating[{i}]");
            if f.matcher.app.is_none() && f.matcher.app_id.is_none() && f.matcher.title.is_none() {
                bail!("{what}: `match` needs `app`, `app_id` and/or `title`");
            }
            let frame = FrameSpec { size: f.size.clone(), position: f.position.clone(), comment: None };
            frame.validate(&what)?;
            floating.push(CompiledFloating {
                matcher: slot_match(&f.matcher).with_context(|| what.clone())?,
                workspace: f.workspace.clone(),
                frame,
            });
        }
        if let Some(d) = &self.floating_defaults {
            d.validate("floating_defaults")?;
        }
        Ok(CompiledTree { workspaces, floating, defaults: self.floating_defaults.clone() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(json: &str) -> TreeSpec {
        serde_json::from_str(json).unwrap()
    }

    fn weights(tpl: &Template) -> Vec<f64> {
        match tpl {
            Template::Container { children, .. } => children.iter().map(|c| c.1).collect(),
            _ => panic!(),
        }
    }

    #[test]
    fn sizes_fractions_weights_and_fair_default() {
        let near = |a: &[f64], b: &[f64]| a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-9);
        let node = |sizes: &str| {
            let kids: Vec<String> = sizes
                .split(',')
                .map(|s| if s.is_empty() { r#"{"window":{}}"#.into() } else { format!(r#"{{"window":{{}},"size":{s}}}"#) })
                .collect();
            let json = format!(r#"{{"workspaces":[{{"name":"1","root":{{"children":[{}]}}}}]}}"#, kids.join(","));
            weights(&parse(&json).compile().unwrap().workspaces[0].template)
        };
        assert!(near(&node(",,"), &[1.0 / 3.0; 3]), "fair by default");
        assert!(near(&node(r#""2/3","#), &[2.0 / 3.0, 1.0 / 3.0]));
        assert!(near(&node(r#""25%",,"#), &[0.25, 0.375, 0.375]));
        assert!(near(&node("2,1"), &[2.0 / 3.0, 1.0 / 3.0]), "weights");
        assert!(near(&node(r#""1/3","1/4""#), &[4.0 / 7.0, 3.0 / 7.0]), "only fractions: normalised");
    }

    #[test]
    fn width_and_height_are_the_explicit_forms_of_size() {
        let near = |a: &[f64], b: &[f64]| a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-9);
        let w = |json: &str| weights(&parse(json).compile().unwrap().workspaces[0].template);
        // horizontal parent: `width`
        assert!(near(
            &w(r#"{"workspaces":[{"name":"1","root":{"layout":"horizontal","children":[
                {"window":{},"width":"2/3"},{"window":{}}]}}]}"#),
            &[2.0 / 3.0, 1.0 / 3.0]
        ));
        // vertical parent: `height` (and `size` still works)
        assert!(near(
            &w(r#"{"workspaces":[{"name":"1","root":{"layout":"vertical","children":[
                {"window":{},"height":"25%"},{"window":{},"size":"3/4"}]}}]}"#),
            &[0.25, 0.75]
        ));
        // each column sizes its own rows
        let t = parse(
            r#"{"workspaces":[{"name":"1","root":{"layout":"horizontal","children":[
                {"window":{},"width":"2/3"},
                {"layout":"vertical","children":[{"window":{},"height":"1/4"},{"window":{},"height":"3/4"}]}]}}]}"#,
        )
        .compile()
        .unwrap();
        match &t.workspaces[0].template {
            Template::Container { children, .. } => match &children[1].0 {
                Template::Container { children, .. } => {
                    assert!(near(&children.iter().map(|c| c.1).collect::<Vec<_>>(), &[0.25, 0.75]))
                }
                _ => panic!(),
            },
            _ => panic!(),
        }
    }

    #[test]
    fn wrong_axis_and_duplicate_sizes_are_explained() {
        let err = |j: &str| parse(j).compile().err().map(|e| format!("{e:#}")).unwrap_or_default();
        let e = err(r#"{"workspaces":[{"name":"1","root":{"layout":"horizontal","children":[{"window":{},"height":"1/2"}]}}]}"#);
        assert!(e.contains("`height` has no effect") && e.contains("vertical container"), "{e}");
        let e = err(r#"{"workspaces":[{"name":"1","root":{"layout":"vertical","children":[{"window":{},"width":"1/2"}]}}]}"#);
        assert!(e.contains("`width` has no effect") && e.contains("horizontal container"), "{e}");
        let e = err(r#"{"workspaces":[{"name":"1","root":{"children":[{"window":{},"size":"1/2","width":"1/2"}]}}]}"#);
        assert!(e.contains("either `size` or `width`"), "{e}");
    }

    #[test]
    fn rejects_bad_specs() {
        let err = |json: &str| parse(json).compile().err().map(|e| format!("{e:#}")).unwrap_or_default();
        assert!(err(r#"{"workspaces":[{"name":"1","root":{"layout":"diagonal","children":[{"window":{}}]}}]}"#)
            .contains("invalid layout"));
        assert!(err(r#"{"workspaces":[{"name":"1","root":{"children":[{"window":{},"size":"3/4"},{"window":{},"size":"3/4"}]}}]}"#)
            .contains("more than the whole"));
        assert!(err(r#"{"workspaces":[{"name":"1","root":{"children":[]}}]}"#).contains("empty node"));
        assert!(err(r#"{"workspaces":[{"name":"1","root":{"window":{"app":"("},"children":[]}}]}"#).contains("regex"));
        assert!(err(r#"{"floating":[{"match":{}}]}"#).contains("needs"));
        assert!(err(r#"{"floating":[{"match":{"app":"x"},"position":"nowhere"}]}"#).contains("unknown position"));
        assert!(serde_json::from_str::<TreeSpec>(r#"{"worksapces":[]}"#).is_err(), "typos are rejected");
    }

    #[test]
    fn app_id_is_a_valid_matcher_everywhere() {
        let t = parse(
            r#"{ "workspaces": [ { "name": "1", "root": { "children": [ { "window": { "app_id": "^com\\.apple\\.Safari$" } } ] } } ],
                 "floating": [ { "match": { "app_id": "^com\\.apple\\.calculator$" } } ] }"#,
        )
        .compile()
        .unwrap();
        assert!(t.workspaces[0].slots[&1].matches("Whatever", "com.apple.Safari", ""));
        assert!(!t.workspaces[0].slots[&1].matches("Safari", "com.other", ""), "name alone is not enough");
        assert!(t.floating_for("Calculator", "com.apple.calculator", "").is_some());
        assert!(t.floating_for("Calculator", "com.apple.other", "").is_none());
        let err = |j: &str| parse(j).compile().err().map(|e| format!("{e:#}")).unwrap_or_default();
        assert!(err(r#"{"floating":[{"match":{"app_id":"("}}]}"#).contains("app_id"), "bad regex names the field");
    }

    #[test]
    fn resolves_floating_frames() {
        let area = Rect::new(100.0, 50.0, 1000.0, 600.0);
        let cur = Rect::new(0.0, 0.0, 200.0, 100.0);
        let f = |json: &str| serde_json::from_str::<FrameSpec>(json).unwrap().resolve(area, cur);
        assert_eq!(f(r#"{"size":{"width":400,"height":"50%"},"position":"center"}"#), Rect::new(400.0, 200.0, 400.0, 300.0));
        assert_eq!(f(r#"{"size":{"width":400,"height":300},"position":"top-right"}"#), Rect::new(700.0, 50.0, 400.0, 300.0));
        assert_eq!(f(r#"{"size":{"width":"50%","height":"50%"},"position":{"x":"10%","y":20}}"#), Rect::new(200.0, 70.0, 500.0, 300.0));
        assert_eq!(f(r#"{}"#), Rect::new(500.0, 300.0, 200.0, 100.0), "keeps size, centred");
        assert_eq!(f(r#"{"size":{"width":5000}}"#).w, 1000.0, "clamped to the monitor");
    }
}
