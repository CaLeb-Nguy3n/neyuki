//! Enums as types, and the rule that keeps a value of a nominal type (a
//! struct or an enum) from being a plain number, string or the like.
//!
//! `enum Shape { ... }` names the type `Shape`, as `struct Shape { ... }`
//! does. Its variants are tables, so a table the checker knows nothing more
//! about may be one; anything that is certainly not a table may not.

use std::rc::Rc;

use crate::ast::expr::Expr;
use crate::ast::matching::{EnumDecl, EnumVariant};
use crate::ast::stmt::Stmt;
use crate::ast::ty::TypeExpr;
use crate::diagnostics::diagnostic::Diagnostic;
use crate::diagnostics::error_code::ErrorCode;
use crate::sema::analyzer::SemanticAnalyzer;
use crate::sema::modules::Qualified;
use crate::sema::scope::TypeAlias;
use crate::sema::types::NeyukiType;

/// The name of the built-in enum that `?` unwraps.
pub(super) const RESULT: &str = "Result";

/// What the global `Result` would be declared as: `enum Result { Ok(value),
/// Err(error) }`.
pub(super) fn result_enum() -> Rc<EnumDecl> {
    let variant = |name: &str, field: &str| EnumVariant {
        name: name.to_string(),
        fields: vec![field.to_string()],
    };
    Rc::new(EnumDecl {
        name: RESULT.to_string(),
        exported: false,
        variants: vec![variant("Ok", "value"), variant("Err", "error")],
    })
}

impl<'a> SemanticAnalyzer<'a> {
    /// Whether `name` is the built-in `Result`, which any variable or type of
    /// that name hides.
    fn is_builtin_result(&self, name: &str) -> bool {
        name == RESULT
            && self.scope_mgr.lookup(name).is_none()
            && self.scope_mgr.lookup_type(name).is_none()
    }

    /// The enum declaration `name` refers to here (local, built-in or
    /// `mod.Enum`).
    pub(super) fn enum_named(&self, name: &str) -> Option<Rc<EnumDecl>> {
        if self.is_builtin_result(name) {
            return Some(self.result_enum.clone());
        }
        if let Some(decl) = self
            .scope_mgr
            .lookup(name)
            .and_then(|s| s.enum_decl.clone())
        {
            return Some(decl);
        }
        name.contains('.')
            .then(|| self.resolve_module_enum(name).map(|(_, decl)| decl))
            .flatten()
    }

    /// Whether a function declared to return `ty` may return a `Result`.
    fn may_be_result(&self, ty: &NeyukiType) -> bool {
        match ty {
            NeyukiType::Nil
            | NeyukiType::Never
            | NeyukiType::Boolean
            | NeyukiType::Int
            | NeyukiType::Float
            | NeyukiType::Number
            | NeyukiType::String
            | NeyukiType::Function { .. }
            | NeyukiType::Buffer
            | NeyukiType::Thread
            | NeyukiType::Array(_) => false,
            NeyukiType::Optional(inner) => self.may_be_result(inner),
            NeyukiType::Union(variants) => variants.iter().any(|v| self.may_be_result(v)),
            NeyukiType::Custom(name) => name == RESULT || !self.is_nominal(name),
            _ => true,
        }
    }

    /// Checks `inner?`: what it unwraps may be a `Result`, and so may what
    /// the function around it returns.
    pub(super) fn check_try(&mut self, expr: &Expr, inner: &Expr) {
        let got = self.infer_expr_type(inner);
        if !self.may_be_result(&got) {
            let span = self.find_expr_span(inner);
            let found = got.display_name();
            let diag = Diagnostic::error(format!("'?' expects a 'Result', but this is '{found}'"))
                .with_code(ErrorCode::E0003)
                .with_label(span, format!("expected 'Result', found '{found}'"));
            self.diagnostics.push(diag);
        }
        if let Some(want) = self.try_return_type.clone()
            && !self.may_be_result(&want)
        {
            let span = self.find_expr_span(expr);
            let want = want.display_name();
            let diag = Diagnostic::error(format!(
                "'?' may return a 'Result', but the function is declared to return '{want}'"
            ))
            .with_code(ErrorCode::E0003)
            .with_label(span, "returns the 'Result.Err' from the function")
            .with_help("declare the function to return 'Result'");
            self.diagnostics.push(diag);
        }
    }

