//! Statement parsing.

use super::action_helper::ActionHelper;
use super::case_pattern::parse_pattern_test;
use super::expr::{in_function, parse_expr, parse_header_expr, with_try_scope};
use super::tokenizer::WordEngine;
use super::types::{read_alias_type, read_field_type, read_type_annotation};
use super::{BlockMark, Parser, TryScope, is_reserved_name, reserved_word_error};
use crate::ast::expr::OPTIONAL_CHAIN_VALUE;
use crate::ast::visitor::returns_through_try;
use crate::ast::*;

/// The hidden local that holds `a?.b` in `defer a?.b:m()`.
const DEFER_RECEIVER: &str = "__defer_self";

pub fn parse_statement(parser: &mut Parser) -> Result<Stmt, String> {
    let start = parser.current_loc();
    let attrs = parse_leading_attributes(parser)?;
    if !attrs.is_empty()
        && (parser.is_eof()
            || parser.check_keyword("end")
            || parser.check_symbol("}")
            || parser.check_keyword("else")
            || parser.check_keyword("elseif")
            || parser.check_keyword("until")
            || parser.check_word("case")
            || (parser.check_word("default")
                && parser
                    .tokens
                    .get(parser.pos + 1)
                    .is_some_and(|t| t.value == ":")))
    {
        return Err(format!(
            "[line {}] attribute must be followed by a statement or declaration",
            parser.peek().line
        ));
    }
    parser.enter()?;
    // A block body inside a header (`if f(function() ... end) {`) is a fresh
    // context: `f { ... }` calls again.
    let table_calls_off = std::mem::replace(&mut parser.no_table_call, false);
    let stmt = parse_statement_inner(parser);
    parser.no_table_call = table_calls_off;
    parser.depth -= 1;
    let stmt = stmt?;
    parser.record_span(stmt.node_id(), start);
    if !attrs.is_empty() {
        // The statements a declaration expanded into carry its attributes.
        for extra in &parser.pending {
            parser.attribute_pool.insert(extra.node_id(), attrs.clone());
        }
        parser.attribute_pool.insert(stmt.node_id(), attrs);
    }
    Ok(stmt)
}

/// Adds a parsed statement to `out`, followed by the statements it expanded
/// into (see `Parser::pending`).
fn push_stmt(parser: &mut Parser, stmt: Stmt, out: &mut Vec<Stmt>) {
    out.push(stmt);
    out.append(&mut parser.pending);
}

fn has_leading_attribute(parser: &Parser) -> bool {
    if parser.check_symbol("@") || parser.check_symbol("[") {
        return true;
    }
    parser.check_symbol("#")
        && parser
            .tokens
            .get(parser.pos + 1)
            .is_some_and(|tok| tok.kind == "symbol" && tok.value == "[")
}

fn parse_leading_attributes(parser: &mut Parser) -> Result<Vec<Attribute>, String> {
    let mut attrs = Vec::new();
    while has_leading_attribute(parser) {
        if parser.match_symbol("@") {
            if parser.match_symbol("[") {
                parse_bracketed_attribute_group(parser, &mut attrs)?;
            } else {
                attrs.push(parse_single_attribute(parser)?);
            }
        } else if parser.match_symbol("#") {
            parser.expect_symbol("[")?;
            parse_bracketed_attribute_group(parser, &mut attrs)?;
        } else if parser.match_symbol("[") {
            parse_bracketed_attribute_group(parser, &mut attrs)?;
        }
    }
    Ok(attrs)
}

fn parse_bracketed_attribute_group(
    parser: &mut Parser,
    out: &mut Vec<Attribute>,
) -> Result<(), String> {
    if !parser.check_symbol("]") {
        loop {
            out.push(parse_single_attribute(parser)?);
            if !parser.match_symbol(",") || parser.check_symbol("]") {
                break;
            }
        }
    }
    parser.expect_symbol("]")?;
    Ok(())
}

fn parse_single_attribute(parser: &mut Parser) -> Result<Attribute, String> {
    let start = parser.current_loc();
    let mut name = parser.expect_name()?;
    while parser.match_symbol(".") {
        name.push('.');
        name.push_str(&parser.expect_name()?);
    }
    let args = if parser.match_symbol("(") {
        parse_attribute_args(parser)?
    } else {
        Vec::new()
    };
    let end = parser.current_loc();
    Ok(Attribute::new(name, args, Span::new(start, end)))
}

fn parse_attribute_args(parser: &mut Parser) -> Result<Vec<AttributeArg>, String> {
    let mut args = Vec::new();
    if !parser.check_symbol(")") {
        loop {
            let arg = if (parser.peek().kind == "name" || parser.peek().kind == "keyword")
                && parser
                    .tokens
                    .get(parser.pos + 1)
                    .is_some_and(|t| t.kind == "symbol" && t.value == "=")
            {
                let key = parser.expect_name()?;
                parser.expect_symbol("=")?;
                let value = parse_attribute_literal(parser)?;
                AttributeArg::Named { key, value }
            } else if matches!(parser.peek().kind, "string" | "number")
                || parser.check_keyword("true")
                || parser.check_keyword("false")
                || parser.check_keyword("nil")
            {
                AttributeArg::Literal(parse_attribute_literal(parser)?)
            } else {
                AttributeArg::Ident(parser.expect_name()?)
            };
            args.push(arg);
            if !parser.match_symbol(",") || parser.check_symbol(")") {
                break;
            }
        }
    }
    parser.expect_symbol(")")?;
    Ok(args)
}

fn parse_attribute_literal(parser: &mut Parser) -> Result<Literal, String> {
    let tok = parser.peek().clone();
    match tok.kind {
        "string" => {
            parser.pos += 1;
            Ok(Literal::String(tok.value))
        }
        "number" => {
            parser.pos += 1;
            Literal::parse_number(&tok.value).ok_or_else(|| {
                format!(
                    "[line {}] invalid number literal '{}' in attribute",
                    tok.line, tok.value
                )
            })
        }
        "keyword" if tok.value == "true" => {
            parser.pos += 1;
            Ok(Literal::Bool(true))
        }
        "keyword" if tok.value == "false" => {
            parser.pos += 1;
            Ok(Literal::Bool(false))
        }
        "keyword" if tok.value == "nil" => {
            parser.pos += 1;
            Ok(Literal::Nil)
        }
        _ => Err(format!(
            "[line {}] expected literal in attribute, got {:?}",
            tok.line, tok.value
        )),
    }
}

fn is_enum_statement(parser: &Parser) -> bool {
    if !parser.check_word("enum") {
        return false;
    }
    let Some(t1) = parser.tokens.get(parser.pos + 1) else {
        return false;
    };
    if t1.kind != "name" {
        return false;
    }
    if let Some(t2) = parser.tokens.get(parser.pos + 2) {
        if t2.kind == "symbol"
            && (t2.value == "="
                || t2.value == ","
                || t2.value == "("
                || t2.value == "."
                || t2.value == "["
                || t2.value == ":"
                || t2.value == "++"
                || t2.value == "--")
        {
            return false;
        }
        if t2.kind == "symbol"
            && (ActionHelper::compound_assign_binop(&t2.value).is_some() || t2.value == "??=")
        {
            return false;
        }
    }
    true
}

fn is_match_statement(parser: &Parser) -> bool {
    if !parser.check_word("match") {
        return false;
    }
    let Some(t1) = parser.tokens.get(parser.pos + 1) else {
        return false;
    };
    if t1.kind == "symbol" {
        if matches!(t1.value.as_str(), "=" | "," | "." | "[" | ":" | "++" | "--") {
            return false;
        }
        if ActionHelper::compound_assign_binop(&t1.value).is_some() || t1.value == "??=" {
            return false;
        }
        if t1.value == "(" {
            let mut depth = 1;
            let mut i = parser.pos + 2;
            while i < parser.tokens.len() && depth > 0 {
                let tok = &parser.tokens[i];
                if tok.kind == "symbol" {
                    if tok.value == "(" {
                        depth += 1;
                    } else if tok.value == ")" {
                        depth -= 1;
                    }
                }
                i += 1;
            }
            if depth == 0 && i < parser.tokens.len() {
                let after = &parser.tokens[i];
                return ((after.kind == "name" || after.kind == "keyword")
                    && matches!(after.value.as_str(), "case" | "default" | "end"))
                    || (after.kind == "symbol" && after.value == "{");
            }
            return false;
        }
    }
    true
}

/// Where a `type Name =` or `export type Name =` declaration starts: whether
/// it is exported and how many tokens come before `type`. `type` and `export`
/// stay ordinary names everywhere else (`type(x)`, `local type = 1`);
/// `export` is reserved for future use as a variable name, though.
fn type_decl_start(parser: &Parser) -> Option<(bool, usize)> {
    let tok = |i: usize| parser.tokens.get(parser.pos + i);
    let is_word = |t: Option<&crate::lexer::Token>, w: &str| {
        t.is_some_and(|t| (t.kind == "keyword" || t.kind == "name") && t.value == w)
    };
    let (exported, at) = if is_word(tok(0), "export") && is_word(tok(1), "type") {
        (true, 1)
    } else if is_word(tok(0), "type") {
        (false, 0)
    } else {
        return None;
    };
    let named = tok(at + 1).is_some_and(|t| t.kind == "name");
    let opens =
        tok(at + 2).is_some_and(|t| t.kind == "symbol" && matches!(t.value.as_str(), "=" | "<"));
    (named && opens).then_some((exported, at))
}

