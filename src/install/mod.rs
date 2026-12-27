pub mod adapters;
pub mod files;
pub mod rules;

use std::path::{Path, PathBuf};

use crate::error::{FastLspError, Result};
use crate::install::adapters::{apply_client_config, render_config_snippet, ConfigAction};
use crate::install::rules::{apply_rules_file, RulesAction};

pub use crate::install::files::backup_path;

/// Tier-1 verified MCP client targets supported by `fastlsp install`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientTarget {
    Codex,
    Claude,
    Antigravity,
}

impl ClientTarget {
    /// Returns all Tier-1 supported client targets in deterministic order.
    pub const ALL: &'static [ClientTarget] = &[
        ClientTarget::Codex,
        ClientTarget::Claude,
        ClientTarget::Antigravity,
    ];

    /// Canonical CLI identifier for this client.
    pub fn id(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Antigravity => "antigravity",
        }
    }

    /// Relative MCP configuration file path under the user's home directory.
    pub fn config_path(self, home: &Path) -> PathBuf {
        match self {
            Self::Codex => home.join(".codex").join("config.toml"),
            Self::Claude => home.join(".claude.json"),
            Self::Antigravity => home.join(".gemini").join("config").join("mcp_config.json"),
        }
    }

    /// Relative behavioral rules file path under the user's home directory.
    pub fn rules_path(self, home: &Path) -> PathBuf {
        match self {
            Self::Codex => home.join(".codex").join("AGENTS.md"),
            Self::Claude => home.join(".claude").join("CLAUDE.md"),
            Self::Antigravity => home.join(".gemini").join("GEMINI.md"),
        }
    }

    /// Returns true if this client's configuration file or directory exists under `home`.
    pub fn is_detected(self, home: &Path) -> bool {
        match self {
            Self::Codex => self.config_path(home).is_file() || home.join(".codex").is_dir(),
            Self::Claude => self.config_path(home).is_file() || home.join(".claude").is_dir(),
            Self::Antigravity => self.config_path(home).is_file() || home.join(".gemini").is_dir(),
        }
    }
}

/// Detects all supported MCP clients present under `home`.
pub fn detect_installed_clients(home: &Path) -> Vec<ClientTarget> {
    ClientTarget::ALL
        .iter()
        .copied()
        .filter(|client| client.is_detected(home))
        .collect()
}

/// Output format for `--print-config`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrintConfigFormat {
    Json,
    Toml,
}

/// Options controlling `fastlsp install` execution.
#[derive(Debug, Clone)]
pub struct InstallOptions {
    pub targets: Vec<ClientTarget>,
    pub dry_run: bool,
    pub uninstall: bool,
    pub with_rules: bool,
    pub no_shortcut: bool,
    pub home_dir: Option<PathBuf>,
}

/// Outcome for a single client target operation.
#[derive(Debug, Clone)]
pub struct ClientOperationReport {
    pub client: ClientTarget,
    pub config_path: PathBuf,
    pub config_backup: Option<PathBuf>,
    pub config_action: ConfigAction,
    pub config_diff: Option<String>,
    pub rules_path: Option<PathBuf>,
    pub rules_backup: Option<PathBuf>,
    pub rules_action: Option<RulesAction>,
    pub rules_diff: Option<String>,
}

/// Action taken (or planned on dry-run) for the Windows Start Menu shortcut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortcutAction {
    Created,
    Updated,
    Removed,
    Unchanged,
}

/// Report describing the Windows Start Menu shortcut operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortcutReport {
    pub path: PathBuf,
    pub target: PathBuf,
    pub action: ShortcutAction,
}

/// Complete outcome of `fastlsp install`, including client configs and optional shortcut.
#[derive(Debug, Clone)]
pub struct InstallRunReport {
    pub clients: Vec<ClientOperationReport>,
    pub shortcut: Option<ShortcutReport>,
}

/// Resolves the user home directory from `override_dir` or platform environment variables.
pub fn resolve_home_dir(override_dir: Option<&Path>) -> Result<PathBuf> {
    if let Some(dir) = override_dir {
        return Ok(dir.to_path_buf());
    }

    #[cfg(windows)]
    {
        if let Ok(profile) = std::env::var("USERPROFILE") {
            if !profile.is_empty() {
                return Ok(PathBuf::from(profile));
            }
        }
        if let (Ok(drive), Ok(path)) = (std::env::var("HOMEDRIVE"), std::env::var("HOMEPATH")) {
            if !drive.is_empty() && !path.is_empty() {
                return Ok(PathBuf::from(format!("{drive}{path}")));
            }
        }
    }

    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            return Ok(PathBuf::from(home));
        }
    }

    Err(FastLspError::Config(
        "unable to determine user home directory; pass --home <dir>".to_string(),
    ))
}