    /// Declares the enum types of one block before any statement of it is
    /// checked, so an annotation may name an enum declared further down.
    pub(super) fn declare_enums(&mut self, statements: &[Stmt]) {
        let Some(matches) = self.matches else {
            return;
        };
        for stmt in statements {
            let Stmt::Local { name, .. } = stmt else {
                continue;
            };
            let Some(decl) = matches.get_enum(stmt.node_id()) else {
                continue;
            };
            self.enter_stmt(stmt);
            // The name of a built-in type always means that type in an
            // annotation, so an enum of that name has no type.
            if !matches!(
                NeyukiType::from_ast_type(&TypeExpr::Named(name.clone())),
                NeyukiType::Custom(_)
            ) {
                continue;
            }
            let span = self.find_ident_span(name);
            let alias = TypeAlias {
                ty: TypeExpr::Named(name.clone()),
                span,
                structure: None,
                enumeration: Some(decl.clone()),
            };
            if let Err(orig_span) = self.scope_mgr.define_type(name, alias) {
                let diag =
                    Diagnostic::error(format!("duplicate type '{}' in the same scope", name))
                        .with_code(ErrorCode::E0005)
                        .with_label(span, "redefined here")
                        .with_secondary_label(orig_span, "previous definition was here");
                self.diagnostics.push(diag);
            }
        }
    }

    /// The enum that the variable `name` is the declaration of, when it has a
    /// type.
    fn enum_with_type(&self, name: &str) -> Option<Rc<EnumDecl>> {
        if self.is_builtin_result(name) {
            return Some(self.result_enum.clone());
        }
        let decl = self.scope_mgr.lookup(name)?.enum_decl.clone()?;
        self.scope_mgr.lookup_type(name)?.enumeration.as_ref()?;
        Some(decl)
    }

    /// The type of `Enum.Variant` (a variant without fields), of
    /// `Enum.Variant(...)`, or their module-qualified `mod.Enum.Variant`
    /// forms, when `expr` is one. `call` says which is asked for: a variant
    /// with fields is a constructor, so naming it alone is not a value of the
    /// enum.
    pub(super) fn enum_value_type(&self, expr: &Expr, call: bool) -> Option<NeyukiType> {
        let Expr::Member { object, field, .. } = expr else {
            return None;
        };
        let (canonical, decl) = match object.as_ref() {
            Expr::Variable { name, .. } => (name.clone(), self.enum_with_type(name)?),
            Expr::Member {
                object: mod_obj,
                field: enum_name,
                ..
            } => {
                let Expr::Variable { name: mod_name, .. } = mod_obj.as_ref() else {
                    return None;
                };
                self.resolve_module_enum(&format!("{mod_name}.{enum_name}"))?
            }
            _ => return None,
        };
        let variant = decl.variant(field)?;
        (variant.fields.is_empty() != call).then_some(NeyukiType::Custom(canonical))
    }

    /// Whether `ty` is or contains a nominal type (a struct or an enum).
    fn contains_nominal(&self, ty: &NeyukiType) -> bool {
        match ty {
            NeyukiType::Custom(name) => self.is_nominal(name),
            NeyukiType::Optional(inner) => self.contains_nominal(inner),
            NeyukiType::Union(variants) => variants.iter().any(|v| self.contains_nominal(v)),
            _ => false,
        }
    }

    /// Whether `name` is the name of a struct or an enum, which only values
    /// of that very type fit.
    fn is_nominal(&self, name: &str) -> bool {
        if name.contains('.') {
            return matches!(
                self.resolve_qualified(name),
                Some(Qualified::Nominal(canonical)) if canonical == name
            );
        }
        self.is_builtin_result(name)
            || self
                .scope_mgr
                .lookup_type(name)
                .is_some_and(|alias| alias.structure.is_some() || alias.enumeration.is_some())
    }

