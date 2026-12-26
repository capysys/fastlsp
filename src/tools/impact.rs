use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::Result;
use crate::lsp::encoding::Position;
use crate::lsp::uri::uri_to_path;
use crate::tools::path_filter::{is_production_path, split_patterns, PathPattern};
use crate::tools::tsconfig::split_project_note;
use crate::tools::{
    confine_symbol_query, finish_report, format_path_display, is_indexing, resolved_symbol,
    SourceLines, ToolBackend,
};

/// Reference lines returned unless a request asks for another number.
pub const DEFAULT_IMPACT_LIMIT: usize = 30;

/// Hard cap on the reference lines of one response. Further ones are reached by `offset`.
pub const MAX_IMPACT_LIMIT: usize = 500;

/// Files listed in the header of a text report that also shows single references. A summary
/// without them lists every file.
const MAX_HEADER_FILES: usize = 100;

/// Selects which part of all references is reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImpactOptions {
    /// Maximum number of single references, at most [`MAX_IMPACT_LIMIT`].
    pub limit: usize,
    /// Number of single references to skip.
    pub offset: usize,
    /// Report only the number of references per file.
    pub summary_only: bool,
    /// Keep only files matching any of these patterns, see [`PathPattern`].
    pub path_filter: Vec<String>,
    /// Leave out files matching any of these patterns.
    pub exclude: Vec<String>,
}

impl Default for ImpactOptions {
    fn default() -> Self {
        Self {
            limit: DEFAULT_IMPACT_LIMIT,
            offset: 0,
            summary_only: false,
            path_filter: Vec::new(),
            exclude: Vec::new(),
        }
    }
}

/// Single normalized reference location returned by `impact`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImpactReference {
    pub uri: String,
    pub path: String,
    /// 1-based line number.
    pub line: u32,
    /// 1-based column number (UTF-16 code unit + 1).
    pub column: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
}

/// Number of references in one file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileReferenceCount {
    pub path: String,
    pub count: usize,
}

/// Deterministic, capped impact report returned by `fastlsp impact` and MCP `impact`.
///
/// Both lists start with production code, followed by documentation, tests, examples and
/// third-party code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImpactSummary {
    pub symbol: String,
    pub origin_uri: String,
    pub origin_position: Position,
    /// References in the files selected by the filters.
    pub total_count: usize,
    /// References in files that the filters left out.
    #[serde(default)]
    pub filtered_count: usize,
    /// References skipped by the requested offset.
    #[serde(default)]
    pub offset: usize,
    pub shown_count: usize,
    /// References after the last one shown.
    pub truncated_count: usize,
    #[serde(default)]
    pub summary_only: bool,
    /// Single references by path and line.
    pub references: Vec<ImpactReference>,
    /// All files by descending number of references.
    pub per_file_counts: Vec<FileReferenceCount>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overflow_notice: Option<String>,
    /// Known reasons why references may be missing.
    #[serde(default)]
    pub notes: Vec<String>,
    /// The server had not loaded the project yet.
    #[serde(default)]
    pub indexing: bool,
}

/// Executes `impact`: the daemon locates `symbol` with `src/lsp/fuzzy.rs` and queries the
/// language server for its references.
pub async fn execute_impact(
    backend: &ToolBackend,
    file: &Path,
    symbol: &str,
    line_hint: Option<u32>,
    options: &ImpactOptions,
) -> Result<ImpactSummary> {
    let (abs, workspace_root) = confine_symbol_query(file, symbol)?;

    let resp = backend
        .request(
            "lsp/impact",
            json!({
                "file": abs.display().to_string(),
                "workspace_root": workspace_root.display().to_string(),
                "symbol": symbol,
                "line_hint": line_hint
            }),
            true,
        )
        .await?;

    let cwd = std::env::current_dir().ok();
    let references = locate_references(
        resp.get("references").unwrap_or(&Value::Null),
        &workspace_root,
        cwd.as_deref(),
    );
    let origin_uri = resp
        .get("uri")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let (symbol, origin_position) = resolved_symbol(&resp, symbol)?;
    Ok(ImpactSummary {
        indexing: is_indexing(&resp),
        notes: split_project_note(&abs, &workspace_root)
            .into_iter()
            .collect(),
        ..summarize_impact(
            &symbol,
            origin_uri,
            origin_position,
            references,
            &workspace_root,
            options,
        )
    })
}

