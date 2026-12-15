// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Delegate plugin changes to host CLIs. Only the host can approve hooks.

use std::env;
use std::io::{self, Write};
use std::path::Path;
use std::process::Command;

use clap::{Args, Subcommand};
use serde::Serialize;
use serde_json::{Value, json};

use crate::event::Host;
use crate::ipc::{self, Request, Response};
use crate::{Error, Result, emit};

const MARKET: &str = "birdsong-local";
const ID: &str = "birdsong@birdsong-local";
const HOSTS: [Host; 2] = [Host::Codex, Host::Claude];

#[derive(Args)]
#[group(required = true, multiple = false)]
pub(crate) struct Targets {
    /// Host to manage.
    host: Option<Host>,
    /// Manage every supported host CLI found on PATH.
    #[arg(long)]
    all: bool,
}

#[derive(Subcommand)]
pub(crate) enum Plugins {
    /// Show user installation and enablement for each supported host.
    List,
}

impl Host {
    fn executable(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
        }
    }

    fn run(self, args: &[&str]) -> Result<Vec<u8>> {
        let cli = self.executable();
        let output = Command::new(cli).args(args).output().map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                Error::new("host_missing", format!("{cli} not found on PATH"))
            } else {
                Error::new("host_error", format!("Cannot run {cli} ({e})"))
            }
        })?;
        if !output.status.success() {
            return Err(Error::new(
                "host_error",
                format!(
                    "Host command failed ({}). Run '{} {}' for details.",
                    output.status,
                    cli,
                    args.join(" ")
                ),
            ));
        }
        Ok(output.stdout)
    }

    fn list(self, marketplaces: bool) -> Result<Vec<Value>> {
        let args: &[&str] = if marketplaces {
            &["plugin", "marketplace", "list", "--json"]
        } else {
            &["plugin", "list", "--json"]
        };
        let invalid = || {
            Error::new(
                "host_output",
                format!(
                    "Unexpected output from '{} {}'. Check your CLI version.",
                    self.executable(),
                    args.join(" ")
                ),
            )
        };
        let mut data: Value = serde_json::from_slice(&self.run(args)?).map_err(|_| invalid())?;
        if self == Self::Codex {
            let key = if marketplaces {
                "marketplaces"
            } else {
                "installed"
            };
            data = data.get_mut(key).ok_or_else(invalid)?.take();
        }
        let key = match (marketplaces, self) {
            (true, _) => "name",
            (false, Self::Codex) => "pluginId",
            (false, Self::Claude) => "id",
        };
        match data {
            Value::Array(rows) if rows.iter().all(|row| row[key].is_string()) => Ok(rows),
            _ => Err(invalid()),
        }
    }

    fn state(self) -> Result<State> {
        // A Claude project plugin may share the ID of the user installation.
        let row = self.list(false)?.into_iter().find(|row| match self {
            Self::Codex => row["pluginId"] == ID,
            Self::Claude => row["id"] == ID && row["scope"] == "user",
        });
        match row {
            None => Ok(State::Absent),
            Some(row) => match row["enabled"].as_bool() {
                Some(true) => Ok(State::Enabled),
                Some(false) => Ok(State::Disabled),
                None => Err(Error::new(
                    "host_output",
                    "Host did not report plugin enablement",
                )),
            },
        }
    }

    fn ensure_market(self, source: Option<&Path>) -> Result<()> {
        let current = self.list(true)?.into_iter().find(|m| m["name"] == MARKET);
        if current.is_some() && source.is_none() {
            return Ok(());
        }
        let root = source.unwrap_or(Path::new(".")).canonicalize()?;
        if let Some(market) = current {
            let field = match self {
                Self::Codex => "root",
                Self::Claude => "path",
            };
            let registered = market[field]
                .as_str()
                .and_then(|p| Path::new(p).canonicalize().ok());
            if registered.as_ref() != Some(&root) {
                return Err(Error::new(
                    "marketplace_conflict",
                    "birdsong-local already uses a different source. Review the host marketplace or omit --source to reuse it.",
                ));
            }
            return Ok(());
        }
        let (manifest, plugin) = match self {
            Self::Codex => (
                ".agents/plugins/marketplace.json",
                "./plugins/codex/birdsong",
            ),
            Self::Claude => (
                ".claude-plugin/marketplace.json",
                "./plugins/claude/birdsong",
            ),
        };
        let data = std::fs::read(root.join(manifest))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
        let valid = data.is_some_and(|m| {
            m["name"] == MARKET
                && m["plugins"].as_array().is_some_and(|rows| {
                    rows.iter().any(|p| {
                        p["name"] == "birdsong"
                            && match self {
                                Self::Codex => p["source"]["path"] == plugin,
                                Self::Claude => p["source"] == plugin,
                            }
                    })
                })
        });
        if !valid || !root.join(plugin).is_dir() {
            return Err(Error::new(
                "marketplace_missing",
                "Run from the Birdsong checkout or pass --source DIR pointing to its root.",
            ));
        }
        let dir = root
            .to_str()
            .ok_or_else(|| Error::invalid("Expected a UTF-8 checkout path"))?;
        self.run(&["plugin", "marketplace", "add", dir, "--json"])?;
        Ok(())
    }

    fn apply(self, operation: &Operation<'_>) -> Result<State> {
        let state = self.state()?;
        let installing = match operation {
            Operation::Inspect => return Ok(state),
            Operation::Install(source) => {
                if state == State::Absent || source.is_some() {
                    self.ensure_market(*source)?;
                }
                if state != State::Absent {
                    return Ok(state);
                }
                true
            }
            Operation::Uninstall if state == State::Absent => return Ok(state),
            Operation::Uninstall => false,
        };
        self.run(match (self, installing) {
            (Self::Codex, true) => &["plugin", "add", ID, "--json"],
            (Self::Codex, false) => &["plugin", "remove", ID, "--json"],
            (Self::Claude, true) => &["plugin", "install", ID, "--scope", "user", "--json"],
            (Self::Claude, false) => &[
                "plugin",
                "uninstall",
                ID,
                "--scope",
                "user",
                "--keep-data",
                "--json",
            ],
        })?;
        let after = self.state()?;
        if (after == State::Absent) == installing {
            return Err(Error::new(
                "verification_failed",
                "Host did not confirm the change. Check 'birdsong plugins list'.",
            ));
        }
        Ok(after)
    }
}

