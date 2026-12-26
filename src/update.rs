//! Self-update from GitHub Releases and the passive once-a-day update notice.
//!
//! Network and archive work is delegated to the system `curl` and `tar`, so the
//! binary carries no TLS or decompression code. Everything downloaded is checked
//! against `SHA256SUMS.txt` before the installed binary is touched.

use std::cmp::Ordering;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{env, fs};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::process::Command;
use tokio::time::{sleep, timeout};

use crate::daemon::client::{query_daemon_status_if_running, stop_daemon_if_running};
use crate::daemon::logger::default_log_dir;
use crate::error::{FastLspError, Result};

/// Set to `1` or `true` to disable the passive update check in `doctor` and `ui`.
pub const NO_UPDATE_CHECK_ENV: &str = "FASTLSP_NO_UPDATE_CHECK";

const LATEST_RELEASE_URL: &str = "https://api.github.com/repos/capysys/fastlsp/releases/latest";
const DOWNLOAD_BASE_URL: &str = "https://github.com/capysys/fastlsp/releases/download";
const CHECKSUMS_FILE: &str = "SHA256SUMS.txt";
const BREW_UPGRADE_COMMAND: &str = "brew upgrade capysys/tap/fastlsp";
const BINARY_NAME: &str = if cfg!(windows) {
    "fastlsp.exe"
} else {
    "fastlsp"
};

const CHECK_TIMEOUT: Duration = Duration::from_secs(10);
const PASSIVE_CHECK_TIMEOUT: Duration = Duration::from_secs(2);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
const EXTRACT_TIMEOUT: Duration = Duration::from_secs(60);
const CHECK_INTERVAL_SECS: u64 = 86_400;

fn update_error(message: impl Into<String>) -> FastLspError {
    FastLspError::Update(message.into())
}

/// Runs `fastlsp update` or, with `check_only`, `fastlsp update --check`.
pub async fn run_update(check_only: bool) -> Result<()> {
    if !check_only && is_homebrew_install() {
        println!("fastlsp was installed with Homebrew. Update it with: {BREW_UPGRADE_COMMAND}");
        return Ok(());
    }

    let current = crate::BINARY_VERSION;
    let tag = fetch_latest_tag(CHECK_TIMEOUT).await?;
    let latest = strip_v(&tag);
    if !is_newer(latest, current) {
        println!("fastlsp v{current} is up to date");
        return Ok(());
    }
    if check_only {
        println!("Update available: v{current} -> v{latest} (run 'fastlsp update')");
        return Ok(());
    }

    // Dropping the install future on Ctrl+C still runs its cleanup guards. The
    // swap itself has no await point, so it can never be interrupted halfway.
    tokio::select! {
        res = install_release(&tag) => res?,
        Ok(()) = tokio::signal::ctrl_c() => return Err(update_error("update cancelled")),
    }

    println!("Updated fastlsp v{current} -> v{latest}");
    println!("Restart any connected MCP clients to load the new version.");
    Ok(())
}

async fn install_release(tag: &str) -> Result<()> {
    let target = release_target(env::consts::OS, env::consts::ARCH).ok_or_else(|| {
        update_error(format!(
            "no prebuilt release for {}/{}; build from source instead",
            env::consts::OS,
            env::consts::ARCH
        ))
    })?;
    let exe = installed_exe()?;
    let archive = archive_name(tag, target);

    let work = TempWorkspace::create()?;
    let archive_path = work.path().join(&archive);
    let sums_path = work.path().join(CHECKSUMS_FILE);

    println!("Downloading fastlsp v{} ({target})...", strip_v(tag));
    download(tag, CHECKSUMS_FILE, &sums_path).await?;
    download(tag, &archive, &archive_path).await?;

    let sums = String::from_utf8_lossy(&fs::read(&sums_path)?).into_owned();
    let digest = verify_checksum(&fs::read(&archive_path)?, &sums, &archive)?;
    println!("Verified SHA-256 checksum ({digest}).");

    let extract_dir = work.path().join("extract");
    fs::create_dir(&extract_dir)?;
    extract_archive(&archive_path, &extract_dir).await?;
    let new_binary = find_binary(&extract_dir, BINARY_NAME)
        .ok_or_else(|| update_error(format!("{archive} does not contain {BINARY_NAME}")))?;

    // Staging first surfaces a read-only install directory before the daemon stops.
    let staged = StagedBinary::beside(&exe, &new_binary)?;
    stop_daemon_and_wait().await;
    staged.install(&exe)
}

