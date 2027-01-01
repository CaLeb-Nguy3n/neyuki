//! Sound MIR type inference pass.
//!
//! Computes provably sound runtime types for every local slot (`LocalDecl.ty`)
//! and function return (`MirBody.return_type`) across the entire function tree.
//! Unlike THIR, which preserves static annotations for tooling, MIR types are
//! trusted by native code generation and must never over-promise:
//!
//! - Unchecked parameter and local type annotations are ignored; every
//!   `LocalKind::Arg` starts as `Any` because callers may pass `any` or omit
//!   arguments without an entry check.
//! - Reassignments across branches, loops, `goto`s, and captured upvalue
//!   writes (`SetUpval` from nested closures) monotonically widen the target
//!   local's type to a fixed point.
//! - Definite-initialization analysis over reachable blocks widens any local
//!   that may be read along a path before being written with `Nil`.
//! - Operator result types match VM and `libnyk_rt` runtime semantics,
//!   accounting for float promotion (`%`, `//`, negative integer `^`) and
//!   table metamethods (`+`, `-`, `*`, `/`, `^`, unary `-`, `#`, `..`).
//!
//! `int` is an integer of any size: native code stores one that does not fit
//! in 64 bits with the tag `TAG_BIGINT`, not `TAG_INT`. A backend that keeps
//! an `int` local in an `i64` must check for both a big value and overflow.

use std::collections::VecDeque;

use num_bigint::Sign;

use crate::ast::op::{BinOp, UnOp};
use crate::compiler::mir::cfg::{
    BasicBlockId, LocalId, LocalKind, MirBody, MirConst, MirProgram, Operand, Projection, Rvalue,
    StatementKind, TerminatorKind,
};
use crate::compiler::mir::opt::push_term_successors;
use crate::sema::types::NeyukiType;
use crate::vm::hash::{FxHashMap, with_capacity};

type FnId = usize;

/// Finite-height (height 3) runtime value type lattice used during fixpoint
/// inference. Guarantees O(1) joins and rapid convergence without nested
/// `NeyukiType::Union` growth.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RuntimeType {
    Bottom,
    Nil,
    Bool,
    Int,
    Float,
    Number,
    String,
    Table,
    Function,
    Any,
}

impl RuntimeType {
    fn join(self, other: Self) -> Self {
        use RuntimeType::*;
        if self == other {
            return self;
        }
        match (self, other) {
            (Bottom, x) | (x, Bottom) => x,
            (Any, _) | (_, Any) => Any,
            (Int | Float | Number, Int | Float | Number) => Number,
            _ => Any,
        }
    }

    fn is_numeric(self) -> bool {
        matches!(self, Self::Int | Self::Float | Self::Number)
    }

    fn can_be_table(self) -> bool {
        matches!(self, Self::Table | Self::Any)
    }

    fn to_neyuki(self) -> NeyukiType {
        match self {
            Self::Bottom | Self::Any => NeyukiType::Any,
            Self::Nil => NeyukiType::Nil,
            Self::Bool => NeyukiType::Boolean,
            Self::Int => NeyukiType::Int,
            Self::Float => NeyukiType::Float,
            Self::Number => NeyukiType::Number,
            Self::String => NeyukiType::String,
            Self::Table => NeyukiType::Table,
            Self::Function => NeyukiType::Function {
                params: Vec::new(),
                return_type: Box::new(NeyukiType::Any),
                is_vararg: true,
            },
        }
    }
}

/// Sign information for integer constants, used solely to keep `int ^ const`
/// exact (`int` for non-negative constant exponents, `float` for negative
/// constant exponents, `number` otherwise).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IntSign {
    Bottom,
    NonNeg,
    Neg,
    Any,
}

impl IntSign {
    fn join(self, other: Self) -> Self {
        if self == other {
            return self;
        }
        match (self, other) {
            (Self::Bottom, x) | (x, Self::Bottom) => x,
            _ => Self::Any,
        }
    }

    fn from_const(c: &MirConst) -> Self {
        match c {
            MirConst::Int(n) => {
                if n.sign() == Sign::Minus {
                    Self::Neg
                } else {
                    Self::NonNeg
                }
            }
            _ => Self::Any,
        }
    }
}

/// Tracks whether a local provably refers to a single `MirBody` closure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KnownClosure {
    Unassigned,
    Known(FnId),
    Dynamic,
}

impl KnownClosure {
    fn join(self, other: Self) -> Self {
        if self == other {
            return self;
        }
        match (self, other) {
            (Self::Unassigned, x) | (x, Self::Unassigned) => x,
            _ => Self::Dynamic,
        }
    }
}

struct FlatFn<'a> {
    body: &'a MirBody,
    child_ids: Vec<FnId>,
    upvalue_targets: Vec<Option<(FnId, LocalId)>>,
    reachable: Vec<bool>,
}

fn flatten_bodies<'a>(body: &'a MirBody, parent: Option<FnId>, out: &mut Vec<FlatFn<'a>>) -> FnId {
    let id = out.len();
    let upvalue_targets = match parent {
        Some(parent_id) => body
            .upvalues
            .iter()
            .map(|u| {
                if u.in_stack {
                    u.parent_local.map(|l| (parent_id, l))
                } else {
                    out[parent_id]
                        .upvalue_targets
                        .get(u.index as usize)
                        .copied()
                        .flatten()
                }
            })
            .collect(),
        None => Vec::new(),
    };
    let reachable = compute_reachable(body);
    out.push(FlatFn {
        body,
        child_ids: Vec::with_capacity(body.functions.len()),
        upvalue_targets,
        reachable,
    });
    let mut child_ids = Vec::with_capacity(body.functions.len());
    for child in &body.functions {
        child_ids.push(flatten_bodies(child, Some(id), out));
    }
    out[id].child_ids = child_ids;
    id
}

