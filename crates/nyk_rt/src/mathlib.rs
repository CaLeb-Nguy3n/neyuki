//! The `math` library, ported from the VM's `src/vm/libs/math.rs`.

use std::cell::Cell;
use std::cmp::Ordering;

use num_bigint::BigInt;
use num_traits::{FromPrimitive, Signed, ToPrimitive};

use crate::args::{arg, float, is_number, number_arg};
use crate::bigint::{self, Num};
use crate::{NykVal, TAG_BIGINT, TAG_FLOAT, TAG_INT, TAG_NIL, TAG_TABLE, Table};

type Res = Result<Vec<NykVal>, String>;

fn num(args: &[NykVal], index: usize, name: &str) -> Result<f64, String> {
    number_arg(args, index, name)
}

fn one(val: NykVal) -> Res {
    Ok(vec![val])
}

fn float_to_integer(value: f64) -> Result<NykVal, String> {
    bigint::from_float(value).ok_or_else(|| "value cannot be converted to an integer".to_string())
}

/// Integers pass through rounding unchanged; floats are rounded by `f`.
fn round_with(args: &[NykVal], f: fn(f64) -> f64) -> Res {
    match args.first() {
        Some(v) if matches!(v.tag, TAG_INT | TAG_BIGINT) => one(*v),
        _ => one(float_to_integer(f(num(args, 0, "n")?))?),
    }
}

pub(crate) fn floor(args: &[NykVal]) -> Res {
    round_with(args, f64::floor)
}

pub(crate) fn ceil(args: &[NykVal]) -> Res {
    round_with(args, f64::ceil)
}

pub(crate) fn round(args: &[NykVal]) -> Res {
    round_with(args, f64::round)
}

pub(crate) fn trunc(args: &[NykVal]) -> Res {
    round_with(args, f64::trunc)
}

pub(crate) fn abs(args: &[NykVal]) -> Res {
    match args.first().and_then(|&v| Num::of(v)) {
        Some(Num::Int(i)) => one(match i.checked_abs() {
            Some(abs) => NykVal::int(abs),
            None => bigint::value(BigInt::from(i).abs()),
        }),
        Some(Num::Big(b)) => one(bigint::value(b.abs())),
        _ => one(float(num(args, 0, "n")?.abs())),
    }
}

pub(crate) fn sign(args: &[NykVal]) -> Res {
    if let Some(v) = args.first()
        && v.tag == TAG_INT
    {
        return one(NykVal::int(v.raw.signum()));
    }
    if let Some(b) = args.first().and_then(|&v| bigint::of(v)) {
        return one(NykVal::int(if b.is_negative() { -1 } else { 1 }));
    }
    let n = num(args, 0, "n")?;
    one(if n.is_nan() {
        float(n)
    } else if n > 0.0 {
        NykVal::int(1)
    } else if n < 0.0 {
        NykVal::int(-1)
    } else {
        NykVal::int(0)
    })
}

pub(crate) fn sqrt(args: &[NykVal]) -> Res {
    let n = num(args, 0, "n")?;
    if n < 0.0 {
        return Err("n must be non-negative".to_string());
    }
    one(float(n.sqrt()))
}

pub(crate) fn cbrt(args: &[NykVal]) -> Res {
    one(float(num(args, 0, "n")?.cbrt()))
}

pub(crate) fn pow(args: &[NykVal]) -> Res {
    one(float(num(args, 0, "base")?.powf(num(args, 1, "exponent")?)))
}

pub(crate) fn exp(args: &[NykVal]) -> Res {
    one(float(num(args, 0, "n")?.exp()))
}

pub(crate) fn log(args: &[NykVal]) -> Res {
    let value = num(args, 0, "n")?;
    if value < 0.0 {
        return Err("log expects a non-negative number".to_string());
    }
    if arg(args, 1).tag == TAG_NIL {
        return one(float(value.ln()));
    }
    let base = num(args, 1, "base")?;
    if base <= 0.0 || base == 1.0 {
        return Err("log base must be positive and not equal to 1".to_string());
    }
    one(float(if base == 2.0 {
        value.log2()
    } else if base == 10.0 {
        value.log10()
    } else {
        value.log(base)
    }))
}

