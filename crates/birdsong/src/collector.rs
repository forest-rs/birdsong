// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Single owner of presence, leases and the server clock.

use std::collections::{BTreeMap, BTreeSet};

use ruthere::{
    Activity, EntryView, Expiry, InMemoryStore, PresenceAddress, PresenceUpdate, Schema, Timestamp,
    Visibility, WatchScope,
};
use serde::{Deserialize, Serialize};

use crate::Code;
use crate::event::{Event, Harness, MAX_FILES, Phase, Session, Signal, Workspace, valid_file};
use crate::feed::{Batch, Feed, Subscription};
use crate::{Error, Result};

type Presence = Schema<Session, Workspace, String, Harness, (), Signal>;
pub(crate) const DEFAULT_APPROVAL_SECS: u64 = 3600;
const MAX_ENTRIES: usize = 4096;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Edit {
    pub(crate) file: String,
    pub(crate) age_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Row {
    pub(crate) workspace: Workspace,
    pub(crate) session: Session,
    pub(crate) phase: Phase,
    pub(crate) age_ms: u64,
    pub(crate) expires_in_ms: u64,
    pub(crate) files_enabled: bool,
    pub(crate) recent_edits: Vec<Edit>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Status {
    pub(crate) uptime_ms: u64,
    pub(crate) lease_ms: u64,
    #[serde(default)]
    pub(crate) approval_lease_ms: Option<u64>,
    pub(crate) edit_window_ms: u64,
    pub(crate) sequence: u64,
    pub(crate) sessions: usize,
    pub(crate) entries: usize,
    pub(crate) recorded: u64,
    pub(crate) refreshed: u64,
    pub(crate) expired: u64,
    pub(crate) retracted: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Receipt {
    pub(crate) session: Session,
    pub(crate) phase: Phase,
    pub(crate) edits: usize,
    pub(crate) removed: usize,
    pub(crate) sequence: u64,
}

pub(crate) struct Collector {
    store: InMemoryStore<Presence>,
    feed: Feed,
    lease_ms: u64,
    approval_lease_ms: u64,
    edit_window_ms: u64,
}

impl Collector {
    pub(crate) fn new(lease_ms: u64, edit_window_ms: u64) -> Self {
        Self {
            store: InMemoryStore::new(),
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
        let before = self.store.last_sequence();
        if self.store.expire(Timestamp::new(now)) > 0 {
            self.flush(before, now, None);
        }
    }

    pub(crate) fn subscribe(&mut self, scope: Option<Workspace>, now: u64) -> Result<Subscription> {
        self.feed.check_capacity()?;
        let initial = Batch {
            baseline: true,
            sequence: self.store.last_sequence(),
            at_ms: now,
            rows: self.rows(scope.clone(), now),
            removed: Vec::new(),
        };
        self.feed.register(scope, initial)
    }

    // Fold the changes from one report or expiry sweep before exposing them.
    // A heartbeat updates the row's clock even when ruthere coalesces it.
    fn flush(&mut self, before: u64, now: u64, refresh: Option<Session>) {
        let sequence = self.store.last_sequence();
        if self.feed.active() {
            let mut subjects: BTreeSet<_> = refresh.iter().collect();
            let mut removed = BTreeSet::new();
            let changes = self
                .store
                .iter_changes_since(before)
                .expect("only compact after fan-out");
            for change in changes {
                let address = change.address();
                subjects.insert(&address.subject);
                removed.insert((&address.context, &address.subject));
            }
            if !subjects.is_empty() {
                let entries = subjects.iter().flat_map(|s| {
                    self.store
                        .entries_in_scope(&WatchScope::Subject((*s).clone()))
                });
                let rows = Self::materialize(entries, now);
                for row in &rows {
                    removed.remove(&(&row.workspace, &row.session));
                }
                self.feed.publish(Batch {
                    baseline: false,
                    sequence,
                    at_ms: now,
                    removed: removed
                        .into_iter()
                        .map(|(w, s)| (w.clone(), s.clone()))
                        .collect(),
                    rows,
                });
            }
        }
        self.store.discard_changes();
    }

    pub(crate) fn next_expiry_ms(&self) -> Option<u64> {
        self.store.next_expiry().map(Timestamp::get)
    }

    pub(crate) fn status(&self, now: u64) -> Status {
        let stats = self.store.stats();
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
            || edits.iter().any(|file| !valid_file(file))
        {
            return Err(Error::invalid("Invalid presence metadata"));
        }

        let before = self.store.last_sequence();
        let scope = WatchScope::Subject(session.clone());
        let removed = if phase == Phase::Ended && session.agent.is_none() {
            // A parent and its children may have moved to different checkouts.
            self.store.retract_where(|key| {
                let actor = &key.address.subject;
                actor.host == session.host && actor.id == session.id
            })
        } else if phase == Phase::Ended {
            self.store.retract_scope(&scope)
        } else {
            // One workspace per actor. Count entries that will survive before
            // mutating anything, including when switching off file sharing.
            let mut replace = false;
            let mut retained_files = 0;
            for entry in self.store.entries_in_scope(&scope) {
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
            let others = self.store.len() - self.store.len_in_scope(&scope);
            let retained = if replace { 0 } else { retained_files };
            if others + 1 + retained + edits.len() > MAX_ENTRIES {
                return Err(Error::new(
                    Code::Capacity,
                    "Presence capacity reached. Wait for leases to expire.",
                ));
            }
            if replace {
                self.store.retract_scope(&scope)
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
            self.store.publish(
                update(None, lease)
                    .set_activity(activity)
                    .set_extension(Signal {
                        phase,
                        files_enabled,
                    }),
            );
            for file in &edits {
                self.store.publish(
                    update(Some(file.clone()), self.edit_window_ms).set_activity(Activity::Editing),
                );
            }
        }
        self.flush(
            before,
            now,
            (phase != Phase::Ended).then(|| session.clone()),
        );
        Ok(Receipt {
            session,
            phase,
            edits: edits.len(),
            removed,
            sequence: self.store.last_sequence(),
        })
    }

    pub(crate) fn rows(&self, scope: Option<Workspace>, now: u64) -> Vec<Row> {
        let entries = self
            .store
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
        for (key, files) in edits {
            if let Some(row) = rows.get_mut(&key) {
                row.recent_edits = files;
            }
        }
        rows.into_values().collect()
    }
}
