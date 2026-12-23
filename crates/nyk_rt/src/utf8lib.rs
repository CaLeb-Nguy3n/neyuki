//! The `utf8` library of native builds, ported from the VM's
//! `src/vm/libs/utf8.rs`: these functions work in characters (code points)
//! where `string` works in bytes. Byte positions are 1-based like
//! everywhere else.

use crate::args::{arg, set_field, str_arg, table_of};
use crate::strlib::{pos_relat_end, pos_relat_start};
use crate::{NykVal, TAG_BIGINT, TAG_FLOAT, TAG_INT, TAG_NIL, TAG_TABLE, Table, stdlib};

type Res = Result<Vec<NykVal>, String>;

/// A string argument as `str`. Strings made by the program are UTF-8, but a
/// buffer or `string.char` can make one that is not.
fn utf8_arg(args: &[NykVal], index: usize, name: &str) -> Result<&'static str, String> {
    std::str::from_utf8(str_arg(args, index, name)?).map_err(|err| {
        format!(
            "{} is not valid UTF-8 (at byte {})",
            name,
            err.valid_up_to() + 1
        )
    })
}

/// A named integer argument, with the messages of the VM's
/// `src/vm/libs/args.rs` (the string library's differ).
fn int_arg(args: &[NykVal], index: usize, name: &str) -> Result<i64, String> {
    let val = arg(args, index);
    match val.tag {
        TAG_INT => Ok(val.raw),
        TAG_FLOAT => {
            let f = f64::from_bits(val.raw as u64);
            if !f.is_finite() || f.fract() != 0.0 {
                Err(format!("{} must be an integer", name))
            } else if f >= i64::MIN as f64 && f < i64::MAX as f64 {
                Ok(f as i64)
            } else {
                Err(format!("{} is out of range", name))
            }
        }
        TAG_BIGINT => Err(format!("{} is out of range", name)),
        TAG_NIL => Err(format!("{} must be provided", name)),
        _ => Err(format!(
            "{} must be an integer, got {}",
            name,
            val.type_name()
        )),
    }
}

/// An optional integer argument with a default.
fn opt_int_arg(args: &[NykVal], index: usize, name: &str, default: i64) -> Result<i64, String> {
    if arg(args, index).tag == TAG_NIL {
        Ok(default)
    } else {
        int_arg(args, index, name)
    }
}

/// `utf8.char(...)`: the string made of the given code points.
pub(crate) fn char(args: &[NykVal]) -> Res {
    let mut out = String::with_capacity(args.len());
    for index in 0..args.len() {
        let code = int_arg(args, index, &format!("code point {}", index + 1))?;
        let c = u32::try_from(code)
            .ok()
            .and_then(char::from_u32)
            .ok_or_else(|| format!("code point {} is not a valid character", code))?;
        out.push(c);
    }
    Ok(vec![NykVal::string(out.as_bytes())])
}

/// The byte range `i..=j` (1-based, negative from the end) as a 0-based
/// half-open range that starts on a character boundary.
fn byte_range(s: &str, i: i64, j: i64) -> Result<(usize, usize), String> {
    let start = pos_relat_start(i, s.len()) - 1;
    let end = pos_relat_end(j, s.len());
    if start > s.len() {
        return Err(format!("byte position {} is out of bounds", i));
    }
    if !s.is_char_boundary(start) {
        return Err(format!("byte position {} is inside a character", start + 1));
    }
    Ok((start, end.max(start)))
}

/// `utf8.codepoint(s, i?, j?)`: the code points of the characters that
/// start between byte positions `i` and `j` (both default to `i`).
pub(crate) fn codepoint(args: &[NykVal]) -> Res {
    let s = utf8_arg(args, 0, "s")?;
    let i = opt_int_arg(args, 1, "i", 1)?;
    let j = opt_int_arg(args, 2, "j", i)?;
    let (start, end) = byte_range(s, i, j)?;
    Ok(s[start..]
        .char_indices()
        .take_while(|(offset, _)| start + offset < end)
        .map(|(_, c)| NykVal::int(i64::from(u32::from(c))))
        .collect())
}

/// `utf8.len(s, i?, j?)`: how many characters start between byte positions
/// `i` and `j`.
pub(crate) fn len(args: &[NykVal]) -> Res {
    let s = utf8_arg(args, 0, "s")?;
    let i = opt_int_arg(args, 1, "i", 1)?;
    let j = opt_int_arg(args, 2, "j", -1)?;
    let (start, end) = byte_range(s, i, j)?;
    let count = s[start..]
        .char_indices()
        .take_while(|(offset, _)| start + offset < end)
        .count();
    Ok(vec![NykVal::int(count as i64)])
}

