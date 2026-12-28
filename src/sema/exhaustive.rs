//! Checks the cases of a `match`: which can never run, and which variants of
//! an enum no case handles.
//!
//! Values carry no static enum type, so a `match` is taken to be over the
//! enums its patterns name. Both checks only report what holds for every
//! value: a `default` after all variants is not redundant, since the value may
//! be something else entirely, and a `match` on numbers or strings is never
//! asked for one.

use std::cmp::Ordering;
use std::rc::Rc;

use crate::ast::literal::Literal;
use crate::ast::matching::{
    EnumDecl, EnumVariant, MatchCase, MatchDecl, Pattern, PatternArg as Arg, compare_numbers,
};
use crate::ast::stmt::Stmt;
use crate::diagnostics::diagnostic::Diagnostic;
use crate::diagnostics::error_code::ErrorCode;
use crate::sema::analyzer::SemanticAnalyzer;
use crate::sema::structs::declared_fields;

/// How many missing variants a message names before it only counts the rest.
const MAX_LISTED: usize = 4;

impl<'a> SemanticAnalyzer<'a> {
    #[inline(never)]
    pub(super) fn check_match(&mut self, stmt: &Stmt, decl: &MatchDecl) {
        self.check_struct_patterns(decl);
        if !self.allows_rule(stmt, "unreachable") {
            self.check_case_reachability(decl);
        }
        // A match over an enum that misses variants is an error `@allow` does
        // not silence; `default` is the way out. Only the boolean warning can
        // be allowed.
        let allowed = self.allows_rule(stmt, "non_exhaustive");
        // An or-pattern handles what each of its alternatives does, so the
        // coverage check reads one case per alternative.
        let flat = MatchDecl {
            span: decl.span,
            cases: decl
                .cases
                .iter()
                .flat_map(|case| {
                    case.pattern.alternatives().iter().map(|alt| MatchCase {
                        pattern: alt.clone(),
                        guarded: case.guarded,
                        span: case.span,
                    })
                })
                .collect(),
            defaults: decl.defaults.clone(),
        };
        self.check_exhaustiveness(&flat, allowed);
    }

    /// Reports a struct pattern that names a field its struct doesn't have.
    fn check_struct_patterns(&mut self, decl: &MatchDecl) {
        for case in &decl.cases {
            let mut unknown = Vec::new();
            self.unknown_struct_fields(&case.pattern, &mut unknown);
            for (struct_decl, field) in unknown {
                let diag = Diagnostic::error(format!(
                    "struct '{}' has no field '{}'",
                    struct_decl.name, field
                ))
                .with_code(ErrorCode::E0003)
                .with_label(
                    self.diagnostic_span(case.span),
                    format!("'{}' is not a field of '{}'", field, struct_decl.name),
                )
                .with_help(declared_fields(&struct_decl));
                self.diagnostics.push(diag);
            }
        }
    }

    fn unknown_struct_fields(
        &self,
        pattern: &Pattern,
        out: &mut Vec<(Rc<crate::ast::matching::StructDecl>, String)>,
    ) {
        match pattern {
            Pattern::Or(alts) => alts
                .iter()
                .for_each(|alt| self.unknown_struct_fields(alt, out)),
            Pattern::Struct { name, fields } => {
                let known = self.struct_named(name).or_else(|| {
                    name.contains('.')
                        .then(|| self.resolve_module_struct(name).map(|(_, info)| info.decl))
                        .flatten()
                });
                for (field, sub) in fields {
                    if let Some(decl) = &known
                        && decl.field(field).is_none()
                    {
                        out.push((decl.clone(), field.clone()));
                    }
                    self.unknown_struct_fields(sub, out);
                }
            }
            _ => {}
        }
    }

