//! Native HTTP primitives backing `@neyuki/http`, ported from the VM's
//! `src/vm/libs/http.rs`.
//!
//! Blocking network calls (`__http_request`, `__http_read`, `__http_accept`,
//! `__http_proxy`) go through [`crate::background::run`]: inside a task they
//! run on the worker pool while only that task waits; elsewhere they block in
//! place. Embedded assets (see `fslib.rs`) are served before the real
//! filesystem in `__http_resolve_static` and `__http_respond_file`. Native
//! builds have no permission sandbox.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, UNIX_EPOCH};

use jiff::Timestamp;
use jiff::tz::TimeZone;
use ureq::ResponseExt;

use crate::args::{arg, array, bytes_of, int_arg, number, table_of};
use crate::bufferlib::{bytes as buffer_bytes, new_buffer};
use crate::{
    NykVal, TAG_BOOL, TAG_BUFFER, TAG_FLOAT, TAG_INT, TAG_NIL, TAG_STRING, TAG_TABLE, Table,
    background, fslib, to_text,
};

type Res = Result<Vec<NykVal>, String>;

/// A running TCP port forward. Only the accept thread touches the listener;
/// `stop` plus one wake-up connection make it exit, and joining it is what
/// releases the port.
struct Forward {
    stop: Arc<AtomicBool>,
    address: SocketAddr,
    thread: Option<JoinHandle<()>>,
}

thread_local! {
    // Each server with the largest request body it accepts.
    static SERVERS: RefCell<HashMap<u64, (Arc<tiny_http::Server>, u64)>> = RefCell::new(HashMap::new());
    // Each parked request keeps its raw body so a proxy or multipart parser can
    // inspect the exact bytes; the table Neyuki sees holds the lossy string copy.
    static PENDING: RefCell<HashMap<u64, (tiny_http::Request, Vec<u8>)>> = RefCell::new(HashMap::new());
    static FORWARDS: RefCell<HashMap<u64, Forward>> = RefCell::new(HashMap::new());
    // Streamed response bodies; `None` while a read is in flight on a worker thread.
    static STREAMS: RefCell<HashMap<u64, Option<ureq::BodyReader<'static>>>> = RefCell::new(HashMap::new());
    static NEXT_ID: Cell<u64> = const { Cell::new(1) };
}

fn next_id() -> u64 {
    NEXT_ID.with(|id| {
        let value = id.get();
        id.set(value + 1);
        value
    })
}

fn str_val(s: &str) -> NykVal {
    NykVal::string(s.as_bytes())
}

fn integer(value: u64) -> NykVal {
    match i64::try_from(value) {
        Ok(i) => NykVal::int(i),
        Err(_) => NykVal::float(value as f64),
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

fn optional_string_arg(
    args: &[NykVal],
    index: usize,
    name: &str,
) -> Result<Option<String>, String> {
    match args.get(index) {
        None => Ok(None),
        Some(&v) if v.tag == TAG_NIL => Ok(None),
        _ => string_arg(args, index, name).map(Some),
    }
}

fn integer_arg(args: &[NykVal], index: usize, name: &str) -> Result<u64, String> {
    let val = arg(args, index);
    match val.tag {
        TAG_INT if val.raw >= 0 => Ok(val.raw as u64),
        TAG_INT => Err(format!("{} must be a non-negative integer", name)),
        TAG_FLOAT => {
            let n = f64::from_bits(val.raw as u64);
            if n < 0.0 || !n.is_finite() || n.fract() != 0.0 || n >= 18446744073709551616.0 {
                return Err(format!("{} must be a non-negative integer", name));
            }
            Ok(n as u64)
        }
        _ => Err(format!("{} must be a number", name)),
    }
}

/// The largest body a request or response may carry unless `maxBody` says
/// otherwise.
const DEFAULT_MAX_BODY: u64 = 64 * 1024 * 1024;

/// A body size limit in bytes; nil or absent means `DEFAULT_MAX_BODY`.
fn max_body_arg(args: &[NykVal], index: usize) -> Result<u64, String> {
    match args.get(index) {
        None => Ok(DEFAULT_MAX_BODY),
        Some(&v) if v.tag == TAG_NIL => Ok(DEFAULT_MAX_BODY),
        _ => integer_arg(args, index, "maxBody"),
    }
}

/// A timeout in seconds; nil, absent or zero means "no timeout".
fn timeout_arg(args: &[NykVal], index: usize, name: &str) -> Result<Option<Duration>, String> {
    let value = arg(args, index);
    if value.tag == TAG_NIL {
        return Ok(None);
    }
    let seconds = number(value).ok_or_else(|| format!("{} must be a number", name))?;
    if seconds < 0.0 || !seconds.is_finite() {
        return Err(format!("{} must be a non-negative number of seconds", name));
    }
    if seconds == 0.0 {
        return Ok(None);
    }
    Ok(Some(Duration::from_secs_f64(seconds)))
}

fn bool_arg(args: &[NykVal], index: usize, name: &str, default: bool) -> Result<bool, String> {
    match args.get(index) {
        None => Ok(default),
        Some(&v) if v.tag == TAG_NIL => Ok(default),
        Some(&v) if v.tag == TAG_BOOL => Ok(v.raw != 0),
        Some(&v) => Err(format!("{} must be a boolean, got {}", name, v.type_name())),
    }
}

/// Validates an RFC 9110 header field name token and rejects CRLF/NUL.
fn validate_header_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || !name.bytes().all(|b| {
            matches!(
                b,
                b'!' | b'#'
                    | b'$'
                    | b'%'
                    | b'&'
                    | b'\''
                    | b'*'
                    | b'+'
                    | b'-'
                    | b'.'
                    | b'^'
                    | b'_'
                    | b'`'
                    | b'|'
                    | b'~'
                    | b'0'..=b'9'
                    | b'A'..=b'Z'
                    | b'a'..=b'z'
            )
        })
    {
        return Err(format!("invalid header name `{}`", name));
    }
    Ok(())
}

/// Rejects CR, LF and NUL bytes in header values to prevent HTTP response
/// splitting and header injection.
fn validate_header_value(name: &str, value: &str) -> Result<(), String> {
    if value.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
        return Err(format!(
            "header `{}` value must not contain CR, LF or NUL bytes",
            name
        ));
    }
    Ok(())
}

fn scalar_header_value(key: &str, value: NykVal) -> Result<String, String> {
    let text = match value.tag {
        TAG_STRING => String::from_utf8_lossy(bytes_of(value).unwrap_or(&[])).into_owned(),
        TAG_INT | TAG_FLOAT => String::from_utf8_lossy(&to_text(value)).into_owned(),
        _ => {
            return Err(format!(
                "header `{}` must be a string or a number, got {}",
                key,
                value.type_name()
            ));
        }
    };
    validate_header_value(key, &text)?;
    Ok(text)
}

