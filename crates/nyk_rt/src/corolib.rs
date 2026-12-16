//! The `coroutine` library of native builds.
//!
//! The VM's coroutines are stackless: it parks a coroutine's frames and
//! registers. Native code keeps its frames on the machine stack, so here
//! every coroutine runs on a stack of its own (`corosensei`), and `yield`
//! switches back to the stack that resumed it. That would allow yielding
//! from anywhere, but this runtime keeps the VM's rule that a coroutine may
//! only yield from its own frames, not from inside a function that a native
//! called back (a `pcall` body, a `table.sort` comparator, a metamethod, a
//! callback of a native extension): such a native may hold state that a
//! second entry while it is suspended would break (see [`crate::call_value`],
//! which counts those calls).
//!
//! A handle is a frozen table that `type` reports as `"thread"`, with the
//! VM's `__type` and `_id` fields; `resume` and `status` go by the table's
//! identity, so a copy of it is not a coroutine. Errors inside a coroutine
//! unwind to the edge of its stack, where `resume` turns them into `false`
//! and the message. Each stack has its own count of the `pcall`s running on
//! it and of the native callbacks it is inside ([`StackState`]), swapped in
//! and out with the stack.

use std::cell::{Cell, RefCell};

use corosensei::stack::DefaultStack;
use corosensei::{Coroutine, CoroutineResult, Yielder};

use crate::args::{set_field, table_of};
use crate::{NykVal, TAG_TABLE, Table, is_callable, protect, raise, stack_state};

/// The stack of each coroutine. Native code runs on it, the program's and
/// the extensions' (a game loop renders from a task), so it is as large as a
/// main thread's; only the pages it touches are committed.
const STACK_SIZE: usize = 8 * 1024 * 1024;

type Res = Result<Vec<NykVal>, String>;

/// What a coroutine's stack runs: resumed with values, yielding values, and
/// returning its function's results or the message of its error.
type Body = Coroutine<Vec<NykVal>, Vec<NykVal>, Result<Vec<NykVal>, Vec<u8>>, DefaultStack>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Status {
    Suspended,
    Running,
    /// It resumed another coroutine and waits for it.
    Normal,
    Dead,
}

impl Status {
    fn name(self) -> &'static str {
        match self {
            Status::Suspended => "suspended",
            Status::Running => "running",
            Status::Normal => "normal",
            Status::Dead => "dead",
        }
    }
}

/// The per-stack state of the runtime that a switch swaps (see the module
/// comment).
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct StackState {
    /// How many `protect` calls are running on the stack.
    pub(crate) catchers: u32,
    /// How many native callbacks the stack is inside.
    pub(crate) callbacks: u32,
}

struct Co {
    status: Status,
    /// Out of the registry while it runs, and dropped once it is dead.
    body: Option<Body>,
    /// Set when it first runs; valid while it lives.
    yielder: *const Yielder<Vec<NykVal>, Vec<NykVal>>,
    /// Its stack's state while another stack runs.
    saved: StackState,
    handle: NykVal,
}

thread_local! {
    static COROUTINES: RefCell<Vec<Co>> = const { RefCell::new(Vec::new()) };
    /// The running coroutine, or `None` in the main program.
    static CURRENT: Cell<Option<usize>> = const { Cell::new(None) };
}

/// The id of the coroutine whose handle is `val`, or `None` for a value
/// that is not a handle (`func` names the caller in the error for a value
/// that is not even a table).
fn coroutine_id(val: Option<&NykVal>, func: &str) -> Result<Option<usize>, String> {
    let Some(&val) = val.filter(|v| v.tag == TAG_TABLE) else {
        return Err(format!("bad argument #1 to '{}' (thread expected)", func));
    };
    // SAFETY: table values point to tables of this runtime.
    Ok(unsafe { &*(val.raw as usize as *const Table) }.thread)
}

/// The handle of a new suspended coroutine that will run `func`.
pub(crate) fn new_coroutine(func: NykVal) -> NykVal {
    let id = COROUTINES.with_borrow(Vec::len);
    let stack = DefaultStack::new(STACK_SIZE)
        .unwrap_or_else(|err| crate::fail(&format!("cannot allocate a coroutine stack: {}", err)));
    let body = Coroutine::with_stack(stack, move |yielder: &Yielder<_, _>, args: Vec<NykVal>| {
        COROUTINES.with_borrow_mut(|cos| cos[id].yielder = yielder);
        // The coroutine's own function, not a native callback: it may yield.
        protect(|| crate::call_direct(func, &args))
    });
    let mut handle = Table::default();
    set_field(&mut handle, c"__type", NykVal::static_str(c"thread"));
    set_field(&mut handle, c"_id", NykVal::int(id as i64));
    handle.frozen = true;
    handle.thread = Some(id);
    let handle = table_of(handle);
    COROUTINES.with_borrow_mut(|cos| {
        cos.push(Co {
            status: Status::Suspended,
            body: Some(body),
            yielder: std::ptr::null(),
            saved: StackState::default(),
            handle,
        })
    });
    handle
}

