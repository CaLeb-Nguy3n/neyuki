//! Typed High-level Intermediate Representation (THIR): carries resolved
//! lexical bindings, capture lists, and inferred static `NeyukiType`s.

pub mod lower;
pub mod nodes;
pub mod pretty;
pub mod typeck;

pub use lower::lower_hir_to_thir;
pub use nodes::{
    BindingId, BindingKind, ThirExpr, ThirExprKind, ThirId, ThirLValue, ThirModule, ThirNumericFor,
    ThirParam, ThirStmt, ThirStmtKind, ThirTableEntry, VarBinding,
};
pub use pretty::dump_thir;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::hir::lower_ast;
    use crate::compiler::{OptLevel, compile_source};
    use crate::sema::types::NeyukiType;

    #[test]
    fn test_thir_resolves_types_bindings_and_upvalues() {
        let code = "\
local function add(a: int, b: int): int
  return a + b
end
local x = add(1, 2)
local function bump(): int
  return x + 1
end
return bump()";
        let stmts = compile_source(code).expect("syntax error");
        let hir = lower_ast(&stmts, None, OptLevel::O1);
        let thir = lower_hir_to_thir(&hir);

        let x_binding = thir
            .bindings
            .iter()
            .find(|b| b.name == "x")
            .expect("missing binding for x");
        assert_eq!(x_binding.kind, BindingKind::Upvalue);
        assert_eq!(x_binding.ty, NeyukiType::Int);

        let bump_binding = thir
            .bindings
            .iter()
            .find(|b| b.name == "bump")
            .expect("missing binding for bump");
        assert_eq!(
            bump_binding.ty,
            NeyukiType::Function {
                params: vec![],
                return_type: Box::new(NeyukiType::Int),
                is_vararg: false,
            }
        );

        let ThirStmtKind::Return(vals) = &thir.items.last().unwrap().kind else {
            panic!("expected trailing return");
        };
        assert_eq!(vals[0].ty, NeyukiType::Int);
    }

    #[test]
    fn test_thir_marks_module_import_members_and_narrows_coalesce() {
        let code = "\
local s: string? = nil
local out = s ?? \"fallback\"
local root = fs.cwd()
return out, root";
        let stmts = compile_source(code).expect("syntax error");
        let hir = lower_ast(&stmts, None, OptLevel::O1);
        let thir = lower_hir_to_thir(&hir);

        let out_binding = thir
            .bindings
            .iter()
            .find(|b| b.name == "out")
            .expect("missing out binding");
        assert_eq!(out_binding.ty, NeyukiType::String);

        let ThirStmtKind::Local {
            initializer: Some(root_call),
            ..
        } = &thir.items[2].kind
        else {
            panic!("expected root initializer");
        };
        let ThirExprKind::Call { callee, .. } = &root_call.kind else {
            panic!("expected Call");
        };
        assert!(matches!(
            callee.kind,
            ThirExprKind::Member {
                is_module_import: true,
                ..
            }
        ));
    }

    #[test]
    fn test_thir_narrows_if_branch_and_infers_for_loop_element_types() {
        let code = "\
local arr: {int} = {1, 2, 3}
local total = 0
for i, v in arr do
  total += i + v
end
local maybe: string? = \"ok\"
local res = \"\"
if maybe != nil then
  res = maybe
end
return total, res";
        let stmts = compile_source(code).expect("syntax error");
        let hir = lower_ast(&stmts, None, OptLevel::O1);
        let thir = lower_hir_to_thir(&hir);

        let i_binding = thir.bindings.iter().find(|b| b.name == "i").unwrap();
        let v_binding = thir.bindings.iter().find(|b| b.name == "v").unwrap();
        assert_eq!(i_binding.ty, NeyukiType::Int);
        assert_eq!(v_binding.ty, NeyukiType::Int);

        let if_stmt = thir
            .items
            .iter()
            .find(|s| matches!(s.kind, ThirStmtKind::If { .. }))
            .expect("expected if");
        let ThirStmtKind::If { then_branch, .. } = &if_stmt.kind else {
            unreachable!();
        };
        let ThirStmtKind::Assign { value, .. } = &then_branch[0].kind else {
            panic!("expected assign in then_branch");
        };
        assert_eq!(value.ty, NeyukiType::String);
    }

    #[test]
    fn test_thir_widens_reassignments_respects_any_and_mod_float() {
        let code = "\
local z = 1
z = 2.5
local x: any = \"5\"
x = 2.5
local a = 3.5
local r = a % 2
local function f(v)
  return v % 2
end
return z, x, r, f";
        let stmts = compile_source(code).expect("syntax error");
        let hir = lower_ast(&stmts, None, OptLevel::O0);
        let thir = lower_hir_to_thir(&hir);

        let z = thir.bindings.iter().find(|b| b.name == "z").unwrap();
        let x = thir.bindings.iter().find(|b| b.name == "x").unwrap();
        let r = thir.bindings.iter().find(|b| b.name == "r").unwrap();
        let f = thir.bindings.iter().find(|b| b.name == "f").unwrap();
        assert_eq!(z.ty, NeyukiType::Number);
        assert_eq!(x.ty, NeyukiType::Any);
        assert_eq!(r.ty, NeyukiType::Float);
        assert_eq!(
            f.ty,
            NeyukiType::Function {
                params: vec![NeyukiType::Any],
                return_type: Box::new(NeyukiType::Number),
                is_vararg: false,
            }
        );
    }

    fn binding_types(code: &str) -> impl Fn(&str) -> NeyukiType {
        let stmts = compile_source(code).expect("syntax error");
        let thir = lower_hir_to_thir(&lower_ast(&stmts, None, OptLevel::O0));
        move |name| {
            let binding = thir.bindings.iter().find(|b| b.name == name);
            binding.expect("missing binding").ty.clone()
        }
    }

    #[test]
    fn test_thir_types_stay_small_when_a_variable_wraps_itself() {
        // Each of these once doubled the type of the variable.
        for (init, step, want) in [
            (
                "nil",
                "v = { next = v, value = 1 }",
                NeyukiType::Optional(Box::new(NeyukiType::Table)),
            ),
            ("{}", "v = { v }", NeyukiType::Table),
            ("{}", "v = v or { next = v }", NeyukiType::Table),
        ] {
            let code = format!("local v = {init}\n{}", format!("{step}\n").repeat(200));
            assert_eq!(binding_types(&code)("v"), want, "{step}");
        }
        let code = format!(
            "local v = function() return 1 end\n{}",
            "v = function() return v end\n".repeat(200)
        );
        assert!(matches!(
            binding_types(&code)("v"),
            NeyukiType::Function { return_type, .. } if *return_type == NeyukiType::Any
        ));
    }

    #[test]
    fn test_thir_variable_without_initializer_is_any_before_its_assignment() {
        let ty = binding_types(
            "\
local cache
local function get()
  if cache then return cache end
  return nil
end
cache = 5
local v = get()
local a, b = 1
local function second() return b end
b = 2
local w = second()",
        );
        assert_eq!(ty("v"), NeyukiType::Any);
        assert_eq!(ty("w"), NeyukiType::Any);
        assert_eq!(ty("a"), NeyukiType::Int);
    }

    #[test]
    fn test_thir_assignment_keeps_a_declared_type() {
        let ty = binding_types(
            "\
local n: int = 0
n = tonumber(\"3\")
local m = n + 1
local function f(p: string)
  p = g()
  local q = p
end
local o: int? = 5
if o != nil then
  local before = o
  o = nil
  local after = o
end",
        );
        let optional_int = NeyukiType::Optional(Box::new(NeyukiType::Int));
        assert_eq!(ty("n"), NeyukiType::Int);
        assert_eq!(ty("m"), NeyukiType::Int);
        assert_eq!(ty("q"), NeyukiType::String);
        assert_eq!(ty("before"), NeyukiType::Int);
        assert_eq!(ty("after"), optional_int);
        assert_eq!(ty("o"), optional_int);
    }
}
