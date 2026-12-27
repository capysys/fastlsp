use std::ffi::{c_void, OsString};
use std::io;
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::Path;
use std::ptr;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
};
use tokio::process::{Child, Command};
use tokio::time::sleep;
use windows_sys::Win32::Foundation::{
    CloseHandle, LocalFree, ERROR_MORE_DATA, ERROR_PIPE_BUSY, FALSE, HANDLE, INVALID_HANDLE_VALUE,
    TRUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, TokenUser, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY,
    TOKEN_USER,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadDirectoryChangesW, FILE_ACTION_ADDED, FILE_ACTION_MODIFIED,
    FILE_ACTION_REMOVED, FILE_ACTION_RENAMED_NEW_NAME, FILE_ACTION_RENAMED_OLD_NAME,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY,
    FILE_NOTIFY_CHANGE_CREATION, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
    FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, Thread32First, Thread32Next,
    PROCESSENTRY32W, TH32CS_SNAPPROCESS, TH32CS_SNAPTHREAD, THREADENTRY32,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectBasicProcessIdList,
    JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
    TerminateJobObject, JOBOBJECT_BASIC_PROCESS_ID_LIST, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows_sys::Win32::System::Threading::{
    CreateEventW, CreateMutexW, CreateProcessW, GetCurrentProcess, OpenProcess, OpenProcessToken,
    OpenThread, ReleaseMutex, ResumeThread, SetEvent, TerminateProcess, WaitForMultipleObjects,
    WaitForSingleObject, CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT,
    DETACHED_PROCESS, INFINITE, PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_TERMINATE, STARTUPINFOW, THREAD_SUSPEND_RESUME,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

use crate::daemon::logger::FileLogger;
use crate::daemon::sync::DirectoryChange;
use crate::error::{DaemonError, FastLspError, Result};
use crate::ipc::processes::collect_descendant_pids;
use crate::ipc::{is_sandbox_permission_error, user_scope_hash};

/// Returns the user-scoped Windows Named Pipe path: `\\.\pipe\fastlsp-<user-hash>`.
pub fn pipe_name() -> String {
    format!(r"\\.\pipe\fastlsp-{}", user_scope_hash())
}

/// RAII wrapper holding a Windows `SECURITY_DESCRIPTOR` allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
struct UserOnlySecurityDescriptor {
    sd: PSECURITY_DESCRIPTOR,
}

impl UserOnlySecurityDescriptor {
    /// Builds a DACL granting full access (`GA`) exclusively to the current user's SID:
    /// `D:P(A;;GA;;;<USER_SID>)`.
    fn current_user_only() -> Result<Self> {
        let sid_str = current_user_sid_string()?;
        let sddl = format!("D:P(A;;GA;;;{sid_str})");
        let wide: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();

        let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
        // SAFETY: `wide` is a valid NUL-terminated UTF-16 string and `sd` is a valid out pointer.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                ptr::null_mut(),
            )
        };
        if ok == 0 || sd.is_null() {
            return Err(FastLspError::Io(io::Error::last_os_error()));
        }

        Ok(Self { sd })
    }

    fn security_attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.sd,
            bInheritHandle: FALSE,
        }
    }
}

impl Drop for UserOnlySecurityDescriptor {
    fn drop(&mut self) {
        if !self.sd.is_null() {
            // SAFETY: `self.sd` was allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
            unsafe {
                LocalFree(self.sd);
            }
            self.sd = ptr::null_mut();
        }
    }
}

fn current_user_sid_string() -> Result<String> {
    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: Queries the current process access token with `TOKEN_QUERY`.
    let opened = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
    if opened == 0 || token.is_null() {
        return Err(FastLspError::Io(io::Error::last_os_error()));
    }

    let result = read_token_user_sid(token);
    // SAFETY: `token` is a valid handle returned by `OpenProcessToken`.
    unsafe {
        CloseHandle(token);
    }
    result
}