fn parse_type_alias(parser: &mut Parser, exported: bool, at: usize) -> Result<Stmt, String> {
    let line = parser.peek().line;
    if exported && !parser.top_level_stmt {
        return Err(format!(
            "[line {}] 'export type' is only allowed at the top level of a file",
            line
        ));
    }
    parser.pos += at + 1;
    let name_tok = parser.advance_token();
    let name_span = Span::new(
        SourceLocation::new(name_tok.line as u32, name_tok.col as u32),
        SourceLocation::new(
            name_tok.line as u32,
            (name_tok.col + name_tok.value.chars().count()) as u32,
        ),
    );
    if parser.check_symbol("<") {
        return Err(format!(
            "[line {}] generic type aliases are not supported: '{}' cannot take type parameters",
            name_tok.line, name_tok.value
        ));
    }
    parser.expect_symbol("=")?;
    let ty = read_alias_type(parser);
    if ty.is_empty() {
        return Err(format!(
            "[line {}] expected a type after '=' in the declaration of '{}'",
            name_tok.line, name_tok.value
        ));
    }
    Ok(Stmt::TypeAlias {
        name: name_tok.value,
        exported,
        ty,
        name_span,
        id: NodeId::next(),
    })
}

pub fn parse_statement_inner(parser: &mut Parser) -> Result<Stmt, String> {
    // Only the statement the program loop just started is top level.
    let top_level = std::mem::take(&mut parser.top_level_stmt);
    if let Some((exported, at)) = type_decl_start(parser) {
        parser.top_level_stmt = top_level;
        return parse_type_alias(parser, exported, at);
    }
    if let Some((exported, at)) = struct_decl_start(parser) {
        parser.top_level_stmt = top_level;
        return parse_struct(parser, exported, at);
    }
    if is_enum_statement(parser) {
        return parse_enum(parser, false);
    }
    // `export enum`: `export` is no declaration unless `enum Name`
    // follows it.
    if parser.check_word("export") {
        parser.pos += 1;
        if is_enum_statement(parser) {
            if !top_level {
                return Err(format!(
                    "[line {}] 'export enum' is only allowed at the top level of a file",
                    parser.peek().line
                ));
            }
            return parse_enum(parser, true);
        }
        parser.pos -= 1;
    }
    if is_match_statement(parser) {
        return parse_match(parser);
    }
    if parser.check_keyword("do") {
        return parse_do(parser);
    }
    if parser.check_keyword("local")
        || parser.check_keyword("const")
        || parser.check_keyword("global")
    {
        return parse_binding(parser);
    }
    if parser.check_keyword("function") {
        return parse_function(parser, false, false);
    }
    if parser.check_keyword("if") {
        return parse_if(parser);
    }
    if parser.check_keyword("for") {
        return parse_for(parser);
    }
    if parser.check_keyword("while") {
        return parse_while(parser);
    }
    if parser.check_keyword("repeat") {
        return parse_repeat(parser);
    }
    if parser.check_keyword("return") {
        return parse_return(parser);
    }
    if parser.check_keyword("defer") {
        return parse_defer(parser);
    }
    if parser.check_keyword("break") {
        parser.pos += 1;
        return Ok(Stmt::Break { id: NodeId::next() });
    }
    if parser.check_keyword("continue") {
        parser.pos += 1;
        return Ok(Stmt::Continue { id: NodeId::next() });
    }

    parse_expr_or_assign(parser)
}

#[inline(never)]
fn parse_return(parser: &mut Parser) -> Result<Stmt, String> {
    parser.pos += 1;
    let is_case_clause = parser.check_word("case");
    let is_default_clause = parser.check_word("default")
        && parser
            .tokens
            .get(parser.pos + 1)
            .is_some_and(|t| t.value == ":");

    let expr = if !parser.is_eof()
        && !parser.check_keyword("end")
        && !parser.check_symbol("}")
        && !parser.check_keyword("else")
        && !parser.check_keyword("elseif")
        && !parser.check_keyword("until")
        && !is_case_clause
        && !is_default_clause
    {
        let mut values = vec![parse_expr(parser)?];
        while parser.match_symbol(",") {
            values.push(parse_expr(parser)?);
        }
        values
    } else {
        Vec::new()
    };
    Ok(Stmt::Return {
        id: NodeId::next(),
        values: expr,
    })
}

/// `defer f(...)`, `defer do ... end` or `defer { ... }`.
#[inline(never)]
fn parse_defer(parser: &mut Parser) -> Result<Stmt, String> {
    let line = parser.peek().line;
    parser.expect_keyword("defer")?;
    let start = parser.current_loc();
    let is_block = parser.check_keyword("do") || parser.check_symbol("{");
    let (call, prepared) = if is_block {
        // `do {` is a block too, as it is without the `defer`.
        let braces_follow = parser.check_keyword("do")
            && parser
                .tokens
                .get(parser.pos + 1)
                .is_some_and(|t| t.kind == "symbol" && t.value == "{");
        parser.pos += usize::from(braces_follow);
        let body = with_try_scope(parser, TryScope::DeferBlock, |parser| {
            parse_body(parser, (!braces_follow).then_some("do"))
        })?;
        if let Some(err) = leaves_defer(parser, &body, line) {
            if !parser.recovering {
                return Err(err);
            }
            parser.record_error_msg(&err);
        }
        (call_on_the_spot(parser, body, start), false)
    } else {
        // Both start an expression that is lowered to a call, which is not
        // the call the source shows.
        let is_value = parser.check_keyword("if") || is_match_expression(parser);
        let expr = parse_expr(parser)?;
        let is_call = matches!(expr, Expr::Call { .. } | Expr::MethodCall { .. });
        let deferred = if is_value || !is_call {
            None
        } else if is_optional_chain(&expr) {
            // What the chain skips for nil is prepared in a function of its
            // own, which a `?` would return from.
            if let Expr::Call { callee, .. } = &expr
                && let Expr::Function { body, .. } = callee.as_ref()
                && returns_through_try(body)
            {
                return Err(format!(
                    "[line {line}] '?' cannot be used inside a deferred optional chain: put its value in a local first"
                ));
            }
            prepare_optional_call(expr).map(|call| (call, true))
        } else {
            Some((expr, false))
        };
        deferred.ok_or_else(|| {
            format!("[line {line}] 'defer' must be followed by a function call or 'do ... end'")
        })?
    };
    Ok(Stmt::Defer {
        id: NodeId::next(),
        call,
        prepared,
    })
}

/// The first statement of a `defer` block that would leave it. The block
/// runs while something else already leaves the code around it, so it can
/// only be left through its end.
struct LeavesDefer {
    loops: usize,
    found: Option<(&'static str, NodeId)>,
}

impl AstVisitor for LeavesDefer {
    fn visit_stmt(&mut self, stmt: &Stmt) {
        if self.found.is_some() {
            return;
        }
        match stmt {
            Stmt::Return { id, .. } => self.found = Some(("return", *id)),
            Stmt::Break { id } if self.loops == 0 => self.found = Some(("break", *id)),
            Stmt::Continue { id } if self.loops == 0 => self.found = Some(("continue", *id)),
            Stmt::Function { .. } => {}
            Stmt::While { .. }
            | Stmt::Repeat { .. }
            | Stmt::For { .. }
            | Stmt::NumericFor { .. } => {
                self.loops += 1;
                walk_stmt(self, stmt);
                self.loops -= 1;
            }
            _ => walk_stmt(self, stmt),
        }
    }

