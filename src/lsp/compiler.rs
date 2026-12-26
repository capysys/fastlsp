//! Runs the Rust compiler through `rust-analyzer` and tells whether it has covered an edit.
//!
//! `rust-analyzer` answers requests for diagnostics from its own analysis, which lacks most of
//! what the compiler finds, such as borrow errors. Those only arrive once a `cargo check` that
//! started after the edit has ended. The server starts one on request and announces its start
//! and its end, but it announces a cancelled run exactly like a finished one, and it drops
//! compiler errors that do not point into a file it knows.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::sync::{Mutex as AsyncMutex, MutexGuard as AsyncMutexGuard};
use tokio::time::timeout;

use crate::error::{FastLspError, Result};
use crate::lsp::client::{LspClient, BARRIER_REQUEST};
use crate::lsp::readiness::{QueryScope, ServerHealth};
use crate::lsp::verdict::Verdict;

/// Name in the `initialize` response of the server this module is about.
pub(crate) const RUST_ANALYZER: &str = "rust-analyzer";

/// Notification that starts a run for every workspace, after cancelling the current one.
const RUN_COMPILER: &str = "rust-analyzer/runFlycheck";

/// Request that loads the project again.
const RELOAD_PROJECT: &str = "rust-analyzer/reloadWorkspace";

/// Progress tokens of compiler runs, followed by the number of the workspace.
const RUN_TOKEN_PREFIX: &str = "rust-analyzer/flycheck/";

/// Makes `rust-analyzer` log the messages of the compiler, including those that it drops.
pub(crate) const LOG_ENV: (&str, &str) = ("RA_LOG", "error,rust_analyzer::flycheck=trace");

/// Time for a requested run to begin. It normally takes a tenth of a second.
const START_LIMIT: Duration = Duration::from_secs(8);

/// Runs started for other reasons are over once none has begun for this long.
const QUIET_PERIOD: Duration = Duration::from_millis(500);

/// Time for the log to catch up with the messages of the server. It normally is ahead of them.
const LOG_LIMIT: Duration = Duration::from_secs(5);

/// Begin of the server status when Cargo could not even start checking.
const START_FAILURE: &str = "cargo check failed";

/// Messages of the compiler that only sum up others.
const SUMMARIES: [&str; 4] = [
    "aborting due to",
    "For more information about",
    "Some errors have detailed explanations",
    "could not compile",
];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct RunCount {
    begun: u64,
    active: bool,
}

/// Compiler runs announced by `$/progress`, by token.
#[derive(Debug, Clone, Default)]
pub struct CompilerRuns {
    by_token: HashMap<String, RunCount>,
    changed_at: Option<Instant>,
}

impl CompilerRuns {
    /// Processes the progress of `token`, if it belongs to a compiler run.
    pub(crate) fn on_progress(&mut self, token: &str, kind: &str) {
        if !token.starts_with(RUN_TOKEN_PREFIX) {
            return;
        }
        match kind {
            "begin" => {
                let run = self.by_token.entry(token.to_string()).or_default();
                run.begun += 1;
                run.active = true;
            }
            "end" => {
                if let Some(run) = self.by_token.get_mut(token) {
                    run.active = false;
                }
            }
            _ => return,
        }
        self.changed_at = Some(Instant::now());
    }

    fn is_active(&self) -> bool {
        self.by_token.values().any(|run| run.active)
    }

    /// Returns true once every workspace has begun a run that `before` does not contain.
    fn have_begun_since(&self, before: &Self) -> bool {
        !self.by_token.is_empty()
            && self.by_token.iter().all(|(token, run)| {
                let earlier = before.by_token.get(token).map_or(0, |run| run.begun);
                run.begun > earlier
            })
    }

    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }

    /// Returns the number of each workspace, as the log spells it.
    fn workspaces(&self) -> impl Iterator<Item = &str> {
        self.by_token
            .keys()
            .filter_map(|token| token.strip_prefix(RUN_TOKEN_PREFIX))
    }
}

