//! Walks the syntax tree, builds symbol tables and coordinates semantic passes.

use std::collections::HashSet;

use crate::ast::attr::{Attribute, AttributeArg, AttributePool};
use crate::ast::expr::{Expr, OPTIONAL_CHAIN_VALUE, Param};
use crate::ast::literal::Literal;
use crate::ast::matching::MatchPool;
use crate::ast::pattern::AssignTarget;
use crate::ast::span::SpanPool;
use crate::ast::stmt::Stmt;
use crate::diagnostics::diagnostic::Diagnostic;
use crate::diagnostics::error_code::ErrorCode;
use crate::diagnostics::span::Span;
use crate::sema::infer::resolve_local_many_slot;
use crate::sema::modules::require_target;
use crate::sema::scope::{ScopeKind, ScopeManager};
use crate::sema::symbol::{Symbol, SymbolKind};
use crate::sema::type_env::required_params;
use crate::sema::types::NeyukiType;

/// Built-in globals recognized by semantic analysis without per-compile heap
/// allocations. Must stay strictly sorted for `binary_search`.
const BUILTIN_GLOBALS: &[&str] = &[
    "Result",
    "_G",
    "_VERSION",
    "assert",
    "assert_type",
    "asserttype",
    "bit",
    "bit32",
    "buffer",
    "checktype",
    "collectgarbage",
    "coroutine",
    "debug",
    "error",
    "false",
    "float",
    "getmetatable",
    "int",
    "ipairs",
    "json",
    "math",
    "next",
    "nil",
    "os",
    "pairs",
    "pcall",
    "print",
    "rawequal",
    "rawget",
    "rawlen",
    "rawset",
    "require",
    "select",
    "setmetatable",
    "string",
    "table",
    "task",
    "tonumber",
    "tostring",
    "true",
    "try",
    "type",
    "typeof",
    "utf8",
    "warn",
    "xpcall",
];

pub struct SemanticAnalyzer<'a> {
    pub source: &'a str,
    pub scope_mgr: ScopeManager,
    pub diagnostics: Vec<Diagnostic>,
    pub known_globals: HashSet<String>,
    pub undeclared: HashSet<String>,
    pub(super) current_return_type: Option<NeyukiType>,
    /// The declared return type of the function a `?` returns from. Unlike
    /// `current_return_type` it also holds inside `if` and `match`
    /// expressions, which the parser writes as functions called on the spot.
    pub(super) try_return_type: Option<NeyukiType>,
    /// Set while the callee of a call is a function called on the spot.
    called_on_the_spot: bool,
    /// The declaration the built-in `Result` stands for.
    pub(super) result_enum: std::rc::Rc<crate::ast::matching::EnumDecl>,
    pub(super) current_line: u32,
    pub(super) spans: Option<&'a SpanPool>,
    pub(super) attributes: Option<&'a AttributePool>,
    pub(super) matches: Option<&'a MatchPool>,
    /// Strict mode: closed typed records, declared type names.
    pub(super) strict: bool,
    /// The file being checked, which `require` in it is resolved from. Empty
    /// when there is none, and then other files' types are not looked up.
    pub(super) path: String,
    /// The files read so far for the types they export.
    pub(super) modules: crate::sema::modules::ModuleCache,
}

impl<'a> SemanticAnalyzer<'a> {
    pub fn new(source: &'a str) -> Self {
        Self {
            source,
            scope_mgr: ScopeManager::new(),
            diagnostics: Vec::new(),
            known_globals: HashSet::new(),
            undeclared: HashSet::new(),
            current_return_type: None,
            try_return_type: None,
            called_on_the_spot: false,
            result_enum: crate::sema::enums::result_enum(),
            current_line: 1,
            spans: None,
            attributes: None,
            matches: None,
            strict: false,
            path: String::new(),
            modules: Default::default(),
        }
    }

    /// Names the file being checked, so the types of the files it requires
    /// can be looked up (see `sema::modules`).
    pub fn with_path(mut self, path: &str) -> Self {
        self.path = path.to_string();
        self
    }

    /// Turns strict mode on or off (see `sema::strict`).
    pub fn with_strict(mut self, strict: bool) -> Self {
        self.strict = strict;
        self
    }

    /// Uses the parser's node positions to place diagnostics; without them
    /// every diagnostic points at line 1.
    pub fn with_spans(mut self, spans: &'a SpanPool) -> Self {
        self.spans = Some(spans);
        self
    }

