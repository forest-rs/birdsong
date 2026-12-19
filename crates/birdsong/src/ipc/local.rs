// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Bounded request workers hand long-lived streams to dedicated writers.

use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender, TrySendError};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::Code;
use crate::collector::Collector;
use crate::event::Workspace;
use crate::feed::Subscription;
use crate::identity::Identity;
use crate::model::Batch;
use crate::observe::Target;
use crate::probe::LockObservation;
use crate::{Error, Result};

use super::{REQUEST_MAX, RESPONSE_MAX, Request, Response, protocol};

const SOCKET: &str = "collector.sock";
const WORKERS: usize = 16;
pub(super) const TIMEOUT: Duration = Duration::from_millis(750);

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

fn connect(home: &Path, request: Request) -> Result<UnixStream> {
    let mut stream = UnixStream::connect(home.join(SOCKET)).map_err(|e| {
        Error::new(
            Code::Unavailable,
            format!(
                "Cannot reach collector ({e}). Run birdsong serve with the same BIRDSONG_HOME."
            ),
        )
    })?;
    send(&mut stream, &protocol::frame(request))?;
    Ok(stream)
}

pub(crate) fn call(home: &Path, request: Request) -> Result<Response> {
    let mut stream = connect(home, request)?;
    let bytes = receive(&mut stream, RESPONSE_MAX, Instant::now() + TIMEOUT)?;
    match protocol::decode(&bytes)? {
        Response::Failed(err) => Err(err),
        response => Ok(response),
    }
}

pub(crate) struct Remote(BufReader<UnixStream>);

impl Remote {
    pub(crate) fn open(home: &Path, request: Request) -> Result<Self> {
        let stream = connect(home, request)?;
        // The server sends a tick after each idle second.
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        Ok(Self(BufReader::new(stream)))
    }

    pub(crate) fn next(&mut self) -> Result<Option<crate::replication::Packet>> {
        // A single read may contain many frames. Preserve the unread suffix.
        let mut line = Vec::new();
        (&mut self.0)
            .take(RESPONSE_MAX)
            .read_until(b'\n', &mut line)
            .map_err(socket_error)?;
        if line.last() != Some(&b'\n') {
            return Err(Error::new(
                Code::StreamClosed,
                "Collector stream ended. Reconnect for a new baseline.",
            ));
        }
        match protocol::decode(&line)? {
            Response::Update(batch) => Ok(batch),
            Response::Failed(e) => Err(e),
            _ => Err(Error::invalid("Expected a subscription update")),
        }
    }
}

pub(super) enum Reply {
    Single(Response),
    Stream(Subscription),
}

fn handle(store: &mut Collector, request: Request, now: u64) -> Result<Reply> {
    store.maintenance(now);
    Ok(Reply::Single(match request {
        Request::Report(event) => Response::Received(store.apply(event, now)?),
        Request::Observe(observation) => Response::Observed(store.observe(observation, now)?),
        Request::Roster(scope) => Response::Roster(store.snapshot(scope, now)),
        Request::Status => Response::Status(store.status(now)),
        Request::Watch(request) => return store.watch(request, now).map(Reply::Stream),
    }))
}

pub(super) enum Work {
    Request {
        request: Request,
        reply: mpsc::Sender<Result<Reply>>,
        deadline: Instant,
    },
    Observe(LockObservation),
    Resync(Subscription, mpsc::Sender<Result<Subscription>>),
    WatchStopped(Result<()>),
    ListenerStopped,
}

fn write_stream(mut stream: UnixStream, mut subscription: Subscription) {
    loop {
        let response = match subscription.packet() {
            Ok(batch) => Response::Update(batch),
            Err(err) => {
                let _ = send(&mut stream, &protocol::frame(Response::Failed(err)));
                break;
            }
        };
        if send(&mut stream, &protocol::frame(response)).is_err() {
            break;
        }
    }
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
    let result = request.and_then(|req| dispatch(req, tx, deadline));
    let response = match result {
        Ok(Reply::Single(response)) => response,
        Ok(Reply::Stream(subscription)) => {
            let writer = stream.try_clone()?;
            match std::thread::Builder::new().spawn(move || write_stream(writer, subscription)) {
                Ok(_) => return Ok(()),
                Err(e) => Response::Failed(e.into()),
            }
        }
        Err(err) => Response::Failed(err),
    };
    send(stream, &protocol::reply(&response))
}

pub(super) fn dispatch(
    request: Request,
    tx: &SyncSender<Work>,
    deadline: Instant,
) -> Result<Reply> {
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
        })?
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

// The combined display owns the collector lifetime. If it falls behind,
// replace its roster in place instead of stopping everyone else's collector.
pub(crate) struct LocalWatch {
    subscription: Option<Subscription>,
    sender: SyncSender<Work>,
}