/// Stops a running daemon and waits briefly for it to release its IPC endpoint.
async fn stop_daemon_and_wait() {
    if !matches!(stop_daemon_if_running().await, Ok(true)) {
        return;
    }
    for _ in 0..40 {
        if query_daemon_status_if_running().await.is_none() {
            return;
        }
        sleep(Duration::from_millis(50)).await;
    }
}

// --- Versions ---------------------------------------------------------------

/// Semantic version precedence; build metadata is ignored.
#[derive(Debug, PartialEq, Eq)]
struct Version {
    core: [u64; 3],
    pre: Vec<PreId>,
}

/// Variant order matters: numeric identifiers rank below alphanumeric ones.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum PreId {
    Numeric(u64),
    Text(String),
}

impl Version {
    /// Parses `[v]MAJOR.MINOR.PATCH[-PRERELEASE][+BUILD]`, rejecting anything else.
    fn parse(raw: &str) -> Option<Self> {
        let is_id =
            |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');

        let raw = strip_v(raw.trim());
        let (version, build) = match raw.split_once('+') {
            Some((version, build)) => (version, Some(build)),
            None => (raw, None),
        };
        if build.is_some_and(|b| !b.split('.').all(is_id)) {
            return None;
        }
        let (core, pre) = match version.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (version, None),
        };

        let numbers = core
            .split('.')
            .map(parse_digits)
            .collect::<Option<Vec<_>>>();
        let core = <[u64; 3]>::try_from(numbers?).ok()?;
        let pre = match pre {
            None => Vec::new(),
            Some(pre) if pre.split('.').all(is_id) => pre
                .split('.')
                .map(|id| parse_digits(id).map_or_else(|| PreId::Text(id.into()), PreId::Numeric))
                .collect(),
            Some(_) => return None,
        };
        Some(Self { core, pre })
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        self.core.cmp(&other.core).then_with(|| {
            // A release outranks its own prereleases.
            match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                _ => self.pre.cmp(&other.pre),
            }
        })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn parse_digits(s: &str) -> Option<u64> {
    if s.bytes().all(|b| b.is_ascii_digit()) {
        s.parse().ok()
    } else {
        None
    }
}

fn strip_v(tag: &str) -> &str {
    tag.strip_prefix('v').unwrap_or(tag)
}

/// Returns whether `candidate` is a strictly newer version than `current`.
/// Unparseable versions are never newer.
pub fn is_newer(candidate: &str, current: &str) -> bool {
    match (Version::parse(candidate), Version::parse(current)) {
        (Some(candidate), Some(current)) => candidate > current,
        _ => false,
    }
}

// --- Release lookup and download --------------------------------------------

fn release_target(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("windows", "x86_64") => Some("x86_64-pc-windows-msvc"),
        ("windows", "aarch64") => Some("aarch64-pc-windows-msvc"),
        ("macos", "x86_64") => Some("x86_64-apple-darwin"),
        ("macos", "aarch64") => Some("aarch64-apple-darwin"),
        ("linux", "x86_64") => Some("x86_64-unknown-linux-musl"),
        ("linux", "aarch64") => Some("aarch64-unknown-linux-musl"),
        _ => None,
    }
}

fn archive_name(tag: &str, target: &str) -> String {
    let ext = if target.contains("windows") {
        "zip"
    } else {
        "tar.gz"
    };
    format!("fastlsp-{tag}-{target}.{ext}")
}

fn latest_release_request(limit: Duration) -> Command {
    let mut cmd = curl_command(limit);
    cmd.args(["-H", "Accept: application/vnd.github+json"])
        .arg(LATEST_RELEASE_URL);
    cmd
}

async fn fetch_latest_tag(limit: Duration) -> Result<String> {
    let cmd = latest_release_request(limit);
    let body = run_tool(cmd, "curl", limit).await.map_err(|err| {
        update_error(format!(
            "could not check GitHub for the latest release ({err}); check your connection and try again"
        ))
    })?;
    parse_latest_tag(&body)
}

/// Extracts `tag_name`, accepting only a valid version because the tag becomes
/// part of a URL and a file name.
fn parse_latest_tag(body: &[u8]) -> Result<String> {
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|release| release.get("tag_name")?.as_str().map(str::to_string))
        .filter(|tag| tag.trim() == tag && Version::parse(tag).is_some())
        .ok_or_else(|| update_error("GitHub returned an unexpected latest-release response"))
}

