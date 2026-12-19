// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Client-side stream projections. Only the collector removes expired rows.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::event::{Phase, Session, Workspace};
use crate::ipc::Remote;
use crate::model::Batch;
use crate::model::Row;
use crate::ui::Output;
use crate::view::{Roster, View};
use crate::{Result, emit, show};

type Actor = (Workspace, Session);
type FileKey = (Workspace, String);

pub(crate) fn watch(
    mut next: impl FnMut() -> Result<Option<Batch>>,
    file: Option<String>,
    interval: u64,
    count: Option<u64>,
    output: Output,
) -> Result<()> {
    let mut rows: BTreeMap<Actor, (u64, Row)> = BTreeMap::new();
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
        }
        if !changed && last_draw.elapsed() < Duration::from_secs(interval) {
            continue;
        }
        let now = clock
            .0
            .saturating_add(u64::try_from(clock.1.elapsed().as_millis()).unwrap_or(u64::MAX));
        let sample = rows
            .values()
            .map(|(at, row)| {
                let elapsed = now.saturating_sub(*at);
                let mut row = row.clone();
                row.age_ms = row.age_ms.saturating_add(elapsed);
                row.expires_in_ms = row.expires_in_ms.saturating_sub(elapsed);
                for edit in &mut row.recent_edits {
                    edit.age_ms = edit.age_ms.saturating_add(elapsed);
                }
                row
            })
            .collect();
        show(
            Roster::select(sample, View::Who, file.as_deref()),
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
}

#[derive(Debug, PartialEq, Clone, Serialize)]
struct Presence {
    phase: Phase,
    files_enabled: bool,
    files: BTreeSet<String>,
}

impl Presence {
    fn attention(&self) -> Option<Phase> {
        matches!(self.phase, Phase::PermissionRequested | Phase::Failed).then_some(self.phase)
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
    },
    Conflict {
        workspace: Workspace,
        file: String,
        sessions: Vec<Session>,
    },
}

#[derive(Default)]
struct Projection {
    actors: BTreeMap<Actor, Presence>,
    owners: BTreeMap<FileKey, BTreeSet<Session>>,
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
            let state = (file.is_none() || !files.is_empty()).then_some(Presence {
                phase: row.phase,
                files_enabled: row.files_enabled,
                files,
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
            let phase = new.as_ref().and_then(Presence::attention);
            if families.contains(&Family::Attention) && old.and_then(Presence::attention) != phase {
                notices.push(Notice::Attention {
                    workspace: workspace.clone(),
                    session: session.clone(),
                    phase,
                });
            }
            if families.contains(&Family::Conflicts) {
                let empty = BTreeSet::new();
                let before = old.map_or(&empty, |s| &s.files);
                let after = new.as_ref().map_or(&empty, |s| &s.files);
                for path in before.symmetric_difference(after) {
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
                                let mut label = s.phase.label().to_owned();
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
                    } => (
                        workspace,
                        if phase.is_some() {
                            palette.warn()
                        } else {
                            palette.good()
                        },
                        actor(session),
                        phase.map_or("attention cleared", Phase::label).to_owned(),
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
