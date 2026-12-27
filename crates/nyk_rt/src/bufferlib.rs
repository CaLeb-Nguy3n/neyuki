//! The `buffer` library, ported from the VM's `src/vm/libs/buffer.rs`:
//! blocks of bytes for binary data such as the contents of a `.wav` file
//! (`fs.readBuffer`). Offsets are 0-based; numbers are little-endian unless
//! the optional last argument `bigEndian` is true.
//!
//! A buffer value (tag [`TAG_BUFFER`]) points to a `Vec<u8>` in the collected
//! heap; its address is its identity.

use std::ops::Range;

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};

use crate::args::{arg, bool_arg, number_arg, str_arg, text};
use crate::{NykVal, TAG_BIGINT, TAG_BUFFER, TAG_FLOAT, TAG_INT, TAG_NIL, bigint};

type Res = Result<Vec<NykVal>, String>;

const MAX_SIZE: usize = 1024 * 1024 * 1024;

/// A new buffer value holding `data`.
pub(crate) fn new_buffer(data: Vec<u8>) -> NykVal {
    crate::gc::new_buffer(data)
}

/// The bytes of a buffer value.
///
/// # Safety
///
/// `val` must be a buffer of this runtime, and the result must not be held
/// across another access to the same buffer.
pub(crate) unsafe fn bytes<'a>(val: NykVal) -> &'a mut Vec<u8> {
    // SAFETY: guaranteed by the caller.
    unsafe { &mut *(val.raw as usize as *mut Vec<u8>) }
}

fn buffer_arg(args: &[NykVal], index: usize, name: &str) -> Result<&'static mut Vec<u8>, String> {
    let val = arg(args, index);
    match val.tag {
        // SAFETY: buffer values come from this runtime.
        TAG_BUFFER => Ok(unsafe { bytes(val) }),
        TAG_NIL => Err(format!("{} must be provided", name)),
        _ => Err(format!(
            "{} must be a buffer, got {}",
            name,
            val.type_name()
        )),
    }
}

fn size_arg(args: &[NykVal], index: usize, name: &str) -> Result<usize, String> {
    let val = arg(args, index);
    match val.tag {
        TAG_INT if val.raw >= 0 => Ok(val.raw as usize),
        TAG_FLOAT => {
            let f = f64::from_bits(val.raw as u64);
            if f >= 0.0 && f.fract() == 0.0 && f < 9e15 {
                Ok(f as usize)
            } else {
                Err(format!("{} must be a non-negative integer", name))
            }
        }
        TAG_INT | TAG_BIGINT => Err(format!("{} must be a non-negative integer", name)),
        TAG_NIL => Err(format!("{} must be provided", name)),
        _ => Err(format!(
            "{} must be a number, got {}",
            name,
            val.type_name()
        )),
    }
}

fn opt_size_arg(
    args: &[NykVal],
    index: usize,
    name: &str,
    default: usize,
) -> Result<usize, String> {
    if arg(args, index).tag == TAG_NIL {
        Ok(default)
    } else {
        size_arg(args, index, name)
    }
}

/// The low 64 bits of an integer argument, in two's complement.
fn bits_arg(args: &[NykVal], index: usize, name: &str) -> Result<u64, String> {
    let val = arg(args, index);
    match val.tag {
        TAG_INT => Ok(val.raw as u64),
        TAG_BIGINT => Ok(bigint::of(val).map_or(0, bigint::low_word)),
        TAG_FLOAT => {
            let f = f64::from_bits(val.raw as u64);
            if f.fract() == 0.0 && f.is_finite() {
                Ok(f as i64 as u64)
            } else {
                Err(format!(
                    "{} must be an integer, got {}",
                    name,
                    val.type_name()
                ))
            }
        }
        TAG_NIL => Err(format!("{} must be provided", name)),
        _ => Err(format!(
            "{} must be an integer, got {}",
            name,
            val.type_name()
        )),
    }
}

fn range(data: &[u8], offset: usize, size: usize) -> Result<Range<usize>, String> {
    match offset.checked_add(size) {
        Some(end) if end <= data.len() => Ok(offset..end),
        _ => Err(format!(
            "buffer access out of bounds: offset {} size {} in a buffer of {} bytes",
            offset,
            size,
            data.len()
        )),
    }
}

