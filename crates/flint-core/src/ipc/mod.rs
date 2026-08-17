//! Local IPC over a Windows named pipe (spec §34).
//!
//! The pipe doubles as the single-instance guard. Creating the first instance with
//! `first_pipe_instance` fails if another core already owns the name, which means "am I
//! already running?" and "can I serve clients?" are answered by the same call instead of by a
//! separate mutex that could drift out of sync with reality.

mod connection;
mod frame;
mod methods;

use std::future::Future;
use std::io;
use std::sync::Arc;

use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use tracing::{debug, error, info};

use crate::context::CoreContext;

pub use frame::{FrameError, read_frame, write_frame};
pub use methods::MethodOutcome;

#[derive(Debug, thiserror::Error)]
pub enum IpcError {
    #[error("another Flint core is already running")]
    AlreadyRunning,

    #[error("failed to create the named pipe {name}")]
    CreatePipe {
        name: String,
        #[source]
        source: io::Error,
    },
}

/// How the server should present itself.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// Full pipe path. Tests override this so they never collide with a real running core.
    pub pipe_name: String,
    /// Reported to clients during the handshake.
    pub core_version: String,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            pipe_name: flint_proto::ipc::PIPE_NAME.to_owned(),
            core_version: env!("CARGO_PKG_VERSION").to_owned(),
        }
    }
}

/// Overrides the pipe name, so an end-to-end test can run a real core without colliding with
/// the one the developer has running.
pub const PIPE_NAME_ENV: &str = "FLINT_PIPE_NAME";

impl ServerConfig {
    /// The default configuration, with [`PIPE_NAME_ENV`] applied if it is set.
    #[must_use]
    pub fn from_env() -> Self {
        let mut config = Self::default();

        if let Some(name) = std::env::var_os(PIPE_NAME_ENV)
            && !name.is_empty()
        {
            config.pipe_name = name.to_string_lossy().into_owned();
        }

        config
    }
}

/// Accepts clients until `shutdown` resolves.
///
/// Returns [`IpcError::AlreadyRunning`] if another core owns the pipe, which the caller should
/// treat as "hand over to the running instance and exit", not as a crash.
pub async fn serve(
    config: ServerConfig,
    context: Arc<CoreContext>,
    shutdown: impl Future<Output = ()>,
) -> Result<(), IpcError> {
    let mut listener = create(&config.pipe_name, true)?;
    info!(pipe = %config.pipe_name, "ipc server listening");

    tokio::pin!(shutdown);

    // Connections are tracked rather than detached so shutdown can close them deliberately.
    // A detached task keeps its pipe instance alive, which would stop a restarting core from
    // reclaiming the name.
    let mut connections = tokio::task::JoinSet::new();
    let (close_tx, close_rx) = tokio::sync::watch::channel(false);

    loop {
        tokio::select! {
            // Biased so a pending shutdown wins over a connection that arrives at the same
            // moment, making shutdown deterministic rather than a race.
            biased;

            () = &mut shutdown => {
                debug!(open_connections = connections.len(), "ipc server shutting down");
                return close(connections, &close_tx).await;
            }

            // Reap finished connections so the set does not grow for the life of the process.
            Some(_) = connections.join_next(), if !connections.is_empty() => {}

            result = listener.connect() => {
                if let Err(error) = result {
                    // One failed accept is not fatal; the next client may connect fine.
                    error!(%error, "failed to accept a client");
                    continue;
                }

                // `listener` is now the connected stream, so a fresh instance has to take over
                // the name before this one is handed off — otherwise there is a window where
                // no server is listening and clients get "pipe busy".
                let next = create(&config.pipe_name, false)?;
                let connected = std::mem::replace(&mut listener, next);

                let core_version = config.core_version.clone();
                connections.spawn(connection::serve_connection(
                    connected,
                    core_version,
                    Arc::clone(&context),
                    close_rx.clone(),
                ));
            }
        }
    }
}

