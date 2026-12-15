// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Local collector, host hook adapter and read-only presence queries.

mod collector;
mod event;
mod identity;
mod ipc;
mod plugins;
mod ui;
mod view;

use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand};
use serde::{Deserialize, Serialize};
use serde_json::json;

use collector::{Collector, Row};
use event::{Harness, Host, Workspace};
use ipc::{Request, Response};
use ui::Output;
use view::{Filter, Roster, Selection, View};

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
    after_help = "Run 'birdsong serve --watch' for a collector and live roster in one terminal. Agents can query 'birdsong who --repo . --json'."
)]
struct Cli {
    #[command(flatten)]
    output: Output,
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
    /// Run the foreground collector, optionally with a live roster.
    Serve {
        /// Expire a session after this many seconds without a signal.
        #[arg(long, default_value_t = 300, value_parser = clap::value_parser!(u64).range(1..=86400))]
        lease_secs: u64,
        /// Keep recent edit signals for this many seconds, capped by the lease.
        #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u64).range(1..=86400))]
        edit_secs: u64,
        /// Show the live roster in this terminal. Stopping it also stops the collector.
        #[arg(long)]
        watch: bool,
        #[command(flatten, next_help_heading = "Display options (require --watch)")]
        display: WatchOptions,
    },
    /// List sessions and recent edits.
    Who(Filter),
    /// Show the latest permission requests and failures.
    Attention(Filter),
    /// Find multiple sessions that recently edited the same file.
    Conflicts(Filter),
    /// Refresh the roster until interrupted.
    Watch(WatchOptions),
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

const DEFAULT_INTERVAL: u64 = 2;

#[derive(clap::Args, Default, PartialEq)]
struct WatchOptions {
    #[command(flatten)]
    filter: Filter,
    /// Seconds between samples (default 2).
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..=3600))]
    interval: Option<u64>,
    /// Stop after this many samples.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    count: Option<u64>,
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
    let output = cli.output;
    let home = || collector_home(cli.home);
    let (view, filter, interval, count) = match cli.command {
        Command::Install { targets, source } => {
            return plugins::install(targets, source.as_deref(), output);
        }
        Command::Uninstall(targets) => return plugins::uninstall(targets, output),
        Command::Plugins(plugins::Plugins::List) => return plugins::inspect(None, output),
        Command::Doctor => return plugins::inspect(Some(&home()?), output),
        Command::Serve {
            lease_secs,
            edit_secs,
            watch,
            display,
        } => {
            if !watch && display != WatchOptions::default() {
                return Err(Error::invalid(
                    "Use serve --watch with --repo, --file, --interval or --count",
                ));
            }
            let home = ipc::prepare(&home()?)?;
            let render = if watch {
                let selection = display.filter.resolve(&home.identity)?;
                Some(move |local: ipc::LocalWatch| {
                    show(
                        View::Who,
                        selection,
                        display.interval.unwrap_or(DEFAULT_INTERVAL),
                        display.count,
                        output,
                        |scope| local.rows(scope),
                    )
                })
            } else {
                None
            };
            return ipc::serve(
                home,
                Collector::new(lease_secs * 1000, edit_secs * 1000),
                |socket| {
                    let palette = output.palette(io::stderr());
                    let title = palette.title("Collector");
                    let ok = palette.good();
                    eprintln!("{title}    {ok}Listening{ok:#} on {}", socket.display());
                },
                render,
            );
        }
        Command::Status => {
            let Response::Status(s) = ipc::call(&home()?, Request::Status)? else {
                return Err(Error::invalid("Expected status"));
            };
            if output.json {
                return emit(&s);
            }
            writeln!(io::stdout(), "{}", ui::status(&s, output))?;
            return Ok(());
        }
        Command::Hook { host, sharing } => {
            let home = home()?;
            let event = event::normalize(
                &ipc::identity(&home)?,
                host,
                io::stdin().lock(),
                sharing.files,
            )?;
            return publish(&home, event, output.json);
        }
        Command::Report { host, sharing } => {
            let home = home()?;
            let event = event::report(
                &ipc::identity(&home)?,
                host,
                io::stdin().lock(),
                sharing.files,
            )?;
            return publish(&home, event, output.json);
        }
        Command::Who(filter) => (View::Who, filter, 0, Some(1)),
        Command::Attention(filter) => (View::Attention, filter, 0, Some(1)),
        Command::Conflicts(filter) => (View::Conflicts, filter, 0, Some(1)),
        Command::Watch(display) => (
            View::Who,
            display.filter,
            display.interval.unwrap_or(DEFAULT_INTERVAL),
            display.count,
        ),
    };
    let home = home()?;
    show(
        view,
        filter.resolve(&ipc::identity(&home)?)?,
        interval,
        count,
        output,
        |scope| {
            let Response::Roster(rows) = ipc::call(&home, Request::Roster(scope))? else {
                return Err(Error::invalid("Expected a roster"));
            };
            Ok(rows)
        },
    )
}

fn show(
    view: View,
    selection: Selection,
    interval: u64,
    count: Option<u64>,
    output: Output,
    rows: impl Fn(Option<Workspace>) -> Result<Vec<Row>>,
) -> Result<()> {
    let tty = io::stdout().is_terminal();
    let palette = output.palette(io::stdout());
    for n in 1.. {
        let roster = Roster::select(
            rows(selection.workspace.clone())?,
            view,
            selection.file.as_deref(),
        );
        if output.json {
            emit(&roster)?;
        } else {
            let prefix = if tty && interval > 0 {
                "\x1b[2J\x1b[H"
            } else {
                ""
            };
            write!(io::stdout(), "{prefix}{}", roster.render(palette))?;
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
    let output = cli.output;
    let status = matches!(cli.command, Command::Status);
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) if err.code == "broken_pipe" => ExitCode::SUCCESS,
        Err(err) => {
            if output.json {
                eprintln!("{}", json!({"version":1,"ok":false,"error":err}));
            } else if matches!(err.code.as_str(), "doctor_failed" | "plugin_error") {
                eprintln!("{}", err.message);
            } else {
                let palette = output.palette(io::stderr());
                let bad = palette.bad();
                if status {
                    let title = palette.title("Status");
                    let label = if err.code == "unavailable" {
                        "Unreachable"
                    } else {
                        "Check failed"
                    };
                    eprintln!("{title}    {bad}{label}{bad:#}\n\n{}", err.message);
                } else {
                    eprintln!("{bad}Birdsong  /  Error{bad:#}    {}", err.message);
                }
            }
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests;
