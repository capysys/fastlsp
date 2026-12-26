use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use serde::Serialize;
use serde_json::Value;

use crate::daemon::client::query_daemon_status_if_running;
use crate::daemon::registry::{
    default_global_config_path, find_executable_in_dir, load_global_config, parse_repo_config,
    resolve_in_path, resolve_server, SearchPath,
};
use crate::daemon::root::Language;
use crate::error::Result;
use crate::ipc::measure_rss_bytes;
use crate::mcp::stdio::mcp_tools_schema_stats;
use crate::tools::check::execute_check;
use crate::tools::ToolBackend;

const WARM_ITERATIONS: usize = 3;

/// Detected project metadata used by `fastlsp bench`.
#[derive(Debug, Clone, Serialize)]
pub struct DetectedRepo {
    pub root: PathBuf,
    pub language: Language,
    pub manifest: String,
    pub target_file: Option<PathBuf>,
}

/// Complete, honest benchmark report produced by `fastlsp bench`.
#[derive(Debug, Clone, Serialize)]
pub struct BenchReport {
    pub binary_version: &'static str,
    pub platform: &'static str,
    pub arch: &'static str,
    pub repo_root: String,
    pub language: Option<String>,
    pub manifest: Option<String>,
    pub target_file: Option<String>,
    pub cold_cli_command: Option<String>,
    pub cold_cli_available: bool,
    pub cold_cli_ms: Option<f64>,
    pub lsp_preset: Option<String>,
    pub lsp_available: bool,
    pub warm_runs: usize,
    pub warm_fastlsp_ms: Option<f64>,
    pub speedup: Option<f64>,
    pub daemon_pid: Option<u32>,
    pub daemon_rss_bytes: Option<u64>,
    pub lsp_rss_bytes: Option<u64>,
    pub mcp_tool_count: usize,
    pub mcp_schema_chars: usize,
    pub mcp_schema_tokens_est: usize,
}

