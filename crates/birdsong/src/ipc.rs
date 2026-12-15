// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! One bounded JSON request and reply per connection on a per-user socket.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender, TrySendError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::Code;
use crate::collector::{Collector, Receipt, Row, Status};
use crate::event::{Event, Workspace};
use crate::identity::Identity;
use crate::{Error, Result};

mod protocol;

const SOCKET: &str = "collector.sock";
const REQUEST_MAX: u64 = 128 * 1024;
const RESPONSE_MAX: u64 = 16 * 1024 * 1024;
const WORKERS: usize = 16;
const TIMEOUT: Duration = Duration::from_millis(750);

#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Request {
    Report(Event),
    Roster(Option<Workspace>),
    Status,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Response {
    Received(Receipt),
    Roster(Vec<Row>),
    Status(Status),
    Failed(Error),
}

fn timeout() -> Error {
    Error::new(
        Code::Timeout,
        "Collector request timed out. Check birdsong status and retry.",
    )
}

fn remaining(deadline: Instant) -> Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(timeout)
}

fn socket_error(err: io::Error) -> Error {
    match err.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => timeout(),
        _ => err.into(),
    }
}

// Socket timeouts apply to a single system call. Keep a deadline across
// short reads and writes so a slow peer cannot hold a worker indefinitely.
fn send(stream: &mut UnixStream, message: &impl Serialize) -> Result<()> {
    let mut bytes =
        serde_json::to_vec(message).map_err(|_| Error::invalid("Cannot encode message"))?;
    bytes.push(b'\n');
    let deadline = Instant::now() + TIMEOUT;
    let mut rest = bytes.as_slice();
    while !rest.is_empty() {
        stream.set_write_timeout(Some(remaining(deadline)?))?;
        let n = stream.write(rest).map_err(socket_error)?;
        if n == 0 {
            return Err(Error::new(Code::Io, "Collector connection closed"));
        }
        rest = &rest[n..];
    }
    Ok(())
}

fn receive(stream: &mut UnixStream, max: u64, deadline: Instant) -> Result<Vec<u8>> {
    let mut line = Vec::new();
    let mut chunk = [0; 8192];
    while (line.len() as u64) < max {
        stream.set_read_timeout(Some(remaining(deadline)?))?;
        let n = stream.read(&mut chunk).map_err(socket_error)?;
        if n == 0 {
            break;
        }
        let part = &chunk[..n];
        let end = part.iter().position(|&b| b == b'\n');
        let len = end.unwrap_or(n);
        if (line.len() + len) as u64 >= max {
            break;
        }
        line.extend_from_slice(&part[..len]);
        if end.is_some() {
            return Ok(line);
        }
    }
    Err(Error::invalid("Incomplete or oversized message"))
}

pub(crate) fn identity(home: &Path) -> Result<Identity> {
    if let Some(id) = Identity::read(home)? {
        return Ok(id);
    }
    // Preserve the offline and old-collector diagnostics when no key exists.
    call(home, Request::Status)?;
    Identity::read(home)?.ok_or_else(|| {
        Error::new(
            Code::IdentityKey,
            "Missing identity.key. Restart the collector to initialize a new identity.",
        )
    })
}

pub(crate) fn call(home: &Path, request: Request) -> Result<Response> {
    let mut stream = UnixStream::connect(home.join(SOCKET)).map_err(|e| {
        Error::new(
            Code::Unavailable,
            format!(
                "Cannot reach collector ({e}). Run birdsong serve with the same BIRDSONG_HOME."
            ),
        )
    })?;
    send(&mut stream, &protocol::frame(request))?;
    let bytes = receive(&mut stream, RESPONSE_MAX, Instant::now() + TIMEOUT)?;
    match protocol::decode(&bytes)? {
        Response::Failed(err) => Err(err),
        response => Ok(response),
    }
}

fn handle(store: &mut Collector, request: Request, now: u64) -> Result<Response> {
    store.maintenance(now);
    Ok(match request {
        Request::Report(event) => Response::Received(store.apply(event, now)?),
        Request::Roster(scope) => Response::Roster(store.rows(scope, now)),
        Request::Status => Response::Status(store.status(now)),
    })
}

// The collector is the only writer. A local watch requests one sample at a
// time, then renders and sleeps on its own thread outside the request loop.
enum Work {
    Request {
        request: Request,
        reply: mpsc::Sender<Response>,
        deadline: Instant,
    },
    Sample(Option<Workspace>, mpsc::Sender<Vec<Row>>),
    WatchStopped(Result<()>),
    ListenerStopped,
}

fn respond(stream: &mut UnixStream, tx: &SyncSender<Work>) -> Result<()> {
    let deadline = Instant::now() + TIMEOUT;
    let request = receive(stream, REQUEST_MAX, deadline).map(|bytes| protocol::decode(&bytes));
    let request = match request {
        // Only the upgrade diagnostic uses the legacy reply shape. Never
        // apply an unversioned request even if the payload still looks valid.
        Ok(Err(protocol::DecodeError::Legacy)) => {
            return send(
                stream,
                &Response::Failed(protocol::DecodeError::Legacy.into()),
            );
        }
        Ok(result) => result.map_err(Error::from),
        Err(err) => Err(err),
    };
    let response = request
        .and_then(|req| dispatch(req, tx, deadline))
        .unwrap_or_else(Response::Failed);
    send(stream, &protocol::frame(response))
}

