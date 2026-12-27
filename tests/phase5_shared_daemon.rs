//! End-to-end tests of what clients of one daemon share and what they do not: connections,
//! servers, cancellation, deadlines, memory and the environment.
//!
//! See `support` for how the scripted server works.

mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use fastlsp::daemon::server::DaemonConfig;
use fastlsp::ipc::IpcResponse;
use serde_json::{json, Value};
use support::{install_server, messages, wait_until, Cli, Daemon, Mcp, Workspace};

const TESTS: &[(&str, fn())] = &[
    (
        "concurrent_calls_of_a_client_share_one_connection",
        concurrent_calls_of_a_client_share_one_connection,
    ),
    (
        "cancelled_calls_are_cancelled_in_the_language_server",
        cancelled_calls_are_cancelled_in_the_language_server,
    ),
    (
        "requests_of_a_client_that_went_away_are_cancelled",
        requests_of_a_client_that_went_away_are_cancelled,
    ),
    (
        "requests_survive_that_another_client_stops_the_daemon",
        requests_survive_that_another_client_stops_the_daemon,
    ),
    (
        "unfinished_requests_are_not_answered_by_a_server_that_stops",
        unfinished_requests_are_not_answered_by_a_server_that_stops,
    ),
    ("hung_servers_are_replaced", hung_servers_are_replaced),
    (
        "hung_servers_are_replaced_for_impatient_clients",
        hung_servers_are_replaced_for_impatient_clients,
    ),
    (
        "impatient_clients_do_not_end_servers_that_others_wait_for",
        impatient_clients_do_not_end_servers_that_others_wait_for,
    ),
    (
        "servers_that_replace_hung_ones_get_more_time",
        servers_that_replace_hung_ones_get_more_time,
    ),
    (
        "servers_that_stop_reading_are_replaced",
        servers_that_stop_reading_are_replaced,
    ),
    (
        "servers_that_stop_reading_are_replaced_for_impatient_clients",
        servers_that_stop_reading_are_replaced_for_impatient_clients,
    ),
    (
        "requests_fail_within_their_limit",
        requests_fail_within_their_limit,
    ),
    (
        "unused_servers_make_room_in_memory",
        unused_servers_make_room_in_memory,
    ),
    (
        "requests_fail_if_their_server_needs_too_much_memory",
        requests_fail_if_their_server_needs_too_much_memory,
    ),
    (
        "abandoned_requests_leave_documents_in_sync",
        abandoned_requests_leave_documents_in_sync,
    ),
    (
        "changes_in_a_nested_worktree_are_not_those_of_the_main_checkout",
        changes_in_a_nested_worktree_are_not_those_of_the_main_checkout,
    ),
    (
        "clients_only_share_a_server_with_the_same_toolchain",
        clients_only_share_a_server_with_the_same_toolchain,
    ),
    (
        "servers_get_the_environment_of_their_client",
        servers_get_the_environment_of_their_client,
    ),
    (
        "clients_that_send_no_environment_have_servers_of_their_own",
        clients_that_send_no_environment_have_servers_of_their_own,
    ),
    (
        "impact_learns_of_edits_on_its_own",
        impact_learns_of_edits_on_its_own,
    ),
    (
        "independent_clients_and_worktrees_do_not_affect_each_other",
        independent_clients_and_worktrees_do_not_affect_each_other,
    ),
];

fn main() -> ExitCode {
    // Something about toolchains that a daemon could pass on from its own environment. This program
    // is the language server as well, which must not set it.
    if !std::env::args().any(|arg| arg == "--stdio") {
        // No other thread is running yet that could read it.
        std::env::set_var(DAEMON_VARIABLE, "1");
    }
    support::run(TESTS)
}

const DAEMON_VARIABLE: &str = "PYTHONSAFEPATH";

const SOURCE: &str = "export const a = 1;\n";

/// Tests of hung servers need not wait as long as users do.
fn impatient() -> DaemonConfig {
    DaemonConfig {
        request_limit: Duration::from_secs(20),
        ..DaemonConfig::default()
    }
}

fn outline(file: &Path) -> Value {
    json!({ "file": file })
}

fn connections(cli: &Cli) -> u64 {
    let status = cli.status();
    status["status"]["connections_accepted"]
        .as_u64()
        .expect("connection count")
}