/// Reads a `{ name = value }` table of headers; nil is an empty set. Values
/// may be strings, numbers, or (for repeated headers such as `Set-Cookie`) a
/// non-empty array of strings or numbers.
fn headers_arg(args: &[NykVal], index: usize, name: &str) -> Result<Vec<(String, String)>, String> {
    let table = match args.get(index) {
        None => return Ok(Vec::new()),
        Some(&v) if v.tag == TAG_NIL => return Ok(Vec::new()),
        // SAFETY: table values come from this runtime.
        Some(&v) if v.tag == TAG_TABLE => unsafe { &*(v.raw as usize as *const Table) },
        Some(&value) => {
            return Err(format!(
                "{} must be a table, got {}",
                name,
                value.type_name()
            ));
        }
    };
    let mut pairs: Vec<(String, NykVal)> = table
        .hash
        .values()
        .filter_map(|&(k, v)| {
            if k.tag == TAG_STRING {
                Some((
                    String::from_utf8_lossy(bytes_of(k).unwrap_or(&[])).into_owned(),
                    v,
                ))
            } else {
                None
            }
        })
        .collect();
    // Deterministic key order makes requests and responses reproducible.
    pairs.sort_by(|(a, _), (b, _)| a.cmp(b));
    let mut headers: Vec<(String, String)> = Vec::new();
    for (key, value) in pairs {
        validate_header_name(&key)?;
        if value.tag == TAG_TABLE {
            // SAFETY: table values come from this runtime.
            let list = unsafe { &*(value.raw as usize as *const Table) };
            if list.array.is_empty() || !list.hash.is_empty() {
                return Err(format!(
                    "header `{}` must be a string, a number or a non-empty array of strings",
                    key
                ));
            }
            for &item in &list.array {
                headers.push((key.clone(), scalar_header_value(&key, item)?));
            }
        } else {
            headers.push((key.clone(), scalar_header_value(&key, value)?));
        }
    }
    Ok(headers)
}

/// Builds a `{ name = { value1, value2, ... } }` table preserving every header
/// occurrence verbatim (needed for multiple `Set-Cookie` headers).
fn multi_headers_table<'a>(headers: impl Iterator<Item = (&'a str, &'a [u8])>) -> NykVal {
    let mut grouped: HashMap<String, Vec<NykVal>> = HashMap::new();
    for (name, value) in headers {
        let lower = name.to_ascii_lowercase();
        let text = String::from_utf8_lossy(value);
        grouped.entry(lower).or_default().push(str_val(&text));
    }
    let mut table = Table::default();
    for (name, values) in grouped {
        let arr = Table {
            array: values,
            frozen: true,
            ..Table::default()
        };
        let _ = table.set(str_val(&name), table_of(arr));
    }
    table_of(table)
}

fn optional_body_arg(args: &[NykVal], index: usize, name: &str) -> Result<Option<Vec<u8>>, String> {
    match args.get(index) {
        None => Ok(None),
        Some(&v) if v.tag == TAG_NIL => Ok(None),
        Some(&v) if v.tag == TAG_STRING => Ok(Some(bytes_of(v).unwrap_or(&[]).to_vec())),
        // SAFETY: buffer values come from this runtime.
        Some(&v) if v.tag == TAG_BUFFER => Ok(Some(unsafe { buffer_bytes(v) }.clone())),
        Some(&v) => Err(format!(
            "{} must be a string or a buffer, got {}",
            name,
            v.type_name()
        )),
    }
}

/// Builds a `{ name = value }` table with lower-cased names. Repeated headers
/// are joined with `", "` as RFC 9110 allows.
fn headers_table<'a>(headers: impl Iterator<Item = (&'a str, &'a [u8])>) -> NykVal {
    let mut merged: Vec<(String, String)> = Vec::new();
    for (name, value) in headers {
        let name = name.to_ascii_lowercase();
        let value = String::from_utf8_lossy(value);
        match merged.iter_mut().find(|(existing, _)| *existing == name) {
            Some((_, existing)) => {
                existing.push_str(", ");
                existing.push_str(&value);
            }
            None => merged.push((name, value.into_owned())),
        }
    }
    let mut table = Table::default();
    for (name, value) in merged {
        let _ = table.set(str_val(&name), str_val(&value));
    }
    table_of(table)
}

/// Neyuki strings are UTF-8, so bodies that are not valid UTF-8 have their
/// offending bytes replaced with U+FFFD rather than failing the request.
fn bytes_to_string(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes)
        .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned())
}

fn record(fields: Vec<(&str, NykVal)>) -> NykVal {
    let mut table = Table::default();
    for (name, value) in fields {
        let _ = table.set(str_val(name), value);
    }
    table_of(table)
}

/// The shared `ureq` client agent, matching the VM's configuration.
fn agent() -> &'static ureq::Agent {
    static AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    AGENT.get_or_init(|| {
        let tls = ureq::tls::TlsConfig::builder()
            .provider(ureq::tls::TlsProvider::NativeTls)
            .root_certs(ureq::tls::RootCerts::PlatformVerifier)
            .build();
        ureq::config::Config::builder()
            .tls_config(tls)
            .http_status_as_error(false)
            .max_idle_connections(64)
            .max_idle_connections_per_host(background::MAX_WORKERS)
            .build()
            .new_agent()
    })
}

/// The largest chunk one `__http_read` call hands back.
const MAX_READ: u64 = 16 * 1024 * 1024;

/// How much `__http_read` reads when no size is given.
const DEFAULT_READ: u64 = 64 * 1024;

struct RequestSpec {
    method: String,
    url: String,
    headers: Vec<(String, String)>,
    body: Option<Vec<u8>>,
    timeout: Option<Duration>,
    follow: bool,
    max_body: u64,
    stream: bool,
}

enum ResponseBody {
    Complete(Vec<u8>),
    Stream(Box<ureq::BodyReader<'static>>),
}

struct RawResponse {
    status: u16,
    url: String,
    headers: Vec<(String, Vec<u8>)>,
    body: ResponseBody,
}

fn perform_request(spec: RequestSpec) -> Result<RawResponse, String> {
    let RequestSpec {
        method,
        url,
        headers,
        body,
        timeout,
        follow,
        max_body,
        stream,
    } = spec;
    let mut builder = ureq::http::Request::builder()
        .method(method.as_str())
        .uri(url.as_str());
    for (name, value) in &headers {
        builder = builder.header(name.as_str(), value.as_str());
    }
    let request = builder
        .body(body.unwrap_or_default())
        .map_err(|err| format!("cannot build request for `{}`: {}", url, err))?;
    let configured = agent()
        .configure_request(request)
        .max_redirects(if follow { 10 } else { 0 });
    let request = if stream {
        configured.timeout_recv_response(timeout).build()
    } else {
        configured.timeout_global(timeout).build()
    };

    let response = agent()
        .run(request)
        .map_err(|err| format!("cannot {} `{}`: {}", method, url, err))?;

    let status = response.status().as_u16();
    let final_url = response.get_uri().to_string();
    let headers = response
        .headers()
        .iter()
        .map(|(name, value)| (name.as_str().to_string(), value.as_bytes().to_vec()))
        .collect();
    let body = response.into_body();
    let body = if stream {
        ResponseBody::Stream(Box::new(body.into_reader()))
    } else {
        let bytes = body
            .into_with_config()
            .limit(max_body.saturating_add(1))
            .read_to_vec()
            .map_err(|err| match err {
                ureq::Error::BodyExceedsLimit(_) => format!(
                    "response from `{}` is larger than maxBody ({} bytes)",
                    url, max_body
                ),
                err => format!("cannot read response from `{}`: {}", url, err),
            })?;
        ResponseBody::Complete(bytes)
    };
    Ok(RawResponse {
        status,
        url: final_url,
        headers,
        body,
    })
}

pub(crate) fn request(args: &[NykVal]) -> Res {
    let spec = RequestSpec {
        method: string_arg(args, 0, "method")?.to_ascii_uppercase(),
        url: string_arg(args, 1, "url")?,
        headers: headers_arg(args, 2, "headers")?,
        body: optional_body_arg(args, 3, "body")?,
        timeout: timeout_arg(args, 4, "timeout")?,
        follow: bool_arg(args, 5, "follow", true)?,
        max_body: max_body_arg(args, 6)?,
        stream: bool_arg(args, 7, "stream", false)?,
    };
    background::run(move || perform_request(spec), finish_request)
}

fn finish_request(raw: RawResponse) -> Res {
    let headers = headers_table(
        raw.headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_slice())),
    );
    let header_values = multi_headers_table(
        raw.headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_slice())),
    );
    let mut fields = vec![
        ("status", integer(u64::from(raw.status))),
        ("headers", headers),
        ("headerValues", header_values),
        ("url", str_val(&raw.url)),
    ];
    match raw.body {
        ResponseBody::Complete(bytes) => match String::from_utf8(bytes) {
            Ok(text) => {
                fields.push(("body", str_val(&text)));
            }
            Err(err) => {
                let raw_bytes = err.into_bytes();
                let lossy = String::from_utf8_lossy(&raw_bytes).into_owned();
                fields.push(("body", str_val(&lossy)));
                fields.push(("bytes", new_buffer(raw_bytes)));
            }
        },
        ResponseBody::Stream(reader) => {
            let id = next_id();
            STREAMS.with(|streams| streams.borrow_mut().insert(id, Some(*reader)));
            fields.push(("stream", integer(id)));
        }
    }
    Ok(vec![record(fields)])
}

