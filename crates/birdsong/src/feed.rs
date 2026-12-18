// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Bounded subscriptions. Only the collector captures baselines, publishes
//! complete transactions and trims history. Network I/O runs elsewhere.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Weak};
use std::time::Duration;

use crate::event::Workspace;
use crate::model::Batch;
use crate::replication::{Mirror, Packet, Presence};
use crate::{Code, Error, Result};
use ruthere::{Visibility, WatchScope, by_visibility_label};
use ruthere_wire::{
    v1::{WireWatchEvent, WireWatchRequest, WireWatchScope},
    watch::WatchHost,
};

const MAX_STREAMS: usize = 32;
const QUEUE: usize = 32;
const TICK: Duration = Duration::from_secs(1);

// Both transports admit only members of the same trusted collector. Session
// facts are private to that audience. The client selects only the workspace.
fn member(label: &Visibility<()>) -> bool {
    matches!(label, Visibility::Private)
}

struct Listener {
    delivered: u64,
    scope: Option<Workspace>,
    live: Weak<()>,
    updates: Option<SyncSender<Arc<Packet>>>,
}

#[derive(Default)]
pub(crate) struct Feed(Vec<Listener>);

impl Feed {
    fn prune(&mut self) {
        self.0.retain(|listener| listener.live.strong_count() > 0);
    }

    pub(crate) fn register(
        &mut self,
        host: &WatchHost<Presence>,
        request: WireWatchRequest<Presence>,
        now: u64,
    ) -> Result<Subscription> {
        self.prune();
        if self.0.len() >= MAX_STREAMS {
            return Err(Error::new(
                Code::Busy,
                "All subscription slots are in use. Retry shortly.",
            ));
        }
        // One fresh subscription per connection. No cursor survives a disconnect.
        let scope = match &request {
            WireWatchRequest::Subscribe {
                generation: 1,
                scope: WireWatchScope::All,
            } => None,
            WireWatchRequest::Subscribe {
                generation: 1,
                scope: WireWatchScope::Context(w),
            } => Some(w.clone()),
            _ => return Err(Error::invalid("Expected a fresh workspace subscription")),
        };
        let event = host
            .handle_request(&request, &(), &by_visibility_label(member))
            .map_err(|_| Error::invalid("Cannot build watch baseline"))?;
        let (tx, rx) = mpsc::sync_channel(QUEUE);
        let live = Arc::new(());
        self.0.push(Listener {
            delivered: host.server().last_sequence(),
            scope: scope.clone(),
            live: Arc::downgrade(&live),
            updates: Some(tx),
        });
        Ok(Subscription {
            initial: Some(Packet { event, at_ms: now }),
            scope,
            rx,
            _live: live,
            mirror: None,
        })
    }

    pub(crate) fn publish(&mut self, host: &WatchHost<Presence>, before: u64, now: u64) {
        self.prune();
        if self.0.is_empty() {
            return;
        }
        // Only a touched workspace can have a visible change. Unrelated
        // reports must never consume a scoped reader's queue.
        let store = host.server().store();
        let touched: BTreeSet<_> = store
            .iter_changes_since(before)
            .expect("history is trimmed only after fan-out")
            .map(|change| &change.address().context)
            .collect();
        let tail = store.last_sequence();
        let mut batches = BTreeMap::new();
        for listener in &mut self.0 {
            let Some(tx) = &listener.updates else {
                continue;
            };
            if listener
                .scope
                .as_ref()
                .is_some_and(|w| !touched.contains(w))
            {
                continue;
            }
            let delivered = listener.delivered;
            let packet = batches
                .entry((&listener.scope, delivered))
                .or_insert_with(|| {
                    let scope = listener
                        .scope
                        .clone()
                        .map_or(WatchScope::All, WatchScope::Context);
                    let mut from = host.position_for(&(), &scope);
                    from.sequence = before;
                    let mut event = host
                        .poll(1, &scope, &(), &by_visibility_label(member), from)
                        .ok()?;
                    let WireWatchEvent::Delta(delta) = &mut event else {
                        return None;
                    };
                    // Deliver one atomic transaction. Scopes skipped since the
                    // last delivery provably had no changes for this listener.
                    if delta.to.sequence != tail {
                        return None;
                    }
                    delta.from.sequence = delivered;
                    Some(Arc::new(Packet { event, at_ms: now }))
                });
            if packet
                .as_ref()
                .is_some_and(|p| tx.try_send(Arc::clone(p)).is_ok())
            {
                listener.delivered = tail;
            } else {
                listener.updates = None;
            }
        }
    }
}

pub(crate) struct Subscription {
    initial: Option<Packet>,
    scope: Option<Workspace>,
    rx: Receiver<Arc<Packet>>,
    _live: Arc<()>,
    mirror: Option<Box<Mirror>>,
}

impl Subscription {
    pub(crate) fn into_scope(self) -> Option<Workspace> {
        self.scope
    }

    pub(crate) fn attach(&mut self, mirror: Mirror) {
        self.mirror = Some(Box::new(mirror));
    }

    // The in-process display follows the same replication rules without a codec.
    pub(crate) fn next(&mut self) -> Result<Option<Batch>> {
        let Some(packet) = self.packet()? else {
            return Ok(None);
        };
        self.mirror
            .as_mut()
            .expect("local display has a mirror")
            .apply(packet)
    }

    pub(crate) fn packet(&mut self) -> Result<Option<Packet>> {
        if let Some(first) = self.initial.take() {
            return Ok(Some(first));
        }
        match self.rx.recv_timeout(TICK) {
            Ok(packet) => Ok(Some(Arc::unwrap_or_clone(packet))),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(Error::new(
                Code::StreamClosed,
                "Subscription fell behind or the collector stopped. Reconnect for a new baseline.",
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collector::Collector;
    use crate::identity::Identity;

    #[test]
    fn slow_reader_gets_an_explicit_gap_and_does_not_hold_up_others() {
        let mut collector = Collector::new(1000, 100);
        let mut slow = collector.subscribe(None, 0).unwrap();
        let mut fast = collector.subscribe(None, 0).unwrap();
        fast.next().unwrap();
        let raw = serde_json::json!({"version":1,"session_id":"a","cwd":env!("CARGO_MANIFEST_DIR"),"phase":"working"}).to_string();
        for n in 1..=(QUEUE as u64 + 2) {
            let event = crate::event::report(
                &Identity::TEST,
                "pi".parse().unwrap(),
                raw.as_bytes(),
                false,
            )
            .unwrap();
            collector.apply(event, n).unwrap();
            assert_eq!(fast.next().unwrap().unwrap().sequence, n);
        }
        for n in 0..=QUEUE as u64 {
            assert_eq!(slow.next().unwrap().unwrap().sequence, n);
        }
        assert_eq!(slow.next().unwrap_err().code, Code::StreamClosed);
    }

    #[test]
    fn subscription_slots_are_bounded_and_reused() {
        let mut collector = Collector::new(1000, 100);
        let mut streams: Vec<_> = (0..MAX_STREAMS)
            .map(|_| collector.subscribe(None, 0).unwrap())
            .collect();
        assert!(matches!(
            collector.subscribe(None, 0),
            Err(Error {
                code: Code::Busy,
                ..
            })
        ));
        assert_eq!(streams.len(), MAX_STREAMS);
        streams.pop();
        assert!(collector.subscribe(None, 0).is_ok());
    }
}
