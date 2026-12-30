//! Expression parsing.

use super::action_helper::ActionHelper;
use super::stmt::{
    call_on_the_spot, call_on_the_spot_with, is_match_expression, parse_body, parse_match_expr,
    parse_param_list, return_one, single_value,
};
use super::types::read_type_annotation;
use super::{Parser, TryScope};
use crate::ast::expr::OPTIONAL_CHAIN_VALUE;
use crate::ast::visitor::returns_through_try;
use crate::ast::*;

pub fn parse_expr(parser: &mut Parser) -> Result<Expr, String> {
    parse_precedence(parser, 0)
}

/// Runs `parse` for a part of a function, where `?` returns from it.
pub(super) fn in_function<T>(
    parser: &mut Parser,
    parse: impl FnOnce(&mut Parser) -> Result<T, String>,
) -> Result<T, String> {
    with_try_scope(parser, TryScope::Function, parse)
}

pub(super) fn with_try_scope<T>(
    parser: &mut Parser,
    scope: TryScope,
    parse: impl FnOnce(&mut Parser) -> Result<T, String>,
) -> Result<T, String> {
    let saved = std::mem::replace(&mut parser.try_scope, scope);
    let res = parse(parser);
    parser.try_scope = saved;
    res
}

/// Parses an expression with `f { ... }` calls allowed again, for the inside
/// of brackets, parentheses and tables, which can't be mistaken for the `{`
/// of a block body.
fn parse_enclosed_expr(parser: &mut Parser) -> Result<Expr, String> {
    let saved = std::mem::replace(&mut parser.no_table_call, false);
    let res = parse_expr(parser);
    parser.no_table_call = saved;
    res
}

/// Parses the expression of a block header (`if cond {`, `while cond {`),
/// where a `{` after it opens the body rather than passing a table.
pub fn parse_header_expr(parser: &mut Parser) -> Result<Expr, String> {
    let saved = std::mem::replace(&mut parser.no_table_call, true);
    let res = parse_expr(parser);
    parser.no_table_call = saved;
    res
}

pub fn parse_precedence(parser: &mut Parser, min_prec: u8) -> Result<Expr, String> {
    let saved_depth = parser.depth;
    let res = parse_precedence_chain(parser, min_prec);
    parser.depth = saved_depth;
    res
}

fn parse_precedence_chain(parser: &mut Parser, min_prec: u8) -> Result<Expr, String> {
    let mut left = parse_prefix(parser)?;

    loop {
        if parser.is_eof() {
            break;
        }

        let Some((op, (l_bp, r_bp))) = peek_binary_op(parser) else {
            break;
        };
        if l_bp < min_prec {
            break;
        }
        parser.pos += 1;
        // Each operator adds a level to the tree; the depth is
        // restored once the whole chain is parsed.
        parser.enter()?;
        let right = parse_precedence(parser, r_bp)?;
        let bin_op = BinOp::parse_str(&op).ok_or_else(|| {
            format!(
                "[line {}] unknown binary operator '{}'",
                parser.peek().line,
                op
            )
        })?;
        let start = parser
            .span_pool
            .get(left.node_id())
            .map(|s| s.start)
            .unwrap_or_else(|| parser.current_loc());
        let bin_expr = Expr::Binary {
            id: NodeId::next(),
            left: Box::new(left),
            op: bin_op,
            right: Box::new(right),
        };
        parser.record_span(bin_expr.node_id(), start);
        left = bin_expr;
    }

    Ok(left)
}

pub fn parse_prefix(parser: &mut Parser) -> Result<Expr, String> {
    parser.enter()?;
    let res = parse_prefix_inner(parser);
    parser.depth -= 1;
    res
}

