//! Client side of the daemon IPC channel used by the CLI and the MCP server.

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::time::sleep;

use crate::daemon::logger::FileLogger;
use crate::daemon::server::{DaemonConfig, DaemonState};
use crate::error::{DaemonError, FastLspError, Result};
use crate::ipc::{
    read_frame, write_frame, HandshakeAction, HandshakeRequest, HandshakeResponse, IpcRequest,
    IpcResponse,
};

#[cfg(unix)]
type ClientStream = tokio::net::UnixStream;
#[cfg(windows)]
type ClientStream = tokio::net::windows::named_pipe::NamedPipeClient;

/// An established connection to a compatible daemon.
struct DaemonConnection {
    stream: ClientStream,
    last_id: u64,
}

impl DaemonConnection {
    /// Connects to the running daemon and negotiates the version.
    async fn open() -> Result<Self> {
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
        Ok(Self { stream, last_id: 0 })
    }

    /// Connects to the running daemon, starting or replacing it if `auto_start` is set.
    async fn open_or_start(auto_start: bool) -> Result<Self> {
        match Self::open().await {
            Ok(connection) => return Ok(connection),
            // Starting another daemon cannot help in any of these cases.
            Err(
                err @ (FastLspError::SandboxFallback(_)
                | FastLspError::ClientOutdated { .. }
                | FastLspError::Daemon(DaemonError::SocketPathTooLong(_))),
            ) => return Err(err),
            Err(err) if !auto_start => return Err(err),
            // Wait briefly for the outdated daemon to finish graceful shutdown.
            Err(FastLspError::VersionSkew { .. }) => sleep(Duration::from_millis(200)).await,
            Err(_) => {}
        }
        ensure_daemon_started().await?;
        Self::open().await
    }

    /// Sends one request and waits for its response.
    async fn request(&mut self, method: &str, params: &Value) -> Result<Value> {
        self.last_id += 1;
        let request = IpcRequest {
            id: self.last_id,
            method: method.to_string(),
            params: params.clone(),
            // Only requests on files may have to start a language server.
            client_path: method
                .starts_with("lsp/")
                .then(|| std::env::var("PATH").ok())
                .flatten(),
        };
        write_frame(&mut self.stream, &request).await?;
        let response: IpcResponse = read_frame(&mut self.stream)
            .await?
            .ok_or(DaemonError::ClosedBeforeResponse)?;
        if response.id != request.id {
            return Err(DaemonError::ResponseMismatch {
                expected: request.id,
                received: response.id,
            }
            .into());
        }
        match response.error {
            Some(err) => Err(FastLspError::DaemonRpc {
                code: err.code,
                message: err.message,
            }),
            None => Ok(response.result.unwrap_or(Value::Null)),
        }
    }
}

/// Returns true when the connection broke, as opposed to the daemon rejecting the request.
/// Tool requests only read, so they can safely be sent again on a new connection.
fn is_connection_lost(err: &FastLspError) -> bool {
    matches!(
        err,
        FastLspError::Io(_) | FastLspError::Daemon(DaemonError::ClosedBeforeResponse)
    )
}

/// Daemon client that keeps its connection open between requests.
///
/// When the daemon has gone away in the meantime, for example after its idle timeout, the
/// next request transparently connects again.
#[derive(Default)]
pub struct PersistentConnection {
    /// Taken out while in use, so a cancelled request cannot leave a half-read response
    /// behind for the next one.
    idle: Mutex<Option<DaemonConnection>>,
}

impl PersistentConnection {
    /// Sends a request on the open connection or, if there is none, on a new one.
    pub async fn request(&self, method: &str, params: Value, auto_start: bool) -> Result<Value> {
        let idle = self.idle().take();
        if let Some(mut connection) = idle {
            match connection.request(method, &params).await {
                Err(err) if is_connection_lost(&err) => {}
                outcome => return self.keep(connection, outcome),
            }
        }

        let mut connection = DaemonConnection::open_or_start(auto_start).await?;
        let mut outcome = connection.request(method, &params).await;
        if auto_start && outcome.as_ref().is_err_and(is_connection_lost) {
            // The daemon was just about to stop.
            connection = DaemonConnection::open_or_start(auto_start).await?;
            outcome = connection.request(method, &params).await;
        }
        self.keep(connection, outcome)
    }

    /// Stores `connection` for the next request unless `outcome` shows that it is unusable.
    fn keep(&self, connection: DaemonConnection, outcome: Result<Value>) -> Result<Value> {
        if matches!(outcome, Ok(_) | Err(FastLspError::DaemonRpc { .. })) {
            *self.idle() = Some(connection);
        }
        outcome
    }

    fn idle(&self) -> std::sync::MutexGuard<'_, Option<DaemonConnection>> {
        self.idle.lock().unwrap_or_else(PoisonError::into_inner)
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

async fn ensure_daemon_started() -> Result<()> {
    #[cfg(windows)]
    let _guard = crate::ipc::windows::StartupMutex::acquire().await?;
    #[cfg(unix)]
    let _guard = crate::ipc::unix::StartupLock::acquire().await?;

    // Re-check after acquiring startup lock in case another process just launched it.
    match query_status().await {
        Ok(_) => return Ok(()),
        Err(err @ FastLspError::ClientOutdated { .. }) => return Err(err),
        Err(_) => {}
    }

    let exe = std::env::current_exe()?;
    #[cfg(windows)]
    crate::ipc::windows::spawn_detached_daemon(&exe)?;
    #[cfg(unix)]
    crate::ipc::unix::spawn_detached_daemon(&exe)?;

    for _ in 0..40 {
        sleep(Duration::from_millis(50)).await;
        if query_status().await.is_ok() {
            return Ok(());
        }
    }

    Err(DaemonError::StartTimeout.into())
}

async fn execute_in_process_fallback(method: &str, params: Value) -> Result<Value> {
    let (state, _rx) = DaemonState::new(DaemonConfig::default(), FileLogger::noop());
    let resp = state
        .handle_rpc(IpcRequest {
            id: 1,
            method: method.to_string(),
            params,
            client_path: None,
        })
        .await;
    state.shutdown_all_sessions().await;

    if let Some(err) = resp.error {
        return Err(FastLspError::DaemonRpc {
            code: err.code,
            message: err.message,
        });
    }
    Ok(resp.result.unwrap_or(Value::Null))
}
