//! End-to-end tests of requests to servers that are still loading a project, and of finding
//! servers in the workspace and on the `PATH` of the client.
//!
//! See `support` for how the scripted server works.

mod support;

use std::path::Path;
use std::process::{Command, ExitCode, Output};
use std::time::{Duration, Instant};

use fastlsp::lsp::uri::display_path;
use fastlsp::tools::INDEXING_WARNING;
use serde_json::{json, Value};
use support::{install_server, wait_until, Cli, Daemon, Workspace};

const TESTS: &[(&str, fn())] = &[
    (
        "typescript_references_wait_for_the_project",
        typescript_references_wait_for_the_project,
    ),
    (
        "python_references_wait_for_the_source_scan",
        python_references_wait_for_the_source_scan,
    ),
    (
        "rust_references_wait_for_a_quiescent_server",
        rust_references_wait_for_a_quiescent_server,
    ),
    (
        "references_are_requested_again_if_they_made_the_server_load_more",
        references_are_requested_again_if_they_made_the_server_load_more,
    ),
    (
        "empty_outline_is_requested_again_once_loaded",
        empty_outline_is_requested_again_once_loaded,
    ),
    (
        "symbols_of_the_server_locate_the_requested_one",
        symbols_of_the_server_locate_the_requested_one,
    ),
    (
        "impact_notes_configs_outside_of_the_default_project",
        impact_notes_configs_outside_of_the_default_project,
    ),
    (
        "cli_marks_incomplete_results_with_a_warning_and_exit_code",
        cli_marks_incomplete_results_with_a_warning_and_exit_code,
    ),
    (
        "cli_accepts_empty_results_of_a_loaded_server",
        cli_accepts_empty_results_of_a_loaded_server,
    ),
    (
        "mcp_marks_incomplete_results_and_filters_references",
        mcp_marks_incomplete_results_and_filters_references,
    ),
    (
        "running_daemon_finds_servers_on_the_path_of_the_client",
        running_daemon_finds_servers_on_the_path_of_the_client,
    ),
    (
        "directory_check_skips_files_that_are_not_text",
        directory_check_skips_files_that_are_not_text,
    ),
    (
        "errors_name_the_file_without_internals",
        errors_name_the_file_without_internals,
    ),
    (
        "status_is_an_alias_of_the_daemon_option",
        status_is_an_alias_of_the_daemon_option,
    ),
    (
        "doctor_reports_installed_servers",
        doctor_reports_installed_servers,
    ),
    (
        "doctor_tells_which_programs_run",
        doctor_tells_which_programs_run,
    ),
];

fn main() -> ExitCode {
    support::run(TESTS)
}

/// All references the scripted server knows of once it has loaded the project.
const ALL_REFERENCES: usize = 4;

fn reference_count(result: &Value) -> usize {
    result["references"].as_array().expect("references").len()
}

/// Requests references while the project is loading, and lets it finish a moment later.
fn expect_complete_references(workspace: &Workspace, client_path: Option<&Path>, file: &Path) {
    let daemon = Daemon::new();
    let params = json!({ "file": file, "symbol": "shared" });
    let request = daemon.start_from(client_path, "lsp/impact", params.clone());
    wait_until("document to be opened", || {
        workspace.count("textDocument/didOpen") == 1
    });
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(workspace.count("textDocument/references"), 0);
    workspace.signal("finish-indexing");

    let response = daemon.runtime.block_on(request).expect("request task");
    let result = response.result.expect("references");
    assert_eq!(result["indexing"], false);
    assert_eq!(reference_count(&result), ALL_REFERENCES);
    assert_eq!(workspace.count("textDocument/references"), 1);

    // Nothing is waited for anymore, and the server is asked just once.
    let started = Instant::now();
    let request = daemon.start_from(client_path, "lsp/impact", params);
    let response = daemon.runtime.block_on(request).expect("request task");
    let result = response.result.expect("references");
    assert_eq!(reference_count(&result), ALL_REFERENCES);
    assert_eq!(workspace.count("textDocument/references"), 2);
    assert!(started.elapsed() < Duration::from_secs(1));
}

