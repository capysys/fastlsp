use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::Serialize;
use serde_json::{json, Value};

use crate::bench::local::{format_bench_table, run_local_bench};
use crate::daemon::client::{
    query_daemon_status_if_running, send_daemon_request, stop_daemon_if_running,
};
use crate::daemon::logger::default_log_dir;
use crate::daemon::registry::{
    default_global_config_path, detect_installed_servers, load_user_config, resolve_in_path,
    tools_in_use, GlobalConfig, ServerDetection, ToolInUse,
};
use crate::daemon::server::{run_foreground_daemon, DaemonConfig};
use crate::error::Result;
use crate::install::{
    detect_installed_clients, format_install_run_report, print_config_snippet, resolve_home_dir,
    run_install_full, ClientTarget, InstallOptions, PrintConfigFormat,
};
use crate::ipc::ipc_endpoint_display;
use crate::lsp::diagnostics::DiagnosticsSummary;
use crate::lsp::uri::{display_path, strip_windows_verbatim_prefix};
use crate::lsp::verdict::CheckStatus;
use crate::mcp::stdio::run_mcp_stdio;
use crate::stats::{
    format_stats_table, load_default_ledger, record_tool_invocation, reset_default_ledger,
};
use crate::tools::check::{
    execute_check_on, failed_check, format_check_text, resolve_check_target, CheckTarget,
};
use crate::tools::context::{execute_context, format_context_text};
use crate::tools::hook::execute_hook;
use crate::tools::impact::{
    execute_impact, format_impact_text, ImpactOptions, DEFAULT_IMPACT_LIMIT,
};
use crate::tools::outline::{execute_outline, format_outline_text};
use crate::tools::path_filter::split_patterns;
use crate::tools::{ToolBackend, INDEXING_WARNING};
use crate::ui::{run_ui_server, DEFAULT_UI_PORT};
use crate::update::{is_newer, passive_latest_version, run_update};

/// Exit code of commands whose result may be incomplete, for example because the language server
/// had not finished loading the project. Errors exit with 1 and invalid arguments with 2.
pub const EXIT_INCOMPLETE: u8 = 3;

/// Language servers kept warm between calls, for coding agents (CLI and MCP server).
#[derive(Debug, Parser)]
#[command(
    name = "fastlsp",
    version,
    about,
    long_about = None,
    after_help = "Exit codes: 0 complete result (which may contain errors in your code), \
                  1 failure, 2 invalid arguments, 3 incomplete result (partial or stale)"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Start the MCP JSON-RPC 2.0 stdio server.
    Mcp,

    /// Manage the persistent background LSP daemon.
    Daemon(DaemonArgs),

    /// Show whether the background daemon is running (same as `daemon --status`).
    Status(StatusArgs),

    /// Stop the background daemon (same as `daemon --stop`).
    Stop(StopArgs),

    /// Retrieve prioritized diagnostics for a file or directory (capped to top 20) and state
    /// whether they are complete.
    Check(CheckArgs),

    /// Find all references to a symbol, counted per file with production code first.
    Impact(ImpactArgs),

    /// Inspect hover signature, definition, and surrounding context for a symbol.
    Context(SymbolQueryArgs),

    /// List compact document symbols and line ranges for a file.
    Outline(OutlineArgs),

    /// Post-edit hook that states whether the file was checked and lists its errors.
    Hook(HookArgs),

    /// Diagnose installed language servers, IPC channel, and environment health.
    Doctor(DoctorArgs),

    /// Run local CLI check vs. warm fastlsp latency and footprint benchmarks.
    Bench(BenchArgs),

    /// Configure Tier-1 MCP clients with lossless edits, backups, and optional rules.
    Install(InstallArgs),

    /// View or reset local zero-telemetry time and token savings statistics.
    Stats(StatsArgs),

    /// Serve the embedded 127.0.0.1 local web dashboard.
    Ui(UiArgs),

    /// Update fastlsp to the latest release, verified with SHA-256.
    Update(UpdateArgs),
}

#[derive(Debug, Args)]
pub struct DaemonArgs {
    /// Run the daemon directly in the foreground (logs strictly to rotating files).
    #[arg(long)]
    pub foreground: bool,

    /// Request graceful shutdown of the running background daemon.
    #[arg(long, conflicts_with = "foreground")]
    pub stop: bool,

