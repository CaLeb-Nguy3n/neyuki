//! Builds struct instances. `Name { ... }` and `Name(t)` call the struct, a
//! table whose `__call` checks the fields and copies them into an instance.
//! The parser also leaves a description of the fields in the metatable (see
//! `lower_struct` in `src/parser/stmt.rs`), and with it the call is done here
//! without running that function, as `src/vm/structs.rs` does on the VM.
//!
//! The function still has the last word: whatever is not a plain construction
//! (a missing or unknown field, a replaced `__call`, fields behind a
//! metatable, instances with a finalizer) is left to it.

use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

use crate::{NykVal, TAG_INT, TAG_NIL, TAG_TABLE, Table, args, call_value, first, gc};

// `FieldKind` in `src/parser/stmt.rs`. A required field, 0, is for `__call`
// to report.
const OPTIONAL: i64 = 1;
const CONSTANT: i64 = 2;
const COMPUTED: i64 = 3;

/// The table `val` is, or `None` when it is something else.
///
/// # Safety
///
/// No other reference to the table may be written through while the returned
/// one is in use.
unsafe fn table<'a>(val: NykVal) -> Option<&'a Table> {
    // SAFETY: table values point to tables of this runtime, which are not
    // freed while the program can reach them.
    (val.tag == TAG_TABLE).then(|| unsafe { &*(val.raw as usize as *const Table) })
}

fn field(table: &Table, name: &'static std::ffi::CStr) -> NykVal {
    table.get(NykVal::static_str(name))
}

/// [`field`] for a name that is nearly always at the same position, which
/// `site` remembers.
///
/// # Safety
///
/// `table` must be a table of this runtime that nothing else refers to.
unsafe fn field_at(
    table: *mut Table,
    name: &'static std::ffi::CStr,
    site: &'static AtomicU32,
) -> NykVal {
    let mut at = site.load(Relaxed);
    // SAFETY: guaranteed by the caller.
    let fields = unsafe { &mut (*table).hash };
    let val = fields.find_name(NykVal::static_str(name), &mut at);
    site.store(at, Relaxed);
    val.copied().unwrap_or(NykVal::NIL)
}

fn is_same(a: NykVal, b: NykVal) -> bool {
    a.tag == b.tag && a.raw == b.raw
}

/// The instance that calling `structure` with `given` makes, or `None` when
/// that is not a plain construction of a struct. `owned` says that nothing
/// else has `given`, so it can become the instance.
pub(crate) fn construct(structure: NykVal, given: NykVal, owned: bool) -> Option<NykVal> {
    static STRUCT: AtomicU32 = AtomicU32::new(0);
    static CALL: AtomicU32 = AtomicU32::new(0);
    // SAFETY: the metatable's fields are read before any reference is made,
    // and nothing is written before those are last used.
    let (target, fields, source) = unsafe {
        let meta = table(structure)?.meta?;
        let description = field_at(meta, c"__struct", &STRUCT);
        let of_call = field_at(meta, c"__call", &CALL);
        let target = table(structure)?;
        let description = table(description)?;
        let [of, call, fields @ ..] = description.array.as_slice() else {
            return None;
        };
        if !is_same(*of, structure) || !is_same(*call, of_call) {
            return None;
        }
        (target, fields, table(given)?)
    };
    if field(target, c"__gc").tag != TAG_NIL
        || source.meta.is_some()
        || source.call.is_some()
        || source.thread.is_some()
        || !source.array.is_empty()
    {
        return None;
    }
    let mut found = 0;
    let mut missing = Vec::new();
    for &[name, kind, default] in fields.as_chunks::<3>().0 {
        if source.get(name).tag != TAG_NIL {
            found += 1;
            continue;
        }
        match (kind.tag, kind.raw) {
            (TAG_INT, OPTIONAL) => {}
            (TAG_INT, CONSTANT) => missing.push((name, default, false)),
            (TAG_INT, COMPUTED) => missing.push((name, default, true)),
            _ => return None,
        }
    }
    // The hash part never holds a nil value.
    if source.hash.len() != found {
        return None;
    }

    let instance = if owned && !source.frozen {
        given
    } else {
        args::table_of(Table {
            hash: source.hash.clone(),
            ..Table::default()
        })
    };
    let set_field = |name: NykVal, value: NykVal| {
        // SAFETY: the reference is gone before any other one is made.
        let table = unsafe { &mut *(instance.raw as usize as *mut Table) };
        if let Err(msg) = table.set(name, value) {
            crate::fail(msg);
        }
    };
    if missing.iter().any(|&(_, _, computed)| computed) {
        // Keep `instance`, `structure`, and every queued field name and default
        // alive across computed default callbacks, even if a callback clears
        // `S.new`, detaches the metatable, or mutates `__struct` and collects.
        let mut roots = Vec::with_capacity(2 + missing.len() * 2);
        roots.push(instance);
        roots.push(structure);
        for &(name, default, _) in &missing {
            roots.push(name);
            roots.push(default);
        }
        gc::with_roots(&roots, || {
            for (name, default, computed) in missing {
                let value = if computed {
                    first(call_value(default, &[]))
                } else {
                    default
                };
                set_field(name, value);
            }
        });
    } else {
        for (name, default, _) in missing {
            set_field(name, default);
        }
    }
    // SAFETY: as above.
    unsafe {
        (*(instance.raw as usize as *mut Table)).meta = Some(structure.raw as usize as *mut Table);
    }
    Some(instance)
}
