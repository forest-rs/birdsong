// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Shared selection and projection for terminal and JSON consumers.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::path::PathBuf;

use clap::Args;
use clap::builder::styling::{AnsiColor, Style};
use serde::Serialize;

use crate::event::{Harness, Phase, Session, Workspace, relative_file, workspace};
use crate::model::{ActiveLock, Row};
use crate::probe::{LockKind, ObservationOrigin};
use crate::ui::Palette;
use crate::{Error, Result};

const LOCK_CONTENTION_AGE_MS: u64 = 15_000;

#[derive(Args, Debug, Default, PartialEq)]
pub(crate) struct Filter {
    /// Scope to the checkout containing DIR (default all checkouts).
    #[arg(long, value_name = "DIR")]
    repo: Option<PathBuf>,
    /// Show recent edits to PATH, relative to --repo or the current directory.
    #[arg(long, value_name = "PATH")]
    file: Option<String>,
}

#[derive(Default)]
pub(crate) struct Selection {
    pub(crate) workspace: Option<Workspace>,
    pub(crate) file: Option<String>,
}

impl Filter {
    pub(crate) fn resolve(self, identity: &crate::identity::Identity) -> Result<Selection> {
        if self.repo.is_none() && self.file.is_none() {
            return Ok(Selection::default());
        }
        let dir = self.repo.unwrap_or_else(|| PathBuf::from("."));
        let (project, root) = workspace(identity, &dir)?;
        let file = self
            .file
            .map(|p| {
                relative_file(&dir, &root, &p)
                    .ok_or_else(|| Error::invalid("Expected a path inside the selected workspace"))
            })
            .transpose()?;
        Ok(Selection {
            workspace: Some(project),
            file,
        })
    }
}

#[derive(Clone, Copy, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum View {
    Who,
    Attention,
    Conflicts,
    Locks,
}

#[derive(Serialize)]
struct Overlap {
    workspace: Workspace,
    file: String,
    sessions: Vec<Session>,
}

#[derive(Serialize)]
struct WorktreeOverlap {
    repo_id: String,
    file: String,
    workspaces: Vec<Workspace>,
    sessions: Vec<Session>,
}

#[derive(Serialize)]
struct LockView {
    workspace: Workspace,
    kind: LockKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    target_id: Option<String>,
    origin: ObservationOrigin,
    held_ms: u64,
    age_ms: u64,
    expires_in_ms: u64,
    possible_contention: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    sessions: Vec<Session>,
}

#[derive(Serialize)]
pub(crate) struct Roster {
    view: View,
    sessions: Vec<Row>,
    sessions_with_files_disabled: usize,
    conflicts: Vec<Overlap>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    worktree_overlaps: Vec<WorktreeOverlap>,
    locks: Vec<LockView>,
}

