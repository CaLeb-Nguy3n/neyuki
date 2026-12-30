//! Patterns of a `case`.
//!
//! A pattern is parsed into a `Pat` tree, checked, and lowered to what the
//! backends already run: a condition on the matched value, and the locals the
//! case body starts with. Nothing below the parser knows about patterns; the
//! checker reads the same tree as `ast::Pattern`.
//!
//! ```text
//! pattern  = primary { "|" primary }
//! primary  = "_" | name | literal | number ".." number
//!          | [Enum "."] Variant ["(" [pattern {"," pattern}] ")"]
//!          | name {"." name} "{" [field {"," field}] [".."] "}"
//! field    = name ["=" pattern]
//! literal  = number | string | "true" | "false" | "nil"
//! ```
//!
//! Operands of a literal or range are parsed above the `..` and `|`
//! operators, so `1 + 1` is still a computed value while `1..3` is a range
//! and `1 | 2` is an or-pattern.

use super::expr::parse_precedence;
use super::stmt::{call_on_the_spot, name_span, return_one};
use super::{Parser, is_reserved_name, reserved_word_error};
use crate::ast::*;

/// The binding power just above `..`, which the operand of a literal or range
/// is parsed with.
const ABOVE_CONCAT: u8 = 19;

#[derive(Debug)]
enum Pat {
    Any,
    Bind(String, Span),
    /// A value to compare with, and what the checker sees of it.
    Lit(Expr, Pattern),
    Range {
        lo: Expr,
        hi: Expr,
        lo_value: Literal,
        hi_value: Literal,
    },
    Variant {
        enum_name: Option<String>,
        variant: String,
        args: Option<Vec<Pat>>,
    },
    Struct {
        /// `Point`, or `geometry.Point` as written.
        callee: Vec<String>,
        fields: Vec<(String, Pat)>,
    },
    Or(Vec<Pat>),
}

/// A step from the matched value to the part a sub-pattern looks at.
#[derive(Clone, Debug)]
enum Step {
    Field(String),
    Index(i64),
}

/// A name a pattern binds, the expression that yields its value, and where
/// the name is written.
type Binding = (String, Expr, Span);

/// What a pattern lowers to. `cond` is `None` when every value fits, which
/// takes no expression: the self-hosted compiler numbers its nodes like this
/// one, so the lowering must not create more than it always did.
struct Lowered {
    cond: Option<Expr>,
    binds: Vec<Binding>,
}

/// Parses the pattern after `case` and lowers it: the condition that tells
/// whether `match_var_name` fits, the locals that bind its names, and the
/// pattern as the checker sees it.
pub(super) fn parse_pattern_test(
    parser: &mut Parser,
    match_var_name: &str,
) -> Result<(Expr, Vec<Stmt>, Pattern), String> {
    let line = parser.peek().line;
    let pat = parse_pattern(parser)?;
    names_bound(&pat, line)?;
    let Lowered { cond, binds } = lower(parser, &pat, match_var_name, &[]);
    let stmts = binds
        .into_iter()
        .map(|(name, init, span)| {
            let id = NodeId::next();
            parser.match_pool.insert_binding(id, span);
            Stmt::Local {
                name,
                is_const: false,
                is_global: false,
                type_name: None,
                initializer: Some(init),
                id,
            }
        })
        .collect();
    let cond = cond.unwrap_or_else(|| Expr::bool(true));
    Ok((cond, stmts, to_pattern(&pat)))
}

fn parse_pattern(parser: &mut Parser) -> Result<Pat, String> {
    let mut alts = vec![parse_primary(parser)?];
    while parser.match_symbol("|") {
        alts.push(parse_primary(parser)?);
    }
    Ok(if alts.len() == 1 {
        alts.remove(0)
    } else {
        Pat::Or(alts)
    })
}

fn parse_primary(parser: &mut Parser) -> Result<Pat, String> {
    parser.enter()?;
    let res = parse_primary_inner(parser);
    parser.depth -= 1;
    res
}

