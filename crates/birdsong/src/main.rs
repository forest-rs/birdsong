// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Local collector, host hook adapter and read-only presence queries.

#[cfg(not(any(unix, feature = "lan")))]
compile_error!("Birdsong on Windows requires --features lan and a remote collector");

#[cfg(unix)]
mod collector;
#[cfg(feature = "lan")]
mod discovery;
mod error;
mod event;
#[cfg(unix)]
mod feed;
mod identity;
mod ipc;
mod model;
mod observe;
mod plugins;
mod probe;
mod replication;
mod stream;
mod ui;
mod view;

use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use serde::Serialize;
use serde_json::json;

#[cfg(unix)]
use collector::Collector;
use error::{Code, Error, Result};
use event::{Harness, Host};
use ipc::{Request, Response};
use ui::Output;
use view::{Filter, Roster, View};

#[derive(Parser)]
#[command(
    version,
    about = "Presence for independent coding agents",
    after_help = "Run 'birdsong serve --watch' for a collector and live roster in one terminal. Agents can query 'birdsong who --repo . --json'."
)]
struct Cli {
    #[command(flatten)]
    output: Output,
    /// Private collector directory. Defaults to ~/.birdsong.
    #[arg(long, global = true, env = "BIRDSONG_HOME", value_name = "DIR")]
    home: Option<PathBuf>,
    /// Pinned WebTransport collector IP:PORT or @NAME (requires the lan feature).
    #[arg(long, global = true, env = "BIRDSONG_REMOTE")]
    remote: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Install Birdsong for one or more coding agents.
    Install {
        #[command(flatten)]
        targets: plugins::Targets,
        /// Extracted release or checkout root. Defaults to the registered marketplace or current directory.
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
    /// List unverified Birdsong collectors announced on the LAN.
    #[cfg(feature = "lan")]
    Discover {
        /// Time to listen for announcements.
        #[arg(long, default_value_t = 1500, value_parser = clap::value_parser!(u64).range(1..=30000))]
        timeout_ms: u64,
    },
    /// Run the foreground collector, optionally with a live roster.
    #[cfg(unix)]
    Serve {
        /// Also accept paired WebTransport clients on this IP:PORT.
        #[cfg(feature = "lan")]
        #[arg(long)]
        listen: Option<std::net::SocketAddr>,
        /// Announce the WebTransport listener via mDNS under this name.
        #[cfg(feature = "lan")]
        #[arg(long, requires = "listen")]
        advertise: Option<String>,
        /// Expire a session after this many seconds without a signal.
        #[arg(long, default_value_t = 300, value_parser = clap::value_parser!(u64).range(1..=86400))]
        lease_secs: u64,
        /// Keep a permission request for at least this many quiet seconds.
        #[arg(long, default_value_t = collector::DEFAULT_APPROVAL_SECS, value_parser = clap::value_parser!(u64).range(1..=86400))]
        approval_secs: u64,
        /// Keep recent edit signals for this many seconds, capped by the lease.
        #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u64).range(1..=86400))]
        edit_secs: u64,
        /// Poll these checkouts for active Cargo build locks and Git index locks.
        #[arg(long = "observe", value_name = "DIR")]
        observe: Vec<PathBuf>,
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
    /// Show active Cargo build locks and Git index locks.
    Locks(Filter),
    /// Poll local checkouts for active Cargo build locks and Git index locks.
    Observe {
        /// Checkout directory to observe (repeatable; defaults to current directory).
        #[arg(long = "repo", value_name = "DIR")]
        repos: Vec<PathBuf>,
        /// Poll every 50–4000 ms, within the 15-second lock lease.
        #[arg(long, default_value_t = 1000, value_parser = clap::value_parser!(u64).range(50..=observe::REFRESH_MS))]
        interval_ms: u64,
        /// Probe once, publish the current lock state and exit.
        #[arg(long)]
        once: bool,
    },
    /// Refresh the roster until interrupted.
    Watch(WatchOptions),
    /// Stream a baseline and live changes, optionally as newline-delimited JSON.
    Subscribe {
        #[command(flatten)]
        filter: Filter,
        /// Choose one or more event families, separated by commas.
        #[arg(
            long,
            value_enum,
            value_delimiter = ',',
            default_value = "presence,attention,conflicts,locks"
        )]
        events: Vec<stream::Family>,
        /// Stop after N output batches, including the baseline.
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

const DEFAULT_INTERVAL: u64 = 2;

#[derive(clap::Args, Default, PartialEq)]
struct WatchOptions {
    #[command(flatten)]
    filter: Filter,
    /// Refresh ages after this many quiet seconds (default 2).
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
        .or_else(|| {
            std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
                .map(|h| PathBuf::from(h).join(".birdsong"))
        })
        .ok_or_else(|| Error::invalid("Set BIRDSONG_HOME or HOME"))?;
    if !home.is_absolute() {
        return Err(Error::invalid("BIRDSONG_HOME must be absolute"));
    }
    Ok(home)
}

fn publish(client: &ipc::Client, event: event::Event, json: bool) -> Result<()> {
    let Response::Received(receipt) = client.call(Request::Report(event))? else {
        return Err(Error::invalid("Expected receipt"));
    };
    if json {
        return emit(&receipt);
    }
    Ok(())
}

fn run(cli: Cli) -> Result<()> {
    let output = cli.output;
    let client = || ipc::Client::new(collector_home(cli.home.clone())?, cli.remote.clone());
    let (view, filter) = match cli.command {
        Command::Install { targets, source } => {
            return plugins::install(targets, source.as_deref(), output);
        }
        Command::Uninstall(targets) => return plugins::uninstall(targets, output),
        Command::Plugins(plugins::Plugins::List) => return plugins::inspect(None, output),
        #[cfg(feature = "lan")]
        Command::Discover { timeout_ms } => return discovery::list(timeout_ms, output.json),
        Command::Doctor => return plugins::inspect(Some(&client()?), output),
        #[cfg(unix)]
        Command::Serve {
            #[cfg(feature = "lan")]
            listen,
            #[cfg(feature = "lan")]
            advertise,
            lease_secs,
            approval_secs,
            edit_secs,
            observe,
            watch,
            display,
        } => {
            if !watch && display != WatchOptions::default() {
                return Err(Error::invalid(
                    "Use serve --watch with --repo, --file, --interval or --count",
                ));
            }
            if cli.remote.is_some() {
                return Err(Error::invalid(
                    "Unset BIRDSONG_REMOTE before starting a collector",
                ));
            }
            let home = ipc::prepare(&collector_home(cli.home)?)?;
            let observe = observe::targets(&home.identity, observe)?;
            let render = if watch {
                let selection = display.filter.resolve(&home.identity)?;
                Some((selection.workspace, move |mut local: ipc::LocalWatch| {
                    stream::watch(
                        || local.next(),
                        selection.file,
                        display.interval.unwrap_or(DEFAULT_INTERVAL),
                        display.count,
                        output,
                    )
                }))
            } else {
                None
            };
            // Watch positions are scoped to a single lifetime of the collector.
            let mut epoch = [0; 8];
            io::Read::read_exact(&mut std::fs::File::open("/dev/urandom")?, &mut epoch)?;
            let epoch = u64::from_le_bytes(epoch);
            return ipc::serve(
                home,
                Collector::with_epoch(lease_secs * 1000, edit_secs * 1000, epoch)
                    .with_approval_lease(approval_secs * 1000),
                #[cfg(feature = "lan")]
                listen.map(|bind| (bind, advertise)),
                observe,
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
            let Response::Status(s) = client()?.call(Request::Status)? else {
                return Err(Error::invalid("Expected status"));
            };
            if output.json {
                return emit(&s);
            }
            writeln!(io::stdout(), "{}", ui::status(&s, output))?;
            return Ok(());
        }
        Command::Hook { host, sharing } => {
            let client = client()?;
            let event = event::normalize_hook(
                &client.identity()?,
                host,
                io::stdin().lock(),
                sharing.files,
            )?;
            return publish(&client, event, output.json);
        }
        Command::Report { host, sharing } => {
            let client = client()?;
            let event =
                event::report(&client.identity()?, host, io::stdin().lock(), sharing.files)?;
            return publish(&client, event, output.json);
        }
        Command::Observe {
            repos,
            interval_ms,
            once,
        } => {
            let client = client()?;
            return observe::run(&client, repos, interval_ms, once, output);
        }
        Command::Who(filter) => (View::Who, filter),
        Command::Attention(filter) => (View::Attention, filter),
        Command::Conflicts(filter) => (View::Conflicts, filter),
        Command::Locks(filter) => (View::Locks, filter),
        Command::Watch(display) => {
            let client = client()?;
            let selection = display.filter.resolve(&client.identity()?)?;
            let mut remote = client.subscribe(selection.workspace, output.json)?;
            return stream::watch(
                || remote.next(),
                selection.file,
                display.interval.unwrap_or(DEFAULT_INTERVAL),
                display.count,
                output,
            );
        }
        Command::Subscribe {
            filter,
            events,
            count,
        } => {
            let client = client()?;
            let selection = filter.resolve(&client.identity()?)?;
            let remote = client.subscribe(selection.workspace, output.json)?;
            return stream::subscribe(remote, selection.file, events, count, output);
        }
    };
    let client = client()?;
    let selection = filter.resolve(&client.identity()?)?;
    let Response::Roster(snapshot) = client.call(Request::Roster(selection.workspace))? else {
        return Err(Error::invalid("Expected a roster"));
    };
    show(
        Roster::select(
            snapshot.rows,
            snapshot.locks,
            view,
            selection.file.as_deref(),
        ),
        false,
        output,
    )
}

fn show(roster: Roster, refresh: bool, output: Output) -> Result<()> {
    if output.json {
        emit(&roster)?;
    } else {
        let prefix = if refresh && io::stdout().is_terminal() {
            "\x1b[2J\x1b[H"
        } else {
            ""
        };
        write!(
            io::stdout(),
            "{prefix}{}",
            roster.render(output.palette(io::stdout()))
        )?;
    }
    io::stdout().flush()?;
    Ok(())
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) if err.use_stderr() && std::env::args_os().any(|arg| arg == "--json") => {
            eprintln!(
                "{}",
                json!({"version":1,"ok":false,"error":{"code":Code::Usage,"message":err.to_string()}})
            );
            return ExitCode::from(2);
        }
        Err(err) => err.exit(),
    };
    let output = cli.output;
    let status = matches!(cli.command, Command::Status);
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) if err.code == Code::BrokenPipe => ExitCode::SUCCESS,
        Err(err) => {
            ui::error(&err, output, status);
            ExitCode::FAILURE
        }
    }
}

#[cfg(all(test, unix))]
mod tests;
