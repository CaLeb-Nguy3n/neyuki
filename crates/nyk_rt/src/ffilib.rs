//! Native FFI and extension API backing `@neyuki/ffi`, ported from the VM's
//! `src/vm/libs/ffi/`.
//!
//! Provides:
//! 1. Typed C-ABI dynamic library loading and invocation (`__ffi_open`,
//!    `__ffi_call`, `__ffi_close`) via OS dynamic loaders (`dlopen`/`dlsym`
//!    on Unix, `LoadLibraryW`/`GetProcAddress` on Windows) and fixed
//!    register-shaping trampolines (no libffi).
//! 2. Bounds-checked C-memory helpers (`__ffi_alloc`, `__ffi_free`,
//!    `__ffi_read`, `__ffi_write`, `__ffi_read_cstring`, `__ffi_sizeof`)
//!    plus explicit raw-pointer `_unsafe` variants.
//! 3. Dynamic loading of Neyuki native extensions (`__ffi_load_extension`,
//!    `__ffi_ext_call`), sharing `extlib.rs`'s ABI v2 host state and service
//!    registry with embedded native packages.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::ffi::{CStr, CString, c_char, c_void};
use std::path::Path;

use num_traits::ToPrimitive;

use crate::args::{bytes_of, int_arg, opt_int_arg, str_arg, table_arg, table_of, text, text_arg};
use crate::{
    NykVal, TAG_BIGINT, TAG_BUFFER, TAG_FLOAT, TAG_INT, TAG_NIL, TAG_STRING, TAG_TABLE, Table,
    bigint, bufferlib, extlib,
};

type Res = Result<Vec<NykVal>, String>;

// ---------------------------------------------------------------------------
// C-ABI Type Descriptors
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FfiType {
    Void,
    Bool,
    I8,
    U8,
    I16,
    U16,
    I32,
    U32,
    I64,
    U64,
    ISize,
    USize,
    F32,
    F64,
    Ptr,
    CStr,
}

impl FfiType {
    fn parse(name: &str) -> Result<Self, String> {
        match name {
            "void" => Ok(Self::Void),
            "bool" => Ok(Self::Bool),
            "i8" => Ok(Self::I8),
            "u8" => Ok(Self::U8),
            "i16" => Ok(Self::I16),
            "u16" => Ok(Self::U16),
            "i32" | "int" => Ok(Self::I32),
            "u32" | "uint" => Ok(Self::U32),
            "i64" => Ok(Self::I64),
            "u64" => Ok(Self::U64),
            "isize" => Ok(Self::ISize),
            "usize" => Ok(Self::USize),
            "f32" | "float" => Ok(Self::F32),
            "f64" | "double" => Ok(Self::F64),
            "ptr" | "pointer" | "buffer" => Ok(Self::Ptr),
            "string" | "cstr" => Ok(Self::CStr),
            other => Err(format!("unknown FFI type '{}'", other)),
        }
    }

    fn byte_size(self) -> Result<usize, String> {
        match self {
            Self::Void => Err("void has no byte size".to_string()),
            Self::Bool | Self::I8 | Self::U8 => Ok(1),
            Self::I16 | Self::U16 => Ok(2),
            Self::I32 | Self::U32 | Self::F32 => Ok(4),
            Self::I64 | Self::U64 | Self::F64 => Ok(8),
            Self::ISize | Self::USize | Self::Ptr | Self::CStr => Ok(std::mem::size_of::<usize>()),
        }
    }
}

// ---------------------------------------------------------------------------
// Dynamic Library Handle (OS loader, no external crate)
// ---------------------------------------------------------------------------

struct DynLib {
    handle: *mut c_void,
}

#[cfg(unix)]
mod os_loader {
    use super::DynLib;
    use std::ffi::{CStr, CString, c_char, c_int, c_void};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    unsafe extern "C" {
        fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        fn dlclose(handle: *mut c_void) -> c_int;
        fn dlerror() -> *mut c_char;
    }

    const RTLD_NOW: c_int = 2;

    fn last_error() -> String {
        // SAFETY: `dlerror` returns null or a NUL-terminated static message.
        let msg = unsafe { dlerror() };
        if msg.is_null() {
            "unknown error".to_string()
        } else {
            // SAFETY: as above.
            unsafe { CStr::from_ptr(msg) }
                .to_string_lossy()
                .into_owned()
        }
    }

    impl DynLib {
        pub(super) fn open(path: &Path) -> Result<Self, String> {
            let handle = if path.as_os_str().is_empty() {
                // SAFETY: `dlopen(NULL, RTLD_NOW)` returns a handle for the
                // current process's global symbol table.
                unsafe { dlopen(std::ptr::null(), RTLD_NOW) }
            } else {
                let c_path = CString::new(path.as_os_str().as_bytes()).map_err(|_| {
                    format!(
                        "failed to load library '{}': interior NUL byte",
                        path.display()
                    )
                })?;
                // SAFETY: `c_path` is a NUL-terminated path; loading runs the
                // library's initializers as requested by the caller.
                unsafe { dlopen(c_path.as_ptr(), RTLD_NOW) }
            };
            if handle.is_null() {
                return Err(format!(
                    "failed to load library '{}': {}",
                    path.display(),
                    last_error()
                ));
            }
            Ok(Self { handle })
        }

        pub(super) fn symbol(&self, name: &CStr) -> Result<*const c_void, String> {
            // SAFETY: clears any stale error before `dlsym`.
            unsafe { dlerror() };
            // SAFETY: `self.handle` is a live dlopen handle and `name` is NUL-terminated.
            let sym = unsafe { dlsym(self.handle, name.as_ptr()) };
            if sym.is_null() {
                return Err(last_error());
            }
            Ok(sym.cast_const())
        }
    }

    impl Drop for DynLib {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                // SAFETY: `self.handle` was returned by `dlopen` and is dropped once.
                unsafe { dlclose(self.handle) };
            }
        }
    }
}

#[cfg(windows)]
mod os_loader {
    use super::DynLib;
    use std::ffi::{CStr, c_char, c_void};
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    unsafe extern "system" {
        fn LoadLibraryW(name: *const u16) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *mut c_void;
        fn FreeLibrary(module: *mut c_void) -> i32;
    }

