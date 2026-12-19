// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Socket versioning is independent of the public CLI and report formats.

use ruthere_wire::{PROTOCOL_VERSION_V1, WireEnvelope};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

#[cfg(unix)]
use super::Response;
use crate::{Code, Error};

const BIRDSONG_VERSION: u16 = 1;

/// Birdsong owns the application schema, independently of the envelope.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Message<T> {
    birdsong_version: u16,
    message: T,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Frame<T> {
    version: u16,
    payload: Message<T>,
}

pub(super) fn frame<T>(message: T) -> WireEnvelope<Message<T>> {
    WireEnvelope::v1(Message {
        birdsong_version: BIRDSONG_VERSION,
        message,
    })
}

/// A pre-release client can only read the original envelope. Use it solely
/// for the upgrade diagnostic, never for a successful exchange.
#[cfg(unix)]
pub(super) fn reply(response: &Response) -> impl Serialize + '_ {
    #[derive(Serialize)]
    #[serde(untagged)]
    enum Reply<'a> {
        Current(WireEnvelope<Message<&'a Response>>),
        Upgrade(WireEnvelope<&'a Response>),
    }
    match response {
        Response::Failed(error) if error.code == Code::ProtocolMismatch => {
            Reply::Upgrade(WireEnvelope::v1(response))
        }
        _ => Reply::Current(frame(response)),
    }
}

#[derive(Debug)]
pub(super) enum DecodeError {
    Legacy,
    MissingVersion,
    Unsupported(u64),
    UnsupportedWire(u64),
    Invalid,
}

impl From<DecodeError> for Error {
    fn from(value: DecodeError) -> Self {
        let peer = match value {
            DecodeError::Legacy => "unversioned".to_owned(),
            DecodeError::MissingVersion => "missing birdsong_version".to_owned(),
            DecodeError::Unsupported(version) => format!("Birdsong v{version}"),
            DecodeError::UnsupportedWire(version) => format!("ruthere_wire v{version}"),
            DecodeError::Invalid => return Self::invalid("Invalid Birdsong socket message"),
        };
        Self::new(
            Code::ProtocolMismatch,
            format!(
                "Incompatible protocol ({peer}, expected Birdsong v{BIRDSONG_VERSION} with ruthere_wire v{PROTOCOL_VERSION_V1}). Update the CLI and restart birdsong serve."
            ),
        )
    }
}

pub(super) fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, DecodeError> {
    match serde_json::from_slice::<Frame<T>>(bytes) {
        Ok(frame) if frame.version != PROTOCOL_VERSION_V1 => {
            Err(DecodeError::UnsupportedWire(frame.version.into()))
        }
        Ok(frame) if frame.payload.birdsong_version != BIRDSONG_VERSION => Err(
            DecodeError::Unsupported(frame.payload.birdsong_version.into()),
        ),
        Ok(frame) if bytes.iter().find(|b| !b.is_ascii_whitespace()) == Some(&b'{') => {
            Ok(frame.payload.message)
        }
        Ok(_) => Err(DecodeError::Invalid),
        Err(_) => {
            // Future messages might not deserialize as T. Inspect both version
            // fields on this path without repeating work on valid frames.
            let value: serde_json::Value =
                serde_json::from_slice(bytes).map_err(|_| DecodeError::Invalid)?;
            match value.get("version").and_then(serde_json::Value::as_u64) {
                Some(v) if v != u64::from(PROTOCOL_VERSION_V1) => {
                    Err(DecodeError::UnsupportedWire(v))
                }
                Some(_) if value.get("payload").is_some() => {
                    match value["payload"].get("birdsong_version") {
                        None => Err(DecodeError::MissingVersion),
                        Some(v) => match v.as_u64() {
                            Some(n) if n != u64::from(BIRDSONG_VERSION) => {
                                Err(DecodeError::Unsupported(n))
                            }
                            _ => Err(DecodeError::Invalid),
                        },
                    }
                }
                None if serde_json::from_slice::<T>(bytes).is_ok() => Err(DecodeError::Legacy),
                _ => Err(DecodeError::Invalid),
            }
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
            decode::<Request>(&serde_json::to_vec(&frame(Request::Status)).unwrap()),
            Ok(Request::Status)
        ));
        assert!(matches!(
            decode::<Request>(br#"{"version":1,"payload":"Status"}"#),
            Err(DecodeError::MissingVersion)
        ));
        assert!(matches!(
            decode::<Response>(
                br#"{"version":1,"payload":{"birdsong_version":4,"message":"future"}}"#
            ),
            Err(DecodeError::Unsupported(4))
        ));
        assert!(matches!(
            decode::<Response>(br#"{"version":3,"future":true}"#),
            Err(DecodeError::UnsupportedWire(3))
        ));
        assert!(matches!(
            decode::<Request>(
                br#"{"version":1,"payload":{"birdsong_version":1,"message":"unknown"}}"#
            ),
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
