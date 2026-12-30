//! The standard library of native builds: the `math`, `string`, `table`,
//! `buffer`, `os`, `coroutine`, `task`, `bit` (also `bit32`), `utf8` and `json`
//! libraries, which are globals and what `require("math")`
//! or `require("@neyuki/math")` return, as in the VM; and the natives
//! (`__io_*`, `__fs_*`, `__net_*`, `__crypto_*`, `__http_*`, `__toml_*`,
//! `__csv_*`, `__yaml_*`, `__ffi_*`) that the bundled `lib/*.nyk` modules are
//! written on, which the compiler builds in like any other module when a script
//! requires them.
//!
//! Every function here is a native (tag `TAG_NATIVE`) whose index follows
//! the core builtins (see `native_entry`). A library is a frozen table of
//! its functions, made on first use; its functions print as
//! `native function(math.floor)`, as the VM's do.

use std::cell::RefCell;
use std::collections::HashMap;

use crate::args::{set_field, table_of};
use crate::{Func, NATIVES, NativeEntry, NykVal, Table};
use crate::{
    bitlib, bufferlib, corolib, cryptolib, csvlib, ffilib, fslib, httplib, iolib, jsonlib, mathlib,
    netlib, oslib, resultlib, single_instance, strlib, tablelib, tasklib, tomllib, utf8lib,
    yamllib,
};

/// A library function: `"<lib>.<name>"` goes into that library's table.
macro_rules! lib {
    ($name:literal, $func:path) => {
        NativeEntry {
            name: $name,
            global: false,
            func: Func::Lib($func),
        }
    };
}

/// A global native of a bundled module (`__fs_read`, ...).
macro_rules! intrinsic {
    ($name:literal, $func:path) => {
        NativeEntry {
            name: $name,
            global: true,
            func: Func::Lib($func),
        }
    };
}