/// What the log says about compiler runs. It arrives independently of the messages of the server,
/// so it may lack the latest run, or its end. The server also logs the ids of barrier requests,
/// which tells how far the log got. Counting runs would tell only as long as the server announces
/// exactly the runs that it logs. One difference would shift all later results by a run.
#[derive(Debug, Default)]
pub(crate) struct CompilerLog {
    /// Id of the latest barrier request in the log.
    barrier: u64,
    /// By number of the workspace. They are checked at the same time.
    by_workspace: HashMap<String, LoggedMessages>,
}

#[derive(Debug, Default)]
struct LoggedMessages {
    /// Messages since the end of the latest finished run.
    unfinished: Vec<String>,
    /// Messages of the latest finished run.
    finished: Vec<String>,
    /// Id of the latest barrier request before the end of that run.
    finished_after: u64,
}

/// What the log tells about the run between two barrier requests.
#[derive(Debug, PartialEq, Eq)]
enum LoggedRun {
    /// The log has not reached the second one.
    Lagging,
    /// The run of a workspace was cancelled, which the server announces like a proper end.
    Unfinished,
    Finished(Vec<String>),
}

impl CompilerLog {
    pub(crate) fn on_line(&mut self, line: &str) {
        // Comes first, because the text of a message may contain anything.
        if let Some((_, rest)) = line.split_once("diagnostic received flycheck_id=") {
            let (workspace, message) = rest.split_once(' ').unwrap_or((rest, ""));
            // The rest of a message with several lines is on lines of its own.
            let message = message
                .rsplit_once(" package_id=")
                .map_or(message, |(message, _)| message)
                .trim();
            let sums_up = SUMMARIES.iter().any(|start| message.starts_with(start))
                || message.ends_with("warning emitted")
                || message.ends_with("warnings emitted");
            if !message.is_empty() && !sums_up {
                let logged = self.by_workspace.entry(workspace.to_string()).or_default();
                logged.unfinished.push(message.to_string());
            }
        } else if let Some((_, rest)) = line.split_once("flycheck finished flycheck_id=") {
            // Lines about cancelled runs do not name the workspace. Their messages count for the
            // next run, which can only make its result partial.
            let workspace = rest.split_whitespace().next().unwrap_or_default();
            let logged = self.by_workspace.entry(workspace.to_string()).or_default();
            logged.finished = std::mem::take(&mut logged.unfinished);
            logged.finished_after = self.barrier;
        } else if let Some(id) = barrier_id(line) {
            self.barrier = id;
        }
    }

    /// Returns what the compiler said about each workspace in `runs` after the barrier request
    /// `opening` and before `closing`.
    fn run_between(&self, opening: u64, closing: u64, runs: &CompilerRuns) -> LoggedRun {
        if self.barrier < closing {
            return LoggedRun::Lagging;
        }
        let mut messages = Vec::new();
        for workspace in runs.workspaces() {
            match self.by_workspace.get(workspace) {
                Some(logged) if logged.finished_after >= opening => {
                    messages.extend(logged.finished.iter().cloned());
                }
                _ => return LoggedRun::Unfinished,
            }
        }
        LoggedRun::Finished(messages)
    }
}

/// Returns the id in a line such as
/// `ERROR unknown request: Request { id: RequestId(I32(27)), method: "$/fastlsp/barrier", … }`.
fn barrier_id(line: &str) -> Option<u64> {
    let (before, _) = line.split_once(BARRIER_REQUEST)?;
    let (_, id) = before.rsplit_once("id: ")?;
    let (id, _) = id.split_once(',')?;
    // The name of the integer type contains digits as well.
    let mut numbers = id.rsplit(|c: char| !c.is_ascii_digit());
    numbers.find(|digits| !digits.is_empty())?.parse().ok()
}

