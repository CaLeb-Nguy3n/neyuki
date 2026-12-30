//! The `string` library, ported from the VM's `src/vm/libs/strlib.rs`:
//! the same Lua patterns (a port of `lstrlib.c`), `string.format` and the
//! conveniences (`split`, `trim`, ...). `pack`, `unpack` and `packsize` are
//! not in native builds yet.

use num_bigint::BigInt;
use num_traits::{FromPrimitive, Signed, Zero};

use crate::args::{arg, array, bytes_of, int_arg, number, opt_int_arg, string_arg, table_of, text};
use crate::bigint::Num;
use crate::{
    NykVal, TAG_BIGINT, TAG_BOOL, TAG_FLOAT, TAG_INT, TAG_NIL, TAG_STRING, TAG_TABLE, Table,
    call_value, stdlib, to_text,
};

type Res = Result<Vec<NykVal>, String>;

/// Translate a relative (possibly negative) 1-based start index, Lua style.
pub(crate) fn pos_relat_start(pos: i64, len: usize) -> usize {
    if pos > 0 {
        pos as usize
    } else if pos == 0 || pos < -(len as i64) {
        1
    } else {
        (len as i64 + pos + 1) as usize
    }
}

/// Translate a relative (possibly negative) 1-based end index, clipped to `len`.
pub(crate) fn pos_relat_end(pos: i64, len: usize) -> usize {
    if pos > len as i64 {
        len
    } else if pos >= 0 {
        pos as usize
    } else if pos < -(len as i64) {
        0
    } else {
        (len as i64 + pos + 1) as usize
    }
}

fn lossy(bytes: &[u8]) -> std::borrow::Cow<'_, str> {
    String::from_utf8_lossy(bytes)
}

// ---- simple primitives -------------------------------------------------------

pub(crate) fn byte(args: &[NykVal]) -> Res {
    let bytes = string_arg(args, 0, "s")?;
    let i = pos_relat_start(opt_int_arg(args, 1, "i", 1)?, bytes.len());
    let j = pos_relat_end(opt_int_arg(args, 2, "j", i as i64)?, bytes.len());
    if i > j {
        return Ok(Vec::new());
    }
    Ok(bytes[i - 1..j]
        .iter()
        .map(|b| NykVal::int(i64::from(*b)))
        .collect())
}

pub(crate) fn char(args: &[NykVal]) -> Res {
    let mut bytes = Vec::with_capacity(args.len());
    for index in 0..args.len() {
        let value = int_arg(args, index, "byte")?;
        if !(0..=255).contains(&value) {
            return Err(format!("byte {} is out of range (0-255)", index + 1));
        }
        bytes.push(value as u8);
    }
    if std::str::from_utf8(&bytes).is_err() {
        return Err("string.char bytes do not form valid UTF-8".to_string());
    }
    Ok(vec![NykVal::string(&bytes)])
}

pub(crate) fn count(args: &[NykVal]) -> Res {
    let s = string_arg(args, 0, "s")?;
    Ok(vec![NykVal::int(lossy(s).chars().count() as i64)])
}

pub(crate) fn sub(args: &[NykVal]) -> Res {
    let bytes = string_arg(args, 0, "s")?;
    let i = pos_relat_start(opt_int_arg(args, 1, "i", 1)?, bytes.len());
    let j = pos_relat_end(opt_int_arg(args, 2, "j", -1)?, bytes.len());
    if i > j {
        return Ok(vec![NykVal::static_str(c"")]);
    }
    // A character belongs to the slice when its first byte is in the range, so
    // no slice cuts one in half and `s:sub(1, n) .. s:sub(n + 1)` is `s`.
    let start = next_boundary(bytes, i - 1);
    let end = next_boundary(bytes, j);
    Ok(vec![text(&bytes[start..end])])
}

pub(crate) fn lower(args: &[NykVal]) -> Res {
    let s = string_arg(args, 0, "s")?;
    Ok(vec![NykVal::string(lossy(s).to_lowercase().as_bytes())])
}

pub(crate) fn upper(args: &[NykVal]) -> Res {
    let s = string_arg(args, 0, "s")?;
    Ok(vec![NykVal::string(lossy(s).to_uppercase().as_bytes())])
}

pub(crate) fn reverse(args: &[NykVal]) -> Res {
    let s = string_arg(args, 0, "s")?;
    let reversed: String = lossy(s).chars().rev().collect();
    Ok(vec![NykVal::string(reversed.as_bytes())])
}

pub(crate) fn rep(args: &[NykVal]) -> Res {
    let s = string_arg(args, 0, "s")?;
    let n = int_arg(args, 1, "n")?;
    let sep: &[u8] = if arg(args, 2).tag == TAG_NIL {
        b""
    } else {
        string_arg(args, 2, "sep")?
    };
    if n <= 0 {
        return Ok(vec![NykVal::static_str(c"")]);
    }
    const MAX_REP_COUNT: i64 = 10_000_000;
    if n > MAX_REP_COUNT {
        return Err(format!(
            "count exceeds maximum limit ({}) in 'string.rep'",
            MAX_REP_COUNT
        ));
    }
    if s.is_empty() && sep.is_empty() {
        return Ok(vec![NykVal::static_str(c"")]);
    }
    let total = (s.len() + sep.len()).saturating_mul(n as usize);
    if total > i32::MAX as usize || total > 100 * 1024 * 1024 {
        return Err("resulting string is too large".to_string());
    }
    let mut out = Vec::with_capacity(total);
    for index in 0..n {
        if index > 0 {
            out.extend_from_slice(sep);
        }
        out.extend_from_slice(s);
    }
    Ok(vec![NykVal::string(&out)])
}