#[track_caller]
fn result(response: IpcResponse) -> Value {
    assert!(response.error.is_none(), "{response:?}");
    response.result.expect("result")
}

/// Waits for a response that may never come.
#[track_caller]
fn await_response(
    daemon: &Daemon,
    request: tokio::task::JoinHandle<IpcResponse>,
    limit: Duration,
) -> IpcResponse {
    daemon
        .runtime
        .block_on(async { tokio::time::timeout(limit, request).await })
        .expect("no response in time")
        .expect("request task")
}

// --- Connections -------------------------------------------------------------

fn concurrent_calls_of_a_client_share_one_connection() {
    let workspace = Workspace::new("ignores-symbols");
    let names: Vec<String> = (0..8).map(|i| format!("m{i}.ts")).collect();
    for name in &names {
        workspace.write(name, SOURCE);
    }
    let cli = Cli::new(&workspace);
    cli.expect_partial_check("m0.ts");
    let before = connections(&cli);

    let mut mcp = Mcp::start(&cli);
    for name in &names {
        mcp.call(name, "outline", json!({ "file": name }));
    }
    wait_until("all calls to be in progress", || {
        workspace.count("textDocument/documentSymbol") == names.len()
    });
    // One for the client, and one for this query.
    assert_eq!(connections(&cli) - before, 2);
}

fn cancelled_calls_are_cancelled_in_the_language_server() {
    let workspace = Workspace::new("ignores-symbols");
    workspace.write("main.ts", SOURCE);
    let cli = Cli::new(&workspace);
    let mut mcp = Mcp::start(&cli);
    mcp.call("slow", "outline", json!({ "file": "main.ts" }));
    wait_until("the call to be in progress", || {
        workspace.count("textDocument/documentSymbol") == 1
    });
    mcp.send(json!({
        "method": "notifications/cancelled",
        "params": { "requestId": "slow" }
    }));
    expect_soon("cancellation", || workspace.count("$/cancelRequest") == 1);
    // The connection is still good.
    mcp.expect_check("main.ts from server 1");
}

fn requests_of_a_client_that_went_away_are_cancelled() {
    let workspace = Workspace::new("ignores-symbols");
    workspace.write("main.ts", SOURCE);
    let cli = Cli::new(&workspace);
    let mut client = cli.spawn(&["outline", "main.ts"]);
    wait_until("the call to be in progress", || {
        workspace.count("textDocument/documentSymbol") == 1
    });
    client.kill().expect("kill client");
    client.wait().expect("wait for client");
    expect_soon("cancellation", || workspace.count("$/cancelRequest") == 1);
}

/// Like `wait_until` for something that must not take as long as a timeout in the daemon.
#[track_caller]
fn expect_soon(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "{what} is overdue");
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn requests_survive_that_another_client_stops_the_daemon() {
    let workspace = Workspace::new("slow-symbols");
    workspace.write("main.ts", SOURCE);
    let cli = Cli::new(&workspace);
    let mut mcp = Mcp::start(&cli);
    mcp.call("slow", "outline", json!({ "file": "main.ts" }));
    wait_until("the call to be in progress", || {
        workspace.count("textDocument/documentSymbol") == 1
    });
    let pid = cli.status()["status"]["pid"].clone();
    assert!(cli.run(&["stop"]).status.success());
    wait_until("the daemon to stop", || {
        cli.status()["status"]["pid"] != pid
    });
    workspace.signal("finish-symbols");
    let response = mcp.receive();
    assert_eq!(response["result"]["isError"], false, "{response}");
    mcp.finish();
}

