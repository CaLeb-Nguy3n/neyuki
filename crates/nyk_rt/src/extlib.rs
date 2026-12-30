//! Native packages in native builds: the host side of the Neyuki extension
//! ABI (`include/neyuki_ext.h`, version 2), over this runtime's values.
//!
//! The compiler embeds each native package's library for the target in the
//! executable and registers it under the names the program requires it by
//! ([`__nyk_native_module`]). The first `require` of one writes the library
//! to `~/.neyuki/native-cache/` (the OS cannot load a library from inside
//! the executable), loads it, runs `neyuki_extension_init` and returns a
//! frozen table of its functions plus `close`, as `require` of a native
//! package does on the VM (`src/vm/libs/ffi/ext.rs` there).
//!
//! Values cross as in the VM: scalars and strings are copied, tables,
//! functions and buffers are handles, local to the extension call that got
//! them unless retained. A stale handle is an error, not undefined
//! behaviour. The main difference comes from the runtime: there is no
//! sandbox, so `check_permission` allows everything. `task_park`,
//! `set_waker`, `next_due` and `run_tasks` drive the scheduler of
//! `tasklib.rs` as they drive the VM's.
//! An error in a script function that an extension calls comes back to it
//! as an error result, as on the VM.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_void};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use crate::args::{set_field, table_of, text};
use crate::bufferlib::new_buffer;
use crate::tasklib;
use crate::{
    NykVal, TAG_BIGINT, TAG_BOOL, TAG_BUFFER, TAG_BUILTIN_PRINT, TAG_FLOAT, TAG_FN, TAG_INT,
    TAG_NATIVE, TAG_NIL, TAG_STRING, TAG_TABLE, Table, fail, set_results,
};

const ABI_VERSION: u32 = 2;

const EXT_NIL: u8 = 0;
const EXT_BOOL: u8 = 1;
const EXT_INT: u8 = 2;
const EXT_FLOAT: u8 = 3;
const EXT_STRING: u8 = 4;
const EXT_ERROR: u8 = 5;
const EXT_HANDLE: u8 = 6;
const EXT_MULTI: u8 = 7;
const EXT_YIELD: u8 = 8;

const KIND_INVALID: u32 = 0;
const KIND_TABLE: u32 = 1;
const KIND_FUNCTION: u32 = 2;
const KIND_BUFFER: u32 = 3;
const KIND_BIGINT: u32 = 4;

/// Set in the id of a persistent handle.
const PERSISTENT_BIT: i64 = 1 << 62;

/// `NeyukiExtValue`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct ExtValue {
    tag: u8,
    i: i64,
    f: f64,
    ptr: *const u8,
    len: usize,
}

impl ExtValue {
    const fn with(tag: u8, i: i64, f: f64, ptr: *const u8, len: usize) -> Self {
        ExtValue {
            tag,
            i,
            f,
            ptr,
            len,
        }
    }

    const NIL: ExtValue = ExtValue::with(EXT_NIL, 0, 0.0, std::ptr::null(), 0);

    const fn handle(id: i64) -> Self {
        ExtValue::with(EXT_HANDLE, id, 0.0, std::ptr::null(), 0)
    }
}

type ExtFn = unsafe extern "C" fn(usize, *const ExtValue, *mut c_void) -> ExtValue;
type RegisterFn = unsafe extern "C" fn(*mut c_void, *const u8, usize, ExtFn, *mut c_void) -> bool;
type PumpFn = unsafe extern "C" fn(f64, *mut c_void) -> ExtValue;
type WakeFn = unsafe extern "C" fn(*mut c_void);
type InitFn = unsafe extern "C" fn(*const Api, *mut c_void) -> i32;

/// `NeyukiExtApi`, field for field.
#[repr(C)]
struct Api {
    abi_version: u32,
    struct_size: u32,
    register_fn: RegisterFn,
    handle_kind: unsafe extern "C" fn(ExtValue) -> u32,
    new_table: unsafe extern "C" fn(usize, usize) -> ExtValue,
    table_get: unsafe extern "C" fn(ExtValue, ExtValue) -> ExtValue,
    table_set: unsafe extern "C" fn(ExtValue, ExtValue, ExtValue) -> ExtValue,
    table_len: unsafe extern "C" fn(ExtValue) -> usize,
    table_next: unsafe extern "C" fn(ExtValue, ExtValue, *mut ExtValue, *mut ExtValue) -> bool,
    call: unsafe extern "C" fn(ExtValue, usize, *const ExtValue) -> ExtValue,
    new_buffer: unsafe extern "C" fn(*const u8, usize) -> ExtValue,
    buffer_data: unsafe extern "C" fn(ExtValue, *mut *mut u8, *mut usize) -> bool,
    to_string: unsafe extern "C" fn(ExtValue) -> ExtValue,
    retain: unsafe extern "C" fn(ExtValue) -> ExtValue,
    release: unsafe extern "C" fn(ExtValue),
    check_permission: unsafe extern "C" fn(u32, *const u8, usize) -> ExtValue,
    // ---- ABI 2 ----
    provide_service: unsafe extern "C" fn(*mut c_void, *const u8, usize, *const c_void) -> bool,
    lookup_service: unsafe extern "C" fn(*const u8, usize) -> *const c_void,
    task_park: unsafe extern "C" fn(f64, PumpFn, *mut c_void) -> ExtValue,
    set_waker: unsafe extern "C" fn(WakeFn, *mut c_void) -> bool,
    has_waker: unsafe extern "C" fn() -> bool,
    next_due: unsafe extern "C" fn(*mut f64) -> bool,
    run_tasks: unsafe extern "C" fn(f64),
}

static API: Api = Api {
    abi_version: ABI_VERSION,
    struct_size: std::mem::size_of::<Api>() as u32,
    register_fn: api_register,
    handle_kind: api_handle_kind,
    new_table: api_new_table,
    table_get: api_table_get,
    table_set: api_table_set,
    table_len: api_table_len,
    table_next: api_table_next,
    call: api_call,
    new_buffer: api_new_buffer,
    buffer_data: api_buffer_data,
    to_string: api_to_string,
    retain: api_retain,
    release: api_release,
    check_permission: api_check_permission,
    provide_service: api_provide_service,
    lookup_service: api_lookup_service,
    task_park: api_task_park,
    set_waker: api_set_waker,
    has_waker: api_has_waker,
    next_due: api_next_due,
    run_tasks: api_run_tasks,
};

// ---- registered libraries ------------------------------------------------------

/// A library embedded in the executable.
struct NativeLib {
    package: String,
    file_name: String,
    data: &'static [u8],
    /// Its slot in `Registry::closed` and owner id in `Registry::services`.
    lib_id: usize,
    /// Its module table, once loaded.
    module: Option<NykVal>,
}