/// How long connections get to finish before they are aborted.
///
/// A wedged client must not be able to hold the core open, but the common case unwinds in
/// microseconds, so this is only a backstop.
const CLOSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Asks every connection to stop and waits for the pipe handles to be released.
async fn close(
    mut connections: tokio::task::JoinSet<()>,
    close_tx: &tokio::sync::watch::Sender<bool>,
) -> Result<(), IpcError> {
    let _ = close_tx.send(true);

    let drain = async { while connections.join_next().await.is_some() {} };

    if tokio::time::timeout(CLOSE_TIMEOUT, drain).await.is_err() {
        // Aborting risks leaving a handle alive briefly, but the alternative is never exiting.
        error!("connections did not close in time; aborting them");
        connections.shutdown().await;
    }

    Ok(())
}

/// Creates one pipe instance.
///
/// `first` maps directly to the single-instance guarantee: only one process can create the
/// first instance of a given name.
fn create(name: &str, first: bool) -> Result<NamedPipeServer, IpcError> {
    ServerOptions::new()
        .first_pipe_instance(first)
        // Flint is a local tool; a pipe reachable over the network is pure attack surface.
        .reject_remote_clients(true)
        .create(name)
        .map_err(|source| {
            if first && source.kind() == io::ErrorKind::PermissionDenied {
                IpcError::AlreadyRunning
            } else {
                IpcError::CreatePipe {
                    name: name.to_owned(),
                    source,
                }
            }
        })
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "a panic is the failure signal in tests")]
mod tests {
    use super::*;
    use flint_proto::PROTOCOL_VERSION;
    use flint_proto::ipc::{ClientHello, ClientMessage, RequestId, ServerHello, ServerMessage};
    use serde_json::{Value, json};
    use tokio::net::windows::named_pipe::ClientOptions;
    use tokio::sync::oneshot;

    /// A pipe name unique to this test, so tests can run in parallel and never touch a real core.
    fn unique_pipe(label: &str) -> String {
        use std::sync::atomic::{AtomicU32, Ordering};
        static COUNTER: AtomicU32 = AtomicU32::new(0);

        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        format!(r"\\.\pipe\flint-test-{}-{label}-{n}", std::process::id())
    }

    fn config(pipe_name: &str) -> ServerConfig {
        ServerConfig {
            pipe_name: pipe_name.to_owned(),
            core_version: "test".to_owned(),
        }
    }

    /// A context with no subsystems. Transport tests do not need any, and registering a real
    /// hotkey per test would make them fight over a machine-wide resource.
    fn test_context() -> Arc<CoreContext> {
        Arc::new(CoreContext::default())
    }

    /// Drives the client side of a connection: handshake, then request/response.
    struct TestClient {
        stream: tokio::net::windows::named_pipe::NamedPipeClient,
    }

    impl TestClient {
        async fn connect(pipe_name: &str) -> Self {
            // The server may not have created its instance yet, so retry briefly.
            for _ in 0..50 {
                match ClientOptions::new().open(pipe_name) {
                    Ok(stream) => return Self { stream },
                    Err(_) => tokio::time::sleep(std::time::Duration::from_millis(10)).await,
                }
            }
            panic!("could not connect to {pipe_name}");
        }

        async fn hello(&mut self, protocol_version: u32) -> ServerHello {
            let hello = ClientHello {
                protocol_version,
                client_name: "test".to_owned(),
                client_version: "0".to_owned(),
            };
            self.send_value(&hello).await;
            self.recv().await.expect("server should answer the hello")
        }

        async fn send_value<T: serde::Serialize>(&mut self, value: &T) {
            let encoded = serde_json::to_vec(value).expect("should encode");
            write_frame(&mut self.stream, &encoded)
                .await
                .expect("should write");
        }

        async fn recv<T: serde::de::DeserializeOwned>(&mut self) -> Option<T> {
            let frame = read_frame(&mut self.stream).await.expect("should read")?;
            Some(serde_json::from_slice(&frame).expect("should decode"))
        }

        async fn request(&mut self, id: u64, method: &str, params: Value) {
            self.send_value(&ClientMessage::Request {
                id: RequestId(id),
                method: method.to_owned(),
                params,
            })
            .await;
        }
    }

