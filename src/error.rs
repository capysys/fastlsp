use std::path::{Path, PathBuf};
use std::sync::Arc;

use thiserror::Error;

use crate::lsp::uri::strip_verbatim_prefixes;

/// Unified error type for `fastlsp` core subsystems.
#[derive(Debug, Error)]
pub enum FastLspError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("file not found: {}", .0.display())]
    FileNotFound(PathBuf),

    #[error("cannot access {}: {source}", path.display())]
    FileAccess {
        path: PathBuf,
        source: std::io::Error,
    },

    #[error("not a UTF-8 text file: {}", .0.display())]
    NotText(PathBuf),

    #[error("file is larger than {} MiB: {}", limit / (1024 * 1024), path.display())]
    FileTooLarge { path: PathBuf, limit: u64 },

    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("frame size {size} bytes exceeds maximum limit of {limit} bytes")]
    FrameTooLarge { size: usize, limit: usize },

    #[error("protocol error: {0}")]
    Protocol(String),

    #[error("daemon version skew: daemon(proto={daemon_protocol}, ver={daemon_version}) vs client(proto={client_protocol}, ver={client_version})")]
    VersionSkew {
        daemon_protocol: u32,
        daemon_version: String,
        client_protocol: u32,
        client_version: String,
    },

    #[error("a newer, incompatible fastlsp daemon is running: daemon(proto={daemon_protocol}, ver={daemon_version}) vs client(proto={client_protocol}, ver={client_version}); update this binary or run 'fastlsp stop' with the newer one")]
    ClientOutdated {
        daemon_protocol: u32,
        daemon_version: String,
        client_protocol: u32,
        client_version: String,
    },

    #[error("IPC permission denied (sandbox fallback required): {0}")]
    SandboxFallback(String),

    #[error("security policy violation: {0}")]
    SecurityPolicy(String),

    #[error("configuration error: {0}")]
    Config(String),

    #[error("unsupported language for path: {0}")]
    LanguageUnsupported(String),

    #[error("no language server binary found for {language}; tried: {}; install one with: {install_hint}{}", tried.join(", "), describe_ignored(ignored.as_deref()))]
    ServerNotFound {
        language: String,
        tried: Vec<String>,
        /// Command that installs a suitable server.
        install_hint: String,
        /// One that was found in a workspace that the user does not trust.
        ignored: Option<PathBuf>,
    },

    #[error("LSP server error ({code}): {message}")]
    LspRpc { code: i64, message: String },

    /// The language server process is gone or about to be.
    #[error("language server exited: {0}")]
    ServerExited(ServerExit),

    #[error("operation timed out: {0}")]
    Timeout(String),

    /// The daemon received the request and reported a failure.
    #[error("{message}")]
    DaemonRpc { code: i32, message: String },

    /// Starting a session failed. Shared by all requests that were waiting for it.
    #[error("{0}")]
    SessionStart(Arc<FastLspError>),

    /// The daemon rejected a request or could not be reached.
    #[error(transparent)]
    Daemon(#[from] DaemonError),

    #[error("protocol error: symbol '{symbol}' not found in {file}")]
    SymbolNotFound { symbol: String, file: String },

    #[error("{0}")]
    Update(String),
}

/// Why a language server is gone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerExit {
    reason: String,
    /// The request may succeed on a fresh session.
    pub is_retryable: bool,
}

impl ServerExit {
    /// The server was stopped on purpose, and would be again if the request were repeated.
    pub fn enforced(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            is_retryable: false,
        }
    }
}

impl<T: Into<String>> From<T> for ServerExit {
    fn from(reason: T) -> Self {
        Self {
            reason: reason.into(),
            is_retryable: true,
        }
    }
}

impl std::fmt::Display for ServerExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

fn describe_ignored(server: Option<&Path>) -> String {
    server.map_or_else(String::new, |path| {
        let path = path.display();
        format!("; the one in the workspace only runs with trusted_workspaces: {path}")
    })
}

impl FastLspError {
    /// Describes a failed access to `path`, which the operating system leaves out.
    pub fn file_access(path: &Path, source: std::io::Error) -> Self {
        let path = path.to_path_buf();
        if source.kind() == std::io::ErrorKind::NotFound {
            Self::FileNotFound(path)
        } else {
            Self::FileAccess { path, source }
        }
    }

    /// Returns the message to show to users. Canonical Windows paths start with `\\?\`, which
    /// is of no use to them and which many programs do not accept.
    pub fn user_message(&self) -> String {
        strip_verbatim_prefixes(&self.to_string())
    }
}

/// Failure inside the daemon or while talking to it.
///
/// The daemon sends these messages to its clients, which print them unchanged. Their text is
/// therefore part of the IPC contract, including the category at the start.
#[derive(Debug, Error)]
pub enum DaemonError {
    #[error("protocol error: unknown RPC method: {0}")]
    UnknownMethod(String),

    #[error("protocol error: missing required parameter '{0}'")]
    MissingParameter(&'static str),

    #[error("protocol error: background task failed: {0}")]
    BackgroundTask(#[from] tokio::task::JoinError),

    #[error("daemon unavailable: the daemon is shutting down")]
    ShuttingDown,

    #[error("daemon unavailable: the daemon closed the connection during the handshake")]
    ClosedDuringHandshake,

    #[error("daemon unavailable: the daemon closed the connection before responding")]
    ClosedBeforeResponse,

    #[error(
        "daemon unavailable: timed out waiting for background fastlsp daemon to accept connections"
    )]
    StartTimeout,

    #[error("daemon unavailable: another fastlsp daemon is already serving {}", .0.display())]
    AlreadyRunning(PathBuf),

    // The path comes last because `check` and `hook` cut off long reasons.
    #[error("daemon unavailable: set XDG_RUNTIME_DIR to a shorter directory, the socket path is too long for this system: {}", .0.display())]
    SocketPathTooLong(PathBuf),

    #[error("daemon unavailable: named pipe '{0}' remained busy")]
    PipeBusy(String),

    #[error("daemon unavailable: the running fastlsp daemon does not respond, end its process and try again")]
    Unresponsive,

    #[error("protocol error: the request was cancelled")]
    Cancelled,
}

pub type Result<T> = std::result::Result<T, FastLspError>;

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Error, ErrorKind};

    #[test]
    fn messages_for_users_are_free_of_internals() {
        let daemon = FastLspError::DaemonRpc {
            code: -32000,
            message: r"file not found: \\?\C:\repo\a.py".to_string(),
        };
        assert_eq!(daemon.user_message(), r"file not found: C:\repo\a.py");
        let missing = |ignored| FastLspError::ServerNotFound {
            language: "go".to_string(),
            tried: vec!["gopls".to_string()],
            install_hint: "go install golang.org/x/tools/gopls@latest".to_string(),
            ignored,
        };
        let message = "no language server binary found for go; tried: gopls; \
             install one with: go install golang.org/x/tools/gopls@latest";
        assert_eq!(missing(None).user_message(), message);
        assert_eq!(
            missing(Some(PathBuf::from("bin/gopls"))).user_message(),
            format!(
                "{message}; the one in the workspace only runs with trusted_workspaces: bin/gopls"
            )
        );
    }

    #[test]
    fn failed_file_accesses_name_the_file() {
        let path = Path::new("src/gone.rs");
        let message =
            |kind| FastLspError::file_access(path, Error::new(kind, "reason")).to_string();
        assert_eq!(message(ErrorKind::NotFound), "file not found: src/gone.rs");
        assert_eq!(
            message(ErrorKind::PermissionDenied),
            "cannot access src/gone.rs: reason"
        );
    }
}