/// What is known about the runs of a session. Locked while waiting for one, so that concurrent
/// requests share it instead of cancelling each other's.
#[derive(Debug, Default)]
pub(crate) struct CompilerState {
    /// The latest run that ended properly, unless another one was requested since.
    covered: Option<CoveredRun>,
    /// Value of the loading counter for which no other run can be pending.
    settled_generation: Option<u64>,
}

#[derive(Debug, Clone)]
struct CoveredRun {
    requested_at: Instant,
    /// Value of the loading counter. Loading the project again drops the results.
    generation: u64,
    verdict: Verdict,
}

pub(crate) type SharedCompilerState = AsyncMutex<CompilerState>;

/// The verdict of a compiler run, and its results for as long as this exists: the next run waits
/// for it and only then replaces them.
pub(crate) struct CompilerResults<'a> {
    pub(crate) verdict: Verdict,
    /// Value of the loading counter, if there are results.
    pub(crate) generation: Option<u64>,
    _state: Option<AsyncMutexGuard<'a, CompilerState>>,
}

impl CompilerResults<'_> {
    fn none(verdict: Verdict) -> Self {
        Self {
            verdict,
            generation: None,
            _state: None,
        }
    }
}

enum RunEnd {
    Ended,
    /// The project was loaded again, which drops runs without a word.
    Reloaded,
    NotStarted,
    StillRunning,
}