fn compute_reachable(body: &MirBody) -> Vec<bool> {
    let n = body.blocks.len();
    let mut reachable = vec![false; n];
    if n == 0 {
        return reachable;
    }
    let mut block_map: FxHashMap<BasicBlockId, usize> = with_capacity(n);
    for (idx, bb) in body.blocks.iter().enumerate() {
        block_map.insert(bb.id, idx);
    }
    let mut queue = VecDeque::with_capacity(n);
    let mut succs = Vec::with_capacity(4);
    reachable[0] = true;
    queue.push_back(0usize);
    while let Some(idx) = queue.pop_front() {
        push_term_successors(&body.blocks[idx].terminator, &mut succs);
        for &succ_id in &succs {
            if let Some(&succ_idx) = block_map.get(&succ_id)
                && !reachable[succ_idx]
            {
                reachable[succ_idx] = true;
                queue.push_back(succ_idx);
            }
        }
    }
    reachable
}

/// Computes which locals in `body` may be read before being definitely written
/// along some reachable path from `blocks[0]` (for example when a `goto` skips
/// a `local` initializer).
fn compute_maybe_uninitialized(body: &MirBody, reachable: &[bool]) -> Vec<bool> {
    let n_locals = body.locals.len();
    let n_blocks = body.blocks.len();
    let mut maybe_uninit = vec![false; n_locals];
    if n_locals == 0 || n_blocks == 0 {
        return maybe_uninit;
    }

    let words = n_locals.div_ceil(64);
    let last_mask = if n_locals.is_multiple_of(64) {
        u64::MAX
    } else {
        (1u64 << (n_locals % 64)) - 1
    };

    let set_bit = |bits: &mut [u64], local: LocalId| {
        let idx = local.0 as usize;
        if idx < n_locals {
            bits[idx / 64] |= 1u64 << (idx % 64);
        }
    };
    let has_bit = |bits: &[u64], local: LocalId| -> bool {
        let idx = local.0 as usize;
        idx < n_locals && (bits[idx / 64] & (1u64 << (idx % 64))) != 0
    };

    let mut block_map: FxHashMap<BasicBlockId, usize> = with_capacity(n_blocks);
    for (idx, bb) in body.blocks.iter().enumerate() {
        block_map.insert(bb.id, idx);
    }
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n_blocks];
    let mut succs = Vec::with_capacity(4);
    for (idx, bb) in body.blocks.iter().enumerate() {
        if !reachable[idx] {
            continue;
        }
        push_term_successors(&bb.terminator, &mut succs);
        for &succ_id in &succs {
            if let Some(&succ_idx) = block_map.get(&succ_id)
                && reachable[succ_idx]
            {
                preds[succ_idx].push(idx);
            }
        }
    }

    let mut entry_def = vec![0u64; words];
    for decl in &body.locals {
        if decl.kind == LocalKind::Arg {
            set_bit(&mut entry_def, decl.id);
        }
    }

    let mut block_gen = vec![vec![0u64; words]; n_blocks];
    for (idx, bb) in body.blocks.iter().enumerate() {
        if !reachable[idx] {
            continue;
        }
        let g = &mut block_gen[idx];
        for stmt in &bb.statements {
            match &stmt.kind {
                StatementKind::Assign(place, _) if place.projections.is_empty() => {
                    set_bit(g, place.local);
                }
                StatementKind::VarargMany(dsts) => {
                    for &d in dsts {
                        set_bit(g, d);
                    }
                }
                _ => {}
            }
        }
        match &bb.terminator {
            TerminatorKind::Call { dsts, .. } | TerminatorKind::SpreadCall { dsts, .. } => {
                for &d in dsts {
                    set_bit(g, d);
                }
            }
            TerminatorKind::ForPrep { loop_var, .. } => {
                set_bit(g, *loop_var);
            }
            TerminatorKind::TForStep { vars, .. } => {
                for &v in vars {
                    set_bit(g, v);
                }
            }
            _ => {}
        }
    }

    let mut full = vec![u64::MAX; words];
    if let Some(last) = full.last_mut() {
        *last = last_mask;
    }
    let mut out_def: Vec<Vec<u64>> = vec![full; n_blocks];
    let mut cur = vec![0u64; words];

    let mut changed = true;
    while changed {
        changed = false;
        for idx in 0..n_blocks {
            if !reachable[idx] {
                continue;
            }
            if idx == 0 {
                cur.copy_from_slice(&entry_def);
            } else {
                cur.fill(u64::MAX);
                if let Some(last) = cur.last_mut() {
                    *last = last_mask;
                }
                for &p in &preds[idx] {
                    for (c, &pv) in cur.iter_mut().zip(out_def[p].iter()) {
                        *c &= pv;
                    }
                }
            }
            for (c, &gv) in cur.iter_mut().zip(block_gen[idx].iter()) {
                *c |= gv;
            }
            if out_def[idx] != cur {
                out_def[idx].copy_from_slice(&cur);
                changed = true;
            }
        }
    }

    let mark_local_read = |local: LocalId, cur: &[u64], maybe_uninit: &mut [bool]| {
        let idx = local.0 as usize;
        if idx < n_locals && !has_bit(cur, local) {
            maybe_uninit[idx] = true;
        }
    };

    for (idx, bb) in body.blocks.iter().enumerate() {
        if !reachable[idx] {
            continue;
        }
        if idx == 0 {
            cur.copy_from_slice(&entry_def);
        } else {
            cur.fill(u64::MAX);
            if let Some(last) = cur.last_mut() {
                *last = last_mask;
            }
            for &p in &preds[idx] {
                for (c, &pv) in cur.iter_mut().zip(out_def[p].iter()) {
                    *c &= pv;
                }
            }
        }
        for (stmt_idx, stmt) in bb.statements.iter().enumerate() {
            match &stmt.kind {
                StatementKind::Assign(place, rvalue) => {
                    if !place.projections.is_empty() {
                        mark_local_read(place.local, &cur, &mut maybe_uninit);
                        for proj in &place.projections {
                            if let Projection::Index(op) = proj {
                                check_operand_reads(op, &cur, &mut maybe_uninit, n_locals);
                            }
                        }
                    }
                    match rvalue {
                        Rvalue::Use(op) => {
                            check_operand_reads(op, &cur, &mut maybe_uninit, n_locals);
                        }
                        Rvalue::BinaryOp { lhs, rhs, .. } => {
                            check_operand_reads(lhs, &cur, &mut maybe_uninit, n_locals);
                            check_operand_reads(rhs, &cur, &mut maybe_uninit, n_locals);
                        }
                        Rvalue::UnaryOp { src, .. } => {
                            check_operand_reads(src, &cur, &mut maybe_uninit, n_locals);
                        }
                        Rvalue::Closure { captures, .. } => {
                            // `local function f()` captures `f`'s cell right
                            // before `f = closure_tmp` in the next statement.
                            let self_init = if place.projections.is_empty() {
                                bb.statements.get(stmt_idx + 1).and_then(|next| {
                                    if let StatementKind::Assign(
                                        next_place,
                                        Rvalue::Use(Operand::Copy(p) | Operand::Move(p)),
                                    ) = &next.kind
                                        && next_place.projections.is_empty()
                                        && p.projections.is_empty()
                                        && p.local == place.local
                                    {
                                        Some(next_place.local)
                                    } else {
                                        None
                                    }
                                })
                            } else {
                                None
                            };
                            for &cap in captures.iter().flatten() {
                                if Some(cap) != self_init {
                                    mark_local_read(cap, &cur, &mut maybe_uninit);
                                }
                            }
                        }
                        Rvalue::Global(_)
                        | Rvalue::Upvalue(_)
                        | Rvalue::ModuleImport { .. }
                        | Rvalue::NewTable { .. }
                        | Rvalue::Vararg => {}
                    }
                    if place.projections.is_empty() {
                        set_bit(&mut cur, place.local);
                    }
                }
                StatementKind::SetGlobal { value, .. } | StatementKind::SetUpval { value, .. } => {
                    check_operand_reads(value, &cur, &mut maybe_uninit, n_locals);
                }
                StatementKind::AppendArray { table, value } => {
                    mark_local_read(*table, &cur, &mut maybe_uninit);
                    check_operand_reads(value, &cur, &mut maybe_uninit, n_locals);
                }
                StatementKind::VarargMany(dsts) => {
                    for &d in dsts {
                        set_bit(&mut cur, d);
                    }
                }
                StatementKind::Defer { values, trailing } => {
                    for v in values {
                        check_operand_reads(v, &cur, &mut maybe_uninit, n_locals);
                    }
                    if let Some(src) = trailing {
                        check_spread_reads(src, &cur, &mut maybe_uninit, n_locals);
                    }
                }
                StatementKind::HoldReturn { values, source, .. } => {
                    for v in values {
                        check_operand_reads(v, &cur, &mut maybe_uninit, n_locals);
                    }
                    check_spread_reads(source, &cur, &mut maybe_uninit, n_locals);
                }
                StatementKind::CloseUpvals(_)
                | StatementKind::DeferBlock
                | StatementKind::RunDefers
                | StatementKind::DebugLocal { .. }
                | StatementKind::DebugScopeEnd { .. } => {}
            }
        }
        match &bb.terminator {
            TerminatorKind::Goto(_) | TerminatorKind::Unreachable => {}
            TerminatorKind::SwitchBool { cond, .. } => {
                check_operand_reads(cond, &cur, &mut maybe_uninit, n_locals);
            }
            TerminatorKind::Call { callee, args, .. } => {
                check_operand_reads(callee, &cur, &mut maybe_uninit, n_locals);
                for a in args {
                    check_operand_reads(a, &cur, &mut maybe_uninit, n_locals);
                }
            }
            TerminatorKind::SpreadCall {
                callee,
                fixed_args,
                trailing,
                ..
            } => {
                check_operand_reads(callee, &cur, &mut maybe_uninit, n_locals);
                for a in fixed_args {
                    check_operand_reads(a, &cur, &mut maybe_uninit, n_locals);
                }
                check_spread_reads(trailing, &cur, &mut maybe_uninit, n_locals);
            }
            TerminatorKind::SpreadList { table, source, .. } => {
                mark_local_read(*table, &cur, &mut maybe_uninit);
                check_spread_reads(source, &cur, &mut maybe_uninit, n_locals);
            }
            TerminatorKind::SpreadReturn { values, source } => {
                for v in values {
                    check_operand_reads(v, &cur, &mut maybe_uninit, n_locals);
                }
                check_spread_reads(source, &cur, &mut maybe_uninit, n_locals);
            }
            TerminatorKind::ForPrep {
                base, limit, step, ..
            } => {
                mark_local_read(*base, &cur, &mut maybe_uninit);
                mark_local_read(*limit, &cur, &mut maybe_uninit);
                mark_local_read(*step, &cur, &mut maybe_uninit);
            }
            TerminatorKind::ForLoop { base, .. } => {
                mark_local_read(*base, &cur, &mut maybe_uninit);
            }
            TerminatorKind::TForStep {
                base, state, ctrl, ..
            } => {
                mark_local_read(*base, &cur, &mut maybe_uninit);
                mark_local_read(*state, &cur, &mut maybe_uninit);
                mark_local_read(*ctrl, &cur, &mut maybe_uninit);
            }
            TerminatorKind::Return(ops) => {
                for op in ops {
                    check_operand_reads(op, &cur, &mut maybe_uninit, n_locals);
                }
            }
        }
    }

    maybe_uninit
}

