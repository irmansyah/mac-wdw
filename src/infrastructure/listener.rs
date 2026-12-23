//! Generic "listen to other apps" adapters. Each listener turns something
//! external (process output, a changing command result, a socket) into
//! [`Event`]s pushed to the daemon. Listeners belong to a *generation*; when
//! the generation counter moves on (config reload) they shut themselves down.

use std::io::{BufRead, BufReader, ErrorKind};
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::application::config::{ListenerConfig, ListenerKind};
use crate::application::protocol::{Event, Inbound};

#[derive(Clone)]
struct Ctx {
    cfg: ListenerConfig,
    tx: Sender<Inbound>,
    generation: Arc<AtomicU64>,
    mine: u64,
}

impl Ctx {
    fn alive(&self) -> bool {
        self.generation.load(Ordering::SeqCst) == self.mine
    }
    /// Returns false when the daemon is gone.
    fn emit(&self, payload: &str) -> bool {
        let payload = payload.trim_end_matches(['\r', '\n']);
        if payload.is_empty() {
            return true;
        }
        let ev = Event::new(self.cfg.event_name(), payload).with("listener", &self.cfg.name);
        self.tx.send(Inbound::Event(ev)).is_ok()
    }
    /// Sleeps in small slices so shutdown is prompt. Returns false if no longer alive.
    fn sleep(&self, total: Duration) -> bool {
        let slice = Duration::from_millis(100);
        let mut left = total;
        while left > Duration::ZERO {
            if !self.alive() {
                return false;
            }
            let d = left.min(slice);
            thread::sleep(d);
            left -= d;
        }
        self.alive()
    }
}

pub fn spawn(cfg: ListenerConfig, tx: Sender<Inbound>, generation: Arc<AtomicU64>, mine: u64) {
    let ctx = Ctx { cfg, tx, generation, mine };
    let name = format!("listener-{}", ctx.cfg.name);
    log::info!("starting listener '{}'", ctx.cfg.name);
    let _ = thread::Builder::new().name(name).spawn(move || match ctx.cfg.kind.clone() {
        ListenerKind::Process { command, restart } => run_process(&ctx, &command, restart),
        ListenerKind::Poll { command, interval_ms, emit_initial } => {
            run_poll(&ctx, &command, interval_ms, emit_initial)
        }
        ListenerKind::Socket { path } => run_socket(&ctx, &path),
    });
}

fn run_process(ctx: &Ctx, command: &str, restart: bool) {
    while ctx.alive() {
        let spawned = Command::new("sh")
            .args(["-c", command])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let mut child = match spawned {
            Ok(c) => c,
            Err(e) => {
                log::warn!("listener '{}': cannot spawn: {e}", ctx.cfg.name);
                if !ctx.sleep(Duration::from_secs(2)) {
                    return;
                }
                continue;
            }
        };
        let stdout = child.stdout.take().expect("piped stdout");
        let (ltx, lrx) = mpsc::channel::<String>();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if ltx.send(line).is_err() {
                    break;
                }
            }
        });
        loop {
            match lrx.recv_timeout(Duration::from_millis(200)) {
                Ok(line) => {
                    if !ctx.emit(&line) {
                        let _ = child.kill();
                        return;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    if !ctx.alive() {
                        let _ = child.kill();
                        let _ = child.wait();
                        return;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        let _ = child.wait();
        if !restart {
            return;
        }
        log::info!("listener '{}' exited, restarting in 2s", ctx.cfg.name);
        if !ctx.sleep(Duration::from_secs(2)) {
            return;
        }
    }
}

fn run_poll(ctx: &Ctx, command: &str, interval_ms: u64, emit_initial: bool) {
    let mut last: Option<String> = None;
    while ctx.alive() {
        match Command::new("sh").args(["-c", command]).stdin(Stdio::null()).stderr(Stdio::null()).output() {
            Ok(out) => {
                let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
                let changed = last.as_deref() != Some(text.as_str());
                if changed && (last.is_some() || emit_initial) && !ctx.emit(&text) {
                    return;
                }
                last = Some(text);
            }
            Err(e) => log::warn!("listener '{}': {e}", ctx.cfg.name),
        }
        if !ctx.sleep(Duration::from_millis(interval_ms.max(50))) {
            return;
        }
    }
}

fn run_socket(ctx: &Ctx, path: &str) {
    while ctx.alive() {
        match UnixStream::connect(path) {
            Ok(stream) => {
                let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                let mut reader = BufReader::new(stream);
                let mut buf = String::new();
                loop {
                    if !ctx.alive() {
                        return;
                    }
                    match reader.read_line(&mut buf) {
                        Ok(0) => break, // EOF → reconnect
                        Ok(_) => {
                            if buf.ends_with('\n') {
                                if !ctx.emit(&buf) {
                                    return;
                                }
                                buf.clear();
                            }
                        }
                        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                        Err(_) => break,
                    }
                }
            }
            Err(e) => log::debug!("listener '{}': cannot connect to {path}: {e}", ctx.cfg.name),
        }
        if !ctx.sleep(Duration::from_secs(2)) {
            return;
        }
    }
}