    // Statements in an expression belong to a function in it.
    fn visit_expr(&mut self, _expr: &Expr) {}
}

fn leaves_defer(parser: &Parser, body: &[Stmt], defer_line: usize) -> Option<String> {
    let mut probe = LeavesDefer {
        loops: 0,
        found: None,
    };
    for stmt in body {
        probe.visit_stmt(stmt);
    }
    let (word, id) = probe.found?;
    let line = parser
        .span_pool
        .get(id)
        .map_or(defer_line, |span| span.start.line as usize);
    Some(format!(
        "[line {line}] '{word}' cannot leave a 'defer' block"
    ))
}

/// Whether `expr` is what `parse_optional_chain` makes of `a?.b`.
fn is_optional_chain(expr: &Expr) -> bool {
    matches!(expr, Expr::Call { callee, .. }
        if matches!(callee.as_ref(), Expr::Function { params, .. }
            if params.first().is_some_and(|p| p.name == OPTIONAL_CHAIN_VALUE)))
}

/// Turns `a?.b(x)`, which is
///
/// ```text
/// (function(__opt)
///     if __opt == nil then return nil end
///     return __opt.b(x)
/// end)(a)
/// ```
///
/// into a call that evaluates the same parts but returns `__opt.b, x` for
/// `defer` to call later, or a function that does nothing for a nil `a`.
/// Returns `None` when the chain does not end in a call.
fn prepare_optional_call(chain: Expr) -> Option<Expr> {
    let Expr::Call { callee, args, id } = chain else {
        return None;
    };
    let Expr::Function {
        params,
        mut body,
        id: function_id,
    } = *callee
    else {
        return None;
    };
    let Some(Stmt::Return { mut values, .. }) = body.pop() else {
        return None;
    };
    let tail = match values.pop()? {
        Expr::Paren { expr, .. } => *expr,
        other => other,
    };
    let returned = if is_optional_chain(&tail) {
        vec![prepare_optional_call(tail)?]
    } else {
        match tail {
            Expr::Call { callee, args, .. } => {
                let mut values = vec![single_value(*callee)];
                values.extend(args);
                values
            }
            Expr::MethodCall {
                object,
                method,
                args,
                ..
            } => {
                let receiver = || Expr::Variable {
                    id: NodeId::next(),
                    name: DEFER_RECEIVER.to_string(),
                };
                body.push(Stmt::Local {
                    id: NodeId::next(),
                    name: DEFER_RECEIVER.to_string(),
                    is_const: false,
                    is_global: false,
                    type_name: None,
                    initializer: Some(*object),
                });
                let mut values = vec![
                    Expr::Member {
                        id: NodeId::next(),
                        object: Box::new(receiver()),
                        field: method,
                    },
                    receiver(),
                ];
                values.extend(args);
                values
            }
            _ => return None,
        }
    };
    if let Some(Stmt::If { data, .. }) = body.first_mut() {
        data.then_branch = vec![Stmt::Return {
            id: NodeId::next(),
            values: vec![Expr::Function {
                id: NodeId::next(),
                params: Vec::new(),
                body: Vec::new(),
            }],
        }];
    }
    body.push(Stmt::Return {
        id: NodeId::next(),
        values: returned,
    });
    Some(Expr::Call {
        id,
        callee: Box::new(Expr::Function {
            id: function_id,
            params,
            body,
        }),
        args,
    })
}

#[inline(never)]
fn parse_expr_or_assign(parser: &mut Parser) -> Result<Stmt, String> {
    let expr = parse_expr(parser)?;
    if parser.match_symbol("++") {
        let target = AssignTarget::from_expr(expr)?;
        return Ok(Stmt::Increment {
            id: NodeId::next(),
            target,
            amount: 1,
        });
    }
    if parser.match_symbol("--") {
        let target = AssignTarget::from_expr(expr)?;
        return Ok(Stmt::Increment {
            id: NodeId::next(),
            target,
            amount: -1,
        });
    }
    if parser.match_symbol("=") {
        let target = AssignTarget::from_expr(expr)?;
        let value = parse_expr(parser)?;
        return Ok(Stmt::Assign {
            id: NodeId::next(),
            target,
            value,
            is_const: false,
        });
    }
    if parser.check_symbol(",") {
        let mut targets = vec![AssignTarget::from_expr(expr)?];
        while parser.match_symbol(",") {
            let next_expr = parse_expr(parser)?;
            targets.push(AssignTarget::from_expr(next_expr)?);
        }
        parser.expect_symbol("=")?;
        let mut values = vec![parse_expr(parser)?];
        while parser.match_symbol(",") {
            values.push(parse_expr(parser)?);
        }
        return Ok(Stmt::AssignMany {
            id: NodeId::next(),
            targets,
            values,
        });
    }
    if let Some(op) = match_compound_assignment(parser) {
        let right = parse_expr(parser)?;
        let bin_op = BinOp::parse_str(&op).ok_or_else(|| {
            format!(
                "[line {}] unknown compound operator '{}'",
                parser.peek().line,
                op
            )
        })?;
        let bin_start = parser
            .span_pool
            .get(expr.node_id())
            .map(|s| s.start)
            .unwrap_or_else(|| parser.current_loc());
        return build_compound_assign(parser, expr, bin_op, right, bin_start);
    }
    Ok(Stmt::Expr {
        id: NodeId::next(),
        expr,
    })
}

/// `target op= value`. The target is both read and written, so its object
/// and index expressions are evaluated once: anything but a plain name or a
/// literal is first read into a hidden local inside a scope of its own.
///
/// ```text
/// do
///     local __compound_N = obj()
///     local __compound_M = key()
///     __compound_N[__compound_M] = __compound_N[__compound_M] op value
/// end
/// ```
fn build_compound_assign(
    parser: &mut Parser,
    target: Expr,
    op: BinOp,
    right: Expr,
    start: SourceLocation,
) -> Result<Stmt, String> {
    let mut prelude: Vec<Stmt> = Vec::new();
    // Returns a reusable operand for `e`, hoisting it into a hidden local
    // unless evaluating it twice is harmless.
    let mut hoist = |parser: &mut Parser, e: Box<Expr>| -> Box<Expr> {
        if matches!(*e, Expr::Variable { .. } | Expr::Literal { .. }) {
            return e;
        }
        let local_id = NodeId::next();
        let name = format!("__compound_{}", local_id.0);
        parser.record_span(local_id, start);
        prelude.push(Stmt::Local {
            name: name.clone(),
            is_const: false,
            is_global: false,
            type_name: None,
            initializer: Some(*e),
            id: local_id,
        });
        Box::new(Expr::Variable {
            name,
            id: NodeId::next(),
        })
    };
    let (assign_target, read) = match target {
        Expr::Variable { name, id } => (
            AssignTarget::Variable(name.clone()),
            Expr::Variable { name, id },
        ),
        Expr::Member { object, field, .. } => {
            let object = hoist(parser, object);
            (
                AssignTarget::Member {
                    object: object.clone(),
                    field: field.clone(),
                },
                Expr::Member {
                    object,
                    field,
                    id: NodeId::next(),
                },
            )
        }
        Expr::Index { object, index, .. } => {
            let object = hoist(parser, object);
            let index = hoist(parser, index);
            (
                AssignTarget::Index {
                    object: object.clone(),
                    index: index.clone(),
                },
                Expr::Index {
                    object,
                    index,
                    id: NodeId::next(),
                },
            )
        }
        // Not a target: let `AssignTarget` word the error, which differs for
        // an optional chain.
        other => {
            return Err(AssignTarget::from_expr(other)
                .err()
                .unwrap_or_else(|| "invalid assignment target".to_string()));
        }
    };
    let bin_expr = Expr::Binary {
        id: NodeId::next(),
        left: Box::new(read),
        op,
        right: Box::new(right),
    };
    parser.record_span(bin_expr.node_id(), start);
    let assign = Stmt::Assign {
        id: NodeId::next(),
        target: assign_target,
        value: bin_expr,
        is_const: false,
    };
    if prelude.is_empty() {
        return Ok(assign);
    }
    prelude.push(assign);
    Ok(Stmt::if_stmt(
        Expr::bool(true),
        prelude,
        Vec::new(),
        None,
        NodeId::next(),
    ))
}

pub fn parse_binding(parser: &mut Parser) -> Result<Stmt, String> {
    let start = parser.current_loc();
    let mut is_const = false;
    let mut is_global = false;
    while parser.check_keyword("local")
        || parser.check_keyword("const")
        || parser.check_keyword("global")
    {
        is_const |= parser.check_keyword("const");
        is_global |= parser.check_keyword("global");
        parser.pos += 1;
    }

    if parser.check_keyword("function") {
        return parse_function(parser, is_const, is_global);
    }

    if parser.check_symbol("{") {
        return parse_destructure(parser, is_const, is_global, start);
    }

    let mut name = parser.expect_binding_name()?;
    while parser.match_symbol(".") {
        name.push('.');
        name.push_str(&parser.expect_name()?);
    }
    if name.contains('.') {
        parser.expect_symbol("=")?;
        let mut target = Expr::Variable {
            id: NodeId::next(),
            name: name
                .split('.')
                .next()
                .expect("split yields at least one piece")
                .to_string(),
        };
        for field in name.split('.').skip(1) {
            target = Expr::Member {
                id: NodeId::next(),
                object: Box::new(target),
                field: field.to_string(),
            };
        }
        let assign_target = AssignTarget::from_expr(target)?;
        return Ok(Stmt::Assign {
            id: NodeId::next(),
            target: assign_target,
            value: parse_expr(parser)?,
            is_const,
        });
    }
    if parser.check_symbol(",") {
        let mut names = vec![name];
        while parser.match_symbol(",") {
            names.push(parser.expect_binding_name()?);
        }
        let mut initializers = Vec::new();
        if parser.match_symbol("=") {
            initializers.push(parse_expr(parser)?);
            while parser.match_symbol(",") {
                initializers.push(parse_expr(parser)?);
            }
        }
        return Ok(Stmt::LocalMany {
            id: NodeId::next(),
            names,
            is_const,
            is_global,
            initializers,
        });
    }
    let type_name = if parser.match_symbol(":") {
        Some(read_type_annotation(parser))
    } else {
        None
    };

    let initializer = if parser.match_symbol("=") {
        Some(parse_expr(parser)?)
    } else {
        None
    };

    Ok(Stmt::Local {
        id: NodeId::next(),
        name,
        is_const,
        is_global,
        type_name,
        initializer,
    })
}

/// One name of a destructuring pattern.
struct DestructuredName {
    /// The field read from the table.
    field: String,
    /// The local that receives it (`field`, or the name after `as`).
    name: String,
    /// Where `name` is written.
    at: SourceLocation,
    type_name: Option<String>,
    default: Option<Expr>,
}

/// A destructuring pattern `{ a, b as c, d: number, e = 1 }`, with the line
/// it starts on.
fn parse_pattern(parser: &mut Parser) -> Result<(Vec<DestructuredName>, usize), String> {
    let line = parser.peek().line;
    parser.expect_symbol("{")?;
    let mut names: Vec<DestructuredName> = Vec::new();
    while !parser.check_symbol("}") {
        if parser.check_symbol("{") || parser.check_symbol("[") {
            return Err(format!(
                "[line {}] nested destructuring patterns are not supported: bind the field to a name, then destructure that",
                parser.peek().line
            ));
        }
        let field_at = parser.current_loc();
        let field = parser.expect_name()?;
        let renamed = parser.check_word("as")
            && parser
                .tokens
                .get(parser.pos + 1)
                .is_some_and(|t| t.kind == "name" || t.kind == "keyword");
        let (name, at) = if renamed {
            parser.pos += 1;
            let at = parser.current_loc();
            (parser.expect_binding_name()?, at)
        } else {
            // The field's name becomes the local's: a reserved word needs
            // `as` (`{ end as finish }`).
            if is_reserved_name(WordEngine::classify_word(&field), &field) {
                return Err(reserved_word_error(parser.peek().line, &field));
            }
            (field.clone(), field_at)
        };
        if names.iter().any(|n| n.name == name) {
            return Err(format!(
                "[line {}] '{}' is declared twice in the destructuring pattern",
                parser.peek().line,
                name
            ));
        }
        let type_name = if parser.match_symbol(":") {
            Some(read_type_annotation(parser))
        } else {
            None
        };
        let default = if parser.match_symbol("=") {
            Some(parse_expr(parser)?)
        } else {
            None
        };
        names.push(DestructuredName {
            field,
            name,
            at,
            type_name,
            default,
        });
        if !parser.match_symbol(",") {
            break;
        }
    }
    parser.expect_symbol("}")?;
    if names.is_empty() {
        return Err(format!(
            "[line {}] a destructuring pattern needs at least one name",
            line
        ));
    }
    Ok((names, line))
}

/// The `nil` check and one local per name that follow the hidden local
/// `hidden` (a hidden local or parameter holding the value).
fn expand_pattern(
    parser: &mut Parser,
    hidden: &str,
    names: Vec<DestructuredName>,
    line: usize,
    start: SourceLocation,
    is_const: bool,
    is_global: bool,
) -> Vec<Stmt> {
    let hidden_var = || Expr::Variable {
        name: hidden.to_string(),
        id: NodeId::next(),
    };
    let mut rest = Vec::with_capacity(names.len() + 1);

    // The `nil` check reports the line of the declaration.
    let is_nil = Expr::Binary {
        left: Box::new(hidden_var()),
        op: crate::ast::op::BinOp::Eq,
        right: Box::new(Expr::nil()),
        id: NodeId::next(),
    };
    let fail = Stmt::Expr {
        expr: Expr::Call {
            callee: Box::new(Expr::Variable {
                name: "error".to_string(),
                id: NodeId::next(),
            }),
            args: vec![Expr::string(format!(
                "cannot destructure nil (line {})",
                line
            ))],
            id: NodeId::next(),
        },
        id: NodeId::next(),
    };
    let check = Stmt::if_stmt(is_nil, vec![fail], Vec::new(), None, NodeId::next());
    parser.record_span(check.node_id(), start);
    rest.push(check);

    for entry in names {
        let mut value = Expr::Member {
            object: Box::new(hidden_var()),
            field: entry.field,
            id: NodeId::next(),
        };
        if let Some(default) = entry.default {
            value = Expr::Binary {
                left: Box::new(value),
                op: crate::ast::op::BinOp::Coalesce,
                right: Box::new(default),
                id: NodeId::next(),
            };
        }
        let id = NodeId::next();
        parser
            .span_pool
            .insert(id, name_span(entry.at, &entry.name));
        rest.push(Stmt::Local {
            name: entry.name,
            is_const,
            is_global,
            type_name: entry.type_name,
            initializer: Some(value),
            id,
        });
    }
    rest
}

/// `local { a, b as c, d: number, e = 1 } = value`, after the keywords. The
/// value is read once into a hidden local, and each name is a local read from
/// it:
///
/// ```text
/// local __destructure_N = value
/// if __destructure_N == nil then error("cannot destructure nil (line L)") end
/// local a = __destructure_N.a
/// local c = __destructure_N.b
/// local d: number = __destructure_N.d
/// local e = __destructure_N.e ?? 1
/// ```
///
/// This returns the hidden local; the rest wait in `Parser::pending`.
fn parse_destructure(
    parser: &mut Parser,
    is_const: bool,
    is_global: bool,
    start: SourceLocation,
) -> Result<Stmt, String> {
    let (names, line) = parse_pattern(parser)?;
    if !parser.check_symbol("=") {
        return Err(format!(
            "[line {}] a destructuring declaration needs a value: `local {{ a, b }} = value`",
            parser.peek().line
        ));
    }
    parser.pos += 1;
    let source = parse_expr(parser)?;
    if parser.check_symbol(",") {
        return Err(format!(
            "[line {}] a destructuring declaration takes exactly one value",
            parser.peek().line
        ));
    }

    let hidden_id = NodeId::next();
    let hidden = format!("__destructure_{}", hidden_id.0);
    parser.pending = expand_pattern(parser, &hidden, names, line, start, is_const, is_global);
    Ok(Stmt::Local {
        name: hidden,
        is_const: false,
        is_global: false,
        type_name: None,
        initializer: Some(source),
        id: hidden_id,
    })
}

/// `body` led by the statements destructured parameters or loop variables
/// expanded into.
fn with_prologue(mut prologue: Vec<Stmt>, body: Vec<Stmt>) -> Vec<Stmt> {
    if prologue.is_empty() {
        return body;
    }
    prologue.extend(body);
    prologue
}

pub fn parse_function(
    parser: &mut Parser,
    is_const: bool,
    is_global: bool,
) -> Result<Stmt, String> {
    let fn_line = parser.peek().line;
    parser.expect_keyword("function")?;

    let name = if parser.peek().kind == "name" {
        let mut name = parser.expect_binding_name()?;
        while parser.match_symbol(".") {
            name.push('.');
            name.push_str(&parser.expect_name()?);
        }
        Some(name)
    } else {
        None
    };

    // `function T:m(...)` is `function T.m(self, ...)`. A `:` here is a
    // method only when a name (a keyword too: `function T:end()`) and `(`
    // follow; otherwise it starts the return type of a function written
    // without parentheses.
    let is_method = name.is_some()
        && parser.check_symbol(":")
        && parser
            .tokens
            .get(parser.pos + 1)
            .is_some_and(|t| t.kind == "name" || t.kind == "keyword")
        && parser
            .tokens
            .get(parser.pos + 2)
            .is_some_and(|t| t.kind == "symbol" && t.value == "(");
    let name = if is_method {
        parser.expect_symbol(":")?;
        let method = parser.expect_name()?;
        name.map(|n| format!("{}.{}", n, method))
    } else {
        name
    };

    let mut params = if parser.match_symbol("(") {
        in_function(parser, parse_param_list)?
    } else {
        Vec::new()
    };
    let prologue = std::mem::take(&mut parser.prologue);
    if is_method {
        params.insert(0, Param::new("self".to_string(), None, false));
    }

    let return_type = if parser.match_symbol(":") {
        Some(read_type_annotation(parser))
    } else {
        None
    };

    let body_braced = parser.check_symbol("{");
    let body = with_prologue(
        prologue,
        in_function(parser, |parser| parse_body(parser, None))?,
    );
    if body_braced {
        parser.braced_fn_lines.push(fn_line);
    }
    Ok(Stmt::Function {
        id: NodeId::next(),
        name,
        is_const,
        is_global,
        params,
        return_type,
        body,
    })
}

pub fn parse_do(parser: &mut Parser) -> Result<Stmt, String> {
    parser.expect_keyword("do")?;
    let body = parse_body(parser, None)?;
    Ok(Stmt::if_stmt(
        Expr::bool(true),
        body,
        Vec::new(),
        None,
        NodeId::next(),
    ))
}

pub fn parse_if(parser: &mut Parser) -> Result<Stmt, String> {
    parser.expect_keyword("if")?;
    let condition = parse_header_expr(parser)?;
    if parser.check_symbol("{") {
        return parse_brace_if_rest(parser, condition);
    }
    let then_at = parser.pos;
    parser.expect_keyword_or_recover("then")?;

    let then_branch = parse_block_until_any(parser, &["else", "elseif", "end"])?;
    parse_if_rest(parser, condition, then_branch, then_at)
}

#[inline(never)]
fn parse_if_rest(
    parser: &mut Parser,
    condition: Expr,
    then_branch: Vec<Stmt>,
    then_at: usize,
) -> Result<Stmt, String> {
    let mut else_if_branches = Vec::new();
    let mut else_branch = None;
    let mut opens = vec![then_at];
    let mut joints = Vec::new();

    while parser.check_keyword("elseif") {
        joints.push(parser.pos);
        parser.expect_keyword("elseif")?;
        let next_condition = parse_expr(parser)?;
        opens.push(parser.pos);
        parser.expect_keyword_or_recover("then")?;
        let next_branch = parse_block_until_any(parser, &["else", "elseif", "end"])?;
        else_if_branches.push((next_condition, next_branch));
    }

    if parser.check_keyword("else") {
        joints.push(parser.pos);
        parser.expect_keyword("else")?;
        else_branch = Some(parse_block_until(parser, "end")?);
    }

    let end = parser.pos;
    parser.expect_keyword_or_recover("end")?;
    parser.block_marks.push(BlockMark::If {
        braced: false,
        opens,
        closes: Vec::new(),
        joints,
        end: Some(end),
        else_if: None,
    });

    Ok(Stmt::if_stmt(
        condition,
        then_branch,
        else_if_branches,
        else_branch,
        NodeId::next(),
    ))
}

/// The rest of an `if` whose branches are `{ ... }` blocks:
/// `if c { } elseif d { } else { }`. `else if` nests the next `if`, which
/// closes itself, so it reads like `elseif`.
#[inline(never)]
fn parse_brace_if_rest(parser: &mut Parser, condition: Expr) -> Result<Stmt, String> {
    let mut opens = vec![parser.pos];
    let then_branch = parse_brace_block(parser)?;
    let mut closes = vec![parser.pos - 1];
    let mut joints = Vec::new();
    let mut else_if = None;
    let mut else_if_branches = Vec::new();
    let mut else_branch = None;

    while parser.check_keyword("elseif") {
        joints.push(parser.pos);
        parser.pos += 1;
        let next_condition = parse_header_expr(parser)?;
        opens.push(parser.pos);
        let next_branch = parse_brace_block(parser)?;
        closes.push(parser.pos - 1);
        else_if_branches.push((next_condition, next_branch));
    }

    if parser.check_keyword("else") {
        joints.push(parser.pos);
        parser.pos += 1;
        else_branch = Some(if parser.check_keyword("if") {
            else_if = Some(parser.pos);
            vec![parse_statement(parser)?]
        } else {
            opens.push(parser.pos);
            let block = parse_brace_block(parser)?;
            closes.push(parser.pos - 1);
            block
        });
    }
    parser.block_marks.push(BlockMark::If {
        braced: true,
        opens,
        closes,
        joints,
        end: None,
        else_if,
    });

    Ok(Stmt::if_stmt(
        condition,
        then_branch,
        else_if_branches,
        else_branch,
        NodeId::next(),
    ))
}

pub fn parse_for(parser: &mut Parser) -> Result<Stmt, String> {
    parser.expect_keyword("for")?;
    if parser.check_symbol("{") {
        return parse_generic_for(parser, None);
    }
    let first_name = parser.expect_binding_name()?;
    if parser.match_symbol("=") {
        let start = parse_expr(parser)?;
        parse_numeric_for(parser, first_name, start)
    } else {
        parse_generic_for(parser, Some(first_name))
    }
}

#[inline(never)]
fn parse_numeric_for(parser: &mut Parser, var: String, start: Expr) -> Result<Stmt, String> {
    parser.expect_symbol(",")?;
    let end = parse_header_expr(parser)?;
    let step = if parser.match_symbol(",") {
        Some(parse_header_expr(parser)?)
    } else {
        None
    };
    let body = parse_body(parser, Some("do"))?;
    Ok(Stmt::numeric_for(
        var,
        start,
        end,
        step,
        body,
        NodeId::next(),
    ))
}

#[inline(never)]
fn parse_generic_for(parser: &mut Parser, first_name: Option<String>) -> Result<Stmt, String> {
    let mut vars = Vec::new();
    let mut prologue = Vec::new();
    let mut next = first_name;
    loop {
        if vars.len() >= 200 {
            return Err(format!(
                "[line {}] too many loop variables in generic 'for'",
                parser.peek().line
            ));
        }
        let var = match next.take() {
            Some(name) => name,
            None if parser.check_symbol("{") => {
                let start = parser.current_loc();
                let (names, line) = parse_pattern(parser)?;
                let hidden = format!("__destructure_{}", NodeId::next().0);
                prologue.extend(expand_pattern(
                    parser, &hidden, names, line, start, false, false,
                ));
                hidden
            }
            None => parser.expect_binding_name()?,
        };
        vars.push(var);
        if !parser.match_symbol(",") {
            break;
        }
    }
    parser.expect_keyword("in")?;
    let source = parse_header_expr(parser)?;
    let body = with_prologue(prologue, parse_body(parser, Some("do"))?);
    Ok(Stmt::For {
        id: NodeId::next(),
        vars,
        source,
        body,
    })
}

pub fn parse_while(parser: &mut Parser) -> Result<Stmt, String> {
    parser.expect_keyword("while")?;
    let condition = parse_header_expr(parser)?;
    let body = parse_body(parser, Some("do"))?;
    Ok(Stmt::While {
        id: NodeId::next(),
        condition,
        body,
    })
}

pub fn parse_repeat(parser: &mut Parser) -> Result<Stmt, String> {
    parser.expect_keyword("repeat")?;
    let open = parser.pos - 1;
    let braced = parser.check_symbol("{");
    let brace_at = parser.pos;
    let body = if braced {
        parse_brace_block(parser)?
    } else {
        parse_block_until(parser, "until")?
    };
    let (open, close) = if braced {
        (brace_at, parser.pos - 1)
    } else {
        (open, parser.pos)
    };
    parser.block_marks.push(BlockMark::Repeat {
        braced,
        open,
        close,
    });
    let condition = if parser.recovering && !parser.check_keyword("until") {
        let tok = parser.peek();
        let msg = format!(
            "[line {}] expected keyword \"until\", got {:?}",
            tok.line, tok.value
        );
        parser.record_error_msg(&msg);
        Expr::bool(true)
    } else {
        parser.expect_keyword("until")?;
        parse_expr(parser)?
    };
    Ok(Stmt::Repeat {
        id: NodeId::next(),
        body,
        condition,
    })
}

/// Parses the parameters after `(`. The statements destructured parameters
/// expand into are left in `Parser::prologue` for the caller to take.
pub fn parse_param_list(parser: &mut Parser) -> Result<Vec<Param>, String> {
    // A default value may hold a function of its own, so collect locally.
    let mut prologue = Vec::new();
    let params = parse_params(parser, &mut prologue)?;
    parser.prologue = prologue;
    Ok(params)
}

fn parse_params(parser: &mut Parser, prologue: &mut Vec<Stmt>) -> Result<Vec<Param>, String> {
    let mut params = Vec::new();
    if parser.check_symbol(")") {
        parser.expect_symbol(")")?;
        return Ok(params);
    }

    loop {
        if parser.match_symbol("...") {
            let type_name = if parser.match_symbol(":") {
                Some(read_type_annotation(parser))
            } else {
                None
            };
            params.push(Param {
                name: "...".to_string(),
                type_name,
                variadic: true,
            });
            parser.expect_symbol(")")?;
            break;
        }
        if parser.check_symbol("{") {
            let start = parser.current_loc();
            let (names, line) = parse_pattern(parser)?;
            let hidden = format!("__destructure_{}", NodeId::next().0);
            let rest = expand_pattern(parser, &hidden, names, line, start, false, false);
            prologue.extend(rest);
            params.push(Param {
                name: hidden,
                type_name: None,
                variadic: false,
            });
            if parser.match_symbol(",") {
                continue;
            }
            parser.expect_symbol(")")?;
            break;
        }
        let name = parser.expect_binding_name()?;
        let type_name = if parser.match_symbol(":") {
            Some(read_type_annotation(parser))
        } else {
            None
        };
        params.push(Param {
            name,
            type_name,
            variadic: false,
        });

        if parser.match_symbol(",") {
            continue;
        }
        parser.expect_symbol(")")?;
        break;
    }
    Ok(params)
}

/// Parses a block body written either as `{ ... }` or as `opener ... end`,
/// where `opener` is the `then`/`do` keyword the statement uses (none for
/// function bodies). Braces are an alternative spelling, so both forms
/// produce the same statements.
pub fn parse_body(parser: &mut Parser, opener: Option<&str>) -> Result<Vec<Stmt>, String> {
    if parser.check_symbol("{") {
        let open = parser.pos;
        let body = parse_brace_block(parser)?;
        parser.block_marks.push(BlockMark::Body {
            braced: true,
            has_keyword: opener.is_some(),
            open,
            close: parser.pos - 1,
        });
        return Ok(body);
    }
    let mut open = parser.pos;
    if let Some(opener) = opener {
        parser.expect_keyword_or_recover(opener)?;
    } else {
        open = parser.pos;
    }
    let body = parse_block_until(parser, "end")?;
    let close = parser.pos;
    parser.expect_keyword_or_recover("end")?;
    parser.block_marks.push(BlockMark::Body {
        braced: false,
        has_keyword: opener.is_some(),
        open,
        close,
    });
    Ok(body)
}

/// Parses `{ statements }`.
pub fn parse_brace_block(parser: &mut Parser) -> Result<Vec<Stmt>, String> {
    let open = parser.pos;
    parser.expect_symbol("{")?;
    parser.brace_block_opens.push(open);
    let body = parse_block_until(parser, "}")?;
    parser.expect_symbol_or_recover("}")?;
    Ok(body)
}

/// Whether the parser is at `word`, the end of a block: a keyword such as
/// `end`, or the `}` of a brace block.
fn at_block_end(parser: &Parser, word: &str) -> bool {
    if word == "}" {
        parser.check_symbol("}")
    } else {
        parser.check_keyword(word)
    }
}

pub fn parse_block_until(parser: &mut Parser, end_kw: &str) -> Result<Vec<Stmt>, String> {
    parse_block_until_any(parser, &[end_kw])
}

pub fn parse_block_until_any(parser: &mut Parser, end_words: &[&str]) -> Result<Vec<Stmt>, String> {
    let mut block = Vec::new();
    while !parser.is_eof() {
        if parser.check_symbol(";") {
            parser.pos += 1;
            continue;
        }
        if end_words.iter().any(|word| at_block_end(parser, word)) {
            break;
        }
        let stmt_start = parser.pos;
        match parse_statement(parser) {
            Ok(stmt) => push_stmt(parser, stmt, &mut block),
            Err(err) if parser.recovering => {
                parser.record_error_msg(&err);
                parser.synchronize_from(stmt_start, end_words);
            }
            Err(err) => return Err(err),
        }
    }
    Ok(block)
}

pub fn match_compound_assignment(parser: &mut Parser) -> Option<String> {
    let token = parser.peek();
    if token.kind != "symbol" {
        return None;
    }
    if ActionHelper::compound_assign_binop(&token.value).is_none() && token.value != "??=" {
        return None;
    }
    let op = token.value[..token.value.len() - 1].to_string();
    parser.pos += 1;
    Some(op)
}

/// Where a `struct Name {` or `export struct Name {` declaration starts:
/// whether it is exported and how many tokens come before `struct`. Like
/// `type`, `struct` stays an ordinary name everywhere else
/// (`local struct = 1`), since a name followed by another name and `{` is
/// never an expression.
fn struct_decl_start(parser: &Parser) -> Option<(bool, usize)> {
    let tok = |i: usize| parser.tokens.get(parser.pos + i);
    let is_word = |t: Option<&crate::lexer::Token>, w: &str| {
        t.is_some_and(|t| (t.kind == "keyword" || t.kind == "name") && t.value == w)
    };
    let (exported, at) = if is_word(tok(0), "export") && is_word(tok(1), "struct") {
        (true, 1)
    } else if is_word(tok(0), "struct") {
        (false, 0)
    } else {
        return None;
    };
    let named = tok(at + 1).is_some_and(|t| t.kind == "name");
    let opens = tok(at + 2).is_some_and(|t| t.kind == "symbol" && t.value == "{");
    (named && opens).then_some((exported, at))
}

/// Whether a field's type admits `nil`, so a construction may leave it out.
fn type_admits_nil(ty: &str) -> bool {
    match TypeExpr::parse(ty) {
        TypeExpr::Optional(_) | TypeExpr::Nil => true,
        TypeExpr::Union(variants) => variants
            .iter()
            .any(|v| matches!(v, TypeExpr::Nil | TypeExpr::Optional(_))),
        _ => false,
    }
}

/// `struct Name { field: type = default, ... }`, lowered to a table that is
/// also the metatable of its instances (see `lower_struct`).
fn parse_struct(parser: &mut Parser, exported: bool, at: usize) -> Result<Stmt, String> {
    let line = parser.peek().line;
    if exported && !parser.top_level_stmt {
        return Err(format!(
            "[line {}] 'export struct' is only allowed at the top level of a file",
            line
        ));
    }
    parser.pos += at;
    parser.expect_word("struct")?;
    if is_reserved_name(parser.peek().kind, &parser.peek().value) {
        return Err(reserved_word_error(
            parser.peek().line,
            &parser.peek().value,
        ));
    }
    let name_tok = parser.advance_token();
    let token_span = |tok: &crate::lexer::Token| {
        Span::new(
            SourceLocation::new(tok.line as u32, tok.col as u32),
            SourceLocation::new(
                tok.line as u32,
                (tok.col + tok.value.chars().count()) as u32,
            ),
        )
    };
    let name_span = token_span(&name_tok);
    parser.expect_symbol("{")?;

    let mut fields: Vec<StructField> = Vec::new();
    let mut defaults: Vec<Expr> = Vec::new();
    loop {
        while parser.match_symbol(",") || parser.match_symbol(";") {}
        if parser.check_symbol("}") || parser.is_eof() {
            break;
        }
        let field_tok = parser.peek().clone();
        let field_name = parser.expect_name()?;
        if matches!(field_name.as_str(), "new" | "is") || field_name.starts_with("__") {
            return Err(format!(
                "[line {}] struct '{}' cannot have a field called '{}': the name is reserved",
                field_tok.line, name_tok.value, field_name
            ));
        }
        if fields.iter().any(|f| f.name == field_name) {
            return Err(format!(
                "[line {}] struct '{}' declares the field '{}' twice",
                field_tok.line, name_tok.value, field_name
            ));
        }
        let ty = if parser.match_symbol(":") {
            let ty = read_field_type(parser);
            if ty.is_empty() {
                return Err(format!(
                    "[line {}] expected a type for the field '{}'",
                    field_tok.line, field_name
                ));
            }
            Some(ty)
        } else {
            None
        };
        let has_default = parser.match_symbol("=");
        if has_default {
            let scope = TryScope::StructDefault;
            defaults.push(with_try_scope(parser, scope, parse_expr)?);
        }
        fields.push(StructField {
            name: field_name,
            optional: ty.as_deref().is_some_and(type_admits_nil),
            ty,
            has_default,
            span: token_span(&field_tok),
        });
        if !(parser.check_symbol("}") || parser.check_symbol(",") || parser.check_symbol(";"))
            && parser.peek().line == parser.tokens[parser.pos.saturating_sub(1)].line
        {
            return Err(format!(
                "[line {}] expected ',' or '}}' after the field '{}', got {:?}",
                parser.peek().line,
                fields.last().map_or("", |f| f.name.as_str()),
                parser.peek().value
            ));
        }
    }
    parser.expect_symbol_or_recover("}")?;

    let initializer = lower_struct(&name_tok.value, &fields, defaults)?;
    let id = NodeId::next();
    parser.match_pool.insert_struct(
        id,
        StructDecl {
            name: name_tok.value.clone(),
            exported,
            fields,
            name_span,
        },
    );
    Ok(Stmt::Local {
        name: name_tok.value,
        is_const: true,
        is_global: false,
        type_name: None,
        initializer: Some(initializer),
        id,
    })
}

/// What a struct does about a field that is not given. The numbers are known
/// to the runtimes (`src/vm/structs.rs` and `crates/nyk_rt/src/structs.rs`).
#[derive(Clone, Copy)]
enum FieldKind {
    /// It is an error.
    Required = 0,
    /// The field stays `nil`.
    Optional = 1,
    /// The field gets the value in the description.
    Constant = 2,
    /// The field gets what the function in the description returns.
    Computed = 3,
}

/// Whether a default is the same value every time, other than `nil`.
fn is_constant_default(value: &Expr) -> bool {
    match value {
        Expr::Literal { value, .. } => !matches!(value, Literal::Nil),
        Expr::Unary {
            op: UnOp::Neg,
            expr,
            ..
        } => matches!(
            expr.as_ref(),
            Expr::Literal {
                value: Literal::Int(_) | Literal::Float(_),
                ..
            }
        ),
        _ => false,
    }
}

/// Builds the table a struct declaration stands for, from source text parsed
/// like any other code, so both backends compile it as the plain Neyuki it
/// is. The result is a call of a function that gets one thunk per default
/// value, so each default is evaluated where the struct is declared, every
/// time an instance is built:
///
/// - the struct table `S` is the metatable of its instances: `__index` finds
///   methods and metamethods there, and `__newindex` refuses fields that were
///   not declared (a declared field that is set is found by the table itself,
///   a declared one that is `nil` takes the `rawset` path);
/// - `S.new(...)` takes the fields in declaration order, `S { ... }` (a call
///   of the table through its own metatable's `__call`) takes them by name,
///   and both go through one function that fills in the defaults and
///   rejects a missing required field;
/// - the metatable's `__struct` says all that `__call` does as data: `S`,
///   `__call` itself, then a name, a [`FieldKind`] and its value for each
///   field. The runtimes build an instance from it without running any of
///   this code, and leave the call to `__call` when there is something to
///   report or `__call` was replaced;
/// - `S.is(v)` tells whether `v` is an instance, and `__tostring` prints
///   `Name { x = 1, y = 2 }`.
fn lower_struct(name: &str, fields: &[StructField], defaults: Vec<Expr>) -> Result<Expr, String> {
    let mut thunk_params = Vec::new();
    let mut known = Vec::new();
    let mut params = Vec::new();
    let mut checks = String::new();
    let mut entries = Vec::new();
    let mut by_name = Vec::new();
    let mut show = String::new();
    let mut count = String::new();
    let mut described = String::new();
    let mut next_default = 0;
    for (index, field) in fields.iter().enumerate() {
        let arg = format!("_a{index}");
        let key = format!("{:?}", field.name);
        known.push(format!("[{key}] = true"));
        params.push(arg.clone());
        entries.push(format!("[{key}] = {arg}"));
        by_name.push(format!("_t[{key}]"));
        count.push_str(&format!(
            "            if _t[{key}] ~= nil then\n                _n = _n + 1\n            end\n"
        ));
        let (kind, value) = if field.has_default {
            let thunk = format!("_d{next_default}");
            if is_constant_default(&defaults[next_default]) {
                (FieldKind::Constant, format!("{thunk}()"))
            } else {
                (FieldKind::Computed, thunk)
            }
        } else if field.optional {
            (FieldKind::Optional, "false".to_string())
        } else {
            (FieldKind::Required, "false".to_string())
        };
        described.push_str(&format!(", {key}, {}, {value}", kind as u8));
        if field.has_default {
            let thunk = format!("_d{next_default}");
            next_default += 1;
            checks.push_str(&format!(
                "        if {arg} == nil then\n            {arg} = {thunk}()\n        end\n"
            ));
            thunk_params.push(thunk);
        } else if !field.optional {
            checks.push_str(&format!(
                "        if {arg} == nil then\n            error(\"missing field '{}' of struct {name}\")\n        end\n",
                field.name
            ));
        }
        show.push_str(&format!(
            "        local _x{index} = _v[{key}]\n        if _x{index} ~= nil then\n            if type(_x{index}) == 'string' then\n                _x{index} = '\"' .. _x{index} .. '\"'\n            else\n                _x{index} = tostring(_x{index})\n            end\n            if _p ~= '' then\n                _p = _p .. ', '\n            end\n            _p = _p .. {key} .. ' = ' .. _x{index}\n        end\n",
        ));
    }
    let source = format!(
        "local _s = function({thunk_params})
    local _S = {{}}
    _S.__index = _S
    _S.__name = \"{name}\"
    local _K = {{ {known} }}
    _S.__newindex = function(_t, _k, _v)
        if _K[_k] == nil then
            error(\"struct {name} has no field '\" .. tostring(_k) .. \"'\")
        end
        rawset(_t, _k, _v)
    end
    local function _build({params})
{checks}        return (setmetatable({{ {entries} }}, _S))
    end
    _S.new = _build
    _S.is = function(_v)
        return getmetatable(_v) == _S
    end
    _S.__tostring = function(_v)
        local _p = ''
{show}        if _p == '' then
            return \"{name} {{}}\"
        end
        return \"{name} {{ \" .. _p .. \" }}\"
    end
    local _M = {{
        __call = function(_c, _t)
            if _t == nil then
                _t = {{}}
            end
            local _n = 0
{count}            if table.length(_t) ~= _n then
                for _k, _w in pairs(_t) do
                    if _K[_k] == nil then
                        error(\"unknown field '\" .. tostring(_k) .. \"' for struct {name}\")
                    end
                end
            end
            return _build({by_name})
        end,
    }}
    _M.__struct = {{ _S, _M.__call{described} }}
    setmetatable(_S, _M)
    return _S
end
",
        thunk_params = thunk_params.join(", "),
        known = known.join(", "),
        params = params.join(", "),
        entries = entries.join(", "),
        by_name = by_name.join(", "),
        count = count,
    );
    let (mut stmts, _) = Parser::new(&source)
        .parse_program()
        .map_err(|err| format!("internal error lowering struct '{name}': {err}"))?;
    let Some(Stmt::Local {
        initializer: Some(function @ Expr::Function { .. }),
        ..
    }) = stmts.pop()
    else {
        return Err(format!("internal error lowering struct '{name}'"));
    };
    let thunks = defaults
        .into_iter()
        .map(|value| Expr::Function {
            params: Vec::new(),
            body: vec![Stmt::Return {
                values: vec![value],
                id: NodeId::next(),
            }],
            id: NodeId::next(),
        })
        .collect();
    Ok(Expr::Call {
        callee: Box::new(function),
        args: thunks,
        id: NodeId::next(),
    })
}

pub fn parse_enum(parser: &mut Parser, exported: bool) -> Result<Stmt, String> {
    parser.expect_word("enum")?;
    let enum_name = parser.expect_binding_name()?;
    let mut table_entries = Vec::new();
    let mut variants = Vec::new();
    // `enum E { A, B }` closes with `}`, `enum E A B end` with `end`.
    let brace_at = parser.pos;
    let braced = parser.match_symbol("{");
    if braced {
        parser.brace_block_opens.push(brace_at);
    }
    let close = if braced { "}" } else { "end" };

    while !at_block_end(parser, close) && !parser.is_eof() {
        while parser.match_symbol(";") || parser.match_symbol(",") {}
        if at_block_end(parser, close) {
            break;
        }
        let variant_name = parser.expect_name()?;
        let mut fields = Vec::new();
        if parser.match_symbol("(") {
            if !parser.check_symbol(")") {
                fields.push(parser.expect_name()?);
                while parser.match_symbol(",") {
                    if parser.check_symbol(")") {
                        break;
                    }
                    fields.push(parser.expect_name()?);
                }
            }
            parser.expect_symbol(")")?;
        }
        variants.push(EnumVariant {
            name: variant_name.clone(),
            fields: fields.clone(),
        });

        if fields.is_empty() {
            let variant_entries = vec![
                TableEntry {
                    key: Some("__enum".to_string()),
                    computed: None,
                    value: Expr::string(enum_name.clone()),
                },
                TableEntry {
                    key: Some("__variant".to_string()),
                    computed: None,
                    value: Expr::string(variant_name.clone()),
                },
            ];
            let variant_table = Expr::Table {
                entries: variant_entries,
                id: NodeId::next(),
            };
            table_entries.push(TableEntry {
                key: Some(variant_name),
                computed: None,
                value: variant_table,
            });
        } else {
            let mut ret_entries = Vec::new();
            ret_entries.push(TableEntry {
                key: Some("__enum".to_string()),
                computed: None,
                value: Expr::string(enum_name.clone()),
            });
            ret_entries.push(TableEntry {
                key: Some("__variant".to_string()),
                computed: None,
                value: Expr::string(variant_name.clone()),
            });
            let mut params = Vec::new();
            for field in &fields {
                params.push(Param::new(field.clone(), None, false));
                ret_entries.push(TableEntry {
                    key: Some(field.clone()),
                    computed: None,
                    value: Expr::Variable {
                        name: field.clone(),
                        id: NodeId::next(),
                    },
                });
                ret_entries.push(TableEntry {
                    key: None,
                    computed: None,
                    value: Expr::Variable {
                        name: field.clone(),
                        id: NodeId::next(),
                    },
                });
            }

            let ret_stmt = Stmt::Return {
                values: vec![Expr::Table {
                    entries: ret_entries,
                    id: NodeId::next(),
                }],
                id: NodeId::next(),
            };

            let constructor = Expr::Function {
                params,
                body: vec![ret_stmt],
                id: NodeId::next(),
            };

            table_entries.push(TableEntry {
                key: Some(variant_name),
                computed: None,
                value: constructor,
            });
        }

        while parser.match_symbol(";") || parser.match_symbol(",") {}
    }

    if braced {
        parser.expect_symbol_or_recover("}")?;
    } else {
        parser.expect_keyword_or_recover("end")?;
    }

    let id = NodeId::next();
    parser.match_pool.insert_enum(
        id,
        EnumDecl {
            name: enum_name.clone(),
            exported,
            variants,
        },
    );
    Ok(Stmt::Local {
        name: enum_name,
        is_const: true,
        is_global: false,
        type_name: None,
        initializer: Some(Expr::Table {
            entries: table_entries,
            id: NodeId::next(),
        }),
        id,
    })
}

fn is_case_guard_continuation(tok: &crate::lexer::Token) -> bool {
    match tok.kind {
        "symbol" => {
            matches!(tok.value.as_str(), ":" | "." | "[" | "(")
                || ActionHelper::infix_binding_power(&tok.value).is_some()
        }
        "keyword" => ActionHelper::infix_binding_power(&tok.value).is_some(),
        _ => false,
    }
}

fn find_case_colon(parser: &Parser) -> Option<usize> {
    let mut depth: usize = 0;
    let mut i = parser.pos;
    while i < parser.tokens.len() {
        let tok = &parser.tokens[i];
        if tok.kind == "symbol" {
            match tok.value.as_str() {
                "(" | "[" | "{" => depth += 1,
                // A closer with nothing open ends the enclosing block,
                // such as the `}` of `match x { ... }`.
                ")" | "]" | "}" if depth == 0 => break,
                ")" | "]" | "}" => depth -= 1,
                ":" if depth == 0 => {
                    let next1 = parser.tokens.get(i + 1);
                    let next2 = parser.tokens.get(i + 2);
                    let is_method_like = next1.is_some_and(|t| t.kind == "name")
                        && next2.is_some_and(|t| t.kind == "symbol" && t.value == "(");
                    if !is_method_like {
                        return Some(i);
                    }
                    let mut j = i + 3;
                    let mut call_depth: usize = 1;
                    while j < parser.tokens.len() && call_depth > 0 {
                        let t = &parser.tokens[j];
                        if t.kind == "symbol" {
                            if t.value == "(" {
                                call_depth += 1;
                            } else if t.value == ")" {
                                call_depth -= 1;
                            }
                        }
                        j += 1;
                    }
                    let next_tok = parser.tokens.get(j);
                    if !next_tok.is_some_and(is_case_guard_continuation) {
                        return Some(i);
                    }
                    i = j;
                    continue;
                }
                _ => {}
            }
        }
        if depth == 0
            && (tok.kind == "name" || tok.kind == "keyword")
            && matches!(tok.value.as_str(), "case" | "default" | "end")
        {
            break;
        }
        i += 1;
    }
    None
}

pub fn parse_match(parser: &mut Parser) -> Result<Stmt, String> {
    parse_match_inner(parser, false)
}

/// Whether the `match` at the cursor starts a match expression, as in
/// `local area = match shape { ... }`, rather than naming a variable.
pub(super) fn is_match_expression(parser: &Parser) -> bool {
    if !parser.check_word("match") {
        return false;
    }
    let Some(next) = parser.tokens.get(parser.pos + 1) else {
        return false;
    };
    if next.line != parser.peek().line {
        return false;
    }
    match next.kind {
        "name" | "number" | "string" | "interp" => true,
        "keyword" => matches!(
            next.value.as_str(),
            "true" | "false" | "nil" | "not" | "function"
        ),
        "symbol" => next.value == "(" && is_match_statement(parser),
        _ => false,
    }
}

/// Parses `match value { case pattern: expression ... }` as an expression.
///
/// Like the statement it is lowered to an `if` chain, whose bodies return
/// their expression from a function that is called on the spot. A call
/// reaching the end of that function matched no case.
pub(super) fn parse_match_expr(parser: &mut Parser) -> Result<Expr, String> {
    let start = parser.current_loc();
    let line = parser.peek().line;
    let stmt = parse_match_inner(parser, true)?;
    let message = format!("no case of the match expression on line {line} matched");
    let fail = Stmt::Expr {
        id: NodeId::next(),
        expr: Expr::Call {
            id: NodeId::next(),
            callee: Box::new(Expr::Variable {
                id: NodeId::next(),
                name: "error".to_string(),
            }),
            args: vec![Expr::string(message)],
        },
    };
    Ok(call_on_the_spot(parser, vec![stmt, fail], start))
}

/// A body that is one expression, returned as a single value.
pub(super) fn return_one(value: Expr) -> Stmt {
    Stmt::Return {
        id: NodeId::next(),
        values: vec![single_value(value)],
    }
}

/// `expr` cut down to its first value, as an `if` or `match` expression
/// yields exactly one.
pub(super) fn single_value(expr: Expr) -> Expr {
    if matches!(
        expr,
        Expr::Call { .. } | Expr::MethodCall { .. } | Expr::Vararg { .. }
    ) {
        Expr::Paren {
            id: NodeId::next(),
            expr: Box::new(expr),
        }
    } else {
        expr
    }
}

/// Finds out whether statements use `...` of the function around them.
struct UsesVararg {
    found: bool,
}

impl AstVisitor for UsesVararg {
    fn visit_stmt(&mut self, stmt: &Stmt) {
        if !matches!(stmt, Stmt::Function { .. }) {
            walk_stmt(self, stmt);
        }
    }

    fn visit_expr(&mut self, expr: &Expr) {
        match expr {
            Expr::Vararg { .. } => self.found = true,
            Expr::Function { .. } => {}
            _ => walk_expr(self, expr),
        }
    }
}

/// `(function() body end)()`, which is how `if` and `match` expressions run
/// statements where an expression is wanted. When the body reads `...`, the
/// function takes the enclosing function's `...` as its own.
pub(super) fn call_on_the_spot(
    parser: &mut Parser,
    body: Vec<Stmt>,
    start: SourceLocation,
) -> Expr {
    call_on_the_spot_with(parser, body, start, None)
}

/// Like `call_on_the_spot`, with a first parameter bound to `first`'s value.
pub(super) fn call_on_the_spot_with(
    parser: &mut Parser,
    body: Vec<Stmt>,
    start: SourceLocation,
    first: Option<(&str, Expr)>,
) -> Expr {
    let mut probe = UsesVararg { found: false };
    for stmt in &body {
        probe.visit_stmt(stmt);
    }
    let (mut params, mut args) = if probe.found {
        (
            vec![Param::new("...".to_string(), None, true)],
            vec![Expr::Vararg { id: NodeId::next() }],
        )
    } else {
        (Vec::new(), Vec::new())
    };
    if let Some((name, value)) = first {
        params.insert(0, Param::new(name.to_string(), None, false));
        args.insert(0, value);
    }
    let function = Expr::Function {
        id: NodeId::next(),
        params,
        body,
    };
    parser.record_span(function.node_id(), start);
    let call = Expr::Call {
        id: NodeId::next(),
        callee: Box::new(function),
        args,
    };
    parser.record_span(call.node_id(), start);
    call
}

/// The statements of a `case` or `default`: statements up to the next case
/// for a `match` statement, one expression for a `match` expression.
fn parse_case_body(parser: &mut Parser, close: &str, as_expr: bool) -> Result<Vec<Stmt>, String> {
    if as_expr {
        let value = parse_expr(parser)?;
        parser.match_symbol(",");
        return Ok(vec![return_one(value)]);
    }
    let mut stmts = Vec::new();
    while !parser.check_word("case")
        && !parser.check_word("default")
        && !at_block_end(parser, close)
        && !parser.is_eof()
    {
        let stmt = parse_statement(parser)?;
        push_stmt(parser, stmt, &mut stmts);
    }
    Ok(stmts)
}

fn parse_match_inner(parser: &mut Parser, as_expr: bool) -> Result<Stmt, String> {
    let match_start = parser.current_loc();
    let match_line = parser.peek().line;
    parser.expect_word("match")?;
    let target_expr = parse_header_expr(parser)?;
    let match_span = Span::new(match_start, parser.current_loc());
    let mut match_cases = Vec::new();
    let mut defaults = Vec::new();

    let match_var_id = NodeId::next();
    let match_var_name = format!("__match_val_{}", match_var_id.0);

    let mut cases: Vec<(Expr, Vec<Stmt>)> = Vec::new();
    let mut default_body: Option<Vec<Stmt>> = None;
    // `match x { case ... }` closes with `}`, `match x case ... end` with `end`.
    let brace_at = parser.pos;
    let braced = parser.match_symbol("{");
    if braced {
        parser.brace_block_opens.push(brace_at);
        parser.match_braces.push(brace_at);
    }
    let close = if braced { "}" } else { "end" };

    while !at_block_end(parser, close) && !parser.is_eof() {
        let case_start = parser.current_loc();
        if parser.match_word("default") {
            defaults.push(Span::new(case_start, parser.current_loc()));
            parser.expect_symbol(":")?;
            default_body = Some(parse_case_body(parser, close, as_expr)?);
        } else if parser.match_word("case") {
            let is_default = parser.check_word("_")
                && parser
                    .tokens
                    .get(parser.pos + 1)
                    .is_some_and(|t| t.kind == "symbol" && t.value == ":");
            if is_default {
                parser.pos += 1;
                defaults.push(Span::new(case_start, parser.current_loc()));
                parser.expect_symbol(":")?;
                default_body = Some(parse_case_body(parser, close, as_expr)?);
            } else {
                parser.case_colon_pos = find_case_colon(parser);
                let pattern_res = parse_pattern_test(parser, &match_var_name);
                let (condition, mut bindings, pattern) = match pattern_res {
                    Ok(res) => res,
                    Err(e) => {
                        parser.case_colon_pos = None;
                        return Err(e);
                    }
                };
                let guarded = parser.check_word("if");
                match_cases.push(MatchCase {
                    pattern,
                    guarded,
                    span: Span::new(case_start, parser.current_loc()),
                });
                let condition = if parser.match_word("if") {
                    let guard_res = parse_expr(parser);
                    let mut guard = match guard_res {
                        Ok(g) => g,
                        Err(e) => {
                            parser.case_colon_pos = None;
                            return Err(e);
                        }
                    };
                    for b in &bindings {
                        if let Stmt::Local {
                            name,
                            initializer: Some(init),
                            id,
                            ..
                        } = b
                            && substitute_expr(&mut guard, name, init, *id)
                        {
                            parser.match_pool.mark_used_in_guard(*id);
                        }
                    }
                    Expr::Binary {
                        left: Box::new(condition),
                        op: crate::ast::op::BinOp::And,
                        right: Box::new(guard),
                        id: NodeId::next(),
                    }
                } else {
                    condition
                };
                let colon_res = parser.expect_symbol(":");
                parser.case_colon_pos = None;
                colon_res?;
                let body = parse_case_body(parser, close, as_expr)?;
                bindings.extend(body);
                cases.push((condition, bindings));
            }
        } else {
            return Err(format!(
                "[line {}] expected 'case', 'default', or '{}' in match statement",
                parser.peek().line,
                close
            ));
        }
    }

    if braced {
        parser.expect_symbol_or_recover("}")?;
    } else {
        let end_line = parser.peek().line;
        parser.expect_keyword_or_recover("end")?;
        if end_line > match_line {
            parser.unbraced_match_lines.push(match_line);
        }
    }

    // A value no case fits is a bug when the cases are variants of an enum, so
    // it raises an error instead of skipping the `match`.
    let matches_variants = match_cases.iter().any(|case| case.pattern.has_variant());
    let has_catch_all = match_cases
        .iter()
        .any(|case| !case.guarded && case.pattern.is_catch_all());
    if matches_variants && default_body.is_none() && !has_catch_all {
        let message = Expr::Binary {
            left: Box::new(Expr::string("no case matched value ")),
            op: crate::ast::op::BinOp::Concat,
            right: Box::new(Expr::Call {
                callee: Box::new(Expr::Variable {
                    name: "tostring".to_string(),
                    id: NodeId::next(),
                }),
                args: vec![Expr::Variable {
                    name: match_var_name.clone(),
                    id: NodeId::next(),
                }],
                id: NodeId::next(),
            }),
            id: NodeId::next(),
        };
        let raise = Stmt::Expr {
            expr: Expr::Call {
                callee: Box::new(Expr::Variable {
                    name: "error".to_string(),
                    id: NodeId::next(),
                }),
                args: vec![message],
                id: NodeId::next(),
            },
            id: NodeId::next(),
        };
        parser.span_pool_mut().insert(raise.node_id(), match_span);
        default_body = Some(vec![raise]);
    }

    let inner_if = if cases.is_empty() {
        if let Some(def) = default_body {
            Stmt::if_stmt(Expr::bool(true), def, Vec::new(), None, NodeId::next())
        } else {
            Stmt::Expr {
                expr: Expr::nil(),
                id: NodeId::next(),
            }
        }
    } else {
        let (first_cond, first_body) = cases.remove(0);
        Stmt::if_stmt(first_cond, first_body, cases, default_body, NodeId::next())
    };

    let id = NodeId::next();
    parser.match_pool.insert_match(
        id,
        MatchDecl {
            span: match_span,
            cases: match_cases,
            defaults,
        },
    );
    Ok(Stmt::if_stmt(
        Expr::bool(true),
        vec![
            Stmt::Local {
                name: match_var_name,
                is_const: true,
                is_global: false,
                type_name: None,
                initializer: Some(target_expr),
                id: NodeId::next(),
            },
            inner_if,
        ],
        Vec::new(),
        None,
        id,
    ))
}

/// The span of `name`, which starts at `start`.
pub(super) fn name_span(start: SourceLocation, name: &str) -> Span {
    let end = SourceLocation::new(start.line, start.column + name.chars().count() as u32);
    Span::new(start, end)
}

/// Finds out whether statements read or assign a variable called `name`,
/// whichever scope it belongs to.
struct Mentions<'a> {
    name: &'a str,
    found: bool,
}

impl Mentions<'_> {
    fn check_target(&mut self, target: &AssignTarget) {
        self.found |= matches!(target, AssignTarget::Variable(name) if name == self.name);
    }
}

impl AstVisitor for Mentions<'_> {
    fn visit_stmt(&mut self, stmt: &Stmt) {
        match stmt {
            Stmt::Assign { target, .. } | Stmt::Increment { target, .. } => {
                self.check_target(target);
            }
            Stmt::AssignMany { targets, .. } => {
                for target in targets {
                    self.check_target(target);
                }
            }
            _ => {}
        }
        walk_stmt(self, stmt);
    }

