use std::io::Write;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, Mutex as AsyncMutex};
use tokio::time::timeout;

use crate::daemon::client::query_daemon_status_if_running;
use crate::daemon::registry::{
    default_global_config_path, detect_installed_servers, load_global_config, resolve_in_path,
    ServerDetection,
};
use crate::error::Result;
use crate::ipc::{ipc_endpoint_display, measure_rss_bytes};
use crate::stats::{load_default_ledger, reset_default_ledger, StatsLedger};
use crate::update::{is_newer, passive_latest_version};

/// Default loopback TCP port for `fastlsp ui`.
pub const DEFAULT_UI_PORT: u16 = 4747;

const DASHBOARD_HTML_TEMPLATE: &str = include_str!("dashboard.html");
const MAX_HTTP_REQUEST_BYTES: usize = 16 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(5);
const SERVER_DETECT_CACHE_TTL: Duration = Duration::from_secs(15);
/// How often a long-running dashboard rereads the update cache, which itself
/// contacts GitHub at most once a day.
const UPDATE_POLL_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Renders the embedded dashboard HTML with the compiled binary version injected.
pub fn render_dashboard_html() -> String {
    DASHBOARD_HTML_TEMPLATE.replace("__FASTLSP_VERSION__", crate::BINARY_VERSION)
}

/// Resolved command used to launch the local dashboard UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserLaunchCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub app_window: bool,
}

/// Active workspace snapshot enriched with human-friendly megabyte RSS for the UI.
#[derive(Debug, Clone, Serialize)]
pub struct UiWorkspaceStatus {
    pub manifest_root: String,
    pub language: String,
    pub preset: String,
    pub readiness: String,
    pub pid: Option<u32>,
    pub rss_bytes: Option<u64>,
    pub rss_mb: Option<f64>,
}

/// Live daemon and installed LSP status payload returned by `GET /api/status`.
#[derive(Debug, Clone, Serialize)]
pub struct UiStatusResponse {
    pub binary_version: &'static str,
    pub protocol_version: u32,
    pub running: bool,
    pub pid: Option<u32>,
    pub uptime_secs: Option<u64>,
    pub daemon_rss_bytes: Option<u64>,
    pub daemon_rss_mb: Option<f64>,
    pub ipc_endpoint: String,
    pub active_workspaces: Vec<UiWorkspaceStatus>,
    pub detected_servers: Vec<ServerDetection>,
    pub update_available: bool,
    /// Latest known release without the `v` prefix, once a check has succeeded.
    pub latest_version: Option<String>,
}

type LatestVersion = Arc<RwLock<Option<String>>>;

struct UiContext {
    cwd: PathBuf,
    port: u16,
    latest_version: LatestVersion,
    servers_cache: AsyncMutex<Option<(Instant, Vec<ServerDetection>)>>,
}

impl UiContext {
    fn new(cwd: PathBuf, port: u16, latest_version: LatestVersion) -> Self {
        Self {
            cwd,
            port,
            latest_version,
            servers_cache: AsyncMutex::new(None),
        }
    }

    async fn detected_servers(&self) -> Vec<ServerDetection> {
        {
            let guard = self.servers_cache.lock().await;
            if let Some((ts, cached)) = guard.as_ref() {
                if ts.elapsed() < SERVER_DETECT_CACHE_TTL {
                    return cached.clone();
                }
            }
        }

        let cwd = self.cwd.clone();
        let fresh = tokio::task::spawn_blocking(move || {
            let global = load_global_config(&default_global_config_path()).unwrap_or_default();
            detect_installed_servers(Some(&cwd), &global)
        })
        .await
        .unwrap_or_default();

        let mut guard = self.servers_cache.lock().await;
        *guard = Some((Instant::now(), fresh.clone()));
        fresh
    }
}

/// Bound local HTTP/1.1 dashboard server strictly restricted to `127.0.0.1`.
pub struct UiServer {
    listener: TcpListener,
    local_addr: SocketAddr,
    cwd: PathBuf,
    latest_version: LatestVersion,
}

impl UiServer {
    /// Binds strictly to `127.0.0.1:<port>` (never `0.0.0.0`).
    /// Passing `port = 0` lets the OS assign an ephemeral loopback port.
    pub async fn bind(port: u16) -> Result<Self> {
        let bind_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let listener = TcpListener::bind(bind_addr).await?;
        let local_addr = listener.local_addr()?;
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Ok(Self {
            listener,
            local_addr,
            cwd,
            latest_version: LatestVersion::default(),
        })
    }