fn read_token_user_sid(token: HANDLE) -> Result<String> {
    let mut needed: u32 = 0;
    // SAFETY: First call queries required buffer size.
    unsafe {
        GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut needed);
    }
    if needed == 0 {
        return Err(FastLspError::Io(io::Error::last_os_error()));
    }

    let mut buffer = vec![0u8; needed as usize];
    // SAFETY: `buffer` has size `needed` bytes as requested by Windows.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            buffer.as_mut_ptr().cast::<c_void>(),
            needed,
            &mut needed,
        )
    };
    if ok == 0 {
        return Err(FastLspError::Io(io::Error::last_os_error()));
    }

    // SAFETY: `buffer` contains a valid `TOKEN_USER` structure populated by `GetTokenInformation`.
    let token_user = unsafe { &*(buffer.as_ptr().cast::<TOKEN_USER>()) };
    let mut sid_wide: *mut u16 = ptr::null_mut();
    // SAFETY: `token_user.User.Sid` is valid while `buffer` is alive.
    let converted = unsafe { ConvertSidToStringSidW(token_user.User.Sid, &mut sid_wide) };
    if converted == 0 || sid_wide.is_null() {
        return Err(FastLspError::Io(io::Error::last_os_error()));
    }

    // SAFETY: `sid_wide` is a NUL-terminated UTF-16 string allocated by Windows.
    let sid_string = unsafe {
        let mut len = 0usize;
        while *sid_wide.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(sid_wide, len);
        let s = String::from_utf16_lossy(slice);
        LocalFree(sid_wide.cast::<c_void>());
        s
    };

    Ok(sid_string)
}

/// Creates a Named Pipe server instance secured by a user-only DACL.
pub fn create_pipe_server(first_instance: bool) -> Result<NamedPipeServer> {
    create_pipe_server_at(&pipe_name(), first_instance)
}

fn create_pipe_server_at(name: &str, first_instance: bool) -> Result<NamedPipeServer> {
    let sd = UserOnlySecurityDescriptor::current_user_only()?;
    let mut sa = sd.security_attributes();

    let mut opts = ServerOptions::new();
    opts.first_pipe_instance(first_instance)
        .reject_remote_clients(true);

    // SAFETY: `sa` points to a valid `SECURITY_ATTRIBUTES` with a live `SECURITY_DESCRIPTOR`
    // for the duration of the synchronous `CreateNamedPipeW` call.
    let server = unsafe {
        opts.create_with_security_attributes_raw(name, (&mut sa as *mut SECURITY_ATTRIBUTES).cast())
    };

    match server {
        Ok(pipe) => Ok(pipe),
        Err(err) if is_sandbox_permission_error(&err) => {
            Err(FastLspError::SandboxFallback(err.to_string()))
        }
        Err(err) => Err(FastLspError::Io(err)),
    }
}

/// Connects a CLI shim client to the user-scoped Named Pipe, retrying briefly on `ERROR_PIPE_BUSY`.
pub async fn connect_pipe_client() -> Result<NamedPipeClient> {
    let name = pipe_name();
    for _ in 0..20 {
        match ClientOptions::new().open(&name) {
            Ok(client) => return Ok(client),
            Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                sleep(Duration::from_millis(25)).await;
            }
            Err(err) if is_sandbox_permission_error(&err) => {
                return Err(FastLspError::SandboxFallback(err.to_string()));
            }
            Err(err) => return Err(FastLspError::Io(err)),
        }
    }

    Err(DaemonError::PipeBusy(name).into())
}

/// Serializes daemon startup across all processes and concurrent requests of the user.
///
/// Windows ties a mutex to the thread that acquired it, whereas a task may continue on another
/// one after every `await`. A thread of its own therefore holds it until this guard is dropped.
pub struct StartupMutex {
    _release: std::sync::mpsc::Sender<()>,
}

impl StartupMutex {
    pub async fn acquire() -> Result<Self> {
        let (acquired, outcome) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        std::thread::Builder::new()
            .name("fastlsp-startup".to_string())
            .spawn(move || {
                let (mutex, result) = match NamedMutex::acquire() {
                    Ok(mutex) => (Some(mutex), Ok(())),
                    Err(err) => (None, Err(err)),
                };
                if acquired.send(result).is_ok() && mutex.is_some() {
                    // Returns once the guard, and with it the sender, is dropped.
                    let _ = released.recv();
                }
            })?;
        outcome
            .await
            .map_err(|_| io::Error::other("the startup lock thread ended"))??;
        Ok(Self { _release: release })
    }
}

/// Named Win32 mutex owned by the current thread.
struct NamedMutex {
    handle: HANDLE,
}

impl NamedMutex {
    fn acquire() -> Result<Self> {
        let mutex_name = format!("Local\\fastlsp-startup-{}", user_scope_hash());
        let wide: Vec<u16> = mutex_name
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        // SAFETY: `wide` is a valid NUL-terminated UTF-16 string.
        let handle = unsafe { CreateMutexW(ptr::null(), FALSE, wide.as_ptr()) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            let err = io::Error::last_os_error();
            if is_sandbox_permission_error(&err) {
                return Err(FastLspError::SandboxFallback(err.to_string()));
            }
            return Err(FastLspError::Io(err));
        }

        // SAFETY: `handle` is a valid mutex handle.
        unsafe {
            WaitForSingleObject(handle, INFINITE);
        }

        Ok(Self { handle })
    }
}

