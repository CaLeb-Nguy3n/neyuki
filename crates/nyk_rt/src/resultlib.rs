//! The built-in `Result` enum and what a postfix `?` does with one, as in the
//! VM (`src/vm/builtins/result.rs`).

use crate::args::{arg, bytes_of, set_field, table_of};
use crate::{NykVal, TAG_NIL, TAG_TABLE, Table};

/// A value of the variant `variant`, whose only field is called `field`. The
/// field is stored by name and by position, as for every enum.
fn variant(
    variant: &'static std::ffi::CStr,
    field: &'static std::ffi::CStr,
    args: &[NykVal],
) -> Result<Vec<NykVal>, String> {
    let value = arg(args, 0);
    let mut table = Table::default();
    set_field(&mut table, c"__enum", NykVal::static_str(c"Result"));
    set_field(&mut table, c"__variant", NykVal::static_str(variant));
    if value.tag != TAG_NIL {
        set_field(&mut table, field, value);
        table.push(value);
    }
    Ok(vec![table_of(table)])
}

pub(crate) fn ok(args: &[NykVal]) -> Result<Vec<NykVal>, String> {
    variant(c"Ok", c"value", args)
}

pub(crate) fn err(args: &[NykVal]) -> Result<Vec<NykVal>, String> {
    variant(c"Err", c"error", args)
}

/// `__try_result(r)`, which the compiler calls for `r?`: `true` and the value
/// of a `Result.Ok`, or `false` for a `Result.Err`.
pub(crate) fn try_result(args: &[NykVal]) -> Result<Vec<NykVal>, String> {
    let given = arg(args, 0);
    if given.tag == TAG_TABLE {
        // SAFETY: table values point to tables of this runtime.
        let table = unsafe { &*(given.raw as usize as *const Table) };
        let field = |key| bytes_of(table.get(NykVal::static_str(key)));
        if field(c"__enum") == Some(b"Result") {
            match field(c"__variant") {
                Some(b"Ok") => return Ok(vec![NykVal::bool(true), table.get(NykVal::int(1))]),
                Some(b"Err") => return Ok(vec![NykVal::bool(false), NykVal::NIL]),
                _ => {}
            }
        }
    }
    let got = if crate::is_thread(given) {
        "thread"
    } else {
        given.type_name()
    };
    Err(format!("'?' expects a Result, got {got}"))
}