pub(crate) fn log10(args: &[NykVal]) -> Res {
    let value = num(args, 0, "n")?;
    if value < 0.0 {
        return Err("log10 expects a non-negative number".to_string());
    }
    one(float(value.log10()))
}

pub(crate) fn log2(args: &[NykVal]) -> Res {
    let value = num(args, 0, "n")?;
    if value < 0.0 {
        return Err("log2 expects a non-negative number".to_string());
    }
    one(float(value.log2()))
}

macro_rules! unary {
    ($($name:ident = $f:expr;)*) => {
        $(
            pub(crate) fn $name(args: &[NykVal]) -> Res {
                one(float($f(num(args, 0, "n")?)))
            }
        )*
    };
}

unary! {
    sin = f64::sin;
    cos = f64::cos;
    tan = f64::tan;
    sinh = f64::sinh;
    cosh = f64::cosh;
    tanh = f64::tanh;
    deg = f64::to_degrees;
    rad = f64::to_radians;
}

pub(crate) fn asin(args: &[NykVal]) -> Res {
    let n = num(args, 0, "n")?;
    if !(-1.0..=1.0).contains(&n) {
        return Err("asin expects a number between -1 and 1".to_string());
    }
    one(float(n.asin()))
}

pub(crate) fn acos(args: &[NykVal]) -> Res {
    let n = num(args, 0, "n")?;
    if !(-1.0..=1.0).contains(&n) {
        return Err("acos expects a number between -1 and 1".to_string());
    }
    one(float(n.acos()))
}

pub(crate) fn atan(args: &[NykVal]) -> Res {
    let y = num(args, 0, "y")?;
    if arg(args, 1).tag == TAG_NIL {
        return one(float(y.atan()));
    }
    one(float(y.atan2(num(args, 1, "x")?)))
}

pub(crate) fn atan2(args: &[NykVal]) -> Res {
    one(float(num(args, 0, "y")?.atan2(num(args, 1, "x")?)))
}

pub(crate) fn fmod(args: &[NykVal]) -> Res {
    let (a, b) = (arg(args, 0), arg(args, 1));
    if a.tag == TAG_INT && b.tag == TAG_INT {
        if b.raw == 0 {
            return Err("fmod divisor must not be zero".to_string());
        }
        return one(NykVal::int(a.raw.checked_rem(b.raw).unwrap_or(0)));
    }
    let a = num(args, 0, "a")?;
    let b = num(args, 1, "b")?;
    if b == 0.0 {
        return Err("fmod divisor must not be zero".to_string());
    }
    one(float(a % b))
}

pub(crate) fn modf(args: &[NykVal]) -> Res {
    let value = num(args, 0, "n")?;
    if value.is_infinite() {
        return Ok(vec![float(value), float(0.0)]);
    }
    Ok(vec![float(value.trunc()), float(value.fract())])
}

pub(crate) fn frexp(args: &[NykVal]) -> Res {
    let value = num(args, 0, "n")?;
    if value == 0.0 || !value.is_finite() {
        return Ok(vec![float(value), NykVal::int(0)]);
    }
    let exponent_mask = 0x7ffu64 << 52;
    // Subnormals are scaled up first so the exponent field is populated.
    let (bits, bias) = if value.to_bits() & exponent_mask == 0 {
        ((value * 2f64.powi(64)).to_bits(), 1022 + 64)
    } else {
        (value.to_bits(), 1022)
    };
    let raw_exponent = ((bits & exponent_mask) >> 52) as i64;
    let mantissa = f64::from_bits((bits & !exponent_mask) | (1022u64 << 52));
    Ok(vec![float(mantissa), NykVal::int(raw_exponent - bias)])
}

pub(crate) fn ldexp(args: &[NykVal]) -> Res {
    let mantissa = num(args, 0, "mantissa")?;
    let exponent = num(args, 1, "exponent")?;
    if !exponent.is_finite() || exponent.fract() != 0.0 {
        return Err("ldexp exponent must be an integer".to_string());
    }
    let exponent = exponent.clamp(i32::MIN as f64, i32::MAX as f64) as i32;
    one(float(mantissa * 2f64.powi(exponent)))
}

