use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::process::{Child, ChildStdin, Command};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot, watch, Notify};
use tokio::time::{sleep, timeout};

use crate::daemon::files::read_text_within;
use crate::daemon::logger::FileLogger;
use crate::daemon::registry::ResolvedServer;
use crate::daemon::root::{leads_off_disk, Language};
use crate::daemon::sync::FileChangeType;
use crate::daemon::trust::WithheldTools;
use crate::error::{DaemonError, FastLspError, Result, ServerExit};
use crate::ipc::processes::ProcessTree;
use crate::lsp::compiler::{CompilerLog, SharedCompilerState, LOG_ENV, RUST_ANALYZER};
use crate::lsp::diagnostics::{DiagnosticItem, DiagnosticsStore};
use crate::lsp::encoding::Position;
use crate::lsp::readiness::{
    ProgressTracker, ReadinessSignal, ServerReadiness, SERVER_STATUS_CAPABILITY,
    SERVER_STATUS_METHOD,
};
use crate::lsp::untrusted::{initialization_options, python_problem, typescript_problem};
use crate::lsp::uri::{normalize_uri, uri_to_path};

/// Hard frame size cap (64 MB) for incoming and outgoing LSP JSON-RPC messages.
pub const MAX_LSP_FRAME_BYTES: usize = 64 * 1024 * 1024;

/// Bounded wait for LSP `shutdown` RPC response during teardown.
pub const LSP_SHUTDOWN_REQUEST_TIMEOUT: Duration = Duration::from_secs(2);

/// Bounded wait for writing LSP `exit` notification during teardown.
pub const LSP_EXIT_NOTIFY_TIMEOUT: Duration = Duration::from_millis(500);

/// Bounded wait for graceful child exit after `exit` notification before forced kill.
pub const LSP_GRACEFUL_EXIT_WAIT: Duration = Duration::from_secs(1);

/// Bounded wait after forced termination to reap the child process cleanly.
pub const LSP_FORCE_KILL_WAIT: Duration = Duration::from_millis(500);

/// Bounded wait for the supervisor to confirm the end of a server that was told to stop, in
/// case the operating system cannot end the process.
const SUPERVISOR_STOP_LIMIT: Duration = Duration::from_secs(5);

/// Standard LSP JSON-RPC error code: document content modified while request was in flight.
pub const LSP_ERR_CONTENT_MODIFIED: i64 = -32801;

/// Standard LSP JSON-RPC error code: request cancelled by the server.
pub const LSP_ERR_SERVER_CANCELLED: i64 = -32802;

/// Standard JSON-RPC error code: the request is not valid for this server.
pub const JSONRPC_ERR_INVALID_REQUEST: i64 = -32600;

/// Standard JSON-RPC error code: the server does not implement the method.
pub const JSONRPC_ERR_METHOD_NOT_FOUND: i64 = -32601;

/// Bounded wait for `textDocument/references`. The first search of a session makes servers
/// read every file of the project, which takes far longer than any other request.
pub const REFERENCES_TIMEOUT: Duration = Duration::from_secs(45);

/// Bounded wait for all other requests.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// Silence after which a server counts as hung if nobody has waited for it for longer than those
/// who gave up on it.
const HANG_PATIENCE: Duration = Duration::from_secs(5);

/// How often to look for a sign of life from a server that may be hung.
const SILENCE_CHECK_INTERVAL: Duration = Duration::from_millis(100);

/// Command of the TypeScript servers that passes a request on to `tsserver`.
const TSSERVER_REQUEST_COMMAND: &str = "typescript.tsserverRequest";

/// `tsserver` requests that together return every diagnostic of a file.
const TSSERVER_DIAGNOSTIC_REQUESTS: [&str; 3] = [
    "syntacticDiagnosticsSync",
    "semanticDiagnosticsSync",
    "suggestionDiagnosticsSync",
];

/// Part of every log line of `rust-analyzer` about compiler runs.
const COMPILER_LOG_TARGET: &str = "flycheck";

/// Request that no server implements. Servers have to reject requests starting with `$/` that
/// they do not know, which makes it a cheap way to find out that they got this far.
pub(crate) const BARRIER_REQUEST: &str = "$/fastlsp/barrier";

/// Server request announcing that all pulled diagnostics are outdated.
const DIAGNOSTIC_REFRESH_METHOD: &str = "workspace/diagnostic/refresh";

/// Returns true when an LSP JSON-RPC error code is transient and safe to retry.
pub fn is_retryable_lsp_error(code: i64) -> bool {
    matches!(code, LSP_ERR_CONTENT_MODIFIED | LSP_ERR_SERVER_CANCELLED)
}

/// Bounded exponential backoff retry configuration for transient LSP failures.
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    pub max_attempts: usize,
    pub base_delay: Duration,
    pub max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 4,
            base_delay: Duration::from_millis(25),
            max_delay: Duration::from_millis(250),
        }
    }
}

impl RetryPolicy {
    /// Computes bounded exponential backoff delay for 1-based retry attempt number.
    pub fn delay_for_attempt(self, attempt: usize) -> Duration {
        let shift = attempt.saturating_sub(1).min(10) as u32;
        let factor = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
        self.base_delay.saturating_mul(factor).min(self.max_delay)
    }
}

/// Default exclude globs injected into `initializationOptions` so language servers
/// do not waste CPU/memory indexing build artifacts or VCS metadata.
pub const DEFAULT_EXCLUDE_GLOBS: &[&str] = &[
    "**/.git/**",
    "**/node_modules/**",
    "**/target/**",
    "**/.venv/**",
    "**/venv/**",
    "**/__pycache__/**",
    "**/dist/**",
    "**/build/**",
    "**/.next/**",
    "**/.cache/**",
];

/// Builds language-specific `initializationOptions` with default exclude patterns injected.
pub fn default_initialization_options(language: Language) -> Value {
    let excludes: Vec<&str> = DEFAULT_EXCLUDE_GLOBS.to_vec();
    match language {
        Language::TypeScript | Language::JavaScript => json!({
            "preferences": {
                "includePackageJsonAutoImports": "auto"
            },
            "files": {
                "exclude": excludes
            },
            "vtsls": {
                "autoUseWorkspaceTsdk": true
            }
        }),
        Language::Python => json!({
            "python": {
                "analysis": {
                    "autoSearchPaths": true,
                    "diagnosticMode": "openFilesOnly",
                    "exclude": excludes
                }
            }
        }),
        Language::Rust => json!({
            "files": {
                // Compiler errors in excluded files are dropped, so leave out directories that
                // may contain modules, such as `build`.
                "excludeDirs": [".git", "node_modules", "target", ".venv"]
            },
            // Runs are requested when needed. Others would only cancel those.
            "checkOnSave": false,
            "cargo": {
                "buildScripts": { "enable": true }
            }
        }),
        Language::Go => json!({
            "directoryFilters": [
                "-.git",
                "-node_modules",
                "-target",
                "-.venv"
            ]
        }),
    }
}

/// Builds the settings tree that `workspace/configuration` requests are answered from. `options`
/// are those that the server got when it was initialized.
///
/// Rust and Go servers read the content of their settings section as initialization
/// options, while the options for the other servers already start at the top level.
pub fn workspace_settings(language: Language, options: Value) -> Value {
    match language {
        Language::Rust => json!({ "rust-analyzer": options }),
        Language::Go => json!({ "gopls": options }),
        Language::Python => {
            let mut settings = options;
            settings["pyright"] = json!({});
            settings["basedpyright"] = json!({ "analysis": settings["python"]["analysis"] });
            settings
        }
        Language::TypeScript | Language::JavaScript => {
            let mut settings = options;
            let shared = json!({ "preferences": settings["preferences"] });
            settings["typescript"] = shared.clone();
            settings["javascript"] = shared;
            settings["formattingOptions"] = json!({});
            settings
        }
    }
}

/// Returns the part of `settings` named by a possibly dotted `section`, such as
/// `python.analysis`. A missing or empty section stands for all settings, and an unknown
/// one yields `null` as the protocol requires.
pub fn configuration_section(settings: &Value, section: Option<&str>) -> Value {
    let Some(section) = section.filter(|s| !s.is_empty()) else {
        return settings.clone();
    };
    section
        .split('.')
        .try_fold(settings, |node, key| node.get(key))
        .cloned()
        .unwrap_or(Value::Null)
}

