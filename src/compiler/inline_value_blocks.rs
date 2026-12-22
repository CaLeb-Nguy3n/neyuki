//! Turns the `(function() if ... return a ... end end)()` that the parser
//! builds for `if` and `match` expressions into plain statements when the
//! value goes straight into a variable or a `return`:
//!
//! ```text
//! local v = (function() if c then return a else return b end end)()
//!     =>  local v; if c then v = a else v = b end
//! x = (function() ... end)()      =>  the branches assign x
//! return (function() ... end)()   =>  the branches return
//! ```
//!
//! That saves a closure and a call per evaluation: the branches become
//! conditional jumps that write one register. The rewrite only applies when
//! every `return` of the function is in tail position of its `if` chain, so
//! it cannot change which value the expression has.

use crate::ast::expr::Expr;
use crate::ast::node_id::NodeId;
use crate::ast::pattern::AssignTarget;
use crate::ast::stmt::{IfData, Stmt};
use crate::ast::visitor::{AstVisitor, walk_expr, walk_stmt};
use crate::ast::visitor_mut::{AstVisitorMut, walk_expr_mut, walk_stmt_mut};

/// Inlines value-producing immediately-called functions in `stmts`.
pub fn inline_value_blocks(stmts: Vec<Stmt>) -> Vec<Stmt> {
    let mut out = Vec::with_capacity(stmts.len());
    for mut stmt in stmts {
        descend(&mut stmt);
        out.extend(try_inline(stmt));
    }
    out
}

fn rewrite_body(body: &mut Vec<Stmt>) {
    *body = inline_value_blocks(std::mem::take(body));
}

/// Rewrites the blocks and function bodies nested in `stmt`.
fn descend(stmt: &mut Stmt) {
    let mut exprs = ExprRewriter;
    match stmt {
        Stmt::Function { body, .. } => rewrite_body(body),
        Stmt::If { data, .. } => {
            exprs.visit_expr_mut(&mut data.condition);
            rewrite_body(&mut data.then_branch);
            for (cond, branch) in &mut data.else_if_branches {
                exprs.visit_expr_mut(cond);
                rewrite_body(branch);
            }
            if let Some(branch) = &mut data.else_branch {
                rewrite_body(branch);
            }
        }
        Stmt::For { source, body, .. } => {
            exprs.visit_expr_mut(source);
            rewrite_body(body);
        }
        Stmt::NumericFor { data, .. } => {
            exprs.visit_expr_mut(&mut data.start);
            exprs.visit_expr_mut(&mut data.end);
            if let Some(step) = &mut data.step {
                exprs.visit_expr_mut(step);
            }
            rewrite_body(&mut data.body);
        }
        Stmt::While {
            condition, body, ..
        } => {
            exprs.visit_expr_mut(condition);
            rewrite_body(body);
        }
        Stmt::Repeat {
            body, condition, ..
        } => {
            rewrite_body(body);
            exprs.visit_expr_mut(condition);
        }
        other => walk_stmt_mut(&mut exprs, other),
    }
}

/// Reaches function bodies inside expressions.
struct ExprRewriter;

impl AstVisitorMut for ExprRewriter {
    fn visit_expr_mut(&mut self, expr: &mut Expr) {
        if let Expr::Function { body, .. } = expr {
            rewrite_body(body);
        } else {
            walk_expr_mut(self, expr);
        }
    }
}

/// Where the value of a branch goes.
enum Dest<'a> {
    /// Keep `return e`.
    Return,
    /// Assign `e` to this variable.
    Var(&'a str),
}

/// The body of `(function() body end)()`: a call, without arguments, of a
/// function without parameters.
fn on_the_spot(expr: &Expr) -> Option<&Vec<Stmt>> {
    let Expr::Call { callee, args, .. } = expr else {
        return None;
    };
    if !args.is_empty() {
        return None;
    }
    match callee.as_ref() {
        Expr::Function { params, body, .. } if params.is_empty() => Some(body),
        _ => None,
    }
}

