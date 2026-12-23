//! Infrastructure layer: adapters for the outside world (files, sockets,
//! subprocesses, the macOS Accessibility API).

pub mod config_loader;
pub mod ipc;
pub mod listener;
pub mod platform;