/// Writes a single Content-Length framed LSP JSON-RPC payload.
pub async fn write_lsp_frame<W: AsyncWrite + Unpin>(writer: &mut W, payload: &[u8]) -> Result<()> {
    if payload.len() > MAX_LSP_FRAME_BYTES {
        return Err(FastLspError::FrameTooLarge {
            size: payload.len(),
            limit: MAX_LSP_FRAME_BYTES,
        });
    }

    let header = format!("Content-Length: {}\r\n\r\n", payload.len());
    writer.write_all(header.as_bytes()).await?;
    writer.write_all(payload).await?;
    writer.flush().await?;
    Ok(())
}

/// Reads a single Content-Length framed LSP JSON-RPC payload.
///
/// Returns `Ok(None)` on clean EOF before any header bytes are read.
pub async fn read_lsp_frame<R: AsyncBufRead + Unpin>(reader: &mut R) -> Result<Option<Vec<u8>>> {
    let mut content_length: Option<usize> = None;
    let mut header_line = String::new();
    let mut saw_any_header = false;

    loop {
        header_line.clear();
        let bytes_read = reader.read_line(&mut header_line).await?;
        if bytes_read == 0 {
            if !saw_any_header {
                return Ok(None);
            }
            return Err(FastLspError::Protocol(
                "unexpected EOF while reading LSP headers".to_string(),
            ));
        }

        let trimmed = header_line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            if saw_any_header {
                break;
            }
            continue;
        }

        saw_any_header = true;
        if let Some((name, val)) = trimmed.split_once(':') {
            if name.trim().eq_ignore_ascii_case("Content-Length") {
                let len = val.trim().parse::<usize>().map_err(|_| {
                    FastLspError::Protocol(format!("invalid Content-Length header: {val}"))
                })?;
                if len > MAX_LSP_FRAME_BYTES {
                    return Err(FastLspError::FrameTooLarge {
                        size: len,
                        limit: MAX_LSP_FRAME_BYTES,
                    });
                }
                content_length = Some(len);
            }
        }
    }

    let len = content_length
        .ok_or_else(|| FastLspError::Protocol("missing Content-Length header".to_string()))?;
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).await?;
    Ok(Some(body))
}

type ServerRequestHandler = Arc<dyn Fn(&Value) -> Value + Send + Sync>;

/// Pre-registered handlers for server-to-client LSP requests (registered BEFORE `initialize`).
fn build_server_handlers(settings: Value) -> HashMap<String, ServerRequestHandler> {
    let mut map: HashMap<String, ServerRequestHandler> = HashMap::new();

    map.insert(
        "workspace/configuration".to_string(),
        Arc::new(move |params: &Value| {
            let items = params.get("items").and_then(Value::as_array);
            items
                .into_iter()
                .flatten()
                .map(|item| configuration_section(&settings, item["section"].as_str()))
                .collect()
        }),
    );

    map.insert(
        "client/registerCapability".to_string(),
        Arc::new(|_| Value::Null),
    );
    map.insert(
        "client/unregisterCapability".to_string(),
        Arc::new(|_| Value::Null),
    );
    map.insert(
        "window/workDoneProgress/create".to_string(),
        Arc::new(|_| Value::Null),
    );
    map.insert(
        "window/showMessageRequest".to_string(),
        Arc::new(|_| Value::Null),
    );
    // Acknowledged here; `dispatch_incoming_message` invalidates the affected results.
    map.insert(
        DIAGNOSTIC_REFRESH_METHOD.to_string(),
        Arc::new(|_| Value::Null),
    );

    map
}

/// How a server wants document changes delivered (`TextDocumentSyncKind`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DocumentChangeSync {
    #[default]
    None,
    Full,
    Incremental,
}

/// Document synchronization features announced by the server.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TextDocumentSync {
    pub open_close: bool,
    pub change: DocumentChangeSync,
    pub save: bool,
    pub save_include_text: bool,
}

/// Subset of the `initialize` response capabilities that drives client behavior.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ServerCapabilities {
    pub diagnostic_provider: bool,
    /// The server passes requests on to `tsserver`, see [`TSSERVER_REQUEST_COMMAND`].
    pub tsserver_requests: bool,
    /// The server is `rust-analyzer`, which runs the compiler on request.
    pub runs_compiler: bool,
    pub text_document_sync: TextDocumentSync,
}

impl ServerCapabilities {
    /// Parses the `initialize` result object.
    pub fn from_initialize_result(result: &Value) -> Self {
        let caps = &result["capabilities"];
        Self {
            diagnostic_provider: is_provided(&caps["diagnosticProvider"]),
            tsserver_requests: caps["executeCommandProvider"]["commands"]
                .as_array()
                .is_some_and(|commands| commands.iter().any(|c| c == TSSERVER_REQUEST_COMMAND)),
            runs_compiler: result["serverInfo"]["name"] == RUST_ANALYZER,
            text_document_sync: parse_text_document_sync(&caps["textDocumentSync"]),
        }
    }
}

fn is_provided(capability: &Value) -> bool {
    !matches!(capability, Value::Null | Value::Bool(false))
}

fn parse_text_document_sync(value: &Value) -> TextDocumentSync {
    let change_kind = |v: &Value| match v.as_u64() {
        Some(1) => DocumentChangeSync::Full,
        Some(2) => DocumentChangeSync::Incremental,
        _ => DocumentChangeSync::None,
    };
    if value.is_number() {
        // The legacy numeric form implies open, close, and save notifications.
        let change = change_kind(value);
        let enabled = change != DocumentChangeSync::None;
        return TextDocumentSync {
            open_close: enabled,
            change,
            save: enabled,
            save_include_text: false,
        };
    }
    TextDocumentSync {
        open_close: value["openClose"].as_bool().unwrap_or(false),
        change: change_kind(&value["change"]),
        save: is_provided(&value["save"]),
        save_include_text: value["save"]["includeText"].as_bool().unwrap_or(false),
    }
}

/// A message on its way to the server.
struct OutgoingFrame {
    payload: Vec<u8>,
    /// Dropped without a signal if the server is gone before it could be written.
    written: Option<oneshot::Sender<()>>,
}

type Reply = oneshot::Receiver<Result<Value>>;

/// Connection state shared between the client handle and its background tasks.
struct Connection {
    /// Why the server is gone, once it is.
    exit: watch::Sender<Option<ServerExit>>,
    /// Makes [`supervise`] end the processes at once.
    kill: Notify,
    /// Messages in the order in which [`write_frames`] sends them.
    outbox: mpsc::UnboundedSender<OutgoingFrame>,
    pending: Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>,
    next_id: AtomicU64,
    /// When the latest message of any kind arrived.
    heard_at: Mutex<Instant>,
    /// Silence after which a server that was asked something counts as hung in any case.
    hang_limit: Duration,
    /// Set while [`Self::suspect`] waits for a sign of life.
    is_suspected: AtomicBool,
    /// Set once the server was ended for its silence.
    is_hung: AtomicBool,
    /// The server only counts as hung after `hang_limit`, until it has answered a request.
    has_more_time: AtomicBool,
    /// When each [`ClientUse`] began.
    uses: Mutex<HashMap<u64, Instant>>,
    diagnostics: Arc<Mutex<DiagnosticsStore>>,
    progress: Mutex<ProgressTracker>,
    compiler_log: Mutex<CompilerLog>,
    /// Number of `workspace/diagnostic/refresh` requests received.
    diagnostic_refreshes: AtomicU64,
    /// Bumped on every diagnostics push or refresh, progress change, and on process death.
    activity: watch::Sender<u64>,
    logger: FileLogger,
}

impl Connection {
    /// Marks the server as gone and fails every in-flight request immediately. Only the first
    /// reason counts. Returns false if it had been given before.
    fn mark_dead(&self, exit: impl Into<ServerExit>) -> bool {
        let mut exit = exit.into();
        // Set the state before draining: `register` checks it under the same lock, so
        // no request can slip in after the drain and wait for its full timeout.
        let is_first = self.exit.send_if_modified(|current| {
            if let Some(first) = current {
                exit = first.clone();
                return false;
            }
            self.logger
                .info("lsp:client", &format!("connection closed: {exit}"));
            *current = Some(exit.clone());
            true
        });
        if let Ok(mut pending) = self.pending.lock() {
            for (_, tx) in pending.drain() {
                let _ = tx.send(Err(FastLspError::ServerExited(exit.clone())));
            }
        }
        self.signal_activity();
        is_first
    }