enum Operation<'a> {
    Inspect,
    Install(Option<&'a Path>),
    Uninstall,
}

#[derive(Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum State {
    Enabled,
    Disabled,
    Absent,
    HostMissing,
    Unknown,
}

#[derive(Serialize)]
struct Check {
    host: Host,
    state: State,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    error_code: Option<String>,
}

fn check(host: Host, operation: &Operation<'_>) -> Check {
    match host.apply(operation) {
        Ok(state) => {
            let message = match state {
                State::Enabled => match host {
                    Host::Codex => "Installed and enabled. Review and trust Birdsong in /hooks in a new Codex session.".into(),
                    Host::Claude => "Installed and enabled. Check /hooks in a new Claude Code session.".into(),
                },
                State::Disabled => "Installed but disabled. Enable Birdsong in the host if desired.".into(),
                State::Absent if matches!(operation, Operation::Uninstall) => "User plugin absent.".into(),
                State::Absent => format!("No user plugin. Run 'birdsong install {}' from the Birdsong checkout.", host.executable()),
                _ => unreachable!(),
            };
            Check {
                host,
                state,
                message,
                error_code: None,
            }
        }
        Err(e) => Check {
            host,
            state: if e.code == "host_missing" {
                State::HostMissing
            } else {
                State::Unknown
            },
            error_code: Some(e.code),
            message: e.message,
        },
    }
}

pub(crate) fn install(targets: Targets, source: Option<&Path>, json: bool) -> Result<()> {
    report(targets.host, Operation::Install(source), None, json)
}

pub(crate) fn uninstall(targets: Targets, json: bool) -> Result<()> {
    report(targets.host, Operation::Uninstall, None, json)
}

pub(crate) fn inspect(home: Option<&Path>, json: bool) -> Result<()> {
    report(None, Operation::Inspect, home, json)
}

// Hooks invoke birdsong by name, even when the operator used an absolute path.
fn on_path() -> bool {
    let (Some(path), Ok(exe)) = (
        env::var_os("PATH"),
        env::current_exe().and_then(std::fs::canonicalize),
    ) else {
        return false;
    };
    env::split_paths(&path)
        .map(|dir| dir.join(format!("birdsong{}", env::consts::EXE_SUFFIX)))
        .filter(|p| p.is_file())
        .find_map(|p| p.canonicalize().ok())
        .is_some_and(|p| p == exe)
}

fn report(
    target: Option<Host>,
    operation: Operation<'_>,
    home: Option<&Path>,
    json: bool,
) -> Result<()> {
    let checks: Vec<_> = HOSTS
        .into_iter()
        .filter(|&host| target.is_none_or(|t| host == t))
        .map(|host| check(host, &operation))
        .collect();
    let mut lines = Vec::new();
    let mut data = json!({"plugins":checks});
    let mut failed = checks.iter().any(|c| c.state == State::Unknown)
        || (!matches!(operation, Operation::Inspect)
            && checks.iter().all(|c| c.state == State::HostMissing));
    if let Some(home) = home {
        let found = on_path();
        data["cli_on_path"] = json!(found);
        if found {
            lines.push("Birdsong CLI found on PATH.".into());
        } else {
            lines.push("Add this Birdsong executable to PATH before starting agents.".into());
            failed = true;
        }
        match ipc::call(home, Request::Status) {
            Ok(Response::Status(s)) => {
                lines.push(format!(
                    "Collector online  ·  {} sessions  ·  {}s lease",
                    s.sessions,
                    s.lease_ms / 1000
                ));
                data["collector"] = json!({"online":true, "status":s});
            }
            result => {
                let err = result
                    .err()
                    .unwrap_or_else(|| Error::invalid("Expected collector status"));
                lines.push(err.message.clone());
                data["collector"] = json!({"online":false, "error":err});
                failed = true;
            }
        }
        if !checks.iter().any(|c| c.state == State::Enabled) {
            lines.push("No enabled user plugin found.".into());
            failed = true;
        }
    }
    for c in checks {
        lines.push(format!("{}  ·  {}", c.host.label(), c.message));
    }
    if failed {
        let code = if home.is_some() {
            "doctor_failed"
        } else {
            "plugin_error"
        };
        let mut error = Error::new(code, lines.join("\n"));
        error.details = Some(data);
        Err(error)
    } else if json {
        emit(&data)
    } else {
        writeln!(io::stdout(), "{}", lines.join("\n"))?;
        Ok(())
    }
}
