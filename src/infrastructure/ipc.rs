//! Unix-socket IPC: one JSON request per line, one JSON response per line.
//! `subscribe` keeps the connection open and streams events.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::thread;

use anyhow::{anyhow, bail, Context, Result};

use crate::application::protocol::{Event, Inbound, Request, Response};

pub fn socket_path() -> PathBuf {
    if let Some(p) = std::env::var_os("MAC_WDW_SOCKET") {
        return PathBuf::from(p);
    }
    let user = std::env::var("USER").unwrap_or_else(|_| "user".into());
    PathBuf::from(format!("/tmp/mac-wdw-{user}.sock"))
}

// ------------------------------------------------------------------- server

pub fn serve(path: &Path, tx: Sender<Inbound>) -> Result<()> {
    if path.exists() {
        if UnixStream::connect(path).is_ok() {
            bail!("another mac-wdw daemon is already running ({})", path.display());
        }
        std::fs::remove_file(path).ok(); // stale socket
    }
    let listener = UnixListener::bind(path).with_context(|| format!("binding {}", path.display()))?;
    thread::Builder::new().name("ipc-accept".into()).spawn(move || {
        for stream in listener.incoming().flatten() {
            let tx = tx.clone();
            thread::spawn(move || {
                if let Err(e) = handle(stream, tx) {
                    log::debug!("ipc connection ended: {e:#}");
                }
            });
        }
    })?;
    Ok(())
}

fn handle(stream: UnixStream, tx: Sender<Inbound>) -> Result<()> {
    let mut writer = stream.try_clone()?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line)?;
    let req: Request = match serde_json::from_str(&line) {
        Ok(r) => r,
        Err(e) => return write_json(&mut writer, &Response::err(format!("bad request: {e}"))),
    };

    if let Request::Subscribe = req {
        let (etx, erx) = mpsc::channel::<Event>();
        tx.send(Inbound::Subscribe(etx)).map_err(|_| anyhow!("daemon is gone"))?;
        write_json(&mut writer, &Response::ok(None))?;
        for ev in erx {
            write_json(&mut writer, &ev)?; // errors when the client disconnects
        }
        return Ok(());
    }

    let (rtx, rrx) = mpsc::channel();
    tx.send(Inbound::Request { req, reply: rtx }).map_err(|_| anyhow!("daemon is gone"))?;
    let resp = rrx.recv().unwrap_or_else(|_| Response::err("daemon closed the request"));
    write_json(&mut writer, &resp)
}

fn write_json<T: serde::Serialize>(w: &mut UnixStream, v: &T) -> Result<()> {
    let mut s = serde_json::to_string(v)?;
    s.push('\n');
    w.write_all(s.as_bytes())?;
    w.flush()?;
    Ok(())
}

// ------------------------------------------------------------------- client

fn connect() -> Result<UnixStream> {
    let path = socket_path();
    UnixStream::connect(&path)
        .with_context(|| format!("cannot reach the daemon at {} — is `mac-wdw daemon` running?", path.display()))
}

pub fn send(req: &Request) -> Result<Response> {
    let mut s = connect()?;
    write_json(&mut s, req)?;
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line)?;
    serde_json::from_str(&line).context("invalid response from daemon")
}

/// Subscribes and calls `on_event` for each event until the daemon disconnects
/// or `on_event` returns `false`.
pub fn subscribe(mut on_event: impl FnMut(Event) -> bool) -> Result<()> {
    let mut s = connect()?;
    write_json(&mut s, &Request::Subscribe)?;
    let mut reader = BufReader::new(s);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let first: Response = serde_json::from_str(&line)?;
    if !first.ok {
        bail!(first.error.unwrap_or_default());
    }
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        if let Ok(ev) = serde_json::from_str::<Event>(&line) {
            if !on_event(ev) {
                return Ok(());
            }
        }
    }
}
