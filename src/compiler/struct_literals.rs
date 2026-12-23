//! Builds struct literals in place. `Name { x = a, y = b }` is a call of the
//! struct with a table, which copies the fields into a second table through
//! `__call` and a constructor. When `Name` is known to be a struct and the
//! fields are written in the call, the instance is built directly:
//!
//! ```text
//! V { x = a, y = 1 }
//!     =>  (function(__field_1)
//!             if __field_1 == nil then return (V({ x = __field_1, y = 1 })) end
//!             return (setmetatable({ x = __field_1, y = 1 }, V))
//!         end)(a)
//! ```
//!
//! MIR lowering turns that function into branches of the enclosing one. The
//! values are evaluated once, in the order they are written. A field that must
//! not be `nil` is tested, and when it is `nil` the original call takes over:
//! it fills in the default or raises the error.
//!
//! A literal is left alone when anything about it is uncertain: an unknown,
//! repeated or missing required field, a missing field whose default has to
//! run in the scope of the declaration, or a name that is not certain to be
//! the struct.

use std::collections::HashMap;

use crate::ast::expr::{Expr, Param, TableEntry};
use crate::ast::literal::Literal;
use crate::ast::matching::{MatchPool, StructField};
use crate::ast::node_id::NodeId;
use crate::ast::op::{BinOp, UnOp};
use crate::ast::pattern::AssignTarget;
use crate::ast::stmt::Stmt;
use crate::ast::visitor::{AstVisitor, walk_expr, walk_stmt};
use crate::ast::visitor_mut::{AstVisitorMut, walk_expr_mut, walk_stmt_mut};

/// Rewrites the struct literals in `stmts`. `matches` has the structs the
/// parser saw.
pub fn build_struct_literals(stmts: &mut [Stmt], matches: &MatchPool) {
    if matches.structs().next().is_none() {
        return;
    }
    let mut names = Names::default();
    for stmt in stmts.iter() {
        names.visit_stmt(stmt);
    }
    if names.bound.contains_key("setmetatable") {
        return;
    }
    let mut builder = Builder {
        matches,
        names,
        structs: HashMap::new(),
    };
    builder.block(stmts);
}

/// How often each name is declared or assigned in the program, and the names
/// whose metatable the program touches.
#[derive(Default)]
struct Names {
    bound: HashMap<String, usize>,
    metatable_used: Vec<String>,
}

impl Names {
    fn bind(&mut self, name: &str) {
        *self.bound.entry(name.to_string()).or_default() += 1;
    }

    fn bind_params(&mut self, params: &[Param]) {
        for param in params {
            self.bind(&param.name);
        }
    }

    fn bind_target(&mut self, target: &AssignTarget) {
        if let AssignTarget::Variable(name) = target {
            self.bind(name);
        }
    }

    /// Whether `name` means its one declaration wherever that is in scope,
    /// and still has the `__call` it was declared with.
    fn is_settled(&self, name: &str) -> bool {
        self.bound.get(name) == Some(&1) && !self.metatable_used.iter().any(|n| n == name)
    }
}

impl AstVisitor for Names {
    fn visit_stmt(&mut self, stmt: &Stmt) {
        match stmt {
            Stmt::Local { name, .. } => self.bind(name),
            Stmt::LocalMany { names, .. } => names.iter().for_each(|n| self.bind(n)),
            Stmt::Assign { target, .. } | Stmt::Increment { target, .. } => {
                self.bind_target(target);
            }
            Stmt::AssignMany { targets, .. } => targets.iter().for_each(|t| self.bind_target(t)),
            Stmt::Function { name, params, .. } => {
                if let Some(name) = name {
                    self.bind(name);
                }
                self.bind_params(params);
            }
            Stmt::For { vars, .. } => vars.iter().for_each(|v| self.bind(v)),
            Stmt::NumericFor { data, .. } => self.bind(&data.var),
            _ => {}
        }
        walk_stmt(self, stmt);
    }

    fn visit_expr(&mut self, expr: &Expr) {
        match expr {
            Expr::Function { params, .. } => self.bind_params(params),
            Expr::Call { callee, args, .. } => {
                let function = match callee.as_ref() {
                    Expr::Variable { name, .. } => name,
                    Expr::Member { field, .. } => field,
                    _ => "",
                };
                if matches!(function, "setmetatable" | "getmetatable")
                    && let Some(Expr::Variable { name, .. }) = args.first()
                {
                    self.metatable_used.push(name.clone());
                }
            }
            _ => {}
        }
        walk_expr(self, expr);
    }
}

/// A field of a struct in scope.
struct Field {
    decl: StructField,
    /// Its default, when that is the same wherever it is evaluated.
    default: Option<Expr>,
}

struct Builder<'a> {
    matches: &'a MatchPool,
    names: Names,
    /// The structs declared so far in the enclosing blocks.
    structs: HashMap<String, Vec<Field>>,
}