    fn check_case_reachability(&mut self, decl: &MatchDecl) {
        for (index, case) in decl.cases.iter().enumerate() {
            let span = self.diagnostic_span(case.span);
            let earlier = decl.cases[..index]
                .iter()
                .find(|prev| !prev.guarded && self.covers(&prev.pattern, &case.pattern));
            let diag = if let Some(prev) = earlier {
                unreachable_case(prev)
                    .with_label(span, "this case never runs")
                    .with_secondary_label(
                        self.diagnostic_span(prev.span),
                        "already matches every such value",
                    )
            } else if let Some((name, variant)) = self.unknown_variant_of_case(&case.pattern) {
                Diagnostic::warning("unreachable case").with_label(
                    span,
                    format!("enum '{}' has no variant '{}'", name, variant),
                )
            } else {
                continue;
            };
            self.diagnostics.push(diag.with_code(ErrorCode::W0004));
        }

        let Some((last, replaced)) = decl.defaults.split_last() else {
            return;
        };
        for span in replaced {
            let diag = Diagnostic::warning("unreachable default case")
                .with_code(ErrorCode::W0004)
                .with_label(self.diagnostic_span(*span), "this case never runs")
                .with_secondary_label(
                    self.diagnostic_span(*last),
                    "only the last default case is used",
                );
            self.diagnostics.push(diag);
        }
        if let Some(prev) = decl.cases.iter().find(|case| is_catch_all(case)) {
            let diag = unreachable_case(prev)
                .with_code(ErrorCode::W0004)
                .with_label(self.diagnostic_span(*last), "this case never runs")
                .with_secondary_label(
                    self.diagnostic_span(prev.span),
                    "already matches every such value",
                );
            self.diagnostics.push(diag);
        }
    }

    fn check_exhaustiveness(&mut self, decl: &MatchDecl, allowed: bool) {
        if !decl.defaults.is_empty() || decl.cases.iter().any(is_catch_all) {
            return;
        }
        let mut missing = Vec::new();
        // Whether a missing variant has a case that handles some of its values.
        let mut partly = false;
        for enum_decl in self.matched_enums(decl) {
            for (index, variant) in enum_decl.variants.iter().enumerate() {
                let repeated = enum_decl.variants[..index]
                    .iter()
                    .any(|v| v.name == variant.name);
                if repeated {
                    continue;
                }
                let is_variant = |case: &&MatchCase| {
                    matches!(&case.pattern, Pattern::Variant { enum_name, variant: name, .. }
                        if *name == variant.name
                            && enum_name.as_ref().is_none_or(|e| *e == enum_decl.name))
                };
                let rows: Vec<Vec<Arg>> = decl
                    .cases
                    .iter()
                    .filter(is_variant)
                    .filter(|case| !case.guarded)
                    .filter_map(|case| payload_row(&case.pattern, variant.fields.len()))
                    .collect();
                if !covers_payload(&rows) {
                    partly |= decl.cases.iter().any(|case| is_variant(&case));
                    missing.push(variant_text(&enum_decl.name, variant));
                }
            }
        }
        let is_enum = !missing.is_empty();
        if let Some((value, has_case)) = missing_boolean(decl) {
            partly |= has_case;
            missing.push(format!("'{}'", value));
        }
        if missing.is_empty() || (allowed && !is_enum) {
            return;
        }

        let hidden = missing.len().saturating_sub(MAX_LISTED);
        missing.truncate(MAX_LISTED);
        let mut listed = missing.join(", ");
        if hidden > 0 {
            listed.push_str(&format!(" and {} more", hidden));
        }
        let message = format!("non-exhaustive match: {} not covered", listed);
        let mut diag = if is_enum {
            Diagnostic::error(message)
                .with_code(ErrorCode::E0008)
                .with_label(
                    self.diagnostic_span(decl.span),
                    "raises an error for the values not covered",
                )
        } else {
            Diagnostic::warning(message)
                .with_code(ErrorCode::W0009)
                .with_label(
                    self.diagnostic_span(decl.span),
                    "does nothing for the values not covered",
                )
        }
        .with_help("add the missing cases, or a 'default' case for everything else");
        if partly {
            diag = diag.with_note(
                "a case with an 'if' guard or a value in its pattern covers only some values",
            );
        }
        self.diagnostics.push(diag);
    }