impl Drop for NamedMutex {
    fn drop(&mut self) {
        if !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE {
            // SAFETY: `self.handle` is owned by this RAII guard.
            unsafe {
                ReleaseMutex(self.handle);
                CloseHandle(self.handle);
            }
            self.handle = ptr::null_mut();
        }
    }
}

/// Win32 Job Object holding the processes of one language server.
///
/// It is configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, so they all end when the
/// daemon exits or crashes. Servers never share a job: launchers put their children into jobs
/// of their own, Windows nests those, and ending one server could then take others with it.
#[derive(Debug)]
pub struct ChildJobObject {
    handle: HANDLE,
}

// SAFETY: Job object handles are kernel objects safe to use across threads.
unsafe impl Send for ChildJobObject {}
// SAFETY: see above. No method changes the handle after creation.
unsafe impl Sync for ChildJobObject {}

impl ChildJobObject {
    pub fn create() -> Result<Self> {
        // SAFETY: Creates an unnamed Job Object with default security attributes.
        let handle = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(FastLspError::Io(io::Error::last_os_error()));
        }

        // SAFETY: Zero-initialized `JOBOBJECT_EXTENDED_LIMIT_INFORMATION` is valid for Win32.
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

        // SAFETY: `handle` is valid and `info` matches `JobObjectExtendedLimitInformation`.
        let ok = unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast::<c_void>(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            let err = io::Error::last_os_error();
            // SAFETY: Close handle before returning error.
            unsafe {
                CloseHandle(handle);
            }
            return Err(FastLspError::Io(err));
        }

        Ok(Self { handle })
    }

    /// Adds `child`, whose future descendants then belong to this job as well.
    fn assign(&self, child: &Child) -> io::Result<()> {
        let process = child
            .raw_handle()
            .ok_or_else(|| io::Error::other("the process has already exited"))?;
        // SAFETY: `child` keeps the process handle open, and it has all access rights.
        if unsafe { AssignProcessToJobObject(self.handle, process) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Ends every process of this job, including those in jobs nested into it.
    pub fn terminate(&self) {
        // SAFETY: `self.handle` is a valid job handle with all access rights.
        unsafe {
            TerminateJobObject(self.handle, 1);
        }
    }

    /// Returns the processes of this job, including those in jobs nested into it.
    pub fn process_ids(&self) -> Vec<u32> {
        // The list follows a header of two `u32`, which take the space of one ID on 64-bit
        // systems and of two on 32-bit ones.
        const HEADER: usize = size_of::<u64>() / size_of::<usize>();
        let mut capacity = 32;
        loop {
            let mut buffer = vec![0usize; HEADER + capacity];
            // SAFETY: `buffer` is writable for the given number of bytes and aligned for
            // `JOBOBJECT_BASIC_PROCESS_ID_LIST`, whose fields are at most pointer-sized.
            let ok = unsafe {
                QueryInformationJobObject(
                    self.handle,
                    JobObjectBasicProcessIdList,
                    buffer.as_mut_ptr().cast::<c_void>(),
                    (buffer.len() * size_of::<usize>()) as u32,
                    ptr::null_mut(),
                )
            };
            let too_small = ok == 0
                && io::Error::last_os_error().raw_os_error() == Some(ERROR_MORE_DATA as i32);
            if ok == 0 && !too_small {
                return Vec::new();
            }
            // SAFETY: the call above initialized the header, which fits into `buffer`.
            let header = unsafe { &*buffer.as_ptr().cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>() };
            if too_small {
                capacity = (capacity * 2).max(header.NumberOfAssignedProcesses as usize + 8);
                continue;
            }
            let listed = header.NumberOfProcessIdsInList as usize;
            return buffer[HEADER..]
                .iter()
                .take(listed)
                .map(|pid| *pid as u32)
                .collect();
        }
    }
}

impl Drop for ChildJobObject {
    fn drop(&mut self) {
        if !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE {
            // SAFETY: Closing the Job Object triggers `KILL_ON_JOB_CLOSE` for all assigned children.
            unsafe {
                CloseHandle(self.handle);
            }
            self.handle = ptr::null_mut();
        }
    }
}

/// Owned handle of a kernel object.
struct OwnedKernelHandle(HANDLE);

// SAFETY: handles of kernel objects belong to the process and can be used from any thread.
unsafe impl Send for OwnedKernelHandle {}
// SAFETY: see above. No method changes the handle.
unsafe impl Sync for OwnedKernelHandle {}

impl OwnedKernelHandle {
    /// Takes the result of a function that returns a handle or fails.
    fn new(handle: HANDLE) -> io::Result<Self> {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(handle))
    }

    fn new_event() -> io::Result<Self> {
        // SAFETY: creates an unnamed event that is reset by hand, with default security.
        Self::new(unsafe { CreateEventW(ptr::null(), TRUE, FALSE, ptr::null()) })
    }
}

