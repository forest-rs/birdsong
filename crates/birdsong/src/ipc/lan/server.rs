// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Network requests join the same bounded queue as local socket clients.

mod certificate;

use std::sync::Arc;
use std::sync::mpsc::SyncSender;
use std::time::Instant;

use tokio::sync::Semaphore;
use wtransport::ServerConfig;
use wtransport::endpoint::IncomingSession;

use super::super::local::{Reply, Work, dispatch};
use super::super::{REQUEST_MAX, RESPONSE_MAX, Response, protocol};
use super::{
    Builder, FRAME, Identity, KEY, Path, Runtime, SETUP, SocketAddr, bearer, disconnected,
    read_frame, timeout, write_frame,
};
use crate::{Code, Error, Result};

pub(in crate::ipc) fn start(
    socket: &Path,
    (bind, name): (SocketAddr, Option<String>),
    tx: SyncSender<Work>,
) -> Result<(Runtime, Option<crate::discovery::Advertisement>)> {
    let home = socket.parent().expect("collector socket has a parent");
    let runtime = Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let _guard = runtime.enter();
    let tls = certificate::load_or_create(home)?;
    let pin = tls.certificate_chain().as_slice()[0].hash();
    let config = ServerConfig::builder()
        .with_bind_address(bind)
        .with_identity(tls)
        .build();
    let endpoint = wtransport::Endpoint::server(config)?;
    let address = endpoint.local_addr()?;
    let token = bearer(&Identity::initialize_key(home, KEY)?);
    let announcement = name
        .as_deref()
        .map(|name| crate::discovery::Advertisement::start(name, address))
        .transpose()?;
    // Leave room for short requests even with all 32 subscriptions active.
    let slots = Arc::new(Semaphore::new(48));
    runtime.spawn(async move {
        loop {
            let incoming = endpoint.accept().await;
            let Ok(slot) = Arc::clone(&slots).try_acquire_owned() else {
                continue;
            };
            let tx = tx.clone();
            tokio::spawn(async move {
                let _slot = slot;
                let _ = serve(incoming, tx, token).await;
            });
        }
    });
    eprintln!("WebTransport {address}  BIRDSONG_PIN={pin}");
    drop(_guard);
    Ok((runtime, announcement))
}

async fn serve(incoming: IncomingSession, tx: SyncSender<Work>, token: blake3::Hash) -> Result<()> {
    let Ok(Ok((_connection, mut send, request))) = timeout(SETUP, async {
        let connection = incoming
            .await
            .map_err(disconnected)?
            .accept()
            .await
            .map_err(disconnected)?;
        let (send, mut recv) = connection.accept_bi().await.map_err(disconnected)?;
        let mut provided = [0; 32];
        recv.read_exact(&mut provided).await.map_err(disconnected)?;
        let request = if token == blake3::Hash::from_bytes(provided) {
            read_frame(&mut recv, REQUEST_MAX)
                .await
                .and_then(|bytes| protocol::decode(&bytes).map_err(Error::from))
        } else {
            Err(Error::new(
                Code::VerificationFailed,
                "Collector rejected the pairing key",
            ))
        };
        Ok::<_, Error>((connection, send, request))
    })
    .await
    else {
        return Ok(());
    };

    let deadline = Instant::now() + super::super::local::TIMEOUT;
    let Ok(reply) =
        tokio::task::spawn_blocking(move || request.and_then(|req| dispatch(req, &tx, deadline)))
            .await
    else {
        return Ok(());
    };
    let last = match reply {
        Ok(Reply::Single(response)) => response,
        Err(err) => Response::Failed(err),
        Ok(Reply::Stream(mut subscription)) => loop {
            let Ok((sub, update)) = tokio::task::spawn_blocking(move || {
                let update = subscription.packet();
                (subscription, update)
            })
            .await
            else {
                return Ok(());
            };
            subscription = sub;
            match update {
                Ok(batch) => timeout(
                    FRAME,
                    write_frame(
                        &mut send,
                        protocol::frame(Response::Update(batch)),
                        RESPONSE_MAX,
                    ),
                )
                .await
                .map_err(super::timed_out)??,
                Err(err) => break Response::Failed(err),
            }
        },
    };
    timeout(FRAME, async {
        write_frame(&mut send, protocol::reply(&last), RESPONSE_MAX).await?;
        send.finish().await.map_err(disconnected)
    })
    .await
    .map_err(super::timed_out)?
}
