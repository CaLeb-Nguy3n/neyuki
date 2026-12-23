//! Integers beyond 64 bits, and the operators on numbers that the generated
//! code does not do inline.
//!
//! An integer that fits in 64 bits always has the tag [`TAG_INT`]; only one
//! that does not is a big integer, with the tag [`TAG_BIGINT`] and a
//! [`BigInt`] in the collected heap. [`value`] keeps it that way, so a big
//! integer never equals a small one and never becomes a table key.
//!
//! The generated code adds, multiplies and compares 64-bit integers and
//! floats itself, and calls [`arith`] and [`compare`] for the rest: a result
//! that overflows, or an operand that is big or not a number. They follow
//! `src/vm/ops.rs`, error messages and size limit included.

use std::borrow::Cow;
use std::cmp::Ordering;

use num_bigint::{BigInt, Sign};
use num_integer::Integer;
use num_traits::{FromPrimitive, Signed, ToPrimitive, Zero};

use crate::{NykVal, TAG_BIGINT, TAG_FLOAT, TAG_INT, cmp_int_float, gc};

/// The largest integer, in bits, that arithmetic will produce, as on the VM.
const MAX_INT_BITS: u64 = 1 << 20;

const EXPECTED_NUMBER: &str = "expected number";
const EXPECTED_INTEGER: &str = "expected integer";
const FLOAT_TO_INTEGER: &str = "cannot convert float to integer";

/// A number, whatever its tag.
#[derive(Clone, Copy)]
pub(crate) enum Num {
    Int(i64),
    Float(f64),
    /// Kept alive by the value it is from, which the caller holds (see
    /// `NykVal::str_bytes`).
    Big(&'static BigInt),
}

impl Num {
    pub(crate) fn of(val: NykVal) -> Option<Num> {
        match val.tag {
            TAG_INT => Some(Num::Int(val.raw)),
            TAG_FLOAT => Some(Num::Float(f64::from_bits(val.raw as u64))),
            _ => of(val).map(Num::Big),
        }
    }

    /// As a float, infinite when it is out of range.
    fn float(self) -> f64 {
        match self {
            Num::Int(i) => i as f64,
            Num::Float(f) => f,
            Num::Big(b) => to_f64(b),
        }
    }

    /// As an integer; a float is truncated toward zero.
    fn integer(self) -> Result<Cow<'static, BigInt>, String> {
        match self {
            Num::Int(i) => Ok(Cow::Owned(BigInt::from(i))),
            Num::Big(b) => Ok(Cow::Borrowed(b)),
            Num::Float(f) => BigInt::from_f64(f.trunc())
                .map(Cow::Owned)
                .ok_or_else(|| FLOAT_TO_INTEGER.to_string()),
        }
    }
}

/// The big integer a value is, if it is one.
pub(crate) fn of(val: NykVal) -> Option<&'static BigInt> {
    // SAFETY: the values with this tag point to a `BigInt` that `value` or
    // `__nyk_bigint` made, and the caller holds `val`, which keeps it alive.
    (val.tag == TAG_BIGINT).then(|| unsafe { &*(val.raw as usize as *const BigInt) })
}

/// The value of an integer of any size.
pub(crate) fn value(big: BigInt) -> NykVal {
    match big.to_i64() {
        Some(i) => NykVal::int(i),
        None => gc::new_bigint(big),
    }
}

/// The value of an unsigned 64-bit integer.
pub(crate) fn unsigned(u: u64) -> NykVal {
    i64::try_from(u).map_or_else(|_| gc::new_bigint(BigInt::from(u)), NykVal::int)
}

/// The value of the integer that float `f` is, or `None` when it is not
/// finite; a fraction is dropped.
pub(crate) fn from_float(f: f64) -> Option<NykVal> {
    BigInt::from_f64(f).map(value)
}

/// Parses an integer as `BigInt::parse_bytes` does: a sign, then digits with
/// `_` between them.
pub(crate) fn parse(text: &str, radix: u32) -> Option<NykVal> {
    match i64::from_str_radix(text, radix) {
        Ok(i) => Some(NykVal::int(i)),
        Err(_) => BigInt::parse_bytes(text.as_bytes(), radix).map(value),
    }
}

/// `big` as a float, infinite when it is out of range.
pub(crate) fn to_f64(big: &BigInt) -> f64 {
    big.to_f64().unwrap_or(if big.is_negative() {
        f64::NEG_INFINITY
    } else {
        f64::INFINITY
    })
}

/// The low 64 bits of an integer, in two's complement.
pub(crate) fn low_word(big: &BigInt) -> u64 {
    let low = big.iter_u64_digits().next().unwrap_or(0);
    if big.is_negative() {
        low.wrapping_neg()
    } else {
        low
    }
}

