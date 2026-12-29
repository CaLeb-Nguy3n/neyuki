//! Algebraic identities and strength reduction on CFG instructions.
//!
//! Only applies rewrites that preserve Neyuki's dynamic runtime semantics:
//! - arithmetic / bitwise identities require the non-constant operand to be
//!   statically known as an integer (or numeric constant/range) so table
//!   metamethods (`__add`, `__mul`, etc.) or float `-0.0`/`NaN` edge cases are
//!   never silently bypassed;
//! - string concatenation identities require the operand to be statically known
//!   as a `string`.

use num_bigint::BigInt;
use num_traits::{One, Zero};

use crate::compiler::ir::block::ControlFlowGraph;
use crate::compiler::ir::inst::IrInst;
use crate::compiler::ir::types::{IrBinaryOp, IrConstant, IrUnaryOp, IrVar};
use crate::compiler::value_tracking::{TrackedValue, eval_binop, eval_unop};
use crate::vm::hash::{FxHashMap, FxHashSet, new_map};

fn as_int_const(v: &TrackedValue) -> Option<&BigInt> {
    match v {
        TrackedValue::Const(IrConstant::Int(n)) => Some(n),
        _ => None,
    }
}

fn is_zero(v: &TrackedValue) -> bool {
    as_int_const(v).is_some_and(Zero::is_zero)
}

fn is_one(v: &TrackedValue) -> bool {
    as_int_const(v).is_some_and(One::is_one)
}

fn is_neg_one(v: &TrackedValue) -> bool {
    as_int_const(v).is_some_and(|n| *n == BigInt::from(-1))
}

fn is_empty_string(v: &TrackedValue) -> bool {
    matches!(v, TrackedValue::Const(IrConstant::String(s)) if s.is_empty())
}

#[derive(Clone)]
enum UnOpOrigin {
    Unary(IrUnaryOp, IrVar),
}

fn invalidate_origins(origins: &mut FxHashMap<IrVar, UnOpOrigin>, dst: IrVar) {
    if !origins.is_empty() {
        origins.remove(&dst);
        origins.retain(|_, orig| match orig {
            UnOpOrigin::Unary(_, inner) => *inner != dst,
        });
    }
}