    /// Returns the actual bound loopback socket address.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Returns the canonical `http://127.0.0.1:<port>` URL.
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.local_addr.port())
    }

    /// Serves incoming HTTP/1.1 requests until `shutdown` transitions to `true`.
    pub async fn serve_until(self, mut shutdown: watch::Receiver<bool>) -> Result<()> {
        let ctx = Arc::new(UiContext::new(
            self.cwd,
            self.local_addr.port(),
            self.latest_version,
        ));

        loop {
            tokio::select! {
                accepted = self.listener.accept() => {
                    match accepted {
                        Ok((stream, _peer)) => {
                            let conn_ctx = Arc::clone(&ctx);
                            tokio::spawn(async move {
                                let _ = handle_http_connection(stream, conn_ctx).await;
                            });
                        }
                        Err(_) => {
                            tokio::time::sleep(Duration::from_millis(25)).await;
                        }
                    }
                }
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
            }
        }
        Ok(())
    }
}

/// Runs `fastlsp ui [--port <port>] [--no-open] [--browser]` until interrupted (`Ctrl+C`).
pub async fn run_ui_server(port: u16, no_open: bool, force_browser: bool) -> Result<()> {
    let server = UiServer::bind(port).await?;
    let url = server.url();
    println!("fastlsp ui listening on {url}");
    let _ = std::io::stdout().flush();

    if !no_open {
        open_dashboard_best_effort(&url, force_browser);
    }

    let latest_version = Arc::clone(&server.latest_version);
    tokio::spawn(async move {
        loop {
            let latest = passive_latest_version().await;
            *latest_version.write().unwrap_or_else(|e| e.into_inner()) = latest;
            tokio::time::sleep(UPDATE_POLL_INTERVAL).await;
        }
    });

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            let _ = shutdown_tx.send(true);
        }
    });

    server.serve_until(shutdown_rx).await
}

/// Resolves the preferred browser launch command for `url`.
///
/// Unless `force_browser` is true, prefers native frameless app-window mode
/// (`--app=<url>`) using Edge, Chrome, or Chromium, falling back cleanly to
/// the OS default browser when none is available.
pub fn resolve_browser_launch(url: &str, force_browser: bool) -> BrowserLaunchCommand {
    if !force_browser {
        if let Some(cmd) = detect_app_window_browser(url) {
            return cmd;
        }
    }
    default_browser_launch(url)
}

