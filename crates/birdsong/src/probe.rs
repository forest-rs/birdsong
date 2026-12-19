// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Non-blocking local probes for workspace build locks, Git index locks and
//! linked worktree identity. Never executes subprocesses or exports local paths.

use std::ffi::OsStr;
use std::fs::{self, File, TryLockError};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::event::{Harness, Workspace};
use crate::identity::Identity;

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

fn cargo_target_dir(cwd: &Path, root: &Path, target_dir_env: Option<&OsStr>) -> Option<PathBuf> {
    let mut cargo_root = None;
    for dir in cwd.ancestors() {
        if dir.join("Cargo.toml").is_file() {
            cargo_root = Some(dir);
        }
        if dir == root {
            break;
        }
    }
    let cargo_root = cargo_root.or_else(|| root.join("Cargo.toml").is_file().then_some(root))?;
    let target_dir = match target_dir_env.filter(|v| !v.is_empty()) {
        Some(value) => {
            let path = Path::new(value);
            if path.is_absolute() {
                path.to_path_buf()
            } else {
                cwd.join(path)
            }
        }
        None => cargo_root.join("target"),
    };
    Some(target_dir)
}

// A target may include artifacts from multiple Cargo versions. A shared
// compatibility lock is not evidence of a build. Check for exclusive locks.
fn cargo_build_held(target: &Path) -> Option<bool> {
    let mut clear = Some(false);
    for profile in ["debug", "release"] {
        let dir = target.join(profile);
        for name in [".cargo-build-lock", ".cargo-artifact-lock", ".cargo-lock"] {
            match is_cargo_lock_held(&dir.join(name)) {
                Some(true) => return Some(true),
                None => clear = None,
                Some(false) => {}
            }
        }
    }
    clear
}

fn is_cargo_lock_held(path: &Path) -> Option<bool> {
    let file = match open_regular(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Some(false),
        Err(_) => return None,
    };
    match file.try_lock_shared() {
        Ok(()) => Some(false),
        Err(TryLockError::WouldBlock) => Some(true),
        Err(_) => None,
    }
}

fn git_index_locked(git_dir: &Path) -> Option<bool> {
    match fs::symlink_metadata(git_dir.join("index.lock")) {
        Ok(meta) => meta.is_file().then_some(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Some(false),
        Err(_) => None,
    }
}

/// Resolve local paths once. Only keyed identities and observations leave this type.
pub(crate) struct Probe {
    cargo: Option<(PathBuf, LockId)>,
    root: PathBuf,
}

impl Probe {
    pub(crate) fn new(identity: &Identity, cwd: &Path, root: PathBuf) -> Self {
        let target = std::env::var_os("CARGO_TARGET_DIR");
        // Hooks may supply a symlinked cwd while the collector uses the
        // canonical checkout. Stop walking at the same root in either case.
        let cargo = cwd
            .canonicalize()
            .ok()
            .filter(|dir| dir.starts_with(&root))
            .and_then(|dir| cargo_target_dir(&dir, &root, target.as_deref()))
            .map(|path| {
                let path = path.canonicalize().unwrap_or(path);
                let id = identity.handle(b"cargo-target", &[path.as_os_str().as_encoded_bytes()]);
                (path, LockId::CargoBuild(id))
            });
        Self { cargo, root }
    }

    pub(crate) fn read(&self) -> Vec<Reading> {
        let mut readings = Vec::new();
        if let Some((target, id)) = &self.cargo
            && let Some(held) = cargo_build_held(target)
        {
            readings.push(Reading {
                id: id.clone(),
                held,
            });
        }
        if let Some((dir, _)) = resolve_git_dirs(&self.root)
            && let Some(held) = git_index_locked(&dir)
        {
            readings.push(Reading {
                id: LockId::GitIndex,
                held,
            });
        }
        readings
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "bs-probe-{tag}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn cargo_build_lock_probe_detects_exclusive_lock_and_immediate_release() {
        let dir = TempDir::new("cargo-lock");
        let target = dir.0.join("target");
        fs::create_dir_all(&target).unwrap();
        let lock_path = target.join(".cargo-lock");

        // Missing lock file is not held.
        assert_eq!(is_cargo_lock_held(&lock_path), Some(false));

        // Present but unlocked file is not held.
        let holder = File::options()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        assert_eq!(is_cargo_lock_held(&lock_path), Some(false));

        // Exclusive lock simulates an active Cargo build.
        holder.lock().unwrap();
        assert_eq!(is_cargo_lock_held(&lock_path), Some(true));

        // Releasing the exclusive lock immediately clears the probe.
        holder.unlock().unwrap();
        drop(holder);
        assert_eq!(is_cargo_lock_held(&lock_path), Some(false));
    }

    #[test]
    fn cargo_lock_path_finds_outermost_workspace_and_respects_target_dir_override() {
        let dir = TempDir::new("cargo-path");
        let root = dir.0.canonicalize().unwrap();
        let nested = root.join("crates/sub");
        fs::create_dir_all(&nested).unwrap();

        // Non-Rust workspace returns None even if CARGO_TARGET_DIR is set.
        assert_eq!(
            cargo_target_dir(&nested, &root, Some(OsStr::new("/tmp/custom-target"))),
            None
        );

        fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
        fs::write(nested.join("Cargo.toml"), "[package]\nname = \"sub\"\n").unwrap();

        assert_eq!(
            cargo_target_dir(&nested, &root, None),
            Some(root.join("target"))
        );
        assert_eq!(
            cargo_target_dir(&nested, &root, Some(OsStr::new("custom-target"))),
            Some(nested.join("custom-target"))
        );
        assert_eq!(
            cargo_target_dir(&nested, &root, Some(OsStr::new("/tmp/shared-target"))),
            Some(PathBuf::from("/tmp/shared-target"))
        );
    }

    #[test]
    fn linked_git_worktree_resolves_shared_common_dir_and_private_index_lock() {
        let dir = TempDir::new("worktree");
        let main_repo = dir.0.join("main");
        let linked = dir.0.join("feature-wt");
        let common_git = main_repo.join(".git");
        let wt_git = common_git.join("worktrees/feature-wt");

        fs::create_dir_all(&wt_git).unwrap();
        fs::create_dir_all(&linked).unwrap();
        fs::write(
            linked.join(".git"),
            format!("gitdir: {}\n", wt_git.display()),
        )
        .unwrap();
        fs::write(wt_git.join("commondir"), "../..\n").unwrap();

        let (main_dir, main_common) = resolve_git_dirs(&main_repo).unwrap();
        let (wt_dir, wt_common) = resolve_git_dirs(&linked).unwrap();

        assert_eq!(main_dir, main_common);
        assert_ne!(main_dir, wt_dir);
        assert_eq!(main_common, wt_common);

        // Index lock in the linked worktree does not falsely lock the main checkout.
        assert_eq!(git_index_locked(&main_dir), Some(false));
        assert_eq!(git_index_locked(&wt_dir), Some(false));
        fs::write(wt_dir.join("index.lock"), b"").unwrap();
        assert_eq!(git_index_locked(&main_dir), Some(false));
        assert_eq!(git_index_locked(&wt_dir), Some(true));
    }
}
