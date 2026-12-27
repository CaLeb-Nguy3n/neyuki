//! The `table` library, ported from the VM's `src/vm/libs/table.rs`.

use std::cmp::Ordering;

use crate::args::{arg, array, bytes_of, int_arg, opt_int_arg, table_arg, table_of};
use crate::{
    NykVal, TAG_BIGINT, TAG_FLOAT, TAG_INT, TAG_NIL, TAG_STRING, Table, bigint, call_value, gc,
    mathlib, to_text,
};

type Res = Result<Vec<NykVal>, String>;

const MAX_CREATE: i64 = 100_000_000;
const MAX_UNPACK: usize = 8000;

fn writable(args: &[NykVal], name: &str) -> Result<&'static mut Table, String> {
    let t = table_arg(args, 0, name)?;
    if t.frozen {
        return Err("attempted to mutate a frozen table".to_string());
    }
    Ok(t)
}

/// Whether two values are equal as `==` compares them without metamethods:
/// numbers by value across integers and floats, strings by content, and
/// everything else by identity.
pub(crate) fn values_equal(a: NykVal, b: NykVal) -> bool {
    match (a.tag, b.tag) {
        (TAG_INT | TAG_FLOAT | TAG_BIGINT, TAG_INT | TAG_FLOAT | TAG_BIGINT) => {
            bigint::compare(a, b) == Ok(Some(Ordering::Equal))
        }
        (TAG_STRING, TAG_STRING) => bytes_of(a) == bytes_of(b),
        (TAG_NIL, TAG_NIL) => true,
        _ => a.tag == b.tag && a.raw == b.raw,
    }
}

/// Every key and value of a table in iteration order: the array part, then
/// the other keys sorted.
pub(crate) fn entries(table: &Table) -> Vec<(NykVal, NykVal)> {
    let mut out = Vec::with_capacity(table.array.len() + table.hash.len());
    for (i, &v) in table.array.iter().enumerate() {
        if v.tag != TAG_NIL {
            out.push((NykVal::int(i as i64 + 1), v));
        }
    }
    for key in table.sorted_hash_keys() {
        out.push((key, table.get(key)));
    }
    out
}

/// Number of non-nil entries, including named keys.
pub(crate) fn length(args: &[NykVal]) -> Res {
    let t = table_arg(args, 0, "t")?;
    let n = t.array.iter().filter(|v| v.tag != TAG_NIL).count() + t.hash.len();
    Ok(vec![NykVal::int(n as i64)])
}

/// `insert(t, v)` appends; `insert(t, pos, v)` shifts later elements up.
pub(crate) fn insert(args: &[NykVal]) -> Res {
    let t = writable(args, "t")?;
    match args.len() {
        0 | 1 => Err("insert expects a value".to_string()),
        2 => {
            t.push(args[1]);
            t.absorb();
            Ok(Vec::new())
        }
        _ => {
            let len = t.array.len() as i64;
            let pos = int_arg(args, 1, "pos")?;
            if pos < 1 || pos > len + 1 {
                return Err(format!(
                    "position {} is out of bounds (1 to {})",
                    pos,
                    len + 1
                ));
            }
            let before = t.array.capacity();
            t.array.insert((pos - 1) as usize, args[2]);
            gc::grew((t.array.capacity() - before) * size_of::<NykVal>());
            t.absorb();
            Ok(Vec::new())
        }
    }
}

/// Removes and returns the element at `pos` (the last one by default),
/// shifting later elements down.
pub(crate) fn remove(args: &[NykVal]) -> Res {
    let t = writable(args, "t")?;
    let len = t.array.len() as i64;
    let pos = opt_int_arg(args, 1, "pos", len)?;
    if len == 0 && (pos == 0 || pos == len) {
        return Ok(vec![NykVal::NIL]);
    }
    if pos < 1 || pos > len {
        return Err(format!("position {} is out of bounds (1 to {})", pos, len));
    }
    Ok(vec![t.array.remove((pos - 1) as usize)])
}

fn range(args: &[NykVal], first: usize, len: usize) -> Result<(usize, usize), String> {
    let i = opt_int_arg(args, first, "i", 1)?;
    let j = opt_int_arg(args, first + 1, "j", len as i64)?;
    let i = i.max(1) as usize;
    let j = j.min(len as i64);
    if j < i as i64 {
        return Ok((1, 0));
    }
    Ok((i, j as usize))
}

