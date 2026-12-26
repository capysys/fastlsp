//! Tracks whether a language server has loaded the project it is asked about.
//!
//! Most servers answer requests while they are still loading, from whatever they know by
//! then: a single file, or nothing at all. The answers look complete, so the only way to
//! tell them apart is to know when loading is over, which every server announces
//! differently, see [`ReadinessSignal`].

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::time::timeout;

use crate::error::{FastLspError, Result};
use crate::lsp::client::LspClient;
use crate::lsp::compiler::CompilerRuns;

/// Notification of `rust-analyzer` telling whether it has work left, sent to clients that
/// ask for it with [`SERVER_STATUS_CAPABILITY`].
pub const SERVER_STATUS_METHOD: &str = "experimental/serverStatus";

/// Experimental client capability enabling [`SERVER_STATUS_METHOD`].
pub const SERVER_STATUS_CAPABILITY: &str = "serverStatusNotification";

/// A server that has not given its expected signal for this long is taken for one that never
/// does, such as an unusual version, instead of being waited for on every request.
const MISSING_SIGNAL_LIMIT: Duration = Duration::from_secs(60);

/// How long a progress token announced by `window/workDoneProgress/create` counts as running
/// before its `begin` arrives.
const ANNOUNCED_TOKEN_LIMIT: Duration = Duration::from_secs(1);

/// Upper bound on sleeping between two looks at the state, which also changes by the passing
/// of the limits above.
const RECHECK_INTERVAL: Duration = Duration::from_millis(250);

/// Requests repeated because the project was loading while the server answered.
const MAX_ATTEMPTS: usize = 4;

/// Time granted to a server that is still loading to answer with what it has so far.
const PARTIAL_ANSWER_LIMIT: Duration = Duration::from_secs(5);

/// Lifecycle state of a language server session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServerReadiness {
    Cold,
    Indexing,
    Ready,
}

/// What a server that sends [`SERVER_STATUS_METHOD`] thinks of the project, apart from `ok`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerHealth {
    /// Works with restrictions, for example without build scripts.
    Warning,
    /// Does not work, for example because of an invalid manifest.
    Error,
}

/// How a server lets its clients know that it has loaded the project.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ReadinessSignal {
    /// `rust-analyzer`: [`SERVER_STATUS_METHOD`] with `quiescent: true`. Its progress is no
    /// substitute, because it pauses between phases and also covers `cargo check`.
    ServerStatus,
    /// Pyright and its forks: a log message with the number of source files found. They
    /// answer reference searches from the open files before that. Their progress reports
    /// belong to single requests or to the analysis of open files, see
    /// [`ProgressTracker::is_analyzing`], but not to loading.
    SourceScan,
    /// TypeScript servers: the end of the progress shown while `tsserver` loads a project,
    /// or any published diagnostics. A second process that only sees single files answers
    /// until then.
    ProjectLoad,
    /// Everything else: ready unless some progress is reported.
    #[default]
    ProgressOnly,
}

impl ReadinessSignal {
    /// Returns the signal of the built-in server preset `id`.
    pub fn for_preset(id: Option<&str>) -> Self {
        match id {
            Some("rust-analyzer") => Self::ServerStatus,
            Some("pyright" | "basedpyright") => Self::SourceScan,
            Some("vtsls" | "typescript-language-server") => Self::ProjectLoad,
            _ => Self::ProgressOnly,
        }
    }
}

/// How much of the project a request depends on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryScope {
    /// One file and what it imports.
    File,
    /// Every file of the project.
    Project,
}

/// State machine over everything a server says about its background work.
#[derive(Debug, Clone, Default)]
pub struct ProgressTracker {
    signal: ReadinessSignal,
    initialized_at: Option<Instant>,
    active_tokens: HashSet<String>,
    /// Tokens created by the server whose progress has not begun yet.
    announced_tokens: HashMap<String, Instant>,
    /// Latest `quiescent` flag, if the server sends any.
    quiescent: Option<bool>,
    /// The expected signal has arrived at least once.
    loaded_once: bool,
    seen_progress: bool,
    settle_count: u64,
    settled_at: Option<Instant>,
    generation: u64,
    /// Latest `health` and its explanation, unless everything is fine.
    health: Option<(ServerHealth, String)>,
    compiler_runs: CompilerRuns,
    config_problem: ConfigProblem,
}

