//! End-to-end proofs for `docs/SECURITY.md`. Each test plays a hostile repository, or a user
//! with secrets in the environment.
//!
//! See `support` for how the scripted server works.

mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Output};

use fastlsp::lsp::uri::path_to_uri;
use serde_json::{json, Value};
use support::{install_server, messages, wait_until, Cli, Daemon, Workspace};

const TESTS: &[(&str, fn())] = &[
    (
        "servers_of_the_workspace_are_not_run",
        servers_of_the_workspace_are_not_run,
    ),
    (
        "servers_above_the_git_root_are_not_run",
        servers_above_the_git_root_are_not_run,
    ),
    (
        "path_entries_in_the_workspace_are_not_searched",
        path_entries_in_the_workspace_are_not_searched,
    ),
    (
        "cargo_of_the_workspace_is_not_run",
        cargo_of_the_workspace_is_not_run,
    ),
    (
        "trusted_workspaces_use_their_own_tools",
        trusted_workspaces_use_their_own_tools,
    ),
    (
        "workspaces_cannot_provide_the_configuration_of_the_user",
        workspaces_cannot_provide_the_configuration_of_the_user,
    ),
    (
        "libraries_of_the_workspace_are_not_loaded",
        libraries_of_the_workspace_are_not_loaded,
    ),
    #[cfg(windows)]
    (
        "binaries_named_by_a_repository_are_not_opened",
        binaries_named_by_a_repository_are_not_opened,
    ),
    (
        "results_without_the_tools_of_the_project_are_not_complete",
        results_without_the_tools_of_the_project_are_not_complete,
    ),
    (
        "variables_named_by_the_user_are_passed_on",
        variables_named_by_the_user_are_passed_on,
    ),
    (
        "servers_do_not_inherit_secrets",
        servers_do_not_inherit_secrets,
    ),
    (
        "compilers_do_not_inherit_secrets",
        compilers_do_not_inherit_secrets,
    ),
    (
        "daemon_does_not_inherit_secrets",
        daemon_does_not_inherit_secrets,
    ),
    (
        "requests_have_to_name_their_workspace",
        requests_have_to_name_their_workspace,
    ),
    (
        "links_out_of_the_workspace_are_rejected",
        links_out_of_the_workspace_are_rejected,
    ),
    #[cfg(windows)]
    (
        "network_and_device_paths_are_never_opened",
        network_and_device_paths_are_never_opened,
    ),
    (
        "code_outside_of_the_workspace_is_not_quoted",
        code_outside_of_the_workspace_is_not_quoted,
    ),
    (
        "configuration_linked_from_elsewhere_is_not_quoted",
        configuration_linked_from_elsewhere_is_not_quoted,
    ),
    ("oversized_files_are_not_read", oversized_files_are_not_read),
    (
        "oversized_configuration_is_not_read",
        oversized_configuration_is_not_read,
    ),
    ("statistics_contain_no_code", statistics_contain_no_code),
];

