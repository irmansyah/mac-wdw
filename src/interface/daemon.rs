//! The daemon: a single-threaded actor that owns the window manager. IPC
//! connections, listeners and the poll timer all talk to it via one channel.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::{Command as Proc, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;

use super::cli;
use crate::application::config::{Config, ListenerConfig};
use crate::application::manager::WindowManager;
use crate::application::protocol::{Event, Inbound, Request, Response};
use crate::application::reactions::{Action, Reactor};
use crate::domain::mouse::MouseSettings;
use crate::infrastructure::{config_loader, ipc, listener, platform};

struct Daemon {
    manager: WindowManager,
    reactor: Reactor,
    subscribers: Vec<Sender<Event>>,
    queue: VecDeque<Event>,
    extra_listeners: Vec<ListenerConfig>,
    config_path: PathBuf,
    tx: Sender<Inbound>,
    generation: Arc<AtomicU64>,
    poll_ms: Arc<AtomicU64>,
    mouse: Arc<Mutex<MouseSettings>>,
    mouse_started: bool,
    running: bool,
}

pub fn run(config_path: PathBuf) -> Result<()> {
    let config = config_loader::load(&config_path)?;
    let backend = platform::create_backend()?;
    let mut manager = WindowManager::new(backend, config.clone())?;
    manager.set_tree(config_loader::load_tree(&config_path, &config)?)?;
    let mouse_settings = config.mouse.settings().map_err(anyhow::Error::msg)?;

    let (tx, rx) = mpsc::channel::<Inbound>();
    let socket = ipc::socket_path();
    ipc::serve(&socket, tx.clone())?;

    let poll_ms = Arc::new(AtomicU64::new(config.general.poll_interval_ms));
    {
        let (tx, poll_ms) = (tx.clone(), poll_ms.clone());
        thread::Builder::new().name("ticker".into()).spawn(move || loop {
            thread::sleep(Duration::from_millis(poll_ms.load(Ordering::Relaxed).max(20)));
            if tx.send(Inbound::Tick).is_err() {
                break;
            }
        })?;
    }

    let mut d = Daemon {
        manager,
        reactor: Reactor::new(&config.on)?,
        subscribers: vec![],
        queue: VecDeque::new(),
        extra_listeners: vec![],
        config_path,
        tx,
        generation: Arc::new(AtomicU64::new(0)),
        poll_ms,
        mouse: Arc::new(Mutex::new(mouse_settings)),
        mouse_started: false,
        running: true,
    };
    d.start_listeners(&config);
    d.ensure_mouse();

    // launchctl stops the daemon with SIGTERM, Ctrl+C sends SIGINT.
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    for signal in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT, signal_hook::consts::SIGHUP] {
        signal_hook::flag::register(signal, stop.clone())?;
    }

    log::info!("mac-wdw daemon ready on {}", socket.display());
    d.tick();
    for line in &config.general.startup {
        d.run_line(line);
    }
    d.pump();

    // While the button is down a title-bar drag is followed more closely.
    const DRAG_POLL: Duration = Duration::from_millis(30);
    let mut drag_poll = Instant::now() + DRAG_POLL;
    while d.running {
        let next = if d.manager.title_drag_active() {
            if Instant::now() >= drag_poll {
                d.drag_tick();
                drag_poll = Instant::now() + DRAG_POLL;
            }
            rx.recv_timeout(drag_poll.saturating_duration_since(Instant::now()))
        } else {
            rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
        };
        match next {
            Ok(Inbound::Tick) if stop.load(Ordering::SeqCst) => d.running = false,
            Ok(Inbound::Tick) => d.tick(),
            Ok(Inbound::Event(ev)) => {
                d.queue.push_back(ev);
                d.pump();
            }
            Ok(Inbound::Subscribe(s)) => d.subscribers.push(s),
            Ok(Inbound::Mouse(ev)) => {
                if let Err(e) = d.manager.mouse(ev) {
                    log::warn!("mouse event failed: {e:#}");
                }
                d.queue.extend(d.manager.take_events());
                d.pump();
            }
            Ok(Inbound::Request { req, reply }) => {
                let resp = d.handle(req);
                let _ = reply.send(resp);
                if !d.running {
                    // Give the IPC thread a moment to flush the reply before we exit.
                    thread::sleep(Duration::from_millis(100));
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    d.manager.release_all();
    let _ = std::fs::remove_file(&socket);
    log::info!("mac-wdw daemon stopped");
    Ok(())
}

impl Daemon {
    fn tick(&mut self) {
        if let Err(e) = self.manager.sync() {
            log::warn!("sync failed: {e:#}");
        }
        self.queue.extend(self.manager.take_events());
        self.pump();
    }

    fn drag_tick(&mut self) {
        if let Err(e) = self.manager.track_drag() {
            log::warn!("drag tracking failed: {e:#}");
        }
        self.queue.extend(self.manager.take_events());
        self.pump();
    }

    fn start_listeners(&mut self, config: &Config) {
        let mine = self.generation.load(Ordering::SeqCst);
        for l in config.listeners.iter().chain(&self.extra_listeners) {
            listener::spawn(l.clone(), self.tx.clone(), self.generation.clone(), mine);
        }
    }

    /// Public entry for external requests: execute, then process consequences.
    fn handle(&mut self, req: Request) -> Response {
        let resp = self.execute_request(req);
        self.pump();
        resp
    }

    fn execute_request(&mut self, req: Request) -> Response {
        match req {
            Request::Command(cmd) => {
                if let Err(e) = self.manager.sync() {
                    log::warn!("sync failed: {e:#}");
                }
                let r = self.manager.execute(cmd);
                self.queue.extend(self.manager.take_events());
                match r {
                    Ok(out) => Response::ok(out),
                    Err(e) => Response::err(e),
                }
            }
            Request::Emit { event, payload } => {
                self.queue.push_back(Event::new(event, payload).with("source", "emit"));
                Response::ok(None)
            }
            Request::Listen(cfg) => {
                let mine = self.generation.load(Ordering::SeqCst);
                listener::spawn(cfg.clone(), self.tx.clone(), self.generation.clone(), mine);
                self.extra_listeners.push(cfg);
                Response::ok(None)
            }
            Request::Reload => match self.reload() {
                Ok(()) => Response::ok(Some("config reloaded".into())),
                Err(e) => Response::err(e),
            },
            Request::Quit => {
                self.running = false;
                Response::ok(None)
            }
            Request::Ping => Response::ok(Some("pong".into())),
            Request::Subscribe => Response::err("subscribe is only valid on a dedicated connection"),
        }
    }

    /// Starts the modifier+mouse listener once, if it is enabled.
    fn ensure_mouse(&mut self) {
        let enabled = self.mouse.lock().map(|m| m.enabled).unwrap_or(false);
        if enabled && !self.mouse_started {
            self.mouse_started = true;
            if let Err(e) = platform::spawn_mouse(self.mouse.clone(), self.tx.clone()) {
                log::error!("cannot start modifier+mouse dragging: {e:#}");
            }
        }
    }

    fn reload(&mut self) -> Result<()> {
        let config = config_loader::load(&self.config_path)?;
        let reactor = Reactor::new(&config.on)?;
        let tree = config_loader::load_tree(&self.config_path, &config)?; // validated before anything changes
        let mouse = config.mouse.settings().map_err(anyhow::Error::msg)?;
        self.manager.reconfigure(config.clone())?;
        self.manager.set_tree(tree)?;
        if let Ok(mut m) = self.mouse.lock() {
            *m = mouse;
        }
        self.ensure_mouse();
        self.reactor = reactor;
        self.poll_ms.store(config.general.poll_interval_ms, Ordering::Relaxed);
        self.generation.fetch_add(1, Ordering::SeqCst); // retire old listeners
        self.start_listeners(&config);
        self.queue.extend(self.manager.take_events());
        self.queue.push_back(Event::new("config_reloaded", ""));
        Ok(())
    }

    fn run_line(&mut self, line: &str) {
        match cli::parse_line(line) {
            Ok(Some(req)) => {
                let r = self.execute_request(req);
                if !r.ok {
                    log::warn!("`{line}` failed: {}", r.error.unwrap_or_default());
                }
            }
            Ok(None) => log::warn!("`{line}` is not allowed here"),
            Err(e) => log::warn!("`{line}`: {e:#}"),
        }
    }

    /// Processes queued events: publish to subscribers, then run matching reactions
    /// (which may enqueue more events; bounded to avoid feedback loops).
    fn pump(&mut self) {
        let mut budget = 512;
        while let Some(ev) = self.queue.pop_front() {
            if budget == 0 {
                log::warn!("event loop limit hit, dropping {} queued events (rule feedback loop?)", self.queue.len());
                self.queue.clear();
                break;
            }
            budget -= 1;
            log::debug!("event {} {:?}", ev.name, ev.payload);
            self.subscribers.retain(|s| s.send(ev.clone()).is_ok());

            for action in self.reactor.react(&ev) {
                match action {
                    Action::Run(args) => match cli::parse_args(&args) {
                        Ok(Some(req)) => {
                            let r = self.execute_request(req);
                            if !r.ok {
                                log::warn!("`{}` failed: {}", args.join(" "), r.error.unwrap_or_default());
                            }
                        }
                        Ok(None) => log::warn!("`{}` is not allowed in a rule", args.join(" ")),
                        Err(e) => log::warn!("`{}`: {e:#}", args.join(" ")),
                    },
                    Action::Exec { script, env } => spawn_shell(&script, env),
                }
            }
        }
    }
}

fn spawn_shell(script: &str, env: Vec<(String, String)>) {
    match Proc::new("sh").args(["-c", script]).envs(env).stdin(Stdio::null()).spawn() {
        Ok(mut child) => {
            thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(e) => log::warn!("cannot run `{script}`: {e}"),
    }
}
