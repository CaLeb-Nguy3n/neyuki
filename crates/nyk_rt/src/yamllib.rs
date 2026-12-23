//! Native YAML 1.2 reading and writing backing `@neyuki/yaml`, ported from
//! the VM's `src/vm/libs/yaml.rs`.
//!
//! Parsing uses `saphyr-parser` (pure-Rust YAML 1.2 event stream) and builds
//! runtime values directly according to the YAML 1.2 Core Schema. Integers
//! of any size stay exact. Anchors, aliases and merge keys (`<<`) enforce the
//! VM's depth, node-count and expansion caps.

use std::collections::{HashMap, HashSet};

use num_bigint::BigInt;
use num_traits::{Num, ToPrimitive};
use saphyr_parser::{Event, Parser, ScalarStyle, Span, Tag};

use crate::args::{arg, array, bool_arg, bytes_of, opt_int_arg, str_arg, table_of};
use crate::{
    NykVal, TAG_BIGINT, TAG_BOOL, TAG_FLOAT, TAG_INT, TAG_NIL, TAG_STRING, TAG_TABLE, Table,
    bigint, jsonlib, tablelib, to_text,
};

type Res = Result<Vec<NykVal>, String>;

/// Maximum container nesting depth during decode and encode.
const MAX_DEPTH: usize = 128;

/// Maximum total materialized nodes across a stream (including expanded
/// aliases and merge keys) to stop Billion Laughs memory exhaustion.
const MAX_NODES: usize = 250_000;

/// Maximum number of alias expansions allowed in a single YAML stream.
const MAX_ALIAS_EXPANSIONS: usize = 10_000;

/// Maximum output size for `yaml.encode`, matching `json` and `toml`.
const MAX_OUTPUT: usize = 64 * 1024 * 1024;

pub(crate) fn null(_args: &[NykVal]) -> Res {
    Ok(vec![jsonlib::null_sentinel()])
}

pub(crate) fn decode(args: &[NykVal]) -> Res {
    let bytes = str_arg(args, 0, "text")?;
    let text = std::str::from_utf8(bytes).map_err(|_| "text must be valid UTF-8".to_string())?;
    let keep_null = bool_arg(args, 1, "keepNull")?;
    Ok(vec![decode_single(text, keep_null)?])
}

pub(crate) fn decode_all(args: &[NykVal]) -> Res {
    let bytes = str_arg(args, 0, "text")?;
    let text = std::str::from_utf8(bytes).map_err(|_| "text must be valid UTF-8".to_string())?;
    let keep_null = bool_arg(args, 1, "keepNull")?;
    Ok(vec![decode_all_str(text, keep_null)?])
}

pub(crate) fn encode(args: &[NykVal]) -> Res {
    let value = arg(args, 0);
    let indent = opt_int_arg(args, 1, "indent", 2)?;
    if !(1..=8).contains(&indent) {
        return Err("indent must be an integer between 1 and 8".to_string());
    }
    let sort_keys = match args.get(2) {
        None => true,
        Some(&v) if v.tag == TAG_NIL => true,
        _ => bool_arg(args, 2, "sortKeys")?,
    };
    let mut encoder = Encoder {
        out: String::new(),
        indent: indent as usize,
        sort_keys,
        open: Vec::new(),
    };
    encoder.root(value)?;
    Ok(vec![NykVal::string(encoder.out.as_bytes())])
}

