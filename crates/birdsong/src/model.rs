// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! The public roster and internal batch shapes shared by readers and collectors.

use crate::event::{Phase, Session, Workspace};
use serde::{Deserialize, Serialize};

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

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Batch {
    pub(crate) baseline: bool,
    pub(crate) sequence: u64,
    pub(crate) at_ms: u64,
    pub(crate) rows: Vec<Row>,
    pub(crate) removed: Vec<(Workspace, Session)>,
}
