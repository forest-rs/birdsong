// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! The public roster and internal batch shapes shared by readers and collectors.

use crate::event::{Completion, Phase, Session, Tool, Workspace};
use crate::probe::{LockId, LockKind, ObservationOrigin};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Edit {
    pub(crate) file: String,
    pub(crate) age_ms: u64,
}

/// A completed tool, aged independently of later turn-stop notifications.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(crate) struct RecentTool {
    pub(crate) tool: Tool,
    pub(crate) age_ms: u64,
}

impl Completion {
    pub(crate) fn recent(self, now: u64) -> RecentTool {
        RecentTool {
            tool: self.tool,
            age_ms: now.saturating_sub(self.at_ms),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Row {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) tool: Option<Tool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) last_tool: Option<RecentTool>,
    pub(crate) workspace: Workspace,
    pub(crate) session: Session,
    pub(crate) phase: Phase,
    pub(crate) age_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) phase_age_ms: Option<u64>,
    pub(crate) expires_in_ms: u64,
    pub(crate) files_enabled: bool,
    pub(crate) recent_edits: Vec<Edit>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) pending_edits: Vec<Edit>,
}

/// Active build or Git lock observed for a workspace.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ActiveLock {
    pub(crate) workspace: Workspace,
    pub(crate) id: LockId,
    pub(crate) origin: ObservationOrigin,
    /// Duration since the lock was first observed held.
    pub(crate) held_ms: u64,
    /// Duration since the latest probe confirmed the lock.
    pub(crate) age_ms: u64,
    pub(crate) expires_in_ms: u64,
}

/// Combined one-shot snapshot returned by `Request::Roster`.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct RosterSnapshot {
    pub(crate) rows: Vec<Row>,
    #[serde(default)]
    pub(crate) locks: Vec<ActiveLock>,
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
    #[serde(default)]
    pub(crate) locks: usize,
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

/// Confirmation returned by `Request::Observe`.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct ObserveReceipt {
    pub(crate) workspace: Workspace,
    pub(crate) locks: Vec<LockKind>,
    pub(crate) checked: Vec<LockKind>,
    pub(crate) sequence: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Batch {
    pub(crate) baseline: bool,
    pub(crate) sequence: u64,
    pub(crate) at_ms: u64,
    pub(crate) rows: Vec<Row>,
    pub(crate) removed: Vec<(Workspace, Session)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) locks: Vec<ActiveLock>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) removed_locks: Vec<(Workspace, LockId)>,
}
