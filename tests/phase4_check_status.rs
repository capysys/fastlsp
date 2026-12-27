//! End-to-end tests of what `check` and `hook` claim about their own results.
//!
//! See `support` for how the scripted server works. How the results compare to real compilers
//! is the subject of `scripts/truth-harness.mjs`.

mod support;

use std::io::{BufRead, BufReader, Write};
use std::process::{ExitCode, Output, Stdio};
use std::time::{Duration, Instant};

use fastlsp::lsp::diagnostics::DiagnosticsSummary;
use fastlsp::lsp::verdict::CheckStatus;
use fastlsp::tools::check::format_check_text;
use serde_json::{json, Value};
use support::{wait_until, Cli, Daemon, Workspace};

const TESTS: &[(&str, fn())] = &[
    (
        "an_error_is_found_and_its_correction_as_well",
        an_error_is_found_and_its_correction_as_well,
    ),
    (
        "running_compiler_is_partial_and_never_clean",
        running_compiler_is_partial_and_never_clean,
    ),
    (
        "concurrent_checks_share_a_compiler_run",
        concurrent_checks_share_a_compiler_run,
    ),
    (
        "stopped_daemon_ends_the_compiler",
        stopped_daemon_ends_the_compiler,
    ),
    (
        "broken_project_is_unavailable",
        broken_project_is_unavailable,
    ),
    (
        "failed_build_script_is_partial",
        failed_build_script_is_partial,
    ),
    (
        "broken_callers_make_the_result_partial",
        broken_callers_make_the_result_partial,
    ),
    (
        "edits_during_a_compiler_run_are_never_called_clean",
        edits_during_a_compiler_run_are_never_called_clean,
    ),
    (
        "files_outside_of_every_crate_are_partial",
        files_outside_of_every_crate_are_partial,
    ),
    (
        "directories_are_only_complete_if_every_file_was_compiled",
        directories_are_only_complete_if_every_file_was_compiled,
    ),
    (
        "errors_elsewhere_do_not_hide_a_failed_build_script",
        errors_elsewhere_do_not_hide_a_failed_build_script,
    ),
    (
        "mistakes_in_the_configuration_of_any_package_are_reported",
        mistakes_in_the_configuration_of_any_package_are_reported,
    ),
    (
        "only_the_package_of_the_file_is_compiled",
        only_the_package_of_the_file_is_compiled,
    ),
    (
        "variables_of_the_client_reach_the_compiler",
        variables_of_the_client_reach_the_compiler,
    ),
    (
        "directory_check_covers_every_file",
        directory_check_covers_every_file,
    ),
    (
        "edited_tsconfig_restarts_the_server",
        edited_tsconfig_restarts_the_server,
    ),
    (
        "closed_files_are_read_again_after_an_edit",
        closed_files_are_read_again_after_an_edit,
    ),
    #[cfg(unix)]
    (
        "socket_path_that_is_too_long_is_reported",
        socket_path_that_is_too_long_is_reported,
    ),
    (
        "hook_states_its_status_on_every_outcome",
        hook_states_its_status_on_every_outcome,
    ),
    (
        "hook_does_not_wait_longer_than_told",
        hook_does_not_wait_longer_than_told,
    ),
    (
        "failed_checks_state_that_nothing_was_checked",
        failed_checks_state_that_nothing_was_checked,
    ),
];