/// `utf8.offset(s, n, i?)`: the byte position where the `n`th character
/// counting from byte position `i` starts (backwards for a negative `n`;
/// `n = 0` finds the start of the character containing `i`), or nil.
pub(crate) fn offset(args: &[NykVal]) -> Res {
    let s = utf8_arg(args, 0, "s")?;
    let n = int_arg(args, 1, "n")?;
    let default_i = if n >= 0 { 1 } else { s.len() as i64 + 1 };
    let i = opt_int_arg(args, 2, "i", default_i)?;
    let mut pos = pos_relat_start(i, s.len()) - 1;
    if pos > s.len() {
        return Ok(vec![NykVal::NIL]);
    }
    if n == 0 {
        while pos > 0 && !s.is_char_boundary(pos) {
            pos -= 1;
        }
        return Ok(vec![NykVal::int(pos as i64 + 1)]);
    }
    if !s.is_char_boundary(pos) {
        return Err(format!("byte position {} is inside a character", pos + 1));
    }
    let found = if n > 0 {
        s[pos..]
            .char_indices()
            .map(|(offset, _)| pos + offset)
            .chain(std::iter::once(s.len()))
            .nth((n - 1) as usize)
    } else {
        s[..pos]
            .char_indices()
            .rev()
            .map(|(offset, _)| offset)
            .nth(n.unsigned_abs() as usize - 1)
    };
    Ok(vec![match found {
        Some(p) if p <= s.len() => NykVal::int(p as i64 + 1),
        _ => NykVal::NIL,
    }])
}

/// `utf8.sub(s, i, j?)`: the characters from the `i`th to the `j`th,
/// counted like `string.sub` counts bytes (negative from the end).
pub(crate) fn sub(args: &[NykVal]) -> Res {
    let s = utf8_arg(args, 0, "s")?;
    let i = opt_int_arg(args, 1, "i", 1)?;
    let j = opt_int_arg(args, 2, "j", -1)?;
    let count = s.chars().count();
    let first = pos_relat_start(i, count);
    let last = pos_relat_end(j, count);
    if first > last {
        return Ok(vec![NykVal::string(b"")]);
    }
    let out: String = s.chars().skip(first - 1).take(last + 1 - first).collect();
    Ok(vec![NykVal::string(out.as_bytes())])
}

/// An iterator over `s`: a callable table holding the string and the next
/// byte offset, which `step` (a native's name) advances.
fn iterator(s: &str, step: &str) -> NykVal {
    let mut state = Table {
        call: stdlib::native_index(step),
        ..Table::default()
    };
    set_field(&mut state, c"s", NykVal::string(s.as_bytes()));
    set_field(&mut state, c"pos", NykVal::int(0));
    table_of(state)
}

/// The next character of an iterator (its first argument), advancing it.
fn next_char(args: &[NykVal]) -> Option<(usize, char)> {
    let state = arg(args, 0);
    if state.tag != TAG_TABLE {
        return None;
    }
    // SAFETY: table values come from this runtime.
    let state = unsafe { &mut *(state.raw as usize as *mut Table) };
    let s = crate::args::bytes_of(state.get(NykVal::static_str(c"s")))?;
    let pos = state.get(NykVal::static_str(c"pos"));
    if pos.tag != TAG_INT {
        return None;
    }
    let pos = pos.raw as usize;
    let c = std::str::from_utf8(s.get(pos..)?).ok()?.chars().next()?;
    set_field(state, c"pos", NykVal::int((pos + c.len_utf8()) as i64));
    Some((pos, c))
}

/// One step of a `utf8.codes` iterator: the position and code point.
pub(crate) fn codes_step(args: &[NykVal]) -> Res {
    Ok(match next_char(args) {
        Some((pos, c)) => vec![
            NykVal::int(pos as i64 + 1),
            NykVal::int(i64::from(u32::from(c))),
        ],
        None => vec![NykVal::NIL],
    })
}

/// One step of a `utf8.chars` iterator: the character as a string.
pub(crate) fn chars_step(args: &[NykVal]) -> Res {
    Ok(match next_char(args) {
        Some((_, c)) => vec![NykVal::string(c.encode_utf8(&mut [0; 4]).as_bytes())],
        None => vec![NykVal::NIL],
    })
}

/// `utf8.codes(s)`: iterates `position, code point` for each character.
pub(crate) fn codes(args: &[NykVal]) -> Res {
    Ok(vec![iterator(
        utf8_arg(args, 0, "s")?,
        "utf8 codes iterator",
    )])
}

/// `utf8.chars(s)`: iterates each character as a string.
pub(crate) fn chars(args: &[NykVal]) -> Res {
    Ok(vec![iterator(
        utf8_arg(args, 0, "s")?,
        "utf8 chars iterator",
    )])
}
