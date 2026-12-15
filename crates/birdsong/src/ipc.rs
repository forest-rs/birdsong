// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! One bounded JSON request and reply per connection on a per-user socket.

use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::collector::{Collector, Receipt, Row, Status};
use crate::event::{Event, Workspace};
use crate::{Error, Result};

const SOCKET: &str = "collector.sock";
const REQUEST_MAX: u64 = 128 * 1024;
const RESPONSE_MAX: u64 = 16 * 1024 * 1024;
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

fn send(stream: &mut UnixStream, message: &impl Serialize) -> Result<()> {
    let mut bytes =
        serde_json::to_vec(message).map_err(|_| Error::invalid("Cannot encode message"))?;
    bytes.push(b'\n');
    stream.set_write_timeout(Some(TIMEOUT))?;
    stream.write_all(&bytes)?;
    Ok(())
}

fn receive<T: DeserializeOwned>(stream: &UnixStream, max: u64) -> Result<T> {
    stream.set_read_timeout(Some(TIMEOUT))?;
    let mut line = Vec::new();
    BufReader::new(stream.take(max)).read_until(b'\n', &mut line)?;
    if line.last() != Some(&b'\n') {
        return Err(Error::invalid("Incomplete or oversized message"));
    }
    serde_json::from_slice(&line)
        .map_err(|_| Error::invalid("Invalid message. Check CLI and collector versions."))
}

pub(crate) fn call(home: &Path, request: Request) -> Result<Response> {
    let mut stream = UnixStream::connect(home.join(SOCKET)).map_err(|e| {
        Error::new(
            "unavailable",
            format!(
                "Cannot reach collector ({e}). Run birdsong serve with the same BIRDSONG_HOME."
            ),
        )
    })?;
    send(&mut stream, &request)?;
    match receive(&stream, RESPONSE_MAX)? {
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
    Connection(UnixStream),
    Sample(Option<Workspace>, mpsc::Sender<Vec<Row>>),
    WatchStopped(Result<()>),
    ListenerStopped,
}

pub(crate) struct LocalWatch(SyncSender<Work>);

impl LocalWatch {
    pub(crate) fn rows(&self, scope: Option<Workspace>) -> Result<Vec<Row>> {
        let (reply, response) = mpsc::channel();
        let stopped = || Error::new("listener", "Collector stopped");
        self.0
            .send(Work::Sample(scope, reply))
            .map_err(|_| stopped())?;
        response.recv().map_err(|_| stopped())
    }
}

pub(crate) fn serve(
    home: &Path,
    mut store: Collector,
    watch: Option<impl FnOnce(LocalWatch) -> Result<()> + Send + 'static>,
) -> Result<()> {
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
            "busy",
            "Cannot lock collector directory. Is Birdsong already running?",
        )
    })?;
    let socket = home.join(SOCKET);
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
        eprintln!("Birdsong listening on {}", socket.display());
    }
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            match conn {
                Ok(stream) => {
                    if tx.send(Work::Connection(stream)).is_err() {
                        break;
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let _ = tx.send(Work::ListenerStopped);
    });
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
            Ok(Work::Connection(mut stream)) => {
                let response = receive(&stream, REQUEST_MAX)
                    .and_then(|request| handle(&mut store, request, now()))
                    .unwrap_or_else(Response::Failed);
                // A disappearing hook must not terminate the collector.
                let _ = send(&mut stream, &response);
            }
            Err(RecvTimeoutError::Timeout) => continue,
            Ok(Work::ListenerStopped) | Err(RecvTimeoutError::Disconnected) => {
                return Err(Error::new("listener", "Listener stopped"));
            }
        }
    }
}