pub fn parse_prefix_inner(parser: &mut Parser) -> Result<Expr, String> {
    let start = parser.current_loc();
    if parser.check_keyword("function") {
        if !parser
            .tokens
            .get(parser.pos + 1)
            .is_some_and(|t| t.kind == "symbol" && t.value == "(")
        {
            let next_val = parser
                .tokens
                .get(parser.pos + 1)
                .map(|t| t.value.as_str())
                .unwrap_or("eof");
            return Err(format!(
                "[line {}] expected symbol \"(\" after 'function' (unexpected {:?})",
                parser.peek().line,
                next_val
            ));
        }
        let fn_line = parser.peek().line;
        parser.expect_keyword("function")?;
        parser.expect_symbol("(")?;
        let params = in_function(parser, parse_param_list)?;
        let prologue = std::mem::take(&mut parser.prologue);
        if parser.match_symbol(":") {
            read_type_annotation(parser);
        }
        let body_braced = parser.check_symbol("{");
        let body = in_function(parser, |parser| parse_body(parser, None))?;
        if body_braced {
            parser.braced_fn_lines.push(fn_line);
        }
        let body = if prologue.is_empty() {
            body
        } else {
            prologue.into_iter().chain(body).collect()
        };
        let expr = Expr::Function {
            id: NodeId::next(),
            params,
            body,
        };
        parser.record_span(expr.node_id(), start);
        return Ok(expr);
    }

    if parser.check_keyword("if") {
        return parse_if_expr(parser, start);
    }

    if is_match_expression(parser) {
        return parse_match_expr(parser);
    }

    if parser.check_symbol("(") {
        parser.expect_symbol("(")?;
        let inner = parse_enclosed_expr(parser)?;
        parser.expect_symbol(")")?;
        // Parentheses cut a call or `...` down to its first value. A function
        // with a `?` keeps them too: called right here it would otherwise look
        // like the blocks the parser makes for `if` expressions and the like,
        // which are run as part of the function around them, and the `?` would
        // return from that one.
        let returns_early =
            matches!(&inner, Expr::Function { body, .. } if returns_through_try(body));
        let expr = if returns_early
            || matches!(
                inner,
                Expr::Call { .. } | Expr::MethodCall { .. } | Expr::Vararg { .. }
            ) {
            let expr = Expr::Paren {
                id: NodeId::next(),
                expr: Box::new(inner),
            };
            parser.record_span(expr.node_id(), start);
            expr
        } else {
            inner
        };
        return parse_postfix(parser, expr);
    }

    if parser.check_symbol("{") {
        return parse_table(parser);
    }

    let tok = parser.peek();
    let maybe_unary = if matches!(tok.kind, "symbol" | "keyword") {
        ActionHelper::parse_unary_op(&tok.value)
    } else {
        None
    };
    if let Some(op) = maybe_unary {
        let r_bp = ActionHelper::prefix_binding_power(&tok.value).unwrap_or(23);
        parser.pos += 1;
        let inner = parse_precedence(parser, r_bp)?;
        let expr = Expr::Unary {
            id: NodeId::next(),
            op,
            expr: Box::new(inner),
        };
        parser.record_span(expr.node_id(), start);
        return Ok(expr);
    }

    if parser.match_symbol("...") {
        let expr = Expr::Vararg { id: NodeId::next() };
        parser.record_span(expr.node_id(), start);
        return Ok(expr);
    }

    let token = parser.peek().clone();
    match token.kind {
        "name" | "keyword" => {
            parser.pos += 1;
            let expr = match token.value.as_str() {
                "true" => Expr::Literal {
                    id: NodeId::next(),
                    value: Literal::Bool(true),
                },
                "false" => Expr::Literal {
                    id: NodeId::next(),
                    value: Literal::Bool(false),
                },
                "nil" => Expr::Literal {
                    id: NodeId::next(),
                    value: Literal::Nil,
                },
                word if super::is_reserved_name(token.kind, word) => {
                    return Err(super::reserved_word_error(token.line, word));
                }
                _ => Expr::Variable {
                    id: NodeId::next(),
                    name: token.value,
                },
            };
            parser.record_span(expr.node_id(), start);
            parse_postfix(parser, expr)
        }
        "string" => {
            parser.pos += 1;
            let expr = Expr::Literal {
                id: NodeId::next(),
                value: Literal::String(token.value),
            };
            parser.record_span(expr.node_id(), start);
            Ok(expr)
        }
        "interp" => {
            parser.pos += 1;
            let parts = parse_interp_parts(&token.value, parser.try_scope)?;
            let expr = Expr::Interp {
                id: NodeId::next(),
                parts,
            };
            parser.record_span(expr.node_id(), start);
            Ok(expr)
        }
        "number" => {
            parser.pos += 1;
            let lit = Literal::parse_number(&token.value).ok_or_else(|| {
                format!(
                    "[line {}] invalid number literal '{}'",
                    token.line, token.value
                )
            })?;
            let expr = Expr::Literal {
                id: NodeId::next(),
                value: lit,
            };
            parser.record_span(expr.node_id(), start);
            Ok(expr)
        }
        _ => Err(format!(
            "[line {}] unexpected token in expression: {:?}",
            token.line, token.value
        )),
    }
}