/// Runs the local reproducible benchmark against `cwd` (or current directory).
pub async fn run_local_bench(cwd: &Path) -> Result<BenchReport> {
    let schema = mcp_tools_schema_stats();
    let detected = detect_repo(cwd);

    let (repo_root, language, manifest, target_file) = match &detected {
        Some(d) => (
            d.root.display().to_string(),
            Some(d.language.display_name().to_string()),
            Some(d.manifest.clone()),
            d.target_file.as_ref().map(|p| p.display().to_string()),
        ),
        None => (cwd.display().to_string(), None, None, None),
    };

    let mut cold_cli_command = None;
    let mut cold_cli_available = false;
    let mut cold_cli_ms = None;
    let mut lsp_preset = None;
    let mut lsp_available = false;
    let mut warm_fastlsp_ms = None;

    if let Some(repo) = &detected {
        // 1. Measure CLI compiler / type-checker if installed.
        if let Some((display_cmd, exe, args)) = detect_cold_checker(repo.language, &repo.root) {
            cold_cli_available = true;
            let mut checker = Command::new(exe);
            checker
                .args(args)
                .current_dir(&repo.root)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            cold_cli_ms = measure_checker(
                &mut checker,
                &repo.root,
                &display_cmd,
                &crate::stats::default_stats_path(),
            )?;
            cold_cli_command = Some(display_cmd);
        } else {
            cold_cli_command = Some(default_cold_checker_label(repo.language).to_string());
        }

        // 2. Measure warm `fastlsp check` if LSP is installed and a target source file exists.
        let global_cfg = load_global_config(&default_global_config_path()).unwrap_or_default();
        let repo_cfg = load_repo_config_best_effort(&repo.root, &global_cfg);
        if let Ok(resolved) = resolve_server(
            repo.language,
            &repo.root,
            &global_cfg,
            repo_cfg.as_ref(),
            &SearchPath::from_env(None),
        ) {
            lsp_preset = Some(resolved.preset_id);
            lsp_available = true;

            if let Some(file) = &repo.target_file {
                let backend = ToolBackend::cli();
                // Prime daemon & LSP so subsequent measurements reflect warm latency.
                if is_checked(&backend, file).await {
                    let mut samples = Vec::with_capacity(WARM_ITERATIONS);
                    for _ in 0..WARM_ITERATIONS {
                        let t0 = Instant::now();
                        if is_checked(&backend, file).await {
                            samples.push(t0.elapsed().as_secs_f64() * 1000.0);
                        }
                    }
                    warm_fastlsp_ms = median_f64(&mut samples);
                }
            }
        }
    }

    let speedup = match (cold_cli_ms, warm_fastlsp_ms) {
        (Some(cold), Some(warm)) if warm > 0.0 => Some(cold / warm),
        _ => None,
    };

    // 3. Query daemon & child LSP RSS from running daemon status (if active).
    let (daemon_pid, daemon_rss_bytes, lsp_rss_bytes) = match query_daemon_status_if_running().await
    {
        Some(st) => {
            let d_pid = st.get("pid").and_then(Value::as_u64).map(|p| p as u32);
            let reported = st.get("rss_bytes").and_then(Value::as_u64);
            let d_rss = match (reported, d_pid) {
                (None, Some(pid)) => measure_rss_bytes(pid).await,
                _ => reported,
            };
            let child_rss_sum: u64 = st
                .get("active_workspaces")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|w| w.get("rss_bytes").and_then(Value::as_u64))
                        .sum()
                })
                .unwrap_or(0);
            let child_rss = if child_rss_sum > 0 {
                Some(child_rss_sum)
            } else {
                None
            };
            (d_pid, d_rss, child_rss)
        }
        None => (None, None, None),
    };

    Ok(BenchReport {
        binary_version: crate::BINARY_VERSION,
        platform: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        repo_root,
        language,
        manifest,
        target_file,
        cold_cli_command,
        cold_cli_available,
        cold_cli_ms,
        lsp_preset,
        lsp_available,
        warm_runs: WARM_ITERATIONS,
        warm_fastlsp_ms,
        speedup,
        daemon_pid,
        daemon_rss_bytes,
        lsp_rss_bytes,
        mcp_tool_count: schema.tool_count,
        mcp_schema_chars: schema.chars,
        mcp_schema_tokens_est: schema.estimated_tokens,
    })
}

