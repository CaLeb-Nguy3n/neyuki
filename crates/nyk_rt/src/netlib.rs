//! Long-lived connections for `@neyuki/net` and `os.spawn`, ported from the
//! VM's `src/vm/libs/net.rs`.
//!
//! A connection is a local pipe (a Windows named pipe or a Unix domain
//! socket), a TCP socket, a WebSocket (either end) or the standard streams of
//! a child process; UDP sockets and WebSocket servers live beside them. Each
//! one is backed by a reader thread that fills a shared buffer, and blocking
//! operations go through `background::run` so inside a task only that task
//! suspends.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use rand::Rng;
use rand::rand_core::UnwrapErr;
use rand::rngs::SysRng;
use sha1::{Digest, Sha1};

use crate::args::{arg, bytes_of, int_arg, number, set_field, table_of, text};
use crate::{
    NykVal, TAG_BOOL, TAG_BUFFER, TAG_INT, TAG_NIL, TAG_STRING, TAG_TABLE, Table, background,
    bufferlib, stdlib, tablelib,
};

type Res = Result<Vec<NykVal>, String>;

/// The most data held for one connection before its reader waits for the
/// script to catch up; also the largest `read` and WebSocket message.
const MAX_BUFFER: usize = 64 * 1024 * 1024;

/// How long a connect or a WebSocket handshake may take unless the script
/// says otherwise.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// Waiting threads re-check their connection this often, so closing one
/// always wakes them.
const WAKE: Duration = Duration::from_millis(200);

/// Connections a WebSocket server holds for `accept`, and handshakes it runs
/// at once; clients beyond either are turned away.
const MAX_PENDING: usize = 128;
const MAX_HANDSHAKES: usize = 64;

/// The largest UDP payload, and how many datagrams one socket holds for
/// `receive` before it drops new ones, as a full socket buffer would.
const MAX_DATAGRAM: usize = 65_535;
const MAX_DATAGRAMS: usize = 4096;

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

// --- shared connection state ------------------------------------------------

#[derive(Default)]
struct State {
    /// Bytes received on a stream connection and not yet read.
    buf: VecDeque<u8>,
    /// Messages received on a WebSocket: (is text, payload).
    messages: VecDeque<(bool, Vec<u8>)>,
    /// Datagrams received on a UDP socket, with their sender.
    datagrams: VecDeque<(Vec<u8>, SocketAddr)>,
    /// The peer hung up, or reading failed (then `error` says why).
    eof: bool,
    error: Option<String>,
    /// `close` was called here.
    closed: bool,
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    /// Nothing is ever read (a child's stdin), so end of stream is not
    /// the connection ending.
    write_only: bool,
}

impl Shared {
    fn new() -> Arc<Shared> {
        Arc::new(Shared {
            state: Mutex::new(State::default()),
            wake: Condvar::new(),
            write_only: false,
        })
    }

    /// Records that reading is over, for `error` if it was not a clean hangup.
    fn finish(&self, error: Option<String>) {
        let mut state = lock(&self.state);
        state.eof = true;
        if state.error.is_none() && !state.closed {
            state.error = error;
        }
        self.wake.notify_all();
    }

    /// Blocks until `ready` holds or the connection is closed or hung up.
    fn wait_for(&self, ready: impl Fn(&State) -> bool) -> MutexGuard<'_, State> {
        self.wait_until(ready, None)
    }

    /// Like `wait_for`, but also gives up once `deadline` passes.
    fn wait_until(
        &self,
        ready: impl Fn(&State) -> bool,
        deadline: Option<Instant>,
    ) -> MutexGuard<'_, State> {
        let mut state = lock(&self.state);
        while !(state.closed || state.eof || ready(&state)) {
            let mut wait = WAKE;
            if let Some(deadline) = deadline {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                wait = wait.min(left);
            }
            state = self
                .wake
                .wait_timeout(state, wait)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        state
    }
}

type Writer = Arc<Mutex<Option<Box<dyn Write + Send>>>>;

/// What travels over a connection, which decides the methods it has.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Stream,
    /// The client end of a WebSocket, which masks what it sends.
    WsClient,
    /// A connection a WebSocket server accepted.
    WsServer,
}

struct Conn {
    shared: Arc<Shared>,
    writer: Writer,
    kind: Kind,
    /// Shuts the transport down so the reader thread ends.
    closer: Option<Box<dyn FnOnce() + Send>>,
}

impl Drop for Conn {
    fn drop(&mut self) {
        lock(&self.shared.state).closed = true;
        self.shared.wake.notify_all();
        if let Some(closer) = self.closer.take() {
            closer();
        }
        lock(&self.writer).take();
    }
}

struct Process {
    child: Mutex<Child>,
    status: Mutex<Option<i64>>,
}

impl Process {
    /// The exit code once the process has ended; -1 when a signal ended it.
    fn poll(&self) -> Result<Option<i64>, String> {
        let mut status = lock(&self.status);
        if status.is_some() {
            return Ok(*status);
        }
        let exited = lock(&self.child)
            .try_wait()
            .map_err(|err| format!("cannot query process: {}", err))?;
        *status = exited.map(|s| s.code().map_or(-1, i64::from));
        Ok(*status)
    }
}

thread_local! {
    static CONNS: RefCell<HashMap<u64, Conn>> = RefCell::new(HashMap::new());
    static PROCESSES: RefCell<HashMap<u64, Arc<Process>>> = RefCell::new(HashMap::new());
    static LISTENERS: RefCell<HashMap<u64, Arc<Listener>>> = RefCell::new(HashMap::new());
    static UDP: RefCell<HashMap<u64, Udp>> = RefCell::new(HashMap::new());
    static NEXT_ID: Cell<u64> = const { Cell::new(1) };
}

fn next_id() -> u64 {
    NEXT_ID.with(|id| {
        let value = id.get();
        id.set(value + 1);
        value
    })
}

fn register(conn: Conn) -> u64 {
    let id = next_id();
    CONNS.with(|conns| conns.borrow_mut().insert(id, conn));
    id
}

fn parts(id: u64) -> Result<(Arc<Shared>, Writer, Kind), String> {
    CONNS.with(|conns| {
        conns
            .borrow()
            .get(&id)
            .map(|c| (c.shared.clone(), c.writer.clone(), c.kind))
            .ok_or_else(|| "connection is closed".to_string())
    })
}

// --- argument helpers -------------------------------------------------------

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

fn string_arg(args: &[NykVal], index: usize, name: &str) -> Result<String, String> {
    match args.get(index) {
        Some(&v) if v.tag == TAG_STRING => {
            Ok(String::from_utf8_lossy(bytes_of(v).unwrap_or(&[])).into_owned())
        }
        Some(&value) => Err(format!(
            "{} must be a string, got {}",
            name,
            value.type_name()
        )),
        None => Err(format!("{} must be provided", name)),
    }
}

fn wait_arg(args: &[NykVal], index: usize) -> Result<Option<Duration>, String> {
    match args.get(index) {
        None => Ok(None),
        Some(&v) if v.tag == TAG_NIL => Ok(None),
        Some(&value) => {
            let seconds = number(value).ok_or_else(|| "timeout must be a number".to_string())?;
            if !seconds.is_finite() || seconds < 0.0 {
                return Err("timeout must be a number of seconds, 0 or more".to_string());
            }
            Ok(Some(Duration::from_secs_f64(seconds.min(86_400.0))))
        }
    }
}

fn port_arg(args: &[NykVal], index: usize) -> Result<u16, String> {
    let port = int_arg(args, index, "port")?;
    u16::try_from(port).map_err(|_| "port must be between 0 and 65535".to_string())
}

fn timeout_arg(args: &[NykVal], index: usize) -> Result<Duration, String> {
    match args.get(index) {
        None => Ok(DEFAULT_TIMEOUT),
        Some(&v) if v.tag == TAG_NIL => Ok(DEFAULT_TIMEOUT),
        Some(&value) => {
            let seconds = number(value).ok_or_else(|| "timeout must be a number".to_string())?;
            if !seconds.is_finite() || seconds <= 0.0 {
                return Err("timeout must be a positive number of seconds".to_string());
            }
            Ok(Duration::from_secs_f64(seconds.min(86_400.0)))
        }
    }
}

