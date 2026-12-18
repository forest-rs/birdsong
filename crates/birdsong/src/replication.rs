// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! One replicated presence stream for local, socket and WebTransport readers.

use std::collections::{BTreeMap, BTreeSet};

use ruthere::{Expiry, PresenceAddress, PresenceEntryKey, Schema, WatchScope};
use ruthere_wire::{
    WireLimits,
    v1::{WireWatchEvent, WireWatchRequest},
    watch::{ApplyOutcome, RemoteReplica},
};
use serde::{Deserialize, Serialize};

use crate::event::{Harness, MAX_FILES, Session, Signal, Workspace};
use crate::model::{Batch, Edit, Row};
use crate::{Code, Error, Result};

pub(crate) type Presence = Schema<Session, Workspace, String, Harness, (), Signal>;
pub(crate) type Scope = WatchScope<Session, Workspace>;
pub(crate) const MAX_ENTRIES: usize = 4096;

pub(crate) fn limits() -> WireLimits {
    WireLimits {
        max_snapshots_per_baseline: MAX_ENTRIES,
        // A checkout change can remove every entry and publish a full report.
        max_changes_per_batch: MAX_ENTRIES + 1 + MAX_FILES,
        max_changes_per_update: 2,
        max_facets_per_snapshot: 2,
        ..WireLimits::default()
    }
}

/// Server time stamps the entire transaction, including its baseline.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Packet {
    pub(crate) at_ms: u64,
    pub(crate) event: WireWatchEvent<Presence>,
}

type Actor = (Workspace, Session);

/// Index file membership for each actor. The replica owns all facts and
/// deadlines. One report or expiry sweep yields at most one row per actor.
#[derive(Default)]
pub(crate) struct Mirror {
    replica: RemoteReplica<Presence>,
    files: BTreeMap<Actor, BTreeSet<String>>,
}

impl Mirror {
    pub(crate) fn begin(&mut self, scope: &Scope) -> WireWatchRequest<Presence> {
        self.replica.begin_request(scope)
    }

    fn index(
        &mut self,
        address: &PresenceAddress<Session, Workspace, String>,
        removed: bool,
        dirty: &mut BTreeSet<Actor>,
    ) {
        let actor = (address.context.clone(), address.subject.clone());
        if let Some(file) = &address.resource {
            if removed {
                if let Some(files) = self.files.get_mut(&actor) {
                    files.remove(file);
                    if files.is_empty() {
                        self.files.remove(&actor);
                    }
                }
            } else {
                self.files
                    .entry(actor.clone())
                    .or_default()
                    .insert(file.clone());
            }
        }
        dirty.insert(actor);
    }

    pub(crate) fn apply(&mut self, packet: Packet) -> Result<Option<Batch>> {
        let now = packet.at_ms;
        let (outcome, changes) = self
            .replica
            .apply_event_with_changes(packet.event, &limits())
            .map_err(|_| Error::invalid("Invalid presence watch event"))?;
        let mut dirty = BTreeSet::new();
        let (baseline, position) = match outcome {
            ApplyOutcome::BaselineApplied { position, .. } => {
                self.files.clear();
                for snapshot in self.replica.snapshots() {
                    self.index(&snapshot.address, false, &mut dirty);
                }
                (true, position)
            }
            ApplyOutcome::DeltaApplied { position, .. } => {
                if changes.is_empty() {
                    return Ok(None);
                }
                for change in changes {
                    self.index(change.address(), change.is_removal(), &mut dirty);
                }
                (false, position)
            }
            ApplyOutcome::DuplicateIgnored | ApplyOutcome::StaleEventIgnored => return Ok(None),
            ApplyOutcome::ResyncRequired(_) => {
                return Err(Error::new(
                    Code::StreamClosed,
                    "Watch gap. Reconnect for a new baseline.",
                ));
            }
        };
        let mut rows = Vec::new();
        let mut removed = Vec::new();
        for actor in dirty {
            let (workspace, session) = &actor;
            let lookup = |resource| {
                self.replica.snapshot(&PresenceEntryKey::new(
                    PresenceAddress::new(session.clone(), workspace.clone(), resource),
                    session.host.clone(),
                ))
            };
            let Some(state) = lookup(None) else {
                self.files.remove(&actor);
                removed.push(actor);
                continue;
            };
            let signal = state
                .extension_facet(&())
                .ok_or_else(|| Error::invalid("Missing session signal"))?;
            let Expiry::At(deadline) = state.expiry else {
                return Err(Error::invalid("Missing session deadline"));
            };
            let mut recent_edits = Vec::new();
            for file in self.files.get(&actor).into_iter().flatten() {
                if let Some(edit) = lookup(Some(file.clone())) {
                    recent_edits.push(Edit {
                        file: file.clone(),
                        age_ms: now.saturating_sub(edit.observed_at.get()),
                    });
                }
            }
            rows.push(Row {
                workspace: actor.0,
                session: actor.1,
                phase: signal.phase,
                files_enabled: signal.files_enabled,
                age_ms: now.saturating_sub(state.observed_at.get()),
                expires_in_ms: deadline.get().saturating_sub(now),
                recent_edits,
            });
        }
        Ok(Some(Batch {
            baseline,
            sequence: position.sequence,
            at_ms: now,
            rows,
            removed,
        }))
    }
}