/// Formats `BenchReport` as a crisp, honest terminal table.
pub fn format_bench_table(report: &BenchReport) -> String {
    let lang_display = report
        .language
        .as_deref()
        .unwrap_or("N/A (no supported manifest)");
    let manifest_display = report.manifest.as_deref().unwrap_or("N/A");
    let target_display = report.target_file.as_deref().unwrap_or("N/A");

    let cold_label = report
        .cold_cli_command
        .as_deref()
        .map(|c| format!("CLI check ({c})"))
        .unwrap_or_else(|| "CLI check".to_string());
    let cold_val = match (report.cold_cli_available, report.cold_cli_ms) {
        (true, Some(ms)) => format!("{ms:.1} ms"),
        (true, None) => "N/A (failed)".to_string(),
        (false, _) => "N/A (not installed)".to_string(),
    };

    let warm_label = match &report.lsp_preset {
        Some(preset) => format!(
            "Warm fastlsp check ({preset}, median of {})",
            report.warm_runs
        ),
        None => "Warm fastlsp check".to_string(),
    };
    let warm_val = match (report.lsp_available, report.warm_fastlsp_ms) {
        (true, Some(ms)) => format!("{ms:.1} ms"),
        (true, None) => "N/A (no target file)".to_string(),
        (false, _) => "N/A (not installed)".to_string(),
    };

    let speedup_val = match report.speedup {
        Some(ratio) => format!("{ratio:.1}x faster"),
        None => "N/A".to_string(),
    };

    let daemon_rss_val = match (report.daemon_pid, report.daemon_rss_bytes) {
        (Some(pid), Some(bytes)) => format!("{:.2} MB (pid {pid})", bytes_to_mb(bytes)),
        (Some(pid), None) => format!("N/A (pid {pid})"),
        (None, _) => "N/A (daemon stopped)".to_string(),
    };

    let lsp_rss_val = match report.lsp_rss_bytes {
        Some(bytes) => format!("{:.2} MB", bytes_to_mb(bytes)),
        None => "N/A".to_string(),
    };

    let mcp_val = format!(
        "{} tools / {} chars (~{} tokens)",
        report.mcp_tool_count, report.mcp_schema_chars, report.mcp_schema_tokens_est
    );

    let rows: Vec<(String, String)> = vec![
        ("Repository".to_string(), report.repo_root.clone()),
        (
            "Language / Manifest".to_string(),
            format!("{lang_display} ({manifest_display})"),
        ),
        ("Target File".to_string(), target_display.to_string()),
        (cold_label, cold_val),
        (warm_label, warm_val),
        ("Speedup".to_string(), speedup_val),
        ("Daemon RSS".to_string(), daemon_rss_val),
        ("LSP Child RSS".to_string(), lsp_rss_val),
        ("MCP Schema Footprint".to_string(), mcp_val),
    ];

    let label_width = rows
        .iter()
        .map(|(k, _)| k.len())
        .max()
        .unwrap_or(20)
        .max(20);
    let val_width = rows
        .iter()
        .map(|(_, v)| v.len())
        .max()
        .unwrap_or(20)
        .max(20);

    let sep = format!(
        "+-{}-+-{}-+",
        "-".repeat(label_width),
        "-".repeat(val_width)
    );

    let mut lines = Vec::new();
    lines.push(format!(
        "fastlsp bench v{} ({}/{})",
        report.binary_version, report.platform, report.arch
    ));
    lines.push(sep.clone());
    lines.push(format!(
        "| {:<label_width$} | {:<val_width$} |",
        "Metric", "Value"
    ));
    lines.push(sep.clone());
    for (k, v) in rows {
        lines.push(format!("| {k:<label_width$} | {v:<val_width$} |"));
    }
    lines.push(sep);
    lines.join("\n")
}

/// Detects the primary language manifest and representative source file for `cwd`.
pub fn detect_repo(cwd: &Path) -> Option<DetectedRepo> {
    const MANIFESTS: &[(&str, Language)] = &[
        ("Cargo.toml", Language::Rust),
        ("tsconfig.json", Language::TypeScript),
        ("jsconfig.json", Language::JavaScript),
        ("pyproject.toml", Language::Python),
        ("pyrightconfig.json", Language::Python),
        ("go.mod", Language::Go),
        ("package.json", Language::TypeScript),
    ];

    for ancestor in cwd.ancestors() {
        for (manifest, lang) in MANIFESTS {
            if ancestor.join(manifest).is_file() {
                let target_file = find_file_for_language(ancestor, *lang);
                return Some(DetectedRepo {
                    root: ancestor.to_path_buf(),
                    language: *lang,
                    manifest: (*manifest).to_string(),
                    target_file,
                });
            }
        }
    }
    None
}

fn find_file_for_language(root: &Path, lang: Language) -> Option<PathBuf> {
    let candidates: &[&str] = match lang {
        Language::Rust => &["src/lib.rs", "src/main.rs"],
        Language::TypeScript => &["src/index.ts", "src/main.ts", "index.ts"],
        Language::JavaScript => &["src/index.js", "index.js"],
        Language::Python => &["src/main.py", "main.py", "app.py"],
        Language::Go => &["main.go", "cmd/main.go"],
    };

    for rel in candidates {
        let p = root.join(rel);
        if p.is_file() {
            return Some(p);
        }
    }

    scan_for_language_file(root, lang, 0, 4)
}