/// Builds the OS default browser launch command for opening `url` in a normal tab.
pub fn default_browser_launch(url: &str) -> BrowserLaunchCommand {
    #[cfg(windows)]
    {
        BrowserLaunchCommand {
            program: PathBuf::from("cmd"),
            args: vec![
                "/C".to_string(),
                "start".to_string(),
                String::new(),
                url.to_string(),
            ],
            app_window: false,
        }
    }

    #[cfg(target_os = "macos")]
    {
        BrowserLaunchCommand {
            program: PathBuf::from("open"),
            args: vec![url.to_string()],
            app_window: false,
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        BrowserLaunchCommand {
            program: PathBuf::from("xdg-open"),
            args: vec![url.to_string()],
            app_window: false,
        }
    }
}

/// Pure candidate resolver for app-window capable Chromium-family browsers.
///
/// Inspects explicit executable paths first (in preference order), then falls
/// back to probing `path_binaries` via `path_lookup`.
pub fn resolve_app_window_browser_from<F, P>(
    url: &str,
    candidate_paths: &[PathBuf],
    path_binaries: &[&str],
    is_file: F,
    path_lookup: P,
) -> Option<BrowserLaunchCommand>
where
    F: Fn(&std::path::Path) -> bool,
    P: Fn(&str) -> Option<PathBuf>,
{
    for candidate in candidate_paths {
        if is_file(candidate) {
            return Some(BrowserLaunchCommand {
                program: candidate.clone(),
                args: vec![format!("--app={url}")],
                app_window: true,
            });
        }
    }

    for binary in path_binaries {
        if let Some(found) = path_lookup(binary) {
            return Some(BrowserLaunchCommand {
                program: found,
                args: vec![format!("--app={url}")],
                app_window: true,
            });
        }
    }

    None
}

fn detect_app_window_browser(url: &str) -> Option<BrowserLaunchCommand> {
    let (paths, binaries) = platform_app_window_candidates();
    resolve_app_window_browser_from(url, &paths, binaries, |p| p.is_file(), resolve_in_path)
}

fn platform_app_window_candidates() -> (Vec<PathBuf>, &'static [&'static str]) {
    #[cfg(windows)]
    {
        let mut paths = Vec::new();
        let pf_x86 = std::env::var_os("ProgramFiles(x86)").map(PathBuf::from);
        let pf = std::env::var_os("ProgramFiles").map(PathBuf::from);
        let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);

        // 1. Microsoft Edge
        for base in [pf_x86.as_ref(), pf.as_ref(), local.as_ref()]
            .into_iter()
            .flatten()
        {
            paths.push(
                base.join("Microsoft")
                    .join("Edge")
                    .join("Application")
                    .join("msedge.exe"),
            );
        }
        // 2. Google Chrome
        for base in [pf.as_ref(), pf_x86.as_ref(), local.as_ref()]
            .into_iter()
            .flatten()
        {
            paths.push(
                base.join("Google")
                    .join("Chrome")
                    .join("Application")
                    .join("chrome.exe"),
            );
        }
        // 3. Chromium
        for base in [local.as_ref(), pf.as_ref(), pf_x86.as_ref()]
            .into_iter()
            .flatten()
        {
            paths.push(base.join("Chromium").join("Application").join("chrome.exe"));
        }

        (paths, &["msedge", "chrome", "chromium"])
    }

    #[cfg(target_os = "macos")]
    {
        let mut paths = vec![
            PathBuf::from("/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge"),
            PathBuf::from("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"),
            PathBuf::from("/Applications/Chromium.app/Contents/MacOS/Chromium"),
        ];
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            let user_apps = home.join("Applications");
            paths.push(user_apps.join("Microsoft Edge.app/Contents/MacOS/Microsoft Edge"));
            paths.push(user_apps.join("Google Chrome.app/Contents/MacOS/Google Chrome"));
            paths.push(user_apps.join("Chromium.app/Contents/MacOS/Chromium"));
        }
        (paths, &["microsoft-edge", "google-chrome", "chromium"])
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        (
            Vec::new(),
            &[
                "microsoft-edge",
                "microsoft-edge-stable",
                "google-chrome",
                "google-chrome-stable",
                "chromium",
                "chromium-browser",
            ],
        )
    }
}