pub(crate) fn read(args: &[NykVal]) -> Res {
    let id = integer_arg(args, 0, "stream")?;
    let size = match args.get(1) {
        None => DEFAULT_READ,
        Some(&v) if v.tag == TAG_NIL => DEFAULT_READ,
        _ => integer_arg(args, 1, "size")?,
    };
    if size == 0 || size > MAX_READ {
        return Err(format!("size must be between 1 and {} bytes", MAX_READ));
    }
    let mut reader = STREAMS.with(|streams| match streams.borrow_mut().get_mut(&id) {
        None => Err("stream is closed".to_string()),
        Some(slot) => slot
            .take()
            .ok_or_else(|| "stream is already being read".to_string()),
    })?;
    background::run(
        move || {
            let mut chunk = vec![0; size as usize];
            let read = loop {
                match reader.read(&mut chunk) {
                    Ok(read) => break Ok(read),
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(err) => break Err(format!("cannot read response body: {}", err)),
                }
            };
            Ok((
                reader,
                read.map(|read| {
                    chunk.truncate(read);
                    chunk
                }),
            ))
        },
        move |(reader, chunk)| {
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(err) => {
                    STREAMS.with(|streams| streams.borrow_mut().remove(&id));
                    return Err(err);
                }
            };
            STREAMS.with(|streams| {
                let mut streams = streams.borrow_mut();
                if chunk.is_empty() || !streams.contains_key(&id) {
                    streams.remove(&id);
                } else {
                    streams.insert(id, Some(reader));
                }
            });
            if chunk.is_empty() {
                return Ok(vec![NykVal::NIL]);
            }
            Ok(vec![new_buffer(chunk)])
        },
    )
}

pub(crate) fn end(args: &[NykVal]) -> Res {
    let id = integer_arg(args, 0, "stream")?;
    STREAMS.with(|streams| streams.borrow_mut().remove(&id));
    Ok(vec![NykVal::NIL])
}

pub(crate) fn listen(args: &[NykVal]) -> Res {
    let host = string_arg(args, 0, "host")?;
    let port = integer_arg(args, 1, "port")?;
    let max_body = max_body_arg(args, 2)?;
    if port > u64::from(u16::MAX) {
        return Err(format!("port {} is out of range (0-65535)", port));
    }
    let address = format!("{}:{}", host, port);
    let server = tiny_http::Server::http(&address)
        .map_err(|err| format!("cannot listen on `{}`: {}", address, err))?;
    let bound_port = server
        .server_addr()
        .to_ip()
        .map(|addr| u64::from(addr.port()))
        .unwrap_or(port);
    let id = next_id();
    SERVERS.with(|servers| {
        servers
            .borrow_mut()
            .insert(id, (Arc::new(server), max_body))
    });
    Ok(vec![integer(id), integer(bound_port)])
}

fn is_upgrade(request: &tiny_http::Request) -> bool {
    request.headers().iter().any(|header| {
        header.field.equiv("Upgrade")
            || (header.field.equiv("Connection")
                && header
                    .value
                    .as_str()
                    .to_ascii_lowercase()
                    .contains("upgrade"))
    })
}

enum RequestBody {
    Complete(Vec<u8>),
    TooLarge,
    Incomplete,
}

fn read_request_body(request: &mut tiny_http::Request, max_body: u64) -> RequestBody {
    let declared = request.body_length().map(|length| length as u64);
    if declared.is_some_and(|length| length > max_body) {
        return RequestBody::TooLarge;
    }
    let limit = if is_upgrade(request) {
        match declared {
            Some(length) => length,
            None => return RequestBody::Complete(Vec::new()),
        }
    } else {
        max_body.saturating_add(1)
    };
    let mut bytes = Vec::new();
    if request
        .as_reader()
        .take(limit)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return RequestBody::Incomplete;
    }
    let read = bytes.len() as u64;
    if read > max_body {
        RequestBody::TooLarge
    } else if declared.is_some_and(|length| read < length) {
        RequestBody::Incomplete
    } else {
        RequestBody::Complete(bytes)
    }
}

pub(crate) fn accept(args: &[NykVal]) -> Res {
    let id = integer_arg(args, 0, "server")?;
    let timeout = timeout_arg(args, 1, "timeout")?;
    let (server, max_body) = SERVERS.with(|servers| {
        servers
            .borrow()
            .get(&id)
            .map(|(server, max_body)| (server.clone(), *max_body))
            .ok_or_else(|| "server is closed".to_string())
    })?;
    background::run(
        move || accept_request(&server, max_body, timeout),
        |accepted| {
            Ok(vec![match accepted {
                Some((request, bytes)) => park_request(request, bytes),
                None => NykVal::NIL,
            }])
        },
    )
}

fn accept_request(
    server: &tiny_http::Server,
    max_body: u64,
    timeout: Option<Duration>,
) -> Result<Option<(tiny_http::Request, Vec<u8>)>, String> {
    let deadline = timeout.map(|duration| std::time::Instant::now() + duration);
    loop {
        let received = match deadline {
            Some(deadline) => {
                server.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
            }
            None => server.recv().map(Some),
        }
        .map_err(|err| match err.to_string().as_str() {
            "thread unblocked" => "server is closed".to_string(),
            _ => format!("cannot accept request: {}", err),
        })?;
        let Some(mut request) = received else {
            return Ok(None);
        };
        match read_request_body(&mut request, max_body) {
            RequestBody::Complete(bytes) => return Ok(Some((request, bytes))),
            RequestBody::TooLarge => {
                let _ = request.respond(tiny_http::Response::empty(413));
            }
            RequestBody::Incomplete => {}
        }
    }
}