/// Whatever a server says about a request while it is told to stop is no answer to it.
fn unfinished_requests_are_not_answered_by_a_server_that_stops() {
    let ask = |tool: &str, method: &str, arguments: Value, expected: &str| {
        let workspace = Workspace::new("rejects-at-shutdown");
        workspace.write("main.ts", SOURCE);
        workspace.signal(&method.replace('/', "-"));
        let cli = Cli::new(&workspace);
        let mut mcp = Mcp::start(&cli);
        mcp.call("unfinished", tool, arguments);
        wait_until("the call to be in progress", || workspace.count(method) > 0);
        assert!(cli.run(&["stop"]).status.success());
        let response = mcp.receive();
        assert_eq!(response["result"]["isError"], false, "{tool}: {response}");
        let text = response["result"]["content"][0]["text"].to_string();
        assert!(text.contains(expected), "{tool}: {text}");
        assert!(!text.contains("artial"), "{tool}: {text}");
        assert_eq!(workspace.count("initialize"), 2, "{tool}");
        mcp.finish();
    };
    let ask = &ask;
    let symbol = json!({ "file": "main.ts", "symbol": "a" });
    std::thread::scope(|scope| {
        for (tool, method, arguments, expected) in [
            (
                "check",
                "textDocument/diagnostic",
                json!({ "path": "main.ts" }),
                "pulled from server 2",
            ),
            (
                "context",
                "textDocument/definition",
                symbol.clone(),
                "hover from server 2",
            ),
            ("impact", "textDocument/references", symbol, "main.ts"),
            (
                "outline",
                "textDocument/documentSymbol",
                json!({ "file": "main.ts" }),
                "a",
            ),
        ] {
            scope.spawn(move || ask(tool, method, arguments, expected));
        }
    });
}

// --- Servers that do not respond -----------------------------------------------

fn hung_servers_are_replaced() {
    let workspace = Workspace::new("hangs-once");
    let file = workspace.write("main.ts", SOURCE);
    let daemon = Daemon::new();
    let patience = Duration::from_secs(60);
    daemon.check(&file);

    let first = daemon.start("lsp/outline", outline(&file));
    let first = await_response(&daemon, first, patience);
    let error = first.error.expect("the server is stuck").message;
    assert!(error.contains("timed out"), "{error}");
    let second = daemon.start("lsp/outline", outline(&file));
    let second = await_response(&daemon, second, patience);
    result(second);
    assert_eq!(workspace.count("initialize"), 2);
}

/// Clients can set a shorter limit than the daemon they use.
fn hung_servers_are_replaced_for_impatient_clients() {
    for (limit, attempts) in [(1, 12), (4, 3), (6, 2)] {
        let workspace = Workspace::new("hangs-once");
        let file = workspace.write("main.ts", SOURCE);
        let daemon = Daemon::new();
        daemon.check(&file);
        let ask = || {
            let outline = daemon.start_as("lsp/outline", &file, |request| {
                request.timeout_ms = Some(limit * 1000);
            });
            await_response(&daemon, outline, Duration::from_secs(30)).error
        };
        let mut errors = Vec::new();
        while let Some(error) = ask() {
            errors.push(error.message);
            assert!(errors.len() < attempts, "limit {limit}s: {errors:?}");
        }
        assert_eq!(workspace.count("initialize"), 2);
    }
}

fn impatient_clients_do_not_end_servers_that_others_wait_for() {
    let workspace = Workspace::new("slow-symbols");
    let file = workspace.write("main.ts", SOURCE);
    let daemon = Daemon::new();
    let patient = daemon.start("lsp/outline", outline(&file));
    wait_until("the call to be in progress", || {
        workspace.count("textDocument/documentSymbol") == 1
    });
    let impatient = daemon.start_as("lsp/outline", &file, |request| {
        request.timeout_ms = Some(500);
    });
    let response = await_response(&daemon, impatient, Duration::from_secs(10));
    assert!(response.error.is_some(), "{response:?}");
    std::thread::sleep(Duration::from_secs(9));
    workspace.signal("finish-symbols");
    result(await_response(&daemon, patient, Duration::from_secs(10)));
    assert_eq!(workspace.count("initialize"), 1);
}

/// Or else one that is merely slow would never get to finish anything.
fn servers_that_replace_hung_ones_get_more_time() {
    let workspace = Workspace::new("slow-symbols");
    let file = workspace.write("main.ts", SOURCE);
    let daemon = Daemon::new();
    let ask = || {
        let request = daemon.start_as("lsp/outline", &file, |request| {
            request.timeout_ms = Some(2000);
        });
        await_response(&daemon, request, Duration::from_secs(10))
    };
    assert!(ask().error.is_some());
    // Until the first server has been given up.
    wait_until("another server", || {
        ask();
        workspace.count("initialize") == 2
    });
    std::thread::sleep(Duration::from_secs(9));
    workspace.signal("finish-symbols");
    result(daemon.request("lsp/outline", outline(&file)));
    assert_eq!(workspace.count("initialize"), 2);
}