    /// Asks the server to shut down, unless it is gone already.
    ///
    /// Requests in progress fail first, and can then be repeated elsewhere. The server would
    /// otherwise reject them, which looks like an answer, and an empty one to many callers.
    fn request_shutdown(&self) -> Option<Reply> {
        if !self.mark_dead("it was told to stop") {
            return None;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, reply) = oneshot::channel();
        self.pending.lock().ok()?.insert(id, tx);
        self.send(&request_message(id, "shutdown", &Value::Null), None)
            .ok()?;
        Some(reply)
    }

    /// Ends the server without giving it a chance to do so itself.
    fn abort(&self, exit: ServerExit) {
        self.logger
            .warn("lsp:client", &format!("ending the language server: {exit}"));
        self.mark_dead(exit);
        self.kill.notify_one();
    }

    fn ensure_alive(&self) -> Result<()> {
        match &*self.exit.borrow() {
            Some(exit) => Err(FastLspError::ServerExited(exit.clone())),
            None => Ok(()),
        }
    }

    fn register(&self, id: u64) -> Result<Reply> {
        let (tx, rx) = oneshot::channel();
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| FastLspError::Protocol("pending request map poisoned".to_string()))?;
        self.ensure_alive()?;
        pending.insert(id, tx);
        Ok(rx)
    }

    fn unregister(&self, id: u64) -> Option<oneshot::Sender<Result<Value>>> {
        self.pending.lock().ok()?.remove(&id)
    }

    /// Queues one message for a server in use.
    fn enqueue(&self, message: &Value, written: Option<oneshot::Sender<()>>) -> Result<()> {
        self.ensure_alive()?;
        self.send(message, written)
    }

    /// Queues one message, even for a server that was told to stop. It is sent as a whole, whatever
    /// happens to the caller, or else the rest of the connection would be unusable.
    fn send(&self, message: &Value, written: Option<oneshot::Sender<()>>) -> Result<()> {
        let payload = serde_json::to_vec(message)?;
        if payload.len() > MAX_LSP_FRAME_BYTES {
            return Err(FastLspError::FrameTooLarge {
                size: payload.len(),
                limit: MAX_LSP_FRAME_BYTES,
            });
        }
        // Fails if the server is gone, which the caller finds out from `written`.
        let _ = self.outbox.send(OutgoingFrame { payload, written });
        Ok(())
    }

    /// Writes one message and waits until the server has taken it.
    async fn write(&self, message: &Value) -> Result<()> {
        let (written, receipt) = oneshot::channel();
        let mut exit = self.exit.subscribe();
        self.enqueue(message, Some(written))?;
        tokio::select! {
            Ok(()) = receipt => return Ok(()),
            _ = exit.wait_for(Option::is_some) => {}
        }
        self.ensure_alive()?;
        Err(FastLspError::ServerExited(
            "connection already closed".into(),
        ))
    }

    fn signal_activity(&self) {
        self.activity.send_modify(|n| *n = n.wrapping_add(1));
    }

    fn heard_at(&self) -> Instant {
        *self.heard_at.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn note_heard(&self) {
        *self.heard_at.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
    }

    /// Returns the silence after which the server counts as hung for those who gave up on something
    /// they asked at `asked_at`.
    fn patience(&self, asked_at: Instant) -> Duration {
        let uses = self.uses.lock().unwrap_or_else(PoisonError::into_inner);
        // It may be busy with what somebody else asked before and still waits for.
        let is_awaited = uses.values().any(|since| *since < asked_at);
        if is_awaited || self.has_more_time.load(Ordering::SeqCst) {
            self.hang_limit
        } else {
            HANG_PATIENCE.min(self.hang_limit)
        }
    }

    /// Finds out whether a server that did not finish what it was asked at `asked_at` is only busy.
    /// If it goes on to say nothing at all, it is ended, so that the next request gets a new one.
    fn suspect(self: &Arc<Self>, asked_at: Instant) {
        // Requests may be dropped together with the runtime, which ends the server anyway.
        let Ok(runtime) = Handle::try_current() else {
            return;
        };
        if self.is_dead() || self.is_suspected.swap(true, Ordering::SeqCst) {
            return;
        }
        let connection = Arc::clone(self);
        runtime.spawn(async move {
            let last_heard = connection.heard_at();
            let silent_since = last_heard.max(asked_at);
            // It may have nothing to say about what it was asked, but it has to reject this.
            let id = connection.next_id.fetch_add(1, Ordering::Relaxed);
            let _ = connection.enqueue(&request_message(id, BARRIER_REQUEST, &Value::Null), None);
            let probed_at = Instant::now();
            let mut exit = connection.exit.subscribe();
            while connection.heard_at() == last_heard && !connection.is_dead() {
                // Others may give up as well in the meantime.
                let limit = connection.patience(asked_at);
                let deadline = (silent_since + limit).max(probed_at + limit / 4);
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    let secs = silent_since.elapsed().as_secs();
                    connection.is_hung.store(true, Ordering::SeqCst);
                    connection.abort(format!("it has not responded for {secs}s").into());
                    break;
                }
                let step = left.min(SILENCE_CHECK_INTERVAL);
                let _ = timeout(step, exit.wait_for(Option::is_some)).await;
            }
            connection.is_suspected.store(false, Ordering::SeqCst);
        });
    }

    fn is_dead(&self) -> bool {
        self.exit.borrow().is_some()
    }
}

fn request_message(id: u64, method: &str, params: &Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

/// A request without a response so far. Dropping it tells the server not to go on with it.
struct PendingRequest<'a> {
    connection: &'a Arc<Connection>,
    id: u64,
    sent_at: Instant,
}

impl Drop for PendingRequest<'_> {
    fn drop(&mut self) {
        if self.connection.unregister(self.id).is_none() {
            return;
        }
        let cancel = json!({
            "jsonrpc": "2.0",
            "method": "$/cancelRequest",
            "params": { "id": self.id }
        });
        let _ = self.connection.enqueue(&cancel, None);
        self.connection.suspect(self.sent_at);
    }
}

/// Use of a server by one request, which may consist of many to the server.
pub struct ClientUse {
    connection: Arc<Connection>,
    id: u64,
    since: Instant,
}

impl ClientUse {
    pub fn since(&self) -> Instant {
        self.since
    }
}

impl Drop for ClientUse {
    fn drop(&mut self) {
        let mut uses = self
            .connection
            .uses
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        uses.remove(&self.id);
    }
}

/// Sends queued messages until the server has `ended`.
async fn write_frames(
    mut stdin: ChildStdin,
    mut queue: mpsc::UnboundedReceiver<OutgoingFrame>,
    connection: Arc<Connection>,
    mut ended: watch::Receiver<bool>,
) {
    let write_all = async {
        while let Some(frame) = queue.recv().await {
            let write = write_lsp_frame(&mut stdin, &frame.payload);
            match timeout(connection.hang_limit, write).await {
                Ok(Ok(())) => {
                    if let Some(written) = frame.written {
                        let _ = written.send(());
                    }
                }
                Ok(Err(err)) => {
                    connection.mark_dead(format!("write failed: {err}"));
                    return;
                }
                Err(_) => {
                    let secs = connection.hang_limit.as_secs();
                    let reason = format!("it has not read its input for {secs}s");
                    return connection.abort(reason.into());
                }
            }
        }
    };
    tokio::select! {
        () = write_all => {}
        _ = ended.wait_for(|ended| *ended) => {}
    }
}

/// Waits for the end of a server process and then cleans up behind it.
///
/// The process may be a launcher that dies without its children, which would go on using memory
/// and keep the output stream open. Ending the whole tree as soon as its root is gone also
/// fails pending requests right away.
async fn supervise(
    mut child: Child,
    processes: Arc<ProcessTree>,
    mut stop: watch::Receiver<bool>,
    ended: watch::Sender<bool>,
    connection: Arc<Connection>,
) {
    let stop_requested = tokio::select! {
        _ = child.wait() => None,
        changed = stop.changed() => Some(changed.is_ok()),
        () = connection.kill.notified() => Some(false),
    };
    match stop_requested {
        None => {
            // Pending requests need not wait until the rest of the tree is gone as well.
            connection.mark_dead("process exited");
            processes.end().await;
        }
        Some(true) => terminate_child_with_bounds(&mut child, &processes).await,
        // The server is hung, or the client was dropped without a shutdown.
        Some(false) => {
            processes.kill();
            let _ = child.kill().await;
        }
    }
    connection.mark_dead("process exited");
    ended.send_replace(true);
}