/// Computes the Windows Start Menu shortcut path (`fastlsp.lnk`).
///
/// Uses `%APPDATA%\Microsoft\Windows\Start Menu\Programs\fastlsp.lnk` when no
/// `--home` override is supplied; when `--home` is provided (e.g., isolated tests),
/// scopes the shortcut cleanly under `<home>\AppData\Roaming\...`.
pub fn windows_start_menu_shortcut_path(home_override: Option<&Path>) -> Option<PathBuf> {
    let appdata_base = if let Some(home) = home_override {
        home.join("AppData").join("Roaming")
    } else if let Ok(appdata) = std::env::var("APPDATA") {
        if !appdata.is_empty() {
            PathBuf::from(appdata)
        } else {
            resolve_home_dir(None).ok()?.join("AppData").join("Roaming")
        }
    } else {
        resolve_home_dir(None).ok()?.join("AppData").join("Roaming")
    };

    Some(
        appdata_base
            .join("Microsoft")
            .join("Windows")
            .join("Start Menu")
            .join("Programs")
            .join("fastlsp.lnk"),
    )
}

/// Renders a ready-to-paste MCP configuration snippet for `--print-config`.
pub fn print_config_snippet(format: PrintConfigFormat) -> String {
    render_config_snippet(format)
}

/// Executes install or uninstall across selected client targets and platform shortcuts.
pub fn run_install_full(opts: &InstallOptions) -> Result<InstallRunReport> {
    let home = resolve_home_dir(opts.home_dir.as_deref())?;
    let mut reports = Vec::with_capacity(opts.targets.len());

    for &client in &opts.targets {
        let config_path = client.config_path(&home);
        let cfg_res = apply_client_config(client, &config_path, opts.uninstall, opts.dry_run)?;

        let (rules_path, rules_action, rules_backup, rules_diff) =
            if opts.with_rules || opts.uninstall {
                let r_path = client.rules_path(&home);
                let should_touch = opts.with_rules || (opts.uninstall && r_path.is_file());
                if should_touch {
                    let rules_res = apply_rules_file(&r_path, opts.uninstall, opts.dry_run)?;
                    (
                        Some(r_path),
                        Some(rules_res.action),
                        rules_res.backup,
                        rules_res.diff,
                    )
                } else {
                    (None, None, None, None)
                }
            } else {
                (None, None, None, None)
            };

        reports.push(ClientOperationReport {
            client,
            config_path,
            config_backup: cfg_res.backup,
            config_action: cfg_res.action,
            config_diff: cfg_res.diff,
            rules_path,
            rules_backup,
            rules_action,
            rules_diff,
        });
    }

    let shortcut = apply_platform_shortcut(opts)?;

    Ok(InstallRunReport {
        clients: reports,
        shortcut,
    })
}

fn apply_platform_shortcut(opts: &InstallOptions) -> Result<Option<ShortcutReport>> {
    if opts.no_shortcut {
        return Ok(None);
    }

    #[cfg(windows)]
    {
        let Some(lnk_path) = windows_start_menu_shortcut_path(opts.home_dir.as_deref()) else {
            return Ok(None);
        };
        let target = std::env::current_exe()?;
        let existed = lnk_path.exists();

        if opts.uninstall {
            if !existed {
                return Ok(Some(ShortcutReport {
                    path: lnk_path,
                    target,
                    action: ShortcutAction::Unchanged,
                }));
            }
            if !opts.dry_run {
                std::fs::remove_file(&lnk_path)?;
            }
            return Ok(Some(ShortcutReport {
                path: lnk_path,
                target,
                action: ShortcutAction::Removed,
            }));
        }

        let action = if existed {
            ShortcutAction::Updated
        } else {
            ShortcutAction::Created
        };

        if !opts.dry_run {
            create_windows_shortcut(&lnk_path, &target)?;
        }

        Ok(Some(ShortcutReport {
            path: lnk_path,
            target,
            action,
        }))
    }

    #[cfg(not(windows))]
    {
        let _ = opts;
        Ok(None)
    }
}

