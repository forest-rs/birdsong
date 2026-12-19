// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Shared sampling cadence for the embedded and standalone observers.

use std::io::{self, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::json;

use crate::event::{self, Workspace};
use crate::identity::Identity;
use crate::ipc::{Client, Request, Response};
use crate::probe::{LockObservation, Probe, Reading};
use crate::ui::Output;
use crate::{Code, Error, Result, emit};

// With polls at most 4 s apart, a stable positive sample is normally
// renewed in under 8 s, leaving headroom in the 15 s observation lease.
pub(crate) const REFRESH_MS: u64 = 4000;

pub(crate) struct Target {
    workspace: Workspace,
    probe: Probe,
    last: Option<(Vec<Reading>, Instant)>,
}

impl Target {
    fn sample(&self) -> LockObservation {
        LockObservation {
            workspace: self.workspace.clone(),
            locks: self.probe.read(),
        }
    }

    /// Send changes immediately. Renew positive readings without repeating
    /// terminal notifications. Quiet, unchanged targets produce no traffic.
    pub(crate) fn next_sample(&mut self) -> Option<(LockObservation, bool)> {
        let sample = self.sample();
        let now = Instant::now();
        let changed = self
            .last
            .as_ref()
            .is_none_or(|(prev, _)| *prev != sample.locks);
        if let Some((_, sent_at)) = &self.last
            && !changed
            && (!sample.locks.iter().any(|r| r.held)
                || now.duration_since(*sent_at) < Duration::from_millis(REFRESH_MS))
        {
            return None;
        }
        self.last = Some((sample.locks.clone(), now));
        Some((sample, changed))
    }

    pub(crate) fn retry(&mut self) {
        self.last = None;
    }
}

pub(crate) fn targets(identity: &Identity, dirs: Vec<PathBuf>) -> Result<Vec<Target>> {
    dirs.into_iter()
        .map(|dir| {
            let (workspace, root) = event::workspace(identity, &dir)?;
            Ok(Target {
                workspace,
                probe: Probe::new(identity, &dir, root),
                last: None,
            })
        })
        .collect()
}

pub(crate) fn run(
    client: &Client,
    repos: Vec<PathBuf>,
    interval_ms: u64,
    once: bool,
    output: Output,
) -> Result<()> {
    let identity = client.identity()?;
    let dirs = if repos.is_empty() {
        vec![PathBuf::from(".")]
    } else {
        repos
    };
    let mut targets = targets(&identity, dirs)?;
    if once {
        let mut receipts = Vec::with_capacity(targets.len());
        for target in targets {
            let Response::Observed(receipt) = client.call(Request::Observe(target.sample()))?
            else {
                return Err(Error::invalid("Expected observation receipt"));
            };
            receipts.push(receipt);
        }
        if output.json {
            return emit(&json!({ "observations": receipts }));
        }
        let palette = output.palette(io::stdout());
        let bold = palette.bold();
        let muted = palette.muted();
        let warn = palette.warn();
        let mut out = io::stdout().lock();
        writeln!(out, "{}", palette.title("Observe"))?;
        for receipt in &receipts {
            if receipt.checked.is_empty() {
                writeln!(
                    out,
                    "  {bold}{}{bold:#}  {muted}no probes available{muted:#}",
                    receipt.workspace.name
                )?;
            } else if receipt.locks.is_empty() {
                writeln!(
                    out,
                    "  {bold}{}{bold:#}  {muted}no locks observed{muted:#}",
                    receipt.workspace.name
                )?;
            } else {
                let names: Vec<_> = receipt.locks.iter().map(|l| l.label()).collect();
                writeln!(
                    out,
                    "  {bold}{}{bold:#}  {warn}{}{warn:#}",
                    receipt.workspace.name,
                    names.join(", ")
                )?;
            }
        }
        return Ok(());
    }

    let interval = Duration::from_millis(interval_ms);
    loop {
        for target in &mut targets {
            let Some((sample, changed)) = target.next_sample() else {
                continue;
            };
            match client.call(Request::Observe(sample)) {
                Ok(Response::Observed(receipt)) => {
                    if output.json && changed {
                        emit(&receipt)?;
                    }
                }
                Ok(_) => return Err(Error::invalid("Expected observation receipt")),
                Err(err)
                    if matches!(
                        err.code,
                        Code::Unavailable | Code::Timeout | Code::Busy | Code::StreamClosed
                    ) =>
                {
                    target.retry();
                }
                Err(err) => return Err(err),
            }
        }
        std::thread::sleep(interval);
    }
}
