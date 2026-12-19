// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Share collector requests and replies across local and network transports.

use crate::event::{Event, Workspace};
use crate::identity::Identity;
use crate::model::{Batch, ObserveReceipt, Receipt, RosterSnapshot, Status};
use crate::probe::LockObservation;
use crate::replication::{Mirror, Packet, Presence};
use crate::{Error, Result};
use ruthere_wire::v1::WireWatchRequest;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[cfg(feature = "lan")]
mod lan;
#[cfg(unix)]
mod local;
mod protocol;
#[cfg(unix)]
pub(crate) use local::{LocalWatch, prepare, serve};

const REQUEST_MAX: u64 = 128 * 1024;
const RESPONSE_MAX: u64 = 16 * 1024 * 1024;

#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Request {
    Report(Event),
    Observe(LockObservation),
    Roster(Option<Workspace>),
    Status,
    Watch(WireWatchRequest<Presence>),
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Response {
    Received(Receipt),
    Observed(ObserveReceipt),
    Roster(RosterSnapshot),
    Status(Status),
    Failed(Error),
    Update(Option<Packet>),
}

pub(crate) enum Client {
    #[cfg(unix)]
    Local(PathBuf),
    #[cfg(feature = "lan")]
    Lan(lan::Peer),
}

impl Client {
    pub(crate) fn new(home: PathBuf, remote: Option<String>) -> Result<Self> {
        if let Some(addr) = remote {
            #[cfg(feature = "lan")]
            return lan::Peer::new(&home, &addr).map(Self::Lan);
            #[cfg(not(feature = "lan"))]
            {
                let _ = addr;
                return Err(Error::invalid(
                    "Remote connections require a build with --features lan",
                ));
            }
        }
        #[cfg(unix)]
        return Ok(Self::Local(home));
        #[cfg(not(unix))]
        Err(Error::invalid(
            "Set BIRDSONG_REMOTE to reach a network collector",
        ))
    }

    pub(crate) fn identity(&self) -> Result<Identity> {
        match self {
            #[cfg(unix)]
            Self::Local(home) => local::identity(home),
            #[cfg(feature = "lan")]
            Self::Lan(peer) => Ok(peer.identity()),
        }
    }

    pub(crate) fn call(&self, request: Request) -> Result<Response> {
        match self {
            #[cfg(unix)]
            Self::Local(home) => local::call(home, request),
            #[cfg(feature = "lan")]
            Self::Lan(peer) => peer.open(request)?.receive(),
        }
    }

    pub(crate) fn subscribe(self, scope: Option<Workspace>, _json: bool) -> Result<Remote> {
        let mut mirror = Mirror::default();
        let scope = scope.map_or(ruthere::WatchScope::All, ruthere::WatchScope::Context);
        let request = Request::Watch(mirror.begin(&scope));
        let transport = match self {
            #[cfg(unix)]
            Self::Local(home) => Transport::Local(local::Remote::open(&home, request)?),
            #[cfg(feature = "lan")]
            Self::Lan(peer) => {
                Transport::Lan(Box::new(lan::Watch::open(peer, scope, request, _json)?))
            }
        };
        Ok(Remote { transport, mirror })
    }
}

pub(crate) struct Remote {
    transport: Transport,
    mirror: Mirror,
}

enum Transport {
    #[cfg(unix)]
    Local(local::Remote),
    #[cfg(feature = "lan")]
    Lan(Box<lan::Watch>),
}

impl Remote {
    pub(crate) fn next(&mut self) -> Result<Option<Batch>> {
        match &mut self.transport {
            #[cfg(unix)]
            Transport::Local(stream) => match stream.next()? {
                Some(packet) => self.mirror.apply(packet),
                None => Ok(None),
            },
            #[cfg(feature = "lan")]
            Transport::Lan(watch) => watch.next(&mut self.mirror),
        }
    }
}
