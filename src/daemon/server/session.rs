//! A single language server session and how it is started.

use std::collections::HashMap;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::Mutex as AsyncMutex;

use super::{lock, DaemonState};
use crate::daemon::registry::{
    load_repo_config, load_user_config, resolve_server, toolchain_id, SearchPath,
};
use crate::daemon::root::{
    cargo_workspace_root, resolve_workspace_root, GitHeadWatcher, Language, WorkspaceKey,
};
use crate::daemon::sync::{
    changed_files, is_relevant, is_tsserver_config, DocumentSyncState, FileChangeType, SyncAction,
    WatchedFileEvent, WorkspaceWatcher,
};
use crate::environment::ClientEnv;
use crate::error::{DaemonError, Result};
use crate::ipc::IpcRequest;
use crate::lsp::client::{ClientUse, LspClient};
use crate::lsp::readiness::QueryScope;
use crate::lsp::uri::path_to_uri;

/// Changed files compared with what the server knows before giving up on it.
const MAX_COMPARED_FILES: usize = 64;

/// Time for `tsserver` to notice an edited JSON file, such as `package.json`, with its own file
/// watchers. Until then, it answers for the old one, and it gives no sign of having noticed. This
/// is twice the time for which it puts off the reload itself.
const CONFIG_RELOAD_DELAY: Duration = Duration::from_millis(500);

/// How long it is remembered which tools a client uses. Until then, one that was installed or
/// removed in the meantime makes no difference.
const TOOLCHAIN_MAX_AGE: Duration = Duration::from_secs(60);

/// Number of remembered toolchains above which outdated ones are forgotten.
const MAX_REMEMBERED_TOOLCHAINS: usize = 256;

/// What a server depends on. Clients only share one if all of it is the same.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct SessionKey {
    workspace: WorkspaceKey,
    /// See [`toolchain_id`].
    toolchain: u64,
}

impl Deref for SessionKey {
    type Target = WorkspaceKey;

    fn deref(&self) -> &WorkspaceKey {
        &self.workspace
    }
}

/// What a request says about the process that sent it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct ClientContext {
    path: Option<String>,
    env: Option<ClientEnv>,
}

impl ClientContext {
    pub(super) fn of(request: &IpcRequest) -> Self {
        Self {
            path: request.client_path.clone(),
            env: request.client_env.clone(),
        }
    }

    pub(super) fn search_path(&self) -> SearchPath {
        SearchPath::from_env(self.path.as_deref()).with_env(self.env.clone())
    }
}

/// Toolchains found lately and when.
pub(super) type ToolchainIds = HashMap<(WorkspaceKey, ClientContext), (u64, Instant)>;

/// A running language server together with everything needed to keep it in sync.
///
/// Sessions are shared by concurrent requests. Only document synchronization takes a lock,
/// and only the one of the session concerned.
pub(super) struct WorkspaceSession {
    pub(super) client: Arc<LspClient>,
    pub(super) preset_id: String,
    pub(super) executable: PathBuf,
    watcher: Option<WorkspaceWatcher>,
    /// Records the branch the server was started on.
    git_head: Option<GitHeadWatcher>,
    /// Held while sending document notifications, so concurrent requests cannot reorder
    /// them or observe a version before the server has received it.
    pub(super) documents: AsyncMutex<DocumentSyncState>,
    /// When a JSON file of a TypeScript project was last seen to have changed.
    config_changed_at: Mutex<Option<Instant>>,
    /// Set once the server was told about a change that [`Self::is_config_outdated`] is about.
    config_outdated: AtomicBool,
}

/// Use of a session by one request. The session is not evicted until all of them are dropped.
pub(super) struct SessionLease {
    session: Arc<WorkspaceSession>,
    in_use: ClientUse,
}

impl SessionLease {
    /// Must only be called for a session in the pool while holding the lock of the pool.
    pub(super) fn new(session: &Arc<WorkspaceSession>) -> Self {
        Self {
            session: Arc::clone(session),
            in_use: session.client.begin_use(),
        }
    }

    pub(super) fn since(&self) -> Instant {
        self.in_use.since()
    }
}

