//! The `coroutine` library.

use std::cell::RefCell;
use std::rc::Rc;

use crate::vm::builtins::global::finish_protected;
use crate::vm::call::MAX_CALL_CHAIN;
use crate::vm::defer::Unwinding;
use crate::vm::frame::CallFrame;
use crate::vm::machine::{
    CoroutineState, HookEvent, ProtectRequest, ProtectedCall, SavedCaller, VM,
};
use crate::vm::value::{Value, ValueView, VmClosure, VmTable};

pub fn create_coroutine_lib() -> Value {
    let t = Rc::new(RefCell::new(VmTable::new()));
    let mut b = t.borrow_mut();

    b.set_str(
        "create",
        crate::native!("coroutine.create", coroutine_create),
    );
    b.set_str(
        "resume",
        crate::native!("coroutine.resume", coroutine_resume),
    );
    b.set_str("yield", crate::native!("coroutine.yield", coroutine_yield));
    b.set_str(
        "status",
        crate::native!("coroutine.status", coroutine_status),
    );
    b.set_str(
        "running",
        crate::native!("coroutine.running", coroutine_running),
    );
    b.set_str("wrap", crate::native!("coroutine.wrap", coroutine_wrap));
    b.set_str(
        "isyieldable",
        crate::native!("coroutine.isyieldable", coroutine_isyieldable),
    );
    b.set_str("close", crate::native!("coroutine.close", coroutine_close));
    b.frozen = true;

    drop(b);
    Value::table(t)
}

pub(crate) fn coroutine_create(vm: &mut VM, args: &[Value]) -> Result<Vec<Value>, String> {
    let Some(func) = args.first().filter(|f| f.is_callable()).cloned() else {
        return Err("bad argument #1 to 'coroutine.create' (function expected)".to_string());
    };
    Ok(vec![new_coroutine(vm, func)])
}

/// Registers a suspended coroutine that will run `func` and returns its
/// handle. The handle is frozen, and `resume` and `status` go by its identity
/// rather than its fields, so a script cannot forge or revive a coroutine by
/// editing or copying one.
pub(crate) fn new_coroutine(vm: &mut VM, func: Value) -> Value {
    let id = vm.next_co_id;
    vm.next_co_id += 1;

    let mut handle = VmTable::new();
    handle.set_str("__type", Value::str("thread"));
    handle.set_str("_id", Value::from_usize(id));
    handle.frozen = true;
    let handle = Rc::new(RefCell::new(handle));

    let state = CoroutineState {
        stack: Vec::new(),
        frames: Vec::new(),
        status: "suspended".to_string(),
        func,
        handle: Rc::downgrade(&handle),
        yield_callee: 0,
        yield_retc: 0,
        yield_values: Vec::new(),
        open_upvalues: Vec::new(),
        resume_error: None,
        protected: Vec::new(),
        defers: Vec::new(),
    };
    let state_rc = Rc::new(RefCell::new(state));
    // The map holds only a WEAK reference: the handle owns the state
    // strongly, so an abandoned suspended coroutine dies with its handle
    // instead of leaking its whole stack/frames in this map. The state only
    // points back at the handle weakly, so the two do not form a cycle.
    vm.co_states.insert(id, Rc::downgrade(&state_rc));
    // Dead-weak pruning is amortized: full collections prune, and creation
    // prunes once the map doubles past the last prune, so a loop that never
    // collects still cannot pile dead entries unboundedly.
    if vm.co_states.len() > vm.co_states_pruned_at.saturating_mul(2).saturating_add(64) {
        vm.prune_co_states();
    }
    handle.borrow_mut().co_state = Some(state_rc);
    vm.gc.register_table(&handle);
    Value::table(handle)
}

/// The id of the live coroutine whose handle is `val`. Finished coroutines
/// are dropped from `vm.co_states`, so they, like tables that merely look
/// like a handle, give `None`.
fn live_coroutine(vm: &VM, val: Option<&Value>, func: &str) -> Result<Option<usize>, String> {
    let Some(t) = val.and_then(|v| v.as_table()) else {
        return Err(format!("bad argument #1 to '{}' (thread expected)", func));
    };
    let id = t.borrow().get_str("_id").as_usize().unwrap_or(0);
    let is_handle = vm.co_state(id).is_some_and(|co| {
        co.borrow()
            .handle
            .upgrade()
            .is_some_and(|h| std::ptr::eq(Rc::as_ptr(&h), t.as_ptr()))
    });
    Ok(is_handle.then_some(id))
}

