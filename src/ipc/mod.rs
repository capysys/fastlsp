use std::collections::BTreeMap;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::error::{FastLspError, Result};
use crate::update::is_newer;

pub mod processes;
#[cfg(unix)]
pub mod unix;
#[cfg(windows)]
#[allow(
    unsafe_code,
    reason = "named pipe security, job objects and process queries are Win32 calls"
)]
pub mod windows;

/// Maximum length-prefixed IPC frame payload size (64 MB).
pub const MAX_IPC_FRAME_BYTES: usize = 64 * 1024 * 1024;

/// Error code of the failures the daemon reports.
pub const DAEMON_ERROR_CODE: i32 = -32000;

/// Error code for requests that failed only because the daemon is shutting down. The next daemon
/// can answer them.
pub const DAEMON_STOPPING_CODE: i32 = -32001;

/// Method that cancels the request of the same connection whose id is the parameter `id`.
pub const CANCEL_METHOD: &str = "daemon/cancel";

/// Method that does nothing. The answer shows that the daemon is still working.
pub const PING_METHOD: &str = "daemon/ping";

/// Limit for both sides of the handshake, which takes no work.
pub const HANDSHAKE_LIMIT: Duration = Duration::from_secs(10);

/// Initial handshake sent by a CLI/MCP shim immediately after opening an IPC connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandshakeRequest {
    pub protocol_version: u32,
    pub binary_version: String,
}

impl HandshakeRequest {
    pub fn current() -> Self {
        Self {
            protocol_version: crate::PROTOCOL_VERSION,
            binary_version: crate::BINARY_VERSION.to_string(),
        }
    }
}

/// Action instructed by the daemon during handshake negotiation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandshakeAction {
    Accepted,
    /// The client is newer: the daemon shuts down so the client can replace it.
    RestartRequired,
    /// The client is older and speaks another protocol: the daemon keeps running.
    ClientOutdated,
}

/// Daemon's handshake reply indicating compatibility or how to resolve version skew.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandshakeResponse {
    pub protocol_version: u32,
    pub binary_version: String,
    pub compatible: bool,
    pub pid: u32,
    pub action: HandshakeAction,
}

/// Evaluates how a daemon should treat a connecting shim of a possibly different version.
///
/// Only a strictly newer client replaces the daemon. An older binary elsewhere in `PATH`
/// is served when it speaks the same protocol and turned away otherwise, so two installed
/// versions never keep restarting each other's daemon.
pub fn evaluate_handshake(
    request: &HandshakeRequest,
    daemon_protocol: u32,
    daemon_version: &str,
    daemon_pid: u32,
) -> HandshakeResponse {
    let client_is_newer = is_newer(&request.binary_version, daemon_version)
        || (request.binary_version == daemon_version && request.protocol_version > daemon_protocol);
    let action = if client_is_newer {
        HandshakeAction::RestartRequired
    } else if request.protocol_version == daemon_protocol {
        HandshakeAction::Accepted
    } else {
        HandshakeAction::ClientOutdated
    };
    HandshakeResponse {
        protocol_version: daemon_protocol,
        binary_version: daemon_version.to_string(),
        compatible: action == HandshakeAction::Accepted,
        pid: daemon_pid,
        action,
    }
}

/// JSON-RPC style IPC request envelope sent from CLI shim to daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcRequest {
    pub id: u64,
    pub method: String,
    pub params: Value,
    /// `PATH` of the client, where the daemon looks for language servers and the tools they
    /// need. The daemon's own `PATH` is that of whichever process started it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_path: Option<String>,
    /// Variables of the client that decide what language servers find and report, see
    /// [`crate::environment::for_request`]. The daemon's own are those of whichever process
    /// started it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_env: Option<BTreeMap<String, String>>,
    /// Time after which the client gives up. The daemon then answers with an error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

impl IpcRequest {
    /// Creates a request without anything specific to the client.
    pub fn new(id: u64, method: impl Into<String>, params: Value) -> Self {
        Self {
            id,
            method: method.into(),
            params,
            client_path: None,
            client_env: None,
            timeout_ms: None,
        }
    }
}

/// JSON-RPC style IPC error object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcError {
    pub code: i32,
    pub message: String,
}

/// JSON-RPC style IPC response envelope returned from daemon to CLI shim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcResponse {
    pub id: u64,
    pub result: Option<Value>,
    pub error: Option<IpcError>,
}