fn spawn_browser_command(launch: &BrowserLaunchCommand) -> std::io::Result<()> {
    Command::new(&launch.program)
        .args(&launch.args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

fn open_dashboard_best_effort(url: &str, force_browser: bool) {
    let launch = resolve_browser_launch(url, force_browser);
    if spawn_browser_command(&launch).is_err() && launch.app_window {
        let fallback = default_browser_launch(url);
        let _ = spawn_browser_command(&fallback);
    }
}

async fn handle_http_connection(mut stream: TcpStream, ctx: Arc<UiContext>) -> std::io::Result<()> {
    let Ok(Some(raw_request)) = read_http_head(&mut stream).await else {
        return Ok(());
    };

    let Some(req) = parse_http_request(&raw_request) else {
        write_http_response(
            &mut stream,
            "400 Bad Request",
            "application/json; charset=utf-8",
            br#"{"error":"bad request"}"#,
            false,
        )
        .await?;
        return Ok(());
    };

    if !check_host(&req, ctx.port) {
        write_http_response(
            &mut stream,
            "403 Forbidden",
            "application/json; charset=utf-8",
            br#"{"error":"forbidden"}"#,
            req.method == "HEAD",
        )
        .await?;
        return Ok(());
    }

    match (req.method, req.path) {
        ("GET", "/") | ("GET", "/index.html") => {
            let html = render_dashboard_html();
            write_http_response(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                html.as_bytes(),
                false,
            )
            .await?;
        }
        ("HEAD", "/") | ("HEAD", "/index.html") => {
            let html = render_dashboard_html();
            write_http_response(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                html.as_bytes(),
                true,
            )
            .await?;
        }
        ("GET", "/api/stats") => {
            let snapshot = load_default_ledger()
                .unwrap_or_else(|_| StatsLedger::new(0))
                .into_snapshot();
            let body = serde_json::to_vec(&snapshot).unwrap_or_else(|_| b"{}".to_vec());
            write_http_response(
                &mut stream,
                "200 OK",
                "application/json; charset=utf-8",
                &body,
                false,
            )
            .await?;
        }
        ("GET", "/api/status") => {
            let status = build_status_response(&ctx).await;
            let body = serde_json::to_vec(&status).unwrap_or_else(|_| b"{}".to_vec());
            write_http_response(
                &mut stream,
                "200 OK",
                "application/json; charset=utf-8",
                &body,
                false,
            )
            .await?;
        }
        ("POST", "/api/reset") => {
            if !check_reset_csrf(&req, ctx.port) {
                write_http_response(
                    &mut stream,
                    "403 Forbidden",
                    "application/json; charset=utf-8",
                    br#"{"error":"forbidden"}"#,
                    false,
                )
                .await?;
                return Ok(());
            }
            match reset_default_ledger() {
                Ok(cleared) => {
                    let body = serde_json::to_vec(&cleared.into_snapshot())
                        .unwrap_or_else(|_| b"{}".to_vec());
                    write_http_response(
                        &mut stream,
                        "200 OK",
                        "application/json; charset=utf-8",
                        &body,
                        false,
                    )
                    .await?;
                }
                Err(err) => {
                    let payload = json!({ "error": err.user_message() }).to_string();
                    write_http_response(
                        &mut stream,
                        "500 Internal Server Error",
                        "application/json; charset=utf-8",
                        payload.as_bytes(),
                        false,
                    )
                    .await?;
                }
            }
        }
        _ => {
            write_http_response(
                &mut stream,
                "404 Not Found",
                "application/json; charset=utf-8",
                br#"{"error":"not found"}"#,
                false,
            )
            .await?;
        }
    }

    Ok(())
}

async fn build_status_response(ctx: &UiContext) -> UiStatusResponse {
    let daemon = query_daemon_status_if_running().await;
    let detected_servers = ctx.detected_servers().await;
    let latest_version = ctx
        .latest_version
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let update_available = latest_version
        .as_deref()
        .is_some_and(|latest| is_newer(latest, crate::BINARY_VERSION));

    match daemon {
        Some(st) => {
            let pid = st.get("pid").and_then(Value::as_u64).map(|v| v as u32);
            let uptime_secs = st.get("uptime_secs").and_then(Value::as_u64);
            let reported_rss = st.get("rss_bytes").and_then(Value::as_u64);
            let daemon_rss_bytes = match (reported_rss, pid) {
                (None, Some(pid)) => measure_rss_bytes(pid).await,
                _ => reported_rss,
            };
            let daemon_rss_mb = daemon_rss_bytes.map(bytes_to_mb_rounded);
            let ipc_endpoint = st
                .get("ipc_endpoint")
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .unwrap_or_else(ipc_endpoint_display);

            let active_workspaces = st
                .get("active_workspaces")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(|w| {
                            let ws_rss = w.get("rss_bytes").and_then(Value::as_u64);
                            UiWorkspaceStatus {
                                manifest_root: w
                                    .get("manifest_root")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_string(),
                                language: w
                                    .get("language")
                                    .and_then(Value::as_str)
                                    .unwrap_or("unknown")
                                    .to_string(),
                                preset: w
                                    .get("preset")
                                    .and_then(Value::as_str)
                                    .unwrap_or("unknown")
                                    .to_string(),
                                readiness: w
                                    .get("readiness")
                                    .and_then(Value::as_str)
                                    .unwrap_or("unknown")
                                    .to_string(),
                                pid: w.get("pid").and_then(Value::as_u64).map(|v| v as u32),
                                rss_bytes: ws_rss,
                                rss_mb: ws_rss.map(bytes_to_mb_rounded),
                            }
                        })
                        .collect()
                })
                .unwrap_or_default();

            UiStatusResponse {
                binary_version: crate::BINARY_VERSION,
                protocol_version: crate::PROTOCOL_VERSION,
                running: true,
                pid,
                uptime_secs,
                daemon_rss_bytes,
                daemon_rss_mb,
                ipc_endpoint,
                active_workspaces,
                detected_servers,
                update_available,
                latest_version,
            }
        }
        None => UiStatusResponse {
            binary_version: crate::BINARY_VERSION,
            protocol_version: crate::PROTOCOL_VERSION,
            running: false,
            pid: None,
            uptime_secs: None,
            daemon_rss_bytes: None,
            daemon_rss_mb: None,
            ipc_endpoint: ipc_endpoint_display(),
            active_workspaces: Vec::new(),
            detected_servers,
            update_available,
            latest_version,
        },
    }
}

