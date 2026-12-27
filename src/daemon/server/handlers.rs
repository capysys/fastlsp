//! RPC dispatch and the handlers behind each daemon method.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::Semaphore;
use tokio::time::timeout;

use super::compile::CompilerQuery;
use super::documents::SyncedDocument;
use super::lifecycle::measure_memory;
use super::pool::retire_sessions;
use super::session::{run_blocking, ClientContext, SessionLease, WorkspaceSession};
use super::{lock, DaemonState, MAX_REQUEST_LIMIT, REQUEST_TIMEOUT_ENV_VAR};
use crate::daemon::root::{is_file_on_disk, is_path_within_root, Language};
use crate::daemon::sync::ContentId;
use crate::error::{DaemonError, FastLspError, Result};
use crate::ipc::{
    ipc_endpoint_display, measure_rss_bytes, IpcRequest, IpcResponse, DAEMON_ERROR_CODE,
    DAEMON_STOPPING_CODE, PING_METHOD,
};
use crate::lsp::client::LspClient;
use crate::lsp::diagnostics::{
    DiagnosticsStore, DiagnosticsSummary, QueryTarget, MAX_DIAGNOSTICS_CAP,
};
use crate::lsp::fuzzy::{is_mentioned, resolve_symbol, ResolvedSymbol};
use crate::lsp::readiness::{LoadedAnswer, QueryScope};
use crate::lsp::settle::DiagnosticsTarget;
use crate::lsp::uri::{display_path, uri_to_path};
use crate::lsp::verdict::Verdict;

/// Time granted to a server to list the symbols of a document before its text is searched.
const SYMBOL_LOOKUP_LIMIT: Duration = Duration::from_secs(3);

/// Time for the file watcher to notice changes made just before a request.
const WATCHER_DELAY: Duration = Duration::from_millis(20);

/// Checks repeated because files changed in the meantime.
pub(super) const MAX_CHECK_ATTEMPTS: usize = 3;

/// Active workspace snapshot reported by `daemon/status`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveWorkspaceInfo {
    pub manifest_root: String,
    pub language: String,
    pub preset: String,
    /// Executable of the language server.
    #[serde(default)]
    pub server_path: String,
    pub readiness: String,
    /// The process that was started, which may only be a launcher.
    pub pid: Option<u32>,
    /// Memory of that process and all of its descendants.
    pub rss_bytes: Option<u64>,
}

/// Looks after the language server of a request that is given up, for lack of time or because the
/// client is gone. The server may be the reason.
#[derive(Default)]
struct HangWatch(Mutex<Option<(Arc<LspClient>, Instant)>>);

impl HangWatch {
    fn watch(&self, session: &SessionLease) {
        *lock(&self.0) = Some((Arc::clone(&session.client), session.since()));
    }

    fn finish(self) {
        lock(&self.0).take();
    }
}

impl Drop for HangWatch {
    fn drop(&mut self) {
        if let Some((client, asked_at)) = lock(&self.0).take() {
            client.suspect(asked_at);
        }
    }
}

impl DaemonState {
    pub async fn handle_rpc(self: &Arc<Self>, req: IpcRequest) -> IpcResponse {
        self.handle_queued_rpc(req, &Semaphore::new(1)).await
    }

    /// Handles a request as soon as one of the `permits` is free. The time until then counts, so
    /// that the client gets an answer in any case.
    pub(super) async fn handle_queued_rpc(
        self: &Arc<Self>,
        req: IpcRequest,
        permits: &Semaphore,
    ) -> IpcResponse {
        self.record_activity();
        let limit = req
            .timeout_ms
            .map_or(self.config.request_limit, Duration::from_millis)
            .min(MAX_REQUEST_LIMIT);
        let work = async {
            // Clients ask for a sign of life because of what holds the permits.
            let _permit = match req.method.as_str() {
                PING_METHOD => None,
                // Never closed, so this cannot fail.
                _ => permits.acquire().await.ok(),
            };
            self.dispatch_with_retry(&req).await
        };
        let outcome = timeout(limit, work).await.unwrap_or_else(|_| {
            Err(FastLspError::Timeout(format!(
                "{} timed out after {}s ({REQUEST_TIMEOUT_ENV_VAR})",
                req.method,
                limit.as_secs()
            )))
        });
        match outcome {
            Ok(val) => IpcResponse::ok(req.id, val),
            Err(err) => {
                let code = match err {
                    FastLspError::Daemon(DaemonError::ShuttingDown) => DAEMON_STOPPING_CODE,
                    // Told to stop during a second attempt.
                    FastLspError::ServerExited(ref exit)
                        if exit.is_retryable && lock(&self.pool).closed =>
                    {
                        DAEMON_STOPPING_CODE
                    }
                    _ => DAEMON_ERROR_CODE,
                };
                IpcResponse::err(req.id, code, err.to_string())
            }
        }
    }