fn typescript_references_wait_for_the_project() {
    let workspace = Workspace::new("loads");
    let file = workspace.write("main.ts", "export const shared = 1;\n");
    expect_complete_references(&workspace, None, &file);
}

fn python_references_wait_for_the_source_scan() {
    let workspace = Workspace::python("loads");
    let file = workspace.write("main.py", "shared = 1\n");
    expect_complete_references(&workspace, None, &file);
}

fn rust_references_wait_for_a_quiescent_server() {
    let (workspace, bin) = Workspace::rust("loads");
    let file = workspace.write("main.rs", "fn shared() {}\n");
    expect_complete_references(&workspace, Some(&bin), &file);
}

fn references_are_requested_again_if_they_made_the_server_load_more() {
    let workspace = Workspace::new("loads-on-demand");
    let daemon = Daemon::new();
    let file = workspace.write("main.ts", "export const shared = 1;\n");
    let result = daemon.expect_ok("lsp/impact", json!({ "file": file, "symbol": "shared" }));
    assert_eq!(reference_count(&result), ALL_REFERENCES);
    assert_eq!(result["indexing"], false);
    assert_eq!(workspace.count("textDocument/references"), 2);
}

fn empty_outline_is_requested_again_once_loaded() {
    let workspace = Workspace::new("loads");
    let file = workspace.write("main.ts", "export const shared = 1;\n");
    let daemon = Daemon::new();
    let request = daemon.start("lsp/outline", json!({ "file": file }));
    wait_until("first attempt", || {
        workspace.count("textDocument/documentSymbol") == 1
    });
    workspace.signal("finish-indexing");
    let response = daemon.runtime.block_on(request).expect("request task");
    let result = response.result.expect("symbols");
    assert_eq!(result["symbols"][0]["name"], "shared");
    assert_eq!(result["indexing"], false);
}

fn symbols_of_the_server_locate_the_requested_one() {
    let workspace = Workspace::new("loads");
    workspace.signal("finish-indexing");
    // The server declares `shared` at the start of the document.
    let text = "shared: 1;\n// shared\nconst shared = 2;\nshared;\n";
    let file = workspace.write("main.ts", text);
    let daemon = Daemon::new();
    for method in ["lsp/impact", "lsp/context"] {
        for (symbol, line_hint, line) in [
            ("shared", None, 0),
            ("SHARED", None, 0),
            ("shared", Some(2), 0),
            ("shared", Some(4), 3),
        ] {
            let params = json!({ "file": file, "symbol": symbol, "line_hint": line_hint });
            let result = daemon.expect_ok(method, params);
            assert_eq!(result["position"]["line"], line, "{symbol} {line_hint:?}");
            assert_eq!(result["symbol"], "shared");
        }
    }
}