impl Deref for SessionLease {
    type Target = WorkspaceSession;

    fn deref(&self) -> &WorkspaceSession {
        &self.session
    }
}

impl WorkspaceSession {
    /// Returns true while any request is using this session.
    pub(super) fn is_in_use(&self) -> bool {
        self.client.is_in_use()
    }

    /// Returns why this session can no longer be used, if that is the case.
    pub(super) fn stale_reason(&self) -> Option<String> {
        // Never serve results cached by a process that no longer exists.
        if !self.client.is_alive() {
            return Some("language server exited".to_string());
        }
        if self
            .watcher
            .as_ref()
            .is_some_and(WorkspaceWatcher::overflowed)
        {
            return Some("too many files changed to report them one by one".to_string());
        }
        if self.is_config_outdated() {
            return Some("the project configuration changed".to_string());
        }
        // Compare against the branch at startup without updating it, so that every
        // concurrent request notices the switch.
        let switch = self.git_head.clone()?.check_changed()?;
        Some(format!(
            "branch switched from {} to {}",
            switch.previous, switch.current
        ))
    }

    /// Tells the server about the files that changed since the last call.
    pub(super) async fn send_watched_events(
        &self,
        documents: &mut DocumentSyncState,
    ) -> Result<()> {
        let events: Vec<WatchedFileEvent> = self
            .watcher
            .iter()
            .flat_map(WorkspaceWatcher::drain_pending)
            .collect();
        if events.is_empty() {
            return Ok(());
        }
        let language = self.client.language();
        let has_config = events
            .iter()
            .any(|event| event.path.extension().is_some_and(|name| name == "json"));
        if has_config && matches!(language, Language::TypeScript | Language::JavaScript) {
            *lock(&self.config_changed_at) = Some(Instant::now());
            if events.iter().any(|event| is_tsserver_config(&event.path)) {
                self.config_outdated.store(true, Ordering::SeqCst);
            }
        }
        // The event of an edit that was already sent as a document may arrive late.
        let is_edit = events
            .iter()
            .any(|event| is_relevant(&event.path, language) && !documents.is_synced(&event.path));
        if self.client.capabilities().tsserver_requests {
            for event in &events {
                // It reliably notices on its own when a file is gone.
                if event.change_type != FileChangeType::Deleted
                    && is_relevant(&event.path, language)
                {
                    documents.note_unread(event.path.clone());
                }
            }
        }
        let changes: Vec<_> = events
            .into_iter()
            .map(|event| (event.uri, event.change_type))
            .collect();
        self.client.did_change_watched_files(&changes).await?;
        if is_edit {
            documents.note_edit();
        } else {
            documents.note_change();
        }
        Ok(())
    }

    /// Makes `tsserver` read changed files again that are not open.
    ///
    /// Its own file watchers are no substitute. On macOS, they ignore a change that leaves the time
    /// of modification as it was, and everywhere they may be later than the next request.
    pub(super) async fn reload_unread_files(
        &self,
        documents: &mut DocumentSyncState,
    ) -> Result<()> {
        // It answers nothing until it has loaded the project, which may take longer than a request
        // may. Until then, the files stay unread, so that no check is complete.
        for path in documents.unread_files() {
            if self.client.progress().is_loading(QueryScope::File) {
                break;
            }
            self.client.reload_file(&path_to_uri(&path)?).await?;
            documents.note_read(&path);
        }
        Ok(())
    }

    /// Returns true if `tsserver` may work with an old configuration for as long as it runs.
    ///
    /// It reads a file that `tsconfig.json` extends before it starts to watch it, and caches what
    /// it read even if projects are loaded again. If both files are written at the same time, it
    /// may keep an unfinished version, and says nothing about options that are missing or wrong.
    pub(super) fn is_config_outdated(&self) -> bool {
        let language = self.client.language();
        if !matches!(language, Language::TypeScript | Language::JavaScript) {
            return false;
        }
        let is_pending = |watcher: &WorkspaceWatcher| {
            let changes = watcher.relevant_changes(language);
            changes.iter().any(|path| is_tsserver_config(path))
        };
        self.config_outdated.load(Ordering::SeqCst) || self.watcher.as_ref().is_some_and(is_pending)
    }

