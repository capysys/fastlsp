use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::daemon::files::read_source_text;
use crate::daemon::listing::{Entry, Gone, Listing};
use crate::daemon::root::{
    is_linked_worktree, is_source_in_output, leads_off_disk, off_disk_error, Language,
};
use crate::error::{FastLspError, Result};
use crate::lsp::encoding::Position;
use crate::lsp::uri::path_to_uri;

/// Default maximum number of documents kept open in one language server.
pub const DEFAULT_MAX_OPEN_DOCUMENTS: usize = 128;

/// Maximum number of distinct changed paths remembered between two requests.
pub const MAX_PENDING_WATCHED_PATHS: usize = 8192;

/// Identifies the content of a file.
///
/// The time of modification does not: some file systems only know full seconds, and tools restore
/// it. Together with an edit that keeps the size, a change would go unnoticed for good.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentId {
    hash: u64,
    size: usize,
}

impl ContentId {
    pub fn of(text: &str) -> Self {
        let mut hasher = DefaultHasher::new();
        text.hash(&mut hasher);
        Self {
            hash: hasher.finish(),
            size: text.len(),
        }
    }

    /// Returns `None` if there is no source text at `path`.
    pub fn of_file(path: &Path) -> Option<Self> {
        match read_source_text(path) {
            Ok(text) => Some(Self::of(&text)),
            // Different from anything that was read, and still different after most edits.
            Err(FastLspError::FileTooLarge { .. }) => {
                let metadata = fs::metadata(path).ok()?;
                let mut hasher = DefaultHasher::new();
                metadata.modified().ok().hash(&mut hasher);
                Some(Self {
                    hash: hasher.finish(),
                    size: usize::try_from(metadata.len()).unwrap_or(usize::MAX),
                })
            }
            Err(_) => None,
        }
    }
}

/// LSP `FileChangeType` numeric codes for `workspace/didChangeWatchedFiles`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum FileChangeType {
    Created = 1,
    Changed = 2,
    Deleted = 3,
}

/// Normalized watched-file event forwarded to an active language server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchedFileEvent {
    pub path: PathBuf,
    pub uri: String,
    pub change_type: FileChangeType,
}

/// Snapshot of a tracked document's content and LSP document version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileSnapshot {
    pub content: ContentId,
    /// Where that content ends.
    pub end: Position,
    pub version: i32,
    /// Diagnostics store revision observed just before this version was sent.
    pub push_baseline: u64,
    /// When this version was sent to the language server.
    pub sent_at: Instant,
}

/// Action required to bring a language server's view of a file up to date with disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncAction {
    Open {
        uri: String,
        language_id: String,
        version: i32,
        text: String,
    },
    Change {
        uri: String,
        version: i32,
        /// Where the content ends that `text` replaces.
        replaced_end: Position,
        text: String,
    },
    Unchanged {
        uri: String,
        version: i32,
    },
}

/// A computed `SyncAction` plus what to record once it has been sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingSync {
    pub action: SyncAction,
    path: PathBuf,
    content: ContentId,
    end: Position,
}

impl PendingSync {
    /// Returns the file content if it was sent, or `None` when the document was unchanged.
    pub fn into_text(self) -> Option<String> {
        match self.action {
            SyncAction::Open { text, .. } | SyncAction::Change { text, .. } => Some(text),
            SyncAction::Unchanged { .. } => None,
        }
    }
}

#[derive(Debug)]
struct TrackedDocument {
    snapshot: FileSnapshot,
    /// Value of the change counter when this version was sent.
    seen_changes: u64,
    /// Value of the use counter when the document was last requested.
    last_used: u64,
}

/// Tracks the content of open documents so the daemon emits `textDocument/didOpen` or
/// `textDocument/didChange` only when needed.
///
/// `diff_file` never changes the tracked state. Callers send the returned action and
/// then `commit` it, so content the server never received is not recorded as synced.
///
/// At most `max_open` documents should stay open. Before opening another one, callers
/// close and `forget` the documents returned by `excess_documents`.
#[derive(Debug)]
pub struct DocumentSyncState {
    documents: HashMap<PathBuf, TrackedDocument>,
    max_open: usize,
    uses: u64,
    /// Number of times the server was told about changes of other files.
    changes: u64,
    /// How many of these may affect diagnostics.
    edits: u64,
    /// Changed files that are not open and that `tsserver` has not read again yet.
    unread: BTreeSet<PathBuf>,
}

impl Default for DocumentSyncState {
    fn default() -> Self {
        Self::with_max_open(DEFAULT_MAX_OPEN_DOCUMENTS)
    }
}

