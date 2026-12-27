//! Composition root.
//!
//! Layers (dependencies point inward only):
//!   interface → infrastructure → application → domain

mod application;
mod domain;
mod infrastructure;
mod interface;

use anyhow::Result;
use clap::Parser;

use infrastructure::{config_loader, ipc, platform};
use interface::cli::{Cli, Cmd};

fn main() {
    if let Err(e) = run() {
        eprintln!("mac-wdw: {e:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let path = config_loader::config_path(cli.config.as_deref());

    match cli.command {
        Cmd::Daemon => {
            env_logger::Builder::from_env(env_logger::Env::new().filter_or("MAC_WDW_LOG", "info")).init();
            platform::run_app(move || interface::daemon::run(path))
        }
        Cmd::ConfigInit { force } => {
            for p in config_loader::init(&path, force)? {
                println!("wrote {}", p.display());
            }
            Ok(())
        }
        Cmd::ConfigPath => {
            println!("{}", path.display());
            Ok(())
        }
        Cmd::Subscribe { event } => ipc::subscribe(|ev| {
            if event.as_deref().map_or(true, |n| n == ev.name) {
                println!("{}", serde_json::to_string(&ev).unwrap_or_default());
            }
            true
        }),
        other => {
            let req = other.into_request()?.expect("daemon-bound command");
            let resp = ipc::send(&req)?;
            if let Some(out) = resp.output {
                println!("{out}");
            }
            if !resp.ok {
                anyhow::bail!(resp.error.unwrap_or_else(|| "request failed".into()));
            }
            Ok(())
        }
    }
}
