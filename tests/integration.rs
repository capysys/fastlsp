use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tempfile::TempDir;

/// A daemon of its own for one test, stopped at the end. The one of the user, and what it has
/// cached, is left alone.
struct IsolatedDaemon {
    home: TempDir,
}

impl IsolatedDaemon {
    fn new() -> Self {
        Self {
            home: TempDir::new().expect("create home"),
        }
    }

    fn command(&self) -> Command {
        let home = self.home.path();
        // The IPC endpoint is derived from the user name on Windows and from the runtime
        // directory on Unix.
        let user = format!("fastlsp-{}", home.display());
        let mut command = Command::new(fastlsp_bin());
        command
            .env("USERNAME", &user)
            .env("USER", &user)
            .env("FASTLSP_STATS_PATH", home.join("stats.json"))
            .stdin(Stdio::null());
        // Where `rust-analyzer` finds the toolchain once the home directory is another one.
        if let Some(real_home) = std::env::var_os("HOME") {
            for (name, dir) in [("CARGO_HOME", ".cargo"), ("RUSTUP_HOME", ".rustup")] {
                if std::env::var_os(name).is_none() {
                    command.env(name, Path::new(&real_home).join(dir));
                }
            }
        }
        for name in ["HOME", "XDG_RUNTIME_DIR", "LOCALAPPDATA", "APPDATA"] {
            command.env(name, home);
        }
        for name in ["XDG_CONFIG_HOME", "XDG_CACHE_HOME"] {
            command.env_remove(name);
        }
        command
    }
}

impl Drop for IsolatedDaemon {
    fn drop(&mut self) {
        let _ = self.command().arg("stop").output();
    }
}

fn fastlsp_bin() -> &'static str {
    env!("CARGO_BIN_EXE_fastlsp")
}

fn send_json_line(stdin: &mut impl Write, payload: &Value) {
    let line = serde_json::to_string(payload).expect("serialize request");
    stdin.write_all(line.as_bytes()).expect("write request");
    stdin.write_all(b"\n").expect("write newline");
    stdin.flush().expect("flush stdin");
}

fn read_json_line(reader: &mut BufReader<impl Read>) -> Value {
    let mut line = String::new();
    let n = reader.read_line(&mut line).expect("read stdout line");
    assert!(n > 0, "unexpected EOF reading MCP response");
    serde_json::from_str(line.trim()).expect("valid JSON-RPC response")
}