fn classify(args: &[NykVal], int: bool, f: fn(f64) -> bool) -> Res {
    one(NykVal::bool(match args.first() {
        Some(v) if matches!(v.tag, TAG_INT | TAG_BIGINT) => int,
        _ => f(num(args, 0, "n")?),
    }))
}

pub(crate) fn isfinite(args: &[NykVal]) -> Res {
    classify(args, true, f64::is_finite)
}

pub(crate) fn isinf(args: &[NykVal]) -> Res {
    classify(args, false, f64::is_infinite)
}

pub(crate) fn isnan(args: &[NykVal]) -> Res {
    classify(args, false, f64::is_nan)
}

/// `a < b` for two numbers, exact for large integers against floats.
pub(crate) fn num_lt(a: NykVal, b: NykVal) -> bool {
    bigint::compare(a, b) == Ok(Some(Ordering::Less))
}

/// Numbers from the arguments, with arrays of numbers flattened, so both
/// `math.max(1, 5, 3)` and `math.max(scores)` work.
fn collect_numbers(args: &[NykVal], name: &str) -> Result<Vec<NykVal>, String> {
    fn push(value: NykVal, out: &mut Vec<NykVal>, depth: usize) -> Result<(), String> {
        if is_number(value) {
            out.push(value);
            return Ok(());
        }
        if value.tag == TAG_TABLE && depth < 16 {
            // SAFETY: table values come from this runtime.
            let table = unsafe { &*(value.raw as usize as *const Table) };
            for &item in &table.array {
                push(item, out, depth + 1)?;
            }
            return Ok(());
        }
        Err(format!(
            "expected numbers or arrays of numbers, got {}",
            value.type_name()
        ))
    }
    let mut out = Vec::with_capacity(args.len());
    for &value in args {
        push(value, &mut out, 0)?;
    }
    if out.is_empty() {
        return Err(format!("{} expects at least one number", name));
    }
    Ok(out)
}

fn extreme(args: &[NykVal], name: &str, want_greater: bool) -> Res {
    let values = collect_numbers(args, name)?;
    let mut best = values[0];
    for &value in &values[1..] {
        if (want_greater && num_lt(best, value)) || (!want_greater && num_lt(value, best)) {
            best = value;
        }
    }
    one(best)
}

pub(crate) fn max(args: &[NykVal]) -> Res {
    extreme(args, "math.max", true)
}

pub(crate) fn min(args: &[NykVal]) -> Res {
    extreme(args, "math.min", false)
}

pub(crate) fn clamp(args: &[NykVal]) -> Res {
    let (n, lo, hi) = (arg(args, 0), arg(args, 1), arg(args, 2));
    for (value, name) in [(n, "n"), (lo, "min"), (hi, "max")] {
        if !is_number(value) {
            return Err(format!("{} must be a number", name));
        }
    }
    if num_lt(hi, lo) {
        return Err("min must be less than or equal to max".to_string());
    }
    one(if num_lt(n, lo) {
        lo
    } else if num_lt(hi, n) {
        hi
    } else {
        n
    })
}

pub(crate) fn lerp(args: &[NykVal]) -> Res {
    let a = num(args, 0, "a")?;
    let b = num(args, 1, "b")?;
    let t = num(args, 2, "t")?;
    one(float(a + (b - a) * t))
}

pub(crate) fn map(args: &[NykVal]) -> Res {
    let n = num(args, 0, "n")?;
    let in_min = num(args, 1, "inMin")?;
    let in_max = num(args, 2, "inMax")?;
    let out_min = num(args, 3, "outMin")?;
    let out_max = num(args, 4, "outMax")?;
    if in_min == in_max {
        return Err("inMin and inMax must differ".to_string());
    }
    one(float(
        out_min + (n - in_min) * (out_max - out_min) / (in_max - in_min),
    ))
}

// ---- random -----------------------------------------------------------------

thread_local! {
    /// splitmix64 state, seeded from the clock and the address space until
    /// a script calls `math.randomseed`. (The VM uses a different generator,
    /// so seeded sequences differ between the two.)
    static RNG: Cell<u64> = Cell::new(entropy());
}

fn entropy() -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let local = 0u8;
    nanos ^ (&local as *const u8 as u64).rotate_left(32)
}