/// Whether `val` is the handle of a coroutine that `resume` would start or
/// continue.
pub(crate) fn is_suspended(vm: &VM, val: &Value) -> bool {
    live_coroutine(vm, Some(val), "coroutine.resume")
        .ok()
        .flatten()
        .and_then(|id| vm.co_state(id))
        .is_some_and(|co| co.borrow().status == "suspended")
}

/// The handle of the running coroutine, if `coroutine.yield` would succeed
/// here.
pub(crate) fn yieldable_handle(vm: &VM) -> Option<Rc<RefCell<VmTable>>> {
    if !can_yield(vm) {
        return None;
    }
    vm.current_co
        .and_then(|co_id| vm.co_state(co_id))
        .and_then(|co| co.borrow().handle.upgrade())
}

/// `coroutine.resume(co, ...)`. Yields are only allowed at the native-call
/// level the coroutine is resumed from; see `VM::yield_floor`.
pub(crate) fn coroutine_resume(vm: &mut VM, args: &[Value]) -> Result<Vec<Value>, String> {
    // The caller's frames are put aside while the coroutine runs, but the
    // Rust stack still nests, so they keep counting toward the call depth.
    if vm.call_depth() >= vm.max_call_depth() {
        return Err(format!(
            "call stack overflow: exceeded maximum call depth of {}",
            vm.max_call_depth()
        ));
    }
    let saved_floor = std::mem::replace(&mut vm.yield_floor, vm.native_calls);
    let saved_protected = std::mem::replace(&mut vm.protected_floor, vm.protected.len());
    let saved_defers = std::mem::replace(&mut vm.defer_floor, vm.defers.len());
    let saved_below = vm.frames_below;
    vm.frames_below += vm.frames.len();
    let res = resume(vm, args);
    vm.defers.truncate(vm.defer_floor);
    vm.defer_floor = saved_defers;
    vm.frames_below = saved_below;
    vm.yield_floor = saved_floor;
    vm.protected_floor = saved_protected;
    res
}

/// Resumes a suspended coroutine by raising `message` at the call it is
/// suspended in, as if that call had failed, instead of returning values
/// there. The scheduler uses it for background work that failed. Returns
/// what `coroutine.resume` would.
pub(crate) fn resume_with_error(
    vm: &mut VM,
    thread: &Value,
    message: String,
) -> Result<Vec<Value>, String> {
    let id = live_coroutine(vm, Some(thread), "coroutine.resume")?;
    if let Some(co) = id.and_then(|id| vm.co_state(id)) {
        // Only a coroutine that has started is suspended at a call.
        let started = co.borrow().has_started();
        if started {
            co.borrow_mut().resume_error = Some(message);
        }
    }
    coroutine_resume(vm, std::slice::from_ref(thread))
}