/// Whether `expr` is a literal that is always false (`Some(false)`) or true
/// (`Some(true)`) as a condition, so the branch it picks is known up front.
fn constant_condition(expr: &Expr) -> Option<bool> {
    match expr {
        Expr::Literal {
            value: Literal::Bool(b),
            ..
        } => Some(*b),
        Expr::Literal {
            value: Literal::Nil,
            ..
        } => Some(false),
        _ => None,
    }
}

/// Parses `if a then b elseif c then d else e`, which reaches as far right
/// as an expression can. Each branch is one expression and only the branch
/// taken is evaluated. It is lowered to an `if` statement in a function that
/// is called on the spot, unless a literal condition picks the branch.
fn parse_if_expr(parser: &mut Parser, start: SourceLocation) -> Result<Expr, String> {
    let line = parser.peek().line;
    parser.expect_keyword("if")?;
    let mut arms: Vec<(Expr, Expr)> = Vec::new();
    loop {
        let condition = parse_expr(parser)?;
        parser.expect_keyword("then")?;
        let value = parse_expr(parser)?;
        arms.push((condition, value));
        if !parser.match_keyword("elseif") {
            break;
        }
    }
    if !parser.match_keyword("else") {
        return Err(format!(
            "[line {line}] an if-expression needs an 'else' branch (expected 'else', found {:?})",
            parser.peek().value
        ));
    }
    let mut otherwise = parse_expr(parser)?;

    // A literal condition decides its branch now, dropping the ones after it.
    let mut kept: Vec<(Expr, Expr)> = Vec::new();
    for (condition, value) in arms {
        match constant_condition(&condition) {
            Some(true) => {
                otherwise = value;
                break;
            }
            Some(false) => {}
            None => kept.push((condition, value)),
        }
    }
    if kept.is_empty() {
        return Ok(single_value(otherwise));
    }

    let mut branches = kept.into_iter();
    let (first_condition, first_value) = branches.next().expect("kept is not empty");
    let else_ifs = branches
        .map(|(condition, value)| (condition, vec![return_one(value)]))
        .collect();
    let stmt = Stmt::if_stmt(
        first_condition,
        vec![return_one(first_value)],
        else_ifs,
        Some(vec![return_one(otherwise)]),
        NodeId::next(),
    );
    Ok(call_on_the_spot(parser, vec![stmt], start))
}