    /// Whether a value of type `got` is certainly not a `want`, because
    /// `want` is (or contains, as an optional or a union) a struct or an
    /// enum and `got` is something that is never a table. The plain
    /// assignability check cannot say so: it takes a named type to be
    /// unknown, which may stand for anything.
    pub(super) fn nominal_conflict(&self, got: &NeyukiType, want: &NeyukiType) -> bool {
        match want {
            NeyukiType::Optional(inner) => match got {
                NeyukiType::Nil => false,
                NeyukiType::Optional(got_inner) => self.nominal_conflict(got_inner, inner),
                _ => self.nominal_conflict(got, inner),
            },
            NeyukiType::Union(variants) => {
                variants.iter().any(|v| self.nominal_conflict(got, v))
                    && !variants
                        .iter()
                        .any(|v| got.is_assignable_to(v) && !self.nominal_conflict(got, v))
            }
            NeyukiType::Custom(name) if self.is_nominal(name) => match got {
                NeyukiType::Nil
                | NeyukiType::Boolean
                | NeyukiType::Int
                | NeyukiType::Float
                | NeyukiType::Number
                | NeyukiType::String
                | NeyukiType::Function { .. }
                | NeyukiType::Buffer
                | NeyukiType::Thread
                | NeyukiType::Array(_) => true,
                // Another struct or enum.
                NeyukiType::Custom(other) => other != name && self.is_nominal(other),
                NeyukiType::Optional(got_inner) => self.nominal_conflict(got_inner, want),
                NeyukiType::Union(variants) => {
                    variants.iter().any(|v| self.nominal_conflict(v, want))
                }
                _ => false,
            },
            NeyukiType::Nil
            | NeyukiType::Boolean
            | NeyukiType::Int
            | NeyukiType::Float
            | NeyukiType::Number
            | NeyukiType::String
            | NeyukiType::Function { .. }
            | NeyukiType::Buffer
            | NeyukiType::Thread
            | NeyukiType::Array(_) => self.contains_nominal(got),
            _ => false,
        }
    }

    /// `got.is_assignable_to(want)`, also refusing what `nominal_conflict`
    /// finds.
    pub(super) fn assignable(&self, got: &NeyukiType, want: &NeyukiType) -> bool {
        got.is_assignable_to(want) && !self.nominal_conflict(got, want)
    }
}

#[cfg(test)]
mod tests {
    use crate::diagnostics::severity::Severity;

    const SHAPE: &str = "enum Shape { Circle(r), Rect(w, h), Empty }\nenum Other { One, Two }\nlocal function area(s: Shape): number\n    return 0\nend\n";

    /// The messages of the errors `body` produces after the enums.
    fn errors(body: &str) -> Vec<String> {
        errors_of(&format!("{SHAPE}{body}"))
    }

    fn errors_of(source: &str) -> Vec<String> {
        crate::lint::lint_source(source)
            .into_iter()
            .filter(|d| d.severity == Severity::Error)
            .map(|d| d.message)
            .collect()
    }

    #[test]
    fn result_is_a_built_in_enum() {
        assert_eq!(
            errors_of("--!strict\nlocal r: Result = Result.Ok(1)\nreturn r"),
            Vec::<String>::new()
        );
        assert_eq!(errors_of("local r: Result = 5\nreturn r").len(), 1);
        let errs = errors_of(
            "local function f(r: Result)\nmatch r {\ncase Result.Ok(v): print(v)\n}\nend\nreturn f",
        );
        assert_eq!(
            errs,
            ["non-exhaustive match: 'Result.Err(error)' not covered"]
        );
        // Without the name it may be an enum of another module.
        let bare = "local function f(r)\nmatch r {\ncase Ok(v): print(v)\n}\nend\nreturn f";
        assert_eq!(errors_of(bare), Vec::<String>::new());
        // A declaration of that name hides it.
        for hidden in [
            "type Result = number\nlocal r: Result = 5\nreturn r",
            "local Result = {}\nlocal r: Result = 5\nreturn r, Result",
            "enum Result { Done }\nlocal function f(r: Result)\nmatch r {\ncase Result.Done: print(1)\n}\nend\nreturn f",
        ] {
            assert_eq!(errors_of(hidden), Vec::<String>::new(), "{hidden}");
        }
    }