/// Bytes of a string or buffer argument.
fn data_arg(args: &[NykVal], index: usize, name: &str) -> Result<(Vec<u8>, bool), String> {
    match args.get(index) {
        Some(&v) if v.tag == TAG_STRING => Ok((bytes_of(v).unwrap_or(&[]).to_vec(), false)),
        Some(&v) if v.tag == TAG_BUFFER => {
            // SAFETY: `v` has `TAG_BUFFER`, and no other borrow of this buffer is active.
            Ok((unsafe { bufferlib::bytes(v) }.clone(), true))
        }
        Some(&v) => Err(format!(
            "{} must be a string or buffer, got {}",
            name,
            v.type_name()
        )),
        None => Err(format!("{} must be provided", name)),
    }
}

// --- object tables ----------------------------------------------------------

fn stream_table(id: u64) -> NykVal {
    let mut table = Table::default();
    set_field(&mut table, c"_id", NykVal::int(id as i64));
    set_field(&mut table, c"read", native_fn("net.read"));
    set_field(&mut table, c"readAvailable", native_fn("net.readAvailable"));
    set_field(&mut table, c"write", native_fn("net.write"));
    set_field(&mut table, c"atEof", native_fn("net.atEof"));
    set_field(&mut table, c"close", native_fn("net.close"));
    set_field(&mut table, c"isOpen", native_fn("net.isOpen"));
    frozen_table(table)
}

fn websocket_table(id: u64) -> NykVal {
    frozen_table(websocket_fields(id))
}

fn websocket_fields(id: u64) -> Table {
    let mut table = Table::default();
    set_field(&mut table, c"_id", NykVal::int(id as i64));
    set_field(&mut table, c"send", native_fn("net.ws.send"));
    set_field(&mut table, c"receive", native_fn("net.ws.receive"));
    set_field(&mut table, c"close", native_fn("net.close"));
    set_field(&mut table, c"isOpen", native_fn("net.isOpen"));
    table
}

// --- methods ----------------------------------------------------------------

fn take_bytes(state: &mut State, n: usize) -> Result<Option<Vec<u8>>, String> {
    if state.closed {
        return Err("connection is closed".to_string());
    }
    if state.buf.len() >= n {
        return Ok(Some(state.buf.drain(..n).collect()));
    }
    if !state.buf.is_empty() {
        return Ok(Some(state.buf.drain(..).collect()));
    }
    match state.error.take() {
        Some(error) => Err(error),
        None => Ok(None),
    }
}

fn bytes_result(data: Option<Vec<u8>>) -> Res {
    match data {
        Some(data) => Ok(vec![bufferlib::new_buffer(data)]),
        None => Ok(vec![NykVal::NIL]),
    }
}

pub(crate) fn conn_read(args: &[NykVal]) -> Res {
    let id = self_id(args)?;
    let n = int_arg(args, 1, "n")?;
    if n < 0 || n as usize > MAX_BUFFER {
        return Err(format!("n must be between 0 and {}", MAX_BUFFER));
    }
    let n = n as usize;
    let (shared, _, kind) = parts(id)?;
    if kind != Kind::Stream {
        return Err("use receive on a WebSocket".to_string());
    }
    {
        let mut state = lock(&shared.state);
        if state.closed || state.eof || state.buf.len() >= n {
            let data = take_bytes(&mut state, n)?;
            drop(state);
            return bytes_result(data);
        }
    }
    background::run(
        move || {
            let mut state = shared.wait_for(|s| s.buf.len() >= n);
            take_bytes(&mut state, n)
        },
        bytes_result,
    )
}

pub(crate) fn conn_read_available(args: &[NykVal]) -> Res {
    let id = self_id(args)?;
    let (shared, _, _) = parts(id)?;
    let data: Vec<u8> = lock(&shared.state).buf.drain(..).collect();
    Ok(vec![bufferlib::new_buffer(data)])
}

pub(crate) fn conn_write(args: &[NykVal]) -> Res {
    let id = self_id(args)?;
    let (data, _) = data_arg(args, 1, "data")?;
    let (_, writer, _) = parts(id)?;
    write_all(writer, data)
}

fn write_all(writer: Writer, data: Vec<u8>) -> Res {
    background::run(
        move || {
            let mut guard = lock(&writer);
            let out = guard.as_mut().ok_or("connection is not writable")?;
            out.write_all(&data)
                .and_then(|()| out.flush())
                .map_err(|err| format!("write failed: {}", err))?;
            Ok(data.len())
        },
        |written| Ok(vec![NykVal::int(written as i64)]),
    )
}

pub(crate) fn conn_at_eof(args: &[NykVal]) -> Res {
    let (shared, _, _) = parts(self_id(args)?)?;
    let state = lock(&shared.state);
    Ok(vec![NykVal::bool(
        state.eof && state.buf.is_empty() && state.messages.is_empty(),
    )])
}

pub(crate) fn conn_close(args: &[NykVal]) -> Res {
    let id = self_id(args)?;
    let conn = CONNS.with(|conns| conns.borrow_mut().remove(&id));
    drop(conn);
    Ok(vec![])
}

pub(crate) fn conn_is_open(args: &[NykVal]) -> Res {
    let open = match parts(self_id(args)?) {
        Ok((shared, _, _)) => {
            let state = lock(&shared.state);
            !state.closed && (!state.eof || shared.write_only)
        }
        Err(_) => false,
    };
    Ok(vec![NykVal::bool(open)])
}

// --- reader threads ---------------------------------------------------------

fn spawn_thread(name: &str, body: impl FnOnce() + Send + 'static) -> Result<(), String> {
    std::thread::Builder::new()
        .name(name.to_string())
        .spawn(body)
        .map(|_| ())
        .map_err(|err| format!("cannot start reader thread: {}", err))
}

fn pump(shared: Arc<Shared>, mut reader: Box<dyn Read + Send>) {
    let mut chunk = vec![0u8; 16 * 1024];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => return shared.finish(None),
            Ok(n) => {
                let mut state = lock(&shared.state);
                while state.buf.len() >= MAX_BUFFER && !state.closed {
                    state = shared
                        .wake
                        .wait_timeout(state, WAKE)
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
                if state.closed {
                    return;
                }
                state.buf.extend(&chunk[..n]);
                shared.wake.notify_all();
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => return shared.finish(Some(format!("read failed: {}", err))),
        }
    }
}

fn stream_conn(
    reader: Box<dyn Read + Send>,
    writer: Option<Box<dyn Write + Send>>,
    closer: Option<Box<dyn FnOnce() + Send>>,
) -> Result<Conn, String> {
    let shared = Shared::new();
    let background = shared.clone();
    spawn_thread("neyuki-net-reader", move || pump(background, reader))?;
    Ok(Conn {
        shared,
        writer: Arc::new(Mutex::new(writer)),
        kind: Kind::Stream,
        closer,
    })
}

// --- TCP, pipes, Unix sockets -----------------------------------------------

fn tcp_connect(host: &str, port: u16, timeout: Duration) -> Result<TcpStream, String> {
    let addrs = (host, port)
        .to_socket_addrs()
        .map_err(|err| format!("cannot resolve {}: {}", host, err))?;
    let mut last = format!("cannot resolve {}", host);
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(stream) => {
                let _ = stream.set_nodelay(true);
                return Ok(stream);
            }
            Err(err) => last = format!("cannot connect to {}:{}: {}", host, port, err),
        }
    }
    Err(last)
}

fn tcp_conn(stream: TcpStream) -> Result<Conn, String> {
    let clone = |s: &TcpStream| {
        s.try_clone()
            .map_err(|err| format!("socket error: {}", err))
    };
    let reader = clone(&stream)?;
    let closing = clone(&stream)?;
    stream_conn(
        Box::new(reader),
        Some(Box::new(stream)),
        Some(Box::new(move || {
            let _ = closing.shutdown(std::net::Shutdown::Both);
        })),
    )
}