// ---------------------------------------------------------------------------
// decode
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum YamlNode {
    Null,
    Bool(bool),
    Int(i64),
    BigInt(BigInt),
    Float(f64),
    String(String),
    Seq(Vec<YamlNode>),
    Map(Vec<(YamlKey, YamlNode)>),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum YamlKey {
    Str(String),
    Int(i64),
    BigInt(BigInt),
    Bool(bool),
    /// Non-integer finite float stored by canonical IEEE-754 bits (`-0.0` normalized to `0.0`).
    Float(u64),
}

impl YamlKey {
    fn from_node(node: YamlNode, span: Span) -> Result<Self, String> {
        match node {
            YamlNode::String(s) => Ok(YamlKey::Str(s)),
            YamlNode::Int(i) => Ok(YamlKey::Int(i)),
            YamlNode::BigInt(b) => Ok(YamlKey::BigInt(b)),
            YamlNode::Bool(b) => Ok(YamlKey::Bool(b)),
            YamlNode::Float(f) => {
                if f.is_nan() {
                    return Err(at(span, "YAML mapping key cannot be NaN"));
                }
                if f.is_finite() && f.fract() == 0.0 && f.abs() < i64::MAX as f64 {
                    return Ok(YamlKey::Int(f as i64));
                }
                let normalized = if f == 0.0 { 0.0 } else { f };
                Ok(YamlKey::Float(normalized.to_bits()))
            }
            YamlNode::Null => Err(at(span, "YAML mapping key cannot be null")),
            YamlNode::Seq(_) | YamlNode::Map(_) => {
                Err(at(span, "YAML mapping keys must be scalar values"))
            }
        }
    }

    fn into_value(self) -> NykVal {
        match self {
            YamlKey::Str(s) => NykVal::string(s.as_bytes()),
            YamlKey::Int(i) => NykVal::int(i),
            YamlKey::BigInt(b) => bigint::value(b),
            YamlKey::Bool(b) => NykVal::bool(b),
            YamlKey::Float(bits) => NykVal::float(f64::from_bits(bits)),
        }
    }

    fn display(&self) -> String {
        match self {
            YamlKey::Str(s) => s.clone(),
            YamlKey::Int(i) => i.to_string(),
            YamlKey::BigInt(b) => b.to_string(),
            YamlKey::Bool(b) => b.to_string(),
            YamlKey::Float(bits) => f64::from_bits(*bits).to_string(),
        }
    }
}

fn at(span: Span, message: impl AsRef<str>) -> String {
    format!(
        "YAML error at line {}, column {}: {}",
        span.start.line(),
        span.start.col() + 1,
        message.as_ref()
    )
}

enum MapKeySlot {
    Regular(YamlKey),
    Merge,
}

enum Frame {
    Seq {
        anchor: usize,
        items: Vec<YamlNode>,
    },
    Map {
        anchor: usize,
        entries: Vec<(YamlKey, YamlNode)>,
        seen: HashSet<YamlKey>,
        merges: Vec<(YamlNode, Span)>,
        pending_key: Option<(MapKeySlot, Span)>,
    },
}

struct NodeMetrics {
    nodes: usize,
    max_depth: usize,
}

fn measure_node(root: &YamlNode) -> NodeMetrics {
    let mut stack = vec![(root, 0usize)];
    let mut nodes = 0usize;
    let mut max_depth = 0usize;
    while let Some((node, depth)) = stack.pop() {
        nodes = nodes.saturating_add(1);
        if depth > max_depth {
            max_depth = depth;
        }
        match node {
            YamlNode::Seq(items) => {
                for item in items {
                    stack.push((item, depth + 1));
                }
            }
            YamlNode::Map(entries) => {
                for (_, val) in entries {
                    stack.push((val, depth + 1));
                }
            }
            _ => {}
        }
    }
    NodeMetrics { nodes, max_depth }
}

fn parse_decimal_int(raw: &str) -> Option<YamlNode> {
    let digits = raw
        .strip_prefix('-')
        .or_else(|| raw.strip_prefix('+'))
        .unwrap_or(raw);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    integer_node(raw, 10)
}

fn parse_unsigned_digits(digits: &str, radix: u32) -> Option<YamlNode> {
    if digits.is_empty() {
        return None;
    }
    let valid = match radix {
        8 => digits.bytes().all(|b| matches!(b, b'0'..=b'7')),
        16 => digits.bytes().all(|b| b.is_ascii_hexdigit()),
        _ => false,
    };
    if !valid {
        return None;
    }
    integer_node(digits, radix)
}

fn integer_node(text: &str, radix: u32) -> Option<YamlNode> {
    if let Ok(i) = i64::from_str_radix(text, radix) {
        return Some(YamlNode::Int(i));
    }
    let big = BigInt::from_str_radix(text, radix).ok()?;
    Some(match big.to_i64() {
        Some(i) => YamlNode::Int(i),
        None => YamlNode::BigInt(big),
    })
}

fn parse_core_int(raw: &str) -> Option<YamlNode> {
    if let Some(hex) = raw.strip_prefix("0x") {
        return parse_unsigned_digits(hex, 16);
    }
    if let Some(oct) = raw.strip_prefix("0o") {
        return parse_unsigned_digits(oct, 8);
    }
    parse_decimal_int(raw)
}

fn parse_core_float(raw: &str) -> Option<f64> {
    match raw {
        ".inf" | ".Inf" | ".INF" | "+.inf" | "+.Inf" | "+.INF" => return Some(f64::INFINITY),
        "-.inf" | "-.Inf" | "-.INF" => return Some(f64::NEG_INFINITY),
        ".nan" | ".NaN" | ".NAN" => return Some(f64::NAN),
        _ => {}
    }
    let bytes = raw.as_bytes();
    let mut i = 0;
    if bytes.get(i).is_some_and(|&b| b == b'+' || b == b'-') {
        i += 1;
    }
    let mut saw_digit = false;
    while bytes.get(i).is_some_and(u8::is_ascii_digit) {
        saw_digit = true;
        i += 1;
    }
    let mut saw_dot_or_exp = false;
    if bytes.get(i) == Some(&b'.') {
        saw_dot_or_exp = true;
        i += 1;
        let mut frac_digit = false;
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            frac_digit = true;
            i += 1;
        }
        if !saw_digit && !frac_digit {
            return None;
        }
        saw_digit = true;
    }
    if !saw_digit {
        return None;
    }
    if bytes.get(i).is_some_and(|&b| b == b'e' || b == b'E') {
        saw_dot_or_exp = true;
        i += 1;
        if bytes.get(i).is_some_and(|&b| b == b'+' || b == b'-') {
            i += 1;
        }
        let exp_start = i;
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        if i == exp_start {
            return None;
        }
    }
    if i != bytes.len() || !saw_dot_or_exp {
        return None;
    }
    raw.parse::<f64>().ok()
}

