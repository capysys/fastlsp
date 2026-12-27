//! Serves a single client connection.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{oneshot, watch, Mutex as AsyncMutex, Semaphore};
use tokio::time::timeout;

use super::{lock, DaemonState};
use crate::error::{DaemonError, FastLspError};
use crate::ipc::{
    evaluate_handshake, read_frame, write_frame, HandshakeAction, HandshakeRequest, IpcRequest,
    IpcResponse, CANCEL_METHOD, DAEMON_ERROR_CODE, HANDSHAKE_LIMIT,
};

/// Maximum number of requests handled at the same time for one client connection.
const MAX_CONNECTION_REQUESTS: usize = 32;

/// Maximum number of requests accepted from one client connection, including those that wait.
const MAX_QUEUED_REQUESTS: usize = 1024;

/// Requests of one connection without a response so far, by id, and how to cancel them.
type Cancellations = Arc<Mutex<HashMap<u64, oneshot::Sender<()>>>>;

/// Counts a client connection as open until its last response has been written.
struct ConnectionGuard(Arc<DaemonState>);

impl ConnectionGuard {
    fn new(state: Arc<DaemonState>) -> Self {
        state.connections_accepted.fetch_add(1, Ordering::Relaxed);
        state.open_connections.send_modify(|open| *open += 1);
        Self(state)
    }
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.0.open_connections.send_modify(|open| *open -= 1);
    }
}

impl DaemonState {
    /// Waits up to `limit` for open connections to deliver their last responses.
    pub(super) async fn drain_connections(&self, limit: Duration) {
        let mut open = self.open_connections.subscribe();
        let _ = timeout(limit, open.wait_for(|open| *open == 0)).await;
    }
}