fn check_bits(bits: u64) -> Result<(), String> {
    if bits > MAX_INT_BITS {
        return Err(format!(
            "integer result is too large (more than {} bits)",
            MAX_INT_BITS
        ));
    }
    Ok(())
}

// ---- operators ---------------------------------------------------------------

/// The operators of [`arith`], numbered as `src/compiler/llvm/runtime.rs`
/// numbers them.
pub(crate) mod op {
    pub(crate) const ADD: u32 = 0;
    pub(crate) const SUB: u32 = 1;
    pub(crate) const MUL: u32 = 2;
    pub(crate) const DIV: u32 = 3;
    pub(crate) const POW: u32 = 4;
    pub(crate) const NEG: u32 = 5;
    pub(crate) const IDIV: u32 = 6;
    pub(crate) const MOD: u32 = 7;
    pub(crate) const AND: u32 = 8;
    pub(crate) const OR: u32 = 9;
    pub(crate) const XOR: u32 = 10;
    pub(crate) const SHL: u32 = 11;
    pub(crate) const SHR: u32 = 12;
    pub(crate) const LSHL: u32 = 13;
    pub(crate) const LSHR: u32 = 14;
    pub(crate) const NOT: u32 = 15;
}

/// The result of an operator on two numbers. A unary one ignores `b`.
pub(crate) fn arith(operator: u32, a: NykVal, b: NykVal) -> Result<NykVal, String> {
    let (a, b) = (Num::of(a), Num::of(b));
    match operator {
        op::NEG => match a.ok_or("unary minus expects a number")? {
            Num::Float(f) => Ok(NykVal::float(-f)),
            a => Ok(value(-&*a.integer()?)),
        },
        op::AND..=op::NOT => {
            let a = a.ok_or(EXPECTED_INTEGER)?;
            if operator == op::NOT {
                return Ok(value(!&*a.integer()?));
            }
            bitwise(operator, a, b)
        }
        _ => {
            let a = a.ok_or(EXPECTED_NUMBER)?;
            arithmetic(operator, a, b.ok_or(EXPECTED_NUMBER)?)
        }
    }
}

fn arithmetic(operator: u32, a: Num, b: Num) -> Result<NykVal, String> {
    if operator == op::DIV || matches!(a, Num::Float(_)) || matches!(b, Num::Float(_)) {
        return float_arithmetic(operator, a.float(), b.float());
    }
    let (x, y) = (a.integer()?, b.integer()?);
    let (x, y) = (&*x, &*y);
    let widest = x.bits().max(y.bits()).max(64);
    let result = match operator {
        op::ADD => {
            check_bits(widest + 1)?;
            x + y
        }
        op::SUB => {
            check_bits(widest + 1)?;
            x - y
        }
        op::MUL => {
            check_bits(x.bits() + y.bits())?;
            x * y
        }
        op::IDIV if y.is_zero() => return Err("division by zero".to_string()),
        op::IDIV => x.div_floor(y),
        op::MOD if y.is_zero() => return Err("modulo by zero".to_string()),
        op::MOD => x.mod_floor(y),
        op::POW if y.is_negative() => return float_arithmetic(operator, a.float(), b.float()),
        op::POW => power(x, y)?,
        _ => return Err("invalid arithmetic operator".to_string()),
    };
    Ok(value(result))
}

fn float_arithmetic(operator: u32, a: f64, b: f64) -> Result<NykVal, String> {
    Ok(NykVal::float(match operator {
        op::ADD => a + b,
        op::SUB => a - b,
        op::MUL => a * b,
        op::DIV => a / b,
        op::POW => a.powf(b),
        op::IDIV if b == 0.0 => return Err("division by zero".to_string()),
        op::IDIV => (a / b).floor(),
        op::MOD if b == 0.0 => return Err("modulo by zero".to_string()),
        op::MOD => a - (a / b).floor() * b,
        _ => return Err("invalid arithmetic operator".to_string()),
    }))
}

/// `base ^ exp` for an exponent that is not negative.
fn power(base: &BigInt, exp: &BigInt) -> Result<BigInt, String> {
    if exp.is_zero() {
        return Ok(BigInt::from(1));
    }
    if base.bits() <= 1 {
        // 0, 1 and -1 stay that size.
        return Ok(if exp.is_even() {
            base.abs()
        } else {
            base.clone()
        });
    }
    let exp = exp.to_u64().unwrap_or(u64::MAX);
    let magnitude = base.magnitude();
    // A power of two has exactly that many bits; for others, an estimate.
    let bits = if magnitude.count_ones() == 1 && magnitude.bits() == 2 {
        exp.saturating_add(1)
    } else {
        let log2 = Some(to_f64(base).abs().log2())
            .filter(|l| l.is_finite())
            .unwrap_or(base.bits() as f64);
        (log2 * exp as f64).ceil() as u64
    };
    check_bits(bits)?;
    let exp = u32::try_from(exp).map_err(|_| "integer exponent is too large")?;
    Ok(base.pow(exp))
}