#[test]
fn mcp_initialize_latency_discovery_and_schema_budget() {
    let mut child = Command::new(fastlsp_bin())
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn fastlsp mcp");

    let mut stdin = child.stdin.take().expect("capture stdin");
    let stdout = child.stdout.take().expect("capture stdout");
    let mut reader = BufReader::new(stdout);

    // 1. Measure MCP `initialize` round-trip latency (must be <100 ms in CI).
    let init_start = Instant::now();
    send_json_line(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "integration-test", "version": "0.1.0" }
            }
        }),
    );
    let init_resp = read_json_line(&mut reader);
    let init_ms = init_start.elapsed().as_secs_f64() * 1000.0;
    println!("MCP initialize latency: {init_ms:.2} ms");
    assert!(
        init_ms < 100.0,
        "MCP initialize exceeded 100ms CI budget: {init_ms:.2} ms"
    );
    assert_eq!(init_resp["id"], 1);
    assert!(init_resp.get("error").is_none());
    assert_eq!(init_resp["result"]["serverInfo"]["name"], "fastlsp");

    // 2. Notification must produce zero response.
    send_json_line(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }),
    );

    // 3. Discovery lists must return valid empty arrays (zero -32601 errors).
    send_json_line(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "resources/list" }),
    );
    let res_list = read_json_line(&mut reader);
    assert_eq!(res_list["id"], 2);
    assert!(res_list.get("error").is_none());
    assert_eq!(res_list["result"]["resources"], json!([]));

    send_json_line(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 3, "method": "resources/templates/list" }),
    );
    let tmpl_list = read_json_line(&mut reader);
    assert_eq!(tmpl_list["id"], 3);
    assert!(tmpl_list.get("error").is_none());
    assert_eq!(tmpl_list["result"]["resourceTemplates"], json!([]));

    send_json_line(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 4, "method": "prompts/list" }),
    );
    let prompts_list = read_json_line(&mut reader);
    assert_eq!(prompts_list["id"], 4);
    assert!(prompts_list.get("error").is_none());
    assert_eq!(prompts_list["result"]["prompts"], json!([]));

    send_json_line(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 5, "method": "ping" }),
    );
    let ping_resp = read_json_line(&mut reader);
    assert_eq!(ping_resp["id"], 5);
    assert!(ping_resp.get("error").is_none());
    assert_eq!(ping_resp["result"], json!({}));

    // 4. `tools/list` must expose exactly 4 lean tools within strict char/token budget.
    send_json_line(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 6, "method": "tools/list" }),
    );
    let tools_resp = read_json_line(&mut reader);
    assert_eq!(tools_resp["id"], 6);
    assert!(tools_resp.get("error").is_none());

    let tools = tools_resp["result"]["tools"]
        .as_array()
        .expect("tools array");
    assert_eq!(tools.len(), 4);
    let names: Vec<&str> = tools
        .iter()
        .map(|t| t["name"].as_str().expect("tool name"))
        .collect();
    assert_eq!(names, vec!["check", "impact", "context", "outline"]);

    let schema_serialized = serde_json::to_string(&tools_resp["result"]).expect("serialize tools");
    let char_count = schema_serialized.chars().count();
    let token_est = char_count.div_ceil(4);
    println!("MCP tools/list schema footprint: {char_count} chars (~{token_est} tokens)");
    assert!(
        char_count < 1_800,
        "tools/list schema exceeded 1,800 chars: {char_count}"
    );
    assert!(
        token_est < 450,
        "tools/list schema exceeded 450 tokens: {token_est}"
    );

    drop(stdin);
    let status = child.wait().expect("wait for fastlsp mcp");
    assert!(status.success(), "fastlsp mcp exited with {status}");
}

#[test]
fn mcp_stderr_unconsumed_pipe_never_deadlocks() {
    let mut child = Command::new(fastlsp_bin())
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        // Intentionally pipe stderr and NEVER read from it while the child runs.
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn fastlsp mcp");

    // Keep handle alive without reading so the OS pipe buffer stays unconsumed.
    let mut _unconsumed_stderr = child.stderr.take().expect("capture stderr");
    let mut stdin = child.stdin.take().expect("capture stdin");
    let stdout = child.stdout.take().expect("capture stdout");
    let mut reader = BufReader::new(stdout);

    let start = Instant::now();
    send_json_line(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
    );
    let _ = read_json_line(&mut reader);

    // Send a burst of requests across all discovery methods to confirm zero stderr traffic.
    let methods = [
        "tools/list",
        "resources/list",
        "resources/templates/list",
        "prompts/list",
        "ping",
    ];
    let mut id = 2u64;
    for _ in 0..10 {
        for method in methods {
            send_json_line(
                &mut stdin,
                &json!({ "jsonrpc": "2.0", "id": id, "method": method }),
            );
            let resp = read_json_line(&mut reader);
            assert_eq!(resp["id"], id);
            assert!(resp.get("error").is_none());
            id += 1;
        }
    }

    drop(stdin);
    let status = child.wait().expect("wait for fastlsp mcp");
    assert!(status.success(), "fastlsp mcp did not exit cleanly");
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "stderr-unconsumed test took unexpectedly long"
    );

    // Verify 0 bytes were ever written to stderr.
    let mut stderr_bytes = Vec::new();
    _unconsumed_stderr
        .read_to_end(&mut stderr_bytes)
        .expect("read stderr after exit");
    assert!(
        stderr_bytes.is_empty(),
        "fastlsp mcp wrote {} unexpected bytes to stderr: {}",
        stderr_bytes.len(),
        String::from_utf8_lossy(&stderr_bytes)
    );
}