    #[test]
    fn a_question_mark_needs_a_function_that_may_return_a_result() {
        let returning = |ty: &str, value: &str| {
            errors_of(&format!(
                "local function f(r: Result): {ty}\n    return {value}\nend\nreturn f"
            ))
        };
        for ty in ["number", "string?", "boolean | nil", "{number}"] {
            for value in ["r?", "if r? then nil else nil", "`{r?}`"] {
                let errs = returning(ty, value);
                assert!(
                    errs.iter()
                        .any(|e| e.starts_with("'?' may return a 'Result'")),
                    "{ty}, {value}: {errs:?}"
                );
            }
        }
        for ty in ["any", "Result", "Result?", "number | Result", "table"] {
            assert_eq!(returning(ty, "r?"), Vec::<String>::new(), "{ty}");
        }
        // The function `?` returns from is the inner one here.
        let inner = "local function f(r: Result): number\n    local g = function() return r? end\n    print(g)\n    return 1\nend\nreturn f";
        assert_eq!(errors_of(inner), Vec::<String>::new());
        let own = "local function f(r: Result): number\n    print((function() return r? end)())\n    return 1\nend\nreturn f";
        assert_eq!(errors_of(own), Vec::<String>::new());
    }

    #[test]
    fn a_question_mark_needs_a_result() {
        let source = "local function f()\n    local n = 1\n    return n?\nend\nreturn f";
        assert_eq!(
            errors_of(source),
            ["'?' expects a 'Result', but this is 'int'"]
        );
    }

    #[test]
    fn the_result_of_a_function_with_a_question_mark_is_not_inferred() {
        let source = "local function f(r)\n    print(r?)\n    return 1\nend\nlocal s: string = f(Result.Err(2))\nreturn s";
        assert_eq!(errors_of(source), Vec::<String>::new());
    }

    #[test]
    fn an_enum_is_a_type_in_every_position() {
        let body = "\
local a: Shape = Shape.Circle(1)
local b: Shape = Shape.Rect(1, 2)
local c: Shape = Shape.Empty
local d: Shape? = nil
local e: Shape | string = \"x\"
local f: { Shape } = { a, b }
local function make(flag: boolean): Shape
    if flag then
        return Shape.Empty
    end
    return Shape.Circle(2)
end
local g: Shape = make(true)
local function any_of(h: any): Shape
    return h
end
return area(a), area(c), d, e, f, g, any_of, area(Shape.Empty)
";
        assert_eq!(errors(body), Vec::<String>::new());
        let strict = format!("--!strict\n{SHAPE}{body}");
        assert_eq!(errors_of(&strict), Vec::<String>::new());
    }

    #[test]
    fn a_value_that_is_not_an_enum_is_refused() {
        let errs = errors("local s: Shape = 5\nreturn s");
        assert_eq!(
            errs,
            vec!["type mismatch: variable 's' declared as 'Shape' but initialized with 'int'"]
        );
        let errs = errors("local s: Shape = \"circle\"\nreturn s");
        assert_eq!(errs.len(), 1, "{errs:?}");
        let errs = errors("local s: Shape = nil\nreturn s");
        assert_eq!(errs.len(), 1, "{errs:?}");
        let errs = errors("local s: Shape = Shape.Empty\ns = 1\nreturn s");
        assert_eq!(
            errs,
            vec!["type mismatch in assignment to 's': expected 'Shape', found 'int'"]
        );
        let errs = errors("local function f(): Shape\n    return true\nend\nreturn f");
        assert_eq!(
            errs,
            vec!["type mismatch: function declared with return type 'Shape' returns 'boolean'"]
        );
    }

