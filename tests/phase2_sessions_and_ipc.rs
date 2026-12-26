//! End-to-end tests of session isolation, document limits, server requests, and the
//! daemon connection against a scripted language server.
//!
//! See `support` for how the scripted server works.

mod support;

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{ChildStdin, ChildStdout, ExitCode};
use std::time::{Duration, Instant};

use fastlsp::daemon::server::DaemonConfig;
use fastlsp::ipc::{
    read_frame, write_frame, HandshakeRequest, HandshakeResponse, IpcRequest, IpcResponse,
};
use serde_json::{json, Value};
use support::{messages, wait_until, Cli, Daemon, Workspace};

const TESTS: &[(&str, fn())] = &[
    (
        "slow_start_blocks_neither_other_workspaces_nor_status",
        slow_start_blocks_neither_other_workspaces_nor_status,
    ),
    (
        "concurrent_cold_requests_start_one_server",
        concurrent_cold_requests_start_one_server,
    ),
    (
        "failed_start_is_shared_and_then_retried",
        failed_start_is_shared_and_then_retried,
    ),
    (
        "cancelled_start_is_taken_over_by_the_next_request",
        cancelled_start_is_taken_over_by_the_next_request,
    ),
    (
        "shutdown_during_a_start_leaves_no_server_behind",
        shutdown_during_a_start_leaves_no_server_behind,
    ),
    (
        "typescript_and_javascript_share_one_server",
        typescript_and_javascript_share_one_server,
    ),
    (
        "least_recently_used_document_is_closed_and_cleared",
        least_recently_used_document_is_closed_and_cleared,
    ),
    (
        "opening_a_document_is_not_reported_as_a_save",
        opening_a_document_is_not_reported_as_a_save,
    ),
    (
        "diagnostic_refresh_is_acknowledged_and_pulled_again",
        diagnostic_refresh_is_acknowledged_and_pulled_again,
    ),
    (
        "withdrawn_report_is_not_a_clean_result_while_the_compiler_runs_again",
        withdrawn_report_is_not_a_clean_result_while_the_compiler_runs_again,
    ),
    (
        "configuration_is_answered_per_section",
        configuration_is_answered_per_section,
    ),
    (
        "requests_on_one_connection_are_answered_as_they_finish",
        requests_on_one_connection_are_answered_as_they_finish,
    ),
    (
        "mcp_reuses_its_connection_and_reconnects_after_a_restart",
        mcp_reuses_its_connection_and_reconnects_after_a_restart,
    ),
    (
        "mcp_keeps_answering_while_a_tool_call_runs",
        mcp_keeps_answering_while_a_tool_call_runs,
    ),
    (
        "rejected_request_is_not_sent_twice",
        rejected_request_is_not_sent_twice,
    ),
    #[cfg(windows)]
    (
        "windows_npm_launcher_runs_without_a_shell",
        windows_npm_launcher_runs_without_a_shell,
    ),
];

fn main() -> ExitCode {
    support::run(TESTS)
}

// --- Sessions ----------------------------------------------------------------

fn slow_start_blocks_neither_other_workspaces_nor_status() {
    let slow = Workspace::new("slow-start");
    let fast = Workspace::new("echo");
    let slow_file = slow.write("main.ts", "export const a = 1;\n");
    let fast_file = fast.write("main.ts", "export const a = 1;\n");
    let daemon = Daemon::new();

    let pending = daemon.start_check(&slow_file);
    wait_until("slow server to be starting", || {
        slow.count("initialize") == 1
    });
    // The server is stuck until the signal below, so these would hang if they had to wait.
    assert_eq!(
        messages(&daemon.check(&fast_file)),
        ["main.ts from server 1"]
    );
    assert_eq!(daemon.server_pids().len(), 1);
    assert!(!pending.is_finished());

    slow.signal("finish-start");
    let response = daemon.runtime.block_on(pending).expect("slow check");
    assert!(response.error.is_none(), "{response:?}");
    assert_eq!(daemon.server_pids().len(), 2);
}