pub(crate) static LIB_NATIVES: &[NativeEntry] = &[
    // bit (also the global bit32)
    lib!("bit.band", bitlib::band),
    lib!("bit.bor", bitlib::bor),
    lib!("bit.bxor", bitlib::bxor),
    lib!("bit.bnot", bitlib::bnot),
    lib!("bit.lshift", bitlib::lshift),
    lib!("bit.rshift", bitlib::rshift),
    lib!("bit.arshift", bitlib::arshift),
    lib!("bit.rol", bitlib::rol),
    lib!("bit.ror", bitlib::ror),
    lib!("bit.btest", bitlib::btest),
    lib!("bit.extract", bitlib::extract),
    lib!("bit.replace", bitlib::replace),
    lib!("bit.tohex", bitlib::tohex),
    lib!("bit.tobit", bitlib::tobit),
    // the built-in enum Result, and `?`
    lib!("Result.Ok", resultlib::ok),
    lib!("Result.Err", resultlib::err),
    intrinsic!("__try_result", resultlib::try_result),
    // coroutine
    lib!("coroutine.create", corolib::create),
    lib!("coroutine.resume", corolib::resume_native),
    lib!("coroutine.yield", corolib::yield_native),
    lib!("coroutine.status", corolib::status),
    lib!("coroutine.running", corolib::running),
    lib!("coroutine.isyieldable", corolib::isyieldable),
    lib!("coroutine.close", corolib::close),
    lib!("coroutine.wrap", corolib::wrap),
    // utf8
    lib!("utf8.char", utf8lib::char),
    lib!("utf8.chars", utf8lib::chars),
    lib!("utf8.codepoint", utf8lib::codepoint),
    lib!("utf8.codes", utf8lib::codes),
    lib!("utf8.len", utf8lib::len),
    lib!("utf8.offset", utf8lib::offset),
    lib!("utf8.sub", utf8lib::sub),
    lib!("utf8 codes iterator", utf8lib::codes_step),
    lib!("utf8 chars iterator", utf8lib::chars_step),
    // json
    lib!("json.encode", jsonlib::encode),
    lib!("json.decode", jsonlib::decode),
    lib!("json.array", jsonlib::json_array),
    lib!("json null tostring", jsonlib::null_tostring),
    // task
    lib!("task.spawn", tasklib::spawn),
    lib!("task.defer", tasklib::defer),
    lib!("task.delay", tasklib::delay),
    lib!("task.wait", tasklib::wait),
    lib!("task.cancel", tasklib::cancel),
    // math
    lib!("math.abs", mathlib::abs),
    lib!("math.acos", mathlib::acos),
    lib!("math.asin", mathlib::asin),
    lib!("math.atan", mathlib::atan),
    lib!("math.atan2", mathlib::atan2),
    lib!("math.cbrt", mathlib::cbrt),
    lib!("math.ceil", mathlib::ceil),
    lib!("math.clamp", mathlib::clamp),
    lib!("math.cos", mathlib::cos),
    lib!("math.cosh", mathlib::cosh),
    lib!("math.deg", mathlib::deg),
    lib!("math.exp", mathlib::exp),
    lib!("math.floor", mathlib::floor),
    lib!("math.fmod", mathlib::fmod),
    lib!("math.frexp", mathlib::frexp),
    lib!("math.isfinite", mathlib::isfinite),
    lib!("math.isinf", mathlib::isinf),
    lib!("math.isnan", mathlib::isnan),
    lib!("math.ldexp", mathlib::ldexp),
    lib!("math.lerp", mathlib::lerp),
    lib!("math.log", mathlib::log),
    lib!("math.log10", mathlib::log10),
    lib!("math.log2", mathlib::log2),
    lib!("math.map", mathlib::map),
    lib!("math.max", mathlib::max),
    lib!("math.min", mathlib::min),
    lib!("math.modf", mathlib::modf),
    lib!("math.noise", mathlib::noise),
    lib!("math.pow", mathlib::pow),
    lib!("math.rad", mathlib::rad),
    lib!("math.random", mathlib::random),
    lib!("math.randomseed", mathlib::randomseed),
    lib!("math.round", mathlib::round),
    lib!("math.sign", mathlib::sign),
    lib!("math.sin", mathlib::sin),
    lib!("math.sinh", mathlib::sinh),
    lib!("math.sqrt", mathlib::sqrt),
    lib!("math.tan", mathlib::tan),
    lib!("math.tanh", mathlib::tanh),
    lib!("math.trunc", mathlib::trunc),
    // string
    lib!("string.byte", strlib::byte),
    lib!("string.char", strlib::char),
    lib!("string.count", strlib::count),
    lib!("string.endswith", strlib::endswith),
    lib!("string.find", strlib::find),
    lib!("string.format", strlib::format),
    lib!("string.gmatch", strlib::gmatch),
    lib!("string.gsub", strlib::gsub),
    lib!("string.len", strlib::len),
    lib!("string.lower", strlib::lower),
    lib!("string.ltrim", strlib::ltrim),
    lib!("string.match", strlib::match_),
    lib!("string.pack", strlib::pack),
    lib!("string.packsize", strlib::packsize),
    lib!("string.rep", strlib::rep),
    lib!("string.reverse", strlib::reverse),
    lib!("string.rtrim", strlib::rtrim),
    lib!("string.split", strlib::split),
    lib!("string.startswith", strlib::startswith),
    lib!("string.sub", strlib::sub),
    lib!("string.trim", strlib::trim),
    lib!("string.unpack", strlib::unpack),
    lib!("string.upper", strlib::upper),
    lib!("gmatch iterator", strlib::gmatch_step),
    // table
    lib!("table.clear", tablelib::clear),
    lib!("table.clone", tablelib::clone),
    lib!("table.concat", tablelib::concat),
    lib!("table.create", tablelib::create),
    lib!("table.find", tablelib::find),
    lib!("table.freeze", tablelib::freeze),
    lib!("table.insert", tablelib::insert),
    lib!("table.isfrozen", tablelib::isfrozen),
    lib!("table.keys", tablelib::keys),
    lib!("table.length", tablelib::length),
    lib!("table.move", tablelib::move_),
    lib!("table.pack", tablelib::pack),
    lib!("table.remove", tablelib::remove),
    lib!("table.sort", tablelib::sort),
    lib!("table.unpack", tablelib::unpack),
    lib!("table.values", tablelib::values),
    // buffer
    lib!("buffer.copy", bufferlib::copy),
    lib!("buffer.create", bufferlib::create),
    lib!("buffer.equal", bufferlib::equal),
    lib!("buffer.fill", bufferlib::fill),
    lib!("buffer.frombase64", bufferlib::frombase64),
    lib!("buffer.fromhex", bufferlib::fromhex),
    lib!("buffer.fromstring", bufferlib::fromstring),
    lib!("buffer.len", bufferlib::len),
    lib!("buffer.readbits", bufferlib::readbits),
    lib!("buffer.readf32", bufferlib::readf32),
    lib!("buffer.readf64", bufferlib::readf64),
    lib!("buffer.readi16", bufferlib::readi16),
    lib!("buffer.readi32", bufferlib::readi32),
    lib!("buffer.readi64", bufferlib::readi64),
    lib!("buffer.readi8", bufferlib::readi8),
    lib!("buffer.readstring", bufferlib::readstring),
    lib!("buffer.readu16", bufferlib::readu16),
    lib!("buffer.readu32", bufferlib::readu32),
    lib!("buffer.readu64", bufferlib::readu64),
    lib!("buffer.readu8", bufferlib::readu8),
    lib!("buffer.resize", bufferlib::resize),
    lib!("buffer.slice", bufferlib::slice),
    lib!("buffer.tobase64", bufferlib::tobase64),
    lib!("buffer.tohex", bufferlib::tohex),
    lib!("buffer.tostring", bufferlib::tostring),
    lib!("buffer.writebits", bufferlib::writebits),
    lib!("buffer.writef32", bufferlib::writef32),
    lib!("buffer.writef64", bufferlib::writef64),
    lib!("buffer.writei16", bufferlib::writei16),
    lib!("buffer.writei32", bufferlib::writei32),
    lib!("buffer.writei64", bufferlib::writei64),
    lib!("buffer.writei8", bufferlib::writei8),
    lib!("buffer.writestring", bufferlib::writestring),
    lib!("buffer.writeu16", bufferlib::writeu16),
    lib!("buffer.writeu32", bufferlib::writeu32),
    lib!("buffer.writeu64", bufferlib::writeu64),
    lib!("buffer.writeu8", bufferlib::writeu8),
    // os
    lib!("os.app", oslib::app),
    lib!("os.args", oslib::args),
    lib!("os.cacheDir", oslib::cache_dir),
    lib!("os.clock", oslib::clock),
    lib!("os.configDir", oslib::config_dir),
    lib!("os.dataDir", oslib::data_dir),
    lib!("os.date", oslib::date),
    lib!("os.difftime", oslib::difftime),
    lib!("os.exit", oslib::exit),
    lib!("os.getenv", oslib::getenv),
    lib!("os.protect", oslib::protect),
    lib!("os.run", oslib::run),
    lib!("os.singleInstance", oslib::single_instance),
    lib!("os.sleep", oslib::sleep),
    lib!("os.spawn", oslib::spawn),
    lib!("os.time", oslib::time),
    lib!("os.unprotect", oslib::unprotect),
    // @neyuki/fs
    intrinsic!("__fs_open", fslib::open),
    intrinsic!("__fs_read", fslib::read),
    intrinsic!("__fs_read_buffer", fslib::read_buffer),
    intrinsic!("__fs_write", fslib::write),
    intrinsic!("__fs_write_buffer", fslib::write_buffer),
    intrinsic!("__fs_exists", fslib::exists),
    intrinsic!("__fs_remove", fslib::remove),
    intrinsic!("__fs_rename", fslib::rename),
    intrinsic!("__fs_mkdir", fslib::mkdir),
    intrinsic!("__fs_list", fslib::list),
    intrinsic!("__fs_isdir", fslib::isdir),
    intrinsic!("__fs_copy", fslib::copy),
    intrinsic!("__fs_info", fslib::info),
    intrinsic!("__fs_cwd", fslib::cwd),
    intrinsic!("__fs_absolute", fslib::absolute),
    // @neyuki/io
    intrinsic!("__io_read_line", iolib::read_line),
    intrinsic!("__io_read_all", iolib::read_all),
    intrinsic!("__io_read_chars", iolib::read_chars),
    intrinsic!("__io_read_number", iolib::read_number),
    intrinsic!("__io_write", iolib::write),
    intrinsic!("__io_flush", iolib::flush),
    intrinsic!("__io_isatty", iolib::isatty),
    // os.spawn & stream connection methods (TLS-free; full @neyuki/net and
    // @neyuki/http natives register on demand via __nyk_init_net / __nyk_init_http)
    lib!("net.read", netlib::conn_read),
    lib!("net.readAvailable", netlib::conn_read_available),
    lib!("net.write", netlib::conn_write),
    lib!("net.atEof", netlib::conn_at_eof),
    lib!("net.close", netlib::conn_close),
    lib!("net.isOpen", netlib::conn_is_open),
    lib!("process.wait", netlib::process_wait),
    lib!("process.kill", netlib::process_kill),
    lib!("process.isRunning", netlib::process_is_running),
    lib!("singleInstance.poll", single_instance::poll),
    lib!("singleInstance.wait", single_instance::wait),
    lib!("singleInstance.isOpen", single_instance::is_open),
    lib!("singleInstance.close", single_instance::close),
    // @neyuki/crypto
    intrinsic!("__crypto_hash", cryptolib::hash),
    intrinsic!("__crypto_hmac", cryptolib::hmac),
    intrinsic!("__crypto_equals", cryptolib::equals),
    intrinsic!("__crypto_pbkdf2", cryptolib::pbkdf2),
    intrinsic!("__crypto_hkdf", cryptolib::hkdf),
    intrinsic!("__crypto_password_hash", cryptolib::password_hash),
    intrinsic!("__crypto_password_verify", cryptolib::password_verify),
    intrinsic!("__crypto_generate_key", cryptolib::generate_key),
    intrinsic!("__crypto_encrypt", cryptolib::encrypt),
    intrinsic!("__crypto_decrypt", cryptolib::decrypt),
    intrinsic!("__crypto_generate_keypair", cryptolib::generate_keypair),
    intrinsic!("__crypto_public_key", cryptolib::public_key),
    intrinsic!("__crypto_sign", cryptolib::sign),
    intrinsic!("__crypto_verify", cryptolib::verify),
    intrinsic!("__crypto_public_encrypt", cryptolib::public_encrypt),
    intrinsic!("__crypto_private_decrypt", cryptolib::private_decrypt),
    intrinsic!("__crypto_shared_secret", cryptolib::shared_secret),
    intrinsic!("__crypto_random_bytes", cryptolib::random_bytes),
    intrinsic!("__crypto_random_int", cryptolib::random_int),
    intrinsic!("__crypto_uuid", cryptolib::uuid),
    intrinsic!("__crypto_encode", cryptolib::encode),
    intrinsic!("__crypto_decode", cryptolib::decode),
    // @neyuki/toml, @neyuki/csv, @neyuki/yaml
    intrinsic!("__toml_decode", tomllib::decode),
    intrinsic!("__toml_encode", tomllib::encode),
    intrinsic!("__csv_decode", csvlib::decode),
    intrinsic!("__csv_encode", csvlib::encode),
    intrinsic!("__yaml_decode", yamllib::decode),
    intrinsic!("__yaml_decode_all", yamllib::decode_all),
    intrinsic!("__yaml_encode", yamllib::encode),
    intrinsic!("__yaml_null", yamllib::null),
    // @neyuki/ffi
    intrinsic!("__ffi_open", ffilib::open),
    intrinsic!("__ffi_call", ffilib::call),
    intrinsic!("__ffi_close", ffilib::close),
    intrinsic!("__ffi_load_extension", ffilib::load_extension),
    intrinsic!("__ffi_ext_call", ffilib::ext_call),
    intrinsic!("__ffi_target", ffilib::target),
    intrinsic!("__ffi_alloc", ffilib::alloc),
    intrinsic!("__ffi_free", ffilib::free),
    intrinsic!("__ffi_read", ffilib::read),
    intrinsic!("__ffi_write", ffilib::write),
    intrinsic!("__ffi_read_cstring", ffilib::read_cstring),
    intrinsic!("__ffi_read_unsafe", ffilib::read_unsafe),
    intrinsic!("__ffi_write_unsafe", ffilib::write_unsafe),
    intrinsic!("__ffi_read_cstring_unsafe", ffilib::read_cstring_unsafe),
    intrinsic!("__ffi_sizeof", ffilib::sizeof),
];