fn bitwise(operator: u32, a: Num, b: Option<Num>) -> Result<NykVal, String> {
    match operator {
        op::AND | op::OR | op::XOR => {
            let x = a.integer()?;
            let y = b.ok_or(EXPECTED_INTEGER)?.integer()?;
            Ok(value(match operator {
                op::AND => &*x & &*y,
                op::OR => &*x | &*y,
                _ => &*x ^ &*y,
            }))
        }
        op::SHL | op::SHR => {
            let (negative, count) = match b.ok_or(EXPECTED_INTEGER)? {
                Num::Int(i) => (i < 0, i.unsigned_abs()),
                Num::Big(_) => return Err("shift is too large".to_string()),
                Num::Float(f) if !f.is_finite() => return Err(FLOAT_TO_INTEGER.to_string()),
                Num::Float(f) => (f.trunc() < 0.0, f.trunc().abs() as u64),
            };
            let x = a.integer()?;
            // `<<` and `>>` shift the other way for a negative count.
            if (operator == op::SHL) != negative {
                shift_left(&x, count)
            } else if count >= x.bits() {
                Ok(NykVal::int(if x.is_negative() { -1 } else { 0 }))
            } else {
                Ok(value(&*x >> count))
            }
        }
        _ => {
            // Logical shifts work on the low 64 bits; any count outside
            // 0..63 gives 0.
            let word = low_word(&*a.integer()?);
            let count = match b.ok_or(EXPECTED_INTEGER)? {
                Num::Int(i) => u32::try_from(i).unwrap_or(u32::MAX),
                Num::Big(_) => u32::MAX,
                Num::Float(f) if !f.is_finite() => return Err(FLOAT_TO_INTEGER.to_string()),
                Num::Float(f) if f.trunc() < 0.0 => u32::MAX,
                Num::Float(f) => f as u32,
            };
            let shifted = match operator {
                op::LSHL => word.checked_shl(count),
                op::LSHR => word.checked_shr(count),
                _ => return Err("invalid arithmetic operator".to_string()),
            };
            Ok(unsigned(shifted.unwrap_or(0)))
        }
    }
}

fn shift_left(x: &BigInt, count: u64) -> Result<NykVal, String> {
    if x.is_zero() {
        return Ok(NykVal::int(0));
    }
    check_bits(x.bits().saturating_add(count))?;
    Ok(value(x << count))
}

// ---- comparing ------------------------------------------------------------------

/// Orders two numbers exactly, or `None` when one is a NaN. An error for
/// anything that is not a number.
pub(crate) fn compare(a: NykVal, b: NykVal) -> Result<Option<Ordering>, String> {
    let (Some(a), Some(b)) = (Num::of(a), Num::of(b)) else {
        return Err(EXPECTED_NUMBER.to_string());
    };
    Ok(match (a, b) {
        (Num::Int(x), Num::Int(y)) => Some(x.cmp(&y)),
        (Num::Float(x), Num::Float(y)) => x.partial_cmp(&y),
        (Num::Int(x), Num::Float(y)) => (!y.is_nan()).then(|| cmp_int_float(x, y)),
        (Num::Float(x), Num::Int(y)) => (!x.is_nan()).then(|| cmp_int_float(y, x).reverse()),
        (Num::Big(x), Num::Big(y)) => Some(x.cmp(y)),
        // It is beyond every 64-bit integer, so its sign decides.
        (Num::Big(x), Num::Int(_)) => Some(sign_order(x)),
        (Num::Int(_), Num::Big(y)) => Some(sign_order(y).reverse()),
        (Num::Big(x), Num::Float(y)) => compare_float(x, y),
        (Num::Float(x), Num::Big(y)) => compare_float(y, x).map(Ordering::reverse),
    })
}

fn sign_order(x: &BigInt) -> Ordering {
    if x.sign() == Sign::Minus {
        Ordering::Less
    } else {
        Ordering::Greater
    }
}

