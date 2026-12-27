use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::daemon::root::{is_in_nested_worktree, is_path_within_root};
use crate::lsp::encoding::{Position, Range};
use crate::lsp::uri::uri_to_path;
use crate::lsp::verdict::{CheckScope, CheckStatus, Verdict};

/// Hard output cap to prevent diagnostic floods from bloating agent context.
pub const MAX_DIAGNOSTICS_CAP: usize = 20;

/// Maximum number of files outside the workspace whose diagnostics are kept. Servers report
/// on standard library and dependency sources too, which only explicit queries can return.
pub const MAX_EXTERNAL_FILES: usize = 64;

/// LSP diagnostic severity ordered from highest to lowest priority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiagnosticSeverity {
    Error = 1,
    Warning = 2,
    Information = 3,
    Hint = 4,
}

impl DiagnosticSeverity {
    /// Converts a raw LSP integer severity (`1..=4`) into `DiagnosticSeverity`.
    pub fn from_lsp_u64(value: u64) -> Self {
        match value {
            1 => Self::Error,
            2 => Self::Warning,
            3 => Self::Information,
            4 => Self::Hint,
            _ => Self::Warning,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
            Self::Information => "info",
            Self::Hint => "hint",
        }
    }
}

/// Normalized diagnostic entry stored in `DiagnosticsStore`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DiagnosticItem {
    pub uri: String,
    pub range: Range,
    pub severity: DiagnosticSeverity,
    pub code: Option<String>,
    pub source: Option<String>,
    pub message: String,
}

impl DiagnosticItem {
    /// Parses a single LSP `Diagnostic` JSON object associated with `uri`.
    pub fn from_lsp_value(uri: String, value: &Value) -> Option<Self> {
        let range = parse_lsp_range(value.get("range")?)?;
        let message = value.get("message")?.as_str()?.to_string();
        let severity = value
            .get("severity")
            .and_then(Value::as_u64)
            .map_or(DiagnosticSeverity::Error, DiagnosticSeverity::from_lsp_u64);
        let code = value.get("code").and_then(|c| match c {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        });
        let source = value
            .get("source")
            .and_then(Value::as_str)
            .map(ToString::to_string);

        Some(Self {
            uri,
            range,
            severity,
            code,
            source,
            message,
        })
    }
}

impl DiagnosticItem {
    /// Parses a diagnostic as reported by `tsserver`, whose lines and offsets start at one.
    pub fn from_tsserver_value(uri: String, value: &Value) -> Option<Self> {
        let position = |field: &str| {
            let location = value.get(field)?;
            Some(Position {
                line: (location["line"].as_u64()? as u32).saturating_sub(1),
                character: (location["offset"].as_u64()? as u32).saturating_sub(1),
            })
        };
        Some(Self {
            uri,
            range: Range {
                start: position("start")?,
                end: position("end")?,
            },
            severity: match value["category"].as_str() {
                Some("warning") => DiagnosticSeverity::Warning,
                Some("suggestion") => DiagnosticSeverity::Hint,
                Some("message") => DiagnosticSeverity::Information,
                _ => DiagnosticSeverity::Error,
            },
            code: value["code"].as_u64().map(|code| code.to_string()),
            source: Some(value["source"].as_str().unwrap_or("typescript").to_string()),
            message: value["text"].as_str()?.to_string(),
        })
    }
}

/// Deterministic, capped diagnostic report returned by `fastlsp check`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticsSummary {
    pub diagnostics: Vec<DiagnosticItem>,
    pub total_count: usize,
    pub truncated_count: usize,
    pub overflow_notice: Option<String>,
    /// Whether the result covers its scope. An empty `diagnostics` list only means that there
    /// are no problems if this is [`CheckStatus::Complete`].
    #[serde(default)]
    pub status: CheckStatus,
    /// Why `status` is not [`CheckStatus::Complete`].
    #[serde(default)]
    pub reason: Option<String>,
    /// The files the result is about.
    #[serde(default)]
    pub scope: Option<CheckScope>,
    /// Compiler errors in files outside the scope.
    #[serde(default)]
    pub errors_elsewhere: usize,
    /// The first of `errors_elsewhere`.
    #[serde(default)]
    pub first_error_elsewhere: Option<DiagnosticItem>,
    /// True unless `status` is [`CheckStatus::Complete`]. Clients before 0.7.2 only know this.
    #[serde(default)]
    pub indexing: bool,
    /// Source files left out because they are not UTF-8 text. Set by the client, which selects
    /// the files.
    #[serde(default)]
    pub skipped_files: usize,
}

