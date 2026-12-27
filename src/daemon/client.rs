//! Client side of the daemon IPC channel used by the CLI and the MCP server.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot, Mutex as AsyncMutex};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

use crate::daemon::logger::FileLogger;
use crate::daemon::server::{request_timeout_from_env, DaemonConfig, DaemonState};
use crate::environment;
use crate::error::{DaemonError, FastLspError, Result};
use crate::ipc::{
    read_frame, write_frame, HandshakeAction, HandshakeRequest, HandshakeResponse, IpcRequest,
    IpcResponse, CANCEL_METHOD, DAEMON_STOPPING_CODE, HANDSHAKE_LIMIT, PING_METHOD,
};

/// How long to wait for a response before asking whether the daemon is still working. It answers
/// every request within a limit of its own.
const PING_INTERVAL: Duration = Duration::from_secs(30);

/// Attempts to send a request, each on another connection.
const MAX_ATTEMPTS: usize = 3;

/// How long to wait for a new daemon, which may first have to wait for the end of the old one.
const START_LIMIT: Duration = Duration::from_secs(15);

/// Time after which another daemon is started if none answers.
const START_INTERVAL: Duration = Duration::from_secs(2);

/// Senders for the responses that are still missing, or `None` once the connection is lost.
type PendingResponses = Mutex<Option<HashMap<u64, oneshot::Sender<IpcResponse>>>>;

/// An established connection to a compatible daemon, shared by concurrent requests.
struct DaemonConnection {
    outbox: mpsc::UnboundedSender<IpcRequest>,
    pending: Arc<PendingResponses>,
    last_id: AtomicU64,
    /// Reads and writes for as long as the connection is used.
    _transport: JoinSet<()>,
}

/// Tells the daemon to stop working on a request unless its response has arrived.
struct CancelOnDrop<'a> {
    connection: &'a DaemonConnection,
    id: u64,
}

impl Drop for CancelOnDrop<'_> {
    fn drop(&mut self) {
        let pending = &mut *lock(&self.connection.pending);
        if pending.as_mut().and_then(|p| p.remove(&self.id)).is_some() {
            let id = self.connection.last_id.fetch_add(1, Ordering::Relaxed) + 1;
            let cancel = IpcRequest::new(id, CANCEL_METHOD, json!({ "id": self.id }));
            let _ = self.connection.outbox.send(cancel);
        }
    }
}

impl DaemonConnection {
    /// Connects to the running daemon and negotiates the version.
    async fn open() -> Result<Self> {
        timeout(HANDSHAKE_LIMIT, Self::open_unbounded())
            .await
            .map_err(|_| DaemonError::Unresponsive)?
    }

    async fn open_unbounded() -> Result<Self> {
        #[cfg(windows)]
        let mut stream = crate::ipc::windows::connect_pipe_client().await?;
        #[cfg(unix)]
        let mut stream = crate::ipc::unix::connect_unix_client().await?;

        write_frame(&mut stream, &HandshakeRequest::current()).await?;
        let reply: HandshakeResponse = read_frame(&mut stream)
            .await?
            .ok_or(DaemonError::ClosedDuringHandshake)?;

        if reply.action == HandshakeAction::ClientOutdated {
            return Err(FastLspError::ClientOutdated {
                daemon_protocol: reply.protocol_version,
                daemon_version: reply.binary_version,
                client_protocol: crate::PROTOCOL_VERSION,
                client_version: crate::BINARY_VERSION.to_string(),
            });
        }
        if !reply.compatible || reply.action == HandshakeAction::RestartRequired {
            return Err(FastLspError::VersionSkew {
                daemon_protocol: reply.protocol_version,
                daemon_version: reply.binary_version,
                client_protocol: crate::PROTOCOL_VERSION,
                client_version: crate::BINARY_VERSION.to_string(),
            });
        }
        Ok(Self::over(stream))
    }