fn check_operand_reads(op: &Operand, cur: &[u64], maybe_uninit: &mut [bool], n_locals: usize) {
    if let Operand::Copy(place) | Operand::Move(place) = op {
        let idx = place.local.0 as usize;
        if idx < n_locals && (cur[idx / 64] & (1u64 << (idx % 64))) == 0 {
            maybe_uninit[idx] = true;
        }
        for proj in &place.projections {
            if let Projection::Index(idx_op) = proj {
                check_operand_reads(idx_op, cur, maybe_uninit, n_locals);
            }
        }
    }
}

fn check_spread_reads(
    src: &crate::compiler::mir::cfg::MirSpreadSource,
    cur: &[u64],
    maybe_uninit: &mut [bool],
    n_locals: usize,
) {
    if let crate::compiler::mir::cfg::MirSpreadSource::Call {
        callee,
        args,
        trailing,
    } = src
    {
        check_operand_reads(callee, cur, maybe_uninit, n_locals);
        for a in args {
            check_operand_reads(a, cur, maybe_uninit, n_locals);
        }
        if let Some(inner) = trailing {
            check_spread_reads(inner, cur, maybe_uninit, n_locals);
        }
    }
}

struct Solver<'a> {
    fns: Vec<FlatFn<'a>>,
    local_types: Vec<Vec<RuntimeType>>,
    local_signs: Vec<Vec<IntSign>>,
    local_closures: Vec<Vec<KnownClosure>>,
    fn_return_types: Vec<RuntimeType>,
}