/// Complaint of Pyright about its configuration, which it then ignores in part or as a whole.
#[derive(Debug, Clone, Default)]
struct ConfigProblem {
    message: Option<String>,
    /// The project was loaded since, so the next message about the configuration starts over.
    is_settled: bool,
}

impl ConfigProblem {
    fn on_log_message(&mut self, is_error: bool, message: &str) {
        const LOADING: [&str; 3] = [
            "Loading configuration file",
            "Loading pyproject.toml file",
            "No configuration file found",
        ];
        const COMPLAINTS: [&str; 2] = ["Config ", "Pyproject file"];
        let complains = is_error && COMPLAINTS.iter().any(|start| message.starts_with(start));
        if !complains && !LOADING.iter().any(|start| message.starts_with(start)) {
            return;
        }
        if std::mem::take(&mut self.is_settled) {
            self.message = None;
        }
        if complains && self.message.is_none() {
            let line = message.lines().next().unwrap_or_default();
            self.message = Some(line.trim().to_string());
        }
    }
}

impl ProgressTracker {
    pub fn new(signal: ReadinessSignal) -> Self {
        Self {
            signal,
            ..Self::default()
        }
    }

    pub fn signal(&self) -> ReadinessSignal {
        self.signal
    }

    pub fn state(&self) -> ServerReadiness {
        if self.initialized_at.is_none() && !self.has_running_work() {
            ServerReadiness::Cold
        } else if self.has_running_work() || self.is_loading(QueryScope::Project) {
            ServerReadiness::Indexing
        } else {
            ServerReadiness::Ready
        }
    }

    /// Returns true while answers to requests of the given `scope` may be incomplete because
    /// the project is still being loaded. Work that does not affect them, such as a compiler
    /// run, does not count.
    pub fn is_loading(&self, scope: QueryScope) -> bool {
        if let Some(quiescent) = self.quiescent {
            return !quiescent;
        }
        let missing_signal = !self.loaded_once
            && self
                .initialized_at
                .is_none_or(|at| at.elapsed() < MISSING_SIGNAL_LIMIT);
        match self.signal {
            // Single files are analyzed without knowing about the others.
            ReadinessSignal::SourceScan => scope == QueryScope::Project && missing_signal,
            ReadinessSignal::ServerStatus | ReadinessSignal::ProjectLoad => {
                missing_signal || self.has_running_work()
            }
            ReadinessSignal::ProgressOnly => self.has_running_work(),
        }
    }

    /// Returns true while any reported background work is unfinished.
    pub fn has_running_work(&self) -> bool {
        self.quiescent == Some(false)
            || (self.tracks_progress() && self.has_open_tokens(ANNOUNCED_TOKEN_LIMIT))
    }

    /// Returns true while Pyright or one of its forks still has open files to analyze.
    ///
    /// They analyze in slices. After each one, they publish the diagnostics of every changed
    /// file, whether it was its turn yet or not. For those still waiting, these are the
    /// diagnostics of the previous content under the version of the new one. Right after that,
    /// they report progress if there is anything left to do, and its end once there is not.
    pub fn is_analyzing(&self) -> bool {
        // Progress begins after the client has confirmed it, which a busy server only notices
        // at the end of the next slice.
        self.signal == ReadinessSignal::SourceScan && self.has_open_tokens(MISSING_SIGNAL_LIMIT)
    }

    fn has_open_tokens(&self, announced_limit: Duration) -> bool {
        !self.active_tokens.is_empty()
            || self
                .announced_tokens
                .values()
                .any(|at| at.elapsed() < announced_limit)
    }

    /// Returns true once the server has reported any background work.
    pub fn seen_progress(&self) -> bool {
        self.seen_progress
    }

    /// Number of times all reported background work has finished.
    pub fn settle_count(&self) -> u64 {
        self.settle_count
    }

    /// When all reported background work last finished.
    pub fn settled_at(&self) -> Option<Instant> {
        self.settled_at
    }

