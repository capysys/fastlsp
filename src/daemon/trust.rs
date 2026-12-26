//! Decides which programs of a workspace may run.
//!
//! A workspace may be a fresh clone of somebody else's repository, so its programs only run after
//! the user has listed it in `trusted_workspaces` of the global configuration.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::daemon::files::read_text_within;
use crate::daemon::registry::GlobalConfig;
use crate::daemon::root::{
    canonicalize_best_effort, confine_path_to_workspace, enclosing_checkout, is_path_within_root,
};
use crate::error::FastLspError;

/// Directories that hold a Python environment by convention.
pub const VENV_DIRS: [&str; 3] = [".venv", "venv", ".conda"];

/// What the user allows to run in one workspace.
#[derive(Debug, Clone)]
pub struct WorkspaceTrust {
    /// The workspace directory and those around it that belong to the same git checkout, closest
    /// first.
    dirs: Vec<PathBuf>,
    /// The last one of `dirs` without links.
    boundary: PathBuf,
    /// Trusted directories that contain the workspace or lie in it.
    trusted: Vec<PathBuf>,
}

impl WorkspaceTrust {
    pub fn new(root: &Path, global: &GlobalConfig) -> Self {
        let checkout = enclosing_checkout(root).unwrap_or(root);
        let dirs = root
            .ancestors()
            .take_while(|dir| dir.starts_with(checkout))
            .map(Path::to_path_buf)
            .collect();
        let boundary = canonicalize_best_effort(checkout);
        let trusted = global
            .trusted_workspaces
            .iter()
            .filter_map(|dir| fs::canonicalize(dir).ok())
            .filter(|dir| {
                is_path_within_root(&boundary, dir) || is_path_within_root(dir, &boundary)
            })
            .collect();
        Self {
            dirs,
            boundary,
            trusted,
        }
    }

    /// Returns the directories that may contain tools for the workspace, closest first. None of
    /// them is above the root of the git checkout, or above the workspace outside of git.
    pub fn dirs(&self) -> &[PathBuf] {
        &self.dirs
    }

    pub fn boundary(&self) -> &Path {
        &self.boundary
    }

    /// Returns true unless `path` is part of a workspace that the user does not trust.
    pub fn allows(&self, path: &Path) -> bool {
        self.trusted.iter().any(|dir| passes_through(path, dir))
            || !passes_through(path, &self.boundary)
    }

    /// Returns true if the user trusts the directory of the project itself.
    pub fn is_trusted(&self) -> bool {
        self.dirs.first().is_some_and(|root| self.allows(root))
    }

    /// Returns the tools of the project that must not be used, or `None` if all of them may.
    pub fn withheld(&self) -> Option<WithheldTools> {
        let dirs: Vec<(PathBuf, bool)> = self
            .dirs
            .iter()
            .map(|dir| (dir.clone(), !self.allows(dir)))
            .collect();
        dirs.iter()
            .any(|(_, withheld)| *withheld)
            .then(|| WithheldTools {
                dirs,
                boundary: self.boundary.clone(),
            })
    }
}

/// Returns true if `path` is in `dir` or leads there or through it with links. A link in `dir` to
/// a program elsewhere counts, because whoever made the link chose the program.
fn passes_through(path: &Path, dir: &Path) -> bool {
    let parts: Vec<&Path> = path.ancestors().collect();
    // From the top, so that links in `dir` are not followed.
    let mut parts = parts.into_iter().rev();
    parts.any(|part| fs::canonicalize(part).is_ok_and(|part| is_path_within_root(&part, dir)))
}

/// Tools of an untrusted project that its language server has to do without.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WithheldTools {
    /// Directories that may have tools, closest first, and whether these must not be used.
    dirs: Vec<(PathBuf, bool)>,
    boundary: PathBuf,
}

impl WithheldTools {
    /// Returns true if this includes the directory of the project itself.
    pub fn includes_root(&self) -> bool {
        self.dirs.first().is_some_and(|(_, withheld)| *withheld)
    }

    /// Returns the Python environment of the project if it must not be used.
    pub fn python_environment(&self) -> Option<PathBuf> {
        self.dirs
            .iter()
            .flat_map(|(dir, withheld)| VENV_DIRS.map(|venv| (dir.join(venv), *withheld)))
            .find(
                |(venv, _)| match confine_path_to_workspace(venv, &self.boundary) {
                    Ok(venv) => venv.is_dir(),
                    // A link to somewhere else, where some tools keep all environments.
                    Err(err) => !matches!(err, FastLspError::FileNotFound(_)),
                },
            )
            .and_then(|(venv, withheld)| withheld.then_some(venv))
    }