impl Roster {
    pub(crate) fn select(
        mut sessions: Vec<Row>,
        locks: Vec<ActiveLock>,
        view: View,
        file: Option<&str>,
    ) -> Self {
        let sessions_with_files_disabled = sessions.iter().filter(|s| !s.files_enabled).count();
        let mut lock_views: Vec<LockView> = locks
            .into_iter()
            .filter(|_| file.is_none())
            .map(|lock| {
                let running: Vec<Session> = sessions
                    .iter()
                    .filter(|row| {
                        row.workspace == lock.workspace && row.phase == Phase::RunningTool
                    })
                    .map(|row| row.session.clone())
                    .collect();
                let possible_contention = running.len() >= 2
                    || (lock.held_ms >= LOCK_CONTENTION_AGE_MS && !running.is_empty());
                LockView {
                    workspace: lock.workspace,
                    kind: lock.id.kind(),
                    target_id: lock.id.target_id().map(str::to_owned),
                    origin: lock.origin,
                    held_ms: lock.held_ms,
                    age_ms: lock.age_ms,
                    expires_in_ms: lock.expires_in_ms,
                    possible_contention,
                    sessions: running,
                }
            })
            .collect();
        lock_views.sort_by(|a, b| (&a.workspace, a.kind).cmp(&(&b.workspace, b.kind)));

        if let Some(file) = file {
            for row in &mut sessions {
                row.recent_edits.retain(|edit| edit.file == file);
                row.pending_edits.retain(|edit| edit.file == file);
            }
            sessions.retain(|row| !row.recent_edits.is_empty() || !row.pending_edits.is_empty());
        }
        if view == View::Attention {
            sessions.retain(|row| matches!(row.phase, Phase::PermissionRequested | Phase::Failed));
            lock_views.retain(|lock| lock.possible_contention);
        }

        let mut groups: BTreeMap<(Workspace, String), BTreeSet<Session>> = BTreeMap::new();
        let mut repo_groups: BTreeMap<(String, String), (BTreeSet<Workspace>, BTreeSet<Session>)> =
            BTreeMap::new();
        for row in &sessions {
            for edit in row.recent_edits.iter().chain(&row.pending_edits) {
                groups
                    .entry((row.workspace.clone(), edit.file.clone()))
                    .or_default()
                    .insert(row.session.clone());
                if let Some(repo_id) = &row.workspace.repo_id {
                    let entry = repo_groups
                        .entry((repo_id.clone(), edit.file.clone()))
                        .or_default();
                    entry.0.insert(row.workspace.clone());
                    entry.1.insert(row.session.clone());
                }
            }
        }
        // Keep the lookup order explicit even if grouping changes later.
        let mut conflicts: Vec<_> = groups
            .into_iter()
            .filter(|(_, owners)| owners.len() > 1)
            .map(|((workspace, file), owners)| Overlap {
                workspace,
                file,
                sessions: owners.into_iter().collect(),
            })
            .collect();
        conflicts.sort_by(|a, b| (&a.workspace, &a.file).cmp(&(&b.workspace, &b.file)));

        let mut worktree_overlaps: Vec<_> = repo_groups
            .into_iter()
            .filter(|(_, (workspaces, _))| workspaces.len() > 1)
            .map(|((repo_id, file), (workspaces, owners))| WorktreeOverlap {
                repo_id,
                file,
                workspaces: workspaces.into_iter().collect(),
                sessions: owners.into_iter().collect(),
            })
            .collect();
        worktree_overlaps.sort_by(|a, b| (&a.repo_id, &a.file).cmp(&(&b.repo_id, &b.file)));

        if view == View::Conflicts {
            let participants: BTreeSet<_> = conflicts
                .iter()
                .flat_map(|group| &group.sessions)
                .chain(worktree_overlaps.iter().flat_map(|group| &group.sessions))
                .collect();
            sessions.retain(|row| participants.contains(&row.session));
            lock_views.clear();
        } else if view == View::Locks {
            let locked_workspaces: BTreeSet<_> =
                lock_views.iter().map(|lock| &lock.workspace).collect();
            sessions.retain(|row| {
                locked_workspaces.contains(&row.workspace)
                    && matches!(
                        row.phase,
                        Phase::RunningTool
                            | Phase::Working
                            | Phase::Editing
                            | Phase::PermissionRequested
                            | Phase::Failed
                    )
            });
            conflicts.clear();
            worktree_overlaps.clear();
        }
        Self {
            view,
            sessions,
            sessions_with_files_disabled,
            conflicts,
            worktree_overlaps,
            locks: lock_views,
        }
    }

