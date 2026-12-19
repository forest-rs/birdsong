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

use crate::event::{Facet, FacetKind, MAX_FILES, Session, Workspace};
use crate::model::{ActiveLock, Batch, Edit, Row};
use crate::probe::{LockId, LockKind, ObservationOrigin};
use crate::{Code, Error, Result};

/// Subject axis in the `ruthere` presence store.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ActorKey {
    /// A coding harness session (or subagent).
    Session(Session),
    /// A workspace contention lock observed on the local filesystem.
    Lock(LockId),
}

/// Resource axis in the `ruthere` presence store.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ResourceKey {
    /// Completed file edit observed on `PostToolUse` or `report`.
    Edit(String),
    /// Pending file edit intent observed on `PreToolUse`, cleared on completion.
    Intent(String),
}

pub(crate) type Presence = Schema<ActorKey, Workspace, ResourceKey, ObservationOrigin, (), Facet>;
pub(crate) type Scope = WatchScope<ActorKey, Workspace>;
pub(crate) const MAX_ENTRIES: usize = 4096;

pub(crate) fn limits() -> WireLimits {
    WireLimits {
        max_snapshots_per_baseline: MAX_ENTRIES,
        // A checkout change can remove every entry and publish a full report
        // with edits, intents and workspace locks.
        max_changes_per_batch: MAX_ENTRIES + 1 + 2 * MAX_FILES + LockKind::ALL.len(),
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
type LockActor = (Workspace, LockId);

/// Index file and intent membership for each actor. The replica owns all facts
/// and deadlines. One report or expiry sweep yields at most one row per actor.
#[derive(Default)]
pub(crate) struct Mirror {
    replica: RemoteReplica<Presence>,
    edits: BTreeMap<Actor, BTreeSet<String>>,
    intents: BTreeMap<Actor, BTreeSet<String>>,
}

impl Mirror {
    pub(crate) fn begin(&mut self, scope: &Scope) -> WireWatchRequest<Presence> {
        self.replica.begin_request(scope)
    }

    fn index(
        &mut self,
        address: &PresenceAddress<ActorKey, Workspace, ResourceKey>,
        removed: bool,
        dirty_actors: &mut BTreeSet<Actor>,
        dirty_locks: &mut BTreeSet<LockActor>,
    ) {
        match &address.subject {
            ActorKey::Session(session) => {
                let actor = (address.context.clone(), session.clone());
                match &address.resource {
                    Some(ResourceKey::Edit(file)) => {
                        Self::update_index(&mut self.edits, &actor, file, removed);
                    }
                    Some(ResourceKey::Intent(file)) => {
                        Self::update_index(&mut self.intents, &actor, file, removed);
                    }
                    None => {}
                }
                dirty_actors.insert(actor);
            }
            ActorKey::Lock(id) => {
                dirty_locks.insert((address.context.clone(), id.clone()));
            }
        }
    }

    fn update_index(
        map: &mut BTreeMap<Actor, BTreeSet<String>>,
        actor: &Actor,
        file: &str,
        removed: bool,
    ) {
        if removed {
            if let Some(files) = map.get_mut(actor) {
                files.remove(file);
                if files.is_empty() {
                    map.remove(actor);
                }
            }
        } else {
            map.entry(actor.clone())
                .or_default()
                .insert(file.to_owned());
        }
    }

    pub(crate) fn apply(&mut self, packet: Packet) -> Result<Option<Batch>> {
        let now = packet.at_ms;
        let (outcome, changes) = self
            .replica
            .apply_event_with_changes(packet.event, &limits())
            .map_err(|_| Error::invalid("Invalid presence watch event"))?;
        let mut dirty_actors = BTreeSet::new();
        let mut dirty_locks = BTreeSet::new();
        let (baseline, position) = match outcome {
            ApplyOutcome::BaselineApplied { position, .. } => {
                self.edits.clear();
                self.intents.clear();
                for snapshot in self.replica.snapshots() {
                    self.index(
                        &snapshot.address,
                        false,
                        &mut dirty_actors,
                        &mut dirty_locks,
                    );
                }
                (true, position)
            }
            ApplyOutcome::DeltaApplied { position, .. } => {
                if changes.is_empty() {
                    return Ok(None);
                }
                for change in changes {
                    self.index(
                        change.address(),
                        change.is_removal(),
                        &mut dirty_actors,
                        &mut dirty_locks,
                    );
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
        for actor in dirty_actors {
            let (workspace, session) = &actor;
            let lookup = |resource| {
                self.replica.snapshot(&PresenceEntryKey::new(
                    PresenceAddress::new(
                        ActorKey::Session(session.clone()),
                        workspace.clone(),
                        resource,
                    ),
                    ObservationOrigin::Hook(session.host.clone()),
                ))
            };
            let Some(state) = lookup(None) else {
                self.edits.remove(&actor);
                self.intents.remove(&actor);
                removed.push(actor);
                continue;
            };
            let Some(Facet::Session(signal)) = state.extension_facet(&FacetKind::Session) else {
                return Err(Error::invalid("Missing session signal"));
            };
            let Expiry::At(deadline) = state.expiry else {
                return Err(Error::invalid("Missing session deadline"));
            };
            let mut recent_edits = Vec::new();
            for file in self.edits.get(&actor).into_iter().flatten() {
                if let Some(edit) = lookup(Some(ResourceKey::Edit(file.clone()))) {
                    recent_edits.push(Edit {
                        file: file.clone(),
                        age_ms: now.saturating_sub(edit.observed_at.get()),
                    });
                }
            }
            let mut pending_edits = Vec::new();
            for file in self.intents.get(&actor).into_iter().flatten() {
                if let Some(intent) = lookup(Some(ResourceKey::Intent(file.clone()))) {
                    pending_edits.push(Edit {
                        file: file.clone(),
                        age_ms: now.saturating_sub(intent.observed_at.get()),
                    });
                }
            }
            rows.push(Row {
                workspace: actor.0,
                session: actor.1,
                phase: signal.phase,
                tool: signal.tool,
                last_tool: signal.last_tool.map(|last| last.recent(now)),
                files_enabled: signal.files_enabled,
                age_ms: now.saturating_sub(state.observed_at.get()),
                phase_age_ms: Some(now.saturating_sub(signal.since_ms)),
                expires_in_ms: deadline.get().saturating_sub(now),
                recent_edits,
                pending_edits,
            });
        }
        let mut locks = Vec::new();
        let mut removed_locks = Vec::new();
        for (workspace, id) in dirty_locks {
            let origin = id.kind().origin();
            let state = self.replica.snapshot(&PresenceEntryKey::new(
                PresenceAddress::new(ActorKey::Lock(id.clone()), workspace.clone(), None),
                origin.clone(),
            ));
            let Some(state) = state else {
                removed_locks.push((workspace, id));
                continue;
            };
            let Some(Facet::Lock(signal)) = state.extension_facet(&FacetKind::Lock) else {
                return Err(Error::invalid("Missing lock signal"));
            };
            let Expiry::At(deadline) = state.expiry else {
                return Err(Error::invalid("Missing lock deadline"));
            };
            locks.push(ActiveLock {
                workspace,
                id,
                origin,
                held_ms: now.saturating_sub(signal.since_ms),
                age_ms: now.saturating_sub(state.observed_at.get()),
                expires_in_ms: deadline.get().saturating_sub(now),
            });
        }
        Ok(Some(Batch {
            baseline,
            sequence: position.sequence,
            at_ms: now,
            rows,
            removed,
            locks,
            removed_locks,
        }))
    }
}
