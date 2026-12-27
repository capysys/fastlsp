use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::json;
use tokio::time::{timeout_at, Instant};

use crate::daemon::root::Language;
use crate::error::{FastLspError, Result};
use crate::lsp::diagnostics::{DiagnosticItem, DiagnosticsSummary, MAX_DIAGNOSTICS_CAP};
use crate::lsp::verdict::{CheckScope, CheckStatus, ScopeKind, Verdict};
use crate::tools::sources::{collect_source_files, plan_check, CheckUnit, SkippedFiles};
use crate::tools::{
    confine_to_current_workspace, format_path_display, format_uri_display, ToolBackend,
};

/// Files checked at the same time in a directory.
const PARALLEL_CHECKS: usize = 8;

/// Time after which no further files of a directory are checked, so that the answer arrives
/// within the minute that MCP clients commonly allow for a call.
const DIRECTORY_LIMIT: Duration = Duration::from_secs(45);

/// Characters of a reason that are shown. Servers may quote the whole output of a command.
const MAX_REASON_CHARS: usize = 300;

/// Resolved target for a `check` invocation.
#[derive(Debug, Clone)]
pub struct CheckTarget {
    /// The requested file or directory.
    pub path: PathBuf,
    pub workspace_root: PathBuf,
    pub kind: ScopeKind,
    /// Requests that together cover the target. Never empty.
    pub units: Vec<CheckUnit>,
    /// Source files in the requested directory that cannot be checked.
    pub skipped: SkippedFiles,
    /// The directory is too large to look at all of its files.
    pub truncated: bool,
}

impl CheckTarget {
    /// Returns a file that belongs to the target.
    pub fn representative(&self) -> &Path {
        self.units.first().map_or(&self.path, CheckUnit::file)
    }

    fn scope(&self, files_checked: usize) -> CheckScope {
        CheckScope {
            kind: self.kind,
            path: self.path.display().to_string(),
            files_checked,
            files_total: self.skipped.total()
                + self
                    .units
                    .iter()
                    .map(|unit| unit.files.len())
                    .sum::<usize>(),
            package: None,
        }
    }
}

/// Resolves an optional file or directory path into the files to check, all of them
/// strictly confined within the current workspace root.
pub fn resolve_check_target(path: Option<&Path>) -> Result<CheckTarget> {
    let raw = match path {
        Some(p) => p.to_path_buf(),
        None => std::env::current_dir()?,
    };
    let (canonical, workspace_root) = confine_to_current_workspace(&raw)?;

    if canonical.is_file() {
        Language::from_path(&canonical)?;
        let unit = CheckUnit {
            files: vec![canonical.clone()],
            whole_project: false,
        };
        return Ok(CheckTarget {
            path: canonical,
            workspace_root,
            kind: ScopeKind::File,
            units: vec![unit],
            skipped: SkippedFiles::default(),
            truncated: false,
        });
    }

    if canonical.is_dir() {
        let found = collect_source_files(&canonical, &workspace_root);
        if found.files.is_empty() {
            let mut message = format!(
                "no supported source files found under {}",
                canonical.display()
            );
            if let Some(skipped) = found.skipped.describe() {
                message.push_str(&format!(" ({skipped})"));
            }
            return Err(FastLspError::LanguageUnsupported(message));
        }
        return Ok(CheckTarget {
            path: canonical,
            workspace_root,
            kind: ScopeKind::Directory,
            units: plan_check(&found.files),
            skipped: found.skipped,
            truncated: found.truncated,
        });
    }

    Err(FastLspError::Protocol(format!(
        "path is neither a file nor a directory: {}",
        raw.display()
    )))
}

/// Executes `check` against the warm daemon (or sandbox fallback) and returns
/// the capped, prioritized `DiagnosticsSummary` (max 20 entries).
pub async fn execute_check(
    backend: &ToolBackend,
    path: Option<&Path>,
) -> Result<DiagnosticsSummary> {
    execute_check_on(backend, &resolve_check_target(path)?).await
}

