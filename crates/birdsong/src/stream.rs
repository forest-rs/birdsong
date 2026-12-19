// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Client-side stream projections. Only the collector removes expired rows.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::event::{Phase, Session, Tool, Workspace};
use crate::ipc::Remote;
use crate::model::{ActiveLock, Batch, Row};
use crate::probe::{LockId, LockKind, ObservationOrigin};
use crate::ui::Output;
use crate::view::{Roster, View};
use crate::{Result, emit, show};

type Actor = (Workspace, Session);
type LockActor = (Workspace, LockId);
type FileKey = (Workspace, String);

pub(crate) fn watch(
    mut next: impl FnMut() -> Result<Option<Batch>>,
    file: Option<String>,
    interval: u64,
    count: Option<u64>,
    output: Output,
) -> Result<()> {
    let mut rows: BTreeMap<Actor, (u64, Row)> = BTreeMap::new();
    let mut locks: BTreeMap<LockActor, (u64, ActiveLock)> = BTreeMap::new();
    let mut clock = (0_u64, Instant::now());
    let mut drawn = 0;
    let mut last_draw = Instant::now();
    let mut sequence = None;
    loop {
        let mut changed = false;
        if let Some(batch) = next()? {
            clock = (batch.at_ms, Instant::now());
            if batch.baseline {
                rows.clear();
                locks.clear();
            }
            changed = batch.baseline || sequence != Some(batch.sequence);
            sequence = Some(batch.sequence);
            for key in batch.removed {
                rows.remove(&key);
            }
            for row in batch.rows {
                rows.insert(
                    (row.workspace.clone(), row.session.clone()),
                    (batch.at_ms, row),
                );
            }
            for key in batch.removed_locks {
                locks.remove(&key);
            }
            for lock in batch.locks {
                locks.insert(
                    (lock.workspace.clone(), lock.id.clone()),
                    (batch.at_ms, lock),
                );
            }
        }
        if !changed && last_draw.elapsed() < Duration::from_secs(interval) {
            continue;
        }
        let now = clock
            .0
            .saturating_add(u64::try_from(clock.1.elapsed().as_millis()).unwrap_or(u64::MAX));
        let sample_rows = rows
            .values()
            .map(|(at, row)| {
                let elapsed = now.saturating_sub(*at);
                let mut row = row.clone();
                row.age_ms = row.age_ms.saturating_add(elapsed);
                if let Some(phase_age) = row.phase_age_ms.as_mut() {
                    *phase_age = phase_age.saturating_add(elapsed);
                }
                if let Some(last) = &mut row.last_tool {
                    last.age_ms = last.age_ms.saturating_add(elapsed);
                }
                row.expires_in_ms = row.expires_in_ms.saturating_sub(elapsed);
                for edit in &mut row.recent_edits {
                    edit.age_ms = edit.age_ms.saturating_add(elapsed);
                }
                for edit in &mut row.pending_edits {
                    edit.age_ms = edit.age_ms.saturating_add(elapsed);
                }
                row
            })
            .collect();
        let sample_locks = locks
            .values()
            .map(|(at, lock)| {
                let elapsed = now.saturating_sub(*at);
                let mut lock = lock.clone();
                lock.held_ms = lock.held_ms.saturating_add(elapsed);
                lock.age_ms = lock.age_ms.saturating_add(elapsed);
                lock.expires_in_ms = lock.expires_in_ms.saturating_sub(elapsed);
                lock
            })
            .collect();
        show(
            Roster::select(sample_rows, sample_locks, View::Who, file.as_deref()),
            true,
            output,
        )?;
        drawn += 1;
        if count == Some(drawn) {
            return Ok(());
        }
        last_draw = Instant::now();
    }
}

#[derive(Clone, Copy, PartialEq, clap::ValueEnum)]
pub(crate) enum Family {
    Presence,
    Attention,
    Conflicts,
    Locks,
}

#[derive(Debug, PartialEq, Clone, Serialize)]
struct Presence {
    phase: Phase,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool: Option<Tool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_tool: Option<Tool>,
    files_enabled: bool,
    files: BTreeSet<String>,
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pending_files: BTreeSet<String>,
}

impl Presence {
    fn attention(&self) -> Option<(Phase, Option<Tool>)> {
        matches!(self.phase, Phase::PermissionRequested | Phase::Failed)
            .then_some((self.phase, self.tool))
    }