    /// Attaches parsed statement/declaration attributes (`@allow`, `@deprecated`, etc.).
    pub fn with_attributes(mut self, attributes: &'a AttributePool) -> Self {
        self.attributes = Some(attributes);
        self
    }

    /// Attaches the parsed `enum` and `match` statements, which the tree only
    /// holds in lowered form.
    pub fn with_matches(mut self, matches: &'a MatchPool) -> Self {
        self.matches = Some(matches);
        self
    }

    fn stmt_attrs(&self, stmt: &Stmt) -> &[Attribute] {
        self.attributes
            .map(|pool| pool.get(stmt.node_id()))
            .unwrap_or(&[])
    }

    pub(super) fn allows_rule(&self, stmt: &Stmt, rule: &str) -> bool {
        self.stmt_attrs(stmt)
            .iter()
            .any(|attr| attr.name == "allow" && attr.has_ident_arg(rule))
    }

    fn deprecated_reason(&self, stmt: &Stmt) -> Option<String> {
        self.stmt_attrs(stmt)
            .iter()
            .find(|attr| attr.name == "deprecated")
            .map(|attr| attr.first_string_arg().unwrap_or("").to_string())
    }

    fn validate_stmt_attributes(&mut self, stmt: &Stmt) {
        let attrs = self.stmt_attrs(stmt).to_vec();
        for attr in attrs {
            let span = if attr.span.start.line > 0 {
                self.diagnostic_span(attr.span)
            } else {
                Span::line(self.current_line)
            };
            if attr.name == "allow" && attr.args.is_empty() {
                let diag = Diagnostic::warning("attribute '@allow' expects at least one rule name")
                    .with_code(ErrorCode::W0007)
                    .with_label(span, "missing rule argument, e.g. '@allow(unused)'");
                self.diagnostics.push(diag);
            } else if attr.name == "deprecated"
                && !attr.args.is_empty()
                && !matches!(
                    attr.args.first(),
                    Some(AttributeArg::Literal(Literal::String(_)))
                )
            {
                let diag = Diagnostic::warning(
                    "attribute '@deprecated' expects an optional string message",
                )
                .with_code(ErrorCode::W0007)
                .with_label(span, "expected string literal reason");
                self.diagnostics.push(diag);
            }
        }
    }

    fn is_known_global(&self, name: &str) -> bool {
        BUILTIN_GLOBALS.binary_search(&name).is_ok()
            || self.known_globals.contains(name)
            || name.starts_with("__")
    }

    pub fn analyze_program(&mut self, statements: &[Stmt]) {
        self.analyze_block(statements);
        self.flush_remaining_unused();
    }