impl IpcResponse {
    pub fn ok(id: u64, result: Value) -> Self {
        Self {
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: u64, code: i32, message: impl Into<String>) -> Self {
        Self {
            id,
            result: None,
            error: Some(IpcError {
                code,
                message: message.into(),
            }),
        }
    }
}

/// Writes a 4-byte big-endian length-prefixed JSON frame to `writer`.
pub async fn write_frame<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    value: &T,
) -> Result<()> {
    let payload = serde_json::to_vec(value)?;
    if payload.len() > MAX_IPC_FRAME_BYTES {
        return Err(FastLspError::FrameTooLarge {
            size: payload.len(),
            limit: MAX_IPC_FRAME_BYTES,
        });
    }

    let len_bytes = (payload.len() as u32).to_be_bytes();
    writer.write_all(&len_bytes).await?;
    writer.write_all(&payload).await?;
    writer.flush().await?;
    Ok(())
}

/// Reads a 4-byte big-endian length-prefixed JSON frame from `reader`.
///
/// Returns `Ok(None)` on clean EOF before the 4-byte header starts.
pub async fn read_frame<R: AsyncRead + Unpin, T: DeserializeOwned>(
    reader: &mut R,
) -> Result<Option<T>> {
    let mut header = [0u8; 4];
    let first = reader.read(&mut header[..1]).await?;
    if first == 0 {
        return Ok(None);
    }
    reader.read_exact(&mut header[1..]).await?;

    let len = u32::from_be_bytes(header) as usize;
    if len > MAX_IPC_FRAME_BYTES {
        return Err(FastLspError::FrameTooLarge {
            size: len,
            limit: MAX_IPC_FRAME_BYTES,
        });
    }

    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload).await?;
    let parsed = serde_json::from_slice(&payload)?;
    Ok(Some(parsed))
}

/// Detects OS permission errors (`EACCES`, `EPERM`, `ERROR_ACCESS_DENIED`) indicating
/// a restricted sandbox environment where transparent in-process fallback should engage.
pub fn is_sandbox_permission_error(err: &std::io::Error) -> bool {
    if err.kind() == std::io::ErrorKind::PermissionDenied {
        return true;
    }

    #[cfg(unix)]
    if let Some(code) = err.raw_os_error() {
        return code == libc::EACCES || code == libc::EPERM;
    }

    #[cfg(windows)]
    if let Some(code) = err.raw_os_error() {
        return code as u32 == windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;
    }

    false
}

