//! The runtime prelude of an emitted module: the `%NykVal` type, the small
//! helpers that are always defined in the IR (and inline), and the runtime
//! functions, either defined here as a self-contained fallback or declared
//! for an external runtime to provide.
//!
//! # Runtime ABI
//!
//! The helpers (`__nyk_mk_*`, `__nyk_truthy`, arithmetic, comparisons,
//! `print`) are internal to the module, so they take and return `%NykVal`
//! by value. The runtime functions listed in [`EXTERN_DECLS`] cross into
//! another compilation unit (`crates/nyk_rt` in extern mode), where a
//! 16-byte struct by value is not portable: the Windows x64 C ABI passes
//! and returns it through a hidden pointer, while LLVM would split the
//! aggregate into registers. Those functions therefore follow this
//! convention, in both modes so that the call sites are the same:
//!
//! - a value argument is two scalars, `i8 zeroext` tag and `i64` raw bits
//!   (`u8` and `i64` in Rust);
//! - a value result is written through a `ptr` out-parameter, which comes
//!   first, and the function returns `void`;
//! - an argument list is a `ptr` to a `[N x %NykVal]` array in memory, laid
//!   out per the module's `target datalayout` (`#[repr(C)]` in Rust).
//!
//! # Calls and multiple values
//!
//! Every function the compiler generates has the same signature,
//! `i32 @f(ptr %env, ptr %args, i32 %argc)`, so that a direct call, a call
//! through `__nyk_call_dyn` and a call made by the runtime look alike
//! whatever the number of arguments or results:
//!
//! - the arguments are `%argc` values in the `[N x %NykVal]` array at
//!   `%args` (null when there are none). The callee reads its `k`th
//!   parameter as nil when `k >= %argc`, ignores the surplus, and reads `...`
//!   as the values from `%args[nparams]` on. The array belongs to the caller
//!   and outlives the call;
//! - the function returns the number of results `n`, and the results are in
//!   the runtime's *return area*: `n` values at the pointer
//!   `__nyk_ret_buf(n)` gives (`__nyk_ret_buf(0)` is the current one). A
//!   callee reserves room for its results and stores them as its last act,
//!   and the caller reads them before it calls anything that returns results
//!   itself or that grows the area, padding with nil or dropping the extra
//!   as its context wants. A call that is the last in an argument list or
//!   table constructor, or in a `return`, keeps all its results: they are
//!   copied into the new list straight away. The generated code also copies
//!   the arguments of such a call to the stack (with `llvm.stacksave`, as
//!   their number is not known at compile time);
//! - `__nyk_call_dyn(tag, raw, argc, argv)` follows the same convention for
//!   anything that is not a generated function: it returns the number of
//!   results, which are in the return area. `__nyk_call_owned` is the same
//!   for a call whose only argument is a table written in the call, so that
//!   the callee may keep it.
//!
//! A function that returns without values (a bare `return`, or the end of the
//! function) returns one nil, as the VM's bytecode does.
//!
//! # Deferred calls
//!
//! The runtime keeps the calls that `defer` puts off. `__nyk_defer_block()`
//! enters a block that has some, `__nyk_defer(n, vals, more_n, more)` adds one
//! (the function and its arguments, in two arrays so that the results of a
//! call can be the second), and `__nyk_run_defers()` runs a block's own when it
//! exits. A `return f()` hands its values to
//! `__nyk_defer_hold(depth, n, vals, more_n, more)` first, and the
//! `__nyk_run_defers` of the block `depth` levels out returns their number and
//! leaves them in the return area. The runtime runs what an error skips.
//!
//! # Closures
//!
//! A function value (tag 6) points to a closure object, an array of
//! pointers: the function's code, then one cell per captured variable. A
//! cell is a heap `%NykVal` shared by every closure that captures the
//! variable and by the function that declared it. The generated code reads
//! the code pointer of a closure object to call it, and passes the object
//! as the callee's hidden first parameter `%env`; it reads and writes cells
//! of its own locals directly, and upvalues only through `__nyk_upval_*`.
//! A function that captures nothing has a static object `@<fn>.closure`.
//!
//! # Garbage collection
//!
//! The external runtime frees what the program no longer refers to. It finds
//! the values in use on the machine stack and in registers by itself (see
//! `crates/nyk_rt/src/gc.rs`), from the address that `main` passes
//! `__nyk_gc_init` down, so the generated code only has to keep a value's raw
//! bits whole, and to read the return area before it allocates or calls.

use std::fmt::Write;

use crate::compiler::llvm::types::format_llvm_cstring;

/// Where the runtime functions come from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RuntimeMode {
    /// Defined in the module as stubs (plus a working `..`, `#` on strings
    /// and errors), so `lli` and `clang` can run it on its own.
    #[default]
    Builtin,
    /// Only declared; the program is linked against `libnyk_rt.a`.
    Extern,
}

/// Runtime error messages the inlined helpers raise through `__nyk_error`,
/// as `(symbol, message)`. The texts are the register VM's (src/vm/ops.rs).
const ERROR_MESSAGES: &[(&str, &str)] = &[
    ("@.err_number", "expected number"),
    ("@.err_integer", "expected integer"),
    ("@.err_float_to_int", "cannot convert float to integer"),
    ("@.err_div_zero", "division by zero"),
    ("@.err_mod_zero", "modulo by zero"),
    ("@.err_unary_minus", "unary minus expects a number"),
    ("@.err_len", "len expects string, table or buffer"),
    ("@.err_for_step_zero", "numeric for step cannot be zero"),
];

/// The function that names the version of the ABI between the generated code
/// and `libnyk_rt`. `main` calls it, so a program does not link with the
/// library of another version instead of misbehaving when it runs.
///
/// Raise the number, here and in `crates/nyk_rt/src/lib.rs`, with every change
/// that makes the two sides incompatible: a runtime function added, removed
/// or changed, but also another value, closure or return area layout.
pub const ABI_SYMBOL: &str = "__nyk_abi_6";

/// The runtime functions, as an external runtime must provide them (see the
/// ABI notes above). [`BUILTIN_RUNTIME`] defines the same signatures.
pub const EXTERN_DECLS: &str = r#"; Runtime functions, provided by libnyk_rt (crates/nyk_rt)
declare void @__nyk_error(ptr) noreturn cold
declare void @__nyk_global_get(ptr, ptr)
declare void @__nyk_global_set(ptr, i8 zeroext, i64)
declare void @__nyk_upval_get(ptr, ptr, i32)
declare void @__nyk_upval_set(ptr, i32, i8 zeroext, i64)
declare ptr @__nyk_upval_cell(ptr, i32)
declare ptr @__nyk_cell_new(i8 zeroext, i64)
declare void @__nyk_import_get(ptr, ptr, ptr)
declare void @__nyk_table_new(ptr, i32, i32)
declare void @__nyk_table_get(ptr, i8 zeroext, i64, i8 zeroext, i64)
declare void @__nyk_table_set(i8 zeroext, i64, i8 zeroext, i64, i8 zeroext, i64)
declare void @__nyk_field_get(ptr, i8 zeroext, i64, ptr, ptr)
declare void @__nyk_field_set(i8 zeroext, i64, ptr, ptr, i8 zeroext, i64)
declare void @__nyk_table_append(i8 zeroext, i64, i8 zeroext, i64)
declare void @__nyk_concat(ptr, i8 zeroext, i64, i8 zeroext, i64)
declare void @__nyk_len(ptr, i8 zeroext, i64)
declare i32 @__nyk_str_same(ptr, ptr)
declare i32 @__nyk_str_cmp(ptr, ptr)
declare void @__nyk_closure(ptr, ptr, i32, ptr)
declare ptr @__nyk_ret_buf(i32)
declare i32 @__nyk_call_dyn(i8 zeroext, i64, i32, ptr)
declare i32 @__nyk_call_owned(i8 zeroext, i64, i32, ptr)
declare i32 @__nyk_tfor_step(ptr, ptr, ptr, i32)
declare void @__nyk_module(ptr, ptr)
declare void @__nyk_module_path(ptr, i32, ptr)
declare void @__nyk_native_module(ptr, ptr, ptr, ptr, i64)
declare void @__nyk_init_net()
declare void @__nyk_init_http()
declare void @__nyk_print_val(i8 zeroext, i64)
declare void @__nyk_asset(ptr, ptr, i64)
declare void @__nyk_arith_mm(ptr, i32, i8 zeroext, i64, i8 zeroext, i64)
declare i32 @__nyk_compare_mm(i32, i8 zeroext, i64, i8 zeroext, i64)
declare void @__nyk_bigint(ptr, ptr, ptr)
declare void @__nyk_finish()
declare void @__nyk_gc_init(ptr)
declare void @__nyk_defer_block()
declare void @__nyk_defer(i32, ptr, i32, ptr)
declare void @__nyk_defer_hold(i32, i32, ptr, i32, ptr)
declare i32 @__nyk_run_defers()
declare void @__nyk_abi_6()

"#;

/// Reading and writing `t.name` where the runtime has tables. A table starts
/// with its entries (`Fields` in crates/nyk_rt/src/fields.rs): a pointer to
/// them, their number and, at byte 32, whether the table is frozen. An entry is
/// a key and a value that is never nil. `site` is a variable of the place in
/// the program that reads or writes the field: the position it last found it at.
/// If the key there is `name` itself, the field exists, so no metamethod has a
/// say in it; anything else is the runtime's to do, which updates `site`.
const FIELD_HELPERS: &str = r#"; Fields of tables, at the position they were last found at
%NykEntry = type { %NykVal, %NykVal }

define internal %NykVal @__nyk_get_field_slow(i8 zeroext %tag, i64 %raw, ptr %name, ptr %site) noinline {
  %out = alloca %NykVal
  call void @__nyk_field_get(ptr %out, i8 zeroext %tag, i64 %raw, ptr %name, ptr %site)
  %v = load %NykVal, ptr %out
  ret %NykVal %v
}

; The entry of table `raw` that holds `name`, or null when `t` is no table or
; its entry at the remembered position is another one.
define internal ptr @__nyk_field_entry(i8 %tag, i64 %raw, ptr %name, ptr %site) alwaysinline {
entry:
  %is_table = icmp eq i8 %tag, 5
  br i1 %is_table, label %table, label %miss, !prof !0
table:
  %t = inttoptr i64 %raw to ptr
  %len_p = getelementptr inbounds i8, ptr %t, i64 8
  %len = load i32, ptr %len_p
  %pos = load i32, ptr %site
  %in = icmp ult i32 %pos, %len
  br i1 %in, label %compare, label %miss, !prof !0
compare:
  %entries = load ptr, ptr %t
  %i = zext i32 %pos to i64
  %e = getelementptr inbounds %NykEntry, ptr %entries, i64 %i
  %k_tag = load i8, ptr %e
  %k_p = getelementptr inbounds i8, ptr %e, i64 8
  %k = load ptr, ptr %k_p
  %is_str = icmp eq i8 %k_tag, 4
  %is_name = icmp eq ptr %k, %name
  %hit = and i1 %is_str, %is_name
  br i1 %hit, label %found, label %miss, !prof !0
found:
  ret ptr %e
miss:
  ret ptr null
}