pub fn parse_postfix(parser: &mut Parser, mut expr: Expr) -> Result<Expr, String> {
    loop {
        let start = parser
            .span_pool
            .get(expr.node_id())
            .map(|s| s.start)
            .unwrap_or_else(|| parser.current_loc());
        if parser.check_symbol("?.") || check_optional_method_call(parser) {
            expr = parse_optional_chain(parser, expr, start)?;
            break;
        } else if parser.check_symbol("?") {
            expr = parse_try(parser, expr, start)?;
            break;
        } else if parser.match_symbol(".") {
            let field = parser.expect_name()?;
            let node = Expr::Member {
                id: NodeId::next(),
                object: Box::new(expr),
                field,
            };
            parser.record_span(node.node_id(), start);
            expr = node;
        } else if parser.match_symbol("(") {
            let args = parse_call_args(parser)?;
            let node = Expr::Call {
                id: NodeId::next(),
                callee: Box::new(expr),
                args,
            };
            parser.record_span(node.node_id(), start);
            expr = node;
        } else if check_method_call(parser) {
            parser.pos += 1;
            let method = parser.expect_name()?;
            parser.expect_symbol("(")?;
            let args = parse_call_args(parser)?;
            let node = Expr::MethodCall {
                id: NodeId::next(),
                object: Box::new(expr),
                method,
                args,
            };
            parser.record_span(node.node_id(), start);
            expr = node;
        } else if parser.check_symbol("{") && !parser.no_table_call {
            // `f { x = 1 }` calls `f` with that table.
            let table = parse_table(parser)?;
            let node = Expr::Call {
                id: NodeId::next(),
                callee: Box::new(expr),
                args: vec![table],
            };
            parser.record_span(node.node_id(), start);
            expr = node;
        } else if parser.match_symbol("[") {
            let field = parse_enclosed_expr(parser)?;
            parser.expect_symbol("]")?;
            let node = Expr::Index {
                id: NodeId::next(),
                object: Box::new(expr),
                index: Box::new(field),
            };
            parser.record_span(node.node_id(), start);
            expr = node;
        } else {
            break;
        }
    }
    Ok(expr)
}

/// `expr?`, which ends the postfix chain: what is done with the value goes
/// after parentheses, `(f()?).name`, because `f()?.name` is an optional chain.
fn parse_try(parser: &mut Parser, expr: Expr, start: SourceLocation) -> Result<Expr, String> {
    let line = parser.peek().line;
    match parser.try_scope {
        TryScope::Function => {}
        TryScope::TopLevel => {
            return Err(format!(
                "[line {line}] '?' returns from a function, so it can only be used inside one"
            ));
        }
        TryScope::StructDefault => {
            return Err(format!(
                "[line {line}] '?' cannot be used in the default value of a struct field"
            ));
        }
        TryScope::DeferBlock => {
            return Err(format!("[line {line}] '?' cannot leave a 'defer' block"));
        }
    }
    parser.expect_symbol("?")?;
    let next = parser.peek();
    if next.kind == "symbol"
        && next.line == line
        && matches!(next.value.as_str(), "." | "[" | "(" | "?" | "?.")
    {
        let hint = if next.value == "[" {
            ", or '?.[' for an optional index"
        } else {
            ""
        };
        return Err(format!(
            "[line {line}] '?' ends an expression, got '{}' after it: write '(value?)' in parentheses to go on{hint}",
            next.value
        ));
    }
    let node = Expr::Try {
        id: NodeId::next(),
        expr: Box::new(single_value(expr)),
    };
    parser.record_span(node.node_id(), start);
    Ok(node)
}

fn check_optional_method_call(parser: &Parser) -> bool {
    // The `:` of `case n if ok(n)?: f()` ends the case.
    if parser.case_colon_pos == Some(parser.pos + 1) {
        return false;
    }
    let tok = |i: usize| parser.tokens.get(parser.pos + i);
    parser.check_symbol("?")
        && tok(1).is_some_and(|t| t.kind == "symbol" && t.value == ":")
        && tok(2).is_some_and(|t| t.kind == "name" || t.kind == "keyword")
        && tok(3).is_some_and(|t| t.kind == "symbol" && t.value == "(")
}