/// Executes `check` like [`execute_check`] on a target that is already resolved.
pub async fn execute_check_on(
    backend: &ToolBackend,
    target: &CheckTarget,
) -> Result<DiagnosticsSummary> {
    match (target.kind, target.units.as_slice()) {
        (ScopeKind::File, [unit]) => {
            let mut summary = check_unit(backend, target, unit).await?;
            let checked = usize::from(summary.status != CheckStatus::Unavailable);
            summary.scope = Some(CheckScope {
                package: summary.package.take(),
                ..target.scope(checked)
            });
            Ok(summary)
        }
        _ => check_directory(backend, target).await,
    }
}

async fn check_unit(
    backend: &ToolBackend,
    target: &CheckTarget,
    unit: &CheckUnit,
) -> Result<DiagnosticsSummary> {
    let mut params = json!({
        "file": unit.file().display().to_string(),
        "workspace_root": target.workspace_root.display().to_string(),
        "workspace_wide": unit.whole_project
    });
    if unit.whole_project {
        params["directory"] = json!(target.path.display().to_string());
        let files = unit.files.iter().map(|file| file.display().to_string());
        params["files"] = files.collect();
    }
    let resp = backend.request("lsp/check", params, true).await?;
    let mut summary: DiagnosticsSummary = serde_json::from_value(resp)?;
    enforce_check_cap(&mut summary);
    Ok(summary)
}

