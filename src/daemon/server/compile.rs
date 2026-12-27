//! Answers `check` for Rust with runs of Cargo that belong to the daemon instead of a language
//! server, and shares each of them between the requests that can use it.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tokio::sync::Mutex as AsyncMutex;
use tokio::time::timeout_at;
use toml_edit::{DocumentMut, Item};

use super::handlers::{summarize, MAX_CHECK_ATTEMPTS};
use super::session::{run_blocking, ClientContext, SessionKey};
use super::{lock, DaemonState};
use crate::daemon::cargo::{run_check, CargoReport, CargoRun};
use crate::daemon::files::{read_source_text, read_text_within};
use crate::daemon::registry::{load_repo_config, load_user_config, tool_command};
use crate::daemon::root::{
    confine_path_to_workspace, enclosing_checkout, language_root, resolve_workspace_root, Language,
    WorkspaceKey,
};
use crate::daemon::sync::ContentId;
use crate::error::{DaemonError, FastLspError, Result};
use crate::lsp::diagnostics::{DiagnosticsSummary, QueryTarget};
use crate::lsp::uri::path_to_uri;
use crate::lsp::verdict::Verdict;

/// The latest report on a package or workspace. Locked while Cargo runs, so that others wait for
/// the result instead of making Cargo queue up runs of its own.
type Slot = Arc<AsyncMutex<Option<Arc<CargoReport>>>>;

/// Reports by project, toolchain and whether they are about the whole workspace. They are only
/// kept as long as somebody waits, since a new run costs little if nothing has changed.
pub(super) type CargoReports = Mutex<HashMap<(SessionKey, bool), Slot>>;

/// What is asked about a file or directory of a Cargo project.
pub(super) struct CompilerQuery {
    pub(super) workspace_root: PathBuf,
    pub(super) project: WorkspaceKey,
    /// Confined to the workspace.
    pub(super) file: PathBuf,
    /// The directory in question, or `None` if it is only about `file`.
    pub(super) directory: Option<PathBuf>,
    pub(super) whole_workspace: bool,
    /// All files that the result has to cover. `None` if the client does not name them.
    pub(super) files: Option<Vec<PathBuf>>,
}

impl CompilerQuery {
    /// Rejects files outside of the workspace, and reports mistakes in the `fastlsp.toml` of
    /// every project that the query is about. They say nothing about Cargo, but the other tools
    /// do the same.
    fn verify(&self) -> Result<()> {
        let global = load_user_config()?;
        let dirs: BTreeSet<&Path> = self
            .files
            .iter()
            .flatten()
            .filter_map(|file| file.parent())
            .chain(self.directory.as_deref())
            .collect();
        let mut roots = BTreeSet::from([self.project.manifest_root.clone()]);
        for dir in dirs {
            match confine_path_to_workspace(dir, &self.workspace_root) {
                Ok(dir) => roots.insert(language_root(&dir, Language::Rust)),
                // Deleted in the meantime, so that its files are not covered.
                Err(FastLspError::FileNotFound(_)) => continue,
                Err(err) => return Err(err),
            };
        }
        for root in roots {
            load_repo_config(&root, &global)?;
        }
        Ok(())
    }
}

impl DaemonState {
    /// Checks a file with its package, or a directory with the whole workspace.
    pub(super) async fn check_compiled(
        self: &Arc<Self>,
        query: CompilerQuery,
        client: &ClientContext,
    ) -> Result<DiagnosticsSummary> {
        let deadline = Instant::now() + self.config.wait_limits.cold_start(Language::Rust);
        // Not left to the run, which may be that of another request.
        let query = Arc::new(query);
        let verified = Arc::clone(&query);
        run_blocking(move || verified.verify()).await?;
        let package = if query.whole_workspace {
            None
        } else {
            let root = query.project.manifest_root.clone();
            run_blocking(move || Ok(package_name(&root))).await?
        };
        let uri = path_to_uri(&query.file)?;
        let target = match &query.directory {
            Some(directory) => QueryTarget::Directory(directory),
            None if query.whole_workspace => QueryTarget::Workspace,
            None => QueryTarget::File(&uri),
        };
        let mut known_changes = HashMap::new();
        let mut attempt = 0;
        loop {
            attempt += 1;
            let before = content_of(&query.file).await?;
            let report = self.report_since(&query, client, Instant::now(), deadline);
            let Some(report) = report.await? else {
                let mut summary = DiagnosticsSummary::default();
                summary.set_verdict(Verdict::partial(
                    "the compiler is still running, retry in a moment",
                ));
                summary.package = package;
                return Ok(summary);
            };

            let mut summary = summarize(&report.store, true, target, report.verdict.clone());
            if summary.is_complete() {
                match query.files.clone() {
                    Some(files) => {
                        let report = Arc::clone(&report);
                        let uncovered = run_blocking(move || Ok(report.uncovered(&files))).await?;
                        if let Some((files, reason)) = uncovered {
                            summary.set_verdict(Verdict::partial(reason));
                            summary.uncovered = query.whole_workspace.then_some(files);
                        }
                    }
                    None => summary.set_verdict(Verdict::partial(
                        "this version of the client does not tell which files it is about",
                    )),
                }
            }
            if summary.is_complete() {
                let reread = {
                    let (report, mut known) = (Arc::clone(&report), known_changes);
                    run_blocking(move || Ok((report.is_outdated(&mut known), known)))
                };
                let is_outdated;
                (is_outdated, known_changes) = reread.await?;
                // Compares the text as well, which tells more than the time.
                let is_edited = content_of(&query.file).await.ok() != Some(before);
                if is_outdated || is_edited {
                    if attempt < MAX_CHECK_ATTEMPTS && Instant::now() < deadline {
                        continue;
                    }
                    summary.set_verdict(Verdict::stale("files kept changing during the check"));
                }
            }
            summary.package = package;
            return Ok(summary);
        }
    }