    fn visit_expr(&mut self, expr: &Expr) {
        self.found |= matches!(expr, Expr::Variable { name, .. } if name == self.name);
        walk_expr(self, expr);
    }
}

fn mentions(body: &[Stmt], name: &str) -> bool {
    let mut mentions = Mentions { name, found: false };
    for stmt in body {
        mentions.visit_stmt(stmt);
    }
    mentions.found
}

/// Replaces the variable `from` with `to` throughout `expr`. Returns whether
/// `expr` used it.
///
/// A function gets a local `from` at the top of its body instead, so that its
/// own declarations of that name and assignments to it work as usual. `id` is
/// the id of the local that `from` is in the case body.
fn substitute_expr(expr: &mut Expr, from: &str, to: &Expr, id: NodeId) -> bool {
    if let Expr::Variable { name, .. } = expr
        && name == from
    {
        *expr = to.clone();
        return true;
    }
    let mut found = false;
    match expr {
        Expr::Paren { expr: inner, .. }
        | Expr::Unary { expr: inner, .. }
        | Expr::Try { expr: inner, .. } => {
            found |= substitute_expr(inner, from, to, id);
        }
        Expr::Interp { parts, .. } => {
            for part in parts {
                if let InterpPart::Expr(e) = part {
                    found |= substitute_expr(e, from, to, id);
                }
            }
        }
        Expr::Binary { left, right, .. } => {
            found |= substitute_expr(left, from, to, id);
            found |= substitute_expr(right, from, to, id);
        }
        Expr::Call { callee, args, .. } => {
            found |= substitute_expr(callee, from, to, id);
            for arg in args {
                found |= substitute_expr(arg, from, to, id);
            }
        }
        Expr::MethodCall { object, args, .. } => {
            found |= substitute_expr(object, from, to, id);
            for arg in args {
                found |= substitute_expr(arg, from, to, id);
            }
        }
        Expr::Member { object, .. } => found |= substitute_expr(object, from, to, id),
        Expr::Index { object, index, .. } => {
            found |= substitute_expr(object, from, to, id);
            found |= substitute_expr(index, from, to, id);
        }
        Expr::Table { entries, .. } => {
            for entry in entries {
                if let Some(comp) = &mut entry.computed {
                    found |= substitute_expr(comp, from, to, id);
                }
                found |= substitute_expr(&mut entry.value, from, to, id);
            }
        }
        Expr::Function { params, body, .. } => {
            if params.iter().all(|p| p.name != from) && mentions(body, from) {
                let local = Stmt::Local {
                    name: from.to_string(),
                    is_const: false,
                    is_global: false,
                    type_name: None,
                    initializer: Some(to.clone()),
                    id,
                };
                body.insert(0, local);
                found = true;
            }
        }
        Expr::Literal { .. } | Expr::Variable { .. } | Expr::Vararg { .. } => {}
    }
    found
}