fn parse_primary_inner(parser: &mut Parser) -> Result<Pat, String> {
    for (word, value) in [
        ("true", Literal::Bool(true)),
        ("false", Literal::Bool(false)),
        ("nil", Literal::Nil),
    ] {
        if parser.match_keyword(word) {
            let expr = Expr::Literal {
                value: value.clone(),
                id: NodeId::next(),
            };
            return Ok(Pat::Lit(expr, Pattern::Literal(value)));
        }
    }

    let next_is_number = parser
        .tokens
        .get(parser.pos + 1)
        .is_some_and(|t| t.kind == "number");
    if parser.peek().kind == "number"
        || parser.peek().kind == "string"
        || (parser.check_symbol("-") && next_is_number)
    {
        return parse_literal_or_range(parser);
    }

    if parser.match_word("_") {
        return Ok(Pat::Any);
    }

    let name_start = parser.current_loc();
    let line = parser.peek().line;
    // `defer` is a keyword already, so test the word and not its kind.
    if is_reserved_name("name", &parser.peek().value) {
        return Err(reserved_word_error(line, &parser.peek().value));
    }
    if parser.peek().kind != "name" {
        return Err(format!(
            "[line {}] expected a pattern, got {:?}",
            line,
            parser.peek().value
        ));
    }
    let first = parser.expect_name()?;
    let mut names = vec![first.clone()];
    while parser.match_symbol(".") {
        names.push(parser.expect_name()?);
    }
    if parser.check_symbol("{") {
        parser.pos += 1;
        return parse_struct_fields(parser, names);
    }
    match names.len() {
        1 if parser.match_symbol("(") => parse_variant_args(parser, None, first),
        1 if is_reserved_name("name", &first) => Err(reserved_word_error(line, &first)),
        1 => Ok(Pat::Bind(first.clone(), name_span(name_start, &first))),
        2 if parser.match_symbol("(") => {
            let variant = names.pop().unwrap_or_default();
            parse_variant_args(parser, names.pop(), variant)
        }
        2 => Ok(Pat::Variant {
            variant: names.pop().unwrap_or_default(),
            enum_name: names.pop(),
            args: None,
        }),
        _ => Err(format!(
            "[line {}] expected 'Enum.Variant' or a struct pattern, got '{}'",
            line,
            names.join(".")
        )),
    }
}

fn parse_literal_or_range(parser: &mut Parser) -> Result<Pat, String> {
    let line = parser.peek().line;
    let operand = parse_precedence(parser, ABOVE_CONCAT)?;
    if !parser.match_symbol("..") {
        let pattern = match &operand {
            Expr::Literal { value, .. } => Pattern::Literal(value.clone()),
            _ => match number_value(&operand) {
                Some(value) => Pattern::Literal(value),
                None => Pattern::Computed,
            },
        };
        return Ok(Pat::Lit(operand, pattern));
    }
    let hi = parse_precedence(parser, ABOVE_CONCAT)?;
    let (Some(lo_value), Some(hi_value)) = (number_value(&operand), number_value(&hi)) else {
        return Err(format!(
            "[line {line}] a range pattern takes number literals on both sides, like 1..10"
        ));
    };
    if !matches!(
        compare_numbers(&lo_value, &hi_value),
        Some(std::cmp::Ordering::Less | std::cmp::Ordering::Equal)
    ) {
        return Err(format!(
            "[line {line}] the range pattern is empty: its start is greater than its end"
        ));
    }
    Ok(Pat::Range {
        lo: operand,
        hi,
        lo_value,
        hi_value,
    })
}

/// The number a literal, or a literal with a minus sign, stands for.
fn number_value(expr: &Expr) -> Option<Literal> {
    match expr {
        Expr::Literal {
            value: value @ (Literal::Int(_) | Literal::Float(_)),
            ..
        } => Some(value.clone()),
        Expr::Unary {
            op: UnOp::Neg,
            expr,
            ..
        } => match number_value(expr)? {
            Literal::Int(n) => Some(Literal::Int(-n)),
            Literal::Float(f) => Some(Literal::Float(-f)),
            _ => None,
        },
        _ => None,
    }
}

fn parse_variant_args(
    parser: &mut Parser,
    enum_name: Option<String>,
    variant: String,
) -> Result<Pat, String> {
    let mut args = Vec::new();
    if !parser.check_symbol(")") {
        loop {
            args.push(parse_pattern(parser)?);
            if !parser.match_symbol(",") {
                break;
            }
        }
    }
    parser.expect_symbol(")")?;
    Ok(Pat::Variant {
        enum_name,
        variant,
        args: Some(args),
    })
}

/// The fields of `Point { x, y = py, .. }`, after the `{`. `..` only says
/// that other fields exist; fields a pattern leaves out are never looked at.
fn parse_struct_fields(parser: &mut Parser, callee: Vec<String>) -> Result<Pat, String> {
    let mut fields = Vec::new();
    loop {
        if parser.match_symbol("}") {
            break;
        }
        if parser.match_symbol("..") {
            parser.expect_symbol("}")?;
            break;
        }
        let start = parser.current_loc();
        let line = parser.peek().line;
        let name = parser.expect_name()?;
        let sub = if parser.match_symbol("=") {
            parse_pattern(parser)?
        } else if is_reserved_name(super::tokenizer::WordEngine::classify_word(&name), &name) {
            // The field's name would become the binding's.
            return Err(reserved_word_error(line, &name));
        } else {
            Pat::Bind(name.clone(), name_span(start, &name))
        };
        fields.push((name, sub));
        if !parser.match_symbol(",") {
            parser.expect_symbol("}")?;
            break;
        }
    }
    Ok(Pat::Struct { callee, fields })
}