    /// Takes over a stream after the handshake.
    fn over<S>(stream: S) -> Self
    where
        S: AsyncRead + AsyncWrite + Send + 'static,
    {
        let (mut reader, mut writer) = tokio::io::split(stream);
        let (outbox, mut queue) = mpsc::unbounded_channel::<IpcRequest>();
        let pending = Arc::new(PendingResponses::new(Some(HashMap::new())));
        let mut transport = JoinSet::new();
        // Requests are written here, so that cancelling one never leaves half of it behind.
        let written = Arc::clone(&pending);
        transport.spawn(async move {
            while let Some(request) = queue.recv().await {
                if write_frame(&mut writer, &request).await.is_err() {
                    break;
                }
            }
            lock(&written).take();
        });
        let received = Arc::clone(&pending);
        transport.spawn(async move {
            while let Ok(Some(response)) = read_frame::<_, IpcResponse>(&mut reader).await {
                let waiting = lock(&received)
                    .as_mut()
                    .and_then(|pending| pending.remove(&response.id));
                // Nobody waits for the response to a cancelled request.
                if let Some(waiting) = waiting {
                    let _ = waiting.send(response);
                }
            }
            lock(&received).take();
        });
        Self {
            outbox,
            pending,
            last_id: AtomicU64::new(0),
            _transport: transport,
        }
    }

    /// Connects to the running daemon, starting or replacing it if `auto_start` is set.
    async fn open_or_start(auto_start: bool) -> Result<Self> {
        match Self::open().await {
            Ok(connection) => return Ok(connection),
            Err(err) if !auto_start || !is_solved_by_start(&err) => return Err(err),
            // Wait briefly for the outdated daemon to finish graceful shutdown.
            Err(FastLspError::VersionSkew { .. }) => sleep(Duration::from_millis(200)).await,
            Err(_) => {}
        }
        start_daemon().await
    }

    fn is_open(&self) -> bool {
        lock(&self.pending).is_some()
    }

    /// Fails all requests on this connection and those to come.
    fn close(&self) {
        lock(&self.pending).take();
    }

    /// Sends one request and waits for its response. Any number of them can be in flight.
    async fn request(&self, method: &str, params: &Value) -> Result<Value> {
        let mut request = IpcRequest::new(0, method, params.clone());
        // Only requests on files may have to start a language server.
        if method.starts_with("lsp/") {
            request.client_path = std::env::var("PATH").ok();
            request.client_env = Some(
                tokio::task::spawn_blocking(environment::for_request)
                    .await
                    .map_err(DaemonError::BackgroundTask)?,
            );
            request.timeout_ms = request_timeout_from_env()
                .map(|limit| u64::try_from(limit.as_millis()).unwrap_or(u64::MAX));
        }
        let mut response = std::pin::pin!(self.exchange(request));
        let response = loop {
            match timeout(PING_INTERVAL, &mut response).await {
                Ok(response) => break response?,
                Err(_) => {
                    let ping = self.exchange(IpcRequest::new(0, PING_METHOD, Value::Null));
                    if timeout(HANDSHAKE_LIMIT, ping).await.is_err() {
                        self.close();
                        return Err(DaemonError::Unresponsive.into());
                    }
                }
            }
        };
        match response.error {
            Some(err) => Err(FastLspError::DaemonRpc {
                code: err.code,
                message: err.message,
            }),
            None => Ok(response.result.unwrap_or(Value::Null)),
        }
    }

    /// Sends `request` under an id of its own.
    async fn exchange(&self, mut request: IpcRequest) -> Result<IpcResponse> {
        let id = self.last_id.fetch_add(1, Ordering::Relaxed) + 1;
        request.id = id;
        let (sender, response) = oneshot::channel();
        lock(&self.pending)
            .as_mut()
            .ok_or(DaemonError::ClosedBeforeResponse)?
            .insert(id, sender);
        let _cancel = CancelOnDrop {
            connection: self,
            id,
        };
        // Fails if the connection is lost since, and then nobody keeps the other end of `response`.
        let _ = self.outbox.send(request);
        response
            .await
            .map_err(|_| DaemonError::ClosedBeforeResponse.into())
    }
}

/// Locks bookkeeping that every critical section leaves in a consistent state.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Returns true when the connection broke or the daemon is about to end, as opposed to the daemon
/// rejecting the request. Tool requests only read, so they can safely be sent again.
fn is_connection_lost(err: &FastLspError) -> bool {
    matches!(
        err,
        FastLspError::Io(_)
            | FastLspError::Daemon(DaemonError::ClosedBeforeResponse)
            | FastLspError::DaemonRpc {
                code: DAEMON_STOPPING_CODE,
                ..
            }
    )
}