static NET_NATIVES: &[NativeEntry] = &[
    intrinsic!("__net_connect", netlib::connect),
    intrinsic!("__net_connect_pipe", netlib::connect_pipe_native),
    intrinsic!("__net_connect_unix", netlib::connect_unix_native),
    intrinsic!("__net_websocket", netlib::websocket),
    intrinsic!("__net_ws_listen", netlib::ws_listen),
    intrinsic!("__net_udp", netlib::udp),
    lib!("net.ws.send", netlib::ws_send),
    lib!("net.ws.receive", netlib::ws_receive),
    lib!("net.ws.accept", netlib::ws_server_accept),
    lib!("net.ws.close", netlib::ws_server_close),
    lib!("net.ws.isOpen", netlib::ws_server_is_open),
    lib!("net.udp.send", netlib::udp_send),
    lib!("net.udp.sendTo", netlib::udp_send_to),
    lib!("net.udp.receive", netlib::udp_receive),
    lib!("net.udp.connect", netlib::udp_connect),
    lib!("net.udp.joinMulticast", netlib::udp_join_multicast),
    lib!("net.udp.leaveMulticast", netlib::udp_leave_multicast),
    lib!("net.udp.close", netlib::udp_close),
    lib!("net.udp.isOpen", netlib::udp_is_open),
];

