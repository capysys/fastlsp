use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use tokio::net::unix::SocketAddr;
use tokio::net::{UnixListener, UnixStream};
use tokio::signal::unix::{signal, Signal, SignalKind};

use crate::error::{DaemonError, FastLspError, Result};
use crate::ipc::{is_sandbox_permission_error, user_scope_hash};

/// Returns the user-isolated Unix runtime directory (`0700`):
/// `$XDG_RUNTIME_DIR/fastlsp` or `~/.cache/fastlsp`.
pub fn socket_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("fastlsp");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            return PathBuf::from(home).join(".cache").join("fastlsp");
        }
    }
    std::env::temp_dir().join(format!("fastlsp-{}", user_scope_hash()))
}

/// Returns the Unix domain socket path (`0600`).
pub fn socket_path() -> PathBuf {
    socket_dir().join("fastlsp.sock")
}

/// Returns the `flock` lock file path used to serialize daemon startup.
pub fn lock_path() -> PathBuf {
    socket_dir().join("fastlsp.lock")
}

fn ensure_private_dir() -> Result<PathBuf> {
    let dir = socket_dir();
    if let Err(err) = fs::create_dir_all(&dir) {
        if is_sandbox_permission_error(&err) {
            return Err(FastLspError::SandboxFallback(err.to_string()));
        }
        return Err(FastLspError::Io(err));
    }
    make_private(&dir)?;
    Ok(dir)
}

/// Keeps other users out of `dir`. This fails if it belongs to one of them.
fn make_private(dir: &Path) -> Result<()> {
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(sandbox_or_io)
}

/// Fails if `socket` does not fit into a socket address, which holds about 100 bytes. The error of
/// the system would name neither the path nor a way out.
fn check_socket_length(socket: &Path) -> Result<()> {
    match std::os::unix::net::SocketAddr::from_pathname(socket) {
        Ok(_) => Ok(()),
        Err(_) => Err(DaemonError::SocketPathTooLong(socket.to_path_buf()).into()),
    }
}

/// Listening daemon socket together with the lock proving that this process owns it.
///
/// Dropping the server removes the socket file and then releases the lock.
pub struct UnixServer {
    listener: UnixListener,
    socket: PathBuf,
    _lock: File,
}

impl UnixServer {
    /// Binds the user-scoped daemon socket inside its `0700` directory.
    pub fn bind() -> Result<Self> {
        let _dir = ensure_private_dir()?;
        Self::bind_at(&socket_path())
    }

    /// Binds `socket` with `0600` permissions while holding `<socket>.lock`.
    ///
    /// A leftover socket file is only removed once the lock proves that no live daemon
    /// owns it. The lock file itself is never deleted: removing it would let two
    /// processes lock different files under the same name.
    pub fn bind_at(socket: &Path) -> Result<Self> {
        check_socket_length(socket)?;
        let mut lock_name = socket.as_os_str().to_owned();
        lock_name.push(".lock");
        let lock = lock_file(Path::new(&lock_name), libc::LOCK_EX | libc::LOCK_NB).map_err(
            |err| match err.kind() {
                io::ErrorKind::WouldBlock => {
                    FastLspError::Daemon(DaemonError::AlreadyRunning(socket.to_path_buf()))
                }
                _ => sandbox_or_io(err),
            },
        )?;

        match fs::remove_file(socket) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(sandbox_or_io(err)),
            _ => {}
        }
        let listener = UnixListener::bind(socket).map_err(sandbox_or_io)?;
        let server = Self {
            listener,
            socket: socket.to_path_buf(),
            _lock: lock,
        };
        fs::set_permissions(socket, fs::Permissions::from_mode(0o600)).map_err(sandbox_or_io)?;
        Ok(server)
    }

    pub async fn accept(&self) -> io::Result<(UnixStream, SocketAddr)> {
        self.listener.accept().await
    }
}

impl Drop for UnixServer {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket);
    }
}

/// Connects a CLI shim client to the user-scoped Unix domain socket.
pub async fn connect_unix_client() -> Result<UnixStream> {
    let path = socket_path();
    check_socket_length(&path)?;
    match UnixStream::connect(&path).await {
        Ok(stream) => Ok(stream),
        Err(err) if is_sandbox_permission_error(&err) => {
            Err(FastLspError::SandboxFallback(err.to_string()))
        }
        Err(err) => Err(FastLspError::Io(err)),
    }
}

