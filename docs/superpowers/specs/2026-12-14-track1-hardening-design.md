# Track 1 Design: Security, Memory Safety & Soundness Hardening

Date: 2026-12-14
Status: Proposed (pending approval)
Scope: Track 1 of 4 (`neyuki` v0.14.0 -> hardened baseline prior to Track 2 VM/Compiler leapfrog)

---

## 1. Intent & Why

A full source audit of `neyuki` (~109.8k LOC Rust) uncovered verified P0/P1 defects across every layer:
- **Memory safety / UB**: valid-CRC `.nykb` bytecode can dereference a dangling pointer in `threaded.rs`; `cold_tail_call_step` has a heap UAF on hook/DAP errors; `neyuki-ext`'s safe `Buffer::with_bytes` allows aliasing `&mut [u8]` and UAF; 21 host `extern "C"` callbacks omit `catch_unwind`; `nyk_rt`'s `table_for_step` corrupts arbitrary user tables and `codegen.rs` passes `NULL` to `llvm.memmove`.
- **Sandbox escapes**: `os.storage` ignores permissions and shares one global secret key across all apps; symlink chains of depth >= 16 fail open; `http.request` redirects, `http.proxy` target concatenation, WebSocket URL parsing, `net.udp` remotes, Windows `net.connectPipe`, `os.run` `LD_PRELOAD`/env injection, `require` pre-disk probes, and `thread_local!` `json.null`/FFI/network registries break sandbox and cross-VM isolation.
- **Silent miscompilations & runtime corruption**: parser parses `^` left-associatively and drops `arr[cite]`; `sema` never checks non-generic call argument types and maps `: void` to `Never`; LICM hoists loop writes to parameters; `strength_reduce` double-negation uses stale values and folds `<<< 0`/`>>> 0`; `return` clobbers open upvalues; `ForPrep` self-modifies shared `ExecProgram` across recursive/coroutine frames; 11 `threaded.rs` handlers drop return values or misbranch on `vm.trap`; GC misclassifies every non-erroring `__gc` finalizer as resurrected and leaks closure cycles; LLVM lowers global `G.field` to `nil` and miscompiles calls into `print`.

Fixing these defects first establishes a sound, verifiable baseline before Track 2 (VM/Compiler leapfrog), Track 3 (LLVM/`nyk_rt` leapfrog), and Track 4 (Frontend/Tooling consolidation).

---

## 2. Goals, Non-Goals & Anti-Goals