fn resolve_scalar(
    text: &str,
    style: ScalarStyle,
    tag: Option<&Tag>,
    span: Span,
) -> Result<YamlNode, String> {
    if let Some(tag) = tag {
        if tag.is_yaml_core_schema() {
            return match tag.suffix.as_str() {
                "str" => Ok(YamlNode::String(text.to_string())),
                "null" => match text {
                    "" | "null" | "Null" | "NULL" | "~" => Ok(YamlNode::Null),
                    _ => Err(at(span, format!("invalid !!null value `{}`", text))),
                },
                "bool" => match text {
                    "true" | "True" | "TRUE" => Ok(YamlNode::Bool(true)),
                    "false" | "False" | "FALSE" => Ok(YamlNode::Bool(false)),
                    _ => Err(at(span, format!("invalid !!bool value `{}`", text))),
                },
                "int" => parse_core_int(text)
                    .ok_or_else(|| at(span, format!("invalid !!int value `{}`", text))),
                "float" => parse_core_float(text)
                    .or_else(|| {
                        parse_core_int(text).and_then(|n| match n {
                            YamlNode::Int(i) => Some(i as f64),
                            YamlNode::BigInt(b) => b.to_f64(),
                            _ => None,
                        })
                    })
                    .map(YamlNode::Float)
                    .ok_or_else(|| at(span, format!("invalid !!float value `{}`", text))),
                _ => Ok(YamlNode::String(text.to_string())),
            };
        }
        if tag.handle == "!" && tag.suffix.is_empty() {
            return Ok(YamlNode::String(text.to_string()));
        }
    }

    if style != ScalarStyle::Plain {
        return Ok(YamlNode::String(text.to_string()));
    }

    match text {
        "" | "null" | "Null" | "NULL" | "~" => Ok(YamlNode::Null),
        "true" | "True" | "TRUE" => Ok(YamlNode::Bool(true)),
        "false" | "False" | "FALSE" => Ok(YamlNode::Bool(false)),
        _ => {
            if let Some(int_node) = parse_core_int(text) {
                return Ok(int_node);
            }
            if let Some(float_val) = parse_core_float(text) {
                return Ok(YamlNode::Float(float_val));
            }
            Ok(YamlNode::String(text.to_string()))
        }
    }
}

struct StreamBuilder {
    docs: Vec<YamlNode>,
    stack: Vec<Frame>,
    anchors: HashMap<usize, YamlNode>,
    current_doc: Option<YamlNode>,
    in_doc: bool,
    total_nodes: usize,
    alias_expansions: usize,
}

impl StreamBuilder {
    fn new() -> Self {
        Self {
            docs: Vec::new(),
            stack: Vec::new(),
            anchors: HashMap::new(),
            current_doc: None,
            in_doc: false,
            total_nodes: 0,
            alias_expansions: 0,
        }
    }

    fn count_nodes(&mut self, delta: usize, span: Span) -> Result<(), String> {
        self.total_nodes = self.total_nodes.saturating_add(delta);
        if self.total_nodes > MAX_NODES {
            return Err(at(
                span,
                format!(
                    "YAML document exceeds the {} node limit (possible alias expansion bomb)",
                    MAX_NODES
                ),
            ));
        }
        Ok(())
    }