impl<'a> Solver<'a> {
    fn new(program: &'a MirProgram) -> Self {
        let mut fns = Vec::new();
        flatten_bodies(&program.main, None, &mut fns);
        let mut local_types = Vec::with_capacity(fns.len());
        let mut local_signs = Vec::with_capacity(fns.len());
        let mut local_closures = Vec::with_capacity(fns.len());

        for flat in &fns {
            let n = flat.body.locals.len();
            let maybe_uninit = compute_maybe_uninitialized(flat.body, &flat.reachable);
            let mut tys = vec![RuntimeType::Bottom; n];
            let mut signs = vec![IntSign::Bottom; n];
            let mut closures = vec![KnownClosure::Unassigned; n];
            for (idx, decl) in flat.body.locals.iter().enumerate() {
                if decl.kind == LocalKind::Arg {
                    tys[idx] = RuntimeType::Any;
                    signs[idx] = IntSign::Any;
                    closures[idx] = KnownClosure::Dynamic;
                } else if maybe_uninit[idx] {
                    tys[idx] = RuntimeType::Nil;
                    signs[idx] = IntSign::Any;
                    closures[idx] = KnownClosure::Dynamic;
                }
            }
            local_types.push(tys);
            local_signs.push(signs);
            local_closures.push(closures);
        }

        let fn_return_types = vec![RuntimeType::Bottom; fns.len()];
        Self {
            fns,
            local_types,
            local_signs,
            local_closures,
            fn_return_types,
        }
    }

    fn join_local(
        &mut self,
        fn_id: FnId,
        local: LocalId,
        ty: RuntimeType,
        sign: IntSign,
        closure: KnownClosure,
    ) -> bool {
        let idx = local.0 as usize;
        if idx >= self.local_types[fn_id].len() {
            return false;
        }
        let mut changed = false;
        let next_ty = self.local_types[fn_id][idx].join(ty);
        if next_ty != self.local_types[fn_id][idx] {
            self.local_types[fn_id][idx] = next_ty;
            changed = true;
        }
        let next_sign = self.local_signs[fn_id][idx].join(sign);
        if next_sign != self.local_signs[fn_id][idx] {
            self.local_signs[fn_id][idx] = next_sign;
            changed = true;
        }
        let next_closure = self.local_closures[fn_id][idx].join(closure);
        if next_closure != self.local_closures[fn_id][idx] {
            self.local_closures[fn_id][idx] = next_closure;
            changed = true;
        }
        changed
    }

    fn join_return(&mut self, fn_id: FnId, ty: RuntimeType) -> bool {
        let next = self.fn_return_types[fn_id].join(ty);
        if next != self.fn_return_types[fn_id] {
            self.fn_return_types[fn_id] = next;
            true
        } else {
            false
        }
    }

    fn eval_operand(&self, fn_id: FnId, op: &Operand) -> (RuntimeType, IntSign, KnownClosure) {
        match op {
            Operand::Constant(c) => {
                let ty = match c {
                    MirConst::Nil => RuntimeType::Nil,
                    MirConst::Bool(_) => RuntimeType::Bool,
                    MirConst::Int(_) => RuntimeType::Int,
                    MirConst::Float(_) => RuntimeType::Float,
                    MirConst::String(_) => RuntimeType::String,
                };
                (ty, IntSign::from_const(c), KnownClosure::Dynamic)
            }
            Operand::Copy(place) | Operand::Move(place) => {
                if !place.projections.is_empty() {
                    return (RuntimeType::Any, IntSign::Any, KnownClosure::Dynamic);
                }
                let idx = place.local.0 as usize;
                let ty = self.local_types[fn_id]
                    .get(idx)
                    .copied()
                    .unwrap_or(RuntimeType::Any);
                let sign = self.local_signs[fn_id]
                    .get(idx)
                    .copied()
                    .unwrap_or(IntSign::Any);
                let closure = self.local_closures[fn_id]
                    .get(idx)
                    .copied()
                    .unwrap_or(KnownClosure::Dynamic);
                (ty, sign, closure)
            }
        }
    }

