//! Edits the files of other programs so that uninstalling gives back what was there before.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::error::Result;
use crate::install::render_unified_diff;

/// Backups of one file. Only a file that changes between installations gets more than one.
const MAX_BACKUPS: usize = 1000;

/// Result status of a single file modification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigAction {
    Created,
    Updated,
    /// The own entry is gone, and changes made since the installation are kept.
    Removed,
    /// The file has the same bytes as before the installation, or is gone if there was none.
    Restored,
    Unchanged,
}

/// Detailed outcome of a file update, including a unified diff preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigUpdate {
    pub action: ConfigAction,
    /// Where the earlier content of the file is kept.
    pub backup: Option<PathBuf>,
    pub diff: Option<String>,
}

impl ConfigUpdate {
    fn unchanged() -> Self {
        Self {
            action: ConfigAction::Unchanged,
            backup: None,
            diff: None,
        }
    }
}

/// Returns the new text of a file and whether it differs.
type Edit = fn(&str) -> Result<(String, bool)>;

/// How something is added to the text of a file, and how it is taken out again.
pub struct FileEdit {
    pub add: Edit,
    pub remove: Edit,
}

/// Computes `<file>.fastlsp.bak` backup path for any target path (including dotfiles).
pub fn backup_path(path: &Path) -> PathBuf {
    numbered_backup_path(path, 0)
}

fn numbered_backup_path(path: &Path, number: usize) -> PathBuf {
    let mut name: OsString = path.as_os_str().to_os_string();
    name.push(".fastlsp.bak");
    if number > 0 {
        name.push(format!(".{number}"));
    }
    PathBuf::from(name)
}

/// Keeps what was written to a file that did not exist before. Without this record, a file that
/// the user has written with the same content could not be told from one to delete.
fn creation_record(path: &Path) -> PathBuf {
    let mut name: OsString = path.as_os_str().to_os_string();
    name.push(".fastlsp.created");
    PathBuf::from(name)
}

/// Applies `edit` to the file at `path`, or takes it back.
///
/// What was in the file is kept in a backup, and no backup is ever overwritten. If the file has
/// not been changed since the installation, uninstalling restores its original bytes, or deletes
/// it if the installation has created it. With `dry_run`, only returns what would happen.
pub fn apply_edit(
    path: &Path,
    edit: &FileEdit,
    uninstall: bool,
    dry_run: bool,
) -> Result<ConfigUpdate> {
    let existed = path.is_file();
    if !existed && uninstall {
        return Ok(ConfigUpdate::unchanged());
    }
    let current = if existed {
        fs::read_to_string(path)?
    } else {
        String::new()
    };
    let change = if uninstall { edit.remove } else { edit.add };
    let (updated, is_changed) = change(&current)?;
    if !is_changed {
        return Ok(ConfigUpdate::unchanged());
    }

    let record = creation_record(path);
    let created = fs::read_to_string(&record).ok();
    let is_as_created = existed && created.as_ref() == Some(&current);

    if uninstall {
        let original = match &created {
            Some(_) if is_as_created => Some(Original::Missing),
            // There is nothing to go back to, but the user has changed the file.
            Some(_) => None,
            None => find_original(path, &current, edit)?,
        };
        if let Some(original) = original {
            let (text, backup) = match original {
                Original::Missing => (None, None),
                Original::Backup {
                    text,
                    backup,
                    is_exact: true,
                } => (Some(text), Some(backup)),
                Original::Backup { text, .. } => {
                    (Some(text), Some(back_up(path, &current, dry_run)?))
                }
            };
            let diff = render_unified_diff(path, true, &current, text.as_deref().unwrap_or(""));
            if !dry_run {
                match &text {
                    Some(text) => fs::write(path, text)?,
                    None => {
                        fs::remove_file(path)?;
                        fs::remove_file(&record)?;
                    }
                }
            }
            return Ok(ConfigUpdate {
                action: ConfigAction::Restored,
                backup,
                diff: Some(diff),
            });
        }
    }

    let action = match (uninstall, existed) {
        (true, _) => ConfigAction::Removed,
        (false, true) => ConfigAction::Updated,
        (false, false) => ConfigAction::Created,
    };
    let backup = if existed {
        Some(back_up(path, &current, dry_run)?)
    } else {
        None
    };
    let diff = render_unified_diff(path, existed, &current, &updated);
    if !dry_run {
        if let Some(parent) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        if !uninstall && (!existed || is_as_created) {
            fs::write(&record, &updated)?;
        } else if created.is_some() {
            // The file has become one of the user.
            fs::remove_file(&record)?;
        }
        fs::write(path, updated)?;
    }
    Ok(ConfigUpdate {
        action,
        backup,
        diff: Some(diff),
    })
}