static HTTP_NATIVES: &[NativeEntry] = &[
    intrinsic!("__http_request", httplib::request),
    intrinsic!("__http_read", httplib::read),
    intrinsic!("__http_end", httplib::end),
    intrinsic!("__http_listen", httplib::listen),
    intrinsic!("__http_accept", httplib::accept),
    intrinsic!("__http_respond", httplib::respond),
    intrinsic!("__http_close", httplib::close),
    intrinsic!("__http_proxy", httplib::proxy),
    intrinsic!("__http_forward", httplib::forward),
    intrinsic!("__http_forward_wait", httplib::forward_wait),
    intrinsic!("__http_unforward", httplib::unforward),
    intrinsic!("__http_url_encode", httplib::url_encode),
    intrinsic!("__http_url_decode", httplib::url_decode),
    intrinsic!("__http_path_decode", httplib::path_decode),
    intrinsic!("__http_date", httplib::date),
    intrinsic!("__http_respond_file", httplib::respond_file),
    intrinsic!("__http_resolve_static", httplib::resolve_static),
    intrinsic!("__http_parse_multipart", httplib::parse_multipart),
];

thread_local! {
    static EXTRA_NATIVES: RefCell<Vec<&'static [NativeEntry]>> = const { RefCell::new(Vec::new()) };
}