impl DocumentSyncState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_max_open(max_open: usize) -> Self {
        Self {
            documents: HashMap::new(),
            max_open: max_open.max(1),
            uses: 0,
            changes: 0,
            edits: 0,
            unread: BTreeSet::new(),
        }
    }

    /// Computes whether `path` needs `didOpen`, `didChange`, or is already synced.
    ///
    /// The file is read once: new content travels in the returned action.
    pub fn diff_file(&self, path: &Path, language: Language) -> Result<PendingSync> {
        if leads_off_disk(path, path) {
            return Err(off_disk_error(path));
        }
        let path = fs::canonicalize(path)?;
        let text = read_source_text(&path)?;
        let content = ContentId::of(&text);
        let end = Position::end_of(&text);
        let uri = path_to_uri(&path)?;

        let tracked = self.documents.get(&path);
        // These servers only report on a new version of a document for certain. Without one,
        // there is no telling their old report from one that takes other files into account.
        let outdated = matches!(language, Language::Python | Language::Go)
            && tracked.is_some_and(|doc| doc.seen_changes != self.changes);
        let action = match tracked.map(|doc| doc.snapshot) {
            Some(prev) if prev.content == content && !outdated => SyncAction::Unchanged {
                uri,
                version: prev.version,
            },
            Some(prev) => SyncAction::Change {
                uri,
                version: prev.version.saturating_add(1),
                replaced_end: prev.end,
                text,
            },
            None => SyncAction::Open {
                uri,
                language_id: language.lsp_language_id(&path).to_string(),
                version: 1,
                text,
            },
        };

        Ok(PendingSync {
            action,
            path,
            content,
            end,
        })
    }

    /// Records `pending` after its action was delivered and returns the current snapshot.
    /// `push_baseline` is the diagnostics store revision read before sending.
    pub fn commit(&mut self, pending: &PendingSync, push_baseline: u64) -> FileSnapshot {
        self.uses += 1;
        let version = match pending.action {
            SyncAction::Open { version, .. } | SyncAction::Change { version, .. } => version,
            SyncAction::Unchanged { version, .. } => {
                if let Some(existing) = self.documents.get_mut(&pending.path) {
                    existing.last_used = self.uses;
                    return existing.snapshot;
                }
                version
            }
        };
        let snapshot = FileSnapshot {
            content: pending.content,
            end: pending.end,
            version,
            push_baseline,
            sent_at: Instant::now(),
        };
        let document = TrackedDocument {
            snapshot,
            seen_changes: self.changes,
            last_used: self.uses,
        };
        self.documents.insert(pending.path.clone(), document);
        snapshot
    }

    /// Records that the server was told about a change of a file other than the requested one.
    pub fn note_change(&mut self) {
        self.changes += 1;
    }

    /// Like [`Self::note_change`] for a change that may affect the diagnostics of any file.
    pub fn note_edit(&mut self) {
        self.note_change();
        self.edits += 1;
    }

    /// Number of calls of [`Self::note_edit`].
    pub fn edits(&self) -> u64 {
        self.edits
    }

    /// Remembers that the server has to read the file at `path` again.
    pub fn note_unread(&mut self, path: PathBuf) {
        self.unread.insert(path);
    }

    /// Returns true if the server may work with old content of files that are not open.
    pub fn has_unread(&self) -> bool {
        !self.unread.is_empty()
    }

    /// Returns the files for the server to read again. Open documents are left out, because their
    /// content is sent.
    pub fn unread_files(&mut self) -> Vec<PathBuf> {
        let documents = &self.documents;
        self.unread.retain(|path| !documents.contains_key(path));
        self.unread.iter().cloned().collect()
    }

    /// Records that the server has read the file at `path`.
    pub fn note_read(&mut self, path: &Path) {
        self.unread.remove(path);
    }

    /// Returns the open documents other than `requested` with the content the server has.
    pub fn other_documents(&self, requested: &Path) -> Vec<(PathBuf, ContentId)> {
        self.documents
            .iter()
            .filter(|(path, _)| *path != requested)
            .map(|(path, doc)| (path.clone(), doc.snapshot.content))
            .collect()
    }

    /// Returns true if the server has the content of the file at `path` as an open document.
    pub fn is_synced(&self, path: &Path) -> bool {
        self.documents
            .get(path)
            .is_some_and(|doc| ContentId::of_file(path) == Some(doc.snapshot.content))
    }

    /// Returns true if nothing was sent for the document at `path` since `snapshot`, and its file
    /// still has that content.
    pub fn is_current(&self, path: &Path, snapshot: &FileSnapshot) -> bool {
        // Another request may have synced a later edit, which this one knows nothing about.
        let is_latest = self
            .documents
            .get(path)
            .is_some_and(|doc| doc.snapshot == *snapshot);
        is_latest && self.is_synced(path)
    }

    /// Returns the least recently used documents to close so that `pending` can be sent
    /// without exceeding the limit. Empty unless `pending` opens a document.
    pub fn excess_documents(&self, pending: &PendingSync) -> Vec<PathBuf> {
        if !matches!(pending.action, SyncAction::Open { .. }) {
            return Vec::new();
        }
        let excess = (self.documents.len() + 1).saturating_sub(self.max_open);
        if excess == 0 {
            return Vec::new();
        }
        let mut by_use: Vec<_> = self
            .documents
            .iter()
            .map(|(path, doc)| (doc.last_used, path))
            .collect();
        by_use.sort_unstable();
        by_use
            .into_iter()
            .take(excess)
            .map(|(_, path)| path.clone())
            .collect()
    }

    /// Returns tracked documents that no longer exist on disk. This includes those that a link has
    /// replaced since, which may lead out of the workspace.
    pub fn deleted_files(&self) -> Vec<PathBuf> {
        let is_deleted = |path: &Path| {
            leads_off_disk(path, path)
                || match fs::canonicalize(path) {
                    Ok(current) => current != path,
                    Err(err) => err.kind() == std::io::ErrorKind::NotFound,
                }
        };
        self.documents
            .keys()
            .filter(|path| is_deleted(path))
            .cloned()
            .collect()
    }

    /// Stops tracking `path`, so a later sync opens it again.
    pub fn forget(&mut self, path: &Path) {
        self.documents.remove(path);
    }

    #[cfg(test)]
    fn tracked_count(&self) -> usize {
        self.documents.len()
    }
}

/// Returns the files that no longer have the given content. Reads all of them.
pub fn changed_files(files: Vec<(PathBuf, ContentId)>) -> Vec<PathBuf> {
    files
        .into_iter()
        .filter(|(path, content)| ContentId::of_file(path) != Some(*content))
        .map(|(path, _)| path)
        .collect()
}

/// Bounded set of changed paths, keeping one net change per path.
#[derive(Debug)]
struct PendingChanges {
    by_path: BTreeMap<PathBuf, NetChange>,
    capacity: usize,
    overflowed: bool,
}

#[derive(Debug, Clone, Copy)]
struct NetChange {
    /// The first event was a creation, so the path is new since the last drain.
    is_new: bool,
    /// The latest event was a deletion.
    is_gone: bool,
}

impl NetChange {
    fn change_type(self) -> FileChangeType {
        match (self.is_new, self.is_gone) {
            // Reported even for a new path: some platforms announce replacing an existing
            // file as a creation, and deleting an unknown file is harmless.
            (_, true) => FileChangeType::Deleted,
            (true, false) => FileChangeType::Created,
            (false, false) => FileChangeType::Changed,
        }
    }
}

impl PendingChanges {
    fn new(capacity: usize) -> Self {
        Self {
            by_path: BTreeMap::new(),
            capacity,
            overflowed: false,
        }
    }

    fn record(&mut self, path: PathBuf, change_type: FileChangeType) {
        if self.overflowed {
            return;
        }
        let is_gone = change_type == FileChangeType::Deleted;
        if let Some(change) = self.by_path.get_mut(&path) {
            change.is_gone = is_gone;
        } else if self.by_path.len() < self.capacity {
            let is_new = change_type == FileChangeType::Created;
            self.by_path.insert(path, NetChange { is_new, is_gone });
        } else {
            self.overflow();
        }
    }