/// Joins `t[i..j]` with `sep`; strings and numbers only.
pub(crate) fn concat(args: &[NykVal]) -> Res {
    let t = table_arg(args, 0, "t")?;
    let sep = arg(args, 1);
    let sep: Vec<u8> = match sep.tag {
        TAG_NIL => Vec::new(),
        TAG_STRING | TAG_INT | TAG_FLOAT | TAG_BIGINT => to_text(sep),
        _ => return Err(format!("sep must be a string, got {}", sep.type_name())),
    };
    let (i, j) = range(args, 2, t.array.len())?;
    let mut out = Vec::new();
    for idx in i..=j {
        if idx > i {
            out.extend_from_slice(&sep);
        }
        let item = t.array[idx - 1];
        match item.tag {
            TAG_STRING | TAG_INT | TAG_FLOAT | TAG_BIGINT => out.extend_from_slice(&to_text(item)),
            _ => {
                return Err(format!(
                    "invalid value (a {}) at index {} in table for 'concat'",
                    item.type_name(),
                    idx
                ));
            }
        }
    }
    Ok(vec![NykVal::string(&out)])
}

/// `create(n, v?)`: an array of `n` copies of `v`.
pub(crate) fn create(args: &[NykVal]) -> Res {
    let n = int_arg(args, 0, "n")?;
    if n < 0 {
        return Err("n must be non-negative".to_string());
    }
    if n > MAX_CREATE {
        return Err(format!("n exceeds the maximum ({})", MAX_CREATE));
    }
    let value = arg(args, 1);
    let items = if value.tag == TAG_NIL {
        Vec::new()
    } else {
        vec![value; n as usize]
    };
    Ok(vec![array(items)])
}

/// `find(t, v, init?)`: the first key in the array part holding `v`,
/// searching from `init`, then any other key holding it.
pub(crate) fn find(args: &[NykVal]) -> Res {
    let t = table_arg(args, 0, "t")?;
    let needle = arg(args, 1);
    if needle.tag == TAG_NIL {
        return Err("value must be provided".to_string());
    }
    let init = opt_int_arg(args, 2, "init", 1)?.max(1) as usize;
    for (i, &v) in t.array.iter().enumerate().skip(init - 1) {
        if values_equal(v, needle) {
            return Ok(vec![NykVal::int(i as i64 + 1)]);
        }
    }
    if init == 1 {
        for key in t.sorted_hash_keys() {
            if values_equal(t.get(key), needle) {
                return Ok(vec![key]);
            }
        }
    }
    Ok(vec![NykVal::NIL])
}

pub(crate) fn keys(args: &[NykVal]) -> Res {
    let t = table_arg(args, 0, "t")?;
    Ok(vec![array(
        entries(t).into_iter().map(|(k, _)| k).collect(),
    )])
}

pub(crate) fn values(args: &[NykVal]) -> Res {
    let t = table_arg(args, 0, "t")?;
    Ok(vec![array(
        entries(t).into_iter().map(|(_, v)| v).collect(),
    )])
}

pub(crate) fn pack(args: &[NykVal]) -> Res {
    let mut table = Table {
        array: args.to_vec(),
        ..Table::default()
    };
    crate::args::set_field(&mut table, c"n", NykVal::int(args.len() as i64));
    Ok(vec![table_of(table)])
}

pub(crate) fn unpack(args: &[NykVal]) -> Res {
    let t = table_arg(args, 0, "t")?;
    let (i, j) = range(args, 1, t.array.len())?;
    if j < i {
        return Ok(Vec::new());
    }
    if j - i + 1 > MAX_UNPACK {
        return Err(format!(
            "too many results to unpack (maximum {})",
            MAX_UNPACK
        ));
    }
    Ok(t.array[i - 1..j].to_vec())
}

pub(crate) fn freeze(args: &[NykVal]) -> Res {
    table_arg(args, 0, "t")?.frozen = true;
    Ok(vec![arg(args, 0)])
}

pub(crate) fn isfrozen(args: &[NykVal]) -> Res {
    Ok(vec![NykVal::bool(table_arg(args, 0, "t")?.frozen)])
}

pub(crate) fn clear(args: &[NykVal]) -> Res {
    let t = writable(args, "t")?;
    t.array.clear();
    t.hash.clear();
    t.array_peak = 0;
    Ok(Vec::new())
}

/// A shallow copy with the same metatable, never frozen.
pub(crate) fn clone(args: &[NykVal]) -> Res {
    let t = table_arg(args, 0, "t")?;
    let copy = table_of(Table {
        array: t.array.clone(),
        hash: t.hash.clone(),
        array_peak: t.array_peak,
        frozen: false,
        call: t.call,
        meta: t.meta,
        // A copy of a coroutine handle is not one, as in the VM.
        thread: None,
        finalizer_known: false,
    });
    gc::watch_finalizer(copy.raw as usize as *mut Table);
    Ok(vec![copy])
}

