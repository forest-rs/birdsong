// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! One bounded JSON request and reply per connection on a per-user socket.

use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::mpsc::{self, RecvTimeoutError};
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

pub(crate) fn serve(home: &Path, mut store: Collector) -> Result<()> {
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
    eprintln!("Birdsong listening on {}", socket.display());
    let start = Instant::now();
    let now = || u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    let (tx, rx) = mpsc::sync_channel(32);
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            match conn {
                Ok(stream) => {
                    if tx.send(stream).is_err() {
                        break;
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    });
    loop {
        store.maintenance(now());
        let wait = store
            .next_expiry_ms()
            .map_or(60_000, |end| end.saturating_sub(now()));
        match rx.recv_timeout(Duration::from_millis(wait)) {
            Ok(mut stream) => {
                let response = receive(&stream, REQUEST_MAX)
                    .and_then(|request| handle(&mut store, request, now()))
                    .unwrap_or_else(Response::Failed);
                // A disappearing hook must not terminate the collector.
                let _ = send(&mut stream, &response);
            }
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                return Err(Error::new("listener", "Listener stopped"));
            }
        }
    }
}
