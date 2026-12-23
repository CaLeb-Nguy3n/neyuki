//! The `json` library of native builds, ported from the VM's
//! `src/vm/libs/json.rs`.
//!
//! `encode` turns nil, booleans, numbers, strings and tables into JSON text:
//! a table with only an array part becomes an array, anything else an
//! object with its keys sorted. `decode` parses strict JSON (RFC 8259);
//! integers that fit in `i64` stay exact, other numbers become floats.

use std::cell::Cell;

use crate::args::{arg, array, bytes_of, set_field, table_of};
use crate::{
    NykVal, TAG_BIGINT, TAG_BOOL, TAG_FLOAT, TAG_INT, TAG_NIL, TAG_STRING, TAG_TABLE, Table,
    bigint, call_value, gc, metamethod, stdlib, tablelib, to_text,
};

type Res = Result<Vec<NykVal>, String>;

const MAX_DEPTH: usize = 256;

/// The longest text `encode` produces. A table that shares a subtable under
/// several keys, level after level, encodes to exponentially much text
/// while staying under the depth limit.
const MAX_OUTPUT: usize = 64 * 1024 * 1024;

/// Metatable key marking a table created via `json.array` (also read by `yamllib`).
pub(crate) const ARRAY_MARK: &std::ffi::CStr = c"__jsonarray";

thread_local! {
    static NULL: Cell<Option<NykVal>> = const { Cell::new(None) };
}

/// `json.null`: a value that encodes as `null`, and what `decode` produces
/// for `null` with `keepNull`, so the key stays present.
pub(crate) fn null_sentinel() -> NykVal {
    NULL.with(|slot| {
        if let Some(v) = slot.get() {
            return v;
        }
        let mut meta = Table {
            frozen: true,
            ..Table::default()
        };
        if let Some(idx) = stdlib::native_index("json null tostring") {
            set_field(&mut meta, c"__tostring", NykVal::native(idx));
        }
        set_field(&mut meta, c"__metatable", NykVal::bool(false));
        let meta_ptr = gc::new_table(meta);
        let null = Table {
            frozen: true,
            meta: Some(meta_ptr),
            ..Table::default()
        };
        let v = table_of(null);
        slot.set(Some(v));
        v
    })
}

/// Marks `json.null` for the collector.
pub(crate) fn mark_roots(marker: &mut gc::Marker) {
    marker.mark_all(&NULL.get());
}

pub(crate) fn is_null(val: NykVal) -> bool {
    val.tag == TAG_TABLE && NULL.with(|slot| slot.get().is_some_and(|n| n.raw == val.raw))
}

pub(crate) fn null_tostring(_args: &[NykVal]) -> Res {
    Ok(vec![NykVal::static_str(c"null")])
}

/// `json.array(t?)`: marks `t` (or a new table) so it always encodes as an
/// array, even when empty.
pub(crate) fn json_array(args: &[NykVal]) -> Res {
    let val = match args.first() {
        None => table_of(Table::default()),
        Some(&v) if v.tag == TAG_NIL => table_of(Table::default()),
        // `json.null` shares one hidden metatable across every use, so
        // marking it would turn every `null` into an empty array.
        Some(&v) if is_null(v) => {
            return Err("attempted to mutate a frozen table".to_string());
        }
        Some(&v) if v.tag == TAG_TABLE => v,
        Some(&other) => {
            return Err(format!("t must be a table, got {}", other.type_name()));
        }
    };
    let tbl_ptr = val.raw as usize as *mut Table;
    // End the borrow of `tbl` before borrowing `meta` so a self-metatable
    // never aliases `&mut Table`.
    // SAFETY: `val` has `TAG_TABLE`, so it points to a runtime `Table`.
    let meta_ptr = unsafe {
        let tbl = &mut *tbl_ptr;
        match tbl.meta {
            Some(m) => m,
            None => {
                let m = gc::new_table(Table::default());
                tbl.meta = Some(m);
                m
            }
        }
    };
    // SAFETY: `meta_ptr` points to a runtime `Table` and `tbl` is no longer live.
    let meta = unsafe { &mut *meta_ptr };
    set_field(meta, c"__jsonarray", NykVal::bool(true));
    Ok(vec![val])
}

