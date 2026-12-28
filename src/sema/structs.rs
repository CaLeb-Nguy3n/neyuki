//! Checks for `struct` declarations: the fields a value of a struct type
//! has, and what a construction may pass.
//!
//! A struct is a table with a fixed set of fields (see `parse_struct`), so
//! the checker knows exactly which names a value of that type has: the
//! declared fields, the methods written for the struct in the same block, and
//! the names the struct table itself carries. Reading or writing any other
//! field of a value that is statically a struct is an error, as is a field
//! the construction `Name { ... }` does not declare. Values whose type is not
//! known to be a struct are not checked, so this adds nothing for code
//! without annotations.
//!
//! The field rules are written against `StructDecl` alone, not against how
//! the struct is stored, so a record type with a fixed set of fields can
//! share them (`unknown_field`, `check_field_write`).

use std::rc::Rc;

use crate::ast::expr::{Expr, Param, TableEntry};
use crate::ast::literal::Literal;
use crate::ast::matching::{StructDecl, StructField};
use crate::ast::pattern::AssignTarget;
use crate::ast::stmt::Stmt;
use crate::ast::ty::TypeExpr;
use crate::diagnostics::diagnostic::Diagnostic;
use crate::diagnostics::error_code::ErrorCode;
use crate::sema::analyzer::SemanticAnalyzer;
use crate::sema::scope::{StructInfo, TypeAlias};
use crate::sema::symbol::{Symbol, SymbolKind};
use crate::sema::types::NeyukiType;

/// Names every struct table carries besides its fields and methods.
fn is_builtin_member(name: &str) -> bool {
    matches!(name, "new" | "is") || name.starts_with("__")
}

/// The methods the statements of one block write for the table `name`:
/// `function name:m()`, `function name.m()` and `name.m = ...`.
pub(super) fn methods_of(statements: &[Stmt], name: &str) -> Vec<String> {
    let mut methods = Vec::new();
    for stmt in statements {
        match stmt {
            Stmt::Function {
                name: Some(full), ..
            } => {
                if let Some((object, method)) = full.split_once('.')
                    && object == name
                    && !method.contains('.')
                {
                    methods.push(method.to_string());
                }
            }
            Stmt::Assign {
                target: AssignTarget::Member { object, field },
                ..
            } => {
                if matches!(object.as_ref(), Expr::Variable { name: n, .. } if n == name) {
                    methods.push(field.clone());
                }
            }
            _ => {}
        }
    }
    methods
}

/// The fields of `decl` as a message for a diagnostic's help line.
pub(super) fn declared_fields(decl: &StructDecl) -> String {
    if decl.fields.is_empty() {
        return format!("struct '{}' declares no fields", decl.name);
    }
    let names: Vec<&str> = decl.fields.iter().map(|f| f.name.as_str()).collect();
    format!("declared fields: {}", names.join(", "))
}

