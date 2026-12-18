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
    addresses: Vec<SocketAddr>,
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
            addresses: crate::discovery::resolve(address)?,
            pin,
            key,
            device,
        })
    }

    pub(super) fn identity(&self) -> Identity {
        Identity::for_device(&self.key, &self.device)
    }

    async fn dial(
        &self,
        address: SocketAddr,
    ) -> Result<(Endpoint<endpoint_side::Client>, Connection)> {
        let bind = if address.is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        };
        let config = ClientConfig::builder()
            .with_bind_address(bind.parse().expect("static bind address"))
            .with_server_certificate_hashes([self.pin.clone()])
            .build();
        let endpoint = Endpoint::client(config).map_err(unavailable)?;
        endpoint
            .connect(format!("https://{}", address))
            .await
            .map(|connection| (endpoint, connection))
            .map_err(unavailable)
    }

    async fn connect(&self) -> Result<(Endpoint<endpoint_side::Client>, Connection)> {
        let mut remaining = self.addresses.iter().take(8).peekable();
        while let Some(&address) = remaining.next() {
            if remaining.peek().is_none() {
                return self.dial(address).await;
            }
            if let Ok(Ok(pair)) = timeout(Duration::from_millis(175), self.dial(address)).await {
                return Ok(pair);
            }
        }
        Err(unavailable("no addresses"))
    }

    pub(super) fn open(&self, request: Request) -> Result<Stream> {
        let runtime = Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?;
        let (endpoint, connection, send, recv) = runtime.block_on(async {
            timeout(SETUP, async {
                // Try address alternatives only before sending a request.
                let (endpoint, connection) = self.connect().await?;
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
