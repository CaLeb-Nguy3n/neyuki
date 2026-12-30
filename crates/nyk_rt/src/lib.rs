//! The runtime that executables built by the Neyuki LLVM backend
//! (`neyuki build --native`, or `neyuki emit-llvm --runtime=extern`) link
//! against.
//!
//! The generated code keeps arithmetic, comparisons and `print` inline and
//! calls the functions here for everything that needs the heap or global
//! state. Globals, closures, tables, table iteration (`next`, `pairs`,
//! `ipairs` and `for k, v in t`), strings built by `..`, `#`, varargs,
//! multiple return values, core builtins (`type`, `typeof`, `tostring`,
//! `tonumber`, `int`, `float`, `assert`, `error`, `pcall`, `xpcall`, `try`,
//! `warn`, `select`, `setmetatable`, `getmetatable`, `rawequal`, `rawget`,
//! `rawset`, `rawlen`), metatables, the `math`, `string`, `table`,
//! `buffer`, `os`, `coroutine`, `task`, `bit`, `utf8` and `json` libraries (see
//! `stdlib.rs`), the natives that the bundled `@neyuki/io`, `@neyuki/fs`,
//! `@neyuki/net`, `@neyuki/crypto`, `@neyuki/http`, `@neyuki/toml`,
//! `@neyuki/csv`, `@neyuki/yaml` and `@neyuki/ffi` modules are written on,
//! assets embedded in
//! the executable (see `fslib.rs`), `require` of the modules the program was
//! built with and of native packages (see `extlib.rs`) work.
//!
//! # ABI
//!
//! A value is `%NykVal = type { i8, i64 }` in the IR and [`NykVal`] here:
//! a tag and 64 raw bits (an integer, the bits of a float, or a pointer).
//! Passing such a 16-byte struct by value is not portable: Windows x64
//! passes and returns it through a hidden pointer, where LLVM would split
//! it into registers. So at this boundary, and only here:
//!
//! - a value argument is two scalars, `tag: u8` (`i8 zeroext`) and
//!   `raw: i64`;
//! - a value result is written through an out-pointer, the first
//!   parameter, and the function returns nothing;
//! - argument lists are pointers to arrays of [`NykVal`] in memory, whose
//!   layout matches the IR's under the module's `target datalayout`.
//!
//! # Calls and multiple values
//!
//! Every function the compiler generates has the signature
//! `i32 f(env: *const *mut NykVal, args: *const NykVal, argc: u32)`: its
//! arguments are `argc` values at `args` (it reads a missing parameter as
//! nil, ignores the surplus and reads `...` from the end of the named
//! parameters on), and it returns the number of results `n`. The results
//! themselves are in the *return area*, which holds the `n` values at
//! [`__nyk_ret_buf`]`(n)`: the callee reserves room and stores them as its
//! last act, and the caller reads them before it makes another call. There
//! is one area per thread, which only ever grows. The runtime follows the
//! same convention, so [`__nyk_call_dyn`] returns a count too, and a builtin
//! such as `select` can return any number of values.
//!
//! # Closures
//!
//! A function value (tag 6) points to a closure object: an array of
//! pointers holding the function's code and then one cell per captured
//! variable. A cell is a heap [`NykVal`], shared by the closures that
//! capture the variable and the function that declared it. The generated
//! code calls through word 0 and reads and writes the cells of its own
//! locals. A function that captures nothing has a static object instead.
//!
//! # Tables
//!
//! A table (tag 5) points to a [`Table`]: a growable array part for
//! keys `1..=n` and a hash map for every other key, split and trimmed like
//! the VM's so `#t`, nil keys, NaN keys, `t[1.0]` and deterministic `next`
//! iteration order behave the same. Its address is its identity, so `==`
//! stays pointer equality, and its elements are plain [`NykVal`]s, so it
//! holds strings, functions and other tables alike. Tables can be frozen
//! (`table.freeze`) and have metatables (see "metatables" below).
//!
//! # Memory
//!
//! Strings, tables, closures, cells and buffers live in the garbage
//! collected heap of `gc.rs`, which finds the values the generated code and
//! this runtime use on the machine stack. Code here that calls back into the
//! program while it holds values in a `Vec` must register them with
//! [`gc::with_roots`].
//!
//! `src/compiler/llvm/runtime.rs` in the `neyuki` crate declares the same
//! signatures.

use crate::fields::Fields;
use std::borrow::Cow;
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::sync::{Mutex, OnceLock};

mod args;
mod background;
mod bigint;
mod bitlib;
mod bufferlib;
mod corolib;
mod cryptolib;
mod csvlib;
mod defer;
mod extlib;
mod ffilib;
mod fields;
mod fslib;
mod gc;
// The hasher of the VM's tables.
#[allow(dead_code)]
#[path = "../../../src/vm/hash.rs"]
mod hash;
mod httplib;
mod iolib;
mod jsonlib;
mod mathlib;
mod netlib;
mod oslib;
mod resultlib;
mod single_instance;
mod stdlib;
mod strlib;
mod structs;
mod tablelib;
mod tasklib;
mod tomllib;
mod trace;
mod utf8lib;
mod yamllib;

/// Its name is the version of the ABI this library has. The generated `main`
/// calls the one of the version it was compiled for, so that linking fails
/// when they differ. Raise it together with `ABI_SYMBOL` in
/// `src/compiler/llvm/runtime.rs`, where the rules for that are.
#[unsafe(no_mangle)]
pub extern "C-unwind" fn __nyk_abi_6() {}

/// Set in the `raw` of a string value that points to a plain C string, one of
/// this library's own names. Every other string value points to bytes with
/// their number in the 8 bytes before them (so they may contain zero bytes) and
/// a NUL after them: the program's constants (`emit_string_constants` in
/// `src/compiler/llvm/codegen.rs`) and what [`gc::new_string`] makes. No
/// address has this bit.
const STATIC_STR: i64 = i64::MIN;

pub const TAG_NIL: u8 = 0;
pub const TAG_BOOL: u8 = 1;
pub const TAG_INT: u8 = 2;
pub const TAG_FLOAT: u8 = 3;
pub const TAG_STRING: u8 = 4;
pub const TAG_TABLE: u8 = 5;
pub const TAG_FN: u8 = 6;
pub const TAG_BUILTIN_PRINT: u8 = 7;
/// A function of this runtime; `raw` is its index in [`NATIVES`].
pub const TAG_NATIVE: u8 = 8;
/// A buffer of bytes; `raw` points to a `Vec<u8>`.
pub const TAG_BUFFER: u8 = 9;
/// Internal snapshot table stored in `*state` by [`table_for_step`].
/// Distinct from [`TAG_TABLE`] so a user table in `*state` is never mutated.
const TAG_ITER_SNAPSHOT: u8 = 10;
/// An integer that does not fit in 64 bits (see `bigint.rs`).
pub const TAG_BIGINT: u8 = 11;
/// Internal iterator of `for k in pairs(t)`; `raw` points to the table. It
/// tells [`__nyk_tfor_step`] to give the keys, where a table in the iterator
/// slot gives a single variable its values.
const TAG_ITER_PAIRS: u8 = 12;

/// A Neyuki value, laid out like `%NykVal = type { i8, i64 }`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NykVal {
    pub tag: u8,
    pub raw: i64,
}

impl NykVal {
    pub const NIL: NykVal = NykVal {
        tag: TAG_NIL,
        raw: 0,
    };

    fn new(tag: u8, raw: i64) -> Self {
        NykVal { tag, raw }
    }

    fn int(i: i64) -> Self {
        NykVal::new(TAG_INT, i)
    }

    fn bool(b: bool) -> Self {
        NykVal::new(TAG_BOOL, i64::from(b))
    }

    fn float(f: f64) -> Self {
        NykVal::new(TAG_FLOAT, f.to_bits() as i64)
    }

    fn native(idx: usize) -> Self {
        NykVal::new(TAG_NATIVE, idx as i64)
    }

    /// A string value backed by a static NUL-terminated C string, which has
    /// no length before it (see [`STATIC_STR`]).
    fn static_str(s: &'static CStr) -> Self {
        NykVal::new(TAG_STRING, s.as_ptr() as usize as i64 | STATIC_STR)
    }

    fn is_truthy(self) -> bool {
        self.tag != TAG_NIL && !(self.tag == TAG_BOOL && self.raw == 0)
    }

    /// A string value owning a copy of `bytes`, NUL-terminated for the
    /// generated code.
    fn string(bytes: &[u8]) -> Self {
        gc::new_string(bytes)
    }

    /// The bytes of a string value, without the NUL.
    ///
    /// # Safety
    ///
    /// `self` must be a string value (see [`STATIC_STR`] for what its `raw`
    /// points to), and the result must not be used once the string is garbage:
    /// it does not keep the string alive in a place the collector does not
    /// look, such as a `Vec`.
    unsafe fn str_bytes(&self) -> &'static [u8] {
        if self.raw & STATIC_STR != 0 {
            let text = (self.raw & !STATIC_STR) as usize as *const c_char;
            // SAFETY: `static_str` made it from a C string.
            return unsafe { CStr::from_ptr(text) }.to_bytes();
        }
        let bytes = self.raw as usize as *const u8;
        // SAFETY: guaranteed by the caller; the length is before the bytes.
        unsafe { std::slice::from_raw_parts(bytes, bytes.cast::<u64>().sub(1).read() as usize) }
    }

    fn type_name(&self) -> &'static str {
        match self.tag {
            TAG_NIL => "nil",
            TAG_BOOL => "boolean",
            TAG_INT | TAG_FLOAT | TAG_BIGINT => "number",
            TAG_STRING => "string",
            TAG_TABLE => "table",
            TAG_BUFFER => "buffer",
            _ => "function",
        }
    }

    fn type_cstr(&self) -> &'static CStr {
        match self.tag {
            TAG_NIL => c"nil",
            TAG_BOOL => c"boolean",
            TAG_INT | TAG_FLOAT | TAG_BIGINT => c"number",
            TAG_STRING => c"string",
            TAG_TABLE => c"table",
            TAG_BUFFER => c"buffer",
            _ => c"function",
        }
    }

    fn typeof_cstr(&self) -> &'static CStr {
        match self.tag {
            TAG_NIL => c"nil",
            TAG_BOOL => c"boolean",
            TAG_INT | TAG_BIGINT => c"bigint",
            TAG_FLOAT => c"float",
            TAG_STRING => c"string",
            TAG_TABLE => c"table",
            TAG_BUFFER => c"buffer",
            _ => c"function",
        }
    }
}

unsafe extern "C" {
    fn fflush(stream: *mut c_void) -> c_int;
}

/// Raises a runtime error (see [`raise`]).
///
/// # Safety
///
/// `msg` must point to a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn __nyk_error(msg: *const c_char) -> ! {
    // SAFETY: guaranteed by the caller.
    let text = unsafe { CStr::from_ptr(msg) }.to_string_lossy();
    fail(&text)
}

/// Flushes everything the program wrote: C stdio, where the generated
/// `print` writes, and Rust's standard streams.
fn flush_all() {
    use std::io::Write;
    // SAFETY: `fflush(NULL)` flushes every open output stream.
    unsafe { fflush(std::ptr::null_mut()) };
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
}

fn fail(msg: &str) -> ! {
    raise(msg.as_bytes().to_vec())
}

// ---- errors ----------------------------------------------------------------
//
// A runtime error that something will catch (`pcall`, `xpcall`, `try`, or an
// extension's `api->call`) unwinds to it as a Rust panic carrying a
// [`Raised`]: through this runtime's functions, which are `extern
// "C-unwind"`, and through the generated code, which LLVM gives unwind
// tables because nothing in it is `nounwind`. All there is to clean up are
// the deferred calls it skipped (`defer.rs`), which run where it is caught,
// since the collector frees the values. An error that nothing catches
// prints and exits right where it is raised, as it did before `pcall`
// existed, so the generated `main` never sees an unwind.

thread_local! {
    /// How many [`protect`] calls are running on this stack.
    static CATCHERS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// How many native callbacks ([`call_value`]) this stack is inside.
    static CALLBACKS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Set while the program ends with an error and its deferred calls run:
    /// where the last of them failed (see [`trace::describe`]).
    static LAST_TRACE: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// The state of the running stack that a coroutine switch swaps.
fn stack_state() -> corolib::StackState {
    corolib::StackState {
        catchers: CATCHERS.get(),
        callbacks: CALLBACKS.get(),
        roots: gc::roots_head(),
    }
}

fn set_stack_state(state: corolib::StackState) {
    CATCHERS.set(state.catchers);
    CALLBACKS.set(state.callbacks);
    gc::set_roots_head(state.roots);
}

/// The payload of an unwinding runtime error: its message.
struct Raised(Vec<u8>);

/// Raises a runtime error with message `msg`. Inside [`protect`] it unwinds
/// to it; otherwise it prints `runtime error: <msg>` to stderr and exits
/// with status 1, as the VM does.
fn raise(msg: Vec<u8>) -> ! {
    if CATCHERS.get() > 0 {
        LAST_TRACE.with_borrow_mut(|last| {
            if let Some(last) = last {
                *last = trace::describe();
            }
        });
        // `resume_unwind` skips the panic hook, so nothing is printed.
        std::panic::resume_unwind(Box::new(Raised(msg)));
    }
    let mut msg = msg;
    let mut place = trace::describe();
    LAST_TRACE.set(Some(String::new()));
    if let Some(newer) = defer::unwind(0) {
        msg = newer;
        place = LAST_TRACE.take().unwrap_or_default();
    }
    // Flushed so the output comes before the error, as it would on the VM.
    flush_all();
    eprint!(
        "runtime error: {}\n{}",
        String::from_utf8_lossy(&msg),
        place
    );
    std::process::exit(1)
}

/// Runs `f`, returning the message of a runtime error it raises instead of
/// letting the error end the program, once the calls that `f` deferred and
/// the error skipped have run. A Rust panic that is not a runtime
/// error (a bug in this runtime) keeps unwinding.
fn protect<T>(f: impl FnOnce() -> T) -> Result<T, Vec<u8>> {
    /// Leaves the catcher count as it was, however `f` ends.
    struct Catching;
    impl Drop for Catching {
        fn drop(&mut self) {
            CATCHERS.set(CATCHERS.get() - 1);
        }
    }
    let defers = defer::height();
    CATCHERS.set(CATCHERS.get() + 1);
    let caught = {
        let _catching = Catching;
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
    };
    caught.map_err(|payload| match payload.downcast::<Raised>() {
        Ok(raised) => defer::unwind(defers).unwrap_or(raised.0),
        Err(other) => std::panic::resume_unwind(other),
    })
}

/// Writes `val` to the out-pointer of a function that returns a value.
///
/// # Safety
///
/// `out` must be valid for writing a [`NykVal`].
unsafe fn put(out: *mut NykVal, val: NykVal) {
    // SAFETY: guaranteed by the caller.
    unsafe { out.write(val) }
}

/// The arguments of a call as a slice.
///
/// # Safety
///
/// `argv` must point to `argc` values, or `argc` must be 0.
unsafe fn args<'a>(argc: u32, argv: *const NykVal) -> &'a [NykVal] {
    if argc == 0 || argv.is_null() {
        return &[];
    }
    // SAFETY: guaranteed by the caller.
    unsafe { std::slice::from_raw_parts(argv, argc as usize) }
}

// ---- globals ---------------------------------------------------------------

fn globals() -> &'static Mutex<HashMap<Vec<u8>, NykVal>> {
    static GLOBALS: OnceLock<Mutex<HashMap<Vec<u8>, NykVal>>> = OnceLock::new();
    GLOBALS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Reads the global `name`: one the script assigned, else a builtin of
/// this runtime, else nil.
///
/// # Safety
///
/// `out` must be valid for writing and `name` a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn __nyk_global_get(out: *mut NykVal, name: *const c_char) {
    // SAFETY: guaranteed by the caller.
    let name = unsafe { CStr::from_ptr(name) }.to_bytes();
    let assigned = globals()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(name)
        .copied();
    let val = assigned
        .or_else(|| stdlib::library(name))
        .or_else(|| stdlib::result_enum(name))
        .or_else(|| (name == b"print").then(|| NykVal::new(TAG_BUILTIN_PRINT, 0)))
        .or_else(|| global_native(name))
        .unwrap_or(NykVal::NIL);
    // SAFETY: guaranteed by the caller.
    unsafe { put(out, val) }
}

/// Assigns the global `name`.
///
/// # Safety
///
/// `name` must be a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn __nyk_global_set(name: *const c_char, tag: u8, raw: i64) {
    // SAFETY: guaranteed by the caller.
    let name = unsafe { CStr::from_ptr(name) }.to_bytes().to_vec();
    globals()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(name, NykVal::new(tag, raw));
}

