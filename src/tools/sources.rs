//! Finds the source files of a directory and what has to be asked to check all of them.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::Deserialize;

use crate::daemon::root::{
    canonicalize_best_effort, cargo_workspace_root, is_source_in_output, resolve_workspace,
    Language,
};
use crate::daemon::sync::read_source_text;
use crate::error::FastLspError;

/// Directory entries looked at. Larger directories are only checked in part.
const MAX_ENTRIES: usize = 50_000;

/// Files read at the same time. Opening them takes much longer than reading them, in particular
/// on Windows.
const READING_THREADS: usize = 4;

/// Source files found in a directory.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SourceFiles {
    /// Files that can be checked, sorted by path.
    pub files: Vec<PathBuf>,
    /// Files that cannot be checked because they are not UTF-8 text.
    pub skipped: usize,
    /// Some entries were not looked at: there were too many, or a directory cannot be read.
    pub truncated: bool,
}

/// One request that covers some of the files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckUnit {
    pub file: PathBuf,
    /// Number of files that the answer covers.
    pub files: usize,
    /// The answer is about all files of the project instead of only `file`.
    pub whole_project: bool,
}

/// Collects all source files below `dir`, leaving out dependencies and build output.
pub fn collect_source_files(dir: &Path) -> SourceFiles {
    let mut found = SourceFiles::default();
    let mut candidates = Vec::new();
    let mut entries_left = MAX_ENTRIES;
    let mut dirs = vec![(dir.to_path_buf(), false)];
    while let Some((dir, in_output)) = dirs.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            found.truncated = true;
            continue;
        };
        for entry in entries.flatten() {
            if entries_left == 0 {
                found.truncated = true;
                break;
            }
            entries_left -= 1;
            let path = entry.path();
            let is_dir = match entry.file_type() {
                Ok(kind) if kind.is_symlink() => {
                    // Linked directories may lead out of the workspace or back into it.
                    if path.is_dir() {
                        continue;
                    }
                    false
                }
                Ok(kind) => kind.is_dir(),
                Err(_) => {
                    found.truncated = true;
                    continue;
                }
            };
            if is_dir {
                match dir_kind(&path) {
                    DirKind::Ignored => {}
                    DirKind::Output => dirs.push((path, true)),
                    DirKind::Source => dirs.push((path, in_output)),
                }
            } else if is_source_file(&path, in_output) {
                candidates.push(path);
            }
        }
    }
    candidates.sort();
    keep_text_files(candidates, &mut found);
    found
}

enum DirKind {
    Source,
    /// Normally contains generated files, but may also contain modules.
    Output,
    Ignored,
}

fn dir_kind(path: &Path) -> DirKind {
    const IGNORED: &[&str] = &[
        ".git",
        "target",
        "node_modules",
        ".venv",
        "venv",
        "__pycache__",
        ".next",
        ".cache",
    ];
    match path.file_name().and_then(|name| name.to_str()) {
        Some(name) if IGNORED.contains(&name) => DirKind::Ignored,
        Some("dist" | "build") => DirKind::Output,
        _ => DirKind::Source,
    }
}

fn is_source_file(path: &Path, in_output: bool) -> bool {
    if in_output {
        is_source_in_output(path)
    } else {
        Language::from_path(path).is_ok()
    }
}

/// What reading a source file has shown.
#[derive(Clone, Copy)]
enum Content {
    Text,
    NotText,
    /// Deleted in the meantime.
    Gone,
}

fn content_of(file: &Path) -> Content {
    // Read to the end, because a wrong byte near it counts as well.
    match read_source_text(file) {
        Err(FastLspError::NotText(_)) => Content::NotText,
        Err(FastLspError::FileNotFound(_)) => Content::Gone,
        // Checking a file that cannot be read fails, which then is part of the result.
        _ => Content::Text,
    }
}

fn keep_text_files(candidates: Vec<PathBuf>, found: &mut SourceFiles) {
    let mut contents = vec![None; candidates.len()];
    if candidates.len() >= 2 * READING_THREADS {
        let share = candidates.len().div_ceil(READING_THREADS);
        std::thread::scope(|scope| {
            for (files, contents) in candidates.chunks(share).zip(contents.chunks_mut(share)) {
                let read = move || {
                    for (file, content) in files.iter().zip(contents) {
                        *content = Some(content_of(file));
                    }
                };
                // Without the thread, its share is read below.
                let _ = std::thread::Builder::new().spawn_scoped(scope, read);
            }
        });
    }
    for (file, content) in candidates.into_iter().zip(contents) {
        match content.unwrap_or_else(|| content_of(&file)) {
            Content::Text => found.files.push(file),
            Content::NotText => found.skipped += 1,
            Content::Gone => {}
        }
    }
}