    async fn dispatch_with_retry(self: &Arc<Self>, req: &IpcRequest) -> Result<Value> {
        match self.dispatch_rpc(req).await {
            Err(FastLspError::ServerExited(exit)) if exit.is_retryable => {
                // The server died while handling the request. Retry once on a new session;
                // a second death is most likely caused by the request itself.
                self.logger.warn(
                    "daemon:rpc",
                    &format!("retrying {} on a new session: {exit}", req.method),
                );
                self.dispatch_rpc(req).await
            }
            outcome => outcome,
        }
    }

    async fn dispatch_rpc(self: &Arc<Self>, req: &IpcRequest) -> Result<Value> {
        let watch = HangWatch::default();
        let outcome = self.dispatch_watched(req, &watch).await;
        watch.finish();
        outcome
    }

    async fn dispatch_watched(
        self: &Arc<Self>,
        req: &IpcRequest,
        watch: &HangWatch,
    ) -> Result<Value> {
        match req.method.as_str() {
            PING_METHOD => Ok(Value::Null),
            "daemon/status" => Ok(self.rpc_status().await),
            "daemon/shutdown" => {
                self.logger
                    .info("daemon:rpc", "shutdown requested by client");
                self.request_shutdown();
                Ok(json!({ "stopping": true }))
            }
            "lsp/check" => self.rpc_check(req, watch).await,
            "lsp/impact" => self.rpc_impact(req, watch).await,
            "lsp/context" => self.rpc_context(req, watch).await,
            "lsp/outline" => self.rpc_outline(req, watch).await,
            other => Err(DaemonError::UnknownMethod(other.to_string()).into()),
        }
    }

    async fn rpc_status(&self) -> Value {
        let (dead, sessions) = {
            let mut pool = lock(&self.pool);
            (pool.take_dead(), pool.ready())
        };
        retire_sessions(dead.into_iter().map(|(_, session)| session));
        let own_pid = std::process::id();
        let (memory, own_memory) =
            tokio::join!(measure_memory(&sessions), measure_rss_bytes(own_pid));
        let active: Vec<ActiveWorkspaceInfo> = sessions
            .into_iter()
            .zip(memory)
            .map(|((key, session), rss_bytes)| ActiveWorkspaceInfo {
                manifest_root: display_path(&key.manifest_root),
                language: key.language.config_key().to_string(),
                preset: session.preset_id.clone(),
                server_path: display_path(&session.executable),
                readiness: format!("{:?}", session.client.readiness()).to_lowercase(),
                pid: Some(session.client.processes().root()),
                rss_bytes,
            })
            .collect();

        json!({
            "pid": own_pid,
            "rss_bytes": own_memory,
            "binary_version": crate::BINARY_VERSION,
            "binary_path": std::env::current_exe().ok().map(|path| display_path(&path)),
            "protocol_version": crate::PROTOCOL_VERSION,
            "uptime_secs": self.started_at.elapsed().as_secs(),
            "connections_accepted": self.connections_accepted.load(Ordering::Relaxed),
            "ipc_endpoint": ipc_endpoint_display(),
            "log_file": self.logger.log_file_path().map(|path| display_path(&path)),
            "max_workspaces": self.config.max_workspaces,
            "max_memory_bytes": self.config.max_total_rss_bytes,
            "request_timeout_secs": self.config.request_limit.as_secs(),
            "idle_ttl_secs": self.config.idle_ttl.as_secs(),
            "active_workspaces": active
        })
    }