fn finish_conn(conn: Conn) -> Res {
    Ok(vec![stream_table(register(conn))])
}

/// `__net_connect(host, port, timeout?)`.
pub(crate) fn connect(args: &[NykVal]) -> Res {
    let host = string_arg(args, 0, "host")?;
    let port = port_arg(args, 1)?;
    let timeout = timeout_arg(args, 2)?;
    background::run(
        move || tcp_conn(tcp_connect(&host, port, timeout)?),
        finish_conn,
    )
}

/// `__net_connect_pipe(name, timeout?)`.
pub(crate) fn connect_pipe_native(args: &[NykVal]) -> Res {
    let name = string_arg(args, 0, "name")?;
    let timeout = timeout_arg(args, 1)?;
    background::run(move || connect_pipe(&name, timeout), finish_conn)
}

/// `__net_connect_unix(path)`.
pub(crate) fn connect_unix_native(args: &[NykVal]) -> Res {
    let path = string_arg(args, 0, "path")?;
    background::run(move || connect_unix(&path), finish_conn)
}

#[cfg(unix)]
fn connect_unix(path: &str) -> Result<Conn, String> {
    use std::os::unix::net::UnixStream;
    let stream =
        UnixStream::connect(path).map_err(|err| format!("cannot connect to {}: {}", path, err))?;
    let clone = |s: &UnixStream| {
        s.try_clone()
            .map_err(|err| format!("socket error: {}", err))
    };
    let reader = clone(&stream)?;
    let closing = clone(&stream)?;
    stream_conn(
        Box::new(reader),
        Some(Box::new(stream)),
        Some(Box::new(move || {
            let _ = closing.shutdown(std::net::Shutdown::Both);
        })),
    )
}

#[cfg(not(unix))]
fn connect_unix(_path: &str) -> Result<Conn, String> {
    Err("Unix domain sockets are not supported on Windows; use connectPipe".to_string())
}

#[cfg(unix)]
fn connect_pipe(name: &str, _timeout: Duration) -> Result<Conn, String> {
    connect_unix(name)
}

#[cfg(windows)]
fn connect_pipe(name: &str, timeout: Duration) -> Result<Conn, String> {
    use std::fs::OpenOptions;

    const ERROR_PIPE_BUSY: i32 = 231;
    const ERROR_FILE_NOT_FOUND: i32 = 2;
    let path = if name.starts_with("\\\\") {
        name.to_string()
    } else {
        format!("\\\\.\\pipe\\{}", name)
    };
    let start = Instant::now();
    let file = loop {
        match OpenOptions::new().read(true).write(true).open(&path) {
            Ok(file) => break file,
            Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                if start.elapsed() >= timeout {
                    return Err(format!("pipe {} is busy", path));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(err) if err.raw_os_error() == Some(ERROR_FILE_NOT_FOUND) => {
                return Err(format!("cannot connect to {}: pipe does not exist", path));
            }
            Err(err) => return Err(format!("cannot connect to {}: {}", path, err)),
        }
    };
    let writer = file
        .try_clone()
        .map_err(|err| format!("pipe error: {}", err))?;
    let shared = Shared::new();
    let background = shared.clone();
    let reader = PipeReader {
        file,
        shared: shared.clone(),
    };
    spawn_thread("neyuki-net-reader", move || {
        pump(background, Box::new(reader))
    })?;
    Ok(Conn {
        shared,
        writer: Arc::new(Mutex::new(Some(Box::new(writer)))),
        kind: Kind::Stream,
        closer: None,
    })
}

#[cfg(not(any(unix, windows)))]
fn connect_pipe(_name: &str, _timeout: Duration) -> Result<Conn, String> {
    Err("pipes are not supported on this platform".to_string())
}

#[cfg(windows)]
struct PipeReader {
    file: std::fs::File,
    shared: Arc<Shared>,
}

#[cfg(windows)]
unsafe extern "system" {
    fn PeekNamedPipe(
        pipe: *mut std::ffi::c_void,
        buffer: *mut std::ffi::c_void,
        size: u32,
        read: *mut u32,
        available: *mut u32,
        left: *mut u32,
    ) -> i32;
}

#[cfg(windows)]
impl Read for PipeReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use std::os::windows::io::AsRawHandle;

        const ERROR_BROKEN_PIPE: i32 = 109;
        const ERROR_NO_DATA: i32 = 232;
        loop {
            if lock(&self.shared.state).closed {
                return Ok(0);
            }
            let mut available = 0u32;
            // SAFETY: the handle is open for the life of `self.file`, and
            // only the `available` out-pointer is given.
            let ok = unsafe {
                PeekNamedPipe(
                    self.file.as_raw_handle(),
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                    &mut available,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                let err = std::io::Error::last_os_error();
                return match err.raw_os_error() {
                    Some(ERROR_BROKEN_PIPE) | Some(ERROR_NO_DATA) => Ok(0),
                    _ => Err(err),
                };
            }
            if available > 0 {
                let len = buf.len().min(available as usize);
                return self.file.read(&mut buf[..len]);
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

// --- WebSocket --------------------------------------------------------------

enum Stream {
    Plain(TcpStream),
    Tls(Box<native_tls::TlsStream<TcpStream>>),
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Stream::Plain(s) => s.read(buf),
            Stream::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Stream::Plain(s) => s.write(buf),
            Stream::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Stream::Plain(s) => s.flush(),
            Stream::Tls(s) => s.flush(),
        }
    }
}

struct SharedStream(Arc<Mutex<Stream>>);

impl Write for SharedStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        lock(&self.0).write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        lock(&self.0).flush()
    }
}

struct WsUrl {
    tls: bool,
    host: String,
    port: u16,
    authority: String,
    target: String,
}

fn parse_ws_url(url: &str) -> Result<WsUrl, String> {
    let (tls, rest) = if let Some(rest) = url.strip_prefix("ws://") {
        (false, rest)
    } else if let Some(rest) = url.strip_prefix("wss://") {
        (true, rest)
    } else {
        return Err("url must start with ws:// or wss://".to_string());
    };
    let (authority, target) = match rest.find(['/', '?']) {
        Some(at) if rest.as_bytes()[at] == b'/' => (&rest[..at], rest[at..].to_string()),
        Some(at) => (&rest[..at], format!("/{}", &rest[at..])),
        None => (rest, "/".to_string()),
    };
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let default_port = if tls { 443 } else { 80 };
    let (host, port) = if let Some(inner) = authority.strip_prefix('[') {
        let (host, after) = inner.split_once(']').ok_or("invalid host in url")?;
        match after.strip_prefix(':') {
            Some(port) => (host, port.parse().map_err(|_| "invalid port in url")?),
            None => (host, default_port),
        }
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => (host, port.parse().map_err(|_| "invalid port in url")?),
            None => (authority, default_port),
        }
    };
    if host.is_empty() {
        return Err("url has no host".to_string());
    }
    Ok(WsUrl {
        tls,
        host: host.to_string(),
        port,
        authority: authority.to_string(),
        target,
    })
}

fn ws_frame(opcode: u8, payload: &[u8], masked: bool) -> Vec<u8> {
    let mut frame = Vec::with_capacity(payload.len() + 14);
    frame.push(0x80 | opcode);
    let mask_bit = if masked { 0x80 } else { 0 };
    match payload.len() {
        n if n < 126 => frame.push(mask_bit | n as u8),
        n if n <= 0xFFFF => {
            frame.push(mask_bit | 126);
            frame.extend_from_slice(&(n as u16).to_be_bytes());
        }
        n => {
            frame.push(mask_bit | 127);
            frame.extend_from_slice(&(n as u64).to_be_bytes());
        }
    }
    if !masked {
        frame.extend_from_slice(payload);
        return frame;
    }
    let mut mask = [0u8; 4];
    UnwrapErr(SysRng).fill_bytes(&mut mask);
    frame.extend_from_slice(&mask);
    frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
    frame
}

