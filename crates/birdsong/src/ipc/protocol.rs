// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Socket versioning is independent of the public CLI and report formats.

use ruthere_wire::{PROTOCOL_VERSION_V1 as VERSION, WireEnvelope};
use serde::{Deserialize, de::DeserializeOwned};

use crate::Code;
use crate::Error;

// Keep strict field rejection when receiving a v1 envelope.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Frame<T> {
    version: u16,
    payload: T,
}

pub(super) fn frame<T>(payload: T) -> WireEnvelope<T> {
    WireEnvelope::v1(payload)
}

#[derive(Debug)]
pub(super) enum DecodeError {
    Legacy,
    Unsupported(u64),
    Invalid,
}

impl From<DecodeError> for Error {
    fn from(value: DecodeError) -> Self {
        let peer = match value {
            DecodeError::Legacy => "unversioned".to_owned(),
            DecodeError::Unsupported(version) => format!("v{version}"),
            DecodeError::Invalid => return Self::invalid("Invalid Birdsong socket message"),
        };
        Self::new(
            Code::ProtocolMismatch,
            format!(
                "Incompatible Birdsong socket protocol ({peer}, expected v{VERSION}). Update the CLI and restart birdsong serve."
            ),
        )
    }
}

pub(super) fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, DecodeError> {
    match serde_json::from_slice::<Frame<T>>(bytes) {
        Ok(Frame {
            version: VERSION,
            payload,
        }) if bytes.iter().find(|b| !b.is_ascii_whitespace()) == Some(&b'{') => Ok(payload),
        Ok(Frame {
            version: VERSION, ..
        }) => Err(DecodeError::Invalid),
        Ok(other) => Err(DecodeError::Unsupported(other.version.into())),
        Err(_) => {
            // A future payload may not deserialize as T. Inspect the version
            // independently on this path without repeating work on normal frames.
            let value: serde_json::Value =
                serde_json::from_slice(bytes).map_err(|_| DecodeError::Invalid)?;
            if let Some(v) = value.get("version").and_then(serde_json::Value::as_u64)
                && v != u64::from(VERSION)
            {
                return Err(DecodeError::Unsupported(v));
            }
            if value.get("version").is_none() && serde_json::from_slice::<T>(bytes).is_ok() {
                return Err(DecodeError::Legacy);
            }
            Err(DecodeError::Invalid)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Request, Response};
    use super::*;

    #[test]
    fn distinguish_unknown_protocol_from_invalid_payload_and_legacy_peer() {
        assert!(matches!(
            decode::<Request>(br#"{"version":1,"payload":"Status"}"#),
            Ok(Request::Status)
        ));
        assert!(matches!(
            decode::<Request>(br#"{"version":2,"payload":"Status"}"#),
            Err(DecodeError::Unsupported(2))
        ));
        assert!(matches!(
            decode::<Response>(br#"{"version":3,"future":true}"#),
            Err(DecodeError::Unsupported(3))
        ));
        assert!(matches!(
            decode::<Request>(br#"{"version":1,"payload":"unknown"}"#),
            Err(DecodeError::Invalid)
        ));
        assert!(matches!(
            decode::<Request>(br#""Status""#),
            Err(DecodeError::Legacy)
        ));
        assert!(matches!(
            decode::<Response>(br#"{"Failed":{"code":"invalid_input","message":"bad"}}"#),
            Err(DecodeError::Legacy)
        ));
    }
}