    async fn rpc_check(self: &Arc<Self>, req: &IpcRequest, watch: &HangWatch) -> Result<Value> {
        let workspace_wide = req
            .params
            .get("workspace_wide")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let directory = optional_path_param(&req.params, "directory");
        if Language::from_path(Path::new(required_str_param(&req.params, "file")?))?
            == Language::Rust
        {
            let (file, workspace_root) = requested_file(req)?;
            let (file, project) = self.locate_file(file, workspace_root.clone()).await?;
            let files = if workspace_wide {
                let files = req.params.get("files").cloned();
                files.and_then(|files| serde_json::from_value(files).ok())
            } else {
                Some(vec![file.clone()])
            };
            let query = CompilerQuery {
                workspace_root,
                project,
                file,
                directory,
                whole_workspace: workspace_wide,
                files,
            };
            let summary = self.check_compiled(query, &ClientContext::of(req)).await?;
            return Ok(serde_json::to_value(summary)?);
        }
        // The operating system reports a change a moment after it was made.
        tokio::time::sleep(WATCHER_DELAY).await;

        let started = Instant::now();
        let mut attempt = 0;
        let mut known_changes = HashMap::new();
        loop {
            attempt += 1;
            let document = self.sync_requested_file(req, watch).await?;
            let SyncedDocument {
                session,
                uri,
                snapshot,
                ..
            } = &document;
            let client = &session.client;
            session.wait_for_config_reload().await;

            let target = DiagnosticsTarget {
                uri,
                version: snapshot.version,
                push_baseline: snapshot.push_baseline,
                sent_at: snapshot.sent_at,
                workspace_wide,
            };
            let wait = self.config.wait_limits.for_diagnostics(client.language());
            let verdict = client.settle_diagnostics(&target, &wait).await?;
            let query = match &directory {
                Some(directory) => QueryTarget::Directory(directory),
                None if workspace_wide => QueryTarget::Workspace,
                None => QueryTarget::File(uri),
            };
            let mut summary = summarize(&*client.lock_diagnostics()?, false, query, verdict);

            if summary.is_complete() {
                // Looks for edits after reading the diagnostics, so that none in between is missed.
                let changed = has_changed(&document, &mut known_changes).await;
                if changed && attempt < MAX_CHECK_ATTEMPTS && started.elapsed() < wait.cold_start {
                    continue;
                }
                if changed {
                    summary.set_verdict(Verdict::stale("files kept changing during the check"));
                } else if !session.watches_files() {
                    summary.set_verdict(Verdict::stale(
                        "changes of other files go unnoticed because they cannot be watched",
                    ));
                }
            }
            if !summary.is_complete() {
                client.suspect(started);
            }
            return Ok(serde_json::to_value(summary)?);
        }
    }

    async fn rpc_impact(self: &Arc<Self>, req: &IpcRequest, watch: &HangWatch) -> Result<Value> {
        let params = &req.params;
        let symbol = required_str_param(params, "symbol")?;
        let mut document = self.sync_requested_file(req, watch).await?;
        let requested = RequestedSymbol::new(params, symbol, document.take_text()?)?;

        let SyncedDocument { session, uri, .. } = document;
        let client = &session.client;
        let answer = client
            .answer_when_loaded(QueryScope::Project, self.cold_start(client), || async {
                let found = requested.locate(client, &uri).await?;
                let references = client.references(&uri, found.at.position(), true).await;
                Ok(json!({ "found": found_json(&found), "references": references? }))
            })
            .await?;
        requested.respond(&uri, answer, &["references"])
    }

    async fn rpc_context(self: &Arc<Self>, req: &IpcRequest, watch: &HangWatch) -> Result<Value> {
        let params = &req.params;
        let symbol = required_str_param(params, "symbol")?;
        let mut document = self.sync_requested_file(req, watch).await?;
        let requested = RequestedSymbol::new(params, symbol, document.take_text()?)?;

        let SyncedDocument { session, uri, .. } = document;
        let client = &session.client;
        let answer = client
            .answer_when_loaded(QueryScope::File, self.cold_start(client), || async {
                let found = requested.locate(client, &uri).await?;
                let pos = found.at.position();
                Ok(json!({
                    "found": found_json(&found),
                    "hover": null_unless_exited(client.hover(&uri, pos).await)?,
                    "definition": null_unless_exited(client.definition(&uri, pos).await)?
                }))
            })
            .await?;
        requested.respond(&uri, answer, &["hover", "definition"])
    }

