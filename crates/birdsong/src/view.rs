// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Shared selection and projection for terminal and JSON consumers.

use std::collections::BTreeMap;
use std::fmt::Write;
use std::path::PathBuf;

use clap::Args;
use clap::builder::styling::{AnsiColor, Style};
use serde::Serialize;

use crate::collector::Row;
use crate::event::{Harness, Host, Phase, Session, Workspace, relative_file, workspace};
use crate::{Error, Result};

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
}

#[derive(Serialize)]
struct Overlap {
    workspace: Workspace,
    file: String,
    sessions: Vec<Session>,
}

#[derive(Serialize)]
pub(crate) struct Roster {
    view: View,
    sessions: Vec<Row>,
    sessions_with_files_disabled: usize,
    conflicts: Vec<Overlap>,
}

impl Roster {
    pub(crate) fn select(mut sessions: Vec<Row>, view: View, file: Option<&str>) -> Self {
        let sessions_with_files_disabled = sessions.iter().filter(|s| !s.files_enabled).count();
        if let Some(file) = file {
            for row in &mut sessions {
                row.recent_edits.retain(|edit| edit.file == file);
            }
            sessions.retain(|row| !row.recent_edits.is_empty());
        }
        if view == View::Attention {
            sessions.retain(|row| matches!(row.phase, Phase::PermissionRequested | Phase::Failed));
        }
        let mut groups = BTreeMap::new();
        for row in &sessions {
            for edit in &row.recent_edits {
                groups
                    .entry((row.workspace.clone(), edit.file.clone()))
                    .or_insert_with(Vec::new)
                    .push(row.session.clone());
            }
        }
        let conflicts: Vec<_> = groups
            .into_iter()
            .filter(|(_, owners)| owners.len() > 1)
            .map(|((workspace, file), sessions)| Overlap {
                workspace,
                file,
                sessions,
            })
            .collect();
        if view == View::Conflicts {
            let participants: std::collections::BTreeSet<_> =
                conflicts.iter().flat_map(|group| &group.sessions).collect();
            sessions.retain(|row| participants.contains(&row.session));
        }
        Self {
            view,
            sessions,
            sessions_with_files_disabled,
            conflicts,
        }
    }

    pub(crate) fn render(&self, color: bool) -> String {
        let mut out = String::new();
        let style = |s: Style| if color { s } else { Style::new() };
        let heading = style(AnsiColor::Cyan.on_default().bold());
        let bold = style(Style::new().bold());
        let muted = style(Style::new().dimmed());
        let warn = style(AnsiColor::Yellow.on_default().bold());
        let shared_count = if self.conflicts.is_empty() {
            bold
        } else {
            warn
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
        };
        writeln!(
            out,
            "{heading}Birdsong{heading:#}  /  {bold}{title}{bold:#}    sessions {bold}{}{bold:#}    shared files {shared_count}{}{shared_count:#}",
            self.sessions.len(),
            self.conflicts.len()
        )
        .unwrap();
        if self.sessions.is_empty() {
            out.push_str(match self.view {
                View::Who => "No recent signals in this view.\n",
                View::Attention => "No reported failures or permission requests.\n",
                View::Conflicts => "No shared edits observed. File reporting is opt-in.\n",
            });
        }
        if self.sessions_with_files_disabled > 0 {
            writeln!(
                out,
                "Sessions with file reporting off in this scope: {}",
                self.sessions_with_files_disabled
            )
            .unwrap();
        }
        let mut previous = None;
        for row in &self.sessions {
            if previous != Some(&row.workspace) {
                writeln!(
                    out,
                    "\n{bold}{}{bold:#}  {muted}{}{muted:#}",
                    row.workspace.name,
                    &row.workspace.id[..8]
                )
                .unwrap();
                previous = Some(&row.workspace);
            }
            let attention = matches!(row.phase, Phase::PermissionRequested | Phase::Failed);
            let host = style(
                match row.session.host {
                    Harness::Builtin(Host::Codex) => AnsiColor::Cyan,
                    Harness::Builtin(Host::Claude) => AnsiColor::Magenta,
                    Harness::External(_) => AnsiColor::BrightBlue,
                }
                .on_default()
                .bold(),
            );
            let phase = style(match row.phase {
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
            writeln!(
                out,
                "  {phase}{}{phase:#} {host}{:<host_width$}{host:#} {muted}{:<17}{muted:#} {phase}{:<21}{phase:#} {muted}{:>4}s ago{muted:#}",
                if attention { "!" } else { "•" },
                row.session.host.label(),
                actor,
                row.phase.label(),
                row.age_ms / 1000
            )
            .unwrap();
            for edit in &row.recent_edits {
                let shared = self
                    .conflicts
                    .binary_search_by(|g| {
                        (&g.workspace, &g.file).cmp(&(&row.workspace, &edit.file))
                    })
                    .is_ok();
                if shared || self.view != View::Conflicts {
                    let (tone, mark) = if shared {
                        (warn, "shared")
                    } else {
                        (muted, "edited")
                    };
                    writeln!(
                        out,
                        "      {tone}{mark}{tone:#}  {}  {muted}({}s ago){muted:#}",
                        edit.file,
                        edit.age_ms / 1000
                    )
                    .unwrap();
                }
            }
        }
        out
    }
}