enum Original {
    /// There was no file.
    Missing,
    Backup {
        text: String,
        backup: PathBuf,
        /// The file is exactly what the current version makes of `text`.
        is_exact: bool,
    },
}

/// Finds out what `path` contained before the installation, if nothing but that has changed it.
fn find_original(path: &Path, current: &str, edit: &FileEdit) -> Result<Option<Original>> {
    // An older version may have added something else, which then differs from what is added now.
    let (installed, _) = (edit.add)(current)?;
    let is_original = |text: &str| (edit.remove)(text).is_ok_and(|(_, has_edit)| !has_edit);
    // Only the latest one was there before this installation. Earlier ones may differ from it in
    // nothing but their format. Whoever cannot be read as text was never edited.
    let latest = backups(path)
        .filter_map(|(backup, text)| Some((backup, text.ok()?)))
        .filter(|(_, text)| is_original(text))
        .last();
    let Some((backup, text)) = latest else {
        return Ok(None);
    };
    let Ok((edited, _)) = (edit.add)(&text) else {
        return Ok(None);
    };
    Ok((edited == installed).then(|| Original::Backup {
        text,
        backup,
        is_exact: edited == current,
    }))
}

/// Returns the existing backups of `path` and what they contain.
fn backups(path: &Path) -> impl Iterator<Item = (PathBuf, io::Result<String>)> + '_ {
    (0..MAX_BACKUPS)
        .map(|number| numbered_backup_path(path, number))
        .take_while(|backup| fs::symlink_metadata(backup).is_ok())
        .map(|backup| {
            let text = fs::read_to_string(&backup);
            (backup, text)
        })
}

