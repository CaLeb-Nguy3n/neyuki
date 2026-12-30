//! Single-instance app coordination (`os.singleInstance`).
//!
//! The first process to call `os.singleInstance(appName, message?)` acquires a
//! per-user local endpoint (a Unix domain socket on Unix, a local named pipe on
//! Windows) and receives a handle whose `poll()` / `wait(timeout?)` methods
//! yield activations sent by later launches. A later process finds the endpoint
//! already live, forwards its `os.args()` and optional `message`, waits briefly
//! for the primary to enqueue it, and receives `nil`.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::vm::libs::args::{array, frozen, number, str_arg};
use crate::vm::libs::background;
use crate::vm::machine::VM;
use crate::vm::value::{Value, ValueView, VmTable};

use super::script_args;
use super::storage::check_app_name;

/// Maximum serialized activation payload (64 KiB).
const MAX_PAYLOAD: usize = 64 * 1024;

/// Maximum queued activations kept for one primary instance.
const MAX_QUEUE: usize = 64;

/// Timeout for local IPC handshakes so a hung peer cannot stall a launch.
const IO_TIMEOUT: Duration = Duration::from_secs(2);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Activation {
    message: Option<String>,
    args: Vec<String>,
}

/// Encodes an activation as `[body_len: u32][has_msg: u8][msg?][argc: u32][args...]`.
fn encode_activation(message: Option<&str>, args: &[String]) -> Result<Vec<u8>, String> {
    let mut body_len = 1usize;
    if let Some(msg) = message {
        body_len = body_len
            .checked_add(4)
            .and_then(|n| n.checked_add(msg.len()))
            .ok_or("singleInstance payload is too large")?;
    }
    body_len = body_len
        .checked_add(4)
        .ok_or("singleInstance payload is too large")?;
    for arg in args {
        body_len = body_len
            .checked_add(4)
            .and_then(|n| n.checked_add(arg.len()))
            .ok_or("singleInstance payload is too large")?;
    }
    if body_len > MAX_PAYLOAD {
        return Err("singleInstance payload is too large".to_string());
    }
    let mut out = Vec::with_capacity(4 + body_len);
    out.extend_from_slice(&(body_len as u32).to_le_bytes());
    match message {
        Some(msg) => {
            out.push(1);
            out.extend_from_slice(&(msg.len() as u32).to_le_bytes());
            out.extend_from_slice(msg.as_bytes());
        }
        None => out.push(0),
    }
    out.extend_from_slice(&(args.len() as u32).to_le_bytes());
    for arg in args {
        out.extend_from_slice(&(arg.len() as u32).to_le_bytes());
        out.extend_from_slice(arg.as_bytes());
    }
    Ok(out)
}

fn decode_activation(mut body: &[u8]) -> Option<Activation> {
    fn take_u8(cur: &mut &[u8]) -> Option<u8> {
        let (&first, rest) = cur.split_first()?;
        *cur = rest;
        Some(first)
    }

    fn take_u32(cur: &mut &[u8]) -> Option<u32> {
        let (head, rest) = cur.split_at_checked(4)?;
        *cur = rest;
        Some(u32::from_le_bytes(head.try_into().ok()?))
    }

    fn take_str(cur: &mut &[u8]) -> Option<String> {
        let len = take_u32(cur)? as usize;
        let (bytes, rest) = cur.split_at_checked(len)?;
        *cur = rest;
        String::from_utf8(bytes.to_vec()).ok()
    }

    let message = match take_u8(&mut body)? {
        0 => None,
        1 => Some(take_str(&mut body)?),
        _ => return None,
    };
    let argc = take_u32(&mut body)? as usize;
    if argc > body.len() / 4 {
        return None;
    }
    let mut args = Vec::with_capacity(argc);
    for _ in 0..argc {
        args.push(take_str(&mut body)?);
    }
    if !body.is_empty() {
        return None;
    }
    Some(Activation { message, args })
}

fn read_frame(reader: &mut impl Read) -> Option<Activation> {
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf).ok()?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > MAX_PAYLOAD {
        return None;
    }
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).ok()?;
    decode_activation(&body)
}

#[cfg(any(unix, windows))]
const ACK_FULL: u8 = 0;

#[cfg(any(unix, windows))]
const ACK_QUEUED: u8 = 1;

#[cfg(any(unix, windows))]
const ACK_CLOSING: u8 = 2;

#[cfg(any(unix, windows))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PushResult {
    Queued,
    Full,
    Closed,
}

#[cfg(any(unix, windows))]
impl PushResult {
    fn ack_byte(self) -> u8 {
        match self {
            Self::Queued => ACK_QUEUED,
            Self::Full => ACK_FULL,
            Self::Closed => ACK_CLOSING,
        }
    }
}

#[cfg(any(unix, windows))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AckOutcome {
    Delivered,
    Retry,
}

#[cfg(any(unix, windows))]
fn is_closing_io_err(err: &std::io::Error) -> bool {
    let by_kind = matches!(
        err.kind(),
        std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            // What macOS reports for a socket whose other end is gone.
            | std::io::ErrorKind::NotConnected
            | std::io::ErrorKind::UnexpectedEof
    );
    #[cfg(windows)]
    {
        by_kind || matches!(err.raw_os_error(), Some(109) | Some(232) | Some(233))
    }
    #[cfg(not(windows))]
    {
        by_kind
    }
}

#[cfg(any(unix, windows))]
fn check_ack(app_name: &str, reader: &mut impl Read) -> Result<AckOutcome, String> {
    let mut ack = [0u8; 1];
    match reader.read_exact(&mut ack) {
        Ok(()) if ack == [ACK_QUEUED] => Ok(AckOutcome::Delivered),
        Ok(()) if ack == [ACK_CLOSING] => Ok(AckOutcome::Retry),
        Ok(()) if ack == [ACK_FULL] => Err(signal_err(app_name, "instance queue is full")),
        Ok(()) => Err(signal_err(
            app_name,
            "invalid acknowledgement from instance",
        )),
        Err(e) if is_closing_io_err(&e) => Ok(AckOutcome::Retry),
        Err(e) => Err(signal_err(app_name, e)),
    }
}

#[derive(Default)]
struct QueueState {
    queue: VecDeque<Activation>,
    closed: bool,
}

struct Shared {
    state: Mutex<QueueState>,
    wake: Condvar,
    closed: AtomicBool,
}

impl Shared {
    #[cfg(any(unix, windows))]
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(QueueState::default()),
            wake: Condvar::new(),
            closed: AtomicBool::new(false),
        })
    }

    #[cfg(any(unix, windows))]
    fn push(&self, activation: Activation) -> PushResult {
        let mut state = lock(&self.state);
        if state.closed {
            return PushResult::Closed;
        }
        if state.queue.len() >= MAX_QUEUE {
            return PushResult::Full;
        }
        state.queue.push_back(activation);
        self.wake.notify_all();
        PushResult::Queued
    }
}

struct Instance {
    shared: Arc<Shared>,
    endpoint: platform::Endpoint,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Instance {
    fn poll(&self) -> Option<Activation> {
        let mut state = lock(&self.shared.state);
        if state.closed {
            return None;
        }
        state.queue.pop_front()
    }

    fn wait(&self, timeout: Option<Duration>) -> Option<Activation> {
        let deadline = timeout.map(|d| Instant::now() + d);
        let mut state = lock(&self.shared.state);
        loop {
            if let Some(activation) = state.queue.pop_front() {
                return Some(activation);
            }
            if state.closed {
                return None;
            }
            if let Some(deadline) = deadline {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return None;
                }
                state = self
                    .shared
                    .wake
                    .wait_timeout(state, left)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            } else {
                state = self
                    .shared
                    .wake
                    .wait(state)
                    .unwrap_or_else(|e| e.into_inner());
            }
        }
    }

    fn is_open(&self) -> bool {
        !self.shared.closed.load(Ordering::Acquire)
    }

    fn close(&self) {
        if self.shared.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        {
            let mut state = lock(&self.shared.state);
            state.closed = true;
            state.queue.clear();
            self.shared.wake.notify_all();
        }
        let joinable = self.endpoint.wake();
        let handle = lock(&self.thread).take();
        if joinable && let Some(handle) = handle {
            let _ = handle.join();
        }
        self.endpoint.cleanup();
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        self.close();
    }
}

