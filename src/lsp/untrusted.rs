//! Keeps language servers from running programs of a project that the user does not trust, and
//! tells when their results differ because of that.

use std::env;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::daemon::registry::{find_executable_in_dir, ResolvedServer};
use crate::daemon::root::Language;
use crate::daemon::trust::WithheldTools;
use crate::error::{FastLspError, Result};
use crate::lsp::client::default_initialization_options;
use crate::lsp::uri::{display_path, strip_windows_verbatim_prefix};

/// Python interpreters in the order in which Pyright tries them.
const PYTHONS: &[&str] = if cfg!(windows) {
    &["python"]
} else {
    &["python3", "python"]
};

/// Returns the `initializationOptions` for `server`.
///
/// By default, TypeScript servers load the compiler of the project, and basedpyright starts the
/// interpreter in its virtual environment.
pub fn initialization_options(server: &ResolvedServer, language: Language) -> Result<Value> {
    let mut options = default_initialization_options(language);
    let Some(withheld) = &server.withheld else {
        return Ok(options);
    };
    match language {
        Language::TypeScript | Language::JavaScript => {
            options["vtsls"]["autoUseWorkspaceTsdk"] = json!(!withheld.includes_root());
            // This server searches for a compiler up to the root of the file system.
            if server.known_preset_id() == Some("typescript-language-server") {
                match (find_tsserver(server), withheld.typescript_version()) {
                    (Some(tsserver), _) => {
                        options["tsserver"] = json!({ "path": display_path(&tsserver) });
                    }
                    (None, Some(_)) => {
                        return Err(FastLspError::Config(format!(
                            "typescript-language-server has no TypeScript of its own at {} and \
                             would run the one of the project; run 'npm install -g typescript' or \
                             add the project to trusted_workspaces",
                            display_path(&server.executable)
                        )))
                    }
                    (None, None) => {}
                }
            }
        }
        Language::Python if withheld.includes_root() => {
            options["python"]["pythonPath"] = json!(python_path(server.path_env.as_deref()));
        }
        Language::Python | Language::Rust | Language::Go => {}
    }
    Ok(options)
}

/// Finds the TypeScript package that is installed next to `server`.
fn find_tsserver(server: &ResolvedServer) -> Option<PathBuf> {
    // Windows launchers are not links to the script, but `launch_command` looks into them.
    let (program, args) = server.launch_command();
    let script = args
        .first()
        .map(Path::new)
        .filter(|script| script.is_absolute());
    let script = fs::canonicalize(script.unwrap_or(&program)).ok()?;
    script
        .ancestors()
        .skip(1)
        // Some systems have a wrapper in `bin` and the package in `lib`.
        .flat_map(|dir| [dir.to_path_buf(), dir.join("lib")])
        .map(|dir| dir.join("node_modules/typescript/lib/tsserver.js"))
        .find(|tsserver| tsserver.is_file())
}

/// Returns the interpreter that Pyright would find in `path`. Without any, returns a path that
/// does not exist, so that it does not look elsewhere.
fn python_path(path: Option<&OsStr>) -> String {
    let dirs: Vec<PathBuf> = env::split_paths(path.unwrap_or_default()).collect();
    PYTHONS
        .iter()
        .find_map(|name| {
            dirs.iter()
                .find_map(|dir| find_executable_in_dir(dir, name))
        })
        .map_or_else(
            || {
                let missing = env::temp_dir().join("fastlsp-no-python");
                display_path(&missing)
            },
            |python| strip_windows_verbatim_prefix(&python.to_string_lossy()),
        )
}

/// Returns why results for a Python project are not those of its own environment.
pub fn python_problem(withheld: &WithheldTools) -> Option<String> {
    let environment = withheld.python_environment()?;
    Some(format!(
        "the packages in {} were not used, because the project is not in trusted_workspaces",
        display_path(&environment)
    ))
}

/// Returns why results of TypeScript `used` are not those of the version of the project. The
/// used version may be unknown.
pub fn typescript_problem(withheld: &WithheldTools, used: Option<&str>) -> Option<String> {
    let expected = withheld.typescript_version()?;
    if used == Some(expected.as_str()) {
        return None;
    }
    let used = used.unwrap_or("of unknown version");
    Some(format!(
        "TypeScript {used} was used instead of TypeScript {expected} of the project, because the \
         project is not in trusted_workspaces"
    ))
}
