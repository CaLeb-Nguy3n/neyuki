//! What the source of `enum` and `match` statements said. The parser lowers
//! both to plain tables and `if` chains, so the checker reads their variants
//! and patterns from here.

use std::collections::HashMap;
use std::rc::Rc;

use crate::ast::literal::Literal;
use crate::ast::node_id::NodeId;
use crate::ast::span::Span;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnumVariant {
    pub name: String,
    pub fields: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnumDecl {
    pub name: String,
    /// Declared with `export enum`, so a module's users may name it as a
    /// type (`mod.Shape`).
    pub exported: bool,
    pub variants: Vec<EnumVariant>,
}

impl EnumDecl {
    pub fn variant(&self, name: &str) -> Option<&EnumVariant> {
        self.variants.iter().find(|v| v.name == name)
    }
}

/// One field of a `struct` declaration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StructField {
    pub name: String,
    /// The annotation as written, `None` for an untyped field.
    pub ty: Option<String>,
    /// Whether the field may be left out: its type is `T?`, so it defaults
    /// to `nil`.
    pub optional: bool,
    /// Whether the declaration gives a default value (`y: number = 0`).
    pub has_default: bool,
    /// Where the field name is written.
    pub span: Span,
}

impl StructField {
    /// Whether a construction must give the field a value.
    pub fn is_required(&self) -> bool {
        !self.optional && !self.has_default
    }
}

/// A `struct Name { ... }` declaration: a fixed set of fields, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StructDecl {
    pub name: String,
    pub exported: bool,
    pub fields: Vec<StructField>,
    /// Where the struct name is written.
    pub name_span: Span,
}

impl StructDecl {
    pub fn field(&self, name: &str) -> Option<&StructField> {
        self.fields.iter().find(|f| f.name == name)
    }

    /// The fields as a record type, `{ x: number, label: string? }`, for
    /// tooling that wants a struct's shape as plain type text.
    pub fn record_type(&self) -> String {
        if self.fields.is_empty() {
            return "{}".to_string();
        }
        let fields: Vec<String> = self
            .fields
            .iter()
            .map(|f| format!("{}: {}", f.name, f.ty.as_deref().unwrap_or("any")))
            .collect();
        format!("{{ {} }}", fields.join(", "))
    }
}

/// An argument of a variant pattern.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PatternArg {
    /// `_` or a name: any value.
    Any,
    Literal(Literal),
    /// A computed value such as `1 + n`, or any other pattern that fits only
    /// some values (a range, an or-pattern, a nested variant).
    Computed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pattern {
    /// A name, which binds any value.
    Binding(String),
    /// `_` inside another pattern: any value, bound to nothing.
    Any,
    Literal(Literal),
    /// `lo..hi`: every number from `lo` to `hi`, both included. Both are `Int`
    /// or `Float` literals with `lo <= hi`.
    Range {
        lo: Literal,
        hi: Literal,
    },
    /// `A | B | C`: a value that fits any alternative. At least two.
    Or(Vec<Pattern>),
    /// `Point { x, y = py }`: an instance of that struct whose named fields
    /// fit their patterns. Fields the pattern doesn't name are not looked at.
    Struct {
        name: String,
        fields: Vec<(String, Pattern)>,
    },
    /// A computed value such as `1 + n`, known only when the program runs.
    Computed,
    Variant {
        /// `None` for `Some(v)`, which matches that variant of any enum.
        enum_name: Option<String>,
        variant: String,
        /// `None` for `Shape.Circle` without parentheses, which also matches
        /// a value equal to that field.
        args: Option<Vec<PatternArg>>,
    },
}

impl Pattern {
    /// Whether the pattern fits every value: a name or `_`, or an or-pattern
    /// with one of those as an alternative.
    pub fn is_catch_all(&self) -> bool {
        match self {
            Pattern::Binding(_) | Pattern::Any => true,
            Pattern::Or(alts) => alts.iter().any(Pattern::is_catch_all),
            _ => false,
        }
    }

