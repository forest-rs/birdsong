// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Public reporting format for adapters that run outside Birdsong.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::PathBuf;

use serde::Deserialize;

use super::{
    Event, Harness, MAX_FILE_BYTES, MAX_FILES, Phase, Session, read_input, relative_file,
    valid_file, workspace,
};
use crate::identity::Identity;
use crate::{Error, Result};

/// Only observations belong here. Birdsong derives identity, sharing policy and time.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReportV1 {
    version: u32,
    session_id: String,
    agent_id: Option<String>,
    cwd: PathBuf,
    phase: String,
    #[serde(default)]
    edits: Vec<String>,
}

pub(crate) fn report(
    identity: &Identity,
    host: Harness,
    reader: impl Read,
    share_files: bool,
) -> Result<Event> {
    let bytes = read_input(reader)?;
    // Serde also accepts positional arrays for structs. Require a named object.
    if bytes.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
        return Err(Error::invalid("Expected one JSON report object"));
    }
    let input: ReportV1 = serde_json::from_slice(&bytes).map_err(|_| {
        Error::invalid(
            "Expected version, session_id, cwd and phase. Only agent_id and edits are optional.",
        )
    })?;
    if input.version != 1 {
        return Err(Error::invalid("Unsupported report version. Use version 1."));
    }
    let phase = Phase::deserialize(serde_json::Value::String(input.phase))
        .map_err(|_| Error::invalid("Unsupported phase. See birdsong report --help."))?;
    if input.session_id.trim().is_empty()
        || input
            .agent_id
            .as_ref()
            .is_some_and(|id| id.trim().is_empty())
    {
        return Err(Error::invalid("Session and agent IDs must be nonempty"));
    }
    if !input.cwd.is_absolute() {
        return Err(Error::invalid("Expected an absolute cwd"));
    }
    if input.edits.len() > MAX_FILES {
        return Err(Error::invalid("A report accepts at most 32 edits"));
    }
    if phase == Phase::Ended && !input.edits.is_empty() {
        return Err(Error::invalid("An ended session cannot report edits"));
    }
    let (workspace, root) = workspace(identity, &input.cwd)?;
    let mut edits = BTreeSet::new();
    for path in input.edits {
        if path.len() > MAX_FILE_BYTES || !valid_file(path.trim_start_matches("./")) {
            return Err(Error::invalid(
                "Expected a relative edit path of at most 512 bytes without parent components or control characters",
            ));
        }
        if share_files {
            let file = relative_file(&input.cwd, &root, &path).ok_or_else(|| {
                Error::invalid("An edit could not be resolved inside the workspace")
            })?;
            edits.insert(file);
        }
    }
    Ok(Event {
        tool: None,
        session: Session::new(identity, host, &input.session_id, input.agent_id.as_deref()),
        workspace,
        phase,
        files_enabled: share_files,
        edits: edits.into_iter().collect(),
        intents: Vec::new(),
        locks: None,
    })
}