/// A function an extension registered.
#[derive(Clone, Copy)]
struct BoundFn {
    func: ExtFn,
    user_data: *mut c_void,
    lib: usize,
}

#[derive(Default)]
struct Registry {
    libs: Vec<NativeLib>,
    by_name: HashMap<Vec<u8>, usize>,
    fns: Vec<BoundFn>,
    closed: Vec<bool>,
    /// Service name -> `(owning lib_id, vtable ptr)`.
    services: HashMap<Vec<u8>, (usize, usize)>,
}

thread_local! {
    static REGISTRY: RefCell<Registry> = RefCell::new(Registry::default());
}

/// Registers the library of `package` embedded at `data` (`len` bytes) as
/// `file`, to be loaded by `require(name)`. The compiler calls it before the
/// entry script runs, once per name the program requires the library by.
///
/// # Safety
///
/// `name`, `package` and `file` must be NUL-terminated strings, and `data`
/// must point to `len` bytes that live for the rest of the program.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn __nyk_native_module(
    name: *const c_char,
    package: *const c_char,
    file: *const c_char,
    data: *const u8,
    len: u64,
) {
    // SAFETY: guaranteed by the caller.
    let (name, package, file, data) = unsafe {
        (
            CStr::from_ptr(name).to_bytes().to_vec(),
            CStr::from_ptr(package).to_string_lossy().into_owned(),
            CStr::from_ptr(file).to_string_lossy().into_owned(),
            std::slice::from_raw_parts(data, len as usize),
        )
    };
    REGISTRY.with_borrow_mut(|r| {
        let index = match r
            .libs
            .iter()
            .position(|lib| lib.data.as_ptr() == data.as_ptr())
        {
            Some(index) => index,
            None => {
                let lib_id = r.closed.len();
                r.closed.push(false);
                r.libs.push(NativeLib {
                    package,
                    file_name: file,
                    data,
                    lib_id,
                    module: None,
                });
                r.libs.len() - 1
            }
        };
        r.by_name.insert(name, index);
    });
}

/// `require(name)` of a native package: its module table, loading the
/// library the first time. `None` when `name` is no native package of the
/// program.
pub(crate) fn require(name: &[u8]) -> Option<NykVal> {
    let index = REGISTRY.with_borrow(|r| r.by_name.get(name).copied())?;
    if let Some(module) = REGISTRY.with_borrow(|r| r.libs[index].module) {
        return Some(module);
    }
    let (package, file_name, data, lib_id) = REGISTRY.with_borrow(|r| {
        let lib = &r.libs[index];
        (
            lib.package.clone(),
            lib.file_name.clone(),
            lib.data,
            lib.lib_id,
        )
    });
    let module = load(lib_id, &file_name, data).unwrap_or_else(|err| {
        fail(&format!(
            "cannot load {}'s native library: {}",
            package, err
        ))
    });
    REGISTRY.with_borrow_mut(|r| r.libs[index].module = Some(module));
    Some(module)
}

// ---- loading ------------------------------------------------------------------------