#[cfg(windows)]
fn create_windows_shortcut(lnk_path: &Path, target: &Path) -> Result<()> {
    use std::process::{Command, Stdio};

    if let Some(parent) = lnk_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }

    let workdir = target
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));

    // Pass paths strictly via environment variables to avoid shell quoting issues.
    let ps_script = "\
$ws = New-Object -ComObject WScript.Shell; \
$sc = $ws.CreateShortcut($env:FASTLSP_LNK_PATH); \
$sc.TargetPath = $env:FASTLSP_LNK_TARGET; \
$sc.WorkingDirectory = $env:FASTLSP_LNK_WORKDIR; \
$sc.Description = 'fastlsp local dashboard'; \
$sc.IconLocation = \"$($env:FASTLSP_LNK_TARGET),0\"; \
$sc.Save()";

    let output = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            ps_script,
        ])
        .env("FASTLSP_LNK_PATH", lnk_path)
        .env("FASTLSP_LNK_TARGET", target)
        .env("FASTLSP_LNK_WORKDIR", &workdir)
        .stdin(Stdio::null())
        .output()?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(FastLspError::Config(format!(
            "failed to create Windows Start Menu shortcut '{}': {}",
            lnk_path.display(),
            stderr.trim()
        )));
    }

    Ok(())
}