fn servers_that_stop_reading_are_replaced() {
    let workspace = Workspace::new("stops-reading");
    // Does not fit into the pipe.
    let file = workspace.write("main.ts", &SOURCE.repeat(50_000));
    let daemon = Daemon::with_config(impatient());
    let patience = Duration::from_secs(45);

    let check = daemon.start_check(&file);
    let response = await_response(&daemon, check, patience);
    let summary = serde_json::from_value(result(response)).expect("summary");
    assert_eq!(messages(&summary), ["main.ts from server 2"]);
}

fn servers_that_stop_reading_are_replaced_for_impatient_clients() {
    let workspace = Workspace::new("stops-reading");
    let file = workspace.write("main.ts", &SOURCE.repeat(50_000));
    let daemon = Daemon::new();
    let check = || {
        let check = daemon.start_as("lsp/check", &file, |request| {
            request.timeout_ms = Some(6000);
        });
        await_response(&daemon, check, Duration::from_secs(30))
    };
    let error = check().error.expect("the server is stuck").message;
    assert!(error.contains("timed out"), "{error}");
    let summary = serde_json::from_value(result(check())).expect("summary");
    assert_eq!(messages(&summary), ["main.ts from server 2"]);
}

/// The same with the real daemon and the setting for users.
fn requests_fail_within_their_limit() {
    const LIMIT: Duration = Duration::from_secs(6);
    let workspace = Workspace::new("hangs-once");
    workspace.write("main.ts", SOURCE);
    let cli = Cli::new(&workspace);
    let run = |tool: &str| {
        let mut command = cli.command(&[tool, "main.ts"]);
        command.env("FASTLSP_REQUEST_TIMEOUT_SECS", LIMIT.as_secs().to_string());
        command.output().expect("run fastlsp")
    };
    run("check");
    assert_eq!(workspace.count("initialize"), 1);

    let started = Instant::now();
    let output = run("outline");
    let elapsed = started.elapsed();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("timed out after 6s"), "{error}");
    let tolerance = Duration::from_secs(3);
    assert!((LIMIT..LIMIT + tolerance).contains(&elapsed), "{elapsed:?}");

    let output = run("outline");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(workspace.count("initialize"), 2);
}

// --- Memory --------------------------------------------------------------------

fn daemon_with_memory_limit(limit: u64) -> Daemon {
    Daemon::with_config(DaemonConfig {
        max_total_rss_bytes: Some(limit),
        ..DaemonConfig::default()
    })
}

fn unused_servers_make_room_in_memory() {
    let workspaces = [(); 3].map(|()| Workspace::new("echo"));
    let files = [0, 1, 2].map(|i| workspaces[i].write("main.ts", SOURCE));
    let measuring = Daemon::new();
    measuring.check(&files[0]);
    let status = measuring.expect_ok("daemon/status", json!({}));
    let one_server = status["active_workspaces"][0]["rss_bytes"]
        .as_u64()
        .expect("memory of the server");
    drop(measuring);

    // Enough for two of them, of which the first one was used last.
    let daemon = daemon_with_memory_limit(one_server * 5 / 2);
    for i in [0, 1, 2, 0] {
        daemon.check(&files[i]);
    }
    assert_eq!(daemon.server_pids().len(), 3);
    daemon.enforce_limits();
    assert_eq!(daemon.server_pids().len(), 2);
    for (file, expected) in files.iter().zip([2, 2, 1]) {
        let server = format!("main.ts from server {expected}");
        assert_eq!(messages(&daemon.check(file)), [server]);
    }
}

fn requests_fail_if_their_server_needs_too_much_memory() {
    let workspace = Workspace::new("ignores-symbols");
    let file = workspace.write("main.ts", SOURCE);
    let daemon = daemon_with_memory_limit(1);
    let request = daemon.start("lsp/outline", outline(&file));
    wait_until("the call to be in progress", || {
        workspace.count("textDocument/documentSymbol") == 1
    });
    daemon.enforce_limits();
    let response = await_response(&daemon, request, Duration::from_secs(10));
    let error = response.error.expect("the server is gone").message;
    assert!(error.contains("FASTLSP_MAX_MEMORY_MB"), "{error}");
    assert_eq!(workspace.count("initialize"), 1, "repeating it is no use");
    assert_eq!(messages(&daemon.check(&file)), ["main.ts from server 2"]);
}

