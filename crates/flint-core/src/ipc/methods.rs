//! Method dispatch.
//!
//! The core exposes domain-level operations rather than implementation details (spec §9.2), so
//! this table stays small and each entry means something to the product.

use flint_proto::ipc::{ErrorCode, ProtocolError};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc};
use tracing::{debug, info, warn};

use crate::context::CoreContext;

/// How many events can queue for one subscriber before the oldest is dropped.
const EVENT_BUFFER: usize = 8;

/// Palette activation budget in milliseconds (spec §15.1).
const PALETTE_BUDGET_MS: f64 = 100.0;

/// What a method produces.
///
/// A plain call answers once; a subscription answers many times and then completes. Both are
/// requests on the wire, so the difference lives here rather than in a separate entry point.
#[derive(Debug)]
pub enum MethodOutcome {
    Value(Value),
    Stream(mpsc::Receiver<Value>),
}

/// Routes one request to its handler.
pub async fn dispatch(
    ctx: &CoreContext,
    method: &str,
    params: Value,
) -> Result<MethodOutcome, ProtocolError> {
    match method {
        "ping" => Ok(MethodOutcome::Value(ping(params))),
        "core.info" => Ok(MethodOutcome::Value(core_info(ctx))),
        "palette.activations" => palette_activations(ctx, params),
        "palette.activate" => palette_activate(ctx),
        "palette.report_latency" => palette_report_latency(params),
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

/// What the core is and how it is configured, for the diagnostics page (spec §23).
fn core_info(ctx: &CoreContext) -> Value {
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "protocol_version": flint_proto::PROTOCOL_VERSION,
        "hotkey": ctx.hotkey().map(|hotkey| hotkey.to_string()),
    })
}

/// Streams a message every time the global hotkey is pressed.
///
/// This is how the palette learns it should appear: the core owns the shortcut, the UI owns the
/// window, and this subscription is the seam between them (spec §9.3, §9.4).
fn palette_activations(ctx: &CoreContext, params: Value) -> Result<MethodOutcome, ProtocolError> {
    let mut activations = ctx.subscribe_activations().ok_or_else(|| {
        ProtocolError::new(
            ErrorCode::Unavailable,
            "no global hotkey is registered, so activations cannot be observed",
        )
    })?;

    // Optional: a subscriber that does not own a window has no use for foreground rights.
    let subscriber_pid = params
        .get("process_id")
        .and_then(Value::as_u64)
        .and_then(|pid| u32::try_from(pid).ok());

    let (sender, receiver) = mpsc::channel(EVENT_BUFFER);

    tokio::spawn(async move {
        loop {
            match activations.recv().await {
                Ok(activation) => {
                    // Windows only lets the process that owns the foreground, or one it has
                    // granted permission, raise a window. The key press arrives here, not in
                    // the UI, so without this handoff the palette would appear behind whatever
                    // the user was using (spec §20).
                    if let Some(pid) = subscriber_pid {
                        crate::foreground::grant_to(pid);
                    }

                    let event = json!({ "qpc": activation.qpc });
                    if sender.send(event).await.is_err() {
                        // The subscriber went away.
                        return;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(missed)) => {
                    // Only the newest press matters, so falling behind is survivable.
                    warn!(missed, "a palette activation subscriber fell behind");
                }
                Err(broadcast::error::RecvError::Closed) => {
                    debug!("hotkey registration closed; ending the activation stream");
                    return;
                }
            }
        }
    });

    Ok(MethodOutcome::Stream(receiver))
}

/// Raises the palette without a key press.
///
/// Spec §9.3 puts "presenting or activating the palette" in the core, and a hotkey is only one
/// way to ask. Spec §20 also warns that a programmatic activation must not steal focus
/// unexpectedly, which is why this goes through the same path a real press does rather than
/// reaching into the window directly.
fn palette_activate(ctx: &CoreContext) -> Result<MethodOutcome, ProtocolError> {
    if !ctx.activate() {
        return Err(ProtocolError::new(
            ErrorCode::Unavailable,
            "the palette is not listening for activations",
        ));
    }

    Ok(MethodOutcome::Value(json!({ "activated": true })))
}

/// Records how long the palette took to appear.
///
/// The UI measures this because only it knows when the window was actually on screen, but the
/// core logs it so there is one place to look when the palette feels slow (spec §23, §24).
fn palette_report_latency(params: Value) -> Result<MethodOutcome, ProtocolError> {
    let visible_us = params.get("hotkey_to_visible_us").and_then(Value::as_u64);
    let ready_us = params
        .get("visible_to_input_ready_us")
        .and_then(Value::as_u64);

    let (Some(visible_us), Some(ready_us)) = (visible_us, ready_us) else {
        return Err(ProtocolError::new(
            ErrorCode::InvalidParams,
            "hotkey_to_visible_us and visible_to_input_ready_us are both required",
        ));
    };

    let total_ms = (visible_us + ready_us) as f64 / 1000.0;

    // Spec §15.1 makes this a budget, not a statistic, so exceeding it is a warning rather than
    // another line of trivia in the log.
    if total_ms > PALETTE_BUDGET_MS {
        warn!(
            hotkey_to_visible_us = visible_us,
            visible_to_input_ready_us = ready_us,
            total_ms,
            budget_ms = PALETTE_BUDGET_MS,
            "palette activation exceeded its latency budget"
        );
    } else {
        info!(
            hotkey_to_visible_us = visible_us,
            visible_to_input_ready_us = ready_us,
            total_ms,
            "palette activation latency"
        );
    }

    Ok(MethodOutcome::Value(json!({ "recorded": true })))
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "a panic is the failure signal in tests")]
mod tests {
    use super::*;