fn next_u64() -> u64 {
    RNG.with(|state| {
        let mut z = state.get().wrapping_add(0x9e37_79b9_7f4a_7c15);
        state.set(z);
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    })
}

/// A uniform integer in `lo..=hi`, by rejection sampling over the bits of
/// the range when that is beyond 64 bits.
fn random_between(lo: &BigInt, hi: &BigInt) -> NykVal {
    if let (Some(lo), Some(hi)) = (lo.to_i64(), hi.to_i64()) {
        return NykVal::int(random_word_between(lo, hi));
    }
    let range = hi - lo;
    let digits = range.bits().div_ceil(32);
    let excess = digits * 32 - range.bits();
    loop {
        let mut words: Vec<u32> = (0..digits).map(|_| (next_u64() >> 32) as u32).collect();
        if let Some(top) = words.last_mut() {
            *top >>= excess;
        }
        let offset = BigInt::new(num_bigint::Sign::Plus, words);
        if offset <= range {
            return bigint::value(lo + offset);
        }
    }
}

fn random_word_between(lo: i64, hi: i64) -> i64 {
    let span = hi.wrapping_sub(lo) as u64;
    if span == u64::MAX {
        return next_u64() as i64;
    }
    let range = span + 1;
    // Rejection sampling keeps every value equally likely.
    let zone = u64::MAX - (u64::MAX % range);
    loop {
        let r = next_u64();
        if r < zone {
            return lo.wrapping_add((r % range) as i64);
        }
    }
}

fn integer_bound(value: NykVal, name: &str) -> Result<BigInt, String> {
    if value.tag == TAG_NIL {
        return Err(format!("{} must be provided", name));
    }
    match Num::of(value) {
        Some(Num::Int(i)) => Some(BigInt::from(i)),
        Some(Num::Big(b)) => Some(b.clone()),
        Some(Num::Float(f)) => BigInt::from_f64(f).filter(|_| f.fract() == 0.0),
        None => None,
    }
    .ok_or_else(|| format!("{} must be an integer", name))
}

/// `random()` is a float in [0, 1), `random(m)` an integer in 1..=m and
/// `random(min, max)` an integer in min..=max.
pub(crate) fn random(args: &[NykVal]) -> Res {
    let (first, second) = (arg(args, 0), arg(args, 1));
    match (first.tag, second.tag) {
        (TAG_NIL, TAG_NIL) => one(float((next_u64() >> 11) as f64 / (1u64 << 53) as f64)),
        (_, TAG_NIL) => {
            let m = integer_bound(first, "m")?;
            if !m.is_positive() {
                return Err("m must be greater than or equal to 1".to_string());
            }
            one(random_between(&BigInt::from(1), &m))
        }
        _ => {
            let lo = integer_bound(first, "min")?;
            let hi = integer_bound(second, "max")?;
            if lo > hi {
                return Err("min must be less than or equal to max".to_string());
            }
            one(random_between(&lo, &hi))
        }
    }
}

/// Reseeds `math.random`, making its sequence repeatable; without a seed
/// it goes back to an unpredictable one.
pub(crate) fn randomseed(args: &[NykVal]) -> Res {
    let seed = match arg(args, 0).tag {
        TAG_NIL => entropy(),
        TAG_INT | TAG_FLOAT => arg(args, 0).raw as u64,
        TAG_BIGINT => bigint::of(arg(args, 0)).map_or(0, bigint::low_word),
        _ => {
            return Err(format!(
                "seed must be a number, got {}",
                arg(args, 0).type_name()
            ));
        }
    };
    RNG.with(|state| state.set(seed));
    Ok(Vec::new())
}

// ---- noise -----------------------------------------------------------------

