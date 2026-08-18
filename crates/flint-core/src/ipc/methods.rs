//! Method dispatch.
//!
//! The core exposes domain-level operations rather than implementation details, so this table
//! stays small and each entry means something to the product.

use std::time::{Duration, Instant};

use flint_proto::ipc::{ErrorCode, ProtocolError};
use flint_proto::library::{ItemKind, LaunchTarget};
use flint_proto::search::{LOCAL_ORIGIN, SearchPage, SearchResult};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc};
use tracing::{debug, error, info, warn};

use crate::clock::now_ms;
use crate::context::CoreContext;
use crate::search;
use crate::search::matching::Query;
use crate::search::rank::{self, Ranked};

/// How many events can queue for one subscriber before the oldest is dropped.
const EVENT_BUFFER: usize = 8;

/// Palette activation budget in milliseconds.
const PALETTE_BUDGET_MS: f64 = 100.0;

/// How long the local index may take to answer before it is worth complaining about.
const LOCAL_QUERY_BUDGET: Duration = Duration::from_millis(10);

/// Results returned when the client does not ask for a number.
///
/// More than the palette shows at once, so scrolling has somewhere to go, and far short of
/// anything that would make serializing the page the expensive part.
const DEFAULT_RESULT_LIMIT: usize = 30;

/// The most any client can ask for. A palette is not a list view.
const MAX_RESULT_LIMIT: usize = 200;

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
        "search.query" => search_query(ctx, params),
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

/// What the core is and how it is configured, for the diagnostics page.
fn core_info(ctx: &CoreContext) -> Value {
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "protocol_version": flint_proto::PROTOCOL_VERSION,
        "hotkey": ctx.hotkey().map(|hotkey| hotkey.to_string()),
    })
}

/// Answers a query, local results first.
///
/// A subscription rather than a call, because results do not all arrive at once. The index
/// answers from memory before this returns, so the first page is already queued by the time the
/// client sees the stream; slower producers — extensions searching something remote — will send
/// their own pages behind it without ever delaying this one.
fn search_query(ctx: &CoreContext, params: Value) -> Result<MethodOutcome, ProtocolError> {
    let text = params
        .get("query")
        .and_then(Value::as_str)
        .ok_or_else(|| ProtocolError::new(ErrorCode::InvalidParams, "query is required"))?;

    let limit = params
        .get("limit")
        .and_then(Value::as_u64)
        .map_or(DEFAULT_RESULT_LIMIT, |limit| {
            (limit as usize).min(MAX_RESULT_LIMIT)
        });

    let results = match Query::new(text) {
        Some(query) => {
            let started = Instant::now();
            let index = search::read(ctx.index());
            let ranked = rank::search(&index, &query, now_ms(), limit);
            let results: Vec<SearchResult> = ranked.iter().map(result_for).collect();

            // A budget, not a statistic. Logged at debug so a slow query is findable without
            // a line per keystroke at normal levels.
            let elapsed = started.elapsed();
            if elapsed > LOCAL_QUERY_BUDGET {
                warn!(
                    micros = elapsed.as_micros(),
                    entries = index.len(),
                    results = results.len(),
                    "a local query exceeded its latency budget"
                );
            } else {
                debug!(
                    micros = elapsed.as_micros(),
                    results = results.len(),
                    "local query"
                );
            }

            results
        }
        // An empty query is not an error: the palette clears itself with one.
        None => Vec::new(),
    };

    let page = SearchPage {
        origin: LOCAL_ORIGIN.to_owned(),
        results,
    };

    let (sender, receiver) = mpsc::channel(EVENT_BUFFER);

    // The page is queued before the stream is handed back, so nothing can be waiting on it.
    // Dropping the sender ends the stream; when extension providers exist, this is where they
    // take it over instead.
    match serde_json::to_value(page) {
        Ok(payload) => {
            let _ = sender.try_send(payload);
        }
        Err(error) => {
            // Nothing a client can do about this, and an empty completed stream reads as "no
            // results" rather than as a hang.
            error!(%error, "a result page could not be serialized");
        }
    }

    Ok(MethodOutcome::Stream(receiver))
}

/// Turns a ranked entry into the row the palette draws.
fn result_for(ranked: &Ranked<'_>) -> SearchResult {
    let entry = ranked.entry;

    SearchResult {
        id: entry.id.clone(),
        title: entry.display_name.clone(),
        subtitle: subtitle_for(&entry.launch),
        source: entry.source_display_name.clone(),
        kind: entry.kind,
        icon_path: entry.icon_path.clone(),
        action_hint: Some(action_hint_for(entry.kind).to_owned()),
        score: ranked.score,
    }
}

/// What distinguishes this result from another with a similar name.
///
/// A launcher protocol URL says nothing a user recognizes — the source column already tells
/// them it is a Steam game — so those rows carry no subtitle at all rather than a line of
/// machine detail.
fn subtitle_for(launch: &LaunchTarget) -> Option<String> {
    match launch {
        LaunchTarget::Executable { path, .. } | LaunchTarget::Shortcut { path } => {
            Some(path.clone())
        }
        LaunchTarget::Url { url } if url.starts_with("http") => Some(url.clone()),
        LaunchTarget::Url { .. } | LaunchTarget::AppIdentity { .. } => None,
    }
}

/// What Enter does. Replaced by the real action model once actions exist.
fn action_hint_for(kind: ItemKind) -> &'static str {
    match kind {
        ItemKind::Game => "Play",
        ItemKind::Application | ItemKind::Utility | ItemKind::Website => "Open",
    }
}