    /// The enum declaration `name` refers to here (local or `mod.Enum`).
    fn enum_named(&self, name: &str) -> Option<Rc<EnumDecl>> {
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

    /// The enums the cases are about: the ones their patterns name, else the
    /// only one in scope that has every variant written without its enum.
    fn matched_enums(&self, decl: &MatchDecl) -> Vec<Rc<EnumDecl>> {
        let mut enums: Vec<Rc<EnumDecl>> = Vec::new();
        let mut bare = Vec::new();
        for case in &decl.cases {
            match &case.pattern {
                Pattern::Variant {
                    enum_name: Some(name),
                    variant,
                    ..
                } => {
                    if let Some(found) = self.enum_named(name)
                        && found.variant(variant).is_some()
                        && !enums.iter().any(|e| e.name == found.name)
                    {
                        enums.push(found.clone());
                    }
                }
                Pattern::Variant { variant, .. } => bare.push(variant),
                _ => {}
            }
        }
        if !enums.is_empty() || bare.is_empty() {
            return enums;
        }
        let mut candidates = self
            .scope_mgr
            .scopes
            .iter()
            .flat_map(|scope| scope.symbols.values())
            .filter_map(|sym| sym.enum_decl.as_ref())
            .filter(|e| bare.iter().all(|variant| e.variant(variant).is_some()));
        match (candidates.next(), candidates.next()) {
            (Some(only), None) => vec![only.clone()],
            _ => Vec::new(),
        }
    }

    /// The enum and variant of a pattern such as `Shape.Sqare(s)` that names a
    /// variant its enum doesn't have. Without parentheses the pattern may
    /// still equal a field that was added to the enum's table.
    fn unknown_variant<'p>(&self, pattern: &'p Pattern) -> Option<(&'p str, &'p str)> {
        let Pattern::Variant {
            enum_name: Some(name),
            variant,
            args: Some(_),
        } = pattern
        else {
            return None;
        };
        let known = self.enum_named(name)?.variant(variant).is_some();
        (!known).then_some((name.as_str(), variant.as_str()))
    }

    /// Like `unknown_variant`, for a case that can only run through
    /// alternatives that all name such a variant.
    fn unknown_variant_of_case<'p>(&self, pattern: &'p Pattern) -> Option<(&'p str, &'p str)> {
        let alts = pattern.alternatives();
        let first = self.unknown_variant(alts.first()?)?;
        alts.iter()
            .all(|alt| self.unknown_variant(alt).is_some())
            .then_some(first)
    }

    /// Whether every value that matches `later` also matches `earlier`.
    fn covers(&self, earlier: &Pattern, later: &Pattern) -> bool {
        if let Pattern::Or(alts) = later {
            return alts.iter().all(|alt| self.covers(earlier, alt));
        }
        if let Pattern::Or(alts) = earlier {
            return alts.iter().any(|alt| self.covers(alt, later));
        }
        match (earlier, later) {
            (Pattern::Binding(_) | Pattern::Any, _) => true,
            (Pattern::Literal(a), Pattern::Literal(b)) => a == b,
            (Pattern::Range { lo, hi }, Pattern::Literal(n)) => in_range(n, lo, hi),
            (Pattern::Literal(n), Pattern::Range { lo, hi }) => {
                lo == hi && compare_numbers(lo, n) == Some(Ordering::Equal)
            }
            (
                Pattern::Range { lo, hi },
                Pattern::Range {
                    lo: inner_lo,
                    hi: inner_hi,
                },
            ) => in_range(inner_lo, lo, hi) && in_range(inner_hi, lo, hi),
            (
                Pattern::Struct { name, fields },
                Pattern::Struct {
                    name: later_name,
                    fields: later_fields,
                },
            ) => {
                name == later_name
                    && fields.iter().all(|(field, sub)| {
                        match later_fields.iter().find(|(f, _)| f == field) {
                            Some((_, later_sub)) => self.covers(sub, later_sub),
                            None => sub.is_catch_all(),
                        }
                    })
            }
            (
                Pattern::Variant {
                    enum_name: enum_a,
                    variant: variant_a,
                    args: args_a,
                },
                Pattern::Variant {
                    enum_name: enum_b,
                    variant: variant_b,
                    args: args_b,
                },
            ) => {
                if variant_a != variant_b || (enum_a.is_some() && enum_a != enum_b) {
                    return false;
                }
                let args_a = args_a.as_deref().unwrap_or(&[]);
                let Some(args_b) = args_b else {
                    // `Config.size` may be a constant in a table instead of a
                    // variant, which only the same pattern is sure to match.
                    let is_variant = enum_b
                        .as_ref()
                        .and_then(|name| self.enum_named(name))
                        .is_some_and(|e| e.variant(variant_b).is_some());
                    return (is_variant || earlier == later)
                        && args_a.iter().all(|arg| *arg == Arg::Any);
                };
                args_a.iter().enumerate().all(|(i, a)| match a {
                    Arg::Any => true,
                    Arg::Literal(_) => args_b.get(i) == Some(a),
                    Arg::Computed => false,
                })
            }
            _ => false,
        }
    }
}