fn abandoned_requests_leave_documents_in_sync() {
    let workspace = Workspace::new("reads-late");
    // Does not fit into the pipe, so the request is stuck in the middle of a message.
    let file = workspace.write("main.ts", &SOURCE.repeat(50_000));
    let daemon = Daemon::new();
    let abandoned = daemon.start_check(&file);
    wait_until("server to be started", || {
        workspace.count("initialized") == 1
    });
    std::thread::sleep(Duration::from_millis(500));
    abandoned.abort();
    assert!(daemon.runtime.block_on(abandoned).is_err());

    workspace.signal("go-on");
    let check = daemon.start_check(&file);
    let response = await_response(&daemon, check, Duration::from_secs(45));
    let summary = serde_json::from_value(result(response)).expect("summary");
    assert_eq!(messages(&summary), ["main.ts from server 1"]);
    assert_eq!(workspace.count("textDocument/didOpen"), 1);
}

// --- Isolation -----------------------------------------------------------------

fn changes_in_a_nested_worktree_are_not_those_of_the_main_checkout() {
    let main = Workspace::new("analyzes-text");
    let file = main.write("main.ts", SOURCE);
    let nested = main.add_worktree(&main.root().join("worktrees").join("feature"), "echo");
    let broken = nested.write("other.ts", "broken\n");
    let daemon = Daemon::new();
    daemon.check(&file);
    let before = main.count("workspace/didChangeWatchedFiles");
    for round in 0..3 {
        fs::write(&broken, format!("broken {round}\n")).expect("edit nested file");
        std::thread::sleep(Duration::from_millis(100));
        assert!(messages(&daemon.check(&file)).is_empty());
    }
    assert_eq!(main.count("workspace/didChangeWatchedFiles"), before);

    // Nor are its files part of a check of the whole checkout.
    let found = fastlsp::tools::sources::collect_source_files(main.root(), main.root());
    assert_eq!(found.files, [file]);
}

fn clients_only_share_a_server_with_the_same_toolchain() {
    let workspace = Workspace::python("echo");
    let file = workspace.write("main.py", "a = 1\n");
    let [ours, theirs, empty] = ["ours", "theirs", "empty"].map(|name| {
        let bin = workspace.outside(name);
        fs::create_dir_all(&bin).expect("create bin dir");
        bin
    });
    for bin in [&ours, &theirs] {
        install_server(bin, "python", None);
    }
    let daemon = Daemon::new();
    let check = |dirs: &[&PathBuf]| {
        let path = std::env::join_paths(dirs).expect("join PATH");
        let request =
            daemon.start_from(Some(Path::new(&path)), "lsp/check", json!({ "file": file }));
        let response = daemon.runtime.block_on(request).expect("request task");
        let summary = serde_json::from_value(result(response)).expect("summary");
        messages(&summary).join(", ")
    };
    assert_eq!(check(&[&ours]), "main.py from server 1");
    assert_eq!(check(&[&theirs]), "main.py from server 2");
    let environment = workspace.state("environment");
    let path = environment
        .lines()
        .find_map(|line| line.strip_prefix("PATH="))
        .expect("PATH of the server");
    let first = std::env::split_paths(path).next().expect("first entry");
    assert_eq!(first, theirs);

    // Entries that make no difference do not cost another server.
    assert_eq!(check(&[&empty, &ours]), "main.py from server 1");
    assert_eq!(check(&[&theirs, &ours]), "main.py from server 2");
    assert_eq!(workspace.count("initialize"), 2);
    assert_eq!(daemon.server_pids().len(), 2);
}

