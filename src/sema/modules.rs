//! Types across files: `mod.T` in an annotation, where `mod` was bound by
//! `local mod = require("...")`.
//!
//! The checker reads the required file (and only parses it: the file is not
//! analyzed, and what it requires itself is not followed) for what it
//! exports: `export type`, `export struct` and `export enum`. An exported
//! alias is expanded in the context of its own file, so the names it uses
//! mean what they mean there. A struct or an enum stays a type of its own,
//! named `mod.T`. A name the file does not export is an error (`E0007`).
//!
//! A module that cannot be found or parsed, or a qualified name whose head
//! is not a `require` binding, is left unchecked, as before.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;

use crate::ast::expr::Expr;
use crate::ast::literal::Literal;
use crate::ast::matching::EnumDecl;
use crate::ast::stmt::Stmt;
use crate::ast::ty::TypeExpr;
use crate::sema::analyzer::SemanticAnalyzer;
use crate::sema::scope::StructInfo;
use crate::sema::types::NeyukiType;

/// How large a required file the checker reads.
const MAX_MODULE_BYTES: u64 = 4 * 1024 * 1024;
/// How many names one exported alias may expand to.
const EXPANSION_BUDGET: usize = 512;

enum NominalDecl {
    Struct(StructInfo),
    Enum(Rc<EnumDecl>),
}

/// What one module declares at its top level.
pub(super) struct ModuleTypes {
    /// The name the first binding of the module used. Every struct and enum
    /// of the module is named through it, so two bindings of one file name
    /// one type.
    head: String,
    aliases: HashMap<String, TypeExpr>,
    exported_aliases: HashSet<String>,
    /// Structs and enums by name, with whether they are exported and their shape.
    nominal: HashMap<String, (bool, NominalDecl)>,
}

/// The modules the checker has read so far.
#[derive(Default)]
pub(super) struct ModuleCache {
    /// By the string given to `require`.
    by_request: RefCell<HashMap<String, Option<Rc<ModuleTypes>>>>,
    /// By the file that string resolved to.
    by_file: RefCell<HashMap<String, Rc<ModuleTypes>>>,
}

/// What a qualified type name stands for.
pub(super) enum Qualified {
    /// An exported alias, expanded.
    Alias(TypeExpr),
    /// An exported struct or enum, by its canonical name.
    Nominal(String),
    /// Not an exported type of the module; the text is for a help line.
    Unknown(String),
}

/// `require("module")` as the string it loads.
pub(super) fn require_target(expr: &Expr) -> Option<String> {
    let Expr::Call { callee, args, .. } = expr else {
        return None;
    };
    let Expr::Variable { name, .. } = callee.as_ref() else {
        return None;
    };
    if name != "require" {
        return None;
    }
    match args.first() {
        Some(Expr::Literal {
            value: Literal::String(module),
            ..
        }) => Some(module.clone()),
        _ => None,
    }
}

/// Rebuilds `ty` with each named type replaced by `f`'s answer for it.
fn rewrite(ty: &TypeExpr, f: &mut impl FnMut(&str) -> TypeExpr) -> TypeExpr {
    match ty {
        TypeExpr::Named(name) => f(name),
        TypeExpr::Optional(inner) => TypeExpr::Optional(Box::new(rewrite(inner, f))),
        TypeExpr::Array(inner) => TypeExpr::Array(Box::new(rewrite(inner, f))),
        TypeExpr::Tuple(items) => TypeExpr::Tuple(items.iter().map(|t| rewrite(t, f)).collect()),
        TypeExpr::Union(items) => TypeExpr::Union(items.iter().map(|t| rewrite(t, f)).collect()),
        TypeExpr::Record(fields) => TypeExpr::Record(
            fields
                .iter()
                .map(|(k, v)| (k.clone(), rewrite(v, f)))
                .collect(),
        ),
        TypeExpr::Table { key, val } => TypeExpr::Table {
            key: Box::new(rewrite(key, f)),
            val: Box::new(rewrite(val, f)),
        },
        TypeExpr::Function { params, ret } => TypeExpr::Function {
            params: params.iter().map(|t| rewrite(t, f)).collect(),
            ret: Box::new(rewrite(ret, f)),
        },
        TypeExpr::Nil | TypeExpr::Never | TypeExpr::Any => ty.clone(),
    }
}

