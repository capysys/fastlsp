//! Path confinement and synchronization of requested files with their language server.

use std::fs;
use std::path::{Component, Path, PathBuf};

use super::session::SessionLease;
use super::{lock, DaemonState};
use crate::daemon::root::{
    confine_path_to_workspace, is_path_within_root, resolve_workspace, resolve_workspace_root,
    Language,
};
use crate::daemon::sync::{read_source_text, FileSnapshot, SyncAction};
use crate::error::{FastLspError, Result};

/// A document the language server has received, ready to be queried.
pub(super) struct SyncedDocument {
    /// Keeps the session from being evicted while the document is being queried.
    pub(super) session: SessionLease,
    pub(super) path: PathBuf,
    pub(super) uri: String,
    /// Content read while syncing, or `None` when the document was already up to date.
    text: Option<String>,
    pub(super) snapshot: FileSnapshot,
    /// Value of the edit counter after syncing.
    pub(super) edits: u64,
}

impl SyncedDocument {
    /// Returns the document content, reading the file only if syncing did not.
    pub(super) fn take_text(&mut self) -> Result<String> {
        match self.text.take() {
            Some(text) => Ok(text),
            None => read_source_text(&self.path),
        }
    }
}

impl DaemonState {
    /// Ensures a language server session is warm for `file_path`, enforces strict
    /// workspace path confinement, and synchronizes disk edits and watched file events.
    pub(super) async fn ensure_synced_file(
        &self,
        file_path: &Path,
        workspace_root: Option<&Path>,
        client_path: Option<&str>,
    ) -> Result<SyncedDocument> {
        let canonical_file = match confine_daemon_file_path(file_path, workspace_root) {
            Err(err @ FastLspError::FileNotFound(_)) => {
                // The requested file is gone, and a server may still have it open.
                self.close_deleted_documents();
                return Err(err);
            }
            other => other?,
        };
        let key = resolve_workspace(&canonical_file)?;
        if !is_path_within_root(&canonical_file, &key.manifest_root) {
            return Err(FastLspError::SecurityPolicy(format!(
                "path '{}' resolves outside resolved workspace manifest root '{}'",
                file_path.display(),
                key.manifest_root.display()
            )));
        }

        let session = self.acquire_session(&key, client_path).await?;
        let client = &session.client;

        let mut documents = session.documents.lock().await;
        session.send_watched_events(&mut documents).await?;
        session.reload_unread_files(&mut documents).await?;
        session.close_deleted(&mut documents).await?;
        session
            .update_other_documents(&mut documents, &canonical_file)
            .await?;

        // The session may cover several languages, so go by the file itself.
        let language = Language::from_path(&canonical_file)?;
        let pending = documents.diff_file(&canonical_file, language)?;
        for path in documents.excess_documents(&pending) {
            session.close_document(&mut documents, &path).await?;
        }
        let push_baseline = client.lock_diagnostics()?.revision();
        let uri = match &pending.action {
            SyncAction::Open {
                uri,
                language_id,
                version,
                text,
            } => {
                client.did_open(uri, language_id, *version, text).await?;
                uri.clone()
            }
            SyncAction::Change {
                uri,
                version,
                replaced_end,
                text,
            } => {
                client
                    .did_change(uri, *version, *replaced_end, text)
                    .await?;
                uri.clone()
            }
            SyncAction::Unchanged { uri, .. } => uri.clone(),
        };
        let snapshot = documents.commit(&pending, push_baseline);
        if let SyncAction::Change { uri, text, .. } = &pending.action {
            // Synced content always comes from disk. Without the save notification,
            // servers that run a compiler on save would keep reporting its old results.
            // Opening a document needs none: those servers run it once on startup anyway.
            client.did_save(uri, text).await?;
        }
        let edits = documents.edits();
        drop(documents);

        Ok(SyncedDocument {
            session,
            path: canonical_file,
            uri,
            text: pending.into_text(),
            snapshot,
            edits,
        })
    }

    /// Closes documents deleted from disk in every live session. Runs in the background so
    /// that the caller does not wait for sessions of other workspaces.
    fn close_deleted_documents(&self) {
        let sessions = lock(&self.pool).ready();
        for (_, session) in sessions {
            let logger = self.logger.clone();
            tokio::spawn(async move {
                let mut documents = session.documents.lock().await;
                if let Err(err) = session.close_deleted(&mut documents).await {
                    logger.warn(
                        "daemon:sync",
                        &format!("failed to close deleted documents: {err}"),
                    );
                }
            });
        }
    }
}

/// Validates and canonicalizes a daemon RPC file path, confining it against either the
/// caller-supplied `workspace_root` or the workspace enclosing the path's apparent parent.
pub fn confine_daemon_file_path(
    file_path: &Path,
    workspace_root: Option<&Path>,
) -> Result<PathBuf> {
    if let Some(root) = workspace_root {
        return confine_path_to_workspace(file_path, root);
    }

    if file_path
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(FastLspError::SecurityPolicy(format!(
            "path '{}' contains parent-directory traversal outside a declared workspace root",
            file_path.display()
        )));
    }

    if let Some(parent) = file_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if let Ok(apparent_root) = resolve_workspace_root(parent) {
            return confine_path_to_workspace(file_path, &apparent_root);
        }
    }

    fs::canonicalize(file_path).map_err(|err| FastLspError::file_access(file_path, err))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_file_confinement_rejects_traversal_and_outside_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(ws.join("src")).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let valid = ws.join("src").join("main.rs");
        fs::write(&valid, "fn main() {}").unwrap();
        let secret = outside.join("secret.rs");
        fs::write(&secret, "fn secret() {}").unwrap();

        let confined = confine_daemon_file_path(&valid, Some(&ws)).unwrap();
        assert_eq!(confined, fs::canonicalize(&valid).unwrap());

        let err_out = confine_daemon_file_path(&secret, Some(&ws)).unwrap_err();
        assert!(matches!(err_out, FastLspError::SecurityPolicy(_)));

        let err_rel =
            confine_daemon_file_path(Path::new("../../etc/passwd"), Some(&ws)).unwrap_err();
        assert!(matches!(err_rel, FastLspError::SecurityPolicy(_)));

        let err_no_root =
            confine_daemon_file_path(Path::new("../outside/secret.rs"), None).unwrap_err();
        assert!(matches!(err_no_root, FastLspError::SecurityPolicy(_)));
    }
}