fn ws_accept(key: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(key.as_bytes());
    hasher.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    BASE64.encode(hasher.finalize())
}

fn header_text(headers: &[(String, String)]) -> Result<String, String> {
    let mut text = String::new();
    for (name, value) in headers {
        let bad = |s: &str| s.contains(['\r', '\n']);
        if name.is_empty() || bad(name) || bad(value) || name.contains(':') {
            return Err(format!("invalid header '{}'", name));
        }
        text.push_str(&format!("{}: {}\r\n", name, value));
    }
    Ok(text)
}

fn ws_connect(
    url: &str,
    headers: Vec<(String, String)>,
    timeout: Duration,
) -> Result<Conn, String> {
    let target = parse_ws_url(url)?;
    let extra = header_text(&headers)?;
    let tcp = tcp_connect(&target.host, target.port, timeout)?;
    let closing = tcp
        .try_clone()
        .map_err(|err| format!("socket error: {}", err))?;
    let _ = tcp.set_read_timeout(Some(timeout));
    let _ = tcp.set_write_timeout(Some(timeout));
    let reader_tcp = tcp
        .try_clone()
        .map_err(|err| format!("socket error: {}", err))?;
    let mut stream = if target.tls {
        let connector = native_tls::TlsConnector::new()
            .map_err(|err| format!("TLS is unavailable: {}", err))?;
        let tls = connector
            .connect(&target.host, tcp)
            .map_err(|err| format!("TLS handshake with {} failed: {}", target.host, err))?;
        Stream::Tls(Box::new(tls))
    } else {
        Stream::Plain(tcp)
    };

    let mut nonce = [0u8; 16];
    rand::rng().fill_bytes(&mut nonce);
    let key = BASE64.encode(nonce);
    let request = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: {}\r\nSec-WebSocket-Version: 13\r\n{}\r\n",
        target.target, target.authority, key, extra
    );
    stream
        .write_all(request.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|err| format!("WebSocket handshake failed: {}", err))?;

    let head = read_head(&mut stream)?;
    let mut lines = head.split("\r\n");
    let status = lines.next().unwrap_or("");
    if status.split_whitespace().nth(1) != Some("101") {
        return Err(format!("WebSocket upgrade refused: {}", status));
    }
    let accepted = lines.any(|line| {
        line.split_once(':').is_some_and(|(name, value)| {
            name.eq_ignore_ascii_case("sec-websocket-accept") && value.trim() == ws_accept(&key)
        })
    });
    if !accepted {
        return Err("WebSocket server sent a wrong Sec-WebSocket-Accept".to_string());
    }
    ws_conn(stream, reader_tcp, closing, Kind::WsClient)
}

fn read_head(stream: &mut impl Read) -> Result<String, String> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > 16 * 1024 {
            return Err("WebSocket handshake is too large".to_string());
        }
        match stream.read(&mut byte) {
            Ok(0) => return Err("connection closed during the WebSocket handshake".to_string()),
            Ok(_) => head.push(byte[0]),
            Err(err) => return Err(format!("WebSocket handshake failed: {}", err)),
        }
    }
    Ok(String::from_utf8_lossy(&head).into_owned())
}

fn ws_conn(
    stream: Stream,
    socket: TcpStream,
    closing: TcpStream,
    kind: Kind,
) -> Result<Conn, String> {
    let masked = kind == Kind::WsClient;
    let reader: Box<dyn Read + Send>;
    let writer: Box<dyn Write + Send>;
    match stream {
        Stream::Plain(tcp) => {
            let _ = socket.set_read_timeout(None);
            reader = Box::new(socket);
            writer = Box::new(tcp);
        }
        tls => {
            let _ = socket.set_read_timeout(Some(Duration::from_millis(50)));
            let stream = Arc::new(Mutex::new(tls));
            reader = Box::new(TlsReader {
                stream: stream.clone(),
                socket,
            });
            writer = Box::new(SharedStream(stream));
        }
    }
    let writer: Writer = Arc::new(Mutex::new(Some(writer)));
    let shared = Shared::new();
    let (background, replies) = (shared.clone(), writer.clone());
    spawn_thread("neyuki-ws-reader", move || {
        ws_pump(background, reader, replies, masked)
    })?;
    let (closing_shared, closing_writer) = (shared.clone(), writer.clone());
    Ok(Conn {
        shared,
        writer,
        kind,
        closer: Some(Box::new(move || {
            if !lock(&closing_shared.state).eof {
                let close = ws_frame(8, &1000u16.to_be_bytes(), masked);
                send_frame(&closing_writer, &close);
            }
            let _ = closing.shutdown(std::net::Shutdown::Both);
        })),
    })
}

struct TlsReader {
    stream: Arc<Mutex<Stream>>,
    socket: TcpStream,
}

impl Read for TlsReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let buffered = match &*lock(&self.stream) {
            Stream::Tls(tls) => tls.buffered_read_size().unwrap_or(0),
            Stream::Plain(_) => 0,
        };
        if buffered == 0 {
            self.socket.peek(&mut [0u8; 1])?;
        }
        lock(&self.stream).read(buf)
    }
}

fn send_frame(writer: &Writer, frame: &[u8]) {
    if let Some(out) = lock(writer).as_mut() {
        let _ = out.write_all(frame).and_then(|()| out.flush());
    }
}

fn ws_pump(shared: Arc<Shared>, mut reader: Box<dyn Read + Send>, writer: Writer, masked: bool) {
    let mut pending: Vec<u8> = Vec::new();
    let mut partial: Option<(bool, Vec<u8>)> = None;
    let mut chunk = vec![0u8; 16 * 1024];
    loop {
        if lock(&shared.state).closed {
            return;
        }
        match reader.read(&mut chunk) {
            Ok(0) => return shared.finish(None),
            Ok(n) => pending.extend_from_slice(&chunk[..n]),
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(err) => return shared.finish(Some(format!("read failed: {}", err))),
        }
        loop {
            if !masked && pending.len() >= 2 && pending[1] & 0x80 == 0 {
                return shared.finish(Some("WebSocket client sent an unmasked frame".into()));
            }
            let frame = match next_frame(&mut pending) {
                Ok(Some(frame)) => frame,
                Ok(None) => break,
                Err(error) => return shared.finish(Some(error)),
            };
            let (fin, opcode, payload) = frame;
            match opcode {
                0x8 => {
                    let code = &payload[..payload.len().min(2)];
                    send_frame(&writer, &ws_frame(8, code, masked));
                    return shared.finish(None);
                }
                0x9 => {
                    send_frame(&writer, &ws_frame(0xA, &payload, masked));
                }
                0xA => {}
                0x0..=0x2 => {
                    let (text_frame, mut data) = match (opcode, partial.take()) {
                        (0x0, Some(started)) => started,
                        (0x0, None) => {
                            return shared.finish(Some("unexpected continuation frame".into()));
                        }
                        (op, None) => (op == 0x1, Vec::new()),
                        (_, Some(_)) => {
                            return shared.finish(Some("interleaved fragmented messages".into()));
                        }
                    };
                    if data.len() + payload.len() > MAX_BUFFER {
                        return shared.finish(Some("WebSocket message is too large".into()));
                    }
                    data.extend_from_slice(&payload);
                    if fin {
                        let mut state = lock(&shared.state);
                        while state.messages.len() >= 4096 && !state.closed {
                            state = shared
                                .wake
                                .wait_timeout(state, WAKE)
                                .unwrap_or_else(|e| e.into_inner())
                                .0;
                        }
                        state.messages.push_back((text_frame, data));
                        shared.wake.notify_all();
                    } else {
                        partial = Some((text_frame, data));
                    }
                }
                _ => return shared.finish(Some("unknown WebSocket opcode".into())),
            }
        }
    }
}

type Frame = (bool, u8, Vec<u8>);

