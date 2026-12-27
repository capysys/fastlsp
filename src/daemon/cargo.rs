//! Runs `cargo check` and tells what its result covers.
//!
//! The compiler is the only one who knows whether Rust code is valid, and its exit code covers
//! errors that point nowhere. Which files it has read is in the dependency information that it
//! writes next to every crate, so that a file that belongs to none is never called clean.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Command as StdCommand, Stdio};
use std::time::{Duration, Instant, SystemTime};

use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;
use tokio::time::timeout;

use crate::daemon::files::read_source_text;
use crate::daemon::logger::FileLogger;
use crate::daemon::root::{
    canonicalize_best_effort, cargo_workspace_root, is_file_on_disk, metadata_on_disk,
};
use crate::daemon::sync::ContentId;
use crate::error::Result;
use crate::ipc::processes::ProcessTree;
use crate::ipc::MAX_IPC_FRAME_BYTES;
use crate::lsp::diagnostics::{
    DiagnosticItem, DiagnosticSeverity, DiagnosticsStore, QueryTarget, UncoveredFiles,
};
use crate::lsp::encoding::{Position, Range};
use crate::lsp::uri::{display_path, path_to_uri};
use crate::lsp::verdict::Verdict;

/// Time for one run. Work that nobody waits for anymore goes on until then, because crates that
/// were compiled make the next run faster.
const RUN_LIMIT: Duration = Duration::from_secs(600);

/// Bytes of the messages for humans that are kept.
const MAX_LOG_BYTES: u64 = 256 * 1024;

/// The time of a file may be a bit older than the clock said when it was written.
const CLOCK_TOLERANCE: Duration = Duration::from_millis(20);

/// Files and directories looked at in a package that does not compile.
const MAX_LISTED_ENTRIES: usize = 50_000;

/// Messages of the compiler that only sum up others.
const SUMMARIES: [&str; 2] = ["aborting due to", "could not compile"];

/// A program with its arguments and environment, and where it runs.
pub struct CargoRun {
    /// Prepared `cargo` without arguments.
    pub cargo: StdCommand,
    /// Directory of the package, or of the workspace if the files belong to no package.
    pub dir: PathBuf,
    /// Checks all packages of the workspace.
    pub whole_workspace: bool,
    /// Name of the package, if its manifest does not already lead to it alone.
    pub package: Option<String>,
}

impl CargoRun {
    fn command(&self, args: &[&str]) -> Command {
        let mut command = StdCommand::new(self.cargo.get_program());
        command.env_clear();
        for (name, value) in self.cargo.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .args(args)
            // Otherwise, what is printed for every error looks like a crash of the compiler.
            .env("CARGO_TERM_VERBOSE", "false")
            .current_dir(display_path(&self.dir))
            .stdin(Stdio::null());
        Command::from(command)
    }

    /// Checks what editors check as well: all targets, with the default features.
    fn check_command(&self) -> Command {
        let mut command = self.command(&[
            "check",
            "--all-targets",
            // Otherwise, the first error decides which others are found.
            "--keep-going",
            "--message-format=json",
            "--color=never",
        ]);
        if self.whole_workspace {
            command.arg("--workspace");
        } else if let Some(package) = &self.package {
            command.args(["-p", package]);
        }
        command
    }

    /// Returns the directory that paths in messages start from, in the spelling of Cargo, which
    /// alone knows the manifests that it takes into account.
    async fn workspace_root(&self) -> PathBuf {
        let mut command = self.command(&[
            "locate-project",
            "--workspace",
            "--message-format=plain",
            "--color=never",
        ]);
        #[cfg(windows)]
        command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        let output = timeout(RUN_LIMIT, command.kill_on_drop(true).output()).await;
        let manifest = output
            .ok()
            .and_then(std::result::Result::ok)
            .and_then(|output| String::from_utf8(output.stdout).ok())
            .map(|path| PathBuf::from(path.trim()));
        let root = manifest.as_deref().and_then(Path::parent);
        root.filter(|root| root.is_absolute()).map_or_else(
            || PathBuf::from(display_path(&cargo_workspace_root(&self.dir))),
            Path::to_path_buf,
        )
    }
}