// ---- cells and upvalues -------------------------------------------------------

/// A new cell holding `(tag, raw)`.
#[unsafe(no_mangle)]
pub extern "C-unwind" fn __nyk_cell_new(tag: u8, raw: i64) -> *mut NykVal {
    gc::safepoint();
    gc::new_cell(NykVal::new(tag, raw))
}

/// The cell of upvalue `idx` of the closure object `env`.
///
/// # Safety
///
/// `env` must be a closure object with more than `idx` cells.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn __nyk_upval_cell(env: *const *mut NykVal, idx: u32) -> *mut NykVal {
    // SAFETY: word 0 is the code, and the caller guarantees cell `idx`.
    unsafe { *env.add(idx as usize + 1) }
}

/// Reads upvalue `idx` of the closure `env`.
///
/// # Safety
///
/// `out` must be valid for writing, and `env` a closure object with more
/// than `idx` cells.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn __nyk_upval_get(
    out: *mut NykVal,
    env: *const *mut NykVal,
    idx: u32,
) {
    // SAFETY: guaranteed by the caller; the closure keeps its cells.
    unsafe { put(out, *__nyk_upval_cell(env, idx)) }
}

/// Assigns upvalue `idx` of the closure `env`.
///
/// # Safety
///
/// `env` must be a closure object with more than `idx` cells.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn __nyk_upval_set(
    env: *const *mut NykVal,
    idx: u32,
    tag: u8,
    raw: i64,
) {
    // SAFETY: guaranteed by the caller; the closure keeps its cells.
    unsafe { *__nyk_upval_cell(env, idx) = NykVal::new(tag, raw) }
}

// ---- modules / global member access ----------------------------------------------

/// `G.field` for a global `G`, lowered to `Rvalue::ModuleImport`: a library
/// field (`math.floor`), or the field of whatever the script stored in `G`,
/// indexed as `G.field` would be (so indexing nil fails as in the VM).
///
/// # Safety
///
/// `out` must be valid for writing, and `module` and `field` must be
/// NUL-terminated static strings.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn __nyk_import_get(
    out: *mut NykVal,
    module: *const c_char,
    field: *const c_char,
) {
    let mut base = NykVal::NIL;
    // SAFETY: `module` is a NUL-terminated string.
    unsafe { __nyk_global_get(&mut base, module) };
    let key = NykVal::new(TAG_STRING, field as usize as i64);
    // SAFETY: `out` is valid, `base` is a runtime value, and `field` is a
    // NUL-terminated string only borrowed during lookup.
    unsafe { __nyk_table_get(out, base.tag, base.raw, key.tag, key.raw) };
}

// ---- require -----------------------------------------------------------------------

/// The code of a module's chunk: a generated function (see "Calls and
/// multiple values"), called with the module's closure object as `env`.
type ModuleChunk = unsafe extern "C-unwind" fn(*const c_void, *const NykVal, u32) -> u32;

/// Where a module is in its life, like the VM's `modules` map: absent until
/// `require` runs it.
#[derive(Clone, Copy)]
enum ModuleState {
    /// Running. A `require` of it from itself (through other modules) gets
    /// this table instead of running it again.
    Loading(NykVal),
    Done(NykVal),
}

#[derive(Default)]
struct Modules {
    /// The closure object of each module, by every name `require` may use
    /// for it (see [`__nyk_module`]).
    by_name: HashMap<Vec<u8>, usize>,
    /// The closure object of each file module by its path relative to the
    /// entry script's directory (0) and to the working directory of the
    /// build (1), for names only known while the program runs (see
    /// [`__nyk_module_path`]).
    by_path: [HashMap<Vec<u8>, usize>; 2],
    /// Loading or loaded modules, by closure object.
    state: HashMap<usize, ModuleState>,
}

thread_local! {
    static MODULES: RefCell<Modules> = RefCell::new(Modules::default());
}

/// Registers the module whose chunk is the generated function in the
/// closure object `closure`, to be loaded by `require(name)`. The compiler
/// calls it once per name, before the entry script runs, for every module
/// the project names with a constant string.
///
/// # Safety
///
/// `name` must be a NUL-terminated string, and `closure` a closure object
/// that lives for the rest of the program, whose code is a generated
/// function.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn __nyk_module(name: *const c_char, closure: *const c_void) {
    // SAFETY: guaranteed by the caller.
    let name = unsafe { CStr::from_ptr(name) }.to_bytes().to_vec();
    MODULES.with_borrow_mut(|modules| {
        modules.by_name.insert(name, closure as usize);
    });
}

/// Registers the module in the closure object `closure` under `path`, its
/// file's `/`-separated path relative to the entry script's directory
/// (`root` 0) or to the working directory of the build (`root` 1). The
/// compiler calls it before the entry script runs for every file module,
/// so that a `require` whose argument the program builds finds it the way
/// the VM finds files (see [`module_candidates`]).
///
/// # Safety
///
/// As for [`__nyk_module`].
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn __nyk_module_path(
    path: *const c_char,
    root: u32,
    closure: *const c_void,
) {
    // SAFETY: guaranteed by the caller.
    let path = unsafe { CStr::from_ptr(path) }.to_bytes().to_vec();
    MODULES.with_borrow_mut(|modules| {
        if let Some(paths) = modules.by_path.get_mut(root as usize) {
            paths.insert(path, closure as usize);
        }
    });
}

/// The search patterns of the VM's `SearcherEngine`, `?` standing for the
/// requested name with dots as slashes.
const SEARCH_PATTERNS: &[&str] = &[
    "?.nyk",
    "?/init.nyk",
    "?/mod.nyk",
    "modules/?.nyk",
    "modules/?/init.nyk",
    "packages/?.nyk",
    "packages/?/init.nyk",
    "neyuki_packages/?/init.nyk",
    "neyuki_packages/?/main.nyk",
];

/// `path` `/`-separated, without empty or `.` parts, as the compiler
/// registers module paths.
fn normalize_module_path(path: &str) -> String {
    path.split(['/', '\\'])
        .filter(|part| !part.is_empty() && *part != ".")
        .collect::<Vec<_>>()
        .join("/")
}

/// The files `require(spec)` tries, in the VM's order (`SearcherEngine`'s
/// patterns, then `PathEngine::resolve_candidate`'s): `x.nyk`, `x/init.nyk`
/// and the rest, `x.y` as `x/y`, and a name ending in `.nyk` as it is.
fn module_candidates(spec: &str) -> Vec<String> {
    let mut out = Vec::new();
    let dotted = spec.replace('.', "/");
    if !dotted.starts_with('/') {
        out.extend(SEARCH_PATTERNS.iter().map(|p| p.replace('?', &dotted)));
    }
    if spec.ends_with(".nyk") || spec.ends_with(".nykb") {
        out.push(spec.to_string());
    } else {
        // `Path::set_extension`: the extension of the last part, if any, is
        // replaced.
        let (dir, last) = match spec.rfind(['/', '\\']) {
            Some(i) => spec.split_at(i + 1),
            None => ("", spec),
        };
        let stem = match last.rfind('.') {
            Some(i) if i > 0 => &last[..i],
            _ => last,
        };
        out.push(format!("{}{}.nyk", dir, stem));
        for suffix in ["/init.nyk", "/mod.nyk", "/index.nyk"] {
            out.push(format!("{}{}", spec, suffix));
        }
    }
    out.iter().map(|c| normalize_module_path(c)).collect()
}

/// Whether `require` refuses `spec` as a path outside the project, as the
/// VM does.
fn traverses(spec: &[u8]) -> bool {
    spec.contains(&0)
        || spec.windows(2).any(|w| w == b"..")
        || spec.starts_with(b"/")
        || spec.starts_with(b"\\")
        || (spec.len() >= 2 && spec[1] == b':' && spec[0].is_ascii_alphabetic())
}

/// The module registered under one of `spec`'s candidate paths: every
/// candidate under the entry script's directory first, then under the
/// working directory, as the VM searches.
fn module_by_path(modules: &Modules, spec: &[u8]) -> Option<usize> {
    let candidates = module_candidates(&String::from_utf8_lossy(spec));
    modules.by_path.iter().find_map(|paths| {
        candidates
            .iter()
            .find_map(|c| paths.get(c.as_bytes()).copied())
    })
}

/// `require(name)`: the value a module returns. The first `require` runs
/// the module's chunk, and every later one returns the same value, whatever
/// the spelling (the compiler registered each spelling of a module under
/// the same chunk). While a module runs, a `require` of it returns an empty
/// table instead, as in the VM. A module that does not return a value is
/// nil.
///
/// `MODULES` is not borrowed while the chunk runs, and the runtime holds no
/// table reference across the call (see `table_mut`), so the chunk may call
/// `require` and the table functions freely.
fn native_require(args: &[NykVal]) -> Cow<'_, [NykVal]> {
    let Some(name) = args.first() else {
        fail("require expects a module path");
    };
    if name.tag != TAG_STRING {
        fail("require expects string argument");
    }
    // SAFETY: string values come from the program.
    let name_bytes = unsafe { name.str_bytes() };
    let found = MODULES.with_borrow(|modules| {
        let closure = modules.by_name.get(name_bytes).copied()?;
        Some((closure, modules.state.get(&closure).copied()))
    });
    if found.is_none()
        && let Some(module) = extlib::require(name_bytes)
    {
        return Cow::Owned(vec![module]);
    }
    if found.is_none()
        && let Some(lib) =
            stdlib::library(name_bytes.strip_prefix(b"@neyuki/").unwrap_or(name_bytes))
    {
        return Cow::Owned(vec![lib]);
    }
    if found.is_none() && traverses(name_bytes) {
        fail(&format!(
            "security error: path traversal forbidden in require: '{}'",
            String::from_utf8_lossy(name_bytes)
        ));
    }
    // A name the program built: the file it names, if it was compiled in.
    let found = found.or_else(|| {
        MODULES.with_borrow(|modules| {
            let closure = module_by_path(modules, name_bytes)?;
            Some((closure, modules.state.get(&closure).copied()))
        })
    });
    let Some((closure, state)) = found else {
        fail(&format!(
            "cannot find module '{}': it is not compiled into this executable (a native build \
             has the modules that require() names with a constant string or a constant start, \
             the native packages it requires, the math, string, table, buffer, os, \
             coroutine, task, bit, utf8 and json libraries, @neyuki/io, @neyuki/fs, @neyuki/net, @neyuki/crypto, @neyuki/http, @neyuki/toml, @neyuki/csv, @neyuki/yaml and @neyuki/ffi, but no other \
             standard library modules yet)",
            String::from_utf8_lossy(name_bytes)
        ));
    };
    match state {
        Some(ModuleState::Done(val)) => return Cow::Owned(vec![val]),
        Some(ModuleState::Loading(pending)) => return Cow::Owned(vec![pending]),
        None => {}
    }
    let mut pending = NykVal::NIL;
    // SAFETY: a valid out-pointer.
    unsafe { __nyk_table_new(&mut pending, 0, 0) };
    MODULES.with_borrow_mut(|modules| {
        modules.state.insert(closure, ModuleState::Loading(pending));
    });
    /// Drops the `Loading` marker if the module chunk unwinds with an error,
    /// so a later `require` runs it again instead of returning the empty
    /// placeholder table.
    struct LoadingGuard {
        closure: usize,
        committed: bool,
    }
    impl Drop for LoadingGuard {
        fn drop(&mut self) {
            if !self.committed {
                MODULES.with_borrow_mut(|modules| {
                    modules.state.remove(&self.closure);
                });
            }
        }
    }
    let mut guard = LoadingGuard {
        closure,
        committed: false,
    };
    // SAFETY: word 0 of a closure object is its code, a generated function.
    let code = unsafe { *(closure as *const *const c_void) };
    // SAFETY: a generated function has the signature of `ModuleChunk`.
    let chunk: ModuleChunk = unsafe { std::mem::transmute(code) };
    // SAFETY: the closure object is the chunk's `env`, and it takes no
    // arguments.
    let n = unsafe { chunk(closure as *const c_void, std::ptr::null(), 0) };
    let val = if n == 0 {
        NykVal::NIL
    } else {
        // SAFETY: the chunk's `n` results are in the return area.
        unsafe { *__nyk_ret_buf(0) }
    };
    MODULES.with_borrow_mut(|modules| {
        modules.state.insert(closure, ModuleState::Done(val));
    });
    guard.committed = true;
    Cow::Owned(vec![val])
}

// ---- tables ------------------------------------------------------------------------

/// The key `key` stands for, or why it is not one. As in the VM, a float
/// with an integer value is the same key as that integer (`t[1.0]` is
/// `t[1]`, and `-0.0` is `0`), and nil and NaN are not keys.
fn normalize_key(key: NykVal) -> Result<NykVal, &'static str> {
    match key.tag {
        TAG_NIL => Err("table index is nil"),
        TAG_BIGINT => Err("table index too large"),
        TAG_BOOL => Ok(NykVal::bool(key.raw != 0)),
        TAG_FLOAT => {
            let f = f64::from_bits(key.raw as u64);
            if f.is_nan() {
                Err("table index is NaN")
            } else if f.fract() == 0.0
                && (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&f)
            {
                Ok(NykVal::int(f as i64))
            } else {
                // `0.0` and `-0.0` were integers above, so the bits are unique.
                Ok(key)
            }
        }
        _ => Ok(key),
    }
}

/// A table, laid out like the VM's: an array part holding keys `1..=len`
/// and a hash part for every other key. `#t` is the length of the array
/// part, so it matches the VM, `nil` holes included.
///
/// A table lives in the collected heap and its [`NykVal`] (tag
/// [`TAG_TABLE`]) holds the address, which never changes: two values are
/// the same table exactly when their `raw` is equal. The table can hold any
/// [`NykVal`], including tables and functions. Generated
/// code is single-threaded, so there is no locking.
#[derive(Default)]
#[repr(C)]
struct Table {
    /// The entries of the hash part. The generated code reads them and
    /// `frozen`, whose places `the_generated_code_knows_the_layout` checks.
    hash: Fields,
    /// Whether writes are an error (`table.freeze`, library tables).
    frozen: bool,
    /// Whether the collector knows, or knew, of its `__gc`, which runs only
    /// once.
    finalizer_known: bool,
    array: Vec<NykVal>,
    /// The array's length before trailing nils were last trimmed off, so
    /// `next` can tell a key removed from the end of the array from a
    /// removed hash key. Zero when nothing was trimmed.
    array_peak: usize,
    /// The native (an index as in [`native_entry`]) that calling this table
    /// runs, with the table as its first argument. Scripts cannot set it;
    /// the runtime uses it for iterators such as `string.gmatch`'s.
    call: Option<usize>,
    /// The metatable `setmetatable` gave it (see "Metatables" below).
    meta: Option<*mut Table>,
    /// The coroutine this table is the handle of (see `corolib.rs`).
    thread: Option<usize>,
}

impl Table {
    /// The memory of its two parts, about.
    fn outside_bytes(&self) -> usize {
        self.array.capacity() * size_of::<NykVal>() + self.hash.outside_bytes()
    }

    /// Appends `val` to the array part.
    fn push(&mut self, val: NykVal) {
        let before = self.array.capacity();
        self.array.push(val);
        gc::grew((self.array.capacity() - before) * size_of::<NykVal>());
    }

    fn get(&self, key: NykVal) -> NykVal {
        let Ok(key) = normalize_key(key) else {
            return NykVal::NIL;
        };
        if key.tag == TAG_INT
            && let Some(slot) = array_slot(key.raw, self.array.len())
        {
            return self.array[slot];
        }
        self.hash.get(key).unwrap_or(NykVal::NIL)
    }

