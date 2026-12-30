//! Single-instance app coordination (`os.singleInstance`) for native builds,
//! ported from the VM's `src/vm/libs/os/single_instance.rs`.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::args::{arg, array, number, set_field, table_of, text_arg};
use crate::oslib::check_app_name;
use crate::{NykVal, TAG_INT, TAG_NIL, TAG_STRING, TAG_TABLE, Table, background, stdlib};

type Res = Result<Vec<NykVal>, String>;

/// Maximum serialized activation payload (64 KiB).
const MAX_PAYLOAD: usize = 64 * 1024;

/// Maximum queued activations kept for one primary instance.
const MAX_QUEUE: usize = 64;

/// Timeout for local IPC handshakes so a hung peer cannot stall a launch.
const IO_TIMEOUT: Duration = Duration::from_secs(2);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn native_fn(name: &str) -> NykVal {
    NykVal::native(
        stdlib::native_index(name).unwrap_or_else(|| panic!("missing native '{}'", name)),
    )
}

fn frozen_table(mut table: Table) -> NykVal {
    table.frozen = true;
    table_of(table)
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
    let reason = match reader.read_exact(&mut ack) {
        Ok(()) if ack == [ACK_QUEUED] => return Ok(AckOutcome::Delivered),
        Ok(()) if ack == [ACK_CLOSING] => return Ok(AckOutcome::Retry),
        Ok(()) if ack == [ACK_FULL] => "instance queue is full",
        Ok(()) => "invalid acknowledgement from instance",
        Err(e) if is_closing_io_err(&e) => return Ok(AckOutcome::Retry),
        Err(e) => return Err(signal_err(app_name, e)),
    };
    Err(signal_err(app_name, reason))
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
        let sock_name = format!("neyuki-si-{uid}-{hash:016x}.sock");
        let lock_name = format!("neyuki-si-{uid}-{hash:016x}.lock");
        let dir = if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR")
            && dir.starts_with('/')
            && Path::new(&dir).is_dir()
            && Path::new(&dir).join(&sock_name).as_os_str().len() < 100
        {
            PathBuf::from(dir)
        } else {
            let temp = std::env::temp_dir();
            if temp.join(&sock_name).as_os_str().len() < 100 {
                temp
            } else {
                PathBuf::from("/tmp")
            }
        };
        (dir.join(sock_name), dir.join(lock_name))
    }

    #[cfg(test)]
    pub(super) fn socket_path_for_test(app_name: &str) -> PathBuf {
        endpoint_paths(app_name, current_uid()).0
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
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(lock_err(app_name, e)),
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .open(lock_path)
            .map_err(|e| lock_err(app_name, e))?;
        let meta = std::fs::symlink_metadata(lock_path).map_err(|e| lock_err(app_name, e))?;
        let fmeta = file.metadata().map_err(|e| lock_err(app_name, e))?;
        if meta.uid() != uid
            || !meta.file_type().is_file()
            || meta.dev() != fmeta.dev()
            || meta.ino() != fmeta.ino()
        {
            return Err(lock_err(
                app_name,
                "lock path is owned by another user or is not a regular file",
            ));
        }
        let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
        Ok(file)
    }

    fn try_flock(file: &File) -> std::io::Result<bool> {
        loop {
            // SAFETY: `file` is a valid open file descriptor.
            if unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) } == 0 {
                return Ok(true);
            }
            let err = std::io::Error::last_os_error();
            match err.kind() {
                ErrorKind::Interrupted => continue,
                ErrorKind::WouldBlock => return Ok(false),
                _ => return Err(err),
            }
        }
    }

    fn make_wake_pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
        let mut fds = [-1i32; 2];
        // SAFETY: `fds` is a valid 2-element array for `pipe(2)`.
        if unsafe { pipe(fds.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `pipe(2)` succeeded and returned two newly opened, owned fds.
        let read = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        // SAFETY: `pipe(2)` succeeded and returned two newly opened, owned fds.
        let write = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        // SAFETY: Both descriptors are valid; `F_SETFD` takes a single `c_int` flag.
        unsafe {
            let _ = fcntl(read.as_raw_fd(), F_SETFD, FD_CLOEXEC);
            let _ = fcntl(write.as_raw_fd(), F_SETFD, FD_CLOEXEC);
        }
        Ok((read, write))
    }

    pub(super) struct Endpoint {
        path: PathBuf,
        inode: Option<(u64, u64)>,
        wake_write: OwnedFd,
        lock_file: Mutex<Option<File>>,
    }

    impl Endpoint {
        pub(super) fn wake(&self) -> bool {
            let byte = [1u8; 1];
            loop {
                // SAFETY: `wake_write` is an open pipe fd and `byte` is 1 readable byte.
                let n = unsafe { write(self.wake_write.as_raw_fd(), byte.as_ptr().cast(), 1) };
                if n >= 0 || std::io::Error::last_os_error().kind() != ErrorKind::Interrupted {
                    return true;
                }
            }
        }

        pub(super) fn cleanup(&self) {
            let should_remove = match self.inode {
                Some((dev, ino)) => match std::fs::symlink_metadata(&self.path) {
                    Ok(meta) => meta.dev() == dev && meta.ino() == ino,
                    Err(_) => false,
                },
                None => true,
            };
            if should_remove {
                let _ = std::fs::remove_file(&self.path);
            }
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
            // SAFETY: `fds` points to 2 valid `PollFd` entries with open descriptors.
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
            if fds[0].revents == 0 {
                continue;
            }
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
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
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

    #[cfg(test)]
    pub(super) fn create_wake_pipe_for_test() -> std::io::Result<(OwnedFd, OwnedFd)> {
        make_wake_pipe()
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

    fn bind_primary(
        app_name: &str,
        uid: u32,
        sock_path: PathBuf,
        lock_file: File,
    ) -> Result<Acquired, String> {
        // We hold the exclusive lock, so any existing `.sock` is stale.
        match std::fs::symlink_metadata(&sock_path) {
            Ok(meta) => {
                if meta.uid() != uid || !meta.file_type().is_socket() {
                    return Err(lock_err(
                        app_name,
                        "endpoint path is owned by another user or is not a socket",
                    ));
                }
                if let Err(e) = std::fs::remove_file(&sock_path)
                    && e.kind() != ErrorKind::NotFound
                {
                    return Err(lock_err(app_name, e));
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(lock_err(app_name, e)),
        }
        let listener = UnixListener::bind(&sock_path).map_err(|e| lock_err(app_name, e))?;
        let perms = std::fs::Permissions::from_mode(0o600);
        let _ = std::fs::set_permissions(&sock_path, perms);
        if let Err(e) = listener.set_nonblocking(true) {
            let _ = std::fs::remove_file(&sock_path);
            return Err(lock_err(app_name, e));
        }
        let inode = std::fs::symlink_metadata(&sock_path)
            .ok()
            .map(|m| (m.dev(), m.ino()));
        let (wake_read, wake_write) = make_wake_pipe().map_err(|e| {
            let _ = std::fs::remove_file(&sock_path);
            lock_err(app_name, e)
        })?;
        let shared = Shared::new();
        let bg = shared.clone();
        let handle = std::thread::Builder::new()
            .name("neyuki-single-instance".to_string())
            .spawn(move || accept_loop(listener, wake_read, bg))
            .map_err(|err| {
                let _ = std::fs::remove_file(&sock_path);
                format!("cannot start single-instance listener: {err}")
            })?;
        let endpoint = Endpoint {
            path: sock_path,
            inode,
            wake_write,
            lock_file: Mutex::new(Some(lock_file)),
        };
        Ok((shared, endpoint, handle))
    }

    fn try_signal_once(
        app_name: &str,
        uid: u32,
        sock_path: &Path,
        frame: &[u8],
    ) -> Result<bool, String> {
        match std::fs::symlink_metadata(sock_path) {
            Ok(meta) => {
                if meta.uid() != uid || !meta.file_type().is_socket() {
                    return Err(lock_err(
                        app_name,
                        "endpoint path is owned by another user or is not a socket",
                    ));
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(lock_err(app_name, e)),
        }
        match UnixStream::connect(sock_path) {
            Ok(mut stream) => {
                let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
                let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
                if let Err(e) = stream.write_all(frame) {
                    if is_closing_io_err(&e) {
                        return Ok(false);
                    }
                    return Err(signal_err(app_name, e));
                }
                let _ = stream.flush();
                let _ = stream.shutdown(Shutdown::Write);
                Ok(check_ack(app_name, &mut stream)? == AckOutcome::Delivered)
            }
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::ConnectionRefused
                        | ErrorKind::NotFound
                        | ErrorKind::WouldBlock
                        | ErrorKind::ConnectionReset
                        | ErrorKind::ConnectionAborted
                ) =>
            {
                Ok(false)
            }
            Err(e) => Err(signal_err(app_name, e)),
        }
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
            if try_flock(&lock_file).map_err(|e| lock_err(app_name, e))? {
                let acquired = bind_primary(app_name, uid, sock_path, lock_file)?;
                return Ok(Some(acquired));
            }
            if try_signal_once(app_name, uid, &sock_path, frame)? {
                return Ok(None);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(lock_err(app_name, "endpoint busy"));
            }
            std::thread::sleep(left.min(Duration::from_millis(5)));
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
        fn new(event: *mut c_void) -> Self {
            Self {
                internal: 0,
                internal_high: 0,
                offset: 0,
                offset_high: 0,
                event,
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
        fn CloseHandle(object: *mut c_void) -> i32;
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
            bytes_transferred: *mut u32,
            wait: i32,
        ) -> i32;
        fn CancelIoEx(file: *mut c_void, overlapped: *mut Overlapped) -> i32;
    }

    struct PipeHandle(*mut c_void);

    // SAFETY: Win32 named pipe and event handles are not thread-affine.
    unsafe impl Send for PipeHandle {}
    // SAFETY: Concurrent Win32 wait/signal calls on a shared event handle are thread-safe.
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
        // SAFETY: Null security attributes and name create an unnamed manual-reset event.
        let raw = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if raw.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        Ok(PipeHandle(raw))
    }

    fn timeout_err() -> std::io::Error {
        std::io::Error::new(ErrorKind::TimedOut, "single-instance I/O timed out")
    }

    fn remaining_ms(deadline: Instant) -> Option<u32> {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return None;
        }
        let ms = u32::try_from(left.as_millis())
            .unwrap_or(u32::MAX - 1)
            .clamp(1, u32::MAX - 1);
        Some(ms)
    }

    fn cancel_and_drain(handle: *mut c_void, ov: &mut Overlapped) {
        let mut transferred = 0u32;
        // SAFETY: `handle` is open and `ov` belongs to the pending operation on it.
        unsafe {
            CancelIoEx(handle, ov);
            GetOverlappedResult(handle, ov, &mut transferred, 1);
        }
    }

    struct OverlappedPipe<'a> {
        pipe: &'a PipeHandle,
        io_event: &'a PipeHandle,
        stop: Option<&'a PipeHandle>,
        deadline: Instant,
    }

    impl OverlappedPipe<'_> {
        fn wait_io(&self, ov: &mut Overlapped) -> std::io::Result<usize> {
            let Some(wait_ms) = remaining_ms(self.deadline) else {
                cancel_and_drain(self.pipe.0, ov);
                return Err(timeout_err());
            };
            let wait_res = if let Some(stop_event) = self.stop {
                let handles = [stop_event.0, self.io_event.0];
                // SAFETY: Both event handles are valid for the duration of the wait.
                unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, wait_ms) }
            } else {
                // SAFETY: `self.io_event.0` is a valid event handle.
                unsafe { WaitForSingleObject(self.io_event.0, wait_ms) }
            };
            let io_ready = if self.stop.is_some() {
                WAIT_OBJECT_0 + 1
            } else {
                WAIT_OBJECT_0
            };
            if wait_res != io_ready {
                let stopped = self.stop.is_some() && wait_res == WAIT_OBJECT_0;
                let err = if wait_res == WAIT_TIMEOUT || stopped {
                    timeout_err()
                } else {
                    std::io::Error::last_os_error()
                };
                cancel_and_drain(self.pipe.0, ov);
                return Err(err);
            }
            let mut transferred = 0u32;
            // SAFETY: `self.io_event` signaled, so `ov` completed on `self.pipe.0`.
            let ok = unsafe { GetOverlappedResult(self.pipe.0, ov, &mut transferred, 1) };
            if ok == 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(transferred as usize)
        }
    }

    impl Read for OverlappedPipe<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
            // SAFETY: `self.io_event.0` is a valid manual-reset event handle.
            unsafe {
                ResetEvent(self.io_event.0);
            }
            let mut ov = Overlapped::new(self.io_event.0);
            // SAFETY: `self.pipe.0` is an open overlapped pipe and `buf` is valid for `len` bytes.
            let ok = unsafe {
                ReadFile(
                    self.pipe.0,
                    buf.as_mut_ptr().cast(),
                    len,
                    std::ptr::null_mut(),
                    &mut ov,
                )
            };
            let result = if ok != 0 {
                let mut read = 0u32;
                // SAFETY: `ReadFile` completed synchronously on `self.pipe.0` with `ov`.
                if unsafe { GetOverlappedResult(self.pipe.0, &mut ov, &mut read, 1) } != 0 {
                    Ok(read as usize)
                } else {
                    Err(std::io::Error::last_os_error())
                }
            } else {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(ERROR_IO_PENDING) {
                    self.wait_io(&mut ov)
                } else {
                    Err(err)
                }
            };
            match result {
                Err(err) if err.raw_os_error() == Some(ERROR_BROKEN_PIPE) => Ok(0),
                other => other,
            }
        }
    }

    impl Write for OverlappedPipe<'_> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
            // SAFETY: `self.io_event.0` is a valid manual-reset event handle.
            unsafe {
                ResetEvent(self.io_event.0);
            }
            let mut ov = Overlapped::new(self.io_event.0);
            // SAFETY: `self.pipe.0` is an open overlapped pipe and `buf` is valid for `len` bytes.
            let ok = unsafe {
                WriteFile(
                    self.pipe.0,
                    buf.as_ptr().cast(),
                    len,
                    std::ptr::null_mut(),
                    &mut ov,
                )
            };
            if ok != 0 {
                let mut written = 0u32;
                // SAFETY: `WriteFile` completed synchronously on `self.pipe.0` with `ov`.
                if unsafe { GetOverlappedResult(self.pipe.0, &mut ov, &mut written, 1) } != 0 {
                    return Ok(written as usize);
                }
                return Err(std::io::Error::last_os_error());
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_IO_PENDING) {
                self.wait_io(&mut ov)
            } else {
                Err(err)
            }
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn pipe_wide_name(app_name: &str) -> Vec<u16> {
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
        let name = format!(r"\\.\pipe\neyuki-si-{user_hash:016x}-{app_hash:016x}");
        name.encode_utf16().chain(std::iter::once(0)).collect()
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
            // SAFETY: `self.stop_event.0` is an open manual-reset event handle.
            unsafe {
                SetEvent(self.stop_event.0);
            }
            true
        }

        pub(super) fn cleanup(&self) {}
    }

    fn connect_client(
        pipe: &PipeHandle,
        io_event: &PipeHandle,
        stop_event: &PipeHandle,
    ) -> Option<bool> {
        // SAFETY: `io_event.0` is a valid manual-reset event handle.
        unsafe {
            ResetEvent(io_event.0);
        }
        let mut ov = Overlapped::new(io_event.0);
        // SAFETY: `pipe.0` is an open overlapped server pipe and `ov` has a valid event.
        let ok = unsafe { ConnectNamedPipe(pipe.0, &mut ov) };
        if ok != 0 {
            return Some(true);
        }
        let code = std::io::Error::last_os_error().raw_os_error();
        if code == Some(ERROR_PIPE_CONNECTED) {
            return Some(true);
        }
        if code != Some(ERROR_IO_PENDING) {
            return Some(false);
        }
        let handles = [stop_event.0, io_event.0];
        // SAFETY: Both event handles are valid for the duration of the wait.
        let wait_res = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
        if wait_res == WAIT_OBJECT_0 {
            cancel_and_drain(pipe.0, &mut ov);
            return None;
        }
        if wait_res != WAIT_OBJECT_0 + 1 {
            cancel_and_drain(pipe.0, &mut ov);
            return Some(false);
        }
        let mut transferred = 0u32;
        // SAFETY: `io_event` signaled, so `ov` completed on `pipe.0`.
        let done = unsafe { GetOverlappedResult(pipe.0, &mut ov, &mut transferred, 1) };
        Some(done != 0)
    }

    fn accept_loop(
        pipe: PipeHandle,
        io_event: PipeHandle,
        stop_event: Arc<PipeHandle>,
        shared: Arc<Shared>,
    ) {
        while !shared.closed.load(Ordering::Acquire) {
            match connect_client(&pipe, &io_event, &stop_event) {
                None => break,
                Some(false) => {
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
                Some(true) => {}
            }
            if !shared.closed.load(Ordering::Acquire) {
                let mut io = OverlappedPipe {
                    pipe: &pipe,
                    io_event: &io_event,
                    stop: Some(&stop_event),
                    deadline: Instant::now() + IO_TIMEOUT,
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
                    // Byte-mode, local clients only.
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
                let io_event = create_manual_event().map_err(|e| lock_err(app_name, e))?;
                let stop = create_manual_event().map_err(|e| lock_err(app_name, e))?;
                let stop_event = Arc::new(stop);
                let shared = Shared::new();
                let bg = shared.clone();
                let bg_stop = stop_event.clone();
                let handle = std::thread::Builder::new()
                    .name("neyuki-single-instance".to_string())
                    .spawn(move || accept_loop(pipe, io_event, bg_stop, bg))
                    .map_err(|err| format!("cannot start single-instance listener: {err}"))?;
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
                        stop: None,
                        deadline: Instant::now() + IO_TIMEOUT,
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
        let mut ov = Overlapped::new(event.0);
        // SAFETY: `pipe.0` is an open overlapped server pipe and `ov` lives until wait.
        let ok = unsafe { ConnectNamedPipe(pipe.0, &mut ov) };
        if ok == 0 {
            let code = std::io::Error::last_os_error().raw_os_error();
            if code == Some(ERROR_IO_PENDING) {
                // SAFETY: `event.0` is an open Win32 event handle.
                let wait = unsafe { WaitForSingleObject(event.0, IO_TIMEOUT.as_millis() as u32) };
                assert_eq!(wait, WAIT_OBJECT_0, "test pipe connect timed out");
                let mut transferred = 0u32;
                // SAFETY: `pipe.0` is open and `event.0` signaled completion.
                let done = unsafe { GetOverlappedResult(pipe.0, &mut ov, &mut transferred, 1) };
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
                stop: None,
                deadline: Instant::now() + IO_TIMEOUT,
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

// --- runtime handle table ---------------------------------------------------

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

fn self_id(args: &[NykVal]) -> Result<u64, String> {
    let first = arg(args, 0);
    if first.tag != TAG_TABLE {
        return Err("expected an object (call methods with ':')".to_string());
    }
    // SAFETY: `first` has `TAG_TABLE`, so it points to a runtime `Table`.
    let table = unsafe { &*(first.raw as usize as *const Table) };
    let id = table.get(NykVal::static_str(c"_id"));
    if id.tag == TAG_INT {
        Ok(id.raw as u64)
    } else {
        Err("expected an object (call methods with ':')".to_string())
    }
}

fn wait_arg(args: &[NykVal], index: usize) -> Result<Option<Duration>, String> {
    let val = arg(args, index);
    if val.tag == TAG_NIL {
        return Ok(None);
    }
    let seconds = number(val).ok_or_else(|| "timeout must be a number".to_string())?;
    if !seconds.is_finite() || seconds < 0.0 {
        return Err("timeout must be a number of seconds, 0 or more".to_string());
    }
    Ok(Some(Duration::from_secs_f64(seconds.min(86_400.0))))
}

fn activation_to_val(activation: Option<Activation>) -> NykVal {
    let Some(activation) = activation else {
        return NykVal::NIL;
    };
    let mut table = Table::default();
    set_field(
        &mut table,
        c"args",
        array(
            activation
                .args
                .into_iter()
                .map(|a| NykVal::string(a.as_bytes()))
                .collect(),
        ),
    );
    if let Some(message) = activation.message {
        set_field(&mut table, c"message", NykVal::string(message.as_bytes()));
    }
    table_of(table)
}

fn instance_table(id: u64) -> NykVal {
    let mut table = Table::default();
    set_field(&mut table, c"_id", NykVal::int(id as i64));
    set_field(&mut table, c"poll", native_fn("singleInstance.poll"));
    set_field(&mut table, c"wait", native_fn("singleInstance.wait"));
    set_field(&mut table, c"isOpen", native_fn("singleInstance.isOpen"));
    set_field(&mut table, c"close", native_fn("singleInstance.close"));
    frozen_table(table)
}

/// `os.singleInstance(appName, message?)`.
pub(crate) fn os_single_instance(args: &[NykVal]) -> Res {
    let app_name = text_arg(args, 0, "appName")?;
    check_app_name(&app_name)?;
    let msg_val = arg(args, 1);
    let message = match msg_val.tag {
        TAG_NIL => None,
        TAG_STRING => Some(text_arg(args, 1, "message")?),
        _ => {
            return Err(format!(
                "message must be a string, got {}",
                msg_val.type_name()
            ));
        }
    };
    let cli_args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let frame = encode_activation(message.as_deref(), &cli_args)?;
    match platform::acquire_or_signal(&app_name, &frame)? {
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
        None => Ok(vec![NykVal::NIL]),
    }
}

pub(crate) fn poll(args: &[NykVal]) -> Res {
    let id = self_id(args)?;
    let activation = INSTANCES.with(|m| m.borrow().get(&id).and_then(|inst| inst.poll()));
    Ok(vec![activation_to_val(activation)])
}

pub(crate) fn wait(args: &[NykVal]) -> Res {
    let id = self_id(args)?;
    let timeout = wait_arg(args, 1)?;
    let Some(inst) = INSTANCES.with(|m| m.borrow().get(&id).cloned()) else {
        return Ok(vec![NykVal::NIL]);
    };
    if timeout == Some(Duration::ZERO) {
        return Ok(vec![activation_to_val(inst.poll())]);
    }
    background::run(
        move || Ok(inst.wait(timeout)),
        |activation| Ok(vec![activation_to_val(activation)]),
    )
}

pub(crate) fn is_open(args: &[NykVal]) -> Res {
    let id = self_id(args)?;
    let open = INSTANCES.with(|m| m.borrow().get(&id).is_some_and(|inst| inst.is_open()));
    Ok(vec![NykVal::bool(open)])
}

pub(crate) fn close(args: &[NykVal]) -> Res {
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
        format!("neyuki-si-rt-{}-{}-{}", tag, std::process::id(), n)
    }

    #[test]
    fn primary_signal_wait_and_reacquire() {
        let app = unique_app("lifecycle");
        let app_val = NykVal::string(app.as_bytes());
        let inst = os_single_instance(&[app_val]).unwrap()[0];
        assert_eq!(inst.tag, TAG_TABLE);
        assert_eq!(is_open(&[inst]).unwrap()[0], NykVal::bool(true));
        assert_eq!(poll(&[inst]).unwrap()[0], NykVal::NIL);
        let timed = wait(&[inst, NykVal::float(0.02)]).unwrap()[0];
        assert_eq!(timed, NykVal::NIL);

        let msg_val = NykVal::string(b"bring-to-front");
        let dup = os_single_instance(&[app_val, msg_val]).unwrap()[0];
        assert_eq!(dup, NykVal::NIL);

        let ev = poll(&[inst]).unwrap()[0];
        assert_eq!(ev.tag, TAG_TABLE);
        // SAFETY: `ev` has `TAG_TABLE`.
        let ev_table = unsafe { &*(ev.raw as usize as *const Table) };
        let msg = ev_table.get(NykVal::static_str(c"message"));
        let got = crate::args::bytes_of(msg);
        assert_eq!(got, Some(&b"bring-to-front"[..]));

        let app_clone = app.clone();
        let sender = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            let frame = encode_activation(Some("from-thread"), &[]).unwrap();
            let dup = platform::acquire_or_signal(&app_clone, &frame).unwrap();
            assert!(dup.is_none());
        });
        let waited = wait(&[inst, NykVal::float(2.0)]).unwrap()[0];
        sender.join().unwrap();
        assert_eq!(waited.tag, TAG_TABLE);

        close(&[inst]).unwrap();
        close(&[inst]).unwrap();
        let open = is_open(&[inst]).unwrap()[0];
        assert_eq!(open, NykVal::bool(false));

        let inst2 = os_single_instance(&[app_val]).unwrap()[0];
        assert_eq!(inst2.tag, TAG_TABLE);
        close(&[inst2]).unwrap();
    }

    #[test]
    fn rejects_invalid_app_name_and_arguments() {
        assert!(os_single_instance(&[]).is_err());
        assert!(os_single_instance(&[NykVal::string(b"")]).is_err());
        assert!(os_single_instance(&[NykVal::string(b"bad/name")]).is_err());
        let bad_msg = [NykVal::string(b"valid"), NykVal::int(1)];
        assert!(os_single_instance(&bad_msg).is_err());
    }

    #[test]
    fn queue_full_returns_error_to_sender() {
        let app = unique_app("queue-full");
        let app_val = NykVal::string(app.as_bytes());
        let inst = os_single_instance(&[app_val]).unwrap()[0];
        assert_eq!(inst.tag, TAG_TABLE);

        for i in 0..MAX_QUEUE {
            let msg = format!("msg-{i}");
            let msg_val = NykVal::string(msg.as_bytes());
            let dup = os_single_instance(&[app_val, msg_val]).unwrap()[0];
            assert_eq!(dup, NykVal::NIL);
        }

        let overflow = NykVal::string(b"overflow");
        let err = os_single_instance(&[app_val, overflow]).unwrap_err();
        assert!(err.contains("queue is full"), "unexpected error: {err}");

        let popped = poll(&[inst]).unwrap()[0];
        assert_eq!(popped.tag, TAG_TABLE);

        let after_pop = NykVal::string(b"after-pop");
        let dup = os_single_instance(&[app_val, after_pop]).unwrap()[0];
        assert_eq!(dup, NykVal::NIL);

        close(&[inst]).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn stale_socket_is_recovered_and_only_one_primary_wins() {
        use std::os::unix::net::UnixListener;
        use std::sync::Barrier;

        const WORKERS: usize = 6;

        let app = unique_app("stale-race");
        let sock_path = platform::socket_path_for_test(&app);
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

        let app = unique_app("removed-sock");
        let app_val = NykVal::string(app.as_bytes());
        let inst = os_single_instance(&[app_val]).unwrap()[0];
        assert_eq!(inst.tag, TAG_TABLE);

        let sock_path = platform::socket_path_for_test(&app);
        std::fs::remove_file(&sock_path).unwrap();

        let started = Instant::now();
        close(&[inst]).unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(is_open(&[inst]).unwrap()[0], NykVal::bool(false));

        let inst2 = os_single_instance(&[app_val]).unwrap()[0];
        assert_eq!(inst2.tag, TAG_TABLE);
        close(&[inst2]).unwrap();

        let app_rep = unique_app("replaced-sock");
        let app_rep_val = NykVal::string(app_rep.as_bytes());
        let inst_rep = os_single_instance(&[app_rep_val]).unwrap()[0];
        assert_eq!(inst_rep.tag, TAG_TABLE);
        let sock_rep = platform::socket_path_for_test(&app_rep);
        std::fs::remove_file(&sock_rep).unwrap();
        let replacement = UnixListener::bind(&sock_rep).unwrap();

        let started = Instant::now();
        close(&[inst_rep]).unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(is_open(&[inst_rep]).unwrap()[0], NykVal::bool(false));
        assert!(sock_rep.exists());
        drop(replacement);
        let _ = std::fs::remove_file(&sock_rep);
    }

    #[cfg(unix)]
    #[test]
    fn accept_error_backs_off_and_recovers() {
        use std::io::Write;
        use std::net::Shutdown;
        use std::os::unix::net::{UnixListener, UnixStream};
        use std::sync::atomic::AtomicUsize;

        let app = unique_app("accept-recover");
        let sock_path = platform::socket_path_for_test(&app);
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