/// Splits `files` into requests that together cover all of them.
///
/// Servers other than `rust-analyzer` only report on the files they are asked about, while one
/// run of the Rust compiler covers a whole Cargo workspace.
pub fn plan_check(files: &[PathBuf]) -> Vec<CheckUnit> {
    let mut units = Vec::new();
    let mut packages: BTreeMap<PathBuf, Vec<&PathBuf>> = BTreeMap::new();
    for file in files {
        let package = match Language::from_path(file) {
            Ok(Language::Rust) => resolve_workspace(file).ok().map(|key| key.manifest_root),
            _ => None,
        };
        match package {
            Some(package) => packages.entry(package).or_default().push(file),
            None => units.push(CheckUnit {
                file: file.clone(),
                files: 1,
                whole_project: false,
            }),
        }
    }

    while let Some((package, mut covered)) = packages.pop_first() {
        for member in workspace_members(&package) {
            covered.extend(packages.remove(&member).unwrap_or_default());
        }
        if let Some(file) = covered.first() {
            units.push(CheckUnit {
                file: file.to_path_buf(),
                files: covered.len(),
                whole_project: true,
            });
        }
    }
    units
}

/// Returns the directories of all packages that Cargo compiles together with the one in
/// `package`. Empty if Cargo cannot tell, for example because a manifest is invalid.
fn workspace_members(package: &Path) -> HashSet<PathBuf> {
    #[derive(Deserialize)]
    struct Metadata {
        packages: Vec<Package>,
    }
    #[derive(Deserialize)]
    struct Package {
        manifest_path: PathBuf,
    }

    // There is nothing to ask about a package that is not part of a workspace.
    if cargo_workspace_root(package) == package && !package.join("Cargo.toml").is_file() {
        return HashSet::new();
    }
    let mut cargo = Command::new("cargo");
    cargo
        .args([
            "metadata",
            "--no-deps",
            "--offline",
            "--format-version",
            "1",
        ])
        .current_dir(package)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        /// `CREATE_NO_WINDOW`: clients without a console would show one.
        const NO_WINDOW: u32 = 0x0800_0000;
        cargo.creation_flags(NO_WINDOW);
    }
    let metadata = cargo
        .output()
        .ok()
        .and_then(|output| serde_json::from_slice::<Metadata>(&output.stdout).ok());
    metadata
        .into_iter()
        .flat_map(|metadata| metadata.packages)
        .filter_map(|member| member.manifest_path.parent().map(canonicalize_best_effort))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, name: &str, content: &[u8]) -> PathBuf {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn all_source_files_are_found_and_others_counted() {
        const LATIN1: &[u8] = b"# caf\xe9\n";
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        assert_eq!(collect_source_files(root), SourceFiles::default());

        for ignored in [
            "photo.png",
            "node_modules/dep/index.js",
            "target/debug/build/x/out/gen.rs",
            "dist/bundle.js",
            "build/types.d.ts",
        ] {
            write(root, ignored, b"x");
        }
        assert_eq!(collect_source_files(root), SourceFiles::default());

        let expected = [
            write(root, "a/b/c/d/e/f/deep.py", b"x = 1\n"),
            write(root, "build/gen.rs", b"fn main() {}\n"),
            write(root, "src/index.ts", b"export {};\n"),
            write(root, "src/types.d.ts", b"export {};\n"),
        ];
        write(root, "legacy.py", LATIN1);
        write(root, "binary.py", b"\0\x01");
        let found = collect_source_files(root);
        assert_eq!(found.files, expected);
        assert_eq!((found.skipped, found.truncated), (2, false));
    }

    #[test]
    fn files_that_are_not_text_are_counted_across_threads() {
        let tmp = tempfile::tempdir().unwrap();
        // Only wrong after the part that is searched for a NUL.
        let late = [b"# ".repeat(8192).as_slice(), b"\xe9\n"].concat();
        for i in 0..50 {
            let content = if i % 5 == 0 {
                late.as_slice()
            } else {
                b"x = 1\n"
            };
            write(tmp.path(), &format!("m{i:03}.py"), content);
        }
        let found = collect_source_files(tmp.path());
        assert_eq!((found.files.len(), found.skipped), (40, 10));
    }

    #[test]
    fn one_request_covers_a_cargo_workspace_and_one_every_other_file() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let package = |name: &str| format!("[package]\nname = \"{name}\"\nedition = \"2021\"\n");
        write(
            &root,
            "Cargo.toml",
            b"[workspace]\nresolver = \"2\"\nmembers = [\"a\", \"b\"]\nexclude = [\"fuzz\"]\n",
        );
        for name in ["a", "b", "fuzz"] {
            write(
                &root,
                &format!("{name}/Cargo.toml"),
                package(name).as_bytes(),
            );
            write(&root, &format!("{name}/src/lib.rs"), b"");
        }
        write(&root, "a/src/x.rs", b"");
        write(&root, "tools/one.py", b"");
        write(&root, "tools/two.py", b"");

        let units = plan_check(&collect_source_files(&root).files);
        let units: Vec<_> = units
            .iter()
            .map(|unit| {
                let file = unit.file.strip_prefix(&root).unwrap().to_str().unwrap();
                (file.replace('\\', "/"), unit.files, unit.whole_project)
            })
            .collect();
        let expected = [
            ("tools/one.py", 1, false),
            ("tools/two.py", 1, false),
            ("a/src/lib.rs", 3, true),
            ("fuzz/src/lib.rs", 1, true),
        ];
        assert_eq!(
            units,
            expected.map(|(file, n, all)| (file.to_string(), n, all))
        );
    }
}