fn next_frame(pending: &mut Vec<u8>) -> Result<Option<Frame>, String> {
    if pending.len() < 2 {
        return Ok(None);
    }
    let fin = pending[0] & 0x80 != 0;
    let opcode = pending[0] & 0x0F;
    let masked = pending[1] & 0x80 != 0;
    let mut header = 2;
    let length = match pending[1] & 0x7F {
        126 => {
            if pending.len() < 4 {
                return Ok(None);
            }
            header = 4;
            u16::from_be_bytes([pending[2], pending[3]]) as u64
        }
        127 => {
            if pending.len() < 10 {
                return Ok(None);
            }
            header = 10;
            u64::from_be_bytes(pending[2..10].try_into().expect("eight bytes"))
        }
        n => n as u64,
    };
    if length > MAX_BUFFER as u64 {
        return Err("WebSocket frame is too large".to_string());
    }
    let length = length as usize;
    let mask_len = if masked { 4 } else { 0 };
    if pending.len() < header + mask_len + length {
        return Ok(None);
    }
    let mut payload = pending[header + mask_len..header + mask_len + length].to_vec();
    if masked {
        let mask = [
            pending[header],
            pending[header + 1],
            pending[header + 2],
            pending[header + 3],
        ];
        for (i, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[i % 4];
        }
    }
    pending.drain(..header + mask_len + length);
    Ok(Some((fin, opcode, payload)))
}

/// `__net_websocket(url, options?)`.
pub(crate) fn websocket(args: &[NykVal]) -> Res {
    let url = string_arg(args, 0, "url")?;
    let mut headers = Vec::new();
    let mut timeout = DEFAULT_TIMEOUT;
    let opts_val = arg(args, 1);
    match opts_val.tag {
        TAG_NIL => {}
        TAG_TABLE => {
            // SAFETY: `opts_val` has `TAG_TABLE` and no callback runs here.
            let options = unsafe { &*(opts_val.raw as usize as *const Table) };
            let headers_val = options.get(NykVal::static_str(c"headers"));
            match headers_val.tag {
                TAG_NIL => {}
                TAG_TABLE => {
                    // SAFETY: `headers_val` has `TAG_TABLE`.
                    let list = unsafe { &*(headers_val.raw as usize as *const Table) };
                    for (k, v) in tablelib::entries(list) {
                        if k.tag == TAG_STRING {
                            let name = String::from_utf8_lossy(bytes_of(k).unwrap_or(&[]));
                            if v.tag == TAG_STRING {
                                let val = String::from_utf8_lossy(bytes_of(v).unwrap_or(&[]));
                                headers.push((name.into_owned(), val.into_owned()));
                            } else {
                                return Err(format!(
                                    "headers.{} must be a string, got {}",
                                    name,
                                    v.type_name()
                                ));
                            }
                        }
                    }
                }
                _ => {
                    return Err(format!(
                        "headers must be a table, got {}",
                        headers_val.type_name()
                    ));
                }
            }
            timeout = timeout_arg(&[options.get(NykVal::static_str(c"timeout"))], 0)?;
        }
        _ => {
            return Err(format!(
                "options must be a table, got {}",
                opts_val.type_name()
            ));
        }
    }
    background::run(
        move || ws_connect(&url, headers, timeout),
        |conn| Ok(vec![websocket_table(register(conn))]),
    )
}

pub(crate) fn ws_send(args: &[NykVal]) -> Res {
    let id = self_id(args)?;
    let (data, binary) = data_arg(args, 1, "data")?;
    let (shared, writer, kind) = parts(id)?;
    if kind == Kind::Stream {
        return Err("use write on a stream connection".to_string());
    }
    {
        let state = lock(&shared.state);
        if state.closed || state.eof {
            return Err("connection is closed".to_string());
        }
    }
    let frame = ws_frame(
        if binary { 0x2 } else { 0x1 },
        &data,
        kind == Kind::WsClient,
    );
    write_all(writer, frame)
}

pub(crate) fn ws_receive(args: &[NykVal]) -> Res {
    let id = self_id(args)?;
    let (shared, _, _) = parts(id)?;
    {
        let mut state = lock(&shared.state);
        if state.closed || state.eof || !state.messages.is_empty() {
            let message = take_message(&mut state)?;
            drop(state);
            return message_values(message);
        }
    }
    background::run(
        move || {
            let mut state = shared.wait_for(|s| !s.messages.is_empty());
            take_message(&mut state)
        },
        message_values,
    )
}

fn take_message(state: &mut State) -> Result<Option<(bool, Vec<u8>)>, String> {
    if let Some(message) = state.messages.pop_front() {
        return Ok(Some(message));
    }
    if state.closed {
        return Err("connection is closed".to_string());
    }
    match state.error.take() {
        Some(error) => Err(error),
        None => Ok(None),
    }
}

fn message_values(message: Option<(bool, Vec<u8>)>) -> Res {
    match message {
        None => Ok(vec![NykVal::NIL]),
        Some((true, data)) => Ok(vec![text(&data), NykVal::static_str(c"text")]),
        Some((false, data)) => Ok(vec![
            bufferlib::new_buffer(data),
            NykVal::static_str(c"binary"),
        ]),
    }
}

// --- WebSocket server -------------------------------------------------------

struct Accepted {
    conn: Conn,
    path: String,
    headers: Vec<(String, String)>,
    remote: SocketAddr,
}

#[derive(Default)]
struct ListenState {
    pending: VecDeque<Accepted>,
    handshakes: usize,
    closed: bool,
}

struct Listener {
    state: Mutex<ListenState>,
    wake: Condvar,
}

impl Listener {
    fn close(&self) {
        let dropped = {
            let mut state = lock(&self.state);
            state.closed = true;
            std::mem::take(&mut state.pending)
        };
        self.wake.notify_all();
        drop(dropped);
    }
}

fn listener_arg(args: &[NykVal]) -> Result<Arc<Listener>, String> {
    let id = self_id(args)?;
    LISTENERS.with(|listeners| {
        listeners
            .borrow()
            .get(&id)
            .cloned()
            .ok_or_else(|| "server is closed".to_string())
    })
}

/// `__net_ws_listen(host, port)`.
pub(crate) fn ws_listen(args: &[NykVal]) -> Res {
    let host = string_arg(args, 0, "host")?;
    let port = port_arg(args, 1)?;
    let socket = TcpListener::bind((host.as_str(), port))
        .map_err(|err| format!("cannot listen on {}:{}: {}", host, port, err))?;
    let bound = socket
        .local_addr()
        .map_err(|err| format!("socket error: {}", err))?;
    socket
        .set_nonblocking(true)
        .map_err(|err| format!("socket error: {}", err))?;
    let listener = Arc::new(Listener {
        state: Mutex::new(ListenState::default()),
        wake: Condvar::new(),
    });
    let background = listener.clone();
    std::thread::Builder::new()
        .name("neyuki-ws-accept".to_string())
        .spawn(move || ws_accept_loop(background, socket))
        .map_err(|err| format!("cannot start accept thread: {}", err))?;
    let id = next_id();
    LISTENERS.with(|listeners| listeners.borrow_mut().insert(id, listener));

    let authority = match bound.ip() {
        IpAddr::V6(_) => format!("[{}]:{}", host.trim_matches(['[', ']']), bound.port()),
        IpAddr::V4(_) => format!("{}:{}", host, bound.port()),
    };
    let mut table = Table::default();
    set_field(&mut table, c"_id", NykVal::int(id as i64));
    set_field(&mut table, c"host", NykVal::string(host.as_bytes()));
    set_field(&mut table, c"port", NykVal::int(i64::from(bound.port())));
    set_field(
        &mut table,
        c"url",
        NykVal::string(format!("ws://{}", authority).as_bytes()),
    );
    set_field(&mut table, c"accept", native_fn("net.ws.accept"));
    set_field(&mut table, c"close", native_fn("net.ws.close"));
    set_field(&mut table, c"isOpen", native_fn("net.ws.isOpen"));
    Ok(vec![frozen_table(table)])
}