    /// Query status of the currently running daemon.
    #[arg(long, conflicts_with_all = ["foreground", "stop"])]
    pub status: bool,

    /// Output status as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct StatusArgs {
    /// Output status as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct StopArgs {
    /// Output the result as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct UpdateArgs {
    /// Only report whether an update is available, without changing anything.
    #[arg(long)]
    pub check: bool,
}

#[derive(Debug, Args)]
pub struct CheckArgs {
    /// Optional path to a source file or directory (defaults to current working directory).
    pub path: Option<PathBuf>,

    /// Output structured JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct ImpactArgs {
    #[command(flatten)]
    pub query: SymbolQueryArgs,

    /// Report only the number of references per file.
    #[arg(long)]
    pub summary_only: bool,

    /// Keep only matching files: glob, path prefix or part of a path (comma-separated or repeated).
    #[arg(long, value_name = "PATTERN")]
    pub path_filter: Vec<String>,

    /// Leave out matching files, with the same patterns as --path-filter.
    #[arg(long, value_name = "PATTERN")]
    pub exclude: Vec<String>,

    /// Maximum number of reference lines.
    #[arg(long, default_value_t = DEFAULT_IMPACT_LIMIT)]
    pub limit: usize,

    /// Number of reference lines to skip.
    #[arg(long, default_value_t = 0)]
    pub offset: usize,
}

#[derive(Debug, Args)]
pub struct SymbolQueryArgs {
    /// Path to the source file containing the symbol.
    pub file: PathBuf,

    /// Identifier name to locate.
    pub symbol: String,

    /// Optional 1-based line hint to disambiguate multiple occurrences.
    #[arg(long)]
    pub line: Option<u32>,

    /// Output structured JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct OutlineArgs {
    /// Path to the source file to outline.
    pub file: PathBuf,

    /// Output structured JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct HookArgs {
    /// Path to the edited source file to check.
    #[arg(long)]
    pub file: PathBuf,

    /// Seconds after which the hook says that there is no verdict yet, instead of waiting on.
    #[arg(
        long,
        value_name = "SECONDS",
        default_value_t = 40,
        value_parser = clap::value_parser!(u64).range(1..=600)
    )]
    pub max_wait: u64,
}

#[derive(Debug, Args)]
pub struct DoctorArgs {
    /// Output machine-readable JSON report.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct BenchArgs {
    /// Output machine-readable JSON report.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct StatsArgs {
    /// Output full stats ledger and computed latency metrics as JSON.
    #[arg(long)]
    pub json: bool,

    /// Reset the local savings ledger to zero.
    #[arg(long)]
    pub reset: bool,
}

#[derive(Debug, Args)]
pub struct UiArgs {
    /// Local TCP port to bind strictly on 127.0.0.1 (use 0 for an ephemeral port).
    #[arg(long, default_value_t = DEFAULT_UI_PORT)]
    pub port: u16,

    /// Do not open the dashboard URL automatically.
    #[arg(long)]
    pub no_open: bool,