async fn read_http_head(stream: &mut TcpStream) -> std::io::Result<Option<Vec<u8>>> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];

    loop {
        let read_res = timeout(READ_TIMEOUT, stream.read(&mut chunk)).await;
        let n = match read_res {
            Ok(Ok(n)) => n,
            Ok(Err(e)) => return Err(e),
            Err(_) => return Ok(None),
        };
        if n == 0 {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() >= MAX_HTTP_REQUEST_BYTES {
            break;
        }
    }

    Ok(Some(buf))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeaderField<'a> {
    Missing,
    Single(&'a str),
    Duplicate,
}

impl<'a> HeaderField<'a> {
    fn record(&mut self, value: &'a str) {
        *self = match *self {
            HeaderField::Missing => HeaderField::Single(value),
            HeaderField::Single(_) | HeaderField::Duplicate => HeaderField::Duplicate,
        };
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParsedRequest<'a> {
    method: &'a str,
    path: &'a str,
    host: HeaderField<'a>,
    origin: HeaderField<'a>,
    sec_fetch_site: HeaderField<'a>,
}

fn parse_http_request(raw: &[u8]) -> Option<ParsedRequest<'_>> {
    let header_end = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&raw[..header_end]).ok()?;
    let mut lines = head.split("\r\n");
    let first_line = lines.next()?;
    if first_line.contains('\r') || first_line.contains('\n') {
        return None;
    }
    let mut parts = first_line.split_whitespace();
    let method = parts.next()?;
    let target = parts.next()?;
    let version = parts.next()?;
    if parts.next().is_some() || !version.starts_with("HTTP/") {
        return None;
    }
    let path = target.split('?').next().unwrap_or(target);

    let mut host = HeaderField::Missing;
    let mut origin = HeaderField::Missing;
    let mut sec_fetch_site = HeaderField::Missing;

    for line in lines {
        if line.contains('\r') || line.contains('\n') {
            return None;
        }
        let (name, value) = line.split_once(':')?;
        let value = value.trim();
        if name.eq_ignore_ascii_case("host") {
            host.record(value);
        } else if name.eq_ignore_ascii_case("origin") {
            origin.record(value);
        } else if name.eq_ignore_ascii_case("sec-fetch-site") {
            sec_fetch_site.record(value);
        }
    }

    Some(ParsedRequest {
        method,
        path,
        host,
        origin,
        sec_fetch_site,
    })
}

fn is_allowed_host(host: &str, port: u16) -> bool {
    host == format!("127.0.0.1:{port}")
        || host.eq_ignore_ascii_case(&format!("localhost:{port}"))
        || host == format!("[::1]:{port}")
}

fn is_allowed_origin(origin: &str, port: u16) -> bool {
    let Some(host) = origin.strip_prefix("http://") else {
        return false;
    };
    is_allowed_host(host, port)
}

fn is_allowed_sec_fetch_site(value: &str) -> bool {
    matches!(value, "same-origin" | "none")
}

fn check_host(req: &ParsedRequest<'_>, port: u16) -> bool {
    matches!(req.host, HeaderField::Single(host) if is_allowed_host(host, port))
}

fn check_reset_csrf(req: &ParsedRequest<'_>, port: u16) -> bool {
    let origin_ok = match req.origin {
        HeaderField::Missing => true,
        HeaderField::Single(origin) => is_allowed_origin(origin, port),
        HeaderField::Duplicate => false,
    };
    let fetch_site_ok = match req.sec_fetch_site {
        HeaderField::Missing => true,
        HeaderField::Single(site) => is_allowed_sec_fetch_site(site),
        HeaderField::Duplicate => false,
    };
    origin_ok && fetch_site_ok
}

async fn write_http_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
    head_only: bool,
) -> std::io::Result<()> {
    let headers = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         X-Frame-Options: DENY\r\n\
         Content-Security-Policy: frame-ancestors 'none'\r\n\
         Connection: close\r\n\
         \r\n",
        body.len()
    );
    stream.write_all(headers.as_bytes()).await?;
    if !head_only && !body.is_empty() {
        stream.write_all(body).await?;
    }
    stream.flush().await
}