fn check_size(size: usize) -> Result<(), String> {
    if size > MAX_SIZE {
        return Err(format!("size {} exceeds the 1 GiB limit", size));
    }
    Ok(())
}

pub(crate) fn create(args: &[NykVal]) -> Res {
    let size = size_arg(args, 0, "size")?;
    check_size(size)?;
    Ok(vec![new_buffer(vec![0; size])])
}

pub(crate) fn fromstring(args: &[NykVal]) -> Res {
    Ok(vec![new_buffer(str_arg(args, 0, "s")?.to_vec())])
}

pub(crate) fn tostring(args: &[NykVal]) -> Res {
    Ok(vec![text(buffer_arg(args, 0, "b")?)])
}

pub(crate) fn len(args: &[NykVal]) -> Res {
    Ok(vec![NykVal::int(buffer_arg(args, 0, "b")?.len() as i64)])
}

fn read_int(args: &[NykVal], size: usize, signed: bool) -> Res {
    let b = buffer_arg(args, 0, "b")?;
    let offset = size_arg(args, 1, "offset")?;
    let big_endian = bool_arg(args, 2, "bigEndian")?;
    let r = range(b, offset, size)?;
    let mut raw = [0u8; 8];
    if big_endian {
        raw[8 - size..].copy_from_slice(&b[r]);
        raw.reverse();
    } else {
        raw[..size].copy_from_slice(&b[r]);
    }
    let unsigned = u64::from_le_bytes(raw);
    let value = if signed {
        let shift = 64 - size * 8;
        NykVal::int(((unsigned << shift) as i64) >> shift)
    } else {
        bigint::unsigned(unsigned)
    };
    Ok(vec![value])
}

fn write_int(args: &[NykVal], size: usize) -> Res {
    let b = buffer_arg(args, 0, "b")?;
    let offset = size_arg(args, 1, "offset")?;
    let value = bits_arg(args, 2, "value")?;
    let big_endian = bool_arg(args, 3, "bigEndian")?;
    let r = range(b, offset, size)?;
    let le = value.to_le_bytes();
    let dest = &mut b[r];
    dest.copy_from_slice(&le[..size]);
    if big_endian {
        dest.reverse();
    }
    Ok(Vec::new())
}

macro_rules! ints {
    ($($read:ident, $write:ident, $size:literal, $signed:literal;)*) => {
        $(
            pub(crate) fn $read(args: &[NykVal]) -> Res {
                read_int(args, $size, $signed)
            }
            pub(crate) fn $write(args: &[NykVal]) -> Res {
                write_int(args, $size)
            }
        )*
    };
}

ints! {
    readi8, writei8, 1, true;
    readu8, writeu8, 1, false;
    readi16, writei16, 2, true;
    readu16, writeu16, 2, false;
    readi32, writei32, 4, true;
    readu32, writeu32, 4, false;
    readi64, writei64, 8, true;
    readu64, writeu64, 8, false;
}

fn read_bytes<const N: usize>(args: &[NykVal]) -> Result<([u8; N], bool), String> {
    let b = buffer_arg(args, 0, "b")?;
    let r = range(b, size_arg(args, 1, "offset")?, N)?;
    let mut raw = [0u8; N];
    raw.copy_from_slice(&b[r]);
    Ok((raw, bool_arg(args, 2, "bigEndian")?))
}

fn write_bytes<const N: usize>(args: &[NykVal], le: [u8; N], be: [u8; N]) -> Res {
    let b = buffer_arg(args, 0, "b")?;
    let r = range(b, size_arg(args, 1, "offset")?, N)?;
    let raw = if bool_arg(args, 3, "bigEndian")? {
        be
    } else {
        le
    };
    b[r].copy_from_slice(&raw);
    Ok(Vec::new())
}

pub(crate) fn readf32(args: &[NykVal]) -> Res {
    let (raw, be) = read_bytes::<4>(args)?;
    let value = if be {
        f32::from_be_bytes(raw)
    } else {
        f32::from_le_bytes(raw)
    };
    Ok(vec![NykVal::float(f64::from(value))])
}

