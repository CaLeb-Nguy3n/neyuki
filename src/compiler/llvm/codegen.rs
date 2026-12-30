//! Lowers CFG-based [`MirBody`] functions into LLVM IR SSA instructions.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write;

use num_bigint::BigInt;
use num_traits::ToPrimitive;

use crate::ast::op::{BinOp, UnOp};
use crate::compiler::llvm::debug::{self, DebugInfo};
use crate::compiler::llvm::runtime::RuntimeMode;
use crate::compiler::llvm::types::{LlvmTypeHint, format_llvm_cstring, sanitize_ident};
use crate::compiler::mir::{
    BasicBlockId, LocalId, LocalKind, MirBody, MirConst, MirProgram, MirSpreadSource, Operand,
    Place, Projection, Rvalue, StatementKind, TerminatorKind,
};

#[derive(Clone, Debug)]
struct DirectFnInfo {
    symbol: String,
    num_params: u8,
    has_upvalues: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KnownTarget {
    Unassigned,
    /// Provably holds a closure of `target_scope`. `self_env` is true only
    /// when loaded inside `target_scope` from an upvalue pointing to its own
    /// defining local in its immediate parent, so `%env` already matches.
    Known {
        target_scope: usize,
        self_env: bool,
    },
    Dynamic,
}

impl KnownTarget {
    fn join(self, other: Self) -> Self {
        if self == other {
            return self;
        }
        match (self, other) {
            (Self::Unassigned, x) | (x, Self::Unassigned) => x,
            (
                Self::Known {
                    target_scope: a,
                    self_env: sa,
                },
                Self::Known {
                    target_scope: b,
                    self_env: sb,
                },
            ) if a == b => Self::Known {
                target_scope: a,
                self_env: sa && sb,
            },
            _ => Self::Dynamic,
        }
    }
}

/// Whether `body` has fixed arity and always returns a single value, so it can
/// be entered via a direct `%NykVal (...)` fast path.
fn is_direct_eligible(body: &MirBody) -> bool {
    !body.is_vararg
        && body.blocks.iter().all(|bb| match &bb.terminator {
            TerminatorKind::Return(ops) => ops.len() <= 1,
            TerminatorKind::SpreadReturn { .. } => false,
            _ => true,
        })
}

pub struct LlvmModuleCollector {
    pub string_literals: Vec<(String, String, usize)>,
    string_map: HashMap<String, usize>,
    pub user_globals: BTreeSet<String>,
    /// The variable that keeps each integer literal beyond 64 bits, once
    /// `__nyk_bigint` has made it.
    pub bigint_caches: BTreeSet<String>,
    /// For each place that reads or writes a field by name, the position
    /// it looks at first (see `field_site`).
    pub field_sites: Vec<u32>,
    /// For each field name, how many of the program's structs have it at
    /// each position (see `MirProgram::structs`).
    field_slots: HashMap<String, BTreeMap<u32, usize>>,
    /// The symbol of each nested function, by module, scope and index.
    pub fn_names: HashMap<(usize, usize, usize), String>,
    /// Unique child scope ID allocated for each nested function.
    child_scopes: HashMap<(usize, usize, usize), usize>,
    /// Nested functions eligible for direct `%NykVal` calls, by `(module, scope_id)`.
    direct_fns: HashMap<(usize, usize), DirectFnInfo>,
    /// Locals proven to hold a single closure target, by `(module, scope_id, local)`.
    known_locals: HashMap<(usize, usize, LocalId), KnownTarget>,
    next_scope_id: usize,
    /// The line tables, when the build has them.
    pub debug: Option<DebugInfo>,
}

impl LlvmModuleCollector {
    pub fn new() -> Self {
        Self {
            string_literals: Vec::new(),
            string_map: HashMap::new(),
            user_globals: BTreeSet::new(),
            bigint_caches: BTreeSet::new(),
            field_sites: Vec::new(),
            field_slots: HashMap::new(),
            fn_names: HashMap::new(),
            child_scopes: HashMap::new(),
            direct_fns: HashMap::new(),
            known_locals: HashMap::new(),
            next_scope_id: 1,
            debug: None,
        }
    }

    /// The symbol of the constant for `s` (see [`emit_string_constants`]) and
    /// the size of its bytes with the NUL.
    pub fn intern_string(&mut self, s: &str) -> (String, usize) {
        if let Some(&idx) = self.string_map.get(s) {
            let entry = &self.string_literals[idx];
            return (entry.0.clone(), entry.2);
        }
        let idx = self.string_literals.len();
        let sym = format!("@.str.{}", idx);
        let (escaped, len) = format_llvm_cstring(s);
        self.string_literals.push((sym.clone(), escaped, len));
        self.string_map.insert(s.to_string(), idx);
        (sym, len)
    }

    /// A pointer to the NUL-terminated bytes of the constant for `s`, for the
    /// runtime functions that take a C string.
    pub fn intern_name(&mut self, s: &str) -> String {
        let (sym, _) = self.intern_string(s);
        format!("getelementptr inbounds (i8, ptr {sym}, i64 8)")
    }

    /// The variable of one more place that reads or writes the field `name`,
    /// which remembers the position it last found it at. It starts at the
    /// position the structs of the program keep `name` at, so that the first
    /// instance it sees is found there too.
    fn field_site(&mut self, name: &str) -> String {
        self.field_sites.push(self.field_slot(name).unwrap_or(0));
        format!("@.site.{}", self.field_sites.len() - 1)
    }

    /// The position of the field `name` in an instance of a struct of the
    /// program, with the optional fields before it left out: the one most
    /// structs that have the field keep it at, the first of those on a tie,
    /// or `None` when no struct has it.
    pub fn field_slot(&self, name: &str) -> Option<u32> {
        let slots = self.field_slots.get(name)?;
        let most = slots.values().copied().max()?;
        slots
            .iter()
            .find(|&(_, &count)| count == most)
            .map(|(&slot, _)| slot)
    }

    /// Collects module `module` of the program (0 is the entry script).
    pub fn collect_program(&mut self, prog: &MirProgram, module: usize) {
        for fields in &prog.structs {
            // An optional field is taken to be left out, which moves the
            // fields after it up by one.
            let mut slot = 0u32;
            for (name, optional) in fields {
                *self
                    .field_slots
                    .entry(name.clone())
                    .or_default()
                    .entry(slot)
                    .or_default() += 1;
                if !optional {
                    slot = slot.saturating_add(1);
                }
            }
        }
        self.collect_body(&prog.main, module, 0);
        self.analyze_known_callees(&prog.main, module);
    }

    fn collect_body(&mut self, body: &MirBody, module: usize, scope_id: usize) {
        for (idx, child) in body.functions.iter().enumerate() {
            let child_scope = self.next_scope_id;
            self.next_scope_id += 1;
            let child_name = format!(
                "@{}_{}_{}_{}",
                fn_prefix(module),
                scope_id,
                idx,
                sanitize_ident(child.name.as_deref().unwrap_or("anon"))
            );
            self.fn_names
                .insert((module, scope_id, idx), child_name.clone());
            self.child_scopes
                .insert((module, scope_id, idx), child_scope);
            if is_direct_eligible(child) {
                self.direct_fns.insert(
                    (module, child_scope),
                    DirectFnInfo {
                        symbol: child_name,
                        num_params: child.num_params,
                        has_upvalues: !child.upvalues.is_empty(),
                    },
                );
            }
            self.collect_body(child, module, child_scope);
        }
        for bb in &body.blocks {
            for stmt in &bb.statements {
                if let StatementKind::SetGlobal { name, .. } = &stmt.kind {
                    self.user_globals.insert(name.clone());
                }
            }
        }
    }

    /// Computes which locals across `main` and its nested functions provably
    /// hold a single closure target, tracking transitive upvalues and mutations.
    fn analyze_known_callees(&mut self, main: &MirBody, module: usize) {
        struct FlatScope<'a> {
            scope_id: usize,
            parent_scope: Option<usize>,
            body: &'a MirBody,
            upvalue_targets: Vec<Option<(usize, LocalId)>>,
        }

        fn flatten<'a>(
            collector: &LlvmModuleCollector,
            module: usize,
            scope_id: usize,
            parent_idx: Option<usize>,
            body: &'a MirBody,
            out: &mut Vec<FlatScope<'a>>,
        ) {
            let idx = out.len();
            let parent_scope = parent_idx.map(|p| out[p].scope_id);
            let upvalue_targets = match parent_idx {
                Some(p) => body
                    .upvalues
                    .iter()
                    .map(|u| {
                        if u.in_stack {
                            u.parent_local.map(|l| (p, l))
                        } else {
                            out[p]
                                .upvalue_targets
                                .get(u.index as usize)
                                .copied()
                                .flatten()
                        }
                    })
                    .collect(),
                None => Vec::new(),
            };
            out.push(FlatScope {
                scope_id,
                parent_scope,
                body,
                upvalue_targets,
            });
            for (fn_idx, child) in body.functions.iter().enumerate() {
                if let Some(&child_scope) = collector.child_scopes.get(&(module, scope_id, fn_idx))
                {
                    flatten(collector, module, child_scope, Some(idx), child, out);
                }
            }
        }

        let mut scopes = Vec::new();
        flatten(self, module, 0, None, main, &mut scopes);

        let mut state: Vec<Vec<KnownTarget>> = scopes
            .iter()
            .map(|s| {
                s.body
                    .locals
                    .iter()
                    .map(|decl| {
                        if decl.kind == LocalKind::Arg {
                            KnownTarget::Dynamic
                        } else {
                            KnownTarget::Unassigned
                        }
                    })
                    .collect()
            })
            .collect();

        let eval_op = |state: &[Vec<KnownTarget>], fn_idx: usize, op: &Operand| -> KnownTarget {
            match op {
                Operand::Copy(p) | Operand::Move(p) if p.projections.is_empty() => state[fn_idx]
                    .get(p.local.0 as usize)
                    .copied()
                    .unwrap_or(KnownTarget::Dynamic),
                _ => KnownTarget::Dynamic,
            }
        };

        let join_slot = |state: &mut [Vec<KnownTarget>],
                         fn_idx: usize,
                         local: LocalId,
                         val: KnownTarget|
         -> bool {
            let lidx = local.0 as usize;
            if let Some(slot) = state[fn_idx].get_mut(lidx) {
                let next = slot.join(val);
                if next != *slot {
                    *slot = next;
                    return true;
                }
            }
            false
        };

