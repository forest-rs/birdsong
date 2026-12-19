// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Terminal presentation. Select color independently for each output stream.

use std::fmt::Write;
use std::io::{self, IsTerminal};

use clap::builder::styling::{AnsiColor, Style};

use crate::Code;
use crate::event::{Host, Phase, Tool};
use crate::model::Status;

#[derive(Clone, Copy, clap::ValueEnum)]
enum Color {
    Auto,
    Always,
    Never,
}

#[derive(Clone, Copy, clap::Args)]
pub(crate) struct Output {
    /// Emit versioned JSON. Watch writes one object per sample.
    #[arg(long, global = true)]
    pub(crate) json: bool,
    /// Terminal colors. Auto respects `NO_COLOR` and disables color in pipes.
    #[arg(long, global = true, value_enum, default_value = "auto")]
    color: Color,
}

impl Output {
    pub(crate) fn palette(self, stream: impl IsTerminal) -> Palette {
        let enabled = !self.json
            && match self.color {
                Color::Auto => stream.is_terminal() && std::env::var_os("NO_COLOR").is_none(),
                Color::Always => true,
                Color::Never => false,
            };
        Palette(enabled)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Palette(bool);

impl Palette {
    pub(crate) fn style(self, style: Style) -> Style {
        if self.0 { style } else { Style::new() }
    }

    pub(crate) fn bold(self) -> Style {
        self.style(Style::new().bold())
    }

    pub(crate) fn muted(self) -> Style {
        self.style(Style::new().dimmed())
    }

    pub(crate) fn good(self) -> Style {
        self.style(AnsiColor::Green.on_default().bold())
    }

    pub(crate) fn warn(self) -> Style {
        self.style(AnsiColor::Yellow.on_default().bold())
    }

    pub(crate) fn bad(self) -> Style {
        self.style(AnsiColor::Red.on_default().bold())
    }

    pub(crate) fn host(self, host: Host) -> Style {
        self.style(
            match host {
                Host::Codex => AnsiColor::Cyan,
                Host::Claude => AnsiColor::Magenta,
                Host::Antigravity => AnsiColor::Blue,
            }
            .on_default()
            .bold(),
        )
    }

    pub(crate) fn title(self, name: &str) -> String {
        let heading = self.style(AnsiColor::Cyan.on_default().bold());
        let bold = self.bold();
        format!("{heading}Birdsong{heading:#}  /  {bold}{name}{bold:#}")
    }
}

pub(crate) fn sessions(n: usize) -> String {
    if n == 1 {
        "1 session".into()
    } else {
        format!("{n} sessions")
    }
}

pub(crate) fn duration(ms: u64) -> String {
    let seconds = ms / 1000;
    let mut parts = Vec::new();
    for (n, unit) in [
        (seconds / 86400, "d"),
        (seconds / 3600 % 24, "h"),
        (seconds / 60 % 60, "m"),
        (seconds % 60, "s"),
    ] {
        if n > 0 {
            parts.push(format!("{n}{unit}"));
        }
    }
    if parts.is_empty() {
        "<1s".into()
    } else {
        parts.join(" ")
    }
}

pub(crate) fn status(s: &Status, output: Output) -> String {
    let palette = output.palette(io::stdout());
    let title = palette.title("Status");
    let ok = palette.good();
    let bold = palette.bold();
    let muted = palette.muted();
    let indent = "  ";
    let locks = if s.locks > 0 {
        format!(
            "  ·  {} {}",
            s.locks,
            if s.locks == 1 { "lock" } else { "locks" }
        )
    } else {
        String::new()
    };
    let mut text = format!(
        "{title}    {ok}Online{ok:#} for {}\n\n\
        {indent}{muted}Roster    {muted:#}  {bold}{}{bold:#}{locks}  ·  {} {}  ·  sequence {}\n\
        {indent}{muted}Retention {muted:#}  {} session lease  ·  {} edit window  ·  {} approval lease\n\
        {indent}{muted}Activity  {muted:#}  {} recorded  ·  {} refreshed  ·  {} expired  ·  {} retracted",
        duration(s.uptime_ms),
        sessions(s.sessions),
        s.entries,
        if s.entries == 1 { "entry" } else { "entries" },
        s.sequence,
        duration(s.lease_ms),
        duration(s.edit_window_ms),
        duration(s.approval_lease_ms.unwrap_or(s.lease_ms)),
        s.recorded,
        s.refreshed,
        s.expired,
        s.retracted
    );
    if s.sessions == 0 {
        write!(
            text,
            "\n\nNo recent sessions. Check agent setup with {bold}birdsong doctor{bold:#}."
        )
        .unwrap();
    }
    text
}

pub(crate) fn error(err: &crate::Error, output: Output, status: bool) {
    if output.json {
        eprintln!(
            "{}",
            serde_json::json!({"version":1,"ok":false,"error":err})
        );
    } else if matches!(err.code, Code::DoctorFailed | Code::PluginError) {
        eprintln!("{}", err.message);
    } else {
        let palette = output.palette(io::stderr());
        let bad = palette.bad();
        if status {
            let title = palette.title("Status");
            let label = if err.code == Code::Unavailable {
                "Unreachable"
            } else {
                "Check failed"
            };
            eprintln!("{title}    {bad}{label}{bad:#}\n\n{}", err.message);
        } else {
            eprintln!("{bad}Birdsong  /  Error{bad:#}    {}", err.message);
        }
    }
}

impl Tool {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Shell => "shell command",
            Self::Read => "file read",
            Self::Search => "file search",
            Self::Edit => "file edit",
            Self::Web => "web lookup",
            Self::Agent => "subagent call",
            Self::Plan => "planning tool",
            Self::Question => "question",
            Self::Integration => "integration",
            Self::Other => "tool call",
        }
    }
}

/// Use verbs for ongoing operations and retain the reason for an alert.
pub(crate) fn activity(phase: Phase, tool: Option<Tool>) -> String {
    let Some(tool) = tool else {
        return phase.label().to_owned();
    };
    match phase {
        Phase::Reading | Phase::Editing | Phase::RunningTool => match tool {
            Tool::Shell => "running shell",
            Tool::Read => "reading file",
            Tool::Search => "searching files",
            Tool::Edit => "editing file",
            Tool::Web => "browsing web",
            Tool::Agent => "using subagent",
            Tool::Plan => "planning",
            Tool::Question => "asking user",
            Tool::Integration => "using integration",
            Tool::Other => "using tool",
        }
        .to_owned(),
        Phase::PermissionRequested => format!("awaiting permission · {}", tool.label()),
        Phase::Failed => format!("failed · {}", tool.label()),
        _ => phase.label().to_owned(),
    }
}