pub(crate) fn writef32(args: &[NykVal]) -> Res {
    buffer_arg(args, 0, "b")?;
    let value = number_arg(args, 2, "value")? as f32;
    write_bytes(args, value.to_le_bytes(), value.to_be_bytes())
}

pub(crate) fn readf64(args: &[NykVal]) -> Res {
    let (raw, be) = read_bytes::<8>(args)?;
    let value = if be {
        f64::from_be_bytes(raw)
    } else {
        f64::from_le_bytes(raw)
    };
    Ok(vec![NykVal::float(value)])
}

pub(crate) fn writef64(args: &[NykVal]) -> Res {
    buffer_arg(args, 0, "b")?;
    let value = number_arg(args, 2, "value")?;
    write_bytes(args, value.to_le_bytes(), value.to_be_bytes())
}

pub(crate) fn readstring(args: &[NykVal]) -> Res {
    let b = buffer_arg(args, 0, "b")?;
    let r = range(b, size_arg(args, 1, "offset")?, size_arg(args, 2, "count")?)?;
    Ok(vec![text(&b[r])])
}

pub(crate) fn writestring(args: &[NykVal]) -> Res {
    let b = buffer_arg(args, 0, "b")?;
    let offset = size_arg(args, 1, "offset")?;
    let s = str_arg(args, 2, "s")?;
    let count = opt_size_arg(args, 3, "count", s.len())?;
    if count > s.len() {
        return Err(format!("count {} is longer than the string", count));
    }
    let r = range(b, offset, count)?;
    b[r].copy_from_slice(&s[..count]);
    Ok(Vec::new())
}

pub(crate) fn readbits(args: &[NykVal]) -> Res {
    let b = buffer_arg(args, 0, "b")?;
    let bit_offset = size_arg(args, 1, "bitOffset")?;
    let bit_count = size_arg(args, 2, "bitCount")?;
    if bit_count > 32 {
        return Err("bitCount must be at most 32".to_string());
    }
    range(b, 0, (bit_offset + bit_count).div_ceil(8))?;
    let mut value = 0u64;
    for i in 0..bit_count {
        let bit = bit_offset + i;
        if b[bit / 8] >> (bit % 8) & 1 == 1 {
            value |= 1 << i;
        }
    }
    Ok(vec![NykVal::int(value as i64)])
}

pub(crate) fn writebits(args: &[NykVal]) -> Res {
    let b = buffer_arg(args, 0, "b")?;
    let bit_offset = size_arg(args, 1, "bitOffset")?;
    let bit_count = size_arg(args, 2, "bitCount")?;
    let value = bits_arg(args, 3, "value")?;
    if bit_count > 32 {
        return Err("bitCount must be at most 32".to_string());
    }
    range(b, 0, (bit_offset + bit_count).div_ceil(8))?;
    for i in 0..bit_count {
        let bit = bit_offset + i;
        let mask = 1u8 << (bit % 8);
        if value >> i & 1 == 1 {
            b[bit / 8] |= mask;
        } else {
            b[bit / 8] &= !mask;
        }
    }
    Ok(Vec::new())
}

/// `copy(target, targetOffset, source, sourceOffset?, count?)`; the two may
/// be the same buffer, with overlapping ranges.
pub(crate) fn copy(args: &[NykVal]) -> Res {
    buffer_arg(args, 0, "target")?;
    let target_offset = size_arg(args, 1, "targetOffset")?;
    let src = buffer_arg(args, 2, "source")?.clone();
    let source_offset = opt_size_arg(args, 3, "sourceOffset", 0)?;
    let rest = src.len().saturating_sub(source_offset);
    let count = opt_size_arg(args, 4, "count", rest)?;
    let from = range(&src, source_offset, count)?;
    let dst = buffer_arg(args, 0, "target")?;
    let to = range(dst, target_offset, count)?;
    dst[to].copy_from_slice(&src[from]);
    Ok(Vec::new())
}

pub(crate) fn fill(args: &[NykVal]) -> Res {
    let b = buffer_arg(args, 0, "b")?;
    let offset = size_arg(args, 1, "offset")?;
    let value = bits_arg(args, 2, "value")? as u8;
    let rest = b.len().saturating_sub(offset);
    let count = opt_size_arg(args, 3, "count", rest)?;
    let r = range(b, offset, count)?;
    b[r].fill(value);
    Ok(Vec::new())
}