fn scan_for_language_file(
    dir: &Path,
    lang: Language,
    depth: usize,
    max_depth: usize,
) -> Option<PathBuf> {
    if depth > max_depth {
        return None;
    }
    let entries = fs::read_dir(dir).ok()?;
    let mut files = Vec::new();
    let mut dirs = Vec::new();

    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            if Language::from_path(&path).is_ok_and(|l| l.config_key() == lang.config_key()) {
                files.push(path);
            }
        } else if path.is_dir() {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !matches!(
                name,
                ".git" | "target" | "node_modules" | ".venv" | "venv" | "dist" | "build"
            ) {
                dirs.push(path);
            }
        }
    }

    files.sort();
    if let Some(f) = files.into_iter().next() {
        return Some(f);
    }

    dirs.sort();
    for sub in dirs {
        if let Some(f) = scan_for_language_file(&sub, lang, depth + 1, max_depth) {
            return Some(f);
        }
    }
    None
}

fn default_cold_checker_label(lang: Language) -> &'static str {
    match lang {
        Language::Rust => "cargo check",
        Language::TypeScript | Language::JavaScript => "tsc --noEmit",
        Language::Python => "pyright",
        Language::Go => "go vet ./...",
    }
}

fn detect_cold_checker(
    lang: Language,
    workspace_root: &Path,
) -> Option<(String, PathBuf, Vec<&'static str>)> {
    match lang {
        Language::Rust => resolve_in_path("cargo").map(|exe| {
            (
                "cargo check --quiet".to_string(),
                exe,
                vec!["check", "--quiet"],
            )
        }),
        Language::TypeScript | Language::JavaScript => {
            let nm_bin = workspace_root.join("node_modules").join(".bin");
            let exe = find_executable_in_dir(&nm_bin, "tsc").or_else(|| resolve_in_path("tsc"))?;
            Some(("tsc --noEmit".to_string(), exe, vec!["--noEmit"]))
        }
        Language::Python => {
            let venv_dir = if cfg!(windows) {
                workspace_root.join(".venv").join("Scripts")
            } else {
                workspace_root.join(".venv").join("bin")
            };
            for bin in ["basedpyright", "pyright"] {
                if let Some(exe) =
                    find_executable_in_dir(&venv_dir, bin).or_else(|| resolve_in_path(bin))
                {
                    return Some((bin.to_string(), exe, Vec::new()));
                }
            }
            None
        }
        Language::Go => {
            resolve_in_path("go").map(|exe| ("go vet ./...".to_string(), exe, vec!["vet", "./..."]))
        }
    }
}

fn load_repo_config_best_effort(
    root: &Path,
    global: &crate::daemon::registry::GlobalConfig,
) -> Option<crate::daemon::registry::RepoConfig> {
    let path = root.join("fastlsp.toml");
    let raw = fs::read_to_string(path).ok()?;
    parse_repo_config(&raw, global).ok()
}

fn measure_checker(
    checker: &mut Command,
    root: &Path,
    label: &str,
    path: &Path,
) -> Result<Option<f64>> {
    // Each sample starts a fresh CLI process. Keep the workspace's compiler cache intact.
    // Checkers often exit non-zero on real diagnostics; any spawned and completed run is valid.
    let mut samples = [0.0; 3];
    for ms in &mut samples {
        let start = Instant::now();
        if checker.status().is_err() {
            return Ok(None);
        }
        *ms = start.elapsed().as_secs_f64() * 1000.0;
    }
    let median = median_f64(&mut samples);
    if let Some(ms) = median {
        crate::stats::record_baseline(path, root, label.into(), ms.round() as u64)?;
    }
    Ok(median)
}