    /// Changes whenever loading starts, continues or ends, so that two equal values mean that
    /// nothing was loaded in between.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Returns what is wrong with the project according to the server.
    pub fn health(&self) -> Option<(ServerHealth, &str)> {
        self.health
            .as_ref()
            .map(|(health, message)| (*health, message.as_str()))
    }

    pub fn compiler_runs(&self) -> &CompilerRuns {
        &self.compiler_runs
    }

    pub(crate) fn forget_compiler_runs(&mut self) {
        self.compiler_runs.clear();
    }

    /// Returns why the server does not follow the configuration of the project.
    pub fn config_problem(&self) -> Option<&str> {
        self.config_problem.message.as_deref()
    }

    /// Records the end of the `initialize` handshake.
    ///
    /// `answers_pulls` tells that the server computes diagnostics on request. No TypeScript
    /// server built on `tsserver` does, and one that does has to load the project before it
    /// can answer anything, so there is no signal to wait for.
    pub fn on_initialized(&mut self, answers_pulls: bool) {
        self.initialized_at = Some(Instant::now());
        if answers_pulls && self.signal == ReadinessSignal::ProjectLoad {
            self.signal = ReadinessSignal::ProgressOnly;
        }
    }

    /// Records a `window/workDoneProgress/create` request.
    pub fn on_progress_created(&mut self, token: String) {
        self.announced_tokens.insert(token, Instant::now());
        if self.tracks_progress() {
            self.note_loading_progress();
        }
    }

