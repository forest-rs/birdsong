// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Antigravity loads a local bundle directly. Its configuration stays read-only.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::Installation;
use crate::{Code, Error, Result};

const FILES: [&str; 3] = ["plugin.json", "hooks.json", "skills/roster/SKILL.md"];

fn config_dir() -> Result<PathBuf> {
    let missing = || Error::new(Code::HostMissing, "Antigravity config directory not found");
    let dir = std::env::home_dir()
        .filter(|p| p.is_absolute())
        .ok_or_else(missing)?
        .join(".gemini/config");
    if !directory(&dir)? {
        return Err(missing());
    }
    Ok(dir)
}

// Never follow a link into another plugin or another user's files.
fn directory(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(meta) if meta.is_dir() => Ok(true),
        Ok(_) => Err(Error::new(
            Code::HostError,
            "Expected a regular Antigravity plugin directory",
        )),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn validate(dir: &Path) -> Result<()> {
    let invalid = || {
        Error::new(
            Code::HostOutput,
            "Incomplete or invalid Antigravity Birdsong bundle",
        )
    };
    if !directory(&dir.join("skills"))?
        || !directory(&dir.join("skills/roster"))?
        || !FILES
            .iter()
            .all(|rel| dir.join(rel).symlink_metadata().is_ok_and(|m| m.is_file()))
    {
        return Err(invalid());
    }
    let manifest: Value =
        serde_json::from_slice(&fs::read(dir.join("plugin.json"))?).map_err(|_| invalid())?;
    let hooks: Value =
        serde_json::from_slice(&fs::read(dir.join("hooks.json"))?).map_err(|_| invalid())?;
    if manifest["name"] != "birdsong" || !hooks["birdsong"].is_object() {
        return Err(invalid());
    }
    Ok(())
}

pub(super) fn state() -> Result<Installation> {
    let config = config_dir()?;
    let plugins = config.join("plugins");
    let dir = plugins.join("birdsong");
    if !directory(&plugins)? || !directory(&dir)? || !dir.join("plugin.json").try_exists()? {
        return Ok(Installation::Absent);
    }
    validate(&dir)?;
    let path = config.join("config.json");
    if path.try_exists()? {
        let settings: Value = serde_json::from_slice(&fs::read(path)?).map_err(|_| {
            Error::new(
                Code::HostOutput,
                "Cannot read Antigravity plugin settings in config.json",
            )
        })?;
        if settings["plugins"]["birdsong"]["enabled"] == false {
            return Ok(Installation::Disabled);
        }
    }
    Ok(Installation::Enabled)
}

pub(super) fn install(source: Option<&Path>) -> Result<()> {
    let src = source
        .unwrap_or(Path::new("."))
        .join("plugins/antigravity/birdsong");
    validate(&src).map_err(|_| {
        Error::new(
            Code::MarketplaceMissing,
            "Pass --source DIR pointing to an extracted Birdsong release or checkout.",
        )
    })?;
    let plugins = config_dir()?.join("plugins");
    if !directory(&plugins)? {
        fs::create_dir(&plugins)?;
    }
    let dest = plugins.join("birdsong");
    if directory(&dest)? {
        return Err(Error::new(
            Code::HostError,
            "Review the existing Antigravity birdsong directory before installing",
        ));
    }
    // Publish a complete bundle. Never copy into an existing installation.
    let stage = plugins.join(format!(".birdsong-{}", std::process::id()));
    fs::create_dir(&stage)?;
    let result = (|| {
        fs::create_dir_all(stage.join("skills/roster"))?;
        for rel in FILES {
            fs::copy(src.join(rel), stage.join(rel))?;
        }
        fs::rename(&stage, dest)
    })();
    if let Err(e) = result {
        let _ = fs::remove_dir_all(stage);
        return Err(e.into());
    }
    Ok(())
}

pub(super) fn uninstall() -> Result<()> {
    let plugins = config_dir()?.join("plugins");
    let dir = plugins.join("birdsong");
    if !directory(&plugins)? || !directory(&dir)? {
        return Ok(());
    }
    validate(&dir)?;
    for rel in FILES {
        fs::remove_file(dir.join(rel))?;
    }
    for path in [dir.join("skills/roster"), dir.join("skills"), dir] {
        match fs::remove_dir(path) {
            Err(e) if e.kind() == ErrorKind::DirectoryNotEmpty => break,
            result => result?,
        }
    }
    Ok(())
}