pub(crate) fn slice(args: &[NykVal]) -> Res {
    let b = buffer_arg(args, 0, "b")?;
    let offset = opt_size_arg(args, 1, "offset", 0)?;
    let count = opt_size_arg(args, 2, "count", b.len().saturating_sub(offset))?;
    let r = range(b, offset, count)?;
    Ok(vec![new_buffer(b[r].to_vec())])
}

pub(crate) fn resize(args: &[NykVal]) -> Res {
    let b = buffer_arg(args, 0, "b")?;
    let size = size_arg(args, 1, "size")?;
    check_size(size)?;
    let before = b.capacity();
    b.resize(size, 0);
    crate::gc::grew(b.capacity() - before);
    Ok(vec![arg(args, 0)])
}

pub(crate) fn equal(args: &[NykVal]) -> Res {
    let a = buffer_arg(args, 0, "a")?.clone();
    let b = buffer_arg(args, 1, "b")?;
    Ok(vec![NykVal::bool(a == *b)])
}

pub(crate) fn tohex(args: &[NykVal]) -> Res {
    let b = buffer_arg(args, 0, "b")?;
    let mut out = String::with_capacity(b.len() * 2);
    for byte in b.iter() {
        out.push_str(&format!("{:02x}", byte));
    }
    Ok(vec![NykVal::string(out.as_bytes())])
}

pub(crate) fn fromhex(args: &[NykVal]) -> Res {
    let s = str_arg(args, 0, "s")?;
    if !s.is_ascii() {
        return Err("invalid hex text".to_string());
    }
    if s.len() % 2 != 0 {
        return Err("hex text must have an even length".to_string());
    }
    let s = std::str::from_utf8(s).map_err(|_| "invalid hex text".to_string())?;
    let data = (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16))
        .collect::<Result<Vec<u8>, _>>()
        .map_err(|_| "invalid hex text".to_string())?;
    Ok(vec![new_buffer(data)])
}

/// `buffer.tobase64(b)`: the bytes as standard, padded base64 text.
pub(crate) fn tobase64(args: &[NykVal]) -> Res {
    let b = buffer_arg(args, 0, "b")?;
    Ok(vec![NykVal::string(STANDARD.encode(&b[..]).as_bytes())])
}

/// `buffer.frombase64(s)`: the bytes of standard base64 text, or of
/// unpadded URL-safe base64, ignoring surrounding whitespace.
pub(crate) fn frombase64(args: &[NykVal]) -> Res {
    let invalid = || "invalid base64 text".to_string();
    let s = std::str::from_utf8(str_arg(args, 0, "s")?).map_err(|_| invalid())?;
    let data = STANDARD
        .decode(s.trim())
        .or_else(|_| URL_SAFE_NO_PAD.decode(s.trim()))
        .map_err(|_| invalid())?;
    Ok(vec![new_buffer(data)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readu64_above_i64_max_returns_bigint() {
        let max_u64 = new_buffer(vec![0xff; 8]);
        let val = readu64(&[max_u64, NykVal::int(0)]).expect("readu64")[0];
        assert_eq!(val.tag, TAG_BIGINT);
        assert_eq!(
            bigint::of(val).expect("bigint").to_string(),
            "18446744073709551615"
        );

        let hi_bit = new_buffer(vec![0x80, 0, 0, 0, 0, 0, 0, 0]);
        let be = [hi_bit, NykVal::int(0), NykVal::bool(true)];
        let val = readu64(&be).expect("readu64 be")[0];
        assert_eq!(val.tag, TAG_BIGINT);
        assert_eq!(
            bigint::of(val).expect("bigint").to_string(),
            "9223372036854775808"
        );

        let max_i64 = new_buffer(i64::MAX.to_le_bytes().to_vec());
        let val = readu64(&[max_i64, NykVal::int(0)]).expect("readu64 i64::MAX")[0];
        assert_eq!(val.tag, TAG_INT);
        assert_eq!(val.raw, i64::MAX);
    }
}