// ---------------------------------------------------------------------------
// encode
// ---------------------------------------------------------------------------

struct Encoder {
    out: String,
    indent: String,
    sort_keys: bool,
    /// Tables being encoded, to reject cycles.
    open: Vec<*const Table>,
}

/// `json.encode(value, options?)` with `indent` (a number of spaces or a
/// string; compact by default) and `sortKeys` (true by default).
pub(crate) fn encode(args: &[NykVal]) -> Res {
    let value = arg(args, 0);
    let opts_val = arg(args, 1);
    let (indent, sort_keys) = match opts_val.tag {
        TAG_NIL => (String::new(), true),
        TAG_TABLE => {
            // SAFETY: `opts_val` has `TAG_TABLE` and no callback runs here.
            let opts = unsafe { &*(opts_val.raw as usize as *const Table) };
            let indent_val = opts.get(NykVal::static_str(c"indent"));
            let indent = match indent_val.tag {
                TAG_NIL => String::new(),
                TAG_INT if (0..=16).contains(&indent_val.raw) => {
                    " ".repeat(indent_val.raw as usize)
                }
                TAG_STRING => {
                    String::from_utf8_lossy(bytes_of(indent_val).unwrap_or(&[])).into_owned()
                }
                _ => return Err("indent must be a number from 0 to 16 or a string".to_string()),
            };
            let sort_val = opts.get(NykVal::static_str(c"sortKeys"));
            let sort_keys = !(sort_val.tag == TAG_BOOL && sort_val.raw == 0);
            (indent, sort_keys)
        }
        _ => {
            return Err(format!(
                "options must be a table, got {}",
                opts_val.type_name()
            ));
        }
    };
    let mut encoder = Encoder {
        out: String::new(),
        indent,
        sort_keys,
        open: Vec::new(),
    };
    encoder.value(value, 0)?;
    Ok(vec![NykVal::string(encoder.out.as_bytes())])
}

pub(crate) fn format_float(f: f64) -> Option<String> {
    if !f.is_finite() {
        return None;
    }
    Some(format!("{:?}", f))
}

impl Encoder {
    fn newline(&mut self, depth: usize) {
        if !self.indent.is_empty() {
            self.out.push('\n');
            for _ in 0..depth {
                self.out.push_str(&self.indent);
            }
        }
    }

    fn value(&mut self, value: NykVal, depth: usize) -> Result<(), String> {
        if depth >= MAX_DEPTH {
            return Err(format!("nesting is deeper than {} levels", MAX_DEPTH));
        }
        if self.out.len() > MAX_OUTPUT {
            return Err(format!(
                "output exceeds the {} MiB limit",
                MAX_OUTPUT / (1024 * 1024)
            ));
        }
        match value.tag {
            TAG_NIL => self.out.push_str("null"),
            TAG_BOOL => self
                .out
                .push_str(if value.raw != 0 { "true" } else { "false" }),
            TAG_INT => self.out.push_str(&value.raw.to_string()),
            TAG_BIGINT => self.out.push_str(&String::from_utf8_lossy(&to_text(value))),
            TAG_FLOAT => {
                let f = f64::from_bits(value.raw as u64);
                match format_float(f) {
                    Some(text) => self.out.push_str(&text),
                    None => return Err(format!("cannot encode {} as JSON", f)),
                }
            }
            TAG_STRING => {
                let s = String::from_utf8_lossy(bytes_of(value).unwrap_or(&[]));
                write_string(&mut self.out, &s);
            }
            TAG_TABLE if is_null(value) => self.out.push_str("null"),
            TAG_TABLE => {
                if let Some(handler) = metamethod(value, c"__tojson") {
                    let result = call_value(handler, &[value])
                        .into_iter()
                        .next()
                        .unwrap_or(NykVal::NIL);
                    if result.tag == TAG_TABLE && result.raw == value.raw {
                        return Err("__tojson returned its own table".to_string());
                    }
                    return self.value(result, depth + 1);
                }
                let ptr = value.raw as usize as *const Table;
                if self.open.contains(&ptr) {
                    return Err("cannot encode a table that contains itself".to_string());
                }
                self.open.push(ptr);
                // Held here too, so that a `__tojson` that drops it cannot let
                // another table take its place in `open`.
                let result = gc::with_roots(&[value], || self.table(ptr, depth));
                self.open.pop();
                result?;
            }
            _ => {
                return Err(format!("cannot encode a {} as JSON", value.type_name()));
            }
        }
        Ok(())
    }

