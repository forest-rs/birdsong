// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! One pinned WebTransport session per CLI request. A subscription keeps the
//! same stream open for its baseline, changes and idle ticks.

use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use serde::Serialize;
use tokio::runtime::{Builder, Runtime};
use tokio::time::timeout;
use wtransport::endpoint::endpoint_side;
use wtransport::tls::Sha256Digest;
use wtransport::{ClientConfig, Connection, Endpoint, RecvStream, SendStream};

use super::{RESPONSE_MAX, Request, Response, protocol};
use crate::identity::Identity;
use crate::model::Batch;
use crate::replication::{Mirror, Scope};
use crate::{Code, Error, Result};

#[cfg(unix)]
mod server;
#[cfg(unix)]
pub(super) use server::start;

const KEY: &str = "lan.key";
const SETUP: Duration = Duration::from_millis(1500);
const FRAME: Duration = Duration::from_secs(5);

fn unavailable(_: impl std::fmt::Display) -> Error {
    Error::new(
        Code::Unavailable,
        "Cannot connect to Birdsong. Check the endpoint and BIRDSONG_PIN.",
    )
}

fn disconnected(_: impl std::fmt::Display) -> Error {
    Error::new(
        Code::StreamClosed,
        "Network stream closed. Reconnect for a new baseline.",
    )
}

fn timed_out(_: tokio::time::error::Elapsed) -> Error {
    Error::new(Code::Timeout, "Birdsong network operation timed out")
}

// The pairing secret never crosses the network. Only a derived bearer token
// is sent, after certificate verification, to the chosen collector.
fn bearer(key: &[u8; 32]) -> blake3::Hash {
    blake3::keyed_hash(key, b"birdsong/webtransport/bearer/v1")
}

async fn write_frame(tx: &mut SendStream, message: impl Serialize, limit: u64) -> Result<()> {
    let bytes = serde_json::to_vec(&protocol::frame(message))
        .map_err(|_| Error::invalid("Cannot encode network frame"))?;
    if bytes.len() as u64 > limit {
        return Err(Error::invalid("Oversized network frame"));
    }
    let len = u32::try_from(bytes.len()).map_err(|_| Error::invalid("Oversized network frame"))?;
    tx.write_all(&len.to_be_bytes())
        .await
        .map_err(disconnected)?;
    tx.write_all(&bytes).await.map_err(disconnected)
}

async fn read_frame(rx: &mut RecvStream, limit: u64) -> Result<Vec<u8>> {
    let mut header = [0; 4];
    rx.read_exact(&mut header).await.map_err(disconnected)?;
    let len = u32::from_be_bytes(header);
    if len == 0 || u64::from(len) > limit {
        return Err(Error::invalid("Invalid network frame length"));
    }
    let mut bytes = vec![0; len as usize];
    rx.read_exact(&mut bytes).await.map_err(disconnected)?;
    Ok(bytes)
}

pub(crate) struct Peer {
    target: crate::discovery::Target,
    pin: Sha256Digest,
    key: [u8; 32],
    device: String,
}

impl Peer {
    pub(super) fn new(home: &Path, address: &str) -> Result<Self> {
        let pin = std::env::var("BIRDSONG_PIN")
            .unwrap_or_default()
            .parse()
            .map_err(|_| {
                Error::invalid("Set BIRDSONG_PIN to the collector's SHA-256 fingerprint")
            })?;
        let device = std::env::var("BIRDSONG_DEVICE").unwrap_or_default();
        if device.is_empty()
            || device.len() > 32
            || !device
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
        {
            return Err(Error::invalid(
                "Set BIRDSONG_DEVICE to a unique device label (1-32 letters, digits, '-' or '_')",
            ));
        }
        let key = Identity::read_key(home, KEY)?.ok_or_else(|| {
            Error::new(
                Code::IdentityKey,
                "Copy the collector's private lan.key to BIRDSONG_HOME",
            )
        })?;
        Ok(Self {
            target: crate::discovery::Target::parse(address)?,
            pin,
            key,
            device,
        })
    }

    pub(super) fn identity(&self) -> Identity {
        Identity::for_device(&self.key, &self.device)
    }

