//! IR variables, constants and operators.

use num_bigint::BigInt;

use crate::bytecode::proto::same_float;

// Virtual variable ID in IR (unbounded, not limited to 255)
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct IrVar(pub u32);

// Label for control flow targets
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct IrLabel(pub usize);

impl IrLabel {
    pub const fn new(id: usize) -> Self {
        Self(id)
    }
}

#[derive(Clone, Debug)]
pub enum IrConstant {
    Nil,
    Bool(bool),
    Int(BigInt),
    Float(f64),
    String(String),
}

impl PartialEq for IrConstant {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (IrConstant::Nil, IrConstant::Nil) => true,
            (IrConstant::Bool(a), IrConstant::Bool(b)) => a == b,
            (IrConstant::Int(a), IrConstant::Int(b)) => a == b,
            (IrConstant::Float(a), IrConstant::Float(b)) => same_float(*a, *b),
            (IrConstant::String(a), IrConstant::String(b)) => a == b,
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IrBinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    IDiv,
    Mod,
    Pow,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    LShl,
    LShr,
    Concat,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Coalesce,
}

impl IrBinaryOp {
    /// True for the operators that produce a boolean and lower to a
    /// conditional jump rather than a value-producing instruction.
    pub fn is_comparison(self) -> bool {
        matches!(
            self,
            IrBinaryOp::Eq
                | IrBinaryOp::Ne
                | IrBinaryOp::Lt
                | IrBinaryOp::Le
                | IrBinaryOp::Gt
                | IrBinaryOp::Ge
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IrUnaryOp {
    Neg,
    Not,
    Len,
    BitNot,
}
