//! Mid-level Intermediate Representation (MIR): CFG-based place/operand IR
//! connecting THIR to both the bytecode IR pipeline and the LLVM IR backend.

pub mod cfg;
pub mod lower;
pub mod opt;
pub mod pretty;
pub mod to_ir;
pub mod typeck;

pub use cfg::{
    BasicBlockData, BasicBlockId, LocalDecl, LocalId, LocalKind, MirBody, MirConst, MirProgram,
    MirSpreadSource, MirUpvalue, Operand, Place, Projection, Rvalue, Statement, StatementKind,
    TerminatorKind,
};
pub use lower::lower_thir_to_mir;
pub use opt::optimize_mir;
pub use pretty::dump_mir;
pub use to_ir::mir_to_ir;
pub use typeck::infer_mir_types;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::hir::lower_ast;
    use crate::compiler::thir::lower_hir_to_thir;
    use crate::compiler::{OptLevel, compile_source, try_compile_to_proto};
    use crate::vm::machine::VM;

    #[test]
    fn test_mir_executes_numeric_for_closures_and_spread() {
        let code = "\
local fns = {}
for i = 1, 4 do
  fns[i] = function() return i * 10 end
end
local function pair(a, b) return a, b end
local x, y = pair(fns[2](), fns[4]())
return x + y";
        let stmts = compile_source(code).expect("syntax error");
        let proto = try_compile_to_proto(&stmts).expect("compile failed");
        let res = VM::new().execute(proto).expect("exec failed");
        assert_eq!(res.to_string(), "60");
    }

    /// How many functions `source` compiles to besides the main one.
    fn functions(source: &str, opt_level: OptLevel) -> usize {
        let stmts = compile_source(source).expect("syntax error");
        let hir = lower_ast(&stmts, None, opt_level);
        lower_thir_to_mir(&lower_hir_to_thir(&hir), false)
            .main
            .functions
            .len()
    }

    #[test]
    fn value_expressions_are_branches_in_every_position() {
        for value in [
            "if a then 1 else 2",
            "match a { case 1: 2, case x if x > 3: x, default: 4 }",
            "match a { case 1: 2 }",
            "a?.b.c",
            "a?.b?.[a]?:m(1)",
            "if a then ... else (if b then 1 else a?.b)",
        ] {
            for code in [
                format!("local v = {value}"),
                format!("local v: any = {value}"),
                format!("const v = {value}"),
                format!("local v, w = {value}"),
                format!("a = {value}"),
                format!("a += {value}"),
                format!("a.b = {value}"),
                format!("print({value})"),
                format!("a:m(1, {value})"),
                format!("a = {{ {value} }}"),
                format!("a = 1 + ({value})"),
                format!("for v in {value} do end"),
                format!("while {value} do end"),
                format!("return {value}"),
            ] {
                let source = format!("local a, b = ...\n{code}");
                for level in [OptLevel::O0, OptLevel::O1] {
                    assert_eq!(functions(&source, level), 0, "{level:?}: {code}");
                }
            }
        }
    }

    #[test]
    fn a_called_function_that_does_more_than_pick_a_value_stays_a_call() {
        for body in [
            "while a do return 1 end return 2",
            "a = 1 return 2",
            "if a then return 1 end",
            "return 1, 2",
            "return a()",
            "error('m', 2)",
        ] {
            let source = format!("local a = 1\nlocal v = (function() {body} end)()");
            assert_eq!(functions(&source, OptLevel::O0), 1, "{body}");
        }
    }

    #[test]
    fn test_mir_o1_prunes_unreachable_switch_blocks() {
        let code = "\
local x = true
if x then
  return 7
else
  return 99
end";
        let stmts = compile_source(code).expect("syntax error");
        let hir = lower_ast(&stmts, None, OptLevel::O0);
        let thir = lower_hir_to_thir(&hir);
        let mut mir_o0 = lower_thir_to_mir(&thir, false);
        let blocks_before = mir_o0.main.blocks.len();
        optimize_mir(&mut mir_o0, OptLevel::O1);
        assert!(mir_o0.main.blocks.len() < blocks_before);
    }
}