/// Asynchronous LSP 3.17 JSON-RPC 2.0 client managing a child language server process.
pub struct LspClient {
    processes: Arc<ProcessTree>,
    /// Tells the task owning the process to end it. Dropping this does the same, but at once.
    stop: watch::Sender<bool>,
    /// Becomes true once the process has ended.
    ended: watch::Receiver<bool>,
    connection: Arc<Connection>,
    capabilities: ServerCapabilities,
    /// Set when the server rejects requests for diagnostics despite announcing them.
    pull_diagnostics_unsupported: AtomicBool,
    initialized_at: Instant,
    retry_policy: RetryPolicy,
    logger: FileLogger,
    language: Language,
    compiler: SharedCompilerState,
    /// Directory whose files are part of the workspace.
    diagnostics_root: PathBuf,
    withheld: Option<WithheldTools>,
    /// Version that `tsserver` reported, or `None` if it does not tell.
    typescript_version: OnceLock<Option<String>>,
}

impl LspClient {
    /// Spawns a language server binary directly (never via a shell), pre-registers
    /// all server-to-client handlers, starts dedicated stdout/stderr background tasks,
    /// and executes the LSP `initialize` + `initialized` handshake.
    ///
    /// Workspace-wide diagnostics are limited to files inside `diagnostics_root`, which
    /// may enclose `workspace_root` (e.g. the repository containing a package).
    ///
    /// A server that says nothing for `hang_limit` after it was asked something is ended, and if
    /// nobody waits for it anymore, sooner.
    pub async fn spawn_and_initialize(
        server: &ResolvedServer,
        workspace_root: &Path,
        diagnostics_root: &Path,
        language: Language,
        hang_limit: Duration,
        logger: FileLogger,
    ) -> Result<Self> {
        let (options, (program, args)) = {
            let server = server.clone();
            tokio::task::spawn_blocking(move || {
                Ok::<_, FastLspError>((
                    initialization_options(&server, language)?,
                    server.launch_command(),
                ))
            })
            .await
            .map_err(DaemonError::BackgroundTask)??
        };
        let mut cmd = Command::new(&program);
        // The daemon may have been started by hand, with all variables of the user.
        cmd.env_clear().envs(server.environment.iter().cloned());
        if let Some(path) = &server.path_env {
            cmd.env("PATH", path);
        }
        if language == Language::Rust {
            cmd.env(LOG_ENV.0, LOG_ENV.1);
        }
        cmd.args(&args)
            .current_dir(workspace_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let (mut child, processes) = ProcessTree::spawn(&mut cmd, &logger).map_err(|e| {
            FastLspError::Protocol(format!(
                "failed to spawn language server '{}': {e}",
                server.executable.display()
            ))
        })?;

        let stdin = child.stdin.take().ok_or_else(|| {
            FastLspError::Protocol("failed to capture language server stdin".to_string())
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            FastLspError::Protocol("failed to capture language server stdout".to_string())
        })?;
        let stderr = child.stderr.take().ok_or_else(|| {
            FastLspError::Protocol("failed to capture language server stderr".to_string())
        })?;

        let (outbox, queue) = mpsc::unbounded_channel();
        let connection = Arc::new(Connection {
            exit: watch::Sender::new(None),
            kill: Notify::new(),
            outbox,
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            heard_at: Mutex::new(Instant::now()),
            hang_limit,
            is_suspected: AtomicBool::new(false),
            is_hung: AtomicBool::new(false),
            has_more_time: AtomicBool::new(false),
            uses: Mutex::default(),
            diagnostics: Arc::new(Mutex::new(DiagnosticsStore::with_workspace_root(
                diagnostics_root.to_path_buf(),
            ))),
            progress: Mutex::new(ProgressTracker::new(ReadinessSignal::for_preset(
                server.known_preset_id(),
            ))),
            compiler_log: Mutex::new(CompilerLog::default()),
            diagnostic_refreshes: AtomicU64::new(0),
            activity: watch::Sender::new(0),
            logger: logger.clone(),
        });
        let (ended_tx, ended) = watch::channel(false);
        tokio::spawn(write_frames(
            stdin,
            queue,
            Arc::clone(&connection),
            ended.clone(),
        ));

        // Pre-register server-to-client request handlers BEFORE sending `initialize`.
        let server_handlers = build_server_handlers(workspace_settings(language, options.clone()));

        // Dedicated async stderr drain task -> writes exclusively to FileLogger (never stdout).
        let stderr_logger = logger.clone();
        let stderr_connection = (language == Language::Rust).then(|| Arc::clone(&connection));
        let preset_tag = server.preset_id.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stderr);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let msg = line.trim();
                        if msg.contains(COMPILER_LOG_TARGET) || msg.contains(BARRIER_REQUEST) {
                            if let Some(connection) = &stderr_connection {
                                if let Ok(mut log) = connection.compiler_log.lock() {
                                    log.on_line(msg);
                                }
                                connection.signal_activity();
                                continue;
                            }
                        }
                        if !msg.is_empty() {
                            stderr_logger.info(&format!("lsp:{preset_tag}:stderr"), msg);
                        }
                    }
                }
            }
        });

        // Dedicated async stdout reader task dispatching responses, server requests, and notifications.
        let reader = Arc::clone(&connection);
        tokio::spawn(async move {
            let mut stdout = BufReader::new(stdout);
            let reason = loop {
                match read_lsp_frame(&mut stdout).await {
                    Ok(Some(bytes)) => {
                        reader.note_heard();
                        let Ok(msg) = serde_json::from_slice::<Value>(&bytes) else {
                            reader
                                .logger
                                .warn("lsp:reader", "failed to decode JSON-RPC frame");
                            continue;
                        };
                        dispatch_incoming_message(msg, &reader, &server_handlers);
                    }
                    Ok(None) => break "server closed its output stream".to_string(),
                    Err(err) => break format!("read failed: {err}"),
                }
            };
            reader.mark_dead(reason);
        });

        let processes = Arc::new(processes);
        let (stop, stop_requested) = watch::channel(false);
        tokio::spawn(supervise(
            child,
            Arc::clone(&processes),
            stop_requested,
            ended_tx,
            Arc::clone(&connection),
        ));

        let mut client = Self {
            processes,
            stop,
            ended,
            connection,
            capabilities: ServerCapabilities::default(),
            pull_diagnostics_unsupported: AtomicBool::new(false),
            initialized_at: Instant::now(),
            retry_policy: RetryPolicy::default(),
            logger,
            language,
            compiler: SharedCompilerState::default(),
            diagnostics_root: diagnostics_root.to_path_buf(),
            withheld: server.withheld.clone(),
            typescript_version: OnceLock::new(),
        };

        let init_result =
            client
                .initialize(workspace_root, options)
                .await
                .map_err(|err| match err {
                    // A server that cannot even start is a hard failure, not a session to retry.
                    FastLspError::ServerExited(reason) => FastLspError::Protocol(format!(
                        "language server '{}' exited during initialization: {reason}",
                        server.executable.display()
                    )),
                    other => other,
                })?;
        client.capabilities = ServerCapabilities::from_initialize_result(&init_result);
        client.initialized_at = Instant::now();
        Ok(client)
    }

    /// All processes of the server.
    pub fn processes(&self) -> &Arc<ProcessTree> {
        &self.processes
    }

    pub(crate) fn lock_diagnostics(&self) -> Result<MutexGuard<'_, DiagnosticsStore>> {
        self.connection
            .diagnostics
            .lock()
            .map_err(|_| FastLspError::Protocol("diagnostics store lock poisoned".to_string()))
    }

    pub fn readiness(&self) -> ServerReadiness {
        self.progress().state()
    }

    pub fn language(&self) -> Language {
        self.language
    }

    /// Returns a snapshot of what the server reported about its background work.
    pub fn progress(&self) -> ProgressTracker {
        self.connection
            .progress
            .lock()
            .map(|p| p.clone())
            .unwrap_or_default()
    }

    pub(crate) fn compiler_state(&self) -> &SharedCompilerState {
        &self.compiler
    }

    pub(crate) fn with_compiler_log<T>(&self, read: impl FnOnce(&CompilerLog) -> T) -> Option<T> {
        self.connection
            .compiler_log
            .lock()
            .ok()
            .map(|log| read(&log))
    }

    pub(crate) fn forget_compiler_runs(&self) {
        if let Ok(mut progress) = self.connection.progress.lock() {
            progress.forget_compiler_runs();
        }
    }

    /// Capabilities announced in the `initialize` response.
    pub fn capabilities(&self) -> &ServerCapabilities {
        &self.capabilities
    }

    /// When the `initialize` handshake completed.
    pub fn initialized_at(&self) -> Instant {
        self.initialized_at
    }

    /// Number of times the server declared all pulled diagnostics outdated.
    pub fn diagnostic_refreshes(&self) -> u64 {
        self.connection.diagnostic_refreshes.load(Ordering::SeqCst)
    }

    /// Subscribes to a signal raised on every diagnostics push or refresh, progress change,
    /// and on process death.
    pub fn subscribe_activity(&self) -> watch::Receiver<u64> {
        self.connection.activity.subscribe()
    }

    /// Returns false once the server process exited or its connection broke.
    pub fn is_alive(&self) -> bool {
        !self.connection.is_dead()
    }

    /// Ends the server at once. Its requests fail with `exit`.
    pub fn abort(&self, exit: ServerExit) {
        self.connection.abort(exit);
    }

    /// Registers a request that will need the server until the returned value is dropped.
    pub fn begin_use(&self) -> ClientUse {
        let connection = Arc::clone(&self.connection);
        let id = self.next_request_id();
        let since = Instant::now();
        connection
            .uses
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, since);
        ClientUse {
            connection,
            id,
            since,
        }
    }

    pub fn is_in_use(&self) -> bool {
        let uses = self.connection.uses.lock();
        !uses.unwrap_or_else(PoisonError::into_inner).is_empty()
    }

    /// Returns true if the server was ended because it was hung.
    pub fn is_hung(&self) -> bool {
        self.connection.is_hung.load(Ordering::SeqCst)
    }

    /// Gives the server as much time for its first answer as there is, because another one took too
    /// long for the same project. It might otherwise be replaced over and over, however close it is.
    pub fn allow_more_time(&self) {
        self.connection.has_more_time.store(true, Ordering::SeqCst);
    }

    /// Checks that the server is not hung after it did not finish what it was asked at `asked_at`.
    /// Returns at once and ends a hung server later.
    pub fn suspect(&self, asked_at: Instant) {
        self.connection.suspect(asked_at);
    }

    /// Returns true when the server announced a way to request diagnostics and has not
    /// rejected such a request.
    pub fn supports_pull_diagnostics(&self) -> bool {
        (self.capabilities.diagnostic_provider || self.capabilities.tsserver_requests)
            && !self.pull_diagnostics_unsupported.load(Ordering::Relaxed)
    }

    /// Waits until the server has handled everything it did before now, so that all of its
    /// messages about that have arrived. Returns false if it takes longer than `limit`.
    pub async fn wait_for_barrier(&self, limit: Duration) -> Result<bool> {
        Ok(self.wait_for_numbered_barrier(limit).await?.is_some())
    }

    /// Like [`Self::wait_for_barrier`], but returns the id of the request, or `None` if it takes
    /// longer than `limit`. Servers that log unknown requests mention it.
    pub(crate) async fn wait_for_numbered_barrier(&self, limit: Duration) -> Result<Option<u64>> {
        let id = self.next_request_id();
        let reply = self.send_request_as(id, BARRIER_REQUEST, Value::Null, limit);
        match reply.await {
            Ok(_) | Err(FastLspError::LspRpc { .. }) => Ok(Some(id)),
            Err(FastLspError::Timeout(_)) => Ok(None),
            Err(err) => Err(err),
        }
    }

    async fn initialize(&self, workspace_root: &Path, options: Value) -> Result<Value> {
        let root_uri = crate::lsp::uri::path_to_uri(workspace_root)?;
        let root_name = workspace_root
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("workspace");

        let params = json!({
            "processId": std::process::id(),
            "clientInfo": {
                "name": "fastlsp",
                "version": crate::BINARY_VERSION
            },
            "rootUri": root_uri,
            "workspaceFolders": [{
                "uri": root_uri,
                "name": root_name
            }],
            "initializationOptions": options,
            "capabilities": {
                "window": {
                    "workDoneProgress": true
                },
                "workspace": {
                    "configuration": true,
                    "workspaceFolders": true,
                    "didChangeWatchedFiles": {
                        "dynamicRegistration": true
                    },
                    "diagnostics": {
                        "refreshSupport": true
                    }
                },
                "textDocument": {
                    "synchronization": {
                        "didSave": true,
                        "dynamicRegistration": false
                    },
                    "publishDiagnostics": {
                        "relatedInformation": true
                    },
                    "diagnostic": {
                        "dynamicRegistration": false
                    },
                    "hover": {
                        "contentFormat": ["markdown", "plaintext"]
                    },
                    "definition": {
                        "linkSupport": true
                    },
                    "references": {},
                    "documentSymbol": {
                        "hierarchicalDocumentSymbolSupport": true
                    }
                },
                "experimental": {
                    SERVER_STATUS_CAPABILITY: true
                }
            }
        });

        let init_result = self
            .send_request_once("initialize", params, DEFAULT_REQUEST_TIMEOUT)
            .await?;
        self.notify("initialized", json!({})).await?;

        let capabilities = ServerCapabilities::from_initialize_result(&init_result);
        if let Ok(mut tracker) = self.connection.progress.lock() {
            tracker.on_initialized(capabilities.diagnostic_provider);
        }
        self.logger
            .info("lsp:client", "initialized language server");
        Ok(init_result)
    }

    /// Sends a JSON-RPC request with bounded exponential backoff retry on
    /// `-32801` (`ContentModified`) and `-32802` (`ServerCancelled`).
    pub async fn request(&self, method: &str, params: Value) -> Result<Value> {
        self.request_within(method, params, DEFAULT_REQUEST_TIMEOUT)
            .await
    }

    /// Like [`Self::request`] with another limit for each attempt.
    async fn request_within(&self, method: &str, params: Value, limit: Duration) -> Result<Value> {
        let mut attempt = 0usize;
        loop {
            attempt += 1;
            match self.send_request_once(method, params.clone(), limit).await {
                Ok(val) => {
                    self.connection.has_more_time.store(false, Ordering::SeqCst);
                    return Ok(val);
                }
                Err(FastLspError::LspRpc { code, message })
                    if is_retryable_lsp_error(code) && attempt < self.retry_policy.max_attempts =>
                {
                    let delay = self.retry_policy.delay_for_attempt(attempt);
                    self.logger.warn(
                        "lsp:retry",
                        &format!(
                            "retrying {method} after code {code} ({message}); attempt {attempt} in {}ms",
                            delay.as_millis()
                        ),
                    );
                    sleep(delay).await;
                }
                Err(err) => return Err(err),
            }
        }
    }

    fn next_request_id(&self) -> u64 {
        self.connection.next_id.fetch_add(1, Ordering::Relaxed)
    }

    async fn send_request_once(
        &self,
        method: &str,
        params: Value,
        limit: Duration,
    ) -> Result<Value> {
        self.send_request_as(self.next_request_id(), method, params, limit)
            .await
    }

    async fn send_request_as(
        &self,
        id: u64,
        method: &str,
        params: Value,
        limit: Duration,
    ) -> Result<Value> {
        let reply = self.connection.register(id)?;
        let _pending = PendingRequest {
            connection: &self.connection,
            id,
            sent_at: Instant::now(),
        };
        let exchange = async {
            self.connection
                .write(&request_message(id, method, &params))
                .await?;
            reply.await.unwrap_or_else(|_| {
                Err(FastLspError::Protocol(format!(
                    "response channel dropped for '{method}'"
                )))
            })
        };
        timeout(limit, exchange).await.unwrap_or_else(|_| {
            Err(FastLspError::Timeout(format!(
                "LSP request '{method}' timed out after {}s",
                limit.as_secs()
            )))
        })
    }

    /// Sends a JSON-RPC notification (no response expected).
    pub async fn notify(&self, method: &str, params: Value) -> Result<()> {
        self.connection
            .write(&json!({
                "jsonrpc": "2.0",
                "method": method,
                "params": params
            }))
            .await
    }

    pub async fn did_open(
        &self,
        uri: &str,
        language_id: &str,
        version: i32,
        text: &str,
    ) -> Result<()> {
        self.notify(
            "textDocument/didOpen",
            json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": language_id,
                    "version": version,
                    "text": text
                }
            }),
        )
        .await
    }

    /// Replaces the content of a document, which so far ends at `replaced_end`, by `text`.
    pub async fn did_change(
        &self,
        uri: &str,
        version: i32,
        replaced_end: Position,
        text: &str,
    ) -> Result<()> {
        let mut change = json!({ "text": text });
        // Without a range, `vtsls` 0.3.0 only replaces as many lines as the new text has. The rest
        // of a longer old text stays, and may define what the new one is missing.
        if self.capabilities.tsserver_requests
            && self.capabilities.text_document_sync.change == DocumentChangeSync::Incremental
        {
            change["range"] = json!({
                "start": { "line": 0, "character": 0 },
                "end": replaced_end
            });
        }
        self.notify(
            "textDocument/didChange",
            json!({
                "textDocument": {
                    "uri": uri,
                    "version": version
                },
                "contentChanges": [change]
            }),
        )
        .await
    }

    /// Reports that the document on disk matches its synced content, for servers that ask
    /// for save notifications. Some only run their full analysis at this point.
    pub async fn did_save(&self, uri: &str, text: &str) -> Result<()> {
        let sync = self.capabilities.text_document_sync;
        // Saving may start a run for one package that cancels a requested one.
        if !sync.save || self.capabilities.runs_compiler {
            return Ok(());
        }
        let mut params = json!({ "textDocument": { "uri": uri } });
        if sync.save_include_text {
            params["text"] = Value::from(text);
        }
        self.notify("textDocument/didSave", params).await
    }

    pub async fn did_close(&self, uri: &str) -> Result<()> {
        self.notify(
            "textDocument/didClose",
            json!({ "textDocument": { "uri": uri } }),
        )
        .await
    }

    pub async fn did_change_watched_files(
        &self,
        changes: &[(String, FileChangeType)],
    ) -> Result<()> {
        if changes.is_empty() {
            return Ok(());
        }
        let entries: Vec<Value> = changes
            .iter()
            .map(|(uri, kind)| {
                json!({
                    "uri": uri,
                    "type": *kind as u8
                })
            })
            .collect();
        self.notify(
            "workspace/didChangeWatchedFiles",
            json!({ "changes": entries }),
        )
        .await
    }

    /// Sends an LSP 3.17 pull diagnostic request (`textDocument/diagnostic`) and records
    /// the returned items in the hybrid `DiagnosticsStore`.
    ///
    /// A server that rejects the method is remembered, see `supports_pull_diagnostics`.
    pub async fn pull_diagnostics(&self, uri: &str) -> Result<()> {
        let refreshes = self.diagnostic_refreshes();
        let prev_id = self
            .connection
            .diagnostics
            .lock()
            .ok()
            .and_then(|s| s.previous_result_id(uri).map(ToString::to_string));

        let mut params = json!({
            "textDocument": { "uri": uri }
        });
        if let Some(id) = prev_id {
            if let Some(obj) = params.as_object_mut() {
                obj.insert("previousResultId".to_string(), Value::String(id));
            }
        }

        let resp = self
            .request("textDocument/diagnostic", params)
            .await
            .inspect_err(|err| self.note_rejected_pull(err))?;
        let canonical = normalize_uri(uri).unwrap_or_else(|_| uri.to_string());
        let kind = resp.get("kind").and_then(Value::as_str).unwrap_or("full");
        let result_id = resp
            .get("resultId")
            .and_then(Value::as_str)
            .map(ToString::to_string);

        let items = (kind != "unchanged").then(|| {
            let items = resp.get("items").and_then(Value::as_array);
            items
                .into_iter()
                .flatten()
                .filter_map(|v| DiagnosticItem::from_lsp_value(canonical.clone(), v))
                .collect::<Vec<_>>()
        });

        if let Ok(mut store) = self.connection.diagnostics.lock() {
            // A refresh handled since the request was sent outdates this report, so the
            // next pull must not refer to it.
            let result_id = result_id.filter(|_| self.diagnostic_refreshes() == refreshes);
            store.update_pull(canonical, result_id, items);
        }
        Ok(())
    }

    /// Remembers a server that turns out not to support requests for diagnostics.
    fn note_rejected_pull(&self, err: &FastLspError) {
        if let FastLspError::LspRpc {
            code: JSONRPC_ERR_METHOD_NOT_FOUND | JSONRPC_ERR_INVALID_REQUEST,
            ..
        } = err
        {
            self.pull_diagnostics_unsupported
                .store(true, Ordering::Relaxed);
        }
    }

    /// Asks `tsserver` for all diagnostics of `uri` and records them as the complete report.
    ///
    /// The diagnostics that TypeScript servers push arrive in several parts without telling
    /// which one is the last, and the first part is usually empty. `tsserver` answers these
    /// requests only after it has loaded the project and analyzed the synced content.
    pub async fn pull_tsserver_diagnostics(&self, uri: &str) -> Result<()> {
        let file = uri_to_path(uri)?.to_string_lossy().replace('\\', "/");
        let ask = |request: &'static str| {
            self.request(
                "workspace/executeCommand",
                json!({
                    "command": TSSERVER_REQUEST_COMMAND,
                    "arguments": [request, { "file": file }]
                }),
            )
        };
        let [syntactic, semantic, suggestion] = TSSERVER_DIAGNOSTIC_REQUESTS;
        let replies = tokio::try_join!(ask(syntactic), ask(semantic), ask(suggestion))
            .inspect_err(|err| self.note_rejected_pull(err))?;

        let canonical = normalize_uri(uri).unwrap_or_else(|_| uri.to_string());
        let mut items = Vec::new();
        for reply in [replies.0, replies.1, replies.2] {
            let Some(body) = reply.get("body").and_then(Value::as_array) else {
                return Err(FastLspError::Protocol(
                    "tsserver returned no diagnostics".to_string(),
                ));
            };
            items.extend(
                body.iter()
                    .filter_map(|v| DiagnosticItem::from_tsserver_value(canonical.clone(), v)),
            );
        }
        self.lock_diagnostics()?.update_complete(canonical, items);
        Ok(())
    }

    /// Makes `tsserver` read the file at `uri` from disk again, which must not be an open document.
    /// Does nothing if the file is not part of a loaded project.
    pub async fn reload_file(&self, uri: &str) -> Result<()> {
        let file = uri_to_path(uri)?.to_string_lossy().replace('\\', "/");
        self.request(
            "workspace/executeCommand",
            json!({
                "command": TSSERVER_REQUEST_COMMAND,
                "arguments": ["reload", { "file": file }]
            }),
        )
        .await?;
        Ok(())
    }

    /// Returns why results differ from those of the tools that the project brings along, if the
    /// user does not trust these.
    pub(crate) async fn withheld_tools_problem(&self) -> Result<Option<String>> {
        let Some(withheld) = self.withheld.clone() else {
            return Ok(None);
        };
        let find: Box<dyn FnOnce() -> Option<String> + Send> = match self.language {
            Language::Python => Box::new(move || python_problem(&withheld)),
            Language::TypeScript | Language::JavaScript => {
                let used = self.tsserver_version().await?;
                Box::new(move || typescript_problem(&withheld, used.as_deref()))
            }
            Language::Rust | Language::Go => return Ok(None),
        };
        // Looks at the file system every time, because packages may be installed at any time.
        Ok(tokio::task::spawn_blocking(find)
            .await
            .map_err(DaemonError::BackgroundTask)?)
    }

    async fn tsserver_version(&self) -> Result<Option<String>> {
        if let Some(version) = self.typescript_version.get() {
            return Ok(version.clone());
        }
        if !self.capabilities.tsserver_requests {
            return Ok(None);
        }
        let status = self
            .request(
                "workspace/executeCommand",
                json!({
                    "command": TSSERVER_REQUEST_COMMAND,
                    "arguments": ["status", {}]
                }),
            )
            .await;
        let version = match status {
            Err(FastLspError::ServerExited(reason)) => {
                return Err(FastLspError::ServerExited(reason))
            }
            // Another attempt may work.
            Err(FastLspError::Timeout(_)) => return Ok(None),
            status => status
                .ok()
                .and_then(|status| status["body"]["version"].as_str().map(str::to_string)),
        };
        Ok(self.typescript_version.get_or_init(|| version).clone())
    }

    /// Returns why `tsserver` does not check `uri` like the compiler would, if it knows.
    ///
    /// It goes on with default options where `tsc` reports an invalid configuration, so errors
    /// that need for example `strict` go missing without notice.
    pub(crate) async fn tsserver_project_problem(&self, uri: &str) -> Result<Option<String>> {
        let file = uri_to_path(uri)?.to_string_lossy().replace('\\', "/");
        let ask = |request: &'static str, arguments: Value| {
            self.request(
                "workspace/executeCommand",
                json!({
                    "command": TSSERVER_REQUEST_COMMAND,
                    "arguments": [request, arguments]
                }),
            )
        };
        let project = ask(
            "projectInfo",
            json!({ "file": file, "needFileNameList": false }),
        )
        .await?;
        // A configuration can extend a file on another machine.
        let is_file = |name: &str| {
            let path = Path::new(name);
            !leads_off_disk(path, &self.diagnostics_root) && path.is_file()
        };
        let project = &project["body"];
        if project["languageServiceDisabled"] == true {
            return Ok(Some(
                "the project is too large for tsserver, which only checks syntax".to_string(),
            ));
        }
        // Files outside of every project have made-up names of projects.
        let Some(config) = project["configFileName"]
            .as_str()
            .filter(|name| is_file(name))
        else {
            return Ok(None);
        };
        // Problems are only listed for the exact file asked about, so configurations that this one
        // extends have to be asked about by name. The list of files ends with them.
        let mut configs = vec![config.to_string()];
        let (root, path) = (self.diagnostics_root.clone(), PathBuf::from(config));
        let text = tokio::task::spawn_blocking(move || read_text_within(&root, &path)).await;
        // Without its text, asking is the only way to find out.
        let extends = !matches!(text, Ok(Ok(text)) if !text.contains("extends"));
        if extends {
            let files = ask(
                "projectInfo",
                json!({ "file": file, "needFileNameList": true }),
            )
            .await?;
            let files = files["body"]["fileNames"].as_array();
            configs.extend(
                files
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .skip_while(|name| *name != config)
                    .skip(1)
                    .map(str::to_string),
            );
        }
        for name in &configs {
            let short = name.rsplit('/').next().unwrap_or(name);
            // tsserver keeps this one to itself, because it belongs to no file.
            if !is_file(name) {
                return Ok(Some(format!("cannot read {short}, which tsconfig extends")));
            }
            let problems = ask(
                "semanticDiagnosticsSync",
                json!({ "file": name, "projectFileName": config }),
            )
            .await?;
            let first = problems["body"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|problem| problem["category"] == "error");
            if let Some(problem) = first {
                let text = problem["text"].as_str().unwrap_or("invalid configuration");
                return Ok(Some(match problem["code"].as_u64() {
                    Some(code) => format!("{short}: (TS{code}) {text}"),
                    None => format!("{short}: {text}"),
                }));
            }
        }
        Ok(None)
    }

    pub async fn hover(&self, uri: &str, pos: Position) -> Result<Value> {
        self.request(
            "textDocument/hover",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": pos.line, "character": pos.character }
            }),
        )
        .await
    }

    pub async fn definition(&self, uri: &str, pos: Position) -> Result<Value> {
        self.request(
            "textDocument/definition",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": pos.line, "character": pos.character }
            }),
        )
        .await
    }

    pub async fn references(&self, uri: &str, pos: Position, include_decl: bool) -> Result<Value> {
        self.request_within(
            "textDocument/references",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": pos.line, "character": pos.character },
                "context": { "includeDeclaration": include_decl }
            }),
            REFERENCES_TIMEOUT,
        )
        .await
    }

    pub async fn document_symbol(&self, uri: &str) -> Result<Value> {
        self.request(
            "textDocument/documentSymbol",
            json!({
                "textDocument": { "uri": uri }
            }),
        )
        .await
    }

    /// Fails all requests in progress and gracefully shuts down the child language server
    /// (`shutdown` + `exit`), falling back to forced process-tree / process-group termination if it
    /// does not exit promptly.
    pub async fn shutdown(&self) {
        if let Some(reply) = self.connection.request_shutdown() {
            let _ = timeout(LSP_SHUTDOWN_REQUEST_TIMEOUT, reply).await;
            let (written, receipt) = oneshot::channel();
            let exit = json!({ "jsonrpc": "2.0", "method": "exit", "params": null });
            if self.connection.send(&exit, Some(written)).is_ok() {
                let _ = timeout(LSP_EXIT_NOTIFY_TIMEOUT, receipt).await;
            }
        }

        self.stop.send_replace(true);
        let mut ended = self.ended.clone();
        let _ = timeout(SUPERVISOR_STOP_LIMIT, ended.wait_for(|ended| *ended)).await;
    }
}

