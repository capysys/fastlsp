//! Decides how long `check` waits for a language server to report on a document.

use std::time::{Duration, Instant};

use tokio::time::timeout;

use crate::daemon::root::Language;
use crate::error::{FastLspError, Result};
use crate::lsp::client::LspClient;
use crate::lsp::compiler::CompilerResults;
use crate::lsp::readiness::{QueryScope, ReadinessSignal};
use crate::lsp::verdict::{CheckStatus, Verdict};

/// Extra time for a push that trails a pull response or the end of background work.
const TRAILING_PUSH_GRACE: Duration = Duration::from_millis(250);

/// Limit on pulls repeated for refresh requests, in case a server answers every pull with one.
const MAX_REFRESH_PULLS: usize = 5;

/// Code of the diagnostic of `rust-analyzer` for a file outside every module tree.
const UNLINKED_FILE: &str = "unlinked-file";

/// Limit for the first sign of life from a server that has not said anything about loading.
const SILENT_SERVER_LIMIT: Duration = Duration::from_secs(5);

/// Configured upper bounds on how long requests wait for a language server.
#[derive(Debug, Clone, Copy)]
pub struct WaitLimits {
    /// Limit for a warm server to report on an edited document.
    pub push: Duration,
    /// Limit for a server to load the project, or `None` for the default of each language.
    pub cold_start: Option<Duration>,
}

impl Default for WaitLimits {
    fn default() -> Self {
        Self {
            push: Duration::from_secs(2),
            cold_start: None,
        }
    }
}

impl WaitLimits {
    /// Returns how long requests may wait for a server of `language` to load a project.
    ///
    /// The defaults leave room for an answer within the minute that MCP clients commonly
    /// allow for a call.
    pub fn cold_start(&self, language: Language) -> Duration {
        self.cold_start
            .unwrap_or(Duration::from_secs(match language {
                // Runs Cargo and build scripts before it can analyze anything.
                Language::Rust => 30,
                Language::Go => 20,
                Language::TypeScript | Language::JavaScript | Language::Python => 15,
            }))
    }

    pub fn for_diagnostics(&self, language: Language) -> DiagnosticsWait {
        DiagnosticsWait {
            push: self.push,
            cold_start: self.cold_start(language),
        }
    }
}

/// Upper bounds on how long `check` waits for diagnostics.
#[derive(Debug, Clone, Copy)]
pub struct DiagnosticsWait {
    /// Limit for a warm server to report on an edited document.
    pub push: Duration,
    /// Limit for a starting or indexing server to report on a document for the first time.
    pub cold_start: Duration,
}

/// The synced document version `check` needs diagnostics for.
#[derive(Debug, Clone, Copy)]
pub struct DiagnosticsTarget<'a> {
    pub uri: &'a str,
    pub version: i32,
    /// Diagnostics store revision read just before `version` was sent.
    pub push_baseline: u64,
    pub sent_at: Instant,
    /// When all known changes had been sent. A compiler run has to begin later to cover them.
    pub synced_at: Instant,
    /// Also wait for background work to finish, since it may cover any file.
    pub workspace_wide: bool,
}

/// The end of the wait for diagnostics. Read them before dropping this: until then, no other
/// request makes the compiler run again, which would withdraw them.
pub struct Settled<'a> {
    pub verdict: Verdict,
    compiler: Option<CompilerResults<'a>>,
}

impl Settled<'_> {
    /// Returns false if the server has loaded the project again and dropped the results of the
    /// compiler, or is about to.
    pub fn is_current(&self, client: &LspClient) -> bool {
        self.compiler.as_ref().is_none_or(|results| {
            let progress = client.progress();
            results.generation == Some(progress.generation())
                && !progress.is_loading(QueryScope::File)
        })
    }
}

/// Result of the latest request for diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PullOutcome {
    Unavailable,
    Empty,
    Items,
    /// The report covers everything the server knows, whether it is empty or not.
    Complete,
}