    /// Force opening the dashboard in a normal browser tab instead of app-window mode.
    #[arg(long)]
    pub browser: bool,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum ClientArg {
    Codex,
    Claude,
    Antigravity,
    All,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum PrintFormatArg {
    Json,
    Toml,
}

#[derive(Debug, Args)]
pub struct InstallArgs {
    /// Target MCP client to configure (codex, claude, antigravity, or all).
    #[arg(long, value_enum)]
    pub client: Option<ClientArg>,

    /// Preview planned changes without modifying any files or creating backups.
    #[arg(long)]
    pub dry_run: bool,

    /// Cleanly remove the fastlsp MCP server entry and managed rules block.
    #[arg(long)]
    pub uninstall: bool,

    /// Inject (or remove with --uninstall) the reversible fastlsp behavioral rules block.
    #[arg(long)]
    pub with_rules: bool,

    /// Skip creating (or removing) the Windows Start Menu shortcut.
    #[arg(long)]
    pub no_shortcut: bool,

    /// Print a ready-to-paste MCP configuration snippet for other clients.
    #[arg(long, value_enum)]
    pub print_config: Option<PrintFormatArg>,

    /// Override the user home directory (primarily for isolated environments and testing).
    #[arg(long)]
    pub home: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
struct DoctorReport {
    binary_version: &'static str,
    /// The program that was started.
    binary_path: Option<String>,
    /// The one that clients start by its name.
    binary_on_path: Option<String>,
    protocol_version: u32,
    platform: &'static str,
    arch: &'static str,
    ipc_endpoint: String,
    log_dir: String,
    global_config_path: String,
    cwd: String,
    wsl2_mnt_warning: Option<String>,
    daemon_running: bool,
    daemon_status: Option<Value>,
    servers: Vec<ServerDetection>,
    /// What runs for files in `cwd`.
    in_use: Vec<ToolInUse>,
}

/// Executes the parsed CLI subcommand.
pub async fn run() -> Result<ExitCode> {
    #[cfg(windows)]
    let cli = {
        use std::io::IsTerminal;
        if std::env::args_os().len() == 1 && std::io::stdin().is_terminal() {
            Cli::parse_from(["fastlsp", "ui"])
        } else {
            Cli::parse()
        }
    };
    #[cfg(not(windows))]
    let cli = Cli::parse();

    match cli.command {
        Commands::Check(args) => return handle_check(args).await,
        Commands::Impact(args) => return handle_impact(args).await,
        Commands::Context(args) => return handle_context(args).await,
        Commands::Outline(args) => return handle_outline(args).await,
        Commands::Mcp => run_mcp_stdio().await,
        Commands::Daemon(args) => handle_daemon(args).await,
        Commands::Status(args) => handle_status(args.json).await,
        Commands::Stop(args) => handle_stop(args.json).await,
        Commands::Doctor(args) => handle_doctor(args).await,
        Commands::Hook(args) => {
            let max_wait = Duration::from_secs(args.max_wait);
            let status = execute_hook(&args.file, max_wait).await?;
            return Ok(status.exit_code());
        }
        Commands::Bench(args) => handle_bench(args).await,
        Commands::Install(args) => handle_install(args),
        Commands::Stats(args) => handle_stats(args),
        Commands::Ui(args) => run_ui_server(args.port, args.no_open, args.browser).await,
        Commands::Update(args) => run_update(args.check).await,
    }?;
    Ok(ExitCode::SUCCESS)
}

impl CheckStatus {
    fn exit_code(self) -> ExitCode {
        match self {
            Self::Complete => ExitCode::SUCCESS,
            Self::Partial | Self::Stale => ExitCode::from(EXIT_INCOMPLETE),
            Self::Unavailable => ExitCode::FAILURE,
        }
    }
}

/// Prints the result of a tool and returns the matching exit code.
fn print_result(output: &str, json: bool, indexing: bool) -> ExitCode {
    println!("{output}");
    if !indexing {
        return ExitCode::SUCCESS;
    }
    if json {
        // The text report already contains the warning. JSON has a flag, which is easy to miss.
        eprintln!("{INDEXING_WARNING}");
    }
    ExitCode::from(EXIT_INCOMPLETE)
}

async fn handle_stop(json: bool) -> Result<()> {
    let stopped = stop_daemon_if_running().await?;
    if json {
        let report = if stopped {
            json!({ "stopped": true })
        } else {
            json!({ "stopped": false, "running": false })
        };
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else if stopped {
        println!("fastlsp daemon stopped.");
    } else {
        println!("fastlsp daemon is not running.");
    }
    Ok(())
}

async fn handle_status(json: bool) -> Result<()> {
    let status = query_daemon_status_if_running().await;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "running": status.is_some(),
                "status": status
            }))?
        );
        return Ok(());
    }
    let Some(status) = status else {
        println!("fastlsp daemon is not running.");
        return Ok(());
    };
    println!("{}", format_status_text(&status));
    Ok(())
}

/// Formats the response to `daemon/status`, with one line for each warm language server.
fn format_status_text(status: &Value) -> String {
    let number = |value: &Value, name: &str| value.get(name).and_then(Value::as_u64);
    let workspaces = status
        .get("active_workspaces")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let mut lines = vec![format!(
        "fastlsp daemon running (pid={}, uptime={}s, active_workspaces={})",
        number(status, "pid").unwrap_or(0),
        number(status, "uptime_secs").unwrap_or(0),
        workspaces.len()
    )];
    for workspace in workspaces {
        let text = |name: &str| workspace.get(name).and_then(Value::as_str).unwrap_or("?");
        let memory = number(workspace, "rss_bytes")
            .map_or_else(|| "?".to_string(), |bytes| (bytes >> 20).to_string());
        lines.push(format!(
            "  {} ({}): {memory} MiB",
            strip_windows_verbatim_prefix(text("manifest_root")),
            text("language")
        ));
    }
    lines.join("\n")
}