impl Builder<'_> {
    /// Rewrites a block. The structs it declares are known from their
    /// declaration to the end of the block.
    fn block(&mut self, stmts: &mut [Stmt]) {
        let mut declared = Vec::new();
        for stmt in stmts {
            self.visit_stmt_mut(stmt);
            if let Some((name, fields)) = self.struct_of(stmt) {
                self.structs.insert(name.clone(), fields);
                declared.push(name);
            }
        }
        for name in declared {
            self.structs.remove(&name);
        }
    }

    fn struct_of(&self, stmt: &Stmt) -> Option<(String, Vec<Field>)> {
        let Stmt::Local {
            name,
            initializer: Some(Expr::Call { args: thunks, .. }),
            id,
            ..
        } = stmt
        else {
            return None;
        };
        let decl = self.matches.get_struct(*id)?;
        if !self.names.is_settled(name) {
            return None;
        }
        // The declaration is a call that is given one function per default.
        let mut thunks = thunks.iter();
        let fields = decl
            .fields
            .iter()
            .map(|field| Field {
                decl: field.clone(),
                default: if field.has_default {
                    thunks.next().and_then(thunk_value).and_then(self_contained)
                } else {
                    None
                },
            })
            .collect();
        Some((name.clone(), fields))
    }

    fn build(&self, expr: &Expr) -> Option<Expr> {
        let Expr::Call { callee, args, id } = expr else {
            return None;
        };
        let (Expr::Variable { name, .. }, [Expr::Table { entries, .. }]) =
            (callee.as_ref(), args.as_slice())
        else {
            return None;
        };
        let fields = self.structs.get(name)?;

        let mut values: Vec<Option<Expr>> = fields.iter().map(|_| None).collect();
        let mut params = Vec::new();
        let mut given = Vec::new();
        let mut missing: Option<Expr> = None;
        for entry in entries {
            let key = entry.key.as_ref()?;
            let index = fields.iter().position(|f| f.decl.name == *key)?;
            if values[index].is_some() {
                return None;
            }
            let field = &fields[index].decl;
            let needs_value = field.is_required() || field.has_default;
            if let Expr::Literal { value, .. } = &entry.value {
                if needs_value && matches!(value, Literal::Nil) {
                    return None;
                }
                values[index] = Some(entry.value.clone());
                continue;
            }
            let param = format!("__field_{}", params.len() + 1);
            if needs_value && !is_never_nil(&entry.value) {
                let is_nil = binary(variable(&param), BinOp::Eq, Expr::nil());
                missing = Some(match missing {
                    Some(test) => binary(test, BinOp::Or, is_nil),
                    None => is_nil,
                });
            }
            values[index] = Some(variable(&param));
            params.push(Param::new(param, None, false));
            given.push(entry.value.clone());
        }

        // Every field is set, in the order of the declaration, as the
        // constructor does.
        let mut built = Vec::with_capacity(fields.len());
        for (field, value) in fields.iter().zip(values) {
            let value = match value {
                Some(value) => value,
                None if field.decl.has_default => self_contained(field.default.as_ref()?)?,
                None if field.decl.optional => Expr::nil(),
                None => return None,
            };
            built.push(TableEntry {
                key: Some(field.decl.name.clone()),
                computed: None,
                value,
            });
        }

        let mut body = Vec::new();
        if let Some(condition) = missing {
            let table = Expr::Table {
                entries: built.clone(),
                id: NodeId::next(),
            };
            body.push(Stmt::if_stmt(
                condition,
                vec![return_first(call(name, vec![table]))],
                Vec::new(),
                None,
                NodeId::next(),
            ));
        }
        let table = Expr::Table {
            entries: built,
            id: NodeId::next(),
        };
        let instance = call("setmetatable", vec![table, variable(name)]);
        if params.is_empty() {
            return Some(first_value(instance));
        }
        body.push(return_first(instance));
        Some(Expr::Call {
            callee: Box::new(Expr::Function {
                params,
                body,
                id: NodeId::next(),
            }),
            args: given,
            id: *id,
        })
    }
}

impl AstVisitorMut for Builder<'_> {
    fn visit_stmt_mut(&mut self, stmt: &mut Stmt) {
        match stmt {
            Stmt::Function { body, .. } => self.block(body),
            Stmt::If { data, .. } => {
                self.visit_expr_mut(&mut data.condition);
                self.block(&mut data.then_branch);
                for (condition, branch) in &mut data.else_if_branches {
                    self.visit_expr_mut(condition);
                    self.block(branch);
                }
                if let Some(branch) = &mut data.else_branch {
                    self.block(branch);
                }
            }
            Stmt::For { source, body, .. } => {
                self.visit_expr_mut(source);
                self.block(body);
            }
            Stmt::NumericFor { data, .. } => {
                self.visit_expr_mut(&mut data.start);
                self.visit_expr_mut(&mut data.end);
                if let Some(step) = &mut data.step {
                    self.visit_expr_mut(step);
                }
                self.block(&mut data.body);
            }
            Stmt::While {
                condition, body, ..
            } => {
                self.visit_expr_mut(condition);
                self.block(body);
            }
            // A struct of the body is not known in the condition, which only
            // leaves a literal there as it is.
            Stmt::Repeat {
                body, condition, ..
            } => {
                self.block(body);
                self.visit_expr_mut(condition);
            }
            other => walk_stmt_mut(self, other),
        }
    }

    fn visit_expr_mut(&mut self, expr: &mut Expr) {
        if let Expr::Function { body, .. } = expr {
            self.block(body);
            return;
        }
        walk_expr_mut(self, expr);
        if let Some(built) = self.build(expr) {
            *expr = built;
        }
    }
}