fn ws_accept_loop(listener: Arc<Listener>, socket: TcpListener) {
    loop {
        if lock(&listener.state).closed {
            return;
        }
        let (tcp, remote) = match socket.accept() {
            Ok(accepted) => accepted,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
        };
        {
            let mut state = lock(&listener.state);
            if state.handshakes >= MAX_HANDSHAKES || state.pending.len() >= MAX_PENDING {
                continue;
            }
            state.handshakes += 1;
        }
        let worker = listener.clone();
        let started = spawn_thread("neyuki-ws-handshake", move || {
            let accepted = ws_handshake(tcp, remote).ok();
            let rejected = {
                let mut state = lock(&worker.state);
                state.handshakes -= 1;
                match accepted {
                    Some(accepted) if !state.closed && state.pending.len() < MAX_PENDING => {
                        state.pending.push_back(accepted);
                        worker.wake.notify_all();
                        None
                    }
                    other => other,
                }
            };
            drop(rejected);
        });
        if started.is_err() {
            lock(&listener.state).handshakes -= 1;
        }
    }
}

fn ws_handshake(mut tcp: TcpStream, remote: SocketAddr) -> Result<Accepted, String> {
    let _ = tcp.set_nonblocking(false);
    let _ = tcp.set_nodelay(true);
    let _ = tcp.set_read_timeout(Some(DEFAULT_TIMEOUT));
    let _ = tcp.set_write_timeout(Some(DEFAULT_TIMEOUT));
    let head = read_head(&mut tcp)?;
    let (path, headers) = parse_upgrade_request(&head)
        .inspect_err(|(status, extra)| refuse(&mut tcp, status, extra))
        .map_err(|(status, _)| status.to_string())?;
    let key = headers
        .iter()
        .find(|(name, _)| name == "sec-websocket-key")
        .map_or("", |(_, value)| value.as_str());
    let response = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Accept: {}\r\n\r\n",
        ws_accept(key)
    );
    tcp.write_all(response.as_bytes())
        .and_then(|()| tcp.flush())
        .map_err(|err| format!("WebSocket handshake failed: {}", err))?;
    let reader = tcp
        .try_clone()
        .map_err(|err| format!("socket error: {}", err))?;
    let closing = tcp
        .try_clone()
        .map_err(|err| format!("socket error: {}", err))?;
    let conn = ws_conn(Stream::Plain(tcp), reader, closing, Kind::WsServer)?;
    Ok(Accepted {
        conn,
        path,
        headers,
        remote,
    })
}

fn refuse(tcp: &mut TcpStream, status: &str, extra: &str) {
    let _ = write!(
        tcp,
        "HTTP/1.1 {}\r\nConnection: close\r\nContent-Length: 0\r\n{}\r\n",
        status, extra
    );
}

type Refusal = (&'static str, &'static str);

fn parse_upgrade_request(head: &str) -> Result<(String, Vec<(String, String)>), Refusal> {
    const BAD_REQUEST: Refusal = ("400 Bad Request", "");
    let mut lines = head.split("\r\n");
    let mut request = lines.next().unwrap_or("").split_whitespace();
    let (Some("GET"), Some(path)) = (request.next(), request.next()) else {
        return Err(BAD_REQUEST);
    };
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in lines.filter(|line| !line.is_empty()) {
        let (name, value) = line.split_once(':').ok_or(BAD_REQUEST)?;
        let (name, value) = (name.trim().to_ascii_lowercase(), value.trim());
        match headers.iter_mut().find(|(seen, _)| *seen == name) {
            Some((_, joined)) => {
                joined.push_str(", ");
                joined.push_str(value);
            }
            None => headers.push((name, value.to_string())),
        }
    }
    let header = |name: &str| {
        headers
            .iter()
            .find(|(seen, _)| seen == name)
            .map_or("", |(_, value)| value.as_str())
    };
    let upgrade = header("upgrade")
        .split(',')
        .any(|token| token.trim().eq_ignore_ascii_case("websocket"));
    let connection = header("connection")
        .split(',')
        .any(|token| token.trim().eq_ignore_ascii_case("upgrade"));
    if !upgrade || !connection || header("sec-websocket-key").is_empty() {
        return Err(BAD_REQUEST);
    }
    if header("sec-websocket-version") != "13" {
        return Err(("426 Upgrade Required", "Sec-WebSocket-Version: 13\r\n"));
    }
    Ok((path.to_string(), headers))
}

pub(crate) fn ws_server_accept(args: &[NykVal]) -> Res {
    let listener = listener_arg(args)?;
    let timeout = wait_arg(args, 1)?;
    let deadline = timeout.map(|timeout| Instant::now() + timeout);
    background::run(
        move || {
            let mut state = lock(&listener.state);
            loop {
                if state.closed {
                    return Err("server is closed".to_string());
                }
                if let Some(accepted) = state.pending.pop_front() {
                    return Ok(Some(accepted));
                }
                let mut wait = WAKE;
                if let Some(deadline) = deadline {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Ok(None);
                    }
                    wait = wait.min(left);
                }
                state = listener
                    .wake
                    .wait_timeout(state, wait)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
        },
        |accepted| {
            let Some(accepted) = accepted else {
                return Ok(vec![NykVal::NIL]);
            };
            let mut headers = Table::default();
            for (name, value) in &accepted.headers {
                let _ = headers.set(
                    NykVal::string(name.as_bytes()),
                    NykVal::string(value.as_bytes()),
                );
            }
            let mut table = websocket_fields(register(accepted.conn));
            set_field(
                &mut table,
                c"path",
                NykVal::string(accepted.path.as_bytes()),
            );
            set_field(&mut table, c"headers", frozen_table(headers));
            set_field(
                &mut table,
                c"remote",
                NykVal::string(accepted.remote.to_string().as_bytes()),
            );
            Ok(vec![frozen_table(table)])
        },
    )
}

pub(crate) fn ws_server_close(args: &[NykVal]) -> Res {
    let id = self_id(args)?;
    let listener = LISTENERS.with(|listeners| listeners.borrow_mut().remove(&id));
    if let Some(listener) = listener {
        listener.close();
    }
    Ok(vec![])
}

pub(crate) fn ws_server_is_open(args: &[NykVal]) -> Res {
    let id = self_id(args)?;
    let open = LISTENERS.with(|listeners| listeners.borrow().contains_key(&id));
    Ok(vec![NykVal::bool(open)])
}

// --- UDP --------------------------------------------------------------------

struct Udp {
    shared: Arc<Shared>,
    socket: Arc<UdpSocket>,
}

impl Drop for Udp {
    fn drop(&mut self) {
        lock(&self.shared.state).closed = true;
        self.shared.wake.notify_all();
    }
}

fn udp_parts(args: &[NykVal]) -> Result<(Arc<Shared>, Arc<UdpSocket>), String> {
    let id = self_id(args)?;
    UDP.with(|sockets| {
        sockets
            .borrow()
            .get(&id)
            .map(|udp| (udp.shared.clone(), udp.socket.clone()))
            .ok_or_else(|| "socket is closed".to_string())
    })
}

/// `__net_udp(host, port, broadcast)`.
pub(crate) fn udp(args: &[NykVal]) -> Res {
    let host = string_arg(args, 0, "host")?;
    let port = port_arg(args, 1)?;
    let broadcast_val = arg(args, 2);
    let broadcast = broadcast_val.tag == TAG_BOOL && broadcast_val.raw != 0;
    let socket = UdpSocket::bind((host.as_str(), port))
        .map_err(|err| format!("cannot bind {}:{}: {}", host, port, err))?;
    let bound = socket
        .local_addr()
        .map_err(|err| format!("socket error: {}", err))?;
    socket
        .set_broadcast(broadcast)
        .and_then(|()| socket.set_read_timeout(Some(WAKE)))
        .map_err(|err| format!("socket error: {}", err))?;
    let socket = Arc::new(socket);
    let shared = Shared::new();
    let (background, reader) = (shared.clone(), socket.clone());
    spawn_thread("neyuki-udp-reader", move || udp_pump(background, reader))?;
    let id = next_id();
    UDP.with(|sockets| sockets.borrow_mut().insert(id, Udp { shared, socket }));

    let mut table = Table::default();
    set_field(&mut table, c"_id", NykVal::int(id as i64));
    set_field(
        &mut table,
        c"host",
        NykVal::string(bound.ip().to_string().as_bytes()),
    );
    set_field(&mut table, c"port", NykVal::int(i64::from(bound.port())));
    set_field(&mut table, c"send", native_fn("net.udp.send"));
    set_field(&mut table, c"sendTo", native_fn("net.udp.sendTo"));
    set_field(&mut table, c"receive", native_fn("net.udp.receive"));
    set_field(&mut table, c"connect", native_fn("net.udp.connect"));
    set_field(
        &mut table,
        c"joinMulticast",
        native_fn("net.udp.joinMulticast"),
    );
    set_field(
        &mut table,
        c"leaveMulticast",
        native_fn("net.udp.leaveMulticast"),
    );
    set_field(&mut table, c"close", native_fn("net.udp.close"));
    set_field(&mut table, c"isOpen", native_fn("net.udp.isOpen"));
    Ok(vec![frozen_table(table)])
}