impl ModuleTypes {
    fn parse(source: &str, head: &str) -> Option<Self> {
        let parsed = crate::compiler::parse(source).ok()?;
        let mut types = ModuleTypes {
            head: head.to_string(),
            aliases: HashMap::new(),
            exported_aliases: HashSet::new(),
            nominal: HashMap::new(),
        };
        for stmt in &parsed.stmts {
            match stmt {
                Stmt::TypeAlias {
                    name, ty, exported, ..
                } => {
                    types.aliases.insert(name.clone(), TypeExpr::parse(ty));
                    if *exported {
                        types.exported_aliases.insert(name.clone());
                    }
                }
                Stmt::Local { name, .. } => {
                    let id = stmt.node_id();
                    if let Some(decl) = parsed.matches.get_struct(id) {
                        let info = StructInfo {
                            decl: decl.clone(),
                            methods: crate::sema::structs::methods_of(&parsed.stmts, name),
                        };
                        types
                            .nominal
                            .insert(name.clone(), (decl.exported, NominalDecl::Struct(info)));
                    } else if let Some(decl) = parsed.matches.get_enum(id) {
                        types.nominal.insert(
                            name.clone(),
                            (decl.exported, NominalDecl::Enum(decl.clone())),
                        );
                    }
                }
                _ => {}
            }
        }
        Some(types)
    }

    /// `ty`, written in this module, as it reads from outside: aliases
    /// expanded, structs and enums named through the module, anything else
    /// that is not a built-in type left as `any`.
    fn expand(&self, ty: &TypeExpr, active: &mut Vec<String>, budget: &mut usize) -> TypeExpr {
        rewrite(ty, &mut |name| {
            if let Some(alias) = self.aliases.get(name) {
                if active.iter().any(|a| a == name) || *budget == 0 {
                    return TypeExpr::Any;
                }
                *budget -= 1;
                active.push(name.to_string());
                let expanded = self.expand(alias, active, budget);
                active.pop();
                return expanded;
            }
            if let Some((exported, _)) = self.nominal.get(name) {
                return if *exported {
                    TypeExpr::Named(format!("{}.{}", self.head, name))
                } else {
                    TypeExpr::Any
                };
            }
            let builtin = !matches!(
                NeyukiType::from_ast_type(&TypeExpr::Named(name.to_string())),
                NeyukiType::Custom(_)
            );
            if builtin || name.eq_ignore_ascii_case("function") {
                TypeExpr::Named(name.to_string())
            } else {
                TypeExpr::Any
            }
        })
    }

    fn resolve(&self, module: &str, name: &str) -> Qualified {
        if self.exported_aliases.contains(name) {
            let ty = TypeExpr::Named(name.to_string());
            let mut budget = EXPANSION_BUDGET;
            return Qualified::Alias(self.expand(&ty, &mut Vec::new(), &mut budget));
        }
        match self.nominal.get(name) {
            Some((true, _)) => return Qualified::Nominal(format!("{}.{}", self.head, name)),
            Some((false, _)) => {
                return Qualified::Unknown(format!(
                    "'{}' is declared in {:?} but not exported; declare it with 'export'",
                    name, module
                ));
            }
            None => {}
        }
        if self.aliases.contains_key(name) {
            return Qualified::Unknown(format!(
                "'{}' is declared in {:?} but not exported; declare it with 'export type'",
                name, module
            ));
        }
        let mut exported: Vec<&str> = self
            .exported_aliases
            .iter()
            .map(String::as_str)
            .chain(
                self.nominal
                    .iter()
                    .filter(|(_, (exported, _))| *exported)
                    .map(|(n, _)| n.as_str()),
            )
            .collect();
        exported.sort_unstable();
        if exported.is_empty() {
            Qualified::Unknown(format!("{:?} exports no types", module))
        } else {
            Qualified::Unknown(format!(
                "the types {:?} exports are: {}",
                module,
                exported.join(", ")
            ))
        }
    }
}

impl<'a> SemanticAnalyzer<'a> {
    /// The source of the module `request`, with a key naming the file.
    fn module_source(&self, request: &str) -> Option<(String, String)> {
        if request.starts_with("@neyuki/") {
            let (_, source) = crate::vm::libs::BUNDLED_LIBRARIES
                .iter()
                .find(|(path, _)| *path == request)?;
            return Some((request.to_string(), (*source).to_string()));
        }
        if self.path.is_empty() {
            return None;
        }
        let requester = std::fs::canonicalize(Path::new(&self.path)).ok()?;
        let file = crate::lsp::modules::resolve_module_file(&requester, request)?;
        let meta = std::fs::metadata(&file).ok()?;
        if !meta.is_file() || meta.len() > MAX_MODULE_BYTES {
            return None;
        }
        let source = std::fs::read_to_string(&file).ok()?;
        Some((file.to_string_lossy().into_owned(), source))
    }