    fn eval_rvalue(&self, fn_id: FnId, rv: &Rvalue) -> (RuntimeType, IntSign, KnownClosure) {
        match rv {
            Rvalue::Use(op) => self.eval_operand(fn_id, op),
            Rvalue::UnaryOp { op, src } => {
                let (st, _, _) = self.eval_operand(fn_id, src);
                let ty = match op {
                    UnOp::Not => RuntimeType::Bool,
                    UnOp::BitNot => RuntimeType::Int,
                    UnOp::Len => match st {
                        RuntimeType::Bottom => RuntimeType::Bottom,
                        RuntimeType::String => RuntimeType::Int,
                        _ => RuntimeType::Any,
                    },
                    UnOp::Neg => match st {
                        RuntimeType::Bottom => RuntimeType::Bottom,
                        RuntimeType::Int => RuntimeType::Int,
                        RuntimeType::Float => RuntimeType::Float,
                        RuntimeType::Number => RuntimeType::Number,
                        _ => RuntimeType::Any,
                    },
                };
                (ty, IntSign::Any, KnownClosure::Dynamic)
            }
            Rvalue::BinaryOp { op, lhs, rhs } => {
                let (lt, _, _) = self.eval_operand(fn_id, lhs);
                let (rt, rsign, _) = self.eval_operand(fn_id, rhs);
                let ty = match op {
                    BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                        RuntimeType::Bool
                    }
                    BinOp::BitAnd
                    | BinOp::BitOr
                    | BinOp::BitXor
                    | BinOp::Shl
                    | BinOp::Shr
                    | BinOp::LShl
                    | BinOp::LShr => RuntimeType::Int,
                    BinOp::IDiv | BinOp::Mod => {
                        if lt == RuntimeType::Bottom || rt == RuntimeType::Bottom {
                            RuntimeType::Bottom
                        } else if lt == RuntimeType::Int && rt == RuntimeType::Int {
                            RuntimeType::Int
                        } else if lt == RuntimeType::Float || rt == RuntimeType::Float {
                            RuntimeType::Float
                        } else {
                            RuntimeType::Number
                        }
                    }
                    BinOp::Div => {
                        if lt == RuntimeType::Bottom || rt == RuntimeType::Bottom {
                            RuntimeType::Bottom
                        } else if lt.is_numeric() && rt.is_numeric() {
                            RuntimeType::Float
                        } else {
                            RuntimeType::Any
                        }
                    }
                    BinOp::Add | BinOp::Sub | BinOp::Mul => {
                        if lt == RuntimeType::Bottom || rt == RuntimeType::Bottom {
                            RuntimeType::Bottom
                        } else if !lt.is_numeric() || !rt.is_numeric() {
                            RuntimeType::Any
                        } else if lt == RuntimeType::Int && rt == RuntimeType::Int {
                            RuntimeType::Int
                        } else if lt == RuntimeType::Float || rt == RuntimeType::Float {
                            RuntimeType::Float
                        } else {
                            RuntimeType::Number
                        }
                    }
                    BinOp::Pow => {
                        if lt == RuntimeType::Bottom || rt == RuntimeType::Bottom {
                            RuntimeType::Bottom
                        } else if !lt.is_numeric() || !rt.is_numeric() {
                            RuntimeType::Any
                        } else if lt == RuntimeType::Float || rt == RuntimeType::Float {
                            RuntimeType::Float
                        } else if lt == RuntimeType::Int && rt == RuntimeType::Int {
                            match rsign {
                                IntSign::Bottom => RuntimeType::Bottom,
                                IntSign::NonNeg => RuntimeType::Int,
                                IntSign::Neg => RuntimeType::Float,
                                IntSign::Any => RuntimeType::Number,
                            }
                        } else if rsign == IntSign::Neg {
                            RuntimeType::Float
                        } else {
                            RuntimeType::Number
                        }
                    }
                    BinOp::Concat => {
                        if lt == RuntimeType::Bottom || rt == RuntimeType::Bottom {
                            RuntimeType::Bottom
                        } else if !lt.can_be_table() && !rt.can_be_table() {
                            RuntimeType::String
                        } else {
                            RuntimeType::Any
                        }
                    }
                    BinOp::And | BinOp::Or | BinOp::Coalesce => RuntimeType::Any,
                };
                (ty, IntSign::Any, KnownClosure::Dynamic)
            }
            Rvalue::Global(_) | Rvalue::ModuleImport { .. } | Rvalue::Vararg => {
                (RuntimeType::Any, IntSign::Any, KnownClosure::Dynamic)
            }
            Rvalue::NewTable { .. } => (RuntimeType::Table, IntSign::Any, KnownClosure::Dynamic),
            Rvalue::Closure { fn_idx, .. } => {
                let target = self.fns[fn_id]
                    .child_ids
                    .get(*fn_idx)
                    .copied()
                    .map_or(KnownClosure::Dynamic, KnownClosure::Known);
                (RuntimeType::Function, IntSign::Any, target)
            }
            Rvalue::Upvalue(idx) => {
                if let Some((owner_fn, owner_local)) = self.fns[fn_id]
                    .upvalue_targets
                    .get(*idx as usize)
                    .copied()
                    .flatten()
                {
                    let lidx = owner_local.0 as usize;
                    let ty = self.local_types[owner_fn]
                        .get(lidx)
                        .copied()
                        .unwrap_or(RuntimeType::Any);
                    let sign = self.local_signs[owner_fn]
                        .get(lidx)
                        .copied()
                        .unwrap_or(IntSign::Any);
                    let closure = self.local_closures[owner_fn]
                        .get(lidx)
                        .copied()
                        .unwrap_or(KnownClosure::Dynamic);
                    (ty, sign, closure)
                } else {
                    (RuntimeType::Any, IntSign::Any, KnownClosure::Dynamic)
                }
            }
        }
    }

    fn eval_call_first_return(&self, fn_id: FnId, callee: &Operand) -> RuntimeType {
        let (cty, _, closure) = self.eval_operand(fn_id, callee);
        match closure {
            KnownClosure::Known(target_fn) => self.fn_return_types[target_fn],
            KnownClosure::Unassigned if cty == RuntimeType::Bottom => RuntimeType::Bottom,
            KnownClosure::Unassigned | KnownClosure::Dynamic => RuntimeType::Any,
        }
    }

    fn solve(&mut self) {
        let fn_count = self.fns.len();
        let mut changed = true;
        while changed {
            changed = false;
            for fn_id in 0..fn_count {
                let body = self.fns[fn_id].body;
                for (bb_idx, bb) in body.blocks.iter().enumerate() {
                    if !self.fns[fn_id].reachable[bb_idx] {
                        continue;
                    }
                    for stmt in &bb.statements {
                        match &stmt.kind {
                            StatementKind::Assign(place, rvalue) => {
                                if place.projections.is_empty() {
                                    let (ty, sign, closure) = self.eval_rvalue(fn_id, rvalue);
                                    if self.join_local(fn_id, place.local, ty, sign, closure) {
                                        changed = true;
                                    }
                                }
                            }
                            StatementKind::SetUpval { index, value } => {
                                if let Some((owner_fn, owner_local)) = self.fns[fn_id]
                                    .upvalue_targets
                                    .get(*index as usize)
                                    .copied()
                                    .flatten()
                                {
                                    let (ty, sign, closure) = self.eval_operand(fn_id, value);
                                    if self.join_local(owner_fn, owner_local, ty, sign, closure) {
                                        changed = true;
                                    }
                                }
                            }
                            StatementKind::VarargMany(dsts) => {
                                for &d in dsts {
                                    if self.join_local(
                                        fn_id,
                                        d,
                                        RuntimeType::Any,
                                        IntSign::Any,
                                        KnownClosure::Dynamic,
                                    ) {
                                        changed = true;
                                    }
                                }
                            }
                            StatementKind::SetGlobal { .. }
                            | StatementKind::AppendArray { .. }
                            | StatementKind::CloseUpvals(_)
                            | StatementKind::DeferBlock
                            | StatementKind::Defer { .. }
                            | StatementKind::HoldReturn { .. }
                            | StatementKind::RunDefers
                            | StatementKind::DebugLocal { .. }
                            | StatementKind::DebugScopeEnd { .. } => {}
                        }
                    }

                    match &bb.terminator {
                        TerminatorKind::Call { dsts, callee, .. }
                        | TerminatorKind::SpreadCall { dsts, callee, .. } => {
                            let first_ret = self.eval_call_first_return(fn_id, callee);
                            for (pos, &d) in dsts.iter().enumerate() {
                                let ty = if pos == 0 {
                                    first_ret
                                } else {
                                    RuntimeType::Any
                                };
                                if self.join_local(
                                    fn_id,
                                    d,
                                    ty,
                                    IntSign::Any,
                                    KnownClosure::Dynamic,
                                ) {
                                    changed = true;
                                }
                            }
                        }
                        TerminatorKind::ForPrep {
                            base,
                            step,
                            loop_var,
                            ..
                        } => {
                            let bt = self.local_types[fn_id]
                                .get(base.0 as usize)
                                .copied()
                                .unwrap_or(RuntimeType::Any);
                            let st = self.local_types[fn_id]
                                .get(step.0 as usize)
                                .copied()
                                .unwrap_or(RuntimeType::Any);
                            let step_ty = if bt == RuntimeType::Bottom || st == RuntimeType::Bottom
                            {
                                RuntimeType::Bottom
                            } else if bt == RuntimeType::Int && st == RuntimeType::Int {
                                RuntimeType::Int
                            } else if bt == RuntimeType::Float || st == RuntimeType::Float {
                                RuntimeType::Float
                            } else {
                                RuntimeType::Number
                            };
                            if self.join_local(
                                fn_id,
                                *base,
                                step_ty,
                                IntSign::Any,
                                KnownClosure::Dynamic,
                            ) {
                                changed = true;
                            }
                            if self.join_local(
                                fn_id,
                                *loop_var,
                                step_ty,
                                IntSign::Any,
                                KnownClosure::Dynamic,
                            ) {
                                changed = true;
                            }
                        }
                        TerminatorKind::TForStep {
                            base,
                            state,
                            ctrl,
                            vars,
                            ..
                        } => {
                            let slots = [*base, *state, *ctrl].into_iter();
                            for id in slots.chain(vars.iter().copied()) {
                                if self.join_local(
                                    fn_id,
                                    id,
                                    RuntimeType::Any,
                                    IntSign::Any,
                                    KnownClosure::Dynamic,
                                ) {
                                    changed = true;
                                }
                            }
                        }
                        TerminatorKind::Return(ops) => {
                            let ret_ty = if let Some(first) = ops.first() {
                                self.eval_operand(fn_id, first).0
                            } else {
                                RuntimeType::Nil
                            };
                            if self.join_return(fn_id, ret_ty) {
                                changed = true;
                            }
                        }
                        TerminatorKind::SpreadReturn { values, .. } => {
                            let ret_ty = if let Some(first) = values.first() {
                                self.eval_operand(fn_id, first).0
                            } else {
                                RuntimeType::Any
                            };
                            if self.join_return(fn_id, ret_ty) {
                                changed = true;
                            }
                        }
                        TerminatorKind::Goto(_)
                        | TerminatorKind::SwitchBool { .. }
                        | TerminatorKind::SpreadList { .. }
                        | TerminatorKind::ForLoop { .. }
                        | TerminatorKind::Unreachable => {}
                    }
                }
            }
        }
    }
}