/// The names the pattern binds, in the order they are written. Alternatives of
/// an or-pattern have to bind the same names, and a name is bound once.
fn names_bound(pat: &Pat, line: usize) -> Result<Vec<String>, String> {
    fn all<'a>(pats: impl Iterator<Item = &'a Pat>, line: usize) -> Result<Vec<String>, String> {
        let mut names: Vec<String> = Vec::new();
        for pat in pats {
            for name in names_bound(pat, line)? {
                if names.contains(&name) {
                    return Err(format!(
                        "[line {line}] the name '{name}' is bound twice in one pattern"
                    ));
                }
                names.push(name);
            }
        }
        Ok(names)
    }
    match pat {
        Pat::Bind(name, _) => Ok(vec![name.clone()]),
        Pat::Any | Pat::Lit(..) | Pat::Range { .. } => Ok(Vec::new()),
        Pat::Variant { args, .. } => all(args.iter().flatten(), line),
        Pat::Struct { fields, .. } => all(fields.iter().map(|(_, sub)| sub), line),
        Pat::Or(alts) => {
            let first = names_bound(&alts[0], line)?;
            for alt in &alts[1..] {
                let names = names_bound(alt, line)?;
                if let Some(name) = first
                    .iter()
                    .find(|n| !names.contains(n))
                    .or_else(|| names.iter().find(|n| !first.contains(n)))
                {
                    return Err(format!(
                        "[line {line}] every alternative of an or-pattern must bind the same names, but '{name}' is not bound in all of them"
                    ));
                }
            }
            Ok(first)
        }
    }
}

/// What the checker sees of the pattern.
fn to_pattern(pat: &Pat) -> Pattern {
    match pat {
        Pat::Any => Pattern::Any,
        Pat::Bind(name, _) => Pattern::Binding(name.clone()),
        Pat::Lit(_, pattern) => pattern.clone(),
        Pat::Range {
            lo_value, hi_value, ..
        } => Pattern::Range {
            lo: lo_value.clone(),
            hi: hi_value.clone(),
        },
        Pat::Variant {
            enum_name,
            variant,
            args,
        } => Pattern::Variant {
            enum_name: enum_name.clone(),
            variant: variant.clone(),
            args: args.as_ref().map(|args| {
                args.iter()
                    .map(|arg| match to_pattern(arg) {
                        Pattern::Binding(_) | Pattern::Any => PatternArg::Any,
                        Pattern::Literal(value) => PatternArg::Literal(value),
                        _ => PatternArg::Computed,
                    })
                    .collect()
            }),
        },
        Pat::Struct { callee, fields } => Pattern::Struct {
            name: callee.join("."),
            fields: fields
                .iter()
                .map(|(name, sub)| (name.clone(), to_pattern(sub)))
                .collect(),
        },
        Pat::Or(alts) => Pattern::Or(alts.iter().map(to_pattern).collect()),
    }
}

fn variable(name: &str) -> Expr {
    Expr::Variable {
        name: name.to_string(),
        id: NodeId::next(),
    }
}

/// The part of the matched value `path` leads to.
fn subject(root: &str, path: &[Step]) -> Expr {
    path.iter().fold(variable(root), |object, step| match step {
        Step::Field(field) => Expr::Member {
            object: Box::new(object),
            field: field.clone(),
            id: NodeId::next(),
        },
        Step::Index(i) => Expr::Index {
            object: Box::new(object),
            index: Box::new(Expr::int(*i)),
            id: NodeId::next(),
        },
    })
}

fn binary(left: Expr, op: BinOp, right: Expr) -> Expr {
    Expr::Binary {
        left: Box::new(left),
        op,
        right: Box::new(right),
        id: NodeId::next(),
    }
}

/// `left and right`, where a side that fits every value is left out.
fn and_then(left: Option<Expr>, right: Option<Expr>) -> Option<Expr> {
    match (left, right) {
        (Some(left), Some(right)) => Some(binary(left, BinOp::And, right)),
        (left, right) => left.or(right),
    }
}