fn resume(vm: &mut VM, args: &[Value]) -> Result<Vec<Value>, String> {
    let Some(co_id) = live_coroutine(vm, args.first(), "coroutine.resume")? else {
        return Ok(vec![
            Value::FALSE,
            Value::str("cannot resume dead coroutine"),
        ]);
    };

    let co_rc = vm.co_state(co_id).expect("live_coroutine found its state");

    let current_status = co_rc.borrow().status.clone();
    if current_status != "suspended" {
        return Ok(vec![
            Value::FALSE,
            Value::string(format!("cannot resume {} coroutine", current_status)),
        ]);
    }

    // The caller's open upvalues, stack, and frames are saved on `VM` while
    // the coroutine runs so closures capturing caller locals keep working and
    // GC root marking always sees every object reachable from callers.
    let caller_open_upvalues = vm.park_upvalues();
    let caller_stack = std::mem::take(&mut vm.stack);
    let caller_frames = std::mem::take(&mut vm.frames);
    let caller_co = vm.current_co;
    vm.saved_callers.push(SavedCaller {
        stack: caller_stack,
        frames: caller_frames,
        open_upvalues: caller_open_upvalues,
        co_id: caller_co,
    });
    // A coroutine that resumes another is "normal" until it gets control back.
    let caller_state = caller_co.and_then(|id| vm.co_state(id));
    if let Some(caller) = &caller_state {
        caller.borrow_mut().status = "normal".to_string();
    }
    let restore_caller = |vm: &mut VM| {
        let saved = vm.saved_callers.pop().expect("saved caller");
        vm.stack = saved.stack;
        vm.frames = saved.frames;
        vm.current_co = saved.co_id;
        vm.unpark_upvalues(saved.open_upvalues);
        if let Some(caller) = &caller_state {
            caller.borrow_mut().status = "running".to_string();
        }
    };

    let is_initial = !co_rc.borrow().has_started();
    {
        let mut co_state = co_rc.borrow_mut();
        vm.stack = std::mem::take(&mut co_state.stack);
        vm.frames = std::mem::take(&mut co_state.frames);
        let parked = std::mem::take(&mut co_state.open_upvalues);
        vm.current_co = Some(co_id);
        for call in std::mem::take(&mut co_state.protected) {
            vm.frames_below += call.frames.len();
            vm.protected.push(call);
        }
        vm.defers.append(&mut co_state.defers);
        drop(co_state);
        vm.unpark_upvalues(parked);
        let mut co_state = co_rc.borrow_mut();
        co_state.status = "running".to_string();
    }

    let resume_args = &args[1..];
    let pending_error = if is_initial {
        None
    } else {
        co_rc.borrow_mut().resume_error.take()
    };
    let mut step = Step::Run;

    if let Some(err) = pending_error {
        // Raised at the call the coroutine is suspended in, so the traceback
        // points there.
        vm.error_trace = Some(vm.capture_trace());
        step = Step::Done(Err(err));
    } else if is_initial {
        let func = co_rc.borrow().func.clone();
        match func.view() {
            ValueView::Closure(c) => {
                push_first_frame(vm, c.to_rc(), resume_args);
            }
            ValueView::Native(def) => {
                let res = (def.func)(vm, resume_args);
                vm.is_yielding = false;
                co_rc.borrow_mut().status = "dead".to_string();
                vm.co_states.remove(&co_id);
                vm.close_upvalues(0);
                restore_caller(vm);
                vm.error_trace = None;
                return match res {
                    Ok(vals) => {
                        let mut out = vec![Value::TRUE];
                        out.extend(vals);
                        Ok(out)
                    }
                    Err(e) => {
                        if vm.must_unwind() {
                            Err(vm.limits.tripped_error().unwrap_or(e))
                        } else {
                            Ok(vec![Value::FALSE, Value::string(e)])
                        }
                    }
                };
            }
            _ => {
                vm.close_upvalues(0);
                restore_caller(vm);
                return Err("coroutine function is not callable".to_string());
            }
        }
    } else {
        let (callee, retc) = {
            let cs = co_rc.borrow();
            (cs.yield_callee, cs.yield_retc)
        };
        step = deliver(vm, callee, retc, resume_args.to_vec());
    }

    let run_res = run_coroutine(vm, &co_rc, step);

    match run_res {
        Err(ref _err) if vm.is_yielding => {
            vm.is_yielding = false;
            let parked = vm.park_upvalues();
            let mut cs = co_rc.borrow_mut();
            cs.stack = std::mem::take(&mut vm.stack);
            cs.frames = std::mem::take(&mut vm.frames);
            cs.open_upvalues = parked;
            cs.protected = vm.protected.split_off(vm.protected_floor);
            cs.defers = vm.defers.split_off(vm.defer_floor);
            cs.status = "suspended".to_string();
            let yielded = std::mem::take(&mut cs.yield_values);
            drop(cs);

            restore_caller(vm);

            let mut out = vec![Value::TRUE];
            out.extend(yielded);
            Ok(out)
        }
        Ok(returned) => {
            vm.close_upvalues(0);
            let mut cs = co_rc.borrow_mut();
            cs.status = "dead".to_string();
            drop(cs);
            vm.co_states.remove(&co_id);

            restore_caller(vm);

            let mut out = vec![Value::TRUE];
            out.extend(returned);
            Ok(out)
        }
        Err(err) => {
            vm.close_upvalues(0);
            let mut cs = co_rc.borrow_mut();
            cs.status = "dead".to_string();
            drop(cs);
            vm.co_states.remove(&co_id);

            restore_caller(vm);
            if vm.must_unwind() {
                return Err(err);
            }
            vm.error_trace = None;

            Ok(vec![Value::FALSE, Value::string(err)])
        }
    }
}

/// What to do next in a coroutine: run its frames, or go on with the outcome
/// of a function that has none left.
enum Step {
    Run,
    Done(Result<Vec<Value>, String>),
}

