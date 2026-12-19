// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Non-blocking local probes for workspace build locks, Git index locks and
//! linked worktree identity. Never executes subprocesses or exports local paths.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::event::{Harness, Workspace};

const MAX_GIT_POINTER_BYTES: u64 = 4096;

/// Workspace-scoped contention lock observed directly on the local filesystem.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LockKind {
    /// Cargo's advisory build directory lock in a profile directory.
    CargoBuild,
    /// Git's index lock file (`<git-dir>/index.lock`).
    GitIndex,
}

impl LockKind {
    /// All known lock kinds in deterministic order.
    pub(crate) const ALL: [Self; 2] = [Self::CargoBuild, Self::GitIndex];

    /// Short human-readable label for terminal views.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::CargoBuild => "cargo build lock",
            Self::GitIndex => "git index lock",
        }
    }

    /// The independent observation origin that asserts this lock kind.
    pub(crate) fn origin(self) -> ObservationOrigin {
        match self {
            Self::CargoBuild => ObservationOrigin::BuildLock,
            Self::GitIndex => ObservationOrigin::GitProbe,
        }
    }
}

/// Independent provenance for each entry stored in the `ruthere` presence store.
///
/// Separating hook self-reports from filesystem lock probes lets each source
/// maintain and retract its own facts without disturbing other origins.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ObservationOrigin {
    /// Self-reported lifecycle signal from a coding harness hook or `report`.
    Hook(Harness),
    /// Non-blocking advisory lock probe against Cargo's build directory.
    BuildLock,
    /// Filesystem probe against a Git worktree's `index.lock`.
    GitProbe,
}

impl ObservationOrigin {
    /// Short label for terminal views.
    pub(crate) fn label(&self) -> &str {
        match self {
            Self::Hook(harness) => harness.label(),
            Self::BuildLock => "cargo lock",
            Self::GitProbe => "git probe",
        }
    }
}

/// A Cargo target directory is identified only by its keyed pseudonym.
/// A Git index is already uniquely scoped by the worktree.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LockId {
    CargoBuild(String),
    GitIndex,
}

impl LockId {
    pub(crate) fn kind(&self) -> LockKind {
        match self {
            Self::CargoBuild(_) => LockKind::CargoBuild,
            Self::GitIndex => LockKind::GitIndex,
        }
    }

    pub(crate) fn target_id(&self) -> Option<&str> {
        match self {
            Self::CargoBuild(target) => Some(target),
            Self::GitIndex => None,
        }
    }
}

/// Absence of a reading means unknown. Only a successful check can clear a lock.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Reading {
    pub(crate) id: LockId,
    pub(crate) held: bool,
}

/// Privacy-preserving snapshot of active locks observed for one workspace.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LockObservation {
    /// The hashed workspace identity being observed.
    pub(crate) workspace: Workspace,
    /// Each reading applies only to its own lock identity.
    pub(crate) locks: Vec<Reading>,
}

// Opening a FIFO can block before try_lock_shared ever gets a chance to run.
// Reject special files before opening and check the actual descriptor too.
fn open_regular(path: &Path) -> io::Result<File> {
    if !path.symlink_metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut options = File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_NOCTTY);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(file)
}

fn read_small_text(path: &Path) -> Option<String> {
    let file = open_regular(path).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_GIT_POINTER_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_GIT_POINTER_BYTES {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// Resolve `(git_dir, common_git_dir)` for a regular repository or linked Git worktree.
///
/// For a normal repository, both paths equal the canonical `<root>/.git` directory.
/// For a linked worktree where `<root>/.git` is a `gitdir: ...` file, `git_dir` is
/// the worktree's private metadata directory (where its `index.lock` lives) and
/// `common_git_dir` is the shared repository `.git` directory referenced by `commondir`.
pub(crate) fn resolve_git_dirs(root: &Path) -> Option<(PathBuf, PathBuf)> {
    let dot_git = root.join(".git");
    if dot_git.is_dir() {
        let canonical = dot_git.canonicalize().ok()?;
        return Some((canonical.clone(), canonical));
    }
    if !dot_git.is_file() {
        return None;
    }
    let content = read_small_text(&dot_git)?;
    let first_line = content.lines().next()?.trim_end_matches('\r');
    let raw = first_line.strip_prefix("gitdir:")?.trim();
    if raw.is_empty() {
        return None;
    }
    let candidate = Path::new(raw);
    let resolved = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        root.join(candidate)
    };
    let git_dir = resolved.canonicalize().ok()?;
    if !git_dir.is_dir() {
        return None;
    }
    let common_git_dir = read_small_text(&git_dir.join("commondir"))
        .and_then(|text| {
            let rel = text.lines().next()?.trim();
            if rel.is_empty() {
                return None;
            }
            let target = Path::new(rel);
            let joined = if target.is_absolute() {
                target.to_path_buf()
            } else {
                git_dir.join(target)
            };
            joined.canonicalize().ok().filter(|p| p.is_dir())
        })
        .unwrap_or_else(|| git_dir.clone());
    Some((git_dir, common_git_dir))
}
