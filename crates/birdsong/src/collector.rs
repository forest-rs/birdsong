// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Single owner of presence, leases and the server clock.

use std::collections::{BTreeMap, BTreeSet};

use ruthere::{
    Activity, EntryView, Expiry, PresenceAddress, PresenceEntryKey, PresenceUpdate, RefreshPolicy,
    Timestamp, Visibility, WatchScope,
};

use crate::Code;
use crate::event::{
    Completion, Event, Facet, FacetKind, LockSignal, MAX_FILES, Phase, Signal, Workspace,
    valid_file,
};
use crate::feed::{Feed, Subscription};
use crate::model::{ActiveLock, Edit, ObserveReceipt, Receipt, RosterSnapshot, Row, Status};
use crate::probe::{LockId, LockKind, LockObservation, ObservationOrigin, Reading};
use crate::replication::{ActorKey, MAX_ENTRIES, Presence, ResourceKey, limits};
use crate::{Error, Result};
use ruthere_wire::{ClockDomain, v1::WireWatchRequest, watch::WatchHost};

pub(crate) const DEFAULT_APPROVAL_SECS: u64 = 3600;
const DEFAULT_INTENT_MS: u64 = 15_000;
/// Lock observations expire independently of session activity.
pub(crate) const LOCK_LEASE_MS: u64 = 15_000;

fn valid_id(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|c| c.is_ascii_hexdigit())
}

fn valid_workspace(workspace: &Workspace) -> bool {
    valid_id(&workspace.id)
        && workspace.repo_id.as_ref().is_none_or(|id| valid_id(id))
        && !workspace.name.is_empty()
        && workspace.name.len() <= 400
        && !workspace.name.chars().any(char::is_control)
}

fn valid_locks(locks: &[Reading]) -> bool {
    locks.len() <= LockKind::ALL.len()
        && !locks.iter().enumerate().any(|(i, lock)| {
            lock.id.target_id().is_some_and(|id| !valid_id(id))
                || locks[..i]
                    .iter()
                    .any(|prior| prior.id.kind() == lock.id.kind())
        })
}

fn valid_file_list(files: &[String]) -> bool {
    files.len() <= MAX_FILES
        // Direct transport callers can bypass the CLI's deduplication.
        // The list is bounded by MAX_FILES, so check it without allocating.
        && !files
            .iter()
            .enumerate()
            .any(|(i, file)| !valid_file(file) || files[..i].contains(file))
}

fn lock_key(
    workspace: &Workspace,
    id: &LockId,
) -> PresenceEntryKey<ActorKey, Workspace, ResourceKey, ObservationOrigin> {
    PresenceEntryKey::new(
        PresenceAddress::new(ActorKey::Lock(id.clone()), workspace.clone(), None),
        id.kind().origin(),
    )
}

pub(crate) struct Collector {
    host: WatchHost<Presence>,
    feed: Feed,
    lease_ms: u64,
    approval_lease_ms: u64,
    edit_window_ms: u64,
    intent_window_ms: u64,
}

impl Collector {
    #[cfg(test)]
    pub(crate) fn new(lease_ms: u64, edit_window_ms: u64) -> Self {
        Self::with_epoch(lease_ms, edit_window_ms, 1)
    }

    pub(crate) fn with_epoch(lease_ms: u64, edit_window_ms: u64, epoch: u64) -> Self {
        let edit_window_ms = edit_window_ms.min(lease_ms);
        Self {
            host: WatchHost::new(epoch, ClockDomain::MonotonicMillis)
                .with_refresh_policy(RefreshPolicy::Record)
                .with_limits(limits()),
            feed: Feed::default(),
            lease_ms,
            approval_lease_ms: lease_ms.max(DEFAULT_APPROVAL_SECS * 1000),
            edit_window_ms,
            intent_window_ms: DEFAULT_INTENT_MS.min(edit_window_ms),
        }
    }

    pub(crate) fn with_approval_lease(mut self, ms: u64) -> Self {
        self.approval_lease_ms = ms.max(self.lease_ms);
        self
    }

    pub(crate) fn maintenance(&mut self, now: u64) {
        if self.host.expire(Timestamp::new(now)) > 0 {
            self.flush(now);
        }
    }

    pub(crate) fn subscribe(&mut self, scope: Option<Workspace>, now: u64) -> Result<Subscription> {
        let scope = scope.map_or(WatchScope::All, WatchScope::Context);
        let mut mirror = crate::replication::Mirror::default();
        let request = mirror.begin(&scope);
        let mut subscription = self.watch(request, now)?;
        subscription.attach(mirror);
        Ok(subscription)
    }

    pub(crate) fn watch(
        &mut self,
        request: WireWatchRequest<Presence>,
        now: u64,
    ) -> Result<Subscription> {
        self.feed.register(&self.host, request, now)
    }

