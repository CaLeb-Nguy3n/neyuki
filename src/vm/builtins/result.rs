//! The built-in `Result` enum and what a postfix `?` does with one.
//!
//! `Result` is what `enum Result { Ok(value), Err(error) }` would declare: its
//! values are plain tables that `match` tells apart by `__enum` and
//! `__variant`, so one from a script's own enum of that name works too.

use std::cell::RefCell;
use std::rc::Rc;

use crate::vm::machine::VM;
use crate::vm::table::raw_get;
use crate::vm::value::{Value, VmTable};

/// A value of the variant `variant`, whose only field is called `field`. The
/// field is stored by name and by position, as for every enum.
fn variant(variant: &'static str, field: &'static str, args: &[Value]) -> Vec<Value> {
    let value = args.first().cloned().unwrap_or(Value::NIL);
    let mut table = VmTable::new();
    table.set_str("__enum", Value::str("Result"));
    table.set_str("__variant", Value::str(variant));
    if !value.is_nil() {
        table.set_str(field, value.clone());
        table.array.push(value);
    }
    vec![Value::table(Rc::new(RefCell::new(table)))]
}

fn result_ok(_vm: &mut VM, args: &[Value]) -> Result<Vec<Value>, String> {
    Ok(variant("Ok", "value", args))
}

fn result_err(_vm: &mut VM, args: &[Value]) -> Result<Vec<Value>, String> {
    Ok(variant("Err", "error", args))
}

/// The global `Result`.
pub fn result_table() -> Value {
    let mut table = VmTable::new();
    table.set_str("Ok", crate::native!("Result.Ok", result_ok));
    table.set_str("Err", crate::native!("Result.Err", result_err));
    table.frozen = true;
    Value::table(Rc::new(RefCell::new(table)))
}

/// `__try_result(r)`, which the compiler calls for `r?`: `true` and the value
/// of a `Result.Ok`, or `false` for a `Result.Err`.
pub fn builtin_try_result(_vm: &mut VM, args: &[Value]) -> Result<Vec<Value>, String> {
    let nil = Value::NIL;
    let given = args.first().unwrap_or(&nil);
    if let Some(table) = given.as_table() {
        let table = table.borrow();
        if table.get_str("__enum").as_str() == Some("Result") {
            match table.get_str("__variant").as_str() {
                Some("Ok") => return Ok(vec![Value::TRUE, raw_get(&table, &Value::int(1))]),
                Some("Err") => return Ok(vec![Value::FALSE, Value::NIL]),
                _ => {}
            }
        }
    }
    Err(format!("'?' expects a Result, got {}", given.type_name()))
}