/// Returns false if starting another daemon cannot help.
fn is_solved_by_start(err: &FastLspError) -> bool {
    !matches!(
        err,
        FastLspError::SandboxFallback(_)
            | FastLspError::ClientOutdated { .. }
            | FastLspError::Daemon(DaemonError::SocketPathTooLong(_) | DaemonError::Unresponsive)
    )
}

/// Daemon client that keeps its connection open between requests and sends concurrent ones over
/// the same.
///
/// When the daemon has gone away in the meantime, for example after its idle timeout, the
/// next request transparently connects again.
#[derive(Default)]
pub struct PersistentConnection {
    /// Locked while connecting, so that concurrent requests wait for one connection.
    current: AsyncMutex<Option<Arc<DaemonConnection>>>,
}

impl PersistentConnection {
    /// Sends a request on the open connection or, if there is none, on a new one.
    pub async fn request(&self, method: &str, params: Value, auto_start: bool) -> Result<Value> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            let (connection, is_new) = self.connection(auto_start).await?;
            match connection.request(method, &params).await {
                // The daemon was just about to stop, or has done so since the last request.
                Err(err)
                    if is_connection_lost(&err)
                        && (auto_start || !is_new)
                        && attempt < MAX_ATTEMPTS =>
                {
                    connection.close();
                }
                outcome => return outcome,
            }
        }
    }

    /// Returns a usable connection and whether it was opened for this call.
    async fn connection(&self, auto_start: bool) -> Result<(Arc<DaemonConnection>, bool)> {
        let mut current = self.current.lock().await;
        if let Some(connection) = current.as_ref().filter(|connection| connection.is_open()) {
            return Ok((Arc::clone(connection), false));
        }
        let connection = Arc::new(DaemonConnection::open_or_start(auto_start).await?);
        *current = Some(Arc::clone(&connection));
        Ok((connection, true))
    }
}

/// Sends a single RPC request from the thin CLI shim to the persistent daemon.
///
/// Automatically handles:
/// - Lazy background daemon startup with atomic startup lock (when `auto_start` is true).
/// - Graceful daemon restart and retry when the running daemon is older than this binary.
/// - Transparent in-process sandbox fallback if IPC returns `EACCES` / `EPERM` / `ERROR_ACCESS_DENIED`.
pub async fn send_daemon_request(method: &str, params: Value, auto_start: bool) -> Result<Value> {
    let connection = PersistentConnection::default();
    match connection.request(method, params.clone(), auto_start).await {
        Err(FastLspError::SandboxFallback(_)) => execute_in_process_fallback(method, params).await,
        outcome => outcome,
    }
}

/// Asks a running daemon to shut down. Returns `false` when none was running and an error
/// when a newer daemon refused the request.
pub async fn stop_daemon_if_running() -> Result<bool> {
    match send_daemon_request("daemon/shutdown", json!({}), false).await {
        // An older daemon shuts itself down on the failed handshake.
        Ok(_) | Err(FastLspError::VersionSkew { .. }) => Ok(true),
        Err(err @ FastLspError::ClientOutdated { .. }) => Err(err),
        Err(_) => Ok(false),
    }
}

/// Queries running daemon status without auto-starting a daemon.
pub async fn query_daemon_status_if_running() -> Option<Value> {
    query_status().await.ok()
}

async fn query_status() -> Result<Value> {
    DaemonConnection::open()
        .await?
        .request("daemon/status", &json!({}))
        .await
}