impl Drop for OwnedKernelHandle {
    fn drop(&mut self) {
        // SAFETY: the handle is valid and only closed here.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

/// Size of each buffer for changes, the most that network drives support.
const WATCH_BUFFER_BYTES: usize = 64 * 1024;

/// Requests the changes in a directory one after the other.
struct DirectoryReader {
    directory: OwnedKernelHandle,
    completed: OwnedKernelHandle,
    /// Used by the system while a request is pending, so it must not move.
    overlapped: Box<OVERLAPPED>,
    /// One of them receives changes while the other one is evaluated.
    buffers: [Box<[u32]>; 2],
    current: usize,
    is_pending: bool,
}

impl DirectoryReader {
    fn open(root: &Path) -> io::Result<Self> {
        let wide: Vec<u16> = root.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: `wide` is a valid NUL-terminated UTF-16 string.
        let directory = OwnedKernelHandle::new(unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_LIST_DIRECTORY,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                ptr::null_mut(),
            )
        })?;
        let buffer = || vec![0u32; WATCH_BUFFER_BYTES / size_of::<u32>()].into_boxed_slice();
        Ok(Self {
            directory,
            completed: OwnedKernelHandle::new_event()?,
            // SAFETY: a zero-initialized `OVERLAPPED` is valid.
            overlapped: Box::new(unsafe { zeroed() }),
            buffers: [buffer(), buffer()],
            current: 0,
            is_pending: false,
        })
    }

    /// Requests the next changes. The first request also makes the system keep those that happen
    /// between two requests.
    fn start(&mut self) -> io::Result<()> {
        self.overlapped.hEvent = self.completed.0;
        // SAFETY: the buffer and `overlapped` are on the heap and stay there until the request
        // has ended, which `drop` waits for. The buffer is aligned to 32 bits as required.
        let started = unsafe {
            ReadDirectoryChangesW(
                self.directory.0,
                self.buffers[self.current].as_mut_ptr().cast::<c_void>(),
                WATCH_BUFFER_BYTES as u32,
                TRUE,
                FILE_NOTIFY_CHANGE_FILE_NAME
                    | FILE_NOTIFY_CHANGE_DIR_NAME
                    | FILE_NOTIFY_CHANGE_SIZE
                    | FILE_NOTIFY_CHANGE_LAST_WRITE
                    | FILE_NOTIFY_CHANGE_CREATION,
                ptr::null_mut(),
                &mut *self.overlapped,
                None,
            )
        };
        if started == 0 {
            return Err(io::Error::last_os_error());
        }
        self.is_pending = true;
        Ok(())
    }

    /// Waits for the end of the request and returns how many bytes it has written.
    fn finish(&mut self) -> io::Result<usize> {
        let mut written = 0;
        // SAFETY: `overlapped` belongs to a request for this handle that was started.
        let ok =
            unsafe { GetOverlappedResult(self.directory.0, &*self.overlapped, &mut written, TRUE) };
        self.is_pending = false;
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(written as usize)
    }

    /// Reports changes until `stop` is set or no more can be read.
    fn run(
        mut self,
        root: &Path,
        stop: &OwnedKernelHandle,
        mut on_change: impl FnMut(DirectoryChange),
    ) {
        loop {
            let events = [stop.0, self.completed.0];
            // SAFETY: both handles are valid for as long as this waits.
            let signaled = unsafe { WaitForMultipleObjects(2, events.as_ptr(), FALSE, INFINITE) };
            if signaled != WAIT_OBJECT_0 + 1 {
                return;
            }
            let written = self.finish();
            let evaluated = self.current;
            self.current = 1 - self.current;
            let is_over = written.is_err() || self.start().is_err();
            // Nothing is written if there were more changes than fit into the buffer.
            match written {
                Ok(written) if written > 0 => {
                    let words = &self.buffers[evaluated][..written.div_ceil(size_of::<u32>())];
                    parse_directory_changes(root, words, &mut on_change);
                }
                _ => on_change(DirectoryChange::Lost),
            }
            if is_over {
                on_change(DirectoryChange::Lost);
                return;
            }
        }
    }
}