impl LspClient {
    /// Runs the compiler unless a run requested after `needed_since` has already ended, and
    /// waits for it. The result is complete if the compiler has seen the files as they were at
    /// `needed_since` or later, and everything it said has been stored.
    pub(crate) async fn run_compiler(
        &self,
        needed_since: Instant,
        deadline: Instant,
    ) -> Result<CompilerResults<'_>> {
        let left = deadline.saturating_duration_since(Instant::now());
        let Ok(mut state) = timeout(left, self.compiler_state().lock()).await else {
            return Ok(CompilerResults::none(still_running()));
        };
        let verdict = self
            .run_compiler_locked(&mut state, needed_since, deadline)
            .await?;
        Ok(CompilerResults {
            verdict,
            generation: state.covered.as_ref().map(|run| run.generation),
            _state: Some(state),
        })
    }

    async fn run_compiler_locked(
        &self,
        state: &mut CompilerState,
        needed_since: Instant,
        deadline: Instant,
    ) -> Result<Verdict> {
        let left = || deadline.saturating_duration_since(Instant::now());
        let loaded = self.progress().generation();
        if let Some(run) = &state.covered {
            if run.requested_at >= needed_since && run.generation == loaded {
                return Ok(run.verdict.clone());
            }
        }
        // From here on, the results of that run may be replaced at any time.
        state.covered = None;
        let still_loading = || Verdict::partial("rust-analyzer is still loading the project");
        // Loading may start only once the server has handled the latest changes.
        let Some(mut opening) = self.wait_for_numbered_barrier(left()).await? else {
            return Ok(still_loading());
        };
        let mut reloaded = false;
        loop {
            if !self.wait_until_loaded(QueryScope::File, deadline).await? {
                return Ok(still_loading());
            }
            let before = self.progress();
            if let Some((ServerHealth::Error, message)) = before.health() {
                if std::mem::replace(&mut reloaded, true) {
                    return Ok(Verdict::unavailable(message));
                }
                // The cause may be gone without the server knowing, such as a missing toolchain.
                let _ = self.request(RELOAD_PROJECT, Value::Null).await;
                if !self.wait_for_barrier(left()).await? {
                    return Ok(still_loading());
                }
                continue;
            }
            let generation = before.generation();
            // Left empty if this request is cancelled while its run goes on.
            let settled = state.settled_generation.take() == Some(generation);
            if !settled {
                self.forget_compiler_runs();
            }
            let known_runs = self.progress().compiler_runs().clone();

            let requested_at = Instant::now();
            self.notify(RUN_COMPILER, json!({ "textDocument": null }))
                .await?;
            match self.wait_for_run(&known_runs, generation, deadline).await? {
                RunEnd::Ended => {}
                RunEnd::Reloaded => continue,
                RunEnd::NotStarted => {
                    return Ok(self
                        .health_verdict()
                        .unwrap_or_else(|| Verdict::partial("the compiler did not start")))
                }
                RunEnd::StillRunning => return Ok(still_running()),
            }
            // The server sends the results of the run, and why it failed, after its end.
            let Some(closing) = self.wait_for_numbered_barrier(left()).await? else {
                return Ok(still_running());
            };
            let opening = std::mem::replace(&mut opening, closing);
            if !settled {
                // This may have been the end of an earlier run, cancelled by the request.
                if !self.wait_until_quiet(deadline).await? {
                    return Ok(still_running());
                }
                if self.progress().generation() == generation {
                    state.settled_generation = Some(generation);
                }
                continue;
            }
            if self.progress().generation() != generation {
                continue;
            }
            state.settled_generation = Some(generation);

            let verdict = match self.health_verdict() {
                Some(verdict) => verdict,
                None => self.log_verdict(opening, closing, deadline).await?,
            };
            state.covered = Some(CoveredRun {
                requested_at,
                generation,
                verdict: verdict.clone(),
            });
            return Ok(verdict);
        }
    }

    async fn wait_for_run(
        &self,
        before: &CompilerRuns,
        generation: u64,
        deadline: Instant,
    ) -> Result<RunEnd> {
        let start_deadline = deadline.min(Instant::now() + START_LIMIT);
        let mut activity = self.subscribe_activity();
        loop {
            activity.borrow_and_update();
            self.ensure_running()?;
            let progress = self.progress();
            if progress.generation() != generation {
                return Ok(RunEnd::Reloaded);
            }
            let runs = progress.compiler_runs();
            let begun = runs.have_begun_since(before);
            if begun && !runs.is_active() {
                return Ok(RunEnd::Ended);
            }
            let limit = if begun { deadline } else { start_deadline };
            let left = limit.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(if begun || runs.is_active() {
                    RunEnd::StillRunning
                } else {
                    RunEnd::NotStarted
                });
            }
            let _ = timeout(left, activity.changed()).await;
        }
    }

    /// Waits until no compiler run is active and none has begun for [`QUIET_PERIOD`].
    async fn wait_until_quiet(&self, deadline: Instant) -> Result<bool> {
        let mut activity = self.subscribe_activity();
        loop {
            activity.borrow_and_update();
            self.ensure_running()?;
            let progress = self.progress();
            let runs = progress.compiler_runs();
            let now = Instant::now();
            let quiet_at = runs.changed_at.map_or(now, |at| at + QUIET_PERIOD);
            if !runs.is_active() && now >= quiet_at {
                return Ok(true);
            }
            let limit = if runs.is_active() {
                deadline
            } else {
                deadline.min(quiet_at)
            };
            if now >= deadline {
                return Ok(false);
            }
            let left = limit.saturating_duration_since(now);
            let _ = timeout(left, activity.changed()).await;
        }
    }

    fn ensure_running(&self) -> Result<()> {
        if self.is_alive() {
            return Ok(());
        }
        Err(FastLspError::ServerExited(
            "process ended while the compiler was running".to_string(),
        ))
    }

    /// Explains why the server says that something is wrong with the project, if it does.
    pub(crate) fn health_verdict(&self) -> Option<Verdict> {
        let progress = self.progress();
        let (health, message) = progress.health()?;
        Some(
            if health == ServerHealth::Error || message.starts_with(START_FAILURE) {
                Verdict::unavailable(message)
            } else {
                Verdict::partial(message)
            },
        )
    }

    /// Returns whether everything the compiler said between two barrier requests became a
    /// diagnostic.
    async fn log_verdict(&self, opening: u64, closing: u64, deadline: Instant) -> Result<Verdict> {
        let deadline = deadline.min(Instant::now() + LOG_LIMIT);
        let mut activity = self.subscribe_activity();
        let messages = loop {
            activity.borrow_and_update();
            self.ensure_running()?;
            let progress = self.progress();
            let runs = progress.compiler_runs();
            match self.with_compiler_log(|log| log.run_between(opening, closing, runs)) {
                Some(LoggedRun::Finished(messages)) => break messages,
                Some(LoggedRun::Unfinished) => {
                    return Ok(Verdict::partial(
                        "the compiler was interrupted, retry in a moment",
                    ))
                }
                Some(LoggedRun::Lagging) | None => {}
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(Verdict::partial(
                    "the log of rust-analyzer does not tell whether the compiler reported errors \
                     without a location",
                ));
            }
            let _ = timeout(left, activity.changed()).await;
        };
        let store = self.lock_diagnostics()?;
        let unlocated = messages
            .into_iter()
            .find(|message| !store.has_pushed_message(message));
        Ok(match unlocated {
            Some(message) => Verdict::partial(format!(
                "the compiler reports a problem without a location in the project: {message}"
            )),
            None => Verdict::complete(),
        })
    }
}

