// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Normalize host events before they cross the process boundary.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::identity::Identity;
use crate::probe::{Probe, Reading, resolve_git_dirs};
use crate::{Error, Result};

mod report;
pub(crate) use report::report;

const MAX_FILE_BYTES: usize = 512;
const MAX_INPUT: u64 = 4 * 1024 * 1024;
pub(crate) const MAX_FILES: usize = 32;

#[derive(
    Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize, ValueEnum,
)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Host {
    Codex,
    Claude,
    Antigravity,
}

impl Host {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::Claude => "Claude",
            Self::Antigravity => "Antigravity",
        }
    }
}

/// Collector identity. Only built-in hosts have native hook and installation commands.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(untagged, try_from = "String")]
pub(crate) enum Harness {
    Builtin(Host),
    External(String),
}

impl FromStr for Harness {
    type Err = &'static str;

    fn from_str(name: &str) -> std::result::Result<Self, Self::Err> {
        if name.len() > 64
            || !name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
            || !name.bytes().all(|c| {
                c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'_' | b'.')
            })
        {
            return Err(
                "Use 1 to 64 lowercase ASCII letters, digits, '.', '_' or '-', starting with a letter",
            );
        }
        Ok(match Host::from_str(name, false) {
            Ok(host) => Self::Builtin(host),
            Err(_) => Self::External(name.to_owned()),
        })
    }
}

impl TryFrom<String> for Harness {
    type Error = &'static str;
    fn try_from(name: String) -> std::result::Result<Self, Self::Error> {
        name.parse()
    }
}