    fn flush(&mut self, now: u64) {
        self.feed.publish(&self.host, now);
        self.host.discard_changes();
    }

    pub(crate) fn next_expiry_ms(&self) -> Option<u64> {
        self.host.next_expiry().map(Timestamp::get)
    }

    pub(crate) fn status(&self, now: u64) -> Status {
        let stats = self.host.stats();
        let mut sessions = BTreeSet::new();
        let mut locks = 0_usize;
        for entry in self
            .host
            .server()
            .store()
            .entries_in_scope(&WatchScope::All)
        {
            if entry.address().resource.is_some() {
                continue;
            }
            match &entry.address().subject {
                ActorKey::Session(session) => {
                    sessions.insert(session);
                }
                ActorKey::Lock(_) => {
                    locks += 1;
                }
            }
        }
        Status {
            uptime_ms: now,
            lease_ms: self.lease_ms,
            approval_lease_ms: Some(self.approval_lease_ms),
            edit_window_ms: self.edit_window_ms,
            sequence: stats.last_sequence,
            sessions: sessions.len(),
            locks,
            entries: stats.active_entries,
            recorded: stats.recorded_publishes,
            refreshed: stats.refreshed_publishes,
            expired: stats.expired_entries,
            retracted: stats.retracted_entries,
        }
    }

    fn lock_delta(&self, workspace: &Workspace, locks: &[Reading]) -> (usize, usize) {
        let store = self.host.server().store();
        let mut added = 0;
        let mut removed = 0;
        for Reading { id, held } in locks {
            let exists = store.entry(&lock_key(workspace, id)).is_some();
            let active = *held;
            if active && !exists {
                added += 1;
            } else if !active && exists {
                removed += 1;
            }
        }
        (added, removed)
    }

    fn apply_locks(&mut self, workspace: &Workspace, locks: &[Reading], now: u64) -> bool {
        let mut changed = false;
        for Reading { id, held } in locks {
            let key = lock_key(workspace, id);
            if *held {
                let since_ms = self
                    .host
                    .server()
                    .store()
                    .entry(&key)
                    .and_then(|entry| match entry.extension_facet(&FacetKind::Lock) {
                        Some(Facet::Lock(prev)) => Some(prev.since_ms),
                        _ => None,
                    })
                    .unwrap_or(now);
                let update = PresenceUpdate::<Presence>::new(
                    key.address,
                    key.origin,
                    Visibility::Private,
                    Timestamp::new(now),
                    Expiry::At(Timestamp::new(now.saturating_add(LOCK_LEASE_MS))),
                )
                .set_activity(Activity::Acting)
                .set_extension(Facet::Lock(LockSignal { since_ms }));
                self.host.receive(update);
                changed = true;
            } else if self.host.server().store().entry(&key).is_some() {
                self.host.retract(&key);
                changed = true;
            }
        }
        changed
    }

    /// Record an independent filesystem lock observation for one workspace.
    pub(crate) fn observe(
        &mut self,
        observation: LockObservation,
        now: u64,
    ) -> Result<ObserveReceipt> {
        let LockObservation { workspace, locks } = observation;
        if !valid_workspace(&workspace) || !valid_locks(&locks) {
            return Err(Error::invalid("Invalid lock observation metadata"));
        }
        let (added, removed) = self.lock_delta(&workspace, &locks);
        if self.host.server().len() + added > MAX_ENTRIES + removed {
            return Err(Error::new(
                Code::Capacity,
                "Presence capacity reached. Wait for leases to expire.",
            ));
        }
        if self.apply_locks(&workspace, &locks, now) {
            self.flush(now);
        }
        Ok(ObserveReceipt {
            workspace,
            locks: locks
                .iter()
                .filter(|r| r.held)
                .map(|r| r.id.kind())
                .collect(),
            checked: locks.iter().map(|r| r.id.kind()).collect(),
            sequence: self.host.server().last_sequence(),
        })
    }