/// Everything the wait decision depends on at one point in time.
#[derive(Debug, Clone, Copy)]
struct Observation {
    pull: PullOutcome,
    /// A push covering the synced version has arrived.
    fresh_push: bool,
    /// The server has pushed for this document before.
    published: bool,
    /// Pushed diagnostics are stored that may predate the synced version.
    push_items: bool,
    /// The server has pushed for any document before.
    session_published: bool,
    /// Pushed diagnostics are the only source, and one that covers the synced version, or
    /// replaces an early one that only claims to, is certain to come.
    awaiting_push: bool,
    /// Every push may be followed by another one with more diagnostics.
    unfinished_pushes: bool,
    /// The project is still being loaded, so any diagnostics are preliminary.
    loading: bool,
    /// The server is busy, with loading or anything else.
    indexing: bool,
    seen_progress: bool,
    settled_at: Option<Instant>,
    sent_at: Instant,
    initialized_at: Instant,
    workspace_wide: bool,
}

impl Observation {
    /// Returns when to stop waiting, or `None` when the stored diagnostics are final.
    fn deadline(&self, started: Instant, wait: &DiagnosticsWait) -> Option<Instant> {
        if self.loading || self.awaiting_push {
            return Some(started + wait.cold_start);
        }
        if self.pull == PullOutcome::Complete {
            let unfinished = self.workspace_wide && self.indexing;
            return unfinished.then(|| started + wait.cold_start);
        }
        // A server that also pushes does so for what it leaves out of its answers to pulls.
        let answered = (self.fresh_push && !self.may_be_cleared())
            || (self.pull == PullOutcome::Items && !self.session_published);
        let starting = started < self.initialized_at + wait.cold_start;

        if self.indexing {
            return if self.workspace_wide {
                Some(started + wait.cold_start)
            } else if answered {
                None
            } else if self.published && !(self.fresh_push && starting) {
                Some(started + wait.push)
            } else {
                Some(started + wait.cold_start)
            };
        }
        if answered {
            return None;
        }

        let settled_after_sync = self.settled_at.filter(|at| *at > self.sent_at);
        if self.fresh_push {
            // Servers may announce the end of a compiler run just before its results.
            return settled_after_sync.map(|at| at + TRAILING_PUSH_GRACE);
        }
        let idle_since = settled_after_sync.unwrap_or(self.sent_at);
        let deadline = match self.pull {
            // Nothing heard from this server yet: it may be loading without saying so.
            PullOutcome::Unavailable if !self.session_published && !self.seen_progress => {
                let first_report = wait.cold_start.min(SILENT_SERVER_LIMIT);
                (self.sent_at + wait.push).max(self.initialized_at + first_report)
            }
            PullOutcome::Unavailable => idle_since + wait.push,
            // Pushed results from an earlier version should be replaced, unless the
            // server finished its work without changing them.
            _ if (self.push_items || self.session_published) && settled_after_sync.is_none() => {
                self.sent_at + wait.push
            }
            _ if self.session_published || self.seen_progress || starting => {
                idle_since + TRAILING_PUSH_GRACE
            }
            // A server that only answers pulls has nothing more to say.
            _ => return None,
        };
        Some(deadline.min(started + wait.cold_start + wait.push))
    }

    /// Returns true when the stored diagnostics may be incomplete because the server has not
    /// finished its work.
    fn is_incomplete(&self) -> bool {
        if self.loading || self.awaiting_push {
            return true;
        }
        if self.pull == PullOutcome::Complete {
            return self.workspace_wide && self.indexing;
        }
        self.indexing && (self.workspace_wide || !self.fresh_push || self.is_empty())
    }

