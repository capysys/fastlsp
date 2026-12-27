//! Path confinement and synchronization of requested files with their language server.

use std::path::{Path, PathBuf};

use super::session::{ClientContext, SessionLease};
use super::{lock, DaemonState};
use crate::daemon::files::read_source_text;
use crate::daemon::root::{
    confine_path_to_workspace, is_path_within_root, resolve_workspace, Language,
};
use crate::daemon::sync::{FileSnapshot, SyncAction};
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
    /// Ensures a language server session is warm for `file_path` and enforces strict workspace path
    /// confinement. Returns the canonical path as well.
    pub(super) async fn open_session(
        &self,
        file_path: &Path,
        workspace_root: &Path,
        client: &ClientContext,
    ) -> Result<(SessionLease, PathBuf)> {
        let canonical_file = match confine_path_to_workspace(file_path, workspace_root) {
            Err(err @ FastLspError::FileNotFound(_)) => {
                // The requested file is gone, and a server may still have it open.
                self.close_deleted_documents();
                return Err(err);
            }
            other => other?,
        };
        let workspace = resolve_workspace(&canonical_file)?;
        if !is_path_within_root(&canonical_file, &workspace.manifest_root) {
            return Err(FastLspError::SecurityPolicy(format!(
                "path '{}' resolves outside resolved workspace manifest root '{}'",
                file_path.display(),
                workspace.manifest_root.display()
            )));
        }

        let key = self.session_key(workspace, client).await?;
        let session = self.acquire_session(&key, client).await?;
        Ok((session, canonical_file))
    }

    /// Synchronizes `canonical_file`, other disk edits and watched file events.
    pub(super) async fn sync_file(
        session: SessionLease,
        canonical_file: PathBuf,
    ) -> Result<SyncedDocument> {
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