/// Reference of an LSP response together with everything needed to rank and filter it.
/// The field order defines the order of the report.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct LocatedReference {
    /// Not production code, or not even part of the workspace.
    secondary: bool,
    /// Path as displayed.
    path: String,
    /// 0-based line.
    line: u32,
    /// 0-based UTF-16 column.
    character: u32,
    /// Path within the workspace, or the full path outside of it.
    relative: String,
    absolute: String,
    uri: String,
}

/// Normalizes, deduplicates and ranks an LSP `textDocument/references` response.
pub fn locate_references(
    raw_references: &Value,
    workspace_root: &Path,
    cwd: Option<&Path>,
) -> BTreeSet<LocatedReference> {
    let locate = |location: &Value| {
        let uri = location.get("uri")?.as_str()?;
        let start = location.get("range")?.get("start")?;
        let number = |name: &str| u32::try_from(start.get(name)?.as_u64()?).ok();
        let (line, character) = (number("line")?, number("character")?);
        let Ok(file) = uri_to_path(uri) else {
            return Some(LocatedReference {
                secondary: true,
                path: uri.to_string(),
                line,
                character,
                relative: uri.to_string(),
                absolute: uri.to_string(),
                uri: uri.to_string(),
            });
        };
        let absolute = format_path_display(&file, None);
        let relative = format_path_display(&file, Some(workspace_root));
        Some(LocatedReference {
            secondary: relative == absolute || !is_production_path(&relative),
            path: format_path_display(&file, cwd),
            line,
            character,
            relative,
            absolute,
            uri: uri.to_string(),
        })
    };
    raw_references
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(locate)
        .collect()
}

/// Reports the part of the ranked `references` that `options` ask for. Only those in
/// `workspace_root` come with their line of code.
pub fn summarize_impact(
    symbol: &str,
    origin_uri: String,
    origin_position: Position,
    references: BTreeSet<LocatedReference>,
    workspace_root: &Path,
    options: &ImpactOptions,
) -> ImpactSummary {
    let compile = |patterns: &[String]| -> Vec<PathPattern> {
        split_patterns(patterns)
            .iter()
            .map(|pattern| PathPattern::new(pattern))
            .collect()
    };
    let (included, excluded) = (compile(&options.path_filter), compile(&options.exclude));
    let any_matches = |patterns: &[PathPattern], reference: &LocatedReference| {
        patterns
            .iter()
            .any(|pattern| pattern.matches(&reference.relative, &reference.absolute))
    };
    let all_count = references.len();
    let selected: Vec<LocatedReference> = references
        .into_iter()
        .filter(|r| included.is_empty() || any_matches(&included, r))
        .filter(|r| !any_matches(&excluded, r))
        .collect();
    let total_count = selected.len();

    let mut counts: BTreeMap<(bool, &str), usize> = BTreeMap::new();
    for reference in &selected {
        *counts
            .entry((reference.secondary, &reference.path))
            .or_default() += 1;
    }
    let mut ranked: Vec<_> = counts.into_iter().collect();
    // The sort is stable, so equal counts remain ordered by path.
    ranked.sort_by_key(|&((secondary, _), count)| (secondary, std::cmp::Reverse(count)));
    let per_file_counts = ranked
        .into_iter()
        .map(|((_, path), count)| FileReferenceCount {
            path: path.to_string(),
            count,
        })
        .collect();

    let limit = if options.summary_only {
        0
    } else {
        options.limit.min(MAX_IMPACT_LIMIT)
    };
    let mut source = SourceLines::new(workspace_root);
    let references: Vec<ImpactReference> = selected
        .into_iter()
        .skip(options.offset)
        .take(limit)
        .map(|reference| ImpactReference {
            snippet: uri_to_path(&reference.uri)
                .ok()
                .and_then(|file| source.read_line_snippet(&file, reference.line, 100)),
            uri: reference.uri,
            path: reference.path,
            line: reference.line + 1,
            column: reference.character + 1,
        })
        .collect();

    let shown_count = references.len();
    let next_offset = options.offset.saturating_add(shown_count);
    let truncated_count = total_count.saturating_sub(next_offset);
    let overflow_notice = if options.summary_only || total_count == 0 {
        None
    } else if options.offset >= total_count {
        Some(format!("No references from offset {} on.", options.offset))
    } else if truncated_count > 0 {
        Some(format!(
            "...and {truncated_count} more (next: offset {next_offset})"
        ))
    } else {
        None
    };

    ImpactSummary {
        symbol: symbol.to_string(),
        origin_uri,
        origin_position,
        total_count,
        filtered_count: all_count - total_count,
        offset: options.offset,
        shown_count,
        truncated_count,
        summary_only: options.summary_only,
        references,
        per_file_counts,
        overflow_notice,
        notes: Vec::new(),
        indexing: false,
    }
}

