// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Manage host plugins. Only the host can approve hooks.

use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use clap::{Args, Subcommand};
use serde::Serialize;
use serde_json::{Value, json};

use crate::Code;
use crate::event::{Harness, Host};
use crate::ipc::{self, Request, Response};
use crate::ui::{self, Output, Palette};
use crate::{Error, Result, emit};

const MARKET: &str = "birdsong-local";
const ID: &str = "birdsong@birdsong-local";
const CHECK_TIMEOUT: Duration = Duration::from_secs(20);
const CHANGE_TIMEOUT: Duration = Duration::from_secs(120);
const HOSTS: [Host; 3] = [Host::Codex, Host::Claude, Host::Antigravity];
mod antigravity;

#[derive(Args)]
#[group(required = true, multiple = false)]
pub(crate) struct Targets {
    /// Host to manage.
    host: Option<Host>,
    /// Manage all detected hosts.
    #[arg(long)]
    all: bool,
}

#[derive(Subcommand)]
pub(crate) enum Plugins {
    /// Show user installation and enablement for each supported host.
    List,
}

// Drain stdout while the CLI runs. Bound both the read and the wait because
// a host can close stdout early or leave it open in a background helper.
fn run(cli: &str, args: &[&str], timeout: Duration) -> Result<Vec<u8>> {
    let mut child = Command::new(cli)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                Error::new(Code::HostMissing, format!("{cli} not found on PATH"))
            } else {
                Error::new(Code::HostError, format!("Cannot run {cli} ({e})"))
            }
        })?;
    let deadline = Instant::now() + timeout;
    let mut stdout = child.stdout.take().expect("piped stdout");
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = stdout.read_to_end(&mut bytes).map(|_| bytes);
        let _ = tx.send(result);
    });
    let result = rx.recv_timeout(timeout);
    if let Ok(bytes) = result {
        loop {
            if let Some(status) = child.try_wait()? {
                if !status.success() {
                    return Err(Error::new(
                        Code::HostError,
                        format!(
                            "Host command failed ({status}). Run '{} {}' for details.",
                            cli,
                            args.join(" ")
                        ),
                    ));
                }
                return Ok(bytes?);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            thread::sleep(remaining.min(Duration::from_millis(10)));
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    Err(Error::new(
        Code::HostTimeout,
        format!(
            "Timed out after {}s waiting for '{} {}'. Check 'birdsong plugins list' before retrying.",
            timeout.as_secs(),
            cli,
            args.join(" ")
        ),
    ))
}

impl Host {
    fn executable(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Antigravity => "antigravity",
        }
    }
}

#[derive(PartialEq, Clone, Copy)]
enum Marketplace {
    Codex,
    Claude,
}

impl Marketplace {
    fn executable(self) -> &'static str {
        match self {
            Self::Codex => Host::Codex.executable(),
            Self::Claude => Host::Claude.executable(),
        }
    }

    fn list(self, marketplaces: bool) -> Result<Vec<Value>> {
        let args: &[&str] = if marketplaces {
            &["plugin", "marketplace", "list", "--json"]
        } else if self == Self::Codex {
            // An unrestricted list can also fetch unrelated remote marketplaces.
            &["plugin", "list", "--marketplace", MARKET, "--json"]
        } else {
            &["plugin", "list", "--json"]
        };
        let invalid = || {
            Error::new(
                Code::HostOutput,
                format!(
                    "Unexpected output from '{} {}'. Check your CLI version.",
                    self.executable(),
                    args.join(" ")
                ),
            )
        };
        let mut data: Value = serde_json::from_slice(&run(self.executable(), args, CHECK_TIMEOUT)?)
            .map_err(|_| invalid())?;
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

    fn state(self) -> Result<Installation> {
        // A Claude project plugin may share the ID of the user installation.
        let row = self.list(false)?.into_iter().find(|row| match self {
            Self::Codex => row["pluginId"] == ID,
            Self::Claude => row["id"] == ID && row["scope"] == "user",
        });
        match row {
            None => Ok(Installation::Absent),
            Some(row) => match row["enabled"].as_bool() {
                Some(true) if self == Self::Codex && row["version"] == "0.1.0" => {
                    Ok(Installation::LegacyCodex)
                }
                Some(true) => Ok(Installation::Enabled),
                Some(false) => Ok(Installation::Disabled),
                None => Err(Error::new(
                    Code::HostOutput,
                    "Host did not report plugin enablement",
                )),
            },
        }
    }

    fn ensure_market(self, source: Option<&Path>, progress: impl Fn(&str)) -> Result<()> {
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
                    Code::MarketplaceConflict,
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
        let data = fs::read(root.join(manifest))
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
                Code::MarketplaceMissing,
                "Pass --source DIR pointing to an extracted Birdsong release or checkout.",
            ));
        }
        let dir = root
            .to_str()
            .ok_or_else(|| Error::invalid("Expected a UTF-8 marketplace path"))?;
        progress("Registering birdsong-local");
        run(
            self.executable(),
            &["plugin", "marketplace", "add", dir, "--json"],
            CHANGE_TIMEOUT,
        )?;
        Ok(())
    }

    fn change(self, installing: bool) -> Result<()> {
        run(
            self.executable(),
            match (self, installing) {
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
            },
            CHANGE_TIMEOUT,
        )?;
        Ok(())
    }
}