    /// Whether the pattern, or an alternative of it, names an enum variant.
    pub fn has_variant(&self) -> bool {
        match self {
            Pattern::Variant { .. } => true,
            Pattern::Or(alts) => alts.iter().any(Pattern::has_variant),
            _ => false,
        }
    }

    /// The alternatives of an or-pattern, or the pattern itself.
    pub fn alternatives(&self) -> &[Pattern] {
        match self {
            Pattern::Or(alts) => alts,
            _ => std::slice::from_ref(self),
        }
    }
}

/// Orders two number literals (`Int` or `Float`) by value.
pub fn compare_numbers(a: &Literal, b: &Literal) -> Option<std::cmp::Ordering> {
    use num_traits::ToPrimitive;
    match (a, b) {
        (Literal::Int(a), Literal::Int(b)) => Some(a.cmp(b)),
        (Literal::Int(a), Literal::Float(b)) => a.to_f64()?.partial_cmp(b),
        (Literal::Float(a), Literal::Int(b)) => a.partial_cmp(&b.to_f64()?),
        (Literal::Float(a), Literal::Float(b)) => a.partial_cmp(b),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatchCase {
    pub pattern: Pattern,
    pub guarded: bool,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatchDecl {
    /// `match` and the matched expression.
    pub span: Span,
    /// The cases in the order they are tried, without `case _`.
    pub cases: Vec<MatchCase>,
    /// Every `default` and `case _`. Wherever it is written, the last one runs
    /// when no case matched and the others never do.
    pub defaults: Vec<Span>,
}

/// A name a pattern binds. The parser lowers it to a local at the top of the
/// case body and replaces it in the guard, so neither says where the name is
/// written or that the guard reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PatternBinding {
    pub span: Span,
    pub used_in_guard: bool,
}

/// Side table from the statements `enum` and `match` were lowered to, to what
/// they declared, mirroring `AttributePool`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MatchPool {
    enums: HashMap<NodeId, Rc<EnumDecl>>,
    structs: HashMap<NodeId, Rc<StructDecl>>,
    matches: HashMap<NodeId, MatchDecl>,
    bindings: HashMap<NodeId, PatternBinding>,
}

impl MatchPool {
    pub fn insert_enum(&mut self, id: NodeId, decl: EnumDecl) {
        self.enums.insert(id, Rc::new(decl));
    }

    pub fn insert_struct(&mut self, id: NodeId, decl: StructDecl) {
        self.structs.insert(id, Rc::new(decl));
    }

    pub fn insert_match(&mut self, id: NodeId, decl: MatchDecl) {
        self.matches.insert(id, decl);
    }

    pub fn insert_binding(&mut self, id: NodeId, span: Span) {
        let binding = PatternBinding {
            span,
            used_in_guard: false,
        };
        self.bindings.insert(id, binding);
    }

    pub fn mark_used_in_guard(&mut self, id: NodeId) {
        if let Some(binding) = self.bindings.get_mut(&id) {
            binding.used_in_guard = true;
        }
    }

    pub fn get_enum(&self, id: NodeId) -> Option<&Rc<EnumDecl>> {
        self.enums.get(&id)
    }

    pub fn get_struct(&self, id: NodeId) -> Option<&Rc<StructDecl>> {
        self.structs.get(&id)
    }

    /// Every struct declaration with the id of the statement it was lowered to.
    pub fn structs(&self) -> impl Iterator<Item = (NodeId, &Rc<StructDecl>)> {
        self.structs.iter().map(|(id, decl)| (*id, decl))
    }

    pub fn get_match(&self, id: NodeId) -> Option<&MatchDecl> {
        self.matches.get(&id)
    }

    /// The pattern name that the local `id` was lowered from.
    pub fn get_binding(&self, id: NodeId) -> Option<&PatternBinding> {
        self.bindings.get(&id)
    }
}