fn compare_float(x: &BigInt, f: f64) -> Option<Ordering> {
    if f.is_nan() {
        return None;
    }
    let Some(truncated) = BigInt::from_f64(f.trunc()) else {
        // Infinite.
        return Some(if f > 0.0 {
            Ordering::Less
        } else {
            Ordering::Greater
        });
    };
    // A float as large as `x` has no fraction.
    Some(x.cmp(&truncated))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::to_text;

    fn int(text: &str) -> NykVal {
        parse(text, 10).unwrap()
    }

    fn text(val: NykVal) -> String {
        String::from_utf8(to_text(val)).unwrap()
    }

    fn run(operator: u32, a: NykVal, b: NykVal) -> Result<String, String> {
        arith(operator, a, b).map(text)
    }

    #[test]
    fn results_widen_and_shrink_back() {
        let max = NykVal::int(i64::MAX);
        let min = NykVal::int(i64::MIN);
        let one = NykVal::int(1);
        let wide = arith(op::ADD, max, one).unwrap();
        assert_eq!(wide.tag, TAG_BIGINT);
        assert_eq!(text(wide), "9223372036854775808");
        assert_eq!(arith(op::SUB, wide, one).unwrap(), max);
        assert_eq!(
            text(arith(op::NEG, min, min).unwrap()),
            "9223372036854775808"
        );
        assert_eq!(arith(op::NEG, wide, wide).unwrap(), min);
        for operator in [op::IDIV, op::MUL] {
            let res = run(operator, min, NykVal::int(-1));
            assert_eq!(res.unwrap(), "9223372036854775808");
        }
    }

    #[test]
    fn division_rounds_toward_negative_infinity() {
        let big = int("-100000000000000000000");
        let three = NykVal::int(3);
        assert_eq!(run(op::IDIV, big, three).unwrap(), "-33333333333333333334");
        assert_eq!(run(op::MOD, big, three).unwrap(), "2");
        assert_eq!(run(op::MOD, three, big).unwrap(), "-99999999999999999997");
        assert_eq!(run(op::IDIV, three, big).unwrap(), "-1");
        let zero = NykVal::int(0);
        assert_eq!(run(op::IDIV, big, zero).unwrap_err(), "division by zero");
        assert_eq!(run(op::MOD, big, zero).unwrap_err(), "modulo by zero");
    }

    #[test]
    fn powers_are_exact_and_limited() {
        let pow = |a: i64, b: i64| run(op::POW, NykVal::int(a), NykVal::int(b));
        assert_eq!(pow(2, 64).unwrap(), "18446744073709551616");
        assert_eq!(
            pow(-3, 101).unwrap(),
            "-1546132562196033993109383389296863818106322566003"
        );
        assert_eq!(pow(-1, i64::MAX).unwrap(), "-1");
        assert_eq!(pow(0, 0).unwrap(), "1");
        assert_eq!(pow(2, -1).unwrap(), "0.5");
        assert!(pow(2, (1 << 20) - 1).is_ok());
        for (base, exp) in [(2, 1 << 20), (3, 1 << 20), (10, i64::MAX)] {
            assert!(pow(base, exp).unwrap_err().contains("too large"));
        }
    }

    #[test]
    fn shifts_widen_and_logical_ones_do_not() {
        let shift = |o: u32, a: i64, b: i64| run(o, NykVal::int(a), NykVal::int(b)).unwrap();
        assert_eq!(shift(op::SHL, 1, 64), "18446744073709551616");
        assert_eq!(shift(op::SHL, -1, 63), "-9223372036854775808");
        assert_eq!(shift(op::SHR, 1, -64), "18446744073709551616");
        assert_eq!(shift(op::SHR, -5, 200), "-1");
        assert_eq!(shift(op::LSHL, -1, 2), "18446744073709551612");
        assert_eq!(shift(op::LSHL, 1, 64), "0");
        assert_eq!(shift(op::LSHR, -1, 0), "18446744073709551615");
        assert_eq!(shift(op::LSHR, -1, -1), "0");
        assert!(run(op::SHL, NykVal::int(1), NykVal::int(1 << 40)).is_err());
        assert_eq!(shift(op::SHL, 0, 1 << 40), "0");
    }

    #[test]
    fn comparisons_with_floats_are_exact() {
        let order = |a, b| compare(a, b).unwrap();
        let big = int("18446744073709551617");
        let float = NykVal::float(18446744073709551616.0);
        assert_eq!(order(big, float), Some(Ordering::Greater));
        assert_eq!(order(float, big), Some(Ordering::Less));
        assert_eq!(order(big, NykVal::int(i64::MAX)), Some(Ordering::Greater));
        assert_eq!(
            order(big, NykVal::float(f64::INFINITY)),
            Some(Ordering::Less)
        );
        assert_eq!(order(big, NykVal::float(f64::NAN)), None);
        let near = NykVal::int((1 << 53) + 1);
        let rounded = NykVal::float((1u64 << 53) as f64);
        assert_eq!(order(near, rounded), Some(Ordering::Greater));
        assert!(compare(big, NykVal::NIL).is_err());
    }
}