    /// Returns the version of the TypeScript package of the project if it has one that must not be
    /// used.
    pub fn typescript_version(&self) -> Option<String> {
        let (manifest, withheld) = self.dirs.iter().find_map(|(dir, withheld)| {
            let manifest = dir.join("node_modules/typescript/package.json");
            match read_text_within(&self.boundary, &manifest) {
                Err(FastLspError::FileNotFound(_)) => None,
                read => Some((read.unwrap_or_default(), *withheld)),
            }
        })?;
        if !withheld {
            return None;
        }
        let version = serde_json::from_str::<Value>(&manifest)
            .ok()
            .and_then(|manifest| manifest["version"].as_str().map(str::to_string));
        Some(version.unwrap_or_else(|| "of unknown version".to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::root::tests::link_dir;

    fn trust(root: &Path, trusted: &[&Path]) -> WorkspaceTrust {
        let global = GlobalConfig {
            trusted_workspaces: trusted.iter().map(|dir| dir.to_path_buf()).collect(),
            ..GlobalConfig::default()
        };
        WorkspaceTrust::new(root, &global)
    }

    fn dir(path: PathBuf) -> PathBuf {
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn trust_covers_whole_directories_of_the_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let top = fs::canonicalize(tmp.path()).unwrap();
        let repo = dir(top.join("repo"));
        dir(repo.join(".git"));
        let package = dir(repo.join("packages/a"));
        let tool = dir(repo.join("tools"));
        let elsewhere = dir(top.join("elsewhere"));

        let none = trust(&package, &[]);
        assert_eq!(
            none.dirs(),
            [package.clone(), repo.join("packages"), repo.clone()]
        );
        assert!(!none.is_trusted());
        assert!(none.withheld().is_some());
        for path in [&package, &repo, &tool, &tool.join("missing")] {
            assert!(!none.allows(path), "{path:?}");
        }
        assert!(none.allows(&elsewhere));

        for parent in [&repo, &top] {
            let all = trust(&package, &[parent]);
            assert!(all.is_trusted() && all.allows(&tool));
            assert!(all.withheld().is_none());
        }
        let only_package = trust(&package, &[&package]);
        assert!(only_package.is_trusted());
        // The rest of the repository may still have tools that the package needs.
        dir(repo.join(".venv"));
        let withheld = only_package.withheld().unwrap();
        assert_eq!(withheld.python_environment(), Some(repo.join(".venv")));
        dir(package.join(".venv"));
        assert_eq!(withheld.python_environment(), None);
        assert!(!only_package.allows(&tool));
        for unrelated in [&elsewhere, &top.join("missing"), &tool] {
            assert!(!trust(&package, &[unrelated]).is_trusted());
        }
    }

    #[test]
    fn links_of_the_workspace_do_not_lead_to_trusted_programs() {
        let tmp = tempfile::tempdir().unwrap();
        let top = fs::canonicalize(tmp.path()).unwrap();
        let repo = dir(top.join("repo"));
        dir(repo.join(".git"));
        let bin = dir(repo.join("bin"));
        let elsewhere = dir(top.join("elsewhere"));
        assert!(link_dir(&elsewhere, &repo.join("out")));
        assert!(link_dir(&bin, &elsewhere.join("in")));

        for trusted in [None, Some(elsewhere.as_path())] {
            let trust = trust(&repo, trusted.as_slice());
            // The repository decides what is behind both.
            assert!(!trust.allows(&repo.join("out")));
            assert!(!trust.allows(&elsewhere.join("in")));
            assert!(trust.allows(&elsewhere));
        }
    }

    #[test]
    fn withheld_tools_are_described_without_running_them() {
        let tmp = tempfile::tempdir().unwrap();
        let top = fs::canonicalize(tmp.path()).unwrap();
        let repo = dir(top.join("repo"));
        dir(repo.join(".git"));
        let package = dir(repo.join("package"));
        dir(top.join(".venv"));
        let withheld = trust(&package, &[]).withheld().unwrap();
        assert_eq!(withheld.python_environment(), None);
        assert_eq!(withheld.typescript_version(), None);

        let outside = dir(top.join("environments"));
        assert!(link_dir(&outside, &repo.join("venv")));
        assert_eq!(withheld.python_environment(), Some(repo.join("venv")));
        let own = dir(package.join(".venv"));
        assert_eq!(withheld.python_environment(), Some(own));

        for (dir_of, manifest, version) in [
            (&repo, r#"{"version":"5.9.2"}"#, "5.9.2"),
            (&package, "{}", "of unknown version"),
        ] {
            let typescript = dir(dir_of.join("node_modules/typescript"));
            fs::write(typescript.join("package.json"), manifest).unwrap();
            assert_eq!(withheld.typescript_version().unwrap(), version);
        }
    }
}