/// The expression a default's function returns.
fn thunk_value(thunk: &Expr) -> Option<&Expr> {
    let Expr::Function { body, .. } = thunk else {
        return None;
    };
    match body.as_slice() {
        [Stmt::Return { values, .. }] if values.len() == 1 => values.first(),
        _ => None,
    }
}

/// A copy of `expr` when it reads no variable and calls nothing: literals and
/// tables of them. It can be evaluated anywhere.
fn self_contained(expr: &Expr) -> Option<Expr> {
    match expr {
        Expr::Literal { value, .. } => Some(Expr::Literal {
            value: value.clone(),
            id: NodeId::next(),
        }),
        Expr::Unary {
            op: UnOp::Neg,
            expr,
            ..
        } if matches!(
            expr.as_ref(),
            Expr::Literal {
                value: Literal::Int(_) | Literal::Float(_),
                ..
            }
        ) =>
        {
            Some(Expr::Unary {
                op: UnOp::Neg,
                expr: Box::new(self_contained(expr)?),
                id: NodeId::next(),
            })
        }
        Expr::Table { entries, .. } => {
            let entries = entries
                .iter()
                .map(|entry| {
                    if entry.computed.is_some() {
                        return None;
                    }
                    Some(TableEntry {
                        key: entry.key.clone(),
                        computed: None,
                        value: self_contained(&entry.value)?,
                    })
                })
                .collect::<Option<Vec<_>>>()?;
            Some(Expr::Table {
                entries,
                id: NodeId::next(),
            })
        }
        _ => None,
    }
}

/// Whether `expr` is certain not to be `nil`.
fn is_never_nil(expr: &Expr) -> bool {
    match expr {
        Expr::Literal { value, .. } => !matches!(value, Literal::Nil),
        Expr::Table { .. } | Expr::Function { .. } => true,
        _ => false,
    }
}

fn variable(name: &str) -> Expr {
    Expr::Variable {
        name: name.to_string(),
        id: NodeId::next(),
    }
}

fn binary(left: Expr, op: BinOp, right: Expr) -> Expr {
    Expr::Binary {
        left: Box::new(left),
        op,
        right: Box::new(right),
        id: NodeId::next(),
    }
}

fn call(name: &str, args: Vec<Expr>) -> Expr {
    Expr::Call {
        callee: Box::new(variable(name)),
        args,
        id: NodeId::next(),
    }
}

fn first_value(expr: Expr) -> Expr {
    Expr::Paren {
        expr: Box::new(expr),
        id: NodeId::next(),
    }
}

fn return_first(expr: Expr) -> Stmt {
    Stmt::Return {
        values: vec![first_value(expr)],
        id: NodeId::next(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::parse;

    const DECL: &str = "local function f() return 1 end
struct V { x: number, y: number = 0, z: number = f(), s: string? }
";

    /// Whether the last statement of `source` still calls the struct with a
    /// table and nothing else.
    fn left_alone(source: &str) -> bool {
        let mut parsed = parse(source).expect("syntax error");
        build_struct_literals(&mut parsed.stmts, &parsed.matches);
        let last = parsed.stmts.last().expect("a statement");
        let Stmt::Return { values, .. } = last else {
            panic!("expected a return, got {last:?}");
        };
        matches!(&values[0], Expr::Call { callee, .. }
            if matches!(callee.as_ref(), Expr::Variable { .. }))
    }

    #[test]
    fn literals_with_known_fields_are_built_in_place() {
        for literal in [
            "V { x = 1, z = 2 }",
            "V { z = f(), x = f() }",
            "V { x = 1, y = f(), z = 2, s = f() }",
            "V { [\"x\"] = 1, z = 2 }",
        ] {
            assert!(!left_alone(&format!("{DECL}return {literal}")), "{literal}");
        }
    }

    #[test]
    fn uncertain_literals_are_left_alone() {
        for literal in [
            "V { x = 1 }",               // the default of `z` calls a local
            "V { z = 1 }",               // `x` is missing
            "V { x = nil, z = 1 }",      // and here
            "V { x = 1, z = 2, w = 3 }", // `w` is unknown
            "V { x = 1, x = 2, z = 3 }",
            "V { x = 1, z = 2, 3 }",
            "V { x = 1, z = 2, [f()] = 3 }",
        ] {
            assert!(left_alone(&format!("{DECL}return {literal}")), "{literal}");
        }
        for before in [
            "local V = f",
            "setmetatable(V, {})",
            "local function setmetatable() end",
            "local function g(V) end",
        ] {
            let source = format!("{DECL}{before}\nreturn V {{ x = 1, z = 2 }}");
            assert!(left_alone(&source), "{before}");
        }
        assert!(left_alone(
            "do struct V { x: number } end return V { x = 1 }"
        ));
    }
}