    impl DynLib {
        pub(super) fn open(path: &Path) -> Result<Self, String> {
            if path.as_os_str().is_empty() {
                return Err("empty library path is only supported on Unix hosts".to_string());
            }
            let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
            if wide.contains(&0) {
                return Err(format!(
                    "failed to load library '{}': interior NUL byte",
                    path.display()
                ));
            }
            wide.push(0);
            // SAFETY: `wide` is a NUL-terminated UTF-16 path.
            let handle = unsafe { LoadLibraryW(wide.as_ptr()) };
            if handle.is_null() {
                return Err(format!(
                    "failed to load library '{}': {}",
                    path.display(),
                    std::io::Error::last_os_error()
                ));
            }
            Ok(Self { handle })
        }

        pub(super) fn symbol(&self, name: &CStr) -> Result<*const c_void, String> {
            // SAFETY: `self.handle` is a live HMODULE and `name` is NUL-terminated.
            let sym = unsafe { GetProcAddress(self.handle, name.as_ptr()) };
            if sym.is_null() {
                return Err(std::io::Error::last_os_error().to_string());
            }
            Ok(sym.cast_const())
        }
    }

    impl Drop for DynLib {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                // SAFETY: `self.handle` was returned by `LoadLibraryW` and is dropped once.
                unsafe { FreeLibrary(self.handle) };
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Dynamic C-ABI Call Dispatcher (ported from src/vm/libs/ffi/call.rs)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum AbiArg {
    Int(u64),
    F32(f32),
    F64(f64),
}

impl AbiArg {
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    fn is_float(self) -> bool {
        matches!(self, AbiArg::F32(_) | AbiArg::F64(_))
    }

    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    fn as_f64(self) -> f64 {
        match self {
            AbiArg::Int(i) => f64::from_bits(i),
            AbiArg::F32(f) => f64::from_bits(u64::from(f.to_bits())),
            AbiArg::F64(f) => f,
        }
    }

    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    fn as_u64(self) -> u64 {
        match self {
            AbiArg::Int(i) => i,
            AbiArg::F32(f) => u64::from(f.to_bits()),
            AbiArg::F64(f) => f.to_bits(),
        }
    }
}

enum RawRet {
    Int(u64),
    Float(f64),
}

#[cfg(all(not(windows), target_arch = "x86_64"))]
const MAX_INT_ARGS: usize = 6;
#[cfg(target_arch = "aarch64")]
const MAX_INT_ARGS: usize = 8;
#[cfg(any(target_arch = "aarch64", all(not(windows), target_arch = "x86_64")))]
const MAX_FLOAT_ARGS: usize = 8;
#[cfg(all(windows, target_arch = "x86_64"))]
const MAX_ARGS: usize = 8;

fn check_signature(args: &[FfiType]) -> Result<(), String> {
    let floats = args
        .iter()
        .filter(|t| matches!(t, FfiType::F32 | FfiType::F64))
        .count();
    let ints = args.len() - floats;
    #[cfg(any(target_arch = "aarch64", all(not(windows), target_arch = "x86_64")))]
    {
        if ints > MAX_INT_ARGS {
            return Err(format!(
                "FFI supports at most {} integer/pointer arguments on this platform (got {})",
                MAX_INT_ARGS, ints
            ));
        }
        if floats > MAX_FLOAT_ARGS {
            return Err(format!(
                "FFI supports at most {} floating-point arguments on this platform (got {})",
                MAX_FLOAT_ARGS, floats
            ));
        }
        Ok(())
    }
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        let _ = (ints, floats);
        if args.len() > MAX_ARGS {
            return Err(format!(
                "FFI supports at most {} arguments on this platform (got {})",
                MAX_ARGS,
                args.len()
            ));
        }
        Ok(())
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    {
        let _ = (ints, floats);
        Err("ffi.open is not supported on this CPU architecture".to_string())
    }
}

#[cfg(any(target_arch = "aarch64", all(not(windows), target_arch = "x86_64")))]
unsafe fn call_raw(ptr: *const c_void, args: &[AbiArg], float_ret: bool) -> RawRet {
    let mut ints = [0u64; 8];
    let mut floats = [0f64; 8];
    let (mut ni, mut nf) = (0, 0);
    for arg in args {
        if arg.is_float() {
            floats[nf] = arg.as_f64();
            nf += 1;
        } else {
            ints[ni] = arg.as_u64();
            ni += 1;
        }
    }
    let [i0, i1, i2, i3, i4, i5, i6, i7] = ints;
    let [f0, f1, f2, f3, f4, f5, f6, f7] = floats;
    type IntFn = unsafe extern "C" fn(
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        f64,
        f64,
        f64,
        f64,
        f64,
        f64,
        f64,
        f64,
    ) -> u64;
    type FloatFn = unsafe extern "C" fn(
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        f64,
        f64,
        f64,
        f64,
        f64,
        f64,
        f64,
        f64,
    ) -> f64;
    // SAFETY: caller guarantees `ptr` is a live non-variadic C function whose
    // parameters match `args` (verified by `check_signature`).
    unsafe {
        if float_ret {
            let f: FloatFn = std::mem::transmute(ptr);
            RawRet::Float(f(
                i0, i1, i2, i3, i4, i5, i6, i7, f0, f1, f2, f3, f4, f5, f6, f7,
            ))
        } else {
            let f: IntFn = std::mem::transmute(ptr);
            RawRet::Int(f(
                i0, i1, i2, i3, i4, i5, i6, i7, f0, f1, f2, f3, f4, f5, f6, f7,
            ))
        }
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
unsafe fn call_raw(ptr: *const c_void, args: &[AbiArg], float_ret: bool) -> RawRet {
    let mut slots = [AbiArg::Int(0); 8];
    slots[..args.len()].copy_from_slice(args);
    let mask = slots[..4]
        .iter()
        .enumerate()
        .fold(0u8, |m, (i, a)| m | (u8::from(a.is_float()) << i));
    let [s4, s5, s6, s7] = [
        slots[4].as_u64(),
        slots[5].as_u64(),
        slots[6].as_u64(),
        slots[7].as_u64(),
    ];

    trait Slot {
        fn from_arg(arg: AbiArg) -> Self;
    }
    impl Slot for u64 {
        fn from_arg(arg: AbiArg) -> Self {
            arg.as_u64()
        }
    }
    impl Slot for f64 {
        fn from_arg(arg: AbiArg) -> Self {
            arg.as_f64()
        }
    }

    macro_rules! shape {
        ($t0:ty, $t1:ty, $t2:ty, $t3:ty) => {{
            let (a0, a1, a2, a3) = (
                <$t0>::from_arg(slots[0]),
                <$t1>::from_arg(slots[1]),
                <$t2>::from_arg(slots[2]),
                <$t3>::from_arg(slots[3]),
            );
            if float_ret {
                let f: unsafe extern "C" fn($t0, $t1, $t2, $t3, u64, u64, u64, u64) -> f64 =
                    std::mem::transmute(ptr);
                RawRet::Float(f(a0, a1, a2, a3, s4, s5, s6, s7))
            } else {
                let f: unsafe extern "C" fn($t0, $t1, $t2, $t3, u64, u64, u64, u64) -> u64 =
                    std::mem::transmute(ptr);
                RawRet::Int(f(a0, a1, a2, a3, s4, s5, s6, s7))
            }
        }};
    }

    // SAFETY: caller guarantees `ptr` is a live non-variadic C function whose
    // parameters match `args`; bit `i` of `mask` picks the register file for arg `i`.
    unsafe {
        match mask {
            0b0000 => shape!(u64, u64, u64, u64),
            0b0001 => shape!(f64, u64, u64, u64),
            0b0010 => shape!(u64, f64, u64, u64),
            0b0011 => shape!(f64, f64, u64, u64),
            0b0100 => shape!(u64, u64, f64, u64),
            0b0101 => shape!(f64, u64, f64, u64),
            0b0110 => shape!(u64, f64, f64, u64),
            0b0111 => shape!(f64, f64, f64, u64),
            0b1000 => shape!(u64, u64, u64, f64),
            0b1001 => shape!(f64, u64, u64, f64),
            0b1010 => shape!(u64, f64, u64, f64),
            0b1011 => shape!(f64, f64, u64, f64),
            0b1100 => shape!(u64, u64, f64, f64),
            0b1101 => shape!(f64, u64, f64, f64),
            0b1110 => shape!(u64, f64, f64, f64),
            _ => shape!(f64, f64, f64, f64),
        }
    }
}

#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
unsafe fn call_raw(_ptr: *const c_void, _args: &[AbiArg], _float_ret: bool) -> RawRet {
    unreachable!("check_signature rejects every signature on this architecture")
}

unsafe fn call_c_fn(ptr: *const c_void, args: &[AbiArg], ret: FfiType) -> NykVal {
    let float_ret = matches!(ret, FfiType::F32 | FfiType::F64);
    // SAFETY: guaranteed by caller.
    let raw = unsafe { call_raw(ptr, args, float_ret) };
    match (ret, raw) {
        (FfiType::Void, _) => NykVal::NIL,
        (FfiType::F32, RawRet::Float(f)) => {
            NykVal::float(f64::from(f32::from_bits(f.to_bits() as u32)))
        }
        (FfiType::F64, RawRet::Float(f)) => NykVal::float(f),
        (_, RawRet::Float(_)) => unreachable!("float return for an integer type"),
        (ty, RawRet::Int(r)) => match ty {
            FfiType::Bool => NykVal::bool(r as u8 != 0),
            FfiType::I8 => NykVal::int(i64::from(r as i8)),
            FfiType::U8 => NykVal::int(i64::from(r as u8)),
            FfiType::I16 => NykVal::int(i64::from(r as i16)),
            FfiType::U16 => NykVal::int(i64::from(r as u16)),
            FfiType::I32 => NykVal::int(i64::from(r as i32)),
            FfiType::U32 => NykVal::int(i64::from(r as u32)),
            FfiType::I64 => NykVal::int(r as i64),
            FfiType::ISize => NykVal::int(r as usize as isize as i64),
            FfiType::U64 => bigint::unsigned(r),
            FfiType::USize => bigint::unsigned(r as usize as u64),
            FfiType::Ptr if r as usize == 0 => NykVal::NIL,
            FfiType::Ptr => NykVal::int(r as usize as i64),
            FfiType::CStr => {
                let p = r as usize as *const c_char;
                if p.is_null() {
                    NykVal::NIL
                } else {
                    // SAFETY: the signature declared a NUL-terminated C string return.
                    text(unsafe { CStr::from_ptr(p) }.to_bytes())
                }
            }
            FfiType::Void | FfiType::F32 | FfiType::F64 => unreachable!(),
        },
    }
}

// ---------------------------------------------------------------------------
// Registries for loaded libraries, bound symbols, and allocated buffers
// ---------------------------------------------------------------------------

struct BoundSymbol {
    ptr: *const c_void,
    args: Vec<FfiType>,
    ret: FfiType,
}

enum LoadedLibrary {
    C {
        _lib: DynLib,
        symbols: Vec<BoundSymbol>,
    },
    Ext {
        ext_lib: usize,
        fn_ids: Vec<usize>,
    },
}

struct AllocEntry {
    len: usize,
}

thread_local! {
    static LIBRARIES: RefCell<HashMap<u64, LoadedLibrary>> = RefCell::new(HashMap::new());
    static NEXT_LIB_ID: Cell<u64> = const { Cell::new(1) };
    static ALLOCS: RefCell<BTreeMap<usize, AllocEntry>> = const { RefCell::new(BTreeMap::new()) };
}

fn next_lib_id() -> u64 {
    NEXT_LIB_ID.with(|id| {
        let v = id.get();
        id.set(v + 1);
        v
    })
}

// ---------------------------------------------------------------------------
// Value conversions
// ---------------------------------------------------------------------------

fn val_to_i64(val: NykVal, ty: &str) -> Result<i64, String> {
    match val.tag {
        TAG_INT => Ok(val.raw),
        TAG_FLOAT => {
            let f = f64::from_bits(val.raw as u64);
            if f.is_finite() {
                Ok(f as i64)
            } else {
                Err(format!(
                    "expected number for {}, got {}",
                    ty,
                    val.type_name()
                ))
            }
        }
        TAG_BIGINT => bigint::of(val)
            .and_then(ToPrimitive::to_i64)
            .ok_or_else(|| format!("integer out of range for {}", ty)),
        _ => Err(format!(
            "expected number for {}, got {}",
            ty,
            val.type_name()
        )),
    }
}

fn val_to_u64(val: NykVal, ty: &str) -> Result<u64, String> {
    match val.tag {
        TAG_INT => Ok(val.raw as u64),
        TAG_FLOAT => {
            let f = f64::from_bits(val.raw as u64);
            if f.is_finite() && f >= 0.0 {
                Ok(f as u64)
            } else {
                Err(format!(
                    "expected number for {}, got {}",
                    ty,
                    val.type_name()
                ))
            }
        }
        TAG_BIGINT => bigint::of(val)
            .and_then(ToPrimitive::to_u64)
            .ok_or_else(|| format!("integer out of range for {}", ty)),
        _ => Err(format!(
            "expected number for {}, got {}",
            ty,
            val.type_name()
        )),
    }
}

fn val_to_f64(val: NykVal, ty: &str) -> Result<f64, String> {
    match val.tag {
        TAG_INT => Ok(val.raw as f64),
        TAG_FLOAT => Ok(f64::from_bits(val.raw as u64)),
        TAG_BIGINT => bigint::of(val)
            .and_then(ToPrimitive::to_f64)
            .ok_or_else(|| format!("number out of range for {}", ty)),
        _ => Err(format!(
            "expected number for {}, got {}",
            ty,
            val.type_name()
        )),
    }
}

fn value_to_abi_arg(
    val: NykVal,
    ty: FfiType,
    cstrings: &mut Vec<CString>,
) -> Result<AbiArg, String> {
    match ty {
        FfiType::Bool => Ok(AbiArg::Int(u64::from(val.is_truthy()))),
        FfiType::I8 => Ok(AbiArg::Int(val_to_i64(val, "i8")? as i8 as i64 as u64)),
        FfiType::U8 => Ok(AbiArg::Int(u64::from(val_to_i64(val, "u8")? as u8))),
        FfiType::I16 => Ok(AbiArg::Int(val_to_i64(val, "i16")? as i16 as i64 as u64)),
        FfiType::U16 => Ok(AbiArg::Int(u64::from(val_to_i64(val, "u16")? as u16))),
        FfiType::I32 => Ok(AbiArg::Int(val_to_i64(val, "i32")? as i32 as i64 as u64)),
        FfiType::U32 => Ok(AbiArg::Int(u64::from(val_to_i64(val, "u32")? as u32))),
        FfiType::I64 | FfiType::ISize => Ok(AbiArg::Int(val_to_i64(val, "i64")? as u64)),
        FfiType::U64 | FfiType::USize => Ok(AbiArg::Int(val_to_u64(val, "u64")?)),
        FfiType::F32 => Ok(AbiArg::F32(val_to_f64(val, "f32")? as f32)),
        FfiType::F64 => Ok(AbiArg::F64(val_to_f64(val, "f64")?)),
        FfiType::Ptr => match val.tag {
            TAG_NIL => Ok(AbiArg::Int(0)),
            TAG_INT => Ok(AbiArg::Int(val.raw as u64)),
            TAG_BUFFER => {
                // SAFETY: `val` is a live buffer of this runtime for the duration of the call.
                let buf = unsafe { bufferlib::bytes(val) };
                Ok(AbiArg::Int(buf.as_mut_ptr() as usize as u64))
            }
            _ => Err(format!(
                "expected pointer (int, buffer, or nil), got {}",
                val.type_name()
            )),
        },
        FfiType::CStr => match val.tag {
            TAG_NIL => Ok(AbiArg::Int(0)),
            TAG_STRING => {
                // SAFETY: `val` is a live string of this runtime.
                let bytes = unsafe { val.str_bytes() };
                let cs = CString::new(bytes)
                    .map_err(|_| "string argument contains interior NUL byte".to_string())?;
                let ptr = cs.as_ptr() as usize as u64;
                cstrings.push(cs);
                Ok(AbiArg::Int(ptr))
            }
            _ => Err(format!(
                "expected string or nil for cstr argument, got {}",
                val.type_name()
            )),
        },
        FfiType::Void => Err("void cannot be an argument".to_string()),
    }
}

// ---------------------------------------------------------------------------
// FFI Open / Call / Close
// ---------------------------------------------------------------------------

fn parse_signature(tbl: &Table) -> Result<(Vec<FfiType>, FfiType), String> {
    let ret_val = tbl.get(NykVal::static_str(c"returns"));
    let ret = match ret_val.tag {
        TAG_NIL => FfiType::Void,
        TAG_STRING => {
            // SAFETY: `ret_val` is a live string of this runtime.
            let s = String::from_utf8_lossy(unsafe { ret_val.str_bytes() });
            FfiType::parse(&s)?
        }
        _ => {
            return Err(format!(
                "signature 'returns' must be a string, got {}",
                ret_val.type_name()
            ));
        }
    };

    let mut args = Vec::new();
    let args_val = tbl.get(NykVal::static_str(c"args"));
    match args_val.tag {
        TAG_NIL => {}
        TAG_TABLE => {
            // SAFETY: `args_val` is a live table of this runtime.
            let arg_tbl = unsafe { &*(args_val.raw as usize as *const Table) };
            for (idx, &val) in arg_tbl.array.iter().enumerate() {
                let Some(bytes) = bytes_of(val) else {
                    return Err(format!(
                        "signature args[{}] must be a type string, got {}",
                        idx + 1,
                        val.type_name()
                    ));
                };
                let s = String::from_utf8_lossy(bytes);
                let ty = FfiType::parse(&s)?;
                if ty == FfiType::Void {
                    return Err("void cannot be used as an argument type".to_string());
                }
                args.push(ty);
            }
        }
        _ => {
            return Err(format!(
                "signature 'args' must be an array of type names, got {}",
                args_val.type_name()
            ));
        }
    }

    check_signature(&args)?;
    Ok((args, ret))
}

pub(crate) fn open(args: &[NykVal]) -> Res {
    let path = match args.first().copied() {
        None => String::new(),
        Some(v) if v.tag == TAG_NIL => String::new(),
        Some(v) if v.tag == TAG_STRING => {
            // SAFETY: `v` is a live string of this runtime.
            String::from_utf8_lossy(unsafe { v.str_bytes() }).into_owned()
        }
        Some(other) => {
            return Err(format!(
                "path must be a string or nil, got {}",
                other.type_name()
            ));
        }
    };
    let perm_target = if path.is_empty() { "<self>" } else { &path };
    let sigs_tbl = table_arg(args, 1, "signatures")?;
    let lib = DynLib::open(Path::new(&path))?;

    let mut symbols = Vec::new();
    let mut sym_map = Table::default();

    for (key, sig_val) in sigs_tbl.hash.iter() {
        let Some(name_bytes) = bytes_of(key) else {
            continue;
        };
        let name = String::from_utf8_lossy(name_bytes);
        if sig_val.tag != TAG_TABLE {
            return Err(format!("signature for '{}' must be a table", name));
        }
        // SAFETY: `sig_val` is a live table of this runtime.
        let sig_tbl = unsafe { &*(sig_val.raw as usize as *const Table) };
        let (arg_tys, ret_ty) = parse_signature(sig_tbl)?;
        let c_name = CString::new(name.as_ref())
            .map_err(|_| format!("symbol name '{}' contains NUL byte", name))?;
        let raw_ptr = lib
            .symbol(&c_name)
            .map_err(|err| format!("symbol '{}' not found in '{}': {}", name, perm_target, err))?;
        let sym_idx = symbols.len();
        symbols.push(BoundSymbol {
            ptr: raw_ptr,
            args: arg_tys,
            ret: ret_ty,
        });
        let _ = sym_map.set(NykVal::string(name_bytes), NykVal::int(sym_idx as i64));
    }

    let id = next_lib_id();
    LIBRARIES.with_borrow_mut(|libs| {
        libs.insert(id, LoadedLibrary::C { _lib: lib, symbols });
    });

    Ok(vec![NykVal::int(id as i64), table_of(sym_map)])
}

pub(crate) fn call(args: &[NykVal]) -> Res {
    let lib_id = int_arg(args, 0, "library")? as u64;
    let sym_idx = int_arg(args, 1, "symbol")? as usize;
    let call_args = &args[2..];

    let (ptr, arg_tys, ret_ty) = LIBRARIES.with_borrow(|libs| {
        let lib = libs
            .get(&lib_id)
            .ok_or_else(|| "FFI library is closed".to_string())?;
        let LoadedLibrary::C { symbols, .. } = lib else {
            return Err("invalid FFI symbol".to_string());
        };
        let sym = symbols
            .get(sym_idx)
            .ok_or_else(|| "invalid FFI symbol".to_string())?;
        Ok::<_, String>((sym.ptr, sym.args.clone(), sym.ret))
    })?;

    if call_args.len() != arg_tys.len() {
        return Err(format!(
            "FFI call expects {} argument(s), got {}",
            arg_tys.len(),
            call_args.len()
        ));
    }

    let mut cstrings = Vec::new();
    let mut abi_args = Vec::with_capacity(arg_tys.len());
    for (&val, &ty) in call_args.iter().zip(arg_tys.iter()) {
        abi_args.push(value_to_abi_arg(val, ty, &mut cstrings)?);
    }

    // SAFETY: `ptr` stays valid while `lib_id` is open in `LIBRARIES`, `cstrings`
    // outlives the call, and argument/return types match the signature accepted
    // by `check_signature`.
    let result = unsafe { call_c_fn(ptr, &abi_args, ret_ty) };
    Ok(vec![result])
}

pub(crate) fn close(args: &[NykVal]) -> Res {
    let lib_id = int_arg(args, 0, "library")? as u64;
    let removed = LIBRARIES.with_borrow_mut(|libs| libs.remove(&lib_id));
    let closed = match removed {
        None => false,
        Some(LoadedLibrary::C { _lib, .. }) => {
            drop(_lib);
            true
        }
        Some(LoadedLibrary::Ext { ext_lib, .. }) => extlib::close_lib(ext_lib),
    };
    Ok(vec![NykVal::bool(closed)])
}

// ---------------------------------------------------------------------------
// Native extensions (delegated to extlib.rs)
// ---------------------------------------------------------------------------

pub(crate) fn load_extension(args: &[NykVal]) -> Res {
    let path = text_arg(args, 0, "path")?;
    let (ext_lib, exports) = extlib::load_from_path(Path::new(&path))?;
    let mut fn_map = Table::default();
    let mut fn_ids = Vec::with_capacity(exports.len());
    for (name, ext_fn_id) in exports {
        let local_idx = fn_ids.len();
        fn_ids.push(ext_fn_id);
        let _ = fn_map.set(
            NykVal::string(name.as_bytes()),
            NykVal::int(local_idx as i64),
        );
    }
    let id = next_lib_id();
    LIBRARIES.with_borrow_mut(|libs| {
        libs.insert(id, LoadedLibrary::Ext { ext_lib, fn_ids });
    });
    Ok(vec![NykVal::int(id as i64), table_of(fn_map)])
}

pub(crate) fn ext_call(args: &[NykVal]) -> Res {
    let lib_id = int_arg(args, 0, "extension")? as u64;
    let fn_idx = int_arg(args, 1, "function")? as usize;
    let ext_fn_id = LIBRARIES.with_borrow(|libs| {
        let lib = libs
            .get(&lib_id)
            .ok_or_else(|| "native extension is closed".to_string())?;
        let LoadedLibrary::Ext { fn_ids, .. } = lib else {
            return Err("invalid extension function".to_string());
        };
        fn_ids
            .get(fn_idx)
            .copied()
            .ok_or_else(|| "invalid extension function".to_string())
    })?;
    extlib::call_ext(ext_fn_id, &args[2..])
}

pub(crate) fn target(_args: &[NykVal]) -> Res {
    let os = std::env::consts::OS;
    let name = if cfg!(all(target_os = "linux", target_env = "musl")) {
        format!("{}-{}-musl", std::env::consts::ARCH, os)
    } else {
        format!("{}-{}", std::env::consts::ARCH, os)
    };
    Ok(vec![NykVal::string(name.as_bytes())])
}

// ---------------------------------------------------------------------------
// Bounds-Checked C-Memory Helpers (+ explicit Unsafe raw-pointer variants)
// ---------------------------------------------------------------------------

fn ptr_arg_usize(args: &[NykVal], index: usize, name: &str) -> Result<usize, String> {
    let raw = int_arg(args, index, name)?;
    usize::try_from(raw).map_err(|_| format!("invalid {} pointer address {}", name, raw))
}

pub(crate) fn alloc(args: &[NykVal]) -> Res {
    let size = int_arg(args, 0, "size")?;
    if size <= 0 || size > 64 * 1024 * 1024 {
        return Err("ffi.alloc size must be between 1 and 67108864 bytes".to_string());
    }
    let len = size as usize;
    let mut buf = vec![0u8; len].into_boxed_slice();
    let addr = buf.as_mut_ptr() as usize;
    let _ = Box::into_raw(buf);
    ALLOCS.with_borrow_mut(|allocs| {
        allocs.insert(addr, AllocEntry { len });
    });
    Ok(vec![NykVal::int(addr as i64)])
}

pub(crate) fn free(args: &[NykVal]) -> Res {
    let addr = ptr_arg_usize(args, 0, "ptr")?;
    if addr == 0 {
        return Ok(vec![NykVal::NIL]);
    }
    let entry = ALLOCS
        .with_borrow_mut(|allocs| allocs.remove(&addr))
        .ok_or_else(|| format!("invalid or already freed pointer 0x{:x}", addr))?;
    // SAFETY: `addr` was produced by `Box::into_raw` with length `entry.len`.
    unsafe {
        let slice = std::ptr::slice_from_raw_parts_mut(addr as *mut u8, entry.len);
        drop(Box::from_raw(slice));
    }
    Ok(vec![NykVal::NIL])
}

/// Checks that `[addr + offset, addr + offset + size)` lies completely inside a
/// live `ffi.alloc` allocation.
fn check_ptr_range(addr: usize, offset: usize, size: usize) -> Result<*mut u8, String> {
    if addr == 0 {
        return Err("null pointer dereference".to_string());
    }
    let target = addr
        .checked_add(offset)
        .ok_or_else(|| "pointer offset overflow".to_string())?;
    let end = target
        .checked_add(size)
        .ok_or_else(|| "pointer size overflow".to_string())?;
    ALLOCS.with_borrow(|allocs| {
        let Some((&base, entry)) = allocs.range(..=addr).next_back() else {
            return Err(format!(
                "FFI memory access to unowned, freed, or foreign pointer 0x{:x}",
                addr
            ));
        };
        let alloc_end = base.saturating_add(entry.len);
        if addr >= alloc_end {
            return Err(format!(
                "FFI memory access to unowned, freed, or foreign pointer 0x{:x}",
                addr
            ));
        }
        if end > alloc_end {
            return Err("FFI memory access out of bounds".to_string());
        }
        Ok(target as *mut u8)
    })
}

fn check_unchecked_ptr(addr: usize, offset: usize) -> Result<*mut u8, String> {
    if addr == 0 {
        return Err("null pointer dereference".to_string());
    }
    let target = addr
        .checked_add(offset)
        .ok_or_else(|| "pointer offset overflow".to_string())?;
    Ok(target as *mut u8)
}

unsafe fn read_typed_ptr(
    ptr: *const u8,
    ty: FfiType,
    checked_cstr: bool,
) -> Result<NykVal, String> {
    // SAFETY: caller guarantees `[ptr, ptr + ty.byte_size())` is readable.
    unsafe {
        let val = match ty {
            FfiType::Bool => NykVal::bool(ptr.read_unaligned() != 0),
            FfiType::I8 => NykVal::int(i64::from(ptr.cast::<i8>().read_unaligned())),
            FfiType::U8 => NykVal::int(i64::from(ptr.read_unaligned())),
            FfiType::I16 => NykVal::int(i64::from(ptr.cast::<i16>().read_unaligned())),
            FfiType::U16 => NykVal::int(i64::from(ptr.cast::<u16>().read_unaligned())),
            FfiType::I32 => NykVal::int(i64::from(ptr.cast::<i32>().read_unaligned())),
            FfiType::U32 => NykVal::int(i64::from(ptr.cast::<u32>().read_unaligned())),
            FfiType::I64 | FfiType::ISize => NykVal::int(ptr.cast::<i64>().read_unaligned()),
            FfiType::U64 | FfiType::USize => bigint::unsigned(ptr.cast::<u64>().read_unaligned()),
            FfiType::F32 => NykVal::float(f64::from(ptr.cast::<f32>().read_unaligned())),
            FfiType::F64 => NykVal::float(ptr.cast::<f64>().read_unaligned()),
            FfiType::Ptr => {
                let p = ptr.cast::<usize>().read_unaligned();
                if p == 0 {
                    NykVal::NIL
                } else {
                    NykVal::int(p as i64)
                }
            }
            FfiType::CStr => {
                let cptr = ptr.cast::<*const c_char>().read_unaligned();
                if cptr.is_null() {
                    NykVal::NIL
                } else if checked_cstr {
                    return read_cstring_checked(cptr as usize, 65536).map(|b| text(&b));
                } else {
                    text(CStr::from_ptr(cptr).to_bytes())
                }
            }
            FfiType::Void => unreachable!(),
        };
        Ok(val)
    }
}

fn read_impl(args: &[NykVal], checked: bool) -> Res {
    let addr = ptr_arg_usize(args, 0, "ptr")?;
    let ty_str = String::from_utf8_lossy(str_arg(args, 1, "type")?);
    let ty = FfiType::parse(&ty_str)?;
    let offset = opt_int_arg(args, 2, "offset", 0)?;
    if offset < 0 {
        return Err("offset must be non-negative".to_string());
    }
    let size = ty.byte_size()?;
    let ptr = if checked {
        check_ptr_range(addr, offset as usize, size)?
    } else {
        check_unchecked_ptr(addr, offset as usize)?
    };
    // SAFETY: when `checked` is true, `[ptr, ptr + size)` lies within a live
    // allocation in `ALLOCS`; `read_unsafe` is explicit caller opt-in.
    let val = unsafe { read_typed_ptr(ptr, ty, checked)? };
    Ok(vec![val])
}

pub(crate) fn read(args: &[NykVal]) -> Res {
    read_impl(args, true)
}

pub(crate) fn read_unsafe(args: &[NykVal]) -> Res {
    read_impl(args, false)
}

fn write_impl(args: &[NykVal], checked: bool) -> Res {
    let addr = ptr_arg_usize(args, 0, "ptr")?;
    let ty_str = String::from_utf8_lossy(str_arg(args, 1, "type")?);
    let ty = FfiType::parse(&ty_str)?;
    let val = *args
        .get(2)
        .ok_or_else(|| "value must be provided".to_string())?;
    let offset = opt_int_arg(args, 3, "offset", 0)?;
    if offset < 0 {
        return Err("offset must be non-negative".to_string());
    }
    let size = ty.byte_size()?;
    let ptr = if checked {
        check_ptr_range(addr, offset as usize, size)?
    } else {
        check_unchecked_ptr(addr, offset as usize)?
    };
    // SAFETY: when `checked` is true, `[ptr, ptr + size)` lies within a live
    // allocation in `ALLOCS`; `write_unsafe` is explicit caller opt-in.
    unsafe {
        match ty {
            FfiType::Bool => ptr.write_unaligned(u8::from(val.is_truthy())),
            FfiType::I8 => ptr
                .cast::<i8>()
                .write_unaligned(val_to_i64(val, "i8")? as i8),
            FfiType::U8 => ptr.write_unaligned(val_to_i64(val, "u8")? as u8),
            FfiType::I16 => ptr
                .cast::<i16>()
                .write_unaligned(val_to_i64(val, "i16")? as i16),
            FfiType::U16 => ptr
                .cast::<u16>()
                .write_unaligned(val_to_i64(val, "u16")? as u16),
            FfiType::I32 => ptr
                .cast::<i32>()
                .write_unaligned(val_to_i64(val, "i32")? as i32),
            FfiType::U32 => ptr
                .cast::<u32>()
                .write_unaligned(val_to_i64(val, "u32")? as u32),
            FfiType::I64 | FfiType::ISize => {
                ptr.cast::<i64>().write_unaligned(val_to_i64(val, "i64")?)
            }
            FfiType::U64 | FfiType::USize => {
                ptr.cast::<u64>().write_unaligned(val_to_u64(val, "u64")?)
            }
            FfiType::F32 => ptr
                .cast::<f32>()
                .write_unaligned(val_to_f64(val, "f32")? as f32),
            FfiType::F64 => ptr.cast::<f64>().write_unaligned(val_to_f64(val, "f64")?),
            FfiType::Ptr => {
                let p = match val.tag {
                    TAG_NIL => 0usize,
                    TAG_INT => usize::try_from(val.raw)
                        .map_err(|_| format!("invalid pointer address {}", val.raw))?,
                    _ => {
                        return Err(format!("expected pointer or nil, got {}", val.type_name()));
                    }
                };
                ptr.cast::<usize>().write_unaligned(p);
            }
            FfiType::CStr | FfiType::Void => {
                return Err(format!("cannot write '{}' directly to raw memory", ty_str));
            }
        }
    }
    Ok(vec![NykVal::NIL])
}

pub(crate) fn write(args: &[NykVal]) -> Res {
    write_impl(args, true)
}

pub(crate) fn write_unsafe(args: &[NykVal]) -> Res {
    write_impl(args, false)
}

fn read_cstring_checked(addr: usize, max_len: usize) -> Result<Vec<u8>, String> {
    let remaining = ALLOCS.with_borrow(|allocs| {
        let Some((&base, entry)) = allocs.range(..=addr).next_back() else {
            return Err(format!(
                "FFI readCString on unowned, freed, or foreign pointer 0x{:x}",
                addr
            ));
        };
        let alloc_end = base.saturating_add(entry.len);
        if addr >= alloc_end {
            return Err(format!(
                "FFI readCString on unowned, freed, or foreign pointer 0x{:x}",
                addr
            ));
        }
        Ok(alloc_end - addr)
    })?;

    let limit = max_len.min(remaining);
    let ptr = addr as *const u8;
    let mut bytes = Vec::new();
    let mut found_nul = false;
    for i in 0..limit {
        // SAFETY: `i < remaining <= alloc_end - addr` inside a live `ALLOCS` entry.
        let b = unsafe { *ptr.add(i) };
        if b == 0 {
            found_nul = true;
            break;
        }
        bytes.push(b);
    }
    if !found_nul && limit == remaining && remaining < max_len {
        return Err("FFI C string read out of bounds (missing NUL terminator)".to_string());
    }
    Ok(bytes)
}

fn read_cstring_impl(args: &[NykVal], checked: bool) -> Res {
    let addr = match args.first().copied() {
        None => return Ok(vec![NykVal::NIL]),
        Some(v) if v.tag == TAG_NIL => return Ok(vec![NykVal::NIL]),
        Some(v) if v.tag == TAG_INT && v.raw == 0 => return Ok(vec![NykVal::NIL]),
        Some(v) if v.tag == TAG_INT => {
            usize::try_from(v.raw).map_err(|_| format!("invalid ptr address {}", v.raw))?
        }
        Some(v) => {
            return Err(format!(
                "ptr must be an integer or nil, got {}",
                v.type_name()
            ));
        }
    };
    let max_len = opt_int_arg(args, 1, "maxLen", 65536)?.max(0) as usize;
    if checked {
        Ok(vec![text(&read_cstring_checked(addr, max_len)?)])
    } else {
        let ptr = addr as *const u8;
        let mut bytes = Vec::new();
        for i in 0..max_len {
            // SAFETY: `readCStringUnsafe` is explicit caller opt-in to read raw memory.
            let b = unsafe { *ptr.add(i) };
            if b == 0 {
                break;
            }
            bytes.push(b);
        }
        Ok(vec![text(&bytes)])
    }
}

pub(crate) fn read_cstring(args: &[NykVal]) -> Res {
    read_cstring_impl(args, true)
}

pub(crate) fn read_cstring_unsafe(args: &[NykVal]) -> Res {
    read_cstring_impl(args, false)
}

pub(crate) fn sizeof(args: &[NykVal]) -> Res {
    let ty_str = String::from_utf8_lossy(str_arg(args, 0, "type")?);
    let size = FfiType::parse(&ty_str)?.byte_size()?;
    Ok(vec![NykVal::int(size as i64)])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::{array, set_field};

    fn s(text: &str) -> NykVal {
        NykVal::string(text.as_bytes())
    }

    #[test]
    fn sizeof_and_target_match_platform() {
        assert_eq!(sizeof(&[s("i8")]).unwrap(), [NykVal::int(1)]);
        assert_eq!(sizeof(&[s("i32")]).unwrap(), [NykVal::int(4)]);
        assert_eq!(sizeof(&[s("f64")]).unwrap(), [NykVal::int(8)]);
        assert_eq!(
            sizeof(&[s("ptr")]).unwrap(),
            [NykVal::int(std::mem::size_of::<usize>() as i64)]
        );
        assert!(sizeof(&[s("void")]).unwrap_err().contains("no byte size"));
        assert!(
            sizeof(&[s("nope")])
                .unwrap_err()
                .contains("unknown FFI type")
        );

        let t = target(&[]).unwrap()[0];
        let t_str = std::str::from_utf8(bytes_of(t).unwrap()).unwrap();
        assert!(t_str.contains('-'), "unexpected target: {}", t_str);
    }

    #[test]
    fn alloc_read_write_bounds_cstring_and_double_free() {
        let ptr = alloc(&[NykVal::int(16)]).unwrap()[0];
        write(&[ptr, s("i32"), NykVal::int(-12345), NykVal::int(4)]).unwrap();
        assert_eq!(
            read(&[ptr, s("i32"), NykVal::int(4)]).unwrap(),
            [NykVal::int(-12345)]
        );

        // BigInt u64 round trip (> i64::MAX)
        let big = bigint::unsigned(u64::MAX - 5);
        write(&[ptr, s("u64"), big, NykVal::int(8)]).unwrap();
        let got = read(&[ptr, s("u64"), NykVal::int(8)]).unwrap()[0];
        assert_eq!(
            String::from_utf8(crate::to_text(got)).unwrap(),
            (u64::MAX - 5).to_string()
        );

        // Interior pointer access and out-of-bounds rejection
        let interior = NykVal::int(ptr.raw + 8);
        assert!(
            read(&[interior, s("i64"), NykVal::int(4)])
                .unwrap_err()
                .contains("out of bounds")
        );
        assert!(read(&[NykVal::int(ptr.raw + 16), s("u8")]).is_err());
        assert!(read(&[NykVal::int(0x1234), s("u8")]).is_err());

        // C string read and missing-NUL out-of-bounds rejection
        write(&[ptr, s("u8"), NykVal::int(b'h' as i64), NykVal::int(0)]).unwrap();
        write(&[ptr, s("u8"), NykVal::int(b'i' as i64), NykVal::int(1)]).unwrap();
        write(&[ptr, s("u8"), NykVal::int(0), NykVal::int(2)]).unwrap();
        assert_eq!(bytes_of(read_cstring(&[ptr]).unwrap()[0]), Some(&b"hi"[..]));
        assert_eq!(read_cstring(&[NykVal::NIL]).unwrap(), [NykVal::NIL]);
        assert_eq!(read_cstring(&[NykVal::int(0)]).unwrap(), [NykVal::NIL]);

        write(&[ptr, s("u8"), NykVal::int(b'A' as i64), NykVal::int(14)]).unwrap();
        write(&[ptr, s("u8"), NykVal::int(b'B' as i64), NykVal::int(15)]).unwrap();
        assert!(
            read_cstring(&[NykVal::int(ptr.raw + 14), NykVal::int(64)])
                .unwrap_err()
                .contains("out of bounds")
        );

        // Unsafe read/write/readCString on raw stack memory
        let mut raw_i32: i32 = 0;
        let raw_ptr = NykVal::int(&raw mut raw_i32 as usize as i64);
        write_unsafe(&[raw_ptr, s("i32"), NykVal::int(9876)]).unwrap();
        assert_eq!(
            read_unsafe(&[raw_ptr, s("i32")]).unwrap(),
            [NykVal::int(9876)]
        );
        assert_eq!(raw_i32, 9876);
        let raw_cstr = c"raw";
        assert_eq!(
            bytes_of(
                read_cstring_unsafe(&[NykVal::int(raw_cstr.as_ptr() as usize as i64)]).unwrap()[0]
            ),
            Some(&b"raw"[..])
        );

        // Free, double-free, and post-free rejection
        free(&[ptr]).unwrap();
        assert!(free(&[ptr]).unwrap_err().contains("already freed"));
        assert!(read(&[ptr, s("u8")]).is_err());
        assert!(write(&[ptr, s("u8"), NykVal::int(1)]).is_err());
        assert!(read_cstring(&[ptr]).is_err());
    }

    #[cfg(any(unix, all(windows, target_arch = "x86_64")))]
    #[test]
    fn open_calls_standard_c_functions_and_closes() {
        let mut strlen_sig = Table::default();
        set_field(&mut strlen_sig, c"args", array(vec![s("string")]));
        set_field(&mut strlen_sig, c"returns", s("usize"));

        let mut abs_sig = Table::default();
        set_field(&mut abs_sig, c"args", array(vec![s("i32")]));
        set_field(&mut abs_sig, c"returns", s("i32"));

        let mut ldexp_sig = Table::default();
        set_field(&mut ldexp_sig, c"args", array(vec![s("f64"), s("i32")]));
        set_field(&mut ldexp_sig, c"returns", s("f64"));

        let mut sigs = Table::default();
        set_field(&mut sigs, c"strlen", table_of(strlen_sig));
        set_field(&mut sigs, c"abs", table_of(abs_sig));
        set_field(&mut sigs, c"ldexp", table_of(ldexp_sig));

        #[cfg(unix)]
        let path = NykVal::NIL;
        #[cfg(windows)]
        let path = s("msvcrt.dll");

        let opened = open(&[path, table_of(sigs)]).unwrap();
        let lib_id = opened[0];
        // SAFETY: `open` returned a table of symbol indices.
        let sym_map = unsafe { &*(opened[1].raw as usize as *const Table) };
        let strlen_idx = sym_map.get(NykVal::static_str(c"strlen"));
        let abs_idx = sym_map.get(NykVal::static_str(c"abs"));
        let ldexp_idx = sym_map.get(NykVal::static_str(c"ldexp"));

        assert_eq!(
            call(&[lib_id, strlen_idx, s("hello ffi")]).unwrap(),
            [NykVal::int(9)],
        );
        assert_eq!(
            call(&[lib_id, abs_idx, NykVal::int(-99)]).unwrap(),
            [NykVal::int(99)],
        );
        assert_eq!(
            call(&[lib_id, ldexp_idx, NykVal::float(0.75), NykVal::int(4)]).unwrap(),
            [NykVal::float(12.0)],
        );

        assert_eq!(close(&[lib_id]).unwrap(), [NykVal::bool(true)]);
        assert_eq!(close(&[lib_id]).unwrap(), [NykVal::bool(false)]);
        assert!(
            call(&[lib_id, abs_idx, NykVal::int(1)])
                .unwrap_err()
                .contains("closed")
        );
    }
}