fn concurrent_cold_requests_start_one_server() {
    let workspace = Workspace::new("slow-start");
    let daemon = Daemon::new();
    let requests: Vec<_> = (0..8)
        .map(|i| {
            let file = workspace.write(&format!("m{i}.ts"), "export const a = 1;\n");
            daemon.start_check(&file)
        })
        .collect();
    wait_until("server to be starting", || {
        workspace.count("initialize") >= 1
    });
    std::thread::sleep(Duration::from_millis(200));
    workspace.signal("finish-start");

    for request in requests {
        let response = daemon.runtime.block_on(request).expect("check");
        assert!(response.error.is_none(), "{response:?}");
    }
    assert_eq!(workspace.count("initialize"), 1);
    assert_eq!(workspace.count("textDocument/didOpen"), 8);
}

fn failed_start_is_shared_and_then_retried() {
    let workspace = Workspace::new("echo");
    let file = workspace.write("main.ts", "export const a = 1;\n");
    workspace.signal("fail-start");
    let daemon = Daemon::new();

    let requests: Vec<_> = (0..4).map(|_| daemon.start_check(&file)).collect();
    wait_until("server to be starting", || {
        workspace.count("initialize") >= 1
    });
    // Let the other requests join before the start fails.
    std::thread::sleep(Duration::from_millis(300));
    workspace.signal("exit-now");
    for request in requests {
        let response = daemon.runtime.block_on(request).expect("check");
        let error = response.error.expect("start must fail").message;
        assert!(error.contains("exited during initialization"), "{error}");
    }
    assert_eq!(workspace.count("initialize"), 1, "one attempt for everyone");
    assert!(daemon.server_pids().is_empty());

    workspace.clear_signal("fail-start");
    assert_eq!(messages(&daemon.check(&file)), ["main.ts from server 2"]);
}

fn cancelled_start_is_taken_over_by_the_next_request() {
    let workspace = Workspace::new("slow-start");
    let file = workspace.write("main.ts", "export const a = 1;\n");
    let daemon = Daemon::new();
    let cancelled = daemon.start_check(&file);
    wait_until("server to be starting", || {
        workspace.count("initialize") == 1
    });
    cancelled.abort();
    assert!(daemon.runtime.block_on(cancelled).is_err());

    workspace.signal("finish-start");
    assert_eq!(messages(&daemon.check(&file)), ["main.ts from server 2"]);
}

fn shutdown_during_a_start_leaves_no_server_behind() {
    let workspace = Workspace::new("slow-start");
    let file = workspace.write("main.ts", "export const a = 1;\n");
    let daemon = Daemon::new();
    let pending = daemon.start_check(&file);
    wait_until("server to be starting", || {
        workspace.count("initialize") == 1
    });
    daemon
        .runtime
        .block_on(daemon.state.shutdown_all_sessions());

    workspace.signal("finish-start");
    let response = daemon.runtime.block_on(pending).expect("check");
    let error = response.error.expect("the daemon is closed").message;
    assert!(error.contains("shutting down"), "{error}");
    wait_until("late server to be stopped", || workspace.count("exit") == 1);
    assert!(daemon.server_pids().is_empty());
}

fn typescript_and_javascript_share_one_server() {
    let workspace = Workspace::new("echo");
    let daemon = Daemon::new();
    for name in ["a.ts", "b.js", "c.jsx"] {
        let file = workspace.write(name, "export const a = 1;\n");
        assert_eq!(
            messages(&daemon.check(&file)),
            [format!("{name} from server 1")]
        );
    }
    assert_eq!(workspace.count("initialize"), 1);
    assert_eq!(daemon.server_pids().len(), 1);
    // Sharing the session must not turn JavaScript into TypeScript.
    assert_eq!(
        workspace.state("documents").lines().collect::<Vec<_>>(),
        [
            "textDocument/didOpen a.ts typescript",
            "textDocument/didOpen b.js javascript",
            "textDocument/didOpen c.jsx javascriptreact",
        ]
    );
}

// --- Documents ---------------------------------------------------------------

