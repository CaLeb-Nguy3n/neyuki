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

/// Maximum retries when racing against a stale or closing endpoint.
const BIND_ATTEMPTS: usize = 5;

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
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(QueueState::default()),
            wake: Condvar::new(),
            closed: AtomicBool::new(false),
        })
    }

    fn push(&self, activation: Activation) {
        let mut state = lock(&self.state);
        if state.closed || state.queue.len() >= MAX_QUEUE {
            return;
        }
        state.queue.push_back(activation);
        self.wake.notify_all();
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
    use std::io::{ErrorKind, Read, Write};
    use std::net::Shutdown;
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    use super::{
        Acquired, BIND_ATTEMPTS, IO_TIMEOUT, Shared, fnv1a_64, lock_err, read_frame, signal_err,
    };

    unsafe extern "C" {
        fn geteuid() -> u32;
    }

    fn current_uid() -> u32 {
        // SAFETY: `geteuid` has no preconditions and always succeeds.
        unsafe { geteuid() }
    }

    fn socket_path(app_name: &str, uid: u32) -> PathBuf {
        let hash = fnv1a_64(app_name.as_bytes());
        let name = format!("neyuki-si-{uid}-{hash:016x}.sock");
        if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR")
            && dir.starts_with('/')
            && Path::new(&dir).is_dir()
        {
            let candidate = Path::new(&dir).join(&name);
            if candidate.as_os_str().len() < 100 {
                return candidate;
            }
        }
        let temp = std::env::temp_dir().join(&name);
        if temp.as_os_str().len() < 100 {
            return temp;
        }
        PathBuf::from("/tmp").join(name)
    }

    pub(super) struct Endpoint {
        path: PathBuf,
        inode: Option<(u64, u64)>,
    }

    impl Endpoint {
        pub(super) fn wake(&self) -> bool {
            match UnixStream::connect(&self.path) {
                Ok(_) => true,
                Err(err) => err.kind() == ErrorKind::ConnectionRefused,
            }
        }

        pub(super) fn cleanup(&self) {
            if let Some((dev, ino)) = self.inode
                && let Ok(meta) = std::fs::symlink_metadata(&self.path)
                && (meta.dev() != dev || meta.ino() != ino)
            {
                return;
            }
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn accept_loop(listener: UnixListener, shared: Arc<Shared>) {
        for incoming in listener.incoming() {
            if shared.closed.load(Ordering::Acquire) {
                break;
            }
            let Ok(mut stream) = incoming else {
                if shared.closed.load(Ordering::Acquire) {
                    break;
                }
                continue;
            };
            let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
            let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
            if let Some(activation) = read_frame(&mut stream) {
                shared.push(activation);
                let _ = stream.write_all(&[1u8]);
                let _ = stream.flush();
            }
        }
    }

    pub(super) fn acquire_or_signal(
        app_name: &str,
        frame: &[u8],
    ) -> Result<Option<Acquired>, String> {
        let uid = current_uid();
        let path = socket_path(app_name, uid);
        for _ in 0..BIND_ATTEMPTS {
            match UnixListener::bind(&path) {
                Ok(listener) => {
                    let perms = std::fs::Permissions::from_mode(0o600);
                    let _ = std::fs::set_permissions(&path, perms);
                    let inode = std::fs::symlink_metadata(&path)
                        .ok()
                        .map(|m| (m.dev(), m.ino()));
                    let shared = Shared::new();
                    let bg = shared.clone();
                    let handle = std::thread::Builder::new()
                        .name("neyuki-single-instance".to_string())
                        .spawn(move || accept_loop(listener, bg))
                        .map_err(|err| {
                            let _ = std::fs::remove_file(&path);
                            format!("cannot start single-instance listener: {}", err)
                        })?;
                    return Ok(Some((shared, Endpoint { path, inode }, handle)));
                }
                Err(err) if err.kind() == ErrorKind::AddrInUse => {
                    match std::fs::symlink_metadata(&path) {
                        Ok(meta) => {
                            if meta.uid() != uid || !meta.file_type().is_socket() {
                                return Err(lock_err(
                                    app_name,
                                    "endpoint path is owned by another user or is not a socket",
                                ));
                            }
                        }
                        Err(e) if e.kind() == ErrorKind::NotFound => continue,
                        Err(e) => return Err(lock_err(app_name, e)),
                    }
                    match UnixStream::connect(&path) {
                        Ok(mut stream) => {
                            let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
                            let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
                            if let Err(e) = stream.write_all(frame) {
                                return Err(signal_err(app_name, e));
                            }
                            let _ = stream.flush();
                            let _ = stream.shutdown(Shutdown::Write);
                            let mut ack = [0u8; 1];
                            let _ = stream.read(&mut ack);
                            return Ok(None);
                        }
                        Err(e)
                            if matches!(
                                e.kind(),
                                ErrorKind::ConnectionRefused | ErrorKind::NotFound
                            ) =>
                        {
                            let _ = std::fs::remove_file(&path);
                        }
                        Err(e) => return Err(signal_err(app_name, e)),
                    }
                }
                Err(err) => return Err(lock_err(app_name, err)),
            }
        }
        Err(lock_err(app_name, "endpoint busy"))
    }
}

#[cfg(windows)]
mod platform {
    use std::ffi::c_void;
    use std::io::{Read, Write};
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    use super::{
        Acquired, BIND_ATTEMPTS, IO_TIMEOUT, MAX_PAYLOAD, Shared, fnv1a_64, lock_err, read_frame,
        signal_err,
    };

    const INVALID_HANDLE_VALUE: *mut c_void = -1isize as *mut c_void;
    const PIPE_ACCESS_DUPLEX: u32 = 0x0000_0003;
    const FILE_FLAG_FIRST_PIPE_INSTANCE: u32 = 0x0008_0000;
    const PIPE_REJECT_REMOTE_CLIENTS: u32 = 0x0000_0008;
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const OPEN_EXISTING: u32 = 3;
    const ERROR_FILE_NOT_FOUND: i32 = 2;
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_BROKEN_PIPE: i32 = 109;
    const ERROR_PIPE_BUSY: i32 = 231;
    const ERROR_PIPE_CONNECTED: i32 = 535;
    const PIPE_IN_BUFFER: u32 = (MAX_PAYLOAD + 4) as u32;
    const PIPE_OUT_BUFFER: u32 = 4096;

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
        fn ConnectNamedPipe(pipe: *mut c_void, overlapped: *mut c_void) -> i32;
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
            overlapped: *mut c_void,
        ) -> i32;
        fn WriteFile(
            file: *mut c_void,
            buffer: *const c_void,
            bytes_to_write: u32,
            bytes_written: *mut u32,
            overlapped: *mut c_void,
        ) -> i32;
        fn FlushFileBuffers(file: *mut c_void) -> i32;
        fn CloseHandle(object: *mut c_void) -> i32;
    }

    struct PipeHandle(*mut c_void);

    // SAFETY: Win32 named pipe handles are not thread-affine.
    unsafe impl Send for PipeHandle {}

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

    struct PipeIo<'a>(&'a PipeHandle);

    impl Read for PipeIo<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
            let mut read = 0u32;
            // SAFETY: `self.0.0` is an open pipe handle and `buf` is valid for `len` bytes.
            let ok = unsafe {
                ReadFile(
                    self.0.0,
                    buf.as_mut_ptr().cast(),
                    len,
                    &mut read,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(ERROR_BROKEN_PIPE) {
                    return Ok(0);
                }
                return Err(err);
            }
            Ok(read as usize)
        }
    }

    impl Write for PipeIo<'_> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
            let mut written = 0u32;
            // SAFETY: `self.0.0` is an open pipe handle and `buf` is valid for `len` bytes.
            let ok = unsafe {
                WriteFile(
                    self.0.0,
                    buf.as_ptr().cast(),
                    len,
                    &mut written,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(written as usize)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            // SAFETY: `self.0.0` is an open pipe handle.
            let ok = unsafe { FlushFileBuffers(self.0.0) };
            if ok == 0 {
                return Err(std::io::Error::last_os_error());
            }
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

    fn open_client_pipe(wide: &[u16]) -> std::io::Result<PipeHandle> {
        let timeout_ms = IO_TIMEOUT.as_millis() as u32;
        let deadline = Instant::now() + IO_TIMEOUT;
        loop {
            // SAFETY: `wide` is NUL-terminated UTF-16.
            let raw = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    0,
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
        wide: Vec<u16>,
    }

    impl Endpoint {
        pub(super) fn wake(&self) -> bool {
            let deadline = Instant::now() + IO_TIMEOUT;
            loop {
                // SAFETY: `self.wide` is NUL-terminated UTF-16.
                let raw = unsafe {
                    CreateFileW(
                        self.wide.as_ptr(),
                        GENERIC_READ | GENERIC_WRITE,
                        0,
                        std::ptr::null(),
                        OPEN_EXISTING,
                        0,
                        std::ptr::null_mut(),
                    )
                };
                if raw != INVALID_HANDLE_VALUE {
                    drop(PipeHandle(raw));
                    return true;
                }
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(ERROR_FILE_NOT_FOUND) {
                    return true;
                }
                if err.raw_os_error() == Some(ERROR_PIPE_BUSY) {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return false;
                    }
                    let wait = (left.as_millis() as u32).clamp(1, 200);
                    // SAFETY: `self.wide` is NUL-terminated UTF-16.
                    let _ = unsafe { WaitNamedPipeW(self.wide.as_ptr(), wait) };
                    continue;
                }
                return false;
            }
        }

        pub(super) fn cleanup(&self) {}
    }

    fn accept_loop(pipe: PipeHandle, shared: Arc<Shared>) {
        while !shared.closed.load(Ordering::Acquire) {
            // SAFETY: `pipe.0` is an open server named pipe handle.
            let ok = unsafe { ConnectNamedPipe(pipe.0, std::ptr::null_mut()) };
            let connected = ok != 0
                || std::io::Error::last_os_error().raw_os_error() == Some(ERROR_PIPE_CONNECTED);
            if !connected {
                if shared.closed.load(Ordering::Acquire) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            if !shared.closed.load(Ordering::Acquire) {
                let mut io = PipeIo(&pipe);
                if let Some(activation) = read_frame(&mut io) {
                    shared.push(activation);
                    let _ = io.write_all(&[1u8]);
                    let _ = io.flush();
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
        for _ in 0..BIND_ATTEMPTS {
            // SAFETY: `wide` is NUL-terminated UTF-16; `security_attributes` may be null.
            let raw = unsafe {
                CreateNamedPipeW(
                    wide.as_ptr(),
                    PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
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
                let shared = Shared::new();
                let bg = shared.clone();
                let handle = std::thread::Builder::new()
                    .name("neyuki-single-instance".to_string())
                    .spawn(move || accept_loop(pipe, bg))
                    .map_err(|err| format!("cannot start single-instance listener: {}", err))?;
                return Ok(Some((shared, Endpoint { wide }, handle)));
            }
            let err = std::io::Error::last_os_error();
            let code = err.raw_os_error();
            if code != Some(ERROR_ACCESS_DENIED) && code != Some(ERROR_PIPE_BUSY) {
                return Err(lock_err(app_name, err));
            }
            match open_client_pipe(&wide) {
                Ok(client) => {
                    let mut io = PipeIo(&client);
                    io.write_all(frame).map_err(|e| signal_err(app_name, e))?;
                    let mut ack = [0u8; 1];
                    let _ = io.read(&mut ack);
                    return Ok(None);
                }
                Err(e) if e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND) => continue,
                Err(e) => return Err(signal_err(app_name, e)),
            }
        }
        Err(lock_err(app_name, "endpoint busy"))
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
pub(super) fn os_single_instance(_vm: &mut VM, args: &[Value]) -> Result<Vec<Value>, String> {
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
}
