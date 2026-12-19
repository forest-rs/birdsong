// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Stable pseudonyms shared by clients of one collector home.

#[cfg(unix)]
use std::fs;
use std::fs::File;
#[cfg(unix)]
use std::io::Write;
use std::io::{self, Read};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use crate::Code;
use crate::{Error, Result};

#[cfg(unix)]
const KEY_FILE: &str = "identity.key";

pub(crate) struct Identity([u8; 32], pub(crate) Option<String>);

impl Identity {
    #[cfg(test)]
    pub(crate) const TEST: Self = Self([42; 32], None);

    #[cfg(unix)]
    pub(crate) fn read(home: &Path) -> Result<Option<Self>> {
        Ok(Self::read_key(home, KEY_FILE)?.map(|key| Self(key, None)))
    }

    pub(crate) fn read_key(home: &Path, name: &str) -> Result<Option<[u8; 32]>> {
        let path = home.join(name);
        let meta = match path.symlink_metadata() {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        let dir = home.symlink_metadata()?;
        #[cfg(unix)]
        let shared = (dir.permissions().mode() | meta.permissions().mode()) & 0o077 != 0;
        #[cfg(not(unix))]
        let shared = false;
        if !dir.is_dir() || !meta.is_file() || shared || meta.len() != 32 {
            return Err(Error::new(
                Code::IdentityKey,
                format!("Expected a private directory and a private 32-byte {name} file."),
            ));
        }
        let mut key = [0; 32];
        File::open(path)?.read_exact(&mut key)?;
        Ok(Some(key))
    }

    /// Only call under the collector lock. Clients never create or replace a key.
    #[cfg(unix)]
    pub(crate) fn initialize(home: &Path) -> Result<Self> {
        Ok(Self(Self::initialize_key(home, KEY_FILE)?, None))
    }

    #[cfg(unix)]
    pub(crate) fn initialize_key(home: &Path, name: &str) -> Result<[u8; 32]> {
        if let Some(id) = Self::read_key(home, name)? {
            return Ok(id);
        }
        let mut key = [0; 32];
        File::open("/dev/urandom")?.read_exact(&mut key)?;
        Self::write_private(home, name, &key)?;
        Ok(key)
    }

    /// Publish complete credentials under the collector lock.
    #[cfg(unix)]
    pub(crate) fn write_private(home: &Path, name: &str, bytes: &[u8]) -> Result<()> {
        let temp = home.join(format!(".{name}-{}.tmp", std::process::id()));
        let mut file = File::options()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&temp)?;
        // Publish the complete file atomically before accepting any connections.
        let written = (|| {
            file.write_all(bytes)?;
            file.sync_all()?;
            fs::rename(&temp, home.join(name))
        })();
        if let Err(e) = written {
            let _ = fs::remove_file(&temp);
            return Err(e.into());
        }
        Ok(())
    }

    #[cfg(feature = "lan")]
    pub(crate) fn for_device(key: &[u8; 32], device: &str) -> Self {
        let mut h = blake3::Hasher::new_keyed(key);
        h.update(b"birdsong/device/v1\0");
        h.update(device.as_bytes());
        Self(*h.finalize().as_bytes(), Some(device.to_owned()))
    }

    /// The v1 encoding uses a fixed prefix and length-prefixed byte strings.
    /// Keep the existing 16-character lowercase CLI and socket representation.
    pub(crate) fn handle(&self, domain: &[u8], parts: &[&[u8]]) -> String {
        let mut h = blake3::Hasher::new_keyed(&self.0);
        h.update(b"birdsong/identity/v1\0");
        for field in std::iter::once(domain).chain(parts.iter().copied()) {
            h.update(&(field.len() as u64).to_le_bytes());
            h.update(field);
        }
        h.finalize().to_hex()[..16].to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frozen_v1_handles() {
        let key = Identity::TEST;
        let session = key.handle(b"session", &[b"codex", b"run-42"]);
        assert_ne!(session, key.handle(b"session", &[b"code", b"xrun-42"]));
        assert_ne!(session, key.handle(b"agent", &[b"codex", b"run-42"]));
        assert_ne!(
            session,
            Identity([43; 32], None).handle(b"session", &[b"codex", b"run-42"])
        );
        let workspace = key.handle(b"workspace", &[b"/work/forest"]);
        let agent = key.handle(b"agent", &[b"codex", b"run-42", b"child"]);
        assert_eq!(session, "b1c226fa4171bf61");
        assert_eq!(workspace, "13fb53e2e66ed596");
        assert_eq!(agent, "77689fca409a5834");
    }
}