/// Runs the current coroutine until it yields (an error with `is_yielding`
/// set), returns or fails.
///
/// The bodies of its protected calls run here rather than under `pcall`: that
/// would leave a native function on the Rust stack, which a yield cannot
/// save. `pcall` unwinds to this loop like a yield does, the loop puts the
/// caller's frames aside in `VM::protected`, runs the body on a stack of its
/// own and hands the caller the outcome.
fn run_coroutine(
    vm: &mut VM,
    co_rc: &Rc<RefCell<CoroutineState>>,
    mut step: Step,
) -> Result<Vec<Value>, String> {
    loop {
        let outcome = match std::mem::replace(&mut step, Step::Run) {
            Step::Done(outcome) => outcome,
            Step::Run => {
                vm.returned.clear();
                vm.run_to_depth(0).map(|first| {
                    let mut returned = vm.take_returned();
                    if returned.is_empty() {
                        returned.push(first);
                    }
                    returned
                })
            }
        };
        if vm.is_yielding {
            let Some(request) = vm.protect_request.take() else {
                return outcome;
            };
            vm.is_yielding = false;
            let (callee, retc) = {
                let cs = co_rc.borrow();
                (cs.yield_callee, cs.yield_retc)
            };
            let open_upvalues = vm.park_upvalues();
            vm.frames_below += vm.frames.len();
            let call = ProtectedCall {
                stack: std::mem::take(&mut vm.stack),
                frames: std::mem::take(&mut vm.frames),
                open_upvalues,
                callee,
                retc,
                handler: request.handler,
                defers: vm.defers.len() - vm.defer_floor,
                unwinding: None,
            };
            vm.protected.push(call);
            step = start_protected(vm, request.func, request.args);
            continue;
        }
        let outcome = match outcome {
            Err(err) if !vm.must_unwind() => match start_deferred(vm, err) {
                Ok(started) => {
                    step = started;
                    continue;
                }
                Err(err) => Err(err),
            },
            outcome => outcome,
        };
        if vm.protected.len() <= vm.protected_floor {
            return outcome;
        }
        let call = vm.protected.pop().expect("a protected call");
        vm.close_upvalues(0);
        vm.frames_below -= call.frames.len();
        vm.stack = call.stack;
        vm.frames = call.frames;
        vm.unpark_upvalues(call.open_upvalues);
        if let Some(Unwinding { err, trace }) = call.unwinding {
            step = Step::Done(Err(match outcome {
                Ok(_) => {
                    vm.error_trace = trace;
                    err
                }
                // A deferred call that fails replaces the error.
                Err(newer) => newer,
            }));
            continue;
        }
        step = match finish_protected(vm, outcome, call.handler.as_ref()) {
            Ok(results) => deliver(vm, call.callee, call.retc, results),
            Err(err) => Step::Done(Err(err)),
        };
    }
}

/// Starts the newest deferred call the error `err` skipped on its way to the
/// innermost protected call, or gives the error back when there is none. The
/// call runs like the body of a protected one, so it may yield.
fn start_deferred(vm: &mut VM, err: String) -> Result<Step, String> {
    let base = match vm.protected[vm.protected_floor..].last() {
        Some(call) => vm.defer_floor + call.defers,
        None => vm.defer_floor,
    };
    let Some((func, args)) = vm.next_deferred(base) else {
        return Err(err);
    };
    vm.note_error_here();
    // The frames the error came through are gone.
    vm.close_upvalues(0);
    vm.stack.clear();
    vm.frames.clear();
    let call = ProtectedCall {
        stack: Vec::new(),
        frames: Vec::new(),
        open_upvalues: Vec::new(),
        callee: 0,
        retc: 0,
        handler: None,
        defers: vm.defers.len() - vm.defer_floor,
        unwinding: Some(Unwinding {
            err,
            trace: vm.error_trace.take(),
        }),
    };
    vm.protected.push(call);
    Ok(start_protected(vm, func, args))
}