fn least_recently_used_document_is_closed_and_cleared() {
    let workspace = Workspace::new("echo");
    let daemon = Daemon::with_config(DaemonConfig {
        max_open_documents: 2,
        ..DaemonConfig::default()
    });
    let [a, b, c] = ["a.ts", "b.ts", "c.ts"].map(|n| workspace.write(n, "export {};\n"));
    for file in [&a, &b, &a, &c] {
        daemon.check(file);
    }

    let closed = || {
        let log = workspace.state("documents");
        let closed = log
            .lines()
            .filter_map(|l| l.strip_prefix("textDocument/didClose "));
        closed.map(ToString::to_string).collect::<Vec<_>>()
    };
    assert_eq!(closed(), ["b.ts"]);
    assert_eq!(
        messages(&daemon.check_workspace(&c)),
        ["a.ts from server 1", "c.ts from server 1"]
    );

    // An evicted document is opened again on demand.
    assert_eq!(messages(&daemon.check(&b)), ["b.ts from server 1"]);
    assert_eq!(closed(), ["b.ts", "a.ts"]);
    assert_eq!(workspace.count("textDocument/didOpen"), 4);
}

fn opening_a_document_is_not_reported_as_a_save() {
    let workspace = Workspace::new("echo");
    let daemon = Daemon::new();
    let main = workspace.write("main.ts", "export const a = 1;\n");
    daemon.check(&main);
    // Written while the server is already running.
    let extra = workspace.write("extra.ts", "export const b = 1;\n");
    daemon.check(&extra);
    assert_eq!(workspace.count("textDocument/didOpen"), 2);
    assert_eq!(workspace.count("textDocument/didSave"), 0);

    workspace.write("extra.ts", "export const edited = 2;\n");
    daemon.check(&extra);
    assert_eq!(workspace.count("textDocument/didChange"), 1);
    workspace.expect_notified("textDocument/didSave", 1);
}

// --- Server requests ---------------------------------------------------------

fn diagnostic_refresh_is_acknowledged_and_pulled_again() {
    for behavior in ["refreshes", "refreshes-in-flight"] {
        let workspace = Workspace::new(behavior);
        let daemon = Daemon::new();
        let file = workspace.write("main.ts", "export const a = 1;\n");
        // The second pull must not refer to the outdated report.
        assert_eq!(
            messages(&daemon.check(&file)),
            ["pull 2 after null"],
            "{behavior}"
        );
        assert_eq!(workspace.count("textDocument/diagnostic"), 2);
        assert_eq!(workspace.state("responses"), "null\n");
    }
}

fn withdrawn_report_is_not_a_clean_result_while_the_compiler_runs_again() {
    let workspace = Workspace::new("rechecks");
    let daemon = Daemon::new();
    let file = workspace.write("main.ts", "export const a = 1;\n");
    assert_eq!(messages(&daemon.check(&file)), ["main.ts from server 1"]);

    let summary = daemon.check(&file);
    assert_eq!(messages(&summary), ["second run"]);
    assert!(!summary.indexing);
    // The new report is final, so nothing is waited for anymore.
    assert_eq!(messages(&daemon.check(&file)), ["second run"]);
}

fn configuration_is_answered_per_section() {
    let workspace = Workspace::new("asks-configuration");
    let daemon = Daemon::new();
    let file = workspace.write("main.ts", "export const a = 1;\n");
    daemon.check(&file);
    wait_until("configuration response", || {
        workspace.state("responses").ends_with('\n')
    });
    assert_eq!(workspace.state("responses"), "[{},false,null]\n");
}

// --- Connections -------------------------------------------------------------