fn try_inline(stmt: Stmt) -> Vec<Stmt> {
    match stmt {
        Stmt::Local {
            name,
            is_const: false,
            is_global: false,
            type_name: None,
            initializer: Some(init),
            id,
        } => {
            // `local v = ...` must not see itself: bail if `v` appears.
            let converted = on_the_spot(&init)
                .filter(|body| !mentions(body, &name))
                .and_then(|body| convert(body, &Dest::Var(&name)));
            match converted {
                Some(mut converted) => {
                    let mut block = vec![local(name, None, id)];
                    block.append(&mut converted);
                    block
                }
                None => vec![local(name, Some(init), id)],
            }
        }
        Stmt::Assign {
            target: AssignTarget::Variable(name),
            value,
            is_const: false,
            id,
        } => {
            let converted = on_the_spot(&value).and_then(|body| convert(body, &Dest::Var(&name)));
            match converted {
                Some(converted) => converted,
                None => vec![assign(name, value, id)],
            }
        }
        Stmt::Return { values, id } if values.len() == 1 => {
            let converted = on_the_spot(&values[0]).and_then(|body| convert(body, &Dest::Return));
            match converted {
                Some(converted) => converted,
                None => vec![Stmt::Return { values, id }],
            }
        }
        other => vec![other],
    }
}

fn local(name: String, initializer: Option<Expr>, id: NodeId) -> Stmt {
    Stmt::Local {
        name,
        is_const: false,
        is_global: false,
        type_name: None,
        initializer,
        id,
    }
}

fn assign(name: String, value: Expr, id: NodeId) -> Stmt {
    Stmt::Assign {
        target: AssignTarget::Variable(name),
        value,
        is_const: false,
        id,
    }
}

/// Whether `name` appears anywhere in `body`, in an expression, a target or
/// a declaration (nested functions included), so that declaring it before
/// the branches cannot capture an outer variable of that name.
fn mentions(body: &[Stmt], name: &str) -> bool {
    let mut probe = Mentions { name, found: false };
    for stmt in body {
        probe.visit_stmt(stmt);
    }
    probe.found
}

struct Mentions<'a> {
    name: &'a str,
    found: bool,
}

impl AstVisitor for Mentions<'_> {
    fn visit_stmt(&mut self, stmt: &Stmt) {
        let hit = match stmt {
            Stmt::Local { name, .. } => name == self.name,
            Stmt::LocalMany { names, .. } => names.iter().any(|n| n == self.name),
            Stmt::Assign {
                target: AssignTarget::Variable(n),
                ..
            }
            | Stmt::Increment {
                target: AssignTarget::Variable(n),
                ..
            } => n == self.name,
            Stmt::AssignMany { targets, .. } => targets
                .iter()
                .any(|t| matches!(t, AssignTarget::Variable(n) if n == self.name)),
            Stmt::Function { name, params, .. } => {
                name.as_deref() == Some(self.name) || params.iter().any(|p| p.name == self.name)
            }
            Stmt::For { vars, .. } => vars.iter().any(|v| v == self.name),
            Stmt::NumericFor { data, .. } => data.var == self.name,
            _ => false,
        };
        self.found |= hit;
        walk_stmt(self, stmt);
    }

    fn visit_expr(&mut self, expr: &Expr) {
        let hit = match expr {
            Expr::Variable { name, .. } => name == self.name,
            Expr::Function { params, .. } => params.iter().any(|p| p.name == self.name),
            _ => false,
        };
        self.found |= hit;
        walk_expr(self, expr);
    }
}

/// Counts the `return`s of a function body (not those of nested functions)
/// and notes labels and gotos.
struct Returns {
    count: usize,
    labels: bool,
}

impl AstVisitor for Returns {
    fn visit_stmt(&mut self, stmt: &Stmt) {
        match stmt {
            Stmt::Return { .. } => self.count += 1,
            Stmt::Goto { .. } | Stmt::Label { .. } => self.labels = true,
            Stmt::Function { .. } => return,
            _ => {}
        }
        walk_stmt(self, stmt);
    }

    fn visit_expr(&mut self, expr: &Expr) {
        if !matches!(expr, Expr::Function { .. }) {
            walk_expr(self, expr);
        }
    }
}