fn rewrite_binop(
    dst: IrVar,
    op: IrBinaryOp,
    lhs: IrVar,
    rhs: IrVar,
    l_val: &TrackedValue,
    r_val: &TrackedValue,
) -> Option<IrInst> {
    match op {
        IrBinaryOp::Add => {
            if is_zero(r_val) && l_val.is_known_int() {
                return Some(IrInst::Move { dst, src: lhs });
            }
            if is_zero(l_val) && r_val.is_known_int() {
                return Some(IrInst::Move { dst, src: rhs });
            }
        }
        IrBinaryOp::Sub => {
            if is_zero(r_val) && l_val.is_known_int() {
                return Some(IrInst::Move { dst, src: lhs });
            }
            if is_zero(l_val) && r_val.is_known_int() {
                return Some(IrInst::UnOp {
                    dst,
                    op: IrUnaryOp::Neg,
                    src: rhs,
                });
            }
            if lhs == rhs && l_val.is_known_int() {
                return Some(IrInst::LoadConst {
                    dst,
                    val: IrConstant::Int(BigInt::zero()),
                });
            }
        }
        IrBinaryOp::Mul => {
            if (is_zero(r_val) && l_val.is_known_int()) || (is_zero(l_val) && r_val.is_known_int())
            {
                return Some(IrInst::LoadConst {
                    dst,
                    val: IrConstant::Int(BigInt::zero()),
                });
            }
            if is_one(r_val) && l_val.is_known_int() {
                return Some(IrInst::Move { dst, src: lhs });
            }
            if is_one(l_val) && r_val.is_known_int() {
                return Some(IrInst::Move { dst, src: rhs });
            }
            if is_neg_one(r_val) && l_val.is_known_int() {
                return Some(IrInst::UnOp {
                    dst,
                    op: IrUnaryOp::Neg,
                    src: lhs,
                });
            }
            if is_neg_one(l_val) && r_val.is_known_int() {
                return Some(IrInst::UnOp {
                    dst,
                    op: IrUnaryOp::Neg,
                    src: rhs,
                });
            }
        }
        IrBinaryOp::IDiv => {
            if is_one(r_val) && l_val.is_known_int() {
                return Some(IrInst::Move { dst, src: lhs });
            }
            if is_neg_one(r_val) && l_val.is_known_int() {
                return Some(IrInst::UnOp {
                    dst,
                    op: IrUnaryOp::Neg,
                    src: lhs,
                });
            }
        }
        IrBinaryOp::Mod => {
            if (is_one(r_val) || is_neg_one(r_val)) && l_val.is_known_int() {
                return Some(IrInst::LoadConst {
                    dst,
                    val: IrConstant::Int(BigInt::zero()),
                });
            }
        }
        IrBinaryOp::BitAnd => {
            if (is_zero(r_val) && l_val.is_known_int()) || (is_zero(l_val) && r_val.is_known_int())
            {
                return Some(IrInst::LoadConst {
                    dst,
                    val: IrConstant::Int(BigInt::zero()),
                });
            }
            if is_neg_one(r_val) && l_val.is_known_int() {
                return Some(IrInst::Move { dst, src: lhs });
            }
            if is_neg_one(l_val) && r_val.is_known_int() {
                return Some(IrInst::Move { dst, src: rhs });
            }
            if lhs == rhs && l_val.is_known_int() {
                return Some(IrInst::Move { dst, src: lhs });
            }
        }
        IrBinaryOp::BitOr => {
            if is_zero(r_val) && l_val.is_known_int() {
                return Some(IrInst::Move { dst, src: lhs });
            }
            if is_zero(l_val) && r_val.is_known_int() {
                return Some(IrInst::Move { dst, src: rhs });
            }
            if lhs == rhs && l_val.is_known_int() {
                return Some(IrInst::Move { dst, src: lhs });
            }
        }
        IrBinaryOp::BitXor => {
            if is_zero(r_val) && l_val.is_known_int() {
                return Some(IrInst::Move { dst, src: lhs });
            }
            if is_zero(l_val) && r_val.is_known_int() {
                return Some(IrInst::Move { dst, src: rhs });
            }
            if lhs == rhs && l_val.is_known_int() {
                return Some(IrInst::LoadConst {
                    dst,
                    val: IrConstant::Int(BigInt::zero()),
                });
            }
        }
        IrBinaryOp::Shl | IrBinaryOp::Shr => {
            if is_zero(r_val) && l_val.is_known_int() {
                return Some(IrInst::Move { dst, src: lhs });
            }
        }
        IrBinaryOp::Concat => {
            if is_empty_string(r_val) && l_val.is_known_string() {
                return Some(IrInst::Move { dst, src: lhs });
            }
            if is_empty_string(l_val) && r_val.is_known_string() {
                return Some(IrInst::Move { dst, src: rhs });
            }
        }
        IrBinaryOp::Eq
            if lhs == rhs
                && (l_val.is_known_int() || l_val.is_known_string() || l_val.is_known_bool()) =>
        {
            return Some(IrInst::LoadConst {
                dst,
                val: IrConstant::Bool(true),
            });
        }
        IrBinaryOp::Ne
            if lhs == rhs
                && (l_val.is_known_int() || l_val.is_known_string() || l_val.is_known_bool()) =>
        {
            return Some(IrInst::LoadConst {
                dst,
                val: IrConstant::Bool(false),
            });
        }
        IrBinaryOp::Lt | IrBinaryOp::Gt if lhs == rhs && l_val.is_known_int() => {
            return Some(IrInst::LoadConst {
                dst,
                val: IrConstant::Bool(false),
            });
        }
        IrBinaryOp::Le | IrBinaryOp::Ge if lhs == rhs && l_val.is_known_int() => {
            return Some(IrInst::LoadConst {
                dst,
                val: IrConstant::Bool(true),
            });
        }
        _ => {}
    }
    None
}

