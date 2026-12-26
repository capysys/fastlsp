//! End-to-end tests of what `check` and `hook` claim about their own results.
//!
//! See `support` for how the scripted server works. How the results compare to real compilers
//! is the subject of `scripts/truth-harness.mjs`.

mod support;

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{ExitCode, Output, Stdio};

use fastlsp::lsp::verdict::CheckStatus;
use fastlsp::tools::check::format_check_text;
use serde_json::{json, Value};
use support::{messages, wait_until, Cli, Daemon, Workspace};

const TESTS: &[(&str, fn())] = &[
    (
        "early_hints_do_not_stand_in_for_the_compiler",
        early_hints_do_not_stand_in_for_the_compiler,
    ),
    (
        "running_compiler_is_partial_and_never_clean",
        running_compiler_is_partial_and_never_clean,
    ),
    (
        "broken_project_is_unavailable",
        broken_project_is_unavailable,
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
        "late_compiler_log_is_waited_for",
        late_compiler_log_is_waited_for,
    ),
    (
        "missing_compiler_log_is_partial",
        missing_compiler_log_is_partial,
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
        "failed_checks_state_that_nothing_was_checked",
        failed_checks_state_that_nothing_was_checked,
    ),
];

fn main() -> ExitCode {
    support::run(TESTS)
}

const HINT: &str = "code is inactive due to #[cfg] directives";

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// Client of a Rust project, which finds the server on its `PATH`.
fn rust_cli(workspace: &Workspace, bin: &Path, limit_secs: u64) -> impl Fn(&[&str]) -> Output {
    let cli = Cli::with_indexing_timeout(workspace, limit_secs);
    let own_path = std::env::var_os("PATH").unwrap_or_default();
    let dirs = std::iter::once(bin.to_path_buf()).chain(std::env::split_paths(&own_path));
    let path = std::env::join_paths(dirs).expect("join PATH");
    move |args| {
        let mut command = cli.command(args);
        command.env("PATH", &path).output().expect("run fastlsp")
    }
}

/// The server answers at once with a hint, and the compiler finds the error a moment later.
fn early_hints_do_not_stand_in_for_the_compiler() {
    let (workspace, bin) = Workspace::rust("compiles");
    let daemon = Daemon::new();
    for round in 0..3 {
        for (text, found) in [
            ("broken", vec!["lib.rs is broken", HINT]),
            ("fine", vec![HINT]),
        ] {
            let file = workspace.write("lib.rs", &format!("// {text} {round}\n"));
            let params = json!({ "file": file });
            let request = daemon.start_from(Some(&bin), "lsp/check", params);
            let response = daemon.runtime.block_on(request).expect("request task");
            let summary: fastlsp::lsp::diagnostics::DiagnosticsSummary =
                serde_json::from_value(response.result.expect("result")).expect("summary");
            let mut reported = messages(&summary);
            reported.sort_by_key(|message| *message == HINT);
            assert_eq!(reported, found, "round {round}");
            assert_eq!(summary.status, CheckStatus::Complete);
            assert!(!summary.indexing);
        }
    }
}

fn running_compiler_is_partial_and_never_clean() {
    let (workspace, bin) = Workspace::rust("compiles");
    workspace.write("lib.rs", "// broken\n");
    workspace.signal("hold-compiler");
    let run = rust_cli(&workspace, &bin, 2);

    let check = run(&["check", "lib.rs"]);
    assert_eq!(check.status.code(), Some(3), "{check:?}");
    let text = stdout(&check);
    assert!(!text.contains("No diagnostics."), "{text}");
    assert!(
        text.contains("[status: partial | scope: file lib.rs only | "),
        "{text}"
    );

    let hook = run(&["hook", "--file", "lib.rs"]);
    assert_eq!(hook.status.code(), Some(3), "{hook:?}");
    let text = stdout(&hook);
    assert!(
        text.starts_with("[fastlsp] partial: no verdict on lib.rs (only this file): "),
        "{text}"
    );

    let json = run(&["check", "lib.rs", "--json"]);
    assert_eq!(json.status.code(), Some(3), "{json:?}");
    let report: Value = serde_json::from_slice(&json.stdout).expect("JSON report");
    assert_eq!(report["status"], "partial");
    assert_eq!(report["indexing"], true);
    assert_eq!(report["scope"]["kind"], "file");
}