fn bytes_to_mb_rounded(bytes: u64) -> f64 {
    ((bytes as f64 / (1024.0 * 1024.0)) * 10.0).round() / 10.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_http_requests_and_headers_without_reading_body() {
        let req = parse_http_request(
            b"GET /api/stats?t=123 HTTP/1.1\r\nHost: 127.0.0.1:4747\r\n\r\nOrigin: http://evil.example\r\n",
        )
        .unwrap();
        assert_eq!(req.method, "GET");
        assert_eq!(req.path, "/api/stats");
        assert_eq!(req.host, HeaderField::Single("127.0.0.1:4747"));
        assert_eq!(req.origin, HeaderField::Missing);

        let reset = parse_http_request(
            b"POST /api/reset HTTP/1.1\r\nhost: localhost:4747\r\nORIGIN: http://localhost:4747\r\nsec-fetch-site: same-origin\r\n\r\n",
        )
        .unwrap();
        assert_eq!(reset.method, "POST");
        assert_eq!(reset.path, "/api/reset");
        assert_eq!(reset.host, HeaderField::Single("localhost:4747"));
        assert_eq!(reset.origin, HeaderField::Single("http://localhost:4747"));
        assert_eq!(reset.sec_fetch_site, HeaderField::Single("same-origin"));

        let dup = parse_http_request(
            b"GET / HTTP/1.1\r\nHost: 127.0.0.1:4747\r\nHost: evil.example:4747\r\n\r\n",
        )
        .unwrap();
        assert_eq!(dup.host, HeaderField::Duplicate);
        assert!(!check_host(&dup, 4747));

        assert_eq!(parse_http_request(b"INVALID"), None);
        assert_eq!(
            parse_http_request(b"GET / HTTP/1.1\r\nHost: 127.0.0.1:4747\r\n"),
            None
        );
    }

    #[test]
    fn validates_loopback_hosts_origins_and_fetch_site() {
        for host in [
            "127.0.0.1:4747",
            "localhost:4747",
            "LOCALHOST:4747",
            "[::1]:4747",
        ] {
            assert!(is_allowed_host(host, 4747), "expected allowed host: {host}");
        }
        for host in [
            "",
            "127.0.0.1",
            "localhost",
            "[::1]",
            "127.0.0.1:4748",
            "127.0.0.1:04747",
            "evil.example:4747",
            "127.0.0.1.evil.example:4747",
            "localhost.evil.example:4747",
        ] {
            assert!(
                !is_allowed_host(host, 4747),
                "expected rejected host: {host}"
            );
        }

        for origin in [
            "http://127.0.0.1:4747",
            "http://localhost:4747",
            "http://[::1]:4747",
        ] {
            assert!(
                is_allowed_origin(origin, 4747),
                "expected allowed origin: {origin}"
            );
        }
        for origin in [
            "",
            "null",
            "https://127.0.0.1:4747",
            "http://127.0.0.1:4747/",
            "http://127.0.0.1:4748",
            "http://evil.example",
            "http://127.0.0.1:4747.evil.example",
        ] {
            assert!(
                !is_allowed_origin(origin, 4747),
                "expected rejected origin: {origin}"
            );
        }

        assert!(is_allowed_sec_fetch_site("same-origin"));
        assert!(is_allowed_sec_fetch_site("none"));
        for site in ["", "cross-site", "same-site", "SAME-ORIGIN"] {
            assert!(
                !is_allowed_sec_fetch_site(site),
                "expected rejected Sec-Fetch-Site: {site}"
            );
        }

        let no_browser_headers =
            parse_http_request(b"POST /api/reset HTTP/1.1\r\nHost: 127.0.0.1:4747\r\n\r\n")
                .unwrap();
        assert!(check_reset_csrf(&no_browser_headers, 4747));

        let same_origin = parse_http_request(
            b"POST /api/reset HTTP/1.1\r\nHost: 127.0.0.1:4747\r\nOrigin: http://127.0.0.1:4747\r\nSec-Fetch-Site: same-origin\r\n\r\n",
        )
        .unwrap();
        assert!(check_reset_csrf(&same_origin, 4747));

        let cross_origin = parse_http_request(
            b"POST /api/reset HTTP/1.1\r\nHost: 127.0.0.1:4747\r\nOrigin: http://evil.example\r\nSec-Fetch-Site: same-origin\r\n\r\n",
        )
        .unwrap();
        assert!(!check_reset_csrf(&cross_origin, 4747));

        let cross_site = parse_http_request(
            b"POST /api/reset HTTP/1.1\r\nHost: 127.0.0.1:4747\r\nOrigin: http://127.0.0.1:4747\r\nSec-Fetch-Site: cross-site\r\n\r\n",
        )
        .unwrap();
        assert!(!check_reset_csrf(&cross_site, 4747));
    }

    #[tokio::test]
    async fn ui_server_binds_strictly_to_loopback_and_serves_routes() {
        let server = UiServer::bind(0).await.unwrap();
        let addr = server.local_addr();
        let port = addr.port();
        assert_eq!(addr.ip(), std::net::IpAddr::V4(Ipv4Addr::LOCALHOST));

        let (tx, rx) = watch::channel(false);
        let handle = tokio::spawn(async move {
            server.serve_until(rx).await.unwrap();
        });

        for host in [
            format!("127.0.0.1:{port}"),
            format!("localhost:{port}"),
            format!("[::1]:{port}"),
        ] {
            let root_resp =
                raw_http_request(addr, &format!("GET / HTTP/1.1\r\nHost: {host}\r\n\r\n")).await;
            assert!(
                root_resp.starts_with("HTTP/1.1 200 OK\r\n"),
                "expected 200 for Host {host}, got: {root_resp}"
            );
            assert!(root_resp.contains("text/html; charset=utf-8"));
            // No other page may frame the dashboard and trick someone into a reset.
            assert!(root_resp.contains("\r\nX-Frame-Options: DENY\r\n"));
            assert!(root_resp.contains("\r\nContent-Security-Policy: frame-ancestors 'none'\r\n"));
            assert!(root_resp.contains("fastlsp"));
        }

        let stats_resp = raw_http_request(
            addr,
            &format!("GET /api/stats HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        )
        .await;
        assert!(stats_resp.starts_with("HTTP/1.1 200 OK\r\n"));
        let stats_body = stats_resp.split("\r\n\r\n").nth(1).unwrap();
        let parsed: Value = serde_json::from_str(stats_body).unwrap();
        assert_eq!(parsed["version"], crate::stats::STATS_LEDGER_VERSION);
        for key in [
            "by_client",
            "by_workspace",
            "workspace_baselines",
            "has_measured_baseline",
            "total_saved_ms",
        ] {
            assert!(parsed.get(key).is_some());
        }
        assert!(parsed.get("median_latency_ms").is_some());

        let missing = raw_http_request(
            addr,
            &format!("GET /does-not-exist HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        )
        .await;
        assert!(missing.starts_with("HTTP/1.1 404 Not Found\r\n"));

        // DNS rebinding / invalid Host checks fail with 403 across all routes.
        for req in [
            "GET / HTTP/1.1\r\n\r\n".to_string(),
            "GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n".to_string(),
            format!("GET /api/stats HTTP/1.1\r\nHost: evil.example:{port}\r\n\r\n"),
            format!(
                "GET /api/status HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n",
                port.wrapping_add(1)
            ),
            format!("POST /api/reset HTTP/1.1\r\nHost: evil.example:{port}\r\n\r\n"),
            format!("GET /does-not-exist HTTP/1.1\r\nHost: evil.example:{port}\r\n\r\n"),
        ] {
            let resp = raw_http_request(addr, &req).await;
            assert!(
                resp.starts_with("HTTP/1.1 403 Forbidden\r\n"),
                "expected 403 for {req:?}, got: {resp}"
            );
        }

        // Cross-site POST /api/reset fails with 403.
        for req in [
            format!("POST /api/reset HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://evil.example\r\n\r\n"),
            format!("POST /api/reset HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: null\r\n\r\n"),
            format!("POST /api/reset HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://127.0.0.1:{port}\r\n\r\n"),
            format!("POST /api/reset HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nSec-Fetch-Site: cross-site\r\n\r\n"),
            format!("POST /api/reset HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nSec-Fetch-Site: same-site\r\n\r\n"),
        ] {
            let resp = raw_http_request(addr, &req).await;
            assert!(
                resp.starts_with("HTTP/1.1 403 Forbidden\r\n"),
                "expected 403 for {req:?}, got: {resp}"
            );
        }

        let _ = tx.send(true);
        let _ = handle.await;
    }

    async fn raw_http_request(addr: SocketAddr, req: &str) -> String {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream.write_all(req.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();
        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).await.unwrap();
        String::from_utf8_lossy(&resp).into_owned()
    }

    #[test]
    fn app_window_browser_resolution_prefers_edge_then_chrome_then_chromium() {
        let url = "http://127.0.0.1:4747";
        let edge = PathBuf::from("/opt/browsers/msedge");
        let chrome = PathBuf::from("/opt/browsers/chrome");
        let chromium = PathBuf::from("/opt/browsers/chromium");
        let paths = vec![edge.clone(), chrome.clone(), chromium.clone()];

        // 1. Edge preferred when all candidates exist.
        let picked = resolve_app_window_browser_from(
            url,
            &paths,
            &["msedge", "chrome", "chromium"],
            |p| p == edge || p == chrome || p == chromium,
            |_| None,
        )
        .unwrap();
        assert!(picked.app_window);
        assert_eq!(picked.program, edge);
        assert_eq!(picked.args, vec!["--app=http://127.0.0.1:4747"]);

        // 2. Falls through to Chrome when Edge is missing.
        let picked_chrome = resolve_app_window_browser_from(
            url,
            &paths,
            &["msedge", "chrome", "chromium"],
            |p| p == chrome || p == chromium,
            |_| None,
        )
        .unwrap();
        assert_eq!(picked_chrome.program, chrome);
        assert_eq!(picked_chrome.args, vec!["--app=http://127.0.0.1:4747"]);

        // 3. Falls through to PATH lookup when explicit paths do not exist.
        let picked_path = resolve_app_window_browser_from(
            url,
            &paths,
            &["microsoft-edge", "google-chrome", "chromium"],
            |_| false,
            |bin| {
                if bin == "chromium" {
                    Some(PathBuf::from("/usr/bin/chromium"))
                } else {
                    None
                }
            },
        )
        .unwrap();
        assert!(picked_path.app_window);
        assert_eq!(picked_path.program, PathBuf::from("/usr/bin/chromium"));
        assert_eq!(picked_path.args, vec!["--app=http://127.0.0.1:4747"]);

        // 4. Returns None when no Chromium-family browser is found (caller falls back to OS default).
        let none = resolve_app_window_browser_from(
            url,
            &paths,
            &["msedge", "chrome", "chromium"],
            |_| false,
            |_| None,
        );
        assert!(none.is_none());
    }

    #[test]
    fn force_browser_flag_selects_default_browser_tab() {
        let url = "http://127.0.0.1:4747";
        let forced = resolve_browser_launch(url, true);
        assert!(!forced.app_window);
        assert_eq!(forced, default_browser_launch(url));
        assert!(forced.args.iter().any(|a| a == url));
    }

    #[tokio::test]
    async fn status_reports_only_newer_releases_as_updates() {
        for (latest, available) in [
            (None, false),
            (Some(crate::BINARY_VERSION), false),
            (Some("0.0.1"), false),
            (Some("999.0.0"), true),
        ] {
            let latest = latest.map(str::to_string);
            let ctx = UiContext::new(PathBuf::from("."), 0, Arc::new(RwLock::new(latest.clone())));
            let status = serde_json::to_value(build_status_response(&ctx).await).unwrap();
            assert_eq!(status["update_available"], available);
            assert_eq!(status["latest_version"], json!(latest));
        }
        assert!(render_dashboard_html().contains(r#"id="update" hidden"#));
    }

    #[test]
    fn dashboard_html_embeds_package_version() {
        let html = render_dashboard_html();
        assert!(html.contains(&format!("v{}", env!("CARGO_PKG_VERSION"))));
        assert!(!html.contains("__FASTLSP_VERSION__"));
    }

    #[test]
    fn dashboard_html_is_self_contained_and_carries_the_brand_mark() {
        let html = render_dashboard_html();
        // The page has to work offline, so it may not load anything from another host. The
        // only absolute URLs are the SVG namespace and the link in the copied summary.
        for loader in [
            "src=",
            "@import",
            "url(",
            "<link rel=\"stylesheet\"",
            "//fonts.",
        ] {
            assert!(
                !html.contains(loader),
                "dashboard loads a resource: {loader}"
            );
        }
        let absolute = html.matches("http://").count() + html.matches("https://").count();
        assert_eq!(absolute, 2);

        // Header and favicon both use the five polygons of `assets/fastlsp.svg`.
        for (points, color) in [
            (
                "14.00,58.00 7.00,36.00 23.00,14.00 25.50,25.00 21.00,58.00",
                "E53500",
            ),
            (
                "24.00,58.00 28.50,19.00 40.00,3.00 45.00,27.00 39.50,58.00",
                "FF9100",
            ),
            (
                "24.00,58.00 28.50,19.00 40.00,3.00 36.50,32.00 32.50,58.00",
                "FF4D00",
            ),
            (
                "42.50,58.00 47.50,29.00 56.50,19.00 54.50,40.00 49.50,58.00",
                "FFBD00",
            ),
            (
                "28.00,58.00 31.00,39.00 39.50,26.00 41.20,40.00 36.50,58.00",
                "FFF5D6",
            ),
        ] {
            assert!(html.contains(&format!("<polygon points=\"{points}\" fill=\"#{color}\"/>")));
            assert!(html.contains(&format!(
                "%3Cpolygon points='{points}' fill='%23{color}'/%3E"
            )));
        }
    }
}