fn is_catch_all(case: &MatchCase) -> bool {
    !case.guarded && case.pattern.is_catch_all()
}

/// Whether the number `n` lies between `lo` and `hi`, both included.
fn in_range(n: &Literal, lo: &Literal, hi: &Literal) -> bool {
    matches!(
        compare_numbers(lo, n),
        Some(Ordering::Less | Ordering::Equal)
    ) && matches!(
        compare_numbers(n, hi),
        Some(Ordering::Less | Ordering::Equal)
    )
}

/// The warning for a case that `prev` leaves nothing for.
fn unreachable_case(prev: &MatchCase) -> Diagnostic {
    let diag = Diagnostic::warning("unreachable case");
    match &prev.pattern {
        Pattern::Binding(name) => diag.with_help(format!(
            "'{}' is a new variable that takes any value; to compare with an existing one, write 'case value if value == {}:'",
            name, name
        )),
        _ => diag,
    }
}

/// `'Shape.Circle(r)'`, as the missing case would be written.
fn variant_text(enum_name: &str, variant: &EnumVariant) -> String {
    if variant.fields.is_empty() {
        format!("'{}.{}'", enum_name, variant.name)
    } else {
        format!(
            "'{}.{}({})'",
            enum_name,
            variant.name,
            variant.fields.join(", ")
        )
    }
}

/// The arguments of a variant pattern, one per field of the variant. `None`
/// when it asks for a value past the last field, which is always nil.
fn payload_row(pattern: &Pattern, fields: usize) -> Option<Vec<Arg>> {
    let Pattern::Variant { args, .. } = pattern else {
        return None;
    };
    let mut row = args.clone().unwrap_or_default();
    let extra = row.split_off(fields.min(row.len()));
    row.resize(fields, Arg::Any);
    extra
        .iter()
        .all(|arg| matches!(arg, Arg::Any | Arg::Literal(Literal::Nil)))
        .then_some(row)
}