fn type_is(value: Expr, name: &str) -> Expr {
    let call = Expr::Call {
        callee: Box::new(variable("type")),
        args: vec![value],
        id: NodeId::next(),
    };
    binary(call, BinOp::Eq, Expr::string(name))
}

fn lower(parser: &mut Parser, pat: &Pat, root: &str, path: &[Step]) -> Lowered {
    let plain = |cond: Expr| Lowered {
        cond: Some(cond),
        binds: Vec::new(),
    };
    match pat {
        Pat::Any => Lowered {
            cond: None,
            binds: Vec::new(),
        },
        Pat::Bind(name, span) => Lowered {
            cond: None,
            binds: vec![(name.clone(), subject(root, path), *span)],
        },
        Pat::Lit(value, _) => plain(binary(subject(root, path), BinOp::Eq, value.clone())),
        Pat::Range { lo, hi, .. } => {
            let above = binary(subject(root, path), BinOp::Ge, lo.clone());
            let below = binary(subject(root, path), BinOp::Le, hi.clone());
            plain(binary(
                type_is(subject(root, path), "number"),
                BinOp::And,
                binary(above, BinOp::And, below),
            ))
        }
        Pat::Variant {
            enum_name,
            variant,
            args,
        } => lower_variant(
            parser,
            root,
            path,
            enum_name.as_deref(),
            variant,
            args.as_deref(),
        ),
        Pat::Struct { callee, fields } => {
            let mut names = callee.iter();
            let mut class = variable(names.next().map_or("", String::as_str));
            for field in names {
                class = Expr::Member {
                    object: Box::new(class),
                    field: field.clone(),
                    id: NodeId::next(),
                };
            }
            let is_instance = Expr::Call {
                callee: Box::new(Expr::Member {
                    object: Box::new(class),
                    field: "is".to_string(),
                    id: NodeId::next(),
                }),
                args: vec![subject(root, path)],
                id: NodeId::next(),
            };
            let mut out = Lowered {
                cond: Some(is_instance),
                binds: Vec::new(),
            };
            for (name, sub) in fields {
                let mut inner = path.to_vec();
                inner.push(Step::Field(name.clone()));
                let lowered = lower(parser, sub, root, &inner);
                out.cond = and_then(out.cond.take(), lowered.cond);
                out.binds.extend(lowered.binds);
            }
            out
        }
        Pat::Or(alts) => lower_or(parser, alts, root, path),
    }
}

fn lower_variant(
    parser: &mut Parser,
    root: &str,
    path: &[Step],
    enum_name: Option<&str>,
    variant: &str,
    args: Option<&[Pat]>,
) -> Lowered {
    let is_table = type_is(subject(root, path), "table");
    let variant_field = |field: &str| Expr::Member {
        object: Box::new(subject(root, path)),
        field: field.to_string(),
        id: NodeId::next(),
    };
    let check_variant = binary(variant_field("__variant"), BinOp::Eq, Expr::string(variant));
    let mut cond = binary(is_table, BinOp::And, check_variant);
    if let Some(enum_name) = enum_name {
        let check_enum = binary(variant_field("__enum"), BinOp::Eq, Expr::string(enum_name));
        cond = binary(cond, BinOp::And, check_enum);
    }
    let Some(args) = args else {
        // `Config.size` may be a constant in a table instead of a variant, so
        // a value equal to it fits as well.
        let direct = Expr::Member {
            object: Box::new(variable(enum_name.unwrap_or_default())),
            field: variant.to_string(),
            id: NodeId::next(),
        };
        return Lowered {
            cond: Some(binary(
                cond,
                BinOp::Or,
                binary(subject(root, path), BinOp::Eq, direct),
            )),
            binds: Vec::new(),
        };
    };
    let mut out = Lowered {
        cond: Some(cond),
        binds: Vec::new(),
    };
    for (i, arg) in args.iter().enumerate() {
        let mut inner = path.to_vec();
        inner.push(Step::Index(i as i64 + 1));
        let lowered = lower(parser, arg, root, &inner);
        out.cond = and_then(out.cond.take(), lowered.cond);
        out.binds.extend(lowered.binds);
    }
    out
}