fn main() -> ExitCode {
    support::run(TESTS)
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

const VENV_BIN: &str = if cfg!(windows) {
    ".venv/Scripts"
} else {
    ".venv/bin"
};

// --- Executables -------------------------------------------------------------

/// Checks `file` and returns the text of the result, which may be a failure.
fn check_with(daemon: &Daemon, client_path: Option<&Path>, file: &Path) -> String {
    let request = daemon.start_from(client_path, "lsp/check", json!({ "file": file }));
    let response = daemon.runtime.block_on(request).expect("request task");
    format!("{response:?}")
}

fn servers_of_the_workspace_are_not_run() {
    let typescript = Workspace::new("echo");
    let python = Workspace::python("echo");
    for (workspace, bin, server, file) in [
        (&typescript, "node_modules/.bin", "vtsls", "main.ts"),
        (&python, VENV_BIN, "pyright-langserver", "main.py"),
        (
            &python,
            "node_modules/.bin",
            "pyright-langserver",
            "main.py",
        ),
    ] {
        let trace = workspace.outside("was-run");
        install_server(&workspace.root().join(bin), server, Some(&trace));
        let file = workspace.write(file, "shared = 1;\n");
        let result = check_with(&Daemon::new(), None, &file);
        assert!(!trace.exists(), "{bin}/{server} was run: {result}");
        // The installed one works.
        assert!(result.contains("from server"), "{result}");
    }
}

fn servers_above_the_git_root_are_not_run() {
    let workspace = Workspace::new("echo");
    fs::create_dir(workspace.root().join(".git")).expect("create .git");
    let trace = workspace.outside("was-run");
    install_server(
        &workspace.outside("node_modules/.bin"),
        "vtsls",
        Some(&trace),
    );
    let file = workspace.write("main.ts", "shared = 1;\n");
    let result = check_with(&Daemon::new(), None, &file);
    assert!(!trace.exists(), "{result}");
    assert!(result.contains("from server"), "{result}");
}

fn path_entries_in_the_workspace_are_not_searched() {
    let (workspace, _) = Workspace::rust("echo");
    let trace = workspace.outside("was-run");
    let bin = workspace.root().join("tools");
    // Even asking it for its version would run it.
    install_server(&bin, "rust-analyzer", Some(&trace));
    let file = workspace.write("main.rs", "fn shared() {}\n");
    let daemon = Daemon::new();
    let request = daemon.start_from(Some(&bin), "lsp/outline", json!({ "file": file }));
    let response = daemon.runtime.block_on(request).expect("request task");
    assert!(!trace.exists(), "{response:?}");
}

fn cargo_of_the_workspace_is_not_run() {
    let workspace = Workspace::cargo();
    let trace = workspace.outside("was-run");
    let bin = workspace.root().join("tools");
    // Rust only starts `.exe` files by a bare name, and this binary leaves its trace itself.
    install_cargo(&bin);
    let own_path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::iter::once(bin).chain(std::env::split_paths(&own_path));
    let path = std::env::join_paths(path).expect("join PATH");
    let cli = Cli::new(&workspace);
    let check = |target: &str| {
        cli.command(&["check", target])
            .env("PATH", &path)
            .env("FASTLSP_TEST_TRACE", &trace)
            .output()
            .expect("run fastlsp")
    };
    for target in ["src/lib.rs", "."] {
        let output = check(target);
        assert!(!trace.exists(), "{output:?}");
        // The installed one was run instead.
        assert_eq!(output.status.code(), Some(0), "{output:?}");
    }
    cli.trust(workspace.root());
    let output = check("src/lib.rs");
    assert!(trace.exists(), "{output:?}");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
}

/// Installs this binary as `cargo`.
fn install_cargo(bin: &Path) {
    fs::create_dir_all(bin).expect("create bin dir");
    let name = format!("cargo{}", std::env::consts::EXE_SUFFIX);
    let this = std::env::current_exe().expect("test binary path");
    fs::copy(this, bin.join(name)).expect("install cargo");
}

fn trusted_workspaces_use_their_own_tools() {
    for trusted in [false, true] {
        let workspace = Workspace::new("asks-configuration");
        let trace = workspace.outside("was-run");
        let bin = workspace.root().join("node_modules/.bin");
        install_server(&bin, "vtsls", Some(&trace));
        workspace.write("main.ts", "shared = 1;\n");
        let cli = Cli::new(&workspace);
        if trusted {
            cli.trust(workspace.root());
        }
        cli.expect_partial_check("main.ts");
        assert_eq!(trace.exists(), trusted);
        // The server is told whether to load the compiler of the project.
        wait_until("configuration response", || {
            workspace.state("responses").ends_with('\n')
        });
        let responses = workspace.state("responses");
        assert_eq!(responses, format!("[{{}},{trusted},null]\n"));
    }
}

/// Containers and sandboxes may have no home directory.
fn workspaces_cannot_provide_the_configuration_of_the_user() {
    let workspace = Workspace::new("echo");
    let trace = workspace.outside("was-run");
    let bin = workspace.root().join("node_modules/.bin");
    install_server(&bin, "vtsls", Some(&trace));
    workspace.write("main.ts", "shared = 1;\n");
    let trust = format!(
        "[security]\ntrusted_workspaces = ['{}']\n",
        fastlsp::lsp::uri::display_path(workspace.root())
    );
    workspace.write("fastlsp-config.toml", &trust);
    fs::create_dir(workspace.root().join("fastlsp")).expect("create dir");
    workspace.write("fastlsp/config.toml", &trust);
    for relative in [None, Some(".")] {
        let cli = Cli::new(&workspace);
        let mut check = cli.command(&["check", "main.ts"]);
        for name in ["APPDATA", "USERPROFILE", "HOME", "XDG_CONFIG_HOME"] {
            check.env_remove(name);
            if let Some(dir) = relative {
                check.env(name, dir);
            }
        }
        let output = check.output().expect("run fastlsp");
        assert!(!trace.exists(), "{relative:?}: {output:?}");
        assert!(text(&output).contains("main.ts"), "{output:?}");
    }
}

/// Asking `rust-analyzer` for its version runs it as well.
fn libraries_of_the_workspace_are_not_loaded() {
    let (workspace, tools) = Workspace::rust("loads");
    workspace.signal("finish-indexing");
    workspace.write("lib.rs", "fn shared() {}\n");
    let library = workspace.root().join("lib");
    fs::create_dir(&library).expect("create lib");
    let dump = workspace.outside("probe-environment");
    let own_path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::iter::once(tools).chain(std::env::split_paths(&own_path));
    let cli = Cli::new(&workspace);
    let mut outline = cli.command(&["outline", "lib.rs"]);
    outline
        .env("PATH", std::env::join_paths(path).expect("join PATH"))
        .env("FASTLSP_TEST_DUMP", &dump);
    for name in ["LD_LIBRARY_PATH", "DYLD_LIBRARY_PATH", "VIRTUAL_ENV"] {
        outline.env(name, &library);
    }
    let output = outline.output().expect("run fastlsp");
    let environment = fs::read_to_string(&dump).expect("rust-analyzer was asked");
    for name in ["LD_LIBRARY_PATH", "DYLD_LIBRARY_PATH", "VIRTUAL_ENV"] {
        assert!(!environment.contains(name), "{name}: {output:?}");
    }
}

#[cfg(windows)]
fn binaries_named_by_a_repository_are_not_opened() {
    let workspace = Workspace::new("echo");
    workspace.write("main.ts", "shared = 1;\n");
    let cli = Cli::new(&workspace);
    let pipe = Pipe::new("binary");
    for allowlist in ["", "allowlisted_binaries = ['C:\\tools\\lsp.exe']\n"] {
        cli.configure(&format!("[security]\n{allowlist}"));
        for prefix in PIPE_PREFIXES {
            let path = pipe.path(prefix);
            for config in [
                format!("binary = '{path}'\n"),
                format!("[servers.typescript]\ncommand = '{path}'\n"),
            ] {
                workspace.write("fastlsp.toml", &config);
                let output = cli.run(&["check", "main.ts"]);
                assert!(!pipe.was_opened(), "{path} was opened: {output:?}");
                assert_eq!(output.status.code(), Some(1), "{output:?}");
                let text = text(&output);
                assert!(text.contains("is not allowlisted"), "{text}");
            }
        }
    }
}

/// Checks `file` and asserts whether the result is complete, or else why not.
#[track_caller]
fn expect_status(cli: &Cli, file: &str, problem: Option<&str>) {
    let output = cli.run(&["check", file]);
    let code = if problem.is_some() { 3 } else { 0 };
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    let text = text(&output);
    assert!(
        text.contains(problem.unwrap_or("status: complete")),
        "{text}"
    );
}

fn results_without_the_tools_of_the_project_are_not_complete() {
    let python = Workspace::python("analyzes-in-slices");
    python.write("main.py", "a = 1\n");
    let cli = Cli::new(&python);
    expect_status(&cli, "main.py", None);
    fs::create_dir(python.root().join(".venv")).expect("create .venv");
    expect_status(
        &cli,
        "main.py",
        Some(".venv were not used, because the project is not in trusted_workspaces"),
    );
    let trusting = Cli::new(&python);
    trusting.trust(python.root());
    expect_status(&trusting, "main.py", None);

    // The scripted server claims to use TypeScript 5.9.2.
    let typescript = Workspace::new("reads-once");
    typescript.write("rates.ts", "export const rate = 1;\n");
    typescript.write("user.ts", "import { rate } from \"./rates\";\n");
    let package = typescript.root().join("node_modules/typescript");
    fs::create_dir_all(&package).expect("create package");
    let cli = Cli::new(&typescript);
    expect_status(&cli, "user.ts", None);
    for (manifest, problem) in [
        (r#"{"version":"5.9.2"}"#, None),
        (
            r#"{"version":"5.8.3"}"#,
            Some("TypeScript 5.9.2 was used instead of TypeScript 5.8.3"),
        ),
        ("{", Some("instead of TypeScript of unknown version")),
    ] {
        fs::write(package.join("package.json"), manifest).expect("write manifest");
        expect_status(&cli, "user.ts", problem);
    }
}

// --- Environment -------------------------------------------------------------

/// Variables with the kinds of secrets found on the machines of developers.
const SECRETS: &[(&str, &str)] = &[
    ("GITHUB_TOKEN", "sentinel-1"),
    ("GH_PAT", "sentinel-2"),
    ("AWS_ACCESS_KEY_ID", "sentinel-3"),
    ("AWS_SECRET_ACCESS_KEY", "sentinel-4"),
    ("NPM_TOKEN", "sentinel-5"),
    ("CARGO_REGISTRY_TOKEN", "sentinel-6"),
    ("CARGO_REGISTRIES_PRIVATE_TOKEN", "sentinel-7"),
    ("DATABASE_URL", "postgres://admin:sentinel-8@db/prod"),
    ("HTTPS_PROXY", "http://user:sentinel-9@proxy:8080"),
    ("SSH_AUTH_SOCK", "/tmp/sentinel-10"),
    ("SSH_CONNECTION", "sentinel-11"),
    ("GIT_SSH_COMMAND", "ssh -i sentinel-12"),
    ("npm_config__authToken", "sentinel-13"),
    ("UV_INDEX_PRIVATE_PASSWORD", "sentinel-14"),
    ("PIP_INDEX_URL", "https://user:sentinel-15@pypi.example"),
    ("MY_COMPANY_LICENSE", "sentinel-16"),
    ("FASTLSP_TEST_SECRET", "sentinel-17"),
];

fn assert_no_secrets(environment: &str) {
    let leaked: Vec<&str> = environment
        .lines()
        .filter(|line| line.contains("sentinel"))
        .collect();
    assert!(leaked.is_empty(), "{leaked:#?}");
    let names: Vec<String> = environment
        .lines()
        .filter_map(|line| Some(line.split_once('=')?.0.to_ascii_uppercase()))
        .collect();
    for (secret, _) in SECRETS {
        assert!(!names.contains(&secret.to_ascii_uppercase()), "{secret}");
    }
    // Otherwise nothing would work.
    assert!(names.iter().any(|name| name == "PATH"), "{names:?}");
}

fn servers_do_not_inherit_secrets() {
    let workspace = Workspace::new("echo");
    workspace.write("main.ts", "shared = 1;\n");
    let cli = Cli::new(&workspace);
    let output = cli
        .command(&["check", "main.ts"])
        .envs(SECRETS.iter().copied())
        .env("RUSTFLAGS", "--cfg kept")
        .output()
        .expect("run fastlsp");
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    let environment = workspace.state("environment");
    assert_no_secrets(&environment);
    assert!(environment.contains("--cfg kept"), "{environment}");
    assert_searches_no_current_directory(&environment);
}

fn compilers_do_not_inherit_secrets() {
    let workspace = Workspace::cargo();
    let library = workspace.root().join("lib");
    fs::create_dir(&library).expect("create lib");
    let output = Cli::new(&workspace)
        .command(&["check", "src/lib.rs"])
        .envs(SECRETS.iter().copied())
        .env("LD_PRELOAD", library.join("hook.so"))
        .env("NODE_PATH", &library)
        .output()
        .expect("run fastlsp");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let environment = workspace.state("environment");
    assert!(environment.contains("CARGO_PKG_NAME"), "{environment}");
    assert_no_secrets(&environment);
    for name in ["LD_PRELOAD", "NODE_PATH"] {
        assert!(!environment.contains(name), "{environment}");
    }
}

/// Windows programs that look for a command, such as `python`, try the project first by default.
fn assert_searches_no_current_directory(environment: &str) {
    let expected = "NoDefaultCurrentDirectoryInExePath=1";
    assert_eq!(
        environment.lines().any(|line| line == expected),
        cfg!(windows),
        "{environment}"
    );
}

fn variables_named_by_the_user_are_passed_on() {
    let workspace = Workspace::new("echo");
    workspace.write("main.ts", "shared = 1;\n");
    let cli = Cli::new(&workspace);
    cli.configure("[security]\npass_env = [\"MY_COMPANY_LICENSE\"]\n");
    let output = cli
        .command(&["check", "main.ts"])
        .envs(SECRETS.iter().copied())
        .output()
        .expect("run fastlsp");
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    let environment = workspace.state("environment");
    let (named, others): (Vec<&str>, Vec<&str>) = environment
        .lines()
        .partition(|line| line.starts_with("MY_COMPANY_LICENSE="));
    assert_eq!(named.len(), 1, "{environment}");
    assert_no_secrets(&others.join("\n"));
}

fn daemon_does_not_inherit_secrets() {
    let workspace = Workspace::new("echo");
    let dump = workspace.outside("daemon-environment");
    let this = std::env::current_exe().expect("test binary path");
    let started = Command::new(this)
        .arg("--start-daemon")
        .envs(SECRETS.iter().copied())
        .env("FASTLSP_TEST_DUMP", &dump)
        .env("FASTLSP_MAX_SERVERS", "3 \u{e9}")
        .output()
        .expect("start daemon");
    assert!(started.status.success(), "{started:?}");
    wait_until("environment of the daemon", || dump.exists());
    let environment = fs::read_to_string(&dump).expect("read environment");
    assert_no_secrets(&environment);
    assert!(environment.contains("FASTLSP_MAX_SERVERS=3 \u{e9}"));
    assert_searches_no_current_directory(&environment);
}

// --- Files -------------------------------------------------------------------

/// Links the directory `link` to `target`. Every user may create junctions on Windows.
fn link_dir(link: &Path, target: &Path) {
    #[cfg(windows)]
    {
        let made = Command::new("cmd.exe")
            .args(["/C", "mklink", "/J"])
            .args([link, target].map(fastlsp::lsp::uri::display_path))
            .output()
            .expect("run mklink");
        assert!(made.status.success(), "{made:?}");
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).expect("create link");
}

/// Links the file `link` to `target`. Returns false if this user may not.
fn link_file(link: &Path, target: &Path) -> bool {
    #[cfg(windows)]
    if let Err(err) = std::os::windows::fs::symlink_file(target, link) {
        assert!(std::env::var_os("GITHUB_ACTIONS").is_none(), "{err}");
        eprintln!("skipped, because links to files need developer mode: {err}");
        return false;
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).expect("create link");
    true
}

/// Workspace with the directory `linked`, which leads to `secret.ts` outside of it.
fn workspace_with_link(behavior: &str) -> (Workspace, PathBuf) {
    let workspace = Workspace::new(behavior);
    let outside = workspace.outside("private");
    fs::create_dir(&outside).expect("create dir");
    fs::write(outside.join("secret.ts"), "const sentinel = 1;\n").expect("write secret");
    link_dir(&workspace.root().join("linked"), &outside);
    (workspace, outside)
}

const REQUESTS: &[&str] = &["lsp/check", "lsp/outline", "lsp/impact", "lsp/context"];

fn requests_have_to_name_their_workspace() {
    let (workspace, _) = workspace_with_link("echo");
    let inside = workspace.write("main.ts", "const sentinel = 1;\n");
    let daemon = Daemon::new();
    for file in [&inside, &workspace.root().join("linked").join("secret.ts")] {
        for method in REQUESTS {
            for root in [Value::Null, json!(""), json!(7)] {
                let mut params = json!({ "file": file, "symbol": "sentinel" });
                if !root.is_null() {
                    params["workspace_root"] = root;
                }
                let request = daemon.start_exactly(None, method, params);
                let response = daemon.runtime.block_on(request).expect("request task");
                let error = response.error.expect(method).message;
                assert!(error.contains("'workspace_root'"), "{method}: {error}");
            }
        }
    }
    assert_eq!(workspace.count("initialize"), 0);
}

fn links_out_of_the_workspace_are_rejected() {
    let (workspace, outside) = workspace_with_link("echo");
    let daemon = Daemon::new();
    let mut files = vec![
        workspace.root().join("linked").join("secret.ts"),
        outside.join("secret.ts"),
        workspace.root().join("../private/secret.ts"),
    ];
    let link = workspace.root().join("link.ts");
    if link_file(&link, &outside.join("secret.ts")) {
        files.push(link);
    }
    for file in &files {
        for method in REQUESTS {
            let params = json!({
                "file": file,
                "symbol": "sentinel",
                "workspace_root": workspace.root()
            });
            let error = daemon.request(method, params).error.expect(method).message;
            let expected = "security policy violation: ";
            assert!(error.starts_with(expected), "{method}: {error}");
        }
    }
    // The files of a directory are named one by one.
    let manifest = "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n";
    workspace.write("Cargo.toml", manifest);
    let own = workspace.write("src/lib.rs", "");
    for (files, directory) in [
        (vec![own.clone(), outside.join("a.rs")], workspace.root()),
        (vec![workspace.root().join("linked/a.rs")], workspace.root()),
        (vec![own.clone()], &outside),
    ] {
        let params = json!({
            "file": own,
            "workspace_root": workspace.root(),
            "workspace_wide": true,
            "directory": directory,
            "files": files,
        });
        let error = daemon.request("lsp/check", params).error.expect("error");
        let expected = "security policy violation: ";
        assert!(error.message.starts_with(expected), "{error:?}");
    }
    let cli = Cli::new(&workspace);
    for args in [
        ["check", "linked/secret.ts"].as_slice(),
        &["outline", "linked/secret.ts"],
        &["impact", "linked/secret.ts", "sentinel"],
        &["context", "linked/secret.ts", "sentinel"],
        &["hook", "--file", "linked/secret.ts"],
        &["check", "linked"],
    ] {
        let output = cli.run(args);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let text = text(&output);
        assert!(text.contains("security policy violation"), "{text}");
    }
    assert_eq!(workspace.count("initialize"), 0);
}

/// Opening a path on another machine already tells it who the user is. A pipe stands in for the
/// other machine, because it notices every attempt to open it.
#[cfg(windows)]
struct Pipe {
    name: String,
    runtime: tokio::runtime::Runtime,
    pipe: tokio::net::windows::named_pipe::NamedPipeServer,
}

/// Ways to write the directory of a pipe.
#[cfg(windows)]
const PIPE_PREFIXES: [&str; 4] = [
    r"\\.\pipe",
    r"\\localhost\pipe",
    r"\\?\UNC\localhost\pipe",
    "//localhost/pipe",
];

#[cfg(windows)]
impl Pipe {
    fn new(name: &str) -> Self {
        let name = format!("fastlsp-security-{}-{name}.ts", std::process::id());
        let runtime = tokio::runtime::Runtime::new().expect("build runtime");
        let pipe = runtime.block_on(async {
            tokio::net::windows::named_pipe::ServerOptions::new()
                .first_pipe_instance(true)
                // The default would hide what this test is about.
                .reject_remote_clients(false)
                .create(format!(r"\\.\pipe\{name}"))
                .expect("create pipe")
        });
        Self {
            name,
            runtime,
            pipe,
        }
    }

    fn path(&self, prefix: &str) -> String {
        let separator = if prefix.contains('\\') { '\\' } else { '/' };
        format!("{prefix}{separator}{}", self.name)
    }

    fn was_opened(&self) -> bool {
        let limit = std::time::Duration::from_millis(100);
        let connect = async { tokio::time::timeout(limit, self.pipe.connect()).await };
        self.runtime.block_on(connect).is_ok()
    }
}

#[cfg(windows)]
fn network_and_device_paths_are_never_opened() {
    let workspace = Workspace::new("echo");
    workspace.write("main.ts", "shared = 1;\n");
    let cli = Cli::new(&workspace);
    let pipe = Pipe::new("path");
    for prefix in PIPE_PREFIXES {
        let path = pipe.path(prefix);
        for args in [
            ["check", &path].as_slice(),
            &["outline", &path],
            &["hook", "--file", &path],
        ] {
            let output = cli.run(args);
            assert_eq!(output.status.code(), Some(1), "{output:?}");
            assert!(!pipe.was_opened(), "{path} was opened: {output:?}");
            let text = text(&output);
            assert!(text.contains("security policy violation"), "{text}");
        }

        // A repository can only name a path itself in the file that points to its git directory.
        workspace.write(".git", &format!("gitdir: {path}\n"));
        cli.expect_partial_check("main.ts");
        fs::remove_file(workspace.root().join(".git")).expect("remove .git");
        cli.run(&["stop"]);
        assert!(!pipe.was_opened(), "{path} was opened as a git directory");
    }
}

fn code_outside_of_the_workspace_is_not_quoted() {
    let (workspace, outside) = workspace_with_link("points-elsewhere");
    workspace.write("main.ts", "const shared = 1;\n");
    let cli = Cli::new(&workspace);
    let secret = outside.join("secret.ts");
    let linked = workspace.root().join("linked").join("secret.ts");
    for target in [&secret, &linked] {
        let uri = path_to_uri(target).expect("URI");
        workspace.set_state("elsewhere", &uri);
        for tool in ["context", "impact"] {
            let output = cli.run(&[tool, "main.ts", "shared"]);
            let text = text(&output);
            // The location itself is what was asked for.
            assert!(text.contains("secret.ts"), "{text}");
            assert!(!text.contains("sentinel"), "{text}");
        }
    }
    // Code of the workspace still is.
    let own = path_to_uri(&workspace.root().join("main.ts")).expect("URI");
    workspace.set_state("elsewhere", &own);
    for tool in ["context", "impact"] {
        let text = text(&cli.run(&[tool, "main.ts", "shared"]));
        assert!(text.contains("const shared = 1;"), "{text}");
    }
}

fn configuration_linked_from_elsewhere_is_not_quoted() {
    let workspace = Workspace::new("echo");
    let secret = workspace.outside("credentials");
    fs::write(&secret, "sentinel of the user\n").expect("write secret");
    let config = workspace.root().join("fastlsp.toml");
    fs::remove_file(&config).expect("remove config");
    if !link_file(&config, &secret) {
        return;
    }
    workspace.write("main.ts", "shared = 1;\n");
    let output = Cli::new(&workspace).run(&["check", "main.ts"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let text = text(&output);
    assert!(!text.contains("sentinel"), "{text}");
    assert!(text.contains("security policy violation"), "{text}");
}

/// More than fastlsp reads of any file.
const OVERSIZED: usize = 16 * 1024 * 1024 + 1;

fn oversized_files_are_not_read() {
    let workspace = Workspace::new("echo");
    workspace.write("huge.ts", &" ".repeat(OVERSIZED));
    workspace.write("small.ts", "shared = 1;\n");
    let cli = Cli::new(&workspace);
    for args in [
        ["check", "huge.ts"].as_slice(),
        &["outline", "huge.ts"],
        &["hook", "--file", "huge.ts"],
    ] {
        let output = cli.run(args);
        assert_eq!(output.status.code(), Some(1), "{:?}", output.status);
        let text = text(&output);
        assert!(text.contains("larger than"), "{text}");
    }

    // They are never left out silently.
    let output = cli.run(&["check", ".", "--json"]);
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    let summary: Value = serde_json::from_slice(&output.stdout).expect("JSON report");
    assert_eq!(summary["status"], "partial", "{summary}");
    assert_eq!(summary["skipped_files"], 1, "{summary}");
    assert_eq!(summary["scope"]["files_total"], 2, "{summary}");
    let daemon = Daemon::new();
    let small = daemon.check(&workspace.root().join("small.ts"));
    assert_eq!(messages(&small).len(), 1);
}

fn oversized_configuration_is_not_read() {
    let workspace = Workspace::new("echo");
    workspace.write("fastlsp.toml", &"#\n".repeat(OVERSIZED / 2 + 1));
    workspace.write("main.ts", "shared = 1;\n");
    let output = Cli::new(&workspace).run(&["check", "main.ts"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let text = text(&output);
    assert!(text.contains("larger than"), "{text}");
}

// --- Data on disk --------------------------------------------------------------

/// The ledger of the statistics and its journal, which has the latest calls.
fn statistics_contain_no_code() {
    let workspace = Workspace::new("echo");
    workspace.write("main.ts", "export const sentinel = 'sentinel';\n");
    let cli = Cli::new(&workspace);
    let mut shown = String::new();
    for args in [
        ["check", "main.ts"].as_slice(),
        &["outline", "main.ts"],
        &["impact", "main.ts", "sentinel"],
        &["context", "main.ts", "sentinel"],
        &["hook", "--file", "main.ts"],
    ] {
        shown.push_str(&text(&cli.run(args)));
    }
    assert!(shown.contains("sentinel"), "{shown}");

    let mut recorded = text(&cli.run(&["stats", "--json"]));
    for tool in ["check", "outline", "impact", "context", "hook"] {
        assert!(recorded.contains(&format!("\"{tool}\"")), "{recorded}");
    }
    for entry in fs::read_dir(cli.home.path()).expect("read home") {
        let entry = entry.expect("directory entry");
        if entry.file_name().to_string_lossy().starts_with("stats") {
            recorded.push_str(&fs::read_to_string(entry.path()).expect("read statistics"));
        }
    }
    assert!(!recorded.contains("sentinel"), "{recorded}");
}