impl LocalWatch {
    pub(crate) fn next(&mut self) -> Result<Option<Batch>> {
        let stopped = || Error::new(Code::Unavailable, "Collector stopped");
        let Some(stream) = self.subscription.as_mut() else {
            return Err(stopped());
        };
        match stream.next() {
            Err(err) if err.code == Code::StreamClosed => {
                let (tx, rx) = mpsc::channel();
                let old = self.subscription.take().ok_or_else(stopped)?;
                self.sender
                    .send(Work::Resync(old, tx))
                    .map_err(|_| stopped())?;
                let mut fresh = rx.recv().map_err(|_| stopped())??;
                let baseline = fresh.next()?;
                self.subscription = Some(fresh);
                Ok(baseline)
            }
            result => result,
        }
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

fn start_observer(mut targets: Vec<Target>, tx: SyncSender<Work>) -> Result<()> {
    std::thread::Builder::new().spawn(move || {
        loop {
            std::thread::sleep(Duration::from_secs(1));
            for target in &mut targets {
                let Some((sample, _)) = target.next_sample() else {
                    continue;
                };
                match tx.try_send(Work::Observe(sample)) {
                    Ok(()) => {}
                    Err(TrySendError::Full(_)) => target.retry(),
                    Err(TrySendError::Disconnected(_)) => return,
                }
            }
        }
    })?;
    Ok(())
}

pub(crate) fn serve(
    home: BoundHome,
    store: Collector,
    #[cfg(feature = "lan")] listen_addr: Option<(std::net::SocketAddr, Option<String>)>,
    mut observe: Vec<Target>,
    ready: impl FnOnce(&Path),
    watch: Option<(
        Option<Workspace>,
        impl FnOnce(LocalWatch) -> Result<()> + Send + 'static,
    )>,
) -> Result<()> {
    let (tx, rx) = mpsc::sync_channel(32);
    #[cfg(feature = "lan")]
    let _network = listen_addr
        .map(|addr| super::lan::start(&home.socket, addr, tx.clone()))
        .transpose()?;
    // Drop the feed before the network runtime joins its blocking readers.
    // Closing their channels wakes idle subscriptions on every exit path.
    let mut store = store;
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
    for target in &mut observe {
        if let Some((sample, _)) = target.next_sample() {
            store.observe(sample, now())?;
        }
    }
    if !observe.is_empty() {
        start_observer(observe, tx.clone())?;
    }
    if let Some((scope, watch)) = watch {
        let subscription = store.subscribe(scope, now())?;
        let sender = tx.clone();
        std::thread::spawn(move || {
            let result = watch(LocalWatch {
                subscription: Some(subscription),
                sender: sender.clone(),
            });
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
            Ok(Work::Observe(observation)) => {
                let at = now();
                store.maintenance(at);
                let _ = store.observe(observation, at);
            }
            Ok(Work::Resync(previous, reply)) => {
                let at = now();
                store.maintenance(at);
                // Release and replace the slot in the same collector operation.
                let _ = reply.send(store.subscribe(previous.into_scope(), at));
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
                    Err(timeout())
                } else {
                    handle(&mut store, request, now())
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

    #[test]
    fn slow_combined_display_replaces_its_roster_after_overflow() {
        let mut store = Collector::new(1000, 100);
        let sub = store.subscribe(None, 0).unwrap();
        let (sender, work) = mpsc::sync_channel(1);
        let mut display = LocalWatch {
            subscription: Some(sub),
            sender,
        };
        assert!(display.next().unwrap().unwrap().baseline);
        let raw = serde_json::json!({
            "version": 1, "session_id":"actor", "cwd":env!("CARGO_MANIFEST_DIR"), "phase":"working"
        });
        let publish = || {
            crate::event::report(
                &Identity::TEST,
                "pi".parse().unwrap(),
                raw.to_string().as_bytes(),
                false,
            )
            .unwrap()
        };
        for t in 1..=64 {
            store.apply(publish(), t).unwrap();
        }
        store.maintenance(1100);
        let thread = std::thread::spawn(move || {
            loop {
                let next = display.next().unwrap().unwrap();
                if next.baseline {
                    return next;
                }
            }
        });
        let Work::Resync(old, reply) = work.recv_timeout(Duration::from_secs(5)).unwrap() else {
            panic!("expected resync")
        };
        let _ = reply.send(store.subscribe(old.into_scope(), 1100));
        let replacement = thread.join().unwrap();
        assert!(replacement.rows.is_empty());
        assert_eq!(replacement.sequence, store.status(1100).sequence);
    }
}