    fn table(&mut self, ptr: *const Table, depth: usize) -> Result<(), String> {
        // Snapshot before recursing so no `&Table` borrow stays live across
        // `__tojson` callbacks.
        let (is_array, items, entries) = {
            // SAFETY: `ptr` comes from a `TAG_TABLE` value of this runtime.
            let tbl = unsafe { &*ptr };
            let marked = tbl.meta.is_some_and(|m| {
                // SAFETY: `m` is a runtime `Table`; only shared refs exist here.
                unsafe { &*m }
                    .get(NykVal::static_str(c"__jsonarray"))
                    .is_truthy()
            });
            let has_keys = !tbl.hash.is_empty();
            if (marked || !tbl.array.is_empty()) && !has_keys {
                (true, tbl.array.clone(), Vec::new())
            } else {
                let entries = tablelib::entries(tbl);
                (false, Vec::new(), entries)
            }
        };
        if is_array {
            self.out.push('[');
            // A `__tojson` may take the items out of the table.
            gc::with_roots(&items, || {
                for (i, &item) in items.iter().enumerate() {
                    if i > 0 {
                        self.out.push(',');
                    }
                    self.newline(depth + 1);
                    self.value(item, depth + 1)?;
                }
                Ok::<_, String>(())
            })?;
            if !items.is_empty() {
                self.newline(depth);
            }
            self.out.push(']');
            return Ok(());
        }
        let mut pairs = Vec::with_capacity(entries.len());
        for (key, value) in entries {
            let key = match key.tag {
                TAG_STRING => String::from_utf8_lossy(bytes_of(key).unwrap_or(&[])).into_owned(),
                TAG_INT => key.raw.to_string(),
                TAG_FLOAT => format_float(f64::from_bits(key.raw as u64)).unwrap_or_default(),
                _ => {
                    return Err(format!(
                        "cannot encode a table key of type {} as JSON",
                        key.type_name()
                    ));
                }
            };
            pairs.push((key, value));
        }
        if self.sort_keys {
            pairs.sort_by(|a, b| a.0.cmp(&b.0));
        }
        self.out.push('{');
        let separator = if self.indent.is_empty() { ":" } else { ": " };
        let values: Vec<NykVal> = pairs.iter().map(|&(_, value)| value).collect();
        gc::with_roots(&values, || {
            for (i, (key, value)) in pairs.iter().enumerate() {
                if i > 0 {
                    self.out.push(',');
                }
                self.newline(depth + 1);
                write_string(&mut self.out, key);
                self.out.push_str(separator);
                self.value(*value, depth + 1)?;
            }
            Ok::<_, String>(())
        })?;
        if !pairs.is_empty() {
            self.newline(depth);
        }
        self.out.push('}');
        Ok(())
    }
}

fn write_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

// ---------------------------------------------------------------------------
// decode
// ---------------------------------------------------------------------------