    pub(super) fn analyze_block(&mut self, statements: &[Stmt]) {
        // Pre-pass: declare type aliases first, so annotations may name an
        // alias declared further down (and aliases may refer to each other).
        for stmt in statements {
            if let Stmt::TypeAlias {
                name,
                ty,
                name_span,
                ..
            } = stmt
            {
                self.declare_type_alias(stmt, name, ty, *name_span);
            }
        }

        self.declare_structs(statements);
        self.declare_enums(statements);

        // Pre-pass: hoist function declarations in current scope for mutual recursion & forward references
        for stmt in statements {
            if let Stmt::Function {
                name: Some(fn_name),
                is_const,
                is_global,
                params,
                return_type,
                body,
                ..
            } = stmt
                && !fn_name.contains('.')
            {
                self.hoist_function(
                    stmt,
                    fn_name,
                    *is_const,
                    *is_global,
                    params,
                    return_type.as_deref(),
                    body,
                );
            }
        }

        let mut unreachable = false;
        for stmt in statements {
            if unreachable {
                if !self.allows_rule(stmt, "unreachable") {
                    self.warn_unreachable(stmt);
                }
                continue;
            }

            self.analyze_stmt(stmt);

            if matches!(
                stmt,
                Stmt::Return { .. } | Stmt::Break { .. } | Stmt::Continue { .. }
            ) {
                unreachable = true;
            }
        }
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn hoist_function(
        &mut self,
        stmt: &Stmt,
        fn_name: &str,
        is_const: bool,
        is_global: bool,
        params: &[Param],
        return_type: Option<&str>,
        body: &[Stmt],
    ) {
        self.enter_stmt(stmt);
        let span = self.find_ident_span(fn_name);
        let ret_ty = return_type.map(|t| self.parse_ty(t));
        let fn_type = self.build_function_type(params, body, ret_ty);
        let mut sym = Symbol::new(
            fn_name.to_string(),
            SymbolKind::Function,
            is_const,
            Some(fn_type),
            span,
        );
        sym.num_params = Some(params.iter().filter(|p| !p.variadic).count());
        sym.min_params = Some(required_params(params, |t| self.parse_ty(t)));
        sym.is_vararg = params.iter().any(|p| p.variadic);
        sym.allow_unused = self.allows_rule(stmt, "unused");
        sym.deprecated = self.deprecated_reason(stmt);
        if is_global {
            let _ = self.scope_mgr.define_global(sym);
            self.known_globals.insert(fn_name.to_string());
        } else {
            let _ = self.scope_mgr.define(sym);
        }
    }

    fn analyze_stmt(&mut self, stmt: &Stmt) {
        self.enter_stmt(stmt);
        self.validate_stmt_attributes(stmt);
        let allow_unused = self.allows_rule(stmt, "unused");
        let allow_shadow = self.allows_rule(stmt, "shadow");
        let deprecated = self.deprecated_reason(stmt);
        match stmt {
            Stmt::Local {
                name,
                is_const,
                is_global,
                type_name,
                initializer,
                ..
            } => {
                // A name bound by a `match` pattern knows where it is written,
                // and its guard no longer reads it (see `PatternBinding`).
                let binding = self.matches.and_then(|m| m.get_binding(stmt.node_id()));
                if let Some(decl) = self.matches.and_then(|m| m.get_struct(stmt.node_id())) {
                    self.analyze_struct_decl(
                        decl,
                        initializer.as_ref(),
                        allow_unused,
                        allow_shadow,
                        deprecated,
                    );
                    return;
                }
                let span = match binding {
                    Some(binding) => self.diagnostic_span(binding.span),
                    None => self.find_ident_span(name),
                };
                let allow_unused = allow_unused || binding.is_some_and(|b| b.used_in_guard);
                self.analyze_local(
                    name,
                    span,
                    *is_const,
                    *is_global,
                    type_name.as_deref(),
                    initializer.as_ref(),
                    allow_unused,
                    allow_shadow,
                    deprecated,
                );
                if let Some(decl) = self.matches.and_then(|m| m.get_enum(stmt.node_id()))
                    && let Some(sym) = self.scope_mgr.lookup_mut(name)
                {
                    sym.enum_decl = Some(decl.clone());
                }
                if let Some(module) = initializer.as_ref().and_then(require_target)
                    && let Some(sym) = self.scope_mgr.lookup_mut(name)
                {
                    sym.required_module = Some(module);
                }
            }
            Stmt::LocalMany {
                names,
                is_const,
                is_global,
                initializers,
                ..
            } => {
                self.analyze_local_many(
                    names,
                    *is_const,
                    *is_global,
                    initializers,
                    allow_unused,
                    allow_shadow,
                );
            }
            Stmt::Assign { target, value, .. } => {
                self.analyze_expr(value);
                self.check_assign_target(target, value);
            }
            Stmt::AssignMany {
                targets, values, ..
            } => {
                self.analyze_assign_many(targets, values);
            }
            Stmt::Increment { target, .. } => {
                self.analyze_increment(target);
            }
            Stmt::Function {
                name,
                is_const,
                is_global,
                params,
                return_type,
                body,
                ..
            } => {
                let ret_ty = return_type.as_deref().map(|t| self.parse_ty(t));
                if let Some(t) = return_type.as_deref() {
                    self.check_type_names(t);
                }
                if let Some((object, _)) = name.as_deref().and_then(|n| n.split_once('.')) {
                    // `function t.f()` and `function t:m()` store into a
                    // field of `t`; they read `t` and declare nothing.
                    self.read_variable(object);
                } else if let Some(fn_name) = name {
                    let span = self.find_ident_span(fn_name);
                    if !*is_global && !allow_shadow {
                        self.check_shadowing(fn_name, span);
                    }

                    let fn_type = self.build_function_type(params, body, ret_ty.clone());
                    let mut sym = Symbol::new(
                        fn_name.clone(),
                        SymbolKind::Function,
                        *is_const,
                        Some(fn_type),
                        span,
                    );
                    sym.num_params = Some(params.iter().filter(|p| !p.variadic).count());
                    sym.min_params = Some(required_params(params, |t| self.parse_ty(t)));
                    sym.is_vararg = params.iter().any(|p| p.variadic);
                    sym.allow_unused = allow_unused;
                    sym.deprecated = deprecated;
                    if *is_global {
                        let _ = self.scope_mgr.define_global(sym);
                        self.known_globals.insert(fn_name.clone());
                    } else {
                        let _ = self.scope_mgr.define(sym);
                    }
                }

                // Analyze function body with its own scope
                self.scope_mgr.enter_scope(ScopeKind::Function);
                let prev_ret = self.current_return_type.clone();
                let prev_try = std::mem::replace(&mut self.try_return_type, ret_ty.clone());
                self.current_return_type = ret_ty;

                for (index, param) in params.iter().enumerate() {
                    let self_ty = self.method_self_type(name.as_deref(), params, index);
                    self.define_param(param, self_ty);
                }

                self.analyze_block(body);

                self.check_unused_symbols();
                self.current_return_type = prev_ret;
                self.try_return_type = prev_try;
            }
            Stmt::If { data, .. } => {
                if let Some(decl) = self.matches.and_then(|m| m.get_match(stmt.node_id())) {
                    self.check_match(stmt, decl);
                }
                self.analyze_if_stmt(data);
            }
            Stmt::While {
                condition, body, ..
            } => {
                self.analyze_expr(condition);
                self.scope_mgr.enter_scope(ScopeKind::Loop);
                self.analyze_block(body);
                self.check_unused_symbols();
            }
            Stmt::Repeat {
                body, condition, ..
            } => {
                self.scope_mgr.enter_scope(ScopeKind::Loop);
                self.analyze_block(body);
                self.analyze_expr(condition);
                self.check_unused_symbols();
            }
            Stmt::NumericFor { data, .. } => {
                self.analyze_expr(&data.start);
                self.analyze_expr(&data.end);
                if let Some(s) = &data.step {
                    self.analyze_expr(s);
                }
                self.scope_mgr.enter_scope(ScopeKind::Loop);
                let span = self.find_ident_span(&data.var);
                let mut sym = Symbol::new(
                    data.var.clone(),
                    SymbolKind::Variable,
                    false,
                    Some(NeyukiType::Number),
                    span,
                );
                sym.used = true; // loop variable is automatically considered used
                let _ = self.scope_mgr.define(sym);
                self.analyze_block(&data.body);
                self.check_unused_symbols();
            }
            Stmt::For {
                vars, source, body, ..
            } => {
                self.analyze_expr(source);
                self.scope_mgr.enter_scope(ScopeKind::Loop);
                for v in vars {
                    let span = self.find_ident_span(v);
                    let mut sym = Symbol::new(v.clone(), SymbolKind::Variable, false, None, span);
                    sym.used = true;
                    let _ = self.scope_mgr.define(sym);
                }
                self.analyze_block(body);
                self.check_unused_symbols();
            }
            Stmt::Return { values: exprs, .. } => {
                self.analyze_return(exprs);
            }
            // Declared by the pre-pass of the block that holds it.
            Stmt::TypeAlias { ty, .. } => self.check_type_names(ty),
            Stmt::Break { .. } | Stmt::Continue { .. } | Stmt::Goto { .. } | Stmt::Label { .. } => {
            }
            Stmt::Expr { expr: e, .. } | Stmt::Defer { call: e, .. } => {
                self.analyze_expr(e);
            }
        }
    }

    /// Declares a parameter in the current (function) scope.
    /// Declares a parameter. `fallback` is its type when it has no
    /// annotation (the struct a method's `self` belongs to).
    fn define_param(&mut self, param: &Param, fallback: Option<NeyukiType>) {
        let span = self.find_ident_span(&param.name);
        if let Some(t) = param.type_name.as_deref() {
            self.check_type_names(t);
        }
        let decl_ty = param
            .type_name
            .as_deref()
            .map(|t| self.parse_ty(t))
            .or(fallback);
        let mut sym = Symbol::new(
            param.name.clone(),
            SymbolKind::Parameter,
            false,
            decl_ty,
            span,
        );
        sym.declared_as = param.type_name.clone();
        let _ = self.scope_mgr.define(sym);
    }

    fn check_assign_target(&mut self, target: &AssignTarget, value: &Expr) {
        match target {
            AssignTarget::Variable(name) => {
                let span = self.find_ident_span(name);
                let val_type = self.infer_expr_type(value);
                let conflict = self
                    .scope_mgr
                    .lookup(name)
                    .and_then(|sym| sym.declared_type.as_ref())
                    .is_some_and(|declared| self.nominal_conflict(&val_type, declared));

                if let Some(sym) = self.scope_mgr.lookup_mut(name) {
                    sym.assigned_count += 1;
                    sym.used = true;
                    if sym.is_const {
                        let diag = Diagnostic::error(format!(
                            "cannot reassign to const variable '{}'",
                            name
                        ))
                        .with_code(ErrorCode::E0002)
                        .with_label(span, "cannot reassign to a const variable")
                        .with_secondary_label(sym.span, "defined as const here");
                        self.diagnostics.push(diag);
                    } else if let Some(decl_type) = &sym.declared_type
                        && val_type != NeyukiType::Any
                        && (conflict || !val_type.is_assignable_to(decl_type))
                    {
                        let diag = Diagnostic::error(format!(
                            "type mismatch in assignment to '{}': expected '{}', found '{}'",
                            name,
                            decl_type.display_name(),
                            val_type.display_name()
                        ))
                        .with_code(ErrorCode::E0003)
                        .with_label(
                            span,
                            format!(
                                "expected '{}', found '{}'",
                                decl_type.display_name(),
                                val_type.display_name()
                            ),
                        );
                        self.diagnostics.push(diag);
                    } else if let Some(decl_type) = &sym.declared_type {
                        // Assigning a value that cannot be nil narrows an
                        // optional variable (`x = x ?? default`) until the
                        // next assignment. Branches are not merged, so this
                        // only ever removes diagnostics.
                        let non_nil = decl_type.narrow_non_nil();
                        let has_val = !matches!(val_type, NeyukiType::Any | NeyukiType::Nil);
                        sym.inferred_type = if has_val
                            && matches!(non_nil, NeyukiType::Union(_))
                            && val_type.is_assignable_to(&non_nil)
                        {
                            val_type
                        } else if has_val && val_type.is_assignable_to(&non_nil) {
                            non_nil
                        } else {
                            decl_type.clone()
                        };
                    } else {
                        sym.inferred_type = val_type;
                    }
                } else if !self.is_known_global(name) {
                    self.undeclared.insert(name.to_string());
                    let diag = Diagnostic::error(format!(
                        "variable '{}' is used before declaration",
                        name
                    ))
                    .with_code(ErrorCode::E0001)
                    .with_label(span, "not found in this scope")
                    .with_help(format!("declare 'local {} = ...' before using it", name));
                    self.diagnostics.push(diag);
                }
            }
            AssignTarget::Member { object, field } => {
                self.analyze_expr(object);
                self.check_field_write(object, field, Some(value));
                let span = self.find_ident_span(field);
                self.check_field_access(object, field, span);
            }
            AssignTarget::Index { object, index } => {
                self.analyze_expr(object);
                self.analyze_expr(index);
            }
        }
    }

    /// Marks `name` used, or reports it when nothing by that name exists.
    fn read_variable(&mut self, name: &str) {
        let span = self.find_ident_span(name);
        if let Some(sym) = self.scope_mgr.lookup_mut(name) {
            sym.used = true;
            if let Some(reason) = sym.deprecated.clone() {
                let decl_span = sym.span;
                let msg = if reason.is_empty() {
                    format!("use of deprecated '{}'", name)
                } else {
                    format!("use of deprecated '{}': {}", name, reason)
                };
                let diag = Diagnostic::warning(msg)
                    .with_code(ErrorCode::W0008)
                    .with_label(span, "deprecated symbol referenced here")
                    .with_secondary_label(decl_span, "marked '@deprecated' here");
                self.diagnostics.push(diag);
            }
        } else if !self.is_known_global(name) {
            self.undeclared.insert(name.to_string());
            let diag = Diagnostic::error(format!("cannot find variable '{}' in this scope", name))
                .with_code(ErrorCode::E0001)
                .with_label(span, "not found in this scope")
                .with_help(format!(
                    "declare 'local {} = ...' before accessing it",
                    name
                ));
            self.diagnostics.push(diag);
        }
    }

    pub(super) fn analyze_expr(&mut self, expr: &Expr) {
        match expr {
            Expr::Variable { name, .. } => self.read_variable(name),
            Expr::Call { callee, args, .. } => {
                // Optional chaining (`a?.b`, `a?:m()`) desugars to an IIFE
                // taking `__opt`; analyze its body with the non-nil base type.
                if let Expr::Function { params, body, .. } = callee.as_ref()
                    && let Some(first) = params.first()
                    && first.name == OPTIONAL_CHAIN_VALUE
                    && first.type_name.is_none()
                    && !args.is_empty()
                {
                    for a in args {
                        self.analyze_expr(a);
                    }
                    let inferred = self.infer_expr_type(&args[0]).narrow_non_nil();
                    let declared = self
                        .declared_type_of(&args[0])
                        .map(|(ty, label)| (crate::sema::strict::strip_optional(ty), label));
                    let prev_ret = self.current_return_type.take();
                    self.scope_mgr.enter_scope(ScopeKind::Function);
                    let mut sym = Symbol::new(
                        OPTIONAL_CHAIN_VALUE.to_string(),
                        SymbolKind::Parameter,
                        false,
                        declared.as_ref().map(|(ty, _)| ty.clone()),
                        self.find_expr_span(&args[0]),
                    );
                    sym.declared_as = declared.as_ref().map(|(_, label)| label.clone());
                    let opt_ty = if !matches!(inferred, NeyukiType::Any | NeyukiType::Never) {
                        inferred
                    } else {
                        declared.as_ref().map_or(inferred, |(ty, _)| ty.clone())
                    };
                    sym.inferred_type = opt_ty;
                    sym.allow_unused = true;
                    let _ = self.scope_mgr.define(sym);
                    for p in &params[1..] {
                        self.define_param(p, None);
                    }
                    self.analyze_block(body);
                    let _ = self.scope_mgr.exit_scope();
                    self.current_return_type = prev_ret;
                    return;
                }
                self.called_on_the_spot = matches!(callee.as_ref(), Expr::Function { .. });
                self.analyze_expr(callee);
                for a in args {
                    self.analyze_expr(a);
                }
                self.check_call_site(callee, args);
                self.check_struct_construction(callee, args);
            }
            Expr::MethodCall { object, args, .. } => {
                self.analyze_expr(object);
                for a in args {
                    self.analyze_expr(a);
                }
            }
            Expr::Member { object, field, .. } => {
                self.analyze_expr(object);
                self.check_field_read(expr, object, field);
                if self.strict {
                    let span = self.find_expr_span(expr);
                    self.check_field_access(object, field, span);
                }
            }
            Expr::Index { object, index, .. } => {
                self.analyze_expr(object);
                self.analyze_expr(index);
            }
            Expr::Unary { expr, .. } | Expr::Paren { expr, .. } => {
                self.analyze_expr(expr);
            }
            Expr::Try { expr: inner, .. } => {
                self.analyze_expr(inner);
                self.check_try(expr, inner);
            }
            Expr::Binary { left, right, .. } => {
                self.analyze_expr(left);
                self.analyze_expr(right);
            }
            Expr::Table { entries, .. } => {
                for entry in entries {
                    if let Some(key) = &entry.computed {
                        self.analyze_expr(key);
                    }
                    self.analyze_expr(&entry.value);
                }
            }
            Expr::Function { params, body, .. } => {
                // A function expression keeps no return annotation, so its
                // returns are not checked against the enclosing function's.
                let prev_ret = self.current_return_type.take();
                let prev_try = self.try_return_type.clone();
                if !std::mem::take(&mut self.called_on_the_spot) {
                    self.try_return_type = None;
                }
                self.scope_mgr.enter_scope(ScopeKind::Function);
                for param in params {
                    self.define_param(param, None);
                }
                self.analyze_block(body);
                self.check_unused_symbols();
                self.current_return_type = prev_ret;
                self.try_return_type = prev_try;
            }
            Expr::Interp { parts, .. } => {
                for part in parts {
                    if let crate::ast::expr::InterpPart::Expr(e) = part {
                        self.analyze_expr(e);
                    }
                }
            }
            Expr::Vararg { .. } => {
                self.scope_mgr.mark_used("...");
            }
            Expr::Literal { .. } => {}
        }
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn analyze_local(
        &mut self,
        name: &str,
        span: Span,
        is_const: bool,
        is_global: bool,
        type_name: Option<&str>,
        initializer: Option<&Expr>,
        allow_unused: bool,
        allow_shadow: bool,
        deprecated: Option<String>,
    ) {
        if !is_global && !allow_shadow {
            self.check_shadowing(name, span);
        }

        if let Some(t) = type_name {
            self.check_type_names(t);
        }
        let declared_type = type_name.map(|t| self.parse_ty(t));

        let mut sym = Symbol::new(
            name.to_string(),
            SymbolKind::Variable,
            is_const,
            declared_type.clone(),
            span,
        );
        sym.declared_as = type_name.map(str::to_string);
        sym.allow_unused = allow_unused;
        sym.deprecated = deprecated;
        if let Some(init) = initializer {
            let init_type = self.infer_expr_type(init);
            sym.inferred_type = if let Some(decl_type) = &declared_type {
                let non_nil = decl_type.narrow_non_nil();
                let has_val = !matches!(init_type, NeyukiType::Any | NeyukiType::Nil);
                if has_val
                    && matches!(non_nil, NeyukiType::Union(_))
                    && self.assignable(&init_type, &non_nil)
                {
                    init_type
                } else if has_val && self.assignable(&init_type, &non_nil) {
                    non_nil
                } else {
                    decl_type.clone()
                }
            } else {
                init_type
            };
        }
        if is_global {
            if let Err(orig_span) = self.scope_mgr.define_global(sym) {
                let diag = Diagnostic::error(format!("duplicate global variable '{}'", name))
                    .with_code(ErrorCode::E0005)
                    .with_label(span, "redefined here")
                    .with_secondary_label(orig_span, "previous definition was here");
                self.diagnostics.push(diag);
            }
            self.known_globals.insert(name.to_string());
        } else if let Err(orig_span) = self.scope_mgr.define(sym) {
            let diag = Diagnostic::error(format!(
                "duplicate local variable '{}' in the same scope",
                name
            ))
            .with_code(ErrorCode::E0005)
            .with_label(span, "redefined here")
            .with_secondary_label(orig_span, "previous definition was here");
            self.diagnostics.push(diag);
        }

        if let Some(init) = initializer {
            self.analyze_expr(init);
            let init_type = self.infer_expr_type(init);
            if let Some(decl_type) = &declared_type
                && init_type != NeyukiType::Any
                && !self.assignable(&init_type, decl_type)
            {
                let diag = Diagnostic::error(format!(
                    "type mismatch: variable '{}' declared as '{}' but initialized with '{}'",
                    name,
                    decl_type.display_name(),
                    init_type.display_name()
                ))
                .with_code(ErrorCode::E0003)
                .with_label(
                    span,
                    format!(
                        "expected '{}', found '{}'",
                        decl_type.display_name(),
                        init_type.display_name()
                    ),
                )
                .with_help(format!(
                    "ensure the assigned value matches '{}'",
                    decl_type.display_name()
                ));
                self.diagnostics.push(diag);
            }
        }
    }

    #[inline(never)]
    fn analyze_local_many(
        &mut self,
        names: &[String],
        is_const: bool,
        is_global: bool,
        initializers: &[Expr],
        allow_unused: bool,
        allow_shadow: bool,
    ) {
        let inferred_inits: Vec<NeyukiType> = initializers
            .iter()
            .map(|e| self.infer_expr_type(e))
            .collect();
        for (i, name) in names.iter().enumerate() {
            let span = self.find_ident_span(name);
            if !is_global && !allow_shadow {
                self.check_shadowing(name, span);
            }

            let mut sym = Symbol::new(name.clone(), SymbolKind::Variable, is_const, None, span);
            sym.allow_unused = allow_unused;
            if let Some(init_ty) = resolve_local_many_slot(&inferred_inits, i) {
                sym.inferred_type = init_ty;
            }
            if is_global {
                if let Err(orig_span) = self.scope_mgr.define_global(sym) {
                    let diag = Diagnostic::error(format!("duplicate global variable '{}'", name))
                        .with_code(ErrorCode::E0005)
                        .with_label(span, "redefined here")
                        .with_secondary_label(orig_span, "previous definition was here");
                    self.diagnostics.push(diag);
                }
                self.known_globals.insert(name.clone());
            } else if let Err(orig_span) = self.scope_mgr.define(sym) {
                let diag = Diagnostic::error(format!(
                    "duplicate local variable '{}' in the same scope",
                    name
                ))
                .with_code(ErrorCode::E0005)
                .with_label(span, "redefined here")
                .with_secondary_label(orig_span, "previous definition was here");
                self.diagnostics.push(diag);
            }
        }
        for init in initializers {
            self.analyze_expr(init);
        }
    }

    #[inline(never)]
    fn analyze_assign_many(&mut self, targets: &[AssignTarget], values: &[Expr]) {
        for v in values {
            self.analyze_expr(v);
        }
        for (i, t) in targets.iter().enumerate() {
            if let Some(v) = values.get(i) {
                self.check_assign_target(t, v);
            } else {
                self.check_assign_target(t, &Expr::nil());
            }
        }
    }

    #[inline(never)]
    fn analyze_increment(&mut self, target: &AssignTarget) {
        match target {
            AssignTarget::Variable(name) => {
                let span = self.find_ident_span(name);
                if let Some(sym) = self.scope_mgr.lookup_mut(name) {
                    sym.used = true;
                    if sym.is_const {
                        let diag = Diagnostic::error(format!(
                            "cannot increment const variable '{}'",
                            name
                        ))
                        .with_code(ErrorCode::E0002)
                        .with_label(span, "cannot mutate a const variable")
                        .with_secondary_label(sym.span, "defined as const here");
                        self.diagnostics.push(diag);
                    }
                } else if !self.is_known_global(name) {
                    self.undeclared.insert(name.to_string());
                    let diag = Diagnostic::error(format!("variable '{}' is not declared", name))
                        .with_code(ErrorCode::E0001)
                        .with_label(span, "cannot increment undeclared variable");
                    self.diagnostics.push(diag);
                }
            }
            AssignTarget::Member { object, field } => {
                self.analyze_expr(object);
                self.check_field_write(object, field, None);
                let span = self.find_ident_span(field);
                self.check_field_access(object, field, span);
            }
            AssignTarget::Index { object, index } => {
                self.analyze_expr(object);
                self.analyze_expr(index);
            }
        }
    }

    #[inline(never)]
    fn analyze_return(&mut self, exprs: &[Expr]) {
        for e in exprs {
            self.analyze_expr(e);
        }
        if let Some(expected_ret) = &self.current_return_type {
            if exprs.is_empty() {
                if *expected_ret != NeyukiType::Nil && *expected_ret != NeyukiType::Any {
                    let span = Span::line(self.current_line);
                    let diag = Diagnostic::error(format!(
                        "empty return in function declared to return '{}'",
                        expected_ret.display_name()
                    ))
                    .with_code(ErrorCode::E0003)
                    .with_label(
                        span,
                        format!("expected return of type '{}'", expected_ret.display_name()),
                    );
                    self.diagnostics.push(diag);
                }
            } else {
                let expected: Vec<NeyukiType> = match expected_ret {
                    NeyukiType::Record(fields)
                        if fields.first().is_some_and(|(name, _)| name == "_0") =>
                    {
                        fields.iter().map(|(_, ty)| ty.clone()).collect()
                    }
                    other => vec![other.clone()],
                };
                let spreads = matches!(
                    exprs.last(),
                    Some(Expr::Call { .. } | Expr::MethodCall { .. } | Expr::Vararg { .. })
                );
                for (index, want) in expected.iter().enumerate() {
                    if spreads && index + 1 >= exprs.len() {
                        break;
                    }
                    let (actual_ret, span) = match exprs.get(index) {
                        Some(expr) => (self.infer_expr_type(expr), self.find_expr_span(expr)),
                        None => (
                            NeyukiType::Nil,
                            self.find_expr_span(&exprs[exprs.len() - 1]),
                        ),
                    };
                    if actual_ret != NeyukiType::Any && !self.assignable(&actual_ret, want) {
                        let diag = Diagnostic::error(format!(
                            "type mismatch: function declared with return type '{}' returns '{}'",
                            want.display_name(),
                            actual_ret.display_name()
                        ))
                        .with_code(ErrorCode::E0003)
                        .with_label(
                            span,
                            format!(
                                "expected '{}', found '{}'",
                                want.display_name(),
                                actual_ret.display_name()
                            ),
                        );
                        self.diagnostics.push(diag);
                        break;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_builtin_globals_sorted_and_recognized() {
        assert!(
            BUILTIN_GLOBALS.windows(2).all(|w| w[0] < w[1]),
            "BUILTIN_GLOBALS must be strictly sorted for binary_search"
        );
        let analyzer = SemanticAnalyzer::new("");
        for &name in BUILTIN_GLOBALS {
            assert!(
                analyzer.is_known_global(name),
                "expected builtin global '{name}' to be recognized"
            );
        }
        assert!(analyzer.is_known_global("__custom_internal"));
        assert!(!analyzer.is_known_global("definitely_not_a_global"));
    }
}