fn park_request(request: tiny_http::Request, bytes: Vec<u8>) -> NykVal {
    let headers = headers_table(
        request
            .headers()
            .iter()
            .map(|header| (header.field.as_str().as_str(), header.value.as_bytes())),
    );
    let remote = match request.remote_addr() {
        Some(addr) => str_val(&addr.to_string()),
        None => NykVal::NIL,
    };
    let request_id = next_id();
    let table = record(vec![
        ("id", integer(request_id)),
        ("method", str_val(request.method().as_str())),
        ("path", str_val(request.url())),
        ("headers", headers),
        ("body", str_val(&bytes_to_string(bytes.clone()))),
        ("remote", remote),
    ]);
    PENDING.with(|pending| pending.borrow_mut().insert(request_id, (request, bytes)));
    table
}

pub(crate) fn respond(args: &[NykVal]) -> Res {
    let id = integer_arg(args, 0, "request")?;
    let status = integer_arg(args, 1, "status")?;
    if !(100..=999).contains(&status) {
        return Err(format!("invalid status code {}", status));
    }
    let headers = headers_arg(args, 2, "headers")?;
    let body = optional_body_arg(args, 3, "body")?.unwrap_or_default();

    let (request, _) = PENDING
        .with(|pending| pending.borrow_mut().remove(&id))
        .ok_or_else(|| "request was already answered".to_string())?;

    let mut response =
        tiny_http::Response::from_data(body).with_status_code(tiny_http::StatusCode(status as u16));
    for (name, value) in headers {
        let header = tiny_http::Header::from_bytes(name.as_bytes(), value.as_bytes())
            .map_err(|_| format!("invalid header `{}: {}`", name, value))?;
        response.add_header(header);
    }
    request
        .respond(response)
        .map_err(|err| format!("cannot send response: {}", err))?;
    Ok(vec![NykVal::NIL])
}

pub(crate) fn close(args: &[NykVal]) -> Res {
    let id = integer_arg(args, 0, "server")?;
    let Some((server, _)) = SERVERS.with(|servers| servers.borrow_mut().remove(&id)) else {
        return Ok(vec![NykVal::bool(false)]);
    };
    let address = server.server_addr().to_ip();
    for _ in 1..Arc::strong_count(&server) {
        server.unblock();
    }
    drop(server);
    if let Some(address) = address {
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while TcpListener::bind(address).is_err() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    Ok(vec![NykVal::bool(true)])
}

const HOP_BY_HOP_REQUEST: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "host",
    "content-length",
    "accept-encoding",
];

const HOP_BY_HOP_RESPONSE: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "content-length",
    "content-encoding",
];

pub(crate) fn proxy(args: &[NykVal]) -> Res {
    let id = integer_arg(args, 0, "request")?;
    let base = string_arg(args, 1, "target")?;
    let timeout = timeout_arg(args, 2, "timeout")?;

    let (request, body) = PENDING
        .with(|pending| pending.borrow_mut().remove(&id))
        .ok_or_else(|| "request was already answered".to_string())?;
    let method = request.method().as_str().to_ascii_uppercase();
    let url = format!("{}{}", base.trim_end_matches('/'), request.url());

    background::run(
        move || match proxy_upstream(&request, &method, &url, body, timeout) {
            Ok(response) => request
                .respond(response)
                .map_err(|err| format!("cannot send response: {}", err)),
            Err(err) => {
                let message = format!(
                    "cannot forward {} {} to `{}`: {}",
                    method,
                    request.url(),
                    url,
                    err
                );
                let reply = tiny_http::Response::from_string(format!("Bad Gateway: {}\n", message))
                    .with_status_code(tiny_http::StatusCode(502))
                    .with_header(
                        tiny_http::Header::from_bytes("Content-Type", "text/plain; charset=utf-8")
                            .expect("static header is valid"),
                    );
                let _ = request.respond(reply);
                Err(message)
            }
        },
        |()| Ok(vec![NykVal::NIL]),
    )
}

fn proxy_upstream(
    request: &tiny_http::Request,
    method: &str,
    url: &str,
    body: Vec<u8>,
    timeout: Option<Duration>,
) -> Result<tiny_http::Response<std::io::Cursor<Vec<u8>>>, String> {
    let mut builder = ureq::http::Request::builder().method(method).uri(url);
    for header in request.headers() {
        let name = header.field.as_str().as_str();
        if HOP_BY_HOP_REQUEST.contains(&name.to_ascii_lowercase().as_str()) {
            continue;
        }
        builder = builder.header(name, header.value.as_bytes());
    }
    let upstream = builder
        .body(body)
        .map_err(|err| format!("cannot build request: {}", err))?;
    let upstream = agent()
        .configure_request(upstream)
        .timeout_global(timeout)
        .max_redirects(0)
        .build();
    let mut response = agent().run(upstream).map_err(|err| err.to_string())?;

    let status = response.status().as_u16();
    let mut headers = Vec::new();
    for (name, value) in response.headers() {
        if HOP_BY_HOP_RESPONSE.contains(&name.as_str()) {
            continue;
        }
        if let Ok(header) =
            tiny_http::Header::from_bytes(name.as_str().as_bytes(), value.as_bytes())
        {
            headers.push(header);
        }
    }
    let bytes = response
        .body_mut()
        .with_config()
        .limit(DEFAULT_MAX_BODY + 1)
        .read_to_vec()
        .map_err(|err| format!("cannot read response: {}", err))?;

    let length = bytes.len();
    Ok(tiny_http::Response::new(
        tiny_http::StatusCode(status),
        headers,
        std::io::Cursor::new(bytes),
        Some(length),
        None,
    ))
}

fn pipe(from: Arc<TcpStream>, to: Arc<TcpStream>) {
    let _ = std::io::copy(&mut &*from, &mut &*to);
    let _ = (&*to).flush();
    let _ = to.shutdown(Shutdown::Write);
}

fn relay(client: TcpStream, target: &str) {
    let Ok(addresses) = target.to_socket_addrs() else {
        return;
    };
    let Some(upstream) = addresses
        .into_iter()
        .find_map(|address| TcpStream::connect_timeout(&address, Duration::from_secs(10)).ok())
    else {
        return;
    };
    let _ = client.set_nodelay(true);
    let _ = upstream.set_nodelay(true);
    let client = Arc::new(client);
    let upstream = Arc::new(upstream);
    let (client_reader, upstream_writer) = (client.clone(), upstream.clone());
    std::thread::spawn(move || pipe(client_reader, upstream_writer));
    pipe(upstream, client);
}

pub(crate) fn forward(args: &[NykVal]) -> Res {
    let host = string_arg(args, 0, "host")?;
    let port = integer_arg(args, 1, "port")?;
    let target_host = string_arg(args, 2, "target host")?;
    let target_port = integer_arg(args, 3, "target port")?;
    if port > u64::from(u16::MAX) {
        return Err(format!("port {} is out of range (0-65535)", port));
    }
    if target_port == 0 || target_port > u64::from(u16::MAX) {
        return Err(format!(
            "target port {} is out of range (1-65535)",
            target_port
        ));
    }
    let address = format!("{}:{}", host, port);
    let listener = TcpListener::bind(&address)
        .map_err(|err| format!("cannot listen on `{}`: {}", address, err))?;
    let bound = listener
        .local_addr()
        .map_err(|err| format!("cannot listen on `{}`: {}", address, err))?;
    let target = format!("{}:{}", target_host, target_port);

    let stop = Arc::new(AtomicBool::new(false));
    let thread = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            for connection in listener.incoming() {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                match connection {
                    Ok(client) => {
                        let target = target.clone();
                        std::thread::spawn(move || relay(client, &target));
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(10)),
                }
            }
        })
    };

    let id = next_id();
    FORWARDS.with(|forwards| {
        forwards.borrow_mut().insert(
            id,
            Forward {
                stop,
                address: bound,
                thread: Some(thread),
            },
        )
    });
    Ok(vec![integer(id), integer(u64::from(bound.port()))])
}