pub(crate) fn split(args: &[NykVal]) -> Res {
    let s = lossy(string_arg(args, 0, "s")?);
    let sep = if arg(args, 1).tag == TAG_NIL {
        std::borrow::Cow::Borrowed(",")
    } else {
        lossy(string_arg(args, 1, "separator")?)
    };
    let parts: Vec<NykVal> = if sep.is_empty() {
        s.chars()
            .map(|c| NykVal::string(c.to_string().as_bytes()))
            .collect()
    } else {
        s.split(&*sep)
            .map(|p| NykVal::string(p.as_bytes()))
            .collect()
    };
    Ok(vec![array(parts)])
}

// ---- Lua pattern matching (port of lstrlib.c) ---------------------------------

const MAX_CAPTURES: usize = 32;
const MAX_MATCH_DEPTH: usize = 200;
const CAP_UNFINISHED: isize = -1;
const CAP_POSITION: isize = -2;
const SPECIALS: &[u8] = b"^$*+?.([%-";

#[derive(Clone, Copy)]
struct Capture {
    init: usize,
    len: isize,
}

/// The byte offset of the first character boundary at or after `pos`.
fn next_boundary(bytes: &[u8], mut pos: usize) -> usize {
    while pos < bytes.len() && is_continuation(bytes[pos]) {
        pos += 1;
    }
    pos
}

/// Whether `byte` continues a UTF-8 character that an earlier byte started.
fn is_continuation(byte: u8) -> bool {
    byte & 0xC0 == 0x80
}

/// The character that starts at byte `pos`, which is inside `bytes`, and the
/// offset after it.
fn char_at(bytes: &[u8], pos: usize) -> (u32, usize) {
    let lead = bytes[pos];
    if lead < 0x80 {
        return (u32::from(lead), pos + 1);
    }
    let end = next_boundary(bytes, pos + 1);
    let code = std::str::from_utf8(&bytes[pos..end])
        .ok()
        .and_then(|s| s.chars().next())
        .map_or(0xFFFD, u32::from);
    (code, end)
}

struct MatchState<'a> {
    src: &'a [u8],
    pat: &'a [u8],
    level: usize,
    depth: usize,
    capture: [Capture; MAX_CAPTURES],
}

impl<'a> MatchState<'a> {
    fn new(src: &'a [u8], pat: &'a [u8]) -> Self {
        Self {
            src,
            pat,
            level: 0,
            depth: 0,
            capture: [Capture { init: 0, len: 0 }; MAX_CAPTURES],
        }
    }

    fn reset(&mut self) {
        self.level = 0;
        self.depth = 0;
    }

    fn pat_at(&self, p: usize) -> u8 {
        self.pat.get(p).copied().unwrap_or(0)
    }

    fn class_end(&self, mut p: usize) -> Result<usize, String> {
        let c = self.pat[p];
        p += 1;
        if c == b'%' {
            if p >= self.pat.len() {
                return Err("malformed pattern (ends with '%')".to_string());
            }
            return Ok(char_at(self.pat, p).1);
        }
        if c == b'[' {
            if self.pat_at(p) == b'^' {
                p += 1;
            }
            loop {
                if p >= self.pat.len() {
                    return Err("malformed pattern (missing ']')".to_string());
                }
                let cc = self.pat[p];
                p += 1;
                if cc == b'%' && p < self.pat.len() {
                    p += 1;
                }
                if p >= self.pat.len() {
                    return Err("malformed pattern (missing ']')".to_string());
                }
                if self.pat[p] == b']' {
                    break;
                }
            }
            return Ok(p + 1);
        }
        Ok(next_boundary(self.pat, p))
    }

    fn match_bracket_class(&self, c: u32, p: usize, ec: usize) -> bool {
        let mut p = p + 1;
        let mut sig = true;
        if self.pat[p] == b'^' {
            sig = false;
            p += 1;
        }
        while p < ec {
            if self.pat[p] == b'%' {
                let (class, next) = char_at(self.pat, p + 1);
                if match_class(c, class) {
                    return sig;
                }
                p = next;
                continue;
            }
            let (low, next) = char_at(self.pat, p);
            if self.pat_at(next) == b'-' && next + 1 < ec {
                let (high, after) = char_at(self.pat, next + 1);
                if low <= c && c <= high {
                    return sig;
                }
                p = after;
            } else {
                if low == c {
                    return sig;
                }
                p = next;
            }
        }
        !sig
    }

    /// The offset after the character at `s` if the pattern item at `p..ep`
    /// matches it.
    fn single_match(&self, s: usize, p: usize, ep: usize) -> Option<usize> {
        if s >= self.src.len() {
            return None;
        }
        let (c, next) = char_at(self.src, s);
        let matched = match self.pat[p] {
            b'.' => true,
            b'%' => match_class(c, char_at(self.pat, p + 1).0),
            b'[' => self.match_bracket_class(c, p, ep - 1),
            _ => char_at(self.pat, p).0 == c,
        };
        matched.then_some(next)
    }