    /// Processes a `$/progress` notification payload. Only `begin` has a `title`.
    pub fn on_progress(&mut self, token: String, kind: &str, title: &str) {
        self.compiler_runs.on_progress(&token, kind);
        if !self.tracks_progress() {
            self.announced_tokens.remove(&token);
            // Unlike single requests, the analysis of open files has no title.
            if kind == "begin" && title.is_empty() {
                self.active_tokens.insert(token);
            } else if kind == "end" {
                self.active_tokens.remove(&token);
            }
            return;
        }
        match kind {
            "begin" | "report" => {
                self.seen_progress = true;
                self.announced_tokens.remove(&token);
                if self.active_tokens.insert(token) {
                    self.note_loading_progress();
                }
            }
            "end" => {
                self.announced_tokens.remove(&token);
                if self.active_tokens.remove(&token) {
                    self.note_loading_progress();
                    if self.active_tokens.is_empty() {
                        self.settle();
                        if self.signal == ReadinessSignal::ProjectLoad {
                            self.loaded_once = true;
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// Processes a [`SERVER_STATUS_METHOD`] notification payload.
    pub fn on_server_status(&mut self, params: &Value) {
        let Some(quiescent) = params.get("quiescent").and_then(Value::as_bool) else {
            return;
        };
        self.seen_progress = true;
        let health = match params.get("health").and_then(Value::as_str) {
            Some("warning") => Some(ServerHealth::Warning),
            Some("error") => Some(ServerHealth::Error),
            _ => None,
        };
        self.health = health.map(|health| {
            let message = params["message"].as_str().unwrap_or_default();
            // The first lines say what went wrong, the others quote a command and its output.
            let lines: Vec<&str> = message
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .take(2)
                .collect();
            let message = if lines.is_empty() {
                "the language server reports a problem with the project".to_string()
            } else {
                lines.join(" ")
            };
            (health, message)
        });
        if self.quiescent.replace(quiescent) == Some(quiescent) {
            return;
        }
        self.generation += 1;
        if quiescent {
            self.loaded_once = true;
            self.settle();
        }
    }

    /// Looks for the end of the source file scan in a `window/logMessage` text. Returns true
    /// if the message was about it.
    pub fn on_log_message(&mut self, is_error: bool, message: &str) -> bool {
        if self.signal != ReadinessSignal::SourceScan {
            return false;
        }
        self.config_problem.on_log_message(is_error, message);
        if !reports_source_scan(message) {
            return false;
        }
        self.config_problem.is_settled = true;
        self.loaded_once = true;
        self.generation += 1;
        self.settle();
        true
    }

    /// Records a `textDocument/publishDiagnostics` notification.
    pub fn on_diagnostics_published(&mut self) {
        // `tsserver` only analyzes files once it has loaded their project.
        if self.signal == ReadinessSignal::ProjectLoad && !self.loaded_once {
            self.loaded_once = true;
            self.generation += 1;
        }
    }

    fn tracks_progress(&self) -> bool {
        self.signal != ReadinessSignal::SourceScan
    }

    fn note_loading_progress(&mut self) {
        // Next to an explicit status, progress only tells what the server is busy with.
        if self.quiescent.is_none() {
            self.generation += 1;
        }
    }

    fn settle(&mut self) {
        self.settle_count += 1;
        self.settled_at = Some(Instant::now());
    }
}

/// Recognizes `Found 12 source files`, `Found 1 source file` and `No source files found.`
fn reports_source_scan(message: &str) -> bool {
    let message = message.trim();
    if message.starts_with("No source files found") {
        return true;
    }
    message
        .strip_prefix("Found ")
        .and_then(|rest| rest.split_once(" source file"))
        .is_some_and(|(count, _)| count.parse::<u64>().is_ok())
}

/// Answer of a server together with whether it can be relied on.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadedAnswer {
    pub value: Value,
    /// The project was still loading, so `value` may lack anything.
    pub indexing: bool,
}

/// Returns true for errors that only mean that the server is busy changing its state.
fn is_transient(err: &FastLspError) -> bool {
    matches!(
        err,
        FastLspError::LspRpc { .. } | FastLspError::Timeout(_) | FastLspError::Protocol(_)
    )
}

impl LspClient {
    /// Waits until the project is loaded as far as `scope` needs it. Returns false when
    /// `deadline` passes first. Does not wait at all on a loaded server.
    pub async fn wait_until_loaded(&self, scope: QueryScope, deadline: Instant) -> Result<bool> {
        let mut activity = self.subscribe_activity();
        loop {
            activity.borrow_and_update();
            if !self.progress().is_loading(scope) {
                return Ok(true);
            }
            if !self.is_alive() {
                return Err(FastLspError::ServerExited(
                    "process ended while loading the project".to_string(),
                ));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(false);
            }
            let _ = timeout(remaining.min(RECHECK_INTERVAL), activity.changed()).await;
        }
    }

    /// Sends a request once the project is loaded, and again if loading went on while the
    /// server was answering, because the answer may then stem from any point in between.
    ///
    /// Waits at most `limit` for loading. After that, the server gets a short time to answer
    /// with what it has, and the result is marked as `indexing`.
    pub async fn answer_when_loaded<F>(
        &self,
        scope: QueryScope,
        limit: Duration,
        ask: impl Fn() -> F,
    ) -> Result<LoadedAnswer>
    where
        F: Future<Output = Result<Value>>,
    {
        let deadline = Instant::now() + limit;
        let mut attempt = 0;
        loop {
            attempt += 1;
            if !self.wait_until_loaded(scope, deadline).await? {
                let value = match timeout(PARTIAL_ANSWER_LIMIT, ask()).await {
                    Err(_) => Value::Null,
                    Ok(Err(err)) if is_transient(&err) => Value::Null,
                    Ok(answer) => answer?,
                };
                return Ok(LoadedAnswer {
                    value,
                    indexing: true,
                });
            }

            let generation = self.progress().generation();
            let answer = ask().await;
            let progress = self.progress();
            let undisturbed = progress.generation() == generation;
            let retry = !undisturbed && attempt < MAX_ATTEMPTS;
            match answer {
                Err(FastLspError::LspRpc { .. }) if retry => {}
                Err(err) => return Err(err),
                Ok(_) if retry => {}
                Ok(value) => {
                    return Ok(LoadedAnswer {
                        value,
                        indexing: !undisturbed || progress.is_loading(scope),
                    })
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tracker(preset: &str) -> ProgressTracker {
        let mut tracker = ProgressTracker::new(ReadinessSignal::for_preset(Some(preset)));
        assert_eq!(tracker.state(), ServerReadiness::Cold);
        tracker.on_initialized(false);
        tracker
    }

    fn loading(tracker: &ProgressTracker) -> [bool; 2] {
        [QueryScope::File, QueryScope::Project].map(|scope| tracker.is_loading(scope))
    }

    #[test]
    fn progress_tokens_are_followed_from_creation_to_end() {
        let mut tracker = tracker("gopls");
        assert_eq!(tracker.state(), ServerReadiness::Ready);
        assert_eq!(loading(&tracker), [false, false]);

        // The server may take a moment between announcing work and starting it.
        tracker.on_progress_created("tok1".to_string());
        assert_eq!(tracker.state(), ServerReadiness::Indexing);
        assert!(!tracker.seen_progress());
        tracker.on_progress("tok1".to_string(), "begin", "Loading");
        tracker.on_progress("tok2".to_string(), "begin", "Loading");
        tracker.on_progress("tok1".to_string(), "report", "");
        assert_eq!(loading(&tracker), [true, true]);

        // Only the end of the last active token counts as settling.
        tracker.on_progress("tok1".to_string(), "end", "");
        assert_eq!(tracker.state(), ServerReadiness::Indexing);
        assert_eq!(tracker.settle_count(), 0);
        tracker.on_progress("tok2".to_string(), "end", "");
        assert_eq!(tracker.state(), ServerReadiness::Ready);
        assert_eq!(tracker.settle_count(), 1);
        assert!(tracker.settled_at().is_some());
        tracker.on_progress("unknown".to_string(), "end", "");
        assert_eq!(tracker.settle_count(), 1);
    }

    #[test]
    fn announced_work_that_never_starts_is_forgotten() {
        let mut tracker = tracker("gopls");
        tracker.on_progress_created("lost".to_string());
        assert!(tracker.has_running_work());
        let created = tracker.announced_tokens.get_mut("lost").unwrap();
        *created -= ANNOUNCED_TOKEN_LIMIT;
        assert!(!tracker.has_running_work());
    }

    #[test]
    fn work_reported_before_initialization_ends_counts() {
        let mut tracker = ProgressTracker::new(ReadinessSignal::ProgressOnly);
        tracker.on_progress("early".to_string(), "begin", "Loading");
        assert_eq!(tracker.state(), ServerReadiness::Indexing);
        tracker.on_initialized(false);
        assert_eq!(tracker.state(), ServerReadiness::Indexing);
        tracker.on_progress("early".to_string(), "end", "");
        assert_eq!(tracker.state(), ServerReadiness::Ready);
    }

    #[test]
    fn server_status_decides_over_progress() {
        let status = |quiescent: bool| json!({ "health": "ok", "quiescent": quiescent });
        let mut tracker = tracker("rust-analyzer");
        // Nothing heard yet does not mean that there is nothing to load.
        assert_eq!(loading(&tracker), [true, true]);

        tracker.on_server_status(&status(false));
        // Phases follow each other with gaps that must not be taken for the end.
        for phase in ["Fetching", "Roots Scanned"] {
            tracker.on_progress(phase.to_string(), "begin", "Loading");
            tracker.on_progress(phase.to_string(), "end", "");
            assert_eq!(loading(&tracker), [true, true], "{phase}");
        }

        let generation = tracker.generation();
        tracker.on_server_status(&status(true));
        assert_ne!(tracker.generation(), generation);
        assert_eq!(loading(&tracker), [false, false]);
        assert_eq!(tracker.state(), ServerReadiness::Ready);

        // A compiler run is work in progress, but does not hold up other requests.
        let generation = tracker.generation();
        tracker.on_progress("flycheck".to_string(), "begin", "Loading");
        assert_eq!(loading(&tracker), [false, false]);
        assert_eq!(tracker.state(), ServerReadiness::Indexing);
        // Repeated and malformed reports change nothing.
        tracker.on_server_status(&status(true));
        tracker.on_server_status(&json!({ "health": "warning" }));
        assert_eq!(tracker.generation(), generation);

        // Changed manifests make the server load the project again.
        tracker.on_server_status(&status(false));
        assert_eq!(loading(&tracker), [true, true]);
    }

    #[test]
    fn source_scan_ends_with_its_log_message() {
        for preset in ["pyright", "basedpyright"] {
            let mut tracker = tracker(preset);
            assert_eq!(loading(&tracker), [false, true]);
            assert!(!tracker.on_log_message(false, "No include entries specified; assuming /repo"));
            assert!(!tracker.on_log_message(false, "Found that source file"));
            // Progress of a single request says nothing about loading.
            tracker.on_progress_created("references".to_string());
            tracker.on_progress("references".to_string(), "begin", "Loading");
            tracker.on_progress("references".to_string(), "end", "");
            assert_eq!(loading(&tracker), [false, true]);

            assert!(tracker.on_log_message(false, "Found 1246 source files"));
            assert_eq!(loading(&tracker), [false, false]);
            let generation = tracker.generation();
            tracker.on_progress("references".to_string(), "begin", "Loading");
            assert_eq!(tracker.generation(), generation);
            assert_eq!(tracker.state(), ServerReadiness::Ready);
        }
        assert!(reports_source_scan("Found 1 source file"));
        assert!(reports_source_scan("No source files found."));
        assert!(!tracker("gopls").on_log_message(false, "Found 3 source files"));
    }

    #[test]
    fn analysis_of_open_files_is_told_from_requests() {
        for preset in ["pyright", "basedpyright"] {
            let mut tracker = tracker(preset);
            assert!(tracker.on_log_message(false, "Found 3 source files"));
            let generation = tracker.generation();
            assert!(!tracker.is_analyzing());

            // Until it begins, any progress may be the one of the analysis.
            tracker.on_progress_created("references".to_string());
            assert!(tracker.is_analyzing());
            tracker.on_progress("references".to_string(), "begin", "Finding references");
            assert!(!tracker.is_analyzing());

            tracker.on_progress_created("analysis".to_string());
            assert!(tracker.is_analyzing());
            tracker.on_progress("analysis".to_string(), "begin", "");
            tracker.on_progress("analysis".to_string(), "report", "");
            tracker.on_progress("references".to_string(), "end", "");
            assert!(tracker.is_analyzing());
            tracker.on_progress("analysis".to_string(), "end", "");
            assert!(!tracker.is_analyzing());

            // Other requests do not depend on it.
            assert_eq!(tracker.generation(), generation);
            assert_eq!(tracker.settle_count(), 1);
            assert_eq!(tracker.state(), ServerReadiness::Ready);
        }

        let mut other = tracker("gopls");
        other.on_progress("load".to_string(), "begin", "");
        assert!(!other.is_analyzing());
    }

    #[test]
    fn project_load_is_awaited_until_progress_ends_or_diagnostics_arrive() {
        for preset in ["vtsls", "typescript-language-server"] {
            let mut by_progress = tracker(preset);
            assert_eq!(loading(&by_progress), [true, true]);
            by_progress.on_progress("load".to_string(), "begin", "Loading");
            assert_eq!(loading(&by_progress), [true, true]);
            by_progress.on_progress("load".to_string(), "end", "");
            assert_eq!(loading(&by_progress), [false, false]);
            // Opening a file of another project loads that one too.
            by_progress.on_progress_created("next".to_string());
            assert_eq!(loading(&by_progress), [true, true]);

            let mut by_push = tracker(preset);
            by_push.on_diagnostics_published();
            assert_eq!(loading(&by_push), [false, false]);
        }

        let mut native = ProgressTracker::new(ReadinessSignal::ProjectLoad);
        native.on_initialized(true);
        assert_eq!(loading(&native), [false, false]);
    }

    #[test]
    fn missing_signal_is_not_awaited_forever() {
        for preset in ["rust-analyzer", "pyright", "vtsls"] {
            let mut tracker = tracker(preset);
            assert!(tracker.is_loading(QueryScope::Project), "{preset}");
            let Some(long_ago) = Instant::now().checked_sub(MISSING_SIGNAL_LIMIT) else {
                return;
            };
            tracker.initialized_at = Some(long_ago);
            assert!(!tracker.is_loading(QueryScope::Project), "{preset}");
        }
    }
}