    fn module_types(&self, request: &str, head: &str) -> Option<Rc<ModuleTypes>> {
        if let Some(known) = self.modules.by_request.borrow().get(request) {
            return known.clone();
        }
        let loaded = self.module_source(request).and_then(|(key, source)| {
            if let Some(types) = self.modules.by_file.borrow().get(&key) {
                return Some(types.clone());
            }
            let types = Rc::new(ModuleTypes::parse(&source, head)?);
            self.modules.by_file.borrow_mut().insert(key, types.clone());
            Some(types)
        });
        self.modules
            .by_request
            .borrow_mut()
            .insert(request.to_string(), loaded.clone());
        loaded
    }

    /// What `name`, a qualified `mod.T`, stands for, or `None` when it can't
    /// be known: `mod` is not bound by `require`, or the file can't be read.
    pub(super) fn resolve_qualified(&self, name: &str) -> Option<Qualified> {
        let (head, type_name) = name.split_once('.')?;
        if head.is_empty() || type_name.is_empty() || type_name.contains('.') {
            return None;
        }
        let request = self.scope_mgr.lookup(head)?.required_module.as_deref()?;
        let module = self.module_types(request, head)?;
        Some(module.resolve(request, type_name))
    }

    /// The canonical name and field/method info of an exported `mod.Struct`.
    pub(super) fn resolve_module_struct(&self, name: &str) -> Option<(String, StructInfo)> {
        let (head, type_name) = name.split_once('.')?;
        if head.is_empty() || type_name.is_empty() || type_name.contains('.') {
            return None;
        }
        let request = self.scope_mgr.lookup(head)?.required_module.as_deref()?;
        let module = self.module_types(request, head)?;
        match module.nominal.get(type_name)? {
            (true, NominalDecl::Struct(info)) => {
                Some((format!("{}.{}", module.head, type_name), info.clone()))
            }
            _ => None,
        }
    }