    async fn rpc_outline(self: &Arc<Self>, req: &IpcRequest, watch: &HangWatch) -> Result<Value> {
        let SyncedDocument { session, uri, .. } = self.sync_requested_file(req, watch).await?;
        let symbols = self.document_symbols(&session.client, &uri).await?;
        Ok(json!({
            "uri": uri,
            "symbols": symbols.value,
            "indexing": symbols.indexing
        }))
    }

    /// Requests the symbols of a document.
    ///
    /// They only depend on its text, so they are normally available at once. While loading a
    /// project, however, servers may not know the file for a moment and report nothing.
    async fn document_symbols(&self, client: &LspClient, uri: &str) -> Result<LoadedAnswer> {
        let before = client.progress();
        let first = client.document_symbol(uri).await;
        if first.as_ref().is_ok_and(has_entries) {
            return first.map(|value| LoadedAnswer {
                value,
                indexing: false,
            });
        }
        let steady = !before.is_loading(QueryScope::File)
            && client.progress().generation() == before.generation();
        if steady || matches!(first, Err(FastLspError::ServerExited(_))) {
            return first.map(|value| LoadedAnswer {
                value,
                indexing: false,
            });
        }
        client
            .answer_when_loaded(QueryScope::File, self.cold_start(client), || {
                client.document_symbol(uri)
            })
            .await
    }

    /// Returns how long a request may wait for `client` to load its project.
    fn cold_start(&self, client: &LspClient) -> Duration {
        self.config.wait_limits.cold_start(client.language())
    }

    /// Syncs the file named by the `file` and `workspace_root` parameters.
    ///
    /// Goes on if the request is cancelled. Otherwise, the server might have received something
    /// that nobody keeps account of, or be stopped halfway through its start.
    async fn sync_requested_file(
        self: &Arc<Self>,
        req: &IpcRequest,
        watch: &HangWatch,
    ) -> Result<SyncedDocument> {
        let (file, workspace_root) = requested_file(req)?;
        let state = Arc::clone(self);
        let client = ClientContext::of(req);
        let open = async move { state.open_session(file, workspace_root, &client).await };
        let (session, file) = tokio::spawn(open)
            .await
            .map_err(DaemonError::BackgroundTask)??;
        watch.watch(&session);
        tokio::spawn(Self::sync_file(session, file))
            .await
            .map_err(DaemonError::BackgroundTask)?
    }
}

/// Returns true if the document or anything else that may matter was edited since it was synced.
///
/// `known` contains the changes found by earlier calls for the same request. A build script may
/// write the same source files in every compiler run, which is only a change the first time.
async fn has_changed(
    document: &SyncedDocument,
    known: &mut HashMap<PathBuf, Option<ContentId>>,
) -> bool {
    let session: &WorkspaceSession = &document.session;
    let documents = session.documents.lock().await;
    if session.is_config_outdated() {
        return true;
    }
    // Another request may have sent an edit in the meantime, so that nothing is unsent.
    let mut changed = !documents.is_current(&document.path, &document.snapshot)
        || documents.edits() != document.edits
        || documents.has_unread();
    let Some(unsent) = session.unsent_changes(&documents) else {
        return true;
    };
    drop(documents);
    let read = run_blocking(move || {
        let read = |path: PathBuf| (ContentId::of_file(&path), path);
        Ok(unsent.into_iter().map(read).collect::<Vec<_>>())
    });
    let Ok(contents) = read.await else {
        return true;
    };
    for (content, path) in contents {
        changed |= known.insert(path, content) != Some(content);
    }
    changed
}