    fn push_value(
        &mut self,
        node: YamlNode,
        raw_plain_merge: bool,
        span: Span,
    ) -> Result<(), String> {
        let Some(top) = self.stack.last_mut() else {
            self.current_doc = Some(node);
            return Ok(());
        };
        match top {
            Frame::Seq { items, .. } => {
                items.push(node);
                Ok(())
            }
            Frame::Map {
                entries,
                seen,
                merges,
                pending_key,
                ..
            } => {
                if let Some((slot, key_span)) = pending_key.take() {
                    match slot {
                        MapKeySlot::Regular(key) => {
                            if !seen.insert(key.clone()) {
                                return Err(at(
                                    key_span,
                                    format!("duplicate mapping key `{}`", key.display()),
                                ));
                            }
                            entries.push((key, node));
                        }
                        MapKeySlot::Merge => {
                            merges.push((node, span));
                        }
                    }
                    Ok(())
                } else if raw_plain_merge {
                    *pending_key = Some((MapKeySlot::Merge, span));
                    Ok(())
                } else {
                    let key = YamlKey::from_node(node, span)?;
                    *pending_key = Some((MapKeySlot::Regular(key), span));
                    Ok(())
                }
            }
        }
    }

    fn finish_map(
        &mut self,
        entries: Vec<(YamlKey, YamlNode)>,
        mut seen: HashSet<YamlKey>,
        merges: Vec<(YamlNode, Span)>,
    ) -> Result<YamlNode, String> {
        if merges.is_empty() {
            return Ok(YamlNode::Map(entries));
        }
        let mut merged_entries: Vec<(YamlKey, YamlNode)> = Vec::new();
        for (merge_val, span) in merges {
            match merge_val {
                YamlNode::Map(m_entries) => {
                    for (k, v) in m_entries {
                        if seen.insert(k.clone()) {
                            let metrics = measure_node(&v);
                            self.count_nodes(metrics.nodes, span)?;
                            merged_entries.push((k, v));
                        }
                    }
                }
                YamlNode::Seq(seq) => {
                    for item in seq {
                        let YamlNode::Map(m_entries) = item else {
                            return Err(at(
                                span,
                                "YAML merge key `<<` sequence must contain only mappings",
                            ));
                        };
                        for (k, v) in m_entries {
                            if seen.insert(k.clone()) {
                                let metrics = measure_node(&v);
                                self.count_nodes(metrics.nodes, span)?;
                                merged_entries.push((k, v));
                            }
                        }
                    }
                }
                _ => {
                    return Err(at(
                        span,
                        "YAML merge key `<<` requires a mapping or sequence of mappings",
                    ));
                }
            }
        }
        merged_entries.extend(entries);
        Ok(YamlNode::Map(merged_entries))
    }

