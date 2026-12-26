//! Keeps language servers from running programs of a project that the user does not trust, and
//! tells when their results differ because of that.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::daemon::registry::{find_executable_in_dir, ResolvedServer};
use crate::daemon::root::Language;
use crate::daemon::trust::{ProjectTypeScript, WithheldTools};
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
            let typescript = withheld.typescript();
            let is_withheld = matches!(typescript, Some(ProjectTypeScript::Withheld(_)));
            options["vtsls"]["autoUseWorkspaceTsdk"] =
                json!(!withheld.includes_root() && !is_withheld);
            // This server searches for a compiler up to the root of the file system.
            if server.known_preset_id() == Some("typescript-language-server") {
                let tsserver = match typescript {
                    Some(ProjectTypeScript::Allowed(tsserver)) => Some(tsserver),
                    _ => find_tsserver(server),
                };
                let tsserver = tsserver.ok_or_else(|| {
                    FastLspError::Config(format!(
                        "typescript-language-server has no TypeScript of its own at {} and would \
                         run any that it finds in or above the project; run \
                         'npm install -g typescript' or add the project to trusted_workspaces",
                        display_path(&server.executable)
                    ))
                })?;
                options["tsserver"] = json!({ "path": display_path(&tsserver) });
            }
        }
        Language::Python if withheld.includes_root() || withheld.python_environment().is_some() => {
            options["python"]["pythonPath"] = json!(python_path(server));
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
        .find(|tsserver| tsserver.is_file() && server.may_run(tsserver))
}