impl Drop for DirectoryReader {
    fn drop(&mut self) {
        if self.is_pending {
            // SAFETY: cancels the request that `overlapped` belongs to.
            unsafe {
                CancelIoEx(self.directory.0, &*self.overlapped);
            }
            // The system may write to the buffer until then.
            let _ = self.finish();
        }
    }
}

/// Reports the entries of a list of `FILE_NOTIFY_INFORMATION`. Each consists of the offset of the
/// next one, the action, the length of the name in bytes, and the name.
fn parse_directory_changes(
    root: &Path,
    mut words: &[u32],
    on_change: &mut impl FnMut(DirectoryChange),
) {
    while let [next, action, name_bytes, name @ ..] = words {
        let name: Vec<u16> = name
            .iter()
            .flat_map(|word| [*word as u16, (*word >> 16) as u16])
            .take(*name_bytes as usize / size_of::<u16>())
            .collect();
        let path = root.join(OsString::from_wide(&name));
        match *action {
            FILE_ACTION_ADDED | FILE_ACTION_RENAMED_NEW_NAME => {
                on_change(DirectoryChange::Created(path));
            }
            FILE_ACTION_MODIFIED => on_change(DirectoryChange::Changed(path)),
            // Also reported for what was moved out of `root`.
            FILE_ACTION_REMOVED | FILE_ACTION_RENAMED_OLD_NAME => {
                on_change(DirectoryChange::Gone(path));
            }
            _ => {}
        }
        let next = *next as usize / size_of::<u32>();
        if next == 0 {
            return;
        }
        words = words.get(next..).unwrap_or_default();
    }
}

/// Reports changes in a directory and everything below it, on a thread of its own.
///
/// Windows drops all changes that do not fit into a buffer between two requests. In contrast to
/// version 7 of the `notify` crate, this says so.
pub struct DirectoryWatcher {
    stop: Arc<OwnedKernelHandle>,
}

impl DirectoryWatcher {
    /// Once this returns, no change goes unreported.
    pub fn watch(
        root: &Path,
        on_change: impl FnMut(DirectoryChange) + Send + 'static,
    ) -> io::Result<Self> {
        let stop = Arc::new(OwnedKernelHandle::new_event()?);
        let (started, outcome) = std::sync::mpsc::channel();
        let (root, stopped) = (root.to_path_buf(), Arc::clone(&stop));
        std::thread::Builder::new()
            .name("fastlsp-watcher".to_string())
            // Requests end with the thread that made them, so all of them are made here.
            .spawn(move || {
                let reader = DirectoryReader::open(&root).and_then(|mut reader| {
                    reader.start()?;
                    Ok(reader)
                });
                match reader {
                    Ok(reader) => {
                        let _ = started.send(Ok(()));
                        reader.run(&root, &stopped, on_change);
                    }
                    Err(err) => {
                        let _ = started.send(Err(err));
                    }
                }
            })?;
        outcome
            .recv()
            .map_err(|_| io::Error::other("the watcher thread ended"))??;
        Ok(Self { stop })
    }
}

impl Drop for DirectoryWatcher {
    fn drop(&mut self) {
        // SAFETY: the event handle is valid. The thread owns everything else.
        unsafe {
            SetEvent(self.stop.0);
        }
    }
}

/// Returns the size of the physical memory in bytes.
pub fn physical_memory_bytes() -> Option<u64> {
    // SAFETY: a zero-initialized `MEMORYSTATUSEX` is valid.
    let mut status: MEMORYSTATUSEX = unsafe { zeroed() };
    status.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: `status` is writable and has its size set.
    let ok = unsafe { GlobalMemoryStatusEx(&mut status) };
    (ok != 0).then_some(status.ullTotalPhys)
}

/// Starts `cmd` in a new job object of its own and without a console window.
///
/// The process is created suspended and only runs once it belongs to the job. Assigning a
/// running one is a race: it may already have exited, or have started children that would stay
/// outside. If there is a problem with the job, the process runs without it.
pub fn spawn_in_job(
    cmd: &mut Command,
    logger: &FileLogger,
) -> io::Result<(Child, Option<ChildJobObject>)> {
    let warn = |action: &str, err: &dyn std::fmt::Display| {
        logger.warn(
            "daemon:job",
            &format!("failed to {action} Job Object: {err}"),
        );
    };
    let job = ChildJobObject::create()
        .inspect_err(|err| warn("create", err))
        .ok();
    let Some(job) = job else {
        return Ok((cmd.creation_flags(CREATE_NO_WINDOW).spawn()?, None));
    };

    let mut child = cmd
        .creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED)
        .spawn()?;
    let assigned = job.assign(&child);
    if let Err(err) = resume_process(child.id().unwrap_or_default()) {
        // Nothing else would ever end a suspended process.
        let _ = child.start_kill();
        return Err(err);
    }
    match assigned {
        Ok(()) => Ok((child, Some(job))),
        Err(err) => {
            warn("assign language server to", &err);
            Ok((child, None))
        }
    }
}