fn udp_pump(shared: Arc<Shared>, socket: Arc<UdpSocket>) {
    let mut chunk = vec![0u8; MAX_DATAGRAM];
    loop {
        if lock(&shared.state).closed {
            return;
        }
        let received = socket
            .peek_from(&mut chunk)
            .and_then(|_| socket.recv_from(&mut chunk));
        match received {
            Ok((n, from)) => {
                let mut state = lock(&shared.state);
                if state.closed {
                    return;
                }
                if state.datagrams.len() < MAX_DATAGRAMS {
                    state.datagrams.push_back((chunk[..n].to_vec(), from));
                    shared.wake.notify_all();
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::ConnectionRefused
                ) => {}
            Err(err) => return shared.finish(Some(format!("receive failed: {}", err))),
        }
    }
}

fn resolve_for(socket: &UdpSocket, host: &str, port: u16) -> Result<SocketAddr, String> {
    let v6 = socket.local_addr().is_ok_and(|addr| addr.is_ipv6());
    (host, port)
        .to_socket_addrs()
        .map_err(|err| format!("cannot resolve {}: {}", host, err))?
        .find(|addr| addr.is_ipv6() == v6)
        .ok_or_else(|| {
            format!(
                "{} has no IPv{} address for this socket",
                host,
                if v6 { 6 } else { 4 }
            )
        })
}

pub(crate) fn udp_send_to(args: &[NykVal]) -> Res {
    let (_, socket) = udp_parts(args)?;
    let (data, _) = data_arg(args, 1, "data")?;
    let host = string_arg(args, 2, "host")?;
    let port = port_arg(args, 3)?;
    background::run(
        move || {
            let addr = resolve_for(&socket, &host, port)?;
            socket
                .send_to(&data, addr)
                .map_err(|err| format!("send failed: {}", err))
        },
        |sent| Ok(vec![NykVal::int(sent as i64)]),
    )
}

pub(crate) fn udp_send(args: &[NykVal]) -> Res {
    let (_, socket) = udp_parts(args)?;
    let (data, _) = data_arg(args, 1, "data")?;
    if socket.peer_addr().is_err() {
        return Err("socket has no peer; call connect first or use sendTo".to_string());
    }
    let sent = socket
        .send(&data)
        .map_err(|err| format!("send failed: {}", err))?;
    Ok(vec![NykVal::int(sent as i64)])
}

pub(crate) fn udp_connect(args: &[NykVal]) -> Res {
    let (_, socket) = udp_parts(args)?;
    let host = string_arg(args, 1, "host")?;
    let port = port_arg(args, 2)?;
    background::run(
        move || {
            let addr = resolve_for(&socket, &host, port)?;
            socket
                .connect(addr)
                .map_err(|err| format!("cannot connect to {}:{}: {}", host, port, err))
        },
        |()| Ok(vec![]),
    )
}

pub(crate) fn udp_receive(args: &[NykVal]) -> Res {
    let (shared, _) = udp_parts(args)?;
    let timeout = wait_arg(args, 1)?;
    {
        let mut state = lock(&shared.state);
        if state.closed
            || state.eof
            || !state.datagrams.is_empty()
            || timeout == Some(Duration::ZERO)
        {
            let datagram = take_datagram(&mut state)?;
            drop(state);
            return datagram_values(datagram);
        }
    }
    let deadline = timeout.map(|timeout| Instant::now() + timeout);
    background::run(
        move || {
            let mut state = shared.wait_until(|s| !s.datagrams.is_empty(), deadline);
            take_datagram(&mut state)
        },
        datagram_values,
    )
}

fn take_datagram(state: &mut State) -> Result<Option<(Vec<u8>, SocketAddr)>, String> {
    if state.closed {
        return Err("socket is closed".to_string());
    }
    if let Some(datagram) = state.datagrams.pop_front() {
        return Ok(Some(datagram));
    }
    match state.error.take() {
        Some(error) => Err(error),
        None => Ok(None),
    }
}

fn datagram_values(datagram: Option<(Vec<u8>, SocketAddr)>) -> Res {
    let Some((data, from)) = datagram else {
        return Ok(vec![NykVal::NIL]);
    };
    Ok(vec![
        bufferlib::new_buffer(data),
        NykVal::string(from.ip().to_string().as_bytes()),
        NykVal::int(i64::from(from.port())),
    ])
}

fn udp_multicast(args: &[NykVal], join: bool) -> Res {
    let (_, socket) = udp_parts(args)?;
    let group = string_arg(args, 1, "group")?;
    let group: IpAddr = group
        .parse()
        .map_err(|_| format!("'{}' is not an IP address", group))?;
    if !group.is_multicast() {
        return Err(format!("{} is not a multicast address", group));
    }
    let interface = match args.get(2) {
        None => Ipv4Addr::UNSPECIFIED,
        Some(&v) if v.tag == TAG_NIL => Ipv4Addr::UNSPECIFIED,
        Some(_) => {
            let text = string_arg(args, 2, "interface")?;
            text.parse()
                .map_err(|_| format!("interface must be an IPv4 address, got '{}'", text))?
        }
    };
    let result = match (group, join) {
        (IpAddr::V4(group), true) => socket.join_multicast_v4(&group, &interface),
        (IpAddr::V4(group), false) => socket.leave_multicast_v4(&group, &interface),
        (IpAddr::V6(group), true) => socket.join_multicast_v6(&group, 0),
        (IpAddr::V6(group), false) => socket.leave_multicast_v6(&group, 0),
    };
    result.map_err(|err| format!("multicast group {}: {}", group, err))?;
    Ok(vec![])
}

pub(crate) fn udp_join_multicast(args: &[NykVal]) -> Res {
    udp_multicast(args, true)
}

pub(crate) fn udp_leave_multicast(args: &[NykVal]) -> Res {
    udp_multicast(args, false)
}

pub(crate) fn udp_close(args: &[NykVal]) -> Res {
    let id = self_id(args)?;
    let udp = UDP.with(|sockets| sockets.borrow_mut().remove(&id));
    drop(udp);
    Ok(vec![])
}

pub(crate) fn udp_is_open(args: &[NykVal]) -> Res {
    let id = self_id(args)?;
    let open = UDP.with(|sockets| sockets.borrow().contains_key(&id));
    Ok(vec![NykVal::bool(open)])
}

// --- os.spawn ---------------------------------------------------------------

fn process_arg(args: &[NykVal]) -> Result<Arc<Process>, String> {
    let id = self_id(args)?;
    PROCESSES.with(|processes| {
        processes
            .borrow()
            .get(&id)
            .cloned()
            .ok_or_else(|| "process is gone".to_string())
    })
}

fn stdio_mode(options: &Table, key: &'static std::ffi::CStr, name: &str) -> Result<Stdio, String> {
    let val = options.get(NykVal::static_str(key));
    match val.tag {
        TAG_NIL => Ok(Stdio::inherit()),
        TAG_STRING => {
            let mode = String::from_utf8_lossy(bytes_of(val).unwrap_or(&[]));
            match mode.as_ref() {
                "pipe" => Ok(Stdio::piped()),
                "inherit" => Ok(Stdio::inherit()),
                "null" => Ok(Stdio::null()),
                other => Err(format!(
                    "{} must be \"pipe\", \"inherit\" or \"null\", got \"{}\"",
                    name, other
                )),
            }
        }
        _ => Err(format!(
            "{} must be a string, got {}",
            name,
            val.type_name()
        )),
    }
}

/// `os.spawn(command, options?)`.
pub(crate) fn os_spawn(args: &[NykVal]) -> Res {
    let cmd_val = arg(args, 0);
    let mut command = match cmd_val.tag {
        TAG_STRING => {
            let line = String::from_utf8_lossy(bytes_of(cmd_val).unwrap_or(&[]));
            let mut command = Command::new(if cfg!(windows) { "cmd" } else { "sh" });
            command
                .arg(if cfg!(windows) { "/C" } else { "-c" })
                .arg(line.as_ref());
            command
        }
        TAG_TABLE => {
            // SAFETY: `cmd_val` has `TAG_TABLE`.
            let list = unsafe { &*(cmd_val.raw as usize as *const Table) };
            let mut parts = Vec::with_capacity(list.array.len());
            for (index, &part) in list.array.iter().enumerate() {
                if part.tag == TAG_STRING {
                    parts.push(String::from_utf8_lossy(bytes_of(part).unwrap_or(&[])).into_owned());
                } else {
                    return Err(format!(
                        "command[{}] must be a string, got {}",
                        index + 1,
                        part.type_name()
                    ));
                }
            }
            let (program, rest) = parts.split_first().ok_or("command must not be empty")?;
            let mut command = Command::new(program);
            command.args(rest);
            command
        }
        TAG_NIL => return Err("command must be provided".to_string()),
        _ => {
            return Err(format!(
                "command must be a string or a list of strings, got {}",
                cmd_val.type_name()
            ));
        }
    };
    let (mut stdin, mut stdout, mut stderr) =
        (Stdio::inherit(), Stdio::inherit(), Stdio::inherit());
    let mut show_window = false;
    let opts_val = arg(args, 1);
    match opts_val.tag {
        TAG_NIL => {}
        TAG_TABLE => {
            // SAFETY: `opts_val` has `TAG_TABLE`.
            let options = unsafe { &*(opts_val.raw as usize as *const Table) };
            let cwd_val = options.get(NykVal::static_str(c"cwd"));
            match cwd_val.tag {
                TAG_NIL => {}
                TAG_STRING => {
                    let cwd = String::from_utf8_lossy(bytes_of(cwd_val).unwrap_or(&[]));
                    command.current_dir(cwd.as_ref());
                }
                _ => {
                    return Err(format!("cwd must be a string, got {}", cwd_val.type_name()));
                }
            }
            let env_val = options.get(NykVal::static_str(c"env"));
            match env_val.tag {
                TAG_NIL => {}
                TAG_TABLE => {
                    // SAFETY: `env_val` has `TAG_TABLE`.
                    let env = unsafe { &*(env_val.raw as usize as *const Table) };
                    for (k, v) in tablelib::entries(env) {
                        if k.tag == TAG_STRING {
                            let key = String::from_utf8_lossy(bytes_of(k).unwrap_or(&[]));
                            if v.tag == TAG_STRING {
                                let val = String::from_utf8_lossy(bytes_of(v).unwrap_or(&[]));
                                command.env(key.as_ref(), val.as_ref());
                            } else {
                                return Err(format!(
                                    "env.{} must be a string, got {}",
                                    key,
                                    v.type_name()
                                ));
                            }
                        }
                    }
                }
                _ => {
                    return Err(format!("env must be a table, got {}", env_val.type_name()));
                }
            }
            stdin = stdio_mode(options, c"stdin", "stdin")?;
            stdout = stdio_mode(options, c"stdout", "stdout")?;
            stderr = stdio_mode(options, c"stderr", "stderr")?;
            let sw = options.get(NykVal::static_str(c"showWindow"));
            show_window = sw.tag == TAG_BOOL && sw.raw != 0;
        }
        _ => {
            return Err(format!(
                "options must be a table, got {}",
                opts_val.type_name()
            ));
        }
    }
    command.stdin(stdin).stdout(stdout).stderr(stderr);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        if !show_window {
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
    }
    #[cfg(not(windows))]
    let _ = show_window;

    let mut child = command
        .spawn()
        .map_err(|err| format!("cannot start process: {}", err))?;
    let pid = child.id();
    let stdin_conn = child.stdin.take().map(|pipe| {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                eof: true,
                ..State::default()
            }),
            wake: Condvar::new(),
            write_only: true,
        });
        Conn {
            shared,
            writer: Arc::new(Mutex::new(Some(Box::new(pipe)))),
            kind: Kind::Stream,
            closer: None,
        }
    });
    let stdout_conn = match child.stdout.take() {
        Some(pipe) => match output_conn(Box::new(pipe)) {
            Ok(conn) => Some(conn),
            Err(err) => {
                drop(stdin_conn);
                let _ = child.kill();
                let _ = child.wait();
                return Err(err);
            }
        },
        None => None,
    };
    let stderr_conn = match child.stderr.take() {
        Some(pipe) => match output_conn(Box::new(pipe)) {
            Ok(conn) => Some(conn),
            Err(err) => {
                drop(stdout_conn);
                drop(stdin_conn);
                let _ = child.kill();
                let _ = child.wait();
                return Err(err);
            }
        },
        None => None,
    };
    let mut table = Table::default();
    set_field(&mut table, c"pid", NykVal::int(i64::from(pid)));
    if let Some(conn) = stdin_conn {
        set_field(&mut table, c"stdin", stream_table(register(conn)));
    }
    if let Some(conn) = stdout_conn {
        set_field(&mut table, c"stdout", stream_table(register(conn)));
    }
    if let Some(conn) = stderr_conn {
        set_field(&mut table, c"stderr", stream_table(register(conn)));
    }
    let id = next_id();
    PROCESSES.with(|processes| {
        processes.borrow_mut().insert(
            id,
            Arc::new(Process {
                child: Mutex::new(child),
                status: Mutex::new(None),
            }),
        )
    });
    set_field(&mut table, c"_id", NykVal::int(id as i64));
    set_field(&mut table, c"wait", native_fn("process.wait"));
    set_field(&mut table, c"kill", native_fn("process.kill"));
    set_field(&mut table, c"isRunning", native_fn("process.isRunning"));
    Ok(vec![frozen_table(table)])
}