define internal %NykVal @__nyk_get_field(%NykVal %t, ptr %name, ptr %site) alwaysinline {
entry:
  %tag = extractvalue %NykVal %t, 0
  %raw = extractvalue %NykVal %t, 1
  %e = call ptr @__nyk_field_entry(i8 %tag, i64 %raw, ptr %name, ptr %site)
  %hit = icmp ne ptr %e, null
  br i1 %hit, label %fast, label %slow, !prof !0
fast:
  %v_p = getelementptr inbounds i8, ptr %e, i64 16
  %fv = load %NykVal, ptr %v_p
  br label %done
slow:
  %sv = call %NykVal @__nyk_get_field_slow(i8 zeroext %tag, i64 %raw, ptr %name, ptr %site)
  br label %done
done:
  %v = phi %NykVal [ %fv, %fast ], [ %sv, %slow ]
  ret %NykVal %v
}

define internal void @__nyk_set_field(%NykVal %t, ptr %name, ptr %site, %NykVal %v) alwaysinline {
entry:
  %tag = extractvalue %NykVal %t, 0
  %raw = extractvalue %NykVal %t, 1
  %v_tag = extractvalue %NykVal %v, 0
  %v_raw = extractvalue %NykVal %v, 1
  %e = call ptr @__nyk_field_entry(i8 %tag, i64 %raw, ptr %name, ptr %site)
  %hit = icmp ne ptr %e, null
  br i1 %hit, label %writable, label %slow, !prof !0
writable:
  %t_p = inttoptr i64 %raw to ptr
  %frozen_p = getelementptr inbounds i8, ptr %t_p, i64 32
  %frozen = load i8, ptr %frozen_p
  %thawed = icmp eq i8 %frozen, 0
  %kept = icmp ne i8 %v_tag, 0
  %plain = and i1 %thawed, %kept
  br i1 %plain, label %fast, label %slow, !prof !0
fast:
  %v_p = getelementptr inbounds i8, ptr %e, i64 16
  store %NykVal %v, ptr %v_p
  ret void
slow:
  call void @__nyk_field_set(i8 zeroext %tag, i64 %raw, ptr %name, ptr %site, i8 zeroext %v_tag, i64 %v_raw)
  ret void
}

!0 = !{!"branch_weights", i32 1000, i32 1}

"#;

/// The built-in fallback runtime, with the signatures of [`EXTERN_DECLS`].
const BUILTIN_RUNTIME: &str = r#"; Built-in fallback runtime implementations (self-contained for lli/clang)

; Raises a runtime error: prints `msg` to stderr and exits with status 1,
; as the VM does. `exit` rather than `abort` flushes what `print` buffered,
; and does not look like a crash of `lli` itself (which reports SIGABRT as
; an LLVM bug with a stack dump).
@.fmt_error = private unnamed_addr constant [19 x i8] c"runtime error: %s\0A\00"

define internal void @__nyk_error(ptr %msg) noreturn cold {
  call void @__nyk_unwind_defers()
  call i32 @fflush(ptr null)
  call i32 (i32, ptr, ...) @dprintf(i32 2, ptr @.fmt_error, ptr %msg)
  call void @exit(i32 1)
  unreachable
}

define internal void @__nyk_global_get(ptr %out, ptr %name) {
  store %NykVal zeroinitializer, ptr %out
  ret void
}

define internal void @__nyk_global_set(ptr %name, i8 zeroext %tag, i64 %raw) {
  ret void
}

; A new cell (a heap value) holding the given value.
define internal ptr @__nyk_cell_new(i8 zeroext %tag, i64 %raw) {
  %c = call ptr @malloc(i64 16)
  %v0 = insertvalue %NykVal zeroinitializer, i8 %tag, 0
  %v = insertvalue %NykVal %v0, i64 %raw, 1
  store %NykVal %v, ptr %c
  ret ptr %c
}

; The cell of upvalue `idx` of the closure `env`: word `idx + 1` of it.
define internal ptr @__nyk_upval_cell(ptr %env, i32 %idx) {
  %i = zext i32 %idx to i64
  %word = add i64 %i, 1
  %gep = getelementptr inbounds ptr, ptr %env, i64 %word
  %c = load ptr, ptr %gep
  ret ptr %c
}

define internal void @__nyk_upval_get(ptr %out, ptr %env, i32 %idx) {
  %c = call ptr @__nyk_upval_cell(ptr %env, i32 %idx)
  %v = load %NykVal, ptr %c
  store %NykVal %v, ptr %out
  ret void
}

define internal void @__nyk_upval_set(ptr %env, i32 %idx, i8 zeroext %tag, i64 %raw) {
  %c = call ptr @__nyk_upval_cell(ptr %env, i32 %idx)
  %v0 = insertvalue %NykVal zeroinitializer, i8 %tag, 0
  %v = insertvalue %NykVal %v0, i64 %raw, 1
  store %NykVal %v, ptr %c
  ret void
}

define internal void @__nyk_import_get(ptr %out, ptr %mod, ptr %field) {
  store %NykVal zeroinitializer, ptr %out
  ret void
}

; Tables are stubs here: a hash table is not worth writing in IR, so real
; tables exist only with libnyk_rt (--runtime=extern). Reads give nil and
; writes do nothing, but each table gets its own allocation so that two
; tables are not equal.
define internal void @__nyk_table_new(ptr %out, i32 %arr, i32 %map) {
  %p = call ptr @malloc(i64 16)
  %addr = ptrtoint ptr %p to i64
  %s0 = insertvalue %NykVal { i8 5, i64 0 }, i64 %addr, 1
  store %NykVal %s0, ptr %out
  ret void
}

define internal void @__nyk_table_get(ptr %out, i8 zeroext %t_tag, i64 %t_raw, i8 zeroext %k_tag, i64 %k_raw) {
  store %NykVal zeroinitializer, ptr %out
  ret void
}

define internal void @__nyk_table_set(i8 zeroext %t_tag, i64 %t_raw, i8 zeroext %k_tag, i64 %k_raw, i8 zeroext %v_tag, i64 %v_raw) {
  ret void
}

define internal void @__nyk_field_get(ptr %out, i8 zeroext %t_tag, i64 %t_raw, ptr %name, ptr %site) {
  store %NykVal zeroinitializer, ptr %out
  ret void
}

define internal void @__nyk_field_set(i8 zeroext %t_tag, i64 %t_raw, ptr %name, ptr %site, i8 zeroext %v_tag, i64 %v_raw) {
  ret void
}

define internal void @__nyk_table_append(i8 zeroext %t_tag, i64 %t_raw, i8 zeroext %v_tag, i64 %v_raw) {
  ret void
}

; A value as a NUL-terminated string, for `..`: numbers are formatted like
; `print` does, a table is "table" and a function "function". Results are
; malloc'd and never freed (this fallback has no collector).
define internal ptr @__nyk_tostr(i8 %tag, i64 %raw) {
  switch i8 %tag, label %s_fn [
    i8 0, label %s_nil
    i8 1, label %s_bool
    i8 2, label %s_int
    i8 3, label %s_float
    i8 4, label %s_str
    i8 5, label %s_table
  ]
s_nil:
  ret ptr @.fmt_nil
s_bool:
  %b = icmp ne i64 %raw, 0
  %bs = select i1 %b, ptr @.fmt_true, ptr @.fmt_false
  ret ptr %bs
s_int:
  %ibuf = call ptr @malloc(i64 24)
  call i32 (ptr, i64, ptr, ...) @snprintf(ptr %ibuf, i64 24, ptr @.fmt_int, i64 %raw)
  ret ptr %ibuf
s_float:
  %f = bitcast i64 %raw to double
  %fbuf = call ptr @malloc(i64 32)
  call i32 (ptr, i64, ptr, ...) @snprintf(ptr %fbuf, i64 32, ptr @.fmt_float, double %f)
  ret ptr %fbuf
s_str:
  %p = inttoptr i64 %raw to ptr
  ret ptr %p
s_table:
  ret ptr @.str_table
s_fn:
  ret ptr @.str_function
}

define internal void @__nyk_concat(ptr %out, i8 zeroext %a_tag, i64 %a_raw, i8 zeroext %b_tag, i64 %b_raw) {
  %sa = call ptr @__nyk_tostr(i8 %a_tag, i64 %a_raw)
  %sb = call ptr @__nyk_tostr(i8 %b_tag, i64 %b_raw)
  %la = call i64 @strlen(ptr %sa)
  %lb = call i64 @strlen(ptr %sb)
  %len = add i64 %la, %lb
  %size = add i64 %len, 1
  %buf = call ptr @malloc(i64 %size)
  call void @llvm.memcpy.p0.p0.i64(ptr %buf, ptr %sa, i64 %la, i1 false)
  %tail = getelementptr inbounds i8, ptr %buf, i64 %la
  call void @llvm.memcpy.p0.p0.i64(ptr %tail, ptr %sb, i64 %lb, i1 false)
  %end = getelementptr inbounds i8, ptr %buf, i64 %len
  store i8 0, ptr %end
  %r = call %NykVal @__nyk_mk_str(ptr %buf)
  store %NykVal %r, ptr %out
  ret void
}

; Strings end at their first NUL here: their length is only stored for
; libnyk_rt.
define internal i32 @__nyk_str_same(ptr %a, ptr %b) alwaysinline {
  %c = call i32 @strcmp(ptr %a, ptr %b)
  %eq = icmp eq i32 %c, 0
  %r = zext i1 %eq to i32
  ret i32 %r
}

define internal i32 @__nyk_str_cmp(ptr %a, ptr %b) alwaysinline {
  %c = call i32 @strcmp(ptr %a, ptr %b)
  ret i32 %c
}

; `#v`: the byte length of a string, 0 for a (stub) table.
define internal void @__nyk_len(ptr %out, i8 zeroext %tag, i64 %raw) {
  switch i8 %tag, label %bad [
    i8 4, label %str
    i8 5, label %table
  ]
str:
  %p = inttoptr i64 %raw to ptr
  %n = call i64 @strlen(ptr %p)
  %rs = call %NykVal @__nyk_mk_int(i64 %n)
  store %NykVal %rs, ptr %out
  ret void
table:
  store %NykVal { i8 2, i64 0 }, ptr %out
  ret void
bad:
  call void @__nyk_error(ptr @.err_len)
  unreachable
}