fn status_of(id: usize) -> Status {
    COROUTINES.with_borrow(|cos| cos[id].status)
}

fn set_status(id: usize, status: Status) {
    COROUTINES.with_borrow_mut(|cos| cos[id].status = status);
}

/// The running coroutine's handle, if `coroutine.yield` would succeed here:
/// inside a coroutine and not inside a native callback.
pub(crate) fn yieldable() -> Option<NykVal> {
    let id = CURRENT.get()?;
    (stack_state().callbacks == 0).then(|| COROUTINES.with_borrow(|cos| cos[id].handle))
}

/// Resumes the coroutine of `handle` with `args`: `Ok` with what it yielded
/// or returned, or `Err` with the message of its error or of why it cannot
/// be resumed.
pub(crate) fn resume(handle: NykVal, args: Vec<NykVal>) -> Result<Vec<NykVal>, Vec<u8>> {
    let Some(id) = coroutine_id(Some(&handle), "coroutine.resume").map_err(String::into_bytes)?
    else {
        return Err(b"cannot resume dead coroutine".to_vec());
    };
    let status = status_of(id);
    if status != Status::Suspended {
        return Err(format!("cannot resume {} coroutine", status.name()).into_bytes());
    }
    let mut body = COROUTINES
        .with_borrow_mut(|cos| cos[id].body.take())
        .expect("a suspended coroutine has its stack");

    /// Gives the resumer its state back, however the coroutine stopped.
    struct Switch {
        id: usize,
        caller: Option<usize>,
        outer: StackState,
    }
    impl Drop for Switch {
        fn drop(&mut self) {
            let inner = stack_state();
            COROUTINES.with_borrow_mut(|cos| {
                cos[self.id].saved = inner;
                if let Some(caller) = self.caller {
                    cos[caller].status = Status::Running;
                }
            });
            crate::set_stack_state(self.outer);
            CURRENT.set(self.caller);
        }
    }
    let caller = CURRENT.replace(Some(id));
    if let Some(caller) = caller {
        set_status(caller, Status::Normal);
    }
    set_status(id, Status::Running);
    let saved = COROUTINES.with_borrow(|cos| cos[id].saved);
    let switch = Switch {
        id,
        caller,
        outer: stack_state(),
    };
    crate::set_stack_state(saved);
    let result = body.resume(args);
    drop(switch);
    match result {
        CoroutineResult::Yield(values) => {
            COROUTINES.with_borrow_mut(|cos| {
                cos[id].status = Status::Suspended;
                cos[id].body = Some(body);
            });
            Ok(values)
        }
        CoroutineResult::Return(outcome) => {
            set_status(id, Status::Dead);
            outcome
        }
    }
}

/// Suspends the running coroutine, handing `values` to its resumer, and
/// returns what the next `resume` passes in.
pub(crate) fn suspend(values: Vec<NykVal>) -> Res {
    let Some(id) = CURRENT.get() else {
        return Err("attempt to yield from outside a coroutine".to_string());
    };
    if stack_state().callbacks > 0 {
        return Err("attempt to yield across a native function call".to_string());
    }
    let yielder = COROUTINES.with_borrow(|cos| cos[id].yielder);
    // SAFETY: the yielder of the running coroutine lives as long as its
    // stack, which is the one this code runs on.
    Ok(unsafe { &*yielder }.suspend(values))
}

/// `coroutine.create(f)`.
pub(crate) fn create(args: &[NykVal]) -> Res {
    match args.first() {
        Some(&f) if is_callable(f) => Ok(vec![new_coroutine(f)]),
        _ => Err("bad argument #1 to 'coroutine.create' (function expected)".to_string()),
    }
}

/// `coroutine.resume(co, ...)`: `true` and what it yielded or returned, or
/// `false` and the message.
pub(crate) fn resume_native(args: &[NykVal]) -> Res {
    let handle = args.first().copied().unwrap_or(NykVal::NIL);
    // A value that is not even a table is an error, not a `false`.
    coroutine_id(args.first(), "coroutine.resume")?;
    Ok(
        match resume(handle, args.get(1..).unwrap_or_default().to_vec()) {
            Ok(mut values) => {
                values.insert(0, NykVal::bool(true));
                values
            }
            Err(msg) => vec![NykVal::bool(false), NykVal::string(&msg)],
        },
    )
}