fn output_conn(reader: Box<dyn Read + Send>) -> Result<Conn, String> {
    stream_conn(reader, None, None)
}

pub(crate) fn process_wait(args: &[NykVal]) -> Res {
    let process = process_arg(args)?;
    background::run(
        move || {
            let start = Instant::now();
            loop {
                if let Some(code) = process.poll()? {
                    return Ok(code);
                }
                std::thread::sleep(if start.elapsed() < Duration::from_secs(1) {
                    Duration::from_millis(5)
                } else {
                    Duration::from_millis(25)
                });
            }
        },
        |code| Ok(vec![NykVal::int(code)]),
    )
}

pub(crate) fn process_kill(args: &[NykVal]) -> Res {
    let process = process_arg(args)?;
    if process.poll()?.is_none() {
        let _ = lock(&process.child).kill();
    }
    Ok(vec![])
}

pub(crate) fn process_is_running(args: &[NykVal]) -> Res {
    let process = process_arg(args)?;
    Ok(vec![NykVal::bool(process.poll()?.is_none())])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ws_url_and_accept_match_rfc6455() {
        let url = parse_ws_url("wss://example.com/chat?room=1").unwrap();
        assert_eq!(
            (url.tls, url.host.as_str(), url.port),
            (true, "example.com", 443)
        );
        assert_eq!(url.target, "/chat?room=1");
        assert_eq!(
            ws_accept("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }
}