#[test]
fn install_lossless_toml_json_backup_rules_and_uninstall_round_trip() {
    let tmp = TempDir::new().expect("create temp home");
    let home = tmp.path();

    // Seed pre-existing client configs with comments and unrelated keys.
    let codex_dir = home.join(".codex");
    fs::create_dir_all(&codex_dir).expect("mkdir .codex");
    let codex_cfg = codex_dir.join("config.toml");
    let original_toml = "\
# Top-level user comment must survive untouched
model = \"default\" # inline user comment

[profiles.dev]
# Profile comment
approval = \"auto\"
";
    fs::write(&codex_cfg, original_toml).expect("write codex config");

    let claude_cfg = home.join(".claude.json");
    let original_claude = r#"{
  "theme": "dark",
  "mcpServers": {
    "existing": {
      "command": "existing-server",
      "args": ["--stdio"]
    }
  }
}
"#;
    fs::write(&claude_cfg, original_claude).expect("write claude config");

    let ag_dir = home.join(".gemini").join("config");
    fs::create_dir_all(&ag_dir).expect("mkdir .gemini/config");
    let ag_cfg = ag_dir.join("mcp_config.json");
    let original_ag = r#"{
  "customSetting": true,
  "mcpServers": {
    "keepMe": {
      "command": "keep-mcp",
      "args": []
    }
  }
}
"#;
    fs::write(&ag_cfg, original_ag).expect("write antigravity config");

    // Pre-existing user rules file to verify non-destructive injection & removal.
    let codex_rules = codex_dir.join("AGENTS.md");
    let original_rules = "# Personal Instructions\n\nKeep commits concise.\n";
    fs::write(&codex_rules, original_rules).expect("write user rules");

    // 1. `--dry-run` must not modify any files or create backups.
    let dry = Command::new(fastlsp_bin())
        .args([
            "install",
            "--client",
            "all",
            "--dry-run",
            "--with-rules",
            "--home",
        ])
        .arg(home)
        .output()
        .expect("run fastlsp install --dry-run");
    assert!(dry.status.success(), "dry-run failed: {dry:?}");
    assert_eq!(fs::read_to_string(&codex_cfg).unwrap(), original_toml);
    assert!(!home.join(".codex/config.toml.fastlsp.bak").exists());
    assert!(!home.join(".claude.json.fastlsp.bak").exists());

    // 2. Real install with `--with-rules`.
    let inst = Command::new(fastlsp_bin())
        .args(["install", "--client", "all", "--with-rules", "--home"])
        .arg(home)
        .output()
        .expect("run fastlsp install");
    assert!(
        inst.status.success(),
        "install failed: {}",
        String::from_utf8_lossy(&inst.stderr)
    );

    // Verify backups exist with exact original content.
    assert_eq!(
        fs::read_to_string(home.join(".codex/config.toml.fastlsp.bak")).unwrap(),
        original_toml
    );
    assert_eq!(
        fs::read_to_string(home.join(".claude.json.fastlsp.bak")).unwrap(),
        original_claude
    );
    assert_eq!(
        fs::read_to_string(home.join(".gemini/config/mcp_config.json.fastlsp.bak")).unwrap(),
        original_ag
    );

    // Verify lossless TOML edit preserved all user comments.
    let updated_toml = fs::read_to_string(&codex_cfg).unwrap();
    assert!(updated_toml.contains("# Top-level user comment must survive untouched"));
    assert!(updated_toml.contains("# inline user comment"));
    assert!(updated_toml.contains("# Profile comment"));
    assert!(updated_toml.contains("[mcp_servers.fastlsp]"));
    assert!(updated_toml.contains("command = \"fastlsp\""));

    // Verify surgical JSON merges preserved existing keys & other servers.
    let claude_val: Value =
        serde_json::from_str(&fs::read_to_string(&claude_cfg).unwrap()).unwrap();
    assert_eq!(claude_val["theme"], "dark");
    assert_eq!(
        claude_val["mcpServers"]["existing"]["command"],
        "existing-server"
    );
    assert_eq!(claude_val["mcpServers"]["fastlsp"]["command"], "fastlsp");
    assert_eq!(claude_val["mcpServers"]["fastlsp"]["args"], json!(["mcp"]));

    let ag_val: Value = serde_json::from_str(&fs::read_to_string(&ag_cfg).unwrap()).unwrap();
    assert_eq!(ag_val["customSetting"], true);
    assert_eq!(ag_val["mcpServers"]["keepMe"]["command"], "keep-mcp");
    assert_eq!(ag_val["mcpServers"]["fastlsp"]["command"], "fastlsp");

    // Verify reversible rules block injected into all 3 client rules files.
    let updated_rules = fs::read_to_string(&codex_rules).unwrap();
    assert!(updated_rules.contains("Keep commits concise."));
    assert!(updated_rules.contains("<!-- fastlsp:start -->"));
    assert!(updated_rules.contains("<!-- fastlsp:end -->"));
    assert!(home.join(".claude/CLAUDE.md").is_file());
    assert!(home.join(".gemini/GEMINI.md").is_file());

    // 3. Uninstall cleanly removes fastlsp entries and managed rules while keeping user data.
    let uninst = Command::new(fastlsp_bin())
        .args([
            "install",
            "--client",
            "all",
            "--uninstall",
            "--with-rules",
            "--home",
        ])
        .arg(home)
        .output()
        .expect("run fastlsp install --uninstall");
    assert!(
        uninst.status.success(),
        "uninstall failed: {}",
        String::from_utf8_lossy(&uninst.stderr)
    );

    let after_toml = fs::read_to_string(&codex_cfg).unwrap();
    assert!(after_toml.contains("# Top-level user comment must survive untouched"));
    assert!(after_toml.contains("# inline user comment"));
    assert!(after_toml.contains("# Profile comment"));
    assert!(!after_toml.contains("fastlsp"));

    let after_claude: Value =
        serde_json::from_str(&fs::read_to_string(&claude_cfg).unwrap()).unwrap();
    assert_eq!(after_claude["theme"], "dark");
    assert_eq!(
        after_claude["mcpServers"]["existing"]["command"],
        "existing-server"
    );
    assert!(after_claude["mcpServers"].get("fastlsp").is_none());

    let after_ag: Value = serde_json::from_str(&fs::read_to_string(&ag_cfg).unwrap()).unwrap();
    assert_eq!(after_ag["customSetting"], true);
    assert_eq!(after_ag["mcpServers"]["keepMe"]["command"], "keep-mcp");
    assert!(after_ag["mcpServers"].get("fastlsp").is_none());

    let after_rules = fs::read_to_string(&codex_rules).unwrap();
    assert_eq!(after_rules, original_rules);

    // 4. `--print-config json` and `--print-config toml` render valid snippets.
    let json_snip = Command::new(fastlsp_bin())
        .args(["install", "--print-config", "json"])
        .output()
        .expect("print-config json");
    assert!(json_snip.status.success());
    let parsed_snip: Value = serde_json::from_slice(&json_snip.stdout).expect("valid JSON snippet");
    assert_eq!(parsed_snip["mcpServers"]["fastlsp"]["command"], "fastlsp");

    let toml_snip = Command::new(fastlsp_bin())
        .args(["install", "--print-config", "toml"])
        .output()
        .expect("print-config toml");
    assert!(toml_snip.status.success());
    let toml_str = String::from_utf8(toml_snip.stdout).unwrap();
    assert!(toml_str.contains("[mcp_servers.fastlsp]"));
}