    /// Assigns `t[key] = val`; assigning nil removes the entry.
    fn set(&mut self, key: NykVal, val: NykVal) -> Result<(), &'static str> {
        let key = normalize_key(key)?;
        if key.tag == TAG_INT && key.raw >= 1 {
            let len = self.array.len();
            if let Some(slot) = array_slot(key.raw, len) {
                self.array[slot] = val;
                if slot + 1 == len {
                    self.trim();
                }
                return Ok(());
            }
            if key.raw as u64 == len as u64 + 1 {
                if val.tag == TAG_NIL {
                    self.hash.remove(key);
                } else {
                    self.push(val);
                    self.absorb();
                }
                return Ok(());
            }
        }
        if val.tag == TAG_NIL {
            self.hash.remove(key);
        } else {
            // A new key inside the trimmed range would read as an array slot.
            if key.tag == TAG_INT && key.raw >= 1 && key.raw as u64 <= self.array_peak as u64 {
                self.array_peak = 0;
            }
            let before = self.hash.outside_bytes();
            self.hash.insert(key, val);
            gc::grew(self.hash.outside_bytes() - before);
        }
        Ok(())
    }

    /// Drops trailing nils off the array part, so `#t` shrinks with
    /// `t[#t] = nil`.
    fn trim(&mut self) {
        self.array_peak = self.array_peak.max(self.array.len());
        while self.array.last().is_some_and(|v| v.tag == TAG_NIL) {
            self.array.pop();
        }
    }

    /// Moves the integer keys that now continue the array part into it.
    fn absorb(&mut self) {
        while !self.hash.is_empty() {
            let next = NykVal::int(self.array.len() as i64 + 1);
            match self.hash.remove(next) {
                Some(val) => self.push(val),
                None => break,
            }
        }
    }

    /// The keys outside the array part, in the VM's deterministic iteration
    /// order: numbers ascending, strings lexicographically, booleans, then
    /// reference values by identity.
    fn sorted_hash_keys(&self) -> Vec<NykVal> {
        let mut keys: Vec<NykVal> = self.hash.iter().map(|(k, _)| k).collect();
        keys.sort_by(|&a, &b| compare_keys(a, b));
        keys
    }

    /// The entry after `key` in iteration order, matching the VM's
    /// `table::next_entry`. `key` need not still be in the table.
    fn next_entry(&self, key: NykVal) -> Result<Option<(NykVal, NykVal)>, &'static str> {
        let key = if matches!(key.tag, TAG_NIL | TAG_BIGINT) {
            key
        } else {
            normalize_key(key).map_err(|_| "invalid key to 'next'")?
        };
        let array_start = match key.tag {
            TAG_NIL => Some(0),
            TAG_INT if key.raw >= 1 && (key.raw as u64) <= self.array.len() as u64 => {
                Some(key.raw as usize)
            }
            TAG_INT
                if key.raw >= 1
                    && (key.raw as u64) <= self.array_peak as u64
                    && !self.hash.contains(key) =>
            {
                Some(self.array.len())
            }
            _ => None,
        };
        if let Some(start) = array_start {
            for (i, &v) in self.array.iter().enumerate().skip(start) {
                if v.tag != TAG_NIL {
                    return Ok(Some((NykVal::int((i + 1) as i64), v)));
                }
            }
            if self.hash.is_empty() {
                return Ok(None);
            }
        }
        let after = if array_start.is_some() {
            None
        } else {
            Some(key)
        };
        let mut best: Option<(NykVal, NykVal)> = None;
        for (k, v) in self.hash.iter() {
            if after.is_some_and(|a| compare_keys(k, a) != Ordering::Greater) {
                continue;
            }
            if best.is_none_or(|(bk, _)| compare_keys(k, bk) == Ordering::Less) {
                best = Some((k, v));
            }
        }
        Ok(best)
    }
}

/// Where a non-array key sorts (matching `src/vm/table.rs`): numbers first,
/// then strings, booleans, and reference values by identity.
fn key_rank(key: NykVal) -> u8 {
    match key.tag {
        TAG_INT | TAG_FLOAT | TAG_BIGINT => 0,
        TAG_STRING => 1,
        TAG_BOOL => 2,
        _ => 3,
    }
}

/// Exact comparison of a 64-bit integer and a non-NaN `f64`, without losing
/// the low bits of large integers.
fn cmp_int_float(i: i64, f: f64) -> Ordering {
    if f.is_nan() {
        return Ordering::Equal;
    }
    // `-2^63` is exact in `f64`; `+2^63` is exact in `f64` and strictly
    // above `i64::MAX`.
    if f < -9_223_372_036_854_775_808.0 {
        return Ordering::Greater;
    }
    if f >= 9_223_372_036_854_775_808.0 {
        return Ordering::Less;
    }
    let trunc = f.trunc() as i64;
    match i.cmp(&trunc) {
        Ordering::Equal => {
            let frac = f - (trunc as f64);
            if frac > 0.0 {
                Ordering::Less
            } else if frac < 0.0 {
                Ordering::Greater
            } else {
                Ordering::Equal
            }
        }
        ord => ord,
    }
}

fn compare_keys(a: NykVal, b: NykVal) -> Ordering {
    key_rank(a)
        .cmp(&key_rank(b))
        .then_with(|| match (a.tag, b.tag) {
            (TAG_INT, TAG_INT) => a.raw.cmp(&b.raw),
            (TAG_FLOAT, TAG_FLOAT) => {
                let fa = f64::from_bits(a.raw as u64);
                let fb = f64::from_bits(b.raw as u64);
                fa.partial_cmp(&fb).unwrap_or(Ordering::Equal)
            }
            (TAG_INT, TAG_FLOAT) => cmp_int_float(a.raw, f64::from_bits(b.raw as u64)),
            (TAG_FLOAT, TAG_INT) => cmp_int_float(b.raw, f64::from_bits(a.raw as u64)).reverse(),
            // SAFETY: string values come from the program.
            (TAG_STRING, TAG_STRING) => unsafe { a.str_bytes().cmp(b.str_bytes()) },
            (TAG_BOOL, TAG_BOOL) => (a.raw != 0).cmp(&(b.raw != 0)),
            (TAG_BIGINT, _) | (_, TAG_BIGINT) => bigint::compare(a, b)
                .ok()
                .flatten()
                .unwrap_or(Ordering::Equal),
            _ => (a.tag, a.raw as usize).cmp(&(b.tag, b.raw as usize)),
        })
}

/// The index in an array part of `len` elements of key `key`, if it has one.
fn array_slot(key: i64, len: usize) -> Option<usize> {
    (key >= 1 && (key as u64) <= len as u64).then(|| key as usize - 1)
}

/// The table a value is, or the VM's error for something else: reading
/// (`write` false) or setting a field of it.
///
/// # Safety
///
/// A table value must point to a table of this runtime, as every one the
/// generated code holds does, and the result must not outlive the next
/// call into the runtime that touches the same table.
unsafe fn table_mut<'a>(val: NykVal, write: bool) -> Result<&'a mut Table, String> {
    if val.tag == TAG_TABLE {
        // SAFETY: guaranteed by the caller.
        let table = unsafe { &mut *(val.raw as usize as *mut Table) };
        if write && table.frozen {
            return Err("attempted to mutate a frozen table".to_string());
        }
        Ok(table)
    } else if write {
        Err(format!(
            "attempted to set a field on a {} value",
            val.type_name()
        ))
    } else {
        Err(format!("attempted to index a {} value", val.type_name()))
    }
}

/// A new, empty table with room for `array_cap` array elements and
/// `fields_cap` other keys.
///
/// # Safety
///
/// `out` must be valid for writing.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn __nyk_table_new(out: *mut NykVal, array_cap: u32, fields_cap: u32) {
    gc::safepoint();
    let table = gc::new_table_sized(array_cap as usize, fields_cap as usize);
    // SAFETY: guaranteed by the caller.
    unsafe { put(out, NykVal::new(TAG_TABLE, table as usize as i64)) }
}

/// `t[k]`, through `__index` (see [`index`]).
///
/// # Safety
///
/// `out` must be valid for writing, and a table operand a table of this
/// runtime.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn __nyk_table_get(
    out: *mut NykVal,
    t_tag: u8,
    t_raw: i64,
    k_tag: u8,
    k_raw: i64,
) {
    let val = index(NykVal::new(t_tag, t_raw), NykVal::new(k_tag, k_raw));
    // SAFETY: guaranteed by the caller.
    unsafe { put(out, val) }
}

/// `t[k] = v`, through `__newindex` (see [`new_index`]).
///
/// # Safety
///
/// A table operand must be a table of this runtime.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn __nyk_table_set(
    t_tag: u8,
    t_raw: i64,
    k_tag: u8,
    k_raw: i64,
    v_tag: u8,
    v_raw: i64,
) {
    new_index(
        NykVal::new(t_tag, t_raw),
        NykVal::new(k_tag, k_raw),
        NykVal::new(v_tag, v_raw),
    );
}

/// `t.name`, where the generated code did not find it at the position it
/// remembers in `site` (see `fields.rs`).
///
/// # Safety
///
/// `out` must be valid for writing, a table operand a table of this runtime,
/// `name` a string constant that is never freed and `site` a variable of the
/// place in the program that reads the field.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn __nyk_field_get(
    out: *mut NykVal,
    t_tag: u8,
    t_raw: i64,
    name: *const c_char,
    site: *mut u32,
) {
    let name = NykVal::new(TAG_STRING, name as usize as i64);
    // Taken out and put back: `__index` can run this very place again.
    // SAFETY: guaranteed by the caller.
    let mut at = unsafe { *site };
    let val = index_with(NykVal::new(t_tag, t_raw), name, |table| {
        let val = table.hash.find_name(name, &mut at);
        if val.is_some() {
            // SAFETY: guaranteed by the caller.
            unsafe { *site = at };
        }
        val.copied().unwrap_or(NykVal::NIL)
    });
    // SAFETY: guaranteed by the caller.
    unsafe { put(out, val) }
}

/// `t.name = v`, where the generated code did not find it (see
/// [`__nyk_field_get`]).
///
/// # Safety
///
/// As for [`__nyk_field_get`].
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn __nyk_field_set(
    t_tag: u8,
    t_raw: i64,
    name: *const c_char,
    site: *mut u32,
    v_tag: u8,
    v_raw: i64,
) {
    let name = NykVal::new(TAG_STRING, name as usize as i64);
    let (base, val) = (NykVal::new(t_tag, t_raw), NykVal::new(v_tag, v_raw));
    // SAFETY: guaranteed by the caller; the borrows end before anything else
    // runs.
    if val.tag != TAG_NIL
        && let Ok(table) = unsafe { table_mut(base, true) }
    {
        let site = unsafe { &mut *site };
        if let Some(old) = table.hash.find_name(name, site) {
            *old = val;
            return;
        }
        if table.meta.is_none() {
            let before = table.hash.outside_bytes();
            *site = table.hash.push(name, val) as u32;
            gc::grew(table.hash.outside_bytes() - before);
            return;
        }
    }
    new_index(base, name, val);
}

/// Pushes `v` on the array part of `t`, as table constructors do for their
/// positional items (a nil is kept, so `#{1, nil}` is 2, as in the VM).
///
/// # Safety
///
/// A table operand must be a table of this runtime.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn __nyk_table_append(t_tag: u8, t_raw: i64, v_tag: u8, v_raw: i64) {
    if t_tag != TAG_TABLE {
        fail("cannot append to non-table");
    }
    // SAFETY: guaranteed by the caller.
    match unsafe { table_mut(NykVal::new(t_tag, t_raw), true) } {
        Ok(table) => table.push(NykVal::new(v_tag, v_raw)),
        Err(msg) => fail(&msg),
    }
}

// ---- metatables ----------------------------------------------------------------
//
// As in the VM: a table's metatable customizes indexing (`__index`,
// `__newindex`), `+ - * / ^` and unary minus (`__add`, `__sub`, `__mul`,
// `__div`, `__pow`, `__unm`), `..` (`__concat`), `==` between two tables
// (`__eq`), `< <= > >=` (`__lt`, `__le`, with the operands swapped for `>`
// and `>=`), calls (`__call`), `#` (`__len`), `tostring` and `print`
// (`__tostring`) and `pairs` (`__pairs`); `__metatable` protects it. A
// binary operator takes the left operand's metamethod, else the right's.
// `__mode` and `__gc` are the collector's (see `gc.rs`). The arithmetic and comparison operators are inline in the generated code,
// which calls `__nyk_arith_mm` and `__nyk_compare_mm` only when an operand is
// not a plain number or a result does not fit in 64 bits.

/// How deep `__index` and `__newindex` chains and `__call` chains may go.
const MAX_META_CHAIN: usize = 100;

/// The metamethod `event` of `val`'s metatable, if it is a table with a
/// metatable that has one.
fn metamethod(val: NykVal, event: &'static CStr) -> Option<NykVal> {
    if val.tag != TAG_TABLE {
        return None;
    }
    // SAFETY: table values point to tables of this runtime, and so does a
    // metatable.
    let meta = unsafe { (*(val.raw as usize as *const Table)).meta? };
    let handler = unsafe { &*meta }.get(NykVal::static_str(event));
    (handler.tag != TAG_NIL).then_some(handler)
}

/// The metamethod `event` of `a`, else of `b`.
fn binary_metamethod(a: NykVal, b: NykVal, event: &'static CStr) -> Option<NykVal> {
    metamethod(a, event).or_else(|| metamethod(b, event))
}

/// The first of `results`, or nil.
fn first(results: Vec<NykVal>) -> NykVal {
    results.first().copied().unwrap_or(NykVal::NIL)
}

/// Whether `val` can be called: a function, a builtin or a table that has
/// `__call` (or an iterator table of this runtime).
fn is_callable(val: NykVal) -> bool {
    match val.tag {
        TAG_FN | TAG_NATIVE | TAG_BUILTIN_PRINT => true,
        // SAFETY: table values point to tables of this runtime.
        TAG_TABLE => {
            unsafe { &*(val.raw as usize as *const Table) }
                .call
                .is_some()
                || metamethod(val, c"__call").is_some()
        }
        _ => false,
    }
}

/// Raises the VM's error for an index above every 64-bit integer. One below
/// them all is just a key that no table has.
fn check_index(key: NykVal) {
    if bigint::of(key).is_some_and(num_traits::Signed::is_positive) {
        fail("table index too large");
    }
}

/// `base[key]`. A missing key, a nil key and a NaN key read as nil, unless
/// the table's `__index` is a table to look in instead or a function to
/// call with the table and the key. Indexing anything but a table is an
/// error, except a string, which looks the key up in the string library (so
/// `s:upper()` works), and a buffer, which reads nil, both as in the VM.
fn index(base: NykVal, key: NykVal) -> NykVal {
    index_with(base, key, |table| table.get(key))
}

/// [`index`], with `get` to look `key` up in one table.
#[inline]
fn index_with(base: NykVal, key: NykVal, mut get: impl FnMut(&mut Table) -> NykVal) -> NykVal {
    let mut table = base;
    for _ in 0..=MAX_META_CHAIN {
        match table.tag {
            TAG_STRING => {
                return stdlib::library(b"string").map_or(NykVal::NIL, |lib| {
                    // SAFETY: library tables are tables of this runtime.
                    unsafe { table_mut(lib, false) }.map_or(NykVal::NIL, &mut get)
                });
            }
            // Buffers have no fields; the VM reads nil too.
            TAG_BUFFER => return NykVal::NIL,
            _ => {}
        }
        // SAFETY: table values point to tables of this runtime.
        let found = match unsafe { table_mut(table, false) } {
            Ok(t) => get(t),
            Err(msg) => fail(&msg),
        };
        if found.tag != TAG_NIL {
            return found;
        }
        check_index(key);
        match metamethod(table, c"__index") {
            Some(handler) if handler.tag == TAG_TABLE => table = handler,
            Some(handler) if is_callable(handler) => {
                return first(call_value(handler, &[table, key]));
            }
            _ => return NykVal::NIL,
        }
    }
    fail("loop in gettable / __index chain")
}

/// `base[key] = val`; nil removes the entry. A key the table does not have
/// goes to its `__newindex` instead, when it has one: a table to assign in
/// or a function to call with the table, the key and the value. A frozen
/// table, a nil or NaN key and anything but a table are errors.
fn new_index(base: NykVal, key: NykVal, val: NykVal) {
    let mut table = base;
    for _ in 0..=MAX_META_CHAIN {
        // A frozen table is an error before `__newindex` is consulted.
        // SAFETY: table values point to tables of this runtime.
        let absent = match unsafe { table_mut(table, true) } {
            Ok(t) => t.meta.is_some() && t.get(key).tag == TAG_NIL,
            Err(msg) => fail(&msg),
        };
        // That borrow has ended: `metamethod` reads the table and its
        // metatable, which may be the table itself.
        if absent {
            check_index(key);
        }
        if absent && let Some(handler) = metamethod(table, c"__newindex") {
            if handler.tag == TAG_TABLE {
                table = handler;
                continue;
            }
            if is_callable(handler) {
                call_value(handler, &[table, key, val]);
                return;
            }
        }
        // SAFETY: as above; no other reference to the table is live here.
        let set =
            unsafe { table_mut(table, true) }.and_then(|t| t.set(key, val).map_err(String::from));
        if let Err(msg) = set {
            fail(&msg);
        }
        return;
    }
    fail("loop in settable / __newindex chain")
}