/// Starts a daemon and connects to it.
async fn start_daemon() -> Result<DaemonConnection> {
    #[cfg(windows)]
    let _guard = crate::ipc::windows::StartupMutex::acquire().await?;
    #[cfg(unix)]
    let _guard = crate::ipc::unix::StartupLock::acquire().await?;

    // Another process may have started one while this one was waiting.
    match DaemonConnection::open().await {
        Err(err) if is_solved_by_start(&err) => {}
        outcome => return outcome,
    }

    let exe = std::env::current_exe()?;
    let deadline = Instant::now() + START_LIMIT;
    while Instant::now() < deadline {
        // Ends at once if the previous daemon has not released the endpoint yet, or if another one
        // that this function started was faster.
        #[cfg(windows)]
        crate::ipc::windows::spawn_detached_daemon(&exe)?;
        #[cfg(unix)]
        crate::ipc::unix::spawn_detached_daemon(&exe)?;

        let next_start = Instant::now() + START_INTERVAL;
        while Instant::now() < next_start {
            sleep(Duration::from_millis(50)).await;
            match DaemonConnection::open().await {
                Err(err) if is_solved_by_start(&err) => {}
                outcome => return outcome,
            }
        }
    }

    Err(DaemonError::StartTimeout.into())
}

/// Handles a single request in this process because a sandbox denies access to the daemon.
pub(crate) async fn execute_in_process_fallback(method: &str, params: Value) -> Result<Value> {
    let (state, _rx) = DaemonState::new(DaemonConfig::default(), FileLogger::noop());
    let resp = state.handle_rpc(IpcRequest::new(1, method, params)).await;
    state.shutdown_all_sessions().await;

    if let Some(err) = resp.error {
        return Err(FastLspError::DaemonRpc {
            code: err.code,
            message: err.message,
        });
    }
    Ok(resp.result.unwrap_or(Value::Null))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::duplex;

    /// Answers the requests on `stream` that `respond` has something to say about.
    async fn serve(
        mut stream: tokio::io::DuplexStream,
        mut respond: impl FnMut(IpcRequest) -> Vec<IpcResponse>,
    ) {
        while let Ok(Some(request)) = read_frame::<_, IpcRequest>(&mut stream).await {
            for response in respond(request) {
                write_frame(&mut stream, &response).await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn responses_are_matched_to_concurrent_requests() {
        let (ours, theirs) = duplex(1024);
        let connection = DaemonConnection::over(ours);
        let mut waiting = Vec::new();
        // In reverse order, after a response that nobody asked for.
        let server = tokio::spawn(serve(theirs, move |request| {
            waiting.push(IpcResponse::ok(request.id, request.params));
            if waiting.len() < 3 {
                return Vec::new();
            }
            let stray = IpcResponse::ok(99, json!("stray"));
            std::iter::once(stray)
                .chain(waiting.drain(..).rev())
                .collect()
        }));
        let (first, second, third) = (json!("a"), json!("b"), json!("c"));
        let replies = tokio::join!(
            connection.request("echo", &first),
            connection.request("echo", &second),
            connection.request("echo", &third)
        );
        assert_eq!(replies.0.unwrap(), first);
        assert_eq!(replies.1.unwrap(), second);
        assert_eq!(replies.2.unwrap(), third);

        drop(connection);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn dropped_requests_are_cancelled_and_others_go_on() {
        let (ours, theirs) = duplex(1024);
        let connection = DaemonConnection::over(ours);
        let (seen, mut requests) = mpsc::unbounded_channel();
        let server = tokio::spawn(serve(theirs, move |request| {
            let respond = request.method == "fast";
            let id = request.id;
            let _ = seen.send((request.method, request.params));
            respond
                .then(|| IpcResponse::ok(id, Value::Null))
                .into_iter()
                .collect()
        }));
        let params = json!({});
        let slow = connection.request("slow", &params);
        assert!(timeout(Duration::from_millis(50), slow).await.is_err());
        connection.request("fast", &params).await.unwrap();
        for expected in [
            ("slow", json!({})),
            (CANCEL_METHOD, json!({ "id": 1 })),
            ("fast", json!({})),
        ] {
            let (method, params) = requests.recv().await.unwrap();
            assert_eq!((method.as_str(), params), expected);
        }

        drop(connection);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn lost_connections_fail_all_requests() {
        let (ours, theirs) = duplex(1024);
        let connection = DaemonConnection::over(ours);
        let params = json!({});
        let request = connection.request("slow", &params);
        let (outcome, ()) = tokio::join!(request, async { drop(theirs) });
        assert!(is_connection_lost(&outcome.unwrap_err()));
        assert!(!connection.is_open());
        let outcome = connection.request("slow", &params).await;
        assert!(is_connection_lost(&outcome.unwrap_err()));
    }
}