#[derive(Deserialize)]
#[serde(tag = "reason", rename_all = "kebab-case")]
enum CargoMessage {
    CompilerMessage {
        manifest_path: PathBuf,
        target: CargoTarget,
        message: RustcMessage,
    },
    CompilerArtifact {
        package_id: String,
        manifest_path: PathBuf,
        target: CargoTarget,
        filenames: Vec<PathBuf>,
    },
    BuildFinished {
        success: bool,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
struct CargoTarget {
    src_path: PathBuf,
}

impl CargoTarget {
    /// Returns the directory that the compiler ran in, which relative paths start from. Cargo
    /// uses that of the workspace only for crates inside of it.
    fn working_dir<'a>(&self, root: &'a Path, package: &'a Path) -> &'a Path {
        if self.src_path.starts_with(root) {
            root
        } else {
            package
        }
    }
}

#[derive(Debug, Deserialize)]
struct RustcMessage {
    message: String,
    code: Option<RustcCode>,
    level: String,
    #[serde(default)]
    spans: Vec<RustcSpan>,
    #[serde(default)]
    children: Vec<RustcMessage>,
}

#[derive(Debug, Deserialize)]
struct RustcCode {
    code: String,
}

#[derive(Debug, Deserialize)]
struct RustcSpan {
    file_name: String,
    line_start: u32,
    line_end: u32,
    column_start: u32,
    column_end: u32,
    is_primary: bool,
    label: Option<String>,
    #[serde(default)]
    text: Vec<RustcLine>,
    expansion: Option<Box<RustcExpansion>>,
}

#[derive(Debug, Deserialize)]
struct RustcLine {
    text: String,
}

#[derive(Debug, Deserialize)]
struct RustcExpansion {
    span: RustcSpan,
}

impl RustcMessage {
    fn is_error(&self) -> bool {
        // Also `error: internal compiler error`.
        self.level.starts_with("error")
    }

    /// Returns true if the compiler gave up because of a mistake of its own.
    fn is_crash(&self) -> bool {
        self.level == "error: internal compiler error"
    }

    fn sums_up(&self) -> bool {
        SUMMARIES
            .iter()
            .any(|start| self.message.starts_with(start))
    }

    fn severity(&self) -> Option<DiagnosticSeverity> {
        match self.level.as_str() {
            _ if self.is_error() => Some(DiagnosticSeverity::Error),
            "warning" => Some(DiagnosticSeverity::Warning),
            "note" => Some(DiagnosticSeverity::Information),
            "help" => Some(DiagnosticSeverity::Hint),
            // Only says where to find explanations.
            _ => None,
        }
    }

    /// Returns the message with what the compiler prints next to the code and below it.
    fn text(&self, span: &RustcSpan) -> String {
        let label = span.label.as_deref().filter(|label| !label.is_empty());
        let notes = self
            .children
            .iter()
            .filter(|child| child.spans.is_empty() && !child.message.ends_with("on by default"))
            .map(|child| format!("{}: {}", child.level, child.message));
        let mut text = self.message.clone();
        for line in label.map(str::to_string).into_iter().chain(notes) {
            text.push('\n');
            text.push_str(&line);
        }
        text
    }
}

impl RustcSpan {
    /// Converts columns, which count characters from one, into those of the protocol.
    fn range(&self) -> Range {
        let column = |line: Option<&RustcLine>, column: u32| {
            let before = column.saturating_sub(1);
            line.map_or(before, |line| {
                let characters = line.text.chars().take(before as usize);
                let units: usize = characters.map(char::len_utf16).sum();
                u32::try_from(units).unwrap_or(before)
            })
        };
        Range {
            start: Position {
                line: self.line_start.saturating_sub(1),
                character: column(self.text.first(), self.column_start),
            },
            end: Position {
                line: self.line_end.saturating_sub(1),
                character: column(self.text.last(), self.column_end),
            },
        }
    }
}

/// Everything known after one run.
pub struct CargoReport {
    pub started_at: Instant,
    /// Diagnostics by file.
    pub store: DiagnosticsStore,
    /// Whether the compiler got to the end and everything it said is in `store`. Errors with a
    /// location do not make it incomplete.
    pub verdict: Verdict,
    /// Source files of all local crates that were compiled without an error.
    sources: Sources,
    /// What may be edited during the run apart from `sources`: manifests, and the directories of
    /// packages with errors.
    manifests: HashSet<PathBuf>,
    broken_packages: HashSet<PathBuf>,
    started: SystemTime,
}

/// Source files in the spelling of the compiler, which may differ from the canonical one.
#[derive(Default)]
struct Sources {
    paths: HashSet<PathBuf>,
    /// A crate does not say what it was compiled from.
    is_incomplete: bool,
}

/// Runs Cargo to the end, or until this is dropped.
pub async fn run_check(
    run: &CargoRun,
    diagnostics_root: PathBuf,
    logger: &FileLogger,
) -> Result<CargoReport> {
    let (started_at, started) = (Instant::now(), SystemTime::now());
    // Starts in this order, and starting a program takes a while on Windows.
    let (output, root) = tokio::join!(run_to_end(run, logger), run.workspace_root());
    let output = output?;
    let read = move || CargoReport::new(output, root, diagnostics_root, started_at, started);
    tokio::task::spawn_blocking(read)
        .await
        .map_err(crate::error::DaemonError::BackgroundTask)?
}

/// What a run has printed.
#[derive(Default)]
struct RunOutput {
    messages: Vec<CargoMessage>,
    log: String,
    succeeded: bool,
    /// Why the output ends too early.
    interrupted: Option<String>,
}

/// Ends Cargo and the compilers it has started, unless they ended on their own.
struct EndOnDrop(Option<ProcessTree>);

impl Drop for EndOnDrop {
    fn drop(&mut self) {
        if let Some(tree) = &self.0 {
            tree.kill();
        }
    }
}

async fn run_to_end(run: &CargoRun, logger: &FileLogger) -> Result<RunOutput> {
    let mut command = run.check_command();
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let (mut child, tree) = ProcessTree::spawn(command.kill_on_drop(true), logger)?;
    let mut tree = EndOnDrop(Some(tree));
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());

    let read_messages = async {
        let mut messages = Vec::new();
        let Some(stdout) = stdout else {
            return Ok(messages);
        };
        let mut lines = BufReader::new(stdout.take(MAX_IPC_FRAME_BYTES as u64));
        let mut line = Vec::new();
        while lines.read_until(b'\n', &mut line).await? > 0 {
            // Procedural macros can print to the same stream.
            if let Ok(message) = serde_json::from_slice(&line) {
                messages.push(message);
            }
            line.clear();
        }
        if lines.into_inner().limit() == 0 {
            return Err(std::io::Error::other("the compiler reports too much"));
        }
        std::io::Result::Ok(messages)
    };
    let read_log = async {
        let mut log = Vec::new();
        if let Some(mut stderr) = stderr {
            (&mut stderr)
                .take(MAX_LOG_BYTES)
                .read_to_end(&mut log)
                .await?;
            if log.len() as u64 == MAX_LOG_BYTES {
                log.extend_from_slice(b"\nerror: cargo has printed too much to find out why");
            }
            // Cargo would wait forever for somebody to read the rest.
            tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await?;
        }
        std::io::Result::Ok(String::from_utf8_lossy(&log).into_owned())
    };
    let work = async {
        let (messages, log) = tokio::try_join!(read_messages, read_log)?;
        let status = child.wait().await?;
        std::io::Result::Ok(RunOutput {
            messages,
            log,
            succeeded: status.success(),
            interrupted: None,
        })
    };
    let interrupted = |reason: String| RunOutput {
        interrupted: Some(reason),
        ..RunOutput::default()
    };
    Ok(match timeout(RUN_LIMIT, work).await {
        Ok(Ok(output)) => {
            tree.0 = None;
            output
        }
        Ok(Err(err)) => interrupted(err.to_string()),
        Err(_) => interrupted(format!(
            "the compiler was stopped after {} minutes",
            RUN_LIMIT.as_secs() / 60
        )),
    })
}

impl CargoReport {
    fn new(
        output: RunOutput,
        root: PathBuf,
        diagnostics_root: PathBuf,
        started_at: Instant,
        started: SystemTime,
    ) -> Result<Self> {
        let mut store = DiagnosticsStore::with_workspace_root(diagnostics_root);
        let mut sources = Sources::default();
        let mut manifests = HashSet::from([root.join("Cargo.toml")]);
        let mut broken_packages = HashSet::new();
        let mut unlocated = None;
        let mut crash = None;
        let mut finished = None;
        let mut by_uri: HashMap<String, Vec<DiagnosticItem>> = HashMap::new();
        let mut uris = SourceUris::default();

        for message in output.messages {
            match message {
                CargoMessage::CompilerMessage {
                    manifest_path,
                    target,
                    message,
                } => {
                    let package = manifest_path.parent().unwrap_or(&root);
                    if message.is_error() {
                        broken_packages.insert(package.to_path_buf());
                    }
                    if message.is_crash() {
                        crash.get_or_insert_with(|| message.message.clone());
                    }
                    match uris.locate(&message, target.working_dir(&root, package)) {
                        Some(item) => by_uri.entry(item.uri.clone()).or_default().push(item),
                        None if message.is_error() && !message.sums_up() => {
                            unlocated.get_or_insert(message.message);
                        }
                        None => {}
                    }
                    manifests.insert(manifest_path);
                }
                CargoMessage::CompilerArtifact {
                    package_id,
                    manifest_path,
                    target,
                    filenames,
                } => {
                    if package_id.contains("path+file:") {
                        let package = manifest_path.parent().unwrap_or(&root);
                        match sources_of(&filenames, target.working_dir(&root, package)) {
                            Some(read) => sources.paths.extend(read),
                            None => sources.is_incomplete = true,
                        }
                        manifests.insert(manifest_path);
                    }
                }
                CargoMessage::BuildFinished { success } => finished = Some(success),
                CargoMessage::Other => {}
            }
        }

        let has_errors = by_uri
            .values()
            .flatten()
            .any(|item| item.severity == DiagnosticSeverity::Error);
        for (uri, items) in by_uri {
            store.update_push(uri, None, items);
        }
        let verdict = if let Some(reason) = output.interrupted {
            Verdict::partial(reason)
        } else if let Some(message) = unlocated {
            Verdict::partial(format!(
                "the compiler reports a problem without a location in the project: {message}"
            ))
        } else if let Some(message) = crash {
            Verdict::partial(format!("the compiler crashed: {message}"))
        } else if output.succeeded && finished == Some(true) {
            Verdict::complete()
        } else {
            match (finished, unexplained_problem(&output.log)) {
                (Some(false), None) if has_errors => Verdict::complete(),
                (Some(_), problem) => Verdict::partial(format!(
                    "cargo check failed: {}",
                    problem.unwrap_or_else(|| "its errors are not in its report".to_string())
                )),
                (None, problem) => {
                    let problem = problem.unwrap_or_else(|| "it does not say why".to_string());
                    if has_errors {
                        Verdict::partial(format!("cargo ended early: {problem}"))
                    } else {
                        Verdict::unavailable(format!("cargo could not start to check: {problem}"))
                    }
                }
            }
        };
        Ok(Self {
            started_at,
            store,
            verdict,
            sources,
            manifests,
            broken_packages,
            started,
        })
    }