async fn handle_daemon(args: DaemonArgs) -> Result<()> {
    if args.foreground {
        return run_foreground_daemon(DaemonConfig::default()).await;
    }

    if args.stop {
        return handle_stop(args.json).await;
    }

    if args.status {
        return handle_status(args.json).await;
    }

    // Default `fastlsp daemon`: ensure background daemon is running and print status.
    let status = send_daemon_request("daemon/status", json!({}), true).await?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&status)?);
    } else {
        let pid = status.get("pid").and_then(Value::as_u64).unwrap_or(0);
        println!(
            "fastlsp daemon active (pid={pid}, ipc={})",
            ipc_endpoint_display()
        );
    }
    Ok(())
}

async fn handle_doctor(args: DoctorArgs) -> Result<()> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let global = load_user_config().unwrap_or_else(|err| {
        eprintln!("warning: {}", err.user_message());
        GlobalConfig::default()
    });
    let servers = detect_installed_servers(Some(&cwd), &global);
    let in_use = tools_in_use(&cwd, &global);
    let binary = std::env::current_exe().ok();
    let on_path = resolve_in_path("fastlsp");
    let daemon_status = query_daemon_status_if_running().await;
    let wsl2_mnt_warning = detect_wsl2_mnt_pitfall(&cwd);

    let report = DoctorReport {
        binary_version: crate::BINARY_VERSION,
        binary_path: binary.as_deref().map(display_path),
        binary_on_path: on_path.as_deref().map(display_path),
        protocol_version: crate::PROTOCOL_VERSION,
        platform: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        ipc_endpoint: ipc_endpoint_display(),
        log_dir: default_log_dir().display().to_string(),
        global_config_path: default_global_config_path().map_or_else(
            || "none, because this user has no home directory".to_string(),
            |path| path.display().to_string(),
        ),
        cwd: cwd.display().to_string(),
        wsl2_mnt_warning,
        daemon_running: daemon_status.is_some(),
        daemon_status,
        servers,
        in_use,
    };

    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    println!(
        "fastlsp doctor v{} (protocol v{})",
        report.binary_version, report.protocol_version
    );
    println!(
        "This binary:    {}",
        report.binary_path.as_deref().unwrap_or("unknown")
    );
    println!(
        "On PATH:        {}",
        describe_on_path(binary.as_deref(), on_path.as_deref())
    );
    println!("Platform:       {}/{}", report.platform, report.arch);
    println!("IPC endpoint:   {}", report.ipc_endpoint);
    println!("Log directory:  {}", report.log_dir);
    println!("Global config:  {}", report.global_config_path);
    println!(
        "Daemon status:  {}",
        describe_daemon(report.daemon_status.as_ref(), binary.as_deref())
    );

    if let Some(warning) = &report.wsl2_mnt_warning {
        println!("WARNING:        {warning}");
    }

    println!("\nLanguage Servers:");
    for srv in &report.servers {
        let langs = srv.languages.join(",");
        if let Some(path) = &srv.resolved_path {
            println!(
                "  [OK]      {:<28} ({:<21}) -> {} [{}]",
                srv.preset_id,
                langs,
                display_path(path),
                srv.source.map_or("unknown", |source| source.label())
            );
        } else {
            println!(
                "  [MISSING] {:<28} ({:<21}) -> binary '{}' not found; install: {}",
                srv.preset_id,
                langs,
                srv.binary_name,
                srv.install_hint
                    .as_deref()
                    .unwrap_or("see its documentation")
            );
        }
        if let Some(path) = &srv.ignored_path {
            println!(
                "            not run: {}; add the project to trusted_workspaces in the global config \
                 to use it",
                display_path(path)
            );
        }
    }

    println!("\nRuns for files in {}:", display_path(&cwd));
    for tool in &report.in_use {
        let what = match (&tool.path, tool.source, &tool.problem) {
            (Some(path), Some(source), _) => {
                format!(
                    "{} -> {} [{}]",
                    tool.name,
                    display_path(path),
                    source.label()
                )
            }
            (_, _, problem) => {
                format!("{}: {}", tool.name, problem.as_deref().unwrap_or("unknown"))
            }
        };
        let purpose = if tool.name == "cargo" {
            ", for check"
        } else {
            ""
        };
        println!("  {:<10} {what}{purpose}", tool.language);
    }

    if let Some(latest) = passive_latest_version().await {
        if is_newer(&latest, crate::BINARY_VERSION) {
            println!("\nUpdate available: v{latest} (run 'fastlsp update')");
        }
    }

    Ok(())
}