#[test]
fn live_rust_analyzer_end_to_end_when_available() {
    let daemon = IsolatedDaemon::new();
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let servers = fastlsp::daemon::registry::detect_installed_servers(
        Some(manifest_dir),
        &fastlsp::daemon::registry::GlobalConfig::default(),
    );
    let ra_path = servers
        .iter()
        .find(|s| s.preset_id == "rust-analyzer" && s.installed)
        .and_then(|s| s.resolved_path.as_ref());

    let Some(ra_exe) = ra_path else {
        eprintln!("skipping live rust-analyzer e2e test: rust-analyzer not installed");
        return;
    };
    if !fastlsp::daemon::registry::is_runnable_rust_analyzer(ra_exe) {
        eprintln!(
            "skipping live rust-analyzer e2e test: '{}' failed --version check",
            ra_exe.display()
        );
        return;
    }

    // 1. `fastlsp doctor --json`
    let doctor = daemon
        .command()
        .args(["doctor", "--json"])
        .current_dir(manifest_dir)
        .output()
        .expect("run fastlsp doctor");
    assert!(
        doctor.status.success(),
        "doctor failed: {}",
        String::from_utf8_lossy(&doctor.stderr)
    );
    let doctor_json: Value = serde_json::from_slice(&doctor.stdout).expect("valid doctor JSON");
    let ra_installed = doctor_json["servers"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["preset_id"] == "rust-analyzer" && s["installed"] == true);
    assert!(ra_installed, "expected rust-analyzer to be detected");

    // 2. `fastlsp outline src/lib.rs`
    let outline = daemon
        .command()
        .args(["outline", "src/lib.rs"])
        .current_dir(manifest_dir)
        .output()
        .expect("run fastlsp outline");
    assert!(
        outline.status.success(),
        "outline failed: {}",
        String::from_utf8_lossy(&outline.stderr)
    );
    let outline_text = String::from_utf8_lossy(&outline.stdout);
    assert!(
        outline_text.contains("PROTOCOL_VERSION") || outline_text.contains("BINARY_VERSION"),
        "expected outline of src/lib.rs to include crate constants, got:\n{outline_text}"
    );

    // 3. `fastlsp check src/lib.rs`. The first compiler run may take longer than one call waits.
    let deadline = Instant::now() + Duration::from_secs(240);
    let mut checks = 0;
    let check = loop {
        checks += 1;
        let check = daemon
            .command()
            .args(["check", "src/lib.rs"])
            .current_dir(manifest_dir)
            .output()
            .expect("run fastlsp check");
        if check.status.code() != Some(3) || Instant::now() > deadline {
            break check;
        }
        assert!(String::from_utf8_lossy(&check.stdout).contains("[status: partial"));
    };
    assert_eq!(check.status.code(), Some(0), "{check:?}");
    let text = String::from_utf8_lossy(&check.stdout);
    assert!(text.contains("[status: complete | scope: file "), "{text}");

    // 4. `fastlsp hook --file src/lib.rs` says that it has checked the file.
    let hook = daemon
        .command()
        .args(["hook", "--file", "src/lib.rs"])
        .current_dir(manifest_dir)
        .output()
        .expect("run fastlsp hook");
    assert_eq!(hook.status.code(), Some(0), "{hook:?}");
    let text = String::from_utf8_lossy(&hook.stdout);
    assert!(
        text.starts_with("[fastlsp] complete: no errors in "),
        "{text}"
    );
    assert!(hook.stderr.is_empty(), "{hook:?}");

    // 5. Verify isolated stats ledger recorded outline + check + hook without double-counting.
    let stats_out = daemon
        .command()
        .args(["stats", "--json"])
        .output()
        .expect("run fastlsp stats --json");
    assert!(stats_out.status.success());
    let stats_json: Value =
        serde_json::from_slice(&stats_out.stdout).expect("valid fastlsp stats --json");
    assert_eq!(stats_json["total_calls"], checks + 2);
    assert_eq!(stats_json["by_tool"]["outline"]["calls"], 1);
    assert_eq!(stats_json["by_tool"]["check"]["calls"], checks);
    assert_eq!(stats_json["by_tool"]["hook"]["calls"], 1);
    assert_eq!(stats_json["by_language"]["rust"]["calls"], checks + 2);
}