    /// Waits until the server can be expected to know the current configuration of the project.
    pub(super) async fn wait_for_config_reload(&self) {
        let changed_at = *lock(&self.config_changed_at);
        if let Some(at) = changed_at {
            tokio::time::sleep_until((at + CONFIG_RELOAD_DELAY).into()).await;
        }
    }

    /// Returns true if changes of files that are not open are noticed.
    pub(super) fn watches_files(&self) -> bool {
        self.watcher.is_some()
    }

    /// Returns the files that changed without the server having been told yet, as far as they may
    /// affect diagnostics. `None` if there are too many to look at.
    pub(super) fn unsent_changes(&self, documents: &DocumentSyncState) -> Option<Vec<PathBuf>> {
        let Some(watcher) = &self.watcher else {
            return Some(Vec::new());
        };
        let mut changed = watcher.relevant_changes(self.client.language());
        if watcher.overflowed() || changed.len() > MAX_COMPARED_FILES {
            return None;
        }
        changed.retain(|path| !documents.is_synced(path));
        Some(changed)
    }

    /// Sends `didClose` for `path` and forgets the document and its diagnostics.
    pub(super) async fn close_document(
        &self,
        documents: &mut DocumentSyncState,
        path: &Path,
    ) -> Result<()> {
        let uri = path_to_uri(path)?;
        self.client.did_close(&uri).await?;
        documents.forget(path);
        if let Ok(mut store) = self.client.lock_diagnostics() {
            store.clear_uri(&uri);
        }
        Ok(())
    }

    /// Closes tracked documents that were deleted from disk.
    pub(super) async fn close_deleted(&self, documents: &mut DocumentSyncState) -> Result<()> {
        for path in documents.deleted_files() {
            self.close_document(documents, &path).await?;
            documents.note_edit();
        }
        Ok(())
    }

    /// Sends the new content of open documents other than `requested` that changed on disk.
    pub(super) async fn update_other_documents(
        &self,
        documents: &mut DocumentSyncState,
        requested: &Path,
    ) -> Result<()> {
        let others = documents.other_documents(requested);
        for path in run_blocking(move || Ok(changed_files(others))).await? {
            let language = Language::from_path(&path)?;
            let Ok(pending) = documents.diff_file(&path, language) else {
                // Deleted right now or no longer text. The server can read it from disk.
                self.close_document(documents, &path).await?;
                documents.note_edit();
                continue;
            };
            if let SyncAction::Change {
                uri,
                version,
                replaced_end,
                text,
            } = &pending.action
            {
                let push_baseline = self.client.lock_diagnostics()?.revision();
                self.client
                    .did_change(uri, *version, *replaced_end, text)
                    .await?;
                documents.note_edit();
                documents.commit(&pending, push_baseline);
                self.client.did_save(uri, text).await?;
            }
        }
        Ok(())
    }
}

impl DaemonState {
    /// Returns the key of the session for the requests of `client` in `workspace`.
    pub(super) async fn session_key(
        &self,
        workspace: WorkspaceKey,
        client: &ClientContext,
    ) -> Result<SessionKey> {
        let remembered = (workspace, client.clone());
        let known = lock(&self.toolchains).get(&remembered).copied();
        if let Some((toolchain, found_at)) = known {
            if found_at.elapsed() < TOOLCHAIN_MAX_AGE {
                let workspace = remembered.0;
                return Ok(SessionKey {
                    workspace,
                    toolchain,
                });
            }
        }
        let (workspace, search) = (remembered.0.clone(), client.search_path());
        let toolchain = run_blocking(move || {
            // A broken configuration is reported when a server is started.
            let global = load_user_config().unwrap_or_default();
            let (language, root) = (workspace.language, &workspace.manifest_root);
            Ok(toolchain_id(language, root, &global, &search))
        })
        .await?;
        let key = SessionKey {
            workspace: remembered.0.clone(),
            toolchain,
        };
        let mut toolchains = lock(&self.toolchains);
        if toolchains.len() >= MAX_REMEMBERED_TOOLCHAINS {
            toolchains.retain(|_, (_, found_at)| found_at.elapsed() < TOOLCHAIN_MAX_AGE);
        }
        toolchains.insert(remembered, (toolchain, Instant::now()));
        Ok(key)
    }