    #[tokio::test]
    async fn a_client_can_handshake_and_call_ping() {
        let pipe = unique_pipe("ping");
        let (stop_tx, stop_rx) = oneshot::channel();
        let server = tokio::spawn(serve(config(&pipe), test_context(), async {
            let _ = stop_rx.await;
        }));

        let mut client = TestClient::connect(&pipe).await;
        let hello = client.hello(PROTOCOL_VERSION).await;
        assert!(matches!(hello, ServerHello::Accepted { .. }));

        client.request(1, "ping", Value::Null).await;
        let response: ServerMessage = client.recv().await.expect("should get a response");

        assert_eq!(
            response,
            ServerMessage::Response {
                id: RequestId(1),
                result: json!({ "pong": true }),
            }
        );

        let _ = stop_tx.send(());
        server.await.expect("server task").expect("server result");
    }

    #[tokio::test]
    async fn an_unknown_method_returns_a_structured_error() {
        let pipe = unique_pipe("unknown");
        let (stop_tx, stop_rx) = oneshot::channel();
        let server = tokio::spawn(serve(config(&pipe), test_context(), async {
            let _ = stop_rx.await;
        }));

        let mut client = TestClient::connect(&pipe).await;
        client.hello(PROTOCOL_VERSION).await;

        client.request(9, "does.not.exist", Value::Null).await;
        let response: ServerMessage = client.recv().await.expect("should get a response");

        match response {
            ServerMessage::Error { id, error } => {
                assert_eq!(id, RequestId(9));
                assert_eq!(error.code, flint_proto::ipc::ErrorCode::UnknownMethod);
            }
            other => panic!("expected an error, got {other:?}"),
        }

        let _ = stop_tx.send(());
        server.await.expect("server task").expect("server result");
    }

    #[tokio::test]
    async fn a_second_core_cannot_take_the_pipe() {
        let pipe = unique_pipe("single");
        let (stop_tx, stop_rx) = oneshot::channel();
        let first = tokio::spawn(serve(config(&pipe), test_context(), async {
            let _ = stop_rx.await;
        }));

        // Wait until the first server owns the name.
        TestClient::connect(&pipe).await;

        let second = serve(config(&pipe), test_context(), std::future::pending()).await;
        assert!(matches!(second, Err(IpcError::AlreadyRunning)));

        let _ = stop_tx.send(());
        first.await.expect("server task").expect("server result");
    }

    #[tokio::test]
    async fn a_client_from_the_future_is_rejected_with_the_supported_range() {
        let pipe = unique_pipe("future");
        let (stop_tx, stop_rx) = oneshot::channel();
        let server = tokio::spawn(serve(config(&pipe), test_context(), async {
            let _ = stop_rx.await;
        }));

        let mut client = TestClient::connect(&pipe).await;
        let hello = client.hello(PROTOCOL_VERSION + 1).await;

        match hello {
            ServerHello::Rejected { error } => {
                assert_eq!(
                    error.code,
                    flint_proto::ipc::ErrorCode::UnsupportedProtocolVersion
                );
                let detail = error
                    .detail
                    .expect("the supported range should be attached");
                assert_eq!(detail["supported_max"], json!(PROTOCOL_VERSION));
                assert_eq!(
                    detail["supported_min"],
                    json!(flint_proto::MIN_PROTOCOL_VERSION)
                );
            }
            other => panic!("expected a rejection, got {other:?}"),
        }

        let _ = stop_tx.send(());
        server.await.expect("server task").expect("server result");
    }

    #[tokio::test]
    async fn a_rejected_client_gets_no_further_service() {
        let pipe = unique_pipe("rejected");
        let (stop_tx, stop_rx) = oneshot::channel();
        let server = tokio::spawn(serve(config(&pipe), test_context(), async {
            let _ = stop_rx.await;
        }));

        let mut client = TestClient::connect(&pipe).await;
        assert!(matches!(
            client.hello(PROTOCOL_VERSION + 1).await,
            ServerHello::Rejected { .. }
        ));

        // The core hangs up on a client it refused rather than leaving it half-connected, so
        // the next read is end-of-stream.
        let next: Option<ServerMessage> = client.recv().await;
        assert!(
            next.is_none(),
            "the core should close the connection after rejecting it"
        );

        let _ = stop_tx.send(());
        server.await.expect("server task").expect("server result");
    }