/// Opens (creating if needed) a `0600` lock file and applies `flock` with `operation`.
/// The lock is released when the returned file is closed.
#[allow(unsafe_code, reason = "calls `flock`")]
fn lock_file(path: &Path, operation: libc::c_int) -> io::Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)?;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));

    // SAFETY: `file` owns a valid open descriptor for the duration of the call.
    if unsafe { libc::flock(file.as_raw_fd(), operation) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}

fn sandbox_or_io(err: io::Error) -> FastLspError {
    if is_sandbox_permission_error(&err) {
        FastLspError::SandboxFallback(err.to_string())
    } else {
        FastLspError::Io(err)
    }
}

/// RAII `flock(LOCK_EX)` startup lock serializing concurrent daemon launches.
pub struct StartupLock {
    _file: File,
}

impl StartupLock {
    pub async fn acquire() -> Result<Self> {
        // Waits for as long as another process or request holds the lock.
        let locked = tokio::task::spawn_blocking(|| {
            let _dir = ensure_private_dir()?;
            lock_file(&lock_path(), libc::LOCK_EX).map_err(sandbox_or_io)
        });
        let file = locked.await.map_err(DaemonError::BackgroundTask)??;
        Ok(Self { _file: file })
    }
}

/// Spawns the background daemon in its own session, so Ctrl-C and signals sent to the
/// caller's process group or terminal do not reach it.
#[allow(unsafe_code, reason = "`pre_exec` is an unsafe function")]
pub fn spawn_detached_daemon(exe: &Path) -> Result<()> {
    let mut cmd = Command::new(exe);
    cmd.args(["daemon", "--foreground"])
        .env_clear()
        .envs(crate::environment::for_daemon())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: the hook only calls `setsid`, which is async-signal-safe, and does not
    // allocate, as required between `fork` and `exec`.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd.spawn()?;
    Ok(())
}

/// Makes the process that `cmd` starts end together with this one.
#[cfg(target_os = "linux")]
#[allow(unsafe_code, reason = "`pre_exec` is an unsafe function")]
pub fn end_with_daemon(cmd: &mut tokio::process::Command) {
    let daemon_pid = std::process::id();
    // SAFETY: the hook only makes async-signal-safe system calls and does not allocate, as
    // required between `fork` and `exec`.
    unsafe {
        cmd.pre_exec(move || terminate_with_parent(daemon_pid));
    }
}

/// Asks the kernel to send `SIGTERM` to the calling process when `parent_pid` dies, so
/// language servers do not outlive a daemon killed with `SIGKILL`.
///
/// Meant to run between `fork` and `exec`. The kernel tracks the parent *thread*, which
/// is safe here because runtime worker threads live as long as the daemon.
#[cfg(target_os = "linux")]
#[allow(unsafe_code, reason = "calls `prctl` and `getppid`")]
fn terminate_with_parent(parent_pid: u32) -> io::Result<()> {
    // SAFETY: `prctl` and `getppid` are plain system calls without memory arguments.
    let parent_alive = unsafe {
        if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM as libc::c_ulong) != 0 {
            return Err(io::Error::last_os_error());
        }
        // The parent may have died before the request took effect.
        libc::getppid() as u32 == parent_pid
    };
    if parent_alive {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(libc::ESRCH))
    }
}

/// Termination signals handled by the daemon, registered eagerly so that none can arrive
/// before its handler exists.
pub struct ShutdownSignals {
    interrupt: Signal,
    terminate: Signal,
    hangup: Signal,
}

impl ShutdownSignals {
    pub fn register() -> io::Result<Self> {
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
            hangup: signal(SignalKind::hangup())?,
        })
    }

    /// Waits for the next termination signal and returns its name.
    pub async fn recv(&mut self) -> &'static str {
        tokio::select! {
            _ = self.interrupt.recv() => "SIGINT",
            _ = self.terminate.recv() => "SIGTERM",
            _ = self.hangup.recv() => "SIGHUP",
        }
    }
}

