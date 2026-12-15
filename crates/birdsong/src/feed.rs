// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Bounded, live-only subscriptions. The collector alone registers listeners,
//! captures baselines and enqueues complete transactions. It never waits on I/O.

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Weak};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::collector::Row;
use crate::event::{Session, Workspace};
use crate::{Code, Error, Result};

const MAX_STREAMS: usize = 32;
const QUEUE: usize = 32;
const TICK: Duration = Duration::from_secs(1);

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Batch {
    pub(crate) baseline: bool,
    pub(crate) sequence: u64,
    pub(crate) at_ms: u64,
    pub(crate) rows: Vec<Row>,
    pub(crate) removed: Vec<(Workspace, Session)>,
}

impl Batch {
    fn matches(&self, scope: &Workspace) -> bool {
        self.rows.iter().any(|r| r.workspace == *scope)
            || self.removed.iter().any(|(w, _)| w == scope)
    }
}

struct Listener {
    scope: Option<Workspace>,
    live: Weak<()>,
    updates: Option<SyncSender<Arc<Batch>>>,
}

#[derive(Default)]
pub(crate) struct Feed(Vec<Listener>);

impl Feed {
    pub(crate) fn active(&mut self) -> bool {
        self.0.retain(|listener| listener.live.strong_count() > 0);
        !self.0.is_empty()
    }

    pub(crate) fn check_capacity(&mut self) -> Result<()> {
        self.active();
        if self.0.len() >= MAX_STREAMS {
            return Err(Error::new(
                Code::Busy,
                "All subscription slots are in use. Retry shortly.",
            ));
        }
        Ok(())
    }

    pub(crate) fn register(
        &mut self,
        scope: Option<Workspace>,
        initial: Batch,
    ) -> Result<Subscription> {
        self.check_capacity()?;
        let (tx, rx) = mpsc::sync_channel(QUEUE);
        let live = Arc::new(());
        self.0.push(Listener {
            scope: scope.clone(),
            live: Arc::downgrade(&live),
            updates: Some(tx),
        });
        Ok(Subscription {
            initial: Some(initial),
            scope,
            rx,
            _live: live,
        })
    }

    pub(crate) fn publish(&mut self, batch: Batch) {
        let batch = Arc::new(batch);
        for listener in &mut self.0 {
            if let Some(tx) = &listener.updates
                && listener.scope.as_ref().is_none_or(|w| batch.matches(w))
                && tx.try_send(Arc::clone(&batch)).is_err()
            {
                // Closing this queue makes a gap explicit. Retain its slot until
                // the writer exits, even if it is still draining older frames.
                listener.updates = None;
            }
        }
    }
}

pub(crate) struct Subscription {
    initial: Option<Batch>,
    scope: Option<Workspace>,
    rx: Receiver<Arc<Batch>>,
    _live: Arc<()>,
}

impl Subscription {
    pub(crate) fn into_scope(self) -> Option<Workspace> {
        self.scope
    }

    // Tick on idle to refresh relative ages and detect closed socket peers.
    pub(crate) fn next(&mut self) -> Result<Option<Batch>> {
        if let Some(first) = self.initial.take() {
            return Ok(Some(first));
        }
        let batch = match self.rx.recv_timeout(TICK) {
            Ok(batch) => batch,
            Err(RecvTimeoutError::Timeout) => return Ok(None),
            Err(RecvTimeoutError::Disconnected) => {
                return Err(Error::new(
                    Code::StreamClosed,
                    "Subscription fell behind or the collector stopped. Reconnect for a new baseline.",
                ));
            }
        };
        let visible = |w: &Workspace| self.scope.as_ref().is_none_or(|s| s == w);
        Ok(Some(Batch {
            baseline: false,
            sequence: batch.sequence,
            at_ms: batch.at_ms,
            rows: batch
                .rows
                .iter()
                .filter(|row| visible(&row.workspace))
                .cloned()
                .collect(),
            removed: batch
                .removed
                .iter()
                .filter(|(w, _)| visible(w))
                .cloned()
                .collect(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn batch(sequence: u64) -> Batch {
        Batch {
            baseline: false,
            sequence,
            at_ms: sequence,
            rows: vec![],
            removed: vec![],
        }
    }

    #[test]
    fn slow_reader_gets_an_explicit_gap_and_does_not_hold_up_others() {
        let mut feed = Feed::default();
        let mut slow = feed.register(None, batch(0)).unwrap();
        let mut fast = feed.register(None, batch(0)).unwrap();
        fast.next().unwrap();
        for n in 1..=(QUEUE as u64 + 2) {
            feed.publish(batch(n));
            assert_eq!(fast.next().unwrap().unwrap().sequence, n);
        }
        for n in 0..=QUEUE as u64 {
            assert_eq!(slow.next().unwrap().unwrap().sequence, n);
        }
        assert_eq!(slow.next().unwrap_err().code, Code::StreamClosed);
    }

    #[test]
    fn subscription_slots_are_bounded_and_reused() {
        let mut feed = Feed::default();
        let mut streams: Vec<_> = (0..MAX_STREAMS)
            .map(|_| feed.register(None, batch(0)).unwrap())
            .collect();
        assert!(matches!(
            feed.register(None, batch(0)),
            Err(Error {
                code: Code::Busy,
                ..
            })
        ));
        assert_eq!(streams.len(), MAX_STREAMS);
        streams.pop();
        assert!(feed.register(None, batch(0)).is_ok());
    }
}