    /// Returns how far the stored diagnostics can be relied on once waiting is over.
    fn verdict(&self) -> Verdict {
        let settled_after_sync = self.settled_at.is_some_and(|at| at > self.sent_at);
        let has_old_items = self.push_items && !self.fresh_push && !settled_after_sync;
        if self.pull != PullOutcome::Complete && has_old_items {
            return Verdict::stale("the language server has not replaced its earlier report yet");
        }
        let complete_pull = self.pull == PullOutcome::Complete;
        if self.is_incomplete() || (self.indexing && !complete_pull) {
            return Verdict::partial("the language server is still analyzing the project");
        }
        if complete_pull {
            return Verdict::complete();
        }
        if self.unfinished_pushes {
            return Verdict::partial(
                "the language server reports in parts without saying which one is the last",
            );
        }
        if self.fresh_push {
            return Verdict::complete();
        }
        let answered = self.pull != PullOutcome::Unavailable;
        if answered && (!self.session_published || settled_after_sync) {
            return Verdict::complete();
        }
        Verdict::partial("the language server has not reported on this version of the file")
    }

    fn is_empty(&self) -> bool {
        !self.push_items && self.pull != PullOutcome::Items
    }

    /// Returns true when the empty result may only be the server withdrawing its previous
    /// report at the start of a new compiler run, as `rust-analyzer` does.
    fn may_be_cleared(&self) -> bool {
        let worked_since_sync =
            self.indexing || self.settled_at.is_some_and(|at| at > self.sent_at);
        self.is_empty() && worked_since_sync
    }
}