/// Sends `SIGTERM` to a child process group (negative PID) for clean descendant teardown.
pub fn terminate_process_group(pid: u32) {
    signal_process_group(pid, libc::SIGTERM);
}

/// Sends `SIGKILL` to a child process group (negative PID) when graceful termination times out.
pub fn force_kill_process_group(pid: u32) {
    signal_process_group(pid, libc::SIGKILL);
}

/// Returns true while the process group has any member, including those not reaped yet.
pub fn process_group_exists(pid: u32) -> bool {
    // The null signal is only checked, not delivered.
    signal_process_group(pid, 0)
}

/// Returns false if the group has no members.
#[allow(unsafe_code, reason = "calls `kill`")]
fn signal_process_group(pid: u32, sig: i32) -> bool {
    // `kill` takes -1 for every process there is, not for a group.
    let Some(pgid) = i32::try_from(pid).ok().filter(|pgid| *pgid > 1) else {
        return false;
    };
    // SAFETY: Signals process group `-pgid`. Children always lead their own group.
    // There is no fallback to the plain PID, which may belong to an unrelated
    // process once the child has been reaped.
    let sent = unsafe { libc::kill(-pgid, sig) == 0 };
    // Other errors are about members that must not be signaled, so there are some.
    sent || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// Queries the resident set size (RSS) in bytes for `pid`.
pub fn process_rss_bytes(pid: u32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let statm = fs::read_to_string(format!("/proc/{pid}/statm")).ok()?;
        let resident_pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
        #[allow(unsafe_code, reason = "calls `sysconf`")]
        // SAFETY: `sysconf(_SC_PAGESIZE)` has no preconditions.
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if page_size <= 0 {
            return None;
        }
        Some(resident_pages.saturating_mul(page_size as u64))
    }

    #[cfg(not(target_os = "linux"))]
    {
        let listing = run_ps(&["-o", "rss=", "-p", &pid.to_string()])?;
        let kb: u64 = listing.trim().parse().ok()?;
        Some(kb.saturating_mul(1024))
    }
}

/// Returns the size of the physical memory in bytes.
#[allow(unsafe_code, reason = "sysconf has no safe equivalent in std")]
pub fn physical_memory_bytes() -> Option<u64> {
    // SAFETY: only reads two system constants.
    let (pages, page_size) = unsafe {
        (
            libc::sysconf(libc::_SC_PHYS_PAGES),
            libc::sysconf(libc::_SC_PAGESIZE),
        )
    };
    let (pages, page_size) = (u64::try_from(pages).ok()?, u64::try_from(page_size).ok()?);
    pages.checked_mul(page_size)
}

/// Returns the output of `ps`, or `None` if it fails. What a failed run printed until then may
/// be incomplete.
#[cfg(not(target_os = "linux"))]
fn run_ps(args: &[&str]) -> Option<String> {
    let output = Command::new("ps")
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Returns the `(pid, parent_pid)` pairs of all running processes.
#[cfg(target_os = "linux")]
pub fn snapshot_process_parents() -> Vec<(u32, u32)> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let pid = entry.file_name().to_str()?.parse().ok()?;
            let stat = fs::read(entry.path().join("stat")).ok()?;
            Some((pid, parse_stat_parent(&stat)?))
        })
        .collect()
}

/// Reads the parent from `/proc/<pid>/stat`: `pid (name) state ppid ...`. The name may contain
/// anything, including spaces, parentheses and invalid UTF-8.
#[cfg(target_os = "linux")]
fn parse_stat_parent(stat: &[u8]) -> Option<u32> {
    let end_of_name = stat.iter().rposition(|byte| *byte == b')')?;
    let rest = std::str::from_utf8(&stat[end_of_name + 1..]).ok()?;
    rest.split_whitespace().nth(1)?.parse().ok()
}

/// A running process as listed by `ps`.
#[cfg(not(target_os = "linux"))]
#[derive(Debug, PartialEq, Eq)]
pub struct ListedProcess {
    pub pid: u32,
    pub parent: u32,
    /// Resident memory in bytes.
    pub resident: u64,
}