fn still_running() -> Verdict {
    Verdict::partial("the compiler is still running, retry in a moment")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_known_workspace_has_to_begin_a_new_run() {
        let mut runs = CompilerRuns::default();
        let none = runs.clone();
        assert!(!runs.have_begun_since(&none));
        runs.on_progress("rustAnalyzer/Indexing", "begin");
        assert!(!runs.is_active() && !runs.have_begun_since(&none));

        runs.on_progress("rust-analyzer/flycheck/0", "begin");
        runs.on_progress("rust-analyzer/flycheck/1", "begin");
        assert!(runs.is_active() && runs.have_begun_since(&none));
        runs.on_progress("rust-analyzer/flycheck/0", "end");
        assert!(runs.is_active());
        runs.on_progress("rust-analyzer/flycheck/1", "end");
        assert!(!runs.is_active());

        let first = runs.clone();
        assert!(!runs.have_begun_since(&first));
        runs.on_progress("rust-analyzer/flycheck/0", "begin");
        assert!(!runs.have_begun_since(&first));
        runs.on_progress("rust-analyzer/flycheck/1", "begin");
        assert!(runs.have_begun_since(&first));
    }

    fn runs(events: &[(&str, &str)]) -> CompilerRuns {
        let mut runs = CompilerRuns::default();
        for (workspace, kind) in events {
            runs.on_progress(&format!("{RUN_TOKEN_PREFIX}{workspace}"), kind);
        }
        runs
    }

    fn logged(lines: &[&str]) -> CompilerLog {
        let mut log = CompilerLog::default();
        for line in lines {
            log.on_line(line);
        }
        log
    }

    const RESTART: &str = "DEBUG did restart flycheck origin=Cargo command=\"cargo\"";
    const CANCEL: &str = "DEBUG did cancel flycheck command=CommandHandle { program: \"cargo\" }";
    const ERROR: &str = "TRACE diagnostic received flycheck_id=0 `main` function not found";
    const FINISHED: &str = "DEBUG flycheck finished flycheck_id=0";

    fn barrier(id: u64) -> String {
        format!(
            "2026-12-26T09:31:29 ERROR unknown request: Request {{ id: RequestId(I32({id})), \
             method: \"{BARRIER_REQUEST}\", params: Null }}"
        )
    }

    fn not_found() -> LoggedRun {
        LoggedRun::Finished(vec!["`main` function not found".to_string()])
    }

    #[test]
    fn barrier_requests_are_found_in_the_log() {
        assert_eq!(barrier_id(&barrier(27)), Some(27));
        assert_eq!(barrier_id(&barrier(32)), Some(32));
        let plain = format!("unknown request: id: 5, method: {BARRIER_REQUEST}");
        assert_eq!(barrier_id(&plain), Some(5));
        assert_eq!(barrier_id(RESTART), None);
        assert_eq!(barrier_id(BARRIER_REQUEST), None);
    }

    #[test]
    fn log_that_lags_behind_the_server_is_not_a_result() {
        let run = runs(&[("0", "begin"), ("0", "end")]);
        let mut log = logged(&[&barrier(1), RESTART, FINISHED, &barrier(2)]);
        assert_eq!(log.run_between(1, 2, &run), LoggedRun::Finished(Vec::new()));
        // The log still ends with the previous run, which had nothing to say.
        for line in [RESTART, ERROR, FINISHED] {
            assert_eq!(log.run_between(2, 3, &run), LoggedRun::Lagging);
            log.on_line(line);
        }
        assert_eq!(log.run_between(2, 3, &run), LoggedRun::Lagging);
        log.on_line(&barrier(3));
        assert_eq!(log.run_between(2, 3, &run), not_found());
    }

    #[test]
    fn runs_that_were_never_announced_do_not_make_an_old_log_sufficient() {
        let run = runs(&[("0", "begin"), ("0", "end")]);
        // The first run was only logged.
        let mut log = logged(&[&barrier(1), RESTART, CANCEL, RESTART, FINISHED, &barrier(2)]);
        log.on_line(RESTART);
        assert_eq!(log.run_between(2, 3, &run), LoggedRun::Lagging);
        for line in [ERROR, FINISHED, &barrier(3)] {
            log.on_line(line);
        }
        assert_eq!(log.run_between(2, 3, &run), not_found());
    }

    #[test]
    fn cancelled_run_is_not_a_result() {
        let run = runs(&[("0", "begin"), ("0", "end")]);
        let mut log = logged(&[RESTART, FINISHED, &barrier(1), RESTART, CANCEL, &barrier(2)]);
        assert_eq!(log.run_between(1, 2, &run), LoggedRun::Unfinished);
        for line in [RESTART, FINISHED, &barrier(3)] {
            log.on_line(line);
        }
        assert_eq!(log.run_between(2, 3, &run), LoggedRun::Finished(Vec::new()));
    }

    #[test]
    fn workspaces_do_not_clear_the_messages_of_each_other() {
        let other_finished = "DEBUG flycheck finished flycheck_id=1";
        let both = runs(&[("0", "begin"), ("1", "begin"), ("0", "end"), ("1", "end")]);
        let mut log = logged(&[&barrier(1), RESTART, ERROR, RESTART, FINISHED, &barrier(2)]);
        assert_eq!(log.run_between(1, 2, &both), LoggedRun::Unfinished);
        log.on_line(other_finished);
        log.on_line(&barrier(3));
        assert_eq!(log.run_between(1, 3, &both), not_found());

        // A workspace that no longer exists has no say.
        let later = runs(&[("1", "begin"), ("1", "end")]);
        for line in [RESTART, other_finished, &barrier(4)] {
            log.on_line(line);
        }
        assert_eq!(
            log.run_between(3, 4, &later),
            LoggedRun::Finished(Vec::new())
        );
    }

    #[test]
    fn log_keeps_the_messages_of_the_latest_run() {
        let mut log = CompilerLog::default();
        log.on_line("DEBUG did restart flycheck origin=Cargo command=\"cargo\"");
        for message in [
            "old one",
            "`#[panic_handler]` function required, but not found",
        ] {
            log.on_line(&format!(
                "2026 TRACE diagnostic received flycheck_id=0 {message} package_id=\"x#0.1.0\""
            ));
        }
        log.on_line("DEBUG flycheck finished flycheck_id=0");
        assert_eq!(log.by_workspace["0"].finished.len(), 2);

        log.on_line("DEBUG did restart flycheck origin=Cargo command=\"cargo\"");
        for message in [
            "aborting due to 2 previous errors; 1 warning emitted",
            "1 warning emitted",
            "2 warnings emitted",
            "mismatched types",
            "first line of several",
        ] {
            log.on_line(&format!(
                "TRACE diagnostic received flycheck_id=0 {message}"
            ));
        }
        log.on_line("DEBUG flycheck finished flycheck_id=0");
        assert_eq!(
            log.by_workspace["0"].finished,
            ["mismatched types", "first line of several"]
        );
    }
}