    /// Matches `%b` at `s`, whose delimiters start at `p`. Returns the offsets
    /// after the match and after the delimiters.
    fn match_balance(&self, s: usize, p: usize) -> Result<Option<(usize, usize)>, String> {
        let missing = || "malformed pattern (missing arguments to '%b')".to_string();
        if p >= self.pat.len() {
            return Err(missing());
        }
        let (open, p) = char_at(self.pat, p);
        if p >= self.pat.len() {
            return Err(missing());
        }
        let (close, p) = char_at(self.pat, p);
        if s >= self.src.len() {
            return Ok(None);
        }
        let (first, mut s) = char_at(self.src, s);
        if first != open {
            return Ok(None);
        }
        let mut cont = 1;
        while s < self.src.len() {
            let (c, next) = char_at(self.src, s);
            s = next;
            if c == close {
                cont -= 1;
                if cont == 0 {
                    return Ok(Some((s, p)));
                }
            } else if c == open {
                cont += 1;
            }
        }
        Ok(None)
    }

    fn max_expand(&mut self, s: usize, p: usize, ep: usize) -> Result<Option<usize>, String> {
        let mut end = s;
        while let Some(next) = self.single_match(end, p, ep) {
            end = next;
        }
        loop {
            if let Some(res) = self.do_match(end, ep + 1)? {
                return Ok(Some(res));
            }
            if end == s {
                return Ok(None);
            }
            // Back over one whole character.
            end -= 1;
            while end > s && is_continuation(self.src[end]) {
                end -= 1;
            }
        }
    }

    fn min_expand(&mut self, mut s: usize, p: usize, ep: usize) -> Result<Option<usize>, String> {
        loop {
            if let Some(res) = self.do_match(s, ep + 1)? {
                return Ok(Some(res));
            }
            match self.single_match(s, p, ep) {
                Some(next) => s = next,
                None => return Ok(None),
            }
        }
    }

    fn start_capture(&mut self, s: usize, p: usize, what: isize) -> Result<Option<usize>, String> {
        if self.level >= MAX_CAPTURES {
            return Err("too many captures".to_string());
        }
        self.capture[self.level] = Capture { init: s, len: what };
        self.level += 1;
        let res = self.do_match(s, p)?;
        if res.is_none() {
            self.level -= 1;
        }
        Ok(res)
    }

    fn end_capture(&mut self, s: usize, p: usize) -> Result<Option<usize>, String> {
        let l = self.capture_to_close()?;
        self.capture[l].len = (s - self.capture[l].init) as isize;
        let res = self.do_match(s, p)?;
        if res.is_none() {
            self.capture[l].len = CAP_UNFINISHED;
        }
        Ok(res)
    }

    fn capture_to_close(&self) -> Result<usize, String> {
        let mut level = self.level;
        while level > 0 {
            level -= 1;
            if self.capture[level].len == CAP_UNFINISHED {
                return Ok(level);
            }
        }
        Err("invalid pattern capture".to_string())
    }

    fn check_capture(&self, l: u8) -> Result<usize, String> {
        let index = l as isize - b'1' as isize;
        if index < 0
            || index as usize >= self.level
            || self.capture[index as usize].len == CAP_UNFINISHED
        {
            return Err(format!("invalid capture index %{}", index + 1));
        }
        Ok(index as usize)
    }

    fn match_capture(&self, s: usize, l: u8) -> Result<Option<usize>, String> {
        let l = self.check_capture(l)?;
        let len = self.capture[l].len as usize;
        let init = self.capture[l].init;
        if self.src.len() - s >= len && self.src[init..init + len] == self.src[s..s + len] {
            Ok(Some(s + len))
        } else {
            Ok(None)
        }
    }

    fn do_match(&mut self, mut s: usize, mut p: usize) -> Result<Option<usize>, String> {
        self.depth += 1;
        if self.depth > MAX_MATCH_DEPTH {
            return Err("pattern too complex".to_string());
        }
        let result = loop {
            if p >= self.pat.len() {
                break Some(s);
            }
            match self.pat[p] {
                b'(' => {
                    break if self.pat_at(p + 1) == b')' {
                        self.start_capture(s, p + 2, CAP_POSITION)?
                    } else {
                        self.start_capture(s, p + 1, CAP_UNFINISHED)?
                    };
                }
                b')' => break self.end_capture(s, p + 1)?,
                b'$' if p + 1 == self.pat.len() => {
                    break if s == self.src.len() { Some(s) } else { None };
                }
                b'%' if self.pat_at(p + 1) == b'b' => match self.match_balance(s, p + 2)? {
                    Some((next, after)) => {
                        s = next;
                        p = after;
                        continue;
                    }
                    None => break None,
                },
                b'%' if self.pat_at(p + 1) == b'f' => {
                    p += 2;
                    if self.pat_at(p) != b'[' {
                        return Err("missing '[' after '%f' in pattern".to_string());
                    }
                    let ep = self.class_end(p)?;
                    let previous = match (0..s).rev().find(|&i| !is_continuation(self.src[i])) {
                        Some(start) => char_at(self.src, start).0,
                        None => 0,
                    };
                    let current = if s < self.src.len() {
                        char_at(self.src, s).0
                    } else {
                        0
                    };
                    if !self.match_bracket_class(previous, p, ep - 1)
                        && self.match_bracket_class(current, p, ep - 1)
                    {
                        p = ep;
                        continue;
                    }
                    break None;
                }
                b'%' if self.pat_at(p + 1).is_ascii_digit() => {
                    match self.match_capture(s, self.pat[p + 1])? {
                        Some(next) => {
                            s = next;
                            p += 2;
                            continue;
                        }
                        None => break None,
                    }
                }
                _ => {
                    let ep = self.class_end(p)?;
                    let epc = self.pat_at(ep);
                    let Some(next) = self.single_match(s, p, ep) else {
                        if epc == b'*' || epc == b'?' || epc == b'-' {
                            p = ep + 1;
                            continue;
                        }
                        break None;
                    };
                    match epc {
                        b'?' => {
                            if let Some(res) = self.do_match(next, ep + 1)? {
                                break Some(res);
                            }
                            p = ep + 1;
                            continue;
                        }
                        b'+' => break self.max_expand(next, p, ep)?,
                        b'*' => break self.max_expand(s, p, ep)?,
                        b'-' => break self.min_expand(s, p, ep)?,
                        _ => {
                            s = next;
                            p = ep;
                            continue;
                        }
                    }
                }
            }
        };
        self.depth -= 1;
        Ok(result)
    }

