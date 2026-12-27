use std::path::Path;

use serde_json::{json, Map, Value};
use toml_edit::{Array, DocumentMut, Item, Table, Value as TomlValue};

use crate::error::{FastLspError, Result};
use crate::install::files::{apply_edit, FileEdit};
use crate::install::{ClientTarget, PrintConfigFormat};

pub use crate::install::files::{ConfigAction, ConfigUpdate};

/// Renders a ready-to-paste MCP server snippet in JSON or TOML format.
pub fn render_config_snippet(format: PrintConfigFormat) -> String {
    match format {
        PrintConfigFormat::Json => serde_json::to_string_pretty(&json!({
            "mcpServers": {
                "fastlsp": {
                    "command": "fastlsp",
                    "args": ["mcp"]
                }
            }
        }))
        .unwrap_or_default(),
        PrintConfigFormat::Toml => {
            "[mcp_servers.fastlsp]\ncommand = \"fastlsp\"\nargs = [\"mcp\"]\n".to_string()
        }
    }
}

/// Adds `fastlsp` to a client's config file, or removes it. See [`apply_edit`].
pub fn apply_client_config(
    client: ClientTarget,
    path: &Path,
    uninstall: bool,
    dry_run: bool,
) -> Result<ConfigUpdate> {
    let edit = match client {
        ClientTarget::Codex => FileEdit {
            add: upsert_codex_toml,
            remove: remove_codex_toml,
        },
        ClientTarget::Claude | ClientTarget::Antigravity => FileEdit {
            add: upsert_mcp_servers_json,
            remove: remove_mcp_servers_json,
        },
    };
    apply_edit(path, &edit, uninstall, dry_run)
}

/// Losslessly inserts or updates `[mcp_servers.fastlsp]` in a TOML document using
/// `toml_edit`, preserving all existing user comments, ordering, and formatting.
pub fn upsert_codex_toml(raw: &str) -> Result<(String, bool)> {
    let mut doc = if raw.trim().is_empty() {
        DocumentMut::new()
    } else {
        raw.parse::<DocumentMut>()
            .map_err(|e| FastLspError::Config(format!("failed to parse TOML config: {e}")))?
    };

    if !doc.contains_key("mcp_servers") {
        let mut servers = Table::new();
        servers.set_implicit(true);
        doc["mcp_servers"] = Item::Table(servers);
    }

    let servers_tbl = doc["mcp_servers"].as_table_mut().ok_or_else(|| {
        FastLspError::Config("expected [mcp_servers] to be a TOML table".to_string())
    })?;

    let mut fastlsp_tbl = servers_tbl
        .get("fastlsp")
        .and_then(Item::as_table)
        .cloned()
        .unwrap_or_else(Table::new);

    let mut args = Array::new();
    args.push("mcp");

    fastlsp_tbl["command"] = toml_edit::value("fastlsp");
    fastlsp_tbl["args"] = toml_edit::value(TomlValue::Array(args));
    servers_tbl["fastlsp"] = Item::Table(fastlsp_tbl);

    let rendered = doc.to_string();
    let changed = rendered != raw;
    Ok((rendered, changed))
}

/// Losslessly removes `[mcp_servers.fastlsp]` from a TOML document while preserving
/// all other tables and user comments.
pub fn remove_codex_toml(raw: &str) -> Result<(String, bool)> {
    if raw.trim().is_empty() {
        return Ok((raw.to_string(), false));
    }
    let mut doc = raw
        .parse::<DocumentMut>()
        .map_err(|e| FastLspError::Config(format!("failed to parse TOML config: {e}")))?;

    let mut removed = false;
    let mut servers_empty = false;
    if let Some(servers_tbl) = doc.get_mut("mcp_servers").and_then(Item::as_table_mut) {
        if servers_tbl.remove("fastlsp").is_some() {
            removed = true;
        }
        servers_empty = servers_tbl.is_empty();
    }

    if removed && servers_empty {
        doc.remove("mcp_servers");
    }

    if !removed {
        return Ok((raw.to_string(), false));
    }

    Ok((doc.to_string(), true))
}