fn requests_on_one_connection_are_answered_as_they_finish() {
    let workspace = Workspace::new("slow-symbols");
    let file = workspace.write("main.ts", "export const a = 1;\n");
    let cli = Cli::new(&workspace);
    cli.expect_partial_check("main.ts");
    let endpoint = cli.status()["status"]["ipc_endpoint"]
        .as_str()
        .expect("endpoint")
        .to_string();

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build runtime");
    runtime.block_on(async {
        #[cfg(windows)]
        let mut stream = tokio::net::windows::named_pipe::ClientOptions::new()
            .open(&endpoint)
            .expect("open pipe");
        #[cfg(unix)]
        let mut stream = tokio::net::UnixStream::connect(&endpoint)
            .await
            .expect("connect socket");

        write_frame(&mut stream, &HandshakeRequest::current())
            .await
            .expect("send handshake");
        let reply: Option<HandshakeResponse> = read_frame(&mut stream).await.expect("handshake");
        assert!(reply.expect("handshake reply").compatible);

        let request = |id, method: &str, params| IpcRequest {
            id,
            method: method.to_string(),
            params,
            client_path: None,
        };
        let params = json!({ "file": file, "workspace_root": workspace.root() });
        for request in [
            request(7, "lsp/outline", params.clone()),
            request(8, "daemon/status", json!({})),
            request(9, "lsp/check", params),
        ] {
            write_frame(&mut stream, &request).await.expect("send");
        }

        // The outline is stuck until the signal, but the status is not. A single-threaded
        // server handles the check after the outline.
        let mut next = async || {
            let response: Option<IpcResponse> = read_frame(&mut stream).await.expect("response");
            let response = response.expect("open connection");
            assert!(response.error.is_none(), "{response:?}");
            response.id
        };
        assert_ne!(next().await, 7);
        workspace.signal("finish-symbols");
        let mut rest = [next().await, next().await];
        rest.sort_unstable();
        assert!(rest.contains(&7), "{rest:?}");
    });
}

fn mcp_reuses_its_connection_and_reconnects_after_a_restart() {
    let workspace = Workspace::new("echo");
    workspace.write("main.ts", "export const a = 1;\n");
    let cli = Cli::new(&workspace);
    let mut mcp = Mcp::start(&cli);
    mcp.expect_check("main.ts from server 1");

    let accepted = || {
        let status = cli.status();
        status["status"]["connections_accepted"]
            .as_u64()
            .expect("connection count")
    };
    let before = accepted();
    for _ in 0..3 {
        mcp.expect_check("main.ts from server 1");
    }
    // Only the status query itself opened another connection.
    assert_eq!(accepted(), before + 1);

    // An idle connection must not keep the daemon from stopping.
    let pid = cli.status()["status"]["pid"].clone();
    let started = Instant::now();
    assert!(cli.run(&["stop"]).status.success());
    wait_until("server of the stopped daemon to exit", || {
        workspace.count("exit") == 1
    });
    assert!(started.elapsed() < Duration::from_secs(8));

    mcp.expect_check("main.ts from server 2");
    assert_ne!(cli.status()["status"]["pid"], pid);

    mcp.finish();
    let stats = cli.run(&["stats", "--json"]);
    let ledger: Value = serde_json::from_slice(&stats.stdout).expect("ledger JSON");
    assert_eq!(ledger["by_tool"]["check"]["calls"], 5);
}

fn mcp_keeps_answering_while_a_tool_call_runs() {
    let workspace = Workspace::new("slow-symbols");
    workspace.write("main.ts", "export const a = 1;\n");
    let cli = Cli::new(&workspace);
    let mut mcp = Mcp::start(&cli);
    let outline = json!({ "name": "outline", "arguments": { "file": "main.ts" } });

    mcp.send(json!({ "id": "slow", "method": "tools/call", "params": outline }));
    mcp.send(json!({ "id": "cancelled", "method": "tools/call", "params": outline }));
    wait_until("server to work on the outline", || {
        workspace.count("textDocument/documentSymbol") >= 1
    });
    // The server is stuck until the signal below, so these would hang if they had to wait.
    let started = Instant::now();
    mcp.send(json!({ "id": 2, "method": "ping" }));
    assert_eq!(mcp.receive()["id"], 2);
    assert!(started.elapsed() < Duration::from_secs(1));

    mcp.send(json!({
        "method": "notifications/cancelled",
        "params": { "requestId": "cancelled" }
    }));
    mcp.send(json!({ "id": 3, "method": "ping" }));
    assert_eq!(mcp.receive()["id"], 3);

    // Closing the input neither loses the pending response nor keeps the process alive.
    drop(mcp.stdin.take());
    std::thread::sleep(Duration::from_millis(200));
    workspace.signal("finish-symbols");
    let response = mcp.receive();
    assert_eq!(response["id"], "slow");
    assert_eq!(response["result"]["isError"], false, "{response}");
    let mut rest = String::new();
    mcp.stdout.read_to_string(&mut rest).expect("read the rest");
    assert_eq!(rest, "");
    mcp.finish();
}