    fn get_capture(&self, i: usize, s: usize, e: usize) -> Result<NykVal, String> {
        if i >= self.level {
            if i == 0 {
                return Ok(text(&self.src[s..e]));
            }
            return Err(format!("invalid capture index %{}", i + 1));
        }
        let capture = self.capture[i];
        match capture.len {
            CAP_UNFINISHED => Err("unfinished capture".to_string()),
            CAP_POSITION => Ok(NykVal::int(capture.init as i64 + 1)),
            len => Ok(text(&self.src[capture.init..capture.init + len as usize])),
        }
    }

    fn push_captures(
        &self,
        s: usize,
        e: usize,
        whole_if_none: bool,
    ) -> Result<Vec<NykVal>, String> {
        let count = if self.level == 0 && whole_if_none {
            1
        } else {
            self.level
        };
        (0..count).map(|i| self.get_capture(i, s, e)).collect()
    }
}

/// Whether the character `c` is in the class `%cl`. The classes are ASCII, so
/// other characters are only in the negated ones (`%S`, `%W`, ...).
fn match_class(c: u32, cl: u32) -> bool {
    let Ok(cl) = u8::try_from(cl) else {
        return c == cl;
    };
    // 0xFF is in no ASCII class, like the characters it stands for.
    let code = c;
    let c = u8::try_from(c).unwrap_or(0xFF);
    let result = match cl.to_ascii_lowercase() {
        b'a' => c.is_ascii_alphabetic(),
        b'c' => c.is_ascii_control(),
        b'd' => c.is_ascii_digit(),
        b'g' => c.is_ascii_graphic(),
        b'l' => c.is_ascii_lowercase(),
        b'p' => c.is_ascii_punctuation(),
        b's' => c.is_ascii_whitespace() || c == 0x0b,
        b'u' => c.is_ascii_uppercase(),
        b'w' => c.is_ascii_alphanumeric(),
        b'x' => c.is_ascii_hexdigit(),
        _ => return u32::from(cl) == code,
    };
    if cl.is_ascii_uppercase() {
        !result
    } else {
        result
    }
}

/// Shared implementation of `find` and `match`. Returns `[nil]` when there is
/// no match; otherwise `[start, end, captures...]` for `find` and the captures
/// (or whole match) for `match`.
fn find_aux(args: &[NykVal], find: bool) -> Res {
    let src = string_arg(args, 0, "s")?;
    let pat = string_arg(args, 1, "pattern")?;
    let init = pos_relat_start(opt_int_arg(args, 2, "init", 1)?, src.len());
    if init > src.len() + 1 {
        return Ok(vec![NykVal::NIL]);
    }
    let plain = match arg(args, 3).tag {
        TAG_BOOL => arg(args, 3).raw != 0,
        TAG_NIL => false,
        _ => return Err("plain must be a boolean".to_string()),
    };
    if find && (plain || !pat.iter().any(|c| SPECIALS.contains(c))) {
        let haystack = &src[init - 1..];
        let found = if pat.is_empty() {
            Some(0)
        } else {
            haystack.windows(pat.len()).position(|window| window == pat)
        };
        return Ok(match found {
            Some(offset) => vec![
                NykVal::int((init + offset) as i64),
                NykVal::int((init + offset + pat.len() - 1) as i64),
            ],
            None => vec![NykVal::NIL],
        });
    }
    let anchor = pat.first() == Some(&b'^');
    let p = usize::from(anchor);
    let mut ms = MatchState::new(src, pat);
    let mut s1 = next_boundary(src, init - 1);
    loop {
        ms.reset();
        if let Some(e) = ms.do_match(s1, p)? {
            if find {
                let mut values = vec![NykVal::int(s1 as i64 + 1), NykVal::int(e as i64)];
                values.extend(ms.push_captures(s1, e, false)?);
                return Ok(values);
            }
            return ms.push_captures(s1, e, true);
        }
        s1 = next_boundary(src, s1 + 1);
        if anchor || s1 > src.len() {
            return Ok(vec![NykVal::NIL]);
        }
    }
}

pub(crate) fn find(args: &[NykVal]) -> Res {
    find_aux(args, true)
}

pub(crate) fn match_(args: &[NykVal]) -> Res {
    find_aux(args, false)
}

// ---- gsub and gmatch -----------------------------------------------------------