struct ChildKillGuard(Child);

impl Drop for ChildKillGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn send_http_1_1(port: u16, request: &str) -> (String, String) {
    let mut stream =
        TcpStream::connect(("127.0.0.1", port)).expect("connect to local fastlsp ui server");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    stream
        .write_all(request.as_bytes())
        .expect("write HTTP request");
    stream.flush().expect("flush HTTP request");

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read HTTP response");
    let text = String::from_utf8(raw).expect("valid UTF-8 HTTP response");
    let (head, body) = text
        .split_once("\r\n\r\n")
        .expect("HTTP response should contain header/body delimiter");
    (head.to_string(), body.to_string())
}

#[test]
fn stats_cli_json_table_and_reset_with_isolated_path() {
    let tmp = TempDir::new().expect("create temp dir");
    let stats_path = tmp.path().join("stats.json");

    // 1. Fresh empty ledger reports zeroed totals and computed latency metrics.
    let empty_out = Command::new(fastlsp_bin())
        .env("FASTLSP_STATS_PATH", &stats_path)
        .args(["stats", "--json"])
        .output()
        .expect("run fastlsp stats --json");
    assert!(
        empty_out.status.success(),
        "stats --json failed: {}",
        String::from_utf8_lossy(&empty_out.stderr)
    );
    let empty_json: Value = serde_json::from_slice(&empty_out.stdout).expect("valid stats JSON");
    assert_eq!(empty_json["version"], 2);
    assert_eq!(empty_json["total_calls"], 0);
    assert_eq!(empty_json["avg_latency_ms"], 0.0);
    assert_eq!(empty_json["median_latency_ms"], 0.0);

    // 2. Append two real CallRecords into the isolated ledger and verify CLI summary + JSON.
    let rec1 = fastlsp::stats::CallRecord {
        timestamp_unix_ms: 1_700_000_001_000,
        tool: "outline".to_string(),
        workspace: "/repo/demo".to_string(),
        language: "rust".to_string(),
        duration_ms: 12,
        saved_ms: None,
        client: "CLI".into(),
        output_bytes: 240,
        raw_bytes: Some(4_240),
        tokens_saved: 1_000,
    };
    let rec2 = fastlsp::stats::CallRecord {
        timestamp_unix_ms: 1_700_000_002_000,
        tool: "check".to_string(),
        workspace: "/repo/demo".to_string(),
        language: "rust".to_string(),
        duration_ms: 28,
        saved_ms: None,
        client: "CLI".into(),
        output_bytes: 16,
        raw_bytes: None,
        tokens_saved: 0,
    };
    fastlsp::stats::append_record_to(&stats_path, rec1).expect("append rec1");
    fastlsp::stats::append_record_to(&stats_path, rec2).expect("append rec2");

    let pop_json_out = Command::new(fastlsp_bin())
        .env("FASTLSP_STATS_PATH", &stats_path)
        .args(["stats", "--json"])
        .output()
        .expect("run fastlsp stats --json");
    assert!(pop_json_out.status.success());
    let pop_json: Value = serde_json::from_slice(&pop_json_out.stdout).expect("valid JSON");
    assert_eq!(pop_json["total_calls"], 2);
    assert_eq!(pop_json["total_tokens_saved"], 1_000);
    assert_eq!(pop_json["by_client"]["CLI"]["calls"], 2);
    assert_eq!(pop_json["by_workspace"]["/repo/demo"]["calls"], 2);
    assert_eq!(pop_json["has_measured_baseline"], false);
    assert!(pop_json["recent_calls"][0]["saved_ms"].is_null());
    assert_eq!(pop_json["avg_latency_ms"], 20.0);
    assert_eq!(pop_json["median_latency_ms"], 20.0);
    assert_eq!(pop_json["by_tool"]["outline"]["calls"], 1);
    assert_eq!(pop_json["by_tool"]["check"]["calls"], 1);
    assert_eq!(pop_json["by_language"]["rust"]["calls"], 2);

    let table_out = Command::new(fastlsp_bin())
        .env("FASTLSP_STATS_PATH", &stats_path)
        .arg("stats")
        .output()
        .expect("run fastlsp stats");
    assert!(table_out.status.success());
    let table_text = String::from_utf8_lossy(&table_out.stdout);
    assert!(table_text.contains("Total Semantic Calls"));
    assert!(table_text.contains("By Tool:"));
    assert!(table_text.contains("By Language:"));

    // 3. `fastlsp stats --reset` clears the ledger cleanly.
    let reset_out = Command::new(fastlsp_bin())
        .env("FASTLSP_STATS_PATH", &stats_path)
        .args(["stats", "--reset"])
        .output()
        .expect("run fastlsp stats --reset");
    assert!(reset_out.status.success());

    let after_reset = Command::new(fastlsp_bin())
        .env("FASTLSP_STATS_PATH", &stats_path)
        .args(["stats", "--json"])
        .output()
        .expect("run fastlsp stats --json after reset");
    assert!(after_reset.status.success());
    let reset_json: Value = serde_json::from_slice(&after_reset.stdout).expect("valid JSON");
    assert_eq!(reset_json["total_calls"], 0);
    assert!(reset_json["recent_calls"].as_array().unwrap().is_empty());
}