    #[test]
    fn arguments_are_checked_against_enum_parameters() {
        let errs = errors("return area(5)");
        assert_eq!(
            errs,
            vec!["type mismatch: argument is 'int', but the parameter is 'Shape'"]
        );
        assert_eq!(errors("return area(Other.One)").len(), 1);
        assert_eq!(errors("return area(Shape.Empty)"), Vec::<String>::new());
        // An optional parameter takes nil.
        let body = "local function maybe(s: Shape?)\n    return s\nend\nreturn maybe(nil), maybe(Shape.Empty)";
        assert_eq!(errors(body), Vec::<String>::new());
    }

    #[test]
    fn two_enums_are_different_types() {
        let errs = errors("local s: Shape = Other.One\nreturn s");
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(errs[0].contains("declared as 'Shape'"), "{errs:?}");
        let errs = errors("local o: Other = Shape.Empty\nreturn o");
        assert_eq!(errs.len(), 1, "{errs:?}");
    }

    #[test]
    fn a_table_is_not_judged() {
        // The checker cannot tell what such a table holds.
        let body = "local t = {}\nlocal s: Shape = t\nlocal u: Shape = { __variant = \"Empty\" }\nreturn s, u";
        assert_eq!(errors(body), Vec::<String>::new());
    }

    #[test]
    fn strict_mode_knows_enum_names() {
        let src = "--!strict\nenum Shape { Empty }\nlocal function f(s: Shape): Shape\n    return s\nend\nreturn f(Shape.Empty)";
        assert_eq!(errors_of(src), Vec::<String>::new());
        let src = "--!strict\nenum Shape { Empty }\nlocal s: Shap = nil\nreturn s";
        assert_eq!(errors_of(src), vec!["unknown type 'Shap'"]);
        // Declared further down.
        let src =
            "--!strict\nlocal function f(s: Later)\n    return s\nend\nenum Later { A }\nreturn f";
        assert_eq!(errors_of(src), Vec::<String>::new());
    }

    #[test]
    fn enums_that_clash_are_reported() {
        let errs = errors_of("enum E { A }\nenum E { B }\nreturn E");
        assert!(errs.iter().any(|e| e.contains("duplicate")), "{errs:?}");
        let errs = errors_of("enum E { A }\ntype E = number\nreturn E");
        assert!(
            errs.iter().any(|e| e.contains("duplicate type")),
            "{errs:?}"
        );
    }

    #[test]
    fn an_inner_enum_is_its_own_type() {
        let body =
            "do\n    enum Shape { Only }\n    local s: Shape = Shape.Only\n    return s\nend";
        assert_eq!(errors(body), Vec::<String>::new());
    }

    #[test]
    fn structs_refuse_plain_values_too() {
        let src = "struct P {\n    x: number,\n}\nlocal p: P = 5\nreturn p";
        let errs = errors_of(src);
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(errs[0].contains("declared as 'P'"), "{errs:?}");
        let src = "struct P {\n    x: number,\n}\nlocal p: P = P { x = 1 }\nlocal q: P = { x = 1 }\nreturn p, q";
        assert_eq!(errors_of(src), Vec::<String>::new());
    }

    #[test]
    fn export_enum_parses_at_the_top_level_only() {
        let ok = "export enum Color { Red, Green }\nreturn Color.Red";
        assert_eq!(errors_of(ok), Vec::<String>::new());
        let multi = "export enum Color\n    Red,\n    Green,\nend\nreturn Color.Red";
        assert_eq!(errors_of(multi), Vec::<String>::new());
        assert!(crate::compiler::compile_source("do\n  export enum C { A }\nend").is_err());
        // `export` stays a field name; it is reserved as a variable name.
        assert_eq!(
            errors_of("local m = { export = { n = 1 } }\nreturn m.export.n"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn nominal_values_cannot_be_assigned_to_primitives() {
        let src = "\
struct Point { x: number }
enum Flag { On, Off }
local n: number = Point { x = 1 }
local s: string = Flag.On
local u: number | string = Point { x = 1 }
local t: table = Point { x = 1 }
local ok: number | Point = Point { x = 1 }
return n, s, u, t, ok
";
        let errs = errors_of(src);
        assert_eq!(errs.len(), 3, "{errs:?}");
    }
}
