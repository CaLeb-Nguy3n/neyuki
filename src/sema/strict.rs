//! Strict mode: typed records are closed and type names must be declared.
//!
//! In a strict file (`--!strict`, or `[check] strict = true` in the project's
//! `neyuki.toml`) a value whose static type was *declared* as a record, as in
//! `local p: { name: string }` or `p: P` for a `type P = { name: string }`,
//! has exactly the fields its type lists. Reading or writing another one is
//! an error (`E0006`), with a suggestion when a field is close. Tables the
//! checker only inferred from a literal, `table`, `any` and map types stay
//! loose. A type name that is no built-in, no `type` declaration in scope and
//! qualified name is an error too (`E0007`). A qualified name (`ui.Event`) is
//! checked in every file, strict or not, against what the required file
//! exports (see `sema::modules`).
//!
//! The field set of a closed type comes from `closed_fields`, the single
//! place that decides what counts as one; a nominal type with a fixed field
//! list (a `struct`) only needs to be recognised there.

use crate::ast::expr::Expr;
use crate::ast::ty::TypeExpr;
use crate::diagnostics::diagnostic::Diagnostic;
use crate::diagnostics::error_code::ErrorCode;
use crate::diagnostics::span::Span;
use crate::lsp::api::MemberSource;
use crate::sema::analyzer::SemanticAnalyzer;
use crate::sema::enums::RESULT;
use crate::sema::modules::Qualified;
use crate::sema::symbol::SymbolKind;
use crate::sema::types::NeyukiType;

/// The field list of a closed type, or `None` for a type that may have any
/// fields (tables, maps, `any`, unknown names, multi-value tuples).
fn closed_fields(ty: &NeyukiType) -> Option<&[(String, NeyukiType)]> {
    match ty {
        // `_0`, `_1`, ... is how a multiple-value result is modelled, not a
        // record anyone wrote.
        NeyukiType::Record(fields) if fields.first().is_none_or(|(k, _)| k != "_0") => Some(fields),
        _ => None,
    }
}

/// `T?` is accessed as `T` once it is known to be there.
pub(super) fn strip_optional(ty: NeyukiType) -> NeyukiType {
    match ty {
        NeyukiType::Optional(inner) => strip_optional(*inner),
        other => other,
    }
}