    fn parse(mut self, text: &str) -> Result<Vec<YamlNode>, String> {
        for item in Parser::new_from_str(text) {
            let (event, span) = item.map_err(|err| {
                format!(
                    "YAML error at line {}, column {}: {}",
                    err.marker().line(),
                    err.marker().col() + 1,
                    err.info()
                )
            })?;
            match event {
                Event::Nothing | Event::StreamStart | Event::StreamEnd => {}
                Event::DocumentStart(_) => {
                    self.anchors.clear();
                    self.stack.clear();
                    self.current_doc = None;
                    self.in_doc = true;
                }
                Event::DocumentEnd => {
                    if self.in_doc {
                        self.docs
                            .push(self.current_doc.take().unwrap_or(YamlNode::Null));
                        self.in_doc = false;
                    }
                    self.anchors.clear();
                }
                Event::Scalar(text, style, anchor, tag) => {
                    let is_merge_key = matches!(
                        self.stack.last(),
                        Some(Frame::Map {
                            pending_key: None,
                            ..
                        })
                    ) && style == ScalarStyle::Plain
                        && tag.is_none()
                        && text == "<<";
                    let node = resolve_scalar(&text, style, tag.as_deref(), span)?;
                    if anchor != 0 {
                        self.anchors.insert(anchor, node.clone());
                    }
                    self.push_value(node, is_merge_key, span)?;
                }
                Event::Alias(anchor) => {
                    self.alias_expansions += 1;
                    if self.alias_expansions > MAX_ALIAS_EXPANSIONS {
                        return Err(at(
                            span,
                            format!(
                                "YAML stream exceeds the {} alias expansion limit",
                                MAX_ALIAS_EXPANSIONS
                            ),
                        ));
                    }
                    let Some(target) = self.anchors.get(&anchor).cloned() else {
                        return Err(at(span, "cyclic or undefined YAML alias"));
                    };
                    let metrics = measure_node(&target);
                    if self.stack.len().saturating_add(metrics.max_depth) > MAX_DEPTH {
                        return Err(at(
                            span,
                            format!("nesting is deeper than {} levels", MAX_DEPTH),
                        ));
                    }
                    self.count_nodes(metrics.nodes, span)?;
                    self.push_value(target, false, span)?;
                }
                Event::SequenceStart(anchor, _tag) => {
                    if self.stack.len() >= MAX_DEPTH {
                        return Err(at(
                            span,
                            format!("nesting is deeper than {} levels", MAX_DEPTH),
                        ));
                    }
                    self.stack.push(Frame::Seq {
                        anchor,
                        items: Vec::new(),
                    });
                }
                Event::SequenceEnd => {
                    let Some(Frame::Seq { anchor, items }) = self.stack.pop() else {
                        return Err(at(span, "unexpected sequence end"));
                    };
                    let node = YamlNode::Seq(items);
                    if anchor != 0 {
                        self.anchors.insert(anchor, node.clone());
                    }
                    self.push_value(node, false, span)?;
                }
                Event::MappingStart(anchor, _tag) => {
                    if self.stack.len() >= MAX_DEPTH {
                        return Err(at(
                            span,
                            format!("nesting is deeper than {} levels", MAX_DEPTH),
                        ));
                    }
                    self.stack.push(Frame::Map {
                        anchor,
                        entries: Vec::new(),
                        seen: HashSet::new(),
                        merges: Vec::new(),
                        pending_key: None,
                    });
                }
                Event::MappingEnd => {
                    let Some(Frame::Map {
                        anchor,
                        entries,
                        seen,
                        merges,
                        pending_key,
                    }) = self.stack.pop()
                    else {
                        return Err(at(span, "unexpected mapping end"));
                    };
                    if pending_key.is_some() {
                        return Err(at(span, "incomplete mapping entry"));
                    }
                    let node = self.finish_map(entries, seen, merges)?;
                    if anchor != 0 {
                        self.anchors.insert(anchor, node.clone());
                    }
                    self.push_value(node, false, span)?;
                }
            }
        }
        Ok(self.docs)
    }
}

fn node_to_value(node: YamlNode, keep_null: bool) -> Result<NykVal, String> {
    match node {
        YamlNode::Null => Ok(if keep_null {
            jsonlib::null_sentinel()
        } else {
            NykVal::NIL
        }),
        YamlNode::Bool(b) => Ok(NykVal::bool(b)),
        YamlNode::Int(i) => Ok(NykVal::int(i)),
        YamlNode::BigInt(b) => Ok(bigint::value(b)),
        YamlNode::Float(f) => Ok(NykVal::float(f)),
        YamlNode::String(s) => Ok(NykVal::string(s.as_bytes())),
        YamlNode::Seq(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(node_to_value(item, keep_null)?);
            }
            Ok(array(out))
        }
        YamlNode::Map(entries) => {
            let mut tbl = Table::default();
            for (k, v) in entries {
                let val = node_to_value(v, keep_null)?;
                tbl.set(k.into_value(), val).map_err(str::to_string)?;
            }
            Ok(table_of(tbl))
        }
    }
}

fn decode_single(text: &str, keep_null: bool) -> Result<NykVal, String> {
    let docs = StreamBuilder::new().parse(text)?;
    match docs.len() {
        0 => Ok(if keep_null {
            jsonlib::null_sentinel()
        } else {
            NykVal::NIL
        }),
        1 => {
            let doc = docs.into_iter().next().unwrap_or(YamlNode::Null);
            node_to_value(doc, keep_null)
        }
        _ => {
            Err("expected a single YAML document, found multiple (use yaml.decodeAll)".to_string())
        }
    }
}

fn decode_all_str(text: &str, keep_null: bool) -> Result<NykVal, String> {
    let docs = StreamBuilder::new().parse(text)?;
    let mut out = Vec::with_capacity(docs.len());
    for doc in docs {
        out.push(node_to_value(doc, keep_null)?);
    }
    Ok(array(out))
}

// ---------------------------------------------------------------------------
// encode
// ---------------------------------------------------------------------------

struct Encoder {
    out: String,
    indent: usize,
    sort_keys: bool,
    open: Vec<*const Table>,
}