/// A 64-bit FNV-1a hash, to name the cache directory of a library.
fn fnv1a(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// `~/.neyuki` (or `$NEYUKI_HOME`), as the VM finds it.
fn neyuki_home() -> Option<PathBuf> {
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
    if let Some(home) = var("NEYUKI_HOME") {
        return Some(home.into());
    }
    let home = if cfg!(windows) {
        var("USERPROFILE").or_else(|| var("HOME"))
    } else {
        var("HOME")
    };
    home.map(|home| PathBuf::from(home).join(".neyuki"))
}

/// Writes `data` out as `file_name` in a directory named after its
/// contents, unless an identical copy is already there, and returns the
/// path. Written under a temporary name and renamed, so a concurrent start
/// never loads a half-written library.
fn extract(file_name: &str, data: &[u8]) -> Result<PathBuf, String> {
    let base = neyuki_home().unwrap_or_else(std::env::temp_dir);
    let dir = base
        .join("native-cache")
        .join(format!("rt-{:016x}-{:x}", fnv1a(data), data.len()));
    let path = dir.join(file_name);
    if std::fs::read(&path).is_ok_and(|existing| existing == data) {
        return Ok(path);
    }
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {}", dir.display(), e))?;
    let staging = dir.join(format!(".{}.{}.tmp", file_name, std::process::id()));
    std::fs::write(&staging, data)
        .map_err(|e| format!("cannot write {}: {}", staging.display(), e))?;
    std::fs::rename(&staging, &path).map_err(|e| {
        let _ = std::fs::remove_file(&staging);
        format!("cannot write {}: {}", path.display(), e)
    })?;
    Ok(path)
}

/// Opens the shared library at `path` and finds `neyuki_extension_init`.
/// The library stays loaded until the process exits: an extension may
/// leave thread-exit destructors behind, as the VM notes.
#[cfg(unix)]
fn open_init(path: &Path) -> Result<InitFn, String> {
    use std::os::unix::ffi::OsStrExt;
    unsafe extern "C" {
        fn dlopen(filename: *const c_char, flag: i32) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        fn dlerror() -> *mut c_char;
    }
    const RTLD_NOW: i32 = 2;
    let last_error = || {
        // SAFETY: dlerror returns null or a NUL-terminated message.
        let msg = unsafe { dlerror() };
        if msg.is_null() {
            "unknown error".to_string()
        } else {
            // SAFETY: as above.
            unsafe { CStr::from_ptr(msg) }
                .to_string_lossy()
                .into_owned()
        }
    };
    let mut c_path = path.as_os_str().as_bytes().to_vec();
    c_path.push(0);
    // SAFETY: a NUL-terminated path. Loading runs the library's
    // initializers, which is what requiring a native package asks for.
    let handle = unsafe { dlopen(c_path.as_ptr().cast(), RTLD_NOW) };
    if handle.is_null() {
        return Err(format!(
            "failed to load library '{}': {}",
            path.display(),
            last_error()
        ));
    }
    // SAFETY: a live handle and a NUL-terminated symbol name.
    let sym = unsafe { dlsym(handle, c"neyuki_extension_init".as_ptr()) };
    if sym.is_null() {
        return Err(format!(
            "missing 'neyuki_extension_init' in '{}': {}",
            path.display(),
            last_error()
        ));
    }
    // SAFETY: the extension ABI declares the symbol with this type.
    Ok(unsafe { std::mem::transmute::<*mut c_void, InitFn>(sym) })
}

#[cfg(windows)]
fn open_init(path: &Path) -> Result<InitFn, String> {
    use std::os::windows::ffi::OsStrExt;
    unsafe extern "system" {
        fn LoadLibraryW(name: *const u16) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *mut c_void;
    }
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: a NUL-terminated wide path.
    let handle = unsafe { LoadLibraryW(wide.as_ptr()) };
    if handle.is_null() {
        return Err(format!(
            "failed to load library '{}': {}",
            path.display(),
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: a live module and a NUL-terminated symbol name.
    let sym = unsafe { GetProcAddress(handle, c"neyuki_extension_init".as_ptr()) };
    if sym.is_null() {
        return Err(format!(
            "missing 'neyuki_extension_init' in '{}': {}",
            path.display(),
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: the extension ABI declares the symbol with this type.
    Ok(unsafe { std::mem::transmute::<*mut c_void, InitFn>(sym) })
}

/// What `neyuki_extension_init` registered.
struct RegisterContext {
    exports: Vec<(String, ExtFn, *mut c_void)>,
    services: Vec<(Vec<u8>, *const c_void)>,
}

/// Loads library `index` and builds its module table.
fn load(index: usize, file_name: &str, data: &[u8]) -> Result<NykVal, String> {
    let path = extract(file_name, data)?;
    let init = open_init(&path)?;
    run_init(index, init)
}

/// Runs an extension's init function and registers its services and exports.
/// When `existing_lib_id` is `None`, allocates a fresh slot in `closed`.
fn init_exports(
    existing_lib_id: Option<usize>,
    init: InitFn,
) -> Result<(usize, Vec<(String, usize)>), String> {
    let mut ctx = RegisterContext {
        exports: Vec::new(),
        services: Vec::new(),
    };
    let status = {
        let _frame = Frame::push();
        // SAFETY: `init` is the extension's entry point; `ctx` outlives it.
        unsafe { init(&API, (&mut ctx as *mut RegisterContext).cast()) }
    };
    if status != 0 {
        return Err(format!(
            "native extension initialization failed with status {}",
            status
        ));
    }
    let mut exports = Vec::with_capacity(ctx.exports.len());
    let lib_id = REGISTRY.with_borrow_mut(|r| {
        let lib_id = existing_lib_id.unwrap_or_else(|| {
            let id = r.closed.len();
            r.closed.push(false);
            id
        });
        for (name, ptr) in ctx.services {
            r.services.insert(name, (lib_id, ptr as usize));
        }
        for (name, func, user_data) in ctx.exports {
            r.fns.push(BoundFn {
                func,
                user_data,
                lib: lib_id,
            });
            exports.push((name, r.fns.len() - 1));
        }
        lib_id
    });
    Ok((lib_id, exports))
}

/// Loads a native extension from `path` for `ffi.loadExtension`, returning its
/// `extlib` library id and `(export_name, fn_id)` pairs.
pub(crate) fn load_from_path(path: &Path) -> Result<(usize, Vec<(String, usize)>), String> {
    let init = open_init(path)?;
    init_exports(None, init)
}

/// Marks extension `lib_id` closed and forgets its services, returning whether
/// it was still open. Its code stays mapped until process exit.
pub(crate) fn close_lib(lib_id: usize) -> bool {
    REGISTRY.with_borrow_mut(|r| {
        let Some(slot) = r.closed.get_mut(lib_id) else {
            return false;
        };
        let was_open = !std::mem::replace(slot, true);
        if was_open {
            r.services.retain(|_, (owner, _)| *owner != lib_id);
        }
        was_open
    })
}

/// Runs an extension's init function and builds the table of what it
/// registered: one function per export and `close`, frozen.
fn run_init(lib_id: usize, init: InitFn) -> Result<NykVal, String> {
    let (lib_id, exports) = init_exports(Some(lib_id), init)?;
    let mut table = Table::default();
    for (name, id) in exports {
        // A string key is never nil or NaN.
        let _ = table.set(
            NykVal::string(name.as_bytes()),
            function(ext_trampoline, id),
        );
    }
    set_field(&mut table, c"close", function(close_trampoline, lib_id));
    table.frozen = true;
    Ok(table_of(table))
}

/// A function value whose code is `code` and whose one captured cell holds
/// `id`, as the generated code lays closures out (word 0 the code, then the
/// cells). It is never freed: there is one per function of a library.
fn function(
    code: unsafe extern "C-unwind" fn(*const *mut NykVal, *const NykVal, u32) -> u32,
    id: usize,
) -> NykVal {
    let cell: *mut NykVal = Box::leak(Box::new(NykVal::int(id as i64)));
    let object: &'static [*mut c_void; 2] =
        Box::leak(Box::new([code as *mut c_void, cell.cast::<c_void>()]));
    NykVal::new(TAG_FN, object.as_ptr() as usize as i64)
}

/// The id in the cell of a closure made by [`function`].
///
/// # Safety
///
/// `env` must be such a closure object.
unsafe fn closure_id(env: *const *mut NykVal) -> usize {
    // SAFETY: guaranteed by the caller: word 1 is the cell.
    unsafe { (**env.add(1)).raw as usize }
}

/// The arguments of a generated-function call.
///
/// # Safety
///
/// `args` must point to `argc` values, or `argc` must be 0.
unsafe fn call_args<'a>(args: *const NykVal, argc: u32) -> &'a [NykVal] {
    if argc == 0 || args.is_null() {
        &[]
    } else {
        // SAFETY: guaranteed by the caller.
        unsafe { std::slice::from_raw_parts(args, argc as usize) }
    }
}

/// The code of every extension function: calls it with the arguments
/// converted and leaves its results in the return area.
unsafe extern "C-unwind" fn ext_trampoline(
    env: *const *mut NykVal,
    args: *const NykVal,
    argc: u32,
) -> u32 {
    crate::gc::safepoint();
    // SAFETY: made by `function`, called like a generated function.
    let (id, args) = unsafe { (closure_id(env), call_args(args, argc)) };
    let results = call_ext(id, args).unwrap_or_else(|msg| fail(&msg));
    set_results(&results)
}

/// `lib.close(self)`: later calls into the library fail and its services are
/// forgotten. Its code stays loaded, as on the VM. Returns whether it was open.
unsafe extern "C-unwind" fn close_trampoline(
    env: *const *mut NykVal,
    _args: *const NykVal,
    _argc: u32,
) -> u32 {
    // SAFETY: made by `function`.
    let lib_id = unsafe { closure_id(env) };
    set_results(&[NykVal::bool(close_lib(lib_id))])
}

/// Calls extension function `id` with `args`.
pub(crate) fn call_ext(id: usize, args: &[NykVal]) -> Result<Vec<NykVal>, String> {
    let bound = REGISTRY.with_borrow(|r| {
        let bound = *r.fns.get(id).ok_or("invalid extension function")?;
        if r.closed[bound.lib] {
            return Err("native extension is closed");
        }
        Ok(bound)
    })?;
    let frame = Frame::push();
    let ext_args: Vec<ExtValue> =
        STATE.with_borrow_mut(|s| args.iter().map(|&v| s.export(v)).collect());
    // SAFETY: the extension registered `func` with `user_data`; the
    // arguments and everything they point to live until `frame` drops.
    let ret = unsafe { (bound.func)(ext_args.len(), ext_args.as_ptr(), bound.user_data) };
    let parked = STATE.with_borrow_mut(|s| {
        let serial = s.serial();
        s.parked.take_if(|p| p.0 == serial)
    });
    if ret.tag == EXT_YIELD {
        let Some((_, wait, pump, data)) = parked else {
            return Err("extension returned YIELD without parking the task".to_string());
        };
        // The frame goes first: the task is suspended past this return.
        drop(frame);
        let thread =
            tasklib::current_task().ok_or_else(|| "extension parked outside a task".to_string())?;
        let deadline = tasklib::deadline_after(Instant::now(), wait);
        return tasklib::park_poller(thread, deadline, ext_pump(pump, data));
    }
    // Converted before the frame (which owns what the values point to) goes.
    let result = STATE.with_borrow(|s| match ret.tag {
        EXT_MULTI => {
            if ret.len > 0 && ret.ptr.is_null() {
                return Err("MULTI return with a null pointer".to_string());
            }
            if ret.len > 4096 {
                return Err("too many return values (at most 4096)".to_string());
            }
            let items: &[ExtValue] = if ret.len == 0 {
                &[]
            } else {
                // SAFETY: the extension returned `len` values at `ptr`.
                unsafe { std::slice::from_raw_parts(ret.ptr.cast(), ret.len) }
            };
            items.iter().map(|v| s.import(v)).collect()
        }
        _ => s.import(&ret).map(|v| vec![v]),
    });
    drop(frame);
    result
}

// ---- call frames and handles --------------------------------------------------

#[derive(Default)]
struct State {
    /// The serial of each active extension call, innermost last.
    frames: Vec<(u32, usize, usize, usize)>,
    /// Local handles of every active frame: `(serial of its frame, value)`.
    handles: Vec<(u32, NykVal)>,
    /// Strings whose bytes were handed out during a frame.
    strings: Vec<NykVal>,
    /// Host-owned strings and `MULTI` arrays handed out during a frame.
    scratch: Vec<Scratch>,
    persistent: HashMap<i64, NykVal>,
    next_persistent: i64,
    next_serial: u32,
    /// Set by `api->task_park` for the frame with this serial; taken by
    /// `call_ext` when the function returns `YIELD`.
    parked: Option<(u32, Duration, PumpFn, *mut c_void)>,
}

#[allow(dead_code)] // the boxes are only held to keep their memory alive
enum Scratch {
    Bytes(Box<[u8]>),
    Values(Box<[ExtValue]>),
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

/// Marks what extensions hold, for the collector: the values of the calls
/// that are running, retained handles and the module tables.
pub(crate) fn mark_roots(marker: &mut crate::gc::Marker) {
    STATE.with_borrow(|s| {
        marker.mark_all(s.handles.iter().map(|(_, value)| value));
        marker.mark_all(&s.strings);
        marker.mark_all(s.persistent.values());
    });
    REGISTRY.with_borrow(|r| marker.mark_all(r.libs.iter().flat_map(|lib| &lib.module)));
}

/// An active extension call; pops its handles and scratch memory when
/// dropped.
struct Frame;

impl Frame {
    fn push() -> Self {
        STATE.with_borrow_mut(|s| {
            s.next_serial = s.next_serial.wrapping_add(1) & 0x3fff_ffff;
            if s.next_serial == 0 {
                s.next_serial = 1;
            }
            let frame = (
                s.next_serial,
                s.handles.len(),
                s.strings.len(),
                s.scratch.len(),
            );
            s.frames.push(frame);
        });
        Frame
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        let scratch = STATE.with_borrow_mut(|s| {
            let (_, handles, strings, scratch) = s.frames.pop().unwrap_or_default();
            s.handles.truncate(handles);
            s.strings.truncate(strings);
            s.scratch.split_off(scratch)
        });
        drop(scratch);
    }
}

impl State {
    fn serial(&self) -> u32 {
        self.frames.last().map_or(0, |f| f.0)
    }

    fn new_handle(&mut self, value: NykVal) -> ExtValue {
        let serial = self.serial();
        let index = self.handles.len() as i64;
        self.handles.push((serial, value));
        ExtValue::handle((i64::from(serial) << 32) | (index + 1))
    }

    fn lookup(&self, id: i64) -> Result<NykVal, String> {
        if id & PERSISTENT_BIT != 0 {
            return self.persistent.get(&id).copied().ok_or_else(|| {
                "invalid extension handle: persistent handle was released".to_string()
            });
        }
        let serial = (id >> 32) as u32;
        let index = (id & 0xffff_ffff) - 1;
        match usize::try_from(index)
            .ok()
            .and_then(|i| self.handles.get(i))
        {
            Some(&(s, v)) if s == serial => Ok(v),
            _ => Err(
                "invalid extension handle: local handles are only valid during the call \
                      that made them (use api->retain to keep one)"
                    .to_string(),
            ),
        }
    }

    fn scratch_bytes(&mut self, bytes: Vec<u8>) -> (*const u8, usize) {
        let boxed = bytes.into_boxed_slice();
        let out = (boxed.as_ptr(), boxed.len());
        self.scratch.push(Scratch::Bytes(boxed));
        out
    }

    fn error(&mut self, msg: String) -> ExtValue {
        let (ptr, len) = self.scratch_bytes(msg.into_bytes());
        ExtValue::with(EXT_ERROR, 0, 0.0, ptr, len)
    }

    /// A value for the extension. A string's bytes are handed out as they
    /// are, and the string is kept until the frame ends.
    fn export(&mut self, value: NykVal) -> ExtValue {
        match value.tag {
            TAG_NIL => ExtValue::NIL,
            TAG_BOOL => ExtValue::with(
                EXT_BOOL,
                i64::from(value.raw != 0),
                0.0,
                std::ptr::null(),
                0,
            ),
            TAG_INT => ExtValue::with(EXT_INT, value.raw, 0.0, std::ptr::null(), 0),
            TAG_FLOAT => ExtValue::with(
                EXT_FLOAT,
                0,
                f64::from_bits(value.raw as u64),
                std::ptr::null(),
                0,
            ),
            TAG_STRING => {
                // SAFETY: a string value of this runtime.
                let bytes = unsafe { value.str_bytes() };
                self.strings.push(value);
                ExtValue::with(EXT_STRING, 0, 0.0, bytes.as_ptr(), bytes.len())
            }
            _ => self.new_handle(value),
        }
    }

    /// A value from the extension. `MULTI` is only a function's top-level
    /// return value.
    fn import(&self, ext: &ExtValue) -> Result<NykVal, String> {
        match ext.tag {
            EXT_NIL => Ok(NykVal::NIL),
            EXT_BOOL => Ok(NykVal::bool(ext.i != 0)),
            EXT_INT => Ok(NykVal::int(ext.i)),
            EXT_FLOAT => Ok(NykVal::float(ext.f)),
            // SAFETY: the extension's string is `len` bytes at `ptr`.
            EXT_STRING => Ok(text(unsafe { raw_bytes(ext.ptr, ext.len) })),
            EXT_HANDLE => self.lookup(ext.i),
            EXT_ERROR => Err(error_message(ext)),
            EXT_MULTI => Err("a MULTI value is only allowed as a return value".to_string()),
            EXT_YIELD => {
                Err("YIELD is only allowed as the return value after task_park".to_string())
            }
            other => Err(format!("invalid extension value tag {}", other)),
        }
    }

    fn import_table(&self, ext: &ExtValue) -> Result<&'static mut Table, String> {
        let v = self.import(ext)?;
        if v.tag != TAG_TABLE {
            return Err(format!("expected a table handle, got {}", v.type_name()));
        }
        // SAFETY: a table value of this runtime; the reference is used
        // before control returns to the program.
        Ok(unsafe { &mut *(v.raw as usize as *mut Table) })
    }
}

/// `len` bytes at `ptr`, empty for a null pointer.
///
/// # Safety
///
/// `ptr` must be null or point to `len` readable bytes.
unsafe fn raw_bytes<'a>(ptr: *const u8, len: usize) -> &'a [u8] {
    if ptr.is_null() || len == 0 {
        &[]
    } else {
        // SAFETY: guaranteed by the caller.
        unsafe { std::slice::from_raw_parts(ptr, len) }
    }
}

fn error_message(ext: &ExtValue) -> String {
    if ext.ptr.is_null() {
        "extension error".to_string()
    } else {
        // SAFETY: an error message is `len` bytes at `ptr`.
        String::from_utf8_lossy(unsafe { raw_bytes(ext.ptr, ext.len) }).into_owned()
    }
}

/// Runs `f` on the state of the current extension call, or fails outside
/// one.
fn in_frame<R>(f: impl FnOnce(&mut State) -> Result<R, String>) -> Result<R, String> {
    STATE.with_borrow_mut(|s| {
        if s.frames.is_empty() {
            return Err("Neyuki host API called outside an extension call".to_string());
        }
        f(s)
    })
}

/// Runs a host API body, turning an error into an `ERROR` value.
fn api_value(f: impl FnOnce(&mut State) -> Result<ExtValue, String>) -> ExtValue {
    STATE.with_borrow_mut(|s| {
        if s.frames.is_empty() {
            let msg: &'static [u8] = b"Neyuki host API called outside an extension call";
            return ExtValue::with(EXT_ERROR, 0, 0.0, msg.as_ptr(), msg.len());
        }
        match f(s) {
            Ok(v) => v,
            Err(msg) => s.error(msg),
        }
    })
}

// ---- the host API -------------------------------------------------------------------

unsafe extern "C" fn api_register(
    ctx: *mut c_void,
    name_ptr: *const u8,
    name_len: usize,
    func: ExtFn,
    user_data: *mut c_void,
) -> bool {
    if ctx.is_null() || name_ptr.is_null() {
        return false;
    }
    // SAFETY: the name is `name_len` bytes at `name_ptr`.
    let Ok(name) = std::str::from_utf8(unsafe { raw_bytes(name_ptr, name_len) }) else {
        return false;
    };
    if name.is_empty() || name == "close" {
        return false;
    }
    // SAFETY: `ctx` is the `RegisterContext` handed to init.
    let ctx = unsafe { &mut *(ctx as *mut RegisterContext) };
    if ctx.exports.iter().any(|(n, _, _)| n == name) {
        return false;
    }
    ctx.exports.push((name.to_string(), func, user_data));
    true
}

unsafe extern "C" fn api_handle_kind(value: ExtValue) -> u32 {
    if value.tag != EXT_HANDLE {
        return KIND_INVALID;
    }
    in_frame(|s| s.lookup(value.i)).map_or(KIND_INVALID, |v| match v.tag {
        TAG_TABLE => KIND_TABLE,
        TAG_FN | TAG_NATIVE | TAG_BUILTIN_PRINT => KIND_FUNCTION,
        TAG_BUFFER => KIND_BUFFER,
        TAG_BIGINT => KIND_BIGINT,
        _ => KIND_INVALID,
    })
}

unsafe extern "C" fn api_new_table(array_hint: usize, field_hint: usize) -> ExtValue {
    api_value(|s| {
        let table = Table {
            array: Vec::with_capacity(array_hint.min(1 << 16)),
            hash: crate::fields::Fields::with_capacity(field_hint.min(1 << 16)),
            ..Table::default()
        };
        Ok(s.new_handle(table_of(table)))
    })
}

unsafe extern "C" fn api_table_get(table: ExtValue, key: ExtValue) -> ExtValue {
    api_value(|s| {
        let t = s.import_table(&table)?;
        let key = s.import(&key)?;
        let value = t.get(key);
        Ok(s.export(value))
    })
}

unsafe extern "C" fn api_table_set(table: ExtValue, key: ExtValue, value: ExtValue) -> ExtValue {
    api_value(|s| {
        let t = s.import_table(&table)?;
        let key = s.import(&key)?;
        let value = s.import(&value)?;
        if key.tag == TAG_NIL {
            return Err("table key is nil".to_string());
        }
        if t.frozen {
            return Err("attempt to modify a frozen table".to_string());
        }
        t.set(key, value)?;
        Ok(ExtValue::NIL)
    })
}

unsafe extern "C" fn api_table_len(table: ExtValue) -> usize {
    in_frame(|s| s.import_table(&table).map(|t| t.array.len())).unwrap_or(0)
}

unsafe extern "C" fn api_table_next(
    table: ExtValue,
    key: ExtValue,
    out_key: *mut ExtValue,
    out_value: *mut ExtValue,
) -> bool {
    let result = in_frame(|s| {
        let t = s.import_table(&table)?;
        let key = s.import(&key)?;
        let next = t.next_entry(key)?;
        Ok(next.map(|(k, v)| (s.export(k), s.export(v))))
    });
    match result {
        Ok(Some((k, v))) => {
            // SAFETY: the out-pointers are null or writable, as the ABI says.
            unsafe {
                if !out_key.is_null() {
                    out_key.write(k);
                }
                if !out_value.is_null() {
                    out_value.write(v);
                }
            }
            true
        }
        _ => false,
    }
}

unsafe extern "C" fn api_call(func: ExtValue, argc: usize, argv: *const ExtValue) -> ExtValue {
    // Everything is converted first and the state released: the callee may
    // run any script, extension calls included.
    let prepared = in_frame(|s| {
        let f = s.import(&func)?;
        if !matches!(f.tag, TAG_FN | TAG_NATIVE | TAG_BUILTIN_PRINT | TAG_TABLE) {
            return Err(format!("attempt to call a {} value", f.type_name()));
        }
        let ext_args: &[ExtValue] = if argc == 0 || argv.is_null() {
            &[]
        } else {
            // SAFETY: the extension passes `argc` values at `argv`.
            unsafe { std::slice::from_raw_parts(argv, argc) }
        };
        let args = ext_args
            .iter()
            .map(|a| s.import(a))
            .collect::<Result<Vec<_>, _>>()?;
        Ok((f, args))
    });
    let (f, args) = match prepared {
        Ok(p) => p,
        Err(msg) => return api_value(|_| Err(msg)),
    };
    // An error in the callee comes back as an error result, which the
    // extension usually returns to raise it again in the script; it must not
    // unwind through the extension's own frames.
    let mut results = match crate::as_callback(|| crate::protect(|| crate::call_direct(f, &args))) {
        Ok(results) => results,
        Err(msg) => return api_value(move |_| Err(String::from_utf8_lossy(&msg).into_owned())),
    };
    api_value(move |s| match results.len() {
        0 => Ok(ExtValue::NIL),
        1 => Ok(s.export(results.remove(0))),
        _ => {
            let values: Box<[ExtValue]> = results.into_iter().map(|v| s.export(v)).collect();
            let out = ExtValue::with(EXT_MULTI, 0, 0.0, values.as_ptr().cast(), values.len());
            s.scratch.push(Scratch::Values(values));
            Ok(out)
        }
    })
}

unsafe extern "C" fn api_new_buffer(data: *const u8, len: usize) -> ExtValue {
    api_value(|s| {
        if len > 64 * 1024 * 1024 {
            return Err("buffer too large (at most 64 MiB)".to_string());
        }
        let bytes = if data.is_null() {
            vec![0; len]
        } else {
            // SAFETY: the extension passes `len` bytes at `data`.
            unsafe { std::slice::from_raw_parts(data, len) }.to_vec()
        };
        Ok(s.new_handle(new_buffer(bytes)))
    })
}

unsafe extern "C" fn api_buffer_data(
    buffer: ExtValue,
    out_ptr: *mut *mut u8,
    out_len: *mut usize,
) -> bool {
    let found = in_frame(|s| {
        let v = s.import(&buffer)?;
        if v.tag != TAG_BUFFER {
            return Err(format!("expected a buffer handle, got {}", v.type_name()));
        }
        // SAFETY: a buffer value of this runtime.
        let bytes = unsafe { crate::bufferlib::bytes(v) };
        Ok((bytes.as_mut_ptr(), bytes.len()))
    });
    match found {
        Ok((ptr, len)) => {
            // SAFETY: the out-pointers are null or writable, as the ABI says.
            unsafe {
                if !out_ptr.is_null() {
                    out_ptr.write(ptr);
                }
                if !out_len.is_null() {
                    out_len.write(len);
                }
            }
            true
        }
        Err(_) => false,
    }
}

unsafe extern "C" fn api_to_string(value: ExtValue) -> ExtValue {
    api_value(|s| {
        let v = s.import(&value)?;
        let text = crate::to_text(v);
        let (ptr, len) = s.scratch_bytes(text);
        Ok(ExtValue::with(EXT_STRING, 0, 0.0, ptr, len))
    })
}

unsafe extern "C" fn api_retain(handle: ExtValue) -> ExtValue {
    api_value(|s| {
        if handle.tag != EXT_HANDLE {
            return Err("retain expects a handle".to_string());
        }
        let v = s.lookup(handle.i)?;
        s.next_persistent += 1;
        let id = PERSISTENT_BIT | s.next_persistent;
        s.persistent.insert(id, v);
        Ok(ExtValue::handle(id))
    })
}

unsafe extern "C" fn api_release(handle: ExtValue) {
    if handle.tag != EXT_HANDLE || handle.i & PERSISTENT_BIT == 0 {
        return;
    }
    // From any context, an extension's own destructor included.
    STATE.with_borrow_mut(|s| s.persistent.remove(&handle.i));
}

/// Native builds have no sandbox: everything is allowed.
unsafe extern "C" fn api_check_permission(kind: u32, _target: *const u8, _len: usize) -> ExtValue {
    api_value(|_| match kind {
        1..=6 => Ok(ExtValue::NIL),
        other => Err(format!("unknown permission kind {}", other)),
    })
}

unsafe extern "C" fn api_provide_service(
    ctx: *mut c_void,
    name_ptr: *const u8,
    name_len: usize,
    service: *const c_void,
) -> bool {
    if ctx.is_null() || name_ptr.is_null() || service.is_null() {
        return false;
    }
    // SAFETY: the name is `name_len` bytes at `name_ptr`.
    let name = unsafe { raw_bytes(name_ptr, name_len) };
    if name.is_empty() {
        return false;
    }
    // SAFETY: `ctx` is the `RegisterContext` handed to init.
    let ctx = unsafe { &mut *(ctx as *mut RegisterContext) };
    ctx.services.push((name.to_vec(), service));
    true
}

unsafe extern "C" fn api_lookup_service(name_ptr: *const u8, name_len: usize) -> *const c_void {
    // SAFETY: the name is `name_len` bytes at `name_ptr`.
    let name = unsafe { raw_bytes(name_ptr, name_len) };
    REGISTRY.with_borrow(|r| {
        r.services
            .get(name)
            .map_or(std::ptr::null(), |&(_, p)| p as *const c_void)
    })
}

/// Parks the running task on `pump` for up to `timeout_secs` and returns
/// `YIELD`, which the calling function must return at once. Returns `NIL`
/// (nothing parked) outside a task, under a native that called back into
/// the program, or for a zero timeout: the caller then pumps in place. The
/// task resumes with the events table `pump` returns, or an empty table once
/// the timeout passes, as the result of the function that parked.
unsafe extern "C" fn api_task_park(
    timeout_secs: f64,
    pump: PumpFn,
    user_data: *mut c_void,
) -> ExtValue {
    api_value(|s| {
        if timeout_secs.is_nan() || timeout_secs < 0.0 {
            return Err("task_park: the timeout must be a non-negative number".to_string());
        }
        let wait = Duration::try_from_secs_f64(timeout_secs).unwrap_or(Duration::MAX);
        if wait.is_zero() || tasklib::current_task().is_none() {
            return Ok(ExtValue::NIL);
        }
        s.parked = Some((s.serial(), wait, pump, user_data));
        Ok(ExtValue::with(EXT_YIELD, 0, 0.0, std::ptr::null(), 0))
    })
}

/// The scheduler side of a parked extension pump: calls it inside a frame
/// and checks that it handed back an events table.
fn ext_pump(pump: PumpFn, user_data: *mut c_void) -> tasklib::PumpHook {
    Rc::new(move |wait: Duration| {
        let frame = Frame::push();
        // SAFETY: the extension parked with this pump and its data.
        let ret = unsafe { pump(wait.as_secs_f64(), user_data) };
        let value = STATE.with_borrow(|s| s.import(&ret));
        drop(frame);
        let value = value?;
        if value.tag == TAG_TABLE {
            Ok(value)
        } else {
            Err(format!(
                "native event pump returned {} instead of an events table",
                String::from_utf8_lossy(value.type_cstr().to_bytes())
            ))
        }
    })
}

/// A wake callback and its data, handed to worker threads.
struct ExtWaker(WakeFn, *mut c_void);
// SAFETY: `NeyukiExtWakeFn` is documented as thread-safe and callable from
// worker threads.
unsafe impl Send for ExtWaker {}
// SAFETY: as above.
unsafe impl Sync for ExtWaker {}

/// Installs `wake` as the scheduler's waker: background work that completes
/// calls it so a blocked event loop returns and lets the scheduler run.
/// Replaces any waker installed before.
unsafe extern "C" fn api_set_waker(wake: WakeFn, user_data: *mut c_void) -> bool {
    if in_frame(|_| Ok(())).is_err() {
        return false;
    }
    let waker = ExtWaker(wake, user_data);
    tasklib::set_waker(std::sync::Arc::new(move || {
        let ExtWaker(wake, data) = &waker;
        // SAFETY: registered by the extension as a thread-safe waker.
        unsafe { wake(*data) }
    }));
    true
}

unsafe extern "C" fn api_has_waker() -> bool {
    in_frame(|_| Ok(())).is_ok() && tasklib::has_waker()
}

/// Seconds until the next task is due (0 when one is ready) in
/// `*out_secs`; false when no task is waiting.
unsafe extern "C" fn api_next_due(out_secs: *mut f64) -> bool {
    if in_frame(|_| Ok(())).is_err() {
        return false;
    }
    let Some(due) = tasklib::next_due() else {
        return false;
    };
    if !out_secs.is_null() {
        let secs = due.saturating_duration_since(Instant::now()).as_secs_f64();
        // SAFETY: the caller passes a pointer it can write a double to.
        unsafe { out_secs.write(secs) };
    }
    true
}

/// Resumes the tasks that are due, for about `budget_secs`.
unsafe extern "C" fn api_run_tasks(budget_secs: f64) {
    if in_frame(|_| Ok(())).is_err() {
        return;
    }
    let budget = Duration::try_from_secs_f64(budget_secs.max(0.0)).unwrap_or(Duration::ZERO);
    tasklib::run_for(budget);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call_value;

    /// A tiny extension: `add(a, b)`, `call(f, x)` (calls back), `pair()`
    /// (two results), `fail()` and `keep(t)` / `kept()` (a persistent
    /// handle). The api comes in through `user_data`.
    unsafe fn api<'a>(user_data: *mut c_void) -> &'a Api {
        // SAFETY: registered with `&API` as user data.
        unsafe { &*(user_data as *const Api) }
    }

    unsafe fn args<'a>(argc: usize, argv: *const ExtValue) -> &'a [ExtValue] {
        if argc == 0 {
            &[]
        } else {
            // SAFETY: the host passes `argc` values.
            unsafe { std::slice::from_raw_parts(argv, argc) }
        }
    }

    unsafe extern "C" fn add(argc: usize, argv: *const ExtValue, _: *mut c_void) -> ExtValue {
        // SAFETY: called by the host.
        let a = unsafe { args(argc, argv) };
        ExtValue::with(EXT_INT, a[0].i + a[1].i, 0.0, std::ptr::null(), 0)
    }

    unsafe extern "C" fn call(argc: usize, argv: *const ExtValue, ud: *mut c_void) -> ExtValue {
        // SAFETY: called by the host.
        let a = unsafe { args(argc, argv) };
        // SAFETY: the api of the host.
        unsafe { (api(ud).call)(a[0], 1, &a[1]) }
    }

    unsafe extern "C" fn pair(_: usize, _: *const ExtValue, _: *mut c_void) -> ExtValue {
        let pair: &'static [ExtValue; 2] = Box::leak(Box::new([
            ExtValue::with(EXT_INT, 1, 0.0, std::ptr::null(), 0),
            ExtValue::with(EXT_INT, 2, 0.0, std::ptr::null(), 0),
        ]));
        ExtValue::with(EXT_MULTI, 0, 0.0, pair.as_ptr().cast(), 2)
    }

    unsafe extern "C" fn table_roundtrip(
        argc: usize,
        argv: *const ExtValue,
        ud: *mut c_void,
    ) -> ExtValue {
        // SAFETY: called by the host, with its api.
        unsafe {
            let a = args(argc, argv);
            let api = api(ud);
            let t = (api.new_table)(0, 0);
            let key = ExtValue::with(EXT_STRING, 0, 0.0, b"k".as_ptr(), 1);
            (api.table_set)(t, key, a[0]);
            assert_eq!((api.handle_kind)(t), KIND_TABLE);
            assert_eq!((api.table_len)(t), 0);
            t
        }
    }

    static mut KEPT: ExtValue = ExtValue::NIL;

    unsafe extern "C" fn keep(argc: usize, argv: *const ExtValue, ud: *mut c_void) -> ExtValue {
        // SAFETY: called by the host, with its api; tests run this alone.
        unsafe {
            let a = args(argc, argv);
            KEPT = (api(ud).retain)(a[0]);
        }
        ExtValue::NIL
    }

    unsafe extern "C" fn kept(_: usize, _: *const ExtValue, _: *mut c_void) -> ExtValue {
        // SAFETY: written by `keep` first.
        unsafe { KEPT }
    }

    unsafe extern "C" fn stale(argc: usize, argv: *const ExtValue, _: *mut c_void) -> ExtValue {
        // SAFETY: called by the host.
        let a = unsafe { args(argc, argv) };
        // The same slot under the serial of an earlier, finished call.
        ExtValue::handle(a[0].i - (1 << 32))
    }

    unsafe extern "C" fn init(api: *const Api, ctx: *mut c_void) -> i32 {
        let ud = api as *mut c_void;
        // SAFETY: called by the host with its api.
        unsafe {
            let api = &*api;
            let fns: [(&str, ExtFn); 7] = [
                ("add", add),
                ("call", call),
                ("pair", pair),
                ("table", table_roundtrip),
                ("keep", keep),
                ("kept", kept),
                ("stale", stale),
            ];
            for (name, f) in fns {
                assert!((api.register_fn)(ctx, name.as_ptr(), name.len(), f, ud));
            }
            assert!(!(api.register_fn)(ctx, b"close".as_ptr(), 5, add, ud));
            assert!((api.provide_service)(
                ctx,
                b"svc".as_ptr(),
                3,
                ud.cast_const()
            ));
        }
        0
    }

    fn field(module: NykVal, name: &str) -> NykVal {
        // SAFETY: a module table of this runtime.
        unsafe { &*(module.raw as usize as *const Table) }.get(NykVal::string(name.as_bytes()))
    }

    #[test]
    fn an_extension_registers_calls_back_and_returns_values() {
        let lib_id = REGISTRY.with_borrow_mut(|r| {
            let lib_id = r.closed.len();
            r.closed.push(false);
            r.libs.push(NativeLib {
                package: "@t/ext".into(),
                file_name: "t".into(),
                data: &[],
                lib_id,
                module: None,
            });
            lib_id
        });
        let module = run_init(lib_id, init).expect("init");
        // SAFETY: the name is registered.
        assert!(!unsafe { api_lookup_service(b"svc".as_ptr(), 3) }.is_null());

        let add = field(module, "add");
        assert_eq!(add.tag, TAG_FN);
        assert_eq!(
            call_value(add, &[NykVal::int(2), NykVal::int(40)]),
            [NykVal::int(42)]
        );
        assert_eq!(
            call_value(field(module, "pair"), &[]),
            [NykVal::int(1), NykVal::int(2)]
        );
        // Calling back into a function of this runtime through a handle.
        let tostring = crate::global_native(b"tostring").expect("tostring");
        let out = call_value(field(module, "call"), &[tostring, NykVal::int(7)]);
        assert_eq!(crate::args::bytes_of(out[0]), Some(&b"7"[..]));
        // A table made by the extension, holding the argument.
        let t = call_value(field(module, "table"), &[NykVal::int(5)])[0];
        assert_eq!(field(t, "k"), NykVal::int(5));
        // A retained handle outlives the call; a local one does not.
        let t2 = call_value(field(module, "table"), &[NykVal::int(6)])[0];
        call_value(field(module, "keep"), &[t2]);
        assert_eq!(call_value(field(module, "kept"), &[]), [t2]);
        let err = call_ext(
            REGISTRY.with_borrow(|r| r.fns.len() - 1),
            &[NykVal::new(TAG_TABLE, t2.raw)],
        )
        .unwrap_err();
        assert!(err.contains("invalid extension handle"), "{}", err);
        // Closing makes later calls fail and forgets its services.
        let close = field(module, "close");
        assert_eq!(call_value(close, &[module]), [NykVal::bool(true)]);
        assert_eq!(call_value(close, &[module]), [NykVal::bool(false)]);
        // SAFETY: checking that the closed library's service is gone.
        assert!(unsafe { api_lookup_service(b"svc".as_ptr(), 3) }.is_null());
        let id = REGISTRY.with_borrow(|r| r.fns.iter().position(|f| f.lib == lib_id).unwrap());
        assert_eq!(call_ext(id, &[]).unwrap_err(), "native extension is closed");
    }

    #[test]
    fn the_api_refuses_calls_outside_an_extension_call() {
        // SAFETY: plain values.
        let t = unsafe { api_new_table(0, 0) };
        assert_eq!(t.tag, EXT_ERROR);
        assert!(!unsafe { api_set_waker(wake, std::ptr::null_mut()) });
    }

    unsafe extern "C" fn wake(_: *mut c_void) {}

    unsafe extern "C" fn count_wake(ud: *mut c_void) {
        // SAFETY: points to the test's `AtomicUsize` for the duration of the join.
        let counter = unsafe { &*ud.cast::<std::sync::atomic::AtomicUsize>() };
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    unsafe extern "C" fn noop_pump(_: f64, _: *mut c_void) -> ExtValue {
        ExtValue::NIL
    }

    #[test]
    fn set_waker_fires_from_background_completion() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        tasklib::clear_waker();
        let count = AtomicUsize::new(0);
        let ud = std::ptr::from_ref(&count).cast_mut().cast::<c_void>();
        {
            let _frame = Frame::push();
            // SAFETY: inside an active extension frame with a valid counter pointer.
            unsafe {
                assert!(!api_has_waker());
                assert!(api_set_waker(count_wake, ud));
                assert!(api_has_waker());
            }
        }
        let (id, inbox) = tasklib::expect_completion(NykVal::NIL);
        std::thread::spawn(move || {
            inbox.push(crate::background::Completion {
                id,
                finish: Box::new(|| Ok(Vec::new())),
            });
        })
        .join()
        .expect("worker thread");
        assert_eq!(count.load(Ordering::SeqCst), 1);
        tasklib::cancel_waiting(id);
        tasklib::clear_waker();
    }

    #[test]
    fn nested_call_does_not_clobber_outer_parked_state() {
        let fn_id = REGISTRY.with_borrow_mut(|r| {
            let lib = r.closed.len();
            r.closed.push(false);
            r.fns.push(BoundFn {
                func: add,
                user_data: std::ptr::null_mut(),
                lib,
            });
            r.fns.len() - 1
        });
        let _outer = Frame::push();
        let wait = Duration::from_secs(1);
        let outer_serial = STATE.with_borrow_mut(|s| {
            let serial = s.serial();
            s.parked = Some((serial, wait, noop_pump, std::ptr::null_mut()));
            serial
        });
        let args = [NykVal::int(3), NykVal::int(4)];
        let out = call_ext(fn_id, &args).expect("nested call");
        assert_eq!(out, [NykVal::int(7)]);
        let remaining = STATE.with_borrow_mut(|s| s.parked.take());
        assert_eq!(remaining.map(|p| p.0), Some(outer_serial));
    }

    #[test]
    fn libraries_are_extracted_once_by_content() {
        let dir = std::env::temp_dir().join(format!("nyk-rt-extract-{}", std::process::id()));
        // SAFETY: tests that read NEYUKI_HOME run in this one.
        unsafe { std::env::set_var("NEYUKI_HOME", &dir) };
        let a = extract("lib.so", b"one").unwrap();
        let b = extract("lib.so", b"one").unwrap();
        let c = extract("lib.so", b"two").unwrap();
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(std::fs::read(&c).unwrap(), b"two");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
