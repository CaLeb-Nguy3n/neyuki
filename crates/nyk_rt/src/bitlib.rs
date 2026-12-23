//! The `bit` library of native builds (also the global `bit32`): 32-bit
//! bitwise operations, ported from the VM's `src/vm/libs/bit.rs`. Results
//! are non-negative integers below 2^32, except `arshift` and `tobit`,
//! which give signed 32-bit values.

use crate::{NykVal, TAG_BIGINT, TAG_FLOAT, TAG_INT, bigint};

type Res = Result<Vec<NykVal>, String>;

/// The low 32 bits of a number, so negative and oversized values wrap
/// modulo 2^32 as in Lua's bit32.
fn to_u32(val: NykVal) -> Result<u32, String> {
    match val.tag {
        TAG_INT => Ok(val.raw as u32),
        TAG_BIGINT => Ok(bigint::of(val).map_or(0, bigint::low_word) as u32),
        TAG_FLOAT => {
            let f = f64::from_bits(val.raw as u64);
            if f.is_finite() {
                Ok(f as i64 as u32)
            } else {
                Err("bit library expects a finite number".to_string())
            }
        }
        _ => Err("bit library expects a finite number".to_string()),
    }
}

/// Argument `index`, or the "expects" error the VM gives when it is absent.
fn required(args: &[NykVal], index: usize, expects: &str) -> Result<u32, String> {
    match args.get(index) {
        Some(&v) => to_u32(v),
        None => Err(expects.to_string()),
    }
}

fn int(u: impl Into<i64>) -> Res {
    Ok(vec![NykVal::int(u.into())])
}

fn fold(args: &[NykVal], start: u32, op: fn(u32, u32) -> u32) -> Result<u32, String> {
    args.iter()
        .try_fold(start, |acc, &v| Ok(op(acc, to_u32(v)?)))
}

pub(crate) fn band(args: &[NykVal]) -> Res {
    int(fold(args, u32::MAX, |a, b| a & b)?)
}

pub(crate) fn bor(args: &[NykVal]) -> Res {
    int(fold(args, 0, |a, b| a | b)?)
}

pub(crate) fn bxor(args: &[NykVal]) -> Res {
    int(fold(args, 0, |a, b| a ^ b)?)
}

pub(crate) fn bnot(args: &[NykVal]) -> Res {
    int(!required(args, 0, "bit.bnot expects 1 argument")?)
}

/// A value and a shift count (taken modulo 32) for `name`.
fn shift_args(args: &[NykVal], name: &str) -> Result<(u32, u32), String> {
    let expects = format!("bit.{} expects 2 arguments", name);
    let u = required(args, 0, &expects)?;
    let s = required(args, 1, &expects)? % 32;
    Ok((u, s))
}

pub(crate) fn lshift(args: &[NykVal]) -> Res {
    let (u, s) = shift_args(args, "lshift")?;
    int(u << s)
}

pub(crate) fn rshift(args: &[NykVal]) -> Res {
    let (u, s) = shift_args(args, "rshift")?;
    int(u >> s)
}

pub(crate) fn arshift(args: &[NykVal]) -> Res {
    let (u, s) = shift_args(args, "arshift")?;
    int((u as i32) >> s)
}

pub(crate) fn rol(args: &[NykVal]) -> Res {
    let (u, s) = shift_args(args, "rol")?;
    int(u.rotate_left(s))
}

pub(crate) fn ror(args: &[NykVal]) -> Res {
    let (u, s) = shift_args(args, "ror")?;
    int(u.rotate_right(s))
}

pub(crate) fn btest(args: &[NykVal]) -> Res {
    Ok(vec![NykVal::bool(fold(args, u32::MAX, |a, b| a & b)? != 0)])
}

/// A bit field's start and width (1 by default), checked to fit in 32 bits.
fn field(args: &[NykVal], index: usize, expects: &str) -> Result<(u32, u32), String> {
    let f = required(args, index, expects)?;
    let w = match args.get(index + 1) {
        Some(&w) => to_u32(w)?,
        None => 1,
    };
    if f.saturating_add(w) > 32 || w == 0 {
        return Err("invalid bit field or width".to_string());
    }
    Ok((f, w))
}

pub(crate) fn extract(args: &[NykVal]) -> Res {
    let expects = "bit.extract expects at least 2 arguments";
    let u = required(args, 0, expects)?;
    let (f, w) = field(args, 1, expects)?;
    int(((u64::from(u >> f)) & ((1u64 << w) - 1)) as u32)
}

pub(crate) fn replace(args: &[NykVal]) -> Res {
    let expects = "bit.replace expects at least 3 arguments";
    let u = required(args, 0, expects)?;
    let v = required(args, 1, expects)?;
    let (f, w) = field(args, 2, expects)?;
    let mask = (((1u64 << w) - 1) << f) as u32;
    int((u & !mask) | ((v << f) & mask))
}

pub(crate) fn tohex(args: &[NykVal]) -> Res {
    let u = required(args, 0, "bit.tohex expects at least 1 argument")?;
    let n = match args.get(1) {
        Some(&n) => to_u32(n)? as i32,
        None => 8,
    };
    if n.unsigned_abs() > 64 {
        return Err("bit.tohex: width out of range (-64..64)".to_string());
    }
    let len = n.unsigned_abs() as usize;
    let hex = if len <= 8 {
        format!("{:08x}", u)[8 - len..].to_string()
    } else {
        format!("{:0width$x}", u, width = len)
    };
    let hex = if n < 0 { hex.to_uppercase() } else { hex };
    Ok(vec![NykVal::string(hex.as_bytes())])
}

pub(crate) fn tobit(args: &[NykVal]) -> Res {
    int(required(args, 0, "bit.tobit expects 1 argument")? as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ints(res: Res) -> Vec<i64> {
        res.unwrap().iter().map(|v| v.raw).collect()
    }

    #[test]
    fn wraps_to_32_bits_like_the_vm() {
        assert_eq!(ints(band(&[])), [0xffff_ffff]);
        assert_eq!(ints(bnot(&[NykVal::int(0)])), [0xffff_ffff]);
        assert_eq!(
            ints(bxor(&[NykVal::int(-1), NykVal::int(1)])),
            [0xffff_fffe]
        );
        assert_eq!(ints(lshift(&[NykVal::int(1), NykVal::int(33)])), [2]);
        assert_eq!(ints(arshift(&[NykVal::int(-8), NykVal::int(1)])), [-4]);
        assert_eq!(ints(tobit(&[NykVal::int(0xffff_ffff)])), [-1]);
        assert_eq!(
            bnot(&[]).unwrap_err(),
            "bit.bnot expects 1 argument".to_string()
        );
    }
}