/// An or-pattern fits when any alternative does. A name it binds takes its
/// value from the first alternative that fits, which a function picks.
fn lower_or(parser: &mut Parser, alts: &[Pat], root: &str, path: &[Step]) -> Lowered {
    let start = parser.current_loc();
    let mut lowered: Vec<Lowered> = alts
        .iter()
        .map(|alt| lower(parser, alt, root, path))
        .collect();
    // One alternative that fits every value makes the whole pattern do so.
    let cond = lowered
        .iter()
        .map(|alt| alt.cond.clone())
        .collect::<Option<Vec<Expr>>>()
        .and_then(|conds| {
            conds
                .into_iter()
                .reduce(|left, right| binary(left, BinOp::Or, right))
        });

    let names: Vec<(String, Span)> = lowered[0]
        .binds
        .iter()
        .map(|(name, _, span)| (name.clone(), *span))
        .collect();
    let mut binds = Vec::new();
    for (name, span) in names {
        let mut branches: Vec<(Expr, Vec<Stmt>)> = Vec::new();
        for (alt, done) in alts.iter().zip(lowered.iter_mut()) {
            let init = done
                .binds
                .iter()
                .position(|(n, _, _)| *n == name)
                .map(|i| done.binds.swap_remove(i).1)
                .unwrap_or_else(Expr::nil);
            let alt_cond = lower(parser, alt, root, path)
                .cond
                .unwrap_or_else(|| Expr::bool(true));
            branches.push((alt_cond, vec![return_one(init)]));
        }
        let last = branches.pop().map(|(_, body)| body).unwrap_or_default();
        let (first_cond, first_body) = if branches.is_empty() {
            (Expr::bool(true), last.clone())
        } else {
            branches.remove(0)
        };
        let pick = Stmt::if_stmt(first_cond, first_body, branches, Some(last), NodeId::next());
        binds.push((name, call_on_the_spot(parser, vec![pick], start), span));
    }
    Lowered { cond, binds }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn int(n: i64) -> Literal {
        Literal::Int(n.into())
    }

    fn patterns(cases: &str) -> Vec<Pattern> {
        let mut parser = Parser::new(&format!("match v {{\n{cases}\n}}"));
        let (stmts, _) = parser.parse_program().expect("parses");
        let pool = parser.take_match_pool();
        let decl = pool.get_match(stmts[0].node_id()).expect("a match");
        decl.cases.iter().map(|c| c.pattern.clone()).collect()
    }

    fn error(cases: &str) -> String {
        let mut parser = Parser::new(&format!("match v {{\n{cases}\n}}"));
        parser.parse_program().expect_err("should not parse")
    }

    #[test]
    fn or_patterns_hold_every_alternative() {
        assert_eq!(
            patterns("case 1 | 2 | 3: print(1)"),
            [Pattern::Or(vec![
                Pattern::Literal(int(1)),
                Pattern::Literal(int(2)),
                Pattern::Literal(int(3)),
            ])]
        );
        assert_eq!(
            patterns("case 1 + 1 | nil: print(1)"),
            [Pattern::Or(vec![
                Pattern::Computed,
                Pattern::Literal(Literal::Nil)
            ])]
        );
    }

    #[test]
    fn ranges_take_negative_numbers() {
        assert_eq!(
            patterns("case 1..3: print(1)\ncase -5..-1: print(2)\ncase 0.5..2: print(3)"),
            [
                Pattern::Range {
                    lo: int(1),
                    hi: int(3)
                },
                Pattern::Range {
                    lo: int(-5),
                    hi: int(-1)
                },
                Pattern::Range {
                    lo: Literal::Float(0.5),
                    hi: int(2)
                },
            ]
        );
        assert_eq!(patterns("case -1: print(1)"), [Pattern::Literal(int(-1))]);
    }

    #[test]
    fn struct_patterns_nest() {
        let got = patterns("case P { x, y = 1 | 2, inner = Q { z }, .. }: print(1)");
        let Pattern::Struct { name, fields } = &got[0] else {
            panic!("{got:?}");
        };
        assert_eq!(name, "P");
        let names: Vec<&str> = fields.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["x", "y", "inner"]);
        assert_eq!(fields[0].1, Pattern::Binding("x".to_string()));
        assert!(matches!(fields[1].1, Pattern::Or(_)));
        assert!(matches!(fields[2].1, Pattern::Struct { .. }));
    }

    #[test]
    fn alternatives_must_bind_the_same_names() {
        assert!(error("case A(x) | B: print(1)").contains("same names"));
        assert!(error("case A(x) | B(y): print(1)").contains("same names"));
        patterns("case A(x) | B(x): print(x)");
        assert!(error("case P { x, y = x }: print(1)").contains("bound twice"));
    }

    #[test]
    fn bad_ranges_are_rejected() {
        assert!(error("case 3..1: print(1)").contains("empty"));
        assert!(error("case \"a\"..\"b\": print(1)").contains("number literals"));
        assert!(error("case 1..n: print(1)").contains("number literals"));
    }
}