/// The statements of `body` with every tail `return` sent to `dest`, or
/// `None` when the body does anything else with `return`.
fn convert(body: &[Stmt], dest: &Dest) -> Option<Vec<Stmt>> {
    let mut returns = Returns {
        count: 0,
        labels: false,
    };
    for stmt in body {
        returns.visit_stmt(stmt);
    }
    if returns.labels {
        return None;
    }
    let mut converted = 0;
    let out = tail(body.to_vec(), dest, &mut converted)?;
    (converted == returns.count).then_some(out)
}

fn tail(block: Vec<Stmt>, dest: &Dest, converted: &mut usize) -> Option<Vec<Stmt>> {
    let mut out = Vec::with_capacity(block.len());
    let mut iter = block.into_iter();
    while let Some(stmt) = iter.next() {
        match stmt {
            Stmt::Return { values, id } => {
                if iter.len() != 0 {
                    return None;
                }
                *converted += 1;
                match dest {
                    Dest::Return => out.push(Stmt::Return { values, id }),
                    Dest::Var(name) => {
                        let [value] = <[Expr; 1]>::try_from(values).ok()?;
                        out.push(assign((*name).to_string(), value, id));
                    }
                }
                return Some(out);
            }
            Stmt::If { data, id } => {
                let rest: Vec<Stmt> = iter.by_ref().collect();
                let mut data: IfData = *data;
                if data.else_branch.is_some() {
                    if !rest.is_empty() {
                        return None;
                    }
                } else {
                    // What follows runs when no branch was taken.
                    if rest.is_empty() {
                        return None;
                    }
                    data.else_branch = Some(rest);
                }
                data.then_branch = tail(data.then_branch, dest, converted)?;
                let mut else_ifs = Vec::with_capacity(data.else_if_branches.len());
                for (cond, branch) in data.else_if_branches {
                    else_ifs.push((cond, tail(branch, dest, converted)?));
                }
                data.else_if_branches = else_ifs;
                data.else_branch = Some(tail(data.else_branch?, dest, converted)?);
                out.push(Stmt::If {
                    data: Box::new(data),
                    id,
                });
                return Some(out);
            }
            other => out.push(other),
        }
    }
    // Falling off the end is only allowed after a call to `error`.
    match out.last() {
        Some(Stmt::Expr {
            expr: Expr::Call { callee, .. },
            ..
        }) if matches!(callee.as_ref(), Expr::Variable { name, .. } if name == "error") => {
            Some(out)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::Parser;

    fn inlined(source: &str) -> Vec<Stmt> {
        let (stmts, _) = Parser::new(source).parse_program().expect("syntax error");
        inline_value_blocks(stmts)
    }

    fn calls_closure(stmts: &[Stmt]) -> bool {
        struct Found(bool);
        impl AstVisitor for Found {
            fn visit_expr(&mut self, expr: &Expr) {
                if matches!(expr, Expr::Function { .. }) {
                    self.0 = true;
                }
                walk_expr(self, expr);
            }
        }
        let mut found = Found(false);
        for stmt in stmts {
            found.visit_stmt(stmt);
        }
        found.0
    }

    #[test]
    fn if_expression_in_a_local_becomes_branches() {
        let stmts = inlined("local a = 1\nlocal v = if a > 0 then a else -a");
        assert!(!calls_closure(&stmts));
        assert!(matches!(
            stmts[1],
            Stmt::Local {
                initializer: None,
                ..
            }
        ));
        assert!(matches!(stmts[2], Stmt::If { .. }));
    }

    #[test]
    fn a_local_that_the_branches_mention_is_left_alone() {
        let stmts = inlined("local v = 1\nlocal v = if v > 0 then v else 0");
        assert!(calls_closure(&stmts));
    }

    #[test]
    fn if_expression_inside_an_expression_is_left_alone() {
        let stmts = inlined("local a = 1\nlocal v = 1 + (if a > 0 then a else 0)");
        assert!(calls_closure(&stmts));
    }
}