    async fn dial(
        pin: Sha256Digest,
        address: SocketAddr,
    ) -> Result<(Endpoint<endpoint_side::Client>, Connection)> {
        let bind = if address.is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        };
        let config = ClientConfig::builder()
            .with_bind_address(bind.parse().expect("static bind address"))
            .with_server_certificate_hashes([pin])
            .build();
        let endpoint = Endpoint::client(config).map_err(unavailable)?;
        endpoint
            .connect(format!("https://{}", address))
            .await
            .map(|connection| (endpoint, connection))
            .map_err(unavailable)
    }

    pub(super) fn open(&self, request: Request) -> Result<Stream> {
        let runtime = Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?;
        let (endpoint, connection, send, recv) = runtime.block_on(async {
            timeout(SETUP, async {
                // Try address alternatives only before sending a request.
                let (endpoint, connection) = self
                    .target
                    .connect(|addr| Self::dial(self.pin.clone(), addr))
                    .await?;
                let (mut send, recv) = connection
                    .open_bi()
                    .await
                    .map_err(unavailable)?
                    .await
                    .map_err(unavailable)?;
                send.write_all(bearer(&self.key).as_bytes())
                    .await
                    .map_err(disconnected)?;
                write_frame(&mut send, request, super::REQUEST_MAX).await?;
                Ok::<_, Error>((endpoint, connection, send, recv))
            })
            .await
            .map_err(timed_out)?
        })?;
        Ok(Stream {
            recv,
            _send: send,
            _connection: connection,
            _endpoint: endpoint,
            runtime,
        })
    }
}

pub(crate) struct Stream {
    recv: RecvStream,
    _send: SendStream,
    _connection: Connection,
    _endpoint: Endpoint<endpoint_side::Client>,
    runtime: Runtime,
}

impl Stream {
    pub(super) fn receive(&mut self) -> Result<Response> {
        let bytes = self.runtime.block_on(async {
            timeout(FRAME, read_frame(&mut self.recv, RESPONSE_MAX))
                .await
                .map_err(timed_out)?
        })?;
        match protocol::decode(&bytes)? {
            Response::Failed(error) => Err(error),
            response => Ok(response),
        }
    }
}

/// Only established reads may reconnect. A report can already have taken
/// effect when the response is lost, so one-shot requests never retry.
pub(super) struct Watch {
    peer: Peer,
    scope: Scope,
    stream: Stream,
    ready: bool,
    json: bool,
}

impl Watch {
    pub(super) fn open(peer: Peer, scope: Scope, request: Request, json: bool) -> Result<Self> {
        let stream = peer.open(request)?;
        Ok(Self {
            peer,
            scope,
            stream,
            ready: false,
            json,
        })
    }

    fn read(&mut self, mirror: &mut Mirror) -> Result<Option<Batch>> {
        match self.stream.receive()? {
            Response::Update(Some(packet)) => mirror.apply(packet),
            Response::Update(None) if self.ready => Ok(None),
            _ => Err(Error::invalid("Expected a subscription update")),
        }
    }

    fn reconnect(&mut self, mirror: &mut Mirror) -> Result<Batch> {
        let mut fresh = Mirror::default();
        self.stream = self.peer.open(Request::Watch(fresh.begin(&self.scope)))?;
        let baseline = self
            .read(&mut fresh)?
            .filter(|b| b.baseline)
            .ok_or_else(|| Error::invalid("Expected a replacement baseline"))?;
        *mirror = fresh;
        Ok(baseline)
    }

    pub(super) fn next(&mut self, mirror: &mut Mirror) -> Result<Option<Batch>> {
        let mut failure = match self.read(mirror) {
            Ok(batch) => {
                self.ready = true;
                return Ok(batch);
            }
            Err(error)
                if self.ready && matches!(error.code, Code::StreamClosed | Code::Timeout) =>
            {
                error
            }
            Err(error) => return Err(error),
        };
        if !self.json {
            eprintln!("Collector disconnected. Roster may be stale. Reconnecting…");
        }
        for delay in [100, 300, 1000, 2000, 4000] {
            std::thread::sleep(Duration::from_millis(delay));
            match self.reconnect(mirror) {
                Ok(batch) => return Ok(Some(batch)),
                Err(err)
                    if matches!(
                        err.code,
                        Code::Unavailable | Code::Timeout | Code::StreamClosed | Code::Busy
                    ) =>
                {
                    failure = err;
                }
                Err(err) => return Err(err),
            }
        }
        Err(failure)
    }
}