/// Streams a message every time the global hotkey is pressed.
///
/// This is how the palette learns it should appear: the core owns the shortcut, the UI owns the
/// window, and this subscription is the seam between them.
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
                    // the user was using.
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
/// Presenting the palette belongs to the core, and a hotkey is only one way to ask. A
/// programmatic activation must not steal focus unexpectedly, which is why this goes through
/// the same path a real press does rather than reaching into the window directly.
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
/// core logs it so there is one place to look when the palette feels slow.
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

    // This is a budget, not a statistic, so exceeding it is a warning rather than another line
    // of trivia in the log.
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

    /// A context whose index holds a small library, without touching a database.
    fn context_with_library() -> CoreContext {
        use crate::search::{IndexEntry, SearchIndex, matching::Haystack, rank::UsageStats};

        let mut index = SearchIndex::default();
        for (id, name, kind, launch) in [
            (
                "steam:730",
                "Counter-Strike 2",
                ItemKind::Game,
                LaunchTarget::Url {
                    url: "steam://rungameid/730".to_owned(),
                },
            ),
            (
                "sm:code",
                "Visual Studio Code",
                ItemKind::Application,
                LaunchTarget::Shortcut {
                    path: r"C:\shortcuts\Code.lnk".to_owned(),
                },
            ),
        ] {
            index.insert(IndexEntry {
                id: id.to_owned(),
                kind,
                source: "test".to_owned(),
                source_display_name: "Test".to_owned(),
                display_name: name.to_owned(),
                name: Haystack::new(name),
                launch,
                icon_path: None,
                aliases: Vec::new(),
                favorite: false,
                hidden: false,
                priority: 0,
                usage: UsageStats::default(),
            });
        }

        CoreContext::default().with_index(crate::search::shared(index))
    }

    async fn first_page(ctx: &CoreContext, params: Value) -> SearchPage {
        let MethodOutcome::Stream(mut events) = dispatch(ctx, "search.query", params)
            .await
            .expect("the query should be accepted")
        else {
            panic!("a query answers as a stream");
        };

        let event = events.recv().await.expect("a page should arrive");
        serde_json::from_value(event).expect("the page should deserialize")
    }

    #[tokio::test]
    async fn a_query_answers_with_a_local_page() {
        let ctx = context_with_library();
        let page = first_page(&ctx, json!({ "query": "cs2" })).await;

        assert_eq!(page.origin, LOCAL_ORIGIN);
        assert_eq!(page.results.len(), 1);
        assert_eq!(page.results[0].id, "steam:730");
        assert_eq!(page.results[0].title, "Counter-Strike 2");
        assert_eq!(page.results[0].source, "Test");
        assert_eq!(page.results[0].action_hint.as_deref(), Some("Play"));
    }

    #[tokio::test]
    async fn the_local_page_is_ready_before_the_stream_is_handed_over() {
        // The point of the whole design: no waiting on anything for local results.
        let ctx = context_with_library();

        let MethodOutcome::Stream(mut events) =
            dispatch(&ctx, "search.query", json!({"query": "co"}))
                .await
                .expect("the query should be accepted")
        else {
            panic!("a query answers as a stream");
        };

        assert!(
            events.try_recv().is_ok(),
            "the first page should already be queued"
        );
    }

    #[tokio::test]
    async fn a_stream_completes_when_only_local_results_exist() {
        let ctx = context_with_library();

        let MethodOutcome::Stream(mut events) =
            dispatch(&ctx, "search.query", json!({"query": "co"}))
                .await
                .expect("the query should be accepted")
        else {
            panic!("a query answers as a stream");
        };

        events.recv().await.expect("a page should arrive");
        assert!(
            events.recv().await.is_none(),
            "with nothing else to wait for, the query is finished"
        );
    }

    #[tokio::test]
    async fn a_shortcut_carries_its_path_and_a_protocol_url_does_not() {
        let ctx = context_with_library();

        let code = first_page(&ctx, json!({ "query": "vs code" })).await;
        assert_eq!(
            code.results[0].subtitle.as_deref(),
            Some(r"C:\shortcuts\Code.lnk")
        );

        let cs = first_page(&ctx, json!({ "query": "cs2" })).await;
        assert_eq!(
            cs.results[0].subtitle, None,
            "a launcher URL tells the user nothing the source column has not already said"
        );
    }

    #[tokio::test]
    async fn an_empty_query_answers_with_no_results_rather_than_an_error() {
        let ctx = context_with_library();
        let page = first_page(&ctx, json!({ "query": "  " })).await;

        assert!(page.results.is_empty());
    }

    #[tokio::test]
    async fn a_query_without_a_query_string_is_rejected() {
        let error = dispatch(
            &context_with_library(),
            "search.query",
            json!({ "limit": 5 }),
        )
        .await
        .expect_err("should be rejected");

        assert_eq!(error.code, ErrorCode::InvalidParams);
    }

    #[tokio::test]
    async fn a_limit_is_honoured_and_capped() {
        let ctx = context_with_library();

        assert_eq!(
            first_page(&ctx, json!({ "query": "o", "limit": 1 }))
                .await
                .results
                .len(),
            1
        );

        // Far beyond the cap, which must be clamped rather than refused.
        assert_eq!(
            first_page(&ctx, json!({ "query": "o", "limit": 100_000 }))
                .await
                .results
                .len(),
            2
        );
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