impl<'a> SemanticAnalyzer<'a> {
    /// The declared type of `expr`, with a name for messages, when it is
    /// known from annotations alone: a variable or parameter that has one,
    /// or a field or element of such a value. Inferred types (of table
    /// literals, call results) are not declared and give `None`.
    pub(super) fn declared_type_of(&self, expr: &Expr) -> Option<(NeyukiType, String)> {
        match expr {
            Expr::Paren { expr, .. } => self.declared_type_of(expr),
            Expr::Variable { name, .. } => {
                let sym = self.scope_mgr.lookup(name)?;
                if !matches!(sym.kind, SymbolKind::Variable | SymbolKind::Parameter) {
                    return None;
                }
                let ty = sym.declared_type.clone()?;
                let label = sym
                    .declared_as
                    .as_deref()
                    .map(|t| t.trim().trim_end_matches('?').to_string())
                    .unwrap_or_else(|| name.clone());
                Some((ty, label))
            }
            Expr::Member { object, field, .. } => {
                let (ty, label) = self.declared_type_of(object)?;
                let ty = strip_optional(ty);
                let (_, field_ty) = closed_fields(&ty)?.iter().find(|(k, _)| k == field)?;
                Some((field_ty.clone(), format!("{}.{}", label, field)))
            }
            Expr::Index { object, .. } => {
                let (ty, label) = self.declared_type_of(object)?;
                match strip_optional(ty) {
                    NeyukiType::Array(elem) => Some((*elem, format!("{}[]", label))),
                    NeyukiType::TableMap { val, .. } => Some((*val, format!("{}[]", label))),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// In strict mode, reports `object.field` when `object` is declared as a
    /// closed type that has no such field. `span` is where it is written.
    pub(super) fn check_field_access(&mut self, object: &Expr, field: &str, span: Span) {
        if !self.strict {
            return;
        }
        let Some((ty, label)) = self.declared_type_of(object) else {
            return;
        };
        let ty = strip_optional(ty);
        let Some(fields) = closed_fields(&ty) else {
            return;
        };
        if fields.iter().any(|(k, _)| k == field) {
            return;
        }
        let names: Vec<&str> = fields.iter().map(|(k, _)| k.as_str()).collect();
        let suggestion = closest(field, &names);
        let mut message = format!("unknown field '{}' on {}", field, label);
        if let Some(near) = suggestion {
            message.push_str(&format!("; did you mean '{}'?", near));
        }
        let mut diag = Diagnostic::error(message)
            .with_code(ErrorCode::E0006)
            .with_label(span, format!("'{}' has no field '{}'", label, field));
        if names.len() <= 12 {
            diag = diag.with_help(format!("the fields of {} are: {}", label, names.join(", ")));
        }
        self.diagnostics.push(diag);
    }

    /// Reports every name in the annotation `text` that is not a type. A
    /// qualified name (`mod.T`) is checked against the types the required
    /// file exports. In strict mode a plain name must also be built in or
    /// declared by a `type`, `struct` or `enum` in scope.
    pub(super) fn check_type_names(&mut self, text: &str) {
        if !self.strict && !text.contains('.') {
            return;
        }
        let mut unknown = Vec::new();
        self.collect_unknown_types(&TypeExpr::parse(text), &mut unknown);
        for (name, help) in unknown {
            let span = self.find_ident_span(&name);
            let diag = Diagnostic::error(format!("unknown type '{}'", name))
                .with_code(ErrorCode::E0007)
                .with_label(span, "no such type")
                .with_help(help);
            self.diagnostics.push(diag);
        }
    }

    /// The names in `ty` that are not types, each with a help line.
    fn collect_unknown_types(&self, ty: &TypeExpr, out: &mut Vec<(String, String)>) {
        match ty {
            TypeExpr::Named(name) => {
                if out.iter().any(|(known, _)| known == name) {
                    return;
                }
                if name.contains('.') {
                    if let Some(Qualified::Unknown(help)) = self.resolve_qualified(name) {
                        out.push((name.clone(), help));
                    }
                } else if self.strict && !self.is_known_type_name(name) {
                    out.push((
                        name.clone(),
                        format!("declare it with 'type {} = ...', or fix the spelling", name),
                    ));
                }
            }
            TypeExpr::Optional(inner) | TypeExpr::Array(inner) => {
                self.collect_unknown_types(inner, out)
            }
            TypeExpr::Tuple(items) | TypeExpr::Union(items) => {
                for item in items {
                    self.collect_unknown_types(item, out);
                }
            }
            TypeExpr::Record(fields) => {
                for (_, field) in fields {
                    self.collect_unknown_types(field, out);
                }
            }
            TypeExpr::Table { key, val } => {
                self.collect_unknown_types(key, out);
                self.collect_unknown_types(val, out);
            }
            TypeExpr::Function { params, ret } => {
                for param in params {
                    self.collect_unknown_types(param, out);
                }
                self.collect_unknown_types(ret, out);
            }
            TypeExpr::Nil | TypeExpr::Never | TypeExpr::Any => {}
        }
    }

    fn is_known_type_name(&self, name: &str) -> bool {
        // Not a plain name: a qualified `ui.Event`, a generic `Box<T>` or a
        // string-literal type. None of them can be checked here.
        let plain = name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            && !name.starts_with(|c: char| c.is_ascii_digit());
        if !plain {
            return true;
        }
        if name.eq_ignore_ascii_case("function") {
            return true;
        }
        if matches!(
            name,
            "File" | "FileInfo" | "Forward" | "Process" | "Request" | "Response" | "Server"
        ) || crate::lsp::api::api()
            .type_names()
            .iter()
            .any(|t| t == name)
        {
            return true;
        }
        !matches!(
            NeyukiType::from_ast_type(&TypeExpr::Named(name.to_string())),
            NeyukiType::Custom(_)
        ) || name == RESULT
            || self.scope_mgr.lookup_type(name).is_some()
    }
}

/// The candidate closest to `name` by edit distance, when it is close enough
/// to be a plausible typo.
pub(super) fn closest<'n>(name: &str, candidates: &[&'n str]) -> Option<&'n str> {
    let limit = name.chars().count() / 3;
    candidates
        .iter()
        .map(|c| (edit_distance(&name.to_lowercase(), &c.to_lowercase()), *c))
        .filter(|(d, _)| *d <= limit)
        .min_by_key(|(d, _)| *d)
        .map(|(_, c)| c)
}

/// Optimal string alignment distance: insertions, deletions, substitutions
/// and swaps of two neighbouring characters each cost one.
pub(super) fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut rows = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for (i, row) in rows.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in rows[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut best = (rows[i - 1][j] + 1)
                .min(rows[i][j - 1] + 1)
                .min(rows[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(rows[i - 2][j - 2] + 1);
            }
            rows[i][j] = best;
        }
    }
    rows[a.len()][b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::compiler::compile_source;

    fn run(code: &str, strict: bool) -> Vec<Diagnostic> {
        let stmts = compile_source(code).expect("syntax error");
        if strict {
            crate::sema::analyze_strict(&stmts, code)
        } else {
            crate::sema::analyze(&stmts, code)
        }
    }

    fn with_code(diags: &[Diagnostic], code: ErrorCode) -> Vec<&Diagnostic> {
        diags.iter().filter(|d| d.code == Some(code)).collect()
    }

    const P: &str = "type P = { name: string, age: number? }\n";

    #[test]
    fn reading_an_unknown_field_suggests_the_close_one() {
        let code = format!("{P}local p: P = {{ name = \"a\" }}\nprint(p.nmae)");
        let diags = run(&code, true);
        let errs = with_code(&diags, ErrorCode::E0006);
        assert_eq!(errs.len(), 1, "{diags:?}");
        assert_eq!(
            errs[0].message,
            "unknown field 'nmae' on P; did you mean 'name'?"
        );
        assert!(
            run(&code, false)
                .iter()
                .all(|d| d.code != Some(ErrorCode::E0006))
        );
    }

    #[test]
    fn writing_an_unknown_field_is_an_error() {
        let code = format!("{P}local p: P = {{ name = \"a\" }}\np.nmae = \"b\"\np.name = \"c\"");
        let diags = run(&code, true);
        let errs = with_code(&diags, ErrorCode::E0006);
        assert_eq!(errs.len(), 1, "{diags:?}");
        assert!(errs[0].message.contains("'nmae'"));
        assert!(with_code(&run(&code, false), ErrorCode::E0006).is_empty());
    }

    #[test]
    fn a_field_with_no_close_name_gets_no_suggestion() {
        let code = format!("{P}local p: P = {{ name = \"a\" }}\nprint(p.zzzzzz)");
        let diags = run(&code, true);
        let errs = with_code(&diags, ErrorCode::E0006);
        assert_eq!(errs[0].message, "unknown field 'zzzzzz' on P");
    }

    #[test]
    fn known_and_optional_fields_pass() {
        let code = format!(
            "{P}local p: P = {{ name = \"a\" }}\nprint(p.name, p.age)\np.age = 3\np.name = \"b\""
        );
        assert!(with_code(&run(&code, true), ErrorCode::E0006).is_empty());
    }

    #[test]
    fn parameters_and_inline_record_types_are_checked() {
        let code = "local function f(p: { x: number })\n  return p.y\nend\nreturn f";
        let diags = run(code, true);
        let errs = with_code(&diags, ErrorCode::E0006);
        assert_eq!(errs.len(), 1, "{diags:?}");
        assert!(errs[0].message.starts_with("unknown field 'y' on {"));
    }

    #[test]
    fn aliases_of_aliases_and_optionals_are_checked() {
        let code = "type A = { name: string }\ntype B = A\nlocal b: B? = nil\nreturn b.nmae";
        let diags = run(code, true);
        assert_eq!(with_code(&diags, ErrorCode::E0006).len(), 1, "{diags:?}");
    }

    #[test]
    fn nested_records_and_arrays_are_checked() {
        let code = "type Pos = { x: number, y: number }\n\
                    type Body = { pos: Pos, trail: {Pos} }\n\
                    local b: Body = { pos = { x = 1, y = 2 }, trail = {} }\n\
                    print(b.pos.x, b.pos.z)\n\
                    print(b.trail[1].y, b.trail[1].w)\n\
                    b.pos.q = 1\n\
                    print(b.nope)";
        let diags = run(code, true);
        let msgs: Vec<_> = with_code(&diags, ErrorCode::E0006)
            .iter()
            .map(|d| d.message.clone())
            .collect();
        assert_eq!(msgs.len(), 4, "{msgs:?}");
        assert!(msgs[0].starts_with("unknown field 'z' on Body.pos"));
        assert!(msgs[1].starts_with("unknown field 'w' on Body.trail[]"));
    }

    #[test]
    fn untyped_tables_and_loose_types_stay_loose() {
        let code = "local t = { a = 1 }\nprint(t.b)\nt.c = 2\n\
                    local u: table = {}\nprint(u.anything)\nu.more = 1\n\
                    local m: {[string]: number} = {}\nprint(m.whatever)\n\
                    local a: any = {}\nprint(a.nope)\n\
                    local function f(x) return x.nope end\nreturn f";
        let diags = run(code, true);
        assert!(with_code(&diags, ErrorCode::E0006).is_empty(), "{diags:?}");
    }

    #[test]
    fn an_inferred_literal_is_not_a_typed_record() {
        // `p` is declared `table`, whatever literal it starts as.
        let code = "local p: table = { name = \"a\" }\nprint(p.nmae)";
        assert!(with_code(&run(code, true), ErrorCode::E0006).is_empty());
    }

    #[test]
    fn unknown_type_names_are_errors_in_strict_mode() {
        let code = "local w: Window = nil\nlocal function f(a: Pointt, b: number): Resultt\n  return a, b\nend\nreturn w, f";
        let diags = run(code, true);
        let errs = with_code(&diags, ErrorCode::E0007);
        assert_eq!(errs.len(), 3, "{diags:?}");
        assert!(errs[0].message.contains("'Window'"));
        assert!(with_code(&run(code, false), ErrorCode::E0007).is_empty());
    }

    #[test]
    fn declared_builtin_and_qualified_type_names_pass() {
        let code = "type Id = number | string\n\
                    local a: Id = 1\n\
                    local b: {Id}? = nil\n\
                    local c: ui.Event = nil\n\
                    local d: function = print\n\
                    local e: (int, string) -> boolean = nil\n\
                    local f: { k: Later } = nil\n\
                    type Later = int\n\
                    return a, b, c, d, e, f";
        let diags = run(code, true);
        assert!(with_code(&diags, ErrorCode::E0007).is_empty(), "{diags:?}");
    }

    #[test]
    fn unknown_names_inside_a_type_declaration_are_errors() {
        let diags = run("type A = { b: Missing }\nlocal a: A = nil\nreturn a", true);
        assert_eq!(with_code(&diags, ErrorCode::E0007).len(), 1, "{diags:?}");
    }

    #[test]
    fn strict_mode_checks_optional_chaining_and_allows_stdlib_types() {
        let code = "\
type R = { name: string }
local r: R? = nil
local bad = r?.nmae
local ok = r?.name
local l: Logger? = nil
local c: Connection? = nil
local s: SingleInstance? = nil
local u: UdpSocket? = nil
local w: WebSocketServer? = nil
local f: File? = nil
local res: Response? = nil
local rt: Router? = nil
local p: Process? = nil
return bad, ok, l, c, s, u, w, f, res, rt, p
";
        let diags = run(code, true);
        assert_eq!(with_code(&diags, ErrorCode::E0006).len(), 1, "{diags:?}");
        assert!(with_code(&diags, ErrorCode::E0007).is_empty(), "{diags:?}");
    }

    #[test]
    fn edit_distance_counts_swaps_as_one() {
        assert_eq!(edit_distance("nmae", "name"), 1);
        assert_eq!(edit_distance("name", "name"), 0);
        assert_eq!(edit_distance("kitten", "sitting"), 3);
        assert_eq!(edit_distance("", "abc"), 3);
    }

    #[test]
    fn closest_picks_only_plausible_typos() {
        assert_eq!(closest("nmae", &["name", "age"]), Some("name"));
        assert_eq!(closest("agee", &["name", "age"]), Some("age"));
        assert_eq!(closest("Name", &["name", "age"]), Some("name"));
        assert_eq!(closest("zzz", &["name", "age"]), None);
        assert_eq!(closest("x", &["name"]), None);
    }
}