/// Calls table `callee` through its `__call`, which gets the table as its
/// first argument (a `__call` that is a table with `__call` in turn gets
/// that table first, and so on). Returns the number of results, which are
/// in the return area.
fn call_table(callee: NykVal, call_args: &[NykVal]) -> u32 {
    let mut callee = callee;
    let mut args = call_args.to_vec();
    for _ in 0..MAX_META_CHAIN {
        if callee.tag != TAG_TABLE {
            // SAFETY: `args` holds `args.len()` values.
            return gc::with_roots(&args, || unsafe {
                __nyk_call_dyn(callee.tag, callee.raw, args.len() as u32, args.as_ptr())
            });
        }
        let Some(handler) = metamethod(callee, c"__call") else {
            fail("attempted to call non-function (table)");
        };
        args.insert(0, callee);
        callee = handler;
    }
    fail("loop in __call chain")
}

/// A value as `tostring` and `print` show it: through `__tostring` for a
/// table that has one (whose result is shown as it is), else as [`to_text`].
fn display(val: NykVal) -> Vec<u8> {
    match metamethod(val, c"__tostring") {
        Some(handler) => to_text(first(call_value(handler, &[val]))),
        None => to_text(val),
    }
}

/// `setmetatable(t, mt)`: sets (or with nil clears) the metatable of `t`
/// and returns `t`. A metatable with a `__metatable` field cannot be
/// replaced.
fn native_setmetatable(args: &[NykVal]) -> Cow<'_, [NykVal]> {
    let Some(&tbl) = args.first() else {
        fail("setmetatable expects table as first argument");
    };
    let Some(&meta) = args.get(1) else {
        fail("setmetatable expects 2 arguments");
    };
    if tbl.tag != TAG_TABLE {
        fail("setmetatable expects a table as first argument");
    }
    if metamethod(tbl, c"__metatable").is_some() {
        fail("cannot change a protected metatable");
    }
    let meta = match meta.tag {
        TAG_NIL => None,
        TAG_TABLE => Some(meta.raw as usize as *mut Table),
        _ => fail("metatable must be a table or nil"),
    };
    // SAFETY: table values point to tables of this runtime.
    unsafe { (*(tbl.raw as usize as *mut Table)).meta = meta };
    gc::watch_finalizer(tbl.raw as usize as *mut Table);
    Cow::Borrowed(&args[..1])
}

/// `getmetatable(v)`: the metatable of a table, or its `__metatable` field
/// when it has one; nil for anything else.
fn native_getmetatable(args: &[NykVal]) -> Cow<'_, [NykVal]> {
    let Some(&val) = args.first() else {
        fail("getmetatable expects 1 argument");
    };
    if let Some(protected) = metamethod(val, c"__metatable") {
        return Cow::Owned(vec![protected]);
    }
    let meta = if val.tag == TAG_TABLE {
        // SAFETY: table values point to tables of this runtime.
        unsafe { (*(val.raw as usize as *const Table)).meta }
            .map_or(NykVal::NIL, |m| NykVal::new(TAG_TABLE, m as usize as i64))
    } else {
        NykVal::NIL
    };
    Cow::Owned(vec![meta])
}

/// The arithmetic metamethods, in the order of `__nyk_arith_mm`'s `op`.
const ARITH_EVENTS: [&CStr; 6] = [c"__add", c"__sub", c"__mul", c"__div", c"__pow", c"__unm"];

/// The slow path of an operator (`op` as in [`bigint::op`]; a unary one does
/// not use `b`), for what the generated code does not do inline: the first
/// result of a table's metamethod, an integer result beyond 64 bits or with
/// an operand that is, or the error for operands that are not numbers.
///
/// # Safety
///
/// `out` must be valid for writing.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn __nyk_arith_mm(
    out: *mut NykVal,
    op: u32,
    a_tag: u8,
    a_raw: i64,
    b_tag: u8,
    b_raw: i64,
) {
    gc::safepoint();
    let (a, b) = (NykVal::new(a_tag, a_raw), NykVal::new(b_tag, b_raw));
    let handler = match ARITH_EVENTS.get(op as usize) {
        Some(&event) if op == bigint::op::NEG => metamethod(a, event),
        Some(&event) => binary_metamethod(a, b, event),
        None => None,
    };
    let val = match handler {
        Some(handler) if op == bigint::op::NEG => first(call_value(handler, &[a])),
        Some(handler) => first(call_value(handler, &[a, b])),
        None => bigint::arith(op, a, b).unwrap_or_else(|msg| fail(&msg)),
    };
    // SAFETY: guaranteed by the caller.
    unsafe { put(out, val) }
}

/// The integer literal `digits`, which does not fit in 64 bits. It is made
/// once, never freed, and kept in `cache`, a variable of the generated code
/// that starts out nil.
///
/// # Safety
///
/// `out` must be valid for writing, `cache` for reading and writing, and
/// `digits` must be a NUL-terminated decimal integer.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn __nyk_bigint(
    out: *mut NykVal,
    cache: *mut NykVal,
    digits: *const c_char,
) {
    // SAFETY: guaranteed by the caller.
    unsafe {
        if (*cache).tag == TAG_NIL {
            let big = num_bigint::BigInt::parse_bytes(CStr::from_ptr(digits).to_bytes(), 10)
                .unwrap_or_else(|| fail("invalid integer literal"));
            let big: *const num_bigint::BigInt = Box::leak(Box::new(big));
            *cache = NykVal::new(TAG_BIGINT, big as usize as i64);
        }
        put(out, *cache);
    }
}

/// The slow path of `==` (`op` 0), `<` (1) and `<=` (2), for tables, big
/// integers and an integer that a float cannot hold against a float: whether
/// the metamethod's first result is truthy, or else whether the comparison
/// of the numbers holds. Two different tables are unequal without a
/// metamethod, and ordering anything but numbers is an error.
#[unsafe(no_mangle)]
pub extern "C-unwind" fn __nyk_compare_mm(
    op: u32,
    a_tag: u8,
    a_raw: i64,
    b_tag: u8,
    b_raw: i64,
) -> u32 {
    let (a, b) = (NykVal::new(a_tag, a_raw), NykVal::new(b_tag, b_raw));
    let handler = match op {
        0 if a.tag == TAG_TABLE && b.tag == TAG_TABLE => binary_metamethod(a, b, c"__eq"),
        0 => None,
        1 => binary_metamethod(a, b, c"__lt"),
        _ => binary_metamethod(a, b, c"__le"),
    };
    let holds = match handler {
        Some(handler) => first(call_value(handler, &[a, b])).is_truthy(),
        None if op == 0 => tablelib::values_equal(a, b),
        None => {
            let order = bigint::compare(a, b).unwrap_or_else(|msg| fail(&msg));
            order == Some(Ordering::Less) || (op == 2 && order == Some(Ordering::Equal))
        }
    };
    u32::from(holds)
}

// ---- strings -----------------------------------------------------------------

/// A value as text for `..`, `tostring` and `print`, formatted like the VM
/// does (floats in Rust's shortest round-trip form, `100.0` as `100`).
fn to_text(val: NykVal) -> Vec<u8> {
    match val.tag {
        TAG_NIL => b"nil".to_vec(),
        TAG_BOOL => {
            if val.raw != 0 {
                b"true".to_vec()
            } else {
                b"false".to_vec()
            }
        }
        TAG_INT => val.raw.to_string().into_bytes(),
        TAG_FLOAT => format!("{}", f64::from_bits(val.raw as u64)).into_bytes(),
        TAG_BIGINT => bigint::of(val).map_or_else(Vec::new, |b| b.to_string().into_bytes()),
        // SAFETY: the generated code only makes string values from string
        // constants and from strings this runtime allocated.
        TAG_STRING => unsafe { val.str_bytes() }.to_vec(),
        TAG_TABLE => b"table".to_vec(),
        // SAFETY: buffer values come from this runtime.
        TAG_BUFFER => format!("buffer({})", unsafe { bufferlib::bytes(val) }.len()).into_bytes(),
        TAG_BUILTIN_PRINT => b"native function(print)".to_vec(),
        TAG_NATIVE => {
            let name = usize::try_from(val.raw)
                .ok()
                .and_then(native_entry)
                .map_or("unknown", |entry| entry.name);
            format!("native function({})", name).into_bytes()
        }
        _ => b"function".to_vec(),
    }
}

/// `a .. b`, or `__concat` when an operand is a table that has it. Without
/// one, a table is `table`, not its `__tostring`, as in the VM.
///
/// # Safety
///
/// `out` must be valid for writing, and string operands must be strings of
/// the program.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn __nyk_concat(
    out: *mut NykVal,
    a_tag: u8,
    a_raw: i64,
    b_tag: u8,
    b_raw: i64,
) {
    gc::safepoint();
    let (a, b) = (NykVal::new(a_tag, a_raw), NykVal::new(b_tag, b_raw));
    let val = if (a.tag == TAG_TABLE || b.tag == TAG_TABLE)
        && let Some(handler) = binary_metamethod(a, b, c"__concat")
    {
        first(call_value(handler, &[a, b]))
    } else {
        let mut text = to_text(a);
        text.extend_from_slice(&to_text(b));
        NykVal::string(&text)
    };
    // SAFETY: guaranteed by the caller.
    unsafe { put(out, val) }
}

/// `#v`: the byte length of a string, or the length of the array part of a
/// table, or what its `__len` returns.
///
/// # Safety
///
/// `out` must be valid for writing, and a string operand a string of the
/// program.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn __nyk_len(out: *mut NykVal, tag: u8, raw: i64) {
    let val = NykVal::new(tag, raw);
    if let Some(handler) = metamethod(val, c"__len") {
        let len = first(call_value(handler, &[val]));
        // SAFETY: guaranteed by the caller.
        return unsafe { put(out, len) };
    }
    let len = match tag {
        // SAFETY: guaranteed by the caller.
        TAG_STRING => unsafe { val.str_bytes() }.len() as i64,
        // SAFETY: guaranteed by the caller.
        TAG_TABLE => unsafe { table_mut(val, false) }.map_or(0, |t| t.array.len() as i64),
        // SAFETY: buffer values come from this runtime.
        TAG_BUFFER => unsafe { bufferlib::bytes(val) }.len() as i64,
        _ => fail("len expects string, table or buffer"),
    };
    // SAFETY: guaranteed by the caller.
    unsafe { put(out, NykVal::int(len)) }
}

/// Whether two strings, given as the `raw` of their values, have the same
/// bytes: 1 or 0.
///
/// # Safety
///
/// Both must be strings of the program or this runtime.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn __nyk_str_same(a: *const c_char, b: *const c_char) -> c_int {
    let [a, b] = [a, b].map(|s| NykVal::new(TAG_STRING, s as usize as i64));
    // SAFETY: guaranteed by the caller.
    c_int::from(unsafe { a.str_bytes() == b.str_bytes() })
}

/// The order of two strings by their bytes: negative, 0 or positive.
///
/// # Safety
///
/// As for [`__nyk_str_same`].
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn __nyk_str_cmp(a: *const c_char, b: *const c_char) -> c_int {
    let [a, b] = [a, b].map(|s| NykVal::new(TAG_STRING, s as usize as i64));
    // SAFETY: guaranteed by the caller.
    unsafe { a.str_bytes().cmp(b.str_bytes()) as c_int }
}

// ---- functions -----------------------------------------------------------------

/// A function value: a new closure object for `fn_ptr` sharing the `ncaps`
/// cells at `caps`.
///
/// # Safety
///
/// `out` must be valid for writing and `caps` must point to `ncaps` cells.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn __nyk_closure(
    out: *mut NykVal,
    fn_ptr: *mut c_void,
    ncaps: u32,
    caps: *const *mut c_void,
) {
    gc::safepoint();
    let cells = if ncaps == 0 {
        &[]
    } else {
        // SAFETY: guaranteed by the caller.
        unsafe { std::slice::from_raw_parts(caps, ncaps as usize) }
    };
    // SAFETY: guaranteed by the caller.
    unsafe { put(out, gc::new_closure(fn_ptr, cells)) }
}

/// A builtin of this runtime: its arguments in, all its results out.
type Native = for<'a> fn(&'a [NykVal]) -> Cow<'a, [NykVal]>;

/// A library function (see `stdlib.rs`), whose error is raised as a
/// runtime error by the caller.
type LibNative = fn(&[NykVal]) -> Result<Vec<NykVal>, String>;

#[derive(Clone, Copy)]
enum Func {
    Core(Native),
    Lib(LibNative),
}

struct NativeEntry {
    name: &'static str,
    /// Whether `__nyk_global_get` exposes this function as a global.
    global: bool,
    func: Func,
}

/// The native with index `idx`: the core builtins in [`NATIVES`] come
/// first, then [`stdlib::LIB_NATIVES`], then any opt-in bundled natives
/// registered by `main` (`__nyk_init_net`, `__nyk_init_http`).
fn native_entry(idx: usize) -> Option<&'static NativeEntry> {
    if let Some(entry) = NATIVES.get(idx) {
        return Some(entry);
    }
    let idx = idx - NATIVES.len();
    if let Some(entry) = stdlib::LIB_NATIVES.get(idx) {
        return Some(entry);
    }
    stdlib::extra_entry(idx - stdlib::LIB_NATIVES.len())
}

/// The global native called `name`, as a value.
fn global_native(name: &[u8]) -> Option<NykVal> {
    NATIVES
        .iter()
        .chain(stdlib::LIB_NATIVES)
        .position(|entry| entry.global && entry.name.as_bytes() == name)
        .or_else(|| stdlib::extra_global(name))
        .map(NykVal::native)
}

/// Runs native `entry` with `args` and returns its results.
fn call_native(entry: &NativeEntry, args: &[NykVal]) -> Vec<NykVal> {
    match entry.func {
        Func::Core(func) => func(args).into_owned(),
        Func::Lib(func) => func(args).unwrap_or_else(|msg| fail(&msg)),
    }
}

const NATIVE_NEXT: usize = 0;
const NATIVE_IPAIRS_STEP: usize = 1;
const NATIVE_WRAPPED_CALL: usize = 2;

/// The builtins this runtime provides. `NATIVE_NEXT` and `NATIVE_IPAIRS_STEP`
/// stay at indices 0 and 1 so `pairs`, `ipairs` and `__nyk_tfor_step` can
/// identify them directly.
static NATIVES: &[NativeEntry] = &[
    NativeEntry {
        name: "next",
        global: true,
        func: Func::Core(native_next),
    },
    NativeEntry {
        name: "ipairs iterator",
        global: false,
        func: Func::Core(native_ipairs_step),
    },
    NativeEntry {
        name: "wrapped_coroutine_call",
        global: false,
        func: Func::Core(native_wrapped_call),
    },
    NativeEntry {
        name: "select",
        global: true,
        func: Func::Core(native_select),
    },
    NativeEntry {
        name: "require",
        global: true,
        func: Func::Core(native_require),
    },
    NativeEntry {
        name: "type",
        global: true,
        func: Func::Core(native_type),
    },
    NativeEntry {
        name: "typeof",
        global: true,
        func: Func::Core(native_typeof),
    },
    NativeEntry {
        name: "tostring",
        global: true,
        func: Func::Core(native_tostring),
    },
    NativeEntry {
        name: "tonumber",
        global: true,
        func: Func::Core(native_tonumber),
    },
    NativeEntry {
        name: "int",
        global: true,
        func: Func::Core(native_int),
    },
    NativeEntry {
        name: "float",
        global: true,
        func: Func::Core(native_float),
    },
    NativeEntry {
        name: "assert",
        global: true,
        func: Func::Core(native_assert),
    },
    NativeEntry {
        name: "error",
        global: true,
        func: Func::Core(native_error),
    },
    NativeEntry {
        name: "warn",
        global: true,
        func: Func::Core(native_warn),
    },
    NativeEntry {
        name: "rawequal",
        global: true,
        func: Func::Core(native_rawequal),
    },
    NativeEntry {
        name: "rawget",
        global: true,
        func: Func::Core(native_rawget),
    },
    NativeEntry {
        name: "rawset",
        global: true,
        func: Func::Core(native_rawset),
    },
    NativeEntry {
        name: "rawlen",
        global: true,
        func: Func::Core(native_rawlen),
    },
    NativeEntry {
        name: "pairs",
        global: true,
        func: Func::Core(native_pairs),
    },
    NativeEntry {
        name: "ipairs",
        global: true,
        func: Func::Core(native_ipairs),
    },
    NativeEntry {
        name: "pcall",
        global: true,
        func: Func::Core(native_pcall),
    },
    NativeEntry {
        name: "try",
        global: true,
        func: Func::Core(native_pcall),
    },
    NativeEntry {
        name: "xpcall",
        global: true,
        func: Func::Core(native_xpcall),
    },
    NativeEntry {
        name: "setmetatable",
        global: true,
        func: Func::Core(native_setmetatable),
    },
    NativeEntry {
        name: "getmetatable",
        global: true,
        func: Func::Core(native_getmetatable),
    },
    NativeEntry {
        name: "collectgarbage",
        global: true,
        func: Func::Lib(gc::collectgarbage),
    },
];