### Goals
- Eliminate every verified P0 UB / memory-safety bug and P0 sandbox/cross-VM isolation escape.
- Eliminate every verified P1 silent miscompilation, GC/finalizer/loop corruption bug, and `ExecutionLimits` bypass.
- Add targeted unit/integration regression tests for every fixed defect (including `.nyk`, Rust unit tests, verifier/deserializer fuzz regressions, and `tests/llvm_parity.rs`).
- Keep every existing CI gate green on Linux, macOS, and Windows: `cargo fmt`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo test`, `nyk_rt` tests, `release-threaded` + `check_tail_calls.py` + `long_loops.nyk`, MSRV `1.98`, `fuzz`, `cargo-deny`, and `lint-libs` (`lib/*.nyk` at 0 diagnostics).

### Non-Goals
- No new language features, no syntax additions, no bytecode format breaking changes (v4 remains readable and compatible for valid compiled programs).
- No major performance architecture rewrites (Hidden-Class Shapes, 5-IR collapse, `NativeRet`, short-string interning, `nyk_rt` NaN-boxing/GC) — those belong to Tracks 2–4.
- No `android/aarch64` NaN-box lift in Track 1 (deferred to Track 2/3); all verification runs through GitHub Actions CI.
- No new crate dependencies unless unavoidable (Track 1 adds **zero** new Cargo dependencies).

### Anti-Goals
- Do not break `check_tail_calls.py` sibling-call optimization in `src/vm/threaded.rs`.
- Do not introduce new warnings in `lib/*.nyk` (would fail `lint-libs` CI job).
- Do not ship broad refactors mixed with bug fixes; smallest surgical diff that fixes the root cause once in shared code wins.

---

## 3. Constraints

- **Language & Style**: 100% English in all repository files, comments, docs, and commits. Zero filler prose or dead compatibility wrappers.
- **Verification Channel**: GitHub Actions (`.github/workflows/rust.yml`). Because no local `rustc`/`cargo` exists on the Android authoring device, edits must adhere strictly to `rustfmt` conventions and avoid unused imports/variables so `fmt` and `clippy -D warnings` pass on the first CI run.
- **Compatibility**: Existing valid tests in `tests/*.nyk` and Rust unit tests must continue passing; any spec-alignment change (e.g., `^` associativity, `-2 ^ 2`, `rawequal(1, 1.0)`) must match `docs/spec.md` and `docs/language.md`.

---

## 4. Approaches Considered

1. **Option A — Four Subsystem Batches (Selected)**
   - Split Track 1 into four self-contained, CI-verified batches:
     - **Batch 1A**: Bytecode Verifier/Deserializer, VM Core, Threaded Interpreter & GC.
     - **Batch 1B**: Parser, Sema, MIR Lowering, IR Optimizer & Bytecode Codegen.
     - **Batch 1C**: Sandbox Permissions, Cross-VM Isolation, FFI/`neyuki-ext` ABI, Stdlib DoS, Pkg & App Bundler.
     - **Batch 1D**: LLVM Codegen, `nyk_rt` Correctness & Native Build Hardening.
   - *Tradeoff*: Four CI cycles instead of one, in exchange for tight bisectability if `check_tail_calls.py`, `fuzz`, `llvm_parity`, or `lint-libs` flags a regression.
2. **Option B — Single Monolithic Track 1 Sweep (Rejected)**
   - Land all 4 subsystems in one branch/PR.
   - *Tradeoff*: Without local `rustc`, one clippy/tail-call/fuzz failure blocks diagnosing everything else and mixes unrelated diffs across 40+ files.

**Decision (our call, user delegated)**: **Option A**, executed in order **1A -> 1B -> 1C -> 1D** so runtime/verifier invariants lock down first, then compiler/frontend, then host boundaries, then native backend.

---

## 5. Detailed Design by Batch

### Batch 1A — Bytecode Verifier/Deserializer, VM Core, Threaded Interpreter & GC

#### 1A.1 Bytecode Verifier & Deserializer (`src/bytecode/verify.rs`, `src/bytecode/deserialize.rs`, `src/bytecode/exec.rs`)
- **Reject root upvalues**: In `verify_proto_depth`, return an error when `depth == 0 && !proto.upvalues.is_empty()`.
- **Validate `MULTRET` base registers**: For `Instruction::Return { base, count }` and `Instruction::SetList { base, count, .. }`, always check `*base < proto.max_registers` (or `*base <= proto.max_registers` for empty `Return`) even when `*count == MULTRET`. Defensively clamp `start = start.min(vm.stack.len())` in `interp.rs` and `threaded.rs`.
- **Bound `GetImport.site`**: In `verify_proto_depth`, require `site as usize <= proto.instructions.len()` (and reject `site >= 65_535` when greater than the actual number of `GetImport` instructions in the proto). In `ExecProgram::compile`, cap allocation using verified bounds.
- **Harden `deserialize.rs`**:
  - Replace all `*cursor + len > bytes.len()` checks with `bytes.len().saturating_sub(*cursor) < len` (32-bit overflow safe).
  - Cap `Vec::with_capacity` to `(remaining_bytes / min_item_bytes).min(declared_len)` before decoding instructions, lines, constants, locals, and child protos.
  - Enforce `MAX_INT_BITS` inside `read_bigint`.
  - Enforce a global total-proto budget across the whole deserialization tree (e.g., `MAX_TOTAL_PROTOS = 16_384`, our call) and reject trailing unconsumed bytes at top-level `deserialize`.
  - Validate `lines.len() == instructions.len()` (when non-empty) and `upvalue_names.len() == upvalues.len()` (when non-empty) in `verify_proto`.

#### 1A.2 Threaded Interpreter & Loop Parity (`src/vm/threaded.rs`, `src/vm/interp.rs`, `src/vm/table.rs`, `src/vm/metamethod.rs`)
- **Fix `cold_tail_call_step` UAF (`threaded.rs:6132-6162`)**:
  - Update `vm.cur_exec`, `vm.cur_consts`, `vm.cur_closure`, `vm.cur_upvals` (and keep caller's `old_closure` alive in a local binding until after `fire_hook` / `dap::check_break`, or set `new_code` as the error `pc` with `frame.ip = 0` once swapped) before running hooks/DAP.
  - Move `callee_closure.proto.mark_verified()` inside `if !callee_closure.proto.is_verified()` (matching `interp.rs:2448`).
- **Fix 11 `vm.trap` slow-path bugs (`threaded.rs`)**:
  - In `cold_get_table`, `cold_get_table_k`, `cold_get_import`, `cold_unm_slow`, `cold_len_slow`: write `set_slot_val(dst, val)` **before** checking `if vm.trap` and returning `STATUS_OK`/`STEP_TRAP`.
  - In `op_eq`, `op_ne`, `cold_cmp_slow`, `cold_cmp_k_slow`, `cold_cmp_imm_slow`, `cold_eq_k`: compute the final target `pc` (applying `jump_if_false` when the comparison is false) **before** syncing `frame.ip` and returning on `vm.trap`.
  - Also check `vm.trap` after closure `Call`, closure `TailCall`, and `NewTable` finalizer paths in both `interp.rs` and `threaded.rs` where missing.
- **Fix Stacked Borrows & `set_by_vmstr` soundness**:
  - Make `FieldMap::set_by_vmstr` `pub(crate) unsafe fn` (or take `BorrowedStr<'_>` instead of raw `*const VmString` so the borrow is lifetime-safe in safe Rust — our call: prefer safe `BorrowedStr<'_>`).
  - In `threaded.rs:5846-5864` (`op_call`) and `:6240-6274` (`try_fast_return`), stop holding `frames_ptr` across `vm.frames.set_len(...)`; re-derive pointer/slice after `set_len` or use `Vec::push`/`pop` / pointer writes before `set_len` cleanly without aliasing `&mut Vec`.
- **Fix `ForPrep` self-modifying quickening (`interp.rs:2080-2175`, `threaded.rs:5228-5335`)**:
  - *Design call*: Stop mutating `reg[b+1]`'s ABI between `limit` and `remaining_iters` in-place on a shared `Proto`. Instead, either (a) keep `reg[b+1]` as `limit` and `reg[b+2]` as `step` across `ForLoopInt`/`ForLoopGeneric` (preserving `ForLoopInt` single-branch fast path without ABI mismatch; `ForLoopCount`/`ForLoopCount1` only emit statically or check an unmistakable sentinel/per-frame flag — **our call**: unify `ForPrep` to always store `(idx, limit, step, loop_var)` with `ForLoopInt` specializing on `(idx, limit, step)` all inline `Int` without rewriting `reg[b+1]` to remaining-count; verify `ForLoopInt` keeps hot-loop speed while being 100% reentrant across recursion and coroutines!).
  - Check `vm.limits.check_interrupt()` on `ForLoop*` and backward conditional jumps (or check every N iterations / when `interrupt_flag` is checked via a single relaxed atomic load on back-edges — our call: ensure `interrupt_flag` is checked on all backward jumps including `ForLoop*` and conditional back-branches without breaking tail calls).
- **Fix `tfor_call` on `__call` tables (`interp.rs:2969-3022`)**:
  - Do not overwrite `stack[iter_idx]` with `t` when `t` has a `__call` metamethod so step 2 never invokes `t.__call` with the internal snapshot table. *(Keep 1-variable `for v in pairs(t)` yielding values unchanged, as explicitly specified and parity-tested in `tests/llvm_parity.rs:1938`.)*
- **Fix `__newindex` array-hole bypass & `frozen` checks**:
  - In `metamethod.rs:95-101`, `interp.rs:716-719`, `threaded.rs:1211-1214, 1262-1267`: only take the fast array overwrite when `!tbl.array[idx].is_nil() || tbl.metatable.is_none()`.
  - Add `tbl.frozen` checks to `AppendArray`, `SetList`, `debug.setmetatable`, `json.array`, and `table.sort` (re-check after sorting before writing back to `t.array`).

#### 1A.3 GC Finalizers, Reentrancy, Barriers, Cycles & Limits (`src/vm/gc.rs`, `src/vm/machine.rs`, `src/vm/libs/coroutine.rs`, `src/vm/libs/task.rs`, `src/vm/libs/table.rs`, `src/vm/libs/buffer.rs`)
- **Fix `settle_queue` resurrection bug (`machine.rs:580-591`)**: Drop `arg` (`drop(arg);`) before calling `self.gc.settle_table(rc, res.is_ok(), internal)`.
- **Fix GC reentrancy (`machine.rs:548-643`, `gc.rs`)**: Add an explicit `gc_in_finalizer: bool` (or `gc_running_cycle: bool`) guard so `collectgarbage` or `gc_auto_step` invoked from inside a `__gc` finalizer returns cleanly as a no-op instead of re-entering `collect_plan` or clobbering sweep state. Remove duplicate `while !self.gc.sweep_slice(usize::MAX) {}` at `machine.rs:549-550`.
- **Fix missing GC roots & buffer sparing (`machine.rs`, `gc.rs:368-377, 745-763`)**:
  - Extend `mark_roots` to trace `vm.frames` (closures + varargs), `vm.modules`, `vm.hook`, `vm.returned`, `vm.tasks` (queued/sleeping task closures & args), and `vm.co_states` (live suspended coroutine stacks, frames, open upvalues).
  - Track closures in `GcTracker` (or trace closures + `VmTable::co_state` in `internal_ref_counts` and break cycles by clearing unreachable closures' closed upvalues on sweep) so recursive closures, `Table <-> Closure` cycles, and self-referencing coroutine cycles are reclaimed instead of leaking permanently.
  - Count buffer references held by live weak tables explicitly (analogous to `internal_ref_counts` for tables) instead of the broken `strong_count > 2` heuristic; also support `__mode = "k"` and `"kv"` for `VmTable::general` keys.
  - Fix ABA pointer reuse during `sweep_slice`: store `Weak` or `(ptr, alloc_id)` in `sweep_doomed_tables`/`sweep_doomed_buffers` (or prune weak tables synchronously before releasing table/buffer memory — **our call**: prune weak tables before dropping doomed entries, eliminating ABA with minimal code).
  - Fix `write_barrier` to cover `Table`, `Buffer`, `Closure`, table keys, and `young` targets, and call it on table/metatable/upvalue mutation paths whenever `gc.state == GCState::Propagate`.
  - Use `saturating_mul` in `gc.rs:855` threshold calculation.
- **Fix coroutine `is_yielding` stuck state (`coroutine.rs:249-268`)**: Reset `vm.is_yielding = false` on the `ValueView::Native` error/return branch and propagate `vm.limits.is_tripped()`.
- **Fix `ExecutionLimits` bypasses**:
  - `task.rs:548-598`: clamp `sleep`/`recv_timeout` to `vm.limits.deadline` and wake/abort on `interrupt_flag`; re-propagate `LimitViolation` in `resume_with`.
  - `libs/table.rs:363-383` (`table.move`): check `vm.limits.step` / `check_interrupt` periodically (e.g. every 1024 iterations) and bound range against actual table bounds when moving nil ranges.
  - `libs/buffer.rs:107-111, 377-383` (`buffer.create`/`buffer.resize`) & `libs/table.rs:148-162` (`table.create`): check `vm.limits.check_heap(gc.bytes_allocated.saturating_add(delta))` **before** allocating, update `gc.bytes_allocated` on resize, and cap `Concat` string growth against `heap_limit_bytes` when a heap limit is active.
- **Fix numeric & builtin edge cases**:
  - `TableKey::from_value` (`vm/table.rs:67`): use `f < 9_223_372_036_854_775_808.0` (`(1u64 << 63) as f64`), matching `int_eq_float`.
  - `next_entry` (`vm/table.rs:159`): normalize exact integer floats (`1.0` -> `1`) for array start.
  - `ops.rs:1065-1086` (`num_cmp`): implement exact `Int`/`BigInt` vs `Float` comparison (using the same IEEE-754 mantissa/exponent logic as `int_eq_float` and `BigInt` comparison) so `<`/`<=`/`>`/`>=` obey strict trichotomy with `==`.
  - `ops.rs:680-754` (`eval_pow`): handle `ib >= 2^32` for `(Int, Int)` consistently with `(Int, BigInt)` (`0`, `1`, `-1` stay exact `Int`; `|a| >= 2` errors `"integer result is too large"`).
  - `builtin_float` (`builtins/global.rs:256`): add `ValueView::BigInt` arm (`to_f64().unwrap_or(f64::INFINITY)` with sign). *(Keep `rawequal(1, 1.0) == false` and `int(NaN/Inf) == 0` unchanged: both are explicitly implemented and parity-tested in `crates/nyk_rt/src/lib.rs` and `tests/llvm_parity.rs`.)*
  - `table.clone` (`libs/table.rs:256`): do not copy `co_state`; pin `__gc` / set `has_weak_tables` when cloning a metatable.
  - `debug.getlocal`/`setlocal` (`libs/debug.rs:201`) & `ipairs_step` (`builtins/iter.rs:46`): use `checked_neg`/`checked_add` to prevent `i64::MIN`/`i64::MAX` overflow panics.

---

### Batch 1B — Parser, Sema, MIR Lowering, IR Optimizer & Bytecode Codegen

#### 1B.1 Parser & Tokenizer (`src/parser/`, `src/ast/ty.rs`)
- **Precedence & associativity (`parser/expr.rs:38, 139-148`)**:
  - Make `^` and `..` right-associative (`next_min = prec` instead of `prec + 1`).
  - Give unary operators (`-`, `not`, `#`, `~`) binding power strictly **below** `^` and above `*`/`/`/`//`/`%` (matching `docs/spec.md:168-169`, so `-2 ^ 2 == -4`, `2 ^ -3 == 0.125`, `2 ^ 3 ^ 2 == 512`).
- **Delete `[cite]` hack (`parser/expr.rs:261-268`)**: Remove the `if value == "cite"` skip block so `arr[cite]` parses as normal indexing.
- **Reject stray block terminators & reserved keywords as variable/binding names (`parser/mod.rs:245-251, 423-428`, `parser/expr.rs:159-178`, `parser/tokenizer/words.rs`)**:
  - In `parse_program`, return a syntax error on top-level `end`/`else`/`elseif`/`until` instead of breaking and returning `Ok`.
  - Split `expect_name` into `expect_ident` (variable/binding/function names: rejects reserved keywords) and `expect_field_name` (property/method/table-key names after `.`, `:`, and `{ key = val }`: permits keywords so `task.defer`, `spec.type`, `{ type = "..." }` remain valid).
  - Treat `"type"` and `"defer"` as ordinary/contextual names (`"name"` tokens, with `"type"` recognized contextually at statement start for `type Alias = ...`), preserving `type(x)`, `local type = 1` (`src/sema/mod.rs:259`), and `task.defer(...)`. Reject all other reserved keywords (`end`, `then`, `do`, `if`, `while`, `for`, `return`, etc.) in `parse_prefix_inner` and `expect_ident`.
- **Fix `match` wildcard & guard bugs (`parser/stmt.rs:970-1032, 1328, 1381-1421`)**:
  - Match `_` by token value (`kind == "name" && value == "_"`) instead of `match_symbol("_")`.
  - Fix `find_case_colon` to find the **first** top-level `:` (at nesting depth 0, not followed by `ident(` method-call pattern or stop at newline/first non-method `:`), and handle `Expr::Paren` + `Expr::Interp` in `substitute_expr`.
- **Fix tokenizer/parser edge cases**:
  - `numbers.rs:47`: require `scanner.peek_next() != Some('.')` before consuming `.` in hex literals so `0x1..0x2` lexes as `0x1`, `..`, `0x2`.
  - `stmt.rs:712`: change `if parser.match_symbol(",")` to `while` in `parse_generic_for` (supports >2 loop variables per `docs/spec.md:101`).
  - `ast/ty.rs:183-358`: add recursion depth cap (`MAX_TYPE_DEPTH = 64`) in `TypeExpr::parse`; map `"void"` to `TypeExpr::Nil` (fixing `sema` `: void` returning `Never`).
- **Fix REPL & `dap_json` criticals (small, self-contained)**:
  - `repl.rs:16-21` & `readline.rs:193`: fix `is_incomplete_input` not to match `"unexpected "` via `.contains("expected ")`, and stop incrementing `block_depth` on `elseif ... then`.
  - `dap_json.rs`: case-insensitive `Content-Length`, 16 MiB payload cap, recursion depth cap (`128`), safe `f64 -> i64` bounds (`[-2^53, 2^53]`), reject/null non-finite floats.
  - `vm/builtins/global.rs:289-354`: check `vm.dap.as_ref().is_some_and(|d| d.terminated)` in `pcall`/`try`/`xpcall`.

#### 1B.2 Sema Soundness (`src/sema/`)
- **Check non-generic call argument types (`sema/infer.rs:292-336`)**: For `NeyukiType::Function { params, variadic, .. }`, emit `Severity::Error` (`E0003`) when a passed argument's concrete (non-`Any`) type is not assignable to the corresponding parameter type; keep `E0004` arity mismatches at `Severity::Warning` (preserving Lua-style optional omitted arguments; our call). Verify `lib/*.nyk` stays 0 diagnostics under `neyuki lint --json`.
- **Fix local declaration ordering & declared-type preservation (`sema/analyzer.rs:654-764`)**: Analyze initializer expressions **before** inserting the new local binding into `scope_mgr`; when `declared_type` is present, keep `declared_type` authoritative instead of overwriting `inferred_type` with `Any`.
- **Fix flow-sensitive narrowing (`sema/infer.rs:339-415, 564-572`)**:
  - Do not apply negated `and` conjuncts individually when the `then` branch exits (only negate single predicates or `or` via De Morgan: `not (A or B) == (not A) and (not B)`).
  - Snapshot and join **all** locals mutated in `then`/`else`/`while`/`repeat` branches (unioning types on join instead of leaking branch-local narrowing unconditionally).
- **Fix `AssignMany`, hoisted functions, `const` writes, `++`/`--`, numeric op types**:
  - Unpack tuple return types in `analyze_assign_many` (matching `analyze_local_many`).
  - Preserve `used` flag and duplicate `const function` errors across `hoist_function` + `analyze_stmt`.
  - Enforce `is_const` on `Stmt::Assign` and numeric types on `++`/`--`.
  - Align `IDiv`/`Mod`/`Pow`/`LShl`/`LShr` inferred types with `vm/ops.rs`.
  - Infer empty table literals `{}` as `NeyukiType::Record(vec![])` (so `local p: { x: int } = {}` fails on missing required fields) while keeping explicit `: table` (`NeyukiType::Table`) gradually assignable to `Record` (our call); check `break`/`continue` against `ScopeKind::Loop`.

#### 1B.3 MIR Lowering, IR Optimizer & Bytecode Codegen (`src/compiler/`)
- **Fix MIR lowering (`mir/lower.rs`)**:
  - `LocalMany`: evaluate all RHS expressions (including excess side-effecting initializers) **before** calling `bind_local`.
  - `local function f()`: distinguish local vs non-local function declarations in `Stmt::Function` (add `is_local: bool` or resolve only current block scope for `local function`), so `local function f()` shadows instead of mutating outer `local f`.
  - Generic `for`: support multi-return expansion for `MethodCall`, `Call` with trailing spread, and `Vararg`.
  - `Assign`/`AssignMany`: evaluate LHS target subexpressions before RHS values, and evaluate all targets before storing.
- **Fix Constant Folding (`constant_fold.rs`, `builtins_folding.rs`)**:
  - Only fold `int(...)` when all args are constant (never drop extra side-effecting args), match runtime `BigInt::from_f64` truncation and error on `NaN`/`Inf`, and enforce `MAX_INT_BITS` + string-length cap.
  - Track global reassignments (`SetGlobal`) and insert `Stmt::Function.name` into `child_shadowed` before folding the function body; reject BigInt shift amounts matching `vm/ops.rs`.
- **Fix IR Optimizer Soundness (`src/compiler/ir/opt/`, `dom.rs`, `value_tracking.rs`, `cfg_builder.rs`)**:
  - `dom.rs`: compute true Reverse Postorder (RPO) before Cooper-Harvey-Kennedy `intersect` and remove arbitrary 500/1000 step cutoffs (bounded naturally by `blocks.len()`).
  - `loop_invariant.rs`: seed `def_counts` with `1` for every function parameter `IrVar(0..num_params)` so loop assignments to parameters are never treated as single-def temporaries.
  - `strength_reduce.rs`: invalidate all `origins` entries whose inner operand equals `dst` on **every** instruction defining `dst`; guard `Move` on `!captured.contains(&src_v)`; remove `x <<< 0 -> x` and `x >>> 0 -> x` rewrites (not identity on negative/BigInt values).
  - `value_tracking.rs`: only assign `KnownType(Int)` / `KnownType(Float)` when operand types are statically proven (never assume `IDiv`/`Mod`/`Len`/`Neg`/`Div` on `Unknown` produce primitive numbers without metamethods).
  - `dce.rs` & `cse.rs`: only treat `BinOp`/`UnOp` as pure/commutable when operands are statically known non-table/non-throwing primitives (or restrict DCE/CSE of `BinOp`/`UnOp` accordingly); invalidate `GetUpval`/`SetUpval` cache entries across any potentially metamethod-invoking op.
  - `inline.rs`: require `def_count == 1 && !captured` on `closure_map`/`move_alias`; restrict `SetGlobal` inlining to provably dominating, unmutated single-write globals (or disable global inlining); copy call arguments to fresh temps when callee contains `SetUpval`; refuse inlining closures whose upvalues cross `CloseUpvals`.
  - `cfg_builder.rs`: include `IrInst::Spread { sink: SpreadSink::Return { .. }, .. }` in leader/terminator detection.
- **Fix Bytecode Codegen (`ir/codegen.rs`, `bytecode/proto.rs`)**:
  - Emit `CloseUpvals` (or avoid overwriting live/captured registers with `LoadNil` / `emit_parallel_moves` — e.g. emit empty `return` as `Return { base: 0, count: 0 }` or allocate a fresh non-captured temp register above captured locals; for multi-value `return`, allocate a non-overlapping return window or close open upvalues >= `base` only after reading all return sources into a safe window).
  - Return `Err(...)` cleanly instead of silently wrapping on: `i16` jump offset overflow (`> 32_767` or `< -32_768`), `u16` constant pool overflow (`>= 65_535`), `u8` arg/return/upvalue/param/register overflow (`>= 255` where `255 == MULTRET`), and loop `regs.reserve(4)` exhaustion (`rb >= 253`).
  - Fix `Proto::add_constant` to distinguish `-0.0` from `+0.0` via `f64::to_bits()`.

---

### Batch 1C — Sandbox, Cross-VM Isolation, FFI/`neyuki-ext` ABI, Stdlib DoS, Pkg & App Bundler

#### 1C.1 Sandbox & Cross-VM Isolation (`permissions.rs`, `os/storage.rs`, `http.rs`, `net.rs`, `os.rs`, `json.rs`, `ffi/`, `module_loader/`, `builtins/global.rs`)
- **Per-VM isolation**:
  - Move `json.null` out of `thread_local!` into `VM` state (and mark its metatable `frozen` with `__metatable = false`).
  - Scope FFI (`LIBRARIES`, `ALLOCS`, `ext::STATE`), HTTP (`SERVERS`, `PENDING`, `FORWARDS`, `STREAMS`), and Net (`CONNS`, `LISTENERS`, `UDP`, `PROCESSES`) handles to a per-VM owner ID (`vm_id: u64` stored on `VM` and checked on every handle lookup + cleaned up on `VM::drop`, or move handle maps onto `VM` directly — **our call**: tag registries with `vm_id` + drop entries in `VM::drop`, smallest diff without threading `&mut VM` through every thread-local closure, while enforcing `vm.permissions` on `ffi.call`/`ext_call`/`close`).
- **Close sandbox bypasses**:
  - `os/storage.rs`: gate `dataDir`/`configDir`/`cacheDir` with `vm.permissions.check_env` (for the env vars read) and `vm.permissions.check_write(&path)`; gate `os.protect`/`unprotect` by requiring unrestricted `Permissions` (all six scopes `AllowAll`, adding no new 7th CLI flag — our call). When running as a bundled app, scope the keychain account / DPAPI entropy by `os.app().identifier` (falling back to `os.app().name` if `identifier` is omitted) with a hard cutover (no legacy cross-app fallback, preventing other apps' secrets from decrypting — our call).
  - `permissions.rs:394-407`: fail **closed** (return `None` / deny) whenever symlink resolution exceeds depth cap `16`.
  - Unify URL authority parsing across `permissions.rs`, `http.rs`, and `net.rs` (handle `#`, `\`, userinfo `@`, empty port, default ports `80`/`443`, reject `\r`/`\n`/`\0`/whitespace in WebSocket target & authority).
  - `http.rs`: disable automatic `ureq` redirects (`.max_redirects(0)`) and implement a bounded redirect loop (max 10 hops) that calls `vm.permissions.check_net(&next_url)` on every `Location` target; in `http.proxy`, require `request.url().starts_with('/')`, re-check `check_net(&full_url)`, strip custom headers named in `Connection:`, and sanitize 502 error messages.
  - `http.rs:1530-1544` (`builtin_resolve_static`): apply `dotfiles = "deny"` check on `canon_target` (not just raw URL segments) and enforce `vm.permissions.check_read` for bundled assets.
  - `net.rs`: add `vm.permissions.check_net` on `udp_send_to`, `udp_connect`, `udp_join_multicast`, `udp_leave_multicast`; on Windows `connect_pipe`, always prefix `\\.\pipe\` and reject `\\` / `..` / path traversal so it cannot open arbitrary files or UNC shares.
  - `os.rs:274-308` & `net.rs:1969-1998`: under restricted `--allow-run=AllowList`, reject dynamic-loader/shell/runtime code-injection variables in `options.env` (`LD_*`, `DYLD_*`, `BASH_ENV`, `ENV`, `IFS`, `CDPATH`, `PATH`, `PATHEXT`, `GIT_SSH_COMMAND`, `GIT_EXEC_PATH`, `NODE_OPTIONS`, `PYTHONSTARTUP`, `PYTHONPATH`, `RUBYOPT`, `PERL5OPT`, `JAVA_TOOL_OPTIONS`) regardless of `--allow-env`, while permitting benign vars like `NO_COLOR=1` without requiring `--allow-env` (preserving `docs/runtime.md:199`, our call); require `check_read` on `options.cwd`.
  - `builtins/global.rs:416-513` & `module_loader/`: enforce `vm.permissions.check_read` **before** probing disk/reading `neyuki.toml`/falling back to stale `.nyk`, and check `resolve_ffi_library` **before** extracting bundled `.so`/`.dll` to disk; reject `\` and Windows prefixes in `manifest_entry`.

#### 1C.2 FFI & `neyuki-ext` ABI Soundness (`src/vm/libs/ffi/`, `crates/neyuki-ext/`)
- Store raw FFI pointer addresses as unsigned `u64` (avoiding negative `i64` rejection on high-bit addresses); fix 32-bit `ISize`/`USize` read/write widths to use `isize`/`usize` instead of `i64`/`u64`.
- Reject `NULL` symbols in `builtin_open`/`call::call`; remove dead guard in `val_to_u64` and enforce non-negative range consistently.
- Wrap all 21 host `extern "C"` functions in `src/vm/libs/ffi/ext.rs` in `std::panic::catch_unwind` (returning error status instead of unwinding across `extern "C"`).
- Change `api_register`, `api_task_park`, `api_set_waker` function pointer parameters to `Option<extern "C" fn(...)>` so C `NULL` does not trigger immediate UB.
- Validate alignment and `len <= isize::MAX / size_of::<T>()` before `slice::from_raw_parts` in `ext.rs` (`call_ext`, `api_register`, `api_call`, `lossy`).
- **Keep `NEYUKI_EXT_ABI_VERSION == 2` frozen (our call)**:
  - Fix `Buffer::with_bytes` UB (`crates/neyuki-ext/src/value.rs:343-357`) entirely inside `neyuki-ext` without changing `NeyukiExtApi`: guard `Buffer::with_bytes` with a thread-local reentrancy flag in `neyuki-ext` that rejects nested `Buffer::with_bytes` calls (preventing aliased `&mut [u8]`) AND rejects `Function::call` while a buffer borrow is active (preventing script `buffer.resize` UAF).
  - Leave `api_call`'s ABI v2 `0-vs-nil` C return encoding unchanged so existing C extensions remain compatible.
  - Scope `parked` in `ext.rs:1053` by call-frame serial (only consume when `ret.tag == EXT_TAG_YIELD` and serial matches); do not `dlclose` failed Rust extensions that may have initialized TLS.

#### 1C.3 Stdlib Concurrency/Parser/Crypto DoS & Pkg/Bundler Hardening
- **Resource & DoS caps**:
  - `background.rs`: separate long-lived accept/wait tasks from short I/O or raise/scale worker pool safely; cap concurrent connections in `http.forward` (`MAX_FORWARD_CONNS = 256`, our call) with idle I/O timeouts; remove finished entries from `PROCESSES` in `p:wait()` and restore `STREAMS[id]` on task cancellation.
  - `net.rs` WebSocket (`ws_pump`): enforce total buffered byte cap (e.g. `16 MiB`), reject control frames > 125 bytes and fragmented control frames (RFC 6455 §5.5), stop pushing after `closed`.
  - `yaml.rs`: enforce total decoded byte/node budget on **every** scalar/collection event (including alias expansions) so a 10 MiB anchored string cannot expand to 100 GiB.
  - `strlib.rs`, `json.rs`, `toml.rs`, `libs/table.rs`, `fs.rs`, `http.rs`: add checked arithmetic in `format`/`packsize`/`http` header limits; add step budget in Lua pattern matching (`strlib.rs:370`) to prevent ReDoS; enforce output byte caps in `gsub`/`format`/`pack`/`table.concat`/`json.encode`/`toml.encode`; stream-read special files in `fs.rs` with `take(MAX_BUFFER + 1)` instead of trusting `metadata().len() == 0`; fix `+a` hex parsing in `buffer.rs` and `http.rs` percent-decoding.
  - `crypto.rs`: cap Argon2 `m`/`t`/`p` in `password_verify` (e.g. `m <= 256 MiB`, `t <= 20`, `p <= 16`) and `password_hash`/`pbkdf2` iterations; enforce `<= 72`-byte password rejection in `password_verify` for bcrypt (matching `password_hash`).
- **Pkg & App Bundler (`src/pkg/`, `src/app/`)**:
  - `credentials.rs`: create `credentials.toml` atomically with `0o600` (`OpenOptionsExt::mode(0o600)` on Unix), escape TOML strings properly, and refuse sending Bearer tokens over plaintext `http://` unless targeting `localhost`/`127.0.0.1`/`[::1]` or `NEYUKI_ALLOW_INSECURE_REGISTRY=1` is set (matching `NEYUKI_REGISTRY`/`NEYUKI_TOKEN`, our call).
  - `tarball.rs` & `store.rs`: use `usize::try_from(size)`, reject `"."`/duplicate entries/path traversal in `store.rs::install_package`, bound `write_octal`, reject leading `+` in `parse_octal`.
  - `install.rs`: fail if lockfile checksum is empty under `--frozen`, avoid deleting `dir` before atomic replacement.
  - `app/build.rs`, `bundle.rs`, `unpack.rs`, `icon.rs`, `target.rs`: use `symlink_metadata` in `walk` and reject symlinks escaping project root (and cap recursion depth); add `NYKPAK\0\x03` format carrying an index SHA-256 plus per-entry SHA-256 (preserving lazy startup per `bundle.rs:22-23`) while remaining backwards-compatible with reading legacy `v1`/`v2` bundles (per `docs/runtime.md:87`, our call), enforcing a total `MAX_UNPACKED` cap (`512 MiB`) and verifying `PAYLOAD_MAGIC` in `strip_trailer`; check `verify_proto` before `decompile_bytes` in `unpack.rs`; reject `0x0` PNGs in `icon.rs`; use checked arithmetic in `target.rs` ELF/PE parsing.

---

### Batch 1D — LLVM Backend & `nyk_rt` Correctness Hardening

- **Fix global `G.field` & builtin reassignment (`src/compiler/llvm/codegen.rs`, `crates/nyk_rt/src/lib.rs`)**:
  - Stop lowering user-global `G.field` to stubbed `__nyk_import_get`: emit global load (via `@__nyk_glob_<G>` if user-assigned or `__nyk_global_get`) followed by `__nyk_table_get`.
  - Remove `user_globals`-only bypass on `Rvalue::Global`: either initialize `@__nyk_glob_<name>` in `@main()` from `__nyk_global_get` (or route all global loads/stores through `__nyk_global_get`/`__nyk_global_set` in `Extern` mode — **our call**: route globals through `__nyk_global_get`/`__nyk_global_set` in `Extern` mode so `local orig = type; type = custom` and `print = custom` work identically to the VM with minimal codegen complexity).
- **Delete `local_is_print_builtin` (`codegen.rs:124`)**: Let `emit_call` handle `TAG_BUILTIN_PRINT` soundly across all CFG paths (eliminating all 4 flow-insensitive miscompilations).
- **Fix function symbol naming (`codegen.rs:52-63, 930-943`)**: Replace `scope_id * 100 + idx + 1` with a monotonic `next_fn_id: usize` counter in `LlvmModuleCollector` (eliminates >= 101 child collisions and depth-11 overflow panics).
- **Fix numeric `for` loops (`codegen.rs:1176-1261`)**: Check `step == 0` / `step == 0.0` in `ForPrep` (call `__nyk_error`), and use overflow-safe stepping (`llvm.sadd.with.overflow.i64` or signed comparison before wrap) so `i64::MAX`/`i64::MIN` loops terminate.
- **Fix `llvm.memmove` UB (`codegen.rs:438-455`)**: Guard `copy_values` with `icmp ne i64 %bytes, 0` before calling `@llvm.memmove`.
- **Fix `table_for_step` & `Table::normalize_key` (`crates/nyk_rt/src/lib.rs`)**:
  - Introduce `TAG_ITER_SNAPSHOT = 9` so `table_for_step` never mistakes a user `TAG_TABLE` in `*state` for its internal snapshot; guard negative `TAG_INT` state.
  - Fix `normalize_key` to check `f < 9_223_372_036_854_775_808.0` (`2^63`) and normalize integer floats in `Table::next_entry`.
  - Use `u32::try_from(vals.len())` in `set_results`.
- **Fix `__nyk_print_one` (`src/compiler/llvm/runtime.rs:995-1027`)**: Handle tags `6`, `7`, `8` to print `"function"` instead of `"nil"`.
- **Harden `target.rs`, `native.rs`, `project.rs`**:
  - `target.rs`: validate `--target` contains only `[A-Za-z0-9_.-]` (blocks LLVM IR injection); recognize `android` as `<arch>-linux-android`.
  - `native.rs`: create temp dir exclusively (`create_dir` + random/pid/counter suffix + `0o700` on Unix); pass `--rt-lib` safely (prefix `./` if relative starting with `-` or canonicalize); qualify `find_rt_lib` for `--target` cross-compilation; select target-appropriate `native_libs` (avoid `-lutil`/`-lrt`/`-lpthread`/`-lgcc_s` on Android/musl).
  - `project.rs`: detect dynamic `require` inside `SpreadCall` with empty `fixed_args`; handle simple local copies; add `Component::Prefix` traversal check on Windows.
- **Expand `tests/llvm_parity.rs`**: Add parity tests covering every fixed case (`G.field`, `local orig = type; type = ...`, conditional `custom or print`, `print(fn)`, `for i = 1, 5, 0`, `i64::MAX` loops, `t[2.0^63]`, `next(t, 1.0)`, 105 sibling closures / depth-12 closures, generic `for` returning two tables, 0-arg varargs).

---

## 6. Verification Plan (Per Batch via GitHub Actions)

Each batch lands as its own commit/PR-ready change set and must pass all jobs in `.github/workflows/rust.yml`:
1. `Format check` (`cargo fmt --all -- --check` + `nyk_rt`)
2. `Clippy lint` (`--all-targets --all-features -- -D warnings` + `nyk_rt`)
3. `Build & test` (Linux with `NEYUKI_REQUIRE_LLVM=1`, macOS, Windows + `nyk_rt`)
4. `Release threaded interpreter` (Linux stable & MSRV 1.98 + `check_tail_calls.py`, macOS, Windows + `long_loops.nyk`)
5. `Fuzz` (file, tree, vm, libs, memory)
6. `Dependency audit` (`cargo-deny`)
7. `Lint bundled libraries` (`neyuki lint --json lib/*.nyk` == `[]`)

---

## 7. Left to the Builder

- Exact helper function names, internal module splits, and error message wording (must remain consistent with existing diagnostic styles).
- Exact placement of new unit tests vs `.nyk` regression files in `tests/`.
- Choosing between `Option`-wrapped fields vs dedicated `vm_id`-tagged entries for per-VM handle isolation in Batch 1C, provided cross-VM handle forgery is impossible and handles drop on `VM::drop`.
- Minor cleanup of existing `lib/*.nyk` files if enabling call-site argument checking in Batch 1B surfaces latent type mismatches in bundled libraries.
