//! One client connection: handshake, then messages until the peer leaves.
//!
//! Requests are handled concurrently rather than one at a time. Spec §5.4 requires local
//! results not to wait behind a slow provider, and a serial loop would make exactly that
//! failure mode structural.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use flint_proto::PROTOCOL_VERSION;
use flint_proto::ipc::{
    ClientHello, ClientMessage, ErrorCode, ProtocolError, RequestId, ServerHello, ServerMessage,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;
use tokio::task::AbortHandle;
use tracing::{debug, info, warn};

use super::frame::{read_frame, write_frame};
use super::methods::{self, MethodOutcome};
use crate::context::CoreContext;

/// Queued outbound messages. Bounded so a client that stops reading applies backpressure
/// instead of growing the core's memory without limit.
const OUTBOUND_QUEUE: usize = 64;

/// Tracks in-flight work so [`ClientMessage::Cancel`] has something to act on.
type InFlight = Arc<Mutex<HashMap<RequestId, AbortHandle>>>;

/// Runs a connection to completion.
///
/// Returns once the peer disconnects, the handshake fails, or `shutdown` flips. Shutdown is
/// signalled rather than aborted so the write half is released on a path that actually runs;
/// aborting mid-flight would leave the pipe handle alive until the runtime got around to
/// dropping it, and a restarting core could not reclaim the name.
pub async fn serve_connection<S>(
    stream: S,
    core_version: String,
    context: Arc<CoreContext>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (mut reader, mut writer) = tokio::io::split(stream);

    let hello = match handshake(&mut reader, &mut writer, &core_version).await {
        Ok(Some(hello)) => hello,
        // Rejected or disconnected: handshake already reported why.
        Ok(None) => return,
        Err(error) => {
            debug!(%error, "connection ended during the handshake");
            return;
        }
    };

    info!(
        client = %hello.client_name,
        client_version = %hello.client_version,
        "client connected"
    );

    // A single writer task owns the write half, so concurrent handlers never interleave frames.
    let (outbound, mut outbound_rx) = mpsc::channel::<ServerMessage>(OUTBOUND_QUEUE);
    let writer_task = tokio::spawn(async move {
        while let Some(message) = outbound_rx.recv().await {
            let encoded = match serde_json::to_vec(&message) {
                Ok(encoded) => encoded,
                Err(error) => {
                    // Serializing our own message failing is a bug, not a peer problem.
                    warn!(%error, "failed to encode an outbound message");
                    continue;
                }
            };

            if let Err(error) = write_frame(&mut writer, &encoded).await {
                debug!(%error, "stopped writing to the client");
                break;
            }
        }
    });

    let in_flight: InFlight = Arc::new(Mutex::new(HashMap::new()));

    loop {
        // `read_frame` is not cancellation safe: dropping it mid-header would lose bytes and
        // desync the stream. That is fine only because the sole thing racing it is shutdown,
        // after which the connection is never resumed.
        let next = tokio::select! {
            biased;
            _ = shutdown.changed() => break,
            next = read_frame(&mut reader) => next,
        };

        let frame = match next {
            Ok(Some(frame)) => frame,
            Ok(None) => break,
            Err(error) => {
                debug!(%error, "stopped reading from the client");
                break;
            }
        };

        let message: ClientMessage = match serde_json::from_slice(&frame) {
            Ok(message) => message,
            Err(error) => {
                // The frame is unusable, so there is no id to attribute the failure to. Log it
                // and keep the connection: the next frame may be fine.
                warn!(%error, "ignoring a malformed client message");
                continue;
            }
        };

        match message {
            ClientMessage::Request { id, method, params } => {
                let outbound = outbound.clone();
                let in_flight_for_task = Arc::clone(&in_flight);
                let context = Arc::clone(&context);

                let task = tokio::spawn(async move {
                    match methods::dispatch(&context, &method, params).await {
                        Ok(MethodOutcome::Value(result)) => {
                            // Dropping the entry before sending keeps a late Cancel from
                            // aborting work that has already produced its answer.
                            remove_in_flight(&in_flight_for_task, id);
                            let _ = outbound.send(ServerMessage::Response { id, result }).await;
                        }

                        Ok(MethodOutcome::Stream(mut events)) => {
                            while let Some(payload) = events.recv().await {
                                if outbound
                                    .send(ServerMessage::Event { id, payload })
                                    .await
                                    .is_err()
                                {
                                    // The connection is gone; no point finishing the stream.
                                    break;
                                }
                            }

                            remove_in_flight(&in_flight_for_task, id);
                            let _ = outbound.send(ServerMessage::Completed { id }).await;
                        }

                        Err(error) => {
                            remove_in_flight(&in_flight_for_task, id);
                            let _ = outbound.send(ServerMessage::Error { id, error }).await;
                        }
                    }
                });

                if let Ok(mut map) = in_flight.lock() {
                    map.insert(id, task.abort_handle());
                }
            }

            ClientMessage::Cancel { id } => {
                if let Some(handle) = remove_in_flight(&in_flight, id) {
                    handle.abort();
                    let cancelled = ServerMessage::Error {
                        id,
                        error: ProtocolError::new(ErrorCode::Cancelled, "request cancelled"),
                    };
                    let _ = outbound.send(cancelled).await;
                }
                // An unknown id means the work already finished. Cancel is best effort, so
                // there is nothing to report.
            }
        }
    }

    // Abort anything still running: the peer is gone and nobody will read the answer.
    if let Ok(mut map) = in_flight.lock() {
        for (_, handle) in map.drain() {
            handle.abort();
        }
    }

    drop(outbound);
    let _ = writer_task.await;

    info!(client = %hello.client_name, "client disconnected");
}

fn remove_in_flight(in_flight: &InFlight, id: RequestId) -> Option<AbortHandle> {
    in_flight.lock().ok()?.remove(&id)
}

/// Reads [`ClientHello`] and answers it.
///
/// `Ok(None)` means the connection is finished — either rejected, or closed before saying
/// anything.
async fn handshake<R, W>(
    reader: &mut R,
    writer: &mut W,
    core_version: &str,
) -> Result<Option<ClientHello>, super::frame::FrameError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let Some(frame) = read_frame(reader).await? else {
        return Ok(None);
    };

    let hello: ClientHello = match serde_json::from_slice(&frame) {
        Ok(hello) => hello,
        Err(error) => {
            warn!(%error, "rejecting a client that did not send a valid hello");
            let rejection = ServerHello::Rejected {
                error: ProtocolError::new(
                    ErrorCode::MalformedMessage,
                    "expected a client hello as the first message",
                ),
            };
            send(writer, &rejection).await?;
            return Ok(None);
        }
    };

    let Some(negotiated) = flint_proto::negotiate_protocol_version(hello.protocol_version) else {
        warn!(
            client = %hello.client_name,
            client_protocol = hello.protocol_version,
            supported_min = flint_proto::MIN_PROTOCOL_VERSION,
            supported_max = PROTOCOL_VERSION,
            "rejecting a client speaking an unsupported protocol"
        );

        // The range travels with the error so the UI can tell the user which side is stale
        // instead of showing a generic connection failure.
        let rejection = ServerHello::Rejected {
            error: ProtocolError::new(
                ErrorCode::UnsupportedProtocolVersion,
                format!(
                    "client protocol v{} is not supported; this core speaks v{} to v{}",
                    hello.protocol_version,
                    flint_proto::MIN_PROTOCOL_VERSION,
                    PROTOCOL_VERSION
                ),
            )
            .with_detail(serde_json::json!({
                "supported_min": flint_proto::MIN_PROTOCOL_VERSION,
                "supported_max": PROTOCOL_VERSION,
            })),
        };
        send(writer, &rejection).await?;
        return Ok(None);
    };

    // Reports the negotiated version, not the core's own, so the client knows which shape to
    // speak when the two differ.
    let accepted = ServerHello::Accepted {
        protocol_version: negotiated,
        core_version: core_version.to_owned(),
    };
    send(writer, &accepted).await?;

    Ok(Some(hello))
}

async fn send<W>(writer: &mut W, message: &ServerHello) -> Result<(), super::frame::FrameError>
where
    W: AsyncWrite + Unpin,
{
    let encoded = serde_json::to_vec(message).unwrap_or_else(|_| b"{}".to_vec());
    write_frame(writer, &encoded).await
}