impl DiagnosticsSummary {
    pub fn set_verdict(&mut self, verdict: Verdict) {
        self.status = verdict.status;
        self.reason = verdict.reason;
        self.indexing = verdict.status != CheckStatus::Complete;
    }

    pub fn is_complete(&self) -> bool {
        self.status == CheckStatus::Complete
    }

    pub fn has_errors(&self) -> bool {
        // Errors come first, so none of them can hide behind the cap.
        self.diagnostics
            .first()
            .is_some_and(|item| item.severity == DiagnosticSeverity::Error)
    }
}

/// Which files a query is about.
#[derive(Debug, Clone, Copy)]
pub enum QueryTarget<'a> {
    File(&'a str),
    /// All files below a directory, which may contain more than the project of the server.
    Directory(&'a Path),
    /// All files of the workspace, leaving out others such as standard library sources.
    Workspace,
}

impl QueryTarget<'_> {
    fn includes(self, uri: &str, entry: &UriDiagnosticsEntry) -> bool {
        match self {
            Self::File(target) => target == uri,
            Self::Directory(dir) => {
                !entry.in_other_worktree
                    && uri_to_path(uri).is_ok_and(|path| is_path_within_root(&path, dir))
            }
            Self::Workspace => !entry.external,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct UriDiagnosticsEntry {
    push_items: Vec<DiagnosticItem>,
    pull_items: Vec<DiagnosticItem>,
    pull_result_id: Option<String>,
    /// `pull_items` was the complete report when it was stored, not an addition to
    /// `push_items`.
    pull_is_complete: bool,
    /// Diagnostics were pushed after `pull_items` was stored.
    pushed_since_pull: bool,
    /// Store revision of the latest `publishDiagnostics`; zero when none has arrived.
    push_revision: u64,
    /// Document version declared by the latest `publishDiagnostics`, if any.
    push_version: Option<i64>,
    /// The server had nothing left to analyze after the latest `publishDiagnostics`.
    push_is_final: bool,
    /// The file lies outside the workspace root or in another worktree.
    external: bool,
    /// The file lies in a linked worktree below the workspace root.
    in_other_worktree: bool,
    /// Value of the update counter when this entry last changed.
    updated: u64,
}

impl UriDiagnosticsEntry {
    /// Returns everything known about the file. `just_pulled` tells that the caller has
    /// requested a report on it, which is then the latest one.
    fn items(&self, just_pulled: bool) -> impl Iterator<Item = &DiagnosticItem> {
        let (push, pull) = if !self.pull_is_complete {
            (true, true)
        } else {
            let pull = just_pulled || !self.pushed_since_pull;
            (!pull, pull)
        };
        let push = push.then_some(&self.push_items).into_iter().flatten();
        push.chain(pull.then_some(&self.pull_items).into_iter().flatten())
    }
}

/// Hybrid diagnostics store supporting both push (`publishDiagnostics`) and
/// LSP 3.17 pull (`textDocument/diagnostic`) reports.
///
/// Push and pull results are kept apart because servers may use both channels for
/// different analyses: `rust-analyzer` answers pulls with native diagnostics while
/// pushing `cargo check` results, so an empty pull says nothing about pushed items.
#[derive(Debug, Default)]
pub struct DiagnosticsStore {
    by_uri: HashMap<String, UriDiagnosticsEntry>,
    workspace_root: Option<PathBuf>,
    revision: u64,
    updates: u64,
    external_count: usize,
}

impl DiagnosticsStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a store whose workspace-wide queries only report files inside `root`.
    pub fn with_workspace_root(root: PathBuf) -> Self {
        Self {
            workspace_root: Some(root),
            ..Self::default()
        }
    }

    /// Replaces pushed diagnostics for `uri` from a `textDocument/publishDiagnostics`
    /// notification, recording its optional document `version`.
    pub fn update_push(&mut self, uri: String, version: Option<i64>, items: Vec<DiagnosticItem>) {
        self.revision += 1;
        let revision = self.revision;
        let entry = self.entry(uri);
        entry.push_items = items;
        entry.push_revision = revision;
        entry.push_version = version;
        entry.push_is_final = false;
        entry.pushed_since_pull = true;
    }

    /// Store revision of the latest push for `uri`, or zero when none has arrived.
    pub fn push_revision(&self, uri: &str) -> u64 {
        self.by_uri.get(uri).map_or(0, |e| e.push_revision)
    }

    /// Records that the push for `uri` with `push_revision` was the last word of the server on
    /// the synced document. Does nothing if another one arrived since.
    pub fn mark_push_final(&mut self, uri: &str, push_revision: u64) {
        if let Some(entry) = self.by_uri.get_mut(uri) {
            entry.push_is_final |= entry.push_revision == push_revision;
        }
    }

    /// Returns true if [`Self::mark_push_final`] was called for the latest push for `uri`.
    pub fn is_push_final(&self, uri: &str) -> bool {
        self.by_uri.get(uri).is_some_and(|e| e.push_is_final)
    }

    /// Returns the entry for `uri`, creating it if needed. A new file outside the workspace
    /// replaces the external one that was not updated for the longest time once
    /// `MAX_EXTERNAL_FILES` are stored. Files of the workspace are never dropped.
    fn entry(&mut self, uri: String) -> &mut UriDiagnosticsEntry {
        self.updates += 1;
        if !self.by_uri.contains_key(&uri) {
            let in_other_worktree = self.is_in_other_worktree(&uri);
            let external = in_other_worktree || !self.is_workspace_uri(&uri);
            if external {
                if self.external_count >= MAX_EXTERNAL_FILES {
                    self.drop_oldest_external();
                }
                self.external_count += 1;
            }
            let entry = UriDiagnosticsEntry {
                external,
                in_other_worktree,
                ..UriDiagnosticsEntry::default()
            };
            self.by_uri.insert(uri.clone(), entry);
        }
        let entry = self.by_uri.entry(uri).or_default();
        entry.updated = self.updates;
        entry
    }

    fn drop_oldest_external(&mut self) {
        let oldest = self
            .by_uri
            .iter()
            .filter(|(_, entry)| entry.external)
            .min_by_key(|(_, entry)| entry.updated)
            .map(|(uri, _)| uri.clone());
        if let Some(uri) = oldest {
            self.clear_uri(&uri);
        }
    }

    /// Updates pulled diagnostics for `uri` from an LSP 3.17 `textDocument/diagnostic`
    /// response. Pushed diagnostics are never affected.
    ///
    /// When `items` is `None` (an `"unchanged"` report), retains the previously pulled
    /// diagnostics while updating `result_id`.
    pub fn update_pull(
        &mut self,
        uri: String,
        result_id: Option<String>,
        items: Option<Vec<DiagnosticItem>>,
    ) {
        let entry = self.entry(uri);
        if let Some(id) = result_id {
            entry.pull_result_id = Some(id);
        }
        if let Some(new_items) = items {
            entry.pull_items = new_items;
        }
        entry.pull_is_complete = false;
    }

    /// Stores a report that covers everything the server has to say about `uri`, including
    /// what it pushed so far.
    pub fn update_complete(&mut self, uri: String, items: Vec<DiagnosticItem>) {
        let entry = self.entry(uri);
        entry.pull_items = items;
        entry.pull_is_complete = true;
        entry.pushed_since_pull = false;
    }

    /// Forgets pulled diagnostics for `uri` after a failed pull left them outdated.
    pub fn discard_pull(&mut self, uri: &str) {
        if let Some(entry) = self.by_uri.get_mut(uri) {
            entry.pull_items.clear();
            entry.pull_is_complete = false;
            entry.pull_result_id = None;
        }
    }

    /// Forgets the result identifiers of all pulled diagnostics after the server announced
    /// that its earlier reports are outdated, so that the next pulls return full reports.
    pub fn invalidate_pull_results(&mut self) {
        for entry in self.by_uri.values_mut() {
            entry.pull_result_id = None;
        }
    }

    /// Returns the last LSP 3.17 pull `resultId` recorded for `uri`, if any.
    pub fn previous_result_id(&self, uri: &str) -> Option<&str> {
        self.by_uri
            .get(uri)
            .and_then(|e| e.pull_result_id.as_deref())
    }

    /// Monotonic counter incremented by every `publishDiagnostics` notification.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Returns true when the server has pushed diagnostics for `uri` at least once.
    pub fn has_push(&self, uri: &str) -> bool {
        self.by_uri.get(uri).is_some_and(|e| e.push_revision > 0)
    }

    /// Returns true when a push for `uri` arrived after `baseline` and, if the server
    /// declared a document version, covers at least `version`.
    pub fn has_fresh_push(&self, uri: &str, baseline: u64, version: i32) -> bool {
        self.by_uri.get(uri).is_some_and(|e| {
            e.push_revision > baseline && e.push_version.is_none_or(|v| v >= i64::from(version))
        })
    }

    /// Returns true when non-empty pushed diagnostics are stored for `uri`.
    pub fn has_push_items(&self, uri: &str) -> bool {
        self.by_uri
            .get(uri)
            .is_some_and(|e| !e.push_items.is_empty())
    }

    /// Returns true when non-empty pulled diagnostics are stored for `uri`.
    pub fn has_pull_items(&self, uri: &str) -> bool {
        self.by_uri
            .get(uri)
            .is_some_and(|e| !e.pull_items.is_empty())
    }

    /// Removes all stored diagnostics for `uri`.
    pub fn clear_uri(&mut self, uri: &str) {
        if self.by_uri.remove(uri).is_some_and(|entry| entry.external) {
            self.external_count -= 1;
        }
    }

    /// Returns true when a pulled diagnostic for `uri` has the given `code`.
    pub fn has_pulled_code(&self, uri: &str, code: &str) -> bool {
        self.by_uri.get(uri).is_some_and(|entry| {
            let mut codes = entry.pull_items.iter().filter_map(|d| d.code.as_deref());
            codes.any(|known| known == code)
        })
    }

    /// Returns true when a diagnostic starting with `message` was pushed for any file.
    pub fn has_pushed_message(&self, message: &str) -> bool {
        self.by_uri
            .values()
            .flat_map(|entry| &entry.push_items)
            .any(|item| item.message.starts_with(message))
    }

    /// Returns the pushed errors in files that `target` leaves out, sorted by location.
    /// Includes dependencies outside the workspace, whose errors stop a compiler as well.
    pub fn errors_outside(&self, target: QueryTarget<'_>) -> Vec<&DiagnosticItem> {
        let mut errors: Vec<_> = self
            .by_uri
            .iter()
            .filter(|(uri, entry)| !target.includes(uri, entry))
            .flat_map(|(_, entry)| &entry.push_items)
            .filter(|item| item.severity == DiagnosticSeverity::Error)
            .collect();
        errors.sort_by(|a, b| (&a.uri, a.range, &a.message).cmp(&(&b.uri, b.range, &b.message)));
        errors.dedup();
        errors
    }

    /// Returns prioritized diagnostics capped at `limit` (default `MAX_DIAGNOSTICS_CAP`).
    ///
    /// Priority order:
    /// 1. Severity: `Error` > `Warning` > `Information` > `Hint`.
    /// 2. URI, range, message, code, source (for complete determinism).
    pub fn query(&self, target: QueryTarget<'_>, limit: usize) -> DiagnosticsSummary {
        let mut seen = HashSet::new();
        let mut all: Vec<&DiagnosticItem> = self
            .by_uri
            .iter()
            .filter(|(uri, entry)| target.includes(uri, entry))
            .flat_map(|(_, entry)| entry.items(matches!(target, QueryTarget::File(_))))
            .filter(|item| {
                // Servers may name their source differently on both channels.
                seen.insert((
                    &item.uri,
                    item.range,
                    item.severity,
                    &item.code,
                    &item.message,
                ))
            })
            .collect();

        all.sort_by(|a, b| {
            a.severity
                .cmp(&b.severity)
                .then_with(|| a.uri.cmp(&b.uri))
                .then_with(|| a.range.cmp(&b.range))
                .then_with(|| a.message.cmp(&b.message))
                .then_with(|| a.code.cmp(&b.code))
                .then_with(|| a.source.cmp(&b.source))
        });

        let total_count = all.len();
        let cap = limit.min(MAX_DIAGNOSTICS_CAP);
        let truncated_count = total_count.saturating_sub(cap);
        all.truncate(cap);

        let overflow_notice = if truncated_count > 0 {
            Some(format!("...and {truncated_count} more"))
        } else {
            None
        };

        DiagnosticsSummary {
            diagnostics: all.into_iter().cloned().collect(),
            total_count,
            truncated_count,
            overflow_notice,
            indexing: true,
            ..DiagnosticsSummary::default()
        }
    }

    fn is_workspace_uri(&self, uri: &str) -> bool {
        self.workspace_root
            .as_deref()
            .is_none_or(|root| uri_to_path(uri).is_ok_and(|path| is_path_within_root(&path, root)))
    }

    fn is_in_other_worktree(&self, uri: &str) -> bool {
        let (Some(root), Ok(path)) = (&self.workspace_root, uri_to_path(uri)) else {
            return false;
        };
        is_path_within_root(&path, root) && is_in_nested_worktree(&path, root)
    }
}

fn parse_lsp_range(val: &Value) -> Option<Range> {
    let start = parse_lsp_position(val.get("start")?)?;
    let end = parse_lsp_position(val.get("end")?)?;
    Some(Range { start, end })
}

fn parse_lsp_position(val: &Value) -> Option<Position> {
    let line = val.get("line")?.as_u64()? as u32;
    let character = val.get("character")?.as_u64()? as u32;
    Some(Position { line, character })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp::uri::path_to_uri;

    #[test]
    fn only_the_latest_push_can_be_final() {
        let mut store = DiagnosticsStore::new();
        assert_eq!(store.push_revision("file:///a.py"), 0);
        store.update_push("file:///a.py".to_string(), Some(2), Vec::new());
        let early = store.push_revision("file:///a.py");
        store.update_push("file:///a.py".to_string(), Some(2), Vec::new());
        store.mark_push_final("file:///a.py", early);
        assert!(!store.is_push_final("file:///a.py"));
        let latest = store.push_revision("file:///a.py");
        store.mark_push_final("file:///a.py", latest);
        assert!(store.is_push_final("file:///a.py"));
        // Pushes for other files do not matter, and the next one for this file does.
        store.update_push("file:///b.py".to_string(), None, Vec::new());
        assert!(store.is_push_final("file:///a.py"));
        store.update_push("file:///a.py".to_string(), Some(3), Vec::new());
        assert!(!store.is_push_final("file:///a.py"));
    }

    fn mk_diag(uri: &str, line: u32, severity: DiagnosticSeverity, msg: &str) -> DiagnosticItem {
        DiagnosticItem {
            uri: uri.to_string(),
            range: Range {
                start: Position { line, character: 0 },
                end: Position { line, character: 5 },
            },
            severity,
            code: None,
            source: Some("test".to_string()),
            message: msg.to_string(),
        }
    }

    fn messages(summary: &DiagnosticsSummary) -> Vec<&str> {
        summary
            .diagnostics
            .iter()
            .map(|d| d.message.as_str())
            .collect()
    }

    #[test]
    fn enforces_top_20_cap_and_overflow_notice() {
        let mut store = DiagnosticsStore::new();
        let mut items = Vec::new();
        for i in 0..35u32 {
            items.push(mk_diag(
                "file:///a.rs",
                i,
                DiagnosticSeverity::Warning,
                &format!("warn {i}"),
            ));
        }
        store.update_push("file:///a.rs".to_string(), None, items);

        let summary = store.query(QueryTarget::File("file:///a.rs"), MAX_DIAGNOSTICS_CAP);
        assert_eq!(summary.total_count, 35);
        assert_eq!(summary.diagnostics.len(), 20);
        assert_eq!(summary.truncated_count, 15);
        assert_eq!(summary.overflow_notice.as_deref(), Some("...and 15 more"));
    }

    #[test]
    fn single_file_query_orders_by_severity_and_excludes_other_files() {
        let mut store = DiagnosticsStore::new();
        store.update_push(
            "file:///other.rs".to_string(),
            None,
            vec![mk_diag(
                "file:///other.rs",
                0,
                DiagnosticSeverity::Error,
                "other error",
            )],
        );
        store.update_push(
            "file:///edited.rs".to_string(),
            None,
            vec![
                mk_diag("file:///edited.rs", 2, DiagnosticSeverity::Hint, "hint"),
                mk_diag("file:///edited.rs", 1, DiagnosticSeverity::Warning, "warn"),
                mk_diag(
                    "file:///edited.rs",
                    3,
                    DiagnosticSeverity::Information,
                    "info",
                ),
                mk_diag("file:///edited.rs", 5, DiagnosticSeverity::Error, "err"),
            ],
        );

        let summary = store.query(QueryTarget::File("file:///edited.rs"), MAX_DIAGNOSTICS_CAP);
        assert_eq!(messages(&summary), vec!["err", "warn", "info", "hint"]);
        assert_eq!(summary.total_count, 4);
    }

    #[test]
    fn workspace_query_excludes_files_outside_root() {
        let (root, inside, outside) = if cfg!(windows) {
            (
                r"C:\repo",
                "file:///C:/repo/src/lib.rs",
                "file:///C:/rust/macros.rs",
            )
        } else {
            ("/repo", "file:///repo/src/lib.rs", "file:///rust/macros.rs")
        };
        let mut store = DiagnosticsStore::with_workspace_root(PathBuf::from(root));
        for uri in [inside, outside] {
            let item = mk_diag(uri, 0, DiagnosticSeverity::Hint, uri);
            store.update_push(uri.to_string(), None, vec![item]);
        }

        assert_eq!(
            messages(&store.query(QueryTarget::Workspace, MAX_DIAGNOSTICS_CAP)),
            vec![inside]
        );
        // An explicitly requested file is reported wherever it lives.
        assert_eq!(
            messages(&store.query(QueryTarget::File(outside), MAX_DIAGNOSTICS_CAP)),
            vec![outside]
        );
    }

    #[test]
    fn files_of_nested_worktrees_do_not_belong_to_the_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        // Itself a linked worktree, which makes no difference for its own files.
        let root = tmp.path().join("main");
        let nested = root.join("worktrees").join("feature");
        let submodule = root.join("vendor");
        for (dir, git_dir) in [
            (&root, "/repo/.git/worktrees/main"),
            (&nested, "/repo/.git/worktrees/feature"),
            (&submodule, "/repo/.git/modules/vendor"),
        ] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join(".git"), format!("gitdir: {git_dir}\n")).unwrap();
        }
        let mut store = DiagnosticsStore::with_workspace_root(root.clone());
        let mut uris = Vec::new();
        for dir in [&root, &submodule, &nested] {
            let uri = path_to_uri(&dir.join("a.rs")).unwrap();
            let item = mk_diag(&uri, 0, DiagnosticSeverity::Error, &uri);
            store.update_push(uri.clone(), None, vec![item]);
            uris.push(uri);
        }
        let own: std::collections::BTreeSet<&str> = uris[..2].iter().map(String::as_str).collect();
        for target in [QueryTarget::Workspace, QueryTarget::Directory(&root)] {
            let summary = store.query(target, MAX_DIAGNOSTICS_CAP);
            let found = summary.diagnostics.iter().map(|item| item.uri.as_str());
            assert_eq!(found.collect::<std::collections::BTreeSet<_>>(), own);
        }
        let file = store.query(QueryTarget::File(&uris[2]), MAX_DIAGNOSTICS_CAP);
        assert_eq!(file.total_count, 1);
    }

    #[test]
    fn external_files_are_capped_without_losing_workspace_files() {
        let (root, prefix) = if cfg!(windows) {
            (r"C:\repo", "file:///C:")
        } else {
            ("/repo", "file://")
        };
        let mut store = DiagnosticsStore::with_workspace_root(PathBuf::from(root));
        let push = |store: &mut DiagnosticsStore, uri: &str| {
            let item = mk_diag(uri, 0, DiagnosticSeverity::Hint, uri);
            store.update_push(uri.to_string(), None, vec![item]);
        };
        let external = |i: usize| format!("{prefix}/rust/lib{i}.rs");
        for i in 0..MAX_EXTERNAL_FILES {
            push(&mut store, &external(i));
        }
        for i in 0..MAX_EXTERNAL_FILES * 2 {
            push(&mut store, &format!("{prefix}/repo/src/m{i}.rs"));
        }

        // The oldest external file was just updated, so the second oldest has to go.
        push(&mut store, &external(0));
        store.update_pull(external(MAX_EXTERNAL_FILES), None, Some(Vec::new()));
        assert!(store.has_push(&external(0)));
        assert!(!store.has_push(&external(1)));
        assert!(store.has_push(&external(2)));

        for i in 0..MAX_EXTERNAL_FILES * 10 {
            push(&mut store, &external(1_000 + i));
        }
        let stored = |external| {
            store
                .by_uri
                .values()
                .filter(move |e| e.external == external)
        };
        assert_eq!(stored(true).count(), MAX_EXTERNAL_FILES);
        assert_eq!(store.external_count, MAX_EXTERNAL_FILES);
        assert_eq!(stored(false).count(), MAX_EXTERNAL_FILES * 2);
        assert_eq!(
            store
                .query(QueryTarget::Workspace, MAX_DIAGNOSTICS_CAP)
                .total_count,
            MAX_EXTERNAL_FILES * 2
        );
    }

    #[test]
    fn empty_pull_keeps_pushed_items_and_merge_deduplicates() {
        const URI: &str = "file:///a.rs";
        let shared = mk_diag(URI, 1, DiagnosticSeverity::Error, "shared");
        let pushed = mk_diag(URI, 2, DiagnosticSeverity::Error, "borrow of moved value");
        let pulled = mk_diag(URI, 3, DiagnosticSeverity::Error, "syntax error");

        let mut store = DiagnosticsStore::new();
        store.update_push(URI.to_string(), None, vec![shared.clone(), pushed]);
        store.update_pull(URI.to_string(), None, Some(Vec::new()));
        assert_eq!(
            messages(&store.query(QueryTarget::File(URI), MAX_DIAGNOSTICS_CAP)),
            vec!["shared", "borrow of moved value"]
        );

        store.update_pull(URI.to_string(), None, Some(vec![shared, pulled]));
        assert_eq!(
            messages(&store.query(QueryTarget::File(URI), MAX_DIAGNOSTICS_CAP)),
            vec!["shared", "borrow of moved value", "syntax error"]
        );

        // An empty push clears pushed items only.
        store.update_push(URI.to_string(), None, Vec::new());
        assert_eq!(
            messages(&store.query(QueryTarget::File(URI), MAX_DIAGNOSTICS_CAP)),
            vec!["shared", "syntax error"]
        );
    }

    #[test]
    fn complete_pull_replaces_pushed_items_until_the_next_push() {
        const URI: &str = "file:///a.ts";
        let error = |text| mk_diag(URI, 1, DiagnosticSeverity::Error, text);
        let mut store = DiagnosticsStore::new();
        let query = |store: &DiagnosticsStore, target| {
            let summary = store.query(target, MAX_DIAGNOSTICS_CAP);
            messages(&summary).join(",")
        };

        // Pushed before the latest edit, which fixed it.
        store.update_push(URI.to_string(), None, vec![error("outdated")]);
        store.update_complete(URI.to_string(), Vec::new());
        assert_eq!(query(&store, QueryTarget::File(URI)), "");
        assert_eq!(query(&store, QueryTarget::Workspace), "");

        // A push may be partial, so whoever has just pulled does not look at it. For other
        // files it is the latest news.
        store.update_complete(URI.to_string(), vec![error("pulled")]);
        store.update_push(URI.to_string(), None, Vec::new());
        assert_eq!(query(&store, QueryTarget::File(URI)), "pulled");
        assert_eq!(query(&store, QueryTarget::Workspace), "");

        // Without a new report, only pushed diagnostics are left.
        store.update_push(URI.to_string(), None, vec![error("pushed")]);
        store.discard_pull(URI);
        assert_eq!(query(&store, QueryTarget::File(URI)), "pushed");
    }

    #[test]
    fn tsserver_diagnostics_are_converted() {
        let parse =
            |value: Value| DiagnosticItem::from_tsserver_value("file:///a.ts".to_string(), &value);
        let item = parse(serde_json::json!({
            "start": { "line": 2, "offset": 9 },
            "end": { "line": 2, "offset": 10 },
            "text": "Type 'number' is not assignable to type 'string'.",
            "code": 2322,
            "category": "error"
        }))
        .unwrap();
        let position = |character| Position { line: 1, character };
        assert_eq!(
            (item.range.start, item.range.end),
            (position(8), position(9))
        );
        assert_eq!(item.severity, DiagnosticSeverity::Error);
        assert_eq!(item.code.as_deref(), Some("2322"));
        assert_eq!(item.source.as_deref(), Some("typescript"));
        assert_eq!(parse(serde_json::json!({ "text": "no position" })), None);
    }

    #[test]
    fn push_freshness_honors_revision_and_document_version() {
        const URI: &str = "file:///a.ts";
        let mut store = DiagnosticsStore::new();
        assert!(!store.has_push(URI));

        store.update_push(URI.to_string(), Some(1), Vec::new());
        assert!(store.has_push(URI));
        assert!(store.has_fresh_push(URI, 0, 1));

        // After syncing version 2, neither the old push nor a late one for version 1 counts.
        let baseline = store.revision();
        assert!(!store.has_fresh_push(URI, baseline, 2));
        store.update_push(URI.to_string(), Some(1), Vec::new());
        assert!(!store.has_fresh_push(URI, baseline, 2));
        // A push for another file does not count either.
        store.update_push("file:///b.ts".to_string(), Some(2), Vec::new());
        assert!(!store.has_fresh_push(URI, baseline, 2));

        store.update_push(URI.to_string(), Some(2), Vec::new());
        assert!(store.has_fresh_push(URI, baseline, 2));
        // Servers that omit the version are judged by arrival order alone.
        store.update_push(URI.to_string(), None, Vec::new());
        assert!(store.has_fresh_push(URI, baseline, 2));
    }

    #[test]
    fn pull_unchanged_preserves_existing_items_and_result_id() {
        let mut store = DiagnosticsStore::new();
        store.update_pull(
            "file:///x.ts".to_string(),
            Some("r1".to_string()),
            Some(vec![mk_diag(
                "file:///x.ts",
                1,
                DiagnosticSeverity::Error,
                "type error",
            )]),
        );
        assert_eq!(store.previous_result_id("file:///x.ts"), Some("r1"));

        store.update_pull("file:///x.ts".to_string(), Some("r2".to_string()), None);
        assert_eq!(store.previous_result_id("file:///x.ts"), Some("r2"));
        let summary = store.query(QueryTarget::File("file:///x.ts"), MAX_DIAGNOSTICS_CAP);
        assert_eq!(summary.total_count, 1);

        // Invalidation asks for a full report but keeps showing the old one until then.
        store.invalidate_pull_results();
        assert_eq!(store.previous_result_id("file:///x.ts"), None);
        assert!(store.has_pull_items("file:///x.ts"));
    }
}