impl<'a> SemanticAnalyzer<'a> {
    /// Declares the struct types of one block before any statement of it is
    /// checked, so an annotation may name a struct declared further down.
    pub(super) fn declare_structs(&mut self, statements: &[Stmt]) {
        let Some(matches) = self.matches else {
            return;
        };
        for stmt in statements {
            let Stmt::Local { name, .. } = stmt else {
                continue;
            };
            let Some(decl) = matches.get_struct(stmt.node_id()) else {
                continue;
            };
            self.enter_stmt(stmt);
            // The name of a built-in type (`Buffer`) always means that type
            // in an annotation, so a struct of that name has no type.
            if !matches!(
                NeyukiType::from_ast_type(&TypeExpr::Named(name.clone())),
                NeyukiType::Custom(_)
            ) {
                continue;
            }
            let span = self.struct_name_span(decl);
            let alias = TypeAlias {
                ty: TypeExpr::Named(name.clone()),
                span,
                structure: Some(StructInfo {
                    decl: decl.clone(),
                    methods: methods_of(statements, name),
                }),
                enumeration: None,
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

    fn struct_name_span(&self, decl: &StructDecl) -> crate::diagnostics::span::Span {
        if decl.name_span.start.line > 0 {
            self.diagnostic_span(decl.name_span)
        } else {
            self.find_ident_span(&decl.name)
        }
    }

    /// Declares the local a `struct` statement stands for and checks its
    /// default values. The table it is initialized with is generated code,
    /// so only the default values, which the user wrote, are analyzed.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn analyze_struct_decl(
        &mut self,
        decl: &Rc<StructDecl>,
        initializer: Option<&Expr>,
        allow_unused: bool,
        allow_shadow: bool,
        deprecated: Option<String>,
    ) {
        let name = &decl.name;
        let span = self.struct_name_span(decl);
        if !allow_shadow {
            self.check_shadowing(name, span);
        }
        let mut sym = Symbol::new(name.clone(), SymbolKind::Variable, true, None, span);
        sym.allow_unused = allow_unused;
        sym.deprecated = deprecated;
        sym.inferred_type = NeyukiType::Table;
        sym.struct_decl = Some(decl.clone());
        if let Err(orig_span) = self.scope_mgr.define(sym) {
            let diag = Diagnostic::error(format!(
                "duplicate local variable '{}' in the same scope",
                name
            ))
            .with_code(ErrorCode::E0005)
            .with_label(span, "redefined here")
            .with_secondary_label(orig_span, "previous definition was here");
            self.diagnostics.push(diag);
        }

        // One thunk per default, in field order.
        let Some(Expr::Call { args, .. }) = initializer else {
            return;
        };
        let with_default = decl.fields.iter().filter(|f| f.has_default);
        for (field, thunk) in with_default.zip(args) {
            self.analyze_expr(thunk);
            let Expr::Function { body, .. } = thunk else {
                continue;
            };
            let (Some(Stmt::Return { values, .. }), Some(ty)) = (body.first(), &field.ty) else {
                continue;
            };
            let Some(value) = values.first() else {
                continue;
            };
            let want = self.parse_ty(ty);
            let got = self.infer_expr_type(value);
            if got != NeyukiType::Any && !self.assignable(&got, &want) {
                let field_span = self.diagnostic_span(field.span);
                let diag = Diagnostic::error(format!(
                    "type mismatch: the default of field '{}' is '{}', not '{}'",
                    field.name,
                    got.display_name(),
                    want.display_name()
                ))
                .with_code(ErrorCode::E0003)
                .with_label(
                    field_span,
                    format!(
                        "expected '{}', found '{}'",
                        want.display_name(),
                        got.display_name()
                    ),
                );
                self.diagnostics.push(diag);
            }
        }
    }

    /// The struct a value of type `ty` is an instance of, if it is one
    /// (including `Struct?` and exported `mod.Struct`).
    pub(super) fn struct_of_type(&self, ty: &NeyukiType) -> Option<StructInfo> {
        match ty {
            NeyukiType::Optional(inner) => self.struct_of_type(inner),
            NeyukiType::Custom(name) if name.contains('.') => {
                self.resolve_module_struct(name).map(|(_, info)| info)
            }
            NeyukiType::Custom(name) => self.scope_mgr.lookup_type(name)?.structure.clone(),
            _ => None,
        }
    }

    /// The struct that the variable `name` is the declaration of.
    pub(super) fn struct_named(&self, name: &str) -> Option<Rc<StructDecl>> {
        self.scope_mgr.lookup(name)?.struct_decl.clone()
    }

    /// Resolves a struct reference from a constructor or `new` callee:
    /// `Struct` or `mod.Struct`.
    fn struct_target(&self, expr: &Expr) -> Option<(String, Rc<StructDecl>)> {
        match expr {
            Expr::Variable { name, .. } => Some((name.clone(), self.struct_named(name)?)),
            Expr::Member { object, field, .. } => {
                let Expr::Variable { name: mod_name, .. } = object.as_ref() else {
                    return None;
                };
                self.resolve_module_struct(&format!("{mod_name}.{field}"))
                    .map(|(canonical, info)| (canonical, info.decl))
            }
            _ => None,
        }
    }

    /// The type of what `callee(...)` builds, when `callee` is a struct name
    /// or its `new` (local or module-qualified).
    pub(super) fn constructed_struct_type(&self, callee: &Expr) -> Option<NeyukiType> {
        let target = match callee {
            Expr::Member { object, field, .. } if field == "new" => object.as_ref(),
            other => other,
        };
        let (canonical, _) = self.struct_target(target)?;
        Some(NeyukiType::Custom(canonical))
    }

    /// The type of the field `field` of `object`, when `object` is a struct
    /// instance that declares it.
    pub(super) fn struct_field_type(&self, object: &NeyukiType, field: &str) -> Option<NeyukiType> {
        let info = self.struct_of_type(object)?;
        let ty = info.decl.field(field)?.ty.as_deref()?;
        Some(self.parse_ty(ty))
    }

    /// Whether reading `field` of an instance is an error, with the message
    /// to give.
    fn unknown_field(&self, object: &NeyukiType, field: &str) -> Option<(String, Rc<StructDecl>)> {
        let info = self.struct_of_type(object)?;
        let known = info.decl.field(field).is_some()
            || info.methods.iter().any(|m| m == field)
            || is_builtin_member(field);
        (!known).then(|| {
            (
                format!("struct '{}' has no field '{}'", info.decl.name, field),
                info.decl.clone(),
            )
        })
    }

    /// `object.field` read as a value.
    pub(super) fn check_field_read(&mut self, expr: &Expr, object: &Expr, field: &str) {
        let object_ty = self.infer_expr_type(object);
        if let Some((message, decl)) = self.unknown_field(&object_ty, field) {
            let span = self.find_expr_span(expr);
            let diag = Diagnostic::error(message)
                .with_code(ErrorCode::E0003)
                .with_label(span, "no such field")
                .with_help(declared_fields(&decl));
            self.diagnostics.push(diag);
        }
    }

    /// `object.field = value` (or `object.field += 1`, with no `value`).
    pub(super) fn check_field_write(&mut self, object: &Expr, field: &str, value: Option<&Expr>) {
        let object_ty = self.infer_expr_type(object);
        let Some(info) = self.struct_of_type(&object_ty) else {
            return;
        };
        let decl = info.decl.clone();
        let span = self.find_ident_span(field);
        let Some(declared) = decl.field(field) else {
            let diag = Diagnostic::error(format!(
                "cannot set the field '{}': struct '{}' does not declare it",
                field, decl.name
            ))
            .with_code(ErrorCode::E0003)
            .with_label(span, "no such field")
            .with_help(declared_fields(&decl));
            self.diagnostics.push(diag);
            return;
        };
        let (Some(value), Some(ty)) = (value, &declared.ty) else {
            return;
        };
        let want = self.parse_ty(ty);
        let got = self.infer_expr_type(value);
        if got != NeyukiType::Any && !self.assignable(&got, &want) {
            let diag = Diagnostic::error(format!(
                "type mismatch in assignment to field '{}': expected '{}', found '{}'",
                field,
                want.display_name(),
                got.display_name()
            ))
            .with_code(ErrorCode::E0003)
            .with_label(
                span,
                format!(
                    "expected '{}', found '{}'",
                    want.display_name(),
                    got.display_name()
                ),
            );
            self.diagnostics.push(diag);
        }
    }

    /// `Name { ... }`, `Name(t)`, `Name.new(...)`, and their `mod.Name` forms.
    pub(super) fn check_struct_construction(&mut self, callee: &Expr, args: &[Expr]) {
        if let Expr::Member { object, field, .. } = callee
            && field == "new"
            && let Some((_, decl)) = self.struct_target(object)
        {
            self.check_struct_new(&decl, args);
            return;
        }
        if let Some((_, decl)) = self.struct_target(callee)
            && let [Expr::Table { entries, .. }] = args
        {
            self.check_struct_literal(&decl, entries);
        }
    }

    fn check_struct_literal(&mut self, decl: &StructDecl, entries: &[TableEntry]) {
        for entry in entries {
            let key = match (&entry.key, &entry.computed) {
                (Some(key), _) => key.clone(),
                (None, Some(computed)) => match computed.as_ref() {
                    Expr::Literal {
                        value: Literal::String(key),
                        ..
                    } => key.clone(),
                    // Only known when the program runs.
                    _ => continue,
                },
                (None, None) => {
                    let span = self.find_expr_span(&entry.value);
                    let diag = Diagnostic::error(format!(
                        "struct '{}' is built from named fields, not positional values",
                        decl.name
                    ))
                    .with_code(ErrorCode::E0003)
                    .with_label(span, "give this value a field name")
                    .with_help(format!(
                        "write '{} {{ field = value }}', or '{}.new(...)' for positional values",
                        decl.name, decl.name
                    ));
                    self.diagnostics.push(diag);
                    continue;
                }
            };
            let span = self.find_expr_span(&entry.value);
            let Some(field) = decl.field(&key) else {
                let diag =
                    Diagnostic::error(format!("struct '{}' has no field '{}'", decl.name, key))
                        .with_code(ErrorCode::E0003)
                        .with_label(span, format!("'{}' is not a field of '{}'", key, decl.name))
                        .with_help(declared_fields(decl));
                self.diagnostics.push(diag);
                continue;
            };
            self.check_field_value(decl, field, &entry.value);
        }
    }

    fn check_struct_new(&mut self, decl: &StructDecl, args: &[Expr]) {
        let spreads = matches!(
            args.last(),
            Some(Expr::Call { .. } | Expr::MethodCall { .. } | Expr::Vararg { .. })
        );
        if !spreads && args.len() > decl.fields.len() {
            let span = self.find_expr_span(&args[decl.fields.len()]);
            let diag = Diagnostic::error(format!(
                "'{}.new' takes {} argument(s) but {} were supplied",
                decl.name,
                decl.fields.len(),
                args.len()
            ))
            .with_code(ErrorCode::E0004)
            .with_label(span, "this is one too many")
            .with_help(declared_fields(decl));
            self.diagnostics.push(diag);
        }
        let checked = if spreads { args.len() - 1 } else { args.len() };
        for (field, arg) in decl.fields.iter().zip(&args[..checked]) {
            self.check_field_value(decl, field, arg);
        }
    }

    /// A value given for `field` in a construction. A field with a default
    /// also takes `nil`, which stands for the default.
    fn check_field_value(&mut self, decl: &StructDecl, field: &StructField, value: &Expr) {
        let Some(ty) = field.ty.as_deref() else {
            return;
        };
        let mut want = self.parse_ty(ty);
        if field.has_default {
            want = NeyukiType::Optional(Box::new(want));
        }
        let field = field.name.as_str();
        let got = self.infer_expr_type(value);
        if got != NeyukiType::Any && !self.assignable(&got, &want) {
            let span = self.find_expr_span(value);
            let diag = Diagnostic::error(format!(
                "type mismatch: field '{}' of struct '{}' is '{}', not '{}'",
                field,
                decl.name,
                want.display_name(),
                got.display_name()
            ))
            .with_code(ErrorCode::E0003)
            .with_label(
                span,
                format!(
                    "expected '{}', found '{}'",
                    want.display_name(),
                    got.display_name()
                ),
            );
            self.diagnostics.push(diag);
        }
    }

    /// The type of a method's `self`, when `fn_name` is `Struct.method` and
    /// `param` is its first, unannotated parameter named `self`.
    pub(super) fn method_self_type(
        &self,
        fn_name: Option<&str>,
        params: &[Param],
        index: usize,
    ) -> Option<NeyukiType> {
        let param = params.get(index)?;
        if index != 0 || param.name != "self" || param.type_name.is_some() {
            return None;
        }
        let (object, method) = fn_name?.split_once('.')?;
        if method.contains('.') {
            return None;
        }
        self.struct_named(object)?;
        // Only a struct that has a type (see `declare_structs`).
        self.scope_mgr.lookup_type(object)?.structure.as_ref()?;
        Some(NeyukiType::Custom(object.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use crate::diagnostics::severity::Severity;

    const POINT: &str = "struct Point {\n    x: number,\n    y: number = 0,\n    label: string?,\n}\nfunction Point:len(): number\n    return self.x + self.y\nend\n";

    /// The messages of the errors `body` produces after the struct.
    fn errors(body: &str) -> Vec<String> {
        errors_of(&format!("{POINT}{body}"))
    }

    fn errors_of(source: &str) -> Vec<String> {
        crate::lint::lint_source(source)
            .into_iter()
            .filter(|d| d.severity == Severity::Error)
            .map(|d| d.message)
            .collect()
    }

    #[test]
    fn valid_uses_of_a_struct_are_accepted() {
        let body = "\
local p = Point { x = 1 }
local q: Point = Point.new(1, 2, \"a\")
p.x = 5
p.label = nil
q.label = \"b\"
local n: number = p.x + q.y
local len = p:len() + p.len(p)
local both = Point({ x = 1, y = 2 })
local none = Point { x = 1, y = nil }
local function area(pt: Point): number
    pt.y = pt.y + 1
    return pt.x * pt.y + pt:len()
end
return p, q, n, len, both, none, area, p.new, p.is, p.__index
";
        assert_eq!(errors(body), Vec::<String>::new());
    }

    #[test]
    fn unknown_fields_are_rejected_when_the_type_is_known() {
        let errs = errors("local p = Point { x = 1 }\nreturn p.z");
        assert_eq!(errs, vec!["struct 'Point' has no field 'z'"]);
        let errs = errors("local p: Point = Point.new(1)\np.z = 1");
        assert_eq!(
            errs,
            vec!["cannot set the field 'z': struct 'Point' does not declare it"]
        );
        // Through a parameter, and through `self` inside a method.
        let errs = errors("local function f(p: Point)\n    return p.nope\nend\nreturn f");
        assert_eq!(errs, vec!["struct 'Point' has no field 'nope'"]);
        let errs = errors("function Point:bad()\n    return self.nope\nend");
        assert_eq!(errs, vec!["struct 'Point' has no field 'nope'"]);
        let errs = errors("function Point:bad()\n    self.nope = 1\nend");
        assert_eq!(
            errs,
            vec!["cannot set the field 'nope': struct 'Point' does not declare it"]
        );
        // `+=` is a write too.
        let errs = errors("local p = Point.new(1)\np.z += 1");
        assert!(!errs.is_empty(), "{errs:?}");
    }

    #[test]
    fn strict_mode_knows_struct_names_and_reports_their_fields_once() {
        let src = "--!strict\nstruct P { x: number }\nlocal function f(p: P): P\n    print(p.y)\n    return p\nend\nlocal q: P = f(P { x = 1 })\nprint(q)";
        assert_eq!(errors_of(src), vec!["struct 'P' has no field 'y'"]);
    }

    #[test]
    fn values_of_an_unknown_type_are_not_checked() {
        let body = "local function f(p)\n    p.z = 1\n    return p.w\nend\nlocal t = {}\nt.z = 1\nreturn f, t.q";
        assert_eq!(errors(body), Vec::<String>::new());
    }

    #[test]
    fn constructions_are_checked_against_the_declared_fields() {
        let errs = errors("return Point { x = 1, z = 2 }");
        assert_eq!(errs, vec!["struct 'Point' has no field 'z'"]);
        let errs = errors("return Point { 1, 2 }");
        assert_eq!(errs.len(), 2, "{errs:?}");
        assert!(errs[0].contains("named fields"), "{errs:?}");
        // A missing required field is a runtime error, not a compile one.
        assert_eq!(errors("return Point {}"), Vec::<String>::new());
        assert_eq!(errors("return Point.new()"), Vec::<String>::new());
        let errs = errors("return Point.new(1, 2, \"a\", 4)");
        assert_eq!(
            errs,
            vec!["'Point.new' takes 3 argument(s) but 4 were supplied"]
        );
        // A table that is not a literal is checked when the program runs.
        assert_eq!(
            errors("local t = { z = 1 }\nreturn Point(t)"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn field_types_are_enforced_statically() {
        let errs = errors("return Point { x = \"a\" }");
        assert_eq!(
            errs,
            vec!["type mismatch: field 'x' of struct 'Point' is 'number', not 'string'"]
        );
        let errs = errors("return Point.new(1, \"b\")");
        assert_eq!(errs.len(), 1, "{errs:?}");
        let errs = errors("local p = Point.new(1)\np.x = \"s\"");
        assert_eq!(
            errs,
            vec!["type mismatch in assignment to field 'x': expected 'number', found 'string'"]
        );
        let errs = errors("local p = Point.new(1)\nlocal s: string = p.x");
        assert_eq!(errs.len(), 1, "{errs:?}");
        // Reading an optional field gives an optional.
        let errs = errors("local p = Point.new(1)\nlocal s: string = p.label");
        assert_eq!(errs.len(), 1, "{errs:?}");
        // A default has to fit its field.
        let errs = errors("struct Bad {\n    n: number = \"x\",\n}\nreturn Bad");
        assert_eq!(
            errs,
            vec!["type mismatch: the default of field 'n' is 'string', not 'number'"]
        );
    }

    #[test]
    fn two_structs_are_different_types() {
        let body = "struct Other {\n    x: number,\n}\nlocal p: Point = Other { x = 1 }\nreturn p";
        let errs = errors(body);
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(errs[0].contains("declared as 'Point'"), "{errs:?}");
    }

    #[test]
    fn a_struct_can_be_named_before_its_declaration() {
        let source = "local function f(p: Later)\n    return p.nope\nend\nstruct Later {\n    x: number,\n}\nreturn f";
        assert_eq!(
            errors_of(source),
            vec!["struct 'Later' has no field 'nope'"]
        );
    }

    #[test]
    fn shadowing_and_duplicates() {
        // An inner struct of the same name is its own type.
        let body = "do\n    struct Point {\n        only: number,\n    }\n    local q = Point { only = 1 }\n    return q.only\nend";
        assert_eq!(errors(body), Vec::<String>::new());
        let errs = errors("struct Point {\n    z: number,\n}");
        assert!(
            errs.iter().any(|e| e.contains("duplicate")),
            "two structs of one name in a scope: {errs:?}"
        );
        // A variable that shadows the struct is not the struct.
        let body = "local function f(Point)\n    return Point { z = 1 }\nend\nreturn f";
        assert_eq!(errors(body), Vec::<String>::new());
    }

    #[test]
    fn struct_names_that_are_builtin_types_have_no_type() {
        let source = "struct Buffer {\n    n: number,\n}\nlocal b = Buffer { n = 1 }\nreturn b.n";
        assert_eq!(errors_of(source), Vec::<String>::new());
    }

    #[test]
    fn the_struct_runs_through_the_normal_compile_path() {
        let source = format!("{POINT}local p = Point {{ x = 1 }}\nreturn p.x");
        crate::compiler::compile_program(&source, "t", crate::compiler::Options::RUN)
            .expect("a valid struct program compiles");
        let bad = format!("{POINT}local p = Point {{ x = 1 }}\nreturn p.z");
        let err = match crate::compiler::compile_program(&bad, "t", crate::compiler::Options::RUN) {
            Err(err) => err,
            Ok(_) => panic!("an unknown field should not compile"),
        };
        assert!(err.contains("has no field 'z'"), "{err}");
    }

    #[test]
    fn optional_struct_and_optional_chaining_are_checked() {
        let errs = errors(
            "local p: Point? = nil\n\
             local a = p?.bogus\n\
             local b = p.bogus\n\
             local s: string = p?.x\n\
             return a, b, s",
        );
        assert_eq!(errs.len(), 3, "{errs:?}");
        assert!(errs[0].contains("has no field 'bogus'"), "{errs:?}");
        assert!(errs[1].contains("has no field 'bogus'"), "{errs:?}");
        assert!(errs[2].contains("declared as 'string'"), "{errs:?}");
    }

    #[test]
    fn optional_chaining_on_optional_fields_flattens_optional() {
        let ok = "\
local t: { b: number? }? = { b = 3 }
local n: number = t?.b ?? 0
local p: Point? = nil
local label: string = p?.label ?? \"none\"
local cfg: { name: string? }? = nil
local fallback: string = (cfg?.name) or \"none\"
return n, label, fallback
";
        assert_eq!(errors(ok), Vec::<String>::new());
    }
}