/// Returns the interpreter that Pyright would find in the `PATH` of `server`. Without any, returns
/// a path that does not exist, so that it does not look elsewhere.
fn python_path(server: &ResolvedServer) -> String {
    let dirs: Vec<PathBuf> =
        env::split_paths(server.path_env.as_deref().unwrap_or_default()).collect();
    PYTHONS
        .iter()
        .find_map(|name| {
            dirs.iter()
                .filter_map(|dir| find_executable_in_dir(dir, name))
                // `PATH` can contain links into the workspace.
                .find(|python| server.may_run(python))
        })
        .map_or_else(
            || {
                // Nobody can create a file below another one.
                display_path(&server.executable.join("no-python"))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::registry::{GlobalConfig, ResolutionSource};
    use crate::daemon::trust::WorkspaceTrust;

    /// A repository with a package, and a server that is installed outside of it.
    struct Fixture {
        _tmp: tempfile::TempDir,
        repo: PathBuf,
        package: PathBuf,
        bin: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let top = fs::canonicalize(tmp.path()).unwrap();
            let [repo, bin] = ["repo", "bin"].map(|name| top.join(name));
            let package = repo.join("package");
            for dir in [&repo.join(".git"), &package, &bin] {
                fs::create_dir_all(dir).unwrap();
            }
            fs::write(bin.join("server"), "").unwrap();
            Self {
                _tmp: tmp,
                repo,
                package,
                bin,
            }
        }

        /// Options for the server `preset_id` if the user trusts `trusted`.
        fn options(
            &self,
            preset_id: &str,
            language: Language,
            trusted: Option<&Path>,
        ) -> Result<Value> {
            let global = GlobalConfig {
                trusted_workspaces: trusted.map(Path::to_path_buf).into_iter().collect(),
                ..GlobalConfig::default()
            };
            let server = ResolvedServer {
                preset_id: preset_id.to_string(),
                executable: self.bin.join("server"),
                args: Vec::new(),
                source: ResolutionSource::SystemPath,
                path_env: Some(self.bin.clone().into_os_string()),
                environment: Vec::new(),
                withheld: WorkspaceTrust::new(&self.package, &global).withheld(),
            };
            initialization_options(&server, language)
        }
    }

    fn install_typescript(dir: &Path) -> PathBuf {
        let tsserver = dir.join("node_modules/typescript/lib/tsserver.js");
        fs::create_dir_all(tsserver.parent().unwrap()).unwrap();
        fs::write(&tsserver, "").unwrap();
        tsserver
    }

    #[test]
    fn trust_in_a_package_does_not_cover_the_compiler_of_its_repository() {
        let fixture = Fixture::new();
        let auto_use = |trusted| {
            let options = fixture.options("vtsls", Language::TypeScript, trusted);
            options.unwrap()["vtsls"]["autoUseWorkspaceTsdk"].clone()
        };
        let package = Some(fixture.package.as_path());
        assert_eq!(auto_use(package), true);
        // Without a manifest, it still works.
        install_typescript(&fixture.repo);
        assert_eq!(auto_use(package), false);
        assert_eq!(auto_use(None), false);
        assert_eq!(auto_use(Some(&fixture.repo)), true);
        install_typescript(&fixture.package);
        assert_eq!(auto_use(package), true);
        assert_eq!(auto_use(None), false);
    }

    #[test]
    fn typescript_language_server_never_searches_for_a_compiler_itself() {
        let id = "typescript-language-server";
        let fixture = Fixture::new();
        let options = |trusted| fixture.options(id, Language::TypeScript, trusted);
        let package = Some(fixture.package.as_path());
        // It would search up to the root of the file system.
        for trusted in [None, package] {
            let err = options(trusted).unwrap_err().to_string();
            assert!(err.contains("no TypeScript of its own"), "{err}");
        }
        install_typescript(&fixture.repo);
        for trusted in [None, package] {
            options(trusted).unwrap_err();
        }
        let own = install_typescript(&fixture.package);
        options(None).unwrap_err();
        assert_eq!(
            options(package).unwrap()["tsserver"]["path"],
            display_path(&own)
        );
        let global = install_typescript(&fixture.bin);
        assert_eq!(
            options(None).unwrap()["tsserver"]["path"],
            display_path(&global)
        );
    }

    #[test]
    fn trust_in_a_package_does_not_cover_the_python_of_its_repository() {
        let fixture = Fixture::new();
        let python = |trusted| {
            let options = fixture.options("basedpyright", Language::Python, trusted);
            options.unwrap()["python"]["pythonPath"].clone()
        };
        let package = Some(fixture.package.as_path());
        assert_eq!(python(package), Value::Null);
        fs::create_dir(fixture.repo.join(".venv")).unwrap();
        assert!(python(package).is_string());
        assert_eq!(python(Some(&fixture.repo)), Value::Null);
        fs::create_dir(fixture.package.join(".venv")).unwrap();
        assert_eq!(python(package), Value::Null);
        assert!(python(None).is_string());
    }

    /// Other users can write to directories such as `/tmp`.
    #[test]
    fn nobody_can_provide_a_missing_interpreter() {
        let fixture = Fixture::new();
        let options = fixture.options("pyright", Language::Python, None).unwrap();
        let python = PathBuf::from(options["python"]["pythonPath"].as_str().unwrap());
        assert!(python.is_absolute());
        let made = fs::create_dir_all(python.parent().unwrap())
            .and_then(|()| fs::write(&python, "#!/bin/sh\n"));
        let _ = fs::remove_file(&python);
        assert!(made.is_err(), "{python:?} was created");
    }

    #[test]
    fn interpreters_linked_from_the_workspace_are_not_used() {
        let fixture = Fixture::new();
        let name = format!("{}{}", PYTHONS[0], env::consts::EXE_SUFFIX);
        let theirs = fixture.repo.join(&name);
        fs::write(&theirs, "").unwrap();
        let link = fixture.bin.join(&name);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&theirs, fs::Permissions::from_mode(0o755)).unwrap();
            std::os::unix::fs::symlink(&theirs, &link).unwrap();
        }
        #[cfg(windows)]
        if let Err(err) = std::os::windows::fs::symlink_file(&theirs, &link) {
            assert!(env::var_os("GITHUB_ACTIONS").is_none(), "{err}");
            eprintln!("skipped, because links to files need developer mode: {err}");
            return;
        }
        let options = fixture.options("pyright", Language::Python, None).unwrap();
        assert_ne!(options["python"]["pythonPath"], display_path(&link));
    }
}