fn lock_err(app: &str, err: impl std::fmt::Display) -> String {
    format!("cannot acquire single-instance lock for '{app}': {err}")
}

fn signal_err(app: &str, err: impl std::fmt::Display) -> String {
    format!("cannot signal running instance of '{app}': {err}")
}

type Acquired = (Arc<Shared>, platform::Endpoint, JoinHandle<()>);

// --- platform IPC -----------------------------------------------------------

#[cfg(unix)]
mod platform {
    use std::ffi::c_void;
    use std::fs::{File, OpenOptions};
    use std::io::{ErrorKind, Write};
    use std::net::Shutdown;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use super::{
        AckOutcome, Acquired, IO_TIMEOUT, Shared, check_ack, fnv1a_64, is_closing_io_err, lock,
        lock_err, read_frame, signal_err,
    };

    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;
    const POLLIN: i16 = 0x0001;
    const ACCEPT_BACKOFF_MS: i32 = 50;
    #[cfg(test)]
    const F_GETFD: i32 = 1;
    const F_SETFD: i32 = 2;
    const FD_CLOEXEC: i32 = 1;

    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    type NfdsT = u32;

    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    )))]
    type NfdsT = usize;

    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }

    unsafe extern "C" {
        fn geteuid() -> u32;
        fn flock(fd: i32, operation: i32) -> i32;
        fn pipe(fds: *mut i32) -> i32;
        fn poll(fds: *mut PollFd, nfds: NfdsT, timeout: i32) -> i32;
        fn write(fd: i32, buf: *const c_void, count: usize) -> isize;
        fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    }

    fn current_uid() -> u32 {
        // SAFETY: `geteuid` has no preconditions and always succeeds.
        unsafe { geteuid() }
    }

    fn endpoint_paths(app_name: &str, uid: u32) -> (PathBuf, PathBuf) {
        let hash = fnv1a_64(app_name.as_bytes());
        let stem = format!("neyuki-si-{uid}-{hash:016x}");
        let sock_name = format!("{stem}.sock");
        let lock_name = format!("{stem}.lock");
        if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR")
            && dir.starts_with('/')
            && Path::new(&dir).is_dir()
        {
            let sock = Path::new(&dir).join(&sock_name);
            if sock.as_os_str().len() < 100 {
                return (sock, Path::new(&dir).join(&lock_name));
            }
        }
        let temp_dir = std::env::temp_dir();
        let sock = temp_dir.join(&sock_name);
        if sock.as_os_str().len() < 100 {
            return (sock, temp_dir.join(&lock_name));
        }
        let base = Path::new("/tmp");
        (base.join(&sock_name), base.join(&lock_name))
    }

    pub(super) fn endpoint_name(app_name: &str) -> String {
        let (sock, _) = endpoint_paths(app_name, current_uid());
        sock.to_string_lossy().into_owned()
    }

    fn create_wake_pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
        let mut fds = [-1i32; 2];
        // SAFETY: `fds` points to a 2-element `i32` array.
        if unsafe { pipe(fds.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `pipe` succeeded and returned two newly opened file descriptors.
        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        // SAFETY: `pipe` succeeded and returned two newly opened file descriptors.
        let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        // SAFETY: Both descriptors are valid; `F_SETFD` takes a single `c_int` flag.
        unsafe {
            let _ = fcntl(read_fd.as_raw_fd(), F_SETFD, FD_CLOEXEC);
            let _ = fcntl(write_fd.as_raw_fd(), F_SETFD, FD_CLOEXEC);
        }
        Ok((read_fd, write_fd))
    }

    fn open_lock_file(lock_path: &Path, uid: u32, app_name: &str) -> Result<File, String> {
        match std::fs::symlink_metadata(lock_path) {
            Ok(meta) => {
                if meta.uid() != uid || !meta.file_type().is_file() {
                    return Err(lock_err(
                        app_name,
                        "lock path is owned by another user or is not a regular file",
                    ));
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(lock_err(app_name, err)),
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .open(lock_path)
            .map_err(|err| lock_err(app_name, err))?;
        let meta = std::fs::symlink_metadata(lock_path).map_err(|err| lock_err(app_name, err))?;
        let fmeta = file.metadata().map_err(|err| lock_err(app_name, err))?;
        if meta.uid() != uid
            || !meta.file_type().is_file()
            || fmeta.uid() != uid
            || !fmeta.file_type().is_file()
            || fmeta.dev() != meta.dev()
            || fmeta.ino() != meta.ino()
        {
            return Err(lock_err(
                app_name,
                "lock path is owned by another user or is not a regular file",
            ));
        }
        let perms = std::fs::Permissions::from_mode(0o600);
        let _ = file.set_permissions(perms);
        Ok(file)
    }

    enum FlockResult {
        Acquired,
        Contended,
    }

    fn try_flock(file: &File) -> std::io::Result<FlockResult> {
        loop {
            // SAFETY: `file` is an open file descriptor and `LOCK_EX | LOCK_NB`
            // is a valid non-blocking exclusive flock operation.
            let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) };
            if rc == 0 {
                return Ok(FlockResult::Acquired);
            }
            let err = std::io::Error::last_os_error();
            match err.kind() {
                ErrorKind::Interrupted => continue,
                ErrorKind::WouldBlock => return Ok(FlockResult::Contended),
                _ => return Err(err),
            }
        }
    }

    pub(super) struct Endpoint {
        sock_path: PathBuf,
        inode: Option<(u64, u64)>,
        wake_write: OwnedFd,
        lock_file: Mutex<Option<File>>,
    }

    impl Endpoint {
        pub(super) fn wake(&self) -> bool {
            let byte = [1u8];
            loop {
                // SAFETY: `wake_write` is an open pipe fd and `byte` is valid for 1 byte.
                let n = unsafe { write(self.wake_write.as_raw_fd(), byte.as_ptr().cast(), 1) };
                if n >= 0 || std::io::Error::last_os_error().kind() != ErrorKind::Interrupted {
                    return true;
                }
            }
        }

        pub(super) fn cleanup(&self) {
            let should_remove = match self.inode {
                Some((dev, ino)) => match std::fs::symlink_metadata(&self.sock_path) {
                    Ok(meta) => meta.dev() == dev && meta.ino() == ino,
                    Err(_) => false,
                },
                None => true,
            };
            if should_remove {
                let _ = std::fs::remove_file(&self.sock_path);
            }
            // Release the exclusive flock only after the listener is stopped and
            // the socket path has been cleaned up. Never unlink the `.lock` file.
            lock(&self.lock_file).take();
        }
    }

    fn wait_backoff(wake_read: &OwnedFd, shared: &Shared) -> bool {
        if shared.closed.load(Ordering::Acquire) {
            return true;
        }
        let mut wake = PollFd {
            fd: wake_read.as_raw_fd(),
            events: POLLIN,
            revents: 0,
        };
        // SAFETY: `wake` holds one valid open pipe fd for the call duration.
        let ready = unsafe { poll(&mut wake, 1, ACCEPT_BACKOFF_MS) };
        if ready > 0 && wake.revents != 0 {
            return true;
        }
        shared.closed.load(Ordering::Acquire)
    }

    fn accept_loop(listener: UnixListener, wake_read: OwnedFd, shared: Arc<Shared>) {
        accept_loop_with(listener, wake_read, shared, |l| l.accept().map(|(s, _)| s));
    }

    fn accept_loop_with<F>(
        listener: UnixListener,
        wake_read: OwnedFd,
        shared: Arc<Shared>,
        mut accept_fn: F,
    ) where
        F: FnMut(&UnixListener) -> std::io::Result<UnixStream>,
    {
        let mut fds = [
            PollFd {
                fd: listener.as_raw_fd(),
                events: POLLIN,
                revents: 0,
            },
            PollFd {
                fd: wake_read.as_raw_fd(),
                events: POLLIN,
                revents: 0,
            },
        ];
        loop {
            if shared.closed.load(Ordering::Acquire) {
                break;
            }
            fds[0].revents = 0;
            fds[1].revents = 0;
            // SAFETY: `fds` holds two valid open file descriptors for the call duration.
            let ready = unsafe { poll(fds.as_mut_ptr(), 2, -1) };
            if ready < 0 {
                if std::io::Error::last_os_error().kind() == ErrorKind::Interrupted {
                    continue;
                }
                if wait_backoff(&wake_read, &shared) {
                    break;
                }
                continue;
            }
            if shared.closed.load(Ordering::Acquire) || fds[1].revents != 0 {
                break;
            }
            if fds[0].revents != 0 {
                loop {
                    if shared.closed.load(Ordering::Acquire) {
                        return;
                    }
                    match accept_fn(&listener) {
                        Ok(mut stream) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
                            let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
                            if let Some(activation) = read_frame(&mut stream) {
                                let ack = [shared.push(activation).ack_byte()];
                                let _ = stream.write_all(&ack);
                                let _ = stream.flush();
                            }
                        }
                        Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                        Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                        Err(_) => {
                            if wait_backoff(&wake_read, &shared) {
                                return;
                            }
                            break;
                        }
                    }
                }
            }
        }
    }

    #[cfg(test)]
    pub(super) fn create_wake_pipe_for_test() -> std::io::Result<(OwnedFd, OwnedFd)> {
        create_wake_pipe()
    }

    #[cfg(test)]
    pub(super) fn wake_fd_for_test(fd: &OwnedFd) {
        let byte = [1u8];
        loop {
            // SAFETY: `fd` is an open pipe fd and `byte` is valid for 1 byte.
            let n = unsafe { write(fd.as_raw_fd(), byte.as_ptr().cast(), 1) };
            if n >= 0 || std::io::Error::last_os_error().kind() != ErrorKind::Interrupted {
                return;
            }
        }
    }

    #[cfg(test)]
    pub(super) fn is_cloexec_for_test(fd: &OwnedFd) -> bool {
        // SAFETY: `fd` is a valid open file descriptor.
        let flags = unsafe { fcntl(fd.as_raw_fd(), F_GETFD) };
        flags >= 0 && (flags & FD_CLOEXEC) != 0
    }

    #[cfg(test)]
    pub(super) fn run_accept_loop_for_test<F>(
        listener: UnixListener,
        wake_read: OwnedFd,
        shared: Arc<Shared>,
        accept_fn: F,
    ) where
        F: FnMut(&UnixListener) -> std::io::Result<UnixStream>,
    {
        accept_loop_with(listener, wake_read, shared, accept_fn);
    }

    pub(super) fn acquire_or_signal(
        app_name: &str,
        frame: &[u8],
    ) -> Result<Option<Acquired>, String> {
        let uid = current_uid();
        let (sock_path, lock_path) = endpoint_paths(app_name, uid);
        let lock_file = open_lock_file(&lock_path, uid, app_name)?;
        let deadline = Instant::now() + IO_TIMEOUT;

        loop {
            match try_flock(&lock_file).map_err(|err| lock_err(app_name, err))? {
                FlockResult::Acquired => {
                    match std::fs::symlink_metadata(&sock_path) {
                        Ok(meta) => {
                            if meta.uid() != uid || !meta.file_type().is_socket() {
                                return Err(lock_err(
                                    app_name,
                                    "endpoint path is owned by another user or is not a socket",
                                ));
                            }
                            if let Err(err) = std::fs::remove_file(&sock_path)
                                && err.kind() != ErrorKind::NotFound
                            {
                                return Err(lock_err(app_name, err));
                            }
                        }
                        Err(err) if err.kind() == ErrorKind::NotFound => {}
                        Err(err) => return Err(lock_err(app_name, err)),
                    }
                    let listener =
                        UnixListener::bind(&sock_path).map_err(|err| lock_err(app_name, err))?;
                    let perms = std::fs::Permissions::from_mode(0o600);
                    let _ = std::fs::set_permissions(&sock_path, perms);
                    listener.set_nonblocking(true).map_err(|err| {
                        let _ = std::fs::remove_file(&sock_path);
                        lock_err(app_name, err)
                    })?;
                    let inode = std::fs::symlink_metadata(&sock_path)
                        .ok()
                        .map(|m| (m.dev(), m.ino()));
                    let (wake_read, wake_write) = create_wake_pipe().map_err(|err| {
                        let _ = std::fs::remove_file(&sock_path);
                        lock_err(app_name, err)
                    })?;
                    let shared = Shared::new();
                    let bg = shared.clone();
                    let handle = std::thread::Builder::new()
                        .name("neyuki-single-instance".to_string())
                        .spawn(move || accept_loop(listener, wake_read, bg))
                        .map_err(|err| {
                            let _ = std::fs::remove_file(&sock_path);
                            format!("cannot start single-instance listener: {}", err)
                        })?;
                    let endpoint = Endpoint {
                        sock_path,
                        inode,
                        wake_write,
                        lock_file: Mutex::new(Some(lock_file)),
                    };
                    return Ok(Some((shared, endpoint, handle)));
                }
                FlockResult::Contended => {
                    match std::fs::symlink_metadata(&sock_path) {
                        Ok(meta) => {
                            if meta.uid() != uid || !meta.file_type().is_socket() {
                                return Err(lock_err(
                                    app_name,
                                    "endpoint path is owned by another user or is not a socket",
                                ));
                            }
                            match UnixStream::connect(&sock_path) {
                                Ok(mut stream) => {
                                    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
                                    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
                                    if let Err(e) = stream.write_all(frame) {
                                        if !is_closing_io_err(&e) {
                                            return Err(signal_err(app_name, e));
                                        }
                                    } else {
                                        let _ = stream.flush();
                                        let _ = stream.shutdown(Shutdown::Write);
                                        if check_ack(app_name, &mut stream)?
                                            == AckOutcome::Delivered
                                        {
                                            return Ok(None);
                                        }
                                    }
                                }
                                Err(e)
                                    if matches!(
                                        e.kind(),
                                        ErrorKind::ConnectionRefused
                                            | ErrorKind::NotFound
                                            | ErrorKind::WouldBlock
                                            | ErrorKind::ConnectionReset
                                            | ErrorKind::ConnectionAborted
                                    ) => {}
                                Err(e) => return Err(signal_err(app_name, e)),
                            }
                        }
                        Err(e) if e.kind() == ErrorKind::NotFound => {}
                        Err(e) => return Err(lock_err(app_name, e)),
                    }
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Err(lock_err(app_name, "endpoint busy"));
                    }
                    std::thread::sleep(left.min(Duration::from_millis(5)));
                }
            }
        }
    }
}