/// Starts the body of a protected call on the empty stack.
fn start_protected(vm: &mut VM, mut func: Value, mut args: Vec<Value>) -> Step {
    if vm.call_depth() >= vm.max_call_depth() || vm.protected.len() > vm.max_call_depth() {
        return Step::Done(Err(format!(
            "call stack overflow: exceeded maximum call depth of {}",
            vm.max_call_depth()
        )));
    }
    // The same `__call` chain that `VM::call_function` follows.
    for _ in 0..MAX_CALL_CHAIN {
        let Some(handler) = func
            .as_table()
            .and_then(|t| t.borrow().metamethod("__call"))
        else {
            break;
        };
        args.insert(0, std::mem::replace(&mut func, handler));
    }
    match func.view() {
        ValueView::Closure(c) => {
            push_first_frame(vm, c.to_rc(), &args);
            let entered = vm.fire_hook(HookEvent::Call).and_then(|()| {
                let name = vm.frames.last().and_then(|f| f.closure.proto.name.clone());
                crate::dap::check_break(vm, name.as_deref().unwrap_or("<anonymous>"))
            });
            match entered {
                Ok(()) => Step::Run,
                Err(err) => {
                    vm.frames.clear();
                    Step::Done(Err(err))
                }
            }
        }
        ValueView::Native(def) => Step::Done((|| {
            vm.fire_hook(HookEvent::Call)?;
            let results = (def.func)(vm, &args)?;
            vm.fire_hook(HookEvent::Return)?;
            Ok(results)
        })()),
        // `call_function` has the error for whatever else this is.
        _ => Step::Done(vm.call_function(func, &args)),
    }
}

/// Pushes the first frame of the empty stack, a call of `c`.
fn push_first_frame(vm: &mut VM, c: Rc<VmClosure>, args: &[Value]) {
    let needed = c.proto.max_registers as usize + args.len() + 1;
    vm.stack.resize(needed, Value::NIL);
    vm.stack[..args.len()].clone_from_slice(args);
    let varargs = args
        .get(c.proto.num_params as usize..)
        .unwrap_or_default()
        .to_vec();
    vm.frames.push(CallFrame::with_varargs(c, 0, varargs));
}

/// Gives `values` to the call the top frame is waiting in, laid out like the
/// results of any native call. Without a frame, a native that is run directly
/// as the body of a protected call was waiting, and they are its results.
fn deliver(vm: &mut VM, callee: u8, retc: u8, values: Vec<Value>) -> Step {
    if vm.frames.is_empty() {
        return Step::Done(Ok(values));
    }
    vm.store_call_results(callee, retc, values);
    Step::Run
}

/// Whether the running coroutine can be suspended here: a native function
/// that called back into Neyuki would be lost, as its Rust stack cannot be
/// saved.
pub(crate) fn can_yield(vm: &VM) -> bool {
    vm.current_co.is_some()
        && vm.native_calls <= vm.yield_floor
        && (!vm.frames.is_empty() || vm.protected.len() > vm.protected_floor)
}

/// Asks `resume` to run a protected call; see [`run_coroutine`].
pub(crate) fn request_protected(
    vm: &mut VM,
    func: &Value,
    args: &[Value],
    handler: Option<&Value>,
) -> Result<Vec<Value>, String> {
    vm.protect_request = Some(ProtectRequest {
        func: func.clone(),
        args: args.to_vec(),
        handler: handler.cloned(),
    });
    vm.is_yielding = true;
    Err(YIELD_SIGNAL.to_string())
}

/// The error a yield unwinds to `resume` with. It is told from a real error
/// by `is_yielding`, never by this text.
const YIELD_SIGNAL: &str = "__NEYUKI_COROUTINE_YIELD__";

pub(crate) fn coroutine_yield(vm: &mut VM, args: &[Value]) -> Result<Vec<Value>, String> {
    let Some(co_id) = vm.current_co else {
        return Err("attempt to yield from outside a coroutine".to_string());
    };
    if vm.native_calls > vm.yield_floor {
        // A native function (`table.sort`, a metamethod, ...) is
        // between this call and the coroutine's own frames. Its Rust stack
        // cannot be saved, so unwinding through it would lose its state.
        return Err("attempt to yield across a native function call".to_string());
    }
    if let Some(co_rc) = vm.co_state(co_id) {
        co_rc.borrow_mut().yield_values = args.to_vec();
    }
    vm.is_yielding = true;
    Err(YIELD_SIGNAL.to_string())
}

fn coroutine_status(vm: &mut VM, args: &[Value]) -> Result<Vec<Value>, String> {
    let status = match live_coroutine(vm, args.first(), "coroutine.status")? {
        Some(co_id) => match vm.co_state(co_id) {
            Some(co) => co.borrow().status.clone(),
            None => "dead".to_string(),
        },
        None => "dead".to_string(),
    };
    Ok(vec![Value::string(status)])
}

