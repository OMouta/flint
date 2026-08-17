//! Messages exchanged between the core and its clients.
//!
//! # Framing
//!
//! Every message is a little-endian `u32` byte count followed by that many bytes of UTF-8
//! JSON. Frames larger than [`MAX_FRAME_BYTES`] are refused rather than allocated, so a
//! corrupt or hostile length cannot exhaust memory.
//!
//! JSON is the starting point rather than a compact binary format: the traffic here is
//! low-frequency control messages, and being able to read a capture during development is
//! worth more than the bytes saved. Spec §10.2 expects the encoding to evolve — that is what
//! [`crate::PROTOCOL_VERSION`] and the handshake exist for.
//!
//! # Conversation
//!
//! 1. The client sends [`ClientHello`] and waits for [`ServerHello`].
//! 2. If accepted, the client sends [`ClientMessage`]s and reads [`ServerMessage`]s.
//!
//! Request and subscription share one id space. A plain call answers with exactly one
//! [`ServerMessage::Response`] or [`ServerMessage::Error`]. A subscription answers with any
//! number of [`ServerMessage::Event`]s and ends with [`ServerMessage::Completed`] or an error.
//! Either kind can be stopped early with [`ClientMessage::Cancel`].

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Named pipe the core listens on (spec §34).
pub const PIPE_NAME: &str = r"\\.\pipe\flint-core";

/// Largest accepted frame. Generous for a result page, far below anything that threatens the
/// process.
pub const MAX_FRAME_BYTES: u32 = 8 * 1024 * 1024;

/// Correlates a response, or a stream of events, with the request that asked for it.
///
/// Chosen by the client and only required to be unique for the life of one connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RequestId(pub u64);

/// First message on a connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientHello {
    /// The protocol the client was built against.
    pub protocol_version: u32,
    /// Who is connecting. Recorded in logs to make diagnostics legible (spec §23).
    pub client_name: String,
    pub client_version: String,
}

/// The core's answer to [`ClientHello`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerHello {
    Accepted {
        protocol_version: u32,
        core_version: String,
    },
    /// The connection is closed immediately after this is sent.
    Rejected { error: ProtocolError },
}

/// Anything the client can send after a successful handshake.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    /// Invoke `method`. Answered by a response, an error, or a stream of events.
    Request {
        id: RequestId,
        method: String,
        #[serde(default)]
        params: Value,
    },

    /// Abandon an in-flight request or subscription.
    ///
    /// Best effort: a response already on the wire may still arrive. The core answers a
    /// cancelled request with [`ErrorCode::Cancelled`] if it had not finished.
    Cancel { id: RequestId },
}

/// Anything the core can send after a successful handshake.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    /// Terminal success for a plain call.
    Response { id: RequestId, result: Value },

    /// Terminal failure for either kind.
    Error { id: RequestId, error: ProtocolError },

    /// One update in a subscription. Never terminal.
    Event { id: RequestId, payload: Value },

    /// Terminal success for a subscription.
    Completed { id: RequestId },
}

/// A structured failure (spec §10.1).
///
/// `code` is for the client's control flow; `message` is for logs and diagnostics. Neither
/// should ever carry a secret (spec §23).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtocolError {
    pub code: ErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
}

impl ProtocolError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            detail: None,
        }
    }

    /// Attaches machine-readable context, for cases where the client can act on specifics
    /// rather than just show the message.
    #[must_use]
    pub fn with_detail(mut self, detail: Value) -> Self {
        self.detail = Some(detail);
        self
    }
}

/// Machine-readable failure categories.
///
/// Adding a variant is a protocol change: clients match on these, and an unknown code fails to
/// deserialize rather than being silently misread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// The client's protocol version cannot be served. Terminal for the connection.
    UnsupportedProtocolVersion,
    /// A frame was not valid JSON, or not a message this side expected.
    MalformedMessage,
    /// No such method.
    UnknownMethod,
    /// The method exists but `params` did not match it.
    InvalidParams,
    /// The client cancelled, and the work had not already finished.
    Cancelled,
    /// The caller lacks a required permission (spec §11.5).
    PermissionDenied,
    /// A subsystem the method needs is not currently available. Retryable (spec §32).
    Unavailable,
    /// An unexpected failure in the core. Details go to the log, not the client.
    Internal,
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "a panic is the failure signal in tests")]
mod tests {
    use super::*;
    use serde_json::json;

    /// The C# client hand-writes types against this shape, so the exact JSON is the contract.
    /// If this test needs updating, `PROTOCOL_VERSION` probably needs bumping too.
    #[test]
    fn request_serializes_to_the_documented_shape() {
        let message = ClientMessage::Request {
            id: RequestId(7),
            method: "ping".to_owned(),
            params: json!({ "echo": "hi" }),
        };

        assert_eq!(
            serde_json::to_value(&message).expect("should serialize"),
            json!({
                "type": "request",
                "id": 7,
                "method": "ping",
                "params": { "echo": "hi" }
            })
        );
    }

    #[test]
    fn error_omits_absent_detail() {
        let message = ServerMessage::Error {
            id: RequestId(1),
            error: ProtocolError::new(ErrorCode::UnknownMethod, "no such method: nope"),
        };

        assert_eq!(
            serde_json::to_value(&message).expect("should serialize"),
            json!({
                "type": "error",
                "id": 1,
                "error": {
                    "code": "unknown_method",
                    "message": "no such method: nope"
                }
            })
        );
    }

    #[test]
    fn params_default_to_null_when_absent() {
        let decoded: ClientMessage =
            serde_json::from_value(json!({ "type": "request", "id": 2, "method": "ping" }))
                .expect("should deserialize without params");

        assert_eq!(
            decoded,
            ClientMessage::Request {
                id: RequestId(2),
                method: "ping".to_owned(),
                params: Value::Null,
            }
        );
    }

    #[test]
    fn handshake_round_trips() {
        let hello = ServerHello::Accepted {
            protocol_version: crate::PROTOCOL_VERSION,
            core_version: "0.1.0".to_owned(),
        };

        let text = serde_json::to_string(&hello).expect("should serialize");
        let decoded: ServerHello = serde_json::from_str(&text).expect("should deserialize");

        assert_eq!(decoded, hello);
    }

    #[test]
    fn every_server_message_round_trips() {
        let messages = [
            ServerMessage::Response {
                id: RequestId(1),
                result: json!({ "ok": true }),
            },
            ServerMessage::Event {
                id: RequestId(2),
                payload: json!([1, 2, 3]),
            },
            ServerMessage::Completed { id: RequestId(3) },
            ServerMessage::Error {
                id: RequestId(4),
                error: ProtocolError::new(ErrorCode::Cancelled, "cancelled"),
            },
        ];

        for message in messages {
            let text = serde_json::to_string(&message).expect("should serialize");
            let decoded: ServerMessage = serde_json::from_str(&text).expect("should deserialize");
            assert_eq!(decoded, message);
        }
    }

    #[test]
    fn an_unknown_error_code_is_rejected_rather_than_guessed() {
        let result: Result<ProtocolError, _> = serde_json::from_value(json!({
            "code": "invented_code",
            "message": "from a newer core"
        }));

        assert!(result.is_err());
    }
}