fn dispatch(request: Request, tx: &SyncSender<Work>, deadline: Instant) -> Result<Response> {
    let (reply, response) = mpsc::channel();
    tx.try_send(Work::Request {
        request,
        reply,
        deadline,
    })
    .map_err(|e| match e {
        TrySendError::Full(_) => Error::new(Code::Busy, "Collector queue full. Retry shortly."),
        TrySendError::Disconnected(_) => Error::new(Code::Unavailable, "Collector stopped"),
    })?;
    response
        .recv_timeout(remaining(deadline)?)
        .map_err(|e| match e {
            RecvTimeoutError::Timeout => timeout(),
            RecvTimeoutError::Disconnected => Error::new(Code::Unavailable, "Collector stopped"),
        })
}

// Each worker owns at most one connection. Only parsed requests reach the
// collector. Idle clients and slow readers never block its clock or render loop.
fn listen(listener: UnixListener, tx: SyncSender<Work>) -> Result<()> {
    let listener = Arc::new(listener);
    for _ in 0..WORKERS {
        let listener = Arc::clone(&listener);
        let tx = tx.clone();
        std::thread::Builder::new().spawn(move || {
            loop {
                let mut stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                };
                let _ = respond(&mut stream, &tx);
            }
            let _ = tx.send(Work::ListenerStopped);
        })?;
    }
    Ok(())
}

pub(crate) struct LocalWatch(SyncSender<Work>);

impl LocalWatch {
    pub(crate) fn rows(&self, scope: Option<Workspace>) -> Result<Vec<Row>> {
        let (reply, response) = mpsc::channel();
        let stopped = || Error::new(Code::Unavailable, "Collector stopped");
        self.0
            .send(Work::Sample(scope, reply))
            .map_err(|_| stopped())?;
        response.recv().map_err(|_| stopped())
    }
}

pub(crate) struct BoundHome {
    _lock: File,
    pub(crate) identity: Identity,
    socket: PathBuf,
}

pub(crate) fn prepare(home: &Path) -> Result<BoundHome> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(home)?;
    let dir = home.symlink_metadata()?;
    if !dir.is_dir() || dir.permissions().mode() & 0o077 != 0 {
        return Err(Error::invalid(
            "Choose a private BIRDSONG_HOME directory (mode 0700)",
        ));
    }
    // Keep the lock for the listener's entire lifetime, including stale socket recovery.
    let lock = File::options()
        .create(true)
        .append(true)
        .open(home.join("collector.lock"))?;
    lock.try_lock().map_err(|_| {
        Error::new(
            Code::Busy,
            "Cannot lock collector directory. Is Birdsong already running?",
        )
    })?;
    let socket = home.join(SOCKET);
    Ok(BoundHome {
        _lock: lock,
        identity: Identity::initialize(home)?,
        socket,
    })
}

pub(crate) fn serve(
    home: BoundHome,
    mut store: Collector,
    ready: impl FnOnce(&Path),
    watch: Option<impl FnOnce(LocalWatch) -> Result<()> + Send + 'static>,
) -> Result<()> {
    let socket = home.socket;
    if let Ok(meta) = socket.symlink_metadata() {
        if !meta.file_type().is_socket() {
            return Err(Error::invalid(
                "Collector path is occupied by a non-socket file",
            ));
        }
        fs::remove_file(&socket)?;
    }
    let listener = UnixListener::bind(&socket)?;
    let bound = socket.symlink_metadata()?;

    let start = Instant::now();
    let now = || u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    let (tx, rx) = mpsc::sync_channel(32);
    if let Some(watch) = watch {
        let sender = tx.clone();
        std::thread::spawn(move || {
            let result = watch(LocalWatch(sender.clone()));
            let _ = sender.send(Work::WatchStopped(result));
        });
    } else {
        ready(&socket);
    }
    listen(listener, tx)?;
    loop {
        store.maintenance(now());
        let wait = store
            .next_expiry_ms()
            .map_or(60_000, |end| end.saturating_sub(now()));
        match rx.recv_timeout(Duration::from_millis(wait)) {
            Ok(Work::Sample(scope, reply)) => {
                let at = now();
                store.maintenance(at);
                let _ = reply.send(store.rows(scope, at));
            }
            Ok(Work::WatchStopped(result)) => {
                // Only unlink our own socket, while still holding the collector lock.
                if socket
                    .symlink_metadata()
                    .is_ok_and(|m| m.dev() == bound.dev() && m.ino() == bound.ino())
                {
                    fs::remove_file(&socket)?;
                }
                return result;
            }
            Ok(Work::Request {
                request,
                reply,
                deadline,
            }) => {
                let response = if Instant::now() >= deadline {
                    Response::Failed(timeout())
                } else {
                    handle(&mut store, request, now()).unwrap_or_else(Response::Failed)
                };
                let _ = reply.send(response);
            }
            Err(RecvTimeoutError::Timeout) => continue,
            Ok(Work::ListenerStopped) | Err(RecvTimeoutError::Disconnected) => {
                return Err(Error::new(Code::Listener, "Listener stopped"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeouts_have_a_stable_code() {
        for kind in [io::ErrorKind::WouldBlock, io::ErrorKind::TimedOut] {
            assert_eq!(socket_error(io::Error::from(kind)).code, Code::Timeout);
        }
        assert_eq!(remaining(Instant::now()).unwrap_err().code, Code::Timeout);
    }
}