    fn empty_context() -> CoreContext {
        CoreContext::default()
    }

    #[tokio::test]
    async fn ping_answers() {
        let outcome = dispatch(&empty_context(), "ping", Value::Null)
            .await
            .expect("ping should work");

        match outcome {
            MethodOutcome::Value(value) => assert_eq!(value, json!({ "pong": true })),
            other => panic!("expected a value, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_unknown_method_is_reported_as_such() {
        let error = dispatch(&empty_context(), "nope", Value::Null)
            .await
            .expect_err("should be rejected");

        assert_eq!(error.code, ErrorCode::UnknownMethod);
        assert!(error.message.contains("nope"));
    }

    #[tokio::test]
    async fn core_info_reports_no_hotkey_when_registration_failed() {
        let outcome = dispatch(&empty_context(), "core.info", Value::Null)
            .await
            .expect("core.info should work");

        match outcome {
            MethodOutcome::Value(value) => {
                assert_eq!(
                    value["protocol_version"],
                    json!(flint_proto::PROTOCOL_VERSION)
                );
                assert_eq!(value["hotkey"], Value::Null);
            }
            other => panic!("expected a value, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn subscribing_without_a_hotkey_reports_it_as_unavailable() {
        let error = dispatch(&empty_context(), "palette.activations", Value::Null)
            .await
            .expect_err("should be unavailable");

        // Unavailable rather than Internal: nothing is broken, the feature just is not there.
        assert_eq!(error.code, ErrorCode::Unavailable);
    }

    #[tokio::test]
    async fn activations_reach_a_subscriber() {
        let hotkey = "Ctrl+Alt+Shift+F21".parse().expect("should parse");
        let registration =
            crate::hotkey::HotkeyRegistration::register(hotkey).expect("should register");
        let ctx = CoreContext::new(Some(registration));

        let outcome = dispatch(&ctx, "palette.activations", Value::Null)
            .await
            .expect("should subscribe");

        let MethodOutcome::Stream(mut events) = outcome else {
            panic!("expected a stream");
        };

        // Publishes the way the hotkey thread would, so the test covers the plumbing without
        // depending on a real key press reaching this process.
        ctx.activations_sender()
            .expect("hotkey is registered")
            .send(crate::hotkey::Activation { qpc: 7 })
            .expect("the stream task is subscribed");

        let event = tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
            .await
            .expect("should not time out")
            .expect("stream should yield an event");

        assert_eq!(event, json!({ "qpc": 7 }));
    }

    #[tokio::test]
    async fn a_stream_ends_when_the_hotkey_goes_away() {
        let hotkey = "Ctrl+Alt+Shift+F20".parse().expect("should parse");
        let registration =
            crate::hotkey::HotkeyRegistration::register(hotkey).expect("should register");
        let ctx = CoreContext::new(Some(registration));

        let MethodOutcome::Stream(mut events) = dispatch(&ctx, "palette.activations", Value::Null)
            .await
            .expect("should subscribe")
        else {
            panic!("expected a stream");
        };

        // Unregistering closes the broadcast, which must complete the subscription rather than
        // leaving the client waiting forever.
        drop(ctx);

        let ended = tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
            .await
            .expect("should not time out");

        assert!(ended.is_none(), "the stream should have completed");
    }
}