#[test]
fn ui_cli_binds_loopback_and_serves_html_api_and_404() {
    let tmp = TempDir::new().expect("create temp dir");
    let stats_path = tmp.path().join("stats.json");
    fastlsp::stats::append_record_to(
        &stats_path,
        fastlsp::stats::CallRecord {
            timestamp_unix_ms: 1_700_000_010_000,
            tool: "context".to_string(),
            workspace: "/repo/demo".to_string(),
            language: "typescript".to_string(),
            duration_ms: 18,
            saved_ms: None,
            client: "CLI".into(),
            output_bytes: 320,
            raw_bytes: Some(2_048),
            tokens_saved: 432,
        },
    )
    .expect("seed stats");

    let mut child = Command::new(fastlsp_bin())
        .env("FASTLSP_STATS_PATH", &stats_path)
        .args(["ui", "--port", "0", "--no-open"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn fastlsp ui");

    let stdout = child.stdout.take().expect("capture ui stdout");
    let _guard = ChildKillGuard(child);
    let mut reader = BufReader::new(stdout);

    let mut line = String::new();
    let n = reader.read_line(&mut line).expect("read ui banner line");
    assert!(n > 0, "fastlsp ui exited without printing listening URL");
    let trimmed = line.trim();
    let url = trimmed
        .strip_prefix("fastlsp ui listening on ")
        .unwrap_or_else(|| panic!("unexpected banner line: {trimmed}"));
    let port_str = url
        .strip_prefix("http://127.0.0.1:")
        .unwrap_or_else(|| panic!("UI must bind strictly to 127.0.0.1, got: {url}"));
    let port: u16 = port_str.parse().expect("valid ephemeral TCP port");
    assert!(port > 0);

    // 1. GET / returns 200 OK with embedded HTML dashboard for allowed loopback Hosts.
    let (root_head, root_body) = send_http_1_1(
        port,
        &format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
    );
    assert!(root_head.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(root_head.contains("Content-Type: text/html; charset=utf-8"));
    assert!(root_head.contains("Cache-Control: no-store"));
    assert!(root_body.contains("<!DOCTYPE html>"));
    assert!(root_body.contains("Copy shareable summary"));

    // 2. GET /api/stats returns seeded StatsLedger JSON + computed metrics.
    let (stats_head, stats_body) = send_http_1_1(
        port,
        &format!("GET /api/stats HTTP/1.1\r\nHost: localhost:{port}\r\n\r\n"),
    );
    assert!(stats_head.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(stats_head.contains("Content-Type: application/json; charset=utf-8"));
    let stats_json: Value = serde_json::from_str(&stats_body).expect("valid /api/stats JSON");
    assert_eq!(stats_json["total_calls"], 1);
    assert_eq!(stats_json["total_tokens_saved"], 432);
    assert_eq!(stats_json["median_latency_ms"], 18.0);
    assert_eq!(stats_json["avg_latency_ms"], 18.0);
    assert!(stats_json["token_reduction_pct"].as_f64().unwrap() > 0.0);

    // 3. GET /api/status returns valid live daemon + detected servers JSON.
    let (status_head, status_body) = send_http_1_1(
        port,
        &format!("GET /api/status HTTP/1.1\r\nHost: [::1]:{port}\r\n\r\n"),
    );
    assert!(status_head.starts_with("HTTP/1.1 200 OK\r\n"));
    let status_json: Value = serde_json::from_str(&status_body).expect("valid /api/status JSON");
    assert_eq!(status_json["binary_version"], fastlsp::BINARY_VERSION);
    assert!(status_json["running"].is_boolean());
    assert!(status_json["active_workspaces"].is_array());
    assert!(status_json["detected_servers"].is_array());

    // 4. DNS rebinding and cross-site POST /api/reset are rejected with 403 and do not reset.
    for rejected in [
        format!("GET /api/stats HTTP/1.1\r\nHost: attacker.example:{port}\r\n\r\n"),
        "GET /api/stats HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n".to_string(),
        format!(
            "POST /api/reset HTTP/1.1\r\nHost: attacker.example:{port}\r\nContent-Length: 0\r\n\r\n"
        ),
        format!(
            "POST /api/reset HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://attacker.example\r\nContent-Length: 0\r\n\r\n"
        ),
        format!(
            "POST /api/reset HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nSec-Fetch-Site: cross-site\r\nContent-Length: 0\r\n\r\n"
        ),
    ] {
        let (head, _) = send_http_1_1(port, &rejected);
        assert!(
            head.starts_with("HTTP/1.1 403 Forbidden\r\n"),
            "expected 403 for {rejected:?}, got: {head}"
        );
    }
    let (_, still_seeded_body) = send_http_1_1(
        port,
        &format!("GET /api/stats HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
    );
    let still_seeded: Value = serde_json::from_str(&still_seeded_body).expect("valid JSON");
    assert_eq!(still_seeded["total_calls"], 1);

    // 5. Same-origin POST /api/reset resets the ledger cleanly.
    let (reset_head, reset_body) = send_http_1_1(
        port,
        &format!(
            "POST /api/reset HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nSec-Fetch-Site: same-origin\r\nContent-Length: 0\r\n\r\n"
        ),
    );
    assert!(reset_head.starts_with("HTTP/1.1 200 OK\r\n"));
    let reset_json: Value = serde_json::from_str(&reset_body).expect("valid /api/reset JSON");
    assert_eq!(reset_json["total_calls"], 0);

    // 6. GET /nope returns 404 Not Found.
    let (missing_head, _) = send_http_1_1(
        port,
        &format!("GET /nope HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
    );
    assert!(missing_head.starts_with("HTTP/1.1 404 Not Found\r\n"));
}

#[test]
fn cli_help_and_non_tty_zero_arg_behavior_unchanged() {
    for flag in ["--help", "-h"] {
        let out = Command::new(fastlsp_bin())
            .arg(flag)
            .stdin(Stdio::null())
            .output()
            .expect("run fastlsp help");
        assert!(out.status.success(), "{flag} failed: {:?}", out.status);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("Usage: fastlsp"));
    }

    // Piped/non-TTY zero-arg invocation must print usage and exit non-zero (never launch UI).
    let piped = Command::new(fastlsp_bin())
        .stdin(Stdio::null())
        .output()
        .expect("run fastlsp with no args and null stdin");
    assert!(!piped.status.success());
    let stderr = String::from_utf8_lossy(&piped.stderr);
    assert!(stderr.contains("Usage: fastlsp"));
}