fn write_back_body(
    body: &mut MirBody,
    next_id: &mut FnId,
    local_types: &[Vec<RuntimeType>],
    local_closures: &[Vec<KnownClosure>],
    fn_return_types: &[RuntimeType],
) {
    let id = *next_id;
    *next_id += 1;

    body.return_type = fn_return_types[id].to_neyuki();
    for (idx, decl) in body.locals.iter_mut().enumerate() {
        let rt = local_types[id][idx];
        decl.ty = match (rt, local_closures[id][idx]) {
            (RuntimeType::Function, KnownClosure::Known(target)) => NeyukiType::Function {
                params: Vec::new(),
                return_type: Box::new(fn_return_types[target].to_neyuki()),
                is_vararg: true,
            },
            _ => rt.to_neyuki(),
        };
    }

    for child in &mut body.functions {
        write_back_body(child, next_id, local_types, local_closures, fn_return_types);
    }
}

/// Computes sound runtime types for every local and function return in
/// `program`, overwriting the optimistic types inherited from THIR.
pub fn infer_mir_types(program: &mut MirProgram) {
    let (local_types, local_closures, fn_return_types) = {
        let mut solver = Solver::new(program);
        solver.solve();
        (
            solver.local_types,
            solver.local_closures,
            solver.fn_return_types,
        )
    };
    let mut next_id = 0;
    write_back_body(
        &mut program.main,
        &mut next_id,
        &local_types,
        &local_closures,
        &fn_return_types,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::hir::lower_ast;
    use crate::compiler::mir::{lower_thir_to_mir, optimize_mir};
    use crate::compiler::thir::lower_hir_to_thir;
    use crate::compiler::{OptLevel, compile_source};

    fn compile_mir(source: &str, opt_level: OptLevel) -> MirProgram {
        let stmts = compile_source(source).expect("syntax error");
        let hir = lower_ast(&stmts, None, opt_level);
        let thir = lower_hir_to_thir(&hir);
        let mut mir = lower_thir_to_mir(&thir, false);
        optimize_mir(&mut mir, opt_level);
        mir
    }

    fn local_ty<'a>(body: &'a MirBody, name: &str) -> &'a NeyukiType {
        &body
            .locals
            .iter()
            .find(|l| l.name.as_deref() == Some(name))
            .unwrap_or_else(|| panic!("local '{}' not found in {:?}", name, body.name))
            .ty
    }

    #[test]
    fn reassignment_widens_int_to_number_and_any() {
        let mir = compile_mir("local z = 1\nz = 2.5\nreturn z", OptLevel::O0);
        assert_eq!(local_ty(&mir.main, "z"), &NeyukiType::Number);
        assert_eq!(mir.main.return_type, NeyukiType::Number);

        let mir = compile_mir("local z = 1\nz = \"hi\"\nreturn z", OptLevel::O0);
        assert_eq!(local_ty(&mir.main, "z"), &NeyukiType::Any);
        assert_eq!(mir.main.return_type, NeyukiType::Any);
    }

    #[test]
    fn loop_read_before_reassignment_still_widens_both_locals() {
        let code = "\
local z = 1
local y = 0
for i = 1, 3 do
  y = z + 1
  z = 2.5
end
return y";
        let mir = compile_mir(code, OptLevel::O1);
        assert_eq!(local_ty(&mir.main, "z"), &NeyukiType::Number);
        assert_eq!(local_ty(&mir.main, "y"), &NeyukiType::Number);
        assert_eq!(local_ty(&mir.main, "i"), &NeyukiType::Int);
    }

    #[test]
    fn modulo_and_idiv_respect_float_and_unknown_operands() {
        let code = "\
local function mod_any(a)
  local r = a % 2
  return r
end
local function idiv_any(a)
  local r = a // 2
  return r
end
local fi = 3.5 % 2
local ii = 7 % 2
local fd = 3.5 // 2
local id = 7 // 2
return mod_any, idiv_any, fi, ii, fd, id";
        let mir = compile_mir(code, OptLevel::O0);
        assert_eq!(local_ty(&mir.main.functions[0], "r"), &NeyukiType::Number);
        assert_eq!(mir.main.functions[0].return_type, NeyukiType::Number);
        assert_eq!(local_ty(&mir.main.functions[1], "r"), &NeyukiType::Number);
        assert_eq!(mir.main.functions[1].return_type, NeyukiType::Number);
        assert_eq!(local_ty(&mir.main, "fi"), &NeyukiType::Float);
        assert_eq!(local_ty(&mir.main, "ii"), &NeyukiType::Int);
        assert_eq!(local_ty(&mir.main, "fd"), &NeyukiType::Float);
        assert_eq!(local_ty(&mir.main, "id"), &NeyukiType::Int);
    }

    #[test]
    fn explicit_any_local_assigned_float_later_is_not_string() {
        let code = "\
local x: any = \"5\"
x = 2.5
return x";
        let mir = compile_mir(code, OptLevel::O0);
        assert_eq!(local_ty(&mir.main, "x"), &NeyukiType::Any);
        assert_eq!(mir.main.return_type, NeyukiType::Any);
    }

    #[test]
    fn annotated_parameters_and_unchecked_local_annotations_stay_any() {
        let code = "\
local function f(n: int): int
  local m: int = n
  local sum = m + 1
  return sum
end
return f";
        let mir = compile_mir(code, OptLevel::O1);
        let f = &mir.main.functions[0];
        assert_eq!(local_ty(f, "n"), &NeyukiType::Any);
        assert_eq!(local_ty(f, "m"), &NeyukiType::Any);
        assert_eq!(local_ty(f, "sum"), &NeyukiType::Any);
        assert_eq!(f.return_type, NeyukiType::Any);
    }

    #[test]
    fn closure_upvalue_write_widens_outer_and_sibling_closures() {
        let code = "\
local z = 1
local function read_z()
  local v = z + 1
  return v
end
local function corrupt_z()
  z = 2.5
end
return read_z, corrupt_z";
        let mir = compile_mir(code, OptLevel::O1);
        assert_eq!(local_ty(&mir.main, "z"), &NeyukiType::Number);
        assert_eq!(local_ty(&mir.main.functions[0], "v"), &NeyukiType::Number);
        assert_eq!(mir.main.functions[0].return_type, NeyukiType::Number);
    }

    #[test]
    fn transitive_nested_closure_write_widens_ancestor_local() {
        let code = "\
local z = 1
local function mid()
  local function inner()
    z = \"oops\"
  end
  return inner
end
return mid, z";
        let mir = compile_mir(code, OptLevel::O1);
        assert_eq!(local_ty(&mir.main, "z"), &NeyukiType::Any);
    }

    #[test]
    fn pow_with_unknown_or_negative_int_exponent_is_not_int() {
        let code = "\
local a = 2
local b = 1
b = b - 2
local dyn_pow = a ^ b
local pos_pow = a ^ 3
local neg_pow = a ^ -1
return dyn_pow, pos_pow, neg_pow";
        let mir = compile_mir(code, OptLevel::O0);
        assert_eq!(local_ty(&mir.main, "dyn_pow"), &NeyukiType::Number);
        assert_eq!(local_ty(&mir.main, "pos_pow"), &NeyukiType::Int);
        // At -O0 `-1` is a UnaryOp(Neg, 1), so `neg_pow` is conservatively Number;
        // at -O1 constant folding turns `-1` into a negative constant -> Float.
        assert_eq!(local_ty(&mir.main, "neg_pow"), &NeyukiType::Number);

        let mir_o1 = compile_mir("local a = 2\nlocal r = a ^ -1\nreturn r", OptLevel::O1);
        assert_eq!(local_ty(&mir_o1.main, "r"), &NeyukiType::Float);
    }

    #[test]
    fn metamethod_operators_on_tables_stay_any() {
        let code = "\
local t = {}
local a = t + 1
local b = t / 2
local c = -t
local d = #t
local e = t .. \"x\"
local s = \"abc\"
local slen = #s
local scat = s .. 1
return a, b, c, d, e, slen, scat";
        let mir = compile_mir(code, OptLevel::O0);
        assert_eq!(local_ty(&mir.main, "a"), &NeyukiType::Any);
        assert_eq!(local_ty(&mir.main, "b"), &NeyukiType::Any);
        assert_eq!(local_ty(&mir.main, "c"), &NeyukiType::Any);
        assert_eq!(local_ty(&mir.main, "d"), &NeyukiType::Any);
        assert_eq!(local_ty(&mir.main, "e"), &NeyukiType::Any);
        assert_eq!(local_ty(&mir.main, "slen"), &NeyukiType::Int);
        assert_eq!(local_ty(&mir.main, "scat"), &NeyukiType::String);
    }

    #[test]
    fn numeric_for_loop_preserves_int_and_widens_on_body_mutation() {
        let code = "\
local function run(max_n)
  local acc = 0
  for i = 1, max_n do
    acc = acc + i
  end
  for j = 1, 10, 0.5 do
    local y = j + 1
  end
  for k = 1, 5 do
    k = 2.5
  end
  return acc
end
return run";
        let mir = compile_mir(code, OptLevel::O1);
        let run = &mir.main.functions[0];
        assert_eq!(local_ty(run, "i"), &NeyukiType::Int);
        assert_eq!(local_ty(run, "acc"), &NeyukiType::Int);
        assert_eq!(local_ty(run, "j"), &NeyukiType::Float);
        assert_eq!(local_ty(run, "y"), &NeyukiType::Float);
        assert_eq!(local_ty(run, "k"), &NeyukiType::Number);
        assert_eq!(run.return_type, NeyukiType::Int);
    }

    #[test]
    fn value_blocks_ignore_unreachable_nil_fallback() {
        let code = "\
local function pick(c)
  local x = if c then 1 else 2
  local y = if c then 1 else 2.5
  return x, y
end
return pick";
        for opt in [OptLevel::O0, OptLevel::O1] {
            let mir = compile_mir(code, opt);
            let pick = &mir.main.functions[0];
            assert_eq!(local_ty(pick, "x"), &NeyukiType::Int, "{opt:?}");
            assert_eq!(local_ty(pick, "y"), &NeyukiType::Number, "{opt:?}");
        }
    }

    #[test]
    fn known_closure_return_propagation_and_reassignment_invalidation() {
        let code = "\
local seed = 12345
local function next_seed()
  seed = (seed * 3 + 1) % 97
  return seed
end
local a = next_seed()
local f = function() return 1 end
f = function() return \"str\" end
local b = f()
local function maybe(c)
  if c then return 1 end
end
local c = maybe(true)
return a, b, c";
        let mir = compile_mir(code, OptLevel::O1);
        assert_eq!(local_ty(&mir.main, "seed"), &NeyukiType::Int);
        assert_eq!(mir.main.functions[0].return_type, NeyukiType::Int);
        assert_eq!(local_ty(&mir.main, "a"), &NeyukiType::Int);
        assert_eq!(local_ty(&mir.main, "b"), &NeyukiType::Any);
        assert_eq!(local_ty(&mir.main, "c"), &NeyukiType::Any);
    }

    #[test]
    fn uninitialized_branch_read_widens_with_nil() {
        use crate::compiler::mir::cfg::{BasicBlockData, LocalDecl, Place, Statement};

        let cond = LocalId(0);
        let x = LocalId(1);
        let mut mir = MirProgram {
            main: MirBody {
                name: Some("main".to_string()),
                params: Vec::new(),
                num_params: 1,
                is_vararg: false,
                return_type: NeyukiType::Any,
                locals: vec![
                    LocalDecl {
                        id: cond,
                        name: Some("c".to_string()),
                        kind: LocalKind::Arg,
                        ty: NeyukiType::Any,
                        binding: None,
                    },
                    LocalDecl {
                        id: x,
                        name: Some("x".to_string()),
                        kind: LocalKind::Var,
                        ty: NeyukiType::Int,
                        binding: None,
                    },
                ],
                upvalues: Vec::new(),
                blocks: vec![
                    BasicBlockData {
                        id: BasicBlockId(0),
                        statements: Vec::new(),
                        terminator: TerminatorKind::SwitchBool {
                            cond: Operand::Copy(Place::local(cond)),
                            true_bb: BasicBlockId(2),
                            false_bb: BasicBlockId(1),
                        },
                    },
                    BasicBlockData {
                        id: BasicBlockId(1),
                        statements: vec![Statement {
                            line: 1,
                            kind: StatementKind::Assign(
                                Place::local(x),
                                Rvalue::Use(Operand::Constant(MirConst::Int(1.into()))),
                            ),
                        }],
                        terminator: TerminatorKind::Goto(BasicBlockId(2)),
                    },
                    BasicBlockData {
                        id: BasicBlockId(2),
                        statements: Vec::new(),
                        terminator: TerminatorKind::Return(vec![Operand::Copy(Place::local(x))]),
                    },
                ],
                functions: Vec::new(),
            },
            structs: Vec::new(),
        };
        infer_mir_types(&mut mir);
        assert_eq!(local_ty(&mir.main, "x"), &NeyukiType::Any);
        assert_eq!(mir.main.return_type, NeyukiType::Any);
    }

    #[test]
    fn o1_pruned_branch_tightens_local_type() {
        let code = "\
local flag = false
local x = 1
if flag then
  x = 2.5
end
return x";
        let mir_o0 = compile_mir(code, OptLevel::O0);
        assert_eq!(local_ty(&mir_o0.main, "x"), &NeyukiType::Number);
        let mir_o1 = compile_mir(code, OptLevel::O1);
        assert_eq!(local_ty(&mir_o1.main, "x"), &NeyukiType::Int);
    }

    #[test]
    fn tfor_step_widens_base_state_ctrl_and_vars() {
        let assert_tfor_any = |body: &MirBody| {
            let mut found = false;
            for bb in &body.blocks {
                if let TerminatorKind::TForStep {
                    base,
                    state,
                    ctrl,
                    vars,
                    ..
                } = &bb.terminator
                {
                    found = true;
                    for id in [*base, *state, *ctrl]
                        .into_iter()
                        .chain(vars.iter().copied())
                    {
                        assert_eq!(
                            body.locals[id.0 as usize].ty,
                            NeyukiType::Any,
                            "slot _{} should be any",
                            id.0
                        );
                    }
                }
            }
            assert!(found, "expected TForStep terminator");
        };

        let table_mir = compile_mir(
            "local t = { a = 1 }\nfor k, v in t do print(k, v) end",
            OptLevel::O1,
        );
        assert_tfor_any(&table_mir.main);

        let closure_mir = compile_mir(
            "\
local i = 0
local function iter()
  i += 1
  if i <= 3 then return i end
  return nil
end
for v in iter do
  print(v)
end",
            OptLevel::O1,
        );
        assert_tfor_any(&closure_mir.main);
    }
}