    pub(crate) fn render(&self, palette: Palette) -> String {
        let mut out = String::new();
        let bold = palette.bold();
        let muted = palette.muted();
        let warn = palette.warn();
        let bad = palette.bad();
        let cyan = palette.style(AnsiColor::Cyan.on_default());
        let shared_total = self.conflicts.len() + self.worktree_overlaps.len();
        let shared_count = if shared_total == 0 { bold } else { warn };
        let lock_count = if self.locks.iter().any(|lock| lock.possible_contention) {
            bad
        } else if !self.locks.is_empty() {
            warn
        } else {
            bold
        };
        let host_width = self
            .sessions
            .iter()
            .map(|row| row.session.host.label().len())
            .max()
            .unwrap_or(0)
            .max(7);
        let title = match self.view {
            View::Who => "Roster",
            View::Attention => "Attention",
            View::Conflicts => "Recent overlap",
            View::Locks => "Locks",
        };
        if self.view == View::Locks {
            writeln!(
                out,
                "{}    locks {lock_count}{}{lock_count:#}    active sessions {bold}{}{bold:#}",
                palette.title(title),
                self.locks.len(),
                self.sessions.len()
            )
            .unwrap();
        } else if self.locks.is_empty() {
            writeln!(
                out,
                "{}    sessions {bold}{}{bold:#}    shared files {shared_count}{}{shared_count:#}",
                palette.title(title),
                self.sessions.len(),
                shared_total
            )
            .unwrap();
        } else {
            writeln!(
                out,
                "{}    sessions {bold}{}{bold:#}    shared files {shared_count}{}{shared_count:#}    locks {lock_count}{}{lock_count:#}",
                palette.title(title),
                self.sessions.len(),
                shared_total,
                self.locks.len()
            )
            .unwrap();
        }
        if self.sessions.is_empty() && self.locks.is_empty() {
            out.push_str(match self.view {
                View::Who => "No recent signals in this view.\n",
                View::Attention => "No reported failures or permission requests.\n",
                View::Conflicts => "No shared edits observed. File reporting is opt-in.\n",
                View::Locks => {
                    "No active build or git locks observed.\nRun 'birdsong serve --observe .' or 'birdsong observe --repo .' to monitor locks.\n"
                }
            });
        }
        if self.view != View::Locks && self.sessions_with_files_disabled > 0 {
            writeln!(
                out,
                "Sessions with file reporting off in this scope: {}",
                self.sessions_with_files_disabled
            )
            .unwrap();
        }

        let workspaces: BTreeSet<&Workspace> = self
            .sessions
            .iter()
            .map(|row| &row.workspace)
            .chain(self.locks.iter().map(|lock| &lock.workspace))
            .collect();

        for workspace in workspaces {
            writeln!(
                out,
                "\n{bold}{}{bold:#}  {muted}{}{muted:#}",
                workspace.name,
                &workspace.id[..8]
            )
            .unwrap();

            for lock in self
                .locks
                .iter()
                .filter(|lock| &lock.workspace == workspace)
            {
                let tone = if lock.possible_contention { bad } else { warn };
                let runners = match lock.sessions.len() {
                    0 => String::new(),
                    1 => "  ·  1 running tool".to_owned(),
                    n => format!("  ·  {n} running tools"),
                };
                let target = lock
                    .target_id
                    .as_ref()
                    .map(|id| format!(" #{id:.8}"))
                    .unwrap_or_default();
                let status = if lock.possible_contention {
                    " (possible contention)"
                } else {
                    ""
                };
                writeln!(
                    out,
                    "  {tone}▪{tone:#} {tone}{:<18}{tone:#}{muted}{target}  observed {:>5}{muted:#}  {muted}[{}]{muted:#}{tone}{runners}{status}{tone:#}",
                    lock.kind.label(),
                    crate::ui::duration(lock.held_ms),
                    lock.origin.label(),
                )
                .unwrap();
            }

            for row in self
                .sessions
                .iter()
                .filter(|row| &row.workspace == workspace)
            {
                let attention = matches!(row.phase, Phase::PermissionRequested | Phase::Failed);
                let host = match row.session.host {
                    Harness::Builtin(host) => palette.host(host),
                    Harness::External(_) => {
                        palette.style(AnsiColor::BrightBlue.on_default().bold())
                    }
                };
                let phase = palette.style(match row.phase {
                    Phase::Ready | Phase::Working => AnsiColor::Green.on_default(),
                    Phase::Editing => AnsiColor::Green.on_default().bold(),
                    Phase::Reading | Phase::RunningTool => AnsiColor::Cyan.on_default(),
                    Phase::PermissionRequested => AnsiColor::Yellow.on_default().bold(),
                    Phase::Failed => AnsiColor::Red.on_default().bold(),
                    Phase::Interrupted => AnsiColor::Yellow.on_default(),
                    Phase::Idle | Phase::Ended => Style::new().dimmed(),
                });
                let actor = if let Some(agent) = &row.session.agent {
                    format!("{}/{}", &row.session.id[..8], &agent[..8])
                } else {
                    row.session.id[..8].to_string()
                };
                let sustained = row
                    .phase_age_ms
                    .filter(|&phase_age| phase_age >= row.age_ms.saturating_add(2000))
                    .map(|phase_age| {
                        format!("  {muted}(for {}){muted:#}", crate::ui::duration(phase_age))
                    })
                    .unwrap_or_default();
                writeln!(
                    out,
                    "  {phase}{}{phase:#} {host}{:<host_width$}{host:#} {muted}{:<17}{muted:#} {phase}{:<21}{phase:#} {muted}{:>5} ago{muted:#}{sustained}",
                    if attention { "!" } else { "•" },
                    row.session.host.label(),
                    actor,
                    crate::ui::activity(row.phase, row.tool),
                    crate::ui::duration(row.age_ms)
                )
                .unwrap();
                if let Some(last) = row.last_tool {
                    writeln!(
                        out,
                        "      {muted}last{muted:#}  {}  {muted}{} ago{muted:#}",
                        last.tool.label(),
                        crate::ui::duration(last.age_ms)
                    )
                    .unwrap();
                }
                for intent in &row.pending_edits {
                    let shared = self.is_shared(&row.workspace, &intent.file);
                    let other_worktrees = self.other_worktrees(&row.workspace, &intent.file);
                    if shared || !other_worktrees.is_empty() || self.view != View::Conflicts {
                        let (tone, mark) = if shared {
                            (warn, "shared intent")
                        } else {
                            (cyan, "intent")
                        };
                        writeln!(
                            out,
                            "      {tone}{mark}{tone:#}  {}  {muted}({}s ago){muted:#}{}",
                            intent.file,
                            intent.age_ms / 1000,
                            worktree_note(&other_worktrees, warn),
                        )
                        .unwrap();
                    }
                }
                for edit in &row.recent_edits {
                    let shared = self.is_shared(&row.workspace, &edit.file);
                    let other_worktrees = self.other_worktrees(&row.workspace, &edit.file);
                    if shared || !other_worktrees.is_empty() || self.view != View::Conflicts {
                        let (tone, mark) = if shared {
                            (warn, "shared")
                        } else {
                            (muted, "edited")
                        };
                        writeln!(
                            out,
                            "      {tone}{mark}{tone:#}  {}  {muted}({}s ago){muted:#}{}",
                            edit.file,
                            edit.age_ms / 1000,
                            worktree_note(&other_worktrees, warn),
                        )
                        .unwrap();
                    }
                }
            }
        }
        out
    }

    fn is_shared(&self, workspace: &Workspace, file: &str) -> bool {
        self.conflicts
            .binary_search_by(|g| (&g.workspace, g.file.as_str()).cmp(&(workspace, file)))
            .is_ok()
    }

    fn other_worktrees<'a>(&'a self, workspace: &Workspace, file: &str) -> Vec<&'a str> {
        let Some(repo_id) = workspace.repo_id.as_deref() else {
            return Vec::new();
        };
        let Ok(index) = self
            .worktree_overlaps
            .binary_search_by(|g| (g.repo_id.as_str(), g.file.as_str()).cmp(&(repo_id, file)))
        else {
            return Vec::new();
        };
        self.worktree_overlaps[index]
            .workspaces
            .iter()
            .filter(|other| other.id != workspace.id)
            .map(|other| other.name.as_str())
            .collect()
    }
}

fn worktree_note(others: &[&str], warn: Style) -> String {
    if others.is_empty() {
        String::new()
    } else {
        format!("  {warn}[also in {}]{warn:#}", others.join(", "))
    }
}
