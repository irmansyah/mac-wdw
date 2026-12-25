use std::path::PathBuf;

use anyhow::{anyhow, Result};
use clap::{Args, Parser, Subcommand};

use crate::application::config::{ListenerConfig, ListenerKind};
use crate::application::protocol::Request;
use crate::application::reactions::split_args;
use crate::domain::command::{Command, Dimension, FloatMode, Selector};
use crate::domain::geometry::{ContainerLayout, Direction, Orientation, Rect};
use crate::domain::monitor::MonitorTarget;

#[derive(Parser, Debug)]
#[command(name = "mac-wdw", version, about = "Mac wdw — an i3-like tiling window manager for macOS")]
pub struct Cli {
    /// Path to config.toml (default: ~/.config/mac-wdw/config.toml)
    #[arg(long, short, global = true)]
    pub config: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// Run the window manager daemon
    Daemon,
    /// Write the default config.toml
    ConfigInit {
        #[arg(long)]
        force: bool,
    },
    /// Print the config file path in use
    ConfigPath,
    /// Re-read config.toml in the running daemon
    Reload,
    /// Stop the running daemon
    Quit,
    /// Check that the daemon is running
    Ping,
    /// Send an event to the daemon (lets any app trigger `[[on]]` rules)
    Emit {
        event: String,
        #[arg(default_value = "")]
        payload: String,
    },
    /// Stream daemon events as JSON lines (for status bars, scripts, ...)
    Subscribe {
        /// Only print events with this name
        #[arg(long)]
        event: Option<String>,
    },
    /// Start a listener in the running daemon: events from another app
    Listen(ListenArgs),
    #[command(flatten)]
    Wm(WmCmd),
}

#[derive(Args, Debug)]
pub struct ListenArgs {
    /// Listener name (also the event name unless --event is given)
    pub name: String,
    #[arg(long)]
    pub event: Option<String>,
    /// Long-running command; each stdout line is an event
    #[arg(long, group = "source")]
    pub exec: Option<String>,
    /// Command polled periodically; changes in output are events
    #[arg(long, group = "source")]
    pub poll: Option<String>,
    /// Unix socket to read lines from
    #[arg(long, group = "source")]
    pub socket: Option<String>,
    #[arg(long, default_value_t = 1000)]
    pub interval_ms: u64,
}

#[derive(Args, Debug, Default)]
pub struct SelectorArgs {
    /// Window id(s), comma separated
    #[arg(long, value_delimiter = ',')]
    pub id: Vec<u32>,
    /// Application name (regex)
    #[arg(long)]
    pub app: Option<String>,
    /// Application bundle id (regex), e.g. com.apple.Safari
    #[arg(long)]
    pub app_id: Option<String>,
    /// Window title (regex)
    #[arg(long)]
    pub title: Option<String>,
    /// Windows of this workspace
    #[arg(long)]
    pub workspace: Option<String>,
    /// Windows on this monitor: main | <number, left to right> | <name regex>
    #[arg(long)]
    pub monitor: Option<MonitorTarget>,
    /// Every managed window
    #[arg(long)]
    pub all: bool,
}

impl From<SelectorArgs> for Selector {
    fn from(a: SelectorArgs) -> Self {
        Selector { ids: a.id, app: a.app, app_id: a.app_id, title: a.title, workspace: a.workspace, monitor: a.monitor, all: a.all }
    }
}