const PERLIN_PERMUTATION: [u8; 256] = [
    151, 160, 137, 91, 90, 15, 131, 13, 201, 95, 96, 53, 194, 233, 7, 225, 140, 36, 103, 30, 69,
    142, 8, 99, 37, 240, 21, 10, 23, 190, 6, 148, 247, 120, 234, 75, 0, 26, 197, 62, 94, 252, 219,
    203, 117, 35, 11, 32, 57, 177, 33, 88, 237, 149, 56, 87, 174, 20, 125, 136, 171, 168, 68, 175,
    74, 165, 71, 134, 139, 48, 27, 166, 77, 146, 158, 231, 83, 111, 229, 122, 60, 211, 133, 230,
    220, 105, 92, 41, 55, 46, 245, 40, 244, 102, 143, 54, 65, 25, 63, 161, 1, 216, 80, 73, 209, 76,
    132, 187, 208, 89, 18, 169, 200, 196, 135, 130, 116, 188, 159, 86, 164, 100, 109, 198, 173,
    186, 3, 64, 52, 217, 226, 250, 124, 123, 5, 202, 38, 147, 118, 126, 255, 82, 85, 212, 207, 206,
    59, 227, 47, 16, 58, 17, 182, 189, 28, 42, 223, 183, 170, 213, 119, 248, 152, 2, 44, 154, 163,
    70, 221, 153, 101, 155, 167, 43, 172, 9, 129, 22, 39, 253, 19, 98, 108, 110, 79, 113, 224, 232,
    178, 185, 112, 104, 218, 246, 97, 228, 251, 34, 242, 193, 238, 210, 144, 12, 191, 179, 162,
    241, 81, 51, 145, 235, 249, 14, 239, 107, 49, 192, 214, 31, 181, 199, 106, 157, 184, 84, 204,
    176, 115, 121, 50, 45, 127, 4, 150, 254, 138, 236, 205, 93, 222, 114, 67, 29, 24, 72, 243, 141,
    128, 195, 78, 66, 215, 61, 156, 180,
];

fn perlin_hash(index: i64) -> i64 {
    PERLIN_PERMUTATION[index.rem_euclid(256) as usize] as i64
}

fn perlin_fade(t: f64) -> f64 {
    t * t * t * (t * (t * 6.0 - 15.0) + 10.0)
}

fn perlin_lerp(t: f64, a: f64, b: f64) -> f64 {
    a + t * (b - a)
}

fn perlin_grad(hash: i64, x: f64, y: f64, z: f64) -> f64 {
    let h = hash & 15;
    let u = if h < 8 { x } else { y };
    let v = if h < 4 {
        y
    } else if h == 12 || h == 14 {
        x
    } else {
        z
    };
    (if h & 1 == 0 { u } else { -u }) + (if h & 2 == 0 { v } else { -v })
}

fn perlin_noise(x: f64, y: f64, z: f64) -> f64 {
    // The permutation repeats every 256 cells, so reducing the cell indices
    // first changes no result and keeps the sums below from overflowing.
    let cell = |c: f64| c.floor().rem_euclid(256.0) as i64;
    let (xi, yi, zi) = (cell(x), cell(y), cell(z));
    let (x, y, z) = (x - x.floor(), y - y.floor(), z - z.floor());
    let (u, v, w) = (perlin_fade(x), perlin_fade(y), perlin_fade(z));
    let a = perlin_hash(xi) + yi;
    let aa = perlin_hash(a) + zi;
    let ab = perlin_hash(a + 1) + zi;
    let b = perlin_hash(xi + 1) + yi;
    let ba = perlin_hash(b) + zi;
    let bb = perlin_hash(b + 1) + zi;
    let lerp_x = |h0: i64, h1: i64, y: f64, z: f64| {
        perlin_lerp(
            u,
            perlin_grad(perlin_hash(h0), x, y, z),
            perlin_grad(perlin_hash(h1), x - 1.0, y, z),
        )
    };
    perlin_lerp(
        w,
        perlin_lerp(v, lerp_x(aa, ba, y, z), lerp_x(ab, bb, y - 1.0, z)),
        perlin_lerp(
            v,
            lerp_x(aa + 1, ba + 1, y, z - 1.0),
            lerp_x(ab + 1, bb + 1, y - 1.0, z - 1.0),
        ),
    )
}

pub(crate) fn noise(args: &[NykVal]) -> Res {
    let coordinate = |index: usize, name: &str| -> Result<f64, String> {
        if index > 0 && arg(args, index).tag == TAG_NIL {
            return Ok(0.0);
        }
        let value = num(args, index, name)?;
        if !value.is_finite() {
            return Err(format!("{} must be finite", name));
        }
        Ok(value)
    };
    one(float(perlin_noise(
        coordinate(0, "x")?,
        coordinate(1, "y")?,
        coordinate(2, "z")?,
    )))
}