    fn is_gone(&self, path: &Path) -> bool {
        self.by_path.get(path).is_some_and(|change| change.is_gone)
    }

    /// Records that some changes are not known.
    fn overflow(&mut self) {
        // An incomplete list is useless, so do not keep the memory either.
        self.overflowed = true;
        self.by_path = BTreeMap::new();
    }
}

/// Something that happened in a watched directory, as far as the operating system tells.
#[derive(Debug, PartialEq, Eq)]
pub enum DirectoryChange {
    /// Created, or moved here from elsewhere.
    Created(PathBuf),
    Changed(PathBuf),
    /// Deleted or moved away. If it was a directory, nothing is said about what was in it.
    Gone(PathBuf),
    /// Changes were not reported, or will not be from now on.
    Lost,
}

/// How long the answer to whether a directory is a linked worktree is reused.
const WORKTREE_CACHE_AGE: Duration = Duration::from_secs(1);

/// Number of files and directories above which the rest of a workspace is not listed. If anything
/// there is deleted, the language server has to load the workspace again.
const MAX_LISTED_PATHS: usize = 500_000;

/// Turns the changes in `root` into pending changes of files.
struct ChangeRecorder {
    root: PathBuf,
    pending: Arc<Mutex<PendingChanges>>,
    listing: Arc<Mutex<Listing>>,
    worktrees: HashMap<PathBuf, bool>,
    worktrees_read_at: Instant,
}

impl ChangeRecorder {
    fn on_change(&mut self, change: DirectoryChange) {
        match change {
            DirectoryChange::Created(path) => self.on_created(path),
            DirectoryChange::Changed(path) => {
                if !self.is_foreign(&path) && !is_output(&self.root, &path) {
                    lock(&self.pending).record(path, FileChangeType::Changed);
                }
            }
            DirectoryChange::Gone(path) => self.on_gone(path),
            DirectoryChange::Lost => lock(&self.pending).overflow(),
        }
    }

    fn on_created(&mut self, path: PathBuf) {
        if self.is_foreign(&path) {
            return;
        }
        match fs::symlink_metadata(&path).map(|found| found.file_type()) {
            Ok(kind) if !kind.is_dir() => {
                let entry = entry_for(&self.root, &path, kind);
                lock(&self.listing).add(&path, entry);
            }
            Ok(_) => {
                // The files in a directory that was moved here are not reported on their own.
                let pending = &self.pending;
                list_below(&self.root, &self.listing, &path, true, |file| {
                    let mut pending = lock(pending);
                    pending.record(file, FileChangeType::Created);
                    !pending.overflowed
                });
            }
            // Gone again, maybe with the directory it is in. The end of that will be reported, but
            // not that of the file.
            Err(_) => {
                let mut listing = lock(&self.listing);
                if listing.is_in_ignored(&path) {
                    return;
                }
                if is_output(&self.root, &path) {
                    listing.add_unseen_dir(&path);
                } else {
                    listing.add_unseen(&path);
                }
            }
        }
        if !is_output(&self.root, &path) {
            lock(&self.pending).record(path, FileChangeType::Created);
        }
    }

    fn on_gone(&mut self, path: PathBuf) {
        if self.is_foreign(&path) {
            return;
        }
        let gone = lock(&self.listing).remove(&path);
        let mut pending = lock(&self.pending);
        match gone {
            Gone::Ignored => return,
            Gone::Known(files) => {
                for file in files {
                    pending.record(file, FileChangeType::Deleted);
                }
            }
            // Some platforms report the end of a directory twice.
            Gone::Unknown if pending.is_gone(&path) => {}
            Gone::Unknown => pending.overflow(),
        }
        if !is_output(&self.root, &path) {
            pending.record(path, FileChangeType::Deleted);
        }
    }

    /// Returns true for what belongs to dependencies, tools or another worktree.
    fn is_foreign(&mut self, path: &Path) -> bool {
        if is_in_ignored_dir(&self.root, path) {
            return true;
        }
        if self.worktrees_read_at.elapsed() > WORKTREE_CACHE_AGE {
            self.worktrees.clear();
            self.worktrees_read_at = Instant::now();
        }
        let (root, worktrees, listing) = (&self.root, &mut self.worktrees, &self.listing);
        path.ancestors().take_while(|dir| dir != root).any(|dir| {
            if let Some(known) = worktrees.get(dir) {
                return *known;
            }
            let is_worktree = is_linked_worktree(dir);
            if is_worktree {
                // Its files are of no concern even while it is being deleted, `.git` first.
                lock(listing).ignore(dir);
            }
            // Files are not asked about again, and there are many of them.
            if dir != path {
                worktrees.insert(dir.to_path_buf(), is_worktree);
            }
            is_worktree
        })
    }
}

/// Lists `start` and everything below it, and calls `on_file` for the files that matter until it
/// returns false. If `is_new`, changes made since are reported as well.
fn list_below(
    root: &Path,
    listing: &Mutex<Listing>,
    start: &Path,
    is_new: bool,
    mut on_file: impl FnMut(PathBuf) -> bool,
) {
    let mut dirs = vec![start.to_path_buf()];
    lock(listing).add_dir(start);
    while let Some(dir) = dirs.pop() {
        if !is_new && lock(listing).len() > MAX_LISTED_PATHS {
            return;
        }
        let entries = fs::read_dir(&dir).and_then(|entries| {
            entries
                .map(|entry| entry.and_then(|entry| Ok((entry.path(), entry.file_type()?))))
                .collect::<std::io::Result<Vec<_>>>()
        });
        let Ok(entries) = entries else {
            // If it is gone again already, all that is known of it was reported.
            if is_new {
                lock(listing).mark_listed(&dir);
            }
            continue;
        };
        let has_git_file = entries.iter().any(|(path, _)| path.ends_with(".git"));
        if dir != root && has_git_file && is_linked_worktree(&dir) {
            lock(listing).ignore(&dir);
            continue;
        }
        let entries: Vec<_> = entries
            .into_iter()
            .filter(|(path, _)| !is_in_ignored_dir(root, path))
            .map(|(path, kind)| {
                let entry = (!kind.is_dir()).then(|| entry_for(root, &path, kind));
                (path, entry)
            })
            .collect();
        {
            let mut listing = lock(listing);
            for (path, entry) in &entries {
                match entry {
                    Some(entry) => listing.add(path, *entry),
                    None => listing.add_dir(path),
                }
            }
            listing.mark_listed(&dir);
        }
        for (path, entry) in entries {
            match entry {
                None => dirs.push(path),
                Some(Entry::Ignored) => {}
                Some(Entry::File | Entry::Link) => {
                    if !on_file(path) {
                        return;
                    }
                }
            }
        }
    }
}

