// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Normalize host events before they cross the process boundary.

use std::collections::BTreeSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::{Error, Result};

const MAX_INPUT: u64 = 4 * 1024 * 1024;
pub(crate) const MAX_FILES: usize = 32;

#[derive(
    Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize, ValueEnum,
)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Host {
    Codex,
    Claude,
}

impl Host {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::Claude => "Claude",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
pub(crate) struct Session {
    pub(crate) host: Host,
    pub(crate) id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) agent: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
pub(crate) struct Workspace {
    pub(crate) name: String,
    pub(crate) id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Phase {
    Ready,
    Working,
    Reading,
    Editing,
    RunningTool,
    PermissionRequested,
    Idle,
    Interrupted,
    Failed,
    Ended,
}

impl Phase {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Working => "working",
            Self::Reading => "reading",
            Self::Editing => "editing",
            Self::RunningTool => "using tool",
            Self::PermissionRequested => "permission requested",
            Self::Idle => "idle",
            Self::Interrupted => "interrupted",
            Self::Failed => "failed",
            Self::Ended => "ended",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Signal {
    pub(crate) phase: Phase,
    pub(crate) files_enabled: bool,
}

impl ruthere::ExtensionFacet for Signal {
    type Kind = ();
    fn kind(&self) {}
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Event {
    pub(crate) session: Session,
    pub(crate) workspace: Workspace,
    pub(crate) phase: Phase,
    pub(crate) files_enabled: bool,
    pub(crate) edits: Vec<String>,
}

// Local correlation handles only. No host session IDs or absolute paths on the socket.
fn handle(value: impl Hash) -> String {
    let mut h = DefaultHasher::new();
    value.hash(&mut h);
    format!("{:016x}", h.finish())
}

pub(crate) fn workspace(cwd: &Path) -> Result<(Workspace, PathBuf)> {
    let cwd = cwd
        .canonicalize()
        .map_err(|_| Error::invalid("Cannot resolve workspace directory"))?;
    if !cwd.is_dir() {
        return Err(Error::invalid("Expected a workspace directory"));
    }
    let root = cwd
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .unwrap_or(&cwd);
    let name = root.file_name().unwrap_or_default().to_string_lossy();
    let name: String = name.chars().filter(|c| !c.is_control()).take(100).collect();
    Ok((
        Workspace {
            name: if name.is_empty() {
                "workspace".into()
            } else {
                name
            },
            id: handle(root),
        },
        root.to_owned(),
    ))
}

pub(crate) fn valid_file(file: &str) -> bool {
    !file.is_empty()
        && file.len() <= 512
        && !file.chars().any(char::is_control)
        && Path::new(file)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
}

// Resolve existing parents for symlinks and allow missing targets after deletes.
pub(crate) fn relative_file(cwd: &Path, root: &Path, path: &str) -> Option<String> {
    let joined = cwd.join(path);
    let mut ancestor = joined.as_path();
    let mut tail = Vec::new();
    let mut full = loop {
        if let Ok(full) = ancestor.canonicalize() {
            break full;
        }
        tail.push(ancestor.file_name()?);
        ancestor = ancestor.parent()?;
    };
    full.extend(tail.into_iter().rev());
    let file = full.strip_prefix(root).ok()?.to_str()?;
    valid_file(file).then(|| file.to_owned())
}

#[derive(Deserialize)]
struct Input {
    session_id: String,
    #[serde(default)]
    agent_id: Option<String>,
    cwd: PathBuf,
    hook_event_name: String,
    tool_name: Option<String>,
    tool_input: Option<serde_json::Value>,
}

fn edit_paths(input: &Input, root: &Path) -> Vec<String> {
    let Some(tool) = input.tool_input.as_ref() else {
        return Vec::new();
    };
    let mut files = BTreeSet::new();
    let mut add = |path: &str| {
        if files.len() < MAX_FILES
            && let Some(file) = relative_file(&input.cwd, root, path)
        {
            files.insert(file);
        }
    };
    match input.tool_name.as_deref() {
        Some("Edit" | "Write" | "MultiEdit" | "NotebookEdit") => {
            if let Some(path) = tool
                .get("file_path")
                .or_else(|| tool.get("notebook_path"))
                .and_then(|s| s.as_str())
            {
                add(path);
            }
        }
        Some("apply_patch") => {
            let patch = tool.get("command").and_then(|s| s.as_str()).unwrap_or("");
            for line in patch.lines() {
                for header in [
                    "*** Add File: ",
                    "*** Update File: ",
                    "*** Delete File: ",
                    "*** Move to: ",
                ] {
                    if let Some(path) = line.strip_prefix(header) {
                        add(path);
                    }
                }
            }
        }
        _ => {}
    }
    files.into_iter().collect()
}

pub(crate) fn normalize(host: Host, reader: impl Read, share_files: bool) -> Result<Event> {
    let mut bytes = Vec::new();
    reader.take(MAX_INPUT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_INPUT {
        return Err(Error::invalid("Hook input exceeds 4 MiB"));
    }
    let input: Input = serde_json::from_slice(&bytes).map_err(|_| {
        Error::invalid("Expected a host hook object with session_id, cwd and hook_event_name")
    })?;
    if input.session_id.trim().is_empty() || !input.cwd.is_absolute() {
        return Err(Error::invalid(
            "Expected a nonempty session_id and absolute cwd",
        ));
    }
    let event = input.hook_event_name.as_str();
    let phase = match event {
        "SessionStart" => Phase::Ready,
        "UserPromptSubmit" | "SubagentStart" | "PostToolUse" => Phase::Working,
        "PreToolUse" => match input.tool_name.as_deref() {
            Some("Edit" | "Write" | "MultiEdit" | "NotebookEdit" | "apply_patch") => Phase::Editing,
            Some("Read" | "Grep" | "Glob") => Phase::Reading,
            _ => Phase::RunningTool,
        },
        "PermissionRequest" => Phase::PermissionRequested,
        "Stop" => Phase::Idle,
        "Interrupt" => Phase::Interrupted,
        "PostToolUseFailure" | "StopFailure" | "PermissionDenied" => Phase::Failed,
        "SessionEnd" | "SubagentStop" => Phase::Ended,
        _ => return Err(Error::invalid("Unsupported hook event")),
    };
    let child = input.agent_id.as_deref().filter(|id| !id.is_empty());
    if matches!(event, "SubagentStart" | "SubagentStop") && child.is_none() {
        return Err(Error::invalid("Subagent event requires agent_id"));
    }
    let (workspace, root) = workspace(&input.cwd)?;
    let edits = if share_files && event == "PostToolUse" {
        edit_paths(&input, &root)
    } else {
        Vec::new()
    };
    let session = Session {
        host,
        id: handle((host, input.session_id)),
        agent: if event == "SessionEnd" {
            None
        } else {
            child.map(handle)
        },
    };
    Ok(Event {
        session,
        workspace,
        phase,
        files_enabled: share_files,
        edits,
    })
}