pub(crate) fn forward_wait(args: &[NykVal]) -> Res {
    let id = integer_arg(args, 0, "forward")?;
    let timeout = timeout_arg(args, 1, "timeout")?;
    let deadline = timeout.map(|duration| std::time::Instant::now() + duration);
    loop {
        let running = FORWARDS.with(|forwards| {
            forwards.borrow().get(&id).map(|forward| {
                forward
                    .thread
                    .as_ref()
                    .is_some_and(|thread| !thread.is_finished())
            })
        });
        let Some(running) = running else {
            return Err("forward is closed".to_string());
        };
        if !running {
            return Ok(vec![NykVal::bool(false)]);
        }
        let step = match deadline {
            Some(deadline) => {
                let now = std::time::Instant::now();
                if now >= deadline {
                    return Ok(vec![NykVal::bool(true)]);
                }
                (deadline - now).min(Duration::from_millis(100))
            }
            None => Duration::from_millis(100),
        };
        std::thread::sleep(step);
    }
}

pub(crate) fn unforward(args: &[NykVal]) -> Res {
    let id = integer_arg(args, 0, "forward")?;
    let Some(mut forward) = FORWARDS.with(|forwards| forwards.borrow_mut().remove(&id)) else {
        return Ok(vec![NykVal::bool(false)]);
    };
    forward.stop.store(true, Ordering::SeqCst);
    let mut wake = forward.address;
    if wake.ip().is_unspecified() {
        wake.set_ip(if wake.is_ipv4() {
            std::net::Ipv4Addr::LOCALHOST.into()
        } else {
            std::net::Ipv6Addr::LOCALHOST.into()
        });
    }
    let woken = TcpStream::connect_timeout(&wake, Duration::from_secs(1)).is_ok();
    if let Some(thread) = forward.thread.take()
        && woken
    {
        let _ = thread.join();
    }
    Ok(vec![NykVal::bool(true)])
}

pub(crate) fn url_encode(args: &[NykVal]) -> Res {
    let text = string_arg(args, 0, "s")?;
    let mut encoded = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char);
            }
            _ => encoded.push_str(&format!("%{:02X}", byte)),
        }
    }
    Ok(vec![str_val(&encoded)])
}

pub(crate) fn url_decode(args: &[NykVal]) -> Res {
    let text = string_arg(args, 0, "s")?;
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                let code = bytes
                    .get(index + 1..index + 3)
                    .and_then(|pair| std::str::from_utf8(pair).ok())
                    .and_then(|pair| u8::from_str_radix(pair, 16).ok())
                    .ok_or_else(|| format!("invalid percent-escape at byte {}", index + 1))?;
                decoded.push(code);
                index += 3;
            }
            b'+' => {
                decoded.push(b' ');
                index += 1;
            }
            byte => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    Ok(vec![str_val(&bytes_to_string(decoded))])
}

fn percent_decode_path(text: &str) -> Result<String, String> {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let code = bytes
                .get(index + 1..index + 3)
                .and_then(|pair| std::str::from_utf8(pair).ok())
                .and_then(|pair| u8::from_str_radix(pair, 16).ok())
                .ok_or_else(|| format!("invalid percent-escape at byte {}", index + 1))?;
            if code == 0 {
                return Err("path must not contain NUL bytes".to_string());
            }
            decoded.push(code);
            index += 3;
        } else {
            if bytes[index] == 0 {
                return Err("path must not contain NUL bytes".to_string());
            }
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    Ok(bytes_to_string(decoded))
}

pub(crate) fn path_decode(args: &[NykVal]) -> Res {
    let text = string_arg(args, 0, "s")?;
    Ok(vec![str_val(&percent_decode_path(&text)?)])
}

fn format_http_date(seconds: i64) -> Result<String, String> {
    let ts = Timestamp::from_second(seconds)
        .map_err(|_| format!("timestamp {} is out of range", seconds))?;
    let dt = TimeZone::UTC.to_datetime(ts);
    let wday = match dt.weekday() {
        jiff::civil::Weekday::Monday => "Mon",
        jiff::civil::Weekday::Tuesday => "Tue",
        jiff::civil::Weekday::Wednesday => "Wed",
        jiff::civil::Weekday::Thursday => "Thu",
        jiff::civil::Weekday::Friday => "Fri",
        jiff::civil::Weekday::Saturday => "Sat",
        jiff::civil::Weekday::Sunday => "Sun",
    };
    let month = match dt.month() {
        1 => "Jan",
        2 => "Feb",
        3 => "Mar",
        4 => "Apr",
        5 => "May",
        6 => "Jun",
        7 => "Jul",
        8 => "Aug",
        9 => "Sep",
        10 => "Oct",
        11 => "Nov",
        12 => "Dec",
        _ => "Jan",
    };
    Ok(format!(
        "{}, {:02} {} {:04} {:02}:{:02}:{:02} GMT",
        wday,
        dt.day(),
        month,
        dt.year(),
        dt.hour(),
        dt.minute(),
        dt.second()
    ))
}

pub(crate) fn date(args: &[NykVal]) -> Res {
    let seconds = int_arg(args, 0, "seconds")?;
    Ok(vec![str_val(&format_http_date(seconds)?)])
}

fn mime_for_path(path: &Path) -> &'static str {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return "application/octet-stream";
    };
    match ext.to_ascii_lowercase().as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" | "cjs" => "text/javascript; charset=utf-8",
        "json" | "map" => "application/json; charset=utf-8",
        "txt" | "log" => "text/plain; charset=utf-8",
        "md" | "markdown" => "text/markdown; charset=utf-8",
        "csv" => "text/csv; charset=utf-8",
        "xml" => "application/xml; charset=utf-8",
        "yaml" | "yml" => "application/yaml; charset=utf-8",
        "toml" => "application/toml; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "bmp" => "image/bmp",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "wasm" => "application/wasm",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        "tar" => "application/x-tar",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "flac" => "audio/flac",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        _ => "application/octet-stream",
    }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn forbidden_static() -> NykVal {
    record(vec![("status", str_val("forbidden"))])
}