fn register_natives(entries: &'static [NativeEntry]) {
    EXTRA_NATIVES.with(|extra| {
        let mut extra = extra.borrow_mut();
        if !extra.iter().any(|&slice| std::ptr::eq(slice, entries)) {
            extra.push(entries);
        }
    });
}

/// Registers the `@neyuki/net` natives when the program uses `@neyuki/net`, so
/// programs that do not use it drop the TLS dependency at link time.
#[unsafe(no_mangle)]
pub extern "C-unwind" fn __nyk_init_net() {
    register_natives(NET_NATIVES);
}

/// Registers the `@neyuki/http` natives when the program uses `@neyuki/http`,
/// so programs that do not use it drop the TLS dependency at link time.
#[unsafe(no_mangle)]
pub extern "C-unwind" fn __nyk_init_http() {
    register_natives(HTTP_NATIVES);
}

pub(crate) fn extra_entry(mut offset: usize) -> Option<&'static NativeEntry> {
    EXTRA_NATIVES.with(|extra| {
        for &slice in extra.borrow().iter() {
            if offset < slice.len() {
                return Some(&slice[offset]);
            }
            offset -= slice.len();
        }
        None
    })
}

pub(crate) fn extra_global(name: &[u8]) -> Option<usize> {
    EXTRA_NATIVES.with(|extra| {
        let mut base = NATIVES.len() + LIB_NATIVES.len();
        for &slice in extra.borrow().iter() {
            if let Some(pos) = slice
                .iter()
                .position(|entry| entry.global && entry.name.as_bytes() == name)
            {
                return Some(base + pos);
            }
            base += slice.len();
        }
        None
    })
}