fn append_replacement(
    ms: &MatchState,
    out: &mut Vec<u8>,
    s: usize,
    e: usize,
    replacement: NykVal,
) -> Result<(), String> {
    let whole = &ms.src[s..e];
    let value = match replacement.tag {
        TAG_STRING => {
            let t = bytes_of(replacement).unwrap_or(b"");
            let mut i = 0;
            while i < t.len() {
                if t[i] != b'%' {
                    out.push(t[i]);
                    i += 1;
                    continue;
                }
                i += 1;
                match t.get(i) {
                    Some(b'%') => out.push(b'%'),
                    Some(b'0') => out.extend_from_slice(whole),
                    Some(d @ b'1'..=b'9') => {
                        let capture = ms.get_capture((d - b'1') as usize, s, e)?;
                        out.extend_from_slice(&to_text(capture));
                    }
                    _ => return Err("invalid use of '%' in replacement string".to_string()),
                }
                i += 1;
            }
            return Ok(());
        }
        TAG_TABLE => {
            let key = ms.get_capture(0, s, e)?;
            // SAFETY: table values come from this runtime.
            unsafe { &*(replacement.raw as usize as *const Table) }.get(key)
        }
        _ => {
            let captures = ms.push_captures(s, e, true)?;
            call_value(replacement, &captures)
                .first()
                .copied()
                .unwrap_or(NykVal::NIL)
        }
    };
    match value.tag {
        TAG_NIL => out.extend_from_slice(whole),
        TAG_BOOL if value.raw == 0 => out.extend_from_slice(whole),
        TAG_STRING | TAG_INT | TAG_FLOAT | TAG_BIGINT => out.extend_from_slice(&to_text(value)),
        _ => {
            return Err(format!(
                "invalid replacement value (a {})",
                value.type_name()
            ));
        }
    }
    Ok(())
}

/// `gsub(s, pattern, replacement, n?)`: every match (or the first `n`)
/// replaced by a template string, a table lookup or a function call.
pub(crate) fn gsub(args: &[NykVal]) -> Res {
    let src = string_arg(args, 0, "s")?;
    let pat = string_arg(args, 1, "pattern")?;
    let replacement = arg(args, 2);
    match replacement.tag {
        TAG_STRING | TAG_TABLE | crate::TAG_FN | crate::TAG_NATIVE | crate::TAG_BUILTIN_PRINT => {}
        TAG_NIL => return Err("replacement must be provided".to_string()),
        _ => return Err("replacement must be a string, table or function".to_string()),
    }
    let max = if arg(args, 3).tag == TAG_NIL {
        i64::MAX
    } else {
        int_arg(args, 3, "n")?
    };
    let anchor = pat.first() == Some(&b'^');
    let p = usize::from(anchor);
    let mut ms = MatchState::new(src, pat);
    let mut out = Vec::with_capacity(src.len());
    let mut pos = 0usize;
    let mut last_match: Option<usize> = None;
    let mut n = 0i64;
    while n < max {
        ms.reset();
        match ms.do_match(pos, p)? {
            Some(e) if Some(e) != last_match => {
                n += 1;
                append_replacement(&ms, &mut out, pos, e, replacement)?;
                pos = e;
                last_match = Some(e);
            }
            _ if pos < src.len() => {
                let next = next_boundary(src, pos + 1);
                out.extend_from_slice(&src[pos..next]);
                pos = next;
            }
            _ => break,
        }
        if anchor {
            break;
        }
    }
    out.extend_from_slice(&src[pos.min(src.len())..]);
    Ok(vec![text(&out), NykVal::int(n)])
}

/// The state table of a `gmatch` iterator, which is its first argument.
fn gmatch_state(args: &[NykVal]) -> Result<&'static mut Table, String> {
    let state = arg(args, 0);
    if state.tag != TAG_TABLE {
        return Err("gmatch iterator called without its state".to_string());
    }
    // SAFETY: table values come from this runtime.
    Ok(unsafe { &mut *(state.raw as usize as *mut Table) })
}

/// One step of a `gmatch` iterator: a callable table whose fields hold the
/// subject, the pattern and how far matching has got.
pub(crate) fn gmatch_step(args: &[NykVal]) -> Res {
    let state = gmatch_state(args)?;
    let field = |name: &'static std::ffi::CStr| state.get(NykVal::static_str(name));
    let (Some(src), Some(pat), pos) = (bytes_of(field(c"s")), bytes_of(field(c"p")), field(c"pos"))
    else {
        return Err("gmatch iterator state is corrupt".to_string());
    };
    if pos.tag != TAG_INT {
        return Err("gmatch iterator state is corrupt".to_string());
    }
    let last = field(c"last");
    let last = (last.tag == TAG_INT).then_some(last.raw as usize);
    let anchor = pat.first() == Some(&b'^');
    let p = usize::from(anchor);
    let mut ms = MatchState::new(src, pat);
    let mut start = pos.raw as usize;
    while start <= src.len() {
        ms.reset();
        if let Some(e) = ms.do_match(start, p)?
            && Some(e) != last
        {
            let next = if anchor { src.len() + 1 } else { e };
            crate::args::set_field(state, c"pos", NykVal::int(next as i64));
            crate::args::set_field(state, c"last", NykVal::int(e as i64));
            return ms.push_captures(start, e, true);
        }
        if anchor {
            break;
        }
        start = next_boundary(src, start + 1);
    }
    crate::args::set_field(state, c"pos", NykVal::int(src.len() as i64 + 1));
    Ok(vec![NykVal::NIL])
}