fn is_safe_plain_string(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    let first = s.chars().next().unwrap_or('\0');
    let last = s.chars().next_back().unwrap_or('\0');
    if first.is_whitespace() || last.is_whitespace() {
        return false;
    }
    if matches!(
        first,
        '-' | '?'
            | ':'
            | ','
            | '['
            | ']'
            | '{'
            | '}'
            | '#'
            | '&'
            | '*'
            | '!'
            | '|'
            | '>'
            | '\''
            | '"'
            | '%'
            | '@'
            | '`'
    ) {
        return false;
    }
    if s.ends_with(':') {
        return false;
    }
    if matches!(s, "<<" | "..." | "---") {
        return false;
    }
    let lower = s.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "null"
            | "~"
            | "true"
            | "false"
            | "yes"
            | "no"
            | "on"
            | "off"
            | "y"
            | "n"
            | ".inf"
            | "+.inf"
            | "-.inf"
            | ".nan"
    ) {
        return false;
    }
    if parse_core_int(s).is_some() || parse_core_float(s).is_some() {
        return false;
    }
    let bytes = s.as_bytes();
    for (i, c) in s.char_indices() {
        if c < '\x20' || c == '\x7f' || matches!(c, '\u{0085}' | '\u{2028}' | '\u{2029}') {
            return false;
        }
        if matches!(c, '[' | ']' | '{' | '}' | ',') {
            return false;
        }
        if c == ':' && bytes.get(i + 1).is_some_and(|&b| b == b' ' || b == b'\t') {
            return false;
        }
        if c == '#' && i > 0 && matches!(bytes.get(i - 1), Some(b' ' | b'\t')) {
            return false;
        }
    }
    true
}

fn can_use_block_literal(s: &str) -> bool {
    s.contains('\n')
        && !s.ends_with("\n\n")
        && s.chars().any(|c| c != '\n')
        && s.chars().all(|c| {
            c == '\n'
                || (c >= '\x20'
                    && c != '\x7f'
                    && !matches!(c, '\u{0085}' | '\u{2028}' | '\u{2029}'))
        })
}