/// Lists all running processes with a single call of `ps`, or none if that fails.
#[cfg(not(target_os = "linux"))]
pub fn list_processes() -> Vec<ListedProcess> {
    run_ps(&["-axo", "pid=,ppid=,rss="])
        .map(|listing| parse_process_list(&listing))
        .unwrap_or_default()
}

/// Parses lines of process ID, parent and resident memory in KiB.
#[cfg(not(target_os = "linux"))]
fn parse_process_list(listing: &str) -> Vec<ListedProcess> {
    listing
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            Some(ListedProcess {
                pid: fields.next()?.parse().ok()?,
                parent: fields.next()?.parse().ok()?,
                resident: fields.next()?.parse::<u64>().ok()?.saturating_mul(1024),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn parent_is_found_behind_any_process_name() {
        for (stat, parent) in [
            ("12 (node) S 7 12 12 0", Some(7)),
            ("12 (a) R 1 (b c) S 9 12", Some(9)),
            ("12 (cut", None),
            ("", None),
        ] {
            assert_eq!(parse_stat_parent(stat.as_bytes()), parent, "{stat}");
        }
        let own = (std::process::id(), std::os::unix::process::parent_id());
        assert!(snapshot_process_parents().contains(&own));
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn process_list_is_parsed_with_any_alignment() {
        let process = |pid, parent, resident| ListedProcess {
            pid,
            parent,
            resident,
        };
        assert_eq!(
            parse_process_list("    1     0  12345\n  812   1 0\nheader\n99999   812   2\n"),
            [
                process(1, 0, 12345 * 1024),
                process(812, 1, 0),
                process(99999, 812, 2048)
            ]
        );
        let own = std::process::id();
        assert!(list_processes()
            .iter()
            .any(|p| p.pid == own && p.resident > 0));
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn output_of_a_failed_ps_is_ignored() {
        let own = std::process::id().to_string();
        assert!(run_ps(&["-o", "pid=", "-p", &own]).is_some_and(|out| out.trim() == own));
        // No process has this ID.
        assert_eq!(run_ps(&["-o", "pid=", "-p", "99999999"]), None);
    }

    #[test]
    fn other_users_have_no_access_to_the_socket_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("fastlsp");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o777)).unwrap();
        make_private(&dir).unwrap();
        let mode = fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        assert!(make_private(&tmp.path().join("missing")).is_err());
    }

    #[test]
    fn socket_path_that_is_too_long_is_named() {
        let tmp = tempfile::tempdir().unwrap();
        let socket = tmp.path().join("d".repeat(120)).join("d.sock");
        fs::create_dir(socket.parent().unwrap()).unwrap();
        let Err(err) = UnixServer::bind_at(&socket) else {
            panic!("no system has room for this path");
        };
        assert!(
            matches!(&err, FastLspError::Daemon(DaemonError::SocketPathTooLong(path)) if *path == socket),
            "{err}"
        );
        assert!(err.to_string().contains("XDG_RUNTIME_DIR"), "{err}");
    }

    #[tokio::test]
    async fn live_socket_is_never_replaced_and_stale_socket_is() {
        let tmp = tempfile::tempdir().unwrap();
        let socket = tmp.path().join("d.sock");

        // A leftover file without a lock holder is stale and gets replaced.
        fs::write(&socket, "").unwrap();
        let first = UnixServer::bind_at(&socket).unwrap();
        let mode = fs::metadata(&socket).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        let Err(err) = UnixServer::bind_at(&socket) else {
            panic!("second daemon must not take over a live socket");
        };
        assert!(
            matches!(err, FastLspError::Daemon(DaemonError::AlreadyRunning(_))),
            "{err}"
        );
        UnixStream::connect(&socket)
            .await
            .expect("the live socket must still accept connections");

        drop(first);
        assert!(!socket.exists());

        // A process forked by a concurrent test shares the lock's file description until it
        // calls `exec`, so the lock may outlive the server for a moment.
        let mut attempts = 0;
        while let Err(err) = UnixServer::bind_at(&socket) {
            assert!(
                matches!(err, FastLspError::Daemon(DaemonError::AlreadyRunning(_))),
                "{err}"
            );
            attempts += 1;
            assert!(attempts < 100, "the lock must be released with the server");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }
}
