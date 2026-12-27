pub mod check;
pub mod context;
pub mod hook;
pub mod impact;
pub mod outline;
pub mod path_filter;
pub mod sources;
pub mod tsconfig;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use tokio::sync::Mutex as AsyncMutex;

use crate::daemon::client::{execute_in_process_fallback, PersistentConnection};
use crate::daemon::files::{read_source_text, read_text_within};
use crate::daemon::logger::{default_log_dir, FileLogger};
use crate::daemon::root::{confine_path_in_workspace, resolve_workspace_root};
use crate::daemon::server::{DaemonConfig, DaemonState};
use crate::error::{FastLspError, Result};
use crate::ipc::IpcRequest;
use crate::lsp::encoding::Position;
use crate::lsp::fuzzy::is_mentioned;
use crate::lsp::uri::{strip_windows_verbatim_prefix, uri_to_path};

/// Ends every result obtained from a language server that has not loaded the project yet, so
/// that missing entries are not mistaken for a complete answer.
pub const INDEXING_WARNING: &str =
    "[warning: language server still indexing — results may be incomplete; retry in a moment]";

/// Joins the `lines` of a text report, followed by [`INDEXING_WARNING`] if it applies.
fn finish_report(mut lines: Vec<String>, indexing: bool) -> String {
    if indexing {
        lines.push(INDEXING_WARNING.to_string());
    }
    lines.join("\n")
}