/// Produces a stable 16-hex-character user-scoped identifier hash for isolating
/// IPC endpoints per OS user.
pub fn user_scope_hash() -> String {
    let mut hasher = Sha256::new();

    #[cfg(windows)]
    {
        let user = std::env::var("USERNAME").unwrap_or_else(|_| "unknown".to_string());
        let domain = std::env::var("USERDOMAIN").unwrap_or_default();
        hasher.update(domain.as_bytes());
        hasher.update(b"\\");
        hasher.update(user.as_bytes());
    }

    #[cfg(unix)]
    {
        #[allow(unsafe_code, reason = "the user id is only available from libc")]
        // SAFETY: `geteuid` is thread-safe and has no preconditions.
        let uid = unsafe { libc::geteuid() };
        let user = std::env::var("USER").unwrap_or_default();
        hasher.update(uid.to_string().as_bytes());
        hasher.update(b":");
        hasher.update(user.as_bytes());
    }

    let digest = hasher.finalize();
    let mut hex = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// Returns the human-readable IPC endpoint path (Windows Named Pipe or Unix socket path).
pub fn ipc_endpoint_display() -> String {
    #[cfg(windows)]
    {
        windows::pipe_name()
    }
    #[cfg(unix)]
    {
        unix::socket_path().display().to_string()
    }
}

/// Queries the resident set size (RSS) in bytes of a single process, without the ones it
/// started. See [`processes::ProcessTable`] for those.
///
/// Blocks, on macOS even for as long as it takes to run `ps`. Asynchronous code uses
/// [`measure_rss_bytes`].
pub fn process_rss_bytes(pid: u32) -> Option<u64> {
    #[cfg(windows)]
    {
        windows::process_rss_bytes(pid)
    }
    #[cfg(unix)]
    {
        unix::process_rss_bytes(pid)
    }
}

/// Returns the size of the physical memory in bytes.
pub fn physical_memory_bytes() -> Option<u64> {
    #[cfg(windows)]
    {
        windows::physical_memory_bytes()
    }
    #[cfg(unix)]
    {
        unix::physical_memory_bytes()
    }
}

/// Runs [`process_rss_bytes`] without blocking the calling task.
pub async fn measure_rss_bytes(pid: u32) -> Option<u64> {
    tokio::task::spawn_blocking(move || process_rss_bytes(pid))
        .await
        .ok()
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::ErrorKind;

    #[tokio::test]
    async fn own_memory_can_be_measured_without_blocking() {
        assert!(measure_rss_bytes(std::process::id()).await > Some(0));
        assert_eq!(measure_rss_bytes(u32::MAX).await, None);
    }

    #[tokio::test]
    async fn framing_round_trip_and_max_frame_rejection() {
        let req = IpcRequest {
            client_path: Some("/opt/node/bin".to_string()),
            client_env: Some(BTreeMap::from([("GOOS".to_string(), "linux".to_string())])),
            timeout_ms: Some(1500),
            ..IpcRequest::new(42, "daemon/status", serde_json::json!({ "verbose": true }))
        };

        let mut buf = Vec::new();
        write_frame(&mut buf, &req).await.unwrap();

        let mut slice = buf.as_slice();
        let decoded: IpcRequest = read_frame(&mut slice).await.unwrap().unwrap();
        assert_eq!(decoded, req);
        assert!(read_frame::<_, IpcRequest>(&mut slice)
            .await
            .unwrap()
            .is_none());

        // Oversized 4-byte length prefix must fail immediately
        let oversized_len = ((MAX_IPC_FRAME_BYTES as u32) + 1).to_be_bytes();
        let mut bad_slice = oversized_len.as_slice();
        let err = read_frame::<_, IpcRequest>(&mut bad_slice)
            .await
            .unwrap_err();
        assert!(matches!(err, FastLspError::FrameTooLarge { .. }));
    }

    #[test]
    fn details_of_the_client_are_optional_on_the_wire() {
        // Sent by clients that do not know the fields yet.
        let raw = serde_json::json!({ "id": 1, "method": "lsp/check", "params": {} });
        let request: IpcRequest = serde_json::from_value(raw.clone()).unwrap();
        assert_eq!(
            request,
            IpcRequest::new(1, "lsp/check", raw["params"].clone())
        );
        assert_eq!(serde_json::to_value(&request).unwrap(), raw);
    }

    #[test]
    fn handshake_detects_protocol_and_binary_version_skew() {
        let same = HandshakeRequest {
            protocol_version: 1,
            binary_version: "0.1.0".to_string(),
        };
        let ok = evaluate_handshake(&same, 1, "0.1.0", 999);
        assert!(ok.compatible);
        assert_eq!(ok.action, HandshakeAction::Accepted);

        let newer_client = HandshakeRequest {
            protocol_version: 1,
            binary_version: "0.2.0".to_string(),
        };
        let skew_ver = evaluate_handshake(&newer_client, 1, "0.1.0", 999);
        assert!(!skew_ver.compatible);
        assert_eq!(skew_ver.action, HandshakeAction::RestartRequired);

        let newer_proto = HandshakeRequest {
            protocol_version: 2,
            binary_version: "0.1.0".to_string(),
        };
        let skew_proto = evaluate_handshake(&newer_proto, 1, "0.1.0", 999);
        assert!(!skew_proto.compatible);
        assert_eq!(skew_proto.action, HandshakeAction::RestartRequired);
    }

    #[test]
    fn older_client_never_replaces_newer_daemon() {
        let action = |protocol_version, binary_version: &str| {
            let request = HandshakeRequest {
                protocol_version,
                binary_version: binary_version.to_string(),
            };
            let reply = evaluate_handshake(&request, 2, "0.10.0", 999);
            assert_eq!(reply.compatible, reply.action == HandshakeAction::Accepted);
            reply.action
        };

        // Versions compare numerically, not as text.
        assert_eq!(action(2, "0.9.9"), HandshakeAction::Accepted);
        assert_eq!(action(2, "0.10.0"), HandshakeAction::Accepted);
        assert_eq!(action(2, "0.10.1"), HandshakeAction::RestartRequired);
        assert_eq!(action(2, "1.0.0"), HandshakeAction::RestartRequired);

        assert_eq!(action(1, "0.9.9"), HandshakeAction::ClientOutdated);
        assert_eq!(action(1, "0.10.0"), HandshakeAction::ClientOutdated);
        assert_eq!(action(3, "0.10.1"), HandshakeAction::RestartRequired);
    }

    #[test]
    fn sandbox_permission_error_detection() {
        let denied = std::io::Error::new(ErrorKind::PermissionDenied, "denied");
        assert!(is_sandbox_permission_error(&denied));

        let not_found = std::io::Error::new(ErrorKind::NotFound, "missing");
        assert!(!is_sandbox_permission_error(&not_found));
    }
}