/// Whether the patterns in `rows`, all of the same length, handle every
/// payload together. A field matched against both `true` and `false` counts as
/// a boolean.
fn covers_payload(rows: &[Vec<Arg>]) -> bool {
    if rows
        .iter()
        .any(|row| row.iter().all(|arg| *arg == Arg::Any))
    {
        return true;
    }
    let Some(width) = rows.first().map(Vec::len) else {
        return false;
    };
    // Split on the first field that tells the rows apart.
    let Some(column) = (0..width).find(|&i| rows.iter().any(|row| row[i] != Arg::Any)) else {
        return false;
    };
    let rest = |value: Option<bool>| -> Vec<Vec<Arg>> {
        rows.iter()
            .filter(|row| match (&row[column], value) {
                (Arg::Any, _) => true,
                (Arg::Literal(Literal::Bool(b)), Some(value)) => *b == value,
                _ => false,
            })
            .map(|row| {
                let mut row = row.clone();
                row[column] = Arg::Any;
                row
            })
            .collect()
    };
    let has = |value: bool| {
        rows.iter()
            .any(|row| row[column] == Arg::Literal(Literal::Bool(value)))
    };
    if has(true) && has(false) {
        covers_payload(&rest(Some(true))) && covers_payload(&rest(Some(false)))
    } else {
        covers_payload(&rest(None))
    }
}

/// The boolean a `match` over only `true`, `false` and `nil` leaves out, and
/// whether a guarded case has it.
fn missing_boolean(decl: &MatchDecl) -> Option<(bool, bool)> {
    let is = |case: &MatchCase, value: bool| case.pattern == Pattern::Literal(Literal::Bool(value));
    let only_booleans = decl.cases.iter().all(|case| {
        is(case, true) || is(case, false) || case.pattern == Pattern::Literal(Literal::Nil)
    });
    let handled = |value| decl.cases.iter().any(|c| !c.guarded && is(c, value));
    let missing = match (handled(true), handled(false)) {
        (true, false) => false,
        (false, true) => true,
        _ => return None,
    };
    only_booleans.then(|| (missing, decl.cases.iter().any(|c| is(c, missing))))
}

#[cfg(test)]
mod tests {
    use crate::diagnostics::diagnostic::Diagnostic;
    use crate::diagnostics::error_code::ErrorCode;
    use crate::lint::lint_source;

    const SHAPE: &str = "enum Shape { Circle(r), Rect(w, h), Empty }\n";

    fn lint_match(code: ErrorCode, before: &str, cases: &str) -> Vec<Diagnostic> {
        let source = format!("{before}local function f(v)\nmatch v {{\n{cases}\n}}\nend\nf(1)");
        let diags = lint_source(&source);
        assert!(
            !diags.iter().any(|d| d.code == Some(ErrorCode::E0050)),
            "{diags:?}"
        );
        diags.into_iter().filter(|d| d.code == Some(code)).collect()
    }

    fn missing(cases: &str) -> Option<String> {
        let mut diags = lint_match(ErrorCode::E0008, SHAPE, cases);
        diags.extend(lint_match(ErrorCode::W0009, SHAPE, cases));
        assert!(diags.len() <= 1, "{diags:?}");
        diags.pop().map(|d| d.message)
    }

    /// The lines of the unreachable cases, counting from the first case as 1.
    fn unreachable(cases: &str) -> Vec<u32> {
        lint_match(ErrorCode::W0004, SHAPE, cases)
            .iter()
            .map(|d| d.primary_label.as_ref().unwrap().span.start.line - 3)
            .collect()
    }

    #[test]
    fn reports_variants_without_a_case() {
        assert_eq!(
            missing("case Shape.Circle(r): print(r)").as_deref(),
            Some("non-exhaustive match: 'Shape.Rect(w, h)', 'Shape.Empty' not covered")
        );
        let all = "case Shape.Circle(r): print(r)\ncase Shape.Rect: print(1)\ncase Shape.Empty:";
        assert_eq!(missing(all), None);
        assert_eq!(missing("case Shape.Circle(r): print(r)\ndefault:"), None);
        assert_eq!(missing("case Shape.Circle(r): print(r)\ncase _:"), None);
        assert_eq!(missing("case Shape.Empty:\ncase s: print(s)"), None);
    }