fn download_request(tag: &str, asset: &str, dest: &Path) -> Command {
    let mut cmd = curl_command(DOWNLOAD_TIMEOUT);
    cmd.arg("-o")
        .arg(dest)
        .arg(format!("{DOWNLOAD_BASE_URL}/{tag}/{asset}"));
    cmd
}

async fn download(tag: &str, asset: &str, dest: &Path) -> Result<()> {
    run_tool(download_request(tag, asset, dest), "curl", DOWNLOAD_TIMEOUT)
        .await
        .map_err(|err| update_error(format!("could not download {asset} ({err})")))?;
    Ok(())
}

fn curl_command(limit: Duration) -> Command {
    let mut cmd = Command::new(system_tool("curl"));
    cmd.args(["-fsSL", "--proto", "=https", "--proto-redir", "=https"])
        .args(["--connect-timeout", &limit.as_secs().min(10).to_string()])
        .args(["--max-time", &limit.as_secs().to_string()])
        .args(["-A", concat!("fastlsp/", env!("CARGO_PKG_VERSION"))]);
    cmd
}

/// On Windows prefers the copy in `System32`: a `tar` found earlier on `PATH`
/// (Git, MSYS2) cannot read `.zip` archives or drive-letter paths.
fn system_tool(name: &str) -> PathBuf {
    if !cfg!(windows) {
        return PathBuf::from(name);
    }
    let file = format!("{name}.exe");
    env::var_os("SystemRoot")
        .map(|root| PathBuf::from(root).join("System32").join(&file))
        .filter(|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from(file))
}

/// Runs a helper program without a console window, killing it if `limit` passes
/// or the caller is cancelled. Returns its stdout.
async fn run_tool(
    mut cmd: Command,
    name: &str,
    limit: Duration,
) -> std::result::Result<Vec<u8>, String> {
    cmd.stdin(Stdio::null()).kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);

    let output = match timeout(limit + Duration::from_millis(500), cmd.output()).await {
        Err(_) => return Err(format!("{name} timed out")),
        Ok(Err(err)) if err.kind() == io::ErrorKind::NotFound => {
            return Err(format!("'{name}' is not installed"));
        }
        Ok(Err(err)) => return Err(format!("{name}: {err}")),
        Ok(Ok(output)) => output,
    };
    if output.status.success() {
        return Ok(output.stdout);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    Err(match stderr.trim() {
        "" => format!("{name} failed: {}", output.status),
        message => message.to_string(),
    })
}

// --- Verification and extraction --------------------------------------------

/// Finds the digest for exactly `asset` in `sha256sum` output.
fn expected_checksum(sums: &str, asset: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let (digest, name) = (fields.next()?, fields.next()?);
        let valid = digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit());
        (valid && name.strip_prefix('*').unwrap_or(name) == asset)
            .then(|| digest.to_ascii_lowercase())
    })
}

/// Verifies `data` against its entry in `sums` and returns the digest.
fn verify_checksum(data: &[u8], sums: &str, asset: &str) -> Result<String> {
    let expected = expected_checksum(sums, asset)
        .ok_or_else(|| update_error(format!("{CHECKSUMS_FILE} has no checksum for {asset}")))?;
    let actual = format!("{:x}", Sha256::digest(data));
    if actual != expected {
        return Err(update_error(format!(
            "SHA-256 mismatch for {asset}: expected {expected}, got {actual}; nothing was changed"
        )));
    }
    Ok(actual)
}

async fn extract_archive(archive: &Path, dest: &Path) -> Result<()> {
    let mut cmd = Command::new(system_tool("tar"));
    cmd.arg(if cfg!(windows) { "-xf" } else { "-xzf" })
        .arg(archive)
        .arg("-C")
        .arg(dest);
    let mut result = run_tool(cmd, "tar", EXTRACT_TIMEOUT).await;

    if cfg!(windows) && result.is_err() {
        // Paths travel through the environment so they need no quoting. A module
        // path inherited from PowerShell 7 would break the built-in cmdlet.
        let mut cmd = Command::new("powershell.exe");
        cmd.args(["-NoProfile", "-NonInteractive", "-Command"])
            .arg(
                "$ErrorActionPreference = 'Stop'; Expand-Archive -Force \
                 -LiteralPath $env:FASTLSP_UPDATE_ARCHIVE -DestinationPath $env:FASTLSP_UPDATE_DEST",
            )
            .env_remove("PSModulePath")
            .env("FASTLSP_UPDATE_ARCHIVE", archive)
            .env("FASTLSP_UPDATE_DEST", dest);
        result = run_tool(cmd, "powershell", EXTRACT_TIMEOUT).await;
    }
    result
        .map(|_| ())
        .map_err(|err| update_error(format!("could not extract the release archive ({err})")))
}