/// `a?.b`, `a?.[k]` and `a?:m(args)`, together with the rest of the chain
/// after them. They desugar to
///
/// ```text
/// (function(__opt)
///     if __opt == nil then return nil end
///     return __opt.b<rest of the chain>
/// end)(a)
/// ```
///
/// so `a` is evaluated once and a nil `a` skips the whole chain.
fn parse_optional_chain(
    parser: &mut Parser,
    base: Expr,
    start: SourceLocation,
) -> Result<Expr, String> {
    let hole = || Expr::Variable {
        id: NodeId::next(),
        name: OPTIONAL_CHAIN_VALUE.to_string(),
    };
    let step = if parser.match_symbol("?.") {
        if parser.match_symbol("[") {
            let index = parse_enclosed_expr(parser)?;
            parser.expect_symbol("]")?;
            Expr::Index {
                id: NodeId::next(),
                object: Box::new(hole()),
                index: Box::new(index),
            }
        } else if parser.check_symbol("(") {
            return Err(format!(
                "[line {}] '?.' must be followed by a field name or '[', not '('",
                parser.peek().line
            ));
        } else {
            let field = parser.expect_name()?;
            Expr::Member {
                id: NodeId::next(),
                object: Box::new(hole()),
                field,
            }
        }
    } else {
        parser.pos += 2;
        let method = parser.expect_name()?;
        parser.expect_symbol("(")?;
        let args = parse_call_args(parser)?;
        Expr::MethodCall {
            id: NodeId::next(),
            object: Box::new(hole()),
            method,
            args,
        }
    };
    parser.record_span(step.node_id(), start);
    let tail = parse_postfix(parser, step)?;
    let guard = Stmt::if_stmt(
        Expr::Binary {
            id: NodeId::next(),
            left: Box::new(hole()),
            op: BinOp::Eq,
            right: Box::new(Expr::nil()),
        },
        vec![Stmt::Return {
            id: NodeId::next(),
            values: vec![Expr::nil()],
        }],
        Vec::new(),
        None,
        NodeId::next(),
    );
    Ok(call_on_the_spot_with(
        parser,
        vec![guard, return_one(tail)],
        start,
        Some((OPTIONAL_CHAIN_VALUE, single_value(base))),
    ))
}

pub fn parse_table(parser: &mut Parser) -> Result<Expr, String> {
    let saved = std::mem::replace(&mut parser.no_table_call, false);
    let res = parse_table_entries(parser);
    parser.no_table_call = saved;
    res
}

fn parse_table_entries(parser: &mut Parser) -> Result<Expr, String> {
    let start = parser.current_loc();
    parser.expect_symbol("{")?;
    let mut entries = Vec::new();
    if !parser.check_symbol("}") {
        loop {
            if (parser.peek().kind == "name" || parser.peek().kind == "keyword")
                && parser
                    .tokens
                    .get(parser.pos + 1)
                    .is_some_and(|next| next.kind == "symbol" && next.value == "=")
            {
                let key = parser.expect_name()?;
                parser.expect_symbol("=")?;
                let value = parse_expr(parser)?;
                entries.push(TableEntry {
                    key: Some(key),
                    computed: None,
                    value,
                });
            } else if parser.check_symbol("[")
                && parser
                    .tokens
                    .get(parser.pos + 1)
                    .is_some_and(|next| next.kind == "string")
                && parser
                    .tokens
                    .get(parser.pos + 2)
                    .is_some_and(|next| next.kind == "symbol" && next.value == "]")
            {
                parser.expect_symbol("[")?;
                let key = parser.advance_token().value;
                parser.expect_symbol("]")?;
                parser.expect_symbol("=")?;
                let value = parse_expr(parser)?;
                entries.push(TableEntry {
                    key: Some(key),
                    computed: None,
                    value,
                });
            } else if parser.match_symbol("[") {
                let key = parse_expr(parser)?;
                parser.expect_symbol("]")?;
                parser.expect_symbol("=")?;
                let value = parse_expr(parser)?;
                entries.push(TableEntry {
                    key: None,
                    computed: Some(Box::new(key)),
                    value,
                });
            } else {
                let value = parse_expr(parser)?;
                entries.push(TableEntry::positional(value));
            }

            // Entries are separated by `,` or `;`, and one may trail.
            if !(parser.match_symbol(",") || parser.match_symbol(";")) || parser.check_symbol("}") {
                break;
            }
        }
    }
    parser.expect_symbol("}")?;
    let expr = Expr::Table {
        id: NodeId::next(),
        entries,
    };
    parser.record_span(expr.node_id(), start);
    Ok(expr)
}