/// Waits briefly for `child`, the root of `processes`, to exit cleanly, then ends what is left
/// of the tree and reaps the child so no zombies remain.
pub async fn terminate_child_with_bounds(child: &mut Child, processes: &ProcessTree) {
    let _ = timeout(LSP_GRACEFUL_EXIT_WAIT, child.wait()).await;
    // The child belongs to the tree until it is reaped, so do that while the tree ends.
    let (reaped, ()) = tokio::join!(timeout(LSP_FORCE_KILL_WAIT, child.wait()), processes.end());
    if !matches!(reaped, Ok(Ok(_))) {
        let _ = timeout(LSP_FORCE_KILL_WAIT, child.kill()).await;
    }
}

fn dispatch_incoming_message(
    msg: Value,
    connection: &Connection,
    server_handlers: &HashMap<String, ServerRequestHandler>,
) {
    let has_method = msg.get("method").and_then(Value::as_str);
    let has_id = msg.get("id");

    match (has_method, has_id) {
        // Server-to-client request: reply immediately using pre-registered handlers.
        (Some(method), Some(id)) => {
            let params = msg.get("params").cloned().unwrap_or(Value::Null);
            let result = if let Some(handler) = server_handlers.get(method) {
                handler(&params)
            } else {
                connection.logger.info(
                    "lsp:server_req",
                    &format!("returning null for unhandled server request '{method}'"),
                );
                Value::Null
            };

            let response = json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": result
            });
            // Waiting for the server to read it could keep it from writing.
            let _ = connection.send(&response, None);
            if method == "window/workDoneProgress/create" {
                if let (Some(token), Ok(mut tracker)) =
                    (progress_token(&params), connection.progress.lock())
                {
                    tracker.on_progress_created(token);
                }
                connection.signal_activity();
            }
            if method == DIAGNOSTIC_REFRESH_METHOD {
                if let Ok(mut store) = connection.diagnostics.lock() {
                    store.invalidate_pull_results();
                    // Counted under the lock, so a pull stored later notices the refresh.
                    connection
                        .diagnostic_refreshes
                        .fetch_add(1, Ordering::SeqCst);
                }
                connection.signal_activity();
            }
        }
        // Response to one of our outgoing requests.
        (None, Some(id_val)) => {
            let Some(id) = id_val.as_u64() else {
                return;
            };
            if let Some(tx) = connection.unregister(id) {
                if let Some(err_obj) = msg.get("error") {
                    let code = err_obj
                        .get("code")
                        .and_then(Value::as_i64)
                        .unwrap_or(-32603);
                    let message = err_obj
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown LSP error")
                        .to_string();
                    let _ = tx.send(Err(FastLspError::LspRpc { code, message }));
                } else {
                    let result = msg.get("result").cloned().unwrap_or(Value::Null);
                    let _ = tx.send(Ok(result));
                }
            }
        }
        // Server-to-client notification (`publishDiagnostics`, `$/progress`, etc.).
        (Some(method), None) => {
            let params = msg.get("params").unwrap_or(&Value::Null);
            handle_notification(method, params, connection);
        }
        (None, None) => {}
    }
}