; A closure object: `fn_ptr` followed by the `ncaps` cells at `caps`.
define internal void @__nyk_closure(ptr %out, ptr %fn_ptr, i32 %ncaps, ptr %caps) {
  %n = zext i32 %ncaps to i64
  %ptr_end = getelementptr ptr, ptr null, i64 1
  %ptr_size = ptrtoint ptr %ptr_end to i64
  %words = add i64 %n, 1
  %size = mul i64 %words, %ptr_size
  %obj = call ptr @malloc(i64 %size)
  store ptr %fn_ptr, ptr %obj
  %cells = getelementptr inbounds ptr, ptr %obj, i64 1
  %cap_bytes = mul i64 %n, %ptr_size
  call void @llvm.memcpy.p0.p0.i64(ptr %cells, ptr %caps, i64 %cap_bytes, i1 false)
  %addr = ptrtoint ptr %obj to i64
  %s0 = insertvalue %NykVal { i8 6, i64 0 }, i64 %addr, 1
  store %NykVal %s0, ptr %out
  ret void
}

; Calling something that is not a generated function: no builtins here, so
; it does nothing and returns no results.
define internal i32 @__nyk_call_dyn(i8 zeroext %tag, i64 %raw, i32 %argc, ptr %argv) {
  ret i32 0
}

define internal i32 @__nyk_call_owned(i8 zeroext %tag, i64 %raw, i32 %argc, ptr %argv) {
  ret i32 0
}

; One step of a generic `for` whose iterator is not a generated function:
; no tables or builtins here, so the loop ends at once.
define internal i32 @__nyk_tfor_step(ptr %base, ptr %state, ptr %ctrl, i32 %retc) {
  ret i32 0
}

; Modules are registered for `require` by libnyk_rt only; a program of
; several modules needs --runtime=extern.
define internal void @__nyk_module(ptr %name, ptr %closure) {
  ret void
}

define internal void @__nyk_module_path(ptr %path, i32 %root, ptr %closure) {
  ret void
}

; Native packages are loaded by libnyk_rt only.
define internal void @__nyk_native_module(ptr %name, ptr %package, ptr %file, ptr %data, i64 %len) {
  ret void
}

; Opt-in bundled stdlib native initializers are provided by libnyk_rt only.
define internal void @__nyk_init_net() {
  ret void
}

define internal void @__nyk_init_http() {
  ret void
}

; Integer literals are 64-bit here, so the generated code has none for this.
define internal void @__nyk_bigint(ptr %out, ptr %cache, ptr %digits) {
  store %NykVal zeroinitializer, ptr %out
  ret void
}

; Prints one value; the inlined `print` does the work here (libnyk_rt
; formats floats like the VM instead of with `%g`).
define internal void @__nyk_print_val(i8 zeroext %tag, i64 %raw) {
  %v0 = insertvalue %NykVal undef, i8 %tag, 0
  %v = insertvalue %NykVal %v0, i64 %raw, 1
  call void @__nyk_print_one_inline(%NykVal %v)
  ret void
}

; Embedded assets are read by libnyk_rt only (`fs.read` and friends).
define internal void @__nyk_asset(ptr %name, ptr %data, i64 %len) {
  ret void
}

; Metatables and big integers exist in libnyk_rt only. So an operator on a
; table is an error, two tables are equal only when they are the same table,
; and an integer result that does not fit in 64 bits wraps.
define internal void @__nyk_arith_mm(ptr %out, i32 %op, i8 zeroext %a_tag, i64 %a_raw, i8 zeroext %b_tag, i64 %b_raw) {
  %a0 = insertvalue %NykVal zeroinitializer, i8 %a_tag, 0
  %a = insertvalue %NykVal %a0, i64 %a_raw, 1
  %b0 = insertvalue %NykVal zeroinitializer, i8 %b_tag, 0
  %b = insertvalue %NykVal %b0, i64 %b_raw, 1
  %bits = icmp uge i32 %op, 8
  br i1 %bits, label %bit_op, label %arith
arith:
  %ai = icmp eq i8 %a_tag, 2
  %bi = icmp eq i8 %b_tag, 2
  %ints = and i1 %ai, %bi
  br i1 %ints, label %int_op, label %bad
bad:
  %unm = icmp eq i32 %op, 5
  %msg = select i1 %unm, ptr @.err_unary_minus, ptr @.err_number
  call void @__nyk_error(ptr %msg)
  unreachable
int_op:
  switch i32 %op, label %do_neg [
    i32 0, label %do_add
    i32 1, label %do_sub
    i32 2, label %do_mul
    i32 4, label %do_pow
  ]
do_add:
  %add = add i64 %a_raw, %b_raw
  br label %done
do_sub:
  %sub = sub i64 %a_raw, %b_raw
  br label %done
do_mul:
  %mul = mul i64 %a_raw, %b_raw
  br label %done
do_pow:
  %pow = call i64 @__nyk_ipow_wrap(i64 %a_raw, i64 %b_raw)
  br label %done
do_neg:
  ; Unary minus and `// -1`, of the smallest integer.
  %neg = sub i64 0, %a_raw
  br label %done
bit_op:
  %x = call i64 @__nyk_as_i64(%NykVal %a)
  %y = call i64 @__nyk_as_i64(%NykVal %b)
  switch i32 %op, label %do_not [
    i32 8, label %do_and
    i32 9, label %do_or
    i32 10, label %do_xor
    i32 11, label %do_shl
    i32 12, label %do_shr
    i32 13, label %do_lshl
    i32 14, label %do_lshr
  ]
do_and:
  %and = and i64 %x, %y
  br label %done
do_or:
  %or = or i64 %x, %y
  br label %done
do_xor:
  %xor = xor i64 %x, %y
  br label %done
do_shl:
  %shl = call i64 @__nyk_shift_wrap(i64 %x, i64 %y)
  br label %done
do_shr:
  %back = sub i64 0, %y
  %shr = call i64 @__nyk_shift_wrap(i64 %x, i64 %back)
  br label %done
do_lshl:
  %lshl = call i64 @__nyk_shl_i64(i64 %x, i64 %y)
  br label %done
do_lshr:
  %lshr = call i64 @__nyk_lshr_i64(i64 %x, i64 %y)
  br label %done
do_not:
  %not = xor i64 %x, -1
  br label %done
done:
  %res = phi i64 [ %add, %do_add ], [ %sub, %do_sub ], [ %mul, %do_mul ], [ %pow, %do_pow ], [ %neg, %do_neg ], [ %and, %do_and ], [ %or, %do_or ], [ %xor, %do_xor ], [ %shl, %do_shl ], [ %shr, %do_shr ], [ %lshl, %do_lshl ], [ %lshr, %do_lshr ], [ %not, %do_not ]
  %v = call %NykVal @__nyk_mk_int(i64 %res)
  store %NykVal %v, ptr %out
  ret void
}

; `x << n`, or `x >> -n` for a negative `n`.
define internal i64 @__nyk_shift_wrap(i64 %x, i64 %n) {
  %is_neg = icmp slt i64 %n, 0
  %nb = sub i64 0, %n
  %left = call i64 @__nyk_shl_i64(i64 %x, i64 %n)
  %right = call i64 @__nyk_ashr_i64(i64 %x, i64 %nb)
  %r = select i1 %is_neg, i64 %right, i64 %left
  ret i64 %r
}

; base ^ exp for a non-negative integer exponent, by squaring (wrapping).
define internal i64 @__nyk_ipow_wrap(i64 %base, i64 %exp) {
entry:
  br label %loop
loop:
  %acc = phi i64 [ 1, %entry ], [ %acc2, %step ]
  %b = phi i64 [ %base, %entry ], [ %b2, %step ]
  %e = phi i64 [ %exp, %entry ], [ %e2, %step ]
  %done = icmp eq i64 %e, 0
  br i1 %done, label %exit, label %step
step:
  %bit = and i64 %e, 1
  %odd = icmp ne i64 %bit, 0
  %m = mul i64 %acc, %b
  %acc2 = select i1 %odd, i64 %m, i64 %acc
  %b2 = mul i64 %b, %b
  %e2 = lshr i64 %e, 1
  br label %loop
exit:
  ret i64 %acc
}

define internal i32 @__nyk_compare_mm(i32 %op, i8 zeroext %a_tag, i64 %a_raw, i8 zeroext %b_tag, i64 %b_raw) {
  %eq = icmp eq i32 %op, 0
  br i1 %eq, label %unequal, label %order
unequal:
  ret i32 0
order:
  ; Large integers are compared with floats as floats here.
  %a0 = insertvalue %NykVal zeroinitializer, i8 %a_tag, 0
  %a = insertvalue %NykVal %a0, i64 %a_raw, 1
  %b0 = insertvalue %NykVal zeroinitializer, i8 %b_tag, 0
  %b = insertvalue %NykVal %b0, i64 %b_raw, 1
  %fa = call double @__nyk_as_f64(%NykVal %a)
  %fb = call double @__nyk_as_f64(%NykVal %b)
  %lt = fcmp olt double %fa, %fb
  %le = fcmp ole double %fa, %fb
  %strict = icmp eq i32 %op, 1
  %holds = select i1 %strict, i1 %lt, i1 %le
  %r = zext i1 %holds to i32
  ret i32 %r
}

; Called once the main chunk returns. Tasks exist in libnyk_rt only, so
; there is nothing left to run.
define internal void @__nyk_finish() {
  ret void
}

define internal void @__nyk_abi_6() {
  ret void
}

; Deferred calls: a list, newest first, of entries that hold the next entry,
; whether they are a call (rather than the start of a block), their number of
; values and the values.
%NykDefer = type { ptr, i32, i32, [0 x %NykVal] }
@__nyk_defers = internal global ptr null

define internal ptr @__nyk_defer_entry(ptr %next, i32 %is_call, i32 %n, ptr %vals, i32 %more_n, ptr %more) {
entry:
  %count = add i32 %n, %more_n
  %end = getelementptr %NykDefer, ptr null, i64 0, i32 3, i32 %count
  %size = ptrtoint ptr %end to i64
  %e = call ptr @malloc(i64 %size)
  store ptr %next, ptr %e
  %call_p = getelementptr %NykDefer, ptr %e, i64 0, i32 1
  store i32 %is_call, ptr %call_p
  %count_p = getelementptr %NykDefer, ptr %e, i64 0, i32 2
  store i32 %count, ptr %count_p
  br label %loop
loop:
  %i = phi i32 [ 0, %entry ], [ %i1, %copy ]
  %go = icmp ult i32 %i, %count
  br i1 %go, label %pick, label %done
pick:
  %fixed = icmp ult i32 %i, %n
  %base = select i1 %fixed, ptr %vals, ptr %more
  %rest = sub i32 %i, %n
  %at = select i1 %fixed, i32 %i, i32 %rest
  br label %copy
copy:
  %src = getelementptr %NykVal, ptr %base, i32 %at
  %v = load %NykVal, ptr %src
  %dst = getelementptr %NykDefer, ptr %e, i64 0, i32 3, i32 %i
  store %NykVal %v, ptr %dst
  %i1 = add i32 %i, 1
  br label %loop
done:
  ret ptr %e
}