pub fn parse_call_args(parser: &mut Parser) -> Result<Vec<Expr>, String> {
    let mut args = Vec::new();
    if !parser.check_symbol(")") {
        loop {
            args.push(parse_enclosed_expr(parser)?);
            if !parser.match_symbol(",") {
                break;
            }
        }
    }
    parser.expect_symbol(")")?;
    Ok(args)
}

pub fn peek_binary_op(parser: &Parser) -> Option<(String, (u8, u8))> {
    if parser.peek().kind != "symbol" && parser.peek().kind != "keyword" {
        return None;
    }

    let value = parser.peek().value.clone();
    let bp = ActionHelper::infix_binding_power(&value)?;
    Some((value, bp))
}

/// Whether a method call `:m(` starts here. The method may be named by a
/// keyword (`obj:end()`), as a field may.
pub fn check_method_call(parser: &Parser) -> bool {
    if parser.case_colon_pos == Some(parser.pos) {
        return false;
    }
    parser.check_symbol(":")
        && parser
            .tokens
            .get(parser.pos + 1)
            .is_some_and(|t| t.kind == "name" || t.kind == "keyword")
        && parser
            .tokens
            .get(parser.pos + 2)
            .is_some_and(|t| t.kind == "symbol" && t.value == "(")
}

pub(super) fn parse_interp_parts(
    value: &str,
    try_scope: TryScope,
) -> Result<Vec<InterpPart>, String> {
    // The tokenizer encodes the parts as `L<len>:<text>` and `E<len>:<source>`.
    let malformed = || "syntax error: malformed interpolated string".to_string();
    let mut parts = Vec::new();
    let mut rest = value;
    while !rest.is_empty() {
        let tag = rest.as_bytes()[0];
        let colon = rest.find(':').ok_or_else(malformed)?;
        let len: usize = rest[1..colon].parse().map_err(|_| malformed())?;
        let text = rest.get(colon + 1..colon + 1 + len).ok_or_else(malformed)?;
        rest = &rest[colon + 1 + len..];
        if tag == b'L' {
            parts.push(InterpPart::Literal(text.to_string()));
            continue;
        }
        let expression = text;
        if expression.trim().is_empty() {
            return Err("syntax error: empty expression in interpolated string".to_string());
        }
        // `if` and `match` start statements, so an expression that begins
        // with one is parsed in parentheses.
        let first_word = expression
            .trim_start()
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .next()
            .unwrap_or("");
        let wrapped;
        let source = if matches!(first_word, "if" | "match") {
            wrapped = format!("({expression})");
            wrapped.as_str()
        } else {
            expression
        };
        let mut inner_parser = Parser::new(source);
        inner_parser.try_scope = try_scope;
        let (statements, _pool) = inner_parser.parse_program()?;
        if statements.len() != 1 {
            return Err(format!(
                "syntax error: string interpolation must contain exactly one expression: {:?}",
                expression
            ));
        }
        match statements
            .into_iter()
            .next()
            .expect("checked above: exactly one statement")
        {
            Stmt::Expr { expr, .. } => {
                parts.push(InterpPart::Expr(expr));
            }
            _ => {
                return Err(format!(
                    "syntax error: string interpolation must contain an expression: {:?}",
                    expression
                ));
            }
        }
    }
    Ok(parts)
}