/// `gmatch(s, pattern)`: an iterator over every match, yielding its captures
/// (or the whole match). Works in a generic `for` and when called directly.
pub(crate) fn gmatch(args: &[NykVal]) -> Res {
    let s = string_arg(args, 0, "s")?;
    let pattern = string_arg(args, 1, "pattern")?;
    let mut state = Table {
        call: stdlib::native_index("gmatch iterator"),
        ..Table::default()
    };
    crate::args::set_field(&mut state, c"s", NykVal::string(s));
    crate::args::set_field(&mut state, c"p", NykVal::string(pattern));
    crate::args::set_field(&mut state, c"pos", NykVal::int(0));
    Ok(vec![table_of(state)])
}

// ---- small conveniences -------------------------------------------------------

fn trim_with(args: &[NykVal], left: bool, right: bool) -> Res {
    let s = lossy(string_arg(args, 0, "s")?);
    let chars = if arg(args, 1).tag == TAG_NIL {
        None
    } else {
        Some(lossy(string_arg(args, 1, "chars")?))
    };
    let matches = |c: char| match &chars {
        Some(set) => set.contains(c),
        None => c.is_whitespace(),
    };
    let mut out: &str = &s;
    if left {
        out = out.trim_start_matches(matches);
    }
    if right {
        out = out.trim_end_matches(matches);
    }
    Ok(vec![NykVal::string(out.as_bytes())])
}

pub(crate) fn trim(args: &[NykVal]) -> Res {
    trim_with(args, true, true)
}

pub(crate) fn ltrim(args: &[NykVal]) -> Res {
    trim_with(args, true, false)
}

pub(crate) fn rtrim(args: &[NykVal]) -> Res {
    trim_with(args, false, true)
}

pub(crate) fn startswith(args: &[NykVal]) -> Res {
    let s = string_arg(args, 0, "s")?;
    let prefix = string_arg(args, 1, "prefix")?;
    Ok(vec![NykVal::bool(s.starts_with(prefix))])
}

pub(crate) fn endswith(args: &[NykVal]) -> Res {
    let s = string_arg(args, 0, "s")?;
    let suffix = string_arg(args, 1, "suffix")?;
    Ok(vec![NykVal::bool(s.ends_with(suffix))])
}

pub(crate) fn len(args: &[NykVal]) -> Res {
    Ok(vec![NykVal::int(string_arg(args, 0, "s")?.len() as i64)])
}

// ---- string.format -----------------------------------------------------------

#[derive(Default, Clone, Copy)]
struct FormatSpec {
    left: bool,
    plus: bool,
    space: bool,
    alt: bool,
    zero: bool,
    width: usize,
    precision: Option<usize>,
}

impl FormatSpec {
    /// Pad `body` (already carrying its own sign/prefix of `prefix_len` bytes)
    /// to the requested width.
    fn pad(&self, body: String, prefix_len: usize, numeric: bool) -> String {
        if body.chars().count() >= self.width {
            return body;
        }
        let fill = self.width - body.chars().count();
        if self.left {
            format!("{}{}", body, " ".repeat(fill))
        } else if self.zero && numeric {
            let (prefix, digits) = body.split_at(prefix_len);
            format!("{}{}{}", prefix, "0".repeat(fill), digits)
        } else {
            format!("{}{}", " ".repeat(fill), body)
        }
    }

    fn sign(&self, negative: bool) -> &'static str {
        if negative {
            "-"
        } else if self.plus {
            "+"
        } else if self.space {
            " "
        } else {
            ""
        }
    }
}

/// An integer for `%d` and friends.
fn format_integer_arg(value: NykVal) -> Result<BigInt, String> {
    match Num::of(value) {
        Some(Num::Int(i)) => Ok(BigInt::from(i)),
        Some(Num::Big(b)) => Ok(b.clone()),
        Some(Num::Float(f)) => BigInt::from_f64(f)
            .filter(|_| f.fract() == 0.0)
            .ok_or_else(|| "number has no integer representation".to_string()),
        None => Err(format!("expected a number, got {}", value.type_name())),
    }
}

fn format_decimal(spec: &FormatSpec, value: BigInt) -> String {
    let negative = value.is_negative();
    let mut digits = value.magnitude().to_string();
    if let Some(precision) = spec.precision {
        if digits.len() < precision {
            digits = format!("{}{}", "0".repeat(precision - digits.len()), digits);
        }
        if precision == 0 && value.is_zero() {
            digits.clear();
        }
    }
    let sign = spec.sign(negative);
    let zero = spec.zero && spec.precision.is_none();
    FormatSpec { zero, ..*spec }.pad(format!("{}{}", sign, digits), sign.len(), true)
}

fn format_unsigned(spec: &FormatSpec, value: BigInt, radix: u32, upper: bool) -> String {
    // Negative values wrap like a 64-bit unsigned integer, as in C/Lua.
    let value = if value.is_negative() {
        (BigInt::from(1) << 64u32) + value
    } else {
        value
    };
    let mut digits = value.to_str_radix(radix);
    if upper {
        digits = digits.to_uppercase();
    }
    if let Some(precision) = spec.precision {
        if digits.len() < precision {
            digits = format!("{}{}", "0".repeat(precision - digits.len()), digits);
        }
        if precision == 0 && value.is_zero() {
            digits.clear();
        }
    }
    let prefix = if spec.alt && !value.is_zero() {
        match (radix, upper) {
            (16, false) => "0x",
            (16, true) => "0X",
            (8, _) if !digits.starts_with('0') => "0",
            _ => "",
        }
    } else {
        ""
    };
    let zero = spec.zero && spec.precision.is_none();
    FormatSpec { zero, ..*spec }.pad(format!("{}{}", prefix, digits), prefix.len(), true)
}