    /// Returns a report on the files as they were at `needed_since` or later, or `None` if there
    /// is none before `deadline`. The run then goes on, so that a later request finds more of the
    /// work done.
    async fn report_since(
        self: &Arc<Self>,
        query: &CompilerQuery,
        client: &ClientContext,
        needed_since: Instant,
        deadline: Instant,
    ) -> Result<Option<Arc<CargoReport>>> {
        let key = self.session_key(query.project.clone(), client).await?;
        let slot = {
            let mut reports = lock(&self.cargo_reports);
            reports.retain(|_, slot| Arc::strong_count(slot) > 1);
            Arc::clone(reports.entry((key, query.whole_workspace)).or_default())
        };
        let Ok(mut slot) = timeout_at(deadline.into(), slot.lock_owned()).await else {
            return Ok(None);
        };
        if let Some(report) = slot.as_ref().filter(|r| r.started_at >= needed_since) {
            return Ok(Some(Arc::clone(report)));
        }

        let mut shutdown = self.shutdown_tx.subscribe();
        if *shutdown.borrow() || lock(&self.pool).closed {
            return Err(DaemonError::ShuttingDown.into());
        }
        let (root, whole_workspace) = (query.project.manifest_root.clone(), query.whole_workspace);
        let client = client.clone();
        let (run, diagnostics_root) =
            run_blocking(move || prepare_run(root, whole_workspace, &client)).await?;
        let logger = self.logger.clone();
        // Goes on without the request, whose client may give up.
        let run = tokio::spawn(async move {
            let report = tokio::select! {
                report = run_check(&run, diagnostics_root, &logger) => Arc::new(report?),
                _ = shutdown.wait_for(|stop| *stop) => {
                    return Err(DaemonError::ShuttingDown.into())
                }
            };
            *slot = Some(Arc::clone(&report));
            Result::Ok(report)
        });
        match timeout_at(deadline.into(), run).await {
            Ok(report) => report.map_err(DaemonError::BackgroundTask)?.map(Some),
            Err(_) => Ok(None),
        }
    }
}

async fn content_of(file: &Path) -> Result<ContentId> {
    let file = file.to_path_buf();
    run_blocking(move || Ok(ContentId::of(&read_source_text(&file)?))).await
}

fn prepare_run(
    dir: PathBuf,
    whole_workspace: bool,
    client: &ClientContext,
) -> Result<(CargoRun, PathBuf)> {
    let global = load_user_config()?;
    let search = client.search_path();
    let cargo = tool_command("cargo", Language::Rust, &dir, &global, &search).ok_or_else(|| {
        FastLspError::ServerNotFound {
            language: Language::Rust.config_key().to_string(),
            tried: vec!["cargo".to_string()],
            install_hint: "https://rustup.rs".to_string(),
            ignored: None,
        }
    })?;
    let package = has_default_members(&dir)
        .then(|| package_name(&dir))
        .flatten();
    let diagnostics_root = resolve_workspace_root(&dir)?;
    let run = CargoRun {
        cargo,
        dir,
        whole_workspace,
        package,
    };
    Ok((run, diagnostics_root))
}

fn read_manifest(dir: &Path) -> Option<DocumentMut> {
    let root = enclosing_checkout(dir).unwrap_or(dir);
    let text = read_text_within(root, &dir.join("Cargo.toml")).ok()?;
    text.parse().ok()
}

fn package_name(dir: &Path) -> Option<String> {
    let manifest = read_manifest(dir)?;
    let name = manifest.get("package")?.get("name")?.as_str()?;
    Some(name.to_string())
}

/// Returns true if Cargo checks other packages than the one in `dir` when it is called there.
fn has_default_members(dir: &Path) -> bool {
    let manifest = read_manifest(dir);
    manifest
        .as_ref()
        .and_then(|manifest| manifest.get("workspace"))
        .and_then(Item::as_table_like)
        .is_some_and(|workspace| workspace.contains_key("default-members"))
}