/// Tells whether clients that start `fastlsp` by its name get `this` binary.
fn describe_on_path(this: Option<&Path>, on_path: Option<&Path>) -> String {
    match on_path {
        None => "none, so clients need the full path as their command".to_string(),
        Some(found) if this.is_some_and(|this| is_same_file(this, found)) => {
            "this binary".to_string()
        }
        Some(found) => format!(
            "{} (another binary, which clients start by the name 'fastlsp')",
            display_path(found)
        ),
    }
}

/// Describes the running daemon, which may be another binary than `this`.
fn describe_daemon(status: Option<&Value>, this: Option<&Path>) -> String {
    let Some(status) = status else {
        return "stopped".to_string();
    };
    let text = |name: &str| status.get(name).and_then(Value::as_str);
    let version = text("binary_version").unwrap_or("?");
    // Versions before 0.8.0 do not tell.
    let Some(path) = text("binary_path") else {
        return format!("running, v{version}");
    };
    let is_this = this.is_some_and(|this| is_same_file(this, Path::new(path)));
    if is_this {
        format!("running, v{version}, this binary")
    } else {
        format!("running, v{version}, {path} (another binary, until 'fastlsp stop' ends it)")
    }
}

fn is_same_file(a: &Path, b: &Path) -> bool {
    a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

async fn handle_check(args: CheckArgs) -> Result<ExitCode> {
    let backend = ToolBackend::cli();
    let started = Instant::now();
    let render = |summary: &DiagnosticsSummary| -> Result<String> {
        if args.json {
            return Ok(serde_json::to_string_pretty(summary)?);
        }
        let cwd = std::env::current_dir().ok();
        Ok(format_check_text(summary, cwd.as_deref()))
    };
    let (target, summary) = match run_check(&backend, args.path.as_deref()).await {
        Ok(checked) => checked,
        Err(err) => {
            // The caller may only look at the output, which has to tell this from a result.
            println!("{}", render(&failed_check(args.path.as_deref(), &err))?);
            return Err(err);
        }
    };
    let output = render(&summary)?;
    println!("{output}");
    if summary.status != CheckStatus::Unavailable {
        record_tool_invocation(
            "check",
            Some(target.representative()),
            started.elapsed(),
            output.len() as u64 + 1,
        );
    }
    Ok(summary.status.exit_code())
}

async fn run_check(
    backend: &ToolBackend,
    path: Option<&std::path::Path>,
) -> Result<(CheckTarget, DiagnosticsSummary)> {
    let target = resolve_check_target(path)?;
    let summary = execute_check_on(backend, &target).await?;
    Ok((target, summary))
}

async fn handle_impact(args: ImpactArgs) -> Result<ExitCode> {
    let backend = ToolBackend::cli();
    let started = Instant::now();
    let options = ImpactOptions {
        limit: args.limit,
        offset: args.offset,
        summary_only: args.summary_only,
        path_filter: split_patterns(&args.path_filter),
        exclude: split_patterns(&args.exclude),
    };
    let args = args.query;
    let summary = execute_impact(&backend, &args.file, &args.symbol, args.line, &options).await?;
    let output = if args.json {
        serde_json::to_string_pretty(&summary)?
    } else {
        format_impact_text(&summary)
    };
    record_tool_invocation(
        "impact",
        Some(&args.file),
        started.elapsed(),
        output.len() as u64 + 1,
    );
    Ok(print_result(&output, args.json, summary.indexing))
}

async fn handle_context(args: SymbolQueryArgs) -> Result<ExitCode> {
    let backend = ToolBackend::cli();
    let started = Instant::now();
    let summary = execute_context(&backend, &args.file, &args.symbol, args.line).await?;
    let output = if args.json {
        serde_json::to_string_pretty(&summary)?
    } else {
        format_context_text(&summary)
    };
    record_tool_invocation(
        "context",
        Some(&args.file),
        started.elapsed(),
        output.len() as u64 + 1,
    );
    Ok(print_result(&output, args.json, summary.indexing))
}

async fn handle_outline(args: OutlineArgs) -> Result<ExitCode> {
    let backend = ToolBackend::cli();
    let started = Instant::now();
    let summary = execute_outline(&backend, &args.file).await?;
    let output = if args.json {
        serde_json::to_string_pretty(&summary)?
    } else {
        format_outline_text(&summary)
    };
    record_tool_invocation(
        "outline",
        Some(&args.file),
        started.elapsed(),
        output.len() as u64 + 1,
    );
    Ok(print_result(&output, args.json, summary.indexing))
}

fn handle_stats(args: StatsArgs) -> Result<()> {
    if args.reset {
        let cleared = reset_default_ledger()?;
        if args.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&cleared.into_snapshot())?
            );
        } else {
            println!("fastlsp stats ledger reset.");
        }
        return Ok(());
    }

    let snapshot = load_default_ledger()?.into_snapshot();
    if args.json {
        println!("{}", serde_json::to_string_pretty(&snapshot)?);
        return Ok(());
    }
    println!("{}", format_stats_table(&snapshot));
    Ok(())
}