    #[tokio::test]
    async fn an_accepted_client_is_told_the_negotiated_version() {
        let pipe = unique_pipe("negotiated");
        let (stop_tx, stop_rx) = oneshot::channel();
        let server = tokio::spawn(serve(config(&pipe), test_context(), async {
            let _ = stop_rx.await;
        }));

        let mut client = TestClient::connect(&pipe).await;
        match client.hello(PROTOCOL_VERSION).await {
            ServerHello::Accepted {
                protocol_version,
                core_version,
            } => {
                assert_eq!(protocol_version, PROTOCOL_VERSION);
                assert_eq!(core_version, "test");
            }
            other => panic!("expected acceptance, got {other:?}"),
        }

        let _ = stop_tx.send(());
        server.await.expect("server task").expect("server result");
    }

    /// A stopped core must give the name back, otherwise a restart could never bind.
    ///
    /// Reclaim is polled rather than asserted immediately: tokio closes the handle when its IO
    /// driver processes the drop, which is shortly after `serve` returns rather than at the
    /// same instant. That gap only exists in-process — a real restart is a new process, and
    /// exit closes handles unconditionally.
    #[tokio::test]
    async fn the_pipe_is_released_when_the_core_stops() {
        let pipe = unique_pipe("release");

        let (stop_tx, stop_rx) = oneshot::channel();
        let server = tokio::spawn(serve(config(&pipe), test_context(), async {
            let _ = stop_rx.await;
        }));

        let mut client = TestClient::connect(&pipe).await;
        assert!(matches!(
            client.hello(PROTOCOL_VERSION).await,
            ServerHello::Accepted { .. }
        ));
        drop(client);

        let _ = stop_tx.send(());
        server.await.expect("server task").expect("server result");

        for attempt in 0..200 {
            match create(&pipe, true) {
                Ok(reclaimed) => {
                    drop(reclaimed);
                    return;
                }
                Err(error) => {
                    assert!(
                        matches!(error, IpcError::AlreadyRunning),
                        "unexpected failure reclaiming the pipe on attempt {attempt}: {error}"
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            }
        }

        panic!("the pipe name was never released");
    }

    #[tokio::test]
    async fn a_garbled_handshake_is_rejected() {
        let pipe = unique_pipe("garbled");
        let (stop_tx, stop_rx) = oneshot::channel();
        let server = tokio::spawn(serve(config(&pipe), test_context(), async {
            let _ = stop_rx.await;
        }));

        let mut client = TestClient::connect(&pipe).await;
        client.send_value(&json!({ "nonsense": true })).await;

        let hello: ServerHello = client.recv().await.expect("server should answer");
        assert!(matches!(hello, ServerHello::Rejected { .. }));

        let _ = stop_tx.send(());
        server.await.expect("server task").expect("server result");
    }

    #[tokio::test]
    async fn several_clients_are_served_at_once() {
        let pipe = unique_pipe("concurrent");
        let (stop_tx, stop_rx) = oneshot::channel();
        let server = tokio::spawn(serve(config(&pipe), test_context(), async {
            let _ = stop_rx.await;
        }));

        let mut clients = Vec::new();
        for _ in 0..3 {
            let mut client = TestClient::connect(&pipe).await;
            client.hello(PROTOCOL_VERSION).await;
            clients.push(client);
        }

        for (index, client) in clients.iter_mut().enumerate() {
            client.request(index as u64, "ping", Value::Null).await;
        }

        for (index, client) in clients.iter_mut().enumerate() {
            let response: ServerMessage = client.recv().await.expect("should respond");
            assert_eq!(
                response,
                ServerMessage::Response {
                    id: RequestId(index as u64),
                    result: json!({ "pong": true }),
                }
            );
        }

        let _ = stop_tx.send(());
        server.await.expect("server task").expect("server result");
    }
}