    pub(super) async fn start_session(
        &self,
        key: &SessionKey,
        client: &ClientContext,
    ) -> Result<WorkspaceSession> {
        // Reading configuration and probing for servers block, the latter even runs
        // `rust-analyzer --version`, so keep them away from the threads serving requests.
        let (language, root) = (key.language, key.manifest_root.clone());
        let search = client.search_path();
        let (resolved, git_head, (project_root, diagnostics_root)) = run_blocking(move || {
            let global_cfg = load_user_config()?;
            let repo_cfg = load_repo_config(&root, &global_cfg)?;
            let resolved =
                resolve_server(language, &root, &global_cfg, repo_cfg.as_ref(), &search)?;
            let roots = project_roots(language, &root)?;
            Ok((resolved, GitHeadWatcher::for_workspace(&root), roots))
        })
        .await?;
        self.logger.info(
            "daemon:session",
            &format!(
                "starting {} for {}: {} (found in {})",
                resolved.preset_id,
                key.manifest_root.display(),
                resolved.executable.display(),
                resolved.source.label()
            ),
        );

        // Watch from the start: files may change while the server is loading them. Setting
        // up the watcher walks the whole tree on some platforms.
        let watcher =
            tokio::task::spawn_blocking(move || WorkspaceWatcher::watch(&project_root).ok());
        // The server itself has to be started from a long-lived runtime thread, because
        // Linux ties its life to the thread that spawned it.
        let client = LspClient::spawn_and_initialize(
            &resolved,
            &key.manifest_root,
            &diagnostics_root,
            key.language,
            self.config.hang_limit(),
            self.logger.clone(),
        )
        .await?;
        if lock(&self.pool).hung.remove(key) {
            client.allow_more_time();
        }

        Ok(WorkspaceSession {
            client: Arc::new(client),
            preset_id: resolved.preset_id,
            executable: resolved.executable,
            watcher: watcher.await.unwrap_or_default(),
            git_head,
            config_changed_at: Mutex::new(None),
            config_outdated: AtomicBool::new(false),
            documents: AsyncMutex::new(DocumentSyncState::with_max_open(
                self.config.max_open_documents,
            )),
        })
    }
}

/// Returns the directory of the project that a server for `language` loads when it is started in
/// `manifest_root`, and the directory whose files count as part of the workspace.
fn project_roots(language: Language, manifest_root: &Path) -> Result<(PathBuf, PathBuf)> {
    let project_root = match language {
        // The server loads all packages of the workspace, wherever it is started.
        Language::Rust => cargo_workspace_root(manifest_root),
        _ => manifest_root.to_path_buf(),
    };
    // The checkout around the project, or else the project itself. Looking for it from a package
    // would end there outside of git, and leave out the other packages.
    let diagnostics_root = resolve_workspace_root(&project_root)?;
    Ok((project_root, diagnostics_root))
}

/// Runs blocking file system or process work on the thread pool meant for it.
pub(super) async fn run_blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(DaemonError::BackgroundTask)?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn cargo_workspaces_are_one_project_with_and_without_git() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let workspace = root.join("workspace");
        let package = workspace.join("a");
        fs::create_dir_all(&package).unwrap();
        fs::write(
            workspace.join("Cargo.toml"),
            "[workspace]\nmembers = [\"a\"]\n",
        )
        .unwrap();
        fs::write(package.join("Cargo.toml"), "[package]\nname = \"a\"\n").unwrap();

        let roots = |language| project_roots(language, &package).unwrap();
        assert_eq!(
            roots(Language::Rust),
            (workspace.clone(), workspace.clone())
        );
        assert_eq!(roots(Language::Python), (package.clone(), package.clone()));

        fs::create_dir(root.join(".git")).unwrap();
        assert_eq!(roots(Language::Rust), (workspace.clone(), root.clone()));
        assert_eq!(roots(Language::Python), (package.clone(), root.clone()));
    }
}