pub(crate) fn resolve_static(args: &[NykVal]) -> Res {
    let root = string_arg(args, 0, "root")?;
    if root.is_empty() || root.contains('\0') {
        return Err("root must be a non-empty valid directory path".to_string());
    }
    let req_path = string_arg(args, 1, "reqPath")?;
    let index_file = optional_string_arg(args, 2, "index")?;
    let dotfiles = optional_string_arg(args, 3, "dotfiles")?.unwrap_or_else(|| "deny".to_string());
    if !matches!(dotfiles.as_str(), "deny" | "ignore" | "allow") {
        return Err(format!(
            "invalid dotfiles policy `{}` (expected deny, ignore or allow)",
            dotfiles
        ));
    }
    if let Some(ref idx) = index_file
        && !idx.is_empty()
        && (idx.contains('/')
            || idx.contains('\\')
            || idx.contains('\0')
            || idx == "."
            || idx == "..")
    {
        return Err("index must be a plain filename".to_string());
    }

    let decoded = if bool_arg(args, 4, "alreadyDecoded", false)? {
        if req_path.contains('\0') {
            return Ok(vec![forbidden_static()]);
        }
        req_path.clone()
    } else {
        match percent_decode_path(&req_path) {
            Ok(p) => p,
            Err(_) => return Ok(vec![forbidden_static()]),
        }
    };
    if decoded.contains('\\') {
        return Ok(vec![forbidden_static()]);
    }

    let mut segments: Vec<&str> = Vec::new();
    for seg in decoded.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Ok(vec![forbidden_static()]);
        }
        if seg.starts_with('.') {
            match dotfiles.as_str() {
                "deny" => return Ok(vec![forbidden_static()]),
                "ignore" => return Ok(vec![NykVal::NIL]),
                _ => {}
            }
        }
        segments.push(seg);
    }

    // Check embedded assets first (apps built with `neyuki build --native`).
    let root_trimmed = root.trim_end_matches(['/', '\\']);
    let mut bundled_key = if root_trimmed.is_empty() || root_trimmed == "." {
        segments.join("/")
    } else if segments.is_empty() {
        root_trimmed.to_string()
    } else {
        format!("{}/{}", root_trimmed, segments.join("/"))
    };
    if matches!(fslib::entry(&bundled_key), Some(fslib::Entry::Dir)) {
        if let Some(ref idx) = index_file
            && !idx.is_empty()
        {
            if bundled_key.is_empty() {
                bundled_key = idx.clone();
            } else {
                bundled_key.push('/');
                bundled_key.push_str(idx);
            }
        } else {
            return Ok(vec![NykVal::NIL]);
        }
    }
    if let Some(fslib::Entry::File(bytes)) = fslib::entry(&bundled_key) {
        let size = bytes.len() as u64;
        let etag = format!("W/\"{:x}-{:x}\"", size, fnv1a_64(bytes));
        let mime = mime_for_path(Path::new(&bundled_key));
        return Ok(vec![record(vec![
            ("status", str_val("ok")),
            ("bundled", NykVal::bool(true)),
            ("path", str_val(&bundled_key)),
            ("size", integer(size)),
            ("etag", str_val(&etag)),
            ("contentType", str_val(mime)),
        ])]);
    }

    let Ok(canon_root) = fs::canonicalize(&root) else {
        return Ok(vec![NykVal::NIL]);
    };
    if !canon_root.is_dir() {
        return Ok(vec![NykVal::NIL]);
    }

    let mut candidate = canon_root.clone();
    for seg in &segments {
        candidate.push(seg);
    }
    if candidate.is_dir() {
        if let Some(ref idx) = index_file
            && !idx.is_empty()
        {
            candidate.push(idx);
        } else {
            return Ok(vec![NykVal::NIL]);
        }
    }
    if !candidate.exists() {
        return Ok(vec![NykVal::NIL]);
    }
    let Ok(canon_target) = fs::canonicalize(&candidate) else {
        return Ok(vec![NykVal::NIL]);
    };
    if !canon_target.starts_with(&canon_root) {
        return Ok(vec![forbidden_static()]);
    }
    let Ok(meta) = fs::metadata(&canon_target) else {
        return Ok(vec![NykVal::NIL]);
    };
    if !meta.is_file() {
        return Ok(vec![NykVal::NIL]);
    }
    let target_str = canon_target
        .to_str()
        .ok_or_else(|| "static file path is not valid UTF-8".to_string())?
        .to_string();

    let size = meta.len();
    let (mtime_secs, mtime_nanos) = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or((0, 0), |d| (d.as_secs(), d.subsec_nanos()));
    let etag = format!("W/\"{:x}-{:x}-{:x}\"", size, mtime_secs, mtime_nanos);
    let mime = mime_for_path(&canon_target);

    Ok(vec![record(vec![
        ("status", str_val("ok")),
        ("bundled", NykVal::bool(false)),
        ("path", str_val(&target_str)),
        ("size", integer(size)),
        ("etag", str_val(&etag)),
        ("contentType", str_val(mime)),
    ])])
}

pub(crate) fn respond_file(args: &[NykVal]) -> Res {
    let id = integer_arg(args, 0, "request")?;
    let status = integer_arg(args, 1, "status")?;
    if !(100..=999).contains(&status) {
        return Err(format!("invalid status code {}", status));
    }
    let headers = headers_arg(args, 2, "headers")?;
    let path = string_arg(args, 3, "path")?;
    let is_bundled = bool_arg(args, 4, "isBundled", false)?;
    let head_only = bool_arg(args, 5, "headOnly", false)?;

    let has_content_length = headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("content-length"));

    let mut prepared_headers: Vec<tiny_http::Header> = Vec::with_capacity(headers.len() + 1);
    for (name, value) in headers {
        let header = tiny_http::Header::from_bytes(name.as_bytes(), value.as_bytes())
            .map_err(|_| format!("invalid header `{}: {}`", name, value))?;
        prepared_headers.push(header);
    }

    if is_bundled {
        let bytes =
            fslib::embedded(&path).ok_or_else(|| format!("bundled asset `{}` not found", path))?;
        let len = bytes.len();
        let (request, _) = PENDING
            .with(|pending| pending.borrow_mut().remove(&id))
            .ok_or_else(|| "request was already answered".to_string())?;
        let mut response = tiny_http::Response::from_data(if head_only {
            Vec::new()
        } else {
            bytes.to_vec()
        })
        .with_status_code(tiny_http::StatusCode(status as u16));
        for header in prepared_headers {
            response.add_header(header);
        }
        if head_only
            && !has_content_length
            && let Ok(cl) =
                tiny_http::Header::from_bytes("Content-Length", len.to_string().as_bytes())
        {
            response.add_header(cl);
        }
        request
            .respond(response)
            .map_err(|err| format!("cannot send file response: {}", err))?;
        return Ok(vec![NykVal::NIL]);
    }

    let file = fs::File::open(&path).map_err(|err| format!("cannot open `{}`: {}", path, err))?;
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let (request, _) = PENDING
        .with(|pending| pending.borrow_mut().remove(&id))
        .ok_or_else(|| "request was already answered".to_string())?;

    if head_only {
        drop(file);
        let mut response = tiny_http::Response::from_data(Vec::new())
            .with_status_code(tiny_http::StatusCode(status as u16));
        for header in prepared_headers {
            response.add_header(header);
        }
        if !has_content_length
            && let Ok(cl) =
                tiny_http::Header::from_bytes("Content-Length", len.to_string().as_bytes())
        {
            response.add_header(cl);
        }
        request
            .respond(response)
            .map_err(|err| format!("cannot send file response: {}", err))?;
    } else {
        let mut response = tiny_http::Response::from_file(file)
            .with_status_code(tiny_http::StatusCode(status as u16));
        for header in prepared_headers {
            response.add_header(header);
        }
        request
            .respond(response)
            .map_err(|err| format!("cannot send file response: {}", err))?;
    }
    Ok(vec![NykVal::NIL])
}