/// Surgically merges `mcpServers.fastlsp` into a JSON object while preserving
/// every other top-level key and existing MCP server entry.
pub fn upsert_mcp_servers_json(raw: &str) -> Result<(String, bool)> {
    let mut root: Value = if raw.trim().is_empty() {
        Value::Object(Map::new())
    } else {
        serde_json::from_str(raw)
            .map_err(|e| FastLspError::Config(format!("failed to parse JSON config: {e}")))?
    };

    let root_obj = root.as_object_mut().ok_or_else(|| {
        FastLspError::Config("expected top-level JSON object in MCP config".to_string())
    })?;

    let servers_val = root_obj
        .entry("mcpServers".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let servers_obj = servers_val.as_object_mut().ok_or_else(|| {
        FastLspError::Config("expected 'mcpServers' to be a JSON object".to_string())
    })?;

    let desired = json!({
        "command": "fastlsp",
        "args": ["mcp"]
    });

    if servers_obj.get("fastlsp") == Some(&desired) {
        return Ok((raw.to_string(), false));
    }

    servers_obj.insert("fastlsp".to_string(), desired);
    let mut rendered = serde_json::to_string_pretty(&root)?;
    rendered.push('\n');
    Ok((rendered, true))
}

/// Surgically removes `mcpServers.fastlsp` from a JSON config while preserving all
/// other keys and MCP server entries.
pub fn remove_mcp_servers_json(raw: &str) -> Result<(String, bool)> {
    if raw.trim().is_empty() {
        return Ok((raw.to_string(), false));
    }

    let mut root: Value = serde_json::from_str(raw)
        .map_err(|e| FastLspError::Config(format!("failed to parse JSON config: {e}")))?;

    let Some(root_obj) = root.as_object_mut() else {
        return Ok((raw.to_string(), false));
    };

    let Some(servers_obj) = root_obj
        .get_mut("mcpServers")
        .and_then(Value::as_object_mut)
    else {
        return Ok((raw.to_string(), false));
    };

    if servers_obj.shift_remove("fastlsp").is_none() {
        return Ok((raw.to_string(), false));
    }

    let mut rendered = serde_json::to_string_pretty(&root)?;
    rendered.push('\n');
    Ok((rendered, true))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toml_upsert_and_remove_preserves_user_comments() {
        let original = "\
# User personal settings
model = \"default\" # inline user comment

[profiles.fast]
# Keep profile comment
timeout = 30
";
        let (installed, changed) = upsert_codex_toml(original).unwrap();
        assert!(changed);
        assert!(installed.contains("# User personal settings"));
        assert!(installed.contains("# inline user comment"));
        assert!(installed.contains("# Keep profile comment"));
        assert!(installed.contains("[mcp_servers.fastlsp]"));
        assert!(installed.contains("command = \"fastlsp\""));

        let (removed, did_remove) = remove_codex_toml(&installed).unwrap();
        assert!(did_remove);
        assert!(removed.contains("# User personal settings"));
        assert!(removed.contains("# inline user comment"));
        assert!(removed.contains("# Keep profile comment"));
        assert!(!removed.contains("fastlsp"));
    }

    #[test]
    fn json_merge_and_remove_preserves_unrelated_keys() {
        let original = r#"{
  "theme": "dark",
  "mcpServers": {
    "other": {
      "command": "other-mcp",
      "args": []
    }
  },
  "autoUpdates": false
}
"#;
        let (installed, changed) = upsert_mcp_servers_json(original).unwrap();
        assert!(changed);
        let parsed: Value = serde_json::from_str(&installed).unwrap();
        assert_eq!(parsed["theme"], "dark");
        assert_eq!(parsed["mcpServers"]["other"]["command"], "other-mcp");
        assert_eq!(parsed["mcpServers"]["fastlsp"]["command"], "fastlsp");
        assert_eq!(parsed["mcpServers"]["fastlsp"]["args"], json!(["mcp"]));

        let (removed, did_remove) = remove_mcp_servers_json(&installed).unwrap();
        assert!(did_remove);
        let parsed_after: Value = serde_json::from_str(&removed).unwrap();
        assert_eq!(parsed_after["theme"], "dark");
        assert_eq!(parsed_after["mcpServers"]["other"]["command"], "other-mcp");
        assert!(parsed_after["mcpServers"].get("fastlsp").is_none());
        assert_eq!(removed, original);
    }
}
