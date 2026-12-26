use std::fs;
use std::path::{Path, PathBuf};

use crate::error::Result;
use crate::install::backup_path;

/// Start sentinel wrapping the reversible `fastlsp` behavioral rules block.
pub const RULES_START_MARKER: &str = "<!-- fastlsp:start -->";

/// End sentinel wrapping the reversible `fastlsp` behavioral rules block.
pub const RULES_END_MARKER: &str = "<!-- fastlsp:end -->";

/// Behavioral guidance block injected when `--with-rules` is enabled.
pub fn managed_rules_block() -> String {
    format!(
        "{RULES_START_MARKER}\n\
## Code Intelligence (fastlsp)\n\
\n\
Prefer `fastlsp` MCP tools over whole-project type-checks between edits and over broad text searches:\n\
- Use `check` after edits for the diagnostics of a file or directory (top 20, errors first). Only `status: complete` without errors means clean, and only for the scope it names. Repeat on `partial` or `stale`, and run the project's own checker on `unavailable` and before you finish.\n\
- Use `impact` before refactoring or renaming a symbol to inspect call sites and references.\n\
- Use `context` to inspect a symbol's type signature and definition without reading entire external files.\n\
- Use `outline` to inspect file structure and line ranges before reading large source files.\n\
{RULES_END_MARKER}"
    )
}

/// Outcome of modifying a client behavioral rules file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RulesAction {
    Created,
    Updated,
    Removed,
    Unchanged,
}

/// Detailed outcome of a rules file update, including an optional unified diff preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RulesUpdate {
    pub action: RulesAction,
    pub backup: Option<PathBuf>,
    pub diff: Option<String>,
}

/// Injects or updates the reversible `fastlsp` rules block inside `existing`.
pub fn inject_rules_block(existing: &str) -> (String, bool) {
    let block = managed_rules_block();

    if let (Some(start), Some(end_rel)) = (
        existing.find(RULES_START_MARKER),
        existing.find(RULES_END_MARKER),
    ) {
        if end_rel >= start {
            let end = end_rel + RULES_END_MARKER.len();
            let mut rebuilt = String::with_capacity(existing.len() + block.len());
            rebuilt.push_str(&existing[..start]);
            rebuilt.push_str(&block);
            rebuilt.push_str(&existing[end..]);
            let changed = rebuilt != existing;
            return (rebuilt, changed);
        }
    }

    if existing.trim().is_empty() {
        return (format!("{block}\n"), true);
    }

    let trimmed_end = existing.trim_end_matches(['\r', '\n']);
    let updated = format!("{trimmed_end}\n\n{block}\n");
    (updated, true)
}

/// Removes the reversible `fastlsp` rules block from `existing`, preserving all other content.
pub fn remove_rules_block(existing: &str) -> (String, bool) {
    let Some(start) = existing.find(RULES_START_MARKER) else {
        return (existing.to_string(), false);
    };
    let Some(end_start) = existing[start..].find(RULES_END_MARKER) else {
        return (existing.to_string(), false);
    };
    let end = start + end_start + RULES_END_MARKER.len();

    let before = existing[..start].trim_end_matches(['\r', '\n']);
    let after = existing[end..].trim_start_matches(['\r', '\n']);

    let rebuilt = match (before.is_empty(), after.is_empty()) {
        (true, true) => String::new(),
        (true, false) => format!("{after}\n"),
        (false, true) => format!("{before}\n"),
        (false, false) => format!("{before}\n\n{after}\n"),
    };

    (rebuilt, true)
}

/// Applies rules block injection or removal on disk, creating `<file>.fastlsp.bak`
/// before modifying any existing file (unless `dry_run` is true).
pub fn apply_rules_file(path: &Path, uninstall: bool, dry_run: bool) -> Result<RulesUpdate> {
    let existed = path.is_file();
    let original = if existed {
        fs::read_to_string(path)?
    } else {
        if uninstall {
            return Ok(RulesUpdate {
                action: RulesAction::Unchanged,
                backup: None,
                diff: None,
            });
        }
        String::new()
    };

    let (updated, changed) = if uninstall {
        remove_rules_block(&original)
    } else {
        inject_rules_block(&original)
    };

    if !changed {
        return Ok(RulesUpdate {
            action: RulesAction::Unchanged,
            backup: None,
            diff: None,
        });
    }

    let action = if uninstall {
        RulesAction::Removed
    } else if existed {
        RulesAction::Updated
    } else {
        RulesAction::Created
    };

    let planned_backup = if existed {
        Some(backup_path(path))
    } else {
        None
    };

    let diff = Some(crate::install::render_unified_diff(
        path, existed, &original, &updated,
    ));

    if dry_run {
        return Ok(RulesUpdate {
            action,
            backup: planned_backup,
            diff,
        });
    }

    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    if let Some(ref bak) = planned_backup {
        fs::copy(path, bak)?;
    }

    fs::write(path, updated)?;
    Ok(RulesUpdate {
        action,
        backup: planned_backup,
        diff,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_block_inject_is_idempotent_and_cleanly_reversible() {
        let user_notes = "# Team Conventions\n\nAlways run unit tests.\n";
        let (injected, changed1) = inject_rules_block(user_notes);
        assert!(changed1);
        assert!(injected.contains(RULES_START_MARKER));
        assert!(injected.contains(RULES_END_MARKER));
        assert!(injected.contains("Always run unit tests."));

        // Second injection must be a no-op
        let (re_injected, changed2) = inject_rules_block(&injected);
        assert!(!changed2);
        assert_eq!(re_injected, injected);

        // Removal restores original user notes cleanly
        let (removed, did_remove) = remove_rules_block(&injected);
        assert!(did_remove);
        assert!(!removed.contains(RULES_START_MARKER));
        assert!(!removed.contains(RULES_END_MARKER));
        assert_eq!(removed, user_notes);
    }
}