#[test]
fn bench_persists_cli_median() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger");
    let mut cmd = Command::new("cargo");
    cmd.arg("--version").stdout(Stdio::null());
    let ms = measure_checker(&mut cmd, dir.path(), "cargo --version", &path)
        .unwrap()
        .unwrap();
    let mut ledger = crate::stats::load_ledger_from(&path).unwrap();
    let (root, b) = ledger.workspace_baselines.first_key_value().unwrap();
    assert_eq!(b.baseline_ms, ms.round() as u64);
    assert_eq!(b.command, "cargo --version");
    let mut call = crate::stats::build_call_record("check", None, std::time::Duration::ZERO, 1);
    call.workspace = root.clone();
    ledger.record(call.clone());
    call.duration_ms = u64::MAX;
    ledger.record(call);
    assert_eq!(ledger.recent_calls[1].saved_ms, Some(0));
    assert_eq!(ledger.total_saved_ms, ms.round() as u64);
}

#[test]
fn bench_records_baseline_on_nonzero_exit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger");
    let mut cmd = Command::new("cargo");
    cmd.arg("--nonexistent-fastlsp-flag")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let status = cmd.status().unwrap();
    assert!(!status.success(), "expected non-zero exit status");

    let ms = measure_checker(&mut cmd, dir.path(), "cargo check --quiet", &path)
        .unwrap()
        .expect("non-zero exit should still return measured elapsed ms");
    assert!(ms >= 0.0);

    let ledger = crate::stats::load_ledger_from(&path).unwrap();
    assert!(ledger.has_measured_baseline);
    let (_, baseline) = ledger
        .workspace_baselines
        .first_key_value()
        .expect("non-zero exit should record workspace baseline");
    assert_eq!(baseline.baseline_ms, ms.round() as u64);
    assert_eq!(baseline.command, "cargo check --quiet");
}

#[test]
fn bench_skips_baseline_on_spawn_failure() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger");
    let mut cmd = Command::new("fastlsp-definitely-nonexistent-checker-binary-9f8e7d6c");
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let ms = measure_checker(&mut cmd, dir.path(), "missing-checker", &path).unwrap();
    assert!(ms.is_none(), "spawn failure must return None");
    assert!(!path.exists(), "spawn failure must not write stats file");

    let ledger = crate::stats::load_ledger_from(&path).unwrap();
    assert!(!ledger.has_measured_baseline);
    assert!(ledger.workspace_baselines.is_empty());
}

fn median_f64(values: &mut [f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(|a, b| a.total_cmp(b));
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        Some(values[mid])
    } else {
        Some((values[mid - 1] + values[mid]) / 2.0)
    }
}

fn bytes_to_mb(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

/// Only a complete result took the time that is to be measured.
async fn is_checked(backend: &ToolBackend, file: &Path) -> bool {
    execute_check(backend, Some(file))
        .await
        .is_ok_and(|summary| summary.is_complete())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bench_table_renders_missing_tools_honestly() {
        let report = BenchReport {
            binary_version: crate::BINARY_VERSION,
            platform: "linux",
            arch: "x86_64",
            repo_root: "/tmp/demo".to_string(),
            language: Some("python".to_string()),
            manifest: Some("pyproject.toml".to_string()),
            target_file: Some("/tmp/demo/main.py".to_string()),
            cold_cli_command: Some("pyright".to_string()),
            cold_cli_available: false,
            cold_cli_ms: None,
            lsp_preset: None,
            lsp_available: false,
            warm_runs: 3,
            warm_fastlsp_ms: None,
            speedup: None,
            daemon_pid: None,
            daemon_rss_bytes: None,
            lsp_rss_bytes: None,
            mcp_tool_count: 4,
            mcp_schema_chars: 1050,
            mcp_schema_tokens_est: 263,
        };

        let table = format_bench_table(&report);
        assert!(table.contains("CLI check (pyright)"));
        assert!(!table.contains("Cold CLI"));
        assert!(table.contains("N/A (not installed)"));
        assert!(table.contains("4 tools / 1050 chars (~263 tokens)"));
    }

    #[test]
    fn median_computes_odd_and_even() {
        assert_eq!(median_f64(&mut [30.0, 10.0, 20.0]), Some(20.0));
        assert_eq!(median_f64(&mut [40.0, 10.0, 20.0, 30.0]), Some(25.0));
        assert_eq!(median_f64(&mut []), None);
    }
}