    #[test]
    fn long_lists_of_variants_are_cut() {
        let diags = lint_match(
            ErrorCode::E0008,
            "enum E { A, B, C, D, F, G, H }\n",
            "case E.A:",
        );
        assert_eq!(
            diags[0].message,
            "non-exhaustive match: 'E.B', 'E.C', 'E.D', 'E.F' and 2 more not covered"
        );
    }

    #[test]
    fn guards_and_payload_values_cover_only_some_values() {
        let rest = "\ncase Shape.Rect(_, _):\ncase Shape.Empty:";
        for case in [
            "case Shape.Circle(r) if r > 1: print(r)",
            "case Shape.Circle(1):",
            "case Shape.Circle(1 + 1):",
            "case Shape.Circle(true):",
        ] {
            let diags = lint_match(ErrorCode::E0008, SHAPE, &format!("{case}{rest}"));
            assert_eq!(diags.len(), 1, "{case}");
            assert!(diags[0].message.contains("'Shape.Circle(r)'"), "{case}");
            assert_eq!(diags[0].notes.len(), 1, "{case}");
        }
        // A guarded name is no catch-all either.
        assert!(missing("case Shape.Empty:\ncase s if s: print(s)").is_some());
    }

    #[test]
    fn boolean_payloads_are_covered_together() {
        let rest = "\ncase Shape.Circle(_):\ncase Shape.Empty:";
        let all =
            "case Shape.Rect(true, _):\ncase Shape.Rect(false, true):\ncase Shape.Rect(_, false):";
        assert_eq!(missing(&format!("{all}{rest}")), None);
        let some = "case Shape.Rect(true, true):\ncase Shape.Rect(false, false):";
        assert!(missing(&format!("{some}{rest}")).is_some());
    }

    #[test]
    fn a_missing_variant_is_an_error_that_allow_does_not_silence() {
        let diags = lint_match(ErrorCode::E0008, SHAPE, "case Shape.Empty:");
        assert_eq!(diags.len(), 1);
        assert_eq!(
            diags[0].severity,
            crate::diagnostics::severity::Severity::Error
        );
        let source = format!(
            "{SHAPE}local function f(v)\n@allow(non_exhaustive)\nmatch v {{\ncase Shape.Empty:\n}}\nend\nf(1)"
        );
        let diags = lint_source(&source);
        assert!(
            diags.iter().any(|d| d.code == Some(ErrorCode::E0008)),
            "{diags:?}"
        );
    }

    #[test]
    fn allow_silences_the_boolean_warning() {
        let source =
            "local function f(v)\n@allow(non_exhaustive)\nmatch v {\ncase true:\n}\nend\nf(1)";
        let diags = lint_source(source);
        assert!(
            !diags.iter().any(|d| d.code == Some(ErrorCode::W0009)),
            "{diags:?}"
        );
    }

    #[test]
    fn booleans_need_both_values() {
        assert_eq!(
            missing("case true:").as_deref(),
            Some("non-exhaustive match: 'false' not covered")
        );
        assert_eq!(missing("case true:\ncase false:"), None);
        // `"auto"` shows that the value is not just a boolean.
        assert_eq!(missing("case true:\ncase \"auto\":"), None);
    }

    #[test]
    fn open_ended_values_need_no_default() {
        assert_eq!(missing("case 1:\ncase \"a\":"), None);
        assert_eq!(missing("case Other.A(x): print(x)"), None);
    }

    #[test]
    fn variants_without_their_enum_are_resolved_when_unambiguous() {
        assert!(missing("case Circle(r): print(r)").is_some());
        assert_eq!(
            missing("case Circle(_):\ncase Rect(_, _):\ncase Empty():"),
            None
        );
        let two = format!("{SHAPE}enum Ring {{ Circle(r), Gap }}\n");
        assert!(lint_match(ErrorCode::E0008, &two, "case Circle(_):").is_empty());
        assert_eq!(
            lint_match(
                ErrorCode::E0008,
                &two,
                "case Circle(_):\ncase Gap():\ncase Gap():"
            )
            .len(),
            0
        );
    }