    pub(crate) fn apply(&mut self, event: Event, now: u64) -> Result<Receipt> {
        let Event {
            tool,
            session,
            workspace,
            phase,
            files_enabled,
            edits,
            intents,
            locks,
        } = event;
        if !valid_id(&session.id)
            || !valid_workspace(&workspace)
            || session.agent.as_ref().is_some_and(|id| !valid_id(id))
            || (phase == Phase::Ended && (!edits.is_empty() || !intents.is_empty()))
            || (!files_enabled && (!edits.is_empty() || !intents.is_empty()))
            || !valid_file_list(&edits)
            || !valid_file_list(&intents)
            || locks.as_deref().is_some_and(|list| !valid_locks(list))
        {
            return Err(Error::invalid("Invalid presence metadata"));
        }

        let (locks_added, locks_removed) = locks
            .as_deref()
            .map_or((0, 0), |list| self.lock_delta(&workspace, list));
        let actor = ActorKey::Session(session.clone());
        let origin = ObservationOrigin::Hook(session.host.clone());
        let scope = WatchScope::Subject(actor.clone());

        // A post-tool hook resumes work. Keep that observation through Stop,
        // without attributing it to a new prompt, checkout or active tool.
        let mut last_tool = if phase == Phase::Working {
            tool.map(|tool| Completion { tool, at_ms: now })
        } else {
            None
        };
        let mut stale_intents = Vec::new();
        let (removed, since_ms) = if phase == Phase::Ended && session.agent.is_none() {
            let matching = self
                .host
                .server()
                .store()
                .entries_in_scope(&WatchScope::All)
                .filter(|entry| {
                    matches!(
                        &entry.address().subject,
                        ActorKey::Session(s) if s.host == session.host && s.id == session.id
                    )
                })
                .count();
            if self.host.server().len() + locks_added > MAX_ENTRIES + matching + locks_removed {
                return Err(Error::new(
                    Code::Capacity,
                    "Presence capacity reached. Wait for leases to expire.",
                ));
            }
            // A parent and its children may have moved to different checkouts.
            let retracted = self.host.retract_where(|key| {
                matches!(
                    &key.address.subject,
                    ActorKey::Session(s) if s.host == session.host && s.id == session.id
                )
            });
            (retracted, now)
        } else if phase == Phase::Ended {
            let matching = self.host.server().len_in_scope(&scope);
            if self.host.server().len() + locks_added > MAX_ENTRIES + matching + locks_removed {
                return Err(Error::new(
                    Code::Capacity,
                    "Presence capacity reached. Wait for leases to expire.",
                ));
            }
            (self.host.retract_scope(&scope), now)
        } else {
            // One workspace per actor. Count entries that will survive before
            // mutating anything, including when switching off file sharing.
            let mut replace = false;
            let mut retained_edits = 0;
            let mut prev_since = None;
            for entry in self.host.server().store().entries_in_scope(&scope) {
                let address = entry.address();
                if address.context != workspace {
                    replace = true;
                    break;
                }
                // Hiding files clears resources but does not restart the current phase.
                if !files_enabled && address.resource.is_some() {
                    replace = true;
                    continue;
                }
                match &address.resource {
                    None => {
                        if let Some(Facet::Session(prev)) =
                            entry.extension_facet(&FacetKind::Session)
                        {
                            if prev.phase == phase {
                                prev_since = Some(prev.since_ms);
                            }
                            if phase == Phase::Idle {
                                last_tool = prev.last_tool;
                            }
                        }
                    }
                    Some(ResourceKey::Edit(file)) => {
                        if !edits.contains(file) {
                            retained_edits += 1;
                        }
                    }
                    Some(ResourceKey::Intent(file)) => {
                        if !intents.contains(file) {
                            stale_intents.push(file.clone());
                        }
                    }
                }
            }
            let others = self.host.server().len() - self.host.server().len_in_scope(&scope);
            let retained = if replace { 0 } else { retained_edits };
            if others + 1 + retained + edits.len() + intents.len() + locks_added
                > MAX_ENTRIES + locks_removed
            {
                return Err(Error::new(
                    Code::Capacity,
                    "Presence capacity reached. Wait for leases to expire.",
                ));
            }
            let removed = if replace {
                self.host.retract_scope(&scope)
            } else {
                let mut count = 0;
                for file in &stale_intents {
                    let key = PresenceEntryKey::new(
                        PresenceAddress::new(
                            actor.clone(),
                            workspace.clone(),
                            Some(ResourceKey::Intent(file.clone())),
                        ),
                        origin.clone(),
                    );
                    if self.host.retract(&key).is_some() {
                        count += 1;
                    }
                }
                count
            };
            (removed, prev_since.unwrap_or(now))
        };

        if phase != Phase::Ended {
            let update = |resource, duration| {
                PresenceUpdate::<Presence>::new(
                    PresenceAddress::new(actor.clone(), workspace.clone(), resource),
                    origin.clone(),
                    Visibility::Private,
                    Timestamp::new(now),
                    Expiry::At(Timestamp::new(now.saturating_add(duration))),
                )
            };
            let activity = match phase {
                Phase::Reading => Activity::Observing,
                Phase::Editing => Activity::Editing,
                Phase::Working | Phase::RunningTool => Activity::Acting,
                _ => Activity::Idle,
            };
            let lease = if phase == Phase::PermissionRequested {
                self.approval_lease_ms
            } else {
                self.lease_ms
            };
            self.host
                .receive(
                    update(None, lease)
                        .set_activity(activity)
                        .set_extension(Facet::Session(Signal {
                            tool: if phase == Phase::Working { None } else { tool },
                            last_tool,
                            phase,
                            files_enabled,
                            since_ms,
                        })),
                );
            for file in &edits {
                self.host.receive(
                    update(Some(ResourceKey::Edit(file.clone())), self.edit_window_ms)
                        .set_activity(Activity::Editing),
                );
            }
            for file in &intents {
                self.host.receive(
                    update(
                        Some(ResourceKey::Intent(file.clone())),
                        self.intent_window_ms,
                    )
                    .set_activity(Activity::Editing),
                );
            }
        }
        if let Some(locks) = locks.as_deref() {
            self.apply_locks(&workspace, locks, now);
        }
        self.flush(now);
        Ok(Receipt {
            session,
            phase,
            edits: edits.len(),
            removed,
            sequence: self.host.server().last_sequence(),
        })
    }