define internal void @__nyk_defer_block() {
  %next = load ptr, ptr @__nyk_defers
  %e = call ptr @__nyk_defer_entry(ptr %next, i32 0, i32 0, ptr null, i32 0, ptr null)
  store ptr %e, ptr @__nyk_defers
  ret void
}

@.err_defer = private unnamed_addr constant [42 x i8] c"attempt to defer a call to a non-function\00"

define internal void @__nyk_defer(i32 %n, ptr %vals, i32 %more_n, ptr %more) {
  %next = load ptr, ptr @__nyk_defers
  %e = call ptr @__nyk_defer_entry(ptr %next, i32 1, i32 %n, ptr %vals, i32 %more_n, ptr %more)
  %f_p = getelementptr %NykDefer, ptr %e, i64 0, i32 3, i64 0
  %tag = load i8, ptr %f_p
  %is_fn = icmp eq i8 %tag, 6
  %is_print = icmp eq i8 %tag, 7
  %ok = or i1 %is_fn, %is_print
  br i1 %ok, label %push, label %bad
bad:
  call void @__nyk_error(ptr @.err_defer)
  unreachable
push:
  store ptr %e, ptr @__nyk_defers
  ret void
}

define internal void @__nyk_defer_hold(i32 %depth, i32 %n, ptr %vals, i32 %more_n, ptr %more) {
entry:
  br label %loop
loop:
  %link = phi ptr [ @__nyk_defers, %entry ], [ %e, %skip ]
  %left = phi i32 [ %depth, %entry ], [ %left1, %skip ]
  %e = load ptr, ptr %link
  %none = icmp eq ptr %e, null
  br i1 %none, label %done, label %look
look:
  %call_p = getelementptr %NykDefer, ptr %e, i64 0, i32 1
  %is_call = load i32, ptr %call_p
  %is_block = icmp eq i32 %is_call, 0
  %last = icmp eq i32 %left, 0
  %found = and i1 %is_block, %last
  br i1 %found, label %hold, label %skip
skip:
  %step = zext i1 %is_block to i32
  %left1 = sub i32 %left, %step
  br label %loop
hold:
  %next = load ptr, ptr %e
  %new = call ptr @__nyk_defer_entry(ptr %next, i32 0, i32 %n, ptr %vals, i32 %more_n, ptr %more)
  store ptr %new, ptr %link
  br label %done
done:
  ret void
}

define internal i32 @__nyk_run_defers() {
entry:
  br label %loop
loop:
  %e = load ptr, ptr @__nyk_defers
  %none = icmp eq ptr %e, null
  br i1 %none, label %empty, label %pop
empty:
  ret i32 0
pop:
  %next = load ptr, ptr %e
  store ptr %next, ptr @__nyk_defers
  %call_p = getelementptr %NykDefer, ptr %e, i64 0, i32 1
  %is_call = load i32, ptr %call_p
  %count_p = getelementptr %NykDefer, ptr %e, i64 0, i32 2
  %count = load i32, ptr %count_p
  %vals = getelementptr %NykDefer, ptr %e, i64 0, i32 3
  %is_block = icmp eq i32 %is_call, 0
  br i1 %is_block, label %held, label %run
run:
  %f = load %NykVal, ptr %vals
  %tag = extractvalue %NykVal %f, 0
  %raw = extractvalue %NykVal %f, 1
  %argv = getelementptr %NykVal, ptr %vals, i64 1
  %argc = sub i32 %count, 1
  %is_print = icmp eq i8 %tag, 7
  br i1 %is_print, label %show, label %invoke
show:
  call void @__nyk_print_list(ptr %argv, i32 %argc)
  br label %loop
invoke:
  %env = inttoptr i64 %raw to ptr
  %code = load ptr, ptr %env
  %ignored = call i32 %code(ptr %env, ptr %argv, i32 %argc)
  br label %loop
held:
  %area = call ptr @__nyk_ret_buf(i32 %count)
  %val_end = getelementptr %NykVal, ptr null, i64 1
  %val_size = ptrtoint ptr %val_end to i64
  %count_z = zext i32 %count to i64
  %bytes = mul i64 %count_z, %val_size
  call void @llvm.memcpy.p0.p0.i64(ptr %area, ptr %vals, i64 %bytes, i1 false)
  ret i32 %count
}

; Runs every pending deferred call when an error ends the program. One that
; fails comes back here for the rest, and its error is the one reported.
define internal void @__nyk_unwind_defers() {
entry:
  br label %loop
loop:
  %e = load ptr, ptr @__nyk_defers
  %none = icmp eq ptr %e, null
  br i1 %none, label %done, label %run
run:
  %n = call i32 @__nyk_run_defers()
  br label %loop
done:
  ret void
}

; Nothing is collected here; what the functions above allocate is never freed.
define internal void @__nyk_gc_init(ptr %stack_base) {
  ret void
}

; The return area (see "Calls and multiple values"): room for at least `n`
; values, growing and keeping what it holds.
@__nyk_ret_area = internal global ptr null
@__nyk_ret_cap = internal global i64 0

define internal ptr @__nyk_ret_buf(i32 %n) {
  %need = zext i32 %n to i64
  %cap = load i64, ptr @__nyk_ret_cap
  %grow = icmp ugt i64 %need, %cap
  br i1 %grow, label %grow_bb, label %done
grow_bb:
  %big = icmp ugt i64 %need, 16
  %newcap = select i1 %big, i64 %need, i64 16
  %old = load ptr, ptr @__nyk_ret_area
  %val_end = getelementptr %NykVal, ptr null, i64 1
  %val_size = ptrtoint ptr %val_end to i64
  %bytes = mul i64 %newcap, %val_size
  %new = call ptr @realloc(ptr %old, i64 %bytes)
  store ptr %new, ptr @__nyk_ret_area
  store i64 %newcap, ptr @__nyk_ret_cap
  br label %done
done:
  %p = load ptr, ptr @__nyk_ret_area
  ret ptr %p
}

"#;