/// Stable bottom-up merge sort with a fallible "a sorts before b" test.
fn merge_sort(
    items: &mut Vec<NykVal>,
    mut before: impl FnMut(NykVal, NykVal) -> Result<bool, String>,
) -> Result<(), String> {
    let n = items.len();
    if n < 2 {
        return Ok(());
    }
    let mut scratch: Vec<NykVal> = Vec::with_capacity(n);
    let mut width = 1;
    while width < n {
        scratch.clear();
        let mut start = 0;
        while start < n {
            let mid = (start + width).min(n);
            let end = (start + 2 * width).min(n);
            let (mut left, mut right) = (start, mid);
            while left < mid && right < end {
                if before(items[right], items[left])? {
                    scratch.push(items[right]);
                    right += 1;
                } else {
                    scratch.push(items[left]);
                    left += 1;
                }
            }
            scratch.extend_from_slice(&items[left..mid]);
            scratch.extend_from_slice(&items[right..end]);
            start = end;
        }
        std::mem::swap(items, &mut scratch);
        width *= 2;
    }
    Ok(())
}

fn default_before(a: NykVal, b: NykVal) -> Result<bool, String> {
    match (a.tag, b.tag) {
        (TAG_INT | TAG_FLOAT | TAG_BIGINT, TAG_INT | TAG_FLOAT | TAG_BIGINT) => {
            Ok(mathlib::num_lt(a, b))
        }
        (TAG_STRING, TAG_STRING) => Ok(bytes_of(a) < bytes_of(b)),
        _ => Err(format!(
            "cannot compare {} with {}",
            a.type_name(),
            b.type_name()
        )),
    }
}

/// Sorts the array part in place, by `<` or by `cmp(a, b)` returning true
/// when `a` must come first. The sort is stable.
pub(crate) fn sort(args: &[NykVal]) -> Res {
    let t = writable(args, "t")?;
    // Taken out while comparators run, so they may touch the table freely.
    let items = std::mem::take(&mut t.array);
    let table_ptr = arg(args, 0).raw as usize as *mut Table;
    /// Puts `items` back into `table` even if a comparator unwinds, unless the
    /// comparator froze `table` while the sort was running.
    struct Restore {
        table: *mut Table,
        items: Vec<NykVal>,
    }
    impl Drop for Restore {
        fn drop(&mut self) {
            // SAFETY: the arguments keep the table alive and nothing else holds
            // a reference to it when the guard drops.
            let t = unsafe { &mut *self.table };
            if !t.frozen {
                t.array = std::mem::take(&mut self.items);
            }
        }
    }
    let mut guard = Restore {
        table: table_ptr,
        items,
    };
    let items = &mut guard.items;
    let cmp = arg(args, 1);
    let result = if cmp.tag == TAG_NIL {
        if items.iter().all(|v| v.tag == TAG_INT) {
            items.sort_unstable_by_key(|v| v.raw);
            Ok(())
        } else if items.iter().all(|v| v.tag == TAG_STRING) {
            items.sort_unstable_by(|a, b| bytes_of(*a).cmp(&bytes_of(*b)));
            Ok(())
        } else {
            merge_sort(items, default_before)
        }
    } else {
        // The table does not hold the items meanwhile, and sorting moves
        // them between two vectors.
        let roots = items.clone();
        gc::with_roots(&roots, || {
            merge_sort(items, |a, b| {
                Ok(call_value(cmp, &[a, b])
                    .first()
                    .is_some_and(|v| v.is_truthy()))
            })
        })
    };
    // SAFETY: the arguments keep the table; nothing else holds a borrow.
    let frozen = unsafe { &*table_ptr }.frozen;
    drop(guard);
    if frozen {
        return Err("attempted to mutate a frozen table".to_string());
    }
    result.map(|_| Vec::new())
}

/// `move(a1, f, e, t, a2?)`: copies `a1[f..e]` to `a2[t..]` (or within
/// `a1`), handling overlap, and returns the destination.
pub(crate) fn move_(args: &[NykVal]) -> Res {
    table_arg(args, 0, "a1")?;
    let f = int_arg(args, 1, "f")?;
    let e = int_arg(args, 2, "e")?;
    let t = int_arg(args, 3, "t")?;
    let src = arg(args, 0);
    let dest = if arg(args, 4).tag == TAG_NIL {
        src
    } else {
        table_arg(args, 4, "a2")?;
        arg(args, 4)
    };
    if e >= f {
        if f < 1 && e >= i64::MAX + f {
            return Err("too many elements to move".to_string());
        }
        let count = e - f + 1;
        if t > i64::MAX - count + 1 {
            return Err("destination wrap around".to_string());
        }
        let overlapping = src.raw == dest.raw && t > f && t <= e;
        let order: Box<dyn Iterator<Item = i64>> = if overlapping {
            Box::new((0..count).rev())
        } else {
            Box::new(0..count)
        };
        for k in order {
            // SAFETY: both are tables of this runtime; each borrow is brief.
            let v = unsafe { &*(src.raw as usize as *const Table) }.get(NykVal::int(f + k));
            // SAFETY: as above.
            let dst = unsafe { &mut *(dest.raw as usize as *mut Table) };
            if dst.frozen {
                return Err("attempted to mutate a frozen table".to_string());
            }
            dst.set(NykVal::int(t + k), v).map_err(str::to_string)?;
        }
    }
    Ok(vec![dest])
}