/// Checks all files of a directory and merges the results.
async fn check_directory(
    backend: &ToolBackend,
    target: &CheckTarget,
) -> Result<DiagnosticsSummary> {
    let deadline = Instant::now() + DIRECTORY_LIMIT;
    let next = std::sync::atomic::AtomicUsize::new(0);
    let merged = std::sync::Mutex::new(Merged::default());
    let work = |limit: usize| {
        let (next, merged) = (&next, &merged);
        async move {
            for _ in 0..limit {
                let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some(unit) = target.units.get(index) else {
                    return;
                };
                // On the heap, because eight of them do not fit on the stack of the main thread.
                let request = Box::pin(check_unit(backend, target, unit));
                let Ok(result) = timeout_at(deadline, request).await else {
                    return;
                };
                if let Ok(mut merged) = merged.lock() {
                    merged.add(unit, result);
                }
            }
        }
    };
    // The first request starts the daemon and the server, which the others would only wait for.
    work(1).await;
    // All of them run on this task, since requests spend their time waiting.
    let workers: [_; PARALLEL_CHECKS] = std::array::from_fn(|_| work(usize::MAX));
    let [a, b, c, d, e, f, g, h] = workers;
    tokio::join!(a, b, c, d, e, f, g, h);

    let merged = std::mem::take(
        &mut *merged
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    merged.finish(target)
}

/// Results of the requests answered so far.
#[derive(Default)]
struct Merged {
    summary: DiagnosticsSummary,
    answered: usize,
    files_complete: usize,
    /// The first request that failed, and how many files all of them were about.
    failed: Option<(FastLspError, usize)>,
    /// The first incomplete result, the worst status and how many files they are about.
    incomplete: Option<(PathBuf, String, CheckStatus, usize)>,
}

impl Merged {
    fn add(&mut self, unit: &CheckUnit, result: Result<DiagnosticsSummary>) {
        self.answered += 1;
        let files = unit.files.len();
        let part = match result {
            Ok(part) => part,
            Err(err) => {
                let failed = self.failed.get_or_insert((err, 0));
                failed.1 += files;
                return;
            }
        };
        if part.is_complete() {
            self.files_complete += files;
        } else {
            let reason = part.reason.unwrap_or_default();
            // Nothing is known about the whole unit unless the daemon tells which files it means.
            let (first, affected) = match part.uncovered {
                Some(uncovered) => (PathBuf::from(uncovered.first), uncovered.count.min(files)),
                None => (unit.file().to_path_buf(), files),
            };
            self.files_complete += files - affected;
            let incomplete = self
                .incomplete
                .get_or_insert((first, reason, part.status, 0));
            incomplete.2 = incomplete.2.max(part.status);
            incomplete.3 += affected;
        }
        self.summary.total_count += part.total_count;
        self.summary.diagnostics.extend(part.diagnostics);
        self.summary.errors_elsewhere += part.errors_elsewhere;
        if self.summary.first_error_elsewhere.is_none() {
            self.summary.first_error_elsewhere = part.first_error_elsewhere;
        }
    }

    fn finish(self, target: &CheckTarget) -> Result<DiagnosticsSummary> {
        let mut summary = self.summary;
        let nothing_checked = self.files_complete == 0 && self.incomplete.is_none();
        let mut verdict = match (self.failed, self.incomplete) {
            (Some((err, _)), _) if nothing_checked => return Err(err),
            (Some((err, files)), _) => Verdict::partial(format!(
                "{} could not be checked: {}",
                describe_files(files),
                err.user_message()
            )),
            (None, Some((file, reason, status, files))) => {
                let file = format_path_display(&file, Some(&target.path));
                let status = match status {
                    // Something else was checked.
                    CheckStatus::Unavailable if self.files_complete > 0 => CheckStatus::Partial,
                    status => status,
                };
                Verdict {
                    status,
                    reason: Some(format!(
                        "{} affected, first {file}: {reason}",
                        describe_files(files)
                    )),
                }
            }
            (None, None) if self.answered < target.units.len() => {
                Verdict::partial("the time limit for one call was reached, check subdirectories")
            }
            (None, None) if target.truncated => {
                Verdict::partial("the directory has too many files or cannot be read completely, check subdirectories")
            }
            (None, None) => Verdict::complete(),
        };
        if let Some(skipped) = target.skipped.describe() {
            verdict = match verdict.reason {
                Some(reason) => Verdict {
                    reason: Some(format!("{skipped}; {reason}")),
                    ..verdict
                },
                None => Verdict::partial(skipped),
            };
        }
        summary.diagnostics.sort_by(|a, b| {
            (a.severity, &a.uri, a.range, &a.message)
                .cmp(&(b.severity, &b.uri, b.range, &b.message))
        });
        summary.diagnostics.truncate(MAX_DIAGNOSTICS_CAP);
        summary.truncated_count = summary
            .total_count
            .saturating_sub(summary.diagnostics.len());
        summary.overflow_notice = (summary.truncated_count > 0)
            .then(|| format!("...and {} more", summary.truncated_count));
        summary.skipped_files = target.skipped.total();
        summary.scope = Some(target.scope(self.files_complete));
        summary.set_verdict(verdict);
        Ok(summary)
    }
}

/// Describes a check that failed, so that this is not mistaken for a result.
pub fn failed_check(path: Option<&Path>, err: &FastLspError) -> DiagnosticsSummary {
    let path = path.map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    // Looking at a rejected path could open just what it was rejected for.
    let is_rejected = matches!(err, FastLspError::SecurityPolicy(_));
    let kind = if !is_rejected && path.is_dir() {
        ScopeKind::Directory
    } else {
        ScopeKind::File
    };
    let mut summary = DiagnosticsSummary {
        scope: Some(CheckScope {
            kind,
            path: path.display().to_string(),
            files_checked: 0,
            files_total: usize::from(kind == ScopeKind::File),
            package: None,
        }),
        ..DiagnosticsSummary::default()
    };
    summary.set_verdict(Verdict::unavailable(err.user_message()));
    summary
}

fn describe_files(count: usize) -> String {
    let noun = if count == 1 { "file" } else { "files" };
    format!("{count} {noun}")
}

/// Enforces the hard top-20 cap defensively on any `DiagnosticsSummary`.
pub fn enforce_check_cap(summary: &mut DiagnosticsSummary) {
    if summary.diagnostics.len() > MAX_DIAGNOSTICS_CAP {
        let overflow = summary.diagnostics.len() - MAX_DIAGNOSTICS_CAP;
        summary.diagnostics.truncate(MAX_DIAGNOSTICS_CAP);
        summary.truncated_count = summary.truncated_count.saturating_add(overflow);
        summary.overflow_notice = Some(format!("...and {} more", summary.truncated_count));
    }
}

/// Formats `DiagnosticsSummary` into a compact, deterministic text report.
///
/// The last line states the status and the scope. Only a complete result without diagnostics
/// says that there are none.
pub fn format_check_text(summary: &DiagnosticsSummary, cwd: Option<&Path>) -> String {
    let mut lines = Vec::with_capacity(summary.diagnostics.len() + 4);
    if summary.diagnostics.is_empty() && summary.is_complete() {
        lines.push("No diagnostics.".to_string());
    }
    for diag in &summary.diagnostics {
        lines.push(format_diagnostic_line(diag, cwd));
    }
    if let Some(notice) = &summary.overflow_notice {
        lines.push(notice.clone());
    }
    if let Some(note) = describe_errors_elsewhere(summary, cwd) {
        lines.push(format!("[note: {note}]"));
    }
    lines.push(format_status_line(summary, cwd));
    lines.join("\n")
}

/// Formats the line that tells how far the result can be relied on.
fn format_status_line(summary: &DiagnosticsSummary, cwd: Option<&Path>) -> String {
    let mut line = format!("[status: {}", summary.status.label());
    if let Some(scope) = &summary.scope {
        line.push_str(" | scope: ");
        line.push_str(&describe_scope(scope, cwd));
    }
    if let Some(reason) = short_reason(summary) {
        line.push_str(" | ");
        line.push_str(&reason);
    }
    line.push(']');
    line
}

pub(crate) fn describe_scope(scope: &CheckScope, cwd: Option<&Path>) -> String {
    let path = format_path_display(Path::new(&scope.path), cwd);
    match scope.kind {
        ScopeKind::File => match &scope.package {
            Some(package) => format!("file {path} only, compiled with package {package}"),
            None => format!("file {path} only"),
        },
        ScopeKind::Directory => {
            let (checked, total) = (scope.files_checked, scope.files_total);
            format!("{checked} of {} in {path}", describe_files(total))
        }
    }
}

/// Returns why the result is not complete, on one line of limited length.
pub(crate) fn short_reason(summary: &DiagnosticsSummary) -> Option<String> {
    let reason = summary.reason.as_deref()?;
    let words: Vec<&str> = reason.split_whitespace().collect();
    let reason = words.join(" ");
    if reason.chars().count() <= MAX_REASON_CHARS {
        return Some(reason);
    }
    let short: String = reason.chars().take(MAX_REASON_CHARS).collect();
    Some(format!("{short}..."))
}

/// Points to compiler errors outside the scope, such as in callers of a changed function.
pub(crate) fn describe_errors_elsewhere(
    summary: &DiagnosticsSummary,
    cwd: Option<&Path>,
) -> Option<String> {
    let first = summary.first_error_elsewhere.as_ref()?;
    let count = summary.errors_elsewhere;
    let noun = if count == 1 { "error" } else { "errors" };
    Some(format!(
        "{count} {noun} in other files, first {}",
        format_diagnostic_line(first, cwd)
    ))
}

fn format_diagnostic_line(diag: &DiagnosticItem, cwd: Option<&Path>) -> String {
    let loc = format_uri_display(&diag.uri, cwd);
    let line = diag.range.start.line + 1;
    let col = diag.range.start.character + 1;
    let msg = diag.message.replace(['\r', '\n'], " ");
    match &diag.code {
        Some(code) if !code.is_empty() => {
            format!(
                "[{}] {loc}:{line}:{col} ({code}) {msg}",
                diag.severity.label()
            )
        }
        _ => format!("[{}] {loc}:{line}:{col} {msg}", diag.severity.label()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::DaemonError;
    use crate::lsp::diagnostics::{DiagnosticSeverity, UncoveredFiles};
    use crate::lsp::encoding::{Position, Range};

    fn error(uri: &str, line: u32, message: &str) -> DiagnosticItem {
        let position = |character| Position { line, character };
        DiagnosticItem {
            uri: uri.to_string(),
            range: Range {
                start: position(0),
                end: position(4),
            },
            severity: DiagnosticSeverity::Error,
            code: Some("E0308".to_string()),
            source: Some("rustc".to_string()),
            message: message.to_string(),
        }
    }

    fn result(verdict: Verdict, diagnostics: Vec<DiagnosticItem>) -> DiagnosticsSummary {
        let mut summary = DiagnosticsSummary {
            total_count: diagnostics.len(),
            diagnostics,
            ..DiagnosticsSummary::default()
        };
        summary.set_verdict(verdict);
        summary
    }

    fn unit(name: &str, files: usize) -> CheckUnit {
        CheckUnit {
            files: vec![PathBuf::from("/repo").join(name); files],
            whole_project: files > 1,
        }
    }

    fn directory(units: Vec<CheckUnit>) -> CheckTarget {
        CheckTarget {
            path: PathBuf::from("/repo"),
            workspace_root: PathBuf::from("/repo"),
            kind: ScopeKind::Directory,
            units,
            skipped: SkippedFiles::default(),
            truncated: false,
        }
    }

    fn merge(
        target: &CheckTarget,
        results: Vec<Result<DiagnosticsSummary>>,
    ) -> Result<DiagnosticsSummary> {
        let mut merged = Merged::default();
        for (unit, result) in target.units.iter().zip(results) {
            merged.add(unit, result);
        }
        merged.finish(target)
    }

    #[test]
    fn formats_capped_diagnostics_with_overflow_footer() {
        let items = (0..25)
            .map(|i| error("file:///repo/src/lib.rs", i, &format!("error {i}")))
            .collect();
        let mut summary = result(Verdict::complete(), items);
        enforce_check_cap(&mut summary);
        assert_eq!(summary.diagnostics.len(), MAX_DIAGNOSTICS_CAP);
        assert_eq!(summary.truncated_count, 5);
        assert_eq!(summary.overflow_notice.as_deref(), Some("...and 5 more"));

        let text = format_check_text(&summary, None);
        assert!(text.contains("[error]"));
        assert!(text.ends_with("...and 5 more\n[status: complete]"));
    }

    #[test]
    fn only_a_complete_result_says_that_there_are_no_diagnostics() {
        let text_for = |package: Option<&str>, verdict| {
            let mut summary = result(verdict, Vec::new());
            summary.scope = Some(CheckScope {
                kind: ScopeKind::File,
                path: "/repo/a.ts".to_string(),
                files_checked: 1,
                files_total: 1,
                package: package.map(str::to_string),
            });
            format_check_text(&summary, Some(Path::new("/repo")))
        };
        let text = |verdict| text_for(None, verdict);
        assert_eq!(
            text_for(Some("shop"), Verdict::complete()),
            "No diagnostics.\n\
             [status: complete | scope: file a.ts only, compiled with package shop]"
        );
        assert_eq!(
            text(Verdict::complete()),
            "No diagnostics.\n[status: complete | scope: file a.ts only]"
        );
        assert_eq!(
            text(Verdict::partial("still\n  loading")),
            "[status: partial | scope: file a.ts only | still loading]"
        );
        assert_eq!(
            text(Verdict::stale("old")),
            "[status: stale | scope: file a.ts only | old]"
        );
        let long = text(Verdict::unavailable("x".repeat(5_000)));
        assert!(long.starts_with("[status: unavailable | ") && long.len() < 400);
        // A result without a status, as from a server of another version.
        let unknown = format_check_text(&DiagnosticsSummary::default(), None);
        assert_eq!(unknown, "[status: partial]");
    }

    #[test]
    fn errors_in_other_files_are_pointed_out() {
        let mut summary = result(Verdict::complete(), Vec::new());
        summary.errors_elsewhere = 2;
        summary.first_error_elsewhere = Some(error("file:///repo/b.rs", 4, "mismatched types"));
        let text = format_check_text(&summary, None);
        assert!(
            text.contains("[note: 2 errors in other files, first [error] "),
            "{text}"
        );
        assert!(
            text.contains("b.rs:5:1 (E0308) mismatched types]"),
            "{text}"
        );
    }

    #[test]
    fn directory_is_complete_only_if_every_file_is() {
        let clean = || Ok(result(Verdict::complete(), Vec::new()));
        let target = directory(vec![unit("a.py", 1), unit("b.py", 1), unit("c.rs", 4)]);

        let all = merge(&target, vec![clean(), clean(), clean()]).unwrap();
        assert!(all.is_complete());
        assert_eq!(
            format_check_text(&all, None),
            "No diagnostics.\n[status: complete | scope: 6 of 6 files in /repo]"
        );

        let broken = result(
            Verdict::complete(),
            vec![error("file:///repo/b.py", 1, "bad")],
        );
        let found = merge(&target, vec![clean(), Ok(broken), clean()]).unwrap();
        assert!(found.is_complete());
        assert_eq!((found.total_count, found.diagnostics.len()), (1, 1));

        let loading = || Ok(result(Verdict::partial("loading"), Vec::new()));
        let partial = merge(&target, vec![clean(), loading(), clean()]).unwrap();
        assert_eq!(partial.status, CheckStatus::Partial);
        assert_eq!(partial.scope.as_ref().unwrap().files_checked, 5);
        assert_eq!(
            partial.reason.as_deref(),
            Some("1 file affected, first b.py: loading")
        );

        // Only some files of a compiler run are missing.
        let mut unlinked = result(Verdict::partial("no crate"), Vec::new());
        unlinked.uncovered = Some(UncoveredFiles {
            count: 1,
            first: "/repo/old.rs".to_string(),
        });
        let unlinked = merge(&target, vec![clean(), clean(), Ok(unlinked)]).unwrap();
        assert_eq!(unlinked.scope.as_ref().unwrap().files_checked, 5);
        assert_eq!(
            unlinked.reason.as_deref(),
            Some("1 file affected, first old.rs: no crate")
        );
        assert_eq!(unlinked.uncovered, None);

        let stale = Ok(result(Verdict::stale("old"), Vec::new()));
        let stale = merge(&target, vec![loading(), stale, clean()]).unwrap();
        assert_eq!(stale.status, CheckStatus::Stale);

        // The time was up before the last file.
        let late = merge(&target, vec![clean(), clean()]).unwrap();
        assert_eq!(late.status, CheckStatus::Partial);
        assert_eq!(late.scope.as_ref().unwrap().files_checked, 2);
    }

    #[test]
    fn failed_requests_never_make_a_directory_complete() {
        let clean = || Ok(result(Verdict::complete(), Vec::new()));
        let failure = || Err(FastLspError::Protocol("no server".to_string()));
        let target = directory(vec![unit("a.py", 1), unit("b.go", 1)]);

        let some = merge(&target, vec![clean(), failure()]).unwrap();
        assert_eq!(some.status, CheckStatus::Partial);
        assert!(some.reason.unwrap().contains("1 file could not be checked"));
        assert!(merge(&target, vec![failure(), failure()]).is_err());

        let unusable = || Ok(result(Verdict::unavailable("broken"), Vec::new()));
        let none = merge(&target, vec![unusable(), unusable()]).unwrap();
        assert_eq!(none.status, CheckStatus::Unavailable);
        let half = merge(&target, vec![unusable(), clean()]).unwrap();
        assert_eq!(half.status, CheckStatus::Partial);
    }

    #[test]
    fn files_left_out_make_a_directory_partial() {
        let clean = || Ok(result(Verdict::complete(), Vec::new()));
        let mut target = directory(vec![unit("a.py", 1)]);
        target.skipped.not_text = 2;
        let skipped = merge(&target, vec![clean()]).unwrap();
        assert_eq!(
            format_check_text(&skipped, None),
            "[status: partial | scope: 1 of 3 files in /repo | skipped 2 non-UTF-8/binary files]"
        );
        target.skipped.not_text = 0;
        target.truncated = true;
        let truncated = merge(&target, vec![clean()]).unwrap();
        assert_eq!(truncated.status, CheckStatus::Partial);
    }

    #[test]
    fn failure_is_reported_as_unavailable() {
        let err = FastLspError::Protocol("boom".to_string());
        let summary = failed_check(Some(Path::new("gone.rs")), &err);
        assert_eq!(summary.status, CheckStatus::Unavailable);
        assert!(summary.indexing);
        assert_eq!(
            format_check_text(&summary, None),
            "[status: unavailable | scope: file gone.rs only | protocol error: boom]"
        );
    }

    #[test]
    fn long_socket_path_does_not_cut_off_the_way_to_change_it() {
        let socket = Path::new("/run").join("d".repeat(MAX_REASON_CHARS));
        let err = FastLspError::Daemon(DaemonError::SocketPathTooLong(socket));
        let text = format_check_text(&failed_check(Some(Path::new("a.rs")), &err), None);
        assert!(text.contains("too long"), "{text}");
        assert!(
            text.contains("set XDG_RUNTIME_DIR to a shorter directory"),
            "{text}"
        );
    }
}