fn rejected_request_is_not_sent_twice() {
    let workspace = Workspace::new("echo");
    workspace.write("main.ts", "export const a = 1;\n");
    workspace.signal("fail-start");
    workspace.signal("exit-now");
    let cli = Cli::new(&workspace);
    let check = cli.run(&["check", "main.ts"]);
    assert!(!check.status.success(), "{check:?}");
    let stderr = String::from_utf8_lossy(&check.stderr).into_owned();
    assert!(stderr.contains("exited during initialization"), "{stderr}");
    assert_eq!(workspace.count("initialize"), 1);
}

/// `fastlsp mcp` child process driven over its standard streams.
struct Mcp {
    child: std::process::Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl Mcp {
    fn start(cli: &Cli) -> Self {
        let mut child = cli
            .command(&["mcp"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .expect("spawn fastlsp mcp");
        Self {
            stdin: child.stdin.take(),
            stdout: BufReader::new(child.stdout.take().expect("stdout")),
            child,
        }
    }

    fn send(&mut self, mut message: Value) {
        message["jsonrpc"] = json!("2.0");
        let stdin = self.stdin.as_mut().expect("open stdin");
        writeln!(stdin, "{message}").expect("send message");
    }

    fn receive(&mut self) -> Value {
        let mut line = String::new();
        self.stdout.read_line(&mut line).expect("read response");
        serde_json::from_str(&line).expect("JSON response")
    }

    fn expect_check(&mut self, diagnostic: &str) {
        self.send(json!({
            "id": 1,
            "method": "tools/call",
            "params": { "name": "check", "arguments": { "path": "main.ts" } }
        }));
        let response = self.receive();
        let text = response["result"]["content"][0]["text"].to_string();
        assert!(text.contains(diagnostic), "{response}");
    }

    fn finish(mut self) {
        drop(self.stdin);
        assert!(self.child.wait().expect("wait for mcp").success());
    }
}

// --- Windows launchers -------------------------------------------------------

#[cfg(windows)]
fn windows_npm_launcher_runs_without_a_shell() {
    let workspace = Workspace::new("echo");
    let bin = workspace.outside("node_modules").join(".bin");
    std::fs::create_dir_all(&bin).expect("create bin dir");
    // A launcher as written by npm, with the scripted server standing in for `node`.
    let launcher = concat!(
        "@ECHO off\r\n",
        "SETLOCAL\r\n",
        "SET dp0=%~dp0\r\n",
        "SET \"_prog=%dp0%\\node.exe\"\r\n",
        "\"%_prog%\"  \"%dp0%\\..\\vtsls\\bin\\vtsls.js\" %*\r\n",
    );
    std::fs::write(bin.join("vtsls.cmd"), launcher).expect("write launcher");
    let this = std::env::current_exe().expect("test binary path");
    if std::fs::hard_link(&this, bin.join("node.exe")).is_err() {
        std::fs::copy(&this, bin.join("node.exe")).expect("install node");
    }
    let script = bin
        .parent()
        .expect("node_modules")
        .join("vtsls")
        .join("bin");
    std::fs::create_dir_all(&script).expect("create package");
    std::fs::write(script.join("vtsls.js"), "").expect("write script");

    let file = workspace.write("main.ts", "export const a = 1;\n");
    let daemon = Daemon::new();
    let request = daemon.start_from(Some(&bin), "lsp/check", json!({ "file": file }));
    let response = daemon.runtime.block_on(request).expect("request task");
    let summary = serde_json::from_value(response.result.expect("result")).expect("summary");
    assert_eq!(messages(&summary), ["main.ts from server 1"]);
    // The tracked process is the server itself and not a `cmd.exe` wrapping it.
    let pids: Vec<String> = daemon.server_pids().iter().map(u32::to_string).collect();
    assert_eq!(pids, [workspace.state("pid")]);
}
