use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::Result;
use crate::lsp::encoding::Position;
use crate::lsp::uri::uri_to_path;
use crate::tools::{
    confine_symbol_query, finish_report, format_uri_display, is_indexing, resolved_symbol,
    SourceLines, ToolBackend,
};

/// Normalized definition location returned by `context`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefinitionLocation {
    pub uri: String,
    pub path: String,
    /// 1-based start line.
    pub line: u32,
    /// 1-based start column.
    pub column: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}

/// Compact context report returned by `fastlsp context` and MCP `context`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextSummary {
    pub symbol: String,
    pub origin_uri: String,
    pub origin_position: Position,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hover: Option<String>,
    pub definitions: Vec<DefinitionLocation>,
    /// The server had not loaded the project yet.
    #[serde(default)]
    pub indexing: bool,
}

/// Executes `context`: the daemon locates `symbol` with `src/lsp/fuzzy.rs` and requests its
/// LSP `hover` and `definition`.
pub async fn execute_context(
    backend: &ToolBackend,
    file: &Path,
    symbol: &str,
    line_hint: Option<u32>,
) -> Result<ContextSummary> {
    let (abs, workspace_root) = confine_symbol_query(file, symbol)?;

    let resp = backend
        .request(
            "lsp/context",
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
    let origin_uri = resp
        .get("uri")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let (symbol, origin_position) = resolved_symbol(&resp, symbol)?;

    let hover = extract_hover_text(resp.get("hover").unwrap_or(&Value::Null));
    let definitions = extract_definitions(
        resp.get("definition").unwrap_or(&Value::Null),
        &workspace_root,
        cwd.as_deref(),
    );

    Ok(ContextSummary {
        symbol,
        origin_uri,
        origin_position,
        hover,
        definitions,
        indexing: is_indexing(&resp),
    })
}

/// Extracts clean text from any LSP 3.17 `Hover` response shape.
pub fn extract_hover_text(hover_val: &Value) -> Option<String> {
    let contents = hover_val.get("contents")?;
    let raw = match contents {
        Value::String(s) => s.clone(),
        Value::Object(map) => {
            let val = map.get("value").and_then(Value::as_str)?;
            if let Some(lang) = map.get("language").and_then(Value::as_str) {
                format!("```{lang}\n{val}\n```")
            } else {
                val.to_string()
            }
        }
        Value::Array(items) => {
            let mut parts = Vec::new();
            for item in items {
                match item {
                    Value::String(s) => parts.push(s.clone()),
                    Value::Object(m) => {
                        if let Some(val) = m.get("value").and_then(Value::as_str) {
                            parts.push(val.to_string());
                        }
                    }
                    _ => {}
                }
            }
            parts.join("\n\n")
        }
        _ => return None,
    };

    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(truncate_chars(trimmed, 1500))
    }
}

/// Extracts normalized definition locations from LSP `Location | Location[] | LocationLink[]`.
/// Only those in `workspace_root` come with a preview.
pub fn extract_definitions(
    def_val: &Value,
    workspace_root: &Path,
    cwd: Option<&Path>,
) -> Vec<DefinitionLocation> {
    let mut out = Vec::new();
    let mut source = SourceLines::new(workspace_root);
    match def_val {
        Value::Object(_) => {
            if let Some(loc) = parse_definition_entry(def_val, cwd, &mut source) {
                out.push(loc);
            }
        }
        Value::Array(arr) => {
            for item in arr.iter().take(5) {
                if let Some(loc) = parse_definition_entry(item, cwd, &mut source) {
                    out.push(loc);
                }
            }
        }
        _ => {}
    }
    out
}

fn parse_definition_entry(
    val: &Value,
    cwd: Option<&Path>,
    source: &mut SourceLines,
) -> Option<DefinitionLocation> {
    let uri = val
        .get("uri")
        .or_else(|| val.get("targetUri"))
        .and_then(Value::as_str)?;
    let range = val
        .get("range")
        .or_else(|| val.get("targetSelectionRange"))
        .or_else(|| val.get("targetRange"))?;
    let start = range.get("start")?;
    let line0 = start.get("line").and_then(Value::as_u64)? as u32;
    let char0 = start.get("character").and_then(Value::as_u64)? as u32;

    let path = format_uri_display(uri, cwd);
    let preview = uri_to_path(uri)
        .ok()
        .and_then(|disk_path| format_definition_preview(source.lines(&disk_path), line0, 5));

    Some(DefinitionLocation {
        uri: uri.to_string(),
        path,
        line: line0 + 1,
        column: char0 + 1,
        preview,
    })
}

fn format_definition_preview(
    lines: &[String],
    start_line_0based: u32,
    max_lines: usize,
) -> Option<String> {
    let slice: Vec<String> = lines
        .iter()
        .enumerate()
        .skip(start_line_0based as usize)
        .take(max_lines)
        .map(|(idx, line)| format!("{:>4} | {line}", idx + 1))
        .collect();
    if slice.is_empty() {
        None
    } else {
        Some(slice.join("\n"))
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let prefix: String = text.chars().take(max_chars).collect();
    format!("{prefix}\n... (truncated)")
}

/// Formats `ContextSummary` into a compact, readable text block.
pub fn format_context_text(summary: &ContextSummary) -> String {
    let mut sections = Vec::new();
    sections.push(format!(
        "Symbol '{}' at L{}:{}:",
        summary.symbol,
        summary.origin_position.line + 1,
        summary.origin_position.character + 1
    ));

    if let Some(hover) = &summary.hover {
        sections.push(format!("Hover:\n{hover}"));
    } else {
        sections.push("Hover: (none)".to_string());
    }

    if summary.definitions.is_empty() {
        sections.push("Definition: (none)".to_string());
    } else {
        for def in &summary.definitions {
            let mut block = format!("Definition: {}:{}:{}", def.path, def.line, def.column);
            if let Some(preview) = &def.preview {
                block.push('\n');
                block.push_str(preview);
            }
            sections.push(block);
        }
    }

    finish_report(vec![sections.join("\n\n")], summary.indexing)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_markup_hover_and_location_link_definition() {
        let hover = json!({
            "contents": {
                "kind": "markdown",
                "value": "```rust\npub fn resolve_workspace(file_path: &Path) -> Result<WorkspaceKey>\n```"
            }
        });
        let text = extract_hover_text(&hover).unwrap();
        assert!(text.contains("resolve_workspace"));

        let def = json!([{
            "targetUri": "file:///repo/src/daemon/root.rs",
            "targetSelectionRange": {
                "start": { "line": 108, "character": 7 },
                "end": { "line": 108, "character": 24 }
            }
        }]);
        let locs = extract_definitions(&def, Path::new("/repo"), None);
        assert_eq!(locs.len(), 1);
        assert_eq!(locs[0].line, 109);
        assert_eq!(locs[0].column, 8);
    }
}