/// Lets a process created with `CREATE_SUSPENDED` run.
///
/// The standard library does not give access to the handle of the main thread, so it is
/// looked up among the threads of the system.
fn resume_process(pid: u32) -> io::Result<()> {
    // SAFETY: Creates a read-only snapshot of all threads.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot.is_null() || snapshot == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let mut resumed = Err(io::Error::other("the process has no thread to resume"));
    // SAFETY: Zero-initialized `THREADENTRY32` with `dwSize` set to the struct size.
    let mut entry: THREADENTRY32 = unsafe { zeroed() };
    entry.dwSize = size_of::<THREADENTRY32>() as u32;
    // SAFETY: `snapshot` is valid and `entry.dwSize` is initialized.
    let mut found = unsafe { Thread32First(snapshot, &mut entry) } != 0;
    while found {
        if entry.th32OwnerProcessID == pid {
            resumed = resume_thread(entry.th32ThreadID);
            if resumed.is_err() {
                break;
            }
        }
        // SAFETY: Advances to the next thread entry of the snapshot.
        found = unsafe { Thread32Next(snapshot, &mut entry) } != 0;
    }
    // SAFETY: Closes the snapshot handle opened above.
    unsafe {
        CloseHandle(snapshot);
    }
    resumed
}

fn resume_thread(thread_id: u32) -> io::Result<()> {
    // SAFETY: Opens the thread with nothing but the right to resume it.
    let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, FALSE, thread_id) };
    if thread.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `thread` is a valid handle. Threads that are not suspended are not affected.
    let previous = unsafe { ResumeThread(thread) };
    let outcome = if previous == u32::MAX {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    };
    // SAFETY: Closes the thread handle opened above.
    unsafe {
        CloseHandle(thread);
    }
    outcome
}

/// Encodes variables the way `CreateProcessW` expects them: sorted and as `NAME=value` strings,
/// each of which ends with a NUL, as does the whole.
fn environment_block(mut vars: Vec<(OsString, OsString)>) -> Vec<u16> {
    vars.sort_by_key(|(name, _)| name.to_ascii_uppercase());
    let mut block = Vec::new();
    for (name, value) in &vars {
        block.extend(name.encode_wide());
        block.push(u16::from(b'='));
        block.extend(value.encode_wide());
        block.push(0);
    }
    // An empty environment also takes two NULs.
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    block
}