impl Host {
    fn apply(self, operation: &Operation<'_>, output: Output) -> Result<Installation> {
        let progress = |step: &str| {
            if !output.json {
                let style = output.palette(io::stderr()).host(self);
                let _ = writeln!(io::stderr(), "{style}{}{style:#}  ·  {step}…", self.label());
            }
        };
        progress("Checking Birdsong");
        let market = match self {
            Self::Codex => Some(Marketplace::Codex),
            Self::Claude => Some(Marketplace::Claude),
            Self::Antigravity => None,
        };
        let inspect = || market.map_or_else(antigravity::state, Marketplace::state);
        let state = inspect()?;
        let installing = match operation {
            Operation::Inspect => return Ok(state),
            Operation::Install(source) => {
                if let Some(market) = market
                    && (state == Installation::Absent || source.is_some())
                {
                    progress("Checking birdsong-local");
                    market.ensure_market(*source, progress)?;
                }
                if state != Installation::Absent {
                    return Ok(state);
                }
                true
            }
            Operation::Uninstall if state == Installation::Absent => return Ok(state),
            Operation::Uninstall => false,
        };
        progress(if installing {
            "Installing Birdsong"
        } else {
            "Removing Birdsong"
        });
        match market {
            Some(cli) => cli.change(installing)?,
            None => match operation {
                Operation::Install(source) => antigravity::install(*source)?,
                Operation::Uninstall => antigravity::uninstall()?,
                Operation::Inspect => return Ok(state),
            },
        }
        progress("Verifying plugin state");
        let after = inspect()?;
        if (after == Installation::Absent) == installing {
            return Err(Error::new(
                Code::VerificationFailed,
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

#[derive(PartialEq)]
enum Installation {
    Absent,
    Disabled,
    Enabled,
    LegacyCodex,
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
    error_code: Option<Code>,
    #[serde(skip_serializing_if = "Option::is_none")]
    recent_sessions: Option<usize>,
}

fn check(host: Host, operation: &Operation<'_>, output: Output) -> Check {
    let mut error_code = None;
    let (state, message) = match host.apply(operation, output) {
        Ok(Installation::LegacyCodex) => {
            error_code = Some(Code::PluginUpdateRequired);
            (State::Enabled, "Update the marketplace files, then run 'codex plugin add birdsong@birdsong-local'.".into())
        }
        Ok(Installation::Enabled) => (State::Enabled, match host {
            Host::Codex => "Installed and enabled. Review and trust Birdsong in /hooks in a new Codex session.".into(),
            Host::Claude => "Installed and enabled. Check /hooks in a new Claude Code session.".into(),
            Host::Antigravity => "Installed and enabled. Review the plugin in Antigravity Customizations.".into(),
        }),
        Ok(Installation::Disabled) => (State::Disabled, "Installed but disabled. Enable Birdsong in the host if desired.".into()),
        Ok(Installation::Absent) if matches!(operation, Operation::Uninstall) => (State::Absent, "User plugin absent.".into()),
        Ok(Installation::Absent) => (State::Absent, format!("No user plugin. Run 'birdsong install {}' from the extracted release or checkout.", host.executable())),
        Err(e) => {
            let state = if e.code == Code::HostMissing { State::HostMissing } else { State::Unknown };
            error_code = Some(e.code);
            (state, e.message)
        }
    };
    Check {
        host,
        state,
        message,
        error_code,
        recent_sessions: None,
    }
}

pub(crate) fn install(targets: Targets, source: Option<&Path>, output: Output) -> Result<()> {
    report(targets.host, Operation::Install(source), None, output)
}

pub(crate) fn uninstall(targets: Targets, output: Output) -> Result<()> {
    report(targets.host, Operation::Uninstall, None, output)
}

pub(crate) fn inspect(client: Option<&ipc::Client>, output: Output) -> Result<()> {
    report(None, Operation::Inspect, client, output)
}

// Hooks invoke birdsong by name, even when the operator used an absolute path.
fn on_path() -> bool {
    let (Some(path), Ok(exe)) = (
        env::var_os("PATH"),
        env::current_exe().and_then(fs::canonicalize),
    ) else {
        return false;
    };
    env::split_paths(&path)
        .map(|dir| dir.join(format!("birdsong{}", env::consts::EXE_SUFFIX)))
        .filter(|p| p.is_file())
        .find_map(|p| p.canonicalize().ok())
        .is_some_and(|p| p == exe)
}

struct Doctor {
    on_path: bool,
    collector: Result<crate::model::Status>,
}

fn diagnose(client: &ipc::Client, checks: &mut [Check]) -> Doctor {
    let collector = client
        .call(Request::Status)
        .and_then(|response| match response {
            Response::Status(status) => Ok(status),
            _ => Err(Error::invalid("Expected collector status")),
        });
    // This second sample is optional. A failed roster read is not evidence
    // of zero sessions. A session can also appear in multiple workspaces.
    if collector.is_ok()
        && let Ok(Response::Roster(snapshot)) = client.call(Request::Roster(None))
    {
        for check in checks {
            let sessions: std::collections::BTreeSet<_> = snapshot
                .rows
                .iter()
                .map(|row| &row.session)
                .filter(|session| session.host == Harness::Builtin(check.host))
                .collect();
            check.recent_sessions = Some(sessions.len());
        }
    }
    Doctor {
        on_path: on_path(),
        collector,
    }
}

fn render(title: &str, checks: &[Check], doctor: Option<&Doctor>, palette: Palette) -> String {
    let good = palette.good();
    let bad = palette.bad();
    let warn = palette.warn();
    let dim = palette.muted();
    let bold = palette.bold();
    let mut lines = vec![palette.title(title), String::new()];
    if let Some(d) = doctor {
        lines.push(if d.on_path {
            format!("  {bold}CLI        {bold:#}  {good}On PATH{good:#}")
        } else {
            format!("  {bold}CLI        {bold:#}  {bad}Check PATH{bad:#}  ·  Add this executable before starting agents.")
        });
        lines.push(match &d.collector {
            Ok(s) => format!(
                "  {bold}Collector  {bold:#}  {good}Online{good:#}  ·  {}  ·  {} lease",
                ui::sessions(s.sessions),
                ui::duration(s.lease_ms)
            ),
            Err(err) if err.code == Code::Unavailable => format!(
                "  {bold}Collector  {bold:#}  {bad}Unreachable{bad:#}  ·  Run {bold}birdsong serve{bold:#} with the same BIRDSONG_HOME."
            ),
            Err(err) => format!(
                "  {bold}Collector  {bold:#}  {bad}Check failed{bad:#}\n               {}",
                err.message
            ),
        });
        lines.push(String::new());
    }
    for c in checks {
        let host = palette.host(c.host);
        let (tone, label) = match c.state {
            State::Enabled if c.error_code.is_some() => (warn, "Update needed"),
            State::Enabled => (good, "Installed and enabled"),
            State::Disabled => (warn, "Disabled"),
            State::Absent => (dim, "Not installed"),
            State::HostMissing => (dim, "Host missing"),
            State::Unknown => (bad, "Check failed"),
        };
        let mut line = format!(
            "  {host}{:<11}{host:#}  {tone}{label}{tone:#}",
            c.host.label()
        );
        match c.recent_sessions {
            Some(0) if c.state == State::Enabled => {
                line.push_str(&format!("  ·  {warn}No recent sessions{warn:#}"));
            }
            Some(n) if n > 0 => line.push_str(&format!("  ·  {} on roster", ui::sessions(n))),
            None if doctor.is_some_and(|d| d.collector.is_ok()) => {
                line.push_str("  ·  Roster unavailable");
            }
            _ => {}
        }
        lines.push(line);
        if c.state != State::Enabled || c.error_code.is_some() {
            lines.push(format!("               {}", c.message));
        }
    }
    if checks.iter().any(|c| {
        c.state == State::Enabled
            && (c.recent_sessions.unwrap_or_default() == 0 || c.error_code.is_some())
    }) {
        lines.push(format!("\nReview {bold}/hooks{bold:#} or Antigravity Customizations in a new session. After a turn, run {bold}birdsong who --repo .{bold:#}"));
    } else if doctor.is_some() && !checks.iter().any(|c| c.state == State::Enabled) {
        lines.push(format!("\n{bad}No enabled user plugin found.{bad:#}"));
    }
    lines.join("\n")
}

fn report(
    target: Option<Host>,
    operation: Operation<'_>,
    client: Option<&ipc::Client>,
    output: Output,
) -> Result<()> {
    let mut checks: Vec<_> = HOSTS
        .into_iter()
        .filter(|&host| target.is_none_or(|t| host == t))
        .map(|host| check(host, &operation, output))
        .collect();
    let doctor = client.map(|client| diagnose(client, &mut checks));
    let failed = checks.iter().any(|c| c.state == State::Unknown)
        || (!matches!(operation, Operation::Inspect)
            && checks.iter().all(|c| c.state == State::HostMissing))
        || doctor.as_ref().is_some_and(|d| {
            !d.on_path
                || d.collector.is_err()
                || !checks.iter().any(|c| c.state == State::Enabled)
                || checks
                    .iter()
                    .any(|c| c.state == State::Enabled && c.error_code.is_some())
        });
    let title = match operation {
        Operation::Inspect if doctor.is_some() => "Doctor",
        Operation::Inspect => "Plugins",
        Operation::Install(_) => "Install",
        Operation::Uninstall => "Uninstall",
    };
    if output.json || failed {
        let mut data = json!({"plugins":checks});
        if let Some(d) = &doctor {
            data["cli_on_path"] = json!(d.on_path);
            data["collector"] = match &d.collector {
                Ok(s) => json!({"online":true, "status":s}),
                Err(err) => json!({"online":false, "error":err}),
            };
        }
        if !failed {
            return emit(&data);
        }
        let code = if doctor.is_some() {
            Code::DoctorFailed
        } else {
            Code::PluginError
        };
        let mut error = Error::new(
            code,
            render(
                title,
                &checks,
                doctor.as_ref(),
                output.palette(io::stderr()),
            ),
        );
        error.details = Some(data);
        return Err(error);
    }
    writeln!(
        io::stdout(),
        "{}",
        render(
            title,
            &checks,
            doctor.as_ref(),
            output.palette(io::stdout())
        )
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stalled_host_is_bounded_even_when_it_closes_stdout() {
        for command in ["exec /bin/sleep 5", "exec /bin/sleep 5 >&-"] {
            let err = run("/bin/sh", &["-c", command], Duration::from_millis(100)).unwrap_err();
            assert_eq!(err.code, Code::HostTimeout);
        }
    }
}