    /// The canonical name and variants of an exported `mod.Enum`.
    pub(super) fn resolve_module_enum(&self, name: &str) -> Option<(String, Rc<EnumDecl>)> {
        let (head, type_name) = name.split_once('.')?;
        if head.is_empty() || type_name.is_empty() || type_name.contains('.') {
            return None;
        }
        let request = self.scope_mgr.lookup(head)?.required_module.as_deref()?;
        let module = self.module_types(request, head)?;
        match module.nominal.get(type_name)? {
            (true, NominalDecl::Enum(decl)) => {
                Some((format!("{}.{}", module.head, type_name), decl.clone()))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::diagnostics::severity::Severity;

    /// The errors of `source` as a file next to `tests/fixtures/modules/`,
    /// so `require("typed")` finds `typed.nyk` there.
    fn errors(source: &str) -> Vec<String> {
        let path = format!(
            "{}/tests/fixtures/modules/counter.nyk",
            env!("CARGO_MANIFEST_DIR")
        );
        crate::lint::lint_source_in(source, &path)
            .into_iter()
            .filter(|d| d.severity == Severity::Error)
            .map(|d| d.message)
            .collect()
    }

    const HEAD: &str = "local t = require(\"typed\")\n";

    #[test]
    fn exported_types_are_usable_through_the_module() {
        let body = "\
local p: t.Point = { x = 1, y = 2 }
local i: t.Id = \"a\"
local h: t.Holder = { at = p, hidden = { secret = \"s\" }, id = 3 }
local e: t.Shape = t.Shape.Circle(1)
local s: t.Shape? = nil
local q: t.Pair = t.Pair { a = 1, b = 2 }
local function f(a: t.Point, k: number): t.Point
    return { x = a.x * k, y = a.y * k }
end
return p, i, h, e, s, q, f
";
        assert_eq!(errors(&format!("{HEAD}{body}")), Vec::<String>::new());
        assert_eq!(
            errors(&format!("--!strict\n{HEAD}{body}")),
            Vec::<String>::new()
        );
    }

    #[test]
    fn values_are_checked_against_the_resolved_type() {
        let errs = errors(&format!("{HEAD}local p: t.Point = 5\nreturn p"));
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(errs[0].contains("initialized with 'int'"), "{errs:?}");
        let errs = errors(&format!(
            "{HEAD}local p: t.Point = {{ x = \"a\", y = 2 }}\nreturn p"
        ));
        assert_eq!(errs.len(), 1, "{errs:?}");
        let errs = errors(&format!("{HEAD}local i: t.Id = true\nreturn i"));
        assert_eq!(errs.len(), 1, "{errs:?}");
        // A type the module did not export is read in the module's own
        // terms, not the importer's: `Hidden` is a record there.
        let src = format!(
            "{HEAD}type Hidden = number\nlocal h: t.Holder = {{ at = {{ x = 1, y = 1 }}, hidden = 1, id = 1 }}\nreturn h"
        );
        assert_eq!(errors(&src).len(), 1);
        let src = format!(
            "{HEAD}type Hidden = number\nlocal h: t.Holder = {{ at = {{ x = 1, y = 1 }}, hidden = {{ secret = \"s\" }}, id = 1 }}\nreturn h"
        );
        assert_eq!(errors(&src), Vec::<String>::new());
        let src = format!("{HEAD}local function f(): t.Point\n    return 1\nend\nreturn f");
        assert_eq!(errors(&src).len(), 1);
    }

    #[test]
    fn an_unknown_exported_type_is_an_error() {
        let errs = errors(&format!("{HEAD}local q: t.Nope = 1\nreturn q"));
        assert_eq!(errs, vec!["unknown type 't.Nope'"]);
        let errs = errors(&format!("--!strict\n{HEAD}local q: t.Nope = 1\nreturn q"));
        assert_eq!(errs, vec!["unknown type 't.Nope'"]);
        // Declared in the module, but not exported.
        let errs = errors(&format!("{HEAD}local q: t.Hidden = 1\nreturn q"));
        assert_eq!(errs, vec!["unknown type 't.Hidden'"]);
        let errs = errors(&format!("{HEAD}local q: t.Private = 1\nreturn q"));
        assert_eq!(errs, vec!["unknown type 't.Private'"]);
        // Parameters, returns and nested positions.
        let src = format!(
            "{HEAD}local function f(a: t.Nope, b: {{ t.Gone }}): t.Lost\n    return a, b\nend\nreturn f"
        );
        assert_eq!(errors(&src).len(), 3);
    }

    #[test]
    fn structs_and_enums_of_a_module_are_types_of_their_own() {
        let errs = errors(&format!("{HEAD}local s: t.Shape = 5\nreturn s"));
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(errs[0].contains("declared as 't.Shape'"), "{errs:?}");
        let errs = errors(&format!("{HEAD}local p: t.Pair = \"x\"\nreturn p"));
        assert_eq!(errs.len(), 1, "{errs:?}");
        let errs = errors(&format!(
            "{HEAD}local function f(p: t.Pair)\n    local s: t.Shape = p\n    return s\nend\nreturn f"
        ));
        assert_eq!(errs.len(), 1, "{errs:?}");
        let src = format!("{HEAD}local function f(s: t.Shape)\n    return s\nend\nreturn f(5)");
        assert_eq!(
            errors(&src),
            vec!["type mismatch: argument is 'int', but the parameter is 't.Shape'"]
        );
    }

    #[test]
    fn two_bindings_of_one_module_share_their_types() {
        let src = "local a = require(\"typed\")\nlocal b = require(\"typed\")\nlocal function mk(): a.Shape\n    return a.Shape.Empty\nend\nlocal v: b.Shape = mk()\nreturn v";
        assert_eq!(errors(src), Vec::<String>::new());
    }

    #[test]
    fn what_cannot_be_resolved_is_not_checked() {
        let src = "local m = require(\"no_such_module_here\")\nlocal x: m.T = 5\nreturn x";
        assert_eq!(errors(src), Vec::<String>::new());
        let src = "local m = {}\nlocal x: m.T = 5\nreturn x";
        assert_eq!(errors(src), Vec::<String>::new());
        // Without a file there is nothing to read.
        let src = format!("{HEAD}local q: t.Nope = 1\nreturn q");
        let none: Vec<_> = crate::lint::lint_source(&src)
            .into_iter()
            .filter(|d| d.severity == Severity::Error)
            .collect();
        assert!(none.is_empty(), "{none:?}");
    }

    #[test]
    fn bundled_modules_resolve_too() {
        let head = "local log = require(\"@neyuki/log\")\n";
        let errs = errors(&format!("{head}local r: log.Nope = 1\nreturn r"));
        assert_eq!(errs, vec!["unknown type 'log.Nope'"]);
        let errs = errors(&format!("{head}local r: log.LogRecord = 5\nreturn r"));
        assert_eq!(errs.len(), 1, "{errs:?}");
    }

    #[test]
    fn imported_struct_fields_and_enum_values_are_checked() {
        let src = format!(
            "{HEAD}\
local p: t.Pair = t.Pair {{ a = 1, b = 2 }}
local bad_read = p.bogus
p.a = \"bad\"
local bad_ctor = t.Pair {{ a = 1, z = 2 }}
local bad_num: number = t.Shape.Empty
return p, bad_read, bad_ctor, bad_num
"
        );
        let errs = errors(&src);
        assert_eq!(errs.len(), 4, "{errs:?}");
    }
}