/// Serves one client. Requests are handled concurrently, and each response is written as
/// soon as it is ready, so clients have to match responses by request id.
pub(super) async fn handle_connection<S>(mut stream: S, state: Arc<DaemonState>)
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    let guard = Arc::new(ConnectionGuard::new(Arc::clone(&state)));
    let handshake = timeout(HANDSHAKE_LIMIT, read_frame(&mut stream)).await;
    let req: HandshakeRequest = match handshake {
        Ok(Ok(Some(r))) => r,
        Ok(Ok(None)) => return,
        Err(_) => {
            state
                .logger
                .warn("daemon:ipc", "client did not complete the handshake");
            return;
        }
        Ok(Err(err)) => {
            state
                .logger
                .warn("daemon:ipc", &format!("handshake read error: {err}"));
            return;
        }
    };

    let reply = evaluate_handshake(
        &req,
        crate::PROTOCOL_VERSION,
        crate::BINARY_VERSION,
        std::process::id(),
    );
    if let Err(err) = write_frame(&mut stream, &reply).await {
        state
            .logger
            .warn("daemon:ipc", &format!("handshake write error: {err}"));
        return;
    }

    if req.binary_version != crate::BINARY_VERSION || !reply.compatible {
        state.logger.warn(
            "daemon:ipc",
            &format!(
                "version skew: client(proto={}, ver={}) vs daemon(proto={}, ver={}); {}",
                req.protocol_version,
                req.binary_version,
                crate::PROTOCOL_VERSION,
                crate::BINARY_VERSION,
                match reply.action {
                    HandshakeAction::Accepted => "serving older client",
                    HandshakeAction::RestartRequired => "shutting down for newer client",
                    HandshakeAction::ClientOutdated => "rejecting incompatible older client",
                }
            ),
        );
    }
    if reply.action == HandshakeAction::RestartRequired {
        state.request_shutdown();
    }
    if !reply.compatible {
        return;
    }

    let mut shutdown = state.shutdown_tx.subscribe();
    let (mut reader, writer) = tokio::io::split(stream);
    let writer = Arc::new(AsyncMutex::new(writer));
    let queue = Arc::new(Semaphore::new(MAX_QUEUED_REQUESTS));
    let permits = Arc::new(Semaphore::new(MAX_CONNECTION_REQUESTS));
    let cancellations = Cancellations::default();
    let client_gone = watch::Sender::new(false);
    loop {
        // Leaves further requests in the pipe while the client has too many in flight.
        let Ok(place) = Arc::clone(&queue).acquire_owned().await else {
            break;
        };
        let request = tokio::select! {
            request = read_frame::<_, IpcRequest>(&mut reader) => request,
            // Clients may keep idle connections open; closing them makes the clients
            // reconnect to the next daemon. Responses in flight are still delivered.
            _ = shutdown.wait_for(|stop| *stop) => break,
        };
        let request = match request {
            Ok(Some(request)) => request,
            Ok(None) => {
                client_gone.send_replace(true);
                break;
            }
            Err(err) => {
                state
                    .logger
                    .warn("daemon:ipc", &format!("request read error: {err}"));
                client_gone.send_replace(true);
                break;
            }
        };
        if request.method == CANCEL_METHOD {
            // Ids are only looked for among the requests of this connection.
            let id = request.params["id"].as_u64();
            if let Some(cancel) = id.and_then(|id| lock(&cancellations).remove(&id)) {
                let _ = cancel.send(());
            }
            continue;
        }

        let id = request.id;
        let (cancel, cancelled) = oneshot::channel();
        lock(&cancellations).insert(id, cancel);
        let mut client_gone = client_gone.subscribe();
        let state = Arc::clone(&state);
        let writer = Arc::clone(&writer);
        let guard = Arc::clone(&guard);
        let permits = Arc::clone(&permits);
        let cancellations = Arc::clone(&cancellations);
        tokio::spawn(async move {
            // Dropping the work cancels what it is waiting for. A response, however, is always
            // written as a whole.
            let response = tokio::select! {
                response = state.handle_queued_rpc(request, &permits) => Some(response),
                Ok(()) = cancelled => {
                    let reason = FastLspError::from(DaemonError::Cancelled).to_string();
                    Some(IpcResponse::err(id, DAEMON_ERROR_CODE, reason))
                }
                Ok(_) = client_gone.wait_for(|gone| *gone) => None,
            };
            lock(&cancellations).remove(&id);
            if let Some(response) = response {
                let written = write_frame(&mut *writer.lock().await, &response).await;
                if let Err(err) = written {
                    state
                        .logger
                        .warn("daemon:ipc", &format!("response write error: {err}"));
                }
            }
            drop((place, writer, guard));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::logger::FileLogger;
    use crate::daemon::server::DaemonConfig;
    use crate::ipc::{HandshakeResponse, PING_METHOD};
    use serde_json::json;
    use tokio::io::{duplex, DuplexStream};

    async fn connect(state: &Arc<DaemonState>) -> DuplexStream {
        let (mut client, server) = duplex(1024);
        tokio::spawn(handle_connection(server, Arc::clone(state)));
        write_frame(&mut client, &HandshakeRequest::current())
            .await
            .unwrap();
        let reply: HandshakeResponse = read_frame(&mut client).await.unwrap().unwrap();
        assert!(reply.compatible);
        client
    }

    async fn send(client: &mut DuplexStream, id: u64, method: &str, params: serde_json::Value) {
        write_frame(client, &IpcRequest::new(id, method, params))
            .await
            .unwrap();
    }

    /// Parameters of a check that takes a moment before it fails for lack of a workspace.
    fn slow_check() -> serde_json::Value {
        json!({ "file": "main.ts" })
    }

    async fn receive_error(client: &mut DuplexStream) -> (u64, String) {
        let response: IpcResponse = read_frame(client).await.unwrap().unwrap();
        (response.id, response.error.unwrap().message)
    }

    #[tokio::test]
    async fn pings_do_not_wait_for_other_requests() {
        const REQUESTS: u64 = 10 * MAX_CONNECTION_REQUESTS as u64;
        let (state, _shutdown) = DaemonState::new(DaemonConfig::default(), FileLogger::noop());
        let mut client = connect(&state).await;
        for id in 0..REQUESTS {
            send(&mut client, id, "lsp/check", slow_check()).await;
        }
        send(&mut client, REQUESTS, PING_METHOD, json!({})).await;
        let mut answered = 0;
        loop {
            let response: IpcResponse = read_frame(&mut client).await.unwrap().unwrap();
            if response.id == REQUESTS {
                break;
            }
            answered += 1;
        }
        assert!(answered < REQUESTS / 2, "{answered} requests came first");
    }

    #[tokio::test]
    async fn requests_are_only_cancelled_by_their_own_connection() {
        let (state, _shutdown) = DaemonState::new(DaemonConfig::default(), FileLogger::noop());
        let mut ours = connect(&state).await;
        let mut theirs = connect(&state).await;

        send(&mut ours, 7, "lsp/check", slow_check()).await;
        send(&mut theirs, 1, CANCEL_METHOD, json!({ "id": 7 })).await;
        send(&mut theirs, 2, PING_METHOD, json!({})).await;
        let pong: IpcResponse = read_frame(&mut theirs).await.unwrap().unwrap();
        assert_eq!((pong.id, pong.error), (2, None));
        let (id, message) = receive_error(&mut ours).await;
        assert_eq!(id, 7);
        assert!(message.contains("missing required parameter"), "{message}");

        send(&mut ours, 8, "lsp/check", slow_check()).await;
        send(&mut ours, 9, CANCEL_METHOD, json!({ "id": 8 })).await;
        let (id, message) = receive_error(&mut ours).await;
        assert_eq!(id, 8);
        assert!(message.contains("cancelled"), "{message}");
    }
}