/// Reads the `indexing` flag of a daemon response.
fn is_indexing(response: &Value) -> bool {
    response
        .get("indexing")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Execution backend for tool handlers.
///
/// Connects transparently to the persistent background daemon over IPC (handling
/// auto-start and version-skew restarts). When OS sandboxing blocks IPC with
/// `PermissionDenied`, a long-lived `ToolBackend::persistent()` instance switches
/// seamlessly to a warm single-workspace in-process `DaemonState`.
pub struct ToolBackend {
    /// Connection reused across requests, including concurrent ones.
    connection: PersistentConnection,
    /// Whether to keep servers for later requests if a sandbox denies access to the daemon.
    is_long_lived: bool,
    logger: FileLogger,
    in_process: AsyncMutex<Option<Arc<DaemonState>>>,
}

impl ToolBackend {
    /// Creates a one-shot CLI backend backed by the shared daemon (with one-shot
    /// sandbox fallback on `PermissionDenied`).
    pub fn cli() -> Self {
        Self {
            connection: PersistentConnection::default(),
            is_long_lived: false,
            logger: FileLogger::new(default_log_dir()),
            in_process: AsyncMutex::new(None),
        }
    }

    /// Creates a long-lived backend (used by `fastlsp mcp`) that keeps its daemon
    /// connection open, or a warm single-workspace in-process LSP session if IPC is
    /// sandbox-restricted.
    pub fn persistent(logger: FileLogger) -> Self {
        Self {
            connection: PersistentConnection::default(),
            is_long_lived: true,
            logger,
            in_process: AsyncMutex::new(None),
        }
    }

    /// Sends an RPC request to the daemon or the active in-process sandbox session.
    pub async fn request(&self, method: &str, params: Value, auto_start: bool) -> Result<Value> {
        // If already in sandbox fallback mode, reuse the warm single-workspace session directly.
        if let Some(state) = self.in_process.lock().await.clone() {
            return Self::dispatch_in_process(&state, method, params).await;
        }

        match self
            .connection
            .request(method, params.clone(), auto_start)
            .await
        {
            Ok(val) => Ok(val),
            Err(FastLspError::SandboxFallback(_)) if !self.is_long_lived => {
                execute_in_process_fallback(method, params).await
            }
            Err(FastLspError::SandboxFallback(reason)) => {
                self.logger.warn(
                    "tools:sandbox",
                    &format!(
                        "IPC blocked ({reason}); switching to in-process single-workspace LSP"
                    ),
                );
                let state = self.get_or_init_in_process().await;
                Self::dispatch_in_process(&state, method, params).await
            }
            Err(err) => Err(err),
        }
    }

    /// Shuts down any in-process sandbox LSP session cleanly when exiting.
    pub async fn shutdown(&self) {
        let maybe_state = self.in_process.lock().await.take();
        if let Some(state) = maybe_state {
            state.shutdown_all_sessions().await;
        }
    }

    async fn get_or_init_in_process(&self) -> Arc<DaemonState> {
        let mut guard = self.in_process.lock().await;
        if let Some(existing) = guard.as_ref() {
            return Arc::clone(existing);
        }
        let cfg = DaemonConfig {
            max_workspaces: 1,
            ..DaemonConfig::default()
        };
        let (state, _rx) = DaemonState::new(cfg, self.logger.clone());
        *guard = Some(Arc::clone(&state));
        state
    }

    async fn dispatch_in_process(
        state: &Arc<DaemonState>,
        method: &str,
        params: Value,
    ) -> Result<Value> {
        let resp = state.handle_rpc(IpcRequest::new(1, method, params)).await;
        if let Some(err) = resp.error {
            return Err(FastLspError::DaemonRpc {
                code: err.code,
                message: err.message,
            });
        }
        Ok(resp.result.unwrap_or(Value::Null))
    }
}

/// Resolves `requested` against the current working directory and enforces strict
/// confinement inside the resolved workspace root.
///
/// Returns `(canonical_path, canonical_workspace_root)`.
pub fn confine_to_current_workspace(requested: &Path) -> Result<(PathBuf, PathBuf)> {
    let cwd = std::env::current_dir()?;
    let workspace_root = resolve_workspace_root(&cwd)?;
    let confined = confine_path_in_workspace(requested, &cwd, &workspace_root)?;
    Ok((confined, workspace_root))
}

/// Confines `file` like [`confine_to_current_workspace`] and makes sure that it mentions
/// `symbol`, so that a typo is reported without starting a language server.
fn confine_symbol_query(file: &Path, symbol: &str) -> Result<(PathBuf, PathBuf)> {
    let (file, workspace_root) = confine_to_current_workspace(file)?;
    if is_mentioned(&read_source_text(&file)?, symbol) {
        Ok((file, workspace_root))
    } else {
        Err(FastLspError::SymbolNotFound {
            symbol: symbol.to_string(),
            file: file.display().to_string(),
        })
    }
}

/// Reads the name and position of the symbol that the daemon found for `requested`.
fn resolved_symbol(response: &Value, requested: &str) -> Result<(String, Position)> {
    let name = response["symbol"].as_str().unwrap_or(requested);
    let position = Position::deserialize(&response["position"])?;
    Ok((name.to_string(), position))
}

/// Formats a `file://` URI into a compact, display-friendly path relative to `cwd`
/// when possible.
pub fn format_uri_display(uri: &str, cwd: Option<&Path>) -> String {
    let Ok(path) = uri_to_path(uri) else {
        return uri.to_string();
    };
    format_path_display(&path, cwd)
}

/// Formats an absolute path relative to `cwd` when inside `cwd`, using forward slashes.
pub fn format_path_display(path: &Path, cwd: Option<&Path>) -> String {
    let clean_path = PathBuf::from(strip_windows_verbatim_prefix(&path.to_string_lossy()));
    if let Some(base) = cwd {
        let clean_base = PathBuf::from(strip_windows_verbatim_prefix(&base.to_string_lossy()));
        if let Ok(rel) = clean_path.strip_prefix(&clean_base) {
            let s = rel.to_string_lossy().replace('\\', "/");
            if !s.is_empty() {
                return s;
            }
        }
    }
    clean_path.to_string_lossy().replace('\\', "/")
}

/// Lines of the source files quoted in one response, so that any number of locations in
/// the same file cost a single read.
///
/// Language servers also name files outside of the workspace, such as the source code of
/// dependencies. Those are not read, because a project can make its server name any file.
pub struct SourceLines {
    workspace_root: PathBuf,
    files: HashMap<PathBuf, Vec<String>>,
}

impl SourceLines {
    pub fn new(workspace_root: &Path) -> Self {
        Self {
            workspace_root: workspace_root.to_path_buf(),
            files: HashMap::new(),
        }
    }

    /// Returns all lines of `path`, or none if it cannot be read or is outside of the workspace.
    pub fn lines(&mut self, path: &Path) -> &[String] {
        if !self.files.contains_key(path) {
            let content = read_text_within(&self.workspace_root, path).unwrap_or_default();
            let lines = content.lines().map(ToString::to_string).collect();
            self.files.insert(path.to_path_buf(), lines);
        }
        self.files.get(path).map_or(&[], Vec::as_slice)
    }

    /// Returns a single 0-based line of `path`, trimmed and length-capped.
    pub fn read_line_snippet(
        &mut self,
        path: &Path,
        line_0based: u32,
        max_chars: usize,
    ) -> Option<String> {
        let line = self.lines(path).get(line_0based as usize)?.trim();
        if line.is_empty() {
            return None;
        }
        if line.chars().count() <= max_chars {
            Some(line.to_string())
        } else {
            let truncated: String = line.chars().take(max_chars.saturating_sub(3)).collect();
            Some(format!("{truncated}..."))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn files_outside_of_the_workspace_are_not_quoted() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        fs::create_dir(&root).unwrap();
        let secret = tmp.path().join("secret.py");
        fs::write(&secret, "password = 1\n").unwrap();
        for path in [&secret, &root.join("../secret.py")] {
            assert!(SourceLines::new(&root).lines(path).is_empty());
        }
        assert_eq!(
            SourceLines::new(tmp.path()).lines(&secret),
            ["password = 1"]
        );
    }

    #[test]
    fn source_lines_are_read_once_per_file() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("lib.rs");
        fs::write(&file, "fn a() {}\r\n\n    let long_name = 1;\n").unwrap();

        let mut source = SourceLines::new(tmp.path());
        assert_eq!(
            source.read_line_snippet(&file, 0, 100).as_deref(),
            Some("fn a() {}")
        );
        // Every later line comes from memory, even once the file is gone.
        fs::remove_file(&file).unwrap();
        assert_eq!(source.read_line_snippet(&file, 1, 100), None);
        assert_eq!(
            source.read_line_snippet(&file, 2, 11).as_deref(),
            Some("let long...")
        );
        assert_eq!(source.read_line_snippet(&file, 3, 100), None);
        assert_eq!(
            source.read_line_snippet(&tmp.path().join("missing.rs"), 0, 100),
            None
        );
    }
}
