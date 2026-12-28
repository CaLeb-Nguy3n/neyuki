//! Builtins the interpreter runs without the usual call: no copy of the
//! arguments and no vector for the result. They are small, common in code that
//! builds objects, and neither fail nor run script code in the cases handled
//! here.

use std::ptr::fn_addr_eq;

use crate::vm::builtins::global::static_type_str;
use crate::vm::builtins::{
    builtin_getmetatable, builtin_rawget, builtin_setmetatable, builtin_type,
};
use crate::vm::gc::GcTracker;
use crate::vm::libs::table::{entry_count, table_length};
use crate::vm::value::{NativeFn, Value};

/// The one result of calling `func` with `args`, or `None` to make the
/// ordinary call.
#[inline]
pub fn call(gc: &mut GcTracker, func: NativeFn, args: &[Value]) -> Option<Value> {
    // Should two of these share an address, they are the same code.
    let is = |builtin: NativeFn| fn_addr_eq(func, builtin);
    match args {
        [value] if is(builtin_type) => Some(static_type_str(value.type_name())),
        [value] if is(builtin_getmetatable) => getmetatable(value),
        [value] if is(table_length) => {
            Some(Value::from_usize(entry_count(&value.as_table()?.borrow())))
        }
        [table, meta] if is(builtin_setmetatable) => setmetatable(gc, table, meta),
        [table, key] if is(builtin_rawget) => Some(table.as_table()?.borrow().raw_get(key)),
        _ => None,
    }
}

fn getmetatable(value: &Value) -> Option<Value> {
    let Some(table) = value.as_table() else {
        return Some(Value::NIL);
    };
    let table = table.borrow();
    let Some(meta) = &table.metatable else {
        return Some(Value::NIL);
    };
    if meta.borrow().fields.get("__metatable").is_some() {
        return None;
    }
    Some(Value::table(meta.clone()))
}

/// A table without a metatable gets one that has no finalizer.
fn setmetatable(gc: &mut GcTracker, table: &Value, meta: &Value) -> Option<Value> {
    let t = table.as_table()?;
    let mt = meta.as_table()?;
    let t_tracked = {
        let tb = t.borrow();
        if tb.metatable.is_some() {
            return None;
        }
        tb.gc_tracked
    };
    let mt_tracked = {
        let mb = mt.borrow();
        if mb.fields.get("__gc").is_some() {
            return None;
        }
        mb.gc_tracked
    };
    if !t_tracked {
        gc.register_table(&t.to_rc());
    }
    if !mt_tracked && !std::ptr::eq(t.as_ptr(), mt.as_ptr()) {
        gc.register_table(&mt.to_rc());
    }
    t.borrow_mut().metatable = Some(mt.to_rc());
    gc.unpin_table(t.as_ptr());
    gc.write_barrier(table, meta);
    Some(table.clone())
}
