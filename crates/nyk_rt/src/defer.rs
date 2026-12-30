//! Deferred calls: `defer f()` and `defer do ... end`.
//!
//! As on the VM (`src/vm/defer.rs`), the calls that wait for a block to exit
//! are kept on one list with a marker below those of each block. The
//! generated code runs a block's own calls when it exits normally
//! ([`__nyk_run_defers`]). An error skips that code, so whatever catches it
//! runs what is left above the height the list had when it started
//! ([`unwind`]).
//!
//! The list holds the calls of every running coroutine. A coroutine's own
//! start at the [`FLOOR`], and it takes them along while it is suspended
//! ([`suspend`]).

use std::cell::{Cell, RefCell};

use crate::{NykVal, args, as_callback, call_direct, fail, gc, is_callable, protect, set_results};

/// An entry of the list.
pub(crate) enum Deferred {
    /// The start of a block, with the values a `return` put aside until the
    /// block's calls have run.
    Block(Vec<NykVal>),
    /// A function and its arguments.
    Call(NykVal, Vec<NykVal>),
}

thread_local! {
    static DEFERS: RefCell<Vec<Deferred>> = const { RefCell::new(Vec::new()) };
    /// Where the running coroutine's entries start; 0 in the main program.
    static FLOOR: Cell<usize> = const { Cell::new(0) };
}

/// Enters a block with a `defer` of its own.
#[unsafe(no_mangle)]
pub extern "C-unwind" fn __nyk_defer_block() {
    DEFERS.with_borrow_mut(|list| list.push(Deferred::Block(Vec::new())));
}

/// Defers a call to the end of the innermost such block. The function and
/// its arguments are the `n` values at `vals`, then the `more_n` at `more`.
///
/// # Safety
///
/// Each pointer must point to that many values, unless there are none.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn __nyk_defer(
    n: u32,
    vals: *const NykVal,
    more_n: u32,
    more: *const NykVal,
) {
    // SAFETY: guaranteed by the caller.
    let values = unsafe { [args(n, vals), args(more_n, more)] }.concat();
    let func = values.first().copied().unwrap_or(NykVal::NIL);
    if !is_callable(func) {
        // Failing here points at the `defer`, not at the block's end.
        fail(&format!(
            "attempt to defer a call to a {} value",
            func.type_name()
        ));
    }
    let call = Deferred::Call(func, values[1..].to_vec());
    DEFERS.with_borrow_mut(|list| list.push(call));
}

/// Puts the values of a `return` (given as in [`__nyk_defer`]) aside in the
/// `depth`th block from the innermost one.
///
/// # Safety
///
/// Each pointer must point to that many values, unless there are none.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn __nyk_defer_hold(
    depth: u32,
    n: u32,
    vals: *const NykVal,
    more_n: u32,
    more: *const NykVal,
) {
    // SAFETY: guaranteed by the caller.
    let values = unsafe { [args(n, vals), args(more_n, more)] }.concat();
    DEFERS.with_borrow_mut(|list| {
        let block = list
            .iter_mut()
            .rev()
            .filter_map(|entry| match entry {
                Deferred::Block(held) => Some(held),
                Deferred::Call(..) => None,
            })
            .nth(depth as usize);
        if let Some(held) = block {
            *held = values;
        }
    });
}

/// Leaves the innermost block, running its deferred calls, newest first.
/// Returns how many values were put aside in it; they are in the return area.
#[unsafe(no_mangle)]
pub extern "C-unwind" fn __nyk_run_defers() -> u32 {
    loop {
        // Taken off before it runs: it may fail or defer calls itself.
        match DEFERS.with_borrow_mut(Vec::pop) {
            Some(Deferred::Call(func, call_args)) => {
                call_direct(func, &call_args);
            }
            Some(Deferred::Block(held)) => return set_results(&held),
            None => return 0,
        }
    }
}

/// How many entries the running coroutine has.
pub(crate) fn height() -> usize {
    DEFERS.with_borrow(Vec::len) - FLOOR.get()
}

/// Takes the newest deferred call above `base` (a [`height`]) off the list,
/// along with the blocks above it.
fn next(base: usize) -> Option<(NykVal, Vec<NykVal>)> {
    let base = FLOOR.get() + base;
    DEFERS.with_borrow_mut(|list| {
        while list.len() > base {
            if let Some(Deferred::Call(func, call_args)) = list.pop() {
                return Some((func, call_args));
            }
        }
        None
    })
}

/// Runs the deferred calls above `base` that an error skipped. One that fails
/// replaces the error, and the rest still run: returns the last such message.
pub(crate) fn unwind(base: usize) -> Option<Vec<u8>> {
    let mut newer = None;
    while let Some((func, call_args)) = next(base) {
        if let Err(msg) = protect(|| call_direct(func, &call_args)) {
            newer = Some(msg);
        }
    }
    newer
}

/// Runs the calls a closed coroutine still had, which cannot yield.
pub(crate) fn run_closed(defers: Vec<Deferred>) -> Result<(), Vec<u8>> {
    if defers.is_empty() {
        return Ok(());
    }
    let base = height();
    DEFERS.with_borrow_mut(|list| list.extend(defers));
    as_callback(|| unwind(base)).map_or(Ok(()), Err)
}

// ---- coroutine switches --------------------------------------------------------

/// Continues with a coroutine that has these entries. Returns what
/// [`suspend`] needs to go back.
pub(crate) fn resume(defers: Vec<Deferred>) -> usize {
    DEFERS.with_borrow_mut(|list| {
        let outer = FLOOR.replace(list.len());
        list.extend(defers);
        outer
    })
}

/// Leaves the running coroutine for the one whose floor is `outer`, taking
/// its entries off.
pub(crate) fn suspend(outer: usize) -> Vec<Deferred> {
    DEFERS.with_borrow_mut(|list| list.split_off(FLOOR.replace(outer)))
}

// ---- for the collector ---------------------------------------------------------

pub(crate) fn mark(marker: &mut gc::Marker, defers: &[Deferred]) {
    for entry in defers {
        match entry {
            Deferred::Block(held) => marker.mark_all(held),
            Deferred::Call(func, call_args) => {
                marker.mark(*func);
                marker.mark_all(call_args);
            }
        }
    }
}

pub(crate) fn mark_roots(marker: &mut gc::Marker) {
    DEFERS.with_borrow(|list| mark(marker, list));
}