fn main() -> ExitCode {
    support::run(TESTS)
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

type Task = tokio::task::JoinHandle<fastlsp::ipc::IpcResponse>;

/// Starts a check of `file`, or of the whole workspace next to it.
fn start_check(daemon: &Daemon, workspace: &Workspace, file: &str, whole: bool) -> Task {
    let root = workspace.root();
    let params = json!({
        "file": root.join(file),
        "workspace_root": root,
        "workspace_wide": whole,
        "directory": whole.then_some(root),
        "files": [root.join(file)],
    });
    daemon.start_exactly(None, "lsp/check", params)
}

fn finish(daemon: &Daemon, task: Task) -> DiagnosticsSummary {
    let response = daemon.runtime.block_on(task).expect("request task");
    let result = response.result.as_ref();
    let result = result.unwrap_or_else(|| panic!("{response:?}"));
    serde_json::from_value(result.clone()).expect("summary")
}

fn an_error_is_found_and_its_correction_as_well() {
    let workspace = Workspace::cargo();
    let daemon = Daemon::new();
    for round in 0..2 {
        // Only the borrow checker finds this.
        let text = format!(
            "pub fn moved(text: String) -> usize {{\n    drop(text);\n    text.len() + {round}\n}}\n"
        );
        workspace.write("src/lib.rs", &text);
        let found = finish(
            &daemon,
            start_check(&daemon, &workspace, "src/lib.rs", false),
        );
        assert_eq!(found.status, CheckStatus::Complete, "{found:?}");
        assert_eq!(found.package.as_deref(), Some("demo"));
        let error = &found.diagnostics[0];
        assert_eq!(error.code.as_deref(), Some("E0382"));
        assert_eq!(
            (error.range.start.line, error.range.start.character),
            (2, 4)
        );

        workspace.write(
            "src/lib.rs",
            &text.replace("drop(text)", "drop(text.clone())"),
        );
        let fixed = finish(
            &daemon,
            start_check(&daemon, &workspace, "src/lib.rs", false),
        );
        assert_eq!(fixed.status, CheckStatus::Complete, "{fixed:?}");
        assert!(!fixed.indexing && fixed.diagnostics.is_empty(), "{fixed:?}");
    }
    // No language server is needed for this.
    assert!(daemon.server_pids().is_empty());
}

fn running_compiler_is_partial_and_never_clean() {
    let workspace = Workspace::cargo();
    workspace.write("src/lib.rs", "pub fn wrong() -> u8 {\n    \"\"\n}\n");
    workspace.signal("hold");
    let cli = Cli::with_indexing_timeout(&workspace, 1);

    let check = cli.run(&["check", "src/lib.rs"]);
    assert_eq!(check.status.code(), Some(3), "{check:?}");
    let text = stdout(&check);
    assert!(!text.contains("No diagnostics."), "{text}");
    assert!(
        text.contains(
            "[status: partial | scope: file src/lib.rs only, compiled with package demo | "
        ),
        "{text}"
    );

    let hook = cli.run(&["hook", "--file", "src/lib.rs"]);
    assert_eq!(hook.status.code(), Some(3), "{hook:?}");
    let text = stdout(&hook);
    assert!(
        text.starts_with("[fastlsp] partial: no verdict on src/lib.rs (only this file, compiled with package demo): "),
        "{text}"
    );

    let json = cli.run(&["check", "src/lib.rs", "--json"]);
    assert_eq!(json.status.code(), Some(3), "{json:?}");
    let report: Value = serde_json::from_slice(&json.stdout).expect("JSON report");
    assert_eq!(report["status"], "partial");
    assert_eq!(report["indexing"], true);
    assert_eq!(report["scope"]["kind"], "file");
    assert_eq!(report["scope"]["package"], "demo");

    // The compiler goes on, so that waiting pays off.
    wait_until("compiler run", || workspace.compiler_runs() == 1);
    workspace.clear_signal("hold");
    wait_until("result", || {
        let check = cli.run(&["check", "src/lib.rs"]);
        check.status.code() == Some(0) && stdout(&check).contains("mismatched types")
    });
}

fn concurrent_checks_share_a_compiler_run() {
    let workspace = Workspace::cargo();
    workspace.signal("hold");
    let daemon = Daemon::new();
    let first = start_check(&daemon, &workspace, "src/lib.rs", false);
    wait_until("compiler run", || workspace.compiler_runs() == 1);
    // This run may already have read the files, so it is of no use for those who ask now.
    workspace.write("src/lib.rs", "pub fn wrong() -> u8 {\n    \"\"\n}\n");
    let others = [(); 3].map(|()| start_check(&daemon, &workspace, "src/lib.rs", false));
    std::thread::sleep(Duration::from_millis(100));
    workspace.clear_signal("hold");
    for task in others.into_iter().chain([first]) {
        let summary = finish(&daemon, task);
        assert_eq!(summary.status, CheckStatus::Complete, "{summary:?}");
        assert!(summary.has_errors(), "{summary:?}");
    }
    // The first one may have to look again.
    let runs = workspace.compiler_runs();
    assert!((2..=3).contains(&runs), "{runs} runs");
}

fn stopped_daemon_ends_the_compiler() {
    let workspace = Workspace::cargo();
    workspace.signal("hold");
    let cli = Cli::with_indexing_timeout(&workspace, 1);
    let check = cli.run(&["check", "src/lib.rs"]);
    assert_eq!(check.status.code(), Some(3), "{check:?}");
    wait_until("compiler run", || workspace.helper_is_running());
    let stop = cli.run(&["stop"]);
    assert!(stop.status.success(), "{stop:?}");
    wait_until("end of the compiler", || !workspace.helper_is_running());
}

fn broken_project_is_unavailable() {
    let workspace = Workspace::cargo();
    workspace.write(
        "Cargo.toml",
        "[package]\nname = \"demo\"\nedition = \"1066\"\n",
    );
    let cli = Cli::new(&workspace);
    let check = cli.run(&["check", "src/lib.rs"]);
    assert_eq!(check.status.code(), Some(1), "{check:?}");
    let text = stdout(&check);
    assert!(text.contains("[status: unavailable"), "{text}");
    assert!(text.contains("failed to parse manifest"), "{text}");
    let hook = cli.run(&["hook", "--file", "src/lib.rs"]);
    assert_eq!(hook.status.code(), Some(1), "{hook:?}");
    let text = stdout(&hook);
    assert!(
        text.starts_with("[fastlsp] unavailable: src/lib.rs was not checked: "),
        "{text}"
    );
}

fn failed_build_script_is_partial() {
    let workspace = Workspace::cargo();
    workspace.signal("fail-build");
    let daemon = Daemon::new();
    for whole in [false, true] {
        let task = start_check(&daemon, &workspace, "src/lib.rs", whole);
        let summary = finish(&daemon, task);
        assert_eq!(summary.status, CheckStatus::Partial, "{summary:?}");
        let reason = summary.reason.expect("reason");
        assert!(reason.contains("custom build command"), "{reason}");
    }
}

/// The file itself has no error, but the compiler stopped at one of its callers.
fn broken_callers_make_the_result_partial() {
    let workspace = Workspace::cargo();
    workspace.write("src/lib.rs", "mod caller;\nmod fine;\n");
    workspace.write("src/fine.rs", "pub fn rate() {}\n");
    workspace.write(
        "src/caller.rs",
        "pub fn call() -> u8 {\n    crate::fine::rate()\n}\n",
    );
    let check = Cli::new(&workspace).run(&["check", "src/fine.rs"]);
    assert_eq!(check.status.code(), Some(3), "{check:?}");
    let text = stdout(&check);
    // Both the library and its tests are compiled, which is no second error.
    assert!(
        text.contains("[note: 1 error in other files, first "),
        "{text}"
    );
    assert!(text.contains("caller.rs"), "{text}");
    assert!(text.contains("[status: partial"), "{text}");
}

/// The run has compiled `base` before the edit, and finishes without an error.
fn edits_during_a_compiler_run_are_never_called_clean() {
    let workspace = Workspace::cargo();
    let daemon = Daemon::new();
    for whole in [false, true] {
        workspace.write("base/src/lib.rs", "pub fn rate() -> u32 {\n    1\n}\n");
        workspace.signal("hold");
        let runs = workspace.compiler_runs();
        let task = start_check(&daemon, &workspace, "src/lib.rs", whole);
        wait_until("compiler run", || workspace.compiler_runs() > runs);
        workspace.write("base/src/lib.rs", "pub fn rate() -> u32 {\n    \"\"\n}\n");
        workspace.clear_signal("hold");
        let summary = finish(&daemon, task);
        assert_eq!(summary.status, CheckStatus::Partial, "{summary:?}");
        let error = if whole {
            summary.diagnostics.first()
        } else {
            summary.first_error_elsewhere.as_ref()
        };
        let error = error.unwrap_or_else(|| panic!("no error: {summary:?}"));
        assert!(error.message.starts_with("mismatched types"), "{error:?}");
    }
}

fn files_outside_of_every_crate_are_partial() {
    let workspace = Workspace::cargo();
    workspace.write(
        "src/lib.rs",
        "#[path = \"my mod.rs\"]\nmod mine;\n#[cfg(not(any(unix, windows)))]\nmod other;\n",
    );
    workspace.write("examples/show.rs", "fn main() {}\n");
    let daemon = Daemon::new();
    for (file, status) in [
        ("src/my mod.rs", CheckStatus::Complete),
        ("examples/show.rs", CheckStatus::Complete),
        ("build.rs", CheckStatus::Complete),
        ("src/other.rs", CheckStatus::Partial),
        ("src/forgotten.rs", CheckStatus::Partial),
    ] {
        if status == CheckStatus::Partial {
            workspace.write(file, "this is no code\n");
        } else if file == "src/my mod.rs" {
            workspace.write(file, "pub fn mine() {}\n");
        }
        let summary = finish(&daemon, start_check(&daemon, &workspace, file, false));
        assert_eq!(summary.status, status, "{file}: {summary:?}");
    }
}

fn directories_are_only_complete_if_every_file_was_compiled() {
    let workspace = Workspace::cargo();
    let cli = Cli::new(&workspace);
    let check = |dir: &str, code: i32| {
        let check = cli.run(&["check", dir]);
        assert_eq!(check.status.code(), Some(code), "{check:?}");
        stdout(&check)
    };
    let text = check(".", 0);
    assert!(
        text.contains("[status: complete | scope: 3 of 3 files in "),
        "{text}"
    );

    let forgotten = workspace.write("src/forgotten.rs", "this is no code\n");
    for (dir, scope) in [(".", "3 of 4 files in "), ("src", "1 of 2 files in ")] {
        let text = check(dir, 3);
        assert!(!text.contains("No diagnostics."), "{text}");
        assert!(
            text.contains(&format!("[status: partial | scope: {scope}")),
            "{text}"
        );
        assert!(text.contains("1 file affected, first "), "{text}");
        assert!(text.contains("forgotten.rs: "), "{text}");
    }

    // An error in another file is no excuse.
    workspace.write("base/src/lib.rs", "pub fn rate() -> u32 {\n    \"\"\n}\n");
    let text = check(".", 3);
    assert!(text.contains("mismatched types"), "{text}");
    assert!(
        text.contains("[status: partial | scope: 1 of 4 files in "),
        "{text}"
    );

    std::fs::remove_file(forgotten).expect("delete file");
    // Clients of 0.7.2 do not say which files they mean, so nobody knows whether all are covered.
    let daemon = Daemon::new();
    let params = json!({
        "file": workspace.root().join("src/lib.rs"),
        "workspace_root": workspace.root(),
        "workspace_wide": true,
        "directory": workspace.root(),
    });
    let summary = finish(&daemon, daemon.start_exactly(None, "lsp/check", params));
    let reason = summary.reason.as_deref().unwrap_or_default();
    assert!(reason.contains("version of the client"), "{summary:?}");
    assert_eq!(summary.status, CheckStatus::Partial, "{summary:?}");

    workspace.write("base/src/lib.rs", "pub fn rate() -> u32 {\n    1\n}\n");
    check(".", 0);
}

/// `demo` is never compiled because of its build script, and `other` has an error.
fn errors_elsewhere_do_not_hide_a_failed_build_script() {
    let workspace = Workspace::cargo();
    let manifest = std::fs::read_to_string(workspace.root().join("Cargo.toml")).expect("read");
    let manifest = manifest.replace("[workspace]\n", "[workspace]\nmembers = [\"other\"]\n");
    workspace.write("Cargo.toml", &manifest);
    workspace.write(
        "other/Cargo.toml",
        "[package]\nname = \"other\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    let wrong = "pub fn wrong() -> u8 {\n    \"\"\n}\n";
    workspace.write("other/src/lib.rs", wrong);
    workspace.write("src/lib.rs", wrong);
    workspace.signal("fail-build");
    let check = Cli::new(&workspace).run(&["check", "."]);
    assert_eq!(check.status.code(), Some(3), "{check:?}");
    let text = stdout(&check);
    assert!(text.contains("mismatched types"), "{text}");
    assert!(text.contains("[status: partial"), "{text}");
    assert!(text.contains("custom build command"), "{text}");
}

fn mistakes_in_the_configuration_of_any_package_are_reported() {
    let workspace = Workspace::cargo();
    workspace.write("base/fastlsp.toml", "[servers.rust]\npresset = \"x\"\n");
    let cli = Cli::new(&workspace);
    let expect_mistake = |target: &str| {
        let check = cli.run(&["check", target]);
        assert_eq!(check.status.code(), Some(1), "{target}: {check:?}");
        let text = stdout(&check);
        assert!(text.contains("unknown key 'presset'"), "{text}");
    };
    // The first file of the directory belongs to another package.
    for target in [".", "base", "base/src/lib.rs"] {
        expect_mistake(target);
    }
    // It is not the configuration of this file.
    let other = cli.run(&["check", "src/lib.rs"]);
    assert_eq!(other.status.code(), Some(0), "{other:?}");

    // The directory of a workspace without a package of its own.
    std::fs::rename(
        workspace.root().join("base/fastlsp.toml"),
        workspace.root().join("fastlsp.toml"),
    )
    .expect("move configuration");
    workspace.write("Cargo.toml", "[workspace]\nmembers = [\"base\"]\n");
    for file in ["src/lib.rs", "build.rs"] {
        std::fs::remove_file(workspace.root().join(file)).expect("delete file");
    }
    expect_mistake(".");
}

/// `default-members` make Cargo check another package in the same directory.
fn only_the_package_of_the_file_is_compiled() {
    let workspace = Workspace::cargo();
    let manifest = std::fs::read_to_string(workspace.root().join("Cargo.toml")).expect("read");
    let manifest = manifest.replace(
        "[workspace]\n",
        "[workspace]\ndefault-members = [\"base\"]\n",
    );
    workspace.write("Cargo.toml", &manifest);
    workspace.write("base/tests/broken.rs", "this is no code\n");
    let daemon = Daemon::new();
    for (file, package, has_errors) in [
        ("src/lib.rs", "demo", false),
        ("base/tests/broken.rs", "base", true),
    ] {
        let summary = finish(&daemon, start_check(&daemon, &workspace, file, false));
        assert_eq!(summary.status, CheckStatus::Complete, "{summary:?}");
        assert_eq!(summary.package.as_deref(), Some(package));
        assert_eq!(summary.has_errors(), has_errors, "{summary:?}");
    }
    let all = finish(
        &daemon,
        start_check(&daemon, &workspace, "src/lib.rs", true),
    );
    assert_eq!(all.package, None);
    assert!(all.has_errors(), "{all:?}");
}

fn variables_of_the_client_reach_the_compiler() {
    let workspace = Workspace::cargo();
    workspace.write(
        "src/lib.rs",
        "#[cfg(strict)]\ncompile_error!(\"too strict\");\n",
    );
    let cli = Cli::new(&workspace);
    for strict in [false, true, false] {
        let mut check = cli.command(&["check", "src/lib.rs"]);
        if strict {
            let flags = std::env::var("RUSTFLAGS").unwrap_or_default();
            check.env("RUSTFLAGS", format!("{flags} --cfg strict"));
        }
        let check = check.output().expect("run fastlsp");
        assert_eq!(check.status.code(), Some(0), "{check:?}");
        assert_eq!(stdout(&check).contains("too strict"), strict, "{check:?}");
    }
}

fn directory_check_covers_every_file() {
    let workspace = Workspace::new("analyzes-text");
    workspace.write("a.ts", "export const a = 1;\n");
    workspace.write("b.ts", "export const b = 1;\n");
    let last = workspace.write("c.ts", "export const broken = 1;\n");
    let cli = Cli::new(&workspace);
    let check = cli.run(&["check", "."]);
    assert_eq!(check.status.code(), Some(0), "{check:?}");
    let text = stdout(&check);
    assert!(text.contains("c.ts is broken"), "{text}");
    assert!(
        text.contains("[status: complete | scope: 3 of 3 files in "),
        "{text}"
    );

    std::fs::remove_file(last).expect("delete file");
    let text = stdout(&cli.run(&["check", "."]));
    assert!(text.starts_with("No diagnostics.\n"), "{text}");
    assert!(text.contains("2 of 2 files in "), "{text}");

    // One file that cannot be checked is enough to say so.
    std::fs::write(workspace.root().join("latin1.ts"), b"// caf\xe9\n").expect("write file");
    let check = cli.run(&["check", "."]);
    assert_eq!(check.status.code(), Some(3), "{check:?}");
    let text = stdout(&check);
    assert!(!text.contains("No diagnostics."), "{text}");
    assert!(
        text.contains("[status: partial | scope: 2 of 3 files in "),
        "{text}"
    );
}

fn edited_tsconfig_restarts_the_server() {
    let workspace = Workspace::new("analyzes-text");
    workspace.write("tsconfig.json", "{}");
    workspace.write("a.ts", "export const a = 1;\n");
    let cli = Cli::new(&workspace);
    let check = || {
        let check = cli.run(&["check", "a.ts"]);
        assert_eq!(check.status.code(), Some(0), "{check:?}");
    };
    check();
    workspace.write("package.json", "{}");
    check();
    assert_eq!(workspace.count("initialize"), 1);

    workspace.write("base.json", "{}");
    workspace.write("tsconfig.json", "{ \"extends\": \"./base.json\" }");
    check();
    assert_eq!(workspace.count("initialize"), 2);
    check();
    assert_eq!(workspace.count("initialize"), 2);
}

fn closed_files_are_read_again_after_an_edit() {
    let workspace = Workspace::new("reads-once");
    workspace.write("rates.ts", "export const rate = 1;\n");
    workspace.write("user.ts", "import { rate } from \"./rates\";\n");
    let cli = Cli::new(&workspace);
    let check = |expected: &str| {
        let check = cli.run(&["check", "user.ts"]);
        assert_eq!(check.status.code(), Some(0), "{check:?}");
        let text = stdout(&check);
        assert!(text.contains(expected), "{text}");
    };
    check("No diagnostics.");
    workspace.write("rates.ts", "broken\n");
    check("rates.ts is broken");
    workspace.write("rates.ts", "export const rate = 2;\n");
    check("No diagnostics.");
}

/// Such as below the default `TMPDIR` of macOS.
#[cfg(unix)]
fn socket_path_that_is_too_long_is_reported() {
    let workspace = Workspace::new("analyzes-text");
    workspace.write("main.ts", "export const a = 1;\n");
    let cli = Cli::new(&workspace);
    let runtime = workspace.root().join("node_modules").join("r".repeat(120));
    for args in [
        ["check", "main.ts"].as_slice(),
        ["hook", "--file", "main.ts"].as_slice(),
    ] {
        let mut command = cli.command(args);
        let output = command.env("XDG_RUNTIME_DIR", &runtime).output();
        let output = output.expect("run fastlsp");
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let text = format!(
            "{}{}",
            stdout(&output),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(text.contains("unavailable"), "{text}");
        assert!(text.contains("XDG_RUNTIME_DIR"), "{text}");
        assert!(!text.contains("No diagnostics."), "{text}");
    }
    // Nothing was started that could not be reached.
    assert_eq!(workspace.count("initialize"), 0);
}

fn hook_states_its_status_on_every_outcome() {
    let workspace = Workspace::new("analyzes-text");
    workspace.write("fine.ts", "export const a = 1;\n");
    workspace.write("wrong.ts", "export const broken = 1;\n");
    workspace.write("notes.txt", "text\n");
    let cli = Cli::new(&workspace);
    for (file, code, expected) in [
        (
            "fine.ts",
            0,
            "[fastlsp] complete: no errors in fine.ts (only this file)",
        ),
        (
            "wrong.ts",
            0,
            "[fastlsp] complete: 1 error in wrong.ts (only this file)\n  L1:1 wrong.ts is broken",
        ),
        (
            "gone.ts",
            1,
            "[fastlsp] unavailable: gone.ts was not checked: ",
        ),
        (
            "notes.txt",
            1,
            "[fastlsp] unavailable: notes.txt was not checked: ",
        ),
    ] {
        let hook = cli.run(&["hook", "--file", file]);
        assert_eq!(hook.status.code(), Some(code), "{hook:?}");
        let text = stdout(&hook);
        assert!(text.starts_with(expected), "{text}");
    }

    // The server cannot be started.
    let failing = Workspace::new("echo");
    failing.write("main.ts", "export const a = 1;\n");
    failing.signal("fail-start");
    failing.signal("exit-now");
    let hook = Cli::new(&failing).run(&["hook", "--file", "main.ts"]);
    assert_eq!(hook.status.code(), Some(1), "{hook:?}");
    let text = stdout(&hook);
    assert!(
        text.starts_with("[fastlsp] unavailable: main.ts was not checked: "),
        "{text}"
    );
}

fn hook_does_not_wait_longer_than_told() {
    let rust = Workspace::cargo();
    rust.signal("hold");
    // This server never gets to the end of loading.
    let typescript = Workspace::new("loads");
    typescript.write("main.ts", "export const a = 1;\n");
    for (workspace, file) in [(&rust, "src/lib.rs"), (&typescript, "main.ts")] {
        let cli = Cli::new(workspace);
        let started = Instant::now();
        let hook = cli.run(&["hook", "--file", file, "--max-wait", "1"]);
        let elapsed = started.elapsed();
        assert_eq!(hook.status.code(), Some(3), "{hook:?}");
        let expected = format!(
            "[fastlsp] partial: no verdict on {file} (only this file): no answer within 1 s"
        );
        assert!(stdout(&hook).starts_with(&expected), "{hook:?}");
        assert!(elapsed < Duration::from_secs(15), "{elapsed:?}");
    }
}

fn failed_checks_state_that_nothing_was_checked() {
    let workspace = Workspace::new("analyzes-text");
    workspace.write("fine.ts", "export const a = 1;\n");
    let cli = Cli::new(&workspace);
    let check = cli.run(&["check", "gone.ts"]);
    assert_eq!(check.status.code(), Some(1), "{check:?}");
    assert!(
        stdout(&check).starts_with("[status: unavailable"),
        "{check:?}"
    );
    let check = cli.run(&["check", "gone.ts", "--json"]);
    let report: Value = serde_json::from_slice(&check.stdout).expect("JSON report");
    assert_eq!(report["status"], "unavailable");

    let mut server = cli
        .command(&["mcp"])
        .stdin(Stdio::piped())
        .spawn()
        .expect("spawn MCP server");
    let mut stdin = server.stdin.take().expect("stdin");
    let mut replies = BufReader::new(server.stdout.take().expect("stdout"));
    for (path, is_error, status) in [
        (
            "fine.ts",
            false,
            "[status: complete | scope: file fine.ts only]",
        ),
        ("gone.ts", true, "[status: unavailable"),
    ] {
        let call = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "check", "arguments": { "path": path } }
        });
        writeln!(stdin, "{call}").expect("send call");
        let mut line = String::new();
        replies.read_line(&mut line).expect("read reply");
        let reply: Value = serde_json::from_str(&line).expect("reply JSON");
        assert_eq!(reply["result"]["isError"], is_error, "{reply}");
        let text = reply["result"]["content"][0]["text"].as_str();
        assert!(text.is_some_and(|text| text.contains(status)), "{reply}");
    }
    drop(stdin);
    server.wait().expect("MCP server exits");

    // An answer of a daemon that does not know about statuses is never called clean.
    let old: DiagnosticsSummary = serde_json::from_value(
        json!({ "diagnostics": [], "total_count": 0, "truncated_count": 0 }),
    )
    .expect("summary of an earlier version");
    let text = format_check_text(&old, None);
    assert!(text.starts_with("[status: partial"), "{text}");
}