async fn handle_bench(args: BenchArgs) -> Result<()> {
    let cwd = std::env::current_dir()?;
    let report = run_local_bench(&cwd).await?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    println!("{}", format_bench_table(&report));
    Ok(())
}

fn handle_install(args: InstallArgs) -> Result<()> {
    if let Some(fmt) = args.print_config {
        let format = match fmt {
            PrintFormatArg::Json => PrintConfigFormat::Json,
            PrintFormatArg::Toml => PrintConfigFormat::Toml,
        };
        println!("{}", print_config_snippet(format));
        return Ok(());
    }

    let targets = match args.client {
        Some(ClientArg::Codex) => vec![ClientTarget::Codex],
        Some(ClientArg::Claude) => vec![ClientTarget::Claude],
        Some(ClientArg::Antigravity) => vec![ClientTarget::Antigravity],
        Some(ClientArg::All) => ClientTarget::ALL.to_vec(),
        None => {
            let home = resolve_home_dir(args.home.as_deref())?;
            detect_installed_clients(&home)
        }
    };

    let opts = InstallOptions {
        targets,
        dry_run: args.dry_run,
        uninstall: args.uninstall,
        with_rules: args.with_rules,
        no_shortcut: args.no_shortcut,
        home_dir: args.home,
    };

    let report = run_install_full(&opts)?;
    println!("{}", format_install_run_report(&report, args.dry_run));
    Ok(())
}

/// Checks for the WSL2 `/mnt/<drive>/` 9P filesystem performance pitfall.
pub fn detect_wsl2_mnt_pitfall(cwd: &std::path::Path) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let proc_ver = std::fs::read_to_string("/proc/version").unwrap_or_default();
        let is_wsl = proc_ver.to_ascii_lowercase().contains("microsoft")
            || std::env::var_os("WSL_DISTRO_NAME").is_some();
        if is_wsl {
            return check_wsl_mnt_path(&cwd.to_string_lossy());
        }
        None
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = cwd;
        None
    }
}