fn write_double_quoted(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\0' => out.push_str("\\0"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\u{0085}' => out.push_str("\\N"),
            '\u{00a0}' => out.push_str("\\_"),
            '\u{2028}' => out.push_str("\\L"),
            '\u{2029}' => out.push_str("\\P"),
            c if (c as u32) < 0x20 || c == '\x7f' => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn classify_table(ptr: *const Table) -> (bool, Vec<NykVal>, Vec<(NykVal, NykVal)>) {
    // SAFETY: table pointers come from this runtime.
    let tbl = unsafe { &*ptr };
    let marked = tbl.meta.is_some_and(|m| {
        // SAFETY: metatable pointers come from this runtime.
        let meta = unsafe { &*m };
        meta.get(NykVal::static_str(jsonlib::ARRAY_MARK))
            .is_truthy()
    });
    let has_keys = !tbl.hash.is_empty();
    if (marked || !tbl.array.is_empty()) && !has_keys {
        (true, tbl.array.clone(), Vec::new())
    } else {
        let entries = tablelib::entries(tbl);
        (false, Vec::new(), entries)
    }
}

impl Encoder {
    fn check_limit(&self) -> Result<(), String> {
        if self.out.len() > MAX_OUTPUT {
            return Err(format!(
                "output exceeds the {} MiB limit",
                MAX_OUTPUT / (1024 * 1024)
            ));
        }
        Ok(())
    }

    fn push_indent(&mut self, level: usize) {
        for _ in 0..(level * self.indent) {
            self.out.push(' ');
        }
    }

    fn write_scalar(&mut self, value: NykVal) -> Result<(), String> {
        match value.tag {
            TAG_NIL => self.out.push_str("null"),
            TAG_TABLE if jsonlib::is_null(value) => self.out.push_str("null"),
            TAG_BOOL => self
                .out
                .push_str(if value.raw != 0 { "true" } else { "false" }),
            TAG_INT => self.out.push_str(&value.raw.to_string()),
            TAG_BIGINT => self.out.push_str(&String::from_utf8_lossy(&to_text(value))),
            TAG_FLOAT => {
                let f = f64::from_bits(value.raw as u64);
                match jsonlib::format_float(f) {
                    Some(text) => self.out.push_str(&text),
                    None if f.is_nan() => self.out.push_str(".nan"),
                    None if f.is_sign_positive() => self.out.push_str(".inf"),
                    None => self.out.push_str("-.inf"),
                }
            }
            TAG_STRING => {
                let s = String::from_utf8_lossy(bytes_of(value).unwrap_or(&[]));
                if is_safe_plain_string(&s) {
                    self.out.push_str(&s);
                } else {
                    write_double_quoted(&mut self.out, &s);
                }
            }
            _ => {
                return Err(format!("cannot encode a {} as YAML", value.type_name()));
            }
        }
        self.check_limit()
    }

    fn write_block_literal(&mut self, s: &str, content_level: usize) -> Result<(), String> {
        let trailing_newlines = s.bytes().rev().take_while(|&b| b == b'\n').count();
        let chomp = match trailing_newlines {
            0 => "-",
            1 => "",
            _ => "+",
        };
        let body = if trailing_newlines == 1 {
            &s[..s.len() - 1]
        } else {
            s
        };
        let first_non_empty_starts_with_space = body
            .split('\n')
            .find(|line| !line.is_empty())
            .is_some_and(|line| line.starts_with(' '));
        self.out.push('|');
        if first_non_empty_starts_with_space {
            self.out.push_str(&self.indent.to_string());
        }
        self.out.push_str(chomp);
        for line in body.split('\n') {
            self.out.push('\n');
            if !line.is_empty() {
                self.push_indent(content_level);
                self.out.push_str(line);
            }
        }
        self.check_limit()
    }

    fn write_key(&mut self, key: NykVal) -> Result<(), String> {
        match key.tag {
            TAG_STRING => {
                let s = String::from_utf8_lossy(bytes_of(key).unwrap_or(&[]));
                if is_safe_plain_string(&s) {
                    self.out.push_str(&s);
                } else {
                    write_double_quoted(&mut self.out, &s);
                }
            }
            TAG_INT | TAG_BIGINT | TAG_BOOL => self.write_scalar(key)?,
            TAG_FLOAT if !f64::from_bits(key.raw as u64).is_nan() => self.write_scalar(key)?,
            _ => {
                return Err(format!(
                    "cannot encode a table key of type {} as YAML",
                    key.type_name()
                ));
            }
        }
        Ok(())
    }

    fn sort_entries(&self, entries: &mut [(NykVal, NykVal)]) {
        if self.sort_keys {
            entries.sort_by_key(|(a, _)| key_sort_repr(*a));
        }
    }

    fn root(&mut self, value: NykVal) -> Result<(), String> {
        match value.tag {
            TAG_TABLE if !jsonlib::is_null(value) => {
                let ptr = value.raw as usize as *const Table;
                let (is_array, items, mut entries) = classify_table(ptr);
                if is_array && items.is_empty() {
                    self.out.push_str("[]");
                    return Ok(());
                }
                if !is_array && entries.is_empty() {
                    self.out.push_str("{}");
                    return Ok(());
                }
                self.open.push(ptr);
                let result = if is_array {
                    self.write_seq(&items, 0, false)
                } else {
                    self.sort_entries(&mut entries);
                    self.write_map(&entries, 0, false)
                };
                self.open.pop();
                result?;
                self.out.push('\n');
                self.check_limit()
            }
            TAG_STRING => {
                let s = String::from_utf8_lossy(bytes_of(value).unwrap_or(&[]));
                if can_use_block_literal(&s) {
                    self.write_block_literal(&s, 1)?;
                    self.out.push('\n');
                    self.check_limit()
                } else {
                    self.write_scalar(value)
                }
            }
            _ => self.write_scalar(value),
        }
    }

    fn write_value_inline_or_block(
        &mut self,
        value: NykVal,
        child_level: usize,
    ) -> Result<(), String> {
        if child_level >= MAX_DEPTH {
            return Err(format!("nesting is deeper than {} levels", MAX_DEPTH));
        }
        self.check_limit()?;
        match value.tag {
            TAG_STRING => {
                let s = String::from_utf8_lossy(bytes_of(value).unwrap_or(&[]));
                if can_use_block_literal(&s) {
                    self.out.push(' ');
                    self.write_block_literal(&s, child_level)
                } else {
                    self.out.push(' ');
                    self.write_scalar(value)
                }
            }
            TAG_TABLE if !jsonlib::is_null(value) => {
                let ptr = value.raw as usize as *const Table;
                if self.open.contains(&ptr) {
                    return Err("cannot encode a table that contains itself".to_string());
                }
                let (is_array, items, mut entries) = classify_table(ptr);
                if is_array && items.is_empty() {
                    self.out.push_str(" []");
                    return Ok(());
                }
                if !is_array && entries.is_empty() {
                    self.out.push_str(" {}");
                    return Ok(());
                }
                self.open.push(ptr);
                self.out.push('\n');
                let result = if is_array {
                    self.write_seq(&items, child_level, false)
                } else {
                    self.sort_entries(&mut entries);
                    self.write_map(&entries, child_level, false)
                };
                self.open.pop();
                result
            }
            _ => {
                self.out.push(' ');
                self.write_scalar(value)
            }
        }
    }

    fn write_map(
        &mut self,
        entries: &[(NykVal, NykVal)],
        level: usize,
        skip_first_indent: bool,
    ) -> Result<(), String> {
        for (i, &(key, val)) in entries.iter().enumerate() {
            if i > 0 {
                self.out.push('\n');
            }
            if i > 0 || !skip_first_indent {
                self.push_indent(level);
            }
            self.write_key(key)?;
            self.out.push(':');
            self.write_value_inline_or_block(val, level + 1)?;
        }
        self.check_limit()
    }

    fn write_seq(
        &mut self,
        items: &[NykVal],
        level: usize,
        skip_first_indent: bool,
    ) -> Result<(), String> {
        if level >= MAX_DEPTH {
            return Err(format!("nesting is deeper than {} levels", MAX_DEPTH));
        }
        for (i, &item) in items.iter().enumerate() {
            if i > 0 {
                self.out.push('\n');
            }
            if i > 0 || !skip_first_indent {
                self.push_indent(level);
            }
            self.out.push('-');
            match item.tag {
                TAG_STRING => {
                    let s = String::from_utf8_lossy(bytes_of(item).unwrap_or(&[]));
                    if can_use_block_literal(&s) {
                        self.out.push(' ');
                        self.write_block_literal(&s, level + 1)?;
                    } else {
                        self.out.push(' ');
                        self.write_scalar(item)?;
                    }
                }
                TAG_TABLE if !jsonlib::is_null(item) => {
                    let ptr = item.raw as usize as *const Table;
                    if self.open.contains(&ptr) {
                        return Err("cannot encode a table that contains itself".to_string());
                    }
                    let (is_array, sub_items, mut sub_entries) = classify_table(ptr);
                    if is_array && sub_items.is_empty() {
                        self.out.push_str(" []");
                    } else if !is_array && sub_entries.is_empty() {
                        self.out.push_str(" {}");
                    } else {
                        self.open.push(ptr);
                        let res = if is_array {
                            self.out.push('\n');
                            self.write_seq(&sub_items, level + 1, false)
                        } else {
                            self.sort_entries(&mut sub_entries);
                            self.out.push('\n');
                            self.write_map(&sub_entries, level + 1, false)
                        };
                        self.open.pop();
                        res?;
                    }
                }
                _ => {
                    self.out.push(' ');
                    self.write_scalar(item)?;
                }
            }
        }
        self.check_limit()
    }
}

fn key_sort_repr(v: NykVal) -> (u8, String) {
    match v.tag {
        TAG_STRING => (
            0,
            String::from_utf8_lossy(bytes_of(v).unwrap_or(&[])).into_owned(),
        ),
        TAG_INT => (1, format!("{:020}", v.raw)),
        TAG_BIGINT => (1, String::from_utf8_lossy(&to_text(v)).into_owned()),
        TAG_FLOAT => (2, f64::from_bits(v.raw as u64).to_string()),
        TAG_BOOL => (3, (v.raw != 0).to_string()),
        _ => (4, v.type_name().to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn billion_laughs_alias_bomb_rejected() {
        let bomb = r#"
a: &a ["lol", "lol", "lol", "lol", "lol", "lol", "lol", "lol", "lol"]
b: &b [*a, *a, *a, *a, *a, *a, *a, *a, *a]
c: &c [*b, *b, *b, *b, *b, *b, *b, *b, *b]
d: &d [*c, *c, *c, *c, *c, *c, *c, *c, *c]
e: &e [*d, *d, *d, *d, *d, *d, *d, *d, *d]
f: &f [*e, *e, *e, *e, *e, *e, *e, *e, *e]
"#;
        let err = decode_single(bomb, false).unwrap_err();
        assert!(err.contains("limit"), "{}", err);
    }

    #[test]
    fn deep_nesting_and_duplicates_rejected() {
        let deep = format!("{}{}{}", "[".repeat(140), "1", "]".repeat(140));
        assert!(decode_single(&deep, false).unwrap_err().contains("nesting"));
        assert!(
            decode_single("a: 1\na: 2\n", false)
                .unwrap_err()
                .contains("duplicate")
        );
    }

    #[test]
    fn multi_doc_handling() {
        let stream = "---\na: 1\n---\nb: 2\n";
        assert!(decode_single(stream, false).is_err());
        let all = decode_all_str(stream, false).unwrap();
        assert_eq!(all.tag, TAG_TABLE);
        // SAFETY: table returned by this runtime.
        let tbl = unsafe { &*(all.raw as usize as *const Table) };
        assert_eq!(tbl.array.len(), 2);
    }
}