/// Renders a readable unified diff between `original` and `updated` for previewing
/// file modifications during `fastlsp install --dry-run`.
pub fn render_unified_diff(path: &Path, existed: bool, original: &str, updated: &str) -> String {
    let old_label = if existed {
        path.display().to_string()
    } else {
        "/dev/null".to_string()
    };
    let new_label = path.display().to_string();

    let old_lines: Vec<&str> = if existed {
        original.lines().collect()
    } else {
        Vec::new()
    };
    let new_lines: Vec<&str> = updated.lines().collect();

    let mut out = Vec::new();
    out.push(format!("--- {old_label}"));
    out.push(format!("+++ {new_label}"));

    if !existed {
        out.push(format!("@@ -0,0 +1,{} @@", new_lines.len()));
        for line in &new_lines {
            out.push(format!("+{line}"));
        }
        return out.join("\n");
    }

    let ops = diff_lines(&old_lines, &new_lines);
    let context = 2usize;

    // Identify indices of changed ops so we emit compact hunks with context.
    let changed_indices: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter_map(|(i, op)| match op {
            DiffOp::Equal(_) => None,
            DiffOp::Delete(_) | DiffOp::Insert(_) => Some(i),
        })
        .collect();

    if changed_indices.is_empty() {
        return out.join("\n");
    }

    let mut hunks: Vec<(usize, usize)> = Vec::new();
    for idx in changed_indices {
        let start = idx.saturating_sub(context);
        let end = (idx + context + 1).min(ops.len());
        if let Some(last) = hunks.last_mut() {
            if start <= last.1 {
                last.1 = last.1.max(end);
                continue;
            }
        }
        hunks.push((start, end));
    }

    for (start, end) in hunks {
        let mut old_line_no = 1usize;
        let mut new_line_no = 1usize;
        for op in &ops[..start] {
            match op {
                DiffOp::Equal(_) => {
                    old_line_no += 1;
                    new_line_no += 1;
                }
                DiffOp::Delete(_) => old_line_no += 1,
                DiffOp::Insert(_) => new_line_no += 1,
            }
        }

        let mut old_count = 0usize;
        let mut new_count = 0usize;
        for op in &ops[start..end] {
            match op {
                DiffOp::Equal(_) => {
                    old_count += 1;
                    new_count += 1;
                }
                DiffOp::Delete(_) => old_count += 1,
                DiffOp::Insert(_) => new_count += 1,
            }
        }

        out.push(format!(
            "@@ -{old_line_no},{old_count} +{new_line_no},{new_count} @@"
        ));
        for op in &ops[start..end] {
            match op {
                DiffOp::Equal(line) => out.push(format!(" {line}")),
                DiffOp::Delete(line) => out.push(format!("-{line}")),
                DiffOp::Insert(line) => out.push(format!("+{line}")),
            }
        }
    }

    out.join("\n")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffOp<'a> {
    Equal(&'a str),
    Delete(&'a str),
    Insert(&'a str),
}

fn diff_lines<'a>(old: &[&'a str], new: &[&'a str]) -> Vec<DiffOp<'a>> {
    let m = old.len();
    let n = new.len();

    // Guard quadratic table memory on huge files by falling back to simple block diff.
    if m.saturating_mul(n) > 250_000 {
        let mut ops = Vec::with_capacity(m + n);
        for &l in old {
            ops.push(DiffOp::Delete(l));
        }
        for &l in new {
            ops.push(DiffOp::Insert(l));
        }
        return ops;
    }

    let mut dp = vec![vec![0usize; n + 1]; m + 1];
    for i in (0..m).rev() {
        for j in (0..n).rev() {
            dp[i][j] = if old[i] == new[j] {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }

    let mut ops = Vec::with_capacity(m + n);
    let mut i = 0;
    let mut j = 0;
    while i < m && j < n {
        if old[i] == new[j] {
            ops.push(DiffOp::Equal(old[i]));
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            ops.push(DiffOp::Delete(old[i]));
            i += 1;
        } else {
            ops.push(DiffOp::Insert(new[j]));
            j += 1;
        }
    }
    while i < m {
        ops.push(DiffOp::Delete(old[i]));
        i += 1;
    }
    while j < n {
        ops.push(DiffOp::Insert(new[j]));
        j += 1;
    }
    ops
}

/// Formats human-readable summary and dry-run diff previews for `fastlsp install`.
pub fn format_install_run_report(run: &InstallRunReport, dry_run: bool) -> String {
    let prefix = if dry_run { "[dry-run] " } else { "" };
    let mut lines = Vec::new();

    if run.clients.is_empty() {
        lines.push(format!(
            "{prefix}No supported MCP client configurations detected. Pass --client <codex|claude|antigravity|all> or --print-config <json|toml>."
        ));
    }

    for r in &run.clients {
        let bak_note = match &r.config_backup {
            Some(b) => format!(" (backup: {})", b.display()),
            None => String::new(),
        };
        lines.push(format!(
            "{prefix}[{}] config {:?}: {}{bak_note}",
            r.client.id(),
            r.config_action,
            r.config_path.display()
        ));
        if dry_run {
            if let Some(diff) = &r.config_diff {
                for diff_line in diff.lines() {
                    lines.push(format!("    {diff_line}"));
                }
            }
        }

        if let (Some(rp), Some(ra)) = (&r.rules_path, r.rules_action) {
            let r_bak = match &r.rules_backup {
                Some(b) => format!(" (backup: {})", b.display()),
                None => String::new(),
            };
            lines.push(format!(
                "{prefix}[{}] rules  {:?}: {}{r_bak}",
                r.client.id(),
                ra,
                rp.display()
            ));
            if dry_run {
                if let Some(diff) = &r.rules_diff {
                    for diff_line in diff.lines() {
                        lines.push(format!("    {diff_line}"));
                    }
                }
            }
        }
    }

    if let Some(sc) = &run.shortcut {
        lines.push(format!(
            "{prefix}[shortcut] {:?}: {} -> {}",
            sc.action,
            sc.path.display(),
            sc.target.display()
        ));
    }

    if dry_run {
        lines.push("Dry run complete: no files or shortcuts were modified.".to_string());
    }

    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::fs;

    #[test]
    fn dry_run_prints_unified_diff_and_never_modifies_files_or_shortcuts() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();

        let claude_cfg = home.join(".claude.json");
        let original = r#"{
  "theme": "dark",
  "mcpServers": {
    "existing": {
      "command": "existing-mcp",
      "args": ["--stdio"]
    }
  }
}
"#;
        fs::write(&claude_cfg, original).unwrap();

        let detected = detect_installed_clients(home);
        assert_eq!(detected, vec![ClientTarget::Claude]);

        let opts = InstallOptions {
            targets: detected,
            dry_run: true,
            uninstall: false,
            with_rules: false,
            no_shortcut: false,
            home_dir: Some(home.to_path_buf()),
        };

        let report = run_install_full(&opts).unwrap();
        assert_eq!(report.clients.len(), 1);
        assert_eq!(report.clients[0].config_action, ConfigAction::Updated);
        assert_eq!(
            report.clients[0].config_backup,
            Some(backup_path(&claude_cfg))
        );
        let diff = report.clients[0].config_diff.as_deref().unwrap();
        assert!(diff.contains("+++ "));
        assert!(diff.contains("+\"fastlsp\"") || diff.contains("+    \"fastlsp\""));

        let rendered = format_install_run_report(&report, true);
        assert!(rendered.contains("[dry-run]"));
        assert!(rendered.contains("Dry run complete: no files or shortcuts were modified."));

        // Assert zero filesystem side effects: original file untouched, no backup, no shortcut.
        assert_eq!(fs::read_to_string(&claude_cfg).unwrap(), original);
        assert!(!backup_path(&claude_cfg).exists());
        if let Some(sc_path) = windows_start_menu_shortcut_path(Some(home)) {
            assert!(!sc_path.exists());
        }
        #[cfg(windows)]
        {
            let sc = report.shortcut.as_ref().unwrap();
            assert_eq!(sc.action, ShortcutAction::Created);
            assert!(rendered.contains("[dry-run] [shortcut] Created:"));
        }
    }

    #[test]
    fn install_creates_fastlsp_bak_and_preserves_existing_mcp_servers() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();

        let claude_cfg = home.join(".claude.json");
        let original_json = r#"{
  "theme": "dark",
  "telemetry": false,
  "mcpServers": {
    "filesystem": {
      "command": "npx",
      "args": ["-y", "mcp-fs"]
    }
  }
}
"#;
        fs::write(&claude_cfg, original_json).unwrap();

        let codex_dir = home.join(".codex");
        fs::create_dir_all(&codex_dir).unwrap();
        let codex_cfg = codex_dir.join("config.toml");
        let original_toml = "\
# Keep this comment
model = \"default\"

[mcp_servers.other]
command = \"other-server\"
args = [\"--serve\"]
";
        fs::write(&codex_cfg, original_toml).unwrap();

        let opts = InstallOptions {
            targets: vec![ClientTarget::Claude, ClientTarget::Codex],
            dry_run: false,
            uninstall: false,
            with_rules: false,
            no_shortcut: true,
            home_dir: Some(home.to_path_buf()),
        };

        let report = run_install_full(&opts).unwrap();
        assert!(report.shortcut.is_none());

        // Reversible backups must match exact original contents byte-for-byte.
        assert_eq!(
            fs::read_to_string(backup_path(&claude_cfg)).unwrap(),
            original_json
        );
        assert_eq!(
            fs::read_to_string(backup_path(&codex_cfg)).unwrap(),
            original_toml
        );

        // JSON preserves existing keys & pre-existing MCP server alongside fastlsp.
        let updated_json: Value =
            serde_json::from_str(&fs::read_to_string(&claude_cfg).unwrap()).unwrap();
        assert_eq!(updated_json["theme"], "dark");
        assert_eq!(updated_json["telemetry"], false);
        assert_eq!(updated_json["mcpServers"]["filesystem"]["command"], "npx");
        assert_eq!(updated_json["mcpServers"]["fastlsp"]["command"], "fastlsp");

        // TOML preserves comments and pre-existing MCP server alongside fastlsp.
        let updated_toml = fs::read_to_string(&codex_cfg).unwrap();
        assert!(updated_toml.contains("# Keep this comment"));
        assert!(updated_toml.contains("[mcp_servers.other]"));
        assert!(updated_toml.contains("command = \"other-server\""));
        assert!(updated_toml.contains("[mcp_servers.fastlsp]"));
        assert!(updated_toml.contains("command = \"fastlsp\""));
    }

    #[cfg(windows)]
    #[test]
    fn windows_install_creates_and_removes_start_menu_shortcut() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let lnk = windows_start_menu_shortcut_path(Some(home)).unwrap();
        assert!(!lnk.exists());

        let install_opts = InstallOptions {
            targets: Vec::new(),
            dry_run: false,
            uninstall: false,
            with_rules: false,
            no_shortcut: false,
            home_dir: Some(home.to_path_buf()),
        };
        let report = run_install_full(&install_opts).unwrap();
        let sc = report.shortcut.unwrap();
        assert_eq!(sc.path, lnk);
        assert_eq!(sc.action, ShortcutAction::Created);
        assert!(lnk.is_file(), "expected Start Menu shortcut to be created");

        let uninstall_opts = InstallOptions {
            uninstall: true,
            ..install_opts
        };
        let uninst_report = run_install_full(&uninstall_opts).unwrap();
        assert_eq!(
            uninst_report.shortcut.unwrap().action,
            ShortcutAction::Removed
        );
        assert!(!lnk.exists(), "expected Start Menu shortcut to be removed");
    }
}