/// The libraries this runtime has, as `require` and the globals name them.
pub(crate) const LIBRARIES: &[&str] = &[
    "math",
    "string",
    "table",
    "buffer",
    "os",
    "coroutine",
    "task",
    "bit",
    "utf8",
    "json",
];

/// The native index of the library function or intrinsic `name`.
pub(crate) fn native_index(name: &str) -> Option<usize> {
    if let Some(i) = LIB_NATIVES.iter().position(|entry| entry.name == name) {
        return Some(i + NATIVES.len());
    }
    EXTRA_NATIVES.with(|extra| {
        let mut base = NATIVES.len() + LIB_NATIVES.len();
        for &slice in extra.borrow().iter() {
            if let Some(pos) = slice.iter().position(|entry| entry.name == name) {
                return Some(base + pos);
            }
            base += slice.len();
        }
        None
    })
}

thread_local! {
    static TABLES: RefCell<HashMap<&'static str, NykVal>> = RefCell::new(HashMap::new());
}

/// Marks the library tables for the collector.
pub(crate) fn mark_roots(marker: &mut crate::gc::Marker) {
    TABLES.with_borrow(|tables| marker.mark_all(tables.values()));
}

/// The library `name` (`math`, `string`, ..., see [`LIBRARIES`]) as a table,
/// the same one every time, or `None` for any other name.
pub(crate) fn library(name: &[u8]) -> Option<NykVal> {
    // `bit32` is another name for `bit`, the same table, as in the VM.
    let name = if name == b"bit32" { b"bit" } else { name };
    let name = *LIBRARIES.iter().find(|lib| lib.as_bytes() == name)?;
    Some(namespace(name))
}

/// The global enum `Result`. It is no library: `require("Result")` is a file.
pub(crate) fn result_enum(name: &[u8]) -> Option<NykVal> {
    (name == b"Result").then(|| namespace("Result"))
}

/// The table of the functions in [`LIB_NATIVES`] called `<name>.<field>`, the
/// same one every time.
fn namespace(name: &'static str) -> NykVal {
    if let Some(table) = TABLES.with_borrow(|tables| tables.get(name).copied()) {
        return table;
    }
    let mut table = Table::default();
    for (i, entry) in LIB_NATIVES.iter().enumerate() {
        if let Some(field) = entry
            .name
            .strip_prefix(name)
            .and_then(|rest| rest.strip_prefix('.'))
        {
            let key = NykVal::string(field.as_bytes());
            // A string key is never nil or NaN.
            let _ = table.set(key, NykVal::native(i + NATIVES.len()));
        }
    }
    if name == "math" {
        use std::f64::consts;
        for (key, value) in [
            (c"pi", consts::PI),
            (c"tau", consts::TAU),
            (c"e", consts::E),
            (c"phi", consts::GOLDEN_RATIO),
            (c"sqrt2", consts::SQRT_2),
            (c"huge", f64::INFINITY),
            (c"nan", f64::NAN),
        ] {
            set_field(&mut table, key, NykVal::float(value));
        }
    } else if name == "json" {
        set_field(&mut table, c"null", jsonlib::null_sentinel());
    }
    table.frozen = true;
    let value = table_of(table);
    TABLES.with_borrow_mut(|tables| tables.insert(name, value));
    value
}