/// Returns how to list `path`, which is not a directory.
fn entry_for(root: &Path, path: &Path, kind: fs::FileType) -> Entry {
    if is_output(root, path) {
        Entry::Ignored
    } else if kind.is_symlink() && !leads_off_disk(path, root) && path.is_dir() {
        Entry::Link
    } else {
        Entry::File
    }
}

/// Filesystem watcher that collects LSP-compatible `WatchedFileEvent` items until the next request
/// forwards them.
///
/// Repeated changes of a path are merged, and the number of remembered paths is bounded,
/// so a workspace that nobody queries cannot accumulate events without limit.
pub struct WorkspaceWatcher {
    #[cfg(windows)]
    _source: crate::ipc::windows::DirectoryWatcher,
    #[cfg(unix)]
    _source: notify::RecommendedWatcher,
    pending: Arc<Mutex<PendingChanges>>,
}

impl WorkspaceWatcher {
    /// Starts watching `root` recursively for file create/modify/delete events.
    pub fn watch(root: &Path) -> Result<Self> {
        Self::with_capacity(root, MAX_PENDING_WATCHED_PATHS)
    }

    fn with_capacity(root: &Path, capacity: usize) -> Result<Self> {
        let pending = Arc::new(Mutex::new(PendingChanges::new(capacity)));
        let listing = Arc::new(Mutex::new(Listing::default()));
        let recorder = ChangeRecorder {
            root: root.to_path_buf(),
            pending: Arc::clone(&pending),
            listing: Arc::clone(&listing),
            worktrees: HashMap::new(),
            worktrees_read_at: Instant::now(),
        };
        let source = watch_directory(root, recorder)
            .map_err(|e| FastLspError::Protocol(format!("failed to watch workspace root: {e}")))?;
        // Only now, so that nothing can change unnoticed after it was listed.
        list_below(root, &listing, root, false, |_| true);
        Ok(Self {
            _source: source,
            pending,
        })
    }

    /// Takes the net change of every path touched since the last call, ordered by path.
    pub fn drain_pending(&self) -> Vec<WatchedFileEvent> {
        let changes = std::mem::take(&mut lock(&self.pending).by_path);
        changes
            .into_iter()
            .filter_map(|(path, change)| {
                Some(WatchedFileEvent {
                    uri: path_to_uri(&path).ok()?,
                    path,
                    change_type: change.change_type(),
                })
            })
            .collect()
    }

    /// Returns the source and configuration files that changed since the last call of
    /// [`Self::drain_pending`]. Other files, such as logs, do not affect any diagnostics.
    pub fn relevant_changes(&self, language: Language) -> Vec<PathBuf> {
        lock(&self.pending)
            .by_path
            .keys()
            .filter(|path| is_relevant(path, language))
            .cloned()
            .collect()
    }

    /// Returns true once it is not known what changed: more paths than can be remembered, or some
    /// that the operating system did not report. The language server can then no longer be told and
    /// has to load the workspace again.
    pub fn overflowed(&self) -> bool {
        lock(&self.pending).overflowed
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Every update leaves the contents consistent, so a panic elsewhere does not matter.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(windows)]
fn watch_directory(
    root: &Path,
    mut recorder: ChangeRecorder,
) -> std::io::Result<crate::ipc::windows::DirectoryWatcher> {
    crate::ipc::windows::DirectoryWatcher::watch(root, move |change| recorder.on_change(change))
}

#[cfg(unix)]
fn watch_directory(
    root: &Path,
    mut recorder: ChangeRecorder,
) -> notify::Result<notify::RecommendedWatcher> {
    use notify::Watcher;

    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        for change in directory_changes(event) {
            recorder.on_change(change);
        }
    })?;
    watcher.watch(root, notify::RecursiveMode::Recursive)?;
    Ok(watcher)
}

#[cfg(unix)]
fn directory_changes(event: notify::Result<notify::Event>) -> Vec<DirectoryChange> {
    use notify::event::{EventKind, ModifyKind};

    let event = match event {
        Ok(event) if !event.need_rescan() => event,
        // Among other things, the limit for watched directories was reached.
        _ => return vec![DirectoryChange::Lost],
    };
    let to_change: fn(PathBuf) -> DirectoryChange = match event.kind {
        EventKind::Create(_) => DirectoryChange::Created,
        // Not every platform tells the old name from the new one.
        EventKind::Modify(ModifyKind::Name(_)) => |path| {
            if fs::symlink_metadata(&path).is_ok() {
                DirectoryChange::Created(path)
            } else {
                DirectoryChange::Gone(path)
            }
        },
        EventKind::Modify(_) => DirectoryChange::Changed,
        EventKind::Remove(_) => DirectoryChange::Gone,
        _ => return Vec::new(),
    };
    event.paths.into_iter().map(to_change).collect()
}

/// Returns true for the configuration files of TypeScript and JavaScript projects.
pub fn is_tsserver_config(path: &Path) -> bool {
    let name = path.file_name().and_then(|name| name.to_str());
    name.is_some_and(|name| {
        name.ends_with(".json") && (name.starts_with("tsconfig") || name.starts_with("jsconfig"))
    })
}

/// Returns true if a change of the file may affect the diagnostics of a server for `language`.
pub fn is_relevant(path: &Path, language: Language) -> bool {
    let extension = path.extension().and_then(|extension| extension.to_str());
    if language == Language::Rust {
        // Every compiler run writes JSON files to the target directory, wherever that is.
        return matches!(extension, Some("rs" | "toml"));
    }
    Language::from_path(path).is_ok()
        || matches!(extension, Some("json" | "toml" | "cfg" | "mod" | "work"))
}

/// Returns true for files in directories that belong to dependencies and tools.
///
/// Only looks at the part of `path` below `root`: the workspace itself may well be in a directory
/// called `build`.
fn is_in_ignored_dir(root: &Path, path: &Path) -> bool {
    const IGNORED_DIRS: &[&str] = &[
        ".git",
        "node_modules",
        "target",
        ".venv",
        "venv",
        "__pycache__",
        ".next",
    ];
    has_dir(root, path, IGNORED_DIRS)
}

