// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Stable CLI and socket error names. Keep existing JSON spellings across upgrades.

use serde::{Deserialize, Serialize};
use std::io;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Code {
    BrokenPipe,
    Busy,
    Capacity,
    DoctorFailed,
    HostError,
    HostMissing,
    HostOutput,
    HostTimeout,
    IdentityKey,
    InvalidInput,
    Io,
    Listener,
    MarketplaceConflict,
    MarketplaceMissing,
    PluginError,
    PluginUpdateRequired,
    ProtocolMismatch,
    StreamClosed,
    Timeout,
    Unavailable,
    Usage,
    VerificationFailed,

    #[serde(other)]
    Unknown,
}

pub(crate) type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Error {
    pub(crate) code: Code,
    pub(crate) message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) details: Option<serde_json::Value>,
}

impl Error {
    pub(crate) fn new(code: Code, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            details: None,
        }
    }
    pub(crate) fn invalid(message: &str) -> Self {
        Self::new(Code::InvalidInput, message)
    }
}

impl From<io::Error> for Error {
    fn from(value: io::Error) -> Self {
        Self::new(
            if value.kind() == io::ErrorKind::BrokenPipe {
                Code::BrokenPipe
            } else {
                Code::Io
            },
            value.to_string(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserve_wire_names_and_accept_future_diagnostics() {
        for name in [
            "broken_pipe",
            "busy",
            "capacity",
            "doctor_failed",
            "host_error",
            "host_missing",
            "host_output",
            "host_timeout",
            "identity_key",
            "invalid_input",
            "io",
            "listener",
            "marketplace_conflict",
            "marketplace_missing",
            "plugin_error",
            "plugin_update_required",
            "protocol_mismatch",
            "stream_closed",
            "timeout",
            "unavailable",
            "usage",
            "verification_failed",
        ] {
            let code: Code = serde_json::from_value(name.into()).unwrap();
            assert_ne!(code, Code::Unknown);
            assert_eq!(serde_json::to_value(code).unwrap(), name);
        }
        let err: Error =
            serde_json::from_str(r#"{"code":"future_code","message":"Retry later"}"#).unwrap();
        assert_eq!(err.code, Code::Unknown);
        assert_eq!(err.message, "Retry later");
    }
}