/// Finds a regular file called `name` in `dir` or its subdirectories, ignoring symlinks.
fn find_binary(dir: &Path, name: &str) -> Option<PathBuf> {
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir).ok()?.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file() && entry.file_name() == name {
                return Some(entry.path());
            }
        }
    }
    None
}

/// Private temporary directory, removed with its contents on drop.
struct TempWorkspace(PathBuf);

impl TempWorkspace {
    fn create() -> Result<Self> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let path = env::temp_dir().join(format!("fastlsp-update-{}-{nanos}", std::process::id()));

        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        // Non-recursive on purpose: fails if the path already exists.
        builder.create(&path)?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        // A helper killed moments ago can hold its files open briefly on Windows.
        for _ in 0..10 {
            if fs::remove_dir_all(&self.0).is_ok() || !self.0.exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

// --- Installed binary -------------------------------------------------------

/// Path of the running binary with symlinks resolved, so an update replaces the
/// file itself and leaves links to it intact.
fn installed_exe() -> io::Result<PathBuf> {
    let exe = env::current_exe()?;
    Ok(fs::canonicalize(&exe).unwrap_or(exe))
}

fn is_homebrew_install() -> bool {
    cfg!(unix)
        && (env::current_exe().is_ok_and(|exe| is_homebrew_path(&exe))
            || installed_exe().is_ok_and(|exe| is_homebrew_path(&exe)))
}

fn is_homebrew_path(path: &Path) -> bool {
    path.starts_with("/opt/homebrew")
        || path.components().any(|part| {
            matches!(
                part.as_os_str().to_str(),
                Some("Cellar" | "linuxbrew" | ".linuxbrew")
            )
        })
}

/// New binary copied next to the installed one, so the final rename stays on one
/// filesystem. The copy is removed on drop unless it was installed.
struct StagedBinary(PathBuf);

impl StagedBinary {
    fn beside(exe: &Path, new_binary: &Path) -> Result<Self> {
        let staged = Self(exe.with_file_name(format!(".fastlsp-update-{}", std::process::id())));
        let copied = fs::copy(new_binary, &staged.0).map(|_| ());
        #[cfg(unix)]
        let copied = copied.and_then(|()| {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&staged.0, fs::Permissions::from_mode(0o755))
        });
        copied.map_err(|err| {
            update_error(format!(
                "cannot write to the install directory of {} ({err}); \
                 run again as a user who can modify it",
                exe.display()
            ))
        })?;
        Ok(staged)
    }

    fn install(self, exe: &Path) -> Result<()> {
        if cfg!(windows) {
            swap_running_exe(exe, &self.0)
        } else {
            fs::rename(&self.0, exe)
                .map_err(|err| update_error(format!("could not replace {} ({err})", exe.display())))
        }
    }
}

impl Drop for StagedBinary {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Windows cannot overwrite a running executable but can rename it, so the old
/// binary moves to `<exe>.old` and is deleted by the next fastlsp start.
fn swap_running_exe(exe: &Path, staged: &Path) -> Result<()> {
    let old = old_binary_path(exe);
    match fs::remove_file(&old) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => {
            return Err(update_error(format!(
                "{} is still in use ({err}); close running fastlsp sessions and try again",
                old.display()
            )));
        }
        _ => {}
    }

    rename_with_retry(exe, &old)
        .map_err(|err| update_error(format!("could not replace {} ({err})", exe.display())))?;
    let Err(err) = rename_with_retry(staged, exe) else {
        return Ok(());
    };
    Err(update_error(match rename_with_retry(&old, exe) {
        Ok(()) => format!(
            "could not replace {} ({err}); the previous version was restored",
            exe.display()
        ),
        Err(rollback) => format!(
            "could not replace {} ({err}) or restore it ({rollback}); rename {} back manually",
            exe.display(),
            old.display()
        ),
    }))
}

/// Antivirus scanners can hold a freshly written executable open for a moment.
fn rename_with_retry(from: &Path, to: &Path) -> io::Result<()> {
    let mut attempts = 0;
    loop {
        match fs::rename(from, to) {
            Err(err) if err.kind() != io::ErrorKind::NotFound && attempts < 10 => {
                attempts += 1;
                std::thread::sleep(Duration::from_millis(100));
            }
            result => return result,
        }
    }
}

fn old_binary_path(exe: &Path) -> PathBuf {
    let mut path = exe.as_os_str().to_os_string();
    path.push(".old");
    PathBuf::from(path)
}

/// Best-effort removal of the `<exe>.old` file a previous update left behind.
pub fn remove_old_binary() {
    if let Ok(exe) = installed_exe() {
        remove_old_binary_of(&exe);
    }
}

fn remove_old_binary_of(exe: &Path) {
    let _ = fs::remove_file(old_binary_path(exe));
}

// --- Passive update notice --------------------------------------------------

/// Result of the last passive check. `latest_version` has no `v` prefix and is
/// empty until a check has succeeded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct UpdateCache {
    last_checked_unix: u64,
    latest_version: Option<String>,
}