    #[test]
    fn a_shadowed_enum_name_is_not_the_enum() {
        let source = format!(
            "{SHAPE}local function f(v, Shape)\nmatch v {{\ncase Shape.Empty:\n}}\nend\nf(1, Shape)"
        );
        let diags = lint_source(&source);
        assert!(
            !diags.iter().any(|d| d.code == Some(ErrorCode::E0008)),
            "{diags:?}"
        );
    }

    #[test]
    fn reports_cases_an_earlier_one_covers() {
        assert_eq!(unreachable("case 1:\ncase 2:\ncase 1:"), [3]);
        assert_eq!(unreachable("case nil:\ncase false:\ncase nil:"), [3]);
        assert_eq!(unreachable("case x: print(x)\ncase 1:\ndefault:"), [2, 3]);
        assert_eq!(
            unreachable(
                "case Shape.Circle(_):\ncase Shape.Circle(1):\ncase Shape.Circle:\ndefault:"
            ),
            [2, 3]
        );
        assert_eq!(
            unreachable(
                "case Shape.Rect(1, _):\ncase Shape.Rect(1, 2):\ncase Shape.Rect(2, 1):\ndefault:"
            ),
            [2]
        );
        assert_eq!(
            unreachable("case Circle(_):\ncase Shape.Circle(_):\ndefault:"),
            [2]
        );
    }

    #[test]
    fn cases_that_can_still_run_are_not_reported() {
        assert!(unreachable("case x if x > 1: print(x)\ncase 2:\ndefault:").is_empty());
        assert!(unreachable("case 1 if f(2):\ncase 1:").is_empty());
        assert!(unreachable("case Shape.Circle(1):\ncase Shape.Circle(_):\ndefault:").is_empty());
        assert!(unreachable("case Shape.Circle(_):\ncase Circle(_):\ndefault:").is_empty());
        assert!(unreachable("case 1 + 1:\ncase 1 + 1:").is_empty());
        // The value may be something other than a shape.
        assert!(
            unreachable("case Shape.Circle:\ncase Shape.Rect:\ncase Shape.Empty:\ndefault:")
                .is_empty()
        );
        // `_` and `default` run last wherever they are written.
        assert!(unreachable("case _:\ncase 1:").is_empty());
        assert!(unreachable("default:\ncase 1:").is_empty());
    }

    #[test]
    fn only_the_last_default_runs() {
        assert_eq!(unreachable("case _:\ncase 1:\ndefault:"), [1]);
    }

    #[test]
    fn reports_variants_the_enum_does_not_have() {
        assert_eq!(unreachable("case Shape.Sqare(s): print(s)\ndefault:"), [1]);
        // Without parentheses it may be a field added to the table.
        assert!(unreachable("case Shape.unit:\ndefault:").is_empty());
    }

    #[test]
    fn warnings_point_at_the_match_and_the_case() {
        let source = "enum E { A, B }\nlocal e = E.A\nmatch e\n    case E.A:\n    case E.A:\nend";
        let spans: Vec<_> = lint_source(source)
            .iter()
            .map(|d| {
                let span = d.primary_label.as_ref().unwrap().span;
                (
                    d.code.unwrap(),
                    span.start.line,
                    span.start.column,
                    span.end.column,
                )
            })
            .collect();
        assert_eq!(
            spans,
            [(ErrorCode::E0008, 3, 1, 8), (ErrorCode::W0004, 5, 5, 13)]
        );
    }

    #[test]
    fn allow_silences_the_unreachable_check_but_not_the_missing_variants() {
        let source = "enum E { A, B }\nlocal e = E.A\n@allow(non_exhaustive, unreachable)\nmatch e {\ncase E.A:\ncase E.A:\n}";
        let codes: Vec<_> = lint_source(source).iter().map(|d| d.code).collect();
        assert_eq!(codes, [Some(ErrorCode::E0008)]);
    }