/// `json.decode(text, options?)`. With `keepNull`, `null` becomes
/// `json.null` instead of nil, so object keys holding it stay present.
pub(crate) fn decode(args: &[NykVal]) -> Res {
    let bytes = match args.first() {
        Some(&v) if v.tag == TAG_STRING => bytes_of(v).unwrap_or(&[]),
        Some(&other) => {
            return Err(format!("text must be a string, got {}", other.type_name()));
        }
        None => return Err("text must be provided".to_string()),
    };
    let text = std::str::from_utf8(bytes)
        .map_err(|_| "invalid JSON: text is not valid UTF-8".to_string())?;
    let keep_null = match args.get(1) {
        Some(&opts) if opts.tag == TAG_TABLE => {
            // SAFETY: `opts` has `TAG_TABLE` and no callback runs here.
            unsafe { &*(opts.raw as usize as *const Table) }
                .get(NykVal::static_str(c"keepNull"))
                .is_truthy()
        }
        _ => false,
    };
    Ok(vec![decode_with(text, keep_null)?])
}

fn decode_with(text: &str, keep_null: bool) -> Result<NykVal, String> {
    let mut parser = Parser {
        bytes: text.as_bytes(),
        pos: 0,
        depth: 0,
        keep_null,
    };
    parser.skip_whitespace();
    let value = parser.value()?;
    parser.skip_whitespace();
    if parser.pos < parser.bytes.len() {
        return Err(parser.error("unexpected data after the value"));
    }
    Ok(value)
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
    keep_null: bool,
}

