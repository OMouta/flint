//! Method dispatch.
//!
//! The core exposes domain-level operations rather than implementation details (spec §9.2), so
//! this table stays small and each entry means something to the product.

use flint_proto::ipc::{ErrorCode, ProtocolError};
use serde_json::{Value, json};

/// Routes one request to its handler.
pub async fn dispatch(method: &str, params: Value) -> Result<Value, ProtocolError> {
    match method {
        "ping" => Ok(ping(params)),
        _ => Err(ProtocolError::new(
            ErrorCode::UnknownMethod,
            format!("no such method: {method}"),
        )),
    }
}

/// Liveness check. Used by clients to confirm the core is reachable after a reconnect.
fn ping(_params: Value) -> Value {
    json!({ "pong": true })
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "a panic is the failure signal in tests")]
mod tests {
    use super::*;

    #[tokio::test]
    async fn ping_answers() {
        let result = dispatch("ping", Value::Null)
            .await
            .expect("ping should work");
        assert_eq!(result, json!({ "pong": true }));
    }

    #[tokio::test]
    async fn an_unknown_method_is_reported_as_such() {
        let error = dispatch("nope", Value::Null)
            .await
            .expect_err("should be rejected");

        assert_eq!(error.code, ErrorCode::UnknownMethod);
        assert!(error.message.contains("nope"));
    }
}
