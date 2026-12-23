//! Argument checks and result builders shared by the library functions,
//! with the same error messages as the VM's (`src/vm/libs/args.rs` and
//! `src/vm/libs/strlib.rs`).

use crate::bigint;
use crate::{
    NykVal, TAG_BIGINT, TAG_BOOL, TAG_FLOAT, TAG_INT, TAG_NIL, TAG_STRING, TAG_TABLE, Table,
};

/// Argument `index`, nil when missing.
pub(crate) fn arg(args: &[NykVal], index: usize) -> NykVal {
    args.get(index).copied().unwrap_or(NykVal::NIL)
}

/// A number as a float; `None` for one that is out of range, too.
pub(crate) fn number(val: NykVal) -> Option<f64> {
    match val.tag {
        TAG_INT => Some(val.raw as f64),
        TAG_FLOAT => Some(f64::from_bits(val.raw as u64)),
        TAG_BIGINT => bigint::of(val)
            .map(bigint::to_f64)
            .filter(|f| f.is_finite()),
        _ => None,
    }
}

/// Whether a value is a number of any kind.
pub(crate) fn is_number(val: NykVal) -> bool {
    matches!(val.tag, TAG_INT | TAG_FLOAT | TAG_BIGINT)
}

/// A float value.
pub(crate) fn float(f: f64) -> NykVal {
    NykVal::float(f)
}

/// A named float argument.
pub(crate) fn number_arg(args: &[NykVal], index: usize, name: &str) -> Result<f64, String> {
    let val = arg(args, index);
    number(val).ok_or_else(|| match val.tag {
        TAG_NIL => format!("{} must be provided", name),
        TAG_BIGINT => format!("{} is too large", name),
        _ => format!("{} must be a number, got {}", name, val.type_name()),
    })
}

/// The bytes of a string value.
pub(crate) fn bytes_of(val: NykVal) -> Option<&'static [u8]> {
    // SAFETY: string values come from the program or this runtime, and the
    // caller has `val`, which keeps the string alive, for as long as it uses
    // the bytes.
    (val.tag == TAG_STRING).then(|| unsafe { val.str_bytes() })
}

/// A named string argument (`src/vm/libs/args.rs`'s message: "got X").
pub(crate) fn str_arg(args: &[NykVal], index: usize, name: &str) -> Result<&'static [u8], String> {
    let val = arg(args, index);
    bytes_of(val).ok_or_else(|| match (args.get(index), val.tag) {
        (None, _) | (_, TAG_NIL) => format!("{} must be provided", name),
        _ => format!("{} must be a string, got {}", name, val.type_name()),
    })
}

/// A named string argument as `str` (lossily, for paths and names).
pub(crate) fn text_arg(args: &[NykVal], index: usize, name: &str) -> Result<String, String> {
    str_arg(args, index, name).map(|b| String::from_utf8_lossy(b).into_owned())
}

/// A named string argument of the string library ("must be a string").
pub(crate) fn string_arg(
    args: &[NykVal],
    index: usize,
    name: &str,
) -> Result<&'static [u8], String> {
    let val = arg(args, index);
    bytes_of(val).ok_or_else(|| match (args.get(index), val.tag) {
        (None, _) | (_, TAG_NIL) => format!("{} must be provided", name),
        _ => format!("{} must be a string", name),
    })
}

/// A named integer argument; floats with no fractional part are accepted.
pub(crate) fn int_arg(args: &[NykVal], index: usize, name: &str) -> Result<i64, String> {
    let val = arg(args, index);
    match val.tag {
        TAG_INT => Ok(val.raw),
        TAG_FLOAT => {
            let f = f64::from_bits(val.raw as u64);
            if f.is_finite() && f.fract() == 0.0 {
                Ok(f as i64)
            } else {
                Err(format!("{} must be an integer", name))
            }
        }
        TAG_BIGINT => Err(format!("{} is out of range", name)),
        TAG_NIL => Err(format!("{} must be provided", name)),
        _ => Err(format!("{} must be a number", name)),
    }
}

/// An optional integer argument with a default.
pub(crate) fn opt_int_arg(
    args: &[NykVal],
    index: usize,
    name: &str,
    default: i64,
) -> Result<i64, String> {
    if arg(args, index).tag == TAG_NIL {
        Ok(default)
    } else {
        int_arg(args, index, name)
    }
}

/// An optional boolean argument, false when absent.
pub(crate) fn bool_arg(args: &[NykVal], index: usize, name: &str) -> Result<bool, String> {
    let val = arg(args, index);
    match val.tag {
        TAG_BOOL => Ok(val.raw != 0),
        TAG_NIL => Ok(false),
        _ => Err(format!(
            "{} must be a boolean, got {}",
            name,
            val.type_name()
        )),
    }
}

/// A table argument.
///
/// The reference must not be held across a call back into the program.
pub(crate) fn table_arg(
    args: &[NykVal],
    index: usize,
    name: &str,
) -> Result<&'static mut Table, String> {
    let val = arg(args, index);
    match val.tag {
        // SAFETY: table values come from this runtime.
        TAG_TABLE => Ok(unsafe { &mut *(val.raw as usize as *mut Table) }),
        TAG_NIL => Err(format!("{} must be provided", name)),
        _ => Err(format!("{} must be a table, got {}", name, val.type_name())),
    }
}

/// A new table whose array part is `values`.
pub(crate) fn array(values: Vec<NykVal>) -> NykVal {
    table_of(Table {
        array: values,
        ..Table::default()
    })
}

/// A table value for `table`.
pub(crate) fn table_of(table: Table) -> NykVal {
    NykVal::new(TAG_TABLE, crate::gc::new_table(table) as usize as i64)
}

/// Sets the string key `key` of `table`.
pub(crate) fn set_field(table: &mut Table, key: &'static std::ffi::CStr, val: NykVal) {
    // A string key is never nil or NaN, so `set` cannot fail.
    let _ = table.set(NykVal::static_str(key), val);
}

/// A string value with the bytes of `bytes`, invalid UTF-8 replaced by
/// U+FFFD as the VM's strings are.
pub(crate) fn text(bytes: &[u8]) -> NykVal {
    NykVal::string(String::from_utf8_lossy(bytes).as_bytes())
}
