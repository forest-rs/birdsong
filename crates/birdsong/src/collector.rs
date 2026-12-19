// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Single owner of presence, leases and the server clock.

use std::collections::BTreeMap;

use ruthere::{
    Activity, EntryView, Expiry, PresenceAddress, PresenceUpdate, RefreshPolicy, Timestamp,
    Visibility, WatchScope,
};

use crate::Code;
use crate::event::{Event, MAX_FILES, Phase, Signal, Workspace, valid_file};
use crate::feed::{Feed, Subscription};
use crate::model::{Edit, Receipt, Row, Status};
use crate::{Error, Result};

use crate::replication::{MAX_ENTRIES, Presence, limits};
use ruthere_wire::{ClockDomain, v1::WireWatchRequest, watch::WatchHost};
pub(crate) const DEFAULT_APPROVAL_SECS: u64 = 3600;

pub(crate) struct Collector {
    host: WatchHost<Presence>,
    feed: Feed,
    lease_ms: u64,
    approval_lease_ms: u64,
    edit_window_ms: u64,
}

impl Collector {
    #[cfg(test)]
    pub(crate) fn new(lease_ms: u64, edit_window_ms: u64) -> Self {
        Self::with_epoch(lease_ms, edit_window_ms, 1)
    }

    pub(crate) fn with_epoch(lease_ms: u64, edit_window_ms: u64, epoch: u64) -> Self {
        Self {
            host: WatchHost::new(epoch, ClockDomain::MonotonicMillis)
                .with_refresh_policy(RefreshPolicy::Record)
                .with_limits(limits()),
            feed: Feed::default(),
            lease_ms,
            approval_lease_ms: lease_ms.max(DEFAULT_APPROVAL_SECS * 1000),
            edit_window_ms: edit_window_ms.min(lease_ms),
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
        Status {
            uptime_ms: now,
            lease_ms: self.lease_ms,
            approval_lease_ms: Some(self.approval_lease_ms),
            edit_window_ms: self.edit_window_ms,
            sequence: stats.last_sequence,
            sessions: stats.active_subjects,
            entries: stats.active_entries,
            recorded: stats.recorded_publishes,
            refreshed: stats.refreshed_publishes,
            expired: stats.expired_entries,
            retracted: stats.retracted_entries,
        }
    }

    pub(crate) fn apply(&mut self, event: Event, now: u64) -> Result<Receipt> {
        let Event {
            session,
            workspace,
            phase,
            files_enabled,
            edits,
        } = event;
        let valid_id = |s: &str| s.len() == 16 && s.bytes().all(|c| c.is_ascii_hexdigit());
        if !valid_id(&session.id)
            || !valid_id(&workspace.id)
            || session.agent.as_ref().is_some_and(|id| !valid_id(id))
            || workspace.name.is_empty()
            || workspace.name.len() > 400
            || workspace.name.chars().any(char::is_control)
            || (!files_enabled && !edits.is_empty())
            || edits.len() > MAX_FILES
            // Direct transport callers can bypass the CLI's deduplication.
            // The list is bounded by MAX_FILES, so check it without allocating.
            || edits.iter().enumerate().any(|(i, file)| !valid_file(file) || edits[..i].contains(file))
        {
            return Err(Error::invalid("Invalid presence metadata"));
        }

        let scope = WatchScope::Subject(session.clone());
        let removed = if phase == Phase::Ended && session.agent.is_none() {
            // A parent and its children may have moved to different checkouts.
            self.host.retract_where(|key| {
                let actor = &key.address.subject;
                actor.host == session.host && actor.id == session.id
            })
        } else if phase == Phase::Ended {
            self.host.retract_scope(&scope)
        } else {
            // One workspace per actor. Count entries that will survive before
            // mutating anything, including when switching off file sharing.
            let mut replace = false;
            let mut retained_files = 0;
            for entry in self.host.server().store().entries_in_scope(&scope) {
                let address = entry.address();
                if address.context != workspace || (!files_enabled && address.resource.is_some()) {
                    replace = true;
                    break;
                }
                if let Some(file) = &address.resource
                    && !edits.contains(file)
                {
                    retained_files += 1;
                }
            }
            let others = self.host.server().len() - self.host.server().len_in_scope(&scope);
            let retained = if replace { 0 } else { retained_files };
            if others + 1 + retained + edits.len() > MAX_ENTRIES {
                return Err(Error::new(
                    Code::Capacity,
                    "Presence capacity reached. Wait for leases to expire.",
                ));
            }
            if replace {
                self.host.retract_scope(&scope)
            } else {
                0
            }
        };
        if phase != Phase::Ended {
            let update = |resource, duration| {
                PresenceUpdate::<Presence>::new(
                    PresenceAddress::new(session.clone(), workspace.clone(), resource),
                    session.host.clone(),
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
            self.host.receive(
                update(None, lease)
                    .set_activity(activity)
                    .set_extension(Signal {
                        phase,
                        files_enabled,
                    }),
            );
            for file in &edits {
                self.host.receive(
                    update(Some(file.clone()), self.edit_window_ms).set_activity(Activity::Editing),
                );
            }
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

    pub(crate) fn rows(&self, scope: Option<Workspace>, now: u64) -> Vec<Row> {
        let entries = self
            .host
            .server()
            .store()
            .entries_in_scope(&scope.map_or(WatchScope::All, WatchScope::Context));
        Self::materialize(entries, now)
    }

    fn materialize<'a>(
        entries: impl IntoIterator<Item = EntryView<'a, Presence>>,
        now: u64,
    ) -> Vec<Row> {
        let mut edits: BTreeMap<_, Vec<Edit>> = BTreeMap::new();
        let mut rows: BTreeMap<_, Row> = BTreeMap::new();
        for state in entries {
            let address = state.address();
            let age_ms = now.saturating_sub(state.observed_at().get());
            let key = (&address.context, &address.subject);
            if let Some(file) = &address.resource {
                edits.entry(key).or_default().push(Edit {
                    file: file.clone(),
                    age_ms,
                });
            } else {
                let signal = *state.extension_facet(&()).expect("session has a phase");
                let Expiry::At(deadline) = state.expiry() else {
                    unreachable!("all Birdsong observations have finite leases")
                };
                rows.insert(
                    key,
                    Row {
                        session: address.subject.clone(),
                        workspace: address.context.clone(),
                        phase: signal.phase,
                        files_enabled: signal.files_enabled,
                        age_ms,
                        expires_in_ms: deadline.get().saturating_sub(now),
                        recent_edits: Vec::new(),
                    },
                );
            }
        }
        for (key, mut files) in edits {
            files.sort_by(|a, b| a.file.cmp(&b.file));
            if let Some(row) = rows.get_mut(&key) {
                row.recent_edits = files;
            }
        }
        rows.into_values().collect()
    }
}