impl LspClient {
    /// Refreshes pulled diagnostics and waits, within bounds, for pushed diagnostics that
    /// cover `target`. Wakes on server activity instead of polling.
    ///
    /// Only if the returned verdict is complete does an empty result mean that the document has
    /// no problems.
    pub async fn settle_diagnostics(
        &self,
        target: &DiagnosticsTarget<'_>,
        wait: &DiagnosticsWait,
    ) -> Result<Settled<'_>> {
        if self.language() == Language::Rust {
            return self.settle_compiled(target, wait).await;
        }
        let mut verdict = self.settle_analyzed(target, wait).await?;
        if verdict.is_complete() {
            if let Some(problem) = self.config_problem(target.uri).await? {
                verdict = Verdict::partial(format!(
                    "the project configuration is not applied as written: {problem}"
                ));
            } else if let Some(problem) = self.withheld_tools_problem().await? {
                verdict = Verdict::partial(problem);
            }
        }
        Ok(Settled {
            verdict,
            compiler: None,
        })
    }

    /// Waits for the compiler, whose errors the language server only passes on.
    async fn settle_compiled(
        &self,
        target: &DiagnosticsTarget<'_>,
        wait: &DiagnosticsWait,
    ) -> Result<Settled<'_>> {
        if !self.capabilities().runs_compiler {
            let mut verdict = self.settle_analyzed(target, wait).await?;
            if verdict.is_complete() {
                verdict = Verdict::partial(
                    "this language server does not tell whether the compiler has run",
                );
            }
            return Ok(Settled {
                verdict,
                compiler: None,
            });
        }

        let deadline = Instant::now() + wait.cold_start;
        let results = self.run_compiler(target.synced_at, deadline).await?;
        let verdict = results.verdict.clone();
        let settled = |verdict| Settled {
            verdict,
            compiler: Some(results),
        };
        // The own analysis of the server adds what the compiler leaves to it, such as code that
        // is not part of any crate.
        let mut refreshes;
        let mut pulls = 0;
        loop {
            refreshes = self.diagnostic_refreshes();
            self.refresh_pull(target.uri).await?;
            pulls += 1;
            if self.diagnostic_refreshes() == refreshes || pulls >= MAX_REFRESH_PULLS {
                break;
            }
        }

        let store = self.lock_diagnostics()?;
        if !target.workspace_wide && store.has_pulled_code(target.uri, UNLINKED_FILE) {
            return Ok(settled(Verdict::partial(
                "the file is not part of any crate, so the compiler does not see it",
            )));
        }
        let reported_before = store.has_push_items(target.uri)
            && !store.has_fresh_push(target.uri, target.push_baseline, target.version);
        Ok(settled(match verdict.reason {
            Some(reason) if verdict.status == CheckStatus::Partial && reported_before => {
                Verdict::stale(reason)
            }
            reason => Verdict {
                status: verdict.status,
                reason,
            },
        }))
    }

    /// Returns why the server analyzes the project under other rules than its command line
    /// counterpart, which refuses to work with a broken configuration.
    async fn config_problem(&self, uri: &str) -> Result<Option<String>> {
        if let Some(problem) = self.progress().config_problem() {
            return Ok(Some(problem.to_string()));
        }
        if !self.capabilities().tsserver_requests {
            return Ok(None);
        }
        match self.tsserver_project_problem(uri).await {
            Err(FastLspError::ServerExited(reason)) => Err(FastLspError::ServerExited(reason)),
            // Not every version answers this.
            Err(_) => Ok(None),
            Ok(problem) => Ok(problem),
        }
    }

    /// Waits for the report of a server that analyzes files on its own.
    async fn settle_analyzed(
        &self,
        target: &DiagnosticsTarget<'_>,
        wait: &DiagnosticsWait,
    ) -> Result<Verdict> {
        let still_loading = || Verdict::partial("the language server is still loading the project");
        let started = Instant::now();
        // Reports made before the project is loaded lack most errors and contain false ones.
        let deadline = started + wait.cold_start;
        if !self.wait_until_loaded(QueryScope::File, deadline).await? {
            return Ok(still_loading());
        }

        let mut activity = self.subscribe_activity();
        let mut settle_count = self.progress().settle_count();
        let mut refreshes = self.diagnostic_refreshes();
        let mut refresh_pulls = 0;
        let mut pull = self.refresh_pull(target.uri).await?;

        loop {
            activity.borrow_and_update();
            if !self.is_alive() {
                return Err(FastLspError::ServerExited(
                    "process ended while waiting for diagnostics".to_string(),
                ));
            }

            // The server changed its mind about everything it answered so far.
            let latest_refresh = self.diagnostic_refreshes();
            if latest_refresh != refreshes
                && refresh_pulls < MAX_REFRESH_PULLS
                && self.supports_pull_diagnostics()
            {
                refreshes = latest_refresh;
                refresh_pulls += 1;
                pull = self.refresh_pull(target.uri).await?;
                continue;
            }

            let progress = self.progress();
            let loading = progress.is_loading(QueryScope::File);
            let indexing = loading || progress.has_running_work();
            // A pull answered while indexing is outdated once indexing has finished.
            if !indexing
                && progress.settle_count() != settle_count
                && self.supports_pull_diagnostics()
            {
                settle_count = progress.settle_count();
                pull = self.refresh_pull(target.uri).await?;
                continue;
            }

            let analyzing = progress.is_analyzing();
            if progress.signal() == ReadinessSignal::SourceScan && !analyzing {
                let early_push = {
                    let store = self.lock_diagnostics()?;
                    let fresh =
                        store.has_fresh_push(target.uri, target.push_baseline, target.version);
                    (fresh && !store.is_push_final(target.uri))
                        .then(|| store.push_revision(target.uri))
                };
                if let Some(push_revision) = early_push {
                    // The server says whether it is done right after the push.
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if !self.wait_for_barrier(remaining).await? {
                        return Ok(still_loading());
                    }
                    if !self.progress().is_analyzing() {
                        self.lock_diagnostics()?
                            .mark_push_final(target.uri, push_revision);
                    }
                    continue;
                }
            }

            let observation = {
                let store = self.lock_diagnostics()?;
                let fresh_push =
                    store.has_fresh_push(target.uri, target.push_baseline, target.version);
                let published = store.has_push(target.uri);
                let will_push = match progress.signal() {
                    // Pyright reports on every version of an open document.
                    ReadinessSignal::SourceScan => true,
                    // TypeScript servers stay silent if a clean document stays clean.
                    ReadinessSignal::ProjectLoad => !published || self.supports_pull_diagnostics(),
                    ReadinessSignal::ServerStatus | ReadinessSignal::ProgressOnly => false,
                };
                Observation {
                    pull,
                    fresh_push,
                    awaiting_push: (analyzing || (will_push && !fresh_push))
                        && pull == PullOutcome::Unavailable,
                    unfinished_pushes: progress.signal() == ReadinessSignal::ProjectLoad,
                    loading,
                    published,
                    push_items: store.has_push_items(target.uri),
                    session_published: store.revision() > 0,
                    indexing,
                    seen_progress: progress.seen_progress(),
                    settled_at: progress.settled_at(),
                    sent_at: target.sent_at,
                    initialized_at: self.initialized_at(),
                    workspace_wide: target.workspace_wide,
                }
            };

            let remaining = observation
                .deadline(started, wait)
                .map(|at| at.saturating_duration_since(Instant::now()))
                .filter(|left| !left.is_zero());
            let Some(remaining) = remaining else {
                return Ok(observation.verdict());
            };
            let _ = timeout(remaining, activity.changed()).await;
        }
    }

    /// Pulls diagnostics when the server supports it. Failures other than the death of
    /// the server leave pushed diagnostics as the only source.
    async fn refresh_pull(&self, uri: &str) -> Result<PullOutcome> {
        if !self.supports_pull_diagnostics() {
            return Ok(PullOutcome::Unavailable);
        }
        let complete = self.capabilities().tsserver_requests;
        let pulled = if complete {
            self.pull_tsserver_diagnostics(uri).await
        } else {
            self.pull_diagnostics(uri).await
        };
        if matches!(pulled, Err(FastLspError::ServerExited(_))) {
            return pulled.map(|()| PullOutcome::Unavailable);
        }

        let mut store = self.lock_diagnostics()?;
        Ok(if pulled.is_err() {
            store.discard_pull(uri);
            PullOutcome::Unavailable
        } else if complete {
            PullOutcome::Complete
        } else if store.has_pull_items(uri) {
            PullOutcome::Items
        } else {
            PullOutcome::Empty
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WAIT: DiagnosticsWait = DiagnosticsWait {
        push: Duration::from_secs(2),
        cold_start: Duration::from_secs(5),
    };

    /// A document just synced to a long-running, idle server that has pushed before.
    fn warm(started: Instant, pull: PullOutcome) -> Observation {
        Observation {
            pull,
            fresh_push: false,
            published: true,
            push_items: false,
            session_published: true,
            awaiting_push: false,
            unfinished_pushes: false,
            loading: false,
            indexing: false,
            seen_progress: false,
            settled_at: None,
            sent_at: started,
            initialized_at: started - Duration::from_secs(60),
            workspace_wide: false,
        }
    }

    #[test]
    fn answered_documents_are_not_waited_for() {
        let now = Instant::now() + Duration::from_secs(120);
        let mut seen = warm(now, PullOutcome::Unavailable);
        assert_eq!(seen.deadline(now, &WAIT), Some(now + WAIT.push));
        seen.fresh_push = true;
        assert_eq!(seen.deadline(now, &WAIT), None);

        // What a server has found itself says nothing about what it is going to push.
        let hybrid = warm(now, PullOutcome::Items);
        assert_eq!(hybrid.deadline(now, &WAIT), Some(now + WAIT.push));
        assert_eq!(hybrid.verdict().status, CheckStatus::Partial);

        // A server that never pushes is trusted as soon as it answers a pull.
        let mut pull_only = warm(now, PullOutcome::Empty);
        pull_only.published = false;
        pull_only.session_published = false;
        assert_eq!(pull_only.deadline(now, &WAIT), None);
        assert!(pull_only.verdict().is_complete());
        pull_only.pull = PullOutcome::Items;
        assert_eq!(pull_only.deadline(now, &WAIT), None);
        assert!(pull_only.verdict().is_complete());
    }

    #[test]
    fn only_a_report_on_the_current_version_is_complete() {
        let now = Instant::now() + Duration::from_secs(120);
        let mut seen = warm(now, PullOutcome::Unavailable);
        // Silence of an idle server is no report.
        assert_eq!(seen.verdict().status, CheckStatus::Partial);
        seen.push_items = true;
        assert_eq!(seen.verdict().status, CheckStatus::Stale);
        seen.fresh_push = true;
        assert!(seen.verdict().is_complete());
        seen.unfinished_pushes = true;
        assert_eq!(seen.verdict().status, CheckStatus::Partial);
        seen.pull = PullOutcome::Complete;
        assert!(seen.verdict().is_complete());

        // The server withdrew nothing while working on the new version.
        let mut seen = warm(now, PullOutcome::Empty);
        assert_eq!(seen.verdict().status, CheckStatus::Partial);
        seen.settled_at = Some(now + Duration::from_millis(100));
        assert!(seen.verdict().is_complete());
        seen.indexing = true;
        seen.fresh_push = true;
        seen.push_items = true;
        assert_eq!(seen.verdict().status, CheckStatus::Partial);
    }

    #[test]
    fn repeated_checks_of_an_unchanged_document_do_not_wait_again() {
        let now = Instant::now() + Duration::from_secs(120);
        for pull in [PullOutcome::Unavailable, PullOutcome::Empty] {
            let mut seen = warm(now, pull);
            seen.published = false;
            seen.sent_at = now - Duration::from_secs(30);
            assert!(seen.deadline(now, &WAIT).is_none_or(|at| at <= now));
        }
    }

    #[test]
    fn outdated_push_is_awaited_until_the_server_settles() {
        let now = Instant::now() + Duration::from_secs(120);
        let mut seen = warm(now, PullOutcome::Empty);
        seen.push_items = true;
        assert_eq!(seen.deadline(now, &WAIT), Some(now + WAIT.push));

        let settled = now + Duration::from_millis(400);
        seen.settled_at = Some(settled);
        assert_eq!(
            seen.deadline(now, &WAIT),
            Some(settled + TRAILING_PUSH_GRACE)
        );
        // Work that finished before the document was sent says nothing about it.
        seen.settled_at = Some(now - Duration::from_secs(1));
        assert_eq!(seen.deadline(now, &WAIT), Some(now + WAIT.push));
    }

    #[test]
    fn indexing_extends_the_wait_and_marks_the_result_incomplete() {
        let now = Instant::now() + Duration::from_secs(120);
        let mut seen = warm(now, PullOutcome::Empty);
        seen.indexing = true;
        seen.published = false;
        assert_eq!(seen.deadline(now, &WAIT), Some(now + WAIT.cold_start));
        assert!(seen.is_incomplete());

        seen.published = true;
        assert_eq!(seen.deadline(now, &WAIT), Some(now + WAIT.push));
        assert!(seen.is_incomplete());

        seen.fresh_push = true;
        seen.push_items = true;
        assert_eq!(seen.deadline(now, &WAIT), None);
        assert!(!seen.is_incomplete());

        // One reported file does not make a workspace-wide result complete.
        seen.workspace_wide = true;
        assert_eq!(seen.deadline(now, &WAIT), Some(now + WAIT.cold_start));
        assert!(seen.is_incomplete());
    }

    #[test]
    fn empty_push_while_indexing_is_not_a_clean_result() {
        let now = Instant::now() + Duration::from_secs(120);
        for pull in [PullOutcome::Unavailable, PullOutcome::Empty] {
            let mut seen = warm(now, pull);
            seen.sent_at = now - Duration::from_secs(3);
            seen.fresh_push = true;
            seen.indexing = true;
            assert_eq!(seen.deadline(now, &WAIT), Some(now + WAIT.push));
            assert!(seen.is_incomplete());

            // A server that has just started gets the longer limit.
            seen.initialized_at = now - Duration::from_secs(3);
            assert_eq!(seen.deadline(now, &WAIT), Some(now + WAIT.cold_start));

            // The results may follow the end of the work that produced them.
            let settled = now + Duration::from_millis(400);
            seen.indexing = false;
            seen.settled_at = Some(settled);
            assert_eq!(
                seen.deadline(now, &WAIT),
                Some(settled + TRAILING_PUSH_GRACE)
            );
            assert!(!seen.is_incomplete());

            seen.push_items = true;
            assert_eq!(seen.deadline(now, &WAIT), None);

            // Work that finished before the document was sent cannot have cleared anything.
            seen.push_items = false;
            seen.settled_at = Some(seen.sent_at - Duration::from_secs(1));
            assert_eq!(seen.deadline(now, &WAIT), None);
        }

        // Diagnostics that were found are reported without waiting for the rest.
        let mut seen = warm(now, PullOutcome::Items);
        seen.fresh_push = true;
        seen.indexing = true;
        assert_eq!(seen.deadline(now, &WAIT), None);
        assert!(!seen.is_incomplete());
    }

    #[test]
    fn nothing_is_final_while_the_project_is_loading() {
        let now = Instant::now() + Duration::from_secs(120);
        for pull in [
            PullOutcome::Unavailable,
            PullOutcome::Empty,
            PullOutcome::Items,
            PullOutcome::Complete,
        ] {
            let mut seen = warm(now, pull);
            seen.loading = true;
            seen.indexing = true;
            seen.fresh_push = true;
            seen.push_items = true;
            assert_eq!(seen.deadline(now, &WAIT), Some(now + WAIT.cold_start));
            assert!(seen.is_incomplete());
        }
    }

    #[test]
    fn missing_report_of_a_server_that_always_pushes_is_not_a_clean_result() {
        let now = Instant::now() + Duration::from_secs(120);
        let mut seen = warm(now, PullOutcome::Unavailable);
        seen.awaiting_push = true;
        assert_eq!(seen.deadline(now, &WAIT), Some(now + WAIT.cold_start));
        assert!(seen.is_incomplete());

        seen.awaiting_push = false;
        seen.fresh_push = true;
        assert_eq!(seen.deadline(now, &WAIT), None);
        assert!(!seen.is_incomplete());
    }

    #[test]
    fn complete_report_is_final_at_once() {
        let now = Instant::now() + Duration::from_secs(120);
        let mut seen = warm(now, PullOutcome::Complete);
        // Outdated pushes and work on other files do not matter for a single file.
        seen.push_items = true;
        seen.indexing = true;
        assert_eq!(seen.deadline(now, &WAIT), None);
        assert!(!seen.is_incomplete());

        seen.workspace_wide = true;
        assert_eq!(seen.deadline(now, &WAIT), Some(now + WAIT.cold_start));
        assert!(seen.is_incomplete());
        seen.indexing = false;
        assert_eq!(seen.deadline(now, &WAIT), None);
        assert!(!seen.is_incomplete());
    }

    #[test]
    fn cold_start_limit_depends_on_the_language_unless_configured() {
        let mut limits = WaitLimits::default();
        assert!(limits.cold_start(Language::Rust) > limits.cold_start(Language::Python));
        limits.cold_start = Some(Duration::from_secs(1));
        for language in [Language::Rust, Language::Python] {
            assert_eq!(limits.cold_start(language), Duration::from_secs(1));
        }
    }

    #[test]
    fn silent_push_only_server_gets_the_cold_start_window_once() {
        let now = Instant::now() + Duration::from_secs(120);
        let mut seen = warm(now, PullOutcome::Unavailable);
        seen.published = false;
        seen.session_published = false;
        seen.initialized_at = now;
        assert_eq!(seen.deadline(now, &WAIT), Some(now + WAIT.cold_start));

        seen.initialized_at = now - Duration::from_secs(60);
        assert_eq!(seen.deadline(now, &WAIT), Some(now + WAIT.push));
    }
}