    /// Returns which of `files` the compiler was not done with and why. It is done with those of
    /// crates that have compiled, and of the others only knows those that it names in an error.
    pub fn uncovered(&self, files: &[PathBuf]) -> Option<(UncoveredFiles, &'static str)> {
        let has_error = |file: &Path| {
            path_to_uri(file)
                .is_ok_and(|uri| self.store.query(QueryTarget::File(&uri), 1).has_errors())
        };
        let compiled = &self.sources.paths;
        let mut uncovered: Vec<_> = files
            .iter()
            .filter(|file| !compiled.contains(Path::new(&display_path(file))) && !has_error(file))
            .map(|file| {
                // May have become a link off the disk.
                let found = is_file_on_disk(file).then(|| canonicalize_best_effort(file));
                (file, found.unwrap_or_else(|| file.clone()))
            })
            .collect();
        if !uncovered.is_empty() {
            // The compiler may spell them in another way.
            let name = |path: &Path| path.file_name().map(|name| name.to_ascii_lowercase());
            let names: HashSet<_> = uncovered.iter().map(|(_, file)| name(file)).collect();
            let compiled: HashSet<PathBuf> = compiled
                .iter()
                .filter(|path| names.contains(&name(path)) && is_file_on_disk(path))
                .map(|path| canonicalize_best_effort(path))
                .collect();
            uncovered.retain(|(_, file)| !compiled.contains(file) && !has_error(file));
        }
        let (first, _) = uncovered.first()?;
        let reason = if self.sources.is_incomplete {
            "the compiler does not tell which files it has read"
        } else if self.broken_packages.is_empty() {
            "the file is not part of any crate of its package, so the compiler does not see it"
        } else {
            "the compiler stopped at errors before it was done with the file, or the file is not \
             part of any crate"
        };
        let files = UncoveredFiles {
            count: uncovered.len(),
            first: display_path(first),
        };
        Some((files, reason))
    }