/// Pure path evaluator for WSL2 `/mnt/<drive>/` detection (unit-testable on all OSes).
pub fn check_wsl_mnt_path(cwd_str: &str) -> Option<String> {
    if let Some(rest) = cwd_str.strip_prefix("/mnt/") {
        let mut chars = rest.chars();
        if let (Some(drive), Some('/')) = (chars.next(), chars.next()) {
            if drive.is_ascii_alphabetic() {
                return Some(format!(
                    "Running inside WSL2 on Windows-mounted path '{cwd_str}'. Cross-OS 9P I/O severely degrades LSP indexing and file watching; move the repository to the Linux filesystem (e.g., ~/projects) or run native Windows fastlsp.exe."
                ));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_wsl2_mnt_c_pitfall() {
        assert!(check_wsl_mnt_path("/mnt/c/Users/arthur/repo").is_some());
        assert!(check_wsl_mnt_path("/mnt/d/work/app").is_some());
        assert!(check_wsl_mnt_path("/home/arthur/projects/fastlsp").is_none());
    }

    #[test]
    fn parses_ui_cli_flags_including_browser_and_no_open() {
        let default_ui = Cli::try_parse_from(["fastlsp", "ui"]).unwrap();
        match default_ui.command {
            Commands::Ui(args) => {
                assert_eq!(args.port, DEFAULT_UI_PORT);
                assert!(!args.no_open);
                assert!(!args.browser);
            }
            _ => panic!("expected Ui subcommand"),
        }

        let browser_ui =
            Cli::try_parse_from(["fastlsp", "ui", "--port", "8080", "--browser"]).unwrap();
        match browser_ui.command {
            Commands::Ui(args) => {
                assert_eq!(args.port, 8080);
                assert!(!args.no_open);
                assert!(args.browser);
            }
            _ => panic!("expected Ui subcommand"),
        }

        let no_open_ui =
            Cli::try_parse_from(["fastlsp", "ui", "--port", "0", "--no-open"]).unwrap();
        match no_open_ui.command {
            Commands::Ui(args) => {
                assert_eq!(args.port, 0);
                assert!(args.no_open);
                assert!(!args.browser);
            }
            _ => panic!("expected Ui subcommand"),
        }
    }

    #[test]
    fn parses_impact_options() {
        let parse = |args: &[&str]| {
            let args = [&["fastlsp", "impact", "a.py", "main"], args].concat();
            match Cli::try_parse_from(args).unwrap().command {
                Commands::Impact(args) => args,
                _ => panic!("expected Impact subcommand"),
            }
        };
        let args = parse(&[]);
        assert_eq!((args.limit, args.offset), (DEFAULT_IMPACT_LIMIT, 0));
        assert!(!args.summary_only && args.path_filter.is_empty());

        let args = parse(&[
            "--summary-only",
            "--exclude",
            "docs_src,tests",
            "--exclude",
            "*.md",
            "--path-filter",
            "app/",
            "--limit",
            "5",
            "--offset",
            "10",
            "--line",
            "3",
            "--json",
        ]);
        assert!(args.summary_only && args.query.json);
        assert_eq!(split_patterns(&args.exclude), ["docs_src", "tests", "*.md"]);
        assert_eq!(args.path_filter, ["app/"]);
        assert_eq!((args.limit, args.offset, args.query.line), (5, 10, Some(3)));
    }

    #[test]
    fn parses_update_and_stop_subcommands() {
        let parse = |args: &[&str]| Cli::try_parse_from(args).map(|cli| cli.command);

        assert!(matches!(
            parse(&["fastlsp", "update"]),
            Ok(Commands::Update(UpdateArgs { check: false }))
        ));
        assert!(matches!(
            parse(&["fastlsp", "update", "--check"]),
            Ok(Commands::Update(UpdateArgs { check: true }))
        ));
        assert!(matches!(
            parse(&["fastlsp", "status", "--json"]),
            Ok(Commands::Status(StatusArgs { json: true }))
        ));
        assert!(matches!(
            parse(&["fastlsp", "stop"]),
            Ok(Commands::Stop(StopArgs { json: false }))
        ));
        assert!(matches!(
            parse(&["fastlsp", "stop", "--json"]),
            Ok(Commands::Stop(StopArgs { json: true }))
        ));
        assert!(matches!(
            parse(&["fastlsp", "daemon", "--stop"]),
            Ok(Commands::Daemon(DaemonArgs { stop: true, .. }))
        ));
        assert!(parse(&["fastlsp", "update", "--force"]).is_err());
    }

    #[test]
    fn parses_install_cli_flags_including_dry_run_and_no_shortcut() {
        let dry = Cli::try_parse_from(["fastlsp", "install", "--dry-run"]).unwrap();
        match dry.command {
            Commands::Install(args) => {
                assert!(args.client.is_none());
                assert!(args.dry_run);
                assert!(!args.no_shortcut);
            }
            _ => panic!("expected Install subcommand"),
        }

        let no_sc = Cli::try_parse_from(["fastlsp", "install", "--no-shortcut"]).unwrap();
        match no_sc.command {
            Commands::Install(args) => {
                assert!(!args.dry_run);
                assert!(args.no_shortcut);
            }
            _ => panic!("expected Install subcommand"),
        }
    }
}