fn exponent_form(value: f64, precision: usize, upper: bool) -> String {
    let formatted = format!("{:.*e}", precision, value);
    let (mantissa, exponent) = formatted
        .split_once('e')
        .unwrap_or((formatted.as_str(), "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let e = if upper { 'E' } else { 'e' };
    format!(
        "{}{}{}{:02}",
        mantissa,
        e,
        if exponent < 0 { '-' } else { '+' },
        exponent.abs()
    )
}

fn strip_trailing_zeros(text: String) -> String {
    if let Some((mantissa, exponent)) = text.split_once(['e', 'E']) {
        let e = if text.contains('E') { "E" } else { "e" };
        return format!(
            "{}{}{}",
            strip_trailing_zeros(mantissa.to_string()),
            e,
            exponent
        );
    }
    if !text.contains('.') {
        return text;
    }
    let trimmed = text.trim_end_matches('0');
    trimmed.trim_end_matches('.').to_string()
}

fn hex_float(value: f64, precision: Option<usize>, upper: bool) -> String {
    let bits = value.to_bits();
    let exponent_bits = ((bits >> 52) & 0x7ff) as i32;
    let mut fraction = bits & ((1u64 << 52) - 1);
    let (lead, mut exponent) = if exponent_bits == 0 {
        if fraction == 0 {
            (0u64, 0)
        } else {
            (0u64, -1022)
        }
    } else {
        (1u64, exponent_bits - 1023)
    };
    let mut lead = lead;
    let mut hex = if let Some(precision) = precision.filter(|p| *p < 13) {
        // Round the 52-bit fraction to `precision` hex digits (half away from zero).
        let drop = 52 - precision * 4;
        let half = 1u64 << (drop - 1);
        fraction += half;
        if fraction >> 52 != 0 {
            lead += 1;
            fraction &= (1u64 << 52) - 1;
        }
        fraction >>= drop;
        if precision == 0 {
            String::new()
        } else {
            format!("{:0width$x}", fraction, width = precision)
        }
    } else {
        let mut text = format!("{:013x}", fraction);
        match precision {
            Some(precision) => text.push_str(&"0".repeat(precision - 13)),
            None => text = text.trim_end_matches('0').to_string(),
        }
        text
    };
    if lead == 2 {
        lead = 1;
        exponent += 1;
    }
    if upper {
        hex = hex.to_uppercase();
    }
    let dot = if hex.is_empty() { "" } else { "." };
    let (x, p) = if upper { ('X', 'P') } else { ('x', 'p') };
    format!("0{}{}{}{}{}{:+}", x, lead, dot, hex, p, exponent)
}

fn format_float(spec: &FormatSpec, value: f64, conv: u8) -> String {
    let negative = value.is_sign_negative() && !value.is_nan();
    let magnitude = value.abs();
    let upper = conv.is_ascii_uppercase();
    let sign = spec.sign(negative);
    if !value.is_finite() {
        let body = if value.is_nan() { "nan" } else { "inf" };
        let body = if upper {
            body.to_uppercase()
        } else {
            body.to_string()
        };
        return FormatSpec {
            zero: false,
            ..*spec
        }
        .pad(format!("{}{}", sign, body), sign.len(), false);
    }
    let body = match conv.to_ascii_lowercase() {
        b'f' => {
            let mut text = format!("{:.*}", spec.precision.unwrap_or(6), magnitude);
            if spec.alt && !text.contains('.') {
                text.push('.');
            }
            text
        }
        b'e' => exponent_form(magnitude, spec.precision.unwrap_or(6), upper),
        b'g' => {
            let precision = match spec.precision {
                Some(0) => 1,
                Some(p) => p,
                None => 6,
            };
            let exponent = if magnitude == 0.0 {
                0
            } else {
                exponent_form(magnitude, precision - 1, false)
                    .split_once('e')
                    .and_then(|(_, e)| e.parse::<i32>().ok())
                    .unwrap_or(0)
            };
            let text = if exponent < -4 || exponent >= precision as i32 {
                exponent_form(magnitude, precision - 1, upper)
            } else {
                format!(
                    "{:.*}",
                    (precision as i32 - 1 - exponent) as usize,
                    magnitude
                )
            };
            if spec.alt {
                text
            } else {
                strip_trailing_zeros(text)
            }
        }
        b'a' => hex_float(magnitude, spec.precision, upper),
        _ => unreachable!("only float conversions reach format_float"),
    };
    spec.pad(format!("{}{}", sign, body), sign.len(), true)
}

fn quote_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    let chars: Vec<char> = s.chars().collect();
    for (index, c) in chars.iter().enumerate() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\0' => out.push_str("\\0"),
            c if c.is_ascii_control() => {
                // Use three digits when a digit follows, so the escape stays unambiguous.
                if chars
                    .get(index + 1)
                    .is_some_and(|next| next.is_ascii_digit())
                {
                    out.push_str(&format!("\\{:03}", *c as u32));
                } else {
                    out.push_str(&format!("\\{}", *c as u32));
                }
            }
            c => out.push(*c),
        }
    }
    out.push('"');
    out
}