#[cfg(windows)]
mod platform {
    use std::ffi::c_void;
    use std::io::{ErrorKind, Read, Write};
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    use super::{
        AckOutcome, Acquired, IO_TIMEOUT, MAX_PAYLOAD, Shared, check_ack, fnv1a_64,
        is_closing_io_err, lock_err, read_frame, signal_err,
    };

    const INVALID_HANDLE_VALUE: *mut c_void = -1isize as *mut c_void;
    const PIPE_ACCESS_DUPLEX: u32 = 0x0000_0003;
    const FILE_FLAG_FIRST_PIPE_INSTANCE: u32 = 0x0008_0000;
    const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
    const PIPE_REJECT_REMOTE_CLIENTS: u32 = 0x0000_0008;
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const OPEN_EXISTING: u32 = 3;
    const ERROR_FILE_NOT_FOUND: i32 = 2;
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_BROKEN_PIPE: i32 = 109;
    const ERROR_PIPE_BUSY: i32 = 231;
    const ERROR_NO_DATA: i32 = 232;
    const ERROR_PIPE_NOT_CONNECTED: i32 = 233;
    const ERROR_PIPE_CONNECTED: i32 = 535;
    const ERROR_IO_PENDING: i32 = 997;
    const WAIT_OBJECT_0: u32 = 0;
    const WAIT_TIMEOUT: u32 = 0x0000_0102;
    const INFINITE: u32 = 0xFFFF_FFFF;
    const PIPE_IN_BUFFER: u32 = (MAX_PAYLOAD + 4) as u32;
    const PIPE_OUT_BUFFER: u32 = 4096;

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        event: *mut c_void,
    }

    impl Overlapped {
        fn new(event: &PipeHandle) -> Self {
            Self {
                internal: 0,
                internal_high: 0,
                offset: 0,
                offset_high: 0,
                event: event.0,
            }
        }
    }

    unsafe extern "system" {
        fn CreateNamedPipeW(
            name: *const u16,
            open_mode: u32,
            pipe_mode: u32,
            max_instances: u32,
            out_buffer_size: u32,
            in_buffer_size: u32,
            default_timeout: u32,
            security_attributes: *const c_void,
        ) -> *mut c_void;
        fn ConnectNamedPipe(pipe: *mut c_void, overlapped: *mut Overlapped) -> i32;
        fn DisconnectNamedPipe(pipe: *mut c_void) -> i32;
        fn CreateFileW(
            file_name: *const u16,
            desired_access: u32,
            share_mode: u32,
            security_attributes: *const c_void,
            creation_disposition: u32,
            flags_and_attributes: u32,
            template_file: *mut c_void,
        ) -> *mut c_void;
        fn WaitNamedPipeW(pipe_name: *const u16, timeout: u32) -> i32;
        fn ReadFile(
            file: *mut c_void,
            buffer: *mut c_void,
            bytes_to_read: u32,
            bytes_read: *mut u32,
            overlapped: *mut Overlapped,
        ) -> i32;
        fn WriteFile(
            file: *mut c_void,
            buffer: *const c_void,
            bytes_to_write: u32,
            bytes_written: *mut u32,
            overlapped: *mut Overlapped,
        ) -> i32;
        fn CreateEventW(
            event_attributes: *const c_void,
            manual_reset: i32,
            initial_state: i32,
            name: *const u16,
        ) -> *mut c_void;
        fn SetEvent(event: *mut c_void) -> i32;
        fn ResetEvent(event: *mut c_void) -> i32;
        fn WaitForSingleObject(handle: *mut c_void, milliseconds: u32) -> u32;
        fn WaitForMultipleObjects(
            count: u32,
            handles: *const *mut c_void,
            wait_all: i32,
            milliseconds: u32,
        ) -> u32;
        fn GetOverlappedResult(
            file: *mut c_void,
            overlapped: *mut Overlapped,
            number_of_bytes_transferred: *mut u32,
            wait: i32,
        ) -> i32;
        fn CancelIoEx(file: *mut c_void, overlapped: *mut Overlapped) -> i32;
        fn CloseHandle(object: *mut c_void) -> i32;
    }

    struct PipeHandle(*mut c_void);

    // SAFETY: Win32 named pipe and event handles are not thread-affine.
    unsafe impl Send for PipeHandle {}
    // SAFETY: Event handles used across threads (`SetEvent` / `WaitForMultipleObjects`)
    // are synchronized by the Windows kernel.
    unsafe impl Sync for PipeHandle {}

    impl Drop for PipeHandle {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                // SAFETY: `self.0` is an open handle owned exclusively by this guard.
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    fn create_manual_event() -> std::io::Result<PipeHandle> {
        // SAFETY: Passing null attributes and null name creates an unnamed
        // manual-reset event initialized to non-signaled.
        let raw = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if raw.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        Ok(PipeHandle(raw))
    }

    struct OverlappedPipe<'a> {
        pipe: &'a PipeHandle,
        io_event: &'a PipeHandle,
        deadline: Instant,
        stop: Option<&'a PipeHandle>,
    }

    impl OverlappedPipe<'_> {
        fn wait_overlapped(&self, overlapped: &mut Overlapped) -> std::io::Result<u32> {
            let left = self.deadline.saturating_duration_since(Instant::now());
            let timeout_ms = if left.is_zero() {
                0
            } else {
                u32::try_from(left.as_millis())
                    .unwrap_or(u32::MAX - 1)
                    .clamp(1, u32::MAX - 1)
            };
            if let Some(stop) = self.stop {
                let handles = [stop.0, self.io_event.0];
                // SAFETY: Both handles are open Win32 event handles for the call duration.
                let wait = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, timeout_ms) };
                if wait != WAIT_OBJECT_0 + 1 {
                    // SAFETY: Cancel pending I/O and wait until the kernel finishes
                    // touching `overlapped` and the caller's buffer before returning.
                    unsafe {
                        CancelIoEx(self.pipe.0, overlapped);
                        let mut transferred = 0u32;
                        GetOverlappedResult(self.pipe.0, overlapped, &mut transferred, 1);
                    }
                    let kind = if wait == WAIT_OBJECT_0 {
                        ErrorKind::Interrupted
                    } else if wait == WAIT_TIMEOUT {
                        ErrorKind::TimedOut
                    } else {
                        ErrorKind::Other
                    };
                    return Err(std::io::Error::new(kind, "pipe I/O timed out or canceled"));
                }
            } else {
                // SAFETY: `self.io_event.0` is a valid open Win32 event handle.
                let wait = unsafe { WaitForSingleObject(self.io_event.0, timeout_ms) };
                if wait != WAIT_OBJECT_0 {
                    // SAFETY: Cancel pending I/O and wait until the kernel finishes
                    // touching `overlapped` and the caller's buffer before returning.
                    unsafe {
                        CancelIoEx(self.pipe.0, overlapped);
                        let mut transferred = 0u32;
                        GetOverlappedResult(self.pipe.0, overlapped, &mut transferred, 1);
                    }
                    let kind = if wait == WAIT_TIMEOUT {
                        ErrorKind::TimedOut
                    } else {
                        ErrorKind::Other
                    };
                    return Err(std::io::Error::new(kind, "pipe I/O timed out"));
                }
            }
            let mut transferred = 0u32;
            // SAFETY: `self.pipe.0` is open and `self.io_event` signaled completion.
            let ok = unsafe { GetOverlappedResult(self.pipe.0, overlapped, &mut transferred, 1) };
            if ok == 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(transferred)
        }
    }

    impl Read for OverlappedPipe<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            if Instant::now() >= self.deadline {
                return Err(std::io::Error::new(
                    ErrorKind::TimedOut,
                    "pipe read timed out",
                ));
            }
            // SAFETY: `self.io_event.0` is an open manual-reset event handle.
            unsafe {
                ResetEvent(self.io_event.0);
            }
            let len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
            let mut overlapped = Overlapped::new(self.io_event);
            // SAFETY: `self.pipe.0` is an open overlapped pipe handle, `buf` is valid
            // for `len` bytes, and `overlapped` lives until completion or cancellation.
            let ok = unsafe {
                ReadFile(
                    self.pipe.0,
                    buf.as_mut_ptr().cast(),
                    len,
                    std::ptr::null_mut(),
                    &mut overlapped,
                )
            };
            let transferred = if ok != 0 {
                let mut read = 0u32;
                // SAFETY: `self.pipe.0` is open and `ReadFile` completed synchronously.
                let res =
                    unsafe { GetOverlappedResult(self.pipe.0, &mut overlapped, &mut read, 1) };
                if res == 0 {
                    let err = std::io::Error::last_os_error();
                    if err.raw_os_error() == Some(ERROR_BROKEN_PIPE) {
                        return Ok(0);
                    }
                    return Err(err);
                }
                read
            } else {
                let err = std::io::Error::last_os_error();
                match err.raw_os_error() {
                    Some(ERROR_IO_PENDING) => match self.wait_overlapped(&mut overlapped) {
                        Ok(n) => n,
                        Err(e) if e.raw_os_error() == Some(ERROR_BROKEN_PIPE) => return Ok(0),
                        Err(e) => return Err(e),
                    },
                    Some(ERROR_BROKEN_PIPE) => return Ok(0),
                    _ => return Err(err),
                }
            };
            Ok(transferred as usize)
        }
    }

    impl Write for OverlappedPipe<'_> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            if Instant::now() >= self.deadline {
                return Err(std::io::Error::new(
                    ErrorKind::TimedOut,
                    "pipe write timed out",
                ));
            }
            // SAFETY: `self.io_event.0` is an open manual-reset event handle.
            unsafe {
                ResetEvent(self.io_event.0);
            }
            let len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
            let mut overlapped = Overlapped::new(self.io_event);
            // SAFETY: `self.pipe.0` is an open overlapped pipe handle, `buf` is valid
            // for `len` bytes, and `overlapped` lives until completion or cancellation.
            let ok = unsafe {
                WriteFile(
                    self.pipe.0,
                    buf.as_ptr().cast(),
                    len,
                    std::ptr::null_mut(),
                    &mut overlapped,
                )
            };
            let transferred = if ok != 0 {
                let mut written = 0u32;
                // SAFETY: `self.pipe.0` is open and `WriteFile` completed synchronously.
                let res =
                    unsafe { GetOverlappedResult(self.pipe.0, &mut overlapped, &mut written, 1) };
                if res == 0 {
                    return Err(std::io::Error::last_os_error());
                }
                written
            } else {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(ERROR_IO_PENDING) {
                    self.wait_overlapped(&mut overlapped)?
                } else {
                    return Err(err);
                }
            };
            Ok(transferred as usize)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    pub(super) fn endpoint_name(app_name: &str) -> String {
        let user = std::env::var("USERNAME")
            .ok()
            .filter(|s| !s.is_empty())
            .map(|u| {
                let domain = std::env::var("USERDOMAIN").unwrap_or_default();
                format!("{domain}\\{u}")
            })
            .or_else(|| std::env::var("USERPROFILE").ok())
            .unwrap_or_default();
        let user_hash = fnv1a_64(user.as_bytes());
        let app_hash = fnv1a_64(app_name.as_bytes());
        format!(r"\\.\pipe\neyuki-si-{user_hash:016x}-{app_hash:016x}")
    }

    fn pipe_wide_name(app_name: &str) -> Vec<u16> {
        endpoint_name(app_name)
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect()
    }

    fn open_client_pipe(wide: &[u16], deadline: Instant) -> std::io::Result<PipeHandle> {
        let timeout_ms = IO_TIMEOUT.as_millis() as u32;
        loop {
            // SAFETY: `wide` is NUL-terminated UTF-16.
            let raw = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED,
                    std::ptr::null_mut(),
                )
            };
            if raw != INVALID_HANDLE_VALUE {
                return Ok(PipeHandle(raw));
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_PIPE_BUSY) {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(err);
                }
                let wait = (left.as_millis() as u32).clamp(1, timeout_ms);
                // SAFETY: `wide` is NUL-terminated UTF-16.
                let _ = unsafe { WaitNamedPipeW(wide.as_ptr(), wait) };
                continue;
            }
            return Err(err);
        }
    }

    pub(super) struct Endpoint {
        stop_event: Arc<PipeHandle>,
    }

    impl Endpoint {
        pub(super) fn wake(&self) -> bool {
            // SAFETY: `stop_event.0` is an open Win32 event handle.
            unsafe {
                SetEvent(self.stop_event.0);
            }
            true
        }

        pub(super) fn cleanup(&self) {}
    }

    fn accept_loop(
        pipe: PipeHandle,
        connect_event: PipeHandle,
        io_event: PipeHandle,
        stop_event: Arc<PipeHandle>,
        shared: Arc<Shared>,
    ) {
        while !shared.closed.load(Ordering::Acquire) {
            // SAFETY: `connect_event.0` is an open manual-reset event handle.
            unsafe {
                ResetEvent(connect_event.0);
            }
            let mut overlapped = Overlapped::new(&connect_event);
            // SAFETY: `pipe.0` is an open overlapped server pipe and `overlapped`
            // remains live on the stack until the operation completes or is canceled.
            let ok = unsafe { ConnectNamedPipe(pipe.0, &mut overlapped) };
            let connected = if ok != 0 {
                true
            } else {
                match std::io::Error::last_os_error().raw_os_error() {
                    Some(ERROR_PIPE_CONNECTED) => true,
                    Some(ERROR_IO_PENDING) => {
                        let handles = [stop_event.0, connect_event.0];
                        // SAFETY: Both handles are open Win32 event handles.
                        let wait =
                            unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
                        if wait == WAIT_OBJECT_0 + 1 {
                            let mut transferred = 0u32;
                            // SAFETY: `pipe.0` is open and `connect_event` signaled.
                            unsafe {
                                GetOverlappedResult(pipe.0, &mut overlapped, &mut transferred, 1)
                                    != 0
                            }
                        } else {
                            // SAFETY: Cancel pending connect and wait for kernel completion
                            // before `overlapped` goes out of scope.
                            unsafe {
                                CancelIoEx(pipe.0, &mut overlapped);
                                let mut transferred = 0u32;
                                GetOverlappedResult(pipe.0, &mut overlapped, &mut transferred, 1);
                            }
                            if wait == WAIT_OBJECT_0 || shared.closed.load(Ordering::Acquire) {
                                break;
                            }
                            false
                        }
                    }
                    _ => false,
                }
            };
            if !connected {
                if shared.closed.load(Ordering::Acquire) {
                    break;
                }
                // A client may have connected and closed before `ConnectNamedPipe`,
                // leaving the pipe in an `ERROR_NO_DATA` state until disconnected.
                // SAFETY: `pipe.0` is an open server named pipe handle.
                unsafe {
                    DisconnectNamedPipe(pipe.0);
                }
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            if !shared.closed.load(Ordering::Acquire) {
                let mut io = OverlappedPipe {
                    pipe: &pipe,
                    io_event: &io_event,
                    deadline: Instant::now() + IO_TIMEOUT,
                    stop: Some(&stop_event),
                };
                if let Some(activation) = read_frame(&mut io) {
                    let ack = [shared.push(activation).ack_byte()];
                    if io.write_all(&ack).is_ok() {
                        let mut eof = [0u8; 1];
                        let _ = io.read(&mut eof);
                    }
                }
            }
            // SAFETY: `pipe.0` is connected and still open.
            unsafe {
                DisconnectNamedPipe(pipe.0);
            }
        }
    }

    pub(super) fn acquire_or_signal(
        app_name: &str,
        frame: &[u8],
    ) -> Result<Option<Acquired>, String> {
        let wide = pipe_wide_name(app_name);
        let timeout_ms = IO_TIMEOUT.as_millis() as u32;
        let deadline = Instant::now() + IO_TIMEOUT;
        loop {
            // SAFETY: `wide` is NUL-terminated UTF-16; `security_attributes` may be null.
            let raw = unsafe {
                CreateNamedPipeW(
                    wide.as_ptr(),
                    PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
                    // Byte-mode, blocking, local clients only.
                    PIPE_REJECT_REMOTE_CLIENTS,
                    1,
                    PIPE_OUT_BUFFER,
                    PIPE_IN_BUFFER,
                    timeout_ms,
                    std::ptr::null(),
                )
            };
            if raw != INVALID_HANDLE_VALUE {
                let pipe = PipeHandle(raw);
                let stop_event =
                    Arc::new(create_manual_event().map_err(|e| lock_err(app_name, e))?);
                let connect_event = create_manual_event().map_err(|e| lock_err(app_name, e))?;
                let io_event = create_manual_event().map_err(|e| lock_err(app_name, e))?;
                let shared = Shared::new();
                let bg_shared = shared.clone();
                let bg_stop = stop_event.clone();
                let handle = std::thread::Builder::new()
                    .name("neyuki-single-instance".to_string())
                    .spawn(move || {
                        accept_loop(pipe, connect_event, io_event, bg_stop, bg_shared);
                    })
                    .map_err(|err| format!("cannot start single-instance listener: {}", err))?;
                return Ok(Some((shared, Endpoint { stop_event }, handle)));
            }
            let err = std::io::Error::last_os_error();
            let code = err.raw_os_error();
            if code != Some(ERROR_ACCESS_DENIED) && code != Some(ERROR_PIPE_BUSY) {
                return Err(lock_err(app_name, err));
            }
            match open_client_pipe(&wide, deadline) {
                Ok(client) => {
                    let io_event = create_manual_event().map_err(|e| signal_err(app_name, e))?;
                    let mut io = OverlappedPipe {
                        pipe: &client,
                        io_event: &io_event,
                        deadline: Instant::now() + IO_TIMEOUT,
                        stop: None,
                    };
                    if let Err(e) = io.write_all(frame) {
                        if !is_closing_io_err(&e) {
                            return Err(signal_err(app_name, e));
                        }
                    } else if check_ack(app_name, &mut io)? == AckOutcome::Delivered {
                        return Ok(None);
                    }
                }
                Err(e)
                    if matches!(
                        e.raw_os_error(),
                        Some(ERROR_FILE_NOT_FOUND)
                            | Some(ERROR_BROKEN_PIPE)
                            | Some(ERROR_NO_DATA)
                            | Some(ERROR_PIPE_NOT_CONNECTED)
                            | Some(ERROR_PIPE_BUSY)
                    ) => {}
                Err(e) => return Err(signal_err(app_name, e)),
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(lock_err(app_name, "endpoint busy"));
            }
            std::thread::sleep(left.min(Duration::from_millis(5)));
        }
    }

    #[cfg(test)]
    fn accept_one_and_disconnect(pipe: &PipeHandle, event: &PipeHandle) {
        // SAFETY: `event.0` is a valid manual-reset event handle.
        unsafe {
            ResetEvent(event.0);
        }
        let mut overlapped = Overlapped::new(event);
        // SAFETY: `pipe.0` is an open overlapped server pipe and `overlapped` lives until wait.
        let ok = unsafe { ConnectNamedPipe(pipe.0, &mut overlapped) };
        if ok == 0 {
            let code = std::io::Error::last_os_error().raw_os_error();
            if code == Some(ERROR_IO_PENDING) {
                // SAFETY: `event.0` is an open Win32 event handle.
                let wait = unsafe { WaitForSingleObject(event.0, IO_TIMEOUT.as_millis() as u32) };
                assert_eq!(wait, WAIT_OBJECT_0, "test pipe connect timed out");
                let mut transferred = 0u32;
                // SAFETY: `pipe.0` is open and `event.0` signaled completion.
                let done =
                    unsafe { GetOverlappedResult(pipe.0, &mut overlapped, &mut transferred, 1) };
                assert_ne!(done, 0, "test pipe connect failed");
            } else {
                assert_eq!(code, Some(ERROR_PIPE_CONNECTED));
            }
        }
        // SAFETY: `pipe.0` is connected and open.
        unsafe {
            DisconnectNamedPipe(pipe.0);
        }
    }

    #[cfg(test)]
    pub(super) fn check_disconnect_returns_retry_for_test(app_name: &str) {
        let wide = pipe_wide_name(app_name);
        let timeout_ms = IO_TIMEOUT.as_millis() as u32;
        // SAFETY: `wide` is NUL-terminated UTF-16.
        let raw = unsafe {
            CreateNamedPipeW(
                wide.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
                PIPE_REJECT_REMOTE_CLIENTS,
                1,
                PIPE_OUT_BUFFER,
                PIPE_IN_BUFFER,
                timeout_ms,
                std::ptr::null(),
            )
        };
        assert_ne!(raw, INVALID_HANDLE_VALUE, "create test pipe");
        let pipe = PipeHandle(raw);
        let event = create_manual_event().unwrap();
        let app_owned = app_name.to_string();
        let client = std::thread::spawn(move || {
            let handle = open_client_pipe(&wide, Instant::now() + IO_TIMEOUT).unwrap();
            let io_event = create_manual_event().unwrap();
            let mut io = OverlappedPipe {
                pipe: &handle,
                io_event: &io_event,
                deadline: Instant::now() + IO_TIMEOUT,
                stop: None,
            };
            check_ack(&app_owned, &mut io)
        });
        accept_one_and_disconnect(&pipe, &event);
        let outcome = client.join().unwrap().unwrap();
        assert_eq!(outcome, AckOutcome::Retry);
        drop(pipe);
    }

    #[cfg(test)]
    pub(super) fn spawn_disconnecting_server_for_test(
        app_name: &str,
        ready: Arc<std::sync::Barrier>,
    ) -> std::thread::JoinHandle<()> {
        let wide = pipe_wide_name(app_name);
        let timeout_ms = IO_TIMEOUT.as_millis() as u32;
        std::thread::spawn(move || {
            // SAFETY: `wide` is NUL-terminated UTF-16.
            let raw = unsafe {
                CreateNamedPipeW(
                    wide.as_ptr(),
                    PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
                    PIPE_REJECT_REMOTE_CLIENTS,
                    1,
                    PIPE_OUT_BUFFER,
                    PIPE_IN_BUFFER,
                    timeout_ms,
                    std::ptr::null(),
                )
            };
            assert_ne!(raw, INVALID_HANDLE_VALUE, "create disconnecting test pipe");
            let pipe = PipeHandle(raw);
            let event = create_manual_event().unwrap();
            ready.wait();
            accept_one_and_disconnect(&pipe, &event);
            drop(pipe);
        })
    }
}