impl UpdateCache {
    fn load(path: &Path) -> Option<Self> {
        serde_json::from_slice(&fs::read(path).ok()?).ok()
    }

    /// Best effort: a torn or lost write only costs one extra check.
    fn store(&self, path: &Path) {
        if let (Some(dir), Ok(json)) = (path.parent(), serde_json::to_vec(self)) {
            let _ = fs::create_dir_all(dir);
            let _ = fs::write(path, json);
        }
    }

    /// A timestamp in the future (clock moved back) counts as expired.
    fn is_fresh(&self, now_unix: u64) -> bool {
        now_unix
            .checked_sub(self.last_checked_unix)
            .is_some_and(|age| age < CHECK_INTERVAL_SECS)
    }
}

/// Returns the latest known release version (no `v` prefix), contacting GitHub at
/// most once every 24 hours. Never fails: offline, it reports what is cached.
pub async fn passive_latest_version() -> Option<String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    latest_version_with(
        &default_log_dir().with_file_name("update-check.json"),
        now,
        is_opted_out(env::var(NO_UPDATE_CHECK_ENV).ok().as_deref()),
        || fetch_latest_tag(PASSIVE_CHECK_TIMEOUT),
    )
    .await
}

fn is_opted_out(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.trim() == "1" || v.trim().eq_ignore_ascii_case("true"))
}