fn format_quoted(value: NykVal) -> Result<String, String> {
    Ok(match value.tag {
        TAG_STRING => quote_string(&lossy(bytes_of(value).unwrap_or(b""))),
        TAG_INT => value.raw.to_string(),
        TAG_BIGINT => String::from_utf8_lossy(&to_text(value)).into_owned(),
        TAG_FLOAT => {
            let value = f64::from_bits(value.raw as u64);
            if value.is_infinite() {
                if value > 0.0 {
                    "1e9999".to_string()
                } else {
                    "-1e9999".to_string()
                }
            } else if value.is_nan() {
                "(0/0)".to_string()
            } else if value.fract() == 0.0 && value.abs() < 1e15 {
                format!("{}.0", value as i64)
            } else {
                let sign = if value < 0.0 { "-" } else { "" };
                format!("{}{}", sign, hex_float(value.abs(), None, false))
            }
        }
        TAG_NIL => "nil".to_string(),
        TAG_BOOL => (value.raw != 0).to_string(),
        _ => return Err(format!("value has no literal form ({})", value.type_name())),
    })
}

pub(crate) fn format(args: &[NykVal]) -> Res {
    let fmt = string_arg(args, 0, "formatstring")?;
    let mut out = String::with_capacity(fmt.len());
    let mut arg_index = 1usize;
    let mut i = 0usize;
    let mut literal_start = 0usize;
    while i < fmt.len() {
        if fmt[i] != b'%' {
            i += 1;
            continue;
        }
        out.push_str(&lossy(&fmt[literal_start..i]));
        i += 1;
        if i >= fmt.len() {
            return Err("invalid conversion '%' to 'format'".to_string());
        }
        if fmt[i] == b'%' {
            out.push('%');
            i += 1;
            literal_start = i;
            continue;
        }
        let spec_start = i;
        let mut spec = FormatSpec::default();
        while i < fmt.len() && b"-+ #0".contains(&fmt[i]) {
            match fmt[i] {
                b'-' => spec.left = true,
                b'+' => spec.plus = true,
                b' ' => spec.space = true,
                b'#' => spec.alt = true,
                _ => spec.zero = true,
            }
            i += 1;
        }
        let mut width_digits = 0;
        while i < fmt.len() && fmt[i].is_ascii_digit() {
            spec.width = spec.width * 10 + (fmt[i] - b'0') as usize;
            width_digits += 1;
            i += 1;
        }
        if width_digits > 2 {
            return Err("invalid conversion (width too long)".to_string());
        }
        if i < fmt.len() && fmt[i] == b'.' {
            i += 1;
            let mut precision = 0usize;
            let mut precision_digits = 0;
            while i < fmt.len() && fmt[i].is_ascii_digit() {
                precision = precision * 10 + (fmt[i] - b'0') as usize;
                precision_digits += 1;
                i += 1;
            }
            if precision_digits > 2 {
                return Err("invalid conversion (precision too long)".to_string());
            }
            spec.precision = Some(precision);
        }
        if i >= fmt.len() {
            return Err(format!(
                "invalid conversion '%{}' to 'format'",
                lossy(&fmt[spec_start..])
            ));
        }
        let conv = fmt[i];
        i += 1;
        literal_start = i;

        let mut next_arg = || -> Result<NykVal, String> {
            let value = args
                .get(arg_index)
                .copied()
                .ok_or_else(|| format!("bad argument #{} to 'format' (no value)", arg_index))?;
            arg_index += 1;
            Ok(value)
        };

        let piece = match conv {
            b'd' | b'i' => format_decimal(&spec, format_integer_arg(next_arg()?)?),
            b'u' => format_unsigned(&spec, format_integer_arg(next_arg()?)?, 10, false),
            b'x' => format_unsigned(&spec, format_integer_arg(next_arg()?)?, 16, false),
            b'X' => format_unsigned(&spec, format_integer_arg(next_arg()?)?, 16, true),
            b'o' => format_unsigned(&spec, format_integer_arg(next_arg()?)?, 8, false),
            b'c' => {
                let code = u32::try_from(format_integer_arg(next_arg()?)?)
                    .ok()
                    .and_then(char::from_u32)
                    .ok_or_else(|| "bad argument to '%c' (invalid character code)".to_string())?;
                spec.pad(code.to_string(), 0, false)
            }
            b'e' | b'E' | b'f' | b'F' | b'g' | b'G' | b'a' | b'A' => {
                let value = next_arg()?;
                let f = number(value).ok_or_else(|| "expected a number".to_string())?;
                format_float(&spec, f, conv)
            }
            b's' => {
                let value = next_arg()?;
                let text = lossy(&crate::display(value)).into_owned();
                let text = match spec.precision {
                    Some(precision) => text.chars().take(precision).collect(),
                    None => text,
                };
                spec.pad(text, 0, false)
            }
            b'q' => {
                if spec.width != 0 || spec.precision.is_some() || spec.left || spec.zero {
                    return Err("specifier '%q' cannot have modifiers".to_string());
                }
                format_quoted(next_arg()?)?
            }
            other => {
                return Err(format!(
                    "invalid conversion '%{}{}' to 'format'",
                    lossy(&fmt[spec_start..i - 1]),
                    other as char
                ));
            }
        };
        out.push_str(&piece);
    }
    out.push_str(&lossy(&fmt[literal_start..]));
    Ok(vec![NykVal::string(out.as_bytes())])
}
