//! Daemon startup, listener, watchdog and shutdown.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::watch;
use tokio::time::{interval, sleep};

use super::connection::handle_connection;
use super::pool::retire_sessions;
use super::session::{SessionKey, WorkspaceSession};
use super::{lock, DaemonConfig, DaemonState, MAX_MEMORY_ENV_VAR};
use crate::daemon::logger::FileLogger;
use crate::error::{Result, ServerExit};
use crate::ipc::ipc_endpoint_display;
use crate::ipc::processes::ProcessTable;

/// How often the limits are enforced. Memory may grow by gigabytes within a minute.
const WATCHDOG_INTERVAL: Duration = Duration::from_secs(5);

const MB: u64 = 1024 * 1024;

/// Time granted to open connections to deliver their last responses on shutdown.
const CONNECTION_DRAIN_LIMIT: Duration = Duration::from_secs(1);

impl DaemonState {
    /// Enforces the limits for idle time, number and memory of the language servers.
    pub async fn run_watchdog_tick(&self) {
        let now = Instant::now();
        let mut evicted: Vec<(SessionKey, Arc<WorkspaceSession>, String)> = Vec::new();

        let sessions = {
            let mut pool = lock(&self.pool);
            pool.drop_abandoned();

            // 1. Evict workspaces exceeding idle TTL (default 15 minutes).
            for (key, session) in pool.evict_idle(now, self.config.idle_ttl) {
                evicted.push((key, session, "idle TTL expired".to_string()));
            }

            // 2. Return to the limit after it was exceeded because all sessions were in use.
            for (key, session) in pool.evict_excess() {
                evicted.push((key, session, "too many warm workspaces".to_string()));
            }

            // 3. Drop sessions whose language server exited on its own.
            for (key, session) in pool.take_dead() {
                evicted.push((key, session, "language server exited".to_string()));
            }
            // Least recently used first, which also decides who has to go for lack of memory.
            let order = pool.lru.oldest_first();
            let mut ready = pool.ready();
            ready.sort_by_key(|(key, _)| order.iter().position(|other| other == key));
            ready
        };

        // 4. Memory of each server including its child processes. One that is in use is left
        // alone until a later tick.
        let memory = measure_memory(&sessions).await;
        let mut remaining = Vec::new();
        for ((key, session), rss) in sessions.into_iter().zip(memory) {
            // Unknown for a server that has just ended.
            let Some(rss) = rss else {
                continue;
            };
            if rss > self.config.max_child_rss_bytes && self.remove_unused_session(&key, &session) {
                let reason = format!(
                    "memory of the processes below PID {} ({} MB) exceeded limit ({} MB)",
                    session.client.processes().root(),
                    rss / MB,
                    self.config.max_child_rss_bytes / MB
                );
                evicted.push((key, session, reason));
            } else {
                remaining.push((key, session, rss));
            }
        }

        // 5. Memory of all servers together.
        self.enforce_total_memory(remaining, &mut evicted);

        // 6. Shutdown daemon itself if completely idle for TTL with zero active sessions.
        let idle_for = now.saturating_duration_since(*lock(&self.last_activity));
        if idle_for >= self.config.idle_ttl && lock(&self.pool).slots.is_empty() {
            self.logger
                .info("daemon:watchdog", "daemon idle TTL reached; shutting down");
            self.request_shutdown();
        }

        for (key, session, reason) in evicted {
            self.logger.warn(
                "daemon:watchdog",
                &format!(
                    "evicting workspace {} ({:?}): {reason}",
                    key.manifest_root.display(),
                    key.language
                ),
            );
            retire_sessions([session]);
        }
    }

    /// Stops servers until the rest of them stays below the limit for all together. `sessions`
    /// are the running ones and their memory, starting with the least recently used one.
    fn enforce_total_memory(
        &self,
        sessions: Vec<(SessionKey, Arc<WorkspaceSession>, u64)>,
        evicted: &mut Vec<(SessionKey, Arc<WorkspaceSession>, String)>,
    ) {
        let Some(limit) = self.config.max_total_rss_bytes else {
            return;
        };
        let total: u64 = sessions.iter().map(|(_, _, rss)| rss).sum();
        let mut left = total;
        let mut in_use = Vec::new();
        for (key, session, rss) in sessions {
            if left <= limit {
                return;
            }
            if self.remove_unused_session(&key, &session) {
                left -= rss;
                let reason = format!(
                    "all language servers together use {} MB, the limit is {} MB",
                    total / MB,
                    limit / MB
                );
                evicted.push((key, session, reason));
            } else {
                in_use.push((session, rss));
            }
        }
        // Better a failed request than a system without memory. Repeating it would not help.
        in_use.sort_by_key(|(_, rss)| std::cmp::Reverse(*rss));
        for (session, rss) in in_use {
            if left <= limit {
                return;
            }
            left -= rss;
            session.client.abort(ServerExit::enforced(format!(
                "stopped because the language servers in use need {} MB, more than the limit of \
                 {} MB ({MAX_MEMORY_ENV_VAR})",
                (left + rss) / MB,
                limit / MB
            )));
        }
    }
}