/// Whether `val` is a coroutine handle, which `type` and `typeof` report
/// as a `"thread"`.
fn is_thread(val: NykVal) -> bool {
    // SAFETY: table values point to tables of this runtime.
    val.tag == TAG_TABLE
        && unsafe { &*(val.raw as usize as *const Table) }
            .thread
            .is_some()
}

/// `type(v)`: `"nil"`, `"boolean"`, `"number"`, `"string"`, `"table"`,
/// `"function"`, `"buffer"` or `"thread"`.
fn native_type(args: &[NykVal]) -> Cow<'_, [NykVal]> {
    let val = args.first().copied().unwrap_or(NykVal::NIL);
    let name = if is_thread(val) {
        c"thread"
    } else {
        val.type_cstr()
    };
    Cow::Owned(vec![NykVal::static_str(name)])
}

/// `typeof(v)`: like `type`, telling integers (`"bigint"`) apart from floats
/// (`"float"`), matching the VM.
fn native_typeof(args: &[NykVal]) -> Cow<'_, [NykVal]> {
    let val = args.first().copied().unwrap_or(NykVal::NIL);
    let name = if is_thread(val) {
        c"thread"
    } else {
        val.typeof_cstr()
    };
    Cow::Owned(vec![NykVal::static_str(name)])
}

/// Calling a `coroutine.wrap` table (see `corolib.rs`).
fn native_wrapped_call(args: &[NykVal]) -> Cow<'_, [NykVal]> {
    Cow::Owned(corolib::wrapped_call(args))
}

/// `tostring(v)`: converts a value to a string, through `__tostring`.
fn native_tostring(args: &[NykVal]) -> Cow<'_, [NykVal]> {
    let val = args.first().copied().unwrap_or(NykVal::NIL);
    let out = match val.tag {
        TAG_STRING => val,
        TAG_NIL => NykVal::static_str(c"nil"),
        TAG_BOOL => NykVal::static_str(if val.raw != 0 { c"true" } else { c"false" }),
        TAG_TABLE => NykVal::string(&display(val)),
        TAG_FN => NykVal::static_str(c"function"),
        TAG_BUILTIN_PRINT => NykVal::static_str(c"native function(print)"),
        _ => NykVal::string(&to_text(val)),
    };
    Cow::Owned(vec![out])
}

/// `val` with its sign flipped when `neg`: the integer after a `-`.
fn signed(neg: bool, val: Option<NykVal>) -> Option<NykVal> {
    let val = val?;
    if neg {
        bigint::arith(bigint::op::NEG, val, val).ok()
    } else {
        Some(val)
    }
}

/// `tonumber(v, base?)`: converts a string (or number) to a number, or nil.
fn native_tonumber(args: &[NykVal]) -> Cow<'_, [NykVal]> {
    const MAX_LEN: usize = 65_536;
    let val = args.first().copied().unwrap_or(NykVal::NIL);

    if let Some(&base_val) = args.get(1)
        && base_val.tag != TAG_NIL
    {
        let base = match base_val.tag {
            TAG_INT => base_val.raw,
            TAG_FLOAT => f64::from_bits(base_val.raw as u64) as i64,
            _ => fail("bad argument #2 to 'tonumber' (base out of range)"),
        };
        if !(2..=36).contains(&base) {
            fail("bad argument #2 to 'tonumber' (base out of range)");
        }
        if val.tag != TAG_STRING {
            return Cow::Owned(vec![NykVal::NIL]);
        }
        // SAFETY: string values come from the program.
        let Ok(s) = std::str::from_utf8(unsafe { val.str_bytes() }) else {
            return Cow::Owned(vec![NykVal::NIL]);
        };
        if s.len() > MAX_LEN {
            return Cow::Owned(vec![NykVal::NIL]);
        }
        let s_trimmed = s.trim();
        let (neg, s_digits) = if let Some(stripped) = s_trimmed.strip_prefix('-') {
            (true, stripped.trim_start())
        } else if let Some(stripped) = s_trimmed.strip_prefix('+') {
            (false, stripped.trim_start())
        } else {
            (false, s_trimmed)
        };
        let s_digits = if base == 16 {
            s_digits
                .strip_prefix("0x")
                .or_else(|| s_digits.strip_prefix("0X"))
                .unwrap_or(s_digits)
        } else {
            s_digits
        };
        if s_digits.is_empty() {
            return Cow::Owned(vec![NykVal::NIL]);
        }
        let out = signed(neg, bigint::parse(s_digits, base as u32));
        return Cow::Owned(vec![out.unwrap_or(NykVal::NIL)]);
    }

    let out = match val.tag {
        TAG_INT | TAG_FLOAT | TAG_BIGINT => val,
        TAG_STRING => {
            // SAFETY: string values come from the program.
            let Ok(s) = std::str::from_utf8(unsafe { val.str_bytes() }) else {
                return Cow::Owned(vec![NykVal::NIL]);
            };
            if s.len() > MAX_LEN {
                return Cow::Owned(vec![NykVal::NIL]);
            }
            let s_trimmed = s.trim();
            let (neg, s_rest) = if let Some(stripped) = s_trimmed.strip_prefix('-') {
                (true, stripped.trim_start())
            } else if let Some(stripped) = s_trimmed.strip_prefix('+') {
                (false, stripped.trim_start())
            } else {
                (false, s_trimmed)
            };
            if let Some(stripped_hex) = s_rest
                .strip_prefix("0x")
                .or_else(|| s_rest.strip_prefix("0X"))
                && !stripped_hex.is_empty()
                && let Some(i) = signed(neg, bigint::parse(stripped_hex, 16))
            {
                return Cow::Owned(vec![i]);
            }
            if let Some(i) = bigint::parse(s_trimmed, 10) {
                i
            } else if let Ok(f) = s_trimmed.parse::<f64>() {
                NykVal::float(f)
            } else {
                NykVal::NIL
            }
        }
        _ => NykVal::NIL,
    };
    Cow::Owned(vec![out])
}

/// `int(v)`: truncates a float toward zero or parses a decimal integer string.
fn native_int(args: &[NykVal]) -> Cow<'_, [NykVal]> {
    const MAX_LEN: usize = 65_536;
    let val = args.first().copied().unwrap_or(NykVal::NIL);
    let out = match val.tag {
        TAG_INT | TAG_BIGINT => val,
        TAG_FLOAT => {
            bigint::from_float(f64::from_bits(val.raw as u64).trunc()).unwrap_or(NykVal::int(0))
        }
        TAG_STRING => {
            // SAFETY: string values come from the program.
            let bytes = unsafe { val.str_bytes() };
            if bytes.len() > MAX_LEN {
                fail("integer string exceeds maximum length limit (65536 bytes)");
            }
            let Ok(s) = std::str::from_utf8(bytes) else {
                fail("invalid integer string");
            };
            bigint::parse(s, 10).unwrap_or_else(|| fail("invalid integer string"))
        }
        _ => fail("int expects number or string"),
    };
    Cow::Owned(vec![out])
}

/// `float(v)`: converts a number or numeric string to a float.
fn native_float(args: &[NykVal]) -> Cow<'_, [NykVal]> {
    let val = args.first().copied().unwrap_or(NykVal::NIL);
    let out = match val.tag {
        TAG_FLOAT => val,
        TAG_INT => NykVal::float(val.raw as f64),
        TAG_BIGINT => NykVal::float(bigint::of(val).map_or(0.0, bigint::to_f64)),
        TAG_STRING => {
            // SAFETY: string values come from the program.
            let Ok(s) = std::str::from_utf8(unsafe { val.str_bytes() }) else {
                fail("invalid float string");
            };
            match s.parse::<f64>() {
                Ok(f) => NykVal::float(f),
                Err(_) => fail("invalid float string"),
            }
        }
        _ => fail("float expects number or string"),
    };
    Cow::Owned(vec![out])
}

/// `assert(cond, msg?)`: raises `msg` (default `"assertion failed"`) when
/// `cond` is falsy, otherwise returns `cond` (matching the VM).
fn native_assert(args: &[NykVal]) -> Cow<'_, [NykVal]> {
    let cond = args.first().copied().unwrap_or(NykVal::NIL);
    if !cond.is_truthy() {
        match args.get(1) {
            Some(&msg) => raise(to_text(msg)),
            None => fail("assertion failed"),
        }
    }
    Cow::Owned(vec![cond])
}

/// `error(msg?)`: raises `msg` (default `"error"`).
fn native_error(args: &[NykVal]) -> Cow<'_, [NykVal]> {
    match args.first() {
        Some(&msg) => raise(to_text(msg)),
        None => fail("error"),
    }
}

/// `pcall(f, ...)` (and `try`, its name in the bundled libraries): calls `f`
/// with the remaining arguments and returns `true` and its results, or
/// `false` and the message of the error it raised.
fn native_pcall(args: &[NykVal]) -> Cow<'_, [NykVal]> {
    let Some((&func, rest)) = args.split_first() else {
        fail("pcall expects at least 1 argument");
    };
    Cow::Owned(match protect(|| call_direct(func, rest)) {
        Ok(mut results) => {
            results.insert(0, NykVal::bool(true));
            results
        }
        Err(msg) => vec![NykVal::bool(false), NykVal::string(&msg)],
    })
}

/// `xpcall(f, handler, ...)`: like `pcall`, but the message of an error goes
/// through `handler`, whose first result comes back after `false`.
fn native_xpcall(args: &[NykVal]) -> Cow<'_, [NykVal]> {
    if args.len() < 2 {
        fail("xpcall expects at least 2 arguments");
    }
    let (func, handler) = (args[0], args[1]);
    Cow::Owned(match protect(|| call_direct(func, &args[2..])) {
        Ok(mut results) => {
            results.insert(0, NykVal::bool(true));
            results
        }
        Err(msg) => {
            let err = NykVal::string(&msg);
            match as_callback(|| protect(|| call_direct(handler, &[err]))) {
                Ok(results) => vec![NykVal::bool(false), results.first().copied().unwrap_or(err)],
                Err(inner) => {
                    let mut text = b"error in error handling: ".to_vec();
                    text.extend_from_slice(&inner);
                    vec![NykVal::bool(false), NykVal::string(&text)]
                }
            }
        }
    })
}

/// `warn(...)`: writes `warning: ` and its arguments to stderr.
fn native_warn(args: &[NykVal]) -> Cow<'_, [NykVal]> {
    // SAFETY: `fflush(NULL)` flushes stdout so output stays ordered with `print`.
    unsafe { fflush(std::ptr::null_mut()) };
    let mut line = b"warning: ".to_vec();
    for &arg in args {
        line.extend_from_slice(&to_text(arg));
    }
    eprintln!("{}", String::from_utf8_lossy(&line));
    Cow::Borrowed(&[])
}

/// `rawequal(a, b)`: compares two values without metamethods or int/float
/// coercion, matching the VM's `builtin_rawequal`.
fn native_rawequal(args: &[NykVal]) -> Cow<'_, [NykVal]> {
    let a = args.first().copied().unwrap_or(NykVal::NIL);
    let b = args.get(1).copied().unwrap_or(NykVal::NIL);
    let eq = a.tag == b.tag
        && match a.tag {
            TAG_NIL => true,
            TAG_BOOL => (a.raw != 0) == (b.raw != 0),
            TAG_INT => a.raw == b.raw,
            TAG_FLOAT => f64::from_bits(a.raw as u64) == f64::from_bits(b.raw as u64),
            // SAFETY: string values come from the program.
            TAG_STRING => unsafe { a.str_bytes() == b.str_bytes() },
            TAG_BIGINT => bigint::of(a) == bigint::of(b),
            _ => a.raw == b.raw,
        };
    Cow::Owned(vec![NykVal::bool(eq)])
}

/// `rawget(t, k)`: reads `t[k]` without metamethods.
fn native_rawget(args: &[NykVal]) -> Cow<'_, [NykVal]> {
    let Some(&tbl) = args.first() else {
        fail("rawget expects a table");
    };
    if tbl.tag != TAG_TABLE {
        fail("rawget expects a table");
    }
    let key = args.get(1).copied().unwrap_or(NykVal::NIL);
    // SAFETY: `tbl` is a table of this runtime.
    let val = unsafe { &*(tbl.raw as usize as *const Table) }.get(key);
    Cow::Owned(vec![val])
}

/// `rawset(t, k, v)`: writes `t[k] = v` without metamethods and returns `t`.
fn native_rawset(args: &[NykVal]) -> Cow<'_, [NykVal]> {
    let Some(&tbl) = args.first() else {
        fail("rawset expects a table");
    };
    if tbl.tag != TAG_TABLE {
        fail("rawset expects a table");
    }
    let key = args.get(1).copied().unwrap_or(NykVal::NIL);
    let val = args.get(2).copied().unwrap_or(NykVal::NIL);
    // SAFETY: `tbl` is a table of this runtime and no other borrow exists.
    let table = unsafe { table_mut(tbl, true) }.unwrap_or_else(|msg| fail(&msg));
    if let Err(msg) = table.set(key, val) {
        fail(msg);
    }
    Cow::Owned(vec![tbl])
}

/// `rawlen(v)`: raw length of a table, string, or buffer.
fn native_rawlen(args: &[NykVal]) -> Cow<'_, [NykVal]> {
    let Some(&val) = args.first() else {
        fail("rawlen expects 1 argument");
    };
    let len = match val.tag {
        // SAFETY: `val` is a table of this runtime.
        TAG_TABLE => unsafe { &*(val.raw as usize as *const Table) }.array.len() as i64,
        // SAFETY: string values come from the program.
        TAG_STRING => unsafe { val.str_bytes() }.len() as i64,
        // SAFETY: `val` is a buffer of this runtime.
        TAG_BUFFER => unsafe { bufferlib::bytes(val) }.len() as i64,
        _ => fail("rawlen expects table, string, or buffer"),
    };
    Cow::Owned(vec![NykVal::int(len)])
}

/// `next(t, key?)`: the entry after `key` in deterministic iteration order,
/// or nil at the end.
fn native_next(args: &[NykVal]) -> Cow<'_, [NykVal]> {
    let Some(&tbl) = args.first() else {
        fail("next expects a table");
    };
    if tbl.tag != TAG_TABLE {
        fail("next expects a table");
    }
    let key = args.get(1).copied().unwrap_or(NykVal::NIL);
    // SAFETY: `tbl` is a table of this runtime.
    let table = unsafe { &*(tbl.raw as usize as *const Table) };
    match table.next_entry(key) {
        Ok(Some((k, v))) => Cow::Owned(vec![k, v]),
        Ok(None) => Cow::Owned(vec![NykVal::NIL]),
        Err(msg) => fail(msg),
    }
}

/// `pairs(t)`: returns `next, t, nil`, or what its `__pairs` returns.
fn native_pairs(args: &[NykVal]) -> Cow<'_, [NykVal]> {
    let Some(&tbl) = args.first() else {
        fail("pairs expects a table");
    };
    if tbl.tag != TAG_TABLE {
        fail("pairs expects a table");
    }
    if let Some(handler) = metamethod(tbl, c"__pairs") {
        let mut results = call_value(handler, &[tbl]);
        results.resize(3, NykVal::NIL);
        return Cow::Owned(results);
    }
    Cow::Owned(vec![NykVal::native(NATIVE_NEXT), tbl, NykVal::NIL])
}

/// Iterator step returned by `ipairs(t)`.
fn native_ipairs_step(args: &[NykVal]) -> Cow<'_, [NykVal]> {
    let tbl = args.first().copied().unwrap_or(NykVal::NIL);
    let index = match args.get(1) {
        Some(&v) if v.tag == TAG_INT => v.raw.wrapping_add(1),
        _ => 1,
    };
    let val = if tbl.tag == TAG_STRING {
        NykVal::NIL
    } else {
        // SAFETY: a table value comes from this runtime.
        match unsafe { table_mut(tbl, false) } {
            Ok(table) => table.get(NykVal::int(index)),
            Err(msg) => fail(&msg),
        }
    };
    if val.tag == TAG_NIL {
        Cow::Owned(vec![NykVal::NIL])
    } else {
        Cow::Owned(vec![NykVal::int(index), val])
    }
}