    #[test]
    fn match_expressions_are_checked_too() {
        let source = format!(
            "{SHAPE}local function f(v)\nreturn match v {{\ncase Shape.Circle(r): r\ncase Shape.Empty: 0\n}}\nend\nf(1)"
        );
        let diags = lint_source(&source);
        let missing: Vec<_> = diags
            .iter()
            .filter(|d| d.code == Some(ErrorCode::E0008))
            .map(|d| d.message.as_str())
            .collect();
        assert_eq!(
            missing,
            ["non-exhaustive match: 'Shape.Rect(w, h)' not covered"]
        );

        let covered = format!(
            "{SHAPE}local function f(v)\nreturn match v {{\ncase Shape.Circle(r): r\ndefault: 0\n}}\nend\nf(1)"
        );
        assert!(
            !lint_source(&covered)
                .iter()
                .any(|d| d.code == Some(ErrorCode::E0008))
        );
    }

    const POINT: &str = "struct P { x, y }\n";

    fn unreachable_in(before: &str, cases: &str) -> Vec<u32> {
        lint_match(ErrorCode::W0004, before, cases)
            .iter()
            .map(|d| d.primary_label.as_ref().unwrap().span.start.line - 3)
            .collect()
    }

    #[test]
    fn or_patterns_cover_each_alternative() {
        let all = "case Shape.Circle(_) | Shape.Rect(_, _):\ncase Shape.Empty:";
        assert_eq!(missing(all), None);
        let some = "case Shape.Circle(_) | Shape.Empty:";
        assert_eq!(
            missing(some).as_deref(),
            Some("non-exhaustive match: 'Shape.Rect(w, h)' not covered")
        );
        assert_eq!(
            missing("case Shape.Empty:\ncase Shape.Circle(r) | Shape.Rect(r, _): print(r)"),
            None
        );
    }

    #[test]
    fn or_patterns_and_ranges_are_checked_for_reachability() {
        assert_eq!(unreachable("case 1 | 2:\ncase 2:\ndefault:"), [2]);
        assert_eq!(unreachable("case 1 | 2:\ncase 2 | 1:\ndefault:"), [2]);
        assert!(unreachable("case 1 | 2:\ncase 1 | 3:\ndefault:").is_empty());
        assert_eq!(unreachable("case _ | 1:\ncase 2:"), [2]);
        assert_eq!(
            unreachable("case 1..5:\ncase 3:\ncase 1..2:\ncase 4..6:\ndefault:"),
            [2, 3]
        );
        assert_eq!(unreachable("case 1 | 4..6:\ncase 5:\ndefault:"), [2]);
        assert!(unreachable("case 1..5:\ncase 5.5:\ncase 0..9:\ndefault:").is_empty());
        assert!(unreachable("case 1..5 if f():\ncase 3:\ndefault:").is_empty());
    }

    #[test]
    fn struct_patterns_are_checked_for_reachability() {
        let cases = "case P { x }: print(x)\ncase P { x = 1 }:\ncase P { x = 1, y }:\ndefault:";
        assert_eq!(unreachable_in(POINT, cases), [2, 3]);
        let narrow = "case P { x = 1 }:\ncase P { x }: print(x)\ndefault:";
        assert!(unreachable_in(POINT, narrow).is_empty());
        assert!(unreachable_in(POINT, "case P { x }: print(x)\ncase 1:\ndefault:").is_empty());
    }

    #[test]
    fn struct_patterns_name_declared_fields() {
        let diags = lint_match(
            ErrorCode::E0003,
            POINT,
            "case P { x, z }: print(x)\ndefault:",
        );
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].message, "struct 'P' has no field 'z'");
        assert!(
            lint_match(ErrorCode::E0003, POINT, "case P { x, y = 1 | 2 }: print(x)").is_empty()
        );
    }
}