// ---------------------------------------------------------------------------
// multipart/form-data parser (RFC 7578)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct MultipartLimits {
    max_parts: usize,
    max_field_size: usize,
    max_file_size: usize,
    max_header_bytes: usize,
}

impl Default for MultipartLimits {
    fn default() -> Self {
        Self {
            max_parts: 256,
            max_field_size: 1024 * 1024,
            max_file_size: 16 * 1024 * 1024,
            max_header_bytes: 16 * 1024,
        }
    }
}

fn extract_boundary(content_type: &str) -> Result<Vec<u8>, String> {
    let mut parts = content_type.split(';');
    let media = parts.next().unwrap_or("").trim();
    if !media.eq_ignore_ascii_case("multipart/form-data") {
        return Err(format!(
            "expected multipart/form-data Content-Type, got `{}`",
            media
        ));
    }
    for param in parts {
        let param = param.trim();
        let Some((key, val)) = param.split_once('=') else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case("boundary") {
            continue;
        }
        let raw = val.trim();
        let unquoted = if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
            &raw[1..raw.len() - 1]
        } else {
            raw
        };
        if unquoted.is_empty() || unquoted.len() > 70 {
            return Err("multipart boundary must be between 1 and 70 bytes".to_string());
        }
        if unquoted
            .bytes()
            .any(|b| b < 0x20 || b == 0x7f || b == b'\r' || b == b'\n')
        {
            return Err("multipart boundary contains invalid control bytes".to_string());
        }
        return Ok(unquoted.as_bytes().to_vec());
    }
    Err("missing boundary parameter in multipart/form-data Content-Type".to_string())
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    memchr::memmem::find(haystack, needle)
}

fn parse_disposition(header: &str) -> Result<(String, Option<String>), String> {
    let mut segments = header.split(';');
    let disp_type = segments.next().unwrap_or("").trim();
    if !disp_type.eq_ignore_ascii_case("form-data") {
        return Err(format!(
            "unsupported Content-Disposition `{}` (expected form-data)",
            disp_type
        ));
    }
    let mut name: Option<String> = None;
    let mut filename: Option<String> = None;
    let mut filename_star: Option<String> = None;

    for param in segments {
        let param = param.trim();
        let Some((raw_k, raw_v)) = param.split_once('=') else {
            continue;
        };
        let key = raw_k.trim().to_ascii_lowercase();
        let val = raw_v.trim();
        let decoded_val = if val.len() >= 2 && val.starts_with('"') && val.ends_with('"') {
            let inner = &val[1..val.len() - 1];
            let mut out = String::with_capacity(inner.len());
            let mut chars = inner.chars();
            while let Some(ch) = chars.next() {
                if ch == '\\'
                    && let Some(escaped) = chars.next()
                {
                    out.push(escaped);
                } else {
                    out.push(ch);
                }
            }
            out
        } else {
            val.to_string()
        };
        match key.as_str() {
            "name" => name = Some(decoded_val),
            "filename" => filename = Some(decoded_val),
            "filename*" => {
                if let Some((_, rest)) = decoded_val.split_once("''")
                    && let Ok(decoded) = percent_decode_path(rest)
                {
                    filename_star = Some(decoded);
                }
            }
            _ => {}
        }
    }

    let field_name =
        name.ok_or_else(|| "multipart part is missing Content-Disposition name".to_string())?;
    Ok((field_name, filename_star.or(filename)))
}

fn insert_multi_field(table: &mut Table, key: &str, value: NykVal) {
    let key_val = str_val(key);
    let existing = table.get(key_val);
    if existing.tag == TAG_NIL {
        let _ = table.set(key_val, value);
    } else if existing.tag == TAG_TABLE {
        // SAFETY: table values come from this runtime, and `existing` is a
        // separate table stored inside `table`.
        let arr = unsafe { &mut *(existing.raw as usize as *mut Table) };
        if arr.hash.is_empty() && !arr.array.is_empty() {
            arr.array.push(value);
        } else {
            let list = Table {
                array: vec![existing, value],
                ..Table::default()
            };
            let _ = table.set(key_val, table_of(list));
        }
    } else {
        let list = Table {
            array: vec![existing, value],
            ..Table::default()
        };
        let _ = table.set(key_val, table_of(list));
    }
}

fn parse_multipart_bytes_with_limits(
    body: &[u8],
    content_type: &str,
    limits: MultipartLimits,
) -> Result<NykVal, String> {
    let boundary = extract_boundary(content_type)?;
    let mut dash_boundary = Vec::with_capacity(boundary.len() + 2);
    dash_boundary.extend_from_slice(b"--");
    dash_boundary.extend_from_slice(&boundary);

    let first = find_bytes(body, &dash_boundary)
        .ok_or_else(|| "multipart body does not contain opening boundary".to_string())?;
    let mut pos = first + dash_boundary.len();

    let mut fields = Table::default();
    let mut files = Table::default();
    let mut parts_list: Vec<NykVal> = Vec::new();
    let mut part_count = 0usize;

    loop {
        if body.get(pos..pos + 2) == Some(b"--") {
            break;
        }
        if body.get(pos..pos + 2) == Some(b"\r\n") {
            pos += 2;
        } else if body.get(pos) == Some(&b'\n') {
            pos += 1;
        } else {
            return Err("malformed multipart boundary delimiter".to_string());
        }

        part_count += 1;
        if part_count > limits.max_parts {
            return Err(format!(
                "multipart body exceeds maxParts limit ({})",
                limits.max_parts
            ));
        }

        let remaining = &body[pos..];
        let header_search_len = remaining.len().min(limits.max_header_bytes + 4);
        let header_slice = &remaining[..header_search_len];
        let (header_end, sep_len) = match (
            find_bytes(header_slice, b"\r\n\r\n"),
            find_bytes(header_slice, b"\n\n"),
        ) {
            (Some(a), Some(b)) if a <= b => (a, 4),
            (Some(_), Some(b)) => (b, 2),
            (Some(a), None) => (a, 4),
            (None, Some(b)) => (b, 2),
            (None, None) => {
                return Err(format!(
                    "multipart part headers are unterminated or exceed {} bytes",
                    limits.max_header_bytes
                ));
            }
        };
        if header_end > limits.max_header_bytes {
            return Err(format!(
                "multipart part headers exceed {} bytes",
                limits.max_header_bytes
            ));
        }

        let headers_text = std::str::from_utf8(&remaining[..header_end])
            .map_err(|_| "multipart part headers are not valid UTF-8".to_string())?;
        let mut disposition: Option<String> = None;
        let mut part_ct: Option<String> = None;
        for line in headers_text.lines() {
            let line = line.trim_end_matches('\r');
            if line.is_empty() {
                continue;
            }
            let Some((hname, hval)) = line.split_once(':') else {
                return Err("malformed multipart part header".to_string());
            };
            if hname.trim().eq_ignore_ascii_case("content-disposition") {
                disposition = Some(hval.trim().to_string());
            } else if hname.trim().eq_ignore_ascii_case("content-type") {
                part_ct = Some(hval.trim().to_string());
            }
        }
        let disp_header = disposition
            .ok_or_else(|| "multipart part is missing Content-Disposition".to_string())?;
        let (field_name, filename) = parse_disposition(&disp_header)?;

        let data_start = pos + header_end + sep_len;
        let rest = &body[data_start..];
        let mut lf_delim = Vec::with_capacity(dash_boundary.len() + 1);
        lf_delim.push(b'\n');
        lf_delim.extend_from_slice(&dash_boundary);

        let Some(lf_pos) = find_bytes(rest, &lf_delim) else {
            return Err("unterminated multipart body (missing closing boundary)".to_string());
        };
        let data_end = if lf_pos > 0 && rest[lf_pos - 1] == b'\r' {
            lf_pos - 1
        } else {
            lf_pos
        };
        let next_pos = data_start + lf_pos + lf_delim.len();
        let payload = &rest[..data_end];
        pos = next_pos;

        if let Some(filename) = filename {
            if payload.len() > limits.max_file_size {
                return Err(format!(
                    "uploaded file `{}` exceeds maxFileSize ({} bytes)",
                    field_name, limits.max_file_size
                ));
            }
            let ct = part_ct.unwrap_or_else(|| "application/octet-stream".to_string());
            let file_record = record(vec![
                ("name", str_val(&field_name)),
                ("filename", str_val(&filename)),
                ("contentType", str_val(&ct)),
                ("size", integer(payload.len() as u64)),
                ("data", new_buffer(payload.to_vec())),
            ]);
            insert_multi_field(&mut files, &field_name, file_record);
            parts_list.push(file_record);
        } else {
            if payload.len() > limits.max_field_size {
                return Err(format!(
                    "multipart field `{}` exceeds maxFieldSize ({} bytes)",
                    field_name, limits.max_field_size
                ));
            }
            let text = bytes_to_string(payload.to_vec());
            let ct = part_ct.unwrap_or_else(|| "text/plain".to_string());
            insert_multi_field(&mut fields, &field_name, str_val(&text));
            parts_list.push(record(vec![
                ("name", str_val(&field_name)),
                ("value", str_val(&text)),
                ("contentType", str_val(&ct)),
                ("size", integer(payload.len() as u64)),
            ]));
        }
    }

    Ok(record(vec![
        ("fields", table_of(fields)),
        ("files", table_of(files)),
        ("parts", array(parts_list)),
    ]))
}

