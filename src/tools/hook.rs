use std::io::{self, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use tokio::time::timeout;

use crate::daemon::logger::{default_log_dir, FileLogger};
use crate::error::Result;
use crate::lsp::diagnostics::{DiagnosticSeverity, DiagnosticsSummary};
use crate::lsp::verdict::{CheckStatus, Verdict};
use crate::stats::{detect_client, record_for_client};
use crate::tools::check::{describe_errors_elsewhere, execute_check, failed_check, short_reason};
use crate::tools::{confine_to_current_workspace, format_path_display, ToolBackend};

/// Executes the post-edit hook `fastlsp hook --file <path>` and returns the status of the check.
///
/// Always prints a line starting with `[fastlsp]` that states whether the file was checked,
/// followed by its errors. A hook that says nothing cannot be told from one that did not work, so
/// it also says so if there is no answer within `max_wait`.
pub async fn execute_hook(file: &Path, max_wait: Duration) -> Result<CheckStatus> {
    let logger = FileLogger::new(default_log_dir());
    let backend = ToolBackend::cli();
    let started = Instant::now();
    let summary = match timeout(max_wait, execute_check(&backend, Some(file))).await {
        Ok(Ok(summary)) => summary,
        Err(_) => {
            let seconds = max_wait.as_secs();
            let mut summary = DiagnosticsSummary::default();
            summary.set_verdict(Verdict::partial(format!(
                "no answer within {seconds} s, run 'fastlsp check' on it later"
            )));
            summary
        }
        Ok(Err(err)) => {
            logger.warn(
                "hook",
                &format!("check failed for {}: {err}", file.display()),
            );
            failed_check(Some(file), &err)
        }
    };

    let canonical = confine_to_current_workspace(file)
        .map_or_else(|_| file.to_path_buf(), |(canonical, _)| canonical);
    let cwd = std::env::current_dir().ok();
    let report = format_hook_report(&summary, &canonical, cwd.as_deref());
    if summary.status != CheckStatus::Unavailable {
        record_for_client(
            "hook",
            Some(&canonical),
            started.elapsed(),
            report.len() as u64,
            &detect_client(None, "Unknown"),
        );
    }

    let mut stdout = io::stdout().lock();
    stdout.write_all(report.as_bytes())?;
    stdout.flush()?;
    Ok(summary.status)
}

/// Formats the status of the check of `file`, followed by the errors that were found.
pub fn format_hook_report(summary: &DiagnosticsSummary, file: &Path, cwd: Option<&Path>) -> String {
    let errors: Vec<_> = summary
        .diagnostics
        .iter()
        .filter(|d| d.severity == DiagnosticSeverity::Error)
        .collect();
    let display = format_path_display(file, cwd);
    let more = if summary.truncated_count > 0 && errors.len() == summary.diagnostics.len() {
        "at least "
    } else {
        ""
    };
    let found = match errors.len() {
        0 if summary.is_complete() => format!("no errors in {display}"),
        0 if summary.status == CheckStatus::Unavailable => format!("{display} was not checked"),
        0 => format!("no verdict on {display}"),
        1 => format!("{more}1 error in {display}"),
        count => format!("{more}{count} errors in {display}"),
    };
    let mut out = format!("[fastlsp] {}: {found}", summary.status.label());
    // Everything but `unavailable` covers the file, and nothing covers more than that.
    if summary.status != CheckStatus::Unavailable {
        let scope = summary.scope.as_ref();
        match scope.and_then(|scope| scope.package.as_ref()) {
            Some(package) => out.push_str(&format!(
                " (only this file, compiled with package {package})"
            )),
            None => out.push_str(" (only this file)"),
        }
    }
    if let Some(reason) = short_reason(summary) {
        out.push_str(": ");
        out.push_str(&reason);
    }
    out.push('\n');
    for err in errors {
        let line = err.range.start.line + 1;
        let col = err.range.start.character + 1;
        let msg = err.message.replace(['\r', '\n'], " ");
        out.push_str(&format!("  L{line}:{col} {msg}\n"));
    }
    if let Some(elsewhere) = describe_errors_elsewhere(summary, cwd) {
        out.push_str(&format!("  {elsewhere}\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp::diagnostics::DiagnosticItem;
    use crate::lsp::encoding::{Position, Range};
    use crate::lsp::verdict::{CheckScope, ScopeKind, Verdict};

    fn item(severity: DiagnosticSeverity, message: &str) -> DiagnosticItem {
        let position = |character| Position { line: 9, character };
        DiagnosticItem {
            uri: "file:///repo/src/lib.rs".to_string(),
            range: Range {
                start: position(4),
                end: position(12),
            },
            severity,
            code: Some("E0308".to_string()),
            source: Some("rustc".to_string()),
            message: message.to_string(),
        }
    }

    fn report(verdict: Verdict, diagnostics: Vec<DiagnosticItem>) -> String {
        let mut summary = DiagnosticsSummary {
            total_count: diagnostics.len(),
            diagnostics,
            ..DiagnosticsSummary::default()
        };
        summary.set_verdict(verdict);
        format_hook_report(
            &summary,
            Path::new("/repo/src/lib.rs"),
            Some(Path::new("/repo")),
        )
    }

    #[test]
    fn every_status_is_stated_and_only_complete_says_no_errors() {
        assert_eq!(
            report(
                Verdict::complete(),
                vec![item(DiagnosticSeverity::Warning, "unused variable")]
            ),
            "[fastlsp] complete: no errors in src/lib.rs (only this file)\n"
        );
        assert_eq!(
            report(Verdict::partial("still loading"), Vec::new()),
            "[fastlsp] partial: no verdict on src/lib.rs (only this file): still loading\n"
        );
        assert_eq!(
            report(Verdict::stale("old report"), Vec::new()),
            "[fastlsp] stale: no verdict on src/lib.rs (only this file): old report\n"
        );
        assert_eq!(
            report(Verdict::unavailable("no server"), Vec::new()),
            "[fastlsp] unavailable: src/lib.rs was not checked: no server\n"
        );
    }

    #[test]
    fn compiled_package_is_part_of_the_scope() {
        let mut summary = DiagnosticsSummary {
            scope: Some(CheckScope {
                kind: ScopeKind::File,
                path: "/repo/src/lib.rs".to_string(),
                files_checked: 1,
                files_total: 1,
                package: Some("shop".to_string()),
            }),
            ..DiagnosticsSummary::default()
        };
        summary.set_verdict(Verdict::complete());
        assert_eq!(
            format_hook_report(&summary, Path::new("a.rs"), None),
            "[fastlsp] complete: no errors in a.rs (only this file, compiled with package shop)\n"
        );
    }

    #[test]
    fn errors_are_listed_whatever_the_status() {
        let errors = || vec![item(DiagnosticSeverity::Error, "mismatched\ntypes")];
        assert_eq!(
            report(Verdict::complete(), errors()),
            "[fastlsp] complete: 1 error in src/lib.rs (only this file)\n  L10:5 mismatched types\n"
        );
        assert_eq!(
            report(Verdict::partial("still running"), errors()),
            "[fastlsp] partial: 1 error in src/lib.rs (only this file): still running\n  L10:5 mismatched types\n"
        );
    }

    #[test]
    fn errors_in_other_files_are_mentioned() {
        let mut summary = DiagnosticsSummary {
            errors_elsewhere: 1,
            first_error_elsewhere: Some(item(DiagnosticSeverity::Error, "wrong argument")),
            ..DiagnosticsSummary::default()
        };
        summary.set_verdict(Verdict::partial("callers are broken"));
        let text = format_hook_report(&summary, Path::new("/repo/src/a.rs"), None);
        assert!(
            text.contains("1 error in other files, first [error]"),
            "{text}"
        );
        assert!(text.contains("wrong argument"), "{text}");
    }
}