fn servers_get_the_environment_of_their_client() {
    let workspace = Workspace::python("echo");
    workspace.write("main.py", "a = 1\n");
    let cli = Cli::new(&workspace);
    let [ours, theirs] = ["ours", "theirs"].map(|name| {
        let dir = workspace.outside(name);
        fs::create_dir_all(&dir).expect("create dir");
        dir
    });
    let check = |dir: Option<&PathBuf>, extra: (&str, &str)| {
        let mut command = cli.command(&["check", "main.py"]);
        command.env_remove("PYTHONPATH").env(extra.0, extra.1);
        if let Some(dir) = dir {
            command.env("PYTHONPATH", dir);
        }
        let output = command.output().expect("run fastlsp");
        assert!(output.stderr.is_empty(), "{output:?}");
    };
    let python_path = || {
        let environment = workspace.state("environment");
        let value = environment
            .lines()
            .find_map(|line| line.strip_prefix("PYTHONPATH="));
        value.map(PathBuf::from)
    };
    // The first one starts the daemon.
    check(Some(&ours), ("TERM", "a"));
    assert_eq!(python_path().as_ref(), Some(&ours));
    check(Some(&theirs), ("TERM", "a"));
    assert_eq!(python_path().as_ref(), Some(&theirs));
    check(None, ("TERM", "a"));
    assert_eq!(python_path(), None);
    assert_eq!(workspace.count("initialize"), 3);
    // Not a difference to the server.
    check(None, ("TERM", "b"));
    assert_eq!(workspace.count("initialize"), 3);
}

/// Those of an older version, which get the variables of the daemon.
fn clients_that_send_no_environment_have_servers_of_their_own() {
    let workspace = Workspace::python("echo");
    let file = workspace.write("main.py", "a = 1\n");
    let daemon = Daemon::new();
    let check = |env: Option<fastlsp::environment::ClientEnv>| {
        let request = daemon.start_as("lsp/check", &file, |request| request.client_env = env);
        let response = await_response(&daemon, request, Duration::from_secs(45));
        let summary = serde_json::from_value(result(response)).expect("summary");
        let has_variable = workspace.state("environment").contains(DAEMON_VARIABLE);
        (messages(&summary).join(", "), has_variable)
    };
    let from = |server: u32| format!("main.py from server {server}");
    assert_eq!(check(None), (from(1), true));
    assert_eq!(check(Some(Default::default())), (from(2), false));
    assert_eq!(check(None).0, from(1));
}

// --- Changes -------------------------------------------------------------------

/// Not always at once: nothing says how long the operating system takes to report an edit.
fn impact_learns_of_edits_on_its_own() {
    let workspace = Workspace::new("echo");
    let file = workspace.write("main.ts", SOURCE);
    let daemon = Daemon::new();
    daemon.check(&file);
    for round in 0..5 {
        let before = workspace.count("workspace/didChangeWatchedFiles");
        workspace.write("other.ts", &format!("export const b = {round};\n"));
        wait_until("the server to be told", || {
            daemon.expect_ok("lsp/impact", json!({ "file": file, "symbol": "a" }));
            workspace.count("workspace/didChangeWatchedFiles") > before
        });
    }
}

// --- Everything together ---------------------------------------------------------

fn independent_clients_and_worktrees_do_not_affect_each_other() {
    const ROUNDS: usize = 20;
    let main = Workspace::new("analyzes-text");
    let feature = main.add_worktree(&main.outside("feature"), "analyzes-text");
    main.write("main.ts", "broken\n");
    feature.write("main.ts", SOURCE);
    let cli = Cli::new(&main);
    assert!(cli.run(&["check", "main.ts"]).status.success());
    let before = connections(&cli);

    std::thread::scope(|scope| {
        for (workspace, expected) in [
            (&main, "main.ts is broken"),
            (&main, "main.ts is broken"),
            (&feature, "No diagnostics."),
            (&feature, "No diagnostics."),
        ] {
            let mut command = cli.command(&["mcp"]);
            command.current_dir(workspace.root());
            scope.spawn(move || {
                let mut mcp = Mcp::start_with(command);
                for _ in 0..ROUNDS {
                    mcp.expect_check(expected);
                }
                mcp.finish();
            });
        }
    });
    // One for each client, and one for this query.
    assert_eq!(connections(&cli) - before, 5);
    let mut roots: Vec<_> = cli
        .active_workspaces()
        .iter()
        .map(|active| active["manifest_root"].as_str().expect("root").to_string())
        .collect();
    roots.sort();
    let mut expected = [&main, &feature].map(|w| fastlsp::lsp::uri::display_path(w.root()));
    expected.sort();
    assert_eq!(roots, expected);
    for workspace in [&main, &feature] {
        assert_eq!(workspace.count("initialize"), 1);
    }
}
