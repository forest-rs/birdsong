// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Local collector, host hook adapter and read-only presence queries.

mod collector;
mod event;
mod ipc;
mod plugins;
mod view;

use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::{CommandFactory, Parser, Subcommand};
use serde::{Deserialize, Serialize};
use serde_json::json;

use collector::Collector;
use event::{Harness, Host};
use ipc::{Request, Response};
use view::{Filter, Roster, View};

type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Serialize, Deserialize)]
struct Error {
    code: String,
    message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    details: Option<serde_json::Value>,
}

impl Error {
    fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            message: message.into(),
            details: None,
        }
    }
    fn invalid(message: &str) -> Self {
        Self::new("invalid_input", message)
    }
}

impl From<io::Error> for Error {
    fn from(value: io::Error) -> Self {
        Self::new(
            if value.kind() == io::ErrorKind::BrokenPipe {
                "broken_pipe"
            } else {
                "io"
            },
            value.to_string(),
        )
    }
}

#[derive(Parser)]
#[command(
    version,
    about = "Local presence for independent coding agents",
    after_help = "Start with 'birdsong serve', then 'birdsong watch'. Agents can query 'birdsong who --repo . --json'."
)]
struct Cli {
    /// Emit versioned JSON. Watch writes one object per sample.
    #[arg(long, global = true)]
    json: bool,
    /// Private collector directory. Defaults to ~/.birdsong.
    #[arg(long, global = true, env = "BIRDSONG_HOME", value_name = "DIR")]
    home: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Install Birdsong via the host's plugin marketplace.
    Install {
        #[command(flatten)]
        targets: plugins::Targets,
        /// Birdsong checkout root. Defaults to the registered marketplace or current directory.
        #[arg(long, value_name = "DIR")]
        source: Option<PathBuf>,
    },
    /// Remove the user plugin, keeping its marketplace and data.
    Uninstall(plugins::Targets),
    /// Inspect host plugins.
    #[command(subcommand)]
    Plugins(plugins::Plugins),
    /// Diagnose collector connectivity and host plugin setup.
    Doctor,
    /// Run the foreground collector until interrupted.
    Serve {
        /// Expire a session after this many seconds without a signal.
        #[arg(long, default_value_t = 300, value_parser = clap::value_parser!(u64).range(1..=86400))]
        lease_secs: u64,
        /// Keep recent edit signals for this many seconds, capped by the lease.
        #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u64).range(1..=86400))]
        edit_secs: u64,
    },
    /// List sessions and recent edits.
    Who(Filter),
    /// Show the latest permission requests and failures.
    Attention(Filter),
    /// Find multiple sessions that recently edited the same file.
    Conflicts(Filter),
    /// Refresh the roster until interrupted.
    Watch {
        #[command(flatten)]
        filter: Filter,
        /// Seconds between samples.
        #[arg(long, default_value_t = 2, value_parser = clap::value_parser!(u64).range(1..=3600))]
        interval: u64,
        /// Stop after this many samples.
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        count: Option<u64>,
    },
    /// Check collector availability, lease settings and event counts.
    Status,
    /// Read one host lifecycle event from stdin. Plugins use this command.
    Hook {
        #[arg(value_enum)]
        host: Host,
        #[command(flatten)]
        sharing: Sharing,
    },
    /// Read one v1 JSON event from stdin for any coding harness.
    #[command(
        after_help = "Send a JSON object with version (1), session_id, absolute cwd and phase.\nOptional fields are agent_id and edits (paths relative to cwd).\n\nPhases are ready, working, reading, editing, running_tool, permission_requested,\nidle, interrupted, failed and ended. See docs/report.md for the v1 contract."
    )]
    Report {
        /// Stable lowercase harness name, e.g. opencode or pi.
        host: Harness,
        #[command(flatten)]
        sharing: Sharing,
    },
}

#[derive(clap::Args)]
struct Sharing {
    /// Include relative paths for supported completed edits.
    #[arg(long, env = "BIRDSONG_FILES", value_parser = clap::builder::BoolishValueParser::new(), action = clap::ArgAction::SetTrue)]
    files: bool,
}

fn emit(data: &impl Serialize) -> Result<()> {
    writeln!(
        io::stdout().lock(),
        "{}",
        json!({"version":1,"ok":true,"data":data})
    )?;
    Ok(())
}