        let mut changed = true;
        while changed {
            changed = false;
            for fn_idx in 0..scopes.len() {
                let scope_id = scopes[fn_idx].scope_id;
                let parent_scope = scopes[fn_idx].parent_scope;
                let body = scopes[fn_idx].body;
                for bb in &body.blocks {
                    for stmt in &bb.statements {
                        match &stmt.kind {
                            StatementKind::Assign(place, rvalue)
                                if place.projections.is_empty() =>
                            {
                                let val = match rvalue {
                                    Rvalue::Closure { fn_idx: child, .. } => self
                                        .child_scopes
                                        .get(&(module, scope_id, *child))
                                        .copied()
                                        .map_or(KnownTarget::Dynamic, |target_scope| {
                                            KnownTarget::Known {
                                                target_scope,
                                                self_env: false,
                                            }
                                        }),
                                    Rvalue::Use(op) => eval_op(&state, fn_idx, op),
                                    Rvalue::Upvalue(up_idx) => {
                                        if let Some((owner_idx, owner_local)) = scopes[fn_idx]
                                            .upvalue_targets
                                            .get(*up_idx as usize)
                                            .copied()
                                            .flatten()
                                        {
                                            let owner_val = state[owner_idx]
                                                .get(owner_local.0 as usize)
                                                .copied()
                                                .unwrap_or(KnownTarget::Dynamic);
                                            match owner_val {
                                                KnownTarget::Known { target_scope, .. } => {
                                                    let owner_scope = scopes[owner_idx].scope_id;
                                                    let self_env = target_scope == scope_id
                                                        && parent_scope == Some(owner_scope);
                                                    KnownTarget::Known {
                                                        target_scope,
                                                        self_env,
                                                    }
                                                }
                                                other => other,
                                            }
                                        } else {
                                            KnownTarget::Dynamic
                                        }
                                    }
                                    _ => KnownTarget::Dynamic,
                                };
                                if join_slot(&mut state, fn_idx, place.local, val) {
                                    changed = true;
                                }
                            }
                            StatementKind::SetUpval { index, value } => {
                                if let Some((owner_idx, owner_local)) = scopes[fn_idx]
                                    .upvalue_targets
                                    .get(*index as usize)
                                    .copied()
                                    .flatten()
                                {
                                    let val = match eval_op(&state, fn_idx, value) {
                                        KnownTarget::Known { target_scope, .. } => {
                                            KnownTarget::Known {
                                                target_scope,
                                                self_env: false,
                                            }
                                        }
                                        other => other,
                                    };
                                    if join_slot(&mut state, owner_idx, owner_local, val) {
                                        changed = true;
                                    }
                                }
                            }
                            StatementKind::VarargMany(dsts) => {
                                for &d in dsts {
                                    if join_slot(&mut state, fn_idx, d, KnownTarget::Dynamic) {
                                        changed = true;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    match &bb.terminator {
                        TerminatorKind::Call { dsts, .. }
                        | TerminatorKind::SpreadCall { dsts, .. } => {
                            for &d in dsts {
                                if join_slot(&mut state, fn_idx, d, KnownTarget::Dynamic) {
                                    changed = true;
                                }
                            }
                        }
                        TerminatorKind::ForPrep { base, loop_var, .. } => {
                            if join_slot(&mut state, fn_idx, *base, KnownTarget::Dynamic) {
                                changed = true;
                            }
                            if join_slot(&mut state, fn_idx, *loop_var, KnownTarget::Dynamic) {
                                changed = true;
                            }
                        }
                        TerminatorKind::TForStep { vars, .. } => {
                            for &v in vars {
                                if join_slot(&mut state, fn_idx, v, KnownTarget::Dynamic) {
                                    changed = true;
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }

        for (fn_idx, scope) in scopes.iter().enumerate() {
            for (lidx, &target) in state[fn_idx].iter().enumerate() {
                if matches!(target, KnownTarget::Known { .. }) {
                    self.known_locals
                        .insert((module, scope.scope_id, LocalId(lidx as u32)), target);
                }
            }
        }
    }
}

/// The prefix of the function symbols of module `module`. Every module of a
/// program shares one LLVM module, so their symbols must not clash; the
/// entry script keeps the plain `nyk_fn` names.
pub fn fn_prefix(module: usize) -> String {
    if module == 0 {
        "nyk_fn".to_string()
    } else {
        format!("nyk_m{}_fn", module)
    }
}

/// The symbol of the chunk of module `module`.
pub fn main_symbol(module: usize) -> String {
    if module == 0 {
        "nyk_main".to_string()
    } else {
        format!("nyk_m{}_main", module)
    }
}

impl Default for LlvmModuleCollector {
    fn default() -> Self {
        Self::new()
    }
}

/// An argument of a call into the runtime.
enum RtArg<'s> {
    /// A `%NykVal` register, passed as its tag and raw bits.
    Val(&'s str),
    /// A pointer register or global.
    Ptr(&'s str),
    I32(usize),
}

/// The values a trailing call or `...` produces.
struct Spread {
    /// Whether they are the function's own varargs (see `emit_body`) rather
    /// than the results of a call, which are in the return area.
    in_args: bool,
    /// How many, as an `i32` register.
    count: String,
}

pub struct FunctionEmitter<'a> {
    collector: &'a mut LlvmModuleCollector,
    module: usize,
    scope_id: usize,
    runtime: RuntimeMode,
    next_tmp: usize,
    out: String,
    /// Locals that a closure captures. They live in heap cells (see
    /// `emit_body`), and their `%cell_N` slot holds the cell's pointer.
    boxed: HashSet<LocalId>,
    /// The locals that hold a string constant at this point of the block.
    names: HashMap<LocalId, String>,
    /// For each child function, where each of its upvalues comes from when
    /// a closure of it is made: `None` for a local of this function (named
    /// by the `Closure` rvalue), `Some(i)` for this function's upvalue `i`.
    child_upvalue_sources: Vec<Vec<Option<u8>>>,
    /// `alloca`s that belong in the entry block, spliced in by `emit_body`
    /// so that every stack slot is allocated once per call, where mem2reg
    /// and SROA expect it, rather than at the instruction that needs it.
    entry_allocas: String,
    /// The slot that every runtime call of this function writes its result
    /// to, once there is one. The garbage collector takes what is in a
    /// stack slot for a value in use, so with a slot per call each would
    /// keep the last result of that call alive until the function returns.
    result_slot: Option<String>,
    /// The size of `%argv`, the array this function passes arguments in,
    /// shared by its calls for the same reason.
    argv_len: usize,
    next_label: usize,
    /// For each numeric `for`, by its base local: the locals of its limit,
    /// step and loop variable, which `ForPrep` names and `ForLoop` does not.
    /// They need not follow the base, as evaluating the limit or the step
    /// may allocate temporaries.
    for_locals: HashMap<LocalId, (LocalId, LocalId, LocalId)>,
    /// Per-loop `i1` stack slot set by `ForPrep` so `ForLoop` uses the initial
    /// value on the first iteration instead of pre-subtracting `step`.
    for_first: HashMap<LocalId, String>,
    /// The source line of the statement being emitted.
    line: u32,
}

impl<'a> FunctionEmitter<'a> {
    pub fn new(
        collector: &'a mut LlvmModuleCollector,
        module: usize,
        scope_id: usize,
        runtime: RuntimeMode,
    ) -> Self {
        Self {
            collector,
            module,
            scope_id,
            runtime,
            next_tmp: 0,
            out: String::new(),
            boxed: HashSet::new(),
            names: HashMap::new(),
            child_upvalue_sources: Vec::new(),
            entry_allocas: String::new(),
            result_slot: None,
            argv_len: 0,
            next_label: 0,
            for_locals: HashMap::new(),
            for_first: HashMap::new(),
            line: 0,
        }
    }

    /// A fresh label suffix for the blocks one call site emits.
    fn label_id(&mut self) -> usize {
        let id = self.next_label;
        self.next_label += 1;
        id
    }

    /// Allocates `ty` in the entry block and returns the pointer register.
    fn entry_alloca(&mut self, ty: &str) -> String {
        let p = self.tmp();
        let _ = writeln!(self.entry_allocas, "  {} = alloca {}", p, ty);
        p
    }

    /// Lowers `args` to the parameter list of a runtime function: a value
    /// becomes its tag and raw bits (see the ABI notes in runtime.rs).
    fn rt_params(&mut self, args: &[RtArg]) -> String {
        let mut params = Vec::with_capacity(args.len());
        for arg in args {
            match arg {
                RtArg::Val(v) => {
                    let tag = self.tmp();
                    let _ = writeln!(self.out, "  {} = extractvalue %NykVal {}, 0", tag, v);
                    let raw = self.tmp();
                    let _ = writeln!(self.out, "  {} = extractvalue %NykVal {}, 1", raw, v);
                    params.push(format!("i8 zeroext {}, i64 {}", tag, raw));
                }
                RtArg::Ptr(p) => params.push(format!("ptr {}", p)),
                RtArg::I32(n) => params.push(format!("i32 {}", n)),
            }
        }
        params.join(", ")
    }

    /// Calls the runtime function `func`, which returns a value through an
    /// out-pointer, and returns the register holding that value.
    fn rt_call(&mut self, func: &str, args: &[RtArg]) -> String {
        let params = self.rt_params(args);
        let slot = match &self.result_slot {
            Some(slot) => slot.clone(),
            None => {
                let slot = self.entry_alloca("%NykVal");
                self.result_slot = Some(slot.clone());
                slot
            }
        };
        let sep = if params.is_empty() { "" } else { ", " };
        let _ = writeln!(
            self.out,
            "  call void @{}(ptr {}{}{})",
            func, slot, sep, params
        );
        let res = self.tmp();
        let _ = writeln!(self.out, "  {} = load %NykVal, ptr {}", res, slot);
        res
    }

    /// Calls the runtime function `func`, which returns nothing.
    fn rt_call_void(&mut self, func: &str, args: &[RtArg]) {
        let params = self.rt_params(args);
        let _ = writeln!(self.out, "  call void @{}({})", func, params);
    }

    /// Like [`Self::rt_call`], for a runtime function that returns a pointer.
    fn rt_call_ptr(&mut self, func: &str, args: &[RtArg]) -> String {
        let params = self.rt_params(args);
        let res = self.tmp();
        let _ = writeln!(self.out, "  {} = call ptr @{}({})", res, func, params);
        res
    }

    /// Calls `callee` with the `argc` arguments at `argv` (see "Calls and
    /// multiple values" in runtime.rs) and returns the register holding the
    /// number of results, which are in the return area. A function value
    /// (tag 6) is called directly through its pointer, the `print` builtin
    /// (tag 7) prints, and anything else goes to `__nyk_call_dyn`, for the
    /// runtime to call natives, tables with `__call` and so on.
    ///
    /// `args` are the call's fixed arguments. A single one that is moved is a
    /// table only the call has, which `__nyk_call_owned` tells the runtime.
    fn emit_call(&mut self, callee: &str, argv: &str, argc: &str, args: &[Operand]) -> String {
        let id = self.label_id();
        let lbl_direct = format!("call_dir_{}", id);
        let lbl_dyn = format!("call_dyn_{}", id);
        let lbl_prt = format!("call_prt_{}", id);
        let lbl_ext = format!("call_ext_{}", id);
        let lbl_join = format!("call_join_{}", id);

        let tag = self.tmp();
        let _ = writeln!(self.out, "  {} = extractvalue %NykVal {}, 0", tag, callee);
        let is_fn = self.tmp();
        let _ = writeln!(self.out, "  {} = icmp eq i8 {}, 6", is_fn, tag);
        let _ = writeln!(
            self.out,
            "  br i1 {}, label %{}, label %{}",
            is_fn, lbl_direct, lbl_dyn
        );

        // Direct function-pointer invocation path
        let _ = writeln!(self.out, "{}:", lbl_direct);
        let raw_ptr = self.tmp();
        let _ = writeln!(
            self.out,
            "  {} = extractvalue %NykVal {}, 1",
            raw_ptr, callee
        );
        // A function value points to its closure object, whose first word is
        // the code; the object itself is the callee's hidden `%env`.
        let env = self.tmp();
        let _ = writeln!(self.out, "  {} = inttoptr i64 {} to ptr", env, raw_ptr);
        let fn_ptr = self.tmp();
        let _ = writeln!(self.out, "  {} = load ptr, ptr {}", fn_ptr, env);
        let direct_n = self.tmp();
        let _ = writeln!(
            self.out,
            "  {} = call i32 {}(ptr {}, ptr {}, i32 {})",
            direct_n, fn_ptr, env, argv, argc
        );
        let _ = writeln!(self.out, "  br label %{}", lbl_join);

        // Dynamic fallback path: prints if tag == 7, else __nyk_call_dyn
        let _ = writeln!(self.out, "{}:", lbl_dyn);
        let is_prt = self.tmp();
        let _ = writeln!(self.out, "  {} = icmp eq i8 {}, 7", is_prt, tag);
        let _ = writeln!(
            self.out,
            "  br i1 {}, label %{}, label %{}",
            is_prt, lbl_prt, lbl_ext
        );

        let _ = writeln!(self.out, "{}:", lbl_prt);
        let _ = writeln!(
            self.out,
            "  call void @__nyk_print_list(ptr {}, i32 {})",
            argv, argc
        );
        let _ = writeln!(self.out, "  br label %{}", lbl_join);

        let _ = writeln!(self.out, "{}:", lbl_ext);
        let params = self.rt_params(&[RtArg::Val(callee)]);
        let dyn_n = self.tmp();
        let runtime_call = match args {
            [Operand::Move(_)] if argc == "1" => "__nyk_call_owned",
            _ => "__nyk_call_dyn",
        };
        let _ = writeln!(
            self.out,
            "  {} = call i32 @{}({}, i32 {}, ptr {})",
            dyn_n, runtime_call, params, argc, argv
        );
        let _ = writeln!(self.out, "  br label %{}", lbl_join);

        let _ = writeln!(self.out, "{}:", lbl_join);
        let merged = self.tmp();
        let _ = writeln!(
            self.out,
            "  {} = phi i32 [ {}, %{} ], [ 0, %{} ], [ {}, %{} ]",
            merged, direct_n, lbl_direct, lbl_prt, dyn_n, lbl_ext
        );
        merged
    }

    /// Stores `args` into the function's argument array and returns a
    /// pointer to it (`null` when there are none). They are evaluated by
    /// now, so no other call needs the array before this one returns.
    fn emit_argv(&mut self, args: &[String]) -> String {
        if args.is_empty() {
            return "null".to_string();
        }
        self.argv_len = self.argv_len.max(args.len());
        self.store_values("%argv", args);
        "%argv".to_string()
    }

    /// The size in bytes of a `%NykVal`, as a register.
    fn val_size(&mut self) -> String {
        let end = self.tmp();
        let _ = writeln!(
            self.out,
            "  {} = getelementptr %NykVal, ptr null, i64 1",
            end
        );
        let size = self.tmp();
        let _ = writeln!(self.out, "  {} = ptrtoint ptr {} to i64", size, end);
        size
    }

    /// Evaluates a spread source: runs the call, or reads `...`.
    fn eval_spread(&mut self, source: &MirSpreadSource) -> Spread {
        match source {
            MirSpreadSource::Call {
                callee,
                args,
                trailing,
            } => {
                let (callee, argv, argc, saved_sp) =
                    self.eval_call_parts(callee, args, trailing.as_deref());
                let count = self.emit_call(&callee, &argv, &argc, args);
                self.restore_stack(saved_sp);
                Spread {
                    in_args: false,
                    count,
                }
            }
            MirSpreadSource::Vararg => Spread {
                in_args: true,
                count: "%va_n".to_string(),
            },
            MirSpreadSource::Deferred => Spread {
                in_args: false,
                count: self.run_defers(),
            },
        }
    }

    /// Runs the deferred calls of the innermost block that has some and
    /// returns how many values it leaves in the return area.
    fn run_defers(&mut self) -> String {
        let count = self.tmp();
        let _ = writeln!(self.out, "  {} = call i32 @__nyk_run_defers()", count);
        count
    }

    /// Passes `values`, then those of `trailing`, to the runtime function
    /// `func` as two counts and arrays, after `first`.
    fn emit_deferred_values(
        &mut self,
        func: &str,
        first: &str,
        values: &[Operand],
        trailing: Option<&MirSpreadSource>,
    ) {
        let vals: Vec<String> = values.iter().map(|v| self.eval_operand(v)).collect();
        let (more_n, more) = match trailing {
            Some(source) => {
                let spread = self.eval_spread(source);
                let ptr = self.spread_ptr(&spread);
                (spread.count, ptr)
            }
            None => ("0".to_string(), "null".to_string()),
        };
        let argv = self.emit_argv(&vals);
        let _ = writeln!(
            self.out,
            "  call void @{}({}i32 {}, ptr {}, i32 {}, ptr {})",
            func,
            first,
            vals.len(),
            argv,
            more_n,
            more
        );
    }

    /// A pointer to the values of `spread`, valid until the next call.
    fn spread_ptr(&mut self, spread: &Spread) -> String {
        if spread.in_args {
            "%va_base".to_string()
        } else {
            self.rt_call_ptr("__nyk_ret_buf", &[RtArg::I32(0)])
        }
    }

    /// Undoes the stack allocation of a call's argument array, if it made one.
    fn restore_stack(&mut self, saved_sp: Option<String>) {
        if let Some(sp) = saved_sp {
            let _ = writeln!(self.out, "  call void @llvm.stackrestore.p0(ptr {})", sp);
        }
    }

    /// Evaluates a callee and its arguments in order, then a `trailing`
    /// spread source, whose values all become arguments. Returns the callee,
    /// the argument array, the argument count (a number or a register) and,
    /// when the array was allocated on the stack, the stack pointer to
    /// restore after the call.
    fn eval_call_parts(
        &mut self,
        callee: &Operand,
        args: &[Operand],
        trailing: Option<&MirSpreadSource>,
    ) -> (String, String, String, Option<String>) {
        let c_val = self.eval_operand(callee);
        let arg_vals: Vec<String> = args.iter().map(|a| self.eval_operand(a)).collect();
        let Some(src) = trailing else {
            let argv = self.emit_argv(&arg_vals);
            return (c_val, argv, arg_vals.len().to_string(), None);
        };
        let spread = self.eval_spread(src);
        let src_ptr = self.spread_ptr(&spread);
        // The number of arguments is only known now, so the array is
        // allocated here and freed after the call.
        let sp = self.tmp();
        let _ = writeln!(self.out, "  {} = call ptr @llvm.stacksave.p0()", sp);
        let fixed = arg_vals.len();
        let total = self.tmp();
        let _ = writeln!(
            self.out,
            "  {} = add i32 {}, {}",
            total, fixed, spread.count
        );
        let total_z = self.tmp();
        let _ = writeln!(self.out, "  {} = zext i32 {} to i64", total_z, total);
        let argv = self.tmp();
        let _ = writeln!(self.out, "  {} = alloca %NykVal, i64 {}", argv, total_z);
        self.store_values(&argv, &arg_vals);
        self.copy_values(&argv, fixed, &src_ptr, &spread.count);
        (c_val, argv, total, Some(sp))
    }

    /// Stores `vals` as the first elements of the value array `base`.
    fn store_values(&mut self, base: &str, vals: &[String]) {
        for (i, v) in vals.iter().enumerate() {
            let slot = self.tmp();
            let _ = writeln!(
                self.out,
                "  {} = getelementptr %NykVal, ptr {}, i64 {}",
                slot, base, i
            );
            let _ = writeln!(self.out, "  store %NykVal {}, ptr {}", v, slot);
        }
    }

    /// Copies the `count` values at `src` to the value array `base`, from
    /// element `at` on. The arrays may overlap. Skips `llvm.memmove` when
    /// `count == 0` because `src` or `base` may be null for empty spreads.
    fn copy_values(&mut self, base: &str, at: usize, src: &str, count: &str) {
        let id = self.label_id();
        let lbl_copy = format!("copy_do_{}", id);
        let lbl_done = format!("copy_done_{}", id);
        let nz = self.tmp();
        let _ = writeln!(self.out, "  {} = icmp ne i32 {}, 0", nz, count);
        let _ = writeln!(
            self.out,
            "  br i1 {}, label %{}, label %{}",
            nz, lbl_copy, lbl_done
        );
        let _ = writeln!(self.out, "{}:", lbl_copy);
        let dst = self.tmp();
        let _ = writeln!(
            self.out,
            "  {} = getelementptr %NykVal, ptr {}, i64 {}",
            dst, base, at
        );
        let size = self.val_size();
        let count_z = self.tmp();
        let _ = writeln!(self.out, "  {} = zext i32 {} to i64", count_z, count);
        let bytes = self.tmp();
        let _ = writeln!(self.out, "  {} = mul i64 {}, {}", bytes, count_z, size);
        let _ = writeln!(
            self.out,
            "  call void @llvm.memmove.p0.p0.i64(ptr {}, ptr {}, i64 {}, i1 false)",
            dst, src, bytes
        );
        let _ = writeln!(self.out, "  br label %{}", lbl_done);
        let _ = writeln!(self.out, "{}:", lbl_done);
    }

    /// Reads the first `want` results of the call that returned `count`
    /// results, nil where there are fewer.
    fn read_results(&mut self, count: &str, want: usize) -> Vec<String> {
        if want == 0 {
            return Vec::new();
        }
        let area = self.rt_call_ptr("__nyk_ret_buf", &[RtArg::I32(0)]);
        (0..want).map(|i| self.list_get(&area, count, i)).collect()
    }

    /// Element `i` of the `n` values at `ptr`, nil past the end.
    fn list_get(&mut self, ptr: &str, n: &str, i: usize) -> String {
        let v = self.tmp();
        let _ = writeln!(
            self.out,
            "  {} = call %NykVal @__nyk_list_get(ptr {}, i32 {}, i32 {})",
            v, ptr, n, i
        );
        v
    }

    /// Stores each of `vals` in the local of the same position of `dsts`,
    /// nil in the locals past the end of `vals`.
    fn store_call_results(&mut self, dsts: &[LocalId], vals: &[String]) {
        for (i, dst) in dsts.iter().enumerate() {
            let v = match vals.get(i) {
                Some(v) => v.clone(),
                None => {
                    let nil = self.tmp();
                    let _ = writeln!(self.out, "  {} = call %NykVal @__nyk_mk_nil()", nil);
                    nil
                }
            };
            self.store_local(*dst, &v);
        }
    }

    /// Returns `vals`, followed by the `spread` values if there is one: the
    /// results go to the return area and the function returns their count.
    fn emit_return(&mut self, vals: &[String], spread: Option<&Spread>) {
        let Some(spread) = spread else {
            let n = vals.len();
            if n > 0 {
                let area = self.rt_call_ptr("__nyk_ret_buf", &[RtArg::I32(n)]);
                self.store_values(&area, vals);
            }
            let _ = writeln!(self.out, "  ret i32 {}", n);
            return;
        };
        let total = self.tmp();
        let _ = writeln!(
            self.out,
            "  {} = add i32 {}, {}",
            total,
            vals.len(),
            spread.count
        );
        // Reserving room may move the area, and with it the results of a
        // call, so the values to copy are taken from the new area.
        let area = self.tmp();
        let _ = writeln!(
            self.out,
            "  {} = call ptr @__nyk_ret_buf(i32 {})",
            area, total
        );
        let src = if spread.in_args {
            "%va_base".to_string()
        } else {
            area.clone()
        };
        self.copy_values(&area, vals.len(), &src, &spread.count);
        self.store_values(&area, vals);
        let _ = writeln!(self.out, "  ret i32 {}", total);
    }

    fn tmp(&mut self) -> String {
        let id = self.next_tmp;
        self.next_tmp += 1;
        format!("%t{}", id)
    }

    fn slot(id: LocalId) -> String {
        format!("%slot_{}", id.0)
    }

    fn cell_slot(id: LocalId) -> String {
        format!("%cell_{}", id.0)
    }

    /// The address that holds local `id`'s value: its stack slot, or for a
    /// captured local the heap cell its `%cell_N` slot points to now.
    fn slot_ptr(&mut self, id: LocalId) -> String {
        if !self.boxed.contains(&id) {
            return Self::slot(id);
        }
        let p = self.tmp();
        let _ = writeln!(self.out, "  {} = load ptr, ptr {}", p, Self::cell_slot(id));
        p
    }

    /// Stores `val` into local `id`.
    fn store_local(&mut self, id: LocalId, val: &str) {
        let p = self.slot_ptr(id);
        let _ = writeln!(self.out, "  store %NykVal {}, ptr {}", val, p);
    }

    /// Allocates a fresh cell holding `val` and returns its pointer.
    fn new_cell(&mut self, val: &str) -> String {
        let tag = self.tmp();
        let _ = writeln!(self.out, "  {} = extractvalue %NykVal {}, 0", tag, val);
        let raw = self.tmp();
        let _ = writeln!(self.out, "  {} = extractvalue %NykVal {}, 1", raw, val);
        let cell = self.tmp();
        let _ = writeln!(
            self.out,
            "  {} = call ptr @__nyk_cell_new(i8 zeroext {}, i64 {})",
            cell, tag, raw
        );
        cell
    }

    fn bb_name(id: BasicBlockId) -> String {
        format!("bb{}", id.0)
    }

    fn emit_string_ptr(&mut self, s: &str) -> String {
        let (sym, len) = self.collector.intern_string(s);
        let p = self.tmp();
        let _ = writeln!(
            self.out,
            "  {} = getelementptr inbounds <{{ i64, [{} x i8] }}>, ptr {}, i32 0, i32 1, i64 0",
            p, len, sym
        );
        p
    }

    fn eval_const(&mut self, c: &MirConst) -> String {
        let dst = self.tmp();
        match c {
            MirConst::Nil => {
                let _ = writeln!(self.out, "  {} = call %NykVal @__nyk_mk_nil()", dst);
            }
            MirConst::Bool(b) => {
                let _ = writeln!(
                    self.out,
                    "  {} = call %NykVal @__nyk_mk_bool(i1 {})",
                    dst, b
                );
            }
            MirConst::Int(bi) if self.runtime == RuntimeMode::Extern && bi.to_i64().is_none() => {
                let digits = bi.to_string();
                let (sym, _) = self.collector.intern_string(&digits);
                let cache = format!("{}.bigint", sym);
                self.collector.bigint_caches.insert(cache.clone());
                let digits = self.emit_string_ptr(&digits);
                return self.rt_call("__nyk_bigint", &[RtArg::Ptr(&cache), RtArg::Ptr(&digits)]);
            }
            MirConst::Int(bi) => {
                let v = wrap_to_i64(bi);
                let _ = writeln!(
                    self.out,
                    "  {} = call %NykVal @__nyk_mk_int(i64 {})",
                    dst, v
                );
            }
            MirConst::Float(f) => {
                let _ = writeln!(
                    self.out,
                    "  {} = call %NykVal @__nyk_mk_float(double 0x{:016X})",
                    dst,
                    f.to_bits()
                );
            }
            MirConst::String(s) => {
                let ptr = self.emit_string_ptr(s);
                let _ = writeln!(
                    self.out,
                    "  {} = call %NykVal @__nyk_mk_str(ptr {})",
                    dst, ptr
                );
            }
        }
        dst
    }

    fn eval_place(&mut self, place: &Place) -> String {
        let src = self.slot_ptr(place.local);
        let mut cur = self.tmp();
        let _ = writeln!(self.out, "  {} = load %NykVal, ptr {}", cur, src);
        for proj in &place.projections {
            cur = self.read_projection(&cur, proj);
        }
        cur
    }

    fn store_place(&mut self, place: &Place, val_reg: &str) {
        if place.projections.is_empty() {
            self.store_local(place.local, val_reg);
            return;
        }
        let src = self.slot_ptr(place.local);
        let mut cur = self.tmp();
        let _ = writeln!(self.out, "  {} = load %NykVal, ptr {}", cur, src);
        let last = place.projections.len() - 1;
        for proj in &place.projections[..last] {
            cur = self.read_projection(&cur, proj);
        }
        if let (Some(f), RuntimeMode::Extern) =
            (self.field_name(&place.projections[last]), self.runtime)
        {
            let name = self.emit_string_ptr(&f);
            let site = self.collector.field_site(&f);
            let _ = writeln!(
                self.out,
                "  call void @__nyk_set_field(%NykVal {}, ptr {}, ptr {}, %NykVal {})",
                cur, name, site, val_reg
            );
            return;
        }
        let last_key = self.projection_key(&place.projections[last]);
        self.rt_call_void(
            "__nyk_table_set",
            &[RtArg::Val(&cur), RtArg::Val(&last_key), RtArg::Val(val_reg)],
        );
    }

    /// The name `proj` looks up, if the program spells it out: `t.name` is
    /// lowered to an index by a temporary that holds the constant.
    fn field_name(&self, proj: &Projection) -> Option<String> {
        match proj {
            Projection::Field(name)
            | Projection::Index(Operand::Constant(MirConst::String(name))) => Some(name.clone()),
            Projection::Index(Operand::Copy(place) | Operand::Move(place))
                if place.projections.is_empty() =>
            {
                self.names.get(&place.local).cloned()
            }
            Projection::Index(_) => None,
        }
    }

    /// Notes what `stmt` does to the locals that hold a string constant.
    fn track_names(&mut self, stmt: &StatementKind) {
        match stmt {
            StatementKind::Assign(place, rvalue) if place.projections.is_empty() => {
                match rvalue {
                    // A closure may change a captured local at any time.
                    Rvalue::Use(Operand::Constant(MirConst::String(name)))
                        if !self.boxed.contains(&place.local) =>
                    {
                        self.names.insert(place.local, name.clone());
                    }
                    _ => {
                        self.names.remove(&place.local);
                    }
                }
            }
            StatementKind::VarargMany(dsts) => {
                for dst in dsts {
                    self.names.remove(dst);
                }
            }
            _ => {}
        }
    }

    /// The key that `proj` looks up.
    fn projection_key(&mut self, proj: &Projection) -> String {
        match proj {
            Projection::Field(f) => {
                let s = self.emit_string_ptr(f);
                let k = self.tmp();
                let _ = writeln!(self.out, "  {} = call %NykVal @__nyk_mk_str(ptr {})", k, s);
                k
            }
            Projection::Index(idx) => self.eval_operand(idx),
        }
    }

    /// `base.name` or `base[key]`.
    fn read_projection(&mut self, base: &str, proj: &Projection) -> String {
        if let (Some(f), RuntimeMode::Extern) = (self.field_name(proj), self.runtime) {
            let name = self.emit_string_ptr(&f);
            let site = self.collector.field_site(&f);
            let res = self.tmp();
            let _ = writeln!(
                self.out,
                "  {} = call %NykVal @__nyk_get_field(%NykVal {}, ptr {}, ptr {})",
                res, base, name, site
            );
            return res;
        }
        let key = self.projection_key(proj);
        self.rt_call("__nyk_table_get", &[RtArg::Val(base), RtArg::Val(&key)])
    }

    fn eval_operand(&mut self, op: &Operand) -> String {
        match op {
            Operand::Constant(c) => self.eval_const(c),
            Operand::Copy(p) | Operand::Move(p) => self.eval_place(p),
        }
    }

    fn eval_rvalue(&mut self, rv: &Rvalue) -> String {
        match rv {
            Rvalue::Use(op) => self.eval_operand(op),
            Rvalue::BinaryOp { op, lhs, rhs } => {
                let l = self.eval_operand(lhs);
                let r = self.eval_operand(rhs);
                if *op == BinOp::Concat {
                    return self.rt_call("__nyk_concat", &[RtArg::Val(&l), RtArg::Val(&r)]);
                }
                let res = self.tmp();
                let helper = match op {
                    BinOp::Add => "__nyk_add",
                    BinOp::Sub => "__nyk_sub",
                    BinOp::Mul => "__nyk_mul",
                    BinOp::Div => "__nyk_div",
                    BinOp::IDiv => "__nyk_idiv",
                    BinOp::Mod => "__nyk_mod",
                    BinOp::BitAnd => "__nyk_bitand",
                    BinOp::BitOr => "__nyk_bitor",
                    BinOp::BitXor => "__nyk_bitxor",
                    BinOp::Shl => "__nyk_shl",
                    BinOp::Shr => "__nyk_shr",
                    BinOp::LShl => "__nyk_lshl",
                    BinOp::LShr => "__nyk_lshr",
                    BinOp::Pow => "__nyk_pow",
                    BinOp::Concat => unreachable!("handled above"),
                    BinOp::Eq => "__nyk_eq",
                    BinOp::Ne => "__nyk_ne",
                    BinOp::Lt => "__nyk_lt",
                    BinOp::Le => "__nyk_le",
                    BinOp::Gt => "__nyk_gt",
                    BinOp::Ge => "__nyk_ge",
                    // MIR lowers the short-circuit operators to branches, so
                    // they never reach a `BinaryOp`.
                    BinOp::And | BinOp::Or | BinOp::Coalesce => "__nyk_add",
                };
                let _ = writeln!(
                    self.out,
                    "  {} = call %NykVal @{}(%NykVal {}, %NykVal {})",
                    res, helper, l, r
                );
                res
            }
            Rvalue::UnaryOp { op, src } => {
                let s = self.eval_operand(src);
                if *op == UnOp::Len {
                    return self.rt_call("__nyk_len", &[RtArg::Val(&s)]);
                }
                let res = self.tmp();
                let helper = match op {
                    UnOp::Neg => "__nyk_neg",
                    UnOp::Not => "__nyk_not",
                    UnOp::Len => unreachable!("handled above"),
                    UnOp::BitNot => "__nyk_bitnot",
                };
                let _ = writeln!(
                    self.out,
                    "  {} = call %NykVal @{}(%NykVal {})",
                    res, helper, s
                );
                res
            }
            Rvalue::Global(name) => {
                if self.runtime == RuntimeMode::Extern {
                    let s = self.emit_string_ptr(name);
                    return self.rt_call("__nyk_global_get", &[RtArg::Ptr(&s)]);
                }
                if self.collector.user_globals.contains(name) {
                    let gsym = format!("@__nyk_glob_{}", sanitize_ident(name));
                    let res = self.tmp();
                    let _ = writeln!(self.out, "  {} = load %NykVal, ptr {}", res, gsym);
                    res
                } else if name == "print" {
                    let res = self.tmp();
                    let _ = writeln!(
                        self.out,
                        "  {} = insertvalue %NykVal {{ i8 7, i64 0 }}, i64 0, 1",
                        res
                    );
                    res
                } else {
                    let s = self.emit_string_ptr(name);
                    self.rt_call("__nyk_global_get", &[RtArg::Ptr(&s)])
                }
            }
            Rvalue::Upvalue(idx) => self.rt_call(
                "__nyk_upval_get",
                &[RtArg::Ptr("%env"), RtArg::I32(*idx as usize)],
            ),
            Rvalue::ModuleImport { module, field } => {
                // A script that assigns the global itself (`math = {...}`)
                // reads its own table. With the runtime, globals live there
                // and `__nyk_import_get` already sees the script's table.
                if self.runtime == RuntimeMode::Builtin
                    && self.collector.user_globals.contains(module)
                {
                    let gsym = format!("@__nyk_glob_{}", sanitize_ident(module));
                    let base = self.tmp();
                    let _ = writeln!(self.out, "  {} = load %NykVal, ptr {}", base, gsym);
                    let fp = self.emit_string_ptr(field);
                    let key = self.tmp();
                    let _ = writeln!(
                        self.out,
                        "  {} = call %NykVal @__nyk_mk_str(ptr {})",
                        key, fp
                    );
                    return self.rt_call("__nyk_table_get", &[RtArg::Val(&base), RtArg::Val(&key)]);
                }
                let mp = self.emit_string_ptr(module);
                let fp = self.emit_string_ptr(field);
                self.rt_call("__nyk_import_get", &[RtArg::Ptr(&mp), RtArg::Ptr(&fp)])
            }
            Rvalue::NewTable {
                array_cap,
                fields_cap,
            } => self.rt_call(
                "__nyk_table_new",
                &[
                    RtArg::I32(*array_cap as usize),
                    RtArg::I32(*fields_cap as usize),
                ],
            ),
            Rvalue::Closure { fn_idx, captures } => {
                let sym = self
                    .collector
                    .fn_names
                    .get(&(self.module, self.scope_id, *fn_idx))
                    .cloned()
                    .unwrap_or_else(|| "@nyk_unknown".to_string());
                if captures.is_empty() {
                    // A function that captures nothing has one static
                    // closure object.
                    let res = self.tmp();
                    let _ = writeln!(
                        self.out,
                        "  {} = call %NykVal @__nyk_mk_fn(ptr {}.closure)",
                        res, sym
                    );
                    return res;
                }
                // The cells to share: a captured local's own cell, or the one
                // behind an upvalue of this function.
                let ty = format!("[{} x ptr]", captures.len());
                let caps = self.entry_alloca(&ty);
                for (i, cap) in captures.iter().enumerate() {
                    let cell = match cap {
                        Some(local) => {
                            let c = self.tmp();
                            let _ = writeln!(
                                self.out,
                                "  {} = load ptr, ptr {}",
                                c,
                                Self::cell_slot(*local)
                            );
                            c
                        }
                        None => {
                            let up = self
                                .child_upvalue_sources
                                .get(*fn_idx)
                                .and_then(|srcs| srcs.get(i).copied().flatten())
                                .unwrap_or(0);
                            let c = self.tmp();
                            let _ = writeln!(
                                self.out,
                                "  {} = call ptr @__nyk_upval_cell(ptr %env, i32 {})",
                                c, up
                            );
                            c
                        }
                    };
                    let at = self.tmp();
                    let _ = writeln!(
                        self.out,
                        "  {} = getelementptr inbounds {}, ptr {}, i64 0, i64 {}",
                        at, ty, caps, i
                    );
                    let _ = writeln!(self.out, "  store ptr {}, ptr {}", cell, at);
                }
                self.rt_call(
                    "__nyk_closure",
                    &[
                        RtArg::Ptr(&sym),
                        RtArg::I32(captures.len()),
                        RtArg::Ptr(&caps),
                    ],
                )
            }
            Rvalue::Vararg => self.list_get("%va_base", "%va_n", 0),
        }
    }

    /// Resolves `callee` to a direct-call target when it is a local proven to
    /// hold a single direct-eligible closure.
    fn resolve_direct_call(&self, callee: &Operand) -> Option<(DirectFnInfo, bool)> {
        let (Operand::Copy(place) | Operand::Move(place)) = callee else {
            return None;
        };
        if !place.projections.is_empty() {
            return None;
        }
        let KnownTarget::Known {
            target_scope,
            self_env,
        } = self
            .collector
            .known_locals
            .get(&(self.module, self.scope_id, place.local))
            .copied()?
        else {
            return None;
        };
        let info = self
            .collector
            .direct_fns
            .get(&(self.module, target_scope))?
            .clone();
        Some((info, self_env))
    }

    /// Finds pure callee temporaries (such as `fib`'s `Rvalue::Upvalue(0)`)
    /// whose only reads are direct call sites that do not need their `%NykVal`
    /// (because the callee captures nothing or reuses `%env`), so their loads
    /// can be elided completely.
    fn find_elidable_callee_temps(&self, body: &MirBody) -> HashSet<LocalId> {
        let n = body.locals.len();
        let mut total_reads = vec![0u32; n];
        let mut direct_callee_reads = vec![0u32; n];
        let mut pure_only = vec![true; n];

        let bump = |counts: &mut [u32], local: LocalId| {
            if let Some(slot) = counts.get_mut(local.0 as usize) {
                *slot = slot.saturating_add(1);
            }
        };
        fn mark_op(op: &Operand, counts: &mut [u32]) {
            if let Operand::Copy(p) | Operand::Move(p) = op {
                if let Some(slot) = counts.get_mut(p.local.0 as usize) {
                    *slot = slot.saturating_add(1);
                }
                for proj in &p.projections {
                    if let Projection::Index(idx) = proj {
                        mark_op(idx, counts);
                    }
                }
            }
        }
        fn mark_spread(src: &MirSpreadSource, counts: &mut [u32]) {
            if let MirSpreadSource::Call {
                callee,
                args,
                trailing,
            } = src
            {
                mark_op(callee, counts);
                for a in args {
                    mark_op(a, counts);
                }
                if let Some(inner) = trailing {
                    mark_spread(inner, counts);
                }
            }
        }

        for bb in &body.blocks {
            for stmt in &bb.statements {
                match &stmt.kind {
                    StatementKind::Assign(place, rvalue) => {
                        if place.projections.is_empty() {
                            let is_pure_callee_load = matches!(rvalue, Rvalue::Upvalue(_))
                                || matches!(
                                    rvalue,
                                    Rvalue::Use(Operand::Copy(p) | Operand::Move(p))
                                        if p.projections.is_empty()
                                );
                            if !is_pure_callee_load
                                && let Some(flag) = pure_only.get_mut(place.local.0 as usize)
                            {
                                *flag = false;
                            }
                        } else {
                            bump(&mut total_reads, place.local);
                            for proj in &place.projections {
                                if let Projection::Index(idx) = proj {
                                    mark_op(idx, &mut total_reads);
                                }
                            }
                        }
                        match rvalue {
                            Rvalue::Use(op) => mark_op(op, &mut total_reads),
                            Rvalue::BinaryOp { lhs, rhs, .. } => {
                                mark_op(lhs, &mut total_reads);
                                mark_op(rhs, &mut total_reads);
                            }
                            Rvalue::UnaryOp { src, .. } => mark_op(src, &mut total_reads),
                            Rvalue::Closure { captures, .. } => {
                                for &cap in captures.iter().flatten() {
                                    bump(&mut total_reads, cap);
                                }
                            }
                            _ => {}
                        }
                    }
                    StatementKind::SetGlobal { value, .. }
                    | StatementKind::SetUpval { value, .. } => mark_op(value, &mut total_reads),
                    StatementKind::AppendArray { table, value } => {
                        bump(&mut total_reads, *table);
                        mark_op(value, &mut total_reads);
                    }
                    StatementKind::CloseUpvals(vars) => {
                        for &v in vars {
                            bump(&mut total_reads, v);
                        }
                    }
                    StatementKind::Defer { values, trailing } => {
                        for v in values {
                            mark_op(v, &mut total_reads);
                        }
                        if let Some(source) = trailing {
                            mark_spread(source, &mut total_reads);
                        }
                    }
                    StatementKind::HoldReturn { values, source, .. } => {
                        for v in values {
                            mark_op(v, &mut total_reads);
                        }
                        mark_spread(source, &mut total_reads);
                    }
                    StatementKind::DeferBlock | StatementKind::RunDefers => {}
                    StatementKind::VarargMany(dsts) => {
                        for &d in dsts {
                            if let Some(flag) = pure_only.get_mut(d.0 as usize) {
                                *flag = false;
                            }
                        }
                    }
                    StatementKind::DebugLocal { .. } | StatementKind::DebugScopeEnd { .. } => {}
                }
            }
            match &bb.terminator {
                TerminatorKind::Goto(_) | TerminatorKind::Unreachable => {}
                TerminatorKind::SwitchBool { cond, .. } => mark_op(cond, &mut total_reads),
                TerminatorKind::Call {
                    dsts, callee, args, ..
                } => {
                    mark_op(callee, &mut total_reads);
                    if let Some((info, self_env)) = self.resolve_direct_call(callee)
                        && (!info.has_upvalues || self_env)
                        && let Operand::Copy(p) | Operand::Move(p) = callee
                        && p.projections.is_empty()
                    {
                        bump(&mut direct_callee_reads, p.local);
                    }
                    for a in args {
                        mark_op(a, &mut total_reads);
                    }
                    for &d in dsts {
                        if let Some(flag) = pure_only.get_mut(d.0 as usize) {
                            *flag = false;
                        }
                    }
                }
                TerminatorKind::SpreadCall {
                    dsts,
                    callee,
                    fixed_args,
                    trailing,
                    ..
                } => {
                    mark_op(callee, &mut total_reads);
                    for a in fixed_args {
                        mark_op(a, &mut total_reads);
                    }
                    mark_spread(trailing, &mut total_reads);
                    for &d in dsts {
                        if let Some(flag) = pure_only.get_mut(d.0 as usize) {
                            *flag = false;
                        }
                    }
                }
                TerminatorKind::SpreadList { table, source, .. } => {
                    bump(&mut total_reads, *table);
                    mark_spread(source, &mut total_reads);
                }
                TerminatorKind::SpreadReturn { values, source } => {
                    for v in values {
                        mark_op(v, &mut total_reads);
                    }
                    mark_spread(source, &mut total_reads);
                }
                TerminatorKind::ForPrep {
                    base,
                    limit,
                    step,
                    loop_var,
                    ..
                } => {
                    for &id in [base, limit, step, loop_var] {
                        bump(&mut total_reads, id);
                    }
                }
                TerminatorKind::ForLoop { base, .. } => bump(&mut total_reads, *base),
                TerminatorKind::TForStep {
                    base,
                    state,
                    ctrl,
                    vars,
                    ..
                } => {
                    for &id in [base, state, ctrl].into_iter().chain(vars.iter()) {
                        bump(&mut total_reads, id);
                    }
                }
                TerminatorKind::Return(ops) => {
                    for op in ops {
                        mark_op(op, &mut total_reads);
                    }
                }
            }
        }

        let mut elidable = HashSet::new();
        for (idx, decl) in body.locals.iter().enumerate() {
            if decl.kind == LocalKind::Temp
                && !self.boxed.contains(&decl.id)
                && pure_only[idx]
                && total_reads[idx] > 0
                && total_reads[idx] == direct_callee_reads[idx]
            {
                elidable.insert(decl.id);
            }
        }
        elidable
    }

    pub fn emit_body(mut self, body: &MirBody, llvm_name: &str) -> String {
        let is_direct = self.scope_id != 0
            && self
                .collector
                .direct_fns
                .contains_key(&(self.module, self.scope_id));
        // A local that a closure captures is shared with it, so it lives in
        // a heap cell instead of a stack slot.
        for bb in &body.blocks {
            for stmt in &bb.statements {
                if let StatementKind::Assign(_, Rvalue::Closure { captures, .. }) = &stmt.kind {
                    self.boxed.extend(captures.iter().flatten().copied());
                }
            }
        }
        let skip_callee_temps = self.find_elidable_callee_temps(body);
        for bb in &body.blocks {
            if let TerminatorKind::ForPrep {
                base,
                limit,
                step,
                loop_var,
                ..
            } = &bb.terminator
            {
                self.for_locals.insert(*base, (*limit, *step, *loop_var));
                let first_slot = self.entry_alloca("i1");
                self.for_first.insert(*base, first_slot);
            }
        }
        self.child_upvalue_sources = body
            .functions
            .iter()
            .map(|child| {
                child
                    .upvalues
                    .iter()
                    .map(|u| if u.in_stack { None } else { Some(u.index) })
                    .collect()
            })
            .collect();
        let mut child_defs = String::new();
        for (idx, child) in body.functions.iter().enumerate() {
            let child_name = self
                .collector
                .fn_names
                .get(&(self.module, self.scope_id, idx))
                .cloned()
                .unwrap_or_else(|| {
                    format!("@{}_{}_{}", fn_prefix(self.module), self.scope_id, idx)
                });
            let child_scope = self.collector.child_scopes[&(self.module, self.scope_id, idx)];
            let child_emitter =
                FunctionEmitter::new(self.collector, self.module, child_scope, self.runtime);
            child_defs.push_str(&child_emitter.emit_body(child, &child_name[1..]));
            child_defs.push('\n');
        }

        // Every function takes its closure object as a hidden `%env` (see
        // `emit_call`); one that captures nothing uses this static object.
        let _ = writeln!(
            self.out,
            "@{}.closure = internal constant [1 x ptr] [ptr @{}]\n",
            llvm_name, llvm_name
        );
        let num_params = body.num_params as usize;
        if is_direct {
            let mut sig = String::from("ptr %env");
            for i in 0..num_params {
                let _ = write!(sig, ", %NykVal %arg_{}", i);
            }
            let _ = writeln!(
                self.out,
                "define internal fastcc %NykVal @{}.direct({}) {{",
                llvm_name, sig
            );
        } else {
            let _ = writeln!(
                self.out,
                "define i32 @{}(ptr %env, ptr %args, i32 %argc) {{",
                llvm_name
            );
        }
        self.out.push_str("entry:\n");
        let entry_pos = self.out.len();
        if !is_direct && body.is_vararg {
            // `...` is what follows the named parameters in the arguments.
            let _ = writeln!(
                self.out,
                "  %va_more = icmp ugt i32 %argc, {np}\n  %va_diff = sub i32 %argc, {np}\n  \
                 %va_n = select i1 %va_more, i32 %va_diff, i32 0\n  \
                 %va_base = getelementptr %NykVal, ptr %args, i64 {np}",
                np = num_params
            );
        }

        // Allocate stack slots for all MIR locals so mem2reg/O1 can promote them cleanly.
        for decl in &body.locals {
            if skip_callee_temps.contains(&decl.id) {
                continue;
            }
            let hint = LlvmTypeHint::from_neyuki(&decl.ty).ir_comment_name();
            let name = decl.name.as_deref().unwrap_or("tmp");
            let zero = self.tmp();
            if self.boxed.contains(&decl.id) {
                let _ = writeln!(
                    self.out,
                    "  {} = alloca ptr ; cell of {} {}",
                    Self::cell_slot(decl.id),
                    hint,
                    name
                );
                let _ = writeln!(self.out, "  {} = call %NykVal @__nyk_mk_nil()", zero);
                let cell = self.new_cell(&zero);
                let _ = writeln!(
                    self.out,
                    "  store ptr {}, ptr {}",
                    cell,
                    Self::cell_slot(decl.id)
                );
                continue;
            }
            let _ = writeln!(
                self.out,
                "  {} = alloca %NykVal ; {} {}",
                Self::slot(decl.id),
                hint,
                name
            );
            let _ = writeln!(self.out, "  {} = call %NykVal @__nyk_mk_nil()", zero);
            let _ = writeln!(
                self.out,
                "  store %NykVal {}, ptr {}",
                zero,
                Self::slot(decl.id)
            );
        }

        // Bind incoming arguments to their corresponding argument locals;
        // a missing one is nil.
        let mut arg_idx = 0usize;
        for decl in &body.locals {
            if matches!(decl.kind, LocalKind::Arg) && arg_idx < num_params {
                if is_direct {
                    let arg = format!("%arg_{}", arg_idx);
                    self.store_local(decl.id, &arg);
                } else {
                    let arg = self.list_get("%args", "%argc", arg_idx);
                    self.store_local(decl.id, &arg);
                }
                arg_idx += 1;
            }
        }

        if let Some(first_bb) = body.blocks.first() {
            let _ = writeln!(self.out, "  br label %{}", Self::bb_name(first_bb.id));
        } else if is_direct {
            self.out.push_str("  ret %NykVal zeroinitializer\n");
        } else {
            self.out.push_str("  ret i32 0\n");
        }

        for bb in &body.blocks {
            let _ = writeln!(self.out, "{}:", Self::bb_name(bb.id));
            self.names.clear();
            for stmt in &bb.statements {
                if stmt.line > 0 && stmt.line != self.line {
                    self.line = stmt.line;
                    if self.collector.debug.is_some() {
                        self.out.push_str(&debug::line_mark(stmt.line));
                    }
                }
                match &stmt.kind {
                    StatementKind::Assign(place, rvalue) => {
                        if place.projections.is_empty() && skip_callee_temps.contains(&place.local)
                        {
                            continue;
                        }
                        let val = self.eval_rvalue(rvalue);
                        self.store_place(place, &val);
                    }
                    StatementKind::SetGlobal { name, value } => {
                        let val = self.eval_operand(value);
                        if self.runtime == RuntimeMode::Builtin
                            && self.collector.user_globals.contains(name)
                        {
                            let gsym = format!("@__nyk_glob_{}", sanitize_ident(name));
                            let _ = writeln!(self.out, "  store %NykVal {}, ptr {}", val, gsym);
                        } else {
                            let s = self.emit_string_ptr(name);
                            self.rt_call_void(
                                "__nyk_global_set",
                                &[RtArg::Ptr(&s), RtArg::Val(&val)],
                            );
                        }
                    }
                    StatementKind::SetUpval { index, value } => {
                        let val = self.eval_operand(value);
                        self.rt_call_void(
                            "__nyk_upval_set",
                            &[
                                RtArg::Ptr("%env"),
                                RtArg::I32(*index as usize),
                                RtArg::Val(&val),
                            ],
                        );
                    }
                    StatementKind::AppendArray { table, value } => {
                        let t = self.eval_place(&Place::local(*table));
                        let v = self.eval_operand(value);
                        self.rt_call_void("__nyk_table_append", &[RtArg::Val(&t), RtArg::Val(&v)]);
                    }
                    StatementKind::DeferBlock => self.rt_call_void("__nyk_defer_block", &[]),
                    StatementKind::Defer { values, trailing } => {
                        self.emit_deferred_values("__nyk_defer", "", values, trailing.as_ref());
                    }
                    StatementKind::HoldReturn {
                        values,
                        source,
                        depth,
                    } => self.emit_deferred_values(
                        "__nyk_defer_hold",
                        &format!("i32 {}, ", depth),
                        values,
                        Some(source),
                    ),
                    StatementKind::RunDefers => {
                        self.run_defers();
                    }
                    StatementKind::VarargMany(dsts) => {
                        let vals: Vec<String> = (0..dsts.len())
                            .map(|i| self.list_get("%va_base", "%va_n", i))
                            .collect();
                        self.store_call_results(dsts, &vals);
                    }
                    StatementKind::CloseUpvals(locals) => {
                        // The end of a loop iteration: closures made in it keep
                        // the current cell, and the next iteration's variable
                        // gets a fresh one (with the same value until it is
                        // assigned).
                        for local in locals {
                            if !self.boxed.contains(local) {
                                continue;
                            }
                            let cur = self.slot_ptr(*local);
                            let val = self.tmp();
                            let _ = writeln!(self.out, "  {} = load %NykVal, ptr {}", val, cur);
                            let cell = self.new_cell(&val);
                            let _ = writeln!(
                                self.out,
                                "  store ptr {}, ptr {}",
                                cell,
                                Self::cell_slot(*local)
                            );
                        }
                    }
                    StatementKind::DebugLocal { .. } | StatementKind::DebugScopeEnd { .. } => {}
                }
                self.track_names(&stmt.kind);
            }

            match &bb.terminator {
                TerminatorKind::Goto(target) => {
                    let _ = writeln!(self.out, "  br label %{}", Self::bb_name(*target));
                }
                TerminatorKind::SwitchBool {
                    cond,
                    true_bb,
                    false_bb,
                } => {
                    let c = self.eval_operand(cond);
                    let t = self.tmp();
                    let _ = writeln!(self.out, "  {} = call i1 @__nyk_truthy(%NykVal {})", t, c);
                    let _ = writeln!(
                        self.out,
                        "  br i1 {}, label %{}, label %{}",
                        t,
                        Self::bb_name(*true_bb),
                        Self::bb_name(*false_bb)
                    );
                }
                TerminatorKind::Call {
                    dsts,
                    callee,
                    args,
                    target,
                    ..
                } => {
                    if let Some((info, self_env)) = self.resolve_direct_call(callee) {
                        let callee_env = if !info.has_upvalues {
                            format!("{}.closure", info.symbol)
                        } else if self_env {
                            "%env".to_string()
                        } else {
                            let c_val = self.eval_operand(callee);
                            let raw = self.tmp();
                            let _ =
                                writeln!(self.out, "  {} = extractvalue %NykVal {}, 1", raw, c_val);
                            let env = self.tmp();
                            let _ = writeln!(self.out, "  {} = inttoptr i64 {} to ptr", env, raw);
                            env
                        };
                        let arg_vals: Vec<String> =
                            args.iter().map(|a| self.eval_operand(a)).collect();
                        let mut call_args = format!("ptr {}", callee_env);
                        for i in 0..info.num_params as usize {
                            let a = arg_vals
                                .get(i)
                                .map(String::as_str)
                                .unwrap_or("zeroinitializer");
                            let _ = write!(call_args, ", %NykVal {}", a);
                        }
                        let res = self.tmp();
                        let _ = writeln!(
                            self.out,
                            "  {} = call fastcc %NykVal {}.direct({})",
                            res, info.symbol, call_args
                        );
                        if let Some((&first, rest)) = dsts.split_first() {
                            self.store_local(first, &res);
                            for &extra in rest {
                                self.store_local(extra, "zeroinitializer");
                            }
                        }
                    } else {
                        let (c_val, argv, argc, _) = self.eval_call_parts(callee, args, None);
                        let n = self.emit_call(&c_val, &argv, &argc, args);
                        let vals = self.read_results(&n, dsts.len());
                        self.store_call_results(dsts, &vals);
                    }
                    let _ = writeln!(self.out, "  br label %{}", Self::bb_name(*target));
                }
                // shortcut: SpreadCall still uses generic dispatch; upgrade if
                // spread calls to known functions show up in profiles.
                TerminatorKind::SpreadCall {
                    dsts,
                    callee,
                    fixed_args,
                    trailing,
                    target,
                    ..
                } => {
                    let (c_val, argv, argc, saved_sp) =
                        self.eval_call_parts(callee, fixed_args, Some(trailing));
                    let n = self.emit_call(&c_val, &argv, &argc, fixed_args);
                    self.restore_stack(saved_sp);
                    let vals = self.read_results(&n, dsts.len());
                    self.store_call_results(dsts, &vals);
                    let _ = writeln!(self.out, "  br label %{}", Self::bb_name(*target));
                }
                TerminatorKind::SpreadList {
                    table,
                    source,
                    target,
                } => {
                    let t = self.eval_place(&Place::local(*table));
                    let spread = self.eval_spread(source);
                    let src = self.spread_ptr(&spread);
                    let _ = writeln!(
                        self.out,
                        "  call void @__nyk_append_list(%NykVal {}, ptr {}, i32 {})",
                        t, src, spread.count
                    );
                    let _ = writeln!(self.out, "  br label %{}", Self::bb_name(*target));
                }
                TerminatorKind::SpreadReturn { values, source } => {
                    let vals: Vec<String> = values.iter().map(|v| self.eval_operand(v)).collect();
                    let spread = self.eval_spread(source);
                    self.emit_return(&vals, Some(&spread));
                }
                TerminatorKind::ForPrep {
                    base,
                    step,
                    test_bb,
                    ..
                } => {
                    let s = self.eval_place(&Place::local(*step));
                    let _ = writeln!(self.out, "  call void @__nyk_for_check_step(%NykVal {})", s);
                    let first_slot = self.for_first[base].clone();
                    let _ = writeln!(self.out, "  store i1 true, ptr {}", first_slot);
                    let _ = writeln!(self.out, "  br label %{}", Self::bb_name(*test_bb));
                }
                TerminatorKind::ForLoop {
                    base,
                    body_bb,
                    exit_bb,
                } => {
                    let (limit_local, step_local, loop_var_local) = self.for_locals[base];
                    let first_slot = self.for_first[base].clone();
                    let id = self.label_id();
                    let lbl_first = format!("for_first_{}", id);
                    let lbl_first_int = format!("for_fint_{}", id);
                    let lbl_first_flt = format!("for_fflt_{}", id);
                    let lbl_step = format!("for_step_{}", id);
                    let lbl_step_int = format!("for_sint_{}", id);
                    let lbl_step_flt = format!("for_sflt_{}", id);
                    let lbl_over = format!("for_over_{}", id);
                    let lbl_cmp = format!("for_cmp_{}", id);
                    let lbl_pos = format!("for_pos_{}", id);
                    let lbl_neg = format!("for_neg_{}", id);

                    let b = self.eval_place(&Place::local(*base));
                    let lim = self.eval_place(&Place::local(limit_local));
                    let stp = self.eval_place(&Place::local(step_local));

                    let is_first = self.tmp();
                    let _ = writeln!(self.out, "  {} = load i1, ptr {}", is_first, first_slot);
                    let _ = writeln!(self.out, "  store i1 false, ptr {}", first_slot);

                    let b_tag = self.tmp();
                    let _ = writeln!(self.out, "  {} = extractvalue %NykVal {}, 0", b_tag, b);
                    let s_tag = self.tmp();
                    let _ = writeln!(self.out, "  {} = extractvalue %NykVal {}, 0", s_tag, stp);
                    let b_is_int = self.tmp();
                    let _ = writeln!(self.out, "  {} = icmp eq i8 {}, 2", b_is_int, b_tag);
                    let s_is_int = self.tmp();
                    let _ = writeln!(self.out, "  {} = icmp eq i8 {}, 2", s_is_int, s_tag);
                    let both_int = self.tmp();
                    let _ = writeln!(
                        self.out,
                        "  {} = and i1 {}, {}",
                        both_int, b_is_int, s_is_int
                    );
                    let _ = writeln!(
                        self.out,
                        "  br i1 {}, label %{}, label %{}",
                        is_first, lbl_first, lbl_step
                    );

                    // First iteration: keep `init` without subtracting `step` (avoids i64 underflow).
                    let _ = writeln!(self.out, "{}:", lbl_first);
                    let _ = writeln!(
                        self.out,
                        "  br i1 {}, label %{}, label %{}",
                        both_int, lbl_first_int, lbl_first_flt
                    );

                    let _ = writeln!(self.out, "{}:", lbl_first_int);
                    let _ = writeln!(self.out, "  br label %{}", lbl_cmp);

                    let _ = writeln!(self.out, "{}:", lbl_first_flt);
                    let ffirst = self.tmp();
                    let _ = writeln!(
                        self.out,
                        "  {} = call %NykVal @__nyk_for_first(%NykVal {}, %NykVal {})",
                        ffirst, b, stp
                    );
                    let _ = writeln!(self.out, "  br label %{}", lbl_cmp);

                    // Subsequent iterations: i64 addition, or `+` for the rest. When
                    // the sum overflows it is past every 64-bit limit, so the loop
                    // ends unless the limit is something else.
                    let _ = writeln!(self.out, "{}:", lbl_step);
                    let _ = writeln!(
                        self.out,
                        "  br i1 {}, label %{}, label %{}",
                        both_int, lbl_step_int, lbl_step_flt
                    );

                    let _ = writeln!(self.out, "{}:", lbl_step_int);
                    let b_raw = self.tmp();
                    let _ = writeln!(self.out, "  {} = extractvalue %NykVal {}, 1", b_raw, b);
                    let s_raw = self.tmp();
                    let _ = writeln!(self.out, "  {} = extractvalue %NykVal {}, 1", s_raw, stp);
                    let sadd = self.tmp();
                    let _ = writeln!(
                        self.out,
                        "  {} = call {{ i64, i1 }} @llvm.sadd.with.overflow.i64(i64 {}, i64 {})",
                        sadd, b_raw, s_raw
                    );
                    let sum = self.tmp();
                    let _ = writeln!(
                        self.out,
                        "  {} = extractvalue {{ i64, i1 }} {}, 0",
                        sum, sadd
                    );
                    let ov = self.tmp();
                    let _ = writeln!(
                        self.out,
                        "  {} = extractvalue {{ i64, i1 }} {}, 1",
                        ov, sadd
                    );
                    let sint_next = self.tmp();
                    let _ = writeln!(
                        self.out,
                        "  {} = call %NykVal @__nyk_mk_int(i64 {})",
                        sint_next, sum
                    );
                    let _ = writeln!(
                        self.out,
                        "  br i1 {}, label %{}, label %{}",
                        ov, lbl_over, lbl_cmp
                    );

                    let _ = writeln!(self.out, "{}:", lbl_over);
                    if self.runtime == RuntimeMode::Extern {
                        let l_tag = self.tmp();
                        let _ = writeln!(self.out, "  {} = extractvalue %NykVal {}, 0", l_tag, lim);
                        let l_is_int = self.tmp();
                        let _ = writeln!(self.out, "  {} = icmp eq i8 {}, 2", l_is_int, l_tag);
                        let _ = writeln!(
                            self.out,
                            "  br i1 {}, label %{}, label %{}",
                            l_is_int,
                            Self::bb_name(*exit_bb),
                            lbl_step_flt
                        );
                    } else {
                        let _ = writeln!(self.out, "  br label %{}", Self::bb_name(*exit_bb));
                    }

                    let _ = writeln!(self.out, "{}:", lbl_step_flt);
                    let sflt_next = self.tmp();
                    let _ = writeln!(
                        self.out,
                        "  {} = call %NykVal @__nyk_add(%NykVal {}, %NykVal {})",
                        sflt_next, b, stp
                    );
                    let _ = writeln!(self.out, "  br label %{}", lbl_cmp);

                    let _ = writeln!(self.out, "{}:", lbl_cmp);
                    let next = self.tmp();
                    let _ = writeln!(
                        self.out,
                        "  {next} = phi %NykVal [ {b}, %{lbl_first_int} ], \
                         [ {ffirst}, %{lbl_first_flt} ], [ {sint_next}, %{lbl_step_int} ], \
                         [ {sflt_next}, %{lbl_step_flt} ]"
                    );
                    self.store_local(*base, &next);
                    self.store_local(loop_var_local, &next);

                    // Positive step: next <= limit; negative step: limit <= next.
                    let zero = self.tmp();
                    let _ = writeln!(self.out, "  {} = call %NykVal @__nyk_mk_int(i64 0)", zero);
                    let is_neg_v = self.tmp();
                    let _ = writeln!(
                        self.out,
                        "  {} = call %NykVal @__nyk_lt(%NykVal {}, %NykVal {})",
                        is_neg_v, stp, zero
                    );
                    let is_neg = self.tmp();
                    let _ = writeln!(
                        self.out,
                        "  {} = call i1 @__nyk_truthy(%NykVal {})",
                        is_neg, is_neg_v
                    );

                    let _ = writeln!(
                        self.out,
                        "  br i1 {}, label %{}, label %{}",
                        is_neg, lbl_neg, lbl_pos
                    );

                    let _ = writeln!(self.out, "{}:", lbl_pos);
                    let pos_cmp_v = self.tmp();
                    let _ = writeln!(
                        self.out,
                        "  {} = call %NykVal @__nyk_le(%NykVal {}, %NykVal {})",
                        pos_cmp_v, next, lim
                    );
                    let pos_cond = self.tmp();
                    let _ = writeln!(
                        self.out,
                        "  {} = call i1 @__nyk_truthy(%NykVal {})",
                        pos_cond, pos_cmp_v
                    );
                    let _ = writeln!(
                        self.out,
                        "  br i1 {}, label %{}, label %{}",
                        pos_cond,
                        Self::bb_name(*body_bb),
                        Self::bb_name(*exit_bb)
                    );

                    let _ = writeln!(self.out, "{}:", lbl_neg);
                    let neg_cmp_v = self.tmp();
                    let _ = writeln!(
                        self.out,
                        "  {} = call %NykVal @__nyk_ge(%NykVal {}, %NykVal {})",
                        neg_cmp_v, next, lim
                    );
                    let neg_cond = self.tmp();
                    let _ = writeln!(
                        self.out,
                        "  {} = call i1 @__nyk_truthy(%NykVal {})",
                        neg_cond, neg_cmp_v
                    );
                    let _ = writeln!(
                        self.out,
                        "  br i1 {}, label %{}, label %{}",
                        neg_cond,
                        Self::bb_name(*body_bb),
                        Self::bb_name(*exit_bb)
                    );
                }
                TerminatorKind::TForStep {
                    base,
                    state,
                    ctrl,
                    vars,
                    body_bb,
                    exit_bb,
                } => {
                    // Generated functions (tag 6) run directly as `base(state,
                    // ctrl)` (and `print`, tag 7, prints); everything else —
                    // direct table iteration (`for k, v in t`), `pairs(t)`,
                    // `ipairs(t)` or a non-callable value — goes through
                    // `__nyk_tfor_step`, matching the VM's `tfor_call`.
                    let id = self.label_id();
                    let lbl_fn = format!("tfor_fn_{}", id);
                    let lbl_other = format!("tfor_oth_{}", id);
                    let lbl_prt = format!("tfor_prt_{}", id);
                    let lbl_rt = format!("tfor_rt_{}", id);
                    let lbl_join = format!("tfor_join_{}", id);

                    let base_ptr = self.slot_ptr(*base);
                    let state_ptr = self.slot_ptr(*state);
                    let ctrl_ptr = self.slot_ptr(*ctrl);
                    let iter_fn = self.tmp();
                    let _ = writeln!(self.out, "  {} = load %NykVal, ptr {}", iter_fn, base_ptr);
                    let tag = self.tmp();
                    let _ = writeln!(self.out, "  {} = extractvalue %NykVal {}, 0", tag, iter_fn);
                    let is_fn = self.tmp();
                    let _ = writeln!(self.out, "  {} = icmp eq i8 {}, 6", is_fn, tag);
                    let _ = writeln!(
                        self.out,
                        "  br i1 {}, label %{}, label %{}",
                        is_fn, lbl_fn, lbl_other
                    );

                    // Direct closure call: `iter_fn(state, ctrl)`.
                    let _ = writeln!(self.out, "{}:", lbl_fn);
                    let st = self.tmp();
                    let _ = writeln!(self.out, "  {} = load %NykVal, ptr {}", st, state_ptr);
                    let ct = self.tmp();
                    let _ = writeln!(self.out, "  {} = load %NykVal, ptr {}", ct, ctrl_ptr);
                    let argv = self.emit_argv(&[st, ct]);
                    let raw_ptr = self.tmp();
                    let _ = writeln!(
                        self.out,
                        "  {} = extractvalue %NykVal {}, 1",
                        raw_ptr, iter_fn
                    );
                    let env = self.tmp();
                    let _ = writeln!(self.out, "  {} = inttoptr i64 {} to ptr", env, raw_ptr);
                    let fn_ptr = self.tmp();
                    let _ = writeln!(self.out, "  {} = load ptr, ptr {}", fn_ptr, env);
                    let fn_n = self.tmp();
                    let _ = writeln!(
                        self.out,
                        "  {} = call i32 {}(ptr {}, ptr {}, i32 2)",
                        fn_n, fn_ptr, env, argv
                    );
                    let _ = writeln!(self.out, "  br label %{}", lbl_join);

                    // Non-closure: `print` (tag 7) or runtime `__nyk_tfor_step`.
                    let _ = writeln!(self.out, "{}:", lbl_other);
                    let is_prt = self.tmp();
                    let _ = writeln!(self.out, "  {} = icmp eq i8 {}, 7", is_prt, tag);
                    let _ = writeln!(
                        self.out,
                        "  br i1 {}, label %{}, label %{}",
                        is_prt, lbl_prt, lbl_rt
                    );

                    let _ = writeln!(self.out, "{}:", lbl_prt);
                    let st_p = self.tmp();
                    let _ = writeln!(self.out, "  {} = load %NykVal, ptr {}", st_p, state_ptr);
                    let ct_p = self.tmp();
                    let _ = writeln!(self.out, "  {} = load %NykVal, ptr {}", ct_p, ctrl_ptr);
                    let argv_p = self.emit_argv(&[st_p, ct_p]);
                    let _ = writeln!(
                        self.out,
                        "  call void @__nyk_print_list(ptr {}, i32 2)",
                        argv_p
                    );
                    let _ = writeln!(self.out, "  br label %{}", lbl_join);

                    let _ = writeln!(self.out, "{}:", lbl_rt);
                    let rt_n = self.tmp();
                    let _ = writeln!(
                        self.out,
                        "  {} = call i32 @__nyk_tfor_step(ptr {}, ptr {}, ptr {}, i32 {})",
                        rt_n,
                        base_ptr,
                        state_ptr,
                        ctrl_ptr,
                        vars.len()
                    );
                    let _ = writeln!(self.out, "  br label %{}", lbl_join);

                    let _ = writeln!(self.out, "{}:", lbl_join);
                    let n = self.tmp();
                    let _ = writeln!(
                        self.out,
                        "  {} = phi i32 [ {}, %{} ], [ 0, %{} ], [ {}, %{} ]",
                        n, fn_n, lbl_fn, lbl_prt, rt_n, lbl_rt
                    );
                    let vals = self.read_results(&n, vars.len().max(1));
                    let first = vals[0].clone();
                    self.store_call_results(vars, &vals);
                    self.store_local(*ctrl, &first);
                    let ftag = self.tmp();
                    let _ = writeln!(self.out, "  {} = extractvalue %NykVal {}, 0", ftag, first);
                    let is_nil = self.tmp();
                    let _ = writeln!(self.out, "  {} = icmp eq i8 {}, 0", is_nil, ftag);
                    let _ = writeln!(
                        self.out,
                        "  br i1 {}, label %{}, label %{}",
                        is_nil,
                        Self::bb_name(*exit_bb),
                        Self::bb_name(*body_bb)
                    );
                }
                TerminatorKind::Return(ops) => {
                    if is_direct {
                        let val = ops
                            .first()
                            .map(|o| self.eval_operand(o))
                            .unwrap_or_else(|| "zeroinitializer".to_string());
                        let _ = writeln!(self.out, "  ret %NykVal {}", val);
                    } else {
                        // A bare `return` gives one nil, as in the VM.
                        let vals: Vec<String> = if ops.is_empty() {
                            vec!["zeroinitializer".to_string()]
                        } else {
                            ops.iter().map(|o| self.eval_operand(o)).collect()
                        };
                        self.emit_return(&vals, None);
                    }
                }
                TerminatorKind::Unreachable => {
                    if is_direct {
                        self.out.push_str("  ret %NykVal zeroinitializer\n");
                    } else {
                        self.emit_return(&["zeroinitializer".to_string()], None);
                    }
                }
            }
        }

        self.out.push_str("}\n");
        if self.argv_len > 0 {
            let _ = writeln!(
                self.entry_allocas,
                "  %argv = alloca [{} x %NykVal]",
                self.argv_len
            );
        }
        self.out.insert_str(entry_pos, &self.entry_allocas);
        let first_line = body
            .blocks
            .iter()
            .flat_map(|bb| &bb.statements)
            .map(|stmt| stmt.line)
            .find(|line| *line > 0)
            .unwrap_or(0);
        let debug_name = if self.scope_id == 0 {
            Some("main")
        } else {
            body.name.as_deref()
        };
        if let Some(info) = &mut self.collector.debug {
            let function = info.function(self.module, debug_name, first_line);
            self.out = info.annotate(&self.out, function, first_line);
        }

        if is_direct {
            let entry_at = self.out.len();
            // Generic closure entrypoint used by indirect calls, `pcall`, and
            // runtime callbacks.
            let _ = writeln!(
                self.out,
                "\ndefine i32 @{}(ptr %env, ptr %args, i32 %argc) {{\nentry:",
                llvm_name
            );
            let mut call_args = String::from("ptr %env");
            for i in 0..num_params {
                let _ = writeln!(
                    self.out,
                    "  %a{} = call %NykVal @__nyk_list_get(ptr %args, i32 %argc, i32 {})",
                    i, i
                );
                let _ = write!(call_args, ", %NykVal %a{}", i);
            }
            let _ = writeln!(
                self.out,
                "  %res = call fastcc %NykVal @{}.direct({})\n  \
                 %area = call ptr @__nyk_ret_buf(i32 1)\n  \
                 store %NykVal %res, ptr %area\n  \
                 ret i32 1\n}}",
                llvm_name, call_args
            );
            if let Some(info) = &mut self.collector.debug {
                let entry = info.entry(self.module, debug_name, first_line);
                let text = self.out.split_off(entry_at);
                self.out.push_str(&info.annotate(&text, entry, first_line));
            }
        }

        let mut combined = child_defs;
        combined.push_str(&self.out);
        combined
    }
}

/// The low 64 bits of `bi` in two's complement. Integers are 64-bit with the
/// built-in runtime, so a constant beyond that range wraps, as the operation
/// that gives it does at run time.
fn wrap_to_i64(bi: &BigInt) -> i64 {
    bi.to_i64()
        .unwrap_or_else(|| (bi & BigInt::from(u64::MAX)).to_u64().unwrap_or(0) as i64)
}

pub fn emit_user_globals(globals: &BTreeSet<String>) -> String {
    let mut out = String::new();
    for g in globals {
        let init = if g == "print" {
            "{ i8 7, i64 0 }"
        } else {
            "zeroinitializer"
        };
        let _ = writeln!(
            out,
            "@__nyk_glob_{} = internal global %NykVal {}",
            sanitize_ident(g),
            init
        );
    }
    if !globals.is_empty() {
        out.push('\n');
    }
    out
}

pub fn emit_bigint_caches(caches: &BTreeSet<String>) -> String {
    let mut out = String::new();
    for sym in caches {
        let _ = writeln!(out, "{} = internal global %NykVal zeroinitializer", sym);
    }
    if !caches.is_empty() {
        out.push('\n');
    }
    out
}

pub fn emit_field_sites(seeds: &[u32]) -> String {
    let mut out = String::new();
    for (n, seed) in seeds.iter().enumerate() {
        let _ = writeln!(out, "@.site.{} = internal global i32 {}", n, seed);
    }
    if !seeds.is_empty() {
        out.push('\n');
    }
    out
}

/// The string constants, each after its length, where `libnyk_rt` looks for it
/// (see `NykVal::str_bytes`). They are aligned like its own strings are.
pub fn emit_string_constants(strings: &[(String, String, usize)]) -> String {
    let mut out = String::new();
    let mut ordered: BTreeMap<&str, (&str, usize)> = BTreeMap::new();
    for (sym, escaped, len) in strings {
        ordered.insert(sym.as_str(), (escaped.as_str(), *len));
    }
    for (sym, (escaped, len)) in ordered {
        let _ = writeln!(
            out,
            "{} = private unnamed_addr constant <{{ i64, [{} x i8] }}> <{{ i64 {}, [{} x i8] {} }}>, align 8",
            sym,
            len,
            len - 1,
            len,
            escaped
        );
    }
    if !strings.is_empty() {
        out.push('\n');
    }
    out
}