/// Returns true for files that tools generate, and for the directories they are in. These contain
/// modules in some projects.
fn is_output(root: &Path, path: &Path) -> bool {
    has_dir(root, path, &["dist", "build"]) && !is_source_in_output(path)
}

fn has_dir(root: &Path, path: &Path, names: &[&str]) -> bool {
    let relative = path.strip_prefix(root).unwrap_or(path);
    relative
        .components()
        .any(|c| c.as_os_str().to_str().is_some_and(|s| names.contains(&s)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Collects changes until `done` accepts them, as a request would see them after a while.
    fn changes_until(
        watcher: &WorkspaceWatcher,
        done: impl Fn(&BTreeMap<PathBuf, FileChangeType>) -> bool,
    ) -> BTreeMap<PathBuf, FileChangeType> {
        let mut seen = BTreeMap::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done(&seen) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
            let events = watcher.drain_pending();
            seen.extend(
                events
                    .into_iter()
                    .map(|event| (event.path, event.change_type)),
            );
        }
        seen
    }

    #[test]
    fn changes_are_never_lost_without_notice() {
        const FILES: usize = 3000;
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let watcher = WorkspaceWatcher::watch(&root).unwrap();
        {
            // Keeps the watcher from getting on, like a busy machine.
            let _pending = lock(&watcher.pending);
            for i in 0..FILES {
                fs::write(root.join(format!("generated_module_{i}.ts")), "").unwrap();
            }
        }
        let seen = std::cell::Cell::new(0);
        let changes = changes_until(&watcher, |changes| {
            seen.set(changes.len());
            changes.len() == FILES || watcher.overflowed()
        });
        assert!(
            changes.len() == FILES || watcher.overflowed(),
            "{} of {FILES} changes are unknown",
            FILES - changes.len()
        );
    }

    #[test]
    fn renamed_files_are_gone_under_their_old_name() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let [old, new, away] = ["old.ts", "new.ts", "away.ts"].map(|name| root.join(name));
        fs::write(&old, "").unwrap();
        fs::write(&away, "").unwrap();
        let elsewhere = tempfile::tempdir_in(root.parent().unwrap()).unwrap();
        let watcher = WorkspaceWatcher::watch(&root).unwrap();
        fs::rename(&old, &new).unwrap();
        fs::rename(&away, elsewhere.path().join("away.ts")).unwrap();
        let changes = changes_until(&watcher, |changes| changes.len() == 3);
        let expected = [
            (away, FileChangeType::Deleted),
            (new, FileChangeType::Created),
            (old, FileChangeType::Deleted),
        ];
        assert_eq!(changes, expected.into());
    }

    #[test]
    fn files_in_moved_directories_are_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let elsewhere = tempfile::tempdir_in(root.parent().unwrap()).unwrap();
        let source = elsewhere.path().join("lib");
        fs::create_dir_all(source.join("deep")).unwrap();
        fs::write(source.join("deep").join("a.ts"), "").unwrap();
        let watcher = WorkspaceWatcher::watch(&root).unwrap();
        fs::rename(&source, root.join("lib")).unwrap();
        let moved = root.join("lib").join("deep").join("a.ts");
        let changes = changes_until(&watcher, |changes| changes.contains_key(&moved));
        assert_eq!(changes.get(&moved), Some(&FileChangeType::Created));
        assert!(!watcher.overflowed());

        fs::rename(root.join("lib"), &source).unwrap();
        let changes = changes_until(&watcher, |changes| changes.contains_key(&moved));
        assert_eq!(changes.get(&moved), Some(&FileChangeType::Deleted));
        assert!(!watcher.overflowed());
    }

    /// Lets `act` move directories out of a watched one that contains `files`, and returns the
    /// `gone` ones that nobody would hear of.
    fn unnoticed_after(
        files: &[&str],
        gone: &[&str],
        act: impl FnOnce(&Path, &Path),
    ) -> Vec<PathBuf> {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let elsewhere = tempfile::tempdir_in(root.parent().unwrap()).unwrap();
        for file in files {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
        let watcher = WorkspaceWatcher::watch(&root).unwrap();
        act(&root, elsewhere.path());
        // Reported after everything else.
        let last = root.join("last.py");
        fs::write(&last, "").unwrap();
        let changes = changes_until(&watcher, |changes| {
            changes.contains_key(&last) || watcher.overflowed()
        });
        if watcher.overflowed() {
            return Vec::new();
        }
        let is_known = |path: &PathBuf| changes.get(path) == Some(&FileChangeType::Deleted);
        gone.iter()
            .map(|file| root.join(file))
            .filter(|path| !is_known(path))
            .collect()
    }

    #[test]
    fn files_in_directories_that_are_gone_are_deleted() {
        for dir in ["lib", "pkg.v1", "app.web", "blog.[id]", ".internal"] {
            let file = format!("{dir}/deep/a.py");
            let unnoticed = unnoticed_after(&[&file], &[&file], |root, elsewhere| {
                fs::rename(root.join(dir), elsewhere.join("moved")).unwrap();
            });
            assert!(unnoticed.is_empty(), "moved away: {unnoticed:?}");
            let unnoticed = unnoticed_after(&[&file], &[&file], |root, _| {
                fs::rename(root.join(dir), root.join("renamed")).unwrap();
            });
            assert!(unnoticed.is_empty(), "renamed: {unnoticed:?}");
        }
    }

    #[test]
    fn deleted_files_do_not_hide_others_that_moved() {
        let files = ["lib/a.py", "lib/b.py"];
        let unnoticed = unnoticed_after(&files, &files, |root, elsewhere| {
            fs::remove_file(root.join("lib/b.py")).unwrap();
            fs::rename(root.join("lib"), elsewhere.join("lib")).unwrap();
        });
        assert!(unnoticed.is_empty(), "{unnoticed:?}");
    }

    #[test]
    fn files_in_new_directories_that_are_gone_again_are_deleted() {
        let unnoticed = unnoticed_after(&[], &["lib/a.py"], |root, elsewhere| {
            fs::create_dir(root.join("lib")).unwrap();
            fs::write(root.join("lib/a.py"), "").unwrap();
            fs::rename(root.join("lib"), elsewhere.join("lib")).unwrap();
        });
        assert!(unnoticed.is_empty(), "{unnoticed:?}");
    }

    /// A recorder that has listed `root` and only hears of what it is told by the test.
    fn recorder(root: &Path) -> ChangeRecorder {
        let recorder = ChangeRecorder {
            root: root.to_path_buf(),
            pending: Arc::new(Mutex::new(PendingChanges::new(100))),
            listing: Arc::default(),
            worktrees: HashMap::new(),
            worktrees_read_at: Instant::now(),
        };
        list_below(root, &recorder.listing, root, false, |_| true);
        recorder
    }

    /// The watcher may be so late that the directory of a file it is told of is gone already.
    #[test]
    fn files_that_are_gone_before_the_watcher_looks_are_deleted() {
        use DirectoryChange::{Created, Gone};
        for (existing, drains) in [(true, false), (true, true), (false, false), (false, true)] {
            for is_new_dir in [false, true] {
                if existing && is_new_dir {
                    continue;
                }
                let tmp = tempfile::tempdir().unwrap();
                let root = fs::canonicalize(tmp.path()).unwrap();
                let (lib, file) = (root.join("lib"), root.join("lib/a.py"));
                if !is_new_dir {
                    fs::create_dir(&lib).unwrap();
                }
                if existing {
                    fs::write(&file, "").unwrap();
                }
                let mut recorder = recorder(&root);
                // It was written and moved away with its directory since.
                let _ = fs::remove_dir_all(&lib);
                if is_new_dir {
                    recorder.on_change(Created(lib.clone()));
                }
                recorder.on_change(Created(file.clone()));
                if drains {
                    // The server was told of the file.
                    lock(&recorder.pending).by_path.clear();
                }
                recorder.on_change(Gone(lib));
                let pending = lock(&recorder.pending);
                let case = format!("existing {existing}, drains {drains}, new {is_new_dir}");
                assert!(!pending.overflowed, "{case}");
                assert!(pending.is_gone(&file), "{case}: {:?}", pending.by_path);
            }
        }
    }

    #[test]
    fn looking_too_late_does_not_make_the_unknown_known() {
        use DirectoryChange::{Created, Gone};
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let lib = root.join("lib");
        for (path, entry) in [("lib/linked", Some(Entry::Link)), ("lib/unread", None)] {
            let mut recorder = recorder(&root);
            {
                let mut listing = lock(&recorder.listing);
                listing.add_dir(&lib);
                listing.mark_listed(&lib);
                match entry {
                    Some(entry) => listing.add(&root.join(path), entry),
                    None => listing.add_dir(&root.join(path)),
                }
            }
            recorder.on_change(Created(root.join(path)));
            recorder.on_change(Gone(lib.clone()));
            assert!(lock(&recorder.pending).overflowed, "{path}");
        }
    }

    #[test]
    fn looking_too_late_does_not_make_ignored_files_matter() {
        use DirectoryChange::{Created, Gone};
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        for dir in ["feature", "dist"] {
            fs::create_dir(root.join(dir)).unwrap();
        }
        let git_file = root.join("feature/.git");
        fs::write(git_file, "gitdir: /repo/.git/worktrees/feature").unwrap();
        let mut recorder = recorder(&root);
        for (dir, file) in [("feature", "feature/a.py"), ("dist", "dist/bundle.map")] {
            fs::remove_dir_all(root.join(dir)).unwrap();
            recorder.on_change(Created(root.join(file)));
            recorder.on_change(Gone(root.join(dir)));
            let pending = lock(&recorder.pending);
            assert!(!pending.overflowed, "{dir}");
            let file = pending.by_path.get(&root.join(file));
            assert!(file.is_none(), "{dir}: {file:?}");
        }
    }

    /// Or else tools that work with temporary files would make servers start over all the time.
    #[test]
    fn deletions_that_are_known_are_no_overflow() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        for dir in ["old/deep", "dist/assets", "trees/feature/src"] {
            let dir = root.join(dir);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("LICENSE"), "").unwrap();
            fs::write(dir.join("index.js"), "").unwrap();
        }
        let feature = root.join("trees/feature");
        fs::write(feature.join(".git"), "gitdir: /repo/.git/worktrees/feature").unwrap();
        let watcher = WorkspaceWatcher::watch(&root).unwrap();
        for i in 0..50 {
            let scratch = root.join(format!("scratch{i}"));
            fs::create_dir_all(scratch.join("deep")).unwrap();
            fs::write(scratch.join("deep/lock"), "").unwrap();
            fs::remove_dir_all(&scratch).unwrap();
            fs::write(root.join("4913"), "").unwrap();
            fs::rename(root.join("4913"), root.join("moved")).unwrap();
            fs::remove_file(root.join("moved")).unwrap();
        }
        // Git deletes this file first.
        fs::remove_file(feature.join(".git")).unwrap();
        std::thread::sleep(2 * WORKTREE_CACHE_AGE);
        for dir in ["old", "dist", "trees"] {
            fs::remove_dir_all(root.join(dir)).unwrap();
        }
        let last = root.join("last.py");
        fs::write(&last, "").unwrap();
        let changes = changes_until(&watcher, |changes| changes.contains_key(&last));
        assert!(!watcher.overflowed());
        let deleted = |path: &str| changes.get(&root.join(path)) == Some(&FileChangeType::Deleted);
        assert!(deleted("old/deep/index.js"));
        assert!(!deleted("trees/feature/src/index.js"));
        assert!(!deleted("dist/assets/index.js"));
    }

    #[test]
    fn only_utf8_text_is_read_as_source() {
        let tmp = tempfile::tempdir().unwrap();
        let read = |name: &str, content: &[u8]| {
            let path = tmp.path().join(name);
            fs::write(&path, content).unwrap();
            read_source_text(&path)
        };
        assert_eq!(read("utf8.py", "# café\n".as_bytes()).unwrap(), "# café\n");
        assert_eq!(read("empty.py", b"").unwrap(), "");
        for (name, content) in [
            ("latin1.py", b"# caf\xe9\n".as_slice()),
            ("utf16.py", b"\xff\xfe#\0\n\0"),
            ("binary.ts", b"G\0\x11"),
        ] {
            let err = read(name, content).unwrap_err();
            assert!(matches!(err, FastLspError::NotText(_)), "{name}: {err}");
            assert!(err.to_string().contains(name), "{err}");
        }
        let err = read_source_text(&tmp.path().join("gone.py")).unwrap_err();
        assert!(matches!(err, FastLspError::FileNotFound(_)), "{err}");
    }

    #[test]
    fn only_files_that_are_not_open_have_to_be_read_again() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (open, closed) = (root.join("open.ts"), root.join("closed.ts"));
        fs::write(&open, "").unwrap();
        let mut state = DocumentSyncState::new();
        let pending = state.diff_file(&open, Language::TypeScript).unwrap();
        state.commit(&pending, 0);

        state.note_unread(open);
        state.note_unread(closed.clone());
        state.note_unread(closed.clone());
        assert_eq!(state.unread_files(), std::slice::from_ref(&closed));
        assert!(state.has_unread());
        state.note_read(&closed);
        assert!(!state.has_unread());
    }

    #[test]
    fn diff_file_transitions_open_unchanged_change() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("sample.rs");
        fs::write(&file, "fn main() {}\n").unwrap();

        let mut sync = DocumentSyncState::new();
        let first = sync.diff_file(&file, Language::Rust).unwrap();
        assert!(matches!(first.action, SyncAction::Open { version: 1, .. }));
        let opened = sync.commit(&first, 7);
        // The content is handed on instead of being read again.
        assert_eq!(first.into_text().as_deref(), Some("fn main() {}\n"));

        let second = sync.diff_file(&file, Language::Rust).unwrap();
        assert!(matches!(
            second.action,
            SyncAction::Unchanged { version: 1, .. }
        ));
        // Committing a no-op keeps the baseline of the version the server has.
        assert_eq!(sync.commit(&second, 99), opened);
        assert_eq!(second.into_text(), None);

        fs::write(&file, "fn main() { println!(\"changed\"); }\n").unwrap();
        let third = sync.diff_file(&file, Language::Rust).unwrap();
        assert!(matches!(
            third.action,
            SyncAction::Change { version: 2, .. }
        ));
        assert_eq!(sync.commit(&third, 9).push_baseline, 9);
    }

    #[test]
    fn least_recently_used_documents_make_room_for_new_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let file = |name: &str| {
            let path = root.join(name);
            fs::write(&path, "fn main() {}\n").unwrap();
            path
        };
        let (a, b, c) = (file("a.rs"), file("b.rs"), file("c.rs"));

        let mut sync = DocumentSyncState::with_max_open(2);
        for path in [&a, &b, &a] {
            let pending = sync.diff_file(path, Language::Rust).unwrap();
            assert!(sync.excess_documents(&pending).is_empty());
            sync.commit(&pending, 0);
        }

        // `a` was used after `b`, although it was opened first.
        let pending = sync.diff_file(&c, Language::Rust).unwrap();
        assert_eq!(sync.excess_documents(&pending), vec![b.clone()]);
        sync.forget(&b);
        sync.commit(&pending, 0);
        assert_eq!(sync.tracked_count(), 2);

        // An evicted document is opened from scratch.
        let reopened = sync.diff_file(&b, Language::Rust).unwrap();
        assert!(matches!(
            reopened.action,
            SyncAction::Open { version: 1, .. }
        ));
        assert_eq!(sync.excess_documents(&reopened), vec![a]);
    }

    #[test]
    fn pending_changes_keep_one_net_change_per_path() {
        use FileChangeType::{Changed, Created, Deleted};
        let net = |events: &[FileChangeType]| {
            let mut pending = PendingChanges::new(4);
            for event in events {
                pending.record(PathBuf::from("a.rs"), *event);
            }
            assert_eq!(pending.by_path.len(), 1);
            pending.by_path[Path::new("a.rs")].change_type()
        };
        assert_eq!(net(&[Changed, Changed, Changed]), Changed);
        assert_eq!(net(&[Created, Changed, Changed]), Created);
        assert_eq!(net(&[Created, Deleted, Created]), Created);
        assert_eq!(net(&[Changed, Deleted]), Deleted);
        assert_eq!(net(&[Created, Deleted]), Deleted);
        // Replacing a file by deleting and creating it again is a change of its content.
        assert_eq!(net(&[Deleted, Created]), Changed);
    }

    #[test]
    fn pending_changes_are_bounded_and_report_overflow() {
        let mut pending = PendingChanges::new(2);
        for _ in 0..100 {
            pending.record(PathBuf::from("a.rs"), FileChangeType::Changed);
            pending.record(PathBuf::from("b.rs"), FileChangeType::Changed);
        }
        assert_eq!(pending.by_path.len(), 2);
        assert!(!pending.overflowed);

        for i in 0..100 {
            pending.record(PathBuf::from(format!("{i}.rs")), FileChangeType::Changed);
        }
        assert!(pending.overflowed);
        assert!(pending.by_path.is_empty());
    }

    #[test]
    fn watcher_collects_real_events_until_drained() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let watcher = WorkspaceWatcher::with_capacity(&root, 8).unwrap();
        let wait_for = |what: &str, done: &mut dyn FnMut() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !done() {
                assert!(Instant::now() < deadline, "timed out waiting for {what}");
                std::thread::sleep(Duration::from_millis(20));
            }
        };

        let file = root.join("lib.rs");
        fs::write(&file, "pub fn a() {}\n").unwrap();
        wait_for("event", &mut || {
            watcher.drain_pending().iter().any(|ev| ev.path == file)
        });

        for i in 0..20 {
            fs::write(root.join(format!("{i}.rs")), "").unwrap();
        }
        wait_for("overflow", &mut || watcher.overflowed());
        assert!(watcher.drain_pending().is_empty());
    }

    #[test]
    fn uncommitted_sync_is_retried_instead_of_recorded() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("sample.rs");
        fs::write(&file, "fn main() {}\n").unwrap();

        let mut sync = DocumentSyncState::new();
        // A failed `didOpen` never commits, so the next attempt is still an open.
        sync.diff_file(&file, Language::Rust).unwrap();
        assert_eq!(sync.tracked_count(), 0);
        let open = sync.diff_file(&file, Language::Rust).unwrap();
        assert!(matches!(open.action, SyncAction::Open { version: 1, .. }));
        sync.commit(&open, 0);

        // A failed `didChange` is likewise resent with the same version and content.
        fs::write(&file, "fn main() { todo!() }\n").unwrap();
        let lost = sync.diff_file(&file, Language::Rust).unwrap();
        let retried = sync.diff_file(&file, Language::Rust).unwrap();
        assert!(matches!(lost.action, SyncAction::Change { version: 2, .. }));
        assert_eq!(lost, retried);
    }

    #[test]
    fn only_directories_below_the_workspace_are_ignored() {
        let ignored = |root: &str, path: &str| {
            let (root, path) = (Path::new(root), Path::new(root).join(path));
            is_in_ignored_dir(root, &path) || is_output(root, &path)
        };
        for root in ["/home/me/app", "/home/me/build/app", "/target/dist/app"] {
            for path in [
                "src/lib.rs",
                "Cargo.toml",
                "build.rs",
                "build/gen.rs",
                "src/build/steps.ts",
                "packages/dist/view.tsx",
            ] {
                assert!(!ignored(root, path), "{root}/{path}");
            }
            for path in [
                "target/debug/x.rs",
                ".git/HEAD",
                "dist/x.js",
                "build/x.d.ts",
            ] {
                assert!(ignored(root, path), "{root}/{path}");
            }
        }
    }

    #[test]
    fn changes_of_other_files_outdate_reports_and_open_documents() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (a, b) = (root.join("a.py"), root.join("b.py"));
        let mut sync = DocumentSyncState::new();
        for file in [&a, &b] {
            fs::write(file, "x = 1\n").unwrap();
            let open = sync.diff_file(file, Language::Python).unwrap();
            sync.commit(&open, 0);
        }
        let outdated =
            |sync: &DocumentSyncState, except: &Path| changed_files(sync.other_documents(except));
        assert!(outdated(&sync, &a).is_empty());
        assert!(sync.is_synced(&b));

        fs::write(&b, "x = 'changed'\n").unwrap();
        assert_eq!(outdated(&sync, &a), std::slice::from_ref(&b));
        assert!(outdated(&sync, &b).is_empty());
        assert!(!sync.is_synced(&b));

        // The file itself is the same, but the report on it may not be.
        sync.note_change();
        let again = sync.diff_file(&a, Language::Python).unwrap();
        assert!(matches!(
            again.action,
            SyncAction::Change { version: 2, .. }
        ));
        let other = sync.diff_file(&a, Language::TypeScript).unwrap();
        assert!(matches!(other.action, SyncAction::Unchanged { .. }));
        sync.commit(&again, 0);
        let settled = sync.diff_file(&a, Language::Python).unwrap();
        assert!(matches!(settled.action, SyncAction::Unchanged { .. }));
    }

    #[test]
    fn edits_that_keep_size_and_time_are_noticed() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (a, b) = (root.join("a.ts"), root.join("b.ts"));
        let time = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let write = |path: &Path, text: &str| {
            fs::write(path, text).unwrap();
            let file = fs::File::options().write(true).open(path).unwrap();
            file.set_modified(time).unwrap();
        };
        let mut sync = DocumentSyncState::new();
        let mut opened = Vec::new();
        for file in [&a, &b] {
            write(file, "let x = 1;\n");
            let open = sync.diff_file(file, Language::TypeScript).unwrap();
            opened.push(sync.commit(&open, 0));
        }
        let before = fs::metadata(&a).unwrap();
        write(&a, "let x = y;\n");
        let after = fs::metadata(&a).unwrap();
        assert_eq!(before.len(), after.len());
        assert_eq!(before.modified().unwrap(), after.modified().unwrap());

        assert!(!sync.is_current(&a, &opened[0]));
        assert!(sync.is_current(&b, &opened[1]));
        assert_eq!(
            changed_files(sync.other_documents(&b)),
            std::slice::from_ref(&a)
        );
        let change = sync.diff_file(&a, Language::TypeScript).unwrap();
        let end = Position {
            line: 1,
            character: 0,
        };
        assert!(matches!(
            change.action,
            SyncAction::Change { version: 2, replaced_end, .. } if replaced_end == end
        ));

        // Once another request has sent the edit, the file is in sync, but not for the first one.
        let sent = sync.commit(&change, 0);
        assert!(sync.is_synced(&a));
        assert!(sync.is_current(&a, &sent));
        assert!(!sync.is_current(&a, &opened[0]));

        // Writing the same content again is no change.
        fs::write(&a, "let x = y;\n").unwrap();
        let same = sync.diff_file(&a, Language::TypeScript).unwrap();
        assert!(matches!(same.action, SyncAction::Unchanged { .. }));
    }

    #[test]
    fn output_of_compiler_runs_is_no_relevant_change() {
        let relevant = |path: &str, language| is_relevant(Path::new(path), language);
        for path in ["out/debug/.fingerprint/a/lib-a.json", "app.log", "x.py"] {
            assert!(!relevant(path, Language::Rust), "{path}");
        }
        assert!(relevant("src/lib.rs", Language::Rust));
        assert!(relevant("Cargo.toml", Language::Rust));
        assert!(relevant("tsconfig.json", Language::TypeScript));
        assert!(is_tsserver_config(Path::new("web/tsconfig.base.json")));
        assert!(!is_tsserver_config(Path::new("web/package.json")));
        assert!(!relevant("app.log", Language::TypeScript));
    }

    #[test]
    fn deleted_files_are_reported_until_forgotten() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("sample.rs");
        fs::write(&file, "fn main() {}\n").unwrap();

        let mut sync = DocumentSyncState::new();
        let open = sync.diff_file(&file, Language::Rust).unwrap();
        sync.commit(&open, 0);
        assert!(sync.deleted_files().is_empty());

        fs::remove_file(&file).unwrap();
        let deleted = sync.deleted_files();
        assert_eq!(deleted.len(), 1);
        sync.forget(&deleted[0]);
        assert_eq!(sync.tracked_count(), 0);
    }

    #[test]
    fn documents_replaced_by_links_are_not_read_again() {
        let tmp = tempfile::tempdir().unwrap();
        let [src, outside] = ["src", "outside"].map(|name| tmp.path().join(name));
        for dir in [&src, &outside] {
            fs::create_dir(dir).unwrap();
            fs::write(dir.join("a.py"), "x = 1\n").unwrap();
        }
        let mut sync = DocumentSyncState::new();
        let open = sync.diff_file(&src.join("a.py"), Language::Python).unwrap();
        sync.commit(&open, 0);
        assert!(sync.deleted_files().is_empty());

        fs::remove_dir_all(&src).unwrap();
        assert!(crate::daemon::root::tests::link_dir(&outside, &src));
        assert_eq!(sync.deleted_files().len(), 1);
    }
}