    pub(crate) fn snapshot(&self, scope: Option<Workspace>, now: u64) -> RosterSnapshot {
        let entries = self
            .host
            .server()
            .store()
            .entries_in_scope(&scope.map_or(WatchScope::All, WatchScope::Context));
        Self::materialize(entries, now)
    }

    #[cfg(test)]
    pub(crate) fn rows(&self, scope: Option<Workspace>, now: u64) -> Vec<Row> {
        self.snapshot(scope, now).rows
    }

    #[cfg(test)]
    pub(crate) fn locks(&self, scope: Option<Workspace>, now: u64) -> Vec<ActiveLock> {
        self.snapshot(scope, now).locks
    }

    fn materialize<'a>(
        entries: impl IntoIterator<Item = EntryView<'a, Presence>>,
        now: u64,
    ) -> RosterSnapshot {
        let mut edits: BTreeMap<_, Vec<Edit>> = BTreeMap::new();
        let mut intents: BTreeMap<_, Vec<Edit>> = BTreeMap::new();
        let mut rows: BTreeMap<_, Row> = BTreeMap::new();
        let mut locks: BTreeMap<_, ActiveLock> = BTreeMap::new();

        for state in entries {
            let address = state.address();
            let age_ms = now.saturating_sub(state.observed_at().get());
            match &address.subject {
                ActorKey::Session(session) => {
                    let key = (&address.context, session);
                    match &address.resource {
                        Some(ResourceKey::Edit(file)) => {
                            edits.entry(key).or_default().push(Edit {
                                file: file.clone(),
                                age_ms,
                            });
                        }
                        Some(ResourceKey::Intent(file)) => {
                            intents.entry(key).or_default().push(Edit {
                                file: file.clone(),
                                age_ms,
                            });
                        }
                        None => {
                            let Some(Facet::Session(signal)) =
                                state.extension_facet(&FacetKind::Session)
                            else {
                                unreachable!("session entry has a session facet");
                            };
                            let Expiry::At(deadline) = state.expiry() else {
                                unreachable!("all Birdsong observations have finite leases")
                            };
                            rows.insert(
                                key,
                                Row {
                                    session: session.clone(),
                                    workspace: address.context.clone(),
                                    phase: signal.phase,
                                    tool: signal.tool,
                                    last_tool: signal.last_tool.map(|last| last.recent(now)),
                                    files_enabled: signal.files_enabled,
                                    age_ms,
                                    phase_age_ms: Some(now.saturating_sub(signal.since_ms)),
                                    expires_in_ms: deadline.get().saturating_sub(now),
                                    recent_edits: Vec::new(),
                                    pending_edits: Vec::new(),
                                },
                            );
                        }
                    }
                }
                ActorKey::Lock(id) => {
                    let Some(Facet::Lock(signal)) = state.extension_facet(&FacetKind::Lock) else {
                        unreachable!("lock entry has a lock facet");
                    };
                    let Expiry::At(deadline) = state.expiry() else {
                        unreachable!("all Birdsong observations have finite leases")
                    };
                    locks.insert(
                        (&address.context, id),
                        ActiveLock {
                            workspace: address.context.clone(),
                            id: id.clone(),
                            origin: state.origin().clone(),
                            held_ms: now.saturating_sub(signal.since_ms),
                            age_ms,
                            expires_in_ms: deadline.get().saturating_sub(now),
                        },
                    );
                }
            }
        }
        for (key, mut files) in edits {
            files.sort_by(|a, b| a.file.cmp(&b.file));
            if let Some(row) = rows.get_mut(&key) {
                row.recent_edits = files;
            }
        }
        for (key, mut files) in intents {
            files.sort_by(|a, b| a.file.cmp(&b.file));
            if let Some(row) = rows.get_mut(&key) {
                row.pending_edits = files;
            }
        }
        RosterSnapshot {
            rows: rows.into_values().collect(),
            locks: locks.into_values().collect(),
        }
    }
}