/// Returns the progress token in `params`, which may be a string or a number.
fn progress_token(params: &Value) -> Option<String> {
    match params.get("token")? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn handle_notification(method: &str, params: &Value, connection: &Connection) {
    match method {
        "textDocument/publishDiagnostics" => {
            let Some(raw_uri) = params.get("uri").and_then(Value::as_str) else {
                return;
            };
            let canonical_uri = normalize_uri(raw_uri).unwrap_or_else(|_| raw_uri.to_string());
            let version = params.get("version").and_then(Value::as_i64);
            let items = params
                .get("diagnostics")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| DiagnosticItem::from_lsp_value(canonical_uri.clone(), v))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();

            if let Ok(mut store) = connection.diagnostics.lock() {
                store.update_push(canonical_uri, version, items);
            }
            if let Ok(mut tracker) = connection.progress.lock() {
                tracker.on_diagnostics_published();
            }
            connection.signal_activity();
        }
        "$/progress" => {
            let Some(token) = progress_token(params) else {
                return;
            };
            let kind = params["value"]["kind"].as_str().unwrap_or_default();
            let title = params["value"]["title"].as_str().unwrap_or_default();
            if let Ok(mut tracker) = connection.progress.lock() {
                tracker.on_progress(token, kind, title);
            }
            connection.signal_activity();
        }
        SERVER_STATUS_METHOD => {
            if let Ok(mut tracker) = connection.progress.lock() {
                tracker.on_server_status(params);
            }
            connection.signal_activity();
        }
        "window/logMessage" | "window/showMessage" => {
            if let Some(m) = params.get("message").and_then(Value::as_str) {
                connection.logger.info("lsp:notify", m);
                let ended_loading = connection
                    .progress
                    .lock()
                    .is_ok_and(|mut tracker| tracker.on_log_message(params["type"] == 1, m));
                if ended_loading {
                    connection.signal_activity();
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::BufReader;

    #[tokio::test]
    async fn content_length_frame_round_trip_and_size_cap() {
        let mut buf = Vec::new();
        let payload = br#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#;
        write_lsp_frame(&mut buf, payload).await.unwrap();

        let mut reader = BufReader::new(buf.as_slice());
        let decoded = read_lsp_frame(&mut reader).await.unwrap().unwrap();
        assert_eq!(decoded, payload);
        assert!(read_lsp_frame(&mut reader).await.unwrap().is_none());

        // Oversized header must be rejected before allocating body
        let oversized = format!("Content-Length: {}\r\n\r\n", MAX_LSP_FRAME_BYTES + 1);
        let mut bad_reader = BufReader::new(oversized.as_bytes());
        let err = read_lsp_frame(&mut bad_reader).await.unwrap_err();
        assert!(matches!(err, FastLspError::FrameTooLarge { .. }));
    }

    #[test]
    fn retry_classification_and_bounded_backoff() {
        assert!(is_retryable_lsp_error(LSP_ERR_CONTENT_MODIFIED));
        assert!(is_retryable_lsp_error(LSP_ERR_SERVER_CANCELLED));
        assert!(!is_retryable_lsp_error(-32601));
        assert!(!is_retryable_lsp_error(-32603));

        let policy = RetryPolicy::default();
        assert_eq!(policy.delay_for_attempt(1), Duration::from_millis(25));
        assert_eq!(policy.delay_for_attempt(2), Duration::from_millis(50));
        assert_eq!(policy.delay_for_attempt(3), Duration::from_millis(100));
        assert_eq!(policy.delay_for_attempt(4), Duration::from_millis(200));
        assert_eq!(policy.delay_for_attempt(5), Duration::from_millis(250));
    }

    #[test]
    fn server_capabilities_parse_all_announced_forms() {
        let parse = |caps: Value| {
            ServerCapabilities::from_initialize_result(&json!({ "capabilities": caps }))
        };

        for absent in [
            json!({}),
            json!({ "diagnosticProvider": null, "textDocumentSync": null }),
            json!({ "diagnosticProvider": false, "textDocumentSync": 0 }),
        ] {
            assert_eq!(parse(absent), ServerCapabilities::default());
        }

        let legacy = parse(json!({ "diagnosticProvider": {}, "textDocumentSync": 1 }));
        assert!(legacy.diagnostic_provider);
        assert_eq!(
            legacy.text_document_sync,
            TextDocumentSync {
                open_close: true,
                change: DocumentChangeSync::Full,
                save: true,
                save_include_text: false,
            }
        );

        let detailed = parse(json!({
            "textDocumentSync": {
                "openClose": true,
                "change": 2,
                "save": { "includeText": true }
            }
        }));
        assert!(!detailed.diagnostic_provider);
        assert_eq!(
            detailed.text_document_sync,
            TextDocumentSync {
                open_close: true,
                change: DocumentChangeSync::Incremental,
                save: true,
                save_include_text: true,
            }
        );
        assert!(!detailed.tsserver_requests);
        let commands = json!({ "commands": ["_other", "typescript.tsserverRequest"] });
        assert!(parse(json!({ "executeCommandProvider": commands })).tsserver_requests);
        let no_save = parse(json!({ "textDocumentSync": { "change": 1, "save": false } }));
        assert!(!no_save.text_document_sync.save);
    }

    fn settings(language: Language) -> Value {
        workspace_settings(language, default_initialization_options(language))
    }

    #[test]
    fn default_server_handlers_pre_registered_for_core_methods() {
        let handlers = build_server_handlers(settings(Language::Rust));
        assert!(handlers.contains_key("workspace/configuration"));
        assert!(handlers.contains_key("client/registerCapability"));
        assert!(handlers.contains_key("window/workDoneProgress/create"));

        let cfg_handler = &handlers["workspace/configuration"];
        let resp = cfg_handler(&json!({ "items": [{}, {}] }));
        assert_eq!(resp.as_array().map(Vec::len), Some(2));
        assert_eq!(cfg_handler(&json!({})), json!([]));

        let refresh = &handlers["workspace/diagnostic/refresh"];
        assert_eq!(refresh(&Value::Null), Value::Null);
    }

    #[test]
    fn configuration_requests_are_answered_per_section() {
        let ask = |language, sections: &[Value]| {
            let items: Vec<Value> = sections
                .iter()
                .map(|section| json!({ "scopeUri": "file:///repo", "section": section }))
                .collect();
            let handlers = build_server_handlers(settings(language));
            handlers["workspace/configuration"](&json!({ "items": items }))
        };

        let python = default_initialization_options(Language::Python);
        let analysis = &python["python"]["analysis"];
        assert_eq!(
            ask(
                Language::Python,
                &[
                    json!("python"),
                    json!("python.analysis"),
                    json!("python.analysis.diagnosticMode"),
                    json!("pyright"),
                    json!("basedpyright.analysis"),
                    json!("python.unknown.key"),
                    json!("editor"),
                ]
            ),
            json!([
                python["python"],
                analysis,
                "openFilesOnly",
                {},
                analysis,
                null,
                null
            ])
        );

        let rust = default_initialization_options(Language::Rust);
        assert_eq!(
            ask(
                Language::Rust,
                &[json!("rust-analyzer"), json!("rust-analyzer.cargo")]
            ),
            json!([rust, rust["cargo"]])
        );
        assert_eq!(
            ask(Language::Go, &[json!("gopls")]),
            json!([default_initialization_options(Language::Go)])
        );

        let settings = settings(Language::TypeScript);
        let auto_imports = &settings["preferences"]["includePackageJsonAutoImports"];
        assert_eq!(
            ask(
                Language::TypeScript,
                &[
                    json!("formattingOptions"),
                    json!("typescript.preferences.includePackageJsonAutoImports"),
                    json!("vtsls"),
                    json!(""),
                    Value::Null,
                ]
            ),
            json!([{}, auto_imports, settings["vtsls"], settings, settings])
        );
    }

    #[test]
    fn initialization_options_inject_default_excludes() {
        let ts_opts = default_initialization_options(Language::TypeScript);
        let excludes = ts_opts["files"]["exclude"].as_array().unwrap();
        assert!(excludes.iter().any(|v| v == "**/node_modules/**"));
        assert!(excludes.iter().any(|v| v == "**/.git/**"));

        let rs_opts = default_initialization_options(Language::Rust);
        let rs_excludes = rs_opts["files"]["excludeDirs"].as_array().unwrap();
        assert!(rs_excludes.iter().any(|v| v == "target"));
    }

    #[tokio::test]
    async fn terminate_child_with_bounds_forces_clean_reap_on_long_running_child() {
        #[cfg(windows)]
        let mut cmd = {
            let mut c = Command::new("powershell.exe");
            c.args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Start-Sleep -Seconds 30",
            ]);
            c
        };
        #[cfg(unix)]
        let mut cmd = {
            let mut c = Command::new("sh");
            c.args(["-c", "sleep 30"]);
            c
        };

        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        let (mut child, processes) =
            ProcessTree::spawn(&mut cmd, &FileLogger::noop()).expect("spawn test child");
        terminate_child_with_bounds(&mut child, &processes).await;

        // After bounded teardown, child must already be reaped with an exit status.
        assert!(
            child.try_wait().expect("try_wait").is_some(),
            "expected child process to be terminated and reaped"
        );
    }
}