    /// Returns true if files that matter were edited since the run has started.
    ///
    /// `known` contains the changes found by earlier calls for the same request. A build script
    /// may write the same source files in every run, which is only a change the first time.
    pub fn is_outdated(&self, known: &mut HashMap<PathBuf, Option<ContentId>>) -> bool {
        let since = self
            .started
            .checked_sub(CLOCK_TOLERANCE)
            .unwrap_or(self.started);
        let is_recent = |path: &Path| {
            let modified = metadata_on_disk(path).and_then(|found| found.modified().ok());
            // Those that are gone have changed as well.
            modified.is_none_or(|modified| modified >= since)
        };
        let files = self.sources.paths.iter().chain(&self.manifests);
        let mut recent: HashSet<PathBuf> = files.filter(|path| is_recent(path)).cloned().collect();
        for package in &self.broken_packages {
            recent.extend(recent_files_below(package, since));
        }
        let mut is_outdated = false;
        for path in recent {
            let content = ContentId::of_file(&path);
            is_outdated |= known.insert(path, content) != Some(content);
        }
        is_outdated
    }
}

/// Returns the source files and manifests below `package` that were modified after `since`. Which
/// of them belong to a crate is unknown if it does not compile.
fn recent_files_below(package: &Path, since: SystemTime) -> Vec<PathBuf> {
    let mut recent = Vec::new();
    let mut entries_left = MAX_LISTED_ENTRIES;
    let mut dirs = vec![package.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            if entries_left == 0 {
                return recent;
            }
            entries_left -= 1;
            let path = entry.path();
            let name = entry.file_name();
            // Does not follow links.
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.is_dir() {
                if !["target", ".git", "node_modules"]
                    .iter()
                    .any(|dir| name == *dir)
                {
                    dirs.push(path);
                }
            } else if path.extension().is_some_and(|extension| extension == "rs")
                && metadata.modified().is_ok_and(|modified| modified >= since)
            {
                recent.push(path);
            }
        }
    }
    recent
}