#[cfg(not(any(unix, windows)))]
mod platform {
    use super::Acquired;

    pub(super) struct Endpoint;

    impl Endpoint {
        pub(super) fn wake(&self) -> bool {
            false
        }

        pub(super) fn cleanup(&self) {}
    }

    pub(super) fn acquire_or_signal(
        _app_name: &str,
        _frame: &[u8],
    ) -> Result<Option<Acquired>, String> {
        Err("os.singleInstance is not supported on this platform".to_string())
    }
}

// --- VM handle table --------------------------------------------------------

thread_local! {
    static INSTANCES: RefCell<HashMap<u64, Arc<Instance>>> = RefCell::new(HashMap::new());
    static NEXT_ID: Cell<u64> = const { Cell::new(1) };
}

fn next_id() -> u64 {
    NEXT_ID.with(|id| {
        let value = id.get();
        id.set(value + 1);
        value
    })
}

fn self_id(args: &[Value]) -> Result<u64, String> {
    match args.first().and_then(Value::as_table) {
        Some(table) => match table.borrow().get_str("_id").as_int() {
            Some(id) => Ok(id as u64),
            None => Err("expected an object (call methods with ':')".to_string()),
        },
        None => Err("expected an object (call methods with ':')".to_string()),
    }
}

fn wait_arg(args: &[Value], index: usize) -> Result<Option<Duration>, String> {
    match args.get(index) {
        None => Ok(None),
        Some(v) if v.is_nil() => Ok(None),
        Some(value) => {
            let seconds = number(value).map_err(|_| "timeout must be a number".to_string())?;
            if !seconds.is_finite() || seconds < 0.0 {
                return Err("timeout must be a number of seconds, 0 or more".to_string());
            }
            Ok(Some(Duration::from_secs_f64(seconds.min(86_400.0))))
        }
    }
}