/// Spawns the background daemon completely detached with `bInheritHandles = FALSE`.
///
/// Avoiding handle inheritance guarantees that parent callers capturing `stdout`/`stderr`
/// (such as `fastlsp hook`, editors, or `Command::output()`) never hang waiting for the
/// long-lived background daemon to close inherited pipe descriptors.
pub fn spawn_detached_daemon(exe: &std::path::Path) -> Result<()> {
    let exe_str = exe.to_string_lossy();
    let app_wide: Vec<u16> = exe_str.encode_utf16().chain(std::iter::once(0)).collect();
    let cmdline = format!("\"{exe_str}\" daemon --foreground");
    let mut cmd_wide: Vec<u16> = cmdline.encode_utf16().chain(std::iter::once(0)).collect();

    let environment = environment_block(crate::environment::for_daemon());

    // SAFETY: Zero-initialized Win32 `STARTUPINFOW` with `cb` populated.
    let mut si: STARTUPINFOW = unsafe { zeroed() };
    si.cb = size_of::<STARTUPINFOW>() as u32;
    // SAFETY: Zero-initialized output `PROCESS_INFORMATION`.
    let mut pi: PROCESS_INFORMATION = unsafe { zeroed() };

    // SAFETY: `app_wide` and `cmd_wide` are NUL-terminated UTF-16 buffers; `bInheritHandles` is `FALSE`.
    // `environment` consists of NUL-terminated UTF-16 strings and ends with an empty one, as
    // `CREATE_UNICODE_ENVIRONMENT` requires.
    let ok = unsafe {
        CreateProcessW(
            app_wide.as_ptr(),
            cmd_wide.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            FALSE,
            DETACHED_PROCESS | CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
            environment.as_ptr().cast(),
            ptr::null(),
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        return Err(FastLspError::Io(io::Error::last_os_error()));
    }

    // SAFETY: Handles returned by `CreateProcessW` are owned by the caller and closed immediately.
    unsafe {
        if !pi.hThread.is_null() {
            CloseHandle(pi.hThread);
        }
        if !pi.hProcess.is_null() {
            CloseHandle(pi.hProcess);
        }
    }
    Ok(())
}

/// Queries the working-set memory (RSS equivalent) in bytes for `pid`.
pub fn process_rss_bytes(pid: u32) -> Option<u64> {
    // SAFETY: Opens process with minimal read-only query rights.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid) };
    if handle.is_null() {
        return None;
    }

    // SAFETY: Zero-initialized `PROCESS_MEMORY_COUNTERS` with `cb` set to struct size.
    let mut counters: PROCESS_MEMORY_COUNTERS = unsafe { zeroed() };
    counters.cb = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;

    // SAFETY: `handle` is valid and `counters` is properly sized.
    let ok = unsafe { GetProcessMemoryInfo(handle, &mut counters, counters.cb) };
    // SAFETY: Close process handle.
    unsafe {
        CloseHandle(handle);
    }

    if ok != 0 {
        Some(counters.WorkingSetSize as u64)
    } else {
        None
    }
}

/// Terminates `root_pid` and every transitive child process in its process tree so
/// wrapper shims (`rustup`, `node`, `cmd`) cannot leave orphaned language servers behind.
pub fn terminate_process_tree(root_pid: u32) {
    if root_pid == 0 {
        return;
    }

    let pairs = snapshot_process_parents();
    let descendants = collect_descendant_pids(root_pid, &pairs);

    for pid in descendants {
        terminate_single_pid(pid);
    }
    terminate_single_pid(root_pid);
}

/// Returns the `(pid, parent_pid)` pairs of all running processes.
pub fn snapshot_process_parents() -> Vec<(u32, u32)> {
    // SAFETY: Creates a read-only process snapshot via Win32 ToolHelp API.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot.is_null() || snapshot == INVALID_HANDLE_VALUE {
        return Vec::new();
    }

    let mut out = Vec::new();
    // SAFETY: Zero-initialized `PROCESSENTRY32W` with `dwSize` set to struct size.
    let mut entry: PROCESSENTRY32W = unsafe { zeroed() };
    entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;

    // SAFETY: `snapshot` is valid and `entry.dwSize` is initialized.
    if unsafe { Process32FirstW(snapshot, &mut entry) } != 0 {
        loop {
            out.push((entry.th32ProcessID, entry.th32ParentProcessID));
            // SAFETY: Advances to next process entry in the snapshot.
            if unsafe { Process32NextW(snapshot, &mut entry) } == 0 {
                break;
            }
        }
    }

    // SAFETY: Closes ToolHelp snapshot handle.
    unsafe {
        CloseHandle(snapshot);
    }
    out
}