/// Returns the memory used by the language server of each session including all of its child
/// processes, or `None` where it is not known.
pub(super) async fn measure_memory(
    sessions: &[(SessionKey, Arc<WorkspaceSession>)],
) -> Vec<Option<u64>> {
    if sessions.is_empty() {
        return Vec::new();
    }
    let trees: Vec<_> = sessions
        .iter()
        .map(|(_, session)| Arc::clone(session.client.processes()))
        .collect();
    let count = trees.len();
    tokio::task::spawn_blocking(move || {
        let processes = ProcessTable::capture();
        trees
            .iter()
            .map(|tree| processes.resident_bytes(tree))
            .collect()
    })
    .await
    .unwrap_or_else(|_| vec![None; count])
}

/// Runs the persistent daemon in the foreground until shutdown signal or idle TTL.
///
/// Strictly writes zero output to `stdout`; all telemetry goes to rotating log files.
pub async fn run_foreground_daemon(config: DaemonConfig) -> Result<()> {
    let logger = FileLogger::new(config.log_dir.clone());
    logger.info(
        "daemon:start",
        &format!(
            "starting fastlsp daemon v{} (proto={}) on {}",
            crate::BINARY_VERSION,
            crate::PROTOCOL_VERSION,
            ipc_endpoint_display()
        ),
    );

    let (state, mut shutdown_rx) = DaemonState::new(config, logger.clone());

    // Periodic idle-TTL & memory watchdog.
    let watchdog_state = Arc::clone(&state);
    let mut watchdog_shutdown = shutdown_rx.clone();
    let watchdog_handle = tokio::spawn(async move {
        let mut ticker = interval(WATCHDOG_INTERVAL);
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    watchdog_state.run_watchdog_tick().await;
                }
                _ = watchdog_shutdown.changed() => {
                    if *watchdog_shutdown.borrow() {
                        break;
                    }
                }
            }
        }
    });

    // Ctrl-C handler, plus SIGTERM and SIGHUP on Unix.
    #[cfg(unix)]
    let mut signals = crate::ipc::unix::ShutdownSignals::register()?;
    let sig_state = Arc::clone(&state);
    tokio::spawn(async move {
        #[cfg(unix)]
        let name = signals.recv().await;
        #[cfg(not(unix))]
        let name = match tokio::signal::ctrl_c().await {
            Ok(()) => "Ctrl-C",
            Err(_) => return,
        };
        sig_state
            .logger
            .info("daemon:signal", &format!("received {name}; shutting down"));
        sig_state.request_shutdown();
    });

    let serve_result = run_platform_accept_loop(Arc::clone(&state), &mut shutdown_rx).await;

    watchdog_handle.abort();
    state.shutdown_all_sessions().await;
    state.drain_connections(CONNECTION_DRAIN_LIMIT).await;
    logger.info("daemon:stop", "fastlsp daemon exited cleanly");
    serve_result
}

#[cfg(windows)]
async fn run_platform_accept_loop(
    state: Arc<DaemonState>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Result<()> {
    let mut server = crate::ipc::windows::create_pipe_server(true)?;
    loop {
        tokio::select! {
            res = server.connect() => {
                match res {
                    Ok(()) => {
                        let connected = server;
                        server = crate::ipc::windows::create_pipe_server(false)?;
                        let conn_state = Arc::clone(&state);
                        tokio::spawn(async move {
                            handle_connection(connected, conn_state).await;
                        });
                    }
                    Err(err) => {
                        state.logger.warn("daemon:pipe", &format!("pipe connect error: {err}"));
                        sleep(Duration::from_millis(50)).await;
                    }
                }
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
async fn run_platform_accept_loop(
    state: Arc<DaemonState>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Result<()> {
    let server = crate::ipc::unix::UnixServer::bind()?;
    loop {
        tokio::select! {
            res = server.accept() => {
                match res {
                    Ok((stream, _addr)) => {
                        let conn_state = Arc::clone(&state);
                        tokio::spawn(async move {
                            handle_connection(stream, conn_state).await;
                        });
                    }
                    Err(err) => {
                        state.logger.warn("daemon:unix", &format!("accept error: {err}"));
                        sleep(Duration::from_millis(50)).await;
                    }
                }
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
        }
    }
    Ok(())
}