/// Formats `ImpactSummary` into a compact, deterministic text report: the number of
/// references per file, followed by single references and notes.
pub fn format_impact_text(summary: &ImpactSummary) -> String {
    let symbol = &summary.symbol;
    let notes = summary.notes.iter().map(|note| format!("Note: {note}"));
    if summary.total_count == 0 {
        let text = if summary.filtered_count > 0 {
            format!(
                "No references to '{symbol}' match the filters ({} in other files).",
                summary.filtered_count
            )
        } else if summary.indexing {
            format!("No references to '{symbol}' found yet.")
        } else {
            format!("No references found for '{symbol}'.")
        };
        let lines = std::iter::once(text).chain(notes).collect();
        return finish_report(lines, summary.indexing);
    }

    let filtered = if summary.filtered_count > 0 {
        format!(", {} filtered out", summary.filtered_count)
    } else {
        String::new()
    };
    let max_files = if summary.summary_only {
        usize::MAX
    } else {
        MAX_HEADER_FILES
    };
    let mut files: Vec<String> = summary
        .per_file_counts
        .iter()
        .take(max_files)
        .map(|file| format!("{} ({})", file.path, file.count))
        .collect();
    let hidden = summary.per_file_counts.len() - files.len();
    if hidden > 0 {
        files.push(format!("+{hidden} more files"));
    }

    let mut lines = Vec::with_capacity(summary.references.len() + 4);
    lines.push(format!(
        "References for '{symbol}' ({} total across {} files{filtered}):",
        summary.total_count,
        summary.per_file_counts.len()
    ));
    lines.push(files.join(", "));
    for r in &summary.references {
        match &r.snippet {
            Some(snip) => lines.push(format!("  {}:{}:{}  {snip}", r.path, r.line, r.column)),
            None => lines.push(format!("  {}:{}:{}", r.path, r.line, r.column)),
        }
    }
    lines.extend(summary.overflow_notice.clone());
    lines.extend(notes);
    finish_report(lines, summary.indexing)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::INDEXING_WARNING;

    /// Creates one reference per line for every `(path, count)`.
    fn raw_references(files: &[(&str, u32)]) -> Value {
        let mut raw = Vec::new();
        for (path, count) in files {
            for line in 0..*count {
                raw.push(json!({
                    "uri": format!("file:///C:/repo/{path}"),
                    "range": {
                        "start": { "line": line, "character": 4 },
                        "end": { "line": line, "character": 10 }
                    }
                }));
            }
        }
        // Servers do not guarantee any order.
        raw.reverse();
        Value::Array(raw)
    }

    /// Decoded the same way as the references, so that it is their parent on every platform.
    fn root() -> std::path::PathBuf {
        uri_to_path("file:///C:/repo").unwrap()
    }

    fn summarize(raw: &Value, options: &ImpactOptions) -> ImpactSummary {
        let origin = Position {
            line: 0,
            character: 4,
        };
        let root = root();
        let references = locate_references(raw, &root, Some(&root));
        summarize_impact("compute", String::new(), origin, references, &root, options)
    }

    fn sample() -> Value {
        raw_references(&[
            ("docs_src/a/tutorial.py", 9),
            ("tests/test_main.py", 12),
            ("app/utils.py", 2),
            ("app/routing.py", 5),
            ("app/encoders.py", 2),
        ])
    }

    fn files(summary: &ImpactSummary) -> Vec<(&str, usize)> {
        summary
            .per_file_counts
            .iter()
            .map(|file| (file.path.as_str(), file.count))
            .collect()
    }

    fn patterns(patterns: &[&str]) -> Vec<String> {
        patterns.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn production_code_comes_first() {
        let summary = summarize(&sample(), &ImpactOptions::default());
        assert_eq!(
            files(&summary),
            [
                ("app/routing.py", 5),
                ("app/encoders.py", 2),
                ("app/utils.py", 2),
                ("tests/test_main.py", 12),
                ("docs_src/a/tutorial.py", 9),
            ]
        );
        let shown: Vec<_> = summary
            .references
            .iter()
            .map(|r| (r.path.as_str(), r.line))
            .collect();
        assert_eq!(
            shown[..4],
            [
                ("app/encoders.py", 1),
                ("app/encoders.py", 2),
                ("app/routing.py", 1),
                ("app/routing.py", 2),
            ]
        );
        assert_eq!(shown[9], ("docs_src/a/tutorial.py", 1));
        assert_eq!(shown[18], ("tests/test_main.py", 1));

        let text = format_impact_text(&summary);
        let mut lines = text.lines();
        assert_eq!(
            lines.next(),
            Some("References for 'compute' (30 total across 5 files):")
        );
        assert_eq!(
            lines.next(),
            Some(
                "app/routing.py (5), app/encoders.py (2), app/utils.py (2), \
                 tests/test_main.py (12), docs_src/a/tutorial.py (9)"
            )
        );
        assert_eq!(lines.next(), Some("  app/encoders.py:1:5"));
        assert_eq!(text.lines().count(), 32, "{text}");
    }

    #[test]
    fn files_outside_the_workspace_come_last_and_duplicates_count_once() {
        let mut raw = raw_references(&[("tests/a.py", 1), ("app/a.py", 1), ("app/a.py", 1)]);
        let mut outside = raw[0].clone();
        outside["uri"] = json!("file:///C:/other/src/a.py");
        raw.as_array_mut().unwrap().extend([outside, json!({})]);
        let summary = summarize(&raw, &ImpactOptions::default());
        let paths: Vec<_> = files(&summary).into_iter().map(|(path, _)| path).collect();
        assert_eq!(paths.len(), 3);
        assert_eq!(paths[0], "app/a.py");
        assert!(paths.contains(&"tests/a.py"));
        assert_eq!(summary.total_count, 3);
    }

    #[test]
    fn details_are_paginated() {
        let raw = raw_references(&[("src/a.rs", 25), ("src/b.rs", 20)]);
        let first = summarize(&raw, &ImpactOptions::default());
        assert_eq!(
            (first.total_count, first.shown_count, first.truncated_count),
            (45, DEFAULT_IMPACT_LIMIT, 15)
        );
        let text = format_impact_text(&first);
        assert!(text.ends_with("...and 15 more (next: offset 30)"), "{text}");

        let page = |limit, offset| {
            let options = ImpactOptions {
                limit,
                offset,
                ..ImpactOptions::default()
            };
            summarize(&raw, &options)
        };
        let second = page(10, 30);
        assert_eq!((second.references[0].line, second.shown_count), (6, 10));
        assert_eq!(second.truncated_count, 5);
        // The header always covers everything.
        assert_eq!(files(&second), files(&first));

        let last = page(10, 40);
        assert_eq!((last.shown_count, last.truncated_count), (5, 0));
        assert_eq!(last.overflow_notice, None);

        let beyond = page(10, 45);
        assert_eq!((beyond.shown_count, beyond.truncated_count), (0, 0));
        assert!(format_impact_text(&beyond).ends_with("No references from offset 45 on."));

        let raw = raw_references(&[("src/a.rs", 600)]);
        let options = ImpactOptions {
            limit: usize::MAX,
            ..ImpactOptions::default()
        };
        assert_eq!(summarize(&raw, &options).shown_count, MAX_IMPACT_LIMIT);
    }

    #[test]
    fn summary_only_lists_every_file_without_details() {
        let names: Vec<String> = (0..150).map(|i| format!("src/{i:03}.rs")).collect();
        let many: Vec<(&str, u32)> = names.iter().map(|name| (name.as_str(), 1)).collect();
        let raw = raw_references(&many);

        let text = format_impact_text(&summarize(&raw, &ImpactOptions::default()));
        let header = text.lines().nth(1).unwrap();
        assert!(header.ends_with("src/099.rs (1), +50 more files"));

        let options = ImpactOptions {
            summary_only: true,
            ..ImpactOptions::default()
        };
        let summary = summarize(&raw, &options);
        assert!(summary.references.is_empty());
        let text = format_impact_text(&summary);
        assert_eq!(text.lines().count(), 2);
        assert!(text.ends_with("src/149.rs (1)"));
    }

    #[test]
    fn filters_select_files() {
        let filter = |path_filter: &[&str], exclude: &[&str]| {
            let options = ImpactOptions {
                path_filter: patterns(path_filter),
                exclude: patterns(exclude),
                ..ImpactOptions::default()
            };
            summarize(&sample(), &options)
        };

        let excluded = filter(&[], &["docs_src,tests/"]);
        assert_eq!((excluded.total_count, excluded.filtered_count), (9, 21));
        assert!(format_impact_text(&excluded).starts_with(
            "References for 'compute' (9 total across 3 files, 21 filtered out):\napp/routing.py (5)"
        ));

        assert_eq!(filter(&["app/", "tests"], &["*utils*"]).total_count, 19);
        assert_eq!(files(&filter(&["**/routing.py"], &[])).len(), 1);

        let none = filter(&["missing/"], &[]);
        assert_eq!(
            format_impact_text(&none),
            "No references to 'compute' match the filters (30 in other files)."
        );
    }

    #[test]
    fn notes_follow_the_references() {
        let mut summary = summarize(&sample(), &ImpactOptions::default());
        summary.notes.push("tests are missing".to_string());
        assert!(format_impact_text(&summary).ends_with("\nNote: tests are missing"));
        summary.indexing = true;
        let end = format!("\nNote: tests are missing\n{INDEXING_WARNING}");
        assert!(format_impact_text(&summary).ends_with(&end));

        let mut empty = summarize(&json!([]), &ImpactOptions::default());
        empty.notes = summary.notes;
        assert_eq!(
            format_impact_text(&empty),
            "No references found for 'compute'.\nNote: tests are missing"
        );
        assert_eq!(json!(empty)["notes"], json!(["tests are missing"]));
    }

    #[test]
    fn incomplete_results_are_marked() {
        let mut summary = summarize(&json!([]), &ImpactOptions::default());
        assert_eq!(
            format_impact_text(&summary),
            "No references found for 'compute'."
        );
        summary.indexing = true;
        assert_eq!(
            format_impact_text(&summary),
            format!("No references to 'compute' found yet.\n{INDEXING_WARNING}")
        );

        let mut partial = summarize(&sample(), &ImpactOptions::default());
        partial.indexing = true;
        assert!(format_impact_text(&partial).ends_with(INDEXING_WARNING));
    }
}
