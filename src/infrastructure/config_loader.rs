use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::application::config::Config;
use crate::application::layout_spec::TreeSpec;

/// The sample config (`mac-wdw config-init`). Embedded in debug builds only.
#[cfg(debug_assertions)]
pub const DEFAULT_CONFIG: &str = include_str!("../../config.toml");
#[cfg(not(debug_assertions))]
pub const DEFAULT_CONFIG: &str = "";

/// The sample predefined window tree. Embedded in debug builds only.
#[cfg(debug_assertions)]
pub const DEFAULT_TREE: &str = include_str!("../../window_tree.json");
#[cfg(not(debug_assertions))]
pub const DEFAULT_TREE: &str = "";

/// Resolution order: explicit path > `$MAC_WDW_CONFIG` > `~/.config/mac-wdw/config.toml`.
pub fn config_path(explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    if let Some(p) = std::env::var_os("MAC_WDW_CONFIG") {
        return PathBuf::from(p);
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("mac-wdw").join("config.toml")
}

pub fn parse(text: &str) -> Result<Config> {
    toml::from_str(text).context("invalid config")
}

/// Loads the config; a missing file means "use defaults".
pub fn load(path: &Path) -> Result<Config> {
    match std::fs::read_to_string(path) {
        Ok(text) => parse(&text).with_context(|| format!("in {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            log::warn!("{} not found, using defaults", path.display());
            Ok(Config::default())
        }
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Where `window_tree.json` lives: relative paths are resolved against the
/// config file's folder; an empty setting disables the predefined tree.
pub fn tree_path(config_path: &Path, setting: &str) -> Option<PathBuf> {
    let setting = setting.trim();
    if setting.is_empty() {
        return None;
    }
    let p = Path::new(setting);
    Some(if p.is_absolute() {
        p.to_path_buf()
    } else {
        config_path.parent().unwrap_or_else(|| Path::new(".")).join(p)
    })
}

pub fn parse_tree(text: &str) -> Result<TreeSpec> {
    serde_json::from_str(text).context("invalid window tree JSON")
}

/// Loads the predefined window tree; a missing file means "none".
pub fn load_tree(config_path: &Path, config: &Config) -> Result<Option<TreeSpec>> {
    let Some(path) = tree_path(config_path, &config.general.window_tree) else { return Ok(None) };
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let spec = parse_tree(&text).with_context(|| format!("in {}", path.display()))?;
            spec.compile().with_context(|| format!("in {}", path.display()))?; // fail early, with the file name
            Ok(Some(spec))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            log::info!("{} not found: no predefined window tree", path.display());
            Ok(None)
        }
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Writes config.toml and window_tree.json (the latter only if missing, unless `force`).
/// Only available in debug builds, which carry the sample files.
pub fn init(path: &Path, force: bool) -> Result<Vec<PathBuf>> {
    if !cfg!(debug_assertions) {
        anyhow::bail!("config-init is only available in debug builds");
    }
    if path.exists() && !force {
        anyhow::bail!("{} already exists (use --force to overwrite)", path.display());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, DEFAULT_CONFIG)?;
    let mut written = vec![path.to_path_buf()];
    if let Some(tree) = tree_path(path, &Config::default().general.window_tree) {
        if force || !tree.exists() {
            std::fs::write(&tree, DEFAULT_TREE)?;
            written.push(tree);
        }
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::config::ListenerKind;

    #[cfg(debug_assertions)]
    #[test]
    fn shipped_config_is_valid() {
        let c = parse(DEFAULT_CONFIG).unwrap();
        assert!(!c.general.workspaces.is_empty());
        assert!(!c.on.is_empty());
    }

    #[test]
    fn rules_accept_app_id() {
        let c = parse("[[rules]]\napp_id = \"^com\\\\.apple\\\\.Safari$\"\nworkspace = \"2\"").unwrap();
        assert_eq!(c.rules[0].app_id.as_deref(), Some(r"^com\.apple\.Safari$"));
    }

    #[cfg(debug_assertions)]
    #[test]
    fn shipped_window_tree_is_valid() {
        let spec = parse_tree(DEFAULT_TREE).unwrap();
        let tree = spec.compile().unwrap();
        assert!(!tree.workspaces.is_empty());
        assert!(!tree.floating.is_empty());
        assert!(tree.defaults.is_some());
    }

    #[test]
    fn tree_path_resolution() {
        let cfg = Path::new("/home/me/.config/mac-wdw/config.toml");
        assert_eq!(tree_path(cfg, "window_tree.json"), Some(PathBuf::from("/home/me/.config/mac-wdw/window_tree.json")));
        assert_eq!(tree_path(cfg, "/abs/t.json"), Some(PathBuf::from("/abs/t.json")));
        assert_eq!(tree_path(cfg, "  "), None);
    }

    #[test]
    fn mouse_and_layout_sections_parse() {
        let c = parse("[mouse]\nmodifier = \"cmd+shift\"\nmove_button = \"right\"\nresize_button = \"left\"\n[layout]\nlock_tiled = false").unwrap();
        let m = c.mouse.settings().unwrap();
        assert!(m.modifiers.cmd && m.modifiers.shift);
        assert!(!c.layout.lock_tiled);
        assert!(parse("[mouse]\nresize_button = \"left\"").unwrap().mouse.settings().is_err(), "same button twice");
    }

    #[test]
    fn listener_kinds_parse() {
        let c = parse(
            r#"
            [[listeners]]
            name = "a"
            kind = "poll"
            command = "echo hi"
            interval_ms = 250

            [[listeners]]
            name = "b"
            event = "bee"
            kind = "process"
            command = "tail -f /dev/null"

            [[listeners]]
            name = "c"
            kind = "socket"
            path = "/tmp/x.sock"
            "#,
        )
        .unwrap();
        assert!(matches!(c.listeners[0].kind, ListenerKind::Poll { interval_ms: 250, .. }));
        assert_eq!(c.listeners[1].event_name(), "bee");
        assert!(matches!(c.listeners[1].kind, ListenerKind::Process { restart: true, .. }));
        assert!(matches!(c.listeners[2].kind, ListenerKind::Socket { .. }));
    }

    #[test]
    fn drop_preview_and_minimum_size_parse() {
        let c = parse("[layout]\nmin_width = 400\n[drop_preview]\nenabled = false\nfill_color = \"#11223344\"").unwrap();
        assert_eq!((c.layout.min_width, c.layout.min_height), (400, 200), "unset keys keep defaults");
        assert!(!c.drop_preview.enabled);
        let fill = c.drop_preview.style().unwrap().fill;
        assert_eq!((fill.r, fill.a), (17.0 / 255.0, 68.0 / 255.0));
        for bad in ["red", "#12345", "#GG0000", "#\u{e9}0000"] {
            assert!(bad.parse::<crate::domain::drop::Color>().is_err(), "{bad}");
        }
        assert!(parse("[drop_preview]\ncolour = \"#000000\"").is_err());
    }

    #[test]
    fn unknown_keys_are_rejected() {
        assert!(parse("[gaps]\ninnr = 3").is_err());
    }
}