/// Performs intra-block algebraic simplification and strength reduction on `cfg`.
pub fn strength_reduction_cfg(cfg: &mut ControlFlowGraph) -> bool {
    let captured = super::captured_vars(cfg);
    strength_reduction_cfg_with(cfg, &captured)
}

pub fn strength_reduction_cfg_with(
    cfg: &mut ControlFlowGraph,
    captured: &FxHashSet<IrVar>,
) -> bool {
    let mut changed = false;
    let mut state: FxHashMap<IrVar, TrackedValue> = new_map();
    let mut origins: FxHashMap<IrVar, UnOpOrigin> = new_map();

    for block in &mut cfg.blocks {
        state.clear();
        origins.clear();

        for inst in &mut block.instructions {
            match inst {
                IrInst::LoadConst { dst, val } => {
                    state.insert(*dst, TrackedValue::Const(val.clone()));
                    invalidate_origins(&mut origins, *dst);
                }
                IrInst::LoadNil { dst } => {
                    state.insert(*dst, TrackedValue::Const(IrConstant::Nil));
                    invalidate_origins(&mut origins, *dst);
                }
                IrInst::Move { dst, src } => {
                    let dst_v = *dst;
                    let src_v = *src;
                    let val = if captured.contains(&src_v) {
                        TrackedValue::Bottom
                    } else {
                        state.get(&src_v).cloned().unwrap_or(TrackedValue::Bottom)
                    };
                    state.insert(dst_v, val);
                    if dst_v != src_v {
                        invalidate_origins(&mut origins, dst_v);
                        if !captured.contains(&src_v)
                            && let Some(orig) = origins.get(&src_v).cloned()
                        {
                            origins.insert(dst_v, orig);
                        }
                    }
                }
                IrInst::BinOp { dst, op, lhs, rhs } => {
                    let dst_v = *dst;
                    let op_v = *op;
                    let lhs_v = *lhs;
                    let rhs_v = *rhs;
                    let l_val = if captured.contains(&lhs_v) {
                        &TrackedValue::Bottom
                    } else {
                        state.get(&lhs_v).unwrap_or(&TrackedValue::Bottom)
                    };
                    let r_val = if captured.contains(&rhs_v) {
                        &TrackedValue::Bottom
                    } else {
                        state.get(&rhs_v).unwrap_or(&TrackedValue::Bottom)
                    };
                    let res_val = eval_binop(op_v, l_val, r_val);

                    if !captured.contains(&dst_v)
                        && !captured.contains(&lhs_v)
                        && !captured.contains(&rhs_v)
                        && let Some(rewritten) =
                            rewrite_binop(dst_v, op_v, lhs_v, rhs_v, l_val, r_val)
                    {
                        changed = true;
                        match &rewritten {
                            IrInst::Move { src, .. } => {
                                let v = state.get(src).cloned().unwrap_or(res_val);
                                state.insert(dst_v, v);
                            }
                            IrInst::LoadConst { val, .. } => {
                                state.insert(dst_v, TrackedValue::Const(val.clone()));
                            }
                            _ => {
                                state.insert(dst_v, res_val);
                            }
                        }
                        invalidate_origins(&mut origins, dst_v);
                        *inst = rewritten;
                    } else {
                        if !captured.is_empty() {
                            state.retain(|var, _| !captured.contains(var));
                            if !origins.is_empty() {
                                origins.retain(|var, _| !captured.contains(var));
                            }
                        }
                        state.insert(dst_v, res_val);
                        invalidate_origins(&mut origins, dst_v);
                    }
                }
                IrInst::UnOp { dst, op, src } => {
                    let dst_v = *dst;
                    let op_v = *op;
                    let src_v = *src;
                    let s_val = if captured.contains(&src_v) {
                        &TrackedValue::Bottom
                    } else {
                        state.get(&src_v).unwrap_or(&TrackedValue::Bottom)
                    };
                    let res_val = eval_unop(op_v, s_val);
                    let double_cancel = if !captured.contains(&dst_v)
                        && !captured.contains(&src_v)
                        && let Some(UnOpOrigin::Unary(orig_op, inner)) = origins.get(&src_v)
                        && *orig_op == op_v
                        && !captured.contains(inner)
                    {
                        let inner_val = state.get(inner).unwrap_or(&TrackedValue::Bottom);
                        let cancels = match op_v {
                            IrUnaryOp::Not => inner_val.is_known_bool(),
                            IrUnaryOp::Neg => inner_val.is_known_number(),
                            IrUnaryOp::BitNot => inner_val.is_known_int(),
                            IrUnaryOp::Len => false,
                        };
                        cancels.then_some(*inner)
                    } else {
                        None
                    };

                    if let Some(inner) = double_cancel {
                        changed = true;
                        let v = state.get(&inner).cloned().unwrap_or(res_val);
                        state.insert(dst_v, v);
                        invalidate_origins(&mut origins, dst_v);
                        *inst = IrInst::Move {
                            dst: dst_v,
                            src: inner,
                        };
                    } else {
                        if op_v != IrUnaryOp::Not && !captured.is_empty() {
                            state.retain(|var, _| !captured.contains(var));
                            if !origins.is_empty() {
                                origins.retain(|var, _| !captured.contains(var));
                            }
                        }
                        state.insert(dst_v, res_val);
                        invalidate_origins(&mut origins, dst_v);
                        if dst_v != src_v {
                            origins.insert(dst_v, UnOpOrigin::Unary(op_v, src_v));
                        }
                    }
                }
                IrInst::Call { .. }
                | IrInst::Spread { .. }
                | IrInst::TForCall { .. }
                | IrInst::GetTable { .. }
                | IrInst::SetTable { .. }
                | IrInst::AppendArray { .. } => {
                    if !captured.is_empty() {
                        state.retain(|var, _| !captured.contains(var));
                        if !origins.is_empty() {
                            origins.retain(|var, _| !captured.contains(var));
                        }
                    }
                    inst.for_each_def(|d| {
                        state.remove(&d);
                        invalidate_origins(&mut origins, d);
                    });
                }
                other => {
                    other.for_each_def(|d| {
                        state.remove(&d);
                        invalidate_origins(&mut origins, d);
                    });
                }
            }
        }
    }

    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::ir::block::BasicBlock;
    use crate::compiler::ir::types::IrLabel;

    #[test]
    fn test_strength_reduce_algebraic_int_identities() {
        let mut cfg = ControlFlowGraph::new(IrLabel(0));
        let mut b0 = BasicBlock::new(IrLabel(0));

        let v0 = IrVar(0);
        let v1 = IrVar(1);
        let v2 = IrVar(2);
        let v3 = IrVar(3);
        let v4 = IrVar(4);

        b0.add_instruction(IrInst::LoadConst {
            dst: v0,
            val: IrConstant::Int(BigInt::from(7)),
        });
        b0.add_instruction(IrInst::LoadConst {
            dst: v1,
            val: IrConstant::Int(BigInt::from(0)),
        });
        // v2 = v0 & v1 -> v2 = 0
        b0.add_instruction(IrInst::BinOp {
            dst: v2,
            op: IrBinaryOp::BitAnd,
            lhs: v0,
            rhs: v1,
        });
        // v3 = v2 + v0 -> 0 + v0 -> Move(v0)
        b0.add_instruction(IrInst::BinOp {
            dst: v3,
            op: IrBinaryOp::Add,
            lhs: v2,
            rhs: v0,
        });
        // v4 = v3 - v3 -> 0
        b0.add_instruction(IrInst::BinOp {
            dst: v4,
            op: IrBinaryOp::Sub,
            lhs: v3,
            rhs: v3,
        });
        b0.add_instruction(IrInst::Return(vec![v4]));
        cfg.blocks.push(b0);

        assert!(strength_reduction_cfg(&mut cfg));
        assert!(matches!(
            cfg.blocks[0].instructions[2],
            IrInst::LoadConst {
                dst,
                val: IrConstant::Int(ref n)
            } if dst == v2 && n.is_zero()
        ));
        assert!(matches!(
            cfg.blocks[0].instructions[3],
            IrInst::Move { dst, src } if dst == v3 && src == v0
        ));
        assert!(matches!(
            cfg.blocks[0].instructions[4],
            IrInst::LoadConst {
                dst,
                val: IrConstant::Int(ref n)
            } if dst == v4 && n.is_zero()
        ));
    }

    #[test]
    fn lshl_and_lshr_by_zero_are_not_folded_to_move() {
        let mut cfg = ControlFlowGraph::new(IrLabel(0));
        let mut b0 = BasicBlock::new(IrLabel(0));

        let v0 = IrVar(0);
        let v1 = IrVar(1);
        let v2 = IrVar(2);
        let v3 = IrVar(3);
        let v4 = IrVar(4);

        b0.add_instruction(IrInst::LoadConst {
            dst: v0,
            val: IrConstant::Int(BigInt::from(-1)),
        });
        b0.add_instruction(IrInst::LoadConst {
            dst: v1,
            val: IrConstant::Int(BigInt::zero()),
        });
        b0.add_instruction(IrInst::BinOp {
            dst: v2,
            op: IrBinaryOp::LShl,
            lhs: v0,
            rhs: v1,
        });
        b0.add_instruction(IrInst::BinOp {
            dst: v3,
            op: IrBinaryOp::LShr,
            lhs: v0,
            rhs: v1,
        });
        b0.add_instruction(IrInst::BinOp {
            dst: v4,
            op: IrBinaryOp::Shl,
            lhs: v0,
            rhs: v1,
        });
        b0.add_instruction(IrInst::Return(vec![v2, v3, v4]));
        cfg.blocks.push(b0);

        assert!(strength_reduction_cfg(&mut cfg));
        assert_eq!(
            cfg.blocks[0].instructions[2],
            IrInst::BinOp {
                dst: v2,
                op: IrBinaryOp::LShl,
                lhs: v0,
                rhs: v1,
            }
        );
        assert_eq!(
            cfg.blocks[0].instructions[3],
            IrInst::BinOp {
                dst: v3,
                op: IrBinaryOp::LShr,
                lhs: v0,
                rhs: v1,
            }
        );
        assert_eq!(
            cfg.blocks[0].instructions[4],
            IrInst::Move { dst: v4, src: v0 }
        );
    }

    #[test]
    fn origins_invalidated_on_inner_overwrite_and_self_negation() {
        let mut cfg = ControlFlowGraph::new(IrLabel(0));
        let mut b0 = BasicBlock::new(IrLabel(0));

        let p = IrVar(0);
        let x = IrVar(1);
        let a = IrVar(2);
        let b = IrVar(3);
        let y = IrVar(4);

        // x = p & p -> KnownType(Int), not a constant
        b0.add_instruction(IrInst::BinOp {
            dst: x,
            op: IrBinaryOp::BitAnd,
            lhs: p,
            rhs: p,
        });
        // a = -x; x = 99; b = -a (must NOT rewrite to Move(b, x))
        b0.add_instruction(IrInst::UnOp {
            dst: a,
            op: IrUnaryOp::Neg,
            src: x,
        });
        b0.add_instruction(IrInst::LoadConst {
            dst: x,
            val: IrConstant::Int(BigInt::from(99)),
        });
        b0.add_instruction(IrInst::UnOp {
            dst: b,
            op: IrUnaryOp::Neg,
            src: a,
        });
        // x = p & p; x = -x; y = -x (must NOT rewrite to Move(y, x))
        b0.add_instruction(IrInst::BinOp {
            dst: x,
            op: IrBinaryOp::BitAnd,
            lhs: p,
            rhs: p,
        });
        b0.add_instruction(IrInst::UnOp {
            dst: x,
            op: IrUnaryOp::Neg,
            src: x,
        });
        b0.add_instruction(IrInst::UnOp {
            dst: y,
            op: IrUnaryOp::Neg,
            src: x,
        });
        b0.add_instruction(IrInst::Return(vec![b, y]));
        cfg.blocks.push(b0);

        assert!(!strength_reduction_cfg(&mut cfg));
        assert_eq!(
            cfg.blocks[0].instructions[3],
            IrInst::UnOp {
                dst: b,
                op: IrUnaryOp::Neg,
                src: a,
            }
        );
        assert_eq!(
            cfg.blocks[0].instructions[6],
            IrInst::UnOp {
                dst: y,
                op: IrUnaryOp::Neg,
                src: x,
            }
        );
    }

    #[test]
    fn o0_and_o1_agree_on_ir_opt_soundness_cases() {
        use crate::compiler::{OptLevel, Options, compile_program};
        use crate::vm::machine::VM;

        let cases: [(&str, &str, &str); 9] = [
            (
                "len metamethod returning false",
                "local t = setmetatable({}, { __len = function() return false end })\n\
                 return not #t",
                "true",
            ),
            (
                "unm metamethod returning false",
                "local t = setmetatable({}, { __unm = function() return false end })\n\
                 return not (-t)",
                "true",
            ),
            (
                "div metamethod returning false",
                "local t = setmetatable({}, { __div = function() return false end })\n\
                 return not (t / 2)",
                "true",
            ),
            (
                "float mod producing NaN",
                "local t = { f = function(y) local x = y % 2.0 return x == x end }\n\
                 return t.f(math.huge)",
                "false",
            ),
            (
                "lshl by zero masks negative int",
                "local t = { f = function(n) local x = n | 0 return tostring(x <<< 0) end }\n\
                 return t.f(-1)",
                "18446744073709551615",
            ),
            (
                "lshr by zero truncates >64-bit int",
                "local t = { f = function(n) local x = n | 0 return x >>> 0 end }\n\
                 return t.f(1 << 64)",
                "0",
            ),
            (
                "double neg after inner reassignment",
                "local t = { f = function(x) x = x | 0 local a = -x x = 99 return -a end }\n\
                 return t.f(7)",
                "7",
            ),
            (
                "self negation then negation",
                "local t = { f = function(x) x = x | 0 x = -x return -x end }\n\
                 return t.f(7)",
                "7",
            ),
            (
                "move from negated into inner then negate",
                "local t = { f = function(x) x = x | 0 local a = -x x = a return -x end }\n\
                 return t.f(7)",
                "7",
            ),
        ];

        for (name, code, expected) in cases {
            let proto_o0 = compile_program(code, "test", Options::RUN.with_opt_level(OptLevel::O0))
                .unwrap_or_else(|e| panic!("{name}: O0 compile failed: {e}"));
            let proto_o1 = compile_program(code, "test", Options::RUN.with_opt_level(OptLevel::O1))
                .unwrap_or_else(|e| panic!("{name}: O1 compile failed: {e}"));
            let r0 = VM::new()
                .execute(proto_o0)
                .unwrap_or_else(|e| panic!("{name}: O0 exec failed: {e}"));
            let r1 = VM::new()
                .execute(proto_o1)
                .unwrap_or_else(|e| panic!("{name}: O1 exec failed: {e}"));
            assert_eq!(r0.to_string(), expected, "{name}: O0 mismatch");
            assert_eq!(r1.to_string(), expected, "{name}: O1 mismatch");
        }
    }
}