fn activation_to_value(activation: Option<Activation>) -> Value {
    let Some(activation) = activation else {
        return Value::NIL;
    };
    let mut table = VmTable::new();
    table.set_str(
        "args",
        array(activation.args.into_iter().map(Value::string).collect()),
    );
    if let Some(message) = activation.message {
        table.set_str("message", Value::string(message));
    }
    Value::table(Rc::new(RefCell::new(table)))
}

fn instance_table(id: u64) -> Value {
    let mut table = VmTable::new();
    table.set_str("_id", Value::int(id as i64));
    table.set_str("poll", crate::native!("singleInstance.poll", poll));
    table.set_str("wait", crate::native!("singleInstance.wait", wait));
    table.set_str("isOpen", crate::native!("singleInstance.isOpen", is_open));
    table.set_str("close", crate::native!("singleInstance.close", close));
    frozen(table)
}

/// `os.singleInstance(appName, message?)`: acquires the single-instance lock
/// for `appName` and returns a handle, or signals the running primary instance
/// (forwarding `os.args()` and `message`) and returns `nil`.
pub(super) fn os_single_instance(vm: &mut VM, args: &[Value]) -> Result<Vec<Value>, String> {
    let app_name = str_arg(args, 0, "appName")?;
    check_app_name(app_name)?;
    let message = match args.get(1).map(Value::view) {
        None | Some(ValueView::Nil) => None,
        Some(ValueView::String(s)) => Some(s.as_str()),
        Some(_) => {
            return Err(format!(
                "message must be a string, got {}",
                args[1].type_name()
            ));
        }
    };
    #[cfg(unix)]
    vm.permissions
        .check_net_unix(&platform::endpoint_name(app_name))?;
    #[cfg(windows)]
    vm.permissions
        .check_net_pipe(&platform::endpoint_name(app_name))?;
    #[cfg(not(any(unix, windows)))]
    let _ = vm;
    let cli_args = script_args();
    let frame = encode_activation(message, &cli_args)?;
    match platform::acquire_or_signal(app_name, &frame)? {
        Some((shared, endpoint, handle)) => {
            let id = next_id();
            let inst = Arc::new(Instance {
                shared,
                endpoint,
                thread: Mutex::new(Some(handle)),
            });
            INSTANCES.with(|m| m.borrow_mut().insert(id, inst));
            Ok(vec![instance_table(id)])
        }
        None => Ok(vec![Value::NIL]),
    }
}