/// `coroutine.yield(...)`.
pub(crate) fn yield_native(args: &[NykVal]) -> Res {
    suspend(args.to_vec())
}

/// `coroutine.status(co)`.
pub(crate) fn status(args: &[NykVal]) -> Res {
    let status = coroutine_id(args.first(), "coroutine.status")?.map_or(Status::Dead, status_of);
    Ok(vec![NykVal::string(status.name().as_bytes())])
}

/// `coroutine.running()`: the running coroutine and `false`, or `nil` and
/// `true` in the main program.
pub(crate) fn running(_args: &[NykVal]) -> Res {
    Ok(match CURRENT.get() {
        Some(id) => vec![
            COROUTINES.with_borrow(|cos| cos[id].handle),
            NykVal::bool(false),
        ],
        None => vec![NykVal::NIL, NykVal::bool(true)],
    })
}

/// `coroutine.isyieldable()`.
pub(crate) fn isyieldable(_args: &[NykVal]) -> Res {
    Ok(vec![NykVal::bool(yieldable().is_some())])
}

/// `coroutine.close(co)`: kills a suspended or finished coroutine, unwinding
/// its stack. `true`, or `false` and a message for one that is running.
pub(crate) fn close(args: &[NykVal]) -> Res {
    let Some(id) = coroutine_id(args.first(), "coroutine.close")? else {
        return Ok(vec![NykVal::bool(true)]);
    };
    Ok(match close_id(id) {
        Ok(()) => vec![NykVal::bool(true)],
        Err(msg) => vec![NykVal::bool(false), NykVal::string(msg.as_bytes())],
    })
}

/// Closes coroutine `id` if it is suspended or dead (see [`close`]).
fn close_id(id: usize) -> Result<(), String> {
    let status = status_of(id);
    if status != Status::Suspended && status != Status::Dead {
        return Err(format!("cannot close a {} coroutine", status.name()));
    }
    let (body, saved) = COROUTINES.with_borrow_mut(|cos| {
        cos[id].status = Status::Dead;
        (cos[id].body.take(), cos[id].saved)
    });
    // Dropping a started coroutine unwinds its stack, running its drop
    // guards: out of the borrow, and with its own state in place so that
    // they do not touch the closer's.
    let outer = stack_state();
    crate::set_stack_state(saved);
    drop(body);
    crate::set_stack_state(outer);
    Ok(())
}

/// Closes the coroutine of `handle` (see [`close`]); a value that is not a
/// handle is left alone.
pub(crate) fn close_handle(handle: NykVal) -> Result<(), String> {
    handle_id(handle).map_or(Ok(()), close_id)
}

/// The id of the coroutine whose handle is `val`, if it is one.
pub(crate) fn handle_id(val: NykVal) -> Option<usize> {
    coroutine_id(Some(&val), "").ok().flatten()
}

/// Whether `handle` is a suspended coroutine's.
pub(crate) fn is_suspended(handle: NykVal) -> bool {
    handle_id(handle).is_some_and(|id| status_of(id) == Status::Suspended)
}

/// The id of the running coroutine, or `None` in the main program.
pub(crate) fn current() -> Option<usize> {
    CURRENT.get()
}

/// `coroutine.wrap(f)`: a callable table that resumes a new coroutine and
/// returns what it yields, raising its errors, as the VM's does.
pub(crate) fn wrap(args: &[NykVal]) -> Res {
    let handle = create(args)
        .map_err(|_| "bad argument #1 to 'coroutine.wrap' (function expected)".to_string())?[0];
    let mut wrapper = Table::default();
    set_field(&mut wrapper, c"_co", handle);
    wrapper.frozen = true;
    wrapper.call = Some(crate::NATIVE_WRAPPED_CALL);
    Ok(vec![table_of(wrapper)])
}

/// Calling a `coroutine.wrap` table: its first argument is the table.
pub(crate) fn wrapped_call(args: &[NykVal]) -> Vec<NykVal> {
    let handle = args.first().map_or(NykVal::NIL, |&wrapper| {
        // SAFETY: only tables made by `wrap` have this native as `call`.
        unsafe { &*(wrapper.raw as usize as *const Table) }.get(NykVal::static_str(c"_co"))
    });
    match resume(handle, args.get(1..).unwrap_or_default().to_vec()) {
        Ok(values) => values,
        Err(msg) => raise(msg),
    }
}