    fn all_files(&self) -> BTreeSet<String> {
        self.files.union(&self.pending_files).cloned().collect()
    }
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Notice {
    Presence {
        workspace: Workspace,
        session: Session,
        state: Option<Presence>,
    },
    Attention {
        workspace: Workspace,
        session: Session,
        phase: Option<Phase>,
        #[serde(skip_serializing_if = "Option::is_none")]
        tool: Option<Tool>,
    },
    Conflict {
        workspace: Workspace,
        file: String,
        sessions: Vec<Session>,
    },
    Lock {
        workspace: Workspace,
        lock: LockKind,
        #[serde(skip_serializing_if = "Option::is_none")]
        target_id: Option<String>,
        origin: ObservationOrigin,
        held: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        held_ms: Option<u64>,
    },
}

#[derive(Default)]
struct Projection {
    actors: BTreeMap<Actor, Presence>,
    owners: BTreeMap<FileKey, BTreeSet<Session>>,
    locks: BTreeMap<LockActor, ObservationOrigin>,
}

impl Projection {
    fn apply(&mut self, batch: Batch, file: Option<&str>, families: &[Family]) -> Vec<Notice> {
        let mut notices = Vec::new();
        let mut affected = BTreeSet::new();
        let removed = batch.removed.into_iter().map(|key| (key, None));
        let updates = batch.rows.into_iter().map(|row| {
            let files: BTreeSet<_> = row
                .recent_edits
                .into_iter()
                .map(|e| e.file)
                .filter(|f| file.is_none_or(|wanted| wanted == f))
                .collect();
            let pending_files: BTreeSet<_> = row
                .pending_edits
                .into_iter()
                .map(|e| e.file)
                .filter(|f| file.is_none_or(|wanted| wanted == f))
                .collect();
            let state = (file.is_none() || !files.is_empty() || !pending_files.is_empty())
                .then_some(Presence {
                    phase: row.phase,
                    tool: row.tool,
                    last_tool: row.last_tool.map(|last| last.tool),
                    files_enabled: row.files_enabled,
                    files,
                    pending_files,
                });
            ((row.workspace, row.session), state)
        });
        for (key, new) in removed.chain(updates) {
            let old = self.actors.get(&key);
            if old == new.as_ref() {
                continue;
            }
            let (workspace, session) = &key;
            if families.contains(&Family::Presence) {
                notices.push(Notice::Presence {
                    workspace: workspace.clone(),
                    session: session.clone(),
                    state: new.clone(),
                });
            }
            let alert = new.as_ref().and_then(Presence::attention);
            if families.contains(&Family::Attention) && old.and_then(Presence::attention) != alert {
                notices.push(Notice::Attention {
                    workspace: workspace.clone(),
                    session: session.clone(),
                    phase: alert.map(|(phase, _)| phase),
                    tool: alert.and_then(|(_, tool)| tool),
                });
            }
            if families.contains(&Family::Conflicts) {
                let before = old.map_or_else(BTreeSet::new, Presence::all_files);
                let after = new.as_ref().map_or_else(BTreeSet::new, Presence::all_files);
                for path in before.symmetric_difference(&after) {
                    let file_key = (workspace.clone(), path.clone());
                    let owners = self.owners.entry(file_key.clone()).or_default();
                    let shared = owners.len() > 1;
                    if after.contains(path) {
                        owners.insert(session.clone());
                    } else {
                        owners.remove(session);
                    }
                    if owners.is_empty() {
                        self.owners.remove(&file_key);
                    }
                    if shared || self.owners.get(&file_key).is_some_and(|set| set.len() > 1) {
                        affected.insert(file_key);
                    }
                }
            }
            if let Some(state) = new {
                self.actors.insert(key, state);
            } else {
                self.actors.remove(&key);
            }
        }
        // Publish each file once after all removals and additions in the transaction.
        for key in affected {
            let sessions = self
                .owners
                .get(&key)
                .filter(|set| set.len() > 1)
                .map(|set| set.iter().cloned().collect())
                .unwrap_or_default();
            notices.push(Notice::Conflict {
                workspace: key.0,
                file: key.1,
                sessions,
            });
        }
        // Workspace locks cannot be attributed to an individual file.
        if file.is_some() || !families.contains(&Family::Locks) {
            return notices;
        }
        for key in batch.removed_locks {
            if let Some(origin) = self.locks.remove(&key) {
                notices.push(Notice::Lock {
                    workspace: key.0,
                    lock: key.1.kind(),
                    target_id: key.1.target_id().map(str::to_owned),
                    origin,
                    held: false,
                    held_ms: None,
                });
            }
        }
        for active in batch.locks {
            let key = (active.workspace.clone(), active.id.clone());
            let is_new = self.locks.insert(key, active.origin.clone()).is_none();
            if is_new {
                notices.push(Notice::Lock {
                    workspace: active.workspace,
                    lock: active.id.kind(),
                    target_id: active.id.target_id().map(str::to_owned),
                    origin: active.origin,
                    held: true,
                    held_ms: Some(active.held_ms),
                });
            }
        }
        notices
    }
}

#[derive(Serialize)]
struct Frame {
    kind: &'static str,
    sequence: u64,
    events: Vec<Notice>,
}

impl Frame {
    fn print(&self, output: Output) -> Result<()> {
        if output.json {
            emit(self)?;
        } else {
            let palette = output.palette(io::stdout());
            let title = palette.title(if self.kind == "baseline" {
                "Baseline"
            } else {
                "Changes"
            });
            let mut out = io::stdout().lock();
            writeln!(out, "{title}    sequence {}", self.sequence)?;
            if self.events.is_empty() {
                writeln!(out, "No matching activity.")?;
            }
            for event in &self.events {
                let (workspace, tone, subject, detail) = match event {
                    Notice::Presence {
                        workspace,
                        session,
                        state,
                    } => {
                        let detail = state.as_ref().map_or_else(
                            || "left scope".into(),
                            |s| {
                                let mut label = crate::ui::activity(s.phase, s.tool);
                                if let Some(last) = s.last_tool {
                                    label.push_str("  ·  last ");
                                    label.push_str(last.label());
                                }
                                for file in &s.pending_files {
                                    label.push_str("  ·  intent ");
                                    label.push_str(file);
                                }
                                for file in &s.files {
                                    label.push_str("  ·  ");
                                    label.push_str(file);
                                }
                                label
                            },
                        );
                        (workspace, palette.bold(), actor(session), detail)
                    }
                    Notice::Attention {
                        workspace,
                        session,
                        phase,
                        tool,
                    } => (
                        workspace,
                        if phase.is_some() {
                            palette.warn()
                        } else {
                            palette.good()
                        },
                        actor(session),
                        phase.map_or_else(
                            || "attention cleared".to_owned(),
                            |p| crate::ui::activity(p, *tool),
                        ),
                    ),
                    Notice::Conflict {
                        workspace,
                        file,
                        sessions,
                    } => (
                        workspace,
                        if sessions.is_empty() {
                            palette.good()
                        } else {
                            palette.warn()
                        },
                        file.clone(),
                        if sessions.is_empty() {
                            "overlap cleared".into()
                        } else {
                            format!(
                                "shared by {}",
                                sessions.iter().map(actor).collect::<Vec<_>>().join(", ")
                            )
                        },
                    ),
                    Notice::Lock {
                        workspace,
                        lock,
                        origin,
                        held,
                        held_ms,
                        target_id,
                    } => (
                        workspace,
                        if *held {
                            palette.warn()
                        } else {
                            palette.good()
                        },
                        target_id.as_ref().map_or_else(
                            || lock.label().to_owned(),
                            |id| format!("{} #{id:.8}", lock.label()),
                        ),
                        if *held {
                            format!(
                                "observed {}  [{}]",
                                crate::ui::duration(held_ms.unwrap_or(0)),
                                origin.label()
                            )
                        } else {
                            format!("observation ended  [{}]", origin.label())
                        },
                    ),
                };
                writeln!(
                    out,
                    "  {}  ·  {tone}{subject}{tone:#}  ·  {detail}",
                    workspace.name
                )?;
            }
        }
        io::stdout().flush()?;
        Ok(())
    }
}

fn actor(session: &Session) -> String {
    let id = &session.id[..8];
    let host = session.host.label();
    match &session.agent {
        Some(agent) => format!("{host} {id}/{}", &agent[..8]),
        None => format!("{host} {id}"),
    }
}

pub(crate) fn subscribe(
    mut remote: Remote,
    file: Option<String>,
    families: Vec<Family>,
    count: Option<u64>,
    output: Output,
) -> Result<()> {
    let mut state = Projection::default();
    let mut sent = 0;
    loop {
        let Some(batch) = remote.next()? else {
            continue;
        };
        let baseline = batch.baseline;
        if baseline {
            // Restarts can reset the collector sequence and the whole roster.
            state = Projection::default();
        }
        let sequence = batch.sequence;
        let events = state.apply(batch, file.as_deref(), &families);
        if !baseline && events.is_empty() {
            continue;
        }
        Frame {
            kind: if baseline { "baseline" } else { "delta" },
            sequence,
            events,
        }
        .print(output)?;
        sent += 1;
        if count == Some(sent) {
            return Ok(());
        }
    }
}