fn impact_notes_configs_outside_of_the_default_project() {
    let workspace = Workspace::new("echo");
    workspace.write("main.ts", "export const shared = 1;\n");
    workspace.write("tsconfig.json", "{ \"files\": [], /* none */ }");
    workspace.write("tsconfig.spec.json", "{}");
    let cli = Cli::new(&workspace);
    let impact = cli.run(&["impact", "main.ts", "shared"]);
    assert_eq!(
        stdout(&impact),
        "No references found for 'shared'.\nNote: tsconfig.json uses project references / empty \
         \"files\"; secondary configs (tsconfig.spec.json) may hold additional references not \
         indexed by the default TS project."
    );
    let impact = cli.run(&["impact", "main.ts", "shared", "--json"]);
    let report: Value = serde_json::from_slice(&impact.stdout).expect("impact JSON");
    assert_eq!(report["notes"].as_array().expect("notes").len(), 1);
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn cli_marks_incomplete_results_with_a_warning_and_exit_code() {
    let workspace = Workspace::new("loads");
    workspace.write("main.ts", "export const shared = 1;\n");
    let cli = Cli::with_indexing_timeout(&workspace, 1);

    let check = cli.run(&["check", "main.ts"]);
    assert_eq!(check.status.code(), Some(3), "{check:?}");
    let text = stdout(&check);
    assert!(text.starts_with("[status: partial | scope: file main.ts only | "));
    let impact = cli.run(&["impact", "main.ts", "shared"]);
    assert_eq!(impact.status.code(), Some(3), "{impact:?}");
    let text = stdout(&impact);
    assert!(text.starts_with("References for 'shared' (1 total across 1 files):"));
    assert!(text.ends_with(INDEXING_WARNING), "{text}");
    let outline = cli.run(&["outline", "main.ts"]);
    assert_eq!(outline.status.code(), Some(3), "{outline:?}");
    assert_eq!(
        stdout(&outline),
        format!("main.ts: (no symbols yet)\n{INDEXING_WARNING}")
    );
    // JSON output stays machine-readable.
    let context = cli.run(&["context", "main.ts", "shared", "--json"]);
    assert_eq!(context.status.code(), Some(3), "{context:?}");
    let report: Value = serde_json::from_slice(&context.stdout).expect("context JSON");
    assert_eq!(report["indexing"], true);
    let stderr = String::from_utf8_lossy(&context.stderr).into_owned();
    assert_eq!(stderr.trim(), INDEXING_WARNING);

    workspace.signal("finish-indexing");
    wait_until("end of indexing", || {
        cli.active_workspaces()[0]["readiness"] == "ready"
    });
    let impact = cli.run(&["impact", "main.ts", "shared", "--json"]);
    assert_eq!(impact.status.code(), Some(0), "{impact:?}");
    assert!(impact.stderr.is_empty(), "{impact:?}");
    let report: Value = serde_json::from_slice(&impact.stdout).expect("impact JSON");
    assert_eq!(report["indexing"], false);
    assert_eq!(report["total_count"], ALL_REFERENCES);
    let outline = cli.run(&["outline", "main.ts"]);
    assert_eq!(outline.status.code(), Some(0), "{outline:?}");
    assert!(stdout(&outline).contains("fn shared"));
}

fn cli_accepts_empty_results_of_a_loaded_server() {
    let workspace = Workspace::new("echo");
    workspace.write("main.ts", "export const shared = 1;\n");
    let cli = Cli::new(&workspace);
    for (args, expected) in [
        (
            ["impact", "main.ts", "shared"].as_slice(),
            "No references found for 'shared'.",
        ),
        (&["outline", "main.ts"], "main.ts: (no symbols)"),
    ] {
        let output = cli.run(args);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert_eq!(stdout(&output), expected);
    }
}

fn mcp_marks_incomplete_results_and_filters_references() {
    use std::io::{BufRead, BufReader, Write};

    let workspace = Workspace::new("loads");
    workspace.write("main.ts", "export const shared = 1;\n");
    let cli = Cli::with_indexing_timeout(&workspace, 1);
    let mut server = cli
        .command(&["mcp"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .expect("spawn MCP server");
    let mut stdin = server.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(server.stdout.take().expect("stdout"));
    let mut impact = |options: Value| -> String {
        let mut arguments = json!({ "file": "main.ts", "symbol": "shared" });
        arguments
            .as_object_mut()
            .expect("arguments")
            .extend(options.as_object().expect("options").clone());
        let call = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "impact", "arguments": arguments }
        });
        writeln!(stdin, "{call}").expect("send call");
        let mut line = String::new();
        stdout.read_line(&mut line).expect("read reply");
        let reply: Value = serde_json::from_str(&line).expect("reply JSON");
        assert_eq!(reply["result"]["isError"], false, "{reply}");
        let text = &reply["result"]["content"][0]["text"];
        text.as_str().expect("text content").to_string()
    };

    assert!(impact(json!({})).ends_with(INDEXING_WARNING));
    workspace.signal("finish-indexing");
    wait_until("end of indexing", || {
        cli.active_workspaces()[0]["readiness"] == "ready"
    });

    let counts = impact(json!({ "summary_only": true }));
    assert_eq!(
        counts,
        "References for 'shared' (4 total across 3 files):\nsrc/uses (2), main.ts (1), tests/uses (1)"
    );
    let filtered = impact(json!({ "exclude": ["tests/"], "path_filter": "src/", "limit": 1 }));
    assert_eq!(
        filtered,
        "References for 'shared' (2 total across 1 files, 2 filtered out):\nsrc/uses (2)\n  \
         src/uses:2:1\n...and 1 more (next: offset 1)"
    );
    drop(stdin);
    server.wait().expect("MCP server exits");
}