fn poll(_vm: &mut VM, args: &[Value]) -> Result<Vec<Value>, String> {
    let id = self_id(args)?;
    let activation = INSTANCES.with(|m| m.borrow().get(&id).and_then(|inst| inst.poll()));
    Ok(vec![activation_to_value(activation)])
}

fn wait(vm: &mut VM, args: &[Value]) -> Result<Vec<Value>, String> {
    let id = self_id(args)?;
    let timeout = wait_arg(args, 1)?;
    let Some(inst) = INSTANCES.with(|m| m.borrow().get(&id).cloned()) else {
        return Ok(vec![Value::NIL]);
    };
    if timeout == Some(Duration::ZERO) {
        return Ok(vec![activation_to_value(inst.poll())]);
    }
    background::run(
        vm,
        move || Ok(inst.wait(timeout)),
        |_vm, activation| Ok(vec![activation_to_value(activation)]),
    )
}

fn is_open(_vm: &mut VM, args: &[Value]) -> Result<Vec<Value>, String> {
    let id = self_id(args)?;
    let open = INSTANCES.with(|m| m.borrow().get(&id).is_some_and(|inst| inst.is_open()));
    Ok(vec![Value::bool(open)])
}

fn close(_vm: &mut VM, args: &[Value]) -> Result<Vec<Value>, String> {
    let id = self_id(args)?;
    if let Some(inst) = INSTANCES.with(|m| m.borrow_mut().remove(&id)) {
        inst.close();
    }
    Ok(vec![])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(1);

    fn unique_app(tag: &str) -> String {
        let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        format!("neyuki-si-vm-{}-{}-{}", tag, std::process::id(), n)
    }

    #[test]
    fn wire_protocol_round_trips() {
        let args = vec![
            "file.txt".to_string(),
            "with spaces\nand\0nul".to_string(),
            "ノート".to_string(),
        ];
        let frame = encode_activation(Some("focus"), &args).unwrap();
        let decoded = read_frame(&mut frame.as_slice()).unwrap();
        assert_eq!(decoded.message.as_deref(), Some("focus"));
        assert_eq!(decoded.args, args);

        let no_msg = encode_activation(None, &[]).unwrap();
        let decoded = read_frame(&mut no_msg.as_slice()).unwrap();
        assert_eq!(decoded.message, None);
        assert!(decoded.args.is_empty());

        let huge = "x".repeat(MAX_PAYLOAD + 1);
        assert!(encode_activation(Some(&huge), &[]).is_err());
        assert!(decode_activation(&[]).is_none());
        assert!(decode_activation(&[2, 0, 0, 0, 0]).is_none());
    }

    #[test]
    fn primary_acquires_and_receives_secondary_signal() {
        let app = unique_app("signal");
        let empty = encode_activation(None, &[]).unwrap();
        let (shared, endpoint, handle) = platform::acquire_or_signal(&app, &empty)
            .unwrap()
            .expect("first call should be primary");
        let primary = Instance {
            shared,
            endpoint,
            thread: Mutex::new(Some(handle)),
        };
        assert!(primary.is_open());
        assert_eq!(primary.poll(), None);

        let cli = ["--file".to_string(), "doc.md".to_string()];
        let payload = encode_activation(Some("open:doc.md"), &cli).unwrap();
        let dup = platform::acquire_or_signal(&app, &payload).unwrap();
        assert!(dup.is_none());

        let ev = primary.poll().expect("primary should have queued event");
        assert_eq!(ev.message.as_deref(), Some("open:doc.md"));
        assert_eq!(ev.args, cli);
        assert_eq!(primary.poll(), None);

        primary.close();
        assert!(!primary.is_open());
        primary.close();
    }

    #[test]
    fn wait_times_out_and_wakes_on_signal() {
        let app = unique_app("wait");
        let empty = encode_activation(None, &[]).unwrap();
        let (shared, endpoint, handle) = platform::acquire_or_signal(&app, &empty)
            .unwrap()
            .expect("primary");
        let primary = Instance {
            shared,
            endpoint,
            thread: Mutex::new(Some(handle)),
        };

        let quick = Some(Duration::from_millis(20));
        assert_eq!(primary.wait(quick), None);

        let app_clone = app.clone();
        let sender = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            let frame = encode_activation(Some("ping"), &["arg1".to_string()]).unwrap();
            let dup = platform::acquire_or_signal(&app_clone, &frame).unwrap();
            assert!(dup.is_none());
        });

        let ev = primary
            .wait(Some(Duration::from_secs(2)))
            .expect("wait should receive activation");
        sender.join().unwrap();
        assert_eq!(ev.message.as_deref(), Some("ping"));
        assert_eq!(ev.args, vec!["arg1".to_string()]);
        primary.close();
    }

    #[test]
    fn close_releases_endpoint_for_reacquire() {
        let app = unique_app("reacquire");
        let empty = encode_activation(None, &[]).unwrap();
        let (shared, endpoint, handle) = platform::acquire_or_signal(&app, &empty)
            .unwrap()
            .expect("first primary");
        let first = Instance {
            shared,
            endpoint,
            thread: Mutex::new(Some(handle)),
        };
        first.close();
        assert!(!first.is_open());

        let (shared2, endpoint2, handle2) = platform::acquire_or_signal(&app, &empty)
            .unwrap()
            .expect("second primary after close");
        let second = Instance {
            shared: shared2,
            endpoint: endpoint2,
            thread: Mutex::new(Some(handle2)),
        };
        assert!(second.is_open());
        second.close();
        assert!(!second.is_open());
    }

    #[test]
    fn rejects_invalid_app_name_and_arguments() {
        let mut vm = VM::new();
        assert!(os_single_instance(&mut vm, &[]).is_err());
        assert!(os_single_instance(&mut vm, &[Value::str("")]).is_err());
        assert!(os_single_instance(&mut vm, &[Value::str("a/b")]).is_err());
        assert!(os_single_instance(&mut vm, &[Value::str("..")]).is_err());
        let bad_msg = [Value::str("valid-app"), Value::int(1)];
        assert!(os_single_instance(&mut vm, &bad_msg).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn stale_socket_is_recovered_and_only_one_primary_wins() {
        use std::os::unix::net::UnixListener;
        use std::path::PathBuf;
        use std::sync::Barrier;

        const WORKERS: usize = 6;

        let app = unique_app("stale-race");
        let sock_path = PathBuf::from(platform::endpoint_name(&app));
        let _ = std::fs::remove_file(&sock_path);
        {
            let _stale = UnixListener::bind(&sock_path).unwrap();
        }
        assert!(sock_path.exists());

        let barrier = Arc::new(Barrier::new(WORKERS));
        let mut threads = Vec::with_capacity(WORKERS);
        for i in 0..WORKERS {
            let app = app.clone();
            let barrier = barrier.clone();
            threads.push(std::thread::spawn(move || {
                let frame = encode_activation(Some(&format!("worker-{i}")), &[]).unwrap();
                barrier.wait();
                platform::acquire_or_signal(&app, &frame)
            }));
        }

        let mut primaries = Vec::new();
        let mut signaled = 0usize;
        for handle in threads {
            match handle.join().unwrap().unwrap() {
                Some((shared, endpoint, thread)) => primaries.push(Instance {
                    shared,
                    endpoint,
                    thread: Mutex::new(Some(thread)),
                }),
                None => signaled += 1,
            }
        }

        assert_eq!(primaries.len(), 1);
        assert_eq!(signaled, WORKERS - 1);

        let primary = primaries.pop().unwrap();
        let mut received = Vec::new();
        while let Some(ev) = primary.poll() {
            received.push(ev);
        }
        assert_eq!(received.len(), WORKERS - 1);
        primary.close();
        assert!(!primary.is_open());
    }

    #[cfg(unix)]
    #[test]
    fn close_does_not_hang_when_socket_is_removed_or_replaced() {
        use std::os::unix::net::UnixListener;
        use std::path::PathBuf;

        let app_removed = unique_app("close-removed");
        let empty = encode_activation(None, &[]).unwrap();
        let (shared, endpoint, handle) = platform::acquire_or_signal(&app_removed, &empty)
            .unwrap()
            .expect("primary");
        let primary = Instance {
            shared,
            endpoint,
            thread: Mutex::new(Some(handle)),
        };
        let sock_removed = PathBuf::from(platform::endpoint_name(&app_removed));
        std::fs::remove_file(&sock_removed).unwrap();
        let start = Instant::now();
        primary.close();
        assert!(!primary.is_open());
        assert!(start.elapsed() < Duration::from_secs(2));

        let app_replaced = unique_app("close-replaced");
        let (shared, endpoint, handle) = platform::acquire_or_signal(&app_replaced, &empty)
            .unwrap()
            .expect("primary");
        let primary = Instance {
            shared,
            endpoint,
            thread: Mutex::new(Some(handle)),
        };
        let sock_replaced = PathBuf::from(platform::endpoint_name(&app_replaced));
        std::fs::remove_file(&sock_replaced).unwrap();
        let replacement = UnixListener::bind(&sock_replaced).unwrap();
        let start = Instant::now();
        primary.close();
        assert!(!primary.is_open());
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(sock_replaced.exists());
        drop(replacement);
        let _ = std::fs::remove_file(&sock_replaced);
    }

    #[test]
    fn sandbox_denies_single_instance_without_allow_net() {
        use crate::vm::permissions::Permissions;

        let mut vm = VM::new();
        vm.set_permissions(Permissions::deny_all());
        let app = unique_app("sandbox");
        let err = os_single_instance(&mut vm, &[Value::str(&app)]).unwrap_err();
        assert!(err.contains("permission denied"), "unexpected error: {err}");
        #[cfg(unix)]
        assert!(!std::path::Path::new(&platform::endpoint_name(&app)).exists());
    }

    #[test]
    fn queue_full_returns_error_to_sender() {
        let app = unique_app("queue-full");
        let empty = encode_activation(None, &[]).unwrap();
        let (shared, endpoint, handle) = platform::acquire_or_signal(&app, &empty)
            .unwrap()
            .expect("primary");
        let primary = Instance {
            shared,
            endpoint,
            thread: Mutex::new(Some(handle)),
        };

        for i in 0..MAX_QUEUE {
            let frame = encode_activation(Some(&format!("msg-{i}")), &[]).unwrap();
            assert!(platform::acquire_or_signal(&app, &frame).unwrap().is_none());
        }

        let overflow = encode_activation(Some("overflow"), &[]).unwrap();
        let err = platform::acquire_or_signal(&app, &overflow)
            .err()
            .expect("expected queue-full error");
        assert!(err.contains("queue is full"), "unexpected error: {err}");

        let first = primary.poll().expect("oldest queued activation");
        assert_eq!(first.message.as_deref(), Some("msg-0"));

        let after = encode_activation(Some("after-poll"), &[]).unwrap();
        assert!(platform::acquire_or_signal(&app, &after).unwrap().is_none());

        primary.close();
        assert!(!primary.is_open());
    }

    #[cfg(unix)]
    #[test]
    fn accept_error_backs_off_and_recovers() {
        use std::io::Write;
        use std::net::Shutdown;
        use std::os::unix::net::{UnixListener, UnixStream};
        use std::path::PathBuf;
        use std::sync::atomic::AtomicUsize;

        let app = unique_app("accept-recover");
        let sock_path = PathBuf::from(platform::endpoint_name(&app));
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let (wake_read, wake_write) = platform::create_wake_pipe_for_test().unwrap();
        assert!(platform::is_cloexec_for_test(&wake_read));
        assert!(platform::is_cloexec_for_test(&wake_write));

        let shared = Shared::new();
        let bg = shared.clone();
        let failures = Arc::new(AtomicUsize::new(0));
        let bg_failures = failures.clone();
        let handle = std::thread::spawn(move || {
            platform::run_accept_loop_for_test(listener, wake_read, bg, |l| {
                let n = bg_failures.fetch_add(1, Ordering::Relaxed);
                if n < 3 {
                    // Simulate transient EMFILE (too many open files).
                    return Err(std::io::Error::from_raw_os_error(24));
                }
                l.accept().map(|(s, _)| s)
            });
        });

        let started = Instant::now();
        let frame = encode_activation(Some("after-emfile"), &[]).unwrap();
        let mut stream = UnixStream::connect(&sock_path).unwrap();
        stream.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
        stream.set_write_timeout(Some(IO_TIMEOUT)).unwrap();
        stream.write_all(&frame).unwrap();
        stream.flush().unwrap();
        let _ = stream.shutdown(Shutdown::Write);
        let outcome = check_ack(&app, &mut stream).unwrap();
        assert_eq!(outcome, AckOutcome::Delivered);
        // 3 failures * 50ms backoff must sleep rather than busy-spin.
        assert!(started.elapsed() >= Duration::from_millis(100));
        assert!(failures.load(Ordering::Relaxed) >= 4);

        let ev = lock(&shared.state).queue.pop_front().expect("queued");
        assert_eq!(ev.message.as_deref(), Some("after-emfile"));

        shared.closed.store(true, Ordering::Release);
        platform::wake_fd_for_test(&wake_write);
        handle.join().unwrap();
        let _ = std::fs::remove_file(&sock_path);
    }

    #[test]
    fn a_closing_instance_is_not_an_error() {
        use std::io::{Error, ErrorKind};
        for kind in [
            ErrorKind::BrokenPipe,
            ErrorKind::ConnectionReset,
            ErrorKind::NotConnected,
        ] {
            assert!(super::is_closing_io_err(&Error::from(kind)), "{kind}");
        }
        assert!(!super::is_closing_io_err(&Error::from(
            ErrorKind::PermissionDenied
        )));
    }

    #[test]
    fn acquire_and_close_race_has_no_errors() {
        use std::sync::Barrier;

        const WORKERS: usize = 2;
        const ITERS: usize = 150;

        let app = unique_app("close-race");
        let barrier = Arc::new(Barrier::new(WORKERS));
        let mut threads = Vec::with_capacity(WORKERS);
        for w in 0..WORKERS {
            let app = app.clone();
            let barrier = barrier.clone();
            threads.push(std::thread::spawn(move || {
                let frame = encode_activation(Some(&format!("race-{w}")), &[]).unwrap();
                barrier.wait();
                for _ in 0..ITERS {
                    let res = platform::acquire_or_signal(&app, &frame)
                        .expect("acquire_or_signal must not fail during close race");
                    if let Some((shared, endpoint, handle)) = res {
                        let inst = Instance {
                            shared,
                            endpoint,
                            thread: Mutex::new(Some(handle)),
                        };
                        inst.close();
                    }
                }
            }));
        }
        for handle in threads {
            handle.join().unwrap();
        }
    }

    #[cfg(windows)]
    #[test]
    fn disconnected_client_returns_retry_and_recovers() {
        use std::sync::Barrier;

        let app_direct = unique_app("win-disconnect-ack");
        platform::check_disconnect_returns_retry_for_test(&app_direct);

        let app_recover = unique_app("win-disconnect-recover");
        let ready = Arc::new(Barrier::new(2));
        let server = platform::spawn_disconnecting_server_for_test(&app_recover, ready.clone());
        ready.wait();

        let frame = encode_activation(Some("after-disconnect"), &[]).unwrap();
        let acquired = platform::acquire_or_signal(&app_recover, &frame)
            .expect("client must retry after DisconnectNamedPipe")
            .expect("client should become primary once server closes");
        server.join().unwrap();
        let inst = Instance {
            shared: acquired.0,
            endpoint: acquired.1,
            thread: Mutex::new(Some(acquired.2)),
        };
        assert!(inst.is_open());
        inst.close();
    }
}