fn collector_home(home: Option<PathBuf>) -> Result<PathBuf> {
    let home = home
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".birdsong")))
        .ok_or_else(|| Error::invalid("Set BIRDSONG_HOME or HOME"))?;
    if !home.is_absolute() {
        return Err(Error::invalid("BIRDSONG_HOME must be absolute"));
    }
    Ok(home)
}

fn publish(home: &Path, event: event::Event, json: bool) -> Result<()> {
    let Response::Received(receipt) = ipc::call(home, Request::Report(event))? else {
        return Err(Error::invalid("Expected receipt"));
    };
    if json {
        return emit(&receipt);
    }
    Ok(())
}

fn run(cli: Cli) -> Result<()> {
    let home = || collector_home(cli.home);
    let (view, filter, interval, count) = match cli.command {
        Command::Install { targets, source } => {
            return plugins::install(targets, source.as_deref(), cli.json);
        }
        Command::Uninstall(targets) => return plugins::uninstall(targets, cli.json),
        Command::Plugins(plugins::Plugins::List) => return plugins::inspect(None, cli.json),
        Command::Doctor => return plugins::inspect(Some(&home()?), cli.json),
        Command::Serve {
            lease_secs,
            edit_secs,
        } => {
            return ipc::serve(
                &home()?,
                Collector::new(lease_secs * 1000, edit_secs * 1000),
            );
        }
        Command::Status => {
            let Response::Status(s) = ipc::call(&home()?, Request::Status)? else {
                return Err(Error::invalid("Expected status"));
            };
            if cli.json {
                return emit(&s);
            }
            writeln!(
                io::stdout(),
                "Birdsong  /  online for {}s\nsessions {}  ·  entries {}  ·  {}s lease  ·  {}s edit window\n{} recorded  ·  {} refreshed  ·  {} expired  ·  {} retracted",
                s.uptime_ms / 1000,
                s.sessions,
                s.entries,
                s.lease_ms / 1000,
                s.edit_window_ms / 1000,
                s.recorded,
                s.refreshed,
                s.expired,
                s.retracted
            )?;
            return Ok(());
        }
        Command::Hook { host, sharing } => {
            let event = event::normalize(host, io::stdin().lock(), sharing.files)?;
            return publish(&home()?, event, cli.json);
        }
        Command::Report { host, sharing } => {
            let event = event::report(host, io::stdin().lock(), sharing.files)?;
            return publish(&home()?, event, cli.json);
        }
        Command::Who(filter) => (View::Who, filter, 0, Some(1)),
        Command::Attention(filter) => (View::Attention, filter, 0, Some(1)),
        Command::Conflicts(filter) => (View::Conflicts, filter, 0, Some(1)),
        Command::Watch {
            filter,
            interval,
            count,
        } => (View::Who, filter, interval, count),
    };
    let home = home()?;
    let selection = filter.resolve()?;
    let tty = io::stdout().is_terminal();
    let color = tty && std::env::var_os("NO_COLOR").is_none();
    for n in 1.. {
        let roster = Roster::fetch(&home, view, &selection)?;
        if cli.json {
            emit(&roster)?;
        } else {
            let prefix = if tty && interval > 0 {
                "\x1b[2J\x1b[H"
            } else {
                ""
            };
            write!(io::stdout(), "{prefix}{}", roster.render(color))?;
        }
        io::stdout().flush()?;
        if count == Some(n) {
            break;
        }
        std::thread::sleep(Duration::from_secs(interval));
    }
    Ok(())
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) if err.use_stderr() && std::env::args_os().any(|arg| arg == "--json") => {
            eprintln!(
                "{}",
                json!({"version":1,"ok":false,"error":{"code":"usage","message":err.to_string()}})
            );
            return ExitCode::from(2);
        }
        Err(err) => err.exit(),
    };
    let json = cli.json;
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) if err.code == "broken_pipe" => ExitCode::SUCCESS,
        Err(err) => {
            if json {
                eprintln!("{}", json!({"version":1,"ok":false,"error":err}));
            } else {
                eprintln!("{}: {}", Cli::command().get_name(), err.message);
            }
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests;