/// Turns file names of the compiler into those of the project.
#[derive(Default)]
struct SourceUris(HashMap<PathBuf, Option<String>>);

impl SourceUris {
    /// Returns the diagnostic for `message` of a compiler in `dir`, if it is about a file.
    fn locate(&mut self, message: &RustcMessage, dir: &Path) -> Option<DiagnosticItem> {
        let severity = message.severity()?;
        let primary = message.spans.iter().find(|span| span.is_primary)?;
        // The code of a macro may not be on this computer, but its caller is.
        let callers = std::iter::successors(Some(primary), |span| {
            span.expansion.as_deref().map(|expansion| &expansion.span)
        });
        let (uri, span) = callers
            .filter_map(|span| Some((self.uri(&dir.join(&span.file_name))?, span)))
            .next()?;
        Some(DiagnosticItem {
            uri,
            range: span.range(),
            severity,
            code: message.code.as_ref().map(|code| code.code.clone()),
            source: Some("rustc".to_string()),
            message: message.text(primary),
        })
    }

    fn uri(&mut self, file: &Path) -> Option<String> {
        let find = || {
            let found = is_file_on_disk(file).then(|| canonicalize_best_effort(file))?;
            path_to_uri(&found).ok()
        };
        let uri = self.0.entry(file.to_path_buf()).or_insert_with(find);
        uri.clone()
    }
}

/// Returns the files that a crate was compiled from by a compiler in `working_dir`, given those
/// that were made of it. `None` if that is not recorded.
fn sources_of(outputs: &[PathBuf], working_dir: &Path) -> Option<Vec<PathBuf>> {
    let is_record = |path: &Path| path.extension().is_some_and(|extension| extension == "d");
    let record = outputs.iter().find_map(|output| {
        let dir = output.parent()?;
        let stem = output.file_stem()?.to_str()?;
        let name = format!("{}.d", stem.strip_prefix("lib").unwrap_or(stem));
        let beside = dir.join(name);
        if is_file_on_disk(&beside) {
            return Some(beside);
        }
        // Other crates only share the directory with this name.
        if dir.file_name()? == "deps" {
            return None;
        }
        let mut entries = fs::read_dir(dir).ok()?.flatten().map(|entry| entry.path());
        entries.find(|path| is_record(path))
    })?;
    let text = read_source_text(&record).ok()?;
    Some(sources_in_record(&text, working_dir))
}

/// Reads dependency information in the format of `make`. Every source file has a line of its own.
fn sources_in_record(text: &str, working_dir: &Path) -> Vec<PathBuf> {
    text.lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.strip_suffix(':'))
        .map(|path| {
            let path = working_dir.join(path.replace("\\ ", " "));
            if path.components().any(|part| part == Component::ParentDir) {
                canonicalize_best_effort(&path)
            } else {
                path
            }
        })
        .collect()
}