/// Collects the diagnostics for `target` and takes into account what errors in other files mean
/// for them. That only makes sense if `store` contains the errors `of_compiler`: language servers
/// only report on open files, so what they know about the rest is accidental.
pub(super) fn summarize(
    store: &DiagnosticsStore,
    of_compiler: bool,
    target: QueryTarget<'_>,
    mut verdict: Verdict,
) -> DiagnosticsSummary {
    let mut summary = store.query(target, MAX_DIAGNOSTICS_CAP);
    if of_compiler {
        let errors = store.errors_outside(target);
        summary.errors_elsewhere = errors.len();
        summary.first_error_elsewhere = errors.first().map(|error| (*error).clone());
        let blocking = errors
            .iter()
            .any(|error| !is_independent_target(&error.uri, target));
        if verdict.is_complete() && blocking && !summary.has_errors() {
            verdict = Verdict::partial(
                "errors in other files may have kept the compiler from checking this scope",
            );
        }
    }
    summary.set_verdict(verdict);
    summary
}

/// Returns the `file` and `workspace_root` parameters.
fn requested_file(req: &IpcRequest) -> Result<(PathBuf, PathBuf)> {
    let file = required_str_param(&req.params, "file")?;
    // Guessing it from the file would let a link in the path move it.
    let workspace_root = optional_path_param(&req.params, "workspace_root")
        .ok_or(DaemonError::MissingParameter("workspace_root"))?;
    if workspace_root.is_absolute() {
        Ok((PathBuf::from(file), workspace_root))
    } else {
        Err(FastLspError::SecurityPolicy(format!(
            "workspace root '{}' is not an absolute path",
            workspace_root.display()
        )))
    }
}

/// Returns true if the file belongs to a test, benchmark or example, on which no other crate
/// depends, and is not next to the checked file.
fn is_independent_target(uri: &str, target: QueryTarget<'_>) -> bool {
    let Ok(path) = uri_to_path(uri) else {
        return false;
    };
    let target_dir = path.ancestors().find(|dir| {
        let name = dir.file_name().and_then(|name| name.to_str());
        matches!(name, Some("tests" | "benches" | "examples"))
            && dir
                .parent()
                .is_some_and(|package| is_file_on_disk(&package.join("Cargo.toml")))
    });
    let checked = match target {
        QueryTarget::File(uri) => uri_to_path(uri).ok(),
        QueryTarget::Directory(dir) => Some(dir.to_path_buf()),
        QueryTarget::Workspace => None,
    };
    match (target_dir, checked) {
        (Some(target_dir), Some(checked)) => !is_path_within_root(&checked, target_dir),
        _ => false,
    }
}

fn has_entries(value: &Value) -> bool {
    value.as_array().is_some_and(|entries| !entries.is_empty())
}

/// Symbol named by the parameters of a request.
struct RequestedSymbol<'a> {
    name: &'a str,
    file: &'a str,
    /// Zero-based.
    line_hint: Option<u32>,
    language: Language,
    text: String,
}

impl<'a> RequestedSymbol<'a> {
    /// Fails right away if the document cannot contain the symbol.
    fn new(params: &'a Value, name: &'a str, text: String) -> Result<Self> {
        let file = required_str_param(params, "file")?;
        let line_hint = params
            .get("line_hint")
            .or_else(|| params.get("line"))
            .and_then(Value::as_u64)
            .map(|line| u32::try_from(line).unwrap_or(u32::MAX).saturating_sub(1));
        let requested = Self {
            name,
            file,
            line_hint,
            language: Language::from_path(Path::new(file))?,
            text,
        };
        if is_mentioned(&requested.text, name) {
            Ok(requested)
        } else {
            Err(requested.not_found())
        }
    }

    /// Looks the symbol up among those of the document, or else in its text.
    async fn locate(&self, client: &LspClient, uri: &str) -> Result<ResolvedSymbol> {
        let lookup = timeout(SYMBOL_LOOKUP_LIMIT, client.document_symbol(uri));
        let symbols = match lookup.await {
            Ok(symbols) => null_unless_exited(symbols)?,
            Err(_) => Value::Null,
        };
        self.resolve(&symbols)
    }