impl Parser<'_> {
    fn error(&self, message: &str) -> String {
        let before = &self.bytes[..self.pos.min(self.bytes.len())];
        let line = before.iter().filter(|b| **b == b'\n').count() + 1;
        let column = before.iter().rev().take_while(|b| **b != b'\n').count() + 1;
        format!(
            "invalid JSON at line {}, column {}: {}",
            line, column, message
        )
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn expect_literal(&mut self, word: &str, value: NykVal) -> Result<NykVal, String> {
        if self.bytes[self.pos..].starts_with(word.as_bytes()) {
            self.pos += word.len();
            Ok(value)
        } else {
            Err(self.error("unknown literal"))
        }
    }

    fn value(&mut self) -> Result<NykVal, String> {
        match self.peek() {
            None => Err(self.error("unexpected end of input")),
            Some(b'n') => {
                let null = if self.keep_null {
                    null_sentinel()
                } else {
                    NykVal::NIL
                };
                self.expect_literal("null", null)
            }
            Some(b't') => self.expect_literal("true", NykVal::bool(true)),
            Some(b'f') => self.expect_literal("false", NykVal::bool(false)),
            Some(b'"') => self.string().map(|s| NykVal::string(s.as_bytes())),
            Some(b'[') => self.nested(Self::array),
            Some(b'{') => self.nested(Self::object),
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(_) => Err(self.error("expected a value")),
        }
    }

    fn nested(&mut self, parse: fn(&mut Self) -> Result<NykVal, String>) -> Result<NykVal, String> {
        if self.depth >= MAX_DEPTH {
            return Err(self.error("nesting is too deep"));
        }
        self.depth += 1;
        let result = parse(self);
        self.depth -= 1;
        result
    }

    fn digits(&mut self) -> usize {
        let start = self.pos;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
        self.pos - start
    }

    fn number(&mut self) -> Result<NykVal, String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                self.digits();
            }
            _ => return Err(self.error("expected a digit")),
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            self.pos += 1;
            is_float = true;
            if self.digits() == 0 {
                return Err(self.error("expected a digit after '.'"));
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            is_float = true;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if self.digits() == 0 {
                return Err(self.error("expected a digit in the exponent"));
            }
        }
        let text = std::str::from_utf8(&self.bytes[start..self.pos]).unwrap_or("0");
        if is_float {
            text.parse::<f64>()
                .map(NykVal::float)
                .map_err(|_| self.error("invalid number"))
        } else if let Ok(i) = text.parse::<i64>() {
            Ok(NykVal::int(i))
        } else {
            bigint::parse(text, 10).ok_or_else(|| self.error("invalid number"))
        }
    }

    fn hex4(&mut self) -> Result<u32, String> {
        let digits = self
            .bytes
            .get(self.pos..self.pos + 4)
            .ok_or_else(|| self.error("unfinished \\u escape"))?;
        let text = std::str::from_utf8(digits).map_err(|_| self.error("invalid \\u escape"))?;
        let code = u32::from_str_radix(text, 16).map_err(|_| self.error("invalid \\u escape"))?;
        self.pos += 4;
        Ok(code)
    }

    fn string(&mut self) -> Result<String, String> {
        self.pos += 1;
        let mut out = String::new();
        loop {
            let start = self.pos;
            while let Some(b) = self.peek() {
                if b == b'"' || b == b'\\' || b < 0x20 {
                    break;
                }
                self.pos += 1;
            }
            out.push_str(std::str::from_utf8(&self.bytes[start..self.pos]).unwrap_or_default());
            match self.peek() {
                Some(b'"') => {
                    self.pos += 1;
                    return Ok(out);
                }
                Some(b'\\') => {
                    self.pos += 1;
                    let escape = self.peek().ok_or_else(|| self.error("unfinished escape"))?;
                    self.pos += 1;
                    match escape {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let high = self.hex4()?;
                            let code = if (0xD800..0xDC00).contains(&high) {
                                if !self.bytes[self.pos..].starts_with(b"\\u") {
                                    return Err(self.error("unpaired surrogate"));
                                }
                                self.pos += 2;
                                let low = self.hex4()?;
                                if !(0xDC00..0xE000).contains(&low) {
                                    return Err(self.error("unpaired surrogate"));
                                }
                                0x10000 + ((high - 0xD800) << 10) + (low - 0xDC00)
                            } else {
                                high
                            };
                            out.push(
                                char::from_u32(code)
                                    .ok_or_else(|| self.error("unpaired surrogate"))?,
                            );
                        }
                        _ => return Err(self.error("invalid escape")),
                    }
                }
                Some(_) => return Err(self.error("control character in string")),
                None => return Err(self.error("unfinished string")),
            }
        }
    }

    fn array(&mut self) -> Result<NykVal, String> {
        self.pos += 1;
        let mut items = Vec::new();
        self.skip_whitespace();
        if self.peek() == Some(b']') {
            self.pos += 1;
        } else {
            loop {
                self.skip_whitespace();
                items.push(self.value()?);
                self.skip_whitespace();
                match self.peek() {
                    Some(b',') => self.pos += 1,
                    Some(b']') => {
                        self.pos += 1;
                        break;
                    }
                    _ => return Err(self.error("expected ',' or ']'")),
                }
            }
        }
        // Trailing nulls would leave the array with a nil end.
        while items.last().is_some_and(|v| v.tag == TAG_NIL) {
            items.pop();
        }
        Ok(array(items))
    }

    fn object(&mut self) -> Result<NykVal, String> {
        self.pos += 1;
        let mut table = Table::default();
        self.skip_whitespace();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(table_of(table));
        }
        loop {
            self.skip_whitespace();
            if self.peek() != Some(b'"') {
                return Err(self.error("expected a string key"));
            }
            let key = self.string()?;
            self.skip_whitespace();
            if self.peek() != Some(b':') {
                return Err(self.error("expected ':'"));
            }
            self.pos += 1;
            self.skip_whitespace();
            let value = self.value()?;
            if value.tag != TAG_NIL {
                let _ = table.set(NykVal::string(key.as_bytes()), value);
            }
            self.skip_whitespace();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    break;
                }
                _ => return Err(self.error("expected ',' or '}'")),
            }
        }
        Ok(table_of(table))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_decode_roundtrip_and_errors() {
        let input = NykVal::string(br#"{"b":[1,true,null,"hi\uD83D\uDE00"],"a":2.5}"#);
        let parsed = decode(&[input]).unwrap()[0];
        let encoded = encode(&[parsed]).unwrap()[0];
        assert_eq!(
            bytes_of(encoded),
            Some(&b"{\"a\":2.5,\"b\":[1,true,null,\"hi\xF0\x9F\x98\x80\"]}"[..])
        );
        assert!(decode(&[NykVal::string(b"01")]).is_err());
        assert!(decode(&[NykVal::string(b"\"\\uD800\"")]).is_err());
        assert!(json_array(&[null_sentinel()]).is_err());
    }
}