/// Window-management commands. Commands that take selector flags act on the
/// focused window when none are given.
#[derive(Subcommand, Debug)]
pub enum WmCmd {
    /// Focus the neighbouring window
    Focus { direction: Direction },
    /// Focus a specific window
    FocusWindow(#[command(flatten)] SelectorArgs),
    /// Swap the focused window with its neighbour
    Move { direction: Direction },
    /// Focus another monitor: left|right|up|down|next|prev|main|<number>|<name>
    FocusMonitor { target: MonitorTarget },
    /// Send window(s) to another monitor
    MoveToMonitor {
        target: MonitorTarget,
        #[command(flatten)]
        sel: SelectorArgs,
    },
    /// Show the current workspace on another monitor (swaps with the one there)
    MoveWorkspaceToMonitor { target: MonitorTarget },
    /// Switch to a workspace
    Workspace { name: String },
    /// Send window(s) to a workspace
    MoveToWorkspace {
        name: String,
        #[command(flatten)]
        sel: SelectorArgs,
    },
    /// Float / tile window(s)
    Float {
        #[arg(default_value = "toggle")]
        mode: FloatMode,
        #[command(flatten)]
        sel: SelectorArgs,
    },
    /// Close window(s)
    Close {
        /// Quit the app when closing its last window
        #[arg(long)]
        quit_if_last_window: bool,
        #[command(flatten)]
        sel: SelectorArgs,
    },
    /// Float window(s) at an explicit frame
    Frame {
        #[arg(allow_negative_numbers = true)]
        x: f64,
        #[arg(allow_negative_numbers = true)]
        y: f64,
        w: f64,
        h: f64,
        #[command(flatten)]
        sel: SelectorArgs,
    },
    /// Next window opens beside the focused one with this orientation
    Split { orientation: Orientation },
    /// Flip the focused window's container between horizontal/vertical
    Flip,
    /// Grow/shrink the focused window by a percentage, e.g. `resize width +5`
    Resize {
        dimension: Dimension,
        #[arg(allow_hyphen_values = true)]
        percent: i32,
    },
    /// Container layout of the focused window: horizontal | vertical | accordion-horizontal | accordion-vertical
    Layout { layout: ContainerLayout },
    /// Reset every split of the current workspace to equal sizes (`--all`: every workspace)
    Balance {
        #[arg(long)]
        all: bool,
    },
    /// Re-apply the layout to every window
    Retile,
    /// List windows as JSON
    ListWindows(#[command(flatten)] SelectorArgs),
    /// List workspaces as JSON
    ListWorkspaces,
    /// List monitors as JSON
    ListMonitors,
    /// Show current workspace / focus summary
    Status,
}

impl From<WmCmd> for Command {
    fn from(c: WmCmd) -> Self {
        match c {
            WmCmd::Focus { direction } => Command::Focus { direction },
            WmCmd::FocusWindow(s) => Command::FocusWindow { selector: s.into() },
            WmCmd::Move { direction } => Command::Move { direction },
            WmCmd::FocusMonitor { target } => Command::FocusMonitor { target },
            WmCmd::MoveToMonitor { target, sel } => Command::MoveToMonitor { target, selector: sel.into() },
            WmCmd::MoveWorkspaceToMonitor { target } => Command::MoveWorkspaceToMonitor { target },
            WmCmd::Workspace { name } => Command::Workspace { name },
            WmCmd::MoveToWorkspace { name, sel } => Command::MoveToWorkspace { name, selector: sel.into() },
            WmCmd::Float { mode, sel } => Command::Float { mode, selector: sel.into() },
            WmCmd::Close { quit_if_last_window: false, sel } => Command::Close { selector: sel.into() },
            WmCmd::Close { quit_if_last_window: true, sel } => Command::CloseOrQuit { selector: sel.into() },
            WmCmd::Frame { x, y, w, h, sel } => Command::Frame { rect: Rect::new(x, y, w, h), selector: sel.into() },
            WmCmd::Split { orientation } => Command::Split { orientation },
            WmCmd::Flip => Command::Flip,
            WmCmd::Resize { dimension, percent } => Command::Resize { dimension, percent },
            WmCmd::Layout { layout } => Command::Layout { layout },
            WmCmd::Balance { all } => Command::Balance { all },
            WmCmd::Retile => Command::Retile,
            WmCmd::ListWindows(s) => Command::ListWindows { selector: s.into() },
            WmCmd::ListWorkspaces => Command::ListWorkspaces,
            WmCmd::ListMonitors => Command::ListMonitors,
            WmCmd::Status => Command::Status,
        }
    }
}

impl ListenArgs {
    pub fn into_config(self) -> Result<ListenerConfig> {
        let kind = match (self.exec, self.poll, self.socket) {
            (Some(command), None, None) => ListenerKind::Process { command, restart: true },
            (None, Some(command), None) => {
                ListenerKind::Poll { command, interval_ms: self.interval_ms, emit_initial: false }
            }
            (None, None, Some(path)) => ListenerKind::Socket { path },
            _ => return Err(anyhow!("give exactly one of --exec, --poll or --socket")),
        };
        Ok(ListenerConfig { name: self.name, event: self.event, kind })
    }
}

impl Cmd {
    /// The daemon request this command stands for, if it is one that goes
    /// through the daemon.
    pub fn into_request(self) -> Result<Option<Request>> {
        Ok(Some(match self {
            Cmd::Wm(c) => Request::Command(c.into()),
            Cmd::Reload => Request::Reload,
            Cmd::Quit => Request::Quit,
            Cmd::Ping => Request::Ping,
            Cmd::Emit { event, payload } => Request::Emit { event, payload },
            Cmd::Listen(a) => Request::Listen(a.into_config()?),
            Cmd::Daemon | Cmd::ConfigInit { .. } | Cmd::ConfigPath | Cmd::Subscribe { .. } => return Ok(None),
        }))
    }
}

/// Parses a command line given as arguments (without the program name), the
/// same grammar as the real CLI. Used for `[[on]] run = [...]` and `startup`.
pub fn parse_args(args: &[String]) -> Result<Option<Request>> {
    let full = std::iter::once("mac-wdw".to_string()).chain(args.iter().cloned());
    let cli = Cli::try_parse_from(full).map_err(|e| anyhow!("{}", e.render()))?;
    cli.command.into_request()
}

pub fn parse_line(line: &str) -> Result<Option<Request>> {
    let args = split_args(line).map_err(|e| anyhow!(e))?;
    parse_args(&args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_selector_commands() {
        let r = parse_line("move-to-workspace 2 --app 'Google Chrome' --title docs").unwrap().unwrap();
        match r {
            Request::Command(Command::MoveToWorkspace { name, selector }) => {
                assert_eq!(name, "2");
                assert_eq!(selector.app.as_deref(), Some("Google Chrome"));
                assert_eq!(selector.title.as_deref(), Some("docs"));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn parses_app_id_selector() {
        match parse_line("close --app-id '^com\\.apple\\.Safari$' --title docs").unwrap().unwrap() {
            Request::Command(Command::Close { selector }) => {
                assert_eq!(selector.app_id.as_deref(), Some(r"^com\.apple\.Safari$"));
                assert!(selector.app.is_none());
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn parses_negative_numbers() {
        assert!(parse_line("resize width -5").unwrap().is_some());
        assert!(parse_line("frame -10 20 800 600 --all").unwrap().is_some());
    }

    #[test]
    fn parses_monitor_commands() {
        assert!(parse_line("focus-monitor right").unwrap().is_some());
        assert!(parse_line("move-to-monitor 2 --app Slack").unwrap().is_some());
        assert!(parse_line("move-workspace-to-monitor main").unwrap().is_some());
        assert!(parse_line("list-windows --monitor 2").unwrap().is_some());
        assert!(parse_line("focus-monitor 0").is_err());
    }

    #[test]
    fn parses_balance() {
        assert!(parse_line("balance").unwrap().is_some());
        assert!(parse_line("balance --all").unwrap().is_some());
    }

    #[test]
    fn parses_layout_command() {
        assert!(parse_line("layout accordion-vertical").unwrap().is_some());
        assert!(parse_line("layout stacking").unwrap().is_some());
        assert!(parse_line("layout diagonal").is_err());
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse_line("frobnicate").is_err());
    }
}