fn running_daemon_finds_servers_on_the_path_of_the_client() {
    let (workspace, bin) = Workspace::rust("loads");
    workspace.write("main.rs", "fn shared() {}\n");
    workspace.signal("finish-indexing");
    let cli = Cli::new(&workspace);
    let started = cli.run(&["daemon"]);
    assert!(started.status.success(), "{started:?}");

    // Only this command knows about the directory, not the daemon that starts the server.
    let own_path = std::env::var_os("PATH").unwrap_or_default();
    let path =
        std::env::join_paths(std::iter::once(bin.clone()).chain(std::env::split_paths(&own_path)))
            .expect("join PATH");
    let with_path = |mut command: Command| command.env("PATH", &path).output().expect("run");
    let outline = with_path(cli.command(&["outline", "main.rs"]));
    assert_eq!(outline.status.code(), Some(0), "{outline:?}");
    assert!(stdout(&outline).contains("fn shared"), "{outline:?}");

    let active = &cli.active_workspaces()[0];
    let server = active["server_path"].as_str().expect("server path");
    assert!(server.contains("rust-analyzer"), "{server}");
    assert_eq!(workspace.count("initialize"), 1);
}

fn directory_check_skips_files_that_are_not_text() {
    let workspace = Workspace::new("echo");
    let root = workspace.root();
    std::fs::write(root.join("a_latin1.ts"), b"// caf\xe9\n").expect("write file");
    let cli = Cli::new(&workspace);

    let nothing_left = cli.run(&["check", "."]);
    assert_eq!(nothing_left.status.code(), Some(1), "{nothing_left:?}");
    let stderr = String::from_utf8_lossy(&nothing_left.stderr).into_owned();
    assert!(
        stderr.contains("(skipped 1 non-UTF-8/binary file)"),
        "{stderr}"
    );

    std::fs::write(root.join("b_binary.ts"), b"G@\0\x11").expect("write file");
    workspace.write("c_valid.ts", "export const a = 1;\n");
    let check = cli.run(&["check", "."]);
    assert_eq!(check.status.code(), Some(3), "{check:?}");
    let stdout = String::from_utf8_lossy(&check.stdout).into_owned();
    assert!(stdout.contains("c_valid.ts from server 1"), "{stdout}");
    assert!(stdout.contains("[status: partial | scope: 0 of 3 files"));
    assert!(
        stdout.contains("skipped 2 non-UTF-8/binary files"),
        "{stdout}"
    );
    let check = cli.run(&["check", ".", "--json"]);
    let summary: Value = serde_json::from_slice(&check.stdout).expect("JSON report");
    assert_eq!(summary["skipped_files"], 2);
}