/// `ipairs(t)`: returns `ipairs_step, t, 0`.
fn native_ipairs(args: &[NykVal]) -> Cow<'_, [NykVal]> {
    let tbl = args.first().copied().unwrap_or(NykVal::NIL);
    if tbl.tag != TAG_TABLE && tbl.tag != TAG_STRING {
        fail(&format!("ipairs expects a table, got {}", tbl.type_name()));
    }
    Cow::Owned(vec![
        NykVal::native(NATIVE_IPAIRS_STEP),
        tbl,
        NykVal::int(0),
    ])
}

/// `select(n, ...)`: the remaining arguments from the `n`th on (counting
/// from the end when negative), or `select("#", ...)`: how many there are.
fn native_select(args: &[NykVal]) -> Cow<'_, [NykVal]> {
    const BAD_INDEX: &str = "select expects '#' or an index within range";
    let Some((selector, rest)) = args.split_first() else {
        fail(BAD_INDEX);
    };
    // SAFETY: string values come from the program.
    if selector.tag == TAG_STRING && unsafe { selector.str_bytes() } == b"#" {
        return Cow::Owned(vec![NykVal::int(rest.len() as i64)]);
    }
    // Like the VM, only an integer selects (not a float with an integer
    // value).
    if selector.tag != TAG_INT {
        fail(BAD_INDEX);
    }
    let n = selector.raw;
    if n > 0 {
        Cow::Borrowed(
            rest.get(usize::try_from(n - 1).unwrap_or(usize::MAX)..)
                .unwrap_or(&[]),
        )
    } else if n < 0 && n.unsigned_abs() <= rest.len() as u64 {
        Cow::Borrowed(&rest[rest.len() - n.unsigned_abs() as usize..])
    } else {
        fail(BAD_INDEX)
    }
}

thread_local! {
    /// The return area: where a function leaves its results (see "Calls and
    /// multiple values" above). It holds at least as many values as the
    /// largest request so far; only the first `n` of a call that returned
    /// `n` results mean anything.
    static RETURN_AREA: RefCell<Vec<NykVal>> = const { RefCell::new(Vec::new()) };
}

/// The return area, with room for at least `n` values. A later call may
/// move it, but what it holds stays. `__nyk_ret_buf(0)` is where the results
/// of the call that just returned are.
#[unsafe(no_mangle)]
pub extern "C-unwind" fn __nyk_ret_buf(n: u32) -> *mut NykVal {
    RETURN_AREA.with_borrow_mut(|area| {
        if area.len() < n as usize {
            area.resize(n as usize, NykVal::NIL);
        }
        area.as_mut_ptr()
    })
}

/// Leaves `vals` in the return area and returns how many there are.
fn set_results(vals: &[NykVal]) -> u32 {
    let Ok(count) = u32::try_from(vals.len()) else {
        fail("too many return values");
    };
    let area = __nyk_ret_buf(count);
    if count > 0 {
        // SAFETY: the area holds at least `vals.len()` values, and `vals` is not
        // in it (the generated code passes arguments from its own stack, and
        // natives return their own values or a slice of the arguments).
        unsafe { std::ptr::copy(vals.as_ptr(), area, vals.len()) };
    }
    count
}

/// Calls a value that the generated code does not call directly: a builtin
/// of this runtime, a callable table of it (such as a `string.gmatch`
/// iterator), and, for natives that call back into the program, a
/// generated function or `print`. Anything else is an error. Returns the
/// number of results, which are in the return area.
///
/// # Safety
///
/// `argv` must point to `argc` values, or `argc` must be 0.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn __nyk_call_dyn(
    tag: u8,
    raw: i64,
    argc: u32,
    argv: *const NykVal,
) -> u32 {
    // SAFETY: guaranteed by the caller.
    unsafe { call_dyn(tag, raw, argc, argv, false) }
}

/// [`__nyk_call_dyn`] for a call whose only argument is a table that nothing
/// but the call has: the program wrote it as `f { ... }`.
///
/// # Safety
///
/// `argv` must point to `argc` values, or `argc` must be 0.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn __nyk_call_owned(
    tag: u8,
    raw: i64,
    argc: u32,
    argv: *const NykVal,
) -> u32 {
    // SAFETY: guaranteed by the caller.
    unsafe { call_dyn(tag, raw, argc, argv, true) }
}

#[inline(always)]
unsafe fn call_dyn(tag: u8, raw: i64, argc: u32, argv: *const NykVal, owned: bool) -> u32 {
    let callee = NykVal::new(tag, raw);
    // SAFETY: guaranteed by the caller.
    let call_args = unsafe { args(argc, argv) };
    match tag {
        TAG_FN => {
            let env = raw as usize as *const c_void;
            // SAFETY: word 0 of a closure object is its code, a generated
            // function with the signature of `ModuleChunk`.
            let code: ModuleChunk = unsafe { std::mem::transmute(*(env as *const *const c_void)) };
            // SAFETY: the closure object is the function's `env`, and the
            // arguments are valid for the call.
            return unsafe { code(env, argv, argc) };
        }
        TAG_BUILTIN_PRINT => {
            print_values(call_args);
            return 0;
        }
        _ => {}
    }
    gc::safepoint();
    let entry = match tag {
        TAG_NATIVE => usize::try_from(raw).ok().and_then(native_entry),
        TAG_TABLE => {
            // SAFETY: table values come from this runtime.
            let call = unsafe { table_mut(callee, false) }
                .ok()
                .and_then(|t| t.call);
            if let Some(entry) = call.and_then(native_entry) {
                let mut with_self = Vec::with_capacity(call_args.len() + 1);
                with_self.push(callee);
                with_self.extend_from_slice(call_args);
                return gc::with_roots(&with_self, || set_results(&call_native(entry, &with_self)));
            }
            if let &[given] = call_args
                && let Some(instance) = structs::construct(callee, given, owned)
            {
                return set_results(&[instance]);
            }
            return call_table(callee, call_args);
        }
        _ => None,
    };
    let Some(entry) = entry else {
        fail(&format!(
            "attempted to call non-function ({})",
            callee.type_name()
        ));
    };
    set_results(&call_native(entry, call_args))
}

/// Calls any callable value with `args` and returns its results: how the
/// library functions call back into the program (`table.sort`'s
/// comparator, `string.gsub`'s replacement function, a metamethod). The
/// callee cannot yield (see `corolib.rs`).
fn call_value(f: NykVal, call_args: &[NykVal]) -> Vec<NykVal> {
    as_callback(|| {
        let defers = defer::height();
        let call = std::panic::AssertUnwindSafe(|| call_direct(f, call_args));
        std::panic::catch_unwind(call).unwrap_or_else(|payload| {
            // What the callee deferred is part of the callback, so it runs
            // before the native sees the error, and cannot yield either.
            let payload = match payload.downcast::<Raised>() {
                Ok(raised) => match defer::unwind(defers) {
                    Some(newer) => Box::new(Raised(newer)),
                    None => raised,
                },
                Err(other) => other,
            };
            std::panic::resume_unwind(payload)
        })
    })
}

/// Runs `f`, which calls back into the program from a native, so that the
/// program cannot yield in it.
fn as_callback<T>(f: impl FnOnce() -> T) -> T {
    /// Leaves the callback count as it was, however the call ends.
    struct Callback;
    impl Drop for Callback {
        fn drop(&mut self) {
            CALLBACKS.set(CALLBACKS.get() - 1);
        }
    }
    CALLBACKS.set(CALLBACKS.get() + 1);
    let _callback = Callback;
    f()
}

/// Calls `f` like [`call_value`], but as part of the program rather than a
/// native callback: a coroutine's function or the body of a `pcall`, which
/// may yield.
fn call_direct(f: NykVal, call_args: &[NykVal]) -> Vec<NykVal> {
    let n = gc::with_roots(call_args, || {
        // SAFETY: `call_args` holds `call_args.len()` values.
        unsafe { __nyk_call_dyn(f.tag, f.raw, call_args.len() as u32, call_args.as_ptr()) }
    });
    if n == 0 {
        return Vec::new();
    }
    // SAFETY: the callee left its `n` results in the return area.
    unsafe { std::slice::from_raw_parts(__nyk_ret_buf(0), n as usize) }.to_vec()
}

unsafe extern "C" {
    fn fwrite(ptr: *const c_void, size: usize, count: usize, stream: *mut c_void) -> usize;
}

// C's `stdout` stream. It is a global on glibc, musl and bionic, has another
// name on Apple's libc, and on the Windows UCRT comes from a function (where
// `printf` is only an inline header function, so it can't be called either).
#[cfg(windows)]
fn c_stdout() -> *mut c_void {
    unsafe extern "C" {
        fn __acrt_iob_func(index: u32) -> *mut c_void;
    }
    // SAFETY: index 1 is stdout.
    unsafe { __acrt_iob_func(1) }
}

#[cfg(target_vendor = "apple")]
fn c_stdout() -> *mut c_void {
    unsafe extern "C" {
        static __stdoutp: *mut c_void;
    }
    // SAFETY: libc sets the stream up before `main`.
    unsafe { __stdoutp }
}

#[cfg(not(any(windows, target_vendor = "apple")))]
fn c_stdout() -> *mut c_void {
    unsafe extern "C" {
        static stdout: *mut c_void;
    }
    // SAFETY: libc sets the stream up before `main`.
    unsafe { stdout }
}

/// Writes `bytes` to stdout through C stdio, where the generated `print`
/// writes, so the two stay in order.
fn write_stdout(bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    // SAFETY: `fwrite` reads exactly `bytes.len()` bytes of `bytes`.
    unsafe { fwrite(bytes.as_ptr().cast(), 1, bytes.len(), c_stdout()) };
}

/// `print(...)`: the values as text, separated by tabs, and a newline.
fn print_values(vals: &[NykVal]) {
    let mut line = Vec::new();
    for (i, &v) in vals.iter().enumerate() {
        if i > 0 {
            line.push(b'\t');
        }
        line.extend_from_slice(&display(v));
    }
    line.push(b'\n');
    write_stdout(&line);
}

/// Prints one value without a separator or newline, as the VM formats it;
/// the generated `print` calls it for each argument.
#[unsafe(no_mangle)]
pub extern "C-unwind" fn __nyk_print_val(tag: u8, raw: i64) {
    write_stdout(&display(NykVal::new(tag, raw)));
}

/// One step of direct table iteration (`for k, v in t` or `for k, v in pairs(t)`),
/// matching the VM's `table_for_step_into`: `*state` holds the progress (nil
/// before the first step, an integer while walking the array part, then a
/// snapshot table of the remaining hash keys reversed). Single-variable loops
/// (`retc == 1`) receive values; two-or-more-variable loops receive `(k, v)`.
///
/// # Safety
///
/// `table_val` must be a table of this runtime, and `state` must be valid for
/// reads and writes.
unsafe fn table_for_step(table_val: NykVal, state: *mut NykVal, retc: u32) -> u32 {
    let table_ptr = table_val.raw as usize as *const Table;
    // SAFETY: guaranteed by the caller.
    let cur_state = unsafe { *state };
    let mut next_index = match cur_state.tag {
        TAG_INT if cur_state.raw >= 0 => cur_state.raw as usize,
        TAG_ITER_SNAPSHOT => usize::MAX,
        _ => 0,
    };
    // SAFETY: `table_ptr` is a live table and no mutable borrow exists yet.
    let array_len = unsafe { &*table_ptr }.array.len();
    while next_index < array_len {
        // SAFETY: `next_index < array_len`.
        let v = unsafe { &*table_ptr }.array[next_index];
        next_index += 1;
        if v.tag != TAG_NIL {
            let idx_val = NykVal::int(next_index as i64);
            // SAFETY: guaranteed by the caller.
            unsafe { *state = idx_val };
            return if retc > 1 {
                set_results(&[idx_val, v])
            } else {
                set_results(&[v])
            };
        }
    }
    let snapshot_ptr = if cur_state.tag == TAG_ITER_SNAPSHOT {
        cur_state.raw as usize as *mut Table
    } else {
        // SAFETY: `table_ptr` is a live table.
        let table = unsafe { &*table_ptr };
        if table.hash.is_empty() {
            return 0;
        }
        let mut keys = table.sorted_hash_keys();
        keys.reverse();
        let snapshot = gc::new_table(Table {
            array: keys,
            ..Table::default()
        });
        // SAFETY: guaranteed by the caller.
        unsafe { *state = NykVal::new(TAG_ITER_SNAPSHOT, snapshot as usize as i64) };
        snapshot
    };
    loop {
        // Pop in its own scope so no mutable borrow of `snapshot_ptr` overlaps
        // the shared read of `table_ptr`.
        let key = {
            // SAFETY: `snapshot_ptr` is a table allocated by this function.
            unsafe { &mut *snapshot_ptr }.array.pop()
        };
        let Some(key) = key else {
            return 0;
        };
        // SAFETY: `table_ptr` is a live table and the borrow above has ended.
        let value = unsafe { &*table_ptr }.get(key);
        if value.tag != TAG_NIL {
            return if retc > 1 {
                set_results(&[key, value])
            } else {
                set_results(&[value])
            };
        }
    }
}

/// One step of a generic `for` loop whose iterator is not a generated function
/// (or `print`), matching the VM's `tfor_call`: iterates a table directly,
/// rewrites `pairs(t)` (`next`, `t`, `nil`) to table iteration that gives the
/// key first however many variables the loop has, and falls back to
/// `__nyk_call_dyn(base, [state, ctrl])` for everything else (such as `ipairs`
/// or a non-callable value).
///
/// # Safety
///
/// `base`, `state` and `ctrl` must be valid for reads and writes.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn __nyk_tfor_step(
    base: *mut NykVal,
    state: *mut NykVal,
    ctrl: *mut NykVal,
    retc: u32,
) -> u32 {
    gc::safepoint();
    // SAFETY: guaranteed by the caller.
    let base_val = unsafe { *base };
    // SAFETY: guaranteed by the caller.
    let state_val = unsafe { *state };
    // SAFETY: guaranteed by the caller.
    let ctrl_val = unsafe { *ctrl };

    // SAFETY: table values come from this runtime.
    let callable = base_val.tag == TAG_TABLE
        && unsafe { table_mut(base_val, false) }.is_ok_and(|t| t.call.is_some());
    if base_val.tag == TAG_TABLE && !callable {
        // SAFETY: `base_val` is a table of this runtime and `state` is valid.
        return unsafe { table_for_step(base_val, state, retc) };
    }
    if base_val.tag == TAG_ITER_PAIRS {
        let table = NykVal::new(TAG_TABLE, base_val.raw);
        // SAFETY: `raw` is a table of this runtime and `state` is valid.
        return unsafe { table_for_step(table, state, retc.max(2)) };
    }
    if base_val.tag == TAG_NATIVE
        && base_val.raw == NATIVE_NEXT as i64
        && ctrl_val.tag == TAG_NIL
        && state_val.tag == TAG_TABLE
    {
        // SAFETY: guaranteed by the caller.
        unsafe {
            *base = NykVal::new(TAG_ITER_PAIRS, state_val.raw);
            *state = NykVal::NIL;
        }
        // SAFETY: `state_val` is a table of this runtime and `state` is valid.
        return unsafe { table_for_step(state_val, state, retc.max(2)) };
    }
    if base_val.tag != TAG_NATIVE && !callable {
        fail("attempt to call a non-function value");
    }
    let call_args = [state_val, ctrl_val];
    // SAFETY: `call_args` holds 2 values.
    unsafe { __nyk_call_dyn(base_val.tag, base_val.raw, 2, call_args.as_ptr()) }
}

