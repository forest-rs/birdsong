// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Shared selection and projection for terminal and JSON consumers.

use std::collections::BTreeMap;
use std::fmt::Write;
use std::path::PathBuf;

use clap::Args;
use serde::Serialize;

use crate::collector::Row;
use crate::event::{Phase, Session, Workspace, relative_file, workspace};
use crate::ipc::{Request, Response, call};
use crate::{Error, Result};

#[derive(Args, Debug)]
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
    pub(crate) fn resolve(self) -> Result<Selection> {
        if self.repo.is_none() && self.file.is_none() {
            return Ok(Selection::default());
        }
        let dir = self.repo.unwrap_or_else(|| PathBuf::from("."));
        let (project, root) = workspace(&dir)?;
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
    pub(crate) fn fetch(home: &std::path::Path, view: View, selection: &Selection) -> Result<Self> {
        let Response::Roster(rows) = call(home, Request::Roster(selection.workspace.clone()))?
        else {
            return Err(Error::invalid("Expected a roster"));
        };
        Ok(Self::select(rows, view, selection.file.as_deref()))
    }

    fn select(mut sessions: Vec<Row>, view: View, file: Option<&str>) -> Self {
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
        let (bold, accent, warn, end) = if color {
            ("\x1b[1m", "\x1b[36m", "\x1b[33m", "\x1b[0m")
        } else {
            ("", "", "", "")
        };
        let title = match self.view {
            View::Who => "Roster",
            View::Attention => "Attention",
            View::Conflicts => "Recent overlap",
        };
        writeln!(
            out,
            "{bold}Birdsong  /  {title}{end}    sessions {}    shared files {}",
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
                    "\n{bold}{}{end}  {}",
                    row.workspace.name,
                    &row.workspace.id[..8]
                )
                .unwrap();
                previous = Some(&row.workspace);
            }
            let attention = matches!(row.phase, Phase::PermissionRequested | Phase::Failed);
            let tone = if attention { warn } else { accent };
            let actor = if let Some(agent) = &row.session.agent {
                format!("{}/{}", &row.session.id[..8], &agent[..8])
            } else {
                row.session.id[..8].to_string()
            };
            writeln!(
                out,
                "  {tone}{}{end} {:<7} {:<17} {:<21} {:>4}s ago",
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
                    let mark = if shared {
                        format!("{warn}shared{end}")
                    } else {
                        "edited".into()
                    };
                    writeln!(
                        out,
                        "      {mark}  {}  ({}s ago)",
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