async fn latest_version_with<F, Fut>(
    cache_path: &Path,
    now_unix: u64,
    opted_out: bool,
    fetch: F,
) -> Option<String>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<String>>,
{
    if opted_out {
        return None;
    }
    let cached = UpdateCache::load(cache_path);
    if let Some(cache) = cached.as_ref().filter(|c| c.is_fresh(now_unix)) {
        return cache.latest_version.clone();
    }

    // Failed attempts are recorded too, so an offline machine waits at most once a day.
    let latest_version = match fetch().await {
        Ok(tag) => Some(strip_v(&tag).to_string()),
        Err(_) => cached.and_then(|c| c.latest_version),
    };
    UpdateCache {
        last_checked_unix: now_unix,
        latest_version: latest_version.clone(),
    }
    .store(cache_path);
    latest_version
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use tempfile::TempDir;

    const ARCHIVE: &str = "fastlsp-v1.2.3-x86_64-unknown-linux-musl.tar.gz";
    const NOW: u64 = 1_800_000_000;

    #[test]
    fn parses_versions_with_and_without_prefix() {
        assert_eq!(Version::parse("v1.2.3").unwrap().core, [1, 2, 3]);
        assert_eq!(Version::parse("1.2.3"), Version::parse("v1.2.3"));
        assert_eq!(Version::parse("1.2.3+build.5"), Version::parse("1.2.3"));
        assert_eq!(
            Version::parse("1.0.0-rc.1").unwrap().pre,
            [PreId::Text("rc".into()), PreId::Numeric(1)]
        );
        for bad in [
            "",
            "v",
            "1",
            "1.2",
            "1.2.3.4",
            "1..3",
            "+1.2.3",
            "1.+2.3",
            "vv1.2.3",
            "1.2.x",
            "1.2.3-",
            "1.2.3-a..b",
            "1.2.3+",
            "1.2.3-../../x",
            "1.2.3+a/b",
        ] {
            assert_eq!(Version::parse(bad), None, "expected rejection: {bad:?}");
        }
    }

    #[test]
    fn compares_versions_by_semver_precedence() {
        let ascending = [
            "0.4.9",
            "0.5.0-alpha",
            "0.5.0-alpha.1",
            "0.5.0-alpha.beta",
            "0.5.0-beta.2",
            "0.5.0-beta.11",
            "0.5.0-rc.1",
            "0.5.0",
            "0.5.1",
            "0.10.0",
            "1.0.0",
        ];
        for pair in ascending.windows(2) {
            assert!(is_newer(pair[1], pair[0]), "{} > {}", pair[1], pair[0]);
            assert!(!is_newer(pair[0], pair[1]), "{} < {}", pair[0], pair[1]);
        }
        assert!(is_newer("v0.5.1", "0.5.0"));
        assert!(!is_newer("v0.5.0", "0.5.0"));
        assert!(!is_newer("not-a-version", "0.5.0"));
    }

    #[test]
    fn reads_only_valid_tags_from_release_json() {
        assert_eq!(
            parse_latest_tag(br#"{"tag_name":"v1.2.3","name":"x"}"#).unwrap(),
            "v1.2.3"
        );
        for bad in [
            &b"not json"[..],
            br#"{"message":"Not Found"}"#,
            br#"{"tag_name":7}"#,
            br#"{"tag_name":"nightly"}"#,
            br#"{"tag_name":"v1.2.3/../../evil"}"#,
            br#"{"tag_name":" v1.2.3"}"#,
        ] {
            assert!(parse_latest_tag(bad).is_err());
        }
    }

    /// Compares the whole command line, so that nothing can be added to a request unnoticed.
    #[test]
    fn requests_go_to_the_repository_and_carry_only_the_version() {
        let args = |cmd: Command| -> Vec<String> {
            let args = cmd.as_std().get_args();
            args.map(|arg| arg.to_str().unwrap().to_string()).collect()
        };
        let agent = format!("fastlsp/{}", crate::BINARY_VERSION);
        let common = |max_time| {
            let secure = ["-fsSL", "--proto", "=https", "--proto-redir", "=https"];
            let limits = ["--connect-timeout", "10", "--max-time", max_time];
            [&secure[..], &limits, &["-A", &agent]].concat().join(" ")
        };
        assert_eq!(
            args(latest_release_request(CHECK_TIMEOUT)).join(" "),
            format!(
                "{} -H Accept: application/vnd.github+json \
                 https://api.github.com/repos/capysys/fastlsp/releases/latest",
                common("10")
            )
        );
        assert_eq!(
            args(download_request(
                "v1.2.3",
                CHECKSUMS_FILE,
                Path::new("sums")
            ))
            .join(" "),
            format!(
                "{} -o sums \
                 https://github.com/capysys/fastlsp/releases/download/v1.2.3/SHA256SUMS.txt",
                common("300")
            )
        );
    }

    #[test]
    fn maps_every_release_target_to_its_archive() {
        for (os, arch, expected) in [
            (
                "windows",
                "x86_64",
                "fastlsp-v1.2.3-x86_64-pc-windows-msvc.zip",
            ),
            (
                "windows",
                "aarch64",
                "fastlsp-v1.2.3-aarch64-pc-windows-msvc.zip",
            ),
            (
                "macos",
                "x86_64",
                "fastlsp-v1.2.3-x86_64-apple-darwin.tar.gz",
            ),
            (
                "macos",
                "aarch64",
                "fastlsp-v1.2.3-aarch64-apple-darwin.tar.gz",
            ),
            ("linux", "x86_64", ARCHIVE),
            (
                "linux",
                "aarch64",
                "fastlsp-v1.2.3-aarch64-unknown-linux-musl.tar.gz",
            ),
        ] {
            let target = release_target(os, arch).unwrap();
            assert_eq!(archive_name("v1.2.3", target), expected);
        }
        assert_eq!(release_target("freebsd", "x86_64"), None);
        assert_eq!(release_target("linux", "riscv64"), None);
    }

    #[test]
    fn verifies_archives_against_checksum_file() {
        let good = format!("{:x}", Sha256::digest(b"payload"));
        let other = "0".repeat(64);
        let sums = format!("{other}  {ARCHIVE}.sig\n{good}  {ARCHIVE}\n{other}  other.zip\n");
        assert_eq!(verify_checksum(b"payload", &sums, ARCHIVE).unwrap(), good);

        // Binary-mode marker and uppercase digests are valid `sha256sum` output.
        let marked = format!("{} *{ARCHIVE}\r\n", good.to_uppercase());
        assert_eq!(verify_checksum(b"payload", &marked, ARCHIVE).unwrap(), good);

        let mismatch = verify_checksum(b"tampered", &sums, ARCHIVE).unwrap_err();
        assert!(mismatch.to_string().contains("SHA-256 mismatch"));

        for sums in [
            String::new(),
            format!("{other}  other.zip\n"),
            format!("abc123  {ARCHIVE}\n"),
            format!("{}  {ARCHIVE}\n", "z".repeat(64)),
        ] {
            let missing = verify_checksum(b"payload", &sums, ARCHIVE).unwrap_err();
            assert!(missing.to_string().contains("no checksum"));
        }
    }

    #[test]
    fn detects_homebrew_paths() {
        for path in [
            "/opt/homebrew/bin/fastlsp",
            "/opt/homebrew/Cellar/fastlsp/0.5.0/bin/fastlsp",
            "/usr/local/Cellar/fastlsp/0.5.0/bin/fastlsp",
            "/home/linuxbrew/.linuxbrew/bin/fastlsp",
            "/home/me/.linuxbrew/Cellar/fastlsp/0.5.0/bin/fastlsp",
        ] {
            assert!(is_homebrew_path(Path::new(path)), "homebrew: {path}");
        }
        for path in [
            "/usr/local/bin/fastlsp",
            "/usr/bin/fastlsp",
            "/home/me/.local/bin/fastlsp",
            "/home/me/.cargo/bin/fastlsp",
            "/opt/homebrew-tools/fastlsp",
            "/home/me/Cellars/fastlsp",
        ] {
            assert!(!is_homebrew_path(Path::new(path)), "standard: {path}");
        }
    }

    #[test]
    fn finds_binary_at_root_or_nested() {
        let tmp = TempDir::new().unwrap();
        assert_eq!(find_binary(tmp.path(), BINARY_NAME), None);

        let nested = tmp.path().join("fastlsp-v1.2.3-target");
        fs::create_dir(&nested).unwrap();
        fs::write(nested.join("README.md"), "docs").unwrap();
        fs::write(nested.join(BINARY_NAME), "bin").unwrap();
        assert_eq!(
            find_binary(tmp.path(), BINARY_NAME),
            Some(nested.join(BINARY_NAME))
        );
        assert_eq!(
            find_binary(&nested, BINARY_NAME),
            Some(nested.join(BINARY_NAME))
        );
    }

    #[tokio::test]
    async fn extracts_the_platform_archive_format() {
        let tmp = TempDir::new().unwrap();
        let stage = tmp.path().join("stage");
        let out = tmp.path().join("out dir");
        fs::create_dir(&stage).unwrap();
        fs::create_dir(&out).unwrap();
        fs::write(stage.join(BINARY_NAME), "new binary").unwrap();

        let archive = tmp.path().join(if cfg!(windows) {
            "release.zip"
        } else {
            "release.tar.gz"
        });
        let mut pack = Command::new(system_tool("tar"));
        pack.arg(if cfg!(windows) { "-acf" } else { "-czf" })
            .arg(&archive)
            .arg("-C")
            .arg(tmp.path())
            .arg("stage");
        run_tool(pack, "tar", EXTRACT_TIMEOUT).await.unwrap();

        extract_archive(&archive, &out).await.unwrap();
        let found = find_binary(&out, BINARY_NAME).unwrap();
        assert_eq!(fs::read_to_string(found).unwrap(), "new binary");

        fs::write(&archive, "not an archive").unwrap();
        assert!(extract_archive(&archive, &out).await.is_err());
    }

    #[test]
    fn temp_workspace_is_removed_on_drop() {
        let work = TempWorkspace::create().unwrap();
        let path = work.path().to_path_buf();
        fs::create_dir(path.join("extract")).unwrap();
        fs::write(path.join("extract").join("partial"), "data").unwrap();
        drop(work);
        assert!(!path.exists());
    }

    fn file_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn staged_binary_replaces_the_installed_one() {
        let tmp = TempDir::new().unwrap();
        let bin = tmp.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let exe = bin.join(BINARY_NAME);
        let new = tmp.path().join("new");
        fs::write(&exe, "old").unwrap();
        fs::write(&new, "new").unwrap();

        // Dropped without installing: nothing changes and nothing is left over.
        drop(StagedBinary::beside(&exe, &new).unwrap());
        assert_eq!(file_names(&bin), [BINARY_NAME]);
        assert_eq!(fs::read_to_string(&exe).unwrap(), "old");

        StagedBinary::beside(&exe, &new)
            .unwrap()
            .install(&exe)
            .unwrap();
        assert_eq!(fs::read_to_string(&exe).unwrap(), "new");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&exe).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755);
        }
        remove_old_binary_of(&exe);
        assert_eq!(file_names(&bin), [BINARY_NAME]);
    }

    #[test]
    fn swap_replaces_a_stale_backup_and_rolls_back_on_failure() {
        let tmp = TempDir::new().unwrap();
        let exe = tmp.path().join("fastlsp.exe");
        let old = tmp.path().join("fastlsp.exe.old");
        let staged = tmp.path().join("staged");
        fs::write(&exe, "v1").unwrap();
        fs::write(&old, "v0").unwrap();
        fs::write(&staged, "v2").unwrap();

        swap_running_exe(&exe, &staged).unwrap();
        assert_eq!(fs::read_to_string(&exe).unwrap(), "v2");
        assert_eq!(fs::read_to_string(&old).unwrap(), "v1");

        // `staged` is gone now, so the second move fails and v2 must come back.
        let err = swap_running_exe(&exe, &staged).unwrap_err();
        assert!(err.to_string().contains("previous version was restored"));
        assert_eq!(fs::read_to_string(&exe).unwrap(), "v2");
        assert!(!old.exists());
    }

    #[test]
    fn removes_only_the_old_binary() {
        let tmp = TempDir::new().unwrap();
        let exe = tmp.path().join("fastlsp.exe");
        fs::write(&exe, "current").unwrap();
        fs::write(tmp.path().join("fastlsp.exe.old"), "stale").unwrap();

        remove_old_binary_of(&exe);
        assert_eq!(file_names(tmp.path()), ["fastlsp.exe"]);
        // Nothing to remove is not an error.
        remove_old_binary_of(&exe);
        assert_eq!(fs::read_to_string(&exe).unwrap(), "current");
    }

    /// Runs the passive check with a stub release lookup; returns the result and
    /// whether the lookup ran.
    async fn passive(
        path: &Path,
        now: u64,
        opted_out: bool,
        tag: Option<&str>,
    ) -> (Option<String>, bool) {
        let fetched = Cell::new(false);
        let latest = latest_version_with(path, now, opted_out, || {
            fetched.set(true);
            let result = tag.map(str::to_string).ok_or(update_error("offline"));
            async move { result }
        })
        .await;
        (latest, fetched.get())
    }

    #[tokio::test]
    async fn passive_check_refreshes_once_per_day() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("cache").join("update-check.json");
        let v = |s: &str| Some(s.to_string());

        // Missing file: fetch and store.
        assert_eq!(
            passive(&path, NOW, false, Some("v1.0.0")).await,
            (v("1.0.0"), true)
        );
        let raw: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(raw["last_checked_unix"], NOW);
        assert_eq!(raw["latest_version"], "1.0.0");

        // Fresh until exactly 24 hours have passed.
        let last_fresh = NOW + CHECK_INTERVAL_SECS - 1;
        assert_eq!(
            passive(&path, last_fresh, false, Some("v2.0.0")).await,
            (v("1.0.0"), false)
        );
        let expired = NOW + CHECK_INTERVAL_SECS;
        assert_eq!(
            passive(&path, expired, false, Some("v2.0.0")).await,
            (v("2.0.0"), true)
        );

        // The clock moved backwards.
        assert_eq!(
            passive(&path, NOW, false, Some("v3.0.0")).await,
            (v("3.0.0"), true)
        );

        // Corrupt file.
        fs::write(&path, "{ not json").unwrap();
        assert_eq!(
            passive(&path, NOW, false, Some("v4.0.0")).await,
            (v("4.0.0"), true)
        );
    }

    #[tokio::test]
    async fn passive_check_records_failures_and_keeps_the_known_version() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("update-check.json");
        assert_eq!(passive(&path, NOW, false, None).await, (None, true));
        assert_eq!(passive(&path, NOW + 60, false, None).await, (None, false));

        let day2 = NOW + CHECK_INTERVAL_SECS;
        let day3 = day2 + CHECK_INTERVAL_SECS;
        passive(&path, day2, false, Some("v1.0.0")).await;
        assert_eq!(
            passive(&path, day3, false, None).await,
            (Some("1.0.0".into()), true)
        );
    }

    #[tokio::test]
    async fn opting_out_skips_network_cache_and_notice() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("update-check.json");
        assert_eq!(
            passive(&path, NOW, true, Some("v9.0.0")).await,
            (None, false)
        );
        assert!(!path.exists());

        // Also hides a version that is already cached.
        passive(&path, NOW, false, Some("v9.0.0")).await;
        assert_eq!(passive(&path, NOW, true, None).await, (None, false));

        for value in ["1", "true", "TRUE", " 1 "] {
            assert!(is_opted_out(Some(value)), "{value:?}");
        }
        for value in ["", "0", "false", "no"] {
            assert!(!is_opted_out(Some(value)), "{value:?}");
        }
        assert!(!is_opted_out(None));
    }
}