fn terminate_single_pid(pid: u32) {
    // SAFETY: Opens process strictly with `PROCESS_TERMINATE` rights.
    let handle = unsafe { OpenProcess(PROCESS_TERMINATE, FALSE, pid) };
    if handle.is_null() {
        return;
    }
    // SAFETY: `handle` is a valid process handle with `PROCESS_TERMINATE`.
    unsafe {
        let _ = TerminateProcess(handle, 1);
        CloseHandle(handle);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn environment_blocks_are_sorted_and_terminated() {
        let block = |vars: &[(&str, &str)]| {
            let vars = vars.iter().map(|(name, value)| (name.into(), value.into()));
            String::from_utf16(&environment_block(vars.collect())).unwrap()
        };
        assert_eq!(
            block(&[("b", "é"), ("Path", ""), ("A", "x=y")]),
            "A=x=y\0b=é\0Path=\0\0"
        );
        assert_eq!(block(&[]), "\0\0");
    }

    /// Reads the access list back from Windows, as another program would find it.
    #[tokio::test]
    async fn only_the_current_user_may_open_the_pipe() {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Security::Authorization::{
            ConvertSecurityDescriptorToStringSecurityDescriptorW, ConvertStringSidToSidW,
            GetSecurityInfo, SE_KERNEL_OBJECT,
        };
        use windows_sys::Win32::Security::{EqualSid, DACL_SECURITY_INFORMATION, PSID};

        let name = format!(r"\\.\pipe\fastlsp-test-{}", std::process::id());
        let pipe = create_pipe_server_at(&name, true).unwrap();
        let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
        let mut text: *mut u16 = ptr::null_mut();
        let mut len = 0u32;
        // SAFETY: the pipe is open, and all out pointers are valid. Windows allocates `sd` and
        // `text`, which has `len` characters, and both are freed once.
        let access = unsafe {
            let failed = GetSecurityInfo(
                pipe.as_raw_handle(),
                SE_KERNEL_OBJECT,
                DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                &mut sd,
            );
            assert_eq!(failed, 0);
            let converted = ConvertSecurityDescriptorToStringSecurityDescriptorW(
                sd,
                SDDL_REVISION_1,
                DACL_SECURITY_INFORMATION,
                &mut text,
                &mut len,
            );
            assert_ne!(converted, 0, "{}", io::Error::last_os_error());
            let access = String::from_utf16_lossy(std::slice::from_raw_parts(text, len as usize));
            LocalFree(text.cast());
            LocalFree(sd);
            access
        };
        // One entry and nothing else; `FA` is what `GA` means for a pipe.
        let access = access.trim_end_matches('\0');
        let trustee = access
            .strip_prefix("D:P(A;;FA;;;")
            .and_then(|rest| rest.strip_suffix(')'))
            .unwrap_or_else(|| panic!("unexpected access list: {access}"));
        // Windows may abbreviate a SID, such as `LA` for the built-in Administrator, so compare
        // the accounts rather than their text. A second entry would not parse as a SID.
        let sid = |text: &str| {
            let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
            let mut sid: PSID = ptr::null_mut();
            // SAFETY: `wide` is nul-terminated and `sid` is a valid out pointer.
            let ok = unsafe { ConvertStringSidToSidW(wide.as_ptr(), &mut sid) };
            assert_ne!(ok, 0, "not an account: {text}");
            sid
        };
        let granted = sid(trustee);
        let current = sid(&current_user_sid_string().unwrap());
        // SAFETY: both SIDs are valid until they are freed, once each, right after.
        let same = unsafe {
            let same = EqualSid(granted, current) != 0;
            LocalFree(granted.cast());
            LocalFree(current.cast());
            same
        };
        assert!(same, "the pipe grants access to another account: {access}");
    }

    #[test]
    fn user_only_dacl_and_job_object_initialize() {
        let sd = UserOnlySecurityDescriptor::current_user_only().unwrap();
        let sa = sd.security_attributes();
        assert!(!sa.lpSecurityDescriptor.is_null());

        let job = ChildJobObject::create().unwrap();
        drop(job);

        let rss = process_rss_bytes(std::process::id()).unwrap();
        assert!(rss > 0);
    }

    #[tokio::test]
    async fn startup_mutex_is_released_whichever_thread_drops_it() {
        let first = StartupMutex::acquire().await.unwrap();
        let second = tokio::spawn(StartupMutex::acquire());
        sleep(Duration::from_millis(100)).await;
        assert!(!second.is_finished(), "the mutex is still held");
        std::thread::spawn(move || drop(first)).join().unwrap();
        let second = tokio::time::timeout(Duration::from_secs(30), second).await;
        assert!(second.unwrap().unwrap().is_ok());
    }

    /// Servers that exit at once used to make assigning them fail with `os error 5` or `87`.
    #[tokio::test]
    async fn every_process_joins_a_job_of_its_own_before_it_runs() {
        for _ in 0..20 {
            let mut cmd = Command::new("cmd.exe");
            cmd.args(["/d", "/c", "exit 7"]);
            let (mut child, job) = spawn_in_job(&mut cmd, &FileLogger::noop()).unwrap();
            assert!(job.is_some());
            let status = child.wait().await.unwrap();
            assert_eq!(
                status.code(),
                Some(7),
                "the process ran after being resumed"
            );
        }
    }

    #[tokio::test]
    async fn job_lists_more_processes_than_fit_at_first() {
        let job = ChildJobObject::create().unwrap();
        assert!(job.process_ids().is_empty());
        let mut children = Vec::new();
        for _ in 0..40 {
            let mut cmd = Command::new("cmd.exe");
            cmd.args(["/d", "/c", "pause"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .kill_on_drop(true);
            let child = cmd.spawn().unwrap();
            job.assign(&child).unwrap();
            children.push(child);
        }
        let listed = job.process_ids();
        for child in &children {
            assert!(listed.contains(&child.id().unwrap()));
        }
        job.terminate();
        for child in &mut children {
            child.wait().await.unwrap();
        }
        assert!(job.process_ids().is_empty());
    }
}