pub(crate) fn parse_multipart(args: &[NykVal]) -> Res {
    let content_type = string_arg(args, 1, "contentType")?;
    let mut limits = MultipartLimits::default();
    if args.get(2).is_some_and(|v| v.tag != TAG_NIL) {
        limits.max_parts = integer_arg(args, 2, "maxParts")? as usize;
    }
    if args.get(3).is_some_and(|v| v.tag != TAG_NIL) {
        limits.max_field_size = integer_arg(args, 3, "maxFieldSize")? as usize;
    }
    if args.get(4).is_some_and(|v| v.tag != TAG_NIL) {
        limits.max_file_size = integer_arg(args, 4, "maxFileSize")? as usize;
    }
    if args.get(5).is_some_and(|v| v.tag != TAG_NIL) {
        limits.max_header_bytes = integer_arg(args, 5, "maxHeaderBytes")? as usize;
    }

    let result = match args.first() {
        Some(&v) if v.tag == TAG_INT && v.raw > 0 => {
            let req_id = v.raw as u64;
            PENDING.with(|pending| {
                let map = pending.borrow();
                let (_, raw_bytes) = map
                    .get(&req_id)
                    .ok_or_else(|| "request was already answered".to_string())?;
                parse_multipart_bytes_with_limits(raw_bytes, &content_type, limits)
            })?
        }
        Some(&v) if v.tag == TAG_BUFFER => {
            // SAFETY: buffer values come from this runtime.
            let data = unsafe { buffer_bytes(v) }.clone();
            parse_multipart_bytes_with_limits(&data, &content_type, limits)?
        }
        Some(&v) if v.tag == TAG_STRING => {
            parse_multipart_bytes_with_limits(bytes_of(v).unwrap_or(&[]), &content_type, limits)?
        }
        None => return Err("source must be provided".to_string()),
        Some(&v) if v.tag == TAG_NIL => return Err("source must be provided".to_string()),
        Some(&v) => {
            return Err(format!(
                "source must be a request, buffer or string, got {}",
                v.type_name()
            ));
        }
    };
    Ok(vec![result])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_decode_preserves_plus_and_blocks_nul() {
        assert_eq!(percent_decode_path("c++%20guide").unwrap(), "c++ guide");
        assert!(percent_decode_path("foo%00bar").is_err());
        assert!(percent_decode_path("50%").is_err());
    }

    #[test]
    fn http_date_formats_imf_fixdate() {
        assert_eq!(
            format_http_date(0).unwrap(),
            "Thu, 01 Jan 1970 00:00:00 GMT"
        );
    }

    #[test]
    fn headers_arg_supports_multi_value_and_blocks_crlf() {
        let mut h = Table::default();
        let cookies = Table {
            array: vec![str_val("a=1; HttpOnly"), str_val("b=2; Path=/")],
            ..Table::default()
        };
        let _ = h.set(str_val("set-cookie"), table_of(cookies));
        let parsed = headers_arg(&[table_of(h)], 0, "headers").unwrap();
        assert_eq!(
            parsed,
            vec![
                ("set-cookie".to_string(), "a=1; HttpOnly".to_string()),
                ("set-cookie".to_string(), "b=2; Path=/".to_string()),
            ]
        );

        let mut bad = Table::default();
        let _ = bad.set(str_val("x-test"), str_val("ok\r\nSet-Cookie: evil=1"));
        assert!(headers_arg(&[table_of(bad)], 0, "headers").is_err());
    }

    #[test]
    fn multipart_preserves_binary_bytes_and_enforces_limits() {
        let png_bytes: &[u8] = &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0xff];
        let mut body = Vec::new();
        body.extend_from_slice(b"--bound123\r\n");
        body.extend_from_slice(b"Content-Disposition: form-data; name=\"title\"\r\n\r\n");
        body.extend_from_slice(b"avatar\r\n");
        body.extend_from_slice(b"--bound123\r\n");
        body.extend_from_slice(
            b"Content-Disposition: form-data; name=\"file\"; filename=\"pic.png\"\r\n",
        );
        body.extend_from_slice(b"Content-Type: image/png\r\n\r\n");
        body.extend_from_slice(png_bytes);
        body.extend_from_slice(b"\r\n--bound123--\r\n");

        let parsed = parse_multipart_bytes_with_limits(
            &body,
            "multipart/form-data; boundary=bound123",
            MultipartLimits::default(),
        )
        .unwrap();
        assert_eq!(parsed.tag, TAG_TABLE);
        // SAFETY: parsed is a table returned by this runtime.
        let tbl = unsafe { &*(parsed.raw as usize as *const Table) };
        let files_val = tbl.get(str_val("files"));
        let files = unsafe { &*(files_val.raw as usize as *const Table) };
        let file_val = files.get(str_val("file"));
        let file = unsafe { &*(file_val.raw as usize as *const Table) };
        let data_val = file.get(str_val("data"));
        assert_eq!(data_val.tag, TAG_BUFFER);
        assert_eq!(unsafe { buffer_bytes(data_val) }.as_slice(), png_bytes);

        let small = MultipartLimits {
            max_file_size: 4,
            ..MultipartLimits::default()
        };
        let err = parse_multipart_bytes_with_limits(
            &body,
            "multipart/form-data; boundary=bound123",
            small,
        )
        .unwrap_err();
        assert!(err.contains("maxFileSize"), "{}", err);
    }
}