impl Harness {
    pub(crate) fn label(&self) -> &str {
        match self {
            Self::Builtin(host) => host.label(),
            Self::External(name) => name,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
pub(crate) struct Session {
    pub(crate) host: Harness,
    pub(crate) id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) agent: Option<String>,
}

impl Session {
    fn new(identity: &Identity, host: Harness, id: &str, agent: Option<&str>) -> Self {
        let name = match &host {
            Harness::Builtin(Host::Codex) => "codex",
            Harness::Builtin(Host::Claude) => "claude",
            Harness::Builtin(Host::Antigravity) => "antigravity",
            Harness::External(name) => name,
        };
        let actor = [name.as_bytes(), id.as_bytes()];
        let agent =
            agent.map(|child| identity.handle(b"agent", &[actor[0], actor[1], child.as_bytes()]));
        Self {
            id: identity.handle(b"session", &actor),
            host,
            agent,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
pub(crate) struct Workspace {
    pub(crate) name: String,
    pub(crate) id: String,
    /// Hashed shared Git common directory (`commondir`), linking sibling worktrees of one repo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) repo_id: Option<String>,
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

/// Only these categories cross the hook boundary. Raw tool names can contain
/// user-defined server names and other private identifiers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Tool {
    Shell,
    Read,
    Search,
    Edit,
    Web,
    Agent,
    Plan,
    Question,
    Integration,
    Other,
}

impl Tool {
    fn from_hook(event: &str, name: Option<&str>) -> Option<Self> {
        match event {
            "PreToolUse" | "PostToolUse" | "PostToolUseFailure" | "PermissionRequest"
            | "PermissionDenied" => {}
            _ => return None,
        }
        Some(match name? {
            "Bash" | "PowerShell" | "Shell" | "shell" | "shell_command" | "exec_command"
            | "run_command" | "write_stdin" => Self::Shell,
            "Read" | "read_file" | "view_file" | "view_file_outline" | "view_code_item" => {
                Self::Read
            }
            "Grep" | "Glob" | "grep_search" | "find_by_name" | "list_dir" => Self::Search,
            "Edit"
            | "Write"
            | "MultiEdit"
            | "NotebookEdit"
            | "apply_patch"
            | "edit_file"
            | "write_file"
            | "replace_file_content"
            | "multi_replace_file_content"
            | "write_to_file" => Self::Edit,
            "WebSearch" | "WebFetch" | "web_search" | "search_web" | "read_url_content" => {
                Self::Web
            }
            "Agent" | "Task" | "spawn_agent" | "wait_agent" => Self::Agent,
            "TodoWrite" | "update_plan" | "EnterPlanMode" | "ExitPlanMode" => Self::Plan,
            "AskUserQuestion" | "request_user_input" => Self::Question,
            n if n.starts_with("mcp__") => Self::Integration,
            _ => Self::Other,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Completion {
    pub(crate) tool: Tool,
    pub(crate) at_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Signal {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) tool: Option<Tool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) last_tool: Option<Completion>,
    pub(crate) phase: Phase,
    pub(crate) files_enabled: bool,
    /// Collector clock timestamp when the current phase began (survives same-phase refreshes).
    #[serde(default)]
    pub(crate) since_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LockSignal {
    /// Collector clock timestamp when the lock was first observed held.
    #[serde(default)]
    pub(crate) since_ms: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FacetKind {
    Session,
    Lock,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Facet {
    Session(Signal),
    Lock(LockSignal),
}

ruthere_wire::impl_wire_extension!(Facet);

impl ruthere::ExtensionFacet for Facet {
    type Kind = FacetKind;

    fn kind(&self) -> FacetKind {
        match self {
            Self::Session(_) => FacetKind::Session,
            Self::Lock(_) => FacetKind::Lock,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Event {
    /// Fixed category for a tool start, completion, failure or permission request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) tool: Option<Tool>,
    pub(crate) session: Session,
    pub(crate) workspace: Workspace,
    pub(crate) phase: Phase,
    pub(crate) files_enabled: bool,
    pub(crate) edits: Vec<String>,
    /// Files about to be edited (`PreToolUse` intent), cleared on completion.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) intents: Vec<String>,
    /// Opportunistically probed local workspace locks when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) locks: Option<Vec<Reading>>,
}

pub(crate) fn workspace(identity: &Identity, cwd: &Path) -> Result<(Workspace, PathBuf)> {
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
    let mut name = if name.is_empty() {
        "workspace".to_owned()
    } else {
        name
    };
    if let Some(device) = &identity.1 {
        name.truncate(
            name.char_indices()
                .nth(100 - device.len() - 3)
                .map_or(name.len(), |(i, _)| i),
        );
        name.push_str(" @ ");
        name.push_str(device);
    }
    let repo_id = resolve_git_dirs(root)
        .map(|(_, common)| identity.handle(b"repo", &[common.as_os_str().as_encoded_bytes()]));
    Ok((
        Workspace {
            name,
            id: identity.handle(b"workspace", &[root.as_os_str().as_encoded_bytes()]),
            repo_id,
        },
        root.to_owned(),
    ))
}

pub(crate) fn valid_file(file: &str) -> bool {
    !file.is_empty()
        && file.len() <= MAX_FILE_BYTES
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
        match ancestor.canonicalize() {
            Ok(full) => break full,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // A dangling symlink is not a deleted file. Its target is unknown.
                if ancestor.is_symlink() {
                    return None;
                }
            }
            Err(_) => return None,
        }
        tail.push(ancestor.file_name()?);
        ancestor = ancestor.parent()?;
    };
    full.extend(tail.into_iter().rev());
    let file = full.strip_prefix(root).ok()?.to_str()?;
    #[cfg(windows)]
    let normalized = file.replace('\\', "/");
    #[cfg(windows)]
    let file = normalized.as_str();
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

fn read_input(reader: impl Read) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(MAX_INPUT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_INPUT {
        return Err(Error::invalid("Input exceeds 4 MiB"));
    }
    Ok(bytes)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AntigravityToolCall {
    name: Option<String>,
    args: Option<serde_json::Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AntigravityInput {
    conversation_id: String,
    root_conversation_id: Option<String>,
    cwd: Option<PathBuf>,
    #[serde(default)]
    workspace_paths: Vec<PathBuf>,
    hook_event_name: String,
    tool_call: Option<AntigravityToolCall>,
    error: Option<String>,
    termination_reason: Option<String>,
}

fn antigravity_edit_paths(
    tool_call: Option<&AntigravityToolCall>,
    cwd: &Path,
    root: &Path,
) -> Vec<String> {
    let Some(call) = tool_call else {
        return Vec::new();
    };
    let Some(args) = call.args.as_ref() else {
        return Vec::new();
    };
    let mut files = BTreeSet::new();
    let mut add = |path: &str| {
        if files.len() < MAX_FILES
            && let Some(file) = relative_file(cwd, root, path)
        {
            files.insert(file);
        }
    };
    match call.name.as_deref() {
        Some("edit_file" | "write_file") => {
            if let Some(path) = args
                .get("Path")
                .or_else(|| args.get("path"))
                .and_then(|s| s.as_str())
            {
                add(path);
            }
        }
        Some("replace_file_content" | "multi_replace_file_content" | "write_to_file") => {
            if let Some(path) = args
                .get("TargetFile")
                .or_else(|| args.get("Path"))
                .or_else(|| args.get("target_file"))
                .or_else(|| args.get("path"))
                .and_then(|s| s.as_str())
            {
                add(path);
            }
        }
        _ => {}
    }
    files.into_iter().collect()
}

fn normalize_antigravity(
    identity: &Identity,
    bytes: &[u8],
    share_files: bool,
) -> Result<(Event, PathBuf, PathBuf)> {
    if bytes.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
        return Err(Error::invalid(
            "Expected an Antigravity hook object with conversationId, cwd and hookEventName",
        ));
    }
    let input: AntigravityInput = serde_json::from_slice(bytes).map_err(|_| {
        Error::invalid(
            "Expected an Antigravity hook object with conversationId, cwd and hookEventName",
        )
    })?;
    let cwd = input
        .cwd
        .filter(|path| !path.as_os_str().is_empty())
        .or_else(|| input.workspace_paths.into_iter().next())
        .ok_or_else(|| Error::invalid("Expected a nonempty conversationId and absolute cwd"))?;
    if input.conversation_id.trim().is_empty() || !cwd.is_absolute() {
        return Err(Error::invalid(
            "Expected a nonempty conversationId and absolute cwd",
        ));
    }
    let event = input.hook_event_name.as_str();
    let tool = Tool::from_hook(
        event,
        input
            .tool_call
            .as_ref()
            .and_then(|call| call.name.as_deref()),
    );
    let failed_tool = input
        .error
        .as_deref()
        .is_some_and(|message| !message.trim().is_empty());
    let phase = match event {
        "SessionStart" => Phase::Ready,
        "PreInvocation" | "PostInvocation" => Phase::Working,
        "PreToolUse" => match input.tool_call.as_ref().and_then(|c| c.name.as_deref()) {
            Some(
                "edit_file"
                | "write_file"
                | "replace_file_content"
                | "multi_replace_file_content"
                | "write_to_file",
            ) => Phase::Editing,
            Some(
                "read_file" | "view_file" | "view_file_outline" | "view_code_item" | "grep_search"
                | "find_by_name" | "list_dir",
            ) => Phase::Reading,
            _ => Phase::RunningTool,
        },
        "PostToolUse" if failed_tool => Phase::Failed,
        "PostToolUse" => Phase::Working,
        "Stop" => match input.termination_reason.as_deref() {
            Some("USER_CANCELED") => Phase::Interrupted,
            Some(
                "ERROR"
                | "MAX_INVOCATIONS"
                | "MAX_FORCED_INVOCATIONS"
                | "MAX_TOKEN_BUDGET_EXCEEDED",
            ) => Phase::Failed,
            _ => Phase::Idle,
        },
        _ => return Err(Error::invalid("Unsupported hook event")),
    };
    let (workspace, workspace_root) = workspace(identity, &cwd)?;
    let edits = if share_files && event == "PostToolUse" && !failed_tool {
        antigravity_edit_paths(input.tool_call.as_ref(), &cwd, &workspace_root)
    } else {
        Vec::new()
    };
    let intents = if share_files && event == "PreToolUse" {
        antigravity_edit_paths(input.tool_call.as_ref(), &cwd, &workspace_root)
    } else {
        Vec::new()
    };
    let root_id = input
        .root_conversation_id
        .as_deref()
        .filter(|id| !id.trim().is_empty())
        .unwrap_or(&input.conversation_id);
    let session = Session::new(
        identity,
        Harness::Builtin(Host::Antigravity),
        root_id,
        (root_id != input.conversation_id).then_some(input.conversation_id.as_str()),
    );
    Ok((
        Event {
            tool,
            session,
            workspace,
            phase,
            files_enabled: share_files,
            edits,
            intents,
            locks: None,
        },
        cwd,
        workspace_root,
    ))
}

fn normalize_inner(
    identity: &Identity,
    host: Host,
    reader: impl Read,
    share_files: bool,
) -> Result<(Event, PathBuf, PathBuf)> {
    let bytes = read_input(reader)?;
    if host == Host::Antigravity {
        return normalize_antigravity(identity, &bytes, share_files);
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
    let tool = Tool::from_hook(event, input.tool_name.as_deref());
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
    let (workspace, root) = workspace(identity, &input.cwd)?;
    let edits = if share_files && event == "PostToolUse" {
        edit_paths(&input, &root)
    } else {
        Vec::new()
    };
    let intents = if share_files && event == "PreToolUse" {
        edit_paths(&input, &root)
    } else {
        Vec::new()
    };
    let agent = if event == "SessionEnd" { None } else { child };
    let session = Session::new(identity, Harness::Builtin(host), &input.session_id, agent);
    Ok((
        Event {
            tool,
            session,
            workspace,
            phase,
            files_enabled: share_files,
            edits,
            intents,
            locks: None,
        },
        input.cwd,
        root,
    ))
}

#[cfg(test)]
pub(crate) fn normalize(
    identity: &Identity,
    host: Host,
    reader: impl Read,
    share_files: bool,
) -> Result<Event> {
    normalize_inner(identity, host, reader, share_files).map(|(event, _, _)| event)
}

/// Normalize a host hook event and attach a non-blocking local lock probe.
pub(crate) fn normalize_hook(
    identity: &Identity,
    host: Host,
    reader: impl Read,
    share_files: bool,
) -> Result<Event> {
    let (mut event, cwd, root) = normalize_inner(identity, host, reader, share_files)?;
    event.locks = Some(Probe::new(identity, &cwd, root).read());
    Ok(event)
}