fn errors_name_the_file_without_internals() {
    let workspace = Workspace::new("echo");
    let latin1 = workspace.root().join("latin1.ts");
    std::fs::write(latin1, b"// caf\xe9\n").expect("write file");
    let cli = Cli::new(&workspace);
    for (args, reason, name) in [
        (["check", "gone.ts"], "error: file not found: ", "gone.ts"),
        (["outline", "gone.ts"], "error: file not found: ", "gone.ts"),
        (
            ["check", "latin1.ts"],
            "error: not a UTF-8 text file: ",
            "latin1.ts",
        ),
    ] {
        let out = cli.run(&args);
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(stderr.starts_with(reason), "{stderr}");
        assert!(stderr.trim_end().ends_with(name), "{stderr}");
        assert!(!stderr.contains(r"\\?\"), "{stderr}");
    }
}

fn status_is_an_alias_of_the_daemon_option() {
    let workspace = Workspace::new("echo");
    workspace.write("main.ts", "export const a = 1;\n");
    let cli = Cli::new(&workspace);
    let text = |args: &[&str]| {
        let out = cli.run(args);
        assert!(out.status.success(), "{out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    assert_eq!(text(&["status"]), "fastlsp daemon is not running.");
    assert_eq!(text(&["daemon", "--status"]), text(&["status"]));

    cli.expect_partial_check("main.ts");
    let status = text(&["status"]);
    assert!(
        status.starts_with("fastlsp daemon running (pid="),
        "{status}"
    );
    assert!(status.contains("active_workspaces=1)"), "{status}");
    assert!(status.ends_with(" MiB"), "{status}");
    let json: Value = serde_json::from_str(&text(&["status", "--json"])).expect("status JSON");
    let memory = &json["status"]["active_workspaces"][0]["rss_bytes"];
    assert!(memory.as_u64().is_some_and(|bytes| bytes > 0), "{json}");
    let own_memory = &json["status"]["rss_bytes"];
    assert!(own_memory.as_u64().is_some_and(|bytes| bytes > 0), "{json}");

    // Paths look like the user would write them, also in JSON.
    let active = &json["status"]["active_workspaces"][0];
    let root = display_path(workspace.root());
    assert_eq!(active["manifest_root"], root.as_str());
    for path in [&active["server_path"], &json["status"]["log_file"]] {
        let path = path.as_str().expect("path");
        assert!(!path.starts_with(r"\\?\"), "{path}");
    }
}

fn doctor_tells_which_programs_run() {
    let (workspace, tools) = Workspace::rust("echo");
    let cli = Cli::new(&workspace);
    let own_path = std::env::var_os("PATH").unwrap_or_default();
    let doctor = |first: &Path, args: &[&str]| {
        let dirs = [first.to_path_buf(), tools.clone()];
        let dirs = dirs.into_iter().chain(std::env::split_paths(&own_path));
        let path = std::env::join_paths(dirs).expect("join PATH");
        let mut command = cli.command(&[&["doctor"], args].concat());
        let command = command
            .env("PATH", path)
            .env("FASTLSP_NO_UPDATE_CHECK", "1");
        let output = command.output().expect("run doctor");
        assert!(output.status.success(), "{output:?}");
        stdout(&output)
    };
    let this = Path::new(env!("CARGO_BIN_EXE_fastlsp"));
    let own_dir = this.parent().expect("parent");
    let started = cli.run(&["daemon"]);
    assert!(started.status.success(), "{started:?}");

    let text = doctor(own_dir, &[]);
    assert!(text.contains("\nOn PATH:        this binary\n"), "{text}");
    assert!(text.contains(", this binary\n"), "{text}");
    let json = || serde_json::from_str::<Value>(&doctor(own_dir, &["--json"])).expect("JSON");
    let of_rust = |report: &Value| -> Vec<Value> {
        let tools = report["in_use"].as_array().expect("programs");
        let of_rust = tools.iter().filter(|tool| tool["language"] == "rust");
        of_rust.cloned().collect()
    };
    let programs = of_rust(&json());
    let names: Vec<_> = programs.iter().map(|tool| &tool["name"]).collect();
    assert_eq!(names, ["rust-analyzer", "cargo"]);
    let server = programs[0]["path"].as_str().expect("path");
    assert!(Path::new(server).starts_with(&tools), "{server}");

    // Another installation comes first.
    let other = workspace.outside("other");
    install_server(&other, "fastlsp", None);
    let text = doctor(&other, &[]);
    assert!(
        text.contains("(another binary, which clients start"),
        "{text}"
    );

    // Whoever looks for the reason of an error finds it here as well.
    workspace.write(
        "fastlsp.toml",
        "[servers.rust]\nprest = \"rust-analyzer\"\n",
    );
    let programs = of_rust(&json());
    assert_eq!(programs.len(), 1);
    let problem = programs[0]["problem"].as_str().expect("problem");
    assert!(problem.contains("unknown key 'prest'"), "{problem}");
}

fn doctor_reports_installed_servers() {
    let workspace = Workspace::python("echo");
    let cli = Cli::new(&workspace);
    let doctor = cli.run(&["doctor", "--json"]);
    assert!(doctor.status.success(), "{doctor:?}");
    let report: Value = serde_json::from_slice(&doctor.stdout).expect("doctor JSON");
    let pyright = report["servers"]
        .as_array()
        .expect("servers")
        .iter()
        .find(|server| server["preset_id"] == "pyright")
        .expect("pyright");
    assert_eq!(pyright["installed"], true);
    let path = pyright["resolved_path"].as_str().expect("path");
    assert!(path.contains("pyright-langserver"), "{path}");
}