    fn resolve(&self, document_symbols: &Value) -> Result<ResolvedSymbol> {
        resolve_symbol(
            &self.text,
            self.name,
            self.line_hint,
            self.language,
            document_symbols,
        )
        .ok_or_else(|| self.not_found())
    }

    fn not_found(&self) -> FastLspError {
        FastLspError::SymbolNotFound {
            symbol: self.name.to_string(),
            file: self.file.to_string(),
        }
    }

    /// Creates the response from the `fields` of `answer` and the symbol it is about.
    fn respond(&self, uri: &str, answer: LoadedAnswer, fields: &[&str]) -> Result<Value> {
        let found = match answer.value.get("found") {
            Some(found) => found.clone(),
            // The server is too busy to answer anything.
            None => found_json(&self.resolve(&Value::Null)?),
        };
        let mut response = json!({
            "uri": uri,
            "symbol": found["name"],
            "position": found["position"],
            "indexing": answer.indexing
        });
        for &field in fields {
            response[field] = answer.value[field].clone();
        }
        Ok(response)
    }
}

fn found_json(found: &ResolvedSymbol) -> Value {
    json!({ "name": found.name, "position": found.at.position() })
}

/// Treats a failed optional lookup as absent, but reports the death of the server so the
/// request can be retried on a new session.
fn null_unless_exited(result: Result<Value>) -> Result<Value> {
    match result {
        Err(FastLspError::ServerExited(reason)) => Err(FastLspError::ServerExited(reason)),
        other => Ok(other.unwrap_or(Value::Null)),
    }
}

fn optional_path_param(params: &Value, field: &str) -> Option<PathBuf> {
    params
        .get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

fn required_str_param<'a>(params: &'a Value, field: &'static str) -> Result<&'a str> {
    params
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| DaemonError::MissingParameter(field).into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::logger::FileLogger;
    use crate::daemon::server::DaemonConfig;

    /// Older and newer clients print these messages as received.
    #[tokio::test]
    async fn rejected_requests_keep_their_wire_format() {
        let (state, _shutdown) = DaemonState::new(DaemonConfig::default(), FileLogger::noop());
        let respond = |method: &str, params: Value| {
            let request = IpcRequest::new(7, method, params);
            let state = Arc::clone(&state);
            async move { serde_json::to_value(state.handle_rpc(request).await).unwrap() }
        };
        let error = |code: i32, message: &str| json!({ "id": 7, "result": null, "error": { "code": code, "message": message } });
        let failure = |message: &str| error(-32000, message);

        assert_eq!(
            respond("lsp/unknown", json!({})).await,
            failure("protocol error: unknown RPC method: lsp/unknown")
        );
        assert_eq!(
            respond("lsp/check", json!({})).await,
            failure("protocol error: missing required parameter 'file'")
        );
        assert_eq!(
            respond("lsp/impact", json!({ "file": "a.rs" })).await,
            failure("protocol error: missing required parameter 'symbol'")
        );

        assert_eq!(
            respond("lsp/outline", json!({ "file": "a.rs" })).await,
            failure("protocol error: missing required parameter 'workspace_root'")
        );
        assert_eq!(
            respond(
                "lsp/check",
                json!({ "file": "a.rs", "workspace_root": "x" })
            )
            .await,
            failure("security policy violation: workspace root 'x' is not an absolute path")
        );

        state.shutdown_all_sessions().await;
        let root = std::env::current_dir().unwrap();
        let params = json!({ "file": root.join("src/lib.rs"), "workspace_root": root });
        assert_eq!(
            respond("lsp/outline", params).await,
            error(-32001, "daemon unavailable: the daemon is shutting down")
        );
    }

    #[test]
    fn missing_symbols_keep_their_message() {
        let params = json!({ "file": "a.rs" });
        let request = |text: &str| RequestedSymbol::new(&params, "missing", text.to_string());
        let expected = "protocol error: symbol 'missing' not found in a.rs";
        let err = request("fn main() {}").err().expect("not mentioned");
        assert_eq!(err.to_string(), expected);
        let requested = request("fn main() {} // missing").expect("mentioned");
        let err = requested.resolve(&Value::Null).unwrap_err();
        assert_eq!(err.to_string(), expected);
    }
}