/// Emits the `%NykVal` type, the libc and intrinsic declarations, the
/// runtime functions for `mode` and the inlined helpers.
pub fn emit_runtime_prelude(out: &mut String, mode: RuntimeMode) {
    out.push_str(
        r#"%NykVal = type { i8, i64 }

declare i32 @printf(ptr, ...)
declare i32 @dprintf(i32, ptr, ...)
declare i32 @fflush(ptr)
declare i32 @snprintf(ptr, i64, ptr, ...)
declare i32 @strcmp(ptr, ptr)
declare i64 @strlen(ptr)
declare ptr @malloc(i64)
declare ptr @realloc(ptr, i64)
declare void @llvm.memcpy.p0.p0.i64(ptr, ptr, i64, i1)
declare void @llvm.memmove.p0.p0.i64(ptr, ptr, i64, i1)
declare ptr @llvm.stacksave.p0()
declare void @llvm.stackrestore.p0(ptr)
declare void @exit(i32) noreturn
declare double @llvm.fabs.f64(double)
declare double @llvm.floor.f64(double)
declare double @llvm.pow.f64(double, double)
declare i64 @llvm.fptosi.sat.i64.f64(double)
declare { i64, i1 } @llvm.sadd.with.overflow.i64(i64, i64)
declare { i64, i1 } @llvm.ssub.with.overflow.i64(i64, i64)
declare { i64, i1 } @llvm.smul.with.overflow.i64(i64, i64)

"#,
    );
    for (sym, msg) in ERROR_MESSAGES {
        let (escaped, len) = format_llvm_cstring(msg);
        let _ = writeln!(
            out,
            "{} = private unnamed_addr constant [{} x i8] {}",
            sym, len, escaped
        );
    }
    out.push('\n');
    out.push_str(match mode {
        RuntimeMode::Builtin => BUILTIN_RUNTIME,
        RuntimeMode::Extern => EXTERN_DECLS,
    });
    if mode == RuntimeMode::Extern {
        out.push_str(FIELD_HELPERS);
    }
    // `print` writes each value with `__nyk_print_one`: inline with printf
    // for the built-in runtime, through libnyk_rt otherwise, which formats
    // every value (floats, functions, buffers) as the VM does.
    out.push_str(match mode {
        RuntimeMode::Builtin => {
            "define internal void @__nyk_print_one(%NykVal %v) alwaysinline {\n  \
             call void @__nyk_print_one_inline(%NykVal %v)\n  ret void\n}\n\n"
        }
        RuntimeMode::Extern => {
            "define internal void @__nyk_print_one(%NykVal %v) alwaysinline {\n  \
             %tag = extractvalue %NykVal %v, 0\n  %raw = extractvalue %NykVal %v, 1\n  \
             call void @__nyk_print_val(i8 zeroext %tag, i64 %raw)\n  ret void\n}\n\n"
        }
    });
    out.push_str(
        r#"@.fmt_int = private unnamed_addr constant [5 x i8] c"%lld\00"
@.fmt_float = private unnamed_addr constant [3 x i8] c"%g\00"
@.fmt_str = private unnamed_addr constant [3 x i8] c"%s\00"
@.fmt_true = private unnamed_addr constant [5 x i8] c"true\00"
@.fmt_false = private unnamed_addr constant [6 x i8] c"false\00"
@.fmt_nil = private unnamed_addr constant [4 x i8] c"nil\00"
@.str_table = private unnamed_addr constant [6 x i8] c"table\00"
@.str_function = private unnamed_addr constant [9 x i8] c"function\00"
@.fmt_nl = private unnamed_addr constant [2 x i8] c"\0A\00"
@.fmt_sp = private unnamed_addr constant [2 x i8] c"\09\00"

define internal %NykVal @__nyk_mk_nil() alwaysinline {
  ret %NykVal zeroinitializer
}

define internal %NykVal @__nyk_mk_bool(i1 %b) alwaysinline {
  %ext = zext i1 %b to i64
  %s0 = insertvalue %NykVal { i8 1, i64 0 }, i64 %ext, 1
  ret %NykVal %s0
}

define internal %NykVal @__nyk_mk_int(i64 %v) alwaysinline {
  %s0 = insertvalue %NykVal { i8 2, i64 0 }, i64 %v, 1
  ret %NykVal %s0
}

define internal %NykVal @__nyk_mk_float(double %f) alwaysinline {
  %bits = bitcast double %f to i64
  %s0 = insertvalue %NykVal { i8 3, i64 0 }, i64 %bits, 1
  ret %NykVal %s0
}

define internal %NykVal @__nyk_mk_str(ptr %p) alwaysinline {
  %addr = ptrtoint ptr %p to i64
  %s0 = insertvalue %NykVal { i8 4, i64 0 }, i64 %addr, 1
  ret %NykVal %s0
}

define internal %NykVal @__nyk_mk_fn(ptr %p) alwaysinline {
  %addr = ptrtoint ptr %p to i64
  %s0 = insertvalue %NykVal { i8 6, i64 0 }, i64 %addr, 1
  ret %NykVal %s0
}

define internal i1 @__nyk_truthy(%NykVal %v) alwaysinline {
  %tag = extractvalue %NykVal %v, 0
  %is_nil = icmp eq i8 %tag, 0
  br i1 %is_nil, label %ret_false, label %check_bool
check_bool:
  %is_bool = icmp eq i8 %tag, 1
  br i1 %is_bool, label %chk_val, label %ret_true
chk_val:
  %raw = extractvalue %NykVal %v, 1
  %nz = icmp ne i64 %raw, 0
  ret i1 %nz
ret_false:
  ret i1 false
ret_true:
  ret i1 true
}

; Arithmetic follows the register VM (src/vm/ops.rs) on 64-bit integers:
; `//` and `%` round toward negative infinity, a zero divisor is an error,
; and shifts by 64 or more bits are defined. For a result that widens an
; integer beyond 64 bits, or with an operand that is not a 64-bit integer or a
; float, the inline helpers leave the work to __nyk_arith_mm.

define internal double @__nyk_as_f64(%NykVal %v) alwaysinline {
  %tag = extractvalue %NykVal %v, 0
  %raw = extractvalue %NykVal %v, 1
  switch i8 %tag, label %bad [
    i8 2, label %as_int
    i8 3, label %as_flt
  ]
as_flt:
  %f = bitcast i64 %raw to double
  ret double %f
as_int:
  %fi = sitofp i64 %raw to double
  ret double %fi
bad:
  call void @__nyk_error(ptr @.err_number)
  unreachable
}

; The integer operand of a bitwise operator: floats are truncated toward zero
; (saturating at the i64 range), like the VM; anything else is an error.
define internal i64 @__nyk_as_i64(%NykVal %v) alwaysinline {
  %tag = extractvalue %NykVal %v, 0
  %raw = extractvalue %NykVal %v, 1
  switch i8 %tag, label %bad [
    i8 2, label %as_int
    i8 3, label %as_flt
  ]
as_int:
  ret i64 %raw
as_flt:
  %f = bitcast i64 %raw to double
  %fabs = call double @llvm.fabs.f64(double %f)
  %finite = fcmp one double %fabs, 0x7FF0000000000000
  br i1 %finite, label %conv, label %not_finite
conv:
  %i = call i64 @llvm.fptosi.sat.i64.f64(double %f)
  ret i64 %i
not_finite:
  call void @__nyk_error(ptr @.err_float_to_int)
  unreachable
bad:
  call void @__nyk_error(ptr @.err_integer)
  unreachable
}

; What the inline helpers do not do themselves goes to __nyk_arith_mm and
; __nyk_compare_mm (crates/nyk_rt/src/lib.rs): metamethods of tables, big
; integers (tag 11), results that do not fit in 64 bits, and the errors for
; other operands. These calls stay out of line.
;
; Whether both are 64-bit integers or floats (tags 2 and 3).
define internal i1 @__nyk_both_num(%NykVal %a, %NykVal %b) alwaysinline {
  %ta = extractvalue %NykVal %a, 0
  %tb = extractvalue %NykVal %b, 0
  %oa = or i8 %ta, 1
  %ob = or i8 %tb, 1
  %an = icmp eq i8 %oa, 3
  %bn = icmp eq i8 %ob, 3
  %both = and i1 %an, %bn
  ret i1 %both
}

define internal i1 @__nyk_both_int(%NykVal %a, %NykVal %b) alwaysinline {
  %ta = extractvalue %NykVal %a, 0
  %tb = extractvalue %NykVal %b, 0
  %ai = icmp eq i8 %ta, 2
  %bi = icmp eq i8 %tb, 2
  %both = and i1 %ai, %bi
  ret i1 %both
}

; `op`: 0 `+`, 1 `-`, 2 `*`, 3 `/`, 4 `^`, 5 unary minus, 6 `//`, 7 `%`,
; 8 `&`, 9 `|`, 10 xor, 11 `<<`, 12 `>>`, 13 `<<<`, 14 `>>>`, 15 `~`. Numbered
; as in crates/nyk_rt/src/bigint.rs.
define internal %NykVal @__nyk_arith_slow(i32 %op, %NykVal %a, %NykVal %b) noinline cold {
  %out = alloca %NykVal
  %ta = extractvalue %NykVal %a, 0
  %ra = extractvalue %NykVal %a, 1
  %tb = extractvalue %NykVal %b, 0
  %rb = extractvalue %NykVal %b, 1
  call void @__nyk_arith_mm(ptr %out, i32 %op, i8 zeroext %ta, i64 %ra, i8 zeroext %tb, i64 %rb)
  %res = load %NykVal, ptr %out
  ret %NykVal %res
}

; `op`: 0 `==`, 1 `<`, 2 `<=`.
define internal i1 @__nyk_compare_slow(i32 %op, %NykVal %a, %NykVal %b) noinline cold {
  %ta = extractvalue %NykVal %a, 0
  %ra = extractvalue %NykVal %a, 1
  %tb = extractvalue %NykVal %b, 0
  %rb = extractvalue %NykVal %b, 1
  %r = call i32 @__nyk_compare_mm(i32 %op, i8 zeroext %ta, i64 %ra, i8 zeroext %tb, i64 %rb)
  %holds = icmp ne i32 %r, 0
  ret i1 %holds
}

define internal %NykVal @__nyk_add(%NykVal %a, %NykVal %b) alwaysinline {
  %ta = extractvalue %NykVal %a, 0
  %tb = extractvalue %NykVal %b, 0
  %ai = icmp eq i8 %ta, 2
  %bi = icmp eq i8 %tb, 2
  %both_int = and i1 %ai, %bi
  br i1 %both_int, label %int_path, label %flt_path
int_path:
  %va = extractvalue %NykVal %a, 1
  %vb = extractvalue %NykVal %b, 1
  %pair = call { i64, i1 } @llvm.sadd.with.overflow.i64(i64 %va, i64 %vb)
  %sum = extractvalue { i64, i1 } %pair, 0
  %over = extractvalue { i64, i1 } %pair, 1
  br i1 %over, label %slow_path, label %fits
fits:
  %ri = call %NykVal @__nyk_mk_int(i64 %sum)
  ret %NykVal %ri
flt_path:
  %num = call i1 @__nyk_both_num(%NykVal %a, %NykVal %b)
  br i1 %num, label %num_path, label %slow_path
slow_path:
  %mr = call %NykVal @__nyk_arith_slow(i32 0, %NykVal %a, %NykVal %b)
  ret %NykVal %mr
num_path:
  %fa = call double @__nyk_as_f64(%NykVal %a)
  %fb = call double @__nyk_as_f64(%NykVal %b)
  %fsum = fadd double %fa, %fb
  %rf = call %NykVal @__nyk_mk_float(double %fsum)
  ret %NykVal %rf
}

define internal %NykVal @__nyk_sub(%NykVal %a, %NykVal %b) alwaysinline {
  %ta = extractvalue %NykVal %a, 0
  %tb = extractvalue %NykVal %b, 0
  %ai = icmp eq i8 %ta, 2
  %bi = icmp eq i8 %tb, 2
  %both_int = and i1 %ai, %bi
  br i1 %both_int, label %int_path, label %flt_path
int_path:
  %va = extractvalue %NykVal %a, 1
  %vb = extractvalue %NykVal %b, 1
  %pair = call { i64, i1 } @llvm.ssub.with.overflow.i64(i64 %va, i64 %vb)
  %diff = extractvalue { i64, i1 } %pair, 0
  %over = extractvalue { i64, i1 } %pair, 1
  br i1 %over, label %slow_path, label %fits
fits:
  %ri = call %NykVal @__nyk_mk_int(i64 %diff)
  ret %NykVal %ri
flt_path:
  %num = call i1 @__nyk_both_num(%NykVal %a, %NykVal %b)
  br i1 %num, label %num_path, label %slow_path
slow_path:
  %mr = call %NykVal @__nyk_arith_slow(i32 1, %NykVal %a, %NykVal %b)
  ret %NykVal %mr
num_path:
  %fa = call double @__nyk_as_f64(%NykVal %a)
  %fb = call double @__nyk_as_f64(%NykVal %b)
  %fdiff = fsub double %fa, %fb
  %rf = call %NykVal @__nyk_mk_float(double %fdiff)
  ret %NykVal %rf
}

define internal %NykVal @__nyk_mul(%NykVal %a, %NykVal %b) alwaysinline {
  %ta = extractvalue %NykVal %a, 0
  %tb = extractvalue %NykVal %b, 0
  %ai = icmp eq i8 %ta, 2
  %bi = icmp eq i8 %tb, 2
  %both_int = and i1 %ai, %bi
  br i1 %both_int, label %int_path, label %flt_path
int_path:
  %va = extractvalue %NykVal %a, 1
  %vb = extractvalue %NykVal %b, 1
  %pair = call { i64, i1 } @llvm.smul.with.overflow.i64(i64 %va, i64 %vb)
  %prod = extractvalue { i64, i1 } %pair, 0
  %over = extractvalue { i64, i1 } %pair, 1
  br i1 %over, label %slow_path, label %fits
fits:
  %ri = call %NykVal @__nyk_mk_int(i64 %prod)
  ret %NykVal %ri
flt_path:
  %num = call i1 @__nyk_both_num(%NykVal %a, %NykVal %b)
  br i1 %num, label %num_path, label %slow_path
slow_path:
  %mr = call %NykVal @__nyk_arith_slow(i32 2, %NykVal %a, %NykVal %b)
  ret %NykVal %mr
num_path:
  %fa = call double @__nyk_as_f64(%NykVal %a)
  %fb = call double @__nyk_as_f64(%NykVal %b)
  %fprod = fmul double %fa, %fb
  %rf = call %NykVal @__nyk_mk_float(double %fprod)
  ret %NykVal %rf
}

; `/` is always floating point and follows IEEE 754: dividing by zero gives
; an infinity or NaN, not an error.
define internal %NykVal @__nyk_div(%NykVal %a, %NykVal %b) alwaysinline {
  %num = call i1 @__nyk_both_num(%NykVal %a, %NykVal %b)
  br i1 %num, label %num_path, label %slow_path
slow_path:
  %mr = call %NykVal @__nyk_arith_slow(i32 3, %NykVal %a, %NykVal %b)
  ret %NykVal %mr
num_path:
  %fa = call double @__nyk_as_f64(%NykVal %a)
  %fb = call double @__nyk_as_f64(%NykVal %b)
  %q = fdiv double %fa, %fb
  %rf = call %NykVal @__nyk_mk_float(double %q)
  ret %NykVal %rf
}

; Floor division: the quotient rounded toward negative infinity.
define internal %NykVal @__nyk_idiv(%NykVal %a, %NykVal %b) alwaysinline {
  %ta = extractvalue %NykVal %a, 0
  %tb = extractvalue %NykVal %b, 0
  %ai = icmp eq i8 %ta, 2
  %bi = icmp eq i8 %tb, 2
  %both_int = and i1 %ai, %bi
  br i1 %both_int, label %int_path, label %flt_path
int_path:
  %va = extractvalue %NykVal %a, 1
  %vb = extractvalue %NykVal %b, 1
  %is_zero = icmp eq i64 %vb, 0
  br i1 %is_zero, label %by_zero, label %nonzero
nonzero:
  ; sdiv is undefined for INT64_MIN / -1, so `a // -1` negates instead.
  %is_m1 = icmp eq i64 %vb, -1
  br i1 %is_m1, label %by_m1, label %int_div
by_m1:
  %is_min = icmp eq i64 %va, -9223372036854775808
  br i1 %is_min, label %slow_path, label %negate
negate:
  %neg = sub i64 0, %va
  %rn = call %NykVal @__nyk_mk_int(i64 %neg)
  ret %NykVal %rn
int_div:
  %q = sdiv i64 %va, %vb
  %r = srem i64 %va, %vb
  ; sdiv truncates; step down when the remainder and divisor differ in sign.
  %r_nz = icmp ne i64 %r, 0
  %signs = xor i64 %r, %vb
  %signs_differ = icmp slt i64 %signs, 0
  %adjust = and i1 %r_nz, %signs_differ
  %adjust64 = zext i1 %adjust to i64
  %fq = sub i64 %q, %adjust64
  %ri = call %NykVal @__nyk_mk_int(i64 %fq)
  ret %NykVal %ri
flt_path:
  %num = call i1 @__nyk_both_num(%NykVal %a, %NykVal %b)
  br i1 %num, label %num_path, label %slow_path
slow_path:
  %mr = call %NykVal @__nyk_arith_slow(i32 6, %NykVal %a, %NykVal %b)
  ret %NykVal %mr
num_path:
  %fa = call double @__nyk_as_f64(%NykVal %a)
  %fb = call double @__nyk_as_f64(%NykVal %b)
  %f_zero = fcmp oeq double %fb, 0.0
  br i1 %f_zero, label %by_zero, label %flt_div
flt_div:
  %fq0 = fdiv double %fa, %fb
  %ffq = call double @llvm.floor.f64(double %fq0)
  %rf = call %NykVal @__nyk_mk_float(double %ffq)
  ret %NykVal %rf
by_zero:
  call void @__nyk_error(ptr @.err_div_zero)
  unreachable
}

; Floor modulo: a % b == a - (a // b) * b, so the result has the sign of b.
define internal %NykVal @__nyk_mod(%NykVal %a, %NykVal %b) alwaysinline {
  %ta = extractvalue %NykVal %a, 0
  %tb = extractvalue %NykVal %b, 0
  %ai = icmp eq i8 %ta, 2
  %bi = icmp eq i8 %tb, 2
  %both_int = and i1 %ai, %bi
  br i1 %both_int, label %int_path, label %flt_path
int_path:
  %va = extractvalue %NykVal %a, 1
  %vb = extractvalue %NykVal %b, 1
  %is_zero = icmp eq i64 %vb, 0
  br i1 %is_zero, label %by_zero, label %nonzero
nonzero:
  ; srem is undefined for INT64_MIN % -1; anything % -1 is 0.
  %is_m1 = icmp eq i64 %vb, -1
  br i1 %is_m1, label %by_m1, label %int_mod
by_m1:
  ret %NykVal { i8 2, i64 0 }
int_mod:
  %r = srem i64 %va, %vb
  %r_nz = icmp ne i64 %r, 0
  %signs = xor i64 %r, %vb
  %signs_differ = icmp slt i64 %signs, 0
  %adjust = and i1 %r_nz, %signs_differ
  %rb = add i64 %r, %vb
  %fr = select i1 %adjust, i64 %rb, i64 %r
  %ri = call %NykVal @__nyk_mk_int(i64 %fr)
  ret %NykVal %ri
flt_path:
  %num = call i1 @__nyk_both_num(%NykVal %a, %NykVal %b)
  br i1 %num, label %num_path, label %slow_path
slow_path:
  %mr = call %NykVal @__nyk_arith_slow(i32 7, %NykVal %a, %NykVal %b)
  ret %NykVal %mr
num_path:
  %fa = call double @__nyk_as_f64(%NykVal %a)
  %fb = call double @__nyk_as_f64(%NykVal %b)
  %f_zero = fcmp oeq double %fb, 0.0
  br i1 %f_zero, label %by_zero, label %flt_mod
flt_mod:
  %fq0 = fdiv double %fa, %fb
  %ffq = call double @llvm.floor.f64(double %fq0)
  %prod = fmul double %ffq, %fb
  %fr0 = fsub double %fa, %prod
  %rf = call %NykVal @__nyk_mk_float(double %fr0)
  ret %NykVal %rf
by_zero:
  call void @__nyk_error(ptr @.err_mod_zero)
  unreachable
}

; base ^ exp for a non-negative integer exponent, by squaring, and whether it
; does not fit in 64 bits.
define internal { i64, i1 } @__nyk_ipow(i64 %base, i64 %exp) {
entry:
  br label %loop
loop:
  %acc = phi i64 [ 1, %entry ], [ %acc2, %square ]
  %b = phi i64 [ %base, %entry ], [ %b2, %square ]
  %e = phi i64 [ %exp, %entry ], [ %e2, %square ]
  %bit = and i64 %e, 1
  %odd = icmp ne i64 %bit, 0
  %factor = select i1 %odd, i64 %b, i64 1
  %mp = call { i64, i1 } @llvm.smul.with.overflow.i64(i64 %acc, i64 %factor)
  %acc2 = extractvalue { i64, i1 } %mp, 0
  %mo = extractvalue { i64, i1 } %mp, 1
  br i1 %mo, label %over, label %next
next:
  %e2 = lshr i64 %e, 1
  %done = icmp eq i64 %e2, 0
  br i1 %done, label %exit, label %square
square:
  %sp = call { i64, i1 } @llvm.smul.with.overflow.i64(i64 %b, i64 %b)
  %b2 = extractvalue { i64, i1 } %sp, 0
  %so = extractvalue { i64, i1 } %sp, 1
  br i1 %so, label %over, label %loop
exit:
  %r = insertvalue { i64, i1 } zeroinitializer, i64 %acc2, 0
  ret { i64, i1 } %r
over:
  ret { i64, i1 } { i64 0, i1 true }
}

; An integer raised to a non-negative integer stays an integer; everything
; else is a float power.
define internal %NykVal @__nyk_pow(%NykVal %a, %NykVal %b) alwaysinline {
  %ta = extractvalue %NykVal %a, 0
  %tb = extractvalue %NykVal %b, 0
  %ai = icmp eq i8 %ta, 2
  %bi = icmp eq i8 %tb, 2
  %both_int = and i1 %ai, %bi
  br i1 %both_int, label %int_path, label %flt_path
int_path:
  %va = extractvalue %NykVal %a, 1
  %vb = extractvalue %NykVal %b, 1
  %exp_ok = icmp sge i64 %vb, 0
  br i1 %exp_ok, label %int_pow, label %flt_path
int_pow:
  %pair = call { i64, i1 } @__nyk_ipow(i64 %va, i64 %vb)
  %p = extractvalue { i64, i1 } %pair, 0
  %over = extractvalue { i64, i1 } %pair, 1
  br i1 %over, label %slow_path, label %fits
fits:
  %ri = call %NykVal @__nyk_mk_int(i64 %p)
  ret %NykVal %ri
flt_path:
  %num = call i1 @__nyk_both_num(%NykVal %a, %NykVal %b)
  br i1 %num, label %num_path, label %slow_path
slow_path:
  %mr = call %NykVal @__nyk_arith_slow(i32 4, %NykVal %a, %NykVal %b)
  ret %NykVal %mr
num_path:
  %fa = call double @__nyk_as_f64(%NykVal %a)
  %fb = call double @__nyk_as_f64(%NykVal %b)
  %fp = call double @llvm.pow.f64(double %fa, double %fb)
  %rf = call %NykVal @__nyk_mk_float(double %fp)
  ret %NykVal %rf
}

define internal %NykVal @__nyk_bitand(%NykVal %a, %NykVal %b) alwaysinline {
  %ints = call i1 @__nyk_both_int(%NykVal %a, %NykVal %b)
  br i1 %ints, label %int_path, label %slow_path
int_path:
  %va = extractvalue %NykVal %a, 1
  %vb = extractvalue %NykVal %b, 1
  %res = and i64 %va, %vb
  br label %fits
fits:
  %ri = call %NykVal @__nyk_mk_int(i64 %res)
  ret %NykVal %ri
slow_path:
  %mr = call %NykVal @__nyk_arith_slow(i32 8, %NykVal %a, %NykVal %b)
  ret %NykVal %mr
}

define internal %NykVal @__nyk_bitor(%NykVal %a, %NykVal %b) alwaysinline {
  %ints = call i1 @__nyk_both_int(%NykVal %a, %NykVal %b)
  br i1 %ints, label %int_path, label %slow_path
int_path:
  %va = extractvalue %NykVal %a, 1
  %vb = extractvalue %NykVal %b, 1
  %res = or i64 %va, %vb
  br label %fits
fits:
  %ri = call %NykVal @__nyk_mk_int(i64 %res)
  ret %NykVal %ri
slow_path:
  %mr = call %NykVal @__nyk_arith_slow(i32 9, %NykVal %a, %NykVal %b)
  ret %NykVal %mr
}

define internal %NykVal @__nyk_bitxor(%NykVal %a, %NykVal %b) alwaysinline {
  %ints = call i1 @__nyk_both_int(%NykVal %a, %NykVal %b)
  br i1 %ints, label %int_path, label %slow_path
int_path:
  %va = extractvalue %NykVal %a, 1
  %vb = extractvalue %NykVal %b, 1
  %res = xor i64 %va, %vb
  br label %fits
fits:
  %ri = call %NykVal @__nyk_mk_int(i64 %res)
  ret %NykVal %ri
slow_path:
  %mr = call %NykVal @__nyk_arith_slow(i32 10, %NykVal %a, %NykVal %b)
  ret %NykVal %mr
}

; LLVM shifts by >= 64 bits are poison. These count-checked forms give 0
; (or the sign for an arithmetic right shift) instead; a negative count, as
; an unsigned number, is >= 64 too.
define internal i64 @__nyk_shl_i64(i64 %a, i64 %n) alwaysinline {
  %big = icmp uge i64 %n, 64
  %m = and i64 %n, 63
  %s = shl i64 %a, %m
  %r = select i1 %big, i64 0, i64 %s
  ret i64 %r
}

define internal i64 @__nyk_ashr_i64(i64 %a, i64 %n) alwaysinline {
  %big = icmp uge i64 %n, 64
  %m = and i64 %n, 63
  %s = ashr i64 %a, %m
  %sign = ashr i64 %a, 63
  %r = select i1 %big, i64 %sign, i64 %s
  ret i64 %r
}

define internal i64 @__nyk_lshr_i64(i64 %a, i64 %n) alwaysinline {
  %big = icmp uge i64 %n, 64
  %m = and i64 %n, 63
  %s = lshr i64 %a, %m
  %r = select i1 %big, i64 0, i64 %s
  ret i64 %r
}

; `<<` keeps every bit, so it is done here only when none is lost. A negative
; count, which shifts the other way, is left to the slow path.
define internal %NykVal @__nyk_shl(%NykVal %a, %NykVal %b) alwaysinline {
  %ints = call i1 @__nyk_both_int(%NykVal %a, %NykVal %b)
  br i1 %ints, label %int_path, label %slow_path
int_path:
  %va = extractvalue %NykVal %a, 1
  %vb = extractvalue %NykVal %b, 1
  %small = icmp ult i64 %vb, 64
  br i1 %small, label %shift, label %slow_path
shift:
  %res = shl i64 %va, %vb
  %back = ashr i64 %res, %vb
  %same = icmp eq i64 %back, %va
  br i1 %same, label %fits, label %slow_path
fits:
  %ri = call %NykVal @__nyk_mk_int(i64 %res)
  ret %NykVal %ri
slow_path:
  %mr = call %NykVal @__nyk_arith_slow(i32 11, %NykVal %a, %NykVal %b)
  ret %NykVal %mr
}

define internal %NykVal @__nyk_shr(%NykVal %a, %NykVal %b) alwaysinline {
  %ints = call i1 @__nyk_both_int(%NykVal %a, %NykVal %b)
  br i1 %ints, label %int_path, label %slow_path
int_path:
  %va = extractvalue %NykVal %a, 1
  %vb = extractvalue %NykVal %b, 1
  %right = icmp sge i64 %vb, 0
  br i1 %right, label %shift, label %slow_path
shift:
  %res = call i64 @__nyk_ashr_i64(i64 %va, i64 %vb)
  br label %fits
fits:
  %ri = call %NykVal @__nyk_mk_int(i64 %res)
  ret %NykVal %ri
slow_path:
  %mr = call %NykVal @__nyk_arith_slow(i32 12, %NykVal %a, %NykVal %b)
  ret %NykVal %mr
}

; `<<<` and `>>>` are logical shifts on the 64-bit word: any count outside
; 0..63, negative included, gives 0. The result is unsigned, so one with the
; top bit set does not fit.
define internal %NykVal @__nyk_lshl(%NykVal %a, %NykVal %b) alwaysinline {
  %ints = call i1 @__nyk_both_int(%NykVal %a, %NykVal %b)
  br i1 %ints, label %int_path, label %slow_path
int_path:
  %va = extractvalue %NykVal %a, 1
  %vb = extractvalue %NykVal %b, 1
  %res = call i64 @__nyk_shl_i64(i64 %va, i64 %vb)
  %top = icmp slt i64 %res, 0
  br i1 %top, label %slow_path, label %fits
fits:
  %ri = call %NykVal @__nyk_mk_int(i64 %res)
  ret %NykVal %ri
slow_path:
  %mr = call %NykVal @__nyk_arith_slow(i32 13, %NykVal %a, %NykVal %b)
  ret %NykVal %mr
}

define internal %NykVal @__nyk_lshr(%NykVal %a, %NykVal %b) alwaysinline {
  %ints = call i1 @__nyk_both_int(%NykVal %a, %NykVal %b)
  br i1 %ints, label %int_path, label %slow_path
int_path:
  %va = extractvalue %NykVal %a, 1
  %vb = extractvalue %NykVal %b, 1
  %res = call i64 @__nyk_lshr_i64(i64 %va, i64 %vb)
  %top = icmp slt i64 %res, 0
  br i1 %top, label %slow_path, label %fits
fits:
  %ri = call %NykVal @__nyk_mk_int(i64 %res)
  ret %NykVal %ri
slow_path:
  %mr = call %NykVal @__nyk_arith_slow(i32 14, %NykVal %a, %NykVal %b)
  ret %NykVal %mr
}

define internal %NykVal @__nyk_neg(%NykVal %a) alwaysinline {
  %ta = extractvalue %NykVal %a, 0
  %va = extractvalue %NykVal %a, 1
  switch i8 %ta, label %bad [
    i8 2, label %intp
    i8 3, label %flt
  ]
flt:
  %fa = bitcast i64 %va to double
  %fneg = fneg double %fa
  %rf = call %NykVal @__nyk_mk_float(double %fneg)
  ret %NykVal %rf
intp:
  %is_min = icmp eq i64 %va, -9223372036854775808
  br i1 %is_min, label %bad, label %negate
negate:
  %ineg = sub i64 0, %va
  %ri = call %NykVal @__nyk_mk_int(i64 %ineg)
  ret %NykVal %ri
bad:
  %mr = call %NykVal @__nyk_arith_slow(i32 5, %NykVal %a, %NykVal %a)
  ret %NykVal %mr
}

define internal %NykVal @__nyk_not(%NykVal %a) alwaysinline {
  %t = call i1 @__nyk_truthy(%NykVal %a)
  %n = xor i1 %t, true
  %rb = call %NykVal @__nyk_mk_bool(i1 %n)
  ret %NykVal %rb
}

define internal %NykVal @__nyk_bitnot(%NykVal %a) alwaysinline {
  %ta = extractvalue %NykVal %a, 0
  %is_int = icmp eq i8 %ta, 2
  br i1 %is_int, label %int_path, label %slow_path
int_path:
  %va = extractvalue %NykVal %a, 1
  %res = xor i64 %va, -1
  %ri = call %NykVal @__nyk_mk_int(i64 %res)
  ret %NykVal %ri
slow_path:
  %mr = call %NykVal @__nyk_arith_slow(i32 15, %NykVal %a, %NykVal %a)
  ret %NykVal %mr
}

; Strings compare by content, after a pointer check, so a string built at run
; time equals a literal with the same bytes. Tables and functions compare by
; identity.
define internal i1 @__nyk_str_eq(ptr %a, ptr %b) alwaysinline {
  %same = icmp eq ptr %a, %b
  br i1 %same, label %yes, label %cmp
cmp:
  %c = call i32 @__nyk_str_same(ptr %a, ptr %b)
  %eq = icmp ne i32 %c, 0
  ret i1 %eq
yes:
  ret i1 true
}

; An integer equals a float only when the float holds exactly that integer,
; as in the VM (so 2^53 + 1 ~= 2^53 as a float).
define internal i1 @__nyk_int_eq_float(i64 %i, double %f) alwaysinline {
  %ge_min = fcmp oge double %f, 0xC3E0000000000000
  %lt_max = fcmp olt double %f, 0x43E0000000000000
  %in_range = and i1 %ge_min, %lt_max
  %fi = call i64 @llvm.fptosi.sat.i64.f64(double %f)
  %back = sitofp i64 %fi to double
  %integral = fcmp oeq double %back, %f
  %same = icmp eq i64 %fi, %i
  %r0 = and i1 %in_range, %integral
  %r = and i1 %r0, %same
  ret i1 %r
}

define internal i1 @__nyk_eq_i1(%NykVal %a, %NykVal %b) alwaysinline {
  %ta = extractvalue %NykVal %a, 0
  %tb = extractvalue %NykVal %b, 0
  %va = extractvalue %NykVal %a, 1
  %vb = extractvalue %NykVal %b, 1
  %same_tag = icmp eq i8 %ta, %tb
  br i1 %same_tag, label %same, label %diff
same:
  switch i8 %ta, label %bits [
    i8 3, label %flt
    i8 4, label %str
    i8 11, label %meta_path
  ]
bits:
  %eq = icmp eq i64 %va, %vb
  %is_tbl = icmp eq i8 %ta, 5
  %differ = xor i1 %eq, true
  %meta = and i1 %is_tbl, %differ
  br i1 %meta, label %meta_path, label %bits_done
bits_done:
  ret i1 %eq
meta_path:
  ; Two different tables: `__eq` decides. Big integers compare by value.
  %mr = call i1 @__nyk_compare_slow(i32 0, %NykVal %a, %NykVal %b)
  ret i1 %mr
flt:
  ; fcmp oeq: NaN ~= NaN and 0.0 == -0.0.
  %fa = bitcast i64 %va to double
  %fb = bitcast i64 %vb to double
  %feq = fcmp oeq double %fa, %fb
  ret i1 %feq
str:
  %pa = inttoptr i64 %va to ptr
  %pb = inttoptr i64 %vb to ptr
  %seq = call i1 @__nyk_str_eq(ptr %pa, ptr %pb)
  ret i1 %seq
diff:
  %a_int = icmp eq i8 %ta, 2
  %b_flt = icmp eq i8 %tb, 3
  %int_flt = and i1 %a_int, %b_flt
  br i1 %int_flt, label %if, label %diff2
if:
  %fb2 = bitcast i64 %vb to double
  %ifeq = call i1 @__nyk_int_eq_float(i64 %va, double %fb2)
  ret i1 %ifeq
diff2:
  %a_flt = icmp eq i8 %ta, 3
  %b_int = icmp eq i8 %tb, 2
  %flt_int = and i1 %a_flt, %b_int
  br i1 %flt_int, label %fi, label %ne
fi:
  %fa2 = bitcast i64 %va to double
  %fieq = call i1 @__nyk_int_eq_float(i64 %vb, double %fa2)
  ret i1 %fieq
ne:
  ; A big integer may equal a float.
  %a_big = icmp eq i8 %ta, 11
  %b_big = icmp eq i8 %tb, 11
  %big = or i1 %a_big, %b_big
  br i1 %big, label %meta_path, label %unequal
unequal:
  ret i1 false
}

define internal %NykVal @__nyk_eq(%NykVal %a, %NykVal %b) alwaysinline {
  %eq = call i1 @__nyk_eq_i1(%NykVal %a, %NykVal %b)
  %rb = call %NykVal @__nyk_mk_bool(i1 %eq)
  ret %NykVal %rb
}

define internal %NykVal @__nyk_ne(%NykVal %a, %NykVal %b) alwaysinline {
  %eq = call i1 @__nyk_eq_i1(%NykVal %a, %NykVal %b)
  %ne = xor i1 %eq, true
  %rb = call %NykVal @__nyk_mk_bool(i1 %ne)
  ret %NykVal %rb
}

; Whether a value is a number that `double` holds exactly.
define internal i1 @__nyk_exact_f64(%NykVal %v) alwaysinline {
  %tag = extractvalue %NykVal %v, 0
  %raw = extractvalue %NykVal %v, 1
  %is_flt = icmp eq i8 %tag, 3
  %is_int = icmp eq i8 %tag, 2
  %up = add i64 %raw, 9007199254740992
  %in_range = icmp ule i64 %up, 18014398509481984
  %small = and i1 %is_int, %in_range
  %r = or i1 %is_flt, %small
  ret i1 %r
}

; Ordering: two integers compare as integers, two strings byte by byte
; (`__nyk_str_cmp`), and floats as floats, also with an integer that a float holds
; exactly. The rest is for __nyk_compare_mm. `%strict` picks `<` (true) or
; `<=` (false).
define internal i1 @__nyk_order(%NykVal %a, %NykVal %b, i1 %strict) alwaysinline {
  %ta = extractvalue %NykVal %a, 0
  %tb = extractvalue %NykVal %b, 0
  %ai = icmp eq i8 %ta, 2
  %bi = icmp eq i8 %tb, 2
  %both_int = and i1 %ai, %bi
  br i1 %both_int, label %int_path, label %not_int
int_path:
  %va = extractvalue %NykVal %a, 1
  %vb = extractvalue %NykVal %b, 1
  %ilt = icmp slt i64 %va, %vb
  %ile = icmp sle i64 %va, %vb
  %icmp = select i1 %strict, i1 %ilt, i1 %ile
  ret i1 %icmp
not_int:
  %as = icmp eq i8 %ta, 4
  %bs = icmp eq i8 %tb, 4
  %both_str = and i1 %as, %bs
  br i1 %both_str, label %str_path, label %num_path
str_path:
  %ra = extractvalue %NykVal %a, 1
  %rb = extractvalue %NykVal %b, 1
  %pa = inttoptr i64 %ra to ptr
  %pb = inttoptr i64 %rb to ptr
  %c = call i32 @__nyk_str_cmp(ptr %pa, ptr %pb)
  %slt = icmp slt i32 %c, 0
  %sle = icmp sle i32 %c, 0
  %scmp = select i1 %strict, i1 %slt, i1 %sle
  ret i1 %scmp
num_path:
  %ea = call i1 @__nyk_exact_f64(%NykVal %a)
  %eb = call i1 @__nyk_exact_f64(%NykVal %b)
  %exact = and i1 %ea, %eb
  br i1 %exact, label %flt_path, label %meta_path
meta_path:
  %op = select i1 %strict, i32 1, i32 2
  %mr = call i1 @__nyk_compare_slow(i32 %op, %NykVal %a, %NykVal %b)
  ret i1 %mr
flt_path:
  %fa = call double @__nyk_as_f64(%NykVal %a)
  %fb = call double @__nyk_as_f64(%NykVal %b)
  %flt = fcmp olt double %fa, %fb
  %fle = fcmp ole double %fa, %fb
  %fcmp = select i1 %strict, i1 %flt, i1 %fle
  ret i1 %fcmp
}

define internal %NykVal @__nyk_lt(%NykVal %a, %NykVal %b) alwaysinline {
  %r = call i1 @__nyk_order(%NykVal %a, %NykVal %b, i1 true)
  %rb = call %NykVal @__nyk_mk_bool(i1 %r)
  ret %NykVal %rb
}

define internal %NykVal @__nyk_le(%NykVal %a, %NykVal %b) alwaysinline {
  %r = call i1 @__nyk_order(%NykVal %a, %NykVal %b, i1 false)
  %rb = call %NykVal @__nyk_mk_bool(i1 %r)
  ret %NykVal %rb
}

define internal %NykVal @__nyk_gt(%NykVal %a, %NykVal %b) alwaysinline {
  %res = call %NykVal @__nyk_lt(%NykVal %b, %NykVal %a)
  ret %NykVal %res
}

define internal %NykVal @__nyk_ge(%NykVal %a, %NykVal %b) alwaysinline {
  %res = call %NykVal @__nyk_le(%NykVal %b, %NykVal %a)
  ret %NykVal %res
}

define internal void @__nyk_for_check_step(%NykVal %step) alwaysinline {
  %tag = extractvalue %NykVal %step, 0
  %raw = extractvalue %NykVal %step, 1
  switch i8 %tag, label %bad [
    i8 2, label %chk_int
    i8 3, label %chk_flt
    i8 11, label %ok
  ]
chk_int:
  %iz = icmp eq i64 %raw, 0
  br i1 %iz, label %zero, label %ok
chk_flt:
  %f = bitcast i64 %raw to double
  %fz = fcmp oeq double %f, 0.0
  br i1 %fz, label %zero, label %ok
zero:
  call void @__nyk_error(ptr @.err_for_step_zero)
  unreachable
bad:
  call void @__nyk_error(ptr @.err_number)
  unreachable
ok:
  ret void
}

; The first value of a numeric `for`: `init` itself, as a float when either
; is one (a NaN step makes it NaN, so the loop does not run).
define internal %NykVal @__nyk_for_first(%NykVal %init, %NykVal %step) alwaysinline {
  %num = call i1 @__nyk_both_num(%NykVal %init, %NykVal %step)
  br i1 %num, label %flt, label %other
flt:
  %fi = call double @__nyk_as_f64(%NykVal %init)
  %fs = call double @__nyk_as_f64(%NykVal %step)
  %nan = fcmp uno double %fs, 0.0
  %f = select i1 %nan, double %fs, double %fi
  %r = call %NykVal @__nyk_mk_float(double %f)
  ret %NykVal %r
other:
  ; A big integer, or the error for something else.
  %before = call %NykVal @__nyk_arith_slow(i32 1, %NykVal %init, %NykVal %step)
  %r2 = call %NykVal @__nyk_add(%NykVal %before, %NykVal %step)
  ret %NykVal %r2
}

define internal void @__nyk_print_one_inline(%NykVal %v) {
  %tag = extractvalue %NykVal %v, 0
  %raw = extractvalue %NykVal %v, 1
  switch i8 %tag, label %p_nil [
    i8 1, label %p_bool
    i8 2, label %p_int
    i8 3, label %p_float
    i8 4, label %p_str
    i8 5, label %p_table
    i8 6, label %p_fn
    i8 7, label %p_fn
    i8 8, label %p_fn
  ]
p_nil:
  call i32 (ptr, ...) @printf(ptr @.fmt_nil)
  ret void
p_bool:
  %b = icmp ne i64 %raw, 0
  %s = select i1 %b, ptr @.fmt_true, ptr @.fmt_false
  call i32 (ptr, ...) @printf(ptr @.fmt_str, ptr %s)
  ret void
p_int:
  call i32 (ptr, ...) @printf(ptr @.fmt_int, i64 %raw)
  ret void
p_float:
  %f = bitcast i64 %raw to double
  call i32 (ptr, ...) @printf(ptr @.fmt_float, double %f)
  ret void
p_str:
  %p = inttoptr i64 %raw to ptr
  call i32 (ptr, ...) @printf(ptr @.fmt_str, ptr %p)
  ret void
p_table:
  call i32 (ptr, ...) @printf(ptr @.fmt_str, ptr @.str_table)
  ret void
p_fn:
  call i32 (ptr, ...) @printf(ptr @.fmt_str, ptr @.str_function)
  ret void
}

; `print(...)` of the `argc` values at `argv`, for a call whose number of
; arguments is not known at compile time.
define internal void @__nyk_print_list(ptr %argv, i32 %argc) {
entry:
  br label %loop
loop:
  %i = phi i32 [ 0, %entry ], [ %next, %show ]
  %more = icmp ult i32 %i, %argc
  br i1 %more, label %body, label %done
body:
  %first = icmp eq i32 %i, 0
  br i1 %first, label %show, label %sep
sep:
  call void @__nyk_print_sp()
  br label %show
show:
  %iz = zext i32 %i to i64
  %slot = getelementptr %NykVal, ptr %argv, i64 %iz
  %v = load %NykVal, ptr %slot
  call void @__nyk_print_one(%NykVal %v)
  %next = add i32 %i, 1
  br label %loop
done:
  call void @__nyk_print_nl()
  ret void
}

@__nyk_nilval = private constant %NykVal zeroinitializer

; Element `i` of the `n` values at `p`, nil past the end (`p` may be null
; when `n` is 0).
define internal %NykVal @__nyk_list_get(ptr %p, i32 %n, i32 %i) alwaysinline {
  %has = icmp ult i32 %i, %n
  %iz = zext i32 %i to i64
  %slot = getelementptr %NykVal, ptr %p, i64 %iz
  %src = select i1 %has, ptr %slot, ptr @__nyk_nilval
  %v = load %NykVal, ptr %src
  ret %NykVal %v
}

; Appends the `n` values at `p` to the table `t`, as a table constructor
; does with a trailing call or `...`.
define internal void @__nyk_append_list(%NykVal %t, ptr %p, i32 %n) {
entry:
  %tt = extractvalue %NykVal %t, 0
  %tr = extractvalue %NykVal %t, 1
  br label %loop
loop:
  %i = phi i32 [ 0, %entry ], [ %next, %body ]
  %more = icmp ult i32 %i, %n
  br i1 %more, label %body, label %done
body:
  %iz = zext i32 %i to i64
  %slot = getelementptr %NykVal, ptr %p, i64 %iz
  %v = load %NykVal, ptr %slot
  %vt = extractvalue %NykVal %v, 0
  %vr = extractvalue %NykVal %v, 1
  call void @__nyk_table_append(i8 zeroext %tt, i64 %tr, i8 zeroext %vt, i64 %vr)
  %next = add i32 %i, 1
  br label %loop
done:
  ret void
}

define internal void @__nyk_print_nl() alwaysinline {
  call i32 (ptr, ...) @printf(ptr @.fmt_nl)
  ret void
}

define internal void @__nyk_print_sp() alwaysinline {
  call i32 (ptr, ...) @printf(ptr @.fmt_sp)
  ret void
}

"#,
    );
}