fn broken_project_is_unavailable() {
    let (workspace, bin) = Workspace::rust("compiles");
    workspace.write("lib.rs", "// fine\n");
    workspace.signal("broken-project");
    let run = rust_cli(&workspace, &bin, 10);
    let check = run(&["check", "lib.rs"]);
    assert_eq!(check.status.code(), Some(1), "{check:?}");
    let text = stdout(&check);
    assert!(text.contains("[status: unavailable"), "{text}");
    assert!(text.contains("failed to load manifest"), "{text}");
    let hook = run(&["hook", "--file", "lib.rs"]);
    assert_eq!(hook.status.code(), Some(1), "{hook:?}");
    let text = stdout(&hook);
    assert!(
        text.starts_with("[fastlsp] unavailable: lib.rs was not checked: "),
        "{text}"
    );
}

/// The file itself has no error, but the compiler stopped at one of its callers.
fn broken_callers_make_the_result_partial() {
    let (workspace, bin) = Workspace::rust("compiles");
    workspace.write("lib.rs", "// fine\n");
    workspace.write("caller.rs", "// broken\n");
    let run = rust_cli(&workspace, &bin, 10);
    let check = run(&["check", "lib.rs"]);
    assert_eq!(check.status.code(), Some(3), "{check:?}");
    let text = stdout(&check);
    assert!(
        text.contains("[note: 1 error in other files, first "),
        "{text}"
    );
    assert!(text.contains("caller.rs is broken"), "{text}");
    assert!(text.contains("[status: partial"), "{text}");
}

/// The first check starts the compiler, which reads the files before the edit. Another check then
/// syncs the edit, so that the first one finds nothing left to send.
fn edits_during_a_compiler_run_are_never_called_clean() {
    const RUN: &str = "rust-analyzer/runFlycheck";
    let (workspace, bin) = Workspace::rust("compiles");
    workspace.write("lib.rs", "// fine\n");
    workspace.write("caller.rs", "// fine\n");
    let root = workspace.root().to_path_buf();
    let file = root.join("lib.rs");
    let daemon = Daemon::new();
    let start = |params: Value| daemon.start_from(Some(&bin), "lsp/check", params);
    let finish = |task: tokio::task::JoinHandle<fastlsp::ipc::IpcResponse>| -> fastlsp::lsp::diagnostics::DiagnosticsSummary {
        let response =
            daemon.runtime.block_on(task).expect("request task");
        serde_json::from_value(response.result.expect("result")).expect("summary")
    };
    let of_file = json!({ "file": file });
    let of_directory = json!({ "file": file, "workspace_wide": true, "directory": root });
    finish(start(of_file.clone()));

    for (params, edited) in [(&of_file, "lib.rs"), (&of_directory, "caller.rs")] {
        for _ in 0..3 {
            workspace.write(edited, "// fine\n");
            let runs = workspace.count(RUN);
            let first = start(params.clone());
            wait_until("compiler run", || workspace.count(RUN) > runs);
            std::thread::sleep(std::time::Duration::from_millis(50));
            workspace.write(edited, "// broken\n");
            let second = start(params.clone());
            for summary in [finish(first), finish(second)] {
                let error = format!("{edited} is broken");
                assert_eq!(summary.status, CheckStatus::Complete, "{summary:?}");
                assert!(messages(&summary).contains(&error.as_str()), "{summary:?}");
            }
        }
    }
}

fn late_compiler_log_is_waited_for() {
    let (workspace, bin) = Workspace::rust("compiles");
    workspace.write("lib.rs", "// fine\n");
    workspace.signal("late-log");
    let run = rust_cli(&workspace, &bin, 20);
    for _ in 0..2 {
        // Puts the log ahead of what the server announced.
        workspace.signal("silent-run");
        workspace.write("tool.rs", "// fine\n");
        let check = run(&["check", "lib.rs"]);
        assert_eq!(check.status.code(), Some(0), "{check:?}");
        workspace.write("tool.rs", "// unlocated\n");
        let check = run(&["check", "lib.rs"]);
        assert_eq!(check.status.code(), Some(3), "{check:?}");
        let text = stdout(&check);
        assert!(text.contains("tool.rs is unlocated"), "{text}");
    }
}

fn missing_compiler_log_is_partial() {
    let (workspace, bin) = Workspace::rust("compiles");
    workspace.write("lib.rs", "// fine\n");
    workspace.signal("no-log");
    let run = rust_cli(&workspace, &bin, 20);
    let check = run(&["check", "lib.rs"]);
    assert_eq!(check.status.code(), Some(3), "{check:?}");
    let text = stdout(&check);
    assert!(!text.contains("No diagnostics."), "{text}");
    assert!(text.contains("the log of rust-analyzer"), "{text}");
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
    let old: fastlsp::lsp::diagnostics::DiagnosticsSummary = serde_json::from_value(
        json!({ "diagnostics": [], "total_count": 0, "truncated_count": 0 }),
    )
    .expect("summary of an earlier version");
    let text = format_check_text(&old, None);
    assert!(text.starts_with("[status: partial"), "{text}");
}