/// Returns the first problem in what Cargo has printed that is not just a crate with errors, all
/// of which are among the messages of the compiler. Such a line has no cause below it, unless the
/// compiler has crashed after the first error.
fn unexplained_problem(log: &str) -> Option<String> {
    let lines: Vec<&str> = log
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.is_empty())
        .collect();
    let is_error = |line: &str| line.starts_with("error");
    let is_explained = |index: usize| {
        lines[index].starts_with("error: could not compile ")
            && lines[index].contains(" due to ")
            && lines[index].contains(" previous error")
            && lines.get(index + 1) != Some(&"Caused by:")
    };
    if !lines.iter().any(|line| is_error(line)) {
        return Some("it does not say why".to_string());
    }
    let first = (0..lines.len()).find(|&index| is_error(lines[index]) && !is_explained(index))?;
    let problem = lines[first].strip_prefix("error: ").unwrap_or(lines[first]);
    let causes = lines[first + 1..]
        .iter()
        .take_while(|line| !is_error(line))
        .filter(|line| **line != "Caused by:")
        .take(3)
        .map(|line| format!("; {}", line.trim()));
    Some(std::iter::once(problem.to_string()).chain(causes).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp::verdict::CheckStatus;
    use serde_json::{json, Value};

    /// Workspace with a member and a package beside it, both with the same file names.
    struct Project {
        _dir: tempfile::TempDir,
        root: PathBuf,
        outside: PathBuf,
    }

    impl Project {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("create temp dir");
            let base = PathBuf::from(display_path(&canonicalize_best_effort(dir.path())));
            let (root, outside) = (base.join("work space"), base.join("outside"));
            for package in [&root, &outside] {
                fs::create_dir_all(package.join("src")).expect("create src");
                fs::write(package.join("Cargo.toml"), "").expect("write manifest");
                fs::write(package.join("src/lib.rs"), "").expect("write source");
            }
            Self {
                _dir: dir,
                root,
                outside,
            }
        }

        fn message(&self, package: &Path, message: Value) -> Value {
            json!({
                "reason": "compiler-message",
                "manifest_path": package.join("Cargo.toml"),
                "target": { "src_path": package.join("src/lib.rs") },
                "message": message,
            })
        }

        /// Artifact of a crate that was compiled from `sources`, or from nobody knows what.
        fn artifact(&self, package: &Path, sources: Option<&str>) -> Value {
            let out = package.join("target/debug/deps");
            fs::create_dir_all(&out).expect("create target");
            if let Some(sources) = sources {
                let record = format!("demo.rmeta: {sources}\n\n{sources}:\n\n# env-dep:A=b:\n");
                fs::write(out.join("demo-1.d"), record).expect("write record");
            }
            json!({
                "reason": "compiler-artifact",
                "package_id": "path+file:///demo#0.1.0",
                "manifest_path": package.join("Cargo.toml"),
                "target": { "src_path": package.join("src/lib.rs") },
                "filenames": [out.join("libdemo-1.rmeta")],
            })
        }

        fn report(&self, messages: &[Value], succeeded: bool, log: &str) -> CargoReport {
            let parse = |message: &Value| serde_json::from_value(message.clone()).expect("message");
            let output = RunOutput {
                messages: messages.iter().map(parse).collect(),
                log: log.to_string(),
                succeeded,
                interrupted: None,
            };
            let (root, now) = (self.root.clone(), SystemTime::now());
            CargoReport::new(output, root.clone(), root, Instant::now(), now).expect("report")
        }
    }

    /// Says why the compiler has not seen `file`, if so.
    fn uncovered(report: &CargoReport, file: &Path) -> Option<&'static str> {
        let (files, reason) = report.uncovered(&[file.to_path_buf()])?;
        assert_eq!((files.count, files.first), (1, display_path(file)));
        Some(reason)
    }

    const ONE_ERROR: &str = "error: could not compile `b` (lib) due to 1 previous error\n";

    fn finished(success: bool) -> Value {
        json!({ "reason": "build-finished", "success": success })
    }

    fn error_at(file: &str) -> Value {
        json!({
            "message": "mismatched types",
            "code": { "code": "E0308", "explanation": null },
            "level": "error",
            "spans": [span(file, "let wert: u8 = \"💥\", b;", [20, 21])],
            "children": [
                { "message": "consider this", "code": null, "level": "help", "spans": [] },
            ],
        })
    }

    fn span(file: &str, text: &str, columns: [u32; 2]) -> Value {
        json!({
            "file_name": file,
            "line_start": 3,
            "line_end": 3,
            "column_start": columns[0],
            "column_end": columns[1],
            "is_primary": true,
            "label": "expected `u8`",
            "text": [{ "text": text }],
            "expansion": null,
        })
    }

    #[test]
    fn messages_become_diagnostics() {
        let project = Project::new();
        let error = project.message(&project.root, error_at("src/lib.rs"));
        let report = project.report(&[error, finished(false)], false, ONE_ERROR);
        assert!(report.verdict.is_complete());
        let uri = path_to_uri(&project.root.join("src/lib.rs")).expect("uri");
        let summary = report.store.query(QueryTarget::File(&uri), 10);
        let item = &summary.diagnostics[0];
        assert_eq!(item.code.as_deref(), Some("E0308"));
        assert_eq!(
            item.message,
            "mismatched types\nexpected `u8`\nhelp: consider this"
        );
        // Characters outside of the basic plane count twice in the protocol.
        assert_eq!((item.range.start.line, item.range.start.character), (2, 20));
        assert_eq!(item.range.end.character, 21);
    }

    /// Both packages call their file `src/lib.rs`.
    #[test]
    fn packages_outside_of_the_workspace_are_told_apart() {
        let project = Project::new();
        let outside = &project.outside;
        let inner = project.root.join("src/lib.rs");
        let error = project.message(outside, error_at("src/lib.rs"));
        let report = project.report(&[error, finished(false)], false, "");
        let uri = path_to_uri(&inner).expect("uri");
        assert_eq!(
            report.store.errors_outside(QueryTarget::File(&uri)).len(),
            1
        );

        let artifact = project.artifact(outside, Some("src/lib.rs"));
        let report = project.report(&[artifact, finished(true)], true, "");
        assert!(uncovered(&report, &inner).is_some());
        assert_eq!(uncovered(&report, &outside.join("src/lib.rs")), None);
    }

    #[test]
    fn only_compiled_files_are_covered() {
        let project = Project::new();
        let lib = project.root.join("src/lib.rs");
        let artifact = project.artifact(&project.root, Some("src/lib.rs"));
        let report = project.report(&[artifact, finished(true)], true, "");
        assert!(report.verdict.is_complete());
        assert_eq!(uncovered(&report, &lib), None);
        let unlinked = uncovered(&report, &project.root.join("src/old.rs"));
        assert!(unlinked.is_some_and(|reason| reason.contains("not part of any crate")));

        fs::remove_dir_all(project.root.join("target")).expect("remove target");
        let artifact = project.artifact(&project.root, None);
        let report = project.report(&[artifact, finished(true)], true, "");
        let unknown = uncovered(&report, &lib);
        assert!(unknown.is_some_and(|reason| reason.contains("does not tell")));
    }

    #[test]
    fn files_of_a_crate_with_errors_are_only_covered_by_their_own() {
        let project = Project::new();
        let file = |name: &str| project.root.join("src").join(name);
        for name in ["fine.rs", "main.rs", "old.rs"] {
            fs::write(file(name), "").expect("write source");
        }
        let messages = [
            project.message(&project.root, error_at("src/lib.rs")),
            project.artifact(&project.root, Some("src/main.rs")),
            finished(false),
        ];
        let report = project.report(&messages, false, ONE_ERROR);
        let files = ["fine.rs", "lib.rs", "main.rs", "old.rs"].map(file);
        let (files, reason) = report.uncovered(&files).expect("uncovered files");
        assert_eq!(files.count, 2);
        assert_eq!(files.first, display_path(&file("fine.rs")));
        assert!(reason.contains("stopped at errors"), "{reason}");
    }

    #[test]
    fn failures_without_a_location_are_never_complete() {
        let project = Project::new();
        let mut unlocated = error_at("src/lib.rs");
        unlocated["spans"] = json!([]);
        unlocated["message"] = "linking with `cc` failed".into();
        let unlocated = project.message(&project.root, unlocated);
        let mut sums_up = error_at("src/lib.rs");
        sums_up["spans"] = json!([]);
        sums_up["message"] = "aborting due to 1 previous error".into();
        let sums_up = project.message(&project.root, sums_up);
        let located = project.message(&project.root, error_at("src/lib.rs"));

        let log = "warning: unused\nerror: failed to run custom build command\n\nCaused by:\n  \
                   exit code: 1\n";
        for (messages, log, status, reason) in [
            (
                vec![located.clone(), unlocated, finished(false)],
                "",
                CheckStatus::Partial,
                "linking with `cc` failed",
            ),
            (
                vec![finished(false)],
                log,
                CheckStatus::Partial,
                "failed to run custom build command; exit code: 1",
            ),
            (vec![], log, CheckStatus::Unavailable, "could not start"),
            // Killed after the first messages.
            (vec![sums_up.clone()], "", CheckStatus::Unavailable, ""),
            // An error in one crate does not explain why others were not compiled.
            (
                vec![located.clone(), finished(false)],
                "error: could not compile `b` (lib) due to 1 previous error\n\
                 error: failed to run custom build command for `a v0.1.0`\n\nCaused by:\n  \
                 exit code: 101\n",
                CheckStatus::Partial,
                "failed to run custom build command for `a v0.1.0`; exit code: 101",
            ),
            (
                vec![located.clone(), finished(false)],
                "error: could not compile `b` (lib) due to 1 previous error\n\
                 error: could not compile `a` (lib)\n\nCaused by:\n  \
                 process didn't exit successfully: `rustc` (signal: 6)\n",
                CheckStatus::Partial,
                "could not compile `a` (lib); process didn't exit successfully",
            ),
            (
                vec![located.clone(), finished(false)],
                "error: could not compile `b` (lib) due to 1 previous error\n\nCaused by:\n  \
                 process didn't exit successfully: `rustc` (signal: 6)\n",
                CheckStatus::Partial,
                "process didn't exit successfully",
            ),
            // Cargo itself was killed after the first error.
            (
                vec![located.clone()],
                "",
                CheckStatus::Partial,
                "ended early",
            ),
            // Cargo claims success, but its exit code says otherwise.
            (vec![finished(true)], "", CheckStatus::Partial, ""),
        ] {
            let verdict = project.report(&messages, false, log).verdict;
            assert_eq!(verdict.status, status, "{verdict:?}");
            assert!(verdict.reason.is_some_and(|text| text.contains(reason)));
        }
        let log = "warning: build failed, waiting for other jobs to finish...\n\
                   error: could not compile `b` (lib) due to 1 previous error\n\
                   error: could not compile `b` (lib test) due to 2 previous errors; 1 warning emitted\n";
        let messages = [located.clone(), sums_up, finished(false)];
        assert!(project.report(&messages, false, log).verdict.is_complete());
        // The run has failed, but nothing says why.
        let silent = project.report(&messages, false, "").verdict;
        assert_eq!(silent.status, CheckStatus::Partial);

        let mut crash = error_at("src/lib.rs");
        crash["level"] = "error: internal compiler error".into();
        let crash = project.message(&project.root, crash);
        let crash = project.report(&[crash, finished(false)], false, ONE_ERROR);
        let reason = crash.verdict.reason.expect("reason");
        assert!(reason.contains("the compiler crashed"), "{reason}");
    }

    #[test]
    fn records_list_sources_with_spaces_and_parents() {
        let root = &Project::new().root;
        let text = "target/x.d: src/lib.rs src/my\\ mod.rs\n\nsrc/lib.rs:\nsrc/my\\ mod.rs:\n\
                    /abs/gen.rs:\nsrc/../src/lib.rs:\n\n# env-dep:HOME=/x:\n";
        assert_eq!(sources_in_record(text, root).len(), 4);
    }

    #[test]
    fn edits_during_a_run_are_noticed_once() {
        let project = Project::new();
        let lib = project.root.join("src/lib.rs");
        let artifact = project.artifact(&project.root, Some("src/lib.rs"));
        let hour_ago = SystemTime::now() - Duration::from_secs(3600);
        for path in ["src/lib.rs", "Cargo.toml"] {
            let file = fs::File::options()
                .write(true)
                .open(project.root.join(path));
            file.and_then(|file| file.set_modified(hour_ago))
                .expect("set time");
        }
        let messages = [artifact, finished(true)];
        let mut known = HashMap::new();
        let report = project.report(&messages, true, "");
        assert!(!report.is_outdated(&mut known));

        fs::write(&lib, "fn edited() {}").expect("edit");
        assert!(report.is_outdated(&mut known));
        assert!(!report.is_outdated(&mut known));
        fs::write(&lib, "fn again() {}").expect("edit");
        assert!(report.is_outdated(&mut known));

        // Which files belong to a crate that does not compile is unknown.
        fs::write(project.root.join("src/new.rs"), "").expect("write file");
        let error = project.message(&project.root, error_at("src/lib.rs"));
        let broken = project.report(&[error, finished(false)], false, "");
        assert!(broken.is_outdated(&mut known));
        assert!(!broken.is_outdated(&mut known));
    }
}
