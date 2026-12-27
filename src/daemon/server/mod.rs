//! The persistent daemon: shared state, language server sessions, and IPC serving.
//!
//! - `compile`: checks of Rust code with Cargo
//! - `config`: runtime configuration and its defaults
//! - `lifecycle`: startup, listener, watchdog and shutdown
//! - `connection`: handshake and concurrent requests of one client
//! - `handlers`: RPC dispatch and the daemon methods
//! - `documents`: path confinement and document synchronization
//! - `pool` and `session`: warm language servers and their eviction

mod compile;
mod config;
mod connection;
mod documents;
mod handlers;
mod lifecycle;
mod pool;
mod session;

use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use tokio::sync::watch;

use self::compile::CargoReports;
use self::pool::SessionPool;
use self::session::ToolchainIds;
use crate::daemon::logger::FileLogger;

pub use self::config::{
    parse_idle_timeout_secs, parse_indexing_timeout_secs, parse_max_memory_mb, parse_max_servers,
    parse_request_timeout_secs, request_timeout_from_env, resolve_idle_timeout_from_env,
    DaemonConfig, DEFAULT_IDLE_TIMEOUT_SECS, DEFAULT_IDLE_TTL, DEFAULT_MAX_CHILD_RSS_BYTES,
    DEFAULT_MAX_WORKSPACES, DEFAULT_REQUEST_LIMIT, IDLE_TIMEOUT_ENV_VAR, INDEXING_TIMEOUT_ENV_VAR,
    MAX_IDLE_TIMEOUT_SECS, MAX_INDEXING_TIMEOUT_SECS, MAX_MAX_SERVERS, MAX_MEMORY_ENV_VAR,
    MAX_REQUEST_LIMIT, MAX_SERVERS_ENV_VAR, MIN_IDLE_TIMEOUT_SECS, REQUEST_TIMEOUT_ENV_VAR,
};
pub use self::handlers::ActiveWorkspaceInfo;
pub use self::lifecycle::run_foreground_daemon;
pub use self::pool::WorkspaceLru;

/// Shared daemon state handling multi-workspace LSP routing, watchdogs, and shutdown.
pub struct DaemonState {
    config: DaemonConfig,
    logger: FileLogger,
    started_at: Instant,
    last_activity: Mutex<Instant>,
    pool: Mutex<SessionPool>,
    toolchains: Mutex<ToolchainIds>,
    cargo_reports: CargoReports,
    shutdown_tx: watch::Sender<bool>,
    connections_accepted: AtomicU64,
    open_connections: watch::Sender<usize>,
}

/// Locks daemon bookkeeping, which every critical section leaves in a consistent state.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl DaemonState {
    pub fn new(config: DaemonConfig, logger: FileLogger) -> (Arc<Self>, watch::Receiver<bool>) {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let now = Instant::now();
        let state = Arc::new(Self {
            pool: Mutex::new(SessionPool::new(config.max_workspaces)),
            toolchains: Mutex::default(),
            cargo_reports: Mutex::default(),
            config,
            logger,
            started_at: now,
            last_activity: Mutex::new(now),
            shutdown_tx,
            connections_accepted: AtomicU64::new(0),
            open_connections: watch::Sender::new(0),
        });
        (state, shutdown_rx)
    }

    pub fn request_shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    fn record_activity(&self) {
        *lock(&self.last_activity) = Instant::now();
    }
}