/// Keeps a copy of `path`, unless the latest backup is one, and returns where it is.
fn back_up(path: &Path, current: &str, dry_run: bool) -> Result<PathBuf> {
    let mut count = 0;
    let mut latest = None;
    for (backup, text) in backups(path) {
        latest = Some((backup, text));
        count += 1;
    }
    if let Some((backup, Ok(text))) = latest {
        if text == current {
            return Ok(backup);
        }
    }
    if count == MAX_BACKUPS {
        let reason = format!("too many backups of {}", path.display());
        return Err(io::Error::other(reason).into());
    }
    let backup = numbered_backup_path(path, count);
    if !dry_run {
        // Keeps the permissions, since the file may contain secrets.
        fs::copy(path, &backup)?;
    }
    Ok(backup)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::install::adapters::apply_client_config;
    use crate::install::rules::{apply_rules_file, managed_rules_block, RULES_START_MARKER};
    use crate::install::ClientTarget;

    type Apply = fn(&Path, bool) -> Result<ConfigUpdate>;

    const JSON: Apply =
        |path, uninstall| apply_client_config(ClientTarget::Claude, path, uninstall, false);
    const TOML: Apply =
        |path, uninstall| apply_client_config(ClientTarget::Codex, path, uninstall, false);
    const RULES: Apply = |path, uninstall| apply_rules_file(path, uninstall, false);

    /// Not how this program would format them: line ends, indentation, order and blank lines.
    const FILES: [(Apply, &str); 6] = [
        (JSON, "{\r\n\t\"z\": 1.0,\r\n\t\"a\": [1,2]}"),
        (
            JSON,
            "{\"mcpServers\":{\"other\":{\"command\":\"x\"}},\"b\":1e2}\n\n",
        ),
        (JSON, ""),
        (
            TOML,
            "# Mine\r\nmodel = 'x'   # why\r\n\r\n\r\n[mcp_servers]\r\n",
        ),
        (RULES, "# Rules\r\n\r\nBe nice.\r\n\r\n\r\n"),
        (RULES, "No newline at the end"),
    ];

    fn action(update: Result<ConfigUpdate>) -> ConfigAction {
        update.unwrap().action
    }

    #[test]
    fn uninstalling_restores_the_original_bytes() {
        for (apply, original) in FILES {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("file");
            fs::write(&path, original).unwrap();
            for _ in 0..2 {
                let installed = apply(&path, false).unwrap();
                assert_eq!(installed.action, ConfigAction::Updated);
                assert_eq!(installed.backup, Some(backup_path(&path)));
                assert_ne!(fs::read_to_string(&path).unwrap(), original);
                // Once more, as after an update.
                assert_eq!(action(apply(&path, false)), ConfigAction::Unchanged);

                assert_eq!(action(apply(&path, true)), ConfigAction::Restored);
                assert_eq!(fs::read_to_string(&path).unwrap(), original);
                assert_eq!(fs::read_to_string(backup_path(&path)).unwrap(), original);
                assert_eq!(action(apply(&path, true)), ConfigAction::Unchanged);
            }
            assert!(!numbered_backup_path(&path, 1).exists());
        }
    }

    #[test]
    fn files_that_did_not_exist_are_gone_again() {
        for apply in [JSON, TOML, RULES] {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("new/file");
            for _ in 0..2 {
                assert_eq!(action(apply(&path, false)), ConfigAction::Created);
                assert_eq!(action(apply(&path, true)), ConfigAction::Restored);
                assert!(!path.exists());
                assert!(!creation_record(&path).exists());
            }
            // The record does not outlast the file, which the user may write anew.
            apply(&path, false).unwrap();
            let own = format!("{}\n", fs::read_to_string(&path).unwrap());
            fs::write(&path, &own).unwrap();
            assert_eq!(action(apply(&path, true)), ConfigAction::Removed);
            assert!(path.exists() && !creation_record(&path).exists());
            assert_eq!(fs::read_to_string(backup_path(&path)).unwrap(), own);
        }
    }

    /// Uninstalling replaces the whole entry, with everything that the user has added to it.
    #[test]
    fn changed_entries_are_kept_in_a_backup() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("file");
        fs::write(&path, "{\"a\":1}").unwrap();
        JSON(&path, false).unwrap();
        let changed = fs::read_to_string(&path)
            .unwrap()
            .replace("\"fastlsp\",", "\"/opt/fastlsp\",");
        fs::write(&path, &changed).unwrap();
        let restored = JSON(&path, true).unwrap();
        assert_eq!(restored.action, ConfigAction::Restored);
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"a\":1}");
        let kept = restored.backup.unwrap();
        assert_eq!(fs::read_to_string(kept).unwrap(), changed);
    }

    /// The user has added the entry, so the file is no trace of an installation.
    #[test]
    fn files_that_were_not_created_here_are_never_deleted() {
        let custom =
            "{\"mcpServers\": {\"fastlsp\": {\"command\": \"/opt/fastlsp\", \"env\": {}}}}";
        let own = "[mcp_servers.fastlsp]\ncommand = \"fastlsp\"\nargs = [\"mcp\"]\n# Mine\n";
        let mut files = vec![(JSON, custom.to_string()), (TOML, own.to_string())];
        for apply in [JSON, TOML, RULES] {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("file");
            apply(&path, false).unwrap();
            files.push((apply, fs::read_to_string(&path).unwrap()));
        }
        for (apply, text) in files {
            for installed in [false, true] {
                let tmp = tempfile::tempdir().unwrap();
                let path = tmp.path().join("file");
                fs::write(&path, &text).unwrap();
                if installed {
                    apply(&path, false).unwrap();
                }
                assert_eq!(action(apply(&path, true)), ConfigAction::Removed, "{text}");
                assert!(!fs::read_to_string(&path).unwrap().contains("fastlsp"));
                assert_eq!(fs::read_to_string(backup_path(&path)).unwrap(), text);
            }
        }
    }

    #[test]
    fn the_latest_original_is_restored() {
        let originals = ["{\"a\":1}", "{\n  \"a\": 1\n}", "{ \"a\": 1 }", "{\"a\":1}"];
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("file");
        for original in originals {
            fs::write(&path, original).unwrap();
            JSON(&path, false).unwrap();
            assert_eq!(action(JSON(&path, true)), ConfigAction::Restored);
            assert_eq!(fs::read_to_string(&path).unwrap(), original);
        }
        // Without a file, there is nothing to restore.
        fs::remove_file(&path).unwrap();
        JSON(&path, false).unwrap();
        assert_eq!(action(JSON(&path, true)), ConfigAction::Restored);
        assert!(!path.exists());
    }

    #[test]
    fn later_changes_survive_and_backups_are_never_overwritten() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("file");
        fs::write(&path, "{\"first\": 1}").unwrap();
        JSON(&path, false).unwrap();
        let edited = fs::read_to_string(&path).unwrap().replace('1', "2");
        fs::write(&path, &edited).unwrap();

        let removed = JSON(&path, true).unwrap();
        assert_eq!(removed.action, ConfigAction::Removed);
        assert_eq!(removed.backup, Some(numbered_backup_path(&path, 1)));
        let left = fs::read_to_string(&path).unwrap();
        assert!(
            left.contains("\"first\": 2") && !left.contains("fastlsp"),
            "{left}"
        );
        let kept = |number| fs::read_to_string(numbered_backup_path(&path, number)).unwrap();
        assert_eq!((kept(0), kept(1)), ("{\"first\": 1}".to_string(), edited));

        // What was there before this installation counts, not before the first one.
        fs::write(&path, "{\"third\":  3}").unwrap();
        JSON(&path, false).unwrap();
        assert_eq!(kept(2), "{\"third\":  3}");
        assert_eq!(action(JSON(&path, true)), ConfigAction::Restored);
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"third\":  3}");
        assert_eq!(kept(0), "{\"first\": 1}");
    }

    #[test]
    fn entries_of_an_older_version_are_replaced_and_taken_out() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("file");
        let original = "# Rules\r\n";
        fs::write(&path, original).unwrap();
        RULES(&path, false).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let old_block = format!("{RULES_START_MARKER}\nold\n<!-- fastlsp:end -->");
        fs::write(&path, text.replace(&managed_rules_block(), &old_block)).unwrap();

        // Uninstalled by a newer version, and after an installation by one.
        for update in [false, true] {
            let before = fs::read_to_string(&path).unwrap();
            if update {
                RULES(&path, false).unwrap();
            }
            assert_eq!(action(RULES(&path, true)), ConfigAction::Restored);
            assert_eq!(fs::read_to_string(&path).unwrap(), original);
            assert_eq!(fs::read_to_string(backup_path(&path)).unwrap(), original);
            fs::write(&path, before).unwrap();
        }
    }

    #[test]
    fn previews_change_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("file");
        fs::write(&path, "{ }").unwrap();
        let preview = |uninstall| apply_client_config(ClientTarget::Claude, &path, uninstall, true);
        let planned = preview(false).unwrap();
        assert_eq!(planned.backup, Some(backup_path(&path)));
        assert!(!backup_path(&path).exists());
        JSON(&path, false).unwrap();
        let installed = fs::read_to_string(&path).unwrap();
        assert_eq!(action(preview(true)), ConfigAction::Restored);
        assert_eq!(fs::read_to_string(&path).unwrap(), installed);
    }
}