/// Marks the values that this runtime itself holds on to.
fn mark_roots(marker: &mut gc::Marker) {
    marker.mark_all(
        globals()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values(),
    );
    MODULES.with_borrow(|modules| {
        for state in modules.state.values() {
            let (ModuleState::Loading(val) | ModuleState::Done(val)) = state;
            marker.mark(*val);
        }
    });
    stdlib::mark_roots(marker);
    jsonlib::mark_roots(marker);
    extlib::mark_roots(marker);
    tasklib::mark_roots(marker);
    defer::mark_roots(marker);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protect_catches_runtime_errors_and_nests() {
        assert_eq!(protect(|| 7), Ok(7));
        assert_eq!(protect(|| -> () { fail("outer") }), Err(b"outer".to_vec()));
        let nested = protect(|| {
            let inner = protect(|| -> () { raise(b"inner".to_vec()) });
            assert_eq!(inner, Err(b"inner".to_vec()));
            assert_eq!(CATCHERS.get(), 1);
            fail("after")
        });
        assert_eq!(nested, Err::<(), _>(b"after".to_vec()));
        assert_eq!(CATCHERS.get(), 0);
        // A panic that is not a runtime error is a bug and keeps unwinding.
        let bug = std::panic::catch_unwind(|| protect(|| panic!("bug")));
        assert!(bug.is_err());
        assert_eq!(CATCHERS.get(), 0);
    }

    /// Calls the builtin `name` and returns all its results.
    fn call_all(name: &str, args: &[NykVal]) -> Vec<NykVal> {
        let cname = std::ffi::CString::new(name).unwrap();
        let mut callee = NykVal::NIL;
        // SAFETY: a valid out-pointer, a NUL-terminated name and
        // `args.len()` values at `args`; the results are the first `n` of
        // the return area.
        unsafe {
            __nyk_global_get(&mut callee, cname.as_ptr());
            let n = __nyk_call_dyn(callee.tag, callee.raw, args.len() as u32, args.as_ptr());
            std::slice::from_raw_parts(__nyk_ret_buf(0), n as usize).to_vec()
        }
    }

    /// The first result of the builtin `name`, nil if it returns none.
    fn call(name: &str, args: &[NykVal]) -> NykVal {
        call_all(name, args).first().copied().unwrap_or(NykVal::NIL)
    }

    #[test]
    fn floats_print_like_the_vm() {
        let cases: &[(f64, &str)] = &[
            (1.5, "1.5"),
            (2.0, "2"),
            (-0.5, "-0.5"),
            (1.0 / 3.0, "0.3333333333333333"),
            (std::f64::consts::PI, "3.141592653589793"),
            (0.1 + 0.2, "0.30000000000000004"),
            (1e16, "10000000000000000"),
            (-0.0, "-0"),
            (f64::INFINITY, "inf"),
            (f64::NEG_INFINITY, "-inf"),
            (f64::NAN, "NaN"),
        ];
        for &(f, want) in cases {
            assert_eq!(
                String::from_utf8(to_text(NykVal::float(f))).unwrap(),
                want,
                "{}",
                f
            );
        }
    }

    static CHUNK_RUNS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

    /// A module chunk like the generated ones: returns the number of runs.
    unsafe extern "C-unwind" fn counting_chunk(
        _env: *const c_void,
        _args: *const NykVal,
        _n: u32,
    ) -> u32 {
        let runs = CHUNK_RUNS.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        set_results(&[NykVal::int(i64::from(runs))])
    }

    #[test]
    fn require_runs_a_module_once_whatever_its_name() {
        // The closure object of a module: its code in word 0.
        let object: &'static [*const c_void; 1] =
            Box::leak(Box::new([counting_chunk as *const c_void]));
        let object = object.as_ptr() as *const c_void;
        for name in [c"dir/mod", c"./dir/mod.nyk"] {
            // SAFETY: NUL-terminated names and a closure object that lives
            // forever, whose code has the generated functions' signature.
            unsafe { __nyk_module(name.as_ptr(), object) };
        }
        let first = call("require", &[NykVal::string(b"dir/mod")]);
        let second = call("require", &[NykVal::string(b"./dir/mod.nyk")]);
        assert_eq!((first, second), (NykVal::int(1), NykVal::int(1)));
        assert_eq!(CHUNK_RUNS.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn require_finds_a_built_name_by_its_files_path() {
        // A new table each run: getting the same one back means it ran once.
        unsafe extern "C-unwind" fn table_chunk(
            _env: *const c_void,
            _a: *const NykVal,
            _n: u32,
        ) -> u32 {
            let mut t = NykVal::NIL;
            // SAFETY: a valid out-pointer.
            unsafe { __nyk_table_new(&mut t, 0, 0) };
            set_results(&[t])
        }
        let object: &'static [*const c_void; 1] =
            Box::leak(Box::new([table_chunk as *const c_void]));
        let ptr = object.as_ptr() as *const c_void;
        // SAFETY: a static path and a closure object that outlives the test.
        unsafe { __nyk_module_path(c"scenes/intro.nyk".as_ptr(), 1, ptr) };
        let a = call("require", &[NykVal::string(b"scenes/intro")]);
        let b = call("require", &[NykVal::string(b"./scenes//intro.nyk")]);
        let c = call("require", &[NykVal::string(b"scenes.intro")]);
        assert_eq!(a.tag, TAG_TABLE);
        assert_eq!(a, b);
        assert_eq!(a, c);
    }

    #[test]
    fn module_candidates_follow_the_vm() {
        let c = module_candidates("a.b");
        assert_eq!(c[0], "a/b.nyk");
        assert!(c.contains(&"a.nyk".to_string()));
        assert!(c.contains(&"a.b/init.nyk".to_string()));
        assert_eq!(module_candidates("x/y.nyk").last().unwrap(), "x/y.nyk");
        assert!(module_candidates("./x").contains(&"x.nyk".to_string()));
        assert!(traverses(b"../x") && traverses(b"/etc/x") && traverses(b"C:x"));
        assert!(!traverses(b"scenes/x"));
    }

    #[test]
    fn nyk_val_matches_the_ir_layout() {
        // `{ i8, i64 }`: the tag at offset 0, the payload 8-aligned.
        assert_eq!(std::mem::offset_of!(NykVal, tag), 0);
        assert_eq!(
            std::mem::offset_of!(NykVal, raw),
            std::mem::align_of::<i64>()
        );
    }

    #[test]
    fn select_picks_an_argument() {
        let a = [
            NykVal::int(3),
            NykVal::int(10),
            NykVal::int(20),
            NykVal::int(30),
        ];
        assert_eq!(call("select", &a), NykVal::int(30));
        let b = [NykVal::int(-1), NykVal::int(10), NykVal::int(20)];
        assert_eq!(call("select", &b), NykVal::int(20));
        let c = [NykVal::string(b"#"), NykVal::NIL, NykVal::NIL];
        assert_eq!(call("select", &c), NykVal::int(2));
        let d = [NykVal::int(5), NykVal::int(1)];
        assert_eq!(call("select", &d), NykVal::NIL);
    }

    #[test]
    fn select_returns_every_value_from_its_index_on() {
        let (x, y, z) = (NykVal::int(10), NykVal::int(20), NykVal::int(30));
        assert_eq!(call_all("select", &[NykVal::int(2), x, y, z]), [y, z]);
        assert_eq!(call_all("select", &[NykVal::int(1), x, y, z]), [x, y, z]);
        assert_eq!(call_all("select", &[NykVal::int(-2), x, y, z]), [y, z]);
        assert_eq!(call_all("select", &[NykVal::int(-3), x, y, z]), [x, y, z]);
        // Past the end there is nothing, which is not an error.
        assert_eq!(call_all("select", &[NykVal::int(4), x, y, z]), []);
        assert_eq!(call_all("select", &[NykVal::int(2)]), []);
        assert_eq!(
            call_all("select", &[NykVal::string(b"#"), x, NykVal::NIL]),
            [NykVal::int(2)]
        );
        assert_eq!(
            call_all("select", &[NykVal::string(b"#")]),
            [NykVal::int(0)]
        );
    }

    #[test]
    fn the_return_area_grows_and_keeps_its_values() {
        let first = __nyk_ret_buf(2);
        // SAFETY: the area holds at least 2 values.
        unsafe {
            first.write(NykVal::int(1));
            first.add(1).write(NykVal::int(2));
        }
        // Asking for less never shrinks it, and asking for more keeps what
        // it holds, wherever it ends up.
        assert!(!__nyk_ret_buf(0).is_null());
        let grown = __nyk_ret_buf(1000);
        // SAFETY: the area holds at least 1000 values.
        unsafe {
            assert_eq!(*grown, NykVal::int(1));
            assert_eq!(*grown.add(1), NykVal::int(2));
            assert_eq!(*grown.add(999), NykVal::NIL);
        }
    }

    #[test]
    fn set_results_copies_the_values_into_the_area() {
        let vals = [NykVal::int(7), NykVal::NIL, NykVal::int(9)];
        assert_eq!(set_results(&vals), 3);
        // SAFETY: the area holds at least 3 values.
        let got = unsafe { std::slice::from_raw_parts(__nyk_ret_buf(0), 3) };
        assert_eq!(got, vals);
        assert_eq!(set_results(&[]), 0);
    }

    #[test]
    fn globals_round_trip_and_concat_builds_strings() {
        let name = c"answer";
        let mut out = NykVal::NIL;
        // SAFETY: valid out-pointers and NUL-terminated strings.
        unsafe {
            __nyk_global_set(name.as_ptr(), TAG_INT, 42);
            __nyk_global_get(&mut out, name.as_ptr());
        }
        assert_eq!(out, NykVal::int(42));

        let x = NykVal::string(b"x");
        // SAFETY: as above; `x` is a string this runtime allocated.
        let s = unsafe {
            __nyk_concat(&mut out, x.tag, x.raw, TAG_FLOAT, 1.5f64.to_bits() as i64);
            out.str_bytes()
        };
        assert_eq!(s, b"x1.5");
    }
}

#[cfg(test)]
mod closure_tests {
    use super::*;

    #[test]
    fn closures_share_their_cells() {
        let cell = __nyk_cell_new(TAG_INT, 1);
        let caps = [cell.cast::<c_void>()];
        let mut a = NykVal::NIL;
        let mut b = NykVal::NIL;
        let mut got = NykVal::NIL;
        // SAFETY: valid out-pointers, one cell at `caps`, and the closure
        // objects just made have one cell each.
        unsafe {
            __nyk_closure(&mut a, std::ptr::null_mut(), 1, caps.as_ptr());
            __nyk_closure(&mut b, std::ptr::null_mut(), 1, caps.as_ptr());
            let env_a = a.raw as usize as *const *mut NykVal;
            let env_b = b.raw as usize as *const *mut NykVal;
            __nyk_upval_set(env_a, 0, TAG_INT, 7);
            __nyk_upval_get(&mut got, env_b, 0);
            assert_eq!(__nyk_upval_cell(env_b, 0), cell);
        }
        assert_ne!(a, b);
        assert_eq!(got, NykVal::int(7));
    }
}

#[cfg(test)]
mod table_tests {
    use super::*;

    /// The offsets that `FIELD_HELPERS` in src/compiler/llvm/runtime.rs uses.
    #[test]
    fn the_generated_code_knows_the_layout() {
        use crate::fields::Entry;
        use std::mem::offset_of;
        assert_eq!(offset_of!(Table, hash), 0);
        assert_eq!(Fields::layout_offsets(), (0, 8));
        assert_eq!(offset_of!(Table, frozen), 32);
        assert_eq!((offset_of!(Entry, key), offset_of!(Entry, val)), (0, 16));
        assert_eq!((offset_of!(NykVal, tag), offset_of!(NykVal, raw)), (0, 8));
        assert_eq!(size_of::<Entry>(), 32);
    }

    fn new_table() -> NykVal {
        let mut t = NykVal::NIL;
        // SAFETY: a valid out-pointer.
        unsafe { __nyk_table_new(&mut t, 0, 0) };
        t
    }

    fn get(t: NykVal, k: NykVal) -> NykVal {
        let mut out = NykVal::NIL;
        // SAFETY: a valid out-pointer and a table of this runtime.
        unsafe { __nyk_table_get(&mut out, t.tag, t.raw, k.tag, k.raw) };
        out
    }

    fn set(t: NykVal, k: NykVal, v: NykVal) {
        // SAFETY: a table of this runtime.
        unsafe { __nyk_table_set(t.tag, t.raw, k.tag, k.raw, v.tag, v.raw) }
    }

    fn append(t: NykVal, v: NykVal) {
        // SAFETY: a table of this runtime.
        unsafe { __nyk_table_append(t.tag, t.raw, v.tag, v.raw) }
    }

    fn len(t: NykVal) -> i64 {
        let mut out = NykVal::NIL;
        // SAFETY: a valid out-pointer and a table of this runtime.
        unsafe { __nyk_len(&mut out, t.tag, t.raw) };
        out.raw
    }

    fn float(f: f64) -> NykVal {
        NykVal::new(TAG_FLOAT, f.to_bits() as i64)
    }

    #[test]
    fn tables_have_their_own_identity() {
        let (a, b) = (new_table(), new_table());
        assert_eq!(a.tag, TAG_TABLE);
        assert_ne!(a, b);
        assert_eq!(a, a);
    }

    #[test]
    fn array_and_hash_parts_round_trip() {
        let t = new_table();
        append(t, NykVal::int(10));
        append(t, NykVal::int(20));
        set(t, NykVal::string(b"name"), NykVal::int(7));
        set(t, NykVal::int(100), NykVal::int(8));
        assert_eq!(len(t), 2);
        assert_eq!(get(t, NykVal::int(2)), NykVal::int(20));
        assert_eq!(get(t, NykVal::string(b"name")), NykVal::int(7));
        assert_eq!(get(t, NykVal::int(100)), NykVal::int(8));
        assert_eq!(get(t, NykVal::int(3)), NykVal::NIL);
        assert_eq!(get(t, NykVal::string(b"missing")), NykVal::NIL);
        // Overwrite, then remove.
        set(t, NykVal::string(b"name"), NykVal::int(9));
        assert_eq!(get(t, NykVal::string(b"name")), NykVal::int(9));
        set(t, NykVal::string(b"name"), NykVal::NIL);
        assert_eq!(get(t, NykVal::string(b"name")), NykVal::NIL);
    }

    #[test]
    fn length_follows_the_array_part_like_the_vm() {
        let t = new_table();
        set(t, NykVal::int(1), NykVal::int(1));
        set(t, NykVal::int(3), NykVal::int(3));
        assert_eq!(len(t), 1);
        // Key 2 closes the gap: 3 moves from the hash into the array.
        set(t, NykVal::int(2), NykVal::int(2));
        assert_eq!(len(t), 3);
        set(t, NykVal::int(3), NykVal::NIL);
        assert_eq!(len(t), 2);
        // A hole in the middle keeps the length.
        set(t, NykVal::int(1), NykVal::NIL);
        assert_eq!(len(t), 2);
        set(t, NykVal::int(2), NykVal::NIL);
        assert_eq!(len(t), 0);
        // Constructors keep nils.
        let u = new_table();
        append(u, NykVal::int(1));
        append(u, NykVal::NIL);
        assert_eq!(len(u), 2);
    }

    #[test]
    fn floats_with_integer_values_are_integer_keys() {
        let t = new_table();
        set(t, float(1.0), NykVal::int(5));
        assert_eq!(get(t, NykVal::int(1)), NykVal::int(5));
        assert_eq!(len(t), 1);
        set(t, float(2.5), NykVal::int(6));
        assert_eq!(get(t, float(2.5)), NykVal::int(6));
        set(t, float(-0.0), NykVal::int(7));
        assert_eq!(get(t, NykVal::int(0)), NykVal::int(7));
        assert_eq!(get(t, float(f64::NAN)), NykVal::NIL);
        assert_eq!(get(t, NykVal::NIL), NykVal::NIL);

        // 2^63 is strictly above i64::MAX and must stay a distinct float key.
        let two63 = float(9_223_372_036_854_775_808.0);
        set(t, NykVal::int(i64::MAX), NykVal::int(11));
        set(t, two63, NykVal::int(22));
        assert_eq!(get(t, NykVal::int(i64::MAX)), NykVal::int(11));
        assert_eq!(get(t, two63), NykVal::int(22));
    }

    #[test]
    fn keys_and_values_can_be_tables_and_strings() {
        let (t, k, v) = (new_table(), new_table(), new_table());
        set(t, k, v);
        assert_eq!(get(t, k), v);
        assert_eq!(get(t, new_table()), NykVal::NIL);
        // Strings compare by content, not address.
        set(t, NykVal::string(b"a"), k);
        assert_eq!(get(t, NykVal::string(b"a")), k);
        set(t, NykVal::new(TAG_BOOL, 1), NykVal::int(1));
        assert_eq!(get(t, NykVal::new(TAG_BOOL, 1)), NykVal::int(1));
        assert_eq!(get(t, NykVal::new(TAG_BOOL, 0)), NykVal::NIL);
    }

    #[test]
    fn invalid_keys_are_rejected() {
        let mut t = Table::default();
        assert_eq!(
            t.set(NykVal::NIL, NykVal::int(1)),
            Err("table index is nil")
        );
        assert_eq!(
            t.set(float(f64::NAN), NykVal::int(1)),
            Err("table index is NaN")
        );
    }

    #[test]
    fn next_order_and_deletion_match_the_vm() {
        let mut t = Table {
            array: vec![NykVal::int(10), NykVal::int(20), NykVal::int(30)],
            ..Default::default()
        };
        t.set(NykVal::string(b"y"), NykVal::int(4)).unwrap();
        t.set(NykVal::string(b"x"), NykVal::int(3)).unwrap();
        t.set(NykVal::bool(true), NykVal::string(b"t")).unwrap();
        t.set(float(0.5), NykVal::string(b"h")).unwrap();
        t.set(NykVal::int(-1), NykVal::string(b"n")).unwrap();
        t.set(NykVal::int(100), NykVal::string(b"far")).unwrap();

        let mut drained = Vec::new();
        let mut key = NykVal::NIL;
        while let Some((k, v)) = t.next_entry(key).unwrap() {
            drained.push(format!(
                "{}={}",
                String::from_utf8_lossy(&to_text(k)),
                String::from_utf8_lossy(&to_text(v))
            ));
            t.set(k, NykVal::NIL).unwrap();
            key = k;
        }
        assert_eq!(
            drained.join(" "),
            "1=10 2=20 3=30 -1=n 0.5=h 100=far x=3 y=4 true=t"
        );
        assert_eq!(t.next_entry(NykVal::NIL).unwrap(), None);
        assert_eq!(t.next_entry(float(f64::NAN)), Err("invalid key to 'next'"));

        // Trimming the end of the array keeps moving into hash keys below it.
        let mut tail = Table {
            array: vec![NykVal::int(1), NykVal::int(2)],
            ..Default::default()
        };
        tail.set(float(0.5), NykVal::string(b"h")).unwrap();
        let mut k = NykVal::NIL;
        let mut seen = Vec::new();
        while let Some((nk, _)) = tail.next_entry(k).unwrap() {
            seen.push(String::from_utf8_lossy(&to_text(nk)).into_owned());
            tail.set(nk, NykVal::NIL).unwrap();
            k = nk;
        }
        assert_eq!(seen, ["1", "2", "0.5"]);

        // Integral float keys normalize to integer array slots in `next`.
        let arr = Table {
            array: vec![NykVal::int(10), NykVal::int(20)],
            ..Default::default()
        };
        assert_eq!(
            arr.next_entry(float(1.0)).unwrap(),
            Some((NykVal::int(2), NykVal::int(20)))
        );
    }

    #[test]
    fn cmp_int_float_keeps_64_bit_precision() {
        assert_eq!(
            cmp_int_float(9_007_199_254_740_993, 9_007_199_254_740_992.0),
            Ordering::Greater
        );
        assert_eq!(cmp_int_float(0, -0.5), Ordering::Greater);
        assert_eq!(cmp_int_float(-1, -0.5), Ordering::Less);
        assert_eq!(cmp_int_float(0, 0.5), Ordering::Less);
        assert_eq!(
            cmp_int_float(i64::MAX, 9_223_372_036_854_775_808.0),
            Ordering::Less
        );
        assert_eq!(
            cmp_int_float(i64::MIN, -9_223_372_036_854_775_808.0),
            Ordering::Equal
        );
    }
}

#[cfg(test)]
mod builtin_tests {
    use super::*;

    fn str_of(v: NykVal) -> &'static [u8] {
        assert_eq!(v.tag, TAG_STRING);
        // SAFETY: `v` is a string produced by this runtime.
        unsafe { v.str_bytes() }
    }

    fn call_all(name: &str, args: &[NykVal]) -> Vec<NykVal> {
        let cname = std::ffi::CString::new(name).unwrap();
        let mut callee = NykVal::NIL;
        // SAFETY: valid out-pointer, NUL-terminated name and `args`.
        unsafe {
            __nyk_global_get(&mut callee, cname.as_ptr());
            let n = __nyk_call_dyn(callee.tag, callee.raw, args.len() as u32, args.as_ptr());
            std::slice::from_raw_parts(__nyk_ret_buf(0), n as usize).to_vec()
        }
    }

    fn call(name: &str, args: &[NykVal]) -> NykVal {
        call_all(name, args).first().copied().unwrap_or(NykVal::NIL)
    }

    #[test]
    fn try_result_reads_the_built_in_enum() {
        let mut result = NykVal::NIL;
        // SAFETY: valid out-pointer and NUL-terminated name.
        unsafe { __nyk_global_get(&mut result, c"Result".as_ptr()) };
        assert_eq!(result.tag, TAG_TABLE);
        let ok = resultlib::ok(&[NykVal::int(7)]).unwrap()[0];
        assert_eq!(
            call_all("__try_result", &[ok]),
            [NykVal::bool(true), NykVal::int(7)]
        );
        let ok = resultlib::ok(&[]).unwrap()[0];
        assert_eq!(
            call_all("__try_result", &[ok]),
            [NykVal::bool(true), NykVal::NIL]
        );
        let err = resultlib::err(&[NykVal::int(7)]).unwrap()[0];
        assert_eq!(call("__try_result", &[err]), NykVal::bool(false));
        assert_eq!(
            resultlib::try_result(&[NykVal::int(1)]).unwrap_err(),
            "'?' expects a Result, got number"
        );
        assert!(stdlib::library(b"Result").is_none(), "not a module");
    }

    #[test]
    fn native_indices_and_visibility_match() {
        assert_eq!(NATIVES[NATIVE_NEXT].name, "next");
        assert!(NATIVES[NATIVE_NEXT].global);
        assert_eq!(NATIVES[NATIVE_IPAIRS_STEP].name, "ipairs iterator");
        assert!(!NATIVES[NATIVE_IPAIRS_STEP].global);

        let mut internal = NykVal::NIL;
        // SAFETY: valid out-pointer and NUL-terminated string.
        unsafe { __nyk_global_get(&mut internal, c"ipairs iterator".as_ptr()) };
        assert_eq!(internal, NykVal::NIL);
    }

    #[test]
    fn type_typeof_and_tostring() {
        let mut tbl = NykVal::NIL;
        // SAFETY: valid out-pointer.
        unsafe { __nyk_table_new(&mut tbl, 0, 0) };
        let print_val = NykVal::new(TAG_BUILTIN_PRINT, 0);
        let next_val = NykVal::native(NATIVE_NEXT);

        assert_eq!(str_of(call("type", &[])), b"nil");
        assert_eq!(str_of(call("type", &[NykVal::bool(true)])), b"boolean");
        assert_eq!(str_of(call("type", &[NykVal::int(1)])), b"number");
        assert_eq!(str_of(call("type", &[NykVal::float(1.5)])), b"number");
        assert_eq!(str_of(call("type", &[NykVal::string(b"a")])), b"string");
        assert_eq!(str_of(call("type", &[tbl])), b"table");
        assert_eq!(str_of(call("type", &[print_val])), b"function");
        assert_eq!(str_of(call("type", &[next_val])), b"function");

        assert_eq!(str_of(call("typeof", &[NykVal::int(1)])), b"bigint");
        assert_eq!(str_of(call("typeof", &[NykVal::float(1.5)])), b"float");
        assert_eq!(str_of(call("typeof", &[tbl])), b"table");

        assert_eq!(str_of(call("tostring", &[])), b"nil");
        assert_eq!(str_of(call("tostring", &[NykVal::bool(false)])), b"false");
        assert_eq!(str_of(call("tostring", &[NykVal::int(-42)])), b"-42");
        assert_eq!(str_of(call("tostring", &[NykVal::float(1.5)])), b"1.5");
        assert_eq!(str_of(call("tostring", &[tbl])), b"table");
        assert_eq!(
            str_of(call("tostring", &[print_val])),
            b"native function(print)"
        );
        assert_eq!(
            str_of(call("tostring", &[next_val])),
            b"native function(next)"
        );
    }

    #[test]
    fn tonumber_int_and_float() {
        assert_eq!(
            call("tonumber", &[NykVal::string(b" 42 ")]),
            NykVal::int(42)
        );
        assert_eq!(
            call("tonumber", &[NykVal::string(b"- 0xff")]),
            NykVal::int(-255)
        );
        assert_eq!(
            call("tonumber", &[NykVal::string(b"1_000")]),
            NykVal::int(1000)
        );
        assert_eq!(
            call("tonumber", &[NykVal::string(b"ff"), NykVal::int(16)]),
            NykVal::int(255)
        );
        assert_eq!(
            call("tonumber", &[NykVal::string(b"ff"), NykVal::float(16.9)]),
            NykVal::int(255)
        );
        assert_eq!(
            call("tonumber", &[NykVal::string(b"z"), NykVal::int(36)]),
            NykVal::int(35)
        );
        assert_eq!(call("tonumber", &[NykVal::string(b"abc")]), NykVal::NIL);
        assert_eq!(call("tonumber", &[NykVal::string(b"- 5")]), NykVal::NIL);
        assert_eq!(call("tonumber", &[NykVal::string(b"0x_10")]), NykVal::NIL);
        assert_eq!(call("tonumber", &[NykVal::bool(true)]), NykVal::NIL);
        assert_eq!(
            call("tonumber", &[NykVal::string(b"-9223372036854775808")]),
            NykVal::int(i64::MIN)
        );

        assert_eq!(call("int", &[NykVal::float(3.9)]), NykVal::int(3));
        assert_eq!(call("int", &[NykVal::float(-3.9)]), NykVal::int(-3));
        assert_eq!(call("int", &[NykVal::float(f64::NAN)]), NykVal::int(0));
        assert_eq!(call("int", &[NykVal::float(f64::INFINITY)]), NykVal::int(0));
        assert_eq!(call("int", &[NykVal::string(b"+1_000")]), NykVal::int(1000));
        assert_eq!(
            call("int", &[NykVal::string(b"-9223372036854775808")]),
            NykVal::int(i64::MIN)
        );
        assert_eq!(call("float", &[NykVal::int(5)]), NykVal::float(5.0));
        assert_eq!(
            call("float", &[NykVal::string(b"3.25")]),
            NykVal::float(3.25)
        );
    }

    #[test]
    fn raw_access_rawequal_and_assert() {
        let mut t = NykVal::NIL;
        // SAFETY: valid out-pointer.
        unsafe { __nyk_table_new(&mut t, 0, 0) };
        assert_eq!(call("rawset", &[t, NykVal::int(1), NykVal::int(10)]), t);
        assert_eq!(
            call("rawset", &[t, NykVal::string(b"k"), NykVal::int(20)]),
            t
        );
        assert_eq!(call("rawget", &[t, NykVal::int(1)]), NykVal::int(10));
        assert_eq!(call("rawget", &[t, NykVal::float(1.0)]), NykVal::int(10));
        assert_eq!(call("rawget", &[t, NykVal::string(b"k")]), NykVal::int(20));
        assert_eq!(call("rawlen", &[t]), NykVal::int(1));
        assert_eq!(call("rawlen", &[NykVal::string(b"hello")]), NykVal::int(5));

        assert_eq!(
            call("rawequal", &[NykVal::int(1), NykVal::float(1.0)]),
            NykVal::bool(false)
        );
        assert_eq!(
            call("rawequal", &[NykVal::float(0.0), NykVal::float(-0.0)]),
            NykVal::bool(true)
        );
        assert_eq!(
            call(
                "rawequal",
                &[NykVal::float(f64::NAN), NykVal::float(f64::NAN)]
            ),
            NykVal::bool(false)
        );
        assert_eq!(
            call("rawequal", &[NykVal::string(b"a"), NykVal::string(b"a")]),
            NykVal::bool(true)
        );
        assert_eq!(
            call_all("assert", &[NykVal::int(7), NykVal::int(8)]),
            [NykVal::int(7)]
        );
    }

    #[test]
    fn tfor_step_iterates_tables_pairs_and_ipairs() {
        let mut t = NykVal::NIL;
        // SAFETY: valid out-pointers and table created above.
        unsafe {
            __nyk_table_new(&mut t, 2, 1);
            __nyk_table_append(t.tag, t.raw, TAG_INT, 10);
            __nyk_table_append(t.tag, t.raw, TAG_INT, 20);
            let k = NykVal::string(b"a");
            __nyk_table_set(t.tag, t.raw, k.tag, k.raw, TAG_INT, 30);
        }

        // A single-variable loop via `pairs(t)` yields keys.
        let p = call_all("pairs", &[t]);
        assert_eq!(p.len(), 3);
        let (mut base, mut state, mut ctrl) = (p[0], p[1], p[2]);
        let mut vals = Vec::new();
        loop {
            // SAFETY: pointers are valid local variables.
            let n = unsafe { __nyk_tfor_step(&mut base, &mut state, &mut ctrl, 1) };
            if n == 0 {
                break;
            }
            // SAFETY: `n >= 1` results live in the return area.
            let v = unsafe { *__nyk_ret_buf(0) };
            vals.push(v);
            ctrl = v;
        }
        assert_eq!(vals.len(), 3);
        assert_eq!(vals[..2], [NykVal::int(1), NykVal::int(2)]);
        assert_eq!(to_text(vals[2]), b"a");

        // The table itself in the iterator slot yields values.
        let (mut base, mut state, mut ctrl) = (t, NykVal::NIL, NykVal::NIL);
        // SAFETY: pointers are valid local variables.
        let n = unsafe { __nyk_tfor_step(&mut base, &mut state, &mut ctrl, 1) };
        assert_eq!(n, 1);
        // SAFETY: `n >= 1` results live in the return area.
        assert_eq!(unsafe { *__nyk_ret_buf(0) }, NykVal::int(10));
    }

    #[test]
    fn tfor_step_ignores_user_table_and_negative_int_in_state() {
        let mut t1 = NykVal::NIL;
        let mut t2 = NykVal::NIL;
        // SAFETY: valid out-pointers and tables created above.
        unsafe {
            __nyk_table_new(&mut t1, 2, 1);
            __nyk_table_append(t1.tag, t1.raw, TAG_INT, 10);
            __nyk_table_append(t1.tag, t1.raw, TAG_INT, 20);
            let k = NykVal::string(b"a");
            __nyk_table_set(t1.tag, t1.raw, k.tag, k.raw, TAG_INT, 30);

            __nyk_table_new(&mut t2, 2, 0);
            __nyk_table_append(t2.tag, t2.raw, TAG_INT, 99);
            __nyk_table_append(t2.tag, t2.raw, TAG_INT, 100);
        }

        // User-supplied TAG_TABLE in `*state` must not be mistaken for a snapshot.
        let (mut base, mut state, mut ctrl) = (t1, t2, NykVal::NIL);
        let mut vals = Vec::new();
        loop {
            // SAFETY: pointers are valid local variables.
            let n = unsafe { __nyk_tfor_step(&mut base, &mut state, &mut ctrl, 1) };
            if n == 0 {
                break;
            }
            // SAFETY: `n >= 1` results live in the return area.
            let v = unsafe { *__nyk_ret_buf(0) };
            vals.push(v);
            ctrl = v;
        }
        assert_eq!(vals, [NykVal::int(10), NykVal::int(20), NykVal::int(30)]);
        // `t2` must remain completely untouched.
        assert_eq!(call("rawlen", &[t2]), NykVal::int(2));
        assert_eq!(call("rawget", &[t2, NykVal::int(1)]), NykVal::int(99));
        assert_eq!(call("rawget", &[t2, NykVal::int(2)]), NykVal::int(100));

        // Negative TAG_INT in `*state` must start from index 0 rather than wrapping.
        let (mut base, mut state, mut ctrl) = (t1, NykVal::int(-5), NykVal::NIL);
        let mut vals2 = Vec::new();
        loop {
            // SAFETY: pointers are valid local variables.
            let n = unsafe { __nyk_tfor_step(&mut base, &mut state, &mut ctrl, 1) };
            if n == 0 {
                break;
            }
            // SAFETY: `n >= 1` results live in the return area.
            let v = unsafe { *__nyk_ret_buf(0) };
            vals2.push(v);
            ctrl = v;
        }
        assert_eq!(vals2, [NykVal::int(10), NykVal::int(20), NykVal::int(30)]);
    }

    #[test]
    fn global_get_resolves_print_and_import_get_reads_global_fields() {
        let mut prt = NykVal::NIL;
        // SAFETY: valid out-pointer and NUL-terminated name.
        unsafe { __nyk_global_get(&mut prt, c"print".as_ptr()) };
        assert_eq!(prt, NykVal::new(TAG_BUILTIN_PRINT, 0));

        let mut g = NykVal::NIL;
        let mut out = NykVal::NIL;
        // SAFETY: valid pointers and NUL-terminated names.
        unsafe {
            __nyk_table_new(&mut g, 0, 1);
            let field = NykVal::string(b"answer");
            __nyk_table_set(g.tag, g.raw, field.tag, field.raw, TAG_INT, 42);
            __nyk_global_set(c"__test_import_global".as_ptr(), g.tag, g.raw);
            __nyk_import_get(
                &mut out,
                c"__test_import_global".as_ptr(),
                NykVal::static_str(c"answer").raw as usize as *const c_char,
            );
        }
        assert_eq!(out, NykVal::int(42));
    }
}