fn coroutine_running(vm: &mut VM, _args: &[Value]) -> Result<Vec<Value>, String> {
    let handle = vm
        .current_co
        .and_then(|co_id| vm.co_state(co_id))
        .and_then(|co| co.borrow().handle.upgrade());
    match handle {
        Some(h) => Ok(vec![Value::table(h), Value::FALSE]),
        None => Ok(vec![Value::NIL, Value::TRUE]),
    }
}

fn wrapped_coroutine_call(vm: &mut VM, args: &[Value]) -> Result<Vec<Value>, String> {
    if args.is_empty() {
        return Err("coroutine wrapper called without self".to_string());
    }
    let Some(wrap_tbl) = args[0].as_table() else {
        return Err("coroutine wrapper called on non-table".to_string());
    };
    let co_table = wrap_tbl.borrow().get_str("_co");
    if co_table.is_nil() {
        return Err("invalid coroutine wrapper".to_string());
    }
    let mut resume_args = vec![co_table];
    resume_args.extend_from_slice(&args[1..]);
    let res = coroutine_resume(vm, &resume_args)?;
    if res.first().and_then(|v| v.as_bool()) == Some(true) {
        Ok(res[1..].to_vec())
    } else {
        let err_msg = res
            .get(1)
            .map(|v| v.to_string())
            .unwrap_or_else(|| "error in coroutine".to_string());
        Err(err_msg)
    }
}

fn coroutine_wrap(vm: &mut VM, args: &[Value]) -> Result<Vec<Value>, String> {
    let create_res = coroutine_create(vm, args)?;
    let co_table = create_res
        .into_iter()
        .next()
        .expect("coroutine.create returns the coroutine");

    let wrapper_table = Rc::new(RefCell::new(VmTable::new()));
    wrapper_table.borrow_mut().set_str("_co", co_table);
    wrapper_table.borrow_mut().frozen = true;

    let mt = Rc::new(RefCell::new(VmTable::new()));
    mt.borrow_mut().set_str(
        "__call",
        crate::native!("wrapped_coroutine_call", wrapped_coroutine_call),
    );
    vm.gc.register_table(&mt);
    wrapper_table.borrow_mut().metatable = Some(mt);
    vm.gc.register_table(&wrapper_table);

    Ok(vec![Value::table(wrapper_table)])
}

/// Whether `coroutine.yield` would succeed here: inside a coroutine and not
/// under a native function that called back into Neyuki.
fn coroutine_isyieldable(vm: &mut VM, _args: &[Value]) -> Result<Vec<Value>, String> {
    Ok(vec![Value::bool(
        vm.current_co.is_some() && vm.native_calls <= vm.yield_floor,
    )])
}

/// `coroutine.close(co)`: kills a suspended or finished coroutine, freeing
/// its stack and running its pending deferred calls, which cannot yield.
/// Returns true, or false and a message for one still running or when a
/// deferred call failed.
pub(crate) fn coroutine_close(vm: &mut VM, args: &[Value]) -> Result<Vec<Value>, String> {
    let Some(co_id) = live_coroutine(vm, args.first(), "coroutine.close")? else {
        return Ok(vec![Value::TRUE]);
    };
    let co = vm.co_state(co_id).expect("live_coroutine found its state");
    let status = co.borrow().status.clone();
    if status != "suspended" {
        return Ok(vec![
            Value::FALSE,
            Value::string(format!("cannot close a {} coroutine", status)),
        ]);
    }
    let mut state = co.borrow_mut();
    state.status = "dead".to_string();
    state.stack = Vec::new();
    state.frames = Vec::new();
    state.open_upvalues = Vec::new();
    state.protected = Vec::new();
    let defers = std::mem::take(&mut state.defers);
    drop(state);
    vm.co_states.remove(&co_id);

    let base = vm.defers.len();
    vm.defers.extend(defers);
    let mut failed = None;
    while let Some((func, deferred_args)) = vm.next_deferred(base) {
        if let Err(err) = vm.call_function(func, &deferred_args) {
            if vm.must_unwind() {
                vm.defers.truncate(base);
                return Err(err);
            }
            vm.error_trace = None;
            failed = Some(err);
        }
    }
    Ok(match failed {
        Some(err) => vec![Value::FALSE, Value::string(err)],
        None => vec![Value::TRUE],
    })
}
